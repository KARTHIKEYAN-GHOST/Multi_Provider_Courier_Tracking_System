//! Bug fixes 6a: what a repair task hands to the AI repair service.

mod common;

use common::{app, track, user, user_of};
use courier_engine::{
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::{self, Actor, PgSecretStore, login_for_repair, set_credential_for},
        crypto::MasterKey,
        events::{Sender, handle_event},
        repairs::{self, ClaimedTask},
    },
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const PAGE: &str = "<html><body><div class='new'>layout changed</div></body></html>";

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

async fn store_login(pool: &PgPool, organization: Option<Uuid>, password: &str) {
    let fields = json!({ "password": password }).as_object().unwrap().clone();
    set_credential_for(
        pool,
        &store(),
        "dummy",
        password,
        &fields,
        organization,
        Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
}

/// A lookup of `number` by the user with `key`, answered by the worker: found (with one event)
/// or unreadable.
async fn lookup(pool: &PgPool, key: &str, number: &str, found: bool) {
    let reply = track(&app(pool), key, number).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let mut payload = json!({
        "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
        "raw_response": { "content_type": "text/html", "body": PAGE },
    });
    if found {
        payload["outcome"] = json!("SUCCESS");
        payload["events"] = json!([{ "raw_status": "PKG_OUT_FOR_DELIVERY", "raw_description": "On the way",
                                     "occurred_at": "2026-11-24T09:00:00Z" }]);
        payload["metrics"] = json!({ "duration_ms": 200 });
    } else {
        payload["outcome"] = json!("FAILURE");
        payload["error"] = json!({ "class": "SCHEMA_DRIFT", "message": "no history table",
                                   "retryable": false, "retry_after_ms": null });
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    let policy = RetryPolicy {
        max_dead_letter_retries: 1,
    };
    handle_event(pool, body.as_bytes(), Sender::Engine, policy)
        .await
        .unwrap();
}

/// The samples' numbers and the trial numbers but the "failed" ones, sorted. The "failed" trial numbers
/// (Phase 8.5) come from the samples, so they keep the same scope rule: checked here too.
fn numbers(task: &ClaimedTask) -> (Vec<String>, Vec<String>) {
    let mut samples: Vec<String> = task
        .samples
        .iter()
        .map(|s| s.tracking_number.clone())
        .collect();
    for failed in task.trial_numbers.iter().filter(|n| n.expect == "failed") {
        assert!(
            samples.contains(&failed.tracking_number),
            "a failed trial number outside this claim's samples: {}",
            failed.tracking_number
        );
    }
    let mut trials: Vec<String> = task
        .trial_numbers
        .iter()
        .filter(|n| n.expect != "failed")
        .map(|n| n.tracking_number.clone())
        .collect();
    samples.sort();
    trials.sort();
    (samples, trials)
}

async fn password(pool: &PgPool, task: &ClaimedTask) -> Option<String> {
    login_for_repair(pool, &store(), task.id, task.claim_token)
        .await
        .unwrap()
        .map(|fields| fields["password"].as_str().unwrap().to_string())
}

async fn login_scope(pool: &PgPool, task: &ClaimedTask) -> Option<String> {
    sqlx::query_scalar("SELECT login_scope FROM repair_tasks WHERE id = $1")
        .bind(task.id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_is_given_only_shared_shipments_and_those_of_its_login(pool: PgPool) {
    let (_, someone) = user(&pool, "someone@example.com").await;
    let (_, key_a) = user_of(&pool, "a@a.example.com", "Org A").await;
    let (_, key_b) = user_of(&pool, "b@b.example.com", "Org B").await;
    let org_a = common::organization(&pool, "Org A").await;
    let org_b = common::organization(&pool, "Org B").await;
    store_login(&pool, Some(org_a), "org-a-secret").await;
    store_login(&pool, Some(org_b), "org-b-secret").await;

    // Found before: the numbers a repair is tried with.
    lookup(&pool, &key_a, "A-SEEN", true).await;
    lookup(&pool, &someone, "P-SEEN", true).await;
    lookup(&pool, &key_b, "B-SEEN", true).await;
    // The adapter breaks; the third shipment opens the repair.
    lookup(&pool, &someone, "P-FAIL", false).await;
    lookup(&pool, &key_a, "A-FAIL", false).await;
    lookup(&pool, &key_b, "B-FAIL", false).await;

    let task = repairs::claim(&pool).await.unwrap().expect("a repair task");
    // Both organizations failed; Org B's login is the newer one.
    assert_eq!(
        login_scope(&pool, &task).await,
        Some(format!("org:{org_b}"))
    );
    assert_eq!(
        password(&pool, &task).await.as_deref(),
        Some("org-b-secret")
    );
    // Org A's pages and numbers are not given to a repair that signs in as Org B.
    let (samples, trials) = numbers(&task);
    assert_eq!(samples, ["B-FAIL", "P-FAIL"]);
    assert_eq!(trials, ["B-SEEN", "P-SEEN"]);

    // The owner is chosen once: Org B's login revoked and a platform login stored, the claim
    // gets no login (not the platform's, which its numbers were not chosen for).
    sqlx::query("UPDATE provider_credentials SET revoked_at = now() WHERE organization_id = $1")
        .bind(org_b)
        .execute(&pool)
        .await
        .unwrap();
    store_login(&pool, None, "platform-secret").await;
    assert_eq!(password(&pool, &task).await, None);
    // Org B storing a new password: that one is given.
    store_login(&pool, Some(org_b), "org-b-new-secret").await;
    assert_eq!(
        password(&pool, &task).await.as_deref(),
        Some("org-b-new-secret")
    );
    // Org A's login, eligible too, is still not given to this claim.
    sqlx::query("UPDATE provider_credentials SET revoked_at = now() WHERE organization_id = $1")
        .bind(org_b)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(password(&pool, &task).await, None);

    // A task claimed before bug fixes 6a (no owner recorded) is given a login as before.
    sqlx::query("UPDATE repair_tasks SET login_scope = NULL WHERE id = $1")
        .bind(task.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        password(&pool, &task).await.as_deref(),
        Some("platform-secret")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_prefers_a_login_whose_own_lookups_failed(pool: PgPool) {
    let (_, someone) = user(&pool, "someone@example.com").await;
    let (_, key_a) = user_of(&pool, "a@a.example.com", "Org A").await;
    let org_a = common::organization(&pool, "Org A").await;
    store_login(&pool, None, "platform-secret").await;
    store_login(&pool, Some(org_a), "org-a-secret").await;
    lookup(&pool, &someone, "P-SEEN", true).await;
    for i in 0..3 {
        lookup(&pool, &key_a, &format!("A-FAIL-{i}"), false).await;
    }

    let task = repairs::claim(&pool).await.unwrap().expect("a repair task");
    // Only Org A's lookups failed: with the platform's login the repair saw none of them.
    assert_eq!(
        login_scope(&pool, &task).await,
        Some(format!("org:{org_a}"))
    );
    assert_eq!(
        password(&pool, &task).await.as_deref(),
        Some("org-a-secret")
    );
    let (samples, trials) = numbers(&task);
    assert_eq!(samples, ["A-FAIL-0", "A-FAIL-1", "A-FAIL-2"]);
    assert_eq!(trials, ["P-SEEN"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_without_a_login_is_given_shared_shipments_only(pool: PgPool) {
    let (_, someone) = user(&pool, "someone@example.com").await;
    let (_, key_a) = user_of(&pool, "a@a.example.com", "Org A").await;
    let org_a = common::organization(&pool, "Org A").await;
    // Org A's login, used for its shipments and then taken back.
    store_login(&pool, Some(org_a), "org-a-secret").await;
    lookup(&pool, &key_a, "A-SEEN", true).await;
    lookup(&pool, &key_a, "A-FAIL", false).await;
    credentials::revoke_credential_for(
        &pool,
        "dummy",
        Some(org_a),
        Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    lookup(&pool, &someone, "P-SEEN", true).await;
    lookup(&pool, &someone, "P-FAIL-0", false).await;
    lookup(&pool, &someone, "P-FAIL-1", false).await;

    let task = repairs::claim(&pool).await.unwrap().expect("a repair task");
    assert_eq!(login_scope(&pool, &task).await.as_deref(), Some("none"));
    assert_eq!(password(&pool, &task).await, None);
    let (samples, trials) = numbers(&task);
    assert_eq!(samples, ["P-FAIL-0", "P-FAIL-1"]);
    assert_eq!(trials, ["P-SEEN"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_owner_of_a_repairs_login_must_be_written_as_the_engine_writes_scopes(pool: PgPool) {
    for wrong in [
        "org:",
        "org:not-a-uuid",
        "ORG:0193f000-0000-7000-8000-000000000000",
        "",
        "anyone",
    ] {
        let refused = sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, status, request, login_scope)
             VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending', '{}', $1)",
        )
        .bind(wrong)
        .execute(&pool)
        .await;
        assert!(refused.is_err(), "{wrong:?} was stored");
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_couriers_build_is_tried_with_shared_shipments_only(pool: PgPool) {
    use axum::http::Method;
    // A courier the platform added: every organization may track it while it is built.
    sqlx::raw_sql(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms, status)
         VALUES (gen_random_uuid(), 'bluedart', 'Blue Dart', 'api', 20000, 900000, 30000,
                 3, 5000, 300000, 'building')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, someone) = user(&pool, "someone@example.com").await;
    let (_, key_a) = user_of(&pool, "a@a.example.com", "Org A").await;
    let org_a = common::organization(&pool, "Org A").await;
    let fields = json!({ "password": "org-a-secret" })
        .as_object()
        .unwrap()
        .clone();
    set_credential_for(
        &pool,
        &store(),
        "bluedart",
        "a",
        &fields,
        Some(org_a),
        Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    for (key, number) in [(&key_a, "A-WAITING"), (&someone, "P-WAITING")] {
        let reply = common::call(
            &app(&pool),
            Method::POST,
            "/v1/tracking-requests",
            Some(key),
            Some(json!({ "provider_code": "bluedart", "tracking_number": number })),
        )
        .await;
        assert_eq!(reply.status, 201, "{:?}", reply.body);
    }

    sqlx::raw_sql(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, request)
         VALUES (gen_random_uuid(), 'new_provider', 'bluedart', 'pending', '{}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let task = repairs::claim(&pool)
        .await
        .unwrap()
        .expect("the build task");
    assert_eq!(task.kind, "new_provider");
    // The platform added it: Org A's login is not the build's, nor are Org A's numbers.
    assert_eq!(login_scope(&pool, &task).await.as_deref(), Some("none"));
    assert_eq!(numbers(&task).1, ["P-WAITING"]);
}
