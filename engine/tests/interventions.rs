//! Phase 8: one-time-code and CAPTCHA challenges — waiting, answering, resuming, expiry.
//!
//! As in `lifecycle.rs`, worker messages are handed to the handlers directly, so every case
//! is deterministic and needs no broker. Deadlines are moved with SQL instead of sleeping.

mod common;

use axum::{Router, http::Method};
use common::{admin, call, get, track, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        interventions::{self, ResponseRequest, ResponseResolved},
        reaper::reap_expired,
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
/// A 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn master() -> MasterKey {
    MasterKey::from_hex(&"7c".repeat(32), 1).unwrap()
}

fn state(pool: &PgPool) -> AppState {
    AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master()))
}

fn app(pool: &PgPool) -> Router {
    api::router(state(pool))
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

fn challenge(job_id: Uuid, execution_id: Uuid, extra: Value) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!("otp");
    payload["prompt"] = json!("Enter the 6-digit code sent to your phone.");
    payload["session_ref"] = json!(Uuid::now_v7());
    payload["response_format"] = json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    for (key, value) in extra.as_object().unwrap() {
        payload[key] = value.clone();
    }
    envelope("job.intervention_required", payload)
}

fn delivered(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["outcome"] = json!("SUCCESS");
    payload["raw_response"] = json!({ "content_type": "application/json", "body": {} });
    payload["events"] = json!([{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                                 "occurred_at": "2026-11-24T09:45:00Z" }]);
    payload["metrics"] = json!({ "duration_ms": 200 });
    envelope("job.result", payload)
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

async fn text(pool: &PgPool, sql: &'static str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .fetch_one(pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn job_status(pool: &PgPool) -> String {
    text(pool, "SELECT status::text FROM tracking_jobs").await
}

/// An organization user's tracking request whose job stopped at a challenge, and an admin.
/// Returns (admin key, job id, intervention id).
async fn waiting_job(pool: &PgPool, extra: Value) -> (String, Uuid, String) {
    let (_, admin_key, job_id, id) = waiting_job_with_owner(pool, extra).await;
    (admin_key, job_id, id)
}

/// Like [`waiting_job`], and also the key of the organization user who asked for the lookup:
/// (owner key, admin key, job id, intervention id).
async fn waiting_job_with_owner(pool: &PgPool, extra: Value) -> (String, String, Uuid, String) {
    let (_, key) = user(pool, "owner@example.com").await;
    let (_, admin_key) = admin(pool, "admin@example.com").await;
    let reply = track(&app(pool), &key, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &started(job_id, execution)).await,
        Handled::Processed
    );
    assert_eq!(
        handle(pool, &challenge(job_id, execution, extra)).await,
        Handled::Processed
    );
    let list = get(&app(pool), "/v1/interventions", &admin_key).await;
    let id = list.body["items"][0]["id"]
        .as_str()
        .expect("one open challenge")
        .to_string();
    (key, admin_key, job_id, id)
}

async fn answer(pool: &PgPool, key: &str, id: &str, response: &str) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(key),
        Some(json!({ "response": response })),
    )
    .await
}

async fn worker(pool: &PgPool, adapter: &str) -> worker_tokens::WorkerIdentity {
    let token = worker_tokens::issue(pool, adapter, Some("test"))
        .await
        .unwrap()
        .unwrap();
    worker_tokens::authenticate(pool, &token)
        .await
        .unwrap()
        .unwrap()
}

/// The session reference stored with a challenge (what `job.resume` carries to the worker).
async fn session_of(pool: &PgPool, id: &str) -> Uuid {
    sqlx::query_scalar("SELECT session_ref FROM human_interventions WHERE id = $1")
        .bind(Uuid::parse_str(id).unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A worker of `adapter` asks for the answer, naming the session it holds.
async fn fetch_with_session(
    pool: &PgPool,
    adapter: &str,
    job_id: Uuid,
    id: &str,
    session_ref: Uuid,
) -> Result<String, &'static str> {
    let request = ResponseRequest {
        intervention_id: Uuid::parse_str(id).unwrap(),
        session_ref,
        job_id,
        attempt: 1,
        execution_id: None,
    };
    match interventions::resolve_response(pool, &master(), &worker(pool, adapter).await, request)
        .await
        .unwrap()
    {
        ResponseResolved::Response(interventions::Answer::Text(answer)) => Ok(answer),
        ResponseResolved::Response(other) => panic!("a text answer was expected, not {other:?}"),
        ResponseResolved::Denied(reason) => Err(reason),
    }
}

/// The honest worker: it names the session the challenge was raised with.
async fn fetch_answer(pool: &PgPool, adapter: &str, job_id: Uuid, id: &str) -> Option<String> {
    let session_ref = session_of(pool, id).await;
    fetch_with_session(pool, adapter, job_id, id, session_ref)
        .await
        .ok()
}

// ----------------------------------------------------------------------------- waiting

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_challenge_parks_the_job_and_only_platform_admins_see_one_on_the_platforms_login(
    pool: PgPool,
) {
    let (owner, key, _, id) = waiting_job_with_owner(&pool, json!({})).await;

    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
    assert_eq!(
        text(
            &pool,
            "SELECT disposition::text FROM adapter_execution_logs"
        )
        .await,
        "suspended"
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM tracking_jobs WHERE execution_deadline_at IS NULL AND intervention_deadline_at > clock_timestamp()").await, 1);
    // The attempt is still open: nothing was retried or closed.
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM job_attempts WHERE closed_at IS NULL"
        )
        .await,
        1
    );

    let one = get(&app(&pool), &format!("/v1/interventions/{id}"), &key).await;
    assert_eq!(one.status, 200);
    assert_eq!(one.body["kind"], "otp");
    assert_eq!(one.body["status"], "pending");
    assert_eq!(one.body["tracking_number"], "DUMMY-OK-1");
    assert_eq!(one.body["image"], Value::Null);
    // Nothing internal leaks into the view.
    for hidden in ["session_ref", "job_id", "execution_id", "assigned_user_id"] {
        assert!(one.body.get(hidden).is_none(), "{hidden} is exposed");
    }

    // The lookup used the platform's login (the organization has none of its own), so its
    // challenge is the platform admins' and, being a one-time code, the requester's too
    // (2026-12-09); no other user sees it (Review_1 part 2: an organization answers
    // challenges on its own login only; see phase2_people.rs and phase9_people.rs).
    let own = get(&app(&pool), "/v1/interventions", &owner).await;
    assert_eq!(own.body["items"].as_array().unwrap().len(), 1);
    let (_, stranger) = user_of(&pool, "stranger@example.com", "Other organization").await;
    let list = get(&app(&pool), "/v1/interventions", &stranger).await;
    assert_eq!(list.status, 200);
    assert_eq!(list.body["items"], json!([]));
    let one = get(&app(&pool), &format!("/v1/interventions/{id}"), &stranger).await;
    assert_eq!(one.status, 404);
    assert_eq!(answer(&pool, &stranger, &id, ANSWER).await.status, 404);
    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
    assert_eq!(
        get(&app(&pool), "/v1/interventions", "no-key").await.status,
        401
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_captcha_challenge_carries_its_picture(pool: PgPool) {
    let extra = json!({ "kind": "captcha", "image": { "content_type": "image/png", "data": PNG } });
    let (key, _, id) = waiting_job(&pool, extra).await;
    assert_eq!(job_status(&pool).await, "WAITING_FOR_CAPTCHA");
    let one = get(&app(&pool), &format!("/v1/interventions/{id}"), &key).await;
    assert_eq!(one.body["has_image"], true);
    assert_eq!(
        one.body["image"],
        json!({ "content_type": "image/png", "data": PNG })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_wait_is_never_longer_than_the_provider_allows(pool: PgPool) {
    exec(&pool, "UPDATE providers SET intervention_ttl_s = 60").await;
    waiting_job(&pool, json!({ "expires_in_s": 3000 })).await;
    let wait: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM intervention_deadline_at - clock_timestamp())::float8 FROM tracking_jobs",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((50.0..=60.0).contains(&wait), "{wait}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repeated_or_late_challenge_changes_nothing(pool: PgPool) {
    let (_, job_id, _) = waiting_job(&pool, json!({})).await;
    let execution: Uuid = sqlx::query_scalar("SELECT execution_id FROM adapter_execution_logs")
        .fetch_one(&pool)
        .await
        .unwrap();
    // The same execution reports again (a re-published message with a new message ID).
    assert_eq!(
        handle(&pool, &challenge(job_id, execution, json!({}))).await,
        Handled::Processed
    );
    // Another execution of the same attempt asks while the job is already waiting.
    assert_eq!(
        handle(&pool, &challenge(job_id, Uuid::now_v7(), json!({}))).await,
        Handled::Processed
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM human_interventions").await,
        1
    );
    assert_eq!(
        scalar(&pool, "SELECT challenge_count::bigint FROM tracking_jobs").await,
        1
    );
    assert_eq!(
        text(&pool, "SELECT string_agg(disposition::text, ',' ORDER BY disposition::text) FROM adapter_execution_logs").await,
        "stale,suspended"
    );
    // A challenge for an attempt that does not exist is refused outright.
    let mut unknown: Value =
        serde_json::from_slice(&challenge(job_id, Uuid::now_v7(), json!({}))).unwrap();
    unknown["payload"]["attempt"] = json!(7);
    assert!(matches!(
        handle(&pool, unknown.to_string().as_bytes()).await,
        Handled::Rejected(_)
    ));
}

// ----------------------------------------------------------------------------- answering

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_requeues_the_job_and_only_its_worker_can_fetch_it(pool: PgPool) {
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    let reply = answer(&pool, &key, &id, &format!("  {ANSWER} ")).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);

    assert_eq!(job_status(&pool).await, "QUEUED");
    assert_eq!(
        scalar(&pool, "SELECT attempt::bigint FROM tracking_jobs").await,
        1
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM tracking_jobs WHERE queue_deadline_at > clock_timestamp() AND intervention_deadline_at IS NULL").await, 1);

    // job.resume names the intervention and the session; the answer is not in it.
    let message: Value =
        sqlx::query_scalar("SELECT payload FROM outbox_messages WHERE message_type = 'job.resume'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        text(
            &pool,
            "SELECT routing_key FROM outbox_messages WHERE message_type = 'job.resume'"
        )
        .await,
        "job.resume.v1.dummy"
    );
    assert_eq!(message["payload"]["intervention_id"], id.as_str());
    assert_eq!(message["payload"]["attempt"], 1);
    assert!(message["payload"]["session_ref"].is_string());
    // No label was given: the params are the lookup's, which a person asked for (2026-12-10:
    // an adapter may ask them for more, such as the details behind a mobile number).
    assert_eq!(
        message["payload"]["params"],
        json!({ "person_waiting": true })
    );
    let track: Value =
        sqlx::query_scalar("SELECT payload FROM outbox_messages WHERE message_type = 'job.track'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        track["payload"]["params"],
        json!({ "person_waiting": true })
    );
    assert!(!message.to_string().contains(ANSWER));
    courier_engine::messaging::contracts::parse_job_track(message.to_string().as_bytes()).unwrap();

    // Nowhere in the database in readable form.
    let dump = text(
        &pool,
        "SELECT row_to_json(i)::text FROM human_interventions i",
    )
    .await;
    assert!(!dump.contains(ANSWER));
    assert_eq!(scalar(&pool, "SELECT count(*) FROM human_interventions WHERE status = 'answered' AND ciphertext IS NOT NULL").await, 1);

    // The view shows the state but never the answer; a second answer is refused.
    let one = get(&app(&pool), &format!("/v1/interventions/{id}"), &key).await;
    assert_eq!(one.body["status"], "answered");
    assert!(!one.body.to_string().contains(ANSWER));
    assert_eq!(answer(&pool, &key, &id, "111111").await.status, 409);
    assert_eq!(
        get(&app(&pool), "/v1/interventions", &key).await.body["items"],
        json!([])
    );

    // Another adapter may not fetch it; the job's own adapter may, once (DAF M3: a second
    // hand-out could submit the answer twice).
    assert_eq!(fetch_answer(&pool, "demosite", job_id, &id).await, None);
    assert_eq!(
        fetch_answer(&pool, "dummy", job_id, &id).await.as_deref(),
        Some(ANSWER)
    );
    let session_ref = session_of(&pool, &id).await;
    assert_eq!(
        fetch_with_session(&pool, "dummy", job_id, &id, session_ref).await,
        Err("answer_already_handed_out")
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM audit_log WHERE action = 'intervention.resolve' AND outcome = 'allowed'").await, 1);
    assert_eq!(
        text(&pool, "SELECT string_agg(reason, ',' ORDER BY reason) FROM audit_log WHERE action = 'intervention.resolve' AND outcome = 'denied'").await,
        "answer_already_handed_out,job_belongs_to_another_adapter"
    );
    assert!(
        !text(
            &pool,
            "SELECT string_agg(row_to_json(a)::text, ' ') FROM audit_log a"
        )
        .await
        .contains(ANSWER)
    );
}

/// The answer is bound to the session its challenge was raised with: the right worker, the
/// right job and the right attempt are not enough without the right session.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_is_handed_out_only_for_the_session_of_its_challenge(pool: PgPool) {
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    answer(&pool, &key, &id, ANSWER).await;
    let own = session_of(&pool, &id).await;

    // Any other session reference is refused, whoever asks, and the refusal is recorded.
    let stranger = Uuid::now_v7();
    assert_eq!(
        fetch_with_session(&pool, "dummy", job_id, &id, stranger).await,
        Err("session_mismatch")
    );
    assert_eq!(
        text(
            &pool,
            "SELECT reason FROM audit_log WHERE action = 'intervention.resolve' AND outcome = 'denied'"
        )
        .await,
        "session_mismatch"
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM audit_log WHERE action = 'intervention.resolve' AND outcome = 'allowed'").await, 0);
    // Nothing changed: the answer is still stored, the job still waits for its worker.
    assert_eq!(job_status(&pool).await, "QUEUED");
    assert_eq!(scalar(&pool, "SELECT count(*) FROM human_interventions WHERE status = 'answered' AND ciphertext IS NOT NULL").await, 1);

    // The challenge's own session still works afterwards.
    assert_eq!(
        fetch_with_session(&pool, "dummy", job_id, &id, own).await,
        Ok(ANSWER.to_string())
    );
    // The other checks come first: a foreign adapter learns nothing about sessions.
    assert_eq!(
        fetch_with_session(&pool, "demosite", job_id, &id, own).await,
        Err("job_belongs_to_another_adapter")
    );
    // Neither the answer nor anything secret is in the audit trail.
    assert!(
        !text(
            &pool,
            "SELECT string_agg(row_to_json(a)::text, ' ') FROM audit_log a"
        )
        .await
        .contains(ANSWER)
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_internal_api_hands_out_the_answer_only_with_a_worker_token(pool: PgPool) {
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    answer(&pool, &key, &id, ANSWER).await;
    let internal = api::internal::router(state(&pool));
    let token = worker_tokens::issue(&pool, "dummy", Some("test"))
        .await
        .unwrap()
        .unwrap();
    let session_ref = session_of(&pool, &id).await;
    let body = json!({ "intervention_id": id, "session_ref": session_ref, "job_id": job_id, "attempt": 1 });
    let path = "/internal/v1/interventions/resolve";

    let ok = call(
        &internal,
        Method::POST,
        path,
        Some(&token),
        Some(body.clone()),
    )
    .await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, json!({ "response": ANSWER }));
    assert_eq!(ok.headers["cache-control"], "no-store");

    assert_eq!(
        call(
            &internal,
            Method::POST,
            path,
            Some(&key),
            Some(body.clone())
        )
        .await
        .status,
        401
    );
    let wrong_attempt = json!({ "intervention_id": id, "session_ref": session_ref, "job_id": job_id, "attempt": 2 });
    let denied = call(
        &internal,
        Method::POST,
        path,
        Some(&token),
        Some(wrong_attempt),
    )
    .await;
    assert_eq!(denied.status, 403);
    assert_eq!(denied.body["error"]["code"], "resolve_denied");
    // Another session than the challenge's own: the same refusal, and nothing of the answer.
    let other_session = json!({ "intervention_id": id, "session_ref": Uuid::now_v7(), "job_id": job_id, "attempt": 1 });
    let denied = call(
        &internal,
        Method::POST,
        path,
        Some(&token),
        Some(other_session),
    )
    .await;
    assert_eq!(denied.status, 403);
    assert_eq!(denied.body["error"]["code"], "resolve_denied");
    assert!(!denied.body.to_string().contains(ANSWER));
    // A request that does not name its session at all is not a valid request.
    let unnamed = json!({ "intervention_id": id, "job_id": job_id, "attempt": 1 });
    let refused = call(&internal, Method::POST, path, Some(&token), Some(unnamed)).await;
    assert!(
        refused.status.is_client_error(),
        "status {}",
        refused.status
    );
    assert!(!refused.body.to_string().contains(ANSWER));
    // The public API has no such route.
    assert_eq!(
        call(&app(&pool), Method::POST, path, Some(&key), Some(body))
            .await
            .status,
        404
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_lookup_completes_after_the_answer_and_the_answer_is_deleted(pool: PgPool) {
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    answer(&pool, &key, &id, ANSWER).await;
    let resumed = Uuid::now_v7();
    handle(&pool, &started(job_id, resumed)).await;
    assert_eq!(job_status(&pool).await, "PROCESSING");
    assert_eq!(
        fetch_answer(&pool, "dummy", job_id, &id).await.as_deref(),
        Some(ANSWER)
    );
    handle(&pool, &delivered(job_id, resumed)).await;

    assert_eq!(job_status(&pool).await, "COMPLETED");
    assert_eq!(
        text(&pool, "SELECT current_status::text FROM shipments").await,
        "DELIVERED"
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM job_attempts").await, 1);
    assert_eq!(
        scalar(&pool, "SELECT execution_count::bigint FROM job_attempts").await,
        2
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM human_interventions WHERE status = 'completed' AND ciphertext IS NULL AND wrapped_key IS NULL").await,
        1
    );
    assert_eq!(fetch_answer(&pool, "dummy", job_id, &id).await, None);
    assert_eq!(answer(&pool, &key, &id, ANSWER).await.status, 409);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_that_cannot_be_right_is_refused_without_bothering_the_provider(pool: PgPool) {
    let (key, _, id) = waiting_job(&pool, json!({})).await;
    for wrong in ["12345", "1234567", "12a456", "", "      "] {
        let reply = answer(&pool, &key, &id, wrong).await;
        assert_eq!(reply.status, 422, "{wrong:?}");
        assert_eq!(reply.body["error"]["details"]["field"], "response");
    }
    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM outbox_messages WHERE message_type = 'job.resume'"
        )
        .await,
        0
    );
    // After five of those the challenge stops accepting answers, even a well-formed one.
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 410);
    assert_eq!(reply.body["error"]["code"], "too_many_invalid_answers");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn answering_needs_the_master_key(pool: PgPool) {
    let (key, _, id) = waiting_job(&pool, json!({})).await;
    let reply = call(
        &common::app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&key),
        Some(json!({ "response": ANSWER })),
    )
    .await;
    assert_eq!(reply.status, 503);
    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
}

// ----------------------------------------------------------------------------- wrong answers, limits

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_answer_leads_to_a_new_challenge_until_the_limit(pool: PgPool) {
    let (key, job_id, mut id) = waiting_job(&pool, json!({})).await;
    // Provider default: three challenges per job.
    for round in 2..=3 {
        assert_eq!(answer(&pool, &key, &id, "000000").await.status, 202);
        let execution = Uuid::now_v7();
        handle(&pool, &started(job_id, execution)).await;
        handle(
            &pool,
            &challenge(
                job_id,
                execution,
                json!({ "prompt": "That code was not accepted. Enter the new code." }),
            ),
        )
        .await;
        assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
        let list = get(&app(&pool), "/v1/interventions", &key).await;
        assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
        let next = list.body["items"][0]["id"].as_str().unwrap().to_string();
        assert_ne!(next, id);
        id = next;
        assert_eq!(
            scalar(
                &pool,
                "SELECT max(sequence)::bigint FROM human_interventions"
            )
            .await,
            round
        );
    }
    assert_eq!(scalar(&pool, "SELECT count(*) FROM human_interventions WHERE status = 'rejected' AND ciphertext IS NULL").await, 2);

    assert_eq!(answer(&pool, &key, &id, "000000").await.status, 202);
    let execution = Uuid::now_v7();
    handle(&pool, &started(job_id, execution)).await;
    handle(&pool, &challenge(job_id, execution, json!({}))).await;

    assert_eq!(job_status(&pool).await, "FAILED");
    assert_eq!(
        text(&pool, "SELECT last_error_class::text FROM tracking_jobs").await,
        "CHALLENGE_LIMIT_EXCEEDED"
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM human_interventions WHERE status IN ('pending', 'answered')"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM human_interventions WHERE ciphertext IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        get(&app(&pool), "/v1/interventions", &key).await.body["items"],
        json!([])
    );
}

// ----------------------------------------------------------------------------- expiry

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unanswered_challenge_expires_the_job(pool: PgPool) {
    let (owner, key, _, id) = waiting_job_with_owner(&pool, json!({})).await;
    // Not yet due: the reaper leaves it alone.
    assert_eq!(reap_expired(&pool, 100, POLICY).await.unwrap(), 0);
    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");

    exec(
        &pool,
        "UPDATE human_interventions SET expires_at = clock_timestamp() - interval '1 second'",
    )
    .await;
    // Overdue but not yet reaped: already shown as expired and no longer answerable.
    assert_eq!(
        get(&app(&pool), &format!("/v1/interventions/{id}"), &key)
            .await
            .body["status"],
        "expired"
    );
    assert_eq!(answer(&pool, &key, &id, ANSWER).await.status, 410);

    exec(&pool, "UPDATE tracking_jobs SET intervention_deadline_at = clock_timestamp() - interval '1 second'").await;
    assert_eq!(reap_expired(&pool, 100, POLICY).await.unwrap(), 1);
    assert_eq!(reap_expired(&pool, 100, POLICY).await.unwrap(), 0);

    assert_eq!(job_status(&pool).await, "EXPIRED");
    assert_eq!(
        text(&pool, "SELECT last_error_class::text FROM tracking_jobs").await,
        "INTERVENTION_EXPIRED"
    );
    assert_eq!(text(&pool, "SELECT error_class::text || '/' || closed_by::text FROM job_attempts WHERE closed_at IS NOT NULL").await, "INTERVENTION_EXPIRED/reaper");
    assert_eq!(
        text(&pool, "SELECT status FROM human_interventions").await,
        "expired"
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM outbox_messages WHERE message_type = 'job.resume'"
        )
        .await,
        0
    );
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 410);
    assert_eq!(reply.body["error"]["code"], "intervention_expired");

    // The shipment is free again: a refresh starts a new job.
    let request: String = text(&pool, "SELECT id::text FROM tracking_requests").await;
    let refresh = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{request}/refresh"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(refresh.status, 202, "{:?}", refresh.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_resume_nobody_picks_up_is_closed_by_the_queue_deadline_and_its_answer_deleted(
    pool: PgPool,
) {
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    answer(&pool, &key, &id, ANSWER).await;
    exec(
        &pool,
        "UPDATE tracking_jobs SET queue_deadline_at = clock_timestamp() - interval '1 second'",
    )
    .await;
    assert_eq!(reap_expired(&pool, 100, POLICY).await.unwrap(), 1);
    assert_eq!(job_status(&pool).await, "RETRYING");
    assert_eq!(
        text(&pool, "SELECT last_error_class::text FROM tracking_jobs").await,
        "QUEUE_WAIT_EXCEEDED"
    );
    assert_eq!(scalar(&pool, "SELECT count(*) FROM human_interventions WHERE status = 'closed' AND ciphertext IS NULL").await, 1);
    assert_eq!(fetch_answer(&pool, "dummy", job_id, &id).await, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_admin_sees_and_answers_every_organizations_challenges(pool: PgPool) {
    let (_, admin_key, _, first) = waiting_job_with_owner(&pool, json!({})).await;
    // A second organization's lookup stops at a challenge too.
    let (_, other) = user_of(&pool, "buyer@example.com", "Second organization").await;
    let reply = track(&app(&pool), &other, "DUMMY-OK-2").await;
    let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    handle(&pool, &started(job, execution)).await;
    handle(&pool, &challenge(job, execution, json!({}))).await;

    // One queue for the admin, oldest first, both organizations in it.
    let list = get(&app(&pool), "/v1/interventions", &admin_key).await;
    let numbers: Vec<&str> = list.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["tracking_number"].as_str().unwrap())
        .collect();
    assert_eq!(numbers, ["DUMMY-OK-1", "DUMMY-OK-2"]);
    assert_eq!(list.body["items"][0]["id"], first.as_str());

    // A demoted admin loses the view; the role decides, not the person.
    let (second_admin_id, second_admin) = admin(&pool, "second-admin@example.com").await;
    assert_eq!(
        get(&app(&pool), "/v1/interventions", &second_admin)
            .await
            .status,
        200
    );
    let org = common::organization(&pool, "Test organization").await;
    assert!(
        db::api_keys::set_membership(
            &pool,
            "second-admin@example.com",
            db::api_keys::Membership::Organization(org)
        )
        .await
        .unwrap()
    );
    // Now an organization user: the platform's challenges are no longer theirs to see.
    let demoted = get(&app(&pool), "/v1/interventions", &second_admin).await;
    assert_eq!(demoted.status, 200);
    assert_eq!(demoted.body["items"], json!([]));

    // The admin answers; who did is recorded, and one answer is all a challenge takes.
    assert_eq!(answer(&pool, &admin_key, &first, ANSWER).await.status, 202);
    let by: Uuid = sqlx::query_scalar(
        "SELECT answered_by FROM human_interventions WHERE answered_by IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let admin_id: Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'admin@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(by, admin_id);
    assert_ne!(by, second_admin_id);
    assert_eq!(answer(&pool, &admin_key, &first, ANSWER).await.status, 409);
    let left = get(&app(&pool), "/v1/interventions", &admin_key).await;
    assert_eq!(left.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(left.body["items"][0]["tracking_number"], "DUMMY-OK-2");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_for_a_courier_switched_off_or_a_refused_login_starts_no_resume(pool: PgPool) {
    // Bug fixes 2, item 2: a resume gets the checks a new lookup gets.
    let (key, _, id) = waiting_job(&pool, json!({})).await;
    exec(
        &pool,
        "UPDATE providers SET enabled = false WHERE code = 'dummy'",
    )
    .await;
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "lookup_cannot_continue");

    exec(
        &pool,
        "UPDATE providers SET enabled = true WHERE code = 'dummy'",
    )
    .await;
    let store = courier_engine::services::credentials::PgSecretStore::new(master());
    courier_engine::services::credentials::set_credential(
        &pool,
        &store,
        "dummy",
        "t",
        json!({ "password": "pw" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    exec(
        &pool,
        "UPDATE providers SET requires_credential = true WHERE code = 'dummy'",
    )
    .await;
    exec(&pool, "UPDATE provider_credentials SET refused_at = now()").await;
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);

    assert_eq!(job_status(&pool).await, "WAITING_FOR_OTP");
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM outbox_messages WHERE message_type = 'job.resume'"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM human_interventions WHERE ciphertext IS NOT NULL"
        )
        .await,
        0,
        "the answer is not stored"
    );

    // Bug fixes 3c: the same checks as a retry. A login revoked meanwhile, so none is left …
    exec(
        &pool,
        "UPDATE provider_credentials SET refused_at = NULL, revoked_at = now()",
    )
    .await;
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no credential"),
        "{:?}",
        reply.body
    );
    // Once a login is stored again, the same answer goes through (a revoked one is erased and
    // cannot come back, DAF Phase 18).
    courier_engine::services::credentials::set_credential(
        &pool,
        &store,
        "dummy",
        "t",
        json!({ "password": "pw2" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(answer(&pool, &key, &id, ANSWER).await.status, 202);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn open_challenges_come_a_page_at_a_time(pool: PgPool) {
    // Bug fixes 4c4 (L2): every open challenge came in one answer.
    let (_, key) = user(&pool, "owner@example.com").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    for i in 1..=3 {
        let reply = track(&app(&pool), &key, &format!("DUMMY-OK-{i}")).await;
        let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
        let execution = Uuid::now_v7();
        assert_eq!(
            handle(&pool, &started(job_id, execution)).await,
            Handled::Processed
        );
        assert_eq!(
            handle(&pool, &challenge(job_id, execution, json!({}))).await,
            Handled::Processed
        );
    }
    let all = get(&app(&pool), "/v1/interventions", &admin_key).await;
    let all: Vec<Value> = all.body["items"].as_array().unwrap().clone();
    assert_eq!(all.len(), 3);
    let first = get(&app(&pool), "/v1/interventions?limit=2", &admin_key).await;
    assert_eq!(first.body["items"].as_array().unwrap()[..], all[..2]);
    let cursor = first.body["next_cursor"].as_str().unwrap();
    let second = get(
        &app(&pool),
        &format!("/v1/interventions?limit=2&cursor={cursor}"),
        &admin_key,
    )
    .await;
    assert_eq!(second.body["items"].as_array().unwrap()[..], all[2..]);
    assert_eq!(second.body["next_cursor"], Value::Null);
    assert_eq!(
        get(&app(&pool), "/v1/interventions?limit=0", &admin_key)
            .await
            .status,
        422
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_resume_after_an_answer_waits_for_the_couriers_next_free_slot(pool: PgPool) {
    // Bug fixes 4c3: the resume asks the courier like any lookup; it was sent at once, past
    // the courier's rate limit.
    let (key, _, id) = waiting_job(&pool, json!({})).await;
    exec(
        &pool,
        "UPDATE providers SET min_dispatch_interval_ms = 60000,
                              next_dispatch_at = now() + interval '30 seconds'",
    )
    .await;
    assert_eq!(answer(&pool, &key, &id, ANSWER).await.status, 202);
    let (wait, deadline_after_slot): (f64, bool) = sqlx::query_as(
        "SELECT extract(epoch FROM o.available_at - now())::float8,
                j.queue_deadline_at >= o.available_at
           FROM outbox_messages o, tracking_jobs j
          WHERE o.payload->>'type' = 'job.resume'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((29.0..=31.0).contains(&wait), "{wait}");
    assert!(
        deadline_after_slot,
        "waiting for the slot is not waiting for a worker"
    );
    let next: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM next_dispatch_at - now())::float8 FROM providers WHERE code = 'dummy'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((89.0..=91.0).contains(&next), "the slot is taken: {next}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_during_a_repair_holds_the_lookup_for_it_instead_of_losing_it(pool: PgPool) {
    // Bug fixes 4c3: the answer was refused and the lookup expired with its challenge (ten
    // minutes; a repair takes far longer), so it was lost. Now the one-time code is not spent
    // on the adapter being replaced, and the lookup waits for the repair like a retry.
    let (key, job_id, id) = waiting_job(&pool, json!({})).await;
    exec(&pool, "UPDATE tracking_jobs SET max_attempts = attempt").await;
    exec(&pool, "UPDATE providers SET max_challenges = 1").await;
    exec(
        &pool,
        "INSERT INTO repair_tasks (id, kind, adapter_key, status) VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending')",
    )
    .await;
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "lookup_held_for_repair");
    assert_eq!(
        text(&pool, "SELECT challenge_count::text FROM tracking_jobs").await,
        "0",
        "the challenge is given back too: the retry may raise one"
    );
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("starts again by itself"),
        "{:?}",
        reply.body
    );
    assert_eq!(job_status(&pool).await, "RETRYING");
    assert_eq!(
        text(&pool, "SELECT status FROM human_interventions").await,
        "closed",
        "the challenge is over and its answer is not kept"
    );
    assert_eq!(
        text(
            &pool,
            "SELECT closed_by::text FROM job_attempts WHERE closed_at IS NOT NULL"
        )
        .await,
        "engine"
    );
    let resumes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox_messages WHERE payload->>'type' = 'job.resume'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(resumes, 0, "nothing is sent to the adapter being replaced");
    // The answer is refused again: the challenge is closed.
    assert_ne!(answer(&pool, &key, &id, ANSWER).await.status, 202);

    // Held while the repair lasts …
    courier_engine::services::retry_scheduler::open_due_attempts(&pool, 10)
        .await
        .unwrap();
    assert_eq!(job_status(&pool).await, "RETRYING");
    // … and looked up afresh once it has ended, although that was the job's last try.
    exec(&pool, "DELETE FROM repair_tasks").await;
    exec(&pool, "UPDATE tracking_jobs SET next_attempt_at = now()").await;
    assert_eq!(
        courier_engine::services::retry_scheduler::open_due_attempts(&pool, 10)
            .await
            .unwrap(),
        1
    );
    assert_eq!(job_status(&pool).await, "QUEUED");
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM tracking_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempt, 2);
}

/// Review of Phase 7.3: a job resumed after a challenge carries the label the lookup started
/// with ("LR"), so an adapter that picks its form by it does not fall back to another one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_resume_carries_the_label_the_lookup_was_started_with(pool: PgPool) {
    let (key, _job_id, id) = waiting_job(&pool, json!({})).await;
    sqlx::query("UPDATE shipments SET number_type = 'LR'")
        .execute(&pool)
        .await
        .unwrap();
    let reply = answer(&pool, &key, &id, ANSWER).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    let message: Value =
        sqlx::query_scalar("SELECT payload FROM outbox_messages WHERE message_type = 'job.resume'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        message["payload"]["params"],
        json!({ "number_type": "LR", "person_waiting": true })
    );
}

/// The message of the requester's own request, as they see it.
async fn owner_message(pool: &PgPool, owner: &str) -> (String, String) {
    let list = get(&app(pool), "/v1/tracking-requests", owner).await;
    let item = &list.body["items"][0];
    (
        item["stage"].as_str().unwrap().to_string(),
        item["message"].as_str().unwrap().to_string(),
    )
}

/// Phase 10, B3/B4: the requester is told to answer only a challenge they can answer, and
/// what is asked for is said by its kind. A code on the platform's own login is theirs to type
/// since 2026-12-09; a CAPTCHA they may no longer answer (after a wrong one) is the staff's,
/// said plainly, and it never appears in their list.
#[sqlx::test(migrator = "MIGRATOR")]
async fn the_requester_is_told_to_answer_only_what_they_can_see(pool: PgPool) {
    let (owner, ..) = waiting_job_with_owner(&pool, json!({})).await;
    let (stage, message) = owner_message(&pool, &owner).await;
    assert_eq!(stage, "needs_person");
    assert_eq!(
        message,
        "Dummy Courier asks for a one-time code sent to you."
    );
    let list = get(&app(&pool), "/v1/interventions", &owner).await;
    assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
    // Taken from the requester (as after a wrong answer): the staff's.
    exec(&pool, "UPDATE human_interventions SET requester_id = NULL").await;
    let (stage, message) = owner_message(&pool, &owner).await;
    assert_eq!(stage, "needs_person");
    assert!(
        message.contains("a one-time code that the service's staff must answer now"),
        "{message}"
    );
    assert!(
        !message.contains("on the service's own account"),
        "{message}"
    );
    assert!(!message.contains("courier challenges"), "{message}");
    let list = get(&app(&pool), "/v1/interventions", &owner).await;
    assert_eq!(list.body["items"], json!([]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_public_captcha_tells_its_requester_to_answer_it(pool: PgPool) {
    let extra = json!({ "kind": "captcha", "image": { "content_type": "image/png", "data": PNG } });
    let (owner, ..) = waiting_job_with_owner(&pool, extra).await;
    let (stage, message) = owner_message(&pool, &owner).await;
    assert_eq!(stage, "needs_person");
    assert!(message.contains("asks for a picture check"), "{message}");
    // The command is never in the sentence (2026-12-09): it is in `next`.
    assert!(!message.contains("courier "), "{message}");
    let list = get(&app(&pool), "/v1/interventions", &owner).await;
    assert_eq!(list.body["items"].as_array().unwrap().len(), 1);
}

/// 2026-12-09: an expired challenge waits for nobody: the request no longer says a person is
/// needed, and none is listed for it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_expired_challenge_no_longer_makes_the_request_wait_for_a_person(pool: PgPool) {
    let extra = json!({ "kind": "captcha", "image": { "content_type": "image/png", "data": PNG } });
    let (owner, ..) = waiting_job_with_owner(&pool, extra).await;
    let (stage, _) = owner_message(&pool, &owner).await;
    assert_eq!(stage, "needs_person");
    sqlx::query(
        "UPDATE human_interventions
            SET created_at = clock_timestamp() - interval '20 minutes',
                expires_at = clock_timestamp() - interval '1 minute'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (stage, message) = owner_message(&pool, &owner).await;
    assert_ne!(stage, "needs_person", "{message}");
    let list = get(&app(&pool), "/v1/tracking-requests", &owner).await;
    let id = list.body["items"][0]["id"].as_str().unwrap().to_string();
    assert!(list.body["items"][0].get("next").is_none());
    let waiting = get(
        &app(&pool),
        &format!("/v1/tracking-requests/{id}/challenges"),
        &owner,
    )
    .await;
    assert_eq!(waiting.body["items"], json!([]));
}

/// 2026-12-09: a platform admin answers every challenge, so reads every request too: the
/// request, its challenges and history, and every user's list (to find an id by its start).
/// An organization's admin of another organization still gets 404; a plain user cannot list
/// everyone's.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_platform_admin_reads_any_request_and_its_challenges(pool: PgPool) {
    let extra = json!({ "kind": "captcha", "image": { "content_type": "image/png", "data": PNG } });
    let (owner, admin_key, ..) = waiting_job_with_owner(&pool, extra).await;
    let app = app(&pool);
    let mine = get(&app, "/v1/tracking-requests", &owner).await;
    let id = mine.body["items"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        mine.body["items"][0]["next"],
        format!("courier answer {id}"),
        "the requester answers a public picture check"
    );
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &admin_key).await;
    assert_eq!(shown.status, 200, "{:?}", shown.body);
    assert_eq!(shown.body["requested_by"], "owner@example.com");
    assert_eq!(shown.body["stage"], "needs_person");
    let waiting = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &admin_key,
    )
    .await;
    assert_eq!(waiting.status, 200, "{:?}", waiting.body);
    assert_eq!(waiting.body["items"].as_array().unwrap().len(), 1);
    // The admin has no request of their own on it; the owner's view names theirs.
    assert_eq!(waiting.body["items"][0]["request_id"], Value::Null);
    let theirs = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &owner,
    )
    .await;
    assert_eq!(theirs.body["items"][0]["request_id"], id.as_str());
    let events = get(
        &app,
        &format!("/v1/tracking-requests/{id}/events"),
        &admin_key,
    )
    .await;
    assert_eq!(events.status, 200, "{:?}", events.body);
    let all = get(&app, "/v1/tracking-requests?scope=all", &admin_key).await;
    assert_eq!(all.status, 200, "{:?}", all.body);
    assert_eq!(all.body["items"][0]["id"], id.as_str());
    assert_eq!(all.body["items"][0]["requested_by"], "owner@example.com");
    // Nobody else widens their view.
    let refused = get(&app, "/v1/tracking-requests?scope=all", &owner).await;
    assert_eq!(refused.status, 403, "{:?}", refused.body);
    let (_, other_admin) = common::org_admin_of(&pool, "oa@other.example.com", "Other").await;
    let hidden = get(&app, &format!("/v1/tracking-requests/{id}"), &other_admin).await;
    assert_eq!(hidden.status, 404);
    let hidden = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &other_admin,
    )
    .await;
    assert_eq!(hidden.status, 404);
}
