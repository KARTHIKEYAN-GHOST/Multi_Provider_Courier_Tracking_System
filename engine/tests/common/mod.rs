//! Shared helpers for integration tests.
//!
//! Each test gets its own freshly migrated database from `#[sqlx::test]`, and talks to the
//! real router in-process (no network port), so tests exercise routing, authentication,
//! validation, SQL and constraints exactly as production does.
#![allow(dead_code)]

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use courier_engine::{api, config::Config, db, services::api_keys, state::AppState};
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

pub fn app(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()))
}

/// The organization test users belong to, created on first use.
pub async fn organization(pool: &PgPool, name: &str) -> Uuid {
    match db::api_keys::find_organization_id(pool, name)
        .await
        .unwrap()
    {
        Some(id) => id,
        None => db::api_keys::create_organization(pool, name).await.unwrap(),
    }
}

/// Creates a user with one API key. Returns (user id, full key).
async fn member(
    pool: &PgPool,
    email: &str,
    membership: db::api_keys::Membership,
) -> (Uuid, String) {
    let user_id = db::api_keys::create_user(pool, email, membership)
        .await
        .unwrap();
    let key = api_keys::issue(pool, user_id, Some("test")).await.unwrap();
    (user_id, key)
}

/// An organization user (of "Test organization") with one API key: (user id, full key).
pub async fn user(pool: &PgPool, email: &str) -> (Uuid, String) {
    let org = organization(pool, "Test organization").await;
    member(pool, email, db::api_keys::Membership::Organization(org)).await
}

/// A user of the named organization.
pub async fn user_of(pool: &PgPool, email: &str, organization_name: &str) -> (Uuid, String) {
    let org = organization(pool, organization_name).await;
    member(pool, email, db::api_keys::Membership::Organization(org)).await
}

/// An admin of "Test organization": an organization user who may also add couriers.
pub async fn org_admin(pool: &PgPool, email: &str) -> (Uuid, String) {
    let org = organization(pool, "Test organization").await;
    member(
        pool,
        email,
        db::api_keys::Membership::OrganizationAdmin(org),
    )
    .await
}

/// An admin of the named organization.
pub async fn org_admin_of(pool: &PgPool, email: &str, organization_name: &str) -> (Uuid, String) {
    let org = organization(pool, organization_name).await;
    member(
        pool,
        email,
        db::api_keys::Membership::OrganizationAdmin(org),
    )
    .await
}

/// An admin of the platform with one API key.
pub async fn admin(pool: &PgPool, email: &str) -> (Uuid, String) {
    member(pool, email, db::api_keys::Membership::Admin).await
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl Reply {
    pub fn id(&self) -> String {
        self.body["id"]
            .as_str()
            .expect("response has an id")
            .to_string()
    }
}

pub async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Reply {
        status,
        headers,
        body,
    }
}

pub async fn call(
    app: &Router,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> Reply {
    call_with_claim(app, method, path, key, None, body).await
}

/// `call` for the repair service's routes, with the task's claim token (`X-Claim-Token`).
pub async fn call_with_claim(
    app: &Router,
    method: Method,
    path: &str,
    key: Option<&str>,
    claim: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(claim) = claim {
        builder = builder.header("x-claim-token", claim);
    }
    if let Some(key) = key {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let request = match body {
        Some(json) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    send(app, request).await
}

pub async fn get(app: &Router, path: &str, key: &str) -> Reply {
    call(app, Method::GET, path, Some(key), None).await
}

pub async fn track(app: &Router, key: &str, tracking_number: &str) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(serde_json::json!({ "provider_code": "dummy", "tracking_number": tracking_number })),
    )
    .await
}

pub async fn count(pool: &PgPool, table: &'static str) -> i64 {
    let sql = match table {
        "shipments" => "SELECT count(*) FROM shipments",
        "active_shipments" => "SELECT count(*) FROM shipments WHERE archived_at IS NULL",
        "tracking_requests" => "SELECT count(*) FROM tracking_requests",
        "active_requests" => "SELECT count(*) FROM tracking_requests WHERE status = 'active'",
        "tracking_jobs" => "SELECT count(*) FROM tracking_jobs",
        "job_attempts" => "SELECT count(*) FROM job_attempts",
        "outbox_messages" => "SELECT count(*) FROM outbox_messages",
        "repair_tasks" => "SELECT count(*) FROM repair_tasks",
        other => panic!("unknown table {other}"),
    };
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// SQL that closes the current attempt of the jobs `filter` (a condition on `tracking_jobs j`)
/// selects as a worker's result would: the receipt a COMPLETED job needs at commit (DAF
/// Phase 2, migration 0075). Put it before the UPDATE that completes them, in one
/// `raw_sql` call (one transaction).
pub fn receipt_sql(filter: &str) -> String {
    format!(
        "UPDATE job_attempts a SET closed_at = now(), outcome = 'SUCCESS', closed_by = 'result',
                accepted_execution_id = gen_random_uuid()
           FROM tracking_jobs j
          WHERE a.job_id = j.id AND a.attempt = j.attempt AND a.closed_at IS NULL AND ({filter});"
    )
}

/// The jobs still running, for [`receipt_sql`].
pub const RUNNING: &str =
    "j.status IN ('QUEUED', 'PROCESSING', 'WAITING_FOR_OTP', 'WAITING_FOR_CAPTCHA')";

/// Simulates a finished lookup of every running job, as a worker's result would.
pub async fn complete_all_jobs(pool: &PgPool) {
    let sql = format!(
        "{}
         UPDATE tracking_jobs j SET status = 'COMPLETED', outcome = 'SUCCESS', completed_at = now()
          WHERE {RUNNING};",
        receipt_sql(RUNNING)
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// Inserts one tracking event directly, standing in for the result handler of Phase 3.
pub async fn add_event(pool: &PgPool, tracking_number: &str, raw_status: &str, normalized: &str) {
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, raw_description, normalized_status, occurred_at, dedupe_key)
         SELECT $1, s.id, $2, 'test event', $3::shipment_status, now(), $2
         FROM shipments s WHERE s.tracking_number = $4 AND s.archived_at IS NULL",
    )
    .bind(Uuid::now_v7())
    .bind(raw_status)
    .bind(normalized)
    .bind(tracking_number)
    .execute(pool)
    .await
    .unwrap();
}
