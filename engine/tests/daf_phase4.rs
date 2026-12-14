//! DAF v3 Phase 4 (M8, M9): a lookup stopped for the agent is handed over once (append-only
//! journal, a separate wake), followed up twice and escalated; the agent finishes it from its
//! checkpoint before the fix ships; a failed repair leaves it unresolved for the owner.

mod common;

use axum::{Router, http::Method};
use common::{admin, call, complete_all_jobs, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        handoffs::{self, Finished, Pass},
        repairs::{self, Finish},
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

fn master() -> MasterKey {
    MasterKey::from_hex(&"7c".repeat(32), 1).unwrap()
}

fn app(pool: &PgPool) -> Router {
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master())),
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

fn identity(job_id: Uuid, execution_id: Uuid) -> Value {
    json!({
        "job_id": job_id, "attempt": 1, "execution_id": execution_id, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z",
    })
}

fn started(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    envelope("job.started", identity(job_id, execution_id))
}

fn result(job_id: Uuid, execution_id: Uuid, body: Value) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    for (key, value) in body.as_object().unwrap() {
        payload[key] = value.clone();
    }
    envelope("job.result", payload)
}

fn failure(job_id: Uuid, execution_id: Uuid, class: &str, retryable: bool) -> Vec<u8> {
    result(
        job_id,
        execution_id,
        json!({ "outcome": "FAILURE",
                "error": { "class": class, "message": "simulated", "retryable": retryable,
                           "retry_after_ms": null } }),
    )
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

async fn text(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn scalar(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A lookup of an organization user that is running (started by a worker).
async fn running_job(pool: &PgPool) -> (String, Uuid, Uuid, String) {
    let (_, key) = user(pool, "owner@example.com").await;
    let (_, admin_key) = admin(pool, "admin@example.com").await;
    let reply = track(&app(pool), &key, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &started(job_id, execution)).await,
        Handled::Processed
    );
    (admin_key, job_id, execution, key)
}

/// A lookup that ended with `code` (not retried): its job id and the user's key.
async fn stopped(pool: &PgPool, code: &str) -> (Uuid, String, String) {
    let (_, job_id, execution, key) = running_job(pool).await;
    assert_eq!(
        handle(pool, &failure(job_id, execution, code, false)).await,
        Handled::Processed
    );
    // A test owns the repairs: none opened by the failure itself.
    sqlx::query("DELETE FROM repair_tasks")
        .execute(pool)
        .await
        .unwrap();
    (job_id, key, code.to_string())
}

async fn events_of(pool: &PgPool, job_id: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event || COALESCE(':' || followup_count::text, '')
                      || COALESCE(':' || disposition, '')
           FROM daf_handoffs WHERE job_id = $1 ORDER BY at, id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A running repair of the dummy courier; its id and claim token.
async fn running_repair(pool: &PgPool) -> (Uuid, Uuid) {
    let (id, token) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO repair_tasks
             (id, kind, adapter_key, adapter_version, status, claim_token, claimed_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', 'running', $2, clock_timestamp())",
    )
    .bind(id)
    .bind(token)
    .execute(pool)
    .await
    .unwrap();
    (id, token)
}

fn read(number: &str) -> Value {
    json!({ "results": [{
        "tracking_number": number,
        "events": [{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                     "occurred_at": "2026-11-24T09:00:00Z" }],
    }] })
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_stopped_lookup_is_handed_over_once_with_a_separate_wake(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    let run_state = text(&pool, "SELECT run_state FROM tracking_jobs").await;
    assert_eq!(run_state, "agent_review_required");
    let first = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!(first.enqueued, 1);
    // Retried passes never duplicate an event.
    for _ in 0..3 {
        assert_eq!(
            handoffs::monitor_once(&pool, 300).await.unwrap(),
            Pass::default()
        );
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested"]
    );
    // Identifiers only: the code and the allowed actions, never the number.
    let (code, caps, version): (String, Vec<String>, i32) = sqlx::query_as(
        "SELECT code, capabilities, wake_version FROM daf_handoffs WHERE event = 'enqueued'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(code, "PARSE_ERROR");
    assert_eq!(caps, ["inspect", "finish", "propose_change"]);
    assert_eq!(version, handoffs::WAKE_VERSION);
    let wake = handoffs::wake_text(&code, &caps);
    assert!(wake.starts_with("Wake instruction v1."), "{wake}");
    assert!(!wake.contains("DUMMY-OK-1"));
    // Enqueued is not resolved.
    let listed = get(
        &app(&pool),
        "/v1/handoffs",
        &admin(&pool, "a2@example.com").await.1,
    )
    .await;
    assert_eq!(
        listed.body["items"][0]["state"], "open",
        "{:?}",
        listed.body
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_the_agent_has_no_part_in_is_never_handed_over(pool: PgPool) {
    // A courier that refused the lookup: no wake.
    stopped(&pool, "BLOCKED").await;
    assert_eq!(
        handoffs::monitor_once(&pool, 0).await.unwrap(),
        Pass::default()
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM daf_handoffs").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn follow_ups_stop_at_two_then_the_owner_is_told(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 0).await.unwrap();
    for _ in 0..5 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        [
            "enqueued",
            "wake_requested",
            "followup:1",
            "followup:2",
            "escalated"
        ]
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'handoff.escalated'"
        )
        .await,
        1
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_follow_up_while_a_repair_of_the_courier_runs(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 0).await.unwrap();
    running_repair(&pool).await;
    for _ in 0..4 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_journal_is_append_only(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 0).await.unwrap();
    for sql in [
        "UPDATE daf_handoffs SET written_by = 'monitor'",
        "DELETE FROM daf_handoffs",
        "TRUNCATE daf_handoffs",
    ] {
        let error = sqlx::query(sql).execute(&pool).await.unwrap_err();
        assert!(error.to_string().contains("append-only"), "{sql}: {error}");
    }
    let error = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         VALUES (gen_random_uuid(), $1, 'other:1:lookup', 'escalated', 'monitor')",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("never enqueued"), "{error}");
    // Only the agent's channel writes a disposition.
    let error = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by, disposition)
         SELECT gen_random_uuid(), job_id, handoff_key, 'disposition', 'monitor', 'delivered'
           FROM daf_handoffs LIMIT 1",
    )
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("check"), "{error}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_agent_finishes_the_lookup_from_its_checkpoint(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 0).await.unwrap();
    let (task, token) = running_repair(&pool).await;
    // A wrong claim finishes nothing.
    assert_eq!(
        handoffs::finish_lookups(&pool, task, Uuid::now_v7(), &read("DUMMY-OK-1"))
            .await
            .unwrap(),
        Finished::Unknown
    );
    // Not a number of a stopped lookup.
    assert_eq!(
        handoffs::finish_lookups(&pool, task, token, &read("DUMMY-OK-9"))
            .await
            .unwrap(),
        Finished::Unknown
    );
    assert!(matches!(
        handoffs::finish_lookups(&pool, task, token, &json!({ "results": [], "x": 1 }))
            .await
            .unwrap(),
        Finished::Invalid(_)
    ));
    assert_eq!(
        handoffs::finish_lookups(&pool, task, token, &read("DUMMY-OK-1"))
            .await
            .unwrap(),
        Finished::Stored(1)
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM tracking_events WHERE origin = 'agent_finish'"
        )
        .await,
        1
    );
    assert_eq!(
        text(&pool, "SELECT current_status::text FROM shipments").await,
        "DELIVERED"
    );
    // Never twice, and nothing is followed up after.
    assert_eq!(
        handoffs::finish_lookups(&pool, task, token, &read("DUMMY-OK-1"))
            .await
            .unwrap(),
        Finished::Unknown
    );
    for _ in 0..4 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested", "disposition:delivered"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_whose_answer_may_have_been_used_is_not_finished(pool: PgPool) {
    // The ambiguous route allows only `inspect`: an unsupported checkpoint stays paused.
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tracking_jobs SET last_error_class = 'AMBIGUOUS_LOOKUP'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let caps: Vec<String> =
        sqlx::query_scalar("SELECT capabilities FROM daf_handoffs WHERE event = 'enqueued'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(caps, ["inspect"]);
    let (task, token) = running_repair(&pool).await;
    assert_eq!(
        handoffs::finish_lookups(&pool, task, token, &read("DUMMY-OK-1"))
            .await
            .unwrap(),
        Finished::Unknown
    );
    // It waits for a person (DAF Phase 8): the monitor's disposition, nothing else.
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested", "disposition:waiting_user"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_repair_leaves_the_lookup_unresolved_for_the_owner(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let (task, token) = running_repair(&pool).await;
    let failed: Finish =
        serde_json::from_value(json!({ "status": "failed", "reason": "the trial failed" }))
            .unwrap();
    assert!(repairs::finish(&pool, task, token, &failed).await.unwrap());
    let pass = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!(pass.escalated, 1);
    assert_eq!(
        events_of(&pool, job_id).await,
        [
            "enqueued",
            "wake_requested",
            "disposition:unresolved",
            "escalated"
        ]
    );
    let listed = get(
        &app(&pool),
        "/v1/handoffs",
        &admin(&pool, "a2@example.com").await.1,
    )
    .await;
    assert_eq!(listed.body["items"][0]["state"], "escalated");
    assert!(
        listed.body["items"][0]["required_action"]
            .as_str()
            .is_some()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_later_finished_lookup_supersedes_the_handoff(pool: PgPool) {
    let (job_id, key, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let request = text(&pool, "SELECT id::text FROM tracking_requests").await;
    let refresh = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{request}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert!(refresh.status.is_success(), "{:?}", refresh.body);
    complete_all_jobs(&pool).await;
    assert_eq!(
        handoffs::monitor_once(&pool, 0).await.unwrap().superseded,
        1
    );
    for _ in 0..3 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested", "superseded"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_a_platform_admin_sees_the_handoffs(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let reply = get(&app(&pool), "/v1/handoffs", &key).await;
    assert_eq!(reply.status, 403);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_archived_shipment_closes_its_handoff_and_nothing_is_escalated(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    sqlx::query("UPDATE shipments SET archived_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..4 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested", "superseded"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_repair_leaves_a_handoff_it_never_tried_open(pool: PgPool) {
    // Handed over after the repair was claimed (an hour ago): it never had this number.
    let (task, token) = (Uuid::now_v7(), Uuid::now_v7());
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    sqlx::query("INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, claim_token, claimed_at)
                 VALUES ($1, 'repair', 'dummy', '0.1.0', 'running', $2, now() - interval '1 hour')")
        .bind(task)
        .bind(token)
        .execute(&pool)
        .await
        .unwrap();
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let failed: Finish =
        serde_json::from_value(json!({ "status": "failed", "reason": "the trial failed" }))
            .unwrap();
    assert!(repairs::finish(&pool, task, token, &failed).await.unwrap());
    handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!(
        events_of(&pool, job_id).await,
        ["enqueued", "wake_requested"]
    );
}
