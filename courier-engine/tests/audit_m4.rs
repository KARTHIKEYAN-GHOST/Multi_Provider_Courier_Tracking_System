//! Audit 2026-12-04 M4: only an organization's admin (or a platform admin) stores or takes back
//! a courier login; a plain user could replace the organization's working login and stop every
//! lookup of the organization.

mod common;

use axum::http::{Method, StatusCode};
use common::{admin, app, call, org_admin, user};
use courier_engine::db;
use serde_json::json;
use sqlx::PgPool;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

async fn logins(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM provider_credentials WHERE revoked_at IS NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_plain_user_may_not_store_or_take_back_a_login(pool: PgPool) {
    let app = app(&pool);
    let (_, member) = user(&pool, "member@example.com").await;
    let body = json!({ "login": { "api_key": "k" } });
    let before = logins(&pool).await;
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/dummy/login",
        Some(&member),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "not_allowed_to_manage_logins");
    let reply = call(
        &app,
        Method::DELETE,
        "/v1/providers/dummy/login",
        Some(&member),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(logins(&pool).await, before, "nothing stored or taken back");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_organizations_admin_and_a_platform_admin_still_may(pool: PgPool) {
    let app = app(&pool);
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, ops) = admin(&pool, "ops@example.com").await;
    for key in [&boss, &ops] {
        let body = json!({ "login": { "api_key": "k" } });
        let reply = call(
            &app,
            Method::PUT,
            "/v1/providers/dummy/login",
            Some(key),
            Some(body),
        )
        .await;
        // Past the role check: stored (204), or refused by the store for its own reasons,
        // never 403.
        assert_ne!(reply.status, StatusCode::FORBIDDEN, "{:?}", reply.body);
        let reply = call(
            &app,
            Method::DELETE,
            "/v1/providers/dummy/login",
            Some(key),
            None,
        )
        .await;
        assert_ne!(reply.status, StatusCode::FORBIDDEN, "{:?}", reply.body);
    }
}
