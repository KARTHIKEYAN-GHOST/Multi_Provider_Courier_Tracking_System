//! Telemetry retention (DAF v3 13 §6): a run's events and summary are deleted some days after
//! the run ended; its index line is kept for good, so cross-run reports still count it. A run
//! is kept while its courier's adapter has a repair pending or running (a fix may need it), and
//! until it has been summarized. The append-only guard of migration 0073 lets these deletes
//! through only inside this transaction (`SET LOCAL daf.retention = 'on'`), and each batch
//! leaves a `retention.deleted` event.

use serde_json::json;
use sqlx::PgPool;

use super::writer::{Writer, append};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Purged {
    pub runs: u64,
    pub events: u64,
    pub summaries: u64,
}

/// Deletes up to `batch` runs that ended more than `days` days ago, and runs that never ended
/// (their end was never recorded: a failed write, or a job removed before it ended) twice that
/// long after they started. `days <= 0`: keeps all.
pub async fn purge_runs(pool: &PgPool, days: i32, batch: i64) -> Result<Purged, sqlx::Error> {
    if days <= 0 {
        return Ok(Purged::default());
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL daf.retention = 'on'")
        .execute(&mut *tx)
        .await?;
    let runs: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT r.run_id FROM telemetry_runs r
          WHERE ((r.ended_at < now() - make_interval(days => $1)
                  AND (EXISTS (SELECT 1 FROM telemetry_index i
                                WHERE i.kind = 'runs' AND i.record_key = r.run_id::text)
                       OR EXISTS (SELECT 1 FROM telemetry_index i
                                   WHERE i.kind = 'privacy' AND i.record_key = 'summary:' || r.run_id)))
                 OR (r.ended_at IS NULL AND r.started_at < now() - make_interval(days => $1 * 2)))
            -- An exception still open keeps its run (13 §9): a handoff not delivered or
            -- superseded, up to twice the age.
            AND NOT EXISTS (
                SELECT 1 FROM daf_handoff_state s
                 WHERE s.job_id = r.run_id AND NOT s.superseded
                   AND s.disposition IS DISTINCT FROM 'delivered'
                   AND coalesce(r.ended_at, r.started_at) >= now() - make_interval(days => $1 * 2))
            AND NOT EXISTS (
                SELECT 1 FROM telemetry_events e
                  JOIN repair_tasks t ON t.status IN ('pending', 'running')
                                     AND 'adapter:' || t.adapter_key = e.event->'data'->>'adapterRef'
                 WHERE e.run_id = r.run_id AND e.type = 'run.started')
          ORDER BY coalesce(r.ended_at, r.started_at), r.run_id
          LIMIT $2
          FOR UPDATE OF r SKIP LOCKED",
    )
    .bind(days)
    .bind(batch)
    .fetch_all(&mut *tx)
    .await?;
    if runs.is_empty() {
        return Ok(Purged::default());
    }
    let events = sqlx::query("DELETE FROM telemetry_events WHERE run_id = ANY($1)")
        .bind(&runs)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let summaries = sqlx::query("DELETE FROM run_summaries WHERE run_id = ANY($1)")
        .bind(&runs)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM telemetry_seq WHERE run_key = ANY($1)")
        .bind(&runs)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM telemetry_runs WHERE run_id = ANY($1)")
        .bind(&runs)
        .execute(&mut *tx)
        .await?;
    let done = Purged {
        runs: runs.len() as u64,
        events,
        summaries,
    };
    let data = json!({
        "tier": "run_records", "olderThanDays": days,
        "runs": done.runs, "events": done.events, "summaries": done.summaries,
    });
    append(&mut tx, Writer::Retention, "retention.deleted", data)
        .await
        .map_err(|e| match e {
            super::writer::AppendError::Database(error) => error,
            other => sqlx::Error::Protocol(other.to_string()),
        })?;
    tx.commit().await?;
    Ok(done)
}

/// Deletes up to `batch` events outside any run (environment snapshots, queries, privacy
/// notices, earlier retention records) older than `days` days. A privacy notice goes only once
/// it is indexed: its index line stays. Returns how many were deleted. `days <= 0`: keeps all.
/// The index-tier event types that have no index line of their own (13 §9: kept
/// indefinitely). The others of the tier (environment snapshots, privacy notices) live on in
/// their index lines; `retention.deleted` is the record of a purge.
fn index_tier() -> Vec<String> {
    const NO_INDEX_LINE: &[&str] = &["transport.attempt", "lifecycle.changed"];
    super::registry::registry()
        .events
        .iter()
        .filter(|(name, spec)| spec.tier == "index" && NO_INDEX_LINE.contains(&name.as_str()))
        .map(|(name, _)| name.clone())
        .collect()
}

pub async fn purge_system(pool: &PgPool, days: i32, batch: i64) -> Result<u64, sqlx::Error> {
    if days <= 0 {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL daf.retention = 'on'")
        .execute(&mut *tx)
        .await?;
    let deleted = sqlx::query(
        "DELETE FROM telemetry_events WHERE id IN (
             SELECT e.id FROM telemetry_events e
              WHERE e.run_id IS NULL AND e.at < now() - make_interval(days => $1)
                -- Index-tier events without an index line are kept indefinitely (13 §9).
                AND e.type <> ALL ($3)
                AND (e.type NOT IN ('privacy.redaction_blocked', 'privacy.field_dropped')
                     OR EXISTS (SELECT 1 FROM telemetry_index i
                                 WHERE i.kind = 'privacy' AND i.record_key = e.id::text))
              ORDER BY e.at, e.id
              LIMIT $2
              FOR UPDATE SKIP LOCKED)",
    )
    .bind(days)
    .bind(batch)
    .bind(index_tier())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if deleted == 0 {
        return Ok(0);
    }
    let data = json!({
        "tier": "system_records", "olderThanDays": days,
        "runs": 0, "events": deleted, "summaries": 0,
    });
    append(&mut tx, Writer::Retention, "retention.deleted", data)
        .await
        .map_err(|e| match e {
            super::writer::AppendError::Database(error) => error,
            other => sqlx::Error::Protocol(other.to_string()),
        })?;
    tx.commit().await?;
    Ok(deleted)
}
