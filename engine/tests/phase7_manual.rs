//! Phase 7.2: updates a user records by hand (what the courier said on the phone or at its
//! counter). They are the recording organization's own: never shown to another organization,
//! never the shared shipment's status, never a courier wording to map.

mod common;

use axum::{Router, http::Method};
use common::{app, call, get};
use courier_engine::{
    db,
    domain::ShipmentStatus,
    services::{mappings, onboarding, repairs},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn record(app: &Router, key: &str, request: &str, body: Value) -> common::Reply {
    call(
        app,
        Method::POST,
        &format!("/v1/tracking-requests/{request}/updates"),
        Some(key),
        Some(body),
    )
    .await
}

/// A user of `org` tracks `number` on the dummy courier: (request id, key).
async fn tracked(
    pool: &PgPool,
    app: &Router,
    email: &str,
    org: &str,
    number: &str,
) -> (String, String) {
    let (_, key) = common::user_of(pool, email, org).await;
    let reply = common::track(app, &key, number).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    (reply.id(), key)
}

fn hub() -> Value {
    json!({ "description": "Reached Chennai hub (phoned)", "status": "in_transit",
            "place": "Chennai", "occurred_at": "2026-12-08T10:00:00Z" })
}

async fn events(app: &Router, key: &str, request: &str) -> Vec<Value> {
    let reply = get(app, &format!("/v1/tracking-requests/{request}/events"), key).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    reply.body["items"].as_array().unwrap().clone()
}

async fn shipment_status(pool: &PgPool, number: &str) -> String {
    sqlx::query_scalar("SELECT current_status::text FROM shipments WHERE tracking_number = $1")
        .bind(number)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_owner_records_an_update_and_sees_it_in_the_history_and_the_status(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-1").await;
    let reply = record(&app, &key, &request, hub()).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["source"], "manual");
    assert_eq!(reply.body["recorded_by"], "u@acme.example.com");
    assert_eq!(reply.body["normalized_status"], "IN_TRANSIT");
    assert_eq!(reply.body["raw_status"], "IN_TRANSIT");
    assert_eq!(
        reply.body["raw_description"],
        "Reached Chennai hub (phoned)"
    );
    let history = events(&app, &key, &request).await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["source"], "manual");
    let view = get(&app, &format!("/v1/tracking-requests/{request}"), &key).await;
    assert_eq!(view.body["shipment_status"], "IN_TRANSIT");
    assert_eq!(view.body["last_event_at"], "2026-12-08T10:00:00Z");
    // The shared shipment itself is unchanged.
    assert_eq!(shipment_status(&pool, "MANUAL-1").await, "UNKNOWN");
    // Audited by ids, never by the words.
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_log WHERE action = 'tracking_request.manual_update'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!details.to_string().contains("Chennai"), "{details}");
    // A courier's own event says so too.
    common::add_event(&pool, "MANUAL-1", "Booked", "CREATED").await;
    let history = events(&app, &key, &request).await;
    assert!(
        history
            .iter()
            .any(|e| e["source"] == "courier" && e["recorded_by"].is_null())
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_org_admin_of_the_same_organization_may_record_one(pool: PgPool) {
    let app = app(&pool);
    let (request, _) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-2").await;
    let (_, admin) = common::org_admin_of(&pool, "boss@acme.example.com", "Acme").await;
    let reply = record(&app, &admin, &request, hub()).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["recorded_by"], "boss@acme.example.com");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn another_organizations_admin_gets_404(pool: PgPool) {
    // Hostile.
    let app = app(&pool);
    let (request, _) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-3").await;
    let (_, stranger) = common::org_admin_of(&pool, "boss@other.example.com", "Other").await;
    let (_, platform) = common::admin(&pool, "root@example.com").await;
    for key in [&stranger, &platform] {
        let reply = record(&app, key, &request, hub()).await;
        assert_eq!(reply.status, 404, "{:?}", reply.body);
    }
    let unknown = record(&app, &stranger, &Uuid::now_v7().to_string(), hub()).await;
    assert_eq!(unknown.status, 404);
    assert_eq!(
        unknown.body,
        record(&app, &stranger, &request, hub()).await.body
    );
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tracking_events WHERE source = 'manual'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_plain_user_of_the_same_organization_who_does_not_own_the_request_gets_404(pool: PgPool) {
    // Hostile.
    let app = app(&pool);
    let (request, _) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-4").await;
    let (_, colleague) = common::user_of(&pool, "c@acme.example.com", "Acme").await;
    let reply = record(&app, &colleague, &request, hub()).await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn another_organization_subscribed_to_the_same_public_shipment_never_sees_the_update_nor_its_status(
    pool: PgPool,
) {
    // Hostile: one organization's notes stay its own.
    let app = app(&pool);
    let (mine, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-5").await;
    let (theirs, other) = tracked(&pool, &app, "o@other.example.com", "Other", "MANUAL-5").await;
    let shipments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shipments WHERE tracking_number = 'MANUAL-5'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(shipments, 1, "one shared shipment");
    assert_eq!(
        record(
            &app,
            &key,
            &mine,
            json!({ "description": "DELIVERED to the neighbour", "status": "DELIVERED" })
        )
        .await
        .status,
        201
    );
    assert!(events(&app, &other, &theirs).await.is_empty());
    let view = get(&app, &format!("/v1/tracking-requests/{theirs}"), &other).await;
    assert_eq!(view.body["shipment_status"], "UNKNOWN");
    assert!(view.body["last_event_at"].is_null());
    let list = get(&app, "/v1/tracking-requests", &other).await;
    assert_eq!(list.body["items"][0]["shipment_status"], "UNKNOWN");
    // Their organization's admin does not see it either.
    let (_, other_admin) = common::org_admin_of(&pool, "boss@other.example.com", "Other").await;
    assert!(events(&app, &other_admin, &theirs).await.is_empty());
    // The recording organization's admin does.
    let (_, my_admin) = common::org_admin_of(&pool, "boss@acme.example.com", "Acme").await;
    assert_eq!(events(&app, &my_admin, &mine).await.len(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_manual_delivered_does_not_stop_the_couriers_polling(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-6").await;
    sqlx::query("UPDATE shipments SET next_poll_at = now() + interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    let reply = record(
        &app,
        &key,
        &request,
        json!({ "description": "they say it was delivered", "status": "DELIVERED" }),
    )
    .await;
    assert_eq!(reply.status, 201);
    let (status, terminal, next): (String, bool, bool) = sqlx::query_as(
        "SELECT current_status::text, terminal_at IS NOT NULL, next_poll_at IS NOT NULL
           FROM shipments WHERE tracking_number = 'MANUAL-6'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), terminal, next), ("UNKNOWN", false, true));
    // A courier result recomputes from the courier's events only.
    common::add_event(&pool, "MANUAL-6", "In transit", "IN_TRANSIT").await;
    let mut conn = pool.acquire().await.unwrap();
    let shipment: Uuid =
        sqlx::query_scalar("SELECT id FROM shipments WHERE tracking_number = 'MANUAL-6'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    courier_engine::services::events::recompute_shipment_status(&mut conn, shipment)
        .await
        .unwrap();
    assert_eq!(shipment_status(&pool, "MANUAL-6").await, "IN_TRANSIT");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_control_character_2001_characters_an_unknown_status_unknown_and_a_time_2_days_ahead_are_refused(
    pool: PgPool,
) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-7").await;
    let ahead = (time::OffsetDateTime::now_utc() + time::Duration::days(2))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    for (body, field) in [
        (
            json!({ "description": "line one\nline two" }),
            "description",
        ),
        (json!({ "description": "evil\u{1b}[2J" }), "description"),
        (json!({ "description": "right\u{202e}left" }), "description"),
        (json!({ "description": "x".repeat(2001) }), "description"),
        (json!({ "description": "   " }), "description"),
        (json!({ "description": "ok", "status": "LOST" }), "status"),
        (
            json!({ "description": "ok", "status": "UNKNOWN" }),
            "status",
        ),
        (json!({ "description": "ok", "place": "a\u{7}b" }), "place"),
        (
            json!({ "description": "ok", "place": "p".repeat(201) }),
            "place",
        ),
        (
            json!({ "description": "ok", "occurred_at": ahead }),
            "occurred_at",
        ),
        (
            json!({ "description": "ok", "occurred_at": "1990-01-01T00:00:00Z" }),
            "occurred_at",
        ),
        (
            json!({ "description": "ok", "occurred_at": "yesterday" }),
            "occurred_at",
        ),
    ] {
        let reply = record(&app, &key, &request, body.clone()).await;
        assert_eq!(reply.status, 422, "{body}: {:?}", reply.body);
        let text = reply.body.to_string();
        assert!(text.contains(field), "{field}: {text}");
        assert!(!text.contains("evil") && !text.contains("LOST"), "{text}");
    }
    let unknown_field = record(
        &app,
        &key,
        &request,
        json!({ "description": "ok", "organization_id": Uuid::now_v7() }),
    )
    .await;
    assert_eq!(unknown_field.status, 422);
    assert_eq!(
        record(
            &app,
            &key,
            &request,
            json!({ "description": "x".repeat(2000) })
        )
        .await
        .status,
        201
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_same_update_twice_is_stored_once(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-8").await;
    let first = record(&app, &key, &request, hub()).await;
    assert_eq!(first.status, 201);
    let again = record(&app, &key, &request, hub()).await;
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert_eq!(again.body["id"], first.body["id"]);
    assert_eq!(events(&app, &key, &request).await.len(), 1);
    // The same words from another organization on the shared shipment are its own event.
    let (theirs, other) = tracked(&pool, &app, "o@other.example.com", "Other", "MANUAL-8").await;
    assert_eq!(record(&app, &other, &theirs, hub()).await.status, 201);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_cancelled_request_takes_no_update(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-9").await;
    let cancelled = call(
        &app,
        Method::DELETE,
        &format!("/v1/tracking-requests/{request}"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 204);
    let reply = record(&app, &key, &request, hub()).await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "request_not_active");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_request_holds_at_most_500_updates(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-10").await;
    let first = record(&app, &key, &request, json!({ "description": "update 0" })).await;
    assert_eq!(first.status, 201);
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, raw_description,
                                      normalized_status, occurred_at, dedupe_key, source,
                                      recorded_by, organization_id, request_id)
         SELECT gen_random_uuid(), e.shipment_id, 'NOTE', 'filler ' || n, 'UNKNOWN', now(),
                'filler:' || n, 'manual', e.recorded_by, e.organization_id, e.request_id
           FROM tracking_events e, generate_series(1, 499) n
          WHERE e.source = 'manual'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let reply = record(
        &app,
        &key,
        &request,
        json!({ "description": "one too many" }),
    )
    .await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "too_many_updates");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_mapping_change_does_not_rewrite_a_manual_event(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-11").await;
    // A user's update whose raw wording equals a courier wording being mapped.
    assert_eq!(
        record(&app, &key, &request, json!({ "description": "a note" }))
            .await
            .status,
        201
    );
    common::add_event(&pool, "MANUAL-11", "NOTE", "UNKNOWN").await;
    mappings::set_mapping(&pool, "dummy", "NOTE", ShipmentStatus::Delivered, "admin")
        .await
        .unwrap();
    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT source, normalized_status::text FROM tracking_events ORDER BY source",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        statuses,
        vec![
            ("courier".to_string(), "DELIVERED".to_string()),
            ("manual".to_string(), "UNKNOWN".to_string())
        ]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_manual_status_never_appears_among_unmapped_wordings(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-12").await;
    assert_eq!(
        record(
            &app,
            &key,
            &request,
            json!({ "description": "called them, no news" })
        )
        .await
        .status,
        201
    );
    let unmapped = mappings::list_unmapped(&pool, None).await.unwrap();
    assert!(unmapped.is_empty(), "{unmapped:?}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn manual_events_are_not_counted_as_found_for_a_repair_trial(pool: PgPool) {
    let app = app(&pool);
    let (request, key) = tracked(&pool, &app, "u@acme.example.com", "Acme", "MANUAL-13").await;
    tracked(&pool, &app, "v@acme.example.com", "Acme", "MANUAL-14").await;
    common::complete_all_jobs(&pool).await;
    assert_eq!(record(&app, &key, &request, hub()).await.status, 201);
    common::add_event(&pool, "MANUAL-14", "In transit", "IN_TRANSIT").await;
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, request)
         VALUES ($1, 'repair', 'dummy', '0.1.0', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let numbers: Vec<&str> = task
        .trial_numbers
        .iter()
        .map(|n| n.tracking_number.as_str())
        .collect();
    assert_eq!(numbers, ["MANUAL-14"], "only what the courier showed");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_manual_update_on_a_no_online_tracking_courier_shows_as_its_status(pool: PgPool) {
    let app = app(&pool);
    let (_, admin) = common::org_admin_of(&pool, "boss@acme.example.com", "Acme").await;
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": "Phone Only", "tracking_url": "https://phoneonly.example/" })),
    )
    .await;
    assert_eq!(added.status, 202);
    onboarding::mark_no_tracking_by_admin(&pool, "phoneonly", None, None)
        .await
        .unwrap();
    let (_, key) = common::user_of(&pool, "u@acme.example.com", "Acme").await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(json!({ "provider_code": "phoneonly", "tracking_number": "PO 77" })),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let request = reply.id();
    let recorded = record(
        &app,
        &key,
        &request,
        json!({ "description": "out for delivery, says the counter", "status": "OUT_FOR_DELIVERY" }),
    )
    .await;
    assert_eq!(recorded.status, 201);
    let view = get(&app, &format!("/v1/tracking-requests/{request}"), &key).await;
    assert_eq!(view.body["shipment_status"], "OUT_FOR_DELIVERY");
    assert_eq!(view.body["stage"], "no_online_tracking");
}
