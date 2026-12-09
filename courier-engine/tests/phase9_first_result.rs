//! Phase 9, item 0b: the owner's flow. The user gives a courier's name and a number, and gets
//! the data or a plain answer; the system builds what it needs without asking them. The build's
//! first result is shown at once (before its pull request is reviewed), a name alone finds the
//! courier, a closed pull request is rebuilt once from its review, unseen by the user.

mod common;

use axum::{Router, http::Method};
use common::{call, call_with_claim, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Handled, Sender, handle_event},
        onboarding,
        polling::poll_due,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

fn app(pool: &PgPool) -> Router {
    common::app(pool)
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

/// "Sky King" added by name by Acme's admin, a user's request for SK123456, its site chosen and
/// its build claimed: (code, user's key, request id, build task, claim token).
async fn building(
    pool: &PgPool,
    app: &Router,
    internal: &Router,
) -> (String, String, String, Uuid, String) {
    let (_, admin) = common::org_admin_of(pool, "a@acme.example.com", "Acme").await;
    let (_, user) = common::user_of(pool, "u@acme.example.com", "Acme").await;
    let added = call(
        app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": "Sky King" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let code = added.body["code"].as_str().unwrap().to_string();
    let request = call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": code, "tracking_number": "SK123456" })),
    )
    .await;
    assert_eq!(request.status, 201, "{:?}", request.body);
    let (task, token, _) = claim(internal).await;
    let found = post(
        internal,
        task,
        &token,
        "found",
        json!({ "candidates": [{ "url": "https://skyking.example/",
                                 "evidence": { "sources": ["guess"] } }] }),
    )
    .await;
    assert_eq!(found.status, 204, "{:?}", found.body);
    let (build, token, body) = claim(internal).await;
    assert_eq!(body["kind"], "new_provider");
    (code, user, request.id(), build, token)
}

async fn stored_events(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM tracking_events")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn events() -> Value {
    json!([
        { "raw_status": "Booked", "raw_description": "Shipment booked",
          "occurred_at": "2026-12-01T08:00:00Z", "location": { "city": "Chennai" } },
        { "raw_status": "In transit", "occurred_at": "2026-12-02T09:30:00Z" },
    ])
}

fn first(number: &str, events: Value) -> Value {
    json!({ "tracking_number": number, "events": events,
            "shipment": { "destination": { "city": "Madurai" } } })
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_trials_events_appear_in_the_request_at_once_and_are_marked_first_result(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, user, id, build, token) = building(&pool, &app, &internal).await;
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "first_result", "{:?}", shown.body);
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .ends_with("First result; it is checked again by itself."),
        "{:?}",
        shown.body
    );
    assert_eq!(shown.body["destination"]["city"], "Madurai");
    let history = get(&app, &format!("/v1/tracking-requests/{id}/events"), &user).await;
    let wordings: Vec<&str> = history.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["raw_status"].as_str().unwrap())
        .collect();
    assert_eq!(wordings, ["Booked", "In transit"]);
    let origins: Vec<String> =
        sqlx::query_scalar("SELECT origin FROM tracking_events ORDER BY occurred_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(origins, ["build_trial", "build_trial"]);
    let audited: Value =
        sqlx::query_scalar("SELECT details FROM audit_log WHERE action = 'shipment.first_result'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited["new_events"], 2);
    assert!(
        !audited.to_string().contains("SK123456"),
        "ids only: {audited}"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_first_result_for_a_number_no_request_waits_on_is_refused(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, _, _, build, token) = building(&pool, &app, &internal).await;
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("OTHER99999", events()),
    )
    .await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
    // Another claim's token: nothing either.
    let stranger = Uuid::now_v7().to_string();
    let reply = post(
        &internal,
        build,
        &stranger,
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 404);
    assert_eq!(stored_events(&pool).await, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn another_organizations_private_shipment_of_the_same_number_is_not_touched(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, ..) = building(&pool, &app, &internal).await;
    // Another organization's private shipment of the same courier and number, with a request.
    let other = common::organization(&pool, "Other Org").await;
    let (other_user, _) = common::user_of(&pool, "x@other.example.com", "Other Org").await;
    let shipment = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shipments (id, provider_id, tracking_number, number_key, access_scope)
         SELECT $1, id, 'SK123456', 'sk123456', 'org:' || $2::text FROM providers WHERE code = $3",
    )
    .bind(shipment)
    .bind(other)
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tracking_requests (id, user_id, shipment_id, status) VALUES ($1, $2, $3, 'active')",
    )
    .bind(Uuid::now_v7())
    .bind(other_user)
    .bind(shipment)
    .execute(&pool)
    .await
    .unwrap();
    let (build, token) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, claim_token FROM repair_tasks WHERE kind = 'new_provider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let reply = post(
        &internal,
        build,
        &token.to_string(),
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let private: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tracking_events WHERE shipment_id = $1")
            .bind(shipment)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        private, 0,
        "the build may not read another organization's shipment"
    );
    assert_eq!(stored_events(&pool).await, 2);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_first_result_with_a_control_character_or_1001_events_is_refused(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, _, _, build, token) = building(&pool, &app, &internal).await;
    let many: Vec<Value> = (0..1001)
        .map(
            |i| json!({ "raw_status": format!("Step {i}"), "occurred_at": "2026-12-01T08:00:00Z" }),
        )
        .collect();
    for body in [
        first(
            "SK123456",
            json!([{ "raw_status": "Booked\u{1b}]0;owned\u{7}", "occurred_at": "2026-12-01T08:00:00Z" }]),
        ),
        first(
            "SK123456",
            json!([{ "raw_status": "Booked", "raw_description": "x\u{202e}gnp.exe",
                     "occurred_at": "2026-12-01T08:00:00Z" }]),
        ),
        first("SK123456", json!(many)),
        first(
            "SK123456",
            json!([{ "raw_status": "Booked", "occurred_at": "yesterday" }]),
        ),
        first("SK123456", json!([])),
        json!({ "tracking_number": "SK123456", "events": events(), "worker_id": "x" }),
    ] {
        let reply = post(&internal, build, &token, "first-result", body).await;
        assert_eq!(reply.status, 422, "{:?}", reply.body);
    }
    assert_eq!(stored_events(&pool).await, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn no_lookup_is_scheduled_until_the_adapter_is_live(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (..) = building(&pool, &app, &internal).await;
    let (build, token) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, claim_token FROM repair_tasks WHERE kind = 'new_provider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    post(
        &internal,
        build,
        &token.to_string(),
        "first-result",
        first("SK123456", events()),
    )
    .await;
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(common::count(&pool, "tracking_jobs").await, 0);
}

fn envelope(message_type: &str, payload: Value) -> Vec<u8> {
    json!({
        "message_id": Uuid::now_v7(), "type": message_type, "schema_version": "1.0",
        "occurred_at": "2026-12-03T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-skyking@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn after_deploy_the_workers_events_do_not_double_the_trials(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, ..) = building(&pool, &app, &internal).await;
    let (build, token) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, claim_token FROM repair_tasks WHERE kind = 'new_provider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    post(
        &internal,
        build,
        &token.to_string(),
        "first-result",
        first("SK123456", events()),
    )
    .await;
    // The reviewed adapter is merged and deployed: the courier goes live and is looked up.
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
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    poll_due(&pool, 10).await.unwrap();
    let (job, attempt): (Uuid, i32) = sqlx::query_as("SELECT id, attempt FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    let execution = Uuid::now_v7();
    let identity = json!({
        "job_id": job, "attempt": attempt, "execution_id": execution, "delivery_count": 0,
        "worker_id": "skyking-test", "adapter_key": code, "adapter_version": "0.1.0",
        "started_at": "2026-12-03T10:00:00.100Z",
    });
    let handled = handle_event(
        &pool,
        &envelope("job.started", identity.clone()),
        Sender::Engine,
        RetryPolicy {
            max_dead_letter_retries: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(handled, Handled::Processed);
    let mut result = identity;
    result["finished_at"] = json!("2026-12-03T10:00:00.300Z");
    result["outcome"] = json!("SUCCESS");
    result["raw_response"] = json!({ "content_type": "application/json", "body": {} });
    let mut seen = events();
    seen.as_array_mut()
        .unwrap()
        .push(json!({ "raw_status": "Delivered", "occurred_at": "2026-12-03T09:00:00Z" }));
    result["events"] = seen;
    let handled = handle_event(
        &pool,
        &envelope("job.result", result),
        Sender::Engine,
        RetryPolicy {
            max_dead_letter_retries: 1,
        },
    )
    .await
    .unwrap();
    assert_eq!(handled, Handled::Processed);
    let origins: Vec<(String, String)> =
        sqlx::query_as("SELECT raw_status, origin FROM tracking_events ORDER BY occurred_at")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        origins,
        [
            ("Booked".into(), "build_trial".into()),
            ("In transit".into(), "build_trial".into()),
            ("Delivered".into(), "worker".into()),
        ]
    );
}

// ----------------------------------------------------------------------------- a name alone

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_name_alone_finds_the_courier_and_asks_for_a_number(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let find = |body: Value| {
        let app = app.clone();
        let key = key.clone();
        async move {
            call(
                &app,
                Method::POST,
                "/v1/couriers/find",
                Some(&key),
                Some(body),
            )
            .await
        }
    };
    // A live courier: ready.
    let reply = find(json!({ "new_courier": true, "provider_name": "dummy" })).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["state"], "ready");
    assert!(
        reply.body["message"]
            .as_str()
            .unwrap()
            .ends_with("send a tracking number to track.")
    );
    // An unknown one: looked for, and said so plainly.
    let reply = find(json!({ "new_courier": true, "provider_name": "Sky King" })).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["state"], "looking");
    assert_eq!(reply.body["message"], "Looking for Sky King's tracking.");
    assert_eq!(reply.body["site"], Value::Null);
    assert!(reply.body.get("detail_stage").is_none());
    // Its site found: the answer names it and asks for a number.
    let internal = internal(&pool);
    let (task, token, _) = claim(&internal).await;
    post(
        &internal,
        task,
        &token,
        "found",
        json!({ "candidates": [{ "url": "https://skyking.example/", "evidence": {} }] }),
    )
    .await;
    let again = get(&app, "/v1/couriers/find?name=sky%20king", &key).await;
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert_eq!(again.body["state"], "found");
    assert_eq!(again.body["site"], "skyking.example");
    assert_eq!(
        again.body["message"],
        "Found Sky King (skyking.example); send a tracking number to track."
    );
    // Bad input is refused plainly.
    for body in [
        json!({ "new_courier": true, "provider_name": "" }),
        json!({ "new_courier": true, "provider_name": "x".repeat(201) }),
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "1" }),
    ] {
        assert_eq!(find(body).await.status, 422);
    }
    let both = get(&app, "/v1/couriers/find?name=a&code=dummy", &key).await;
    assert_eq!(both.status, 422);
    // A platform admin also gets the backend stage.
    let (_, platform) = common::admin(&pool, "ops@example.com").await;
    let admin_view = get(&app, "/v1/couriers/find?code=skyking", &platform).await;
    assert_eq!(admin_view.body["detail_stage"], "building");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_name_alone_creates_no_shipment_and_no_build_task(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/couriers/find",
        Some(&key),
        Some(json!({ "new_courier": true, "provider_name": "Sky King" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(common::count(&pool, "shipments").await, 0);
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM repair_tasks")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kinds, ["discover"]);
    // Asked again: the same courier, nothing more started.
    call(
        &app,
        Method::POST,
        "/v1/couriers/find",
        Some(&key),
        Some(json!({ "new_courier": true, "provider_name": "sky king" })),
    )
    .await;
    assert_eq!(common::count(&pool, "repair_tasks").await, 1);
    // Another organization does not see it by code.
    let (_, stranger) = common::org_admin_of(&pool, "b@other.example.com", "Other").await;
    let hidden = get(&app, "/v1/couriers/find?code=skyking", &stranger).await;
    assert_eq!(hidden.status, 404);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_number_given_later_starts_the_build_with_that_number(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    call(
        &app,
        Method::POST,
        "/v1/couriers/find",
        Some(&key),
        Some(json!({ "new_courier": true, "provider_name": "Sky King" })),
    )
    .await;
    let (task, token, _) = claim(&internal).await;
    post(
        &internal,
        task,
        &token,
        "found",
        json!({ "candidates": [{ "url": "https://skyking.example/", "evidence": {} }] }),
    )
    .await;
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456" })),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (_, _, body) = claim(&internal).await;
    assert_eq!(body["kind"], "new_provider");
    assert_eq!(body["trial_numbers"][0]["tracking_number"], "SK123456");
}

// ----------------------------------------------------------------------------- a closed review

/// Publishes the build and reports its pull request closed with `notes`.
async fn closed(pool: &PgPool, internal: &Router, build: Uuid, token: &str, notes: &str) -> u16 {
    closed_reply(pool, internal, build, token, notes)
        .await
        .status
        .as_u16()
}

async fn closed_reply(
    pool: &PgPool,
    internal: &Router,
    build: Uuid,
    token: &str,
    notes: &str,
) -> common::Reply {
    let sha = "b".repeat(40);
    let published = post(
        internal,
        build,
        token,
        "result",
        json!({ "status": "published", "commit_sha": sha, "summary": "built" }),
    )
    .await;
    assert_eq!(published.status, 204, "{:?}", published.body);
    let _ = pool;
    call(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{build}/not-merged"),
        Some(REPAIR_TOKEN),
        Some(
            json!({ "reason": "closed: https://github.com/o/r/pull/9", "commit_sha": sha,
                     "review_notes": notes }),
        ),
    )
    .await
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_closed_pull_request_of_a_new_courier_starts_one_rebuild_with_the_notes_and_the_request_stage_does_not_change(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, user, id, build, token) = building(&pool, &app, &internal).await;
    let path = format!("/v1/tracking-requests/{id}");
    let before = get(&app, &path, &user).await.body["stage"].clone();
    let status = closed(
        &pool,
        &internal,
        build,
        &token,
        "- adapter.py:12: read the \u{1b}[2Jstatus table, not the header",
    )
    .await;
    assert_eq!(status, 204);
    let (state, rebuilds, notes): (String, i32, Option<String>) = sqlx::query_as(
        "SELECT status, review_rebuilds, review_notes FROM providers WHERE code = $1",
    )
    .bind(&code)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), rebuilds), ("building", 1));
    assert_eq!(
        notes.as_deref(),
        Some("- adapter.py:12: read the [2Jstatus table, not the header"),
        "kept without control characters"
    );
    let (_, _, rebuild) = claim(&internal).await;
    assert_eq!(rebuild["kind"], "new_provider");
    assert_eq!(
        rebuild["request"]["review_notes"],
        "- adapter.py:12: read the [2Jstatus table, not the header"
    );
    // The user saw nothing of it.
    assert_eq!(get(&app, &path, &user).await.body["stage"], before);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_second_close_fails_the_courier_as_before(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, ..) = building(&pool, &app, &internal).await;
    let (build, token) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, claim_token FROM repair_tasks WHERE kind = 'new_provider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        closed(&pool, &internal, build, &token.to_string(), "").await,
        204
    );
    let (rebuild, token, body) = claim(&internal).await;
    assert!(
        body["request"].get("review_notes").is_none(),
        "no notes given"
    );
    assert_eq!(closed(&pool, &internal, rebuild, &token, "no").await, 204);
    let (state, failure): (String, String) =
        sqlx::query_as("SELECT status, build_failure FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert!(failure.contains("closed"), "{failure}");
    // Notes over 8000 characters are refused.
    let too_long = call(
        &internal,
        Method::POST,
        &format!("/internal/v1/repairs/{rebuild}/not-merged"),
        Some(REPAIR_TOKEN),
        Some(json!({ "reason": "x", "commit_sha": "b".repeat(40), "review_notes": "n".repeat(8001) })),
    )
    .await;
    assert_eq!(too_long.status, 422);
}

/// Hostile (review of Phase 9): a trial run with one organization's own login must not fill a
/// shared shipment, which every organization reads, with what only that account could see.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_trial_with_an_organizations_own_login_does_not_fill_a_shared_shipment(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    building(&pool, &app, &internal).await;
    let other = common::organization(&pool, "Login Org").await;
    let (build, token) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, claim_token FROM repair_tasks WHERE kind = 'new_provider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE repair_tasks SET login_scope = 'org:' || $2::text WHERE id = $1")
        .bind(build)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let reply = post(
        &internal,
        build,
        &token.to_string(),
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
    assert_eq!(stored_events(&pool).await, 0);
}

/// Phase 10, R2: the trial that sends a first result proved the chosen site, so the site is
/// proven then, not only when the pull request is reported: a task claimed again after its
/// pull request was opened reports it without a trial (and without `proven`).
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_first_result_proves_a_site_a_search_named(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, _, build, token) = building(&pool, &app, &internal).await;
    let proven = |pool: PgPool, code: String| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT site_proven_at IS NOT NULL FROM providers WHERE code = $1",
        )
        .bind(code)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    // Only the guess named it (Phase 10, R1): the first result is stored, the site not proven.
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert!(!proven(pool.clone(), code.clone()).await);
    // Named by a search too: the same first result proves it.
    sqlx::query(
        "UPDATE providers SET site_candidates =
                jsonb_build_array(jsonb_build_object('host', 'skyking.example',
                                                     'sources', jsonb_build_array('guess', 'tavily')))
          WHERE code = $1",
    )
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("SK123456", events()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert!(proven(pool.clone(), code.clone()).await);
    // The pull request found again later is reported without `proven`: the site stays proven.
    let reply = post(
        &internal,
        build,
        &token,
        "result",
        json!({ "status": "published", "commit_sha": "b".repeat(40),
                "summary": "Proposed by an earlier attempt at this task." }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert!(proven(pool.clone(), code.clone()).await);
}

/// "Demo Rapid" as the operator adds it (a row in the database, docs/manual-test.md test 6),
/// with the site approved by `approved_by` (None: the operator's own row), and a user's
/// request for DR123456: (user's key, request id).
async fn operator_courier(
    pool: &PgPool,
    app: &Router,
    approved_by: Option<&str>,
) -> (String, String) {
    let (_, user) = common::user_of(pool, "u@acme.example.com", "Acme").await;
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms, status,
                                tracking_url, hosts, notes, scraping_authorized,
                                permission_recorded_at, site_approved_by)
         VALUES (gen_random_uuid(), 'demorapid', 'Demo Rapid', 'scrape', 20000, 900000, 30000, 3,
                 5000, 300000, 'building', 'http://127.0.0.1:18090/track?number=DEMO-OK-1',
                 '{127.0.0.1}', 'Website on this machine.', true, now(), $1)",
    )
    .bind(approved_by)
    .execute(pool)
    .await
    .unwrap();
    let request = call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": "demorapid", "tracking_number": "DR123456" })),
    )
    .await;
    assert_eq!(request.status, 201, "{:?}", request.body);
    assert_eq!(onboarding::open_build_tasks(pool).await.unwrap(), 1);
    (user, request.id())
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_whose_site_the_operator_set_shows_the_trials_result_to_the_waiting_user_at_once(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (user, id) = operator_courier(&pool, &app, None).await;
    let (build, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "new_provider", "{body}");
    // The waiting user's number is the requester's, and the site needs no proof: the service
    // then sends the trial's result for it at once.
    let numbers = body["trial_numbers"].as_array().unwrap();
    assert_eq!(numbers.len(), 1, "{body}");
    assert_eq!(numbers[0]["tracking_number"], "DR123456");
    assert_eq!(numbers[0]["expect"], "requester");
    assert_eq!(body["request"]["verify_site"], false, "{body}");
    assert_eq!(body["request"]["site_trusted"], true, "{body}");
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("DR123456", events()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "first_result", "{:?}", shown.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_a_platform_admin_approved_is_trusted_as_the_operators_is(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    operator_courier(&pool, &app, Some("admin")).await;
    let (_, _, body) = claim(&internal).await;
    assert_eq!(body["trial_numbers"][0]["expect"], "requester", "{body}");
    assert_eq!(body["request"]["site_trusted"], true, "{body}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_address_an_organization_typed_in_itself_gets_no_first_result_before_the_merge(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    operator_courier(&pool, &app, Some("adder")).await;
    let (build, token, body) = claim(&internal).await;
    assert_eq!(body["trial_numbers"][0]["expect"], "any", "{body}");
    assert_eq!(body["request"]["site_trusted"], false, "{body}");
    // Refused by the Engine too, whatever the service sends.
    let reply = post(
        &internal,
        build,
        &token,
        "first-result",
        first("DR123456", events()),
    )
    .await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
    assert_eq!(stored_events(&pool).await, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_site_the_system_chose_is_still_proved_and_not_trusted(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (_, _, _, _, _) = building(&pool, &app, &internal).await;
    let request: Value = sqlx::query_scalar(
        "SELECT request FROM repair_tasks WHERE kind = 'new_provider' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(request["verify_site"], true, "{request}");
    assert_eq!(request["site_trusted"], false, "{request}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_dry_run_build_is_no_failed_try_and_the_courier_is_not_built_again(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (user, id) = operator_courier(&pool, &app, None).await;
    let (build, token, _) = claim(&internal).await;
    let reply = post(
        &internal,
        build,
        &token,
        "result",
        json!({ "status": "failed", "dry_run": true,
                "reason": "dry run: checked and committed locally, not pushed" }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    // Long after the retry time of a failed try: still no new build, and no "did not work".
    sqlx::query("UPDATE repair_tasks SET finished_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tasks, 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM providers WHERE code = 'demorapid'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "building", "a dry run never gives the courier up");
    sqlx::query("UPDATE repair_tasks SET finished_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    let message = shown.body["message"].as_str().unwrap();
    assert!(!message.contains("did not work"), "{message}");
    assert!(shown.body["next_try_at"].is_null(), "{:?}", shown.body);
    // An admin's retry starts a new round: built once more.
    assert_eq!(
        onboarding::retry_provider(&pool, "demorapid")
            .await
            .unwrap(),
        onboarding::Retried::Started
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repair_tasks WHERE kind = 'new_provider' AND status = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_that_is_being_built_is_not_retried_by_an_admin(pool: PgPool) {
    let app = app(&pool);
    operator_courier(&pool, &app, None).await;
    assert_eq!(
        onboarding::retry_provider(&pool, "demorapid")
            .await
            .unwrap(),
        onboarding::Retried::NotFailed
    );
}
