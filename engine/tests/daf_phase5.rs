//! DAF v3 Phase 5 (M10, M10b): the operator's hold before a result is shown (continue,
//! abort, timeout, a run that ends first), bound to its own launch; and the agent's token
//! reaches none of the privileged actions.

mod common;

use axum::{Router, http::Method};
use common::{admin, call, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        holds, reaper,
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
async fn running_job(pool: &PgPool) -> (String, Uuid, Uuid) {
    let (_, key) = user(pool, "owner@example.com").await;
    let (_, admin_key) = admin(pool, "admin@example.com").await;
    let reply = track(&app(pool), &key, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &started(job_id, execution)).await,
        Handled::Processed
    );
    (admin_key, job_id, execution)
}

fn challenge(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!("otp");
    payload["prompt"] = json!("Enter the 6-digit code sent to your phone.");
    payload["session_ref"] = json!(Uuid::now_v7());
    payload["response_format"] = json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    envelope("job.intervention_required", payload)
}

fn found(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    result(
        job_id,
        execution_id,
        json!({ "outcome": "SUCCESS",
                "raw_response": { "content_type": "application/json", "body": {} },
                "events": [{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                             "occurred_at": "2026-11-24T09:45:00Z" }],
                "metrics": { "duration_ms": 200 } }),
    )
}

async fn arm(pool: &PgPool, key: &str, job_id: Uuid, body: Value) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/jobs/{job_id}/hold"),
        Some(key),
        Some(body),
    )
    .await
}

async fn decide(
    pool: &PgPool,
    key: &str,
    job_id: Uuid,
    nonce: &str,
    action: &str,
) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/jobs/{job_id}/handback"),
        Some(key),
        Some(json!({ "nonce": nonce, "action": action })),
    )
    .await
}

async fn delivered(pool: &PgPool) -> i64 {
    scalar(
        pool,
        "SELECT count(*) FROM tracking_events WHERE source = 'courier'",
    )
    .await
}

/// A running job with an armed hold, whose result arrived and is held: (admin key, job, nonce).
async fn held(pool: &PgPool) -> (String, Uuid, String) {
    let (admin_key, job_id, execution) = running_job(pool).await;
    let armed = arm(pool, &admin_key, job_id, json!({ "minutes": 5 })).await;
    assert_eq!(armed.status, 201, "{:?}", armed.body);
    assert_eq!(armed.body["hold_point"], "before_delivery");
    let body = found(job_id, execution);
    assert_eq!(handle(pool, &body).await, Handled::Processed);
    // A redelivery of the same result while it is held changes nothing.
    assert_eq!(handle(pool, &body).await, Handled::Duplicate);
    assert_eq!(
        text(pool, "SELECT run_state FROM tracking_jobs").await,
        "held:before_delivery"
    );
    assert_eq!(
        text(pool, "SELECT status::text FROM tracking_jobs").await,
        "PROCESSING"
    );
    assert_eq!(delivered(pool).await, 0, "nothing is shown while held");
    let list = get(&app(pool), "/v1/holds", &admin_key).await;
    let nonce = list.body["items"][0]["nonce"]
        .as_str()
        .expect("the nonce while held")
        .to_string();
    (admin_key, job_id, nonce)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_continued_hold_shows_the_result_once(pool: PgPool) {
    let (admin_key, job_id, nonce) = held(&pool).await;
    let label = courier_engine::task::taxonomy::progress(
        courier_engine::task::courier::load().unwrap(),
        "held:before_delivery",
    );
    assert!(label.starts_with("Held"), "{label}");
    // The wrong nonce decides nothing.
    let wrong = decide(
        &pool,
        &admin_key,
        job_id,
        &Uuid::now_v7().to_string(),
        "continue",
    )
    .await;
    assert_eq!(wrong.status, 409);
    assert_eq!(wrong.body["error"]["code"], "wrong_nonce");
    let done = decide(&pool, &admin_key, job_id, &nonce, "continue").await;
    assert_eq!(done.status, 200, "{:?}", done.body);
    assert_eq!(
        done.body,
        json!({ "action": "continue", "ended": true, "final_state": "complete" })
    );
    assert_eq!(delivered(&pool).await, 1);
    // Made again: the recorded outcome, nothing applied twice.
    let again = decide(&pool, &admin_key, job_id, &nonce, "abort").await;
    assert_eq!(again.body["action"], "continue");
    assert_eq!(again.body["final_state"], "complete");
    assert_eq!(delivered(&pool).await, 1);
    assert_eq!(
        text(&pool, "SELECT state FROM daf_holds").await,
        "continued"
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_holds WHERE result IS NOT NULL"
        )
        .await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_aborted_hold_shows_nothing_and_wakes_no_one(pool: PgPool) {
    let (admin_key, job_id, nonce) = held(&pool).await;
    let done = decide(&pool, &admin_key, job_id, &nonce, "abort").await;
    assert_eq!(
        done.body,
        json!({ "action": "abort", "ended": true, "final_state": "held_aborted" })
    );
    assert_eq!(delivered(&pool).await, 0);
    assert_eq!(
        text(&pool, "SELECT status::text FROM tracking_jobs").await,
        "CANCELLED"
    );
    // No wake: nothing is handed to the agent.
    courier_engine::services::handoffs::monitor_once(&pool, 0)
        .await
        .unwrap();
    assert_eq!(scalar(&pool, "SELECT count(*) FROM daf_handoffs").await, 0);
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM job_attempts WHERE closed_at IS NULL"
        )
        .await,
        0
    );
    // Audited: armed, started, decided.
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action IN ('hold.armed', 'hold.started', 'hold.decided')"
        )
        .await,
        3
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_hold_that_runs_out_shows_nothing(pool: PgPool) {
    let (admin_key, job_id, nonce) = held(&pool).await;
    // The reaper leaves a held job alone, however late.
    sqlx::query("UPDATE tracking_jobs SET execution_deadline_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    reaper::reap_expired(&pool, 10, POLICY).await.unwrap();
    assert_eq!(
        text(&pool, "SELECT run_state FROM tracking_jobs").await,
        "held:before_delivery"
    );
    sqlx::query("UPDATE daf_holds SET deadline_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let swept = holds::sweep(&pool, POLICY).await.unwrap();
    assert_eq!(swept.timed_out, 1);
    assert_eq!(
        text(&pool, "SELECT run_state FROM tracking_jobs").await,
        "held_timeout"
    );
    assert_eq!(delivered(&pool).await, 0);
    // A late decision gets the recorded outcome; nothing is shown.
    let late = decide(&pool, &admin_key, job_id, &nonce, "continue").await;
    assert_eq!(late.body["action"], "timeout");
    assert_eq!(late.body["final_state"], "held_timeout");
    assert_eq!(delivered(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_that_fails_before_its_hold_disarms_it(pool: PgPool) {
    let (admin_key, job_id, execution) = running_job(&pool).await;
    assert_eq!(arm(&pool, &admin_key, job_id, json!({})).await.status, 201);
    // A failure is never held.
    handle(&pool, &failure(job_id, execution, "BLOCKED", false)).await;
    holds::sweep(&pool, POLICY).await.unwrap();
    assert_eq!(text(&pool, "SELECT state FROM daf_holds").await, "disarmed");
    assert!(
        text(&pool, "SELECT run_state FROM tracking_jobs")
            .await
            .starts_with("ended_external")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_plan_is_claimed_only_by_its_own_launch(pool: PgPool) {
    let (admin_key, job_id, execution) = running_job(&pool).await;
    // Another job of another user: armed on it, never on this one.
    let (_, other_key) = user(&pool, "other@example.com").await;
    let other = track(&app(&pool), &other_key, "DUMMY-OK-2").await;
    let other_job = Uuid::parse_str(other.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        arm(&pool, &admin_key, other_job, json!({})).await.status,
        201
    );
    assert_eq!(
        handle(&pool, &found(job_id, execution)).await,
        Handled::Processed
    );
    let state: String = sqlx::query_scalar("SELECT run_state FROM tracking_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "complete");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_rejected_plan_writes_nothing(pool: PgPool) {
    let (admin_key, job_id, _) = running_job(&pool).await;
    let (_, user_key) = user(&pool, "someone@example.com").await;
    assert_eq!(arm(&pool, &user_key, job_id, json!({})).await.status, 403);
    assert_eq!(
        arm(&pool, &admin_key, job_id, json!({ "minutes": 31 }))
            .await
            .status,
        422
    );
    assert_eq!(
        arm(&pool, &admin_key, job_id, json!({ "x": 1 }))
            .await
            .status,
        422
    );
    assert_eq!(
        arm(&pool, &admin_key, Uuid::now_v7(), json!({}))
            .await
            .status,
        404
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM daf_holds").await, 0);
    assert_eq!(arm(&pool, &admin_key, job_id, json!({})).await.status, 201);
    assert_eq!(arm(&pool, &admin_key, job_id, json!({})).await.status, 409);
    // No decision before the result is held.
    let early = decide(
        &pool,
        &admin_key,
        job_id,
        &Uuid::now_v7().to_string(),
        "continue",
    )
    .await;
    assert_eq!(early.body["error"]["code"], "not_held");
    // The held state cannot be written by hand.
    sqlx::query("UPDATE tracking_jobs SET run_state = 'held:before_delivery'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        text(&pool, "SELECT run_state FROM tracking_jobs").await,
        "running:lookup"
    );
}

// ----------------------------------------------------------------------------- M10b

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

/// Penetration-style: the agent's only credential (the repair token) reaches none of the
/// broker's privileged actions, no worker's endpoint and no credential.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_agents_token_reaches_no_privileged_action(pool: PgPool) {
    let (_, job_id, _) = running_job(&pool).await;
    let public = app(&pool);
    for (method, path) in [
        (Method::GET, "/v1/holds".to_string()),
        (Method::POST, format!("/v1/jobs/{job_id}/hold")),
        (Method::POST, format!("/v1/jobs/{job_id}/handback")),
        (Method::GET, "/v1/kill-switch".to_string()),
        (Method::PUT, "/v1/kill-switch/all".to_string()),
        (Method::GET, "/v1/handoffs".to_string()),
        (Method::GET, "/v1/tracking-requests".to_string()),
    ] {
        let reply = call(
            &public,
            method.clone(),
            &path,
            Some(REPAIR_TOKEN),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, 401, "{method} {path}: {:?}", reply.body);
    }
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    for path in [
        "/internal/v1/credentials/resolve",
        "/internal/v1/interventions/resolve",
    ] {
        let reply = call(
            &internal,
            Method::POST,
            path,
            Some(REPAIR_TOKEN),
            Some(json!({})),
        )
        .await;
        assert!(
            reply.status == 401 || reply.status == 403,
            "{path}: {} {:?}",
            reply.status,
            reply.body
        );
    }
    assert_eq!(scalar(&pool, "SELECT count(*) FROM daf_holds").await, 0);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_kill_switch").await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn other_messages_of_a_held_job_change_nothing_and_fail_nothing(pool: PgPool) {
    let (admin_key, job_id, nonce) = held(&pool).await;
    // A late start, a challenge and a failure of the held job: no error, nothing moves.
    let late = Uuid::now_v7();
    for body in [
        started(job_id, late),
        challenge(job_id, late),
        failure(job_id, late, "AUTH_INVALID", true),
    ] {
        handle_event(&pool, &body, Sender::Engine, POLICY)
            .await
            .unwrap();
        assert_eq!(
            text(&pool, "SELECT run_state FROM tracking_jobs").await,
            "held:before_delivery"
        );
    }
    // A dead letter's or the reaper's closing leaves it too.
    let closed = courier_engine::services::close_attempt::close_attempt(
        &mut pool.acquire().await.unwrap(),
        job_id,
        1,
        &courier_engine::services::close_attempt::Closure::Failed {
            class: courier_engine::domain::ErrorClass::WorkerLost,
            message: "x",
            retryable: true,
            retry_after_ms: None,
            closed_by: courier_engine::services::close_attempt::ClosedBy::DeadLetter,
            execution_id: None,
        },
        POLICY,
    )
    .await
    .unwrap();
    assert!(closed.is_none());
    assert_eq!(
        text(&pool, "SELECT run_state FROM tracking_jobs").await,
        "held:before_delivery"
    );
    // And the hold still decides.
    let done = decide(&pool, &admin_key, job_id, &nonce, "continue").await;
    assert_eq!(done.body["final_state"], "complete", "{:?}", done.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_continued_result_that_cannot_be_applied_ends_the_job_unshown(pool: PgPool) {
    let (admin_key, job_id, nonce) = held(&pool).await;
    // The kept message names an attempt the job never had: the handler refuses it.
    sqlx::query(
        "UPDATE daf_holds SET result = convert_to(replace(convert_from(result, 'UTF8'),
                 '\"attempt\":1', '\"attempt\":7'), 'UTF8')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let done = decide(&pool, &admin_key, job_id, &nonce, "continue").await;
    assert_eq!(done.body["final_state"], "held_aborted", "{:?}", done.body);
    assert_eq!(
        text(&pool, "SELECT status::text FROM tracking_jobs").await,
        "CANCELLED"
    );
    assert_eq!(delivered(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_decision_after_the_deadline_is_not_applied(pool: PgPool) {
    // 03 §6.3: before the sweeper's next pass, a continue past the deadline ends the hold as
    // the sweeper would; nothing is shown.
    let (admin_key, job_id, nonce) = held(&pool).await;
    sqlx::query("UPDATE daf_holds SET deadline_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let late = decide(&pool, &admin_key, job_id, &nonce, "continue").await;
    assert_eq!(late.body["action"], "timeout", "{:?}", late.body);
    assert_eq!(late.body["final_state"], "held_timeout");
    assert_eq!(delivered(&pool).await, 0);
    assert_eq!(holds::sweep(&pool, POLICY).await.unwrap().timed_out, 0);
    // DAF Phase 9: the operator is told, once.
    let told: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts
          WHERE kind = 'needs_attention' AND details->>'reason' = 'hold_timeout'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(told, 1);
}
