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

/// Found by the system test of 2026-12-15: once a courier's program was older than ten minutes,
/// every request of a courier that is never polled answered 500.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_of_a_courier_that_is_never_polled_can_be_read(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    sqlx::query("UPDATE adapters SET created_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    let reply = track(&app(&pool), &key, "DUMMY-N1").await;
    assert_eq!(reply.status.as_u16(), 201, "{}", reply.body);
    let polled: Option<bool> =
        sqlx::query_scalar("SELECT next_poll_at IS NOT NULL FROM shipments LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        polled,
        Some(false),
        "the courier of this test is never polled"
    );
}

/// Found by the same test: a failed lookup said "Status: unknown.", and the number sent again
/// was never looked up again.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_lookup_says_why_and_is_made_again_when_asked_again(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let job = new_job(&pool, &key, "DUMMY-F1").await;
    sqlx::query("UPDATE tracking_jobs SET max_attempts = 1")
        .execute(&pool)
        .await
        .unwrap();
    fail(&pool, job, "NETWORK_TIMEOUT", None).await;

    let again = track(&app(&pool), &key, "DUMMY-F1").await;
    assert_eq!(again.status.as_u16(), 200, "{}", again.body);
    assert_eq!(again.body["stage"], "looking_up", "{}", again.body);
    let next = Uuid::parse_str(again.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(next, job);
    // While that one is under way, asking once more starts nothing.
    let third = track(&app(&pool), &key, "DUMMY-F1").await;
    assert_eq!(
        third.body["latest_job"]["id"],
        again.body["latest_job"]["id"]
    );

    sqlx::query("UPDATE tracking_jobs SET max_attempts = 1")
        .execute(&pool)
        .await
        .unwrap();
    fail(&pool, next, "NETWORK_TIMEOUT", None).await;
    let id = again.body["id"].as_str().unwrap();
    let seen = common::get(&app(&pool), &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(seen.body["stage"], "lookup_failed", "{}", seen.body);
    assert_eq!(
        seen.body["message"],
        "The lookup did not work: Dummy Courier's website did not answer properly. Track the \
         same number again to try once more."
    );

    // So is one whose question nobody answered, also when somebody (of another organization,
    // say) recorded an update by hand.
    sqlx::raw_sql(
        "ALTER TABLE tracking_jobs DISABLE TRIGGER USER;
         UPDATE tracking_jobs SET status = 'EXPIRED', last_error_class = 'INTERVENTION_EXPIRED'
          WHERE status = 'FAILED';
         ALTER TABLE tracking_jobs ENABLE TRIGGER USER;
         INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at, created_at, dedupe_key, source, organization_id)
         SELECT gen_random_uuid(), id, 'called', 'PICKED_UP', now(), now(), 'm1', 'manual', NULL FROM shipments",
    )
    .execute(&pool)
    .await
    .unwrap();
    let expired = track(&app(&pool), &key, "DUMMY-F1").await;
    let third = Uuid::parse_str(expired.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(third, next);
    sqlx::query("UPDATE tracking_jobs SET max_attempts = 1")
        .execute(&pool)
        .await
        .unwrap();
    fail(&pool, third, "NETWORK_TIMEOUT", None).await;

    // One the courier has shown is not looked up again for being asked again.
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at, created_at, dedupe_key)
         SELECT gen_random_uuid(), id, 'x', 'IN_TRANSIT', now(), now(), 'k1' FROM shipments",
    )
    .execute(&pool)
    .await
    .unwrap();
    let shown = track(&app(&pool), &key, "DUMMY-F1").await;
    assert_eq!(shown.body["latest_job"]["id"], third.to_string());
}
