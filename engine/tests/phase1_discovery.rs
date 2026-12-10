//! Phase 1 (Review_1 features): a courier added by its name only, its site found by the repair
//! service (since Phase 9 chosen by the Engine's checks and proved by the build, with a
//! platform admin's approval or rejection as an override); an unknown courier asked for by an
//! organization's admin is added that way. The Phase 9 rules themselves are in
//! phase9_site_proof.rs.

mod common;

use axum::{Router, http::Method};
use common::{app, call, call_with_claim, count, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::PgSecretStore,
        crypto::MasterKey,
        discovery::{self, MAX_REJECTIONS, REJECTED_FAILURE},
        onboarding,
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

async fn add(app: &Router, key: &str, body: Value) -> common::Reply {
    call(app, Method::POST, "/v1/providers", Some(key), Some(body)).await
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

/// (kind, status, request) of a courier's tasks, oldest first.
async fn tasks(pool: &PgPool, code: &str) -> Vec<(String, String, Value)> {
    sqlx::query_as(
        "SELECT kind, status, request FROM repair_tasks WHERE adapter_key = $1
          ORDER BY created_at, id",
    )
    .bind(code)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn courier(
    pool: &PgPool,
    code: &str,
) -> (String, Option<String>, Option<String>, Vec<String>) {
    sqlx::query_as("SELECT status, discovery, tracking_url, hosts FROM providers WHERE code = $1")
        .bind(code)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Claims the next task as the repair service: (task id, claim token, the claim's body).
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

async fn found(
    internal: &Router,
    task: Uuid,
    token: &str,
    url: &str,
    evidence: Value,
) -> common::Reply {
    call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/found"),
        Some(REPAIR_TOKEN),
        Some(token),
        Some(json!({ "url": url, "evidence": evidence })),
    )
    .await
}

fn evidence() -> Value {
    json!({ "name_in_domain": true, "status": 200, "candidates": ["track.acmeship.example"] })
}

/// Adds "Acme Ship" by its name as an organization's admin, and returns its code and the key.
async fn added_by_name(pool: &PgPool, app: &Router) -> (String, String) {
    let (_, key) = common::org_admin_of(pool, "a@acme.example.com", "Acme").await;
    let reply = add(app, &key, json!({ "name": "Acme Ship" })).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    assert_eq!(reply.body["discovery"], "searching");
    (reply.body["code"].as_str().unwrap().to_string(), key)
}

/// Claims the open discovery task and reports `url` as found.
async fn find(pool: &PgPool, internal: &Router, url: &str) {
    let (task, token, _) = claim(internal).await;
    let reply = found(internal, task, &token, url, evidence()).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let _ = pool;
}

// ----------------------------------------------------------------------------- adding by name

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_added_by_its_name_only_is_searched_for_first(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    assert_eq!(code, "acmeship");
    let (status, discovery, url, hosts) = courier(&pool, &code).await;
    assert_eq!(status, "building");
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!(url, None);
    assert!(hosts.is_empty());
    // A discovery task, and no build task: nothing is built before a site is approved.
    let tasks = tasks(&pool, &code).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        (tasks[0].0.as_str(), tasks[0].1.as_str()),
        ("discover", "pending")
    );
    assert_eq!(
        tasks[0].2,
        json!({ "code": "acmeship", "name": "Acme Ship", "rejected_hosts": [] })
    );
    // The organization's admin sees where it stands.
    let (_, key) = common::org_admin_of(&pool, "b@acme.example.com", "Acme").await;
    let listed = get(&app, "/v1/providers?limit=200", &key).await;
    let row = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "acmeship")
        .unwrap()
        .clone();
    assert_eq!(row["discovery"], "searching");
    // A courier added with its address has no discovery field at all (unchanged answer).
    let dummy = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "dummy")
        .unwrap()
        .clone();
    assert!(dummy.get("discovery").is_none(), "{dummy}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn hosts_without_an_address_are_refused(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let reply = add(
        &app(&pool),
        &key,
        json!({ "name": "Hosty", "hosts": ["api.hosty.example"] }),
    )
    .await;
    assert_eq!(reply.status, 422);
    assert_eq!(count(&pool, "repair_tasks").await, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_row_inserted_by_hand_with_its_name_only_is_searched_for(pool: PgPool) {
    // Review_1: a raw row needed six timer columns; they have defaults now.
    sqlx::query(
        "INSERT INTO providers (id, code, name, status) VALUES ($1, 'handmade', 'Handmade', 'building')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    let (_, discovery, _, _) = courier(&pool, "handmade").await;
    assert_eq!(discovery.as_deref(), Some("searching"));
    let tasks = tasks(&pool, "handmade").await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].0, "discover");
}

// ----------------------------------------------------------------------------- the service's report

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_discovery_task_gets_no_login_no_numbers_and_cannot_publish(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    // A platform login stored for the courier is not handed to a search.
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let internal = internal(&pool);
    let store = PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap());
    let reply = call(
        &api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store)),
        Method::PUT,
        &format!("/v1/providers/{code}/login"),
        Some(&admin),
        Some(json!({ "login": { "api_key": "platform-key-123456" } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "discover");
    assert_eq!(body["samples"], json!([]));
    assert_eq!(body["trial_numbers"], json!([]));
    let login = call_with_claim(
        &internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/login"),
        Some(REPAIR_TOKEN),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(login.status, 204);
    // It ends with a site, never with a commit.
    let published = call_with_claim(
        &internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/result"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({ "status": "published", "commit_sha": "a".repeat(40), "summary": "x" })),
    )
    .await;
    assert_eq!(published.status, 404);
    assert_eq!(tasks(&pool, &code).await[0].1, "running");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_a_public_https_site_with_bounded_evidence_is_taken(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let internal = internal(&pool);
    let (task, token, _) = claim(&internal).await;
    for url in [
        "http://track.acmeship.example/",
        "https://10.0.0.5/track",
        "https://127.0.0.1.nip.io/",
        "https://engine.internal/x",
        "https://acmeship.example@evil.example/",
        "javascript:alert(1)",
        "",
    ] {
        let reply = found(&internal, task, &token, url, evidence()).await;
        assert_eq!(reply.status, 422, "{url}");
    }
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship.example/",
        json!(["x"]),
    )
    .await;
    assert_eq!(reply.status, 422);
    let big = json!({ "page": "x".repeat(discovery::MAX_EVIDENCE_BYTES) });
    let reply = found(&internal, task, &token, "https://acmeship.example/", big).await;
    assert_eq!(reply.status, 422);
    // Another claim's token, or no token: nothing.
    let stranger = Uuid::now_v7().to_string();
    let reply = found(
        &internal,
        task,
        &stranger,
        "https://acmeship.example/",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 404);
    // Still searching, the task still running.
    assert_eq!(courier(&pool, &code).await.1.as_deref(), Some("searching"));
    assert_eq!(tasks(&pool, &code).await[0].1, "running");

    let reply = found(
        &internal,
        task,
        &token,
        "https://track.acmeship.example/status?awb=",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    // Chosen by the checks at once (Phase 9): nobody is asked.
    assert_eq!(courier(&pool, &code).await.1.as_deref(), Some("approved"));
    assert_eq!(tasks(&pool, &code).await[0].1, "done");
    // Told again: the task is no longer running.
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship.example/",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 404);
    // No admin is asked, and nothing is built until a requester's number can prove the site.
    let alerts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM alerts WHERE kind = 'domain_waiting'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(alerts, 0);
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    assert_eq!(tasks(&pool, &code).await.len(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_search_counts_as_a_try_and_three_fail_the_courier(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let internal = internal(&pool);
    for round in 0..onboarding::MAX_BUILD_TRIES {
        let (task, token, _) = claim(&internal).await;
        let reply = call_with_claim(
            &internal,
            Method::POST,
            &format!("/internal/v1/repairs/{task}/result"),
            Some(REPAIR_TOKEN),
            Some(&token),
            Some(json!({ "status": "failed", "reason": "no search result named the courier" })),
        )
        .await;
        assert_eq!(reply.status, 204);
        // The pause between tries is over.
        sqlx::query(
            "UPDATE repair_tasks SET finished_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
        onboarding::open_build_tasks(&pool).await.unwrap();
        let (status, ..) = courier(&pool, &code).await;
        if round + 1 < onboarding::MAX_BUILD_TRIES {
            assert_eq!(status, "building");
        } else {
            assert_eq!(status, "failed");
        }
    }
    let failure: String = sqlx::query_scalar("SELECT build_failure FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(failure.contains("site could not be found"), "{failure}");
    assert!(
        failure.contains("no search result named the courier"),
        "{failure}"
    );
    // retry-provider searches again, with a fresh round.
    assert!(onboarding::retry(&pool, &code).await.unwrap());
    let (status, discovery, ..) = courier(&pool, &code).await;
    assert_eq!(
        (status.as_str(), discovery.as_deref()),
        ("building", Some("searching"))
    );
    assert_eq!(tasks(&pool, &code).await.last().unwrap().1, "pending");
}

// ----------------------------------------------------------------------------- the admin's decision

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_a_platform_admin_sees_and_decides(pool: PgPool) {
    let app = app(&pool);
    let (code, org_admin) = added_by_name(&pool, &app).await;
    find(&pool, &internal(&pool), "https://track.acmeship.example/").await;
    let (_, user) = common::user_of(&pool, "u@acme.example.com", "Acme").await;
    for key in [org_admin.as_str(), user.as_str()] {
        let view = get(&app, &format!("/v1/providers/{code}/discovery"), key).await;
        assert_eq!(view.status, 403);
        assert_eq!(view.body["error"]["code"], "platform_admin_only");
        for decision in ["approve", "reject"] {
            let reply = call(
                &app,
                Method::POST,
                &format!("/v1/providers/{code}/discovery/{decision}"),
                Some(key),
                Some(json!({})),
            )
            .await;
            assert_eq!(reply.status, 403, "{decision}");
        }
    }
    assert_eq!(courier(&pool, &code).await.1.as_deref(), Some("approved"));

    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let view = get(&app, &format!("/v1/providers/{code}/discovery"), &admin).await;
    assert_eq!(view.status, 200);
    assert_eq!(view.body["discovery"], "approved");
    assert_eq!(view.body["site_approved_by"], "auto");
    assert_eq!(
        view.body["discovered_url"],
        "https://track.acmeship.example/"
    );
    // The service's evidence as it came, with what the checks dropped; the candidates kept.
    assert_eq!(
        view.body["evidence"]["candidates"],
        evidence()["candidates"]
    );
    assert_eq!(view.body["evidence"]["dropped"], json!([]));
    assert_eq!(view.body["candidates"][0]["host"], "track.acmeship.example");
    let missing = get(&app, "/v1/providers/nosuch/discovery", &admin).await;
    assert_eq!(missing.status, 404);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_approved_site_becomes_the_only_host_and_the_adapter_is_built(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let approve = |body: Value| {
        let app = app.clone();
        let admin = admin.clone();
        let path = format!("/v1/providers/{code}/discovery/approve");
        async move { call(&app, Method::POST, &path, Some(&admin), Some(body)).await }
    };
    // Nothing waits yet.
    let reply = approve(json!({})).await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "not_waiting_for_approval");

    find(
        &pool,
        &internal(&pool),
        "https://track.acmeship.example/status?awb=",
    )
    .await;
    let reply = approve(json!({ "extra": true })).await;
    assert_eq!(reply.status, 422);
    let reply = approve(json!({ "tracking_url": "http://10.0.0.5/" })).await;
    assert_eq!(reply.status, 422);
    let reply = approve(json!({})).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["host"], "track.acmeship.example");
    let (status, discovery, url, hosts) = courier(&pool, &code).await;
    assert_eq!(status, "building");
    assert_eq!(discovery.as_deref(), Some("approved"));
    // Phase 6: only the readable part of an address is kept (a query is never shown to the AI).
    assert_eq!(
        url.as_deref(),
        Some("https://track.acmeship.example/status")
    );
    assert_eq!(hosts, ["track.acmeship.example"]);
    // The build task is open, fenced to the approved host.
    let tasks = tasks(&pool, &code).await;
    let build = tasks.last().unwrap();
    assert_eq!(
        (build.0.as_str(), build.1.as_str()),
        ("new_provider", "pending")
    );
    assert_eq!(build.2["hosts"], json!(["track.acmeship.example"]));
    assert_eq!(
        build.2["tracking_url"],
        "https://track.acmeship.example/status"
    );
    // Approved once: a second approval finds nothing waiting.
    assert_eq!(approve(json!({})).await.status, 409);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'provider.site_approved'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_admin_may_approve_an_address_of_their_own_instead(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    find(
        &pool,
        &internal(&pool),
        "https://acmeship-tracking.example/",
    )
    .await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/discovery/approve"),
        Some(&admin),
        Some(json!({ "tracking_url": "https://www.acmeship.example/track" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let (_, _, url, hosts) = courier(&pool, &code).await;
    assert_eq!(url.as_deref(), Some("https://www.acmeship.example/track"));
    assert_eq!(hosts, ["www.acmeship.example"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_rejected_host_is_never_taken_again_and_three_rejections_fail_the_courier(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let internal = internal(&pool);
    let reject = |reason: &'static str| {
        let app = app.clone();
        let admin = admin.clone();
        let path = format!("/v1/providers/{code}/discovery/reject");
        async move {
            call(
                &app,
                Method::POST,
                &path,
                Some(&admin),
                Some(json!({ "reason": reason })),
            )
            .await
        }
    };
    find(&pool, &internal, "https://acmeship-parcels.example/").await;
    let reply = reject("a reseller, not the courier").await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["discovery"], "searching");
    let (status, discovery, ..) = courier(&pool, &code).await;
    assert_eq!(
        (status.as_str(), discovery.as_deref()),
        ("building", Some("searching"))
    );
    // A new search, told which host not to propose; the rejected host is refused if it is.
    let (task, token, body) = claim(&internal).await;
    assert_eq!(
        body["request"]["rejected_hosts"],
        json!(["acmeship-parcels.example"])
    );
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship-parcels.example/x",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 422);
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship-two.example/",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 204);
    assert_eq!(reject("no").await.status, 200);
    find(&pool, &internal, "https://acmeship-three.example/").await;
    let reply = reject("no").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["status"], "failed");
    let (status, ..) = courier(&pool, &code).await;
    assert_eq!(status, "failed");
    let view = discovery::view(&pool, &code).await.unwrap().unwrap();
    assert_eq!(view.rejected_hosts.len(), MAX_REJECTIONS);
    assert_eq!(view.build_failure.as_deref(), Some(REJECTED_FAILURE));
    // Nothing is left to reject; no admin was ever asked to approve.
    assert_eq!(reject("no").await.status, 409);
    let alerts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM alerts WHERE kind = 'domain_waiting'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(alerts, 0);
    let failed: i64 = sqlx::query_scalar("SELECT count(*) FROM alerts WHERE kind = 'build_failed'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(failed, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_rejection_reason_is_bounded(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    find(&pool, &internal(&pool), "https://acmeship-x.example/").await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/discovery/reject"),
        Some(&admin),
        Some(json!({ "reason": "x".repeat(501) })),
    )
    .await;
    assert_eq!(reply.status, 422);
    assert_eq!(courier(&pool, &code).await.1.as_deref(), Some("approved"));
}

// ----------------------------------------------------------------------------- an unknown courier asked for

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organizations_admin_asking_for_an_unknown_courier_starts_it(pool: PgPool) {
    let app = app(&pool);
    let (_, org_admin) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let reply = track(
        &app,
        &org_admin,
        json!({ "provider_code": "swiftparcel", "provider_name": "Swift Parcel",
                "tracking_number": "SP123456789" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let (status, discovery, ..) = courier(&pool, "swiftparcel").await;
    assert_eq!(
        (status.as_str(), discovery.as_deref()),
        ("building", Some("searching"))
    );
    let name: String = sqlx::query_scalar("SELECT name FROM providers WHERE code = 'swiftparcel'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "Swift Parcel");
    // The lookup waits: no job is sent before the courier is live.
    assert_eq!(count(&pool, "tracking_jobs").await, 0);
    assert_eq!(tasks(&pool, "swiftparcel").await[0].0, "discover");
    // Asked again: the same request, not a second courier.
    let again = track(
        &app,
        &org_admin,
        json!({ "provider_code": "swiftparcel", "tracking_number": "SP123456789" }),
    )
    .await;
    assert_eq!(again.status, 200);
    assert_eq!(again.body["id"], reply.body["id"]);
    // Another organization does not see it, and its admin cannot start a second one.
    let (_, other_admin) = common::org_admin_of(&pool, "a@globex.example.com", "Globex").await;
    let other = track(
        &app,
        &other_admin,
        json!({ "provider_code": "swiftparcel", "tracking_number": "SP000000001" }),
    )
    .await;
    // As unknown to it as any code nobody added (bug fixes 4c4, L6): nothing says that
    // another organization is adding it.
    assert_eq!(other.status, 404);
    let couriers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM providers WHERE code = 'swiftparcel'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(couriers, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_plain_users_request_for_an_unknown_courier_starts_nothing(pool: PgPool) {
    let app = app(&pool);
    let (_, user) = common::user(&pool, "u@example.com").await;
    let reply = track(
        &app,
        &user,
        json!({ "provider_code": "typocourier", "provider_name": "Typo",
                "tracking_number": "TY1234567" }),
    )
    .await;
    assert_eq!(reply.status, 404);
    assert_eq!(count(&pool, "repair_tasks").await, 0);
    let couriers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM providers WHERE code = 'typocourier'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(couriers, 0);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_unknown_courier_needs_a_usable_code_and_name(pool: PgPool) {
    let app = app(&pool);
    let (_, org_admin) = common::org_admin(&pool, "a@example.com").await;
    // A code no courier can have stays unknown; a bad name is the caller's to fix.
    for code in ["india", "tables", "has_underscore", &"a".repeat(31)] {
        let reply = track(
            &app,
            &org_admin,
            json!({ "provider_code": code, "tracking_number": "AB1234567" }),
        )
        .await;
        assert_eq!(reply.status, 404, "{code}");
    }
    let reply = track(
        &app,
        &org_admin,
        json!({ "provider_code": "quoted", "provider_name": "Bad \"name\"",
                "tracking_number": "AB1234567" }),
    )
    .await;
    assert_eq!(reply.status, 422);
    assert_eq!(reply.body["error"]["details"]["field"], "provider_name");
    assert_eq!(count(&pool, "repair_tasks").await, 0);
    // No daily limit (the owner's decision, Phase 3).
    for i in 0..7 {
        let reply = track(
            &app,
            &org_admin,
            json!({ "provider_code": format!("courier{i}"), "tracking_number": "AB1234567" }),
        )
        .await;
        assert_eq!(reply.status, 201, "{:?}", reply.body);
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_known_courier_ignores_the_name_and_an_unknown_field_is_refused(pool: PgPool) {
    let app = app(&pool);
    let (_, org_admin) = common::org_admin(&pool, "a@example.com").await;
    let reply = track(
        &app,
        &org_admin,
        json!({ "provider_code": "dummy", "provider_name": "Something Else",
                "tracking_number": "DUMMY-OK-1" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let name: String = sqlx::query_scalar("SELECT name FROM providers WHERE code = 'dummy'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(name, "Something Else");
    let reply = track(
        &app,
        &org_admin,
        json!({ "provider_code": "dummy", "provider_nam": "x", "tracking_number": "DUMMY-OK-2" }),
    )
    .await;
    assert_eq!(reply.status, 422);
}

// ----------------------------------------------------------------------------- review fixes

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_name_without_latin_letters_needs_its_address(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let reply = add(
        &app,
        &key,
        json!({ "name": "\u{0BA4}\u{0BAA}\u{0BBE}\u{0BB2}\u{0BCD}" }),
    )
    .await;
    assert_eq!(reply.status, 422);
    assert_eq!(reply.body["error"]["details"]["field"], "tracking_url");
    // With its address it is added as before.
    let reply = add(
        &app,
        &key,
        json!({ "name": "\u{0BA4}\u{0BAA}\u{0BBE}\u{0BB2}\u{0BCD}", "code": "tapal",
                "tracking_url": "https://tapal.example/" }),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    // Asked for in a tracking request: the name is the caller's to fix.
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": "tamilpost", "provider_name": "\u{0BA4}\u{0BAA}\u{0BBE}",
                "tracking_number": "TP1234567" }),
    )
    .await;
    assert_eq!(reply.status, 422);
    assert_eq!(reply.body["error"]["details"]["field"], "provider_name");
    // A row inserted by hand like that fails at once, with the reason.
    sqlx::query(
        "INSERT INTO providers (id, code, name, status) VALUES ($1, 'handtamil', '\u{0BA4}\u{0BAA}', 'building')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (status, ..) = courier(&pool, "handtamil").await;
    assert_eq!(status, "failed");
    assert!(tasks(&pool, "handtamil").await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn rejected_hosts_survive_a_retry_and_each_round_allows_three_more(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let internal = internal(&pool);
    for host in ["one", "two", "three"] {
        find(
            &pool,
            &internal,
            &format!("https://acmeship-{host}.example/"),
        )
        .await;
        discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
            .await
            .unwrap();
    }
    assert_eq!(courier(&pool, &code).await.0, "failed");
    assert!(onboarding::retry(&pool, &code).await.unwrap());
    let (task, token, body) = claim(&internal).await;
    assert_eq!(
        body["request"]["rejected_hosts"].as_array().unwrap().len(),
        3
    );
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship-one.example/",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 422);
    let reply = found(
        &internal,
        task,
        &token,
        "https://acmeship-four.example/",
        evidence(),
    )
    .await;
    assert_eq!(reply.status, 204);
    let outcome = discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
        .await
        .unwrap();
    assert_eq!(outcome, discovery::Rejected::SearchingAgain);
    // This round's third rejection fails it again.
    for host in ["five", "six"] {
        find(
            &pool,
            &internal,
            &format!("https://acmeship-{host}.example/"),
        )
        .await;
        let outcome = discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
            .await
            .unwrap();
        let expected = if host == "six" {
            discovery::Rejected::Failed
        } else {
            discovery::Rejected::SearchingAgain
        };
        assert_eq!(outcome, expected, "{host}");
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_round_ended_by_failed_searches_does_not_shorten_the_next(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let internal = internal(&pool);
    for host in ["one", "two"] {
        find(
            &pool,
            &internal,
            &format!("https://acmeship-{host}.example/"),
        )
        .await;
        discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
            .await
            .unwrap();
    }
    // Failed by an admin by hand meanwhile (as three failed searches would).
    sqlx::query("UPDATE providers SET status = 'failed' WHERE code = $1")
        .bind(&code)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE repair_tasks SET status = 'failed', finished_at = now() WHERE status IN ('pending', 'running')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(onboarding::retry(&pool, &code).await.unwrap());
    find(&pool, &internal, "https://acmeship-three.example/").await;
    let outcome = discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
        .await
        .unwrap();
    assert_eq!(outcome, discovery::Rejected::SearchingAgain);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_search_neither_counts_toward_nor_waits_for_the_days_ai_tasks(pool: PgPool) {
    use courier_engine::services::repairs;
    // One task a day: a build used it up.
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, request, claimed_at, attempts)
         VALUES ($1, 'repair', 'dummy', 'failed', '{}', now(), 1)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let claimed = repairs::claim_limited(&pool, 1).await.unwrap().unwrap();
    assert_eq!(
        (claimed.kind.as_str(), claimed.adapter_key.as_str()),
        ("discover", code.as_str())
    );
    // A waiting repair still waits for the next day.
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, request)
         VALUES ($1, 'repair', 'dummy', 'pending', '{}')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert!(repairs::claim_limited(&pool, 1).await.unwrap().is_none());
}

// ----------------------------------------------------------------------------- Phase 4: domains

/// Adds a courier by its name as an organization's admin; returns its code.
async fn added_named(pool: &PgPool, app: &Router, name: &str) -> String {
    let email = format!("{}@acme.example.com", name.to_lowercase().replace(' ', ""));
    let (_, key) = common::org_admin_of(pool, &email, "Acme").await;
    let reply = add(app, &key, json!({ "name": name })).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    reply.body["code"].as_str().unwrap().to_string()
}

/// Claims the open discovery task and reports `url` with `evidence`.
async fn report(internal: &Router, url: &str, evidence: Value) {
    let (task, token, body) = claim(internal).await;
    assert_eq!(body["kind"], "discover");
    let reply = found(internal, task, &token, url, evidence).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
}

/// (discovery, site_approved_by, domain, evidence.auto_approval) of a courier.
async fn site(
    pool: &PgPool,
    code: &str,
) -> (Option<String>, Option<String>, Option<String>, Value) {
    let (discovery, by, domain, evidence): (Option<String>, Option<String>, Option<String>, Option<Value>) =
        sqlx::query_as(
            "SELECT discovery, site_approved_by, domain, discovery_evidence FROM providers WHERE code = $1",
        )
        .bind(code)
        .fetch_one(pool)
        .await
        .unwrap();
    let why = evidence.map_or(Value::Null, |e| e["auto_approval"].clone());
    (discovery, by, domain, why)
}

async fn approve_as_admin(pool: &PgPool, app: &Router, code: &str, body: Value) -> common::Reply {
    let (_, admin) = common::admin(pool, &format!("ops-{code}@example.com")).await;
    call(
        app,
        Method::POST,
        &format!("/v1/providers/{code}/discovery/approve"),
        Some(&admin),
        Some(body),
    )
    .await
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn approving_sets_the_registrable_domain(pool: PgPool) {
    let app = app(&pool);
    let code = added_named(&pool, &app, "Sky King").await;
    // Chosen by the checks (Phase 9); an admin's approval makes it theirs.
    report(
        &internal(&pool),
        "https://live.skyking.co/track",
        evidence(),
    )
    .await;
    assert_eq!(site(&pool, &code).await.1.as_deref(), Some("auto"));
    let reply = approve_as_admin(&pool, &app, &code, json!({})).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["host"], "live.skyking.co");
    assert_eq!(reply.body["domain"], "skyking.co");
    assert!(reply.body.get("note").is_none());
    let (discovery, by, domain, _) = site(&pool, &code).await;
    assert_eq!(discovery.as_deref(), Some("approved"));
    assert_eq!(by.as_deref(), Some("admin"));
    assert_eq!(domain.as_deref(), Some("skyking.co"));
    // The build is told the domain, from the providers row; no negative control is asked for.
    let build = tasks(&pool, &code).await.pop().unwrap();
    assert_eq!(build.0, "new_provider");
    assert_eq!(build.2["hosts"], json!(["live.skyking.co"]));
    assert_eq!(build.2["domain"], "skyking.co");
    assert_eq!(build.2["verify_site"], false);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn approving_a_shared_host_keeps_only_the_exact_host(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    // A shared host is dropped by the checks (the courier waits for its next round); an admin
    // may still approve it as the courier's address.
    let couriers = [
        (
            "Acme Vercel",
            "https://acme.vercel.app/track",
            Some("https://acme.vercel.app/track"),
        ),
        (
            "Foo Wix",
            "https://live.foowix.example/",
            Some("https://foo.wixsite.com/track"),
        ),
    ];
    // Both found first: a build task opened by an approval would be claimed before a search.
    let mut codes = Vec::new();
    for (name, found_url, _) in couriers {
        codes.push(added_named(&pool, &app, name).await);
        report(&internal, found_url, evidence()).await;
    }
    for ((name, _, own), code) in couriers.into_iter().zip(codes) {
        let body = own.map_or(json!({}), |url| json!({ "tracking_url": url }));
        let reply = approve_as_admin(&pool, &app, &code, body).await;
        assert_eq!(reply.status, 200, "{:?}", reply.body);
        // Approved on the exact host; the shared domain never opens to the AI.
        assert_eq!(reply.body["domain"], Value::Null, "{name}");
        assert_eq!(reply.body["note"], discovery::EXACT_HOST_ONLY);
        assert_eq!(site(&pool, &code).await.2, None);
        let build = tasks(&pool, &code).await.pop().unwrap();
        assert_eq!(build.2["domain"], Value::Null);
    }
}

/// Claims the build task and reports it failed with `site_unverified`.
async fn fail_unverified(internal: &Router) {
    let (task, token, body) = claim(internal).await;
    assert_eq!(body["kind"], "new_provider");
    let reply = call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/result"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(
            json!({ "status": "failed", "reason": "the made-up number was answered",
                     "site_unverified": true }),
        ),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_negative_control_is_ignored_for_an_admin_approved_site(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let code = added_named(&pool, &app, "Sky King").await;
    report(&internal, "https://live.skyking.co/track", evidence()).await;
    assert_eq!(
        approve_as_admin(&pool, &app, &code, json!({})).await.status,
        200
    );
    fail_unverified(&internal).await;
    let (discovery, by, domain, _) = site(&pool, &code).await;
    assert_eq!(discovery.as_deref(), Some("approved"));
    assert_eq!(by.as_deref(), Some("admin"));
    assert_eq!(domain.as_deref(), Some("skyking.co"));
    assert_eq!(courier(&pool, &code).await.3, ["live.skyking.co"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_discover_task_carries_no_tracking_number(pool: PgPool) {
    let app = app(&pool);
    let (_, user) = common::user_of(&pool, "u@acme.example.com", "Acme").await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(
            json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK987654321IN",
                     "reference": "ORDER-55512" }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let (_, _, body) = claim(&internal(&pool)).await;
    assert_eq!(body["kind"], "discover");
    assert_eq!(body["trial_numbers"], json!([]));
    assert_eq!(body["samples"], json!([]));
    let text = body.to_string();
    assert!(!text.contains("987654321"), "{text}");
    assert!(!text.contains("55512"), "{text}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_added_address_opens_its_domain_only_for_a_platform_admin(pool: PgPool) {
    let app = app(&pool);
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let (_, org_admin) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    for (key, name, url, domain, by) in [
        (
            &admin,
            "Sky King",
            "https://live.skyking.co/track",
            Some("skyking.co"),
            "admin",
        ),
        (
            &admin,
            "Vercel Ship",
            "https://vship.vercel.app/",
            None,
            "admin",
        ),
        // An organization's admin's address is only its word: exact hosts.
        (
            &org_admin,
            "Blue Kite",
            "https://track.bluekite.co/",
            None,
            "adder",
        ),
    ] {
        let reply = add(&app, key, json!({ "name": name, "tracking_url": url })).await;
        assert_eq!(reply.status, 202, "{:?}", reply.body);
        let code = reply.body["code"].as_str().unwrap();
        let (_, approved_by, got, _) = site(&pool, code).await;
        assert_eq!(got.as_deref(), domain, "{name}");
        assert_eq!(approved_by.as_deref(), Some(by));
    }
}

// ----------------------------------------------------------------------------- Phase 8.6

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_host_under_a_rejected_domain_is_refused(pool: PgPool) {
    let app = app(&pool);
    let (code, _) = added_by_name(&pool, &app).await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let internal = internal(&pool);
    find(&pool, &internal, "https://www.acmeship-parcels.com/").await;
    let path = format!("/v1/providers/{code}/discovery/reject");
    let reply = call(
        &app,
        Method::POST,
        &path,
        Some(&admin),
        Some(json!({ "reason": "a shop" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let (task, token, _) = claim(&internal).await;
    // The same site under another name of its domain is the rejected site.
    for url in [
        "https://shop.acmeship-parcels.com/",
        "https://acmeship-parcels.com/track",
    ] {
        let reply = found(&internal, task, &token, url, evidence()).await;
        assert_eq!(reply.status, 422, "{url}: {:?}", reply.body);
    }
    // Another domain that merely shares the suffix is not.
    let reply = found(&internal, task, &token, "https://acmeship.com/", evidence()).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_hand_inserted_courier_with_an_empty_address_is_searched_for(pool: PgPool) {
    sqlx::query(
        "INSERT INTO providers (id, code, name, status, tracking_url)
         VALUES ($1, 'handblank', 'Hand Blank', 'building', '  ')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    let (_, discovery, tracking_url, _) = courier(&pool, "handblank").await;
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!(tracking_url, None, "an empty address is no address");
    let tasks = tasks(&pool, "handblank").await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].0, "discover");
}
