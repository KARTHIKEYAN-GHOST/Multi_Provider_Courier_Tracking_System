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

use sha2::{Digest, Sha256};

use super::{
    charter,
    credentials::{Audit, audit},
};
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
/// The path a first run walks from start to end (12 §4, kind `happy`).
pub const HAPPY_PATH: &str = "P-happy";
/// Suspected paths a task keeps at most (the script-writer's guesses).
pub const MAX_HYPOTHESES: i64 = 50;
/// G4: no stage slower than this many times its recording (12 §7.3). Below the floor a
/// difference is the network's, not the script's.
pub const MAX_STAGE_SLOWDOWN: i64 = 2;
pub const SLOWDOWN_FLOOR_MS: i64 = 2_000;
/// G5, probation exit (12 §8).
pub const PROBATION_RUNS: i64 = 20;
pub const PROBATION_AGENT_FREE_PERCENT: i64 = 90;
/// A live-proven path not seen for this long is stale (12 §4).
pub const STALE_AFTER_DAYS: i32 = 180;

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
    /// G0: the owner signs the charter (`charter::check`); `ref` may name where it is kept.
    Charter {
        charter: Value,
        reference: Option<String>,
    },
    /// G2, answered "no more paths": straight to offline replay.
    SkipExploration,
    /// G3: the offline gate is green (`ref` names the CI build).
    OfflinePassed {
        reference: String,
    },
    /// G4: promotion, with the owner's sign-off (the caller).
    Promote,
    /// G5: the task leaves its probation.
    ExitProbation,
    /// A path is never scripted: people only (12 §4).
    BanPath {
        path_id: String,
    },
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
    /// Whether the task was started under a checked charter (Phase 12). An older one keeps the
    /// gate criteria it was started under.
    chartered: bool,
    on_probation: bool,
}

async fn lock(conn: &mut PgConnection, key: &str) -> Result<Option<Locked>, sqlx::Error> {
    let row: Option<(String, String, i32, bool, bool)> = sqlx::query_as(
        "SELECT state, risk_class, failed_recordings,
                EXISTS (SELECT 1 FROM daf_charters c WHERE c.task_key = l.task_key),
                probation_passed_at IS NULL
           FROM daf_task_lifecycle l
          WHERE task_key = $1 FOR UPDATE OF l",
    )
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(
        row.map(|(state, risk, failed, chartered, on_probation)| Locked {
            state,
            risk: Risk::parse(&risk).unwrap_or(Risk::B),
            failed,
            chartered,
            on_probation,
        }),
    )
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
        "UPDATE daf_task_lifecycle SET state = $2,
                since = CASE WHEN state = $2 THEN since ELSE now() END,
                probation_passed_at = CASE WHEN $2 = 'production' AND state <> 'production'
                                           THEN NULL ELSE probation_passed_at END,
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
        Step::Charter {
            reference: Some(reference),
            ..
        }
        | Step::OfflinePassed { reference }
        | Step::Degrade { reference } => {
            if let Err(error) = reference_ok(reference) {
                return Ok(Err(error));
            }
        }
        Step::BanPath { path_id } if !valid_path_id(path_id) => {
            return Ok(Err(LifecycleError::Invalid(
                "pathId",
                "P- and a name".into(),
            )));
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
        Step::Charter { charter, reference } if state == "proposed" => {
            let kept = match charter::check(&charter, key, task.risk.id()) {
                Ok(kept) => kept,
                Err((field, why)) => return Ok(Err(LifecycleError::Invalid(field, why))),
            };
            let digest = sign_charter(&mut tx, key, &kept, &by).await?;
            (
                "recording",
                Some("G0"),
                vec![
                    criterion("charter_complete", digest, true),
                    criterion("terms_confirmed", true, true),
                    criterion(
                        "official_channel_check",
                        kept["officialChannelCheck"]["result"].clone(),
                        true,
                    ),
                    criterion("charter_signed", true, true),
                ],
                reference,
            )
        }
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
            let criteria = g3_criteria(&mut tx, key, task.chartered).await?;
            if criteria.iter().any(|c| !c.pass) {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G3",
                    criteria,
                }));
            }
            script_paths(&mut tx, key).await?;
            ("supervised", Some("G3"), criteria, Some(reference))
        }
        Step::Promote if state == "supervised" => {
            let criteria = g4_criteria(&mut tx, key, task.risk, task.chartered).await?;
            if criteria.iter().any(|c| !c.pass) {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G4",
                    criteria,
                }));
            }
            // The clean supervised runs walked the script's main path with no agent.
            sqlx::query(
                "UPDATE daf_path_inventory SET state = 'live_proven', updated_at = now(),
                        last_seen_at = now()
                  WHERE task_key = $1 AND path_id = $2 AND state = 'scripted'",
            )
            .bind(key)
            .bind(HAPPY_PATH)
            .execute(&mut *tx)
            .await?;
            ("production", Some("G4"), criteria, None)
        }
        Step::ExitProbation if state == "production" && task.on_probation => {
            let criteria = probation_criteria(&mut tx, key).await?;
            if criteria.iter().any(|c| !c.pass) {
                return Ok(Err(LifecycleError::GateFailed {
                    gate: "G5",
                    criteria,
                }));
            }
            sqlx::query(
                "UPDATE daf_task_lifecycle SET probation_passed_at = now() WHERE task_key = $1",
            )
            .bind(key)
            .execute(&mut *tx)
            .await?;
            (state, Some("G5"), criteria, None)
        }
        Step::BanPath { path_id } if state != "retired" => {
            let next = ban_path(&mut tx, key, &path_id, state, &by).await?;
            (next, None, vec![], Some(format!("ban:{path_id}")))
        }
        Step::Degrade { reference } if state == "production" => {
            // The site changed under the script: what was proven live is to be seen again.
            sqlx::query(
                "UPDATE daf_path_inventory SET state = 'stale', updated_at = now()
                  WHERE task_key = $1 AND state = 'live_proven'",
            )
            .bind(key)
            .execute(&mut *tx)
            .await?;
            (
                "degraded",
                Some("G5"),
                vec![criterion("drift_trigger", true, false)],
                Some(reference),
            )
        }
        // An incomplete recording, or a script that fails its offline gate, is answered with
        // another recording (12 §5.1), never with a look at the live site.
        Step::Rerecord if matches!(state, "degraded" | "synthesising" | "offline_replay") => {
            refuse_open_explorations(&mut tx, key, &by).await?;
            ("recording", None, vec![], None)
        }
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

/// Keeps the signed charter (written once). Returns its digest.
async fn sign_charter(
    conn: &mut PgConnection,
    key: &str,
    charter: &Value,
    by: &str,
) -> Result<String, sqlx::Error> {
    let hash = Sha256::digest(charter.to_string().as_bytes());
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let digest = format!("sha256:{hex}");
    sqlx::query(
        "INSERT INTO daf_charters (task_key, charter, digest, signed_by) VALUES ($1, $2, $3, $4)",
    )
    .bind(key)
    .bind(charter)
    .bind(&digest)
    .bind(by)
    .execute(&mut *conn)
    .await?;
    Ok(digest)
}

/// The successful recordings of the task's current cycle (since it last entered `recording`).
const CYCLE_RECORDINGS: &str = "
    SELECT r.rec_id, r.repair_id, r.purpose, r.g1_passed, r.counts, r.created_at FROM daf_recordings r
     WHERE r.task_key = $1 AND r.outcome = 'success'
       AND r.created_at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                      WHERE task_key = $1 AND to_state = 'recording'
                                        AND from_state IS DISTINCT FROM 'recording'), '-infinity')";

/// G3 (spec 12 §7.1), from what the Engine recorded: every successful recording of this cycle
/// passed G1 and no exploration is open; and, for a task with a charter, every one of them has
/// a complete coverage map (each procedure step and each recorded action tied to a handler),
/// the build of the latest recording (an exploration aside) was merged (its CI passed), and the recording timed its actions.
async fn g3_criteria(
    conn: &mut PgConnection,
    key: &str,
    chartered: bool,
) -> Result<Vec<Criterion>, sqlx::Error> {
    let (recordings, not_g1, not_mapped, merged, baseline): (i64, i64, i64, bool, Option<i64>) =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH cycle AS ({CYCLE_RECORDINGS})
             SELECT count(*), count(*) FILTER (WHERE NOT c.g1_passed),
                    count(*) FILTER (WHERE s.passed IS NOT TRUE),
                    coalesce((array_agg(t.merged_at IS NOT NULL ORDER BY c.created_at DESC)
                              FILTER (WHERE c.purpose <> 'exploration'))[1], false),
                    max((c.counts->>'systemMs')::bigint)
               FROM cycle c
               LEFT JOIN daf_syntheses s ON s.rec_id = c.rec_id
               LEFT JOIN repair_tasks t ON t.id = c.repair_id"
        )))
        .bind(key)
        .fetch_one(&mut *conn)
        .await?;
    let open = open_explorations(&mut *conn, key).await?;
    let mut criteria = vec![
        criterion("recordings", recordings, recordings > 0),
        criterion("every_bundle_passed_g1", not_g1 == 0, not_g1 == 0),
        criterion("explorations_settled", open == 0, open == 0),
    ];
    if chartered {
        criteria.extend([
            criterion(
                "every_bundle_replayed",
                recordings - not_mapped,
                recordings > 0 && not_mapped == 0,
            ),
            criterion("build_merged", merged, merged),
            criterion("duration_baseline", baseline, baseline.is_some()),
        ]);
    }
    Ok(criteria)
}

/// G3 passed: the paths this cycle's recordings observed have their handlers (12 §4). A
/// repair's own path waits for G6.
async fn script_paths(conn: &mut PgConnection, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE daf_path_inventory p SET state = 'scripted', updated_at = now()
          WHERE p.task_key = $1 AND p.state = 'observed' AND p.repair_id IS NULL
            AND p.rec_id IN (SELECT c.rec_id FROM ({CYCLE_RECORDINGS}) c)"
    )))
    .bind(key)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn open_explorations(conn: &mut PgConnection, key: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM daf_explorations
          WHERE task_key = $1 AND state IN ('requested', 'approved')",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await
}

/// G4 (spec 12 §7.3): per request type, the last N supervised runs are clean (no agent action,
/// no human override, logout verified, accepted), and the first run was accepted. The caller is
/// the owner's sign-off.
async fn g4_criteria(
    conn: &mut PgConnection,
    key: &str,
    risk: Risk,
    chartered: bool,
) -> Result<Vec<Criterion>, sqlx::Error> {
    let required = risk.runs_required();
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT request_type,
                agent_actions = 0 AND NOT human_override AND logout_verified AND accepted,
                logout_verified
           FROM daf_supervised_runs WHERE task_key = $1
            AND at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                       WHERE task_key = $1 AND to_state = 'supervised'
                       AND (from_state IS DISTINCT FROM 'supervised' OR gate = 'G6')), '-infinity')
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
                                       WHERE task_key = $1 AND to_state = 'supervised'
                       AND (from_state IS DISTINCT FROM 'supervised' OR gate = 'G6')), '-infinity')
              ORDER BY request_type, at, job_id) AS first",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    // Under a charter, every request type it names; else the types that were run.
    let charter_types = charter_request_types(&mut *conn, key).await?;
    let mut types: Vec<&str> = match &charter_types {
        Some(named) => named.iter().map(String::as_str).collect(),
        None => rows.iter().map(|r| r.0.as_str()).collect(),
    };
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
    let mut criteria = vec![
        criterion(
            "clean_supervised_runs",
            i64::try_from(fewest).unwrap_or(0),
            fewest >= required,
        ),
        criterion("required", i64::try_from(required).unwrap_or(0), true),
        criterion("first_run_accepted", first_accepted, first_accepted),
        criterion("logout_verified", logouts, logouts),
        criterion("owner_sign_off", true, true),
    ];
    if chartered {
        criteria.extend(measured_criteria(&mut *conn, key, required).await?);
    }
    Ok(criteria)
}

/// The request types the task's charter names; None for a task without a charter.
async fn charter_request_types(
    conn: &mut PgConnection,
    key: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT ARRAY(SELECT jsonb_array_elements_text(charter->'requestTypes'))
           FROM daf_charters WHERE task_key = $1",
    )
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
}

/// G4's measured part, over the latest `required` supervised runs of each request type: no
/// answer of a person was sent twice, and no lookup was slower than twice its recording.
async fn measured_criteria(
    conn: &mut PgConnection,
    key: &str,
    required: usize,
) -> Result<Vec<Criterion>, sqlx::Error> {
    let (runs, measured, slowest, submits): (i64, i64, Option<i64>, i64) = sqlx::query_as(
        "WITH evidence AS (
             SELECT job_id FROM (
                 SELECT job_id, row_number() OVER (PARTITION BY request_type
                                                   ORDER BY at DESC, job_id) AS n
                   FROM daf_supervised_runs WHERE task_key = $1
                    AND at >= coalesce((SELECT max(at) FROM daf_lifecycle_events
                                         WHERE task_key = $1 AND to_state = 'supervised'
                       AND (from_state IS DISTINCT FROM 'supervised' OR gate = 'G6')),
                                       '-infinity')) x
              WHERE n <= $2),
         timed AS (
             -- The lookup stage of the run's last attempt, without a person's waiting time;
             -- the worker's own measure when the telemetry has none.
             SELECT coalesce(
                        (SELECT sum((t.event->'data'->>'durMs')::bigint)::bigint
                           FROM telemetry_events t
                          WHERE t.run_id = e.job_id AND t.type = 'stage.ended'
                            AND t.event->>'stage' = 'lookup'
                            AND (t.event->>'attempt')::int = j.attempt),
                        (SELECT (l.metrics->>'duration_ms')::bigint
                           FROM job_attempts a
                           JOIN adapter_execution_logs l
                             ON l.execution_id = a.accepted_execution_id
                          WHERE a.job_id = j.id AND a.attempt = j.attempt
                            AND l.metrics->>'duration_ms' ~ '^[0-9]{1,9}$')) AS ms
               FROM evidence e JOIN tracking_jobs j ON j.id = e.job_id)
         SELECT (SELECT count(*) FROM evidence), count(ms), max(ms),
                (SELECT coalesce(max(n), 0) FROM (
                     SELECT count(*) AS n FROM daf_submission_journal s
                       JOIN evidence e ON e.job_id = s.run_id
                      WHERE s.phase = 'intent' GROUP BY s.idempotency_key) k)
           FROM timed",
    )
    .bind(key)
    .bind(i64::try_from(required).unwrap_or(5))
    .fetch_one(&mut *conn)
    .await?;
    let baseline: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT max((c.counts->>'systemMs')::bigint) FROM ({CYCLE_RECORDINGS}) c"
    )))
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    let in_time = match (baseline, slowest) {
        (Some(base), Some(ms)) if runs > 0 && measured == runs => {
            ms <= base
                .saturating_mul(MAX_STAGE_SLOWDOWN)
                .max(SLOWDOWN_FLOOR_MS)
        }
        _ => false,
    };
    Ok(vec![
        criterion("irreversible_at_most_once", submits, submits <= 1),
        criterion(
            "stage_durations",
            json!({"slowestMs": slowest, "baselineMs": baseline}),
            in_time,
        ),
    ])
}

/// G5, probation exit (12 §8): since the task was promoted, 20 finished lookups, 90% of them
/// with no agent, and a proven fix after every failure that was the program's.
async fn probation_criteria(
    conn: &mut PgConnection,
    key: &str,
) -> Result<Vec<Criterion>, sqlx::Error> {
    let (runs, agent_free, open_defects): (i64, i64, i64) = sqlx::query_as(
        "WITH entered AS (
             SELECT coalesce(max(at), '-infinity') AS at FROM daf_lifecycle_events
              WHERE task_key = $1 AND to_state = 'production'
                AND from_state IS DISTINCT FROM 'production'),
         runs AS (
             SELECT j.id, j.completed_at, j.last_error_class::text AS code, j.status::text AS status,
                    j.run_state = 'agent_review_required'
                    OR EXISTS (SELECT 1 FROM daf_handoffs h
                                WHERE h.job_id = j.id AND h.event = 'enqueued') AS agent
               FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id, entered
              WHERE a.key = $1 AND j.status IN ('COMPLETED', 'FAILED')
                AND j.created_at >= entered.at)
         SELECT count(*), count(*) FILTER (WHERE NOT coalesce(agent, false)),
                count(*) FILTER (
                    WHERE status = 'FAILED'
                      AND (telemetry_category(code) = 'program' OR coalesce(agent, false))
                      AND NOT EXISTS (
                          SELECT 1 FROM daf_repair_records r
                            JOIN repair_tasks t ON t.id = r.repair_id
                           WHERE r.adapter_key = $1 AND r.fail_before_pass_after
                             AND t.merged_at >= runs.completed_at
                             AND (r.fingerprint = telemetry_digest12(code || '|lookup|' || $1)
                                  OR EXISTS (SELECT 1 FROM unnest(r.handoff_keys) k
                                              WHERE k LIKE runs.id::text || ':%'))))
           FROM runs",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    let percent = if runs == 0 {
        0
    } else {
        agent_free * 100 / runs
    };
    Ok(vec![
        criterion("production_runs", runs, runs >= PROBATION_RUNS),
        criterion(
            "agent_free_percent",
            percent,
            percent >= PROBATION_AGENT_FREE_PERCENT,
        ),
        criterion(
            "defects_without_regression",
            open_defects,
            open_defects == 0,
        ),
    ])
}

/// Bans a path (12 §4: never scripted, people only). Explorations still open that name it end:
/// nothing more is spent on them. Returns the task's state after (it moves on when it waited
/// only for those).
async fn ban_path<'a>(
    conn: &mut PgConnection,
    key: &str,
    path: &str,
    state: &'a str,
    by: &str,
) -> Result<&'a str, sqlx::Error> {
    let open: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, state FROM daf_explorations
          WHERE task_key = $1 AND state IN ('requested', 'approved')
            AND items @> jsonb_build_array(jsonb_build_object('pathId', $2::text))
          ORDER BY id FOR UPDATE",
    )
    .bind(key)
    .bind(path)
    .fetch_all(&mut *conn)
    .await?;
    let ended = !open.is_empty();
    for (id, was) in open {
        if was == "requested" {
            close_unapproved(&mut *conn, key, id, "refused", by).await?;
        } else {
            expire_approved(&mut *conn, key, id).await?;
        }
    }
    sqlx::query(
        "INSERT INTO daf_path_inventory (task_key, path_id, state, origin) VALUES ($1, $2, 'banned', 'owner')
         ON CONFLICT (task_key, path_id) DO UPDATE SET state = 'banned', updated_at = now()",
    )
    .bind(key)
    .bind(path)
    .execute(&mut *conn)
    .await?;
    let waited = state == "exploring" || (ended && state == "synthesising");
    if waited && open_explorations(&mut *conn, key).await? == 0 {
        return Ok("offline_replay");
    }
    Ok(state)
}

/// Ends an approved exploration whose budget may not be spent any more: the paths it was to
/// look at are only suspected again.
async fn expire_approved(conn: &mut PgConnection, key: &str, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE daf_explorations SET state = 'expired' WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    unexplored(&mut *conn, key, id).await
}

async fn unexplored(conn: &mut PgConnection, key: &str, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE daf_path_inventory SET state = 'hypothesised', updated_at = now()
          WHERE task_key = $1 AND origin = $2 AND state = 'approved_to_explore'",
    )
    .bind(key)
    .bind(format!("exploration:{id}"))
    .execute(&mut *conn)
    .await?;
    Ok(())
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
    if let Some(named) = charter_request_types(&mut tx, key).await?
        && !named.contains(&run.request_type)
    {
        return Ok(Err(LifecycleError::Invalid(
            "requestType",
            format!("one the charter names: {}", named.join(", ")),
        )));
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
            .all(|(k, v)| count_name(k) && v.as_i64().is_some_and(|n| n >= 0))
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
            add_path(
                &mut tx,
                &key,
                HAPPY_PATH,
                "observed",
                "first_run",
                Some(&summary.rec_id),
                None,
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
            } else {
                unexplored(&mut tx, &key, id).await?;
            }
            let open = open_explorations(&mut tx, &key).await?;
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

/// What the script-writer's session hands in for one recording (12 §5.2): counts of its
/// coverage map, and the paths it suspects but never saw.
#[derive(Debug, Clone)]
pub struct SynthesisSummary {
    pub rec_id: String,
    pub steps_total: i32,
    pub steps_mapped: i32,
    pub actions_total: i32,
    pub actions_mapped: i32,
    pub suspected: Vec<String>,
}

/// Keeps a coverage map's counts (G3 reads them) and lists the suspected paths as
/// `hypothesised`. `Ok(None)`: the claim is not current, or the courier has no lifecycle.
pub async fn record_synthesis(
    pool: &PgPool,
    repair_id: Uuid,
    claim: Uuid,
    summary: SynthesisSummary,
) -> Outcome<Option<bool>> {
    let pairs = [
        (summary.steps_mapped, summary.steps_total),
        (summary.actions_mapped, summary.actions_total),
    ];
    if pairs
        .iter()
        .any(|(mapped, total)| *mapped < 0 || mapped > total || *total > 10_000)
    {
        return Ok(Err(LifecycleError::Invalid(
            "counts",
            "mapped is at most the total".into(),
        )));
    }
    if summary.suspected.len() > 10 || !summary.suspected.iter().all(|p| valid_path_id(p)) {
        return Ok(Err(LifecycleError::Invalid(
            "suspected",
            "up to 10 pathIds (P-...)".into(),
        )));
    }
    let mut tx = pool.begin().await?;
    let Some(key) = claimed_task(&mut tx, repair_id, claim).await? else {
        return Ok(Ok(None));
    };
    if lock(&mut tx, &key).await?.is_none() {
        return Ok(Ok(None));
    }
    // The claim's own recording only.
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_recordings
                         WHERE rec_id = $1 AND task_key = $2 AND repair_id = $3)",
    )
    .bind(&summary.rec_id)
    .bind(&key)
    .bind(repair_id)
    .fetch_one(&mut *tx)
    .await?;
    if !own {
        return Ok(Err(LifecycleError::NotFound("recording")));
    }
    sqlx::query(
        "INSERT INTO daf_syntheses (rec_id, task_key, repair_id, steps_total, steps_mapped,
                                    actions_total, actions_mapped)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (rec_id) DO UPDATE
            SET steps_total = EXCLUDED.steps_total, steps_mapped = EXCLUDED.steps_mapped,
                actions_total = EXCLUDED.actions_total, actions_mapped = EXCLUDED.actions_mapped,
                at = now()
          WHERE NOT daf_syntheses.passed",
    )
    .bind(&summary.rec_id)
    .bind(&key)
    .bind(repair_id)
    .bind(summary.steps_total)
    .bind(summary.steps_mapped)
    .bind(summary.actions_total)
    .bind(summary.actions_mapped)
    .execute(&mut *tx)
    .await?;
    let passed: bool = sqlx::query_scalar("SELECT passed FROM daf_syntheses WHERE rec_id = $1")
        .bind(&summary.rec_id)
        .fetch_one(&mut *tx)
        .await?;
    for path in &summary.suspected {
        let known: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM daf_path_inventory
              WHERE task_key = $1 AND state = 'hypothesised'",
        )
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
        if known >= MAX_HYPOTHESES {
            break;
        }
        add_path(
            &mut tx,
            &key,
            path,
            "hypothesised",
            "synthesis_hypothesis",
            None,
            None,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Ok(Some(passed)))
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
    // 12 §4: an observation counts for a path that was suspected, approved, observed or stale;
    // never against the owner's word (refused, banned) nor for a scripted one. Only the owner's
    // own approval lifts a refusal, and only a suspected path is refused.
    sqlx::query(
        "INSERT INTO daf_path_inventory (task_key, path_id, state, origin, rec_id, repair_id,
                                         last_seen_at)
         VALUES ($1, $2, $3, $4, $5, $6, CASE WHEN $3 = 'observed' THEN now() END)
         ON CONFLICT (task_key, path_id) DO UPDATE
            SET state = EXCLUDED.state, origin = EXCLUDED.origin, rec_id = EXCLUDED.rec_id,
                repair_id = EXCLUDED.repair_id, updated_at = now(),
                last_seen_at = coalesce(EXCLUDED.last_seen_at, daf_path_inventory.last_seen_at)
          WHERE CASE EXCLUDED.state
                    WHEN 'observed' THEN daf_path_inventory.state IN
                        ('hypothesised', 'approved_to_explore', 'observed', 'stale')
                    WHEN 'approved_to_explore' THEN daf_path_inventory.state IN
                        ('hypothesised', 'refused')
                    WHEN 'refused' THEN daf_path_inventory.state = 'hypothesised'
                    ELSE false END",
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
    let stance: Option<String> = sqlx::query_scalar(
        "SELECT charter->>'explorationStance' FROM daf_charters WHERE task_key = $1",
    )
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    if stance.as_deref() == Some("none") {
        return Ok(Err(LifecycleError::Invalid(
            "items",
            "the charter allows no exploration".into(),
        )));
    }
    let banned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_path_inventory
                         WHERE task_key = $1 AND state = 'banned' AND path_id = ANY($2))",
    )
    .bind(&key)
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    if banned {
        return Ok(Err(LifecycleError::Invalid(
            "items",
            "a path the owner banned is never explored".into(),
        )));
    }
    let open = open_explorations(&mut tx, &key).await?;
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
    for path in &ids {
        add_path(
            &mut tx,
            &key,
            path,
            "hypothesised",
            &format!("exploration:{id}"),
            None,
            None,
        )
        .await?;
    }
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
    for path in &approve {
        add_path(
            &mut tx,
            &key,
            path,
            "approved_to_explore",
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

/// A task that waited for explorations, with none left open, goes on to offline replay (from
/// `synthesising`: G2's "no").
async fn settle_waiting(
    conn: &mut PgConnection,
    key: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    if !matches!(state, "synthesising" | "exploring") {
        return Ok(());
    }
    if open_explorations(&mut *conn, key).await? == 0 {
        let criteria = vec![criterion("explore_more_paths", false, true)];
        change(
            &mut *conn,
            key,
            Some(state),
            "offline_replay",
            (state == "synthesising").then_some("G2"),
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
            expire_approved(&mut tx, &key, id).await?;
            if task.state == "exploring" {
                settle_waiting(&mut tx, &key, &task.state).await?;
            }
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
            expire_approved(&mut tx, &key, id).await?;
            // An exploring task whose last approved budget expired unused goes on.
            let open = open_explorations(&mut tx, &key).await?;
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

/// Moves paths on by time and live evidence (12 §4): a repaired path whose fix was seen working
/// with no agent is live-proven; a live-proven one not seen for 180 days is stale. Returns how
/// many moved.
pub async fn settle_paths(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let proven = sqlx::query(
        "UPDATE daf_path_inventory p SET state = 'live_proven', updated_at = now(),
                last_seen_at = greatest(p.last_seen_at, j.completed_at)
           FROM daf_repair_records r JOIN tracking_jobs j ON j.id = r.first_live_proof_run_id
          WHERE p.state = 'scripted' AND p.repair_id = r.repair_id
            AND r.adapter_key = p.task_key",
    )
    .execute(pool)
    .await?
    .rows_affected();
    // The main path is seen by every lookup that finished with no agent. Looked up only for one
    // about to go stale.
    sqlx::query(
        "UPDATE daf_path_inventory p SET last_seen_at = s.at
           FROM (SELECT i.task_key,
                        (SELECT max(j.completed_at)
                           FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id
                          WHERE a.key = i.task_key AND j.status = 'COMPLETED'
                            AND j.run_state IS DISTINCT FROM 'agent_review_required'
                            AND j.completed_at >= now() - make_interval(days => $2)
                            AND NOT EXISTS (SELECT 1 FROM daf_handoffs h
                                             WHERE h.job_id = j.id AND h.event = 'enqueued')) AS at
                   FROM daf_path_inventory i
                  WHERE i.path_id = $1 AND i.state = 'live_proven'
                    AND i.last_seen_at < now() - make_interval(days => $2)) s
          WHERE p.task_key = s.task_key AND p.path_id = $1 AND s.at IS NOT NULL",
    )
    .bind(HAPPY_PATH)
    .bind(STALE_AFTER_DAYS)
    .execute(pool)
    .await?;
    let stale = sqlx::query(
        "UPDATE daf_path_inventory SET state = 'stale', updated_at = now()
          WHERE state = 'live_proven' AND last_seen_at < now() - make_interval(days => $1)",
    )
    .bind(STALE_AFTER_DAYS)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(proven + stale)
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
        if let Err(error) = settle_paths(&pool).await {
            tracing::warn!(error = %error, "path inventory sweep failed");
        }
    }
}

/// A task's lifecycle for the admin API: state, recent events, recordings, paths, explorations.
pub async fn view(pool: &PgPool, key: &str) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<(String, String, i32, String, bool)> = sqlx::query_as(
        "SELECT state, risk_class, failed_recordings, to_char(since AT TIME ZONE 'UTC',
                'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), probation_passed_at IS NULL
           FROM daf_task_lifecycle WHERE task_key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some((state, risk, failed, since, on_probation)) = row else {
        return Ok(None);
    };
    let charter: Option<Value> = sqlx::query_scalar(
        "SELECT charter || jsonb_build_object('digest', digest, 'approvedBy', signed_by,
                                              'approvedAt', signed_at)
           FROM daf_charters WHERE task_key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let probation = if state == "production" {
        let criteria = if on_probation {
            probation_criteria(&mut *pool.acquire().await?, key).await?
        } else {
            vec![]
        };
        json!({"passed": !on_probation, "criteria": criteria})
    } else {
        Value::Null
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
                  counts, created_at,
                  (SELECT s.passed FROM daf_syntheses s WHERE s.rec_id = daf_recordings.rec_id)
                      AS replayed
             FROM daf_recordings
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
        "since": since, "charter": charter, "probation": probation, "events": events,
        "recordings": recordings, "paths": paths,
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
