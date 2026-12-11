//! Automatic re-polling: a shipment is looked up again and again until it is finished.
//!
//! Tracking is not one-shot. After the first lookup the Engine keeps asking the provider,
//! on a per-provider policy, until the shipment reaches DELIVERED or RETURNED:
//!
//! - `poll_interval_ms`: time until the next lookup (0 = the provider is never polled)
//! - `poll_max_interval_ms`: the interval doubles after each lookup that brought nothing
//!   new, up to this value; a lookup with a new event resets it
//! - `poll_give_up_days`: polling stops when nothing new has appeared for this long
//!
//! `shipments.next_poll_at` holds the time of the next lookup; NULL means "not scheduled".
//! It is written only while the shipment row is locked, by whoever creates a job (first
//! request, manual refresh, this scheduler) and by the result handler. A poll is an ordinary
//! job with trigger `poll`: retries, timers, rate limiting and dead-lettering all apply.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::dispatch;
use crate::db;
use crate::domain::{JobTrigger, ShipmentStatus};

/// Sets the time of the shipment's next automatic lookup from its provider's policy and the
/// shipment's current back-off, or clears it if the shipment is not to be polled.
/// The caller holds the shipment row lock.
pub async fn schedule_next_poll(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shipments s SET next_poll_at = CASE
                 WHEN p.poll_interval_ms > 0
                      AND s.archived_at IS NULL
                      AND s.current_status NOT IN ('DELIVERED', 'RETURNED')
                 THEN clock_timestamp() + LEAST(
                          GREATEST(p.poll_max_interval_ms, p.poll_interval_ms)::float8,
                          p.poll_interval_ms * power(2::float8, LEAST(s.polls_without_change, 20))
                      ) * interval '1 millisecond'
             END
         FROM providers p
         WHERE s.id = $1 AND p.id = s.provider_id",
    )
    .bind(shipment_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// `schedule_next_poll`, unless another transaction holds the shipment (bug fixes 3c): then
/// that one sets its next time. For a caller that already holds provider rows, which must
/// not wait for a shipment (polling locks shipments first, then providers).
pub async fn schedule_next_poll_unless_busy(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    let free: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM shipments WHERE id = $1 FOR UPDATE SKIP LOCKED")
            .bind(shipment_id)
            .fetch_optional(&mut *conn)
            .await?;
    if free.is_some() {
        schedule_next_poll(conn, shipment_id).await?;
    }
    Ok(())
}

/// How long a lookup held back by a repair waits before the scheduler looks again.
const REPAIR_RECHECK_SECONDS: i32 = 300;

/// Holds a shipment's lookup back while its provider's adapter is being repaired. Unlike the
/// ordinary schedule this does not depend on the provider's poll policy: a lookup somebody
/// asked for must happen once, also for a provider that is never polled.
pub async fn defer_for_repair(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shipments SET next_poll_at = clock_timestamp() + $2 * interval '1 second' WHERE id = $1",
    )
    .bind(shipment_id)
    .bind(REPAIR_RECHECK_SECONDS)
    .execute(conn)
    .await?;
    Ok(())
}

/// A lookup somebody asked for, held back (by a repair or a build) for a courier that is never
/// polled, and now blocked (switched off, no login): the ordinary schedule would drop it, as
/// the courier is never polled. It is held instead and looked at again later, so it happens
/// once the courier is available (audit 2026-12-04 L8). The caller holds the shipment lock.
async fn keep_held_lookup(conn: &mut PgConnection, shipment_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shipments s SET next_poll_at = clock_timestamp() + $2 * interval '1 second'
           FROM providers p
          WHERE s.id = $1 AND p.id = s.provider_id AND s.next_poll_at IS NULL
            AND p.poll_interval_ms = 0 AND s.archived_at IS NULL
            AND s.current_status NOT IN ('DELIVERED', 'RETURNED')",
    )
    .bind(shipment_id)
    .bind(REPAIR_RECHECK_SECONDS)
    .execute(conn)
    .await?;
    Ok(())
}

/// How long a lookup for a courier whose adapter is being built waits before the scheduler
/// looks again. Short: the adapter goes live when its migration is applied, at any moment.
const BUILD_RECHECK_SECONDS: i32 = 60;

/// Holds a shipment's lookup back until its courier's adapter is live.
pub async fn defer_for_build(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shipments SET next_poll_at = clock_timestamp() + $2 * interval '1 second' WHERE id = $1",
    )
    .bind(shipment_id)
    .bind(BUILD_RECHECK_SECONDS)
    .execute(conn)
    .await?;
    Ok(())
}

/// Like `schedule_next_poll`, but leaves an already scheduled lookup where it is.
pub async fn schedule_next_poll_if_unset(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<(), sqlx::Error> {
    let unset: bool =
        sqlx::query_scalar("SELECT next_poll_at IS NULL FROM shipments WHERE id = $1")
            .bind(shipment_id)
            .fetch_one(&mut *conn)
            .await?;
    if unset {
        schedule_next_poll(conn, shipment_id).await?;
    }
    Ok(())
}

/// What one scheduler pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PollStats {
    /// Lookups started.
    pub started: usize,
    /// Due, but a lookup was already running or the provider is unavailable: asked again later.
    pub postponed: usize,
    /// Polling ended: finished, nobody subscribed any more, or nothing new for too long.
    pub stopped: usize,
}

impl PollStats {
    pub fn total(&self) -> usize {
        self.started + self.postponed + self.stopped
    }
}

/// When a number the courier does not know is looked up again, in hours after each "not
/// found": a new consignment can appear hours after booking. After the last, polling stops
/// (`shipments.number_not_found_at`) until the user refreshes (`events::note_not_found`).
pub const NOT_FOUND_RECHECK_HOURS: [i32; 3] = [2, 6, 24];

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    provider_id: Uuid,
    tracking_number: String,
    current_status: ShipmentStatus,
    has_subscriber: bool,
    gave_up: bool,
    /// The courier did not know the number after every re-check, and no new request is owed
    /// a lookup.
    number_not_found: bool,
    provider_status: String,
    /// The courier's breaker is open until then (A17): nothing is asked before.
    breaker_until: Option<crate::timestamp::Timestamp>,
    /// The breaker was open and has ended, and no answer has closed it yet: one shipment is
    /// looked up first (the probe); `probe_running` says one is on its way.
    probing: bool,
    probe_running: bool,
}

// A subscriber whose shipment has had no lookup since they asked: their lookup is owed to
// them, whatever the poll policy says (bug fixes 4c3). It is owed when it was held back (the
// adapter under repair or being built) and handed to this scheduler; without this, a shipment
// with nothing new for `poll_give_up_days` was dropped here and the lookup never ran. The
// first request and its job share a transaction, and with it `now()`.
macro_rules! lookup_owed {
    () => {
        "EXISTS (SELECT 1 FROM tracking_requests r
                  WHERE r.shipment_id = s.id AND r.status = 'active'
                    AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                     WHERE j.shipment_id = s.id AND j.created_at >= r.created_at))"
    };
}

/// Starts a lookup for up to `limit` shipments whose next lookup is due.
///
/// Each due shipment is locked (`SKIP LOCKED`, so several Engine instances share the work and
/// never poll the same shipment twice) and handled in the same transaction that creates its
/// job — the same lock and the same job-creation path the API uses.
pub async fn poll_due(pool: &PgPool, limit: i64) -> Result<PollStats, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let due = sqlx::query_as::<_, Due>(concat!(
        "SELECT s.id, s.provider_id, s.tracking_number, s.current_status,
                EXISTS (SELECT 1 FROM tracking_requests r
                        WHERE r.shipment_id = s.id AND r.status = 'active') AS has_subscriber,
                COALESCE(s.last_change_at, s.created_at)
                    < clock_timestamp() - p.poll_give_up_days * interval '1 day'
                AND NOT ",
        lookup_owed!(),
        " AS gave_up,
                s.number_not_found_at IS NOT NULL AND NOT ",
        lookup_owed!(),
        " AS number_not_found,
                p.status AS provider_status,
                CASE WHEN p.breaker_until > clock_timestamp() THEN p.breaker_until END
                    AS breaker_until,
                p.breaker_level > 0 AND NOT COALESCE(p.breaker_until > clock_timestamp(), false)
                    AS probing,
                p.breaker_level > 0 AND EXISTS (
                    SELECT 1 FROM tracking_jobs pj JOIN shipments ps ON ps.id = pj.shipment_id
                     WHERE ps.provider_id = p.id AND pj.completed_at IS NULL) AS probe_running
         FROM shipments s
         JOIN providers p ON p.id = s.provider_id
         WHERE s.next_poll_at <= clock_timestamp() AND s.archived_at IS NULL
           -- DAF Phase 3 (M6): no job is made while the kill switch stops the courier.
           AND daf_paused(p.code) IS NULL
         ORDER BY s.next_poll_at
         LIMIT $1
         FOR UPDATE OF s SKIP LOCKED",
    ))
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;

    let providers: Vec<Uuid> = due.iter().map(|shipment| shipment.provider_id).collect();
    db::providers::lock_in_order(&mut tx, &providers).await?;

    let mut stats = PollStats::default();
    let mut probes = std::collections::HashSet::new();
    for shipment in due {
        // A17: one probe per courier whose breaker just ended; its other shipments wait.
        if shipment.probing && (shipment.probe_running || !probes.insert(shipment.provider_id)) {
            defer_for_build(&mut tx, shipment.id).await?;
            stats.postponed += 1;
            continue;
        }
        // Each shipment in its own savepoint: one that cannot be handled is looked at again
        // later instead of undoing (and blocking) the whole batch (bug fixes 2, item 8).
        let mut savepoint = sqlx::Connection::begin(&mut *tx).await?;
        match poll_one(&mut savepoint, &shipment, &mut stats).await {
            Ok(()) => savepoint.commit().await?,
            Err(error) => {
                savepoint.rollback().await?;
                tracing::error!(shipment_id = %shipment.id, %error, "poll could not be started; looked at again later");
                defer_for_repair(&mut tx, shipment.id).await?;
                stats.postponed += 1;
            }
        }
    }
    tx.commit().await?;
    Ok(stats)
}

async fn poll_one(
    conn: &mut PgConnection,
    shipment: &Due,
    stats: &mut PollStats,
) -> Result<(), sqlx::Error> {
    // Polling continues only while somebody is subscribed and the shipment can still change.
    // A courier with no online tracking has nothing to look up (Phase 7.1); a re-check that
    // starts a build schedules its waiting lookups again.
    if shipment.current_status.is_terminal()
        || !shipment.has_subscriber
        || shipment.gave_up
        || shipment.number_not_found
        || shipment.provider_status == "no_online_tracking"
    {
        sqlx::query("UPDATE shipments SET next_poll_at = NULL WHERE id = $1")
            .bind(shipment.id)
            .execute(&mut *conn)
            .await?;
        stats.stopped += 1;
        return Ok(());
    }
    // The courier's site is not answering (A17): asked again when the breaker ends.
    if let Some(until) = shipment.breaker_until {
        sqlx::query("UPDATE shipments SET next_poll_at = $2 WHERE id = $1")
            .bind(shipment.id)
            .bind(until)
            .execute(&mut *conn)
            .await?;
        stats.postponed += 1;
        return Ok(());
    }
    let target = db::providers::dispatch_target_by_id(conn, shipment.provider_id).await?;
    if target.is_none() && shipment.provider_status == "building" {
        // The adapter is still being built: look again shortly.
        defer_for_build(conn, shipment.id).await?;
        stats.postponed += 1;
        return Ok(());
    }
    let target = match target {
        Some(target) => Some(db::providers::scoped(conn, target, shipment.id).await?),
        None => None,
    };
    if target
        .as_ref()
        .is_some_and(|t| t.blocked_reason().is_none() && t.under_repair)
    {
        defer_for_repair(conn, shipment.id).await?;
        stats.postponed += 1;
        return Ok(());
    }
    // Blocked: switched off (no dispatch target at all), or without a usable login. Review of
    // L8: a switched-off courier dropped the held lookup too.
    let blocked = target.as_ref().is_none_or(|t| t.blocked_reason().is_some());
    let job_id = match target {
        // A disabled provider, a missing credential or a refused login pauses polling; it
        // resumes by itself once the provider is available again.
        Some(target) if target.blocked_reason().is_none() => {
            dispatch::ensure_job(
                conn,
                &target,
                shipment.id,
                &shipment.tracking_number,
                JobTrigger::Poll,
                Uuid::now_v7(),
                None,
            )
            .await?
        }
        _ => None,
    };
    match job_id {
        Some(job_id) => {
            tracing::debug!(shipment_id = %shipment.id, %job_id, "poll started");
            stats.started += 1;
        }
        None => {
            // `ensure_job` schedules the next lookup only when it creates a job.
            schedule_next_poll(conn, shipment.id).await?;
            if blocked {
                keep_held_lookup(conn, shipment.id).await?;
            }
            stats.postponed += 1;
        }
    }
    Ok(())
}
