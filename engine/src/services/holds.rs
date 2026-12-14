//! DAF Phase 5 (M10): the operator's hold before a result is shown (09 §9).
//!
//! A platform admin arms a hold on one job ([`arm`]): the plan is bound to that launch (the
//! job id), never to "the next matching run". When the job's worker reports a result that
//! would be shown (found or not found), [`intercept`] keeps the message instead of applying
//! it: the hold row turns `held` with a nonce and a deadline, and the job's state turns
//! `held:<point>` (its status stays as it was). The admin then decides ([`decide`]):
//!
//! - `continue`: the kept result is applied as if it had just arrived, and shown;
//! - `abort`: nothing is shown; the job ends `held_aborted`, closed, with no wake;
//! - no decision before the deadline ([`sweep`]): the same, as `held_timeout`; a fresh
//!   decision is needed to show anything (the next lookup).
//!
//! A decision names the hold's nonce: it binds the decision to this hold. A decision made
//! again returns the outcome recorded the first time (`{action, ended, final_state}`). Every
//! step is in the audit log (the broker's ledger).

use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::close_attempt::RetryPolicy;
use super::credentials::{Audit, audit};
use crate::timestamp::Timestamp;

/// Why an arm or a decision was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum HoldError {
    /// No such job.
    UnknownJob,
    /// The task declares no hold point, or the job is past the point (ended, held).
    NotHoldable,
    /// The job already has a plan.
    AlreadyArmed,
    /// More than the hold point's maximum.
    TooLong { max_ms: u64 },
    /// No hold of this job, or not held yet (the result has not come).
    NotHeld,
    /// The nonce is not this hold's.
    WrongNonce,
}

/// The hold point of the courier lookup and its limits, from `task.json`.
fn hold_point() -> Option<(String, u64, u64)> {
    let m = crate::task::courier::load().ok()?;
    let point = m.stages.get("lookup")?.hold_point.clone()?;
    let h = m.hold_points.get(&point)?;
    Some((
        point,
        h.default_hold_ms.unwrap_or(h.max_hold_ms),
        h.max_hold_ms,
    ))
}

/// What an armed plan looks like.
#[derive(Debug, Serialize)]
pub struct Armed {
    pub job_id: Uuid,
    pub hold_point: String,
    pub hold_ms: u64,
}

/// Arms a hold on `job_id` for `actor` (a platform admin: the API checks). `hold_ms`: how long
/// the result may wait for a decision (default: the hold point's). A refused plan writes
/// nothing.
pub async fn arm(
    pool: &PgPool,
    actor: Uuid,
    job_id: Uuid,
    hold_ms: Option<u64>,
) -> Result<Result<Armed, HoldError>, sqlx::Error> {
    let Some((point, default_ms, max_ms)) = hold_point() else {
        return Ok(Err(HoldError::NotHoldable));
    };
    let hold_ms = hold_ms.unwrap_or(default_ms);
    if hold_ms > max_ms || hold_ms < 1000 {
        return Ok(Err(HoldError::TooLong { max_ms }));
    }
    let mut tx = pool.begin().await?;
    let job: Option<(String, String)> = sqlx::query_as(
        "SELECT status::text, run_state FROM tracking_jobs WHERE id = $1 FOR UPDATE",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, run_state)) = job else {
        return Ok(Err(HoldError::UnknownJob));
    };
    // Only a launch that has not reported its result yet.
    if !matches!(
        status.as_str(),
        "PENDING"
            | "QUEUED"
            | "PROCESSING"
            | "WAITING_FOR_OTP"
            | "WAITING_FOR_CAPTCHA"
            | "RETRYING"
    ) || run_state.starts_with("held")
    {
        return Ok(Err(HoldError::NotHoldable));
    }
    // A plan disarmed earlier (its attempt failed before the result) may be armed again.
    let inserted = sqlx::query(
        "INSERT INTO daf_holds (job_id, hold_point, hold_ms, armed_by) VALUES ($1, $2, $3, $4)
         ON CONFLICT (job_id) DO UPDATE
            SET hold_point = EXCLUDED.hold_point, hold_ms = EXCLUDED.hold_ms,
                armed_by = EXCLUDED.armed_by, armed_at = clock_timestamp(), state = 'armed',
                nonce = NULL, held_at = NULL, deadline_at = NULL, result = NULL,
                decided_by = NULL, decided_at = NULL
          WHERE daf_holds.state = 'disarmed'",
    )
    .bind(job_id)
    .bind(&point)
    .bind(hold_ms as i32)
    .bind(actor)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(Err(HoldError::AlreadyArmed));
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: Some(actor.to_string()),
            action: "hold.armed",
            job_id: Some(job_id),
            details: Some(json!({ "hold_point": point, "hold_ms": hold_ms })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(Armed {
        job_id,
        hold_point: point,
        hold_ms,
    }))
}

/// What [`intercept`] decided about a result message.
#[derive(Debug, PartialEq, Eq)]
pub enum Intercepted {
    /// No hold applies: handle the message as usual.
    Pass,
    /// The result is kept for the operator's decision.
    Held,
    /// The job's result is already kept: this one is ignored.
    AlreadyHeld,
}

/// Called for a worker's result of `job_id`/`attempt` that would be shown (`shows`), before it
/// is applied, inside the caller's transaction. Keeps it when the job has an armed plan and
/// the result is the current attempt's of a running job.
pub async fn intercept(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
    shows: bool,
    body: &[u8],
) -> Result<Intercepted, sqlx::Error> {
    let hold: Option<(String, String, i32)> = sqlx::query_as(
        "SELECT state, hold_point, hold_ms FROM daf_holds WHERE job_id = $1 FOR UPDATE",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, point, hold_ms)) = hold else {
        return Ok(Intercepted::Pass);
    };
    match state.as_str() {
        // The kept result stands; a redelivery or a late result of the job is not applied.
        "held" => return Ok(Intercepted::AlreadyHeld),
        "armed" if shows => {}
        _ => return Ok(Intercepted::Pass),
    }
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tracking_jobs
                         WHERE id = $1 AND attempt = $2 AND status IN ('QUEUED', 'PROCESSING'))",
    )
    .bind(job_id)
    .bind(attempt)
    .fetch_one(&mut *conn)
    .await?;
    if !current {
        return Ok(Intercepted::Pass);
    }
    sqlx::query(
        "UPDATE daf_holds SET state = 'held', nonce = gen_random_uuid(),
                held_at = clock_timestamp(),
                deadline_at = clock_timestamp() + $2 * interval '1 millisecond', result = $3
          WHERE job_id = $1",
    )
    .bind(job_id)
    .bind(hold_ms)
    .bind(body)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE tracking_jobs SET run_state = $2 WHERE id = $1")
        .bind(job_id)
        .bind(format!("held:{point}"))
        .execute(&mut *conn)
        .await?;
    audit(
        conn,
        Audit {
            action: "hold.started",
            job_id: Some(job_id),
            details: Some(json!({ "hold_point": point, "hold_ms": hold_ms })),
            ..Audit::default()
        },
    )
    .await?;
    tracing::info!(%job_id, %point, "a result is held for the operator");
    Ok(Intercepted::Held)
}

/// The operator's decision on a held result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Continue,
    Abort,
}

/// The outcome of a decision: what was decided, whether the hold has ended, and the job's
/// state now.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Outcome {
    pub action: String,
    pub ended: bool,
    pub final_state: String,
}

/// Ends the held job without showing its result (`state`: `aborted` or `timeout`).
async fn end_undelivered(
    conn: &mut PgConnection,
    job_id: Uuid,
    state: &str,
    actor: Option<Uuid>,
    why: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE daf_holds SET state = $2, decided_by = $3, decided_at = clock_timestamp(),
                result = NULL
          WHERE job_id = $1",
    )
    .bind(job_id)
    .bind(state)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    if state == "timeout" {
        // 09 §3.3 (DAF Phase 9): a hold that ran out undelivered is told to the operator.
        super::handoffs::attention(conn, "hold_timeout", job_id, json!({})).await?;
    }
    let message = why.unwrap_or(if state == "aborted" {
        "the operator stopped the lookup before its result was shown"
    } else {
        "the operator's hold ran out; the result was not shown"
    });
    sqlx::query(
        "UPDATE job_attempts a SET closed_at = clock_timestamp(), closed_by = 'engine'
           FROM tracking_jobs j
          WHERE j.id = $1 AND a.job_id = j.id AND a.attempt = j.attempt AND a.closed_at IS NULL",
    )
    .bind(job_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE tracking_jobs SET status = 'CANCELLED', completed_at = clock_timestamp(),
                last_error_message = $2
          WHERE id = $1",
    )
    .bind(job_id)
    .bind(message)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn run_state(pool: &PgPool, job_id: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT run_state FROM tracking_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
}

/// Applies a kept result whose hold was continued; clears it once applied. A kept message the
/// result handler did not close the job with (it refused it, say) ends the job unshown, so a
/// continued hold never leaves the job held for good (review of Phase 5).
async fn apply(pool: &PgPool, job_id: Uuid, policy: RetryPolicy) -> Result<(), sqlx::Error> {
    let body: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT result FROM daf_holds WHERE job_id = $1 AND state = 'continued'",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    if let Some(body) = body {
        let handled =
            super::events::handle_event(pool, &body, super::events::Sender::Engine, policy).await?;
        tracing::info!(%job_id, ?handled, "a held result was applied");
        sqlx::query("UPDATE daf_holds SET result = NULL WHERE job_id = $1 AND state = 'continued'")
            .bind(job_id)
            .execute(pool)
            .await?;
    }
    let mut tx = pool.begin().await?;
    // The hold row first, as everywhere else (then the job).
    let stuck: Option<Uuid> = sqlx::query_scalar(
        "SELECT h.job_id FROM daf_holds h JOIN tracking_jobs j ON j.id = h.job_id
          WHERE h.job_id = $1 AND h.state = 'continued' AND h.result IS NULL
            AND j.run_state LIKE 'held:%'
          FOR UPDATE OF h",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    if stuck.is_some() {
        tracing::warn!(%job_id, "a continued result could not be applied; the job ends unshown");
        end_undelivered(
            &mut tx,
            job_id,
            "aborted",
            None,
            Some("the held result could not be applied; it was not shown"),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The operator's decision on `job_id`'s held result. A decision made again returns the
/// outcome recorded the first time.
pub async fn decide(
    pool: &PgPool,
    actor: Uuid,
    job_id: Uuid,
    nonce: Uuid,
    action: Action,
    policy: RetryPolicy,
) -> Result<Result<Outcome, HoldError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let hold: Option<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT state, nonce FROM daf_holds WHERE job_id = $1 FOR UPDATE")
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((state, held_nonce)) = hold else {
        return Ok(Err(HoldError::NotHeld));
    };
    if held_nonce.is_some() && held_nonce != Some(nonce) {
        return Ok(Err(HoldError::WrongNonce));
    }
    let recorded = |state: &str| match state {
        "continued" => Some("continue"),
        "aborted" => Some("abort"),
        "timeout" => Some("timeout"),
        _ => None,
    };
    if let Some(done) = recorded(&state) {
        tx.rollback().await?;
        if state == "continued" {
            // A continue whose result was not applied yet (the Engine stopped in between).
            apply(pool, job_id, policy).await?;
        }
        return Ok(Ok(Outcome {
            action: done.into(),
            ended: true,
            final_state: run_state(pool, job_id).await?,
        }));
    }
    if state != "held" {
        return Ok(Err(HoldError::NotHeld));
    }
    // 03 §6.3: a decision counts only before the deadline. One that comes later (before the
    // sweeper's next pass) ends the hold as the sweeper would: nothing is delivered.
    let past: bool = sqlx::query_scalar(
        "SELECT deadline_at <= clock_timestamp() FROM daf_holds WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(&mut *tx)
    .await?;
    if past {
        end_undelivered(&mut tx, job_id, "timeout", None, None).await?;
        audit(
            &mut tx,
            Audit {
                actor_type: "admin",
                actor_id: Some(actor.to_string()),
                action: "hold.timeout",
                job_id: Some(job_id),
                details: Some(json!({ "late_decision": action })),
                ..Audit::default()
            },
        )
        .await?;
        tx.commit().await?;
        return Ok(Ok(Outcome {
            action: "timeout".into(),
            ended: true,
            final_state: run_state(pool, job_id).await?,
        }));
    }
    match action {
        Action::Continue => {
            sqlx::query(
                "UPDATE daf_holds SET state = 'continued', decided_by = $2,
                        decided_at = clock_timestamp()
                  WHERE job_id = $1",
            )
            .bind(job_id)
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        }
        Action::Abort => end_undelivered(&mut tx, job_id, "aborted", Some(actor), None).await?,
    }
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: Some(actor.to_string()),
            action: "hold.decided",
            job_id: Some(job_id),
            details: Some(json!({ "action": action })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    if action == Action::Continue {
        apply(pool, job_id, policy).await?;
    }
    Ok(Ok(Outcome {
        action: match action {
            Action::Continue => "continue",
            Action::Abort => "abort",
        }
        .into(),
        ended: true,
        final_state: run_state(pool, job_id).await?,
    }))
}

/// What one sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub timed_out: usize,
    pub applied: usize,
    pub disarmed: usize,
}

/// Ends the holds that ran out, applies continued results not applied yet (the Engine stopped
/// in between), and disarms plans whose run ended before it reached the hold point.
pub async fn sweep(pool: &PgPool, policy: RetryPolicy) -> Result<Swept, sqlx::Error> {
    let mut swept = Swept::default();
    let mut tx = pool.begin().await?;
    let expired: Vec<Uuid> = sqlx::query_scalar(
        "SELECT h.job_id FROM daf_holds h JOIN tracking_jobs j ON j.id = h.job_id
          WHERE h.state = 'held' AND h.deadline_at <= clock_timestamp()
          ORDER BY h.deadline_at LIMIT 50
          FOR UPDATE OF h SKIP LOCKED",
    )
    .fetch_all(&mut *tx)
    .await?;
    for job_id in expired {
        end_undelivered(&mut tx, job_id, "timeout", None, None).await?;
        // 09 §9.2: the agent (and anyone) must not show it without a fresh decision.
        tracing::warn!(%job_id, "a held result ran out; do not deliver it without a fresh operator decision");
        audit(
            &mut tx,
            Audit {
                action: "hold.timeout",
                job_id: Some(job_id),
                ..Audit::default()
            },
        )
        .await?;
        swept.timed_out += 1;
    }
    // A plan whose run ended (failed, or ended another way) without reaching the hold point;
    // a held row whose job was ended by something else.
    swept.disarmed = sqlx::query(
        "UPDATE daf_holds h SET state = 'disarmed', result = NULL
           FROM tracking_jobs j
          WHERE j.id = h.job_id
            AND ((h.state = 'armed'
                  AND j.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED'))
                 OR (h.state = 'held' AND j.run_state NOT LIKE 'held:%'))",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected() as usize;
    tx.commit().await?;
    // Continued results not applied yet, or applied without ending the job.
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "SELECT h.job_id FROM daf_holds h JOIN tracking_jobs j ON j.id = h.job_id
          WHERE h.state = 'continued' AND (h.result IS NOT NULL OR j.run_state LIKE 'held:%')
          LIMIT 50",
    )
    .fetch_all(pool)
    .await?;
    for job_id in pending {
        // One that fails is tried again next time; it never stops the others.
        match apply(pool, job_id, policy).await {
            Ok(()) => swept.applied += 1,
            Err(error) => tracing::error!(%job_id, %error, "a held result could not be applied"),
        }
    }
    Ok(swept)
}

/// Runs [`sweep`] every `every` until shutdown.
pub async fn run_sweeper(
    pool: PgPool,
    every: std::time::Duration,
    policy: RetryPolicy,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        match sweep(&pool, policy).await {
            Ok(done) if done != Swept::default() => tracing::info!(?done, "hold sweep"),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "hold sweep failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(every) => {}
        }
    }
}

/// A hold as a platform admin sees it: never the kept result.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct HoldView {
    pub job_id: Uuid,
    pub hold_point: String,
    pub state: String,
    pub hold_ms: i32,
    pub armed_at: Timestamp,
    pub held_at: Option<Timestamp>,
    pub deadline_at: Option<Timestamp>,
    /// Given only while held: the decision names it.
    pub nonce: Option<Uuid>,
}

/// The newest holds, open ones first.
pub async fn list(pool: &PgPool, limit: i64) -> Result<Vec<HoldView>, sqlx::Error> {
    sqlx::query_as(
        "SELECT job_id, hold_point, state, hold_ms, armed_at, held_at, deadline_at,
                CASE WHEN state = 'held' THEN nonce END AS nonce
           FROM daf_holds
          ORDER BY (state IN ('armed', 'held')) DESC, armed_at DESC
          LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}
