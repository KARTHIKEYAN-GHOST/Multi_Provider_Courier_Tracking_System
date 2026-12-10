//! Bug fixes 9b: four kinds of alerts, raised once, listed to platform admins only.

mod common;

use axum::http::Method;
use common::{admin, app, call, org_admin, track, user};
use courier_engine::{
    db,
    services::{
        alerts,
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        repairs::{self, NewProvider},
    },
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const SECRET_TEXT: &str = "Courier says: call +91 98765 43210";

async fn alerts_of(pool: &PgPool, kind: &str) -> Vec<(Option<String>, Value)> {
    sqlx::query_as("SELECT provider_code, details FROM alerts WHERE kind = $1 ORDER BY created_at")
        .bind(kind)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn open_job(pool: &PgPool) -> (Uuid, i32) {
    sqlx::query_as(
        "SELECT id, attempt FROM tracking_jobs WHERE status IN ('QUEUED', 'PROCESSING')
          ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn result(pool: &PgPool, payload: Value) {
    let (job_id, attempt) = open_job(pool).await;
    let mut payload = payload;
    let fields = json!({
        "job_id": job_id, "attempt": attempt, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "t", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-12-04T10:00:00.100Z", "finished_at": "2026-12-04T10:00:00.300Z",
    });
    for (k, v) in fields.as_object().unwrap() {
        if payload.get(k).is_none() {
            payload[k] = v.clone();
        }
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-04T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

async fn fail(pool: &PgPool, key: &str, number: &str) {
    fail_as(pool, key, number, "0.1.0").await;
}

async fn fail_as(pool: &PgPool, key: &str, number: &str, version: &str) {
    track(&app(pool), key, number).await;
    result(pool, json!({
        "adapter_version": version,
        "outcome": "FAILURE",
        "error": { "class": "SCHEMA_DRIFT", "message": SECRET_TEXT, "retryable": false, "retry_after_ms": null },
        "raw_response": { "content_type": "text/html", "body": format!("<p>{SECRET_TEXT}</p>") },
    }))
    .await;
}

fn no_courier_text(pool_alerts: &[(Option<String>, Value)]) {
    for (_, details) in pool_alerts {
        let text = details.to_string();
        assert!(
            !text.contains("98765") && !text.contains("DUMMY-"),
            "{text}"
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_that_keeps_failing_and_its_repair_raise_one_alert_each(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for n in ["DUMMY-R1", "DUMMY-R2"] {
        fail(&pool, &key, n).await;
    }
    assert!(
        alerts_of(&pool, "adapter_failing").await.is_empty(),
        "not yet a repair"
    );
    fail(&pool, &key, "DUMMY-R3").await;
    let failing = alerts_of(&pool, "adapter_failing").await;
    assert_eq!(failing.len(), 1, "{failing:?}");
    assert_eq!(failing[0].0.as_deref(), Some("dummy"));
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks WHERE kind = 'repair'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(failing[0].1["task_id"], json!(task));
    no_courier_text(&failing);

    // The fix is published and merged.
    sqlx::query(
        "UPDATE repair_tasks SET status = 'published', commit_sha = 'abc123' WHERE id = $1",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    assert!(alerts_of(&pool, "adapter_repaired").await.is_empty());
    repairs::merged(&pool, task, "abc123").await.unwrap();
    repairs::merged(&pool, task, "abc123").await.unwrap();
    // Since Review_1 part 3a: when the fix is seen working, not at the merge.
    assert!(alerts_of(&pool, "adapter_repaired").await.is_empty());
    for _ in 0..2 {
        sqlx::query(
            "UPDATE repair_tasks SET verification = 'passed', verified_at = now() WHERE id = $1",
        )
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    }
    let repaired = alerts_of(&pool, "adapter_repaired").await;
    assert_eq!(repaired.len(), 1, "once: {repaired:?}");
    assert_eq!(repaired[0].1["task_id"], json!(task));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_couriers_build_task_is_no_failing_adapter(pool: PgPool) {
    repairs::request_new_provider(
        &pool,
        &NewProvider {
            code: "courier0".into(),
            name: "Courier 0".into(),
            method: Some("api".into()),
            hosts: vec!["api.courier0.example".into()],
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
        },
    )
    .await
    .unwrap();
    assert!(alerts_of(&pool, "adapter_failing").await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_build_failure_raises_an_alert(pool: PgPool) {
    let (_, admin_key) = admin(&pool, "ops@example.com").await;
    let body = json!({
        "name": "New Co",
        "tracking_url": "https://track.newco.example/status",
        "notes": "Enter the number, press Track; a table of scans appears.",
    });
    let reply = call(
        &app(&pool),
        Method::POST,
        "/v1/providers",
        Some(&admin_key),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    let code = reply.body["code"].as_str().unwrap().to_string();
    for status in ["failed", "failed", "building", "failed"] {
        sqlx::query("UPDATE providers SET status = $1, build_failure = $2 WHERE code = $3")
            .bind(status)
            .bind(SECRET_TEXT)
            .bind(&code)
            .execute(&pool)
            .await
            .unwrap();
    }
    let failed = alerts_of(&pool, "build_failed").await;
    assert_eq!(failed.len(), 2, "staying failed raises none: {failed:?}");
    assert!(
        failed
            .iter()
            .all(|(c, _)| c.as_deref() == Some(code.as_str()))
    );
    // Says whether the courier refused the login (the fix is then a new login).
    assert!(
        failed
            .iter()
            .all(|(_, d)| d["login_refused"] == json!(false))
    );
    no_courier_text(&failed);
    assert!(
        !format!("{failed:?}").contains("Courier says"),
        "no failure message"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_waiting_challenge_raises_an_alert_without_its_prompt(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-C1").await;
    let (job_id, attempt) = open_job(&pool).await;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO human_interventions (id, job_id, attempt, sequence, kind, prompt, session_ref,
                                          execution_id, expires_at)
         VALUES ($1, $2, $3, 1, 'otp', $4, $5, $6, now() + interval '10 minutes')",
    )
    .bind(id)
    .bind(job_id)
    .bind(attempt)
    .bind(SECRET_TEXT)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let waiting = alerts_of(&pool, "challenge_waiting").await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0.as_deref(), Some("dummy"));
    assert_eq!(waiting[0].1["intervention_id"], json!(id));
    assert_eq!(waiting[0].1["kind"], "otp");
    no_courier_text(&waiting);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_alert_that_cannot_be_stored_does_not_stop_the_change(pool: PgPool) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT raise_alert('no_such_kind', 'dummy', '{}'::jsonb, 'x')")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE providers SET notes = 'still fine' WHERE code = 'dummy'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM alerts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn old_alerts_are_deleted(pool: PgPool) {
    sqlx::query(
        "INSERT INTO alerts (kind, dedupe_key, created_at) VALUES
            ('build_failed', 'old', now() - interval '91 days'),
            ('build_failed', 'recent', now() - interval '89 days')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(alerts::delete_old(&pool).await.unwrap(), 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT dedupe_key FROM alerts")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, ["recent"]);
}

async fn insert_alerts(pool: &PgPool, count: i32) {
    for i in 0..count {
        sqlx::query(
            "INSERT INTO alerts (kind, provider_code, dedupe_key, created_at)
             VALUES ($1, 'dummy', $2, now() - make_interval(mins => $3))",
        )
        .bind(if i == 0 {
            "challenge_waiting"
        } else {
            "build_failed"
        })
        .bind(format!("k{i}"))
        .bind(i)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_platform_admins_list_alerts_page_by_page(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = admin(&pool, "ops@example.com").await;
    let (_, member) = user(&pool, "m@example.com").await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    insert_alerts(&pool, 5).await;
    for other in [&member, &boss] {
        let reply = call(&app, Method::GET, "/v1/alerts", Some(other), None).await;
        assert_eq!(reply.status, 403);
    }
    assert_eq!(
        call(&app, Method::GET, "/v1/alerts", None, None)
            .await
            .status,
        401
    );

    let mut seen = Vec::new();
    let mut pages = 0;
    let mut path = "/v1/alerts?limit=2".to_string();
    loop {
        let reply = call(&app, Method::GET, &path, Some(&key), None).await;
        assert_eq!(reply.status, 200, "{:?}", reply.body);
        pages += 1;
        for item in reply.body["items"].as_array().unwrap() {
            seen.push(item["created_at"].as_str().unwrap().to_string());
        }
        match reply.body["next_cursor"].as_str() {
            Some(cursor) => path = format!("/v1/alerts?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(seen.len(), 5, "every alert once");
    assert_eq!(pages, 3, "no empty last page");
    assert!(seen.windows(2).all(|w| w[0] > w[1]), "newest first");

    let reply = call(
        &app,
        Method::GET,
        "/v1/alerts?kind=challenge_waiting",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(reply.body["items"].as_array().unwrap().len(), 1);
    for bad in [
        "/v1/alerts?kind=nope",
        "/v1/alerts?limit=0",
        "/v1/alerts?limit=201",
        "/v1/alerts?other=1",
        "/v1/alerts?cursor=nope",
        "/v1/alerts?kind=build%00",
    ] {
        let reply = call(&app, Method::GET, bad, Some(&key), None).await;
        assert_eq!(reply.status, 422, "{bad}: {:?}", reply.body);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_full_last_page_announces_no_next_page_and_a_gone_cursor_is_an_empty_page(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = admin(&pool, "ops@example.com").await;
    insert_alerts(&pool, 2).await;
    let reply = call(&app, Method::GET, "/v1/alerts?limit=2", Some(&key), None).await;
    assert_eq!(reply.body["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        reply.body["next_cursor"],
        json!(null),
        "exactly a page: nothing after it"
    );
    // A cursor whose alert was deleted (after 90 days): an empty page, as the other lists.
    let gone = format!("/v1/alerts?cursor={}", Uuid::now_v7());
    let reply = call(&app, Method::GET, &gone, Some(&key), None).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["items"], json!([]));
}
