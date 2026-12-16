//! The files of runs (DAF Phase 15): uploaded by a person for a run, or given back by one. A
//! file is its person's alone. A worker reads the files its running job was given, and hands
//! over the ones the task promises; those are checked here (`task::files`) before they are kept, and
//! belong to the run once its result is accepted.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::task::files::{self, MAX_RUN_BYTES};
use crate::task::general::Request;
use crate::task::manifest::Container;

/// What one person may keep uploaded at a time.
pub const MAX_KEPT_BYTES: i64 = 100 * 1024 * 1024;
/// The files a person's runs gave that are still kept; then no run that gives more is started.
const MAX_GIVEN_BYTES: i64 = 1024 * 1024 * 1024;
/// An upload no run, schedule or request used goes after this.
const UNUSED_HOURS: i32 = 24;

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("{0}")]
    Invalid(String),
    #[error(
        "your uploaded files take more than {} MB together; remove some, or wait until the ones no longer used are deleted",
        MAX_KEPT_BYTES / 1024 / 1024
    )]
    TooMuch,
    #[error("this file is used by a schedule; remove the schedule first")]
    InUse,
    #[error("file not found")]
    NotFound,
    #[error("this file was deleted when its time to be kept ended")]
    Deleted,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Keeps an uploaded file. The same file uploaded again is the one already there, so the same
/// run asked twice stays one run.
pub async fn upload(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    data: &[u8],
) -> Result<Value, FileError> {
    let name = files::safe_name(name).map_err(|e| FileError::Invalid(e.into()))?;
    let container = Container::of_name(&name);
    files::check_container(container, data).map_err(|e| FileError::Invalid(e.into()))?;
    let sha256 = Sha256::digest(data);
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('files:' || $1::text, 0))")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let known: Option<Uuid> = sqlx::query_scalar(
        "UPDATE task_files SET created_at = clock_timestamp()
          WHERE id = (SELECT id FROM task_files
                       WHERE user_id = $1 AND job_id IS NULL AND content IS NOT NULL
                         AND sha256 = $2 AND name = $3 LIMIT 1)
          RETURNING id",
    )
    .bind(user_id)
    .bind(sha256.as_slice())
    .bind(&name)
    .fetch_optional(&mut *tx)
    .await?;
    let id = match known {
        Some(id) => id,
        None => {
            let kept: i64 = sqlx::query_scalar(
                "SELECT COALESCE(sum(size), 0)::bigint FROM task_files
                  WHERE user_id = $1 AND job_id IS NULL AND content IS NOT NULL",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            if kept + data.len() as i64 > MAX_KEPT_BYTES {
                return Err(FileError::TooMuch);
            }
            let id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO task_files (id, user_id, name, container, content, size, sha256)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(user_id)
            .bind(&name)
            .bind(container.name())
            .bind(data)
            .bind(data.len() as i32)
            .bind(sha256.as_slice())
            .execute(&mut *tx)
            .await?;
            id
        }
    };
    tx.commit().await?;
    Ok(json!({
        "id": id, "name": name, "type": container.name(), "size": data.len(),
        "sha256": hex::encode(sha256),
    }))
}

/// Whether the files named in `inputs` are the person's own, still there, and of a kind the
/// request takes; they are marked as used. The first problem, by its input.
pub(crate) async fn take_inputs(
    conn: &mut PgConnection,
    user_id: Uuid,
    request: &Request,
    inputs: &Value,
) -> Result<Option<crate::task::schema::Problem>, sqlx::Error> {
    // By id: two runs that name the same files take them in the same order.
    let mut given: Vec<_> = request
        .file_inputs()
        .into_iter()
        .filter_map(|(input, kinds)| Some((inputs.get(input)?.as_str()?, input, kinds)))
        .collect();
    given.sort_by_key(|(id, ..)| *id);
    for (given, input, kinds) in given {
        let problem = |problem: String| {
            Ok(Some(crate::task::schema::Problem {
                at: input.to_string(),
                problem,
            }))
        };
        let kind: Option<String> = sqlx::query_scalar(
            "UPDATE task_files SET used_at = clock_timestamp()
              WHERE id = $1 AND user_id = $2 AND job_id IS NULL AND content IS NOT NULL
              RETURNING container",
        )
        .bind(Uuid::parse_str(given).unwrap_or_default())
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(kind) = kind else {
            return problem("is no file you uploaded, or it was deleted; upload it again".into());
        };
        if !kinds.iter().any(|k| k.name() == kind) {
            let names: Vec<&str> = kinds.iter().map(|k| k.name()).collect();
            return problem(format!("must be a file of type {}", names.join(" or ")));
        }
    }
    Ok(None)
}

/// A file as it is handed out.
#[derive(Debug, sqlx::FromRow)]
pub struct Stored {
    pub name: String,
    pub container: String,
    pub content: Option<Vec<u8>>,
}

/// A person's file, without its content (`part`).
#[derive(Debug, sqlx::FromRow)]
pub struct Own {
    pub id: Uuid,
    pub name: String,
    pub size: i32,
    deleted: bool,
}

/// The caller's own file: one they uploaded, or one of a run of theirs that still is.
pub async fn own(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<Own, FileError> {
    let found = sqlx::query_as::<_, Own>(
        "SELECT f.id, f.name, f.size, f.content IS NULL AS deleted FROM task_files f
          WHERE f.id = $1 AND f.user_id = $2
            AND (f.job_id IS NULL
                 OR (f.accepted_at IS NOT NULL
                     AND EXISTS (SELECT 1 FROM tracking_requests r
                                  WHERE r.shipment_id = f.shipment_id AND r.user_id = $2
                                    AND r.status = 'active')))",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .ok_or(FileError::NotFound)?;
    if found.deleted {
        return Err(FileError::Deleted);
    }
    Ok(found)
}

/// `size` bytes of a file from byte `at` (0 the first); who may read it is settled by `own`.
pub async fn part(
    pool: &PgPool,
    id: Uuid,
    at: i32,
    size: i32,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let part: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT substring(content FROM $2 + 1 FOR $3) FROM task_files WHERE id = $1",
    )
    .bind(id)
    .bind(at)
    .bind(size)
    .fetch_optional(pool)
    .await?;
    Ok(part.flatten())
}

/// Removes an uploaded file. A run under way keeps what its worker already read; one that has
/// not read it says that it is gone.
pub async fn remove(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<(), FileError> {
    let mut tx = pool.begin().await?;
    // The row first: a schedule that just takes the file is seen by the question after it.
    let there = sqlx::query(
        "SELECT 1 FROM task_files WHERE id = $1 AND user_id = $2 AND job_id IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if there.is_none() {
        return Err(FileError::NotFound);
    }
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM task_schedules s
                         WHERE s.user_id = $2 AND jsonb_path_exists(
                               s.inputs, '$.* ? (@ == $id)', jsonb_build_object('id', $1::text)))",
    )
    .bind(id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if used {
        return Err(FileError::InUse);
    }
    sqlx::query("DELETE FROM task_files WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// -------------------------------------------------------------------------- the worker's side

/// A running attempt of this adapter's run: its shipment, person, inputs and promises.
#[derive(sqlx::FromRow)]
struct Running {
    shipment_id: Uuid,
    user_id: Uuid,
    inputs: Value,
    request: Option<sqlx::types::Json<Request>>,
}

async fn running(
    conn: &mut PgConnection,
    adapter_id: Uuid,
    job_id: Uuid,
    attempt: i32,
) -> Result<Option<Running>, sqlx::Error> {
    // The shipment first, as everywhere (a result locks shipment, then job): the file's row
    // points at both.
    sqlx::query(
        "SELECT 1 FROM shipments WHERE id = (SELECT shipment_id FROM tracking_jobs WHERE id = $1)
            FOR KEY SHARE",
    )
    .bind(job_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as::<_, Running>(
        "SELECT s.id AS shipment_id, r.user_id, s.inputs,
                p.task_definition->'requests'->s.request_type AS request
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN providers p ON p.id = s.provider_id
           JOIN tracking_requests r ON r.shipment_id = s.id
          WHERE j.id = $1 AND j.attempt = $2 AND j.adapter_id = $3
            AND j.status IN ('QUEUED', 'PROCESSING') AND s.inputs IS NOT NULL
          ORDER BY r.id LIMIT 1
          FOR UPDATE OF j",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(adapter_id)
    .fetch_optional(conn)
    .await
}

/// A file the running job was given, for its worker. `None`: not this worker's job, or not a
/// file it was given.
pub async fn read_for_job(
    pool: &PgPool,
    adapter_id: Uuid,
    job_id: Uuid,
    attempt: i32,
    file: Uuid,
) -> Result<Option<Stored>, sqlx::Error> {
    let mut conn = pool.begin().await?;
    let Some(run) = running(&mut conn, adapter_id, job_id, attempt).await? else {
        return Ok(None);
    };
    let wanted = run.request.is_some_and(|request| {
        request.0.file_inputs().iter().any(|(input, _)| {
            run.inputs
                .get(input)
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(file)
        })
    });
    if !wanted {
        return Ok(None);
    }
    sqlx::query_as::<_, Stored>(
        "SELECT name, container, content FROM task_files
          WHERE id = $1 AND user_id = $2 AND job_id IS NULL AND content IS NOT NULL",
    )
    .bind(file)
    .bind(run.user_id)
    .fetch_optional(&mut *conn)
    .await
}

/// One file a worker hands over.
pub struct Handed<'a> {
    pub job_id: Uuid,
    pub attempt: i32,
    pub execution_id: Uuid,
    pub artifact: &'a str,
    pub name: &'a str,
    pub generated: bool,
    pub data: &'a [u8],
}

/// Whether `data` is the file the request promises as `artifact`; its safe name and kind, or
/// why not.
pub(crate) fn judge(
    request: &Request,
    inputs: &Value,
    artifact: &str,
    name: &str,
    generated: bool,
    data: &[u8],
) -> Result<(String, Container), String> {
    let Some(promised) = request.files.get(artifact) else {
        return Err("the task promises no file of that name".into());
    };
    let name = files::safe_name(name)?;
    if promised.container != Container::Other && Container::of_name(&name) != promised.container {
        return Err(format!(
            "the file's name must end in .{}",
            promised.container.name()
        ));
    }
    if generated && !promised.substitute {
        return Err("the task may not make this file itself".into());
    }
    files::check_container(promised.container, data)?;
    files::check_content(promised.container, &promised.rules, data, inputs)?;
    Ok((name, promised.container))
}

/// Takes a file from the running job's worker. `None`: not this worker's job. `Err`: why the
/// file is not what the task promises (never quoting it).
pub async fn take_from_job(
    pool: &PgPool,
    adapter_id: Uuid,
    handed: &Handed<'_>,
) -> Result<Option<Result<(), String>>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(run) = running(&mut tx, adapter_id, handed.job_id, handed.attempt).await? else {
        return Ok(None);
    };
    let Some(request) = run.request else {
        return Ok(Some(Err(
            "the task no longer offers what this run asked for".into(),
        )));
    };
    let (name, container) = match judge(
        &request.0,
        &run.inputs,
        handed.artifact,
        handed.name,
        handed.generated,
        handed.data,
    ) {
        Ok(good) => good,
        Err(problem) => return Ok(Some(Err(problem))),
    };
    let others: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(size), 0)::bigint FROM task_files
          WHERE execution_id = $1 AND artifact <> $2",
    )
    .bind(handed.execution_id)
    .bind(handed.artifact)
    .fetch_one(&mut *tx)
    .await?;
    if others + handed.data.len() as i64 > MAX_RUN_BYTES {
        return Ok(Some(Err(
            "the files of a run take 20 MB together at most".into()
        )));
    }
    // Files of another execution of this job go: only one execution's result is accepted, and
    // one that starts over must not leave its copies behind.
    sqlx::query(
        "DELETE FROM task_files WHERE job_id = $1
            AND (attempt < $2 OR (execution_id = $3 AND artifact = $4))",
    )
    .bind(handed.job_id)
    .bind(handed.attempt)
    .bind(handed.execution_id)
    .bind(handed.artifact)
    .execute(&mut *tx)
    .await?;
    let copies: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT execution_id) FROM task_files WHERE job_id = $1 AND execution_id <> $2")
            .bind(handed.job_id)
            .bind(handed.execution_id)
            .fetch_one(&mut *tx)
            .await?;
    if copies >= 3 {
        return Ok(Some(Err(
            "too many executions of this run left files".into()
        )));
    }
    sqlx::query(
        "INSERT INTO task_files (id, user_id, shipment_id, job_id, attempt, execution_id,
                                 artifact, generated, name, container, content, size, sha256)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(Uuid::now_v7())
    .bind(run.user_id)
    .bind(run.shipment_id)
    .bind(handed.job_id)
    .bind(handed.attempt)
    .bind(handed.execution_id)
    .bind(handed.artifact)
    .bind(handed.generated)
    .bind(name)
    .bind(container.name())
    .bind(handed.data)
    .bind(handed.data.len() as i32)
    .bind(Sha256::digest(handed.data).as_slice())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(Ok(())))
}

/// The artifacts an execution handed over.
pub(crate) async fn handed_over(
    conn: &mut PgConnection,
    job_id: Uuid,
    execution_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT artifact FROM task_files WHERE job_id = $1 AND execution_id = $2")
        .bind(job_id)
        .bind(execution_id)
        .fetch_all(conn)
        .await
}

/// Whether a person's runs may give more files: never asked of a run that is done already.
pub(crate) async fn room_for_more(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(size), 0) < $2 FROM task_files
          WHERE user_id = $1 AND job_id IS NOT NULL AND content IS NOT NULL",
    )
    .bind(user_id)
    .bind(MAX_GIVEN_BYTES)
    .fetch_one(conn)
    .await
}

/// The result of `execution_id` was accepted: its files are the run's, any other's go.
/// `None`: none was, so all go.
pub(crate) async fn settle(
    conn: &mut PgConnection,
    job_id: Uuid,
    accepted: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM task_files WHERE job_id = $1 AND execution_id IS DISTINCT FROM $2")
        .bind(job_id)
        .bind(accepted)
        .execute(&mut *conn)
        .await?;
    sqlx::query("UPDATE task_files SET accepted_at = clock_timestamp() WHERE job_id = $1")
        .bind(job_id)
        .execute(conn)
        .await?;
    Ok(())
}

// -------------------------------------------------------------------------------- retention

/// Deletes what is no longer needed, a batch at a time: uploads nobody used, the content of
/// files older than `keep_days` (0: kept), files of jobs that ended without taking them. A file a
/// schedule, an open delivery or a request for a new task still needs stays.
pub async fn clean(pool: &PgPool, keep_days: i32, limit: i64) -> Result<u64, sqlx::Error> {
    let mut gone = sqlx::query(
        "DELETE FROM task_files WHERE id IN (
             SELECT f.id FROM task_files f
              WHERE (f.job_id IS NULL AND f.used_at IS NULL
                     AND f.created_at < clock_timestamp() - $1 * interval '1 hour')
                 OR (f.job_id IS NOT NULL AND f.accepted_at IS NULL
                     AND EXISTS (SELECT 1 FROM tracking_jobs j WHERE j.id = f.job_id
                                  AND j.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED')))
                 -- The run was removed while a delivery of it was being sent.
                 OR (f.job_id IS NOT NULL AND f.accepted_at IS NOT NULL
                     AND NOT EXISTS (SELECT 1 FROM tracking_requests r
                                      WHERE r.shipment_id = f.shipment_id AND r.status = 'active')
                     AND NOT EXISTS (SELECT 1 FROM run_deliveries d
                                      WHERE d.shipment_id = f.shipment_id
                                        AND d.status IN ('waiting', 'sending')))
              LIMIT $2 FOR UPDATE SKIP LOCKED)",
    )
    .bind(UNUSED_HOURS)
    .bind(limit)
    .execute(pool)
    .await?
    .rows_affected();
    if keep_days == 0 {
        // Kept as long as a run, a schedule or a request for a task names them.
        gone += sqlx::query(
            "DELETE FROM task_files WHERE id IN (
                 SELECT f.id FROM task_files f
                  WHERE f.job_id IS NULL AND f.used_at < clock_timestamp() - $1 * interval '1 hour'
                    AND NOT EXISTS (
                         SELECT 1 FROM task_schedules s
                          WHERE s.user_id = f.user_id AND jsonb_path_exists(
                                s.inputs, '$.* ? (@ == $id)', jsonb_build_object('id', f.id::text)))
                    AND NOT EXISTS (
                         SELECT 1 FROM task_requests q
                          WHERE q.user_id = f.user_id AND jsonb_path_exists(
                                q.examples, '$.*.* ? (@ == $id)', jsonb_build_object('id', f.id::text)))
                    AND NOT EXISTS (
                         SELECT 1 FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
                          WHERE r.user_id = f.user_id AND s.inputs IS NOT NULL AND jsonb_path_exists(
                                s.inputs, '$.* ? (@ == $id)', jsonb_build_object('id', f.id::text)))
                  LIMIT $2 FOR UPDATE SKIP LOCKED)",
        )
        .bind(UNUSED_HOURS)
        .bind(limit)
        .execute(pool)
        .await?
        .rows_affected();
    }
    if keep_days > 0 {
        gone += sqlx::query(
            "UPDATE task_files SET content = NULL WHERE id IN (
                 SELECT f.id FROM task_files f
                  WHERE f.content IS NOT NULL
                    AND COALESCE(f.used_at, f.created_at) < clock_timestamp() - $1 * interval '1 day'
                    AND (f.job_id IS NOT NULL OR NOT EXISTS (
                         SELECT 1 FROM task_schedules s
                          WHERE s.user_id = f.user_id AND jsonb_path_exists(
                                s.inputs, '$.* ? (@ == $id)', jsonb_build_object('id', f.id::text))))
                    AND (f.job_id IS NOT NULL OR NOT EXISTS (
                         SELECT 1 FROM task_requests q
                          WHERE q.user_id = f.user_id AND jsonb_path_exists(
                                q.examples, '$.*.* ? (@ == $id)', jsonb_build_object('id', f.id::text))))
                    AND NOT EXISTS (SELECT 1 FROM run_deliveries d
                                     WHERE d.shipment_id = f.shipment_id
                                       AND d.status IN ('waiting', 'sending'))
                  LIMIT $2 FOR UPDATE SKIP LOCKED)",
        )
        .bind(keep_days)
        .bind(limit)
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(gone)
}
