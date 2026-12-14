//! Bug fixes 8b: the lookups whose failures opened a repair run again once the fix is in
//! (since Review_1 part 3a: once it is seen working, not 15 minutes after the merge).

mod common;

use common::{app, track, user};
use courier_engine::{
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        polling::poll_due,
        repairs::{self, Finish, Reported},
        verification,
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
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

async fn new_job(pool: &PgPool, key: &str, tracking_number: &str) -> Uuid {
    let reply = track(&app(pool), key, tracking_number).await;
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

async fn finish(pool: &PgPool, job_id: Uuid, outcome: &str) {
    finish_as(pool, job_id, outcome, "0.1.0").await;
}

async fn finish_as(pool: &PgPool, job_id: Uuid, outcome: &str, version: &str) {
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": version,
        "started_at": "2026-12-04T10:00:00.100Z", "finished_at": "2026-12-04T10:00:00.300Z",
        "outcome": outcome,
    });
    if outcome == "SUCCESS" {
        payload["raw_response"] = json!({ "content_type": "text/html", "body": PAGE });
        payload["events"] =
            json!([{ "raw_status": "In transit", "occurred_at": "2026-12-04T09:00:00Z" }]);
        payload["metrics"] = json!({ "duration_ms": 200 });
    }
    if outcome == "NOT_FOUND" {
        payload["raw_response"] = json!({ "content_type": "text/html", "body": PAGE });
    }
    if outcome == "FAILURE" {
        payload["error"] = json!({ "class": "SCHEMA_DRIFT", "message": "no history table",
                                   "retryable": false, "retry_after_ms": null });
        payload["raw_response"] = json!({ "content_type": "text/html", "body": PAGE });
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

async fn next_poll_in_minutes(pool: &PgPool, number: &str) -> Option<f64> {
    sqlx::query_scalar(
        "SELECT (extract(epoch FROM next_poll_at - now()) / 60)::float8
           FROM shipments WHERE tracking_number = $1",
    )
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn jobs(pool: &PgPool, number: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE s.tracking_number = $1",
    )
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The merged fix is seen working: its canary lookup, made with a new version, succeeds.
/// Returns the canary's shipment.
async fn seen_working(pool: &PgPool) -> Uuid {
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '5 minutes'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(verification::send_canaries(pool).await.unwrap(), 1);
    let (job, shipment): (Uuid, Uuid) = sqlx::query_as(
        "SELECT j.id, j.shipment_id FROM repair_tasks t JOIN tracking_jobs j ON j.id = t.canary_job_id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    finish_as(pool, job, "SUCCESS", "0.2.0").await;
    shipment
}

async fn number_of(pool: &PgPool, shipment: Uuid) -> String {
    sqlx::query_scalar("SELECT tracking_number FROM shipments WHERE id = $1")
        .bind(shipment)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Three failed shipments open a repair; the AI publishes it and the pull request is merged.
async fn repaired(pool: &PgPool, key: &str) {
    for number in ["DUMMY-F1", "DUMMY-F2", "DUMMY-F3"] {
        let job = new_job(pool, key, number).await;
        finish(pool, job, "FAILURE").await;
    }
    let task = repairs::claim(pool).await.unwrap().unwrap();
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: SHA.into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_failed_lookups_run_again_once_the_fix_is_seen_working(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // A fourth shipment's lookup, under way before the repair held the courier, fails too;
    // F3's last lookup worked (finishing late, too); F2 is finished.
    let f4 = new_job(&pool, &key, "DUMMY-F4").await;
    repaired(&pool, &key).await;
    finish(&pool, f4, "FAILURE").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE tracking_jobs SET outcome = 'SUCCESS', last_error_class = NULL
          WHERE shipment_id = (SELECT id FROM shipments WHERE tracking_number = 'DUMMY-F3');
         UPDATE shipments SET terminal_at = now() WHERE tracking_number = 'DUMMY-F2';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    for number in ["DUMMY-F1", "DUMMY-F2", "DUMMY-F3"] {
        assert_eq!(
            next_poll_in_minutes(&pool, number).await,
            None,
            "{number}: the dummy is not polled"
        );
    }

    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        repairs::merged(&pool, task, SHA).await.unwrap(),
        Reported::Recorded
    );

    assert_eq!(
        next_poll_in_minutes(&pool, "DUMMY-F4").await,
        None,
        "merged is not deployed: nothing moves yet"
    );
    // The canary is one of the shipments whose lookups failed (F1 or F4); the other runs again.
    let canary = number_of(&pool, seen_working(&pool).await).await;
    assert!(
        ["DUMMY-F1", "DUMMY-F4"].contains(&canary.as_str()),
        "{canary}"
    );
    let other = if canary == "DUMMY-F1" {
        "DUMMY-F4"
    } else {
        "DUMMY-F1"
    };
    let due = next_poll_in_minutes(&pool, other).await.unwrap();
    assert!(due <= 0.1, "at once once the fix works: {due}");
    assert_eq!(
        next_poll_in_minutes(&pool, "DUMMY-F2").await,
        None,
        "finished"
    );
    assert_eq!(
        next_poll_in_minutes(&pool, "DUMMY-F3").await,
        None,
        "its last lookup worked"
    );

    // Polling starts the lookup, though the dummy is never polled.
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second' WHERE next_poll_at IS NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(jobs(&pool, other).await, 1);
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(jobs(&pool, other).await, 2);
    let trigger: String = sqlx::query_scalar(
        "SELECT j.trigger::text FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE s.tracking_number = $1 ORDER BY j.id DESC LIMIT 1",
    )
    .bind(other)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(trigger, "poll");
    assert_eq!(jobs(&pool, "DUMMY-F2").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_earlier_poll_stays_and_a_second_report_moves_nothing(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    repaired(&pool, &key).await;
    sqlx::query("UPDATE shipments SET next_poll_at = now() + interval '2 minutes' WHERE tracking_number = 'DUMMY-F1'")
        .execute(&pool)
        .await
        .unwrap();
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        repairs::merged(&pool, task, SHA).await.unwrap(),
        Reported::Recorded
    );
    let due = next_poll_in_minutes(&pool, "DUMMY-F1").await.unwrap();
    assert!(due < 3.0, "an earlier lookup is not pushed back: {due}");

    sqlx::query("UPDATE shipments SET next_poll_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert_ne!(
        repairs::merged(&pool, task, SHA).await.unwrap(),
        Reported::Recorded
    );
    assert_eq!(
        next_poll_in_minutes(&pool, "DUMMY-F2").await,
        None,
        "told again: nothing moves"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn shipments_suddenly_not_found_run_again_too(pool: PgPool) {
    // A changed page the adapter misreads as "not found", for shipments it showed before
    // (Phase 12): those opened the repair, so they are looked up again after it.
    let (_, key) = user(&pool, "a@example.com").await;
    let mut jobs_of = Vec::new();
    for number in ["DUMMY-N1", "DUMMY-N2", "DUMMY-N3"] {
        jobs_of.push(new_job(&pool, &key, number).await);
        common::add_event(&pool, number, "In transit", "IN_TRANSIT").await;
    }
    sqlx::query("UPDATE shipments SET last_event_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    for job in jobs_of {
        finish(&pool, job, "NOT_FOUND").await;
    }
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: SHA.into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    assert_eq!(
        repairs::merged(&pool, task.id, SHA).await.unwrap(),
        Reported::Recorded
    );
    let canary = number_of(&pool, seen_working(&pool).await).await;
    for number in ["DUMMY-N1", "DUMMY-N2", "DUMMY-N3"] {
        if number == canary {
            continue; // looked up just now, by the canary
        }
        let due = next_poll_in_minutes(&pool, number).await;
        assert!(due.is_some_and(|m| m <= 0.1), "{number}: {due:?}");
    }
}
