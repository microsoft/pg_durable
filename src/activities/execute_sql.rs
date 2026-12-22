// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! ExecuteSQL activity - runs SQL queries against PostgreSQL
//!
//! Connects as the submitting user (submitted_by) for proper privilege isolation.
//! The submitted_by value comes from the in-memory FunctionGraph that
//! load_function_graph produced at instance start.  That snapshot is loaded once
//! per instance and then carried inline — into every child sub-orchestration
//! input and across every continue_as_new generation — so it is immutable for
//! the instance's whole lifetime.  Post-start tampering of df.nodes therefore
//! cannot change the identity used by execute_sql: the tampered value is simply
//! never read.
//!
//! Role deletion and privilege changes are still enforced at execution time
//! rather than by re-reading: connect_as_user() opens a connection *as*
//! submitted_by (there is no SET ROLE indirection), so a dropped role or one
//! that has lost LOGIN fails the node.  The HTTP activities re-check EXECUTE
//! privilege on df.http()/df.http_multipart() per request.
//!
//! Not covered: pg_durable.enable_superuser_instances is evaluated once, when
//! the instance is admitted.  Turning it off does not stop already-running
//! superuser instances.
//!
//! Connection count is gated by a semaphore sized from the
//! pg_durable.max_user_connections GUC.
//!
//! ## Result JSON contract
//!
//! Each column value is serialized based on its PostgreSQL type:
//!
//! | Postgres Type        | JSON Representation                  |
//! |----------------------|--------------------------------------|
//! | bool                 | JSON boolean                         |
//! | int2/int4/int8       | JSON integer                         |
//! | float4/float8        | JSON number (NaN/Inf → null)         |
//! | text/varchar/bpchar/name | JSON string                      |
//! | numeric/decimal      | JSON string (including NaN, ±Infinity) |
//! | uuid                 | JSON string (canonical)              |
//! | timestamptz          | JSON string (RFC3339 or ±infinity)   |
//! | timestamp            | JSON string (no zone or ±infinity)   |
//! | date                 | JSON string (YYYY-MM-DD or ±infinity) |
//! | jsonb/json           | Native JSON value                    |
//! | void                 | JSON null (e.g. pg_sleep)            |
//! | SQL NULL             | JSON null (for any type above)       |
//! | other/unsupported    | Error (fail loudly)                  |

use duroxide::ActivityContext;
use pgrx::pg_sys;
use serde::{Deserialize, Serialize};
use sqlx::{Column, Executor, Row, Statement, TypeInfo, ValueRef};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Semaphore;

use crate::types::{
    connect_as_user, get_execution_acquire_timeout, get_max_user_connections, SqlQuotingVersion,
};

/// Activity name for registration and scheduling
pub const NAME: &str = "pg_durable::activity::execute-sql";

/// Input for the execute_sql activity
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecuteSqlInput {
    pub query: String,
    pub submitted_by: String,
    /// Target database (None = extension database). Historical inputs include the null.
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "SqlQuotingVersion::is_legacy")]
    pub sql_quoting_version: SqlQuotingVersion,
}

pub(crate) async fn prepare_sql_quoting(
    conn: &mut sqlx::PgConnection,
    version: SqlQuotingVersion,
) -> Result<(), String> {
    if version.is_legacy() {
        // Pin an already-enabled setting so a configuration reload cannot make
        // historical literals unsafe between this check and query parsing.
        let setting = sqlx::query_scalar::<_, String>(
            "SELECT pg_catalog.set_config('standard_conforming_strings', 'on', false)
             WHERE pg_catalog.current_setting('standard_conforming_strings')
                   OPERATOR(pg_catalog.=) 'on'",
        )
        .fetch_optional(conn)
        .await
        .map_err(|e| format!("Failed to enforce legacy SQL quoting: {e}"))?;
        if setting.is_none() {
            return Err(
                "Legacy workflow SQL requires standard_conforming_strings=on; \
                 replay-compatible literals are unsafe when it is off"
                    .to_string(),
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultType {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Text,
    Numeric,
    Uuid,
    TimestampTz,
    Timestamp,
    Date,
    Json,
    Void,
}

// Use the same dispatch before execution and during decoding. A user-defined
// type can share a built-in type's name but not its wire representation.
fn result_type(col: &sqlx::postgres::PgColumn) -> Result<ResultType, String> {
    match col.type_info().oid().map(|oid| pg_sys::Oid::from(oid.0)) {
        Some(pg_sys::BOOLOID) => Ok(ResultType::Bool),
        Some(pg_sys::INT2OID) => Ok(ResultType::Int2),
        Some(pg_sys::INT4OID) => Ok(ResultType::Int4),
        Some(pg_sys::INT8OID) => Ok(ResultType::Int8),
        Some(pg_sys::FLOAT4OID) => Ok(ResultType::Float4),
        Some(pg_sys::FLOAT8OID) => Ok(ResultType::Float8),
        Some(pg_sys::TEXTOID | pg_sys::VARCHAROID | pg_sys::BPCHAROID | pg_sys::NAMEOID) => {
            Ok(ResultType::Text)
        }
        Some(pg_sys::NUMERICOID) => Ok(ResultType::Numeric),
        Some(pg_sys::UUIDOID) => Ok(ResultType::Uuid),
        Some(pg_sys::TIMESTAMPTZOID) => Ok(ResultType::TimestampTz),
        Some(pg_sys::TIMESTAMPOID) => Ok(ResultType::Timestamp),
        Some(pg_sys::DATEOID) => Ok(ResultType::Date),
        Some(pg_sys::JSONBOID | pg_sys::JSONOID) => Ok(ResultType::Json),
        Some(pg_sys::VOIDOID) => Ok(ResultType::Void),
        _ => Err(format!(
            "Unsupported column type '{}' for column '{}'. \
             Supported types: bool, int2, int4, int8, float4, float8, \
             text, varchar, bpchar, name, numeric, uuid, timestamptz, timestamp, date, jsonb, json, void.",
            col.type_info().name(), col.name()
        )),
    }
}

/// The third 16-bit word of a binary numeric is its sign or special-value tag.
/// BigDecimal only represents finite values.
fn special_numeric(bytes: &[u8]) -> Option<&'static str> {
    match bytes.get(4..6)? {
        [0xc0, 0] => Some("NaN"),
        [0xd0, 0] => Some("Infinity"),
        [0xf0, 0] => Some("-Infinity"),
        _ => None,
    }
}

fn decode_column(
    row: &sqlx::postgres::PgRow,
    col: &sqlx::postgres::PgColumn,
) -> Result<serde_json::Value, String> {
    let col_name = col.name();
    let index = col.ordinal();
    let type_name = col.type_info().name();
    let decode_error =
        |e: sqlx::Error| format!("Failed to decode {type_name} column '{col_name}': {e}");

    match result_type(col)? {
        ResultType::Bool => match row.try_get::<Option<bool>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::Bool(v)),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode BOOL column '{col_name}': {e}")),
        },
        ResultType::Int2 => match row.try_get::<Option<i16>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::Number(v.into())),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode INT2 column '{col_name}': {e}")),
        },
        ResultType::Int4 => match row.try_get::<Option<i32>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::Number(v.into())),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode INT4 column '{col_name}': {e}")),
        },
        ResultType::Int8 => match row.try_get::<Option<i64>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::Number(v.into())),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode INT8 column '{col_name}': {e}")),
        },
        ResultType::Float4 => match row.try_get::<Option<f32>, _>(index) {
            Ok(Some(v)) => {
                if v.is_nan() || v.is_infinite() {
                    Ok(serde_json::Value::Null)
                } else {
                    Ok(serde_json::Value::Number(
                        serde_json::Number::from_f64(v as f64).unwrap_or_else(|| {
                            panic!("finite f32 {v} must convert to JSON number")
                        }),
                    ))
                }
            }
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode FLOAT4 column '{col_name}': {e}")),
        },
        ResultType::Float8 => match row.try_get::<Option<f64>, _>(index) {
            Ok(Some(v)) => {
                if v.is_nan() || v.is_infinite() {
                    Ok(serde_json::Value::Null)
                } else {
                    Ok(serde_json::Value::Number(
                        serde_json::Number::from_f64(v).unwrap_or_else(|| {
                            panic!("finite f64 {v} must convert to JSON number")
                        }),
                    ))
                }
            }
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode FLOAT8 column '{col_name}': {e}")),
        },
        ResultType::Text => match row.try_get::<Option<String>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::String(v)),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode text column '{col_name}': {e}")),
        },
        ResultType::Numeric => {
            let raw = row.try_get_raw(index).map_err(decode_error)?;
            if raw.is_null() {
                return Ok(serde_json::Value::Null);
            }
            if raw.format() == sqlx::postgres::PgValueFormat::Binary {
                let bytes = raw.as_bytes().map_err(|e| e.to_string())?;
                if let Some(special) = special_numeric(bytes) {
                    return Ok(special.into());
                }
            }
            let value = row
                .try_get::<bigdecimal::BigDecimal, _>(index)
                .map_err(decode_error)?;
            Ok(serde_json::Value::String(value.to_string()))
        }
        ResultType::Uuid => match row.try_get::<Option<uuid::Uuid>, _>(index) {
            Ok(Some(v)) => Ok(serde_json::Value::String(v.to_string())),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode UUID column '{col_name}': {e}")),
        },
        // Prepared statements return binary offsets from 2000-01-01. SQLx's
        // chrono decoders add these to the epoch even for the infinity sentinels.
        kind @ (ResultType::TimestampTz | ResultType::Timestamp) => {
            let micros = match row
                .try_get_unchecked::<Option<i64>, _>(index)
                .map_err(decode_error)?
            {
                None => return Ok(serde_json::Value::Null),
                Some(i64::MIN) => return Ok("-infinity".into()),
                Some(i64::MAX) => return Ok("infinity".into()),
                Some(value) => value,
            };
            let date_time = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .checked_add_signed(chrono::TimeDelta::microseconds(micros))
                .ok_or_else(|| format!("{type_name} column '{col_name}' is out of range"))?;
            Ok(serde_json::Value::String(
                if matches!(kind, ResultType::TimestampTz) {
                    date_time.and_utc().to_rfc3339()
                } else {
                    date_time.format("%Y-%m-%dT%H:%M:%S%.f").to_string()
                },
            ))
        }
        ResultType::Date => {
            let days = match row
                .try_get_unchecked::<Option<i32>, _>(index)
                .map_err(decode_error)?
            {
                None => return Ok(serde_json::Value::Null),
                Some(i32::MIN) => return Ok("-infinity".into()),
                Some(i32::MAX) => return Ok("infinity".into()),
                Some(value) => value,
            };
            let date = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
                .unwrap()
                .checked_add_signed(chrono::TimeDelta::days(i64::from(days)))
                .ok_or_else(|| format!("DATE column '{col_name}' is out of range"))?;
            Ok(serde_json::Value::String(date.to_string()))
        }
        ResultType::Json => match row.try_get::<Option<serde_json::Value>, _>(index) {
            Ok(Some(v)) if type_name == "JSON" && super::json_contains_nul(&v) => Err(format!(
                "JSON column '{col_name}' contains U+0000, which PostgreSQL jsonb cannot store. \
                 The statement may already have committed."
            )),
            Ok(Some(v)) => Ok(v),
            Ok(None) => Ok(serde_json::Value::Null),
            Err(e) => Err(format!("Failed to decode JSON column '{col_name}': {e}")),
        },
        // VOID-returning functions (e.g. pg_sleep, perform_*) have no meaningful
        // value; represent them as JSON null.
        ResultType::Void => Ok(serde_json::Value::Null),
    }
}

/// Execute a SQL query as the submitting user and return results as JSON
pub async fn execute(
    ctx: ActivityContext,
    semaphore: Arc<Semaphore>,
    input_json: String,
) -> Result<String, String> {
    execute_in_origin(ctx, semaphore, input_json, None, None).await
}

pub(crate) async fn execute_in_origin(
    ctx: ActivityContext,
    semaphore: Arc<Semaphore>,
    input_json: String,
    origin: Option<crate::origin::Origin>,
    mut source: Option<&mut crate::origin::Route>,
) -> Result<String, String> {
    let input: ExecuteSqlInput =
        serde_json::from_str(&input_json).map_err(|e| format!("Invalid execute_sql input: {e}"))?;

    if input.query.contains('\0') {
        return Err(
            "SQL contains U+0000 after substitution; PostgreSQL text cannot contain NUL".into(),
        );
    }

    ctx.trace_info(format!(
        "Executing SQL as '{}'{}{}",
        input.submitted_by,
        input
            .database
            .as_ref()
            .map(|db| format!(" in database '{db}'"))
            .unwrap_or_default(),
        if crate::types::log_workflow_sql_enabled() {
            format!(": {}", input.query)
        } else {
            String::new()
        }
    ));

    // Acquire a permit from the user-connection semaphore. The permit is held
    // for the entire SQL execution and released automatically when dropped.
    let _permit = crate::types::acquire_execution_permit(
        &semaphore,
        get_execution_acquire_timeout(),
        get_max_user_connections(),
    )
    .await?;

    if let Some(source) = source.as_mut() {
        source.validate().await?;
    }
    let mut conn = connect_as_user(&input.submitted_by, input.database.as_deref()).await?;
    if let Some(source) = source.as_mut() {
        source.validate().await?;
    }

    if let Some(origin) = origin {
        crate::origin::validate_execution_connection(&mut conn, &origin).await?;
    }
    prepare_sql_quoting(&mut conn, input.sql_quoting_version).await?;
    if let Some(source) = source {
        source.validate().await?;
    }

    execute_query(&ctx, &mut conn, &input.query).await
}

async fn execute_query(
    ctx: &ActivityContext,
    conn: &mut sqlx::PgConnection,
    query: &str,
) -> Result<String, String> {
    // SECURITY: Dynamic SQL is intentional. The query is authored by the submitting
    // user via df.sql() and executes under their own role via connect_as_user().
    // This is equivalent to the user running SQL directly.
    // See docs/spec-security-model.md §4 for the full threat model.
    // Inspect the prepared statement before Bind/Execute. An unsupported
    // RETURNING column discovered while reading rows is too late to stop DML.
    let statement = conn.prepare(query).await.map_err(|e| {
        let message = format!("SQL execution failed: {e}");
        ctx.trace_info(&message);
        message
    })?;
    // Bare $name reads the first key. Keep each label's original position,
    // but decode only its last value, as name-based lookup did.
    let mut labels = HashMap::with_capacity(statement.columns().len());
    let mut ordinals = Vec::with_capacity(statement.columns().len());
    for column in statement.columns() {
        let kind = result_type(column)?;
        let (previous, slot) = *labels
            .entry(column.name())
            .or_insert((kind, ordinals.len()));
        if previous != kind {
            return Err(format!(
                "Duplicate result column label '{}' has incompatible types. Use distinct aliases in SELECT or RETURNING.",
                column.name()
            ));
        }
        if slot == ordinals.len() {
            ordinals.push(column.ordinal());
        } else {
            ordinals[slot] = column.ordinal();
        }
    }
    match sqlx::query(query).fetch_all(conn).await {
        Ok(rows) => {
            let mut result_rows: Vec<serde_json::Value> = Vec::new();
            for row in &rows {
                let columns = row.columns();
                let mut row_obj = serde_json::Map::new();

                for &ordinal in &ordinals {
                    let col = &columns[ordinal];
                    let col_name = col.name().to_string();
                    let value = decode_column(row, col)?;
                    row_obj.insert(col_name, value);
                }
                result_rows.push(serde_json::Value::Object(row_obj));
            }

            let result = serde_json::json!({
                "rows": result_rows,
                "row_count": result_rows.len()
            });

            ctx.trace_info(format!("SQL returned {} rows", result_rows.len()));
            Ok(result.to_string())
        }
        Err(e) => {
            let err_msg = format!("SQL execution failed: {e}");
            ctx.trace_info(&err_msg);
            Err(err_msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_quoting_version_preserves_legacy_activity_bytes() {
        for legacy in [
            r#"{"query":"SELECT '\\path'","submitted_by":"reader","database":null}"#,
            r#"{"query":"SELECT '\\path'","submitted_by":"reader","database":"other"}"#,
        ] {
            let input: ExecuteSqlInput = serde_json::from_str(legacy).unwrap();
            assert_eq!(input.sql_quoting_version, SqlQuotingVersion::Legacy);
            assert_eq!(serde_json::to_string(&input).unwrap(), legacy);
        }
    }

    #[test]
    fn sql_quoting_version_is_explicit_for_new_activities() {
        let current = r#"{"query":"SELECT 1","submitted_by":"reader","database":null,"sql_quoting_version":"v1"}"#;
        let input: ExecuteSqlInput = serde_json::from_str(current).unwrap();
        assert_eq!(input.sql_quoting_version, SqlQuotingVersion::V1);
        assert_eq!(serde_json::to_string(&input).unwrap(), current);
        assert!(serde_json::from_str::<ExecuteSqlInput>(
            r#"{"query":"SELECT 1","submitted_by":"reader","database":null,"sql_quoting_version":"v2"}"#
        )
        .is_err());
    }
}
