//! The submission journal (DAF v3 milestone M3, spec 09 §3.4 and 02 §5).
//!
//! A person's answer to a challenge is the irreversible action of a lookup: once a worker
//! has it, the courier may have seen it. So handing an answer to a worker writes an
//! **intent** first, keyed per job and challenge (`{runId}:challenge:{challengeId}`, the
//! manifest's `idempotencyKey`), and the key is handed out once: a second hand-out is
//! refused. The courier's next observed reply (a result, a new challenge, or a refusal the
//! adapter recognised) writes the **completion**. An intent without a completion is
//! ambiguous: the lookup ends with `AMBIGUOUS_LOOKUP` and is never retried, and no lookup
//! with an intent is retried at all (09 §3.5). The database enforces the last rule too
//! (migration 0075, `daf_retry_allowed`).

use sqlx::PgConnection;
use uuid::Uuid;

/// The stage and step the journal lines of this task name (tasks/courier-tracking/task.json).
pub const STAGE: &str = "lookup";
pub const STEP: &str = "submit_answer";

/// The idempotency key of a person's answer to one challenge.
pub fn answer_key(job_id: Uuid, intervention_id: Uuid) -> String {
    format!("{job_id}:challenge:{intervention_id}")
}

/// Writes the intent to hand out the answer to `intervention_id`. `false` when the key was
/// already journalled: the answer was handed out before and must not be again.
pub async fn record_intent(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
    intervention_id: Uuid,
    execution_id: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO daf_submission_journal (run_id, attempt, stage, step, idempotency_key, phase, execution_id)
         VALUES ($1, $2, $3, $4, $5, 'intent', $6)
         ON CONFLICT (idempotency_key, seq, phase) DO NOTHING",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(STAGE)
    .bind(STEP)
    .bind(answer_key(job_id, intervention_id))
    .bind(execution_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Completes every open intent of the job with `evidence`; returns how many it completed.
pub async fn complete_open(
    conn: &mut PgConnection,
    job_id: Uuid,
    evidence: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO daf_submission_journal (run_id, attempt, stage, step, idempotency_key, seq, phase, evidence)
         SELECT i.run_id, i.attempt, i.stage, i.step, i.idempotency_key, i.seq, 'completed', $2
           FROM daf_submission_journal i
          WHERE i.run_id = $1 AND i.phase = 'intent'
            AND NOT EXISTS (SELECT 1 FROM daf_submission_journal c
                             WHERE c.idempotency_key = i.idempotency_key AND c.seq = i.seq
                               AND c.phase = 'completed')
          ORDER BY i.id
         ON CONFLICT (idempotency_key, seq, phase) DO NOTHING",
    )
    .bind(job_id)
    .bind(evidence)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Whether an open intent of the job was handed to an execution other than `execution_id`:
/// then that execution is a copy of the resume that never had the answer (DAF M3), and its
/// failure says nothing about what the courier did with it.
pub async fn answer_held_by_another(
    conn: &mut PgConnection,
    job_id: Uuid,
    execution_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_submission_journal i
                         WHERE i.run_id = $1 AND i.phase = 'intent'
                           AND i.execution_id IS NOT NULL AND i.execution_id <> $2
                           AND NOT EXISTS (SELECT 1 FROM daf_submission_journal c
                                            WHERE c.idempotency_key = i.idempotency_key
                                              AND c.seq = i.seq AND c.phase = 'completed'))",
    )
    .bind(job_id)
    .bind(execution_id)
    .fetch_one(&mut *conn)
    .await
}

/// What the journal says about a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JournalState {
    /// A person's answer was handed out in this run: no retry (09 §3.5).
    pub any_intent: bool,
    /// One of them has no completion yet.
    pub open_intent: bool,
}

pub async fn state(conn: &mut PgConnection, job_id: Uuid) -> Result<JournalState, sqlx::Error> {
    let (any_intent, open_intent): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM daf_submission_journal WHERE run_id = $1),
                EXISTS (SELECT 1 FROM daf_submission_journal i
                         WHERE i.run_id = $1 AND i.phase = 'intent'
                           AND NOT EXISTS (SELECT 1 FROM daf_submission_journal c
                                            WHERE c.idempotency_key = i.idempotency_key
                                              AND c.seq = i.seq AND c.phase = 'completed'))",
    )
    .bind(job_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(JournalState {
        any_intent,
        open_intent,
    })
}
