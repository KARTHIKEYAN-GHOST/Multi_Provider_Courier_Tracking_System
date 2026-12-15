//! DAF v3 Phase 8: the task manifest decides retries (its queue stage's `retryOn` and
//! `maxAttempts`, 09 §3.5), and a handoff the agent may only inspect waits for a person
//! (`waiting_user`, 02 §7: no follow-up, no escalation).

mod common;

use axum::Router;
use common::{admin, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    domain::ErrorClass,
    services::{
        close_attempt::{self, ClosedBy, Closure, RetryPolicy},
        events::{Handled, Sender, handle_event},
        handoffs,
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

fn app(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()))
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

fn failure(job_id: Uuid, execution_id: Uuid, class: &str, retryable: bool) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["outcome"] = json!("FAILURE");
    payload["error"] = json!({"class": class, "message": "simulated", "retryable": retryable,
                              "retry_after_ms": null});
    envelope("job.result", payload)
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

/// A running lookup of the dummy courier (started by a worker): (user key, job, execution).
async fn running_job(pool: &PgPool, key: &str, number: &str) -> (Uuid, Uuid) {
    let reply = track(&app(pool), key, number).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &envelope("job.started", identity(job_id, execution))).await,
        Handled::Processed
    );
    (job_id, execution)
}

async fn status(pool: &PgPool, job_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status::text FROM tracking_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_a_class_the_manifest_lists_is_retried(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    // A refused login says "retryable", but the manifest's retryOn does not list it.
    let (job, execution) = running_job(&pool, &key, "DUMMY-OK-1").await;
    assert_eq!(
        handle(&pool, &failure(job, execution, "AUTH_INVALID", true)).await,
        Handled::Processed
    );
    assert_eq!(status(&pool, job).await, "FAILED");
    // A timeout it lists is retried.
    let (job, execution) = running_job(&pool, &key, "DUMMY-OK-2").await;
    assert_eq!(
        handle(&pool, &failure(job, execution, "NETWORK_TIMEOUT", true)).await,
        Handled::Processed
    );
    assert_eq!(status(&pool, job).await, "RETRYING");
    // A listed class the worker calls not retryable is not retried either.
    let (job, execution) = running_job(&pool, &key, "DUMMY-OK-3").await;
    assert_eq!(
        handle(&pool, &failure(job, execution, "HTTP_5XX", false)).await,
        Handled::Processed
    );
    assert_eq!(status(&pool, job).await, "FAILED");
    assert_eq!(
        close_attempt::manifest_retry(Some(ErrorClass::NetworkTimeout)),
        (true, 5)
    );
    assert!(!close_attempt::manifest_retry(Some(ErrorClass::AuthInvalid)).0);
    assert!(!close_attempt::manifest_retry(None).0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_retry_past_the_manifests_most_attempts(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    for (attempt, expected) in [(4, "RETRYING"), (5, "FAILED")] {
        let (job, _) = running_job(&pool, &key, &format!("DUMMY-OK-{attempt}0")).await;
        // The courier allows 9 attempts; the manifest at most 5.
        sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tracking_jobs SET attempt = $2, max_attempts = 9 WHERE id = $1")
            .bind(job)
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let closure = Closure::Failed {
            class: ErrorClass::NetworkTimeout,
            message: "simulated",
            retryable: true,
            retry_after_ms: None,
            closed_by: ClosedBy::Reaper,
            execution_id: None,
        };
        let closed = close_attempt::close_attempt(&mut conn, job, attempt, &closure, POLICY)
            .await
            .unwrap();
        assert!(closed.is_some());
        assert_eq!(status(&pool, job).await, expected, "attempt {attempt}");
    }
}

/// A lookup stopped with `code`, handed to the agent; the repairs it opened are removed.
async fn stopped(pool: &PgPool, key: &str, number: &str, code: &str) -> Uuid {
    let (job, execution) = running_job(pool, key, number).await;
    assert_eq!(
        handle(pool, &failure(job, execution, "PARSE_ERROR", false)).await,
        Handled::Processed
    );
    sqlx::query("DELETE FROM repair_tasks")
        .execute(pool)
        .await
        .unwrap();
    if code != "PARSE_ERROR" {
        sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tracking_jobs SET last_error_class = $2::error_class WHERE id = $1")
            .bind(job)
            .bind(code)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
            .execute(pool)
            .await
            .unwrap();
    }
    job
}

async fn events_of(pool: &PgPool, job: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event || COALESCE(':' || followup_count::text, '') || COALESCE(':' || disposition, '')
           FROM daf_handoffs WHERE job_id = $1 ORDER BY at, id",
    )
    .bind(job)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_handoff_the_agent_may_only_inspect_waits_for_a_person(pool: PgPool) {
    let (_, key) = user(&pool, "owner@example.com").await;
    let (_, admin_key) = admin(&pool, "admin@example.com").await;
    let ambiguous = stopped(&pool, &key, "DUMMY-OK-1", "AMBIGUOUS_LOOKUP").await;
    let defect = stopped(&pool, &key, "DUMMY-OK-2", "PARSE_ERROR").await;
    let pass = handoffs::monitor_once(&pool, 0).await.unwrap();
    assert_eq!(pass.waiting_user, 1);
    for _ in 0..5 {
        handoffs::monitor_once(&pool, 0).await.unwrap();
    }
    // No follow-up wakes the agent for it, and the owner is not told.
    assert_eq!(
        events_of(&pool, ambiguous).await,
        ["enqueued", "wake_requested", "disposition:waiting_user"]
    );
    // A lookup the agent may finish is followed up and escalated as before.
    assert_eq!(
        events_of(&pool, defect).await,
        [
            "enqueued",
            "wake_requested",
            "followup:1",
            "followup:2",
            "escalated"
        ]
    );
    let listed = get(&app(&pool), "/v1/handoffs", &admin_key).await;
    let items = listed.body["items"].as_array().unwrap().clone();
    let state_of = |job: Uuid| {
        items
            .iter()
            .find(|i| i["job_id"] == json!(job))
            .map(|i| i["state"].as_str().unwrap_or("").to_string())
    };
    assert_eq!(
        state_of(ambiguous).as_deref(),
        Some("waiting_user"),
        "{items:?}"
    );
    assert_eq!(
        text(
            &pool,
            "SELECT required_action FROM daf_handoffs WHERE disposition = 'waiting_user'"
        )
        .await,
        "the person looks the shipment up again"
    );
    // The monitor writes no other disposition (the database refuses it).
    let refused = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by, disposition)
         SELECT gen_random_uuid(), job_id, handoff_key, 'disposition', 'monitor', 'delivered'
           FROM daf_handoffs WHERE event = 'enqueued' LIMIT 1",
    )
    .execute(&pool)
    .await;
    assert!(refused.is_err());
    // Nor any other event as the agent.
    let refused = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         SELECT gen_random_uuid(), job_id, handoff_key, 'superseded', 'agent'
           FROM daf_handoffs WHERE event = 'enqueued' LIMIT 1",
    )
    .execute(&pool)
    .await;
    assert!(refused.is_err());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_closed_for_a_refused_login_keeps_its_given_back_try(pool: PgPool) {
    // Bug fixes 4c1: the Engine closes the lookups that would use a login the courier refused
    // (AUTH_INVALID, not in retryOn) and gives one try back; neither the list nor the cap of 5
    // takes that retry away.
    let (_, key) = user(&pool, "owner@example.com").await;
    let (job, _) = running_job(&pool, &key, "DUMMY-OK-77").await;
    sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tracking_jobs SET attempt = 5, max_attempts = 6 WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let closure = Closure::Failed {
        class: ErrorClass::AuthInvalid,
        message: "the courier refused the login",
        retryable: true,
        retry_after_ms: None,
        closed_by: ClosedBy::Engine,
        execution_id: None,
    };
    assert!(
        close_attempt::close_attempt(&mut conn, job, 5, &closure, POLICY)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(status(&pool, job).await, "RETRYING");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_retry_code_that_ran_out_goes_to_the_agent(pool: PgPool) {
    // 09 §8: auto_retry only while the retry is allowed, otherwise downgraded to the agent.
    let (_, key) = user(&pool, "owner@example.com").await;
    // A program defect (INTERNAL, class PROGRAM_DEFECT) the worker says is not retryable.
    let (defect, execution) = running_job(&pool, &key, "DUMMY-OK-1").await;
    assert_eq!(
        handle(&pool, &failure(defect, execution, "INTERNAL", false)).await,
        Handled::Processed
    );
    // A network timeout (class EXTERNAL_ERROR) on its last attempt.
    let (network, execution) = running_job(&pool, &key, "DUMMY-OK-2").await;
    sqlx::query("ALTER TABLE tracking_jobs DISABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tracking_jobs SET max_attempts = 1 WHERE id = $1")
        .bind(network)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE tracking_jobs ENABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        handle(&pool, &failure(network, execution, "NETWORK_TIMEOUT", true)).await,
        Handled::Processed
    );
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    for job in [defect, network] {
        assert_eq!(
            text(
                &pool,
                &format!("SELECT run_state FROM tracking_jobs WHERE id = '{job}'")
            )
            .await,
            "agent_review_required"
        );
    }
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let caps = |job: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Vec<String>>(
                "SELECT capabilities FROM daf_handoffs WHERE job_id = $1 AND event = 'enqueued'",
            )
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    // Inspect only, both: woken once, then waiting for a person, never escalated (many such
    // closures are the Engine's own: a courier switched off, the kill switch).
    for job in [defect, network] {
        assert_eq!(caps(job).await, ["inspect"]);
        assert_eq!(
            events_of(&pool, job).await,
            ["enqueued", "wake_requested", "disposition:waiting_user"]
        );
    }

    // Its run summary says the agent has it (reducer 1.1.0 on), and re-derives byte for byte.
    assert!(
        courier_engine::observe::monitor::summarize(&pool, defect)
            .await
            .unwrap()
    );
    let summary: String = sqlx::query_scalar("SELECT summary FROM run_summaries WHERE run_id = $1")
        .bind(defect)
        .fetch_one(&pool)
        .await
        .unwrap();
    let summary: Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(summary["agentTouched"], true);
    assert_eq!(
        summary["handoffKeys"],
        json!([format!("{defect}:1:lookup")])
    );
    assert_eq!(summary["derivedBy"]["version"], "1.2.0");
    let report = courier_engine::observe::verify::verify(&pool)
        .await
        .unwrap();
    assert!(report.summary_mismatches.is_empty(), "{report:?}");
}
