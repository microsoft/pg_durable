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
use duroxide::{Client, ClientError, InstanceFilter};
use duroxide_pg::PostgresProvider;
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

// Retention policy for terminal ('completed'/'failed'/'cancelled') instances.
// A terminal instance is removed when it is OUTSIDE the newest
// TERMINAL_INSTANCE_MAX_KEEP rows (a hard cap enforced regardless of age) OR
// older than pg_durable.retention_days. Equivalently, an instance is retained
// only while it is BOTH among the newest TERMINAL_INSTANCE_MAX_KEEP terminal rows
// AND younger than the retention window. The number of retained terminal
// instances therefore never exceeds TERMINAL_INSTANCE_MAX_KEEP.
const TERMINAL_INSTANCE_MAX_KEEP: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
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
            "pg_durable: max_duroxide_connections={} is below minimum 2. Worker refusing to start.",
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

        let runtime_stopped = run_until_extension_dropped_or_shutdown(
            &poll_pool,
            &mgmt_pool,
            duroxide_runtime,
            duroxide_store,
            heartbeat_interval,
            SHUTDOWN_CHECK_INTERVAL,
            epoch_id.as_deref(),
        )
        .await;
        // Paced so a runtime that keeps stopping cannot spin on initialization.
        if runtime_stopped && !sleep_or_shutdown(STALE_RUNTIME_RETRY_INTERVAL).await {
            break;
        }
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

/// Expired terminal instances: those beyond the newest `max_keep` (a hard cap
/// enforced regardless of age) OR older than `retention_days`. Read-only — the
/// caller retires the engine records before deleting the df rows.
async fn select_expired_instance_ids_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    max_keep: i64,
    after_id: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<String>, sqlx::Error> {
    let ids: Option<Vec<String>> = sqlx::query_scalar(
        r#"
        WITH terminal_instances AS (
            SELECT
                ranked.id,
                ranked.terminal_at,
                pg_catalog.row_number() OVER (
                    ORDER BY ranked.terminal_at DESC NULLS LAST, ranked.id DESC
                ) AS terminal_rank
            FROM (
                SELECT
                    id,
                    -- Rank/age only by server-controlled timestamps. `updated_at`
                    -- is intentionally excluded: PUBLIC has column-level UPDATE on
                    -- it, and for 'failed'/'cancelled' rows `completed_at` is NULL,
                    -- so including `updated_at` would let a low-privilege user forge
                    -- the removal ordering/age. `completed_at` (set by the worker on
                    -- completion) and `created_at` (insert-time default, not
                    -- grantable) are not user-writable.
                    COALESCE(completed_at, created_at) AS terminal_at
                FROM df.instances
                WHERE status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
            ) ranked
        )
        -- Expired when the row is beyond the newest $1 terminal instances (a hard
        -- cap enforced regardless of age) OR older than the retention window ($2
        -- days). Retained rows are thus always within the newest $1 AND younger than
        -- the retention window, so the retained terminal count never exceeds $1.
        SELECT pg_catalog.array_agg(id ORDER BY id)
          FROM (
                SELECT id FROM terminal_instances
                WHERE (terminal_rank OPERATOR(pg_catalog.>) $1
                    OR terminal_at OPERATOR(pg_catalog.<)
                        (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(days => $2::pg_catalog.int4)))
                  AND ($3::pg_catalog.text IS NULL OR id OPERATOR(pg_catalog.>) $3)
                ORDER BY id
                LIMIT $4
          ) expired
        "#,
    )
    .bind(max_keep)
    .bind(retention_days)
    .bind(after_id)
    .bind(limit)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ids.unwrap_or_default())
}

/// Delete the df.nodes and df.instances rows for `ids` (nodes first, with the
/// circular same-instance FK deferred). Returns the counts deleted.
async fn delete_expired_instances_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[String],
) -> Result<ExpiredDeletion, sqlx::Error> {
    if ids.is_empty() {
        return Ok(ExpiredDeletion {
            instances_deleted: 0,
            nodes_deleted: 0,
            deleted_ids: Vec::new(),
        });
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

/// Read the expired terminal instances.
async fn select_expired_instance_ids(
    pool: &sqlx::PgPool,
    retention_days: i32,
    max_keep: i64,
    after_id: &mut Option<String>,
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    crate::origin::configure_metadata_transaction(&mut tx).await?;
    let ids = select_expired_instance_ids_tx(
        &mut tx,
        retention_days,
        max_keep,
        after_id.as_deref(),
        Some(i64::from(RECLAIM_BATCH)),
    )
    .await?;
    tx.commit().await?;
    // Progress depends on scanned rows, including roots the engine cannot retire.
    *after_id = if ids.len() == RECLAIM_BATCH as usize {
        ids.last().cloned()
    } else {
        None
    };
    Ok(ids)
}

/// Delete the df rows for the given expired-instance ids.
async fn delete_expired_instances(
    pool: &sqlx::PgPool,
    ids: &[String],
    origin: Option<&Origin>,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let mut tx = crate::origin::begin_metadata(pool, origin).await?;
    let stats = delete_expired_instances_tx(&mut tx, ids).await?;
    tx.commit().await?;
    Ok(stats)
}

/// Select and delete the eligible terminal instances in a single transaction.
/// Used by tests; the background worker instead runs the two halves separately so
/// it can retire the engine records between them (see
/// `run_until_extension_dropped_or_shutdown`).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) async fn delete_expired_instances_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    max_keep: i64,
) -> Result<ExpiredDeletion, sqlx::Error> {
    let ids = select_expired_instance_ids_tx(tx, retention_days, max_keep, None, None).await?;
    delete_expired_instances_tx(tx, &ids).await
}

/// Process durable functions until shutdown, extension removal, or the runtime
/// stopping on its own. Returns `true` only in the last case.
async fn run_until_extension_dropped_or_shutdown(
    poll_pool: &sqlx::PgPool,
    maintenance_pool: &sqlx::PgPool,
    duroxide_runtime: Arc<runtime::Runtime>,
    duroxide_store: Arc<PostgresProvider>,
    drop_poll_interval: Duration,
    shutdown_check_interval: Duration,
    epoch_id: Option<&str>,
) -> bool {
    log!("pg_durable: processing durable functions...");

    let client = Client::new(duroxide_store.clone());
    let router = Router::new(Arc::new(maintenance_pool.clone()));
    let mut control_cursor = None;
    let mut origin_cursor = OriginRetentionCursor::default();
    let mut engine_cursor = String::new();
    let mut legacy_cursor = String::new();
    let mut execution_cursor = (String::new(), 0);
    let mut execution_batch_size = EXECUTION_PRUNE_BATCH_SIZE;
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

    // The worker only asks the runtime to stop in teardown_runtime, after this
    // loop. Any earlier stop is the runtime's own, e.g. after an internal fault,
    // and a stopped runtime never resumes dispatching, so replace it.
    let mut stop_observer = duroxide_runtime.stop_observer();
    let mut runtime_stopped = false;

    'processing: loop {
        tokio::select! {
            _ = tokio::time::sleep(shutdown_check_interval) => {
                // is_shutdown_requested reads a volatile atomic; no spawn_blocking needed.
                if is_shutdown_requested() {
                    log!("pg_durable: shutdown signal received");
                    break;
                }
            }
            status = stop_observer.changed(runtime::RuntimeStopStatus::NotRequested) => {
                log!("pg_durable: duroxide runtime stopped unexpectedly ({:?}); restarting it", status);
                runtime_stopped = true;
                break;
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

                // Engine-first: retire the engine record before the df row, so a
                // failed pass only leaves the harmless direction — an engine record
                // with no df row (invisible to df.list_instances, reclaimed below),
                // never the reverse. The stores are thus eventually consistent.
                if pending.control { match select_expired_instance_ids(
                    maintenance_pool,
                    retention_days,
                    TERMINAL_INSTANCE_MAX_KEEP,
                    &mut control_cursor,
                )
                .await
                {
                    Ok(candidates) if !candidates.is_empty() => {
                        pending.control = control_cursor.is_some();
                        // Only delete the df rows once the engine records are gone;
                        // if that fails, leave both in place and retry next pass.
                        let retired = retire_engine_records(&client, &candidates).await;
                        if !retired.is_empty() {
                            match delete_expired_instances(maintenance_pool, &retired, None).await {
                                Ok(stats) => {
                                    if stats.instances_deleted > 0 || stats.nodes_deleted > 0 {
                                        log!(
                                            "pg_durable: removed {} expired instance(s) and {} node row(s)",
                                            stats.instances_deleted,
                                            stats.nodes_deleted
                                        );
                                    }
                                }
                                Err(e) => {
                                    log!("pg_durable: removing expired instances failed: {e}");
                                }
                            }
                        }
                    }
                    Ok(_) => pending.control = false,
                    Err(e) => { pending.control = false; control_cursor = None; log!("pg_durable: selecting expired instances failed: {e}"); },
                } }

                let retention = Duration::from_secs(retention_days as u64 * 86_400);
                if pending.executions {
                    let previous_cursor = execution_cursor.clone();
                    pending.executions = match prune_old_executions(
                        maintenance_pool, &schema,
                        retention_cutoff_ms(retention), &mut execution_cursor,
                        &mut execution_batch_size,
                    ).await {
                        Ok(more) => more,
                        Err(error) => {
                            log!("pg_durable: execution pruning deferred: {error}");
                            execution_cursor != previous_cursor
                        },
                    };
                    if !pending.executions {
                        execution_cursor = (String::new(), 0);
                        execution_batch_size = EXECUTION_PRUNE_BATCH_SIZE;
                    }
                }
                if pending.legacy { match reclaim_orphaned_instances(maintenance_pool, &client, &schema, retention, &mut legacy_cursor).await {
                    Ok(reclaimed) if reclaimed > 0 => {
                        log!("pg_durable: reclaimed {reclaimed} orphaned engine record(s)");
                    }
                    Ok(_) => {}
                    Err(e) => { legacy_cursor.clear(); log!("pg_durable: reclaiming orphaned engine records failed: {e}"); },
                }
                pending.legacy = !legacy_cursor.is_empty(); }

                    if pending.origins { match sweep_registered_origins(
                        maintenance_pool, &client, &router, &schema, retention_days, &mut origin_cursor,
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
                        status = stop_observer.changed(runtime::RuntimeStopStatus::NotRequested) => {
                            log!("pg_durable: duroxide runtime stopped unexpectedly during maintenance ({:?}); restarting it", status);
                            runtime_stopped = true;
                            break 'processing;
                        }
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
    runtime_stopped
}

const ORIGIN_BATCH: i64 = 1;
const ORIGIN_ENGINE_BATCH: i64 = 100;
const ORIGIN_OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const MAINTENANCE_CONTINUATION_DELAY: Duration = Duration::from_millis(100);
const EXECUTION_PRUNE_BATCH_SIZE: i32 = 1_000;

struct MaintenanceProgress {
    control: bool,
    legacy: bool,
    origins: bool,
    engine: bool,
    registrations: bool,
    submissions: bool,
    executions: bool,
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
            executions: true,
        }
    }

    fn has_work(&self) -> bool {
        self.control
            || self.legacy
            || self.origins
            || self.engine
            || self.registrations
            || self.submissions
            || self.executions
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

#[derive(Default)]
struct OriginRetentionCursor {
    origin: (i64, uuid::Uuid),
    after_id: Option<String>,
    pending: BTreeMap<(i64, uuid::Uuid), String>,
    visited: HashSet<(i64, uuid::Uuid)>,
    finished: HashSet<(i64, uuid::Uuid)>,
}

impl OriginRetentionCursor {
    fn enter(&mut self, origin: (i64, uuid::Uuid)) -> bool {
        self.visited.insert(origin);
        self.origin = origin;
        self.after_id = None;
        if self.finished.contains(&origin) {
            return false;
        }
        self.after_id = self.pending.remove(&origin);
        true
    }

    fn resume_after_pass(&mut self, previous_id: Option<String>) -> bool {
        if self.after_id.is_some() && self.after_id != previous_id {
            self.pending
                .insert(self.origin, self.after_id.take().expect("checked cursor"));
            return true;
        }
        self.after_id = None;
        self.finished.insert(self.origin);
        false
    }

    fn finish_round(&mut self) -> bool {
        self.origin = (0, uuid::Uuid::nil());
        self.after_id = None;
        self.pending
            .retain(|origin, _| self.visited.contains(origin));
        self.visited.clear();
        !self.pending.is_empty()
    }
}

#[derive(sqlx::FromRow)]
struct OriginRetentionCandidate {
    id: String,
    terminal_rank: i64,
    expired_by_age: bool,
}

impl OriginRetentionCandidate {
    fn is_expired(&self, max_keep: i64) -> bool {
        self.terminal_rank > max_keep || self.expired_by_age
    }
}

async fn retire_origin_candidates<Retire, Retired>(
    candidates: Vec<OriginRetentionCandidate>,
    after_id: &mut Option<String>,
    max_keep: i64,
    mut retire: Retire,
) -> Result<(), String>
where
    Retire: FnMut(String) -> Retired,
    Retired: std::future::Future<Output = Result<(), String>>,
{
    if candidates.is_empty() {
        *after_id = None;
    }
    for candidate in candidates {
        *after_id = Some(candidate.id.clone());
        if candidate.is_expired(max_keep) {
            retire(candidate.id).await?;
        }
    }
    Ok(())
}

async fn sweep_registered_origins(
    pool: &sqlx::PgPool,
    client: &Client,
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
        let previous_id = cursor.after_id.clone();
        let result = tokio::time::timeout(ORIGIN_OPERATION_TIMEOUT, async {
            let route = router.connect(&origin).await?;
            let result = retire_origin_instances(
                &route.pool,
                client,
                &origin,
                retention_days,
                &mut cursor.after_id,
            )
            .await;
            route.close().await;
            result
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log!("pg_durable: retention for origin {origin:?} deferred: {error}"),
            Err(_) => log!("pg_durable: retention for origin {origin:?} timed out"),
        }
        cursor.resume_after_pass(previous_id);
    }
    Ok(true)
}

async fn retire_origin_instances(
    pool: &sqlx::PgPool,
    client: &Client,
    origin: &Origin,
    retention_days: i32,
    after_id: &mut Option<String>,
) -> Result<(), String> {
    let mut tx = crate::origin::begin_metadata(pool, Some(origin))
        .await
        .map_err(|error| error.to_string())?;
    let candidates = origin_retention_candidates(
        &mut tx,
        retention_days,
        after_id.as_deref(),
        TERMINAL_INSTANCE_MAX_KEEP,
        i64::from(RECLAIM_BATCH),
    )
    .await
    .map_err(|error| error.to_string())?;
    tx.commit().await.map_err(|error| error.to_string())?;
    let full_page = candidates.len() == RECLAIM_BATCH as usize;
    retire_origin_candidates(
        candidates,
        after_id,
        TERMINAL_INSTANCE_MAX_KEEP,
        |local_id| async move {
            let engine_id = origin.engine_id(&local_id);
            if origin_local_id(origin, &engine_id).is_none() {
                return Ok(());
            }
            match client.delete_instance(&engine_id, false).await {
                Ok(_) | Err(ClientError::InstanceNotFound { .. }) => {
                    delete_expired_instances(pool, &[local_id], Some(origin))
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Err(ClientError::InstanceStillRunning { .. }) => {}
                Err(error) => return Err(format!("retire origin engine record: {error}")),
            }
            Ok(())
        },
    )
    .await?;
    if !full_page {
        *after_id = None;
    }
    Ok(())
}

async fn origin_retention_candidates(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    retention_days: i32,
    after_id: Option<&str>,
    max_keep: i64,
    limit: i64,
) -> Result<Vec<OriginRetentionCandidate>, sqlx::Error> {
    sqlx::query_as(
        r#"
        WITH retained AS MATERIALIZED (
            SELECT id
            FROM df.instances
            WHERE status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
            ORDER BY COALESCE(completed_at, created_at) DESC NULLS LAST, id DESC
            LIMIT $4
        )
        SELECT i.id, ($4::pg_catalog.int8 OPERATOR(pg_catalog.+) 1) AS terminal_rank,
            false AS expired_by_age
        FROM df.instances i
        WHERE i.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
          AND ($2::pg_catalog.text IS NULL OR i.id OPERATOR(pg_catalog.>) $2)
          AND (COALESCE(i.completed_at, i.created_at) OPERATOR(pg_catalog.<)
                  (pg_catalog.now() OPERATOR(pg_catalog.-) pg_catalog.make_interval(days => $1::pg_catalog.int4))
               OR NOT EXISTS (SELECT 1 FROM retained r WHERE r.id OPERATOR(pg_catalog.=) i.id))
        ORDER BY i.id LIMIT $3
        "#,
    )
    .bind(retention_days)
    .bind(after_id)
    .bind(limit)
    .bind(max_keep)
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
/// extension drop/recreate, after the runtime stopped itself, or after
/// initialization ran against an epoch that has since been replaced — so
/// connections are drained before the pool is closed. In the stale-epoch case the
/// provider's objects may already be gone; the drain and close timeouts bound how
/// long that costs.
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

        // Zero grace aborts owned tasks without waiting for in-flight work to
        // drain; shutdown still waits for cancellation cleanup.
        duroxide_runtime.shutdown(Some(0)).await;
    } else {
        // Live process: the runtime is being replaced, so connections must
        // actually be reclaimed. Give in-flight work up to 2 s to finish before
        // the remaining tasks are aborted, then close the pool. Keep the close
        // timeout as a backstop in case the server becomes unreachable
        // mid-restart.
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

#[derive(sqlx::FromRow)]
struct ExecutionPruneBatch {
    last_instance_id: Option<String>,
    last_execution_id: Option<i64>,
    executions_scanned: i64,
    executions_deleted: i64,
    events_deleted: i64,
}

async fn prune_old_executions(
    pool: &sqlx::PgPool,
    schema: &str,
    completed_before: u64,
    cursor: &mut (String, i64),
    batch_size: &mut i32,
) -> Result<bool, String> {
    assert!((1..=EXECUTION_PRUNE_BATCH_SIZE).contains(batch_size));
    let completed_before = i64::try_from(completed_before)
        .map_err(|error| format!("invalid pruning cutoff: {error}"))?;
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    crate::origin::configure_metadata_transaction(&mut tx)
        .await
        .map_err(|error| error.to_string())?;
    // Remember the scanned page before deletion, so a failed page cannot starve
    // later keys. Neither eligibility nor the number of deletions drives progress.
    // execution_pruning_retention_and_failure_progress tests these key columns
    // against the real provider schema, not a local imitation.
    let scanned_through: Option<(String, i64)> = sqlx::query_as(&format!(
        "SELECT instance_id, execution_id FROM (
             SELECT instance_id, execution_id FROM {schema}.executions
             WHERE (instance_id, execution_id) OPERATOR(pg_catalog.>) ($1, $2)
             ORDER BY instance_id, execution_id LIMIT $3
         ) scanned
         ORDER BY instance_id DESC, execution_id DESC LIMIT 1"
    ))
    .bind(&cursor.0)
    .bind(cursor.1)
    .bind(i64::from(*batch_size))
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| format!("page execution pruning keys: {error}"))?;
    let Some(scanned_through) = scanned_through else {
        tx.commit().await.map_err(|error| error.to_string())?;
        return Ok(false);
    };
    let after = std::mem::replace(cursor, scanned_through);
    // Use the maintenance connection, not the runtime provider pool. PostgreSQL
    // enforces the deadlines; await rollback instead of abandoning a live query.
    let result = sqlx::query_as::<_, ExecutionPruneBatch>(&format!(
        "SELECT * FROM {schema}.prune_executions_batch($1, $2, $3, $4)"
    ))
    .bind(&after.0)
    .bind(after.1)
    .bind(completed_before)
    .bind(*batch_size)
    .fetch_one(&mut *tx)
    .await;
    let batch = match result {
        Ok(result) => result,
        Err(error) => {
            tx.rollback().await.map_err(|rollback| {
                format!("execution pruning failed: {error}; rollback failed: {rollback}")
            })?;
            if *batch_size > 1
                && error
                    .as_database_error()
                    .and_then(|error| error.code())
                    .as_deref()
                    == Some("57014")
            {
                // Query cancellation includes statement timeouts. Retry only after
                // rollback, keeping the smaller limit for the rest of this scan.
                *batch_size = (*batch_size / 2).max(1);
                *cursor = after;
                log!(
                    "pg_durable: execution pruning query cancelled: {error}; retrying with at most {batch_size} execution(s)"
                );
                return Ok(true);
            }
            return Err(format!("prune execution batch: {error}"));
        }
    };
    tx.commit().await.map_err(|error| error.to_string())?;
    match (batch.last_instance_id, batch.last_execution_id) {
        (Some(id), Some(execution)) => *cursor = (id, execution),
        (None, None) if batch.executions_scanned == 0 => {}
        _ => return Err("execution pruning returned an inconsistent cursor".to_string()),
    }
    if batch.executions_deleted > 0 {
        log!(
            "pg_durable: pruned {} old execution(s) and {} history event(s)",
            batch.executions_deleted,
            batch.events_deleted,
        );
    }
    Ok(batch.executions_scanned == i64::from(*batch_size))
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

/// Return only roots whose engine state was deleted or is already absent.
/// Bulk deletion cannot establish this: it silently skips running instances.
async fn retire_engine_records(client: &Client, ids: &[String]) -> Vec<String> {
    let mut retired = Vec::new();
    for instance_id in ids.iter().filter(|id| !is_sub_orchestration(id)) {
        match client.delete_instance(instance_id, false).await {
            Ok(_) | Err(ClientError::InstanceNotFound { .. }) => {
                retired.push(instance_id.clone());
            }
            Err(ClientError::InstanceStillRunning { .. }) => {}
            Err(error) => {
                log!(
                    "pg_durable: failed to retire engine record {}; deferring df removal: {}",
                    instance_id,
                    error
                );
            }
        }
    }
    retired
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
    fn worker_detects_runtime_stop_before_subscribing() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let mut url = url::Url::parse(&postgres_connection_string()).unwrap();
        url.set_username(&admin).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::origin::with_metadata_test_database(
                &admin,
                &database,
                move |database| async move {
                    url.set_path(&database);
                    let config = worker_provider_config(url.as_str(), "runtime_stop_test");
                    let store = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
                    let runtime = runtime::Runtime::start_with_store(
                        store.clone(),
                        runtime::registry::ActivityRegistry::builder().build(),
                        create_orchestration_registry(),
                    )
                    .await;
                    // Simulate a stop between dispatch startup and the worker's first poll.
                    runtime.request_shutdown();
                    let stopped = tokio::time::timeout(
                        Duration::from_secs(10),
                        run_until_extension_dropped_or_shutdown(
                            store.pool(),
                            store.pool(),
                            runtime,
                            store.clone(),
                            Duration::from_secs(60),
                            Duration::from_secs(1),
                            None,
                        ),
                    )
                    .await
                    .expect("worker kept running after dispatch stopped");
                    assert!(stopped);
                    assert!(store.pool().is_closed());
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
    fn worker_readiness_requires_pruning_migrations() {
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
                let mut tx = connection.begin().await.unwrap();
                sqlx::raw_sql(
                    "CREATE SCHEMA IF NOT EXISTS _duroxide;
                     CREATE TABLE IF NOT EXISTS _duroxide._worker_ready(
                     singleton boolean PRIMARY KEY DEFAULT true, schema_version int NOT NULL,
                     initialized_at timestamptz NOT NULL DEFAULT now());
                 INSERT INTO _duroxide._worker_ready(singleton,schema_version) VALUES (true,3)
                     ON CONFLICT(singleton) DO UPDATE SET schema_version=3;",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                assert!(
                    !crate::types::read_backend_control_state(&mut tx)
                        .await
                        .unwrap()
                        .ready,
                    "a marker from before the pruning migrations must not admit backends"
                );
                sqlx::query("UPDATE _duroxide._worker_ready SET schema_version=$1")
                    .bind(crate::WORKER_SCHEMA_VERSION)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                assert!(
                    crate::types::read_backend_control_state(&mut tx)
                        .await
                        .unwrap()
                        .ready
                );
                tx.rollback().await.unwrap();
                connection.close().await.unwrap();
            });
    }

    #[pg_test]
    fn execution_pruning_retention_and_failure_progress() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let mut url = url::Url::parse(&postgres_connection_string()).unwrap();
        url.set_username(&admin).unwrap();
        url.set_path(&database);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let store = Arc::new(
                    PostgresProvider::new_with_config(worker_provider_config(
                        url.as_str(),
                        "execution_pruning_test",
                    ))
                    .await
                    .unwrap(),
                );
                let pool = store.pool();
                sqlx::raw_sql(
                    "INSERT INTO execution_pruning_test.instances
                         (instance_id, orchestration_name, current_execution_id, created_at, updated_at)
                     SELECT 'a' || lpad(n::text,8,'0'), 'test', 1, now(), now()
                         FROM generate_series(1,1100) n;
                     INSERT INTO execution_pruning_test.executions
                         (instance_id,execution_id,status,completed_at,started_at)
                     SELECT instance_id,1,'Completed','2000-01-01 UTC','2000-01-01 UTC'
                         FROM execution_pruning_test.instances;
                     INSERT INTO execution_pruning_test.instances
                         (instance_id, orchestration_name, current_execution_id, created_at, updated_at)
                     SELECT 'b' || lpad(n::text,8,'0'), 'test', 6, now(), now()
                         FROM generate_series(1,1001) n;
                     INSERT INTO execution_pruning_test.instances
                         (instance_id, orchestration_name, current_execution_id, created_at, updated_at)
                     SELECT id,'test',6,now(),now() FROM (VALUES
                         ('pgdf-42-00000000000000000000000000000001-cafe0001'),
                         ('pgdf-42-00000000000000000000000000000001-cafe0001::1::child'),
                         ('sub::legacy'), ('cafe0001::1::child'), ('zterminal')
                     ) AS cases(id);
                     INSERT INTO execution_pruning_test.executions
                         (instance_id,execution_id,status,completed_at,started_at)
                     SELECT i.instance_id,e.id,e.status,e.completed,'2000-01-01 UTC'
                     FROM execution_pruning_test.instances i CROSS JOIN (VALUES
                         (1,'ContinuedAsNew','2023-12-31 23:59:59.999 UTC'::timestamptz),
                         (2,'ContinuedAsNew','2024-01-01 UTC'::timestamptz),
                         (3,'Completed','2024-01-02 UTC'::timestamptz),
                         (4,'Running','2000-01-01 UTC'::timestamptz),
                         (5,'Completed',NULL), (6,'Running',NULL)
                     ) AS e(id,status,completed) WHERE i.current_execution_id=6;
                     UPDATE execution_pruning_test.executions
                         SET status='Completed',completed_at='2000-01-01 UTC'
                         WHERE instance_id='zterminal' AND execution_id=6;
                     INSERT INTO execution_pruning_test.history
                         (instance_id,execution_id,event_id,event_type,event_data,created_at)
                     SELECT instance_id,execution_id,1,'test','{}',now()
                         FROM execution_pruning_test.executions;
                     CREATE FUNCTION execution_pruning_test.reject_prune() RETURNS trigger
                         LANGUAGE plpgsql AS $fn$ BEGIN
                             IF OLD.instance_id='b00000001' THEN
                                 RAISE EXCEPTION 'intentional pruning failure';
                             END IF;
                             RETURN OLD;
                         END $fn$;
                     CREATE TRIGGER reject_prune BEFORE DELETE
                         ON execution_pruning_test.executions FOR EACH ROW
                         EXECUTE FUNCTION execution_pruning_test.reject_prune();",
                )
                .execute(pool)
                .await
                .unwrap();

                let cutoff = 1_704_067_200_000;
                let mut cursor = (String::new(), 0);
                let mut batch_size = EXECUTION_PRUNE_BATCH_SIZE;
                assert!(prune_old_executions(
                    pool, "execution_pruning_test", cutoff, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap());
                assert_eq!(cursor, ("a00001000".to_string(), 1),
                    "protected executions must consume and advance the scanned page");
                let error = prune_old_executions(
                    pool, "execution_pruning_test", cutoff, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap_err();
                assert!(error.contains("intentional pruning failure"), "{error}");
                assert_eq!(batch_size, EXECUTION_PRUNE_BATCH_SIZE);
                assert_eq!(cursor, ("b00000150".to_string(), 6));
                let mut pages = 0;
                while prune_old_executions(pool, "execution_pruning_test", cutoff, &mut cursor, &mut batch_size)
                    .await.unwrap()
                {
                    pages += 1;
                    assert!(pages < 20, "a failed page must not prevent scan exhaustion");
                }
                assert_eq!(cursor, ("zterminal".to_string(), 6));
                let retained_failed_page: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM execution_pruning_test.executions
                     WHERE instance_id LIKE 'b%' AND execution_id=1",
                ).fetch_one(pool).await.unwrap();
                assert_eq!(retained_failed_page, 150, "a failed batch is atomic");

                sqlx::query("DROP TRIGGER reject_prune ON execution_pruning_test.executions")
                    .execute(pool)
                    .await
                    .unwrap();
                cursor = (String::new(), 0);
                pages = 0;
                while prune_old_executions(pool, "execution_pruning_test", cutoff, &mut cursor, &mut batch_size)
                    .await.unwrap()
                {
                    pages += 1;
                    assert!(pages < 20, "retry failed pages on the next cycle");
                }
                let counts: (i64, i64, i64) = sqlx::query_as(
                    "SELECT
                         (SELECT count(*) FROM execution_pruning_test.instances),
                         (SELECT count(*) FROM execution_pruning_test.executions),
                         (SELECT count(*) FROM execution_pruning_test.history)",
                )
                .fetch_one(pool)
                .await
                .unwrap();
                assert_eq!(counts, (2106, 6130, 6130));
                let survivors: Vec<i64> = sqlx::query_scalar(
                    "SELECT DISTINCT e.execution_id FROM execution_pruning_test.executions e
                     JOIN execution_pruning_test.instances i USING(instance_id)
                     WHERE i.current_execution_id=6 ORDER BY e.execution_id",
                )
                .fetch_all(pool)
                .await
                .unwrap();
                assert_eq!(survivors, [2, 3, 4, 5, 6]);
                assert!(!prune_old_executions(
                    pool, "execution_pruning_test", cutoff, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap(), "an exhausted scan must not restart from protected histories");
                sqlx::query("DROP SCHEMA execution_pruning_test CASCADE")
                    .execute(pool)
                    .await
                    .unwrap();
                pool.close().await;
            });
    }

    #[pg_test]
    fn execution_pruning_splits_cancelled_batches() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let mut url = url::Url::parse(&postgres_connection_string()).unwrap();
        url.set_username(&admin).unwrap();
        url.set_path(&database);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let store = PostgresProvider::new_with_config(worker_provider_config(
                    url.as_str(),
                    "pruning_batch_reduction",
                ))
                .await
                .unwrap();
                let pool = store.pool();
                sqlx::raw_sql(
                    "INSERT INTO pruning_batch_reduction.instances
                         (instance_id,orchestration_name,current_execution_id,created_at,updated_at)
                     VALUES ('aggregate','test',4,now(),now());
                     INSERT INTO pruning_batch_reduction.executions
                         (instance_id,execution_id,status,started_at,completed_at)
                     SELECT 'aggregate',n,
                         CASE WHEN n=4 THEN 'Running' ELSE 'ContinuedAsNew' END,
                         to_timestamp(0),CASE WHEN n<4 THEN to_timestamp(1) END
                     FROM generate_series(1,4) n;
                     INSERT INTO pruning_batch_reduction.history
                         (instance_id,execution_id,event_id,event_type,event_data,created_at)
                     SELECT instance_id,execution_id,1,'Event','{}',now()
                     FROM pruning_batch_reduction.executions;
                     CREATE FUNCTION pruning_batch_reduction.slow_prune() RETURNS trigger
                     LANGUAGE plpgsql AS $fn$ BEGIN
                         IF OLD.instance_id='blocked' THEN
                             RAISE EXCEPTION 'cancelled single generation' USING ERRCODE='57014';
                         ELSIF OLD.instance_id='aggregate' THEN
                             PERFORM pg_sleep(2);
                         END IF;
                         RETURN OLD;
                     END $fn$;
                     CREATE TRIGGER slow_prune BEFORE DELETE ON pruning_batch_reduction.history
                         FOR EACH ROW EXECUTE FUNCTION pruning_batch_reduction.slow_prune();",
                )
                .execute(pool)
                .await
                .unwrap();

                let mut cursor = (String::new(), 0);
                let mut batch_size = 4;
                assert!(tokio::time::timeout(
                    Duration::from_secs(8),
                    prune_old_executions(pool, "pruning_batch_reduction", 2000, &mut cursor, &mut batch_size),
                )
                .await
                .unwrap()
                .unwrap(), "the timed-out aggregate must schedule a smaller retry");
                assert_eq!(cursor, (String::new(), 0));
                assert_eq!(batch_size, 2);
                let histories: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pruning_batch_reduction.history",
                )
                .fetch_one(pool)
                .await
                .unwrap();
                assert_eq!(histories, 4, "retry only after atomic rollback");
                let mut slices = 0;
                while prune_old_executions(
                    pool, "pruning_batch_reduction", 2000, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap()
                {
                    slices += 1;
                    assert!(slices < 8, "prunable generations must not retry indefinitely");
                    assert!(batch_size <= 2, "success must not immediately increase the limit");
                }
                let survivors: Vec<i64> = sqlx::query_scalar(
                    "SELECT execution_id FROM pruning_batch_reduction.executions ORDER BY execution_id",
                )
                .fetch_all(pool)
                .await
                .unwrap();
                assert_eq!(survivors, [4]);

                sqlx::raw_sql(
                    "INSERT INTO pruning_batch_reduction.instances
                         (instance_id,orchestration_name,current_execution_id,created_at,updated_at)
                     VALUES ('blocked','test',2,now(),now()),('tail','test',2,now(),now());
                     INSERT INTO pruning_batch_reduction.executions
                         (instance_id,execution_id,status,started_at,completed_at)
                     SELECT id,n,CASE WHEN n=2 THEN 'Running' ELSE 'ContinuedAsNew' END,
                         to_timestamp(0),CASE WHEN n=1 THEN to_timestamp(1) END
                     FROM (VALUES ('blocked'),('tail')) ids(id),generate_series(1,2) n;
                     INSERT INTO pruning_batch_reduction.history
                         (instance_id,execution_id,event_id,event_type,event_data,created_at)
                     SELECT instance_id,execution_id,1,'Event','{}',now()
                     FROM pruning_batch_reduction.executions WHERE instance_id<>'aggregate';",
                )
                .execute(pool)
                .await
                .unwrap();
                batch_size = 1;
                let error = prune_old_executions(
                    pool, "pruning_batch_reduction", 2000, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap_err();
                assert!(error.contains("cancelled single generation"), "{error}");
                assert_eq!(cursor, ("blocked".to_string(), 1));
                slices = 0;
                while prune_old_executions(
                    pool, "pruning_batch_reduction", 2000, &mut cursor, &mut batch_size,
                )
                .await
                .unwrap()
                {
                    slices += 1;
                    assert!(slices < 8, "a cancelled singleton must not starve later keys");
                }
                let survivors: Vec<(String, i64)> = sqlx::query_as(
                    "SELECT instance_id,execution_id FROM pruning_batch_reduction.executions
                     ORDER BY instance_id,execution_id",
                )
                .fetch_all(pool)
                .await
                .unwrap();
                assert_eq!(survivors, [
                    ("aggregate".to_string(), 4),
                    ("blocked".to_string(), 1),
                    ("blocked".to_string(), 2),
                    ("tail".to_string(), 2),
                ]);
                sqlx::query("DROP SCHEMA pruning_batch_reduction CASCADE")
                    .execute(pool)
                    .await
                    .unwrap();
                pool.close().await;
            });
    }

    #[pg_test]
    fn execution_pruning_deadlines_release_connections() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let mut url = url::Url::parse(&postgres_connection_string()).unwrap();
        url.set_username(&admin).unwrap();
        url.set_path(&database);
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let store = PostgresProvider::new_with_config(worker_provider_config(
                url.as_str(), "pruning_deadlines",
            )).await.unwrap();
            let maintenance = sqlx::postgres::PgPoolOptions::new().max_connections(1)
                .connect_with(sqlx::postgres::PgConnectOptions::from_str(url.as_str()).unwrap()
                    .application_name("pgd_pruning_deadline_test")).await.unwrap();
            sqlx::raw_sql(
                "INSERT INTO pruning_deadlines.instances
                     (instance_id,orchestration_name,current_execution_id,created_at,updated_at)
                 VALUES ('a','test',2,now(),now()),('b','test',2,now(),now());
                 INSERT INTO pruning_deadlines.executions(instance_id,execution_id,status,started_at,completed_at)
                 SELECT id,n,CASE WHEN n=1 THEN 'ContinuedAsNew' ELSE 'Running' END,
                     to_timestamp(0),CASE WHEN n=1 THEN to_timestamp(1) END
                 FROM (VALUES ('a'),('b')) ids(id),generate_series(1,2) n;
                 INSERT INTO pruning_deadlines.history(instance_id,execution_id,event_id,event_type,event_data,created_at)
                 SELECT instance_id,execution_id,1,'Event','{}',now() FROM pruning_deadlines.executions;"
            ).execute(store.pool()).await.unwrap();
            // Leave the backend's only provider connection available for the liveness probes.
            let mut lock_connection = sqlx::PgConnection::connect(url.as_str()).await.unwrap();
            for (id, table) in [("a", "history"), ("b", "history"), ("a", "instances"), ("b", "instances")] {
                let mut blocker = lock_connection.begin().await.unwrap();
                let lock_sql = if table == "history" {
                    "SELECT 1 FROM pruning_deadlines.history WHERE instance_id=$1 AND execution_id=1 FOR UPDATE"
                } else {
                    "SELECT 1 FROM pruning_deadlines.instances WHERE instance_id=$1 FOR NO KEY UPDATE"
                };
                sqlx::query(lock_sql)
                    .bind(id).fetch_one(&mut *blocker).await.unwrap();
                let mut cursor = (id.to_string(), 0);
                let mut batch_size = EXECUTION_PRUNE_BATCH_SIZE;
                let pruning = prune_old_executions(&maintenance, "pruning_deadlines", 2000, &mut cursor, &mut batch_size);
                tokio::pin!(pruning);
                let deadline = tokio::time::sleep(Duration::from_secs(3));
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        result = &mut pruning => panic!("prune must encounter the held history lock: {result:?}"),
                        _ = &mut deadline => panic!("pruning lock wait was not observed"),
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {
                            let waiting: bool = sqlx::query_scalar(
                                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                                 WHERE application_name='pgd_pruning_deadline_test' AND wait_event_type='Lock')"
                            ).fetch_one(store.pool()).await.unwrap();
                            if waiting { break; }
                        }
                    }
                }
                let one: i32 = tokio::time::timeout(Duration::from_millis(500),
                    sqlx::query_scalar("SELECT 1").fetch_one(store.pool())).await.unwrap().unwrap();
                assert_eq!(one, 1, "maintenance must not occupy runtime connections");
                let error = tokio::time::timeout(Duration::from_secs(3), &mut pruning).await.unwrap().unwrap_err();
                assert!(error.contains("lock timeout"), "{error}");
                tokio::time::timeout(Duration::from_millis(500),
                    sqlx::query("SELECT 1").execute(&maintenance)).await.unwrap().unwrap();
                blocker.rollback().await.unwrap();
            }
            sqlx::raw_sql(
                "CREATE FUNCTION pruning_deadlines.slow_prune() RETURNS trigger LANGUAGE plpgsql AS $fn$
                 BEGIN PERFORM pg_sleep(10); RETURN OLD; END $fn$;
                 CREATE TRIGGER slow_prune BEFORE DELETE ON pruning_deadlines.history
                 FOR EACH ROW EXECUTE FUNCTION pruning_deadlines.slow_prune();"
            ).execute(store.pool()).await.unwrap();
            let mut cursor = (String::new(), 0);
            let mut batch_size = 1;
            let error = tokio::time::timeout(Duration::from_secs(7),
                prune_old_executions(&maintenance, "pruning_deadlines", 2000, &mut cursor, &mut batch_size))
                .await.unwrap().unwrap_err();
            assert!(error.contains("statement timeout"), "{error}");
            assert_eq!(batch_size, 1, "an indivisible execution must be deferred");
            tokio::time::timeout(Duration::from_millis(500),
                sqlx::query("SELECT 1").execute(&maintenance)).await.unwrap().unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pruning_deadlines.history")
                .fetch_one(store.pool()).await.unwrap();
            assert_eq!(count, 4, "timeout must roll back the whole batch");
            sqlx::query("DROP TRIGGER slow_prune ON pruning_deadlines.history")
                .execute(store.pool()).await.unwrap();
            cursor = (String::new(), 0);
            batch_size = EXECUTION_PRUNE_BATCH_SIZE;
            assert!(!prune_old_executions(&maintenance, "pruning_deadlines", 2000, &mut cursor, &mut batch_size)
                .await.unwrap());
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pruning_deadlines.history")
                .fetch_one(store.pool()).await.unwrap();
            assert_eq!(count, 2, "only current history survives successful retry");
            let mut blocker = lock_connection.begin().await.unwrap();
            sqlx::query("SELECT 1 FROM pruning_deadlines.instances ORDER BY instance_id FOR NO KEY UPDATE")
                .fetch_all(&mut *blocker).await.unwrap();
            cursor = (String::new(), 0);
            assert!(!tokio::time::timeout(Duration::from_secs(3),
                prune_old_executions(&maintenance, "pruning_deadlines", 2000, &mut cursor, &mut batch_size))
                .await.unwrap().expect("protected generations must not wait for instance locks"));
            assert_eq!(cursor, ("b".to_string(), 2), "protected keys must still advance the cursor");
            blocker.rollback().await.unwrap();
            lock_connection.close().await.unwrap();
            maintenance.close().await;
            sqlx::query("DROP SCHEMA pruning_deadlines CASCADE").execute(store.pool()).await.unwrap();
            store.pool().close().await;
        });
    }

    #[test]
    fn execution_pruning_keeps_maintenance_cycle_open() {
        let mut progress = MaintenanceProgress {
            control: false,
            legacy: false,
            origins: false,
            engine: false,
            registrations: false,
            submissions: false,
            executions: true,
        };
        let mut origins = OriginRetentionCursor::default();
        assert!(progress.finish_slice(&mut origins));
        progress.executions = false;
        assert!(!progress.finish_slice(&mut origins));
        assert!(progress.executions, "pruning must resume on the next scan");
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
            let page = origin_retention_candidates(&mut tx,30,None,10000,1000).await.unwrap();
            assert_eq!(page.len(),1000);
            let next = origin_retention_candidates(&mut tx,30,Some(&page.last().unwrap().id),10000,1000).await.unwrap();
            assert!(next.is_empty());
            let retained = origin_retention_candidates(&mut tx,30,None,12000,1000).await.unwrap();
            assert!(retained.is_empty());
            sqlx::query("UPDATE df.instances SET completed_at=now()-interval '31 days' WHERE id='00002af8'")
                .execute(&mut *tx).await.unwrap();
            let aged = origin_retention_candidates(&mut tx,30,None,12000,1000).await.unwrap();
            assert_eq!(aged.len(),1);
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
                let client = Client::new(store.clone());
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
                     SELECT id,'retention-test',created_at,created_at FROM df.instances;
                     INSERT INTO retention_engine.executions(instance_id,execution_id,status,started_at,completed_at)
                     SELECT id,1,CASE WHEN status='completed' THEN 'Completed' ELSE 'Running' END,
                         created_at,completed_at FROM df.instances;",
                ).execute(&pool).await.unwrap();

                let mut tx = pool.begin().await.unwrap();
                let excess = select_expired_instance_ids_tx(
                    &mut tx,90,1000,Some("00000001"),Some(1000),
                ).await.unwrap();
                assert_eq!(excess,vec!["00000002","00000003","00000004"],
                    "the cursor must not change global retention ranks");
                tx.commit().await.unwrap();

                let mut cursor = None;
                let first = select_expired_instance_ids(&pool,30,10000,&mut cursor).await.unwrap();
                assert_eq!(first.len(),1000);
                assert_eq!(first.first().unwrap(),"00000001");
                assert_eq!(cursor.as_deref(),Some("000003e8"));
                assert!(retire_engine_records(&client,&first).await.is_empty());
                assert!(cursor.is_some(),"a full blocked page must still schedule a continuation");

                let second = select_expired_instance_ids(&pool,30,10000,&mut cursor).await.unwrap();
                assert_eq!(second,vec!["000003e9","000003ea","000003eb"]);
                assert!(cursor.is_none(),"a partial page must finish this round");
                let retired = retire_engine_records(&client,&second).await;
                assert_eq!(retired,second);
                assert_eq!(retire_engine_records(&client,&second).await,second,
                    "already absent engine records must still permit df cleanup");
                let stats = delete_expired_instances(&pool,&retired,None).await.unwrap();
                assert_eq!(stats.instances_deleted,3);
                assert_eq!(stats.nodes_deleted,3);
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM retention_engine.instances WHERE instance_id=ANY($1)",
                ).bind(&second).fetch_one(&pool).await.unwrap();
                assert_eq!(remaining,0,"later completed engine instances must be removed");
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
                let revisited = select_expired_instance_ids(&pool,30,10000,&mut cursor).await.unwrap();
                assert_eq!(revisited,first,"the next round must revisit skipped roots");
                let retired = retire_engine_records(&client,&revisited).await;
                assert_eq!(retired,vec!["00000001"]);
                let stats = delete_expired_instances(&pool,&retired,None).await.unwrap();
                assert_eq!(stats.instances_deleted,1);
                assert_eq!(stats.nodes_deleted,1);
                assert!(select_expired_instance_ids(&pool,30,10000,&mut cursor).await.unwrap().is_empty());
                assert!(cursor.is_none(),"an empty page must reset the cursor");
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
                    let mut after_id = None;
                    let mut deleted = Vec::new();
                    let mut attempts = Vec::new();
                    let target = format!("{:08x}", RECLAIM_BATCH + 1);
                    let mut passes = 0;
                    while after_id.as_deref() != Some(target.as_str()) {
                        let candidates: Vec<_> = (u32::from(!undecidable_prefix)
                            ..=RECLAIM_BATCH + 1)
                            .map(|index| OriginRetentionCandidate {
                                id: format!("{index:08x}"),
                                terminal_rank: i64::from(RECLAIM_BATCH + 2 - index),
                                expired_by_age: true,
                            })
                            .filter(|candidate| {
                                after_id.as_ref().is_none_or(|last| candidate.id > *last)
                            })
                            .take(RECLAIM_BATCH as usize)
                            .collect();
                        assert!(candidates.len() <= RECLAIM_BATCH as usize);
                        let _ = retire_origin_candidates(candidates, &mut after_id, 10, |id| {
                            attempts.push(id.clone());
                            let result = if id == "00000000" {
                                Err("engine state undecidable".to_string())
                            } else {
                                if id == target {
                                    deleted.push(id);
                                }
                                Ok(())
                            };
                            std::future::ready(result)
                        })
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
    fn worker_origin_retention_timeout_keeps_candidate_progress() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let mut after_id = None;
                let candidates = vec![OriginRetentionCandidate {
                    id: "00000001".to_string(),
                    terminal_rank: 1,
                    expired_by_age: true,
                }];
                assert!(tokio::time::timeout(
                    Duration::ZERO,
                    retire_origin_candidates(candidates, &mut after_id, 10, |_| {
                        std::future::pending::<Result<(), String>>()
                    }),
                )
                .await
                .is_err());
                assert_eq!(after_id.as_deref(), Some("00000001"));

                let mut cursor = OriginRetentionCursor {
                    origin: (42, uuid::Uuid::from_u128(7)),
                    after_id,
                    pending: BTreeMap::new(),
                    visited: HashSet::new(),
                    finished: HashSet::new(),
                };
                assert!(cursor.resume_after_pass(None));
                cursor.enter(cursor.origin);
                let mut retired = Vec::new();
                let candidates = ["00000001", "00000002"]
                    .into_iter()
                    .filter(|id| Some(*id) > cursor.after_id.as_deref())
                    .map(|id| OriginRetentionCandidate {
                        id: id.to_string(),
                        terminal_rank: 1,
                        expired_by_age: true,
                    })
                    .collect();
                retire_origin_candidates(candidates, &mut cursor.after_id, 10, |id| {
                    retired.push(id);
                    std::future::ready(Ok(()))
                })
                .await
                .unwrap();
                assert_eq!(retired, vec!["00000002"]);

                retire_origin_candidates(
                    Vec::new(),
                    &mut cursor.after_id,
                    10,
                    |_| -> std::future::Ready<Result<(), String>> {
                        panic!("an exhausted page cannot retire an instance");
                    },
                )
                .await
                .unwrap();
                assert!(!cursor.resume_after_pass(Some("00000002".to_string())));
                assert_eq!(cursor.after_id, None);
                let origin = cursor.origin;
                assert!(!cursor.enter(origin));
                let mut progress = MaintenanceProgress {
                    control: false,
                    legacy: false,
                    origins: false,
                    engine: false,
                    registrations: false,
                    submissions: false,
                    executions: false,
                };
                assert!(!progress.finish_slice(&mut cursor));
                assert!(cursor.enter(origin));
                let candidates = vec![OriginRetentionCandidate {
                    id: "00000001".to_string(),
                    terminal_rank: 1,
                    expired_by_age: true,
                }];
                retire_origin_candidates(candidates, &mut cursor.after_id, 10, |id| {
                    retired.push(id);
                    std::future::ready(Ok(()))
                })
                .await
                .unwrap();
                assert_eq!(retired, vec!["00000002", "00000001"]);
            });
    }

    #[test]
    fn worker_origin_retention_preserves_max_keep_and_age() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let candidates = [(1, false), (10, false), (11, false), (2, true), (12, true)]
                    .into_iter()
                    .enumerate()
                    .map(
                        |(index, (terminal_rank, expired_by_age))| OriginRetentionCandidate {
                            id: format!("{index:08x}"),
                            terminal_rank,
                            expired_by_age,
                        },
                    )
                    .collect();
                let mut after_id = None;
                let mut retired = Vec::new();
                retire_origin_candidates(candidates, &mut after_id, 10, |id| {
                    retired.push(id);
                    std::future::ready(Ok(()))
                })
                .await
                .unwrap();
                assert_eq!(retired, vec!["00000002", "00000003", "00000004"]);
                assert_eq!(after_id.as_deref(), Some("00000004"));
            });
    }

    #[test]
    fn worker_origin_retention_cursor_is_scoped_to_installation() {
        let first = (42, uuid::Uuid::from_u128(7));
        let replacement = (42, uuid::Uuid::from_u128(8));
        let mut cursor = OriginRetentionCursor::default();
        cursor.enter(first);
        cursor.after_id = Some("deadbeef".to_string());
        assert!(cursor.resume_after_pass(None));
        cursor.enter((43, uuid::Uuid::from_u128(8)));
        assert_eq!(cursor.after_id, None);
        cursor.enter(first);
        assert_eq!(cursor.after_id.as_deref(), Some("deadbeef"));
        cursor.enter(replacement);
        assert_eq!(cursor.after_id, None);
        cursor.after_id = Some("cafebabe".to_string());
        cursor.enter((43, uuid::Uuid::from_u128(8)));
        assert_eq!(cursor.after_id, None);
        cursor.after_id = Some("deadbeef".to_string());
        assert!(!cursor.resume_after_pass(Some("deadbeef".to_string())));
        assert_eq!(cursor.after_id, None);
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
                            let previous = cursor.after_id.clone();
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
                                        terminal_rank: 1,
                                        expired_by_age: true,
                                    })
                                    .filter(|row| {
                                        cursor.after_id.as_ref().is_none_or(|last| row.id > *last)
                                    })
                                    .take(2)
                                    .collect();
                                let full = candidates.len() == 2;
                                let result = retire_origin_candidates(
                                    candidates,
                                    &mut cursor.after_id,
                                    10,
                                    |_| {
                                        attempts[index] += 1;
                                        std::future::ready(if index == 1 {
                                            Err("persistent failure".into())
                                        } else {
                                            Ok(())
                                        })
                                    },
                                )
                                .await;
                                if result.is_ok() && !full {
                                    cursor.after_id = None;
                                }
                            }
                            cursor.resume_after_pass(previous);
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
                        executions: false,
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
        cursor.after_id = Some("00000001".into());
        assert!(cursor.resume_after_pass(None));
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
