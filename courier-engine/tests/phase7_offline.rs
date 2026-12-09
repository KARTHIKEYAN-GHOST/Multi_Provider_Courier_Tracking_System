//! Phase 7.1, 7.4 and 7.5: couriers with no online tracking, automatic rounds of failed
//! builds, and a live courier without an adapter. The repair service is played by these tests
//! through the internal API.

mod common;

use axum::{Router, http::Method};
use common::{app, call, call_with_claim, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::PgSecretStore,
        crypto::MasterKey,
        discovery::{self, MAX_REJECTIONS},
        onboarding::{self, Retried},
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let store = PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap());
    api::internal::router(AppState::new(pool.clone(), config).with_secrets(store))
}

async fn track(app: &Router, key: &str, body: Value) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(body),
    )
    .await
}

async fn add(app: &Router, key: &str, body: Value) -> common::Reply {
    call(app, Method::POST, "/v1/providers", Some(key), Some(body)).await
}

/// A courier added with its address by an organization's admin: its build task opens at once.
async fn added_with_address(pool: &PgPool, app: &Router, name: &str) -> (String, String) {
    let (_, key) = common::org_admin_of(pool, "admin@acme.example.com", "Acme").await;
    let reply = add(
        app,
        &key,
        json!({ "name": name, "tracking_url": "https://track.offline.example/status" }),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    (reply.body["code"].as_str().unwrap().to_string(), key)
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
    let id = reply.body["id"].as_str().unwrap().parse().unwrap();
    let token = reply.body["claim_token"].as_str().unwrap().to_string();
    (id, token, reply.body)
}

async fn result(internal: &Router, task: Uuid, token: &str, body: Value) -> common::Reply {
    call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/result"),
        Some(REPAIR_TOKEN),
        Some(token),
        Some(body),
    )
    .await
}

fn verdict(kind: &str) -> Value {
    json!({ "status": "failed", "reason": "the courier's site shows no tracking form",
            "no_online_tracking": { "kind": kind } })
}

#[derive(Debug, sqlx::FromRow)]
struct Courier {
    status: String,
    no_tracking_by: Option<String>,
    no_tracking_reason: Option<String>,
    build_failure: Option<String>,
    build_round: i32,
    /// Seconds from now.
    recheck_in: Option<f64>,
    next_round_in: Option<f64>,
}

async fn courier(pool: &PgPool, code: &str) -> Courier {
    sqlx::query_as(
        "SELECT status, no_tracking_by, no_tracking_reason, build_failure, build_round,
                extract(epoch FROM recheck_at - now())::float8 AS recheck_in,
                extract(epoch FROM next_round_at - now())::float8 AS next_round_in
           FROM providers WHERE code = $1",
    )
    .bind(code)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn tasks(pool: &PgPool, code: &str) -> Vec<(String, String, bool)> {
    sqlx::query_as(
        "SELECT kind, status, no_online_tracking FROM repair_tasks WHERE adapter_key = $1
          ORDER BY created_at, id",
    )
    .bind(code)
    .fetch_all(pool)
    .await
    .unwrap()
}

const DAY: f64 = 86_400.0;

fn about_days(seconds: Option<f64>, days: f64) -> bool {
    seconds.is_some_and(|s| (s - days * DAY).abs() < 120.0)
}

/// A user's request for "Offline Carriers" by its name: the courier is started by it.
async fn user_tracks_by_name(
    pool: &PgPool,
    app: &Router,
    email: &str,
    org: &str,
) -> (String, String) {
    let (_, key) = common::user_of(pool, email, org).await;
    let reply = track(
        app,
        &key,
        json!({ "new_courier": true, "provider_name": "Offline Carriers", "tracking_number": "OC-1001" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    (reply.body["id"].as_str().unwrap().to_string(), key)
}

async fn insert_adapter(pool: &PgPool, code: &str) {
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.' || code || '.jobs' FROM providers WHERE code = $2",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .execute(pool)
    .await
    .unwrap();
}

async fn fail_open_task(pool: &PgPool, code: &str) {
    sqlx::query(
        "UPDATE repair_tasks SET status = 'failed', failure_reason = 'the checks did not pass',
                finished_at = now() - interval '1 hour', claim_token = NULL
          WHERE adapter_key = $1 AND status IN ('pending', 'running')",
    )
    .bind(code)
    .execute(pool)
    .await
    .unwrap();
}

/// Fails every try of the current round, which ends it.
async fn fail_round(pool: &PgPool, code: &str) {
    for _ in 0..onboarding::MAX_BUILD_TRIES {
        fail_open_task(pool, code).await;
        onboarding::open_build_tasks(pool).await.unwrap();
    }
}

async fn due_now(pool: &PgPool, code: &str, column: &str) {
    let sql = match column {
        "next_round_at" => {
            "UPDATE providers SET next_round_at = now() - interval '1 second' WHERE code = $1"
        }
        "recheck_at" => {
            "UPDATE providers SET recheck_at = now() - interval '1 second' WHERE code = $1"
        }
        other => panic!("{other}"),
    };
    sqlx::query(sql).bind(code).execute(pool).await.unwrap();
}

// ----------------------------------------------------------------------------- the verdict

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_search_that_worked_and_found_no_own_site_marks_the_courier_and_tells_the_user_plainly(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (request, key) = user_tracks_by_name(&pool, &app, "u@acme.example.com", "Acme").await;
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "discover");
    let reply = result(&internal, task, &token, verdict("no_own_site")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);

    let c = courier(&pool, "offlinecarriers").await;
    assert_eq!(c.status, "no_online_tracking");
    assert_eq!(c.no_tracking_by.as_deref(), Some("discovery"));
    assert_eq!(
        c.no_tracking_reason.as_deref(),
        Some(onboarding::NO_OWN_SITE)
    );
    assert!(about_days(c.recheck_in, 60.0), "{:?}", c.recheck_in);
    assert_eq!(
        tasks(&pool, "offlinecarriers").await,
        vec![("discover".into(), "failed".into(), true)],
        "the verdict is recorded and is no failed try"
    );

    let view = get(&app, &format!("/v1/tracking-requests/{request}"), &key).await;
    assert_eq!(view.body["stage"], "no_online_tracking");
    let message = view.body["message"].as_str().unwrap();
    assert!(
        message.starts_with("Offline Carriers has no online tracking. Ask them directly"),
        "{message}"
    );
    assert!(
        message.contains(&format!("courier update {request}")),
        "{message}"
    );
    // Nothing is looked up for it: a lookup held for the build is dropped when it comes due.
    sqlx::query("UPDATE shipments SET next_poll_at = now() WHERE tracking_number = 'OC-1001'")
        .execute(&pool)
        .await
        .unwrap();
    courier_engine::services::polling::poll_due(&pool, 10)
        .await
        .unwrap();
    let after: Option<String> = sqlx::query_scalar(
        "SELECT next_poll_at::text FROM shipments WHERE tracking_number = 'OC-1001'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        after, None,
        "polling stops for a courier with no online tracking"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agents_verdict_on_a_new_courier_is_taken_and_spends_no_more_tries(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "new_provider");
    let reply = result(&internal, task, &token, verdict("agent")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "no_online_tracking");
    assert_eq!(c.no_tracking_by.as_deref(), Some("agent"));
    assert!(
        c.no_tracking_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(onboarding::AGENT_NO_TRACKING)),
        "{:?}",
        c.no_tracking_reason
    );
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    assert_eq!(tasks(&pool, &code).await.len(), 1, "no further try");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agents_verdict_during_a_repair_of_a_live_courier_is_ignored(pool: PgPool) {
    // Hostile: a page that talks the AI into "no tracking" must not take a live courier down.
    let internal = internal(&pool);
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, request)
         VALUES ($1, 'repair', 'dummy', '0.1.0', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "repair");
    let reply = result(&internal, task, &token, verdict("agent")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(courier(&pool, "dummy").await.status, "live");
    assert_eq!(
        tasks(&pool, "dummy").await,
        vec![("repair".into(), "failed".into(), false)],
        "an ordinary failed repair"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_verdict_for_a_courier_that_has_an_adapter_changes_nothing(pool: PgPool) {
    // Hostile: the adapter arrived (its migration ran) while another try still ran.
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (task, token, _) = claim(&internal).await;
    insert_adapter(&pool, &code).await;
    let reply = result(&internal, task, &token, verdict("agent")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(courier(&pool, &code).await.status, "building");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, &code).await.status, "live");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_verdict_of_the_wrong_kind_for_the_task_is_an_ordinary_failure(pool: PgPool) {
    // A search reporting "agent", or a build reporting what only a search can tell.
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (task, token, _) = claim(&internal).await;
    let reply = result(&internal, task, &token, verdict("no_own_site")).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(courier(&pool, &code).await.status, "building");
    assert_eq!(
        tasks(&pool, &code).await,
        vec![("new_provider".into(), "failed".into(), false)]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_unknown_verdict_kind_is_refused_with_422(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (task, token, _) = claim(&internal).await;
    for body in [
        verdict("closed_for_good"),
        verdict(""),
        json!({ "status": "failed", "reason": "x",
                "no_online_tracking": { "kind": "agent", "extra": 1 } }),
        json!({ "status": "failed", "reason": "x", "no_online_tracking": "agent" }),
    ] {
        let reply = result(&internal, task, &token, body.clone()).await;
        assert_eq!(reply.status, 422, "{body} {:?}", reply.body);
    }
    assert_eq!(courier(&pool, &code).await.status, "building");
    assert_eq!(
        tasks(&pool, &code).await,
        vec![("new_provider".into(), "running".into(), false)],
        "the task still runs"
    );
}

// ----------------------------------------------------------------------------- requests

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_later_request_for_the_courier_is_answered_at_once_without_a_search_or_a_build(
    pool: PgPool,
) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Quiet Freight").await;
    let admin = onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    assert_eq!(admin, onboarding::AdminMarked::Marked);
    let before = tasks(&pool, &code).await.len();
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "QF-77" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["stage"], "no_online_tracking");
    assert_eq!(
        tasks(&pool, &code).await.len(),
        before,
        "no search, no build"
    );
    let next: Option<String> = sqlx::query_scalar(
        "SELECT next_poll_at::text FROM shipments WHERE tracking_number = 'QF-77'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(next, None, "nothing is scheduled");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(tasks(&pool, &code).await.len(), before);
    // A refresh says so plainly.
    let refresh = call(
        &app,
        Method::POST,
        &format!(
            "/v1/tracking-requests/{}/refresh",
            reply.body["id"].as_str().unwrap()
        ),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.status, 409);
    assert_eq!(refresh.body["error"]["code"], "no_online_tracking");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn another_organization_typing_the_same_name_joins_it(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    user_tracks_by_name(&pool, &app, "u@acme.example.com", "Acme").await;
    let (task, token, _) = claim(&internal).await;
    result(&internal, task, &token, verdict("no_own_site")).await;
    let providers_before: i64 = sqlx::query_scalar("SELECT count(*) FROM providers")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (_, other) = common::user_of(&pool, "o@other.example.com", "Other").await;
    let reply = track(
        &app,
        &other,
        json!({ "new_courier": true, "provider_name": "offline carriers", "tracking_number": "OC-2002" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_code"], "offlinecarriers");
    assert_eq!(reply.body["stage"], "no_online_tracking");
    let providers_after: i64 = sqlx::query_scalar("SELECT count(*) FROM providers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(providers_after, providers_before, "no second courier");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_similar_name_is_not_suggested_to_another_organization(pool: PgPool) {
    // Hostile: another organization's courier is never named to strangers.
    let app = app(&pool);
    let internal = internal(&pool);
    user_tracks_by_name(&pool, &app, "u@acme.example.com", "Acme").await;
    let (task, token, _) = claim(&internal).await;
    result(&internal, task, &token, verdict("no_own_site")).await;
    let (_, other) = common::user_of(&pool, "o@other.example.com", "Other").await;
    let reply = track(
        &app,
        &other,
        json!({ "provider_name": "Offline Carrier", "tracking_number": "OC-3003" }),
    )
    .await;
    // Not suggested: the user is asked whether it is a new courier (2026-12-09).
    assert_eq!(
        reply.body["error"]["code"], "unknown_courier",
        "{:?}",
        reply.body
    );
    assert!(
        !reply.body.to_string().contains("offlinecarriers"),
        "{:?}",
        reply.body
    );
    let reply = track(
        &app,
        &other,
        json!({ "provider_name": "Offline Carrier", "tracking_number": "OC-3003",
                "new_courier": true }),
    )
    .await;
    assert!(
        !reply.body.to_string().contains("offlinecarriers"),
        "{:?}",
        reply.body
    );
    // A new courier of its own was started instead.
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_ne!(reply.body["provider_code"], "offlinecarriers");
}

// ----------------------------------------------------------------------------- re-checks

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_re_check_starts_after_60_days_only_while_somebody_waits(pool: PgPool) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Quiet Freight").await;
    onboarding::mark_no_tracking_by_admin(&pool, &code, Some("no tracking page"), None)
        .await
        .unwrap();
    due_now(&pool, &code, "recheck_at").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(
        courier(&pool, &code).await.status,
        "no_online_tracking",
        "nobody waits: no AI is spent"
    );
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "QF-1" }),
    )
    .await;
    assert_eq!(reply.status, 201);
    let before = tasks(&pool, &code).await.len();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "building");
    assert_eq!(
        c.no_tracking_by.as_deref(),
        Some("admin"),
        "kept: a re-check"
    );
    assert_eq!(tasks(&pool, &code).await.len(), before + 1, "a new build");
    // Its waiting lookup is scheduled again.
    let next: Option<String> = sqlx::query_scalar(
        "SELECT next_poll_at::text FROM shipments WHERE tracking_number = 'QF-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(next.is_some());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_re_check_that_fails_returns_to_no_online_tracking_not_failed(pool: PgPool) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Quiet Freight").await;
    track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "QF-1" }),
    )
    .await;
    fail_open_task(&pool, &code).await;
    onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    due_now(&pool, &code, "recheck_at").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, &code).await.status, "building");
    fail_round(&pool, &code).await;
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "no_online_tracking");
    assert_eq!(c.build_failure, None);
    assert_eq!(c.next_round_in, None, "no automatic build round");
    assert!(about_days(c.recheck_in, 60.0), "{:?}", c.recheck_in);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_re_check_that_builds_an_adapter_goes_live_and_clears_the_reason(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    onboarding::mark_no_tracking_by_admin(&pool, &code, None, None)
        .await
        .unwrap();
    assert_eq!(
        onboarding::retry_provider(&pool, &code).await.unwrap(),
        Retried::Started,
        "the admin's retry re-checks at once"
    );
    assert_eq!(courier(&pool, &code).await.status, "building");
    insert_adapter(&pool, &code).await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "live");
    assert_eq!(c.no_tracking_reason, None);
    assert_eq!(c.no_tracking_by, None);
    assert_eq!(c.recheck_in, None);
}

// ----------------------------------------------------------------------------- the admin

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_platform_admin_marks_a_courier_no_online_tracking(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/no-tracking"),
        Some(&admin),
        Some(json!({ "reason": "they said on the phone they have no website" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["status"], "no_online_tracking");
    assert_eq!(
        reply.body["no_tracking_reason"],
        "they said on the phone they have no website"
    );
    assert!(reply.body["recheck_at"].is_string());
    assert_eq!(
        tasks(&pool, &code).await,
        vec![("new_provider".into(), "failed".into(), false)],
        "its open build task ended"
    );
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'provider.no_tracking'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 1);
    // GET /v1/providers shows the platform admin why, and nobody else.
    let list = get(&app, "/v1/providers", &admin).await;
    let row = list.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == code.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["status"], "no_online_tracking");
    assert!(row["no_tracking_reason"].is_string());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organization_admin_or_a_user_gets_404_for_the_admin_routes(pool: PgPool) {
    // Hostile: only a platform admin decides about a courier every organization shares.
    let app = app(&pool);
    let (code, org_admin) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (_, user) = common::user_of(&pool, "u@acme.example.com", "Acme").await;
    for key in [&org_admin, &user] {
        for path in [
            format!("/v1/providers/{code}/no-tracking"),
            format!("/v1/providers/{code}/retry"),
        ] {
            let reply = call(&app, Method::POST, &path, Some(key), Some(json!({}))).await;
            assert_eq!(reply.status, 404, "{path} {:?}", reply.body);
        }
    }
    assert_eq!(courier(&pool, &code).await.status, "building");
    let list = get(&app, "/v1/providers", &org_admin).await;
    assert!(
        !list.body.to_string().contains("no_tracking_reason")
            && !list.body.to_string().contains("build_round"),
        "{:?}",
        list.body
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_with_an_adapter_answers_409(pool: PgPool) {
    let app = app(&pool);
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers/dummy/no-tracking",
        Some(&admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "courier_has_adapter");
    assert_eq!(courier(&pool, "dummy").await.status, "live");
    let unknown = call(
        &app,
        Method::POST,
        "/v1/providers/nosuchcourier/no-tracking",
        Some(&admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(unknown.status, 404);
    let bad = call(
        &app,
        Method::POST,
        "/v1/providers/dummy/no-tracking",
        Some(&admin),
        Some(json!({ "reason": "line\u{1b}[2J" })),
    )
    .await;
    assert_eq!(bad.status, 422, "{:?}", bad.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_admins_retry_answers_409_for_a_courier_that_did_not_fail(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_with_address(&pool, &app, "Quiet Freight").await;
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/retry"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "not_failed");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn retry_of_a_merged_but_undeployed_courier_opens_no_second_build(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_with_address(&pool, &app, "Slow Freight").await;
    sqlx::query(
        "UPDATE repair_tasks SET status = 'published',
                commit_sha = 'abcdef1234567890abcdef1234567890abcdef12',
                finished_at = now() - interval '8 hours', merged_at = now() - interval '7 hours'
          WHERE adapter_key = $1",
    )
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "failed");
    assert_eq!(c.next_round_in, None, "no automatic round for it");
    let before = tasks(&pool, &code).await.len();
    assert_eq!(
        onboarding::retry_provider(&pool, &code).await.unwrap(),
        Retried::MergedNotDeployed
    );
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/retry"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "adapter_merged_not_deployed");
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("courier-auto-update")
    );
    // Even with a round forced due, none starts.
    due_now(&pool, &code, "next_round_at").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, &code).await.status, "failed");
    assert_eq!(tasks(&pool, &code).await.len(), before, "no second build");
}

// ----------------------------------------------------------------------------- rounds (7.4)

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_build_starts_again_after_1_3_and_7_days_and_then_stays_failed(pool: PgPool) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Busy Freight").await;
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "BF-1" }),
    )
    .await;
    assert_eq!(reply.status, 201);
    for (round, wait) in [(1, 1.0), (2, 3.0), (3, 7.0)] {
        fail_round(&pool, &code).await;
        let c = courier(&pool, &code).await;
        assert_eq!(c.status, "failed", "round {round}");
        assert_eq!(c.build_round, round);
        assert!(
            about_days(c.next_round_in, wait),
            "round {round}: {:?}",
            c.next_round_in
        );
        due_now(&pool, &code, "next_round_at").await;
        onboarding::open_build_tasks(&pool).await.unwrap();
        let c = courier(&pool, &code).await;
        assert_eq!(c.status, "building", "round {}", round + 1);
        assert_eq!(c.build_round, round + 1);
        assert_eq!(c.build_failure, None);
    }
    fail_round(&pool, &code).await;
    let c = courier(&pool, &code).await;
    assert_eq!(c.status, "failed");
    assert_eq!(c.build_round, 4);
    assert_eq!(
        c.next_round_in, None,
        "after the fourth round it stays failed"
    );
    // Every round spent its own three tries.
    let failed = tasks(&pool, &code)
        .await
        .into_iter()
        .filter(|(_, status, _)| status == "failed")
        .count();
    assert_eq!(failed, 12);
    // The admin's retry starts counting rounds from one again.
    assert!(onboarding::retry(&pool, &code).await.unwrap());
    assert_eq!(courier(&pool, &code).await.build_round, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_round_waits_for_a_waiting_request(pool: PgPool) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Busy Freight").await;
    fail_round(&pool, &code).await;
    due_now(&pool, &code, "next_round_at").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(
        courier(&pool, &code).await.status,
        "failed",
        "nobody waits: no AI is spent"
    );
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "BF-2" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, &code).await.status, "building");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_request_to_a_courier_with_a_scheduled_round_is_kept_and_says_when(pool: PgPool) {
    let app = app(&pool);
    let (code, key) = added_with_address(&pool, &app, "Busy Freight").await;
    fail_round(&pool, &code).await;
    let date: String = sqlx::query_scalar(
        "SELECT to_char(next_round_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') FROM providers
          WHERE code = $1",
    )
    .bind(&code)
    .fetch_one(&pool)
    .await
    .unwrap();
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": code, "tracking_number": "BF-3" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    // Phase 9: plain for the user, with the time of the next try; the backend stage is the
    // platform admins' (dto unit tests).
    assert_eq!(reply.body["stage"], "looking_up");
    assert_eq!(
        reply.body["message"],
        format!(
            "The system could not learn to read Busy Freight's tracking yet. It tries again by \
             itself after {date} UTC, and your result comes then."
        )
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_rejected_site_failure_and_a_login_wait_are_never_retried_by_themselves(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    // Rejected sites: an admin turned every proposal down.
    let (_, key) = common::org_admin_of(&pool, "admin@acme.example.com", "Acme").await;
    let reply = add(&app, &key, json!({ "name": "Look Alike" })).await;
    assert_eq!(reply.status, 202);
    for n in 0..MAX_REJECTIONS {
        let (task, token, _) = claim(&internal).await;
        let found = call_with_claim(
            &internal,
            Method::POST,
            &format!("/internal/v1/repairs/{task}/found"),
            Some(REPAIR_TOKEN),
            Some(&token),
            Some(json!({ "url": format!("https://www.lookalike{n}.example/"),
                         "evidence": { "status": 200 } })),
        )
        .await;
        assert_eq!(found.status, 204, "{:?}", found.body);
        discovery::reject(
            &pool,
            "lookalike",
            discovery::Decider { user_id: None },
            None,
        )
        .await
        .unwrap();
    }
    let c = courier(&pool, "lookalike").await;
    assert_eq!(c.status, "failed");
    assert_eq!(c.next_round_in, None);

    // A build waiting for a login.
    let reply = add(
        &app,
        &key,
        json!({ "name": "Locked Freight", "tracking_url": "https://track.locked.example/",
                "needs_login": true }),
    )
    .await;
    assert_eq!(reply.status, 202);
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["adapter_key"], "lockedfreight");
    let reply = result(
        &internal,
        task,
        &token,
        json!({ "status": "failed", "reason": "no login", "login_missing": true }),
    )
    .await;
    assert_eq!(reply.status, 204);
    let c = courier(&pool, "lockedfreight").await;
    assert_eq!(c.status, "failed");
    assert_eq!(c.next_round_in, None);
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, "lockedfreight").await.status, "failed");
}

// ----------------------------------------------------------------------------- live without adapter

/// A courier row inserted by hand: live by default, no adapter.
async fn hand_inserted(pool: &PgPool, code: &str, url: Option<&str>) {
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms,
                                tracking_url, hosts)
         VALUES ($1, $2, 'Hand Made', 'scrape', 20000, 900000, 30000, 3, 5000, 300000, $3,
                 CASE WHEN $3::text IS NULL THEN '{}'::text[] ELSE ARRAY['track.hand.example'] END)",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .bind(url)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_live_courier_with_no_adapter_starts_a_build_and_keeps_the_request(pool: PgPool) {
    let app = app(&pool);
    hand_inserted(&pool, "handmade", Some("https://track.hand.example/")).await;
    let (_, key) = common::user(&pool, "u@example.com").await;
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": "handmade", "tracking_number": "HM-1" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["stage"], "looking_up");
    assert_eq!(courier(&pool, "handmade").await.status, "building");
    assert_eq!(
        tasks(&pool, "handmade").await,
        vec![("new_provider".into(), "pending".into(), false)]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_whose_adapter_is_switched_off_does_not_start_a_build(pool: PgPool) {
    let app = app(&pool);
    sqlx::query("UPDATE adapters SET enabled = false WHERE key = 'dummy'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, key) = common::user(&pool, "u@example.com").await;
    let reply = common::track(&app, &key, "DUMMY-1").await;
    assert_ne!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(courier(&pool, "dummy").await.status, "live");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert!(tasks(&pool, "dummy").await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_hand_inserted_live_row_with_a_waiting_request_is_picked_up_by_the_loop(pool: PgPool) {
    hand_inserted(&pool, "handmade", None).await;
    // A request kept from before (an older Engine): an active request on its shipment.
    let (user, _) = common::user(&pool, "u@example.com").await;
    sqlx::query(
        "WITH s AS (INSERT INTO shipments (id, provider_id, tracking_number, access_scope)
                    SELECT $1, id, 'HM-2', 'public' FROM providers WHERE code = 'handmade'
                    RETURNING id)
         INSERT INTO tracking_requests (id, user_id, shipment_id) SELECT $2, $3, id FROM s",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (status, discovery): (String, Option<String>) =
        sqlx::query_as("SELECT status, discovery FROM providers WHERE code = 'handmade'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "building");
    assert_eq!(
        discovery.as_deref(),
        Some("searching"),
        "no address: searched for"
    );
    assert_eq!(
        tasks(&pool, "handmade").await,
        vec![("discover".into(), "pending".into(), false)]
    );
    // Without a waiting request nothing happens to such a row.
    hand_inserted(&pool, "idlemade", None).await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(courier(&pool, "idlemade").await.status, "live");
}
