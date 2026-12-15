//! Review_1 part 3b: what the AI spends is counted and capped.
//!
//! The AI repair service reports the tokens each task used ([`record_usage`], from its model's
//! own counts). A repair is the platform's; a new courier's build is the organization's that
//! added the courier (the platform's when an admin added it). A task is handed out only while
//! the last 24 hours' tokens are under the platform's cap and, for an organization's task,
//! under the organization's cap (`ENGINE_AI_TOKENS_PER_DAY`,
//! `ENGINE_AI_TOKENS_PER_ORGANIZATION_PER_DAY`; 0: no cap); it is given what is left as its
//! budget, and the service stops it when that is spent. A task that waits for tokens says so
//! (`held_reason`) and a person is told (`needs_person`, once a day per cap). A site search
//! uses no model and is never held.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The day's limits on the AI's work.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    /// Tasks handed out in 24 hours (bug fixes 8c); 0: no limit.
    pub tasks_per_day: u32,
    /// Tokens of all tasks in 24 hours; 0: no cap.
    pub tokens_per_day: i64,
    /// Tokens of one organization's tasks in 24 hours; 0: no cap.
    pub tokens_per_organization_per_day: i64,
}

/// The organization a task's tokens count for (`t` is the task): a new courier's adder's; a
/// repair's is the platform's (NULL); a requested task's, the organization of who asked.
macro_rules! task_organization {
    () => {
        "(CASE WHEN t.kind = 'repair' THEN NULL
               WHEN t.task_request_id IS NOT NULL
               THEN (SELECT u.organization_id FROM task_requests q JOIN users u ON u.id = q.user_id
                      WHERE q.id = t.task_request_id)
               ELSE (SELECT p.added_by_organization FROM providers p WHERE p.code = t.adapter_key)
          END)"
    };
}
pub(crate) use task_organization;

/// Tokens left today: the platform's (`$tokens`: its cap placeholder) and, for task `t`'s
/// organization, the organization's (`$per_org`). NULL: no cap. Never below zero.
macro_rules! tokens_left {
    ($tokens:literal, $per_org:literal) => {
        concat!(
            "(SELECT CASE WHEN ", $tokens, " = 0 AND (", $per_org, " = 0 OR o.id IS NULL) THEN NULL
                     ELSE GREATEST(0, LEAST(
                         CASE WHEN ", $tokens, " = 0 THEN NULL
                              ELSE ", $tokens, " - (SELECT coalesce(sum(u.input_tokens + u.output_tokens), 0)::bigint
                                                     FROM ai_usage u
                                                    WHERE u.recorded_at > now() - interval '24 hours') END,
                         CASE WHEN ", $per_org, " = 0 OR o.id IS NULL THEN NULL
                              ELSE ", $per_org, " - (SELECT coalesce(sum(u.input_tokens + u.output_tokens), 0)::bigint
                                                      FROM ai_usage u
                                                     WHERE u.organization_id = o.id
                                                       AND u.recorded_at > now() - interval '24 hours') END))
                     END
               FROM (SELECT ", crate::services::spend::task_organization!(), " AS id) o)"
        )
    };
}
pub(crate) use tokens_left;

/// The most tokens one report may claim (the table's CHECK).
pub const MAX_REPORTED_TOKENS: i64 = 100_000_000;

/// What a usage report may add beyond the two counts, for the agent session it belongs to
/// (DAF v3 13 record 7). Cache tokens are part of the input tokens; None: the model's host did
/// not say.
#[derive(Debug, Default, Clone, Copy)]
pub struct UsageDetail<'a> {
    pub model: Option<&'a str>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
}

/// The model's name as an agent session keeps it: a plain identifier that passes the
/// telemetry deny-list, else nothing (the session is still counted).
pub fn session_model(model: Option<&str>) -> Option<String> {
    let model = model?.trim();
    let b = model.as_bytes();
    let plain = (1..=100).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:/+-".contains(c));
    (plain && crate::observe::privacy::scan(model).is_none()).then(|| model.to_string())
}

/// Records the tokens a running task used, for its current claim, and adds them to the claim's
/// agent session (one session per claim; it ends when the claim does, migration 0073). False:
/// no such running task under this claim (nothing is recorded).
pub async fn record_usage(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    input_tokens: i64,
    output_tokens: i64,
    detail: UsageDetail<'_>,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let recorded = sqlx::query(concat!(
        "INSERT INTO ai_usage (id, task_id, organization_id, input_tokens, output_tokens)
         SELECT $1, t.id, ",
        task_organization!(),
        ", $4, $5
           FROM repair_tasks t
          WHERE t.id = $2 AND t.claim_token = $3
            -- Work somebody withdrew was paid for all the same (DAF Phase 14).
            AND (t.status = 'running'
                 OR (t.status = 'failed'
                     AND EXISTS (SELECT 1 FROM task_requests q
                                  WHERE q.id = t.task_request_id AND q.status = 'cancelled')))
          -- Held until the session is written: the claim cannot end in between (its ending
          -- closes the session, migration 0073), and an ended claim is seen as ended.
          FOR SHARE OF t"
    ))
    .bind(Uuid::now_v7())
    .bind(task_id)
    .bind(claim_token)
    .bind(input_tokens)
    .bind(output_tokens)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if recorded == 0 {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO agent_sessions AS s (session_ref, purpose, repair_task_id, model, tokens_in,
                                          tokens_out, cache_read, cache_write, reports, usage_source,
                                          ended_at, outcome)
         SELECT $1, CASE t.kind WHEN 'repair' THEN 'diagnose_fix'
                                WHEN 'new_provider' THEN 'recording'
                                WHEN 'new_task' THEN 'recording'
                                ELSE 'exploration' END,
                t.id, $3, $4, $5, $6, $7, 1, 'host_accounting',
                CASE WHEN t.status <> 'running' THEN now() END,
                CASE WHEN t.status <> 'running' THEN 'failed' END
           FROM repair_tasks t WHERE t.id = $2
         ON CONFLICT (session_ref) DO UPDATE
            SET tokens_in = s.tokens_in + EXCLUDED.tokens_in,
                tokens_out = s.tokens_out + EXCLUDED.tokens_out,
                cache_read = CASE WHEN EXCLUDED.cache_read IS NULL THEN s.cache_read
                                  ELSE coalesce(s.cache_read, 0) + EXCLUDED.cache_read END,
                cache_write = CASE WHEN EXCLUDED.cache_write IS NULL THEN s.cache_write
                                   ELSE coalesce(s.cache_write, 0) + EXCLUDED.cache_write END,
                model = coalesce(EXCLUDED.model, s.model),
                reports = s.reports + 1,
                updated_at = now()
          WHERE s.ended_at IS NULL OR EXCLUDED.ended_at IS NOT NULL",
    )
    .bind(claim_token)
    .bind(task_id)
    .bind(session_model(detail.model))
    .bind(input_tokens)
    .bind(output_tokens)
    .bind(detail.cache_read)
    .bind(detail.cache_write)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Marks the waiting tasks that wait for tokens (and unmarks the others), and tells a person
/// once a day per cap. Called at each claim, in its transaction.
pub async fn mark_held(conn: &mut PgConnection, limits: Limits) -> Result<(), sqlx::Error> {
    let held: Vec<(Uuid, String, String, Option<Uuid>)> = sqlx::query_as(concat!(
        "WITH waiting AS (
              SELECT t.id, t.adapter_key, t.held_reason AS was, ",
        task_organization!(),
        " AS organization_id, ",
        tokens_left!("$1", "$2"),
        " AS left_tokens
                FROM repair_tasks t
               WHERE t.status = 'pending' AND t.kind <> 'discover'),
          platform AS (
              SELECT CASE WHEN $1 = 0 THEN NULL
                          ELSE $1 - coalesce(sum(u.input_tokens + u.output_tokens), 0)::bigint END AS left_tokens
                FROM ai_usage u WHERE u.recorded_at > now() - interval '24 hours'),
          decided AS (
              SELECT w.id, w.adapter_key, w.was, w.organization_id,
                     CASE WHEN w.left_tokens IS NULL OR w.left_tokens > 0 THEN NULL
                          WHEN p.left_tokens IS NOT NULL AND p.left_tokens <= 0 THEN 'platform_tokens'
                          ELSE 'organization_tokens' END AS reason
                FROM waiting w, platform p),
          changed AS (
              -- Written only when it changes: every claim would rewrite every waiting task.
              UPDATE repair_tasks r SET held_reason = d.reason
                FROM decided d
               WHERE r.id = d.id AND r.held_reason IS DISTINCT FROM d.reason
              RETURNING r.id)
         SELECT id, adapter_key, reason, organization_id FROM decided WHERE reason IS NOT NULL"
    ))
    .bind(limits.tokens_per_day)
    .bind(limits.tokens_per_organization_per_day)
    .fetch_all(&mut *conn)
    .await?;
    for (task_id, adapter_key, reason, organization) in held {
        let (cap, key) = match (reason.as_str(), organization) {
            ("organization_tokens", Some(organization)) => {
                ("organization_tokens_used_up", organization.to_string())
            }
            _ => ("platform_tokens_used_up", "platform".to_string()),
        };
        tracing::warn!(%task_id, adapter = %adapter_key, cap, "an AI task waits: the day's tokens are used up");
        sqlx::query(
            "SELECT raise_alert('needs_person', adapter_courier($1),
                                jsonb_build_object('reason', $2::text, 'adapter_key', $1::text,
                                                   'organization_id', $3::uuid),
                                $2 || ':' || $4 || ':' || current_date::text)",
        )
        .bind(&adapter_key)
        .bind(cap)
        .bind(organization)
        .bind(&key)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
