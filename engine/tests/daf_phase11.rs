//! DAF v3 Phase 11 (13 §2, §4, §5; 09 §2 and §4.3): the records the telemetry spec still
//! lacked. A run's end names its cleanup evidence (a result without it is stored as
//! `unknown`); an exception names its checkpoint and the courier's last good run; the monitor
//! writes the ledgers of closed handoffs, repair records, operator actions, deliveries and
//! acceptances, each once; the journal's timing and sizes reach the endpoint aggregates; the
//! nightly verify runs once a day; a running lookup tells its user when it retries or is slow.

mod common;

use std::time::Duration;

use axum::Router;
use common::{admin, track, user};
use courier_engine::{
    api,
    api::dto::job_notice,
    config::Config,
    db,
    observe::{monitor, registry::registry, verify},
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        kill_switch, transport,
    },
    state::AppState,
    timestamp::Timestamp,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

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

fn identity(job: Uuid, execution: Uuid) -> Value {
    json!({
        "job_id": job, "attempt": 1, "execution_id": execution, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z",
    })
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

/// A lookup of a fresh number, started by a worker: (user key, job, execution).
async fn running(pool: &PgPool, number: &str) -> (String, Uuid, Uuid) {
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
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &envelope("job.started", identity(job, execution))).await,
        Handled::Processed
    );
    (key, job, execution)
}

/// The result of a running lookup: `body` holds outcome, events, error and metrics.
async fn finish(pool: &PgPool, job: Uuid, execution: Uuid, body: Value) -> Handled {
    let mut payload = identity(job, execution);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    for (k, v) in body.as_object().unwrap() {
        payload[k] = v.clone();
    }
    handle(pool, &envelope("job.result", payload)).await
}

fn success(metrics: Value) -> Value {
    json!({ "outcome": "SUCCESS",
            "raw_response": { "content_type": "application/json", "body": {} },
            "events": [{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                         "occurred_at": "2026-11-24T09:45:00Z" }],
            "metrics": metrics })
}

async fn settle(pool: &PgPool) {
    while monitor::pass(pool, 100, Duration::ZERO)
        .await
        .unwrap()
        .progressed()
    {}
}

async fn event_data(pool: &PgPool, run: Uuid, kind: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT event->'data' FROM telemetry_events WHERE run_id = $1 AND type = $2 ORDER BY seq",
    )
    .bind(run)
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn line(pool: &PgPool, kind: &str, key: &str) -> Option<Value> {
    sqlx::query_scalar::<_, String>(
        "SELECT line FROM telemetry_index WHERE kind = $1 AND record_key = $2",
    )
    .bind(kind)
    .bind(key)
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|l| serde_json::from_str(&l).unwrap())
}

async fn lines(pool: &PgPool, kind: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM telemetry_index WHERE kind = $1")
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn summary(pool: &PgPool, run: Uuid) -> Value {
    let text: String = sqlx::query_scalar("SELECT summary FROM run_summaries WHERE run_id = $1")
        .bind(run)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Every stored event passes the registry, and verify finds nothing corrupt.
async fn all_valid(pool: &PgPool) {
    let events: Vec<Value> = sqlx::query_scalar("SELECT event FROM telemetry_events")
        .fetch_all(pool)
        .await
        .unwrap();
    for event in &events {
        assert!(
            registry().problems(event).is_empty(),
            "{event}: {:?}",
            registry().problems(event)
        );
    }
    let report = verify::verify(pool).await.unwrap();
    assert!(!report.corrupt(), "{report:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_without_cleanup_evidence_is_stored_as_unknown_and_named_at_the_end(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1101").await;
    finish(&pool, job, execution, success(json!({"duration_ms": 200}))).await;
    let stored: String = sqlx::query_scalar(
        "SELECT metrics->>'cleanup' FROM adapter_execution_logs WHERE job_id = $1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, "unknown");
    let ended = event_data(&pool, job, "run.ended").await;
    assert_eq!(ended[0]["cleanup"], "unknown");
    assert_eq!(ended[0]["finalState"], "complete");

    // A cleanup the worker reported is kept as it said.
    let (_, other, execution) = running(&pool, "DUMMY-OK-1102").await;
    finish(
        &pool,
        other,
        execution,
        success(json!({"duration_ms": 200, "cleanup": "logout_verified"})),
    )
    .await;
    settle(&pool).await;
    assert_eq!(summary(&pool, job).await["cleanup"], "unknown");
    assert_eq!(summary(&pool, other).await["cleanup"], "logout_verified");
    assert_eq!(summary(&pool, other).await["derivedBy"]["version"], "1.2.0");
    assert_eq!(
        line(&pool, "runs", &other.to_string()).await.unwrap()["cleanup"],
        "logout_verified"
    );
    all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exception_names_its_checkpoint_and_the_couriers_last_good_run(pool: PgPool) {
    let (_, good, execution) = running(&pool, "DUMMY-OK-1103").await;
    finish(&pool, good, execution, success(json!({}))).await;
    let (_, bad, execution) = running(&pool, "DUMMY-OK-1104").await;
    finish(
        &pool,
        bad,
        execution,
        json!({ "outcome": "FAILURE",
                "error": { "class": "PARSE_ERROR", "message": "simulated", "retryable": false,
                           "retry_after_ms": null } }),
    )
    .await;
    let raised = event_data(&pool, bad, "exception.raised").await;
    assert_eq!(raised.len(), 1);
    assert_eq!(raised[0]["lastGoodRunId"], json!(good));
    assert_eq!(raised[0]["sessionUsable"], false);
    assert_eq!(raised[0]["checkpoint"], "before_irreversible");
    all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_completed_run_gets_one_delivery_receipt_and_later_its_acceptance(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1105").await;
    finish(&pool, job, execution, success(json!({}))).await;
    settle(&pool).await;
    settle(&pool).await;
    let receipt = line(&pool, "deliveries", &job.to_string()).await.unwrap();
    assert_eq!(receipt["state"], "confirmed");
    assert_eq!(receipt["key"], "store:result");
    assert_eq!(lines(&pool, "deliveries").await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM telemetry_events WHERE type = 'delivery.receipt'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    // Not accepted yet: a week has not passed.
    assert_eq!(lines(&pool, "acceptance").await, 0);
    sqlx::query("UPDATE tracking_jobs SET completed_at = now() - interval '8 days' WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    settle(&pool).await;
    let accepted = line(&pool, "acceptance", &job.to_string()).await.unwrap();
    assert_eq!(accepted["basis"], "implicit_7d");
    settle(&pool).await;
    assert_eq!(lines(&pool, "acceptance").await, 1);
    all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_person_who_looked_again_within_the_week_did_not_accept_the_run(pool: PgPool) {
    let (key, job, execution) = running(&pool, "DUMMY-OK-1106").await;
    finish(&pool, job, execution, success(json!({}))).await;
    settle(&pool).await;
    sqlx::query("UPDATE tracking_jobs SET completed_at = now() - interval '8 days' WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    // The person asked again (a manual refresh, made to look half a day after the result).
    let reply = common::call(
        &app(&pool),
        axum::http::Method::POST,
        &format!(
            "/v1/tracking-requests/{}/refresh",
            sqlx::query_scalar::<_, Uuid>(
                "SELECT r.id FROM tracking_requests r JOIN tracking_jobs j ON j.shipment_id = r.shipment_id
                  WHERE j.id = $1 LIMIT 1"
            )
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap()
        ),
        Some(&key),
        None,
    )
    .await;
    assert!(reply.status.is_success(), "{:?}", reply.body);
    sqlx::query(
        "UPDATE tracking_jobs SET created_at = now() - interval '7 days 12 hours'
          WHERE id <> $1 AND shipment_id = (SELECT shipment_id FROM tracking_jobs WHERE id = $1)",
    )
    .bind(job)
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    assert_eq!(
        line(&pool, "acceptance", &job.to_string()).await.unwrap()["basis"],
        "rejected"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_operator_action_is_recorded_once_from_its_audit_record(pool: PgPool) {
    let (admin_id, _) = admin(&pool, "admin@example.com").await;
    let mut conn = pool.acquire().await.unwrap();
    kill_switch::set(&mut conn, "all", "maintenance", admin_id)
        .await
        .unwrap();
    kill_switch::clear(&mut conn, "all", admin_id)
        .await
        .unwrap();
    drop(conn);
    settle(&pool).await;
    settle(&pool).await;
    assert_eq!(lines(&pool, "operator").await, 2);
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT event->'data'->>'reason' FROM telemetry_events WHERE type = 'operator.action'
          ORDER BY at, seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(reasons, ["kill_switch_on", "kill_switch_off"]);
    let principal: String = sqlx::query_scalar(
        "SELECT event->'data'->>'principal' FROM telemetry_events WHERE type = 'operator.action' LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(principal, "principal:admin");
    // The engine's own audit records are no operator actions.
    sqlx::query(
        "INSERT INTO audit_log (id, actor_type, action, outcome) VALUES (gen_random_uuid(), 'engine', 'kill_switch.set', 'allowed')",
    )
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    assert_eq!(lines(&pool, "operator").await, 2);
    all_valid(&pool).await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_closed_handoff_and_a_repair_record_each_get_one_ledger_line(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1107").await;
    finish(
        &pool,
        job,
        execution,
        json!({ "outcome": "FAILURE",
                "error": { "class": "PARSE_ERROR", "message": "simulated", "retryable": false,
                           "retry_after_ms": null } }),
    )
    .await;
    courier_engine::services::handoffs::monitor_once(&pool, 300)
        .await
        .unwrap();
    let key: String = sqlx::query_scalar(
        "SELECT handoff_key FROM daf_handoffs WHERE job_id = $1 AND event = 'enqueued'",
    )
    .bind(job)
    .fetch_one(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    // Open: no line yet.
    assert_eq!(lines(&pool, "handoffs").await, 0);
    sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         VALUES (gen_random_uuid(), $1, $2, 'superseded', 'monitor')",
    )
    .bind(job)
    .bind(&key)
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    let closed = line(&pool, "handoffs", &format!("{key}:superseded"))
        .await
        .unwrap();
    assert_eq!(closed["code"], "PARSE_ERROR");
    assert_eq!(closed["closedBy"], "superseded");
    assert_eq!(closed["disposition"], "abandoned");
    assert_eq!(closed["taskCompleted"], false);

    let record: Uuid = sqlx::query_scalar(
        "INSERT INTO daf_repair_records (adapter_key, handoff_keys, root_cause, commit_sha,
                                         fail_before_pass_after, suite_result, prevention_status)
         VALUES ('dummy', ARRAY[$1], '{\"category\": \"selector_drift\", \"statement\": \"The result table moved\",
                 \"confidence\": \"probable\", \"evidenceRefs\": []}', 'abcdef0', false, 'pass', 'N')
         RETURNING id",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    let repair = line(&pool, "repairs", &record.to_string()).await.unwrap();
    assert_eq!(repair["rootCause"]["category"], "selector_drift");
    assert!(
        repair.get("statement").is_none() && !repair.to_string().contains("table moved"),
        "the statement is not copied: {repair}"
    );
    assert!(
        line(&pool, "repairs", &format!("{record}:proof"))
            .await
            .is_none()
    );
    sqlx::query("UPDATE daf_repair_records SET first_live_proof_run_id = $1 WHERE id = $2")
        .bind(job)
        .bind(record)
        .execute(&pool)
        .await
        .unwrap();
    settle(&pool).await;
    assert_eq!(
        line(&pool, "repairs", &format!("{record}:proof"))
            .await
            .unwrap()["firstLiveProofRunId"],
        json!(job)
    );
    assert_eq!(lines(&pool, "repairs").await, 2);

    // A line too long to store leaves a marker and never holds up the next one.
    let long: Vec<String> = (0..40)
        .map(|i| format!("{i}-{}", "k".repeat(150)))
        .collect();
    let record: Uuid = sqlx::query_scalar(
        "INSERT INTO daf_repair_records (adapter_key, stage, handoff_keys, root_cause, commit_sha,
                                         fail_before_pass_after, suite_result, prevention_status)
         VALUES ('dummy', $1, $2, '{\"category\": \"unknown\", \"statement\": \"Not known\",
                 \"confidence\": \"unproven\", \"unprovenBecause\": \"no_time\", \"evidenceRefs\": []}',
                 'abcdef0', false, 'not_run', 'N')
         RETURNING id",
    )
    .bind("x".repeat(4000))
    .bind(&long)
    .fetch_one(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    assert_eq!(
        line(&pool, "repairs", &record.to_string()).await.unwrap()["dropped"],
        "line_too_long"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_journals_timing_and_sizes_reach_the_endpoint_aggregate(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1108").await;
    let journal = json!([
        {"v": 2, "seq": 1, "phase": "request", "req_id": 1, "stage": "lookup", "step": "search",
         "method": "GET", "origin": "portal.test", "path_template": "/track", "initiator": "http",
         "third_party": false, "fields": [], "shape_digest": "fn:00000000", "req_bytes": 0},
        {"v": 2, "seq": 2, "phase": "response", "req_id": 1, "status": 200,
         "content_type": "application/json", "download": false, "fields": [],
         "dur_ms": 120, "resp_bytes": 900},
        {"v": 2, "seq": 3, "phase": "request", "req_id": 3, "stage": "lookup", "step": "search",
         "method": "GET", "origin": "portal.test", "path_template": "/track", "initiator": "http",
         "third_party": false, "fields": [], "shape_digest": "fn:00000000", "req_bytes": 0},
        {"v": 2, "seq": 4, "phase": "response", "req_id": 3, "status": 200,
         "content_type": "application/json", "download": true, "fields": [],
         "dur_ms": 400, "resp_bytes": 100},
    ]);
    assert_eq!(
        finish(
            &pool,
            job,
            execution,
            success(json!({"journal": journal, "run_params": {}}))
        )
        .await,
        Handled::Processed
    );
    let manifest = courier_engine::task::courier::load().unwrap();
    transport::mine(&pool, manifest, 100).await.unwrap();
    let (p50, max, size): (Option<i32>, Option<i32>, Option<i64>) = sqlx::query_as(
        "SELECT p50_ms, max_ms, resp_bytes_p50 FROM daf_endpoint_runs WHERE job_id = $1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((p50, max, size), (Some(120), Some(400), Some(100)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_journal_line_with_a_negative_time_is_refused(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1109").await;
    let journal = json!([
        {"v": 2, "seq": 1, "phase": "response", "req_id": 1, "status": 200, "fields": [],
         "dur_ms": -5},
    ]);
    assert!(matches!(
        finish(&pool, job, execution, success(json!({"journal": journal}))).await,
        Handled::Rejected(_)
    ));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_nightly_verify_runs_once_a_day_and_keeps_only_counts(pool: PgPool) {
    let (_, job, execution) = running(&pool, "DUMMY-OK-1110").await;
    finish(&pool, job, execution, success(json!({}))).await;
    settle(&pool).await;
    assert_eq!(verify::nightly(&pool).await.unwrap(), Some(false));
    assert_eq!(verify::nightly(&pool).await.unwrap(), None);
    let (corrupt, counts): (Option<bool>, Value) =
        sqlx::query_as("SELECT corrupt, counts FROM telemetry_verify_runs")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(corrupt, Some(false));
    assert!(counts["eventsChecked"].as_i64().unwrap() > 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM alerts WHERE details->>'reason' = 'telemetry_corrupt'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
}

#[test]
fn a_running_lookup_tells_its_user_when_it_retries_or_is_slow() {
    let now = Timestamp::now();
    let just = Timestamp::parse_rfc3339(&{
        let t = time::OffsetDateTime::now_utc() - time::Duration::seconds(2);
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    })
    .unwrap();
    let old = Timestamp::parse_rfc3339(&{
        let t = time::OffsetDateTime::now_utc() - time::Duration::seconds(40);
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    })
    .unwrap();
    assert_eq!(job_notice(Some("running:queue"), 1, 5, just, now), None);
    assert!(
        job_notice(Some("running:queue"), 2, 5, just, now)
            .unwrap()
            .contains("attempt 2 of 5")
    );
    assert!(
        job_notice(Some("running:lookup"), 1, 5, old, now)
            .unwrap()
            .contains("longer than usual")
    );
    // Waiting for the person, or ended: nothing.
    assert_eq!(
        job_notice(Some("waiting_input:lookup"), 3, 5, old, now),
        None
    );
    assert_eq!(job_notice(Some("complete"), 3, 5, old, now), None);
    assert_eq!(job_notice(None, 3, 5, old, now), None);
}
