//! Bug fixes 8a: breakages that never opened a repair.

mod common;

use common::{app, track, user};
use courier_engine::{
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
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

async fn new_job(pool: &PgPool, key: &str, tracking_number: &str) -> Uuid {
    let reply = track(&app(pool), key, tracking_number).await;
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

async fn fail(pool: &PgPool, job_id: Uuid, class: &str, page: Option<&str>) {
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-12-04T10:00:00.100Z", "finished_at": "2026-12-04T10:00:00.300Z",
        "outcome": "FAILURE",
        "error": { "class": class, "message": "unexpected KeyError in adapter", "retryable": true, "retry_after_ms": null },
    });
    if let Some(body) = page {
        payload["raw_response"] = json!({ "content_type": "text/html", "body": body });
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-04T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

async fn repairs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE kind = 'repair'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_that_crashes_on_the_answer_is_repaired(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for number in ["DUMMY-C1", "DUMMY-C2", "DUMMY-C3"] {
        new_job(&pool, &key, number).await;
    }
    for number in ["DUMMY-C1", "DUMMY-C2"] {
        let job = Uuid::parse_str(
            track(&app(&pool), &key, number).await.body["latest_job"]["id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        fail(&pool, job, "INTERNAL", Some(PAGE)).await;
    }
    assert_eq!(
        repairs(&pool).await,
        0,
        "two shipments are not yet a broken adapter"
    );
    let job = new_job(&pool, &key, "DUMMY-C3").await;
    fail(&pool, job, "INTERNAL", Some(PAGE)).await;
    assert_eq!(repairs(&pool).await, 1);
    let class: String =
        sqlx::query_scalar("SELECT error_class FROM adapter_failure_samples LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(class, "INTERNAL");
}
