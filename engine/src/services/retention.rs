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
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct RetentionSettings {
    /// Days between archiving a shipment and deleting its events. 0 = never delete.
    pub retention_days: i32,
    /// Days a sent outbox message is kept. 0 = keep forever.
    pub outbox_retention_days: i32,
    /// Days an inbox (dedupe) row is kept. 0 = keep forever.
    pub inbox_retention_days: i32,
    /// Days a run's telemetry is kept after the run ended (its index line stays). 0 = forever.
    pub telemetry_retention_days: i32,
    /// Days the content of a run's files is kept (DAF Phase 15). 0 = as long as the run.
    pub file_retention_days: i32,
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
    pub telemetry_runs_deleted: u64,
    pub telemetry_events_deleted: u64,
    pub telemetry_system_events_deleted: u64,
    pub files_deleted: u64,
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
                   -- a run of a task, as long after it was asked for
                   OR (s.inputs IS NOT NULL
                       AND s.created_at < clock_timestamp() - p.reuse_window_days * interval '1 day')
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
    // What a run was given and what it gave back (DAF Phase 13).
    sqlx::query("DELETE FROM task_results WHERE shipment_id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?;
    // Its files, and where it was sent (DAF Phase 15).
    sqlx::query("DELETE FROM task_files WHERE shipment_id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM run_deliveries WHERE shipment_id = ANY($1)")
        .bind(&shipments)
        .execute(&mut *tx)
        .await?;
    // And the sentences that may repeat it: why it was not possible, what was asked on the way.
    for sql in [
        "UPDATE adapter_execution_logs l SET error_message = NULL
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE l.job_id = j.id AND s.id = ANY($1) AND s.inputs IS NOT NULL
            AND l.error_message IS NOT NULL",
        "UPDATE job_attempts a SET error_message = NULL
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE a.job_id = j.id AND s.id = ANY($1) AND s.inputs IS NOT NULL
            AND a.error_message IS NOT NULL",
        "UPDATE human_interventions i SET prompt = '[deleted]'
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE i.job_id = j.id AND s.id = ANY($1) AND s.inputs IS NOT NULL",
        "UPDATE tracking_jobs j SET last_error_message = NULL
           FROM shipments s
          WHERE s.id = j.shipment_id AND s.id = ANY($1) AND s.inputs IS NOT NULL
            AND j.last_error_message IS NOT NULL",
    ] {
        sqlx::query(sql).bind(&shipments).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE shipments SET purged_at = clock_timestamp(), inputs_key = NULL,
                inputs = CASE WHEN inputs IS NOT NULL THEN '{}'::jsonb END
          WHERE id = ANY($1)",
    )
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
/// has been failed (with no automatic round to come) or without online tracking for
/// `HELD_SECRET_FAILED_DAYS`. A secret a user typed is not kept for ever
/// on the chance of an approval. Deleted, not only revoked (Phase 6, L3): a revoked row still
/// held the ciphertext. A held row was never handed to a lookup, so no attempt points at it.
pub async fn delete_stale_held(pool: &PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM provider_credentials
          WHERE id IN (
             SELECT c.id FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
              WHERE c.held_at IS NOT NULL
                AND (c.held_at < clock_timestamp() - $1 * interval '1 day'
                     -- Not while an automatic round is still to come (Phase 7.4): its site
                     -- may yet be approved. A courier with no online tracking keeps none
                     -- for long either (Phase 7.1).
                     OR (p.status IN ('failed', 'no_online_tracking')
                         AND p.next_round_at IS NULL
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
    super::task_requests::purge(pool, settings.retention_days).await?;
    // DAF Phase 15: files nobody needs any more, and what became of set times long ago.
    loop {
        let deleted =
            super::files::clean(pool, settings.file_retention_days, settings.batch).await?;
        report.files_deleted += deleted;
        if (deleted as i64) < settings.batch {
            break;
        }
    }
    super::schedules::clean(pool).await?;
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
    loop {
        let purged = crate::observe::retention::purge_runs(
            pool,
            settings.telemetry_retention_days,
            settings.batch,
        )
        .await?;
        report.telemetry_runs_deleted += purged.runs;
        report.telemetry_events_deleted += purged.events;
        if (purged.runs as i64) < settings.batch {
            break;
        }
    }
    loop {
        let deleted = crate::observe::retention::purge_system(
            pool,
            settings.telemetry_retention_days,
            settings.batch,
        )
        .await?;
        report.telemetry_system_events_deleted += deleted;
        if (deleted as i64) < settings.batch {
            break;
        }
    }
    Ok(report)
}

/// Rows rewritten per maintenance pass by the one-time steps below: small, so a pass stays short
/// while they work through a large table.
pub const REWRITE_BATCH: i64 = 500;

/// A12: shipments stored before Phase 9 get the new number key (look-alike letters, other
/// scripts' digits and symbols folded), computed here in Rust so the Unicode rules live in one
/// place. Returns how many were rewritten; 0 once none is left.
pub async fn rekey_shipments(pool: &PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, tracking_number FROM shipments WHERE number_key_version = 1
          ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(batch)
    .fetch_all(&mut *tx)
    .await?;
    for (id, number) in &rows {
        sqlx::query("UPDATE shipments SET number_key = $2, number_key_version = 2 WHERE id = $1")
            .bind(id)
            .bind(crate::domain::tracking_number::match_key(number))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(rows.len() as u64)
}

/// An unmasked courier event (stored before Phase 9), with what masking needs.
#[derive(sqlx::FromRow)]
struct Unmasked {
    id: Uuid,
    raw_status: String,
    raw_description: Option<String>,
    location: Option<serde_json::Value>,
    access_scope: String,
    tracking_number: String,
}

/// A15: courier events stored before Phase 9 are masked once, as new ones are: the wording
/// always, the description and place on a shipment others may share. Two events that become
/// the same are one: the younger is deleted. Returns how many were looked at.
pub async fn mask_stored_events(pool: &PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let rows: Vec<Unmasked> = sqlx::query_as(
        "SELECT e.id, e.raw_status, e.raw_description, e.location,
                s.access_scope, s.tracking_number
           FROM tracking_events e JOIN shipments s ON s.id = e.shipment_id
          WHERE e.masked_version = 0 AND e.source = 'courier'
          ORDER BY e.id LIMIT $1 FOR UPDATE OF e SKIP LOCKED",
    )
    .bind(batch)
    .fetch_all(&mut *tx)
    .await?;
    mask_rows(&mut tx, &rows).await?;
    tx.commit().await?;
    Ok(rows.len() as u64)
}

/// The unmasked events of one shipment are masked now, before a new answer is matched
/// against them (review of Phase 9): a new answer is masked before its keys are made, so an
/// old event still holding a phone number or name matched neither key, was stored a second
/// time and withdrawn as missing until the background pass reached it. The caller holds the
/// shipment row lock.
pub(crate) async fn mask_shipment_events(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    let rows: Vec<Unmasked> = sqlx::query_as(
        "SELECT e.id, e.raw_status, e.raw_description, e.location,
                s.access_scope, s.tracking_number
           FROM tracking_events e JOIN shipments s ON s.id = e.shipment_id
          WHERE e.shipment_id = $1 AND e.masked_version = 0 AND e.source = 'courier'
          ORDER BY e.id FOR UPDATE OF e",
    )
    .bind(shipment_id)
    .fetch_all(&mut *conn)
    .await?;
    mask_rows(conn, &rows).await
}

async fn mask_rows(conn: &mut PgConnection, rows: &[Unmasked]) -> Result<(), sqlx::Error> {
    for row in rows {
        let mask =
            |text: &str| crate::text::mask_personal(text, Some(&row.tracking_number)).into_owned();
        let shared = !crate::db::providers::scope_is_private(&row.access_scope);
        let raw_status = mask(&row.raw_status);
        let (raw_description, location) = if shared {
            let mut location = row.location.clone();
            if let Some(place) = location.as_mut()
                && let Some(raw) = place.get("raw").and_then(|r| r.as_str()).map(mask)
            {
                place["raw"] = serde_json::Value::String(raw);
            }
            (row.raw_description.as_deref().map(mask), location)
        } else {
            (row.raw_description.clone(), row.location.clone())
        };
        if raw_status == row.raw_status
            && raw_description == row.raw_description
            && location == row.location
        {
            sqlx::query("UPDATE tracking_events SET masked_version = 1 WHERE id = $1")
                .bind(row.id)
                .execute(&mut *conn)
                .await?;
            continue;
        }
        // The same event stored twice once masked: the older one stays.
        let twin: Option<Uuid> = sqlx::query_scalar(
            "SELECT o.id FROM tracking_events e, tracking_events o
              WHERE e.id = $1 AND o.shipment_id = e.shipment_id AND o.id <> e.id
                AND o.dedupe_key = tracking_event_key_v2($2, e.occurred_at, $3, $4,
                                                         e.time_precision)",
        )
        .bind(row.id)
        .bind(&raw_status)
        .bind(&raw_description)
        .bind(&location)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(twin) = twin {
            let younger = twin.max(row.id);
            sqlx::query("DELETE FROM tracking_events WHERE id = $1")
                .bind(younger)
                .execute(&mut *conn)
                .await?;
            if younger == row.id {
                continue;
            }
        }
        sqlx::query(
            "UPDATE tracking_events e SET
                 raw_status = $2, raw_description = $3, location = $4,
                 normalized_status = COALESCE((SELECT m.normalized_status
                                                 FROM provider_status_mappings m
                                                 JOIN shipments s ON s.provider_id = m.provider_id
                                                WHERE s.id = e.shipment_id AND m.raw_status = $2),
                                              e.normalized_status),
                 dedupe_key = tracking_event_key_v2($2, e.occurred_at, $3, $4, e.time_precision),
                 match_key = event_match_key($2, $3, e.occurred_at, e.time_precision),
                 masked_version = 1
              WHERE e.id = $1",
        )
        .bind(row.id)
        .bind(&raw_status)
        .bind(&raw_description)
        .bind(&location)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
