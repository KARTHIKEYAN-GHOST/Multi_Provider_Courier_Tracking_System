//! DAF Phase 7: the passive miner (M14, spec 14 §4) and the transport ladder (M15, 14 §2-§7).
//!
//! **Miner.** Each result carries the network journal v2 of its lookup (names, shapes and
//! per-run value fingerprints; never a value). [`store`] keeps it in the result's transaction;
//! [`mine`] (a sweeper; zero network traffic, zero tokens) turns journals into the values-free
//! endpoint catalogue: one endpoint per (step, method, host, path template, field names), each
//! parameter classed by where its value came from:
//!
//! - `param`: equal to a run parameter's fingerprint (the tracking number);
//! - `token:response`: equal to a value an earlier answer of the same run carried;
//! - `const`: empty;
//! - `secret`: deny-listed by the worker (`h:REDACTED`): never eligible;
//! - `fingerprint`: device or behaviour telemetry (by name): never eligible, browser only;
//! - `unknown`: anything else (the endpoint is not explained).
//!
//! An endpoint becomes a candidate when its step allows a rung above the browser in the
//! manifest, the stage has no human input, the step is not irreversible, no request of the step
//! goes to a third party, and its template (parameters and their classes) stayed the same and
//! fully explained for [`STABLE_RUNS`] runs in a row. A changed template is drift: a step that
//! uses it is demoted at once.
//!
//! **Ladder.** A step's state (14 §6.1):
//!
//! ```text
//! browser_only → candidate ─T1 owner budget─► approved_shadow → shadowing(k/10) → promotable
//!   ─T2 owner─► primary_with_fallback ─10 runs, 0 fallbacks─► promoted
//! mismatch, failed probe, drift or fallback → demoted (owner budget again); twice in 30 days → candidate
//! stop condition → rejected and the kill switch trips; rejected / banned → only the owner
//! ```
//!
//! The worker asks [`plan`] before a step that has a cheaper implementation; anything but the
//! browser needs probing turned on by a person (no row = off; a stop condition turns it off and
//! only a person turns it on again). A probe also needs the owner's live budget, at most one per
//! run, never on a retry, during a hold or a repair, or while the task is recording or
//! supervised. Every 10th run of a promoted step uses the browser (keep-alive). What the worker
//! did comes back with the result ([`apply`]): only attempts matching a plan the Engine handed
//! out count.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::credentials::{Audit, audit};
use crate::observe::writer::{self, Writer};
use crate::task::manifest::{Manifest, TransportKind};

/// Runs in a row an endpoint's template must stay the same and explained (14 §4.4).
pub const STABLE_RUNS: i32 = 5;
/// Equal shadow runs before a step is promotable (14 §6.1).
pub const SHADOW_EQUAL: i32 = 10;
/// Primary runs without a fallback before a step is promoted.
pub const PRIMARY_RUNS: i32 = 10;
/// Every n-th run of a promoted step uses the browser.
pub const KEEPALIVE_EVERY: i32 = 10;
/// Words of a field name that mark device or behaviour telemetry.
const FINGERPRINT_WORDS: [&str; 8] = [
    "fingerprint",
    "sensor",
    "telemetry",
    "bmak",
    "abck",
    "signature",
    "deviceid",
    "_px",
];

fn digest8(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..4])
}

fn name_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 40
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

// ------------------------------------------------------------------------------------- store

/// Keeps a result's journal v2 and transport attempts (in the result's transaction), and
/// applies the attempts. Nothing to do for a result without them.
pub async fn store(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
    metrics: Option<&Value>,
) -> Result<(), sqlx::Error> {
    let Some(metrics) = metrics else {
        return Ok(());
    };
    let lines = metrics.get("journal").filter(|v| v.is_array());
    let attempts = metrics.get("transport").filter(|v| v.is_array());
    if lines.is_none() && attempts.is_none() {
        return Ok(());
    }
    let task_key: Option<String> = sqlx::query_scalar(
        "SELECT a.key FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id WHERE j.id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(task_key) = task_key else {
        return Ok(());
    };
    let params = metrics
        .get("run_params")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    sqlx::query(
        "INSERT INTO daf_run_journals (job_id, attempt, task_key, lines, run_params, attempts)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(&task_key)
    .bind(lines.cloned().unwrap_or_else(|| json!([])))
    .bind(params)
    .bind(attempts.cloned().unwrap_or_else(|| json!([])))
    .execute(&mut *conn)
    .await?;
    if let Some(Value::Array(list)) = attempts {
        apply(conn, &task_key, job_id, attempt, list).await?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------------- miner

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "in")]
    pub place: String,
    pub provenance: String,
}

/// One endpoint as one run saw it.
#[derive(Debug, Clone)]
struct Seen {
    stage: String,
    step: String,
    method: String,
    origin: String,
    path_template: String,
    field_names: Vec<String>,
    shape_digest: String,
    params: Vec<Param>,
    statuses: Vec<i64>,
    calls: i32,
    content_type: Option<String>,
    download: bool,
    /// DAF Phase 11: each answer's time and size, as the journal gave them.
    durations: Vec<i64>,
    sizes: Vec<i64>,
}

impl Seen {
    fn endpoint_id(&self, task_key: &str) -> String {
        let key = format!(
            "{task_key}\n{}\n{}\n{}\n{}\n{}\n{}",
            self.stage, self.step, self.method, self.origin, self.path_template, self.shape_digest
        );
        format!("ep_{}", digest8(&key))
    }

    fn template_digest(&self) -> String {
        let mut parts: Vec<String> = self
            .params
            .iter()
            .map(|p| format!("{}|{}|{}", p.name, p.place, p.provenance))
            .collect();
        parts.sort();
        format!("t:{}", digest8(&parts.join("\n")))
    }

    fn explained(&self) -> bool {
        self.params.iter().all(|p| {
            matches!(
                p.provenance.as_str(),
                "param" | "token:response" | "const" | "config"
            )
        })
    }

    fn never(&self) -> Option<&'static str> {
        if self.params.iter().any(|p| p.provenance == "secret") {
            Some("secret_parameter")
        } else if self.params.iter().any(|p| p.provenance == "fingerprint") {
            Some("fingerprint_parameter")
        } else {
            None
        }
    }
}

/// The median (the lower one of an even count); `None` for none.
fn median(values: &[i64]) -> Option<i64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len().saturating_sub(1) / 2).copied()
}

fn str_of<'a>(line: &'a Value, key: &str) -> Option<&'a str> {
    line.get(key).and_then(Value::as_str)
}

/// Classes each request's parameters (14 §4.2) and groups the requests into endpoints. Third-
/// party requests are not endpoints; they mark their step. Pure: no I/O.
fn read_journal(lines: &[Value], run_params: &Value) -> (Vec<Seen>, BTreeSet<(String, String)>) {
    let params: BTreeSet<&str> = run_params
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(Value::as_str)
                .filter(|fp| *fp != "h:REDACTED")
                .collect()
        })
        .unwrap_or_default();
    let mut answered: BTreeSet<String> = BTreeSet::new();
    let mut by_endpoint: BTreeMap<String, Seen> = BTreeMap::new();
    let mut requests: BTreeMap<i64, String> = BTreeMap::new();
    let mut third_party = BTreeSet::new();
    let mut ordered: Vec<&Value> = lines.iter().collect();
    ordered.sort_by_key(|l| l.get("seq").and_then(Value::as_i64).unwrap_or(0));
    for line in ordered {
        let stage = str_of(line, "stage")
            .filter(|s| name_ok(s))
            .unwrap_or("lookup")
            .to_string();
        let step = str_of(line, "step")
            .filter(|s| name_ok(s))
            .unwrap_or("main")
            .to_string();
        let fields = line
            .get("fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let req_id = line.get("req_id").and_then(Value::as_i64).unwrap_or(0);
        if str_of(line, "phase") == Some("response") {
            for field in &fields {
                if let Some(fp) = str_of(field, "fp").filter(|fp| *fp != "h:REDACTED") {
                    answered.insert(fp.to_string());
                }
            }
            if let Some(seen) = requests.get(&req_id).and_then(|k| by_endpoint.get_mut(k)) {
                if let Some(status) = line.get("status").and_then(Value::as_i64) {
                    seen.statuses.push(status);
                }
                if let Some(kind) = str_of(line, "content_type") {
                    seen.content_type = Some(kind.to_string());
                }
                seen.download |= line
                    .get("download")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(ms) = line
                    .get("dur_ms")
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 0)
                {
                    seen.durations.push(ms);
                }
                if let Some(n) = line
                    .get("resp_bytes")
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 0)
                {
                    seen.sizes.push(n);
                }
            }
            continue;
        }
        if line
            .get("third_party")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            third_party.insert((stage, step));
            continue;
        }
        let mut list: Vec<Param> = fields
            .iter()
            .filter_map(|field| {
                let name = str_of(field, "name")?.to_string();
                let place = str_of(field, "in")?.to_string();
                let fp = str_of(field, "fp")?;
                let lowered = name.to_ascii_lowercase();
                let provenance = if fp == "h:REDACTED" {
                    "secret"
                } else if FINGERPRINT_WORDS.iter().any(|w| lowered.contains(w)) {
                    "fingerprint"
                } else if params.contains(fp) {
                    "param"
                } else if answered.contains(fp) {
                    "token:response"
                } else if str_of(field, "shape") == Some("s:empty:0") {
                    "const"
                } else {
                    "unknown"
                };
                Some(Param {
                    name,
                    place,
                    provenance: provenance.into(),
                })
            })
            .collect();
        list.sort_by(|a, b| (&a.name, &a.place).cmp(&(&b.name, &b.place)));
        list.dedup_by(|a, b| a.name == b.name && a.place == b.place);
        let mut names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
        names.dedup();
        let seen = Seen {
            stage,
            step,
            method: str_of(line, "method").unwrap_or("GET").to_string(),
            origin: str_of(line, "origin").unwrap_or("").to_string(),
            path_template: str_of(line, "path_template").unwrap_or("/").to_string(),
            field_names: names,
            shape_digest: str_of(line, "shape_digest")
                .unwrap_or("fn:00000000")
                .to_string(),
            params: list,
            statuses: Vec::new(),
            calls: 1,
            content_type: None,
            download: false,
            durations: Vec::new(),
            sizes: Vec::new(),
        };
        let key = seen.endpoint_id("");
        requests.insert(req_id, key.clone());
        match by_endpoint.get_mut(&key) {
            // The same endpoint again in this run: a parameter unexplained in any call is.
            Some(known) => {
                known.calls += 1;
                for p in seen.params {
                    if let Some(k) = known
                        .params
                        .iter_mut()
                        .find(|k| k.name == p.name && k.place == p.place)
                        && k.provenance != p.provenance
                        && p.provenance != "param"
                    {
                        k.provenance = worst(&k.provenance, &p.provenance).into();
                    }
                }
            }
            None => {
                by_endpoint.insert(key, seen);
            }
        }
    }
    (by_endpoint.into_values().collect(), third_party)
}

fn worst<'a>(a: &'a str, b: &'a str) -> &'a str {
    let rank = |p: &str| match p {
        "secret" => 5,
        "fingerprint" => 4,
        "unknown" => 3,
        "token:response" => 2,
        "const" => 1,
        _ => 0,
    };
    if rank(a) >= rank(b) { a } else { b }
}

/// The highest rung the manifest allows a step (`browser` when it declares none), and why it
/// may not leave the browser at all.
pub fn allowed(
    manifest: &Manifest,
    stage: &str,
    step: &str,
) -> (TransportKind, Option<&'static str>) {
    let Some(s) = manifest.stages.get(stage) else {
        return (TransportKind::Browser, Some("unknown_stage"));
    };
    if s.human_input.is_some() {
        return (TransportKind::Browser, Some("human_input"));
    }
    let never_probe = manifest
        .transport_policy
        .iter()
        .any(|p| p.never_probe.iter().any(|n| n == stage));
    if never_probe {
        return (TransportKind::Browser, Some("never_probe"));
    }
    let st = s.steps.get(step);
    if st.is_some_and(|st| st.irreversible) || s.irreversible {
        return (TransportKind::Browser, Some("irreversible"));
    }
    let Some(t) = st
        .and_then(|st| st.transport.as_ref())
        .or(s.transport.as_ref())
    else {
        return (TransportKind::Browser, Some("not_declared"));
    };
    let mut top = t
        .allowed
        .iter()
        .copied()
        .max()
        .unwrap_or(TransportKind::Browser);
    if let Some(max) = t.max_transport {
        top = top.min(max);
    }
    if t.never_direct == Some(true) && top == TransportKind::Direct {
        top = TransportKind::HybridInpage;
    }
    if top == TransportKind::Browser {
        (top, Some("not_allowed"))
    } else {
        (top, None)
    }
}

/// Mines up to `limit` journals not mined yet; returns how many. Each in its own transaction.
pub async fn mine(pool: &PgPool, manifest: &Manifest, limit: i64) -> Result<u64, sqlx::Error> {
    let mut done = 0;
    // The traces kept for an open exception: emptied once it closed, or after 30 days.
    sqlx::query(
        "UPDATE daf_run_journals r SET lines = '[]'::jsonb
          WHERE r.mined_at IS NOT NULL AND r.lines <> '[]'::jsonb
            AND (r.mined_at < now() - interval '30 days'
                 OR NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                 WHERE j.id = r.job_id AND j.run_state = 'agent_review_required')
                 OR EXISTS (SELECT 1 FROM daf_handoff_state h
                             WHERE h.job_id = r.job_id
                               AND (h.superseded OR h.disposition = 'delivered')))",
    )
    .execute(pool)
    .await?;
    for _ in 0..limit {
        let mut tx = pool.begin().await?;
        let row = sqlx::query(
            "SELECT job_id, attempt, task_key, lines, run_params FROM daf_run_journals
              WHERE mined_at IS NULL ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            break;
        };
        let job_id: Uuid = row.get("job_id");
        let attempt: i32 = row.get("attempt");
        let task_key: String = row.get("task_key");
        let lines: Value = row.get("lines");
        let run_params: Value = row.get("run_params");
        let lines = lines.as_array().cloned().unwrap_or_default();
        if let Err(error) =
            mine_one(&mut tx, manifest, &task_key, job_id, &lines, &run_params).await
        {
            // One journal the miner cannot read must not hold up the others: it is dropped.
            tx.rollback().await?;
            tracing::warn!(error = %error, job = %job_id, "a journal could not be mined; it is dropped");
            tx = pool.begin().await?;
        }
        // Mined once; the lines are emptied (fingerprints are of no use after the run),
        // except while the run's exception is open (13 §9: the network trace stays with the
        // agent's evidence; names and shapes only). Retention empties those later.
        sqlx::query(
            "UPDATE daf_run_journals SET mined_at = now(),
                    lines = CASE WHEN open THEN lines ELSE '[]'::jsonb END,
                    run_params = '{}'::jsonb
               FROM (SELECT EXISTS (SELECT 1 FROM tracking_jobs j
                                     WHERE j.id = $1 AND j.run_state = 'agent_review_required')
                            AS open) o
              WHERE job_id = $1 AND attempt = $2",
        )
        .bind(job_id)
        .bind(attempt)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        done += 1;
    }
    Ok(done)
}

async fn mine_one(
    conn: &mut PgConnection,
    manifest: &Manifest,
    task_key: &str,
    job_id: Uuid,
    lines: &[Value],
    run_params: &Value,
) -> Result<(), sqlx::Error> {
    let (seen, third_party) = read_journal(lines, run_params);
    let mut per_step: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    let mut drifted: BTreeMap<String, &'static str> = BTreeMap::new();
    for s in &seen {
        let id = s.endpoint_id(task_key);
        let digest = s.template_digest();
        let explained = s.explained();
        let (top, not_allowed) = allowed(manifest, &s.stage, &s.step);
        let blocked = s
            .never()
            .or(third_party
                .contains(&(s.stage.clone(), s.step.clone()))
                .then_some("third_party"))
            .or(not_allowed);
        let unexplained = s
            .params
            .iter()
            .filter(|p| p.provenance == "unknown")
            .count() as i32;
        let response = json!({
            "statuses": s.statuses, "contentType": s.content_type, "download": s.download,
        });
        let row = sqlx::query(
            "SELECT template_digest, template_stable_runs, explained_runs FROM daf_endpoints
              WHERE endpoint_id = $1 FOR UPDATE",
        )
        .bind(&id)
        .fetch_optional(&mut *conn)
        .await?;
        let (stable, explained_runs, drift) = match row {
            None => (1, i32::from(explained), false),
            Some(r) => {
                let same = r.get::<String, _>("template_digest") == digest;
                let stable = if same {
                    r.get::<i32, _>("template_stable_runs") + 1
                } else {
                    1
                };
                let runs = if explained && same {
                    r.get::<i32, _>("explained_runs") + 1
                } else {
                    i32::from(explained)
                };
                (stable, runs, !same)
            }
        };
        let status = if blocked.is_some() {
            "ineligible"
        } else if stable >= STABLE_RUNS && explained_runs >= STABLE_RUNS {
            "candidate"
        } else if explained {
            "explained"
        } else {
            "observed"
        };
        sqlx::query(
            "INSERT INTO daf_endpoints (endpoint_id, task_key, stage, step, method, origin, path_template,
                 field_names, shape_digest, params, response, runs_seen, template_digest,
                 template_stable_runs, explained_runs, unexplained_params, status, blocked_by, max_transport)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $13, $14, $15, $16, $17, $18)
             ON CONFLICT (endpoint_id) DO UPDATE SET
                 params = EXCLUDED.params, response = EXCLUDED.response,
                 runs_seen = daf_endpoints.runs_seen + 1, template_digest = EXCLUDED.template_digest,
                 template_stable_runs = EXCLUDED.template_stable_runs,
                 explained_runs = EXCLUDED.explained_runs,
                 unexplained_params = EXCLUDED.unexplained_params, status = EXCLUDED.status,
                 blocked_by = EXCLUDED.blocked_by, max_transport = EXCLUDED.max_transport,
                 last_seen = now()",
        )
        .bind(&id)
        .bind(task_key)
        .bind(&s.stage)
        .bind(&s.step)
        .bind(&s.method)
        .bind(&s.origin)
        .bind(&s.path_template)
        .bind(json!(s.field_names))
        .bind(&s.shape_digest)
        .bind(json!(s.params))
        .bind(response)
        .bind(&digest)
        .bind(stable)
        .bind(explained_runs)
        .bind(unexplained)
        .bind(status)
        .bind(blocked)
        .bind(if blocked.is_some() { "browser" } else { top.as_str() })
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO daf_endpoint_runs (job_id, endpoint_id, calls, statuses, template_digest, explained,
                                            p50_ms, max_ms, resp_bytes_p50)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(job_id)
        .bind(&id)
        .bind(s.calls)
        .bind(json!(s.statuses))
        .bind(&digest)
        .bind(explained)
        .bind(median(&s.durations).map(|n| n.min(i64::from(i32::MAX)) as i32))
        .bind(s.durations.iter().max().map(|n| (*n).min(i64::from(i32::MAX)) as i32))
        .bind(median(&s.sizes))
        .execute(&mut *conn)
        .await?;
        if drift || blocked.is_some() {
            drifted.insert(id.clone(), if drift { "drift" } else { "ineligible" });
        }
        per_step
            .entry((s.stage.clone(), s.step.clone()))
            .or_default()
            .push((id, status.to_string()));
    }
    // Drift demotes a step in use before its next use: its endpoint's template changed, the
    // endpoint became ineligible, or the step's requests are no longer that one endpoint (a
    // field added or removed is another endpoint). Steps are locked in (stage, step) order.
    let in_use: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT stage, step, endpoint_id FROM daf_transport_steps
          WHERE task_key = $1 AND state = ANY($2) ORDER BY stage, step FOR UPDATE",
    )
    .bind(task_key)
    .bind(&IN_USE[..])
    .fetch_all(&mut *conn)
    .await?;
    for (stage, step, endpoint) in in_use {
        let seen = per_step.get(&(stage.clone(), step.clone()));
        let reason = match (&endpoint, seen) {
            (Some(id), _) if drifted.contains_key(id) => Some(drifted[id]),
            (Some(id), Some(list)) if !(list.len() == 1 && &list[0].0 == id) => Some("drift"),
            _ => None,
        };
        if let Some(reason) = reason {
            demote(conn, task_key, &stage, &step, reason).await?;
        }
    }
    // A step is a candidate when it has one endpoint, and that endpoint is.
    for ((stage, step), endpoints) in per_step {
        if let [(id, status)] = endpoints.as_slice()
            && status == "candidate"
        {
            let (top, _) = allowed(manifest, &stage, &step);
            sqlx::query(
                    "INSERT INTO daf_transport_steps (task_key, stage, step, endpoint_id, state, transport)
                     VALUES ($1, $2, $3, $4, 'candidate', $5)
                     ON CONFLICT (task_key, stage, step) DO UPDATE SET
                         endpoint_id = EXCLUDED.endpoint_id, transport = EXCLUDED.transport,
                         state = 'candidate', updated_at = now()
                      WHERE daf_transport_steps.state = 'browser_only'",
                )
                .bind(task_key)
                .bind(&stage)
                .bind(&step)
                .bind(id)
                .bind(top.as_str())
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// States in which a step uses (or tries) its cheaper rung.
const IN_USE: [&str; 5] = [
    "approved_shadow",
    "shadowing",
    "promotable",
    "primary_with_fallback",
    "promoted",
];

/// Demotes a step (its row locked by the caller or in `IN_USE`): `demoted`, or back to
/// `candidate` when it was demoted already in the last 30 days. Counts are reset; the owner's
/// live budgets for it are revoked.
async fn demote(
    conn: &mut PgConnection,
    task_key: &str,
    stage: &str,
    step: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let to: String = sqlx::query_scalar(
        "UPDATE daf_transport_steps SET
             state = CASE WHEN EXISTS (
                     SELECT 1 FROM jsonb_array_elements_text(demotions) d
                      WHERE d::timestamptz > now() - interval '30 days')
                 THEN 'candidate' ELSE 'demoted' END,
             demotions = demotions || to_jsonb(now()::text),
             shadow_equal = 0, variants = '[]', primary_runs = 0, runs_since = 0,
             reason = $4, updated_at = now()
          WHERE task_key = $1 AND stage = $2 AND step = $3
          RETURNING state",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .bind(reason)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE daf_probe_budgets SET revoked = true
          WHERE task_key = $1 AND stage = $2 AND step = $3 AND NOT revoked",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .execute(&mut *conn)
    .await?;
    audit(
        conn,
        Audit {
            actor_type: "engine",
            action: "transport.demoted",
            reason: Some(reason),
            details: Some(json!({"task": task_key, "stage": stage, "step": step, "to": to})),
            ..Audit::default()
        },
    )
    .await
}

// -------------------------------------------------------------------------------------- plan

/// The Engine's decision for one step of a job (spec 14 §3, §5).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub mode: &'static str,
    pub transport: String,
    pub endpoint_id: Option<String>,
    pub budget_id: Option<Uuid>,
    pub read_only: bool,
    pub sequence_neutral: bool,
    /// Why it is the browser (for logs and tests).
    pub why: &'static str,
}

impl Plan {
    fn browser(why: &'static str) -> Plan {
        Plan {
            mode: "browser",
            transport: "browser".into(),
            endpoint_id: None,
            budget_id: None,
            read_only: true,
            sequence_neutral: false,
            why,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum PlanError {
    /// The job is not this worker's, or not running this attempt.
    NotYours,
    BadName,
}

/// Whether probing is on for `task_key`: the global row and the task's (if any) on, neither tripped.
async fn probing(conn: &mut PgConnection, task_key: &str) -> Result<bool, sqlx::Error> {
    let rows: Vec<(String, bool, Option<String>)> = sqlx::query_as(
        "SELECT scope, probing, tripped FROM daf_transport_switch WHERE scope IN ('all', $1)",
    )
    .bind(task_key)
    .fetch_all(&mut *conn)
    .await?;
    let all_on = rows
        .iter()
        .any(|(s, on, t)| s == "all" && *on && t.is_none());
    let task_off = rows
        .iter()
        .any(|(s, on, t)| s == task_key && (!*on || t.is_some()));
    Ok(all_on && !task_off)
}

/// Decides the transport for `stage.step` of the job's current attempt; records the plan.
pub async fn plan(
    pool: &PgPool,
    manifest: &Manifest,
    adapter_id: Uuid,
    job_id: Uuid,
    attempt: i32,
    stage: &str,
    step: &str,
) -> Result<Result<Plan, PlanError>, sqlx::Error> {
    if !name_ok(stage) || !name_ok(step) {
        return Ok(Err(PlanError::BadName));
    }
    let mut tx = pool.begin().await?;
    let job: Option<(Uuid, String, i32, String)> = sqlx::query_as(
        "SELECT j.adapter_id, a.key, j.attempt, j.status::text
           FROM tracking_jobs j JOIN adapters a ON a.id = j.adapter_id WHERE j.id = $1
            FOR UPDATE OF j",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((owner, task_key, current, status)) = job else {
        return Ok(Err(PlanError::NotYours));
    };
    if owner != adapter_id || current != attempt || status != "PROCESSING" {
        return Ok(Err(PlanError::NotYours));
    }
    let decided = decide(&mut tx, manifest, &task_key, job_id, attempt, stage, step).await?;
    let mode = decided.mode;
    sqlx::query(
        "INSERT INTO daf_transport_plans (job_id, attempt, stage, step, task_key, mode, transport, endpoint_id, budget_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (job_id, attempt, stage, step) DO NOTHING",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(stage)
    .bind(step)
    .bind(&task_key)
    .bind(mode)
    .bind(&decided.transport)
    .bind(&decided.endpoint_id)
    .bind(decided.budget_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(decided))
}

async fn decide(
    conn: &mut PgConnection,
    manifest: &Manifest,
    task_key: &str,
    job_id: Uuid,
    attempt: i32,
    stage: &str,
    step: &str,
) -> Result<Plan, sqlx::Error> {
    // A step asked twice in one attempt gets the browser (one plan per step and attempt).
    let asked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_transport_plans
                         WHERE job_id = $1 AND attempt = $2 AND stage = $3 AND step = $4)",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(stage)
    .bind(step)
    .fetch_one(&mut *conn)
    .await?;
    if asked {
        return Ok(Plan::browser("asked_before"));
    }
    let (top, not_allowed) = allowed(manifest, stage, step);
    if not_allowed.is_some() {
        return Ok(Plan::browser("not_allowed"));
    }
    if !probing(conn, task_key).await? {
        return Ok(Plan::browser("switch_off"));
    }
    let row = sqlx::query(
        "SELECT s.state, s.transport, s.endpoint_id, s.runs_since, e.status AS endpoint_status
           FROM daf_transport_steps s LEFT JOIN daf_endpoints e ON e.endpoint_id = s.endpoint_id
          WHERE s.task_key = $1 AND s.stage = $2 AND s.step = $3 FOR UPDATE OF s",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(Plan::browser("browser_only"));
    };
    let state: String = row.get("state");
    if !IN_USE.contains(&state.as_str()) || state == "promotable" {
        return Ok(Plan::browser("state"));
    }
    // Drift demotes before use: the endpoint must still be a candidate.
    if row.get::<Option<String>, _>("endpoint_status").as_deref() != Some("candidate") {
        demote(conn, task_key, stage, step, "drift").await?;
        return Ok(Plan::browser("drift"));
    }
    let wanted: String = row.get("transport");
    let rung = match wanted.as_str() {
        "hybrid:tap" => TransportKind::HybridTap,
        "direct" => TransportKind::Direct,
        _ => TransportKind::HybridInpage,
    }
    .min(top);
    let props = manifest
        .stages
        .get(stage)
        .and_then(|s| {
            s.steps
                .get(step)
                .and_then(|st| st.transport.as_ref())
                .or(s.transport.as_ref())
        })
        .and_then(|t| t.properties.as_ref());
    let read_only = props.and_then(|p| p.read_only).unwrap_or(false);
    let sequence_neutral = props.and_then(|p| p.sequence_neutral).unwrap_or(false);
    let base = Plan {
        mode: "browser",
        transport: rung.as_str().into(),
        endpoint_id: row.get("endpoint_id"),
        budget_id: None,
        read_only,
        sequence_neutral,
        why: "",
    };
    // Exclusions (14 §5): a retry, a hold, a repair, a task not in production (recording,
    // supervised ...).
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_holds WHERE job_id = $1 AND state IN ('armed', 'held'))
             OR EXISTS (SELECT 1 FROM repair_tasks WHERE adapter_key = $2 AND status IN ('pending', 'running'))
             OR EXISTS (SELECT 1 FROM daf_task_lifecycle WHERE task_key = $2 AND state <> 'production')",
    )
    .bind(job_id)
    .bind(task_key)
    .fetch_one(&mut *conn)
    .await?;
    if attempt > 1 || held {
        return Ok(Plan::browser("excluded"));
    }
    if matches!(state.as_str(), "primary_with_fallback" | "promoted") {
        let runs: i32 = row.get::<i32, _>("runs_since") + 1;
        sqlx::query(
            "UPDATE daf_transport_steps SET runs_since = $4, updated_at = now()
              WHERE task_key = $1 AND stage = $2 AND step = $3",
        )
        .bind(task_key)
        .bind(stage)
        .bind(step)
        .bind(runs)
        .execute(&mut *conn)
        .await?;
        if runs % KEEPALIVE_EVERY == 0 {
            return Ok(Plan {
                mode: "keepalive_browser",
                transport: "browser".into(),
                why: "keepalive",
                ..base
            });
        }
        return Ok(Plan {
            mode: "primary",
            why: "promoted",
            ..base
        });
    }
    // A probe (shadow): at most one per run, within the owner's live budget.
    let probed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM daf_transport_plans WHERE job_id = $1 AND mode = 'shadow')",
    )
    .bind(job_id)
    .fetch_one(&mut *conn)
    .await?;
    if probed {
        return Ok(Plan::browser("one_probe_per_run"));
    }
    let budget: Option<(Uuid, String)> = sqlx::query_as(
        "UPDATE daf_probe_budgets b SET used = used + 1
          WHERE b.id = (
                SELECT id FROM daf_probe_budgets
                 WHERE task_key = $1 AND stage = $2 AND step = $3 AND NOT revoked
                   AND expires_at > now() AND used < total
                   AND consecutive_failures < max_consecutive_failures
                   AND (SELECT count(*) FROM daf_transport_plans p
                         WHERE p.budget_id = daf_probe_budgets.id AND p.at > now() - interval '1 day') < per_day
                 ORDER BY approved_at DESC LIMIT 1 FOR UPDATE)
          RETURNING b.id, b.level",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((budget_id, level)) = budget else {
        return Ok(Plan::browser("no_budget"));
    };
    // The budget's level caps the probe (14 §5): L1 the zero-traffic tap comparison, L2 the
    // in-page shadow, L4 direct (L2 and L4 only with the terms confirmed).
    let cap = match level.as_str() {
        "L4" => TransportKind::Direct,
        "L2" => TransportKind::HybridInpage,
        _ => TransportKind::HybridTap,
    };
    let transport = rung.min(cap).as_str().to_string();
    Ok(Plan {
        mode: "shadow",
        transport,
        budget_id: Some(budget_id),
        why: "probe",
        ..base
    })
}

// ------------------------------------------------------------------------------------- apply

/// Applies a result's transport attempts (in the result's transaction). An attempt counts only
/// when it matches the plan handed out for its step and is not applied yet.
async fn apply(
    conn: &mut PgConnection,
    task_key: &str,
    job_id: Uuid,
    attempt_no: i32,
    attempts: &[Value],
) -> Result<(), sqlx::Error> {
    // Step rows are locked in (stage, step) order, as everywhere else (no deadlock).
    let mut sorted: Vec<&Value> = attempts.iter().take(5).collect();
    sorted.sort_by_key(|a| {
        (
            str_of(a, "stage").unwrap_or(""),
            str_of(a, "step").unwrap_or(""),
        )
    });
    for a in sorted {
        let (Some(stage), Some(step)) = (str_of(a, "stage"), str_of(a, "step")) else {
            continue;
        };
        let plan: Option<(String, String, Option<Uuid>)> = sqlx::query_as(
            "UPDATE daf_transport_plans SET applied = true
              WHERE job_id = $1 AND attempt = $2 AND stage = $3 AND step = $4 AND NOT applied
              RETURNING mode, transport, budget_id",
        )
        .bind(job_id)
        .bind(attempt_no)
        .bind(stage)
        .bind(step)
        .fetch_optional(&mut *conn)
        .await?;
        let mode = str_of(a, "mode").unwrap_or("browser");
        let outcome = str_of(a, "outcome").unwrap_or("skipped");
        let transport = str_of(a, "transport").unwrap_or("browser");
        let Some((planned, planned_transport, budget_id)) = plan else {
            continue;
        };
        let matches = match planned.as_str() {
            "primary" => {
                (mode == "primary" && transport == planned_transport) || mode == "fallback"
            }
            "shadow" => mode == "shadow",
            _ => false,
        };
        let decision = if matches {
            decide_attempt(conn, task_key, stage, step, &planned, a, budget_id).await?
        } else {
            "none"
        };
        sqlx::query(
            "INSERT INTO daf_transport_attempts (job_id, task_key, stage, step, transport, mode, outcome, attempt, decision)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(job_id)
        .bind(task_key)
        .bind(stage)
        .bind(step)
        .bind(transport)
        .bind(mode)
        .bind(outcome)
        .bind(a)
        .bind(decision)
        .execute(&mut *conn)
        .await?;
        let event = json!({
            "task": task_key, "stageName": stage, "stepName": step, "transport": transport,
            "mode": mode, "outcome": outcome, "decision": decision,
            "durMs": a.get("dur_ms").and_then(Value::as_i64).unwrap_or(0).clamp(0, 3_600_000),
        });
        let mut savepoint = sqlx::Connection::begin(&mut *conn).await?;
        match writer::append(&mut savepoint, Writer::Broker, "transport.attempt", event).await {
            Ok(_) => savepoint.commit().await?,
            Err(_) => {
                savepoint.rollback().await?;
                tracing::warn!(task = task_key, "transport telemetry not written");
            }
        }
    }
    Ok(())
}

async fn decide_attempt(
    conn: &mut PgConnection,
    task_key: &str,
    stage: &str,
    step: &str,
    planned: &str,
    a: &Value,
    budget_id: Option<Uuid>,
) -> Result<&'static str, sqlx::Error> {
    let row: Option<(String, i32, Value, i32)> = sqlx::query_as(
        "SELECT state, shadow_equal, variants, primary_runs FROM daf_transport_steps
          WHERE task_key = $1 AND stage = $2 AND step = $3 FOR UPDATE",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, equal_runs, variants, primary_runs)) = row else {
        return Ok("none");
    };
    if !IN_USE.contains(&state.as_str()) {
        return Ok("none");
    }
    if let Some(stop) = str_of(a, "stop") {
        trip(conn, task_key, stage, step, stop).await?;
        return Ok("tripped");
    }
    let outcome = str_of(a, "outcome").unwrap_or("skipped");
    let sent = a.get("sent").and_then(Value::as_bool).unwrap_or(false);
    if planned == "shadow" {
        if !sent {
            // Nothing was sent. The probe stays counted: the budget counts the probes handed
            // out, not what a worker claims. A failed precheck demotes the step (14 §6.1: the
            // template or a parameter no longer resolves); the real path failing first does not.
            if a.get("precheck_ok").and_then(Value::as_bool) == Some(false) {
                demote(conn, task_key, stage, step, "precheck").await?;
                return Ok("demoted");
            }
            return Ok("none");
        }
        if outcome != "equal" {
            if let Some(id) = budget_id {
                sqlx::query(
                    "UPDATE daf_probe_budgets SET consecutive_failures = consecutive_failures + 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
            demote(
                conn,
                task_key,
                stage,
                step,
                if outcome == "mismatch" {
                    "mismatch"
                } else {
                    "probe_failed"
                },
            )
            .await?;
            return Ok("demoted");
        }
        if let Some(id) = budget_id {
            sqlx::query("UPDATE daf_probe_budgets SET consecutive_failures = 0 WHERE id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
        let mut kinds: BTreeSet<String> = variants
            .as_array()
            .map(|v| {
                v.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(variant) = str_of(a, "variant").filter(|v| v.len() <= 20) {
            kinds.insert(variant.to_string());
        }
        let equal_runs = equal_runs + 1;
        let to = if equal_runs >= SHADOW_EQUAL && kinds.len() >= 2 {
            "promotable"
        } else {
            "shadowing"
        };
        sqlx::query(
            "UPDATE daf_transport_steps SET shadow_equal = $4, variants = $5, state = $6, updated_at = now()
              WHERE task_key = $1 AND stage = $2 AND step = $3",
        )
        .bind(task_key)
        .bind(stage)
        .bind(step)
        .bind(equal_runs)
        .bind(json!(kinds))
        .bind(to)
        .execute(&mut *conn)
        .await?;
        return Ok(if to == "promotable" {
            "promotable"
        } else {
            "counted"
        });
    }
    // primary
    if str_of(a, "mode") == Some("fallback") || outcome != "ok" {
        demote(conn, task_key, stage, step, "fallback").await?;
        return Ok("demoted");
    }
    let runs = primary_runs + 1;
    let to = if state == "primary_with_fallback" && runs >= PRIMARY_RUNS {
        "promoted"
    } else {
        state.as_str()
    };
    sqlx::query(
        "UPDATE daf_transport_steps SET primary_runs = $4, state = $5, updated_at = now()
          WHERE task_key = $1 AND stage = $2 AND step = $3",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .bind(runs)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    Ok(if to == "promoted" && state != "promoted" {
        "promoted"
    } else {
        "counted"
    })
}

/// A stop condition: probing is turned off for the task (only a person turns it on again), the
/// step is rejected, and its budgets revoked.
async fn trip(
    conn: &mut PgConnection,
    task_key: &str,
    stage: &str,
    step: &str,
    stop: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO daf_transport_switch (scope, probing, tripped, set_by) VALUES ($1, false, $2, 'system')
         ON CONFLICT (scope) DO UPDATE SET probing = false, tripped = EXCLUDED.tripped,
             set_by = 'system', set_at = now()",
    )
    .bind(task_key)
    .bind(format!("{stage}.{step}: {stop}"))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE daf_transport_steps SET state = 'rejected', reason = $4, updated_at = now()
          WHERE task_key = $1 AND stage = $2 AND step = $3",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .bind(format!("stop condition: {stop}"))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE daf_probe_budgets SET revoked = true WHERE task_key = $1 AND stage = $2 AND step = $3",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .execute(&mut *conn)
    .await?;
    audit(
        &mut *conn,
        Audit {
            actor_type: "engine",
            action: "transport.switch_tripped",
            reason: Some(stop),
            details: Some(json!({"task": task_key, "stage": stage, "step": step})),
            ..Audit::default()
        },
    )
    .await?;
    // 06 §5 (DAF Phase 9): the owner is told that a stop condition stopped probing.
    sqlx::query("SELECT daf_attention('transport_stopped', NULL, $1, $2)")
        .bind(json!({"task": task_key, "stage": stage, "step": step, "stop": stop}))
        // Short: an alert key is at most 200 characters (the names go in the details).
        .bind(Uuid::now_v7().to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

// ------------------------------------------------------------------------------- owner gates

#[derive(Debug, PartialEq)]
pub enum OwnerError {
    NotFound,
    WrongState(String),
    TermsNotConfirmed,
    Invalid(&'static str),
}

pub struct Budget {
    pub level: String,
    pub total: i32,
    pub per_day: i32,
    pub days: i32,
    pub terms_confirmed: bool,
}

async fn owner_audit(
    conn: &mut PgConnection,
    actor: Uuid,
    action: &str,
    details: Value,
) -> Result<(), sqlx::Error> {
    audit(
        conn,
        Audit {
            actor_type: "admin",
            actor_id: Some(actor.to_string()),
            action,
            details: Some(details),
            ..Audit::default()
        },
    )
    .await
}

async fn locked_state(
    conn: &mut PgConnection,
    task_key: &str,
    stage: &str,
    step: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT state FROM daf_transport_steps WHERE task_key = $1 AND stage = $2 AND step = $3 FOR UPDATE",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .fetch_optional(&mut *conn)
    .await
}

/// Gate T1: the owner's probe budget for a candidate (or demoted) step → `approved_shadow`.
pub async fn approve_budget(
    pool: &PgPool,
    actor: Uuid,
    task_key: &str,
    stage: &str,
    step: &str,
    budget: Budget,
) -> Result<Result<Uuid, OwnerError>, sqlx::Error> {
    if !matches!(budget.level.as_str(), "L1" | "L2" | "L4") {
        return Ok(Err(OwnerError::Invalid(
            "level is L1 (hybrid:tap), L2 (hybrid:inpage) or L4 (direct)",
        )));
    }
    if !(1..=100).contains(&budget.total)
        || !(1..=20).contains(&budget.per_day)
        || !(1..=30).contains(&budget.days)
    {
        return Ok(Err(OwnerError::Invalid(
            "total 1-100, perDay 1-20, days 1-30",
        )));
    }
    if budget.level != "L1" && !budget.terms_confirmed {
        return Ok(Err(OwnerError::TermsNotConfirmed));
    }
    let mut tx = pool.begin().await?;
    let Some(state) = locked_state(&mut tx, task_key, stage, step).await? else {
        return Ok(Err(OwnerError::NotFound));
    };
    if !matches!(
        state.as_str(),
        "candidate" | "demoted" | "approved_shadow" | "shadowing"
    ) {
        return Ok(Err(OwnerError::WrongState(state)));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO daf_probe_budgets (task_key, stage, step, level, total, per_day, expires_at, approved_by)
         VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(days => $7), $8) RETURNING id",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .bind(&budget.level)
    .bind(budget.total)
    .bind(budget.per_day)
    .bind(budget.days)
    .bind(format!("principal:{actor}"))
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE daf_transport_steps SET state = CASE WHEN state = 'shadowing' THEN state ELSE 'approved_shadow' END,
             updated_at = now()
          WHERE task_key = $1 AND stage = $2 AND step = $3",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .execute(&mut *tx)
    .await?;
    owner_audit(
        &mut tx,
        actor,
        "transport.budget_approved",
        json!({"task": task_key, "stage": stage, "step": step, "budget": id, "level": budget.level,
               "total": budget.total, "perDay": budget.per_day, "termsConfirmed": budget.terms_confirmed}),
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(id))
}

/// Gate T2 (`promote`), or the owner's `ban`, `reject` or `reset` (banned/rejected → candidate).
pub async fn decide_step(
    pool: &PgPool,
    actor: Uuid,
    task_key: &str,
    stage: &str,
    step: &str,
    action: &str,
) -> Result<Result<String, OwnerError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(state) = locked_state(&mut tx, task_key, stage, step).await? else {
        return Ok(Err(OwnerError::NotFound));
    };
    let to = match (action, state.as_str()) {
        ("promote", "promotable") => "primary_with_fallback",
        ("ban", _) => "banned",
        ("reject", s) if s != "banned" => "rejected",
        ("reset", "banned" | "rejected" | "demoted") => "candidate",
        ("promote" | "reject" | "reset", _) => return Ok(Err(OwnerError::WrongState(state))),
        _ => {
            return Ok(Err(OwnerError::Invalid(
                "action is promote, ban, reject or reset",
            )));
        }
    };
    sqlx::query(
        "UPDATE daf_transport_steps SET state = $4, primary_runs = 0, runs_since = 0,
             shadow_equal = CASE WHEN $4 = 'candidate' THEN 0 ELSE shadow_equal END,
             variants = CASE WHEN $4 = 'candidate' THEN '[]'::jsonb ELSE variants END,
             reason = $5, updated_at = now()
          WHERE task_key = $1 AND stage = $2 AND step = $3",
    )
    .bind(task_key)
    .bind(stage)
    .bind(step)
    .bind(to)
    .bind(format!("owner: {action}"))
    .execute(&mut *tx)
    .await?;
    if matches!(to, "banned" | "rejected") {
        sqlx::query("UPDATE daf_probe_budgets SET revoked = true WHERE task_key = $1 AND stage = $2 AND step = $3")
            .bind(task_key)
            .bind(stage)
            .bind(step)
            .execute(&mut *tx)
            .await?;
    }
    owner_audit(
        &mut tx,
        actor,
        "transport.step_decided",
        json!({"task": task_key, "stage": stage, "step": step, "action": action, "from": state, "to": to}),
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(to.to_string()))
}

/// The kill switch: a person turns probing on (which also clears a trip) or off.
pub async fn set_switch(
    pool: &PgPool,
    actor: Uuid,
    scope: &str,
    on: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO daf_transport_switch (scope, probing, tripped, set_by) VALUES ($1, $2, NULL, $3)
         ON CONFLICT (scope) DO UPDATE SET probing = EXCLUDED.probing, tripped = NULL,
             set_by = EXCLUDED.set_by, set_at = now()",
    )
    .bind(scope)
    .bind(on)
    .bind(format!("principal:{actor}"))
    .execute(&mut *tx)
    .await?;
    owner_audit(
        &mut tx,
        actor,
        "transport.switch_set",
        json!({"scope": scope, "probing": on}),
    )
    .await?;
    tx.commit().await
}

/// Everything the owner looks at: the switch, the steps, the endpoints (values-free).
pub async fn view(pool: &PgPool, task_key: Option<&str>) -> Result<Value, sqlx::Error> {
    let switch: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('scope', scope, 'probing', probing, 'tripped', tripped,
                'setBy', set_by, 'setAt', set_at) FROM daf_transport_switch ORDER BY scope",
    )
    .fetch_all(pool)
    .await?;
    let steps: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('task', task_key, 'stage', stage, 'step', step,
                'endpointId', endpoint_id, 'state', state, 'transport', transport,
                'shadowEqual', shadow_equal, 'variants', variants, 'primaryRuns', primary_runs,
                'demotions', jsonb_array_length(demotions), 'reason', reason, 'updatedAt', updated_at)
           FROM daf_transport_steps WHERE $1::text IS NULL OR task_key = $1
          ORDER BY task_key, stage, step",
    )
    .bind(task_key)
    .fetch_all(pool)
    .await?;
    let endpoints: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('endpointId', endpoint_id, 'task', task_key, 'stage', stage,
                'step', step, 'method', method, 'origin', origin, 'pathTemplate', path_template,
                'fieldNames', field_names, 'params', params, 'response', response,
                'runsSeen', runs_seen, 'stableRuns', template_stable_runs,
                'explainedRuns', explained_runs, 'status', status, 'blockedBy', blocked_by,
                'maxTransport', max_transport)
           FROM daf_endpoints WHERE $1::text IS NULL OR task_key = $1
          ORDER BY task_key, stage, step, endpoint_id LIMIT 200",
    )
    .bind(task_key)
    .fetch_all(pool)
    .await?;
    Ok(json!({"switch": switch, "steps": steps, "endpoints": endpoints}))
}

/// The miner's sweeper (the broker): mines new journals every `every`.
pub async fn run_miner(pool: PgPool, every: Duration, shutdown: CancellationToken) {
    let manifest = match crate::task::courier::load() {
        Ok(m) => m,
        Err(_) => {
            tracing::error!("the miner does not run: the task manifest does not load");
            return;
        }
    };
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        match mine(&pool, manifest, 50).await {
            Ok(n) if n > 0 => tracing::info!(journals = n, "journals mined"),
            Ok(_) => {}
            Err(error) => tracing::warn!(error = %error, "the miner failed; it tries again"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(seq: i64, step: &str, fields: Value) -> Value {
        json!({"v": 2, "seq": seq, "phase": "request", "req_id": seq, "stage": "lookup", "step": step,
               "method": "GET", "origin": "portal.test", "path_template": "/track",
               "third_party": false, "fields": fields, "shape_digest": "fn:0000aaaa"})
    }

    #[test]
    fn provenance_is_read_from_fingerprints() {
        let lines = vec![
            json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1, "stage": "lookup", "step": "s",
                   "method": "GET", "origin": "portal.test", "path_template": "/form",
                   "third_party": false, "fields": [], "shape_digest": "fn:00000000"}),
            json!({"v": 2, "seq": 2, "phase": "response", "req_id": 1, "status": 200,
                   "fields": [{"name": "csrf", "in": "hidden", "fp": "h:aaaaaaaa"}]}),
            req(
                3,
                "s",
                json!([
                    {"name": "awb", "in": "query", "fp": "h:11111111", "shape": "s:digits:10"},
                    {"name": "csrf", "in": "query", "fp": "h:aaaaaaaa", "shape": "s:alnum:32"},
                    {"name": "lang", "in": "query", "fp": "h:22222222", "shape": "s:alpha:2"},
                    {"name": "pin", "in": "query", "fp": "h:REDACTED", "shape": "s:digits:6"},
                    {"name": "sensor_data", "in": "query", "fp": "h:33333333", "shape": "s:mixed:900"},
                ]),
            ),
        ];
        let (seen, third) = read_journal(&lines, &json!({"tracking_number": "h:11111111"}));
        assert!(third.is_empty());
        let track = seen.iter().find(|s| s.path_template == "/track").unwrap();
        let class = |n: &str| {
            track
                .params
                .iter()
                .find(|p| p.name == n)
                .unwrap()
                .provenance
                .clone()
        };
        assert_eq!(class("awb"), "param");
        assert_eq!(class("csrf"), "token:response");
        assert_eq!(class("lang"), "unknown");
        assert_eq!(class("pin"), "secret");
        assert_eq!(class("sensor_data"), "fingerprint");
        assert!(!track.explained());
        assert_eq!(track.never(), Some("secret_parameter"));
    }

    #[test]
    fn the_discriminator_separates_steps_on_one_path() {
        let mut a = req(
            1,
            "search",
            json!([{"name": "awb", "in": "query", "fp": "h:11111111"}]),
        );
        let mut b = req(
            2,
            "search",
            json!([{"name": "page", "in": "query", "fp": "h:22222222"}]),
        );
        a["shape_digest"] = json!("fn:aaaaaaaa");
        b["shape_digest"] = json!("fn:bbbbbbbb");
        let (seen, _) = read_journal(&[a, b], &json!({}));
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0].endpoint_id("t"), seen[1].endpoint_id("t"));
    }

    #[test]
    fn third_party_requests_mark_their_step() {
        let mut line = req(
            1,
            "search",
            json!([{"name": "x", "in": "query", "fp": "h:11111111"}]),
        );
        line["third_party"] = json!(true);
        let (seen, third) = read_journal(&[line], &json!({}));
        assert!(seen.is_empty());
        assert!(third.contains(&("lookup".to_string(), "search".to_string())));
    }

    #[test]
    fn the_courier_manifest_keeps_every_step_on_the_browser() {
        let m = crate::task::courier::load().unwrap();
        assert_eq!(
            allowed(m, "lookup", "search"),
            (TransportKind::Browser, Some("human_input"))
        );
    }
}
