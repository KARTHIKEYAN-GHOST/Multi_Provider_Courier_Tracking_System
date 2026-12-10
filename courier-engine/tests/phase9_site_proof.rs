//! Phase 9, item 0: the system finds a courier's site and approves it by proof, with nobody
//! asked. The repair service sends ranked candidates; the Engine checks each from its address
//! alone and chooses the first that passes; the build proves it (the made-up number not found,
//! the requester's number found). Requesters' logins reach the site only once it is proven or
//! passed the strong checks. Admins can still approve or reject, as overrides.

mod common;

use axum::{Router, http::Method};
use common::{call, call_with_claim, get};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        credentials::PgSecretStore,
        crypto::MasterKey,
        discovery::{self, SITE_NOT_FOUND_FAILURE, static_problem},
        onboarding,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

fn app(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
}

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    api::internal::router(AppState::new(pool.clone(), config).with_secrets(store()))
}

/// An organization "Acme": its admin adds `name` by its name only; returns the code, the
/// admin's key and a user's key of the same organization.
async fn added(pool: &PgPool, app: &Router, name: &str) -> (String, String, String) {
    added_in(pool, app, name, "Acme").await
}

/// `added`, in the organization `organization`.
async fn added_in(
    pool: &PgPool,
    app: &Router,
    name: &str,
    organization: &str,
) -> (String, String, String) {
    let slug: String = organization
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase();
    let (_, admin) =
        common::org_admin_of(pool, &format!("a@{slug}.example.com"), organization).await;
    let (_, user) = common::user_of(pool, &format!("u@{slug}.example.com"), organization).await;
    let reply = call(
        app,
        Method::POST,
        "/v1/providers",
        Some(&admin),
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    (
        reply.body["code"].as_str().unwrap().to_string(),
        admin,
        user,
    )
}

/// A user's request for courier `code` and `number`, perhaps with extras.
async fn request(
    app: &Router,
    key: &str,
    code: &str,
    number: &str,
    extras: Value,
) -> common::Reply {
    let mut body = json!({ "provider_code": code, "tracking_number": number });
    if !extras.is_null() {
        body["extras"] = extras;
    }
    let reply = call(
        app,
        Method::POST,
        "/v1/tracking-requests",
        Some(key),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    reply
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
    body: Value,
) -> common::Reply {
    call_with_claim(
        internal,
        Method::POST,
        &format!("/internal/v1/repairs/{task}/{what}"),
        Some(REPAIR_TOKEN),
        Some(token),
        Some(body),
    )
    .await
}

/// What the repair service saw on a candidate's page. `strong`: the name on the page and a
/// tracking form, which (with a domain that is exactly the name) make it secret-safe.
fn seen(strong: bool) -> Value {
    json!({ "sources": ["guess"], "name_on_page": strong,
            "tracking_signals": if strong { json!(["track"]) } else { json!([]) },
            "status": 200, "score": 12.0 })
}

/// Claims the discovery task and reports `urls` as candidates, best first.
async fn report(internal: &Router, urls: &[(&str, Value)]) -> common::Reply {
    let (task, token, body) = claim(internal).await;
    assert_eq!(body["kind"], "discover");
    let candidates: Vec<Value> = urls
        .iter()
        .map(|(url, evidence)| json!({ "url": url, "evidence": evidence }))
        .collect();
    post(
        internal,
        task,
        &token,
        "found",
        json!({ "candidates": candidates }),
    )
    .await
}

/// (status, discovery, tracking_url, site_approved_by, build_failure) of a courier.
async fn site(
    pool: &PgPool,
    code: &str,
) -> (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    sqlx::query_as(
        "SELECT status, discovery, tracking_url, site_approved_by, build_failure FROM providers
          WHERE code = $1",
    )
    .bind(code)
    .fetch_one(pool)
    .await
    .unwrap()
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

async fn held(pool: &PgPool) -> Vec<bool> {
    sqlx::query_scalar("SELECT held_at IS NOT NULL FROM provider_credentials ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ----------------------------------------------------------------------------- choosing a site

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_found_candidate_is_approved_without_anyone_and_built_at_once(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    let reply = report(
        &internal,
        &[("https://track.skyking.example/status?awb=", seen(false))],
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, discovery, url, by, _) = site(&pool, &code).await;
    assert_eq!(
        (status.as_str(), discovery.as_deref(), by.as_deref()),
        ("building", Some("approved"), Some("auto"))
    );
    // The readable part only: a found address's query never reaches the build.
    assert_eq!(url.as_deref(), Some("https://track.skyking.example/status"));
    // Built at once, to prove the site with the requester's number.
    let build = tasks(&pool, &code).await.pop().unwrap();
    assert_eq!(
        (build.0.as_str(), build.1.as_str()),
        ("new_provider", "pending")
    );
    assert_eq!(build.2["verify_site"], true);
    assert_eq!(build.2["hosts"], json!(["track.skyking.example"]));
    let (_, _, claimed) = claim(&internal).await;
    assert_eq!(
        claimed["trial_numbers"],
        json!([{ "tracking_number": "SK123456", "expect": "requester", "events": 0 }])
    );
    // Nobody was asked.
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM alerts WHERE kind = 'domain_waiting'"
        )
        .await,
        0
    );
    let chosen: Value =
        sqlx::query_scalar("SELECT details FROM audit_log WHERE action = 'provider.site_chosen'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(chosen["host"], "track.skyking.example");
    assert_eq!(chosen["sources"], json!(["guess"]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn no_stage_of_the_requester_says_waiting_for_approval(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let (_, platform) = common::admin(&pool, "ops@example.com").await;
    let id = request(&app, &user, &code, "SK123456", Value::Null)
        .await
        .id();
    let path = format!("/v1/tracking-requests/{id}");
    let mut seen_words = Vec::new();
    let mut look = |reply: common::Reply| {
        let message = reply.body["message"].as_str().unwrap().to_lowercase();
        assert!(!message.contains("approv"), "{message}");
        assert!(!message.contains("administrator"), "{message}");
        assert!(reply.body.get("detail_stage").is_none(), "{:?}", reply.body);
        seen_words.push(reply.body["stage"].as_str().unwrap().to_string());
    };
    look(get(&app, &path, &user).await);
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    look(get(&app, &path, &user).await);
    // The organization's admin sees the plain stage too.
    let (_, org_admin) = common::org_admin_of(&pool, "b@acme.example.com", "Acme").await;
    look(get(&app, &path, &org_admin).await);
    assert_eq!(seen_words, ["looking_up", "looking_up", "looking_up"]);
    // A platform admin's own request of the courier shows the backend step beside it.
    let mine = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&platform),
        Some(json!({ "provider_code": code, "tracking_number": "SK777777" })),
    )
    .await;
    assert_eq!(mine.status, 201, "{:?}", mine.body);
    assert_eq!(mine.body["stage"], "looking_up");
    assert_eq!(mine.body["detail_stage"], "building");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_candidate_that_is_an_ip_punycode_a_paste_host_or_a_public_suffix_is_dropped_even_if_the_service_sends_it(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    // Each claims, in its evidence, to be the courier's official, proven page.
    let forged = json!({ "sources": ["wikidata"], "official_website": "https://skyking.example/",
                         "name_on_page": true, "tracking_signals": ["track"], "score": 99 });
    let reply = report(
        &internal,
        &[
            ("https://10.0.0.5/track", forged.clone()),
            ("https://xn--skykng-9za.example/", forged.clone()),
            ("https://skyking.pastebin.com/raw", forged.clone()),
            ("https://co.in/", forged.clone()),
            ("https://skyking.vercel.app/", forged.clone()),
        ],
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, discovery, url, by, failure) = site(&pool, &code).await;
    assert_eq!(status, "failed");
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!((url, by), (None, None));
    assert_eq!(failure.as_deref(), Some(SITE_NOT_FOUND_FAILURE));
    let (evidence, candidates, round): (Value, Value, bool) = sqlx::query_as(
        "SELECT discovery_evidence, site_candidates, next_round_at > now() FROM providers
          WHERE code = $1",
    )
    .bind(&code)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(candidates, json!([]));
    assert!(
        round,
        "a wrong set of candidates is no verdict: it tries again by itself"
    );
    let dropped = evidence["dropped"].as_array().unwrap();
    assert_eq!(dropped.len(), 5, "{evidence}");
    assert!(
        dropped
            .iter()
            .skip(1)
            .all(|d| d["why"] == "an address or a look-alike name"
                || d["why"] == "shared hosting, a paste site or a public suffix"),
        "{evidence}"
    );
    // Nothing is built for any of them.
    assert!(tasks(&pool, &code).await.iter().all(|t| t.0 == "discover"));
}

#[test]
fn the_static_checks_need_the_name_in_the_domain_and_refuse_look_alikes() {
    let live = vec!["skyking.co".to_string()];
    let check = |name: &str, host: &str| {
        static_problem(
            name,
            host,
            courier_engine::services::psl::registrable(host).as_deref(),
            &live,
        )
    };
    assert_eq!(check("Zephyr Post", "track.zephyrpost.co"), None);
    assert_eq!(check("Acme Ship", "acmeship-tracking.example"), None);
    // One and two edits from a live courier's domain, and the very same domain.
    for (name, host) in [
        ("Sky Klng", "skyklng.co"),
        ("Sky Kinh", "skykinh.co"),
        ("Sky King", "www.skyking.co"),
    ] {
        assert_eq!(
            check(name, host),
            Some("too close to another courier's domain"),
            "{host}"
        );
    }
    // Only generic words, or one distinctive word missing.
    assert_eq!(
        check("Azeem Transport", "besttransport.example"),
        Some("the domain does not carry the courier's name")
    );
    assert_eq!(
        check("Shree Maruti Courier", "maruti.example"),
        Some("the domain does not carry the courier's name")
    );
    assert_eq!(
        check("Sky King", "127.0.0.1"),
        Some("an address or a look-alike name")
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_candidate_one_edit_from_a_live_couriers_domain_is_dropped(pool: PgPool) {
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, status, tracking_url, hosts, domain)
         VALUES ($1, 'skyking', 'Sky King', 'scrape', 'live', 'https://track.skyking.co/',
                 ARRAY['track.skyking.co'], 'skyking.co')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky Klng").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(
        &internal,
        &[
            ("https://skyklng.co/", seen(true)),
            ("https://skyklng-cargo.example/", seen(false)),
        ],
    )
    .await;
    let (_, _, url, by, _) = site(&pool, &code).await;
    assert_eq!(url.as_deref(), Some("https://skyklng-cargo.example/"));
    assert_eq!(by.as_deref(), Some("auto"));
    let evidence: Value =
        sqlx::query_scalar("SELECT discovery_evidence FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        evidence["dropped"],
        json!([{ "host": "skyklng.co", "why": "too close to another courier's domain" }])
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_domain_without_the_couriers_distinctive_words_is_dropped(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Azeem Transport").await;
    request(&app, &user, &code, "AZ123456", Value::Null).await;
    // A page claiming to be the courier: its words are never trusted over its address.
    let claims = json!({ "sources": ["wikidata", "keyless"], "name_on_page": true,
                         "official_website": "https://besttransport.example/",
                         "tracking_signals": ["track"], "page_title": "Azeem Transport official" });
    report(&internal, &[("https://besttransport.example/", claims)]).await;
    let (status, _, url, ..) = site(&pool, &code).await;
    assert_eq!((status.as_str(), url), ("failed", None));
}

// ----------------------------------------------------------------------------- the proof

/// Claims the build task of the courier and reports `body` as its result.
async fn finish(internal: &Router, body: Value) -> (Uuid, common::Reply) {
    let (task, token, claimed) = claim(internal).await;
    assert_eq!(claimed["kind"], "new_provider");
    let reply = post(internal, task, &token, "result", body).await;
    (task, reply)
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_proof_moves_to_the_next_candidate_without_counting_a_try(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(
        &internal,
        &[
            ("https://skyking.example/", seen(false)),
            ("https://skyking-cargo.example/track", seen(false)),
            ("https://skykingparcel.example/", seen(false)),
        ],
    )
    .await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "the made-up number gave data",
                "proof": "site_answers_anything" }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, _, url, by, _) = site(&pool, &code).await;
    assert_eq!(status, "building");
    assert_eq!(url.as_deref(), Some("https://skyking-cargo.example/track"));
    assert_eq!(by.as_deref(), Some("auto"));
    let (rejected, evidence): (Vec<String>, Value) = sqlx::query_as(
        "SELECT discovery_rejected, discovery_evidence FROM providers WHERE code = $1",
    )
    .bind(&code)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Not rejected for good (review of Phase 9): a site down during its build may be chosen
    // again by a later round's search. This round does not choose it again.
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(evidence["proof_failed"][0]["host"], "skyking.example");
    // Built again at once on the next candidate: the failed proof was no failed try.
    let build = tasks(&pool, &code).await.pop().unwrap();
    assert_eq!(build.1, "pending");
    assert_eq!(build.2["hosts"], json!(["skyking-cargo.example"]));
    // A service from before Phase 9 says the same with its old flag.
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "site_unverified": true }),
    )
    .await;
    assert_eq!(reply.status, 204);
    assert_eq!(
        site(&pool, &code).await.2.as_deref(),
        Some("https://skykingparcel.example/")
    );
    // The requester's numbers never gave events there either: next.
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "no_events" }),
    )
    .await;
    assert_eq!(reply.status, 204);
    let (status, discovery, url, _, failure) = site(&pool, &code).await;
    assert_eq!(status, "failed", "no candidate is left");
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!(url, None);
    assert_eq!(failure.as_deref(), Some(SITE_NOT_FOUND_FAILURE));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn no_candidate_left_fails_the_courier_with_a_retry_round(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let id = request(&app, &user, &code, "SK123456", Value::Null)
        .await
        .id();
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "no_events" }),
    )
    .await;
    let round: Option<bool> =
        sqlx::query_scalar("SELECT next_round_at > now() FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(round, Some(true));
    // The user is told it is being looked up and when it is tried again; nothing more.
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "looking_up");
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .contains("It tries again by itself after"),
        "{:?}",
        shown.body
    );
    // Its next round searches again; a failed proof is not a rejection for good (review of
    // Phase 9: the site may only have been down), so the search may find it again.
    sqlx::query("UPDATE providers SET next_round_at = now() - interval '1 minute' WHERE code = $1")
        .bind(&code)
        .execute(&pool)
        .await
        .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (_, _, body) = claim(&internal).await;
    assert_eq!(body["kind"], "discover");
    assert_eq!(body["request"]["rejected_hosts"], json!([]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn number_unknown_keeps_the_site_and_marks_the_shipment_not_found(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let id = request(&app, &user, &code, "SK123456", Value::Null)
        .await
        .id();
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "number_unknown",
                "proof_numbers": ["SK123456", "SOMEONE-ELSES-1"] }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, _, url, by, _) = site(&pool, &code).await;
    assert_eq!(status, "building");
    assert_eq!(url.as_deref(), Some("https://skyking.example/"));
    assert_eq!(by.as_deref(), Some("auto"));
    let proof: Vec<String> =
        sqlx::query_scalar("SELECT proof_numbers FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(proof.len(), 1, "only the Engine's own number: {proof:?}");
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "number_not_found");
    assert_eq!(
        shown.body["message"],
        "Sky King does not know number SK123456: check it and try again. If it is a particular \
         kind of number, send it again with its kind (for example: SK123456 (LRN), or AWB \
         SK123456)."
    );
    // Nothing is built with that number again; another requester's number is tried.
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert!(tasks(&pool, &code).await.iter().all(|t| t.1 != "pending"));
    request(&app, &user, &code, "SK999999", Value::Null).await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (_, _, claimed) = claim(&internal).await;
    assert_eq!(
        claimed["trial_numbers"],
        json!([{ "tracking_number": "SK999999", "expect": "requester", "events": 0 }])
    );
}

/// 2026-12-10, the owner's live test: Delhivery tracks an LRN apart from an AWB, and the
/// build tried the bare number as an AWB. The same number sent again with its kind is looked
/// up again: the not-found mark goes, the build tries it with its kind, and a number sent with
/// the kind it already has changes nothing.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_number_sent_again_with_its_kind_is_tried_again_with_that_kind(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let id = request(&app, &user, &code, "319823622", Value::Null)
        .await
        .id();
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "number_unknown",
                "proof_numbers": ["319823622"] }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert!(tasks(&pool, &code).await.iter().all(|t| t.1 != "pending"));
    let again = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&user),
        Some(json!({ "provider_code": code, "tracking_number": "319823622 (LRN)" })),
    )
    .await;
    assert_eq!(again.status, 200, "the same request: {:?}", again.body);
    assert_eq!(again.id(), id);
    assert_eq!(again.body["stage"], "looking_up", "{:?}", again.body);
    let (checks, kind): (i32, Option<String>) = sqlx::query_as(
        "SELECT not_found_checks, number_type FROM shipments WHERE tracking_number = '319823622'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((checks, kind.as_deref()), (0, Some("LR")));
    let proof: Vec<String> =
        sqlx::query_scalar("SELECT proof_numbers FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(proof.is_empty(), "{proof:?}");
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (_, _, claimed) = claim(&internal).await;
    assert_eq!(
        claimed["trial_numbers"],
        json!([{ "tracking_number": "319823622", "expect": "requester", "events": 0,
                 "number_type": "LR" }])
    );
    assert_eq!(
        again.body["number_type"], "LR",
        "the request shows the kind given last"
    );

    // Hostile (review): switching kinds back and forth starts nothing more. A kind not tried
    // yet is looked up; one tried before is not.
    let not_found = || {
        sqlx::query("UPDATE shipments SET not_found_checks = 3 WHERE tracking_number = '319823622'")
            .execute(&pool)
    };
    let send = |kind: &'static str| {
        call(
            &app,
            Method::POST,
            "/v1/tracking-requests",
            Some(&user),
            Some(
                json!({ "provider_code": code, "tracking_number": format!("319823622 ({kind})") }),
            ),
        )
    };
    let checks = || {
        sqlx::query_scalar::<_, i32>(
            "SELECT not_found_checks FROM shipments WHERE tracking_number = '319823622'",
        )
        .fetch_one(&pool)
    };
    not_found().await.unwrap();
    assert_eq!(send("AWB").await.status, 200);
    assert_eq!(checks().await.unwrap(), 0, "AWB was not tried yet");
    not_found().await.unwrap();
    assert_eq!(send("LRN").await.status, 200);
    assert_eq!(checks().await.unwrap(), 3, "LR was tried before");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_unknown_proof_word_is_refused_with_422(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    let (task, token, _) = claim(&internal).await;
    for body in [
        json!({ "status": "failed", "reason": "x", "proof": "trust_me" }),
        json!({ "status": "failed", "reason": "x", "proof": "number_unknown",
                "proof_numbers": vec!["N1"; 11] }),
    ] {
        let reply = post(&internal, task, &token, "result", body).await;
        assert_eq!(reply.status, 422, "{:?}", reply.body);
    }
    // The site is untouched and the task still running.
    assert_eq!(
        site(&pool, &code).await.2.as_deref(),
        Some("https://skyking.example/")
    );
    assert_eq!(tasks(&pool, &code).await.pop().unwrap().1, "running");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proof_result_is_ignored_for_a_site_a_person_approved(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    discovery::approve(
        &pool,
        None::<&PgSecretStore>,
        &code,
        discovery::Decider { user_id: None },
        None,
    )
    .await
    .unwrap();
    finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "site_answers_anything" }),
    )
    .await;
    let (_, _, url, by, _) = site(&pool, &code).await;
    assert_eq!(url.as_deref(), Some("https://skyking.example/"));
    assert_eq!(by.as_deref(), Some("admin"));
}

// ----------------------------------------------------------------------------- requesters' logins

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_requesters_secret_is_not_released_to_an_unproven_site_that_is_not_secret_safe(
    pool: PgPool,
) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(
        &app,
        &user,
        &code,
        "SK123456",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    // A look-alike that names the courier everywhere on its page, but not strongly enough:
    // the domain is not exactly the name, and nothing on the page was seen.
    report(
        &internal,
        &[("https://skyking-tracking-now.example/", seen(false))],
    )
    .await;
    assert_eq!(held(&pool).await, [true]);
    let safe: bool = sqlx::query_scalar("SELECT site_secret_safe FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!safe);
    // The build asks for a login: there is none it may use.
    let (task, token, claimed) = claim(&internal).await;
    assert_eq!(claimed["kind"], "new_provider");
    let login = post(&internal, task, &token, "login", Value::Null).await;
    assert_eq!(login.status, 204, "{:?}", login.body);
    // A courier that answers only with a login ends plainly; nothing is sent, nobody asked.
    let reply = post(
        &internal,
        task,
        &token,
        "result",
        json!({ "status": "failed", "reason": "needs a login", "site_not_trusted": true }),
    )
    .await;
    assert_eq!(reply.status, 204);
    let (status, .., failure) = site(&pool, &code).await;
    assert_eq!(status, "failed");
    assert_eq!(
        failure.as_deref(),
        Some(discovery::SITE_NOT_TRUSTED_FAILURE)
    );
    assert_eq!(held(&pool).await, [true]);
    let request_id: Uuid = sqlx::query_scalar("SELECT id FROM tracking_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    let shown = get(&app, &format!("/v1/tracking-requests/{request_id}"), &user).await;
    assert_eq!(shown.body["stage"], "site_not_confirmed");
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .contains("your login was not sent anywhere"),
        "{:?}",
        shown.body
    );
}

/// Hostile (review of Phase 9): every signal of "secret-safe" (a domain exactly the name, a
/// Wikidata claim, the name and a form on the page) can be faked by whoever runs the site. A
/// requester's login waits for the proof, however strong the site looks.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn even_a_secret_safe_site_gets_no_secret_before_the_proof(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(
        &app,
        &user,
        &code,
        "SK123456",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    // Exactly the name, the name on its page, a tracking form, no bot wall; Wikidata too.
    let mut strong = seen(true);
    strong["sources"] = json!(["wikidata", "guess"]);
    strong["official_website"] = json!("https://skyking.example/");
    report(&internal, &[("https://skyking.example/", strong)]).await;
    let safe: bool = sqlx::query_scalar("SELECT site_secret_safe FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(safe, "kept as a hint for the admins");
    assert_eq!(held(&pool).await, [true]);
    let (task, token, _) = claim(&internal).await;
    let login = post(&internal, task, &token, "login", Value::Null).await;
    assert_eq!(login.status, 204, "{:?}", login.body);
    // A build that answers only with a login ends plainly instead of waiting for ever.
    let reply = post(
        &internal,
        task,
        &token,
        "result",
        json!({ "status": "failed", "reason": "needs a login",
                "needs_login": { "kinds": ["api_key"] } }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, .., failure) = site(&pool, &code).await;
    assert_eq!(status, "failed");
    assert_eq!(
        failure.as_deref(),
        Some(discovery::SITE_NOT_TRUSTED_FAILURE)
    );
    assert_eq!(held(&pool).await, [true]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_bot_wall_or_a_missing_name_on_the_page_keeps_the_secret_held(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    for (name, evidence) in [
        ("Sky King", {
            let mut walled = seen(true);
            walled["bot_wall"] = json!("cloudflare");
            walled
        }),
        ("Blue Kite", {
            let mut nameless = seen(true);
            nameless["name_on_page"] = json!(false);
            nameless
        }),
    ] {
        let (code, _, user) = added_in(&pool, &app, name, name).await;
        request(
            &app,
            &user,
            &code,
            "BK123456",
            json!({ "api_key": format!("requester-key-{code}") }),
        )
        .await;
        report(
            &internal,
            &[(&format!("https://{code}.example/"), evidence)],
        )
        .await;
        let still_held: bool = sqlx::query_scalar(
            "SELECT c.held_at IS NOT NULL FROM provider_credentials c
               JOIN providers p ON p.id = c.provider_id WHERE p.code = $1",
        )
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(still_held, "{name}");
        // The build task opened for it is not this test's.
        sqlx::query("DELETE FROM repair_tasks WHERE adapter_key = $1 AND kind = 'new_provider'")
            .bind(&code)
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_proof_releases_held_secrets_and_raises_site_chosen(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(
        &app,
        &user,
        &code,
        "SK123456",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    // Named by a web search too, not only guessed from the name (Phase 10, R1).
    let mut searched = seen(false);
    searched["sources"] = json!(["guess", "tavily"]);
    report(
        &internal,
        &[("https://track.skyking-online.example/", searched)],
    )
    .await;
    assert_eq!(held(&pool).await, [true]);
    let (task, reply) = finish(
        &internal,
        json!({ "status": "published", "commit_sha": "a".repeat(40), "summary": "built",
                "proven": true }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(held(&pool).await, [false]);
    let proven: bool =
        sqlx::query_scalar("SELECT site_proven_at IS NOT NULL FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(proven);
    let (alert_code, details): (String, Value) =
        sqlx::query_as("SELECT provider_code, details FROM alerts WHERE kind = 'site_chosen'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(alert_code, code);
    assert_eq!(details["host"], "track.skyking-online.example");
    assert_eq!(details["task_id"], json!(task));
    assert_eq!(details["held_secrets_released"], 1);
    assert!(
        details["trial"]
            .as_str()
            .unwrap()
            .contains("made-up number")
    );
    // Platform admins list it like any alert.
    let (_, platform) = common::admin(&pool, "ops@example.com").await;
    let listed = get(&app, "/v1/alerts?kind=site_chosen", &platform).await;
    assert_eq!(listed.status, 200, "{:?}", listed.body);
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);
}

// ----------------------------------------------------------------------------- admin overrides

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_admins_reject_of_a_chosen_site_moves_to_the_next_candidate(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(
        &internal,
        &[
            ("https://skyking.example/", seen(false)),
            ("https://skyking-cargo.example/", seen(false)),
        ],
    )
    .await;
    let (_, admin) = common::admin(&pool, "ops@example.com").await;
    let reply = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/discovery/reject"),
        Some(&admin),
        Some(json!({ "reason": "a reseller" })),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["next_candidate"], true);
    assert_eq!(
        site(&pool, &code).await.2.as_deref(),
        Some("https://skyking-cargo.example/")
    );
    // The admin also sees the candidates and why.
    let view = get(&app, &format!("/v1/providers/{code}/discovery"), &admin).await;
    assert_eq!(view.body["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(view.body["rejected_hosts"], json!(["skyking.example"]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_admins_reject_of_a_live_chosen_site_switches_the_courier_off(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let id = request(&app, &user, &code, "SK123456", Value::Null)
        .await
        .id();
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    // Its adapter was built, merged and deployed.
    sqlx::query(
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT $1, id, code, 'scrape', 'adapter.' || code || '.jobs' FROM providers WHERE code = $2",
    )
    .bind(Uuid::now_v7())
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(site(&pool, &code).await.0, "live");
    let outcome = discovery::reject(&pool, &code, discovery::Decider { user_id: None }, None)
        .await
        .unwrap();
    assert_eq!(outcome, discovery::Rejected::SwitchedOff);
    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM providers WHERE code = $1")
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!enabled);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'provider.site_revoked'"
        )
        .await,
        1
    );
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(shown.body["stage"], "not_available");
    // An organization's admin cannot reject (overrides are a platform admin's).
    let (_, org_admin) = common::org_admin_of(&pool, "b@acme.example.com", "Acme").await;
    let refused = call(
        &app,
        Method::POST,
        &format!("/v1/providers/{code}/discovery/reject"),
        Some(&org_admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(refused.status, 403);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_name_only_courier_is_not_built_until_a_number_arrives(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, admin, _) = added(&pool, &app, "Sky King").await;
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    assert_eq!(onboarding::open_build_tasks(&pool).await.unwrap(), 0);
    assert!(tasks(&pool, &code).await.iter().all(|t| t.0 == "discover"));
    request(&app, &admin, &code, "SK123456", Value::Null).await;
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(tasks(&pool, &code).await.pop().unwrap().0, "new_provider");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_login_asked_for_at_an_unconfirmed_site_ends_plainly_instead_of_waiting(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    for (name, body) in [
        (
            "Sky King",
            json!({ "status": "failed", "reason": "needs a login", "login_missing": true }),
        ),
        (
            "Blue Kite",
            json!({ "status": "failed", "reason": "needs a login",
                    "needs_login": { "kinds": ["api_key"] } }),
        ),
    ] {
        let (code, _, user) = added_in(&pool, &app, name, name).await;
        sqlx::query("UPDATE providers SET requires_credential = true WHERE code = $1")
            .bind(&code)
            .execute(&pool)
            .await
            .unwrap();
        request(
            &app,
            &user,
            &code,
            "BK123456",
            json!({ "api_key": format!("requester-key-{code}") }),
        )
        .await;
        report(
            &internal,
            &[(&format!("https://{code}-now.example/"), seen(false))],
        )
        .await;
        let (_, reply) = finish(&internal, body).await;
        assert_eq!(reply.status, 204, "{:?}", reply.body);
        let (status, waiting, failure, paused): (String, bool, Option<String>, bool) =
            sqlx::query_as(
                "SELECT status, waiting_for_login, build_failure, needs_login_since IS NOT NULL
                   FROM providers WHERE code = $1",
            )
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "failed", "{name}");
        assert!(
            !waiting && !paused,
            "{name}: it never waits for a login it cannot send"
        );
        assert_eq!(
            failure.as_deref(),
            Some(discovery::SITE_NOT_TRUSTED_FAILURE),
            "{name}"
        );
    }
}

/// Review of Phase 9: a build that published without its trial proving the site with a
/// requester's own number (a phone number kept private, an agent's own number) proves nothing:
/// the site stays unproven and held logins stay held.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_publish_without_the_trials_proof_does_not_prove_the_site(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(
        &app,
        &user,
        &code,
        "SK123456",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    report(&internal, &[("https://skyking.example/", seen(false))]).await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "published", "commit_sha": "a".repeat(40), "summary": "built" }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(held(&pool).await, [true]);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM providers WHERE site_proven_at IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM alerts WHERE kind = 'site_chosen'"
        )
        .await,
        0
    );
}

/// Review of Phase 9: the AI finding no tracking on a site the system chose says the candidate
/// is wrong, not that the courier has none: the next candidate is built, and the courier is
/// not marked as having no online tracking.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn no_tracking_on_an_unconfirmed_chosen_site_moves_to_the_next_candidate(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    let id = request(&app, &user, &code, "SK123456", Value::Null)
        .await
        .id();
    report(
        &internal,
        &[
            ("https://skyking.example/", seen(false)),
            ("https://skyking-cargo.example/track", seen(false)),
        ],
    )
    .await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "no tracking form on the site",
                "no_online_tracking": { "kind": "agent" } }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    let (status, _, url, by, _) = site(&pool, &code).await;
    assert_eq!(status, "building");
    assert_eq!(url.as_deref(), Some("https://skyking-cargo.example/track"));
    assert_eq!(by.as_deref(), Some("auto"));
    let build = tasks(&pool, &code).await.pop().unwrap();
    assert_eq!(build.1, "pending", "the next candidate is built at once");
    // The last candidate says the same: every site found has no tracking, so the courier has
    // none (Phase 10, B2). It is not searched for again in rounds that tell the user nothing.
    let (last, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "no tracking form on the site",
                "no_online_tracking": { "kind": "agent" } }),
    )
    .await;
    assert_eq!(reply.status, 204);
    let (status, discovery, ..) = site(&pool, &code).await;
    assert_eq!(status, "no_online_tracking");
    assert_eq!(discovery.as_deref(), Some("approved"));
    let (by, reason, recheck, round, evidence): (String, String, bool, Option<bool>, Value) =
        sqlx::query_as(
            "SELECT no_tracking_by, no_tracking_reason, recheck_at > now(), next_round_at IS NULL,
                    COALESCE(discovery_evidence, '{}'::jsonb)
               FROM providers WHERE code = $1",
        )
        .bind(&code)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(by, "agent");
    assert!(reason.contains("no tracking form on the site"), "{reason}");
    assert!(recheck, "looked at again after the configured days");
    assert_eq!(round, Some(true), "no retry round");
    assert!(
        evidence.get("proof_failed").is_none(),
        "the re-check starts a fresh round: {evidence}"
    );
    let marked: bool =
        sqlx::query_scalar("SELECT no_online_tracking FROM repair_tasks WHERE id = $1")
            .bind(last)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(marked);
    assert_eq!(
        tasks(&pool, &code).await.pop().unwrap().1,
        "failed",
        "nothing built"
    );
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &user).await;
    assert_eq!(
        shown.body["stage"], "no_online_tracking",
        "{:?}",
        shown.body
    );
    assert!(
        shown.body["message"]
            .as_str()
            .unwrap()
            .starts_with("Sky King has no online tracking."),
        "{:?}",
        shown.body
    );
}

/// Phase 10, B2: only when every candidate of the round had no tracking. One that failed for
/// another reason (no events: perhaps it was down) leaves the courier to search again.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn no_tracking_on_the_last_candidate_after_another_failure_searches_again(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    report(
        &internal,
        &[
            ("https://skyking.example/", seen(false)),
            ("https://skyking-cargo.example/track", seen(false)),
        ],
    )
    .await;
    finish(
        &internal,
        json!({ "status": "failed", "reason": "x", "proof": "no_events" }),
    )
    .await;
    let (_, reply) = finish(
        &internal,
        json!({ "status": "failed", "reason": "no tracking form on the site",
                "no_online_tracking": { "kind": "agent" } }),
    )
    .await;
    assert_eq!(reply.status, 204);
    let (status, discovery, _, _, failure) = site(&pool, &code).await;
    assert_eq!(status, "failed");
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!(failure.as_deref(), Some(SITE_NOT_FOUND_FAILURE));
}

/// Hostile (Phase 10, R1): someone registers a domain that is exactly the courier's name, runs
/// a site there and proves it with a number of their own. Found only by the guess, it gives
/// that requester a first result and is built, but no login of anybody is released to it, and
/// the admins are told it waits for their confirmation.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_site_only_the_guess_named_is_not_proven_by_its_own_requesters_number(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(
        &app,
        &user,
        &code,
        "SK123456",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    report(&internal, &[("https://skyking.example/", seen(true))]).await;
    let (task, reply) = finish(
        &internal,
        json!({ "status": "published", "commit_sha": "a".repeat(40), "summary": "built",
                "proven": true }),
    )
    .await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);
    assert_eq!(held(&pool).await, [true], "the login stays held");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM providers WHERE site_proven_at IS NOT NULL"
        )
        .await,
        0
    );
    let details: Value =
        sqlx::query_scalar("SELECT details FROM alerts WHERE kind = 'site_chosen'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(details["proven"], false);
    assert_eq!(details["task_id"], json!(task));
    assert_eq!(details["not_proven"], discovery::GUESSED_SITE_NOT_TRUSTED);
    assert!(details.get("held_secrets_released").is_none());
    // A platform admin's confirmation is what lets the login go there.
    discovery::confirm(&pool, &code, discovery::Decider { user_id: None })
        .await
        .unwrap();
    assert_eq!(held(&pool).await, [false]);
}

/// Hostile (review of Phase 9): a requester's link to a domain they registered with the
/// courier's name in it is never the site by itself. The site is searched for; the link only
/// puts first a found candidate of its domain that Wikidata (or the exact name) also names.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_requesters_link_is_only_a_hint_and_never_chosen_on_its_own(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    let internal = internal(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(
            json!({ "new_courier": true, "provider_name": "Shree Maruti Courier", "tracking_number": "SM123456",
                     "extras": { "link": "https://shreemaruticourier-track.example/t" } }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let code = reply.body["provider_code"].as_str().unwrap().to_string();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let (_, discovery, url, by, _) = site(&pool, &code).await;
    assert_eq!(discovery.as_deref(), Some("searching"));
    assert_eq!((url, by), (None, None));
    // The search does not find the requester's domain: it is not chosen.
    report(
        &internal,
        &[("https://shreemaruti.example/", {
            let mut wiki = seen(false);
            wiki["sources"] = json!(["wikidata"]);
            wiki
        })],
    )
    .await;
    let (_, _, url, ..) = site(&pool, &code).await;
    assert_eq!(url.as_deref(), Some("https://shreemaruti.example/"));
}

/// The requester's hint puts first a found candidate of its domain that Wikidata names,
/// with the link's own host; a candidate only a search engine found is not moved.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_hint_confirmed_by_wikidata_is_put_first_with_its_address(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    let internal = internal(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(
            json!({ "new_courier": true, "provider_name": "Umber Express", "tracking_number": "UE123456",
                     "extras": { "link": "https://track.umberexpress.example/parcels" } }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let code = reply.body["provider_code"].as_str().unwrap().to_string();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let keyless = || {
        let mut found = seen(false);
        found["sources"] = json!(["keyless"]);
        found
    };
    let mut wiki = seen(false);
    wiki["sources"] = json!(["wikidata"]);
    report(
        &internal,
        &[
            ("https://umber-express-parcels.example/", keyless()),
            ("https://www.umberexpress.example/", wiki),
        ],
    )
    .await;
    let (_, discovery, url, by, _) = site(&pool, &code).await;
    assert_eq!(discovery.as_deref(), Some("approved"));
    assert_eq!(by.as_deref(), Some("auto"));
    // The link's readable part: its path stays held with the link (review of Phase 4).
    assert_eq!(url.as_deref(), Some("https://track.umberexpress.example/"));
}

/// Hostile (review of Phase 9): a plain-http link is never a site a login could follow.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_plain_http_link_is_dropped(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(
            json!({ "new_courier": true, "provider_name": "Acme Cargo", "tracking_number": "AC123456",
                     "extras": { "link": "http://acmecargo.example/track" } }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let code = reply.body["provider_code"].as_str().unwrap().to_string();
    let (found, evidence): (Option<String>, Value) =
        sqlx::query_as("SELECT discovered_url, discovery_evidence FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(found, None);
    assert_eq!(evidence["dropped"][0]["why"], "not a public https address");
}

/// Review of Phase 9: a courier left waiting for an admin's approval before Phase 9 is searched
/// for again by itself (0066).
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_waiting_for_approval_before_phase_9_is_searched_again(pool: PgPool) {
    let app = app(&pool);
    let (code, ..) = added(&pool, &app, "Sky King").await;
    sqlx::query(
        "UPDATE providers SET discovery = 'waiting', discovered_url = 'https://skyking.example/'
          WHERE code = $1",
    )
    .bind(&code)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../migrations/0066_waiting_sites_searched_again.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let (status, discovery, ..) = site(&pool, &code).await;
    assert_eq!(
        (status.as_str(), discovery.as_deref()),
        ("building", Some("searching"))
    );
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    onboarding::open_build_tasks(&pool).await.unwrap();
    assert_eq!(tasks(&pool, &code).await.pop().unwrap().0, "discover");
}

/// Hostile (review of Phase 9): a search engine finding the requester's own domain is no
/// independent word: the hint does not move such a candidate first.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_hint_found_only_by_a_search_engine_is_not_put_first(pool: PgPool) {
    let (_, key) = common::org_admin(&pool, "a@example.com").await;
    let app = app(&pool);
    let internal = internal(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(
            json!({ "new_courier": true, "provider_name": "Shree Maruti Courier", "tracking_number": "SM123456",
                     "extras": { "link": "https://shreemaruticourier-track.example/t" } }),
        ),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let code = reply.body["provider_code"].as_str().unwrap().to_string();
    onboarding::open_build_tasks(&pool).await.unwrap();
    let mut keyless = seen(false);
    keyless["sources"] = json!(["keyless"]);
    report(
        &internal,
        &[
            ("https://shreemaruti.example/", seen(false)),
            ("https://shreemaruticourier-track.example/", keyless),
        ],
    )
    .await;
    let (_, _, url, ..) = site(&pool, &code).await;
    let evidence: Value =
        sqlx::query_scalar("SELECT discovery_evidence FROM providers WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        url.as_deref(),
        Some("https://shreemaruti.example/"),
        "{evidence}"
    );
}

/// Hostile (review of Phase 9): a login a requester gives after a "secret-safe" site was chosen
/// is held too, until the proof.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_login_given_after_a_secret_safe_site_was_chosen_stays_held(pool: PgPool) {
    let app = app(&pool);
    let internal = internal(&pool);
    let (code, _, user) = added(&pool, &app, "Sky King").await;
    request(&app, &user, &code, "SK123456", Value::Null).await;
    let mut strong = seen(true);
    strong["sources"] = json!(["wikidata", "guess"]);
    strong["official_website"] = json!("https://skyking.example/");
    report(&internal, &[("https://skyking.example/", strong)]).await;
    request(
        &app,
        &user,
        &code,
        "SK654321",
        json!({ "api_key": "requester-key-12345" }),
    )
    .await;
    assert_eq!(held(&pool).await, [true]);
}
