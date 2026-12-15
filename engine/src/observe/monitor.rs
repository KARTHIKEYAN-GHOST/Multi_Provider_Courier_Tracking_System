//! The monitor (DAF v3 13 §2): the one writer of run summaries and index lines. Every few
//! seconds it reduces each run that has ended and has no summary yet, and indexes new privacy
//! notices. Everything it writes is keyed by the record's id and inserted only once, so a
//! restart repeats nothing.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::env::Environment;
use super::privacy;
use super::reducer::{index_line, reduce, summary_digest};
use super::registry::canonical_line;
use super::writer::{Writer, append};

/// How often the monitor looks for ended runs.
pub const MONITOR_EVERY: Duration = Duration::from_secs(5);
/// Runs summarized per pass.
pub const SUMMARY_BATCH: i64 = 200;

/// The events of one run, in reading order.
pub async fn run_events(conn: &mut PgConnection, run_id: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events WHERE run_id = $1 ORDER BY mono_ms, writer, seq",
    )
    .bind(run_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(events)
}

/// Writes the environment's snapshot (an `env.snapshot` event) and, when this environment was
/// never seen before, its index line. Called once when the Engine starts.
pub async fn record_environment(pool: &PgPool) -> anyhow::Result<String> {
    let mut conn = pool.acquire().await?;
    let environment = Environment::detect(&mut conn).await;
    let digest = environment.digest();
    append(
        &mut conn,
        Writer::Preflight,
        "env.snapshot",
        environment.snapshot(),
    )
    .await?;
    let mut line = environment.snapshot();
    line["envDigest"] = json!(digest);
    sqlx::query(
        "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('env', $1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(&digest)
    .bind(canonical_line(&line))
    .execute(&mut *conn)
    .await?;
    Ok(digest)
}

/// How long after its end a run is summarized. A statement that changed a run's challenge
/// without the job's lock (a bulk close) and read the run as open just before it ended could
/// still commit an event; waiting this long means it has, so a summary is never written before
/// the last of its run's events.
pub const SETTLE: Duration = Duration::from_secs(30);

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pass {
    pub summarized: usize,
    pub blocked: usize,
    pub privacy_indexed: usize,
    pub sessions_indexed: usize,
    /// Lines of the other ledgers (DAF Phase 11, see `ledgers`).
    pub ledgers_indexed: usize,
    /// Runs or index steps that failed this pass (logged; tried again next pass).
    pub failed: usize,
}

impl Pass {
    /// Whether anything was written.
    pub fn progressed(&self) -> bool {
        self.summarized
            + self.blocked
            + self.privacy_indexed
            + self.sessions_indexed
            + self.ledgers_indexed
            > 0
    }
}

/// Summarizes up to `limit` runs that ended at least `settle` ago, oldest first, and indexes new
/// privacy notices and ended agent sessions. One run that cannot be summarized is logged and
/// skipped: it never holds up the others or the indexing.
pub async fn pass(pool: &PgPool, limit: i64, settle: Duration) -> anyhow::Result<Pass> {
    let mut done = Pass::default();
    let runs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT r.run_id FROM telemetry_runs r
          WHERE r.ended_at IS NOT NULL
            AND r.ended_at <= clock_timestamp() - make_interval(secs => $2)
            AND NOT EXISTS (SELECT 1 FROM run_summaries s WHERE s.run_id = r.run_id)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'privacy' AND i.record_key = 'summary:' || r.run_id)
          ORDER BY r.ended_at, r.run_id
          LIMIT $1",
    )
    .bind(limit)
    .bind(settle.as_secs_f64())
    .fetch_all(pool)
    .await?;
    for run_id in runs {
        match summarize(pool, run_id).await {
            Ok(true) => done.summarized += 1,
            Ok(false) => done.blocked += 1,
            Err(error) => {
                tracing::error!(%run_id, %error, "a run could not be summarized");
                done.failed += 1;
            }
        }
    }
    match index_privacy(pool).await {
        Ok(count) => done.privacy_indexed = count,
        Err(error) => {
            tracing::error!(%error, "privacy notices could not be indexed");
            done.failed += 1;
        }
    }
    match index_sessions(pool).await {
        Ok(count) => done.sessions_indexed = count,
        Err(error) => {
            tracing::error!(%error, "agent sessions could not be indexed");
            done.failed += 1;
        }
    }
    let (indexed, failed) = super::ledgers::index_all(pool).await;
    done.ledgers_indexed = indexed;
    done.failed += failed;
    Ok(done)
}

/// Reduces one ended run and writes its summary and index line together. `false`: the summary
/// held something the deny-list refuses; nothing was written but a privacy notice and a marker,
/// so the run is not tried again (13 principle 9: a configuration fault, never a leak).
pub async fn summarize(pool: &PgPool, run_id: Uuid) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let summary = reduce(run_events(&mut tx, run_id).await?);
    let parsed: Value = serde_json::from_str(&summary)?;
    if let Some((rule, field)) = privacy::scan_value(&parsed, "summary") {
        tracing::error!(%run_id, rule = rule.id(), %field,
            "CONFIG_FAULT: a run summary failed the deny-list scan and was not written");
        let marker = json!({"runId": run_id, "rule": rule.id(), "blockedType": "run-summary"});
        sqlx::query(
            "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('privacy', $1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(format!("summary:{run_id}"))
        .bind(canonical_line(&marker))
        .execute(&mut *tx)
        .await?;
        append(&mut tx, Writer::Monitor, "privacy.redaction_blocked", json!({
            "rule": rule.id(), "blockedType": "run-summary", "field": "summary", "dropped": true,
        }))
        .await?;
        tx.commit().await?;
        return Ok(false);
    }
    let digest = summary_digest(&summary);
    let line = index_line(&summary, &digest)
        .ok_or_else(|| anyhow::anyhow!("the reducer wrote a summary that does not parse"))?;
    sqlx::query(
        "INSERT INTO run_summaries (run_id, summary, digest) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(run_id)
    .bind(&summary)
    .bind(&digest)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('runs', $1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(run_id.to_string())
    .bind(line)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Indexes privacy notices that have no index line yet (their own canonical lines: labels only).
async fn index_privacy(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT e.id, e.event FROM telemetry_events e
          WHERE e.type IN ('privacy.redaction_blocked', 'privacy.field_dropped')
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'privacy' AND i.record_key = e.id::text)
          ORDER BY e.at, e.id
          LIMIT 500",
    )
    .fetch_all(pool)
    .await?;
    let count = rows.len();
    for (id, event) in rows {
        sqlx::query(
            "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('privacy', $1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(id.to_string())
        .bind(canonical_line(&event))
        .execute(pool)
        .await?;
    }
    Ok(count)
}

/// Indexes agent sessions that ended and have no index line yet: tokens and model, the cost
/// is computed when reported (contracts/telemetry/price-table.json).
async fn index_sessions(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT s.session_ref, jsonb_build_object(
                    'sessionRef', s.session_ref, 'purpose', s.purpose,
                    'repairTask', s.repair_task_id, 'runId', s.run_id,
                    'model', coalesce(to_jsonb(s.model), telemetry_missing('not_supported_by_host')),
                    'tokensIn', s.tokens_in, 'tokensOut', s.tokens_out,
                    'cacheRead', coalesce(to_jsonb(s.cache_read), telemetry_missing('not_supported_by_host')),
                    'cacheWrite', coalesce(to_jsonb(s.cache_write), telemetry_missing('not_supported_by_host')),
                    'reports', s.reports, 'usageSource', s.usage_source,
                    'startedAt', telemetry_ts(s.started_at), 'endedAt', telemetry_ts(s.ended_at),
                    'outcome', s.outcome)
           FROM agent_sessions s
          WHERE s.ended_at IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE (i.kind, i.record_key) IN (('agent-sessions', s.session_ref::text),
                                                              ('privacy', 'session:' || s.session_ref)))
          ORDER BY s.ended_at, s.session_ref
          LIMIT 500",
    )
    .fetch_all(pool)
    .await?;
    let count = rows.len();
    for (session, line) in rows {
        if let Some((rule, field)) = privacy::scan_value(&line, "session") {
            // The model is checked when stored, so this cannot happen; never write it if it
            // does, and mark the session so it is not tried again.
            tracing::error!(%session, rule = rule.id(), %field, "an agent session line failed the deny-list scan");
            let marker =
                json!({"sessionRef": session, "rule": rule.id(), "blockedType": "agent-session"});
            sqlx::query(
                "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('privacy', $1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(format!("session:{session}"))
            .bind(canonical_line(&marker))
            .execute(pool)
            .await?;
            continue;
        }
        sqlx::query(
            "INSERT INTO telemetry_index (kind, record_key, line) VALUES ('agent-sessions', $1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(session.to_string())
        .bind(canonical_line(&line))
        .execute(pool)
        .await?;
    }
    Ok(count)
}

/// The monitor loop of `serve`.
pub async fn run_monitor(pool: PgPool, every: Duration, shutdown: CancellationToken) {
    loop {
        match pass(&pool, SUMMARY_BATCH, SETTLE).await {
            Ok(done) if done != Pass::default() => tracing::info!(?done, "telemetry monitor pass"),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "telemetry monitor pass failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(every) => {}
        }
    }
}
