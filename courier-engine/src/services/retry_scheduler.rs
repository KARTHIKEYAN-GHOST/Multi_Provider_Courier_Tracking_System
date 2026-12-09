//! The retry scheduler: the only component that opens a new attempt for an existing job.
//!
//! Closing an attempt (result, dead-letter, reaper) only ever moves a job to RETRYING. This
//! scheduler picks up RETRYING jobs whose `next_attempt_at` has passed and, in one
//! transaction, moves the job to QUEUED with `attempt + 1`, inserts the `job_attempts` row
//! and writes the `job.track` outbox message. One logical attempt therefore has exactly one
//! outbox row, and no two actors can schedule competing retries.

use crate::timestamp::Timestamp;
use sqlx::{PgConnection, PgPool};
use time::Duration;
use uuid::Uuid;

use super::dispatch::enqueue_job_track;
use crate::db::{providers, tracking};
use crate::domain::ErrorClass;

#[derive(sqlx::FromRow)]
struct DueJob {
    id: Uuid,
    attempt: i32,
    correlation_id: Uuid,
    tracking_number: String,
    adapter_id: Uuid,
    queue_wait_max_ms: i32,
    shipment_id: Uuid,
    provider_id: Uuid,
}

/// How long a retry held back (its adapter under repair) or skipped after an error waits
/// before the scheduler looks at it again.
const RETRY_RECHECK_SECONDS: i32 = 300;

/// Opens the next attempt for up to `limit` due jobs. Returns how many it opened.
///
/// A retry gets the same checks as a new lookup (bug fixes 2, item 2): a job whose provider or
/// adapter was switched off, or whose login the courier refused meanwhile, is closed as FAILED
/// instead of signing in again with a refused login (which can lock the courier account); one
/// whose adapter is under repair waits. Each job is handled inside its own savepoint, so a
/// job that cannot be handled is skipped and looked at later, without undoing the others
/// (item 8). Providers are locked in one order before any job is handled, so this scheduler
/// and the polling scheduler cannot deadlock on their rate-limit rows.
pub async fn open_due_attempts(pool: &PgPool, limit: i64) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // SKIP LOCKED lets several scheduler instances run without ever picking the same job.
    let due = sqlx::query_as::<_, DueJob>(
        "SELECT j.id, j.attempt, j.correlation_id, s.tracking_number,
                j.adapter_id, p.queue_wait_max_ms, j.shipment_id, p.id AS provider_id
         FROM tracking_jobs j
         JOIN shipments s ON s.id = j.shipment_id
         JOIN providers p ON p.id = s.provider_id
         WHERE j.status = 'RETRYING' AND j.next_attempt_at <= clock_timestamp()
         ORDER BY j.next_attempt_at
         LIMIT $1
         FOR UPDATE OF j SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let providers: Vec<Uuid> = due.iter().map(|job| job.provider_id).collect();
    providers::lock_in_order(&mut tx, &providers).await?;

    let mut opened = 0;
    for job in due {
        let mut savepoint = sqlx::Connection::begin(&mut *tx).await?;
        match open_one(&mut savepoint, &job).await {
            Ok(true) => {
                savepoint.commit().await?;
                opened += 1;
            }
            Ok(false) => savepoint.commit().await?,
            Err(error) => {
                savepoint.rollback().await?;
                tracing::error!(job_id = %job.id, %error, "retry could not be opened; looked at again later");
                sqlx::query(
                    "UPDATE tracking_jobs SET next_attempt_at = clock_timestamp() + $2 * interval '1 second'
                      WHERE id = $1",
                )
                .bind(job.id)
                .bind(RETRY_RECHECK_SECONDS)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(opened)
}

/// Opens the next attempt of one job, holds it back, or closes it. True when an attempt
/// was opened.
/// Whether a lookup that already exists may go on (a retry, or a resume after a person's
/// answer): the checks a new lookup gets, in one place for both (bug fixes 2, item 2; bug
/// fixes 3c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MayContinue {
    Yes,
    /// Not now: the adapter is being repaired.
    Held,
    /// Never: the lookup ends with this error.
    No(ErrorClass, &'static str),
}

pub fn may_continue(target: &providers::DispatchTarget) -> MayContinue {
    if !target.enabled {
        return MayContinue::No(
            ErrorClass::Internal,
            "the courier or its adapter has been switched off",
        );
    }
    if target.login_refused() {
        return MayContinue::No(
            ErrorClass::AuthInvalid,
            "the courier refused the stored login; a new one must be stored",
        );
    }
    if let Some(reason) = target.blocked_reason() {
        return MayContinue::No(ErrorClass::Internal, reason);
    }
    if target.under_repair {
        return MayContinue::Held;
    }
    MayContinue::Yes
}

async fn open_one(conn: &mut PgConnection, job: &DueJob) -> Result<bool, sqlx::Error> {
    // The courier's site is not answering (A17): the retry waits until the breaker ends.
    let deferred = sqlx::query(
        "UPDATE tracking_jobs j SET next_attempt_at = p.breaker_until
           FROM providers p
          WHERE j.id = $1 AND p.id = $2 AND p.breaker_until > clock_timestamp()",
    )
    .bind(job.id)
    .bind(job.provider_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if deferred > 0 {
        return Ok(false);
    }
    let target = providers::dispatch_target_by_adapter(conn, job.adapter_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let target = providers::scoped(conn, target, job.shipment_id).await?;
    let mut decision = may_continue(&target);
    // A canary of a merged fix goes through the pause it is there to end (Review_1 part 3a).
    if matches!(decision, MayContinue::Held) && super::verification::is_canary(conn, job.id).await?
    {
        decision = MayContinue::Yes;
    }
    if let MayContinue::No(class, reason) = decision {
        sqlx::query(
            "UPDATE tracking_jobs SET status = 'FAILED', outcome = 'FAILURE',
                    last_error_class = $2, last_error_message = $3, next_attempt_at = NULL,
                    completed_at = clock_timestamp(), updated_at = clock_timestamp()
              WHERE id = $1 AND status = 'RETRYING'",
        )
        .bind(job.id)
        .bind(class)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
        // Polling picks the shipment up again once the provider is available. Not waited
        // for: polling locks the shipment before the provider rows this batch holds, so
        // waiting could deadlock; a shipment polling holds gets its next time from it.
        super::polling::schedule_next_poll_unless_busy(conn, job.shipment_id).await?;
        tracing::warn!(job_id = %job.id, reason, "retry not opened; the job is closed");
        return Ok(false);
    }
    if decision == MayContinue::Held {
        sqlx::query(
            "UPDATE tracking_jobs SET next_attempt_at = clock_timestamp() + $2 * interval '1 second'
              WHERE id = $1",
        )
        .bind(job.id)
        .bind(RETRY_RECHECK_SECONDS)
        .execute(&mut *conn)
        .await?;
        return Ok(false);
    }

    let now: Timestamp = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    // A fresh queue-wait deadline for the new attempt; the execution deadline starts
    // again only when a worker reports job.started.
    let queue_deadline_at = now + Duration::milliseconds(i64::from(job.queue_wait_max_ms));
    let attempt = job.attempt + 1;
    sqlx::query(
        "UPDATE tracking_jobs SET
             status = 'QUEUED', attempt = $2, queue_deadline_at = $3,
             execution_deadline_at = NULL, next_attempt_at = NULL, updated_at = $4
         WHERE id = $1",
    )
    .bind(job.id)
    .bind(attempt)
    .bind(queue_deadline_at)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    tracking::insert_attempt(conn, job.id, attempt, now).await?;
    enqueue_job_track(
        conn,
        &target,
        job.id,
        attempt,
        &job.tracking_number,
        job.correlation_id,
        now,
    )
    .await?;
    tracing::info!(job_id = %job.id, attempt, correlation_id = %job.correlation_id, "retry attempt opened");
    Ok(true)
}
