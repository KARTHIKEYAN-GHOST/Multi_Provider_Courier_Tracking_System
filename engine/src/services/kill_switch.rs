//! The kill switch (DAF Phase 3, M6; 02 §13.1, 09 §13): `all` stops every lookup, a courier's
//! code stops that courier's. It is checked at entry (a new request or a refresh is refused),
//! at launch (polling makes no job; the relay holds a job's message until the switch is
//! cleared) and before the irreversible stage (an answer is not handed to the courier). Only
//! a platform admin sets or clears it; each change goes to the audit log.

use sqlx::PgConnection;
use uuid::Uuid;

use super::credentials::{Audit, audit};

/// The scope that stops every lookup.
pub const ALL: &str = "all";

/// Why lookups of the courier `code` are stopped (the global switch first), or None.
pub async fn paused(conn: &mut PgConnection, code: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT daf_paused($1)")
        .bind(code)
        .fetch_one(conn)
        .await
}

/// Why every lookup is stopped, or None.
pub async fn paused_all(conn: &mut PgConnection) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT reason FROM daf_kill_switch WHERE scope = 'all'")
        .fetch_optional(conn)
        .await
}

#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct Switch {
    pub scope: String,
    pub reason: String,
    pub set_at: crate::timestamp::Timestamp,
}

pub async fn list(conn: &mut PgConnection) -> Result<Vec<Switch>, sqlx::Error> {
    sqlx::query_as("SELECT scope, reason, set_at FROM daf_kill_switch ORDER BY scope")
        .fetch_all(conn)
        .await
}

/// Sets (or replaces the reason of) the switch for `scope`. The caller checked that the scope
/// is `all` or a courier's code.
pub async fn set(
    conn: &mut PgConnection,
    scope: &str,
    reason: &str,
    by: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO daf_kill_switch (scope, reason, set_by) VALUES ($1, $2, $3)
         ON CONFLICT (scope) DO UPDATE SET reason = EXCLUDED.reason, set_by = EXCLUDED.set_by,
                                           set_at = clock_timestamp()",
    )
    .bind(scope)
    .bind(reason)
    .bind(by)
    .execute(&mut *conn)
    .await?;
    audit(
        conn,
        Audit {
            actor_type: "admin",
            actor_id: Some(by.to_string()),
            action: "kill_switch.set",
            details: Some(serde_json::json!({ "scope": scope })),
            ..Audit::default()
        },
    )
    .await
}

/// Clears the switch for `scope`; false if it was not set.
pub async fn clear(conn: &mut PgConnection, scope: &str, by: Uuid) -> Result<bool, sqlx::Error> {
    let cleared = sqlx::query("DELETE FROM daf_kill_switch WHERE scope = $1")
        .bind(scope)
        .execute(&mut *conn)
        .await?
        .rows_affected()
        > 0;
    if cleared {
        audit(
            conn,
            Audit {
                actor_type: "admin",
                actor_id: Some(by.to_string()),
                action: "kill_switch.clear",
                details: Some(serde_json::json!({ "scope": scope })),
                ..Audit::default()
            },
        )
        .await?;
    }
    Ok(cleared)
}
