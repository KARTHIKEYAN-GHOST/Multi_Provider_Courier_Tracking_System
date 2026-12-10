//! Phase 12: couriers added without an adapter, built by the AI; per-organization logins.

mod common;

use axum::{Router, http::Method};
use common::{app, call, call_with_claim, count, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::{self, PgSecretStore, ResolveRequest, Resolved},
        crypto::MasterKey,
        onboarding::{self, code_from_name, host_of},
        polling,
        repairs::{self, Finish},
        worker_tokens,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const PASSWORD: &str = "acme-password-THAT-MUST-NEVER-LEAK";

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

fn app_with_store(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
}

fn courier(name: &str) -> Value {
    json!({
        "name": name,
        "tracking_url": "https://track.newcourier.example/status",
        "notes": "Enter the number, press Track; a table of scans appears.",
    })
}

async fn add(app: &Router, key: &str, body: Value) -> common::Reply {
    call(app, Method::POST, "/v1/providers", Some(key), Some(body)).await
}

async fn track(app: &Router, key: &str, code: &str, number: &str) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(json!({ "provider_code": code, "tracking_number": number })),
    )
    .await
}

async fn status(pool: &PgPool, code: &str) -> String {
    sqlx::query_scalar("SELECT status FROM providers WHERE code = $1")
        .bind(code)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn tasks(pool: &PgPool, code: &str) -> Vec<(String, String, Value)> {
    sqlx::query_as(
        "SELECT kind, status, request FROM repair_tasks WHERE adapter_key = $1 ORDER BY created_at",
    )
    .bind(code)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// What the AI's adapter migration does: the adapter row, and the courier live.
async fn adapter_arrives(pool: &PgPool, code: &str) {
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.' || code || '.jobs' FROM providers WHERE code = $2",
    )
    .bind(Uuid::now_v7())
    .bind(code)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE providers SET status = 'live' WHERE code = $1")
        .bind(code)
        .execute(pool)
        .await
        .unwrap();
}

async fn fail_open_task(pool: &PgPool, code: &str, reason: &str) {
    sqlx::query(
        "UPDATE repair_tasks SET status = 'failed', failure_reason = $2,
                finished_at = now() - interval '1 hour'
          WHERE adapter_key = $1 AND status IN ('pending', 'running')",
    )
    .bind(code)
    .bind(reason)
    .execute(pool)
    .await
    .unwrap();
}

// ----------------------------------------------------------------------------- helpers

#[test]
fn codes_and_hosts_come_from_names_and_addresses() {
    assert_eq!(
        code_from_name("Shree Maruti Courier").as_deref(),
        Some("shreemaruticourier")
    );
    assert_eq!(
        code_from_name("2 Day Express").as_deref(),
        Some("dayexpress")
    );
    assert_eq!(code_from_name("!!!"), None);
    assert_eq!(
        host_of("https://Track.Example.com:8443/a?b=c").as_deref(),
        Some("track.example.com")
    );
    // With a user part readers disagree on the host: refused (5a).
    assert_eq!(host_of("http://user@x.example/"), None);
    assert_eq!(host_of("ftp://x.example/"), None);
    assert_eq!(host_of("https://"), None);
}

// ----------------------------------------------------------------------------- adding

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organization_user_adds_a_courier_and_a_build_task_opens_by_itself(pool: PgPool) {
    let (user_id, key) = common::org_admin(&pool, "asha@example.com").await;
    let app = app(&pool);

    let reply = add(&app, &key, courier("New Courier")).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    assert_eq!(
        reply.body,
        json!({ "code": "newcourier", "status": "building" })
    );
    assert_eq!(status(&pool, "newcourier").await, "building");

    // Who added it is kept. Nobody said whether it has an API or a website: the AI finds out.
    let (added_by, method): (Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT added_by, tracking_method::text FROM providers WHERE code = 'newcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((added_by, method), (Some(user_id), None));

    // The AI repair service is asked for an adapter, with what the user told.
    let tasks = tasks(&pool, "newcourier").await;
    assert_eq!(tasks.len(), 1);
    let (kind, task_status, request) = &tasks[0];
    assert_eq!(
        (kind.as_str(), task_status.as_str()),
        ("new_provider", "pending")
    );
    assert_eq!(request["hosts"], json!(["track.newcourier.example"]));
    assert_eq!(request["method"], Value::Null);
    assert_eq!(
        request["tracking_url"],
        "https://track.newcourier.example/status"
    );
    assert_eq!(request["login"], false);

    // Running the check again opens nothing more.
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);

    // It is listed, with its status.
    let list = get(&app, "/v1/providers", &key).await;
    let item = list.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "newcourier")
        .cloned()
        .unwrap();
    assert_eq!(item["status"], "building");
    // How it is tracked is not known until the AI has built the adapter.
    assert_eq!(item["tracking_method"], Value::Null);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_is_added_with_only_the_api_key_it_gave_and_no_permission_question(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "ops@example.com").await;
    let app = app_with_store(&pool);
    // What an organization typically has: the courier's address and the key it was sent.
    // An older caller's "permitted" is accepted and has no effect.
    let body = json!({
        "name": "Key Courier",
        "tracking_url": "https://www.keycourier.example/",
        "login": { "api_key": "k-123", "customer_id": "C-77" },
        "permitted": false,
    });
    let reply = add(&app, &key, body).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    let tasks = tasks(&pool, "keycourier").await;
    assert_eq!(tasks.len(), 1);
    let request = &tasks[0].2;
    assert_eq!(
        (&request["method"], &request["login"]),
        (&Value::Null, &json!(true))
    );

    // A method may still be given by someone who knows; anything else is refused.
    let mut known = courier("Known Courier");
    known["method"] = json!("api");
    assert_eq!(add(&app, &key, known).await.status, 202);
    let (method,): (Option<String>,) =
        sqlx::query_as("SELECT tracking_method::text FROM providers WHERE code = 'knowncourier'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(method.as_deref(), Some("api"));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn bad_input_is_refused(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);

    for (field, value) in [
        ("method", json!("email")),
        ("tracking_url", json!("track.example.com")),
        ("tracking_url", json!("javascript:alert(1)")),
        ("tracking_url", json!("http://10.0.0.5/track")),
        (
            "tracking_url",
            json!("http://127.0.0.1:8081/internal/v1/repairs/claim"),
        ),
        ("tracking_url", json!("http://engine.internal/x")),
        ("hosts", json!(["192.168.1.1"])),
        ("hosts", json!(["db.corp"])),
        ("name", json!("")),
        // YAML takes U+2028 as a line break: the name wrote a Compose service (5a).
        ("name", json!("Bad\u{2028}  pwn:")),
        ("name", json!("Bad\u{200b}Courier")),
        // With a user part, readers disagree on the host (5a).
        (
            "tracking_url",
            json!("http://track.example.com@169.254.169.254:80@track.example.com/"),
        ),
        (
            "tracking_url",
            json!("https://track.example.com@evil.example/"),
        ),
        ("code", json!("Bad Code")),
        // The name of a shared adapter module: its package would hide the module (5a).
        ("code", json!("india")),
    ] {
        let mut body = courier("Bad Courier");
        body[field] = value;
        assert_eq!(add(&app, &key, body).await.status, 422, "{field}");
    }
    let mut body = courier("Bad Courier");
    body["hosts"] = json!(["https://x.example/path"]);
    assert_eq!(add(&app, &key, body).await.status, 422);

    // An existing courier's code cannot be taken.
    let mut body = courier("Dummy");
    body["code"] = json!("dummy");
    let reply = add(&app, &key, body).await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "provider_exists");
    assert_eq!(count(&pool, "repair_tasks").await, 0);

    // Without a key nobody adds anything.
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers",
        None,
        Some(courier("X Courier")),
    )
    .await;
    assert_eq!(reply.status, 401);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organization_adds_any_number_of_couriers_a_day(pool: PgPool) {
    // No daily limit (the owner's decision, Phase 3): the cost is bounded by the AI token caps.
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let app = app(&pool);
    for i in 0..7 {
        let reply = add(&app, &key, courier(&format!("Courier {i}"))).await;
        assert_eq!(reply.status, 202, "{:?}", reply.body);
    }
    for i in 0..7 {
        assert_eq!(
            add(&app, &admin, courier(&format!("Admin {i}")))
                .await
                .status,
            202
        );
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_inserted_straight_into_the_database_is_built_too(pool: PgPool) {
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms,
                                status, tracking_url, notes)
         VALUES ($1, 'handmade', 'Handmade Courier', 'api', 20000, 900000, 30000, 3, 5000, 300000,
                 'building', 'https://api.handmade.example/v1/track', NULL)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 1);
    let tasks = tasks(&pool, "handmade").await;
    assert_eq!(tasks[0].2["hosts"], json!(["api.handmade.example"]));
    assert_eq!(
        tasks[0].2["notes"],
        "Tracked at https://api.handmade.example/v1/track"
    );
}

// ----------------------------------------------------------------------------- waiting lookups

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn requests_wait_for_the_adapter_and_start_by_themselves_when_it_is_live(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("New Courier")).await.status, 202);

    // Accepted, but no lookup yet.
    let reply = track(&app, &key, "newcourier", "NC123").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_status"], "building");
    assert!(reply.body["latest_job"].is_null());
    assert_eq!(count(&pool, "tracking_jobs").await, 0);
    let request_id = reply.id();

    // A refresh says why nothing happens.
    let refresh = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{request_id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.status, 409);
    assert_eq!(refresh.body["error"]["code"], "adapter_being_built");

    // The scheduler looks again and keeps it waiting while there is no adapter.
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    polling::poll_due(&pool, 10).await.unwrap();
    assert_eq!(count(&pool, "tracking_jobs").await, 0);
    let next: bool = sqlx::query_scalar("SELECT next_poll_at > now() FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(next);

    // The adapter arrives: the next pass starts the lookup.
    adapter_arrives(&pool, "newcourier").await;
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let stats = polling::poll_due(&pool, 10).await.unwrap();
    assert_eq!(stats.started, 1);
    assert_eq!(count(&pool, "tracking_jobs").await, 1);
    let view = get(&app, &format!("/v1/tracking-requests/{request_id}"), &key).await;
    assert_eq!(view.body["provider_status"], "live");
    assert!(!view.body["latest_job"].is_null());
}

// ----------------------------------------------------------------------------- failing builds

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn after_three_failed_tries_the_courier_is_failed_until_an_admin_retries(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("Hard Courier")).await.status, 202);
    let request_id = track(&app, &key, "hardcourier", "H1").await.id();

    for attempt in 1..=onboarding::MAX_BUILD_TRIES {
        fail_open_task(
            &pool,
            "hardcourier",
            &format!("try {attempt}: the site timed out"),
        )
        .await;
        onboarding::open_build_tasks(&pool).await.unwrap();
    }
    assert_eq!(status(&pool, "hardcourier").await, "failed");
    assert_eq!(tasks(&pool, "hardcourier").await.len(), 3);
    let failure: String =
        sqlx::query_scalar("SELECT build_failure FROM providers WHERE code = 'hardcourier'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(failure.contains("timed out"), "{failure}");

    // Phase 7.4: a new round starts by itself in a day; a request meanwhile is kept and
    // says when.
    let scheduled: bool = sqlx::query_scalar(
        "SELECT next_round_at > now() + interval '23 hours' FROM providers
          WHERE code = 'hardcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(scheduled);
    let kept = track(&app, &key, "hardcourier", "H2").await;
    assert_eq!(kept.status, 201, "{:?}", kept.body);
    // Phase 9: the user is told it is being looked up, and when the next try is.
    assert_eq!(kept.body["stage"], "looking_up");
    assert!(
        kept.body["message"]
            .as_str()
            .unwrap()
            .contains("It tries again by itself after "),
        "{:?}",
        kept.body
    );

    // After the last automatic round, new requests and refreshes say it failed.
    sqlx::query("UPDATE providers SET next_round_at = NULL WHERE code = 'hardcourier'")
        .execute(&pool)
        .await
        .unwrap();
    let reply = track(&app, &key, "hardcourier", "H3").await;
    assert_eq!(reply.body["error"]["code"], "adapter_build_failed");
    let refresh = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{request_id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.body["error"]["code"], "adapter_build_failed");

    // A new round of three tries.
    assert!(onboarding::retry(&pool, "hardcourier").await.unwrap());
    assert_eq!(status(&pool, "hardcourier").await, "building");
    let tasks = tasks(&pool, "hardcourier").await;
    assert_eq!(tasks.len(), 4);
    assert_eq!(tasks[3].1, "pending");
    assert!(!onboarding::retry(&pool, "hardcourier").await.unwrap());
}

/// Claims the courier's open build task and ends it as the repair service reports `outcome`;
/// then the try is an hour old, and the next is opened.
async fn finish_build(pool: &PgPool, code: &str, outcome: Value) {
    let task = repairs::claim(pool)
        .await
        .unwrap()
        .expect("a build task to claim");
    let outcome: Finish = serde_json::from_value(outcome).unwrap();
    assert!(
        repairs::finish(pool, task.id, task.claim_token, &outcome)
            .await
            .unwrap()
    );
    sqlx::query(
        "UPDATE repair_tasks SET finished_at = now() - interval '1 hour' WHERE adapter_key = $1",
    )
    .bind(code)
    .execute(pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(pool).await.unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_build_stopped_by_the_days_token_cap_uses_up_no_try(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("Capped Courier")).await.status, 202);
    track(&app, &key, "cappedcourier", "C1").await;
    let capped = json!({
        "status": "failed",
        "reason": "the AI model could not be used: the task used its 100 tokens",
        "token_cap": true,
    });
    for _ in 0..=onboarding::MAX_BUILD_TRIES {
        finish_build(&pool, "cappedcourier", capped.clone()).await;
    }
    assert_eq!(status(&pool, "cappedcourier").await, "building");
    let tasks = tasks(&pool, "cappedcourier").await;
    assert_eq!(
        tasks.len(),
        5,
        "four stopped tries, and a fifth waiting for tokens"
    );
    assert_eq!(tasks[4].1, "pending");
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT failure_reason FROM repair_tasks WHERE adapter_key = 'cappedcourier' AND status = 'failed'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        reasons.iter().all(|r| r == repairs::TOKEN_CAP_FAILURE),
        "{reasons:?}"
    );

    // An ordinary failure still counts: three of them fail the courier.
    let failed = json!({ "status": "failed", "reason": "tests did not pass" });
    for _ in 0..onboarding::MAX_BUILD_TRIES {
        finish_build(&pool, "cappedcourier", failed.clone()).await;
    }
    assert_eq!(status(&pool, "cappedcourier").await, "failed");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_try_is_followed_by_another_after_a_pause(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    assert_eq!(
        add(&app(&pool), &key, courier("Slow Courier")).await.status,
        202
    );
    sqlx::query(
        "UPDATE repair_tasks SET status = 'failed', failure_reason = 'x', finished_at = now()
          WHERE adapter_key = 'slowcourier'",
    )
    .execute(&pool)
    .await
    .unwrap();
    // Just failed: wait.
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    sqlx::query("UPDATE repair_tasks SET finished_at = now() - interval '11 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_adapter_that_arrives_without_setting_the_status_makes_the_courier_live(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    assert_eq!(
        add(&app(&pool), &key, courier("Quiet Courier"))
            .await
            .status,
        202
    );
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.quietcourier.jobs' FROM providers WHERE code = 'quietcourier'",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(status(&pool, "quietcourier").await, "live");
}

// ----------------------------------------------------------------------------- logins

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_login_given_with_the_courier_is_stored_encrypted_for_the_organization(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    let mut body = courier("Portal Courier");
    body["login"] = json!({ "email": "ops@acme.example.com", "password": PASSWORD });
    let reply = add(&app, &key, body).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    assert!(!reply.body.to_string().contains(PASSWORD));

    let acme = common::organization(&pool, "Acme").await;
    let (org, needs): (Option<Uuid>, bool) = sqlx::query_as(
        "SELECT c.organization_id, p.requires_credential FROM provider_credentials c
           JOIN providers p ON p.id = c.provider_id WHERE p.code = 'portalcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // Acme's own login is Acme's: the shared courier does not demand a login of every other
    // organization because of it (bug fixes 4c1).
    assert_eq!((org, needs), (Some(acme), false));
    // The AI is told a login exists, never what it is.
    let tasks = tasks(&pool, "portalcourier").await;
    assert_eq!(tasks[0].2["login"], true);
    assert!(!tasks[0].2.to_string().contains(PASSWORD));
    let audit: String = sqlx::query_scalar("SELECT string_agg(details::text, ' ') FROM audit_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!audit.contains(PASSWORD));

    // Without a master key a login is refused before anything is added.
    let mut body = courier("Other Courier");
    body["login"] = json!({ "password": PASSWORD });
    let reply = add(&common::app(&pool), &key, body).await;
    assert_eq!(reply.status, 503);
    assert_eq!(status_or_none(&pool, "othercourier").await, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_admins_add_couriers_every_organization_shares(pool: PgPool) {
    // Bug fixes 4c1, decided by the owner: an ordinary user may not; an organization's admin
    // and a platform admin may.
    let (_, user) = common::user(&pool, "u@example.com").await;
    let (_, org_admin) = common::org_admin(&pool, "oa@example.com").await;
    let (_, admin) = common::admin(&pool, "pa@example.com").await;
    let app = app_with_store(&pool);
    let reply = add(&app, &user, courier("User Courier")).await;
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body["error"]["code"], "not_allowed_to_add_couriers");
    assert_eq!(status_or_none(&pool, "usercourier").await, None);
    assert_eq!(
        add(&app, &org_admin, courier("Org Courier")).await.status,
        202
    );
    assert_eq!(
        add(&app, &admin, courier("Platform Courier")).await.status,
        202
    );
    // An organization's admin sees only the challenges on the organization's own login
    // (Review_1 part 2); there are none here.
    let reply = call(
        &app,
        Method::GET,
        "/v1/interventions",
        Some(&org_admin),
        None,
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["items"], json!([]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_organizations_login_makes_the_courier_need_one_only_when_it_says_so(pool: PgPool) {
    let (_, acme) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let (_, globex) = common::org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    let (_, admin) = common::admin(&pool, "pa@example.com").await;
    let app = app_with_store(&pool);
    let login = json!({ "api_key": PASSWORD });
    for (name, key, needs_login, needs) in [
        ("Own Login", &acme, false, false),
        ("Said Login", &acme, true, true),
        ("Platform Login", &admin, false, true),
    ] {
        let mut body = courier(name);
        body["login"] = login.clone();
        body["needs_login"] = json!(needs_login);
        assert_eq!(add(&app, key, body).await.status, 202);
        let code = code_from_name(name).unwrap();
        let required: bool =
            sqlx::query_scalar("SELECT requires_credential FROM providers WHERE code = $1")
                .bind(&code)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(required, needs, "{name}");
    }
    // Once built, Globex looks up the courier Acme added with its own login, without one.
    adapter_arrives(&pool, "ownlogin").await;
    adapter_arrives(&pool, "saidlogin").await;
    let reply = track(&app, &globex, "ownlogin", "OL123456").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let reply = track(&app, &globex, "saidlogin", "SL123456").await;
    assert_eq!(reply.status, 409);
}

/// Globex's own login for a courier, stored the way the API stores it. Since bug fixes 4c4 the
/// API refuses it while another organization's courier is being built (Globex does not see
/// it); stored anyway, the build must still not use it (bug fixes 4c1).
async fn store_globex_login(pool: &PgPool, app: &Router, globex: &str, code: &str, secret: Value) {
    let reply = call(
        app,
        Method::PUT,
        &format!("/v1/providers/{code}/login"),
        Some(globex),
        Some(json!({ "login": secret.clone() })),
    )
    .await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
    let organization: Uuid =
        sqlx::query_scalar("SELECT id FROM organizations WHERE name = 'Globex'")
            .fetch_one(pool)
            .await
            .unwrap();
    let fields: credentials::SecretFields = serde_json::from_value(secret).unwrap();
    credentials::set_credential_for(
        pool,
        &store(),
        code,
        "login",
        &fields,
        Some(organization),
        credentials::Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_build_is_told_of_a_login_only_if_it_may_use_it(pool: PgPool) {
    // Bug fixes 4c1: another organization's login is not the build's to use.
    let (_, acme) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let (_, globex) = common::org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    let app = app_with_store(&pool);
    assert_eq!(
        add(&app, &acme, courier("Portal Courier")).await.status,
        202
    );
    store_globex_login(
        &pool,
        &app,
        &globex,
        "portalcourier",
        json!({ "api_key": "globex-key" }),
    )
    .await;
    // The first try opened when the courier was added; the next one comes after it failed.
    fail_open_task(&pool, "portalcourier", "x").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    let all = tasks(&pool, "portalcourier").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].2["login"], false);
    // Acme's own login is the build's to use.
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/portalcourier/login",
        Some(&acme),
        Some(json!({ "login": { "api_key": "acme-key" } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    fail_open_task(&pool, "portalcourier", "x").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    let all = tasks(&pool, "portalcourier").await;
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].2["login"], true);
}

#[sqlx::test(migrator = "db::MIGRATOR", fixtures("keyed_courier"))]
async fn an_organization_takes_back_only_its_own_login(pool: PgPool) {
    let platform = credentials::set_credential(
        &pool,
        &store(),
        "keyed",
        "platform",
        json!({ "api_key": "platform-key" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    let (_, acme) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let (_, globex) = common::org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    let app = app_with_store(&pool);
    let path = "/v1/providers/keyed/login";
    for key in [&acme, &globex] {
        let reply = call(
            &app,
            Method::PUT,
            path,
            Some(key),
            Some(json!({ "login": { "api_key": PASSWORD } })),
        )
        .await;
        assert_eq!(reply.status, 204, "{:?}", reply.body);
    }
    let reply = call(&app, Method::DELETE, path, Some(&acme), None).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let in_use: Vec<(Option<Uuid>,)> = sqlx::query_as(
        "SELECT organization_id FROM provider_credentials WHERE revoked_at IS NULL ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let globex_id = common::organization(&pool, "Globex").await;
    assert_eq!(in_use, vec![(None,), (Some(globex_id),)]);
    let platform_kept: bool =
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM provider_credentials WHERE id = $1")
            .bind(platform)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(platform_kept);
    // The audit row says who took it back.
    let who: Option<String> =
        sqlx::query_scalar("SELECT actor_id FROM audit_log WHERE action = 'credential.revoke'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let acme_id: Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'a@acme.example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(who, Some(acme_id.to_string()));
    // A second time there is nothing to take back; an unknown courier is not found either.
    let reply = call(&app, Method::DELETE, path, Some(&acme), None).await;
    assert_eq!(reply.status, 404);
    let reply = call(
        &app,
        Method::DELETE,
        "/v1/providers/nosuch/login",
        Some(&acme),
        None,
    )
    .await;
    assert_eq!(reply.status, 404);
    // Acme's lookups now use the platform's login.
    let reply = track(&app, &acme, "keyed", "1234567890").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, "public");
}

async fn status_or_none(pool: &PgPool, code: &str) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM providers WHERE code = $1")
        .bind(code)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "db::MIGRATOR", fixtures("keyed_courier"))]
async fn an_organizations_own_login_is_used_for_its_lookups_only(pool: PgPool) {
    let platform = credentials::set_credential(
        &pool,
        &store(),
        "keyed",
        "platform",
        json!({ "api_key": "platform-key" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    let (_, acme_key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let (_, globex_key) = common::org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    let app = app_with_store(&pool);

    // Acme stores its own login.
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/keyed/login",
        Some(&acme_key),
        Some(json!({ "login": { "api_key": PASSWORD } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);

    // The same number for both: two lookups, one with each login.
    assert_eq!(
        track(&app, &acme_key, "keyed", "1234567890").await.status,
        201
    );
    assert_eq!(
        track(&app, &globex_key, "keyed", "1234567890").await.status,
        201
    );
    assert_eq!(count(&pool, "shipments").await, 2);
    let acme = common::organization(&pool, "Acme").await;
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT s.access_scope, o.payload -> 'payload' ->> 'credential_ref'
           FROM outbox_messages o
           JOIN tracking_jobs j ON j.id = (o.payload -> 'payload' ->> 'job_id')::uuid
           JOIN shipments s ON s.id = j.shipment_id ORDER BY s.access_scope",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let acme_ref: Uuid = sqlx::query_scalar(
        "SELECT id FROM provider_credentials WHERE organization_id = $1 AND revoked_at IS NULL",
    )
    .bind(acme)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (format!("org:{acme}"), Some(acme_ref.to_string())),
            ("public".into(), Some(platform.to_string())),
        ]
    );

    // The worker gets Acme's login for Acme's job only.
    let token = worker_tokens::issue(&pool, "keyed", Some("t"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(&pool, &token)
        .await
        .unwrap()
        .unwrap();
    let jobs: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT j.id, s.access_scope FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          ORDER BY s.access_scope",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let (acme_job, public_job) = (jobs[0].0, jobs[1].0);
    let resolve = |credential_ref, job_id| {
        let pool = pool.clone();
        let worker = worker.clone();
        async move {
            match credentials::resolve(
                &pool,
                &store(),
                &worker,
                ResolveRequest {
                    credential_ref,
                    job_id,
                    attempt: 1,
                },
            )
            .await
            .unwrap()
            {
                Resolved::Secret(fields, _) => fields["api_key"].as_str().unwrap().to_string(),
                Resolved::Denied(reason) => panic!("denied: {reason}"),
            }
        }
    };
    // Whatever reference is sent, a job gets the login of its own shipment's scope.
    assert_eq!(resolve(acme_ref, acme_job).await, PASSWORD);
    assert_eq!(resolve(platform, acme_job).await, PASSWORD);
    assert_eq!(resolve(platform, public_job).await, "platform-key");
    assert_eq!(resolve(acme_ref, public_job).await, "platform-key");

    // Nobody reads a login back.
    let list = get(&app, "/v1/providers", &acme_key).await;
    assert!(!list.body.to_string().contains(PASSWORD));
}

#[sqlx::test(migrator = "db::MIGRATOR", fixtures("keyed_courier"))]
async fn without_a_login_of_its_own_an_organization_uses_the_platforms(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    // The keyed courier needs a login and nobody has stored one: 409 needs_login, and the
    // request is kept (Phase 6).
    let kept = track(&app, &key, "keyed", "1234567890").await;
    assert_eq!(kept.status, 409);
    assert_eq!(kept.body["error"]["code"], "needs_login");
    credentials::set_credential(
        &pool,
        &store(),
        "keyed",
        "platform",
        json!({ "api_key": "platform-key" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    // Asked again, the kept request is looked up now.
    let again = track(&app, &key, "keyed", "1234567890").await;
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert!(
        again.body["latest_job"]["id"].is_string(),
        "{:?}",
        again.body
    );
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, "public");
}

// ----------------------------------------------------------------------------- the agent's login

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

#[sqlx::test(migrator = "db::MIGRATOR", fixtures("keyed_courier"))]
async fn the_repair_service_gets_the_login_only_while_its_task_runs(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let mut body = courier("Portal Courier");
    body["login"] = json!({ "email": "ops@acme.example.com", "password": PASSWORD });
    assert_eq!(add(&app_with_store(&pool), &key, body).await.status, 202);
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()));
    let path = format!("/internal/v1/repairs/{task}/login");

    // Pending: not yet. Without a claim token: refused.
    let stranger = Uuid::now_v7().to_string();
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(&stranger),
        None,
    )
    .await;
    assert_eq!(reply.status, 204);
    let reply = call(&internal, Method::POST, &path, Some(REPAIR_TOKEN), None).await;
    assert_eq!(reply.status, 403);

    // Running: yes, and the hand-out is audited (without the value).
    let claimed = call(
        &internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(claimed.status, 200);
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    // Another claim's token gets nothing (bug fixes 2, item 9).
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(&stranger),
        None,
    )
    .await;
    assert_eq!(reply.status, 204);
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(&claim),
        None,
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["login"]["password"], PASSWORD);
    assert_eq!(reply.headers["cache-control"], "no-store");
    let audited: (String, bool, String) = sqlx::query_as(
        "SELECT actor_type, outcome = 'allowed', details::text FROM audit_log WHERE action = 'credential.agent_use'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((audited.0.as_str(), audited.1), ("ai_repair", true));
    assert!(!audited.2.contains(PASSWORD));

    // A worker token or a user key gets nothing; neither does anyone after the task ended.
    let worker = worker_tokens::issue(&pool, "keyed", Some("t"))
        .await
        .unwrap()
        .unwrap();
    for wrong in [worker.as_str(), key.as_str()] {
        let reply = call(&internal, Method::POST, &path, Some(wrong), None).await;
        assert_eq!(reply.status, 401);
    }
    sqlx::query("UPDATE repair_tasks SET status = 'failed', finished_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(&claim),
        None,
    )
    .await;
    assert_eq!(reply.status, 204);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_build_stopped_by_a_refused_login_starts_again_when_a_new_login_is_stored(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    let mut body = courier("Portal Courier");
    body["login"] = json!({ "email": "ops@acme.example.com", "password": PASSWORD });
    assert_eq!(add(&app, &key, body).await.status, 202);
    assert_eq!(
        track(&app, &key, "portalcourier", "PC123456").await.status,
        201
    );
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()));
    let claimed = call(
        &internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(claimed.status, 200);
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    let post = |path: String, body: Option<Value>| {
        let internal = internal.clone();
        let claim = claim.clone();
        async move {
            call_with_claim(
                &internal,
                Method::POST,
                &path,
                Some(REPAIR_TOKEN),
                Some(&claim),
                body,
            )
            .await
        }
    };
    assert_eq!(
        post(format!("/internal/v1/repairs/{task}/login"), None)
            .await
            .status,
        200
    );

    // The agent finds that the courier refuses the login.
    let reply = post(
        format!("/internal/v1/repairs/{task}/result"),
        Some(
            json!({ "status": "failed", "reason": "the courier says the password is wrong",
                     "login_refused": true }),
        ),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (state, waiting, failure): (String, bool, String) = sqlx::query_as(
        "SELECT status, waiting_for_login, build_failure FROM providers WHERE code = 'portalcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), waiting), ("failed", true));
    assert!(failure.contains("store a new login"));
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_credentials WHERE refused_at IS NOT NULL AND revoked_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(refused, 1);
    // No tries are spent while it waits, and users are told what to do.
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(tasks(&pool, "portalcourier").await.len(), 1);
    let reply = track(&app, &key, "portalcourier", "PC654321").await;
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "login_refused");

    // Another organization's login does not restart the build: the build may not use it
    // (bug fixes 4c1).
    let (_, globex) = common::org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    store_globex_login(
        &pool,
        &app,
        &globex,
        "portalcourier",
        json!({ "email": "ops@globex.example.com", "password": "globex-pw" }),
    )
    .await;
    assert_eq!(status(&pool, "portalcourier").await, "failed");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(tasks(&pool, "portalcourier").await.len(), 1);

    // A new login: the courier is built again, and the AI is told a login exists.
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/portalcourier/login",
        Some(&key),
        Some(json!({ "login": { "email": "ops@acme.example.com", "password": "a-new-password" } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(status(&pool, "portalcourier").await, "building");
    let all = tasks(&pool, "portalcourier").await;
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[1].1.as_str(), &all[1].2["login"]),
        ("pending", &json!(true))
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_refused_login_is_never_given_to_the_agent(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let mut body = courier("Portal Courier");
    body["login"] = json!({ "email": "ops@acme.example.com", "password": PASSWORD });
    assert_eq!(add(&app_with_store(&pool), &key, body).await.status, 202);
    sqlx::query("UPDATE provider_credentials SET refused_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()));
    let claimed = call(
        &internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    let task = claimed.body["id"].as_str().unwrap().to_string();
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/login"),
        Some(REPAIR_TOKEN),
        Some(&claim),
        None,
    )
    .await;
    assert_eq!(reply.status, 204);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_adapter_is_tried_with_the_numbers_users_wait_for(pool: PgPool) {
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    assert_eq!(add(&app, &key, courier("Portal Courier")).await.status, 202);
    assert_eq!(
        track(&app, &key, "portalcourier", "PC123456").await.status,
        201
    );
    let task = courier_engine::services::repairs::claim(&pool)
        .await
        .unwrap()
        .expect("a task");
    assert_eq!(task.kind, "new_provider");
    let numbers: Vec<(&str, &str)> = task
        .trial_numbers
        .iter()
        .map(|n| (n.tracking_number.as_str(), n.expect.as_str()))
        .collect();
    assert_eq!(numbers, vec![("PC123456", "any")]);
}

/// Marks the courier's open build task published, `hours` ago.
async fn publish_open_task(pool: &PgPool, code: &str, hours: i32) {
    sqlx::query(
        "UPDATE repair_tasks SET status = 'published', commit_sha = 'abcdef1234567890abcdef1234567890abcdef12',
                finished_at = now() - make_interval(hours => $2)
          WHERE adapter_key = $1 AND status IN ('pending', 'running')",
    )
    .bind(code)
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_waits_for_the_review_of_its_pull_request_and_fails_when_it_is_closed(
    pool: PgPool,
) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("Lost Courier")).await.status, 202);

    // S4: the adapter waits in a pull request for a person's review, however long it takes;
    // no second task opens meanwhile.
    publish_open_task(&pool, "lostcourier", 24 * 30).await;
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    assert_eq!(status(&pool, "lostcourier").await, "building");

    // The person closes the pull request without merging: the service tells the Engine.
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let path = format!("/internal/v1/repairs/{task}/not-merged");
    // Bug fixes 3b: the commit the pull request proposed must be the task's own.
    let stranger = json!({ "reason": "closed", "commit_sha": "f00ba4" });
    let refused = call(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(stranger),
    )
    .await;
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    assert_eq!(refused.body["error"]["code"], "commit_mismatch");
    assert_eq!(
        status(&pool, "lostcourier").await,
        "building",
        "not failed by a stranger"
    );
    // Phase 9 (0b): a first close is built once more from the review (phase9_first_result.rs);
    // this courier had that rebuild already, so this close ends it as before.
    sqlx::query("UPDATE providers SET review_rebuilds = 1 WHERE code = 'lostcourier'")
        .execute(&pool)
        .await
        .unwrap();
    let body = json!({ "reason": "the pull request was closed without being merged: https://github.com/o/r/pull/7",
                       "commit_sha": "abcdef1234567890abcdef1234567890abcdef12" });
    let unsigned = call(&internal, Method::POST, &path, None, Some(body.clone())).await;
    assert_eq!(unsigned.status, 401, "only the repair service may say so");
    let reply = call(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(body.clone()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let again = call(
        &internal,
        Method::POST,
        &path,
        Some(REPAIR_TOKEN),
        Some(body),
    )
    .await;
    assert_eq!(again.status, 404, "told twice: nothing more happens");

    assert_eq!(status(&pool, "lostcourier").await, "failed");
    let (failure, task_status): (String, String) = sqlx::query_as(
        "SELECT p.build_failure, t.status FROM providers p, repair_tasks t WHERE p.code = 'lostcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(task_status, "failed");
    assert!(
        failure.contains("closed without being merged")
            && failure.contains("pull/7")
            && failure.contains("retry-provider lostcourier"),
        "{failure}"
    );
    assert_eq!(
        track(&app, &key, "lostcourier", "L1").await.body["error"]["code"],
        "adapter_build_failed"
    );
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'repair.not_merged' AND reason = 'pull_request_closed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 1);

    // The courier's adapter is deployed after all (merged by hand later): it goes live.
    adapter_arrives(&pool, "lostcourier").await;
    assert_eq!(status(&pool, "lostcourier").await, "live");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_merged_adapter_that_is_not_deployed_in_time_fails_the_courier_until_it_arrives(
    pool: PgPool,
) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("Slow Courier")).await.status, 202);
    publish_open_task(&pool, "slowcourier", 1).await;
    let task: Uuid = sqlx::query_scalar("SELECT id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Bug fixes 2, item 4: the service reports the merge; the Engine records when.
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let path = format!("/internal/v1/repairs/{task}/merged");
    let ours = json!({ "commit_sha": "abcdef1234567890abcdef1234567890abcdef12" });
    let awaiting = call(
        &internal,
        Method::GET,
        "/internal/v1/repairs/awaiting-review",
        None,
        None,
    )
    .await;
    assert_eq!(awaiting.status, 401, "only the repair service may ask");
    let awaiting = call(
        &internal,
        Method::GET,
        "/internal/v1/repairs/awaiting-review",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(awaiting.status, 200);
    assert_eq!(awaiting.body["items"][0]["id"], task.to_string());
    assert_eq!(
        awaiting.body["items"][0]["commit_sha"],
        "abcdef1234567890abcdef1234567890abcdef12"
    );
    assert_eq!(
        call(&internal, Method::POST, &path, None, Some(ours.clone()))
            .await
            .status,
        401
    );
    assert_eq!(
        call(
            &internal,
            Method::POST,
            &path,
            Some(REPAIR_TOKEN),
            Some(json!({ "commit_sha": "f00ba4" }))
        )
        .await
        .status,
        409,
        "another commit's pull request"
    );
    assert_eq!(
        call(
            &internal,
            Method::POST,
            &path,
            Some(REPAIR_TOKEN),
            Some(ours.clone())
        )
        .await
        .status,
        204
    );
    assert_eq!(
        call(
            &internal,
            Method::POST,
            &path,
            Some(REPAIR_TOKEN),
            Some(ours)
        )
        .await
        .status,
        404,
        "reported once"
    );
    let after = call(
        &internal,
        Method::GET,
        "/internal/v1/repairs/awaiting-review",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(
        after.body["items"],
        json!([]),
        "merged: no longer awaiting review"
    );
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(
        status(&pool, "slowcourier").await,
        "building",
        "just merged"
    );

    // No worker has registered the adapter six hours after the merge.
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(status(&pool, "slowcourier").await, "failed");
    let failure: String =
        sqlx::query_scalar("SELECT build_failure FROM providers WHERE code = 'slowcourier'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(failure.contains("make auto-update"), "{failure}");
    assert_eq!(
        onboarding::open_build_tasks(&pool).await.unwrap(),
        0,
        "no new build: the adapter exists, it is only not deployed"
    );

    // It is deployed after all: the courier goes live.
    adapter_arrives(&pool, "slowcourier").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(status(&pool, "slowcourier").await, "live");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_failed_for_an_undeployed_adapter_is_not_built_twice(pool: PgPool) {
    // Its pull request was merged, but no worker registered the adapter in time.
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    assert_eq!(add(&app, &key, courier("Slow Courier")).await.status, 202);
    publish_open_task(&pool, "slowcourier", 8).await;
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(status(&pool, "slowcourier").await, "failed");

    // Phase 7 (check-review1 B15): a new round would build a second adapter for the courier
    // while the merged one waits to be deployed; the retry is refused and nothing changes.
    let before = tasks(&pool, "slowcourier").await.len();
    assert_eq!(
        onboarding::retry_provider(&pool, "slowcourier")
            .await
            .unwrap(),
        onboarding::Retried::MergedNotDeployed
    );
    assert_eq!(status(&pool, "slowcourier").await, "failed");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(
        tasks(&pool, "slowcourier").await.len(),
        before,
        "no second build"
    );

    // Once the adapter is deployed, the courier goes live by itself.
    adapter_arrives(&pool, "slowcourier").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(status(&pool, "slowcourier").await, "live");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_build_without_a_login_it_may_use_waits_for_one_without_spending_tries(pool: PgPool) {
    // Bug fixes 2026-12-06: such a build spent 40 steps, then the next try proposed an adapter
    // it had never tried. The AI service now stops at once and says so (`login_missing`).
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    for name in ["Portal Courier", "Open Courier"] {
        assert_eq!(add(&app, &key, courier(name)).await.status, 202);
    }
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'portalcourier'")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()));
    for _ in 0..2 {
        let claimed = call(
            &internal,
            Method::POST,
            "/internal/v1/repairs/claim",
            Some(REPAIR_TOKEN),
            None,
        )
        .await;
        assert_eq!(claimed.status, 200);
        let task = claimed.body["id"].as_str().unwrap().to_string();
        let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
        let reply = call_with_claim(
            &internal,
            Method::POST,
            &format!("/internal/v1/repairs/{task}/result"),
            Some(REPAIR_TOKEN),
            Some(&claim),
            Some(json!({ "status": "failed", "reason": "no login", "login_missing": true })),
        )
        .await;
        assert_eq!(reply.status, 204, "{:?}", reply.body);
    }
    // The courier that needs a login waits for one; users are told it needs a login, not that
    // a login was refused.
    let (state, waiting, failure): (String, bool, String) = sqlx::query_as(
        "SELECT status, waiting_for_login, build_failure FROM providers WHERE code = 'portalcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), waiting), ("failed", true));
    assert!(failure.contains("none the build may use"), "{failure}");
    let reply = track(&app, &key, "portalcourier", "PC123456").await;
    // Phase 6: the request is kept and waits for the login.
    assert_eq!(reply.status, 409);
    assert_eq!(reply.body["error"]["code"], "needs_login");
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(
        tasks(&pool, "portalcourier").await.len(),
        1,
        "no tries spent"
    );
    // The report holds back no courier that needs no login: that one is built on.
    assert_eq!(status(&pool, "opencourier").await, "building");

    // The adding organization stores its login: the courier is built again.
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/portalcourier/login",
        Some(&key),
        Some(json!({ "login": { "email": "ops@acme.example.com", "password": PASSWORD } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(status(&pool, "portalcourier").await, "building");
    assert_eq!(tasks(&pool, "portalcourier").await.len(), 2);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_login_stored_while_the_build_ran_is_not_waited_for_again(pool: PgPool) {
    // Review of bug fixes 2026-12-06: the service asked for the login before it was stored and
    // then reported none; the courier waited for a login it already had.
    let (_, key) = common::org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    assert_eq!(add(&app, &key, courier("Portal Courier")).await.status, 202);
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'portalcourier'")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()));
    let claimed = call(
        &internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(claimed.status, 200);
    let task = claimed.body["id"].as_str().unwrap().to_string();
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    let reply = call(
        &app,
        Method::PUT,
        "/v1/providers/portalcourier/login",
        Some(&key),
        Some(json!({ "login": { "email": "ops@acme.example.com", "password": PASSWORD } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let reply = call_with_claim(
        &internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/result"),
        Some(REPAIR_TOKEN),
        Some(&claim),
        Some(json!({ "status": "failed", "reason": "no login", "login_missing": true })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (state, waiting): (String, bool) = sqlx::query_as(
        "SELECT status, waiting_for_login FROM providers WHERE code = 'portalcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (state.as_str(), waiting),
        ("building", false),
        "an ordinary failed try"
    );
}
