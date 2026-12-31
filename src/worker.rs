// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! Background worker for pg_durable
//!
//! This module sets up and runs the Duroxide background worker that processes
//! durable functions.

use pgrx::bgworkers::*;
use pgrx::prelude::*;
use sqlx::Connection;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use duroxide::runtime;
use duroxide::{Client, InstanceFilter};
use duroxide_pg::PostgresProvider;
use tokio::time::Instant;
use tracing_subscriber::EnvFilter;

use crate::origin::{Origin, Route, Router};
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

    // duroxide-pg reads its pool limit from the environment on each startup.
    // SAFETY: This worker is still single-threaded. A current-thread runtime
    // can start blocking threads that read the environment, so never set it
    // while rebuilding the provider.
    unsafe {
        std::env::set_var(
            "DUROXIDE_PG_POOL_MAX",
            get_max_duroxide_connections().to_string(),
        );
    }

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

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| error!("pg_durable: failed to create tokio runtime: {e}"));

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
    // Return normally after SIGTERM. A replacement worker could replay steps
    // whose SQL is still running in orphaned backends on a live server.
    log!("pg_durable: duroxide background worker terminated cleanly");
}

/// Run the duroxide runtime with proper shutdown handling
async fn run_duroxide_runtime(http_policy: Arc<HttpPolicy>) {
    const INIT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
    // Paced so that a persistently mismatching epoch cannot spin on full runtime
    // initialization (migrations, provider construction, dispatcher startup).
    const STALE_RUNTIME_RETRY_INTERVAL: Duration = Duration::from_secs(1);
    let heartbeat_interval = get_heartbeat_interval();
    // Startup retries and runtime replacement must not postpone a pending scan.
    let mut next_reconcile =
        tokio::time::Instant::now() + get_reconcile_interval().min(Duration::from_secs(60));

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
        error!(
            "pg_durable: max_duroxide_connections={} is below minimum 2. Worker refusing to start.",
            duroxide_conns
        );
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
        let epoch = match write_epoch_sentinel(&poll_pool).await {
            Ok(id) => {
                log!("pg_durable: epoch sentinel written ({})", id);
                WorkerEpoch::Sentinel(id)
            }
            Err(e) => {
                log!("pg_durable: failed to write epoch sentinel: {e} — monitoring extension OID {epoch_oid}");
                WorkerEpoch::Installation(epoch_oid)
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
            &mut next_reconcile,
            epoch,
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
async fn capture_extension_epoch(
    connection: impl sqlx::PgExecutor<'_>,
) -> Result<Option<i64>, sqlx::Error> {
    unless_shutdown(
        sqlx::query_scalar("SELECT oid::pg_catalog.int8 FROM pg_catalog.pg_extension WHERE extname OPERATOR(pg_catalog.=) 'pg_durable'")
            .fetch_optional(connection),
    )
    .await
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
/// fixed point of worker startup or heartbeat processing:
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
/// - `PG_DURABLE_TEST_PAUSE_BEFORE_HEARTBEAT_MS` lets `scripts/test-shutdown.sh`
///   stop the server just as the heartbeat acquires its polling connection.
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

enum WorkerIdentity {
    Superuser,
    Worker,
    Rejected(String),
}

/// A failed lookup is not evidence that the worker lost access.
async fn validate_worker_identity(
    conn: &mut sqlx::PgConnection,
    expected: &str,
) -> Result<WorkerIdentity, sqlx::Error> {
    let row = sqlx::query_as::<_, (String, bool, bool, bool, bool)>(
        "SELECT rolname, rolcanlogin, rolsuper, rolbypassrls,
                pg_catalog.has_database_privilege(CURRENT_USER, pg_catalog.current_database(), 'CONNECT')
         FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) CURRENT_USER
         AND rolname OPERATOR(pg_catalog.=) SESSION_USER",
    )
    .fetch_optional(conn)
    .await?;
    let Some((name, can_login, superuser, bypass_rls, can_connect)) = row else {
        return Ok(WorkerIdentity::Rejected(
            "Worker session does not match its login role".into(),
        ));
    };
    if name != expected {
        return Ok(WorkerIdentity::Rejected(format!(
            "Worker session uses role {name:?}, expected {expected:?}"
        )));
    }
    if !can_login {
        return Ok(WorkerIdentity::Rejected(format!(
            "Worker role {name:?} requires LOGIN"
        )));
    }
    if !superuser && !bypass_rls {
        return Ok(WorkerIdentity::Rejected(format!(
            "Worker role {name:?} requires BYPASSRLS or SUPERUSER"
        )));
    }
    if !can_connect {
        return Ok(WorkerIdentity::Rejected(format!(
            "Worker role {name:?} requires CONNECT on its database"
        )));
    }
    Ok(if superuser {
        WorkerIdentity::Superuser
    } else {
        WorkerIdentity::Worker
    })
}

pub(crate) async fn validate_worker_privileges(
    conn: &mut sqlx::PgConnection,
    control: bool,
) -> Result<(), String> {
    // Avoid a table/column ACL scan on every origin connection when the
    // operator uses the default superuser, which bypasses those checks.
    match validate_worker_identity(conn, &crate::types::get_worker_role())
        .await
        .map_err(|error| format!("Worker identity check failed: {error}"))?
    {
        WorkerIdentity::Superuser => return Ok(()),
        WorkerIdentity::Worker => {}
        WorkerIdentity::Rejected(error) => return Err(error),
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

enum WorkerEpoch {
    Sentinel(String),
    Installation(i64),
}

/// Replace the epoch sentinel atomically after a successful runtime init.
/// Returns the generated epoch_id on success.
async fn write_epoch_sentinel(pool: &sqlx::PgPool) -> Result<String, sqlx::Error> {
    let epoch_id = uuid::Uuid::new_v4().to_string();
    unless_shutdown(
        sqlx::query(
            "WITH previous AS (DELETE FROM df._worker_epoch)
             INSERT INTO df._worker_epoch (epoch_id, started_at, last_seen_at)
             VALUES ($1::pg_catalog.uuid, pg_catalog.now(), pg_catalog.now())",
        )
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
    let current_epoch = capture_extension_epoch(&mut *transaction).await?;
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

/// Check the identity and the installation on the same polling connection.
async fn heartbeat(pool: &sqlx::PgPool, epoch: &WorkerEpoch) -> Result<bool, sqlx::Error> {
    test_pause(
        "PG_DURABLE_TEST_PAUSE_BEFORE_HEARTBEAT_MS",
        "before heartbeat connection acquisition",
    )
    .await;
    let mut tx = pool.begin().await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    if let WorkerIdentity::Rejected(error) =
        validate_worker_identity(&mut tx, &crate::types::get_worker_role()).await?
    {
        log!("pg_durable: worker identity is no longer usable: {error}");
        return Ok(false);
    }
    let current = match epoch {
        WorkerEpoch::Installation(oid) => capture_extension_epoch(&mut *tx).await? == Some(*oid),
        WorkerEpoch::Sentinel(id) => {
            let updated = sqlx::query(
                "UPDATE df._worker_epoch SET last_seen_at = pg_catalog.now() WHERE epoch_id OPERATOR(pg_catalog.=) $1::pg_catalog.uuid",
            )
            .bind(id)
            .execute(&mut *tx)
            .await;
            // Only the UPDATE establishes that the sentinel is missing or
            // inaccessible. Initialization diagnoses and retries missing grants.
            match updated {
                Ok(result) => result.rows_affected() != 0,
                Err(error)
                    if matches!(
                        error.as_database_error().and_then(|e| e.code()).as_deref(),
                        Some("42P01" | "3F000" | "42501")
                    ) =>
                {
                    log!("pg_durable: epoch sentinel unavailable: {error}");
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
    };
    if !current {
        log!("pg_durable: worker epoch gone — extension dropped or recreated");
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

async fn check_worker_epoch(pool: &sqlx::PgPool, epoch: &WorkerEpoch) -> bool {
    let result = tokio::select! {
        result = heartbeat(pool, epoch) => result,
        _ = wait_for_shutdown() => return false,
    };
    match result {
        Ok(valid) => valid,
        // The fallback OID query can notice shutdown before the outer select.
        Err(_) if is_shutdown_requested() => false,
        Err(error) => {
            log!("pg_durable: heartbeat failed; keeping runtime until next check: {error}");
            true
        }
    }
}

/// One scan uses the same cutoffs for every page, including halved ones.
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

/// Ranks once per scan. If that fails, for example because it runs out of
/// time, this scan checks only age.
async fn retention_boundary(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    database: &str,
    retention_days: i32,
    per_role: i64,
    per_database: i64,
    timeout: Duration,
) -> Result<RetentionBoundary, sqlx::Error> {
    let mut savepoint = sqlx::Acquire::begin(&mut *tx).await?;
    // PostgreSQL interprets zero as no deadline.
    sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
        .bind(format!("{}ms", timeout.as_millis().max(1)))
        .execute(&mut *savepoint)
        .await?;
    let result = rank_history(&mut savepoint, retention_days, per_role, per_database).await;
    // The query is read-only. Rollback also restores the page timeout.
    if let Err(error) = savepoint.rollback().await {
        // A lost session explains more than the rollback it prevented.
        return Err(result.err().unwrap_or(error));
    }
    match result {
        Ok(Some(boundary)) => return Ok(boundary),
        Ok(None) => {
            log!("pg_durable: retention role key limit for {database} exceeded; checking age only")
        }
        Err(error) => {
            log!("pg_durable: retention ranking for {database} failed; checking age only: {error}")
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
/// eligible rows just to reuse them. Users can write `updated_at`, so it must
/// not affect the order.
async fn rank_history(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    per_role: i64,
    per_database: i64,
) -> Result<Option<RetentionBoundary>, sqlx::Error> {
    sqlx::query_as(
        r#"
        WITH eligible AS NOT MATERIALIZED (
            SELECT i.submitted_by::pg_catalog.oid::pg_catalog.int8 AS role_id,
                   COALESCE(i.completed_at, i.created_at) AS terminal_at, i.id
            FROM df.instances i
            WHERE i.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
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
    )
    .bind(retention_days)
    .bind(per_role)
    .bind(per_database)
    .bind(RETENTION_MAX_ROLE_KEYS)
    .fetch_optional(&mut **tx)
    .await
}

// Control's timer commit releases its first row locks. Satellites select their
// page in an earlier transaction, and unlock a lone row while its history is
// deleted. Never apply an old retention decision to a replacement instance or
// a new termination time.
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

/// Where a retention scan continues. Control and satellites share the rules
/// for retrying and advancing.
struct RetentionPage {
    after_id: Option<String>,
    limit: i64,
    boundary: Option<RetentionBoundary>,
}

impl Default for RetentionPage {
    fn default() -> Self {
        Self {
            after_id: None,
            limit: i64::from(RECLAIM_BATCH),
            boundary: None,
        }
    }
}

impl RetentionPage {
    fn next_page(self, ids: &[String], failed: bool, full_timer_batch: bool) -> Option<Self> {
        // Retry from the same boundary in a fresh transaction on the next slice.
        // A single failing tree must not prevent progress through the rest.
        if failed && ids.len() > 1 {
            Some(Self {
                limit: ids.len() as i64 / 2,
                ..self
            })
        } else if full_timer_batch {
            // A single tree can have more timers than fit in one transaction.
            Some(self)
        } else if ids.len() == self.limit as usize {
            Some(Self {
                after_id: ids.last().cloned(),
                limit: (self.limit * 2).min(i64::from(RECLAIM_BATCH)),
                ..self
            })
        } else {
            None
        }
    }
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
    next: &mut Option<RetentionPage>,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let mut page = next.take().unwrap_or_default();
    let boundary = match &page.boundary {
        Some(boundary) => boundary,
        None => {
            // Ranking can take 30 seconds. Like history deletion, it must not
            // occupy the last management connection.
            let mut tx = begin_engine_retirement(provider).await?;
            let boundary = retention_boundary(
                &mut tx,
                "control",
                retention_days,
                RETENTION_PER_ROLE,
                RETENTION_PER_DATABASE,
                Duration::from_secs(30),
            )
            .await?;
            tx.rollback().await?;
            page.boundary.insert(boundary)
        }
    };
    let mut tx = begin_engine_retirement(pool).await?;
    let (ids, versions) = retention_candidates(
        &mut tx,
        boundary,
        page.after_id.as_deref(),
        Some(page.limit),
    )
    .await?;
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
    *next = page.next_page(&ids, result.is_err(), full_timer_batch);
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
        "control",
        retention_days,
        max_keep,
        RETENTION_PER_DATABASE,
        Duration::from_secs(10),
    )
    .await?;
    let (ids, _) = retention_candidates(tx, &boundary, None, None).await?;
    delete_expired_instances_tx(tx, &ids).await
}

#[derive(sqlx::FromRow)]
struct TerminalExecution {
    id: String,
    status: String,
    created_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    started: Option<String>,
    graph_loaded: Option<String>,
    more_history: bool,
    failure: Option<String>,
}

impl TerminalExecution {
    fn outcome(&self) -> Option<&'static str> {
        if self.status == "Completed" {
            return Some("completed");
        }
        crate::client::failure_status(self.failure.as_deref()?)
    }

    fn submission(&self) -> Option<crate::types::FunctionInput> {
        let duroxide::EventKind::OrchestrationStarted { input, .. } =
            serde_json::from_str(self.started.as_deref()?).ok()?
        else {
            return None;
        };
        let input: crate::types::FunctionInput = serde_json::from_str(&input).ok()?;
        (input.instance_id == self.id).then_some(input)
    }

    fn recorded_root(&self, graph: &str) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct GraphIdentity {
            instance_id: String,
            root_node_id: String,
        }
        let graph: GraphIdentity = serde_json::from_str(graph).ok()?;
        (graph.instance_id == self.id).then_some(graph.root_node_id)
    }
}

/// `begin_metadata`, safe to drop on the shared control pool. A satellite's
/// pool closes with its route, so an open transaction cannot outlive it.
async fn begin_status_repair(
    pool: &sqlx::PgPool,
    origin: Option<&Origin>,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    if origin.is_some() {
        return crate::origin::begin_metadata(pool, origin).await;
    }
    let mut tx = begin_cancel_safe(pool, "BEGIN").await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    Ok(tx)
}

/// The engine can finish without running the orchestration's final status
/// activity. Page only active df rows, and never hold their locks across an
/// engine lookup (which may be in a different database).
async fn reconcile_terminal_instances(
    pool: &sqlx::PgPool,
    control: &sqlx::PgPool,
    schema: &str,
    origin: Option<&Origin>,
    after_id: &mut Option<String>,
) -> Result<(), sqlx::Error> {
    let mut tx = begin_status_repair(pool, origin).await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM df.instances
         WHERE status OPERATOR(pg_catalog.=) ANY (ARRAY['pending', 'running'])
           AND ($1::pg_catalog.text IS NULL OR id OPERATOR(pg_catalog.>) $1)
         ORDER BY id LIMIT $2",
    )
    .bind(after_id.as_deref())
    .bind(ORIGIN_ENGINE_BATCH)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    *after_id = ids
        .last()
        .filter(|_| ids.len() == ORIGIN_ENGINE_BATCH as usize)
        .cloned();

    // Early signals can push the graph load arbitrarily far into a history.
    // Each step commits what it repairs, so if a long search times out, only
    // the workflows it was still looking for wait for the next scan.
    let deadline = Instant::now() + STATUS_LOOKUP_TIMEOUT;
    let mut batches = VecDeque::from([(ids, crate::client::GRAPH_LOAD_PREFIX)]);
    let mut unreadable = Vec::new();
    let mut result = Ok(());
    while let Some((mut ids, end)) = batches.pop_front() {
        if ids.is_empty() {
            continue;
        }
        match repair_terminal_instances(pool, control, schema, origin, &ids, end, deadline).await {
            Ok(further) => batches.push_back((further, end.saturating_mul(2))),
            // One history that cannot be decoded fails the whole query. Halve
            // the batch until that workflow is alone, then leave it out. The
            // halves go first, so that no wider search can hold them back.
            Err(error) if is_decoding_error(&error) => {
                let rest = ids.split_off(ids.len() / 2);
                if ids.is_empty() {
                    let id = crate::origin::engine_id_for_origin(origin, &rest[0]);
                    unreadable.push(format!("{id} ({error})"));
                } else {
                    batches.push_front((rest, end));
                    batches.push_front((ids, end));
                }
            }
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if !unreadable.is_empty() {
        log!(
            "pg_durable: cannot repair the status of workflows with unreadable history: {}",
            unreadable.join(", ")
        );
    }
    result
}

/// The time that other metadata transactions get for one statement. All
/// lookups for a page share it, however often the page is split.
const STATUS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether PostgreSQL or SQLx could not decode a stored value, such as
/// malformed JSON.
fn is_decoding_error(error: &sqlx::Error) -> bool {
    match error {
        // Class 22 is "data exception".
        sqlx::Error::Database(error) => error.code().is_some_and(|code| code.starts_with("22")),
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => true,
        _ => false,
    }
}

/// Looks for each instance's graph load among the first `end` events. Returns
/// the instances whose load can only be further on.
async fn repair_terminal_instances(
    pool: &sqlx::PgPool,
    control: &sqlx::PgPool,
    schema: &str,
    origin: Option<&Origin>,
    ids: &[String],
    end: i64,
    deadline: Instant,
) -> Result<Vec<String>, sqlx::Error> {
    use crate::activities::load_function_graph::{recorded_graph, recorded_load_sql};

    let prefix = crate::origin::engine_id_for_origin(origin, "");
    let graph_load = recorded_load_sql(schema, "i.instance_id", "e.execution_id", "$3");
    let failure = crate::client::failure_event_sql(schema, "i.instance_id", "e.execution_id");
    let mut tx = begin_status_repair(control, None).await?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.as_millis() == 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
    }
    sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
        .bind(format!("{}ms", remaining.as_millis()))
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query_as::<_, TerminalExecution>(
        &format!(
            "SELECT requested.id, e.status, i.created_at, e.completed_at,
                    (SELECT h.event_data FROM {schema}.history h
                     WHERE h.instance_id OPERATOR(pg_catalog.=) i.instance_id
                       AND h.execution_id OPERATOR(pg_catalog.=) e.execution_id
                       AND h.event_id OPERATOR(pg_catalog.=) 1) AS started,
                    ({graph_load}) AS graph_loaded,
                    EXISTS (SELECT FROM {schema}.history h
                            WHERE h.instance_id OPERATOR(pg_catalog.=) i.instance_id
                              AND h.execution_id OPERATOR(pg_catalog.=) e.execution_id
                              AND h.event_id OPERATOR(pg_catalog.>) $3) AS more_history,
                    CASE WHEN e.status OPERATOR(pg_catalog.=) 'Failed' THEN ({failure}) END AS failure
             FROM pg_catalog.unnest($1::pg_catalog.text[]) requested(id)
             JOIN {schema}.instances i
               ON i.instance_id OPERATOR(pg_catalog.=) ($2::pg_catalog.text OPERATOR(pg_catalog.||) requested.id)
             JOIN {schema}.executions e
               ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
              AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
             WHERE i.parent_instance_id IS NULL AND i.created_at IS NOT NULL
               AND e.status OPERATOR(pg_catalog.=) ANY (ARRAY['Completed', 'Failed'])
               AND e.completed_at OPERATOR(pg_catalog.<)
                   (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(secs => 60))"
        ),
    )
    .bind(ids)
    .bind(&prefix)
    .bind(end)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut unresolved = Vec::new();
    let mut local_ids = Vec::new();
    let mut statuses = Vec::new();
    let mut created = Vec::new();
    let mut completed = Vec::new();
    let mut roots = Vec::new();
    let mut xids = Vec::new();
    for mut row in rows {
        let Some(status) = row.outcome() else {
            continue;
        };
        let input = row.submission();
        let xid = input
            .as_ref()
            .and_then(|input| input.origin_xid.as_ref())
            .filter(|xid| xid.parse::<u64>().is_ok())
            .cloned();
        // Continued loops carry the graph inline. Otherwise the activity that
        // loaded it recorded it.
        let graph = input
            .and_then(|input| input.graph)
            .or_else(|| row.graph_loaded.take().map(recorded_graph));
        if graph.is_none() && row.more_history {
            unresolved.push(row.id);
            continue;
        }
        let root = graph.and_then(|graph| row.recorded_root(&graph));
        if xid.is_none() && root.is_none() {
            continue;
        }
        roots.push(root);
        xids.push(xid);
        local_ids.push(row.id);
        statuses.push(status);
        created.push(row.created_at);
        completed.push(row.completed_at);
    }
    if local_ids.is_empty() {
        return Ok(unresolved);
    }
    let mut tx = begin_status_repair(pool, origin).await?;
    // created_at is transaction start, not proof of identity. Require the
    // recorded graph root or, before a graph load, the submitting transaction
    // on the untouched row. An old or ambiguous match must stay untouched.
    let repaired: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "WITH repairs AS (
             SELECT d.id, s.status, s.completed_at
             FROM ROWS FROM (
                 pg_catalog.unnest($1::pg_catalog.text[]),
                 pg_catalog.unnest($2::pg_catalog.text[]),
                 pg_catalog.unnest($3::pg_catalog.timestamptz[]),
                 pg_catalog.unnest($4::pg_catalog.timestamptz[]),
                 pg_catalog.unnest($5::pg_catalog.text[]),
                 pg_catalog.unnest($6::pg_catalog.text[])
             ) s(id, status, created_at, completed_at, root_node, origin_xid)
             JOIN df.instances d ON d.id OPERATOR(pg_catalog.=) s.id
             WHERE d.status OPERATOR(pg_catalog.=) ANY (ARRAY['pending', 'running'])
               AND pg_catalog.date_trunc('milliseconds', d.created_at) OPERATOR(pg_catalog.<=) s.created_at
               AND (d.root_node OPERATOR(pg_catalog.=) s.root_node
                    OR (s.root_node IS NULL AND d.xmin OPERATOR(pg_catalog.=) s.origin_xid::pg_catalog.xid8::pg_catalog.xid
                        AND pg_catalog.pg_xact_status(s.origin_xid::pg_catalog.xid8) OPERATOR(pg_catalog.=) 'committed'))
             FOR UPDATE OF d SKIP LOCKED
         )
         UPDATE df.instances d
         SET status = r.status, updated_at = pg_catalog.now(), completed_at = r.completed_at
         FROM repairs r WHERE d.id OPERATOR(pg_catalog.=) r.id
         RETURNING d.id, d.status, r.completed_at",
    )
    .bind(&local_ids)
    .bind(&statuses)
    .bind(&created)
    .bind(&completed)
    .bind(&roots)
    .bind(&xids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for (id, status, completed_at) in repaired {
        log!("pg_durable: repaired instance {prefix}{id}: status={status}, engine_completed_at={completed_at}");
    }
    Ok(unresolved)
}

async fn reconcile_control_statuses(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut Option<String>,
) -> bool {
    let previous = cursor.clone();
    if let Err(error) = reconcile_terminal_instances(pool, pool, schema, None, cursor).await {
        log!("pg_durable: terminal status reconciliation failed: {error}");
    }
    // Keep a stalled cursor for the next scheduled cycle, without keeping
    // this cycle alive or preventing the other scans from restarting.
    cursor.is_some() && *cursor != previous
}

async fn run_until_extension_dropped_or_shutdown(
    poll_pool: &sqlx::PgPool,
    maintenance_pool: &sqlx::PgPool,
    duroxide_runtime: Arc<runtime::Runtime>,
    duroxide_store: Arc<PostgresProvider>,
    drop_poll_interval: Duration,
    next_reconcile: &mut tokio::time::Instant,
    epoch: WorkerEpoch,
) {
    log!("pg_durable: processing durable functions...");

    let client = Client::new(duroxide_store.clone());
    let router = Router::new(Arc::new(maintenance_pool.clone()));
    let mut control_cursor = None;
    let mut origin_cursor = OriginRetentionCursor::default();
    let mut status_cursor = None;
    let mut origin_status_cursor = OriginStatusCursor::default();
    let mut engine_cursor = OriginReclaimCursor::default();
    let mut legacy_cursor = OriginReclaimCursor::default();
    let mut registration_cursor = (0i64, uuid::Uuid::nil());
    let mut removed_origins = Vec::new();
    let mut submission_cursor = String::new();
    let mut pending = MaintenanceProgress::new();

    let mut drop_check = tokio::time::interval(drop_poll_interval);
    drop_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    const SHUTDOWN_CHECK_INTERVAL: Duration = Duration::from_secs(1);
    let reconcile_interval = get_reconcile_interval();

    // A slow failed heartbeat can make the next tick immediately ready on
    // every iteration. Don't rely on the shutdown sleep winning the select.
    'processing: while !is_shutdown_requested() {
        tokio::select! {
            _ = tokio::time::sleep(SHUTDOWN_CHECK_INTERVAL) => {
                // is_shutdown_requested reads a volatile atomic; no spawn_blocking needed.
                if is_shutdown_requested() {
                    log!("pg_durable: shutdown signal received");
                    break;
                }
            }
            _ = drop_check.tick() => {
                if !check_worker_epoch(poll_pool, &epoch).await {
                    if is_shutdown_requested() {
                        log!("pg_durable: shutdown signal received");
                    } else {
                        log!("pg_durable: worker health check failed; stopping runtime");
                    }
                    break;
                }
            }
            _ = tokio::time::sleep_until(*next_reconcile), if !reconcile_interval.is_zero() => {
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

                if pending.statuses {
                    pending.statuses = reconcile_control_statuses(
                        maintenance_pool, &schema, &mut status_cursor,
                    ).await;
                }
                let retention = Duration::from_secs(retention_days as u64 * 86_400);
                if pending.legacy { match reclaim_orphaned_instances(maintenance_pool, &client, &schema, retention, &mut legacy_cursor).await {
                    Ok(reclaimed) if reclaimed > 0 => {
                        log!("pg_durable: reclaimed {reclaimed} orphaned engine record(s)");
                    }
                    Ok(_) => {}
                    Err(e) => { legacy_cursor.after_id.clear(); log!("pg_durable: reclaiming orphaned engine records failed: {e}"); },
                }
                pending.legacy = !legacy_cursor.after_id.is_empty();
                if !pending.legacy { legacy_cursor.finish_scan("control"); } }

                    if pending.origins { match sweep_registered_origins(
                        maintenance_pool, duroxide_store.pool(), &router, &schema, retention_days, &mut origin_cursor, &mut origin_status_cursor,
                    ).await {
                        Ok(more) => pending.origins = more,
                        Err(error) => { pending.origins = false; origin_cursor = OriginRetentionCursor::default(); log!("pg_durable: origin retention failed: {error}"); },
                    } }
                    // Registration cleanup already checks for removal. Finish
                    // that scan before choosing which engine roots need a visit.
                    if pending.registrations {
                        let previous = registration_cursor;
                        match cleanup_origin_registrations(
                            maintenance_pool, &schema, &mut registration_cursor, &mut removed_origins,
                        ).await {
                            Ok(more) => pending.registrations = more,
                            Err(error) => {
                                pending.registrations = previous != registration_cursor;
                                log!("pg_durable: registration cleanup deferred: {error}");
                            }
                        }
                    }
                    if pending.engine && !pending.registrations {
                    if let Err(error) = reclaim_origin_instances(
                        maintenance_pool, &client, &router, &schema, retention, &mut engine_cursor, &removed_origins,
                    ).await {
                        engine_cursor.after_id.clear();
                        log!("pg_durable: origin reconciliation failed: {error}");
                    }
                    pending.engine = !engine_cursor.after_id.is_empty();
                    if !pending.engine {
                        engine_cursor.finish_scan("origin");
                        removed_origins.clear();
                        registration_cursor = (0, uuid::Uuid::nil());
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
                    let more = pending.finish_slice(&mut origin_cursor);
                    if !more {
                        origin_status_cursor = OriginStatusCursor::default();
                    }
                    more
                };
                tokio::pin!(maintenance);
                loop {
                    tokio::select! {
                        more = &mut maintenance => {
                            *next_reconcile = tokio::time::Instant::now()
                                + if more { MAINTENANCE_CONTINUATION_DELAY } else { reconcile_interval };
                            break;
                        },
                        _ = wait_for_shutdown() => break 'processing,
                        _ = drop_check.tick() => {
                            if !check_worker_epoch(poll_pool, &epoch).await {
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
const ORIGIN_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const ORIGIN_TRANSACTION_RESERVE: Duration = Duration::from_millis(500);
const MAINTENANCE_CONTINUATION_DELAY: Duration = Duration::from_millis(100);

struct MaintenanceProgress {
    control: bool,
    statuses: bool,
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
            statuses: true,
            legacy: true,
            origins: true,
            engine: true,
            registrations: true,
            submissions: true,
        }
    }

    fn has_work(&self) -> bool {
        self.control
            || self.statuses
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

/// Which origins a scan has visited, and where it continues in each.
#[derive(Default)]
struct OriginCursor<Page> {
    origin: (i64, uuid::Uuid),
    pending: BTreeMap<(i64, uuid::Uuid), Page>,
    visited: HashSet<(i64, uuid::Uuid)>,
    finished: HashSet<(i64, uuid::Uuid)>,
}

type OriginRetentionCursor = OriginCursor<RetentionPage>;
type OriginStatusCursor = OriginCursor<Option<String>>;

impl<Page: Default> OriginCursor<Page> {
    /// Returns no page if this cycle has already finished with the origin.
    fn enter(&mut self, origin: (i64, uuid::Uuid)) -> Option<Page> {
        self.visited.insert(origin);
        self.origin = origin;
        if self.finished.contains(&origin) {
            return None;
        }
        Some(self.pending.remove(&origin).unwrap_or_default())
    }

    fn leave(&mut self, next: Option<Page>) {
        if let Some(page) = next {
            self.pending.insert(self.origin, page);
        } else {
            self.finished.insert(self.origin);
        }
    }

    fn finish_round(&mut self) -> bool {
        self.origin = (0, uuid::Uuid::nil());
        self.pending
            .retain(|origin, _| self.visited.contains(origin));
        self.visited.clear();
        !self.pending.is_empty()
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

// Only selection and timer cleanup end inside the slice. The other
// transactions must survive a history delete that outlasts it.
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
    statuses: &mut OriginStatusCursor,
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
        let retention_pending = cursor.finish_round();
        let status_pending = statuses.finish_round();
        return Ok(retention_pending || status_pending);
    }
    for (database_oid, installation_id) in origins {
        let retire = cursor.enter((database_oid, installation_id));
        let reconcile = statuses.enter((database_oid, installation_id));
        if retire.is_none() && reconcile.is_none() {
            continue;
        }
        let origin = Origin {
            database_oid: u32::try_from(database_oid)
                .map_err(|_| "Invalid registered database OID")?,
            installation_id,
        };
        // Each scan gets its own route and deadline. A slow retention page
        // must neither consume the repair window nor finish its cursor.
        if let Some(previous) = reconcile {
            let mut after_id = previous.clone();
            let result = tokio::time::timeout(ORIGIN_OPERATION_TIMEOUT, async {
                let route = router.connect(&origin).await?;
                let repaired = reconcile_terminal_instances(
                    &route.pool,
                    pool,
                    schema,
                    Some(&origin),
                    &mut after_id,
                )
                .await;
                route.close().await;
                repaired.map_err(|error| error.to_string())
            })
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log!("pg_durable: status repair for {origin:?} deferred: {error}")
                }
                Err(_) => log!("pg_durable: status repair for {origin:?} timed out"),
            }
            let advanced = after_id.is_some() && after_id != previous;
            statuses.leave(advanced.then_some(after_id));
        }
        if let Some(page) = retire {
            let mut next = Some(page);
            if let Err(error) = retire_origin_instances(
                || router.connect(&origin),
                provider,
                schema,
                &origin,
                retention_days,
                &mut next,
            )
            .await
            {
                log!("pg_durable: retention for origin {origin:?} deferred: {error}");
            }
            cursor.leave(next);
        }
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

/// Retire one page. Dropping a route closes its connection and frees its slot.
async fn retire_origin_instances(
    connect: impl AsyncFn() -> Result<Route, String>,
    provider: &sqlx::PgPool,
    schema: &str,
    origin: &Origin,
    retention_days: i32,
    next: &mut Option<RetentionPage>,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let mut page = next.take().unwrap_or_default();
    let deadline = Instant::now() + ORIGIN_OPERATION_TIMEOUT;
    let connect = async || connect().await.map_err(std::io::Error::other);
    let (route, ids, versions) = within_origin_slice(deadline, async {
        let route = connect().await?;
        let mut tx = begin_origin_retirement(&route.pool, origin).await?;
        cap_short_transaction(&mut tx, deadline).await?;
        let boundary = match &page.boundary {
            Some(boundary) => boundary,
            None => {
                // Leave five seconds to check age and retire a page.
                let rank_by = deadline - Duration::from_secs(5);
                let boundary = retention_boundary(
                    &mut tx,
                    &format!("origin database {}", origin.database_oid),
                    retention_days,
                    RETENTION_PER_ROLE,
                    RETENTION_PER_DATABASE,
                    rank_by.saturating_duration_since(Instant::now()),
                )
                .await?;
                page.boundary.insert(boundary)
            }
        };
        let (ids, versions) = retention_candidates(
            &mut tx,
            boundary,
            page.after_id.as_deref(),
            Some(page.limit),
        )
        .await?;
        tx.commit().await?;
        Ok((route, ids, versions))
    })
    .await?;
    if ids.is_empty() {
        return Ok(ExpiredDeletion::default());
    }
    let mut full_timer_batch = false;
    let result = async {
        let (mut tx, mut engine, roots, tree) = within_origin_slice(deadline, async {
            let mut tx = begin_origin_retirement(&route.pool, origin).await?;
            let engine_ids: Vec<_> = relock_expired_instances_tx(&mut tx, &ids, &versions)
                .await?
                .iter()
                .map(|id| origin.engine_id(id))
                .filter(|id| origin_local_id(origin, id).is_some())
                .collect();
            let mut timers = begin_engine_retirement(provider).await?;
            cap_short_transaction(&mut timers, deadline).await?;
            let removed = delete_unused_timers(&mut timers, schema, &engine_ids).await?;
            timers.commit().await?;
            full_timer_batch = removed == u64::from(TIMER_CLEANUP_BATCH);

            let mut engine = begin_engine_retirement(provider).await?;
            let (roots, tree) =
                select_ready_engine_records(&mut engine, schema, &engine_ids).await?;
            Ok((tx, engine, roots, tree))
        })
        .await?;
        if roots.is_empty() {
            engine.rollback().await?;
            tx.rollback().await?;
            return Ok(ExpiredDeletion::default());
        }
        if ids.len() == 1 && !tree.is_empty() {
            // This delete has no time limit. Status writes need the connection
            // slot, so free it along with the row lock. That leaves df.signal()
            // to check for itself that the engine has not finished.
            tx.rollback().await?;
            drop(route);
            delete_engine_history(&mut engine, schema, &tree, true).await?;
            engine.commit().await?;
            return within_origin_slice(Instant::now() + ORIGIN_OPERATION_TIMEOUT, async {
                let route = connect().await?;
                let mut tx = begin_origin_retirement(&route.pool, origin).await?;
                let unchanged = relock_expired_instances_tx(&mut tx, &ids, &versions).await?;
                let stats = delete_expired_instances_tx(&mut tx, &unchanged).await?;
                tx.commit().await?;
                Ok(stats)
            })
            .await;
        }
        // Dropping a SQLx future would leave the server deleting history.
        // Finish the delete and both commits while holding the origin rows.
        delete_engine_history(&mut engine, schema, &tree, false).await?;
        engine.commit().await?;
        let retired: Vec<_> = roots
            .iter()
            .filter_map(|id| origin_local_id(origin, id))
            .map(str::to_owned)
            .collect();
        let stats = delete_expired_instances_tx(&mut tx, &retired).await?;
        tx.commit().await?;
        Ok(stats)
    }
    .await;
    *next = page.next_page(&ids, result.is_err(), full_timer_batch);
    result
}

/// Use the primary-key order for paging. Keep the role lookup inside the
/// filter so the planner need not join and sort the whole table on every page.
async fn retention_candidates(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    boundary: &RetentionBoundary,
    after_id: Option<&str>,
    limit: Option<i64>,
) -> Result<(Vec<String>, Vec<String>), sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        r#"
        SELECT i.id, i.xmin::pg_catalog.text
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
        ORDER BY i.id LIMIT $8
        FOR UPDATE OF i SKIP LOCKED
        "#,
    )
    .bind(after_id.unwrap_or(""))
    .bind(&boundary.expires_before)
    .bind(&boundary.database_id)
    .bind(&boundary.database_time)
    .bind(&boundary.roles)
    .bind(&boundary.role_times)
    .bind(&boundary.role_ids)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().unzip())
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

#[derive(Default)]
struct OriginReclaimCursor {
    after_id: String,
    open: u64,
    unreadable: u64,
}

impl OriginReclaimCursor {
    /// Logs one summary for the whole scan, then starts over.
    fn finish_scan(&mut self, kind: &str) {
        let scan = std::mem::take(self);
        if scan.open > 0 || scan.unreadable > 0 {
            log!(
                "pg_durable: deferred {kind} roots: {} open submissions, {} unreadable history or transaction status",
                scan.open,
                scan.unreadable
            );
        }
    }
}

/// Whether the transaction that submitted a root has ended. Until it commits,
/// nobody else can see the root's metadata, or a new installation it depends
/// on. Read the metadata after this check, in a new snapshot. Counts the roots
/// that must wait.
///
/// Only a root with a ledger entry can be open. Others predate the ledger, so
/// their submissions have ended.
async fn submission_ended(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    id: &str,
    cursor: &mut OriginReclaimCursor,
) -> Result<bool, String> {
    // The first probe assigns this transaction's full XID after selecting
    // the page. It bounds all submissions we could have seen, even while
    // older transactions remain open. Restored history can contain later IDs.
    let submission_open = format!(
        "WITH first_event AS (
             SELECT pg_catalog.json_extract_path_text(h.event_data::pg_catalog.json, 'input') AS input
             FROM {schema}.history h
             WHERE h.instance_id OPERATOR(pg_catalog.=) $1
             ORDER BY h.execution_id, h.event_id LIMIT 1
         ), submission AS MATERIALIZED (
             SELECT pg_catalog.json_extract_path_text(input::pg_catalog.json, 'origin_xid')::pg_catalog.xid8 AS xid
             FROM first_event WHERE input OPERATOR(pg_catalog.<>) ''
         )
         SELECT false FROM first_event WHERE input OPERATOR(pg_catalog.=) ''
         UNION ALL
         SELECT CASE WHEN xid IS NULL THEN NULL
                     WHEN xid OPERATOR(pg_catalog.>=) pg_catalog.pg_current_xact_id() THEN false
                     ELSE COALESCE(pg_catalog.pg_xact_status(xid) OPERATOR(pg_catalog.=) 'in progress', false)
                END
         FROM submission"
    );
    // Isolate each check so unreadable recorded history only defers its own root.
    let mut probe = sqlx::Acquire::begin(tx)
        .await
        .map_err(|error| error.to_string())?;
    let Ok(Some(Some(open))) = sqlx::query_scalar::<_, Option<bool>>(&submission_open)
        .bind(id)
        .fetch_optional(&mut *probe)
        .await
    else {
        probe.rollback().await.map_err(|error| error.to_string())?;
        cursor.unreadable += 1;
        return Ok(false);
    };
    probe.commit().await.map_err(|error| error.to_string())?;
    cursor.open += u64::from(open);
    Ok(!open)
}

async fn origin_reclaim_candidates(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut OriginReclaimCursor,
    removed_origins: &[String],
    retention: Duration,
) -> Result<Vec<(String, String)>, String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    let candidates: Vec<(String, String, bool)> = sqlx::query_as(&format!(
        "SELECT i.instance_id, e.status, i.instance_id OPERATOR(pg_catalog.~~) ANY ($3::pg_catalog.text[])
             OR EXISTS (SELECT FROM {schema}._submissions s
                        WHERE s.instance_id OPERATOR(pg_catalog.=) i.instance_id)
         FROM {schema}.instances i
         JOIN {schema}.executions e ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
             AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
         WHERE i.instance_id OPERATOR(pg_catalog.>) $1 AND i.parent_instance_id IS NULL
             AND i.instance_id OPERATOR(pg_catalog.!~~) '%::%'
             AND (i.instance_id OPERATOR(pg_catalog.~~) ANY ($3::pg_catalog.text[])
                  OR (e.status OPERATOR(pg_catalog.=) 'Failed'
                      AND e.completed_at OPERATOR(pg_catalog.<)
                          (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(secs => $4))))
             AND EXISTS (SELECT 1 FROM {schema}._origins o
                 WHERE i.instance_id OPERATOR(pg_catalog.~~) ('pgdf-' OPERATOR(pg_catalog.||)
                     o.database_oid::pg_catalog.text OPERATOR(pg_catalog.||) '-' OPERATOR(pg_catalog.||)
                     pg_catalog.replace(o.installation_id::pg_catalog.text, '-', '')
                     OPERATOR(pg_catalog.||) '-%'))
         ORDER BY i.instance_id LIMIT $2"
    ))
    .bind(cursor.after_id.as_str())
    .bind(ORIGIN_ENGINE_BATCH)
    .bind(removed_origins)
    .bind(retention.as_secs_f64())
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| format!("list registered origin engine roots: {error}"))?;
    // Advance over the scanned page even if every root must be deferred.
    let next = if candidates.len() == ORIGIN_ENGINE_BATCH as usize {
        candidates
            .last()
            .expect("a full page has a last ID")
            .0
            .clone()
    } else {
        String::new()
    };
    let mut eligible = Vec::with_capacity(candidates.len());
    for (id, status, can_be_open) in candidates {
        if !can_be_open || submission_ended(&mut tx, schema, &id, cursor).await? {
            eligible.push((id, status));
        }
    }
    tx.commit().await.map_err(|error| error.to_string())?;
    cursor.after_id = next;
    Ok(eligible)
}

async fn reclaim_origin_instances(
    pool: &sqlx::PgPool,
    client: &Client,
    router: &Router,
    schema: &str,
    retention: Duration,
    cursor: &mut OriginReclaimCursor,
    removed_origins: &[String],
) -> Result<(), String> {
    let candidates =
        origin_reclaim_candidates(pool, schema, cursor, removed_origins, retention).await?;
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
            if removed_origins.contains(&format!("{}%", origin.engine_id(""))) {
                return reclaim_removed_origin(pool, client, &origin, records, retention).await;
            }
            let route = router.connect(&origin).await?;
            let result =
                reclaim_existing_origin(&route.pool, client, &origin, records, retention).await;
            route.close().await;
            result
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
    pool: &sqlx::PgPool,
    client: &Client,
    origin: &Origin,
    records: Vec<(String, String)>,
    retention: Duration,
) -> Result<u64, String> {
    // The registration scan is only a selection hint, never authority to
    // cancel a live root. Reconfirm again after any cancellation round trips.
    if !origin_is_removed(pool, origin).await? {
        return Ok(0);
    }
    let mut cancelled = false;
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
            cancelled = true;
        }
        roots.push(engine_id);
    }
    if roots.is_empty() || (cancelled && !origin_is_removed(pool, origin).await?) {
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
/// branch). Sub-orchestrations are excluded, and so are starts that have not
/// committed yet. The `completed_before` filter enforces the retention window.
async fn reclaim_orphaned_instances(
    pool: &sqlx::PgPool,
    client: &Client,
    schema: &str,
    retention: Duration,
    cursor: &mut OriginReclaimCursor,
) -> Result<u64, String> {
    let candidates = legacy_orphan_candidates(pool, schema, cursor, retention).await?;
    if candidates.is_empty() {
        return Ok(0);
    }

    // Keep only ids with no df.instances row (orphans). The worker pool bypasses
    // RLS, so this sees every user's rows. The candidates' submissions have
    // ended, so a row that is not visible now was rolled back or deleted.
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
    cursor: &mut OriginReclaimCursor,
    retention: Duration,
) -> Result<Vec<String>, String> {
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    // Check a submission only if its root would otherwise be deleted.
    let candidates: Vec<(String, bool)> = sqlx::query_as(&format!(
        "SELECT i.instance_id,
                EXISTS (SELECT FROM {schema}._submissions s
                        WHERE s.instance_id OPERATOR(pg_catalog.=) i.instance_id)
                AND NOT EXISTS (SELECT FROM df.instances d
                                WHERE d.id OPERATOR(pg_catalog.=) i.instance_id)
         FROM {schema}.instances i
         JOIN {schema}.executions e ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
             AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
         WHERE e.status OPERATOR(pg_catalog.=) 'Failed'
           AND e.completed_at OPERATOR(pg_catalog.<)
               (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(secs => $3))
           AND i.instance_id OPERATOR(pg_catalog.>) $1
           AND i.instance_id OPERATOR(pg_catalog.!~~) 'pgdf-%'
           AND i.instance_id OPERATOR(pg_catalog.!~~) '%::%'
           AND i.parent_instance_id IS NULL
         ORDER BY i.instance_id LIMIT $2"
    ))
    .bind(cursor.after_id.as_str())
    .bind(i64::from(RECLAIM_BATCH))
    .bind(retention.as_secs_f64())
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| format!("page legacy failed roots: {error}"))?;
    let next = candidates.last().map(|(id, _)| id.clone());
    let mut eligible = Vec::with_capacity(candidates.len());
    for (id, can_be_open) in candidates {
        if !can_be_open || submission_ended(&mut tx, schema, &id, cursor).await? {
            eligible.push(id);
        }
    }
    tx.commit().await.map_err(|error| error.to_string())?;
    cursor.after_id = next.unwrap_or_default();
    Ok(eligible)
}

async fn cleanup_origin_registrations(
    pool: &sqlx::PgPool,
    schema: &str,
    cursor: &mut (i64, uuid::Uuid),
    removed_origins: &mut Vec<String>,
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
    let prefix = format!("{}%", origin.engine_id(""));
    removed_origins.push(prefix.clone());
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
    let no_work = crate::client::no_engine_work_for_submission(schema);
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
    fn worker_heartbeat_keeps_runtime_on_acquire_error() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let pool = sqlx::PgPool::connect_lazy(&postgres_connection_string()).unwrap();
                pool.close().await;
                for epoch in [
                    WorkerEpoch::Sentinel(uuid::Uuid::nil().to_string()),
                    WorkerEpoch::Installation(1),
                ] {
                    assert!(check_worker_epoch(&pool, &epoch).await);
                }
            });
    }

    #[cfg(any(feature = "pg17", feature = "pg18"))]
    #[pg_test]
    fn worker_heartbeat_keeps_runtime_on_missing_table_at_login() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let shared = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string())
            .unwrap()
            .username(&admin);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::origin::with_metadata_test_database(
                &admin, &shared, move |database| async move {
                    let options = options.database(&database);
                    let setup = sqlx::PgPool::connect_with(options.clone()).await.unwrap();
                    sqlx::raw_sql(
                        "CREATE FUNCTION public.reject_test_login() RETURNS event_trigger LANGUAGE plpgsql AS $$
                         BEGIN RAISE EXCEPTION 'test login failure' USING ERRCODE = '42P01'; END $$;
                         CREATE EVENT TRIGGER reject_test_login ON login EXECUTE FUNCTION public.reject_test_login()"
                    ).execute(&setup).await.unwrap();
                    let pool = sqlx::PgPool::connect_lazy_with(options);
                    let epoch = WorkerEpoch::Sentinel(uuid::Uuid::nil().to_string());
                    let error = heartbeat(&pool, &epoch).await.unwrap_err();
                    assert_eq!(error.as_database_error().and_then(|e| e.code()).as_deref(), Some("42P01"));
                    assert!(check_worker_epoch(&pool, &epoch).await);
                    pool.close().await;
                    setup.close().await;
                },
            ));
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
                 CREATE TABLE maintenance_candidate_test.executions(instance_id text, execution_id bigint, status text, completed_at timestamptz);
                 CREATE TABLE maintenance_candidate_test._origins(database_oid bigint, installation_id uuid, PRIMARY KEY(database_oid,installation_id));
                 CREATE TABLE maintenance_candidate_test.history(instance_id text, execution_id bigint, event_id bigint, event_data text);
                 CREATE TABLE maintenance_candidate_test.worker_queue(instance_id text);
                 CREATE TABLE maintenance_candidate_test.orchestrator_queue(instance_id text);
                 CREATE TABLE maintenance_candidate_test.instance_locks(instance_id text);
                 CREATE TABLE maintenance_candidate_test._submissions(instance_id text PRIMARY KEY);
                 INSERT INTO maintenance_candidate_test.instances
                 SELECT 'pgdf-42-00000000000000000000000000000001-' || lpad(to_hex(n),8,'0'),1,NULL FROM generate_series(1,3500) n;
                 INSERT INTO maintenance_candidate_test.instances
                 SELECT lpad(to_hex(n),8,'0'),1,NULL FROM generate_series(1,1300) n;
                 INSERT INTO maintenance_candidate_test.instances VALUES ('sub::legacy',1,NULL),('00000001::2::child',1,NULL);
                 INSERT INTO maintenance_candidate_test.executions SELECT instance_id,1,'Failed',now() FROM maintenance_candidate_test.instances;",
            ).execute(&mut connection).await.unwrap();
            let mut cursor = OriginReclaimCursor::default();
            let first = legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor, Duration::ZERO).await.unwrap();
            assert_eq!(first.len(), RECLAIM_BATCH as usize);
            assert!(first.iter().all(|id| id.len() == 8));
            let second = legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor, Duration::ZERO).await.unwrap();
            assert_eq!(second.len(), 300);
            assert!(first.last().unwrap() < second.first().unwrap());
            assert!(legacy_orphan_candidates(&pool, "maintenance_candidate_test", &mut cursor, Duration::ZERO).await.unwrap().is_empty());
            assert!(cursor.after_id.is_empty());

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
                let mut absent = Vec::new();
                assert!(cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor,&mut absent).await.unwrap());
                assert_eq!(absent,vec![format!("{}%",removed.engine_id(""))]);
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._origins").fetch_one(&mut connection).await.unwrap();
                assert_eq!(count,1,"must retain registration for {table}");
                sqlx::query(&format!("DELETE FROM maintenance_candidate_test.{table} WHERE instance_id = $1"))
                    .bind(format!("{}::1::child", removed.engine_id("deadbeef"))).execute(&mut connection).await.unwrap();
            }
            let mut registration_cursor = (0,uuid::Uuid::nil());
            cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor,&mut Vec::new()).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_candidate_test._origins").fetch_one(&mut connection).await.unwrap();
            assert_eq!(count,0);
            assert!(!cleanup_origin_registrations(&pool,"maintenance_candidate_test",&mut registration_cursor,&mut Vec::new()).await.unwrap());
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
            sqlx::raw_sql(
                "INSERT INTO maintenance_candidate_test._origins VALUES (42,'00000000-0000-0000-0000-000000000001');
                 UPDATE maintenance_candidate_test.executions
                 SET status = CASE WHEN instance_id LIKE '%00000dac' OR instance_id LIKE '%2' THEN 'Failed'
                                   WHEN instance_id LIKE '%1' THEN 'Running' ELSE 'Completed' END,
                     completed_at = CASE WHEN instance_id LIKE '%00000dac' THEN now()-interval '2 days' ELSE now() END;",
            ).execute(&mut connection).await.unwrap();
            let mut cursor = OriginReclaimCursor::default();
            let retention = Duration::from_secs(86400);
            let active = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&[],retention).await.unwrap();
            assert_eq!(active.len(),1,"active origins should only page failed roots");
            assert!(active[0].0.ends_with("00000dac"),"new failures must not consume the page");
            assert!(cursor.after_id.is_empty());
            // With a ledger entry, its submission can still be open.
            let mut submitting = connection.begin().await.unwrap();
            let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text").fetch_one(&mut *submitting).await.unwrap();
            sqlx::query("WITH submission AS (INSERT INTO maintenance_candidate_test._submissions VALUES ($1))
                         INSERT INTO maintenance_candidate_test.history
                         SELECT $1,1,1,json_build_object('input',json_build_object('origin_xid',$2::text)::text)::text")
                .bind(&active[0].0).bind(xid).execute(&pool).await.unwrap();
            let open = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&[],retention).await.unwrap();
            assert!(open.is_empty(),"an uncommitted submission is not an orphan");
            assert_eq!((cursor.open,cursor.unreadable),(1,0));
            submitting.commit().await.unwrap();
            let ended = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&[],retention).await.unwrap();
            assert_eq!(ended,active);
            cursor = OriginReclaimCursor::default();
            sqlx::query("DELETE FROM maintenance_candidate_test.history").execute(&pool).await.unwrap();
            let removed = ["pgdf-42-00000000000000000000000000000001-%".to_owned()];
            sqlx::query("INSERT INTO maintenance_candidate_test.history
                         SELECT instance_id,1,1,json_build_object('input',
                            json_build_object('origin_xid',pg_current_xact_id()::text)::text)::text
                         FROM maintenance_candidate_test.instances WHERE instance_id LIKE 'pgdf-%'")
                .execute(&pool).await.unwrap();
            let mut installing = connection.begin().await.unwrap();
            let xid: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text").fetch_one(&mut *installing).await.unwrap();
            let first = "pgdf-42-00000000000000000000000000000001-00000001";
            sqlx::query("UPDATE maintenance_candidate_test.history SET
                         event_data=json_build_object('input',json_build_object('origin_xid',$2::text)::text)::text
                         WHERE instance_id=$1")
                .bind(first).bind(xid).execute(&pool).await.unwrap();
            let pending = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&removed,retention).await.unwrap();
            assert!(!pending.iter().any(|(id,_)| id==first));
            assert_eq!((cursor.open,cursor.unreadable),(1,0));
            installing.commit().await.unwrap();
            cursor = OriginReclaimCursor::default();
            let all = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&removed,retention).await.unwrap();
            assert_eq!(all[0].0,first);
            assert_eq!(all.len(),ORIGIN_ENGINE_BATCH as usize);
            assert!(all.iter().any(|(_, status)| status == "Running"));
            assert!(all.iter().any(|(_, status)| status == "Completed"));
            assert!(!cursor.after_id.is_empty());
            let boundary = std::mem::take(&mut cursor.after_id);
            sqlx::query("UPDATE maintenance_candidate_test.history SET
                         event_data=json_build_object('input',json_build_object('origin_xid','18446744073709551615')::text)::text
                         WHERE instance_id=$1")
                .bind(&all[1].0).execute(&pool).await.unwrap();
            sqlx::query("UPDATE maintenance_candidate_test.history SET event_data=json_build_object('input','')::text
                         WHERE instance_id=$1")
                .bind(&all[2].0).execute(&pool).await.unwrap();
            sqlx::query("UPDATE maintenance_candidate_test.history SET event_data=json_build_object('input','{')::text
                         WHERE instance_id IN ($1, $2)")
                .bind(first).bind(&boundary).execute(&pool).await.unwrap();
            let readable = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&removed,retention).await.unwrap();
            assert_eq!(readable, all[1..all.len()-1], "defer only unreadable roots");
            assert_eq!(cursor.after_id,boundary,"the last unreadable root must not reset the scan");
            let next = origin_reclaim_candidates(&pool,"maintenance_candidate_test",&mut cursor,&removed,retention).await.unwrap();
            assert!(next[0].0 > boundary, "later roots must remain reachable");
            assert_eq!((cursor.open,cursor.unreadable),(0,2),"keep deferral counts across pages");
            sqlx::query("DROP SCHEMA maintenance_candidate_test CASCADE").execute(&mut connection).await.unwrap();
            pool.close().await;

            let mut tx = connection.begin().await.unwrap();
            sqlx::query(
                "INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                 SELECT lpad(to_hex(n),8,'0'),'00000000',current_user::regrole,'completed',now(),now()
                 FROM generate_series(1,11000) n",
            ).execute(&mut *tx).await.unwrap();
            // Retained rows must not consume the candidate budget.
            let timeout = Duration::from_secs(10);
            let boundary = retention_boundary(&mut tx,"test",30,10000,100000,timeout).await.unwrap();
            let (page, page_versions) = retention_candidates(&mut tx,&boundary,None,Some(1000)).await.unwrap();
            assert_eq!(page.len(),1000);
            let (next, _) = retention_candidates(&mut tx,&boundary,Some(&page[999]),Some(1000)).await.unwrap();
            assert!(next.is_empty());
            let boundary = retention_boundary(&mut tx,"test",30,12000,100000,timeout).await.unwrap();
            let (retained, _) = retention_candidates(&mut tx,&boundary,None,Some(1000)).await.unwrap();
            assert!(retained.is_empty());
            sqlx::query("UPDATE df.instances SET completed_at=now()-interval '31 days' WHERE id='00002af8'")
                .execute(&mut *tx).await.unwrap();
            let (aged, aged_versions) = retention_candidates(&mut tx,&boundary,None,Some(1000)).await.unwrap();
            assert_eq!(aged,["00002af8"]);
            sqlx::raw_sql(
                "SAVEPOINT revised;
                 UPDATE df.instances SET completed_at=now() WHERE id='00002af8';
                 DELETE FROM df.instances WHERE id='00000001';
                 INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                 VALUES ('00000001','00000000',current_user::regrole,'completed',now(),now());"
            ).execute(&mut *tx).await.unwrap();
            let ids = [page[0].clone(), aged[0].clone()];
            let versions = [page_versions[0].clone(), aged_versions[0].clone()];
            let locked = relock_expired_instances_tx(&mut tx,&ids,&versions).await.unwrap();
            assert!(locked.is_empty(),"replaced ID or changed completion: {locked:?}");
            sqlx::query("ROLLBACK TO revised").execute(&mut *tx).await.unwrap();
            assert_eq!(relock_expired_instances_tx(&mut tx,&ids,&versions).await.unwrap(),ids);
            sqlx::query(
                "UPDATE df.instances SET submitted_by=(n+1000000)::oid::regrole
                 FROM generate_series(1,$1::int) n WHERE id=lpad(to_hex(n),8,'0')",
            ).bind(RETENTION_MAX_ROLE_KEYS as i32).execute(&mut *tx).await.unwrap();
            let capped = retention_boundary(&mut tx,"test",30,2,100000,timeout).await.unwrap();
            let (excess, _) = retention_candidates(&mut tx,&capped,None,None).await.unwrap();
            assert_eq!(excess.len(),11000 - RETENTION_MAX_ROLE_KEYS as usize - 2,
                "roles with one row must not disable per-role retention");
            let capped = retention_boundary(&mut tx,"test",30,2,100,timeout).await.unwrap();
            let (excess, _) = retention_candidates(&mut tx,&capped,None,None).await.unwrap();
            assert_eq!(excess.len(),10900,"small roles still count towards the database limit");
            let fallback = retention_boundary(&mut tx,"test",30,1,1,timeout).await.unwrap();
            let (aged, _) = retention_candidates(&mut tx,&fallback,None,None).await.unwrap();
            assert_eq!(aged,["00002af8"],"too many actual role keys must disable count eviction");
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }

    #[pg_test]
    fn terminal_reconciliation_checks_locks_age_and_generation() {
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
                let mut config = crate::types::backend_provider_config(url.as_str(), "repair_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = PostgresProvider::new_with_config(config).await.unwrap();
                let pool = sqlx::postgres::PgPoolOptions::new().max_connections(2)
                    .connect_with(options.options([("search_path", "repair_path,pg_catalog,pg_temp")]))
                    .await.unwrap();
                sqlx::raw_sql(
                    "CREATE SCHEMA repair_path;
                     CREATE FUNCTION repair_path.now() RETURNS timestamptz LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'unexpected search path'; END $$;
                     BEGIN;
                     INSERT INTO df.instances(id, root_node, submitted_by, created_at)
                     SELECT lpad(n::text,8,'0'),lpad(n::text,8,'0'),current_user::regrole,
                         pg_catalog.now() - interval '1 day' FROM generate_series(1,5) n;
                     SAVEPOINT submission;
                     INSERT INTO df.instances(id, root_node, submitted_by)
                     VALUES ('00000008','00000008',current_user::regrole);
                     RELEASE SAVEPOINT submission;
                     INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by)
                     SELECT id,id,'SQL','SELECT 1',submitted_by FROM df.instances;
                     INSERT INTO repair_engine.instances(instance_id,orchestration_name,current_execution_id,created_at,updated_at)
                     SELECT id,'test',CASE WHEN id='00000003' THEN 2 ELSE 1 END,
                         created_at,pg_catalog.now() FROM df.instances;
                     INSERT INTO repair_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     SELECT id,1,CASE WHEN id IN ('00000005','00000008') THEN 'Failed' ELSE 'Completed' END,created_at,
                         CASE WHEN id='00000002' THEN pg_catalog.now() ELSE pg_catalog.now()-interval '2 minutes' END
                     FROM df.instances;
                     INSERT INTO repair_engine.executions(instance_id,execution_id,status,started_at)
                     VALUES ('00000003',2,'Running',pg_catalog.now());
                     INSERT INTO repair_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                     SELECT id,1,1,'Event',pg_catalog.now(),json_build_object(
                         'type','OrchestrationStarted','name','test','version','1',
                         'input',json_build_object('instance_id',id,'origin_xid',pg_current_xact_id()::text)::text)::text
                     FROM df.instances;
                     INSERT INTO repair_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                     VALUES ('00000008',1,2,'Event',pg_catalog.now(),
                         '{\"type\":\"OrchestrationFailed\",\"details\":{\"Application\":{\"kind\":{\"Cancelled\":{\"reason\":\"stop\"}},
                         \"message\":\"stop\",\"retryable\":false}}}'),
                         ('00000005',1,2,'Event',pg_catalog.now(),'{\"type\":\"UnknownEvent\"}'),
                         ('00000005',1,100000,'Event',pg_catalog.now(),'{\"type\":\"UnknownEvent\"}'),
                         ('00000005',1,99999,'Event',pg_catalog.now(),
                         '{\"type\":\"OrchestrationFailed\",\"details\":{\"Poison\":{\"attempt_count\":1,\"max_attempts\":1,
                         \"message_type\":{\"FailedDeserialization\":{\"instance\":\"00000005\",\"execution_id\":1,\"error\":\"unknown event\"}},
                         \"message\":\"invalid history\"}}}');
                     COMMIT;",
                ).execute(&pool).await.unwrap();
                // Both local rows have an earlier transaction timestamp than
                // the engine record. Neither belongs to the recorded start.
                let mut reuse = pool.begin().await.unwrap();
                sqlx::query("SELECT pg_current_xact_id()").execute(&mut *reuse).await.unwrap();
                sqlx::raw_sql(
                    "BEGIN;
                     INSERT INTO repair_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                     SELECT id,'test',pg_catalog.now(),pg_catalog.now() FROM (VALUES ('00000006'),('00000007')) t(id);
                     INSERT INTO repair_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     SELECT instance_id,1,'Completed',created_at,pg_catalog.now()-interval '2 minutes'
                     FROM repair_engine.instances WHERE instance_id IN ('00000006','00000007');
                     INSERT INTO repair_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                     SELECT instance_id,1,1,'Event',pg_catalog.now(),json_build_object(
                         'type','OrchestrationStarted','name','test','version','1',
                         'input',json_build_object('instance_id',instance_id,'origin_xid',pg_current_xact_id()::text)::text)::text
                     FROM repair_engine.instances WHERE instance_id IN ('00000006','00000007');
                     INSERT INTO repair_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                     VALUES ('00000007',1,2,'Event',pg_catalog.now(),json_build_object('type','ActivityScheduled',
                         'name','pg_durable::activity::load-function-graph')::text),
                         ('00000007',1,3,'Event',pg_catalog.now(),json_build_object('type','ActivityCompleted','source_event_id',2,
                         'result',json_build_object('instance_id','00000007','root_node_id','deadbeef')::text)::text);
                     COMMIT;"
                ).execute(&pool).await.unwrap();
                sqlx::raw_sql(
                    "INSERT INTO df.instances(id,root_node,submitted_by)
                     SELECT id,id,current_user::regrole FROM (VALUES ('00000006'),('00000007')) t(id);
                     INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by)
                     SELECT id,id,'SQL','SELECT 1',submitted_by FROM df.instances WHERE id IN ('00000006','00000007');"
                ).execute(&mut *reuse).await.unwrap();
                reuse.commit().await.unwrap();
                let mut locked = pool.begin().await.unwrap();
                sqlx::query("SELECT id FROM df.instances WHERE id='00000001' FOR UPDATE")
                    .fetch_one(&mut *locked).await.unwrap();
                let mut cursor = None;
                reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut cursor).await.unwrap();
                let done: Vec<String> = sqlx::query_scalar(
                    "SELECT d.id FROM df.instances d JOIN repair_engine.executions e ON e.instance_id=d.id
                     WHERE d.status='completed' AND d.completed_at=e.completed_at",
                ).fetch_all(&pool).await.unwrap();
                assert_eq!(done, vec!["00000004"]);
                let poisoned: String = sqlx::query_scalar(
                    "SELECT status FROM df.instances WHERE id='00000005' AND completed_at IS NOT NULL",
                ).fetch_one(&pool).await.unwrap();
                assert_eq!(poisoned, "failed");
                sqlx::query("LOCK TABLE repair_engine.history IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *locked).await.unwrap();
                let err = reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut cursor).await.unwrap_err();
                assert_eq!(err.as_database_error().and_then(|e| e.code()).as_deref(),Some("55P03"));
                locked.rollback().await.unwrap();
                reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut cursor).await.unwrap();
                let pending: Vec<String> = sqlx::query_scalar(
                    "SELECT id FROM df.instances WHERE status='pending' ORDER BY id",
                ).fetch_all(&pool).await.unwrap();
                // Before a graph load, a released savepoint's xmin does not
                // establish identity with the top-level submission transaction.
                assert_eq!(pending, vec!["00000002","00000003","00000006","00000007","00000008"]);
                sqlx::raw_sql(
                    "BEGIN;
                     INSERT INTO df.instances(id,root_node,submitted_by)
                     SELECT id,id,current_user::regrole FROM (
                         SELECT (10000000+n)::text AS id FROM generate_series(1,100) n
                     ) ids;
                     INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by)
                     SELECT id,id,'SQL','SELECT 1',submitted_by FROM df.instances WHERE id LIKE '1%';
                     COMMIT;"
                ).execute(&pool).await.unwrap();
                assert!(reconcile_control_statuses(&pool,"repair_engine",&mut cursor).await);
                let boundary = cursor.clone();
                let mut locked = pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *locked).await.unwrap();
                let mut progress = MaintenanceProgress {
                    control:false, statuses: true, legacy:false, origins:false,
                    engine:false, registrations:false, submissions:false,
                };
                progress.statuses = reconcile_control_statuses(&pool,"repair_engine",&mut cursor).await;
                assert_eq!(cursor,boundary,"page two must keep its resume position");
                assert!(!progress.finish_slice(&mut OriginRetentionCursor::default()),
                    "a stalled status scan must let the maintenance cycle finish");
                assert!(progress.statuses && progress.control);
                locked.rollback().await.unwrap();
                assert!(!reconcile_control_statuses(&pool,"repair_engine",&mut cursor).await);
                assert!(cursor.is_none(),"the next scheduled cycle must finish the second page");
                store.cleanup_schema().await.unwrap();
                pool.close().await;
            }).await;
        });
    }

    #[pg_test]
    fn terminal_reconciliation_finds_graph_loads_behind_early_signals() {
        use crate::activities::load_function_graph::{
            TransactionGraphProbe, NAME, TRANSACTION_AWARE_NAME,
        };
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
                let mut config = crate::types::backend_provider_config(url.as_str(), "repair_engine");
                config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
                let store = PostgresProvider::new_with_config(config).await.unwrap();
                let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
                    .connect_with(options).await.unwrap();

                let scheduled = |name: &str| serde_json::json!({"type":"ActivityScheduled","name":name,"input":"{}"}).to_string();
                let completed = |source: i64, result: &str| serde_json::json!(
                    {"type":"ActivityCompleted","source_event_id":source,"result":result}).to_string();
                let graph = |id: &str, root: &str| serde_json::json!({"instance_id":id,"root_node_id":root}).to_string();
                let ready = |id: &str| serde_json::to_string(
                    &TransactionGraphProbe::Ready { graph: graph(id,id) }).unwrap();
                // Before the graph loads, the engine records both kinds of each signal.
                let signals = |count: usize, data: &str| vec![["ExternalEvent","ExternalEventPersistent"].map(|kind|
                    serde_json::json!({"type":kind,"name":"early","data":data}).to_string()); count].concat();
                // Without a submitting transaction, only the recorded graph
                // can identify these workflows.
                let finish = async |id: &str, status: &str, events: Vec<String>| {
                    let mut tx = pool.begin().await.unwrap();
                    sqlx::raw_sql(&format!(
                        "INSERT INTO df.instances(id,root_node,submitted_by,status)
                         VALUES ('{id}','{id}',current_user::regrole,'running');
                         INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by)
                         VALUES ('{id}','{id}','SQL','SELECT 1',current_user::regrole);
                         INSERT INTO repair_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                         VALUES ('{id}','test',now(),now());
                         INSERT INTO repair_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                         VALUES ('{id}',1,'{status}',now(),now()-interval '2 minutes');"
                    )).execute(&mut *tx).await.unwrap();
                    let started = serde_json::json!({"type":"OrchestrationStarted","name":"test","version":"1",
                        "input":serde_json::json!({"instance_id":id}).to_string()}).to_string();
                    sqlx::query(
                        "INSERT INTO repair_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                         SELECT $1,1,n,'Event',now(),event FROM unnest($2::text[]) WITH ORDINALITY AS t(event,n)",
                    ).bind(id).bind([vec![started],events].concat()).execute(&mut *tx).await.unwrap();
                    tx.commit().await.unwrap();
                };

                let waiting = serde_json::to_string(&TransactionGraphProbe::InProgress).unwrap();
                finish("00000001","Completed",[
                    vec![scheduled(TRANSACTION_AWARE_NAME),completed(2,&waiting),scheduled(TRANSACTION_AWARE_NAME)],
                    signals(300,"{}"),
                    vec![completed(4,&ready("00000001"))],
                ].concat()).await;
                // A payload can imitate the completion of the pending load.
                finish("00000002","Completed",[
                    vec![scheduled(TRANSACTION_AWARE_NAME)],
                    signals(1,&completed(2,&graph("00000002","deadbeef"))),
                    vec![completed(2,&ready("00000002"))],
                ].concat()).await;
                // The result of a step does not identify its workflow.
                finish("00000003","Completed",vec![
                    scheduled("pg_durable::activity::execute-sql"),completed(2,&graph("00000003","00000003")),
                ]).await;
                // PostgreSQL cannot read fields from an event with a NUL.
                let failure = |kind: &str| serde_json::json!({"type":kind,"source_event_id":4,"details":{"Application":{
                    "kind":"OrchestrationFailed","message":"HTTP 500: a\0b","retryable":false}}}).to_string();
                finish("00000004","Failed",vec![
                    scheduled(NAME),completed(2,&graph("00000004","00000004")),scheduled("pg_durable::activity::execute-http"),
                    failure("ActivityFailed"),failure("OrchestrationFailed"),
                ]).await;
                reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut None).await.unwrap();
                let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM df.instances ORDER BY id")
                    .fetch_all(&pool).await.unwrap();
                assert_eq!(statuses,["completed","completed","running","failed"]);

                // A history that PostgreSQL cannot decode leaves out only its
                // own workflow, both at once and further on.
                let load = async |id: &str, early: usize, result: String| {
                    let load = scheduled(TRANSACTION_AWARE_NAME);
                    finish(id,"Completed",[vec![load],signals(early,"{}"),vec![result]].concat()).await
                };
                let malformed = || "malformed \"ActivityCompleted\"".to_string();
                load("00000005",0,malformed()).await;
                load("00000006",0,completed(2,&ready("00000006"))).await;
                load("00000007",150,malformed()).await;
                load("00000008",150,completed(2,&ready("00000008"))).await;
                reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut None).await.unwrap();
                // Another error further on must not undo its page.
                sqlx::query("ALTER TABLE df.instances ADD CHECK (id<>'0000000a' OR status='running')")
                    .execute(&pool).await.unwrap();
                load("00000009",0,completed(2,&ready("00000009"))).await;
                load("0000000a",150,completed(2,&ready("0000000a"))).await;
                reconcile_terminal_instances(&pool,&pool,"repair_engine",None,&mut None).await.unwrap_err();
                let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM df.instances WHERE id>'00000004' ORDER BY id")
                    .fetch_all(&pool).await.unwrap();
                assert_eq!(statuses,["running","completed","running","completed","completed","running"]);
                store.cleanup_schema().await.unwrap();
                pool.close().await;
            }).await;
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
                let boundary = retention_boundary(&mut tx,"test",90,1000,RETENTION_PER_DATABASE,Duration::from_secs(10)).await.unwrap();
                let (excess, _) = retention_candidates(&mut tx,&boundary,Some("00000001"),Some(1000)).await.unwrap();
                assert_eq!(excess,vec!["00000002","00000003","00000004"],
                    "the cursor must not change the cutoffs");
                tx.commit().await.unwrap();

                // Whether ranking runs out of time or fails otherwise, the same
                // turn still removes rows by age.
                for (budget, lock_timeout) in [(200, "1500ms"), (10_000, "200ms")] {
                    let mut late = pool.begin().await.unwrap();
                    crate::origin::configure_metadata_transaction(&mut late).await.unwrap();
                    sqlx::query(&format!("SET LOCAL lock_timeout = '{lock_timeout}'"))
                        .execute(&mut *late).await.unwrap();
                    let mut gate = pool.begin().await.unwrap();
                    sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                        .execute(&mut *gate).await.unwrap();
                    let started = Instant::now();
                    let fallback = retention_boundary(&mut late,"test",30,1,1,Duration::from_millis(budget)).await.unwrap();
                    assert!(started.elapsed() < Duration::from_secs(1));
                    assert!(fallback.roles.is_empty() && fallback.database_id.is_none());
                    gate.rollback().await.unwrap();
                    let (aged, _) = retention_candidates(&mut late,&fallback,None,Some(1)).await.unwrap();
                    assert_eq!(aged,["00000001"]);
                    late.rollback().await.unwrap();
                }

                let mut gate = pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut *gate).await.unwrap();
                // The gate holds one of two management slots. The other must
                // stay usable while the control ranking waits.
                let mut cursor = None;
                let ranking = retire_control_instances(&pool,store.pool(),"retention_engine",30,&mut cursor);
                let status_write = async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while !sqlx::query_scalar::<_,bool>(
                            "SELECT EXISTS (SELECT FROM pg_locks
                             WHERE relation='df.instances'::regclass AND NOT granted)"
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
                let boundary = cursor.as_ref().and_then(|page| page.boundary.as_ref()).unwrap();
                let (ids, versions) = retention_candidates(
                    &mut selected, boundary, Some("000003e8"), Some(3)
                ).await.unwrap();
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
                cursor = Some(RetentionPage { after_id: Some("000003e7".into()), limit: 2, ..Default::default() });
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
                cursor = Some(RetentionPage { after_id: Some("000003e8".into()), ..Default::default() });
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

    /// A connection left in a transaction would not commit this insert.
    async fn assert_autocommits(
        pool: &sqlx::PgPool,
        observer: &mut sqlx::PgConnection,
        polls: i64,
    ) {
        sqlx::query("INSERT INTO public.autocommitted VALUES ($1)")
            .bind(polls)
            .execute(pool)
            .await
            .unwrap();
        let committed = sqlx::query("DELETE FROM public.autocommitted")
            .execute(observer)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(
            committed, 1,
            "a scan dropped after {polls} polls left a transaction open"
        );
    }

    #[pg_test]
    fn dropped_maintenance_leaves_no_transaction_open() {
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
                     INSERT INTO df.instances(id,root_node,submitted_by)
                     VALUES ('00000002','00000002',current_user::regrole);
                     INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by)
                     VALUES ('00000002','00000002','SQL','SELECT 1',current_user::regrole);
                     INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                     VALUES ('00000002','repair-test',now(),now());
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     VALUES ('00000002',1,'Completed',now(),now()-interval '2 minutes');
                     INSERT INTO retention_engine.history(instance_id,execution_id,event_id,event_type,created_at,event_data)
                     VALUES ('00000002',1,1,'Event',now(),json_build_object('type','OrchestrationStarted','name','test','version','1',
                         'input',json_build_object('instance_id','00000002','origin_xid',pg_current_xact_id()::text)::text)::text);
                     CREATE TABLE public.autocommitted(polls bigint);",
                    engine_id = origin.engine_id("00000001"),
                )).execute(&mut observer).await.unwrap();

                // A deadline can drop the slice at any await, so stop at each
                // in turn. Both pools then have to reuse their only connection.
                let one_connection = sqlx::postgres::PgPoolOptions::new().max_connections(1);
                for polls in 1.. {
                    let mut pools = Vec::new();
                    for _ in 0..2 {
                        pools.push(one_connection.clone().connect_with(options.clone()).await.unwrap());
                    }
                    let mut next = None;
                    let finished = drop_after_polls(polls, retire_origin_instances(
                        async || Ok(Route::for_test(&pools[0], None)), &pools[1], "retention_engine", &origin, 30, &mut next,
                    )).await;
                    for pool in pools {
                        assert_autocommits(&pool,&mut observer,polls).await;
                        pool.close().await;
                    }
                    if let Some(result) = finished {
                        assert_eq!(result.unwrap().deleted_ids,["00000001"]);
                        break;
                    }
                }

                // Shutdown or a lost epoch drops control repair the same way,
                // and its pool goes on to serve the next runtime.
                for polls in 1.. {
                    let pool = one_connection.clone().connect_with(options.clone()).await.unwrap();
                    let finished = drop_after_polls(polls, reconcile_terminal_instances(
                        &pool, &pool, "retention_engine", None, &mut None,
                    )).await;
                    assert_autocommits(&pool,&mut observer,polls).await;
                    pool.close().await;
                    if let Some(result) = finished {
                        result.unwrap();
                        break;
                    }
                }
                let remaining: Vec<(String, String)> = sqlx::query_as("SELECT id, status FROM df.instances")
                    .fetch_all(&mut observer).await.unwrap();
                assert_eq!(remaining,[("00000002".into(),"completed".into())],"the last scans must run to completion");
                observer.close().await.unwrap();
                store.cleanup_schema().await.unwrap();
            }).await;
        });
    }

    #[pg_test]
    fn satellite_retention_pages_defer_and_isolate_trees() {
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
                let prefix = origin.engine_id("");
                let satellite = sqlx::postgres::PgPoolOptions::new().max_connections(1)
                    .connect_with(options).await.unwrap();
                let connect = async || Ok(Route::for_test(&satellite, None));
                sqlx::raw_sql(&format!(
                    "CREATE FUNCTION public.finish(ids text[]) RETURNS void LANGUAGE sql AS $$
                         INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                         SELECT id,id,current_user::regrole,'completed',now()-interval '60 days',now()-interval '60 days'
                         FROM unnest(ids) AS t(id);
                         INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                         SELECT id,id,'SQL','SELECT 1','completed',current_user::regrole FROM unnest(ids) AS t(id);
                         INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                         SELECT '{prefix}' || id,'retention-test',now(),now() FROM unnest(ids) AS t(id);
                         INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                         SELECT '{prefix}' || id,1,'Completed',now(),now() FROM unnest(ids) AS t(id);
                     $$;
                     BEGIN;
                     SET CONSTRAINTS ALL DEFERRED;
                     SELECT public.finish('{{00000001,00000002,00000003,00000004}}');
                     COMMIT;
                     INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                     VALUES ('{prefix}00000002','{{}}',now(),now());",
                )).execute(&mut observer).await.unwrap();
                let mut next = None;
                let retired = retire_origin_instances(&connect,store.pool(),"retention_engine",&origin,30,&mut next).await.unwrap();
                assert_eq!(retired.deleted_ids,["00000001","00000003","00000004"],"a busy tree must not hold back its page");
                assert_eq!(retired.nodes_deleted,3);
                assert!(next.is_none());
                let kept: Vec<String> = sqlx::query_scalar("SELECT instance_id FROM retention_engine.instances")
                    .fetch_all(&mut observer).await.unwrap();
                assert_eq!(kept,[origin.engine_id("00000002")]);

                // Stand in for a history too large for the statement timeout.
                sqlx::raw_sql(&format!(
                    "BEGIN;
                     SET CONSTRAINTS ALL DEFERRED;
                     SELECT public.finish('{{00000005,00000006,00000007}}');
                     COMMIT;
                     CREATE FUNCTION public.huge_tree() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         IF current_setting('statement_timeout') <> '0' THEN
                             RAISE EXCEPTION 'still in a page' USING ERRCODE = 'query_canceled';
                         END IF;
                         RETURN OLD;
                     END $$;
                     CREATE TRIGGER huge_tree BEFORE DELETE ON retention_engine.instances
                     FOR EACH ROW WHEN (OLD.instance_id = '{prefix}00000005') EXECUTE FUNCTION public.huge_tree();",
                )).execute(&mut observer).await.unwrap();
                let mut slices = Vec::new();
                loop {
                    let retired = retire_origin_instances(&connect,store.pool(),"retention_engine",&origin,30,&mut next).await;
                    slices.push(retired.map(|stats| stats.deleted_ids).map_err(|error| error.to_string().contains("still in a page")));
                    if next.is_none() { break; }
                    assert!(slices.len() < 10,"{slices:?}");
                }
                // The second page holds the busy tree and the huge one. Only one
                // is ready, but the delete must still not outlast the timeout.
                let ids = |ids: &[&str]| Ok(ids.iter().map(ToString::to_string).collect::<Vec<_>>());
                assert_eq!(slices,[Err(true), Err(true), ids(&[]), Err(true), ids(&["00000005"]),
                    ids(&["00000006","00000007"]), ids(&[])]);

                // The databases commit separately. If the satellite's commit
                // fails, only its rows remain, and a later page removes them.
                sqlx::raw_sql(
                    "DELETE FROM retention_engine.orchestrator_queue;
                     BEGIN;
                     SET CONSTRAINTS ALL DEFERRED;
                     SELECT public.finish('{00000008}');
                     COMMIT;
                     CREATE FUNCTION public.reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION 'satellite commit failed'; END $$;
                     CREATE CONSTRAINT TRIGGER reject_commit AFTER DELETE ON df.instances DEFERRABLE INITIALLY DEFERRED
                     FOR EACH ROW EXECUTE FUNCTION public.reject_commit();",
                ).execute(&mut observer).await.unwrap();
                let error = retire_origin_instances(&connect,store.pool(),"retention_engine",&origin,30,&mut next).await.unwrap_err();
                assert!(error.to_string().contains("satellite commit failed"),"{error}");
                let remaining: (i64, i64) = sqlx::query_as(
                    "SELECT (SELECT count(*) FROM retention_engine.instances),(SELECT count(*) FROM df.instances)")
                    .fetch_one(&mut observer).await.unwrap();
                assert_eq!(remaining,(0,2));
                sqlx::query("DROP TRIGGER reject_commit ON df.instances").execute(&mut observer).await.unwrap();
                for expected in ["00000002","00000008"] {
                    let retired = retire_origin_instances(&connect,store.pool(),"retention_engine",&origin,30,&mut next).await.unwrap();
                    assert_eq!(retired.deleted_ids,[expected]);
                }

                // A full timer batch repeats the page with the same cutoffs, but
                // its ready trees need not wait for the rest of the timers.
                sqlx::raw_sql(
                    "BEGIN;
                     SET CONSTRAINTS ALL DEFERRED;
                     SELECT public.finish('{00000009,0000000a}');
                     COMMIT;",
                ).execute(&mut observer).await.unwrap();
                sqlx::query("INSERT INTO retention_engine.orchestrator_queue(instance_id,work_item,visible_at,created_at)
                             SELECT $1,'{\"TimerFired\":{}}',now(),now() FROM generate_series(0,$2)")
                    .bind(origin.engine_id("00000009")).bind(i64::from(TIMER_CLEANUP_BATCH))
                    .execute(&mut observer).await.unwrap();
                for expected in ["0000000a","00000009"] {
                    let retired = retire_origin_instances(&connect,store.pool(),"retention_engine",&origin,30,&mut next).await.unwrap();
                    assert_eq!(retired.deleted_ids,[expected]);
                    assert_eq!(next.is_some(),expected=="0000000a","only a full timer batch needs another slice");
                    assert!(next.as_ref().is_none_or(|page| page.boundary.is_some()));
                }
                satellite.close().await;
                observer.close().await.unwrap();
                store.cleanup_schema().await.unwrap();
            }).await;
        });
    }

    #[pg_test]
    fn long_satellite_deletes_release_the_row_and_connection() {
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
                sqlx::raw_sql(
                    "BEGIN;
                     SET CONSTRAINTS ALL DEFERRED;
                     INSERT INTO df.instances(id,root_node,submitted_by,status)
                     VALUES ('0000000a','0000000a',current_user::regrole,'running');
                     INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                     VALUES ('0000000a','0000000a','SQL','SELECT 2','running',current_user::regrole);
                     COMMIT;
                     CREATE FUNCTION public.large_history() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                         WHILE NOT pg_try_advisory_xact_lock(1) LOOP PERFORM pg_sleep(0.01); END LOOP;
                         RETURN OLD;
                     END $$;
                     CREATE TRIGGER large_history BEFORE DELETE ON retention_engine.instances
                     FOR EACH ROW EXECUTE FUNCTION public.large_history();
                     SET lock_timeout = '1s';",
                ).execute(&mut observer).await.unwrap();

                // The smallest budget has two slots. A long activity holds one.
                let _others = crate::origin::acquire_connections(
                    crate::MAX_ORIGIN_CONNECTIONS.get() as u32 - 1).await.unwrap();
                let connect = async || {
                    let permit = crate::origin::acquire_connections(1).await?;
                    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
                        .connect_with(options.clone()).await.map_err(|error| error.to_string())?;
                    Ok(Route::for_test(&pool, Some(permit)))
                };
                // The submitting role can update both of these columns. Neither
                // update may wait for the delete. Each changes the row's version,
                // so this pass keeps the row. Later passes look only at rows that
                // still look finished.
                let mut next = None;
                for (id, change, found_again) in [
                    ("00000001", "updated_at = now()", true),
                    ("00000002", "status = 'running'", false),
                ] {
                    sqlx::raw_sql(&format!(
                        "BEGIN;
                         SET CONSTRAINTS ALL DEFERRED;
                         INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
                         VALUES ('{id}','{id}',current_user::regrole,'completed',now()-interval '60 days',now()-interval '60 days');
                         INSERT INTO df.nodes(id,instance_id,node_type,query,status,submitted_by)
                         VALUES ('{id}','{id}','SQL','SELECT 1','completed',current_user::regrole);
                         COMMIT;
                         INSERT INTO retention_engine.instances(instance_id,orchestration_name,created_at,updated_at)
                         VALUES ('{engine_id}','retention-test',now(),now());
                         INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                         VALUES ('{engine_id}',1,'Completed',now(),now());
                         SELECT pg_advisory_lock(1);",
                        engine_id = origin.engine_id(id),
                    )).execute(&mut observer).await.unwrap();
                    let during_delete = async {
                        tokio::time::timeout(Duration::from_secs(10), async {
                            while !sqlx::query_scalar::<_, bool>(
                                "SELECT EXISTS (SELECT FROM pg_stat_activity
                                 WHERE datname = current_database() AND wait_event = 'PgSleep')",
                            ).fetch_one(&mut observer).await.unwrap() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }).await.expect("the history delete must start");
                        let route = tokio::time::timeout(Duration::from_secs(5), connect()).await
                            .expect("a status write had to wait for the history delete").unwrap();
                        sqlx::query("UPDATE df.nodes SET status = 'completed', result = '2' WHERE instance_id = '0000000a'")
                            .execute(route.pool.as_ref()).await.unwrap();
                        route.close().await;
                        sqlx::query(&format!("UPDATE df.instances SET {change} WHERE id = '{id}'"))
                            .execute(&mut observer).await.expect("the satellite row must not stay locked");
                        sqlx::query("SELECT pg_advisory_unlock(1)").execute(&mut observer).await.unwrap();
                    };
                    let (retired, ()) = tokio::join!(
                        retire_origin_instances(&connect, store.pool(), "retention_engine", &origin, 30, &mut next),
                        during_delete,
                    );
                    assert_eq!(retired.unwrap().deleted_ids, [] as [&str; 0], "{change}: this pass must keep the row");
                    let engine_records: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_engine.instances")
                        .fetch_one(&mut observer).await.unwrap();
                    assert_eq!(engine_records, 0);
                    let retired = retire_origin_instances(&connect, store.pool(), "retention_engine", &origin, 30, &mut next)
                        .await.unwrap();
                    assert_eq!(retired.deleted_ids, if found_again { vec![id] } else { vec![] }, "{change}: next pass");
                }
                // df.cancel() marks such a row cancelled, so retention finds it.
                sqlx::query("UPDATE df.instances SET status = 'cancelled' WHERE id = '00000002'")
                    .execute(&mut observer).await.unwrap();
                let retired = retire_origin_instances(&connect, store.pool(), "retention_engine", &origin, 30, &mut next)
                    .await.unwrap();
                assert_eq!(retired.deleted_ids, ["00000002"]);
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
            // The earlier absence observation is now stale. A batch selected
            // from it must not send a cancellation to the restored installation.
            let options = sqlx::postgres::PgConnectOptions::from_str(&postgres_connection_string()).unwrap()
                .username(&admin).database(&database);
            let url = sqlx::ConnectOptions::to_url_lossy(&options);
            let mut config = crate::types::backend_provider_config(url.as_str(), "stale_origin_reclaim");
            config.migration_policy = duroxide_pg::MigrationPolicy::ApplyAll;
            let store = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
            let client = Client::new(store.clone());
            let records = vec![(origin.engine_id("00000001"),"Running".into())];
            assert_eq!(reclaim_removed_origin(&control,&client,&origin,records,Duration::ZERO).await.unwrap(),0);
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM stale_origin_reclaim.orchestrator_queue")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(count,0);
            store.cleanup_schema().await.unwrap();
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

    fn select_page(page: &RetentionPage, ids: &[String]) -> Vec<String> {
        ids.iter()
            .filter(|id| page.after_id.as_ref().is_none_or(|last| *id > last))
            .take(page.limit as usize)
            .cloned()
            .collect()
    }

    #[test]
    fn retention_pages_isolate_a_failing_tree() {
        let origin = (42, uuid::Uuid::from_u128(7));
        let ids: Vec<_> = (0..=2 * RECLAIM_BATCH)
            .map(|n| format!("{n:08x}"))
            .collect();
        // A large tree succeeds once it has a page to itself. A broken one never does.
        for succeeds_alone in [true, false] {
            for failing in [0, 700, 2 * RECLAIM_BATCH as usize] {
                let mut cursor = OriginRetentionCursor::default();
                let mut retired = Vec::new();
                let mut isolated = false;
                let mut slices = 0;
                while let Some(page) = cursor.enter(origin) {
                    let selected = select_page(&page, &ids);
                    let alone = selected == ids[failing..=failing];
                    let failed = selected.contains(&ids[failing]) && !(alone && succeeds_alone);
                    isolated |= alone;
                    if !failed {
                        retired.extend(selected.clone());
                    }
                    cursor.leave(page.next_page(&selected, failed, false));
                    cursor.finish_round();
                    slices += 1;
                    assert!(slices < 60, "stuck at {failing}");
                }
                assert!(isolated);
                let expected = ids
                    .iter()
                    .filter(|id| succeeds_alone || **id != ids[failing]);
                assert!(
                    retired.iter().eq(expected),
                    "every other tree must retire once"
                );
            }
        }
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
            let timeout = Duration::from_secs(10);
            let role_only = retention_boundary(&mut tx,"test",30,2,100,timeout).await.unwrap();
            let (ids, _) = retention_candidates(&mut tx,&role_only,None,None).await.unwrap();
            assert_eq!(ids,["00000001","00000004","00000005","00000008"]);

            let origin = (42, uuid::Uuid::from_u128(7));
            let mut cursor = OriginRetentionCursor::default();
            cursor.enter(origin).unwrap();
            cursor.leave(Some(RetentionPage {
                limit: 1,
                boundary: Some(retention_boundary(&mut tx,"test",30,2,5,timeout).await.unwrap()),
                ..Default::default()
            }));
            let mut deleted = Vec::new();
            while let Some(page) = cursor.enter(origin) {
                let (ids, _) = retention_candidates(&mut tx,page.boundary.as_ref().unwrap(),
                    page.after_id.as_deref(),Some(page.limit)).await.unwrap();
                sqlx::query("DELETE FROM df.instances WHERE id=ANY($1)").bind(&ids).execute(&mut *tx).await.unwrap();
                if deleted.is_empty() {
                    sqlx::query("UPDATE df.instances SET status='completed',completed_at=clock_timestamp() WHERE id='0000000c'")
                        .execute(&mut *tx).await.unwrap();
                }
                cursor.leave(page.next_page(&ids,false,false));
                deleted.push(ids);
                assert!(cursor.enter((43, uuid::Uuid::from_u128(8))).unwrap().boundary.is_none());
            }
            assert!(deleted.len() > 1,"the cutoffs must outlive a page");
            let deleted = deleted.concat();
            assert_eq!(deleted,["00000001","00000004","00000005","00000008","00000009","0000000a"]);
            let next_scan = retention_boundary(&mut tx,"test",30,2,5,timeout).await.unwrap();
            let (ids, _) = retention_candidates(&mut tx,&next_scan,None,None).await.unwrap();
            assert_eq!(ids,["00000003"],"the later completion counts only on the next scan");
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }

    #[test]
    fn worker_origin_retention_cursor_is_scoped_to_installation() {
        let first = (42, uuid::Uuid::from_u128(7));
        let replacement = (42, uuid::Uuid::from_u128(8));
        let other = (43, uuid::Uuid::from_u128(8));
        let mut cursor = OriginRetentionCursor::default();
        cursor.enter(first).unwrap();
        cursor.leave(Some(RetentionPage {
            after_id: Some("deadbeef".into()),
            limit: 4,
            ..Default::default()
        }));
        assert_eq!(cursor.enter(other).unwrap().after_id, None);
        cursor.leave(None);
        let page = cursor.enter(first).unwrap();
        assert_eq!(
            (page.after_id.as_deref(), page.limit),
            (Some("deadbeef"), 4)
        );
        assert_eq!(cursor.enter(replacement).unwrap().after_id, None);
        assert!(cursor.enter(other).is_none());
        assert!(cursor.enter((43, uuid::Uuid::from_u128(9))).is_some());
    }

    #[test]
    fn origin_retention_exhaustion_lasts_for_entire_cycle() {
        let origins: Vec<_> = (1..=4).map(|oid| (oid, uuid::Uuid::from_u128(7))).collect();
        let ids: Vec<_> = (0..=4 * RECLAIM_BATCH)
            .map(|n| format!("{n:08x}"))
            .collect();
        let mut cursor = OriginRetentionCursor::default();
        for _ in 0..2 {
            let mut visits = [0; 4];
            let mut rounds = 0;
            loop {
                rounds += 1;
                for (index, origin) in origins.iter().enumerate() {
                    let Some(page) = cursor.enter(*origin) else {
                        continue;
                    };
                    visits[index] += 1;
                    // Empty, persistently failing, unavailable, and long scan.
                    cursor.leave(match index {
                        0 => page.next_page(&[], false, false),
                        1 => page.next_page(&ids[..1], true, false),
                        2 => None,
                        _ => {
                            let selected = select_page(&page, &ids);
                            page.next_page(&selected, false, false)
                        }
                    });
                }
                if !cursor.finish_round() {
                    break;
                }
                assert!(rounds < 10, "exhausted origins must not restart a cycle");
            }
            assert_eq!(rounds, 5);
            assert_eq!(visits, [1, 1, 1, 5]);
            let mut progress = MaintenanceProgress {
                control: false,
                statuses: false,
                legacy: false,
                origins: false,
                engine: true,
                registrations: false,
                submissions: false,
            };
            assert!(progress.finish_slice(&mut cursor));
            for origin in &origins {
                assert!(cursor.enter(*origin).is_none());
            }
            progress.engine = false;
            assert!(!progress.finish_slice(&mut cursor));
            assert!(progress.origins);
        }
    }

    #[test]
    fn origin_retention_discards_pending_deleted_registrations() {
        let mut cursor = OriginRetentionCursor::default();
        let page = cursor.enter((42, uuid::Uuid::from_u128(7)));
        cursor.leave(page);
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
