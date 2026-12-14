//! Bug fixes 6c: the Engine.

mod common;

use axum::http::Method;
use common::{app, call, get, org_admin, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{self, PgSecretStore, ResolveRequest, Resolved},
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        repairs::{self, Finish, Reported},
        worker_tokens,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

/// A NUL byte in any text the API takes is refused (Postgres cannot store it in text) with a
/// 4xx, never a 500.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_nul_byte_anywhere_is_refused_not_a_server_error(pool: PgPool) {
    let (_, key) = user(&pool, "someone@example.com").await;
    let (_, admin_key) = org_admin(&pool, "admin@example.com").await;
    let app = app_with_store(&pool);
    let created = track(&app, &key, "NUL-0001").await;
    assert_eq!(created.status, 201, "{:?}", created.body);
    let id = created.body["id"].as_str().unwrap().to_string();

    let mut failures = Vec::new();
    for path in [
        "/v1/providers?cursor=%00",
        "/v1/providers?limit=%00",
        "/v1/tracking-requests?cursor=%00",
        "/v1/tracking-requests?status=%00",
        "/v1/interventions?cursor=%00",
        &format!("/v1/tracking-requests/{id}/events?cursor=%00"),
        &format!("/v1/tracking-requests/{id}/jobs?cursor=%00"),
        "/v1/providers/du%00mmy/login",
        "/v1/tracking-requests/%00",
    ] {
        let reply = get(&app, path, &key).await;
        if reply.status.is_server_error() {
            failures.push(format!("GET {path}: {}", reply.status));
        }
    }
    let bodies = [
        (
            Method::POST,
            "/v1/tracking-requests".to_string(),
            json!({ "provider_code": "dummy", "tracking_number": "A\u{0}B" }),
        ),
        (
            Method::POST,
            "/v1/tracking-requests".to_string(),
            json!({ "provider_code": "du\u{0}mmy", "tracking_number": "AB12" }),
        ),
        (
            Method::POST,
            "/v1/tracking-requests".to_string(),
            json!({ "provider_code": "dummy", "tracking_number": "AB13", "reference": "r\u{0}" }),
        ),
        (
            Method::POST,
            "/v1/providers".to_string(),
            json!({ "name": "Nul\u{0} Courier", "tracking_url": "https://nul.example/track" }),
        ),
        (
            Method::POST,
            "/v1/providers".to_string(),
            json!({ "name": "Nul Courier", "tracking_url": "https://nul.example/t\u{0}rack" }),
        ),
        (
            Method::POST,
            "/v1/providers".to_string(),
            json!({ "name": "Nul Courier", "tracking_url": "https://nul.example/track", "notes": "a\u{0}b" }),
        ),
        (
            Method::POST,
            "/v1/providers".to_string(),
            json!({ "name": "Nul Courier", "tracking_url": "https://nul.example/track", "hosts": ["nul\u{0}.example"] }),
        ),
        (
            Method::POST,
            "/v1/providers".to_string(),
            json!({ "code": "n\u{0}l", "name": "Nul Courier", "tracking_url": "https://nul.example/track" }),
        ),
        (
            Method::PUT,
            "/v1/providers/dummy/login".to_string(),
            json!({ "label": "l\u{0}", "login": { "password": "pw" } }),
        ),
        (
            Method::PUT,
            "/v1/providers/dummy/login".to_string(),
            json!({ "login": { "pass\u{0}word": "pw" } }),
        ),
        (
            Method::PUT,
            "/v1/providers/dummy/login".to_string(),
            json!({ "login": { "password": "p\u{0}w" } }),
        ),
        (
            Method::POST,
            format!("/v1/interventions/{id}/response"),
            json!({ "response": "12\u{0}34" }),
        ),
    ];
    for (method, path, body) in bodies {
        for who in [&key, &admin_key] {
            let reply = call(&app, method.clone(), &path, Some(who), Some(body.clone())).await;
            if reply.status.is_server_error() {
                failures.push(format!(
                    "{method} {path} {body}: {} {:?}",
                    reply.status, reply.body
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

fn app_with_store(pool: &PgPool) -> axum::Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
}

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

async fn new_job(pool: &PgPool, key: &str, number: &str) -> Uuid {
    let reply = track(&app(pool), key, number).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

fn envelope(message_type: &str, payload: Value) -> Vec<u8> {
    json!({
        "message_id": Uuid::now_v7(), "type": message_type, "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

fn identity(job_id: Uuid, execution_id: Uuid) -> Value {
    json!({
        "job_id": job_id, "attempt": 1, "execution_id": execution_id, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z",
    })
}

fn result(job_id: Uuid, execution_id: Uuid, class: Option<&str>) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["raw_response"] = json!({ "content_type": "text/html", "body": "<p>page</p>" });
    match class {
        Some(class) => {
            payload["outcome"] = json!("FAILURE");
            payload["error"] = json!({ "class": class, "message": "login page says no",
                                       "retryable": false, "retry_after_ms": null });
        }
        None => {
            payload["outcome"] = json!("SUCCESS");
            payload["events"] = json!([{ "raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                                         "occurred_at": "2026-11-24T09:45:00Z" }]);
            payload["metrics"] = json!({ "duration_ms": 200 });
        }
    }
    envelope("job.result", payload)
}

fn challenge(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!("otp");
    payload["prompt"] = json!("Enter the code.");
    payload["session_ref"] = json!(Uuid::now_v7());
    envelope("job.intervention_required", payload)
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

// ------------------------------------------------------------------ item 12: execution logs

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_naming_another_jobs_execution_changes_nothing_of_it(pool: PgPool) {
    let (_, key) = user(&pool, "someone@example.com").await;
    let mine = new_job(&pool, &key, "EXEC-MINE-1").await;
    let other = new_job(&pool, &key, "EXEC-OTHER-1").await;
    let execution = Uuid::now_v7();
    assert!(matches!(
        handle(&pool, &envelope("job.started", identity(mine, execution))).await,
        Handled::Processed
    ));
    let before: Value = sqlx::query_scalar(
        "SELECT to_jsonb(l) - 'execution_id' FROM adapter_execution_logs l WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await
    .unwrap();

    for message in [
        envelope("job.started", identity(other, execution)),
        result(other, execution, Some("PARSE_ERROR")),
        result(other, execution, None),
        challenge(other, execution),
    ] {
        let handled = handle(&pool, &message).await;
        assert!(matches!(handled, Handled::Rejected(_)), "{handled:?}");
    }
    let after: Value = sqlx::query_scalar(
        "SELECT to_jsonb(l) - 'execution_id' FROM adapter_execution_logs l WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        before, after,
        "the other job's messages left this execution as it was"
    );
    let other_attempt: (String, Option<String>) = sqlx::query_as(
        "SELECT j.status::text, a.outcome::text FROM tracking_jobs j
           JOIN job_attempts a ON a.job_id = j.id AND a.attempt = 1 WHERE j.id = $1",
    )
    .bind(other)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        other_attempt,
        ("QUEUED".into(), None),
        "nothing of the rejected messages applied"
    );

    // The execution's own messages still work, and a second result of its own is ignored.
    let handled = handle(&pool, &result(mine, execution, None)).await;
    assert!(matches!(handled, Handled::Processed), "{handled:?}");
    let handled = handle(&pool, &result(mine, execution, Some("PARSE_ERROR"))).await;
    assert!(matches!(handled, Handled::Processed), "{handled:?}");
    let outcome: Option<String> = sqlx::query_scalar(
        "SELECT outcome::text FROM adapter_execution_logs WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(outcome.as_deref(), Some("SUCCESS"));
}

// -------------------------------------------------------------- item 11: which login refused

async fn store_login(pool: &PgPool, password: &str) -> Uuid {
    credentials::set_credential(
        pool,
        &store(),
        "dummy",
        password,
        json!({ "password": password }).as_object().unwrap(),
    )
    .await
    .unwrap()
}

async fn signs_in(pool: &PgPool, job_id: Uuid) -> Uuid {
    let token = worker_tokens::issue(pool, "dummy", Some("t"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(pool, &token)
        .await
        .unwrap()
        .unwrap();
    let reference: Uuid = sqlx::query_scalar(
        "SELECT c.id FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
          WHERE p.code = 'dummy' ORDER BY c.created_at LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let request = ResolveRequest {
        credential_ref: reference,
        job_id,
        attempt: 1,
    };
    match credentials::resolve(pool, &store(), &worker, request)
        .await
        .unwrap()
    {
        Resolved::Secret(_, handed_out) => handed_out,
        Resolved::Denied(reason) => panic!("denied: {reason}"),
    }
}

async fn refused(pool: &PgPool, credential: Uuid) -> bool {
    sqlx::query_scalar("SELECT refused_at IS NOT NULL FROM provider_credentials WHERE id = $1")
        .bind(credential)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn needs_login(pool: &PgPool) -> String {
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'dummy'")
        .execute(pool)
        .await
        .unwrap();
    user(pool, "someone@example.com").await.1
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_login_saved_in_a_transaction_begun_before_the_dispatch_is_not_marked_refused(
    pool: PgPool,
) {
    let key = needs_login(&pool).await;
    let old = store_login(&pool, "old").await;
    let job = new_job(&pool, &key, "RACE-1").await;
    assert_eq!(signs_in(&pool, job).await, old);
    // The new login's transaction began before the dispatch and ended after it: its
    // created_at (the transaction's start) is earlier than the dispatch.
    let new = store_login(&pool, "new").await;
    sqlx::query(
        "UPDATE provider_credentials SET created_at =
            (SELECT dispatched_at FROM job_attempts) - interval '1 second' WHERE id = $1",
    )
    .bind(new)
    .execute(&pool)
    .await
    .unwrap();
    handle(&pool, &result(job, Uuid::now_v7(), Some("AUTH_INVALID"))).await;
    assert!(!refused(&pool, new).await, "the new login was never tried");
    assert!(
        !refused(&pool, old).await,
        "the old one is replaced: nothing to mark"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_login_handed_out_first_for_the_attempt_is_the_one_marked(pool: PgPool) {
    let key = needs_login(&pool).await;
    let first = store_login(&pool, "first").await;
    let job = new_job(&pool, &key, "FIRST-1").await;
    // Handed out, then the login is replaced, and the worker asks again (to hide it).
    assert_eq!(signs_in(&pool, job).await, first);
    let second = store_login(&pool, "second").await;
    assert_eq!(signs_in(&pool, job).await, second);
    let recorded: Option<Uuid> =
        sqlx::query_scalar("SELECT credential_id FROM job_attempts WHERE job_id = $1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        recorded,
        Some(first),
        "the first one handed out stays recorded"
    );
    handle(&pool, &result(job, Uuid::now_v7(), Some("AUTH_INVALID"))).await;
    assert!(!refused(&pool, second).await);

    // A lookup with the second one, refused: that one is marked.
    let job = new_job(&pool, &key, "SECOND-1").await;
    assert_eq!(signs_in(&pool, job).await, second);
    handle(&pool, &result(job, Uuid::now_v7(), Some("AUTH_INVALID"))).await;
    assert!(refused(&pool, second).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refusal_from_a_lookup_that_was_handed_no_login_marks_nothing(pool: PgPool) {
    let key = needs_login(&pool).await;
    let login = store_login(&pool, "pw").await;
    let job = new_job(&pool, &key, "NOLOGIN-1").await;
    handle(&pool, &result(job, Uuid::now_v7(), Some("AUTH_INVALID"))).await;
    assert!(!refused(&pool, login).await);
}

// ----------------------------------------------------- item 13: a pull request never linked

async fn published(pool: &PgPool) -> Uuid {
    // An answer the adapter could not read: what a repair is made from.
    let (_, key) = user(pool, "reader@example.com").await;
    let job = new_job(pool, &key, "UNREADABLE-1").await;
    handle(pool, &result(job, Uuid::now_v7(), Some("SCHEMA_DRIFT"))).await;
    let task = repairs::request_repair(pool, "dummy").await.unwrap();
    let claimed = repairs::claim(pool).await.unwrap().expect("the task");
    assert_eq!(claimed.id, task);
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "a".repeat(40),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(pool, task, claimed.claim_token, &done)
            .await
            .unwrap()
    );
    task
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_pull_request_never_linked_ends_its_task_and_its_hold(pool: PgPool) {
    let task = published(&pool).await;
    let waiting = repairs::awaiting_review(&pool).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert!(waiting[0].3.is_some(), "with the time it was published");
    let mut conn = pool.acquire().await.unwrap();
    let held = db::providers::dispatch_target_by_code(&mut conn, "dummy")
        .await
        .unwrap()
        .unwrap();
    assert!(
        held.under_repair,
        "held while in review, however long (owner's choice)"
    );

    assert!(
        repairs::never_linked(&pool, task, &"b".repeat(40), "x")
            .await
            .unwrap()
            != Reported::Recorded,
        "only the task's own commit counts"
    );
    let reported = repairs::never_linked(&pool, task, &"a".repeat(40), "no pull request")
        .await
        .unwrap();
    assert!(reported == Reported::Recorded);
    let (status, reason): (String, String) =
        sqlx::query_as("SELECT status, failure_reason FROM repair_tasks WHERE id = $1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), reason.as_str()),
        ("failed", "no pull request")
    );
    let audited: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT reason FROM audit_log WHERE action = 'repair.not_merged' ORDER BY occurred_at, id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        audited,
        [
            Some("commit_mismatch".to_string()),
            Some("pull_request_not_found".to_string())
        ]
    );
    let free = db::providers::dispatch_target_by_code(&mut conn, "dummy")
        .await
        .unwrap()
        .unwrap();
    assert!(!free.under_repair, "the courier is no longer held");
}

// ------------------------------------------------------------- item 15: labels and listings

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_label_with_a_control_character_or_a_direction_mark_is_refused(pool: PgPool) {
    for label in [
        "\u{1b}]0;owned\u{7}",
        "a\u{9b}b",
        "x\u{202e}y",
        "line\nbreak",
        "",
    ] {
        let error = credentials::set_credential(
            &pool,
            &store(),
            "dummy",
            label,
            json!({ "password": "pw" }).as_object().unwrap(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, credentials::CredentialError::InvalidLabel(_)),
            "{label:?}: {error:?}"
        );
    }
    let id = credentials::set_credential(
        &pool,
        &store(),
        "dummy",
        "Ünïcödé login ✓",
        json!({ "password": "pw" }).as_object().unwrap(),
    )
    .await
    .unwrap();
    assert!(!id.is_nil());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_repair_service_reports_a_pull_request_never_linked(pool: PgPool) {
    const TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let task = published(&pool).await;

    let listed = get(&internal, "/internal/v1/repairs/awaiting-review", TOKEN).await;
    assert_eq!(listed.status, 200);
    let published_at = listed.body["items"][0]["published_at"].as_str().unwrap();
    assert!(
        courier_engine::timestamp::Timestamp::parse_rfc3339(published_at).is_ok(),
        "{published_at}"
    );

    let path = format!("/internal/v1/repairs/{task}/not-merged");
    let body = json!({ "reason": "no pull request on GitHub proposes this commit 3 days after its publication",
                       "commit_sha": "a".repeat(40), "unlinked": true });
    let reply = call(
        &internal,
        Method::POST,
        &path,
        Some(TOKEN),
        Some(body.clone()),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let audited: Option<String> =
        sqlx::query_scalar("SELECT reason FROM audit_log WHERE action = 'repair.not_merged'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited.as_deref(), Some("pull_request_not_found"));
    let again = call(&internal, Method::POST, &path, Some(TOKEN), Some(body)).await;
    assert_eq!(again.status, 404, "told twice: no such published task");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_api_refuses_a_label_the_listings_could_not_show(pool: PgPool) {
    let (_, admin_key) = org_admin(&pool, "admin@example.com").await;
    let app = app_with_store(&pool);
    let put = |label: String| {
        let app = app.clone();
        let key = admin_key.clone();
        async move {
            let body = json!({ "label": label, "login": { "password": "pw" } });
            call(
                &app,
                Method::PUT,
                "/v1/providers/dummy/login",
                Some(&key),
                Some(body),
            )
            .await
        }
    };
    for label in [
        "\u{1b}[2J".to_string(),
        "x\u{2067}y".into(),
        String::new(),
        "a".repeat(101),
    ] {
        let reply = put(label.clone()).await;
        assert_eq!(reply.status, 422, "{label:?}: {:?}", reply.body);
        assert_eq!(
            reply.body["error"]["details"]["field"], "label",
            "{:?}",
            reply.body
        );
    }
    // A hundred characters of any script, though more bytes.
    let reply = put("é".repeat(100)).await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
}
