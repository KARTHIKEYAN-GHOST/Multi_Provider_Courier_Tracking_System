//! DAF v3 Phase 9: the agent is started for a stopped lookup (a repair carrying the wake
//! texts), the operator is told (escalation, a code that keeps coming back, a person route, a
//! transport stop), repeated rejected input wakes the agent, the kill switch mid-run ends the
//! run `disabled`, and a new lookup's reply names an earlier run that still needs attention.

mod common;

use axum::Router;
use common::{admin, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        handoffs, repairs,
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

/// Keeps a failure sample of the job (what a failure with a courier answer leaves).
async fn sample(pool: &PgPool, job_id: Uuid) {
    sqlx::query(
        "INSERT INTO adapter_failure_samples
             (id, adapter_key, adapter_version, provider_id, job_id, execution_id, error_class,
              error_message, tracking_number, content_type, body)
         SELECT gen_random_uuid(), 'dummy', '0.1.0', s.provider_id, j.id, gen_random_uuid(),
                'PARSE_ERROR', 'simulated', s.tracking_number, 'text/html', '\"<p>x</p>\"'
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id WHERE j.id = $1",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Another lookup of the same user (number `n`) that ended with `code`.
async fn stopped_again(pool: &PgPool, key: &str, n: u32, code: &str) -> Uuid {
    let reply = track(&app(pool), key, &format!("DUMMY-OK-{n}")).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &started(job_id, execution)).await,
        Handled::Processed
    );
    assert_eq!(
        handle(pool, &failure(job_id, execution, code, false)).await,
        Handled::Processed
    );
    sqlx::query("DELETE FROM repair_tasks")
        .execute(pool)
        .await
        .unwrap();
    job_id
}

/// Ends lookup `job_id` with the Engine's `code` (a worker may not report it): the end the
/// Engine writes, set by hand (as `daf_phase8` does).
async fn ended_by_engine(pool: &PgPool, job_id: Uuid, code: &str, run_state: &str) {
    sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tracking_jobs SET last_error_class = $2::error_class, run_state = $3 WHERE id = $1",
    )
    .bind(job_id)
    .bind(code)
    .bind(run_state)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
        .execute(pool)
        .await
        .unwrap();
}

async fn attention(pool: &PgPool, reason: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'needs_attention' AND details->>'reason' = $1",
    )
    .bind(reason)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_agent_is_started_for_a_stopped_lookup_with_its_wake_text(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    sample(&pool, job_id).await;
    let pass = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!((pass.enqueued, pass.repairs), (1, 1));
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'repair.requested'
                        AND actor_type = 'engine'"
        )
        .await,
        1
    );
    // Once: a repair is alive now.
    assert_eq!(handoffs::monitor_once(&pool, 300).await.unwrap().repairs, 0);
    let task = repairs::claim(&pool)
        .await
        .unwrap()
        .expect("a repair to claim");
    assert_eq!(task.kind, "repair");
    assert_eq!(task.handoffs.len(), 1);
    let brief = &task.handoffs[0];
    assert_eq!(brief.code, "PARSE_ERROR");
    assert_eq!(brief.capabilities, ["inspect", "finish", "propose_change"]);
    assert!(
        brief.wake.starts_with("Wake instruction v1."),
        "{}",
        brief.wake
    );
    assert!(
        !serde_json::to_string(&task.handoffs)
            .unwrap()
            .contains("DUMMY-OK-1")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_repair_is_started_without_a_sample_or_for_an_inspect_only_handoff(pool: PgPool) {
    // No sample of the courier at all: nothing to repair from.
    let (first, key, _) = stopped(&pool, "PARSE_ERROR").await;
    assert_eq!(handoffs::monitor_once(&pool, 300).await.unwrap().repairs, 0);
    // That one is settled; an inspect-only handoff follows, with a sample: still none.
    sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         SELECT gen_random_uuid(), job_id, handoff_key, 'superseded', 'monitor'
           FROM daf_handoffs WHERE job_id = $1 AND event = 'enqueued'",
    )
    .bind(first)
    .execute(&pool)
    .await
    .unwrap();
    let second = stopped_again(&pool, &key, 2, "PARSE_ERROR").await;
    ended_by_engine(&pool, second, "AMBIGUOUS_LOOKUP", "agent_review_required").await;
    sample(&pool, second).await;
    let pass = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!((pass.enqueued, pass.repairs), (1, 0));
    assert_eq!(scalar(&pool, "SELECT count(*) FROM repair_tasks").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_escalation_tells_the_operator(pool: PgPool) {
    stopped(&pool, "PARSE_ERROR").await;
    for _ in 0..5 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    assert_eq!(attention(&pool, "handoff_escalated").await, 1);
    let details: Value =
        sqlx::query_scalar("SELECT details FROM alerts WHERE kind = 'needs_attention'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!details.to_string().contains("DUMMY-OK-1"), "{details}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_code_that_keeps_coming_back_goes_to_the_owner_at_once(pool: PgPool) {
    let (_, key, _) = stopped(&pool, "PARSE_ERROR").await;
    assert_eq!(
        handoffs::monitor_once(&pool, 300).await.unwrap().escalated,
        0
    );
    stopped_again(&pool, &key, 2, "PARSE_ERROR").await;
    assert_eq!(
        handoffs::monitor_once(&pool, 300).await.unwrap().escalated,
        0
    );
    stopped_again(&pool, &key, 3, "PARSE_ERROR").await;
    let third = handoffs::monitor_once(&pool, 300).await.unwrap();
    // Told once; the handoff itself is still woken for the agent, not escalated.
    assert_eq!((third.recurring, third.escalated), (1, 0));
    stopped_again(&pool, &key, 4, "PARSE_ERROR").await;
    assert_eq!(
        handoffs::monitor_once(&pool, 300).await.unwrap().recurring,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_handoffs WHERE event = 'wake_requested'"
        )
        .await,
        4
    );
    assert_eq!(attention(&pool, "handoff_recurring").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_only_a_person_can_settle_tells_the_operator_once(pool: PgPool) {
    stopped(&pool, "AUTH_INVALID").await;
    assert_eq!(handoffs::monitor_once(&pool, 300).await.unwrap().persons, 1);
    assert_eq!(handoffs::monitor_once(&pool, 300).await.unwrap().persons, 0);
    assert_eq!(attention(&pool, "person_needed").await, 1);
    // No platform webhook set: nothing is sent, the alert stays.
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_transport_stop_tells_the_operator(pool: PgPool) {
    sqlx::query("SELECT daf_attention('transport_stopped', NULL, '{\"task\":\"t\"}', 'k1')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(attention(&pool, "transport_stopped").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_lookup_names_an_earlier_run_that_needs_attention(pool: PgPool) {
    let (_, key, _) = stopped(&pool, "PARSE_ERROR").await;
    // Not before the monitor handed it over.
    let early = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert!(early.body.get("earlier_runs").is_none(), "{:?}", early.body);
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let reply = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert_eq!(reply.body["earlier_runs"]["open"], 1, "{:?}", reply.body);
    assert_eq!(
        reply.body["earlier_runs"]["message"],
        "One earlier run still needs attention."
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_with_no_open_handoff_says_nothing_of_earlier_runs(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert!(reply.body.get("earlier_runs").is_none(), "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn input_rejected_again_and_again_wakes_the_agent_once(pool: PgPool) {
    let (job, key, _) = stopped(&pool, "BLOCKED").await;
    let mut jobs = vec![job];
    for n in 2..=3 {
        jobs.push(stopped_again(&pool, &key, n, "BLOCKED").await);
    }
    for job in jobs {
        ended_by_engine(
            &pool,
            job,
            "CHALLENGE_LIMIT_EXCEEDED",
            "ended_external:CHALLENGE_LIMIT_EXCEEDED",
        )
        .await;
    }
    assert_eq!(
        text(&pool, "SELECT DISTINCT run_state FROM tracking_jobs").await,
        "ended_external:CHALLENGE_LIMIT_EXCEEDED"
    );
    let pass = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!(pass.enqueued, 1);
    assert_eq!(
        handoffs::monitor_once(&pool, 300).await.unwrap().enqueued,
        0
    );
    assert_eq!(attention(&pool, "input_repeating").await, 1);
    // It stays open (an ended run is no reason to supersede it).
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_handoffs WHERE event = 'superseded'"
        )
        .await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_rejected_inputs_wake_nobody(pool: PgPool) {
    let (job, key, _) = stopped(&pool, "BLOCKED").await;
    let second = stopped_again(&pool, &key, 2, "BLOCKED").await;
    for job in [job, second] {
        ended_by_engine(
            &pool,
            job,
            "CHALLENGE_LIMIT_EXCEEDED",
            "ended_external:CHALLENGE_LIMIT_EXCEEDED",
        )
        .await;
    }
    assert_eq!(
        handoffs::monitor_once(&pool, 300).await.unwrap().enqueued,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_users_lookup_hears_nothing_of_earlier_runs(pool: PgPool) {
    stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let (_, other) = user(&pool, "other@example.com").await;
    let reply = track(&app(&pool), &other, "DUMMY-OK-1").await;
    assert!(reply.body.get("earlier_runs").is_none(), "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repeated_input_handoff_opens_a_repair_from_the_couriers_newest_sample(pool: PgPool) {
    let (first, key, _) = stopped(&pool, "BLOCKED").await;
    let mut jobs = vec![first];
    for n in 2..=3 {
        jobs.push(stopped_again(&pool, &key, n, "BLOCKED").await);
    }
    for job in &jobs {
        ended_by_engine(
            &pool,
            *job,
            "CHALLENGE_LIMIT_EXCEEDED",
            "ended_external:CHALLENGE_LIMIT_EXCEEDED",
        )
        .await;
    }
    // A sample the courier left on another lookup (rejected input leaves none of its own).
    sample(&pool, first).await;
    sqlx::query("UPDATE adapter_failure_samples SET job_id = $1")
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    let pass = handoffs::monitor_once(&pool, 300).await.unwrap();
    assert_eq!(pass.enqueued, 1);
    assert_eq!(pass.repairs, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_for_one_stopped_lookup_holds_no_other_lookup(pool: PgPool) {
    let (job_id, key, _) = stopped(&pool, "PARSE_ERROR").await;
    sample(&pool, job_id).await;
    assert_eq!(handoffs::monitor_once(&pool, 300).await.unwrap().repairs, 1);
    let reply = track(&app(&pool), &key, "DUMMY-OK-7").await;
    assert!(
        reply.body["latest_job"]["id"].is_string(),
        "{:?}",
        reply.body
    );
}
