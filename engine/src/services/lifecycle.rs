//! DAF Phase 6 (M13, spec 12): how a courier task is born, and the gates it passes.
//!
//! ```text
//! proposed ─G0─► recording ─G1─► synthesising ─G2 no─► offline_replay ─G3─► supervised ─G4─► production
//!                   │  ▲                 └─G2 yes─► exploring ─recorded─┘                     │ G5
//!          3 failed ▼  │ unblock                                                              ▼
//!                 blocked                          recording ◄─────────── rerecord ─────── degraded
//! any state ─► retired
//! ```
//!
//! The state is written only here (the broker), one change at a time under the task row's lock,
//! and every change appends a `daf_lifecycle_events` line (append-only), an audit line and a
//! `lifecycle.changed` telemetry event. G1 is decided by the program (the agent's recording
//! summary, re-checked here); G2 and G4 by a platform admin (the owner); G6 (a fix accepted)
//! needs an observed path that a recovery's recording added.
//!
//! A courier with no lifecycle row behaves as before (nothing here is on its lookup path).

use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::credentials::{Audit, audit};
use crate::observe::writer::{self, AppendError, Writer};

/// G1's criteria (spec 12 §3.4), as the agent's lint names them.
pub const G1_CRITERIA: [&str; 8] = [
    "clean_success_per_request_type",
    "every_action_has_why_and_expect",
    "irreversible_intent_before_effect",
    "observation_at_every_page_change",
    "network_v2_covers_run",
    "procedure_lint",
    "sanitiser_zero_hits",
    "usage_from_host",
];
/// Failed recordings in a row before the task is blocked (spec 12 §1).
pub const MAX_FAILED_RECORDINGS: i32 = 3;
pub const MAX_EXPLORATION_ACTIONS: i32 = 50;
pub const MAX_DECISION_TTL_HOURS: i64 = 168;
pub const MAX_OPEN_EXPLORATIONS: i64 = 3;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Criterion {
    pub name: String,
    pub value: Value,
    pub pass: bool,
}

fn criterion(name: &str, value: impl Into<Value>, pass: bool) -> Criterion {
    Criterion {
        name: name.to_string(),
        value: value.into(),
        pass,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LifecycleError {
    UnknownTask,
    AlreadyProposed,
    /// The step is not taken from this state.
    WrongState(String),
    /// A gate's criteria are not met (nothing changed).
    GateFailed {
        gate: &'static str,
        criteria: Vec<Criterion>,
    },
    NotFound(&'static str),
    /// An exploration's decision window or budget has ended.
    Expired,
    NotApproved,
    OverBudget {
        left: i32,
    },
    Invalid(&'static str, String),
}

type Outcome<T> = Result<Result<T, LifecycleError>, sqlx::Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    A,
    B,
    C,
}

impl Risk {
    pub fn parse(text: &str) -> Option<Risk> {
        match text {
            "A" => Some(Risk::A),
            "B" => Some(Risk::B),
            "C" => Some(Risk::C),
            _ => None,
        }
    }
    fn id(self) -> &'static str {
        match self {
            Risk::A => "A",
            Risk::B => "B",
            Risk::C => "C",
        }
    }
    /// G4: consecutive clean supervised runs per request type (spec 12 §7.3).
    pub fn runs_required(self) -> usize {
        match self {
            Risk::A | Risk::B => 3,
            Risk::C => 5,
        }
    }
}

/// What a platform admin asks of a task's lifecycle.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// G0: the charter is signed (`ref` names it).
    Charter {
        reference: String,
    },
    /// G2, answered "no more paths": straight to offline replay.
    SkipExploration,
    /// G3: the offline gate is green (`ref` names the CI build).
    OfflinePassed {
        reference: String,
    },
    /// G4: promotion, with the owner's sign-off (the caller).
    Promote,
    /// G5: the drift trigger fired.
    Degrade {
        reference: String,
    },
    Rerecord,
    Unblock,
    Retire,
    /// G6: a repair's fix is accepted; its recovery must have added an observed path.
    AcceptFix {
        repair_id: Uuid,
    },
}

pub fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 50
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

pub fn valid_path_id(id: &str) -> bool {
    id.len() >= 3
        && id.len() <= 66
        && id.starts_with("P-")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn principal(actor: Uuid) -> String {
    format!("principal:{actor}")
}

struct Locked {
    state: String,
    risk: Risk,
    failed: i32,
}

async fn lock(conn: &mut PgConnection, key: &str) -> Result<Option<Locked>, sqlx::Error> {
    let row: Option<(String, String, i32)> = sqlx::query_as(
        "SELECT state, risk_class, failed_recordings FROM daf_task_lifecycle
          WHERE task_key = $1 FOR UPDATE",
    )
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(state, risk, failed)| Locked {
        state,
        risk: Risk::parse(&risk).unwrap_or(Risk::B),
        failed,
    }))
}

/// One state change: the row, the event line, the audit line and the telemetry event.
#[allow(clippy::too_many_arguments)]
async fn change(
    conn: &mut PgConnection,
    key: &str,
    from: Option<&str>,
    to: &str,
    gate: Option<&'static str>,
    criteria: &[Criterion],
    approved_by: &str,
    reference: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE daf_task_lifecycle SET state = $2, since = now(),
                failed_recordings = CASE WHEN $2 = 'recording' AND state <> 'recording' THEN 0
                                         ELSE failed_recordings END
          WHERE task_key = $1",
    )
    .bind(key)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO daf_lifecycle_events (task_key, from_state, to_state, gate, criteria,
                                           approved_by, ref)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(key)
    .bind(from)
    .bind(to)
    .bind(gate)
    .bind(json!(criteria))
    .bind(approved_by)
    .bind(reference)
    .execute(&mut *conn)
    .await?;
    audit(
        &mut *conn,
        Audit {
            actor_type: if approved_by == "program" {
                "engine"
            } else {
                "admin"
            },
            actor_id: approved_by.strip_prefix("principal:").map(str::to_string),
            action: "lifecycle.changed",
            details: Some(json!({ "task": key, "from": from, "to": to, "gate": gate })),
            ..Audit::default()
        },
    )
    .await?;
    let passed = criteria.iter().filter(|c| c.pass).count();
    let event = json!({
        "task": key, "from": from, "to": to, "gate": gate,
        "passed": passed, "approvedBy": approved_by,
    });
    // A telemetry line never blocks a state change: written in a savepoint, dropped on error.
    let mut savepoint = sqlx::Connection::begin(&mut *conn).await?;
    match writer::append(&mut savepoint, Writer::Broker, "lifecycle.changed", event).await {
        Ok(_) => savepoint.commit().await?,
        Err(error) => {
            savepoint.rollback().await?;
            let why = match error {
                AppendError::Database(e) => e.to_string(),
                AppendError::Invalid(why) => why,
            };
            tracing::warn!(task = key, why = %why, "lifecycle telemetry not written");
        }
    }
    Ok(())
}

/// Starts a task's lifecycle at `proposed`.
pub async fn propose(pool: &PgPool, actor: Uuid, key: &str, risk: Risk) -> Outcome<()> {
    if !valid_key(key) {
        return Ok(Err(LifecycleError::Invalid("task", "a courier key".into())));
    }
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO daf_task_lifecycle (task_key, state, risk_class) VALUES ($1, 'proposed', $2)
         ON CONFLICT (task_key) DO NOTHING",
    )
    .bind(key)
    .bind(risk.id())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(Err(LifecycleError::AlreadyProposed));
    }
    change(
        &mut tx,
        key,
        None,
        "proposed",
        None,
        &[],
        &principal(actor),
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

fn wrong(state: &str) -> LifecycleError {
    LifecycleError::WrongState(state.to_string())
}

fn reference_ok(reference: &str) -> Result<(), LifecycleError> {
    let r = reference.trim();
    if r.is_empty() || r.len() > 200 || r.chars().any(char::is_control) {
        return Err(LifecycleError::Invalid("ref", "1 to 200 characters".into()));
    }
    Ok(())
}

/// A platform admin's step. Returns the new state.
pub async fn step(pool: &PgPool, actor: Uuid, key: &str, step: Step) -> Outcome<String> {
    match &step {
        Step::Charter { reference }
        | Step::OfflinePassed { reference }
        | Step::Degrade { reference } => {
            if let Err(error) = reference_ok(reference) {
                return Ok(Err(error));
            }
        }
        _ => {}
    }
    let mut tx = pool.begin().await?;
    let Some(task) = lock(&mut tx, key).await? else {
        return Ok(Err(LifecycleError::UnknownTask));
    };
    let by = principal(actor);
    let state = task.state.as_str();
    let (to, gate, criteria, reference): (
        &str,
        Option<&'static str>,
        Vec<Criterion>,
        Option<String>,
    ) = match step {
        Step::Charter { reference } if state == "proposed" => (
            "recording",
            Some("G0"),
            vec![criterion("charter_signed", true, true)],
            Some(reference),
        ),
        Step::SkipExploration if state == "synthesising" => {
            refuse_open_explorations(&mut tx, key, &by).await?;
            (
                "offline_replay",
                Some("G2"),
                vec![criterion("explore_more_paths", false, true)],
                None,
            )
        }
        Step::OfflinePassed { reference } if state == "offline_replay" => {
            let criteria = g3_criteria(&mut tx, key).await?;
            if criteria.iter().any(|c| !c.pass) {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G3",
                    criteria,
                }));
            }
            ("supervised", Some("G3"), criteria, Some(reference))
        }
        Step::Promote if state == "supervised" => {
            let criteria = g4_criteria(&mut tx, key, task.risk).await?;
            if criteria.iter().any(|c| !c.pass) {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G4",
                    criteria,
                }));
            }
            ("production", Some("G4"), criteria, None)
        }
        Step::Degrade { reference } if state == "production" => (
            "degraded",
            Some("G5"),
            vec![criterion("drift_trigger", true, false)],
            Some(reference),
        ),
        Step::Rerecord if state == "degraded" => ("recording", None, vec![], None),
        Step::Unblock if state == "blocked" => ("recording", None, vec![], None),
        Step::Retire if state != "retired" => ("retired", None, vec![], None),
        Step::AcceptFix { repair_id }
            if matches!(state, "supervised" | "production" | "degraded") =>
        {
            let scripted = sqlx::query(
                "UPDATE daf_path_inventory SET state = 'scripted', updated_at = now()
                      WHERE task_key = $1 AND repair_id = $2 AND state = 'observed'",
            )
            .bind(key)
            .bind(repair_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            let criteria = vec![criterion(
                "observed_path_from_recovery",
                i64::try_from(scripted).unwrap_or(i64::MAX),
                scripted > 0,
            )];
            if scripted == 0 {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G6",
                    criteria,
                }));
            }
            // The state does not move: G6 is per repair (spec 12 §8).
            (
                state,
                Some("G6"),
                criteria,
                Some(format!("repair:{repair_id}")),
            )
        }
        _ => return Ok(Err(wrong(state))),
    };
    let to = to.to_string();
    change(
        &mut tx,
        key,
        Some(&task.state),
        &to,
        gate,
        &criteria,
        &by,
        reference.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(to))
}

/// G3 (spec 12 §7.1), the part the Engine can see: every successful recording passed G1, and no
/// exploration is still open. The CI build named by the ref covers the rest.
async fn g3_criteria(conn: &mut PgConnection, key: &str) -> Result<Vec<Criterion>, sqlx::Error> {
    let (recordings, not_g1): (i64, i64) = sqlx::query_as(
        // This cycle only: recordings since the task last entered `recording`.
        "SELECT count(*), count(*) FILTER (WHERE NOT g1_passed)
           FROM daf_recordings WHERE task_key = $1 AND outcome = 'success'
            AND created_at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                       WHERE task_key = $1 AND to_state = 'recording'), '-infinity')",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM daf_explorations
          WHERE task_key = $1 AND state IN ('requested', 'approved')",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    Ok(vec![
        criterion("recordings", recordings, recordings > 0),
        criterion("every_bundle_passed_g1", not_g1 == 0, not_g1 == 0),
        criterion("explorations_settled", open == 0, open == 0),
    ])
}

/// G4 (spec 12 §7.3): per request type, the last N supervised runs are clean (no agent action,
/// no human override, logout verified, accepted), and the first run was accepted. The caller is
/// the owner's sign-off.
async fn g4_criteria(
    conn: &mut PgConnection,
    key: &str,
    risk: Risk,
) -> Result<Vec<Criterion>, sqlx::Error> {
    let required = risk.runs_required();
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT request_type,
                agent_actions = 0 AND NOT human_override AND logout_verified AND accepted,
                logout_verified
           FROM daf_supervised_runs WHERE task_key = $1
            AND at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                       WHERE task_key = $1 AND to_state = 'supervised'), '-infinity')
          ORDER BY request_type, at DESC, job_id",
    )
    .bind(key)
    .fetch_all(&mut *conn)
    .await?;
    let first_accepted: bool = sqlx::query_scalar(
        "SELECT coalesce(bool_and(accepted), false) FROM (
             SELECT DISTINCT ON (request_type) accepted FROM daf_supervised_runs
              WHERE task_key = $1
                AND at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                       WHERE task_key = $1 AND to_state = 'supervised'), '-infinity')
              ORDER BY request_type, at, job_id) AS first",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    let mut types: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    types.dedup();
    let mut fewest = if types.is_empty() { 0 } else { usize::MAX };
    for kind in &types {
        let clean = rows
            .iter()
            .filter(|r| r.0 == *kind)
            .take_while(|r| r.1)
            .count();
        fewest = fewest.min(clean);
    }
    let logouts = rows.iter().all(|r| r.2) && !rows.is_empty();
    Ok(vec![
        criterion(
            "clean_supervised_runs",
            i64::try_from(fewest).unwrap_or(0),
            fewest >= required,
        ),
        criterion("required", i64::try_from(required).unwrap_or(0), true),
        criterion("first_run_accepted", first_accepted, first_accepted),
        criterion("logout_verified", logouts, logouts),
        criterion("owner_sign_off", true, true),
    ])
}

#[derive(Debug, Clone)]
pub struct SupervisedRun {
    pub job_id: Uuid,
    pub request_type: String,
    pub agent_actions: i32,
    pub human_override: bool,
    pub logout_verified: bool,
    pub accepted: bool,
}

/// The evidence G4 counts: one supervised run, a completed lookup of this courier.
pub async fn record_supervised(
    pool: &PgPool,
    actor: Uuid,
    key: &str,
    run: SupervisedRun,
) -> Outcome<()> {
    if run.agent_actions < 0 || run.agent_actions > 10_000 {
        return Ok(Err(LifecycleError::Invalid(
            "agentActions",
            "0 to 10000".into(),
        )));
    }
    if !valid_key(&run.request_type) || run.request_type.len() > 32 {
        return Ok(Err(LifecycleError::Invalid("requestType", "a name".into())));
    }
    let mut tx = pool.begin().await?;
    let Some(task) = lock(&mut tx, key).await? else {
        return Ok(Err(LifecycleError::UnknownTask));
    };
    if task.state != "supervised" {
        return Ok(Err(wrong(&task.state)));
    }
    let job: Option<(String, String)> = sqlx::query_as(
        "SELECT a.key, j.status::text FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id
          WHERE j.id = $1",
    )
    .bind(run.job_id)
    .fetch_optional(&mut *tx)
    .await?;
    match job {
        Some((adapter, status)) if adapter == key && status == "COMPLETED" => {}
        Some(_) => {
            return Ok(Err(LifecycleError::Invalid(
                "jobId",
                "a completed lookup of this courier".into(),
            )));
        }
        None => return Ok(Err(LifecycleError::NotFound("job"))),
    }
    // 12 §7.3: what the job's own records show counts, not only what the admin typed. The
    // logout is verified only when the accepted execution reported it; an agent's part (a
    // handoff of the run) counts as agent actions.
    let (logged_out, handoffs): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM tracking_jobs j
                          JOIN job_attempts a ON a.job_id = j.id AND a.attempt = j.attempt
                          JOIN adapter_execution_logs l ON l.execution_id = a.accepted_execution_id
                         WHERE j.id = $1 AND l.metrics->>'cleanup' = 'logout_verified'),
                (SELECT count(*) FROM daf_handoffs h WHERE h.job_id = $1 AND h.event = 'enqueued')
                + (SELECT count(*) FROM tracking_jobs j
                    WHERE j.id = $1 AND j.run_state = 'agent_review_required')",
    )
    .bind(run.job_id)
    .fetch_one(&mut *tx)
    .await?;
    if run.logout_verified && !logged_out {
        return Ok(Err(LifecycleError::Invalid(
            "logoutVerified",
            "the lookup's result does not report a verified logout".into(),
        )));
    }
    if run.agent_actions == 0 && handoffs > 0 {
        return Ok(Err(LifecycleError::Invalid(
            "agentActions",
            "the lookup was handed to the agent".into(),
        )));
    }
    let inserted = sqlx::query(
        "INSERT INTO daf_supervised_runs (job_id, task_key, request_type, agent_actions,
                                          human_override, logout_verified, accepted, recorded_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (job_id) DO NOTHING",
    )
    .bind(run.job_id)
    .bind(key)
    .bind(&run.request_type)
    .bind(run.agent_actions)
    .bind(run.human_override)
    .bind(run.logout_verified)
    .bind(run.accepted)
    .bind(principal(actor))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(Err(LifecycleError::Invalid(
            "jobId",
            "this run is recorded already".into(),
        )));
    }
    tx.commit().await?;
    Ok(Ok(()))
}

// ------------------------------------------------------------------ the agent's side

/// The task of a running repair claim, when it has a lifecycle.
async fn claimed_task(
    conn: &mut PgConnection,
    repair_id: Uuid,
    claim: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT adapter_key FROM repair_tasks
          WHERE id = $1 AND status = 'running' AND claim_token = $2",
    )
    .bind(repair_id)
    .bind(claim)
    .fetch_optional(&mut *conn)
    .await
}

#[derive(Debug, Clone)]
pub struct RecordingSummary {
    pub rec_id: String,
    pub purpose: String,
    pub outcome: String,
    /// The agent's G1 criteria (name -> pass). G1 is re-decided here from them.
    pub criteria: Vec<(String, bool)>,
    pub counts: serde_json::Map<String, Value>,
    pub exploration_id: Option<Uuid>,
    /// A recovery's new path (default: named after the recording).
    pub path_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Recorded {
    pub g1_passed: bool,
    pub state: String,
    /// The path a recovery added (observed).
    pub path_id: Option<String>,
}

fn rec_id_ok(id: &str) -> bool {
    id.len() > 4
        && id.len() <= 64
        && id.starts_with("rec_")
        && id[4..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The agent's G1 summary of one recorded run. `Ok(None)`: the claim is not current (or the
/// courier has no lifecycle): nothing recorded.
pub async fn record_recording(
    pool: &PgPool,
    repair_id: Uuid,
    claim: Uuid,
    summary: RecordingSummary,
) -> Outcome<Option<Recorded>> {
    if !rec_id_ok(&summary.rec_id) {
        return Ok(Err(LifecycleError::Invalid(
            "recId",
            "rec_ and lowercase letters, digits".into(),
        )));
    }
    if !matches!(
        summary.purpose.as_str(),
        "first_run" | "exploration" | "recovery"
    ) {
        return Ok(Err(LifecycleError::Invalid(
            "purpose",
            "first_run, exploration or recovery".into(),
        )));
    }
    if !matches!(summary.outcome.as_str(), "success" | "failure") {
        return Ok(Err(LifecycleError::Invalid(
            "outcome",
            "success or failure".into(),
        )));
    }
    if summary.criteria.len() != G1_CRITERIA.len()
        || !G1_CRITERIA
            .iter()
            .all(|name| summary.criteria.iter().filter(|(n, _)| n == name).count() == 1)
    {
        return Ok(Err(LifecycleError::Invalid(
            "g1",
            "the eight G1 criteria, once each".into(),
        )));
    }
    let count_name = |k: &str| {
        !k.is_empty()
            && k.len() <= 32
            && k.starts_with(|c: char| c.is_ascii_lowercase())
            && k.chars().all(|c| c.is_ascii_alphabetic())
    };
    if summary.counts.len() > 10
        || !summary
            .counts
            .iter()
            .all(|(k, v)| count_name(k) && v.is_u64())
    {
        return Ok(Err(LifecycleError::Invalid(
            "counts",
            "up to 10 named counts".into(),
        )));
    }
    if let Some(path) = &summary.path_id
        && !valid_path_id(path)
    {
        return Ok(Err(LifecycleError::Invalid(
            "pathId",
            "P- and a name".into(),
        )));
    }
    if (summary.purpose == "exploration") != summary.exploration_id.is_some() {
        return Ok(Err(LifecycleError::Invalid(
            "explorationId",
            "given with, and only with, an exploration".into(),
        )));
    }
    let g1_passed = summary.outcome == "success" && summary.criteria.iter().all(|(_, pass)| *pass);
    let mut tx = pool.begin().await?;
    let Some(key) = claimed_task(&mut tx, repair_id, claim).await? else {
        return Ok(Ok(None));
    };
    let Some(task) = lock(&mut tx, &key).await? else {
        return Ok(Ok(None));
    };
    if let Some(id) = summary.exploration_id {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN state = 'approved' AND expires_at < now() THEN 'expired'
                         ELSE state END
               FROM daf_explorations WHERE id = $1 AND task_key = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        match state.as_deref() {
            Some("approved") => {}
            Some("expired") => return Ok(Err(LifecycleError::Expired)),
            Some(_) => return Ok(Err(LifecycleError::NotApproved)),
            None => return Ok(Err(LifecycleError::NotFound("exploration"))),
        }
    }
    let criteria: Vec<Criterion> = G1_CRITERIA
        .iter()
        .map(|name| {
            let pass = summary.criteria.iter().any(|(n, p)| n == name && *p);
            criterion(name, pass, pass)
        })
        .collect();
    let inserted = sqlx::query(
        "INSERT INTO daf_recordings (rec_id, task_key, repair_id, exploration_id, purpose, outcome,
                                     g1_passed, criteria, counts)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT (rec_id) DO NOTHING",
    )
    .bind(&summary.rec_id)
    .bind(&key)
    .bind(repair_id)
    .bind(summary.exploration_id)
    .bind(&summary.purpose)
    .bind(&summary.outcome)
    .bind(g1_passed)
    .bind(json!(criteria))
    .bind(Value::Object(summary.counts.clone()))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        // Sent again: the first one counted.
        return Ok(Ok(Some(Recorded {
            g1_passed,
            state: task.state,
            path_id: None,
        })));
    }
    let mut state = task.state.clone();
    let mut path_id = None;
    match (summary.purpose.as_str(), task.state.as_str()) {
        // A run after rerecord/unblock is a repair of the existing adapter (purpose recovery):
        // in `recording` it is the recording G1 decides on.
        ("first_run" | "recovery", "recording") if g1_passed => {
            change(
                &mut tx,
                &key,
                Some("recording"),
                "synthesising",
                Some("G1"),
                &criteria,
                "program",
                Some(&summary.rec_id),
            )
            .await?; // fmt: skip
            state = "synthesising".into();
        }
        ("first_run" | "recovery", "recording") => {
            let failed = task.failed + 1;
            sqlx::query("UPDATE daf_task_lifecycle SET failed_recordings = $2 WHERE task_key = $1")
                .bind(&key)
                .bind(failed)
                .execute(&mut *tx)
                .await?;
            if failed >= MAX_FAILED_RECORDINGS {
                change(
                    &mut tx,
                    &key,
                    Some("recording"),
                    "blocked",
                    Some("G1"),
                    &criteria,
                    "program",
                    Some(&summary.rec_id),
                )
                .await?; // fmt: skip
                state = "blocked".into();
            }
        }
        ("exploration", _) => {
            let id = summary.exploration_id.unwrap_or_default();
            let approved: Value = sqlx::query_scalar(
                "UPDATE daf_explorations SET state = 'done' WHERE id = $1 RETURNING approved_items",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if g1_passed {
                for path in approved
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    add_path(
                        &mut tx,
                        &key,
                        path,
                        "observed",
                        &format!("exploration:{id}"),
                        Some(&summary.rec_id),
                        None,
                    )
                    .await?; // fmt: skip
                }
            }
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM daf_explorations
                  WHERE task_key = $1 AND state IN ('requested', 'approved')",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            if task.state == "exploring" && open == 0 {
                change(
                    &mut tx,
                    &key,
                    Some("exploring"),
                    "offline_replay",
                    None,
                    &criteria,
                    "program",
                    Some(&summary.rec_id),
                )
                .await?; // fmt: skip
                state = "offline_replay".into();
            }
        }
        ("recovery", _) if g1_passed || summary.outcome == "success" => {
            // Recovery is recorded by construction (spec 12 §9.1): the path it took is observed.
            let path = summary.path_id.clone().unwrap_or_else(|| {
                format!("P-{}", &summary.rec_id[4..summary.rec_id.len().min(60)])
            });
            add_path(
                &mut tx,
                &key,
                &path,
                "observed",
                &format!("recovery:{repair_id}"),
                Some(&summary.rec_id),
                Some(repair_id),
            )
            .await?; // fmt: skip
            path_id = Some(path);
        }
        _ => {}
    }
    tx.commit().await?;
    Ok(Ok(Some(Recorded {
        g1_passed,
        state,
        path_id,
    })))
}

async fn add_path(
    conn: &mut PgConnection,
    key: &str,
    path: &str,
    state: &str,
    origin: &str,
    rec_id: Option<&str>,
    repair_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    // A path already known keeps its state (an owner's refusal included) unless it was only
    // observed and is observed again.
    sqlx::query(
        "INSERT INTO daf_path_inventory (task_key, path_id, state, origin, rec_id, repair_id)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (task_key, path_id) DO UPDATE
            SET state = EXCLUDED.state, origin = EXCLUDED.origin, rec_id = EXCLUDED.rec_id,
                repair_id = EXCLUDED.repair_id, updated_at = now()
          WHERE daf_path_inventory.state = 'observed' AND EXCLUDED.state = 'observed'",
    )
    .bind(key)
    .bind(path)
    .bind(state)
    .bind(origin)
    .bind(rec_id)
    .bind(repair_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ExplorationItem {
    pub path_id: String,
    pub question: String,
    pub why: String,
}

fn sentence_ok(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && t.chars().count() <= 300 && !t.chars().any(char::is_control)
}

/// G2 (spec 12 §6): the agent asks to explore more paths. The owner decides within the TTL; no
/// answer is a refusal.
pub async fn request_exploration(
    pool: &PgPool,
    repair_id: Uuid,
    claim: Uuid,
    items: Vec<ExplorationItem>,
    max_actions: i32,
    ttl_hours: i64,
) -> Outcome<Option<Uuid>> {
    if items.is_empty() || items.len() > 10 {
        return Ok(Err(LifecycleError::Invalid("items", "1 to 10".into())));
    }
    for item in &items {
        if !valid_path_id(&item.path_id) || !sentence_ok(&item.question) || !sentence_ok(&item.why)
        {
            return Ok(Err(LifecycleError::Invalid(
                "items",
                "a pathId (P-...), a question and a why (each up to 300 characters)".into(),
            )));
        }
    }
    let mut ids: Vec<&str> = items.iter().map(|i| i.path_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != items.len() {
        return Ok(Err(LifecycleError::Invalid(
            "items",
            "each pathId once".into(),
        )));
    }
    if !(1..=MAX_EXPLORATION_ACTIONS).contains(&max_actions) {
        return Ok(Err(LifecycleError::Invalid("maxActions", "1 to 50".into())));
    }
    if !(1..=MAX_DECISION_TTL_HOURS).contains(&ttl_hours) {
        return Ok(Err(LifecycleError::Invalid("ttlHours", "1 to 168".into())));
    }
    let mut tx = pool.begin().await?;
    let Some(key) = claimed_task(&mut tx, repair_id, claim).await? else {
        return Ok(Ok(None));
    };
    let Some(task) = lock(&mut tx, &key).await? else {
        return Ok(Ok(None));
    };
    if !matches!(
        task.state.as_str(),
        "synthesising" | "supervised" | "production" | "degraded"
    ) {
        return Ok(Err(wrong(&task.state)));
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM daf_explorations
          WHERE task_key = $1 AND state IN ('requested', 'approved')",
    )
    .bind(&key)
    .fetch_one(&mut *tx)
    .await?;
    if open >= MAX_OPEN_EXPLORATIONS {
        return Ok(Err(LifecycleError::Invalid(
            "items",
            format!("at most {MAX_OPEN_EXPLORATIONS} explorations open at once"),
        )));
    }
    let items_json: Vec<Value> = items
        .iter()
        .map(|i| json!({"pathId": i.path_id, "question": i.question.trim(), "why": i.why.trim()}))
        .collect();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO daf_explorations (task_key, repair_id, items, max_actions, decide_by, expires_at)
         VALUES ($1, $2, $3, $4, now() + make_interval(hours => $5::int),
                 now() + make_interval(hours => 2 * $5::int))
         RETURNING id",
    )
    .bind(&key)
    .bind(repair_id)
    .bind(Value::Array(items_json))
    .bind(max_actions)
    .bind(i32::try_from(ttl_hours).unwrap_or(72))
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        Audit {
            action: "exploration.requested",
            details: Some(json!({ "task": key, "exploration": id, "max_actions": max_actions })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(Some(id)))
}

/// Ends one exploration as refused/expired: its paths stay in the inventory as `refused`, and a
/// task waiting on it in `synthesising` goes on to offline replay.
async fn close_unapproved(
    conn: &mut PgConnection,
    key: &str,
    id: Uuid,
    state: &str,
    by: &str,
) -> Result<(), sqlx::Error> {
    let items: Value = sqlx::query_scalar(
        "UPDATE daf_explorations SET state = $2, decided_at = now(), decided_by = $3
          WHERE id = $1 RETURNING items",
    )
    .bind(id)
    .bind(state)
    .bind(by)
    .fetch_one(&mut *conn)
    .await?;
    for path in items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["pathId"].as_str())
    {
        add_path(
            &mut *conn,
            key,
            path,
            "refused",
            &format!("exploration:{id}"),
            None,
            None,
        )
        .await?;
    }
    Ok(())
}

async fn refuse_open_explorations(
    conn: &mut PgConnection,
    key: &str,
    by: &str,
) -> Result<(), sqlx::Error> {
    let open: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM daf_explorations WHERE task_key = $1 AND state = 'requested' FOR UPDATE",
    )
    .bind(key)
    .fetch_all(&mut *conn)
    .await?;
    for id in open {
        close_unapproved(&mut *conn, key, id, "refused", by).await?;
    }
    Ok(())
}

/// The owner's G2 answer: the approved paths (none = refused). Refused once its TTL has passed.
pub async fn decide_exploration(
    pool: &PgPool,
    actor: Uuid,
    id: Uuid,
    approve: Vec<String>,
) -> Outcome<String> {
    let mut tx = pool.begin().await?;
    // The task row first, then the exploration's (the order every other path takes).
    let key: Option<String> =
        sqlx::query_scalar("SELECT task_key FROM daf_explorations WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(key) = key else {
        return Ok(Err(LifecycleError::NotFound("exploration")));
    };
    let Some(task) = lock(&mut tx, &key).await? else {
        return Ok(Err(LifecycleError::UnknownTask));
    };
    // Exploration rows are never deleted: the row read above is still there.
    let (items, state, late): (Value, String, bool) = sqlx::query_as(
        "SELECT items, state, decide_by < now() FROM daf_explorations WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if state != "requested" {
        return Ok(Err(LifecycleError::WrongState(state)));
    }
    let by = principal(actor);
    if late {
        // No answer within the TTL counts as refusal (spec 12 §6).
        close_unapproved(&mut tx, &key, id, "expired", "program").await?;
        settle_waiting(&mut tx, &key, &task.state).await?;
        tx.commit().await?;
        return Ok(Err(LifecycleError::Expired));
    }
    let known: Vec<&str> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["pathId"].as_str())
        .collect();
    if approve.iter().any(|p| !known.contains(&p.as_str())) {
        return Ok(Err(LifecycleError::Invalid(
            "approve",
            "pathIds of this request".into(),
        )));
    }
    if approve.is_empty() {
        close_unapproved(&mut tx, &key, id, "refused", &by).await?;
        settle_waiting(&mut tx, &key, &task.state).await?;
        tx.commit().await?;
        return Ok(Ok("refused".into()));
    }
    sqlx::query(
        "UPDATE daf_explorations SET state = 'approved', approved_items = $2, decided_at = now(),
                decided_by = $3 WHERE id = $1",
    )
    .bind(id)
    .bind(json!(approve))
    .bind(&by)
    .execute(&mut *tx)
    .await?;
    for path in known.iter().filter(|p| !approve.iter().any(|a| a == *p)) {
        add_path(
            &mut tx,
            &key,
            path,
            "refused",
            &format!("exploration:{id}"),
            None,
            None,
        )
        .await?;
    }
    if task.state == "synthesising" {
        let criteria = vec![criterion(
            "approved_paths",
            i64::try_from(approve.len()).unwrap_or(0),
            true,
        )];
        change(
            &mut tx,
            &key,
            Some("synthesising"),
            "exploring",
            Some("G2"),
            &criteria,
            &by,
            Some(&format!("exploration:{id}")),
        )
        .await?; // fmt: skip
    }
    tx.commit().await?;
    Ok(Ok("approved".into()))
}

/// A task in `synthesising` with no exploration left open goes on to offline replay (G2: no).
async fn settle_waiting(
    conn: &mut PgConnection,
    key: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    if state != "synthesising" {
        return Ok(());
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM daf_explorations
          WHERE task_key = $1 AND state IN ('requested', 'approved')",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    if open == 0 {
        let criteria = vec![criterion("explore_more_paths", false, true)];
        change(
            &mut *conn,
            key,
            Some("synthesising"),
            "offline_replay",
            Some("G2"),
            &criteria,
            "program",
            None,
        )
        .await?; // fmt: skip
    }
    Ok(())
}

/// The agent spends `actions` of an approved exploration's budget. Refused when it is not
/// approved, has expired, or would go over its budget. Returns the actions left.
pub async fn use_exploration(
    pool: &PgPool,
    repair_id: Uuid,
    claim: Uuid,
    id: Uuid,
    actions: i32,
) -> Outcome<Option<i32>> {
    if !(1..=MAX_EXPLORATION_ACTIONS).contains(&actions) {
        return Ok(Err(LifecycleError::Invalid("actions", "1 to 50".into())));
    }
    let mut tx = pool.begin().await?;
    let Some(key) = claimed_task(&mut tx, repair_id, claim).await? else {
        return Ok(Ok(None));
    };
    let Some(task) = lock(&mut tx, &key).await? else {
        return Ok(Ok(None));
    };
    let row: Option<(String, i32, i32, bool)> = sqlx::query_as(
        "SELECT state, max_actions, actions_used, expires_at < now() FROM daf_explorations
          WHERE id = $1 AND task_key = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((state, max, used, late)) = row else {
        return Ok(Err(LifecycleError::NotFound("exploration")));
    };
    match state.as_str() {
        "approved" if late => {
            sqlx::query("UPDATE daf_explorations SET state = 'expired' WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(Err(LifecycleError::Expired));
        }
        "approved" => {}
        "expired" | "done" => return Ok(Err(LifecycleError::Expired)),
        _ => return Ok(Err(LifecycleError::NotApproved)),
    }
    // An approved budget is spent only while the task can run (not once it was retired).
    if !matches!(
        task.state.as_str(),
        "exploring" | "supervised" | "production" | "degraded"
    ) {
        return Ok(Err(wrong(&task.state)));
    }
    if used + actions > max {
        return Ok(Err(LifecycleError::OverBudget { left: max - used }));
    }
    sqlx::query("UPDATE daf_explorations SET actions_used = actions_used + $2 WHERE id = $1")
        .bind(id)
        .bind(actions)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Ok(Some(max - used - actions)))
}

/// Ends explorations nobody decided on within their TTL (refused), and approved budgets past
/// their expiry. Returns how many were ended.
pub async fn sweep(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let due: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, task_key, state FROM daf_explorations
          WHERE (state = 'requested' AND decide_by < now())
             OR (state = 'approved' AND expires_at < now())
          LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    let mut ended = 0;
    for (id, key, state) in due {
        let mut tx = pool.begin().await?;
        let Some(task) = lock(&mut tx, &key).await? else {
            continue;
        };
        let still: Option<String> = sqlx::query_scalar(
            "SELECT state FROM daf_explorations WHERE id = $1 AND state = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(&state)
        .fetch_optional(&mut *tx)
        .await?;
        if still.is_none() {
            continue;
        }
        if state == "requested" {
            close_unapproved(&mut tx, &key, id, "expired", "program").await?;
            settle_waiting(&mut tx, &key, &task.state).await?;
        } else {
            sqlx::query("UPDATE daf_explorations SET state = 'expired' WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            // An exploring task whose last approved budget expired unused goes on.
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM daf_explorations
                  WHERE task_key = $1 AND state IN ('requested', 'approved')",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            if task.state == "exploring" && open == 0 {
                change(
                    &mut tx,
                    &key,
                    Some("exploring"),
                    "offline_replay",
                    None,
                    &[],
                    "program",
                    Some(&format!("exploration:{id}")),
                )
                .await?; // fmt: skip
            }
        }
        tx.commit().await?;
        ended += 1;
    }
    Ok(ended)
}

pub async fn run_sweeper(pool: PgPool, every: Duration, shutdown: CancellationToken) {
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        match sweep(&pool).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(ended = n, "explorations ended"),
            Err(error) => tracing::warn!(error = %error, "exploration sweep failed"),
        }
    }
}

/// A task's lifecycle for the admin API: state, recent events, recordings, paths, explorations.
pub async fn view(pool: &PgPool, key: &str) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<(String, String, i32, String)> = sqlx::query_as(
        "SELECT state, risk_class, failed_recordings, to_char(since AT TIME ZONE 'UTC',
                'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM daf_task_lifecycle WHERE task_key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some((state, risk, failed, since)) = row else {
        return Ok(None);
    };
    let events: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(e ORDER BY e.id DESC), '[]') FROM (
           SELECT id, from_state AS \"from\", to_state AS \"to\", gate, criteria,
                  approved_by AS \"approvedBy\", ref, at FROM daf_lifecycle_events
            WHERE task_key = $1 ORDER BY id DESC LIMIT 50) e",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    let recordings: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(r ORDER BY r.created_at DESC), '[]') FROM (
           SELECT rec_id AS \"recId\", purpose, outcome, g1_passed AS \"g1Passed\", criteria,
                  counts, created_at FROM daf_recordings
            WHERE task_key = $1 ORDER BY created_at DESC LIMIT 20) r",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    let paths: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('pathId', path_id, 'state', state,
                                   'origin', origin) ORDER BY path_id), '[]')
           FROM daf_path_inventory WHERE task_key = $1",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    let explorations = explorations(pool, Some(key)).await?;
    Ok(Some(json!({
        "task": key, "state": state, "riskClass": risk, "failedRecordings": failed,
        "since": since, "events": events, "recordings": recordings, "paths": paths,
        "explorations": explorations,
    })))
}

/// Explorations, open ones first (all tasks, or one).
pub async fn explorations(pool: &PgPool, key: Option<&str>) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(x), '[]') FROM (
           SELECT id, task_key AS task, state, items, approved_items AS \"approvedItems\",
                  max_actions AS \"maxActions\", actions_used AS \"actionsUsed\",
                  decide_by AS \"decideBy\", expires_at AS \"expiresAt\"
             FROM daf_explorations WHERE $1::text IS NULL OR task_key = $1
            ORDER BY (state = 'requested') DESC, requested_at DESC LIMIT 100) x",
    )
    .bind(key)
    .fetch_one(pool)
    .await
}
