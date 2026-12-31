use pgrx::prelude::*;
use sqlx::postgres::{PgConnectOptions, PgDatabaseError, PgSeverity};
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use std::{
    str::FromStr,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use uuid::Uuid;

use crate::types;

static ORIGIN_CONNECTION_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
pub(crate) const REPLACED: &str = "Origin installation removed or replaced";

#[derive(Debug)]
pub(crate) enum RoutingError {
    AdmissionTimeout,
    Locked(String),
    Retryable(String),
    Permanent(String),
}

impl RoutingError {
    pub(crate) fn database(operation: &str, error: sqlx::Error) -> Self {
        // Missing worker privileges can be repaired during the retry window.
        if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("42501") {
            return Self::Retryable(format!("{operation}: {error}"));
        }
        Self::preflight(operation, error)
    }

    pub(crate) fn preflight(operation: &str, error: sqlx::Error) -> Self {
        let message = format!("{operation}: {error}");
        if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03") {
            Self::Locked(message)
        } else if crate::activities::load_function_graph::is_retryable_database_error(&error) {
            Self::Retryable(message)
        } else {
            Self::Permanent(message)
        }
    }
}

impl From<RoutingError> for String {
    fn from(error: RoutingError) -> Self {
        match error {
            RoutingError::AdmissionTimeout => "Origin connection admission timed out".into(),
            RoutingError::Locked(message)
            | RoutingError::Retryable(message)
            | RoutingError::Permanent(message) => message,
        }
    }
}

/// Retry only metadata work, never user SQL or HTTP. Expand the future at the
/// call site so each execution fence can reborrow the same mutable connection.
macro_rules! retry_metadata {
    ($cancelled:expr, $attempt:expr $(,)?) => {
        async {
            tokio::select! {
                biased;
                _ = $cancelled => Err(String::from("Activity cancelled")),
                result = async {
                    let mut delays = [250, 500, 1000].into_iter();
                    loop {
                        let error = match ($attempt).await {
                            Ok(value) => return Ok(value),
                            Err($crate::origin::RoutingError::Permanent(message)) => return Err(message),
                            Err(error @ $crate::origin::RoutingError::AdmissionTimeout) => {
                                return Err(String::from(error));
                            }
                            Err(error) => error,
                        };
                        let Some(ms) = delays.next() else {
                            return Err(String::from(error));
                        };
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    }
                } => result,
            }
        }
    };
}
pub(crate) use retry_metadata;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetadataScope {
    Installation,
    Graph,
}

impl MetadataScope {
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Installation => &["_installation"],
            Self::Graph => &["_installation", "instances", "nodes"],
        }
    }

    fn lock_sql(self) -> &'static str {
        match self {
            Self::Installation => "LOCK TABLE ONLY df._installation IN ACCESS SHARE MODE",
            Self::Graph => "LOCK TABLE ONLY df._installation, ONLY df.instances, ONLY df.nodes IN ACCESS SHARE MODE",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MetadataIdentity {
    scope: MetadataScope,
    // Extension, namespace, trusted owner, relation, name.
    objects: Vec<(i64, i64, i64, i64, String)>,
}

/// Catalog-only: never prepare a query against a satellite object until its
/// kind, membership and ownership have been independently attested.
pub(crate) async fn attest_metadata(
    connection: &mut PgConnection,
    origin: &Origin,
    scope: MetadataScope,
) -> Result<MetadataIdentity, sqlx::Error> {
    let objects: Vec<(i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT e.oid::pg_catalog.int8, n.oid::pg_catalog.int8,
                e.extowner::pg_catalog.int8, c.oid::pg_catalog.int8, c.relname::pg_catalog.text
         FROM pg_catalog.pg_extension AS e
         JOIN pg_catalog.pg_depend AS d
           ON d.refobjid OPERATOR(pg_catalog.=) e.oid
          AND d.refclassid OPERATOR(pg_catalog.=) 'pg_catalog.pg_extension'::pg_catalog.regclass
          AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
          AND d.deptype OPERATOR(pg_catalog.=) 'e'
          AND d.objsubid OPERATOR(pg_catalog.=) 0 AND d.refobjsubid OPERATOR(pg_catalog.=) 0
         JOIN pg_catalog.pg_class AS c ON c.oid OPERATOR(pg_catalog.=) d.objid
         JOIN pg_catalog.pg_namespace AS n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
         WHERE e.extname OPERATOR(pg_catalog.=) 'pg_durable'
           AND n.nspname OPERATOR(pg_catalog.=) 'df'
           AND c.relname::pg_catalog.text OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[])
           AND c.relkind OPERATOR(pg_catalog.=) 'r'
           AND c.relpersistence OPERATOR(pg_catalog.=) 'p'
           AND c.relowner OPERATOR(pg_catalog.=) e.extowner
           AND n.nspowner OPERATOR(pg_catalog.=) e.extowner
           AND (c.relname OPERATOR(pg_catalog.<>) '_installation' OR EXISTS (
               SELECT 1 FROM pg_catalog.pg_attribute AS a
               WHERE a.attrelid OPERATOR(pg_catalog.=) c.oid
                 AND a.attname OPERATOR(pg_catalog.=) 'id' AND NOT a.attisdropped
                 AND a.atttypid OPERATOR(pg_catalog.=) 'pg_catalog.uuid'::pg_catalog.regtype))
           AND (SELECT oid FROM pg_catalog.pg_database
                WHERE datname OPERATOR(pg_catalog.=) pg_catalog.current_database())
               OPERATOR(pg_catalog.=) $2::pg_catalog.int8::pg_catalog.oid
         ORDER BY c.relname::pg_catalog.text COLLATE pg_catalog.\"C\"",
    )
    .bind(scope.names())
    .bind(i64::from(origin.database_oid))
    .fetch_all(connection)
    .await?;
    if objects.len() != scope.names().len() {
        return Err(sqlx::Error::Protocol(REPLACED.into()));
    }
    Ok(MetadataIdentity { scope, objects })
}

/// LOCK does not evaluate view expressions, but a name can change while it
/// waits. Re-attest the exact OIDs in a separate statement before any data read.
/// In repeatable-read transactions this must be the first snapshot-taking
/// statement; obtain `before` outside that transaction.
pub(crate) async fn lock_attested_metadata(
    connection: &mut PgConnection,
    origin: &Origin,
    before: &MetadataIdentity,
) -> Result<(), sqlx::Error> {
    sqlx::query(before.scope.lock_sql())
        .execute(&mut *connection)
        .await?;
    let after = attest_metadata(connection, origin, before.scope).await?;
    if before != &after {
        return Err(sqlx::Error::Protocol(REPLACED.into()));
    }
    Ok(())
}

pub(crate) async fn installation_matches(
    connection: &mut PgConnection,
    origin: &Origin,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ONLY df._installation AS i
         WHERE i.id OPERATOR(pg_catalog.=) $1::pg_catalog.uuid)",
    )
    .bind(origin.installation_id)
    .fetch_one(connection)
    .await
}

pub(crate) async fn check_identity(
    connection: &mut PgConnection,
    origin: &Origin,
) -> Result<(), sqlx::Error> {
    if !installation_matches(connection, origin).await? {
        return Err(sqlx::Error::Protocol(REPLACED.into()));
    }
    Ok(())
}

pub(crate) async fn configure_metadata_transaction(
    connection: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    MetadataLock::Standard.configure(connection).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataLock {
    Standard,
    GraphProbe,
}

impl MetadataLock {
    pub(crate) async fn configure(self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        // Graph probes have a durable wait timer. Don't spend that wait
        // occupying a worker slot, including during satellite admission.
        sqlx::query(match self {
            Self::Standard => "SET LOCAL lock_timeout = '1500ms'",
            Self::GraphProbe => "SET LOCAL lock_timeout = '150ms'",
        })
        .execute(&mut *connection)
        .await?;
        sqlx::query("SET LOCAL statement_timeout = '5s'")
            .execute(connection)
            .await?;
        Ok(())
    }
}

/// The caller owns a READ COMMITTED transaction and its lifetime.
pub(crate) async fn lock_and_validate(
    connection: &mut PgConnection,
    origin: &Origin,
) -> Result<(), sqlx::Error> {
    let before = attest_metadata(connection, origin, MetadataScope::Installation).await?;
    lock_attested_metadata(connection, origin, &before).await?;
    check_identity(connection, origin).await
}

pub(crate) async fn begin_route_transaction(
    pool: &PgPool,
    origin: Option<&Origin>,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    match (origin, pool.begin().await) {
        (Some(origin), Err(error)) => Err(origin_connection_error(origin, error)),
        (_, result) => result,
    }
}

fn origin_connection_error(origin: &Origin, error: sqlx::Error) -> sqlx::Error {
    // A login trigger can raise 55000 too. Use the source of the refusal:
    // datallowconn may already have changed again by the time we see it.
    if error
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<PgDatabaseError>())
        .is_some_and(|e| {
            e.severity() == PgSeverity::Fatal
                && e.code() == "55000"
                && e.routine() == Some("CheckMyDatabase")
        })
    {
        log!(
            "pg_durable: origin database {} stopped accepting metadata connections",
            origin.database_oid
        );
        return std::io::Error::new(std::io::ErrorKind::ConnectionRefused, error).into();
    }
    error
}

pub(crate) async fn begin_metadata(
    pool: &PgPool,
    origin: Option<&Origin>,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    begin_metadata_with_lock(pool, origin, MetadataLock::Standard).await
}

pub(crate) async fn begin_metadata_with_lock(
    pool: &PgPool,
    origin: Option<&Origin>,
    lock: MetadataLock,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = begin_route_transaction(pool, origin).await?;
    if origin.is_some() {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
    }
    if origin.is_some() || lock == MetadataLock::GraphProbe {
        lock.configure(&mut tx).await?;
    }
    if let Some(origin) = origin {
        let before = attest_metadata(&mut tx, origin, MetadataScope::Graph).await?;
        lock_attested_metadata(&mut tx, origin, &before).await?;
        check_identity(&mut tx, origin).await?;
    }
    Ok(tx)
}

/// A short preflight on the actual user connection, never a transaction around
/// the business SQL. Commit releases all identity locks before dispatch.
pub(crate) async fn validate_execution_connection(
    connection: &mut PgConnection,
    origin: &Origin,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    retry_metadata!(cancelled, execution_fence(connection, origin)).await
}

async fn execution_fence(
    connection: &mut PgConnection,
    origin: &Origin,
) -> Result<(), RoutingError> {
    let mut tx = connection
        .begin()
        .await
        .map_err(|error| RoutingError::preflight("Origin execution fence begin failed", error))?;
    let validation = async {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        configure_metadata_transaction(&mut tx).await?;
        lock_and_validate(&mut tx, origin).await
    }
    .await;
    if let Err(error) = validation {
        // Never reuse the user's connection if rollback itself failed.
        tx.rollback().await.map_err(|rollback| {
            RoutingError::Permanent(format!(
                "Origin execution fence: {error}; rollback failed: {rollback}"
            ))
        })?;
        return Err(RoutingError::preflight("Origin execution fence", error));
    }
    tx.commit()
        .await
        .map_err(|error| RoutingError::preflight("Origin execution fence commit failed", error))
}

pub(crate) enum Admission {
    GraphProbe,
    Wait,
}

fn origin_slots() -> Arc<Semaphore> {
    ORIGIN_CONNECTION_SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(crate::MAX_ORIGIN_CONNECTIONS.get() as usize)))
        .clone()
}

pub(crate) async fn acquire_connections(count: u32) -> Result<OwnedSemaphorePermit, RoutingError> {
    tokio::time::timeout(
        Duration::from_secs(30),
        origin_slots().acquire_many_owned(count),
    )
    .await
    .map_err(|_| RoutingError::AdmissionTimeout)?
    .map_err(|_| RoutingError::Retryable("Origin connection admission closed".into()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub database_oid: u32,
    pub installation_id: Uuid,
}

impl Origin {
    pub fn engine_id(&self, local_id: &str) -> String {
        format!(
            "pgdf-{}-{}-{local_id}",
            self.database_oid,
            self.installation_id.simple()
        )
    }

    pub fn from_engine_id(engine_id: &str) -> Result<Option<Self>, String> {
        let root = engine_id.split("::").next().unwrap_or(engine_id);
        let Some(encoded) = root.strip_prefix("pgdf-") else {
            return Ok(None);
        };
        let fields: Vec<_> = encoded.split('-').collect();
        if fields.len() != 3
            || fields[2].len() != 8
            || !fields[2].bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("Invalid pg_durable engine instance identity".to_string());
        }
        let database_oid = fields[0]
            .parse::<u32>()
            .map_err(|_| "Invalid origin database OID".to_string())?;
        let installation_id = Uuid::parse_str(fields[1])
            .map_err(|_| "Invalid origin installation identity".to_string())?;
        Ok(Some(Self {
            database_oid,
            installation_id,
        }))
    }
}

pub(crate) fn backend_engine_id(local_id: &str) -> Result<String, String> {
    Ok(engine_id_for_origin(backend_origin()?.as_ref(), local_id))
}

pub(crate) fn engine_id_for_origin(origin: Option<&Origin>, local_id: &str) -> String {
    origin.map_or_else(|| local_id.to_string(), |origin| origin.engine_id(local_id))
}

pub(crate) fn backend_origin() -> Result<Option<Origin>, String> {
    let database = Spi::get_one::<String>("SELECT pg_catalog.current_database()::pg_catalog.text")
        .map_err(|error| error.to_string())?
        .ok_or("Caller database is unavailable")?;
    if database == types::get_database() {
        return Ok(None);
    }
    let installation_id =
        Spi::get_one::<String>("SELECT id::pg_catalog.text FROM df._installation")
            .map_err(|error| format!("Origin installation unavailable: {error}"))?
            .ok_or("Origin installation identity is missing")?;
    let origin = Origin {
        database_oid: unsafe { pgrx::pg_sys::MyDatabaseId.to_u32() },
        installation_id: Uuid::parse_str(&installation_id).map_err(|error| error.to_string())?,
    };
    Ok(Some(origin))
}

#[pg_extern(schema = "df")]
pub fn validate_installation() -> bool {
    let database = Spi::get_one::<String>("SELECT pg_catalog.current_database()::pg_catalog.text")
        .unwrap_or_else(|error| pgrx::error!("Cannot identify installation database: {error}"));
    if database.as_deref() == Some(types::get_database().as_str()) {
        return true;
    }
    let state = types::backend_control_state(&types::postgres_connection_string())
        .unwrap_or_else(|error| pgrx::error!("{error}"));
    if !state.ready {
        pgrx::error!("pg_durable control installation unavailable or not ready");
    }
    true
}

pub(crate) struct Router {
    control: Arc<PgPool>,
    connection_options: PgConnectOptions,
}

pub(crate) struct Route {
    pub pool: Arc<PgPool>,
    pub database: Option<String>,
    pub origin: Option<Origin>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Route {
    pub async fn validate(&self, ctx: &duroxide::ActivityContext) -> Result<(), String> {
        retry_metadata!(
            ctx.cancelled(),
            self.validate_typed(false, MetadataLock::Standard)
        )
        .await
    }

    async fn validate_typed(
        &self,
        check_worker_grants: bool,
        lock: MetadataLock,
    ) -> Result<(), RoutingError> {
        if let Some(origin) = self.origin.as_ref() {
            let mut tx = begin_route_transaction(&self.pool, Some(origin))
                .await
                .map_err(|error| RoutingError::database("Origin admission unavailable", error))?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *tx)
                .await
                .map_err(|error| RoutingError::database("Origin admission isolation", error))?;
            lock.configure(&mut tx)
                .await
                .map_err(|error| RoutingError::database("Origin admission timeouts", error))?;
            lock_and_validate(&mut tx, origin)
                .await
                .map_err(|error| RoutingError::database("Origin admission unavailable", error))?;
            if check_worker_grants {
                crate::worker::validate_worker_privileges(&mut tx, false)
                    .await
                    .map_err(|e| {
                        RoutingError::Retryable(format!("Origin worker preflight failed: {e}"))
                    })?;
            }
            tx.rollback()
                .await
                .map_err(|error| RoutingError::database("Origin admission close failed", error))?;
        }
        Ok(())
    }

    pub async fn close(mut self) {
        if self.permit.is_some() {
            self.pool.close().await;
            self.permit.take();
        }
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            let pool = self.pool.clone();
            tokio::spawn(async move {
                pool.close().await;
                drop(permit);
            });
        }
    }
}

impl Router {
    pub fn new(control: Arc<PgPool>) -> Self {
        Self {
            control,
            connection_options: PgConnectOptions::from_str(&types::postgres_connection_string())
                .expect("valid worker connection configuration")
                .application_name(types::WORKER_MANAGEMENT_APPLICATION_NAME),
        }
    }

    pub async fn route(&self, ctx: &duroxide::ActivityContext) -> Result<Route, String> {
        retry_metadata!(
            ctx.cancelled(),
            self.route_typed(ctx.instance_id(), Admission::Wait)
        )
        .await
    }

    pub async fn route_typed(
        &self,
        engine_id: &str,
        admission: Admission,
    ) -> Result<Route, RoutingError> {
        let Some(origin) = Origin::from_engine_id(engine_id).map_err(RoutingError::Permanent)?
        else {
            return Ok(Route {
                pool: self.control.clone(),
                database: None,
                origin: None,
                permit: None,
            });
        };
        crate::worker::register_origin(&self.control, &origin)
            .await
            .map_err(|error| RoutingError::database("Register origin", error))?;
        self.connect_typed(&origin, admission).await
    }

    pub async fn connect(&self, origin: &Origin) -> Result<Route, String> {
        self.connect_typed(origin, Admission::Wait)
            .await
            .map_err(String::from)
    }

    async fn connect_typed(
        &self,
        origin: &Origin,
        admission: Admission,
    ) -> Result<Route, RoutingError> {
        let (permit, lock) = match admission {
            // The orchestration's durable timer waits without occupying a worker slot.
            Admission::GraphProbe => (
                origin_slots()
                    .try_acquire_owned()
                    .map_err(|error| match error {
                        TryAcquireError::NoPermits => RoutingError::AdmissionTimeout,
                        TryAcquireError::Closed => {
                            RoutingError::Retryable("Origin connection admission closed".into())
                        }
                    })?,
                MetadataLock::GraphProbe,
            ),
            Admission::Wait => (acquire_connections(1).await?, MetadataLock::Standard),
        };
        let (database, allowed): (String, bool) = sqlx::query_as(
            "SELECT datname, datallowconn FROM pg_catalog.pg_database
             WHERE oid OPERATOR(pg_catalog.=) $1::pg_catalog.int8::pg_catalog.oid",
        )
        .bind(i64::from(origin.database_oid))
        .fetch_optional(self.control.as_ref())
        .await
        .map_err(|error| RoutingError::database("Origin database lookup failed", error))?
        .ok_or_else(|| RoutingError::Permanent("Origin database removed".into()))?;
        if !allowed {
            return Err(RoutingError::Retryable(
                "Origin database connections disabled".into(),
            ));
        }
        // Admission opens the first connection through the same path as any
        // later reconnect after SQLx retires an idle session.
        let pool = self.database_pool(&database);
        let route = Route {
            pool: Arc::new(pool),
            database: Some(database),
            origin: Some(origin.clone()),
            permit: Some(permit),
        };
        route.validate_typed(true, lock).await?;
        Ok(route)
    }

    fn database_pool(&self, database: &str) -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy_with(self.connection_options.clone().database(database).options([
                ("search_path", "pg_catalog,pg_temp"),
                ("lock_timeout", "1500ms"),
                ("statement_timeout", "5s"),
            ]))
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) async fn metadata_test_connection(admin: &str, database: &str) -> PgConnection {
    let mut connection = types::connect_as_user(admin, Some(database)).await.unwrap();
    // These tests temporarily alter the same installation catalogs. pgrx runs
    // test functions concurrently, so serialize their DDL, not production work.
    sqlx::query("SELECT pg_catalog.pg_advisory_lock(401, 12)")
        .execute(&mut connection)
        .await
        .unwrap();
    connection
}

#[cfg(any(test, feature = "pg_test"))]
impl Route {
    /// A route without an identity check. Closing it leaves the pool open
    /// unless it has a permit.
    pub fn for_test(pool: &PgPool, permit: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            pool: Arc::new(pool.clone()),
            database: None,
            origin: None,
            permit,
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) async fn with_metadata_test_database<F, Fut>(admin: &str, shared_database: &str, test: F)
where
    F: FnOnce(String) -> Fut + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let mut connection = types::connect_as_user(admin, Some(shared_database))
        .await
        .unwrap();
    let database = format!("pgdf_metadata_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {database} TEMPLATE template0"))
        .execute(&mut connection)
        .await
        .unwrap();
    let private_database = database.clone();
    let admin = admin.to_owned();
    // A task catches assertion panics so committed counterfeit objects and open
    // connections cannot leave the private database behind on test failure.
    let result = tokio::task::LocalSet::new()
        .run_until(async move {
            tokio::task::spawn_local(async move {
                let mut setup = types::connect_as_user(&admin, Some(&private_database))
                    .await
                    .unwrap();
                sqlx::query("CREATE EXTENSION pg_durable")
                    .execute(&mut setup)
                    .await
                    .unwrap();
                setup.close().await.unwrap();
                test(private_database).await;
            })
            .await
        })
        .await;
    let cleanup = {
        let statement = format!("DROP DATABASE {database} WITH (FORCE)");
        let pending = sqlx::query(&statement).execute(&mut connection);
        tokio::pin!(pending);
        loop {
            tokio::select! {
                result = &mut pending => break result,
                // DROP waits for all backends, including this pg_test backend,
                // to acknowledge its storage-manager process-signal barrier.
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    pgrx::check_for_interrupts!();
                }
            }
        }
    };
    let close = connection.close().await;
    if let Err(error) = result {
        if let Err(cleanup_error) = cleanup {
            eprintln!("Cannot remove private metadata test database {database}: {cleanup_error}");
        }
        if let Err(close_error) = close {
            eprintln!("Cannot close metadata test cleanup connection: {close_error}");
        }
        if error.is_panic() {
            std::panic::resume_unwind(error.into_panic());
        }
        panic!("metadata test task failed: {error}");
    }
    cleanup.unwrap();
    close.unwrap();
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) async fn assert_shared_metadata_usable(admin: &str, database: &str) {
    let mut connection = types::connect_as_user(admin, Some(database)).await.unwrap();
    let mut tx = connection.begin().await.unwrap();
    let _: Uuid = sqlx::query_scalar("SELECT id FROM df._installation")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let instance: String = sqlx::query_scalar("SELECT df.start('SELECT 42')")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(instance.len(), 8);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM df.instances WHERE id = $1")
        .bind(&instance)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(count, 1);
    tx.rollback().await.unwrap();
    connection.close().await.unwrap();
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    #[pg_test]
    fn graph_probe_yields_when_origin_slots_are_full() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let pool = PgPool::connect_lazy(&types::postgres_connection_string()).unwrap();
                let router = Router::new(Arc::new(pool));
                let origin = Origin {
                    database_oid: 1,
                    installation_id: Uuid::nil(),
                };
                let held = acquire_connections(crate::MAX_ORIGIN_CONNECTIONS.get() as u32)
                    .await
                    .unwrap();
                let probe = router.connect_typed(&origin, Admission::GraphProbe);
                let ordinary = router.connect_typed(&origin, Admission::Wait);
                tokio::pin!(probe, ordinary);
                poll_fn(|cx| {
                    assert!(matches!(
                        probe.as_mut().poll(cx),
                        Poll::Ready(Err(RoutingError::AdmissionTimeout))
                    ));
                    assert!(ordinary.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(held);
            });
    }

    #[pg_test]
    fn metadata_test_database_cleanup_preserves_panics() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let shared_database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let database = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let created = database.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(with_metadata_test_database(
                &admin,
                &shared_database,
                move |name| async move {
                    *created.borrow_mut() = name;
                    panic!("metadata fixture cleanup canary");
                },
            ));
        }));
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"metadata fixture cleanup canary")
        );
        runtime.block_on(async {
            let mut connection = types::connect_as_user(&admin, Some(&shared_database))
                .await
                .unwrap();
            let name = database.borrow().clone();
            assert!(name.starts_with("pgdf_metadata_test_"));
            assert_ne!(name, shared_database);
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1)",
            )
            .bind(name)
            .fetch_one(&mut connection)
            .await
            .unwrap();
            assert!(!exists, "private database survived the assertion panic");
            connection.close().await.unwrap();
            assert_shared_metadata_usable(&admin, &shared_database).await;
        });
    }

    async fn current_origin(connection: &mut PgConnection) -> Origin {
        let (database_oid, installation_id): (i64, Uuid) = sqlx::query_as(
            "SELECT d.oid::bigint, i.id FROM pg_catalog.pg_database d CROSS JOIN df._installation i
             WHERE d.datname = pg_catalog.current_database()",
        )
        .fetch_one(connection)
        .await
        .unwrap();
        Origin {
            database_oid: u32::try_from(database_oid).unwrap(),
            installation_id,
        }
    }

    #[pg_test]
    fn origin_classifies_refused_logins_and_retries_execution_fence() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let shared = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let options = PgConnectOptions::from_str(&types::postgres_connection_string())
            .unwrap()
            .username(&admin)
            .database(&shared);
        let user = admin.clone();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
            with_metadata_test_database(&admin, &shared, move |database| async move {
                let control = PgPool::connect_with(options.clone()).await.unwrap();
                let router = Router { control: Arc::new(control), connection_options: options };
                let mut connection = types::connect_as_user(&user, Some(&database)).await.unwrap();
                let origin = current_origin(&mut connection).await;
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut connection).await.unwrap();
                let mut ddl = types::connect_as_user(&user, Some(&database)).await.unwrap();
                let mut lock = ddl.begin().await.unwrap();
                sqlx::query("LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *lock).await.unwrap();
                let release = async {
                    let mut first = None;
                    tokio::time::timeout(Duration::from_secs(8), async {
                        loop {
                            let started: Option<String> = sqlx::query_scalar(
                                "SELECT query_start::text FROM pg_stat_activity WHERE pid = $1
                                 AND wait_event_type = 'Lock' AND query LIKE 'LOCK TABLE ONLY df._installation%'",
                            ).bind(pid).fetch_optional(router.control.as_ref()).await.unwrap();
                            if let Some(started) = started {
                                if first.get_or_insert_with(|| started.clone()) != &started {
                                    break;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }).await.expect("no second execution fence attempt");
                    lock.rollback().await.unwrap();
                };
                let (result, ()) = tokio::join!(
                    validate_execution_connection(&mut connection, &origin, std::future::pending()),
                    release,
                );
                result.unwrap();
                #[cfg(any(feature = "pg17", feature = "pg18"))]
                {
                    sqlx::raw_sql(
                        "CREATE FUNCTION public.refuse_test_login() RETURNS event_trigger LANGUAGE plpgsql AS $$
                         BEGIN RAISE EXCEPTION 'test login refusal' USING ERRCODE = '55000'; END $$;
                         CREATE EVENT TRIGGER refuse_test_login ON login EXECUTE FUNCTION public.refuse_test_login()",
                    ).execute(&mut connection).await.unwrap();
                    assert!(matches!(router.connect_typed(&origin, Admission::Wait).await,
                        Err(RoutingError::Permanent(message)) if message.contains("test login refusal")));
                    sqlx::query("DROP EVENT TRIGGER refuse_test_login").execute(&mut connection).await.unwrap();
                }
                connection.close().await.unwrap();
                ddl.close().await.unwrap();

                let pool = router.database_pool(&database);
                sqlx::query(&format!("ALTER DATABASE {database} ALLOW_CONNECTIONS false"))
                    .execute(router.control.as_ref()).await.unwrap();
                let refused = pool.begin().await.unwrap_err();
                sqlx::query(&format!("ALTER DATABASE {database} ALLOW_CONNECTIONS true"))
                    .execute(router.control.as_ref()).await.unwrap();
                let error = origin_connection_error(&origin, refused);
                assert!(matches!(RoutingError::database("connect", error), RoutingError::Retryable(_)));
                begin_route_transaction(&pool, Some(&origin)).await.unwrap().rollback().await.unwrap();
                pool.close().await;
                router.control.close().await;
            })
        );
    }

    #[pg_test]
    fn metadata_attestation_rejects_counterfeits() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut connection = metadata_test_connection(&admin, &database).await;
            let origin = current_origin(&mut connection).await;
            let mut tx = connection.begin().await.unwrap();
            sqlx::raw_sql(
                "CREATE ROLE origin_untrusted_test;
                 CREATE FUNCTION public.origin_security_canary() RETURNS uuid
                 LANGUAGE plpgsql IMMUTABLE SECURITY INVOKER AS $fn$
                 BEGIN RAISE EXCEPTION 'ORIGIN_SECURITY_CANARY'; END $fn$",
            ).execute(&mut *tx).await.unwrap();
            let genuine = attest_metadata(&mut tx, &origin, MetadataScope::Graph).await.unwrap();
            for relation in ["_installation", "instances", "nodes"] {
                sqlx::query("SAVEPOINT counterfeit").execute(&mut *tx).await.unwrap();
                sqlx::raw_sql(&format!(
                    "ALTER TABLE df.{relation} RENAME TO original_metadata;
                     CREATE VIEW df.{relation} AS SELECT public.origin_security_canary() AS id"
                )).execute(&mut *tx).await.unwrap();
                // Prove the canary would execute if a data query were prepared.
                sqlx::query("SAVEPOINT positive_control").execute(&mut *tx).await.unwrap();
                let error = sqlx::query(&format!("SELECT id FROM df.{relation}"))
                    .fetch_all(&mut *tx).await.unwrap_err();
                assert!(error.to_string().contains("ORIGIN_SECURITY_CANARY"));
                sqlx::query("ROLLBACK TO positive_control").execute(&mut *tx).await.unwrap();
                let error = attest_metadata(&mut tx, &origin, MetadataScope::Graph).await.unwrap_err();
                assert!(matches!(error, sqlx::Error::Protocol(ref message) if message == REPLACED));
                // Also exercise the post-lock path with a prior genuine attestation.
                let error = lock_attested_metadata(&mut tx, &origin, &genuine).await.unwrap_err();
                assert!(matches!(error, sqlx::Error::Protocol(ref message) if message == REPLACED));
                sqlx::query(&format!("ALTER EXTENSION pg_durable ADD VIEW df.{relation}"))
                    .execute(&mut *tx).await.unwrap();
                let error = attest_metadata(&mut tx, &origin, MetadataScope::Graph).await.unwrap_err();
                assert!(matches!(error, sqlx::Error::Protocol(ref message) if message == REPLACED));
                sqlx::query("ROLLBACK TO counterfeit").execute(&mut *tx).await.unwrap();
            }
            for alteration in [
                "ALTER TABLE df._installation OWNER TO origin_untrusted_test",
                "ALTER SCHEMA df OWNER TO origin_untrusted_test",
                "ALTER EXTENSION pg_durable DROP TABLE df._installation",
                "ALTER TABLE df._installation RENAME COLUMN id TO old_id; ALTER TABLE df._installation ADD COLUMN id text",
                "ALTER TABLE df._installation SET UNLOGGED",
            ] {
                sqlx::query("SAVEPOINT altered").execute(&mut *tx).await.unwrap();
                sqlx::raw_sql(alteration).execute(&mut *tx).await.unwrap();
                assert!(attest_metadata(&mut tx, &origin, MetadataScope::Installation).await.is_err(), "{alteration}");
                sqlx::query("ROLLBACK TO altered").execute(&mut *tx).await.unwrap();
            }
            // ONLY prevents inherited rows from supplying a different UUID.
            sqlx::raw_sql(
                "CREATE TABLE public.origin_identity_child () INHERITS (df._installation);
                 INSERT INTO public.origin_identity_child(singleton, id)
                 VALUES (true, '00000000-0000-0000-0000-000000000001')",
            ).execute(&mut *tx).await.unwrap();
            let false_origin = Origin { installation_id: Uuid::from_u128(1), ..origin.clone() };
            assert!(!installation_matches(&mut tx, &false_origin).await.unwrap());
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }

    #[pg_test]
    fn metadata_post_lock_snapshot_detects_replacement_after_wait() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let shared_database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let test_admin = admin.clone();
            let test_shared_database = shared_database.clone();
            with_metadata_test_database(&admin, &shared_database, move |database| async move {
            let admin = test_admin;
            let mut admin_connection = types::connect_as_user(&admin, Some(&database)).await.unwrap();
            let mut reader = types::connect_as_user(&admin, Some(&database)).await.unwrap();
            let origin = current_origin(&mut admin_connection).await;
            let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut reader).await.unwrap();
            sqlx::raw_sql(
                "CREATE FUNCTION public.origin_wait_canary() RETURNS uuid
                 LANGUAGE plpgsql IMMUTABLE SECURITY INVOKER AS $fn$
                 BEGIN RAISE EXCEPTION 'ORIGIN_WAIT_CANARY'; END $fn$",
            ).execute(&mut admin_connection).await.unwrap();
            for isolation in ["READ COMMITTED", "REPEATABLE READ"] {
                for replacement in ["VIEW", "TABLE"] {
                let before = attest_metadata(&mut reader, &origin, MetadataScope::Installation).await.unwrap();
                let mut ddl = admin_connection.begin().await.unwrap();
                sqlx::query("ALTER TABLE df._installation RENAME TO original_identity")
                    .execute(&mut *ddl).await.unwrap();
                if replacement == "VIEW" {
                    sqlx::query("CREATE VIEW df._installation AS SELECT public.origin_wait_canary() AS id")
                        .execute(&mut *ddl).await.unwrap();
                } else {
                    sqlx::query("CREATE TABLE df._installation(id uuid)").execute(&mut *ddl).await.unwrap();
                    sqlx::query("INSERT INTO df._installation VALUES ($1)")
                        .bind(origin.installation_id).execute(&mut *ddl).await.unwrap();
                    sqlx::query("ALTER EXTENSION pg_durable ADD TABLE df._installation")
                        .execute(&mut *ddl).await.unwrap();
                }
                sqlx::query(&format!("BEGIN ISOLATION LEVEL {isolation} READ ONLY"))
                    .execute(&mut reader).await.unwrap();
                {
                let waiting = lock_attested_metadata(&mut reader, &origin, &before);
                tokio::pin!(waiting);
                let deadline = tokio::time::sleep(Duration::from_secs(5));
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        result = &mut waiting => panic!("lock did not wait: {result:?}"),
                        _ = &mut deadline => panic!("reader lock wait not observed"),
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {
                            let blocked: bool = sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks
                                 WHERE pid = $1 AND locktype = 'relation' AND NOT granted)",
                            ).bind(reader_pid).fetch_one(&mut *ddl).await.unwrap();
                            if blocked { break; }
                        }
                    }
                }
                ddl.commit().await.unwrap();
                let error = waiting.await.unwrap_err();
                assert!(matches!(error, sqlx::Error::Protocol(ref message) if message == REPLACED), "{error}");
                }
                assert_shared_metadata_usable(&admin, &test_shared_database).await;
                sqlx::query("ROLLBACK").execute(&mut reader).await.unwrap();
                if replacement == "TABLE" {
                    sqlx::query("ALTER EXTENSION pg_durable DROP TABLE df._installation")
                        .execute(&mut admin_connection).await.unwrap();
                }
                sqlx::raw_sql(&format!(
                    "DROP {replacement} df._installation;
                     ALTER TABLE df.original_identity RENAME TO _installation",
                )).execute(&mut admin_connection).await.unwrap();
                }
            }
            sqlx::query("DROP FUNCTION public.origin_wait_canary()").execute(&mut admin_connection).await.unwrap();
            reader.close().await.unwrap();
            admin_connection.close().await.unwrap();
            }).await;
        });
    }

    #[pg_test]
    fn execution_fence_preserves_autocommit_and_connection_identity() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut connection = metadata_test_connection(&admin, &database).await;
            let (oid, installation_id): (i64, Uuid) = sqlx::query_as(
                "SELECT d.oid::bigint, i.id FROM pg_catalog.pg_database d CROSS JOIN df._installation i
                 WHERE d.datname = pg_catalog.current_database()",
            ).fetch_one(&mut connection).await.unwrap();
            let origin = Origin { database_oid: u32::try_from(oid).unwrap(), installation_id };
            sqlx::raw_sql(
                "SET statement_timeout = '0'; SET lock_timeout = '0';
                 SET default_transaction_isolation = 'repeatable read';
                 CREATE TEMP TABLE origin_autocommit_probe(value integer)",
            ).execute(&mut connection).await.unwrap();
            let wrong_oid = Origin { database_oid: origin.database_oid + 1, ..origin.clone() };
            let wrong_installation = Origin { installation_id: Uuid::new_v4(), ..origin.clone() };
            for wrong in [wrong_oid, wrong_installation] {
                assert!(validate_execution_connection(&mut connection, &wrong, std::future::pending()).await.unwrap_err().contains(REPLACED));
                sqlx::query("VACUUM origin_autocommit_probe").execute(&mut connection).await.unwrap();
            }
            validate_execution_connection(&mut connection, &origin, std::future::pending()).await.unwrap();
            let held: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_catalog.pg_locks WHERE pid = pg_catalog.pg_backend_pid()
                 AND relation = 'df._installation'::regclass AND granted",
            ).fetch_one(&mut connection).await.unwrap();
            assert_eq!(held, 0);
            let settings: (String, String, String) = sqlx::query_as(
                "SELECT current_setting('transaction_isolation'), current_setting('statement_timeout'),
                    current_setting('lock_timeout')",
            ).fetch_one(&mut connection).await.unwrap();
            assert_eq!(settings, ("repeatable read".into(), "0".into(), "0".into()));
            sqlx::query("VACUUM origin_autocommit_probe").execute(&mut connection).await.unwrap();
            connection.close().await.unwrap();
        });
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[tokio::test]
    async fn metadata_retry_stops_on_confirmed_replacement() {
        let mut attempts = 0;
        let result = retry_metadata!(std::future::pending::<()>(), {
            attempts += 1;
            std::future::ready(match attempts {
                1 => Err(RoutingError::database("lookup", sqlx::Error::PoolTimedOut)),
                2 => Err(RoutingError::database(
                    "identity",
                    sqlx::Error::Protocol(REPLACED.into()),
                )),
                _ => Ok(()),
            })
        })
        .await;
        assert!(result.unwrap_err().contains(REPLACED));
    }

    #[tokio::test]
    async fn routing_retries_locks_but_not_admission_timeouts() {
        let mut attempts = 0;
        let result = retry_metadata!(std::future::pending::<()>(), {
            attempts += 1;
            std::future::ready(match attempts {
                1 => Err(RoutingError::Locked("busy".into())),
                2 => Err(RoutingError::AdmissionTimeout),
                _ => Ok(()),
            })
        })
        .await;
        assert_eq!(attempts, 2);
        assert_eq!(
            result.unwrap_err(),
            String::from(RoutingError::AdmissionTimeout)
        );
    }

    #[tokio::test]
    async fn metadata_retry_stops_on_cancellation() {
        let cancelled = tokio::sync::Notify::new();
        let mut attempts = 0;
        let result = retry_metadata!(cancelled.notified(), {
            attempts += 1;
            cancelled.notify_one();
            std::future::ready(Err::<(), _>(RoutingError::Retryable("busy".into())))
        })
        .await;
        assert!(result.unwrap_err().contains("cancelled"));
        assert_eq!(attempts, 1);

        let result = retry_metadata!(std::future::ready(()), {
            attempts += 1;
            std::future::ready(Ok::<_, RoutingError>(()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn routing_errors_preserve_admission_classification() {
        assert!(matches!(
            RoutingError::database("lookup", sqlx::Error::PoolTimedOut),
            RoutingError::Retryable(_)
        ));
        assert!(matches!(
            RoutingError::database("identity", sqlx::Error::Protocol(REPLACED.into())),
            RoutingError::Permanent(_)
        ));
    }

    #[test]
    fn batch_identity_mapping_preserves_legacy_and_satellite_ids() {
        let origin = Origin {
            database_oid: 42,
            installation_id: Uuid::from_u128(7),
        };
        for n in 0..1000 {
            let local_id = format!("{n:08x}");
            assert_eq!(engine_id_for_origin(None, &local_id), local_id);
            assert_eq!(
                engine_id_for_origin(Some(&origin), &local_id),
                format!("pgdf-42-00000000000000000000000000000007-{local_id}")
            );
        }
    }

    #[test]
    fn multi_database_identity_preserves_child_routing() {
        let origin = Origin {
            database_oid: 42,
            installation_id: Uuid::from_u128(7),
        };
        let engine_id = origin.engine_id("deadbeef");
        assert_eq!(Origin::from_engine_id(&engine_id), Ok(Some(origin.clone())));
        assert_eq!(
            Origin::from_engine_id(&format!("{engine_id}::2::cafebabe::3::12345678")),
            Ok(Some(origin))
        );
    }

    #[test]
    fn multi_database_identity_is_scoped_to_installation_and_database() {
        let origin = Origin {
            database_oid: 42,
            installation_id: Uuid::from_u128(7),
        };
        let other_database = Origin {
            database_oid: 43,
            ..origin.clone()
        };
        let recreated = Origin {
            installation_id: Uuid::from_u128(8),
            ..origin.clone()
        };
        assert_ne!(
            origin.engine_id("deadbeef"),
            other_database.engine_id("deadbeef")
        );
        assert_ne!(
            origin.engine_id("deadbeef"),
            recreated.engine_id("deadbeef")
        );
        assert_eq!(Origin::from_engine_id("deadbeef"), Ok(None));
        assert_eq!(Origin::from_engine_id("deadbeef::1::cafebabe"), Ok(None));
        assert!(Origin::from_engine_id("pgdf-bad").is_err());
    }
}
