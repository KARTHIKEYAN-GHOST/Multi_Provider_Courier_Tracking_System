//! Query presets (DAF v3 13 §8): bounded, read-only answers built from the telemetry tables,
//! for the agent during a fix (through the broker from Phase 5) and for people. There is no free
//! SQL: each preset takes checked arguments, returns at most `MAX_ROWS` rows in at most
//! `MAX_BYTES` of JSON, and is logged as an `agent.query` event. Presets whose records do not
//! exist yet (brief, net, endpoint, path, repairs) come with their phases.

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::registry::{canonical_line, is_digest, registry};
use super::writer::{Appended, Writer, append};

pub const MAX_ROWS: usize = 50;
pub const MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preset {
    /// One run's summary (or whether it is still open).
    Run { run: Uuid },
    /// Earlier exceptions with the same fingerprint, or the same code (and stage).
    Similar {
        fingerprint: Option<String>,
        code: Option<String>,
        stage: Option<String>,
        days: u32,
    },
    /// The latest run in which `stage` ended well.
    LastGood { stage: String },
    /// Durations of `stage` over its last `last` good endings, per script version.
    Baseline { stage: String, last: u32 },
    /// Two runs side by side: time per stage, exceptions, versions.
    Diff { run: Uuid, against: Uuid },
    /// Two runs' script, task and environment versions, field by field.
    EnvDiff { run: Uuid, against: Uuid },
}

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("{0}")]
    BadArgument(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Log(#[from] super::writer::AppendError),
}

impl Preset {
    pub fn name(&self) -> &'static str {
        match self {
            Preset::Run { .. } => "run",
            Preset::Similar { .. } => "similar",
            Preset::LastGood { .. } => "last-good",
            Preset::Baseline { .. } => "baseline",
            Preset::Diff { .. } => "diff",
            Preset::EnvDiff { .. } => "env-diff",
        }
    }

    /// Refuses an argument outside its registered form before anything is read.
    pub fn check(&self) -> Result<(), QueryError> {
        let bad = |what: String| Err(QueryError::BadArgument(what));
        let registry = registry();
        let stage_ok = |stage: &str| {
            registry
                .tasks
                .values()
                .any(|s| s.iter().any(|x| x == stage))
        };
        match self {
            Preset::Similar {
                fingerprint,
                code,
                stage,
                days,
            } => {
                if fingerprint.is_some() == code.is_some() {
                    return bad("give either --fingerprint or --code".into());
                }
                if fingerprint.as_deref().is_some_and(|f| !is_digest(f)) {
                    return bad("--fingerprint must look like sha256:<12 hex>".into());
                }
                if code
                    .as_deref()
                    .is_some_and(|c| !registry.error_codes.iter().any(|x| x == c))
                {
                    return bad("--code is not a registered error code".into());
                }
                if stage.is_some() && code.is_none() {
                    return bad("--stage goes with --code".into());
                }
                if stage.as_deref().is_some_and(|s| !stage_ok(s)) {
                    return bad("--stage is not a stage of any task".into());
                }
                if !(1..=400).contains(days) {
                    return bad("--days must be 1 to 400".into());
                }
            }
            Preset::LastGood { stage } | Preset::Baseline { stage, .. } if !stage_ok(stage) => {
                return bad("--stage is not a stage of any task".into());
            }
            Preset::Baseline { last, .. } if !(1..=200).contains(last) => {
                return bad("--last must be 1 to 200".into());
            }
            Preset::Diff { run, against } | Preset::EnvDiff { run, against } if run == against => {
                return bad("--run and --against must be two runs".into());
            }
            _ => {}
        }
        Ok(())
    }

    /// The arguments as logged: refs only.
    fn args(&self) -> Value {
        let mut map = Map::new();
        let mut put = |k: &str, v: String| {
            map.insert(k.to_string(), Value::String(v));
        };
        match self {
            Preset::Run { run } => put("run", run.to_string()),
            Preset::Similar {
                fingerprint,
                code,
                stage,
                days,
            } => {
                if let Some(f) = fingerprint {
                    put("fingerprint", f.clone());
                }
                if let Some(c) = code {
                    put("code", c.clone());
                }
                if let Some(s) = stage {
                    put("stage", s.clone());
                }
                put("days", days.to_string());
            }
            Preset::LastGood { stage } => put("stage", stage.clone()),
            Preset::Baseline { stage, last } => {
                put("stage", stage.clone());
                put("last", last.to_string());
            }
            Preset::Diff { run, against } | Preset::EnvDiff { run, against } => {
                put("run", run.to_string());
                put("against", against.to_string());
            }
        }
        Value::Object(map)
    }
}

/// Runs a preset and logs it as `agent.query`. The answer: `{"preset", "rows", "truncated"}`
/// (diff and env-diff add `"runs"`).
pub async fn run(pool: &PgPool, preset: &Preset) -> Result<Value, QueryError> {
    preset.check()?;
    let started = Instant::now();
    let mut answer = match preset {
        Preset::Run { run } => run_summary(pool, *run).await?,
        Preset::Similar {
            fingerprint,
            code,
            stage,
            days,
        } => {
            similar(
                pool,
                fingerprint.as_deref(),
                code.as_deref(),
                stage.as_deref(),
                *days,
            )
            .await?
        }
        Preset::LastGood { stage } => last_good(pool, stage).await?,
        Preset::Baseline { stage, last } => baseline(pool, stage, *last).await?,
        Preset::Diff { run, against } => diff(pool, *run, *against).await?,
        Preset::EnvDiff { run, against } => env_diff(pool, *run, *against).await?,
    };
    let truncated = bound(&mut answer);
    answer["preset"] = json!(preset.name());
    answer["truncated"] = json!(truncated);
    let rows = answer["rows"].as_array().map_or(0, Vec::len);
    let mut conn = pool.acquire().await?;
    let logged = append(
        &mut conn,
        Writer::Broker,
        "agent.query",
        json!({
            "preset": preset.name(),
            "args": preset.args(),
            "rows": rows,
            "truncated": truncated,
            "durMs": started.elapsed().as_millis() as u64,
        }),
    )
    .await?;
    if let Appended::Blocked { rule, .. } = logged {
        tracing::warn!(rule, "an agent.query line was blocked by the deny-list");
    }
    Ok(answer)
}

/// Keeps at most MAX_ROWS rows and MAX_BYTES of JSON; true when anything was cut.
fn bound(answer: &mut Value) -> bool {
    let mut truncated = false;
    if let Some(rows) = answer["rows"].as_array_mut()
        && rows.len() > MAX_ROWS
    {
        rows.truncate(MAX_ROWS);
        truncated = true;
    }
    while canonical_line(answer).len() > MAX_BYTES {
        match answer["rows"].as_array_mut() {
            Some(rows) if !rows.is_empty() => {
                rows.pop();
                truncated = true;
            }
            _ => break,
        }
    }
    truncated
}

async fn run_summary(pool: &PgPool, run: Uuid) -> Result<Value, QueryError> {
    let summary: Option<String> =
        sqlx::query_scalar("SELECT summary FROM run_summaries WHERE run_id = $1")
            .bind(run)
            .fetch_optional(pool)
            .await?;
    let rows = match summary {
        Some(text) => vec![serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)],
        None => {
            let ended: Option<Option<time::OffsetDateTime>> =
                sqlx::query_scalar("SELECT ended_at FROM telemetry_runs WHERE run_id = $1")
                    .bind(run)
                    .fetch_optional(pool)
                    .await?;
            match ended {
                None => vec![],
                Some(None) => vec![json!({"runId": run, "state": "open"})],
                Some(Some(_)) => vec![json!({"runId": run, "state": "ended_not_yet_summarized"})],
            }
        }
    };
    Ok(json!({ "rows": rows }))
}

async fn similar(
    pool: &PgPool,
    fingerprint: Option<&str>,
    code: Option<&str>,
    stage: Option<&str>,
    days: u32,
) -> Result<Value, QueryError> {
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events
          WHERE type = 'exception.raised'
            AND at > now() - make_interval(days => $4)
            AND ( ($1::text IS NOT NULL AND event->'data'->>'fingerprint' = $1)
               OR ($2::text IS NOT NULL AND event->'data'->>'code' = $2
                   AND ($3::text IS NULL OR event->'data'->>'stage' = $3)) )
          ORDER BY at DESC, id DESC
          LIMIT $5",
    )
    .bind(fingerprint)
    .bind(code)
    .bind(stage)
    .bind(days as i32)
    .bind(MAX_ROWS as i64 + 1)
    .fetch_all(pool)
    .await?;
    let rows: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "runId": e["runId"], "at": e["at"], "attempt": e["attempt"],
                "code": e["data"]["code"], "stage": e["data"]["stage"],
                "category": e["data"]["category"], "fingerprint": e["data"]["fingerprint"],
                "route": e["data"]["route"], "scriptDigest": e["scriptDigest"],
            })
        })
        .collect();
    Ok(json!({ "rows": rows }))
}

async fn last_good(pool: &PgPool, stage: &str) -> Result<Value, QueryError> {
    let event: Option<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events
          WHERE type = 'stage.ended' AND event->>'stage' = $1 AND event->'data'->>'outcome' = 'ok'
          ORDER BY at DESC, id DESC LIMIT 1",
    )
    .bind(stage)
    .fetch_optional(pool)
    .await?;
    let rows: Vec<Value> = event
        .iter()
        .map(|e| {
            json!({
                "runId": e["runId"], "at": e["at"], "attempt": e["attempt"],
                "durMs": e["data"]["durMs"], "scriptDigest": e["scriptDigest"],
                "envDigest": e["envDigest"],
            })
        })
        .collect();
    Ok(json!({ "rows": rows }))
}

/// Nearest-rank percentile of sorted values.
fn percentile(sorted: &[i64], p: f64) -> i64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn digest_key(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| "missing".to_string(), str::to_string)
}

async fn baseline(pool: &PgPool, stage: &str, last: u32) -> Result<Value, QueryError> {
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events
          WHERE type = 'stage.ended' AND event->>'stage' = $1 AND event->'data'->>'outcome' = 'ok'
          ORDER BY at DESC, id DESC LIMIT $2",
    )
    .bind(stage)
    .bind(last as i64)
    .fetch_all(pool)
    .await?;
    let mut by_script: BTreeMap<String, Vec<(i64, Value)>> = BTreeMap::new();
    for e in &events {
        by_script
            .entry(digest_key(&e["scriptDigest"]))
            .or_default()
            .push((e["data"]["durMs"].as_i64().unwrap_or(0), e["runId"].clone()));
    }
    let rows: Vec<Value> = by_script
        .into_iter()
        .map(|(script, samples)| {
            let mut durations: Vec<i64> = samples.iter().map(|(d, _)| *d).collect();
            durations.sort_unstable();
            let p90 = percentile(&durations, 90.0);
            let outliers: Vec<&Value> = samples
                .iter()
                .filter(|(d, _)| *d > p90)
                .map(|(_, r)| r)
                .take(5)
                .collect();
            json!({
                "scriptDigest": script, "count": durations.len(),
                "p50Ms": percentile(&durations, 50.0), "p90Ms": p90,
                "maxMs": durations.last(), "outlierRuns": outliers,
            })
        })
        .collect();
    Ok(json!({ "rows": rows, "stage": stage }))
}

/// What diff and env-diff need of one run.
struct RunFacts {
    stage_ms: BTreeMap<String, i64>,
    exceptions: Vec<Value>,
    last: Value,
}

async fn facts(pool: &PgPool, run: Uuid) -> Result<RunFacts, QueryError> {
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events WHERE run_id = $1 ORDER BY mono_ms, writer, seq",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    if events.is_empty() {
        return Err(QueryError::BadArgument(format!(
            "no telemetry for run {run}"
        )));
    }
    let mut stage_ms = BTreeMap::new();
    let mut exceptions = Vec::new();
    for e in &events {
        match e["type"].as_str() {
            Some("stage.ended") => {
                *stage_ms
                    .entry(e["stage"].as_str().unwrap_or("").to_string())
                    .or_insert(0) += e["data"]["durMs"].as_i64().unwrap_or(0)
            }
            Some("exception.raised") => exceptions.push(json!({
                "attempt": e["attempt"], "code": e["data"]["code"], "stage": e["data"]["stage"],
            })),
            _ => {}
        }
    }
    let last = events.last().cloned().unwrap_or(Value::Null);
    Ok(RunFacts {
        stage_ms,
        exceptions,
        last,
    })
}

async fn diff(pool: &PgPool, run: Uuid, against: Uuid) -> Result<Value, QueryError> {
    let (a, b) = (facts(pool, run).await?, facts(pool, against).await?);
    let stages: std::collections::BTreeSet<&String> =
        a.stage_ms.keys().chain(b.stage_ms.keys()).collect();
    let rows: Vec<Value> = stages
        .into_iter()
        .map(|stage| {
            let (x, y) = (a.stage_ms.get(stage), b.stage_ms.get(stage));
            json!({
                "stage": stage, "runMs": x, "againstMs": y,
                "deltaMs": x.zip(y).map(|(x, y)| x - y),
            })
        })
        .collect();
    let side = |f: &RunFacts| {
        json!({
            "scriptDigest": f.last["scriptDigest"], "envDigest": f.last["envDigest"],
            "exceptions": f.exceptions,
        })
    };
    Ok(json!({ "rows": rows, "runs": {"run": side(&a), "against": side(&b)} }))
}

async fn env_line(pool: &PgPool, digest: &Value) -> Result<Value, QueryError> {
    let Some(digest) = digest.as_str() else {
        return Ok(Value::Null);
    };
    let line: Option<String> = sqlx::query_scalar(
        "SELECT line FROM telemetry_index WHERE kind = 'env' AND record_key = $1",
    )
    .bind(digest)
    .fetch_optional(pool)
    .await?;
    Ok(line
        .and_then(|l| serde_json::from_str(&l).ok())
        .unwrap_or(Value::Null))
}

async fn env_diff(pool: &PgPool, run: Uuid, against: Uuid) -> Result<Value, QueryError> {
    let (a, b) = (facts(pool, run).await?, facts(pool, against).await?);
    let (env_a, env_b) = (
        env_line(pool, &a.last["envDigest"]).await?,
        env_line(pool, &b.last["envDigest"]).await?,
    );
    let mut rows = Vec::new();
    for field in ["scriptDigest", "taskVersion", "envDigest"] {
        let (x, y) = (&a.last[field], &b.last[field]);
        rows.push(json!({"field": field, "run": x, "against": y, "same": x == y}));
    }
    for field in [
        "engineVersion",
        "gitCommit",
        "migrationVersion",
        "postgresVersion",
        "osRelease",
    ] {
        let (x, y) = (&env_a[field], &env_b[field]);
        rows.push(json!({"field": field, "run": x, "against": y, "same": x == y}));
    }
    Ok(json!({ "rows": rows }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        let v = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        assert_eq!(percentile(&v, 50.0), 50);
        assert_eq!(percentile(&v, 90.0), 90);
        assert_eq!(percentile(&[7], 90.0), 7);
    }

    #[test]
    fn arguments_are_checked_before_anything_is_read() {
        let run = Uuid::now_v7();
        let refused = [
            Preset::Similar {
                fingerprint: None,
                code: None,
                stage: None,
                days: 60,
            },
            Preset::Similar {
                fingerprint: Some("sha256:0123456789ab".into()),
                code: Some("PARSE_ERROR".into()),
                stage: None,
                days: 60,
            },
            Preset::Similar {
                fingerprint: Some("x".into()),
                code: None,
                stage: None,
                days: 60,
            },
            Preset::Similar {
                fingerprint: None,
                code: Some("NOPE".into()),
                stage: None,
                days: 60,
            },
            Preset::Similar {
                fingerprint: None,
                code: Some("PARSE_ERROR".into()),
                stage: Some("deliver".into()),
                days: 60,
            },
            Preset::Similar {
                fingerprint: None,
                code: Some("PARSE_ERROR".into()),
                stage: None,
                days: 0,
            },
            Preset::LastGood { stage: "x".into() },
            Preset::Baseline {
                stage: "lookup".into(),
                last: 0,
            },
            Preset::Baseline {
                stage: "lookup".into(),
                last: 201,
            },
            Preset::Diff { run, against: run },
        ];
        for preset in refused {
            assert!(preset.check().is_err(), "{preset:?}");
        }
        assert!(
            Preset::Baseline {
                stage: "lookup".into(),
                last: 30
            }
            .check()
            .is_ok()
        );
    }

    #[test]
    fn answers_are_bounded() {
        let mut big = json!({"rows": (0..80).map(|i| json!({"i": i})).collect::<Vec<_>>()});
        assert!(bound(&mut big));
        assert_eq!(big["rows"].as_array().unwrap().len(), MAX_ROWS);
        let mut wide =
            json!({"rows": (0..10).map(|_| json!({"x": "a".repeat(10_000)})).collect::<Vec<_>>()});
        assert!(bound(&mut wide));
        assert!(canonical_line(&wide).len() <= MAX_BYTES);
        let mut small = json!({"rows": [1, 2]});
        assert!(!bound(&mut small));
    }
}
