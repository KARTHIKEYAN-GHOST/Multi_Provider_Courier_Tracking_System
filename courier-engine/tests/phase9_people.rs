//! Phase 9, people: status-change webhooks (A10), the requester answering a public CAPTCHA
//! (A20), refused and expiring logins (A22), and users and organizations that leave (A23).

mod common;

use std::sync::Mutex;

use axum::{Router, http::Method};
use common::{admin, call, get, org_admin_of, track, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{self, Actor, PgSecretStore, set_credential_for},
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        webhooks::{self, DeliverySettings, Outgoing, PlatformWebhook},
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
/// A 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn master() -> MasterKey {
    MasterKey::from_hex(&"5a".repeat(32), 1).unwrap()
}

fn app(pool: &PgPool) -> Router {
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master())),
    )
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

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

async fn latest_job(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY created_at DESC, id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The latest job answers with these events.
async fn answer_events(pool: &PgPool, events: Value) {
    let job = latest_job(pool).await;
    let execution = Uuid::now_v7();
    let mut payload = identity(job, execution);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["outcome"] = json!("SUCCESS");
    payload["events"] = events;
    payload["raw_response"] = json!({ "content_type": "application/json", "body": {} });
    assert_eq!(
        handle(pool, &envelope("job.result", payload)).await,
        Handled::Processed
    );
}

/// The latest job fails with `class`.
async fn answer_failure(pool: &PgPool, class: &str, message: &str) {
    let job = latest_job(pool).await;
    let mut payload = identity(job, Uuid::now_v7());
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["outcome"] = json!("FAILURE");
    payload["error"] = json!({ "class": class, "message": message, "retryable": false });
    assert_eq!(
        handle(pool, &envelope("job.result", payload)).await,
        Handled::Processed
    );
}

/// The user's lookup stops at a challenge of `kind`: its id.
async fn hit_challenge(pool: &PgPool, key: &str, number: &str, kind: &str) -> Uuid {
    let fields = match kind {
        "login" => Some(json!([
            {"name": "username", "label": "User name", "secret": false},
            {"name": "password", "label": "Password"},
        ])),
        // The customer's own details (2026-12-10): every value shown as typed.
        "session" => Some(json!([
            {"name": "mobile", "label": "Mobile number given at booking", "secret": false,
             "optional": true},
        ])),
        _ => None,
    };
    hit_challenge_with(pool, key, number, kind, fields).await
}

async fn hit_challenge_with(
    pool: &PgPool,
    key: &str,
    number: &str,
    kind: &str,
    fields: Option<Value>,
) -> Uuid {
    hit_challenge_in(pool, key, number, kind, fields, false).await
}

/// `hit_challenge_with`, in a lookup the person asked for the more details in (`details`).
async fn hit_challenge_in(
    pool: &PgPool,
    key: &str,
    number: &str,
    kind: &str,
    fields: Option<Value>,
    details: bool,
) -> Uuid {
    let reply = track(&app(pool), key, number).await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    sqlx::query("UPDATE tracking_jobs SET wants_details = $2 WHERE id = $1")
        .bind(job_id)
        .bind(details)
        .execute(pool)
        .await
        .unwrap();
    let execution = Uuid::now_v7();
    handle(pool, &envelope("job.started", identity(job_id, execution))).await;
    let mut payload = identity(job_id, execution);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    payload["kind"] = json!(kind);
    payload["prompt"] = json!("Type what you see.");
    payload["session_ref"] = json!(Uuid::now_v7());
    if kind == "captcha" {
        payload["image"] = json!({ "content_type": "image/png", "data": PNG });
    } else if let Some(fields) = fields {
        payload["fields"] = fields;
    } else {
        payload["response_format"] =
            json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    }
    assert_eq!(
        handle(pool, &envelope("job.intervention_required", payload)).await,
        Handled::Processed
    );
    sqlx::query_scalar("SELECT id FROM human_interventions WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn visible(pool: &PgPool, key: &str, id: Uuid) -> bool {
    let one = get(&app(pool), &format!("/v1/interventions/{id}"), key).await;
    one.status == 200
}

struct Recorder {
    calls: Mutex<Vec<(String, Value)>>,
}

impl webhooks::Sender for Recorder {
    async fn send(&self, call: &Outgoing) -> Result<u16, String> {
        self.calls.lock().unwrap().push((
            call.url.to_string(),
            serde_json::from_slice(&call.body).unwrap(),
        ));
        Ok(204)
    }
}

fn settings() -> DeliverySettings {
    DeliverySettings {
        platform: Some(PlatformWebhook {
            url: webhooks::check_url("https://platform-hooks.example.com/in").unwrap(),
            secret: "p".repeat(40),
        }),
        public_url: None,
    }
}

/// Sends what is due; the (url, message) of each.
async fn delivered(pool: &PgPool) -> Vec<(String, Value)> {
    let sender = Recorder {
        calls: Mutex::new(Vec::new()),
    };
    webhooks::deliver_due(pool, Some(&master()), &settings(), &sender)
        .await
        .unwrap();
    sender.calls.into_inner().unwrap()
}

async fn set_webhook(pool: &PgPool, admin_key: &str, url: &str) {
    let set = call(
        &app(pool),
        Method::PUT,
        "/v1/webhook",
        Some(admin_key),
        Some(json!({ "url": url })),
    )
    .await;
    assert_eq!(set.status, 200, "{:?}", set.body);
}

// ----------------------------------------------------------------------------- A10

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_status_change_tells_each_subscribed_organization_with_only_its_own_request_ids(
    pool: PgPool,
) {
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    let (_, two_admin) = org_admin_of(&pool, "admin@two.example.com", "Two").await;
    let (_, one) = user_of(&pool, "u@one.example.com", "One").await;
    let (_, two) = user_of(&pool, "u@two.example.com", "Two").await;
    set_webhook(&pool, &one_admin, "https://hooks.one.example.com/in").await;
    set_webhook(&pool, &two_admin, "https://hooks.two.example.com/in").await;
    let id_one = track(&app(&pool), &one, "DUMMY-SHARED").await.id();
    let id_two = track(&app(&pool), &two, "DUMMY-SHARED").await.id();
    answer_events(
        &pool,
        json!([{ "raw_status": "PKG_IN_TRANSIT", "raw_description": "Left Chennai hub",
                 "occurred_at": "2026-11-24T10:00:00Z" }]),
    )
    .await;
    let mut sent = delivered(&pool).await;
    sent.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(sent.len(), 2, "{sent:?}");
    for ((url, message), (host, id)) in sent
        .iter()
        .zip([("hooks.one", &id_one), ("hooks.two", &id_two)])
    {
        assert!(url.contains(host));
        assert_eq!(message["event"], "shipment.status_changed");
        assert_eq!(message["status"], "IN_TRANSIT");
        assert_eq!(message["previous_status"], "UNKNOWN");
        assert_eq!(message["request_ids"], json!([id]), "only its own request");
        // No number or wording.
        let text = message.to_string();
        assert!(
            !text.contains("DUMMY-SHARED") && !text.contains("Chennai"),
            "{text}"
        );
        assert!(!text.contains("PKG_"), "{text}");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unchanged_status_and_a_manual_update_send_nothing(pool: PgPool) {
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    let (_, one) = user_of(&pool, "u@one.example.com", "One").await;
    set_webhook(&pool, &one_admin, "https://hooks.one.example.com/in").await;
    let id = track(&app(&pool), &one, "DUMMY-SAME").await.id();
    let in_transit =
        json!([{ "raw_status": "PKG_IN_TRANSIT", "occurred_at": "2026-11-24T10:00:00Z" }]);
    answer_events(&pool, in_transit.clone()).await;
    assert_eq!(delivered(&pool).await.len(), 1);
    let refreshed = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(&one),
        None,
    )
    .await;
    assert_eq!(refreshed.status, 202);
    answer_events(&pool, in_transit).await;
    // A manual update is the organization's own: the shipment's status does not change.
    let recorded = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{id}/updates"),
        Some(&one),
        Some(json!({ "description": "Courier says delivered", "status": "DELIVERED" })),
    )
    .await;
    assert_eq!(recorded.status, 201, "{:?}", recorded.body);
    assert!(delivered(&pool).await.is_empty());
}

// ----------------------------------------------------------------------------- A20

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_user_whose_lookup_raised_a_public_captcha_sees_and_answers_it(pool: PgPool) {
    let (requester_id, requester) = user(&pool, "requester@example.com").await;
    let (_, colleague) = user(&pool, "colleague@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let id = hit_challenge(&pool, &requester, "DUMMY-CAPTCHA", "captcha").await;
    let stored: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT organization_id, requester_id FROM human_interventions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (None, Some(requester_id)));
    assert!(visible(&pool, &requester, id).await);
    assert!(visible(&pool, &platform, id).await);
    // Hostile: another user of the same organization does not see it.
    assert!(!visible(&pool, &colleague, id).await);
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&requester),
        Some(json!({ "response": "x7Kp2" })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
    let refused = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&colleague),
        Some(json!({ "response": "guess" })),
    )
    .await;
    assert_eq!(refused.status, 404);
}

/// The worker raises another challenge of `kind` (captcha or otp) in the same job (the courier
/// refused the answer): its id.
async fn challenge_again(pool: &PgPool, job_id: Uuid, kind: &str) -> Uuid {
    let execution = Uuid::now_v7();
    handle(pool, &envelope("job.started", identity(job_id, execution))).await;
    let mut payload = identity(job_id, execution);
    payload["finished_at"] = json!("2026-11-24T10:00:01.300Z");
    payload["kind"] = json!(kind);
    payload["prompt"] = json!("Type what you see.");
    payload["session_ref"] = json!(Uuid::now_v7());
    if kind == "captcha" {
        payload["image"] = json!({ "content_type": "image/png", "data": PNG });
    } else {
        payload["response_format"] =
            json!({ "min_length": 6, "max_length": 6, "charset": "digits" });
    }
    assert_eq!(
        handle(pool, &envelope("job.intervention_required", payload)).await,
        Handled::Processed
    );
    sqlx::query_scalar(
        "SELECT id FROM human_interventions WHERE job_id = $1 ORDER BY sequence DESC LIMIT 1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// 2026-12-10, the owner: a requester who misread a picture gets the next picture, in the same
/// command (it went to the staff after one wrong answer). Hostile (review of Phase 9): wrong
/// answers on purpose could get the platform's account locked at the courier, so after three
/// wrong answers by one user at one courier within an hour their next pictures go to the
/// platform admins only, in any job.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_requester_who_misread_a_captcha_gets_the_next_until_three_wrong_answers(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let mut current = hit_challenge(&pool, &requester, "DUMMY-WRONG", "captcha").await;
    let job = latest_job(&pool).await;
    for round in 0..2 {
        let answered = call(
            &app(&pool),
            Method::POST,
            &format!("/v1/interventions/{current}/response"),
            Some(&requester),
            Some(json!({ "response": "wrong" })),
        )
        .await;
        assert!(answered.status.is_success(), "{round}: {:?}", answered.body);
        let next = challenge_again(&pool, job, "captcha").await;
        assert_ne!(current, next);
        assert!(visible(&pool, &requester, next).await, "round {round}");
        assert!(visible(&pool, &platform, next).await);
        current = next;
    }
    // The third wrong answer: the job's own limit of three pictures ends it.
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{current}/response"),
        Some(&requester),
        Some(json!({ "response": "wrong" })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
    assert_eq!(challenge_again(&pool, job, "captcha").await, current);
    // Three wrong answers at this courier within the hour: the next lookup's picture is the
    // platform admins' only.
    let later = hit_challenge(&pool, &requester, "DUMMY-WRONG-2", "captcha").await;
    assert!(!visible(&pool, &requester, later).await);
    assert!(visible(&pool, &platform, later).await);
}

fn mobile_question() -> Value {
    json!([{"name": "mobile", "label": "Mobile number given at booking", "secret": false,
            "optional": true}])
}

/// 2026-12-10, the owner: a courier shows its detailed history only after the customer's mobile
/// number and a code sent to it. In the lookup the person asked for those details, the
/// question is the customer's to answer, like the code: its requester sees and answers it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_question_for_the_customers_own_details_goes_to_its_requester(pool: PgPool) {
    let (requester_id, requester) = user(&pool, "requester@example.com").await;
    let (_, colleague) = user(&pool, "colleague@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let id = hit_challenge_in(
        &pool,
        &requester,
        "DUMMY-DETAILS",
        "session",
        Some(mobile_question()),
        true,
    )
    .await;
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT requester_id FROM human_interventions WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(requester_id));
    assert!(visible(&pool, &requester, id).await);
    assert!(visible(&pool, &platform, id).await);
    assert!(!visible(&pool, &colleague, id).await);
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&requester),
        Some(json!({ "answer": { "mobile": "9000000000" } })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
    // Every value is optional: leaving all out is a skip, and the lookup keeps its basic
    // result (the adapter gets an empty answer).
    let skipped = hit_challenge_in(
        &pool,
        &requester,
        "DUMMY-DETAILS-2",
        "session",
        Some(mobile_question()),
        true,
    )
    .await;
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{skipped}/response"),
        Some(&requester),
        Some(json!({ "answer": {} })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
    // Hostile (review): the same question in any other lookup stays with the platform admins:
    // it may be about the platform's own account.
    let plain = hit_challenge_in(
        &pool,
        &requester,
        "DUMMY-DETAILS-3",
        "session",
        Some(mobile_question()),
        false,
    )
    .await;
    assert!(!visible(&pool, &requester, plain).await);
    assert!(visible(&pool, &platform, plain).await);
}

/// Hostile: a session question with any hidden value (a password, a token from the service's
/// own account) stays with the platform admins on the platform's login.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_session_question_with_a_hidden_value_stays_with_platform_admins(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    for (number, fields) in [
        (
            "DUMMY-SESSION-1",
            json!([
                {"name": "mobile", "label": "Mobile number", "secret": false},
                {"name": "token", "label": "Token"},
            ]),
        ),
        // Secret by default when not said.
        (
            "DUMMY-SESSION-2",
            json!([{"name": "mobile", "label": "Mobile number"}]),
        ),
    ] {
        let id = hit_challenge_with(&pool, &requester, number, "session", Some(fields)).await;
        assert!(!visible(&pool, &requester, id).await, "{number}");
        assert!(visible(&pool, &platform, id).await, "{number}");
    }
}

/// 2026-12-10, the owner: in a lookup the person asked for the more a courier shows after
/// their own sign-in there, the question for it is theirs, its password too (theirs, used for
/// that lookup only); a colleague never sees it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_asked_in_a_details_lookup_goes_to_its_requester(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, colleague) = user(&pool, "colleague@example.com").await;
    let fields = json!([
        {"name": "email", "label": "E-mail", "secret": false, "optional": true},
        {"name": "password", "label": "Password", "secret": true, "optional": true},
    ]);
    let id = hit_challenge_in(
        &pool,
        &requester,
        "DUMMY-SESSION-3",
        "session",
        Some(fields),
        true,
    )
    .await;
    assert!(visible(&pool, &requester, id).await);
    assert!(!visible(&pool, &colleague, id).await);
}

/// 2026-12-09, the owner: a one-time code on the platform's login is typed by the user whose
/// lookup raised it, like a picture check (the courier sends it to the shipment's phone or
/// email, the customer's); the platform admins still may answer it, nobody else.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_public_otp_is_answered_by_its_requester_like_a_captcha(pool: PgPool) {
    let (requester_id, requester) = user(&pool, "requester@example.com").await;
    let (_, colleague) = user(&pool, "colleague@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let id = hit_challenge(&pool, &requester, "DUMMY-OTP", "otp").await;
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT requester_id FROM human_interventions WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(requester_id));
    assert!(visible(&pool, &requester, id).await);
    assert!(visible(&pool, &platform, id).await);
    assert!(!visible(&pool, &colleague, id).await);
    // The request tells its requester to answer it, with the command.
    let list = get(&app(&pool), "/v1/tracking-requests", &requester).await;
    let item = &list.body["items"][0];
    assert_eq!(item["stage"], "needs_person");
    assert_eq!(
        item["message"],
        "Dummy Courier asks for a one-time code sent to you."
    );
    assert!(
        item["next"]
            .as_str()
            .unwrap()
            .starts_with("courier answer ")
    );
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(&requester),
        Some(json!({ "response": "482913" })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
}

/// A one-time code goes to the customer's phone, which the staff never see: after a wrong code
/// the requester keeps answering (2026-12-09, the coordinator), and only the job's own
/// `max_challenges` (3 by default) ends it; the CAPTCHA's one-wrong-per-job rule is not used.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_a_requesters_wrong_code_they_keep_answering_up_to_the_jobs_limit(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let mut current = hit_challenge(&pool, &requester, "DUMMY-WRONG", "otp").await;
    let job = latest_job(&pool).await;
    for round in 0..2 {
        let answered = call(
            &app(&pool),
            Method::POST,
            &format!("/v1/interventions/{current}/response"),
            Some(&requester),
            Some(json!({ "response": "000000" })),
        )
        .await;
        assert!(answered.status.is_success(), "{round}: {:?}", answered.body);
        let next = challenge_again(&pool, job, "otp").await;
        assert_ne!(current, next);
        assert!(visible(&pool, &requester, next).await, "round {round}");
        assert!(visible(&pool, &platform, next).await);
        current = next;
    }
    let list = get(&app(&pool), "/v1/tracking-requests", &requester).await;
    assert_eq!(
        list.body["items"][0]["message"],
        "Dummy Courier asks for a one-time code sent to you."
    );
    // The third wrong code: the courier asks a fourth time, past the job's limit, and the job
    // ends instead of asking anyone.
    let answered = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/interventions/{current}/response"),
        Some(&requester),
        Some(json!({ "response": "000000" })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
    assert_eq!(challenge_again(&pool, job, "otp").await, current);
    let status: String = sqlx::query_scalar("SELECT status::text FROM tracking_jobs WHERE id = $1")
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "FAILED");
}

/// `key` answers challenge `id` with a wrong code.
async fn wrong_code(pool: &PgPool, key: &str, id: Uuid) {
    let answered = call(
        &app(pool),
        Method::POST,
        &format!("/v1/interventions/{id}/response"),
        Some(key),
        Some(json!({ "response": "000000" })),
    )
    .await;
    assert!(answered.status.is_success(), "{:?}", answered.body);
}

/// Security review (2026-12-10): one user opening many requests could send many wrong codes
/// at a courier and get the platform's single account there locked for everyone. After three
/// wrong codes by one user at one courier within an hour, their next code (in any job) goes to
/// the platform admins only, and their request says so; another user is not affected.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_requesters_third_wrong_code_at_a_courier_hands_their_next_codes_to_the_admins(
    pool: PgPool,
) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, other) = user(&pool, "other@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let mut current = hit_challenge(&pool, &requester, "DUMMY-CAP-1", "otp").await;
    let job = latest_job(&pool).await;
    for _ in 0..2 {
        wrong_code(&pool, &requester, current).await;
        current = challenge_again(&pool, job, "otp").await;
        assert!(visible(&pool, &requester, current).await);
    }
    // The third wrong code ends this job (its own limit) and reaches the per-user cap.
    wrong_code(&pool, &requester, current).await;
    challenge_again(&pool, job, "otp").await;
    let next = hit_challenge(&pool, &requester, "DUMMY-CAP-2", "otp").await;
    assert!(!visible(&pool, &requester, next).await);
    assert!(visible(&pool, &platform, next).await);
    let stored: Option<Uuid> =
        sqlx::query_scalar("SELECT requester_id FROM human_interventions WHERE id = $1")
            .bind(next)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let list = get(&app(&pool), "/v1/tracking-requests", &requester).await;
    let item = list.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["tracking_number"] == "DUMMY-CAP-2")
        .unwrap()
        .clone();
    assert_eq!(item["stage"], "needs_person");
    assert!(
        item["message"]
            .as_str()
            .unwrap()
            .contains("the service's staff must answer now"),
        "{item:?}"
    );
    assert!(item.get("next").is_none() || item["next"].is_null());
    // Another user at the same courier still answers their own code.
    let theirs = hit_challenge(&pool, &other, "DUMMY-CAP-3", "otp").await;
    assert!(visible(&pool, &other, theirs).await);
}

/// The same review: all users together may give ten wrong codes at one courier within an
/// hour; past that every new code there goes to the platform admins only.
#[sqlx::test(migrator = "MIGRATOR")]
async fn ten_wrong_codes_at_a_courier_hand_its_next_codes_to_the_admins(pool: PgPool) {
    let (_, platform) = admin(&pool, "platform@example.com").await;
    for n in 1..=5 {
        // Two wrong codes each: under the per-user cap.
        let (_, key) = user(&pool, &format!("user{n}@example.com")).await;
        let mut current = hit_challenge(&pool, &key, &format!("DUMMY-MANY-{n}"), "otp").await;
        let job = latest_job(&pool).await;
        for _ in 0..2 {
            wrong_code(&pool, &key, current).await;
            current = challenge_again(&pool, job, "otp").await;
        }
        // Totals 2, 4, 6, 8 still let the user answer; the tenth wrong code does not.
        assert_eq!(visible(&pool, &key, current).await, n < 5, "user {n}");
        assert!(visible(&pool, &platform, current).await);
    }
    let (_, fresh) = user(&pool, "fresh@example.com").await;
    let id = hit_challenge(&pool, &fresh, "DUMMY-MANY-6", "otp").await;
    assert!(!visible(&pool, &fresh, id).await);
    assert!(visible(&pool, &platform, id).await);
}

/// A login on the platform's own account stays with the platform admins: the user must never
/// learn the service's password (2026-12-09).
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_public_login_stays_with_platform_admins(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let (_, platform) = admin(&pool, "platform@example.com").await;
    let id = hit_challenge(&pool, &requester, "DUMMY-LOGIN", "login").await;
    assert!(!visible(&pool, &requester, id).await);
    assert!(visible(&pool, &platform, id).await);
    // Not even stored as the requester's: the read rule is not the only guard.
    let requester_id: Option<Uuid> =
        sqlx::query_scalar("SELECT requester_id FROM human_interventions WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(requester_id, None);
    let list = get(&app(&pool), "/v1/tracking-requests", &requester).await;
    let item = &list.body["items"][0];
    assert_eq!(
        item["message"],
        "Dummy Courier asks the service's staff to sign in; the lookup goes on by itself once \
         they do."
    );
    assert!(item.get("next").is_none() || item["next"].is_null());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_polls_captcha_without_an_initiator_stays_with_platform_admins(pool: PgPool) {
    let (_, requester) = user(&pool, "requester@example.com").await;
    let id = hit_challenge(&pool, &requester, "DUMMY-POLL", "captcha").await;
    // As if the scheduler had started that lookup: nobody's.
    sqlx::query("UPDATE human_interventions SET requester_id = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tracking_jobs SET initiated_by = NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!visible(&pool, &requester, id).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_public_captchas_requester_organization_is_told_on_its_webhook(pool: PgPool) {
    let (_, own_admin) = org_admin_of(&pool, "admin@test.example.com", "Test organization").await;
    let (_, requester) = user(&pool, "requester@example.com").await;
    set_webhook(&pool, &own_admin, "https://hooks.test.example.com/in").await;
    hit_challenge(&pool, &requester, "DUMMY-HOOK", "captcha").await;
    let mut urls: Vec<String> = delivered(&pool).await.into_iter().map(|(u, _)| u).collect();
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://hooks.test.example.com/in",
            "https://platform-hooks.example.com/in"
        ]
    );
}

// ----------------------------------------------------------------------------- A22

async fn store_login(pool: &PgPool, organization: Option<Uuid>) -> Uuid {
    let fields = json!({ "password": "pw-0123456789" })
        .as_object()
        .unwrap()
        .clone();
    set_credential_for(
        pool,
        &PgSecretStore::new(master()),
        "dummy",
        "login",
        &fields,
        organization,
        Actor {
            kind: "admin",
            user_id: None,
        },
    )
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_login_raises_one_alert_and_tells_its_organization_only(pool: PgPool) {
    let one = common::organization(&pool, "One").await;
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    let (_, two_admin) = org_admin_of(&pool, "admin@two.example.com", "Two").await;
    let (_, one_user) = user_of(&pool, "u@one.example.com", "One").await;
    let (_, two_user) = user_of(&pool, "u@two.example.com", "Two").await;
    set_webhook(&pool, &one_admin, "https://hooks.one.example.com/in").await;
    set_webhook(&pool, &two_admin, "https://hooks.two.example.com/in").await;
    // The courier needs a login: the lookups sign in with the organization's.
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'dummy'")
        .execute(&pool)
        .await
        .unwrap();
    store_login(&pool, None).await;
    let credential = store_login(&pool, Some(one)).await;
    track(&app(&pool), &two_user, "DUMMY-TWO").await;
    let id = track(&app(&pool), &one_user, "DUMMY-ONE").await.id();
    // The worker fetched the organization's login for this lookup (credentials::resolve).
    sqlx::query("UPDATE job_attempts SET credential_id = $1 WHERE job_id = $2")
        .bind(credential)
        .bind(latest_job(&pool).await)
        .execute(&pool)
        .await
        .unwrap();
    answer_failure(&pool, "AUTH_INVALID", "password expired").await;
    let alerts: Vec<Value> =
        sqlx::query_scalar("SELECT details FROM alerts WHERE kind = 'login_refused'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["credential_id"], json!(credential));
    assert!(!alerts[0].to_string().contains("pw-0123456789"));
    let sent = delivered(&pool).await;
    let notices: Vec<&(String, Value)> = sent
        .iter()
        .filter(|(_, m)| m["event"] == "login.refused")
        .collect();
    assert_eq!(notices.len(), 1, "{sent:?}");
    assert!(notices[0].0.contains("hooks.one"), "only its organization");
    assert_eq!(notices[0].1["courier"], "dummy");
    assert_eq!(notices[0].1["request_ids"], json!([id]));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_expiry_warning_is_sent_once_7_days_before(pool: PgPool) {
    let one = common::organization(&pool, "One").await;
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    set_webhook(&pool, &one_admin, "https://hooks.one.example.com/in").await;
    // Through the API, with an expiry ten days ahead: not yet.
    let in_ten_days = (time::OffsetDateTime::now_utc() + time::Duration::days(10))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let stored = call(
        &app(&pool),
        Method::PUT,
        "/v1/providers/dummy/login",
        Some(&one_admin),
        Some(json!({ "login": { "password": "pw-0123456789" }, "expires_at": in_ten_days })),
    )
    .await;
    assert_eq!(stored.status, 204, "{:?}", stored.body);
    assert_eq!(credentials::warn_expiring(&pool).await.unwrap(), 0);
    sqlx::query(
        "UPDATE provider_credentials SET expires_at = now() + interval '6 days'
          WHERE organization_id = $1",
    )
    .bind(one)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(credentials::warn_expiring(&pool).await.unwrap(), 1);
    assert_eq!(credentials::warn_expiring(&pool).await.unwrap(), 0, "once");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM alerts")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kinds, ["login_expiring"]);
    let sent = delivered(&pool).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1["event"], "login.expiring");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_expiry_in_the_past_or_too_far_ahead_is_refused(pool: PgPool) {
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    for when in ["2020-01-01T00:00:00Z", "2099-01-01T00:00:00Z", "soon"] {
        let stored = call(
            &app(&pool),
            Method::PUT,
            "/v1/providers/dummy/login",
            Some(&one_admin),
            Some(json!({ "login": { "password": "pw-0123456789" }, "expires_at": when })),
        )
        .await;
        assert_eq!(stored.status, 422, "{when}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "nothing stored");
}

// ----------------------------------------------------------------------------- A23

async fn disable(pool: &PgPool, key: &str, user: &str, body: Value) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/users/{user}/disable"),
        Some(key),
        Some(body),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_disabled_users_key_stops_working_at_once_and_their_requests_move_to_the_colleague(
    pool: PgPool,
) {
    let (_, boss) = org_admin_of(&pool, "boss@one.example.com", "One").await;
    let (leaver_id, leaver) = user_of(&pool, "leaver@one.example.com", "One").await;
    let (stayer_id, stayer) = user_of(&pool, "stayer@one.example.com", "One").await;
    let id = track(&app(&pool), &leaver, "DUMMY-LEAVE").await.id();
    let reply = disable(
        &pool,
        &boss,
        "leaver@one.example.com",
        json!({ "transfer_to": "stayer@one.example.com" }),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["requests_moved"], 1);
    assert_eq!(
        get(&app(&pool), "/v1/tracking-requests", &leaver)
            .await
            .status,
        401
    );
    let owner: Uuid = sqlx::query_scalar("SELECT user_id FROM tracking_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(owner, stayer_id);
    assert_ne!(owner, leaver_id);
    assert_eq!(
        get(&app(&pool), &format!("/v1/tracking-requests/{id}"), &stayer)
            .await
            .status,
        200
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_org_admin_cannot_disable_a_user_of_another_organization_or_a_platform_admin(
    pool: PgPool,
) {
    let (_, boss) = org_admin_of(&pool, "boss@one.example.com", "One").await;
    let (_, plain) = user_of(&pool, "plain@one.example.com", "One").await;
    user_of(&pool, "other@two.example.com", "Two").await;
    let (platform_id, _) = admin(&pool, "root@example.com").await;
    for target in [
        "other@two.example.com",
        "root@example.com",
        "boss@one.example.com",
    ] {
        assert_eq!(
            disable(&pool, &boss, target, json!({})).await.status,
            404,
            "{target}"
        );
    }
    assert_eq!(
        disable(&pool, &boss, &platform_id.to_string(), json!({}))
            .await
            .status,
        404
    );
    // A plain user disables nobody.
    assert_eq!(
        disable(&pool, &plain, "boss@one.example.com", json!({}))
            .await
            .status,
        404
    );
    // A transfer only to a colleague of the same organization.
    assert_eq!(
        disable(
            &pool,
            &boss,
            "plain@one.example.com",
            json!({ "transfer_to": "other@two.example.com" })
        )
        .await
        .status,
        409
    );
    let disabled: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE status = 'disabled'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(disabled, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_disabled_organizations_lookups_and_challenges_stop_and_its_logins_are_revoked(
    pool: PgPool,
) {
    let one = common::organization(&pool, "One").await;
    let (_, one_admin) = org_admin_of(&pool, "admin@one.example.com", "One").await;
    let (_, one_user) = user_of(&pool, "u@one.example.com", "One").await;
    set_webhook(&pool, &one_admin, "https://hooks.one.example.com/in").await;
    store_login(&pool, Some(one)).await;
    let id = hit_challenge(&pool, &one_user, "DUMMY-ORG", "otp").await;
    let done = courier_engine::services::people::disable_organization(&pool, "one")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((done.requests_cancelled, done.logins_revoked), (1, 1));
    assert_eq!(
        get(&app(&pool), "/v1/tracking-requests", &one_user)
            .await
            .status,
        401
    );
    let (challenge, webhooks): (String, i64) = sqlx::query_as(
        "SELECT (SELECT status FROM human_interventions WHERE id = $1),
                (SELECT count(*) FROM organization_webhooks)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((challenge.as_str(), webhooks), ("expired", 0));
    // Enabled again: the status only; its keys stay revoked.
    assert!(
        courier_engine::services::people::enable_organization(&pool, "One")
            .await
            .unwrap()
    );
    assert_eq!(
        get(&app(&pool), "/v1/tracking-requests", &one_user)
            .await
            .status,
        401
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn keys_are_listed_without_their_secret_and_only_the_organizations_own(pool: PgPool) {
    let (_, boss) = org_admin_of(&pool, "boss@one.example.com", "One").await;
    let (_, one) = user_of(&pool, "u@one.example.com", "One").await;
    user_of(&pool, "u@two.example.com", "Two").await;
    let (_, platform) = admin(&pool, "root@example.com").await;
    let mine = get(&app(&pool), "/v1/api-keys", &boss).await;
    assert_eq!(mine.status, 200);
    let emails: Vec<&str> = mine.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["user_email"].as_str().unwrap())
        .collect();
    assert_eq!(emails.len(), 2);
    assert!(emails.iter().all(|e| e.ends_with("@one.example.com")));
    let text = mine.body.to_string();
    for key in [&boss, &one] {
        assert!(
            !text.contains(key.as_str()),
            "a key's secret is never listed"
        );
    }
    let all = get(&app(&pool), "/v1/api-keys", &platform).await;
    assert_eq!(all.body["items"].as_array().unwrap().len(), 4);
    let filtered = get(&app(&pool), "/v1/api-keys?organization=Two", &platform).await;
    assert_eq!(filtered.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(get(&app(&pool), "/v1/api-keys", &one).await.status, 403);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_org_admin_cancels_a_colleagues_request_and_a_plain_user_cannot(pool: PgPool) {
    let (_, boss) = org_admin_of(&pool, "boss@one.example.com", "One").await;
    let (_, a) = user_of(&pool, "a@one.example.com", "One").await;
    let (_, b) = user_of(&pool, "b@one.example.com", "One").await;
    let id = track(&app(&pool), &a, "DUMMY-CANCEL").await.id();
    let path = format!("/v1/tracking-requests/{id}");
    // Hostile: a colleague without the admin role.
    assert_eq!(
        call(&app(&pool), Method::DELETE, &path, Some(&b), None)
            .await
            .status,
        404
    );
    assert_eq!(
        call(&app(&pool), Method::DELETE, &path, Some(&boss), None)
            .await
            .status,
        204
    );
}
