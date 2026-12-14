//! DAF v3 Phase 3 (M6, M7): the kill switch at entry, launch and the irreversible stage; a
//! webhook delivery whose outcome was never recorded is not sent again; the cleanup result and
//! the sanitised network journal in a result; the progress text and the exception class a job
//! shows.

mod common;

use std::sync::{Arc, Mutex};

use axum::{Router, http::Method};
use common::{admin, call, complete_all_jobs, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    messaging::relay::{OutboxMessage, Publish, relay_once},
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        interventions::{self, ResponseRequest, ResponseResolved},
        polling::poll_due,
        webhooks::{self, DeliverySettings, Outgoing, PlatformWebhook},
        worker_tokens,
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
const ANSWER: &str = "424242";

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

fn challenge(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!("otp");
    payload["prompt"] = json!("Enter the 6-digit code sent to your phone.");
    payload["session_ref"] = json!(Uuid::now_v7());
    payload["response_format"] = json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    envelope("job.intervention_required", payload)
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

/// The open challenge's id.
async fn open_challenge(pool: &PgPool, key: &str) -> String {
    let list = get(&app(pool), "/v1/interventions", key).await;
    list.body["items"][0]["id"]
        .as_str()
        .expect("one open challenge")
        .to_string()
}

async fn answer(pool: &PgPool, key: &str, id: &str) {
    let reply = call(
        &app(pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(key),
        Some(json!({ "response": ANSWER })),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
}

/// The job's worker asks for the answer to `id`.
/// `execution`: the execution asking, as a worker says it.
async fn fetch(
    pool: &PgPool,
    job_id: Uuid,
    id: &str,
    execution: Option<Uuid>,
) -> Result<(), &'static str> {
    let intervention_id = Uuid::parse_str(id).unwrap();
    let session_ref: Uuid =
        sqlx::query_scalar("SELECT session_ref FROM human_interventions WHERE id = $1")
            .bind(intervention_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let token = worker_tokens::issue(pool, "dummy", Some("test"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(pool, &token)
        .await
        .unwrap()
        .unwrap();
    let request = ResponseRequest {
        intervention_id,
        session_ref,
        job_id,
        attempt: 1,
        execution_id: execution,
    };
    match interventions::resolve_response(pool, &master(), &worker, request)
        .await
        .unwrap()
    {
        ResponseResolved::Response(_) => Ok(()),
        ResponseResolved::Denied(reason) => Err(reason),
    }
}

// ----------------------------------------------------------------------------- kill switch

async fn pause(pool: &PgPool, key: &str, scope: &str) -> common::Reply {
    call(
        &app(pool),
        Method::PUT,
        &format!("/v1/kill-switch/{scope}"),
        Some(key),
        Some(json!({ "reason": "maintenance at the courier" })),
    )
    .await
}

async fn unpause(pool: &PgPool, key: &str, scope: &str) -> common::Reply {
    call(
        &app(pool),
        Method::DELETE,
        &format!("/v1/kill-switch/{scope}"),
        Some(key),
        None,
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_a_platform_admin_sets_the_kill_switch_and_each_change_is_audited(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    assert_eq!(pause(&pool, &key, "all").await.status, 403);
    assert_eq!(get(&app(&pool), "/v1/kill-switch", &key).await.status, 403);
    assert_eq!(unpause(&pool, &key, "all").await.status, 403);
    assert_eq!(pause(&pool, &admin_key, "nosuchcourier").await.status, 404);
    let blank = call(
        &app(&pool),
        Method::PUT,
        "/v1/kill-switch/all",
        Some(&admin_key),
        Some(json!({ "reason": "  " })),
    )
    .await;
    assert_eq!(blank.status, 422, "{:?}", blank.body);

    assert_eq!(pause(&pool, &admin_key, "dummy").await.status, 200);
    let listed = get(&app(&pool), "/v1/kill-switch", &admin_key).await;
    assert_eq!(listed.body["items"][0]["scope"], "dummy");
    assert_eq!(unpause(&pool, &admin_key, "dummy").await.status, 204);
    assert_eq!(unpause(&pool, &admin_key, "dummy").await.status, 404);
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE 'kill_switch.%' ORDER BY occurred_at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audited, ["kill_switch.set", "kill_switch.clear"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_kill_switch_refuses_new_lookups_and_refreshes(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    let first = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert_eq!(first.status, 201, "{:?}", first.body);
    complete_all_jobs(&pool).await;

    for scope in ["all", "dummy"] {
        assert_eq!(pause(&pool, &admin_key, scope).await.status, 200);
        let refused = track(&app(&pool), &key, "DUMMY-OK-2").await;
        assert_eq!(refused.status, 503, "{scope}: {:?}", refused.body);
        assert_eq!(refused.body["error"]["code"], "paused");
        let refresh = call(
            &app(&pool),
            Method::POST,
            &format!("/v1/tracking-requests/{}/refresh", first.id()),
            Some(&key),
            None,
        )
        .await;
        assert_eq!(refresh.status, 503, "{scope}: {:?}", refresh.body);
        assert_eq!(unpause(&pool, &admin_key, scope).await.status, 204);
    }
    // Another courier's switch stops nothing here.
    sqlx::query("INSERT INTO daf_kill_switch (scope, reason) VALUES ('othercourier', 'x')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(track(&app(&pool), &key, "DUMMY-OK-2").await.status, 201);
}

/// Stands in for RabbitMQ: records the types published.
#[derive(Clone, Default)]
struct Broker {
    published: Arc<Mutex<Vec<String>>>,
}

impl Publish for Broker {
    async fn publish(&self, message: &OutboxMessage) -> Result<(), String> {
        self.published
            .lock()
            .unwrap()
            .push(message.message_type.clone());
        Ok(())
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_paused_courier_launches_nothing_until_cleared(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    assert_eq!(track(&app(&pool), &key, "DUMMY-OK-1").await.status, 201);
    assert_eq!(pause(&pool, &admin_key, "dummy").await.status, 200);

    let broker = Broker::default();
    relay_once(&pool, &broker, 10).await.unwrap();
    assert!(
        broker.published.lock().unwrap().is_empty(),
        "held while paused"
    );

    // Polling makes no job for a paused courier either.
    complete_all_jobs(&pool).await;
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(poll_due(&pool, 10).await.unwrap().started, 0);

    assert_eq!(unpause(&pool, &admin_key, "dummy").await.status, 204);
    relay_once(&pool, &broker, 10).await.unwrap();
    assert_eq!(*broker.published.lock().unwrap(), ["job.track"]);
    assert_eq!(poll_due(&pool, 10).await.unwrap().started, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_answer_is_handed_to_the_courier_while_paused(pool: PgPool) {
    let (key, job_id, execution) = running_job(&pool).await;
    handle(&pool, &challenge(job_id, execution)).await;
    let id = open_challenge(&pool, &key).await;
    answer(&pool, &key, &id).await;
    let resumed = Uuid::now_v7();
    handle(&pool, &started(job_id, resumed)).await;

    assert_eq!(pause(&pool, &key, "all").await.status, 200);
    assert_eq!(
        fetch(&pool, job_id, &id, Some(resumed)).await,
        Err("kill_switch")
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_submission_journal").await,
        0,
        "nothing journalled: the courier never saw the answer"
    );
    // 09 §13: the run the switch stopped ends `disabled`; clearing the switch revives nothing.
    let (state, class): (String, String) =
        sqlx::query_as("SELECT run_state, last_error_class::text FROM tracking_jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((state.as_str(), class.as_str()), ("disabled", "DISABLED"));
    assert_eq!(unpause(&pool, &key, "all").await.status, 204);
    assert_eq!(
        fetch(&pool, job_id, &id, Some(resumed)).await,
        Err("attempt_not_in_flight")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_older_than_its_max_age_is_never_handed_out(pool: PgPool) {
    // 04 §2.2, 05 L5: the age is checked right before the answer is used (maxAgeMs, 1 h).
    let (key, job_id, execution) = running_job(&pool).await;
    handle(&pool, &challenge(job_id, execution)).await;
    let id = open_challenge(&pool, &key).await;
    answer(&pool, &key, &id).await;
    let resumed = Uuid::now_v7();
    handle(&pool, &started(job_id, resumed)).await;
    sqlx::query("UPDATE human_interventions SET answered_at = now() - interval '61 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        fetch(&pool, job_id, &id, Some(resumed)).await,
        Err("answer_too_old")
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_submission_journal").await,
        0,
        "nothing journalled: the courier never saw the answer"
    );
    // The lookup ends as an expired answer; the person looks again.
    assert_eq!(
        text(
            &pool,
            "SELECT status::text || ' ' || last_error_class::text FROM tracking_jobs"
        )
        .await,
        "FAILED INTERVENTION_EXPIRED"
    );
}

// ----------------------------------------------------------------------------- webhooks

struct Recorder {
    calls: Mutex<usize>,
}

impl webhooks::Sender for Recorder {
    async fn send(&self, _: &Outgoing) -> Result<u16, String> {
        *self.calls.lock().unwrap() += 1;
        Ok(204)
    }
}

fn settings() -> DeliverySettings {
    DeliverySettings {
        platform: Some(PlatformWebhook {
            url: webhooks::check_url("https://platform-hooks.example.com/in").unwrap(),
            secret: "p".repeat(40),
        }),
        public_url: None,
    }
}

async fn deliver(pool: &PgPool) -> usize {
    let sender = Recorder {
        calls: Mutex::new(0),
    };
    webhooks::deliver_due(pool, Some(&master()), &settings(), &sender)
        .await
        .unwrap();
    sender.calls.into_inner().unwrap()
}

async fn notice(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO webhook_deliveries (id, event, provider_id, reason, notice_key)
         SELECT $1, 'courier.live', id, 'live', 'test:' || $1::text FROM providers WHERE code = 'dummy'",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_webhook_sent_without_a_recorded_outcome_is_not_sent_again(pool: PgPool) {
    let id = notice(&pool).await;
    // An Engine claimed it, sent it and stopped before it wrote the outcome.
    sqlx::query(
        "UPDATE webhook_deliveries SET attempts = 1, sending_since = now() - interval '2 minutes',
                next_attempt_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(deliver(&pool).await, 0, "never sent twice");
    let (status, error): (String, String) =
        sqlx::query_as("SELECT status, last_error FROM webhook_deliveries WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "uncertain");
    assert_eq!(error, webhooks::UNCERTAIN);
    assert_eq!(deliver(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_webhook_sent_with_its_receipt_has_no_claim_left(pool: PgPool) {
    let id = notice(&pool).await;
    assert_eq!(deliver(&pool).await, 1);
    let (status, claimed): (String, bool) = sqlx::query_as(
        "SELECT status, sending_since IS NOT NULL FROM webhook_deliveries WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), claimed), ("sent", false));
}

// ----------------------------------------------------------------------------- the result

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_carries_its_cleanup_and_a_sanitised_journal(pool: PgPool) {
    let (_, job_id, execution) = running_job(&pool).await;
    let body = json!({ "outcome": "FAILURE",
        "error": { "class": "HTTP_5XX", "message": "simulated", "retryable": false,
                   "retry_after_ms": null },
        "metrics": { "duration_ms": 10, "cleanup": "logout_verified",
                     "network": [{ "method": "GET", "url": "https://courier.example/track/:x",
                                   "status": 502 }] } });
    assert_eq!(
        handle(&pool, &result(job_id, execution, body)).await,
        Handled::Processed
    );
    let stored = text(
        &pool,
        "SELECT metrics::text FROM adapter_execution_logs WHERE metrics ? 'cleanup'",
    )
    .await;
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["cleanup"], "logout_verified");
    assert_eq!(stored["network"][0]["status"], 502);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_with_a_bad_cleanup_or_journal_is_refused(pool: PgPool) {
    let (_, job_id, _) = running_job(&pool).await;
    let bad = [
        json!({ "cleanup": "signed_out" }),
        json!({ "network": [{ "method": "GET", "url": "https://c.example/t?n=123" }] }),
        json!({ "network": [{ "method": "GET", "url": "https://c.example/t#x" }] }),
        json!({ "network": [{ "method": "GET", "url": "ftp://c.example/t" }] }),
        json!({ "network": [{ "method": "GET", "url": "https://c.example/t",
                              "headers": { "cookie": "s" } }] }),
        json!({ "network": [{ "method": "TRACE", "url": "https://c.example/t" }] }),
        json!({ "network": [{ "method": "GET", "url": "https://c.example/t", "status": 42 }] }),
        json!({ "network": vec![json!({ "method": "GET", "url": "https://c.example/" }); 51] }),
    ];
    for metrics in bad {
        let body = json!({ "outcome": "FAILURE",
            "error": { "class": "HTTP_5XX", "message": "x", "retryable": false,
                       "retry_after_ms": null },
            "metrics": metrics });
        let handled = handle(&pool, &result(job_id, Uuid::now_v7(), body)).await;
        assert!(
            matches!(handled, Handled::Rejected(_)),
            "{metrics}: {handled:?}"
        );
    }
}

// ----------------------------------------------------------------------------- what a job shows

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_shows_its_progress_and_the_class_of_its_error(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert_eq!(reply.body["latest_job"]["progress"], "Waiting for a worker");
    assert_eq!(reply.body["latest_job"]["exception"], Value::Null);
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    handle(&pool, &started(job_id, execution)).await;
    handle(&pool, &failure(job_id, execution, "AUTH_INVALID", false)).await;

    let shown = get(
        &app(&pool),
        &format!("/v1/tracking-requests/{}", reply.id()),
        &key,
    )
    .await;
    let job = &shown.body["latest_job"];
    assert_eq!(job["exception"]["class"], "EXTERNAL_REJECTION", "{job}");
    assert_eq!(job["exception"]["reason"], "credentials_rejected");
    let run_state = text(&pool, "SELECT run_state FROM tracking_jobs").await;
    let manifest = courier_engine::task::courier::load().unwrap();
    assert_eq!(
        job["progress"],
        courier_engine::task::taxonomy::progress(manifest, &run_state)
    );
    let jobs = get(
        &app(&pool),
        &format!("/v1/tracking-requests/{}/jobs", reply.id()),
        &key,
    )
    .await;
    assert_eq!(jobs.body["items"][0]["exception"], job["exception"]);
    assert_eq!(jobs.body["items"][0]["progress"], job["progress"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_rejected_otp_is_not_rejected_credentials(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    handle(&pool, &started(job_id, execution)).await;
    handle(&pool, &challenge(job_id, execution)).await;
    sqlx::query(
        "UPDATE tracking_jobs SET last_error_class = 'CHALLENGE_LIMIT_EXCEEDED' WHERE id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .unwrap();
    let shown = get(
        &app(&pool),
        &format!("/v1/tracking-requests/{}", reply.id()),
        &key,
    )
    .await;
    assert_eq!(
        shown.body["latest_job"]["exception"],
        json!({ "class": "EXTERNAL_REJECTION", "reason": "otp_rejected" }),
        "{}",
        shown.body
    );
}
