//! Archiving and retention: the periodic clean-up that keeps the database from growing
//! without bound and lets couriers reuse tracking numbers.
//!
//! 1. **Archive.** A shipment row is one generation of a tracking number. It is closed
//!    (`archived_at`) when it has been finished for longer than its provider's reuse window,
//!    or when nobody has been subscribed and nothing has happened for that long. A later
//!    request for the same number then starts a new generation.
//! 2. **Purge.** `RETENTION_DAYS` after archiving, the shipment's events and raw provider
//!    responses are deleted. The shipment row, its jobs and the users' subscriptions stay as
//!    a record of what was tracked.
//! 3. **Messages.** Sent outbox rows and inbox (dedupe) rows are deleted after a few days.
//!
//! Every step works in bounded batches, skips rows another instance has locked, and can be
//! run by several Engine instances at once.

use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct RetentionSettings {
    /// Days between archiving a shipment and deleting its events. 0 = never delete.
    pub retention_days: i32,
    /// Days a sent outbox message is kept. 0 = keep forever.
    pub outbox_retention_days: i32,
    /// Days an inbox (dedupe) row is kept. 0 = keep forever.
    pub inbox_retention_days: i32,
    /// Rows handled per statement.
    pub batch: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MaintenanceReport {
    pub shipments_archived: u64,
    pub shipments_purged: u64,
    pub events_deleted: u64,
    pub raw_responses_deleted: u64,
    pub outbox_rows_deleted: u64,
    pub inbox_rows_deleted: u64,
    pub dead_letters_deleted: u64,
    pub held_credentials_deleted: u64,
    pub builds_failed_waiting_for_login: u64,
}

impl MaintenanceReport {
    pub fn is_empty(&self) -> bool {
        *self == MaintenanceReport::default()
    }
}

/// Closes up to `limit` shipments whose generation is over. Returns how many.
pub async fn archive_due(pool: &PgPool, limit: i64) -> Result<u64, sqlx::Error> {
    // The shipment lock is the one job creation takes first, so no job can appear for a
    // shipment while it is being archived (and a database trigger refuses it regardless).
    let result = sqlx::query(
        "WITH due AS (
             SELECT s.id FROM shipments s
             JOIN providers p ON p.id = s.provider_id
             WHERE s.archived_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                               WHERE j.shipment_id = s.id
                                 AND j.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED'))
               AND (
                   -- finished for longer than the reuse window
                   s.terminal_at < clock_timestamp() - p.reuse_window_days * interval '1 day'
                   -- or: no subscriber, and nothing has happened for that long
                   OR (NOT EXISTS (SELECT 1 FROM tracking_requests r
                                   WHERE r.shipment_id = s.id AND r.status = 'active')
                       AND GREATEST(
                               s.created_at,
                               COALESCE(s.last_change_at, s.created_at),
                               COALESCE((SELECT max(r.cancelled_at) FROM tracking_requests r
                                         WHERE r.shipment_id = s.id), s.created_at)
                           ) < clock_timestamp() - p.reuse_window_days * interval '1 day')
               )
             ORDER BY s.id
             LIMIT $1
             FOR UPDATE OF s SKIP LOCKED
         )
         UPDATE shipments s
         SET archived_at = clock_timestamp(), next_poll_at = NULL, updated_at = clock_timestamp()
         FROM due WHERE s.id = due.id",
    )
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Deletes the events and raw responses of up to `limit` shipments archived more than
/// `retention_days` ago. Returns (shipments, events, raw responses).
pub async fn purge_due(
    pool: &PgPool,
    retention_days: i32,
    limit: i64,
) -> Result<(u64, u64, u64), sqlx::Error> {
    if retention_days <= 0 {
        return Ok((0, 0, 0));
    }
    let mut tx = pool.begin().await?;
    let shipments: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shipments
         WHERE archived_at < clock_timestamp() - $1 * interval '1 day' AND purged_at IS NULL
         ORDER BY archived_at
         LIMIT $2
         FOR UPDATE SKIP LOCKED",
    )
    .bind(retention_days)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    if shipments.is_empty() {
        return Ok((0, 0, 0));
    }
    // Events refer to raw responses, so they go first.
    let events = sqlx::query("DELETE FROM tracking_events WHERE shipment_id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let raw = sqlx::query("DELETE FROM raw_tracking_responses WHERE shipment_id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("UPDATE shipments SET purged_at = clock_timestamp() WHERE id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((shipments.len() as u64, events, raw))
}

/// A parked outbox message (no queue took it) is kept this long for an operator to look at,
/// then deleted with the sent ones: its lookup was closed by the reaper long before, and
/// nothing else ever removed it (bug fixes 4c2a).
pub const PARKED_OUTBOX_DAYS: i32 = 30;

/// Deletes old sent outbox rows, old parked ones and old inbox rows. Returns (outbox, inbox).
///
/// Pending outbox rows are never deleted. Inbox rows only stop an identical message from
/// being handled twice; after weeks no such duplicate can still be in flight, and the guarded
/// state transitions would make it harmless anyway.
pub async fn clean_messages(
    pool: &PgPool,
    settings: &RetentionSettings,
) -> Result<(u64, u64), sqlx::Error> {
    let mut outbox = 0;
    if settings.outbox_retention_days > 0 {
        outbox = sqlx::query(
            "DELETE FROM outbox_messages WHERE message_id IN (
                 SELECT message_id FROM outbox_messages
                 WHERE (status = 'sent' AND sent_at < clock_timestamp() - $1 * interval '1 day')
                    OR (status = 'parked'
                        AND created_at < clock_timestamp() - GREATEST($1, $3) * interval '1 day')
                 LIMIT $2 FOR UPDATE SKIP LOCKED)",
        )
        .bind(settings.outbox_retention_days)
        .bind(settings.batch)
        .bind(PARKED_OUTBOX_DAYS)
        .execute(pool)
        .await?
        .rows_affected();
    }
    let mut inbox = 0;
    if settings.inbox_retention_days > 0 {
        inbox = sqlx::query(
            "DELETE FROM processed_messages WHERE (consumer, message_id) IN (
                 SELECT consumer, message_id FROM processed_messages
                 WHERE processed_at < clock_timestamp() - $1 * interval '1 day'
                 LIMIT $2 FOR UPDATE SKIP LOCKED)",
        )
        .bind(settings.inbox_retention_days)
        .bind(settings.batch)
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok((outbox, inbox))
}

/// Deletes dead letters older than the shipments' retention (audit 2026-12-04 L4: they were
/// kept for ever, with the tracking numbers of their messages). None when shipments are
/// never deleted.
pub async fn purge_dead_letters(
    pool: &PgPool,
    settings: &RetentionSettings,
) -> Result<u64, sqlx::Error> {
    if settings.retention_days <= 0 {
        return Ok(0);
    }
    Ok(sqlx::query(
        "DELETE FROM dead_letters WHERE id IN (
             SELECT id FROM dead_letters
              WHERE created_at < clock_timestamp() - $1 * interval '1 day'
              LIMIT $2 FOR UPDATE SKIP LOCKED)",
    )
    .bind(settings.retention_days)
    .bind(settings.batch)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Days a requester's held secret waits for its courier's site to be approved (Phase 3).
pub const HELD_SECRET_DAYS: i32 = 30;
/// Days a held secret is kept after its courier failed: nobody will approve its site.
pub const HELD_SECRET_FAILED_DAYS: i32 = 7;

/// Deletes held secrets nobody released: older than `HELD_SECRET_DAYS`, or of a courier that
/// has been failed for `HELD_SECRET_FAILED_DAYS`. A secret a user typed is not kept for ever
/// on the chance of an approval. Deleted, not only revoked (Phase 6, L3): a revoked row still
/// held the ciphertext. A held row was never handed to a lookup, so no attempt points at it.
pub async fn delete_stale_held(pool: &PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM provider_credentials
          WHERE id IN (
             SELECT c.id FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
              WHERE c.held_at IS NOT NULL
                AND (c.held_at < clock_timestamp() - $1 * interval '1 day'
                     OR (p.status = 'failed'
                         AND p.updated_at < clock_timestamp() - $2 * interval '1 day'))
              LIMIT $3 FOR UPDATE OF c SKIP LOCKED)",
    )
    .bind(HELD_SECRET_DAYS)
    .bind(HELD_SECRET_FAILED_DAYS)
    .bind(batch)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Days a courier's build waits, paused, for a login before it fails (Phase 6, L3).
pub const LOGIN_WAIT_DAYS: i32 = 7;

/// Fails the builds that waited `LOGIN_WAIT_DAYS` for a login nobody gave, and deletes the
/// secrets requesters typed for them and that are still held: they would never be used. The
/// courier shows `failed` with a plain message; `admin retry-provider` starts it again.
/// Returns how many builds failed.
pub async fn fail_unanswered_logins(pool: &PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let failed: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE providers SET waiting_for_login = false, build_failure = $1,
                              needs_login_since = NULL, updated_at = now()
          WHERE id IN (SELECT id FROM providers
                        WHERE status = 'failed' AND waiting_for_login AND build_failure = $2
                          AND needs_login_since < clock_timestamp() - $3 * interval '1 day'
                        LIMIT $4 FOR UPDATE SKIP LOCKED)
         RETURNING id",
    )
    .bind(crate::services::repairs::LOGIN_NEVER_GIVEN)
    .bind(crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE)
    .bind(LOGIN_WAIT_DAYS)
    .bind(batch)
    .fetch_all(&mut *tx)
    .await?;
    if !failed.is_empty() {
        sqlx::query(
            "DELETE FROM provider_credentials
              WHERE provider_id = ANY($1) AND held_at IS NOT NULL AND revoked_at IS NULL",
        )
        .bind(&failed)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(failed.len() as u64)
}

/// One complete maintenance pass: repeats every step until nothing is left to do.
pub async fn run_maintenance(
    pool: &PgPool,
    settings: &RetentionSettings,
) -> Result<MaintenanceReport, sqlx::Error> {
    let mut report = MaintenanceReport::default();
    loop {
        let archived = archive_due(pool, settings.batch).await?;
        report.shipments_archived += archived;
        if (archived as i64) < settings.batch {
            break;
        }
    }
    loop {
        let (shipments, events, raw) =
            purge_due(pool, settings.retention_days, settings.batch).await?;
        report.shipments_purged += shipments;
        report.events_deleted += events;
        report.raw_responses_deleted += raw;
        if (shipments as i64) < settings.batch {
            break;
        }
    }
    loop {
        let (outbox, inbox) = clean_messages(pool, settings).await?;
        report.outbox_rows_deleted += outbox;
        report.inbox_rows_deleted += inbox;
        if (outbox as i64) < settings.batch && (inbox as i64) < settings.batch {
            break;
        }
    }
    loop {
        let deleted = purge_dead_letters(pool, settings).await?;
        report.dead_letters_deleted += deleted;
        if (deleted as i64) < settings.batch {
            break;
        }
    }
    loop {
        let failed = fail_unanswered_logins(pool, settings.batch).await?;
        report.builds_failed_waiting_for_login += failed;
        if (failed as i64) < settings.batch {
            break;
        }
    }
    loop {
        let deleted = delete_stale_held(pool, settings.batch).await?;
        report.held_credentials_deleted += deleted;
        if (deleted as i64) < settings.batch {
            break;
        }
    }
    Ok(report)
}
