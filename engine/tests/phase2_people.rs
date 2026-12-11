//! Review_1 part 2: people in the loop — challenges an organization answers itself, logins and
//! sessions answered in JSON, the AI build asking a person, and webhooks.

mod common;

use std::sync::Mutex;

use axum::{Router, http::Method};
use common::{admin, call, call_with_claim, get, org_admin, org_admin_of, track, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{Actor, PgSecretStore, set_credential_for},
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        interventions::{self, Answer, ResponseRequest, ResponseResolved},
        webhooks::{self, DeliverySettings, Outgoing, PlatformWebhook},
        worker_tokens,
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
const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
const ORG: &str = "Test organization";

fn master() -> MasterKey {
    MasterKey::from_hex(&"5a".repeat(32), 1).unwrap()
}

fn state(pool: &PgPool) -> AppState {
    AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master()))
}

fn app(pool: &PgPool) -> Router {
    api::router(state(pool))
}

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    api::internal::router(
        AppState::new(pool.clone(), config).with_secrets(PgSecretStore::new(master())),
    )
}

/// The organization's own login for the dummy courier: its lookups use it, and their
/// challenges are the organization's.
async fn org_login(pool: &PgPool) -> Uuid {
    let organization = common::organization(pool, ORG).await;
    let fields = json!({ "password": "org-password" })
        .as_object()
        .unwrap()
        .clone();
    set_credential_for(
        pool,
        &PgSecretStore::new(master()),
        "dummy",
        "org login",
        &fields,
        Some(organization),
        Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    organization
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

fn login_fields() -> Value {
    json!([
        {"name": "username", "label": "User name", "secret": false},
        {"name": "password", "label": "Password"},
        {"name": "otp", "label": "One-time code", "optional": true, "max_length": 8},
    ])
}

/// A challenge payload: an otp by default; `extra` replaces or removes (null) keys.
fn challenge(job_id: Uuid, execution_id: Uuid, extra: Value) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!("otp");
    payload["prompt"] = json!("Enter the code.");
    payload["session_ref"] = json!(Uuid::now_v7());
    payload["response_format"] = json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    for (key, value) in extra.as_object().unwrap() {
        if value.is_null() {
            payload.as_object_mut().unwrap().remove(key);
        } else {
            payload[key] = value.clone();
        }
    }
    envelope("job.intervention_required", payload)
}

fn relogin() -> Value {
    json!({ "kind": "relogin", "response_format": null, "fields": login_fields(),
            "prompt": "Sign in again." })
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

/// The user with `key` looks up `number`; its job stops at a challenge (`extra`). Returns the
/// job and the challenge id.
async fn hit_challenge(pool: &PgPool, key: &str, number: &str, extra: Value) -> (Uuid, Uuid) {
    let reply = track(&app(pool), key, number).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &envelope("job.started", identity(job_id, execution))).await,
        Handled::Processed
    );
    assert_eq!(
        handle(pool, &challenge(job_id, execution, extra)).await,
        Handled::Processed
    );
    let id = sqlx::query_scalar("SELECT id FROM human_interventions WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .unwrap();
    (job_id, id)
}

async fn answer(pool: &PgPool, key: &str, id: Uuid, body: Value) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(key),
        Some(body),
    )
    .await
}

async fn visible(pool: &PgPool, key: &str, id: Uuid) -> bool {
    let one = get(&app(pool), &format!("/v1/interventions/{id}"), key).await;
    let listed = get(&app(pool), "/v1/interventions", key).await;
    assert_eq!(listed.status, 200);
    let in_list = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == json!(id));
    assert_eq!(
        one.status == 200,
        in_list,
        "the list and the challenge agree"
    );
    if one.status != 200 {
        assert_eq!(one.status, 404);
    }
    in_list
}

async fn resolve(pool: &PgPool, job_id: Uuid, id: Uuid) -> Result<Answer, &'static str> {
    let token = worker_tokens::issue(pool, "dummy", Some("test"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(pool, &token)
        .await
        .unwrap()
        .unwrap();
    let session_ref: Uuid =
        sqlx::query_scalar("SELECT session_ref FROM human_interventions WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    let request = ResponseRequest {
        intervention_id: id,
        session_ref,
        job_id,
        attempt: 1,
        execution_id: None,
    };
    match interventions::resolve_response(pool, &master(), &worker, request)
        .await
        .unwrap()
    {
        ResponseResolved::Response(answer) => Ok(answer),
        ResponseResolved::Denied(reason) => Err(reason),
    }
}

// ----------------------------------------------------------------------------- who answers

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_challenge_on_an_organizations_login_is_answered_by_its_admins_and_its_requester(
    pool: PgPool,
) {
    let organization = org_login(&pool).await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, colleague) = user(&pool, "colleague@example.com").await;
    let (_, own_admin) = org_admin(&pool, "own-admin@example.com").await;
    let (_, other_admin) =
        org_admin_of(&pool, "other-admin@example.com", "Other organization").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let (job_id, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", json!({})).await;

    let stored: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT organization_id, requester_id FROM human_interventions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored.0, Some(organization));
    assert!(stored.1.is_some());

    for (key, sees) in [
        (&requester, true),
        (&own_admin, true),
        (&platform, true),
        (&colleague, false),
        (&other_admin, false),
    ] {
        assert_eq!(visible(&pool, key, id).await, sees);
    }
    // Someone who may not see it cannot answer it either: as unknown as a challenge that does
    // not exist.
    for key in [&colleague, &other_admin] {
        assert_eq!(
            answer(&pool, key, id, json!({ "response": "424242" }))
                .await
                .status,
            404
        );
    }
    let view = get(&app(&pool), &format!("/v1/interventions/{id}"), &requester).await;
    assert_eq!(view.body["purpose"], "lookup");
    assert_eq!(view.body["tracking_number"], "DUMMY-OK-1");
    assert_eq!(view.body["fields"], Value::Null);
    for hidden in ["organization_id", "requester_id", "job_id", "session_ref"] {
        assert!(view.body.get(hidden).is_none(), "{hidden} is exposed");
    }

    // The requester answers; the lookup goes on, and the answer is audited (never its value).
    let reply = answer(&pool, &requester, id, json!({ "response": "424242" })).await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    assert!(matches!(resolve(&pool, job_id, id).await, Ok(Answer::Text(t)) if t == "424242"));
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT details::text FROM audit_log WHERE action = 'intervention.answered'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audited.len(), 1);
    assert!(!audited[0].contains("424242"));
    // A second answer, by anyone, is refused.
    assert_eq!(
        answer(&pool, &own_admin, id, json!({ "response": "111111" }))
            .await
            .status,
        409
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_challenge_on_the_platforms_login_stays_with_the_platform_admins(pool: PgPool) {
    // No login of the organization's: the lookup uses the platform's (public scope). A sign-in
    // on it stays the platform admins' (a one-time code is its requester's too since
    // 2026-12-09: phase9_people.rs).
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, own_admin) = org_admin(&pool, "own-admin@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let relogin = json!({ "kind": "relogin", "response_format": null, "fields": login_fields() });
    let (_, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", relogin).await;
    let stored: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT organization_id, requester_id FROM human_interventions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (None, None));
    assert!(!visible(&pool, &requester, id).await);
    assert!(!visible(&pool, &own_admin, id).await);
    assert!(visible(&pool, &platform, id).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_requester_of_another_organization_never_answers_a_shared_lookups_challenge(
    pool: PgPool,
) {
    // The challenge is on Test organization's login; a user of another organization whose
    // lookup it is not sees nothing, even if they track the same number.
    org_login(&pool).await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, outsider) = user_of(&pool, "outsider@example.com", "Other organization").await;
    let (_, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", json!({})).await;
    track(&app(&pool), &outsider, "DUMMY-OK-1").await;
    assert!(!visible(&pool, &outsider, id).await);
}

// ----------------------------------------------------------------------------- JSON answers

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_relogin_is_answered_with_the_values_it_asks_for(pool: PgPool) {
    org_login(&pool).await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (job_id, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", relogin()).await;
    let status: String = sqlx::query_scalar("SELECT status::text FROM tracking_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "WAITING_FOR_OTP");
    let view = get(&app(&pool), &format!("/v1/interventions/{id}"), &requester).await;
    assert_eq!(view.body["kind"], "relogin");
    assert_eq!(
        view.body["fields"][1],
        json!({"name": "password", "label": "Password",
        "secret": true, "optional": false, "max_length": 256})
    );

    for (bad, field) in [
        (json!({ "response": "424242" }), "response"),
        (json!({ "answer": { "username": "u" } }), "answer"),
        (
            json!({ "answer": { "username": "u", "password": "p", "extra": "x" } }),
            "answer",
        ),
        (
            json!({ "answer": { "username": "u", "password": 5 } }),
            "answer",
        ),
        (
            json!({ "answer": { "username": "u", "password": "p" }, "response": "x" }),
            "response",
        ),
        (json!({}), "response"),
    ] {
        let reply = answer(&pool, &requester, id, bad.clone()).await;
        assert_eq!(reply.status, 422, "{bad}");
        assert!(
            reply.body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with(field),
            "{bad}: {:?}",
            reply.body
        );
    }
    // Values are kept as typed: a password may begin with a space.
    let good = json!({ "answer": { "username": "u", "password": " s3cret", "otp": "123456" } });
    assert_eq!(answer(&pool, &requester, id, good).await.status, 202);
    match resolve(&pool, job_id, id).await {
        Ok(Answer::Fields(values)) => {
            assert_eq!(values["password"], " s3cret");
            assert_eq!(values.len(), 3);
        }
        other => panic!("the values were expected, not {other:?}"),
    }
    // Stored encrypted: the plain password is nowhere in the row.
    let row: String =
        sqlx::query_scalar("SELECT row_to_json(i)::text FROM human_interventions i WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!row.contains("s3cret"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn challenges_whose_fields_do_not_fit_their_kind_are_refused(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let reply = track(&app(&pool), &requester, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    handle(&pool, &envelope("job.started", identity(job_id, execution))).await;
    let duplicate = json!([{"name": "a", "label": "A"}, {"name": "a", "label": "B"}]);
    for extra in [
        json!({ "kind": "login", "response_format": null }),
        json!({ "fields": login_fields() }),
        json!({ "kind": "session", "response_format": null, "fields": duplicate }),
        json!({ "kind": "login", "fields": login_fields() }),
        json!({ "kind": "password" }),
    ] {
        let handled = handle(&pool, &challenge(job_id, execution, extra.clone())).await;
        assert!(
            matches!(handled, Handled::Rejected(_)),
            "{extra}: {handled:?}"
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM human_interventions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

// ----------------------------------------------------------------------------- the AI build asks

/// A build task running under a claim, with the given login scope. Returns (task, claim).
async fn running_task(pool: &PgPool, kind: &str, login_scope: &str) -> (Uuid, String) {
    running_task_of(pool, kind, "dummy", login_scope).await
}

async fn running_task_of(
    pool: &PgPool,
    kind: &str,
    adapter: &str,
    login_scope: &str,
) -> (Uuid, String) {
    let id = Uuid::now_v7();
    let claim = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, attempts, claimed_at, claim_token, login_scope)
         VALUES ($1, $2, $5, 'running', 1, clock_timestamp(), $3, $4)",
    )
    .bind(id)
    .bind(kind)
    .bind(claim)
    .bind(login_scope)
    .bind(adapter)
    .execute(pool)
    .await
    .unwrap();
    (id, claim.to_string())
}

async fn ask(pool: &PgPool, task: Uuid, claim: &str, body: Value) -> common::Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{task}/questions"),
        Some(REPAIR_TOKEN),
        Some(claim),
        Some(body),
    )
    .await
}

async fn fetch(pool: &PgPool, task: Uuid, claim: &str, id: &str) -> common::Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{task}/questions/{id}/answer"),
        Some(REPAIR_TOKEN),
        Some(claim),
        None,
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ai_build_asks_a_person_and_gets_the_answer_once(pool: PgPool) {
    let organization = common::organization(&pool, ORG).await;
    let (_, own_admin) = org_admin(&pool, "own-admin@example.com").await;
    let (_, other_admin) =
        org_admin_of(&pool, "other-admin@example.com", "Other organization").await;
    let (_, member) = user(&pool, "member@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let (task, claim) = running_task(&pool, "new_provider", &format!("org:{organization}")).await;

    let asked = ask(&pool, task, &claim, json!({
        "kind": "login", "prompt": "The courier's site wants a login.\nWhich one?",
        "fields": [{"name": "username", "label": "User", "secret": false}, {"name": "password", "label": "Password"}],
    })).await;
    assert_eq!(asked.status, 201, "{:?}", asked.body);
    let id = asked.body["id"].as_str().unwrap().to_string();
    let question = Uuid::parse_str(&id).unwrap();
    let left: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - created_at)::float8 FROM human_interventions WHERE id = $1",
    )
    .bind(question)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((899.0..=901.0).contains(&left), "{left}");

    // The organization whose login the build uses answers it; nobody else of another one.
    assert!(visible(&pool, &own_admin, question).await);
    assert!(visible(&pool, &platform, question).await);
    assert!(!visible(&pool, &other_admin, question).await);
    assert!(!visible(&pool, &member, question).await);
    let view = get(&app(&pool), &format!("/v1/interventions/{id}"), &own_admin).await;
    assert_eq!(view.body["purpose"], "build");
    assert_eq!(view.body["tracking_number"], Value::Null);
    assert_eq!(view.body["provider_code"], "dummy");
    let alert: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM alerts WHERE kind = 'challenge_waiting' AND provider_code = 'dummy'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(alert, 1);

    assert_eq!(
        fetch(&pool, task, &claim, &id).await.body,
        json!({ "status": "pending" })
    );
    let reply = answer(
        &pool,
        &own_admin,
        question,
        json!({ "answer": { "username": "u", "password": "pw-123" } }),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    // Another claim's token gets nothing.
    assert_eq!(
        fetch(&pool, task, &Uuid::now_v7().to_string(), &id)
            .await
            .status,
        404
    );
    let got = fetch(&pool, task, &claim, &id).await;
    assert_eq!(got.status, 200);
    assert_eq!(got.headers["cache-control"], "no-store");
    assert_eq!(
        got.body,
        json!({ "status": "answered", "answer": { "username": "u", "password": "pw-123" } })
    );
    // Once: then the answer is gone.
    assert_eq!(
        fetch(&pool, task, &claim, &id).await.body,
        json!({ "status": "closed" })
    );
    let wiped: bool = sqlx::query_scalar(
        "SELECT ciphertext IS NULL AND status = 'completed' FROM human_interventions WHERE id = $1",
    )
    .bind(question)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(wiped);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'intervention.resolve' AND actor_type = 'ai_repair' AND outcome = 'allowed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_build_may_ask_only_while_it_runs_and_only_three_times(pool: PgPool) {
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let (task, claim) = running_task(&pool, "repair", "public").await;
    let otp = json!({ "kind": "otp", "prompt": "Code?",
                      "response_format": {"min_length": 6, "max_length": 6, "charset": "digits"} });
    // Invalid questions.
    for bad in [
        json!({ "kind": "relogin", "prompt": "x", "fields": login_fields() }),
        json!({ "kind": "login", "prompt": "x" }),
        json!({ "kind": "otp", "prompt": "x", "fields": login_fields() }),
        json!({ "kind": "otp", "prompt": "" }),
        json!({ "kind": "otp", "prompt": "a\u{7}b" }),
        json!({ "kind": "captcha", "prompt": "x", "image": {"content_type": "image/svg+xml", "data": "PHN2Zz4="} }),
        json!({ "kind": "captcha", "prompt": "x", "image": {"content_type": "image/png", "data": "A".repeat(140_000)} }),
        json!({ "kind": "otp", "prompt": "x", "colour": "red" }),
    ] {
        assert_eq!(
            ask(&pool, task, &claim, bad.clone()).await.status,
            422,
            "{bad}"
        );
    }
    // Wrong claim, unknown task, a search for a site: no.
    assert_eq!(
        ask(&pool, task, &Uuid::now_v7().to_string(), otp.clone())
            .await
            .status,
        404
    );
    assert_eq!(
        ask(&pool, Uuid::now_v7(), &claim, otp.clone()).await.status,
        404
    );
    let (discover, discover_claim) = running_task_of(&pool, "discover", "acme", "none").await;
    assert_eq!(
        ask(&pool, discover, &discover_claim, otp.clone())
            .await
            .status,
        404
    );

    // A new question replaces the open one; the platform's login: platform admins only.
    let first = ask(&pool, task, &claim, otp.clone()).await.id();
    let second = ask(&pool, task, &claim, otp.clone()).await.id();
    assert_eq!(
        fetch(&pool, task, &claim, &first).await.body,
        json!({ "status": "closed" })
    );
    assert!(visible(&pool, &platform, Uuid::parse_str(&second).unwrap()).await);
    let organization: Option<Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM human_interventions WHERE id = $1")
            .bind(Uuid::parse_str(&second).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(organization, None);
    ask(&pool, task, &claim, otp.clone()).await.id();
    let fourth = ask(&pool, task, &claim, otp.clone()).await;
    assert_eq!(fourth.status, 409);
    assert_eq!(fourth.body["error"]["code"], "too_many_questions");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unanswered_question_expires_and_one_of_an_ended_task_closes(pool: PgPool) {
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let (task, claim) = running_task(&pool, "repair", "public").await;
    let otp = json!({ "kind": "otp", "prompt": "Code?" });
    let id = ask(&pool, task, &claim, otp.clone()).await.id();
    let question = Uuid::parse_str(&id).unwrap();
    sqlx::query("UPDATE human_interventions SET expires_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(question)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        answer(&pool, &platform, question, json!({ "response": "1" }))
            .await
            .status,
        410
    );
    assert_eq!(
        fetch(&pool, task, &claim, &id).await.body,
        json!({ "status": "expired" })
    );
    interventions::expire_due(&pool, 10).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM human_interventions WHERE id = $1")
        .bind(question)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "expired");

    // Answered, but the task ended before it fetched the answer: the answer is deleted.
    let id = ask(&pool, task, &claim, otp).await.id();
    let question = Uuid::parse_str(&id).unwrap();
    assert_eq!(
        answer(&pool, &platform, question, json!({ "response": "123" }))
            .await
            .status,
        202
    );
    sqlx::query("UPDATE repair_tasks SET status = 'failed' WHERE id = $1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    interventions::expire_due(&pool, 10).await.unwrap();
    let closed: bool = sqlx::query_scalar(
        "SELECT status = 'closed' AND ciphertext IS NULL FROM human_interventions WHERE id = $1",
    )
    .bind(question)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(closed);
    assert_eq!(fetch(&pool, task, &claim, &id).await.status, 404);
}

// ----------------------------------------------------------------------------- webhooks

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_organizations_admin_sets_its_webhook_and_sees_the_secret_once(pool: PgPool) {
    let organization = common::organization(&pool, ORG).await;
    let (_, own_admin) = org_admin(&pool, "own-admin@example.com").await;
    let (_, member) = user(&pool, "member@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let put = |key: String, url: &str| {
        let body = json!({ "url": url });
        let app = app(&pool);
        async move { call(&app, Method::PUT, "/v1/webhook", Some(&key), Some(body)).await }
    };
    for key in [&member, &platform] {
        let reply = put(key.clone(), "https://hooks.example.com/x").await;
        assert_eq!(reply.status, 403);
        assert_eq!(reply.body["error"]["code"], "org_admins_only");
        assert_eq!(get(&app(&pool), "/v1/webhook", key).await.status, 403);
    }
    for bad in [
        "http://hooks.example.com/",
        "https://10.0.0.1/",
        "https://localhost/",
        "https://user:pw@hooks.example.com/",
        "https://intranet/x",
        "https://hooks.example.com:22/",
    ] {
        assert_eq!(put(own_admin.clone(), bad).await.status, 422, "{bad}");
    }
    assert_eq!(
        get(&app(&pool), "/v1/webhook", &own_admin).await.status,
        404
    );
    let set = put(own_admin.clone(), "https://hooks.example.com/courier").await;
    assert_eq!(set.status, 200, "{:?}", set.body);
    let secret = set.body["secret"].as_str().unwrap().to_string();
    assert!(secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(set.headers["cache-control"], "no-store");
    // Who changed it is audited, with the host only.
    let audited: Vec<String> =
        sqlx::query_scalar("SELECT details->>'host' FROM audit_log WHERE action = 'webhook.set'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(audited, ["hooks.example.com"]);
    let shown = get(&app(&pool), "/v1/webhook", &own_admin).await;
    assert_eq!(shown.body["url"], "https://hooks.example.com/courier");
    assert!(shown.body.get("secret").is_none());
    let row: String = sqlx::query_scalar(
        "SELECT row_to_json(w)::text FROM organization_webhooks w WHERE organization_id = $1",
    )
    .bind(organization)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!row.contains(&secret));
    // A new one replaces it, with a new secret.
    let again = put(own_admin.clone(), "https://hooks.example.com/v2").await;
    assert_ne!(again.body["secret"], json!(secret));
    let deleted = call(
        &app(&pool),
        Method::DELETE,
        "/v1/webhook",
        Some(&own_admin),
        None,
    )
    .await;
    assert_eq!(deleted.status, 204);
    assert_eq!(
        get(&app(&pool), "/v1/webhook", &own_admin).await.status,
        404
    );
    // Removing it is audited with the host too (bug fixes 2026-12-06: it was none).
    let removed: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT details->>'host' FROM audit_log WHERE action = 'webhook.delete'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(removed, [Some("hooks.example.com".to_string())]);
}

/// One recorded call: address, body, timestamp, signature.
type Recorded = (String, Vec<u8>, i64, String);

/// A sender that records the calls and answers `status`.
struct Recorder {
    status: Result<u16, String>,
    calls: Mutex<Vec<Recorded>>,
}

impl webhooks::Sender for Recorder {
    async fn send(&self, call: &Outgoing) -> Result<u16, String> {
        self.calls.lock().unwrap().push((
            call.url.to_string(),
            call.body.clone(),
            call.timestamp,
            call.signature.clone(),
        ));
        self.status.clone()
    }
}

fn recorder(status: Result<u16, String>) -> Recorder {
    Recorder {
        status,
        calls: Mutex::new(Vec::new()),
    }
}

fn platform_settings() -> DeliverySettings {
    DeliverySettings {
        platform: Some(PlatformWebhook {
            url: webhooks::check_url("https://platform-hooks.example.com/in").unwrap(),
            secret: "p".repeat(40),
        }),
        public_url: Some("https://courier.example.com/api".into()),
    }
}

async fn deliveries(pool: &PgPool) -> Vec<(Option<Uuid>, String, i32)> {
    sqlx::query_as(
        "SELECT organization_id, status, attempts FROM webhook_deliveries ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_waiting_challenge_is_sent_signed_to_its_organizations_webhook(pool: PgPool) {
    let organization = org_login(&pool).await;
    let (_, own_admin) = org_admin(&pool, "own-admin@example.com").await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    let set = call(
        &app(&pool),
        Method::PUT,
        "/v1/webhook",
        Some(&own_admin),
        Some(json!({ "url": "https://hooks.example.com/courier" })),
    )
    .await;
    let secret = set.body["secret"].as_str().unwrap().to_string();
    let (_, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", json!({})).await;
    assert_eq!(
        deliveries(&pool).await,
        vec![(Some(organization), "pending".into(), 0)]
    );

    let sender = recorder(Ok(204));
    webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
        .await
        .unwrap();
    let calls = sender.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (url, body, timestamp, signature) = &calls[0];
    assert_eq!(url, "https://hooks.example.com/courier");
    assert_eq!(
        signature,
        &webhooks::signature(secret.as_bytes(), *timestamp, body)
    );
    let message: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(message["event"], "challenge.waiting");
    assert_eq!(message["challenge_id"], json!(id));
    assert_eq!(message["kind"], "otp");
    assert_eq!(message["courier"], "dummy");
    assert_eq!(
        message["answer_url"],
        format!("https://courier.example.com/api/v1/interventions/{id}")
    );
    let text = String::from_utf8(body.clone()).unwrap();
    assert!(!text.contains("DUMMY-OK-1") && !text.contains("Enter the code"));
    assert_eq!(
        deliveries(&pool).await,
        vec![(Some(organization), "sent".into(), 1)]
    );
    // Sent is sent: nothing goes twice.
    webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
        .await
        .unwrap();
    assert_eq!(sender.calls.lock().unwrap().len(), 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failing_receiver_is_tried_again_and_then_given_up(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    hit_challenge(&pool, &requester, "DUMMY-OK-1", json!({})).await;
    assert_eq!(deliveries(&pool).await, vec![(None, "pending".into(), 0)]);
    let sender = recorder(Ok(500));
    webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
        .await
        .unwrap();
    assert_eq!(deliveries(&pool).await, vec![(None, "pending".into(), 1)]);
    // Not again before its time.
    webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
        .await
        .unwrap();
    assert_eq!(sender.calls.lock().unwrap().len(), 1);
    for tries in 2..=webhooks::MAX_TRIES {
        sqlx::query("UPDATE webhook_deliveries SET next_attempt_at = clock_timestamp()")
            .execute(&pool)
            .await
            .unwrap();
        webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
            .await
            .unwrap();
        let expected = if tries == webhooks::MAX_TRIES {
            "failed"
        } else {
            "pending"
        };
        assert_eq!(
            deliveries(&pool).await,
            vec![(None, expected.into(), tries)]
        );
    }
    let error: String = sqlx::query_scalar("SELECT last_error FROM webhook_deliveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(error, "the receiver answered HTTP 500");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_is_sent_for_a_challenge_that_no_longer_waits_or_without_a_webhook(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let (_, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", json!({})).await;
    assert_eq!(
        answer(&pool, &platform, id, json!({ "response": "424242" }))
            .await
            .status,
        202
    );
    let sender = recorder(Ok(200));
    webhooks::deliver_due(&pool, Some(&master()), &platform_settings(), &sender)
        .await
        .unwrap();
    assert!(sender.calls.lock().unwrap().is_empty());
    assert_eq!(deliveries(&pool).await, vec![(None, "dropped".into(), 0)]);

    // No platform webhook set: dropped too, without a try.
    sqlx::query("DELETE FROM webhook_deliveries")
        .execute(&pool)
        .await
        .unwrap();
    let (_, second) = user(&pool, "second@example.com").await;
    hit_challenge(&pool, &second, "DUMMY-OK-2", json!({})).await;
    let none = DeliverySettings {
        platform: None,
        public_url: None,
    };
    webhooks::deliver_due(&pool, Some(&master()), &none, &sender)
        .await
        .unwrap();
    assert!(sender.calls.lock().unwrap().is_empty());
    assert_eq!(deliveries(&pool).await, vec![(None, "dropped".into(), 0)]);

    // An organization without a webhook: no delivery at all (its admins see the challenge).
    sqlx::query("DELETE FROM webhook_deliveries")
        .execute(&pool)
        .await
        .unwrap();
    org_login(&pool).await;
    let (_, third) = user(&pool, "third@example.com").await;
    hit_challenge(&pool, &third, "DUMMY-OK-3", json!({})).await;
    assert!(deliveries(&pool).await.is_empty());
}

#[test]
fn the_webhook_settings_are_checked_at_start() {
    let with = |url: Option<&str>, secret: Option<&str>, public: Option<&str>| {
        let mut config = Config::for_tests();
        config.engine_webhook_url = url.map(str::to_owned);
        config.engine_webhook_secret = secret.map(str::to_owned);
        config.engine_public_url = public.map(str::to_owned);
        config.webhook_settings()
    };
    let long = "s".repeat(32);
    assert!(with(None, None, None).unwrap().platform.is_none());
    assert!(
        with(
            Some("https://hooks.example.com/"),
            Some(&long),
            Some("https://courier.example.com/")
        )
        .is_ok()
    );
    assert_eq!(
        with(None, None, Some("https://courier.example.com/api/"))
            .unwrap()
            .public_url
            .as_deref(),
        Some("https://courier.example.com/api")
    );
    assert!(with(None, None, None).unwrap().public_url.is_none());
    for (url, secret, public) in [
        (Some("https://hooks.example.com/"), None, None),
        (None, Some(long.as_str()), None),
        (Some("https://hooks.example.com/"), Some("short"), None),
        (Some("http://hooks.example.com/"), Some(long.as_str()), None),
        (Some("https://192.168.1.10/"), Some(long.as_str()), None),
        (None, None, Some("ftp://x.example.com/")),
        (None, None, Some("http://courier.example.com/")),
        (None, None, Some("https://127.0.0.1/")),
        (None, None, Some("https://localhost/")),
        (None, None, Some("https://engine.internal/")),
        (None, None, Some("https://user@courier.example.com/")),
        (None, None, Some("https://courier.example.com/?a=1")),
        (None, None, Some("https://courier.example.com/#top")),
    ] {
        assert!(with(url, secret, public).is_err(), "{url:?} {public:?}");
    }
    // The secret never shows in the settings' debug form.
    let mut config = Config::for_tests();
    config.engine_webhook_secret = Some(long.clone());
    assert!(!format!("{config:?}").contains(&long));
}

fn auth_invalid(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["raw_response"] = json!({ "content_type": "text/html", "body": "<p>no</p>" });
    payload["outcome"] = json!("FAILURE");
    payload["error"] = json!({ "class": "AUTH_INVALID", "message": "login page says no",
                               "retryable": false, "retry_after_ms": null });
    envelope("job.result", payload)
}

async fn refused_logins(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM provider_credentials WHERE refused_at IS NOT NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_login_a_person_typed_wrong_never_marks_the_stored_login_refused(pool: PgPool) {
    org_login(&pool).await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    let credential: Uuid = sqlx::query_scalar("SELECT id FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    // The attempt signed in with the stored login; the courier ended the session, and the
    // requester typed a wrong password into the relogin.
    let (job_id, id) = hit_challenge(&pool, &requester, "DUMMY-OK-1", relogin()).await;
    sqlx::query("UPDATE job_attempts SET credential_id = $1 WHERE job_id = $2")
        .bind(credential)
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
    let typo = json!({ "answer": { "username": "u", "password": "typo" } });
    assert_eq!(answer(&pool, &requester, id, typo).await.status, 202);
    let execution = Uuid::now_v7();
    handle(&pool, &envelope("job.started", identity(job_id, execution))).await;
    assert_eq!(
        handle(&pool, &auth_invalid(job_id, execution)).await,
        Handled::Processed
    );
    assert_eq!(
        refused_logins(&pool).await,
        0,
        "a typo stopped the organization's lookups"
    );

    // Without a typed login, the courier refusing the stored one still marks it (audit M4's
    // rule is unchanged).
    let (_, second) = user(&pool, "second@example.com").await;
    let reply = track(&app(&pool), &second, "DUMMY-OK-2").await;
    let other = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    sqlx::query("UPDATE job_attempts SET credential_id = $1 WHERE job_id = $2")
        .bind(credential)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let execution = Uuid::now_v7();
    handle(&pool, &envelope("job.started", identity(other, execution))).await;
    handle(&pool, &auth_invalid(other, execution)).await;
    assert_eq!(refused_logins(&pool).await, 1);
}
