//! `telemetry verify` and `telemetry export` (DAF v3 13 §2).
//!
//! verify re-checks everything stored: every event against the registry and the deny-list, every
//! summary against a fresh reduction of its run's events (byte for byte), and every run index
//! line against its summary. An open run is "incomplete", never "corrupt".
//!
//! export writes the spec's file layout from the database: `runs/<runId>/events.<writer>.jsonl`,
//! `runs/<runId>/run-summary.json`, `system/events.<writer>.jsonl` (events outside a run) and
//! `index/<kind>.jsonl`; one line per write, directories 0700, files 0600.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::monitor::run_events;
use super::privacy;
use super::reducer::{index_line, reduce_as, summary_digest};
use super::registry::{canonical_line, registry};

/// At most this many examples of each kind of problem are listed (all are counted).
const EXAMPLES: usize = 20;
const BATCH: i64 = 1000;

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub events_checked: u64,
    pub invalid_events: u64,
    pub invalid_examples: Vec<(Uuid, Vec<String>)>,
    pub secret_hits: u64,
    pub runs_open: i64,
    pub runs_ended: i64,
    pub summaries_checked: u64,
    pub summaries_pending: i64,
    pub summaries_blocked: i64,
    pub summary_mismatches: Vec<Uuid>,
    pub index_mismatches: Vec<Uuid>,
    pub runs_with_seq_gaps: Vec<Uuid>,
    pub write_failures: i64,
}

impl Report {
    /// Corrupt: something stored disagrees with the registry or with its own re-derivation.
    /// (Open runs, pending summaries and write failures are reported, not corrupt.)
    pub fn corrupt(&self) -> bool {
        self.invalid_events > 0
            || self.secret_hits > 0
            || !self.summary_mismatches.is_empty()
            || !self.index_mismatches.is_empty()
            || !self.runs_with_seq_gaps.is_empty()
    }
}

pub async fn verify(pool: &PgPool) -> anyhow::Result<Report> {
    let mut report = Report::default();
    let registry = registry();

    // Every event, a batch at a time.
    let mut after = Uuid::nil();
    loop {
        let rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "SELECT id, event FROM telemetry_events WHERE id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        let Some((last, _)) = rows.last() else { break };
        after = *last;
        for (id, event) in &rows {
            report.events_checked += 1;
            let problems = registry.problems(event);
            if !problems.is_empty() {
                report.invalid_events += 1;
                if report.invalid_examples.len() < EXAMPLES {
                    report.invalid_examples.push((*id, problems));
                }
            }
            if privacy::scan_value(event, "event").is_some() {
                report.secret_hits += 1;
            }
        }
    }

    // Lost writes in any run: a writer's numbers must run 1..n.
    report.runs_with_seq_gaps = sqlx::query_scalar(
        "SELECT DISTINCT run_id FROM (
             SELECT run_id, writer, max(seq) AS top, count(*) AS n FROM telemetry_events
              WHERE run_id IS NOT NULL GROUP BY run_id, writer) g
          WHERE top <> n ORDER BY run_id LIMIT $1",
    )
    .bind(EXAMPLES as i64)
    .fetch_all(pool)
    .await?;
    (report.runs_open, report.runs_ended) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE ended_at IS NULL), count(*) FILTER (WHERE ended_at IS NOT NULL)
           FROM telemetry_runs",
    )
    .fetch_one(pool)
    .await?;
    report.summaries_pending = sqlx::query_scalar(
        "SELECT count(*) FROM telemetry_runs r
          WHERE r.ended_at IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM run_summaries s WHERE s.run_id = r.run_id)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'privacy' AND i.record_key = 'summary:' || r.run_id)",
    )
    .fetch_one(pool)
    .await?;
    report.summaries_blocked = sqlx::query_scalar(
        "SELECT count(*) FROM telemetry_index WHERE kind = 'privacy' AND record_key LIKE 'summary:%'",
    )
    .fetch_one(pool)
    .await?;
    report.write_failures = sqlx::query_scalar("SELECT count(*) FROM telemetry_write_failures")
        .fetch_one(pool)
        .await?;

    // Every summary re-derived, and its index line rebuilt.
    let mut after = Uuid::nil();
    loop {
        let rows: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
            "SELECT s.run_id, s.summary, s.digest, i.line FROM run_summaries s
               LEFT JOIN telemetry_index i ON i.kind = 'runs' AND i.record_key = s.run_id::text
              WHERE s.run_id > $1 ORDER BY s.run_id LIMIT $2",
        )
        .bind(after)
        .bind(BATCH)
        .fetch_all(pool)
        .await?;
        let Some((last, ..)) = rows.last() else { break };
        after = *last;
        let mut conn = pool.acquire().await?;
        for (run_id, stored, digest, line) in rows {
            report.summaries_checked += 1;
            // Each summary with the reducer version that wrote it.
            let version = serde_json::from_str::<serde_json::Value>(&stored)
                .ok()
                .and_then(|v| v["derivedBy"]["version"].as_str().map(str::to_string))
                .unwrap_or_else(|| super::reducer::REDUCER_VERSION.to_string());
            let fresh = reduce_as(run_events(&mut conn, run_id).await?, &version);
            if fresh != stored || summary_digest(&stored) != digest {
                if report.summary_mismatches.len() < EXAMPLES {
                    report.summary_mismatches.push(run_id);
                }
                continue;
            }
            if line != index_line(&stored, &digest) && report.index_mismatches.len() < EXAMPLES {
                report.index_mismatches.push(run_id);
            }
        }
    }
    Ok(report)
}

fn create_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Appends one line with a single write (13 §2: one `write()` of one line under 4 KB).
fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    let written = file.write(&bytes)?;
    if written != bytes.len() {
        return Err(std::io::Error::other("a line was written in part"));
    }
    Ok(())
}

#[derive(Debug, Default, Serialize)]
pub struct Exported {
    pub runs: u64,
    pub events: u64,
    pub summaries: u64,
    pub index_lines: u64,
}

/// Exports everything into `dir`, which must not exist yet or be empty. Everything is read in
/// one snapshot (REPEATABLE READ), so a run that starts or ends meanwhile is either wholly in the
/// export or not at all, and every query pages along an index, never sorting a whole table.
pub async fn export(pool: &PgPool, dir: &Path) -> anyhow::Result<Exported> {
    if dir.exists() && std::fs::read_dir(dir)?.next().is_some() {
        anyhow::bail!("{} is not empty", dir.display());
    }
    create_dir(dir)?;
    // An empty directory that was already there keeps no wider access than a new one.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mut done = Exported::default();
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;

    // Events outside a run, then each run's, by writer and sequence: the order of the unique
    // index (run_id, writer, seq), so every file's lines arrive together and in order.
    let mut after: (String, i64) = (String::new(), 0);
    loop {
        let rows: Vec<(String, i64, Value)> = sqlx::query_as(
            "SELECT writer, seq, event FROM telemetry_events
              WHERE run_id IS NULL AND (writer, seq) > ($1, $2)
              ORDER BY writer, seq LIMIT $3",
        )
        .bind(&after.0)
        .bind(after.1)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        let Some((writer, seq, _)) = rows.last() else {
            break;
        };
        after = (writer.clone(), *seq);
        for (writer, _, event) in rows {
            write_event(&dir.join("system"), &writer, &event)?;
            done.events += 1;
        }
    }
    let mut after: (Uuid, String, i64) = (Uuid::nil(), String::new(), 0);
    let mut last_run = None;
    loop {
        let rows: Vec<(Uuid, String, i64, Value)> = sqlx::query_as(
            "SELECT run_id, writer, seq, event FROM telemetry_events
              WHERE run_id IS NOT NULL AND (run_id, writer, seq) > ($1, $2, $3)
              ORDER BY run_id, writer, seq LIMIT $4",
        )
        .bind(after.0)
        .bind(&after.1)
        .bind(after.2)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        let Some((run, writer, seq, _)) = rows.last() else {
            break;
        };
        after = (*run, writer.clone(), *seq);
        for (run, writer, _, event) in rows {
            if last_run != Some(run) {
                last_run = Some(run);
                done.runs += 1;
            }
            write_event(&dir.join("runs").join(run.to_string()), &writer, &event)?;
            done.events += 1;
        }
    }

    let mut after = Uuid::nil();
    loop {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT run_id, summary FROM run_summaries WHERE run_id > $1 ORDER BY run_id LIMIT $2",
        )
        .bind(after)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        let Some((last, _)) = rows.last() else { break };
        after = *last;
        for (run_id, summary) in rows {
            let folder = dir.join("runs").join(run_id.to_string());
            create_dir(&folder)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(folder.join("run-summary.json"))?;
            file.write_all(summary.as_bytes())?;
            done.summaries += 1;
        }
    }

    create_dir(&dir.join("index"))?;
    let mut after: (String, String) = (String::new(), String::new());
    loop {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT kind, record_key, line FROM telemetry_index
              WHERE (kind, record_key) > ($1, $2) ORDER BY kind, record_key LIMIT $3",
        )
        .bind(&after.0)
        .bind(&after.1)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        let Some((kind, key, _)) = rows.last() else {
            break;
        };
        after = (kind.clone(), key.clone());
        for (kind, _, line) in rows {
            if !super::ledgers::KINDS.contains(&kind.as_str()) {
                anyhow::bail!("an index line has the unknown kind {kind:?}");
            }
            append_line(&dir.join("index").join(format!("{kind}.jsonl")), &line)?;
            done.index_lines += 1;
        }
    }
    tx.commit().await?;
    Ok(done)
}

/// Appends one event to `folder/events.<writer>.jsonl`.
fn write_event(folder: &Path, writer: &str, event: &Value) -> anyhow::Result<()> {
    // The writer names a file: only a registered writer may.
    if !registry().writers.iter().any(|w| w == writer) {
        anyhow::bail!("an event has the unregistered writer {writer:?}");
    }
    create_dir(folder)?;
    append_line(
        &folder.join(format!("events.{writer}.jsonl")),
        &canonical_line(event),
    )?;
    Ok(())
}

/// The nightly verify (DAF Phase 11; 13 §2): once a day, by whichever Engine claims the day
/// first, `verify` over everything stored. Its counts are kept; corruption raises an operator
/// alert (`needs_attention`, reason `telemetry_corrupt`). `None`: the day was already claimed.
/// A verify that fails half way leaves the day unfinished and is not retried until the next.
pub async fn nightly(pool: &PgPool) -> anyhow::Result<Option<bool>> {
    let day: Option<time::Date> = sqlx::query_scalar(
        "INSERT INTO telemetry_verify_runs (day) VALUES ((now() AT TIME ZONE 'UTC')::date)
         ON CONFLICT DO NOTHING RETURNING day",
    )
    .fetch_optional(pool)
    .await?;
    let Some(day) = day else {
        return Ok(None);
    };
    let report = match verify(pool).await {
        Ok(report) => report,
        Err(error) => {
            // Released, so the next try (within the hour) runs it again.
            sqlx::query("DELETE FROM telemetry_verify_runs WHERE day = $1 AND finished_at IS NULL")
                .bind(day)
                .execute(pool)
                .await?;
            return Err(error);
        }
    };
    let corrupt = report.corrupt();
    let counts = serde_json::json!({
        "eventsChecked": report.events_checked,
        "invalidEvents": report.invalid_events,
        "secretHits": report.secret_hits,
        "summariesChecked": report.summaries_checked,
        "summaryMismatches": report.summary_mismatches.len(),
        "indexMismatches": report.index_mismatches.len(),
        "runsWithSeqGaps": report.runs_with_seq_gaps.len(),
        "summariesPending": report.summaries_pending,
        "writeFailures": report.write_failures,
    });
    sqlx::query(
        "UPDATE telemetry_verify_runs SET finished_at = clock_timestamp(), corrupt = $1, counts = $2
          WHERE day = $3",
    )
    .bind(corrupt)
    .bind(&counts)
    .bind(day)
    .execute(pool)
    .await?;
    if corrupt {
        tracing::error!(%counts, "the nightly telemetry verify found corrupt records");
        sqlx::query("SELECT daf_attention('telemetry_corrupt', NULL, $1, $2::text)")
            .bind(&counts)
            .bind(day)
            .execute(pool)
            .await?;
    } else {
        tracing::info!(%counts, "the nightly telemetry verify passed");
    }
    Ok(Some(corrupt))
}

/// Tries the nightly verify every `every` (it runs once a day).
pub async fn run_nightly(
    pool: PgPool,
    every: std::time::Duration,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        if let Err(error) = nightly(&pool).await {
            tracing::error!(%error, "the nightly telemetry verify failed");
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(every) => {}
        }
    }
}
