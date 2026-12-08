//! Phase 9, the courier's data: default checking of AI-built couriers (A2), dates without a
//! time or without any date (A3 + A4), reworded and withdrawn events (A6), the courier's newest
//! wording (A9), number keys and zero padding (A12), check digits (A13), personal data in a
//! courier's text (A15) and a phone number or e-mail given as the number (A16).

mod common;

use axum::{Router, http::Method};
use common::{app, call, get};
use courier_engine::{
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Handled, Sender, handle_event},
        retention,
    },
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

fn result(job_id: Uuid, outcome: &str, events: Vec<Value>) -> Vec<u8> {
    let execution_id = Uuid::now_v7();
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": execution_id, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
        "outcome": outcome,
    });
    if outcome == "SUCCESS" {
        payload["events"] = json!(events);
        payload["raw_response"] =
            json!({ "content_type": "application/json", "body": { "execution": execution_id } });
        payload["metrics"] = json!({ "duration_ms": 200 });
    }
    json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

async fn answer(pool: &PgPool, outcome: &str, events: Vec<Value>) -> Handled {
    let job = latest_job(pool).await;
    handle_event(pool, &result(job, outcome, events), Sender::Engine, POLICY)
        .await
        .unwrap()
}

async fn latest_job(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY created_at DESC, id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn track(app: &Router, key: &str, number: &str) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(json!({ "provider_code": "dummy", "tracking_number": number, "force": true })),
    )
    .await
}

/// A lookup the user asks for: a new job to answer.
async fn refresh(app: &Router, key: &str, id: &str) {
    let reply = call(
        app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(key),
        None,
    )
    .await;
    assert!(
        reply.status == 202 || reply.status == 200,
        "{:?}",
        reply.body
    );
}

fn event(raw_status: &str, at: &str) -> Value {
    json!({ "raw_status": raw_status, "occurred_at": at })
}

async fn status(app: &Router, key: &str, id: &str) -> Value {
    get(app, &format!("/v1/tracking-requests/{id}"), key)
        .await
        .body
}

async fn history(app: &Router, key: &str, id: &str) -> Vec<Value> {
    get(app, &format!("/v1/tracking-requests/{id}/events"), key)
        .await
        .body["items"]
        .as_array()
        .unwrap()
        .clone()
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The dummy courier, checked by itself every 30 minutes (some tests need a schedule).
async fn polled(pool: &PgPool) {
    exec(
        pool,
        "UPDATE providers SET poll_interval_ms = 1800000, poll_max_interval_ms = 7200000
          WHERE code = 'dummy'",
    )
    .await;
}

// ----------------------------------------------------------------------------- A2

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_ai_built_courier_is_checked_every_2_hours_after_its_first_lookup(pool: PgPool) {
    exec(
        &pool,
        "UPDATE providers SET poll_interval_ms = 0, poll_max_interval_ms = 0 WHERE code = 'dummy'",
    )
    .await;
    // What the generated migration does (ai_repair/scaffold.py, A2): only an unset interval.
    exec(
        &pool,
        "UPDATE providers SET
             poll_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 7200000 ELSE poll_interval_ms END,
             poll_max_interval_ms = CASE WHEN poll_interval_ms = 0 THEN 43200000
                                         ELSE poll_max_interval_ms END,
             poll_give_up_days = CASE WHEN poll_interval_ms = 0 THEN 45 ELSE poll_give_up_days END
          WHERE code = 'dummy'",
    )
    .await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    track(&app, &key, "DUMMY-2H").await;
    let hours: i64 = scalar(
        &pool,
        "SELECT round(extract(epoch FROM next_poll_at - clock_timestamp()) / 3600)::int8
           FROM shipments",
    )
    .await;
    assert_eq!(hours, 2);
    let (max, days): (i32, i32) = sqlx::query_as(
        "SELECT poll_max_interval_ms, poll_give_up_days FROM providers WHERE code = 'dummy'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((max, days), (43_200_000, 45));
}

// ----------------------------------------------------------------------------- A3 + A4

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_date_only_delivered_after_a_timed_out_for_delivery_of_the_same_day_sets_delivered(
    pool: PgPool,
) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-DATE").await.id();
    answer(
        &pool,
        "SUCCESS",
        vec![event("PKG_OUT_FOR_DELIVERY", "2026-11-25T10:00:00Z")],
    )
    .await;
    refresh(&app, &key, &id).await;
    // 25 November, no time: its local midnight (IST), a whole minute.
    let delivered = json!({ "raw_status": "PKG_DELIVERED", "occurred_at": "2026-11-24T18:30:00Z",
                            "time_precision": "date" });
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("PKG_OUT_FOR_DELIVERY", "2026-11-25T10:00:00Z"),
            delivered,
        ],
    )
    .await;
    assert_eq!(
        status(&app, &key, &id).await["shipment_status"],
        "DELIVERED"
    );
    let precisions: Vec<String> = history(&app, &key, &id)
        .await
        .iter()
        .map(|e| e["time_precision"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(precisions, ["exact", "date"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_undated_status_sets_the_status_and_is_stored_once_over_three_lookups(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-UNDATED").await.id();
    for (n, at) in [
        "2026-11-24T10:00:00Z",
        "2026-11-24T11:00:00Z",
        "2026-11-24T12:07:13Z",
    ]
    .iter()
    .enumerate()
    {
        if n > 0 {
            refresh(&app, &key, &id).await;
        }
        let undated = json!({ "raw_status": "PKG_IN_TRANSIT", "occurred_at": at,
                              "time_precision": "none" });
        answer(&pool, "SUCCESS", vec![undated]).await;
    }
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM tracking_events").await,
        1
    );
    assert_eq!(
        status(&app, &key, &id).await["shipment_status"],
        "IN_TRANSIT"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exact_event_keeps_its_old_dedupe_key(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    track(&app, &key, "DUMMY-KEY").await;
    let mut placed = event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z");
    placed["raw_description"] = json!("Departed");
    placed["location"] = json!({ "city": "Chennai" });
    answer(&pool, "SUCCESS", vec![placed]).await;
    let same: bool = sqlx::query_scalar(
        "SELECT dedupe_key = tracking_event_key(raw_status, occurred_at, raw_description, location)
           FROM tracking_events",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(same);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_date_only_event_with_seconds_or_an_unknown_precision_is_refused(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-BADDATE").await;
    for bad in [
        json!({ "raw_status": "X", "occurred_at": "2026-11-24T18:30:05Z", "time_precision": "date" }),
        json!({ "raw_status": "X", "occurred_at": "2026-11-24T18:30:00Z", "time_precision": "hour" }),
    ] {
        let handled = answer(&pool, "SUCCESS", vec![bad]).await;
        assert!(matches!(handled, Handled::Rejected(_)), "{handled:?}");
    }
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM tracking_events").await,
        0
    );
}

// ----------------------------------------------------------------------------- A6

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reworded_event_updates_the_stored_one_instead_of_adding_a_copy(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-REWORD").await.id();
    let mut first = event("In Transit - Mumbai Hub", "2026-11-24T10:00:30Z");
    first["location"] = json!({ "city": "Mumbai" });
    answer(&pool, "SUCCESS", vec![first]).await;
    refresh(&app, &key, &id).await;
    let mut second = event("IN TRANSIT, MUMBAI HUB", "2026-11-24T10:00:59Z");
    second["location"] = json!({ "city": "Mumbai", "raw": "Hub 4" });
    answer(&pool, "SUCCESS", vec![second]).await;
    let events = history(&app, &key, &id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["raw_status"], "IN TRANSIT, MUMBAI HUB");
    assert_eq!(events[0]["location"]["raw"], "Hub 4");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_different_events_at_the_same_minute_are_both_kept(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-TWO").await.id();
    // Hostile against over-merging: other words at one minute, and the same words at two hubs
    // in one answer.
    let mut hub_a = event("Arrived at hub", "2026-11-24T10:00:00Z");
    hub_a["location"] = json!({ "city": "Pune" });
    let mut hub_b = event("Arrived at hub", "2026-11-24T10:00:20Z");
    hub_b["location"] = json!({ "city": "Nagpur" });
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("Bagged", "2026-11-24T10:00:00Z"),
            event("Manifested", "2026-11-24T10:00:00Z"),
            hub_a,
            hub_b,
        ],
    )
    .await;
    assert_eq!(history(&app, &key, &id).await.len(), 4);
}

/// A, then B (Delivered), in the first answer.
async fn two_events(pool: &PgPool, app: &Router, key: &str) -> String {
    let id = track(app, key, "DUMMY-WITHDRAW").await.id();
    answer(
        pool,
        "SUCCESS",
        vec![
            event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z"),
            event("PKG_DELIVERED", "2026-11-24T11:00:00Z"),
        ],
    )
    .await;
    id
}

fn withdrawn(events: &[Value]) -> Vec<bool> {
    events
        .iter()
        .map(|e| e["withdrawn"].as_bool().unwrap())
        .collect()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_event_missing_from_two_answers_is_withdrawn_and_leaves_the_status(pool: PgPool) {
    polled(&pool).await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = two_events(&pool, &app, &key).await;
    assert_eq!(
        status(&app, &key, &id).await["shipment_status"],
        "DELIVERED"
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM shipments WHERE next_poll_at IS NULL"
        )
        .await,
        1,
        "a delivered shipment is not checked again"
    );
    // One answer without it withdraws nothing.
    refresh(&app, &key, &id).await;
    answer(
        &pool,
        "SUCCESS",
        vec![event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z")],
    )
    .await;
    assert_eq!(withdrawn(&history(&app, &key, &id).await), [false, false]);
    assert_eq!(
        status(&app, &key, &id).await["shipment_status"],
        "DELIVERED"
    );
    // The second does.
    refresh(&app, &key, &id).await;
    answer(
        &pool,
        "SUCCESS",
        vec![event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z")],
    )
    .await;
    assert_eq!(withdrawn(&history(&app, &key, &id).await), [false, true]);
    let view = status(&app, &key, &id).await;
    assert_eq!(view["shipment_status"], "IN_TRANSIT");
    // A withdrawn Delivered restarts checking.
    assert!(!view["next_check_at"].is_null(), "{view:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_missing_answer_then_a_not_found_or_an_empty_answer_withdraws_nothing(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = two_events(&pool, &app, &key).await;
    refresh(&app, &key, &id).await;
    answer(
        &pool,
        "SUCCESS",
        vec![event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z")],
    )
    .await;
    // Neither "not found" nor an answer without events counts as "it is gone".
    refresh(&app, &key, &id).await;
    answer(&pool, "NOT_FOUND", vec![]).await;
    refresh(&app, &key, &id).await;
    answer(&pool, "SUCCESS", vec![]).await;
    assert_eq!(withdrawn(&history(&app, &key, &id).await), [false, false]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn events_older_than_the_answers_oldest_are_never_withdrawn(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-TRIM").await.id();
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("PKG_CREATED", "2026-11-24T09:00:00Z"),
            event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z"),
            event("PKG_OUT_FOR_DELIVERY", "2026-11-24T11:00:00Z"),
        ],
    )
    .await;
    // The courier now shows only its newest event (it trims its history).
    for _ in 0..3 {
        refresh(&app, &key, &id).await;
        answer(
            &pool,
            "SUCCESS",
            vec![event("PKG_OUT_FOR_DELIVERY", "2026-11-24T11:00:00Z")],
        )
        .await;
    }
    assert_eq!(
        withdrawn(&history(&app, &key, &id).await),
        [false, false, false]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_reappearing_event_is_restored(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = two_events(&pool, &app, &key).await;
    for _ in 0..2 {
        refresh(&app, &key, &id).await;
        answer(
            &pool,
            "SUCCESS",
            vec![event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z")],
        )
        .await;
    }
    assert_eq!(withdrawn(&history(&app, &key, &id).await), [false, true]);
    refresh(&app, &key, &id).await;
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z"),
            event("PKG_DELIVERED", "2026-11-24T11:00:00Z"),
        ],
    )
    .await;
    assert_eq!(withdrawn(&history(&app, &key, &id).await), [false, false]);
    assert_eq!(
        status(&app, &key, &id).await["shipment_status"],
        "DELIVERED"
    );
}

// ----------------------------------------------------------------------------- A9

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_view_carries_courier_says_and_an_unclassified_newest_wording_is_named(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-SAYS").await.id();
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z"),
            event("Held at customs", "2026-11-24T11:00:00Z"),
        ],
    )
    .await;
    let view = status(&app, &key, &id).await;
    assert_eq!(view["shipment_status"], "IN_TRANSIT");
    assert_eq!(view["courier_says"]["raw_status"], "Held at customs");
    assert_eq!(view["courier_says"]["classified"], false);
    let message = view["message"].as_str().unwrap();
    assert!(
        message.contains("says \"Held at customs\" (not yet classified)."),
        "{message}"
    );
    // A classified newest wording is not repeated.
    refresh(&app, &key, &id).await;
    answer(
        &pool,
        "SUCCESS",
        vec![
            event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z"),
            event("Held at customs", "2026-11-24T11:00:00Z"),
            event("PKG_DELIVERED", "2026-11-24T12:00:00Z"),
        ],
    )
    .await;
    let view = status(&app, &key, &id).await;
    assert_eq!(view["courier_says"]["classified"], true);
    assert!(
        !view["message"]
            .as_str()
            .unwrap()
            .contains("not yet classified")
    );
}

// ----------------------------------------------------------------------------- A12

#[sqlx::test(migrator = "MIGRATOR")]
async fn old_keys_are_rewritten_by_maintenance_and_two_spellings_then_find_one_shipment(
    pool: PgPool,
) {
    // A shipment stored before Phase 9: the database's key keeps the slash.
    exec(
        &pool,
        "INSERT INTO shipments (id, provider_id, tracking_number)
         SELECT gen_random_uuid(), id, 'AB/1234' FROM providers WHERE code = 'dummy'",
    )
    .await;
    assert_eq!(
        retention::rekey_shipments(&pool, 500).await.unwrap(),
        1,
        "rewritten once"
    );
    assert_eq!(retention::rekey_shipments(&pool, 500).await.unwrap(), 0);
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    for spelling in ["AB1234", "ab-12 34", "ＡＢ１２３４"] {
        let reply = track(&app, &key, spelling).await;
        assert!(
            reply.status == 201 || reply.status == 200,
            "{:?}",
            reply.body
        );
    }
    assert_eq!(scalar(&pool, "SELECT count(*) FROM shipments").await, 1);
}

/// The dummy courier's numbers are nine digits (its examples).
async fn nine_digit_examples(pool: &PgPool) {
    exec(
        pool,
        "UPDATE providers SET number_examples = '{000004521,000001234}' WHERE code = 'dummy'",
    )
    .await;
}

async fn sent_numbers(pool: &PgPool) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT payload->'payload'->>'tracking_number',
                COALESCE((payload->'payload'->'params'->>'padded')::boolean, false)
           FROM outbox_messages WHERE message_type = 'job.track' ORDER BY created_at, message_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_short_number_at_a_courier_with_9_digit_examples_is_retried_once_padded(pool: PgPool) {
    nine_digit_examples(&pool).await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "4521").await.id();
    answer(&pool, "NOT_FOUND", vec![]).await;
    assert_eq!(
        sent_numbers(&pool).await,
        [("4521".to_string(), false), ("000004521".to_string(), true)]
    );
    // The padded lookup answers: its spelling is the one asked from now on.
    answer(
        &pool,
        "SUCCESS",
        vec![event("PKG_IN_TRANSIT", "2026-11-24T10:00:00Z")],
    )
    .await;
    let view = status(&app, &key, &id).await;
    assert_eq!(view["looked_up_as"], "000004521");
    assert_eq!(view["tracking_number"], "4521", "stored as typed");
    refresh(&app, &key, &id).await;
    assert_eq!(
        sent_numbers(&pool).await[2],
        ("000004521".to_string(), false)
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_number_with_a_letter_is_never_padded(pool: PgPool) {
    nine_digit_examples(&pool).await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    for number in ["A4521", "4521-B"] {
        track(&app, &key, number).await;
        answer(&pool, "NOT_FOUND", vec![]).await;
    }
    assert_eq!(scalar(&pool, "SELECT count(*) FROM tracking_jobs").await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn padding_is_tried_once_only(pool: PgPool) {
    nine_digit_examples(&pool).await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "4521").await.id();
    answer(&pool, "NOT_FOUND", vec![]).await;
    // The padded lookup is not known either: no third spelling, and one "not found" counted.
    answer(&pool, "NOT_FOUND", vec![]).await;
    assert_eq!(scalar(&pool, "SELECT count(*) FROM tracking_jobs").await, 2);
    assert_eq!(
        scalar(&pool, "SELECT not_found_checks::int8 FROM shipments").await,
        1
    );
    refresh(&app, &key, &id).await;
    answer(&pool, "NOT_FOUND", vec![]).await;
    assert_eq!(scalar(&pool, "SELECT count(*) FROM tracking_jobs").await, 3);
    assert_eq!(
        sent_numbers(&pool).await.last().unwrap().0,
        "4521",
        "asked as typed again"
    );
}

// ----------------------------------------------------------------------------- A13

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_wrong_check_digit_is_a_warning_and_the_request_is_created(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let wrong = track(&app, &key, "RR473124828GB").await;
    assert_eq!(wrong.status, 201, "{:?}", wrong.body);
    assert_eq!(wrong.body["warnings"][0]["code"], "check_digit");
    assert_eq!(
        wrong.body["warnings"][0]["message"],
        "the check digit of this postal (UPU) number does not match: check the number for a typo"
    );
    let right = track(&app, &key, "RR473124829GB").await;
    assert_eq!(right.status, 201);
    assert!(right.body.get("warnings").is_none(), "{:?}", right.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_not_found_ups_shaped_number_at_another_courier_says_what_it_looks_like(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "1Z999AA10123456784").await.id();
    answer(&pool, "NOT_FOUND", vec![]).await;
    let view = status(&app, &key, &id).await;
    assert_eq!(view["stage"], "number_not_found");
    assert!(
        view["message"]
            .as_str()
            .unwrap()
            .contains("This number looks like a UPS number."),
        "{view:?}"
    );
}

// ----------------------------------------------------------------------------- A15 + A16

const PERSONAL: &str = "Delivered to Ravi Kumar, ph 9876543210";

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_organization_on_a_public_shipment_sees_the_masked_text(pool: PgPool) {
    let (_, a) = common::user_of(&pool, "a@one.example.com", "One").await;
    let (_, b) = common::user_of(&pool, "b@two.example.com", "Two").await;
    let app = app(&pool);
    track(&app, &a, "DUMMY-MASK").await;
    let id_b = track(&app, &b, "DUMMY-MASK").await.id();
    assert_eq!(scalar(&pool, "SELECT count(*) FROM shipments").await, 1);
    let mut delivered = event("OTP 482913 shared", "2026-11-24T10:00:00Z");
    delivered["raw_description"] = json!(PERSONAL);
    delivered["location"] = json!({ "city": "Chennai", "raw": "handed to Anita at gate" });
    answer(&pool, "SUCCESS", vec![delivered]).await;
    let events = history(&app, &b, &id_b).await;
    assert_eq!(events[0]["raw_status"], "OTP [code] shared");
    assert_eq!(
        events[0]["raw_description"],
        "Delivered to [name], ph [phone]"
    );
    assert_eq!(events[0]["location"]["raw"], "handed to [name] at gate");
    assert_eq!(events[0]["location"]["city"], "Chennai");
    // Nothing of it is stored anywhere unmasked.
    let stored: String = sqlx::query_scalar("SELECT row_to_json(e)::text FROM tracking_events e")
        .fetch_one(&pool)
        .await
        .unwrap();
    for secret in ["Ravi", "9876543210", "482913", "Anita"] {
        assert!(!stored.contains(secret), "{secret} in {stored}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_phone_number_is_tracked_in_a_private_shipment_that_keeps_the_couriers_text(
    pool: PgPool,
) {
    let org = common::organization(&pool, "One").await;
    let (_, a) = common::user_of(&pool, "a@one.example.com", "One").await;
    let app = app(&pool);
    let reply = track(&app, &a, "98765 43210").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["number_type"], "PHONE");
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, format!("priv:org:{org}"));
    let mut delivered = event("Delivered", "2026-11-24T10:00:00Z");
    delivered["raw_description"] = json!(PERSONAL);
    answer(&pool, "SUCCESS", vec![delivered]).await;
    let events = history(&app, &a, &reply.id()).await;
    assert_eq!(
        events[0]["raw_description"], PERSONAL,
        "its one organization's own"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_same_phone_from_another_organization_makes_another_shipment_and_sees_nothing_of_the_first(
    pool: PgPool,
) {
    let (_, a) = common::user_of(&pool, "a@one.example.com", "One").await;
    let (_, b) = common::user_of(&pool, "b@two.example.com", "Two").await;
    // A platform admin has no organization: their private shipment is their own.
    let (_, alone) = common::admin(&pool, "solo@example.com").await;
    let app = app(&pool);
    let id_a = track(&app, &a, "+91 98765 43210").await.id();
    let mut seen = event("Delivered", "2026-11-24T10:00:00Z");
    seen["raw_description"] = json!("left with the neighbour");
    answer(&pool, "SUCCESS", vec![seen]).await;
    let id_b = track(&app, &b, "+91 98765 43210").await.id();
    let id_alone = track(&app, &alone, "ravi@example.com").await;
    assert_eq!(id_alone.body["number_type"], "EMAIL");
    assert_eq!(scalar(&pool, "SELECT count(*) FROM shipments").await, 3);
    assert!(history(&app, &b, &id_b).await.is_empty());
    assert_ne!(
        status(&app, &b, &id_b).await["shipment_status"],
        "DELIVERED"
    );
    // Nor can one organization read the other's request.
    assert_eq!(
        get(&app, &format!("/v1/tracking-requests/{id_a}"), &b)
            .await
            .status,
        404
    );
    let scopes: Vec<String> =
        sqlx::query_scalar("SELECT access_scope FROM shipments ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(scopes[0].starts_with("priv:org:") && scopes[1].starts_with("priv:org:"));
    assert!(scopes[2].starts_with("priv:user:"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_lr_that_is_all_digits_stays_an_lr_and_is_shared(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let reply = track(&app(&pool), &key, "LR 9876543210").await;
    assert_eq!(reply.body["number_type"], "LR");
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, "public");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_unmapped_list_never_holds_a_phone_number(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let app = app(&pool);
    track(&app, &key, "DUMMY-UNMAPPED").await;
    answer(
        &pool,
        "SUCCESS",
        vec![event("Call 9876543210 to rebook", "2026-11-24T10:00:00Z")],
    )
    .await;
    let listed = get(&app, "/v1/status-mappings/unmapped", &admin).await;
    let text = listed.body.to_string();
    assert!(text.contains("Call [phone] to rebook"), "{text}");
    assert!(!text.contains("9876543210"), "{text}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stored_events_are_masked_once_by_maintenance_and_a_twin_is_dropped(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-OLD").await;
    // Two events stored before Phase 9 that become one once masked.
    exec(
        &pool,
        "INSERT INTO tracking_events (id, shipment_id, raw_status, raw_description,
                                      normalized_status, occurred_at, dedupe_key)
         SELECT gen_random_uuid(), s.id, 'Delivered', d, 'UNKNOWN', '2026-11-24T10:00:00Z',
                tracking_event_key('Delivered', '2026-11-24T10:00:00Z', d, NULL)
           FROM shipments s,
                (VALUES ('Delivered to Ravi'), ('Delivered to Anita')) v(d)",
    )
    .await;
    assert_eq!(retention::mask_stored_events(&pool, 500).await.unwrap(), 2);
    let left: Vec<(String, i16)> =
        sqlx::query_as("SELECT raw_description, masked_version FROM tracking_events")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(left, [("Delivered to [name]".to_string(), 1)]);
    assert_eq!(retention::mask_stored_events(&pool, 500).await.unwrap(), 0);
}

/// Review of Phase 9: an event stored before masking existed is masked before a new answer is
/// matched against it. Otherwise the masked answer matched neither key, was stored a second
/// time, and the old one was withdrawn as missing.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_old_unmasked_event_is_found_again_by_the_masked_answer_not_doubled(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-OLDER").await.id();
    exec(
        &pool,
        "INSERT INTO tracking_events (id, shipment_id, raw_status, raw_description,
                                      normalized_status, occurred_at, dedupe_key, match_key)
         SELECT gen_random_uuid(), s.id, 'Delivered to Ramesh 9876543210', NULL, 'UNKNOWN',
                '2026-11-24T10:00:00Z',
                tracking_event_key('Delivered to Ramesh 9876543210', '2026-11-24T10:00:00Z',
                                   NULL, NULL),
                event_match_key('Delivered to Ramesh 9876543210', NULL,
                                '2026-11-24T10:00:00Z', 'exact')
           FROM shipments s",
    )
    .await;
    for _ in 0..3 {
        answer(
            &pool,
            "SUCCESS",
            vec![event(
                "Delivered to Ramesh 9876543210",
                "2026-11-24T10:00:00Z",
            )],
        )
        .await;
        refresh(&app, &key, &id).await;
    }
    let events = history(&app, &key, &id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["raw_status"], "Delivered to [name] [phone]");
    assert_eq!(withdrawn(&events), [false]);
}

/// Review of Phase 9: a courier whose own numbers are 10 digits gets a bare 10-digit number as
/// a tracking number, shared like any other, not as a phone number kept private.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_ten_digit_number_at_a_courier_with_ten_digit_examples_is_a_tracking_number(
    pool: PgPool,
) {
    exec(
        &pool,
        "UPDATE providers SET number_examples = '{7000000001,7000000002}' WHERE code = 'dummy'",
    )
    .await;
    let (_, key) = common::user(&pool, "a@example.com").await;
    let reply = track(&app(&pool), &key, "7012345678").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert!(reply.body.get("number_type").is_none_or(Value::is_null));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT access_scope FROM shipments")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "public"
    );
    // Written with a country code, it stays a phone number.
    let reply = track(&app(&pool), &key, "+91 70123 45679").await;
    assert_eq!(reply.body["number_type"], "PHONE");
}
