// Copyright (c) Microsoft Corporation.
// Licensed under the PostgreSQL License.

//! UpdateInstanceStatus activity - updates df.instances status

use duroxide::ActivityContext;

use crate::origin::{Admission, Route, Router};

/// Activity name for registration and scheduling
pub const NAME: &str = "pg_durable::activity::update-instance-status";

#[derive(Debug, PartialEq, Eq)]
enum StatusUpdate {
    Updated,
    AlreadyTerminal,
    Missing,
}

/// Update the status of an instance in df.instances
pub(crate) async fn execute(
    ctx: ActivityContext,
    router: &Router,
    input_json: String,
) -> Result<String, String> {
    let input: serde_json::Value = serde_json::from_str(&input_json)
        .map_err(|e| format!("Failed to parse status update input: {e}"))?;

    let instance_id = input["instance_id"].as_str().ok_or("Missing instance_id")?;
    let status = input["status"].as_str().ok_or("Missing status")?;
    // Only the running update lacks the orchestration's durable retry timer.
    let route = if status == "running" {
        router.route(&ctx).await?
    } else {
        router
            .route_typed(ctx.instance_id(), Admission::Wait)
            .await?
    };
    let result = write_status(&ctx, &route, instance_id, status).await;
    route.close().await;
    result
}

async fn write_status(
    ctx: &ActivityContext,
    route: &Route,
    instance_id: &str,
    status: &str,
) -> Result<String, String> {
    let mut tx = crate::origin::begin_metadata(&route.pool, route.origin.as_ref())
        .await
        .map_err(|error| format!("Instance status origin validation failed: {error}"))?;

    ctx.trace_info(format!(
        "Updating instance {instance_id} status to {status}"
    ));

    let updated = update_status(&mut tx, instance_id, status)
        .await
        .inspect_err(|error| ctx.trace_info(error))?;
    tx.commit()
        .await
        .map_err(|error| format!("Instance status commit failed: {error}"))?;
    match updated {
        StatusUpdate::Updated => {
            ctx.trace_info(format!("Instance {instance_id} status updated to {status}"));
            Ok(format!("Status updated to {status}"))
        }
        StatusUpdate::AlreadyTerminal => {
            ctx.trace_info(format!("Instance {instance_id} is already terminal"));
            Ok("Instance is already terminal".to_string())
        }
        StatusUpdate::Missing => {
            ctx.trace_info(format!(
                "Instance {instance_id} metadata is absent; no status update"
            ));
            Ok("Instance metadata is absent".to_string())
        }
    }
}

async fn update_status(
    connection: &mut sqlx::PgConnection,
    instance_id: &str,
    status: &str,
) -> Result<StatusUpdate, String> {
    // Never overwrite a terminal state ('completed', 'failed', 'cancelled') with any status.
    // This prevents a race where an in-flight activity (scheduled just before cancel was
    // processed) tries to flip the status back from 'cancelled' to 'running'/'completed'.
    let query = if matches!(status, "completed" | "failed" | "cancelled") {
        sqlx::query(
            "UPDATE df.instances
             SET status = $1, completed_at = pg_catalog.now(), updated_at = pg_catalog.now()
             WHERE id OPERATOR(pg_catalog.=) $2
               AND status OPERATOR(pg_catalog.<>) ALL (ARRAY['completed', 'failed', 'cancelled'])",
        )
        .bind(status)
        .bind(instance_id)
    } else {
        sqlx::query(
            "UPDATE df.instances
             SET status = $1, updated_at = pg_catalog.now()
             WHERE id OPERATOR(pg_catalog.=) $2
               AND status OPERATOR(pg_catalog.<>) ALL (ARRAY['completed', 'failed', 'cancelled'])",
        )
        .bind(status)
        .bind(instance_id)
    };

    let result = query
        .execute(&mut *connection)
        .await
        .map_err(|error| format!("Failed to update instance status: {error}"))?;
    if result.rows_affected() != 0 {
        return Ok(StatusUpdate::Updated);
    }
    let (rls_active, exists, existing): (bool, bool, Option<String>) = sqlx::query_as(
        "SELECT pg_catalog.row_security_active('df.instances'::pg_catalog.regclass),
                EXISTS (SELECT FROM df.instances WHERE id OPERATOR(pg_catalog.=) $1),
                (SELECT status FROM df.instances WHERE id OPERATOR(pg_catalog.=) $1)",
    )
    .bind(instance_id)
    .fetch_one(&mut *connection)
    .await
    .map_err(|error| format!("Instance status visibility check failed: {error}"))?;
    if rls_active {
        return Err(
            "pg_durable worker cannot bypass row-level security on df.instances".to_string(),
        );
    }
    // A rolled-back df.start() legitimately leaves no metadata. The
    // engine must still finish that instance rather than retry forever.
    if !exists {
        return Ok(StatusUpdate::Missing);
    }
    match existing.as_deref() {
        Some("completed" | "failed" | "cancelled") => Ok(StatusUpdate::AlreadyTerminal),
        _ => Err(format!(
            "Instance {instance_id} status update affected no row (current status: {existing:?})"
        )),
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::prelude::*;
    use sqlx::Connection;

    /// Distinguish terminal/rolled-back instances from metadata hidden by RLS.
    #[pg_test]
    fn instance_status_visibility_test() {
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
                let id = crate::types::short_id();
                sqlx::query(
                    "INSERT INTO df.instances (id, root_node, submitted_by)
                     VALUES ($1, $1, CURRENT_USER::pg_catalog.regrole)",
                )
                .bind(&id)
                .execute(&mut *tx)
                .await
                .unwrap();
                assert_eq!(
                    update_status(&mut tx, &id, "running").await.unwrap(),
                    StatusUpdate::Updated
                );
                let stamped: bool = sqlx::query_scalar(
                    "UPDATE df.instances SET status='completed' WHERE id=$1
                     RETURNING completed_at IS NOT NULL",
                )
                .bind(&id)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
                assert!(stamped, "a status-only completion needs a retention timestamp");
                for terminal in ["completed", "failed", "cancelled"] {
                    sqlx::query("UPDATE df.instances SET status='running', completed_at=NULL WHERE id=$1")
                        .bind(&id)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    assert_eq!(
                        update_status(&mut tx, &id, terminal).await.unwrap(),
                        StatusUpdate::Updated
                    );
                    assert_eq!(
                        update_status(&mut tx, &id, "running").await.unwrap(),
                        StatusUpdate::AlreadyTerminal
                    );
                    let (stored, worker_time): (String, bool) =
                        sqlx::query_as("SELECT status, completed_at = pg_catalog.now() FROM df.instances WHERE id=$1")
                            .bind(&id)
                            .fetch_one(&mut *tx)
                            .await
                            .unwrap();
                    assert_eq!(stored, terminal);
                    assert!(worker_time, "preserve the worker's {terminal} timestamp");
                }
                sqlx::query("UPDATE df.instances SET status=NULL WHERE id=$1")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                assert!(update_status(&mut tx, &id, "running")
                    .await
                    .unwrap_err()
                    .contains("current status"));
                sqlx::raw_sql(
                    "CREATE ROLE pgd_status_visibility_test NOLOGIN;
                     GRANT USAGE ON SCHEMA df TO pgd_status_visibility_test;
                     GRANT SELECT, UPDATE ON df.instances TO pgd_status_visibility_test;
                     SAVEPOINT visibility_check;
                     SET LOCAL row_security = on;
                     SET LOCAL ROLE pgd_status_visibility_test;",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                assert!(update_status(&mut tx, &id, "running")
                    .await
                    .unwrap_err()
                    .contains("row-level security"));
                sqlx::query("ROLLBACK TO SAVEPOINT visibility_check")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query("DELETE FROM df.instances WHERE id=$1")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                assert_eq!(
                    update_status(&mut tx, &id, "completed").await.unwrap(),
                    StatusUpdate::Missing
                );
                tx.rollback().await.unwrap();
                connection.close().await.unwrap();
            });
    }
}
