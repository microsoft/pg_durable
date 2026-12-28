// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! Background worker for pg_durable
//!
//! This module sets up and runs the Duroxide background worker that processes
//! durable functions.

use pgrx::bgworkers::*;
use pgrx::prelude::*;
use sqlx::Connection;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use duroxide::runtime;
use duroxide::{Client, InstanceFilter};
use duroxide_pg::PostgresProvider;
use tokio::time::Instant;
use tracing_subscriber::EnvFilter;

use crate::origin::{Origin, Router};
use crate::registry::{create_activity_registry, create_orchestration_registry};
use crate::ssrf::{DomainAllowlist, HttpPolicy};
use crate::types::{
    get_heartbeat_interval, get_max_duroxide_connections, get_max_management_connections,
    get_max_user_connections, get_reconcile_interval, get_retention_days,
    postgres_connection_string, resolve_duroxide_schema_pool, worker_provider_config,
    WORKER_MANAGEMENT_APPLICATION_NAME, WORKER_POLL_APPLICATION_NAME,
};

const RETENTION_PER_ROLE: i64 = 10_000;
const RETENTION_PER_DATABASE: i64 = 100_000;
const RETENTION_MAX_ROLE_KEYS: i64 = 4_096;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExpiredDeletion {
    pub instances_deleted: i64,
    pub nodes_deleted: i64,
    /// Ids of the df.instances rows this deletion removed.
    pub deleted_ids: Vec<String>,
}

/// Initialize tracing subscriber for duroxide logs.
/// Must be called before Runtime::start_with_store() to capture all logs.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("warn,duroxide::orchestration=info,duroxide::activity=info,sqlx_postgres::options::pgpass=error")
    });

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false) // Disable ANSI colors since logs go to file
        .try_init();
}

/// Initialize the background worker
pub fn register_background_worker() {
    BackgroundWorkerBuilder::new("pg_durable_worker")
        .set_function("duroxide_worker_main")
        .set_library("pg_durable")
        .set_argument(0i32.into_datum())
        .enable_shmem_access(None)
        .set_start_time(BgWorkerStartTime::RecoveryFinished)
        .set_restart_time(Some(Duration::from_secs(5)))
        .load();
}

/// Check if PostgreSQL has requested shutdown
fn is_shutdown_requested() -> bool {
    unsafe {
        std::ptr::read_volatile(std::ptr::addr_of!(pgrx::pg_sys::ShutdownRequestPending)) != 0
    }
}

/// Returns a future that resolves once PostgreSQL signals a shutdown.
///
/// Polls `is_shutdown_requested()` at 100 ms intervals; suitable for use in
/// `tokio::select!` branches where we want to break out of a sleep early when
/// a shutdown arrives.
async fn wait_for_shutdown() {
    loop {
        if is_shutdown_requested() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Runs a sqlx operation unless PostgreSQL requests shutdown first, in which case
/// it fails with `PoolClosed`. A shutting-down server refuses new connections,
/// and sqlx retries them until the pool's acquire timeout, which would otherwise
/// hold up the worker's exit.
async fn unless_shutdown<T>(
    operation: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    tokio::select! {
        result = operation => result,
        _ = wait_for_shutdown() => Err(sqlx::Error::PoolClosed),
    }
}

/// Main duroxide background worker
#[pg_guard]
#[no_mangle]
pub extern "C-unwind" fn duroxide_worker_main(_arg: pg_sys::Datum) {
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP | SignalWakeFlags::SIGTERM);

    // Initialize tracing before duroxide runtime to capture all logs including startup
    init_tracing();

    log!("pg_durable: duroxide background worker starting...");

    let configured_domains = crate::HTTP_ALLOWED_DOMAINS
        .get()
        .unwrap_or_else(|| error!("pg_durable.http_allowed_domains must not be NULL"));
    let http_policy = Arc::new(HttpPolicy {
        security: crate::HTTP_SECURITY.get(),
        allowed_domains: DomainAllowlist::try_from(configured_domains.as_c_str()).unwrap_or_else(
            |err| error!("invalid value for parameter \"pg_durable.http_allowed_domains\": {err}"),
        ),
    });

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log!("pg_durable: failed to create tokio runtime: {}", e);
            return;
        }
    };

    rt.block_on(async {
        run_duroxide_runtime(http_policy).await;
    });

    // All async cleanup (pool closes, runtime shutdown) is performed inside
    // run_duroxide_runtime() above before it returns.  Use shutdown_background()
    // so we do not block waiting for any remaining Tokio blocking-pool threads
    // that were spawned by SQLx during initialization (e.g. pgpass file reads).
    // The BGW process is about to exit via proc_exit() anyway, so those threads
    // will be terminated by the OS regardless.
    rt.shutdown_background();
    log!("pg_durable: duroxide background worker terminated cleanly");
}

/// Run the duroxide runtime with proper shutdown handling
async fn run_duroxide_runtime(http_policy: Arc<HttpPolicy>) {
    const INIT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
    const SHUTDOWN_CHECK_INTERVAL: Duration = Duration::from_secs(1);
    // Paced so that a persistently mismatching epoch cannot spin on full runtime
    // initialization (migrations, provider construction, dispatcher startup).
    const STALE_RUNTIME_RETRY_INTERVAL: Duration = Duration::from_secs(1);
    let heartbeat_interval = get_heartbeat_interval();

    let pg_conn_str = postgres_connection_string();
    log!(
        "pg_durable: background worker connected to PostgreSQL at {}",
        pg_conn_str,
    );

    // Validate connection limit GUCs at startup
    let mgmt_conns = get_max_management_connections();
    let duroxide_conns = get_max_duroxide_connections();
    let user_conns = get_max_user_connections();

    if duroxide_conns < 2 {
        log!(
            "pg_durable: max_duroxide_connections={} is below minimum 2 \
             (listener requires at least 1 slot). Worker refusing to start.",
            duroxide_conns
        );
        return;
    }

    if mgmt_conns == 1 {
        log!(
            "pg_durable: WARNING — max_management_connections=1 leaves no headroom; \
             consider increasing to at least 2"
        );
    }

    log!(
        "pg_durable: connection budget — management={}, duroxide={}, user={}",
        mgmt_conns,
        duroxide_conns,
        user_conns
    );

    let Some(mgmt_pool) =
        connect_worker_pool(&pg_conn_str, WORKER_MANAGEMENT_APPLICATION_NAME, mgmt_conns).await
    else {
        return;
    };

    // Dedicated polling pool: a separate 1-connection pool used exclusively for
    // extension-existence checks and epoch sentinel heartbeats. This isolation
    // prevents activity work (graph loading, status updates) from starving the
    // health-check loop and causing spurious runtime shutdowns under high load.
    let Some(poll_pool) = connect_worker_pool(&pg_conn_str, WORKER_POLL_APPLICATION_NAME, 1).await
    else {
        mgmt_pool.close().await;
        return;
    };

    let mut readiness_retry_interval = INIT_RETRY_INTERVAL;
    loop {
        if is_shutdown_requested() {
            log!("pg_durable: shutdown requested, exiting");
            break;
        }

        if !wait_for_extension_creation(&poll_pool, heartbeat_interval).await {
            break;
        }

        // Capture the extension epoch identity BEFORE anything else reads the
        // extension's objects. Everything below — schema resolution, migration,
        // runtime construction, readiness publication — must describe this one
        // epoch, so a DROP/CREATE at any point after this line has to be caught
        // rather than silently certified.
        let epoch_oid = match capture_extension_epoch(&poll_pool).await {
            Ok(Some(oid)) => oid,
            Ok(None) => {
                // Dropped between the existence poll and here; go back to waiting.
                continue;
            }
            Err(e) => {
                log!(
                    "pg_durable: failed to read extension epoch (will retry): {}",
                    e
                );
                if !sleep_or_shutdown(INIT_RETRY_INTERVAL).await {
                    break;
                }
                continue;
            }
        };

        // Provider construction retries its connections for up to 30 s, so a fast
        // shutdown that arrives during initialization must not wait for it.
        // Dropping the initialization is safe: the process exits after shutdown,
        // and PostgreSQL rolls back any transaction left unfinished.
        let initialized = tokio::select! {
            initialized = initialize_duroxide_runtime(
                &pg_conn_str,
                &mgmt_pool,
                epoch_oid,
                &http_policy,
            ) => initialized,
            _ = wait_for_shutdown() => {
                log!("pg_durable: shutdown requested during initialization");
                break;
            }
        };
        let (duroxide_runtime, duroxide_store) = match initialized {
            Ok(runtime) => runtime,
            Err(error) => {
                log!(
                    "pg_durable: worker initialization failed (will retry in {}s): {}",
                    readiness_retry_interval.as_secs(),
                    error
                );
                if !sleep_or_shutdown(readiness_retry_interval).await {
                    break;
                }
                readiness_retry_interval = next_initialization_retry(readiness_retry_interval);
                continue;
            }
        };
        readiness_retry_interval = INIT_RETRY_INTERVAL;

        // Test-only pause that widens the window between runtime initialization
        // and epoch revalidation so a regression test can drop/recreate the
        // extension deterministically. Compiled out unless `test-hooks` is on.
        test_pause(
            "PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS",
            "before epoch revalidation",
        )
        .await;

        // Revalidate the epoch AFTER initialization. If the extension was
        // dropped/recreated during init, tear down this now-stale runtime and
        // retry against the current epoch, so a runtime bound to provider
        // objects that no longer exist is never certified.
        if extension_epoch_replaced(&poll_pool, epoch_oid).await {
            log!(
                "pg_durable: extension replaced during initialization — \
                 tearing down stale runtime and retrying"
            );
            teardown_runtime(duroxide_runtime, duroxide_store).await;
            if !sleep_or_shutdown(STALE_RUNTIME_RETRY_INTERVAL).await {
                break;
            }
            continue;
        }

        // Write a sentinel so we can detect drop+recreate even if the
        // extension is always present in pg_extension between polls.
        let epoch_id = match write_epoch_sentinel(&poll_pool).await {
            Ok(id) => {
                log!("pg_durable: epoch sentinel written ({})", id);
                Some(id)
            }
            Err(e) => {
                log!("pg_durable: failed to write epoch sentinel: {} — falling back to extension-exists polling", e);
                None
            }
        };

        // Final epoch check after readiness/sentinel writes and before entering the
        // processing loop. A drop/recreate in this narrow window would have written
        // the readiness record and sentinel into the new epoch's `df` schema, so the
        // processing loop's sentinel check could not detect the replacement. Catch it
        // here: tear down and retry against the current epoch.
        if extension_epoch_replaced(&poll_pool, epoch_oid).await {
            log!(
                "pg_durable: extension replaced after readiness publication — \
                 tearing down stale runtime and retrying"
            );
            teardown_runtime(duroxide_runtime, duroxide_store).await;
            if !sleep_or_shutdown(STALE_RUNTIME_RETRY_INTERVAL).await {
                break;
            }
            continue;
        }

        run_until_extension_dropped_or_shutdown(
            &poll_pool,
            &mgmt_pool,
            duroxide_runtime,
            duroxide_store,
            heartbeat_interval,
            SHUTDOWN_CHECK_INTERVAL,
            epoch_id.as_deref(),
        )
        .await;
    }

    // Mark the shared pools closed and briefly poll their close futures so
    // maintenance tasks and pending acquisitions observe shutdown. In-flight
    // queries may not return connections while PostgreSQL is terminating its
    // backends, so the BGW process exit performs the final cleanup.
    const POOL_CLOSE_GRACE: Duration = Duration::from_millis(100);
    let _ = tokio::join!(
        tokio::time::timeout(POOL_CLOSE_GRACE, mgmt_pool.close()),
        tokio::time::timeout(POOL_CLOSE_GRACE, poll_pool.close()),
    );
}

async fn wait_for_extension_creation(poll_pool: &sqlx::PgPool, poll_interval: Duration) -> bool {
    log!("pg_durable: waiting for CREATE EXTENSION pg_durable...");

    loop {
        if is_shutdown_requested() {
            log!("pg_durable: shutdown requested while waiting for extension");
            return false;
        }

        if check_extension_exists(poll_pool).await {
            log!("pg_durable: extension detected, proceeding with initialization");
            return true;
        }

        // Sleep interruptibly so shutdown does not wait the full poll_interval.
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            _ = wait_for_shutdown() => {
                log!("pg_durable: shutdown requested while waiting for extension");
                return false;
            }
        }
    }
}

async fn check_extension_exists(pool: &sqlx::PgPool) -> bool {
    let result: Result<(bool,), sqlx::Error> = unless_shutdown(
        sqlx::query_as("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_extension WHERE extname OPERATOR(pg_catalog.=) 'pg_durable')")
            .fetch_one(pool),
    )
    .await;

    result.map(|(exists,)| exists).unwrap_or(false)
}

/// Identifies a single extension install ("epoch"). `pg_extension.oid` is a fresh
/// value for every CREATE EXTENSION, so it changes across a DROP/CREATE cycle even
/// when the extension appears continuously present between polls.
///
/// `Ok(None)` means the extension is absent; `Err` means the epoch is unknown.
/// Callers must keep those cases distinct — see `extension_epoch_replaced`.
async fn capture_extension_epoch(pool: &sqlx::PgPool) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(i64,)> = unless_shutdown(
        sqlx::query_as("SELECT oid::pg_catalog.int8 FROM pg_catalog.pg_extension WHERE extname OPERATOR(pg_catalog.=) 'pg_durable'")
            .fetch_optional(pool),
    )
    .await?;

    Ok(row.map(|(oid,)| oid))
}

/// True only when the extension is *known* to have been replaced since `captured`.
///
/// A failed read reports "not replaced": the poll pool holds a single connection,
/// and treating a transient error as a replacement would discard a healthy runtime
/// and repeat the whole initialization. The epoch sentinel poll in the processing
/// loop already detects a genuine replacement, at far lower cost.
async fn extension_epoch_replaced(pool: &sqlx::PgPool, captured: i64) -> bool {
    match capture_extension_epoch(pool).await {
        Ok(Some(current)) if current == captured => false,
        Ok(current) => {
            log!(
                "pg_durable: extension epoch changed (captured={}, current={:?})",
                captured,
                current
            );
            true
        }
        Err(e) => {
            log!(
                "pg_durable: could not read extension epoch ({}) — assuming unchanged",
                e
            );
            false
        }
    }
}

/// Interruptible sleep. Returns false when shutdown was requested during the wait.
async fn sleep_or_shutdown(duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = wait_for_shutdown() => false,
    }
}

fn next_initialization_retry(current: Duration) -> Duration {
    current.saturating_mul(2).min(Duration::from_secs(60))
}

async fn connect_worker_pool(
    database_url: &str,
    application_name: &str,
    max_connections: u32,
) -> Option<sqlx::PgPool> {
    let url = crate::types::connection_url_with_application_name(database_url, application_name);
    let mut delay = Duration::from_secs(1);
    while !is_shutdown_requested() {
        test_pause(
            "PG_DURABLE_TEST_PAUSE_BEFORE_POOL_MS",
            "before worker pool connection",
        )
        .await;
        let connect = sqlx::postgres::PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url);
        match unless_shutdown(connect).await {
            Ok(pool) => return Some(pool),
            Err(_) if is_shutdown_requested() => break,
            Err(error) => log!(
                "pg_durable: failed to create {application_name} pool (will retry in {}s): {error}",
                delay.as_secs()
            ),
        }
        if !sleep_or_shutdown(delay).await {
            break;
        }
        delay = next_initialization_retry(delay);
    }
    None
}

/// Test-only hook: when the environment variable `variable` is set to a positive
/// integer, sleep that many milliseconds, or until shutdown is requested, at a
/// fixed point of worker startup:
///
/// - `PG_DURABLE_TEST_PAUSE_BEFORE_POOL_MS`, after the retry loop's shutdown
///   check, lets `scripts/test-shutdown.sh` stop the server just as the worker
///   attempts to connect its first pool.
/// - `PG_DURABLE_TEST_PAUSE_BEFORE_PROVIDER_MS`, just before provider
///   construction, lets `scripts/test-shutdown.sh` request a shutdown while the
///   worker is initializing.
/// - `PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS`, between runtime initialization and
///   epoch revalidation, lets `scripts/test-epoch-race.sh` DROP/CREATE the
///   extension mid-initialization and exercise the stale-runtime detection path,
///   and lets `scripts/test-shutdown.sh` request a shutdown before readiness.
///
/// Gated behind the `test-hooks` feature so a shipped build cannot be stalled by
/// its process environment.
#[cfg(feature = "test-hooks")]
async fn test_pause(variable: &str, point: &str) {
    if let Ok(val) = std::env::var(variable) {
        if let Ok(ms) = val.parse::<u64>() {
            if ms > 0 {
                log!("pg_durable: TEST hook — pausing {}ms {}", ms, point);
                sleep_or_shutdown(Duration::from_millis(ms)).await;
            }
        }
    }
}

#[cfg(not(feature = "test-hooks"))]
async fn test_pause(_variable: &str, _point: &str) {}

/// Returns true if the `duroxide` schema exists AND is owned by the `pg_durable`
/// extension (dependency type 'e' in pg_depend).
///
/// This prevents the BGW from running ApplyAll into an attacker-crafted schema
/// that happens to be named "duroxide" but was not created by CREATE EXTENSION.
async fn check_duroxide_schema_owned(pool: &sqlx::PgPool, schema_name: &str) -> bool {
    let result: Result<(bool,), sqlx::Error> = sqlx::query_as(
        "SELECT EXISTS (
            SELECT 1
            FROM pg_catalog.pg_namespace n
            JOIN pg_catalog.pg_depend d
                ON d.objid OPERATOR(pg_catalog.=) n.oid
                AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_namespace'::pg_catalog.regclass
                AND d.deptype OPERATOR(pg_catalog.=) 'e'
            JOIN pg_catalog.pg_extension e
                ON e.oid OPERATOR(pg_catalog.=) d.refobjid
                AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
            WHERE n.nspname OPERATOR(pg_catalog.=) $1
        )",
    )
    .bind(schema_name)
    .fetch_one(pool)
    .await;

    result.map(|(owned,)| owned).unwrap_or(false)
}

/// Release all objects inside the `duroxide` schema that are still owned by the
/// `pg_durable` extension, so that migration scripts (which use DROP/CREATE FUNCTION)
/// can run without hitting "cannot drop … because extension pg_durable requires it".
///
/// This is a no-op on fresh installs (nothing is extension-owned inside duroxide beyond
/// the schema namespace itself). On upgrades from v0.1.1 — where CREATE EXTENSION
/// embedded the full duroxide DDL — this de-registers those embedded objects from
/// the extension before the BGW applies any new migrations.
async fn release_extension_owned_duroxide_objects(
    pool: &sqlx::PgPool,
    schema_name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        r#"DO $$
DECLARE
    r pg_catalog.record;
BEGIN
    -- Release triggers before their functions: ALTER EXTENSION DROP TRIGGER only
    -- removes the pg_depend row; the trigger itself stays on the table.  Must
    -- precede the function loop so that CASCADE on function drops doesn't error
    -- trying to drop a still-extension-owned trigger.
    FOR r IN
        SELECT pg_catalog.quote_ident(t.tgname) AS trigger_name,
               pg_catalog.quote_ident(n.nspname) OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) pg_catalog.quote_ident(c.relname) AS table_name
        FROM pg_catalog.pg_trigger t
        JOIN pg_catalog.pg_class c     ON c.oid OPERATOR(pg_catalog.=) t.tgrelid
        JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
        JOIN pg_catalog.pg_depend d
            ON d.objid OPERATOR(pg_catalog.=) t.oid
            AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_trigger'::pg_catalog.regclass
            AND d.deptype OPERATOR(pg_catalog.=) 'e'
        JOIN pg_catalog.pg_extension e
            ON e.oid OPERATOR(pg_catalog.=) d.refobjid
            AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
        WHERE n.nspname OPERATOR(pg_catalog.=) '{schema}'
    LOOP
        EXECUTE 'ALTER EXTENSION pg_durable DROP TRIGGER '
                OPERATOR(pg_catalog.||) r.trigger_name OPERATOR(pg_catalog.||) ' ON ' OPERATOR(pg_catalog.||) r.table_name;
    END LOOP;

    -- Release functions (regular, window, and procedures)
    FOR r IN
        SELECT p.oid::pg_catalog.regprocedure::pg_catalog.text AS sig
        FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) p.pronamespace
        JOIN pg_catalog.pg_depend d
            ON d.objid OPERATOR(pg_catalog.=) p.oid
            AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_proc'::pg_catalog.regclass
            AND d.deptype OPERATOR(pg_catalog.=) 'e'
        JOIN pg_catalog.pg_extension e
            ON e.oid OPERATOR(pg_catalog.=) d.refobjid
            AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
        WHERE n.nspname OPERATOR(pg_catalog.=) '{schema}'
    LOOP
        EXECUTE 'ALTER EXTENSION pg_durable DROP FUNCTION ' OPERATOR(pg_catalog.||) r.sig;
    END LOOP;

    -- Release tables
    FOR r IN
        SELECT pg_catalog.quote_ident(n.nspname) OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) pg_catalog.quote_ident(c.relname) AS name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
        JOIN pg_catalog.pg_depend d
            ON d.objid OPERATOR(pg_catalog.=) c.oid
            AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
            AND d.deptype OPERATOR(pg_catalog.=) 'e'
        JOIN pg_catalog.pg_extension e
            ON e.oid OPERATOR(pg_catalog.=) d.refobjid
            AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
        WHERE n.nspname OPERATOR(pg_catalog.=) '{schema}' AND c.relkind OPERATOR(pg_catalog.=) 'r'
    LOOP
        EXECUTE 'ALTER EXTENSION pg_durable DROP TABLE ' OPERATOR(pg_catalog.||) r.name;
    END LOOP;

    -- Release indexes: must be de-registered before migration scripts can
    -- DROP them; PostgreSQL rejects DROP INDEX (even with IF EXISTS) when the
    -- index is still an extension member.
    FOR r IN
        SELECT pg_catalog.quote_ident(n.nspname) OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) pg_catalog.quote_ident(c.relname) AS name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
        JOIN pg_catalog.pg_depend d
            ON d.objid OPERATOR(pg_catalog.=) c.oid
            AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
            AND d.deptype OPERATOR(pg_catalog.=) 'e'
        JOIN pg_catalog.pg_extension e
            ON e.oid OPERATOR(pg_catalog.=) d.refobjid
            AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
        WHERE n.nspname OPERATOR(pg_catalog.=) '{schema}' AND c.relkind OPERATOR(pg_catalog.=) 'i'
    LOOP
        EXECUTE 'ALTER EXTENSION pg_durable DROP INDEX ' OPERATOR(pg_catalog.||) r.name;
    END LOOP;

    -- Release sequences
    FOR r IN
        SELECT pg_catalog.quote_ident(n.nspname) OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) pg_catalog.quote_ident(c.relname) AS name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
        JOIN pg_catalog.pg_depend d
            ON d.objid OPERATOR(pg_catalog.=) c.oid
            AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
            AND d.deptype OPERATOR(pg_catalog.=) 'e'
        JOIN pg_catalog.pg_extension e
            ON e.oid OPERATOR(pg_catalog.=) d.refobjid
            AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
        WHERE n.nspname OPERATOR(pg_catalog.=) '{schema}' AND c.relkind OPERATOR(pg_catalog.=) 'S'
    LOOP
        EXECUTE 'ALTER EXTENSION pg_durable DROP SEQUENCE ' OPERATOR(pg_catalog.||) r.name;
    END LOOP;
END $$"#,
        schema = schema_name
    ))
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns true if any object inside the `duroxide` schema (other than the
/// schema namespace entry itself) is still registered as an extension member.
/// Used to short-circuit `release_extension_owned_duroxide_objects` on the
/// common path (fresh 0.2.0 installs and all restarts after the first upgrade).
async fn has_extension_owned_duroxide_objects(
    pool: &sqlx::PgPool,
    schema_name: &str,
) -> Result<bool, sqlx::Error> {
    let result: Result<(bool,), sqlx::Error> = sqlx::query_as(
        "SELECT EXISTS (
            SELECT 1
            FROM pg_catalog.pg_depend d
            JOIN pg_catalog.pg_extension e ON e.oid OPERATOR(pg_catalog.=) d.refobjid AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
            JOIN pg_catalog.pg_class c     ON c.oid OPERATOR(pg_catalog.=) d.objid
            JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace AND n.nspname OPERATOR(pg_catalog.=) $1
            WHERE d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass AND d.deptype OPERATOR(pg_catalog.=) 'e'
            UNION ALL
            SELECT 1
            FROM pg_catalog.pg_depend d
            JOIN pg_catalog.pg_extension e ON e.oid OPERATOR(pg_catalog.=) d.refobjid AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
            JOIN pg_catalog.pg_proc p      ON p.oid OPERATOR(pg_catalog.=) d.objid
            JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) p.pronamespace AND n.nspname OPERATOR(pg_catalog.=) $1
            WHERE d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_proc'::pg_catalog.regclass AND d.deptype OPERATOR(pg_catalog.=) 'e'
            UNION ALL
            SELECT 1
            FROM pg_catalog.pg_depend d
            JOIN pg_catalog.pg_extension e ON e.oid OPERATOR(pg_catalog.=) d.refobjid AND e.extname OPERATOR(pg_catalog.=) 'pg_durable'
            JOIN pg_catalog.pg_trigger t   ON t.oid OPERATOR(pg_catalog.=) d.objid
            JOIN pg_catalog.pg_class c     ON c.oid OPERATOR(pg_catalog.=) t.tgrelid
            JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace AND n.nspname OPERATOR(pg_catalog.=) $1
            WHERE d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_trigger'::pg_catalog.regclass AND d.deptype OPERATOR(pg_catalog.=) 'e'
        )",
    )
    .bind(schema_name)
    .fetch_one(pool)
    .await;
    result.map(|(owned,)| owned)
}

/// Return whether the session is a superuser after checking its login, identity and access.
async fn validate_worker_identity(
    conn: &mut sqlx::PgConnection,
    expected: &str,
) -> Result<bool, String> {
    let (name, can_login, superuser, bypass_rls, can_connect): (String, bool, bool, bool, bool) =
        sqlx::query_as(
            "SELECT rolname, rolcanlogin, rolsuper, rolbypassrls,
                    pg_catalog.has_database_privilege(CURRENT_USER, pg_catalog.current_database(), 'CONNECT')
             FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) CURRENT_USER
             AND rolname OPERATOR(pg_catalog.=) SESSION_USER",
        )
        .fetch_one(conn)
        .await
        .map_err(|error| format!("Worker identity check failed: {error}"))?;
    if name != expected {
        return Err(format!(
            "Worker session uses role {name:?}, expected {expected:?}"
        ));
    }
    if !can_login {
        return Err(format!("Worker role {name:?} requires LOGIN"));
    }
    if !superuser && !bypass_rls {
        return Err(format!(
            "Worker role {name:?} requires BYPASSRLS or SUPERUSER"
        ));
    }
    if !can_connect {
        return Err(format!(
            "Worker role {name:?} requires CONNECT on its database"
        ));
    }
    Ok(superuser)
}

pub(crate) async fn validate_worker_privileges(
    conn: &mut sqlx::PgConnection,
    control: bool,
) -> Result<(), String> {
    // Avoid a table/column ACL scan on every origin connection when the
    // operator uses the default superuser, which bypasses those checks.
    if validate_worker_identity(conn, &crate::types::get_worker_role()).await? {
        return Ok(());
    }
    let query_error = |error| format!("Worker privilege check failed: {error}");
    let usage: bool =
        sqlx::query_scalar("SELECT pg_catalog.has_schema_privilege(CURRENT_USER, 'df', 'USAGE')")
            .fetch_one(&mut *conn)
            .await
            .map_err(query_error)?;
    if !usage {
        return Err("Worker role requires USAGE on schema df".to_string());
    }
    let missing: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.format('%s on %s', privilege, relation)
         FROM (VALUES
             ('df.instances', 'SELECT'), ('df.instances', 'DELETE'),
             ('df.nodes', 'SELECT'), ('df.nodes', 'DELETE'),
             ('df._worker_epoch', 'SELECT'), ('df._worker_epoch', 'INSERT'),
             ('df._worker_epoch', 'UPDATE'), ('df._worker_epoch', 'DELETE'),
             ('df._installation', 'SELECT')
         ) AS required(relation, privilege)
         WHERE ($1 OR relation OPERATOR(pg_catalog.<>) 'df._worker_epoch')
           AND (relation OPERATOR(pg_catalog.<>) 'df._installation'
                OR pg_catalog.to_regclass(relation) IS NOT NULL)
           AND NOT COALESCE(pg_catalog.has_table_privilege(
               CURRENT_USER, pg_catalog.to_regclass(relation), privilege), false)
         LIMIT 1",
    )
    .bind(control)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    if let Some(missing) = missing {
        return Err(format!("Worker role requires {missing}"));
    }
    // Only status_details is optional: it was added in 0.2.4.
    let missing: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.format('UPDATE (%I) on %s', required.column_name, required.relation)
         FROM (VALUES
             ('df.instances', 'status'), ('df.instances', 'updated_at'),
             ('df.instances', 'completed_at'), ('df.nodes', 'status'),
             ('df.nodes', 'result'), ('df.nodes', 'status_details'), ('df.nodes', 'updated_at')
         ) AS required(relation, column_name)
         LEFT JOIN pg_catalog.pg_attribute AS attribute
           ON attribute.attrelid OPERATOR(pg_catalog.=) pg_catalog.to_regclass(required.relation)
          AND attribute.attname OPERATOR(pg_catalog.=) required.column_name
          AND NOT attribute.attisdropped
         WHERE (attribute.attnum IS NULL AND required.column_name OPERATOR(pg_catalog.<>) 'status_details')
            OR NOT pg_catalog.has_column_privilege(
             CURRENT_USER, attribute.attrelid, attribute.attnum, 'UPDATE')
         LIMIT 1",
    )
    .fetch_optional(conn)
    .await
    .map_err(query_error)?;
    if let Some(missing) = missing {
        return Err(format!("Worker role requires {missing}"));
    }
    Ok(())
}

async fn validate_provider_privileges(
    pool: &sqlx::PgPool,
    schema_name: &str,
) -> Result<(), String> {
    let query_error = |error| format!("Worker privilege check failed: {error}");
    let can_create: bool = sqlx::query_scalar(
        "SELECT pg_catalog.has_database_privilege(CURRENT_USER, pg_catalog.current_database(), 'CREATE')",
    )
    .fetch_one(pool)
    .await
    .map_err(query_error)?;
    if !can_create {
        return Err("Worker role requires CREATE on the control database".to_string());
    }
    let owns_schema: Option<bool> = sqlx::query_scalar(
        "SELECT pg_catalog.pg_has_role(CURRENT_USER, nspowner, 'USAGE')
         FROM pg_catalog.pg_namespace WHERE nspname OPERATOR(pg_catalog.=) $1",
    )
    .bind(schema_name)
    .fetch_optional(pool)
    .await
    .map_err(query_error)?;
    if owns_schema != Some(true) {
        return Err(format!(
            "Worker role requires ownership of provider schema {schema_name:?}"
        ));
    }
    let missing_owner: Option<String> = sqlx::query_scalar(
        "SELECT object_name FROM (
             SELECT pg_catalog.format('%I.%I', namespace.nspname, relation.relname) AS object_name,
                    relation.relowner AS owner
             FROM pg_catalog.pg_class AS relation
             JOIN pg_catalog.pg_namespace AS namespace
               ON namespace.oid OPERATOR(pg_catalog.=) relation.relnamespace
             WHERE namespace.nspname OPERATOR(pg_catalog.=) $1
             UNION ALL
             SELECT function.oid::pg_catalog.regprocedure::pg_catalog.text, function.proowner
             FROM pg_catalog.pg_proc AS function
             JOIN pg_catalog.pg_namespace AS namespace
               ON namespace.oid OPERATOR(pg_catalog.=) function.pronamespace
             WHERE namespace.nspname OPERATOR(pg_catalog.=) $1
         ) AS provider_objects
         WHERE NOT pg_catalog.pg_has_role(CURRENT_USER, owner, 'USAGE')
         LIMIT 1",
    )
    .bind(schema_name)
    .fetch_optional(pool)
    .await
    .map_err(query_error)?;
    if let Some(object) = missing_owner {
        return Err(format!(
            "Worker role requires ownership of provider object {object}"
        ));
    }
    Ok(())
}

async fn initialize_duroxide_runtime(
    pg_conn_str: &str,
    mgmt_pool: &sqlx::PgPool,
    epoch_oid: i64,
    http_policy: &Arc<HttpPolicy>,
) -> Result<(Arc<runtime::Runtime>, Arc<PostgresProvider>), String> {
    log!("pg_durable: initializing duroxide runtime...");

    // Control duroxide provider pool size via env var (the only mechanism
    // without modifying duroxide-pg).
    //
    // SAFETY: The BGW tokio runtime uses new_current_thread() — no additional
    // OS threads are spawned. PostgreSQL's fork model means this process has no
    // other threads that could be reading the environment concurrently.
    unsafe {
        std::env::set_var(
            "DUROXIDE_PG_POOL_MAX",
            get_max_duroxide_connections().to_string(),
        );
    }

    // Create the user-execution semaphore once — the GUC is Postmaster-context
    // so the value never changes within a worker lifetime.
    let user_semaphore = Arc::new(tokio::sync::Semaphore::new(
        get_max_user_connections() as usize
    ));
    {
        let mut conn = mgmt_pool.acquire().await.map_err(|e| e.to_string())?;
        validate_worker_privileges(&mut conn, true).await?;
    }
    let schema = resolve_duroxide_schema_pool(mgmt_pool)
        .await
        .map_err(|e| format!("cannot resolve the control provider schema: {e}"))?;
    if !check_duroxide_schema_owned(mgmt_pool, &schema).await {
        return Err(format!(
            "provider schema {schema:?} is missing or not an extension member"
        ));
    }
    validate_provider_privileges(mgmt_pool, &schema).await?;
    if has_extension_owned_duroxide_objects(mgmt_pool, &schema)
        .await
        .map_err(|e| e.to_string())?
    {
        release_extension_owned_duroxide_objects(mgmt_pool, &schema).await.map_err(|e|
            format!("cannot release legacy provider extension members; initialize with the extension installer before changing worker roles: {e}"))?;
    }
    test_pause(
        "PG_DURABLE_TEST_PAUSE_BEFORE_PROVIDER_MS",
        "before provider construction",
    )
    .await;

    let store = Arc::new(
        PostgresProvider::new_with_config(worker_provider_config(pg_conn_str, &schema))
            .await
            .map_err(|e| format!("failed to create PostgreSQL store: {e}"))?,
    );

    // Resumed workflow SQL can call df.start(), which requires both the
    // submission ledger and current readiness before dispatch begins.
    if let Err(error) = write_worker_ready(mgmt_pool, &schema, epoch_oid).await {
        store.pool().close().await;
        return Err(format!("failed to write worker readiness record: {error}"));
    }

    // Reuse the management pool for activities (graph loading, status updates).
    // The former dedicated activity pool with its df.in_workflow hook is no
    // longer needed — connect_as_user() sets that flag independently.
    let activities = create_activity_registry(
        Arc::new(mgmt_pool.clone()),
        user_semaphore.clone(),
        http_policy.clone(),
    );
    let orchestrations = create_orchestration_registry();

    let store_for_client = store.clone();

    // pg_durable installs no metrics recorder, so nothing reads the runtime's
    // gauges, and refreshing them would cost provider queries that count every
    // instance, execution and history row each minute. tokio caps sleeps at
    // about 30 years, so this interval disables the refresh in practice.
    let options = runtime::RuntimeOptions {
        observability: runtime::ObservabilityConfig {
            gauge_poll_interval: Duration::MAX,
            ..Default::default()
        },
        ..Default::default()
    };
    let duroxide_runtime =
        runtime::Runtime::start_with_options(store, activities, orchestrations, options).await;

    log!("pg_durable: duroxide runtime started");
    Ok((duroxide_runtime, store_for_client))
}

/// Write the epoch sentinel after a successful runtime init.
/// Returns the generated epoch_id on success.
async fn write_epoch_sentinel(pool: &sqlx::PgPool) -> Result<String, sqlx::Error> {
    let epoch_id = uuid::Uuid::new_v4().to_string();
    unless_shutdown(sqlx::query("DELETE FROM df._worker_epoch").execute(pool)).await?;
    unless_shutdown(
        sqlx::query("INSERT INTO df._worker_epoch (epoch_id, started_at, last_seen_at) VALUES ($1::pg_catalog.uuid, pg_catalog.now(), pg_catalog.now())")
            .bind(&epoch_id)
            .execute(pool),
    )
    .await?;
    Ok(epoch_id)
}

/// Write the worker readiness record to `duroxide._worker_ready` after provider
/// initialization and before starting runtime dispatchers.
///
/// Creates the table if it does not yet exist (first run after fresh install
/// or extension re-create). Writes or updates the row only when the stored
/// `schema_version` differs from `WORKER_SCHEMA_VERSION`; if the row already
/// matches, it is left untouched so `initialized_at` reflects when the current
/// schema version was first established rather than the last BGW restart.
async fn write_worker_ready(
    pool: &sqlx::PgPool,
    schema_name: &str,
    epoch_oid: i64,
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '1500ms'")
        .execute(&mut *transaction)
        .await?;
    sqlx::query("LOCK TABLE df.instances, df.nodes IN ACCESS SHARE MODE")
        .execute(&mut *transaction)
        .await?;
    let current_epoch: Option<i64> = sqlx::query_scalar(
        "SELECT oid::pg_catalog.int8 FROM pg_catalog.pg_extension WHERE extname OPERATOR(pg_catalog.=) 'pg_durable'",
    )
    .fetch_optional(&mut *transaction)
    .await?;
    if current_epoch != Some(epoch_oid) {
        return Err(sqlx::Error::Protocol(
            "Control installation changed before readiness publication".to_string(),
        ));
    }
    let schema_name = format!("\"{}\"", schema_name.replace('"', "\"\""));
    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS {schema_name}._origins (
            database_oid pg_catalog.int8 NOT NULL,
            installation_id pg_catalog.uuid NOT NULL,
            PRIMARY KEY (database_oid, installation_id)
        )"
    ))
    .execute(&mut *transaction)
    .await?;
    sqlx::query(&format!("REVOKE ALL ON {schema_name}._origins FROM PUBLIC"))
        .execute(&mut *transaction)
        .await?;

    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS {schema_name}._submissions (
            instance_id pg_catalog.text PRIMARY KEY,
            origin pg_catalog.text NOT NULL,
            submitted_by pg_catalog.oid NOT NULL
        )"
    ))
    .execute(&mut *transaction)
    .await?;
    sqlx::query(&format!(
        "REVOKE ALL ON {schema_name}._submissions FROM PUBLIC"
    ))
    .execute(&mut *transaction)
    .await?;
    sqlx::query(&format!(
        "CREATE INDEX IF NOT EXISTS idx_submissions_owner
         ON {schema_name}._submissions (origin, submitted_by, instance_id)"
    ))
    .execute(&mut *transaction)
    .await?;

    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS {schema}._worker_ready (
            sentinel        pg_catalog.bool PRIMARY KEY DEFAULT TRUE,
            CONSTRAINT      only_one_sentinel CHECK (sentinel),
            schema_version  pg_catalog.int4 NOT NULL,
            initialized_at  pg_catalog.timestamptz NOT NULL DEFAULT pg_catalog.now()
        )",
        schema = schema_name
    ))
    .execute(&mut *transaction)
    .await?;

    // Allow non-superuser sessions to read the readiness record via
    // is_worker_ready() which runs SPI in the caller's security context.
    sqlx::query(&format!(
        "GRANT USAGE ON SCHEMA {schema} TO PUBLIC",
        schema = schema_name
    ))
    .execute(&mut *transaction)
    .await?;
    sqlx::query(&format!(
        "GRANT SELECT ON {schema}._worker_ready TO PUBLIC",
        schema = schema_name
    ))
    .execute(&mut *transaction)
    .await?;

    sqlx::query(&format!(
        "INSERT INTO {schema}._worker_ready (sentinel, schema_version, initialized_at) \
         VALUES (TRUE, $1, pg_catalog.now()) \
         ON CONFLICT (sentinel) DO UPDATE SET \
             schema_version = EXCLUDED.schema_version, \
             initialized_at = EXCLUDED.initialized_at \
         WHERE {schema}._worker_ready.schema_version OPERATOR(pg_catalog.<>) EXCLUDED.schema_version",
        schema = schema_name
    ))
    .bind(crate::WORKER_SCHEMA_VERSION)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn register_origin(
    pool: &sqlx::PgPool,
    origin: &Origin,
) -> Result<(), sqlx::Error> {
    let schema = resolve_duroxide_schema_pool(pool).await?;
    let schema = format!("\"{}\"", schema.replace('"', "\"\""));
    register_origin_in_schema(pool, &schema, origin).await
}

async fn register_origin_in_schema(
    pool: &sqlx::PgPool,
    schema: &str,
    origin: &Origin,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    // The false UPDATE predicate locks an existing registration without creating
    // a new tuple version. DO NOTHING would not serialize with GC's row lock.
    sqlx::query(&format!(
        "INSERT INTO {schema}._origins (database_oid, installation_id)
         VALUES ($1, $2) ON CONFLICT (database_oid, installation_id)
         DO UPDATE SET database_oid = EXCLUDED.database_oid WHERE false"
    ))
    .bind(i64::from(origin.database_oid))
    .bind(origin.installation_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn check_worker_health(pool: &sqlx::PgPool, epoch_id: Option<&str>) -> bool {
    match epoch_id {
        Some(id) => tokio::select! {
            valid = check_epoch_sentinel(pool, id) => valid,
            _ = wait_for_shutdown() => false,
        },
        None => check_extension_exists(pool).await,
    }
}

/// Check whether our epoch sentinel still exists.
///
/// Returns `true` when the sentinel row is intact (keep running),
/// `false` when the identity is unusable, the row is missing, or the query fails.
async fn check_epoch_sentinel(pool: &sqlx::PgPool, epoch_id: &str) -> bool {
    let mut conn = match pool.acquire().await {
        Ok(conn) => conn,
        Err(error) => {
            log!("pg_durable: cannot acquire heartbeat connection: {error}");
            return false;
        }
    };
    if let Err(error) = validate_worker_identity(&mut conn, &crate::types::get_worker_role()).await
    {
        log!("pg_durable: worker identity is no longer usable: {error}");
        return false;
    }
    let result = sqlx::query(
        "UPDATE df._worker_epoch SET last_seen_at = pg_catalog.now() WHERE epoch_id OPERATOR(pg_catalog.=) $1::pg_catalog.uuid RETURNING epoch_id",
    )
    .bind(epoch_id)
    .fetch_optional(&mut *conn)
    .await;

    match result {
        Ok(Some(_)) => true,
        Ok(None) => {
            log!("pg_durable: epoch sentinel gone — extension dropped or recreated");
            false
        }
        Err(error) => {
            log!("pg_durable: epoch sentinel check failed: {error}");
            false
        }
    }
}

#[derive(Clone, Copy)]
enum ActiveRoots<'a> {
    Control(&'a str),
    Satellite(u32, &'a [String], Instant),
}

impl std::fmt::Display for ActiveRoots<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Control(_) => f.write_str("control"),
            Self::Satellite(oid, ..) => write!(f, "origin database {oid}"),
        }
    }
}

fn busy_engine_roots(schema: &str) -> String {
    format!(
        "SELECT pg_catalog.split_part(i.instance_id, '::', 1) AS root
             FROM {schema}.instances i LEFT JOIN {schema}.executions e
               ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
              AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
             WHERE e.status IS NULL OR e.status OPERATOR(pg_catalog.<>) ALL(ARRAY['Completed','Failed'])
             UNION ALL
             SELECT pg_catalog.split_part(q.instance_id, '::', 1) FROM {schema}.orchestrator_queue q
             WHERE NOT {TIMER_FIRED}
             UNION ALL
             SELECT pg_catalog.split_part(instance_id, '::', 1) FROM {schema}.worker_queue
             UNION ALL
             SELECT pg_catalog.split_part(instance_id, '::', 1) FROM {schema}.instance_locks"
    )
}

async fn set_retention_timeout(
    connection: &mut sqlx::PgConnection,
    timeout: Duration,
) -> Result<(), sqlx::Error> {
    // PostgreSQL interprets zero as no deadline.
    sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
        .bind(format!("{}ms", timeout.as_millis().max(1)))
        .execute(connection)
        .await?;
    Ok(())
}

/// Never use a partial list of active roots to compute the cutoffs.
async fn satellite_active_roots(
    pool: &sqlx::PgPool,
    schema: &str,
    origin: &Origin,
    rank_by: Instant,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let mut tx = begin_engine_retirement(pool).await?;
    let remaining = rank_by.saturating_duration_since(Instant::now());
    if remaining < Duration::from_secs(5) {
        set_retention_timeout(&mut tx, remaining).await?;
    }
    let result = sqlx::query_scalar(&format!(
        "SELECT DISTINCT pg_catalog.right(root, 8) FROM ({}) busy
         WHERE root OPERATOR(pg_catalog.~~) $1 LIMIT $2",
        busy_engine_roots(schema)
    ))
    .bind(origin.engine_id("________"))
    .bind(RETENTION_PER_DATABASE + 1)
    .fetch_all(&mut *tx)
    .await;
    // Read-only: a failed rollback cannot change the result.
    let _ = tx.rollback().await;
    match result {
        Ok(ids) if ids.len() <= RETENTION_PER_DATABASE as usize => return Ok(Some(ids)),
        Ok(_) => log!("pg_durable: retention activity list for {origin:?} exceeded its limit; checking age only"),
        Err(error) if retirement_interrupted(&error) => {
            log!("pg_durable: retention activity lookup for {origin:?} interrupted; checking age only: {error}");
        }
        Err(error) => return Err(error),
    }
    Ok(None)
}

/// Cutoffs belong to a single scan, including any retries and smaller pages.
/// SQLx uses ISO dates in UTC; round-trip as text to preserve PostgreSQL's
/// full timestamp range, including infinity.
#[derive(Default, sqlx::FromRow)]
struct RetentionBoundary {
    expires_before: String,
    database_time: Option<String>,
    database_id: Option<String>,
    roles: Vec<i64>,
    role_times: Vec<Option<String>>,
    role_ids: Vec<String>,
}

async fn retention_boundary(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    per_role: i64,
    per_database: i64,
    active: Option<ActiveRoots<'_>>,
) -> Result<RetentionBoundary, sqlx::Error> {
    if let Some(active) = active {
        let mut savepoint = sqlx::Acquire::begin(&mut *tx).await?;
        let timeout = match active {
            ActiveRoots::Control(_) => Duration::from_secs(30),
            ActiveRoots::Satellite(_, _, rank_by) => {
                rank_by.saturating_duration_since(Instant::now())
            }
        };
        set_retention_timeout(&mut savepoint, timeout).await?;
        let result = rank_history(
            &mut savepoint,
            retention_days,
            per_role,
            per_database,
            active,
        )
        .await;
        // The query is read-only. Rollback also restores the page timeout.
        let rollback = savepoint.rollback().await;
        match (result, rollback) {
            (Ok(Some(boundary)), Ok(())) => return Ok(boundary),
            (Ok(None), Ok(())) => log!(
                "pg_durable: retention role key limit for {active} exceeded; checking age only"
            ),
            (Err(error), Ok(())) if retirement_interrupted(&error) => {
                log!("pg_durable: retention ranking for {active} interrupted; checking age only: {error}");
            }
            // Some timeouts also close the session. Report the timeout, not
            // the failed rollback, so the caller knows the scan was interrupted.
            (Err(error), _) | (Ok(_), Err(error)) => return Err(error),
        }
    }
    let expires_before = sqlx::query_scalar(
        "SELECT (pg_catalog.now() OPERATOR(pg_catalog.-)
            pg_catalog.make_interval(days => $1::pg_catalog.int4))::pg_catalog.text",
    )
    .bind(retention_days)
    .fetch_one(&mut **tx)
    .await?;
    Ok(RetentionBoundary {
        expires_before,
        ..Default::default()
    })
}

/// Count first: only full roles need a window, and near the database ceiling
/// the oldest few excess rows fit in a small top-N sort. Never materialize all
/// eligible rows just to reuse them. Control activity shares this snapshot.
async fn rank_history(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    per_role: i64,
    per_database: i64,
    active: ActiveRoots<'_>,
) -> Result<Option<RetentionBoundary>, sqlx::Error> {
    let busy = match active {
        ActiveRoots::Control(schema) => format!(
            "SELECT DISTINCT root AS id FROM ({}) live
             WHERE root OPERATOR(pg_catalog.~~) '________'",
            busy_engine_roots(schema)
        ),
        ActiveRoots::Satellite(..) => {
            "SELECT pg_catalog.unnest($5::pg_catalog.text[]) AS id".into()
        }
    };
    let sql = format!(
        r#"
        WITH busy AS MATERIALIZED ({busy}), eligible AS NOT MATERIALIZED (
            SELECT i.submitted_by::pg_catalog.oid::pg_catalog.int8 AS role_id,
                   COALESCE(i.completed_at, i.created_at) AS terminal_at, i.id
            FROM df.instances i
            WHERE i.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
              AND NOT EXISTS (SELECT FROM busy b WHERE b.id OPERATOR(pg_catalog.=) i.id)
              AND (COALESCE(i.completed_at, i.created_at) IS NULL
                   OR COALESCE(i.completed_at, i.created_at) OPERATOR(pg_catalog.>=)
                       (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(days => $1::pg_catalog.int4)))
        ), populations AS MATERIALIZED (
            SELECT role_id, pg_catalog.count(*) AS n FROM eligible GROUP BY role_id
        ), totals AS MATERIALIZED (
            SELECT pg_catalog.max(n) OPERATOR(pg_catalog.>=) $2 AS full_roles,
                   pg_catalog.sum(LEAST(n, $2))::pg_catalog.int8 AS survivors
            FROM populations
            HAVING pg_catalog.count(*) FILTER (WHERE n OPERATOR(pg_catalog.>=) $2)
                OPERATOR(pg_catalog.<=) $4
        ), role_keys AS MATERIALIZED (
            SELECT role_id, terminal_at, id
            FROM (
                SELECT e.*, pg_catalog.row_number() OVER (
                    PARTITION BY e.role_id ORDER BY e.terminal_at DESC NULLS LAST, e.id DESC
                ) AS position
                FROM eligible e JOIN populations p ON p.role_id OPERATOR(pg_catalog.=) e.role_id
                WHERE (SELECT full_roles FROM totals) AND p.n OPERATOR(pg_catalog.>=) $2
            ) ranked WHERE position OPERATOR(pg_catalog.=) $2
        ), database_key AS (
            SELECT e.terminal_at, e.id
            FROM eligible e
            WHERE (SELECT survivors OPERATOR(pg_catalog.>=) $3 FROM totals)
              AND NOT EXISTS (
                  SELECT FROM role_keys k
                  WHERE k.role_id OPERATOR(pg_catalog.=) e.role_id
                    AND (COALESCE(e.terminal_at, '-infinity'::pg_catalog.timestamptz), e.id)
                        OPERATOR(pg_catalog.<)
                        (COALESCE(k.terminal_at, '-infinity'::pg_catalog.timestamptz), k.id)
              )
            ORDER BY e.terminal_at ASC NULLS FIRST, e.id
            OFFSET GREATEST((SELECT survivors FROM totals) OPERATOR(pg_catalog.-) $3, 0)
            LIMIT 1
        )
        SELECT (pg_catalog.now() OPERATOR(pg_catalog.-)
                   pg_catalog.make_interval(days => $1::pg_catalog.int4))::pg_catalog.text AS expires_before,
               d.terminal_at::pg_catalog.text AS database_time, d.id AS database_id,
               ARRAY(SELECT role_id FROM role_keys ORDER BY role_id) AS roles,
               ARRAY(SELECT terminal_at::pg_catalog.text FROM role_keys ORDER BY role_id) AS role_times,
               ARRAY(SELECT id::pg_catalog.text FROM role_keys ORDER BY role_id) AS role_ids
        FROM totals LEFT JOIN database_key d ON true
        "#,
    );
    let mut query = sqlx::query_as(&sql)
        .bind(retention_days)
        .bind(per_role)
        .bind(per_database)
        .bind(RETENTION_MAX_ROLE_KEYS);
    if let ActiveRoots::Satellite(_, ids, _) = active {
        query = query.bind(ids);
    }
    query.fetch_optional(&mut **tx).await
}

// The timer commit releases the first row locks. Never apply an old
// retention decision to a replacement instance or a new termination time.
async fn relock_expired_instances_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[String],
    versions: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT i.id FROM df.instances i
         JOIN ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]),
                         pg_catalog.unnest($2::pg_catalog.text[])) AS saved(id, version)
           ON i.id OPERATOR(pg_catalog.=) saved.id
         WHERE i.xmin::pg_catalog.text OPERATOR(pg_catalog.=) saved.version
           AND i.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
         ORDER BY i.id FOR UPDATE OF i SKIP LOCKED",
    )
    .bind(ids)
    .bind(versions)
    .fetch_all(&mut **tx)
    .await
}

/// Delete the df.nodes and df.instances rows for `ids` (nodes first, with the
/// circular same-instance FK deferred). Returns the counts deleted.
async fn delete_expired_instances_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[String],
) -> Result<ExpiredDeletion, sqlx::Error> {
    if ids.is_empty() {
        return Ok(ExpiredDeletion::default());
    }
    sqlx::query("SET CONSTRAINTS ALL DEFERRED")
        .execute(&mut **tx)
        .await?;

    let (deleted_ids, nodes_deleted): (Option<Vec<String>>, i64) = sqlx::query_as(
        r#"
        WITH deleted_nodes AS (
            DELETE FROM df.nodes n
            USING pg_catalog.unnest($1::pg_catalog.text[]) AS t(id)
            WHERE n.instance_id OPERATOR(pg_catalog.=) t.id
            RETURNING n.instance_id
        ),
        deleted_instances AS (
            DELETE FROM df.instances i
            USING pg_catalog.unnest($1::pg_catalog.text[]) AS t(id)
            WHERE i.id OPERATOR(pg_catalog.=) t.id
            RETURNING i.id
        )
        SELECT
            (SELECT pg_catalog.array_agg(id) FROM deleted_instances) AS deleted_ids,
            (SELECT pg_catalog.count(*)::pg_catalog.int8 FROM deleted_nodes) AS nodes_deleted
        "#,
    )
    .bind(ids)
    .fetch_one(&mut **tx)
    .await?;

    let deleted_ids = deleted_ids.unwrap_or_default();
    Ok(ExpiredDeletion {
        instances_deleted: deleted_ids.len() as i64,
        nodes_deleted,
        deleted_ids,
    })
}

struct ControlRetentionPage {
    after_id: Option<String>,
    limit: i64,
    boundary: RetentionBoundary,
}

/// Start a transaction in a future that a deadline may drop.
///
/// SQLx records a transaction only after the server answers `BEGIN`. If
/// `Pool::begin` is dropped before then, the connection returns to the pool
/// with the transaction open, and later autocommit statements join it
/// instead of committing. Let the start finish in its own task. If nobody is
/// left to receive the transaction, dropping it rolls it back.
async fn begin_cancel_safe(
    pool: &sqlx::PgPool,
    statement: &'static str,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let pool = pool.clone();
    tokio::spawn(async move { pool.begin_with(statement).await })
        .await
        .map_err(std::io::Error::other)?
}

async fn begin_engine_retirement(
    pool: &sqlx::PgPool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = begin_cancel_safe(pool, "BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    Ok(tx)
}

async fn retire_control_instances(
    pool: &sqlx::PgPool,
    provider: &sqlx::PgPool,
    schema: &str,
    retention_days: i32,
    next: &mut Option<ControlRetentionPage>,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let mut page = match next.take() {
        Some(page) => page,
        None => {
            // Ranking can take 30 seconds. Like history deletion, it must not
            // occupy the last management connection.
            let mut tx = begin_engine_retirement(provider).await?;
            let boundary = retention_boundary(
                &mut tx,
                retention_days,
                RETENTION_PER_ROLE,
                RETENTION_PER_DATABASE,
                Some(ActiveRoots::Control(schema)),
            )
            .await?;
            tx.rollback().await?;
            ControlRetentionPage {
                after_id: None,
                limit: i64::from(RECLAIM_BATCH),
                boundary,
            }
        }
    };
    let mut tx = begin_engine_retirement(pool).await?;
    let (ids, versions): (Vec<_>, Vec<_>) = retention_candidates(
        &mut tx,
        &page.boundary,
        page.after_id.as_deref(),
        Some(page.limit),
        true,
    )
    .await?
    .into_iter()
    .map(|candidate| (candidate.id, candidate.xmin))
    .unzip();
    if ids.is_empty() {
        tx.rollback().await?;
        return Ok(ExpiredDeletion::default());
    }
    let mut full_timer_batch = false;
    let result = async {
        let removed = delete_unused_timers(&mut tx, schema, &ids).await?;
        tx.commit().await?;
        full_timer_batch = removed == u64::from(TIMER_CLEANUP_BATCH);

        // History deletion must not occupy the last connection available
        // to graph loading and status writes.
        let mut tx = begin_engine_retirement(provider).await?;
        // The relock skips a row updated since its snapshot, but PostgreSQL
        // keeps the lock. Count the rows it tried, not those it returned.
        let locked = relock_expired_instances_tx(&mut tx, &ids, &versions).await?;
        let retired = retire_engine_records(&mut tx, schema, &locked, ids.len() == 1).await?;
        if retired.is_empty() {
            tx.rollback().await?;
            return Ok(ExpiredDeletion::default());
        }
        let stats = delete_expired_instances_tx(&mut tx, &retired).await?;
        if stats.deleted_ids.len() != retired.len() {
            return Err(sqlx::Error::Protocol(
                "incomplete control instance deletion".into(),
            ));
        }
        tx.commit().await?;
        Ok(stats)
    }
    .await;
    // Retry from the same boundary in a fresh transaction on the next slice.
    // A single failing tree must not prevent progress through the rest.
    if result.is_err() && ids.len() > 1 {
        page.limit = ids.len() as i64 / 2;
        *next = Some(page);
    } else if full_timer_batch {
        // A single tree can have more timers than fit in one transaction.
        *next = Some(page);
    } else if ids.len() == page.limit as usize {
        page.after_id = ids.last().cloned();
        page.limit = (page.limit * 2).min(i64::from(RECLAIM_BATCH));
        *next = Some(page);
    }
    result
}

/// Exercise df retention policy without requiring engine fixtures.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) async fn delete_expired_instances_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    max_keep: i64,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let boundary = retention_boundary(
        tx,
        retention_days,
        max_keep,
        RETENTION_PER_DATABASE,
        Some(ActiveRoots::Satellite(
            0,
            &[],
            Instant::now() + Duration::from_secs(10),
        )),
    )
    .await?;
    let ids: Vec<String> = retention_candidates(tx, &boundary, None, None, true)
        .await?
        .into_iter()
        .map(|candidate| candidate.id)
        .collect();
    delete_expired_instances_tx(tx, &ids).await
}

async fn run_until_extension_dropped_or_shutdown(
    poll_pool: &sqlx::PgPool,
    maintenance_pool: &sqlx::PgPool,
    duroxide_runtime: Arc<runtime::Runtime>,
    duroxide_store: Arc<PostgresProvider>,
    drop_poll_interval: Duration,
    shutdown_check_interval: Duration,
    epoch_id: Option<&str>,
) {
    log!("pg_durable: processing durable functions...");

    let client = Client::new(duroxide_store.clone());
    let router = Router::new(Arc::new(maintenance_pool.clone()));
    let mut control_cursor = None;
    let mut origin_cursor = OriginRetentionCursor::default();
    let mut engine_cursor = String::new();
    let mut legacy_cursor = String::new();
    let mut registration_cursor = (0i64, uuid::Uuid::nil());
    let mut submission_cursor = String::new();
    let mut pending = MaintenanceProgress::new();

    let mut drop_check = tokio::time::interval(drop_poll_interval);
    drop_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // reconcile_interval=0 disables the sweep; the tick is then gated off, but
    // interval_at still needs a positive period, so fall back to 1h.
    let reconcile_interval = get_reconcile_interval();
    let reconcile_enabled = !reconcile_interval.is_zero();
    let effective_reconcile_interval = if reconcile_interval.is_zero() {
        Duration::from_secs(60 * 60)
    } else {
        reconcile_interval
    };
    let reconcile_check = tokio::time::sleep(effective_reconcile_interval);
    tokio::pin!(reconcile_check);

    'processing: loop {
        tokio::select! {
            _ = tokio::time::sleep(shutdown_check_interval) => {
                // is_shutdown_requested reads a volatile atomic; no spawn_blocking needed.
                if is_shutdown_requested() {
                    log!("pg_durable: shutdown signal received");
                    break;
                }
            }
            _ = drop_check.tick() => {
                if !check_worker_health(poll_pool, epoch_id).await {
                    if is_shutdown_requested() {
                        log!("pg_durable: shutdown signal received");
                    } else {
                        log!("pg_durable: worker health check failed; stopping runtime");
                    }
                    break;
                }
            }
            _ = &mut reconcile_check, if reconcile_enabled => {
                let maintenance = async {
                let retention_days = get_retention_days();
                let schema = match resolve_duroxide_schema_pool(maintenance_pool).await {
                    Ok(schema) => schema,
                    Err(error) => {
                        log!("pg_durable: cannot resolve provider schema for reconciliation: {error}");
                        return false;
                    }
                };
                let schema = format!("\"{}\"", schema.replace('"', "\"\""));

                if pending.control { match retire_control_instances(
                    maintenance_pool,
                    duroxide_store.pool(),
                    &schema,
                    retention_days,
                    &mut control_cursor,
                )
                .await
                {
                    Ok(stats) if stats.instances_deleted > 0 || stats.nodes_deleted > 0 => {
                        log!(
                            "pg_durable: removed {} expired instance(s) and {} node row(s)",
                            stats.instances_deleted,
                            stats.nodes_deleted
                        );
                    }
                    Ok(_) => {}
                    Err(e) => log!("pg_durable: removing expired instances failed: {e}"),
                }
                pending.control = control_cursor.is_some(); }

                let retention = Duration::from_secs(retention_days as u64 * 86_400);
                if pending.legacy { match reclaim_orphaned_instances(maintenance_pool, &client, &schema, retention, &mut legacy_cursor).await {
                    Ok(reclaimed) if reclaimed > 0 => {
                        log!("pg_durable: reclaimed {reclaimed} orphaned engine record(s)");
                    }
                    Ok(_) => {}
                    Err(e) => { legacy_cursor.clear(); log!("pg_durable: reclaiming orphaned engine records failed: {e}"); },
                }
                pending.legacy = !legacy_cursor.is_empty(); }

                    if pending.origins { match sweep_registered_origins(
                        maintenance_pool, duroxide_store.pool(), &router, &schema, retention_days, &mut origin_cursor,
                    ).await {
                        Ok(more) => pending.origins = more,
                        Err(error) => { pending.origins = false; origin_cursor = OriginRetentionCursor::default(); log!("pg_durable: origin retention failed: {error}"); },
                    } }
                    if pending.engine {
                    if let Err(error) = reclaim_origin_instances(
                        maintenance_pool, &client, &router, &schema, retention, &mut engine_cursor,
                    ).await {
                        engine_cursor.clear();
                        log!("pg_durable: origin reconciliation failed: {error}");
                    }
                    pending.engine = !engine_cursor.is_empty(); }
                    if pending.registrations { match cleanup_origin_registrations(
                        maintenance_pool, &schema, &mut registration_cursor,
                    ).await {
                        Ok(more) => pending.registrations = more,
                        Err(error) => { pending.registrations = registration_cursor.0 != 0; log!("pg_durable: registration cleanup deferred: {error}"); },
                    } }
                    if pending.submissions { match cleanup_submissions(
                        maintenance_pool, &schema, &mut submission_cursor,
                    ).await {
                        Ok(more) => pending.submissions = more,
                        Err(error) => {
                            pending.submissions = false;
                            submission_cursor.clear();
                            log!("pg_durable: submission accounting cleanup deferred: {error}");
                        },
                    } }
                    pending.finish_slice(&mut origin_cursor)
                };
                tokio::pin!(maintenance);
                loop {
                    tokio::select! {
                        more = &mut maintenance => {
                            reconcile_check.as_mut().reset(tokio::time::Instant::now()
                                + if more { MAINTENANCE_CONTINUATION_DELAY } else { effective_reconcile_interval });
                            break;
                        },
                        _ = wait_for_shutdown() => break 'processing,
                        _ = drop_check.tick() => {
                            if !check_worker_health(poll_pool, epoch_id).await {
                                if !is_shutdown_requested() {
                                    log!("pg_durable: worker health check failed during maintenance");
                                }
                                break 'processing;
                            }
                        }
                    }
                }
            }
        }
    }

    teardown_runtime(duroxide_runtime, duroxide_store).await;
}

const ORIGIN_BATCH: i64 = 1;
const ORIGIN_ENGINE_BATCH: i64 = 100;
const ORIGIN_RETENTION_PAGE: i64 = 500;
const ORIGIN_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const ORIGIN_TRANSACTION_RESERVE: Duration = Duration::from_millis(500);
const MAINTENANCE_CONTINUATION_DELAY: Duration = Duration::from_millis(100);

struct MaintenanceProgress {
    control: bool,
    legacy: bool,
    origins: bool,
    engine: bool,
    registrations: bool,
    submissions: bool,
}

impl MaintenanceProgress {
    fn new() -> Self {
        Self {
            control: true,
            legacy: true,
            origins: true,
            engine: true,
            registrations: true,
            submissions: true,
        }
    }

    fn has_work(&self) -> bool {
        self.control
            || self.legacy
            || self.origins
            || self.engine
            || self.registrations
            || self.submissions
    }

    fn finish_slice(&mut self, origins: &mut OriginRetentionCursor) -> bool {
        let more = self.has_work();
        if !more {
            *self = Self::new();
            *origins = OriginRetentionCursor::default();
        }
        more
    }
}

enum OriginRetry {
    AgeOnly,
    Candidate(String),
}

#[derive(Default)]
struct OriginRetentionPage {
    after_id: Option<String>,
    boundary: Option<RetentionBoundary>,
    interrupted: Option<String>,
    retry: Option<OriginRetry>,
}

#[derive(Default)]
struct OriginRetentionCursor {
    origin: (i64, uuid::Uuid),
    page: OriginRetentionPage,
    pending: BTreeMap<(i64, uuid::Uuid), OriginRetentionPage>,
    visited: HashSet<(i64, uuid::Uuid)>,
    finished: HashSet<(i64, uuid::Uuid)>,
}

impl OriginRetentionCursor {
    fn enter(&mut self, origin: (i64, uuid::Uuid)) -> bool {
        self.visited.insert(origin);
        self.origin = origin;
        self.page = self.pending.remove(&origin).unwrap_or_default();
        !self.finished.contains(&origin)
    }

    fn resume_after_timer_batch(&mut self) {
        // A full committed batch made progress without advancing the row.
        // Keep its cutoff and give future preparations a fresh retry.
        self.page.retry = None;
        self.pending
            .insert(self.origin, std::mem::take(&mut self.page));
    }

    fn resume_after_pass(&mut self, previous_id: Option<String>, timed_out: bool) -> bool {
        let mut page = std::mem::take(&mut self.page);
        let retry = page.retry.take();
        if let Some(id) = page.interrupted.take() {
            // Row locking, timer cleanup and readiness still have deadlines.
            // Retry once with the saved cutoff, then let later rows progress.
            if matches!(retry, Some(OriginRetry::Candidate(previous)) if previous == id) {
                page.after_id = Some(id);
            } else {
                page.retry = Some(OriginRetry::Candidate(id));
            }
        } else if timed_out && page.after_id == previous_id && retry.is_none() {
            // Admission or selection spent the whole slice. Give age-only
            // cleanup one turn, even if we have no starting ID yet.
            page.retry = Some(OriginRetry::AgeOnly);
            page.boundary = page.boundary.map(|boundary| RetentionBoundary {
                expires_before: boundary.expires_before,
                ..Default::default()
            });
        }
        if page.retry.is_some() || (page.after_id.is_some() && page.after_id != previous_id) {
            self.pending.insert(self.origin, page);
            return true;
        }
        self.finished.insert(self.origin);
        false
    }

    fn finish_round(&mut self) -> bool {
        self.origin = (0, uuid::Uuid::nil());
        self.page = OriginRetentionPage::default();
        self.pending
            .retain(|origin, _| self.visited.contains(origin));
        self.visited.clear();
        !self.pending.is_empty()
    }
}

#[derive(sqlx::FromRow)]
struct OriginRetentionCandidate {
    id: String,
    xmin: String,
}

#[derive(Debug, PartialEq, Eq)]
enum OriginStep {
    Advance,
    MoreTimers,
}

async fn retire_origin_candidates<Retire, Retired>(
    candidates: Vec<OriginRetentionCandidate>,
    page: &mut OriginRetentionPage,
    deadline: Instant,
    mut retire: Retire,
) -> Result<OriginStep, sqlx::Error>
where
    Retire: FnMut(OriginRetentionCandidate) -> Retired,
    Retired: std::future::Future<Output = Result<OriginStep, sqlx::Error>>,
{
    if candidates.is_empty() {
        page.after_id = None;
    }
    for candidate in candidates {
        // An over-slice delete must not consume the next row's retry.
        if Instant::now() >= deadline {
            return Err(slice_exhausted());
        }
        let id = candidate.id.clone();
        let result = retire(candidate).await;
        if matches!(result, Ok(OriginStep::MoreTimers)) {
            return result;
        }
        if result.as_ref().is_err_and(retirement_interrupted) {
            page.interrupted = Some(id);
            return result;
        }
        page.after_id = Some(id);
        result?;
    }
    Ok(OriginStep::Advance)
}

/// Whether a slice deadline or a PostgreSQL statement, lock, idle-in-transaction
/// or transaction timeout stopped the work.
fn retirement_interrupted(error: &sqlx::Error) -> bool {
    use std::io::ErrorKind;

    match error {
        // Over a Unix socket, SQLx reports a session closed by an idle
        // timeout as a broken pipe instead of reading PostgreSQL's error.
        sqlx::Error::Io(e) => matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::BrokenPipe),
        _ => matches!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("57014" | "55P03" | "25P03" | "25P04")
        ),
    }
}

fn slice_exhausted() -> sqlx::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "satellite retention slice exhausted",
    )
    .into()
}

/// Drops `step` at the deadline, so its transactions must start with
/// `begin_cancel_safe`.
async fn within_origin_slice<T>(
    deadline: Instant,
    step: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    if Instant::now() >= deadline {
        return Err(slice_exhausted());
    }
    tokio::time::timeout_at(deadline, step)
        .await
        .map_err(|_| slice_exhausted())?
}

// Only selection and timer cleanup end inside the slice. The satellite
// row lock and the engine deletion must survive a longer history delete.
async fn cap_short_transaction(
    connection: &mut sqlx::PgConnection,
    deadline: Instant,
) -> Result<(), sqlx::Error> {
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .saturating_sub(ORIGIN_TRANSACTION_RESERVE);
    if timeout.as_millis() == 0 {
        return Err(slice_exhausted());
    }
    sqlx::query(if cfg!(any(feature = "pg17", feature = "pg18")) {
        "SELECT pg_catalog.set_config('transaction_timeout', $1, true)"
    } else {
        "SELECT pg_catalog.set_config('idle_in_transaction_session_timeout', $1, true)"
    })
    .bind(format!("{}ms", timeout.as_millis()))
    .execute(connection)
    .await?;
    Ok(())
}

async fn sweep_registered_origins(
    pool: &sqlx::PgPool,
    provider: &sqlx::PgPool,
    router: &Router,
    schema: &str,
    retention_days: i32,
    cursor: &mut OriginRetentionCursor,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let origins: Vec<(i64, uuid::Uuid)> = sqlx::query_as(&format!(
        "SELECT database_oid, installation_id FROM {schema}._origins
         WHERE (database_oid, installation_id) OPERATOR(pg_catalog.>) ($1, $2)
         ORDER BY database_oid, installation_id LIMIT $3"
    ))
    .bind(cursor.origin.0)
    .bind(cursor.origin.1)
    .bind(ORIGIN_BATCH)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| format!("list registered origins: {error}"))?;
    tx.commit().await.map_err(|error| error.to_string())?;
    if origins.is_empty() {
        return Ok(cursor.finish_round());
    }
    for (database_oid, installation_id) in origins {
        if !cursor.enter((database_oid, installation_id)) {
            continue;
        }
        let origin = Origin {
            database_oid: u32::try_from(database_oid)
                .map_err(|_| "Invalid registered database OID")?,
            installation_id,
        };
        let previous_id = cursor.page.after_id.clone();
        let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
        let timed_out = match tokio::time::timeout_at(deadline, router.connect(&origin)).await {
            Ok(Ok(route)) => {
                let result = retire_origin_instances(
                    &route.pool,
                    provider,
                    schema,
                    &origin,
                    retention_days,
                    &mut cursor.page,
                    deadline,
                )
                .await;
                let _ = tokio::time::timeout_at(deadline, route.close()).await;
                if matches!(result, Ok(OriginStep::MoreTimers)) {
                    cursor.resume_after_timer_batch();
                    continue;
                }
                if let Err(error) = &result {
                    log!("pg_durable: retention for origin {origin:?} deferred: {error}");
                }
                result.as_ref().is_err_and(retirement_interrupted)
            }
            Ok(Err(error)) => {
                log!("pg_durable: retention for origin {origin:?} deferred: {error}");
                false
            }
            Err(_) => {
                log!("pg_durable: retention for origin {origin:?} timed out");
                true
            }
        };
        cursor.resume_after_pass(previous_id, timed_out);
    }
    Ok(true)
}

/// The same checks as `begin_metadata`, after a start the slice may drop.
async fn begin_origin_retirement(
    pool: &sqlx::PgPool,
    origin: &Origin,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = begin_engine_retirement(pool).await?;
    let before =
        crate::origin::attest_metadata(&mut tx, origin, crate::origin::MetadataScope::Graph)
            .await?;
    crate::origin::lock_attested_metadata(&mut tx, origin, &before).await?;
    crate::origin::check_identity(&mut tx, origin).await?;
    Ok(tx)
}

async fn retire_origin_instances(
    pool: &sqlx::PgPool,
    provider: &sqlx::PgPool,
    schema: &str,
    origin: &Origin,
    retention_days: i32,
    cursor: &mut OriginRetentionPage,
    deadline: Instant,
) -> Result<OriginStep, sqlx::Error> {
    use std::ops::ControlFlow;

    let candidates = within_origin_slice(
        deadline,
        satellite_retention_candidates(
            pool,
            provider,
            schema,
            origin,
            retention_days,
            cursor,
            deadline,
        ),
    )
    .await?;
    let full_page = candidates.len() == ORIGIN_RETENTION_PAGE as usize;
    let step = retire_origin_candidates(candidates, cursor, deadline, |candidate| async move {
        let engine_id = origin.engine_id(&candidate.id);
        if origin_local_id(origin, &engine_id).is_none() {
            return Ok(OriginStep::Advance);
        }
        let prepared = within_origin_slice(deadline, async {
            let mut tx = begin_origin_retirement(pool, origin).await?;
            if !lock_origin_candidate(&mut tx, &candidate).await? {
                tx.commit().await?;
                return Ok(ControlFlow::Break(OriginStep::Advance));
            }
            let ids = [engine_id];
            let mut timers = begin_engine_retirement(provider).await?;
            cap_short_transaction(&mut timers, deadline).await?;
            let removed = delete_unused_timers(&mut timers, schema, &ids).await?;
            timers.commit().await?;
            if removed == u64::from(TIMER_CLEANUP_BATCH) {
                tx.rollback().await?;
                return Ok(ControlFlow::Break(OriginStep::MoreTimers));
            }

            let mut engine = begin_engine_retirement(provider).await?;
            let (roots, tree) = select_ready_engine_records(&mut engine, schema, &ids).await?;
            if roots.is_empty() {
                engine.rollback().await?;
                tx.rollback().await?;
                return Ok(ControlFlow::Break(OriginStep::Advance));
            }
            Ok(ControlFlow::Continue((tx, engine, tree)))
        })
        .await?;
        let (mut tx, mut engine, tree) = match prepared {
            ControlFlow::Break(step) => return Ok(step),
            ControlFlow::Continue(ready) => ready,
        };
        // Dropping a SQLx future would leave the server deleting history.
        // Finish this tree and both commits while holding the origin row.
        delete_engine_history(&mut engine, schema, &tree, true).await?;
        engine.commit().await?;
        delete_expired_instances_tx(&mut tx, &[candidate.id]).await?;
        tx.commit().await?;
        Ok(OriginStep::Advance)
    })
    .await?;
    if !full_page && step == OriginStep::Advance {
        cursor.after_id = None;
    }
    Ok(step)
}

/// Selection and locking are separate satellite transactions. A replacement
/// or a new termination time invalidates the earlier retention decision.
async fn lock_origin_candidate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    candidate: &OriginRetentionCandidate,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "SELECT id FROM df.instances
         WHERE id OPERATOR(pg_catalog.=) $1
           AND xmin::pg_catalog.text OPERATOR(pg_catalog.=) $2
           AND status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
         FOR UPDATE SKIP LOCKED",
    )
    .bind(&candidate.id)
    .bind(&candidate.xmin)
    .fetch_optional(&mut **tx)
    .await?
    .is_some())
}

async fn satellite_retention_candidates(
    pool: &sqlx::PgPool,
    control: &sqlx::PgPool,
    schema: &str,
    origin: &Origin,
    retention_days: i32,
    cursor: &mut OriginRetentionPage,
    deadline: Instant,
) -> Result<Vec<OriginRetentionCandidate>, sqlx::Error> {
    // Attest before BEGIN so the first snapshot is taken under the metadata
    // locks. Then return the satellite's only connection for BEGIN to acquire.
    let mut connection = pool.acquire().await?;
    let before = crate::origin::attest_metadata(
        &mut connection,
        origin,
        crate::origin::MetadataScope::Graph,
    )
    .await?;
    drop(connection);
    let mut tx = begin_cancel_safe(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ").await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    crate::origin::lock_attested_metadata(&mut tx, origin, &before).await?;
    crate::origin::check_identity(&mut tx, origin).await?;
    cap_short_transaction(&mut tx, deadline).await?;

    let boundary = match &cursor.boundary {
        Some(boundary) => boundary,
        None if matches!(cursor.retry, Some(OriginRetry::AgeOnly)) => cursor.boundary.insert(
            retention_boundary(
                &mut tx,
                retention_days,
                RETENTION_PER_ROLE,
                RETENTION_PER_DATABASE,
                None,
            )
            .await?,
        ),
        None => {
            // Connection setup and activity lookup share the ranking budget.
            // Reserve the last five seconds for age selection and retirement.
            let rank_by = deadline - Duration::from_secs(5);
            // Starts commit their enqueue before their local row can commit.
            // Pin the satellite row set first so a later start cannot count.
            let active = match tokio::time::timeout_at(
                rank_by,
                satellite_active_roots(control, schema, origin, rank_by),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => {
                    log!("pg_durable: retention activity deadline for {origin:?} reached; checking age only");
                    None
                }
            };
            let boundary = retention_boundary(
                &mut tx,
                retention_days,
                RETENTION_PER_ROLE,
                RETENTION_PER_DATABASE,
                active
                    .as_deref()
                    .map(|ids| ActiveRoots::Satellite(origin.database_oid, ids, rank_by)),
            )
            .await?;
            cursor.boundary.insert(boundary)
        }
    };
    let page = retention_candidates(
        &mut tx,
        boundary,
        cursor.after_id.as_deref(),
        Some(ORIGIN_RETENTION_PAGE),
        false,
    )
    .await?;
    tx.commit().await?;
    Ok(page)
}

/// Use the primary-key order for paging. Keep the role lookup inside the
/// filter so the planner need not join and sort the whole table on every page.
async fn retention_candidates(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    boundary: &RetentionBoundary,
    after_id: Option<&str>,
    limit: Option<i64>,
    lock_page: bool,
) -> Result<Vec<OriginRetentionCandidate>, sqlx::Error> {
    // A row changed since a satellite's repeatable-read snapshot would
    // abort a locking SELECT. Recheck its xmin under the later row lock.
    let locking = if lock_page {
        "FOR UPDATE OF i SKIP LOCKED"
    } else {
        ""
    };
    sqlx::query_as(&format!(
        r#"
        SELECT i.id, i.xmin::pg_catalog.text AS xmin
        FROM df.instances i
        WHERE i.id OPERATOR(pg_catalog.>) $1
          AND i.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
          AND (COALESCE(i.completed_at, i.created_at) OPERATOR(pg_catalog.<)
                 (SELECT $2::pg_catalog.text::pg_catalog.timestamptz)
               OR ($3::pg_catalog.text IS NOT NULL AND
                   (COALESCE(i.completed_at, i.created_at, '-infinity'::pg_catalog.timestamptz), i.id)
                   OPERATOR(pg_catalog.<)
                   ((SELECT COALESCE($4::pg_catalog.text::pg_catalog.timestamptz,
                                     '-infinity'::pg_catalog.timestamptz)), $3))
               OR (i.submitted_by::pg_catalog.oid::pg_catalog.int8 OPERATOR(pg_catalog.=) ANY($5::pg_catalog.int8[])
                   AND EXISTS (
                       SELECT FROM ROWS FROM (
                           pg_catalog.unnest($5::pg_catalog.int8[]),
                           pg_catalog.unnest($6::pg_catalog.text[]),
                           pg_catalog.unnest($7::pg_catalog.text[])
                       ) AS k(role_id, terminal_at, id)
                       WHERE k.role_id OPERATOR(pg_catalog.=) i.submitted_by::pg_catalog.oid::pg_catalog.int8
                         AND (COALESCE(i.completed_at, i.created_at, '-infinity'::pg_catalog.timestamptz), i.id)
                             OPERATOR(pg_catalog.<)
                             (COALESCE(k.terminal_at::pg_catalog.timestamptz,
                                       '-infinity'::pg_catalog.timestamptz), k.id)
                   )))
        ORDER BY i.id LIMIT $8 {locking}
        "#,
    ))
    .bind(after_id.unwrap_or(""))
    .bind(&boundary.expires_before)
    .bind(&boundary.database_id)
    .bind(&boundary.database_time)
    .bind(&boundary.roles)
    .bind(&boundary.role_times)
    .bind(&boundary.role_ids)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
}

fn origin_local_id<'a>(origin: &Origin, engine_id: &'a str) -> Option<&'a str> {
    if engine_id.contains("::")
        || Origin::from_engine_id(engine_id).ok().flatten().as_ref() != Some(origin)
    {
        return None;
    }
    engine_id.strip_prefix(&origin.engine_id(""))
}

fn select_origin_orphans(
    origin: &Origin,
    failed_ids: Vec<String>,
    present_local_ids: &HashSet<String>,
) -> Vec<String> {
    failed_ids
        .into_iter()
        .filter(|engine_id| {
            origin_local_id(origin, engine_id)
                .is_some_and(|local_id| !present_local_ids.contains(local_id))
        })
        .collect()
}

async fn reclaim_origin_instances(
    pool: &sqlx::PgPool,
    client: &Client,
    router: &Router,
    schema: &str,
    retention: Duration,
    cursor: &mut String,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let candidates: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT i.instance_id, e.status FROM {schema}.instances i
         JOIN {schema}.executions e ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
             AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
         WHERE i.instance_id OPERATOR(pg_catalog.>) $1 AND i.parent_instance_id IS NULL
             AND i.instance_id OPERATOR(pg_catalog.!~~) '%::%'
             AND EXISTS (SELECT 1 FROM {schema}._origins o
                 WHERE i.instance_id OPERATOR(pg_catalog.~~) ('pgdf-' OPERATOR(pg_catalog.||)
                     o.database_oid::pg_catalog.text OPERATOR(pg_catalog.||) '-' OPERATOR(pg_catalog.||)
                     pg_catalog.replace(o.installation_id::pg_catalog.text, '-', '')
                     OPERATOR(pg_catalog.||) '-%'))
         ORDER BY i.instance_id LIMIT $2"
    ))
    .bind(cursor.as_str())
    .bind(ORIGIN_ENGINE_BATCH)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| format!("list registered origin engine roots: {error}"))?;
    tx.commit().await.map_err(|error| error.to_string())?;
    if let Some((last_id, _)) = candidates.last() {
        *cursor = last_id.clone();
    } else {
        cursor.clear();
    }
    let mut by_origin = BTreeMap::<(u32, uuid::Uuid), Vec<(String, String)>>::new();
    for (engine_id, status) in candidates {
        if let Ok(Some(origin)) = Origin::from_engine_id(&engine_id) {
            by_origin
                .entry((origin.database_oid, origin.installation_id))
                .or_default()
                .push((engine_id, status));
        }
    }
    for ((database_oid, installation_id), records) in by_origin {
        let origin = Origin {
            database_oid,
            installation_id,
        };
        let result = tokio::time::timeout(ORIGIN_OPERATION_TIMEOUT, async {
            match router.connect(&origin).await {
                Ok(route) => {
                    let result =
                        reclaim_existing_origin(&route.pool, client, &origin, records, retention)
                            .await;
                    route.close().await;
                    result
                }
                Err(route_error) => {
                    if origin_is_removed(pool, &origin).await? {
                        reclaim_removed_origin(client, &origin, records, retention).await
                    } else {
                        Err(route_error)
                    }
                }
            }
        })
        .await;
        match result {
            Ok(Ok(reclaimed)) if reclaimed > 0 => {
                log!("pg_durable: reclaimed {reclaimed} engine record(s) for origin {origin:?}");
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                log!("pg_durable: reconciliation for origin {origin:?} deferred: {error}")
            }
            Err(_) => log!("pg_durable: reconciliation for origin {origin:?} timed out"),
        }
    }
    Ok(())
}

async fn reclaim_existing_origin(
    pool: &sqlx::PgPool,
    client: &Client,
    origin: &Origin,
    records: Vec<(String, String)>,
    retention: Duration,
) -> Result<u64, String> {
    let failed: Vec<String> = records
        .into_iter()
        .filter(|(_, status)| status == "Failed")
        .map(|(engine_id, _)| engine_id)
        .collect();
    let local_ids: Vec<&str> = failed
        .iter()
        .filter_map(|engine_id| origin_local_id(origin, engine_id))
        .collect();
    if local_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::origin::begin_metadata(pool, Some(origin))
        .await
        .map_err(|error| format!("Reconciliation origin validation failed: {error}"))?;
    let present: HashSet<String> =
        sqlx::query_scalar("SELECT id FROM df.instances WHERE id OPERATOR(pg_catalog.=) ANY($1)")
            .bind(&local_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| format!("cross-check origin df.instances: {error}"))?
            .into_iter()
            .collect();
    tx.commit()
        .await
        .map_err(|error| format!("Reconciliation origin read commit failed: {error}"))?;
    let orphans = select_origin_orphans(origin, failed, &present);
    if orphans.is_empty() {
        return Ok(0);
    }
    client
        .delete_instance_bulk(InstanceFilter {
            instance_ids: Some(orphans),
            completed_before: Some(retention_cutoff_ms(retention)),
            limit: Some(RECLAIM_BATCH),
        })
        .await
        .map(|result| result.instances_deleted)
        .map_err(|error| format!("delete origin orphans: {error}"))
}

async fn reclaim_removed_origin(
    client: &Client,
    origin: &Origin,
    records: Vec<(String, String)>,
    retention: Duration,
) -> Result<u64, String> {
    let mut roots = Vec::new();
    for (engine_id, status) in records {
        if origin_local_id(origin, &engine_id).is_none() {
            continue;
        }
        if status == "Running" {
            client
                .cancel_instance(&engine_id, "pg_durable origin installation removed")
                .await
                .map_err(|error| format!("cancel removed origin root: {error}"))?;
        }
        roots.push(engine_id);
    }
    if roots.is_empty() {
        return Ok(0);
    }
    client
        .delete_instance_bulk(InstanceFilter {
            instance_ids: Some(roots),
            completed_before: Some(retention_cutoff_ms(retention)),
            limit: Some(RECLAIM_BATCH),
        })
        .await
        .map(|result| result.instances_deleted)
        .map_err(|error| format!("delete removed origin roots: {error}"))
}

async fn origin_is_removed(pool: &sqlx::PgPool, origin: &Origin) -> Result<bool, String> {
    let database: Option<String> = sqlx::query_scalar(
        "SELECT datname FROM pg_catalog.pg_database WHERE oid OPERATOR(pg_catalog.=) $1::pg_catalog.int8::pg_catalog.oid",
    )
    .bind(i64::from(origin.database_oid))
    .fetch_optional(pool)
    .await
    .map_err(|error| format!("probe origin database: {error}"))?;
    let Some(database) = database else {
        return Ok(true);
    };
    let _permit = crate::origin::acquire_connections(1).await?;
    let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
        .map_err(|error| error.to_string())?
        .application_name(WORKER_MANAGEMENT_APPLICATION_NAME)
        .database(&database)
        .options([
            ("search_path", "pg_catalog,pg_temp"),
            ("lock_timeout", "1500ms"),
        ]);
    let mut probe = tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::PgConnection::connect_with(&options),
    )
    .await
    .map_err(|_| "Origin absence connection timed out".to_string())?
    .map_err(|error| format!("connect origin absence probe: {error}"))?;
    let result = probe_origin_installation(&mut probe, origin).await;
    probe
        .close()
        .await
        .map_err(|error| format!("close origin absence probe: {error}"))?;
    result
}

async fn probe_origin_installation(
    connection: &mut sqlx::PgConnection,
    origin: &Origin,
) -> Result<bool, String> {
    let mut tx = connection
        .begin()
        .await
        .map_err(|error| error.to_string())?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    sqlx::query("SET LOCAL lock_timeout = '1500ms'")
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    let database_oid: i64 = sqlx::query_scalar(
        "SELECT oid::pg_catalog.int8 FROM pg_catalog.pg_database
         WHERE datname OPERATOR(pg_catalog.=) pg_catalog.current_database()",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    if database_oid != i64::from(origin.database_oid) {
        return Err("Origin database changed during absence probe".to_string());
    }
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension e
         JOIN pg_catalog.pg_depend d ON d.refobjid OPERATOR(pg_catalog.=) e.oid
             AND d.refclassid OPERATOR(pg_catalog.=) 'pg_catalog.pg_extension'::pg_catalog.regclass
             AND d.deptype OPERATOR(pg_catalog.=) 'e'
             AND d.objsubid OPERATOR(pg_catalog.=) 0 AND d.refobjsubid OPERATOR(pg_catalog.=) 0
         JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) d.objid
             AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
         JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
         WHERE e.extname OPERATOR(pg_catalog.=) 'pg_durable'
           AND n.nspname OPERATOR(pg_catalog.=) 'df'
           AND c.relname OPERATOR(pg_catalog.=) '_installation')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    if !owned {
        tx.rollback().await.map_err(|error| error.to_string())?;
        return Ok(true);
    }
    let before =
        crate::origin::attest_metadata(&mut tx, origin, crate::origin::MetadataScope::Installation)
            .await
            .map_err(|error| error.to_string())?;
    crate::origin::lock_attested_metadata(&mut tx, origin, &before)
        .await
        .map_err(|error| error.to_string())?;
    let present = crate::origin::installation_matches(&mut tx, origin)
        .await
        .map_err(|error| error.to_string())?;
    tx.commit().await.map_err(|error| error.to_string())?;
    Ok(!present)
}

/// Shut down a duroxide runtime and close its store pool.
///
/// Two callers, and the branch below distinguishes them by cause rather than by
/// call site. When shutdown was requested, PostgreSQL is terminating this
/// process's backends, so the pool is closed before the runtime is aborted.
/// Otherwise the process stays alive and the runtime is being replaced — after an
/// extension drop/recreate, or after initialization ran against an epoch that has
/// since been replaced — so connections are drained before the pool is closed. In
/// the stale-epoch case the provider's objects may already be gone; the drain and
/// close timeouts bound how long that costs.
async fn teardown_runtime(
    duroxide_runtime: Arc<runtime::Runtime>,
    duroxide_store: Arc<PostgresProvider>,
) {
    log!("pg_durable: initiating duroxide runtime shutdown...");

    if is_shutdown_requested() {
        // Close before aborting — the reverse of the branch below. PostgreSQL is
        // killing this process's backends, so duroxide's dispatcher tasks stay
        // parked on dead sockets and never return their connections; close()
        // can never resolve here. Closing first still marks the pool closed so
        // pending acquisitions fail fast rather than waiting on a server that is
        // going away. In-flight queries see PoolClosed, which is correct: they
        // cannot commit against a stopping server anyway. proc_exit() reclaims
        // whatever is left.
        const POOL_CLOSE_GRACE: Duration = Duration::from_millis(100);
        let _ = tokio::time::timeout(POOL_CLOSE_GRACE, duroxide_store.pool().close()).await;

        // Some(0) is load-bearing on two duroxide internals: a non-zero timeout
        // is an unconditional sleep rather than a deadline, and the zero branch
        // returns without setting duroxide's cooperative shutdown_flag. Leaving
        // that flag unset is only safe because proc_exit() follows immediately.
        // Re-verify both when upgrading duroxide.
        duroxide_runtime.shutdown(Some(0)).await;
    } else {
        // Live process: the runtime is being restarted after an extension drop
        // or recreation, so connections must actually be reclaimed. Drain first,
        // then close, and keep the timeout as a backstop against the same
        // upstream deadlock should the server become unreachable mid-restart.
        duroxide_runtime.shutdown(Some(2_000)).await;

        const POOL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
        if tokio::time::timeout(POOL_CLOSE_TIMEOUT, duroxide_store.pool().close())
            .await
            .is_err()
        {
            log!("pg_durable: duroxide store pool close timed out — forcing shutdown");
        }
    }

    log!("pg_durable: duroxide runtime shutdown complete");
}

/// Maximum orphans one reconciliation pass reclaims, bounding a single tick's work.
pub(crate) const RECLAIM_BATCH: u32 = 1000;

/// True for sub-orchestration instance ids, which the engine creates internally
/// or pg_durable names explicitly for composed graph execution. These children
/// legitimately have no df.instances row, so reconciliation must never delete them.
fn is_sub_orchestration(id: &str) -> bool {
    id.starts_with("sub::")
        || id.contains("::sub::")
        || crate::node_status::InstanceLineage::parse(id).is_some_and(|id| id.is_composed())
}

/// Milliseconds-since-epoch cutoff for "older than `retention`". Used as the
/// engine's `completed_before` filter so an orphan younger than the retention
/// window is left alone.
fn retention_cutoff_ms(retention: Duration) -> u64 {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    since_epoch.saturating_sub(retention).as_millis() as u64
}

/// From the engine's `Failed` instance ids and the set that still have a
/// df.instances row, select the orphans to reclaim: those with no df row and that
/// are not sub-orchestrations. Both legacy engine-named children and current
/// explicitly named composed children legitimately have no df row and must be kept.
/// Namespaced IDs require a separate cross-check in their registered origin.
pub(crate) fn select_orphans(
    failed_ids: Vec<String>,
    present: &std::collections::HashSet<String>,
) -> Vec<String> {
    failed_ids
        .into_iter()
        .filter(|id| matches!(crate::origin::Origin::from_engine_id(id), Ok(None)))
        .filter(|id| !is_sub_orchestration(id) && !present.contains(id))
        .collect()
}

/// Delete engine records the engine still holds but pg_durable no longer has a
/// df.instances row for, once they age past the `retention` window. Returns the
/// count reclaimed.
///
/// Only `Failed` engine instances are considered: a rolled-back df.start() leaves
/// its engine instance `Failed` (it can never load its graph), and scanning only
/// `Failed` keeps this cheap — the (potentially large) `Completed` set is retired
/// by reconciliation ahead of removing its df rows instead (see the reconcile
/// branch). Sub-orchestrations are excluded, and the `completed_before` filter
/// enforces the retention window so an instance whose df commit is merely
/// in-flight or just-landed is never touched.
async fn reclaim_orphaned_instances(
    pool: &sqlx::PgPool,
    client: &Client,
    schema: &str,
    retention: Duration,
    cursor: &mut String,
) -> Result<u64, String> {
    let candidates = legacy_orphan_candidates(pool, schema, cursor).await?;
    if candidates.is_empty() {
        return Ok(0);
    }

    // Keep only ids with no df.instances row (orphans). The worker pool bypasses
    // RLS, so this sees every user's rows.
    let present: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT id FROM df.instances WHERE id OPERATOR(pg_catalog.=) ANY($1)")
            .bind(&candidates)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("cross-check df.instances: {e}"))?
            .into_iter()
            .collect();

    let mut orphans = select_orphans(candidates, &present);
    if orphans.is_empty() {
        return Ok(0);
    }
    orphans.truncate(RECLAIM_BATCH as usize);

    let result = client
        .delete_instance_bulk(InstanceFilter {
            instance_ids: Some(orphans),
            completed_before: Some(retention_cutoff_ms(retention)),
            limit: Some(RECLAIM_BATCH),
        })
        .await
        .map_err(|e| format!("delete_instance_bulk: {e:?}"))?;
    Ok(result.instances_deleted)
}

async fn legacy_orphan_candidates(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut String,
) -> Result<Vec<String>, String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let candidates: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT i.instance_id FROM {schema}.instances i
         JOIN {schema}.executions e ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
             AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
         WHERE e.status OPERATOR(pg_catalog.=) 'Failed'
           AND i.instance_id OPERATOR(pg_catalog.>) $1
           AND i.instance_id OPERATOR(pg_catalog.!~~) 'pgdf-%'
           AND i.instance_id OPERATOR(pg_catalog.!~~) '%::%'
           AND i.parent_instance_id IS NULL
         ORDER BY i.instance_id LIMIT $2"
    ))
    .bind(cursor.as_str())
    .bind(i64::from(RECLAIM_BATCH))
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| format!("page legacy failed roots: {error}"))?;
    tx.commit().await.map_err(|error| error.to_string())?;
    *cursor = candidates.last().cloned().unwrap_or_default();
    Ok(candidates)
}

async fn cleanup_origin_registrations(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut (i64, uuid::Uuid),
) -> Result<bool, String> {
    let mut scan = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut scan)
        .await
        .map_err(|error| error.to_string())?;
    let next: Option<(i64, uuid::Uuid)> = sqlx::query_as(&format!(
        "SELECT database_oid, installation_id FROM {schema}._origins
         WHERE (database_oid, installation_id) OPERATOR(pg_catalog.>) ($1, $2)
         ORDER BY database_oid, installation_id LIMIT 1"
    ))
    .bind(cursor.0)
    .bind(cursor.1)
    .fetch_optional(&mut *scan)
    .await
    .map_err(|error| format!("page origin registrations: {error}"))?;
    scan.commit().await.map_err(|error| error.to_string())?;
    let Some((database_oid, installation_id)) = next else {
        *cursor = (0, uuid::Uuid::nil());
        return Ok(false);
    };
    *cursor = (database_oid, installation_id);
    let origin = Origin {
        database_oid: u32::try_from(database_oid).map_err(|_| "Invalid registered database OID")?,
        installation_id,
    };
    let removed = tokio::time::timeout(ORIGIN_OPERATION_TIMEOUT, origin_is_removed(pool, &origin))
        .await
        .map_err(|_| "Registration absence probe timed out")??;
    if !removed {
        return Ok(true);
    }
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    sqlx::query("SET LOCAL lock_timeout = '1500ms'")
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    // Serialize with register_origin's INSERT/ON CONFLICT. A concurrent activity
    // either retains this row or inserts it again after this transaction commits.
    sqlx::query(&format!(
        "SELECT database_oid FROM {schema}._origins
         WHERE database_oid OPERATOR(pg_catalog.=) $1
           AND installation_id OPERATOR(pg_catalog.=) $2 FOR UPDATE"
    ))
    .bind(database_oid)
    .bind(installation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| format!("lock origin registration: {error}"))?;
    let prefix = format!("{}%", origin.engine_id(""));
    let no_work = [
        "instances",
        "executions",
        "history",
        "orchestrator_queue",
        "worker_queue",
        "instance_locks",
    ]
    .iter()
    .map(|table| {
        format!(
            "NOT EXISTS (SELECT 1 FROM {schema}.{table}
         WHERE instance_id OPERATOR(pg_catalog.~~) $3)"
        )
    })
    .collect::<Vec<_>>()
    .join(" AND ");
    sqlx::query(&format!(
        "DELETE FROM {schema}._origins WHERE database_oid OPERATOR(pg_catalog.=) $1
         AND installation_id OPERATOR(pg_catalog.=) $2 AND {no_work}"
    ))
    .bind(database_oid)
    .bind(installation_id)
    .bind(&prefix)
    .execute(&mut *tx)
    .await
    .map_err(|error| format!("delete removed registration: {error}"))?;
    tx.commit().await.map_err(|error| error.to_string())?;
    Ok(true)
}

async fn cleanup_submissions(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut String,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let ids: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT instance_id FROM {schema}._submissions
         WHERE instance_id OPERATOR(pg_catalog.>) $1
         ORDER BY instance_id LIMIT $2"
    ))
    .bind(cursor.as_str())
    .bind(i64::from(RECLAIM_BATCH))
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    // Enqueue and the ledger row commit together; acknowledgment atomically
    // replaces queued work with engine state. Neither gap is a cleanup window.
    let no_work = [
        "instances",
        "executions",
        "history",
        "orchestrator_queue",
        "worker_queue",
        "instance_locks",
    ]
    .iter()
    .map(|table| {
        format!(
            "NOT EXISTS (SELECT 1 FROM {schema}.{table} AS work
             WHERE work.instance_id OPERATOR(pg_catalog.=) submission.instance_id)"
        )
    })
    .collect::<Vec<_>>()
    .join(" AND ");
    let retired: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT submission.instance_id FROM {schema}._submissions AS submission
         WHERE submission.instance_id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[])
           AND {no_work}"
    ))
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    // A first submission cancelled before activity dispatch never routes to
    // its origin. Recover missing registrations from this bounded ledger page.
    let mut databases = Vec::new();
    let mut installations = Vec::new();
    for id in &ids {
        if let Some(origin) = Origin::from_engine_id(id)? {
            databases.push(i64::from(origin.database_oid));
            installations.push(origin.installation_id);
        }
    }
    if !databases.is_empty() {
        sqlx::query(&format!(
            "INSERT INTO {schema}._origins (database_oid, installation_id)
             SELECT DISTINCT database_oid, installation_id FROM ROWS FROM (
                 pg_catalog.unnest($1::pg_catalog.int8[]),
                 pg_catalog.unnest($2::pg_catalog.uuid[])
             ) AS origins(database_oid, installation_id)
             ON CONFLICT DO NOTHING"
        ))
        .bind(databases)
        .bind(installations)
        .execute(&mut *tx)
        .await
        .map_err(|error| format!("recover submission origins: {error}"))?;
    }
    tx.commit().await.map_err(|error| error.to_string())?;

    let mut by_origin = BTreeMap::<Option<(u32, uuid::Uuid)>, Vec<String>>::new();
    for id in retired {
        let origin = Origin::from_engine_id(&id)?
            .map(|origin| (origin.database_oid, origin.installation_id));
        by_origin.entry(origin).or_default().push(id);
    }
    let router = Router::new(Arc::new(pool.clone()));
    let mut removable = Vec::new();
    for (origin, candidates) in by_origin {
        let result = if let Some((database_oid, installation_id)) = origin {
            let origin = Origin {
                database_oid,
                installation_id,
            };
            tokio::time::timeout(ORIGIN_OPERATION_TIMEOUT, async {
                match router.connect(&origin).await {
                    Ok(route) => {
                        let result =
                            submissions_without_metadata(&route.pool, Some(&origin), &candidates)
                                .await;
                        route.close().await;
                        result
                    }
                    Err(error) => {
                        if origin_is_removed(pool, &origin).await? {
                            Ok(candidates.clone())
                        } else {
                            Err(error)
                        }
                    }
                }
            })
            .await
            .unwrap_or_else(|_| Err("Submission metadata lookup timed out".into()))
        } else {
            submissions_without_metadata(pool, None, &candidates).await
        };
        match result {
            Ok(ids) => removable.extend(ids),
            Err(error) => log!("pg_durable: retaining submission accounting: {error}"),
        }
    }
    if !removable.is_empty() {
        let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
        crate::origin::configure_metadata_transaction(&mut tx)
            .await
            .map_err(|error| error.to_string())?;
        sqlx::query(&format!(
            "DELETE FROM {schema}._submissions AS submission
             WHERE submission.instance_id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[])
               AND {no_work}"
        ))
        .bind(&removable)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
        tx.commit().await.map_err(|error| error.to_string())?;
    }
    let more = ids.len() == RECLAIM_BATCH as usize;
    *cursor = if more {
        ids.last().cloned().expect("a full page has a last ID")
    } else {
        String::new()
    };
    Ok(more)
}

async fn submissions_without_metadata(
    pool: &sqlx::PgPool,
    origin: Option<&Origin>,
    ids: &[String],
) -> Result<Vec<String>, String> {
    let local_ids: Vec<&str> = ids
        .iter()
        .map(|id| match origin {
            Some(origin) => origin_local_id(origin, id)
                .ok_or_else(|| format!("Invalid submission instance ID: {id}")),
            None => Ok(id.as_str()),
        })
        .collect::<Result<_, _>>()?;
    let mut tx = crate::origin::begin_metadata(pool, origin)
        .await
        .map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let present: HashSet<String> = sqlx::query_scalar(
        "SELECT id::pg_catalog.text FROM df.instances
         WHERE id OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[])",
    )
    .bind(&local_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| error.to_string())?
    .into_iter()
    .collect();
    tx.commit().await.map_err(|error| error.to_string())?;
    // A surviving df row still needs the ledger's trusted retirement evidence.
    Ok(ids
        .iter()
        .zip(local_ids)
        .filter(|(_, local_id)| !present.contains(*local_id))
        .map(|(id, _)| id.clone())
        .collect())
}

const TIMER_FIRED: &str = r#"pg_catalog.starts_with(q.work_item, '{"TimerFired":')"#;
const TIMER_CLEANUP_BATCH: u32 = 10_000;

fn ready_engine_trees(schema: &str, ignore_timers: bool) -> String {
    // A queued child need not have an instance yet. Both child ID formats
    // carry the root before the first `::`. Join the busy IDs: PostgreSQL can
    // rescan long queues for every tree member to check a correlated EXISTS.
    format!(
        "WITH RECURSIVE trees(root, id) AS (
             SELECT d.id, d.id FROM pg_catalog.unnest($1::pg_catalog.text[]) AS d(id)
             UNION
             SELECT t.root, i.instance_id
             FROM trees t JOIN {schema}.instances i ON i.parent_instance_id OPERATOR(pg_catalog.=) t.id
         ), busy AS (
             SELECT pg_catalog.split_part(q.instance_id, '::', 1) AS id
             FROM {schema}.orchestrator_queue q
             WHERE NOT ({ignore_timers} AND {TIMER_FIRED})
             UNION ALL
             SELECT pg_catalog.split_part(instance_id, '::', 1) FROM {schema}.worker_queue
             UNION ALL
             SELECT pg_catalog.split_part(instance_id, '::', 1) FROM {schema}.instance_locks
         ), ready AS (
             SELECT t.root, COALESCE(pg_catalog.array_agg(i.instance_id)
                 FILTER (WHERE i.instance_id IS NOT NULL), ARRAY[]::pg_catalog.text[]) AS members
             FROM trees t
             LEFT JOIN {schema}.instances i ON i.instance_id OPERATOR(pg_catalog.=) t.id
             LEFT JOIN {schema}.executions e ON e.instance_id OPERATOR(pg_catalog.=) t.id
                  AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
             LEFT JOIN (SELECT DISTINCT id FROM busy) b ON b.id OPERATOR(pg_catalog.=) t.id
             GROUP BY t.root
             HAVING pg_catalog.bool_and(
                 b.id IS NULL
                 AND (t.id OPERATOR(pg_catalog.<>) t.root OR i.parent_instance_id IS NULL)
                 AND (i.instance_id IS NULL OR COALESCE(
                     e.status OPERATOR(pg_catalog.=) ANY(ARRAY['Completed', 'Failed']), false)))
         )"
    )
}

// A prefix can reveal busy work but cannot prove tree membership. A missing
// parent can hide a running descendant from the recursive readiness check.
// Look up the members by index. If the queue has no statistics, a join can
// compare every queued row with every member.
async fn delete_unused_timers(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    ids: &[String],
) -> Result<u64, sqlx::Error> {
    let trees = ready_engine_trees(schema, true);
    let deleted = sqlx::query(&format!(
        "{trees}, timers AS (
             SELECT q.id FROM {schema}.orchestrator_queue q
             WHERE q.instance_id OPERATOR(pg_catalog.=) ANY(ARRAY(
                 SELECT t.id FROM trees t JOIN ready r ON r.root OPERATOR(pg_catalog.=) t.root))
               AND q.lock_token IS NULL AND {TIMER_FIRED}
             LIMIT $2
             FOR UPDATE OF q SKIP LOCKED
         )
         DELETE FROM {schema}.orchestrator_queue q USING timers t
         WHERE q.id OPERATOR(pg_catalog.=) t.id"
    ))
    .bind(ids)
    .bind(i64::from(TIMER_CLEANUP_BATCH))
    .execute(&mut **tx)
    .await?;
    Ok(deleted.rows_affected())
}

/// The client commits on its own connection. Use the provider's same non-forced
/// tree deletion here so a failed df delete rolls back the engine delete too.
async fn retire_engine_records(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    ids: &[String],
    single_candidate: bool,
) -> Result<Vec<String>, sqlx::Error> {
    let (roots, tree) = select_ready_engine_records(tx, schema, ids).await?;
    delete_engine_history(tx, schema, &tree, single_candidate).await?;
    Ok(roots)
}

async fn select_ready_engine_records(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    ids: &[String],
) -> Result<(Vec<String>, Vec<String>), sqlx::Error> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let trees = ready_engine_trees(schema, false);
    let ready: Vec<(String, Vec<String>)> =
        sqlx::query_as(&format!("{trees} SELECT root, members FROM ready"))
            .bind(ids)
            .fetch_all(&mut **tx)
            .await?;
    if ready.is_empty() {
        return Ok(Default::default());
    }

    // A dispatcher can commit its token during the readiness check.
    // Use a fresh READ COMMITTED snapshot and defer only that tree.
    let keys: Vec<_> = ready
        .iter()
        .flat_map(|(root, members)| std::iter::once(root).chain(members))
        .collect();
    let claimed: HashSet<String> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT pg_catalog.split_part(l.instance_id, '::', 1)
         FROM {schema}.instance_locks l
         WHERE pg_catalog.split_part(l.instance_id, '::', 1) OPERATOR(pg_catalog.=) ANY($1::pg_catalog.text[])"
    ))
    .bind(keys)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();
    let mut roots = Vec::new();
    let mut tree = Vec::new();
    for (root, members) in ready {
        if !claimed.contains(&root) && members.iter().all(|id| !claimed.contains(id)) {
            roots.push(root);
            tree.extend(members);
        }
    }
    Ok((roots, tree))
}

async fn delete_engine_history(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    tree: &[String],
    single_candidate: bool,
) -> Result<(), sqlx::Error> {
    if !tree.is_empty() {
        // The provider's PL/pgSQL body has unqualified types and operators.
        sqlx::query("SET LOCAL search_path = pg_catalog, pg_temp")
            .execute(&mut **tx)
            .await?;
        // Deferred neighbours are still locked. Keep the batch timeout
        // until a retry has isolated the large tree in its own transaction.
        if single_candidate {
            sqlx::query("SET LOCAL statement_timeout = 0")
                .execute(&mut **tx)
                .await?;
        }
        let deleted: i64 = sqlx::query_scalar(&format!(
            "SELECT instances_deleted FROM {schema}.delete_instances_atomic($1, false)"
        ))
        .bind(tree)
        .fetch_one(&mut **tx)
        .await?;
        if deleted != tree.len() as i64 {
            return Err(sqlx::Error::Protocol(
                "incomplete control engine deletion".into(),
            ));
        }
        if single_candidate {
            crate::origin::configure_metadata_transaction(tx).await?;
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;
    use crate::origin::Origin;

    #[test]
    fn initialization_retry_limit_test() {
        let mut delay = Duration::from_secs(1);
        for expected in [1, 2, 4, 8, 16, 32, 60, 60] {
            assert_eq!(delay, Duration::from_secs(expected));
            delay = next_initialization_retry(delay);
        }
        assert_eq!(
            next_initialization_retry(Duration::MAX),
            Duration::from_secs(60)
        );
    }

    #[pg_test]
    fn worker_schema_qualification_ignores_search_path() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut connection =
                    crate::origin::metadata_test_connection(&admin, &database).await;
                sqlx::raw_sql(
                    "CREATE SCHEMA worker_qualification;
                     CREATE FUNCTION worker_qualification.unexpected(name, name)
                     RETURNS boolean LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'worker operator trap'; END $$;
                     CREATE OPERATOR worker_qualification.= (
                         LEFTARG = name, RIGHTARG = name,
                         FUNCTION = worker_qualification.unexpected);
                     CREATE FUNCTION worker_qualification.now()
                     RETURNS timestamptz LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'worker function trap'; END $$;
                     CREATE SCHEMA worker_qualification_objects;
                     CREATE TABLE worker_qualification_objects.test_table(id int);
                     CREATE SEQUENCE worker_qualification_objects.test_sequence;
                     CREATE FUNCTION worker_qualification_objects.test_function()
                     RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;
                     ALTER EXTENSION pg_durable ADD SCHEMA worker_qualification_objects;
                     ALTER EXTENSION pg_durable ADD TABLE worker_qualification_objects.test_table;
                     ALTER EXTENSION pg_durable ADD SEQUENCE worker_qualification_objects.test_sequence;
                     ALTER EXTENSION pg_durable ADD FUNCTION worker_qualification_objects.test_function();",
                )
                .execute(&mut connection)
                .await
                .unwrap();

                let pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(
                        sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
                            .unwrap()
                            .username(&admin)
                            .database(&database)
                            .options([("search_path", "worker_qualification,pg_catalog")]),
                    )
                    .await
                    .unwrap();
                for catalog in [
                    "pg_extension",
                    "pg_namespace",
                    "pg_depend",
                    "pg_class",
                    "pg_proc",
                    "pg_trigger",
                ] {
                    sqlx::query(&format!(
                        "CREATE TEMP TABLE {catalog} (LIKE pg_catalog.{catalog})"
                    ))
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                sqlx::raw_sql(
                    "CREATE DOMAIN pg_temp.text AS pg_catalog.text CHECK (false);
                     CREATE DOMAIN pg_temp.jsonb AS pg_catalog.jsonb CHECK (false);
                     CREATE DOMAIN pg_temp.oid AS pg_catalog.oid CHECK (false);
                     CREATE DOMAIN pg_temp.regclass AS pg_catalog.regclass CHECK (false);
                     CREATE DOMAIN pg_temp.regprocedure AS pg_catalog.regprocedure CHECK (false);
                     CREATE DOMAIN pg_temp.uuid AS pg_catalog.uuid CHECK (false);
                     CREATE DOMAIN pg_temp.timestamptz AS pg_catalog.timestamptz CHECK (false);",
                )
                .execute(&pool)
                .await
                .unwrap();
                let shadowed: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_extension)")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert!(!shadowed);
                let error = sqlx::query("SELECT now()")
                    .execute(&pool)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("worker function trap"));
                let error = sqlx::query("SELECT 'x'::pg_catalog.name = 'x'::pg_catalog.name")
                    .execute(&pool)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("worker operator trap"));
                let shadowed_signature: bool = sqlx::query_scalar(
                    "SELECT pg_catalog.to_regprocedure('df.http(text,text,text,jsonb,integer)') IS NULL",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(shadowed_signature);
                for endpoint in [false, true] {
                    for multipart in [false, true] {
                        crate::activities::execute_http::check_http_privilege(
                            &pool, &admin, endpoint, multipart, None,
                        )
                        .await
                        .unwrap();
                    }
                }

                assert!(check_extension_exists(&pool).await);
                let epoch = capture_extension_epoch(&pool).await.unwrap().unwrap();
                assert!(!extension_epoch_replaced(&pool, epoch).await);
                assert_eq!(resolve_duroxide_schema_pool(&pool).await.unwrap(), "_duroxide");
                assert!(
                    check_duroxide_schema_owned(&pool, "worker_qualification_objects").await
                );
                assert!(
                    has_extension_owned_duroxide_objects(&pool, "worker_qualification_objects")
                        .await
                        .unwrap()
                );
                release_extension_owned_duroxide_objects(&pool, "worker_qualification_objects")
                    .await
                    .unwrap();
                assert!(
                    !has_extension_owned_duroxide_objects(&pool, "worker_qualification_objects")
                        .await
                        .unwrap()
                );
                write_worker_ready(&pool, "worker_qualification_objects", epoch)
                    .await
                    .unwrap();
                write_worker_ready(&pool, "worker_qualification_objects", epoch)
                    .await
                    .unwrap();
                let ready: bool = sqlx::query_scalar(
                    "SELECT schema_version OPERATOR(pg_catalog.=) $1
                     FROM worker_qualification_objects._worker_ready",
                )
                .bind(crate::WORKER_SCHEMA_VERSION)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(ready);
                let state = crate::types::read_backend_control_state(
                    &mut pool.acquire().await.unwrap(),
                )
                .await
                .unwrap();
                assert_eq!(state.extension_oid, epoch);
                assert_eq!(state.schema, "_duroxide");
                pool.close().await;
                sqlx::raw_sql(
                    "ALTER EXTENSION pg_durable DROP SCHEMA worker_qualification_objects;
                     DROP SCHEMA worker_qualification_objects CASCADE;
                     DROP SCHEMA worker_qualification CASCADE;",
                )
                .execute(&mut connection)
                .await
                .unwrap();
                connection.close().await.unwrap();
            });
    }

    #[pg_test]
    fn maintenance_queries_bound_candidates_and_preserve_work() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut connection = crate::origin::metadata_test_connection(&admin, &database).await;
            let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2)
                .connect_with(sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string()).unwrap()
                    .username(&admin).database(&database)).await.unwrap();
            sqlx::raw_sql(
                "CREATE SCHEMA maintenance_candidate_test;
                 CREATE TABLE maintenance_candidate_test.instances(instance_id text PRIMARY KEY, current_execution_id bigint, parent_instance_id text);
                 CREATE TABLE maintenance_candidate_test.executions(instance_id text, execution_id bigint, status text);
                 CREATE TABLE maintenance_candidate_test._origins(database_oid bigint, installation_id uuid, PRIMARY KEY(database_oid,installation_id));
                 CREATE TABLE maintenance_candidate_test.history(instance_id text);
                 CREATE TABLE maintenance_candidate_test.worker_queue(instance_id text);
                 CREATE TABLE maintenance_candidate_test.orchestrator_queue(instance_id text);
                 CREATE TABLE maintenance_candidate_test.instance_locks(instance_id text);
                 CREATE TABLE maintenance_candidate_test._submissions(instance_id text PRIMARY KEY);
                 INSERT INTO maintenance_candidate_test.instances
                 SELECT 'pgdf-42-00000000000000000000000000000001-' || lpad(to_hex(n),8,'0'),1,NULL FROM generate_series(1,3500) n;
                 INSERT INTO maintenance_candidate_test.instances
                 SELECT lpad(to_hex(n),8,'0'),1,NULL FROM generate_series(1,1300) n;
                 INSERT INTO maintenance_candidate_test.instances VALUES ('sub::legacy',1,NULL),('00000001::2::child',1,NULL);
                 INSERT INTO maintenance_candidate_test.executions SELECT instance_id,1,'Failed' FROM maintenance_candidate_test.instances;",
            ).execute(&mut connection).await.unwrap();
            let mut cursor = String::new();
            let first = legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor).await.unwrap();
            assert_eq!(first.len(), RECLAIM_BATCH as usize);
            assert!(first.iter().all(|id| id.len() == 8));
            let second = legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor).await.unwrap();
            assert_eq!(second.len(), 300);
            assert!(first.last().unwrap() < second.first().unwrap());
            assert!(legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor).await.unwrap().is_empty());
            assert!(cursor.is_empty());

            sqlx::query("INSERT INTO maintenance_candidate_test._submissions
                         SELECT 'quota-' || lpad(n::text, 8, '0') FROM generate_series(1,2500) n")
                .execute(&mut connection).await.unwrap();
            let mut submission_cursor = String::new();
            let mut pages = 1;
            while cleanup_submissions(&pool, "maintenance_candidate_test", &mut submission_cursor).await.unwrap() {
                pages += 1;
                assert!(pages <= 3);
            }
            assert_eq!(pages, 3);
            assert!(submission_cursor.is_empty());
            for table in ["instances","executions","history","orchestrator_queue","worker_queue","instance_locks"] {
                sqlx::query("INSERT INTO maintenance_candidate_test._submissions VALUES ('quota-guard')")
                    .execute(&mut connection).await.unwrap();
                sqlx::query(&format!("INSERT INTO maintenance_candidate_test.{table}(instance_id) VALUES ('quota-guard')"))
                    .execute(&mut connection).await.unwrap();
                assert!(!cleanup_submissions(&pool, "maintenance_candidate_test", &mut submission_cursor).await.unwrap());
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._submissions")
                    .fetch_one(&mut connection).await.unwrap();
                assert_eq!(count, 1, "retain submission while {table} has work");
                sqlx::query(&format!("DELETE FROM maintenance_candidate_test.{table} WHERE instance_id = 'quota-guard'"))
                    .execute(&mut connection).await.unwrap();
                assert!(!cleanup_submissions(&pool, "maintenance_candidate_test", &mut submission_cursor).await.unwrap());
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._submissions")
                    .fetch_one(&mut connection).await.unwrap();
                assert_eq!(count, 0);
            }

            let removed = Origin { database_oid: u32::MAX, installation_id: uuid::Uuid::from_u128(9) };
            sqlx::query("INSERT INTO maintenance_candidate_test._origins VALUES ($1,$2)")
                .bind(i64::from(removed.database_oid)).bind(removed.installation_id)
                .execute(&mut connection).await.unwrap();
            for table in ["instances","executions","history","orchestrator_queue","worker_queue","instance_locks"] {
                sqlx::query(&format!("INSERT INTO maintenance_candidate_test.{table}(instance_id) VALUES ($1)"))
                    .bind(format!("{}::1::child", removed.engine_id("deadbeef"))).execute(&mut connection).await.unwrap();
                let mut registration_cursor = (0,uuid::Uuid::nil());
                assert!(cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor).await.unwrap());
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._origins").fetch_one(&mut connection).await.unwrap();
                assert_eq!(count,1,"must retain registration for {table}");
                sqlx::query(&format!("DELETE FROM maintenance_candidate_test.{table} WHERE instance_id = $1"))
                    .bind(format!("{}::1::child", removed.engine_id("deadbeef"))).execute(&mut connection).await.unwrap();
            }
            let mut registration_cursor = (0,uuid::Uuid::nil());
            cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._origins").fetch_one(&mut connection).await.unwrap();
            assert_eq!(count,0);
            assert!(!cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor).await.unwrap());
            register_origin_in_schema(&pool,"maintenance_candidate_test",&removed).await.unwrap();
            let mut gc = connection.begin().await.unwrap();
            sqlx::query("SELECT database_oid FROM maintenance_candidate_test._origins FOR UPDATE")
                .fetch_all(&mut *gc).await.unwrap();
            let gc_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *gc).await.unwrap();
            let registration = register_origin_in_schema(&pool,"maintenance_candidate_test",&removed);
            tokio::pin!(registration);
            {
                let deadline = tokio::time::sleep(Duration::from_secs(1));
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        result = &mut registration => panic!("registration must wait for GC row lock: {result:?}"),
                        _ = &mut deadline => panic!("concurrent registration lock wait not observed"),
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {
                            let waiting: bool = sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                            ).bind(gc_pid).fetch_one(&mut *gc).await.unwrap();
                            if waiting { break; }
                        }
                    }
                }
            }
            sqlx::query("DELETE FROM maintenance_candidate_test._origins").execute(&mut *gc).await.unwrap();
            gc.commit().await.unwrap();
            registration.await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._origins").fetch_one(&mut connection).await.unwrap();
            assert_eq!(count,1,"registration must survive concurrent GC deletion");
            sqlx::query("DROP SCHEMA maintenance_candidate_test CASCADE").execute(&mut connection).await.unwrap();
            pool.close().await;

            let mut tx = connection.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                 SELECT lpad(to_hex(n),8,'0'),'00000000',current_user::regrole,'completed',now(),now()
                 FROM generate_series(1,11000) n",
            ).execute(&mut *tx).await.unwrap();
            // Retained rows must not consume the candidate budget.
            let satellite = Some(ActiveRoots::Satellite(42, &[],Instant::now()+Duration::from_secs(10)));
            let boundary = retention_boundary(&mut tx,30,10000,100000,satellite).await.unwrap();
            let page = retention_candidates(&mut tx,&boundary,None,Some(1000),false).await.unwrap();
            assert_eq!(page.len(),1000);
            let next = retention_candidates(&mut tx,&boundary,Some(&page.last().unwrap().id),Some(1000),false).await.unwrap();
            assert!(next.is_empty());
            let boundary = retention_boundary(&mut tx,30,12000,100000,satellite).await.unwrap();
            let retained = retention_candidates(&mut tx,&boundary,None,Some(1000),false).await.unwrap();
            assert!(retained.is_empty());
            sqlx::query("UPDATE df.instances SET completed_at=now()-interval '31 days' WHERE id='00002af8'")
                .execute(&mut *tx).await.unwrap();
            let aged = retention_candidates(&mut tx,&boundary,None,Some(1000),false).await.unwrap();
            assert_eq!(aged.len(),1);
            assert_eq!(aged[0].id,"00002af8");
            sqlx::raw_sql(
                "SAVEPOINT revised;
                 UPDATE df.instances SET completed_at=now() WHERE id='00002af8';
                 DELETE FROM df.instances WHERE id='00000001';
                 INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                 VALUES ('00000001','00000000',current_user::regrole,'completed',now(),now());"
            ).execute(&mut *tx).await.unwrap();
            assert!(!lock_origin_candidate(&mut tx,&aged[0]).await.unwrap(),"changed completion");
            assert!(!lock_origin_candidate(&mut tx,&page[0]).await.unwrap(),"replaced ID");
            sqlx::query("ROLLBACK TO revised").execute(&mut *tx).await.unwrap();
            assert!(lock_origin_candidate(&mut tx,&aged[0]).await.unwrap());
            assert!(lock_origin_candidate(&mut tx,&page[0]).await.unwrap());
            sqlx::query(
                "UPDATE df.instances SET submitted_by=(n+1000000)::oid::regrole
                 FROM generate_series(1,$1::int) n WHERE id=lpad(to_hex(n),8,'0')",
            ).bind(RETENTION_MAX_ROLE_KEYS as i32).execute(&mut *tx).await.unwrap();
            let capped = retention_boundary(&mut tx,30,2,100000,satellite).await.unwrap();
            let excess = retention_candidates(&mut tx,&capped,None,None,false).await.unwrap();
            assert_eq!(excess.len(),11000 - RETENTION_MAX_ROLE_KEYS as usize - 2,
                "roles with one row must not disable per-role retention");
            let capped = retention_boundary(&mut tx,30,2,100,satellite).await.unwrap();
            let excess = retention_candidates(&mut tx,&capped,None,None,false).await.unwrap();
            assert_eq!(excess.len(),10900,"small roles still count towards the database limit");
            let fallback = retention_boundary(&mut tx,30,1,1,satellite).await.unwrap();
            let aged = retention_candidates(&mut tx,&fallback,None,None,false).await.unwrap();
            assert_eq!(aged.len(),1,"too many actual role keys must disable count eviction");
            assert_eq!(aged[0].id,"00002af8");
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }

    #[pg_test]
    fn control_retention_advances_past_running_instances() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let test_admin = admin.clone();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            crate::origin::with_metadata_test_database(&admin, &database, move |database| async move {
                let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
                    .unwrap().username(&test_admin).database(&database);
                let url = sqlx::ConnectOptions::to_url_lossy(&options);
                let mut config = crate::types::backend_provider_config(url.as_str(), "retention_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
                let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2)
                    .connect_with(options.options([("search_path", "retention_path,pg_catalog,pg_temp")]))
                    .await.unwrap();
                sqlx::raw_sql(
                    "CREATE SCHEMA retention_path;
                     CREATE DOMAIN retention_path.text AS pg_catalog.text
                         CONSTRAINT retention_text_trap CHECK (false);
                     CREATE FUNCTION retention_path.greater(pg_catalog.text, pg_catalog.text)
                     RETURNS boolean LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'retention operator trap'; END $$;
                     CREATE OPERATOR retention_path.> (FUNCTION = retention_path.greater,
                         LEFTARG = pg_catalog.text, RIGHTARG = pg_catalog.text);",
                ).execute(&pool).await.unwrap();
                let error = sqlx::query("SELECT 'cursor'::text").execute(&pool).await.unwrap_err();
                assert!(error.to_string().contains("retention_text_trap"));
                let error = sqlx::query("SELECT 'b'::pg_catalog.text > 'a'::pg_catalog.text")
                    .execute(&pool).await.unwrap_err();
                assert!(error.to_string().contains("retention operator trap"));

                let mut tx = pool.begin().await.unwrap();
                sqlx::raw_sql(
                    "SET CONSTRAINTS ALL DEFERRED;
                     INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                     SELECT lpad(to_hex(n),8,'0'),lpad(to_hex(n),8,'0'),current_user::regrole,
                         CASE WHEN n BETWEEN 1 AND 1000 THEN 'cancelled' ELSE 'completed' END,
                         CASE WHEN n=0 THEN now() ELSE now()-interval '60 days' END,
                         CASE WHEN n=0 THEN now() WHEN n>1000 THEN now()-interval '40 days' END
                     FROM generate_series(0,1003) n;
                     INSERT INTO df.instances(id,root_node,submitted_by,status,created_at)
                     VALUES ('ffffffff','ffffffff',current_user::regrole,'running',now()-interval '90 days');
                     INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                     SELECT id,id,'SQL','SELECT 1',
                         CASE WHEN status='cancelled' THEN 'running' ELSE status END,submitted_by
                     FROM df.instances;",
                ).execute(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                sqlx::raw_sql(
                    "INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                     SELECT id,'retention-test',created_at,created_at FROM df.instances WHERE id <> '000003ea';
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     SELECT id,1,CASE WHEN status='completed' THEN 'Completed' ELSE 'Running' END,
                         created_at,completed_at FROM df.instances WHERE id <> '000003ea';
                     INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('000003ea','{}',now(),now());
                     INSERT INTO retention_engine.instances(instance_id,orchestration_name,parent_instance_id,created_at,updated_at)
                     VALUES ('child','retention-test','000003eb',now(),now()),
                            ('grandchild','retention-test','child',now(),now());
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at)
                     VALUES ('child',1,'Completed',now()),('grandchild',1,'Running',now());",
                ).execute(&pool).await.unwrap();

                let mut tx = pool.begin().await.unwrap();
                sqlx::query("INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                             VALUES ('00000000::1::child','{}',now(),now()),
                                    ('000003e9','{\"TimerFired\": {\"instance\": \"000003e9\"}}',now()+interval '30 seconds',now())")
                    .execute(&mut *tx).await.unwrap();
                let boundary = retention_boundary(&mut tx,90,2,2,Some(ActiveRoots::Control("retention_engine"))).await.unwrap();
                assert_eq!(boundary.role_ids,vec!["000003e9"],"running or queued work cannot consume a cap slot");
                assert_eq!(boundary.database_id.as_deref(),Some("000003e9"));
                let removed = delete_unused_timers(&mut tx,"retention_engine",&boundary.role_ids).await.unwrap();
                assert_eq!(removed,1,"an unused near-due timer must not delay a ranked tree");
                tx.rollback().await.unwrap();

                let mut snapshot = pool.begin().await.unwrap();
                sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                    .execute(&mut *snapshot).await.unwrap();
                let satellite = ActiveRoots::Satellite(42,&[],Instant::now()+Duration::from_secs(10));
                let boundary = retention_boundary(&mut snapshot,30,10000,100000,Some(satellite)).await.unwrap();
                sqlx::query("UPDATE df.instances SET updated_at=now() WHERE id='000003e9'")
                    .execute(&pool).await.unwrap();
                let page = retention_candidates(&mut snapshot,&boundary,Some("000003e8"),Some(2),false).await.unwrap();
                snapshot.commit().await.unwrap();
                let mut recheck = pool.begin().await.unwrap();
                assert!(!lock_origin_candidate(&mut recheck,&page[0]).await.unwrap(),"defer the changed row");
                assert!(lock_origin_candidate(&mut recheck,&page[1]).await.unwrap(),"other candidates remain reachable");
                recheck.rollback().await.unwrap();

                // Cancel the blocked ranking statement (the same 57014 as a
                // statement timeout), then release the table for age selection.
                let mut blocked = pool.begin().await.unwrap();
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *blocked).await.unwrap();
                sqlx::query("SET LOCAL statement_timeout = '1500ms'").execute(&mut *blocked).await.unwrap();
                let mut gate = pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *gate).await.unwrap();
                let release = async {
                    let mut first = None;
                    for _ in 0..400 {
                        sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *gate).await.unwrap();
                        let waiting: Option<String> = sqlx::query_scalar(
                            "SELECT query_start::pg_catalog.text FROM pg_stat_activity
                             WHERE pid=$1 AND pg_backend_pid()=ANY(pg_blocking_pids(pid))",
                        ).bind(pid).fetch_optional(&mut *gate).await.unwrap();
                        if let Some(started) = waiting {
                            if first.as_ref().is_some_and(|initial| *initial != started) {
                                break;
                            }
                            if first.is_none() {
                                sqlx::query("SELECT pg_cancel_backend($1)").bind(pid)
                                    .execute(&mut *gate).await.unwrap();
                            }
                            first = Some(started);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    gate.rollback().await.unwrap();
                };
                let fallback = async {
                    let age_only = retention_boundary(&mut blocked,30,1,1,Some(ActiveRoots::Control("retention_engine"))).await.unwrap();
                    assert!(age_only.roles.is_empty() && age_only.database_id.is_none());
                    let page = retention_candidates(&mut blocked,&age_only,None,Some(1),true).await.unwrap();
                    assert_eq!(page[0].id,"00000001");
                };
                tokio::join!(fallback, release);
                blocked.rollback().await.unwrap();

                // A lock timeout must fall back to age like a ranking timeout.
                // The first satellite's setup used most of its budget, so its
                // ranking must stop well before the usual lock timeout.
                for (budget, lock_timeout) in [(200, "1500ms"), (10_000, "200ms")] {
                    let mut late = pool.begin().await.unwrap();
                    crate::origin::configure_metadata_transaction(&mut late).await.unwrap();
                    sqlx::query(&format!("SET LOCAL lock_timeout = '{lock_timeout}'"))
                        .execute(&mut *late).await.unwrap();
                    let mut gate = pool.begin().await.unwrap();
                    sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                        .execute(&mut *gate).await.unwrap();
                    let started = Instant::now();
                    let satellite = ActiveRoots::Satellite(42,&[],started+Duration::from_millis(budget));
                    let fallback = retention_boundary(&mut late,30,1,1,Some(satellite)).await.unwrap();
                    assert!(started.elapsed() < Duration::from_secs(1));
                    gate.rollback().await.unwrap();
                    let aged = retention_candidates(&mut late,&fallback,None,Some(1),false).await.unwrap();
                    assert_eq!(aged[0].id,"00000001","the expired row is reachable within this slice");
                    late.rollback().await.unwrap();
                }

                // These timeouts also close the session. Report them rather
                // than the failed rollback, so the origin gets another slice.
                let socket_dir: String = sqlx::query_scalar("SHOW unix_socket_directories")
                    .fetch_one(&pool).await.unwrap();
                let socket = sqlx::postgres::PgPoolOptions::new().max_connections(1)
                    .connect_with(pool.connect_options().as_ref().clone().socket(socket_dir))
                    .await.unwrap();
                for (session, setting, pause) in [
                    (&pool, "idle_in_transaction_session_timeout", Duration::from_millis(250)),
                    (&socket, "idle_in_transaction_session_timeout", Duration::from_millis(250)),
                    #[cfg(any(feature = "pg17", feature = "pg18"))]
                    (&pool, "transaction_timeout", Duration::ZERO),
                ] {
                    let mut gate = pool.begin().await.unwrap();
                    sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                        .execute(&mut *gate).await.unwrap();
                    let mut closed = session.begin().await.unwrap();
                    sqlx::query(&format!("SET LOCAL {setting} = '100ms'"))
                        .execute(&mut *closed).await.unwrap();
                    tokio::time::sleep(pause).await;
                    let satellite = ActiveRoots::Satellite(42,&[],Instant::now()+Duration::from_secs(10));
                    let Err(error) = retention_boundary(&mut closed,30,1,1,Some(satellite)).await else {
                        panic!("{setting} must close the session");
                    };
                    assert!(retirement_interrupted(&error),"{setting}: {error}");
                    gate.rollback().await.unwrap();
                }
                socket.close().await;

                let mut gate = pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE retention_engine.executions IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *gate).await.unwrap();
                let origin = Origin { database_oid: 42, installation_id: uuid::Uuid::from_u128(7) };
                let active = satellite_active_roots(
                    store.pool(),"retention_engine",&origin,Instant::now()+Duration::from_secs(10)
                ).await.unwrap();
                assert!(active.is_none(),"a lock timeout must leave the satellite to check age");

                // The gate holds one of two management slots. The other must
                // stay usable while the control ranking waits.
                let mut cursor = None;
                let ranking = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor);
                let status_write = async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while !sqlx::query_scalar::<_,bool>(
                            "SELECT EXISTS (SELECT FROM pg_locks
                             WHERE relation='retention_engine.executions'::regclass AND NOT granted)"
                        ).fetch_one(&mut *gate).await.unwrap() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.expect("the ranking must reach the gate");
                    drop(tokio::time::timeout(Duration::from_millis(500),pool.acquire())
                        .await.expect("the ranking occupied the last management slot").unwrap());
                    gate.rollback().await.unwrap();
                };
                let (first, ()) = tokio::join!(ranking, status_write);
                assert!(first.unwrap().deleted_ids.is_empty());
                assert!(cursor.is_some(), "the blocked prefix must take several transactions");

                let mut selected = begin_engine_retirement(&pool).await.unwrap();
                let (ids, versions): (Vec<_>, Vec<_>) = retention_candidates(
                    &mut selected, &cursor.as_ref().unwrap().boundary, Some("000003e8"), Some(3), true
                ).await.unwrap().into_iter().map(|row| (row.id, row.xmin)).unzip();
                assert_eq!(ids,["000003e9","000003ea","000003eb"]);
                selected.commit().await.unwrap();
                let mut lock = pool.begin().await.unwrap();
                sqlx::query("SELECT id FROM df.instances WHERE id='000003e9' FOR UPDATE")
                    .fetch_one(&mut *lock).await.unwrap();
                sqlx::query("UPDATE df.instances SET updated_at=now() WHERE id='000003eb'")
                    .execute(&pool).await.unwrap();
                let mut recheck = begin_engine_retirement(&pool).await.unwrap();
                let unchanged = relock_expired_instances_tx(&mut recheck,&ids,&versions).await.unwrap();
                assert_eq!(unchanged,["000003ea"],"skip rows locked or changed between the commits");
                recheck.rollback().await.unwrap();
                while let Some(page) = &cursor {
                    let previous = page.after_id.clone();
                    let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                    assert!(stats.deleted_ids.is_empty(),"locked, queued and running trees must all survive");
                    assert!(cursor.as_ref().is_none_or(|next|next.after_id>previous));
                }

                let mut checks = pool.begin().await.unwrap();
                let root = ["000003eb".to_string()];
                let pair = [root[0].clone(), "00000000".to_string()];
                let count_locks = "SELECT count(*) FROM pg_catalog.pg_locks
                    WHERE pid=pg_backend_pid() AND locktype='advisory'";
                for status in ["ContinuedAsNew", "Unknown"] {
                    sqlx::query("UPDATE retention_engine.executions SET status=$1 WHERE instance_id='grandchild'")
                        .bind(status).execute(&mut *checks).await.unwrap();
                    assert!(retire_engine_records(&mut checks,"retention_engine",&root,true).await.unwrap().is_empty());
                }
                sqlx::raw_sql(
                    "UPDATE retention_engine.executions SET status='Completed' WHERE instance_id='grandchild';
                     INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('000003eb::1::deadbeef','{}',now(),now());"
                ).execute(&mut *checks).await.unwrap();
                let retired = retire_engine_records(&mut checks,"retention_engine",&pair,false).await.unwrap();
                assert_eq!(retired,["00000000"],"a queued child must defer only its root");
                checks.rollback().await.unwrap();
                let mut checks = pool.begin().await.unwrap();
                sqlx::raw_sql(
                    "UPDATE retention_engine.executions SET status='Completed' WHERE instance_id='grandchild';
                     DELETE FROM retention_engine.orchestrator_queue;"
                ).execute(&mut *checks).await.unwrap();
                checks.commit().await.unwrap();
                let mut checks = pool.begin().await.unwrap();
                sqlx::query("INSERT INTO retention_engine.instance_locks(instance_id,lock_token,locked_at,locked_until)
                             VALUES ('grandchild','held',1,2)")
                    .execute(&mut *checks).await.unwrap();
                let retired = retire_engine_records(&mut checks,"retention_engine",&pair,false).await.unwrap();
                assert_eq!(retired,["00000000"],"a dispatch token must defer only its tree");
                let held: i64 = sqlx::query_scalar(count_locks).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(held,0);
                checks.rollback().await.unwrap();

                // A missing parent disconnects a live grandchild from the
                // recursive tree even though its ID still names the root.
                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                sqlx::raw_sql(
                    "INSERT INTO retention_engine.instances(instance_id,orchestration_name,parent_instance_id,created_at,updated_at)
                     VALUES ('000003eb::1::deadbeef::1::cafebabe','retention-test','000003eb::1::deadbeef',now(),now());
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at)
                     VALUES ('000003eb::1::deadbeef::1::cafebabe',1,'Running',now());
                     INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('000003eb::1::deadbeef::1::cafebabe','{\"TimerFired\":{}}',now(),now());"
                ).execute(&mut *checks).await.unwrap();
                let deleted = delete_unused_timers(&mut checks,"retention_engine",&root).await.unwrap();
                assert_eq!(deleted,0,"the disconnected grandchild needs its wake-up timer");
                assert!(retire_engine_records(&mut checks,"retention_engine",&root,true).await.unwrap().is_empty(),
                    "the remaining timer must still defer the root by prefix");
                checks.rollback().await.unwrap();

                // Leave one deferred row (e8) and one ready tree (eb) in
                // the page. Only the isolated retry may run without a timeout.
                sqlx::raw_sql(
                    "CREATE TABLE retention_engine.delete_gate(id int);
                     CREATE FUNCTION retention_engine.pause_delete() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF current_setting('statement_timeout') <> '0' THEN RAISE EXCEPTION 'bounded batch'; END IF;
                         PERFORM 1 FROM retention_engine.delete_gate;
                         RAISE EXCEPTION 'isolated delete reached gate';
                     END $$;
                     CREATE TRIGGER pause_delete BEFORE DELETE ON retention_engine.history
                     FOR EACH STATEMENT EXECUTE FUNCTION retention_engine.pause_delete();"
                ).execute(&pool).await.unwrap();
                sqlx::raw_sql(
                    "SAVEPOINT dispatch;
                     SELECT id FROM df.instances WHERE id='000003ea' FOR UPDATE;
                     LOCK TABLE retention_engine.delete_gate IN ACCESS EXCLUSIVE MODE;
                     SET LOCAL lock_timeout = '250ms';"
                ).execute(&mut *lock).await.unwrap();
                let mut tx = pool.begin().await.unwrap();
                let boundary = retention_boundary(&mut tx,30,10000,100000,None).await.unwrap();
                tx.rollback().await.unwrap();
                cursor = Some(ControlRetentionPage { after_id: Some("000003e7".into()), limit: 2, boundary });
                let error = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap_err();
                assert!(error.to_string().contains("bounded batch"),"{error}");
                let deferred = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                assert!(deferred.deleted_ids.is_empty());
                let dispatch = async {
                    let pid = tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            if let Some(pid) = sqlx::query_scalar::<_,i32>(
                                "SELECT pid FROM pg_locks WHERE relation='retention_engine.delete_gate'::regclass
                                 AND NOT granted"
                            ).fetch_optional(&mut *lock).await.unwrap() {
                                break pid;
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.expect("retention must reach the engine delete");
                    // The gate holds one of two management slots. The other
                    // must still be usable while the provider deletes history.
                    let mut available = tokio::time::timeout(Duration::from_millis(500),pool.acquire())
                        .await.expect("the delete occupied the last management slot").unwrap();
                    sqlx::query("INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                                 VALUES ('000003e8','{}',now(),now())")
                        .execute(&mut *available).await.unwrap();
                    sqlx::query("SELECT id FROM df.instances WHERE id='000003e8' FOR KEY SHARE")
                        .fetch_one(&mut *lock).await.expect("retention blocked a deferred neighbour's signal");
                    assert!(sqlx::query("SELECT id FROM df.instances WHERE id='000003eb' FOR KEY SHARE SKIP LOCKED")
                        .fetch_optional(&mut *lock).await.unwrap().is_none(),"the retiring root must stay locked");
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('000003e8'))")
                        .execute(&mut *lock).await.expect("retention blocked unrelated dispatch");
                    let ack = sqlx::query(
                        "UPDATE retention_engine.instances
                         SET current_execution_id=GREATEST(current_execution_id,1), updated_at=now()
                         WHERE instance_id='000003e8'"
                    ).execute(&mut *lock).await.expect("retention blocked an unrelated acknowledgement");
                    assert_eq!(ack.rows_affected(),1);
                    let locks: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_locks WHERE pid=$1 AND locktype='advisory'"
                    ).bind(pid).fetch_one(&mut *lock).await.unwrap();
                    assert_eq!(locks,0,"no dispatch locks during the delete");
                    sqlx::query("ROLLBACK TO dispatch").execute(&mut *lock).await.unwrap();
                };
                let (retired, ()) = tokio::join!(
                    retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor), dispatch);
                let error = retired.unwrap_err();
                assert!(error.to_string().contains("isolated delete reached gate"),"{error}");
                sqlx::raw_sql(
                    "DROP FUNCTION retention_engine.pause_delete() CASCADE;
                     DELETE FROM retention_engine.orchestrator_queue WHERE instance_id='000003e8';"
                ).execute(&pool).await.unwrap();

                sqlx::raw_sql(
                    "INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('000003eb','{\"TimerFired\":{}}',now()-interval '1 minute',now()),
                            ('child','{\"TimerFired\":{}}',now()+interval '30 seconds',now()),
                            ('grandchild','{\"TimerFired\":{}}',now()+interval '1 day',now()),
                            ('00000000','{\"TimerFired\":{}}',now()+interval '1 day',now());"
                ).execute(&pool).await.unwrap();
                sqlx::query("SAVEPOINT timer_claim").execute(&mut *lock).await.unwrap();
                for blocker in [
                    "UPDATE retention_engine.executions SET status='Running' WHERE instance_id='grandchild'",
                    "UPDATE retention_engine.instances SET parent_instance_id='00000002' WHERE instance_id='000003eb'",
                    "INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('000003eb::1::deadbeef','{}',now(),now())",
                    "INSERT INTO retention_engine.worker_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('child','{}',now(),now())",
                    "INSERT INTO retention_engine.instance_locks(instance_id,lock_token,locked_at,locked_until)
                     VALUES ('grandchild','held',1,2)",
                ] {
                    let mut checks = begin_engine_retirement(&pool).await.unwrap();
                    sqlx::query(blocker).execute(&mut *checks).await.unwrap();
                    let deleted = delete_unused_timers(&mut checks,"retention_engine",&pair).await.unwrap();
                    assert_eq!(deleted,1,"only the ready peer's timer may go: {blocker}");
                    let peer: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM retention_engine.orchestrator_queue
                                                          WHERE instance_id='00000000')")
                        .fetch_one(&mut *checks).await.unwrap();
                    assert!(!peer,"the ready peer's timer must be removed");
                    sqlx::query("SELECT id FROM retention_engine.orchestrator_queue
                                 WHERE instance_id='grandchild' FOR UPDATE NOWAIT")
                        .fetch_one(&mut *lock).await.expect("an unready tree's timer must stay unlocked");
                    sqlx::query("ROLLBACK TO timer_claim").execute(&mut *lock).await.unwrap();
                    checks.rollback().await.unwrap();
                }

                // The dispatcher has claimed the timer but its token has
                // not committed. Its peer must still retire without waiting.
                sqlx::raw_sql(
                    "SELECT id FROM retention_engine.orchestrator_queue
                     WHERE instance_id='grandchild' FOR UPDATE SKIP LOCKED;
                     INSERT INTO retention_engine.instance_locks(instance_id,lock_token,locked_at,locked_until)
                     VALUES ('grandchild','claiming',1,2);"
                ).execute(&mut *lock).await.unwrap();
                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                sqlx::query("SET LOCAL lock_timeout = '250ms'").execute(&mut *checks).await.unwrap();
                let deleted = delete_unused_timers(&mut checks,"retention_engine",&pair).await.unwrap();
                assert_eq!(deleted,3,"remove unclaimed timers whether visible, nearly due or distant");
                let held: i64 = sqlx::query_scalar(count_locks).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(held,0);
                checks.commit().await.unwrap();
                let remaining: Vec<String> = sqlx::query_scalar("SELECT instance_id FROM retention_engine.orchestrator_queue")
                    .fetch_all(&mut *lock).await.unwrap();
                assert_eq!(remaining,["grandchild"]);
                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                let retired = retire_engine_records(&mut checks,"retention_engine",&pair,false).await.unwrap();
                assert_eq!(retired,["00000000"],"a claimed timer must defer only its tree");
                let held: i64 = sqlx::query_scalar(count_locks).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(held,0);
                checks.rollback().await.unwrap();
                sqlx::query("ROLLBACK TO timer_claim").execute(&mut *lock).await.unwrap();

                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                sqlx::query("UPDATE retention_engine.orchestrator_queue SET lock_token='claimed'")
                    .execute(&mut *checks).await.unwrap();
                assert_eq!(delete_unused_timers(&mut checks,"retention_engine",&root).await.unwrap(),0);
                assert!(retire_engine_records(&mut checks,"retention_engine",&root,true).await.unwrap().is_empty());
                checks.rollback().await.unwrap();
                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                assert_eq!(delete_unused_timers(&mut checks,"retention_engine",&root).await.unwrap(),1);
                checks.commit().await.unwrap();

                let mut checks = pool.begin().await.unwrap();
                let page = ["00000001".to_string(),"000003ea".to_string(),root[0].clone()];
                let mut retired = retire_engine_records(&mut checks,"retention_engine",&page,false).await.unwrap();
                retired.sort();
                assert_eq!(retired,["000003ea","000003eb"],"retire complete trees and missing roots");
                let held: i64 = sqlx::query_scalar(count_locks).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(held,0);
                checks.rollback().await.unwrap();

                let mut checks = begin_engine_retirement(&pool).await.unwrap();
                // Model a long history without inserting millions of events.
                sqlx::raw_sql(
                    "CREATE FUNCTION retention_engine.slow_delete() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF current_setting('statement_timeout') <> '0' OR current_setting('lock_timeout') = '0' THEN
                             RAISE EXCEPTION 'expected an unrestricted delete with bounded lock waits';
                         END IF;
                         PERFORM pg_sleep(5.2);
                         RETURN NULL;
                     END $$;
                     CREATE TRIGGER slow_delete BEFORE DELETE ON retention_engine.instances
                     FOR EACH STATEMENT EXECUTE FUNCTION retention_engine.slow_delete();"
                ).execute(&mut *checks).await.unwrap();
                let retired = retire_engine_records(&mut checks,"retention_engine",&root,true).await.unwrap();
                assert_eq!(retired,root);
                let held: i64 = sqlx::query_scalar(count_locks).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(held,0);
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM retention_engine.instances WHERE instance_id IN ('000003eb','child','grandchild')"
                ).fetch_one(&mut *checks).await.unwrap();
                assert_eq!(remaining,0,"the whole terminal tree must retire");
                checks.rollback().await.unwrap();

                sqlx::raw_sql(
                    "INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('grandchild','{\"TimerFired\":{}}',now(),now());
                     CREATE FUNCTION retention_engine.reject_batch() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF current_setting('statement_timeout') = '0' THEN RAISE EXCEPTION 'unbounded metadata delete'; END IF;
                         IF (SELECT count(*) FROM removed) > 1 THEN RAISE EXCEPTION 'batch too large'; END IF;
                         RETURN NULL;
                     END $$;
                     CREATE TRIGGER reject_batch AFTER DELETE ON df.instances
                     REFERENCING OLD TABLE AS removed FOR EACH STATEMENT
                     EXECUTE FUNCTION retention_engine.reject_batch();"
                ).execute(&pool).await.unwrap();
                let mut tx = pool.begin().await.unwrap();
                let boundary = retention_boundary(&mut tx,30,10000,100000,Some(ActiveRoots::Control("retention_engine"))).await.unwrap();
                tx.rollback().await.unwrap();
                cursor = Some(ControlRetentionPage { after_id: Some("000003e8".into()), limit: 1000, boundary });
                let error = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap_err();
                assert!(error.to_string().contains("batch too large"),"{error}");
                let timers: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM retention_engine.orchestrator_queue WHERE instance_id='grandchild'"
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(timers,0,"timer cleanup must commit before a failed history delete");
                for expected in ["000003ea", "000003eb"] {
                    let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                    assert_eq!(stats.deleted_ids, vec![expected]);
                    assert_eq!(stats.nodes_deleted,1);
                }
                let retained: Vec<String> = sqlx::query_scalar(
                    "SELECT instance_id FROM retention_engine.instances
                     WHERE instance_id IN ('000003e9','000003eb','child','grandchild')",
                ).fetch_all(&pool).await.unwrap();
                assert_eq!(retained,vec!["000003e9"],"only the locked tree must remain");
                lock.rollback().await.unwrap();
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM df.instances WHERE id IN ('000003ea','000003eb')",
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(remaining,0,"unlocked peers must be removed");
                let running: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM df.instances d
                     JOIN df.nodes n ON n.instance_id=d.id
                     JOIN retention_engine.instances i ON i.instance_id=d.id
                     JOIN retention_engine.executions e ON e.instance_id=d.id
                         AND e.execution_id=i.current_execution_id
                     WHERE d.status='cancelled' AND e.status='Running'",
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(running,1000,"all blocked roots and their nodes must remain intact");

                sqlx::query(
                    "UPDATE retention_engine.executions SET status='Completed',completed_at=now()
                     WHERE instance_id='00000001'",
                ).execute(&pool).await.unwrap();
                let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                assert_eq!(stats.deleted_ids,vec!["00000001"]);
                sqlx::query("INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                             SELECT '000003e9','{\"TimerFired\":{}}',now(),now() FROM generate_series(0,$1)")
                    .bind(i64::from(TIMER_CLEANUP_BATCH)).execute(&pool).await.unwrap();
                let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                assert!(stats.deleted_ids.is_empty(),"one batch must leave a timer and defer the tree");
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM retention_engine.orchestrator_queue WHERE instance_id='000003e9'"
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(remaining,1,"the first timer batch must commit independently");
                assert!(cursor.is_some(),"a full batch needs a prompt continuation");
                let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                assert_eq!(stats.deleted_ids,["000003e9"],"the next slice must finish the same root");
                assert_eq!(stats.nodes_deleted,1);
                assert!(cursor.is_none());
                let protected: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM df.instances WHERE id IN ('00000000','ffffffff')",
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(protected,2,"young terminal and ordinary running rows must be retained");
                store.cleanup_schema().await.unwrap();
                pool.close().await;
            }).await;
        });
    }

    #[pg_test]
    fn control_retention_bounds_deletes_while_a_skipped_row_is_locked() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let test_admin = admin.clone();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            crate::origin::with_metadata_test_database(&admin, &database, move |database| async move {
                let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
                    .unwrap().username(&test_admin).database(&database);
                let url = sqlx::ConnectOptions::to_url_lossy(&options);
                let mut config = crate::types::backend_provider_config(url.as_str(), "retention_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = PostgresProvider::new_with_config(config).await.unwrap();
                let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2)
                    .connect_with(options).await.unwrap();
                // The relock casts xmin after taking its snapshot and before
                // locking any row. Pause there to let an update commit.
                sqlx::raw_sql(
                    "SET CONSTRAINTS ALL DEFERRED;
                     INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                     SELECT id,id,current_user::regrole,'completed',now()-interval '60 days',now()-interval '60 days'
                     FROM unnest(ARRAY['00000001','00000002']) AS t(id);
                     INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                     SELECT id,id,'SQL','SELECT 1',status,submitted_by FROM df.instances;
                     INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                     SELECT id,'retention-test',created_at,created_at FROM df.instances;
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     SELECT id,1,'Completed',created_at,completed_at FROM df.instances;
                     CREATE TABLE retention_engine.relock_gate(id int);
                     CREATE FUNCTION retention_engine.pause_relock(xid) RETURNS text LANGUAGE plpgsql AS $$
                     BEGIN
                         IF current_query() LIKE '%saved(id, version)%' THEN
                             PERFORM 1 FROM retention_engine.relock_gate;
                         END IF;
                         RETURN format('%s',$1);
                     END $$;
                     CREATE CAST (xid AS text) WITH FUNCTION retention_engine.pause_relock(xid);
                     CREATE FUNCTION retention_engine.check_delete() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF NOT EXISTS (SELECT FROM df.instances WHERE id='00000001' AND xmax=pg_current_xact_id()::xid) THEN
                             RAISE EXCEPTION 'expected the relock to keep the skipped row locked';
                         END IF;
                         IF current_setting('statement_timeout') = '0' THEN
                             RAISE EXCEPTION 'unbounded delete with a skipped row locked';
                         END IF;
                         RETURN NULL;
                     END $$;
                     CREATE TRIGGER check_delete BEFORE DELETE ON retention_engine.history
                     FOR EACH STATEMENT EXECUTE FUNCTION retention_engine.check_delete();"
                ).execute(&pool).await.unwrap();
                let mut gate = pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE retention_engine.relock_gate IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *gate).await.unwrap();
                let change_neighbour = async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while !sqlx::query_scalar::<_,bool>(
                            "SELECT EXISTS (SELECT FROM pg_locks
                             WHERE relation='retention_engine.relock_gate'::regclass AND NOT granted)"
                        ).fetch_one(&mut *gate).await.unwrap() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.expect("the relock must reach the gate");
                    sqlx::query("UPDATE df.instances SET updated_at=now() WHERE id='00000001'")
                        .execute(&pool).await.unwrap();
                    gate.rollback().await.unwrap();
                };
                let mut cursor = None;
                let (retired, ()) = tokio::join!(
                    retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor), change_neighbour);
                assert_eq!(retired.unwrap().deleted_ids,["00000002"],"only the changed row must be deferred");
                store.cleanup_schema().await.unwrap();
                pool.close().await;
            }).await;
        });
    }

    async fn drop_after_polls<T>(
        mut polls: i64,
        future: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|context| {
            polls -= 1;
            match future.as_mut().poll(context) {
                std::task::Poll::Ready(output) => std::task::Poll::Ready(Some(output)),
                std::task::Poll::Pending if polls == 0 => std::task::Poll::Ready(None),
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await
    }

    #[pg_test]
    fn dropped_satellite_slices_leave_no_transaction_open() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let test_admin = admin.clone();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            crate::origin::with_metadata_test_database(&admin, &database, move |database| async move {
                let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
                    .unwrap().username(&test_admin).database(&database);
                let url = sqlx::ConnectOptions::to_url_lossy(&options);
                let mut config = crate::types::backend_provider_config(url.as_str(), "retention_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = PostgresProvider::new_with_config(config).await.unwrap();
                let mut observer = sqlx::PgConnection::connect_with(&options).await.unwrap();
                let (database_oid, installation_id): (i64, uuid::Uuid) = sqlx::query_as(
                    "SELECT d.oid::bigint, i.id FROM pg_database d CROSS JOIN df._installation i
                     WHERE d.datname = current_database()",
                ).fetch_one(&mut observer).await.unwrap();
                let origin = Origin { database_oid: u32::try_from(database_oid).unwrap(), installation_id };
                sqlx::raw_sql(&format!(
                    "SET CONSTRAINTS ALL DEFERRED;
                     INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                     VALUES ('00000001','00000001',current_user::regrole,'completed',now()-interval '60 days',now()-interval '60 days');
                     INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                     VALUES ('00000001','00000001','SQL','SELECT 1','completed',current_user::regrole);
                     INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                     VALUES ('{engine_id}','retention-test',now(),now());
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     VALUES ('{engine_id}',1,'Completed',now(),now());
                     CREATE TABLE public.autocommitted(polls bigint);",
                    engine_id = origin.engine_id("00000001"),
                )).execute(&mut observer).await.unwrap();

                // A deadline can drop the slice at any await, so stop at each
                // in turn. Both pools then have to reuse their only connection.
                for polls in 1.. {
                    let mut pools = Vec::new();
                    for _ in 0..2 {
                        pools.push(sqlx::postgres::PgPoolOptions::new().max_connections(1)
                            .connect_with(options.clone()).await.unwrap());
                    }
                    let mut page = OriginRetentionPage::default();
                    let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
                    let finished = drop_after_polls(polls, retire_origin_instances(
                        &pools[0], &pools[1], "retention_engine", &origin, 30, &mut page, deadline,
                    )).await;
                    for pool in &pools {
                        sqlx::query("INSERT INTO public.autocommitted VALUES ($1)")
                            .bind(polls).execute(pool).await.unwrap();
                    }
                    let committed: i64 = sqlx::query_scalar("SELECT count(*) FROM public.autocommitted WHERE polls=$1")
                        .bind(polls).fetch_one(&mut observer).await.unwrap();
                    assert_eq!(committed,2,"a slice dropped after {polls} polls left a transaction open");
                    for pool in pools {
                        pool.close().await;
                    }
                    if let Some(result) = finished {
                        assert_eq!(result.unwrap(),OriginStep::Advance);
                        break;
                    }
                }
                let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM df.instances")
                    .fetch_one(&mut observer).await.unwrap();
                assert_eq!(remaining,0,"the last slice must run to completion");
                observer.close().await.unwrap();
                store.cleanup_schema().await.unwrap();
            }).await;
        });
    }

    #[pg_test]
    fn control_retention_retires_large_trees_beside_long_queues() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let test_admin = admin.clone();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            crate::origin::with_metadata_test_database(&admin, &database, move |database| async move {
                let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
                    .unwrap().username(&test_admin).database(&database);
                let url = sqlx::ConnectOptions::to_url_lossy(&options);
                let mut config = crate::types::backend_provider_config(url.as_str(), "retention_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = PostgresProvider::new_with_config(config).await.unwrap();
                let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2)
                    .connect_with(options).await.unwrap();
                // Comparing every timer with every member takes well over the
                // five-second statement limit. Skip ANALYZE: after a burst of
                // starts, PostgreSQL plans these queries without statistics
                // and goes by row sizes. With these, PostgreSQL 17 does compare
                // them all given a correlated EXISTS or a plain timer join.
                sqlx::raw_sql(
                    "SET CONSTRAINTS ALL DEFERRED;
                     INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                     VALUES ('00000001','00000001',current_user::regrole,'completed',now()-interval '60 days',now()-interval '60 days');
                     INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                     VALUES ('00000001','00000001','SQL','SELECT 1','completed',current_user::regrole);
                     INSERT INTO retention_engine.instances(instance_id,orchestration_name,parent_instance_id,created_at,updated_at)
                     SELECT lpad(to_hex(n),8,'0'),'retention-test',NULL,now(),now() FROM generate_series(1,50001) n
                     UNION ALL
                     SELECT '00000001::1::' || lpad(to_hex(n),8,'0'),'retention-test','00000001',now(),now()
                     FROM generate_series(1,2000) n;
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at)
                     SELECT instance_id,1,CASE WHEN instance_id LIKE '00000001%' THEN 'Completed' ELSE 'Running' END,now()
                     FROM retention_engine.instances;
                     INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     SELECT instance_id,'{\"TimerFired\":{\"instance\":\"' || instance_id || '\",\"execution_id\":1,\"id\":2,\"fire_at_ms\":4102444800000}}',
                         now()+interval '1 day',now()
                     FROM retention_engine.executions WHERE status='Running';"
                ).execute(&pool).await.unwrap();
                let mut cursor = None;
                let stats = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor).await.unwrap();
                assert_eq!(stats.deleted_ids,["00000001"]);
                let remaining: (i64, i64) = sqlx::query_as(
                    "SELECT (SELECT count(*) FROM retention_engine.instances),
                            (SELECT count(*) FROM retention_engine.orchestrator_queue)"
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(remaining,(50_000,50_000),"only the finished tree must go");
                store.cleanup_schema().await.unwrap();
                pool.close().await;
            }).await;
        });
    }

    #[pg_test]
    fn satellite_metadata_startup_ignores_untrusted_search_paths() {
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut connection = crate::origin::metadata_test_connection(&admin, &database).await;
            let (database_oid, installation_id): (i64, uuid::Uuid) = sqlx::query_as(
                "SELECT d.oid::bigint, i.id FROM pg_catalog.pg_database d CROSS JOIN df._installation i
                 WHERE d.datname = pg_catalog.current_database()",
            ).fetch_one(&mut connection).await.unwrap();
            let origin = Origin { database_oid: u32::try_from(database_oid).unwrap(), installation_id };
            sqlx::raw_sql(
                "CREATE SCHEMA origin_path_trap;
                 CREATE TABLE origin_path_trap.user_path_probe(value integer);
                 INSERT INTO origin_path_trap.user_path_probe VALUES (86);
                 CREATE FUNCTION origin_path_trap.equal_oid(oid, oid) RETURNS bool
                 LANGUAGE plpgsql IMMUTABLE SECURITY INVOKER AS $fn$
                 BEGIN RAISE EXCEPTION 'ORIGIN_PATH_CANARY'; END $fn$;
                 CREATE OPERATOR origin_path_trap.= (FUNCTION = origin_path_trap.equal_oid,
                     LEFTARG = oid, RIGHTARG = oid);
                 CREATE FUNCTION origin_path_trap.identity_canary() RETURNS uuid
                 LANGUAGE plpgsql IMMUTABLE SECURITY INVOKER AS $fn$
                 BEGIN RAISE EXCEPTION 'ORIGIN_VIEW_CANARY'; END $fn$",
            ).execute(&mut connection).await.unwrap();
            let quoted_database = format!("\"{}\"", database.replace('"', "\"\""));
            let quoted_worker = format!("\"{}\"", crate::types::get_worker_role().replace('"', "\"\""));
            // pgrx may initialize its private cluster with the OS user, without
            // the configured worker login. Supply the origin metadata contract
            // without making the test worker a superuser.
            //
            let worker_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)",
            ).bind(crate::types::get_worker_role()).fetch_one(&mut connection).await.unwrap();
            if !worker_exists {
                sqlx::raw_sql(&format!(
                    "CREATE ROLE {quoted_worker} LOGIN BYPASSRLS NOINHERIT;
                     GRANT CONNECT ON DATABASE {quoted_database} TO {quoted_worker};
                     GRANT USAGE ON SCHEMA df, origin_path_trap TO {quoted_worker};
                     GRANT SELECT ON ALL TABLES IN SCHEMA df, origin_path_trap TO {quoted_worker};
                     GRANT DELETE ON df.instances, df.nodes TO {quoted_worker};
                     GRANT UPDATE (status, updated_at, completed_at) ON df.instances TO {quoted_worker};
                     GRANT UPDATE (status, result, status_details, updated_at) ON df.nodes TO {quoted_worker}"
                )).execute(&mut connection).await.unwrap();
            }
            let control = Arc::new(sqlx::postgres::PgPoolOptions::new().max_connections(1)
                .connect_with(sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string()).unwrap()
                    .database(&database).options([("search_path", "pg_catalog,pg_temp")]))
                .await.unwrap());
            let router = Router::new(control.clone());
            for setting in [
                format!("ALTER DATABASE {quoted_database} SET search_path = origin_path_trap, pg_catalog"),
                format!("ALTER ROLE {quoted_worker} IN DATABASE {quoted_database} SET search_path = origin_path_trap, pg_catalog"),
            ] {
                sqlx::query(&setting).execute(&mut connection).await.unwrap();
                // This probe intentionally observes unmodified login defaults,
                // without using the reserved worker as a workflow executor.
                let mut unsafe_connection = sqlx::PgConnection::connect_with(
                    &sqlx::postgres::PgConnectOptions::new()
                        .username(&crate::types::get_worker_role())
                        .host(&crate::types::get_host()).port(crate::types::get_port())
                        .database(&database)
                ).await.unwrap();
                let marker = sqlx::query("SELECT '1'::oid = '1'::oid")
                    .fetch_one(&mut unsafe_connection).await.unwrap_err();
                assert!(marker.to_string().contains("ORIGIN_PATH_CANARY"));
                let user_value: i32 = sqlx::query_scalar("SELECT value FROM user_path_probe")
                    .fetch_one(&mut unsafe_connection).await.unwrap();
                assert_eq!(user_value, 86);
                unsafe_connection.close().await.unwrap();

                let route = router.connect(&origin).await.unwrap();
                let path: String = sqlx::query_scalar("SHOW search_path").fetch_one(route.pool.as_ref()).await.unwrap();
                assert_eq!(path, "pg_catalog,pg_temp");
                let mut tx = crate::origin::begin_metadata(&route.pool, Some(&origin)).await.unwrap();
                // Exercise the previously unqualified role-join operator.
                sqlx::query("SELECT r.rolname FROM pg_catalog.pg_roles r JOIN df._installation i ON r.oid = r.oid LIMIT 1")
                    .fetch_all(&mut *tx).await.unwrap();
                tx.rollback().await.unwrap();
                route.close().await;
                assert!(!origin_is_removed(&control, &origin).await.unwrap());
                let old = Origin { installation_id: uuid::Uuid::new_v4(), ..origin.clone() };
                assert!(origin_is_removed(&control, &old).await.unwrap());
                // Leave the DB default clean so the second iteration tests the
                // role-in-database default independently.
                sqlx::query(&format!("ALTER DATABASE {quoted_database} RESET search_path"))
                    .execute(&mut connection).await.unwrap();
            }
            sqlx::query(&format!("ALTER ROLE {quoted_worker} IN DATABASE {quoted_database} RESET search_path"))
                .execute(&mut connection).await.unwrap();
            let mut locked = connection.begin().await.unwrap();
            sqlx::query("LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *locked).await.unwrap();
            let unavailable = origin_is_removed(&control, &origin).await.unwrap_err();
            assert!(unavailable.contains("lock timeout"), "{unavailable}");
            locked.rollback().await.unwrap();
            assert!(!origin_is_removed(&control, &origin).await.unwrap());
            sqlx::raw_sql(
                "ALTER TABLE df._installation RENAME TO original_identity;
                 CREATE VIEW df._installation AS SELECT origin_path_trap.identity_canary() AS id",
            ).execute(&mut connection).await.unwrap();
            let error = match router.connect(&origin).await {
                Ok(route) => { route.close().await; panic!("counterfeit route was admitted"); }
                Err(error) => error,
            };
            assert!(error.contains(crate::origin::REPLACED), "{error}");
            assert!(!error.contains("ORIGIN_VIEW_CANARY"));
            assert!(origin_is_removed(&control, &origin).await.unwrap());
            sqlx::raw_sql(
                "DROP VIEW df._installation;
                 ALTER TABLE df.original_identity RENAME TO _installation",
            ).execute(&mut connection).await.unwrap();
            assert!(!origin_is_removed(&control, &origin).await.unwrap());
            control.close().await;
            sqlx::query("DROP SCHEMA origin_path_trap CASCADE").execute(&mut connection).await.unwrap();
            if !worker_exists {
                sqlx::raw_sql(&format!(
                    "DROP OWNED BY {quoted_worker};
                     DROP ROLE {quoted_worker}"
                )).execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
        });
    }

    #[test]
    fn worker_origin_retention_advances_past_running_and_undecidable_prefix() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                for undecidable_prefix in [false, true] {
                    let mut page = OriginRetentionPage::default();
                    let mut deleted = Vec::new();
                    let mut attempts = Vec::new();
                    let target = format!("{:08x}", RECLAIM_BATCH + 1);
                    let mut passes = 0;
                    while page.after_id.as_deref() != Some(target.as_str()) {
                        let candidates: Vec<_> = (u32::from(!undecidable_prefix)
                            ..=RECLAIM_BATCH + 1)
                            .map(|index| OriginRetentionCandidate {
                                id: format!("{index:08x}"),
                                xmin: "1".into(),
                            })
                            .filter(|candidate| {
                                page.after_id
                                    .as_ref()
                                    .is_none_or(|last| candidate.id > *last)
                            })
                            .take(RECLAIM_BATCH as usize)
                            .collect();
                        assert!(candidates.len() <= RECLAIM_BATCH as usize);
                        let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
                        let _ = retire_origin_candidates(
                            candidates,
                            &mut page,
                            deadline,
                            |candidate| {
                                let id = candidate.id;
                                attempts.push(id.clone());
                                let result = if id == "00000000" {
                                    Err(sqlx::Error::Protocol("engine state undecidable".into()))
                                } else {
                                    if id == target {
                                        deleted.push(id);
                                    }
                                    Ok(OriginStep::Advance)
                                };
                                std::future::ready(result)
                            },
                        )
                        .await;
                        passes += 1;
                        assert!(
                            passes <= 3,
                            "retention must not restart at the skipped prefix"
                        );
                    }
                    assert_eq!(passes, if undecidable_prefix { 3 } else { 2 });
                    assert_eq!(
                        attempts.len(),
                        RECLAIM_BATCH as usize + 1 + usize::from(undecidable_prefix)
                    );
                    assert_eq!(deleted, vec![target]);
                }
            });
    }

    #[test]
    fn origin_retention_retries_a_stalled_scan_once_by_age() {
        let origin = (42, uuid::Uuid::from_u128(7));
        for ranked in [false, true] {
            let mut cursor = OriginRetentionCursor::default();
            assert!(cursor.enter(origin));
            if ranked {
                cursor.page.boundary = Some(RetentionBoundary {
                    expires_before: "2026-01-01".into(),
                    database_id: Some("00000002".into()),
                    ..Default::default()
                });
            }
            assert!(cursor.resume_after_pass(None, true));
            assert!(cursor.finish_round());
            assert!(cursor.enter(origin));
            assert!(matches!(cursor.page.retry, Some(OriginRetry::AgeOnly)));
            if ranked {
                let boundary = cursor.page.boundary.as_ref().unwrap();
                assert_eq!(boundary.expires_before, "2026-01-01");
                assert!(boundary.database_id.is_none());
            }
            assert!(!cursor.resume_after_pass(None, true));
            assert!(!cursor.finish_round());
            assert!(!cursor.enter(origin));
        }
    }

    #[test]
    fn origin_retention_resumes_full_timer_batches() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let origin = (42, uuid::Uuid::from_u128(7));
                for previous in [None, Some("00000000".to_string())] {
                    let mut cursor = OriginRetentionCursor::default();
                    assert!(cursor.enter(origin));
                    cursor.page.after_id = previous.clone();
                    cursor.page.boundary = Some(RetentionBoundary {
                        database_id: Some("00000004".into()),
                        ..Default::default()
                    });
                    cursor.page.retry = Some(OriginRetry::Candidate("00000001".into()));
                    for _ in 0..2 {
                        let candidate = OriginRetentionCandidate {
                            id: "00000001".into(),
                            xmin: "1".into(),
                        };
                        let step = retire_origin_candidates(
                            vec![candidate],
                            &mut cursor.page,
                            Instant::now() + ORIGIN_OPERATION_TIMEOUT,
                            |_| std::future::ready(Ok(OriginStep::MoreTimers)),
                        )
                        .await
                        .unwrap();
                        assert_eq!(step, OriginStep::MoreTimers);
                        cursor.resume_after_timer_batch();
                        assert!(cursor.finish_round());
                        assert!(cursor.enter(origin));
                        assert_eq!(cursor.page.after_id, previous);
                        assert!(cursor.page.retry.is_none());
                        assert_eq!(
                            cursor
                                .page
                                .boundary
                                .as_ref()
                                .unwrap()
                                .database_id
                                .as_deref(),
                            Some("00000004")
                        );
                    }
                }
            });
    }

    #[test]
    fn worker_origin_retention_timeout_keeps_candidate_progress() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let origin = (42, uuid::Uuid::from_u128(7));
                let mut cursor = OriginRetentionCursor::default();
                assert!(cursor.enter(origin));
                cursor.page.boundary = Some(RetentionBoundary {
                    database_id: Some("00000004".into()),
                    ..Default::default()
                });
                let candidate = |id: &str| OriginRetentionCandidate {
                    id: id.into(),
                    xmin: "1".into(),
                };
                let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
                let stalled = |_| {
                    within_origin_slice(
                        Instant::now() + Duration::from_millis(1),
                        std::future::pending(),
                    )
                };
                let error = retire_origin_candidates(
                    vec![candidate("00000001")],
                    &mut cursor.page,
                    deadline,
                    stalled,
                )
                .await
                .unwrap_err();
                assert!(retirement_interrupted(&error));
                assert_eq!(cursor.page.after_id, None, "the first row did not commit");
                assert!(cursor.resume_after_pass(None, true));
                assert!(cursor.enter((43, uuid::Uuid::from_u128(8))));
                assert!(cursor.page.retry.is_none());
                assert!(cursor.enter(origin));
                assert_eq!(cursor.page.after_id, None);
                assert_eq!(
                    cursor
                        .page
                        .boundary
                        .as_ref()
                        .unwrap()
                        .database_id
                        .as_deref(),
                    Some("00000004")
                );
                let mut retired = Vec::new();
                retire_origin_candidates(
                    vec![candidate("00000001")],
                    &mut cursor.page,
                    deadline,
                    |row| {
                        retired.push(row.id);
                        std::future::ready(Ok(OriginStep::Advance))
                    },
                )
                .await
                .unwrap();
                // The first delete completed after the slice expired.
                let error = retire_origin_candidates(
                    vec![candidate("00000002")],
                    &mut cursor.page,
                    Instant::now(),
                    |row| {
                        retired.push(row.id);
                        std::future::ready(Ok(OriginStep::Advance))
                    },
                )
                .await
                .unwrap_err();
                assert!(retirement_interrupted(&error));
                assert_eq!(retired, vec!["00000001"]);
                assert!(cursor.resume_after_pass(None, true));
                assert!(cursor.enter(origin));
                assert_eq!(cursor.page.after_id.as_deref(), Some("00000001"));
                assert!(
                    cursor.page.retry.is_none(),
                    "the next row was not attempted"
                );
                let error = retire_origin_candidates(
                    vec![candidate("00000002")],
                    &mut cursor.page,
                    deadline,
                    stalled,
                )
                .await
                .unwrap_err();
                assert!(retirement_interrupted(&error));
                assert!(cursor.resume_after_pass(Some("00000001".into()), true));
                assert!(cursor.enter(origin));
                assert_eq!(cursor.page.after_id.as_deref(), Some("00000001"));
                let error = retire_origin_candidates(
                    vec![candidate("00000002")],
                    &mut cursor.page,
                    deadline,
                    stalled,
                )
                .await
                .unwrap_err();
                assert!(retirement_interrupted(&error));
                assert!(cursor.resume_after_pass(Some("00000001".into()), true));
                assert!(cursor.enter(origin));
                assert_eq!(
                    cursor.page.after_id.as_deref(),
                    Some("00000002"),
                    "skip a persistently stalled row after its retry"
                );

                retire_origin_candidates(
                    Vec::new(),
                    &mut cursor.page,
                    deadline,
                    |_| -> std::future::Ready<Result<OriginStep, sqlx::Error>> {
                        panic!("an exhausted page cannot retire an instance");
                    },
                )
                .await
                .unwrap();
                assert!(!cursor.resume_after_pass(Some("00000002".to_string()), false));
                assert_eq!(cursor.page.after_id, None);
                assert!(!cursor.enter(origin));
                let mut progress = MaintenanceProgress {
                    control: false,
                    legacy: false,
                    origins: false,
                    engine: false,
                    registrations: false,
                    submissions: false,
                };
                assert!(!progress.finish_slice(&mut cursor));
                assert!(cursor.enter(origin));
                let candidates = vec![candidate("00000002")];
                retire_origin_candidates(candidates, &mut cursor.page, deadline, |candidate| {
                    retired.push(candidate.id);
                    std::future::ready(Ok(OriginStep::Advance))
                })
                .await
                .unwrap();
                assert_eq!(retired, vec!["00000001", "00000002"]);
            });
    }

    #[pg_test]
    fn retention_keys_survive_page_deletes_and_later_completions() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut connection = crate::origin::metadata_test_connection(&admin, &database).await;
            let mut tx = connection.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                 SELECT id,id,owner,CASE WHEN id='0000000c' THEN 'running' ELSE 'completed' END,
                        NULL,now()-age_days*interval '1 day'
                 FROM (VALUES
                    ('00000001',current_user::regrole,1),
                    ('00000006',current_user::regrole,1),
                    ('00000003',current_user::regrole,1),
                    ('00000004',current_user::regrole,3),
                    ('00000002','pg_monitor'::regrole,2),
                    ('00000007','pg_monitor'::regrole,2),
                    ('00000005','pg_monitor'::regrole,3),
                    ('00000008','pg_read_all_data'::regrole,NULL),
                    ('00000009','pg_read_all_data'::regrole,NULL),
                    ('0000000a','pg_read_all_data'::regrole,NULL),
                    ('0000000b','pg_signal_backend'::regrole,NULL),
                    ('0000000c',current_user::regrole,NULL)
                 ) t(id,owner,age_days)",
            ).execute(&mut *tx).await.unwrap();
            let satellite = Some(ActiveRoots::Satellite(42, &[],Instant::now()+Duration::from_secs(10)));
            let role_only = retention_boundary(&mut tx,30,2,100,satellite).await.unwrap();
            let page = retention_candidates(&mut tx,&role_only,None,None,false).await.unwrap();
            let ids: Vec<_> = page.iter().map(|row| row.id.as_str()).collect();
            assert_eq!(ids,["00000001","00000004","00000005","00000008"]);

            let origin = (42, uuid::Uuid::from_u128(7));
            let mut cursor = OriginRetentionCursor::default();
            assert!(cursor.enter(origin));
            cursor.page.boundary = Some(retention_boundary(&mut tx,30,2,5,satellite).await.unwrap());
            let mut deleted = Vec::new();
            loop {
                let previous = cursor.page.after_id.clone();
                let mut page = retention_candidates(&mut tx,cursor.page.boundary.as_ref().unwrap(),
                    previous.as_deref(),Some(1),false).await.unwrap();
                let Some(candidate) = page.pop() else { break };
                sqlx::query("DELETE FROM df.instances WHERE id=$1").bind(&candidate.id).execute(&mut *tx).await.unwrap();
                if deleted.is_empty() {
                    sqlx::query("UPDATE df.instances SET status='completed',completed_at=clock_timestamp() WHERE id='0000000c'")
                        .execute(&mut *tx).await.unwrap();
                }
                cursor.page.after_id = Some(candidate.id.clone());
                deleted.push(candidate.id);
                assert!(cursor.resume_after_pass(previous, false));
                assert!(cursor.enter((43, uuid::Uuid::from_u128(8))));
                assert!(cursor.page.boundary.is_none());
                assert!(cursor.enter(origin));
            }
            assert_eq!(deleted,["00000001","00000004","00000005","00000008","00000009","0000000a"]);
            let next_scan = retention_boundary(&mut tx,30,2,5,satellite).await.unwrap();
            let page = retention_candidates(&mut tx,&next_scan,None,None,false).await.unwrap();
            assert_eq!(page.len(),1);
            assert_eq!(page[0].id,"00000003","the later completion counts only on the next scan");
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }

    #[test]
    fn worker_origin_retention_cursor_is_scoped_to_installation() {
        let first = (42, uuid::Uuid::from_u128(7));
        let replacement = (42, uuid::Uuid::from_u128(8));
        let mut cursor = OriginRetentionCursor::default();
        cursor.enter(first);
        cursor.page.after_id = Some("deadbeef".to_string());
        assert!(cursor.resume_after_pass(None, false));
        cursor.enter((43, uuid::Uuid::from_u128(8)));
        assert_eq!(cursor.page.after_id, None);
        cursor.enter(first);
        assert_eq!(cursor.page.after_id.as_deref(), Some("deadbeef"));
        cursor.enter(replacement);
        assert_eq!(cursor.page.after_id, None);
        cursor.page.after_id = Some("cafebabe".to_string());
        cursor.enter((43, uuid::Uuid::from_u128(8)));
        assert_eq!(cursor.page.after_id, None);
        cursor.page.after_id = Some("deadbeef".to_string());
        assert!(!cursor.resume_after_pass(Some("deadbeef".to_string()), false));
        assert_eq!(cursor.page.after_id, None);
        assert!(!cursor.enter((43, uuid::Uuid::from_u128(8))));
        assert!(cursor.enter((43, uuid::Uuid::from_u128(9))));
    }

    #[test]
    fn origin_retention_exhaustion_lasts_for_entire_cycle() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let origins: Vec<_> = (1..=4).map(|oid| (oid, uuid::Uuid::from_u128(7))).collect();
                let mut cursor = OriginRetentionCursor::default();
                let mut attempts = [0; 4];
                for cycle in 0..2 {
                    let mut visits = [0; 4];
                    let mut rounds = 0;
                    loop {
                        rounds += 1;
                        for (index, origin) in origins.iter().enumerate() {
                            if !cursor.enter(*origin) {
                                continue;
                            }
                            visits[index] += 1;
                            let previous = cursor.page.after_id.clone();
                            // Empty, persistently failing, unavailable, and long scan.
                            if index != 2 {
                                let count = match index {
                                    1 => 1,
                                    3 => 9,
                                    _ => 0,
                                };
                                let candidates: Vec<_> = (1..=count)
                                    .map(|n| OriginRetentionCandidate {
                                        id: format!("{n:08x}"),
                                        xmin: "1".into(),
                                    })
                                    .filter(|row| {
                                        cursor
                                            .page
                                            .after_id
                                            .as_ref()
                                            .is_none_or(|last| row.id > *last)
                                    })
                                    .take(2)
                                    .collect();
                                let full = candidates.len() == 2;
                                let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
                                let result = retire_origin_candidates(
                                    candidates,
                                    &mut cursor.page,
                                    deadline,
                                    |_| {
                                        attempts[index] += 1;
                                        std::future::ready(if index == 1 {
                                            Err(sqlx::Error::Protocol("persistent failure".into()))
                                        } else {
                                            Ok(OriginStep::Advance)
                                        })
                                    },
                                )
                                .await;
                                if result.is_ok() && !full {
                                    cursor.page.after_id = None;
                                }
                            }
                            cursor.resume_after_pass(previous, false);
                        }
                        if !cursor.finish_round() {
                            break;
                        }
                        assert!(rounds < 10, "exhausted origins must not restart a cycle");
                    }
                    assert_eq!(rounds, 5);
                    assert_eq!(visits, [1, 2, 1, 5]);
                    assert_eq!(attempts, [0, cycle + 1, 0, 9 * (cycle + 1)]);
                    let mut progress = MaintenanceProgress {
                        control: false,
                        legacy: false,
                        origins: false,
                        engine: true,
                        registrations: false,
                        submissions: false,
                    };
                    assert!(progress.finish_slice(&mut cursor));
                    for origin in &origins {
                        assert!(!cursor.enter(*origin));
                    }
                    progress.engine = false;
                    assert!(!progress.finish_slice(&mut cursor));
                    assert!(progress.origins);
                }
            });
    }

    #[test]
    fn origin_retention_discards_pending_deleted_registrations() {
        let mut cursor = OriginRetentionCursor::default();
        let removed = (42, uuid::Uuid::from_u128(7));
        assert!(cursor.enter(removed));
        cursor.page.after_id = Some("00000001".into());
        assert!(cursor.resume_after_pass(None, false));
        assert!(cursor.finish_round());
        // The registration is no longer seen on the following registry traversal.
        assert!(!cursor.finish_round());
        assert!(cursor.pending.is_empty());
    }

    #[test]
    fn worker_legacy_orphans_exclude_satellites_and_malformed_namespaces() {
        let origin = Origin {
            database_oid: 42,
            installation_id: uuid::Uuid::from_u128(7),
        };
        let failed = vec![
            "deadbeef".to_string(),
            "cafebabe".to_string(),
            origin.engine_id("deadbeef"),
            format!("{}::2::cafebabe", origin.engine_id("deadbeef")),
            "pgdf-invalid".to_string(),
            "sub::child".to_string(),
            "deadbeef::sub::child".to_string(),
            "deadbeef::2::cafebabe".to_string(),
        ];
        assert_eq!(
            select_orphans(failed, &HashSet::from(["cafebabe".to_string()])),
            vec!["deadbeef".to_string()]
        );
    }

    #[test]
    fn worker_origin_orphans_require_matching_database_and_installation() {
        let origin = Origin {
            database_oid: 42,
            installation_id: uuid::Uuid::from_u128(7),
        };
        let other_database = Origin {
            database_oid: 43,
            ..origin.clone()
        };
        let replacement = Origin {
            installation_id: uuid::Uuid::from_u128(8),
            ..origin.clone()
        };
        let candidates = vec![
            origin.engine_id("deadbeef"),
            origin.engine_id("cafebabe"),
            other_database.engine_id("deadbeef"),
            replacement.engine_id("deadbeef"),
            "deadbeef".to_string(),
            "pgdf-invalid".to_string(),
            format!("{}::2::12345678", origin.engine_id("deadbeef")),
            format!("{}::2::12345678::3::abcdef12", origin.engine_id("deadbeef")),
        ];
        assert_eq!(
            select_origin_orphans(
                &origin,
                candidates,
                &HashSet::from(["cafebabe".to_string()])
            ),
            vec![origin.engine_id("deadbeef")]
        );
    }

    #[test]
    fn worker_origin_local_id_accepts_only_canonical_roots() {
        let origin = Origin {
            database_oid: 42,
            installation_id: uuid::Uuid::from_u128(7),
        };
        let root = origin.engine_id("deadbeef");
        assert_eq!(origin_local_id(&origin, &root), Some("deadbeef"));
        assert_eq!(
            origin_local_id(&origin, &format!("{root}::1::cafebabe")),
            None
        );
        assert_eq!(
            origin_local_id(&origin, &origin.engine_id("invalid!")),
            None
        );
        assert_eq!(origin_local_id(&origin, "deadbeef"), None);
        assert_eq!(
            origin_local_id(&origin, &root.replacen("pgdf-42-", "pgdf-042-", 1)),
            None
        );
    }
}
