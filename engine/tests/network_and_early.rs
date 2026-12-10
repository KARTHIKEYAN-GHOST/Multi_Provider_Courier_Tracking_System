//! 2026-12-09, the owner's live test: the laptop's internet dropped while the AI service
//! searched for a new courier's site, the failed search counted as a try, and `courier track`
//! waited 30 minutes printing nothing. Now a search or build that could not reach the internet
//! uses no try and is tried again soon, the request says so plainly and is no longer "in
//! progress" while it waits, and the scans the agent read while exploring the site are shown at
//! once to the requester as an early first result, removed if the site's proof fails.

mod common;

use axum::{Router, http::Method};
use common::{call, call_with_claim, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{onboarding, repairs},
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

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

/// "Sky King" added by name by Acme's admin and a user's request for SK123456: (code, user's
/// key, request id).
async fn searched(pool: &PgPool, app: &Router) -> (String, String, String) {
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
    (code, user, request.id())
}

/// The same, with its site found and its build claimed: (code, user's key, request id, build
/// task, claim token).
async fn building(
    pool: &PgPool,
    app: &Router,
    internal: &Router,
) -> (String, String, String, Uuid, String) {
    let (code, user, id) = searched(pool, app).await;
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
    (code, user, id, build, token)
}

fn offline() -> Value {
    json!({ "status": "failed", "network_unreachable": true,
            "reason": "no candidate site answered (keyless search: unreachable)" })
}

async fn discover_tasks(pool: &PgPool, code: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT status, failure_reason FROM repair_tasks
          WHERE adapter_key = $1 AND kind = 'discover' ORDER BY created_at",
    )
    .bind(code)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn age_tasks(pool: &PgPool, code: &str, minutes: i32) {
    sqlx::query(
        "UPDATE repair_tasks SET finished_at = finished_at - make_interval(mins => $2)
          WHERE adapter_key = $1 AND finished_at IS NOT NULL",
    )
    .bind(code)
    .bind(minutes)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_search_that_could_not_reach_the_internet_uses_no_try_and_is_tried_again_soon(
    pool: PgPool,
) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (code, user, id) = searched(&pool, &app).await;
    // More outages than a round has tries: none of them fails the courier.
    for round in 0..=onboarding::MAX_BUILD_TRIES {
        let (task, token, _) = claim(&internal).await;
        let reply = post(&internal, task, &token, "result", offline()).await;
        assert_eq!(reply.status, 204, "{:?}", reply.body);
        // The request says so plainly, with the time of the next try, and is not in progress.
        let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
        let message = shown.body["message"].as_str().unwrap();
        assert!(
            message.starts_with("Sky King: couldn't reach the internet; trying again at "),
            "{message}"
        );
        assert!(message.ends_with(" UTC."), "{message}");
        assert_eq!(shown.body["stage"], "looking_up");
        assert_eq!(shown.body["in_progress"], false, "{:?}", shown.body);
        assert!(shown.body["next_try_at"].is_string());
        // Not before its wait: 5 minutes after the first, 10 after the second, then 20, 30.
        let wait = [5, 10, 20, 30][round as usize];
        age_tasks(&pool, &code, wait - 1).await;
        onboarding::open_build_tasks(&pool).await.unwrap();
        assert!(
            discover_tasks(&pool, &code)
                .await
                .iter()
                .all(|(status, _)| status == "failed"),
            "round {round}: not before {wait} minutes"
        );
        age_tasks(&pool, &code, 2).await;
        onboarding::open_build_tasks(&pool).await.unwrap();
        let tasks = discover_tasks(&pool, &code).await;
        assert_eq!(
            tasks.last().unwrap().0,
            "pending",
            "round {round}: after {wait} minutes"
        );
    }
    let tasks = discover_tasks(&pool, &code).await;
    assert!(
        tasks[..tasks.len() - 1]
            .iter()
            .all(|(_, reason)| reason.as_deref() == Some(repairs::NETWORK_UNREACHABLE_FAILURE)),
        "{tasks:?}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "building");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_ordinary_failed_search_says_when_the_next_try_is_and_stops_being_in_progress(
    pool: PgPool,
) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (_, user, id) = searched(&pool, &app).await;
    let looking = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(
        looking.body["in_progress"], true,
        "a search is waiting to run"
    );
    let (task, token, _) = claim(&internal).await;
    let failed = json!({ "status": "failed", "reason": "no candidate site answered" });
    assert_eq!(
        post(&internal, task, &token, "result", failed).await.status,
        204
    );
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    let message = shown.body["message"].as_str().unwrap();
    assert!(
        message.starts_with(
            "Looking up your parcel at Sky King. The last try did not work; the next is at "
        ),
        "{message}"
    );
    assert_eq!(shown.body["in_progress"], false);
    // A failed try counts as before: the retry timing for it is the old ten minutes.
    let reason: String =
        sqlx::query_scalar("SELECT failure_reason FROM repair_tasks WHERE kind = 'discover'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason, "no candidate site answered");
    assert_eq!(
        onboarding::RETRY_AFTER_MINUTES,
        10,
        "the request view's SQL carries 10 as well"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_build_that_could_not_reach_the_internet_uses_no_try(pool: PgPool) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (code, _, _, mut build, mut token) = building(&pool, &app, &internal).await;
    for _ in 0..=onboarding::MAX_BUILD_TRIES {
        assert_eq!(
            post(&internal, build, &token, "result", offline())
                .await
                .status,
            204
        );
        age_tasks(&pool, &code, 31).await;
        onboarding::open_build_tasks(&pool).await.unwrap();
        let (next, next_token, body) = claim(&internal).await;
        assert_eq!(body["kind"], "new_provider");
        (build, token) = (next, next_token);
    }
    let status: String = sqlx::query_scalar("SELECT status FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "building", "no try was used");
}

fn early(number: &str) -> Value {
    json!({ "tracking_number": number, "early": true, "events": [
        { "raw_status": "Booked", "occurred_at": "2026-12-01T08:00:00Z",
          "location": { "raw": "Chennai" } },
        { "raw_status": "In transit", "occurred_at": "2026-12-02T09:30:00Z" },
    ] })
}

async fn history(app: &Router, id: &str, key: &str) -> Vec<(String, String)> {
    let listed = get(app, &format!("/v1/tracking-requests/{id}/events"), key).await;
    listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["raw_status"].as_str().unwrap().to_string(),
                e["source"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_early_result_is_shown_at_once_to_the_requester_only(pool: PgPool) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (_, user, id, build, token) = building(&pool, &app, &internal).await;
    let reply = post(&internal, build, &token, "first-result", early("SK123456")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "first_result", "{:?}", shown.body);
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .contains("Early result from Sky King's website"),
        "{:?}",
        shown.body
    );
    assert_eq!(
        history(&app, &id, &user).await,
        [
            ("Booked".to_string(), "early".to_string()),
            ("In transit".to_string(), "early".to_string())
        ]
    );
    // Nothing on the shared shipment: no status, no first result, the site not proven.
    let (first, last, proven): (Option<String>, Option<String>, bool) = sqlx::query_as(
        "SELECT s.first_result_at::text, s.last_event_at::text, p.site_proven_at IS NOT NULL
           FROM shipments s JOIN providers p ON p.id = s.provider_id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((first, last, proven), (None, None, false));

    // Another organization asking for the same number afterwards sees none of it.
    let (other_id, other) = common::user_of(&pool, "x@other.example.com", "Other Org").await;
    let theirs = Uuid::now_v7();
    // Added straight to the shared shipment: the courier is Acme's own to look for by name.
    sqlx::query(
        "INSERT INTO tracking_requests (id, user_id, shipment_id)
         SELECT $1, $2, id FROM shipments WHERE tracking_number = 'SK123456'",
    )
    .bind(theirs)
    .bind(other_id)
    .execute(&pool)
    .await
    .unwrap();
    let theirs_shown = get(&app, &format!("/v1/tracking-requests/{theirs}"), &other).await;
    assert_eq!(
        theirs_shown.body["stage"], "looking_up",
        "{:?}",
        theirs_shown.body
    );
    assert!(history(&app, &theirs.to_string(), &other).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_early_result_is_removed_when_the_sites_proof_fails(pool: PgPool) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (_, user, id, build, token) = building(&pool, &app, &internal).await;
    assert_eq!(
        post(&internal, build, &token, "first-result", early("SK123456"))
            .await
            .status,
        204
    );
    let failed = json!({ "status": "failed", "reason": "the made-up number gave data",
                         "proof": "site_answers_anything" });
    assert_eq!(
        post(&internal, build, &token, "result", failed)
            .await
            .status,
        204
    );
    assert!(history(&app, &id, &user).await.is_empty());
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_ne!(shown.body["stage"], "first_result", "{:?}", shown.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_builds_own_first_result_replaces_an_early_one(pool: PgPool) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (_, user, id, build, token) = building(&pool, &app, &internal).await;
    assert_eq!(
        post(&internal, build, &token, "first-result", early("SK123456"))
            .await
            .status,
        204
    );
    let trial = json!({ "tracking_number": "SK123456", "events": [
        { "raw_status": "Out for delivery", "occurred_at": "2026-12-03T07:00:00Z" } ] });
    assert_eq!(
        post(&internal, build, &token, "first-result", trial)
            .await
            .status,
        204
    );
    assert_eq!(
        history(&app, &id, &user).await,
        [("Out for delivery".to_string(), "courier".to_string())]
    );
    let early_left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tracking_events WHERE source = 'early'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(early_left, 0);
    // An early result after the build's own is not taken.
    let late = post(&internal, build, &token, "first-result", early("SK123456")).await;
    assert_eq!(late.status, 404, "{:?}", late.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_early_result_needs_the_builds_own_claim_and_a_waiting_number(pool: PgPool) {
    let app = common::app(&pool);
    let internal = internal(&pool);
    let (_, _, _, build, token) = building(&pool, &app, &internal).await;
    assert_eq!(
        post(
            &internal,
            build,
            &token,
            "first-result",
            early("OTHER99999")
        )
        .await
        .status,
        404
    );
    let stranger = Uuid::now_v7().to_string();
    assert_eq!(
        post(
            &internal,
            build,
            &stranger,
            "first-result",
            early("SK123456")
        )
        .await
        .status,
        404
    );
    let mut odd = early("SK123456");
    odd["early"] = json!("yes");
    assert_eq!(
        post(&internal, build, &token, "first-result", odd)
            .await
            .status,
        422
    );
}
