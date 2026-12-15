//! DAF v3 Phase 18 (spec 09 §15): the stored logins and the key that protects them. The master key
//! can be changed without losing anything; a replaced login is erased; one that cannot be read is
//! said so before a run starts; a task the AI built uses the login its organization stored; and
//! no secret is found anywhere it does not belong.

mod common;

use std::path::Path;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use common::{Reply, admin, call, get, org_admin, org_admin_of, organization, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{self, PgSecretStore, SecretStore},
        crypto::{MasterKey, Sealed},
        events::{Handled, Sender, handle_event},
        secrets::{self, Tally},
        tasks, worker_tokens,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const PASSWORD: &str = "PW-seeded-7f3a-must-not-be-anywhere";

fn old_key() -> MasterKey {
    MasterKey::from_hex(&"7c".repeat(32), 1).unwrap()
}

fn new_key() -> MasterKey {
    MasterKey::from_hex(&"1d".repeat(32), 2).unwrap()
}

fn both_keys() -> MasterKey {
    new_key().with_previous(&"7c".repeat(32)).unwrap()
}

fn state(pool: &PgPool, master: MasterKey) -> AppState {
    AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master))
}

async fn offer_tasks(pool: &PgPool) {
    let tasks_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks");
    tasks::register(pool, &tasks_dir).await.unwrap();
}

fn login() -> Value {
    json!({ "username": "shop", "password": PASSWORD })
}

async fn store_login(app: &Router, key: &str, code: &str, login: Value) -> Reply {
    let path = format!("/v1/providers/{code}/login");
    call(
        app,
        Method::PUT,
        &path,
        Some(key),
        Some(json!({ "login": login })),
    )
    .await
}

async fn start(app: &Router, key: &str, text: &str) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/tasks/demo-desk/runs",
        Some(key),
        Some(json!({ "request": "summary", "inputs": { "text": text } })),
    )
    .await
}

async fn job_of(pool: &PgPool, run: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT j.id FROM tracking_jobs j JOIN tracking_requests r ON r.shipment_id = j.shipment_id
          WHERE r.id = $1",
    )
    .bind(Uuid::parse_str(run).unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The newest message to a worker.
async fn message(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT payload FROM outbox_messages ORDER BY created_at DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn report(pool: &PgPool, job: Uuid, kind: &str, extra: Value) -> Handled {
    let mut payload = json!({
        "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "demo-test", "adapter_key": "demo_desk", "adapter_version": "1.0.0",
        "started_at": "2026-12-15T10:00:00.100Z", "finished_at": "2026-12-15T10:00:01Z",
    });
    for (name, value) in extra.as_object().unwrap() {
        payload[name] = value.clone();
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": kind, "schema_version": "1.0",
        "occurred_at": "2026-12-15T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-demo_desk@1.0.0", "payload": payload,
    });
    let policy = RetryPolicy {
        max_dead_letter_retries: 1,
    };
    handle_event(pool, body.to_string().as_bytes(), Sender::Engine, policy)
        .await
        .unwrap()
}

/// The site wants a sign-in: what the worker of a task without a stored login reports.
async fn asks_to_sign_in(pool: &PgPool, job: Uuid) -> Handled {
    let fields = json!([
        { "name": "email", "label": "The e-mail of Asha Rao", "secret": false },
        { "name": "password", "label": "Password", "secret": true },
    ]);
    report(
        pool,
        job,
        "job.intervention_required",
        json!({ "kind": "login", "prompt": "Sign in to the desk.", "session_ref": Uuid::now_v7(),
                "fields": fields }),
    )
    .await
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn number(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

fn totals(found: &[Tally]) -> (u64, u64, u64) {
    (
        found.iter().map(|t| t.stored).sum(),
        found.iter().map(|t| t.previous_key).sum(),
        found.iter().map(|t| t.unreadable).sum(),
    )
}

fn code(reply: &Reply) -> &str {
    reply.body["error"]["code"].as_str().unwrap_or("")
}

// ------------------------------------------------------------------------ the master key

/// One of each kind of encrypted value, sealed with the old key.
async fn one_of_each(pool: &PgPool) -> (Uuid, Uuid, Uuid, Uuid) {
    offer_tasks(pool).await;
    let login_id = credentials::set_credential(
        pool,
        &PgSecretStore::new(old_key()),
        "dummy",
        "t",
        login().as_object().unwrap(),
    )
    .await
    .unwrap();
    let organization = organization(pool, "Acme").await;
    let put = |sealed: Sealed| {
        (
            sealed.wrapped_key,
            sealed.key_nonce.to_vec(),
            sealed.ciphertext,
            sealed.nonce.to_vec(),
        )
    };
    let hook = put(old_key().seal(b"hook-secret", format!("webhook:{organization}").as_bytes()));
    sqlx::query(
        "INSERT INTO organization_webhooks (organization_id, url, wrapped_key, key_nonce, ciphertext,
                                            nonce, key_version)
         VALUES ($1, 'https://hooks.example.com/x', $2, $3, $4, $5, 1)",
    )
    .bind(organization)
    .bind(hook.0)
    .bind(hook.1)
    .bind(hook.2)
    .bind(hook.3)
    .execute(pool)
    .await
    .unwrap();
    let provider: Uuid = sqlx::query_scalar("SELECT id FROM providers WHERE code = 'dummy'")
        .fetch_one(pool)
        .await
        .unwrap();
    let rest = put(old_key().seal(
        b"?key=abc",
        format!("provider:{provider}:tracking_url_rest").as_bytes(),
    ));
    sqlx::query(
        "UPDATE providers SET tracking_url_rest_key = $2, tracking_url_rest_key_nonce = $3,
                tracking_url_rest = $4, tracking_url_rest_nonce = $5, tracking_url_rest_key_version = 1
          WHERE id = $1",
    )
    .bind(provider)
    .bind(rest.0)
    .bind(rest.1)
    .bind(rest.2)
    .bind(rest.3)
    .execute(pool)
    .await
    .unwrap();
    // An answer on its way to the worker.
    let (_, key) = user(pool, "a@example.com").await;
    let app = api::router(state(pool, old_key()));
    let run = start(&app, &key, "one").await;
    let job = job_of(pool, &run.id()).await;
    asks_to_sign_in(pool, job).await;
    let question: Uuid = sqlx::query_scalar("SELECT id FROM human_interventions")
        .fetch_one(pool)
        .await
        .unwrap();
    let answered = call(
        &app,
        Method::POST,
        &format!("/v1/interventions/{question}/response"),
        Some(&key),
        Some(json!({ "answer": { "email": "a@example.com", "password": PASSWORD } })),
    )
    .await;
    assert_eq!(answered.status, StatusCode::ACCEPTED, "{:?}", answered.body);
    (login_id, organization, provider, question)
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_master_key_is_changed_without_losing_anything(pool: PgPool) {
    let (login_id, organization, provider, question) = one_of_each(&pool).await;
    // A look changes nothing and says what still needs the old key.
    let found = secrets::check(&pool, Some(&both_keys())).await.unwrap();
    assert_eq!(totals(&found), (4, 4, 0), "{found:?}");
    let still_old = "SELECT count(*) FROM provider_credentials WHERE key_version = 1";
    assert_eq!(number(&pool, still_old).await, 1);

    assert_eq!(
        totals(&secrets::care(&pool, Some(&both_keys())).await.unwrap()),
        (4, 4, 0)
    );
    // The new key alone now reads all of it, each bound to its own record as before.
    assert_eq!(
        totals(&secrets::check(&pool, Some(&new_key())).await.unwrap()),
        (4, 0, 0)
    );
    let mut conn = pool.acquire().await.unwrap();
    let read = PgSecretStore::new(new_key())
        .get(&mut conn, login_id)
        .await
        .unwrap();
    assert_eq!(read.as_ref(), login().as_object());
    type Stored = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, i32);
    let open = |(wrapped_key, key_nonce, ciphertext, nonce, key_version): Stored, to: String| {
        let sealed = Sealed {
            key_version,
            wrapped_key,
            key_nonce: key_nonce.try_into().unwrap(),
            ciphertext,
            nonce: nonce.try_into().unwrap(),
        };
        String::from_utf8(new_key().open(&sealed, to.as_bytes()).unwrap()).unwrap()
    };
    let hook: Stored = sqlx::query_as(
        "SELECT wrapped_key, key_nonce, ciphertext, nonce, key_version FROM organization_webhooks",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open(hook, format!("webhook:{organization}")), "hook-secret");
    let rest: Stored = sqlx::query_as(
        "SELECT tracking_url_rest_key, tracking_url_rest_key_nonce, tracking_url_rest,
                tracking_url_rest_nonce, tracking_url_rest_key_version
           FROM providers WHERE id = $1",
    )
    .bind(provider)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        open(rest, format!("provider:{provider}:tracking_url_rest")),
        "?key=abc"
    );
    let answer: Stored = sqlx::query_as(
        "SELECT wrapped_key, key_nonce, ciphertext, nonce, key_version FROM human_interventions",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let job: Uuid = sqlx::query_scalar("SELECT job_id FROM human_interventions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(open(answer, format!("intervention:{question}:job:{job}")).contains(PASSWORD));
    // Nothing left to do, and nobody was alarmed.
    assert_eq!(
        totals(&secrets::care(&pool, Some(&both_keys())).await.unwrap()),
        (4, 0, 0)
    );
    assert_eq!(
        number(
            &pool,
            "SELECT count(*) FROM alerts WHERE details->>'reason' = 'secrets_unreadable'"
        )
        .await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_login_that_cannot_be_read_is_said_before_the_run_and_comes_back_with_its_key(
    pool: PgPool,
) {
    offer_tasks(&pool).await;
    exec(
        &pool,
        "UPDATE providers SET requires_credential = true, credential_mode = 'required',
                credential_kinds = '{username,password}' WHERE code = 'demo_desk'",
    )
    .await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let app = api::router(state(&pool, old_key()));
    assert!(
        store_login(&app, &boss, "demo_desk", login())
            .await
            .status
            .is_success()
    );
    assert_eq!(start(&app, &boss, "one").await.status, StatusCode::CREATED);

    // Another key was put in .env by hand: first as the next version, then under the same
    // number, then none at all.
    let same_number = MasterKey::from_hex(&"1d".repeat(32), 1).unwrap();
    for (wrong, text) in [
        (Some(new_key()), "two"),
        (Some(same_number), "three"),
        (None, "four"),
    ] {
        let found = secrets::care(&pool, wrong.as_ref()).await.unwrap();
        assert_eq!(totals(&found), (1, 0, 1));
        let named: Vec<&String> = found.iter().flat_map(|t| &t.unreadable_of).collect();
        assert_eq!(named.len(), 1);
        assert!(named[0].starts_with("demo_desk ("), "{named:?}");
        let refused = start(&app, &boss, text).await;
        assert_eq!(code(&refused), "login_unreadable", "{:?}", refused.body);
        let listed = get(&app, "/v1/logins", &boss).await.body;
        assert_eq!(listed["items"][0]["state"], "unreadable");
        // The right key is back: nothing was lost.
        secrets::care(&pool, Some(&old_key())).await.unwrap();
        let again = start(&app, &boss, text).await;
        assert!(again.status.is_success(), "{:?}", again.body);
    }
    // One alert a day, without a value.
    let alerts: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(a)::text FROM alerts a WHERE details->>'reason' = 'secrets_unreadable'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
}

// --------------------------------------------------------------------------- the logins

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_replaced_login_is_erased_and_the_audit_log_stays(pool: PgPool) {
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let app = api::router(state(&pool, old_key()));
    for _ in 0..2 {
        assert!(
            store_login(&app, &boss, "dummy", login())
                .await
                .status
                .is_success()
        );
    }
    let with_value = "SELECT count(*) FROM provider_credentials
                       WHERE num_nonnulls(wrapped_key, key_nonce, ciphertext, nonce) > 0";
    assert_eq!(
        number(&pool, "SELECT count(*) FROM provider_credentials").await,
        2
    );
    assert_eq!(number(&pool, with_value).await, 1);
    let gone = call(
        &app,
        Method::DELETE,
        "/v1/providers/dummy/login",
        Some(&boss),
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(number(&pool, with_value).await, 0);
    assert_eq!(
        number(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action LIKE 'credential.%'"
        )
        .await,
        3
    );
    // One in use always has its value: it cannot be emptied, nor brought back without it.
    for sql in [
        "UPDATE provider_credentials SET revoked_at = NULL",
        "INSERT INTO provider_credentials (id, provider_id, label, key_version)
         SELECT gen_random_uuid(), id, 'x', 1 FROM providers WHERE code = 'dummy'",
    ] {
        assert!(sqlx::query(sql).execute(&pool).await.is_err(), "{sql}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn logins_are_listed_to_their_admins_without_a_value(pool: PgPool) {
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, other) = org_admin_of(&pool, "other@example.com", "Another organization").await;
    let (_, person) = user(&pool, "a@example.com").await;
    let (_, owner) = admin(&pool, "owner@example.com").await;
    let app = api::router(state(&pool, old_key()));
    assert_eq!(
        get(&app, "/v1/logins", &owner).await.body,
        json!({ "items": [] })
    );
    for key in [&boss, &other, &owner] {
        assert!(
            store_login(&app, key, "dummy", login())
                .await
                .status
                .is_success()
        );
    }
    exec(
        &pool,
        "UPDATE provider_credentials SET refused_at = now() WHERE organization_id IS NULL",
    )
    .await;

    let mine = get(&app, "/v1/logins", &boss).await;
    let items = mine.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "only the organization's own: {items:?}");
    assert_eq!(items[0]["ref"], "secret://dummy/login");
    assert_eq!(items[0]["state"], "in_use");
    assert_eq!(items[0]["stored_by"], "boss@example.com");
    assert_eq!(items[0]["last_used_at"], Value::Null);
    let all = get(&app, "/v1/logins", &owner).await;
    let states: Vec<&str> = all.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["refused", "in_use", "in_use"], "{:?}", all.body);
    for shown in [&mine, &all] {
        assert!(!shown.body.to_string().contains(PASSWORD));
    }
    assert_eq!(
        get(&app, "/v1/logins", &person).await.status,
        StatusCode::FORBIDDEN
    );
}

// ------------------------------------------------------------------ a task the AI built

struct Desk {
    app: Router,
    internal: Router,
    key: String,
    boss: String,
    worker: String,
}

async fn desk(pool: &PgPool) -> Desk {
    offer_tasks(pool).await;
    let state = state(pool, old_key());
    let (_, key) = user(pool, "a@example.com").await;
    let (_, boss) = org_admin(pool, "boss@example.com").await;
    let worker = worker_tokens::issue(pool, "demo_desk", Some("t"))
        .await
        .unwrap()
        .unwrap();
    Desk {
        app: api::router(state.clone()),
        internal: api::internal::router(state),
        key,
        boss,
        worker,
    }
}

async fn resolve(desk: &Desk, reference: &Value, job: Uuid) -> Reply {
    call(
        &desk.internal,
        Method::POST,
        "/internal/v1/credentials/resolve",
        Some(&desk.worker),
        Some(json!({ "credential_ref": reference, "job_id": job, "attempt": 1 })),
    )
    .await
}

async fn refused(desk: &Desk, token: &str, job: Uuid, attempt: i32) -> Reply {
    call(
        &desk.internal,
        Method::POST,
        "/internal/v1/credentials/refused",
        Some(token),
        Some(json!({ "job_id": job, "attempt": attempt })),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_a_task_asked_for_can_be_stored_and_is_used_until_it_is_refused(pool: PgPool) {
    let desk = desk(&pool).await;
    let task = get(&desk.app, "/v1/tasks/demo-desk", &desk.key).await.body;
    assert_eq!(task["login_fields"], Value::Null);
    let first = start(&desk.app, &desk.key, "one").await;
    assert_eq!(
        message(&pool).await["payload"]["credential_ref"],
        Value::Null
    );
    assert_eq!(
        asks_to_sign_in(&pool, job_of(&pool, &first.id()).await).await,
        Handled::Processed
    );

    // The names only: the label was written for one person's run.
    let asked =
        json!([{ "name": "email", "secret": false }, { "name": "password", "secret": true }]);
    let task = get(&desk.app, "/v1/tasks/demo-desk", &desk.key).await.body;
    assert_eq!(task["login_fields"], asked);
    // The next start of the Engine keeps them.
    offer_tasks(&pool).await;
    let task = get(&desk.app, "/v1/tasks/demo-desk", &desk.key).await.body;
    assert_eq!(
        (&task["login_fields"], &task["needs_login"]),
        (&asked, &json!(false))
    );

    let login = json!({ "email": "shop@example.com", "password": PASSWORD });
    // One account of the platform would sign everybody in: it is not taken, and one stored
    // some other way is never used for a person's run.
    let (_, owner) = admin(&pool, "owner@example.com").await;
    let for_all = store_login(&desk.app, &owner, "demo_desk", login.clone()).await;
    assert_eq!(code(&for_all), "login_for_everybody_not_taken");
    let task_id: Uuid = sqlx::query_scalar("SELECT id FROM providers WHERE code = 'demo_desk'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    PgSecretStore::new(old_key())
        .put(
            &mut conn,
            Uuid::now_v7(),
            task_id,
            None,
            "x",
            login.as_object().unwrap(),
            false,
        )
        .await
        .unwrap();
    drop(conn);
    start(&desk.app, &desk.key, "everybody's").await;
    assert_eq!(
        message(&pool).await["payload"]["credential_ref"],
        Value::Null
    );
    exec(&pool, "DELETE FROM provider_credentials").await;

    assert!(
        store_login(&desk.app, &desk.boss, "demo_desk", login.clone())
            .await
            .status
            .is_success()
    );
    let second = start(&desk.app, &desk.key, "two").await;
    let reference = message(&pool).await["payload"]["credential_ref"].clone();
    assert!(reference.is_string());
    let job = job_of(&pool, &second.id()).await;
    let handed = resolve(&desk, &reference, job).await;
    assert_eq!(handed.body["secret"], login);
    let listed = get(&desk.app, "/v1/logins", &desk.boss).await.body;
    assert!(listed["items"][0]["last_used_at"].is_string(), "{listed}");

    // The site asked again: only that job's own worker may say so, for the attempt under way.
    let stranger = worker_tokens::issue(&pool, "dummy", Some("t"))
        .await
        .unwrap()
        .unwrap();
    for (token, attempt) in [(&stranger, 1), (&desk.worker, 2)] {
        let reply = refused(&desk, token, job, attempt).await;
        assert_eq!(reply.body, json!({ "marked": false }));
    }
    assert_eq!(
        refused(&desk, &desk.worker, job, 1).await.body,
        json!({ "marked": true })
    );
    assert_eq!(
        refused(&desk, &desk.worker, job, 1).await.body,
        json!({ "marked": false })
    );
    assert_eq!(
        resolve(&desk, &reference, job).await.status,
        StatusCode::FORBIDDEN
    );
    // The run itself goes on by asking its person, and so does the next one, without the login.
    assert_eq!(asks_to_sign_in(&pool, job).await, Handled::Processed);
    assert_eq!(
        start(&desk.app, &desk.key, "three").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        message(&pool).await["payload"]["credential_ref"],
        Value::Null
    );
    let listed = get(&desk.app, "/v1/logins", &desk.boss).await.body;
    assert_eq!(listed["items"][0]["state"], "refused");
    assert_eq!(
        number(
            &pool,
            "SELECT count(*) FROM alerts WHERE kind = 'login_refused'"
        )
        .await,
        1
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_couriers_lookup_cannot_be_reported_this_way(pool: PgPool) {
    let desk = desk(&pool).await;
    let id = credentials::set_credential(
        &pool,
        &PgSecretStore::new(old_key()),
        "dummy",
        "t",
        login().as_object().unwrap(),
    )
    .await
    .unwrap();
    common::track(&desk.app, &desk.key, "DUMMY-OK-1").await;
    let job: Uuid = sqlx::query_scalar("SELECT id FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE job_attempts SET credential_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let worker = worker_tokens::issue(&pool, "dummy", Some("t"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        refused(&desk, &worker, job, 1).await.body,
        json!({ "marked": false })
    );
}

// ----------------------------------------------------------------- nothing left behind

/// Every row of every table, as text.
async fn everything(pool: &PgPool) -> String {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT quote_ident(tablename) FROM pg_tables WHERE schemaname = 'public'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(tables.len() > 30, "{tables:?}");
    let mut all = String::new();
    for table in tables {
        let sql =
            format!("SELECT coalesce(string_agg(row_to_json(t)::text, ' '), '') FROM {table} t");
        let rows: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap();
        all.push_str(&rows);
    }
    all
}

/// Spec 08: secrets seeded into a run are looked for everywhere afterwards. A login is stored and
/// handed to a worker, refused, replaced and taken back, and a person types another one.
#[sqlx::test(migrator = "MIGRATOR")]
async fn no_secret_is_stored_readable_anywhere(pool: PgPool) {
    const TYPED: &str = "TYPED-by-a-person-91c2-nowhere";
    let desk = desk(&pool).await;
    let login = json!({ "email": "shop@example.com", "password": PASSWORD });
    store_login(&desk.app, &desk.boss, "demo_desk", login.clone()).await;
    let run = start(&desk.app, &desk.key, "one").await;
    let reference = message(&pool).await["payload"]["credential_ref"].clone();
    let job = job_of(&pool, &run.id()).await;
    assert_eq!(resolve(&desk, &reference, job).await.status, StatusCode::OK);
    refused(&desk, &desk.worker, job, 1).await;
    asks_to_sign_in(&pool, job).await;
    let question: Uuid = sqlx::query_scalar("SELECT id FROM human_interventions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let path = format!("/v1/interventions/{question}/response");
    let typed = json!({ "answer": { "email": "me@example.com", "password": TYPED } });
    let answered = call(&desk.app, Method::POST, &path, Some(&desk.key), Some(typed)).await;
    assert_eq!(answered.status, StatusCode::ACCEPTED, "{:?}", answered.body);
    store_login(&desk.app, &desk.boss, "demo_desk", login).await;
    call(
        &desk.app,
        Method::DELETE,
        "/v1/providers/demo_desk/login",
        Some(&desk.boss),
        None,
    )
    .await;

    let all = everything(&pool).await;
    assert!(
        all.contains("Sign in to the desk."),
        "the search sees what is stored"
    );
    for secret in [PASSWORD, TYPED] {
        // As text, and as the hexadecimal form a bytea column is shown in.
        assert!(!all.contains(secret));
        assert!(!all.contains(&hex::encode(secret)));
    }
}

/// A sign-in on two pages asks twice: both values can be stored.
#[sqlx::test(migrator = "MIGRATOR")]
async fn what_two_pages_of_a_sign_in_ask_is_remembered_together(pool: PgPool) {
    let desk = desk(&pool).await;
    let run = start(&desk.app, &desk.key, "one").await;
    let job = job_of(&pool, &run.id()).await;
    for page in ["username", "password", "username"] {
        // As after an answer: the job is at work again.
        exec(
            &pool,
            "UPDATE tracking_jobs SET status = 'PROCESSING', intervention_deadline_at = NULL, execution_deadline_at = now() + interval '1 hour'",
        )
        .await;
        let asked = report(
            &pool,
            job,
            "job.intervention_required",
            json!({ "kind": "login", "prompt": "Sign in.", "session_ref": Uuid::now_v7(),
                    "fields": [{ "name": page, "label": "x", "secret": page == "password" }] }),
        )
        .await;
        assert_eq!(asked, Handled::Processed);
    }
    let task = get(&desk.app, "/v1/tasks/demo-desk", &desk.key).await.body;
    let mut names: Vec<&str> = task["login_fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["password", "username"]);
}
