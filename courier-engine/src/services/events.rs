//! Handling of worker events (`job.started`, `job.result`, `job.intervention_required`)
//! consumed from `engine.events`.
//!
//! Delivery is at-least-once and unordered, so every handler is idempotent and makes no
//! assumption about which message arrives first:
//!
//! - the inbox (`processed_messages`) stops the same message from being applied twice;
//! - both handlers upsert the execution log on `execution_id`, so `job.result` may arrive
//!   before, after, or without `job.started`;
//! - the attempt is closed through the guarded `close_attempt`, so the first result wins.
//!
//! Everything a message causes is written in one transaction together with its inbox row.
//! The caller acknowledges the message only after that transaction has committed.

use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::close_attempt::{ClosedBy, Closure, RetryPolicy, close_attempt};
use crate::domain::{ErrorClass, JobOutcome};
use crate::messaging::contracts::{
    Envelope, IncomingEvent, JobResult, JobStarted, parse_incoming_event,
};

/// Inbox name of the event consumer.
pub const CONSUMER: &str = "engine.events";

/// What the consumer should do with the delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handled {
    /// Applied (or deliberately ignored); acknowledge.
    Processed,
    /// This exact message was applied before; acknowledge.
    Duplicate,
    /// The message can never be processed (malformed, unsupported version, unknown job).
    /// Reject without requeue so RabbitMQ parks it in `engine.events.dlq`.
    Rejected(String),
}

/// Who published an event, as RabbitMQ verified it (the message's `user_id`, which the broker
/// refuses to deliver unless it is the publishing connection's own account).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender<'a> {
    /// The Engine's own account (the end-to-end tests run workers with it). It may already do
    /// everything in the vhost, so its events are not limited to one adapter.
    Engine,
    /// A worker's account `adapter-<key>`: it may only report on jobs of that adapter.
    Adapter(&'a str),
}

/// The account name of an adapter's worker; see `infrastructure/worker-accounts.sh`.
pub const ADAPTER_ACCOUNT_PREFIX: &str = "adapter-";

impl<'a> Sender<'a> {
    /// Maps a message's `user_id` to a sender; `None` for a message that names no account, or
    /// one that is neither the Engine's nor an adapter's.
    pub fn from_user_id(user_id: Option<&'a str>, engine_user: &str) -> Option<Sender<'a>> {
        let user = user_id?;
        if user == engine_user {
            return Some(Sender::Engine);
        }
        let key = user.strip_prefix(ADAPTER_ACCOUNT_PREFIX)?;
        let valid = (1..=50).contains(&key.len())
            && key.starts_with(|c: char| c.is_ascii_lowercase())
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        valid.then_some(Sender::Adapter(key))
    }
}

/// Whether `sender` may report on the event's job: an adapter only on jobs of its own provider,
/// and only in its own name.
async fn sender_may_report(
    conn: &mut PgConnection,
    sender: Sender<'_>,
    event: &IncomingEvent,
) -> Result<Result<(), String>, sqlx::Error> {
    let Sender::Adapter(key) = sender else {
        return Ok(Ok(()));
    };
    if event.adapter_key() != key {
        return Ok(Err(format!(
            "sent by the account of adapter {key} in the name of another adapter"
        )));
    }
    let owns: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tracking_jobs j
                          JOIN shipments s ON s.id = j.shipment_id
                          JOIN adapters a ON a.provider_id = s.provider_id
                         WHERE j.id = $1 AND a.key = $2)",
    )
    .bind(event.job_id())
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if owns {
        Ok(())
    } else {
        Err(format!(
            "adapter {key} reported on a job that is not its own"
        ))
    })
}

/// Processes one message body from `engine.events`, sent by `sender`.
///
/// `Err`: nothing was committed. The consumer gives the delivery back and tries it again if
/// the error says nothing about the message (`broker::is_transient`: the database is away,
/// a deadlock, ...), and parks it after a few tries if it comes from the message's data.
pub async fn handle_event(
    pool: &PgPool,
    body: &[u8],
    sender: Sender<'_>,
    policy: RetryPolicy,
) -> Result<Handled, sqlx::Error> {
    let event = match parse_incoming_event(body) {
        Ok(event) => event,
        Err(invalid) => return Ok(Handled::Rejected(invalid.0)),
    };

    let mut tx = pool.begin().await?;
    // Before the inbox: a refused message must not take up the id of a genuine one.
    if let Err(reason) = sender_may_report(&mut tx, sender, &event).await? {
        tx.rollback().await?;
        return Ok(Handled::Rejected(reason));
    }
    if !record_in_inbox(&mut tx, CONSUMER, event.message_id()).await? {
        return Ok(Handled::Duplicate);
    }
    let handled = match &event {
        IncomingEvent::Started(envelope) => on_started(&mut tx, envelope).await?,
        IncomingEvent::Result(envelope) => on_result(&mut tx, envelope, policy).await?,
        IncomingEvent::InterventionRequired(envelope) => {
            super::interventions::on_intervention_required(&mut tx, envelope, policy).await?
        }
    };
    match handled {
        // A rejected message leaves no trace, not even its inbox row.
        Handled::Rejected(_) => tx.rollback().await?,
        _ => tx.commit().await?,
    }
    Ok(handled)
}

/// Inserts the inbox row. Returns false if this consumer has already processed the message.
pub(crate) async fn record_in_inbox(
    conn: &mut PgConnection,
    consumer: &str,
    message_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO processed_messages (consumer, message_id) VALUES ($1, $2)
         ON CONFLICT (consumer, message_id) DO NOTHING",
    )
    .bind(consumer)
    .bind(message_id)
    .execute(conn)
    .await?;
    Ok(inserted.rows_affected() == 1)
}

/// Locks the job row and confirms the attempt exists. Every handler takes this lock first,
/// so all changes to one job are applied one after another.
pub(crate) async fn lock_job_attempt(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
) -> Result<bool, sqlx::Error> {
    let found = sqlx::query_scalar::<_, Uuid>(
        "SELECT j.id FROM tracking_jobs j
         JOIN job_attempts a ON a.job_id = j.id AND a.attempt = $2
         WHERE j.id = $1
         FOR UPDATE OF j",
    )
    .bind(job_id)
    .bind(attempt)
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

pub(crate) async fn count_execution(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE job_attempts SET execution_count = execution_count + 1 WHERE job_id = $1 AND attempt = $2")
        .bind(job_id)
        .bind(attempt)
        .execute(conn)
        .await?;
    Ok(())
}

// ----------------------------------------------------------------------------- job.started

/// A worker began executing an attempt.
///
/// On a known execution (its result got here first) this can only fill in a missing
/// `started_at`. It never touches `finished_at`, `outcome` or `disposition`, and its job
/// transition is guarded, so a late `job.started` cannot reopen or relabel anything.
async fn on_started(
    conn: &mut PgConnection,
    envelope: &Envelope<JobStarted>,
) -> Result<Handled, sqlx::Error> {
    let p = &envelope.payload;
    if !lock_job_attempt(conn, p.job_id, p.attempt).await? {
        return Ok(Handled::Rejected("unknown job or attempt".into()));
    }

    // `xmax = 0` is true only for a row this statement inserted (not one it updated). An
    // execution of another job or attempt is not touched (bug fixes 6c): its id would let a
    // worker write into another job's log.
    let inserted: Option<bool> = sqlx::query_scalar(
        "INSERT INTO adapter_execution_logs
             (execution_id, job_id, attempt, worker_id, adapter_version, delivery_count, started_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (execution_id) DO UPDATE
             SET started_at = COALESCE(adapter_execution_logs.started_at, EXCLUDED.started_at)
           WHERE adapter_execution_logs.job_id = EXCLUDED.job_id
             AND adapter_execution_logs.attempt = EXCLUDED.attempt
         RETURNING (xmax = 0)",
    )
    .bind(p.execution_id)
    .bind(p.job_id)
    .bind(p.attempt)
    .bind(&p.worker_id)
    .bind(&p.adapter_version)
    .bind(p.delivery_count)
    .bind(p.started_at)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(inserted) = inserted else {
        return Ok(Handled::Rejected(
            "the execution belongs to another job or attempt".into(),
        ));
    };

    if inserted {
        count_execution(conn, p.job_id, p.attempt).await?;
        super::verification::seen(conn, p.job_id, &p.adapter_version, false).await?;
        // QUEUED → PROCESSING, and start the execution recovery deadline: the Engine now
        // knows an execution exists and how long it may take (timeout + grace). A redelivery
        // of the same open attempt is a new execution and moves the deadline forward.
        sqlx::query(
            "UPDATE tracking_jobs j SET
                 status = 'PROCESSING',
                 execution_deadline_at = clock_timestamp()
                     + (p.timeout_ms + p.result_grace_ms) * interval '1 millisecond',
                 updated_at = clock_timestamp()
             FROM shipments s
             JOIN providers p ON p.id = s.provider_id
             WHERE j.id = $1 AND j.attempt = $2 AND j.status IN ('QUEUED', 'PROCESSING')
               AND s.id = j.shipment_id",
        )
        .bind(p.job_id)
        .bind(p.attempt)
        .execute(&mut *conn)
        .await?;
    }
    Ok(Handled::Processed)
}

// ----------------------------------------------------------------------------- job.result

/// A worker finished one execution. Works whether or not `job.started` was seen.
async fn on_result(
    conn: &mut PgConnection,
    envelope: &Envelope<JobResult>,
    policy: RetryPolicy,
) -> Result<Handled, sqlx::Error> {
    let p = &envelope.payload;

    // Lock order is shipment → job everywhere a shipment is written (the API's dispatch
    // path does the same), so the two can never deadlock each other.
    let Some(shipment_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT shipment_id FROM tracking_jobs WHERE id = $1")
            .bind(p.job_id)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(Handled::Rejected("unknown job".into()));
    };
    // The courier's status mappings first (shared: results do not wait for each other), then
    // the shipment: a mapping change takes them in the same order (bug fixes 4c2b).
    let provider_id: Uuid = sqlx::query_scalar("SELECT provider_id FROM shipments WHERE id = $1")
        .bind(shipment_id)
        .fetch_one(&mut *conn)
        .await?;
    super::mappings::lock_mappings(conn, provider_id, false).await?;
    sqlx::query("SELECT 1 FROM shipments WHERE id = $1 FOR UPDATE")
        .bind(shipment_id)
        .execute(&mut *conn)
        .await?;
    if !lock_job_attempt(conn, p.job_id, p.attempt).await? {
        return Ok(Handled::Rejected("unknown attempt".into()));
    }

    let (error_class, error_message) = match &p.error {
        Some(e) => (Some(e.class), Some(e.message.as_str())),
        None => (None, None),
    };
    // Creates the execution row if `job.started` has not been processed, completes it if it
    // has. An execution that already has a result is left exactly as it is.
    let upserted: Option<bool> = sqlx::query_scalar(
        "INSERT INTO adapter_execution_logs
             (execution_id, job_id, attempt, worker_id, adapter_version, delivery_count,
              started_at, finished_at, outcome, error_class, error_message, metrics)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (execution_id) DO UPDATE SET
             finished_at = EXCLUDED.finished_at,
             outcome = EXCLUDED.outcome,
             error_class = EXCLUDED.error_class,
             error_message = EXCLUDED.error_message,
             metrics = EXCLUDED.metrics,
             started_at = COALESCE(adapter_execution_logs.started_at, EXCLUDED.started_at)
         WHERE adapter_execution_logs.finished_at IS NULL
           AND adapter_execution_logs.job_id = EXCLUDED.job_id
           AND adapter_execution_logs.attempt = EXCLUDED.attempt
         RETURNING (xmax = 0)",
    )
    .bind(p.execution_id)
    .bind(p.job_id)
    .bind(p.attempt)
    .bind(&p.worker_id)
    .bind(&p.adapter_version)
    .bind(p.delivery_count)
    .bind(p.started_at)
    .bind(p.finished_at)
    .bind(p.outcome)
    .bind(error_class)
    .bind(error_message)
    .bind(&p.metrics)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(inserted) = upserted else {
        // The execution is another job's or attempt's (bug fixes 6c): nothing of it is
        // touched. Otherwise a second result for an execution that already reported one (same
        // execution_id, different message): the first one stands.
        let owner: (Uuid, i32) = sqlx::query_as(
            "SELECT job_id, attempt FROM adapter_execution_logs WHERE execution_id = $1",
        )
        .bind(p.execution_id)
        .fetch_one(&mut *conn)
        .await?;
        if owner != (p.job_id, p.attempt) {
            return Ok(Handled::Rejected(
                "the execution belongs to another job or attempt".into(),
            ));
        }
        return Ok(Handled::Processed);
    };
    if inserted {
        count_execution(conn, p.job_id, p.attempt).await?;
    }

    let closure = match (&p.outcome, &p.error) {
        (JobOutcome::Failure, Some(error)) => Closure::Failed {
            class: error.class,
            message: &error.message,
            retryable: error.retryable,
            retry_after_ms: error.retry_after_ms,
            closed_by: ClosedBy::Result,
            execution_id: Some(p.execution_id),
        },
        (JobOutcome::Failure, None) => Closure::Failed {
            class: ErrorClass::Unknown,
            message: "failure without error details",
            retryable: false,
            retry_after_ms: None,
            closed_by: ClosedBy::Result,
            execution_id: Some(p.execution_id),
        },
        (outcome, _) => Closure::Answered {
            outcome: *outcome,
            execution_id: p.execution_id,
        },
    };
    let closed = close_attempt(conn, p.job_id, p.attempt, &closure, policy).await?;

    let disposition = if closed.is_some() {
        "accepted"
    } else {
        // The attempt was closed before this result arrived. By another execution's result:
        // `duplicate`. By the reaper or the dead-letter handler: `stale`.
        let closed_by: Option<String> = sqlx::query_scalar(
            "SELECT closed_by::text FROM job_attempts WHERE job_id = $1 AND attempt = $2",
        )
        .bind(p.job_id)
        .bind(p.attempt)
        .fetch_one(&mut *conn)
        .await?;
        if closed_by.as_deref() == Some("result") {
            "duplicate"
        } else {
            "stale"
        }
    };
    // A disposition moves from `incomplete` to its final value once and never again.
    sqlx::query(
        "UPDATE adapter_execution_logs SET disposition = $2::text::execution_disposition
         WHERE execution_id = $1 AND disposition = 'incomplete'",
    )
    .bind(p.execution_id)
    .bind(disposition)
    .execute(&mut *conn)
    .await?;

    // The lookup went on with the user's answer (if there was one): the challenge is over
    // and the stored answer is deleted.
    if closed.is_some() {
        super::interventions::close_open(conn, p.job_id, "completed").await?;
    }

    // Only the accepted execution's data is stored.
    if closed.is_some() && p.outcome != JobOutcome::Failure {
        store_answer(conn, shipment_id, provider_id, p).await?;
    }
    // An organization's own login is verified by its first lookup the courier answered
    // (Phase 6): found, or "not found" (the login was taken, the number was not known).
    if closed.is_some() && matches!(p.outcome, JobOutcome::Success | JobOutcome::NotFound) {
        sqlx::query(
            "UPDATE provider_credentials c SET verified_at = now()
               FROM job_attempts a
              WHERE a.job_id = $1 AND a.attempt = $2 AND c.id = a.credential_id
                AND c.organization_id IS NOT NULL AND c.verified_at IS NULL
                AND c.held_at IS NULL",
        )
        .bind(p.job_id)
        .bind(p.attempt)
        .execute(&mut *conn)
        .await?;
    }
    // An answer the adapter could not read is kept as material for repairing the adapter.
    if closed.is_some() {
        super::repairs::record_failure(conn, provider_id, p).await?;
    }
    // A refused login is the user's to fix, not the adapter's: it is marked, and lookups with
    // it stop until a new one is stored.
    // But not when a person typed the login in this attempt (a login, relogin or session
    // challenge): their typo must not stop every lookup of the stored login (audit M4,
    // Review_1 part 2). Only this lookup fails.
    // The version is recorded, and its success; a merged fix waiting for this version is
    // decided by it (Review_1 part 3a).
    let accepted_success = closed.is_some() && p.outcome == JobOutcome::Success;
    super::verification::seen(conn, p.job_id, &p.adapter_version, accepted_success).await?;
    if closed.is_some() {
        super::verification::verify(
            conn,
            &p.adapter_key,
            p.job_id,
            &p.adapter_version,
            p.outcome,
            p.error.as_ref().map(|e| e.class),
        )
        .await?;
    }
    if let (true, JobOutcome::Failure, Some(error)) = (closed.is_some(), p.outcome, &p.error)
        && error.class == ErrorClass::AuthInvalid
    {
        let typed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM human_interventions
                             WHERE job_id = $1 AND attempt = $2
                               AND kind IN ('login', 'relogin', 'session'))",
        )
        .bind(p.job_id)
        .bind(p.attempt)
        .fetch_one(&mut *conn)
        .await?;
        if !typed {
            super::credentials::mark_refused(conn, p.job_id, p.attempt, &error.message).await?;
        }
    }
    Ok(Handled::Processed)
}

/// Stores the raw response and the events of the accepted result, then recomputes the
/// shipment's status from its event history.
async fn store_answer(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    provider_id: Uuid,
    p: &JobResult,
) -> Result<(), sqlx::Error> {
    let mut raw_response_id = None;
    if let Some(raw) = &p.raw_response {
        let id = Uuid::now_v7();
        let canonical = serde_json::to_vec(&raw.body).unwrap_or_default();
        sqlx::query(
            "INSERT INTO raw_tracking_responses
                 (id, shipment_id, job_id, attempt, execution_id, content_type, body, sha256)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(id)
        .bind(shipment_id)
        .bind(p.job_id)
        .bind(p.attempt)
        .bind(p.execution_id)
        .bind(&raw.content_type)
        .bind(&raw.body)
        .bind(Sha256::digest(&canonical).as_slice())
        .execute(&mut *conn)
        .await?;
        raw_response_id = Some(id);
    }

    let mut new_events = 0;
    for event in &p.events {
        // The provider's wording is kept as-is; the normalized status comes from the
        // Engine's own mapping table. An unmapped status is stored as UNKNOWN, never guessed.
        new_events += sqlx::query(
            "INSERT INTO tracking_events
                 (id, shipment_id, raw_response_id, raw_status, raw_description, normalized_status,
                  occurred_at, location, dedupe_key)
             VALUES ($1, $2, $3, $4, $5,
                     COALESCE((SELECT m.normalized_status FROM provider_status_mappings m
                               WHERE m.provider_id = $6 AND m.raw_status = $4), 'UNKNOWN'),
                     $7, $8, tracking_event_key($4, $7, $5, $8))
             ON CONFLICT (shipment_id, dedupe_key) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(shipment_id)
        .bind(raw_response_id)
        .bind(&event.raw_status)
        .bind(&event.raw_description)
        .bind(provider_id)
        .bind(event.occurred_at)
        .bind(&event.location)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }

    if let Some(details) = p.shipment.as_ref().filter(|d| d.is_object()) {
        store_details(conn, shipment_id, details).await?;
    }

    // The shipment status is recomputed from the event history, here and (when a mapping
    // changes) in `services::mappings` — nowhere else. A refresh of a DELIVERED shipment
    // leaves it DELIVERED until a new result is processed here.
    recompute_shipment_status(conn, shipment_id).await?;

    // Polling back-off: a lookup that brought something new resets it and brings the next
    // lookup forward; one that brought nothing lengthens the interval for the lookup after
    // the one already scheduled.
    sqlx::query(
        "UPDATE shipments SET
             poll_count = poll_count + 1,
             polls_without_change = CASE WHEN $2 THEN 0 ELSE polls_without_change + 1 END,
             last_change_at = CASE WHEN $2 THEN clock_timestamp() ELSE last_change_at END
         WHERE id = $1",
    )
    .bind(shipment_id)
    .bind(new_events > 0)
    .execute(&mut *conn)
    .await?;
    if new_events > 0 {
        super::polling::schedule_next_poll(conn, shipment_id).await?;
    }
    Ok(())
}

/// The place fields kept of a location (`$1`, jsonb): the contract's, without nulls or
/// anything else the adapter added. NULL when none is left.
macro_rules! kept_place {
    ($place:literal) => {
        concat!(
            "NULLIF(jsonb_strip_nulls(jsonb_build_object(
                 'city', ",
            $place,
            "->>'city', 'state', ",
            $place,
            "->>'state',
                 'country', ",
            $place,
            "->>'country', 'postal_code', ",
            $place,
            "->>'postal_code',
                 'raw', ",
            $place,
            "->>'raw')), '{}'::jsonb)"
        )
    };
}

/// Stores what the courier says about the parcel (Review_1 part 3c; the contract checked its
/// form). A field left out keeps what an earlier lookup read. An ETA more than a year away
/// either way is a misread date and is not kept.
async fn store_details(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    details: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "UPDATE shipments SET
             eta = COALESCE(
                 (SELECT e FROM (SELECT ($2->>'eta')::timestamptz AS e) x
                   WHERE e BETWEEN now() - interval '366 days' AND now() + interval '366 days'),
                 eta),
             origin = COALESCE(",
        kept_place!("($2->'origin')"),
        ", origin),
             destination = COALESCE(",
        kept_place!("($2->'destination')"),
        ", destination),
             -- A weight that rounds to nothing at four decimals is not kept (the CHECK).
             weight_value = CASE WHEN jsonb_typeof($2->'weight') = 'object'
                                      AND round(($2->'weight'->>'value')::numeric, 4) > 0
                                 THEN ($2->'weight'->>'value')::numeric(14, 4) ELSE weight_value END,
             weight_unit = CASE WHEN jsonb_typeof($2->'weight') = 'object'
                                     AND round(($2->'weight'->>'value')::numeric, 4) > 0
                                THEN $2->'weight'->>'unit' ELSE weight_unit END
         WHERE id = $1"
    ))
    .bind(shipment_id)
    .bind(details)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Sets a shipment's status to that of its most recent event with a known status, and
/// `terminal_at` accordingly. An event dated more than a day after the Engine recorded it
/// (a misread date: 2099, a day and month swapped) counts as happening when it was recorded:
/// otherwise it stayed the "latest" for years and pinned the status (bug fixes 4c2b). The day
/// leaves room for a courier's local time read as UTC. A shipment that became DELIVERED or RETURNED is no longer
/// scheduled for polling. Returns whether the status changed. The caller holds the
/// shipment row lock.
pub async fn recompute_shipment_status(
    conn: &mut PgConnection,
    shipment_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(
        "WITH old AS (SELECT current_status FROM shipments WHERE id = $1)
         UPDATE shipments s SET
             current_status = COALESCE(latest.normalized_status, 'UNKNOWN'),
             last_event_at = COALESCE(newest.occurred_at, s.last_event_at),
             terminal_at = CASE
                 WHEN COALESCE(latest.normalized_status, 'UNKNOWN') IN ('DELIVERED', 'RETURNED')
                     THEN COALESCE(s.terminal_at, clock_timestamp())
                 END,
             next_poll_at = CASE
                 WHEN COALESCE(latest.normalized_status, 'UNKNOWN') IN ('DELIVERED', 'RETURNED')
                     THEN NULL
                 ELSE s.next_poll_at
                 END,
             updated_at = clock_timestamp()
         FROM old
         LEFT JOIN LATERAL (
             SELECT e.normalized_status FROM tracking_events e
             WHERE e.shipment_id = $1 AND e.normalized_status <> 'UNKNOWN'
             ORDER BY CASE WHEN e.occurred_at > e.created_at + interval '1 day'
                           THEN e.created_at ELSE e.occurred_at END DESC,
                      -- Several such events of one result tie: the courier's own order.
                      e.occurred_at DESC,
                      e.id DESC
             LIMIT 1
         ) latest ON true
         LEFT JOIN LATERAL (
             SELECT max(CASE WHEN e.occurred_at > e.created_at + interval '1 day'
                             THEN e.created_at ELSE e.occurred_at END) AS occurred_at
               FROM tracking_events e WHERE e.shipment_id = $1
         ) newest ON true
         WHERE s.id = $1
         RETURNING s.current_status IS DISTINCT FROM old.current_status",
    )
    .bind(shipment_id)
    .fetch_one(conn)
    .await
}
