//! Bug fixes 7b: how often the public API may be called.

mod common;

use std::net::SocketAddr;

use axum::{Router, extract::connect_info::MockConnectInfo, http::Method};
use common::{call, get, user};
use courier_engine::{api, config::Config, db, state::AppState};
use sqlx::PgPool;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

fn limited(pool: &PgPool, per_key: u32, per_refused: u32, from: [u8; 4]) -> Router {
    let mut config = Config::for_tests();
    config.api_rate_limit_per_minute = per_key;
    config.api_refused_limit_per_minute = per_refused;
    api::router(AppState::new(pool.clone(), config))
        .layer(MockConnectInfo(SocketAddr::from((from, 40000))))
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn each_key_has_its_own_allowance_and_is_told_when_to_come_back(pool: PgPool) {
    let (_, first) = user(&pool, "first@example.com").await;
    let (_, second) = user(&pool, "second@example.com").await;
    let app = limited(&pool, 3, 30, [10, 0, 0, 1]);
    for _ in 0..3 {
        assert_eq!(get(&app, "/v1/providers", &first).await.status, 200);
    }
    let over = get(&app, "/v1/providers", &first).await;
    assert_eq!(over.status, 429, "{:?}", over.body);
    assert_eq!(over.body["error"]["code"], "rate_limited");
    let retry: u64 = over.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=20).contains(&retry), "{retry}");
    // Another key, from the same address, is not held back.
    assert_eq!(get(&app, "/v1/providers", &second).await.status, 200);
    // Health checks are not behind the limit.
    assert_eq!(
        call(&app, Method::GET, "/healthz", None, None).await.status,
        200
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn refused_keys_are_limited_per_address_and_never_hold_back_a_valid_key(pool: PgPool) {
    let (_, valid) = user(&pool, "valid@example.com").await;
    let app = limited(&pool, 120, 2, [10, 0, 0, 2]);
    let wrong = "ck_live_this-key-does-not-exist-0123456789abcdef";
    assert_eq!(get(&app, "/v1/providers", wrong).await.status, 401);
    let missing = call(&app, Method::GET, "/v1/providers", None, None).await;
    assert_eq!(missing.status, 401, "a missing key counts too");
    let over = get(&app, "/v1/providers", wrong).await;
    assert_eq!(over.status, 429);
    assert!(over.headers.contains_key("retry-after"));
    // A valid key from that address still works, and its requests use none of that allowance.
    for _ in 0..5 {
        assert_eq!(get(&app, "/v1/providers", &valid).await.status, 200);
    }
    // Another address has its own.
    let elsewhere = limited(&pool, 120, 2, [10, 0, 0, 3]);
    assert_eq!(get(&elsewhere, "/v1/providers", wrong).await.status, 401);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn zero_turns_a_limit_off(pool: PgPool) {
    let (_, key) = user(&pool, "unlimited@example.com").await;
    let app = limited(&pool, 0, 0, [10, 0, 0, 4]);
    for _ in 0..200 {
        assert_eq!(get(&app, "/v1/providers", &key).await.status, 200);
    }
    for _ in 0..50 {
        assert_eq!(get(&app, "/v1/providers", "wrong").await.status, 401);
    }
}

/// Served as `serve` does, on a real socket: the limit sees the connection's address.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_real_connection_is_limited_by_its_address(pool: PgPool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut config = Config::for_tests();
    config.api_refused_limit_per_minute = 1;
    let app = api::router(AppState::new(pool.clone(), config))
        .into_make_service_with_connect_info::<SocketAddr>();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut statuses = Vec::new();
    for _ in 0..2 {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /v1/providers HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        statuses.push(answer.split(' ').nth(1).unwrap_or_default().to_string());
    }
    assert_eq!(statuses, ["401", "429"]);
}
