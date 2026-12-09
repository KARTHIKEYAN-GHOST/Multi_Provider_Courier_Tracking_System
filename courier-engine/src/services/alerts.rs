//! Alerts (bug fixes 9b): what a person should know about, raised once and listed to platform
//! admins. Four kinds, kept simple by the owner's choice: an adapter keeps failing (a repair
//! was opened), its repair was merged, a courier's build failed, a challenge waits. A fifth
//! came with Phase 1 (migration 0040): a courier's found site waits for a platform admin's
//! approval. Two came with Review_1 part 3a (migration 0042): an adapter's lookups mostly fail
//! (`health::check_health`), and a person is needed (`needs_person`: the day's repairs used up,
//! a fix never seen working or not helping, a task nobody picked up). `adapter_repaired` is now
//! raised when the fix is seen working, not when it is merged. Most are raised by a trigger in
//! the transaction of the change itself.
//!
//! An alert holds codes and ids only, never courier text or personal data.

use crate::timestamp::Timestamp;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// Alerts older than this are deleted.
pub const KEPT_DAYS: i32 = 90;
const DELETE_BATCH: i64 = 1000;

pub const KINDS: [&str; 11] = [
    "adapter_failing",
    "adapter_repaired",
    "build_failed",
    "challenge_waiting",
    "domain_waiting",
    "adapter_degraded",
    "needs_person",
    // Phase 9 (P18): the site the system chose and proved for a courier; the other three are
    // raised by later Phase 9 items and may be listed already.
    "site_chosen",
    "courier_unreachable",
    "login_refused",
    "login_expiring",
];

#[derive(Debug, sqlx::FromRow)]
pub struct AlertRow {
    pub id: Uuid,
    pub kind: String,
    pub provider_code: Option<String>,
    pub details: Value,
    pub created_at: Timestamp,
}

/// The newest alerts first, of one kind if given, after `cursor` (the last id of the previous
/// page). At most `limit` rows. A cursor that names no alert (deleted meanwhile) gives an
/// empty page, as the other lists do.
pub async fn list(
    pool: &PgPool,
    kind: Option<&str>,
    cursor: Option<Uuid>,
    limit: i64,
) -> Result<Vec<AlertRow>, sqlx::Error> {
    sqlx::query_as::<_, AlertRow>(
        "SELECT a.id, a.kind, a.provider_code, a.details, a.created_at FROM alerts a
          WHERE ($1::text IS NULL OR a.kind = $1)
            AND ($2::uuid IS NULL
                 OR (a.created_at, a.id) < (SELECT c.created_at, c.id FROM alerts c WHERE c.id = $2))
          ORDER BY a.created_at DESC, a.id DESC
          LIMIT $3",
    )
    .bind(kind)
    .bind(cursor)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Deletes alerts older than `KEPT_DAYS`, in batches. Run by the maintenance loop.
pub async fn delete_old(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut deleted = 0;
    loop {
        let batch = sqlx::query(
            "DELETE FROM alerts WHERE id IN (
                 SELECT id FROM alerts WHERE created_at < now() - make_interval(days => $1)
                  LIMIT $2)",
        )
        .bind(KEPT_DAYS)
        .bind(DELETE_BATCH)
        .execute(pool)
        .await?
        .rows_affected();
        deleted += batch;
        if (batch as i64) < DELETE_BATCH {
            return Ok(deleted);
        }
    }
}
