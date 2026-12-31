// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! LoadFunctionGraph activity - loads graph from df.instances/df.nodes
//!
//! Includes retry logic to handle the race between df.start() enqueuing work
//! and the user's transaction committing.

use duroxide::ActivityContext;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;

use crate::origin::{MetadataLock, RoutingError};
use crate::types::{
    is_role_superuser_name, superuser_instances_enabled, FunctionGraph, FunctionNode,
    NamedResultsVersion, SignalDelivery, SqlQuotingVersion,
};

/// Activity name for registration and scheduling
pub const NAME: &str = "pg_durable::activity::load-function-graph";
/// Transaction-aware graph probe used only by inputs created by the current binary.
pub const TRANSACTION_AWARE_NAME: &str =
    "pg_durable::activity::probe-function-graph-transaction-v1";
/// Deadline for cheap visibility/transaction-status probes only (a single
/// primary-key lookup or `pg_xact_status()` call). Graph *loading* uses its own,
/// much longer policy below — see `GRAPH_LOAD_QUERY_TIMEOUT`.
const TRANSACTION_PROBE_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Deadline for the graph-loading path: role validation, fetching up to
/// `MAX_GRAPH_NODES` (10,000) node rows, constructing the graph, and
/// serializing it. Kept well above `TRANSACTION_PROBE_QUERY_TIMEOUT` so a
/// valid-but-large graph load is never mistaken for a stuck probe.
const GRAPH_LOAD_QUERY_TIMEOUT: Duration = Duration::from_secs(20);
/// Postgres-side `statement_timeout` applied while fetching node rows, so a
/// runaway query is cancelled by the server with a proper SQLSTATE instead of
/// relying solely on the client-side `GRAPH_LOAD_QUERY_TIMEOUT` dropping the
/// connection.
const GRAPH_LOAD_STATEMENT_TIMEOUT_MS: u64 = 15_000;
/// Postgres-side `lock_timeout` for legacy loads, so a load
/// blocked behind a conflicting lock on `df.nodes`/`pg_roles` fails fast with
/// `55P03` (classified transient, see `classify_sqlstate`) rather than
/// consuming the whole statement timeout waiting to even start.
const GRAPH_LOAD_LOCK_TIMEOUT_MS: u64 = 5_000;
/// Postgres-side `statement_timeout` applied to every cheap probe query
/// (visibility, transaction-status, snapshot). Set below the 2s client-side
/// `TRANSACTION_PROBE_QUERY_TIMEOUT` so the *server* cancels a stuck probe and
/// hands the connection back to the pool cleanly, before the client-side
/// `tokio::time::timeout` would drop the in-flight future and force the pool to
/// drain (or discard) the connection — the failure mode that can otherwise
/// exhaust the small management pool under a conflicting lock.
const PROBE_STATEMENT_TIMEOUT_MS: u64 = 1_500;
const LEGACY_PROBE_LOCK_TIMEOUT_MS: u64 = 1_000;

/// Retry configuration for waiting on uncommitted transactions
pub const MAX_WAIT_SECS: u64 = 5;
pub const POLL_INTERVAL_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransactionAwareLoadInput {
    pub instance_id: String,
    pub origin_xid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TransactionGraphProbe {
    Ready { graph: String },
    InProgress,
    Retry,
    Aborted,
    CommittedMissing,
}

/// SQL for the result of the activity that loaded an execution's graph, if it
/// completed among events 2 to `end`. The last three arguments are SQL
/// expressions.
///
/// Signals that arrive first take event IDs too, and their payloads are
/// arbitrary. So match the completion to its schedule, and skip probes that
/// had to wait.
///
/// `OFFSET 0` makes PostgreSQL parse events one at a time, in order, and stop
/// at the load. Otherwise it can parse every step result in the range, even
/// once per event. Only completions are parsed, because reading a field fails
/// if any string in the event contains `\u0000`. A payload that mentions the
/// type has escaped quotes, so it does not match.
pub(crate) fn recorded_load_sql(
    schema: &str,
    instance: &str,
    execution: &str,
    end: &str,
) -> String {
    let [in_progress, retry] = [
        TransactionGraphProbe::InProgress,
        TransactionGraphProbe::Retry,
    ]
    .map(|probe| serde_json::to_string(&probe).expect("a probe outcome serializes"));
    format!(
        "SELECT done.result
         FROM (
             SELECT event_id, event_data FROM {schema}.history
             WHERE instance_id OPERATOR(pg_catalog.=) {instance}
               AND execution_id OPERATOR(pg_catalog.=) {execution}
               AND event_id OPERATOR(pg_catalog.>) 1
               AND event_id OPERATOR(pg_catalog.<=) {end}
             ORDER BY event_id OFFSET 0
         ) h
         CROSS JOIN LATERAL pg_catalog.json_to_record(
             CASE WHEN pg_catalog.strpos(h.event_data, '\"ActivityCompleted\"') OPERATOR(pg_catalog.>) 0
                  THEN h.event_data::pg_catalog.json END
         ) AS done(type pg_catalog.text, source_event_id pg_catalog.int8, result pg_catalog.text)
         WHERE done.type OPERATOR(pg_catalog.=) 'ActivityCompleted'
           AND done.result OPERATOR(pg_catalog.<>)
               ALL (ARRAY['{in_progress}', '{retry}']::pg_catalog.text[])
           AND (SELECT s.event_data::pg_catalog.json OPERATOR(pg_catalog.->>) 'name'
                FROM {schema}.history s
                WHERE s.instance_id OPERATOR(pg_catalog.=) {instance}
                  AND s.execution_id OPERATOR(pg_catalog.=) {execution}
                  AND s.event_id OPERATOR(pg_catalog.=) done.source_event_id)
               OPERATOR(pg_catalog.=) ANY (ARRAY['{NAME}', '{TRANSACTION_AWARE_NAME}']::pg_catalog.text[])
         ORDER BY h.event_id LIMIT 1"
    )
}

/// The graph in a result found by `recorded_load_sql`. The legacy activity
/// returned the graph itself.
pub(crate) fn recorded_graph(result: String) -> String {
    match serde_json::from_str(&result) {
        Ok(TransactionGraphProbe::Ready { graph }) => graph,
        _ => result,
    }
}

#[derive(Debug)]
enum LoadGraphError {
    Locked(String),
    Retryable(String),
    Permanent(String),
}

impl LoadGraphError {
    fn into_message(self) -> String {
        match self {
            Self::Locked(message) | Self::Retryable(message) | Self::Permanent(message) => message,
        }
    }
}

/// Whether a database error observed while probing/loading a graph is worth
/// retrying (bounded, see `MAX_GRAPH_RETRY_ATTEMPTS` in the orchestration) or
/// should fail the workflow immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorClass {
    Transient,
    Permanent,
}

/// Classify a Postgres SQLSTATE as transient (worth a bounded retry) or
/// permanent (fail immediately). Deliberately conservative: any code not on
/// the transient allowlist - including codes we don't recognize - is treated
/// as permanent, since silently retrying an unrecognized error forever is
/// exactly the bug class this classification exists to prevent.
fn classify_sqlstate(code: &str) -> ErrorClass {
    match code {
        // Connection exceptions and temporary exhaustion of connection slots.
        "08000" | "08001" | "08003" | "08004" | "08006" | "08007" | "08P01" | "53300" => {
            ErrorClass::Transient
        }
        // Concurrency conflicts that are expected to clear on retry.
        "40001" /* serialization_failure */ | "40P01" /* deadlock_detected */ => {
            ErrorClass::Transient
        }
        // Our own statement/lock timeouts (see GRAPH_LOAD_STATEMENT_TIMEOUT_MS /
        // GRAPH_LOAD_LOCK_TIMEOUT_MS): the query was cancelled by policy, not
        // because it can never succeed.
        "57014" /* query_canceled */ | "55P03" /* lock_not_available */ => ErrorClass::Transient,
        // Admin-initiated cancellation / hot-standby conflicts: transient by
        // nature (server restart, failover, recovery conflict).
        "57P01" | "57P02" | "57P03" => ErrorClass::Transient,
        _ => ErrorClass::Permanent,
    }
}

/// Extract the SQLSTATE code from a sqlx error, if any.
fn sqlstate_of(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .map(|code| code.into_owned())
}

/// Classify a sqlx error as transient or permanent. Errors without a SQLSTATE
/// (pool exhaustion, IO/TLS/protocol failures - i.e. connection failures that
/// never reached the server) are treated as transient.
fn classify_sqlx_error(error: &sqlx::Error) -> ErrorClass {
    if matches!(error, sqlx::Error::Protocol(message) if message == crate::origin::REPLACED) {
        return ErrorClass::Permanent;
    }
    match sqlstate_of(error) {
        Some(code) => classify_sqlstate(&code),
        None => ErrorClass::Transient,
    }
}

pub(crate) fn is_retryable_database_error(error: &sqlx::Error) -> bool {
    classify_sqlx_error(error) == ErrorClass::Transient
}

pub(crate) fn routing_error_outcome(
    ctx: &ActivityContext,
    error: RoutingError,
) -> Result<String, String> {
    let probe = routing_probe(&error)?;
    let reason = match error {
        RoutingError::AdmissionTimeout => {
            "no free origin connection slot (pg_durable.max_origin_connections)".to_string()
        }
        RoutingError::Locked(message) => format!("metadata lock (55P03): {message}"),
        other => String::from(other),
    };
    ctx.trace_info(format!(
        "Instance {} graph probe will wait: {reason}",
        ctx.instance_id()
    ));
    serialize_probe(&probe)
}

fn routing_probe(error: &RoutingError) -> Result<TransactionGraphProbe, &str> {
    match error {
        // Slot and lock waits do not spend a database failure retry.
        RoutingError::AdmissionTimeout | RoutingError::Locked(_) => {
            Ok(TransactionGraphProbe::InProgress)
        }
        RoutingError::Retryable(_) => Ok(TransactionGraphProbe::Retry),
        RoutingError::Permanent(message) => Err(message),
    }
}

/// Wrap a sqlx error observed while loading a graph into the appropriately
/// classified `LoadGraphError`, embedding the SQLSTATE (or "unknown") so
/// terminal failures are diagnosable.
fn classified_load_graph_error(operation: &str, error: sqlx::Error) -> LoadGraphError {
    let code = sqlstate_of(&error).unwrap_or_else(|| "unknown".to_string());
    let message = format!("{operation} failed (SQLSTATE {code}): {error}");
    match classify_sqlx_error(&error) {
        ErrorClass::Transient if code == "55P03" => LoadGraphError::Locked(message),
        ErrorClass::Transient => LoadGraphError::Retryable(message),
        ErrorClass::Permanent => LoadGraphError::Permanent(message),
    }
}

const INSTANCE_QUERY: &str = "SELECT root_node, r.rolname AS submitted_by
    FROM df.instances i
    LEFT JOIN pg_catalog.pg_roles r ON r.oid OPERATOR(pg_catalog.=) i.submitted_by::pg_catalog.oid
    WHERE i.id OPERATOR(pg_catalog.=) $1";

async fn set_probe_statement_timeout(
    connection: &mut sqlx::PgConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        "SET LOCAL statement_timeout = '{PROBE_STATEMENT_TIMEOUT_MS}ms'"
    ))
    .execute(connection)
    .await?;
    Ok(())
}

async fn find_visible_instance(
    pool: &PgPool,
    origin: Option<&crate::origin::Origin>,
    instance_id: &str,
    lock: MetadataLock,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    let mut tx = crate::origin::begin_metadata_with_lock(pool, origin, lock).await?;
    set_probe_statement_timeout(&mut tx).await?;
    if lock == MetadataLock::Standard {
        sqlx::query(&format!(
            "SET LOCAL lock_timeout = '{LEGACY_PROBE_LOCK_TIMEOUT_MS}ms'"
        ))
        .execute(&mut *tx)
        .await?;
    }
    let row = sqlx::query(INSTANCE_QUERY)
        .bind(instance_id)
        .fetch_optional(&mut *tx)
        .await;
    // Read-only transaction: a rollback failure cannot change the result.
    let _ = tx.rollback().await;
    row
}

/// Neither built-in needs origin metadata. In particular, don't acquire a
/// satellite graph lock before finding out whether its caller is still open.
async fn probe_origin_transaction_status(
    pool: &PgPool,
    origin: Option<&crate::origin::Origin>,
    origin_xid: &str,
) -> Result<(Option<String>, bool), sqlx::Error> {
    let mut tx = crate::origin::begin_route_transaction(pool, origin).await?;
    MetadataLock::GraphProbe.configure(&mut tx).await?;
    set_probe_statement_timeout(&mut tx).await?;
    let status = sqlx::query_as(
        "SELECT pg_catalog.pg_xact_status($1::pg_catalog.text::pg_catalog.xid8)::pg_catalog.text,
                pg_catalog.pg_visible_in_snapshot($1::pg_catalog.text::pg_catalog.xid8, pg_catalog.pg_current_snapshot())",
    )
    .bind(origin_xid)
    .fetch_one(&mut *tx)
    .await;
    let _ = tx.rollback().await;
    status
}

/// Fetch a graph's node rows with a real Postgres-side timeout backstop.
///
/// Runs inside its own transaction so `SET LOCAL statement_timeout` /
/// `SET LOCAL lock_timeout` apply only to this read and are automatically
/// discarded when the transaction ends - no risk of leaking a modified
/// timeout onto a pooled connection reused by unrelated work. The read never
/// writes anything, so the transaction is always rolled back regardless of
/// outcome (rollback vs. commit makes no observable difference here; rollback
/// avoids depending on the connection's default transaction characteristics).
async fn fetch_node_rows(
    pool: &PgPool,
    origin: Option<&crate::origin::Origin>,
    instance_id: &str,
    lock: MetadataLock,
) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
    const NODES_QUERY: &str = r#"SELECT n.id, n.node_type, n.query, n.result_name,
           n.left_node, n.right_node,
           r.rolname AS submitted_by,
           n.database
        FROM df.nodes n
        LEFT JOIN pg_catalog.pg_roles r ON r.oid OPERATOR(pg_catalog.=) n.submitted_by::pg_catalog.oid
        WHERE n.instance_id OPERATOR(pg_catalog.=) $1"#;

    let mut tx = crate::origin::begin_metadata_with_lock(pool, origin, lock).await?;
    sqlx::query(&format!(
        "SET LOCAL statement_timeout = '{GRAPH_LOAD_STATEMENT_TIMEOUT_MS}ms'"
    ))
    .execute(&mut *tx)
    .await?;
    if lock == MetadataLock::Standard {
        sqlx::query(&format!(
            "SET LOCAL lock_timeout = '{GRAPH_LOAD_LOCK_TIMEOUT_MS}ms'"
        ))
        .execute(&mut *tx)
        .await?;
    }

    let rows = sqlx::query(NODES_QUERY)
        .bind(instance_id)
        .fetch_all(&mut *tx)
        .await;

    // Best-effort: this is a read-only transaction, so a rollback failure
    // (e.g. connection already dropped) doesn't change the outcome we report.
    let _ = tx.rollback().await;
    rows
}

async fn load_visible_graph(
    ctx: &ActivityContext,
    pool: &PgPool,
    origin: Option<&crate::origin::Origin>,
    instance_id: String,
    instance_row: sqlx::postgres::PgRow,
    lock: MetadataLock,
) -> Result<String, LoadGraphError> {
    let root_node_id: String = instance_row.get("root_node");
    let instance_submitted_by: Option<String> = instance_row.get("submitted_by");
    let instance_submitted_by = instance_submitted_by.ok_or_else(|| {
        LoadGraphError::Permanent(format!(
            "Instance {instance_id}: submitted_by role no longer exists in pg_roles"
        ))
    })?;

    // Worker-side superuser guard: reject before executing any user SQL.
    // This closes the forgery path where a BYPASSRLS role inserts rows with
    // submitted_by = <superuser> directly, bypassing the df.start() check.
    let allow_super = superuser_instances_enabled();
    if !allow_super || instance_submitted_by == crate::types::get_worker_role() {
        let tx = crate::origin::begin_route_transaction(pool, origin)
            .await
            .map_err(|e| classified_load_graph_error("superuser check connection", e))?;
        let is_super = is_role_superuser_name(tx, &instance_submitted_by)
            .await
            .map_err(|e| {
                LoadGraphError::Retryable(format!(
                    "pg_durable: superuser check failed for instance {instance_id}: {e}"
                ))
            })?;
        crate::types::reject_worker_execution_role(&instance_submitted_by, is_super)
            .map_err(LoadGraphError::Permanent)?;
        if is_super && !allow_super {
            return Err(LoadGraphError::Permanent(format!(
                "pg_durable blocked instance {instance_id}: submitted_by role \
                     \"{instance_submitted_by}\" is a superuser, but \
                     pg_durable.enable_superuser_instances is off"
            )));
        }
    }

    let rows = fetch_node_rows(pool, origin, &instance_id, lock)
        .await
        .map_err(|e| classified_load_graph_error("Failed to load function nodes", e))?;

    let mut nodes = std::collections::BTreeMap::new();
    for row in rows {
        let id: String = row.get("id");
        let submitted_by: Option<String> = row.get("submitted_by");
        let submitted_by = submitted_by.ok_or_else(|| {
            LoadGraphError::Permanent(format!(
                "Instance {instance_id}: node {id} submitted_by role no longer exists in pg_roles"
            ))
        })?;

        // No per-node superuser check needed: a composite FK
        //   (instance_id, submitted_by) REFERENCES df.instances (id, submitted_by)
        // guarantees every node shares the instance's submitted_by.
        // The instance-level check above already covers the superuser case.
        let node = FunctionNode {
            id: id.clone(),
            node_type: row.get("node_type"),
            query: row.get("query"),
            result_name: row.get("result_name"),
            left_node: row.get("left_node"),
            right_node: row.get("right_node"),
            submitted_by,
            database: row.get("database"),
        };
        nodes.insert(id, node);
    }

    let graph = FunctionGraph {
        instance_id,
        root_node_id,
        signal_delivery: SignalDelivery::Queued,
        nodes,
        named_results_version: NamedResultsVersion::V1,
        sql_quoting_version: SqlQuotingVersion::V1,
    };

    ctx.trace_info(format!(
        "Loaded function graph with {} nodes",
        graph.nodes.len()
    ));

    serde_json::to_string(&graph)
        .map_err(|e| LoadGraphError::Permanent(format!("Failed to serialize graph: {e}")))
}

/// Load a function graph from the database, with retry logic for transaction visibility
pub async fn execute(
    ctx: ActivityContext,
    pool: Arc<PgPool>,
    instance_id: String,
) -> Result<String, String> {
    let origin = crate::origin::Origin::from_engine_id(ctx.instance_id())?;
    ctx.trace_info(format!(
        "Loading function graph for instance: {instance_id}"
    ));

    // Retry loop: wait for instance data to appear
    let start_time = std::time::Instant::now();
    let instance_row = loop {
        match find_visible_instance(
            pool.as_ref(),
            origin.as_ref(),
            &instance_id,
            MetadataLock::Standard,
        )
        .await
        {
            Ok(Some(row)) => break row,
            Ok(None) => {
                let elapsed = start_time.elapsed();
                if elapsed.as_secs() >= MAX_WAIT_SECS {
                    return Err(format!(
                        "Instance {instance_id} not found after {MAX_WAIT_SECS}s (transaction may have been rolled back)"
                    ));
                }
                if elapsed.as_millis() < POLL_INTERVAL_MS as u128 * 2 {
                    ctx.trace_info(format!(
                        "Instance {instance_id} not yet visible, waiting for transaction commit..."
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
            }
            Err(e) => {
                let elapsed = start_time.elapsed();
                if elapsed.as_secs() >= MAX_WAIT_SECS {
                    return Err(format!(
                        "Instance {instance_id} not found after {MAX_WAIT_SECS}s: {e}"
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
            }
        }
    };

    load_visible_graph(
        &ctx,
        pool.as_ref(),
        origin.as_ref(),
        instance_id,
        instance_row,
        MetadataLock::Standard,
    )
    .await
    .map_err(LoadGraphError::into_message)
}

fn serialize_probe(probe: &TransactionGraphProbe) -> Result<String, String> {
    serde_json::to_string(probe).map_err(|e| format!("Failed to serialize graph probe result: {e}"))
}

fn locked_probe(ctx: &ActivityContext, message: String) -> Result<String, String> {
    ctx.trace_info(format!(
        "Instance {} graph probe is waiting for a metadata lock (55P03): {message}",
        ctx.instance_id()
    ));
    serialize_probe(&TransactionGraphProbe::InProgress)
}

fn retry_probe(
    ctx: &ActivityContext,
    operation: &str,
    instance_id: &str,
    error: impl std::fmt::Display,
) -> Result<String, String> {
    ctx.trace_info(format!(
        "Transient {operation} failure for instance {instance_id}; graph probe will retry: {error}"
    ));
    serialize_probe(&TransactionGraphProbe::Retry)
}

/// Route a sqlx error encountered while probing (visibility/transaction-status
/// checks) through classification: lock waits use the ordinary wait timer,
/// other transient errors become a bounded `Retry`
/// probe result, permanent errors fail the activity immediately with the
/// SQLSTATE embedded so the workflow doesn't poll forever on an unrecoverable
/// condition (e.g. insufficient_privilege, undefined_table).
fn probe_error_outcome(
    ctx: &ActivityContext,
    operation: &str,
    instance_id: &str,
    error: sqlx::Error,
) -> Result<String, String> {
    match classify_sqlx_error(&error) {
        ErrorClass::Transient if sqlstate_of(&error).as_deref() == Some("55P03") => {
            locked_probe(ctx, format!("{operation}: {error}"))
        }
        ErrorClass::Transient => retry_probe(ctx, operation, instance_id, error),
        ErrorClass::Permanent => {
            let code = sqlstate_of(&error).unwrap_or_else(|| "unknown".to_string());
            Err(format!(
                "Instance {instance_id}: {operation} failed permanently (SQLSTATE {code}): {error}"
            ))
        }
    }
}

/// Decision point for the exact race window this handles: PostgreSQL can
/// record a transaction as committed before `ProcArrayEndTransaction` removes
/// it from the running-transactions set used to build a fresh snapshot. In
/// that window, a graph read can spuriously return no rows even though the
/// transaction is genuinely committed and the graph exists. Extracted as a
/// pure function so the decision itself has direct unit coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommittedProbeStep {
    /// The origin xid is committed but not yet snapshot-visible: retry
    /// (bounded) instead of trusting a read.
    AwaitSnapshotVisibility,
    /// The origin xid is committed and snapshot-visible: a read that finds
    /// no graph can be trusted as genuine `CommittedMissing`.
    ReadyToRead,
}

fn committed_probe_step(snapshot_visible: bool) -> CommittedProbeStep {
    if snapshot_visible {
        CommittedProbeStep::ReadyToRead
    } else {
        CommittedProbeStep::AwaitSnapshotVisibility
    }
}

/// Probe graph visibility without pinning an activity task while the caller's
/// transaction remains open. The orchestration schedules a durable timer and
/// invokes this single-shot activity again when the xid is still in progress.
pub async fn probe_transaction(
    ctx: ActivityContext,
    pool: Arc<PgPool>,
    input_json: String,
) -> Result<String, String> {
    let origin = crate::origin::Origin::from_engine_id(ctx.instance_id())?;
    let input: TransactionAwareLoadInput = serde_json::from_str(&input_json)
        .map_err(|e| format!("Invalid transaction-aware graph probe input: {e}"))?;
    if input.origin_xid.parse::<u64>().is_err() {
        return Err(format!(
            "Invalid origin transaction id \"{}\" for instance {}",
            input.origin_xid, input.instance_id
        ));
    }

    ctx.trace_info(format!(
        "Probing graph visibility for instance {} from origin transaction {}",
        input.instance_id, input.origin_xid
    ));

    let transaction_status_query = tokio::time::timeout(
        TRANSACTION_PROBE_QUERY_TIMEOUT,
        probe_origin_transaction_status(pool.as_ref(), origin.as_ref(), &input.origin_xid),
    )
    .await;
    let (transaction_status, snapshot_visible) = match transaction_status_query {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            return probe_error_outcome(&ctx, "origin transaction check", &input.instance_id, e);
        }
        Err(_) => {
            return retry_probe(
                &ctx,
                "origin transaction check",
                &input.instance_id,
                "timed out after 2s",
            );
        }
    };
    match transaction_status.as_deref() {
        Some("in progress") => return serialize_probe(&TransactionGraphProbe::InProgress),
        Some("aborted") => return serialize_probe(&TransactionGraphProbe::Aborted),
        Some("committed") => {
            if committed_probe_step(snapshot_visible) == CommittedProbeStep::AwaitSnapshotVisibility
            {
                return retry_probe(
                    &ctx,
                    "post-commit snapshot visibility",
                    &input.instance_id,
                    "origin transaction committed but not yet snapshot-visible",
                );
            }
        }
        // PostgreSQL can discard the status of an old xid. An already visible
        // graph is still usable, as it was before probing the xid first.
        None => {}
        Some(other) => {
            return Err(format!(
                "Origin transaction {} for instance {} has unknown status \"{}\"",
                input.origin_xid, input.instance_id, other
            ))
        }
    }

    let visible = match tokio::time::timeout(
        TRANSACTION_PROBE_QUERY_TIMEOUT,
        find_visible_instance(
            pool.as_ref(),
            origin.as_ref(),
            &input.instance_id,
            MetadataLock::GraphProbe,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            return retry_probe(
                &ctx,
                "graph visibility check",
                &input.instance_id,
                "timed out after 2s",
            );
        }
    };

    match visible {
        Ok(Some(row)) => {
            let loaded = match tokio::time::timeout(
                GRAPH_LOAD_QUERY_TIMEOUT,
                load_visible_graph(
                    &ctx,
                    pool.as_ref(),
                    origin.as_ref(),
                    input.instance_id.clone(),
                    row,
                    MetadataLock::GraphProbe,
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    return retry_probe(
                        &ctx,
                        "graph load",
                        &input.instance_id,
                        format!("timed out after {}s", GRAPH_LOAD_QUERY_TIMEOUT.as_secs()),
                    );
                }
            };
            match loaded {
                Ok(graph) => serialize_probe(&TransactionGraphProbe::Ready { graph }),
                Err(LoadGraphError::Locked(message)) => locked_probe(&ctx, message),
                Err(LoadGraphError::Retryable(error)) => {
                    retry_probe(&ctx, "graph load", &input.instance_id, error)
                }
                Err(LoadGraphError::Permanent(error)) => Err(error),
            }
        }
        Ok(None) if transaction_status.is_none() => Err(format!(
            "Origin transaction {} for instance {} has no available status",
            input.origin_xid, input.instance_id
        )),
        Ok(None) => serialize_probe(&TransactionGraphProbe::CommittedMissing),
        Err(e) => probe_error_outcome(&ctx, "graph visibility check", &input.instance_id, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_permit_wait_does_not_spend_a_graph_retry() {
        assert_eq!(
            routing_probe(&RoutingError::AdmissionTimeout),
            Ok(TransactionGraphProbe::InProgress)
        );
        assert_eq!(
            routing_probe(&RoutingError::Retryable("connection failed".into())),
            Ok(TransactionGraphProbe::Retry)
        );
        assert_eq!(
            routing_probe(&RoutingError::Permanent("removed".into())),
            Err("removed")
        );
    }

    #[test]
    fn replaced_origin_is_not_a_transient_graph_probe_failure() {
        assert_eq!(
            classify_sqlx_error(&sqlx::Error::Protocol(crate::origin::REPLACED.into())),
            ErrorClass::Permanent
        );
    }

    #[test]
    fn transaction_probe_input_round_trips() {
        let input = TransactionAwareLoadInput {
            instance_id: "deadbeef".to_string(),
            origin_xid: "12345".to_string(),
        };
        let json = serde_json::to_string(&input).unwrap();
        assert_eq!(
            serde_json::from_str::<TransactionAwareLoadInput>(&json).unwrap(),
            input
        );
    }

    #[test]
    fn transaction_probe_results_have_stable_tags() {
        assert_eq!(
            serde_json::to_string(&TransactionGraphProbe::InProgress).unwrap(),
            r#"{"state":"in_progress"}"#
        );
        assert_eq!(
            serde_json::to_string(&TransactionGraphProbe::Aborted).unwrap(),
            r#"{"state":"aborted"}"#
        );
        assert_eq!(
            serde_json::to_string(&TransactionGraphProbe::Retry).unwrap(),
            r#"{"state":"retry"}"#
        );
        assert_eq!(
            serde_json::to_string(&TransactionGraphProbe::CommittedMissing).unwrap(),
            r#"{"state":"committed_missing"}"#
        );
    }

    #[test]
    fn committed_probe_step_awaits_snapshot_visibility_until_confirmed() {
        // The exact race this covers: pg_xact_status() already reports
        // "committed" but the xid isn't snapshot-visible yet - must not be
        // treated as ready to read (that would risk a spurious
        // CommittedMissing classification for a genuinely committed graph).
        assert_eq!(
            committed_probe_step(false),
            CommittedProbeStep::AwaitSnapshotVisibility
        );
        assert_eq!(committed_probe_step(true), CommittedProbeStep::ReadyToRead);
    }

    #[test]
    fn classify_sqlstate_allows_connection_and_our_own_timeout_codes() {
        for code in [
            "08000", "08001", "08003", "08004", "08006", "08007", "08P01", "40001", "40P01",
            "53300", "57014", "55P03", "57P01", "57P02", "57P03",
        ] {
            assert_eq!(
                classify_sqlstate(code),
                ErrorClass::Transient,
                "expected {code} to classify as transient"
            );
        }
    }

    #[test]
    fn classify_sqlstate_treats_privilege_and_schema_errors_as_permanent() {
        for code in [
            "42501", "42883", "42P01", "22P02", "23505", "3D000", "55000",
        ] {
            assert_eq!(
                classify_sqlstate(code),
                ErrorClass::Permanent,
                "expected {code} to classify as permanent"
            );
        }
    }

    #[test]
    fn classify_sqlstate_defaults_unknown_codes_to_permanent() {
        // Deliberate: an unrecognized SQLSTATE must not be silently retried
        // forever - that's exactly the bug class being fixed.
        assert_eq!(classify_sqlstate("XXUNK"), ErrorClass::Permanent);
    }
}
