//! Phase 6: any method, any organization. A courier that needs a login keeps the request
//! until the organization gives one; each organization's login stays its own; a build pauses
//! for a login or a host instead of failing; an admin's tracking address keeps its query
//! encrypted; and timeouts, moved addresses and lost workers count toward repairs.

mod common;

use axum::{
    body::Body,
    http::{Method, Request, header},
};
use common::{call, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{self, PgSecretStore},
        crypto::MasterKey,
        events::{Sender, handle_event},
        health, onboarding, polling,
        repairs::{self, Finish},
        retention,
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

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"6b".repeat(32), 1).unwrap())
}

fn app(pool: &PgPool) -> axum::Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
}

/// A courier on `track.<code>.com` (a platform admin approved its site, so its domain is
/// open), with an adapter when `live`. `mode`: none, optional or required.
async fn courier(
    pool: &PgPool,
    code: &str,
    status: &str,
    mode: &str,
    kinds: &[&str],
    added_by: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    let kinds: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, status, tracking_url, hosts,
                                domain, site_approved_by, credential_mode, requires_credential,
                                credential_kinds, added_by_organization, build_started_at)
         VALUES ($1, $2, initcap($2), 'api', $3, 'https://track.' || $2 || '.com/t',
                 ARRAY['track.' || $2 || '.com'], $2 || '.com', 'admin', $4, $4 = 'required',
                 $5, $6, now())",
    )
    .bind(id)
    .bind(code)
    .bind(status)
    .bind(mode)
    .bind(&kinds)
    .bind(added_by)
    .execute(pool)
    .await
    .unwrap();
    if status == "live" {
        sqlx::query(
            "INSERT INTO adapters (id, provider_id, key, method, queue_name)
             VALUES ($1, $2, $3, 'api', 'adapter.' || $3 || '.jobs')",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(code)
        .execute(pool)
        .await
        .unwrap();
    }
    id
}

async fn track(app: &axum::Router, key: &str, code: &str, number: &str) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(json!({ "provider_code": code, "tracking_number": number })),
    )
    .await
}

async fn put_extras(app: &axum::Router, key: &str, id: &str, body: Value) -> common::Reply {
    call(
        app,
        Method::PUT,
        &format!("/v1/tracking-requests/{id}/extras"),
        Some(key),
        Some(body),
    )
    .await
}

/// The id of the request a 409 `needs_login` kept.
fn kept(reply: &common::Reply) -> String {
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(
        reply.body["error"]["code"], "needs_login",
        "{:?}",
        reply.body
    );
    reply.body["error"]["request_id"]
        .as_str()
        .expect("the kept request's id")
        .to_string()
}

async fn scalar<T>(pool: &PgPool, sql: &'static str, code: &str) -> T
where
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
{
    sqlx::query_scalar(sql)
        .bind(code)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A new-courier task running for `code`, finished as failed with `extra` (the service's own
/// JSON). Returns whether the Engine took it.
async fn finish_failed(pool: &PgPool, code: &str, extra: Value) -> bool {
    let (id, token) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, claim_token, claimed_at, attempts)
         VALUES ($1, 'new_provider', $2, 'running', $3, now(), 1)",
    )
    .bind(id)
    .bind(code)
    .bind(token)
    .execute(pool)
    .await
    .unwrap();
    let mut body = json!({ "status": "failed", "reason": "test" });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let outcome: Finish = serde_json::from_value(body).unwrap();
    repairs::finish(pool, id, token, &outcome).await.unwrap()
}

/// One job.result for `job_id`, as a worker of `adapter` would send it.
#[allow(clippy::too_many_arguments)]
async fn result(
    pool: &PgPool,
    job_id: Uuid,
    adapter: &str,
    outcome: &str,
    class: Option<&str>,
    message: &str,
    raw: Option<Value>,
) {
    let error = class.map(
        |c| json!({ "class": c, "message": message, "retryable": false, "retry_after_ms": null }),
    );
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-08T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": format!("adapter-{adapter}@0.1.0"),
        "payload": {
            "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "test", "adapter_key": adapter, "adapter_version": "0.1.0",
            "started_at": "2026-12-08T10:00:00.100Z", "finished_at": "2026-12-08T10:00:00.300Z",
            "outcome": outcome, "error": error,
        },
    });
    // No answer: the key is left out (the contract takes no null).
    let mut body = body;
    if let Some(raw) = raw {
        body["payload"]["raw_response"] = raw;
    }
    if body["payload"]["error"].is_null() {
        body["payload"].as_object_mut().unwrap().remove("error");
    }
    let body = body.to_string();
    let handled = handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
    assert!(
        matches!(
            handled,
            courier_engine::services::events::Handled::Processed
        ),
        "{handled:?}"
    );
}

// ----------------------------------------------------------------------------- kept requests

#[sqlx::test(migrator = "MIGRATOR")]
async fn required_courier_without_the_organizations_login_answers_409_needs_login_and_keeps_the_request(
    pool: PgPool,
) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let reply = track(&app, &key, "skyline", "SL123456").await;
    let id = kept(&reply);
    assert_eq!(reply.body["error"]["kinds"], json!(["api_key"]));
    assert_eq!(
        reply.body["error"]["next"],
        format!("courier login-for {id}")
    );
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tracking_requests WHERE id = $1::uuid AND status = 'active'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1, "the request is kept");
    assert_eq!(common::count(&pool, "tracking_jobs").await, 0);
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(shown.body["stage"], "needs_login", "{:?}", shown.body);
    let message = shown.body["message"].as_str().unwrap();
    assert!(message.contains("(API key)"), "{message}");
    assert!(!message.contains("courier "), "{message}");
    assert_eq!(shown.body["next"], format!("courier login-for {id}"));
    // Asking again keeps the one request.
    kept(&track(&app, &key, "skyline", "SL123456").await);
    assert_eq!(common::count(&pool, "tracking_requests").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_kept_request_starts_once_the_organization_stores_its_login(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    let stored = call(
        &app,
        Method::PUT,
        "/v1/providers/skyline/login",
        Some(&admin),
        Some(json!({ "login": { "api_key": "ORG-A-KEY-0001" } })),
    )
    .await;
    assert_eq!(stored.status, 204, "{:?}", stored.body);
    sqlx::query("UPDATE shipments SET next_poll_at = now() WHERE next_poll_at IS NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    polling::poll_due(&pool, 100).await.unwrap();
    let org_a = common::organization(&pool, "Org A").await;
    let (scope, credential): (String, Option<String>) = sqlx::query_as(
        "SELECT s.access_scope, o.payload->'payload'->>'credential_ref'
           FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
           JOIN tracking_jobs j ON j.shipment_id = s.id
           JOIN outbox_messages o ON o.payload->'payload'->>'job_id' = j.id::text
          WHERE r.id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(scope, format!("org:{org_a}"));
    let own: Uuid = sqlx::query_scalar(
        "SELECT id FROM provider_credentials WHERE organization_id = $1 AND revoked_at IS NULL",
    )
    .bind(org_a)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(credential, Some(own.to_string()));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn org_a_requester_key_is_never_used_for_org_b_a_public_shipment_or_org_bs_repair(
    pool: PgPool,
) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, a_user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let app = app(&pool);
    let a_request = kept(&track(&app, &a_user, "skyline", "SL123456").await);
    let given = put_extras(
        &app,
        &a_user,
        &a_request,
        json!({ "api_key": "ORG-A-SECRET-77" }),
    )
    .await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(given.body["released"], true);
    // B asks for the same number: B has no login, nor the platform; A's is never used.
    let b_request = kept(&track(&app, &b_user, "skyline", "SL123456").await);
    let (scope, jobs): (String, i64) = sqlx::query_as(
        "SELECT s.access_scope, (SELECT count(*) FROM tracking_jobs j WHERE j.shipment_id = s.id)
           FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id WHERE r.id = $1::uuid",
    )
    .bind(&b_request)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((scope.as_str(), jobs), ("public", 0));
    // A repair of the courier with no failures of A's own: A's login is not handed out.
    let task = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version)
         VALUES ($1, 'repair', 'skyline', '0.1.0')",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    let claimed = repairs::claim(&pool)
        .await
        .unwrap()
        .expect("the repair is handed out");
    assert_eq!(claimed.id, task);
    let login = credentials::login_for_repair(&pool, &store(), task, claimed.claim_token)
        .await
        .unwrap();
    assert!(
        login.is_none(),
        "another organization's login is never the repair's"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn org_b_key_for_org_a_built_courier_is_stored_in_bs_scope_and_verified_on_bs_first_lookup(
    pool: PgPool,
) {
    let org_a = common::organization(&pool, "Org A").await;
    courier(
        &pool,
        "skyline",
        "live",
        "required",
        &["api_key"],
        Some(org_a),
    )
    .await;
    let (_, b_admin) = common::org_admin_of(&pool, "admin@b.example.com", "Org B").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let org_b = common::organization(&pool, "Org B").await;
    let app = app(&pool);
    let stored = call(
        &app,
        Method::PUT,
        "/v1/providers/skyline/login",
        Some(&b_admin),
        Some(json!({ "login": { "api_key": "ORG-B-KEY-0002" } })),
    )
    .await;
    assert_eq!(stored.status, 204, "{:?}", stored.body);
    let (credential, organization, verified): (Uuid, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT id, organization_id, verified_at IS NOT NULL FROM provider_credentials",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((organization, verified), (Some(org_b), false));
    let reply = track(&app, &b_user, "skyline", "SL555555").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let payload: Value = sqlx::query_scalar("SELECT payload FROM outbox_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payload["payload"]["credential_ref"], credential.to_string());
    // The worker was handed B's login for the attempt; the courier answers "not found".
    sqlx::query("UPDATE job_attempts SET credential_id = $2 WHERE job_id = $1")
        .bind(job_id)
        .bind(credential)
        .execute(&pool)
        .await
        .unwrap();
    result(&pool, job_id, "skyline", "NOT_FOUND", None, "", None).await;
    let verified: bool = sqlx::query_scalar(
        "SELECT verified_at IS NOT NULL FROM provider_credentials WHERE id = $1",
    )
    .bind(credential)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(verified);
}

// ----------------------------------------------------------------------------- PUT extras

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_by_another_user_of_the_same_organization_is_404(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, owner) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, colleague) = common::user_of(&pool, "v@a.example.com", "Org A").await;
    let (_, admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &owner, "skyline", "SL123456").await);
    for key in [&colleague, &admin] {
        let reply = put_extras(&app, key, &id, json!({ "api_key": "NOT-THEIRS-123" })).await;
        assert_eq!(reply.status, 404, "{:?}", reply.body);
    }
    let unknown = put_extras(
        &app,
        &owner,
        &Uuid::now_v7().to_string(),
        json!({ "api_key": "X" }),
    )
    .await;
    assert_eq!(unknown.status, 404);
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_on_a_cancelled_request_is_404(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    let cancelled = call(
        &app,
        Method::DELETE,
        &format!("/v1/tracking-requests/{id}"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(cancelled.status, 204);
    let reply = put_extras(&app, &key, &id, json!({ "api_key": "LATE-KEY-123" })).await;
    assert_eq!(reply.status, 404, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_by_a_user_without_organization_is_refused(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, admin) = common::admin(&pool, "root@example.com").await;
    let app = app(&pool);
    let id = kept(&track(&app, &admin, "skyline", "SL123456").await);
    let reply = put_extras(&app, &admin, &id, json!({ "api_key": "PLATFORM-WIDE-1" })).await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("courier-admin set-credential")
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        stored, 0,
        "a typed secret never becomes the platform's login"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_never_echoes_a_value_in_errors(pool: PgPool) {
    const SENTINEL: &str = "SENTINEL-VALUE-9931";
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    for slot in [
        "api_key",
        "token",
        "username",
        "password",
        "client_id",
        "client_secret",
        "account_code",
        "link",
    ] {
        let bad = format!("{SENTINEL}\u{7}");
        let reply = put_extras(&app, &key, &id, json!({ slot: bad })).await;
        // A link that is no readable address is kept whole as a held secret (Phase 3's rule);
        // every other slot refuses the control character. Neither ever echoes it.
        assert!(
            slot == "link" || reply.status.is_client_error(),
            "{slot}: {:?}",
            reply.body
        );
        assert!(
            !reply.body.to_string().contains(SENTINEL),
            "{slot}: {:?}",
            reply.body
        );
    }
    let numbers = put_extras(
        &app,
        &key,
        &id,
        json!({ "extra_tracking_numbers": [SENTINEL] }),
    )
    .await;
    assert_eq!(numbers.status, 422);
    assert!(!numbers.body.to_string().contains(SENTINEL));
    for raw in [
        format!(r#"{{"api_key": "{SENTINEL}", "bogus": 1}}"#),
        format!(r#"{{"api_key": "{SENTINEL}""#),
        format!(r#"{{"api_key": ["{SENTINEL}"]}}"#),
    ] {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(format!("/v1/tracking-requests/{id}/extras"))
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(raw.clone()))
            .unwrap();
        let reply = common::send(&app, request).await;
        assert!(reply.status.is_client_error(), "{raw}");
        assert!(
            !reply.body.to_string().contains(SENTINEL),
            "{:?}",
            reply.body
        );
    }
    let fine = put_extras(&app, &key, &id, json!({ "password": SENTINEL })).await;
    assert_eq!(fine.status, 200, "{:?}", fine.body);
    assert_eq!(fine.body["secrets_held"], json!(["password"]));
    assert!(!fine.body.to_string().contains(SENTINEL));
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log t WHERE strpos(t::text, $1) > 0")
            .bind(SENTINEL)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_is_limited_per_request_and_day(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    for i in 0..10 {
        let reply = put_extras(
            &app,
            &key,
            &id,
            json!({ "api_key": format!("TRY-{i}-KEY") }),
        )
        .await;
        assert_eq!(reply.status, 200, "{i}: {:?}", reply.body);
    }
    let reply = put_extras(&app, &key, &id, json!({ "api_key": "TRY-11-KEY" })).await;
    assert_eq!(reply.status, 429);
}

// ----------------------------------------------------------------------------- paused builds

/// A courier added by `admin_key`'s caller, its build finished as needing an API key.
async fn paused_build(pool: &PgPool, app: &axum::Router, admin_key: &str, code: &str) {
    let added = call(
        app,
        Method::POST,
        "/v1/providers",
        Some(admin_key),
        Some(json!({ "name": "Paused Courier", "code": code,
                     "tracking_url": format!("https://track.{code}.com/t") })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let task = repairs::claim(pool).await.unwrap().expect("the build task");
    let outcome: Finish = serde_json::from_value(json!({
        "status": "failed", "reason": "needs a login",
        "needs_login": { "kinds": ["api_key"] },
    }))
    .unwrap();
    assert!(
        repairs::finish(pool, task.id, task.claim_token, &outcome)
            .await
            .unwrap()
    );
    let (status, waiting, since): (String, bool, bool) = sqlx::query_as(
        "SELECT status, waiting_for_login, needs_login_since IS NOT NULL FROM providers WHERE code = $1",
    )
    .bind(code)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), waiting, since), ("failed", true, true));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn put_extras_resumes_a_build_paused_for_the_adding_organizations_login(pool: PgPool) {
    let (_, admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let (_, user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    paused_build(&pool, &app, &admin, "pausedco").await;
    let reply = track(&app, &user, "pausedco", "PC123456").await;
    let id = kept(&reply);
    assert_eq!(reply.body["error"]["kinds"], json!(["api_key"]));
    let given = put_extras(&app, &user, &id, json!({ "api_key": "ADDER-KEY-123" })).await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(given.body["released"], true);
    let (status, waiting, since): (String, bool, bool) = sqlx::query_as(
        "SELECT status, waiting_for_login, needs_login_since IS NOT NULL FROM providers
          WHERE code = 'pausedco'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), waiting, since),
        ("building", false, false)
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_organizations_extras_never_resume_the_paused_build(pool: PgPool) {
    let (_, root) = common::admin(&pool, "root@example.com").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let app = app(&pool);
    paused_build(&pool, &app, &root, "pausedco").await;
    let id = kept(&track(&app, &b_user, "pausedco", "PC123456").await);
    let given = put_extras(&app, &b_user, &id, json!({ "api_key": "ORG-B-KEY-555" })).await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    let (status, waiting): (String, bool) =
        sqlx::query_as("SELECT status, waiting_for_login FROM providers WHERE code = 'pausedco'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), waiting),
        ("failed", true),
        "B's key is B's alone"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn needs_login_finish_pauses_the_build_with_stage_needs_login_and_kinds(pool: PgPool) {
    courier(&pool, "skyline", "building", "optional", &[], None).await;
    // No canonical kind: an ordinary failed try, nothing assumed.
    assert!(
        finish_failed(
            &pool,
            "skyline",
            json!({ "needs_login": { "kinds": ["bogus"] } })
        )
        .await
    );
    let status: String = scalar(
        &pool,
        "SELECT status FROM providers WHERE code = $1",
        "skyline",
    )
    .await;
    assert_eq!(status, "building");
    assert!(
        finish_failed(
            &pool,
            "skyline",
            json!({ "needs_login": { "kinds": ["token", "bogus", "api_key", "token"] } })
        )
        .await
    );
    let (status, mode, required, kinds): (String, String, bool, Vec<String>) = sqlx::query_as(
        "SELECT status, credential_mode, requires_credential, credential_kinds FROM providers
          WHERE code = 'skyline'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), mode.as_str(), required, kinds),
        (
            "failed",
            "required",
            true,
            vec!["api_key".to_string(), "token".to_string()]
        )
    );
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(shown.body["stage"], "needs_login");
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .contains("(API key, token)")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn needs_login_finish_while_a_login_is_stored_counts_as_an_ordinary_failure(pool: PgPool) {
    courier(&pool, "skyline", "building", "optional", &[], None).await;
    let mut login = credentials::SecretFields::new();
    login.insert("api_key".into(), json!("PLATFORM-KEY-1"));
    credentials::set_credential(&pool, &store(), "skyline", "login", &login)
        .await
        .unwrap();
    assert!(
        finish_failed(
            &pool,
            "skyline",
            json!({ "needs_login": { "kinds": ["api_key"] } })
        )
        .await
    );
    let (status, waiting): (String, bool) =
        sqlx::query_as("SELECT status, waiting_for_login FROM providers WHERE code = 'skyline'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), waiting), ("building", false));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn build_waiting_seven_days_for_a_login_fails_and_its_held_secrets_are_deleted(pool: PgPool) {
    let id = courier(&pool, "skyline", "failed", "required", &["api_key"], None).await;
    sqlx::query(
        "UPDATE providers SET waiting_for_login = true, build_failure = $2, site_approved_by = NULL,
                              needs_login_since = now() - interval '8 days'
          WHERE id = $1",
    )
    .bind(id)
    .bind(repairs::LOGIN_MISSING_BUILD_FAILURE)
    .execute(&pool)
    .await
    .unwrap();
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let request = kept(&track(&app, &key, "skyline", "SL123456").await);
    let given = put_extras(&app, &key, &request, json!({ "api_key": "HELD-KEY-1234" })).await;
    assert_eq!(
        given.body["released"], false,
        "the site waits for a platform admin"
    );
    assert_eq!(
        retention::fail_unanswered_logins(&pool, 100).await.unwrap(),
        1
    );
    let (waiting, failure, since): (bool, String, bool) = sqlx::query_as(
        "SELECT waiting_for_login, build_failure, needs_login_since IS NOT NULL FROM providers
          WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (waiting, failure.as_str(), since),
        (false, repairs::LOGIN_NEVER_GIVEN, false)
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "the ciphertext is gone");
    let shown = get(&app, &format!("/v1/tracking-requests/{request}"), &key).await;
    // Phase 9: the user's word for a courier that cannot be read now.
    assert_eq!(shown.body["stage"], "not_available");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn stale_held_secrets_are_deleted_not_only_revoked(pool: PgPool) {
    let id = courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    sqlx::query("UPDATE providers SET site_approved_by = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let request = kept(&track(&app, &key, "skyline", "SL123456").await);
    put_extras(&app, &key, &request, json!({ "api_key": "HELD-KEY-1234" })).await;
    assert_eq!(
        retention::delete_stale_held(&pool, 100).await.unwrap(),
        0,
        "not stale yet"
    );
    sqlx::query("UPDATE provider_credentials SET held_at = now() - interval '31 days'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(retention::delete_stale_held(&pool, 100).await.unwrap(), 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

// ----------------------------------------------------------------------------- hosts

#[sqlx::test(migrator = "MIGRATOR")]
async fn needs_host_on_an_ip_local_name_punycode_public_suffix_or_paste_site_is_refused(
    pool: PgPool,
) {
    courier(&pool, "skyhost", "building", "optional", &[], None).await;
    for host in [
        "10.0.0.1",
        "169.254.169.254",
        "printer.local",
        "api.internal",
        "xn--skyhst-9ya.com",
        "co.uk",
        "com",
        "pastebin.com",
        "gist.github.com",
        "raw.githubusercontent.com",
        "acme.vercel.app",
        "127.0.0.1.nip.io",
        "api.skyhost.com",
        "track.skyhost.com",
        "API.SKYHOST.COM",
    ] {
        assert!(finish_failed(&pool, "skyhost", json!({ "needs_host": host })).await);
        let pending: Option<String> = scalar(
            &pool,
            "SELECT pending_host FROM providers WHERE code = $1",
            "skyhost",
        )
        .await;
        assert_eq!(pending, None, "{host}");
    }
    assert!(
        finish_failed(
            &pool,
            "skyhost",
            json!({ "needs_host": "api.partnerapi.com" })
        )
        .await
    );
    let (pending, source): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pending_host, pending_host_source FROM providers WHERE code = 'skyhost'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending.as_deref(), Some("api.partnerapi.com"));
    assert_eq!(source.as_deref(), Some("agent"));
    let alerts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE details->>'reason' = 'host_waiting'
                                       AND details->>'host' = 'api.partnerapi.com'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(alerts, 1);
    // The build waits for the decision: no new try is opened.
    onboarding::open_build_tasks(&pool).await.unwrap();
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repair_tasks WHERE adapter_key = 'skyhost' AND status = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 0);
}

async fn host_waiting(pool: &PgPool) {
    courier(pool, "skyhost", "building", "optional", &[], None).await;
    assert!(
        finish_failed(
            pool,
            "skyhost",
            json!({ "needs_host": "api.partnerapi.com" })
        )
        .await
    );
}

async fn approve_host(app: &axum::Router, key: &str, host: &str, use_as: &str) -> common::Reply {
    call(
        app,
        Method::POST,
        "/v1/providers/skyhost/hosts/approve",
        Some(key),
        Some(json!({ "host": host, "as": use_as })),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_a_platform_admin_approves_a_host_and_only_the_exact_pending_host(pool: PgPool) {
    host_waiting(&pool).await;
    let (_, org_admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let (_, root) = common::admin(&pool, "root@example.com").await;
    let app = app(&pool);
    let refused = approve_host(&app, &org_admin, "api.partnerapi.com", "api").await;
    assert_eq!(refused.status, 403, "{:?}", refused.body);
    let rejected = call(
        &app,
        Method::POST,
        "/v1/providers/skyhost/hosts/reject",
        Some(&org_admin),
        None,
    )
    .await;
    assert_eq!(rejected.status, 403);
    for other in [
        "evil.partnerapi.com",
        "partnerapi.com",
        "api.partnerapi.com.evil.com",
    ] {
        let wrong = approve_host(&app, &root, other, "api").await;
        assert_eq!(wrong.status, 422, "{other}: {:?}", wrong.body);
    }
    let approved = approve_host(&app, &root, "api.partnerapi.com", "api").await;
    assert_eq!(approved.status, 200, "{:?}", approved.body);
    let (hosts, domain, pending): (Vec<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT hosts, domain, pending_host FROM providers WHERE code = 'skyhost'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(hosts.contains(&"api.partnerapi.com".to_string()));
    assert_eq!(
        domain.as_deref(),
        Some("skyhost.com"),
        "the courier keeps its whole domain (its key endpoint on another subdomain)"
    );
    assert_eq!(pending, None);
    let again = approve_host(&app, &root, "api.partnerapi.com", "api").await;
    assert_eq!(again.status, 409, "nothing waits any more");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_doc_host_never_joins_hosts(pool: PgPool) {
    host_waiting(&pool).await;
    let (_, root) = common::admin(&pool, "root@example.com").await;
    let app = app(&pool);
    let approved = approve_host(&app, &root, "api.partnerapi.com", "doc").await;
    assert_eq!(approved.status, 200, "{:?}", approved.body);
    let (hosts, docs, domain): (Vec<String>, Vec<String>, Option<String>) =
        sqlx::query_as("SELECT hosts, doc_hosts, domain FROM providers WHERE code = 'skyhost'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hosts, vec!["track.skyhost.com".to_string()]);
    assert_eq!(docs, vec!["api.partnerapi.com".to_string()]);
    assert_eq!(domain.as_deref(), Some("skyhost.com"));
    // A user's link is only ever read: never as an api host.
    let (_, user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    courier(&pool, "skyuser", "live", "optional", &[], None).await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(
            json!({ "provider_code": "skyuser", "tracking_number": "SU123456",
                     "extras": { "link": "https://docs.partnerportal.com/guide" } }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let (pending, source): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pending_host, pending_host_source FROM providers WHERE code = 'skyuser'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending.as_deref(), Some("docs.partnerportal.com"));
    assert_eq!(source.as_deref(), Some("user_link"));
    let as_api = call(
        &app,
        Method::POST,
        "/v1/providers/skyuser/hosts/approve",
        Some(&root),
        Some(json!({ "host": "docs.partnerportal.com", "as": "api" })),
    )
    .await;
    assert_eq!(as_api.status, 422, "{:?}", as_api.body);
    let listed = get(&app, "/v1/discoveries", &root).await;
    let item = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "skyuser")
        .cloned()
        .expect("the waiting host is listed");
    assert_eq!(item["pending_host_note"], "a user gave this link");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn user_link_on_a_paste_site_is_refused_at_intake(pool: PgPool) {
    courier(&pool, "skyline", "live", "optional", &[], None).await;
    let (_, user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM providers")
        .fetch_one(&pool)
        .await
        .unwrap();
    for (body, link) in [
        (
            json!({ "provider_code": "skyline" }),
            "https://pastebin.com/raw/abcd",
        ),
        (
            json!({ "new_courier": true, "provider_name": "Brand New Courier" }),
            "https://www.dropbox.com/s/x/page",
        ),
        (
            json!({ "provider_code": "skyline" }),
            "https://gist.github.com/someone/123",
        ),
    ] {
        let mut body = body;
        body["tracking_number"] = json!("SL123456");
        body["extras"] = json!({ "link": link });
        let reply = call(
            &app,
            Method::POST,
            "/v1/tracking-requests",
            Some(&user),
            Some(body),
        )
        .await;
        assert_eq!(reply.status, 422, "{link}: {:?}", reply.body);
        assert_eq!(reply.body["error"]["details"]["field"], "extras.link");
    }
    assert_eq!(common::count(&pool, "tracking_requests").await, 0);
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM providers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before);
}

// ----------------------------------------------------------------------------- tracking_url

#[sqlx::test(migrator = "MIGRATOR")]
async fn admin_tracking_url_query_is_stored_encrypted_and_never_in_tracking_url_notes_or_the_task(
    pool: PgPool,
) {
    const SECRET: &str = "SECRETQ12345";
    let (_, admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let app = app(&pool);
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": "Q Courier", "code": "qcourier",
                     "tracking_url": format!("https://track.qcourier.com/t/view?key={SECRET}#top") })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let (url, notes, hidden): (String, String, bool) = sqlx::query_as(
        "SELECT tracking_url, notes, tracking_url_rest IS NOT NULL FROM providers
          WHERE code = 'qcourier'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(url, "https://track.qcourier.com/t/view");
    assert_eq!(notes, "Tracked at https://track.qcourier.com/t/view");
    assert!(hidden);
    for table in ["providers", "repair_tasks", "audit_log", "alerts"] {
        let sql = format!("SELECT count(*) FROM {table} t WHERE strpos(t::text, $1) > 0");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(SECRET)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    let task = repairs::claim(&pool)
        .await
        .unwrap()
        .expect("the build task");
    assert_eq!(task.request["has_link"], true);
    assert_eq!(
        task.request["tracking_url"],
        "https://track.qcourier.com/t/view"
    );
    let link = credentials::link_for_repair(&pool, &store(), task.id, task.claim_token)
        .await
        .unwrap();
    assert_eq!(
        link.as_deref(),
        Some("https://track.qcourier.com/t/view?key=SECRETQ12345#top")
    );
    // Another claim's token gets nothing.
    let other = credentials::link_for_repair(&pool, &store(), task.id, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(other, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn migration_0054_strips_queries_from_existing_tracking_urls_and_notes(pool: PgPool) {
    let id = courier(&pool, "skyold", "live", "optional", &[], None).await;
    sqlx::query(
        "UPDATE providers SET tracking_url = 'https://track.skyold.com/t?key=OLDSECRET1',
                              notes = 'Tracked at https://track.skyold.com/t?key=OLDSECRET1 daily'
          WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let migration = include_str!("../migrations/0054_credential_mode.sql");
    let tail = &migration[migration
        .find("-- Stored before this migration")
        .expect("the clean-up part")..];
    sqlx::raw_sql(sqlx::AssertSqlSafe(tail.to_string()))
        .execute(&pool)
        .await
        .unwrap();
    let (url, notes): (String, String) =
        sqlx::query_as("SELECT tracking_url, notes FROM providers WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(url, "https://track.skyold.com/t");
    assert_eq!(notes, "Tracked at https://track.skyold.com/t daily");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn credential_mode_mirrors_requires_credential(pool: PgPool) {
    let id = courier(&pool, "skymode", "live", "optional", &[], None).await;
    let state = |pool: PgPool| async move {
        sqlx::query_as::<_, (String, bool)>(
            "SELECT credential_mode, requires_credential FROM providers WHERE code = 'skymode'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    // A writer of only the old column (older migrations and tests) keeps the two equal.
    sqlx::query("UPDATE providers SET requires_credential = true WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(state(pool.clone()).await, ("required".into(), true));
    sqlx::query("UPDATE providers SET credential_mode = 'none' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(state(pool.clone()).await, ("none".into(), false));
    // Both given and disagreeing: the check refuses it.
    let refused = sqlx::query(
        "UPDATE providers SET credential_mode = 'optional', requires_credential = true WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await;
    assert!(refused.is_err());
    let refused = sqlx::query(
        "INSERT INTO providers (id, code, name, status, credential_mode, requires_credential)
         VALUES ($1, 'skybad', 'Sky Bad', 'building', 'none', true)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await;
    assert!(refused.is_err());
    // An insert that names only the old column (a migration of the templates before Phase 6).
    sqlx::query(
        "INSERT INTO providers (id, code, name, status, requires_credential)
         VALUES ($1, 'skyolder', 'Sky Older', 'building', true)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let mode: String = scalar(
        &pool,
        "SELECT credential_mode FROM providers WHERE code = $1",
        "skyolder",
    )
    .await;
    assert_eq!(mode, "required");
}

// ----------------------------------------------------------------------------- repair signals

/// A lookup of the dummy courier for `number`, failed with `class`.
async fn dummy_fails(
    pool: &PgPool,
    key: &str,
    number: &str,
    class: &str,
    message: &str,
    raw: Option<Value>,
) {
    let reply = common::track(&common::app(pool), key, number).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    result(pool, job_id, "dummy", "FAILURE", Some(class), message, raw).await;
}

async fn repairs_opened(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM repair_tasks WHERE adapter_key = 'dummy' AND kind = 'repair'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn backdate_samples(pool: &PgPool, hours: i32) {
    sqlx::query(
        "UPDATE adapter_failure_samples SET created_at = now() - make_interval(hours => $1)",
    )
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn timeouts_of_three_shipments_over_two_hours_without_success_open_a_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T1",
        "NETWORK_TIMEOUT",
        "read timed out",
        None,
    )
    .await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T2",
        "ADAPTER_TIMEOUT",
        "took too long",
        None,
    )
    .await;
    backdate_samples(&pool, 3).await;
    assert_eq!(repairs_opened(&pool).await, 0);
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T3",
        "NETWORK_TIMEOUT",
        "read timed out",
        None,
    )
    .await;
    assert_eq!(repairs_opened(&pool).await, 1);
    let (signal, body): (Option<String>, Option<Value>) = sqlx::query_as(
        "SELECT signal, body FROM adapter_failure_samples ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((signal.as_deref(), body), (Some("timeout"), None));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn timeouts_while_other_lookups_succeed_open_no_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T1",
        "NETWORK_TIMEOUT",
        "read timed out",
        None,
    )
    .await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T2",
        "NETWORK_TIMEOUT",
        "read timed out",
        None,
    )
    .await;
    backdate_samples(&pool, 3).await;
    // Another lookup of this version succeeded an hour ago: the courier answers others.
    sqlx::query(
        "UPDATE adapter_versions SET last_success_at = now() - interval '1 hour'
          WHERE version = '0.1.0'",
    )
    .execute(&pool)
    .await
    .unwrap();
    dummy_fails(
        &pool,
        &key,
        "DUMMY-T3",
        "NETWORK_TIMEOUT",
        "read timed out",
        None,
    )
    .await;
    assert_eq!(repairs_opened(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_short_outage_of_five_minutes_opens_no_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    for number in ["DUMMY-T1", "DUMMY-T2", "DUMMY-T3", "DUMMY-T4"] {
        dummy_fails(
            &pool,
            &key,
            number,
            "NETWORK_TIMEOUT",
            "read timed out",
            None,
        )
        .await;
    }
    assert_eq!(repairs_opened(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn moved_address_with_a_block_counts_toward_a_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let page = json!({ "content_type": "text/html", "body": "<html>Page not found</html>" });
    // A block without a moved address is the courier's doing: it counts for nothing.
    for number in ["DUMMY-B1", "DUMMY-B2", "DUMMY-B3"] {
        dummy_fails(
            &pool,
            &key,
            number,
            "BLOCKED",
            "the courier refused",
            Some(page.clone()),
        )
        .await;
    }
    assert_eq!(repairs_opened(&pool).await, 0);
    for number in ["DUMMY-M1", "DUMMY-M2", "DUMMY-M3"] {
        dummy_fails(
            &pool,
            &key,
            number,
            "BLOCKED",
            "moved: 404 at /track",
            Some(page.clone()),
        )
        .await;
    }
    assert_eq!(repairs_opened(&pool).await, 1);
    let moved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM adapter_failure_samples WHERE signal = 'moved' AND body IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(moved, 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn repeated_session_expiry_counts_toward_a_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    dummy_fails(&pool, &key, "DUMMY-S1", "AUTH_EXPIRED", "signed out", None).await;
    dummy_fails(&pool, &key, "DUMMY-S2", "AUTH_EXPIRED", "signed out", None).await;
    backdate_samples(&pool, 4).await;
    dummy_fails(&pool, &key, "DUMMY-S3", "AUTH_EXPIRED", "signed out", None).await;
    assert_eq!(repairs_opened(&pool).await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_session_lost_while_a_person_answers_never_opens_a_repair(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-L1",
        "SESSION_LOST",
        "session gone",
        None,
    )
    .await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-L2",
        "SESSION_LOST",
        "session gone",
        None,
    )
    .await;
    backdate_samples(&pool, 4).await;
    dummy_fails(
        &pool,
        &key,
        "DUMMY-L3",
        "SESSION_LOST",
        "session gone",
        None,
    )
    .await;
    assert_eq!(repairs_opened(&pool).await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn reaped_jobs_count_toward_adapter_degraded(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = common::app(&pool);
    for i in 0..10 {
        common::track(&app, &key, &format!("DUMMY-R{i}")).await;
    }
    sqlx::query(
        "INSERT INTO adapter_versions (id, adapter_id, version)
         SELECT gen_random_uuid(), id, '0.1.0' FROM adapters WHERE key = 'dummy'
         ON CONFLICT DO NOTHING",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE job_attempts a SET closed_by = 'reaper', outcome = 'FAILURE', closed_at = now(),
                error_class = CASE WHEN s.tracking_number ~ '[02468]$' THEN 'WORKER_LOST'
                                   ELSE 'QUEUE_WAIT_EXCEEDED' END::error_class
           FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE j.id = a.job_id",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(health::check_health(&pool).await.unwrap() >= 1);
    let failures: Value = sqlx::query_scalar(
        "SELECT details->'failures' FROM alerts WHERE kind = 'adapter_degraded'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failures["WORKER_LOST"], 5, "{failures}");
    assert_eq!(failures["QUEUE_WAIT_EXCEEDED"], 5, "{failures}");
}

// ------------------------------------------------------------------------ a link given alone

/// The organization's credential rows for the courier: (in use, held, held link-only).
async fn credential_rows(pool: &PgPool, code: &str) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE c.held_at IS NULL),
                count(*) FILTER (WHERE c.held_at IS NOT NULL),
                count(*) FILTER (WHERE c.held_at IS NOT NULL AND c.link_only)
           FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
          WHERE p.code = $1 AND c.revoked_at IS NULL",
    )
    .bind(code)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_link_given_alone_is_never_released_as_the_organizations_login(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let id = kept(&track(&app, &key, "skyline", "SL123456").await);
    let given = put_extras(
        &app,
        &key,
        &id,
        json!({ "link": "https://track.skyline.com/s/7f3a9c" }),
    )
    .await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(given.body["released"], false, "a link is no login");
    assert_eq!(credential_rows(&pool, "skyline").await, (0, 1, 1));
    // A further number is still told to give a login, not left waiting on the link.
    kept(&track(&app, &key, "skyline", "SL654321").await);

    // The real key typed later is released, and takes the link over (no lock-out).
    let given = put_extras(&app, &key, &id, json!({ "api_key": "REAL-KEY-12345" })).await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(given.body["released"], true, "{:?}", given.body);
    assert_eq!(credential_rows(&pool, "skyline").await, (1, 0, 0));
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM provider_credentials WHERE revoked_at IS NULL AND held_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let secret = credentials::SecretStore::get(&store(), &mut conn, id)
        .await
        .unwrap()
        .expect("the released login");
    assert_eq!(secret["api_key"], "REAL-KEY-12345");
    assert_eq!(secret["link_full"], "https://track.skyline.com/s/7f3a9c");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_link_given_after_a_held_key_never_wipes_the_key(pool: PgPool) {
    let id = courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    // Not approved yet: what the requester types stays held.
    sqlx::query("UPDATE providers SET site_approved_by = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let request = kept(&track(&app, &key, "skyline", "SL123456").await);
    let given = put_extras(&app, &key, &request, json!({ "api_key": "HELD-KEY-12345" })).await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    let given = put_extras(
        &app,
        &key,
        &request,
        json!({ "link": "https://track.skyline.com/s/7f3a9c" }),
    )
    .await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(credential_rows(&pool, "skyline").await, (0, 1, 0));
    let held: Uuid = sqlx::query_scalar(
        "SELECT id FROM provider_credentials WHERE revoked_at IS NULL AND held_at IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let secret = credentials::SecretStore::get_held(&store(), &mut conn, held)
        .await
        .unwrap()
        .expect("the held secret");
    assert_eq!(secret["api_key"], "HELD-KEY-12345");
    assert_eq!(secret["link_full"], "https://track.skyline.com/s/7f3a9c");
    // A held secret is still never read as a login.
    assert!(
        credentials::SecretStore::get(&store(), &mut conn, held)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_kept_request_keeps_its_further_numbers_too(pool: PgPool) {
    courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(
            json!({ "provider_code": "skyline", "tracking_number": "SL123456",
                     "extras": { "extra_tracking_numbers": ["SL223456", "SL323456"] } }),
        ),
    )
    .await;
    let first = kept(&reply);
    let extra = reply.body["error"]["extra_requests"]
        .as_array()
        .expect("the further numbers' requests")
        .clone();
    assert_eq!(extra.len(), 2, "{:?}", reply.body);
    let mut ids = vec![first];
    for (made, number) in extra.iter().zip(["SL223456", "SL323456"]) {
        assert_eq!(made["tracking_number"], number);
        ids.push(made["id"].as_str().unwrap().to_string());
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tracking_requests WHERE status = 'active' AND id::text = ANY($1)",
    )
    .bind(&ids)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 3, "every number is kept");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_build_reads_a_link_given_alone_only_once_the_site_is_approved(pool: PgPool) {
    let (_, admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let app = app(&pool);
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": "Link Courier", "code": "linkco",
                     "tracking_url": "https://track.linkco.com/t" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    sqlx::query("UPDATE providers SET site_approved_by = NULL WHERE code = 'linkco'")
        .execute(&pool)
        .await
        .unwrap();
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&admin),
        Some(
            json!({ "provider_code": "linkco", "tracking_number": "LC123456",
                     "extras": { "link": "https://track.linkco.com/s/7f3a9c" } }),
        ),
    )
    .await;
    assert!(reply.status.is_success(), "{:?}", reply.body);
    assert_eq!(credential_rows(&pool, "linkco").await, (0, 1, 1));
    let task = repairs::claim(&pool)
        .await
        .unwrap()
        .expect("the build task");
    let unapproved = credentials::link_for_repair(&pool, &store(), task.id, task.claim_token)
        .await
        .unwrap();
    assert_eq!(
        unapproved, None,
        "held until a platform admin approves the site"
    );
    sqlx::query("UPDATE providers SET site_approved_by = 'admin' WHERE code = 'linkco'")
        .execute(&pool)
        .await
        .unwrap();
    let link = credentials::link_for_repair(&pool, &store(), task.id, task.claim_token)
        .await
        .unwrap();
    assert_eq!(link.as_deref(), Some("https://track.linkco.com/s/7f3a9c"));
    // Still never a login: nothing was released.
    assert_eq!(credential_rows(&pool, "linkco").await, (0, 1, 1));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_users_link_waiting_never_blocks_the_host_the_build_needs(pool: PgPool) {
    courier(&pool, "skyhost", "building", "optional", &[], None).await;
    assert!(
        onboarding::note_user_link(&pool, "skyhost", "https://some-blog.com/post")
            .await
            .unwrap()
    );
    assert!(
        finish_failed(
            &pool,
            "skyhost",
            json!({ "needs_host": "api.partnerapi.com" })
        )
        .await
    );
    let (pending, source): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT pending_host, pending_host_source FROM providers WHERE code = 'skyhost'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending.as_deref(), Some("api.partnerapi.com"));
    assert_eq!(source.as_deref(), Some("agent"));
    // And a user's link never takes the slot from the build's own request.
    assert!(
        !onboarding::note_user_link(&pool, "skyhost", "https://other-blog.com/post")
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_organizations_login_never_unblocks_a_required_courier(pool: PgPool) {
    let id = courier(&pool, "skyline", "live", "required", &["api_key"], None).await;
    let (_, a_user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let app = app(&pool);
    // Org A's own login, released at once (the site is approved).
    let a_request = kept(&track(&app, &a_user, "skyline", "SL111111").await);
    let given = put_extras(
        &app,
        &a_user,
        &a_request,
        json!({ "api_key": "ORG-A-KEY-1234" }),
    )
    .await;
    assert_eq!(given.body["released"], true, "{:?}", given.body);

    // Org B has none: its request is kept, and shown as needing B's login.
    let b_request = kept(&track(&app, &b_user, "skyline", "SL222222").await);
    let shown = get(&app, &format!("/v1/tracking-requests/{b_request}"), &b_user).await;
    assert_eq!(shown.body["stage"], "needs_login", "{:?}", shown.body);

    // Org B's typed key is held (the site is no longer approved): B's lookups go on B's own
    // shipment and wait for B's key, never run with A's.
    sqlx::query("UPDATE providers SET site_approved_by = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    put_extras(
        &app,
        &b_user,
        &b_request,
        json!({ "api_key": "ORG-B-KEY-5678" }),
    )
    .await;
    let later = track(&app, &b_user, "skyline", "SL333333").await;
    assert!(
        later.status.is_success() || later.status == 409,
        "{:?}",
        later.body
    );
    let b_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
           JOIN users u ON u.email = 'u@b.example.com'
          WHERE s.access_scope = 'org:' || u.organization_id::text
             OR s.tracking_number IN ('SL222222', 'SL333333')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(b_jobs, 0, "no lookup of Org B ran with Org A's login");
}
