//! DAF v3 Phase 6 (M13, spec 12): a courier task's lifecycle, brokered by the Engine. A mock
//! task goes proposed -> production offline; G1 is decided again from the agent's criteria; an
//! exploration with no decision by its TTL is refused, one over its budget too; G4 refuses with
//! fewer than N clean supervised runs; a recovery's bundle adds an observed path before G6.

mod common;

use axum::{Router, http::Method};
use common::{admin, call, call_with_claim, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        lifecycle, repairs,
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
const G1: [&str; 8] = lifecycle::G1_CRITERIA;

fn state(pool: &PgPool) -> AppState {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    AppState::new(pool.clone(), config).with_secrets(PgSecretStore::new(
        MasterKey::from_hex(&"7c".repeat(32), 1).unwrap(),
    ))
}

fn app(pool: &PgPool) -> Router {
    api::router(state(pool))
}

fn internal(pool: &PgPool) -> Router {
    api::internal::router(state(pool))
}

async fn scalar(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn text(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn task_state(pool: &PgPool) -> String {
    text(
        pool,
        "SELECT state FROM daf_task_lifecycle WHERE task_key = 'dummy'",
    )
    .await
}

/// A running repair claim of the dummy courier: (repair id, claim token).
async fn claim(pool: &PgPool) -> (Uuid, String) {
    sqlx::raw_sql(
        "INSERT INTO repair_tasks (id, kind, adapter_key, status, request)
         VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending', '{}')",
    )
    .execute(pool)
    .await
    .unwrap();
    let task = repairs::claim(pool).await.unwrap().expect("the repair");
    (task.id, task.claim_token.to_string())
}

fn recording(rec: &str, purpose: &str, outcome: &str, failing: &[&str]) -> Value {
    let criteria: Vec<Value> = G1
        .iter()
        .map(|name| json!({"name": name, "pass": !failing.contains(name)}))
        .collect();
    json!({"recId": rec, "purpose": purpose, "outcome": outcome, "criteria": criteria,
           "counts": {"actions": 12, "observations": 9, "systemMs": 4000}})
}

/// The owner's charter of the dummy courier (Phase 12: G0 checks the document).
fn charter() -> Value {
    json!({
        "schemaVersion": 1, "taskId": "dummy", "goal": "Read a shipment's events.",
        "requestTypes": ["track"], "riskClass": "B", "concurrency": "parallel_safe",
        "irreversibleActions": [], "neverTouch": [], "humanInputs": [],
        "dataClasses": {"personal": ["receiver_name"]},
        "allowedOrigins": ["https://courier.example"], "explorationStance": "ask",
        "allowDirectTransport": false, "termsConfirmed": {"note": "A public tracking page."},
        "officialChannelCheck": {"done": true, "result": "none_available"},
        "credentialsStoredVia": "not_needed",
    })
}

/// What G3 needs of a build (Phase 12): its recordings mapped to handlers, and it merged.
async fn built(pool: &PgPool, repair: (Uuid, &str), recs: &[&str]) {
    for rec in recs {
        let reply = call_with_claim(
            &internal(pool),
            Method::POST,
            &format!("/internal/v1/repairs/{}/synthesis", repair.0),
            Some(REPAIR_TOKEN),
            Some(repair.1),
            Some(
                json!({"recId": rec, "stepsTotal": 5, "stepsMapped": 5, "actionsTotal": 12,
                       "actionsMapped": 12}),
            ),
        )
        .await;
        assert_eq!(reply.body["passed"], true, "{:?}", reply.body);
    }
    sqlx::query(
        "UPDATE repair_tasks SET status = 'published', commit_sha = 'abc1234def', merged_at = now(),
                finished_at = now(), verification = 'passed', verified_at = now() WHERE id = $1",
    )
    .bind(repair.0)
    .execute(pool)
    .await
    .unwrap();
}

async fn post_recording(pool: &PgPool, repair: (Uuid, &str), body: Value) -> common::Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{}/recording", repair.0),
        Some(REPAIR_TOKEN),
        Some(repair.1),
        Some(body),
    )
    .await
}

async fn step(pool: &PgPool, key: &str, body: Value) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        "/v1/tasks/dummy/lifecycle/step",
        Some(key),
        Some(body),
    )
    .await
}

async fn propose(pool: &PgPool, key: &str) {
    let reply = call(
        &app(pool),
        Method::POST,
        "/v1/tasks/dummy/lifecycle",
        Some(key),
        Some(json!({})),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
}

/// A completed lookup of the dummy courier.
async fn completed_job(pool: &PgPool, key: &str, number: &str) -> Uuid {
    // A running repair holds the courier's new lookups: the build's claim has ended by now.
    sqlx::raw_sql("UPDATE repair_tasks SET status = 'failed' WHERE status = 'running'")
        .execute(pool)
        .await
        .unwrap();
    let reply = track(&app(pool), key, number).await;
    let job_id = Uuid::parse_str(
        reply.body["latest_job"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{}", reply.body)),
    )
    .unwrap();
    let execution = Uuid::now_v7();
    let identity = json!({
        "job_id": job_id, "attempt": 1, "execution_id": execution, "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z",
    });
    let envelope = |kind: &str, payload: Value| {
        json!({"message_id": Uuid::now_v7(), "type": kind, "schema_version": "1.0",
               "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(),
               "causation_id": null, "producer": "adapter-dummy@0.1.0", "payload": payload})
        .to_string()
        .into_bytes()
    };
    let mut result = identity.clone();
    for (k, v) in json!({"finished_at": "2026-11-24T10:00:00.300Z", "outcome": "SUCCESS",
        "raw_response": {"content_type": "application/json", "body": {}},
        "events": [{"raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                    "occurred_at": "2026-11-24T09:45:00Z"}],
        "metrics": {"duration_ms": 200, "cleanup": "logout_verified"}})
    .as_object()
    .unwrap()
    {
        result[k] = v.clone();
    }
    for message in [
        envelope("job.started", identity),
        envelope("job.result", result),
    ] {
        let handled = handle_event(pool, &message, Sender::Engine, POLICY)
            .await
            .unwrap();
        assert_eq!(handled, Handled::Processed);
    }
    job_id
}

async fn supervised(pool: &PgPool, key: &str, job: Uuid, agent_actions: i32) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        "/v1/tasks/dummy/supervised-runs",
        Some(key),
        Some(
            json!({"jobId": job, "agentActions": agent_actions, "humanOverride": false,
                    "logoutVerified": true, "accepted": true}),
        ),
    )
    .await
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mock_task_goes_from_proposed_to_production_offline(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (_, user_key) = user(&pool, "someone@example.com").await;
    // Only the owner (a platform admin) moves it.
    let reply = call(
        &app(&pool),
        Method::POST,
        "/v1/tasks/dummy/lifecycle",
        Some(&user_key),
        Some(json!({})),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 403);
    propose(&pool, &key).await;
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(
        reply.body["error"]["code"], "wrong_state",
        "{:?}",
        reply.body
    );
    // G0.
    let reply = step(
        &pool,
        &key,
        json!({"step": "charter", "ref": "charter.json", "charter": charter()}),
    )
    .await;
    assert_eq!(reply.body["state"], "recording", "{:?}", reply.body);

    // G1: the program decides, from the agent's summary.
    let (repair, token) = claim(&pool).await;
    let reply = post_recording(
        &pool,
        (repair, &token),
        recording("rec_one", "first_run", "success", &[]),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["state"], "synthesising");
    // Sent again: counted once.
    let reply = post_recording(
        &pool,
        (repair, &token),
        recording("rec_one", "first_run", "success", &[]),
    )
    .await;
    assert_eq!(reply.body["state"], "synthesising");
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_recordings").await,
        1
    );

    // G2: the agent asks to explore one path; the owner approves it within its TTL.
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(
            json!({"items": [{"pathId": "P-7", "question": "What shows for a long range?",
                               "why": "The filter accepted one once."}], "maxActions": 3}),
        ),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let exploration = reply.body["exploration"].as_str().unwrap().to_string();
    let actions = |n: i32| {
        let (pool, token, exploration) = (pool.clone(), token.clone(), exploration.clone());
        async move {
            call_with_claim(
                &internal(&pool),
                Method::POST,
                &format!("/internal/v1/repairs/{repair}/explorations/{exploration}/actions"),
                Some(REPAIR_TOKEN),
                Some(&token),
                Some(json!({"actions": n})),
            )
            .await // fmt: skip
        }
    };
    // Not approved yet: no action.
    assert_eq!(actions(1).await.body["error"]["code"], "not_approved");
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/explorations/{exploration}/decide"),
        Some(&key),
        Some(json!({"approve": ["P-7"]})),
    )
    .await; // fmt: skip
    assert_eq!(reply.body["state"], "approved", "{:?}", reply.body);
    assert_eq!(task_state(&pool).await, "exploring");
    assert_eq!(actions(2).await.body["left"], 1);
    // Over its budget: refused, nothing spent.
    let reply = actions(2).await;
    assert_eq!(
        reply.body["error"]["code"], "over_budget",
        "{:?}",
        reply.body
    );
    assert_eq!(
        scalar(&pool, "SELECT actions_used::bigint FROM daf_explorations").await as i32,
        2
    );
    let mut body = recording("rec_two", "exploration", "success", &[]);
    body["explorationId"] = json!(exploration);
    let reply = post_recording(&pool, (repair, &token), body).await;
    assert_eq!(reply.body["state"], "offline_replay", "{:?}", reply.body);
    assert_eq!(
        text(
            &pool,
            "SELECT state FROM daf_path_inventory WHERE path_id = 'P-7'"
        )
        .await,
        "observed"
    );

    built(&pool, (repair, &token), &["rec_one", "rec_two"]).await;
    // G3, then G4 with fewer than three clean supervised runs: refused, criteria shown.
    let reply = step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/412"}),
    )
    .await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(
        reply.body["error"]["code"], "gate_failed",
        "{:?}",
        reply.body
    );
    assert_eq!(
        reply.body["error"]["criteria"][0]["name"],
        "clean_supervised_runs"
    );
    assert_eq!(reply.body["error"]["criteria"][0]["value"], 0);
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    let first = completed_job(&pool, &org_key, "DUMMY-OK-11").await;
    let second = completed_job(&pool, &org_key, "DUMMY-OK-12").await;
    let third = completed_job(&pool, &org_key, "DUMMY-OK-13").await;
    assert_eq!(supervised(&pool, &key, first, 0).await.status, 201);
    assert_eq!(supervised(&pool, &key, second, 0).await.status, 201);
    // The same run twice is refused.
    assert_eq!(supervised(&pool, &key, second, 0).await.status, 422);
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(
        reply.body["error"]["criteria"][0]["value"], 2,
        "{:?}",
        reply.body
    );
    assert_eq!(supervised(&pool, &key, third, 0).await.status, 201);
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);

    // Every change is an event line, an audit line and a telemetry event.
    let view = get(&app(&pool), "/v1/tasks/dummy/lifecycle", &key).await;
    assert_eq!(view.body["state"], "production");
    let gates: Vec<Value> = view.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .map(|e| e["gate"].clone())
        .collect(); // fmt: skip
    assert_eq!(
        gates,
        [
            Value::Null,
            json!("G0"),
            json!("G1"),
            json!("G2"),
            Value::Null,
            json!("G3"),
            json!("G4")
        ]
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'lifecycle.changed'"
        )
        .await,
        7
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'lifecycle.changed'"
        )
        .await,
        7
    );
    // The event lines are append-only.
    let changed = sqlx::raw_sql("UPDATE daf_lifecycle_events SET to_state = 'retired'")
        .execute(&pool)
        .await;
    assert!(changed.is_err());
    assert!(
        sqlx::raw_sql("DELETE FROM daf_lifecycle_events")
            .execute(&pool)
            .await
            .is_err()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g1_is_decided_again_and_three_failed_recordings_block_the_task(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    propose(&pool, &key).await;
    step(
        &pool,
        &key,
        json!({"step": "charter", "ref": "charter.json", "charter": charter()}),
    )
    .await;
    let (repair, token) = claim(&pool).await;
    // A missing criterion, a name twice, an unknown purpose, a bad id: refused, nothing kept.
    let mut short = recording("rec_a", "first_run", "success", &[]);
    short["criteria"].as_array_mut().unwrap().pop();
    let mut twice = recording("rec_a", "first_run", "success", &[]);
    twice["criteria"][7] = json!({"name": G1[0], "pass": true});
    for body in [
        short,
        twice,
        recording("rec_a", "audit", "success", &[]),
        recording("REC-A", "first_run", "success", &[]),
        recording("rec_a", "exploration", "success", &[]),
    ] {
        let reply = post_recording(&pool, (repair, &token), body).await;
        assert_eq!(reply.status, 422, "{:?}", reply.body);
    }
    // A claim that is not current: nothing recorded.
    let reply = post_recording(
        &pool,
        (repair, &Uuid::now_v7().to_string()),
        recording("rec_a", "first_run", "success", &[]),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 204);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_recordings").await,
        0
    );
    // A failing criterion, or a failed run, does not pass G1; the third blocks the task.
    for (n, (outcome, failing)) in [
        ("success", &["procedure_lint"][..]),
        ("failure", &[][..]),
        ("success", &["sanitiser_zero_hits"][..]),
    ]
    .iter()
    .enumerate()
    {
        let reply = post_recording(
            &pool,
            (repair, &token),
            recording(&format!("rec_f{n}"), "first_run", outcome, failing),
        )
        .await; // fmt: skip
        assert_eq!(reply.body["g1_passed"], false, "{:?}", reply.body);
    }
    assert_eq!(task_state(&pool).await, "blocked");
    let reply = step(&pool, &key, json!({"step": "unblock"})).await;
    assert_eq!(reply.body["state"], "recording");
    assert_eq!(
        scalar(
            &pool,
            "SELECT failed_recordings::bigint FROM daf_task_lifecycle"
        )
        .await as i32,
        0
    );
}

async fn to_synthesising(pool: &PgPool, key: &str) -> (Uuid, String) {
    propose(pool, key).await;
    step(
        pool,
        key,
        json!({"step": "charter", "ref": "charter.json", "charter": charter()}),
    )
    .await;
    let (repair, token) = claim(pool).await;
    let reply = post_recording(
        pool,
        (repair, &token),
        recording("rec_one", "first_run", "success", &[]),
    )
    .await;
    assert_eq!(reply.body["state"], "synthesising");
    (repair, token)
}

async fn ask(pool: &PgPool, repair: Uuid, token: &str, paths: &[&str]) -> String {
    let items: Vec<Value> = paths
        .iter()
        .map(|p| json!({"pathId": p, "question": "What then?", "why": "Seen once."}))
        .collect();
    let reply = call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations"),
        Some(REPAIR_TOKEN),
        Some(token),
        Some(json!({"items": items, "maxActions": 5, "ttlHours": 1})),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    reply.body["exploration"].as_str().unwrap().to_string()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_exploration_nobody_decided_on_in_time_is_refused(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    let late = ask(&pool, repair, &token, &["P-1", "P-2"]).await;
    let swept = ask(&pool, repair, &token, &["P-3"]).await;
    sqlx::raw_sql(
        "UPDATE daf_explorations SET requested_at = now() - interval '3 hours',
                decide_by = now() - interval '1 hour', expires_at = now() - interval '1 hour'",
    )
    .execute(&pool)
    .await
    .unwrap();
    // A late approval: refused, and recorded as expired.
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/explorations/{late}/decide"),
        Some(&key),
        Some(json!({"approve": ["P-1"]})),
    )
    .await; // fmt: skip
    assert_eq!(reply.body["error"]["code"], "expired", "{:?}", reply.body);
    assert_eq!(
        text(
            &pool,
            &format!("SELECT state FROM daf_explorations WHERE id = '{late}'")
        )
        .await,
        "expired"
    );
    // One still open: the task waits for it.
    assert_eq!(task_state(&pool).await, "synthesising");
    assert_eq!(lifecycle::sweep(&pool).await.unwrap(), 1);
    assert_eq!(
        text(
            &pool,
            &format!("SELECT state FROM daf_explorations WHERE id = '{swept}'")
        )
        .await,
        "expired"
    );
    // No decision counts as refusal: the paths are refused, the task goes on to offline replay.
    assert_eq!(task_state(&pool).await, "offline_replay");
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_path_inventory WHERE state = 'refused'"
        )
        .await,
        3
    );
    // Nothing more to sweep; an action on the expired one is refused.
    assert_eq!(lifecycle::sweep(&pool).await.unwrap(), 0);
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations/{late}/actions"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({"actions": 1})),
    )
    .await; // fmt: skip
    assert_eq!(reply.body["error"]["code"], "expired", "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_exploration_and_bad_requests_change_nothing_they_should_not(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    for body in [
        json!({"items": [], "maxActions": 3}),
        json!({"items": [{"pathId": "P-1", "question": "q", "why": "w"}], "maxActions": 51}),
        json!({"items": [{"pathId": "P-1", "question": "q", "why": "w"}], "maxActions": 3, "ttlHours": 169}),
        json!({"items": [{"pathId": "x", "question": "q", "why": "w"}], "maxActions": 3}),
        json!({"items": [{"pathId": "P-1", "question": "q", "why": "w"},
                         {"pathId": "P-1", "question": "q", "why": "w"}], "maxActions": 3}),
    ] {
        let reply = call_with_claim(
            &internal(&pool),
            Method::POST,
            &format!("/internal/v1/repairs/{repair}/explorations"),
            Some(REPAIR_TOKEN),
            Some(&token),
            Some(body),
        )
        .await; // fmt: skip
        assert_eq!(reply.status, 422, "{:?}", reply.body);
    }
    let id = ask(&pool, repair, &token, &["P-1"]).await;
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/explorations/{id}/decide"),
        Some(&key),
        Some(json!({"approve": ["P-9"]})),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 422);
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/explorations/{id}/decide"),
        Some(&key),
        Some(json!({"approve": []})),
    )
    .await; // fmt: skip
    assert_eq!(reply.body["state"], "refused");
    assert_eq!(task_state(&pool).await, "offline_replay");
    // Decided once only.
    let reply = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/explorations/{id}/decide"),
        Some(&key),
        Some(json!({"approve": ["P-1"]})),
    )
    .await; // fmt: skip
    assert_eq!(reply.body["error"]["code"], "wrong_state");
    // G3 refuses while a recording failed G1.
    sqlx::raw_sql("UPDATE daf_recordings SET g1_passed = false")
        .execute(&pool)
        .await
        .unwrap();
    let reply = step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/1"}),
    )
    .await;
    assert_eq!(
        reply.body["error"]["code"], "gate_failed",
        "{:?}",
        reply.body
    );
    assert_eq!(task_state(&pool).await, "offline_replay");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g4_counts_only_the_latest_clean_runs_and_checks_the_job(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    built(&pool, (repair, &token), &["rec_one"]).await;
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    let reply = step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/2"}),
    )
    .await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    let mut jobs = Vec::new();
    for n in 0..4 {
        jobs.push(completed_job(&pool, &org_key, &format!("DUMMY-OK-2{n}")).await);
    }
    // A job that is not completed: refused.
    sqlx::raw_sql("UPDATE repair_tasks SET status = 'failed' WHERE status = 'running'")
        .execute(&pool)
        .await
        .unwrap();
    let open = track(&app(&pool), &org_key, "DUMMY-OK-99").await;
    let open = Uuid::parse_str(open.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(supervised(&pool, &key, open, 0).await.status, 422);
    assert_eq!(supervised(&pool, &key, Uuid::now_v7(), 0).await.status, 404);
    // 12 §7.3: the job's own records count. A result without a verified logout, or a lookup
    // handed to the agent, is not recorded as clean.
    sqlx::query(
        "UPDATE adapter_execution_logs SET metrics = '{\"cleanup\": \"resource_closed\"}' WHERE job_id = $1",
    )
    .bind(jobs[0])
    .execute(&pool)
    .await
    .unwrap();
    let refused = supervised(&pool, &key, jobs[0], 0).await;
    assert_eq!(refused.status, 422);
    assert_eq!(
        refused.body["error"]["details"]["field"], "logoutVerified",
        "{:?}",
        refused.body
    );
    sqlx::query(
        "UPDATE adapter_execution_logs SET metrics = '{\"cleanup\": \"logout_verified\"}' WHERE job_id = $1",
    )
    .bind(jobs[0])
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by, code, wake_version, capabilities)
         VALUES (gen_random_uuid(), $1, 'x:1:lookup', 'enqueued', 'monitor', 'PARSE_ERROR', 1, ARRAY['inspect'])",
    )
    .bind(jobs[0])
    .execute(&pool)
    .await
    .unwrap();
    let refused = supervised(&pool, &key, jobs[0], 0).await;
    assert_eq!(
        refused.body["error"]["details"]["field"], "agentActions",
        "{:?}",
        refused.body
    );
    sqlx::raw_sql("ALTER TABLE daf_handoffs DISABLE TRIGGER USER; DELETE FROM daf_handoffs; ALTER TABLE daf_handoffs ENABLE TRIGGER USER")
        .execute(&pool)
        .await
        .unwrap();
    // Three clean, then one where the agent acted: the latest is not clean, so G4 refuses.
    for job in &jobs[..3] {
        assert_eq!(supervised(&pool, &key, *job, 0).await.status, 201);
    }
    sqlx::raw_sql("UPDATE daf_supervised_runs SET at = at - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(supervised(&pool, &key, jobs[3], 2).await.status, 201);
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(
        reply.body["error"]["criteria"][0]["value"], 0,
        "{:?}",
        reply.body
    );
    assert_eq!(task_state(&pool).await, "supervised");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_recovery_adds_an_observed_path_before_its_fix_is_accepted(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    built(&pool, (repair, &token), &["rec_one"]).await;
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/3"}),
    )
    .await;
    sqlx::raw_sql("UPDATE daf_task_lifecycle SET state = 'production'")
        .execute(&pool)
        .await
        .unwrap();
    // The first build's claim ended; a repair of the live courier is claimed.
    sqlx::raw_sql("UPDATE repair_tasks SET status = 'failed'")
        .execute(&pool)
        .await
        .unwrap();
    let (repair, token) = claim(&pool).await;
    // G6 before the recovery's bundle: no observed path, refused.
    let reply = step(
        &pool,
        &key,
        json!({"step": "accept_fix", "repairId": repair}),
    )
    .await;
    assert_eq!(
        reply.body["error"]["code"], "gate_failed",
        "{:?}",
        reply.body
    );
    let mut body = recording("rec_fix", "recovery", "success", &[]);
    body["pathId"] = json!("P-late_render");
    let reply = post_recording(&pool, (repair, &token), body).await;
    assert_eq!(reply.body["path_id"], "P-late_render", "{:?}", reply.body);
    assert_eq!(
        text(
            &pool,
            "SELECT state FROM daf_path_inventory WHERE path_id = 'P-late_render'"
        )
        .await,
        "observed"
    );
    let reply = step(
        &pool,
        &key,
        json!({"step": "accept_fix", "repairId": repair}),
    )
    .await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);
    assert_eq!(
        text(
            &pool,
            "SELECT state FROM daf_path_inventory WHERE path_id = 'P-late_render'"
        )
        .await,
        "scripted"
    );
    assert_eq!(
        text(
            &pool,
            "SELECT gate FROM daf_lifecycle_events ORDER BY id DESC LIMIT 1"
        )
        .await,
        "G6"
    );
    // Accepted once: a second accept finds no observed path.
    let reply = step(
        &pool,
        &key,
        json!({"step": "accept_fix", "repairId": repair}),
    )
    .await;
    assert_eq!(reply.body["error"]["code"], "gate_failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_second_cycle_needs_its_own_evidence_and_refusals_stay(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    // At most three explorations open at once; a refused path is never made observed again.
    for paths in [["P-1"], ["P-2"], ["P-3"]] {
        ask(&pool, repair, &token, &paths).await;
    }
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({"items": [{"pathId": "P-4", "question": "q", "why": "w"}], "maxActions": 1})),
    )
    .await; // fmt: skip
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_path_inventory WHERE state = 'refused'"
        )
        .await,
        3
    );
    built(&pool, (repair, &token), &["rec_one"]).await;
    step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/5"}),
    )
    .await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    for n in 0..3 {
        let job = completed_job(&pool, &org_key, &format!("DUMMY-OK-3{n}")).await;
        assert_eq!(supervised(&pool, &key, job, 0).await.status, 201);
    }
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);
    // Drift: degraded, then recorded again. The agent's run of the existing adapter is a
    // recovery; in `recording` it is what G1 decides on.
    step(
        &pool,
        &key,
        json!({"step": "degrade", "ref": "canary digest"}),
    )
    .await;
    let reply = step(&pool, &key, json!({"step": "rerecord"})).await;
    assert_eq!(reply.body["state"], "recording");
    let (repair, token) = claim(&pool).await;
    let mut body = recording("rec_again", "recovery", "success", &[]);
    body["pathId"] = json!("P-1");
    let reply = post_recording(&pool, (repair, &token), body).await;
    assert_eq!(reply.body["state"], "synthesising", "{:?}", reply.body);
    assert_eq!(
        text(
            &pool,
            "SELECT state FROM daf_path_inventory WHERE path_id = 'P-1'"
        )
        .await,
        "refused"
    );
    built(&pool, (repair, &token), &["rec_again"]).await;
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    let reply = step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/6"}),
    )
    .await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
    // The earlier cycle's three clean runs do not count again.
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(
        reply.body["error"]["criteria"][0]["value"], 0,
        "{:?}",
        reply.body
    );
}
