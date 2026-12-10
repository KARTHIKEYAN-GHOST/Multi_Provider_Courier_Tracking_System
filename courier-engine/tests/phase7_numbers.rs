//! Phase 7.3: tracking numbers hold any printable text, and "not valid" is handled plainly.
//!
//! Couriers print numbers with spaces, brackets, slashes and in other scripts. Such a number
//! is stored as typed (ASCII letters upper-cased), two spellings of one number are one
//! shipment, a number the courier does not know is looked up again only a few times, and a
//! number of another shape than the courier's examples is asked about before it is sent.

mod common;

use axum::http::{Method, StatusCode};
use common::{app, call, count, get, user};
use courier_engine::{
    db,
    domain::tracking_number,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        polling::poll_due,
    },
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

async fn post(app: &axum::Router, key: &str, body: Value) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(body),
    )
    .await
}

async fn track(app: &axum::Router, key: &str, number: &str) -> common::Reply {
    post(
        app,
        key,
        json!({ "provider_code": "dummy", "tracking_number": number }),
    )
    .await
}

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

async fn answer(pool: &PgPool, job_id: Uuid, outcome: &str, events: Vec<Value>) {
    handle_event(
        pool,
        &result(job_id, outcome, events),
        Sender::Engine,
        POLICY,
    )
    .await
    .unwrap();
}

async fn latest_job(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY created_at DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Hours from now to the shipment's next lookup, rounded; None when none is planned.
async fn next_poll_in_hours(pool: &PgPool) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT round(extract(epoch FROM next_poll_at - clock_timestamp()) / 3600)::int8
           FROM shipments",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Makes the shipment's planned lookup due and runs the polling scheduler once.
async fn run_due_poll(pool: &PgPool) -> usize {
    sqlx::query(
        "UPDATE shipments SET next_poll_at = clock_timestamp() - interval '1 second'
          WHERE next_poll_at IS NOT NULL",
    )
    .execute(pool)
    .await
    .unwrap();
    poll_due(pool, 10).await.unwrap().started
}

// ----------------------------------------------------------------------------- any text

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_number_with_spaces_and_symbols_is_accepted_and_stored_literally(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let users_before = count_users(&pool).await;

    let reply = track(&app, &key, "  ab  12/34#56 (x) & co ").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["tracking_number"], "AB 12/34#56 (X) & CO");

    // A number that looks like SQL is only text: stored as typed, nothing else happens.
    let reply = track(&app, &key, "AB'; DROP TABLE users;--").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["tracking_number"], "AB'; DROP TABLE USERS;--");
    assert_eq!(count_users(&pool).await, users_before);

    let stored: Vec<String> =
        sqlx::query_scalar("SELECT tracking_number FROM shipments ORDER BY created_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stored, ["AB 12/34#56 (X) & CO", "AB'; DROP TABLE USERS;--"]);

    // Devanagari digits and a mark are kept unchanged.
    let reply = track(&app, &key, "क्र १२३४").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["tracking_number"], "क्र १२३४");
}

async fn count_users(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_number_names_the_rule_and_never_echoes_the_value(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    for (number, rule) in [
        ("SECRETVALUE\u{202e}1", "text-direction"),
        ("SECRETVALUE\u{200b}1", "invisible"),
        ("SECRETVALUE\n1", "line breaks"),
        ("SECRETVALUE\u{0}1", ""),
        ("", "must not be empty"),
        ("  ", "must not be empty"),
        ("!!!", "letter or a digit"),
    ] {
        let reply = track(&app, &key, number).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{number:?}");
        let text = reply.body.to_string();
        assert!(!text.contains("SECRETVALUE"), "{text}");
        assert!(
            reply.body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(rule),
            "{text}"
        );
    }
    let reply = track(&app, &key, &"A".repeat(101)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at most 100 characters")
    );
    assert_eq!(count(&pool, "shipments").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_spellings_of_one_number_are_one_shipment(pool: PgPool) {
    let (_, first) = user(&pool, "a@example.com").await;
    let (_, second) = user(&pool, "b@example.com").await;
    let app = app(&pool);

    assert_eq!(
        track(&app, &first, "AB 12").await.status,
        StatusCode::CREATED
    );
    let reply = track(&app, &second, "ab-12").await;
    assert_eq!(reply.status, StatusCode::CREATED);
    // The first spelling stays the stored one.
    assert_eq!(reply.body["tracking_number"], "AB 12");
    assert_eq!(count(&pool, "shipments").await, 1);
    assert_eq!(count(&pool, "tracking_jobs").await, 1);
    let key: String = sqlx::query_scalar("SELECT number_key FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(key, tracking_number::match_key("AB 12"));
}

/// Review of Phase 7.3 (hostile across organizations): a spelling the courier never found must
/// not be the only one ever sent for everybody. Another spelling arriving then is looked up
/// instead, with its own label; a shipment the courier has shown keeps its spelling.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_spelling_the_courier_never_found_gives_way_to_a_new_spelling(pool: PgPool) {
    let (_, first) = common::user_of(&pool, "a@one.example.com", "One").await;
    let (_, second) = common::user_of(&pool, "b@two.example.com", "Two").await;
    let app = app(&pool);
    track(&app, &first, "1-2-3-4-5-6-7-8 (AWB)").await;
    answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
    let reply = track(&app, &second, "12345678").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(count(&pool, "shipments").await, 1);
    let (number, kind, checks): (String, Option<String>, i32) =
        sqlx::query_as("SELECT tracking_number, number_type, not_found_checks FROM shipments")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((number.as_str(), kind, checks), ("12345678", None, 0));
    // Once the courier has shown it, a later spelling changes nothing.
    answer(
        &pool,
        latest_job(&pool).await,
        "SUCCESS",
        vec![json!({ "raw_status": "Booked", "occurred_at": "2026-11-24T10:00:00Z" })],
    )
    .await;
    let (_, third) = common::user_of(&pool, "c@three.example.com", "Three").await;
    track(&app, &third, "1234-5678").await;
    let number: String = sqlx::query_scalar("SELECT tracking_number FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(number, "12345678");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_spellings_sent_together_still_make_one_shipment(pool: PgPool) {
    let mut keys = Vec::new();
    for i in 0..8 {
        keys.push(user(&pool, &format!("u{i}@example.com")).await.1);
    }
    let app = app(&pool);
    let spellings = ["AB 12", "ab-12", "AB12", "a-b 1-2"];
    let calls = keys.iter().enumerate().map(|(i, key)| {
        let app = app.clone();
        let number = spellings[i % spellings.len()];
        async move { track(&app, key, number).await.status }
    });
    for status in futures_util::future::join_all(calls).await {
        assert_eq!(status, StatusCode::CREATED);
    }
    assert_eq!(count(&pool, "shipments").await, 1);
    assert_eq!(count(&pool, "tracking_requests").await, 8);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_is_taken_off_the_number_and_shown_and_sent_as_its_type(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(&app, &key, "IND-67101 (LR)").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["tracking_number"], "IND-67101");
    assert_eq!(reply.body["number_type"], "LR");
    let params: Value =
        sqlx::query_scalar("SELECT payload -> 'payload' -> 'params' FROM outbox_messages LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        params,
        json!({ "number_type": "LR", "person_waiting": true })
    );

    // "LR-123" may be the number itself: nothing is taken off, no type, no params.
    let reply = track(&app, &key, "LR-123").await;
    assert_eq!(reply.body["tracking_number"], "LR-123");
    assert!(reply.body.get("number_type").is_none());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn extra_numbers_with_symbols_are_kept_and_two_spellings_count_once(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = post(
        &app,
        &key,
        json!({ "provider_code": "dummy", "tracking_number": "MAIN 1",
                "extras": { "extra_tracking_numbers": ["IND 2/A (LR)", "ind-2/a", "X#3"] } }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let numbers: Vec<String> =
        sqlx::query_scalar("SELECT tracking_number FROM shipments ORDER BY tracking_number")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(numbers, ["IND 2/A", "MAIN 1", "X#3"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_row_written_without_a_key_gets_the_old_key_until_maintenance_rewrites_it(pool: PgPool) {
    let provider: Uuid = sqlx::query_scalar("SELECT id FROM providers WHERE code = 'dummy'")
        .fetch_one(&pool)
        .await
        .unwrap();
    for number in ["DUMMY-OK-1", "1Z999/AA.10_X", "AB-12"] {
        sqlx::query("INSERT INTO shipments (id, provider_id, tracking_number) VALUES ($1, $2, $3)")
            .bind(Uuid::now_v7())
            .bind(provider)
            .bind(number)
            .execute(&pool)
            .await
            .unwrap();
        let key: String =
            sqlx::query_scalar("SELECT number_key FROM shipments WHERE tracking_number = $1")
                .bind(number)
                .fetch_one(&pool)
                .await
                .unwrap();
        // The database's own key is the one before Phase 9 (A12): ASCII rules only.
        assert_eq!(key, tracking_number::legacy_key(number), "{number}");
    }
    // Maintenance writes the Engine's key (Phase 9, A12).
    courier_engine::services::retention::rekey_shipments(&pool, 500)
        .await
        .unwrap();
    for number in ["DUMMY-OK-1", "1Z999/AA.10_X", "AB-12"] {
        let (key, version): (String, i16) = sqlx::query_as(
            "SELECT number_key, number_key_version FROM shipments WHERE tracking_number = $1",
        )
        .bind(number)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (key.as_str(), version),
            (tracking_number::match_key(number).as_str(), 2),
            "{number}"
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_database_refuses_what_the_engine_never_stores(pool: PgPool) {
    let provider: Uuid = sqlx::query_scalar("SELECT id FROM providers WHERE code = 'dummy'")
        .fetch_one(&pool)
        .await
        .unwrap();
    for bad in [
        " AB",
        "AB ",
        "AB  1",
        "ab",
        "A\u{202e}B",
        "A\nB",
        "A\u{200b}B",
        "A\u{2065}B",
    ] {
        // What the database refuses, the Engine never accepts: never a 500 from an INSERT
        // (review of Phase 7.3: U+2065 is unassigned, yet in the refused block).
        assert!(
            tracking_number::parse(bad).map_or(true, |p| p.number != bad),
            "{bad:?} would be stored by the Engine"
        );
        let refused = sqlx::query(
            "INSERT INTO shipments (id, provider_id, tracking_number) VALUES ($1, $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(provider)
        .bind(bad)
        .execute(&pool)
        .await;
        assert!(refused.is_err(), "{bad:?} was stored");
    }
}

// ----------------------------------------------------------------------------- not found

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_number_the_courier_does_not_know_is_rechecked_three_times_then_no_more(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(&app, &key, "NOPE 1").await;
    let request_id = reply.body["id"].as_str().unwrap().to_string();

    for hours in [2, 6, 24] {
        answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
        assert_eq!(next_poll_in_hours(&pool).await, Some(hours));
        let view = get(&app, &format!("/v1/tracking-requests/{request_id}"), &key).await;
        assert_eq!(view.body["stage"], "number_not_found", "{}", view.body);
        let message = view.body["message"].as_str().unwrap();
        assert!(
            message.starts_with("Dummy Courier does not know number NOPE 1")
                || message.contains("does not know number NOPE 1"),
            "{message}"
        );
        assert!(message.contains("looked up again by itself"), "{message}");
        assert_eq!(run_due_poll(&pool).await, 1, "the re-check after {hours} h");
    }
    answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
    assert_eq!(next_poll_in_hours(&pool).await, None);
    let view = get(&app, &format!("/v1/tracking-requests/{request_id}"), &key).await;
    assert_eq!(view.body["stage"], "number_not_found");
    assert!(
        !view.body["message"]
            .as_str()
            .unwrap()
            .contains("again by itself")
    );
    // Even a planned lookup set by something else does not start one now.
    assert_eq!(run_due_poll(&pool).await, 0);
    assert_eq!(count(&pool, "tracking_jobs").await, 4);

    // Never retried, never a repair: the courier answered.
    assert_eq!(count(&pool, "repair_tasks").await, 0);
    let retrying: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tracking_jobs WHERE status = 'RETRYING'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retrying, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refresh_after_the_last_recheck_asks_once_more_and_a_success_resets_it(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(&app, &key, "LATE 1").await;
    let request_id = reply.body["id"].as_str().unwrap().to_string();
    for _ in 0..3 {
        answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
        run_due_poll(&pool).await;
    }
    answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
    assert_eq!(next_poll_in_hours(&pool).await, None);

    let refreshed = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{request_id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert!(refreshed.status.is_success(), "{}", refreshed.body);
    // Still not known: one more bounded re-check, a day later.
    answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
    assert_eq!(next_poll_in_hours(&pool).await, Some(24));

    run_due_poll(&pool).await;
    answer(
        &pool,
        latest_job(&pool).await,
        "SUCCESS",
        vec![
            json!({ "raw_status": "PKG_CREATED", "raw_description": "booked",
                     "occurred_at": "2026-11-22T08:00:00Z" }),
        ],
    )
    .await;
    let (checks, stopped): (i32, bool) =
        sqlx::query_as("SELECT not_found_checks, number_not_found_at IS NOT NULL FROM shipments")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((checks, stopped), (0, false));
    let view = get(&app, &format!("/v1/tracking-requests/{request_id}"), &key).await;
    assert_ne!(view.body["stage"], "number_not_found");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_shipment_the_courier_showed_before_is_not_counted_as_unknown(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    track(&app, &key, "SEEN 1").await;
    answer(
        &pool,
        latest_job(&pool).await,
        "SUCCESS",
        vec![
            json!({ "raw_status": "PKG_CREATED", "raw_description": "booked",
                     "occurred_at": "2026-11-22T08:00:00Z" }),
        ],
    )
    .await;
    run_due_poll(&pool).await;
    answer(&pool, latest_job(&pool).await, "NOT_FOUND", vec![]).await;
    let checks: i32 = sqlx::query_scalar("SELECT not_found_checks FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(checks, 0);
}

// ----------------------------------------------------------------------------- number format

async fn set_examples(pool: &PgPool, examples: &[&str]) {
    sqlx::query("UPDATE providers SET number_examples = $1 WHERE code = 'dummy'")
        .bind(examples)
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_number_of_another_shape_is_answered_409_with_the_example_and_nothing_is_stored(
    pool: PgPool,
) {
    set_examples(&pool, &["DUMMY-OK-1"]).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(&app, &key, "12345").await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert_eq!(reply.body["error"]["code"], "number_format");
    assert_eq!(reply.body["error"]["example"], "DUMMY-OK-1");
    let message = reply.body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("does not look like a Dummy Courier number"),
        "{message}"
    );
    assert!(message.contains("force=true"), "{message}");
    for table in ["shipments", "tracking_requests", "outbox_messages"] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }

    // A further number of another shape is asked about the same way.
    let reply = post(
        &app,
        &key,
        json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-2",
                "extras": { "extra_tracking_numbers": ["999"] } }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(count(&pool, "shipments").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn force_sends_a_number_of_another_shape_anyway(pool: PgPool) {
    set_examples(&pool, &["DUMMY-OK-1"]).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = post(
        &app(&pool),
        &key,
        json!({ "provider_code": "dummy", "tracking_number": "12345", "force": true }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_courier_without_examples_never_checks_the_shape(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = track(&app(&pool), &key, "anything / at all").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn spaces_dashes_and_case_do_not_change_the_shape(pool: PgPool) {
    set_examples(&pool, &["XY-1234-5678", "Q9"]).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    for number in ["ab 12345678", "CD-1234 5678", "z1"] {
        let reply = track(&app, &key, number).await;
        assert_eq!(
            reply.status,
            StatusCode::CREATED,
            "{number}: {}",
            reply.body
        );
    }
}
