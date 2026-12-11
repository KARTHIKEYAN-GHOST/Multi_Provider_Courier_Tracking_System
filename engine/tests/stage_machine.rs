//! DAF v3 Phase 2 (M2, M3): the stage machine in the database and the submission journal.
//!
//! The run state a job row records, the transitions the trigger refuses, the receipt a
//! completed job needs, and the journal: an answer is handed out once, a lookup that used
//! one is never retried, and one whose answer had no observed reply ends AMBIGUOUS_LOOKUP.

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
        interventions::{self, ResponseRequest, ResponseResolved},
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

fn delivered(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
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

/// (status, run_state, last_error_class) of the only job.
async fn job(pool: &PgPool) -> (String, String, String) {
    sqlx::query_as(
        "SELECT status::text, run_state, COALESCE(last_error_class::text, '') FROM tracking_jobs",
    )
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

/// A running lookup stopped at a challenge, which a person answered and whose answer the
/// worker of a resumed execution fetched. Returns (admin key, job id, resumed execution).
async fn answered_and_fetched(pool: &PgPool) -> (String, Uuid, Uuid) {
    let (key, job_id, execution) = running_job(pool).await;
    handle(pool, &challenge(job_id, execution)).await;
    let id = open_challenge(pool, &key).await;
    answer(pool, &key, &id).await;
    let resumed = Uuid::now_v7();
    handle(pool, &started(job_id, resumed)).await;
    fetch(pool, job_id, &id, Some(resumed)).await.unwrap();
    (key, job_id, resumed)
}

// ----------------------------------------------------------------------------- the table

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_migrations_rows_are_the_generated_table(pool: PgPool) {
    // Sorted here, by bytes as the generator sorts: the database's collation may not be.
    let mut rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT from_state, to_state, guard FROM daf_run_transitions
          WHERE task_id = 'courier-tracking'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    rows.sort();
    assert_eq!(
        rows,
        courier_engine::task::courier::db_transitions().unwrap(),
        "the manifest's table changed: write a migration that updates daf_run_transitions"
    );
    let mut routes: Vec<(String, String)> = sqlx::query_as(
        "SELECT code, disposition FROM daf_routes WHERE task_id = 'courier-tracking'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    routes.sort();
    let mut generated = courier_engine::task::courier::db_routes().unwrap();
    generated.sort();
    assert_eq!(routes, generated);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_run_state_follows_the_lookup(pool: PgPool) {
    let (key, job_id, execution) = running_job(&pool).await;
    assert_eq!(job(&pool).await.1, "running:lookup");
    handle(&pool, &challenge(job_id, execution)).await;
    assert_eq!(job(&pool).await.1, "waiting_input:lookup");
    let id = open_challenge(&pool, &key).await;
    answer(&pool, &key, &id).await;
    // Queued again, but the lookup goes on with the answer.
    assert_eq!(
        job(&pool).await,
        ("QUEUED".into(), "running:lookup".into(), "".into())
    );
    let resumed = Uuid::now_v7();
    handle(&pool, &started(job_id, resumed)).await;
    fetch(&pool, job_id, &id, Some(resumed)).await.unwrap();
    handle(&pool, &delivered(job_id, resumed)).await;
    assert_eq!(job(&pool).await.0, "COMPLETED");
    assert_eq!(job(&pool).await.1, "complete");
    assert_eq!(
        text(&pool, "SELECT string_agg(phase || ':' || COALESCE(evidence, ''), ',' ORDER BY id) FROM daf_submission_journal").await,
        "intent:,completed:result_reported"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_transition_the_table_does_not_have_is_refused(pool: PgPool) {
    let (_, job_id, execution) = running_job(&pool).await;
    handle(&pool, &delivered(job_id, execution)).await;
    assert_eq!(job(&pool).await.1, "complete");
    // Out of a terminal state.
    let error = sqlx::query("UPDATE tracking_jobs SET status = 'QUEUED'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid transition complete -> running:queue"),
        "{error}"
    );
    // The state cannot be written by hand: with the status unchanged it stays.
    sqlx::query("UPDATE tracking_jobs SET run_state = 'created'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(job(&pool).await.1, "complete");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_is_completed_only_with_a_receipt(pool: PgPool) {
    running_job(&pool).await;
    let error = sqlx::query(
        "UPDATE tracking_jobs SET status = 'COMPLETED', outcome = 'SUCCESS',
                                completed_at = clock_timestamp()",
    )
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("without a receipt"), "{error}");
    assert_eq!(job(&pool).await.0, "PROCESSING");
}

// ----------------------------------------------------------------------------- the journal

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_is_handed_out_once(pool: PgPool) {
    let (key, job_id, execution) = running_job(&pool).await;
    handle(&pool, &challenge(job_id, execution)).await;
    let id = open_challenge(&pool, &key).await;
    answer(&pool, &key, &id).await;
    handle(&pool, &started(job_id, Uuid::now_v7())).await;
    assert_eq!(fetch(&pool, job_id, &id, None).await, Ok(()));
    // A redelivered job.resume, or a second copy of the worker.
    assert_eq!(
        fetch(&pool, job_id, &id, None).await,
        Err("answer_already_handed_out")
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_submission_journal WHERE phase = 'intent'"
        )
        .await,
        1
    );
    // Append-only, and a completion needs its intent.
    let error = sqlx::query("UPDATE daf_submission_journal SET evidence = 'x'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("append-only"), "{error}");
    let error = sqlx::query(
        "INSERT INTO daf_submission_journal (run_id, attempt, stage, idempotency_key, phase, evidence)
         SELECT id, 1, 'lookup', 'other', 'completed', 'result_reported' FROM tracking_jobs",
    )
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("needs its intent"), "{error}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_without_an_observed_reply_ends_the_lookup_as_ambiguous(pool: PgPool) {
    let (_, job_id, resumed) = answered_and_fetched(&pool).await;
    // A retryable failure that says nothing of what the courier did with the answer.
    handle(&pool, &failure(job_id, resumed, "NETWORK_TIMEOUT", true)).await;
    let (status, run_state, class) = job(&pool).await;
    assert_eq!(
        (status.as_str(), class.as_str()),
        ("FAILED", "AMBIGUOUS_LOOKUP")
    );
    // AMBIGUOUS_* goes to the agent (the manifest's route).
    assert_eq!(run_state, "agent_review_required");
    assert!(
        text(&pool, "SELECT last_error_message FROM tracking_jobs")
            .await
            .contains("NETWORK_TIMEOUT: simulated")
    );
    assert_eq!(
        text(&pool, "SELECT error_class::text FROM job_attempts").await,
        "AMBIGUOUS_LOOKUP"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refusal_the_adapter_recognised_completes_the_answer_without_a_retry(pool: PgPool) {
    let (_, job_id, resumed) = answered_and_fetched(&pool).await;
    handle(&pool, &failure(job_id, resumed, "BLOCKED", true)).await;
    assert_eq!(
        job(&pool).await,
        (
            "FAILED".into(),
            "ended_external:BLOCKED".into(),
            "BLOCKED".into()
        )
    );
    assert_eq!(
        text(
            &pool,
            "SELECT evidence FROM daf_submission_journal WHERE phase = 'completed'"
        )
        .await,
        "negative_signature:blocked"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_challenge_completes_the_answer_and_the_lookup_is_not_retried(pool: PgPool) {
    let (key, job_id, resumed) = answered_and_fetched(&pool).await;
    handle(&pool, &challenge(job_id, resumed)).await;
    assert_eq!(
        text(
            &pool,
            "SELECT evidence FROM daf_submission_journal WHERE phase = 'completed'"
        )
        .await,
        "challenge_shown"
    );
    let id = open_challenge(&pool, &key).await;
    answer(&pool, &key, &id).await;
    let again = Uuid::now_v7();
    handle(&pool, &started(job_id, again)).await;
    // The worker fails before it asks for the second answer: nothing is ambiguous, but the
    // lookup used a person's answer, so it is not retried (09 §3.5).
    handle(&pool, &failure(job_id, again, "NETWORK_TIMEOUT", true)).await;
    assert_eq!(
        job(&pool).await,
        (
            "FAILED".into(),
            "ended_external:NETWORK_TIMEOUT".into(),
            "NETWORK_TIMEOUT".into()
        )
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_without_an_answer_is_still_retried(pool: PgPool) {
    let (_, job_id, execution) = running_job(&pool).await;
    handle(&pool, &failure(job_id, execution, "NETWORK_TIMEOUT", true)).await;
    assert_eq!(
        job(&pool).await,
        (
            "RETRYING".into(),
            "running:queue".into(),
            "NETWORK_TIMEOUT".into()
        )
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_database_refuses_a_retry_after_an_answer(pool: PgPool) {
    answered_and_fetched(&pool).await;
    let error = sqlx::query("UPDATE tracking_jobs SET status = 'RETRYING'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("may not be retried"), "{error}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_copy_of_the_resume_that_was_refused_the_answer_does_not_end_the_lookup(pool: PgPool) {
    let (_, job_id, resumed) = answered_and_fetched(&pool).await;
    // RabbitMQ delivered job.resume twice: the copy was refused the answer and fails.
    let copy = Uuid::now_v7();
    handle(&pool, &started(job_id, copy)).await;
    handle(&pool, &failure(job_id, copy, "SESSION_LOST", true)).await;
    assert_eq!(job(&pool).await.0, "PROCESSING");
    // The execution holding the answer decides.
    handle(&pool, &delivered(job_id, resumed)).await;
    assert_eq!(job(&pool).await.1, "complete");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lost_worker_holding_the_answer_ends_the_lookup_as_ambiguous(pool: PgPool) {
    answered_and_fetched(&pool).await;
    sqlx::query("UPDATE tracking_jobs SET execution_deadline_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    courier_engine::services::reaper::reap_expired(&pool, 10, POLICY)
        .await
        .unwrap();
    assert_eq!(
        job(&pool).await,
        (
            "FAILED".into(),
            "agent_review_required".into(),
            "AMBIGUOUS_LOOKUP".into()
        )
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_journal_goes_only_with_its_job(pool: PgPool) {
    answered_and_fetched(&pool).await;
    for sql in [
        "DELETE FROM daf_submission_journal",
        "TRUNCATE daf_submission_journal",
    ] {
        let error = sqlx::query(sql).execute(&pool).await.unwrap_err();
        assert!(error.to_string().contains("append-only"), "{sql}: {error}");
    }
    sqlx::raw_sql("DELETE FROM tracking_jobs")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_submission_journal").await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_answer_during_a_repair_ends_a_lookup_that_already_used_one(pool: PgPool) {
    let (key, job_id, resumed) = answered_and_fetched(&pool).await;
    handle(&pool, &challenge(job_id, resumed)).await;
    let id = open_challenge(&pool, &key).await;
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status)
         VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&key),
        Some(json!({ "response": ANSWER })),
    )
    .await;
    // Not held for the repair: that would be a retry after an answer was used (09 §3.5).
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "lookup_cannot_continue");
    assert_eq!(
        job(&pool).await,
        (
            "FAILED".into(),
            "ended_external:INTERNAL".into(),
            "INTERNAL".into()
        )
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM human_interventions WHERE status IN ('pending', 'answered')"
        )
        .await,
        0
    );
}
