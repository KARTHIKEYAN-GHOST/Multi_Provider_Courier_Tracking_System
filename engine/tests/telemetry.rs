//! Telemetry (DAF v3 chapter 13, milestone M0c): every event a lookup produces is registered and
//! written in the same transaction as its change; summaries re-derive byte for byte; secrets
//! never reach a line; the log is append-only; queries are bounded; retention keeps the index.
//!
//! As in `lifecycle.rs` and `interventions.rs`, worker messages go straight to the handlers.
//! `UPDATE_CONTRACT_FIXTURES=1` also writes the events of these runs, with ids and times fixed,
//! to contracts/telemetry/v1/produced/ for the contract tests.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use axum::{Router, http::Method};
use common::{admin, call, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    observe::{
        monitor, privacy,
        query::{self, MAX_BYTES, MAX_ROWS, Preset},
        reducer::reduce,
        registry::{canonical_line, registry},
        retention::{purge_runs, purge_system},
        verify,
        writer::{AppendError, Appended, Writer, append},
    },
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        reaper::reap_expired,
        retry_scheduler::open_due_attempts,
        spend,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

// ----------------------------------------------------------------------------- helpers

fn app(pool: &PgPool) -> Router {
    let master = MasterKey::from_hex(&"7c".repeat(32), 1).unwrap();
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master)),
    )
}

fn envelope(message_type: &str, payload: Value) -> Vec<u8> {
    json!({
        "message_id": Uuid::now_v7(), "type": message_type, "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

fn identity(job: Uuid, attempt: i32, execution: Uuid) -> Value {
    json!({
        "job_id": job, "attempt": attempt, "execution_id": execution, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z",
    })
}

fn started(job: Uuid, attempt: i32, execution: Uuid) -> Vec<u8> {
    envelope("job.started", identity(job, attempt, execution))
}

fn finished(job: Uuid, attempt: i32, execution: Uuid, extra: Value) -> Vec<u8> {
    let mut payload = identity(job, attempt, execution);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    for (key, value) in extra.as_object().unwrap() {
        payload[key] = value.clone();
    }
    envelope(
        if extra.get("kind").is_some() {
            "job.intervention_required"
        } else {
            "job.result"
        },
        payload,
    )
}

fn delivered(job: Uuid, attempt: i32, execution: Uuid) -> Vec<u8> {
    finished(
        job,
        attempt,
        execution,
        json!({ "outcome": "SUCCESS",
                "raw_response": { "content_type": "application/json", "body": {} },
                "events": [{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                             "occurred_at": "2026-11-24T09:45:00Z" }],
                "metrics": { "duration_ms": 200 } }),
    )
}

fn failure(job: Uuid, attempt: i32, execution: Uuid, class: &str, retryable: bool) -> Vec<u8> {
    finished(
        job,
        attempt,
        execution,
        json!({ "outcome": "FAILURE",
                "error": { "class": class, "message": "simulated", "retryable": retryable,
                           "retry_after_ms": null } }),
    )
}

fn challenge(job: Uuid, execution: Uuid) -> Vec<u8> {
    finished(
        job,
        1,
        execution,
        json!({ "kind": "otp", "prompt": "Enter the 6-digit code sent to your phone.",
                "session_ref": Uuid::now_v7(),
                "response_format": { "min_length": 6, "max_length": 6, "charset": "digits" } }),
    )
}

async fn handle(pool: &PgPool, body: &[u8]) {
    assert_eq!(
        handle_event(pool, body, Sender::Engine, POLICY)
            .await
            .unwrap(),
        Handled::Processed
    );
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// A new lookup of the dummy courier (a fresh number each time); returns (user key, job id).
async fn new_job(pool: &PgPool, number: &str) -> (String, Uuid) {
    let key = match sqlx::query_scalar::<_, Uuid>("SELECT id FROM users LIMIT 1")
        .fetch_optional(pool)
        .await
        .unwrap()
    {
        Some(id) => courier_engine::services::api_keys::issue(pool, id, None)
            .await
            .unwrap(),
        None => user(pool, "owner@example.com").await.1,
    };
    let reply = track(&app(pool), &key, number).await;
    let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    (key, job)
}

/// The run's events in reading order.
async fn events(pool: &PgPool, run: Uuid) -> Vec<Value> {
    monitor::run_events(&mut pool.acquire().await.unwrap(), run)
        .await
        .unwrap()
}

/// One writer's events, by sequence: "type" or "type:stage".
async fn trail(pool: &PgPool, run: Uuid, writer: &str) -> Vec<String> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events WHERE run_id = $1 AND writer = $2 ORDER BY seq",
    )
    .bind(run)
    .bind(writer)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|e| match e["stage"].as_str() {
            Some(stage) => format!("{}:{stage}", e["type"].as_str().unwrap()),
            None => e["type"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == kind).collect()
}

/// Every stored event is registered and valid, and no trigger failed.
async fn assert_all_valid(pool: &PgPool) {
    let all: Vec<Value> = sqlx::query_scalar("SELECT event FROM telemetry_events")
        .fetch_all(pool)
        .await
        .unwrap();
    assert!(!all.is_empty());
    for event in &all {
        let problems = registry().problems(event);
        assert!(problems.is_empty(), "{problems:?} in {event}");
        let hit = privacy::scan_value(event, "event");
        assert!(hit.is_none(), "{hit:?} in {event}");
    }
    assert_eq!(
        scalar(pool, "SELECT count(*) FROM telemetry_write_failures").await,
        0
    );
}

/// Summarizes everything ended; returns the run's stored summary.
async fn summary(pool: &PgPool, run: Uuid) -> Value {
    while monitor::pass(pool, 100, Duration::ZERO)
        .await
        .unwrap()
        .progressed()
    {}
    let text: String = sqlx::query_scalar("SELECT summary FROM run_summaries WHERE run_id = $1")
        .bind(run)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// With UPDATE_CONTRACT_FIXTURES=1: the run's events, ids and times fixed so the file only
/// changes when what is written changes.
async fn produce(pool: &PgPool, run: Uuid, name: &str) {
    if std::env::var("UPDATE_CONTRACT_FIXTURES").as_deref() != Ok("1") {
        return;
    }
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut lines = String::new();
    // By writer and sequence: the two writers' events can share a millisecond, so reading
    // order is not the same in every run, and the file must be.
    let mut ordered = events(pool, run).await;
    ordered.sort_by_key(|e| {
        (
            e["writer"].as_str().unwrap_or("").to_string(),
            e["seq"].as_i64(),
        )
    });
    for mut event in ordered {
        fix(&mut event, &mut ids);
        lines.push_str(&canonical_line(&event));
        lines.push('\n');
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../contracts/telemetry/v1/produced");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.jsonl")), lines).unwrap();
}

fn fix(value: &mut Value, ids: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if key.ends_with("Ms") && item.is_i64() {
                    *item = json!(0);
                } else {
                    fix(item, ids);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| fix(item, ids)),
        Value::String(s) if courier_engine::observe::registry::is_uuid(s) => {
            let n = ids.len() + 1;
            *s = ids
                .entry(s.clone())
                .or_insert_with(|| format!("019355a0-0000-7000-8000-{n:012x}"))
                .clone();
        }
        Value::String(s) if courier_engine::observe::registry::is_timestamp(s) => {
            *s = "2026-12-10T00:00:00Z".into();
        }
        _ => {}
    }
}

// ----------------------------------------------------------------------------- lookups

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_that_succeeds_writes_its_stages_and_one_summary(pool: PgPool) {
    let (_, job) = new_job(&pool, "DUMMY-OK-1").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &delivered(job, 1, execution)).await;

    assert_eq!(
        trail(&pool, job, "controller").await,
        [
            "run.started",
            "stage.started:queue",
            "stage.ended:queue",
            "stage.started:lookup",
            "stage.ended:lookup",
            "run.ended",
        ]
    );
    assert_all_valid(&pool).await;
    let all = events(&pool, job).await;
    let ended = of_type(&all, "run.ended")[0];
    assert_eq!(ended["data"]["finalState"], "complete");
    assert_eq!(ended["data"]["attempts"], 1);
    assert_eq!(ended["data"]["code"], Value::Null);
    // The lookup stage carries how the courier is reached; others do not.
    let stages = of_type(&all, "stage.started");
    assert_eq!(stages[0]["transport"], Value::Null);
    assert_eq!(stages[1]["transport"], "direct");
    // The script version is known once an execution ran.
    assert!(
        ended["scriptDigest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    // The test pool does not set the environment: recorded as missing, not invented.
    assert_eq!(
        ended["envDigest"],
        json!({"missing": "not_supported_by_host"})
    );
    assert_eq!(
        of_type(&all, "run.started")[0]["scriptDigest"],
        json!({"missing": "not_applicable"})
    );

    let summary = summary(&pool, job).await;
    assert_eq!(summary["finalState"], "complete");
    assert_eq!(summary["summaryComplete"], true);
    assert_eq!(summary["seqGaps"], 0);
    assert_eq!(
        summary["tokens"],
        json!({"in": 0, "out": 0, "cacheRead": 0, "cacheWrite": 0})
    );
    assert_eq!(summary["agentTouched"], false);
    assert_eq!(summary["humanInputs"], 0);
    assert_eq!(summary["stageVisits"], json!({"lookup": 1, "queue": 1}));
    assert!(
        summary["missing"]
            .as_array()
            .unwrap()
            .contains(&json!({"field": "envDigest", "missing": "not_supported_by_host"}))
    );
    // Re-derived from the events: the same bytes.
    let stored: String = sqlx::query_scalar("SELECT summary FROM run_summaries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reduce(events(&pool, job).await), stored);
    let mut shuffled = events(&pool, job).await;
    shuffled.reverse();
    assert_eq!(reduce(shuffled), stored, "the reducer orders events itself");

    let report = verify::verify(&pool).await.unwrap();
    assert!(!report.corrupt(), "{report:?}");
    assert_eq!(
        (
            report.runs_ended,
            report.summaries_checked,
            report.summaries_pending
        ),
        (1, 1, 0)
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_index WHERE kind = 'runs'"
        )
        .await,
        1
    );
    produce(&pool, job, "lookup-succeeds").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_retried_lookup_records_the_exception_and_the_backoff(pool: PgPool) {
    let (_, job) = new_job(&pool, "DUMMY-OK-2").await;
    let first = Uuid::now_v7();
    handle(&pool, &started(job, 1, first)).await;
    handle(&pool, &failure(job, 1, first, "NETWORK_TIMEOUT", true)).await;
    exec(&pool, "UPDATE tracking_jobs SET next_attempt_at = clock_timestamp() - interval '1 second' WHERE status = 'RETRYING'").await;
    assert_eq!(open_due_attempts(&pool, 100).await.unwrap(), 1);
    let second = Uuid::now_v7();
    handle(&pool, &started(job, 2, second)).await;
    handle(&pool, &delivered(job, 2, second)).await;

    let trail = trail(&pool, job, "controller").await;
    assert_eq!(trail.iter().filter(|t| *t == "exception.raised").count(), 1);
    assert_eq!(trail.first().map(String::as_str), Some("run.started"));
    assert_eq!(trail.last().map(String::as_str), Some("run.ended"));
    for stage in ["queue", "lookup"] {
        let starts = trail
            .iter()
            .filter(|t| **t == format!("stage.started:{stage}"))
            .count();
        let ends = trail
            .iter()
            .filter(|t| **t == format!("stage.ended:{stage}"))
            .count();
        assert_eq!((starts, ends), (2, 2), "{stage}: {trail:?}");
    }
    assert_all_valid(&pool).await;
    let all = events(&pool, job).await;
    let exception = of_type(&all, "exception.raised")[0];
    assert_eq!(exception["data"]["code"], "NETWORK_TIMEOUT");
    assert_eq!(exception["data"]["category"], "external");
    assert_eq!(exception["data"]["route"], "retry");
    assert_eq!(exception["data"]["stage"], "lookup");
    assert_eq!(exception["attempt"], 1);
    let backoff: Vec<&Value> = of_type(&all, "stage.ended")
        .into_iter()
        .filter(|e| e["stage"] == "retry_wait")
        .collect();
    assert_eq!(backoff.len(), 1);
    assert_eq!(backoff[0]["data"]["waitKind"], "backoff");
    let lookup_retry = of_type(&all, "stage.ended")
        .into_iter()
        .find(|e| e["stage"] == "lookup" && e["data"]["outcome"] == "retry")
        .expect("the failed lookup ends with retry");
    assert_eq!(lookup_retry["data"]["code"], "NETWORK_TIMEOUT");
    // Two launches: one per attempt.
    let launches: std::collections::BTreeSet<&str> =
        all.iter().filter_map(|e| e["launchId"].as_str()).collect();
    assert_eq!(launches.len(), 2);

    let summary = summary(&pool, job).await;
    assert_eq!(summary["attempts"], 2);
    assert_eq!(summary["finalState"], "complete");
    assert_eq!(summary["exceptions"].as_array().unwrap().len(), 1);
    assert_eq!(summary["stageVisits"]["retry_wait"], 1);
    assert_eq!(summary["summaryComplete"], true);
    produce(&pool, job, "lookup-retried").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_that_fails_for_good_ends_failed_with_its_code(pool: PgPool) {
    let (_, job) = new_job(&pool, "DUMMY-OK-3").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &failure(job, 1, execution, "PARSE_ERROR", false)).await;

    let trail = trail(&pool, job, "controller").await;
    assert_eq!(
        &trail[trail.len() - 3..],
        ["stage.ended:lookup", "exception.raised", "run.ended"]
    );
    assert_all_valid(&pool).await;
    let all = events(&pool, job).await;
    let exception = of_type(&all, "exception.raised")[0];
    assert_eq!(exception["data"]["category"], "program");
    assert_eq!(exception["data"]["route"], "terminal");
    let ended = of_type(&all, "run.ended")[0];
    assert_eq!(ended["data"]["finalState"], "failed");
    assert_eq!(ended["data"]["code"], "PARSE_ERROR");
    assert_eq!(summary(&pool, job).await["code"], "PARSE_ERROR");
    produce(&pool, job, "lookup-fails").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answered_challenge_is_counted_as_human_input_without_its_answer(pool: PgPool) {
    let (key, job) = new_job(&pool, "DUMMY-OK-4").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &challenge(job, execution)).await;
    let list = get(&app(&pool), "/v1/interventions", &admin_key).await;
    let id = list.body["items"][0]["id"].as_str().unwrap().to_string();
    // A wrong-shaped answer is refused at submission, then a right one is taken.
    for (answer, status) in [("12", 422), ("424242", 202)] {
        let reply = call(
            &app(&pool),
            Method::POST,
            &format!("/v1/interventions/{id}/response"),
            Some(&key),
            Some(json!({ "response": answer })),
        )
        .await;
        assert_eq!(reply.status, status, "{:?}", reply.body);
    }
    let resumed = Uuid::now_v7();
    handle(&pool, &started(job, 1, resumed)).await;
    handle(&pool, &delivered(job, 1, resumed)).await;

    assert!(
        trail(&pool, job, "controller")
            .await
            .contains(&"stage.started:await_input".to_string())
    );
    let inputs = trail(&pool, job, "input-hook").await;
    assert_eq!(inputs.first().map(String::as_str), Some("input.prompted"));
    assert!(inputs.contains(&"input.received".to_string()), "{inputs:?}");
    assert_eq!(inputs.last().map(String::as_str), Some("input.consumed"));
    assert_all_valid(&pool).await;
    // Nothing of the prompt or the answer is in any event.
    let all = canonical_line(&json!(events(&pool, job).await));
    for secret in ["424242", "6-digit", "phone"] {
        assert!(!all.contains(secret), "{secret}");
    }
    let summary = summary(&pool, job).await;
    assert_eq!(summary["humanInputs"], 1);
    assert_eq!(summary["challenges"], 1);
    assert!(summary["timeToFirstPromptMs"].is_i64(), "{summary}");
    let await_ms = summary["stageMs"]["await_input"].as_i64().unwrap();
    assert_eq!(summary["humanWaitMs"], await_ms);
    produce(&pool, job, "lookup-with-challenge").await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unanswered_challenge_closes_and_the_run_expires(pool: PgPool) {
    let (_, job) = new_job(&pool, "DUMMY-OK-5").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &challenge(job, execution)).await;
    exec(
        &pool,
        "UPDATE human_interventions SET expires_at = clock_timestamp() - interval '1 second'",
    )
    .await;
    exec(&pool, "UPDATE tracking_jobs SET intervention_deadline_at = clock_timestamp() - interval '1 second'").await;
    assert_eq!(reap_expired(&pool, 100, POLICY).await.unwrap(), 1);

    assert_all_valid(&pool).await;
    let all = events(&pool, job).await;
    assert_eq!(
        of_type(&all, "input.closed")[0]["data"]["reason"],
        "expired"
    );
    let exception = of_type(&all, "exception.raised")[0];
    assert_eq!(exception["data"]["code"], "INTERVENTION_EXPIRED");
    assert_eq!(exception["data"]["category"], "input");
    assert_eq!(exception["data"]["closedBy"], "reaper");
    assert_eq!(
        of_type(&all, "run.ended")[0]["data"]["finalState"],
        "expired"
    );
    // Once the run has ended (its transaction committed), nothing more is added to it.
    let before = all.len();
    exec(&pool, "UPDATE human_interventions SET status = 'closed'").await;
    assert_eq!(events(&pool, job).await.len(), before);
    assert_eq!(summary(&pool, job).await["finalState"], "expired");
    assert!(!verify::verify(&pool).await.unwrap().corrupt());
}

// ----------------------------------------------------------------------------- the log itself

#[sqlx::test(migrator = "MIGRATOR")]
async fn events_cannot_be_changed_and_are_deleted_only_by_retention(pool: PgPool) {
    let (_, job) = new_job(&pool, "DUMMY-OK-6").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &delivered(job, 1, execution)).await;
    summary(&pool, job).await;
    for sql in [
        "UPDATE telemetry_events SET type = 'x'",
        "DELETE FROM telemetry_events",
        "TRUNCATE telemetry_events",
        "UPDATE run_summaries SET summary = '{}'",
        "DELETE FROM run_summaries",
        "DELETE FROM telemetry_index",
        "TRUNCATE telemetry_index",
    ] {
        assert!(sqlx::query(sql).execute(&pool).await.is_err(), "{sql}");
    }
    // Only inside a transaction that says it is retention.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL daf.retention = 'on'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM run_summaries")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(
        sqlx::query("DELETE FROM run_summaries")
            .execute(&pool)
            .await
            .is_err(),
        "SET LOCAL ends with its transaction"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_environment_digest_is_stamped_from_the_connection(pool: PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("SELECT set_config('daf.env_digest', 'sha256:0123456789ab', false), set_config('daf.task_version', '1.0.0', false)")
        .execute(&mut *conn)
        .await
        .unwrap();
    let environment = courier_engine::observe::env::Environment::detect(&mut conn).await;
    append(
        &mut conn,
        Writer::Preflight,
        "env.snapshot",
        environment.snapshot(),
    )
    .await
    .unwrap();
    let event: Value =
        sqlx::query_scalar("SELECT event FROM telemetry_events WHERE type = 'env.snapshot'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(event["envDigest"], "sha256:0123456789ab");
    assert_eq!(event["taskVersion"], "1.0.0");
    assert_eq!(event["runId"], Value::Null);
    assert_eq!(
        event["data"]["migrationVersion"],
        json!(db::MIGRATOR.iter().map(|m| m.version).max().unwrap())
    );
    // A digest that is not one is refused, never stamped.
    sqlx::query("SELECT set_config('daf.env_digest', 'not a digest', false)")
        .execute(&mut *conn)
        .await
        .unwrap();
    append(
        &mut conn,
        Writer::Preflight,
        "env.snapshot",
        environment.snapshot(),
    )
    .await
    .unwrap();
    drop(conn);
    assert_all_valid(&pool).await;
    // And the monitor records it with its index line.
    let digest = monitor::record_environment(&pool).await.unwrap();
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_index WHERE kind = 'env'"
        )
        .await,
        1
    );
    assert_eq!(digest, environment.digest());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_seeded_secret_is_dropped_and_leaves_a_notice(pool: PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    let preset = |run: &str| {
        json!({
            "preset": "run", "args": {"run": run}, "rows": 0, "truncated": false, "durMs": 1,
        })
    };
    for (seed, rule) in [
        ("person@example.com", "email"),
        ("987654321", "long_digits"),
        ("sk-abcdefghijklmnopqrstu", "provider_key"),
    ] {
        let written = append(&mut conn, Writer::Broker, "agent.query", preset(seed))
            .await
            .unwrap();
        assert_eq!(
            written,
            Appended::Blocked {
                rule: match rule {
                    "email" => "email",
                    "long_digits" => "long_digits",
                    _ => "provider_key",
                },
                field: "data.args.run".into()
            }
        );
    }
    assert_eq!(
        append(&mut conn, Writer::Broker, "agent.query", preset("ok-value"))
            .await
            .unwrap(),
        Appended::Written
    );
    drop(conn);
    let lines: String =
        sqlx::query_scalar("SELECT string_agg(event::text, '|') FROM telemetry_events")
            .fetch_one(&pool)
            .await
            .unwrap();
    for seed in [
        "person@example.com",
        "987654321",
        "sk-abcdefghijklmnopqrstu",
    ] {
        assert!(!lines.contains(seed), "{seed}");
    }
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'privacy.redaction_blocked'"
        )
        .await,
        3
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'agent.query'"
        )
        .await,
        1
    );
    assert_all_valid(&pool).await;
    // The notices are indexed (once).
    monitor::pass(&pool, 10, Duration::ZERO).await.unwrap();
    monitor::pass(&pool, 10, Duration::ZERO).await.unwrap();
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_index WHERE kind = 'privacy'"
        )
        .await,
        3
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unregistered_field_or_a_run_event_is_refused(pool: PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    let extra =
        json!({"preset": "run", "args": {}, "rows": 0, "truncated": false, "durMs": 1, "sql": "x"});
    assert!(matches!(
        append(&mut conn, Writer::Broker, "agent.query", extra).await,
        Err(AppendError::Invalid(_))
    ));
    let wrong =
        json!({"preset": "free-sql", "args": {}, "rows": 0, "truncated": false, "durMs": 1});
    assert!(matches!(
        append(&mut conn, Writer::Broker, "agent.query", wrong).await,
        Err(AppendError::Invalid(_))
    ));
    assert!(matches!(
        append(&mut conn, Writer::Controller, "run.started", json!({})).await,
        Err(AppendError::Invalid(_))
    ));
    assert!(matches!(
        append(&mut conn, Writer::Monitor, "agent.query", json!({})).await,
        Err(AppendError::Invalid(_))
    ));
    assert!(matches!(
        append(&mut conn, Writer::Broker, "no.such", json!({})).await,
        Err(AppendError::Invalid(_))
    ));
    drop(conn);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM telemetry_events").await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failing_trigger_never_breaks_the_change_it_describes(pool: PgPool) {
    // A sequence counter set back makes the next append of the run clash with a stored event.
    let (_, job) = new_job(&pool, "DUMMY-OK-7").await;
    exec(&pool, "UPDATE telemetry_seq SET last_seq = 1").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &delivered(job, 1, execution)).await;
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status::text FROM tracking_jobs")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "COMPLETED"
    );
    assert!(scalar(&pool, "SELECT count(*) FROM telemetry_write_failures").await > 0);
    assert!(verify::verify(&pool).await.unwrap().write_failures > 0);
}

// ----------------------------------------------------------------------------- reading it

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_preset_answers_within_its_bounds_and_is_logged(pool: PgPool) {
    let mut runs = Vec::new();
    for n in 0..3 {
        let (_, job) = new_job(&pool, &format!("DUMMY-OK-Q{n}")).await;
        let execution = Uuid::now_v7();
        handle(&pool, &started(job, 1, execution)).await;
        handle(&pool, &failure(job, 1, execution, "PARSE_ERROR", false)).await;
        runs.push(job);
    }
    while monitor::pass(&pool, 100, Duration::ZERO)
        .await
        .unwrap()
        .progressed()
    {}
    let fingerprint = events(&pool, runs[0])
        .await
        .into_iter()
        .find(|e| e["type"] == "exception.raised")
        .unwrap()["data"]["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    let presets = [
        Preset::Run { run: runs[0] },
        Preset::Similar {
            fingerprint: Some(fingerprint),
            code: None,
            stage: None,
            days: 60,
        },
        Preset::Similar {
            fingerprint: None,
            code: Some("PARSE_ERROR".into()),
            stage: Some("lookup".into()),
            days: 60,
        },
        Preset::LastGood {
            stage: "queue".into(),
        },
        Preset::Baseline {
            stage: "queue".into(),
            last: 30,
        },
        Preset::Diff {
            run: runs[0],
            against: runs[1],
        },
        Preset::EnvDiff {
            run: runs[0],
            against: runs[1],
        },
    ];
    for preset in &presets {
        let answer = query::run(&pool, preset).await.unwrap();
        let rows = answer["rows"].as_array().unwrap();
        assert!(!rows.is_empty(), "{preset:?}: {answer}");
        assert!(rows.len() <= MAX_ROWS);
        assert!(canonical_line(&answer).len() <= MAX_BYTES);
        assert_eq!(answer["preset"], preset.name());
        assert_eq!(answer["truncated"], false);
    }
    let similar = query::run(&pool, &presets[2]).await.unwrap();
    assert_eq!(similar["rows"].as_array().unwrap().len(), 3);
    assert_eq!(
        query::run(&pool, &presets[0]).await.unwrap()["rows"][0]["finalState"],
        "failed"
    );
    assert!(
        query::run(
            &pool,
            &Preset::Diff {
                run: runs[0],
                against: Uuid::now_v7()
            }
        )
        .await
        .is_err()
    );
    assert!(
        query::run(
            &pool,
            &Preset::LastGood {
                stage: "nope".into()
            }
        )
        .await
        .is_err()
    );
    // Each answered question left one agent.query line; refused ones none.
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'agent.query'"
        )
        .await,
        presets.len() as i64 + 2
    );
    assert_all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn export_writes_one_line_per_event_for_the_owner_only(pool: PgPool) {
    use std::os::unix::fs::PermissionsExt;
    let (_, job) = new_job(&pool, "DUMMY-OK-8").await;
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, 1, execution)).await;
    handle(&pool, &delivered(job, 1, execution)).await;
    summary(&pool, job).await;
    let root = std::env::temp_dir().join(format!("telemetry-export-{}", Uuid::now_v7()));
    // An empty folder that already exists is used, and closed to others.
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let done = verify::export(&pool, &root).await.unwrap();
    assert_eq!(
        done.events as i64,
        scalar(&pool, "SELECT count(*) FROM telemetry_events").await
    );
    assert_eq!((done.runs, done.summaries), (1, 1));
    let run_dir = root.join("runs").join(job.to_string());
    let controller = std::fs::read_to_string(run_dir.join("events.controller.jsonl")).unwrap();
    let seqs: Vec<i64> = controller
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["seq"]
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(seqs, (1..=seqs.len() as i64).collect::<Vec<_>>());
    for line in controller.lines() {
        assert_eq!(line, canonical_line(&serde_json::from_str(line).unwrap()));
    }
    let stored: String = sqlx::query_scalar("SELECT summary FROM run_summaries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(run_dir.join("run-summary.json")).unwrap(),
        stored
    );
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(run_dir.join("run-summary.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        verify::export(&pool, &root).await.is_err(),
        "never into a directory with files"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

// ----------------------------------------------------------------------------- retention and agents

#[sqlx::test(migrator = "MIGRATOR")]
async fn retention_deletes_old_runs_keeps_their_index_and_spares_runs_under_repair(pool: PgPool) {
    let mut runs = Vec::new();
    for n in 0..2 {
        let (_, job) = new_job(&pool, &format!("DUMMY-OK-R{n}")).await;
        let execution = Uuid::now_v7();
        handle(&pool, &started(job, 1, execution)).await;
        handle(&pool, &delivered(job, 1, execution)).await;
        runs.push(job);
    }
    while monitor::pass(&pool, 100, Duration::ZERO)
        .await
        .unwrap()
        .progressed()
    {}
    exec(
        &pool,
        "UPDATE telemetry_runs SET ended_at = now() - interval '500 days'",
    )
    .await;

    // A repair of the courier's adapter is open: its runs are evidence, kept.
    exec(&pool, "INSERT INTO repair_tasks (id, kind, adapter_key, status) VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending')").await;
    assert_eq!(purge_runs(&pool, 400, 10).await.unwrap().runs, 0);
    exec(&pool, "UPDATE repair_tasks SET status = 'failed'").await;

    assert_eq!(
        purge_runs(&pool, 0, 10).await.unwrap().runs,
        0,
        "0 keeps everything"
    );
    assert_eq!(
        purge_runs(&pool, 600, 10).await.unwrap().runs,
        0,
        "not old enough"
    );
    let first = purge_runs(&pool, 400, 1).await.unwrap();
    assert_eq!((first.runs, first.summaries), (1, 1));
    assert!(first.events > 0);
    assert_eq!(purge_runs(&pool, 400, 10).await.unwrap().runs, 1);
    assert_eq!(purge_runs(&pool, 400, 10).await.unwrap().runs, 0);

    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE run_id IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM run_summaries").await, 0);
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_index WHERE kind = 'runs'"
        )
        .await,
        2
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'retention.deleted'"
        )
        .await,
        2
    );
    assert_all_valid(&pool).await;
    assert!(!verify::verify(&pool).await.unwrap().corrupt());

    // A run whose end was never recorded goes twice as late, counted with the others.
    let (_, open) = new_job(&pool, "DUMMY-OK-R9").await;
    handle(&pool, &started(open, 1, Uuid::now_v7())).await;
    exec(
        &pool,
        "UPDATE telemetry_runs SET started_at = now() - interval '700 days' WHERE ended_at IS NULL",
    )
    .await;
    assert_eq!(
        purge_runs(&pool, 400, 10).await.unwrap().runs,
        0,
        "not yet twice as old"
    );
    exec(
        &pool,
        "UPDATE telemetry_runs SET started_at = now() - interval '900 days' WHERE ended_at IS NULL",
    )
    .await;
    assert_eq!(purge_runs(&pool, 400, 10).await.unwrap().runs, 1);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM telemetry_runs").await,
        0
    );

    // Events outside a run: old ones go, with a record of their own; new ones stay.
    exec(&pool, "INSERT INTO telemetry_events (id, run_id, writer, seq, at, mono_ms, type, event)
                 SELECT gen_random_uuid(), NULL, writer, seq + 1000, now() - interval '500 days', NULL, type, event
                   FROM telemetry_events WHERE type = 'retention.deleted' LIMIT 1").await;
    let system = scalar(
        &pool,
        "SELECT count(*) FROM telemetry_events WHERE run_id IS NULL",
    )
    .await;
    assert_eq!(
        purge_system(&pool, 0, 10).await.unwrap(),
        0,
        "0 keeps everything"
    );
    assert_eq!(purge_system(&pool, 400, 10).await.unwrap(), 1);
    assert_eq!(purge_system(&pool, 400, 10).await.unwrap(), 0);
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE run_id IS NULL"
        )
        .await,
        system
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM telemetry_events WHERE type = 'retention.deleted' AND event->'data'->>'tier' = 'system_records'").await, 1);
    assert_all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_agent_session_adds_up_its_reports_and_ends_with_its_claim(pool: PgPool) {
    let task = Uuid::now_v7();
    let claim = Uuid::now_v7();
    sqlx::query("INSERT INTO repair_tasks (id, kind, adapter_key, status, claim_token) VALUES ($1, 'repair', 'dummy', 'running', $2)")
        .bind(task)
        .bind(claim)
        .execute(&pool)
        .await
        .unwrap();
    let detail = |model, read, write| spend::UsageDetail {
        model,
        cache_read: read,
        cache_write: write,
    };
    assert!(
        spend::record_usage(
            &pool,
            task,
            claim,
            1000,
            100,
            detail(Some("claude-opus-5-5"), Some(600), None)
        )
        .await
        .unwrap()
    );
    assert!(
        spend::record_usage(
            &pool,
            task,
            claim,
            500,
            50,
            detail(Some("has a space"), Some(100), Some(200))
        )
        .await
        .unwrap()
    );
    assert!(
        !spend::record_usage(&pool, task, Uuid::now_v7(), 1, 1, detail(None, None, None))
            .await
            .unwrap(),
        "another claim"
    );
    let row: (String, Option<String>, i64, i64, Option<i64>, Option<i64>, i32) = sqlx::query_as(
        "SELECT purpose, model, tokens_in, tokens_out, cache_read, cache_write, reports FROM agent_sessions",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "diagnose_fix".into(),
            Some("claude-opus-5-5".into()),
            1500,
            150,
            Some(700),
            Some(200),
            2
        )
    );

    exec(
        &pool,
        "UPDATE repair_tasks SET status = 'published', claim_token = NULL, finished_at = now()",
    )
    .await;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT outcome FROM agent_sessions WHERE ended_at IS NOT NULL"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "script_written"
    );
    while monitor::pass(&pool, 100, Duration::ZERO)
        .await
        .unwrap()
        .progressed()
    {}
    let line: String =
        sqlx::query_scalar("SELECT line FROM telemetry_index WHERE kind = 'agent-sessions'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let line: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        (
            line["tokensIn"].as_i64(),
            line["cacheWrite"].as_i64(),
            line["outcome"].as_str()
        ),
        (Some(1500), Some(200), Some("script_written"))
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM telemetry_write_failures").await,
        0
    );

    // Proposals of status mappings: one session each, over when stored.
    courier_engine::services::mapping_proposals::propose(
        &pool,
        Some("claude-haiku-5-5"),
        300,
        20,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(scalar(&pool, "SELECT count(*) FROM agent_sessions WHERE purpose = 'candidate_proposal' AND outcome = 'delivered'").await, 1);
}

// ----------------------------------------------------------------------------- the shared vectors

#[test]
fn the_rust_checks_agree_with_the_shared_vectors() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../contracts/telemetry/v1/vectors.json");
    let vectors: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for event in vectors["valid"].as_array().unwrap() {
        assert_eq!(registry().problems(event), Vec::<String>::new(), "{event}");
    }
    for case in vectors["invalid"].as_array().unwrap() {
        assert!(
            !registry().problems(&case["event"]).is_empty(),
            "accepted: {}",
            case["why"]
        );
    }
    for case in vectors["privacy"].as_array().unwrap() {
        let found = privacy::scan(case["text"].as_str().unwrap()).map(|r| r.id());
        assert_eq!(found, case["rule"].as_str(), "{}", case["text"]);
    }
}
