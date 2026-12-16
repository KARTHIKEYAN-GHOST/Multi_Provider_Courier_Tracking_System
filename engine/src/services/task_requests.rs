//! DAF Phase 14: any need a person describes becomes a task the system runs by itself.
//!
//! 1. The person says what they need, in their own words ([`create`]). The AI repair service
//!    drafts the task (kind `draft_task`): what it does, what it needs, what it gives back and
//!    which sites it uses, or why it is not possible ([`drafted`]).
//! 2. The person is shown what the Engine read from that draft, and approves it with one
//!    example of each thing the task does ([`approve`]), or says what to change ([`revise`]).
//!    Nothing is built before.
//! 3. The AI builds the adapter (kind `new_task`) and tries it with the examples. Each result
//!    is checked here against the shape the person approved ([`trial_result`]) and is theirs to
//!    see at once. Something that cannot be undone is never done while building.
//! 4. The work goes through a pull request, as a courier's. Once it is merged and installed, the
//!    Engine registers the task ([`installed`]) and everybody can run it.
//! 5. When the task's adapter keeps failing later, it is repaired and tried with the same
//!    examples (`repairs::record_failure`).
//!
//! A request is its person's alone, like a run: nobody else reads it through the API.

use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    credentials::{Audit, audit},
    onboarding::{DEPLOY_WAIT_HOURS, public_host},
    repairs::{
        COURIER_UNREACHABLE_FAILURE, NETWORK_UNREACHABLE_FAILURE, TOKEN_CAP_FAILURE,
        alert_needs_person, valid_code,
    },
};
use crate::{
    task::{
        general::{self, Definition},
        schema::{self, Problem},
    },
    timestamp::Timestamp,
};

pub const MAX_NEED: usize = 4000;
pub const MAX_COMMENT: usize = 2000;
/// Requests of one person that are being drafted, approved or built at the same time, and
/// started in a day: each is paid work of the AI model.
pub const MAX_OPEN: i64 = 5;
pub const MAX_PER_DAY: i64 = 20;
/// The sites one task may use.
const MAX_HOSTS: usize = 5;
const MAX_EXAMPLE_BYTES: usize = 60 * 1024;
/// Tries of one draft or build that failed by themselves, and tries of any kind (the AI's day
/// used up, a site that did not answer), before the person is told that it failed.
const MAX_TRIES: i64 = 2;
const MAX_TRIES_OF_ANY_KIND: i64 = 12;

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("request not found")]
    NotFound,
    #[error("{0}")]
    Invalid(String),
    #[error(
        "{MAX_OPEN} of your requests are being worked on or wait for your approval; finish or remove one first"
    )]
    TooManyOpen,
    #[error("you have made {MAX_PER_DAY} requests in the last 24 hours; try again tomorrow")]
    TooManyToday,
    #[error("{0}")]
    NotNow(&'static str),
    #[error(
        "the example of {request} does not fit what the task needs: {}",
        schema::sentence(problems)
    )]
    Example {
        request: String,
        problems: Vec<Problem>,
        needs: Box<Value>,
    },
    #[error("give one example of each thing the task does: {}", missing.join(", "))]
    ExampleMissing { missing: Vec<String> },
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// What a person may write: no NUL (PostgreSQL stores none), not empty, not too long.
fn words(text: &str, what: &str, most: usize) -> Result<String, RequestError> {
    let text = text.replace('\0', "").trim().to_string();
    if text.is_empty() || text.chars().count() > most {
        return Err(RequestError::Invalid(format!(
            "{what}: between 1 and {most} characters"
        )));
    }
    Ok(text)
}

/// Takes a need and asks the AI for a draft.
pub async fn create(
    pool: &PgPool,
    user_id: Uuid,
    need: &str,
    site: Option<&str>,
) -> Result<Uuid, RequestError> {
    let need = words(need, "need", MAX_NEED)?;
    let site = match site.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(site) => Some(site_address(site)?),
    };
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, user_id).await?;
    let (open, today): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status IN ('drafting', 'waiting_for_approval', 'building')),
                count(*) FILTER (WHERE created_at > now() - interval '24 hours')
           FROM task_requests WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if open >= MAX_OPEN {
        return Err(RequestError::TooManyOpen);
    }
    if today >= MAX_PER_DAY {
        return Err(RequestError::TooManyToday);
    }
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO task_requests (id, user_id, need, site) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(user_id)
        .bind(&need)
        .bind(&site)
        .execute(&mut *tx)
        .await?;
    open_task(&mut tx, id).await?;
    tx.commit().await?;
    Ok(id)
}

/// One person's requests change one at a time: two sent together each counted the open ones
/// without the other.
async fn lock_user(conn: &mut PgConnection, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('task-requests:' || $1::text, 0))")
        .bind(user_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// The address of a public site, with https when no scheme was typed.
fn site_address(site: &str) -> Result<String, RequestError> {
    let invalid = || {
        RequestError::Invalid(
            "site: the address of a public website, for example https://www.example.com".into(),
        )
    };
    let url = if site.contains("://") {
        site.to_string()
    } else {
        format!("https://{site}")
    };
    if url.chars().count() > 500 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid());
    }
    match super::onboarding::host_of(&url) {
        Some(host) if public_host(&host) => Ok(url),
        _ => Err(invalid()),
    }
}

/// Asks the AI service for the next piece of work of a request being drafted or built.
async fn open_task(conn: &mut PgConnection, id: Uuid) -> Result<bool, sqlx::Error> {
    let task_id = Uuid::now_v7();
    let opened: Option<String> = sqlx::query_scalar(
        "INSERT INTO repair_tasks (id, kind, adapter_key, request, task_request_id)
         SELECT $2,
                CASE q.status WHEN 'drafting' THEN 'draft_task' ELSE 'new_task' END,
                -- Nothing has a name before the draft: the request's own id stands for it.
                CASE q.status WHEN 'drafting' THEN 'draft' || right(replace(q.id::text, '-', ''), 20)
                              ELSE q.code END,
                CASE q.status
                    WHEN 'drafting' THEN jsonb_strip_nulls(jsonb_build_object(
                        'need', q.need, 'site', q.site, 'comment', q.comment, 'draft', q.draft))
                    ELSE jsonb_build_object('spec', q.draft, 'examples', q.examples) END,
                q.id
           FROM task_requests q
          WHERE q.id = $1 AND q.status IN ('drafting', 'building')
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t WHERE t.task_request_id = q.id
                             AND (t.status IN ('pending', 'running')
                                  OR (t.status = 'published' AND t.kind = 'new_task')))
         ON CONFLICT DO NOTHING
         RETURNING kind",
    )
    .bind(id)
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(kind) = opened else {
        return Ok(false);
    };
    audit(
        conn,
        Audit {
            actor_type: "engine",
            action: "task_request.opened",
            allowed: true,
            details: Some(json!({ "task_request_id": id, "task_id": task_id, "kind": kind })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(true)
}

// ------------------------------------------------------------------- what the AI reports

/// What the AI service made of a need.
pub enum Draft<'a> {
    /// It cannot be done by this system, and why.
    NotPossible { reason: &'a str },
    /// The task's files as they will be in the repository, and the spec they were made from.
    Task {
        spec: &'a Value,
        task_json: &'a str,
        service_json: &'a str,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DraftTaken {
    Taken,
    /// No running draft under this claim.
    NoTask,
    /// Another task or courier has this code: the service takes another.
    CodeTaken,
    /// The Engine would refuse this task when it is installed: the reason, for the AI.
    Refused(String),
}

/// The running task of `kinds` under this claim, locked: its request and kind.
async fn claimed(
    conn: &mut PgConnection,
    task_id: Uuid,
    claim_token: Uuid,
    kinds: &[&str],
) -> Result<Option<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT task_request_id, kind FROM repair_tasks
          WHERE id = $1 AND status = 'running' AND claim_token = $2 AND kind = ANY($3)
            AND task_request_id IS NOT NULL
          FOR UPDATE",
    )
    .bind(task_id)
    .bind(claim_token)
    .bind(kinds)
    .fetch_optional(conn)
    .await
}

/// Takes the AI's draft. What the person is shown comes from the task's files as the Engine
/// reads them, by the same rules as when the task is installed.
pub async fn drafted(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    draft: &Draft<'_>,
) -> Result<DraftTaken, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some((request_id, _)) = claimed(&mut tx, task_id, claim_token, &["draft_task"]).await?
    else {
        return Ok(DraftTaken::NoTask);
    };
    match draft {
        Draft::NotPossible { reason } => {
            let reason = shown(reason, 1000);
            if reason.is_empty() {
                return Ok(DraftTaken::Refused("say why it is not possible".into()));
            }
            end(&mut tx, request_id, "drafting", "not_possible", &reason).await?;
        }
        Draft::Task {
            spec,
            task_json,
            service_json,
        } => {
            let definition = match check_draft(spec, task_json, service_json) {
                Ok(definition) => definition,
                Err(reason) => return Ok(DraftTaken::Refused(reason)),
            };
            let code = &definition.id;
            // One draft takes a code at a time, against another one taking the same.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('task-codes', 0))")
                .execute(&mut *tx)
                .await?;
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM providers WHERE code = $1)
                     OR EXISTS (SELECT 1 FROM adapters WHERE key = $1)
                     OR EXISTS (SELECT 1 FROM task_requests
                                 WHERE code = $1 AND id <> $2
                                   AND status IN ('waiting_for_approval', 'building', 'ready'))
                     OR EXISTS (SELECT 1 FROM repair_tasks
                                 WHERE adapter_key = $1 AND task_request_id IS DISTINCT FROM $2
                                   AND status IN ('pending', 'running', 'published'))",
            )
            .bind(code)
            .bind(request_id)
            .fetch_one(&mut *tx)
            .await?;
            if taken {
                return Ok(DraftTaken::CodeTaken);
            }
            sqlx::query(
                "UPDATE task_requests SET status = 'waiting_for_approval', code = $2, draft = $3,
                        definition = $4, comment = NULL, message = NULL,
                        updated_at = now()
                  WHERE id = $1 AND status = 'drafting'",
            )
            .bind(request_id)
            .bind(code)
            .bind(spec)
            .bind(sqlx::types::Json(&definition))
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "UPDATE repair_tasks SET status = 'done', claim_token = NULL, finished_at = now(),
                updated_at = now() WHERE id = $1",
    )
    .bind(task_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(DraftTaken::Taken)
}

/// Plain text for a person: no control characters or direction marks, at most `most`
/// characters.
fn shown(text: &str, most: usize) -> String {
    crate::text::shown(&text.trim().chars().take(most).collect::<String>())
        .trim()
        .to_string()
}

fn check_draft(spec: &Value, task_json: &str, service_json: &str) -> Result<Definition, String> {
    let task = general::load_texts(task_json, service_json)?;
    let code = task.code();
    if !valid_code(&code) {
        return Err("id: 1-30 lowercase letters and digits, starting with a letter".into());
    }
    if task.test || task.needs_login {
        return Err("a drafted task is no test task and has no stored login".into());
    }
    if spec.get("id").and_then(Value::as_str) != Some(code.as_str()) {
        return Err("the spec is of another task than its files".into());
    }
    let hosts = spec
        .get("hosts")
        .and_then(Value::as_array)
        .ok_or("hosts: a list of host names")?;
    if hosts.len() > MAX_HOSTS || !hosts.iter().all(|h| h.as_str().is_some_and(public_host)) {
        return Err("hosts: at most five public host names such as www.example.com".into());
    }
    Ok(task.definition)
}

/// A file a trial gave.
pub struct TrialFile {
    pub artifact: String,
    pub name: String,
    pub generated: bool,
    pub data: Vec<u8>,
}

/// A file among the examples of the request a running task works on, for its trial (DAF
/// Phase 15). `None`: no such running task, or not a file of its examples.
pub async fn example_file(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    file: Uuid,
) -> Result<Option<super::files::Stored>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some((request_id, _)) =
        claimed(&mut tx, task_id, claim_token, &["new_task", "repair"]).await?
    else {
        return Ok(None);
    };
    sqlx::query_as(
        "SELECT f.name, f.container, f.content
           FROM task_requests q JOIN task_files f ON f.user_id = q.user_id
          WHERE q.id = $1 AND f.id = $2 AND f.job_id IS NULL AND f.content IS NOT NULL
            AND jsonb_path_exists(q.examples, '$.*.* ? (@ == $id)',
                                  jsonb_build_object('id', f.id::text))",
    )
    .bind(request_id)
    .bind(file)
    .fetch_optional(&mut *tx)
    .await
}

/// The result the trial of a new or repaired adapter gave for the example of `request`:
/// the problems with its shape (none: it is right, and a new task's person sees it at once).
/// `None`: no such running task, or the task does no such thing.
pub async fn trial_result(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    request: &str,
    result: &Value,
    files: &[TrialFile],
) -> Result<Option<Vec<Problem>>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some((request_id, kind)) =
        claimed(&mut tx, task_id, claim_token, &["new_task", "repair"]).await?
    else {
        return Ok(None);
    };
    let (definition, examples): (Option<sqlx::types::Json<Definition>>, Option<Value>) =
        sqlx::query_as(
            // An installed task's shape is what its files say now.
            "SELECT COALESCE((SELECT p.task_definition FROM providers p
                               WHERE p.code = q.code AND p.kind = 'task'), q.definition),
                q.examples
               FROM task_requests q WHERE q.id = $1 FOR UPDATE OF q",
        )
        .bind(request_id)
        .fetch_one(&mut *tx)
        .await?;
    let Some(promised) = definition.and_then(|d| d.0.requests.get(request).cloned()) else {
        return Ok(None);
    };
    let mut problems = schema::validate(&promised.result, result);
    // The files it gave, by the same checks as a worker's (DAF Phase 15); they are not kept.
    let inputs = examples
        .and_then(|e| e.get(request).cloned())
        .unwrap_or(Value::Null);
    for file in files {
        if let Err(problem) = super::files::judge(
            &promised,
            &inputs,
            &file.artifact,
            &file.name,
            file.generated,
            &file.data,
        ) {
            problems.push(Problem {
                at: format!("file {}", shown(&file.artifact, 60)),
                problem,
            });
        }
    }
    for (name, promise) in &promised.files {
        if !promise.rules.optional && !files.iter().any(|f| f.artifact == *name) {
            problems.push(Problem {
                at: format!("file {name}"),
                problem: "was not handed over (ctx.give_file)".into(),
            });
        }
    }
    if problems.is_empty() && kind == "new_task" {
        sqlx::query(
            "UPDATE task_requests
                SET first_results = COALESCE(first_results, '{}') || jsonb_build_object($2::text, $3::jsonb),
                    updated_at = now()
              WHERE id = $1 AND status = 'building'",
        )
        .bind(request_id)
        .bind(request)
        .bind(result)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(Some(problems))
}

/// The AI's work on a request ended without a pull request, for a reason that stays. Any other
/// failure is tried again by [`sweep`].
pub(crate) async fn not_possible(
    conn: &mut PgConnection,
    task_id: Uuid,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let request: Option<Uuid> = sqlx::query_scalar(
        "SELECT task_request_id FROM repair_tasks WHERE id = $1 AND kind IN ('draft_task', 'new_task')",
    )
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    if let Some(request) = request {
        for from in ["drafting", "building"] {
            end(conn, request, from, "not_possible", &shown(reason, 1000)).await?;
        }
    }
    Ok(())
}

/// A person closed the pull request of task `task_id`.
pub(crate) async fn turned_down(
    conn: &mut PgConnection,
    task_id: Uuid,
    notes: Option<&str>,
) -> Result<(), sqlx::Error> {
    let request: Option<Uuid> = sqlx::query_scalar(
        "SELECT task_request_id FROM repair_tasks WHERE id = $1 AND kind = 'new_task'",
    )
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    if let Some(request) = request {
        let notes = shown(notes.unwrap_or(""), 800);
        let message = if notes.is_empty() {
            "the person who reviews new code turned this task down".to_string()
        } else {
            format!("the person who reviews new code turned this task down: {notes}")
        };
        end(conn, request, "building", "failed", &message).await?;
    }
    Ok(())
}

async fn end(
    conn: &mut PgConnection,
    id: Uuid,
    from: &str,
    to: &str,
    message: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_requests SET status = $3, message = NULLIF($4, ''), updated_at = now()
          WHERE id = $1 AND status = $2",
    )
    .bind(id)
    .bind(from)
    .bind(to)
    .bind(message)
    .execute(conn)
    .await?;
    Ok(())
}

// --------------------------------------------------------------------- what the person does

/// Approves the draft with one example of each thing the task does, and has it built.
pub async fn approve(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    examples: &Map<String, Value>,
) -> Result<(), RequestError> {
    let mut tx = pool.begin().await?;
    let (status, definition) = locked(&mut tx, user_id, id).await?;
    if status != "waiting_for_approval" {
        return Err(RequestError::NotNow(
            "there is no draft of this request that waits for your approval",
        ));
    }
    let definition = definition.ok_or(sqlx::Error::RowNotFound)?;
    if let Some(unknown) = examples
        .keys()
        .find(|k| !definition.requests.contains_key(*k))
    {
        return Err(RequestError::Invalid(format!(
            "this task does not do {}; it does: {}",
            shown(unknown, 60),
            definition
                .requests
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let missing: Vec<String> = definition
        .requests
        .keys()
        .filter(|name| !examples.contains_key(*name))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(RequestError::ExampleMissing { missing });
    }
    for (name, request) in &definition.requests {
        let mut problems = schema::validate(&request.inputs, &examples[name]);
        if problems.is_empty() {
            problems.extend(
                super::files::take_inputs(&mut tx, user_id, request, &examples[name]).await?,
            );
        }
        if !problems.is_empty() {
            return Err(RequestError::Example {
                request: name.clone(),
                problems,
                needs: Box::new(request.inputs.clone()),
            });
        }
    }
    let too_large = || RequestError::Invalid("the examples are too large: at most 60 KB".into());
    let examples = Value::Object(examples.clone());
    if examples.to_string().len() > MAX_EXAMPLE_BYTES {
        return Err(too_large());
    }
    sqlx::query(
        "UPDATE task_requests SET status = 'building', examples = $2, first_results = NULL,
                message = NULL, approved_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&examples)
    .execute(&mut *tx)
    .await
    .map_err(|error| match error {
        // PostgreSQL writes 1e300 with all its digits.
        sqlx::Error::Database(e) if e.is_check_violation() => too_large(),
        other => other.into(),
    })?;
    open_task(&mut tx, id).await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "user",
            actor_id: Some(user_id.to_string()),
            action: "task_request.approved",
            allowed: true,
            details: Some(json!({ "task_request_id": id, "task": definition.id })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Has the draft made again with what the person wants changed. A build that failed, or a need
/// that was not possible as it was put, may be put differently too.
pub async fn revise(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    comment: &str,
) -> Result<(), RequestError> {
    let comment = words(comment, "comment", MAX_COMMENT)?;
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, user_id).await?;
    let (status, _) = locked(&mut tx, user_id, id).await?;
    if !matches!(
        status.as_str(),
        "waiting_for_approval" | "failed" | "not_possible"
    ) {
        return Err(RequestError::NotNow(
            "this request cannot be changed now: it is being worked on, or it is finished",
        ));
    }
    // Given up only because the installation takes long ([`not_installed`]): a second build
    // would compete with code that is already merged.
    let merged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM repair_tasks
                         WHERE task_request_id = $1 AND kind = 'new_task' AND merged_at IS NOT NULL)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if merged {
        return Err(RequestError::NotNow(
            "its new code was accepted and waits to be installed; withdraw the request and ask again \
             if you want something else",
        ));
    }
    let (open, today): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM task_requests
                  WHERE user_id = $1 AND id <> $2
                    AND status IN ('drafting', 'waiting_for_approval', 'building')),
                (SELECT count(*) FROM repair_tasks t JOIN task_requests q ON q.id = t.task_request_id
                  WHERE q.user_id = $1 AND t.kind = 'draft_task'
                    AND t.created_at > now() - interval '24 hours')",
    )
    .bind(user_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if open >= MAX_OPEN {
        return Err(RequestError::TooManyOpen);
    }
    if today >= MAX_PER_DAY {
        return Err(RequestError::TooManyToday);
    }
    sqlx::query(
        "UPDATE task_requests SET status = 'drafting', comment = $2, message = NULL,
                examples = NULL, first_results = NULL, approved_at = NULL,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&comment)
    .execute(&mut *tx)
    .await?;
    open_task(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

/// Withdraws a request: what the person wrote and gave is deleted. A task already installed
/// stays; it is only no longer repaired by itself, since its examples are gone. The AI service
/// stops its work ([`withdrawn`]) and closes a pull request that waits for its review.
pub async fn remove(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<(), RequestError> {
    let mut tx = pool.begin().await?;
    locked(&mut tx, user_id, id).await?;
    sqlx::query(
        "UPDATE task_requests SET status = 'cancelled', need = '[deleted]', site = NULL,
                comment = NULL, draft = NULL, examples = NULL, first_results = NULL,
                message = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // Work not started yet is not done; work under way can report nothing any more but the
    // tokens it used, which its claim's token is kept for (`spend::record_usage`). What the AI
    // wrote about the request may repeat the person's words.
    sqlx::query(
        "UPDATE repair_tasks SET
                status = CASE WHEN status IN ('pending', 'running') THEN 'failed' ELSE status END,
                failure_reason = CASE WHEN status IN ('pending', 'running') OR failure_reason IS NOT NULL
                                      THEN 'the person withdrew the request' END,
                summary = NULL,
                claim_token = CASE WHEN status = 'running' THEN claim_token END,
                finished_at = COALESCE(finished_at, now()), updated_at = now(),
                request = '{}'
          WHERE task_request_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Whether the person withdrew the request that task `task_id` works on.
pub async fn withdrawn(pool: &PgPool, task_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM repair_tasks t JOIN task_requests q ON q.id = t.task_request_id
                         WHERE t.id = $1 AND q.status = 'cancelled')",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await
}

/// The caller's own request, locked; anybody else's is as unknown as one that never was.
async fn locked(
    conn: &mut PgConnection,
    user_id: Uuid,
    id: Uuid,
) -> Result<(String, Option<Definition>), RequestError> {
    let row: Option<(String, Option<sqlx::types::Json<Definition>>)> = sqlx::query_as(
        "SELECT status, definition FROM task_requests
          WHERE id = $1 AND user_id = $2 AND status <> 'cancelled' FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(conn)
    .await?;
    row.map(|(status, definition)| (status, definition.map(|d| d.0)))
        .ok_or(RequestError::NotFound)
}

// ------------------------------------------------------------------------------- reading

#[derive(Debug, sqlx::FromRow)]
pub struct RequestRow {
    pub id: Uuid,
    need: String,
    site: Option<String>,
    status: String,
    code: Option<String>,
    draft: Option<Value>,
    definition: Option<sqlx::types::Json<Definition>>,
    first_results: Option<Value>,
    message: Option<String>,
    created_at: Timestamp,
    updated_at: Timestamp,
    /// The build's pull request waits for its review; it was merged.
    in_review: bool,
    merged: bool,
    /// The AI's day is used up: the work goes on tomorrow.
    held: bool,
}

macro_rules! request_select {
    () => {
        "SELECT q.id, q.need, q.site, q.status, q.code, q.draft, q.definition, q.first_results,
                q.message, q.created_at, q.updated_at,
                COALESCE(t.status = 'published' AND t.merged_at IS NULL, false) AS in_review,
                COALESCE(t.status = 'published' AND t.merged_at IS NOT NULL, false) AS merged,
                COALESCE(t.status = 'pending' AND t.held_reason IS NOT NULL, false) AS held
           FROM task_requests q
           LEFT JOIN LATERAL (SELECT * FROM repair_tasks t
                               WHERE t.task_request_id = q.id AND t.kind IN ('draft_task', 'new_task')
                               ORDER BY t.created_at DESC, t.id DESC LIMIT 1) t ON true
          WHERE q.user_id = $1 AND q.status <> 'cancelled'"
    };
}

impl RequestRow {
    /// Where the request stands, in one word.
    fn state(&self) -> &str {
        match self.status.as_str() {
            "building" if self.in_review => "in_review",
            "building" if self.merged => "installing",
            other => other,
        }
    }

    fn message(&self) -> String {
        let code = self.code.as_deref().unwrap_or_default();
        let why = self.message.as_deref().unwrap_or("the reason is not known");
        let waits = if self.held {
            " (today's allowance of the AI is used up; it goes on by itself)"
        } else {
            ""
        };
        // Nothing is ordered or sent while a task is built, so its last step is new to everyone.
        let untried = if self
            .definition
            .as_ref()
            .is_some_and(|d| d.0.requests.values().any(|r| r.once))
        {
            " What it does that cannot be undone was never done while building it: check the first \
             real run."
        } else {
            ""
        };
        match self.state() {
            "drafting" => format!("The AI is working out what this task needs{waits}."),
            "waiting_for_approval" => {
                "Read the draft. Approve it with an example of each thing it does, or say what to change."
                    .into()
            }
            "building" => {
                format!("The AI is building the task and trying it with your example{waits}.")
            }
            "in_review" => format!(
                "It is built and tried. A person reviews the new code before it is switched on.{untried}"
            ),
            "installing" => "The new code was accepted and is being installed.".into(),
            "ready" => format!("The task is ready: run it with its name, {code}.{untried}"),
            "not_possible" => format!("This cannot be done: {why}"),
            "failed" => format!("It could not be built: {why}"),
            other => other.to_string(),
        }
    }

    pub fn view(&self) -> Value {
        let definition = self.definition.as_ref().map(|d| &d.0);
        json!({
            "id": self.id,
            "need": self.need,
            "site": self.site,
            "state": self.state(),
            "message": self.message(),
            "task": self.code,
            "draft": definition.map(|d| json!({
                "title": d.title,
                "description": d.description,
                "sites": self.draft.as_ref().and_then(|s| s.get("hosts")).cloned()
                             .unwrap_or_else(|| json!([])),
                "requests": d.requests.iter().map(|(name, r)| json!({
                    "request": name,
                    "title": r.title,
                    "inputs": r.inputs,
                    "result": r.result,
                    "cannot_be_undone": r.once,
                })).collect::<Vec<_>>(),
                "shared": "Everybody who uses this system will see this task and can run it. Your \
                           words, your examples and your results stay yours.",
            })),
            "first_results": self.first_results,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

pub async fn get(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<RequestRow, RequestError> {
    sqlx::query_as::<_, RequestRow>(concat!(request_select!(), " AND q.id = $2"))
        .bind(user_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(RequestError::NotFound)
}

/// The caller's requests, newest first.
pub async fn list(
    pool: &PgPool,
    user_id: Uuid,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as::<_, RequestRow>(concat!(
        request_select!(),
        " AND ($2::uuid IS NULL OR q.id < $2) ORDER BY q.id DESC LIMIT $3"
    ))
    .bind(user_id)
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await
}

// -------------------------------------------------------------------------- in background

/// The task `code` was registered from its installed files: its request is finished, also one
/// given up because the installation took too long ([`not_installed`]). Returns whether
/// somebody had asked for it.
pub(crate) async fn installed(conn: &mut PgConnection, code: &str) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE task_requests SET status = 'ready', message = NULL, updated_at = now()
          WHERE id = (SELECT q.id FROM task_requests q
                       WHERE q.code = $1
                         AND (q.status = 'building'
                              OR (q.status = 'failed' AND q.draft IS NOT NULL
                                  AND EXISTS (SELECT 1 FROM repair_tasks t
                                               WHERE t.task_request_id = q.id AND t.kind = 'new_task'
                                                 AND t.merged_at IS NOT NULL)))
                         AND NOT EXISTS (SELECT 1 FROM task_requests o
                                          WHERE o.code = $1 AND o.id <> q.id
                                            AND o.status IN ('waiting_for_approval', 'building', 'ready'))
                       ORDER BY q.updated_at DESC, q.id DESC LIMIT 1)",
    )
    .bind(code)
    .execute(conn)
    .await?
    .rows_affected()
        > 0)
}

/// Ends the requests whose merged task is still not installed after `DEPLOY_WAIT_HOURS`: the
/// automatic update is off or refused it, or the Engine could not load it. An administrator is
/// told; the request becomes ready by itself if the task is installed after all.
async fn not_installed(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ended: Vec<(Uuid, String)> = sqlx::query_as(
        "UPDATE task_requests q
            SET status = 'failed', updated_at = now(),
                message = 'its new code was accepted but could not be installed yet. An \
                           administrator was told; the task is ready by itself once it is installed'
          WHERE q.status = 'building'
            AND EXISTS (SELECT 1 FROM repair_tasks t
                         WHERE t.task_request_id = q.id AND t.kind = 'new_task'
                           AND t.status = 'published'
                           AND t.merged_at < now() - make_interval(hours => $1))
         RETURNING q.id, q.code",
    )
    .bind(DEPLOY_WAIT_HOURS)
    .fetch_all(&mut *tx)
    .await?;
    for (id, code) in &ended {
        tracing::warn!(task_request = %id, task = %code, "merged task not installed in time");
        alert_needs_person(&mut tx, code, "task_not_installed", &id.to_string()).await?;
    }
    tx.commit().await
}

/// Asks again for work that ended without a result: at once after an ordinary failure (once),
/// later after one that was nobody's fault. After that the person is told that it failed.
/// Returns how many tasks were opened.
pub async fn sweep(pool: &PgPool) -> Result<usize, sqlx::Error> {
    not_installed(pool).await?;
    let waiting: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT q.id FROM task_requests q JOIN users u ON u.id = q.user_id AND u.status = 'active'
          WHERE q.status IN ('drafting', 'building')
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                             WHERE t.task_request_id = q.id
                               AND (t.status IN ('pending', 'running')
                                    OR (t.status = 'published' AND t.kind = 'new_task')))
          ORDER BY q.updated_at LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    let mut opened = 0;
    for (id,) in waiting {
        let mut tx = pool.begin().await?;
        let request: Option<(String, Timestamp)> = sqlx::query_as(
            "SELECT status, updated_at FROM task_requests
              WHERE id = $1 AND status IN ('drafting', 'building') FOR UPDATE SKIP LOCKED",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, since)) = request else {
            continue;
        };
        let kind = if status.as_str() == "drafting" {
            "draft_task"
        } else {
            "new_task"
        };
        // The tries of this draft or build: those since the person last set it going (nothing
        // else changes the row's time while it is drafted or built but a first result, which
        // a build that then fails must not be forgiven for: counted from the approval).
        let (tries, own, last_outside, last_reason): (i64, i64, bool, Option<String>) =
            sqlx::query_as(
                // A dry run (a test of the service) did all it ever does: it counts as both tries.
                "SELECT count(*), count(*) FILTER (WHERE NOT outside) + count(*) FILTER (WHERE dry_run),
                        COALESCE((array_agg(outside AND finished_at > now() - interval '30 minutes'
                                            ORDER BY created_at DESC))[1], false),
                        (array_agg(failure_reason ORDER BY created_at DESC))[1]
                   FROM (SELECT t.*, COALESCE(t.failure_reason = ANY($3), false) AS outside
                           FROM repair_tasks t JOIN task_requests q ON q.id = t.task_request_id
                          WHERE t.task_request_id = $1 AND t.kind = $2 AND t.status = 'failed'
                            AND t.created_at >= COALESCE(q.approved_at, $4)) t",
            )
            .bind(id)
            .bind(kind)
            .bind([
                NETWORK_UNREACHABLE_FAILURE,
                COURIER_UNREACHABLE_FAILURE,
                TOKEN_CAP_FAILURE,
            ])
            .bind(since)
            .fetch_one(&mut *tx)
            .await?;
        if own >= MAX_TRIES || tries >= MAX_TRIES_OF_ANY_KIND {
            let reason = shown(last_reason.as_deref().unwrap_or(""), 1000);
            end(&mut tx, id, &status, "failed", &reason).await?;
        } else if last_outside {
            continue; // half an hour after something outside went wrong
        } else if open_task(&mut tx, id).await? {
            opened += 1;
        }
        tx.commit().await?;
    }
    Ok(opened)
}

/// Deletes what people wrote and gave for requests that ended `days` ago. A task that is in
/// use keeps its examples: its repairs are tried with them.
pub async fn purge(pool: &PgPool, days: i32) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE task_requests SET need = '[deleted]', site = NULL, comment = NULL,
                first_results = NULL,
                examples = CASE WHEN status = 'ready' THEN examples END,
                draft = CASE WHEN status = 'ready' THEN draft END,
                message = CASE WHEN message IS NULL THEN NULL ELSE '[deleted]' END
          WHERE status IN ('ready', 'failed', 'not_possible')
            AND updated_at < now() - make_interval(days => $1)
            AND (need <> '[deleted]' OR first_results IS NOT NULL)",
    )
    .bind(days)
    .execute(pool)
    .await?
    .rows_affected();
    // The same words went to the AI service with its tasks.
    sqlx::query(
        "UPDATE repair_tasks t
            SET request = '{}', summary = NULL,
                failure_reason = CASE WHEN failure_reason IS NOT NULL THEN '[deleted]' END
           FROM task_requests q
          WHERE q.id = t.task_request_id AND t.request <> '{}'
            AND t.status IN ('failed', 'done', 'published')
            AND q.need = '[deleted]'",
    )
    .execute(pool)
    .await?;
    Ok(done)
}
