//! The reducer: a pure function from a run's events to its summary (DAF v3 13 record 1). It
//! reads nothing else and uses no clock, so the same events always give the same bytes, which
//! `telemetry verify` checks for every stored summary.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::registry::canonical_line;

pub const REDUCER: &str = "engine-reduce";
pub const REDUCER_VERSION: &str = "1.2.0";

fn get<'a>(event: &'a Value, key: &str) -> &'a Value {
    event.get(key).unwrap_or(&Value::Null)
}

fn data<'a>(event: &'a Value, key: &str) -> &'a Value {
    get(event, "data").get(key).unwrap_or(&Value::Null)
}

fn int(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

/// Milliseconds between two event timestamps (RFC 3339 UTC, as written by the triggers).
fn ms_between(from: &Value, to: &Value) -> Option<i64> {
    let parse = |v: &Value| {
        v.as_str().and_then(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        })
    };
    let (a, b) = (parse(from)?, parse(to)?);
    Some(((b - a).whole_milliseconds() as i64).max(0))
}

fn missing(reason: &str) -> Value {
    json!({ "missing": reason })
}

/// Reads order: `(monoMs, writer, seq)` (13 principle 3).
pub fn order(events: &mut [Value]) {
    events.sort_by(|a, b| {
        (
            int(get(a, "monoMs")),
            get(a, "writer").as_str(),
            int(get(a, "seq")),
        )
            .cmp(&(
                int(get(b, "monoMs")),
                get(b, "writer").as_str(),
                int(get(b, "seq")),
            ))
    });
}

/// The summary of one run, as canonical bytes. `events` are the run's events in any order.
pub fn reduce(events: Vec<Value>) -> String {
    reduce_as(events, REDUCER_VERSION)
}

/// Whether a failed run with `code` went to the agent: its route (or, for an `AMBIGUOUS_`
/// code without one, the `AMBIGUOUS_*` route) is the agent's, or an `auto_retry` that ran out
/// (09 §8: downgraded to the agent). The monitor hands every such run over.
fn went_to_agent(code: &str) -> bool {
    use crate::task::manifest::Disposition;
    let Ok(manifest) = crate::task::courier::load() else {
        return false;
    };
    let routes = &manifest.exceptions.routes;
    let route = routes.get(code).or_else(|| {
        code.starts_with("AMBIGUOUS_")
            .then(|| routes.get(crate::task::rules::AMBIGUOUS_ANY))
            .flatten()
    });
    route.is_some_and(|r| matches!(r.disposition, Disposition::Agent | Disposition::AutoRetry))
}

/// The summary as reducer `version` wrote it: "1.0.0" never marked a run as the agent's
/// (`telemetry verify` re-derives each stored summary with its own version).
pub fn reduce_as(mut events: Vec<Value>, version: &str) -> String {
    order(&mut events);
    let started = events.iter().find(|e| get(e, "type") == "run.started");
    let ended = events.iter().rev().find(|e| get(e, "type") == "run.ended");
    let last = ended.or(events.last());
    let envelope = |key: &str| last.map_or(missing("collector_failed"), |e| get(e, key).clone());
    let from_start =
        |key: &str| started.map_or(missing("collector_failed"), |e| data(e, key).clone());
    let from_end = |key: &str| ended.map_or(missing("not_applicable"), |e| data(e, key).clone());

    let command_at = from_start("commandAt");
    let started_at = started.map_or(missing("collector_failed"), |e| get(e, "at").clone());
    let ended_at = ended.map_or(missing("not_applicable"), |e| get(e, "at").clone());

    let mut stage_ms: BTreeMap<String, i64> = BTreeMap::new();
    let mut stage_visits: BTreeMap<String, i64> = BTreeMap::new();
    let mut transports: BTreeMap<String, Value> = BTreeMap::new();
    let mut inputs: BTreeMap<&str, i64> =
        ["prompted", "received", "rejected", "consumed", "closed"]
            .map(|k| (k, 0))
            .into();
    let mut exceptions = Vec::new();
    let mut first_prompt: Option<&Value> = None;
    let mut writers: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut human_wait_ms = 0;
    for event in &events {
        let writer = get(event, "writer").as_str().unwrap_or("?").to_string();
        writers
            .entry(writer)
            .or_default()
            .push(int(get(event, "seq")));
        let stage = get(event, "stage").as_str().unwrap_or("").to_string();
        match get(event, "type").as_str().unwrap_or("") {
            "stage.started" => {
                *stage_visits.entry(stage.clone()).or_default() += 1;
                let transport = get(event, "transport");
                if !transport.is_null() {
                    transports.entry(stage).or_insert_with(|| transport.clone());
                }
            }
            "stage.ended" => {
                let dur = int(data(event, "durMs"));
                *stage_ms.entry(stage.clone()).or_default() += dur;
                if data(event, "waitKind") == "human" {
                    human_wait_ms += dur;
                }
            }
            "exception.raised" => exceptions.push(json!({
                "attempt": get(event, "attempt"),
                "code": data(event, "code"),
                "category": data(event, "category"),
                "fingerprint": data(event, "fingerprint"),
                "stage": data(event, "stage"),
                "route": data(event, "route"),
            })),
            "input.prompted" => {
                *inputs.get_mut("prompted").unwrap() += 1;
                first_prompt.get_or_insert(event);
            }
            "input.received" => *inputs.get_mut("received").unwrap() += 1,
            "input.rejected" => *inputs.get_mut("rejected").unwrap() += 1,
            "input.consumed" => *inputs.get_mut("consumed").unwrap() += 1,
            "input.closed" => *inputs.get_mut("closed").unwrap() += 1,
            _ => {}
        }
    }

    // Lost writes: a writer's numbers must run 1, 2, 3 ... without a hole.
    let mut seq_gaps = 0;
    let mut event_counts = Map::new();
    for (writer, mut seqs) in writers {
        seqs.sort_unstable();
        seqs.dedup();
        let max = seqs.last().copied().unwrap_or(0);
        seq_gaps += max - seqs.len() as i64;
        event_counts.insert(writer, json!(seqs.len()));
    }

    let system_ms = match ms_between(&command_at, &ended_at) {
        Some(total) => json!((total - human_wait_ms).max(0)),
        None => missing("not_applicable"),
    };
    let time_to_first_prompt =
        match first_prompt.and_then(|p| ms_between(&command_at, get(p, "at"))) {
            Some(ms) => json!(ms),
            None => missing("not_applicable"),
        };

    let handoff_keys: Vec<String> = match (ended, version) {
        (_, "1.0.0") | (None, _) => vec![],
        (Some(end), _) => {
            // A run without a code is UNKNOWN, as the monitor reads it.
            let code = data(end, "code").as_str().unwrap_or("UNKNOWN");
            if data(end, "finalState") == "failed" && went_to_agent(code) {
                let attempt = data(end, "attempts").as_i64().unwrap_or(1);
                let run = envelope("runId");
                vec![format!("{}:{attempt}:lookup", run.as_str().unwrap_or(""))]
            } else {
                vec![]
            }
        }
    };
    let touched = !handoff_keys.is_empty();
    let fields: Vec<(&str, Value)> = vec![
        ("v", json!(1)),
        ("taskId", json!(envelope("taskId"))),
        ("taskVersion", json!(envelope("taskVersion"))),
        ("runId", json!(envelope("runId"))),
        ("launchId", json!(envelope("launchId"))),
        ("scriptDigest", json!(envelope("scriptDigest"))),
        ("envDigest", json!(envelope("envDigest"))),
        ("lifecyclePhase", json!(envelope("lifecyclePhase"))),
        ("requestType", json!(from_start("requestType"))),
        ("trigger", json!(from_start("trigger"))),
        ("jobTrigger", json!(from_start("jobTrigger"))),
        ("principal", json!(from_start("principal"))),
        ("adapterRef", json!(from_start("adapterRef"))),
        ("maxAttempts", json!(from_start("maxAttempts"))),
        ("commandAt", json!(command_at)),
        ("startedAt", json!(started_at)),
        ("endedAt", json!(ended_at)),
        ("finalState", json!(from_end("finalState"))),
        ("outcome", json!(from_end("outcome"))),
        ("code", json!(from_end("code"))),
        ("attempts", json!(from_end("attempts"))),
        ("challenges", json!(from_end("challenges"))),
        // A run that ended for the agent is handed over (DAF Phase 4): its handoff key. The
        // agent's sessions are repairs of the courier, indexed on their own (agent-sessions).
        ("agentTouched", json!(touched)),
        ("agentSessions", json!([])),
        ("handoffKeys", json!(handoff_keys)),
        (
            "tokens",
            json!({"in": 0, "out": 0, "cacheRead": 0, "cacheWrite": 0}),
        ),
        ("humanInputs", json!(inputs["prompted"])),
        ("humanWaitMs", json!(human_wait_ms)),
        ("systemMs", json!(system_ms)),
        ("timeToFirstPromptMs", json!(time_to_first_prompt)),
        ("stageMs", json!(stage_ms)),
        ("stageVisits", json!(stage_visits)),
        ("transports", json!(transports)),
        ("inputs", json!(inputs)),
        ("exceptions", json!(exceptions)),
        ("eventCounts", json!(event_counts)),
        ("seqGaps", json!(seq_gaps)),
        (
            "summaryComplete",
            json!(started.is_some() && ended.is_some() && seq_gaps == 0),
        ),
        (
            "derivedBy",
            json!({"reducer": REDUCER, "version": version, "at": ended_at.clone()}),
        ),
    ];
    let mut summary = Value::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    );
    // 1.2.0 (DAF Phase 11, 13 record 1): the run's cleanup evidence, as its end names it. A run
    // that ended before its end named it: `pre_schema`.
    if !matches!(version, "1.0.0" | "1.1.0") {
        summary["cleanup"] = match ended.map(|e| data(e, "cleanup")) {
            Some(Value::Null) => missing("pre_schema"),
            Some(value) => value.clone(),
            None => missing("not_applicable"),
        };
    }
    // Every field holding {"missing": ...} is listed, so gaps are counted, never silent.
    let mut gaps: Vec<Value> = summary
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, v)| v.get("missing").is_some())
        .map(|(k, v)| json!({"field": k, "missing": v["missing"]}))
        .collect();
    gaps.sort_by_key(canonical_line);
    summary["missing"] = Value::Array(gaps);
    canonical_line(&summary)
}

/// The run's line in `index/runs.jsonl`: what cross-run reports need, values-free, kept for
/// good. `summary` is the canonical summary; `digest` its digest.
pub fn index_line(summary: &str, digest: &str) -> Option<String> {
    let s: Value = serde_json::from_str(summary).ok()?;
    let pick = |key: &str| s.get(key).cloned().unwrap_or(Value::Null);
    let mut line = json!({
        "runId": pick("runId"),
        "taskId": pick("taskId"),
        "taskVersion": pick("taskVersion"),
        "scriptDigest": pick("scriptDigest"),
        "envDigest": pick("envDigest"),
        "adapterRef": pick("adapterRef"),
        "jobTrigger": pick("jobTrigger"),
        "finalState": pick("finalState"),
        "code": pick("code"),
        "attempts": pick("attempts"),
        "commandAt": pick("commandAt"),
        "endedAt": pick("endedAt"),
        "systemMs": pick("systemMs"),
        "humanWaitMs": pick("humanWaitMs"),
        "humanInputs": pick("humanInputs"),
        "stageMs": pick("stageMs"),
        "agentTouched": pick("agentTouched"),
        "tokens": pick("tokens"),
        "summaryComplete": pick("summaryComplete"),
        "missingCount": s.get("missing").and_then(Value::as_array).map_or(0, Vec::len),
        "summaryDigest": digest,
    });
    // Only summaries of reducer 1.2.0 on have it: earlier lines are rebuilt unchanged.
    if let Some(cleanup) = s.get("cleanup") {
        line["cleanup"] = cleanup.clone();
    }
    Some(canonical_line(&line))
}

/// `sha256:<64 hex>` of the summary's bytes.
pub fn summary_digest(summary: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(summary.as_bytes())))
}
