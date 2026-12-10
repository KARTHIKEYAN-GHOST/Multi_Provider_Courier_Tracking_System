//! Bug fixes 9a: the status mappings over the API, for platform admins only.

mod common;

use axum::http::Method;
use common::{add_event, admin, app, call, org_admin, track, user};
use courier_engine::db;
use serde_json::{Value, json};
use sqlx::PgPool;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const MAPPINGS: &str = "/v1/status-mappings";

async fn event_status(pool: &PgPool, raw: &str) -> String {
    sqlx::query_scalar("SELECT normalized_status::text FROM tracking_events WHERE raw_status = $1")
        .bind(raw)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_platform_admins_see_or_change_mappings(pool: PgPool) {
    let app = app(&pool);
    let (_, member) = user(&pool, "member@example.com").await;
    let (_, org_admin) = org_admin(&pool, "boss@example.com").await;
    let body =
        json!({ "provider_code": "dummy", "raw_status": "x", "normalized_status": "DELIVERED" });
    for key in [&member, &org_admin] {
        for (method, path, body) in [
            (Method::GET, MAPPINGS.to_string(), None),
            (Method::GET, format!("{MAPPINGS}/unmapped"), None),
            (Method::PUT, MAPPINGS.to_string(), Some(body.clone())),
            (
                Method::DELETE,
                format!("{MAPPINGS}?provider_code=dummy&raw_status=delivered"),
                None,
            ),
        ] {
            let reply = call(&app, method.clone(), &path, Some(key), body).await;
            assert_eq!(reply.status, 403, "{method} {path}");
            assert_eq!(reply.body["error"]["code"], "admins_only");
        }
    }
    let reply = call(&app, Method::GET, MAPPINGS, None, None).await;
    assert_eq!(reply.status, 401);
    // The organization admin's attempt changed nothing.
    let mapped: i64 =
        sqlx::query_scalar("SELECT count(*) FROM provider_status_mappings WHERE raw_status = 'x'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(mapped, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_admin_maps_an_unmapped_wording_and_takes_it_back(pool: PgPool) {
    let app = app(&pool);
    let (admin_id, key) = admin(&pool, "ops@example.com").await;
    let (_, member) = user(&pool, "member@example.com").await;
    track(&app, &member, "DUMMY-M1").await;
    add_event(&pool, "DUMMY-M1", "Arrived at hub\u{1b}[31m", "UNKNOWN").await;
    sqlx::query("UPDATE tracking_events SET raw_description = 'Bay 4\u{1b}[2J' WHERE raw_status LIKE 'Arrived%'")
        .execute(&pool)
        .await
        .unwrap();

    let reply = call(
        &app,
        Method::GET,
        &format!("{MAPPINGS}/unmapped?provider_code=dummy"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let items = reply.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0]["raw_status"], "Arrived at hub\u{1b}[31m",
        "exactly as stored, to be named"
    );
    assert_eq!(items[0]["events"], 1);
    assert!(
        !items[0]["example"].as_str().unwrap().contains('\u{1b}'),
        "courier text shown safely"
    );

    let set = json!({ "provider_code": "dummy", "raw_status": "Arrived at hub\u{1b}[31m", "normalized_status": "IN_TRANSIT" });
    let reply = call(&app, Method::PUT, MAPPINGS, Some(&key), Some(set)).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["events_updated"], 1);
    assert_eq!(
        event_status(&pool, "Arrived at hub\u{1b}[31m").await,
        "IN_TRANSIT"
    );
    let actor: Option<String> = sqlx::query_scalar(
        "SELECT actor_id FROM audit_log WHERE action = 'status_mapping.set' ORDER BY occurred_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        actor,
        Some(admin_id.to_string()),
        "the bare id, as other actions record it"
    );

    let reply = call(
        &app,
        Method::GET,
        &format!("{MAPPINGS}?provider_code=dummy&limit=200"),
        Some(&key),
        None,
    )
    .await;
    assert!(
        reply.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["raw_status"] == "Arrived at hub\u{1b}[31m"
                && m["normalized_status"] == "IN_TRANSIT"
                && m["source"] == "manual")
    );
    let reply = call(
        &app,
        Method::GET,
        &format!("{MAPPINGS}/unmapped"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(reply.body["items"], json!([]));

    let path = format!("{MAPPINGS}?provider_code=dummy&raw_status=Arrived%20at%20hub%1B%5B31m");
    let reply = call(&app, Method::DELETE, &path, Some(&key), None).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(
        event_status(&pool, "Arrived at hub\u{1b}[31m").await,
        "UNKNOWN"
    );
    let reply = call(&app, Method::DELETE, &path, Some(&key), None).await;
    assert_eq!(reply.status, 404);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn bad_requests_are_refused_and_change_nothing(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = admin(&pool, "ops@example.com").await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_status_mappings")
        .fetch_one(&pool)
        .await
        .unwrap();
    let put = |body: Value| call(&app, Method::PUT, MAPPINGS, Some(&key), Some(body));
    let ok =
        json!({ "provider_code": "dummy", "raw_status": "x", "normalized_status": "DELIVERED" });
    for (body, status) in [
        (
            json!({ "provider_code": "nosuch", "raw_status": "x", "normalized_status": "DELIVERED" }),
            404,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "", "normalized_status": "DELIVERED" }),
            422,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "x".repeat(201), "normalized_status": "DELIVERED" }),
            422,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "x", "normalized_status": "LOST" }),
            422,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "x", "normalized_status": "delivered" }),
            422,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "x\u{0}", "normalized_status": "DELIVERED" }),
            422,
        ),
        (
            json!({ "provider_code": "dummy", "raw_status": "x", "normalized_status": "DELIVERED", "source": "ai" }),
            422,
        ),
    ] {
        let reply = put(body.clone()).await;
        assert_eq!(reply.status, status, "{body} -> {:?}", reply.body);
    }
    for path in [
        format!("{MAPPINGS}?limit=0"),
        format!("{MAPPINGS}?limit=201"),
        format!("{MAPPINGS}?provider_code=dum%00my"),
        format!("{MAPPINGS}/unmapped?provider_code=dum%00my"),
        format!("{MAPPINGS}?other=1"),
        format!("{MAPPINGS}?limit=many"),
        format!("{MAPPINGS}?cursor=-1"),
        format!("{MAPPINGS}?cursor=x"),
    ] {
        let reply = call(&app, Method::GET, &path, Some(&key), None).await;
        assert_eq!(reply.status, 422, "{path} -> {:?}", reply.body);
    }
    for path in [
        format!("{MAPPINGS}?provider_code=dummy"),
        format!("{MAPPINGS}?provider_code=dummy&raw_status=x%00"),
    ] {
        let reply = call(&app, Method::DELETE, &path, Some(&key), None).await;
        assert_eq!(reply.status, 422, "{path} -> {:?}", reply.body);
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_status_mappings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after);
    let reply = put(ok).await;
    assert_eq!(
        reply.status, 200,
        "the same request done right works: {:?}",
        reply.body
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_command_line_path_refuses_a_nul_wording_too(pool: PgPool) {
    use courier_engine::{domain::ShipmentStatus, services::mappings};
    let refused =
        mappings::set_mapping(&pool, "dummy", "x\0", ShipmentStatus::Delivered, "manual").await;
    assert!(
        matches!(refused, Err(mappings::MappingError::InvalidRawStatus)),
        "{refused:?}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_mappings_are_listed_page_by_page(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = admin(&pool, "ops@example.com").await;
    // The dummy courier has seven mappings.
    let mut seen = Vec::new();
    let mut pages = 0;
    let mut path = format!("{MAPPINGS}?provider_code=dummy&limit=3");
    loop {
        let reply = call(&app, Method::GET, &path, Some(&key), None).await;
        assert_eq!(reply.status, 200, "{:?}", reply.body);
        pages += 1;
        for item in reply.body["items"].as_array().unwrap() {
            seen.push(item["raw_status"].as_str().unwrap().to_string());
        }
        match reply.body["next_cursor"].as_str() {
            Some(cursor) => {
                path = format!("{MAPPINGS}?provider_code=dummy&limit=3&cursor={cursor}")
            }
            None => break,
        }
    }
    assert_eq!(seen.len(), 7, "every mapping once: {seen:?}");
    assert_eq!(pages, 3);
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(seen, sorted, "in order");
}
