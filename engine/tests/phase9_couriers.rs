//! Phase 9, couriers: a site that stops answering pauses its courier (the breaker, A17), a
//! bot-protection page pauses it for a day or ends its build (A19), a courier that closed its
//! tracking is retired (A17), and a phone number is never used to build a courier (A16).

mod common;

use axum::{Router, http::Method};
use common::{admin, app, call, call_with_claim, get, org_admin, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        breaker,
        close_attempt::RetryPolicy,
        events::{Handled, Sender, handle_event},
        polling::poll_due,
        repairs::{self, Finish},
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

fn identity(job_id: Uuid) -> Value {
    json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
    })
}

fn envelope(payload: Value) -> Vec<u8> {
    json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

async fn latest_job(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY created_at DESC, id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn fail(pool: &PgPool, class: &str, message: &str) {
    let mut payload = identity(latest_job(pool).await);
    payload["outcome"] = json!("FAILURE");
    payload["error"] = json!({ "class": class, "message": message, "retryable": false });
    assert_eq!(
        handle_event(pool, &envelope(payload), Sender::Engine, POLICY)
            .await
            .unwrap(),
        Handled::Processed
    );
}

async fn succeed(pool: &PgPool) {
    let mut payload = identity(latest_job(pool).await);
    payload["outcome"] = json!("SUCCESS");
    payload["events"] =
        json!([{ "raw_status": "PKG_IN_TRANSIT", "occurred_at": "2026-11-24T10:00:00Z" }]);
    payload["raw_response"] = json!({ "content_type": "application/json", "body": {} });
    handle_event(pool, &envelope(payload), Sender::Engine, POLICY)
        .await
        .unwrap();
}

async fn refresh(app: &Router, key: &str, id: &str) -> common::Reply {
    call(
        app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(key),
        None,
    )
    .await
}

/// (level, hours from now to the breaker's end, rounded).
async fn breaker_state(pool: &PgPool) -> (i32, Option<i64>) {
    sqlx::query_as(
        "SELECT breaker_level,
                round(extract(epoch FROM breaker_until - clock_timestamp()) / 3600)::int8
           FROM providers WHERE code = 'dummy'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Five timeouts: three of shipment A (asked for by `key`), two of shipment B (asked for by a
/// user of another organization). Returns their request ids.
async fn five_timeouts(pool: &PgPool, app: &Router, key: &str) -> (String, String) {
    let (_, other) = common::user_of(pool, "b@other.example.com", "Other organization").await;
    let a = track(app, key, "DUMMY-A").await.id();
    fail(pool, "NETWORK_TIMEOUT", "ReadTimeout").await;
    refresh(app, key, &a).await;
    fail(pool, "NETWORK_TIMEOUT", "ReadTimeout").await;
    let b = track(app, &other, "DUMMY-B").await.id();
    fail(pool, "HTTP_5XX", "the provider answered HTTP 502").await;
    refresh(app, &other, &b).await;
    fail(pool, "NETWORK_CONNECT", "ConnectError").await;
    refresh(app, key, &a).await;
    fail(pool, "RATE_LIMITED", "slow down").await;
    (a, b)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn five_timeouts_on_two_shipments_open_the_breaker_for_an_hour(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let (a, _) = five_timeouts(&pool, &app, &key).await;
    assert_eq!(breaker_state(&pool).await, (1, Some(1)));
    // A refresh is answered plainly, with when.
    let refused = refresh(&app, &key, &a).await;
    assert_eq!(refused.status, 409);
    assert_eq!(refused.body["error"]["code"], "courier_unreachable");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("could not reach dummy; trying again at "),
        "{:?}",
        refused.body
    );
    let view = get(&app, &format!("/v1/tracking-requests/{a}"), &key).await;
    assert_eq!(view.body["stage"], "courier_unreachable", "{:?}", view.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn five_failures_on_one_shipment_do_not_open_it(pool: PgPool) {
    // Hostile against one bad number: it must not pause everybody's lookups.
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let a = track(&app, &key, "DUMMY-ONE").await.id();
    for n in 0..6 {
        if n > 0 {
            refresh(&app, &key, &a).await;
        }
        fail(&pool, "NETWORK_TIMEOUT", "ReadTimeout").await;
    }
    assert_eq!(breaker_state(&pool).await, (0, None));
    // Nor do the adapter's own failures (a parse error, a moved page).
    let b = track(&app, &key, "DUMMY-TWO").await.id();
    fail(&pool, "PARSE_ERROR", "bad date").await;
    refresh(&app, &key, &b).await;
    fail(&pool, "BLOCKED", "moved: https://new.example/").await;
    assert_eq!(breaker_state(&pool).await, (0, None));
}

/// Hostile (review of Phase 9): one organization's own numbers that make the courier's server
/// fail must not pause the courier for every organization.
#[sqlx::test(migrator = "MIGRATOR")]
async fn five_failures_on_two_shipments_of_one_organization_do_not_open_it(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, colleague) = user(&pool, "c@example.com").await;
    let app = app(&pool);
    let a = track(&app, &key, "DUMMY-BAD1").await.id();
    fail(&pool, "HTTP_5XX", "the provider answered HTTP 500").await;
    refresh(&app, &key, &a).await;
    fail(&pool, "HTTP_5XX", "the provider answered HTTP 500").await;
    let b = track(&app, &colleague, "DUMMY-BAD2").await.id();
    fail(&pool, "HTTP_5XX", "the provider answered HTTP 500").await;
    refresh(&app, &colleague, &b).await;
    fail(&pool, "HTTP_5XX", "the provider answered HTTP 500").await;
    refresh(&app, &key, &a).await;
    fail(&pool, "HTTP_5XX", "the provider answered HTTP 500").await;
    assert_eq!(breaker_state(&pool).await, (0, None));
}

/// A probe on a number the courier never answered fails without raising the pause.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_probe_on_a_never_answered_number_keeps_the_level(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let (a, _) = five_timeouts(&pool, &app, &key).await;
    sqlx::query("UPDATE providers SET breaker_until = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(refresh(&app, &key, &a).await.status, 202);
    fail(&pool, "NETWORK_TIMEOUT", "ReadTimeout").await;
    assert_eq!(breaker_state(&pool).await, (1, Some(1)));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_success_closes_it(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let (a, _) = five_timeouts(&pool, &app, &key).await;
    // The breaker ended: the probe answers.
    sqlx::query("UPDATE providers SET breaker_until = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(refresh(&app, &key, &a).await.status, 202);
    succeed(&pool).await;
    assert_eq!(breaker_state(&pool).await, (0, None));
    let unreachable: Option<String> =
        sqlx::query_scalar("SELECT unreachable_since::text FROM providers WHERE code = 'dummy'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unreachable, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_poll_runs_while_it_is_open_and_a_new_request_is_kept_and_says_when(pool: PgPool) {
    sqlx::query("UPDATE providers SET poll_interval_ms = 60000, poll_max_interval_ms = 600000")
        .execute(&pool)
        .await
        .unwrap();
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    five_timeouts(&pool, &app, &key).await;
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(poll_due(&pool, 10).await.unwrap().started, 0);
    let moved: bool = sqlx::query_scalar(
        "SELECT bool_and(s.next_poll_at = p.breaker_until)
           FROM shipments s JOIN providers p ON p.id = s.provider_id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(moved, "asked again when the breaker ends");
    let new = track(&app, &key, "DUMMY-NEW").await;
    assert_eq!(new.status, 201, "{:?}", new.body);
    assert!(new.body["latest_job"].is_null());
    assert_eq!(new.body["stage"], "courier_unreachable");
    assert!(
        new.body["message"]
            .as_str()
            .unwrap()
            .starts_with("Could not reach "),
        "{:?}",
        new.body
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, jobs, "no lookup while it is open");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_retry_runs_while_it_is_open(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-RETRY").await;
    let mut payload = identity(latest_job(&pool).await);
    payload["outcome"] = json!("FAILURE");
    payload["error"] = json!({ "class": "NETWORK_TIMEOUT", "message": "ReadTimeout",
                               "retryable": true });
    handle_event(&pool, &envelope(payload), Sender::Engine, POLICY)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE providers SET breaker_level = 1, breaker_until = now() + interval '1 hour'
          WHERE code = 'dummy'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE tracking_jobs SET next_attempt_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let opened = courier_engine::services::retry_scheduler::open_due_attempts(&pool, 10)
        .await
        .unwrap();
    assert_eq!(opened, 0);
    let (status, waits): (String, bool) = sqlx::query_as(
        "SELECT j.status::text, j.next_attempt_at = p.breaker_until
           FROM tracking_jobs j, providers p WHERE p.code = 'dummy'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), waits), ("RETRYING", true));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn after_the_breaker_ends_one_shipment_is_probed_first(pool: PgPool) {
    sqlx::query("UPDATE providers SET poll_interval_ms = 60000, poll_max_interval_ms = 600000")
        .execute(&pool)
        .await
        .unwrap();
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    five_timeouts(&pool, &app, &key).await;
    sqlx::query("UPDATE providers SET breaker_until = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(poll_due(&pool, 10).await.unwrap().started, 1, "the probe");
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        poll_due(&pool, 10).await.unwrap().started,
        0,
        "nothing more while the probe runs"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_level_climbs_to_24_hours(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let (a, _) = five_timeouts(&pool, &app, &key).await;
    assert_eq!(breaker_state(&pool).await, (1, Some(1)));
    // Shipment A was answered before: its failed probe speaks for the courier.
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at,
                                      dedupe_key)
         SELECT gen_random_uuid(), s.id, 'Booked', 'CREATED', now() - interval '2 days',
                'answered-before' FROM shipments s WHERE s.tracking_number = 'DUMMY-A'",
    )
    .execute(&pool)
    .await
    .unwrap();
    for expected in [(2, Some(4)), (3, Some(24)), (3, Some(24))] {
        sqlx::query("UPDATE providers SET breaker_until = now() - interval '1 minute'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(refresh(&app, &key, &a).await.status, 202);
        // The probe fails: open again, a level up.
        fail(&pool, "NETWORK_TIMEOUT", "ReadTimeout").await;
        assert_eq!(breaker_state(&pool).await, expected);
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_unreachable_alert_is_raised_after_a_day_once(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    five_timeouts(&pool, &app, &key).await;
    assert_eq!(breaker::check(&pool).await.unwrap(), 0, "not before a day");
    sqlx::query(
        "UPDATE providers SET unreachable_since = now() - interval '25 hours' WHERE code = 'dummy'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(breaker::check(&pool).await.unwrap(), 1);
    assert_eq!(breaker::check(&pool).await.unwrap(), 0, "once");
    let details: Value =
        sqlx::query_scalar("SELECT details FROM alerts WHERE kind = 'courier_unreachable'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(details["code"], "dummy");
    assert_eq!(details["level"], 1);
}

// ----------------------------------------------------------------------------- A19

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_bot_wall_opens_no_repair_and_pauses_the_courier_for_a_day(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let mut last = String::new();
    for number in ["DUMMY-W1", "DUMMY-W2", "DUMMY-W3"] {
        last = track(&app, &key, number).await.id();
        fail(&pool, "BLOCKED", "bot_wall: cloudflare").await;
    }
    let repairs: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(repairs, 0);
    assert_eq!(breaker_state(&pool).await, (3, Some(24)));
    let view = get(&app, &format!("/v1/tracking-requests/{last}"), &key).await;
    assert_eq!(view.body["stage"], "bot_wall", "{:?}", view.body);
    assert!(
        view.body["message"]
            .as_str()
            .unwrap()
            .contains("blocks automated tracking"),
        "{:?}",
        view.body
    );
}

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    api::internal::router(AppState::new(pool.clone(), config))
}

async fn claim(internal: &Router) -> (Uuid, String, Value) {
    let reply = call(
        internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    (
        reply.body["id"].as_str().unwrap().parse().unwrap(),
        reply.body["claim_token"].as_str().unwrap().to_string(),
        reply.body,
    )
}

async fn post(
    internal: &Router,
    task: Uuid,
    token: &str,
    what: &str,
    body: Value,
) -> common::Reply {
    call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/{what}"),
        Some(REPAIR_TOKEN),
        Some(token),
        Some(body),
    )
    .await
}

/// "Sky King" added by its name, a user's request for SK123456 and one for a phone number,
/// its site chosen, its build claimed: (code, the user's key, build task, claim, the claim's
/// body).
async fn building(pool: &PgPool) -> (String, String, Uuid, String, Value) {
    let app = app(pool);
    let internal = internal(pool);
    let (_, admin_key) = org_admin(pool, "admin@example.com").await;
    let (_, user_key) = user(pool, "u@example.com").await;
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin_key),
        Some(json!({ "name": "Sky King" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let code = added.body["code"].as_str().unwrap().to_string();
    for number in ["98765 43210", "SK123456"] {
        let request = call(
            &app,
            Method::POST,
            "/v1/tracking-requests",
            Some(&user_key),
            Some(json!({ "provider_code": code, "tracking_number": number })),
        )
        .await;
        assert_eq!(request.status, 201, "{:?}", request.body);
    }
    let (task, token, _) = claim(&internal).await;
    let found = post(
        &internal,
        task,
        &token,
        "found",
        json!({ "candidates": [{ "url": "https://skyking.example/",
                                 "evidence": { "sources": ["guess"] } }] }),
    )
    .await;
    assert_eq!(found.status, 204, "{:?}", found.body);
    let (build, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "new_provider");
    (code, user_key, build, token, body)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_phone_number_is_never_a_trial_number_of_a_build(pool: PgPool) {
    let (_, _, _, _, body) = building(&pool).await;
    // Hostile: a stranger's phone number must not reach the AI build.
    let text = body.to_string();
    assert!(!text.contains("98765"), "{text}");
    assert!(text.contains("SK123456"), "{text}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_build_behind_a_bot_wall_fails_for_good_and_says_so(pool: PgPool) {
    let (code, user_key, build, token, _) = building(&pool).await;
    let internal = internal(&pool);
    let reply = post(
        &internal,
        build,
        &token,
        "result",
        json!({ "status": "failed", "reason": "walled", "bot_wall": true }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, failure, round): (String, String, Option<String>) = sqlx::query_as(
        "SELECT status, build_failure, next_round_at::text FROM providers WHERE code = $1",
    )
    .bind(&code)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(failure, repairs::BOT_WALL_FAILURE);
    assert_eq!(round, None, "no automatic rounds");
    let listed = get(&app(&pool), "/v1/tracking-requests", &user_key).await;
    let stages: Vec<&str> = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["stage"].as_str().unwrap())
        .collect();
    assert!(stages.iter().all(|s| *s == "bot_wall"), "{stages:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_ended_by_an_unreachable_courier_uses_no_try_and_opens_the_breaker(pool: PgPool) {
    let id = Uuid::now_v7();
    let claim = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, claim_token,
                                   claimed_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', 'running', $2, now())",
    )
    .bind(id)
    .bind(claim)
    .execute(&pool)
    .await
    .unwrap();
    let outcome: Finish = serde_json::from_value(json!({
        "status": "failed", "reason": "probe failed", "courier_unreachable": true
    }))
    .unwrap();
    assert!(repairs::finish(&pool, id, claim, &outcome).await.unwrap());
    let reason: String = sqlx::query_scalar("SELECT failure_reason FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reason, repairs::COURIER_UNREACHABLE_FAILURE);
    assert_eq!(breaker_state(&pool).await, (1, Some(1)));
}

// ----------------------------------------------------------------------------- retire

#[sqlx::test(migrator = "MIGRATOR")]
async fn retire_ends_requests_and_names_the_successor(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, platform) = admin(&pool, "root@example.com").await;
    let app = app(&pool);
    let id = track(&app, &key, "DUMMY-RETIRE").await.id();
    succeed(&pool).await;
    let successor: String =
        sqlx::query_scalar("SELECT name FROM providers WHERE code = 'democargo'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers/dummy/retire",
        Some(&platform),
        Some(json!({ "successor": "democargo", "reason": "closed in 2026" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["requests_ended"], 1);
    let view = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(view.body["stage"], "retired", "{:?}", view.body);
    assert_eq!(
        view.body["message"],
        format!("Dummy Courier has closed its tracking. Track new parcels with {successor}.")
            .replace(
                "Dummy Courier",
                view.body["provider_name"].as_str().unwrap()
            )
    );
    // Nothing is looked up any more, and no new request is taken.
    let (archived, planned): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM shipments WHERE archived_at IS NOT NULL),
                (SELECT count(*) FROM shipments WHERE next_poll_at IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((archived, planned), (1, 0));
    assert_eq!(refresh(&app, &key, &id).await.status, 409);
    assert_eq!(track(&app, &key, "DUMMY-AFTER").await.status, 404);
    // A courier that is not another one cannot succeed it.
    let own = call(
        &app,
        Method::POST,
        "/v1/providers/democargo/retire",
        Some(&platform),
        Some(json!({ "successor": "democargo" })),
    )
    .await;
    assert_eq!(own.status, 422);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_org_admin_cannot_retire(pool: PgPool) {
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let reply = call(
        &app(&pool),
        Method::POST,
        "/v1/providers/dummy/retire",
        Some(&boss),
        Some(json!({})),
    )
    .await;
    assert_eq!(reply.status, 404);
    let retired: Option<String> =
        sqlx::query_scalar("SELECT retired_at::text FROM providers WHERE code = 'dummy'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retired, None);
}

/// Review of Phase 9: a courier asked for only with a phone number is not built (that number
/// can never prove its site), and the user is told how to send a parcel's number shaped like
/// a phone number.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_courier_asked_for_only_by_a_phone_number_is_not_built_and_the_user_is_told(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, admin_key) = org_admin(&pool, "admin@example.com").await;
    let (_, user_key) = user(&pool, "u@example.com").await;
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin_key),
        Some(json!({ "name": "Ecom Express" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let code = added.body["code"].as_str().unwrap().to_string();
    let request = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user_key),
        Some(json!({ "provider_code": code, "tracking_number": "7012345678" })),
    )
    .await;
    assert_eq!(request.status, 201, "{:?}", request.body);
    let (task, token, _) = claim(&internal).await;
    let found = post(
        &internal,
        task,
        &token,
        "found",
        json!({ "candidates": [{ "url": "https://ecomexpress.example/",
                                 "evidence": { "sources": ["guess"] } }] }),
    )
    .await;
    assert_eq!(found.status, 204, "{:?}", found.body);
    courier_engine::services::onboarding::open_build_tasks(&pool)
        .await
        .unwrap();
    let builds: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE kind = 'new_provider'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        builds, 0,
        "no build without a number that can prove the site"
    );
    let id = request.id();
    let view = get(&app, &format!("/v1/tracking-requests/{id}"), &user_key).await;
    assert_eq!(view.body["stage"], "looking_up");
    assert!(
        view.body["message"]
            .as_str()
            .unwrap()
            .contains("send it again with its label (for example: AWB 7012345678)"),
        "{:?}",
        view.body
    );
}
