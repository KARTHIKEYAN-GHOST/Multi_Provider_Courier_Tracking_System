//! Bug fixes 8c: a daily cap on the AI's tasks, and a record when a person is needed.

mod common;

use axum::http::Method;
use common::{app, call, track, user};
use courier_engine::state::AppState;
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        repairs::{self, NewProvider},
    },
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const PAGE: &str = "<html><body><div class='new'>layout changed</div></body></html>";

/// `count` tasks for new couriers, waiting for the AI.
async fn new_couriers(pool: &PgPool, count: usize) {
    for i in 0..count {
        let spec = NewProvider {
            code: format!("courier{i}"),
            name: format!("Courier {i}"),
            method: Some("api".into()),
            hosts: vec![format!("api.courier{i}.example")],
            needs_credential: false,
            notes: "GET /track?awb=<number> returns JSON".into(),
            sample: None,
            tracking_url: None,
            login: false,
            domain: None,
            verify_site: false,
            site_trusted: false,
            credential_mode: None,
            doc_hosts: Vec::new(),
            has_link: false,
            review_notes: None,
        };
        repairs::request_new_provider(pool, &spec).await.unwrap();
    }
}

/// `count` repairs of different adapters, waiting for the AI. Only repairs count toward
/// `AI_TASKS_PER_DAY` (review of Phase 4).
async fn repairs_waiting(pool: &PgPool, count: usize) {
    for i in 0..count {
        sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status)
             VALUES ($1, 'repair', $2, '0.1.0', 'pending')",
        )
        .bind(Uuid::now_v7())
        .bind(format!("broken{i}"))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn audited(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ai_gets_at_most_the_days_tasks_and_the_rest_wait(pool: PgPool) {
    repairs_waiting(&pool, 4).await;
    assert!(repairs::claim_limited(&pool, 2).await.unwrap().is_some());
    assert!(repairs::claim_limited(&pool, 2).await.unwrap().is_some());
    assert!(
        repairs::claim_limited(&pool, 2).await.unwrap().is_none(),
        "two a day"
    );
    assert!(repairs::claim_limited(&pool, 2).await.unwrap().is_none());
    assert_eq!(
        audited(&pool, "repair.cap_reached").await,
        1,
        "told once a day"
    );
    // A day later, the next one.
    sqlx::query("UPDATE repair_tasks SET claimed_at = claimed_at - interval '24 hours 1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(repairs::claim_limited(&pool, 2).await.unwrap().is_some());
    // 0 is no limit.
    assert!(repairs::claim_limited(&pool, 0).await.unwrap().is_some());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn new_couriers_are_never_held_back_by_the_days_task_count(pool: PgPool) {
    // The owner's decision (review of Phase 4): no daily limit on starting unknown couriers.
    // The day's one repair is used up, yet every new courier is handed out; the token caps
    // still bound them.
    repairs_waiting(&pool, 2).await;
    assert_eq!(
        repairs::claim_limited(&pool, 1)
            .await
            .unwrap()
            .unwrap()
            .kind,
        "repair"
    );
    new_couriers(&pool, 3).await;
    for _ in 0..3 {
        let task = repairs::claim_limited(&pool, 1)
            .await
            .unwrap()
            .expect("a new courier");
        assert_eq!(task.kind, "new_provider");
    }
    // The second repair waits for the next day.
    assert!(repairs::claim_limited(&pool, 1).await.unwrap().is_none());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_is_recorded_when_nothing_waits(pool: PgPool) {
    repairs_waiting(&pool, 1).await;
    assert!(repairs::claim_limited(&pool, 1).await.unwrap().is_some());
    assert!(repairs::claim_limited(&pool, 1).await.unwrap().is_none());
    assert_eq!(audited(&pool, "repair.cap_reached").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_claims_at_once_cannot_both_take_the_last_task_of_the_day(pool: PgPool) {
    repairs_waiting(&pool, 12).await;
    let claims: Vec<_> = (0..12)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move { repairs::claim_limited(&pool, 4).await.unwrap().is_some() })
        })
        .collect();
    let mut given = 0;
    for claim in claims {
        given += usize::from(claim.await.unwrap());
    }
    assert_eq!(given, 4);
    let handed_out: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE claimed_at IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(handed_out, 4);
}

async fn fail(pool: &PgPool, key: &str, number: &str) {
    let reply = track(&app(pool), key, number).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    fail_job(pool, job_id).await;
}

async fn fail_job(pool: &PgPool, job_id: Uuid) {
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-04T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0",
        "payload": {
            "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
            "started_at": "2026-12-04T10:00:00.100Z", "finished_at": "2026-12-04T10:00:00.300Z",
            "outcome": "FAILURE",
            "error": { "class": "SCHEMA_DRIFT", "message": "no history table", "retryable": false, "retry_after_ms": null },
            "raw_response": { "content_type": "text/html", "body": PAGE },
        },
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_still_failing_after_the_days_repairs_needs_a_person(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // Three repairs of the dummy today, all given up.
    for _ in 0..3 {
        sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, finished_at)
             VALUES ($1, 'repair', 'dummy', '0.1.0', 'failed', now() - interval '7 hours')",
        )
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
    }
    fail(&pool, &key, "DUMMY-P1").await;
    fail(&pool, &key, "DUMMY-P2").await;
    assert_eq!(
        audited(&pool, "repair.needs_person").await,
        0,
        "not failing enough yet"
    );
    fail(&pool, &key, "DUMMY-P3").await;
    assert_eq!(audited(&pool, "repair.needs_person").await, 1);
    fail(&pool, &key, "DUMMY-P4").await;
    assert_eq!(
        audited(&pool, "repair.needs_person").await,
        1,
        "told once a day"
    );
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 0, "no fourth repair today");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_with_repairs_left_needs_no_person(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for number in ["DUMMY-Q1", "DUMMY-Q2", "DUMMY-Q3"] {
        fail(&pool, &key, number).await;
    }
    assert_eq!(
        audited(&pool, "repair.needs_person").await,
        0,
        "a repair opened instead"
    );
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_repair_service_is_held_to_the_configured_cap(pool: PgPool) {
    const TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
    repairs_waiting(&pool, 2).await;
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(TOKEN.into());
    config.ai_tasks_per_day = 1;
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let claim = "/internal/v1/repairs/claim";
    let first = call(&internal, Method::POST, claim, Some(TOKEN), None).await;
    assert_eq!(first.status, 200);
    let second = call(&internal, Method::POST, claim, Some(TOKEN), None).await;
    assert_eq!(second.status, 204, "the day's one task is handed out");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_waiting_out_a_failed_repairs_pause_needs_no_person_yet(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // One repair failed an hour ago: the next waits six hours, with two repairs left today.
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, finished_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', 'failed', now() - interval '1 hour')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    for number in ["DUMMY-R1", "DUMMY-R2", "DUMMY-R3"] {
        fail(&pool, &key, number).await;
    }
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 0, "the pause holds");
    assert_eq!(audited(&pool, "repair.needs_person").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_days_third_repair_still_under_way_needs_no_person(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, finished_at)
             VALUES ($1, 'repair', 'dummy', '0.1.0', 'failed', now() - interval '7 hours')",
        )
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
    }
    // Five lookups under way; three fail and open the day's third repair …
    let mut jobs = Vec::new();
    for number in ["DUMMY-S1", "DUMMY-S2", "DUMMY-S3", "DUMMY-S4", "DUMMY-S5"] {
        let reply = track(&app(&pool), &key, number).await;
        jobs.push(Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap());
    }
    for job in &jobs[..3] {
        fail_job(&pool, *job).await;
    }
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 1);
    // … and the other two fail while it waits for the AI: no person is needed yet.
    for job in &jobs[3..] {
        fail_job(&pool, *job).await;
    }
    assert_eq!(audited(&pool, "repair.needs_person").await, 0);
}
