//! 2026-12-09, the owner's manual test and their question: "in first time what if the provider
//! needs a otp, captcha or email password login. It should also be handled like it agent should
//! ask for otp, captcha or email password if needed to create adapter just like a tracking id
//! given now."
//!
//! The Engine's side of a first build behind a login and a one-time code, over the real public
//! and internal APIs, with this test playing the AI repair service: the build pauses for the
//! requester's login (`courier login-for`), asks the requester for a code and a picture check
//! (`courier answer <request id>`), and the first result reaches them. The answers are never
//! stored readable. Also: `courier answer` with a request's id (another organization's fails),
//! `in_progress` while a lookup is about to start, and a new courier's status shown as
//! provisional.

mod common;

use axum::{Router, http::Method};
use common::{call, call_with_claim, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{credentials::PgSecretStore, crypto::MasterKey, onboarding},
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
const ORG: &str = "Portal Traders";
/// Invented values: none of them may be stored readable anywhere.
const PASSWORD: &str = "Portal-Pass-7781-NEVER-STORED";
const CODE: &str = "604913";
const PICTURE_DIGITS: &str = "48213";
/// A 1x1 PNG: the CAPTCHA's picture.
const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

fn master() -> MasterKey {
    MasterKey::from_hex(&"3c".repeat(32), 1).unwrap()
}

fn app(pool: &PgPool) -> Router {
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master())),
    )
}

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    api::internal::router(
        AppState::new(pool.clone(), config).with_secrets(PgSecretStore::new(master())),
    )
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
    body: Option<Value>,
) -> common::Reply {
    call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/{what}"),
        Some(REPAIR_TOKEN),
        Some(token),
        body,
    )
    .await
}

/// "Demo Portal": a courier being built, its site approved by a platform admin, added by
/// Portal Traders (so its build may use that organization's login).
async fn portal_courier(pool: &PgPool) {
    let organization = common::organization(pool, ORG).await;
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, status, tracking_url, hosts,
                                domain, site_approved_by, added_by_organization, build_started_at)
         VALUES ($1, 'demoportal', 'Demo Portal', 'scrape', 'building',
                 'https://portal.demoportal.com/portal/track', ARRAY['portal.demoportal.com'],
                 'demoportal.com', 'admin', $2, now())",
    )
    .bind(Uuid::now_v7())
    .bind(organization)
    .execute(pool)
    .await
    .unwrap();
}

async fn request_view(app: &Router, key: &str, id: &str) -> Value {
    let shown = get(app, &format!("/v1/tracking-requests/{id}"), key).await;
    assert_eq!(shown.status, 200, "{:?}", shown.body);
    shown.body
}

/// How many rows of any table hold `value` in plain text.
async fn rows_holding(pool: &PgPool, value: &str) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public' AND tablename <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut found = Vec::new();
    for table in tables {
        let sql = format!("SELECT count(*) FROM \"{table}\" t WHERE t::text LIKE '%' || $1 || '%'");
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(value)
            .fetch_one(pool)
            .await
            .unwrap();
        if count > 0 {
            found.push(table);
        }
    }
    found
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_first_build_behind_a_login_and_a_code_asks_the_requester_and_reaches_them(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    portal_courier(&pool).await;
    let (_, requester) = common::user_of(&pool, "requester@portal.example", ORG).await;
    let (_, colleague) = common::user_of(&pool, "colleague@portal.example", ORG).await;
    let (_, org_admin) = common::org_admin_of(&pool, "admin@portal.example", ORG).await;
    let (_, stranger) = common::org_admin_of(&pool, "admin@other.example", "Other Org").await;

    let made = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&requester),
        Some(json!({ "provider_code": "demoportal", "tracking_number": "PORTAL-OK-1" })),
    )
    .await;
    assert_eq!(made.status, 201, "{:?}", made.body);
    let id = made.id();
    assert_eq!(made.body["stage"], "looking_up");

    // 1. The build finds the courier signs in first, and no login is stored: it pauses.
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (task, token, body) = claim(&internal).await;
    assert_eq!(body["kind"], "new_provider");
    assert_eq!(
        post(&internal, task, &token, "login", None).await.status,
        204,
        "no login yet"
    );
    let paused = post(
        &internal,
        task,
        &token,
        "result",
        Some(
            json!({ "status": "failed", "reason": "the courier needs a login",
                     "needs_login": { "kinds": ["username", "password"] } }),
        ),
    )
    .await;
    assert!(paused.status.is_success(), "{:?}", paused.body);
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(shown["stage"], "needs_login", "{shown:?}");
    // 2026-12-09: a plain sentence; the command is apart, for whoever is not waiting in
    // `courier track` (which asks for the login itself).
    assert_eq!(
        shown["message"],
        "Demo Portal needs your login (email or username, password). The lookup starts by \
         itself once it is given."
    );
    assert_eq!(shown["next"], format!("courier login-for {id}"));
    assert_eq!(shown["in_progress"], false, "courier track stops waiting");
    assert_eq!(shown["credential_kinds"], json!(["password", "username"]));

    // 2. The requester gives it (`courier login-for`): stored encrypted, the build goes on.
    let given = call(
        &app,
        Method::PUT,
        &format!("/v1/tracking-requests/{id}/extras"),
        Some(&requester),
        Some(json!({ "username": "ops@portal.example", "password": PASSWORD })),
    )
    .await;
    assert_eq!(given.status, 200, "{:?}", given.body);
    assert_eq!(given.body["released"], true);
    assert!(!given.body.to_string().contains(PASSWORD));
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (task, token, _) = claim(&internal).await;
    let login = post(&internal, task, &token, "login", None).await;
    assert_eq!(login.status, 200, "the build signs in with it");
    assert_eq!(login.body["login"]["password"], PASSWORD);

    // 3. The courier sends a one-time code: the build asks the requester for it.
    let asked = post(
        &internal,
        task,
        &token,
        "questions",
        Some(json!({ "kind": "otp", "prompt": "Demo Portal sent a code by text message.",
                     "response_format": { "min_length": 6, "max_length": 6, "charset": "digits" } })),
    )
    .await;
    assert_eq!(asked.status, 201, "{:?}", asked.body);
    let question = asked.id();
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(shown["stage"], "needs_person", "{shown:?}");
    assert_eq!(
        shown["message"],
        "Demo Portal asks for a one-time code sent to you."
    );
    assert_eq!(shown["next"], format!("courier answer {id}"));
    assert_eq!(shown["in_progress"], false);
    let listed = get(&app, "/v1/interventions", &requester).await;
    assert_eq!(listed.body["items"][0]["id"], question.as_str());
    assert_eq!(listed.body["items"][0]["purpose"], "build");
    // `courier answer <request id>` finds it.
    let of_request = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &requester,
    )
    .await;
    assert_eq!(of_request.status, 200, "{:?}", of_request.body);
    assert_eq!(of_request.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(of_request.body["items"][0]["id"], question.as_str());
    assert_eq!(of_request.body["answered_by_others"], 0);
    // The organization's admin may answer it too; nobody else.
    let by_admin = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &org_admin,
    )
    .await;
    assert_eq!(by_admin.body["items"][0]["id"], question.as_str());
    for (who, key) in [
        ("a colleague", &colleague),
        ("another organization", &stranger),
    ] {
        let tried = get(&app, &format!("/v1/tracking-requests/{id}/challenges"), key).await;
        assert_eq!(tried.status, 404, "{who}: {:?}", tried.body);
        let tried = get(&app, &format!("/v1/interventions/{question}"), key).await;
        assert_eq!(tried.status, 404, "{who}");
        let tried = call(
            &app,
            Method::POST,
            &format!("/v1/interventions/{question}/response"),
            Some(key),
            Some(json!({ "response": "111111" })),
        )
        .await;
        assert_eq!(
            tried.status, 404,
            "{who}: answering through a request id fails"
        );
    }
    let answered = call(
        &app,
        Method::POST,
        &format!("/v1/interventions/{question}/response"),
        Some(&requester),
        Some(json!({ "response": CODE })),
    )
    .await;
    assert_eq!(answered.status, 202, "{:?}", answered.body);
    let got = post(
        &internal,
        task,
        &token,
        &format!("questions/{question}/answer"),
        None,
    )
    .await;
    assert_eq!(got.body, json!({ "status": "answered", "response": CODE }));
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(shown["stage"], "looking_up", "answered: the build goes on");
    assert_eq!(shown["in_progress"], true);

    // 4. A picture check during the build, answered the same way.
    let asked = post(
        &internal,
        task,
        &token,
        "questions",
        Some(
            json!({ "kind": "captcha", "prompt": "Type the digits in the picture.",
                     "image": { "content_type": "image/png", "data": PNG_1X1 } }),
        ),
    )
    .await;
    assert_eq!(asked.status, 201, "{:?}", asked.body);
    let picture = asked.id();
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(shown["message"], "Demo Portal asks for a picture check.");
    assert_eq!(shown["next"], format!("courier answer {id}"));
    let one = get(&app, &format!("/v1/interventions/{picture}"), &requester).await;
    assert_eq!(one.body["image"]["data"], PNG_1X1);
    let answered = call(
        &app,
        Method::POST,
        &format!("/v1/interventions/{picture}/response"),
        Some(&requester),
        Some(json!({ "response": PICTURE_DIGITS })),
    )
    .await;
    assert_eq!(answered.status, 202, "{:?}", answered.body);
    let got = post(
        &internal,
        task,
        &token,
        &format!("questions/{picture}/answer"),
        None,
    )
    .await;
    assert_eq!(got.body["response"], PICTURE_DIGITS);

    // 5. The trial read the requester's number: the first result reaches them at once.
    let first = post(
        &internal,
        task,
        &token,
        "first-result",
        Some(json!({ "tracking_number": "PORTAL-OK-1", "events": [
            { "raw_status": "booked", "occurred_at": "2026-12-08T08:00:00Z" },
            { "raw_status": "out-for-delivery", "occurred_at": "2026-12-09T07:30:00Z" },
        ] })),
    )
    .await;
    assert_eq!(first.status, 204, "{:?}", first.body);
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(shown["stage"], "first_result", "{shown:?}");
    let message = shown["message"].as_str().unwrap();
    assert!(
        message.starts_with(
            "Status: out for delivery (provisional: Demo Portal says \"out-for-delivery\"; last update"
        ),
        "{message}"
    );
    assert_eq!(
        shown["courier_says"]["provisional_status"],
        "OUT_FOR_DELIVERY"
    );
    assert_eq!(shown["courier_says"]["classified"], false);
    assert_eq!(
        shown["shipment_status"], "UNKNOWN",
        "nothing is mapped by itself"
    );

    // Nowhere in the database in plain text: the password, the code, the picture's digits.
    for secret in [PASSWORD, CODE, PICTURE_DIGITS] {
        assert_eq!(
            rows_holding(&pool, secret).await,
            Vec::<String>::new(),
            "{secret}"
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_build_on_the_platforms_own_login_is_answered_by_its_staff_and_the_request_says_so(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    portal_courier(&pool).await;
    let (_, requester) = common::user_of(&pool, "requester@portal.example", ORG).await;
    let (_, platform) = common::admin(&pool, "root@example.com").await;
    let made = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&requester),
        Some(json!({ "provider_code": "demoportal", "tracking_number": "PORTAL-OK-2" })),
    )
    .await;
    let id = made.id();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (task, token, _) = claim(&internal).await;
    // As if the platform's own login were used.
    sqlx::query("UPDATE repair_tasks SET login_scope = 'public' WHERE id = $1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    let asked = post(
        &internal,
        task,
        &token,
        "questions",
        Some(json!({ "kind": "otp", "prompt": "A code was sent to the account's phone." })),
    )
    .await;
    assert_eq!(asked.status, 201, "{:?}", asked.body);
    let of_request = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &requester,
    )
    .await;
    assert_eq!(of_request.body["items"], json!([]));
    assert_eq!(of_request.body["answered_by_others"], 1);
    let shown = request_view(&app, &requester, &id).await;
    assert_eq!(
        shown["stage"], "looking_up",
        "the requester has nothing to do"
    );
    let staff = get(&app, "/v1/interventions", &platform).await;
    assert_eq!(staff.body["items"][0]["id"], asked.id().as_str());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_challenge_is_found_by_its_requests_id_and_not_by_another_organization(
    pool: PgPool,
) {
    let app = app(&pool);
    let organization = common::organization(&pool, ORG).await;
    let (_, requester) = common::user_of(&pool, "requester@portal.example", ORG).await;
    let (_, stranger) = common::org_admin_of(&pool, "admin@other.example", "Other Org").await;
    let made = common::track(&app, &requester, "DUMMY-OTP-1").await;
    assert!(made.status.is_success(), "{:?}", made.body);
    let id = made.id();
    // The lookup's challenge, as a worker raises it on the organization's login.
    let challenge = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO human_interventions (id, job_id, attempt, sequence, kind, prompt, session_ref,
                                          execution_id, expires_at, organization_id, requester_id)
         SELECT $1, j.id, 1, 1, 'otp', 'Enter the code', gen_random_uuid(), gen_random_uuid(),
                now() + interval '10 minutes', $2, r.user_id
           FROM tracking_requests r JOIN tracking_jobs j ON j.shipment_id = r.shipment_id
          WHERE r.id = $3::uuid",
    )
    .bind(challenge)
    .bind(organization)
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();
    let mine = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &requester,
    )
    .await;
    assert_eq!(mine.status, 200, "{:?}", mine.body);
    assert_eq!(mine.body["items"][0]["id"], challenge.to_string());
    assert_eq!(mine.body["items"][0]["purpose"], "lookup");
    let theirs = get(
        &app,
        &format!("/v1/tracking-requests/{id}/challenges"),
        &stranger,
    )
    .await;
    assert_eq!(theirs.status, 404);
    assert_eq!(
        get(
            &app,
            "/v1/tracking-requests/not-an-id/challenges",
            &requester
        )
        .await
        .status,
        404
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_organizations_challenge_on_a_shared_shipment_is_not_counted_as_answered_by_others(
    pool: PgPool,
) {
    let app = app(&pool);
    common::organization(&pool, ORG).await;
    let other = common::organization(&pool, "Other Org").await;
    let (_, requester) = common::user_of(&pool, "requester@portal.example", ORG).await;
    let (stranger, _) = common::user_of(&pool, "user@other.example", "Other Org").await;
    let made = common::track(&app, &requester, "DUMMY-OTP-2").await;
    assert!(made.status.is_success(), "{:?}", made.body);
    let id = made.id();
    // A challenge on the same shipment, raised on the other organization's login.
    let challenge = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO human_interventions (id, job_id, attempt, sequence, kind, prompt, session_ref,
                                          execution_id, expires_at, organization_id, requester_id)
         SELECT $1, j.id, 1, 1, 'otp', 'Enter the code', gen_random_uuid(), gen_random_uuid(),
                now() + interval '10 minutes', $2, $3
           FROM tracking_requests r JOIN tracking_jobs j ON j.shipment_id = r.shipment_id
          WHERE r.id = $4::uuid",
    )
    .bind(challenge)
    .bind(other)
    .bind(stranger)
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();
    let path = format!("/v1/tracking-requests/{id}/challenges");
    let seen = get(&app, &path, &requester).await;
    assert_eq!(seen.status, 200, "{:?}", seen.body);
    assert_eq!(seen.body["items"], json!([]));
    assert_eq!(
        seen.body["answered_by_others"], 0,
        "another organization's challenge is not the caller's to know of"
    );
    // The same challenge on the platform's own login is the service staff's, and counted.
    sqlx::query("UPDATE human_interventions SET organization_id = NULL WHERE id = $1")
        .bind(challenge)
        .execute(&pool)
        .await
        .unwrap();
    let seen = get(&app, &path, &requester).await;
    assert_eq!(seen.body["items"], json!([]));
    assert_eq!(seen.body["answered_by_others"], 1);
}

// ----------------------------------------------------------------------------- in_progress

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_about_to_start_on_a_courier_just_deployed_is_in_progress(pool: PgPool) {
    let app = app(&pool);
    let (_, user) = common::user_of(&pool, "u@portal.example", ORG).await;
    // The dummy courier, as if its adapter had been deployed a minute ago.
    let made = common::track(&app, &user, "DUMMY-OK-1").await;
    let id = made.id();
    // The lookup is held (deploy verification, a worker starting): the shipment's last lookup
    // ended before this request was made (another user's), and the next is due soon.
    common::complete_all_jobs(&pool).await;
    sqlx::query(
        "UPDATE tracking_requests SET created_at = clock_timestamp() + interval '1 second'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE shipments SET next_poll_at = now() + interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(shown["stage"], "looking_up", "{shown:?}");
    assert_eq!(shown["in_progress"], true, "courier track keeps waiting");
    // Due much later, and the adapter has been there for long: nothing runs for it now.
    sqlx::query("UPDATE shipments SET next_poll_at = now() + interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE adapters SET created_at = now() - interval '1 day'")
        .execute(&pool)
        .await
        .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(shown["in_progress"], false, "{shown:?}");
    // The courier went live minutes ago and its worker is starting: in progress again.
    sqlx::query("UPDATE adapters SET created_at = now() - interval '2 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(shown["in_progress"], true, "{shown:?}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_merged_adapter_deployed_before_the_engine_heard_of_the_merge_is_being_installed(
    pool: PgPool,
) {
    let app = app(&pool);
    portal_courier(&pool).await;
    let (_, user) = common::user_of(&pool, "u@portal.example", ORG).await;
    let made = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": "demoportal", "tracking_number": "PORTAL-OK-3" })),
    )
    .await;
    let id = made.id();
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, attempts, finished_at, commit_sha)
         VALUES ($1, 'new_provider', 'demoportal', 'published', 1, now(), 'abc123')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(
        shown["in_progress"], false,
        "waiting for the owner's review"
    );
    // The automatic update deployed it: its adapter row is there, the merge not reported yet.
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, 'demoportal', 'scrape', 'adapter.demoportal.jobs' FROM providers
          WHERE code = 'demoportal'",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(shown["stage"], "looking_up");
    assert_eq!(shown["in_progress"], true, "{shown:?}");
}

// ----------------------------------------------------------------------------- provisional status

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_ai_proposal_no_admin_decided_is_shown_as_provisional_and_never_applied(pool: PgPool) {
    let app = app(&pool);
    let (_, user) = common::user_of(&pool, "u@portal.example", ORG).await;
    let made = common::track(&app, &user, "DUMMY-OK-1").await;
    let id = made.id();
    common::complete_all_jobs(&pool).await;
    common::add_event(&pool, "DUMMY-OK-1", "Handed to the rider", "UNKNOWN").await;
    let shown = request_view(&app, &user, &id).await;
    let message = shown["message"].as_str().unwrap();
    assert!(message.contains("(not yet classified)"), "{message}");
    assert!(shown["courier_says"].get("provisional_status").is_none());
    sqlx::query(
        "INSERT INTO status_mapping_proposals (id, provider_id, raw_status, normalized_status)
         SELECT $1, id, 'Handed to the rider', 'OUT_FOR_DELIVERY' FROM providers WHERE code = 'dummy'",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(
        shown["courier_says"]["provisional_status"],
        "OUT_FOR_DELIVERY"
    );
    let message = shown["message"].as_str().unwrap();
    assert!(
        message.contains("provisional: Dummy Courier says \"Handed to the rider\"")
            || message.contains("provisionally out for delivery"),
        "{message}"
    );
    let mapped: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_status_mappings WHERE raw_status = 'Handed to the rider'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        mapped, 0,
        "the admin decides; nothing is approved by itself"
    );
}

// ----------------------------------------------------------------------------- builds that get nowhere

/// One build of Demo Portal claimed and ended without a passing trial, `stalled` as the AI
/// service says; its wait before the next try is over.
async fn stalled_build(pool: &PgPool, internal: &Router, stalled: &str) -> Uuid {
    onboarding::open_build_tasks(pool).await.unwrap();
    let (task, token, _) = claim(internal).await;
    let ended = post(
        internal,
        task,
        &token,
        "result",
        Some(
            json!({ "status": "failed", "reason": "not finished after 80 steps",
                     "stalled": stalled }),
        ),
    )
    .await;
    assert!(ended.status.is_success(), "{:?}", ended.body);
    sqlx::query(
        "UPDATE repair_tasks SET created_at = created_at - interval '1 day',
                                 finished_at = finished_at - interval '1 day' WHERE id = $1",
    )
    .bind(task)
    .execute(pool)
    .await
    .unwrap();
    task
}

async fn builds(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE adapter_key = 'demoportal'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_builds_that_end_the_same_way_without_a_passing_trial_end_the_round(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    portal_courier(&pool).await;
    sqlx::query("UPDATE providers SET build_started_at = now() - interval '3 days' WHERE code = 'demoportal'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, user) = common::user_of(&pool, "u@portal.example", ORG).await;
    let made = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": "demoportal", "tracking_number": "PORTAL-OK-4" })),
    )
    .await;
    let id = made.id();
    let first = stalled_build(&pool, &internal, "lint").await;
    let stored: Option<String> =
        sqlx::query_scalar("SELECT stalled FROM repair_tasks WHERE id = $1")
            .bind(first)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("lint"));
    stalled_build(&pool, &internal, "lint").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(builds(&pool).await, 2, "no third build at once");
    let (status, failure, next_round): (String, String, bool) = sqlx::query_as(
        "SELECT status, build_failure, next_round_at > now() FROM providers WHERE code = 'demoportal'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(
        failure.starts_with(onboarding::STALLED_FAILURE),
        "{failure}"
    );
    assert!(next_round, "the next round starts by itself later");
    let shown = request_view(&app, &user, &id).await;
    assert_eq!(shown["stage"], "looking_up", "{shown:?}");
    assert_eq!(shown["in_progress"], false);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn builds_that_end_differently_or_say_nothing_keep_their_three_tries(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    portal_courier(&pool).await;
    sqlx::query("UPDATE providers SET build_started_at = now() - interval '3 days' WHERE code = 'demoportal'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, user) = common::user_of(&pool, "u@portal.example", ORG).await;
    call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": "demoportal", "tracking_number": "PORTAL-OK-5" })),
    )
    .await;
    stalled_build(&pool, &internal, "lint").await;
    stalled_build(&pool, &internal, "tests").await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(builds(&pool).await, 3, "it got somewhere else: a third try");
    let status: String =
        sqlx::query_scalar("SELECT status FROM providers WHERE code = 'demoportal'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "building");
    // A word the Engine does not know is not taken.
    let (task, token, _) = claim(&internal).await;
    post(
        &internal,
        task,
        &token,
        "result",
        Some(json!({ "status": "failed", "reason": "x", "stalled": "Robert'); DROP TABLE x" })),
    )
    .await;
    let stored: Option<String> =
        sqlx::query_scalar("SELECT stalled FROM repair_tasks WHERE id = $1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
}
