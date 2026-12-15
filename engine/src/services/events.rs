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
    // DAF Phase 5 (M10): a result the operator asked to hold is kept, not applied (and not
    // put in the inbox: it is applied as this same message once the operator continues).
    if let IncomingEvent::Result(envelope) = &event {
        let p = &envelope.payload;
        let shows = p.outcome != JobOutcome::Failure;
        match super::holds::intercept(&mut tx, p.job_id, p.attempt, shows, body).await? {
            super::holds::Intercepted::Pass => {}
            super::holds::Intercepted::Held => {
                tx.commit().await?;
                return Ok(Handled::Processed);
            }
            super::holds::Intercepted::AlreadyHeld => {
                tx.rollback().await?;
                return Ok(Handled::Duplicate);
            }
        }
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
               -- A late start of a job whose result is held changes nothing (DAF Phase 5).
               AND NOT EXISTS (SELECT 1 FROM daf_holds h WHERE h.job_id = j.id AND h.state = 'held')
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
    // A run of a general task (DAF Phase 13): its result must have the shape the task promises;
    // one that has not is the adapter's failure from here on.
    let run =
        super::tasks::run_of_job(conn, envelope.payload.job_id, envelope.payload.execution_id)
            .await?;
    let checked = run
        .as_ref()
        .map(|(request, given)| super::tasks::checked(request.as_ref(), given, &envelope.payload));
    let p = checked.as_ref().unwrap_or(&envelope.payload);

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
    let metrics = with_cleanup_evidence(p.metrics.as_ref());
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
    .bind(&metrics)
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
    // DAF Phase 7: the journal v2 for the miner, and what the transport steps did (the
    // execution's first result only: the upsert above refuses a second one).
    super::transport::store(conn, p.job_id, p.attempt, Some(&metrics)).await?;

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

    // Only the accepted execution's data is stored. A details lookup's (2026-12-10) is behind
    // the requester's own mobile number and code: it goes on their request alone, never on the
    // shipment every user of the number shares (review).
    let details_of: Option<Uuid> = sqlx::query_scalar(
        "SELECT initiated_by FROM tracking_jobs WHERE id = $1 AND wants_details",
    )
    .bind(p.job_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    if run.is_some() {
        // A run has no events and no status: only its result is kept.
        if closed.is_some() && p.outcome == JobOutcome::Success {
            super::tasks::store(conn, shipment_id, p).await?;
        }
    } else if closed.is_some() && p.outcome == JobOutcome::Success && details_of.is_some() {
        sqlx::query(
            "UPDATE tracking_requests SET details_events = $3, details_at = now(), updated_at = now()
              WHERE shipment_id = $1 AND user_id = $2 AND status = 'active'",
        )
        .bind(shipment_id)
        .bind(details_of)
        .bind(serde_json::to_value(&p.events).unwrap_or_default())
        .execute(&mut *conn)
        .await?;
    } else if closed.is_some() && p.outcome != JobOutcome::Failure && details_of.is_none() {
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
        // Of a run only that it failed and how: its inputs and pages are its user's (DAF
        // Phase 14).
        super::repairs::record_failure(conn, provider_id, p, run.is_some()).await?;
        // The courier's site did not answer, or did (A17, A19).
        let failure = match (&p.outcome, &p.error) {
            (JobOutcome::Failure, Some(e)) => Some((e.class, e.message.as_str())),
            (JobOutcome::Failure, None) => Some((ErrorClass::Unknown, "")),
            _ => None,
        };
        super::breaker::on_answer(conn, provider_id, shipment_id, failure).await?;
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

    let stored = store_courier_events(
        conn,
        shipment_id,
        provider_id,
        raw_response_id,
        &p.events,
        EventOrigin::Worker,
    )
    .await?;
    let new_events = stored.new;
    if p.outcome == JobOutcome::Success {
        withdraw_missing(conn, shipment_id, &stored.seen).await?;
    }

    if let Some(details) = p.shipment.as_ref().filter(|d| d.is_object()) {
        store_details(conn, shipment_id, details).await?;
    }

    // The shipment status is recomputed from the event history, here and (when a mapping
    // changes) in `services::mappings` — nowhere else. A refresh of a DELIVERED shipment
    // leaves it DELIVERED until a new result is processed here.
    let was_final: bool =
        sqlx::query_scalar("SELECT terminal_at IS NOT NULL FROM shipments WHERE id = $1")
            .bind(shipment_id)
            .fetch_one(&mut *conn)
            .await?;
    recompute_shipment_status(conn, shipment_id).await?;
    // A Delivered the courier took back (A6) makes the shipment open again: it is checked
    // again by itself, which recomputing alone would not plan.
    let reopened = was_final
        && sqlx::query_scalar::<_, bool>("SELECT terminal_at IS NULL FROM shipments WHERE id = $1")
            .bind(shipment_id)
            .fetch_one(&mut *conn)
            .await?;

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
    if new_events > 0 || reopened {
        super::polling::schedule_next_poll(conn, shipment_id).await?;
    }
    note_not_found(conn, shipment_id, provider_id, p).await?;
    Ok(())
}

/// Where a courier's events came from: a worker's lookup, or the trial run of the build that
/// proved the courier's site (Phase 9, 0b: the user sees it at once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventOrigin {
    Worker,
    BuildTrial,
    /// DAF Phase 4: what the agent read while it finished a stopped lookup.
    AgentFinish,
}

impl EventOrigin {
    fn word(self) -> &'static str {
        match self {
            EventOrigin::Worker => "worker",
            EventOrigin::BuildTrial => "build_trial",
            EventOrigin::AgentFinish => "agent_finish",
        }
    }
}

/// What `store_courier_events` did.
#[derive(Debug, Default)]
pub(crate) struct Stored {
    /// Events stored for the first time.
    pub new: u64,
    /// Every stored event the answer showed (new, the same, or reworded).
    pub seen: Vec<Uuid>,
}

/// Stores a courier's events for a shipment: the shared write of a worker's answer and of a
/// build's first result, whose events the deployed adapter later finds again. Per event:
///
/// 1. the same event (its dedupe key) is marked seen again (and restored if it was withdrawn);
/// 2. else the same event reworded (A6: the same letters and digits at the same minute, not
///    already matched in this answer) is updated in place, so a courier that changes its
///    punctuation or capitals does not double the history;
/// 3. else it is stored as new.
///
/// Personal data is masked first (A15): the wording always (it keys the courier's shared status
/// mappings), the description and place on a shipment other organizations may share. The keys
/// are computed on what is stored. The caller holds the shipment row lock and recomputes the
/// status.
pub(crate) async fn store_courier_events(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    provider_id: Uuid,
    raw_response_id: Option<Uuid>,
    events: &[crate::messaging::contracts::ProviderEvent],
    origin: EventOrigin,
) -> Result<Stored, sqlx::Error> {
    let (scope, number): (String, String) =
        sqlx::query_as("SELECT access_scope, tracking_number FROM shipments WHERE id = $1")
            .bind(shipment_id)
            .fetch_one(&mut *conn)
            .await?;
    let shared = !crate::db::providers::scope_is_private(&scope);
    // Old events are masked first, so the new answer (masked) finds them by their keys.
    super::retention::mask_shipment_events(&mut *conn, shipment_id).await?;
    let mut stored = Stored::default();
    for event in events {
        let mask = |text: &str| crate::text::mask_personal(text, Some(&number)).into_owned();
        let raw_status = mask(&event.raw_status);
        let (raw_description, location) = if shared {
            (
                event.raw_description.as_deref().map(mask),
                event.location.clone().map(|mut place| {
                    if let Some(raw) = place.get("raw").and_then(|r| r.as_str()).map(mask) {
                        place["raw"] = serde_json::Value::String(raw);
                    }
                    place
                }),
            )
        } else {
            (event.raw_description.clone(), event.location.clone())
        };
        let precision = event.time_precision.word();
        // 1. The same event.
        let same: Option<Uuid> = sqlx::query_scalar(
            "UPDATE tracking_events SET last_seen_at = clock_timestamp(), missing_answers = 0,
                    withdrawn_at = NULL
              WHERE shipment_id = $1 AND source = 'courier'
                AND dedupe_key = tracking_event_key_v2($2, $3, $4, $5, $6)
              RETURNING id",
        )
        .bind(shipment_id)
        .bind(&raw_status)
        .bind(event.occurred_at)
        .bind(&raw_description)
        .bind(&location)
        .bind(precision)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = same {
            stored.seen.push(id);
            continue;
        }
        // 2. The same event reworded. One already matched in this answer is never taken again:
        // two scans at one minute with the same words at two hubs are two events.
        let reworded: Option<Uuid> = sqlx::query_scalar(
            "UPDATE tracking_events SET
                 raw_status = $2, raw_description = $4, location = $5, occurred_at = $3,
                 time_precision = $6,
                 normalized_status = COALESCE((SELECT m.normalized_status
                                                 FROM provider_status_mappings m
                                                WHERE m.provider_id = $7 AND m.raw_status = $2),
                                              'UNKNOWN'),
                 dedupe_key = tracking_event_key_v2($2, $3, $4, $5, $6),
                 last_seen_at = clock_timestamp(), missing_answers = 0
              WHERE id = (SELECT e.id FROM tracking_events e
                           WHERE e.shipment_id = $1 AND e.source = 'courier'
                             AND e.withdrawn_at IS NULL
                             AND e.match_key = event_match_key($2, $4, $3, $6)
                             AND NOT (e.id = ANY($8))
                           ORDER BY e.id LIMIT 1)
              RETURNING id",
        )
        .bind(shipment_id)
        .bind(&raw_status)
        .bind(event.occurred_at)
        .bind(&raw_description)
        .bind(&location)
        .bind(precision)
        .bind(provider_id)
        .bind(&stored.seen)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = reworded {
            stored.seen.push(id);
            continue;
        }
        // 3. New. The provider's wording is kept; the normalized status comes from the
        // Engine's own mapping table. An unmapped status is stored as UNKNOWN, never guessed.
        let inserted: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO tracking_events
                 (id, shipment_id, raw_response_id, raw_status, raw_description, normalized_status,
                  occurred_at, location, dedupe_key, origin, time_precision, match_key,
                  last_seen_at, masked_version)
             VALUES ($1, $2, $3, $4, $5,
                     COALESCE((SELECT m.normalized_status FROM provider_status_mappings m
                               WHERE m.provider_id = $6 AND m.raw_status = $4), 'UNKNOWN'),
                     $7, $8, tracking_event_key_v2($4, $7, $5, $8, $10), $9, $10,
                     event_match_key($4, $5, $7, $10), clock_timestamp(), 1)
             ON CONFLICT (shipment_id, dedupe_key) DO NOTHING
             RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(shipment_id)
        .bind(raw_response_id)
        .bind(&raw_status)
        .bind(&raw_description)
        .bind(provider_id)
        .bind(event.occurred_at)
        .bind(&location)
        .bind(origin.word())
        .bind(precision)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = inserted {
            stored.new += 1;
            stored.seen.push(id);
        }
    }
    Ok(stored)
}

/// Stores an early first result (2026-12-09): the scans the AI service read while it explored
/// a new courier's site, before the adapter is written and proven. They belong to one party,
/// the organization `organization` (or, for a user of none, the user `user`), as an update
/// recorded by hand does: only that party's requests show them, and they never move the shared
/// shipment's status. The party's earlier early events of the shipment are replaced. Personal
/// data is masked as for a courier's events. Returns how many were stored.
pub(crate) async fn store_early_events(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    provider_id: Uuid,
    organization: Option<Uuid>,
    user: Option<Uuid>,
    events: &[crate::messaging::contracts::ProviderEvent],
) -> Result<u64, sqlx::Error> {
    let (scope, number): (String, String) =
        sqlx::query_as("SELECT access_scope, tracking_number FROM shipments WHERE id = $1")
            .bind(shipment_id)
            .fetch_one(&mut *conn)
            .await?;
    let shared = !crate::db::providers::scope_is_private(&scope);
    sqlx::query(
        "DELETE FROM tracking_events
          WHERE shipment_id = $1 AND source = 'early'
            AND organization_id IS NOT DISTINCT FROM $2
            AND (organization_id IS NOT NULL OR recorded_by IS NOT DISTINCT FROM $3)",
    )
    .bind(shipment_id)
    .bind(organization)
    .bind(user)
    .execute(&mut *conn)
    .await?;
    let mut stored = 0;
    for event in events {
        let mask = |text: &str| crate::text::mask_personal(text, Some(&number)).into_owned();
        let raw_status = mask(&event.raw_status);
        let (raw_description, location) = if shared {
            (
                event.raw_description.as_deref().map(mask),
                event.location.clone().map(|mut place| {
                    if let Some(raw) = place.get("raw").and_then(|r| r.as_str()).map(mask) {
                        place["raw"] = serde_json::Value::String(raw);
                    }
                    place
                }),
            )
        } else {
            (event.raw_description.clone(), event.location.clone())
        };
        stored += sqlx::query(
            "INSERT INTO tracking_events
                 (id, shipment_id, raw_status, raw_description, normalized_status, occurred_at,
                  location, dedupe_key, source, organization_id, recorded_by, time_precision,
                  last_seen_at, masked_version)
             VALUES ($1, $2, $3, $4,
                     COALESCE((SELECT m.normalized_status FROM provider_status_mappings m
                               WHERE m.provider_id = $5 AND m.raw_status = $3), 'UNKNOWN'),
                     $6, $7,
                     'early:' || COALESCE($8::text, 'user:' || $9::text) || ':'
                         || tracking_event_key_v2($3, $6, $4, $7, $10),
                     'early', $8, CASE WHEN $8::uuid IS NULL THEN $9::uuid END, $10,
                     clock_timestamp(), 1)
             ON CONFLICT (shipment_id, dedupe_key) DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(shipment_id)
        .bind(&raw_status)
        .bind(&raw_description)
        .bind(provider_id)
        .bind(event.occurred_at)
        .bind(&location)
        .bind(organization)
        .bind(user)
        .bind(event.time_precision.word())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(stored)
}

/// Removes every early first result of the courier `code`'s shipments (2026-12-09): its site's
/// proof failed, the courier failed, or the build's own result replaced them. Returns how many.
pub(crate) async fn remove_early(conn: &mut PgConnection, code: &str) -> Result<u64, sqlx::Error> {
    let removed = sqlx::query(
        "DELETE FROM tracking_events e
          USING shipments s, providers p
          WHERE e.shipment_id = s.id AND s.provider_id = p.id AND p.code = $1
            AND e.source = 'early'",
    )
    .bind(code)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if removed > 0 {
        tracing::info!(courier = %code, removed, "early first results removed");
    }
    Ok(removed)
}

/// A6: after a worker's answer with events, a courier event it did not show is counted missing;
/// missing from two answers in a row, it is withdrawn (kept, marked, no longer the status). An
/// event older than the oldest the answer shows is never touched: a courier that shows only its
/// recent history withdraws nothing.
async fn withdraw_missing(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    seen: &[Uuid],
) -> Result<(), sqlx::Error> {
    if seen.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "WITH oldest AS (
             SELECT min(event_rank_time(occurred_at, created_at, time_precision)) AS at
               FROM tracking_events WHERE id = ANY($2))
         UPDATE tracking_events e SET
             missing_answers = e.missing_answers + 1,
             withdrawn_at = CASE WHEN e.missing_answers + 1 >= 2 THEN clock_timestamp() END
           FROM oldest
          WHERE e.shipment_id = $1 AND e.source = 'courier' AND e.withdrawn_at IS NULL
            AND NOT (e.id = ANY($2))
            AND event_rank_time(e.occurred_at, e.created_at, e.time_precision) >= oldest.at",
    )
    .bind(shipment_id)
    .bind(seen)
    .execute(conn)
    .await?;
    Ok(())
}

/// A courier that does not know a number (NOT_FOUND, never a found shipment) is asked again
/// after 2 h, 6 h and 24 h, then no more until the user asks: a new consignment can appear
/// hours after booking, but a mistyped number must not be looked up for ever. A shipment the
/// courier has shown events for is "no longer found" instead (it may be archived by the
/// courier) and keeps its normal polling. An answer with events clears the count.
async fn note_not_found(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    provider_id: Uuid,
    p: &JobResult,
) -> Result<(), sqlx::Error> {
    let [first, second, third] = super::polling::NOT_FOUND_RECHECK_HOURS;
    // The lookup with left zeros added (A12) answers for the lookup that asked for it: its
    // own "not found" is not counted again.
    let padded: Option<String> =
        sqlx::query_scalar("SELECT lookup_number FROM tracking_jobs WHERE id = $1")
            .bind(p.job_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    match p.outcome {
        JobOutcome::NotFound if padded.is_some() => {}
        JobOutcome::NotFound => {
            // Before the re-check is planned: the padded lookup plans the next poll itself.
            try_padded(conn, shipment_id, provider_id).await?;
            sqlx::query(
                "UPDATE shipments SET
                     not_found_checks = not_found_checks + 1,
                     next_poll_at = CASE not_found_checks
                         WHEN 0 THEN clock_timestamp() + make_interval(hours => $2)
                         WHEN 1 THEN clock_timestamp() + make_interval(hours => $3)
                         WHEN 2 THEN clock_timestamp() + make_interval(hours => $4)
                     END,
                     number_not_found_at = CASE WHEN not_found_checks >= 3
                                                THEN clock_timestamp() END
                  WHERE id = $1
                    AND NOT EXISTS (SELECT 1 FROM tracking_events e
                                     WHERE e.shipment_id = $1 AND e.source = 'courier')",
            )
            .bind(shipment_id)
            .bind(first)
            .bind(second)
            .bind(third)
            .execute(conn)
            .await?;
        }
        JobOutcome::Success => {
            // The courier knows the number with its zeros: every later lookup asks so.
            if let Some(padded) = &padded {
                sqlx::query("UPDATE shipments SET lookup_number = $2 WHERE id = $1")
                    .bind(shipment_id)
                    .bind(padded)
                    .execute(&mut *conn)
                    .await?;
            }
            sqlx::query(
                "UPDATE shipments SET not_found_checks = 0, number_not_found_at = NULL
                  WHERE id = $1 AND (not_found_checks > 0 OR number_not_found_at IS NOT NULL)
                    AND EXISTS (SELECT 1 FROM tracking_events e
                                 WHERE e.shipment_id = $1 AND e.source = 'courier')",
            )
            .bind(shipment_id)
            .execute(conn)
            .await?;
        }
        JobOutcome::Failure => {}
    }
    Ok(())
}

/// The number with left zeros up to the length of the courier's examples (P17), when every
/// example is digits of one length and the number is shorter digits: "4521" typed for the
/// courier's "000004521". None otherwise: a number with a letter is never changed.
pub fn padded_number(number: &str, examples: &[String]) -> Option<String> {
    let length = examples.first()?.len();
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
    let same_shape = examples.iter().all(|e| e.len() == length && digits(e));
    (same_shape && digits(number) && number.len() < length).then(|| format!("{number:0>length$}"))
}

/// One extra lookup of a number the courier did not know, with left zeros (A12), once per
/// shipment. The caller holds the shipment row lock; the answered job is closed.
async fn try_padded(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    provider_id: Uuid,
) -> Result<(), sqlx::Error> {
    let row: Option<(String, Vec<String>)> = sqlx::query_as(
        "SELECT s.tracking_number, p.number_examples
           FROM shipments s JOIN providers p ON p.id = s.provider_id
          WHERE s.id = $1 AND NOT s.padding_tried AND s.lookup_number IS NULL
            AND s.archived_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM tracking_events e
                             WHERE e.shipment_id = s.id AND e.source = 'courier')",
    )
    .bind(shipment_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((number, examples)) = row else {
        return Ok(());
    };
    let Some(padded) = padded_number(&number, &examples) else {
        return Ok(());
    };
    sqlx::query("UPDATE shipments SET padding_tried = true WHERE id = $1")
        .bind(shipment_id)
        .execute(&mut *conn)
        .await?;
    let Some(target) = crate::db::providers::dispatch_target_by_id(conn, provider_id).await? else {
        return Ok(());
    };
    let target = crate::db::providers::scoped(conn, target, shipment_id).await?;
    if target.blocked_reason().is_some() || target.under_repair {
        return Ok(());
    }
    super::dispatch::ensure_job_as(
        conn,
        &target,
        shipment_id,
        &number,
        crate::domain::JobTrigger::Poll,
        Uuid::now_v7(),
        None,
        Some(&padded),
        false,
    )
    .await?;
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
pub(crate) async fn store_details(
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
                                THEN $2->'weight'->>'unit' ELSE weight_unit END,
             -- Left out: as known; null: nothing more (2026-12-10).
             more_details = CASE WHEN $2 ? 'more_details' THEN $2->>'more_details'
                                 ELSE more_details END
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
               -- What the courier said: an update a user recorded is their organization's
               -- own and never moves the shared shipment (Phase 7.2, D6). An event the
               -- courier withdrew (A6) no longer counts.
               AND e.source = 'courier' AND e.withdrawn_at IS NULL
             ORDER BY event_rank_time(e.occurred_at, e.created_at, e.time_precision) DESC,
                      -- Several such events of one result tie: the courier's own order.
                      e.occurred_at DESC,
                      e.id DESC
             LIMIT 1
         ) latest ON true
         LEFT JOIN LATERAL (
             SELECT max(event_rank_time(e.occurred_at, e.created_at, e.time_precision))
                        AS occurred_at
               FROM tracking_events e
              WHERE e.shipment_id = $1 AND e.source = 'courier' AND e.withdrawn_at IS NULL
         ) newest ON true
         WHERE s.id = $1
         RETURNING s.current_status IS DISTINCT FROM old.current_status",
    )
    .bind(shipment_id)
    .fetch_one(conn)
    .await
}

/// The most updates recorded by hand one request may hold (Phase 7.2): enough for any
/// shipment, a bound on what one key can store.
pub const MAX_MANUAL_UPDATES: i64 = 500;

/// An update a user records for a request: what the courier told them (Phase 7.2). Checked
/// by the caller (the API).
#[derive(Debug, Clone)]
pub struct ManualUpdate {
    pub description: String,
    /// None: a note (UNKNOWN).
    pub status: Option<crate::domain::ShipmentStatus>,
    pub place: Option<String>,
    pub occurred_at: crate::timestamp::Timestamp,
}

/// Who records it.
#[derive(Debug, Clone, Copy)]
pub struct Recorder {
    pub user_id: Uuid,
    pub organization_id: Option<Uuid>,
    /// An organization's admin: may record for the requests of the organization's users.
    pub org_admin: bool,
}

/// What became of a manual update.
#[derive(Debug)]
pub enum RecordedManual {
    /// Stored now: the event's id.
    New(Uuid),
    /// The same update was recorded before: that event's id.
    Existing(Uuid),
    /// No request the recorder may record for (another's, another organization's, none):
    /// indistinguishable, as everywhere in the API.
    NotFound,
    RequestNotActive,
    ShipmentArchived,
    TooMany,
    /// Dated before the request (by more than a year) or ahead of now (by more than a day).
    OutOfRange,
}

/// Records an update by hand for a request (Phase 7.2): the request's owner, or an admin of
/// the owner's organization, may. It is the owner's organization's own event: it is shown only
/// through requests of that organization, it never changes the shared shipment's status, and
/// polling goes on as before (D6). Written under the shipment's row lock, as results are.
pub async fn record_manual(
    pool: &PgPool,
    recorder: Recorder,
    request_id: Uuid,
    update: &ManualUpdate,
) -> Result<RecordedManual, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let found: Option<(
        Uuid,
        Option<Uuid>,
        String,
        Uuid,
        bool,
        crate::timestamp::Timestamp,
    )> = sqlx::query_as(
        "SELECT r.user_id, u.organization_id, r.status::text, s.id,
                    s.archived_at IS NOT NULL, r.created_at
               FROM tracking_requests r
               JOIN users u ON u.id = r.user_id
               JOIN shipments s ON s.id = r.shipment_id
              WHERE r.id = $1 AND s.inputs IS NULL
              FOR UPDATE OF s",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((owner, organization, status, shipment_id, archived, created_at)) = found else {
        return Ok(RecordedManual::NotFound);
    };
    let allowed = owner == recorder.user_id
        || (recorder.org_admin
            && organization.is_some()
            && organization == recorder.organization_id);
    if !allowed {
        return Ok(RecordedManual::NotFound);
    }
    if status != "active" {
        return Ok(RecordedManual::RequestNotActive);
    }
    if archived {
        return Ok(RecordedManual::ShipmentArchived);
    }
    let now = crate::timestamp::Timestamp::now();
    if update.occurred_at > now + time::Duration::days(1)
        || update.occurred_at < created_at - time::Duration::days(366)
    {
        return Ok(RecordedManual::OutOfRange);
    }
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tracking_events WHERE request_id = $1 AND source = 'manual'",
    )
    .bind(request_id)
    .fetch_one(&mut *tx)
    .await?;
    if held >= MAX_MANUAL_UPDATES {
        return Ok(RecordedManual::TooMany);
    }
    let raw_status = update
        .status
        .and_then(|s| serde_json::to_value(s).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "NOTE".to_owned());
    let location = update
        .place
        .as_deref()
        .map(|place| serde_json::json!({ "raw": place }));
    // The organization's own key space: the same words recorded by another organization are
    // another event; recorded twice by this one, one.
    let id = Uuid::now_v7();
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO tracking_events
             (id, shipment_id, raw_status, raw_description, normalized_status, occurred_at,
              location, dedupe_key, source, recorded_by, organization_id, request_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7,
                 'manual:' || COALESCE($9::text, 'user:' || $10::text) || ':'
                     || tracking_event_key($3, $6, $4, $7),
                 'manual', $8, $9, $11)
         ON CONFLICT (shipment_id, dedupe_key) DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(shipment_id)
    .bind(&raw_status)
    .bind(&update.description)
    .bind(
        update
            .status
            .unwrap_or(crate::domain::ShipmentStatus::Unknown),
    )
    .bind(update.occurred_at)
    .bind(&location)
    .bind(recorder.user_id)
    .bind(organization)
    .bind(owner)
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let outcome = match inserted {
        Some(id) => RecordedManual::New(id),
        None => {
            let existing: Uuid = sqlx::query_scalar(
                "SELECT id FROM tracking_events
                  WHERE shipment_id = $1 AND source = 'manual'
                    AND dedupe_key = 'manual:' || COALESCE($2::text, 'user:' || $3::text) || ':'
                                     || tracking_event_key($4, $5, $6, $7)",
            )
            .bind(shipment_id)
            .bind(organization)
            .bind(owner)
            .bind(&raw_status)
            .bind(update.occurred_at)
            .bind(&update.description)
            .bind(&location)
            .fetch_one(&mut *tx)
            .await?;
            RecordedManual::Existing(existing)
        }
    };
    if let RecordedManual::New(event_id) = &outcome {
        // Ids only: the words are the organization's and may hold a person's details.
        super::credentials::audit(
            &mut tx,
            super::credentials::Audit {
                // An organization's admin is a user here: "admin" in the audit is the platform's.
                actor_type: "user",
                actor_id: Some(recorder.user_id.to_string()),
                action: "tracking_request.manual_update",
                allowed: true,
                details: Some(serde_json::json!({ "request_id": request_id,
                                                  "event_id": event_id })),
                ..Default::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(outcome)
}

/// DAF Phase 11 (09 §4.3: `complete` only once cleanup evidence is recorded): a result that
/// does not say how its cleanup ended is stored with `cleanup: unknown`, the honest evidence of
/// a cleanup nobody saw. Every result therefore carries evidence, and the run's end names it.
fn with_cleanup_evidence(metrics: Option<&serde_json::Value>) -> serde_json::Value {
    let mut metrics = match metrics {
        Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map.clone()),
        _ => serde_json::json!({}),
    };
    if metrics
        .get("cleanup")
        .is_none_or(serde_json::Value::is_null)
    {
        metrics["cleanup"] = serde_json::json!("unknown");
    }
    metrics
}
