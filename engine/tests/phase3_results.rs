//! Review_1 part 3c: a lookup brings the ETA, origin, destination and weight; places are typed;
//! the AI proposes what unmapped wordings mean and a platform admin decides.

mod common;

use axum::http::Method;
use common::{add_event, admin, app, call, get, org_admin, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    domain::ShipmentStatus,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        mapping_proposals::{self, DecideError, Proposal, Proposed},
        spend::Limits,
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

fn job_of(reply: &common::Reply) -> Uuid {
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

/// A successful lookup of `job_id` that says `shipment` about the parcel.
async fn succeed(pool: &PgPool, job_id: Uuid, raw_status: &str, shipment: Value) {
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-06T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0",
        "payload": {
            "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
            "started_at": "2026-12-06T10:00:00.100Z", "finished_at": "2026-12-06T10:00:00.300Z",
            "outcome": "SUCCESS",
            "raw_response": { "content_type": "text/plain", "body": "ok" },
            "events": [{ "raw_status": raw_status, "occurred_at": "2026-12-06T09:00:00Z",
                         "location": { "city": "Hosur", "hub_code": "HSR-7", "state": null } }],
            "shipment": shipment,
        },
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

fn in_days(days: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::days(days))
        .replace_time(time::Time::MIDNIGHT)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_details_a_lookup_brings_are_shown_and_kept_until_the_courier_says_otherwise(
    pool: PgPool,
) {
    let app = app(&pool);
    let (_, key) = user(&pool, "asha@example.com").await;
    let created = track(&app, &key, "DUMMY-D1").await;
    let id = created.id();
    let eta = in_days(3);
    succeed(
        &pool,
        job_of(&created),
        "Booked",
        json!({ "eta": eta, "weight": { "value": 1.25, "unit": "kg" },
                "origin": { "city": "Chennai", "country": "IN", "extra": "dropped", "state": null },
                "destination": { "city": "Pune", "postal_code": "411001" } }),
    )
    .await;
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(shown.status, 200, "{:?}", shown.body);
    let eta_shown = time::OffsetDateTime::parse(
        shown.body["eta"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(
        eta_shown,
        time::OffsetDateTime::parse(&eta, &time::format_description::well_known::Rfc3339).unwrap()
    );
    assert_eq!(
        shown.body["origin"],
        json!({ "city": "Chennai", "state": null, "country": "IN", "postal_code": null, "raw": null })
    );
    assert_eq!(shown.body["destination"]["postal_code"], "411001");
    assert_eq!(shown.body["weight"], json!({ "value": 1.25, "unit": "kg" }));
    assert!(shown.body.get("recipient").is_none());

    // The event's place: typed, only its known fields.
    let events = get(&app, &format!("/v1/tracking-requests/{id}/events"), &key).await;
    let location = &events.body["items"][0]["location"];
    assert_eq!(
        *location,
        json!({ "city": "Hosur", "state": null, "country": null, "postal_code": null, "raw": null }),
        "{:?}",
        events.body
    );

    // The next lookup says only the weight; a date ten years away is a misread and dropped; a
    // weight too small to keep leaves the old one.
    let refreshed = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert!(refreshed.status.is_success(), "{:?}", refreshed.body);
    let second: Uuid = sqlx::query_scalar(
        "SELECT id FROM tracking_jobs ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    succeed(
        &pool,
        second,
        "Booked",
        json!({ "eta": in_days(3650), "weight": { "value": 0.00001, "unit": "g" } }),
    )
    .await;
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(
        time::OffsetDateTime::parse(
            shown.body["eta"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339
        )
        .unwrap(),
        eta_shown
    );
    assert_eq!(shown.body["weight"], json!({ "value": 1.25, "unit": "kg" }));
    assert_eq!(shown.body["origin"]["city"], "Chennai");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_without_details_shows_none(pool: PgPool) {
    let app = app(&pool);
    let (_, key) = user(&pool, "asha@example.com").await;
    let created = track(&app, &key, "DUMMY-D2").await;
    succeed(&pool, job_of(&created), "Booked", Value::Null).await;
    let shown = get(
        &app,
        &format!("/v1/tracking-requests/{}", created.id()),
        &key,
    )
    .await;
    for field in ["eta", "origin", "destination", "weight"] {
        assert_eq!(shown.body[field], Value::Null, "{field}");
    }
}

/// Two couriers' wordings the events carry, none mapped.
async fn unmapped_wordings(pool: &PgPool) {
    let app = app(pool);
    let (_, key) = user(pool, "member@example.com").await;
    track(&app, &key, "DUMMY-W1").await;
    for raw in ["Arrived at hub", "Handed to agent"] {
        add_event(pool, "DUMMY-W1", raw, "UNKNOWN").await;
    }
}

fn proposal(raw: &str, status: Option<ShipmentStatus>, reason: &str) -> Proposal {
    Proposal {
        provider_code: "dummy".into(),
        raw_status: raw.into(),
        normalized_status: status,
        reason: Some(reason.into()),
    }
}

async fn needs_person(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar("SELECT details FROM alerts WHERE kind = 'needs_person' ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ai_proposes_and_only_an_accepted_proposal_maps(pool: PgPool) {
    unmapped_wordings(&pool).await;
    let batch = mapping_proposals::wanted(&pool, Limits::default())
        .await
        .unwrap()
        .expect("wordings");
    let wanted: Vec<_> = batch
        .wordings
        .iter()
        .map(|w| w.raw_status.as_str())
        .collect();
    assert!(wanted.contains(&"Arrived at hub") && wanted.contains(&"Handed to agent"));
    assert_eq!(batch.token_budget, mapping_proposals::BATCH_TOKENS);

    let done = mapping_proposals::propose(
        &pool,
        Some("vendor/model-x"),
        900,
        100,
        &[
            proposal(
                "Arrived at hub",
                Some(ShipmentStatus::InTransit),
                "a hub scan",
            ),
            proposal("Handed to agent", None, "cannot tell"),
            // Not a wording of the batch, UNKNOWN, and a second answer for the same wording.
            proposal("Delivered!!", Some(ShipmentStatus::Delivered), "made up"),
            proposal("Arrived at hub", Some(ShipmentStatus::Unknown), "?"),
            proposal(
                "Arrived at hub",
                Some(ShipmentStatus::Delivered),
                "again\u{202E}",
            ),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        done,
        Proposed {
            proposed: 1,
            unsure: 1,
            ignored: 3
        }
    );
    // Nothing is mapped yet; the tokens count for the platform; a person is told.
    let events: Vec<String> =
        sqlx::query_scalar("SELECT normalized_status::text FROM tracking_events")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(events.iter().all(|s| s == "UNKNOWN"));
    let used: (i64, Option<Uuid>) = sqlx::query_as(
        "SELECT (input_tokens + output_tokens)::bigint, organization_id FROM ai_usage",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(used, (1000, None));
    let told = needs_person(&pool).await;
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["reason"], "mapping_proposed");

    // Neither wording is asked about again: one waits for an admin, the AI was unsure of the other.
    assert!(
        mapping_proposals::wanted(&pool, Limits::default())
            .await
            .unwrap()
            .is_none()
    );

    // An admin accepts: the wording is mapped as 'ai' and the events follow.
    let waiting = mapping_proposals::list(&pool, "proposed", 0, 10)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].reason.as_deref(), Some("a hub scan"));
    let applied = mapping_proposals::accept(&pool, waiting[0].id, Some("admin-1".into()))
        .await
        .unwrap();
    assert_eq!(applied.events_updated, 1);
    let source: String = sqlx::query_scalar(
        "SELECT source FROM provider_status_mappings WHERE raw_status = 'Arrived at hub'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(source, "ai");
    // Decided once only.
    assert!(matches!(
        mapping_proposals::accept(&pool, waiting[0].id, None).await,
        Err(DecideError::NotWaiting)
    ));
    assert!(matches!(
        mapping_proposals::reject(&pool, waiting[0].id, None).await,
        Err(DecideError::NotWaiting)
    ));

    // A week later the unsure wording is asked about again.
    sqlx::query("UPDATE status_mapping_proposals SET created_at = now() - interval '8 days' WHERE status = 'unsure'")
        .execute(&pool)
        .await
        .unwrap();
    let again = mapping_proposals::wanted(&pool, Limits::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.wordings.len(), 1);
    assert_eq!(again.wordings[0].raw_status, "Handed to agent");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_rejected_proposal_is_not_made_again_and_a_mapped_one_cannot_be_accepted(pool: PgPool) {
    unmapped_wordings(&pool).await;
    let answers = [
        proposal("Arrived at hub", Some(ShipmentStatus::Delivered), "wrong"),
        proposal(
            "Handed to agent",
            Some(ShipmentStatus::OutForDelivery),
            "agent",
        ),
    ];
    mapping_proposals::propose(&pool, None, 0, 0, &answers)
        .await
        .unwrap();
    let waiting = mapping_proposals::list(&pool, "proposed", 0, 10)
        .await
        .unwrap();
    let id_of = |raw: &str| waiting.iter().find(|p| p.raw_status == raw).unwrap().id;
    mapping_proposals::reject(&pool, id_of("Arrived at hub"), None)
        .await
        .unwrap();
    // An admin maps the other by hand first: the AI's proposal can no longer be accepted.
    let (_, key) = admin(&pool, "ops@example.com").await;
    let reply = call(
        &app(&pool),
        Method::PUT,
        "/v1/status-mappings",
        Some(&key),
        Some(
            json!({ "provider_code": "dummy", "raw_status": "Handed to agent",
                     "normalized_status": "IN_TRANSIT" }),
        ),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert!(matches!(
        mapping_proposals::accept(&pool, id_of("Handed to agent"), None).await,
        Err(DecideError::AlreadyMapped)
    ));
    // The same answers again: nothing new.
    let done = mapping_proposals::propose(&pool, None, 0, 0, &answers)
        .await
        .unwrap();
    assert_eq!(done.proposed, 0);
    assert!(
        mapping_proposals::wanted(&pool, Limits::default())
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_hand_mapping_made_while_a_proposal_is_accepted_is_kept(pool: PgPool) {
    unmapped_wordings(&pool).await;
    let answers = [proposal(
        "Arrived at hub",
        Some(ShipmentStatus::Delivered),
        "wrong",
    )];
    mapping_proposals::propose(&pool, None, 0, 0, &answers)
        .await
        .unwrap();
    let id = mapping_proposals::list(&pool, "proposed", 0, 1)
        .await
        .unwrap()[0]
        .id;
    // A person's mapping, under way (as set_mapping_on holds it) but not yet committed.
    let mut hand = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('status_mapping:' || 'dummy' || ':' || 'Arrived at hub', 0))",
    )
    .execute(&mut *hand)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status, source)
         SELECT gen_random_uuid(), id, 'Arrived at hub', 'IN_TRANSIT', 'manual' FROM providers WHERE code = 'dummy'",
    )
    .execute(&mut *hand)
    .await
    .unwrap();
    let accepting = tokio::spawn({
        let pool = pool.clone();
        async move { mapping_proposals::accept(&pool, id, None).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !accepting.is_finished(),
        "accepting waits for the person's mapping"
    );
    hand.commit().await.unwrap();
    assert!(matches!(
        accepting.await.unwrap(),
        Err(DecideError::AlreadyMapped)
    ));
    let kept: String = sqlx::query_scalar(
        "SELECT normalized_status::text FROM provider_status_mappings WHERE raw_status = 'Arrived at hub'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, "IN_TRANSIT");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn no_batch_once_the_platforms_tokens_are_used_up_and_a_batch_gets_only_whats_left(
    pool: PgPool,
) {
    unmapped_wordings(&pool).await;
    let limits = Limits {
        tasks_per_day: 0,
        tokens_per_day: 10_000,
        tokens_per_organization_per_day: 0,
    };
    mapping_proposals::propose(&pool, None, 4000, 0, &[])
        .await
        .unwrap();
    let batch = mapping_proposals::wanted(&pool, limits)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.token_budget, 6000);
    mapping_proposals::propose(&pool, None, 6000, 0, &[])
        .await
        .unwrap();
    assert!(
        mapping_proposals::wanted(&pool, limits)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_routes_are_for_the_repair_service_and_platform_admins(pool: PgPool) {
    unmapped_wordings(&pool).await;
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let wanted = call(
        &internal,
        Method::POST,
        "/internal/v1/status-mappings/wanted",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(wanted.status, 200, "{:?}", wanted.body);
    assert_eq!(wanted.body["wordings"].as_array().unwrap().len(), 2);
    let refused = call(
        &internal,
        Method::POST,
        "/internal/v1/status-mappings/wanted",
        Some("a-wrong-token-0123456789-0123456789-abcd"),
        None,
    )
    .await;
    assert_eq!(refused.status, 401);

    let send = |body: Value| {
        let internal = internal.clone();
        async move {
            call(
                &internal,
                Method::POST,
                "/internal/v1/status-mappings/proposals",
                Some(REPAIR_TOKEN),
                Some(body),
            )
            .await
        }
    };
    let one = json!({ "provider_code": "dummy", "raw_status": "Arrived at hub",
                      "normalized_status": "IN_TRANSIT", "reason": "a hub scan" });
    for bad in [
        json!({ "input_tokens": -1, "output_tokens": 0, "proposals": [] }),
        json!({ "input_tokens": 0, "output_tokens": 0, "proposals": vec![one.clone(); 21] }),
        json!({ "input_tokens": 0, "output_tokens": 0, "proposals": [
            { "provider_code": "dummy", "raw_status": "x\u{0}", "normalized_status": null } ] }),
        json!({ "input_tokens": 0, "output_tokens": 0, "proposals": [
            { "provider_code": "dummy", "raw_status": "x", "normalized_status": "LOST" } ] }),
        json!({ "input_tokens": 0, "output_tokens": 0, "proposals": [], "cost": 1 }),
    ] {
        let reply = send(bad.clone()).await;
        assert!(
            reply.status == 422 || reply.status == 400,
            "{bad}: {:?}",
            reply.status
        );
    }
    let reply = send(
        json!({ "model": "m", "input_tokens": 10, "output_tokens": 5,
                             "proposals": [one] }),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["proposed"], 1);

    // Only platform admins see and decide.
    let public = app(&pool);
    let (_, member) = user(&pool, "m2@example.com").await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, ops) = admin(&pool, "ops@example.com").await;
    let id = mapping_proposals::list(&pool, "proposed", 0, 1)
        .await
        .unwrap()[0]
        .id;
    for key in [&member, &boss] {
        for (method, path) in [
            (Method::GET, "/v1/status-mappings/proposals".to_string()),
            (
                Method::POST,
                format!("/v1/status-mappings/proposals/{id}/accept"),
            ),
            (
                Method::POST,
                format!("/v1/status-mappings/proposals/{id}/reject"),
            ),
        ] {
            let reply = call(&public, method.clone(), &path, Some(key), None).await;
            assert_eq!(reply.status, 403, "{method} {path}");
        }
    }
    let listed = get(&public, "/v1/status-mappings/proposals", &ops).await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body["items"][0]["ai_reason"], "a hub scan");
    let bad = get(&public, "/v1/status-mappings/proposals?status=all", &ops).await;
    assert_eq!(bad.status, 422);
    let accepted = call(
        &public,
        Method::POST,
        &format!("/v1/status-mappings/proposals/{id}/accept"),
        Some(&ops),
        None,
    )
    .await;
    assert_eq!(accepted.status, 200, "{:?}", accepted.body);
    assert_eq!(accepted.body["events_updated"], 1);
    let again = call(
        &public,
        Method::POST,
        &format!("/v1/status-mappings/proposals/{id}/reject"),
        Some(&ops),
        None,
    )
    .await;
    assert_eq!(again.status, 404);
}

/// A successful lookup of `job_id` with these wordings, a day apart, and `shipment`.
async fn succeed_with(pool: &PgPool, job_id: Uuid, wordings: &[&str], shipment: Value) {
    let events: Vec<Value> = wordings
        .iter()
        .enumerate()
        .map(|(i, w)| json!({ "raw_status": w, "occurred_at": format!("2026-12-0{}T09:00:00Z", i + 1) }))
        .collect();
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-06T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-dummy@0.1.0",
        "payload": {
            "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
            "started_at": "2026-12-06T10:00:00.100Z", "finished_at": "2026-12-06T10:00:00.300Z",
            "outcome": "SUCCESS",
            "raw_response": { "content_type": "text/plain", "body": "ok" },
            "events": events,
            "shipment": shipment,
        },
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

async fn newest_job(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY created_at DESC, id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// 2026-12-10, the owner's live test of Delhivery: the basic tracking for anyone, the full
/// history after the mobile number given at booking and a code it texts there. The basic
/// result says there is more; the person asks for it afterwards, as a lookup of its own, which
/// alone may ask them, never gets the platform's login, and whose result is theirs alone: it
/// is kept on their request, never in the history every user of the number shares (review).
#[sqlx::test(migrator = "MIGRATOR")]
async fn more_details_are_offered_after_the_basic_result_and_fetched_by_a_lookup_of_their_own(
    pool: PgPool,
) {
    let app = app(&pool);
    let (_, key) = user(&pool, "asha@example.com").await;
    let (_, other) = user(&pool, "ravi@example.com").await;
    let created = track(&app, &key, "DUMMY-D2").await;
    let id = created.id();
    succeed_with(
        &pool,
        job_of(&created),
        &["Booked", "In Transit"],
        json!({ "more_details": "mobile" }),
    )
    .await;
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert_eq!(shown.body["more_details"], "mobile", "{:?}", shown.body);
    assert!(shown.body["details"].is_null());
    let theirs = track(&app, &other, "DUMMY-D2").await;
    // Their request looks the shared number up too.
    succeed_with(
        &pool,
        newest_job(&pool).await,
        &["Booked", "In Transit"],
        json!({ "more_details": "mobile" }),
    )
    .await;

    let details = format!("/v1/tracking-requests/{id}/refresh?details=true");
    let asked = call(&app, Method::POST, &details, Some(&key), None).await;
    assert_eq!(asked.status, 202, "{:?}", asked.body);
    let job = newest_job(&pool).await;
    let (wants, params, login): (bool, Value, Value) = sqlx::query_as(
        "SELECT j.wants_details, m.payload->'payload'->'params',
                COALESCE(m.payload->'payload'->'credential_ref', 'null'::jsonb)
           FROM tracking_jobs j JOIN outbox_messages m ON m.payload->'payload'->>'job_id' = j.id::text
          WHERE j.id = $1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(wants);
    assert_eq!(params, json!({ "person_waiting": true, "details": true }));
    assert!(login.is_null());
    // Asked again while it runs: said so, nothing else started.
    let again = call(&app, Method::POST, &details, Some(&key), None).await;
    assert_eq!(
        (again.status.as_u16(), again.body["error"]["code"].as_str()),
        (409, Some("lookup_running")),
        "{:?}",
        again.body
    );

    let full = ["Booked", "In Transit", "Reached Hub", "Out For Delivery"];
    succeed_with(&pool, job, &full, json!({ "more_details": "mobile" })).await;
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    let mine = shown.body["details"]["events"].as_array().unwrap();
    assert_eq!(mine.len(), 4, "{:?}", shown.body);
    assert_eq!(mine[3]["raw_status"], "Out For Delivery");
    // Nobody else sees it: not in the shared history, not on another user's request.
    let events = get(&app, &format!("/v1/tracking-requests/{id}/events"), &key).await;
    assert_eq!(
        events.body["items"].as_array().unwrap().len(),
        2,
        "{:?}",
        events.body
    );
    let other_view = get(
        &app,
        &format!("/v1/tracking-requests/{}", theirs.id()),
        &other,
    )
    .await;
    assert!(
        other_view.body["details"].is_null(),
        "{:?}",
        other_view.body
    );
    let other_events = get(
        &app,
        &format!("/v1/tracking-requests/{}/events", theirs.id()),
        &other,
    )
    .await;
    assert_eq!(other_events.body["items"].as_array().unwrap().len(), 2);

    // The next plain lookup asks nobody.
    let plain = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(plain.status, 202, "{:?}", plain.body);
    let plain_job = newest_job(&pool).await;
    let params: Value = sqlx::query_scalar(
        "SELECT payload->'payload'->'params' FROM outbox_messages WHERE payload->'payload'->>'job_id' = $1",
    )
    .bind(plain_job.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        params,
        json!({ "person_waiting": true }),
        "only a details lookup asks"
    );
    succeed_with(
        &pool,
        plain_job,
        &["Booked", "In Transit"],
        json!({ "more_details": "mobile" }),
    )
    .await;

    // At most five details lookups an hour per user and number: each may text the customer.
    for _ in 0..4 {
        let asked = call(&app, Method::POST, &details, Some(&key), None).await;
        assert_eq!(asked.status, 202, "{:?}", asked.body);
        succeed_with(
            &pool,
            newest_job(&pool).await,
            &full,
            json!({ "more_details": "mobile" }),
        )
        .await;
    }
    let limited = call(&app, Method::POST, &details, Some(&key), None).await;
    assert_eq!(
        (
            limited.status.as_u16(),
            limited.body["error"]["code"].as_str()
        ),
        (409, Some("details_limit")),
        "{:?}",
        limited.body
    );

    // The courier no longer shows more: said so, and none is asked for.
    let plain = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(plain.status, 202, "{:?}", plain.body);
    succeed_with(
        &pool,
        newest_job(&pool).await,
        &full,
        json!({ "more_details": null }),
    )
    .await;
    let shown = get(&app, &format!("/v1/tracking-requests/{id}"), &key).await;
    assert!(shown.body["more_details"].is_null(), "{:?}", shown.body);
    let refused = call(
        &app,
        Method::POST,
        &format!("/v1/tracking-requests/{}/refresh?details=true", theirs.id()),
        Some(&other),
        None,
    )
    .await;
    assert_eq!(
        (
            refused.status.as_u16(),
            refused.body["error"]["code"].as_str()
        ),
        (409, Some("no_more_details")),
        "{:?}",
        refused.body
    );
}
