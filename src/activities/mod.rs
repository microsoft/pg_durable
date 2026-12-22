// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! Activities for pg_durable
//!
//! Each activity is in its own file with a co-located NAME constant.
//! This enables IDE navigation (F12 jumps to implementation).

pub mod execute_http;
pub mod execute_multipart;
pub mod execute_sql;
pub mod http_response;
pub mod load_function_graph;
pub mod update_instance_status;
pub mod update_node_status;

/// PostgreSQL json accepts an escaped NUL, but jsonb cannot store it in
/// either a string or an object key. Check decoded strings, not escape text.
fn json_contains_nul(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains('\0'),
        serde_json::Value::Array(items) => items.iter().any(json_contains_nul),
        serde_json::Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || json_contains_nul(value)),
        _ => false,
    }
}
