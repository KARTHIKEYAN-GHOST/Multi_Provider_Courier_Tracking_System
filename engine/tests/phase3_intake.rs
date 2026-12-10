//! Phase 3: one intake. A user names a courier in any spelling and gives whatever the courier
//! gave them; keys pasted in the wrong place are refused, secrets are held until a platform
//! admin approves the site, and an organization's admin sees the organization's requests.

mod common;

use std::sync::{Arc, Mutex};

use axum::{Router, http::Method};
use common::{call, count, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::{self, Actor, PgSecretStore, ResolveRequest, Resolved, SecretStore},
        crypto::MasterKey,
        onboarding, repairs, worker_tokens,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

fn app(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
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

/// A live courier with an adapter, as one built long ago: no login needed, its site approved
/// by nobody recorded (`site_approved_by` NULL), so a requester's secrets stay held.
async fn live_courier(pool: &PgPool, code: &str, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, status, tracking_url, hosts)
         VALUES ($1, $2, $3, 'scrape', 'live', 'https://' || $2 || '.example/track',
                 ARRAY[$2 || '.example'])",
    )
    .bind(id)
    .bind(code)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         VALUES ($1, $2, $3, 'scrape', 'adapter.' || $3 || '.jobs')",
    )
    .bind(Uuid::now_v7())
    .bind(id)
    .bind(code)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn providers(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM providers")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn exists(pool: &PgPool, code: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM providers WHERE code = $1)")
        .bind(code)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Rows of these tables whose text holds `value` anywhere (every column, as text).
async fn rows_holding(pool: &PgPool, value: &str) -> Vec<String> {
    let mut found = Vec::new();
    for table in [
        "shipments",
        "tracking_requests",
        "providers",
        "audit_log",
        "repair_tasks",
        "provider_aliases",
        "provider_credentials",
        "outbox_messages",
        "alerts",
    ] {
        // The table names are this test's own constants.
        let sql = format!("SELECT count(*) FROM {table} t WHERE strpos(t::text, $1) > 0");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(value)
            .fetch_one(pool)
            .await
            .unwrap();
        if n > 0 {
            found.push(table.to_string());
        }
    }
    found
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Everything the Engine logs on this thread, at the most verbose level, while the guard lives.
/// The test runtime runs the whole test on one thread.
fn capture_logs() -> (Captured, tracing::subscriber::DefaultGuard) {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(captured.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (captured, guard)
}

// ----------------------------------------------------------------------------- matching names

#[sqlx::test(migrator = "MIGRATOR")]
async fn sky_king_in_any_spelling_finds_one_courier(pool: PgPool) {
    live_courier(&pool, "skyking", "Sky King").await;
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let before = providers(&pool).await;
    for (i, name) in ["SkyKing", "sky king", "SKY-KING", "Sky King Courier"]
        .iter()
        .enumerate()
    {
        let reply = track(
            &app,
            &key,
            json!({ "new_courier": true, "provider_name": name, "tracking_number": format!("SK{i}0001") }),
        )
        .await;
        assert_eq!(reply.status, 201, "{name}: {:?}", reply.body);
        assert_eq!(reply.body["provider_code"], "skyking", "{name}");
        assert_eq!(reply.body["provider_name"], "Sky King");
    }
    assert_eq!(providers(&pool).await, before);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_typo_answers_did_you_mean_and_starts_nothing(pool: PgPool) {
    live_courier(&pool, "skyking", "Sky King").await;
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let (before, tasks) = (providers(&pool).await, count(&pool, "repair_tasks").await);
    let reply = track(
        &app,
        &key,
        json!({ "provider_name": "SkyKimg", "tracking_number": "SK123456" }),
    )
    .await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "did_you_mean");
    assert_eq!(
        reply.body["error"]["details"]["candidates"],
        json!([{ "code": "skyking", "name": "Sky King", "status": "live" }])
    );
    assert_eq!(providers(&pool).await, before);
    assert_eq!(count(&pool, "repair_tasks").await, tasks);
    assert_eq!(count(&pool, "tracking_requests").await, 0);
    // The user says it is another courier: it is started.
    let reply = track(
        &app,
        &key,
        json!({ "provider_name": "SkyKimg", "tracking_number": "SK123456", "new_courier": true }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_code"], "skykimg");
    assert_eq!(providers(&pool).await, before + 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn did_you_mean_never_names_another_organizations_courier_being_built(pool: PgPool) {
    let (_, a_admin) = common::org_admin_of(&pool, "a@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "b@b.example.com", "Org B").await;
    let app = app(&pool);
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&a_admin),
        Some(json!({ "name": "Zephyrcargo" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let reply = track(
        &app,
        &b_user,
        json!({ "provider_name": "Zephyrcarg", "tracking_number": "ZC123456" }),
    )
    .await;
    // No suggestion: B is asked whether it is a new courier, and nothing names A's.
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "unknown_courier");
    assert!(
        !reply
            .body
            .to_string()
            .to_lowercase()
            .contains("zephyrcargo")
    );
    let reply = track(
        &app,
        &b_user,
        json!({ "provider_name": "Zephyrcarg", "tracking_number": "ZC123456", "new_courier": true }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let text = reply.body.to_string().to_lowercase();
    assert!(!text.contains("zephyrcargo"), "{text}");
    assert_eq!(
        text.matches("zephyr").count(),
        text.matches("zephyrcarg").count()
    );
    assert_eq!(reply.body["provider_code"], "zephyrcarg");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_couriers_code_has_no_numbered_suffix_that_counts_hidden_couriers(pool: PgPool) {
    // Review of Phase 4: `skyking2` (or `skyking3`) told B how many hidden couriers hold the
    // codes before it. A random suffix says no more than that the plain code is in use.
    let org_a = common::organization(&pool, "Org A").await;
    let (_, b_user) = common::user_of(&pool, "b@b.example.com", "Org B").await;
    sqlx::query(
        "INSERT INTO providers (id, code, name, status, added_by_organization)
         VALUES ($1, 'skyking', 'SkyKing Freight', 'building', $2)",
    )
    .bind(Uuid::now_v7())
    .bind(org_a)
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool);
    let reply = track(
        &app,
        &b_user,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let code = reply.body["provider_code"].as_str().unwrap();
    assert_ne!(code, "skyking2");
    let suffix = code.strip_prefix("skyking").expect(code);
    assert_eq!(suffix.len(), 4, "{code}");
    assert!(
        suffix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
        "{code}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_cyrillic_look_alike_is_never_matched_to_a_latin_courier(pool: PgPool) {
    live_courier(&pool, "skyking", "Sky King").await;
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let before = providers(&pool).await;
    let reply = track(
        &app,
        &key,
        json!({ "new_courier": true, "provider_name": "\u{0405}kyking", "tracking_number": "SK123456" }),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["details"]["field"], "provider_name");
    assert!(reply.body["error"].get("candidates").is_none());
    assert!(!exists(&pool, "kyking").await);
    assert_eq!(providers(&pool).await, before);
}

// ----------------------------------------------------------------------------- starting couriers

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_plain_user_starts_an_unknown_courier_by_name(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let reply = track(
        &app,
        &key,
        json!({ "new_courier": true, "provider_name": "Swift Parcel", "tracking_number": "SP123456789" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    // Phase 9: the user is told plainly; the backend step is not theirs to know.
    assert_eq!(reply.body["stage"], "looking_up");
    assert_eq!(
        reply.body["message"],
        "Looking up your parcel at Swift Parcel."
    );
    assert!(reply.body.get("detail_stage").is_none());
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM repair_tasks WHERE adapter_key = 'swiftparcel'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kinds, ["discover"]);
    let alias: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM provider_aliases WHERE normalized = 'swiftparcel'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(alias, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_plain_users_unknown_code_is_still_404(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let before = providers(&pool).await;
    let reply = track(
        &app,
        &key,
        json!({ "provider_code": "nosuchcourier", "provider_name": "No Such",
                "tracking_number": "NS123456" }),
    )
    .await;
    assert_eq!(reply.status, 404);
    assert_eq!(providers(&pool).await, before);
    assert_eq!(count(&pool, "repair_tasks").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn there_is_no_daily_limit_on_new_couriers(pool: PgPool) {
    let (_, user) = common::user(&pool, "u@example.com").await;
    let (_, org_admin) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    for name in [
        "Alder Post",
        "Birch Freight",
        "Cedar Mail",
        "Dogwood Ship",
        "Elm Transit",
        "Fir Couriers",
        "Ginkgo Lines",
    ] {
        let reply = track(
            &app,
            &user,
            json!({ "new_courier": true, "provider_name": name, "tracking_number": "NL123456" }),
        )
        .await;
        assert_eq!(reply.status, 201, "{name}: {:?}", reply.body);
    }
    for name in [
        "Hazel Post",
        "Ivy Freight",
        "Juniper Mail",
        "Kauri Ship",
        "Larch Transit",
        "Maple Lines",
        "Nutmeg Cargo",
    ] {
        let reply = call(
            &app,
            Method::POST,
            "/v1/providers",
            Some(&org_admin),
            Some(json!({ "name": name })),
        )
        .await;
        assert_eq!(reply.status, 202, "{name}: {:?}", reply.body);
    }
}

// ----------------------------------------------------------------------------- keys in plain fields

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_key_in_the_number_reference_or_name_is_refused_and_stored_nowhere(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let (logs, _guard) = capture_logs();
    let values = [
        "sk-live-0123456789abcdefKEY1",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJLRVkyIn0.c2lnbmF0dXJlS0VZMg",
        "0123456789abcdef0123456789abcdef0123abcd",
        "AKIAIOSFODNN7EXAMPLE",
        "Ab1Cd2Ef3Gh4Ij5Kl6Mn7Op8Qr9St0",
    ];
    for value in values {
        let bodies = [
            (
                "tracking_number",
                json!({ "provider_code": "dummy", "tracking_number": value }),
            ),
            (
                "reference",
                json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                        "reference": value }),
            ),
            (
                "provider_name",
                json!({ "new_courier": true, "provider_name": value, "tracking_number": "DUMMY-OK-1" }),
            ),
            (
                "extras.extra_tracking_numbers",
                json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                        "extras": { "extra_tracking_numbers": [value] } }),
            ),
        ];
        for (field, body) in bodies {
            let reply = track(&app, &key, body).await;
            assert_eq!(reply.status, 422, "{field}: {:?}", reply.body);
            assert_eq!(reply.body["error"]["details"]["field"], field);
            assert!(
                reply.body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("looks like a key"),
                "{:?}",
                reply.body
            );
            assert!(!reply.body.to_string().contains(value));
        }
        assert_eq!(rows_holding(&pool, value).await, Vec::<String>::new());
        assert!(!logs.text().contains(value), "{value} was logged");
    }
    assert_eq!(count(&pool, "tracking_requests").await, 0);
}

// ----------------------------------------------------------------------------- held secrets

#[sqlx::test(migrator = "MIGRATOR")]
async fn secrets_are_stored_encrypted_held_and_never_echoed(pool: PgPool) {
    live_courier(&pool, "skyking", "Sky King").await;
    let (_, key) = common::user_of(&pool, "u@acme.example.com", "Acme").await;
    let acme = common::organization(&pool, "Acme").await;
    let app = app(&pool);
    let (logs, _guard) = capture_logs();
    let secrets = [
        ("api_key", "VAL-api-key-77131"),
        ("token", "VAL-token-77132"),
        ("username", "VAL-username-77133"),
        ("password", "VAL-password-77134"),
        ("client_id", "VAL-client-id-77135"),
        ("client_secret", "VAL-client-secret-77136"),
        ("account_code", "VAL-account-77137"),
    ];
    let extras: serde_json::Map<String, Value> = secrets
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let reply = track(
        &app,
        &key,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456", "extras": extras }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["stage"], "looking_up");
    assert!(
        reply.body["message"]
            .as_str()
            .unwrap()
            .contains("Your login is kept encrypted"),
        "{:?}",
        reply.body
    );
    let mut held: Vec<String> = reply.body["secrets_held"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    held.sort();
    let mut names: Vec<String> = secrets.iter().map(|(k, _)| k.to_string()).collect();
    names.sort();
    assert_eq!(held, names);
    // The capture works: the request's own log line is there, without any value.
    assert!(logs.text().contains("tracking request accepted"));
    for (_, value) in secrets {
        assert!(!reply.body.to_string().contains(value));
        assert_eq!(rows_holding(&pool, value).await, Vec::<String>::new());
        assert!(!logs.text().contains(value), "{value} was logged");
    }
    let (origin, held_at, organization): (String, bool, Option<Uuid>) = sqlx::query_as(
        "SELECT origin, held_at IS NOT NULL, organization_id FROM provider_credentials",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (origin.as_str(), held_at, organization),
        ("requester", true, Some(acme))
    );
    let audit: Value =
        sqlx::query_scalar("SELECT details FROM audit_log WHERE action = 'credential.held'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audit["fields"].as_array().unwrap().len(), 7);
    // Read again, the request says the same and shows no value.
    let again = get(&app, &format!("/v1/tracking-requests/{}", reply.id()), &key).await;
    assert_eq!(again.body["stage"], "looking_up");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_wrong_type_in_extras_never_echoes_the_value(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    for (body, value) in [
        (
            json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                    "extras": { "api_key": 12345678912_u64 } }),
            "12345678912",
        ),
        (
            json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                    "extras": { "extra_tracking_numbers": "sk-live-SECRETVALUE1" } }),
            "SECRETVALUE1",
        ),
        (
            json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                    "reference": ["SECRETVALUE2"] }),
            "SECRETVALUE2",
        ),
        (
            json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                    "new_courier": "SECRETVALUE3" }),
            "SECRETVALUE3",
        ),
        (
            json!({ "provider_code": "dummy", "tracking_number": "DUMMY-OK-1",
                    "extras": { "pin": "SECRETVALUE4" } }),
            "SECRETVALUE4",
        ),
    ] {
        let reply = track(&app, &key, body).await;
        assert_eq!(reply.status, 422, "{:?}", reply.body);
        assert!(
            !reply.body.to_string().contains(value),
            "{value}: {:?}",
            reply.body
        );
    }
    assert_eq!(count(&pool, "tracking_requests").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_held_secret_is_never_used(pool: PgPool) {
    let provider = live_courier(&pool, "skyking", "Sky King").await;
    let (_, a_user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let org_a = common::organization(&pool, "Org A").await;
    let app = app(&pool);
    let reply = track(
        &app,
        &a_user,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456",
                "extras": { "api_key": "HELD-KEY-1" } }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let held: Uuid = sqlx::query_scalar("SELECT id FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();

    // The organization's lookups are its own, but made without the held key.
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        db::providers::scope_for(&mut conn, provider, Some(org_a))
            .await
            .unwrap(),
        format!("org:{org_a}")
    );
    let shipment: Uuid = sqlx::query_scalar("SELECT id FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    let target = db::providers::dispatch_target_by_code(&mut conn, "skyking")
        .await
        .unwrap()
        .unwrap();
    let target = db::providers::scoped(&mut conn, target, shipment)
        .await
        .unwrap();
    assert_eq!(target.credential_id, None);
    let refs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT payload -> 'payload' ->> 'credential_ref' FROM outbox_messages")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(refs.iter().all(Option::is_none), "{refs:?}");

    // A worker asking for it by its id gets nothing, for A's job and for B's.
    let reply = track(
        &app,
        &b_user,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let token = worker_tokens::issue(&pool, "skyking", Some("t"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(&pool, &token)
        .await
        .unwrap()
        .unwrap();
    let jobs: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 2);
    for job_id in jobs {
        let resolved = credentials::resolve(
            &pool,
            &store(),
            &worker,
            ResolveRequest {
                credential_ref: held,
                job_id,
                attempt: 1,
            },
        )
        .await
        .unwrap();
        assert!(matches!(resolved, Resolved::Denied(_)), "{resolved:?}");
    }
    assert!(store().get(&mut conn, held).await.unwrap().is_none());

    // A build never gets it either: a courier of A's being built, the held key its only one.
    sqlx::query(
        "INSERT INTO providers (id, code, name, status, tracking_url, hosts, added_by_organization)
         VALUES ($1, 'heldbuild', 'Held Build', 'building', 'https://heldbuild.example/',
                 ARRAY['heldbuild.example'], $2)",
    )
    .bind(Uuid::now_v7())
    .bind(org_a)
    .execute(&pool)
    .await
    .unwrap();
    let reply = track(
        &app,
        &a_user,
        json!({ "provider_code": "heldbuild", "tracking_number": "HB123456",
                "extras": { "password": "HELD-PASSWORD-2" } }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    onboarding::open_build_tasks(&pool).await.unwrap();
    let task = repairs::claim(&pool).await.unwrap().expect("a build task");
    assert_eq!(task.adapter_key, "heldbuild");
    assert_eq!(task.request["login"], json!(false));
    let login = credentials::login_for_repair(&pool, &store(), task.id, task.claim_token)
        .await
        .unwrap();
    assert!(login.is_none());
}

#[test]
fn every_credential_query_excludes_held_rows() {
    // Every SQL text naming provider_credentials must say what it does with held rows, so a
    // new reader cannot use a requester's secret before its site is approved by mistake.
    let allowed = ["INSERT INTO provider_credentials"];
    let mut missing = Vec::new();
    let mut files = vec![std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src"
    ))];
    let mut scanned = 0;
    while let Some(path) = files.pop() {
        if path.is_dir() {
            files.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            continue;
        }
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (at, _) in text.match_indices("provider_credentials") {
            let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
            let line = text[line_start..].trim_start();
            if line.starts_with("//") {
                continue;
            }
            // The SQL string around it: from the quote before to the quote after.
            let start = text[..at].rfind('"').unwrap_or(0);
            let end = text[at..].find('"').map_or(text.len(), |i| at + i);
            let sql = &text[start..end];
            scanned += 1;
            if !sql.contains("held_at") && !allowed.iter().any(|a| sql.contains(a)) {
                missing.push(format!("{}: {}", path.display(), sql.trim()));
            }
        }
    }
    assert!(scanned >= 16, "only {scanned} queries found");
    assert!(
        missing.is_empty(),
        "queries without held_at:\n{}",
        missing.join("\n\n")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn approval_releases_held_secrets_only_where_the_organization_has_no_login(pool: PgPool) {
    let (_, a_user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let org_a = common::organization(&pool, "Org A").await;
    let org_b = common::organization(&pool, "Org B").await;
    let app = app(&pool);
    for (key, number, secret) in [
        (&a_user, "NF123456", "A-HELD-KEY"),
        (&b_user, "NF654321", "B-HELD-KEY"),
    ] {
        let reply = track(
            &app,
            key,
            json!({ "new_courier": true, "provider_name": "Nimbus Freight", "tracking_number": number,
                    "extras": { "api_key": secret } }),
        )
        .await;
        assert_eq!(reply.status, 201, "{:?}", reply.body);
        assert_eq!(reply.body["provider_code"], "nimbusfreight");
    }
    // B joined A's courier instead of starting a second one.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM providers WHERE name = 'Nimbus Freight'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    // B's admin has stored a login of its own meanwhile.
    credentials::set_credential_for(
        &pool,
        &store(),
        "nimbusfreight",
        "login",
        json!({ "api_key": "B-ADMIN-KEY" }).as_object().unwrap(),
        Some(org_b),
        Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE providers SET discovery = 'waiting', discovered_url = 'https://nimbus.example/'
          WHERE code = 'nimbusfreight'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let listed = get(&app, "/v1/discoveries", &admin).await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body["items"][0]["held_secrets"], true);
    assert_eq!(listed.body["items"][0]["confirm_needed"], true);
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers/nimbusfreight/discovery/approve",
        Some(&admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT organization_id, origin, held_at IS NOT NULL FROM provider_credentials
          WHERE revoked_at IS NULL ORDER BY organization_id = $1 DESC, origin",
    )
    .bind(org_a)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (org_a, "requester".into(), false),
            (org_b, "admin".into(), false),
            (org_b, "requester".into(), true),
        ]
    );
    let site: String =
        sqlx::query_scalar("SELECT site_approved_by FROM providers WHERE code = 'nimbusfreight'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(site, "admin");
    // Only a platform admin lists or confirms.
    assert_eq!(get(&app, "/v1/discoveries", &a_user).await.status, 403);
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/v1/providers/nimbusfreight/discovery/confirm",
            Some(&a_user),
            None
        )
        .await
        .status,
        403
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn confirming_an_adders_site_releases_held_secrets(pool: PgPool) {
    let (_, a_admin) = common::org_admin_of(&pool, "a@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let app = app(&pool);
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&a_admin),
        Some(json!({ "name": "Owl Post", "tracking_url": "https://owlpost.example/track" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    // Its adapter arrived: it is live.
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.owlpost.jobs' FROM providers WHERE code = 'owlpost'",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let reply = track(
        &app,
        &b_user,
        json!({ "new_courier": true, "provider_name": "Owl Post", "tracking_number": "OP123456",
                "extras": { "token": "B-TOKEN" } }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    // An organization admin's address is only that organization's word: B's token waits.
    let held: bool = sqlx::query_scalar("SELECT held_at IS NOT NULL FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(held);
    let listed = get(&app, "/v1/discoveries", &admin).await;
    assert_eq!(listed.body["items"][0]["code"], "owlpost");
    assert_eq!(listed.body["items"][0]["site_approved_by"], "adder");
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers/owlpost/discovery/confirm",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["held_secrets_released"], 1);
    let held: bool = sqlx::query_scalar("SELECT held_at IS NOT NULL FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!held);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_key_for_an_auto_approved_courier_that_needs_a_login_waits_for_confirm_site(
    pool: PgPool,
) {
    // Review of Phase 4: the courier went live from Wikidata (site 'auto') and needs a login
    // that org B does not have. B's user gives the key the courier gave them. The request
    // used to fail and roll the held key back, so no admin ever saw the courier.
    let provider = live_courier(&pool, "skyking", "Sky King").await;
    sqlx::query(
        "UPDATE providers SET requires_credential = true, site_approved_by = 'auto' WHERE id = $1",
    )
    .bind(provider)
    .execute(&pool)
    .await
    .unwrap();
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let (_, c_user) = common::user_of(&pool, "u@c.example.com", "Org C").await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let app = app(&pool);
    let reply = track(
        &app,
        &b_user,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456",
                "extras": { "api_key": "B-KEY-0001" } }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["stage"], "looking_up");
    // Held, never released to a site that was neither proven nor secret-safe, and no lookup
    // started with it.
    let held: bool = sqlx::query_scalar("SELECT held_at IS NOT NULL FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(held);
    assert_eq!(count(&pool, "tracking_jobs").await, 0);
    let listed = get(&app, "/v1/discoveries", &admin).await;
    assert_eq!(
        listed.body["items"][0]["code"], "skyking",
        "{:?}",
        listed.body
    );
    assert_eq!(listed.body["items"][0]["confirm_needed"], true);

    // Another organization without a key or login is still refused: nothing of B's is used.
    let reply = track(
        &app,
        &c_user,
        json!({ "new_courier": true, "provider_name": "Sky King", "tracking_number": "SK123456" }),
    )
    .await;
    assert!(
        reply.status == 409 || reply.status == 503,
        "{:?}",
        reply.body
    );

    // The platform admin confirms the site: the key is released and the lookup starts.
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers/skyking/discovery/confirm",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["held_secrets_released"], 1);
    sqlx::query("UPDATE shipments SET next_poll_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    courier_engine::services::polling::poll_due(&pool, 10)
        .await
        .unwrap();
    let refs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT payload -> 'payload' ->> 'credential_ref' FROM outbox_messages")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(count(&pool, "tracking_jobs").await, 1);
    assert!(refs.iter().any(Option::is_some), "{refs:?}");
}

// ----------------------------------------------------------------------------- links

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_link_keeps_only_scheme_and_host_in_plain(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    for (name, link, plain) in [
        (
            "Quokka Post",
            "https://quokkapost.example/track?token=abcSECRET42#f",
            Some("https://quokkapost.example/"),
        ),
        // A short share token in the path (review of Phase 4).
        (
            "Vole Post",
            "https://track.volepost.example/s/7fSECRET46",
            Some("https://track.volepost.example/"),
        ),
        ("Rhea Post", "https://u:pSECRET43@x.example/", None),
        // A link whose domain does not carry the name is dropped by the checks (Phase 9).
        (
            "Sable Post",
            "https://x.example/sk-live1234567890abcdefSECRET44/",
            None,
        ),
        ("Tern Post", "http://127.0.0.1/SECRET45", None),
    ] {
        let reply = track(
            &app,
            &key,
            json!({ "new_courier": true, "provider_name": name, "tracking_number": "LK123456",
                    "extras": { "link": link } }),
        )
        .await;
        assert_eq!(reply.status, 201, "{name}: {:?}", reply.body);
        assert_eq!(reply.body["secrets_held"], json!(["link_full"]), "{name}");
        let code = reply.body["provider_code"].as_str().unwrap().to_string();
        let (discovery, found): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT discovery, discovered_url FROM providers WHERE code = $1")
                .bind(&code)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(found.as_deref(), plain, "{name}");
        // A link is only a hint (review of Phase 9): the site is searched for by the name.
        assert_eq!(discovery.as_deref(), Some("searching"), "{name}");
    }
    for secret in ["SECRET42", "SECRET43", "SECRET44", "SECRET45", "SECRET46"] {
        assert_eq!(
            rows_holding(&pool, secret).await,
            Vec::<String>::new(),
            "{secret}"
        );
    }
}

/// Phase 9 (review): a requester's link is only a hint for the search, never the site by
/// itself; nobody is asked, no domain_waiting alert is raised, and the link itself stays held.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_requesters_link_is_kept_as_a_hint_and_the_site_is_searched_for(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(
        &app,
        &key,
        json!({ "new_courier": true, "provider_name": "Umber Express", "tracking_number": "UE123456",
                "extras": { "link": "https://track.umber.example/parcels" } }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["stage"], "looking_up");
    // A path is kept as a secret (review of Phase 4): only the site is readable.
    assert_eq!(reply.body["secrets_held"], json!(["link_full"]));
    let (discovery, found, approved, evidence): (
        Option<String>,
        Option<String>,
        Option<String>,
        Value,
    ) = sqlx::query_as(
        "SELECT discovery, discovered_url, site_approved_by, discovery_evidence FROM providers
          WHERE code = 'umberexpress'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!(found.as_deref(), Some("https://track.umber.example/"));
    assert_eq!(approved, None);
    assert_eq!(evidence["source"], "requester");
    assert_eq!(evidence["hint"], "track.umber.example");
    onboarding::open_build_tasks(&pool).await.unwrap();
    let build: String =
        sqlx::query_scalar("SELECT kind FROM repair_tasks WHERE adapter_key = 'umberexpress'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(build, "discover");
    let held: bool = sqlx::query_scalar(
        "SELECT c.held_at IS NOT NULL FROM provider_credentials c
           JOIN providers p ON p.id = c.provider_id WHERE p.code = 'umberexpress'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(held);
    let alerts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM alerts WHERE kind = 'domain_waiting'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(alerts, 0);
}

// ----------------------------------------------------------------------------- shared shipments

#[sqlx::test(migrator = "MIGRATOR")]
async fn two_organizations_on_one_public_shipment_storing_a_login_moves_only_the_owners_request(
    pool: PgPool,
) {
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let (_, a_admin) = common::org_admin_of(&pool, "a@a.example.com", "Org A").await;
    let (_, a_user) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let org_a = common::organization(&pool, "Org A").await;
    let app = app(&pool);
    let added = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": "Orbit Courier", "tracking_url": "https://orbit.example/track" })),
    )
    .await;
    assert_eq!(added.status, 202, "{:?}", added.body);
    let code = added.body["code"].as_str().unwrap().to_string();
    let mut requests = Vec::new();
    for key in [&a_user, &b_user] {
        let reply = track(
            &app,
            key,
            json!({ "provider_code": code, "tracking_number": "OR123456" }),
        )
        .await;
        assert_eq!(reply.status, 201, "{:?}", reply.body);
        requests.push(Uuid::parse_str(&reply.id()).unwrap());
    }
    let public: Uuid = sqlx::query_scalar("SELECT id FROM shipments WHERE access_scope = 'public'")
        .fetch_one(&pool)
        .await
        .unwrap();
    // An organization shipment of the number exists already (nobody on it): it is reused.
    let own = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shipments (id, provider_id, tracking_number, access_scope)
         SELECT $1, provider_id, tracking_number, $2 FROM shipments WHERE id = $3",
    )
    .bind(own)
    .bind(format!("org:{org_a}"))
    .bind(public)
    .execute(&pool)
    .await
    .unwrap();
    let reply = call(
        &app,
        Method::PUT,
        &format!("/v1/providers/{code}/login"),
        Some(&a_admin),
        Some(json!({ "login": { "api_key": "A-LOGIN" } })),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let shipment_of = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT shipment_id FROM tracking_requests WHERE id = $1 AND status = 'active'",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(shipment_of(requests[0]).await, own);
    assert_eq!(shipment_of(requests[1]).await, public);
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments WHERE id = $1")
        .bind(public)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, "public");
}

// ----------------------------------------------------------------------------- organization view

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_org_admin_lists_every_request_of_the_organization_and_nobody_elses(pool: PgPool) {
    let (_, a_admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let (_, a_one) = common::user_of(&pool, "one@a.example.com", "Org A").await;
    let (_, a_two) = common::user_of(&pool, "two@a.example.com", "Org A").await;
    let (_, b_user) = common::user_of(&pool, "u@b.example.com", "Org B").await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let app = app(&pool);
    for (key, number) in [
        (&a_admin, "DUMMY-OK-1"),
        (&a_one, "DUMMY-OK-2"),
        (&a_two, "DUMMY-OK-3"),
        (&b_user, "DUMMY-OK-4"),
    ] {
        assert_eq!(common::track(&app, key, number).await.status, 201);
    }
    let reply = get(&app, "/v1/tracking-requests?scope=organization", &a_admin).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let mut seen: Vec<(String, String)> = reply.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["tracking_number"].as_str().unwrap().to_string(),
                i["requested_by"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("DUMMY-OK-1".into(), "admin@a.example.com".into()),
            ("DUMMY-OK-2".into(), "one@a.example.com".into()),
            ("DUMMY-OK-3".into(), "two@a.example.com".into()),
        ]
    );
    // Its own list is still its own, without requested_by.
    let mine = get(&app, "/v1/tracking-requests", &a_admin).await;
    assert_eq!(mine.body["items"].as_array().unwrap().len(), 1);
    assert!(mine.body["items"][0].get("requested_by").is_none());
    let plain = get(&app, "/v1/tracking-requests?scope=organization", &a_one).await;
    assert_eq!(plain.status, 403);
    assert_eq!(plain.body["error"]["code"], "organization_admins_only");
    let platform = get(&app, "/v1/tracking-requests?scope=organization", &admin).await;
    assert_eq!(platform.status, 422);
    let odd = get(&app, "/v1/tracking-requests?scope=everyone", &a_admin).await;
    assert_eq!(odd.status, 422);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_org_admin_reads_and_cancels_a_members_request_but_cannot_refresh_it(pool: PgPool) {
    let (_, a_admin) = common::org_admin_of(&pool, "admin@a.example.com", "Org A").await;
    let (_, a_user) = common::user_of(&pool, "one@a.example.com", "Org A").await;
    let (_, b_admin) = common::org_admin_of(&pool, "admin@b.example.com", "Org B").await;
    let app = app(&pool);
    let id = common::track(&app, &a_user, "DUMMY-OK-1").await.id();
    for path in ["", "/events", "/jobs"] {
        let reply = get(&app, &format!("/v1/tracking-requests/{id}{path}"), &a_admin).await;
        assert_eq!(reply.status, 200, "{path}: {:?}", reply.body);
        // Another organization's admin: as unknown as any id.
        let other = get(&app, &format!("/v1/tracking-requests/{id}{path}"), &b_admin).await;
        assert_eq!(other.status, 404, "{path}");
    }
    let one = get(&app, &format!("/v1/tracking-requests/{id}"), &a_admin).await;
    assert_eq!(one.body["requested_by"], "one@a.example.com");
    // Another organization's admin cannot cancel it (Phase 9, A23).
    let other = call(
        &app,
        Method::DELETE,
        &format!("/v1/tracking-requests/{id}"),
        Some(&b_admin),
        None,
    )
    .await;
    assert_eq!(other.status, 404);
    let refresh = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(&a_admin),
        None,
    )
    .await;
    assert_eq!(refresh.status, 404);
    assert_eq!(count(&pool, "active_requests").await, 1);
    // Their own organization's admin may (Phase 9, A23: a colleague left or is away).
    let cancel = call(
        &app,
        Method::DELETE,
        &format!("/v1/tracking-requests/{id}"),
        Some(&a_admin),
        None,
    )
    .await;
    assert_eq!(cancel.status, 204);
    assert_eq!(count(&pool, "active_requests").await, 0);
}

/// Phase 7: numbers hold spaces and symbols now, and the key check still runs first on what
/// was typed: a real number with spaces passes, a key or token is still refused.
#[sqlx::test(migrator = "MIGRATOR")]
async fn numbers_with_symbols_pass_and_keys_are_still_refused(pool: PgPool) {
    let (_, key) = common::user(&pool, "a@example.com").await;
    let app = app(&pool);
    for number in [
        "1Z999AA10123456784",
        "IND-67101 (LR)",
        "AB 12/34#56",
        "Consignment No. 1234567890",
    ] {
        let reply = track(
            &app,
            &key,
            json!({ "provider_code": "dummy", "tracking_number": number }),
        )
        .await;
        assert_eq!(reply.status, 201, "{number}: {:?}", reply.body);
    }
    for value in [
        "sk-live-0123456789abcdefKEY1",
        "ghp_0123456789abcdefghijABCDEFGHIJ012345",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJLRVkyIn0.c2lnbmF0dXJlS0VZMg",
        "0123456789abcdef0123456789abcdef",
        "0f8fad5b-d9cb-469f-a165-70867728950e",
        "Bearer abcdef0123456789",
        "token Ab1Cd2Ef3Gh4Ij5Kl6Mn7Op8Qr9St0",
    ] {
        let reply = track(
            &app,
            &key,
            json!({ "provider_code": "dummy", "tracking_number": value }),
        )
        .await;
        assert_eq!(reply.status, 422, "{value}");
        assert!(
            reply.body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("looks like a key"),
            "{value}"
        );
        assert!(!reply.body.to_string().contains(value));
        assert_eq!(rows_holding(&pool, value).await, Vec::<String>::new());
    }
}

// ----------------------------------------------------------------------------- 2026-12-09

/// A name nobody knows starts nothing until the user says it is a new courier: "Dumy Couer"
/// once started a courier of its own beside Dummy Courier.
#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unknown_name_is_asked_about_before_a_courier_is_started(pool: PgPool) {
    let (_, key) = common::user(&pool, "u@example.com").await;
    let app = app(&pool);
    let (before, tasks) = (providers(&pool).await, count(&pool, "repair_tasks").await);
    for (path, body) in [
        (
            "/v1/tracking-requests",
            json!({ "provider_name": "Quillon Freight", "tracking_number": "QF123456" }),
        ),
        (
            "/v1/couriers/find",
            json!({ "provider_name": "Quillon Freight" }),
        ),
    ] {
        let reply = call(&app, Method::POST, path, Some(&key), Some(body)).await;
        assert_eq!(reply.status, 409, "{path}: {:?}", reply.body);
        assert_eq!(reply.body["error"]["code"], "unknown_courier");
        assert_eq!(reply.body["error"]["details"]["name"], "Quillon Freight");
        assert!(
            reply.body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with(
                    "No courier named Quillon Freight is known yet. Add it as a new courier?"
                )
        );
    }
    assert_eq!(providers(&pool).await, before);
    assert_eq!(count(&pool, "repair_tasks").await, tasks);
    assert_eq!(count(&pool, "tracking_requests").await, 0);
    let reply = track(
        &app,
        &key,
        json!({ "provider_name": "Quillon Freight", "tracking_number": "QF123456",
                "new_courier": true }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(providers(&pool).await, before + 1);
    // Known now: no question any more.
    let again = track(
        &app,
        &key,
        json!({ "provider_name": "quillon freight", "tracking_number": "QF654321" }),
    )
    .await;
    assert_eq!(again.status, 201, "{:?}", again.body);
    assert_eq!(again.body["provider_code"], "quillonfreight");
}

/// "Dumy Couer" suggests the live "Bright"-style courier by its words; the pick is remembered
/// for the picker's organization only, and the legal form is no part of a name.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_misspelt_name_suggests_by_words_and_the_pick_is_remembered_for_the_organization(
    pool: PgPool,
) {
    live_courier(&pool, "brightcourier", "Bright Courier").await;
    live_courier(&pool, "northsuperfast", "North Superfast Service Limited").await;
    let (_, mine) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let (_, colleague) = common::user_of(&pool, "c@a.example.com", "Org A").await;
    let (_, stranger) = common::user_of(&pool, "s@b.example.com", "Org B").await;
    let app = app(&pool);
    let typo = json!({ "provider_name": "Brigt Couer", "tracking_number": "BC123456" });
    let reply = track(&app, &mine, typo.clone()).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "did_you_mean");
    assert_eq!(
        reply.body["error"]["details"]["candidates"],
        json!([{ "code": "brightcourier", "name": "Bright Courier", "status": "live" }])
    );
    // Picked: sent with the code and the typed name.
    let picked = track(
        &app,
        &mine,
        json!({ "provider_code": "brightcourier", "provider_name": "Brigt Couer",
                "tracking_number": "BC123456" }),
    )
    .await;
    assert_eq!(picked.status, 201, "{:?}", picked.body);
    // The colleague's same spelling finds it at once; another organization is still asked.
    let reply = track(&app, &colleague, typo.clone()).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_code"], "brightcourier");
    let reply = track(&app, &stranger, typo).await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "did_you_mean");
    // A pick the name never offered is not remembered (no tying any name to any courier).
    let forced = track(
        &app,
        &mine,
        json!({ "provider_code": "brightcourier", "provider_name": "North Superfast",
                "tracking_number": "BC777777" }),
    )
    .await;
    assert_eq!(forced.status, 201, "{:?}", forced.body);
    let choices: Vec<String> =
        sqlx::query_scalar("SELECT normalized FROM provider_name_choices ORDER BY normalized")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(choices, ["brigtcouer"]);
    // The legal form is no part of the name.
    let reply = track(
        &app,
        &stranger,
        json!({ "provider_name": "North Superfast Service", "tracking_number": "NS123456" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_code"], "northsuperfast");
}

/// Couriers that failed, have no online tracking, or that somebody else started and are not
/// live are never offered on a near match (2026-12-09: a platform admin's typo courier was
/// offered to every organization, first in the list).
#[sqlx::test(migrator = "MIGRATOR")]
async fn junk_couriers_and_another_partys_unfinished_ones_are_never_suggested(pool: PgPool) {
    live_courier(&pool, "brightcourier", "Bright Courier").await;
    for (code, name, status) in [
        ("brigtcouer", "Brigt Couer", "no_online_tracking"),
        ("brightcourierx", "Bright Couriers", "failed"),
        ("brightcouriers", "Brite Courier", "building"),
    ] {
        // Started by a platform admin: no organization.
        sqlx::query(
            "INSERT INTO providers (id, code, name, status, added_by_organization,
                                    no_tracking_reason, no_tracking_since)
             VALUES ($1, $2, $3, $4, NULL,
                     CASE WHEN $4 = 'no_online_tracking' THEN 'test' END,
                     CASE WHEN $4 = 'no_online_tracking' THEN now() END)",
        )
        .bind(Uuid::now_v7())
        .bind(code)
        .bind(name)
        .bind(status)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (_, key) = common::user_of(&pool, "u@a.example.com", "Org A").await;
    let app = app(&pool);
    let reply = track(
        &app,
        &key,
        json!({ "provider_name": "Brigt Courer", "tracking_number": "BC123456" }),
    )
    .await;
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(
        reply.body["error"]["details"]["candidates"],
        json!([{ "code": "brightcourier", "name": "Bright Courier", "status": "live" }])
    );
    // The exact name still finds the one without online tracking (its users are told so).
    let reply = track(
        &app,
        &key,
        json!({ "provider_name": "Brigt Couer", "tracking_number": "BC123456" }),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["provider_code"], "brigtcouer");
}
