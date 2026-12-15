//! Any task a user asks for (DAF Phase 13): the general tasks of `tasks/`, their runs and
//! their results. Courier tracking is one task among them, with a path of its own
//! (`services::dispatch`); both use the same queue, retries, questions to a person, login
//! store, kill switch, breaker and telemetry.
//!
//! - [`register`]: when the Engine starts, every task of `tasks/` becomes a row the rest of the
//!   system works with. No task is named in this code.
//! - [`start`]: checks what was asked against what the task says it needs and starts a run, or
//!   says in plain words why not ([`TaskError`]).
//! - [`checked`] and [`store`]: a worker's result must have the shape the task promises; one
//!   that has not is a failure of the adapter, never shown as a result.
//! - [`RunRow::view`]: where a run stands, what it gave back, or why it could not be done.
//!
//! A run belongs to the person who asked: it is never shared with another user, as a public
//! shipment's lookup is, and never repeated by the system once it ended.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::deliveries::{self, Seen, Settings, Wanted};
use super::{dispatch, files};
use crate::db::{self, tracking};
use crate::domain::{ErrorClass, ExecutionStatus, JobOutcome, JobTrigger};
use crate::messaging::contracts::{JobResult, WorkerError};
use crate::task::general::{self, Definition, Request, Task};
use crate::task::schema::{self, Problem};
use crate::timestamp::Timestamp;

/// The most inputs of one run, as JSON text.
pub const MAX_INPUT_BYTES: usize = 32 * 1024;
/// Runs of one task one user may have under way at a time.
pub const MAX_ACTIVE_RUNS: i64 = 20;
/// The first retry waits the task's own back-off; none waits longer than this.
const RETRY_MAX_MS: i32 = 300_000;
const RESULT_GRACE_MS: i32 = 30_000;

// ------------------------------------------------------------------------- registration

/// What one reading of `tasks/` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Registered {
    pub tasks: Vec<String>,
    /// Directory and reason of each task that cannot be offered.
    pub refused: Vec<(String, String)>,
    /// Codes of tasks that were offered before and are in this release no more.
    pub withdrawn: Vec<String>,
}

/// Makes the general tasks of `root` the ones this system offers: each one's row and adapter
/// are written as its files say, and a task that is gone (or broken) is withdrawn. Its runs
/// stay readable. A row somebody switched off stays switched off.
pub async fn register(pool: &PgPool, root: &Path) -> anyhow::Result<Registered> {
    let (tasks, refused) = general::load_all(root)
        .map_err(|e| anyhow::anyhow!("the tasks in {} cannot be read: {e}", root.display()))?;
    let mut done = Registered {
        refused,
        ..Registered::default()
    };
    let topology = crate::messaging::topology::Topology::load().map_err(anyhow::Error::msg)?;
    for task in &tasks {
        // Without its queue every run would wait for a worker that can never get it.
        let queue = format!("adapter.{}.jobs", task.code());
        if !topology.queues.iter().any(|q| q.name == queue) {
            done.refused.push((
                task.definition.id.clone(),
                format!("its queue {queue} is not in contracts/topology.yaml"),
            ));
            continue;
        }
        let mut tx = pool.begin().await?;
        match register_one(&mut tx, task).await {
            Ok(None) => {
                // Somebody asked for it (DAF Phase 14): it is ready now.
                super::task_requests::installed(&mut tx, &task.code()).await?;
                tx.commit().await?;
                done.tasks.push(task.code());
            }
            Ok(Some(reason)) => {
                tx.rollback().await?;
                done.refused.push((task.definition.id.clone(), reason));
            }
            // A value the database refuses (an unknown credential kind) is that task's fault.
            Err(sqlx::Error::Database(e)) if e.is_check_violation() => {
                tx.rollback().await?;
                done.refused.push((
                    task.definition.id.clone(),
                    format!(
                        "a value is not allowed ({})",
                        e.constraint().unwrap_or("check")
                    ),
                ));
            }
            Err(error) => return Err(error.into()),
        }
    }
    done.withdrawn = sqlx::query_scalar(
        "UPDATE providers SET task_withdrawn_at = now(), updated_at = now()
          WHERE kind = 'task' AND task_withdrawn_at IS NULL AND NOT (code = ANY($1))
          RETURNING code",
    )
    .bind(&done.tasks)
    .fetch_all(pool)
    .await?;
    Ok(done)
}

/// Writes one task's rows; `Some(reason)` when its code belongs to something else.
async fn register_one(conn: &mut PgConnection, task: &Task) -> Result<Option<String>, sqlx::Error> {
    let code = task.code();
    let mode = if task.needs_login { "required" } else { "none" };
    let provider: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms,
                                requires_credential, credential_mode, credential_kinds,
                                min_dispatch_interval_ms, is_test, poll_interval_ms, kind,
                                task_definition)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, GREATEST($9, $10), $11, $12, $13, $14, $15, 0,
                 'task', $16)
         ON CONFLICT (code) DO UPDATE SET
             name = EXCLUDED.name, tracking_method = EXCLUDED.tracking_method,
             timeout_ms = EXCLUDED.timeout_ms, queue_wait_max_ms = EXCLUDED.queue_wait_max_ms,
             max_attempts = EXCLUDED.max_attempts, retry_base_ms = EXCLUDED.retry_base_ms,
             retry_max_ms = EXCLUDED.retry_max_ms,
             requires_credential = EXCLUDED.requires_credential,
             credential_mode = EXCLUDED.credential_mode,
             credential_kinds = EXCLUDED.credential_kinds,
             min_dispatch_interval_ms = EXCLUDED.min_dispatch_interval_ms,
             is_test = EXCLUDED.is_test, task_definition = EXCLUDED.task_definition,
             task_withdrawn_at = NULL, updated_at = now()
           WHERE providers.kind = 'task'
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(&code)
    .bind(&task.definition.title)
    .bind(task.method)
    .bind(task.timeout_ms)
    .bind(task.queue_wait_ms)
    .bind(RESULT_GRACE_MS)
    .bind(task.max_attempts)
    .bind(task.retry_base_ms)
    .bind(RETRY_MAX_MS)
    .bind(task.needs_login)
    .bind(mode)
    .bind(&task.credential_kinds)
    .bind(task.min_interval_ms)
    .bind(task.test)
    .bind(sqlx::types::Json(&task.definition))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(provider) = provider else {
        return Ok(Some(format!("a courier already has the code {code}")));
    };
    let adapter: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         VALUES ($1, $2, $3, $4, 'adapter.' || $3 || '.jobs')
         ON CONFLICT (key) DO UPDATE SET method = EXCLUDED.method, updated_at = now()
           WHERE adapters.provider_id = EXCLUDED.provider_id
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(provider)
    .bind(&code)
    .bind(task.method)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(adapter
        .is_none()
        .then(|| format!("another courier's adapter is already named {code}")))
}

// ---------------------------------------------------------------------------- the tasks

#[derive(Debug, sqlx::FromRow)]
struct TaskRow {
    id: Uuid,
    code: String,
    definition: sqlx::types::Json<Definition>,
    needs_login: bool,
    credential_kinds: Vec<String>,
    /// What its site asked a person for at a sign-in, by name (DAF Phase 18).
    login_fields: Option<Value>,
    breaker_until: Option<Timestamp>,
}

macro_rules! task_select {
    () => {
        "SELECT p.id, p.code, p.task_definition AS definition, p.requires_credential AS needs_login,
                p.credential_kinds, p.login_fields,
                CASE WHEN p.breaker_until > clock_timestamp() THEN p.breaker_until END
                    AS breaker_until
           FROM providers p
          WHERE p.kind = 'task' AND p.enabled AND p.task_withdrawn_at IS NULL"
    };
}

/// What a user is told of a task: what it does, and for each thing it does what it needs.
fn describe(row: &TaskRow) -> Value {
    let definition = &row.definition.0;
    json!({
        "task": row.code,
        "title": definition.title,
        "description": definition.description,
        "version": definition.version,
        "needs_login": row.needs_login,
        "credential_kinds": row.credential_kinds,
        // A login an organization's admin may store, so that no run has to ask for it.
        "login_fields": row.login_fields.as_ref().filter(|_| !row.needs_login),
        "requests": definition.requests.iter().map(|(name, request)| json!({
            "request": name,
            "title": request.title,
            "inputs": request.inputs,
            "result": request.result,
            "cannot_be_undone": request.once,
            "files": request.files.iter().map(|(artifact, file)| json!({
                "file": artifact,
                "title": file.rules.title,
                "type": file.container,
                "optional": file.rules.optional,
            })).collect::<Vec<_>>(),
            "deliver": request.deliver,
        })).collect::<Vec<_>>(),
    })
}

/// Every task offered, by code.
pub async fn list(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query_as::<_, TaskRow>(concat!(task_select!(), " ORDER BY p.code LIMIT 1000"))
        .fetch_all(pool)
        .await?;
    Ok(own_path()
        .into_iter()
        .chain(rows.iter().map(describe))
        .collect())
}

/// Courier tracking, the task with a path of its own: listed with the others, so a user sees
/// everything the system does in one place. `command`: how it is started.
fn own_path() -> Option<Value> {
    let m = crate::task::courier::load().ok()?;
    Some(json!({
        "task": general::code_of(&m.id),
        "title": "Courier tracking",
        "description": m.description,
        "version": m.version,
        "needs_login": false,
        "command": "track",
        "requests": m.request_types.iter().map(|(name, request)| json!({
            "request": name,
            "title": "Track a parcel",
            "inputs": request.parameters,
            "cannot_be_undone": false,
        })).collect::<Vec<_>>(),
    }))
}

pub async fn find(pool: &PgPool, given: &str) -> Result<Value, TaskError> {
    let mut conn = pool.acquire().await?;
    match task_row(&mut conn, given).await {
        Err(TaskError::OwnPath) => own_path().ok_or(TaskError::OwnPath),
        found => Ok(describe(&found?)),
    }
}

/// The task a user named, by its code or its id (`supplier-report`), in any letter case.
async fn task_row(conn: &mut PgConnection, given: &str) -> Result<TaskRow, TaskError> {
    // PostgreSQL stores no NUL: a name with one names nothing.
    let code = general::code_of(&given.trim().to_lowercase()).replace('\0', "\u{1}");
    let row = sqlx::query_as::<_, TaskRow>(concat!(task_select!(), " AND p.code = $1"))
        .bind(&code)
        .fetch_optional(&mut *conn)
        .await?;
    match row {
        Some(row) => Ok(row),
        None => {
            // A task that has a path of its own: say how it is used.
            if crate::task::courier::load().is_ok_and(|m| general::code_of(&m.id) == code) {
                return Err(TaskError::OwnPath);
            }
            let offered: Vec<String> = sqlx::query_scalar(
                "SELECT code FROM providers
                  WHERE kind = 'task' AND enabled AND task_withdrawn_at IS NULL
                  ORDER BY code LIMIT 50",
            )
            .fetch_all(&mut *conn)
            .await?;
            Err(TaskError::Unknown {
                given: crate::text::shown(&given.trim().chars().take(60).collect::<String>()),
                offered,
            })
        }
    }
}

// ------------------------------------------------------------------------------ a run

/// Why a run was not started, for the person who asked.
#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("{}", unknown_task(given, offered))]
    Unknown { given: String, offered: Vec<String> },
    #[error(
        "parcels are tracked with the command track (POST /v1/tracking-requests): give the courier and the number"
    )]
    OwnPath,
    #[error("{}", unknown_request(given.as_deref(), offered))]
    UnknownRequest {
        given: Option<String>,
        offered: Vec<String>,
    },
    #[error(
        "the inputs do not fit what this task needs: {}",
        schema::sentence(problems)
    )]
    Inputs {
        problems: Vec<Problem>,
        needs: Box<Value>,
    },
    #[error("the inputs are too large: at most {} KB together", MAX_INPUT_BYTES / 1024)]
    TooLarge,
    #[error("this task is paused by the platform's administrators; try again later")]
    Paused,
    #[error(
        "this task needs a login and none is stored: an organization's admin stores it once (login {code}), then run the task again"
    )]
    NeedsLogin { code: String, kinds: Vec<String> },
    #[error(
        "the site refused the stored login (wrong or changed password): an organization's admin must store a new one (login {code}), then run the task again"
    )]
    LoginRefused { code: String },
    #[error(
        "the stored login cannot be read any more (the system's encryption key was changed): an organization's admin must store it again (login {code}), then run the task again"
    )]
    LoginUnreadable { code: String },
    #[error("this task is being repaired; try again later")]
    UnderRepair,
    #[error(
        "the program that does this task was changed or restarted and did not pass its own checks, so it takes no work now; it tries again by itself every few minutes, and the administrators see why: try again later"
    )]
    NotChecked,
    #[error("the site this task uses could not be reached; it is tried again from {} UTC", until.minute())]
    Unreachable { until: Timestamp },
    #[error("{MAX_ACTIVE_RUNS} of your runs of this task are under way; wait until one has ended")]
    TooMany,
    #[error("this run is still under way; it can be removed once it has ended")]
    StillRunning,
    #[error("the result cannot be delivered: {0}")]
    CannotDeliver(String),
    #[error(
        "the files your runs gave take 1 GB together; remove runs you no longer need (or wait until their files are deleted)"
    )]
    TooManyFiles,
    #[error("there is no such delivery of this run that waits for your word")]
    NoDelivery,
    #[error("run not found")]
    RunNotFound,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn unknown_task(given: &str, offered: &[String]) -> String {
    let known = if offered.is_empty() {
        "no task is set up yet".to_string()
    } else {
        format!("these are: {}", offered.join(", "))
    };
    format!("this system has no task named {given}, so it cannot be done; {known}")
}

fn unknown_request(given: Option<&str>, offered: &[String]) -> String {
    let offered = offered.join(", ");
    match given {
        Some(given) => format!("this task does not do {given}; it does: {offered}"),
        None => format!("say which one: this task does {offered}"),
    }
}

pub struct NewRun<'a> {
    pub user_id: Uuid,
    pub organization_id: Option<Uuid>,
    /// The task's code or id.
    pub task: &'a str,
    /// Which of the things the task does; may be left out when it does one only.
    pub request: Option<&'a str>,
    pub inputs: Value,
    /// Where the result goes besides the API (DAF Phase 15).
    pub deliver: &'a [Wanted],
    /// What the operator set up for that.
    pub settings: &'a Settings,
    pub correlation_id: Uuid,
}

/// What was asked, checked.
pub(crate) struct Asked {
    pub provider_id: Uuid,
    pub request_type: String,
    pub request: Request,
    code: String,
    breaker_until: Option<Timestamp>,
    to: Vec<(general::Target, Option<String>)>,
}

/// Checks what is asked against what the task needs: the task and the request, the inputs, the
/// files, where the result goes. The same for a run asked now and for a schedule.
pub(crate) async fn asked(conn: &mut PgConnection, new: &NewRun<'_>) -> Result<Asked, TaskError> {
    let task = task_row(conn, new.task).await?;
    let (request_type, request) = pick(&task.definition.0, new.request)?;
    if new.inputs.to_string().len() > MAX_INPUT_BYTES {
        return Err(TaskError::TooLarge);
    }
    let mut problems = schema::validate(&request.inputs, &new.inputs);
    if problems.is_empty() {
        problems.extend(files::take_inputs(conn, new.user_id, request, &new.inputs).await?);
    }
    if !problems.is_empty() {
        return Err(TaskError::Inputs {
            problems,
            needs: Box::new(request.inputs.clone()),
        });
    }
    let to = deliveries::check(conn, new.settings, new.user_id, request, new.deliver)
        .await?
        .map_err(TaskError::CannotDeliver)?;
    Ok(Asked {
        provider_id: task.id,
        request_type: request_type.clone(),
        request: request.clone(),
        code: task.code.clone(),
        breaker_until: task.breaker_until,
        to,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Started {
    pub run_id: Uuid,
    /// False: the same thing was already under way for this user, and that run is returned.
    pub created: bool,
}

/// The request type meant, and what it needs.
fn pick<'d>(
    definition: &'d Definition,
    given: Option<&str>,
) -> Result<(&'d String, &'d Request), TaskError> {
    let requests: &BTreeMap<String, Request> = &definition.requests;
    let found = match given {
        Some(name) => requests.get_key_value(name),
        None if requests.len() == 1 => requests.iter().next(),
        None => None,
    };
    found.ok_or_else(|| TaskError::UnknownRequest {
        given: given.map(|g| crate::text::shown(&g.chars().take(60).collect::<String>())),
        offered: requests.keys().cloned().collect(),
    })
}

/// Starts a run, or says why it cannot be done. Everything is checked before anything is
/// stored: a refused run leaves nothing behind.
pub async fn start(pool: &PgPool, new: &NewRun<'_>) -> Result<Started, TaskError> {
    let mut tx = pool.begin().await?;
    let started = start_on(&mut tx, new).await?;
    tx.commit().await?;
    Ok(started)
}

/// [`start`] inside the caller's transaction, which is rolled back on an error.
pub(crate) async fn start_on(
    tx: &mut PgConnection,
    new: &NewRun<'_>,
) -> Result<Started, TaskError> {
    let task = asked(tx, new).await?;
    let (request_type, request) = (&task.request_type, &task.request);
    if super::kill_switch::paused(tx, &task.code).await?.is_some() {
        return Err(TaskError::Paused);
    }

    // The same thing asked twice (a double click, a retried call) is one run while the first
    // is under way. serde_json keeps object keys sorted, so the order typed does not matter.
    let key = hex::encode(Sha256::digest(
        json!([request_type, new.inputs]).to_string().as_bytes(),
    ));
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('runs:' || $1::text || ':' || $2::text, 0))",
    )
    .bind(new.user_id)
    .bind(task.provider_id)
    .execute(&mut *tx)
    .await?;
    let active: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT r.id, s.inputs_key = $3
           FROM tracking_requests r
           JOIN shipments s ON s.id = r.shipment_id
          WHERE r.user_id = $1 AND r.status = 'active' AND s.provider_id = $2
            AND s.inputs IS NOT NULL
            AND EXISTS (SELECT 1 FROM tracking_jobs j
                         WHERE j.shipment_id = s.id
                           AND j.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED'))
          ORDER BY r.id",
    )
    .bind(new.user_id)
    .bind(task.provider_id)
    .bind(&key)
    .fetch_all(&mut *tx)
    .await?;
    if let Some((run_id, _)) = active.iter().find(|(_, same)| *same) {
        // Somewhere else as well: added to the run, never a reason to do the thing twice.
        let shipment: Uuid =
            sqlx::query_scalar("SELECT shipment_id FROM tracking_requests WHERE id = $1")
                .bind(run_id)
                .fetch_one(&mut *tx)
                .await?;
        deliveries::plan(tx, shipment, new.user_id, &task.to).await?;
        return Ok(Started {
            run_id: *run_id,
            created: false,
        });
    }
    if !request.files.is_empty() && !files::room_for_more(tx, new.user_id).await? {
        return Err(TaskError::TooManyFiles);
    }
    if active.len() as i64 >= MAX_ACTIVE_RUNS {
        return Err(TaskError::TooMany);
    }

    let Some(mut target) = db::providers::dispatch_target_by_id(tx, task.provider_id).await? else {
        // Its adapter was switched off: nothing can do the work.
        return Err(TaskError::Paused);
    };
    // The organization's own login if it has one, else the platform's; the run itself is
    // always the user's alone.
    let scope = match db::providers::scope_for(tx, task.provider_id, new.organization_id).await? {
        scope if scope == "public" => format!("priv:user:{}", new.user_id),
        own => own,
    };
    let shipment_id = Uuid::now_v7();
    let reference = format!("RUN-{}", shipment_id.simple().to_string().to_uppercase());
    sqlx::query(
        "INSERT INTO shipments (id, provider_id, tracking_number, access_scope, number_key,
                                request_type, inputs, inputs_key)
         VALUES ($1, $2, $3, $4, lower($3), $5, $6, $7)",
    )
    .bind(shipment_id)
    .bind(task.provider_id)
    .bind(&reference)
    .bind(&scope)
    .bind(request_type)
    .bind(&new.inputs)
    .bind(&key)
    .execute(&mut *tx)
    .await
    .map_err(|error| match error {
        // PostgreSQL writes 1e300 with all its digits: far longer than it was typed.
        sqlx::Error::Database(e) if e.is_check_violation() => TaskError::TooLarge,
        other => other.into(),
    })?;
    target = db::providers::scoped(tx, target, shipment_id).await?;
    if target.login_refused() {
        return Err(TaskError::LoginRefused { code: task.code });
    }
    if target.blocked_reason().is_some() {
        // A login is there, but the Engine cannot decrypt it (DAF Phase 18).
        let unreadable: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM provider_credentials
                             WHERE provider_id = $1 AND organization_id IS NOT DISTINCT FROM $2
                               AND revoked_at IS NULL AND held_at IS NULL
                               AND unreadable_at IS NOT NULL)",
        )
        .bind(target.provider_id)
        .bind(db::providers::scope_organization(&scope))
        .fetch_one(&mut *tx)
        .await?;
        if unreadable {
            return Err(TaskError::LoginUnreadable { code: task.code });
        }
        return Err(TaskError::NeedsLogin {
            code: task.code,
            kinds: target.credential_kinds,
        });
    }
    if target.under_repair {
        return Err(TaskError::UnderRepair);
    }
    if super::preflight::failing(tx, task.provider_id).await? {
        return Err(TaskError::NotChecked);
    }
    if let Some(until) = task.breaker_until {
        return Err(TaskError::Unreachable { until });
    }
    if request.once {
        // What cannot be taken back is tried once (09 §3.5).
        target.max_attempts = 1;
    }
    let run_id = tracking::insert_request(tx, new.user_id, shipment_id, None)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    deliveries::plan(tx, shipment_id, new.user_id, &task.to).await?;
    dispatch::ensure_job(
        tx,
        &target,
        shipment_id,
        &reference,
        JobTrigger::Initial,
        new.correlation_id,
        Some(new.user_id),
    )
    .await?
    .ok_or(sqlx::Error::RowNotFound)?;
    tracing::info!(task = %target.provider_code, %run_id, "run started");
    Ok(Started {
        run_id,
        created: true,
    })
}

// --------------------------------------------------------------------------- the result

/// What the task promises for the run job `job_id` belongs to; `None` for a courier's lookup.
/// With it, the files this execution handed over (DAF Phase 15).
pub(crate) async fn run_of_job(
    conn: &mut PgConnection,
    job_id: Uuid,
    execution_id: Uuid,
) -> Result<Option<(Option<Request>, Vec<String>)>, sqlx::Error> {
    let found: Option<Option<sqlx::types::Json<Request>>> = sqlx::query_scalar(
        "SELECT p.task_definition->'requests'->s.request_type
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE j.id = $1 AND s.inputs IS NOT NULL",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(request) = found else {
        return Ok(None);
    };
    let given = files::handed_over(conn, job_id, execution_id).await?;
    Ok(Some((request.map(|r| r.0), given)))
}

/// A run's result as the system takes it: a SUCCESS whose result is missing or not of the
/// shape the task promises is a failure of the adapter (SCHEMA_DRIFT), which says where but
/// never quotes the value. `request`: None when this release no longer has the request type.
pub(crate) fn checked(request: Option<&Request>, given: &[String], p: &JobResult) -> JobResult {
    let mut p = p.clone();
    if p.outcome != JobOutcome::Success {
        return p;
    }
    let problem = match (&p.result, request) {
        (None, _) => Some("the adapter reported no result".to_string()),
        (Some(_), None) => Some("the task no longer offers what this run asked for".to_string()),
        (Some(result), Some(request)) => {
            let problems = schema::validate(&request.result, result);
            let missing = request
                .files
                .iter()
                .find(|(name, file)| !file.rules.optional && !given.contains(name));
            if !problems.is_empty() {
                Some(format!(
                    "the result does not have the shape the task promises: {}",
                    schema::sentence(&problems)
                ))
            } else {
                missing.map(|(name, _)| format!("the adapter handed over no file {name}"))
            }
        }
    };
    if let Some(problem) = problem {
        p.outcome = JobOutcome::Failure;
        p.result = None;
        p.raw_response = None;
        p.events.clear();
        p.error = Some(WorkerError {
            class: ErrorClass::SchemaDrift,
            message: problem.chars().take(2000).collect(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    p
}

/// Stores the accepted, checked result of a run.
pub(crate) async fn store(
    conn: &mut PgConnection,
    shipment_id: Uuid,
    p: &JobResult,
) -> Result<(), sqlx::Error> {
    let Some(result) = &p.result else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO task_results (job_id, shipment_id, result, sha256) VALUES ($1, $2, $3, $4)
         ON CONFLICT (job_id) DO NOTHING",
    )
    .bind(p.job_id)
    .bind(shipment_id)
    .bind(result)
    .bind(Sha256::digest(result.to_string().as_bytes()).as_slice())
    .execute(&mut *conn)
    .await?;
    files::settle(conn, p.job_id, Some(p.execution_id)).await
}

// ------------------------------------------------------------------------------ reading

#[derive(Debug, sqlx::FromRow)]
pub struct RunRow {
    pub id: Uuid,
    task: String,
    title: String,
    request_type: String,
    inputs: Value,
    created_at: Timestamp,
    purged: bool,
    once: bool,
    status: Option<ExecutionStatus>,
    outcome: Option<JobOutcome>,
    error_class: Option<ErrorClass>,
    error_message: Option<String>,
    next_attempt_at: Option<Timestamp>,
    completed_at: Option<Timestamp>,
    result: Option<Value>,
    files: Value,
    deliveries: sqlx::types::Json<Vec<Seen>>,
}

macro_rules! run_select {
    () => {
        "SELECT r.id, p.code AS task, p.name AS title, s.request_type, s.inputs, r.created_at,
                s.purged_at IS NOT NULL AS purged,
                COALESCE((p.task_definition->'requests'->s.request_type->>'once')::boolean, true)
                    AS once,
                j.status, j.outcome, j.last_error_class AS error_class,
                j.last_error_message AS error_message, j.next_attempt_at, j.completed_at,
                t.result,
                COALESCE((SELECT jsonb_agg(jsonb_build_object(
                              'id', f.id, 'file', f.artifact, 'name', f.name, 'type', f.container,
                              'size', f.size, 'sha256', encode(f.sha256, 'hex'),
                              'generated', f.generated, 'deleted', f.content IS NULL)
                              ORDER BY f.artifact)
                            FROM task_files f
                           WHERE f.shipment_id = s.id AND f.accepted_at IS NOT NULL), '[]') AS files,
                COALESCE((SELECT jsonb_agg(jsonb_build_object(
                              'id', d.id, 'target', d.target, 'recipient', d.recipient,
                              'status', d.status, 'receipt', d.receipt, 'error', d.last_error)
                              ORDER BY d.created_at, d.id)
                            FROM run_deliveries d WHERE d.shipment_id = s.id), '[]') AS deliveries
           FROM tracking_requests r
           JOIN shipments s ON s.id = r.shipment_id
           JOIN providers p ON p.id = s.provider_id
           LEFT JOIN LATERAL (SELECT * FROM tracking_jobs j WHERE j.shipment_id = s.id
                               ORDER BY j.created_at DESC, j.id DESC LIMIT 1) j ON true
           LEFT JOIN task_results t ON t.job_id = j.id
          WHERE s.inputs IS NOT NULL AND r.user_id = $1 AND r.status = 'active'"
    };
}

/// The caller's own run; anybody else's is as unknown as one that never was.
pub async fn run(pool: &PgPool, user_id: Uuid, run_id: Uuid) -> Result<RunRow, TaskError> {
    sqlx::query_as::<_, RunRow>(concat!(run_select!(), " AND r.id = $2"))
        .bind(user_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await?
        .ok_or(TaskError::RunNotFound)
}

/// Lets one execution of a run begin it, ever: `Some(true)` for the first to ask and
/// `Some(false)` for any other, whatever was restarted in between. `None` if it is not a run
/// this adapter has under way (an attempt the Engine closed is not begun any more: its user
/// was told how it ended).
pub async fn begin(
    pool: &PgPool,
    adapter_id: Uuid,
    job_id: Uuid,
    attempt: i32,
    execution_id: Uuid,
) -> Result<Option<bool>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let begun: Option<bool> = sqlx::query_scalar(
        "SELECT j.begun_at IS NOT NULL
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE j.id = $1 AND j.attempt = $2 AND j.adapter_id = $3
            AND j.status IN ('QUEUED', 'PROCESSING') AND s.inputs IS NOT NULL
          FOR UPDATE OF j",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(adapter_id)
    .fetch_optional(&mut *tx)
    .await?;
    if begun == Some(false) {
        sqlx::query(
            "UPDATE tracking_jobs SET begun_at = clock_timestamp(), begun_execution_id = $2
              WHERE id = $1",
        )
        .bind(job_id)
        .bind(execution_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(begun.map(|begun| !begun))
}

/// The shipment row of the caller's own run.
pub async fn shipment_of(pool: &PgPool, user_id: Uuid, run_id: Uuid) -> Result<Uuid, TaskError> {
    sqlx::query_scalar(
        "SELECT r.shipment_id FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
          WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active' AND s.inputs IS NOT NULL",
    )
    .bind(run_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .ok_or(TaskError::RunNotFound)
}

/// The caller's runs, newest first, before the run `before`.
pub async fn runs(
    pool: &PgPool,
    user_id: Uuid,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RunRow>, sqlx::Error> {
    sqlx::query_as::<_, RunRow>(concat!(
        run_select!(),
        " AND ($2::uuid IS NULL OR r.id < $2) ORDER BY r.id DESC LIMIT $3"
    ))
    .bind(user_id)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Removes an ended run from the caller's list; its data goes as retention says. One under way
/// is refused: the work cannot be called back, and a run nobody sees could still act.
pub async fn remove(pool: &PgPool, user_id: Uuid, run_id: Uuid) -> Result<(), TaskError> {
    let ended = run(pool, user_id, run_id)
        .await?
        .status
        .is_none_or(ExecutionStatus::is_terminal);
    if !ended {
        return Err(TaskError::StillRunning);
    }
    let mut tx = pool.begin().await?;
    let removed = sqlx::query(
        "UPDATE tracking_requests SET status = 'cancelled', cancelled_at = now(), updated_at = now()
          WHERE id = $1 AND user_id = $2 AND status = 'active'",
    )
    .bind(run_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if removed == 1 {
        // What was not sent yet is not sent any more.
        sqlx::query(
            "UPDATE run_deliveries SET status = 'dropped', last_error = 'the run was removed',
                    settled_at = clock_timestamp()
              WHERE status = 'waiting'
                AND shipment_id = (SELECT shipment_id FROM tracking_requests WHERE id = $1)",
        )
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        // Nobody can read its files any more, unless one is just being sent.
        sqlx::query(
            "DELETE FROM task_files f USING tracking_requests gone
              WHERE gone.id = $1 AND f.shipment_id = gone.shipment_id AND f.user_id = $2
                AND NOT EXISTS (SELECT 1 FROM tracking_requests r
                                 WHERE r.shipment_id = f.shipment_id AND r.status = 'active')
                AND NOT EXISTS (SELECT 1 FROM run_deliveries d
                                 WHERE d.shipment_id = f.shipment_id AND d.status = 'sending')",
        )
        .bind(run_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    } else {
        Err(TaskError::RunNotFound)
    }
}

/// Where a run stands, in one word and one sentence.
impl RunRow {
    fn stage(&self) -> (&'static str, String) {
        let Some(status) = self.status else {
            return ("failed", "The run was never started.".into());
        };
        match status {
            ExecutionStatus::Pending | ExecutionStatus::Queued => {
                ("waiting", "Waiting for a worker to start it.".into())
            }
            ExecutionStatus::Processing => ("running", "Being done now.".into()),
            ExecutionStatus::WaitingForOtp | ExecutionStatus::WaitingForCaptcha => (
                "needs_answer",
                "The site asks a question; it goes on once it is answered.".into(),
            ),
            ExecutionStatus::Retrying => (
                "waiting",
                format!(
                    "It did not work this time ({}); it is tried again by itself.",
                    self.why()
                ),
            ),
            ExecutionStatus::Completed if self.outcome == Some(JobOutcome::NotFound) => (
                "nothing_found",
                "Done: the site has nothing for these inputs.".into(),
            ),
            ExecutionStatus::Completed if self.purged => (
                "done",
                "Done. The result was deleted when its time to be kept ended.".into(),
            ),
            ExecutionStatus::Completed => match deliveries::standing(&self.deliveries.0) {
                Some((state, _, text)) => (state, text),
                None => (
                    "done",
                    deliveries::arrived(&self.deliveries.0)
                        .map_or("Done.".into(), |text| format!("Done. {text}")),
                ),
            },
            _ if self.error_class == Some(ErrorClass::NotPossible) => (
                "not_possible",
                format!("This cannot be done: {}", self.why()),
            ),
            _ => {
                let mut text = format!("It could not be done: {}.", self.why());
                if self.may_have_been_done() {
                    text.push_str(
                        " It may have been done all the same, and it cannot be taken back: check \
                         before you run it again.",
                    );
                }
                ("failed", text)
            }
        }
    }

    /// A failure of something that cannot be taken back. Only the adapter's own word that it
    /// is not possible rules out that it began: a worker may have started what the Engine,
    /// down or out of touch, closed as never started.
    fn may_have_been_done(&self) -> bool {
        self.once && self.error_class != Some(ErrorClass::NotPossible)
    }

    /// The reason in plain words.
    fn why(&self) -> String {
        use ErrorClass::*;
        let said = || {
            let text: String = self
                .error_message
                .iter()
                .flat_map(|m| m.chars())
                .take(500)
                .collect();
            crate::text::shown(&text)
        };
        match self.error_class {
            Some(NotPossible) => match said() {
                text if text.trim().is_empty() => "the task gives no reason".into(),
                text => text,
            },
            Some(NetworkTimeout | AdapterTimeout) => "the site did not answer in time".into(),
            Some(NetworkConnect) => "the site could not be reached".into(),
            Some(Http5xx) => "the site answered with an error of its own".into(),
            Some(RateLimited) => "the site asked to slow down".into(),
            Some(Blocked) => "the site refused the request".into(),
            Some(AuthInvalid) => "the site refused the login; a new one must be stored".into(),
            Some(AuthExpired) => "the site ended the login".into(),
            Some(ParseError | SchemaDrift | Internal) => {
                "the program that does this task did not work; the site may have changed".into()
            }
            Some(SessionLost | WorkerLost | DeliveryLimitExceeded) => {
                "the program that does this task stopped while it ran".into()
            }
            Some(QueueWaitExceeded) => "no worker for this task is running".into(),
            Some(InterventionExpired) => "nobody answered the site's question in time".into(),
            Some(ChallengeLimitExceeded) => "the site kept asking after several answers".into(),
            Some(AmbiguousLookup) => {
                "an answer was sent to the site and its reply was never seen".into()
            }
            Some(Disabled) => "the platform's administrators stopped this task".into(),
            Some(Unknown) | None => match said() {
                text if text.trim().is_empty() => "the reason is not known".into(),
                text => text,
            },
        }
    }

    pub fn view(&self) -> Value {
        let (state, message) = self.stage();
        json!({
            "id": self.id,
            "task": self.task,
            "title": self.title,
            "request": self.request_type,
            "inputs": self.inputs,
            "state": state,
            "ended": state != "delivering" && self.status.is_none_or(ExecutionStatus::is_terminal),
            "message": message,
            "error_class": self.error_class,
            "result": self.result,
            "files": self.files,
            "deliveries": self.deliveries.0,
            "next_try_at": self.next_attempt_at,
            "created_at": self.created_at,
            "ended_at": self.completed_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(class: Option<ErrorClass>, message: &str, once: bool) -> RunRow {
        RunRow {
            id: Uuid::nil(),
            task: "t".into(),
            title: "T".into(),
            request_type: "r".into(),
            inputs: json!({}),
            created_at: Timestamp::now(),
            purged: false,
            once,
            status: Some(ExecutionStatus::Failed),
            outcome: Some(JobOutcome::Failure),
            error_class: class,
            error_message: Some(message.into()),
            next_attempt_at: None,
            completed_at: None,
            result: None,
            files: json!([]),
            deliveries: sqlx::types::Json(Vec::new()),
        }
    }

    #[test]
    fn what_cannot_be_done_says_the_adapters_reason() {
        let (state, text) = failed(
            Some(ErrorClass::NotPossible),
            "the shop is closed\u{1b}[2J",
            true,
        )
        .stage();
        assert_eq!(state, "not_possible");
        assert_eq!(text, "This cannot be done: the shop is closed[2J");
    }

    #[test]
    fn every_failure_has_a_plain_reason_and_warns_only_when_it_may_have_acted() {
        for class in ErrorClass::ALL {
            for once in [false, true] {
                let (_, text) = failed(Some(class), "x", once).stage();
                assert!(text.len() > 20 && !text.contains('_'), "{class:?}: {text}");
                let never_began = class == ErrorClass::NotPossible;
                assert_eq!(
                    text.contains("check before"),
                    once && !never_began,
                    "{class:?}"
                );
            }
        }
    }
}
