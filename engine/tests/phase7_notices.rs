//! Phase 7.6: notices about a courier on the organizations' webhooks and the platform's: it
//! went live, failed, or has no online tracking. Identifiers and a fixed reason word only.

mod common;

use std::sync::Mutex;

use axum::{Router, http::Method};
use common::call;
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::PgSecretStore,
        crypto::MasterKey,
        onboarding,
        webhooks::{self, DeliverySettings, Outgoing, PlatformWebhook},
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn master() -> MasterKey {
    MasterKey::from_hex(&"5a".repeat(32), 1).unwrap()
}

fn app(pool: &PgPool) -> Router {
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master())),
    )
}

/// A sender that records the calls (address, body) and answers 204.
struct Recorder {
    calls: Mutex<Vec<(String, Value)>>,
}

impl webhooks::Sender for Recorder {
    async fn send(&self, call: &Outgoing) -> Result<u16, String> {
        self.calls.lock().unwrap().push((
            call.url.to_string(),
            serde_json::from_slice(&call.body).unwrap(),
        ));
        Ok(204)
    }
}

fn recorder() -> Recorder {
    Recorder {
        calls: Mutex::new(Vec::new()),
    }
}

const PLATFORM: &str = "https://platform-hooks.example.com/in";

fn settings() -> DeliverySettings {
    DeliverySettings {
        platform: Some(PlatformWebhook {
            url: webhooks::check_url(PLATFORM).unwrap(),
            secret: "p".repeat(40),
        }),
        public_url: None,
    }
}

/// Sends what is due and returns the calls, by address.
async fn sent(pool: &PgPool) -> Vec<(String, Value)> {
    let sender = recorder();
    webhooks::deliver_due(pool, Some(&master()), &settings(), &sender)
        .await
        .unwrap();
    let mut calls = sender.calls.into_inner().unwrap();
    calls.sort_by(|a, b| a.0.cmp(&b.0));
    calls
}

async fn set_webhook(app: &Router, key: &str, url: &str) {
    let reply = call(
        app,
        Method::PUT,
        "/v1/webhook",
        Some(key),
        Some(json!({ "url": url })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
}

/// Acme (with a webhook) adds "Quiet Freight" and one of its users waits on it; Other has a
/// webhook too and no request on it. Returns (code, Acme's request id).
async fn waiting(pool: &PgPool, app: &Router) -> (String, String) {
    let (_, acme) = common::org_admin_of(pool, "admin@acme.example.com", "Acme").await;
    set_webhook(app, &acme, "https://hooks.acme-example.com/courier").await;
    let (_, other) = common::org_admin_of(pool, "admin@other.example.com", "Other").await;
    set_webhook(app, &other, "https://hooks.other-example.com/courier").await;
    let added = call(
        app,
        Method::POST,
        "/v1/providers",
        Some(&acme),
        Some(json!({ "name": "Quiet Freight", "tracking_url": "https://track.quiet.example/" })),
    )
    .await;
    assert_eq!(added.status, 202);
    let (_, user) = common::user_of(pool, "u@acme.example.com", "Acme").await;
    let reply = call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": "quietfreight", "tracking_number": "QF 12/34" })),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    // Nothing is sent while the courier is only being built.
    assert!(sent(pool).await.is_empty());
    ("quietfreight".into(), reply.id())
}

const ACME: &str = "https://hooks.acme-example.com/courier";

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_waiting_organization_is_told_when_its_courier_has_no_online_tracking(pool: PgPool) {
    let app = app(&pool);
    let (code, request) = waiting(&pool, &app).await;
    onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    let calls = sent(&pool).await;
    let urls: Vec<&str> = calls.iter().map(|(url, _)| url.as_str()).collect();
    assert_eq!(
        urls,
        [ACME, PLATFORM],
        "Other has no request on it: not told"
    );
    let acme = &calls[0].1;
    assert_eq!(acme["event"], "courier.no_online_tracking");
    assert_eq!(acme["reason"], "no_online_tracking");
    assert_eq!(acme["courier"], "quietfreight");
    assert_eq!(acme["request_ids"], json!([request]));
    assert!(acme["retry_at"].is_string(), "the re-check: {acme}");
    // The platform's webhook gets every notice, with no organization's request ids.
    let platform = &calls[1].1;
    assert_eq!(platform["event"], "courier.no_online_tracking");
    assert_eq!(platform["request_ids"], json!([]));
    // Sent once.
    assert!(sent(&pool).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_build_is_told_with_the_reason_word_only(pool: PgPool) {
    // Hostile: the failure text can hold a courier page's text, a number and markup.
    let app = app(&pool);
    let (code, request) = waiting(&pool, &app).await;
    let page_text = "<script>alert(1)</script> QF 12/34 delivered to Quiet Freight's Person Name";
    for _ in 0..onboarding::MAX_BUILD_TRIES {
        sqlx::query(
            "UPDATE repair_tasks SET status = 'failed', failure_reason = $2,
                    finished_at = now() - interval '1 hour'
              WHERE adapter_key = $1 AND status IN ('pending', 'running')",
        )
        .bind(&code)
        .bind(page_text)
        .execute(&pool)
        .await
        .unwrap();
        onboarding::open_build_tasks(&pool).await.unwrap();
    }
    let failure: Option<String> =
        sqlx::query_scalar("SELECT build_failure FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(failure.unwrap().contains("<script>"), "the text is stored");
    let calls = sent(&pool).await;
    assert_eq!(calls.len(), 2);
    for (_, body) in &calls {
        let text = body.to_string();
        for leaked in [
            "script",
            "QF 12",
            "12/34",
            "Quiet Freight",
            "Person",
            "alert",
        ] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
        assert_eq!(body["event"], "courier.failed");
        assert_eq!(body["reason"], "build_failed");
        assert!(body["retry_at"].is_string(), "the next round: {body}");
    }
    assert_eq!(calls[0].1["request_ids"], json!([request]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_waiting_organization_is_told_when_its_courier_goes_live(pool: PgPool) {
    let app = app(&pool);
    let (code, request) = waiting(&pool, &app).await;
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.' || code || '.jobs' FROM providers WHERE code = $2",
    )
    .bind(Uuid::now_v7())
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let calls = sent(&pool).await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, ACME);
    assert_eq!(calls[0].1["event"], "courier.live");
    assert_eq!(calls[0].1["reason"], "live");
    assert_eq!(calls[0].1["request_ids"], json!([request]));
    assert!(calls[0].1["retry_at"].is_null());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organization_with_no_request_on_the_courier_is_not_told(pool: PgPool) {
    // Hostile: a notice would tell a stranger the courier exists.
    let app = app(&pool);
    let (code, _) = waiting(&pool, &app).await;
    // Acme's user cancels: nobody of Acme waits any more.
    sqlx::query("UPDATE tracking_requests SET status = 'cancelled', cancelled_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    let calls = sent(&pool).await;
    let urls: Vec<&str> = calls.iter().map(|(url, _)| url.as_str()).collect();
    assert_eq!(urls, [PLATFORM]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_private_webhook_address_is_still_refused_for_a_notice(pool: PgPool) {
    // Hostile: an address changed behind the API's back is checked again when sending.
    let app = app(&pool);
    let (code, _) = waiting(&pool, &app).await;
    sqlx::query("UPDATE organization_webhooks SET url = 'https://127.0.0.1/hook'")
        .execute(&pool)
        .await
        .unwrap();
    onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    let calls = sent(&pool).await;
    let urls: Vec<&str> = calls.iter().map(|(url, _)| url.as_str()).collect();
    assert_eq!(urls, [PLATFORM]);
    let dropped: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, last_error FROM webhook_deliveries WHERE organization_id IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].0, "dropped");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_notice_row_needs_its_courier_and_a_challenge_row_its_challenge(pool: PgPool) {
    // The database refuses a delivery of the wrong shape.
    let bad = sqlx::query(
        "INSERT INTO webhook_deliveries (id, event, organization_id) VALUES ($1, 'courier.live', NULL)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await;
    assert!(bad.is_err());
    let bad = sqlx::query("INSERT INTO webhook_deliveries (id) VALUES ($1)")
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await;
    assert!(bad.is_err(), "a challenge delivery without its challenge");
}
