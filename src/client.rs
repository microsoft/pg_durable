// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! Cached client infrastructure for user session calls
//!
//! This module provides cached Tokio runtime and Duroxide client for efficient
//! df.start(), df.signal(), and df.cancel() calls from user sessions.
//!
//! The client is lazily initialized on first use and can automatically
//! recover from connection failures by re-creating the pool on next call.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use duroxide::providers::WorkItem;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::prelude::*;
use sqlx::Connection;
use tokio::runtime::Runtime;

use crate::activities::load_function_graph;
use crate::orchestrations::execute_function_graph;
use crate::types::{
    backend_control_connection_options, connect_as_user_for_new_transaction, new_backend_provider,
    postgres_connection_string, read_backend_control_state, BackendControlState, FunctionGraph,
    SignalDelivery,
};

/// Cached tokio runtime for client operations.
static CLIENT_RUNTIME: OnceLock<Runtime> = OnceLock::new();

struct BackendClient {
    connection_string: String,
    control: BackendControlState,
    provider: Arc<duroxide_pg::PostgresProvider>,
}

// Per-backend cached Duroxide client. Uses thread_local + RefCell because
// PostgreSQL backends are single-threaded forked processes. This allows
// the client to be reset on connection failures (unlike OnceLock which
// is permanent).
thread_local! {
    static DUROXIDE_CLIENT: RefCell<Option<BackendClient>> = const { RefCell::new(None) };
    static CONTROL_CONNECTION: RefCell<Option<(String, sqlx::PgConnection)>> = const { RefCell::new(None) };
}

const CONTROL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn backend_control_state(database_url: &str) -> Result<BackendControlState, String> {
    if let Some(state) = crate::types::backend_local_control_state()? {
        return Ok(state);
    }
    CONTROL_CONNECTION.with(|cell| {
        get_client_runtime().block_on(refresh_backend_control_state(
            database_url,
            &mut cell.borrow_mut(),
        ))
    })
}

async fn refresh_backend_control_state(
    database_url: &str,
    cached: &mut Option<(String, sqlx::PgConnection)>,
) -> Result<BackendControlState, String> {
    if cached.as_ref().is_some_and(|(url, _)| url != database_url) {
        *cached = None;
    }

    let result = tokio::time::timeout(CONTROL_LOOKUP_TIMEOUT, async {
        if cached.is_none() {
            let options = backend_control_connection_options(database_url)?;
            let connection = sqlx::PgConnection::connect_with(&options)
                .await
                .map_err(|error| format!("pg_durable control installation unavailable: {error}"))?;
            *cached = Some((database_url.to_string(), connection));
        }
        let (_, connection) = cached
            .as_mut()
            .ok_or_else(|| "Control connection unexpectedly missing".to_string())?;
        read_backend_control_state(connection).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(format!(
            "pg_durable control installation unavailable: control lookup timed out after {}ms",
            CONTROL_LOOKUP_TIMEOUT.as_millis()
        ))
    });

    if result.is_err() {
        *cached = None;
    }
    result
}

/// Get or create the cached tokio runtime.
fn get_client_runtime() -> &'static Runtime {
    CLIENT_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to create tokio runtime")
    })
}

/// Initialize or get the cached Duroxide client, executing `f` with it.
/// If the client doesn't exist yet, creates it. If `f` returns an error
/// that looks like a connection failure, resets the client so the next
/// call will re-initialize.
fn with_backend_client<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce(&BackendClient, &Runtime) -> Result<T, String>,
{
    let pg_conn_str = postgres_connection_string();
    let control = match backend_control_state(&pg_conn_str) {
        Ok(control) if control.ready => control,
        result => {
            DUROXIDE_CLIENT.with(|cell| *cell.borrow_mut() = None);
            return Err(result.err().unwrap_or_else(|| {
                "pg_durable control background worker not yet initialized - try again in a moment"
                    .to_string()
            }));
        }
    };
    DUROXIDE_CLIENT.with(|cell| {
        let mut cached = cell.borrow_mut();
        if cached.as_ref().is_some_and(|cached| {
            cached.connection_string != pg_conn_str || cached.control != control
        }) {
            *cached = None;
        }
    });

    let rt = get_client_runtime();
    // Try to use existing client
    let has_client = DUROXIDE_CLIENT.with(|cell| cell.borrow().is_some());

    if !has_client {
        // Need to create a new client
        let schema = control.schema;
        let provider = rt.block_on(new_backend_provider(&pg_conn_str, schema))?;

        DUROXIDE_CLIENT.with(|cell| {
            *cell.borrow_mut() = Some(BackendClient {
                connection_string: pg_conn_str,
                control,
                provider,
            });
        });
    }

    // Execute the operation with the client
    let result = DUROXIDE_CLIENT.with(|cell| {
        let borrow = cell.borrow();
        let client = borrow
            .as_ref()
            .ok_or_else(|| "Client unexpectedly missing".to_string())?;
        f(client, rt)
    });

    // On connection-level errors, reset the client so next call retries
    if let Err(ref e) = result {
        if is_connection_error(e) {
            DUROXIDE_CLIENT.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }

    result
}

pub(crate) fn submission_counts(
    ids: &[String],
    submitted_by: pg_sys::Oid,
    include_active: bool,
) -> Result<(i64, i64), String> {
    let origin = crate::origin::backend_origin()?;
    let origin_key = crate::origin::engine_id_for_origin(origin.as_ref(), "");
    let engine_ids: Vec<String> = ids
        .iter()
        .map(|id| crate::origin::engine_id_for_origin(origin.as_ref(), id))
        .collect();

    with_backend_client(|backend, rt| {
        rt.block_on(async {
            let mut tx = backend
                .provider
                .pool()
                .begin()
                .await
                .map_err(|e| format!("Failed to begin df.start() quota lookup: {e}"))?;
            let result = async {
                crate::origin::configure_metadata_transaction(&mut tx)
                    .await
                    .map_err(|e| format!("Failed to configure df.start() quota lookup: {e}"))?;

                // Legacy df rows still consume retained capacity; deduplicate
                // starts present in both local metadata and protected accounting.
                let owned = format!(
                    "WITH requested AS (
                         SELECT pg_catalog.unnest($1::pg_catalog.text[]) AS id
                         UNION
                         SELECT instance_id FROM {schema}._submissions
                         WHERE origin OPERATOR(pg_catalog.=) $2
                           AND submitted_by OPERATOR(pg_catalog.=) $3::pg_catalog.int8::pg_catalog.oid
                     )",
                    schema = backend.control.schema,
                );
                // Queued starts may not have an engine instance yet. Once both
                // are gone, lingering metadata or accounting is retained-only.
                let query = if include_active {
                    format!(
                        "{owned}
                     SELECT pg_catalog.count(*),
                            pg_catalog.count(*) FILTER (
                                WHERE e.status OPERATOR(pg_catalog.<>) ALL (
                                    ARRAY['Completed', 'Failed']::pg_catalog.text[])
                                   OR (e.status IS NULL AND (
                                       i.instance_id IS NOT NULL OR EXISTS (
                                           SELECT 1 FROM {schema}.orchestrator_queue AS queued
                                           WHERE queued.instance_id OPERATOR(pg_catalog.=) requested.id))))
                     FROM requested
                     LEFT JOIN {schema}.instances AS i
                       ON i.instance_id OPERATOR(pg_catalog.=) requested.id
                     LEFT JOIN {schema}.executions AS e
                       ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
                      AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id",
                        schema = backend.control.schema,
                    )
                } else {
                    format!("{owned} SELECT pg_catalog.count(*), 0::pg_catalog.int8 FROM requested")
                };
                sqlx::query_as(&query)
                .bind(&engine_ids)
                .bind(&origin_key)
                .bind(i64::from(submitted_by.to_u32()))
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| format!("Failed to read df.start() active instances: {e}"))
            }
            .await;
            match result {
                Ok(counts) => {
                    tx.commit()
                        .await
                        .map_err(|e| format!("Failed to finish df.start() quota lookup: {e}"))?;
                    Ok(counts)
                }
                Err(error) => {
                    // This backend's runtime stops polling when block_on returns.
                    // Finish rollback now instead of leaving it to async Drop.
                    tx.rollback()
                        .await
                        .map_err(|e| format!("{error}; quota lookup rollback failed: {e}"))?;
                    Err(error)
                }
            }
        })
    })
}

/// Heuristic to detect connection-level errors that warrant client reset.
fn is_connection_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("connection")
        || lower.contains("pool timed out")
        || lower.contains("broken pipe")
        || lower.contains("reset by peer")
        || lower.contains("closed")
}

/// Test-accessible wrapper for is_connection_error.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn is_connection_error_for_test(err: &str) -> bool {
    is_connection_error(err)
}

struct SignalRecipient {
    instance: String,
    delivery: Option<SignalDelivery>,
}

// Subtrees and restarted loops carry the graph inline. The initial root
// instead records it as the result of one of the graph-loading activities.
#[derive(serde::Deserialize)]
struct SignalInput {
    node_id: Option<String>,
    graph: Option<String>,
}

// OrchestrationStarted, then at most one activity and one timer (two
// events each) per admission poll, absent interleaved external events.
pub(crate) const GRAPH_LOAD_PREFIX: i64 =
    1 + 4 * execute_function_graph::GRAPH_WAIT_POLLS_PER_EXECUTION as i64;

async fn loaded_signal_graph(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    instance: &str,
    execution: i64,
) -> Result<Option<String>, String> {
    let query = load_function_graph::recorded_load_sql(schema, "$1", "$2", "$3");
    let mut end = GRAPH_LOAD_PREFIX;
    loop {
        let result: Option<String> = sqlx::query_scalar(&query)
            .bind(instance)
            .bind(execution)
            .bind(end)
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| format!("Failed to inspect recorded graph: {e}"))?;
        if let Some(result) = result {
            return Ok(Some(load_function_graph::recorded_graph(result)));
        }

        // Signals received during admission also take event IDs. Widen the
        // prefix only if the graph is still pending and history extends past it.
        let more: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT FROM {schema}.history
             WHERE instance_id OPERATOR(pg_catalog.=) $1
               AND execution_id OPERATOR(pg_catalog.=) $2
               AND event_id OPERATOR(pg_catalog.>) $3)"
        ))
        .bind(instance)
        .bind(execution)
        .bind(end)
        .fetch_one(&mut *connection)
        .await
        .map_err(|e| format!("Failed to inspect graph admission history: {e}"))?;
        if !more {
            return Ok(None);
        }
        end = end.saturating_mul(2);
    }
}

fn signal_input(event: &str, root: bool) -> Option<SignalInput> {
    let duroxide::EventKind::OrchestrationStarted { name, input, .. } =
        serde_json::from_str(event).ok()?
    else {
        return None;
    };
    let expected = if root {
        execute_function_graph::NAME
    } else {
        execute_function_graph::SUBTREE_NAME
    };
    if name != expected {
        return None;
    }
    serde_json::from_str(&input).ok()
}

async fn recorded_signal_graph(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    instance: &str,
    root: bool,
) -> Result<(Option<FunctionGraph>, Option<String>), String> {
    // Event 1 is OrchestrationStarted in each duroxide execution.
    let current: Option<(i64, String)> = sqlx::query_as(&format!(
        "SELECT i.current_execution_id, h.event_data
         FROM {schema}.instances i
         JOIN {schema}.history h
           ON h.instance_id OPERATOR(pg_catalog.=) i.instance_id
          AND h.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
          AND h.event_id OPERATOR(pg_catalog.=) 1
         WHERE i.instance_id OPERATOR(pg_catalog.=) $1"
    ))
    .bind(instance)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|e| format!("Failed to inspect signal recipient {instance}: {e}"))?;
    let Some((execution, event)) = current else {
        return Ok((None, None));
    };
    let Some(input) = signal_input(&event, root) else {
        return Ok((None, None));
    };
    let snapshot = match input.graph {
        None if root => loaded_signal_graph(connection, schema, instance, execution).await?,
        graph => graph,
    };
    Ok((
        snapshot.and_then(|s| serde_json::from_str(&s).ok()),
        input.node_id,
    ))
}

fn inherited_signal_scope<'a>(
    graph: &FunctionGraph,
    root: &str,
    parent: &str,
    instance: &'a str,
) -> Option<&'a str> {
    let lineage = crate::node_status::InstanceLineage::parse(instance)?;
    if instance.split_once("::")?.0 != root
        || lineage.parent()?.0 != parent
        || lineage
            .generations()
            .iter()
            .any(|&generation| generation <= 0)
    {
        return None;
    }
    let node = *lineage.node_ids().last()?;
    graph.nodes.contains_key(node).then_some(node)
}

async fn signal_recipients(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    root_instance_id: &str,
    signal_name: &str,
) -> Result<(Vec<SignalRecipient>, bool), String> {
    let (root_graph, _) = recorded_signal_graph(connection, schema, root_instance_id, true).await?;
    let mut recipients = Vec::new();
    let mut consider = |instance: &str, graph: Option<&FunctionGraph>, scope: Option<&str>| {
        if let (Some(graph), Some(scope)) = (graph, scope) {
            if graph.can_wait_for_signal(scope, signal_name) == Some(false) {
                return;
            }
        }
        recipients.push(SignalRecipient {
            instance: instance.to_owned(),
            delivery: graph.map(|graph| graph.signal_delivery),
        });
    };
    let root = root_graph.as_ref();
    consider(
        root_instance_id,
        root,
        root.map(|g| g.root_node_id.as_str()),
    );

    // The handlers registered at duroxide's default version (1.0.0) pass
    // the immutable graph through build_subtree_input and every restart.
    // Walk through terminal ancestors, but prune cancelling subtrees: a RACE
    // loser can still look Running after its parent resumes. A cancellation
    // can itself be delayed, so visible_at cannot distinguish it from timers.
    // CASE gates JSON parsing on a literal tag or a possible Unicode escape.
    let children: Vec<(String, String, bool)> = sqlx::query_as(&format!(
        "WITH RECURSIVE tree(id, parent, inherited, status) AS (
             SELECT $1::pg_catalog.text, NULL::pg_catalog.text, EXISTS (
                 SELECT FROM {schema}.instances
                 WHERE instance_id OPERATOR(pg_catalog.=) $1
                   AND orchestration_version OPERATOR(pg_catalog.=) $3
             ), NULL::pg_catalog.text
             UNION
             SELECT i.instance_id, i.parent_instance_id,
                    t.inherited AND e.status IS NOT NULL
                      AND i.orchestration_name OPERATOR(pg_catalog.=) $2
                      AND COALESCE(i.orchestration_version OPERATOR(pg_catalog.=) $3, false),
                    e.status
             FROM tree t JOIN {schema}.instances i
               ON i.parent_instance_id OPERATOR(pg_catalog.=) t.id
             LEFT JOIN {schema}.executions e
               ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
              AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
             WHERE (SELECT true FROM {schema}.orchestrator_queue q
                    WHERE q.instance_id OPERATOR(pg_catalog.=) i.instance_id
                      AND CASE WHEN pg_catalog.strpos(q.work_item, '\"CancelInstance\"') OPERATOR(pg_catalog.>) 0
                                 OR pg_catalog.strpos(q.work_item, E'\\\\u') OPERATOR(pg_catalog.>) 0
                               THEN q.work_item::pg_catalog.jsonb OPERATOR(pg_catalog.?) 'CancelInstance'
                               ELSE false END
                    LIMIT 1) IS NULL
         )
         SELECT id, parent, inherited FROM tree
         WHERE parent IS NOT NULL AND (status IS NULL OR pg_catalog.lower(status)
             OPERATOR(pg_catalog.=) ANY (ARRAY['running', 'continuedasnew']::pg_catalog.text[]))"
    ))
    .bind(root_instance_id)
    .bind(execute_function_graph::SUBTREE_NAME)
    .bind("1.0.0")
    .fetch_all(&mut *connection)
    .await
    .map_err(|e| format!("Failed to inspect signal recipients: {e}"))?;
    let mut parents = HashMap::with_capacity(children.len());
    for (instance, parent, inherited) in &children {
        parents.insert(instance.as_str(), parent.as_str());
        let scope = root
            .filter(|_| *inherited)
            .and_then(|graph| inherited_signal_scope(graph, root_instance_id, parent, instance));
        if let Some(scope) = scope {
            consider(instance, root, Some(scope));
        } else {
            let (graph, scope) = recorded_signal_graph(connection, schema, instance, false).await?;
            consider(instance, graph.as_ref(), scope.as_deref());
        }
    }

    // An ancestor blocked on a matching descendant would consume its copy
    // at a later wait. Follow only live links and visit each edge at most once.
    let mut blocked = HashSet::new();
    for recipient in &recipients {
        let mut id = recipient.instance.as_str();
        while let Some(parent) = parents.remove(id) {
            blocked.insert(parent);
            id = parent;
        }
    }
    recipients.retain(|r| !blocked.contains(r.instance.as_str()));
    let missed_wait = recipients.is_empty()
        && root.is_some_and(|graph| {
            graph
                .nodes
                .values()
                .any(|node| node.waits_for_signal(signal_name) == Some(true))
        });
    Ok((recipients, missed_wait))
}

pub(crate) struct PendingSubmission {
    transaction: Option<sqlx::Transaction<'static, sqlx::Postgres>>,
    schema: &'static str,
    instance_id: String,
}

impl PendingSubmission {
    pub(crate) fn rollback(mut self) -> Result<(), String> {
        let tx = self.transaction.take().expect("submission transaction");
        get_client_runtime()
            .block_on(tx.rollback())
            .map_err(|error| format!("Failed to release submission reservation: {error}"))
    }

    pub(crate) fn enqueue(mut self, function_name: &str, input: &str) -> Result<(), String> {
        let work_item = serde_json::to_string(&WorkItem::StartOrchestration {
            instance: self.instance_id.clone(),
            orchestration: function_name.to_string(),
            input: input.to_string(),
            version: None,
            parent_instance: None,
            parent_id: None,
            parent_execution_id: None,
            execution_id: duroxide::INITIAL_EXECUTION_ID,
        })
        .map_err(|e| format!("Failed to serialize durable start: {e}"))?;
        let mut tx = self.transaction.take().expect("submission transaction");
        get_client_runtime().block_on(async {
            // This is the same WorkItem and provider function used by
            // Client::start_orchestration, but shares the reservation transaction.
            // Match the provider's millisecond fetch cutoff so a signal sent
            // in this tick cannot be visible before the start.
            let result = sqlx::query(&format!(
                "SELECT {schema}.enqueue_orchestrator_work(
                     $1, $2, pg_catalog.date_trunc('milliseconds', pg_catalog.clock_timestamp()),
                     NULL, NULL, NULL)",
                schema = self.schema,
            ))
            .bind(&self.instance_id)
            .bind(&work_item)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Failed to enqueue durable submission: {e}"));
            match result {
                Ok(_) => tx
                    .commit()
                    .await
                    .map_err(|e| format!("Failed to commit durable submission: {e}")),
                Err(error) => {
                    tx.rollback()
                        .await
                        .map_err(|e| format!("{error}; submission rollback failed: {e}"))?;
                    Err(error)
                }
            }
        })
    }
}

impl Drop for PendingSubmission {
    fn drop(&mut self) {
        if let Some(tx) = self.transaction.take() {
            // SPI errors unwind through this guard. Finish rollback while the
            // backend runtime is polling, rather than leaving it to async Drop.
            if let Err(error) = get_client_runtime().block_on(tx.rollback()) {
                warning!("pg_durable: submission reservation rollback failed: {error}");
            }
        }
    }
}

pub(crate) fn reserve_submission_id(
    instance_id: &str,
    submitted_by: pg_sys::Oid,
) -> Result<Option<PendingSubmission>, String> {
    let origin = crate::origin::backend_origin()?;
    let origin_key = crate::origin::engine_id_for_origin(origin.as_ref(), "");
    let instance_id = crate::origin::engine_id_for_origin(origin.as_ref(), instance_id);
    with_backend_client(|backend, rt| {
        let transaction = rt.block_on(reserve_submission_transaction(
            backend.provider.pool(),
            backend.control.schema,
            &instance_id,
            &origin_key,
            submitted_by.to_u32(),
        ))?;
        Ok(transaction.map(|transaction| PendingSubmission {
            transaction: Some(transaction),
            schema: backend.control.schema,
            instance_id,
        }))
    })
}

/// Admission and accounting cleanup must agree about when a submission's
/// engine ID is free. Dispatch replaces queued work with state atomically.
pub(crate) fn no_engine_work_for_submission(schema: &str) -> String {
    [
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
    .join(" AND ")
}

async fn reserve_submission_transaction(
    pool: &sqlx::PgPool,
    schema: &str,
    instance_id: &str,
    origin: &str,
    submitted_by: u32,
) -> Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>, String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to begin durable submission: {e}"))?;
    let result = async {
        crate::origin::configure_metadata_transaction(&mut tx)
            .await
            .map_err(|e| format!("Failed to configure durable submission: {e}"))?;
        // A workflow that predates the ledger can still own this ID even
        // after its submitting transaction rolled back.
        let no_work = no_engine_work_for_submission(schema);
        sqlx::query_scalar::<_, String>(&format!(
            "INSERT INTO {schema}._submissions (instance_id, origin, submitted_by)
             SELECT submission.instance_id, $2, $3::pg_catalog.int8::pg_catalog.oid
             FROM (VALUES ($1::pg_catalog.text)) AS submission(instance_id)
             WHERE {no_work}
             ON CONFLICT (instance_id) DO NOTHING RETURNING instance_id"
        ))
        .bind(instance_id)
        .bind(origin)
        .bind(i64::from(submitted_by))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| format!("Failed to reserve durable submission: {e}"))
    }
    .await;
    if matches!(&result, Ok(Some(_))) {
        return Ok(Some(tx));
    }
    tx.rollback().await.map_err(|error| {
        format!("Submission reservation rollback failed: {error}; reservation result: {result:?}")
    })?;
    result.map(|_| None)
}

/// Upper bound (milliseconds) on the `transaction_mode => 'new'` `df.start()`
/// statement.
///
/// The caller's transaction is still open while we wait, and it may hold locks
/// the separate session needs (an explicit `LOCK TABLE` on a `df` table, a
/// concurrent DDL, ...). PostgreSQL cannot break that cycle: the separate
/// session waits on a lock, but the caller waits on a socket, which the
/// deadlock detector does not see. Without a bound the caller would hang
/// forever, so cap the statement and surface a plain error instead.
const NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS: u64 = 30_000;

fn format_new_transaction_start_error(sqlstate: Option<&str>, message: &str) -> String {
    let lower = message.to_lowercase();

    match sqlstate {
        Some("55P03") if lower.contains("lock timeout") => format!(
            "pg_durable: transaction_mode => 'new' launch hit lock_timeout after \
             {NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS}ms while waiting on a lock in the \
             loopback session: {message}"
        ),
        Some("57014") if lower.contains("statement timeout") => format!(
            "pg_durable: transaction_mode => 'new' launch hit statement_timeout after \
             {NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS}ms while running df.start() in the \
             loopback session: {message}"
        ),
        _ => format!("df.start() on new transaction failed: {message}"),
    }
}

fn new_transaction_start_error(message: String) -> Box<ErrorReport> {
    Box::new(ErrorReport::new(
        PgSqlErrorCode::ERRCODE_INTERNAL_ERROR,
        message,
        function_name!(),
    ))
}

fn classify_new_transaction_start_error(err: sqlx::Error) -> Box<ErrorReport> {
    let message = err.to_string();
    let database_error = err
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>());
    let sqlstate = database_error.map(|e| e.code());
    let code = if sqlstate == Some("53400") {
        PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED
    } else {
        PgSqlErrorCode::ERRCODE_INTERNAL_ERROR
    };
    let mut report = ErrorReport::new(
        code,
        format_new_transaction_start_error(sqlstate, &message),
        function_name!(),
    );
    if let Some(hint) = database_error.and_then(|e| e.hint()) {
        report = report.set_hint(hint);
    }
    Box::new(report)
}

/// Run `df.start()` on an already-established separate session.
async fn start_on_new_session(
    conn: &mut sqlx::postgres::PgConnection,
    fut: &str,
    label: &Option<String>,
    database: &Option<String>,
) -> Result<String, Box<ErrorReport>> {
    use sqlx::Row;

    // `connect_as_user` marks its connections as workflow-execution sessions
    // (`df.in_workflow='true'`) because it is normally called from the
    // background worker. This is user-initiated work, not workflow execution,
    // so clear the flag: this session must behave exactly as if the caller had
    // run `df.start()` directly, including under the in-workflow guards.
    sqlx::query("SET df.in_workflow = 'false'")
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            new_transaction_start_error(format!(
                "failed to clear df.in_workflow on new-transaction session: {e}"
            ))
        })?;

    // Bound both the lock wait and the statement itself. See
    // NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS for why this is not optional. Two
    // statements because sqlx prepares every query, and the extended protocol
    // rejects multi-statement strings.
    for stmt in [
        format!("SET lock_timeout = {NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS}"),
        format!("SET statement_timeout = {NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS}"),
    ] {
        sqlx::query(&stmt).execute(&mut *conn).await.map_err(|e| {
            new_transaction_start_error(format!(
                "failed to set timeouts on new-transaction session: {e}"
            ))
        })?;
    }

    // Three positional arguments on purpose: this must also resolve on schemas
    // predating `transaction_mode`, where `df.start` takes exactly three. On
    // current schemas it resolves to the four-argument `df.start` and defaults
    // to 'caller', which is what we want — the separate session is already the
    // new transaction, so it must not recurse.
    let row = sqlx::query("SELECT df.start($1, $2, $3) AS id")
        .bind(fut)
        .bind(label)
        .bind(database)
        .fetch_one(&mut *conn)
        .await
        .map_err(classify_new_transaction_start_error)?;

    row.try_get("id").map_err(|e| {
        new_transaction_start_error(format!(
            "df.start() on new transaction returned no instance id: {e}"
        ))
    })
}

/// Start a durable function **in its own transaction**.
///
/// The graph is persisted and enqueued on a *separate* PostgreSQL session, so
/// it commits independently and **survives a rollback of the caller's
/// transaction**. This provides the rollback-survival outcome of an Oracle
/// autonomous transaction for asynchronously started work; unlike an Oracle
/// autonomous routine, the workflow does not complete synchronously and its
/// execution errors do not propagate through this call.
///
/// Mechanism: open a fresh loopback connection authenticated as `user` and run
/// the ordinary `df.start(...)` there. Because sqlx runs each statement in
/// autocommit mode, that inner `df.start` commits in its own transaction the
/// moment it returns — regardless of what the outer caller later does. This is
/// the same "separate backend" technique `pg_background` uses, but it reuses
/// pg_durable's existing graph construction and duroxide enqueue path
/// unchanged.
///
/// Returns the new instance id.
pub fn start_in_new_transaction(
    fut: &str,
    label: Option<&str>,
    database: Option<&str>,
    user: &str,
) -> Result<String, Box<ErrorReport>> {
    use sqlx::Connection;

    let rt = get_client_runtime();

    let fut = fut.to_string();
    let label = label.map(|s| s.to_string());
    let database = database.map(|s| s.to_string());
    let user = user.to_string();
    let origin_database =
        Spi::get_one::<String>("SELECT pg_catalog.current_database()::pg_catalog.text")
            .map_err(|e| {
                new_transaction_start_error(format!("Failed to resolve caller database: {e}"))
            })?
            .ok_or_else(|| {
                new_transaction_start_error("Failed to resolve caller database".into())
            })?;

    rt.block_on(async {
        let mut conn = connect_as_user_for_new_transaction(&user, &origin_database)
            .await
            .map_err(new_transaction_start_error)?;

        let result = start_on_new_session(&mut conn, &fut, &label, &database).await;

        // Close explicitly so the extra backend exits promptly rather than
        // lingering until the server notices a dropped socket.
        if let Err(e) = conn.close().await {
            log!("pg_durable: closing new-transaction start session failed: {e}");
        }

        if let Err(ref e) = result {
            // The inner df.start() runs in autocommit, so a failure before it
            // returned rolled itself back — nothing to clean up. A failure
            // *after* it committed (decoding the returned id) would leave a
            // running instance whose id the caller never learns, so log loudly.
            log!("pg_durable: start in new transaction failed: {e}");
        }

        result
    })
}

/// SQL for the event that ended a failed execution, even if an earlier event
/// is unreadable. The arguments are SQL expressions.
pub(crate) fn failure_event_sql(schema: &str, instance: &str, execution: &str) -> String {
    format!(
        "SELECT h.event_data FROM {schema}.history h
         WHERE h.instance_id OPERATOR(pg_catalog.=) {instance}
           AND h.execution_id OPERATOR(pg_catalog.=) {execution}
           AND h.event_data OPERATOR(pg_catalog.~)
               '\"type\"[[:space:]]*:[[:space:]]*\"OrchestrationFailed\"'
         ORDER BY h.event_id DESC LIMIT 1"
    )
}

/// The df status for that event, or None if it is unreadable. The engine
/// stores a cancellation as Failed too. Only this event tells them apart.
pub(crate) fn failure_status(event: &str) -> Option<&'static str> {
    use duroxide::{AppErrorKind, ErrorDetails, EventKind};

    match serde_json::from_str(event).ok()? {
        EventKind::OrchestrationFailed {
            details:
                ErrorDetails::Application {
                    kind: AppErrorKind::Cancelled { .. },
                    ..
                },
        } => Some("cancelled"),
        EventKind::OrchestrationFailed { .. } => Some("failed"),
        _ => None,
    }
}

pub enum CancelOutcome {
    AlreadyTerminal(String),
    Completed,
    Failed,
    Cancelled,
}

/// How long (in milliseconds) `df.cancel()` and `df.signal()` wait for the
/// engine's queue before they fail without queuing anything.
///
/// Both keep the caller's `df.instances` row locked meanwhile. If the session
/// that locked the queue then needs that row, for example to delete it,
/// PostgreSQL cannot see the deadlock, for the reason given at
/// NEW_TRANSACTION_START_STATEMENT_TIMEOUT_MS. A cancellation's row lock also
/// blocks the worker's own status write.
const LOCKED_ENQUEUE_TIMEOUT_MS: u64 = 30_000;

/// Sets the enqueue's limits. They replace the short ones of the check before
/// it, because the enqueue may have to wait, for example while another session
/// builds an index on the queue. The search for a signal's recipients has the
/// same limits: it also runs while the caller's row is locked.
async fn allow_enqueue_wait(connection: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(&format!(
        "SET LOCAL lock_timeout = {LOCKED_ENQUEUE_TIMEOUT_MS};
         SET LOCAL statement_timeout = {LOCKED_ENQUEUE_TIMEOUT_MS}"
    ))
    .execute(connection)
    .await?;
    Ok(())
}

/// Returns the current execution's status, whether any work is queued and
/// whether the engine has the instance. The first dispatch replaces queued work
/// with engine state, so read them in one snapshot. Locks a materialized
/// execution against its final acknowledgement until the transaction ends.
/// Leaves the enqueue's longer limits in place.
async fn lock_engine_state(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    instance: &str,
) -> Result<(Option<String>, bool, bool), sqlx::Error> {
    crate::origin::configure_metadata_transaction(connection).await?;
    let state = sqlx::query_as(&format!(
        "SELECT
         (SELECT e.status
          FROM {schema}.instances i JOIN {schema}.executions e
            ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
           AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
          WHERE i.instance_id OPERATOR(pg_catalog.=) $1
          FOR UPDATE OF i, e),
         EXISTS (SELECT FROM {schema}.orchestrator_queue q
                 WHERE q.instance_id OPERATOR(pg_catalog.=) $1),
         EXISTS (SELECT FROM {schema}.instances i
                 WHERE i.instance_id OPERATOR(pg_catalog.=) $1)"
    ))
    .bind(instance)
    .fetch_one(&mut *connection)
    .await?;
    allow_enqueue_wait(connection).await?;
    Ok(state)
}

/// Tells a cancelled execution from one that failed. Unless the event that ended
/// it shows a cancellation, trust the engine's Failed status.
async fn failed_outcome(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    instance: &str,
) -> Result<CancelOutcome, sqlx::Error> {
    // Nothing is left to enqueue, so return to the check's short limits.
    crate::origin::configure_metadata_transaction(connection).await?;
    let event: Option<String> = sqlx::query_scalar(&format!(
        "SELECT ({}) FROM {schema}.instances i WHERE i.instance_id OPERATOR(pg_catalog.=) $1",
        failure_event_sql(schema, "i.instance_id", "i.current_execution_id")
    ))
    .bind(instance)
    .fetch_one(connection)
    .await?;
    Ok(match event.as_deref().and_then(failure_status) {
        Some("cancelled") => CancelOutcome::Cancelled,
        _ => CancelOutcome::Failed,
    })
}

/// Prepare the client before locking the local row. A terminal status
/// observed under that lock wins even if the row was active at first.
pub fn cancel_durable_function(
    instance_id: &str,
    reason: &str,
    lock_and_check: impl FnOnce() -> Option<String>,
) -> Result<CancelOutcome, String> {
    let inst_id = crate::origin::backend_engine_id(instance_id)?;
    let work_item = serde_json::to_string(&WorkItem::CancelInstance {
        instance: inst_id.clone(),
        reason: reason.to_string(),
    })
    .map_err(|e| format!("Cannot serialize cancellation: {e}"))?;

    with_backend_client(|backend, rt| {
        if let Some(status) = lock_and_check() {
            return Ok(CancelOutcome::AlreadyTerminal(status));
        }
        rt.block_on(async {
            let schema = backend.control.schema;
            // Limit only the wait for a connection. SQLx cannot roll back a
            // `BEGIN` dropped before its reply, so the connection would return
            // to the pool with a transaction open.
            let mut connection =
                tokio::time::timeout(CONTROL_LOOKUP_TIMEOUT, backend.provider.pool().acquire())
                    .await
                    .map_err(|_| "Cancellation connection timed out".to_string())?
                    .map_err(|e| format!("Cannot start cancellation: {e}"))?;
            let mut tx = connection
                .begin()
                .await
                .map_err(|e| format!("Cannot start cancellation: {e}"))?;
            let result = async {
                let (status, queued, known) = lock_engine_state(&mut tx, schema, &inst_id).await?;
                match status.as_deref() {
                    Some("Completed") => return Ok(CancelOutcome::Completed),
                    // An earlier cancellation can commit in the engine while
                    // the local transaction rolls back.
                    Some("Failed") => return failed_outcome(&mut tx, schema, &inst_id).await,
                    // Only the stale local row is left to cancel.
                    None if !queued && !known => return Ok(CancelOutcome::Cancelled),
                    None if !queued => return Err(sqlx::Error::RowNotFound),
                    _ => {}
                }
                // Same provider call as Client::cancel_instance, in the locking transaction.
                sqlx::query(&format!(
                    "SELECT {schema}.enqueue_orchestrator_work(
                         $1, $2, pg_catalog.clock_timestamp(), NULL, NULL, NULL)"
                ))
                .bind(&inst_id)
                .bind(&work_item)
                .execute(&mut *tx)
                .await?;
                Ok::<_, sqlx::Error>(CancelOutcome::Cancelled)
            }
            .await;
            match result {
                Ok(outcome) => {
                    tx.commit()
                        .await
                        .map_err(|e| format!("Cannot commit cancellation: {e}"))?;
                    Ok(outcome)
                }
                Err(error) => {
                    tx.rollback()
                        .await
                        .map_err(|e| format!("{error}; cancellation rollback failed: {e}"))?;
                    Err(error.to_string())
                }
            }
        })
    })
}

/// Returns whether the workflow can still receive a signal. If its instance
/// exists, protects it from deletion until the transaction ends. `KEY SHARE`
/// lets acknowledgements proceed.
///
/// Finished executions are filtered out before locking because retention can
/// hold their rows for as long as it takes to delete a large history. Leaves
/// the enqueue's longer limits in place.
async fn lock_unfinished_instance(
    connection: &mut sqlx::PgConnection,
    schema: &str,
    instance: &str,
) -> Result<bool, sqlx::Error> {
    crate::origin::configure_metadata_transaction(connection).await?;
    // Until its first acknowledgement, a workflow exists only as a queued start.
    let unfinished = sqlx::query_scalar(&format!(
        "SELECT COALESCE(
             (SELECT true
              FROM {schema}.instances i JOIN {schema}.executions e
                ON e.instance_id OPERATOR(pg_catalog.=) i.instance_id
               AND e.execution_id OPERATOR(pg_catalog.=) i.current_execution_id
              WHERE i.instance_id OPERATOR(pg_catalog.=) $1
                AND e.status OPERATOR(pg_catalog.<>) ALL (
                    ARRAY['Completed', 'Failed']::pg_catalog.text[])
              FOR KEY SHARE OF i),
             EXISTS (SELECT FROM {schema}.orchestrator_queue q
                     WHERE q.instance_id OPERATOR(pg_catalog.=) $1
                       AND pg_catalog.starts_with(q.work_item, '{{\"StartOrchestration\":')))"
    ))
    .bind(instance)
    .fetch_one(&mut *connection)
    .await?;
    allow_enqueue_wait(connection).await?;
    Ok(unfinished)
}

const SIGNAL_BATCH_BYTES: usize = 1024 * 1024;

async fn enqueue_signal_batch(
    connection: &mut sqlx::PgConnection,
    statement: &str,
    ids: &[&str],
    items: &[String],
) -> Result<(), String> {
    sqlx::query(statement)
        .bind(ids)
        .bind(items)
        .execute(connection)
        .await
        .map_err(|e| format!("Failed to enqueue signal: {e}"))?;
    Ok(())
}

/// Queue a signal for `recipients`, unless their root workflow has finished.
/// Returns whether it was accepted.
async fn enqueue_signal(
    pool: &sqlx::PgPool,
    schema: &str,
    root: &str,
    recipients: &[SignalRecipient],
    name: &str,
    data: &str,
    batch_bytes: usize,
) -> Result<bool, String> {
    // Keep each statement bounded, but give the entire broadcast one
    // visibility timestamp and one commit.
    let statement = format!(
        "SELECT {schema}.enqueue_orchestrator_work(
             instance_id, work_item, pg_catalog.date_trunc('milliseconds', pg_catalog.transaction_timestamp()),
             NULL, NULL, NULL)
         FROM ROWS FROM (pg_catalog.unnest($1::pg_catalog.text[]),
                         pg_catalog.unnest($2::pg_catalog.text[])) AS messages(instance_id, work_item)"
    );
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to begin signal broadcast: {e}"))?;
    let result = async {
        let unfinished = lock_unfinished_instance(&mut tx, schema, root)
            .await
            .map_err(|e| format!("Failed to check signal target: {e}"))?;
        if !unfinished {
            return Ok(false);
        }
        let mut ids = Vec::new();
        let mut items = Vec::new();
        let mut remaining = batch_bytes;
        for SignalRecipient { instance, delivery } in recipients {
            // Before admission there is no recorded delivery mode yet.
            for kind in [SignalDelivery::Positional, SignalDelivery::Queued] {
                if delivery.is_some_and(|mode| mode != kind) {
                    continue;
                }
                let item = match kind {
                    SignalDelivery::Positional => WorkItem::ExternalRaised {
                        instance: instance.clone(),
                        name: name.to_owned(),
                        data: data.to_owned(),
                    },
                    SignalDelivery::Queued => WorkItem::QueueMessage {
                        instance: instance.clone(),
                        name: name.to_owned(),
                        data: data.to_owned(),
                    },
                };
                let item =
                    serde_json::to_string(&item).map_err(|e| format!("Invalid signal: {e}"))?;
                // Each bound array element has a four-byte length prefix.
                let cost = instance.len() + item.len() + 2 * size_of::<i32>();
                if cost > remaining && !items.is_empty() {
                    enqueue_signal_batch(&mut tx, &statement, &ids, &items).await?;
                    ids.clear();
                    items.clear();
                    remaining = batch_bytes;
                }
                ids.push(instance.as_str());
                items.push(item);
                remaining = remaining.saturating_sub(cost);
            }
        }
        enqueue_signal_batch(&mut tx, &statement, &ids, &items).await?;
        Ok(true)
    }
    .await;
    match result {
        Ok(accepted) => {
            tx.commit()
                .await
                .map_err(|e| format!("Failed to commit signal broadcast: {e}"))?;
            Ok(accepted)
        }
        Err(error) => {
            tx.rollback()
                .await
                .map_err(|e| format!("{error}; signal rollback failed: {e}"))?;
            Err(error)
        }
    }
}

/// Raise an external event (signal) to a running orchestration. Returns false
/// without sending anything if the engine has finished or removed it.
pub fn raise_external_event(
    instance_id: &str,
    event_name: &str,
    data: &str,
) -> Result<bool, String> {
    let inst_id = crate::origin::backend_engine_id(instance_id)?;

    let missed_wait = with_backend_client(|backend, rt| {
        rt.block_on(async {
            let pool = backend.provider.pool();
            let schema = backend.control.schema;
            // The caller's row is locked already, so this wait needs a limit too.
            let mut lookup = pool
                .begin()
                .await
                .map_err(|e| format!("Failed to begin signal lookup: {e}"))?;
            let found = async {
                allow_enqueue_wait(&mut lookup)
                    .await
                    .map_err(|e| format!("Failed to limit signal lookup: {e}"))?;
                signal_recipients(&mut lookup, schema, &inst_id, event_name).await
            }
            .await;
            let ended = lookup.rollback().await;
            let (recipients, missed_wait) = found?;
            ended.map_err(|e| format!("Failed to end signal lookup: {e}"))?;
            let accepted = enqueue_signal(
                pool,
                schema,
                &inst_id,
                &recipients,
                event_name,
                data,
                SIGNAL_BATCH_BYTES,
            )
            .await?;
            Ok(accepted.then_some(missed_wait))
        })
    })?;
    let Some(missed_wait) = missed_wait else {
        return Ok(false);
    };
    if missed_wait {
        warning!(
            "pg_durable: no active recipient for signal {event_name:?} on instance {instance_id}"
        );
    }
    Ok(true)
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;
    use crate::types::worker_provider_config;

    fn isolated_provider(schema: &str) -> (duroxide_pg::PostgresProvider, sqlx::PgConnection) {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        let rt = get_client_runtime();
        let mut url = url::Url::parse(&postgres_connection_string()).unwrap();
        url.set_username(&admin).unwrap();
        url.set_path(&database);
        let provider = rt
            .block_on(duroxide_pg::PostgresProvider::new_with_config(
                worker_provider_config(url.as_str(), schema),
            ))
            .unwrap();
        let caller = rt.block_on(crate::origin::metadata_test_connection(&admin, &database));
        (provider, caller)
    }

    #[pg_test]
    fn signal_routing_reads_one_snapshot_for_a_wide_join() {
        const SCHEMA: &str = "signal_tree_test";
        let (provider, mut caller) = isolated_provider(SCHEMA);
        let pool = provider.pool();
        // A balanced JOIN tree with 64 parked leaves, half waiting for "go".
        let mut ids = vec!["feedface".to_owned()];
        let mut nodes = serde_json::Map::new();
        for n in 1..128 {
            let node_id = format!("{n:08x}");
            if n > 1 {
                ids.push(format!("{}::1::{node_id}", ids[n / 2 - 1]));
            }
            let node = if n < 64 {
                serde_json::json!({
                    "id": node_id, "node_type": "JOIN", "submitted_by": "reader",
                    "left_node": format!("{:08x}", 2 * n), "right_node": format!("{:08x}", 2 * n + 1)
                })
            } else {
                let name = if n % 2 == 0 { "go" } else { "other" };
                serde_json::json!({
                    "id": node_id, "node_type": "SIGNAL", "submitted_by": "reader",
                    "query": serde_json::json!({"signal_name": name}).to_string()
                })
            };
            nodes.insert(node_id, node);
        }
        let graph = serde_json::json!({
            "instance_id": ids[0], "root_node_id": "00000001", "nodes": nodes,
            "signal_delivery": "queued"
        });
        get_client_runtime().block_on(async {
            sqlx::query(
                "INSERT INTO signal_tree_test.instances(instance_id, parent_instance_id,
                     orchestration_name, orchestration_version, created_at, updated_at)
                 SELECT id, ($1::text[])[(n/2)::int], CASE WHEN n = 1 THEN $2 ELSE $3 END,
                        '1.0.0', now(), now() FROM unnest($1::text[]) WITH ORDINALITY t(id, n)",
            )
            .bind(&ids)
            .bind(execute_function_graph::NAME)
            .bind(execute_function_graph::SUBTREE_NAME)
            .execute(pool).await.unwrap();
            sqlx::query(
                "INSERT INTO signal_tree_test.history(instance_id, execution_id, event_id,
                     event_type, event_data, created_at)
                 SELECT instance_id, 1, 1, 'Event', json_build_object(
                     'type', 'OrchestrationStarted', 'name', orchestration_name, 'version', '1.0.0',
                     'input', CASE WHEN parent_instance_id IS NULL
                         THEN json_build_object('instance_id', instance_id, 'origin_xid', '123')::text
                         ELSE json_build_object('node_id', right(instance_id, 8), 'graph', $1::text)::text
                     END
                 )::text, now() FROM signal_tree_test.instances",
            )
            .bind(graph.to_string())
            .execute(pool).await.unwrap();
            sqlx::query(
                "INSERT INTO signal_tree_test.history(instance_id, execution_id, event_id,
                     event_type, event_data, created_at)
                 VALUES ($1, 1, 2, 'Event', json_build_object('type', 'ActivityScheduled',
                             'name', $2::text, 'input', '{}')::text, now()),
                        ($1, 1, 3, 'Event', json_build_object('type', 'ActivityCompleted',
                             'source_event_id', 2, 'result', $3::text)::text, now())",
            )
            .bind(&ids[0])
            .bind(load_function_graph::TRANSACTION_AWARE_NAME)
            .bind(serde_json::to_string(&load_function_graph::TransactionGraphProbe::Ready { graph: graph.to_string() }).unwrap())
            .execute(pool).await.unwrap();
            sqlx::query(
                "INSERT INTO signal_tree_test.history(instance_id, execution_id, event_id,
                     event_type, event_data, created_at)
                 SELECT $1, 1, n, 'Event', json_build_object('type', 'ExternalEventPersistent',
                        'name', 'other', 'data', n::text)::text, now() FROM generate_series(4, 2048) n",
            )
            .bind(&ids[0])
            .execute(pool).await.unwrap();
            // PostgreSQL cannot read a field from an event with an escaped NUL.
            // This one follows the graph load here and precedes it further down.
            sqlx::query("UPDATE signal_tree_test.history SET event_data = $2 WHERE instance_id = $1 AND event_id = 4")
                .bind(&ids[0]).bind(r#"{"type":"ActivityFailed","details":"a\u0000b"}"#)
                .execute(pool).await.unwrap();
            // Count start and history projections separately, not wall-clock time.
            sqlx::raw_sql(
                "INSERT INTO signal_tree_test.executions(instance_id, execution_id, status, started_at)
                 SELECT instance_id, 1, 'Running', now() FROM signal_tree_test.instances;
                 ALTER TABLE signal_tree_test.history RENAME TO events;
                 CREATE SEQUENCE signal_tree_test.reads;
                 CREATE SEQUENCE signal_tree_test.inspected;
                 CREATE VIEW signal_tree_test.history AS
                 SELECT instance_id, execution_id, event_id,
                        CASE WHEN (CASE WHEN event_id = 1 THEN nextval('signal_tree_test.reads')
                                        ELSE nextval('signal_tree_test.inspected') END) > 0
                             THEN event_data END AS event_data
                 FROM signal_tree_test.events;",
            ).execute(pool).await.unwrap();
            let (routes, missed_wait) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "go").await.unwrap();
            assert!(!missed_wait);
            let reads: i64 = sqlx::query_scalar("SELECT last_value FROM signal_tree_test.reads")
                .fetch_one(pool).await.unwrap();
            assert_eq!(reads, 1);
            let inspected: i64 = sqlx::query_scalar("SELECT last_value FROM signal_tree_test.inspected")
                .fetch_one(pool).await.unwrap();
            assert!((2..=2 * GRAPH_LOAD_PREFIX).contains(&inspected), "inspected {inspected} events");
            assert_eq!(routes.len(), 32);
            for id in ids[63..].iter().step_by(2) {
                assert!(routes.iter().any(|r| &r.instance == id && r.delivery == Some(SignalDelivery::Queued)));
            }

            // An unfamiliar child must use its own record, or receive both
            // kinds when that record is missing, even for an unrelated name.
            sqlx::query("UPDATE signal_tree_test.instances SET orchestration_version = '2.0.0'
                         WHERE instance_id = $1")
                .bind(&ids[64]).execute(pool).await.unwrap();
            let (routes, _) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "go").await.unwrap();
            assert_eq!(routes.len(), 32);
            let reads: i64 = sqlx::query_scalar("SELECT last_value FROM signal_tree_test.reads")
                .fetch_one(pool).await.unwrap();
            assert_eq!(reads, 3, "second send should read only the root and the unfamiliar child");
            let (routes, missed_wait) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "unused").await.unwrap();
            assert!(routes.is_empty() && !missed_wait);
            sqlx::query("DELETE FROM signal_tree_test.events WHERE instance_id = $1")
                .bind(&ids[64]).execute(pool).await.unwrap();
            let (routes, _) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "go").await.unwrap();
            assert!(routes.iter().any(|r| r.instance == ids[64] && r.delivery.is_none()));

            // Neither a backlog of future timers nor a signal named
            // CancelInstance should hide this child or its descendants.
            sqlx::query(
                "INSERT INTO signal_tree_test.orchestrator_queue(instance_id, work_item, visible_at, created_at)
                 SELECT $1, jsonb_build_object('TimerFired', jsonb_build_object(
                     'instance', $1::text, 'execution_id', n, 'id', 2, 'fire_at_ms', 4102444800000
                 ))::text, to_timestamp(4102444800), now() FROM generate_series(1, 4096) n
                 UNION ALL SELECT $1, $2, now(), now()",
            )
            .bind(&ids[1])
            .bind(serde_json::to_string(&WorkItem::QueueMessage {
                instance: ids[1].clone(), name: "CancelInstance".into(), data: "{}".into(),
            }).unwrap())
            .execute(pool).await.unwrap();
            let (routes, _) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "go").await.unwrap();
            assert!(routes.iter().any(|r| r.instance == ids[63]));

            // A delayed cancellation still excludes the entire subtree,
            // including unknown descendants, even when the tag is escaped.
            sqlx::query(
                "INSERT INTO signal_tree_test.orchestrator_queue(instance_id, work_item, visible_at, created_at)
                 VALUES ($1, $2, now() + interval '1 hour', now())",
            )
            .bind(&ids[1])
            .bind(serde_json::to_string(&WorkItem::CancelInstance {
                instance: ids[1].clone(), reason: "lost race".into(),
            }).unwrap().replace("CancelInstance", r"Cancel\u0049nstance"))
            .execute(pool).await.unwrap();
            let (routes, _) = signal_recipients(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], "go").await.unwrap();
            assert_eq!(routes.len(), 16);
            assert!(routes.iter().all(|r| r.instance.starts_with(&ids[2])));

            // Interleaved arrivals can push the completion past the usual prefix.
            sqlx::query(
                "UPDATE signal_tree_test.events e SET event_data = other.event_data
                 FROM signal_tree_test.events other
                 WHERE e.instance_id = $1 AND other.instance_id = $1
                   AND e.event_id IN (3, $2) AND other.event_id IN (3, $2)
                   AND e.event_id <> other.event_id",
            )
            .bind(&ids[0]).bind(GRAPH_LOAD_PREFIX + 1).execute(pool).await.unwrap();
            let (loaded, _) = recorded_signal_graph(&mut *pool.acquire().await.unwrap(), SCHEMA, &ids[0], true).await.unwrap();
            assert_eq!(loaded.unwrap().signal_delivery, SignalDelivery::Queued);
            sqlx::query("DROP SCHEMA signal_tree_test CASCADE")
                .execute(&mut caller).await.unwrap();
            pool.close().await;
            caller.close().await.unwrap();
        });
    }

    #[pg_test]
    fn signal_batch_is_atomic_and_visible_with_its_start() {
        const SCHEMA: &str = "signal_batch_test";
        let rt = get_client_runtime();
        let (provider, mut caller) = isolated_provider(SCHEMA);
        let pool = provider.pool();
        PendingSubmission {
            transaction: Some(rt.block_on(pool.begin()).unwrap()),
            schema: SCHEMA,
            instance_id: "root".into(),
        }
        .enqueue("signal-test", "start")
        .unwrap();

        rt.block_on(async {
            // Force separate statements and reject the final child copy.
            sqlx::query(
                "ALTER TABLE signal_batch_test.orchestrator_queue ADD CONSTRAINT reject_child_queue
                 CHECK (instance_id <> 'child' OR NOT (work_item::jsonb ? 'QueueMessage'))",
            )
            .execute(pool)
            .await
            .unwrap();
            let recipients = [
                SignalRecipient { instance: "root".into(), delivery: None },
                SignalRecipient { instance: "legacy".into(), delivery: Some(SignalDelivery::Positional) },
                SignalRecipient { instance: "child".into(), delivery: Some(SignalDelivery::Queued) },
            ];
            let error = enqueue_signal(pool, SCHEMA, "root", &recipients, "go", "failed", 100)
                .await
                .unwrap_err();
            assert!(error.contains("reject_child_queue"), "{error}");
            let remaining: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM signal_batch_test.orchestrator_queue",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(remaining, 1);

            let cutoff: i64 = sqlx::query_scalar(
                "SELECT floor(extract(epoch FROM visible_at) * 1000)::bigint
                 FROM signal_batch_test.orchestrator_queue",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            sqlx::query("ALTER TABLE signal_batch_test.orchestrator_queue DROP CONSTRAINT reject_child_queue")
                .execute(pool)
                .await
                .unwrap();
            enqueue_signal(pool, SCHEMA, "root", &recipients, "go", "sent", SIGNAL_BATCH_BYTES)
                .await
                .unwrap();
            let kinds: Vec<(String, String)> = sqlx::query_as(
                "SELECT instance_id, jsonb_object_keys(work_item::jsonb)
                 FROM signal_batch_test.orchestrator_queue WHERE instance_id <> 'root' ORDER BY instance_id",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            assert_eq!(kinds, [
                ("child".into(), "QueueMessage".into()),
                ("legacy".into(), "ExternalRaised".into()),
            ]);
            // Put the unadmitted root's two events at the exact start cutoff
            // without relying on the client finishing in that millisecond.
            sqlx::query(
                "UPDATE signal_batch_test.orchestrator_queue SET visible_at = to_timestamp($1::bigint / 1000.0)
                 WHERE instance_id = 'root' AND NOT (work_item::jsonb ? 'StartOrchestration')",
            )
            .bind(cutoff)
            .execute(pool)
            .await
            .unwrap();
            let messages: serde_json::Value = sqlx::query_scalar(
                "SELECT out_messages FROM signal_batch_test.fetch_orchestration_item($1, 30000)",
            )
            .bind(cutoff)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(messages[0]["StartOrchestration"]["input"], "start");
            assert_eq!(messages[1]["ExternalRaised"]["data"], "sent");
            assert_eq!(messages[2]["QueueMessage"]["data"], "sent");
            sqlx::query("DROP SCHEMA signal_batch_test CASCADE")
                .execute(&mut caller)
                .await
                .unwrap();
            pool.close().await;
            caller.close().await.unwrap();
        });
    }

    #[pg_test]
    fn signals_reach_only_unfinished_workflows() {
        const SCHEMA: &str = "signal_target_test";
        let rt = get_client_runtime();
        let (provider, mut caller) = isolated_provider(SCHEMA);
        let pool = provider.pool();
        PendingSubmission {
            transaction: Some(rt.block_on(pool.begin()).unwrap()),
            schema: SCHEMA,
            instance_id: "Queued".into(),
        }
        .enqueue("signal-test", "start")
        .unwrap();

        rt.block_on(async {
            // Every instance has restarted once, and only the current execution
            // counts. Losing timers can outlive both a workflow and its record.
            sqlx::raw_sql(
                "INSERT INTO signal_target_test.instances
                     (instance_id, orchestration_name, current_execution_id, created_at, updated_at)
                 SELECT id, 'signal-test', 2, now(), now()
                 FROM unnest(ARRAY['Running', 'ContinuedAsNew', 'Completed', 'Failed']) AS t(id);
                 INSERT INTO signal_target_test.executions (instance_id, execution_id, status, started_at)
                 SELECT instance_id, n, CASE n WHEN 1 THEN 'ContinuedAsNew' ELSE instance_id END, now()
                 FROM signal_target_test.instances, generate_series(1, 2) AS n;
                 INSERT INTO signal_target_test.orchestrator_queue
                     (instance_id, work_item, visible_at, created_at)
                 SELECT id, '{\"TimerFired\":{}}', now() + interval '1 day', now()
                 FROM unnest(ARRAY['Completed', 'Removed']) AS t(id);",
            )
            .execute(pool)
            .await
            .unwrap();

            // A deletion in progress must not make a refusal wait for its lock.
            let mut deletion = caller.begin().await.unwrap();
            sqlx::query("SELECT FROM signal_target_test.instances WHERE instance_id = ANY($1) FOR UPDATE")
                .bind(&["Completed", "Failed"][..])
                .execute(&mut *deletion)
                .await
                .unwrap();
            for (instance, accepted) in [
                ("Queued", true),
                ("Running", true),
                ("ContinuedAsNew", true),
                ("Completed", false),
                ("Failed", false),
                ("Removed", false),
            ] {
                let recipients = [SignalRecipient {
                    instance: instance.into(),
                    delivery: Some(SignalDelivery::Positional),
                }];
                let queued = enqueue_signal(pool, SCHEMA, instance, &recipients, "go", "{}", SIGNAL_BATCH_BYTES).await;
                assert_eq!(queued, Ok(accepted), "{instance}");
            }
            // Finishing matters even if nothing could have received the signal.
            let queued = enqueue_signal(pool, SCHEMA, "Completed", &[], "go", "{}", SIGNAL_BATCH_BYTES).await;
            assert_eq!(queued, Ok(false));
            deletion.rollback().await.unwrap();
            let signalled: Vec<String> = sqlx::query_scalar(
                "SELECT instance_id FROM signal_target_test.orchestrator_queue
                 WHERE work_item::jsonb ? 'ExternalRaised' ORDER BY id",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            assert_eq!(signalled, ["Queued", "Running", "ContinuedAsNew"]);

            // Until the signal commits, the instance cannot be deleted but its
            // worker can still acknowledge a turn.
            let mut signal = pool.begin().await.unwrap();
            assert!(lock_unfinished_instance(&mut signal, SCHEMA, "Running").await.unwrap());
            let limits: (String, String) = sqlx::query_as(
                "SELECT current_setting('lock_timeout'), current_setting('statement_timeout')",
            )
            .fetch_one(&mut *signal)
            .await
            .unwrap();
            assert_eq!(limits, ("30s".into(), "30s".into()), "the enqueue can wait longer");
            let deletable: Option<String> = sqlx::query_scalar(
                "SELECT instance_id FROM signal_target_test.instances
                 WHERE instance_id = 'Running' FOR UPDATE SKIP LOCKED",
            )
            .fetch_optional(&mut caller)
            .await
            .unwrap();
            assert_eq!(deletable, None);
            sqlx::raw_sql(
                "SET lock_timeout = '1s';
                 UPDATE signal_target_test.instances SET updated_at = now() WHERE instance_id = 'Running';
                 RESET lock_timeout",
            )
            .execute(&mut caller)
            .await
            .unwrap();
            signal.rollback().await.unwrap();

            sqlx::query("DROP SCHEMA signal_target_test CASCADE")
                .execute(&mut caller)
                .await
                .unwrap();
            pool.close().await;
            caller.close().await.unwrap();
        });
    }

    #[pg_test]
    fn rolled_back_submission_id_is_retried() {
        const SCHEMA: &str = "quota_reservation_test";
        const ROLLED_BACK: &str = "c4270001";
        const LOCAL_COLLISION: &str = "c4270002";
        const AVAILABLE: &str = "c4270003";
        const LEGACY_ROOT: &str = "c4270005";
        const LEGACY_QUEUE: &str = "c4270006";
        let owner = unsafe { pg_sys::GetUserId().to_u32() };
        let rt = get_client_runtime();
        let (provider, mut caller) = isolated_provider(SCHEMA);
        let pool = provider.pool();
        rt.block_on(
            sqlx::query(
                "CREATE TABLE quota_reservation_test._submissions (
                instance_id text PRIMARY KEY, origin text NOT NULL, submitted_by oid NOT NULL)",
            )
            .execute(pool),
        )
        .unwrap();
        let insert = "INSERT INTO df.instances (id,root_node,submitted_by)
                      VALUES ($1,$1,$2::bigint::oid::regrole)
                      ON CONFLICT (id) DO NOTHING RETURNING id";
        let mut caller_tx = rt.block_on(caller.begin()).unwrap();
        rt.block_on(
            sqlx::query(insert)
                .bind(ROLLED_BACK)
                .bind(i64::from(owner))
                .execute(&mut *caller_tx),
        )
        .unwrap();
        let transaction = rt
            .block_on(reserve_submission_transaction(
                pool,
                SCHEMA,
                ROLLED_BACK,
                "",
                owner,
            ))
            .unwrap()
            .unwrap();
        PendingSubmission {
            transaction: Some(transaction),
            schema: SCHEMA,
            instance_id: ROLLED_BACK.into(),
        }
        .enqueue("quota-test", "original")
        .unwrap();
        rt.block_on(caller_tx.rollback()).unwrap();
        let original: String = rt.block_on(sqlx::query_scalar(
            "SELECT work_item FROM quota_reservation_test.orchestrator_queue WHERE instance_id = $1",
        ).bind(ROLLED_BACK).fetch_one(pool)).unwrap();

        let mut caller_tx = rt.block_on(caller.begin()).unwrap();
        rt.block_on(
            sqlx::query(insert)
                .bind(LOCAL_COLLISION)
                .bind(i64::from(owner))
                .execute(&mut *caller_tx),
        )
        .unwrap();
        rt.block_on(
            sqlx::query(
                "INSERT INTO quota_reservation_test.instances(instance_id,orchestration_name,created_at,updated_at)
                 VALUES ($1,'legacy',now(),now())",
            ).bind(LEGACY_ROOT).execute(pool),
        ).unwrap();
        rt.block_on(
            sqlx::query(
                "INSERT INTO quota_reservation_test.orchestrator_queue(instance_id,work_item,created_at,visible_at)
                 VALUES ($1,'{}',now(),now())",
            ).bind(LEGACY_QUEUE).execute(pool),
        ).unwrap();
        let draws = [
            ROLLED_BACK,
            LOCAL_COLLISION,
            LEGACY_ROOT,
            LEGACY_QUEUE,
            AVAILABLE,
        ];
        let mut candidates = draws.into_iter();
        let mut reservation = None;
        let mut attempted = Vec::new();
        let id = crate::dsl::pick_id_with_retry(
            || candidates.next().expect("bounded candidates").to_string(),
            |candidate| {
                attempted.push(candidate.to_string());
                let Some(transaction) = rt.block_on(reserve_submission_transaction(
                    pool, SCHEMA, candidate, "", owner,
                ))?
                else {
                    return Ok(false);
                };
                let pending = PendingSubmission {
                    transaction: Some(transaction),
                    schema: SCHEMA,
                    instance_id: candidate.into(),
                };
                let claimed: Option<String> = rt
                    .block_on(
                        sqlx::query_scalar(insert)
                            .bind(candidate)
                            .bind(i64::from(owner))
                            .fetch_optional(&mut *caller_tx),
                    )
                    .map_err(|error| error.to_string())?;
                if claimed.is_some() {
                    reservation = Some(pending);
                    Ok(true)
                } else {
                    pending.rollback()?;
                    Ok(false)
                }
            },
            draws.len(),
        )
        .unwrap();
        assert_eq!(id, AVAILABLE);
        assert_eq!(attempted, draws);
        reservation
            .unwrap()
            .enqueue("quota-test", "replacement")
            .unwrap();
        rt.block_on(caller_tx.rollback()).unwrap();

        let transaction = rt
            .block_on(reserve_submission_transaction(
                pool, SCHEMA, "c4270004", "", owner,
            ))
            .unwrap()
            .unwrap();
        drop(PendingSubmission {
            transaction: Some(transaction),
            schema: SCHEMA,
            instance_id: "c4270004".into(),
        });
        rt.block_on(async {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT instance_id FROM quota_reservation_test._submissions ORDER BY instance_id",
            ).fetch_all(pool).await.unwrap();
            assert_eq!(ids, [ROLLED_BACK, AVAILABLE]);
            let unchanged: String = sqlx::query_scalar(
                "SELECT work_item FROM quota_reservation_test.orchestrator_queue WHERE instance_id = $1",
            ).bind(ROLLED_BACK).fetch_one(pool).await.unwrap();
            assert_eq!(unchanged, original);
            let queue_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM quota_reservation_test.orchestrator_queue",
            ).fetch_one(pool).await.unwrap();
            assert_eq!(queue_count, 3);
            let local_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM df.instances WHERE id = ANY($1)",
            ).bind(&[ROLLED_BACK, LOCAL_COLLISION, AVAILABLE]).fetch_one(&mut caller).await.unwrap();
            assert_eq!(local_count, 0);
            sqlx::query("DROP SCHEMA quota_reservation_test CASCADE").execute(&mut caller).await.unwrap();
            pool.close().await;
            caller.close().await.unwrap();
        });
    }

    #[pg_test]
    fn cancellation_can_wait_longer_after_the_engine_check() {
        let admin = Spi::get_one::<String>("SELECT current_user::text")
            .unwrap()
            .unwrap();
        let database = Spi::get_one::<String>("SELECT current_database()::text")
            .unwrap()
            .unwrap();
        get_client_runtime().block_on(async {
            let mut connection = crate::origin::metadata_test_connection(&admin, &database).await;
            let mut tx = connection.begin().await.unwrap();
            // The rollback below removes this schema.
            sqlx::raw_sql(
                "CREATE SCHEMA cancel_check_test;
                 CREATE TABLE cancel_check_test.instances AS
                     SELECT 'a' AS instance_id, 1 AS current_execution_id;
                 CREATE TABLE cancel_check_test.executions AS
                     SELECT 'a' AS instance_id, 1 AS execution_id, 'Running' AS status;
                 CREATE TABLE cancel_check_test.orchestrator_queue (instance_id text);",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            let state = lock_engine_state(&mut tx, "cancel_check_test", "a")
                .await
                .unwrap();
            assert_eq!(state, (Some("Running".into()), false, true));
            let limits: (String, String) = sqlx::query_as(
                "SELECT current_setting('lock_timeout'), current_setting('statement_timeout')",
            )
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_eq!(limits, ("30s".into(), "30s".into()));

            // Only a readable event can show a cancellation.
            sqlx::raw_sql(
                r#"CREATE TABLE cancel_check_test.history AS
                       SELECT 'a' AS instance_id, 1 AS execution_id, 1 AS event_id,
                              '{"type":"OrchestrationFailed","details":"unknown"}' AS event_data;"#,
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            let outcome = failed_outcome(&mut tx, "cancel_check_test", "a").await;
            assert!(matches!(outcome.unwrap(), CancelOutcome::Failed));
            tx.rollback().await.unwrap();
            connection.close().await.unwrap();
        });
    }
}

#[cfg(test)]
mod unit_tests {
    use super::{
        backend_control_connection_options, format_new_transaction_start_error,
        is_connection_error, refresh_backend_control_state, CONTROL_LOOKUP_TIMEOUT,
    };
    use sqlx::Connection;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn accept_control_stub(listener: &TcpListener, authenticate: bool) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let length = socket.read_u32().await.unwrap();
        let mut startup = vec![0; length as usize - 4];
        socket.read_exact(&mut startup).await.unwrap();
        let startup = String::from_utf8(startup).unwrap();
        assert!(startup.contains("-c statement_timeout=1500ms -c lock_timeout=1500ms"));
        if authenticate {
            socket
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .await
                .unwrap();
        }
        socket
    }

    fn assert_control_timeout_closes_socket(cached_connection: bool) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(CONTROL_LOOKUP_TIMEOUT + Duration::from_secs(2), async {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let url = format!(
                        "postgres://worker@{}/control?sslmode=disable",
                        listener.local_addr().unwrap()
                    );
                    let mut cached = None;
                    let socket = if cached_connection {
                        let options = backend_control_connection_options(&url).unwrap();
                        let (connection, socket) = tokio::join!(
                            sqlx::PgConnection::connect_with(&options),
                            accept_control_stub(&listener, true),
                        );
                        cached = Some((url.clone(), connection.unwrap()));
                        Some(socket)
                    } else {
                        None
                    };
                    let (result, received) =
                        tokio::join!(refresh_backend_control_state(&url, &mut cached), async {
                            let mut socket = match socket {
                                Some(socket) => socket,
                                None => accept_control_stub(&listener, false).await,
                            };
                            let mut received = Vec::new();
                            socket.read_to_end(&mut received).await.unwrap();
                            received
                        });
                    assert!(result
                        .unwrap_err()
                        .contains("control lookup timed out after 5000ms"));
                    assert!(cached.is_none());
                    assert_eq!(!received.is_empty(), cached_connection);
                })
                .await
                .expect("control lookup must return and close its socket within the total budget");
            });
    }

    #[test]
    fn control_lookup_bounds_connection_setup() {
        assert_control_timeout_closes_socket(false);
    }

    #[test]
    fn control_lookup_discards_stalled_cached_connection() {
        assert_control_timeout_closes_socket(true);
    }

    #[test]
    fn detects_connection_refused() {
        assert!(is_connection_error(
            "Failed to start durable function: connection refused"
        ));
    }

    #[test]
    fn detects_broken_pipe() {
        assert!(is_connection_error("IO error: broken pipe"));
    }

    #[test]
    fn detects_pool_timeout() {
        assert!(is_connection_error(
            "pool timed out while waiting for an open connection"
        ));
    }

    #[test]
    fn detects_connection_reset() {
        assert!(is_connection_error("reset by peer"));
    }

    #[test]
    fn detects_connection_closed() {
        assert!(is_connection_error("connection closed unexpectedly"));
    }

    #[test]
    fn does_not_match_normal_errors() {
        assert!(!is_connection_error("Instance not found"));
        assert!(!is_connection_error("permission denied for table foo"));
        assert!(!is_connection_error("syntax error at position 42"));
        assert!(!is_connection_error(
            "Orchestration already exists for instance abc123"
        ));
    }

    #[test]
    fn classifies_new_transaction_lock_timeout() {
        let formatted = format_new_transaction_start_error(
            Some("55P03"),
            "canceling statement due to lock timeout",
        );

        assert!(formatted.contains("lock_timeout"));
        assert!(formatted.contains("30000ms"));
    }

    #[test]
    fn classifies_new_transaction_statement_timeout() {
        let formatted = format_new_transaction_start_error(
            Some("57014"),
            "canceling statement due to statement timeout",
        );

        assert!(formatted.contains("statement_timeout"));
        assert!(formatted.contains("30000ms"));
    }

    #[test]
    fn preserves_other_new_transaction_errors() {
        let formatted = format_new_transaction_start_error(Some("42501"), "permission denied");

        assert_eq!(
            formatted,
            "df.start() on new transaction failed: permission denied"
        );
    }
}
