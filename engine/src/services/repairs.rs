//! Phase 9: failure samples and repair tasks.
//!
//! When adapters keep failing to read a provider's answer, the Engine opens a *repair task*.
//! A separate program, the AI repair service, claims the task over the internal API, changes
//! the adapter's code elsewhere and reports back. An operator can also ask for an adapter
//! for a provider that has none yet.
//!
//! The Engine's part ends there: it runs no AI, executes no generated code and gives the
//! repair service nothing but the task and the answers the adapter could not read.

use crate::timestamp::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{Audit, audit};
use crate::{
    domain::{ErrorClass, JobOutcome},
    messaging::contracts::JobResult,
};

/// Unreadable answers for this many different lookups of one adapter version, within
/// `WINDOW_HOURS`, open a repair task. One odd shipment is not a broken adapter.
pub const FAILURE_THRESHOLD: i64 = 3;
pub const WINDOW_HOURS: i32 = 24;
/// A courier with few lookups may never fail for 3 shipments in a day (Review_1 part 3a):
/// failures of this many different shipments within `LOW_VOLUME_DAYS`, with no successful
/// lookup by the same version since the first of them, open a repair too. As many as in a
/// day: one or two odd shipments are still no broken adapter.
pub const LOW_VOLUME_THRESHOLD: i64 = 3;
pub const LOW_VOLUME_DAYS: i32 = 7;
/// After a repair attempt failed, the same adapter is not tried again for this long.
pub const RETRY_AFTER_HOURS: i32 = 6;
/// At most this many repair tasks per adapter in 24 hours. A courier that changes its pages
/// again and again, or answers garbage, must not keep the agent busy for ever; an operator can
/// still ask for a repair (`admin request-repair`).
pub const MAX_REPAIRS_PER_DAY: i64 = 3;
/// "Not found" for a shipment shown before points at a broken adapter only while the shipment
/// is current: couriers delete old shipments, which is not a fault.
pub const FOUND_BEFORE_DAYS: i32 = 30;
/// A claimed task whose service went silent is handed out again after this long.
pub const CLAIM_TIMEOUT_HOURS: i32 = 2;
/// A task is handed out at most this often. One that keeps going silent (it crashes the
/// service, or its result never arrives) fails instead of being worked on every two hours for
/// ever (bug fixes 2, item 9).
pub const MAX_CLAIMS: i32 = 3;
/// Samples kept per adapter, and handed to the repair service with a task.
const SAMPLES_KEPT: i64 = 10;
const SAMPLES_PER_TASK: i64 = 3;

const MAX_NOTES: usize = 4000;

/// Until when the failures of a version a merged fix replaces do not count: until the fix was
/// seen working or not (`verified_at`), or, still unverified, until `VERIFY_WAIT_HOURS` after
/// the merge (`$hours` names the query's placeholder of those hours). Those failures say only
/// that the fix was not running yet. Before (Review_1), a fixed 15 minutes after the merge.
macro_rules! fix_pending_at {
    ($hours:literal) => {
        concat!(
            "fix_pending_at AS (
                 SELECT m.adapter_key, m.adapter_version,
                        COALESCE(m.verified_at, m.merged_at + make_interval(hours => ",
            $hours,
            ")) AS until
                   FROM repair_tasks m
                  WHERE m.kind = 'repair' AND m.status = 'published'
                    AND m.merged_at IS NOT NULL) "
        )
    };
}
const MAX_SAMPLE: usize = 100_000;

/// Records the answer of an execution that points at a broken adapter, and opens a repair
/// task when such answers have piled up for different shipments. Called for accepted results
/// only. An answer points at a broken adapter when
///   - the adapter could not read it (PARSE_ERROR, SCHEMA_DRIFT), or crashed reading it
///     (INTERNAL with the answer, bug fixes 8a);
///   - the courier said "not found" for a shipment it showed before, that is not finished and
///     had news in the last `FOUND_BEFORE_DAYS` days (Phase 12).
///
/// Never for answers the adapter understood: a refused login (AUTH_INVALID, the user's to fix,
/// see `credentials::mark_refused`), a wrong one-time code or CAPTCHA (a new challenge), a
/// block, a rate limit or a server error of the courier.
pub async fn record_failure(
    conn: &mut PgConnection,
    provider_id: Uuid,
    p: &JobResult,
    is_run: bool,
) -> Result<(), sqlx::Error> {
    let raw = p.raw_response.as_ref();
    // (class, message, the answer kept, the signal) of a failure that may point at a broken
    // adapter (Phase 6 adds the signals: no answer to show, or a moved address).
    let (class, message, kept, signal) = match (p.outcome, &p.error) {
        // A run of a general task (DAF Phase 14): the AI is told the kind of failure only, and
        // tries the task itself with the examples given for that when it was asked for.
        (JobOutcome::Failure, Some(error)) if is_run => match error.class {
            ErrorClass::ParseError | ErrorClass::SchemaDrift | ErrorClass::Internal => (
                class_name(error.class),
                "a run of this task failed".to_string(),
                None,
                Some("run"),
            ),
            _ => return Ok(()),
        },
        _ if is_run => return Ok(()),
        (JobOutcome::Failure, Some(error))
            if matches!(
                error.class,
                ErrorClass::NetworkTimeout | ErrorClass::AdapterTimeout
            ) =>
        {
            (
                class_name(error.class),
                error.message.clone(),
                None,
                Some("timeout"),
            )
        }
        // Only the courier ending a fresh sign-in points at the adapter. `SESSION_LOST` is
        // the worker's own session store (a person answering an OTP after the session's time,
        // or the store losing it): a working adapter, so it never opens a repair.
        (JobOutcome::Failure, Some(error)) if matches!(error.class, ErrorClass::AuthExpired) => (
            class_name(error.class),
            error.message.clone(),
            None,
            Some("session_expired"),
        ),
        // The SDK marks a block or a server error after a redirect elsewhere or a 404/410 as
        // `moved: ` and sends the answer with it (`worker.py`): the courier moved its page.
        (JobOutcome::Failure, Some(error))
            if matches!(error.class, ErrorClass::Blocked | ErrorClass::Http5xx)
                && raw.is_some()
                && error.message.starts_with("moved: ") =>
        {
            (
                class_name(error.class),
                error.message.clone(),
                raw,
                Some("moved"),
            )
        }
        (JobOutcome::Failure, Some(error))
            if raw.is_some()
                && matches!(
                    error.class,
                    // INTERNAL with the answer: the adapter's own code crashed reading it (bug
                    // fixes 8a; the SDK sends the answer only then).
                    ErrorClass::ParseError | ErrorClass::SchemaDrift | ErrorClass::Internal
                ) =>
        {
            (class_name(error.class), error.message.clone(), raw, None)
        }
        (JobOutcome::NotFound, _)
            if raw.is_some() && found_before(&mut *conn, p.job_id).await? =>
        {
            (
                "NOT_FOUND".to_string(),
                "the courier says it does not know a shipment it showed before".to_string(),
                raw,
                None,
            )
        }
        _ => return Ok(()),
    };
    // One failure of an adapter at a time (bug fixes 4c3): two stored at the same moment each
    // counted the shipments without the other's, both fell one short, and no repair opened.
    // Taken last in `events::on_result` (after the shipment and job rows), and nothing waits
    // for a row while holding it.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('adapter-failures:' || $1, 0))")
        .bind(&p.adapter_key)
        .execute(&mut *conn)
        .await?;
    let inserted = sqlx::query(
        "INSERT INTO adapter_failure_samples
             (id, adapter_key, adapter_version, provider_id, job_id, execution_id, error_class,
              error_message, tracking_number, content_type, body, signal)
         SELECT $1, $2, $3, $4, j.id, $6, $7, $8, s.tracking_number, $9, $10, $11
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id WHERE j.id = $5
         ON CONFLICT (execution_id) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(&p.adapter_key)
    .bind(&p.adapter_version)
    .bind(provider_id)
    .bind(p.job_id)
    .bind(p.execution_id)
    .bind(class)
    .bind(clip(&message, 2000))
    .bind(kept.map(|r| &r.content_type))
    .bind(kept.map(|r| &r.body))
    .bind(signal)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(());
    }
    // One sample per shipment, its newest (bug fixes 4c3): one shipment looked up again and
    // again filled every place, and the repair saw only that one page. Per shipment, not per
    // number: each organization's shipment of a number keeps its own, which ties its login to
    // a repair (`credentials::login_for_repair`); for that too, a sample from before a task
    // that is waiting or running is kept.
    sqlx::query(
        "DELETE FROM adapter_failure_samples f
          WHERE f.adapter_key = $1 AND f.execution_id <> $2
            AND f.job_id IN (SELECT o.id FROM tracking_jobs o
                              WHERE o.shipment_id = (SELECT j.shipment_id FROM tracking_jobs j
                                                      WHERE j.id = $3))
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                             WHERE t.adapter_key = $1 AND t.status IN ('pending', 'running')
                               AND t.created_at >= f.created_at)",
    )
    .bind(&p.adapter_key)
    .bind(p.execution_id)
    .bind(p.job_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM adapter_failure_samples WHERE adapter_key = $1 AND id NOT IN
             (SELECT id FROM adapter_failure_samples WHERE adapter_key = $1
               ORDER BY created_at DESC, id DESC LIMIT $2)",
    )
    .bind(&p.adapter_key)
    .bind(SAMPLES_KEPT)
    .execute(&mut *conn)
    .await?;

    if is_run && !repairable(conn, &p.adapter_key).await? {
        // Written by people, or whoever asked for it withdrew the examples: nothing the AI
        // could try a fix with.
        return alert_needs_person(
            conn,
            &p.adapter_key,
            "task_failing",
            &today_key(&p.adapter_key),
        )
        .await;
    }
    let opened: Option<Uuid> = sqlx::query_scalar(concat!(
        "WITH ",
        fix_pending_at!("$8"),
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, task_request_id)
         SELECT $1, 'repair', $2, $3,
                (SELECT q.id FROM task_requests q JOIN providers tp ON tp.code = q.code
                  WHERE q.code = $2 AND q.status = 'ready' AND tp.kind = 'task')
          WHERE ((SELECT count(DISTINCT f.tracking_number) FROM adapter_failure_samples f
                   WHERE f.adapter_key = $2 AND f.adapter_version = $3
                     -- An answer, or a moved address (which comes with its answer).
                     AND (f.signal IS NULL OR f.signal IN ('moved', 'run'))
                     AND f.created_at > now() - make_interval(hours => $5)
                     AND NOT EXISTS (SELECT 1 FROM fix_pending_at m
                                      WHERE m.adapter_key = $2 AND m.adapter_version = $3
                                        AND f.created_at <= m.until)) >= $4
                 -- Few lookups (Review_1 part 3a): fewer shipments over more days, as long as
                 -- this version has not succeeded since.
                 OR (SELECT count(DISTINCT f.tracking_number) FROM adapter_failure_samples f
                      WHERE f.adapter_key = $2 AND f.adapter_version = $3
                        AND (f.signal IS NULL OR f.signal IN ('moved', 'run'))
                        AND f.created_at > now() - make_interval(days => $10)
                        AND f.created_at > COALESCE(
                            (SELECT v.last_success_at FROM adapter_versions v
                               JOIN adapters a ON a.id = v.adapter_id
                              WHERE a.key = $2 AND v.version = $3), '-infinity')
                        AND NOT EXISTS (SELECT 1 FROM fix_pending_at m
                                         WHERE m.adapter_key = $2 AND m.adapter_version = $3
                                           AND f.created_at <= m.until)) >= $9
                 -- Phase 6: timeouts and sign-ins that keep ending, which show no answer. A
                 -- courier that is down is not a broken adapter, so they count only when this
                 -- version answered nobody since the first of them, and only when they span
                 -- at least two hours (a short outage opens no repair).
                 OR (SELECT count(DISTINCT f.tracking_number) >= $9
                            AND max(f.created_at) - min(f.created_at) >= interval '2 hours'
                            AND min(f.created_at) > COALESCE(
                                (SELECT v.last_success_at FROM adapter_versions v
                                   JOIN adapters a ON a.id = v.adapter_id
                                  WHERE a.key = $2 AND v.version = $3), '-infinity')
                       FROM adapter_failure_samples f
                      WHERE f.adapter_key = $2 AND f.adapter_version = $3
                        AND f.signal IN ('timeout', 'session_expired')
                        AND f.created_at > now() - make_interval(days => $10)
                        AND NOT EXISTS (SELECT 1 FROM fix_pending_at m
                                         WHERE m.adapter_key = $2 AND m.adapter_version = $3
                                           AND f.created_at <= m.until)))
            AND NOT EXISTS (
                SELECT 1 FROM repair_tasks t WHERE t.adapter_key = $2 AND (
                       t.status IN ('pending', 'running')
                    -- A fix in review, or merged in the last WINDOW_HOURS. The AI service
                    -- refuses a fix that does not raise the version, so a deployed fix fails
                    -- under its own number; the same version failing on means it is not
                    -- running: not deployed yet (a new repair cannot help) or taken back
                    -- (it can). Before, a published fix blocked every later repair of its
                    -- version for good (bug fixes 4c3); now a day after the merge it may.
                    OR (t.status = 'published' AND t.adapter_version = $3
                        AND (t.merged_at IS NULL
                             OR t.merged_at > now() - make_interval(hours => $5)))
                    -- A failed repair, not a failed build try or site search: one of those
                    -- held back the repair of the adapter a later try built (bug fixes
                    -- 2026-12-06).
                    OR (t.status = 'failed' AND t.kind = 'repair'
                        AND t.finished_at > now() - make_interval(hours => $6)
                        -- One that could not reach the internet holds the next back only
                        -- for a few minutes (2026-12-09).
                        AND (t.failure_reason IS DISTINCT FROM $12
                             OR t.finished_at > now() - interval '5 minutes'))))
            AND (SELECT count(*) FROM repair_tasks t
                  WHERE t.adapter_key = $2 AND t.kind = 'repair'
                    AND t.created_at > now() - interval '24 hours'
                    -- A repair ended by an unreachable courier (A17), or by the day's AI token
                    -- cap, used up no try.
                    AND t.failure_reason IS DISTINCT FROM 'the courier could not be reached'
                    AND t.failure_reason IS DISTINCT FROM $11
                    AND t.failure_reason IS DISTINCT FROM $12) < $7
         ON CONFLICT DO NOTHING
         RETURNING id",
    ))
    .bind(Uuid::now_v7())
    .bind(&p.adapter_key)
    .bind(&p.adapter_version)
    .bind(FAILURE_THRESHOLD)
    .bind(WINDOW_HOURS)
    .bind(RETRY_AFTER_HOURS)
    .bind(MAX_REPAIRS_PER_DAY)
    .bind(crate::db::providers::VERIFY_WAIT_HOURS as i32)
    .bind(LOW_VOLUME_THRESHOLD)
    .bind(LOW_VOLUME_DAYS)
    .bind(TOKEN_CAP_FAILURE)
    .bind(NETWORK_UNREACHABLE_FAILURE)
    .fetch_optional(&mut *conn)
    .await?;
    if opened.is_none() {
        needs_person(conn, provider_id, &p.adapter_key, &p.adapter_version).await?;
    }
    if let Some(task_id) = opened {
        tracing::warn!(adapter = %p.adapter_key, adapter_version = %p.adapter_version, %task_id,
            "adapter keeps failing to read the provider's answer; repair task opened");
        audit(
            conn,
            Audit {
                actor_type: "engine",
                action: "repair.opened",
                allowed: true,
                provider_id: Some(provider_id),
                details: Some(json!({ "task_id": task_id, "adapter_key": p.adapter_key,
                                      "adapter_version": p.adapter_version })),
                ..Audit::default()
            },
        )
        .await?;
    }
    Ok(())
}

/// Whether the AI can try a fix of the general task `adapter_key`: somebody asked for it, and
/// their examples are kept.
async fn repairable(conn: &mut PgConnection, adapter_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM task_requests
                         WHERE code = $1 AND status = 'ready' AND examples IS NOT NULL
                           AND draft IS NOT NULL)",
    )
    .bind(adapter_key)
    .fetch_one(conn)
    .await
}

/// An adapter that keeps failing but has had its `MAX_REPAIRS_PER_DAY` repairs today gets no
/// more: a person is needed (bug fixes 8c). Audited once a day per adapter
/// (`repair.needs_person`), when its failures reach the threshold again.
async fn needs_person(
    conn: &mut PgConnection,
    provider_id: Uuid,
    adapter_key: &str,
    adapter_version: &str,
) -> Result<(), sqlx::Error> {
    let (repairs_today, failing): (i64, i64) = sqlx::query_as(concat!(
        "WITH ",
        fix_pending_at!("$4"),
        "SELECT (SELECT count(*) FROM repair_tasks t
                  WHERE t.adapter_key = $1 AND t.kind = 'repair'
                    AND t.created_at > now() - interval '24 hours'
                    -- A repair ended by an unreachable courier (A17) used up no try.
                    AND t.failure_reason IS DISTINCT FROM 'the courier could not be reached'),
                -- Failures counted as the repair's opening counts them: those from while a
                -- merged fix of this version was not yet seen working are not.
                (SELECT count(DISTINCT f.tracking_number) FROM adapter_failure_samples f
                  WHERE f.adapter_key = $1 AND f.adapter_version = $2
                    AND f.created_at > now() - make_interval(hours => $3)
                    AND NOT EXISTS (SELECT 1 FROM fix_pending_at m
                                     WHERE m.adapter_key = $1 AND m.adapter_version = $2
                                       AND f.created_at <= m.until))
                -- A repair still under way (waiting, worked on, or in review) is not a
                -- reason for a person yet.
                * (NOT EXISTS (SELECT 1 FROM repair_tasks t
                                WHERE t.adapter_key = $1
                                  AND (t.status IN ('pending', 'running')
                                       OR (t.status = 'published' AND t.merged_at IS NULL))))::int",
    ))
    .bind(adapter_key)
    .bind(adapter_version)
    .bind(WINDOW_HOURS)
    .bind(crate::db::providers::VERIFY_WAIT_HOURS as i32)
    .fetch_one(&mut *conn)
    .await?;
    if repairs_today < MAX_REPAIRS_PER_DAY
        || failing < FAILURE_THRESHOLD
        || audited_today(conn, "repair.needs_person", Some(adapter_key)).await?
    {
        return Ok(());
    }
    tracing::warn!(adapter = %adapter_key, %adapter_version, repairs_today,
        "adapter still failing after the day's repairs; a person is needed");
    audit(
        conn,
        Audit {
            actor_type: "engine",
            action: "repair.needs_person",
            allowed: false,
            reason: Some("repairs_per_day"),
            provider_id: Some(provider_id),
            details: Some(
                json!({ "adapter_key": adapter_key, "adapter_version": adapter_version,
                                  "repairs_today": repairs_today }),
            ),
            ..Audit::default()
        },
    )
    .await?;
    alert_needs_person(
        conn,
        adapter_key,
        "repairs_used_up",
        &today_key(adapter_key),
    )
    .await
}

/// Raises a `needs_person` alert about `adapter_key`'s courier (Review_1 part 3a: before, a
/// person was needed but only an audit row said so). `key` makes it once per event: an
/// alert with the same key and reason is not raised again.
pub(crate) async fn alert_needs_person(
    conn: &mut PgConnection,
    adapter_key: &str,
    reason: &'static str,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT raise_alert('needs_person', adapter_courier($1),
                            jsonb_build_object('reason', $2::text, 'adapter_key', $1::text),
                            $2 || ':' || $3)",
    )
    .bind(adapter_key)
    .bind(reason)
    .bind(key)
    .execute(conn)
    .await?;
    Ok(())
}

/// `adapter_key` and today's date: an alert once a day.
fn today_key(adapter_key: &str) -> String {
    format!("{adapter_key}:{}", time::OffsetDateTime::now_utc().date())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Sample {
    pub id: Uuid,
    pub adapter_version: String,
    pub error_class: String,
    pub error_message: String,
    pub tracking_number: String,
    /// None for a signal without an answer (Phase 6).
    pub content_type: Option<String>,
    pub body: Option<Value>,
    /// timeout, moved or session_expired (Phase 6); None for an answer the adapter could not
    /// read.
    pub signal: Option<String>,
}

/// A tracking number the repair service looks up once with the finished adapter, before it
/// publishes it (the trial run).
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct TrialNumber {
    pub tracking_number: String,
    /// `found`: the adapter read this shipment before, so the new code must find it too;
    /// `failed`: a repair's sample failed on it, so the new code must read it or say not
    /// found, never fail the same way (Phase 8.5);
    /// `any`: a number a user is waiting for, whatever the courier answers;
    /// `requester`: the same, for a site the system chose (Phase 9): its events prove the site
    /// and are shown to the user at once (`first_result`).
    pub expect: String,
    /// The events stored for it (0 for `any`).
    pub events: i64,
    /// The kind the user said the number is ("LR", "AWB" ...; 2026-12-10): a courier may track
    /// each kind apart (Delhivery: an LRN on another page than an AWB). Absent when not said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_type: Option<String>,
}

/// Trial numbers handed out per task.
const TRIAL_NUMBERS: i64 = 3;

/// A task as handed to the repair service.
#[derive(Debug, Serialize)]
pub struct ClaimedTask {
    pub id: Uuid,
    /// This claim's token. Only its holder may report the result or fetch the login: a task
    /// handed out again after its service went silent must not take a late result from the
    /// first claim (bug fixes 2, item 9).
    pub claim_token: Uuid,
    pub kind: String,
    pub adapter_key: String,
    pub adapter_version: Option<String>,
    pub attempts: i32,
    pub request: Value,
    pub samples: Vec<Sample>,
    pub trial_numbers: Vec<TrialNumber>,
    /// The most tokens this task may use (Review_1 part 3b): what is left of the day's caps
    /// that apply to it. None: no cap.
    pub token_budget: Option<i64>,
    /// The courier's open handoffs with their wake texts (DAF Phase 9, 03 §2.3).
    pub handoffs: Vec<super::handoffs::Brief>,
}

/// id, claim_token, kind, adapter_key, adapter_version, attempts, request, token_budget
type ClaimRow = (
    Uuid,
    Uuid,
    String,
    String,
    Option<String>,
    i32,
    Value,
    Option<i64>,
);

/// Hands out the oldest waiting task (or one whose service went silent) and marks it running.
pub async fn claim(pool: &PgPool) -> Result<Option<ClaimedTask>, sqlx::Error> {
    claim_within(pool, super::spend::Limits::default()).await
}

/// `claim`, handing out at most `per_day` tasks in 24 hours; no token caps.
pub async fn claim_limited(
    pool: &PgPool,
    per_day: u32,
) -> Result<Option<ClaimedTask>, sqlx::Error> {
    claim_within(
        pool,
        super::spend::Limits {
            tasks_per_day: per_day,
            ..Default::default()
        },
    )
    .await
}

/// `claim`, handing out at most `per_day` repairs in 24 hours (bug fixes 8c; 0: no limit). Each
/// repair is a run of the AI model: a flood of broken adapters must not become a flood of paid
/// or rate-limited runs. When the day's repairs are used up, they wait; that a person is
/// needed is audited once a day (`repair.cap_reached`). A search for a courier's site (kind
/// `discover`) runs no model, and building a new courier is never capped by a count (the
/// owner's decision, review of Phase 4: no daily limit on starting unknown couriers): neither
/// is counted nor waits. The token caps below bound every model run, new couriers included.
///
/// And only while the day's tokens allow it (Review_1 part 3b, `spend`): a task whose caps are
/// used up waits, marked so, and a person is told. The task is given what is left as its
/// budget.
pub async fn claim_within(
    pool: &PgPool,
    limits: super::spend::Limits,
) -> Result<Option<ClaimedTask>, sqlx::Error> {
    let per_day = limits.tasks_per_day;
    let mut tx = pool.begin().await?;
    // Handed out MAX_CLAIMS times and silent again: it fails instead.
    let given_up: Vec<(Uuid, String, String)> = sqlx::query_as(
        "UPDATE repair_tasks SET status = 'failed', finished_at = now(), updated_at = now(),
                claim_token = NULL,
                failure_reason = 'handed out ' || attempts || ' times without a result from the repair service'
          WHERE status = 'running' AND claimed_at < now() - make_interval(hours => $1)
            AND attempts >= $2
         RETURNING id, adapter_key, kind",
    )
    .bind(CLAIM_TIMEOUT_HOURS)
    .bind(MAX_CLAIMS)
    .fetch_all(&mut *tx)
    .await?;
    for (task_id, adapter_key, _kind) in given_up {
        tracing::warn!(%task_id, adapter = %adapter_key, "repair task handed out too often without a result; failed");
        // A failed new-provider task counts as one failed try in `onboarding::open_build_tasks`.
        audit(
            &mut tx,
            Audit {
                actor_type: "engine",
                action: "repair.given_up",
                allowed: false,
                reason: Some("too_many_claims"),
                details: Some(json!({ "task_id": task_id, "adapter_key": adapter_key })),
                ..Audit::default()
            },
        )
        .await?;
    }
    // Only repairs count toward the day's tasks and wait for them: a site search uses no
    // model (Phase 1), and new couriers are never capped by a count (review of Phase 4).
    let repairs_used_up = per_day > 0 && day_used_up(&mut tx, per_day).await?;
    super::spend::mark_held(&mut tx, limits).await?;
    let row: Option<ClaimRow> = sqlx::query_as(concat!(
        "UPDATE repair_tasks t SET status = 'running', claimed_at = now(), updated_at = now(),
                                   attempts = attempts + 1, claim_token = gen_random_uuid(),
                                   held_reason = NULL
          WHERE id = (SELECT t.id FROM repair_tasks t
                       WHERE (t.status = 'pending'
                              OR (t.status = 'running'
                                  AND t.claimed_at < now() - make_interval(hours => $1)))
                         AND (NOT $2 OR t.kind <> 'repair')
                         -- Tokens left for it (a site search uses none).
                         AND (t.kind = 'discover' OR coalesce(",
        super::spend::tokens_left!("$3", "$4"),
        ", 1) > 0)
                       ORDER BY t.created_at, t.id FOR UPDATE SKIP LOCKED LIMIT 1)
         RETURNING t.id, t.claim_token, t.kind, t.adapter_key, t.adapter_version, t.attempts,
                   t.request,
                   CASE WHEN t.kind = 'discover' THEN NULL ELSE ",
        super::spend::tokens_left!("$3", "$4"),
        " END"
    ))
    .bind(CLAIM_TIMEOUT_HOURS)
    .bind(repairs_used_up)
    .bind(limits.tokens_per_day)
    .bind(limits.tokens_per_organization_per_day)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((
        id,
        claim_token,
        kind,
        adapter_key,
        adapter_version,
        attempts,
        mut request,
        token_budget,
    )) = row
    else {
        tx.commit().await?;
        return Ok(None);
    };
    if kind == "repair" {
        // The courier's domain as a platform admin approved it (Phase 4), read now from its
        // row, never from the adapter's code: the repair may reach hosts under it.
        let domain: Option<String> = sqlx::query_scalar(
            "SELECT p.domain FROM adapters a JOIN providers p ON p.id = a.provider_id
              WHERE a.key = $1",
        )
        .bind(&adapter_key)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        if !request.is_object() {
            request = json!({});
        }
        request["domain"] = json!(domain.filter(|d| super::psl::acceptable_domain(d)));
        // A general task (DAF Phase 14): what it is, the examples a fix is tried with, and how
        // its runs failed, never what they were given.
        let task: Option<(Value, Value)> = sqlx::query_as(
            "SELECT q.draft, q.examples FROM repair_tasks t
               JOIN task_requests q ON q.id = t.task_request_id
              WHERE t.id = $1 AND q.draft IS NOT NULL AND q.examples IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((spec, examples)) = task {
            let failures: Vec<(String, i64)> = sqlx::query_as(
                "SELECT error_class::text, count(*) FROM adapter_failure_samples
                  WHERE adapter_key = $1 GROUP BY 1 ORDER BY 2 DESC, 1",
            )
            .bind(&adapter_key)
            .fetch_all(&mut *tx)
            .await?;
            request["task"] = json!({
                "spec": spec,
                "examples": examples,
                "failures": failures.iter()
                    .map(|(class, runs)| json!({ "class": class, "runs": runs }))
                    .collect::<Vec<_>>(),
            });
        }
    }
    // Whose login this claim is given, chosen once (bug fixes 6a): the samples and trial numbers
    // below are then only shared shipments and that owner's. Before, they came from every
    // organization: another organization's private page went to the AI (and into the
    // repository as a fixture), and its numbers were looked up with this login. A login whose
    // own lookups failed is preferred, so the repair sees its failures.
    let (scope,): (String,) = sqlx::query_as(concat!(
        "UPDATE repair_tasks SET login_scope = COALESCE((SELECT ",
        login_scope!(),
        repair_logins!(),
        " ORDER BY EXISTS (SELECT 1 FROM adapter_failure_samples f
                             JOIN tracking_jobs j ON j.id = f.job_id
                             JOIN shipments s ON s.id = j.shipment_id
                            WHERE f.adapter_key = t.adapter_key
                              AND s.access_scope = ",
        login_scope!(),
        ") DESC,
                   (c.organization_id IS NULL) DESC, c.created_at DESC
          LIMIT 1), 'none')
          WHERE id = $1
         RETURNING login_scope"
    ))
    .bind(id)
    .bind(WINDOW_HOURS)
    .fetch_one(&mut *tx)
    .await?;
    // The samples of the version the task repairs (Phase 8.6.4): an older version's failures
    // may be fixed already. Only when that version left none are older ones given, each
    // labelled with its version (the repair service says so to the model).
    let samples = sqlx::query_as::<_, Sample>(
        "SELECT f.id, f.adapter_version, f.error_class, f.error_message, f.tracking_number,
                f.content_type, f.body, f.signal
           FROM adapter_failure_samples f
           JOIN tracking_jobs j ON j.id = f.job_id
           JOIN shipments s ON s.id = j.shipment_id
          WHERE f.adapter_key = $1 AND s.access_scope IN ('public', $3)
            AND (f.adapter_version = $4
                 OR NOT EXISTS (SELECT 1 FROM adapter_failure_samples g
                                 WHERE g.adapter_key = $1 AND g.adapter_version = $4))
          ORDER BY f.created_at DESC, f.id DESC LIMIT $2",
    )
    .bind(&adapter_key)
    .bind(SAMPLES_PER_TASK)
    .bind(&scope)
    .bind(&adapter_version)
    .fetch_all(&mut *tx)
    .await?;
    let mut trial_numbers = trial_numbers(&mut tx, &kind, &adapter_key, &scope).await?;
    if kind == "repair" {
        // DAF Phase 4 (M9): the numbers of the courier's stopped lookups first, so the candidate
        // fix's trial reads them and the agent finishes those lookups before the fix ships
        // (`handoffs::finish_lookups`). Read or "not found", never failing the same way.
        for number in
            super::handoffs::finishable_numbers(&mut tx, &adapter_key, &scope, TRIAL_NUMBERS / 2)
                .await?
        {
            if !trial_numbers.iter().any(|n| n.tracking_number == number) {
                trial_numbers.push(TrialNumber {
                    tracking_number: number,
                    expect: "failed".into(),
                    events: 0,
                    number_type: None,
                });
            }
        }
        add_failed_numbers(&mut trial_numbers, &samples);
    }
    if request.get("task").is_some() {
        // Not looked up: it is tried with its examples.
        trial_numbers.clear();
    }
    // A task's stopped runs are their users': nothing of them goes to the AI (DAF Phase 14).
    let handoffs = if kind == "repair" && request.get("task").is_none() {
        super::handoffs::open_briefs(&mut tx, &adapter_key, 20).await?
    } else {
        Vec::new()
    };
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "repair.claimed",
            allowed: true,
            details: Some(json!({ "task_id": id, "adapter_key": adapter_key, "kind": kind })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Some(ClaimedTask {
        id,
        claim_token,
        kind,
        adapter_key,
        adapter_version,
        attempts,
        request,
        samples,
        trial_numbers,
        token_budget,
        handoffs,
    }))
}

/// A repair is also tried, live, with the numbers its samples failed on (Phase 8.5): the
/// fixed adapter must now read them, or at least say "not found", instead of failing the same
/// way. They come from the samples handed to this claim (the same scope rule), each once, none
/// already among the found ones, at most half of `TRIAL_NUMBERS`.
fn add_failed_numbers(numbers: &mut Vec<TrialNumber>, samples: &[Sample]) {
    let mut added = 0;
    for sample in samples {
        if added >= TRIAL_NUMBERS / 2 {
            break;
        }
        if numbers
            .iter()
            .any(|n| n.tracking_number == sample.tracking_number)
        {
            continue;
        }
        numbers.push(TrialNumber {
            tracking_number: sample.tracking_number.clone(),
            expect: "failed".into(),
            events: 0,
            number_type: None,
        });
        added += 1;
    }
}

/// The numbers the finished adapter is tried with. A repair: shipments this courier's adapter
/// read in the last 7 days (they must still be found). A new adapter: shipments users are
/// waiting for. Only shared shipments and those of the login's owner `scope` (bug fixes 6a).
async fn trial_numbers(
    conn: &mut PgConnection,
    kind: &str,
    adapter_key: &str,
    scope: &str,
) -> Result<Vec<TrialNumber>, sqlx::Error> {
    if kind == "discover" {
        // A search for a courier's site looks nothing up (Phase 1).
        Ok(Vec::new())
    } else if kind == "repair" {
        sqlx::query_as(
            "SELECT s.tracking_number, 'found' AS expect,
                    (SELECT count(*) FROM tracking_events e
                      WHERE e.shipment_id = s.id AND e.source = 'courier'
                               AND e.withdrawn_at IS NULL) AS events,
                    s.number_type
               FROM shipments s JOIN adapters a ON a.provider_id = s.provider_id
              WHERE a.key = $1 AND s.archived_at IS NULL AND s.access_scope IN ('public', $3)
                -- What the courier showed, never what a user recorded by hand (Phase 7.2).
                AND EXISTS (SELECT 1 FROM tracking_events e
                             WHERE e.shipment_id = s.id AND e.source = 'courier'
                               AND e.withdrawn_at IS NULL)
                AND EXISTS (SELECT 1 FROM tracking_jobs j
                             WHERE j.shipment_id = s.id AND j.outcome = 'SUCCESS'
                               AND j.completed_at > now() - interval '7 days')
              ORDER BY s.last_event_at DESC NULLS LAST, s.id LIMIT $2",
        )
        .bind(adapter_key)
        .bind(TRIAL_NUMBERS)
        .bind(scope)
        .fetch_all(conn)
        .await
    } else {
        // A site the system chose is proved with these (Phase 9): `requester`, the numbers
        // users wait for, never one the site already said it does not know. A site the
        // operator or a platform admin set marks them `requester` too (2026-12-09): the
        // trial's result for them is sent to the user at once. Only an organization's own
        // address (`adder`) keeps `any`.
        sqlx::query_as(
            "SELECT s.tracking_number,
                    CASE WHEN p.site_approved_by IS NULL
                              OR p.site_approved_by IN ('auto', 'admin')
                         THEN 'requester' ELSE 'any' END AS expect,
                    0::bigint AS events, s.number_type
               FROM shipments s JOIN providers p ON p.id = s.provider_id
              WHERE p.code = $1 AND s.archived_at IS NULL AND s.access_scope IN ('public', $3)
                AND NOT (p.site_approved_by = 'auto' AND s.number_key = ANY(p.proof_numbers))
                AND EXISTS (SELECT 1 FROM tracking_requests r
                             WHERE r.shipment_id = s.id AND r.status = 'active')
              ORDER BY s.created_at DESC, s.id LIMIT $2",
        )
        .bind(adapter_key)
        .bind(TRIAL_NUMBERS)
        .bind(scope)
        .fetch_all(conn)
        .await
    }
}

/// What the repair service reports when it is done with a task.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Finish {
    Published {
        commit_sha: String,
        summary: String,
        /// The build's trial proved the site the system chose: a requester's own number gave
        /// events and the made-up number was "not found" (Phase 9). Only this marks the site
        /// proven: a build that published without trying a requester's number (a phone number
        /// kept private, say) proves nothing (review of Phase 9).
        #[serde(default)]
        proven: bool,
        /// DAF Phase 10 (13 record 9): the repair record the service writes for a repair:
        /// `rootCause`, `failBeforePassAfter`, `regressionTests`, `scriptDigestBefore/After`,
        /// `suiteResult`. Checked here; what does not pass is recorded as unproven.
        #[serde(default)]
        record: Option<Value>,
    },
    Failed {
        reason: String,
        /// The agent found that the courier refuses the stored login (Phase 12). The login is
        /// marked refused; a courier being built waits for a new login instead of spending its
        /// tries, and storing one starts the build again.
        #[serde(default)]
        login_refused: bool,
        /// A new courier needs a login and none the build may use is stored (bug fixes
        /// 2026-12-06): it waits for one, as after a refused login, instead of spending its
        /// tries on a build whose trial run cannot pass. Storing a login it may use starts the
        /// build again (`onboarding::resume_after_login`).
        #[serde(default)]
        login_missing: bool,
        /// The service ran in dry run: it checked and committed the work locally and pushed
        /// nothing (audit M16: shown as a dry run, not as a failed repair).
        #[serde(default)]
        dry_run: bool,
        /// The negative control of a build failed (Phase 4): the automatically approved site
        /// answered a made-up tracking number with data. Since Phase 9 the same as
        /// `proof: site_answers_anything` (the word of a service from before it); ignored
        /// unless the site was chosen automatically and is not proven yet.
        #[serde(default)]
        site_unverified: bool,
        /// A new courier answers only with a login, and none the build may use is stored
        /// (Phase 6): the agent says which kinds. The build pauses for it (`needs_login`).
        #[serde(default)]
        needs_login: Option<NeedsLogin>,
        /// A new courier is reached on a host outside its domain (an API on another domain):
        /// the build pauses until a platform admin approves the host (Phase 6).
        #[serde(default)]
        needs_host: Option<String>,
        /// The courier has no online tracking (Phase 7.1): a search that worked found no site
        /// of its own, or its site carries no tracking (`discover` tasks), or the AI looked at
        /// its site and found none (`new_provider` tasks). Never taken for a repair: a live
        /// courier does not lose its tracking by the AI's word (D11).
        #[serde(default)]
        no_online_tracking: Option<NoTracking>,
        /// The proof of a site the system chose failed (Phase 9, 1.4):
        /// `site_answers_anything` (it gave data for the made-up number) or `no_events` (the
        /// requester's numbers never gave events) moves to the next candidate;
        /// `number_unknown` keeps the site and marks the numbers in `proof_numbers` as not
        /// known there. Taken only for a new courier whose chosen site is not proven yet.
        #[serde(default)]
        proof: Option<String>,
        #[serde(default)]
        proof_numbers: Vec<String>,
        /// The courier answers only with a login, and its site was not confirmed well enough
        /// to send one to it (Phase 9, 1.3): the courier fails, and nobody's login is sent.
        #[serde(default)]
        site_not_trusted: bool,
        /// The courier's site did not answer the service's probe before a timeout repair
        /// (Phase 9, A17): nothing for the AI to fix. The try is not counted, and the courier's
        /// breaker opens a level up.
        #[serde(default)]
        courier_unreachable: bool,
        /// Every requester number met a bot-protection page (A19): a new courier fails for good
        /// (no automatic rounds); a repair pauses the courier for a day.
        #[serde(default)]
        bot_wall: bool,
        /// The day's AI token cap stopped the work before it had what a whole build needs
        /// (2026-12-09): not the courier's fault, and not the adapter's. The try is not counted
        /// (a new courier is not marked failed for it, nor does a repair use up one of the
        /// day's); the next one starts once the cap lets a task be handed out again. The
        /// service does not say so for a task that had enough and still ran out.
        #[serde(default)]
        token_cap: bool,
        /// The repair service could not reach the internet (2026-12-09): every site it tried
        /// and the well-known hosts it checks failed to connect. The try is not counted, and
        /// the next starts after a short wait (5 minutes, growing to 30). Nothing else of the
        /// report is taken.
        #[serde(default)]
        network_unreachable: bool,
        /// The build ended without any passing trial, and its last checks failed this way
        /// (2026-12-09): `lint`, `tests`, `rules`, `trial`, `nothing_written` or `no_checks`.
        /// Two such builds in a row for the same site ending the same way end the round
        /// (`onboarding::open_build_tasks`). Anything else is not taken.
        #[serde(default)]
        stalled: Option<String>,
    },
}

/// The words a build's `stalled` may be (2026-12-09).
pub const STALLED_KINDS: [&str; 7] = [
    "lint",
    "tests",
    "rules",
    "trial",
    "nothing_written",
    "no_checks",
    // Nobody answered the questions the trial needed (2026-12-10).
    "person",
];

/// What a task ended by an unreachable courier records (A17). Such tasks are not counted among
/// the day's repairs.
pub const COURIER_UNREACHABLE_FAILURE: &str = "the courier could not be reached";

/// What a task records when the repair service could not reach the internet at all (2026-12-09:
/// the laptop's connection dropped for a few minutes): neither the courier's site nor the
/// well-known hosts it checks answered. Not the courier's fault, nor the adapter's: such a task
/// uses up no try, and the next starts after a short wait ([`next_try_at!`]).
#[macro_export]
macro_rules! network_unreachable_failure {
    () => {
        "the repair service could not reach the internet"
    };
}
pub const NETWORK_UNREACHABLE_FAILURE: &str = network_unreachable_failure!();

/// Minutes before a courier's next build try or site search after an ordinary failed one (the
/// site may be down for a moment). A macro, so SQL text can carry it as a literal.
#[macro_export]
macro_rules! retry_after_minutes {
    () => {
        10
    };
}

/// The SQL time at which the next try may start after the failed task `$t` (a `repair_tasks`
/// alias): `$mins` minutes after an ordinary failure; after the internet could not be reached,
/// 5 minutes, then 10, 20 and at most 30 as such failures of the courier follow each other
/// within three hours (2026-12-09: retried soon, but not every minute through a long outage).
#[macro_export]
macro_rules! next_try_at {
    ($t:literal, $mins:literal) => {
        concat!(
            "(",
            $t,
            ".finished_at + CASE WHEN ",
            $t,
            ".failure_reason = '",
            $crate::network_unreachable_failure!(),
            "' THEN make_interval(mins => LEAST(30, (5 * power(2.0::float8, (LEAST(4,
                       (SELECT count(*) FROM repair_tasks o
                         WHERE o.adapter_key = ",
            $t,
            ".adapter_key AND o.kind = ",
            $t,
            ".kind
                           AND o.status = 'failed' AND o.failure_reason = ",
            $t,
            ".failure_reason
                           AND o.finished_at <= ",
            $t,
            ".finished_at
                           AND o.finished_at > ",
            $t,
            ".finished_at - interval '3 hours')) - 1)::float8))::int))
                 ELSE make_interval(mins => ",
            $mins,
            ") END)"
        )
    };
}

/// What a task stopped by the day's AI token cap records. Such tasks use up no try.
pub const TOKEN_CAP_FAILURE: &str =
    "the day's AI token cap was reached; the work goes on when the cap allows it again";

/// Why a new courier failed when its website shows a bot-protection page to every lookup (A19).
pub const BOT_WALL_FAILURE: &str = "the courier's website blocks automated tracking";

/// What the AI's "no online tracking" for a chosen, unproven site counts as (review of Phase 9):
/// a wrong candidate, not a courier without tracking. Never a word the service may send.
const NO_TRACKING_THERE: &str = "no_tracking_there";

/// The proof words the repair service may report.
pub const PROOF_WORDS: [&str; 3] = ["site_answers_anything", "no_events", "number_unknown"];

/// The verdict "no online tracking", and what it rests on.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NoTracking {
    /// `no_own_site`, `no_tracking_on_site` (the search) or `agent` (the AI).
    pub kind: String,
}

/// The verdict kinds the repair service may report.
pub const NO_TRACKING_KINDS: [&str; 3] = ["no_own_site", "no_tracking_on_site", "agent"];

/// The login kinds a paused build asks for.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NeedsLogin {
    #[serde(default)]
    pub kinds: Vec<String>,
}

/// The names of what a courier gives its customers, as the intake stores them (Phase 6). Any
/// other name the AI sends is dropped.
pub const CANONICAL_KINDS: [&str; 7] = [
    "api_key",
    "token",
    "username",
    "password",
    "client_id",
    "client_secret",
    "account_code",
];

/// The canonical kinds among `kinds`, sorted, each once.
pub fn canonical_kinds(kinds: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = kinds
        .iter()
        .filter(|k| CANONICAL_KINDS.contains(&k.as_str()))
        .cloned()
        .collect();
    kept.sort();
    kept.dedup();
    kept
}

/// What a courier whose paused build waited too long for a login shows (Phase 6, L3).
pub const LOGIN_NEVER_GIVEN: &str = "the courier needs a login and nobody gave one within 7 \
     days; an admin can try again (admin retry-provider) once the login is stored";

/// Why a new courier's build failed when no number a user waits for gave tracking events
/// (Phase 6): "not found", or a person being asked, is not enough to go live.
pub const NO_DATA_FOR_NUMBER: &str = "no tracking data for the user's number";

/// Why an agent-requested host was turned down by a platform admin (Phase 6).
pub const HOST_REJECTED: &str = "the courier is reached on a host a platform admin did not approve";

/// What a courier whose build stopped on a refused login shows to its users.
pub const LOGIN_REFUSED_BUILD_FAILURE: &str = "the courier refused the stored login; an \
     organization's admin must store a new login for it (store a new login), and the adapter is \
     built again by itself";

/// What a courier whose build waits for a login it may use shows to its users.
pub const LOGIN_MISSING_BUILD_FAILURE: &str = "the courier needs a login and none the build may \
     use is stored; a platform admin, or an admin of the organization that added the courier, \
     must store its login, and the adapter is built by itself";

/// Closes a running task. Returns false when there is no such running task, or when it is
/// Lints a root-cause statement for identifiers (13 record 9): a word with three or more
/// digits (a consignment or order number), an address or a link is replaced. At most 200
/// characters.
fn lint_statement(text: &str) -> String {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            let digits = w.bytes().filter(u8::is_ascii_digit).count();
            if digits >= 3 || w.contains('@') || w.contains("://") || w.starts_with("www.") {
                "[id]".to_string()
            } else {
                w.to_string()
            }
        })
        .collect();
    let mut out = words.join(" ");
    if out.chars().count() > 200 {
        out = out.chars().take(199).collect::<String>() + "…";
    }
    out
}

/// Writes the repair record of published repair `id` (03 §9.3, 13 record 9). The handoffs it
/// answers are the courier's open ones and those this repair delivered.
async fn write_record(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    adapter_key: &str,
    commit_sha: &str,
    record: Option<&Value>,
) -> Result<(), sqlx::Error> {
    let empty = json!({});
    let record = record.filter(|r| r.is_object()).unwrap_or(&empty);
    let digest_ok = |v: &Value| {
        v.as_str()
            .filter(|d| {
                d.len() == 71
                    && d.starts_with("sha256:")
                    && d[7..]
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .map(str::to_string)
    };
    let fbpa = record["failBeforePassAfter"].as_bool().unwrap_or(false);
    let mut root = record["rootCause"].clone();
    if let Some(statement) = root.get("statement").and_then(Value::as_str) {
        root["statement"] = json!(lint_statement(statement));
    }
    if let Some(refs) = root.get("evidenceRefs").and_then(Value::as_array) {
        let refs: Vec<Value> = refs
            .iter()
            .filter_map(Value::as_str)
            // Names of evidence only (`failure_sample`, `brief`, `net:<step>`).
            .filter(|r| {
                (1..=60).contains(&r.len())
                    && r.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:.-".contains(&b)
                    })
                    && r.bytes().filter(u8::is_ascii_digit).count() < 3
            })
            .take(20)
            .map(|r| json!(r))
            .collect();
        root["evidenceRefs"] = json!(refs);
    }
    let valid: bool = sqlx::query_scalar("SELECT COALESCE(daf_root_cause_ok($1), false)")
        .bind(&root)
        .fetch_one(&mut *conn)
        .await?;
    // "Proven" needs the failure reproduced and fixed (12 G6).
    if !valid || (root["confidence"] == "proven" && !fbpa) {
        if valid {
            root["confidence"] = json!("probable");
        } else {
            tracing::warn!(task_id = %id, "the repair came without a valid root cause");
            root = json!({ "category": "unknown", "statement": "No root cause was given.",
                           "confidence": "unproven", "unprovenBecause": "no_time" });
        }
    }
    let tests: Vec<String> = record["regressionTests"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|t| t.len() <= 200 && t.starts_with("workers/tests/") && !t.contains(".."))
                .take(20)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let suite = record["suiteResult"]
        .as_str()
        .filter(|s| ["pass", "fail", "not_run"].contains(s))
        .unwrap_or("not_run");
    let sha = commit_sha.to_ascii_lowercase();
    let sha_ok = (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    if !sha_ok {
        tracing::warn!(task_id = %id, "no repair record: the commit is not a commit id");
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO daf_repair_records
             (repair_id, adapter_key, handoff_keys, fingerprint, root_cause, commit_sha,
              script_digest_before, script_digest_after, regression_tests,
              fail_before_pass_after, suite_result, prevention_status)
         SELECT $1, $2, COALESCE(array_agg(s.handoff_key ORDER BY s.enqueued_at), '{}'),
                (array_agg(h.brief->>'fingerprint' ORDER BY s.enqueued_at)
                   FILTER (WHERE h.brief->>'fingerprint' ~ '^sha256:[0-9a-f]{12,64}$'))[1],
                $3, $4, $5, $6, $7, $8, $9, CASE WHEN $8 THEN 'V' ELSE 'N' END
           FROM daf_handoff_state s
           JOIN tracking_jobs j ON j.id = s.job_id JOIN adapters a ON a.id = j.adapter_id
           LEFT JOIN daf_handoffs h ON h.handoff_key = s.handoff_key AND h.event = 'enqueued'
          WHERE a.key = $2 AND NOT s.superseded
            -- Open, or delivered by this repair (while it ran).
            AND (s.disposition IS NULL
                 OR EXISTS (SELECT 1 FROM daf_handoffs d JOIN repair_tasks t ON t.id = $1
                             WHERE d.handoff_key = s.handoff_key AND d.event = 'disposition'
                               AND d.disposition = 'delivered' AND d.at >= t.claimed_at))
         ON CONFLICT (repair_id) DO NOTHING",
    )
    .bind(id)
    .bind(adapter_key)
    .bind(&root)
    .bind(&sha)
    .bind(digest_ok(&record["scriptDigestBefore"]))
    .bind(digest_ok(&record["scriptDigestAfter"]))
    .bind(&tests)
    .bind(fbpa)
    .bind(suite)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// held by another claim than `claim_token` (bug fixes 2, item 9).
pub async fn finish(
    pool: &PgPool,
    id: Uuid,
    claim_token: Uuid,
    outcome: &Finish,
) -> Result<bool, sqlx::Error> {
    let (status, commit_sha, summary, reason) = match outcome {
        Finish::Published {
            commit_sha,
            summary,
            ..
        } => (
            "published",
            Some(clip(commit_sha, 64)),
            Some(clip(summary, 2000)),
            None,
        ),
        Finish::Failed {
            network_unreachable: true,
            ..
        } => (
            "failed",
            None,
            None,
            Some(NETWORK_UNREACHABLE_FAILURE.to_string()),
        ),
        Finish::Failed {
            courier_unreachable: true,
            ..
        } => (
            "failed",
            None,
            None,
            Some(COURIER_UNREACHABLE_FAILURE.to_string()),
        ),
        Finish::Failed { bot_wall: true, .. } => {
            ("failed", None, None, Some(BOT_WALL_FAILURE.to_string()))
        }
        Finish::Failed {
            token_cap: true, ..
        } => ("failed", None, None, Some(TOKEN_CAP_FAILURE.to_string())),
        Finish::Failed { reason, .. } => ("failed", None, None, Some(clip(reason, 2000))),
    };
    let dry_run = matches!(outcome, Finish::Failed { dry_run: true, .. });
    let stalled = match outcome {
        Finish::Failed {
            stalled: Some(kind),
            ..
        } if STALLED_KINDS.contains(&kind.as_str()) => Some(kind.as_str()),
        _ => None,
    };
    let mut tx = pool.begin().await?;
    let task: Option<(String, String)> = sqlx::query_as(
        "UPDATE repair_tasks SET status = $2, commit_sha = $3, summary = $4, failure_reason = $5,
                                 finished_at = now(), updated_at = now(), claim_token = NULL,
                                 dry_run = $7, stalled = $8
          WHERE id = $1 AND status = 'running' AND claim_token = $6
            -- A discovery task ends with the site it found (`discovery::found`), never with a
            -- commit: it has no pull request (Phase 1).
            AND NOT (kind IN ('discover', 'draft_task') AND $2 = 'published')
          RETURNING adapter_key, kind",
    )
    .bind(id)
    .bind(status)
    .bind(&commit_sha)
    .bind(&summary)
    .bind(&reason)
    .bind(claim_token)
    .bind(dry_run)
    .bind(stalled)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((adapter_key, kind)) = task else {
        return Ok(false);
    };
    if let (
        Finish::Published {
            commit_sha, record, ..
        },
        "repair",
    ) = (outcome, kind.as_str())
    {
        write_record(&mut tx, id, &adapter_key, commit_sha, record.as_ref()).await?;
    }
    // DAF Phase 4 (M8): a repair that failed for good leaves its stopped lookups unfinished:
    // they are `unresolved`, and the monitor tells the owner. Not for a try that only met an
    // unreachable internet, nor a dry run: those are tried again.
    if kind == "repair"
        && status == "failed"
        && !matches!(
            outcome,
            Finish::Failed {
                network_unreachable: true,
                ..
            } | Finish::Failed { dry_run: true, .. }
        )
    {
        super::handoffs::unresolved_for_adapter(&mut tx, id, &adapter_key).await?;
    }
    if let Finish::Failed {
        network_unreachable: true,
        ..
    } = outcome
    {
        // Nothing else of the report is taken: the service saw no site at all. The try is not
        // counted, and the next starts after a short wait (`next_try_at!`).
        tracing::warn!(task_id = %id, adapter = %adapter_key, %kind,
            "the repair service could not reach the internet; the task is tried again soon");
        audit(
            &mut tx,
            Audit {
                actor_type: "worker",
                actor_id: Some("ai-repair".into()),
                action: "repair.finished",
                allowed: false,
                reason: Some("network_unreachable"),
                details: Some(json!({ "task_id": id, "adapter_key": adapter_key })),
                ..Audit::default()
            },
        )
        .await?;
        tx.commit().await?;
        return Ok(true);
    }
    if let Finish::Failed {
        login_refused: true,
        ..
    } = outcome
    {
        login_refused_by_courier(&mut tx, id, &adapter_key, &kind).await?;
    }
    // A login is needed, users gave theirs, and the site the system chose is not proven
    // (Phase 9, 1.3): waiting for a login would wait for ever (theirs is never sent
    // there), so the courier ends plainly instead, nobody asked.
    let asks_login = matches!(
        outcome,
        Finish::Failed {
            login_missing: true,
            ..
        } | Finish::Failed {
            needs_login: Some(_),
            ..
        }
    );
    let untrusted = kind == "new_provider"
        && asks_login
        && sqlx::query_scalar::<_, bool>(
            // Secret-safe is only a ranking hint now (review of Phase 9): every signal of it can
            // be faked by whoever runs the site, so no requester's login goes to an unproven
            // chosen site.
            "SELECT EXISTS (SELECT 1 FROM providers p
                             WHERE p.code = $1 AND p.site_approved_by = 'auto'
                               AND p.site_proven_at IS NULL
                               AND EXISTS (SELECT 1 FROM provider_credentials c
                                            WHERE c.provider_id = p.id AND c.origin = 'requester'
                                              AND c.revoked_at IS NULL AND c.held_at IS NOT NULL
                                              AND NOT c.link_only))",
        )
        .bind(&adapter_key)
        .fetch_one(&mut *tx)
        .await?;
    if untrusted {
        failed_proof(&mut tx, id, &adapter_key, None, &[], true).await?;
    }
    if let Finish::Failed {
        login_missing: true,
        ..
    } = outcome
        && kind == "new_provider"
        && !untrusted
    {
        // Only a courier that needs a login: the report cannot hold back any other.
        let waiting = sqlx::query(
            "UPDATE providers SET status = 'failed', waiting_for_login = true, build_failure = $2,
                                  updated_at = now()
              WHERE code = $1 AND status = 'building' AND requires_credential
                -- Not when one is stored after all: stored while the task ran, or one the
                -- service could not be given (a fault of the secret store). Then it counts as
                -- an ordinary failed try instead of waiting for a login nobody will store.
                AND NOT EXISTS (SELECT 1 FROM provider_credentials c
                                 WHERE c.provider_id = providers.id AND c.revoked_at IS NULL
                                   AND c.refused_at IS NULL AND c.held_at IS NULL
                                   AND (c.organization_id IS NULL
                                        OR c.organization_id = providers.added_by_organization))",
        )
        .bind(&adapter_key)
        .bind(LOGIN_MISSING_BUILD_FAILURE)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if waiting > 0 {
            tracing::warn!(task_id = %id, adapter = %adapter_key,
                "the courier needs a login the build may use; waiting for one");
        }
    }
    if let Finish::Failed {
        needs_login: Some(asked),
        ..
    } = outcome
        && kind == "new_provider"
        && !untrusted
    {
        paused_for_login(&mut tx, id, &adapter_key, &canonical_kinds(&asked.kinds)).await?;
    }
    if let Finish::Failed {
        needs_host: Some(host),
        ..
    } = outcome
        && kind == "new_provider"
    {
        paused_for_host(&mut tx, id, &adapter_key, host).await?;
    }
    // The AI found no tracking on an unconfirmed chosen site: the next candidate was chosen.
    let mut moved_on = false;
    if let Finish::Failed {
        no_online_tracking: Some(verdict),
        reason,
        ..
    } = outcome
    {
        moved_on |=
            no_tracking_verdict(&mut tx, id, &adapter_key, &kind, &verdict.kind, reason).await?;
    }
    if let Finish::Failed {
        proof,
        proof_numbers,
        site_unverified,
        site_not_trusted,
        ..
    } = outcome
        && kind == "new_provider"
    {
        // `site_unverified` is the word of a service from before Phase 9.
        let proof = proof
            .as_deref()
            .or(site_unverified.then_some("site_answers_anything"));
        failed_proof(
            &mut tx,
            id,
            &adapter_key,
            proof,
            proof_numbers,
            *site_not_trusted,
        )
        .await?;
    }
    // Something a person asked for that this system cannot do (DAF Phase 14).
    match outcome {
        Finish::Failed { bot_wall: true, .. } => {
            super::task_requests::not_possible(
                &mut tx,
                id,
                "the website does not let automated visitors in",
            )
            .await?;
        }
        Finish::Failed {
            no_online_tracking: Some(_),
            reason,
            ..
        } => super::task_requests::not_possible(&mut tx, id, reason).await?,
        _ => {}
    }
    if let Finish::Failed {
        courier_unreachable,
        bot_wall,
        ..
    } = outcome
        && (*courier_unreachable || *bot_wall)
    {
        courier_not_answering(&mut tx, id, &adapter_key, &kind, *bot_wall).await?;
    }
    if let Finish::Published { proven: true, .. } = outcome
        && kind == "new_provider"
    {
        // The build passed its trial with the requester's number and the made-up one: the
        // site the system chose is proven (Phase 9). Nothing for a site a person approved.
        super::discovery::proven(&mut tx, id, &adapter_key).await?;
    }
    // An early first result (read while the site was explored) never stays on a site whose
    // proof failed, or that the AI found without tracking or behind a bot wall: removed, and
    // the user sees the plain stage again (2026-12-09).
    if kind == "new_provider"
        && (untrusted
            || moved_on
            || matches!(
                outcome,
                Finish::Failed { proof: Some(_), .. }
                    | Finish::Failed {
                        site_unverified: true,
                        ..
                    }
                    | Finish::Failed {
                        site_not_trusted: true,
                        ..
                    }
                    | Finish::Failed {
                        no_online_tracking: Some(_),
                        ..
                    }
                    | Finish::Failed { bot_wall: true, .. }
            ))
    {
        super::events::remove_early(&mut tx, &adapter_key).await?;
    }
    // A failed proof moved the courier to its next candidate: built at once, not after the
    // background loop's next pass (the user waits).
    let next_site = kind == "new_provider"
        && matches!(
            outcome,
            Finish::Failed { proof: Some(_), .. }
                | Finish::Failed {
                    site_unverified: true,
                    ..
                }
        )
        || moved_on;
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "repair.finished",
            allowed: status == "published",
            reason: if dry_run {
                Some("dry_run")
            } else {
                (status == "failed").then_some("repair_failed")
            },
            details: Some(
                json!({ "task_id": id, "adapter_key": adapter_key, "commit_sha": commit_sha }),
            ),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    if next_site && let Err(error) = super::onboarding::open_build_tasks(pool).await {
        tracing::error!(%error, adapter = %adapter_key, "the next candidate's build is asked for later");
    }
    Ok(true)
}

/// The service found the courier's site not answering (A17) or behind a bot wall (A19). A
/// repair's courier pauses (its breaker opens a level up, or for a day); a new courier behind a
/// bot wall fails for good: the system does not get past such pages, and trying again in a
/// round would meet the same wall.
async fn courier_not_answering(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
    kind: &str,
    bot_wall: bool,
) -> Result<(), sqlx::Error> {
    let provider: Option<Uuid> = sqlx::query_scalar(
        "SELECT p.id FROM providers p
          WHERE p.code = $1
             OR p.id = (SELECT a.provider_id FROM adapters a WHERE a.key = $1)
          LIMIT 1",
    )
    .bind(adapter_key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(provider_id) = provider else {
        return Ok(());
    };
    if kind == "new_provider" && bot_wall {
        sqlx::query(
            "UPDATE providers SET status = 'failed', build_failure = $2, next_round_at = NULL,
                                  bot_wall_since = COALESCE(bot_wall_since, now()), updated_at = now()
              WHERE id = $1 AND status = 'building'",
        )
        .bind(provider_id)
        .bind(BOT_WALL_FAILURE)
        .execute(&mut *conn)
        .await?;
    } else {
        super::breaker::service_found(conn, provider_id, bot_wall).await?;
    }
    tracing::warn!(%task_id, adapter = %adapter_key, bot_wall,
        "the courier's site is not answering; nothing for the AI to fix");
    Ok(())
}

/// A new courier's build reported its site's proof failed, or that its login cannot be sent
/// to an unconfirmed site (Phase 9, 1.3 and 1.4). Taken only while the courier's site was
/// chosen by the system and is not proven yet; for any other courier the task is an ordinary
/// failure. None of these counts as a failed try: the courier's round starts again
/// (`build_started_at`).
///
/// Returns true only for the AI's "no tracking there" on the last candidate when every
/// candidate of this round said the same (Phase 10, B2): the caller then marks the courier as
/// having no online tracking instead of searching again.
async fn failed_proof(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
    proof: Option<&str>,
    proof_numbers: &[String],
    site_not_trusted: bool,
) -> Result<bool, sqlx::Error> {
    if proof.is_none() && !site_not_trusted {
        return Ok(false);
    }
    let courier: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM providers
          WHERE code = $1 AND status = 'building' AND site_approved_by = 'auto'
            AND site_proven_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = providers.id)
          FOR UPDATE",
    )
    .bind(adapter_key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(provider_id) = courier else {
        tracing::warn!(%task_id, adapter = %adapter_key,
            "a proof result is not taken for a courier whose site is not an unproven chosen one");
        return Ok(false);
    };
    if site_not_trusted {
        // Nobody is asked and nothing is retried by itself: the login is never sent there.
        sqlx::query(
            "UPDATE providers SET status = 'failed', build_failure = $2, next_round_at = NULL,
                                  updated_at = now()
              WHERE id = $1",
        )
        .bind(provider_id)
        .bind(super::discovery::SITE_NOT_TRUSTED_FAILURE)
        .execute(&mut *conn)
        .await?;
        tracing::warn!(%task_id, adapter = %adapter_key,
            "the courier needs a login and its site is not confirmed; the login is not sent");
        return Ok(false);
    }
    match proof {
        Some(why @ ("site_answers_anything" | "no_events" | NO_TRACKING_THERE)) => {
            let words = match why {
                "no_events" => "the requester's numbers gave no events there",
                NO_TRACKING_THERE => super::discovery::NO_TRACKING_THERE_WORDS,
                _ => "it answered a made-up tracking number with data",
            };
            // Recorded for this round only, never rejected for good (review of Phase 9): a
            // site that was down during its build, or a build that went wrong, is tried again
            // in the courier's next round.
            if super::discovery::next_candidate(&mut *conn, provider_id, words, false)
                .await?
                .is_none()
            {
                // Every site this round found was looked at by the AI and none has tracking:
                // the courier has none, said plainly and looked at again later (Phase 10, B2;
                // searching again for ever told the user nothing). Any other failure among
                // them (a site that was down, a wrong proof) leaves it to the next round.
                if why == NO_TRACKING_THERE
                    && super::discovery::take_round_without_tracking(&mut *conn, provider_id)
                        .await?
                {
                    tracing::warn!(%task_id, adapter = %adapter_key,
                        "no candidate site of this courier has tracking");
                    return Ok(true);
                }
                super::discovery::none_left(&mut *conn, provider_id).await?;
            }
            tracing::warn!(%task_id, adapter = %adapter_key, proof = why,
                "the chosen site failed its proof; the next candidate is tried");
        }
        Some("number_unknown") => {
            // Only numbers of this courier's waiting shipments the build may have tried: the
            // service's list is matched against them, never stored as it came.
            let keys: Vec<String> = sqlx::query_scalar(
                "UPDATE shipments s SET not_found_checks = GREATEST(s.not_found_checks, 1)
                  WHERE s.provider_id = $1 AND s.archived_at IS NULL
                    AND s.tracking_number = ANY($2)
                    AND EXISTS (SELECT 1 FROM tracking_requests r
                                 WHERE r.shipment_id = s.id AND r.status = 'active')
                 RETURNING s.number_key",
            )
            .bind(provider_id)
            .bind(proof_numbers.iter().take(10).cloned().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE providers SET build_started_at = now(), updated_at = now(),
                        proof_numbers = (SELECT COALESCE(array_agg(k), '{}') FROM
                                          (SELECT DISTINCT unnest(proof_numbers || $2::text[]) AS k
                                            LIMIT 50) x)
                  WHERE id = $1",
            )
            .bind(provider_id)
            .bind(&keys)
            .execute(&mut *conn)
            .await?;
            tracing::warn!(%task_id, adapter = %adapter_key, numbers = keys.len(),
                "the chosen site does not know the requester's numbers; it waits for another");
        }
        _ => {}
    }
    Ok(false)
}

/// The repair service says the courier has no online tracking (Phase 7.1). Taken only from
/// the search for a new courier's site (no own site; its site has no tracking) and from the
/// AI building a new courier; for a repair it is ignored (D11) and the task is an ordinary
/// failure. A courier with an adapter is never marked (`onboarding::mark_no_tracking`). A
/// taken verdict does not count as a failed try.
async fn no_tracking_verdict(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
    kind: &str,
    verdict: &str,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    use super::onboarding::{self, NoTrackingBy};
    if (kind, verdict) == ("new_provider", "agent") {
        // A site the system chose and nobody confirmed is only the best candidate: the AI
        // finding no tracking there says the candidate is wrong, not that the courier has no
        // tracking (review of Phase 9). The next candidate is tried, as after a failed proof;
        // only a confirmed site (a person's, or a proven one) marks the whole courier, and so
        // does the last candidate when every one of this round said so (Phase 10, B2).
        let unconfirmed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM providers
                             WHERE code = $1 AND status = 'building' AND site_approved_by = 'auto'
                               AND site_proven_at IS NULL)",
        )
        .bind(adapter_key)
        .fetch_one(&mut *conn)
        .await?;
        if unconfirmed
            && !failed_proof(
                conn,
                task_id,
                adapter_key,
                Some(NO_TRACKING_THERE),
                &[],
                false,
            )
            .await?
        {
            return Ok(true);
        }
    }
    let (by, why) = match (kind, verdict) {
        ("discover", "no_own_site") => (NoTrackingBy::Discovery, onboarding::NO_OWN_SITE.into()),
        ("discover", "no_tracking_on_site") => (
            NoTrackingBy::Discovery,
            onboarding::NO_TRACKING_ON_SITE.into(),
        ),
        ("new_provider", "agent") => (
            NoTrackingBy::Agent,
            format!(
                "{}: {}",
                onboarding::AGENT_NO_TRACKING,
                clip(&crate::text::shown(reason), 400)
            ),
        ),
        _ => {
            tracing::warn!(%task_id, adapter = %adapter_key, kind, verdict,
                "a verdict of no online tracking is not taken for this task");
            return Ok(false);
        }
    };
    if onboarding::mark_no_tracking(&mut *conn, adapter_key, &why, by).await? {
        sqlx::query("UPDATE repair_tasks SET no_online_tracking = true WHERE id = $1")
            .bind(task_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(false)
}

/// A new courier's build pauses for a login (Phase 6): the agent found the courier answers
/// only with one, of these kinds. Only when no login the build may use is stored (the
/// platform's, or the adding organization's, as in `login_missing`); with one stored after all
/// the try counts as an ordinary failed one. No canonical kind: an ordinary failed try too (no
/// kind is assumed). The try is not counted: storing a login starts a new round.
async fn paused_for_login(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
    kinds: &[String],
) -> Result<(), sqlx::Error> {
    if kinds.is_empty() {
        return Ok(());
    }
    let paused = sqlx::query(
        "UPDATE providers SET status = 'failed', waiting_for_login = true, build_failure = $2,
                              credential_mode = 'required', requires_credential = true,
                              credential_kinds = $3,
                              needs_login_since = COALESCE(needs_login_since, now()),
                              updated_at = now()
          WHERE code = $1 AND status = 'building'
            AND NOT EXISTS (SELECT 1 FROM provider_credentials c
                             WHERE c.provider_id = providers.id AND c.revoked_at IS NULL
                               AND c.refused_at IS NULL AND c.held_at IS NULL
                               AND (c.organization_id IS NULL
                                    OR c.organization_id = providers.added_by_organization))",
    )
    .bind(adapter_key)
    .bind(LOGIN_MISSING_BUILD_FAILURE)
    .bind(kinds)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if paused > 0 {
        tracing::warn!(%task_id, adapter = %adapter_key, ?kinds,
            "the courier needs a login; its build waits for one");
    }
    Ok(())
}

/// A new courier's build pauses for a host outside its domain (Phase 6): one platform admin
/// approves or rejects it (`POST /v1/providers/{code}/hosts/approve`). The host must be a
/// public name with a registrable domain of its own, not shared hosting, a paste site or a
/// file-sharing host; one under the courier's domain or among its hosts needs no approval, so
/// such a report is an ordinary failed try. The build keeps `building`; the build loop skips it
/// until the host is decided.
async fn paused_for_host(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
    host: &str,
) -> Result<(), sqlx::Error> {
    let host = host.trim().to_ascii_lowercase();
    if !acceptable_outside_host(&host) {
        tracing::warn!(%task_id, adapter = %adapter_key, "the host the AI asked for is not acceptable");
        return Ok(());
    }
    let paused = sqlx::query(
        "UPDATE providers SET pending_host = $2, pending_host_source = 'agent',
                              build_started_at = now(), updated_at = now()
          -- A user's link waiting to be read never blocks the host the build needs: the AI's
          -- request takes the slot (the link is only ever a read-only hint).
          WHERE code = $1 AND status = 'building'
            AND (pending_host IS NULL OR pending_host_source = 'user_link')
            AND NOT ($2 = ANY(hosts)) AND NOT ($2 = ANY(doc_hosts))
            AND (domain IS NULL OR NOT ($2 = domain OR $2 LIKE '%.' || domain))",
    )
    .bind(adapter_key)
    .bind(&host)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if paused > 0 {
        tracing::warn!(%task_id, adapter = %adapter_key, %host,
            "the build waits for a platform admin to approve a host");
        sqlx::query(
            "SELECT raise_alert('needs_person', $1,
                                jsonb_build_object('reason', 'host_waiting', 'host', $2::text),
                                'host_waiting:' || $1 || ':' || $2)",
        )
        .bind(adapter_key)
        .bind(&host)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// A host outside a courier's domain that a platform admin may be asked to approve (Phase 6):
/// a public name (no address, no internal or punycode name), under a registrable domain that
/// is no public suffix or shared hosting, and no paste site or file-sharing host.
pub fn acceptable_outside_host(host: &str) -> bool {
    super::onboarding::public_host(host)
        && super::psl::registrable(host).is_some_and(|d| super::psl::acceptable_domain(&d))
        && !super::psl::paste_or_file_host(host)
}

/// What became of a report about a published task's pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reported {
    /// Recorded now.
    Recorded,
    /// No such published task (or it was told already): nothing to do.
    Unknown,
    /// The task's published commit is another one: the report is about some other pull
    /// request and is refused (bug fixes 3b; a second line behind the service's own check).
    WrongCommit,
}

/// Why a report about task `id` and `commit_sha` changed nothing: no such task, or one whose
/// published commit is another (then the refusal is audited).
async fn unrecorded(
    conn: &mut PgConnection,
    id: Uuid,
    commit_sha: &str,
    action: &'static str,
) -> Result<Reported, sqlx::Error> {
    let published: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT adapter_key, commit_sha FROM repair_tasks WHERE id = $1 AND status = 'published'",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((adapter_key, published_sha)) = published else {
        return Ok(Reported::Unknown);
    };
    if published_sha.as_deref() == Some(commit_sha) {
        return Ok(Reported::Unknown); // told already
    }
    audit(
        conn,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action,
            allowed: false,
            reason: Some("commit_mismatch"),
            details: Some(json!({ "task_id": id, "adapter_key": adapter_key,
                                  "published_commit": published_sha,
                                  "reported_commit": clip(commit_sha, 64) })),
            ..Audit::default()
        },
    )
    .await?;
    tracing::warn!(repair_task_id = %id, adapter = %adapter_key,
        "a report about a pull request whose commit is not the task's was refused");
    Ok(Reported::WrongCommit)
}

/// The published tasks whose pull request is not merged yet, with the commit each proposed and
/// when: the repair service asks GitHub about exactly these commits (bug fixes 3b), so a merge
/// or a close is never missed, however many other pull requests close meanwhile; one GitHub
/// links to no pull request for days is reported as never linked (bug fixes 6c).
pub async fn awaiting_review(
    pool: &PgPool,
) -> Result<Vec<(Uuid, String, String, Option<Timestamp>, String, bool)>, sqlx::Error> {
    sqlx::query_as(
        // Newest first: a task GitHub never links to a pull request (its branch deleted, say)
        // must not keep newer ones from being asked about. Only full commit ids can be asked.
        // The kind tells the service whose review notes to read (a new courier's, Phase 9).
        // A new task its person withdrew is wanted by nobody: the service closes its pull
        // request (a repair of an installed task is everybody's).
        "SELECT id, adapter_key, commit_sha, finished_at, kind,
                kind = 'new_task'
                AND EXISTS (SELECT 1 FROM task_requests q
                             WHERE q.id = task_request_id AND q.status = 'cancelled') AS withdrawn
           FROM repair_tasks
          WHERE status = 'published' AND merged_at IS NULL AND commit_sha ~ '^[0-9a-f]{40}$'
          ORDER BY finished_at DESC, id LIMIT 200",
    )
    .fetch_all(pool)
    .await
}

/// Whether `per_day` tasks were handed out in the last 24 hours. Claims are counted one at a
/// time (an advisory lock until the transaction ends), so two at once cannot both take the
/// last one. A task handed out again counts once, at its latest claim.
async fn day_used_up(conn: &mut PgConnection, per_day: u32) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('ai-task-claims', 0))")
        .execute(&mut *conn)
        .await?;
    let handed_out: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repair_tasks
          WHERE claimed_at > now() - interval '24 hours' AND kind = 'repair'",
    )
    .fetch_one(&mut *conn)
    .await?;
    if handed_out < i64::from(per_day) {
        return Ok(false);
    }
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repair_tasks WHERE kind = 'repair' AND (status = 'pending'
            OR (status = 'running' AND claimed_at < now() - make_interval(hours => $1)))",
    )
    .bind(CLAIM_TIMEOUT_HOURS)
    .fetch_one(&mut *conn)
    .await?;
    if waiting > 0 && !audited_today(conn, "repair.cap_reached", None).await? {
        tracing::warn!(
            handed_out,
            waiting,
            per_day,
            "the AI's tasks for the day are used up; the others wait (AI_TASKS_PER_DAY)"
        );
        audit(
            conn,
            Audit {
                actor_type: "engine",
                action: "repair.cap_reached",
                allowed: false,
                reason: Some("ai_tasks_per_day"),
                details: Some(json!({ "handed_out": handed_out, "waiting": waiting,
                                      "per_day": per_day })),
                ..Audit::default()
            },
        )
        .await?;
    }
    Ok(true)
}

/// Whether `action` was audited in the last 24 hours (for `adapter_key`, if given): a person
/// is told once a day, not at every claim or failure.
async fn audited_today(
    conn: &mut PgConnection,
    action: &str,
    adapter_key: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audit_log
                         WHERE occurred_at > now() - interval '24 hours' AND action = $1
                           AND ($2::text IS NULL OR details->>'adapter_key' = $2))",
    )
    .bind(action)
    .bind(adapter_key)
    .fetch_one(conn)
    .await
}

/// A pull request of a published task was merged (bug fixes 2, items 3 and 4): the fix is on
/// its way into service. Lookups held for a repair stay held until the fix is seen working
/// ([`verify`], Review_1 part 3a), at most `providers::VERIFY_WAIT_HOURS`; a courier still
/// being built fails if its adapter is not deployed within `onboarding::DEPLOY_WAIT_HOURS`. The report names the commit the
/// pull request proposed; only the task's own published commit counts (bug fixes 3b). Telling
/// it again is harmless (`Reported::Unknown`).
pub async fn merged(pool: &PgPool, id: Uuid, commit_sha: &str) -> Result<Reported, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let task: Option<(String, Option<String>)> = sqlx::query_as(
        "UPDATE repair_tasks SET merged_at = now(), updated_at = now()
          WHERE id = $1 AND status = 'published' AND merged_at IS NULL AND commit_sha = $2
         RETURNING adapter_key, commit_sha",
    )
    .bind(id)
    .bind(commit_sha)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((adapter_key, commit_sha)) = task else {
        let why = unrecorded(&mut tx, id, commit_sha, "repair.merged").await?;
        tx.commit().await?;
        return Ok(why);
    };
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "repair.merged",
            allowed: true,
            details: Some(json!({ "task_id": id, "adapter_key": adapter_key,
                                  "commit_sha": commit_sha })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    tracing::info!(repair_task_id = %id, adapter = %adapter_key,
        "the AI's pull request was merged");
    Ok(Reported::Recorded)
}

/// The shipments whose failures went into the repair of `adapter_key` `version` and whose
/// last lookup failed (or said "not found": a repair opens on that too) are looked up again
/// as soon as the fix is seen working, or given up on (bug fixes 8b, Review_1 part 3a; before,
/// they waited for their next poll, hours away, or for never on a courier that is not polled). Done by moving their next poll forward: polling then decides as always
/// (nobody subscribed any more, finished, given up: no lookup; the repair still holding: it
/// waits). A shipment busy at this moment is left alone: its own result schedules it.
pub(crate) async fn look_up_again(
    conn: &mut PgConnection,
    adapter_key: &str,
    version: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE shipments s
            SET next_poll_at = LEAST(COALESCE(s.next_poll_at, 'infinity'), now())
          WHERE s.id IN (
                SELECT f.id FROM shipments f
                 WHERE f.archived_at IS NULL AND f.terminal_at IS NULL
                   AND f.id IN (SELECT j.shipment_id FROM adapter_failure_samples a
                                  JOIN tracking_jobs j ON j.id = a.job_id
                                 WHERE a.adapter_key = $1 AND a.adapter_version = $2)
                   AND (SELECT l.outcome FROM tracking_jobs l WHERE l.shipment_id = f.id
                         ORDER BY l.id DESC LIMIT 1) IN ('FAILURE', 'NOT_FOUND')
                 ORDER BY f.id
                 FOR UPDATE SKIP LOCKED)",
    )
    .bind(adapter_key)
    .bind(version)
    .execute(conn)
    .await?
    .rows_affected())
}

/// A pull request of a published task was closed without being merged (S4): a person decided
/// against the AI's work. The task becomes 'failed' with the reason, and a courier still being
/// built from it stops waiting ('failed'; `admin retry-provider` starts again). Only a report
/// naming the task's own published commit counts, and never for a task reported merged (bug
/// fixes 3b). This is a second line: the service itself takes only pull requests from the
/// repository's own branches, so a stranger's pull request never reaches here.
pub async fn not_merged(
    pool: &PgPool,
    id: Uuid,
    commit_sha: &str,
    reason: &str,
) -> Result<Reported, sqlx::Error> {
    not_merged_with_review(pool, id, commit_sha, reason, None).await
}

/// [`not_merged`], with the notes a trusted reviewer left on the closed pull request (Phase 9,
/// 0b). A new courier closed for the first time is built once more from those notes, unseen by
/// its users (their stage does not change); a second close ends as before.
pub async fn not_merged_with_review(
    pool: &PgPool,
    id: Uuid,
    commit_sha: &str,
    reason: &str,
    review_notes: Option<&str>,
) -> Result<Reported, sqlx::Error> {
    let notes = review_notes.map(|n| clip(&crate::text::shown(n), MAX_REVIEW_NOTES));
    end_unmerged(
        pool,
        id,
        commit_sha,
        reason,
        "pull_request_closed",
        Some(notes),
    )
    .await
}

/// The most of a reviewer's notes kept for the rebuild (characters).
pub const MAX_REVIEW_NOTES: usize = 4000;

/// GitHub has linked no pull request, open or closed, to a published task's commit for days
/// (its branch deleted, the pull request never opened): nobody can review or merge it, and it
/// held its courier's lookups for good (bug fixes 6c). It ends like a closed one. A pull
/// request waiting for review, however long, is not this (owner's choice, bug fixes 2).
pub async fn never_linked(
    pool: &PgPool,
    id: Uuid,
    commit_sha: &str,
    reason: &str,
) -> Result<Reported, sqlx::Error> {
    end_unmerged(pool, id, commit_sha, reason, "pull_request_not_found", None).await
}

async fn end_unmerged(
    pool: &PgPool,
    id: Uuid,
    commit_sha: &str,
    reason: &str,
    audit_reason: &'static str,
    // Some: a pull request a person closed (with their notes, perhaps none), which may be
    // rebuilt once; None: no pull request was ever found, nothing to rebuild from.
    review: Option<Option<String>>,
) -> Result<Reported, sqlx::Error> {
    let reason = clip(reason, 2000);
    let mut tx = pool.begin().await?;
    let task: Option<(String, String, Option<String>)> = sqlx::query_as(
        // finished_at = now(): the pause before another repair of this adapter
        // (RETRY_AFTER_HOURS) counts from the person's decision, not from the publication.
        "UPDATE repair_tasks SET status = 'failed', failure_reason = $2, finished_at = now(),
                                 updated_at = now()
          WHERE id = $1 AND status = 'published' AND merged_at IS NULL AND commit_sha = $3
         RETURNING adapter_key, kind, commit_sha",
    )
    .bind(id)
    .bind(&reason)
    .bind(commit_sha)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((adapter_key, kind, commit_sha)) = task else {
        let why = unrecorded(&mut tx, id, commit_sha, "repair.not_merged").await?;
        tx.commit().await?;
        return Ok(why);
    };
    let mut rebuilt = false;
    if kind == "new_task" {
        let notes = review.as_ref().and_then(|notes| notes.as_deref());
        super::task_requests::turned_down(&mut tx, id, notes).await?;
    }
    if kind == "new_provider" {
        if let Some(notes) = &review {
            rebuilt = sqlx::query(
                "UPDATE providers p SET review_rebuilds = 1, review_notes = $2,
                                        build_started_at = now(), build_failure = NULL,
                                        updated_at = now()
                  WHERE p.code = $1 AND p.status = 'building' AND p.review_rebuilds = 0
                    AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)",
            )
            .bind(&adapter_key)
            .bind(notes.as_deref().filter(|n| !n.trim().is_empty()))
            .execute(&mut *tx)
            .await?
            .rows_affected()
                > 0;
        }
        if !rebuilt {
            stop_building(&mut tx, &adapter_key, &reason).await?;
        }
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "repair.not_merged",
            allowed: false,
            reason: Some(audit_reason),
            details: Some(
                json!({ "task_id": id, "adapter_key": adapter_key, "commit_sha": commit_sha }),
            ),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    tracing::warn!(repair_task_id = %id, adapter = %adapter_key, reason = audit_reason, "the AI's pull request ended without being merged");
    if rebuilt {
        tracing::info!(adapter = %adapter_key, "the closed pull request is built once more from its review");
        if let Err(error) = super::onboarding::open_build_tasks(pool).await {
            tracing::error!(%error, adapter = %adapter_key, "the rebuild is asked for later");
        }
    }
    Ok(Reported::Recorded)
}

/// The agent reported that the courier refuses the login it was given for task `id`: that
/// login (the one its `credential.agent_use` audit names) is marked refused, and a courier
/// being built stops as 'failed' with `waiting_for_login` until a new login is stored
/// (`credentials::set_credential_for` starts the build again).
async fn login_refused_by_courier(
    conn: &mut PgConnection,
    id: Uuid,
    adapter_key: &str,
    kind: &str,
) -> Result<(), sqlx::Error> {
    let used: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT l.credential_id, l.provider_id FROM audit_log l
          WHERE l.action = 'credential.agent_use' AND l.outcome = 'allowed'
            AND l.details->>'repair_task_id' = $1::text AND l.credential_id IS NOT NULL
          ORDER BY l.occurred_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((credential_id, provider_id)) = used else {
        // The agent had no login: nothing to mark. A build without a login it needs is the
        // case of `blocked_reason`, not of a refused login.
        tracing::warn!(task_id = %id, "the agent reported a refused login, but it used none");
        return Ok(());
    };
    let marked = sqlx::query(
        "UPDATE provider_credentials SET refused_at = now(),
                refused_reason = 'refused while the AI was building or repairing the adapter'
          WHERE id = $1 AND revoked_at IS NULL AND refused_at IS NULL AND held_at IS NULL",
    )
    .bind(credential_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if marked > 0 {
        audit(
            &mut *conn,
            Audit {
                actor_type: "engine",
                action: "credential.refused",
                allowed: true,
                provider_id,
                credential_id: Some(credential_id),
                details: Some(json!({ "repair_task_id": id })),
                ..Audit::default()
            },
        )
        .await?;
    }
    if kind == "new_provider" {
        sqlx::query(
            "UPDATE providers SET status = 'failed', waiting_for_login = true, build_failure = $2,
                                  updated_at = now()
              WHERE code = $1 AND status = 'building'",
        )
        .bind(adapter_key)
        .bind(LOGIN_REFUSED_BUILD_FAILURE)
        .execute(&mut *conn)
        .await?;
    }
    tracing::warn!(task_id = %id, adapter = %adapter_key, %credential_id,
        "the courier refused the login the AI was given; waiting for a new login");
    Ok(())
}

/// Whether the courier showed this job's shipment before (it has events), and the shipment is
/// still current: not finished, with news in the last `FOUND_BEFORE_DAYS` days.
async fn found_before(conn: &mut PgConnection, job_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
                         WHERE j.id = $1 AND s.terminal_at IS NULL
                           AND s.last_event_at > now() - make_interval(days => $2)
                           -- Shown by the courier, not recorded by a user (Phase 7.2).
                           AND EXISTS (SELECT 1 FROM tracking_events e
                                        WHERE e.shipment_id = s.id AND e.source = 'courier'
                               AND e.withdrawn_at IS NULL))",
    )
    .bind(job_id)
    .bind(FOUND_BEFORE_DAYS)
    .fetch_one(conn)
    .await
}

/// The class as it is written in messages, e.g. `SCHEMA_DRIFT`.
fn class_name(class: ErrorClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// What an operator says about a provider that has no adapter yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewProvider {
    pub code: String,
    pub name: String,
    /// `api` or `scrape` if known; `None`: the AI finds out (Phase 13).
    #[serde(default)]
    pub method: Option<String>,
    /// The only hosts the new adapter may contact.
    pub hosts: Vec<String>,
    pub needs_credential: bool,
    /// How the provider is tracked, in the operator's words.
    pub notes: String,
    /// An example answer of the provider, if the operator has one.
    pub sample: Option<String>,
    /// Where it is tracked (tracking page or API address), if known.
    #[serde(default)]
    pub tracking_url: Option<String>,
    /// A login is stored for it: the AI may log in while it works (see the internal API).
    #[serde(default)]
    pub login: bool,
    /// The registrable domain of its approved site (Phase 4): the AI may reach any host under
    /// it, written literally in the code, for requests without secrets. None: exact hosts.
    #[serde(default)]
    pub domain: Option<String>,
    /// The site was approved automatically: the build tries a made-up tracking number too,
    /// and the site goes back to a person if it answers it with data.
    #[serde(default)]
    pub verify_site: bool,
    /// The site was set by the operator (a row in the database) or a platform admin, never
    /// found by a search (2026-12-09): the trial's own result for a waiting user's number is
    /// sent to that user at once, as a proven site's is. An organization's own address
    /// (`adder`) is not trusted for this.
    #[serde(default)]
    pub site_trusted: bool,
    /// none, optional or required (Phase 6): required means the build has no login it may
    /// use and none was asked for yet; the service then stops at once.
    #[serde(default)]
    pub credential_mode: Option<String>,
    /// Hosts outside the domain a platform admin approved for reading only (Phase 6).
    #[serde(default)]
    pub doc_hosts: Vec<String>,
    /// A link with a hidden part exists (an admin's tracking address's query, or a
    /// requester's link): the service fetches it over `/repair-tasks/{id}/link`.
    #[serde(default)]
    pub has_link: bool,
    /// Phase 9 (0b): the owner closed the earlier pull request with these review notes
    /// (trusted reviewers only, scrubbed); the one rebuild follows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_notes: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("a task for this adapter is already waiting or running")]
    AlreadyOpen,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// The shared modules beside the adapters' packages (workers/adapters/*.py): a
/// courier with one of these codes would get a package of that name, which Python takes before
/// the module, so every adapter would load the AI's code in its place (5a).
pub(crate) const RESERVED_CODES: [&str; 2] = ["india", "tables"];

pub(crate) fn valid_code(code: &str) -> bool {
    let mut chars = code.chars();
    !RESERVED_CODES.contains(&code)
        && code.len() <= 30
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

pub(crate) fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// Opens a task; `actor_type` says who asked (an admin, or the Engine by itself). A repair's
/// adapter version is written with it (bug fixes 4c3: written after, a claim in between got
/// a task without one).
pub(crate) async fn open_as(
    pool: &PgPool,
    kind: &str,
    adapter_key: &str,
    adapter_version: Option<&str>,
    request: Value,
    actor_type: &str,
) -> Result<Uuid, RequestError> {
    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, request, task_request_id)
         VALUES ($1, $2, $3, $4, $5,
                 (SELECT q.id FROM task_requests q JOIN providers tp ON tp.code = q.code
                   WHERE $2 = 'repair' AND q.code = $3 AND q.status = 'ready' AND tp.kind = 'task'))
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(kind)
    .bind(adapter_key)
    .bind(adapter_version)
    .bind(&request)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(RequestError::AlreadyOpen);
    }
    audit(
        &mut tx,
        Audit {
            actor_type,
            action: "repair.requested",
            allowed: true,
            details: Some(json!({ "task_id": id, "adapter_key": adapter_key, "kind": kind })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Asks for an adapter for a provider the system does not know yet. Its name and hosts get
/// the checks a courier added through the API gets (bug fixes 4c3).
pub async fn request_new_provider(pool: &PgPool, spec: &NewProvider) -> Result<Uuid, RequestError> {
    if !valid_code(&spec.code) {
        return Err(RequestError::Invalid(
            "code: 1-30 lowercase letters and digits, starting with a letter",
        ));
    }
    if !super::onboarding::valid_name(&spec.name) {
        return Err(RequestError::Invalid(
            "name: 1-100 characters, without quotes, backslashes or line breaks",
        ));
    }
    if spec
        .method
        .as_deref()
        .is_some_and(|m| !matches!(m, "api" | "scrape" | "browser"))
    {
        return Err(RequestError::Invalid(
            "method: leave it out (the AI finds out), or api, scrape or browser",
        ));
    }
    if spec.hosts.is_empty()
        || spec.hosts.len() > 5
        || !spec.hosts.iter().all(|h| super::onboarding::public_host(h))
    {
        return Err(RequestError::Invalid(
            "hosts: one to five host names such as api.example.com (no scheme, no path)",
        ));
    }
    // Characters, as the messages say (audit L7).
    if spec.notes.trim().is_empty() || spec.notes.chars().count() > MAX_NOTES {
        return Err(RequestError::Invalid(
            "notes: say how the provider is tracked (at most 4000 characters)",
        ));
    }
    if spec
        .sample
        .as_ref()
        .is_some_and(|s| s.chars().count() > MAX_SAMPLE)
    {
        return Err(RequestError::Invalid("sample: at most 100000 characters"));
    }
    // A domain opens every host under it: only the first host's own registrable domain, and
    // never a public suffix or shared hosting. A further host may lie outside it (an API host
    // a platform admin approved, Phase 6): it stays one exact host.
    if let Some(domain) = &spec.domain
        && (!super::psl::acceptable_domain(domain)
            || super::psl::registrable(&spec.hosts[0]).as_deref() != Some(domain.as_str()))
    {
        return Err(RequestError::Invalid(
            "domain: the registrable domain of the first host, not a public suffix or shared hosting",
        ));
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM adapters WHERE key = $1)
             OR EXISTS (SELECT 1 FROM providers WHERE code = $1)",
    )
    .bind(&spec.code)
    .fetch_one(pool)
    .await?;
    if exists {
        return Err(RequestError::Invalid(
            "a provider or adapter with this code already exists",
        ));
    }
    open_as(pool, "new_provider", &spec.code, None, json!(spec), "admin").await
}

/// Asks for a repair of an existing adapter without waiting for the failure threshold.
/// There must be at least one stored answer the adapter could not read.
pub async fn request_repair(pool: &PgPool, adapter_key: &str) -> Result<Uuid, RequestError> {
    let version: Option<String> = sqlx::query_scalar(
        "SELECT adapter_version FROM adapter_failure_samples WHERE adapter_key = $1
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(adapter_key)
    .fetch_optional(pool)
    .await?;
    let Some(version) = version else {
        return Err(RequestError::Invalid(
            "no unreadable answer is stored for this adapter, so there is nothing to repair from",
        ));
    };
    let mut conn = pool.acquire().await?;
    let is_task: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM providers WHERE code = $1 AND kind = 'task')",
    )
    .bind(adapter_key)
    .fetch_one(&mut *conn)
    .await?;
    if is_task && !repairable(&mut conn, adapter_key).await? {
        return Err(RequestError::Invalid(
            "there is no example to try a repair of this task with: it was written by people, or \
             who asked for it withdrew the request",
        ));
    }
    drop(conn);
    open_as(
        pool,
        "repair",
        adapter_key,
        Some(&version),
        json!({}),
        "admin",
    )
    .await
}

/// A commit id the repair service can ask GitHub about: the full 40 hexadecimal characters
/// `git rev-parse` gives. A shortened one was stored and never asked about, so the courier
/// stayed paused, or its build waiting, for good (bug fixes 4c3).
pub fn full_commit_id(commit_sha: &str) -> bool {
    commit_sha.len() == 40
        && commit_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What `fail_by_admin` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedByAdmin {
    /// The task was waiting, running or in review, and is failed now.
    Failed { adapter_key: String, was: String },
    /// No such task.
    Unknown,
    /// The task had ended already (or its fix was merged): nothing changed.
    Ended { status: String },
}

/// An administrator ends a task by hand (bug fixes 4c3): one the service will not finish, or a
/// pull request nobody will review. Its courier is no longer held for the repair; a courier
/// still being built from it fails like one whose pull request was closed. A repair service
/// still working on it is refused when it reports.
pub async fn fail_by_admin(
    pool: &PgPool,
    id: Uuid,
    reason: &str,
) -> Result<FailedByAdmin, sqlx::Error> {
    let reason = clip(&format!("failed by an administrator: {reason}"), 2000);
    let mut tx = pool.begin().await?;
    let current: Option<(String, String, String, bool)> = sqlx::query_as(
        "SELECT status, kind, adapter_key, merged_at IS NOT NULL FROM repair_tasks
          WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, kind, adapter_key, merged)) = current else {
        return Ok(FailedByAdmin::Unknown);
    };
    if !matches!(status.as_str(), "pending" | "running" | "published") || merged {
        return Ok(FailedByAdmin::Ended { status });
    }
    sqlx::query(
        "UPDATE repair_tasks SET status = 'failed', failure_reason = $2, finished_at = now(),
                                 updated_at = now(), claim_token = NULL
          WHERE id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    if kind == "new_provider" {
        stop_building(&mut tx, &adapter_key, &reason).await?;
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            action: "repair.failed_by_admin",
            allowed: true,
            details: Some(json!({ "task_id": id, "adapter_key": adapter_key, "was": status })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    tracing::warn!(repair_task_id = %id, adapter = %adapter_key, was = %status, "repair task failed by an administrator");
    Ok(FailedByAdmin::Failed {
        adapter_key,
        was: status,
    })
}

/// A courier still being built from a task that ended without a merge stops waiting:
/// 'failed', with `admin retry-provider` to start again.
async fn stop_building(
    conn: &mut PgConnection,
    adapter_key: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE providers p SET status = 'failed', build_failure = $2, updated_at = now()
          WHERE p.code = $1 AND p.status = 'building'
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)",
    )
    .bind(adapter_key)
    .bind(clip(
        &format!("{reason}. `admin retry-provider {adapter_key}` builds it again."),
        2000,
    ))
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct TaskRow {
    pub id: Uuid,
    pub kind: String,
    pub adapter_key: String,
    pub adapter_version: Option<String>,
    pub status: String,
    pub attempts: i32,
    pub commit_sha: Option<String>,
    pub summary: Option<String>,
    pub failure_reason: Option<String>,
    pub dry_run: bool,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// Why a waiting task is not handed out: a day's tokens are used up (Review_1 part 3b).
    pub held_reason: Option<String>,
    /// A merged repair: whether its fix was seen working (Review_1 part 3a).
    pub merged: bool,
    pub verification: Option<String>,
}

impl TaskRow {
    /// The status shown to a person: a dry run is not a failed repair (audit M16); a task
    /// held by a token cap, or a merged fix and whether it was seen working, says so.
    pub fn shown_status(&self) -> String {
        if self.dry_run {
            return "dry run".into();
        }
        match (self.status.as_str(), self.held_reason.as_deref()) {
            ("pending", Some("platform_tokens")) => {
                return "waiting: platform tokens used up".into();
            }
            ("pending", Some(_)) => return "waiting: organization tokens used up".into(),
            _ => {}
        }
        if self.kind == "repair" && self.merged {
            return match self.verification.as_deref() {
                Some("passed") => "merged, works".into(),
                Some("failed") => "merged, did not help".into(),
                Some(_) => "merged, never seen working".into(),
                None => "merged, being checked".into(),
            };
        }
        self.status.clone()
    }
}

/// The most recent tasks, newest first.
pub async fn list(pool: &PgPool, limit: i64) -> Result<Vec<TaskRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, kind, adapter_key, adapter_version, status, attempts, commit_sha, summary,
                failure_reason, dry_run, created_at, finished_at, held_reason,
                merged_at IS NOT NULL AS merged, verification
           FROM repair_tasks ORDER BY created_at DESC, id DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// An early first result (2026-12-09): the scans the AI service read for a requester's number
/// while it explored a new courier's site, from the site's own hosts, before the adapter is
/// written and its site proven. Shown at once, but only to the party that asked: the
/// organization (or the user of none) of each active request on the shipment, as an update
/// recorded by hand is. Never on a shipment that has the courier's or the build's own events
/// already; nothing else is touched (no shipment details, no status, no proof: the site is not
/// proven by it). Removed when the proof fails ([`finish`]) and replaced by the build's own
/// result.
async fn early_result(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: Uuid,
    code: &str,
    shipments: &[(Uuid, Uuid)],
    events: &[crate::messaging::contracts::ProviderEvent],
) -> Result<FirstResult, sqlx::Error> {
    let mut stored = 0;
    let mut used = 0;
    for (shipment_id, provider_id) in shipments {
        let parties: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT DISTINCT u.organization_id,
                    CASE WHEN u.organization_id IS NULL THEN u.id END
               FROM tracking_requests r JOIN users u ON u.id = r.user_id
               JOIN shipments s ON s.id = r.shipment_id
              WHERE r.shipment_id = $1 AND r.status = 'active'
                AND s.last_event_at IS NULL AND s.first_result_at IS NULL",
        )
        .bind(shipment_id)
        .fetch_all(&mut *tx)
        .await?;
        if !parties.is_empty() {
            used += 1;
        }
        for (organization, user) in parties {
            stored += super::events::store_early_events(
                &mut tx,
                *shipment_id,
                *provider_id,
                organization,
                user,
                events,
            )
            .await?;
        }
    }
    if used == 0 {
        // Every shipment shows the courier's or the build's own events already.
        return Ok(FirstResult::Unknown);
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "shipment.early_result",
            allowed: true,
            details: Some(json!({
                "task_id": task_id, "adapter_key": code,
                "shipment_ids": shipments.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                "new_events": stored,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(FirstResult::Stored {
        shipments: used,
        events: stored,
    })
}

/// What became of a build's first result (Phase 9, 0b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstResult {
    /// Stored for this many shipments, with this many new events in all.
    Stored { shipments: usize, events: u64 },
    /// No running new-courier task with this claim, or no waiting shipment of its courier with
    /// this number that the build may have looked up.
    Unknown,
    /// The body broke the contract's rules for a result.
    Invalid(String),
}

/// The events of a first result must be text a terminal may show: no control character (but
/// a line break or a tab in a description) and no direction mark. Checked on every string the
/// result carries, at any depth.
pub(crate) fn shows_safely(value: &Value) -> bool {
    match value {
        Value::String(text) => text
            .chars()
            .all(|c| matches!(c, '\n' | '\t') || !crate::text::unsafe_to_show(c)),
        Value::Array(items) => items.iter().all(shows_safely),
        Value::Object(map) => map.values().all(shows_safely),
        _ => true,
    }
}

/// The trial of a new courier's build read the requester's own number: its events are shown
/// to the user at once, before the pull request is reviewed (Phase 9, 0b; P6). Only for the
/// running new-courier task held by `claim_token`, only for a waiting shipment of its courier
/// with this number that the build may have looked up (shared, or of the login's owner), and
/// checked exactly like a worker's result. The events are stored as the courier's, marked as
/// the build's (`origin = 'build_trial'`); the deployed adapter later finds them again under
/// the same key. No lookup is scheduled: automatic refreshes start once the reviewed adapter
/// runs.
pub async fn first_result(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    body: &Value,
) -> Result<FirstResult, sqlx::Error> {
    use crate::messaging::contracts::{ProviderEvent, has_nul, validate as checks};
    let invalid = |why: &str| Ok(FirstResult::Invalid(why.to_string()));
    let Some(fields) = body.as_object() else {
        return invalid("the body must be an object");
    };
    if fields.keys().any(|k| {
        !matches!(
            k.as_str(),
            "tracking_number" | "events" | "shipment" | "early"
        )
    }) {
        return invalid("only tracking_number, events, shipment and early");
    }
    let early = match body.get("early") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(early)) => *early,
        Some(_) => return invalid("early: true or false"),
    };
    let Some(number) = body
        .get("tracking_number")
        .and_then(Value::as_str)
        .filter(|n| checks::is_tracking_number(n))
    else {
        return invalid("tracking_number: a tracking number");
    };
    let events_value = body.get("events").cloned().unwrap_or(Value::Null);
    if let Err(error) = checks::events(&events_value, "payload") {
        return invalid(&error.to_string());
    }
    let shipment = body.get("shipment").filter(|s| !s.is_null());
    if let Some(shipment) = shipment
        && let Err(error) = checks::shipment(shipment)
    {
        return invalid(&error.to_string());
    }
    if has_nul(body) || !shows_safely(body) {
        return invalid("a control character or a direction mark in the result");
    }
    let Ok(events) = serde_json::from_value::<Vec<ProviderEvent>>(events_value) else {
        return invalid("events: as a worker's result has them");
    };
    if events.is_empty() {
        return invalid("events: at least one");
    }
    let mut tx = pool.begin().await?;
    let task: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT adapter_key, login_scope FROM repair_tasks
          WHERE id = $1 AND kind = 'new_provider' AND status = 'running' AND claim_token = $2
          FOR SHARE",
    )
    .bind(task_id)
    .bind(claim_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((code, scope)) = task else {
        return Ok(FirstResult::Unknown);
    };
    let shipments: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, s.provider_id FROM shipments s JOIN providers p ON p.id = s.provider_id
          WHERE p.code = $1 AND s.tracking_number = $2 AND s.archived_at IS NULL
            -- Read with an organization's own login: only that organization's shipments. A
            -- shared shipment gets only what the platform's login (or none) read (review of
            -- Phase 9: another organization's account must not fill a shared shipment).
            AND s.access_scope = CASE WHEN $3 IN ('public', 'none') THEN 'public' ELSE $3 END
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)
            -- Never from an address an organization typed in itself (2026-12-09): only a
            -- site the operator, a platform admin or the system's proof stands behind.
            AND p.site_approved_by IS DISTINCT FROM 'adder'
            AND EXISTS (SELECT 1 FROM tracking_requests r
                         WHERE r.shipment_id = s.id AND r.status = 'active')
          ORDER BY s.id FOR UPDATE OF s",
    )
    .bind(&code)
    .bind(number)
    .bind(scope.as_deref().unwrap_or("none"))
    .fetch_all(&mut *tx)
    .await?;
    if shipments.is_empty() {
        return Ok(FirstResult::Unknown);
    }
    if early {
        return early_result(tx, task_id, &code, &shipments, &events).await;
    }
    let mut stored = 0;
    for (shipment_id, provider_id) in &shipments {
        stored += super::events::store_courier_events(
            &mut tx,
            *shipment_id,
            *provider_id,
            None,
            &events,
            super::events::EventOrigin::BuildTrial,
        )
        .await?
        .new;
        if let Some(details) = shipment.filter(|d| d.is_object()) {
            super::events::store_details(&mut tx, *shipment_id, details).await?;
        }
        // The build's own result replaces an early one (2026-12-09).
        sqlx::query("DELETE FROM tracking_events WHERE shipment_id = $1 AND source = 'early'")
            .bind(shipment_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE shipments SET first_result_at = COALESCE(first_result_at, now()),
                                  not_found_checks = 0, number_not_found_at = NULL
              WHERE id = $1",
        )
        .bind(shipment_id)
        .execute(&mut *tx)
        .await?;
        super::events::recompute_shipment_status(&mut tx, *shipment_id).await?;
    }
    // The service sends a first result only from a trial that proved the chosen site (the
    // requester's number gave events, the made-up one was not found first and last): the site
    // is proven now, not only when the pull request is reported (Phase 10, R2). A task claimed
    // again after its pull request was opened reports that pull request without a trial, and
    // the proof would otherwise be lost.
    super::discovery::proven(&mut tx, task_id, &code).await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "worker",
            actor_id: Some("ai-repair".into()),
            action: "shipment.first_result",
            allowed: true,
            details: Some(json!({
                "task_id": task_id, "adapter_key": code,
                "shipment_ids": shipments.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                "new_events": stored,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(FirstResult::Stored {
        shipments: shipments.len(),
        events: stored,
    })
}
