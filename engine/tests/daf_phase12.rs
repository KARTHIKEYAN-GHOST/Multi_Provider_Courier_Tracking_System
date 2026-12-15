//! DAF Phase 12 (spec 12): the onboarding gates read recorded facts. G0 checks the charter
//! document, G3 the coverage map and the merge, G4 durations and single submits, G5 the
//! probation exit; and the path inventory's states (12 §4).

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

async fn path_state(pool: &PgPool, path: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT state FROM daf_path_inventory WHERE path_id = $1")
        .bind(path)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

fn failing(reply: &common::Reply) -> Vec<String> {
    reply.body["error"]["criteria"]
        .as_array()
        .unwrap_or_else(|| panic!("{:?}", reply.body))
        .iter()
        .filter(|c| c["pass"] == false)
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

async fn decide(pool: &PgPool, key: &str, id: &str, approve: &[&str]) -> common::Reply {
    call(
        &app(pool),
        Method::POST,
        &format!("/v1/explorations/{id}/decide"),
        Some(key),
        Some(json!({"approve": approve})),
    )
    .await
}

async fn synthesis(pool: &PgPool, repair: (Uuid, &str), body: Value) -> common::Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{}/synthesis", repair.0),
        Some(REPAIR_TOKEN),
        Some(repair.1),
        Some(body),
    )
    .await
}

async fn sql(pool: &PgPool, statement: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_string()))
        .execute(pool)
        .await
        .unwrap();
}

async fn to_supervised(pool: &PgPool, key: &str) {
    let (repair, token) = to_synthesising(pool, key).await;
    built(pool, (repair, &token), &["rec_one"]).await;
    step(pool, key, json!({"step": "skip_exploration"})).await;
    let reply = step(pool, key, json!({"step": "offline_passed", "ref": "ci/1"})).await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g0_needs_the_checked_document_and_keeps_it_unchanged(pool: PgPool) {
    let (admin_id, key) = admin(&pool, "owner@example.com").await;
    propose(&pool, &key).await;
    // A reference alone signs nothing any more.
    let reply = step(
        &pool,
        &key,
        json!({"step": "charter", "ref": "charter.json"}),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    let mut incomplete = charter();
    incomplete.as_object_mut().unwrap().remove("neverTouch");
    let mut other_risk = charter();
    other_risk["riskClass"] = json!("A");
    for (document, field) in [(incomplete, "charter"), (other_risk, "riskClass")] {
        let reply = step(&pool, &key, json!({"step": "charter", "charter": document})).await;
        assert_eq!(reply.status, 422);
        assert_eq!(
            reply.body["error"]["details"]["field"], field,
            "{:?}",
            reply.body
        );
    }
    assert_eq!(task_state(&pool).await, "proposed");
    // The signature is the caller's, whatever the document claims.
    let mut claimed = charter();
    claimed["approvedBy"] = json!("principal:somebody");
    let reply = step(&pool, &key, json!({"step": "charter", "charter": claimed})).await;
    assert_eq!(reply.body["state"], "recording", "{:?}", reply.body);
    let view = get(&app(&pool), "/v1/tasks/dummy/lifecycle", &key).await;
    assert_eq!(
        view.body["charter"]["approvedBy"],
        format!("principal:{admin_id}")
    );
    assert_eq!(view.body["charter"]["requestTypes"], json!(["track"]));
    for change in [
        "UPDATE daf_charters SET signed_at = now()",
        "DELETE FROM daf_charters",
    ] {
        assert!(
            sqlx::raw_sql(sqlx::AssertSqlSafe(change.to_string()))
                .execute(&pool)
                .await
                .is_err()
        );
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g3_needs_every_recording_mapped_the_build_merged_and_a_baseline(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    let offline = json!({"step": "offline_passed", "ref": "ci/1"});
    let reply = step(&pool, &key, offline.clone()).await;
    assert_eq!(failing(&reply), ["every_bundle_replayed", "build_merged"]);
    // An unmapped step is not a pass, and neither is an empty map.
    for (total, mapped) in [(5, 4), (0, 0)] {
        let reply = synthesis(
            &pool,
            (repair, &token),
            json!({"recId": "rec_one", "stepsTotal": total, "stepsMapped": mapped,
                   "actionsTotal": 12, "actionsMapped": 12}),
        )
        .await;
        assert_eq!(reply.body["passed"], false, "{:?}", reply.body);
    }
    // More mapped than there are, another task's recording, a wrong claim: nothing kept.
    let full = json!({"recId": "rec_one", "stepsTotal": 5, "stepsMapped": 5,
                      "actionsTotal": 12, "actionsMapped": 12});
    let mut over = full.clone();
    over["stepsMapped"] = json!(6);
    assert_eq!(synthesis(&pool, (repair, &token), over).await.status, 422);
    let mut unknown = full.clone();
    unknown["recId"] = json!("rec_other");
    assert_eq!(
        synthesis(&pool, (repair, &token), unknown).await.status,
        404
    );
    let stranger = Uuid::now_v7().to_string();
    assert_eq!(
        synthesis(&pool, (repair, &stranger), full.clone())
            .await
            .status,
        204
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_syntheses WHERE passed").await,
        0
    );
    built(&pool, (repair, &token), &["rec_one"]).await;
    sql(
        &pool,
        "UPDATE daf_recordings SET counts = counts - 'systemMs'",
    )
    .await;
    let reply = step(&pool, &key, offline.clone()).await;
    assert_eq!(failing(&reply), ["duration_baseline"]);
    sql(
        &pool,
        "UPDATE daf_recordings SET counts = counts || '{\"systemMs\": 4000}'",
    )
    .await;
    assert_eq!(path_state(&pool, "P-happy").await, "observed");
    let reply = step(&pool, &key, offline).await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
    assert_eq!(path_state(&pool, "P-happy").await, "scripted");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_started_before_the_charter_keeps_its_gates_and_a_stuck_one_is_recorded_again(
    pool: PgPool,
) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_synthesising(&pool, &key).await;
    // Offline replay failed: another recording, not a look at the live site.
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    let reply = step(&pool, &key, json!({"step": "rerecord"})).await;
    assert_eq!(reply.body["state"], "recording", "{:?}", reply.body);
    // The recording of the last cycle does not count.
    sql(
        &pool,
        "UPDATE daf_task_lifecycle SET state = 'offline_replay'",
    )
    .await;
    let offline = json!({"step": "offline_passed", "ref": "ci/1"});
    let reply = step(&pool, &key, offline.clone()).await;
    assert!(failing(&reply).contains(&"recordings".to_string()));
    // As a task that passed G0 before this migration: no charter, the older criteria.
    sql(
        &pool,
        "ALTER TABLE daf_charters DISABLE TRIGGER USER; DELETE FROM daf_charters;
         ALTER TABLE daf_charters ENABLE TRIGGER USER;
         UPDATE daf_recordings SET created_at = clock_timestamp()",
    )
    .await;
    let reply = step(&pool, &key, offline).await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g4_measures_the_evidence_runs(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    let mut jobs = Vec::new();
    for n in 0..4 {
        let job = completed_job(&pool, &org_key, &format!("DUMMY-OK-4{n}")).await;
        jobs.push(job);
    }
    for job in &jobs[..3] {
        assert_eq!(supervised(&pool, &key, *job, 0).await.status, 201);
    }
    // Slower than twice the recording (4 s).
    let slow = |ms: i64, job: Uuid| {
        format!(
            "UPDATE telemetry_events SET event = jsonb_set(event, '{{data,durMs}}', '{ms}')
              WHERE run_id = '{job}' AND type = 'stage.ended' AND event->>'stage' = 'lookup'"
        )
    };
    sql(&pool, "ALTER TABLE telemetry_events DISABLE TRIGGER USER").await;
    sql(&pool, &slow(8001, jobs[0])).await;
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(failing(&reply), ["stage_durations"], "{:?}", reply.body);
    sql(&pool, &slow(8000, jobs[0])).await;
    // An answer sent twice in one run.
    for seq in 1..=2 {
        sqlx::query(
            "INSERT INTO daf_submission_journal (run_id, attempt, stage, idempotency_key, seq, phase)
             VALUES ($1, 1, 'lookup', 'k:1', $2, 'intent')",
        )
        .bind(jobs[0])
        .bind(seq)
        .execute(&pool)
        .await
        .unwrap();
    }
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(failing(&reply), ["irreversible_at_most_once"]);
    // A fourth clean run: the first is no longer among the evidence.
    assert_eq!(supervised(&pool, &key, jobs[3], 0).await.status, 201);
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);
    assert_eq!(path_state(&pool, "P-happy").await, "live_proven");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn probation_ends_after_twenty_runs_with_every_defect_fixed(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let exit = json!({"step": "exit_probation"});
    let reply = step(&pool, &key, exit.clone()).await;
    assert_eq!(reply.body["error"]["code"], "wrong_state");
    sql(
        &pool,
        "UPDATE daf_task_lifecycle SET state = 'production';
         INSERT INTO daf_lifecycle_events (task_key, from_state, to_state, gate, approved_by)
         VALUES ('dummy', 'supervised', 'production', 'G4', 'program')",
    )
    .await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    let mut last = Uuid::nil();
    for n in 0..20 {
        if n == 19 {
            let reply = step(&pool, &key, exit.clone()).await;
            assert_eq!(failing(&reply), ["production_runs"], "{:?}", reply.body);
        }
        last = completed_job(&pool, &org_key, &format!("DUMMY-OK-5{n:02}")).await;
    }
    // One of them failed by the program's fault: it needs a proven, merged fix.
    sql(
        &pool,
        &format!(
            "ALTER TABLE tracking_jobs DISABLE TRIGGER USER;
             UPDATE tracking_jobs SET status = 'FAILED', outcome = NULL,
                    last_error_class = 'PARSE_ERROR' WHERE id = '{last}';
             ALTER TABLE tracking_jobs ENABLE TRIGGER USER"
        ),
    )
    .await;
    let reply = step(&pool, &key, exit.clone()).await;
    assert_eq!(
        failing(&reply),
        ["defects_without_regression"],
        "{:?}",
        reply.body
    );
    let (repair, _) = claim(&pool).await;
    sqlx::query(
        "INSERT INTO daf_repair_records (repair_id, adapter_key, handoff_keys, root_cause,
                commit_sha, fail_before_pass_after, suite_result, prevention_status)
         VALUES ($1, 'dummy', ARRAY[$2], '{\"category\": \"logic\", \"statement\": \"s\",
                 \"confidence\": \"probable\"}', 'abc1234', true, 'pass', 'V')",
    )
    .bind(repair)
    .bind(format!("{last}:1:lookup"))
    .execute(&pool)
    .await
    .unwrap();
    // Not merged yet: not in service.
    let reply = step(&pool, &key, exit.clone()).await;
    assert_eq!(failing(&reply), ["defects_without_regression"]);
    sqlx::query(
        "UPDATE repair_tasks SET status = 'published', commit_sha = 'abc1234', merged_at = now(),
                finished_at = now() WHERE id = $1",
    )
    .bind(repair)
    .execute(&pool)
    .await
    .unwrap();
    let reply = step(&pool, &key, exit.clone()).await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);
    let view = get(&app(&pool), "/v1/tasks/dummy/lifecycle", &key).await;
    assert_eq!(view.body["probation"]["passed"], true);
    // Once only; and drift makes what was proven live stale.
    assert_eq!(
        step(&pool, &key, exit).await.body["error"]["code"],
        "wrong_state"
    );
    sql(&pool, "UPDATE daf_path_inventory SET state = 'live_proven'").await;
    step(&pool, &key, json!({"step": "degrade", "ref": "digest"})).await;
    assert_eq!(path_state(&pool, "P-happy").await, "stale");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_path_moves_only_as_the_inventory_allows(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    // The writer's guess, listed and nothing more.
    let reply = synthesis(
        &pool,
        (repair, &token),
        json!({"recId": "rec_one", "stepsTotal": 1, "stepsMapped": 1, "actionsTotal": 1,
               "actionsMapped": 1, "suspected": ["P-guess", "P-happy"]}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(path_state(&pool, "P-guess").await, "hypothesised");
    assert_eq!(path_state(&pool, "P-happy").await, "observed");
    let first = ask(&pool, repair, &token, &["P-guess", "P-no"]).await;
    assert_eq!(decide(&pool, &key, &first, &["P-guess"]).await.status, 200);
    assert_eq!(path_state(&pool, "P-guess").await, "approved_to_explore");
    assert_eq!(path_state(&pool, "P-no").await, "refused");
    // The budget ends unused: only suspected again, and the task goes on.
    sql(
        &pool,
        "UPDATE daf_explorations SET requested_at = now() - interval '3 hours',
                decide_by = now() - interval '2 hours', expires_at = now() - interval '1 hour'",
    )
    .await;
    assert_eq!(lifecycle::sweep(&pool).await.unwrap(), 1);
    assert_eq!(path_state(&pool, "P-guess").await, "hypothesised");
    assert_eq!(task_state(&pool).await, "offline_replay");
    // 180 days without being seen.
    sql(
        &pool,
        "UPDATE daf_path_inventory SET state = 'live_proven', last_seen_at = now() - interval '181 days'
          WHERE path_id = 'P-happy'",
    )
    .await;
    assert_eq!(lifecycle::settle_paths(&pool).await.unwrap(), 1);
    assert_eq!(path_state(&pool, "P-happy").await, "stale");
    assert_eq!(lifecycle::settle_paths(&pool).await.unwrap(), 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_banned_path_is_never_explored_nor_scripted(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    let open = ask(&pool, repair, &token, &["P-pay"]).await;
    decide(&pool, &key, &open, &["P-pay"]).await;
    assert_eq!(task_state(&pool).await, "exploring");
    for body in [
        json!({"step": "ban_path"}),
        json!({"step": "ban_path", "pathId": "pay"}),
    ] {
        assert_eq!(step(&pool, &key, body).await.status, 422);
    }
    // The approved budget ends with the ban, and the task does not wait for it.
    let reply = step(&pool, &key, json!({"step": "ban_path", "pathId": "P-pay"})).await;
    assert_eq!(reply.body["state"], "offline_replay", "{:?}", reply.body);
    assert_eq!(path_state(&pool, "P-pay").await, "banned");
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations/{open}/actions"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({"actions": 1})),
    )
    .await;
    assert_eq!(reply.body["error"]["code"], "expired", "{:?}", reply.body);
    sql(&pool, "UPDATE daf_task_lifecycle SET state = 'production'").await;
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({"items": [{"pathId": "P-pay", "question": "q", "why": "w"}], "maxActions": 1})),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    // A recovery that walked it does not make it scriptable.
    let mut body = recording("rec_pay", "recovery", "success", &[]);
    body["pathId"] = json!("P-pay");
    post_recording(&pool, (repair, &token), body).await;
    assert_eq!(path_state(&pool, "P-pay").await, "banned");
    let reply = step(
        &pool,
        &key,
        json!({"step": "accept_fix", "repairId": repair}),
    )
    .await;
    assert_eq!(reply.body["error"]["code"], "gate_failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_charter_that_allows_no_exploration_is_kept_to(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    propose(&pool, &key).await;
    let mut document = charter();
    document["explorationStance"] = json!("none");
    step(&pool, &key, json!({"step": "charter", "charter": document})).await;
    let (repair, token) = claim(&pool).await;
    post_recording(
        &pool,
        (repair, &token),
        recording("rec_one", "first_run", "success", &[]),
    )
    .await;
    let reply = call_with_claim(
        &internal(&pool),
        Method::POST,
        &format!("/internal/v1/repairs/{repair}/explorations"),
        Some(REPAIR_TOKEN),
        Some(&token),
        Some(json!({"items": [{"pathId": "P-1", "question": "q", "why": "w"}], "maxActions": 1})),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_explorations").await,
        0
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repaired_path_seen_working_is_live_proven(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    let job = completed_job(&pool, &org_key, "DUMMY-OK-61").await;
    let (repair, token) = claim(&pool).await;
    let mut body = recording("rec_fix", "recovery", "success", &[]);
    body["pathId"] = json!("P-late");
    post_recording(&pool, (repair, &token), body).await;
    step(
        &pool,
        &key,
        json!({"step": "accept_fix", "repairId": repair}),
    )
    .await;
    assert_eq!(path_state(&pool, "P-late").await, "scripted");
    sqlx::query(
        "INSERT INTO daf_repair_records (repair_id, adapter_key, handoff_keys, root_cause,
                commit_sha, fail_before_pass_after, suite_result, prevention_status,
                first_live_proof_run_id)
         VALUES ($1, 'dummy', '{}', '{\"category\": \"logic\", \"statement\": \"s\",
                 \"confidence\": \"probable\"}', 'abc1234', true, 'pass', 'V', $2)",
    )
    .bind(repair)
    .bind(job)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(lifecycle::settle_paths(&pool).await.unwrap(), 1);
    assert_eq!(path_state(&pool, "P-late").await, "live_proven");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_never_stays_exploring_with_nothing_left_to_explore(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    let first = ask(&pool, repair, &token, &["P-first"]).await;
    let second = ask(&pool, repair, &token, &["P-second"]).await;
    decide(&pool, &key, &first, &["P-first"]).await;
    assert_eq!(task_state(&pool).await, "exploring");
    // The approved one ends while the other still waits for the owner.
    let reply = step(
        &pool,
        &key,
        json!({"step": "ban_path", "pathId": "P-first"}),
    )
    .await;
    assert_eq!(reply.body["state"], "exploring", "{:?}", reply.body);
    decide(&pool, &key, &second, &[]).await;
    assert_eq!(task_state(&pool).await, "offline_replay");
    let last = text(
        &pool,
        "SELECT from_state || '>' || to_state FROM daf_lifecycle_events ORDER BY id DESC LIMIT 1",
    )
    .await;
    assert_eq!(last, "exploring>offline_replay");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_budget_spent_too_late_ends_and_the_task_goes_on(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    let id = ask(&pool, repair, &token, &["P-late"]).await;
    decide(&pool, &key, &id, &["P-late"]).await;
    assert_eq!(task_state(&pool).await, "exploring");
    sql(
        &pool,
        "UPDATE daf_explorations SET requested_at = now() - interval '3 hours',
                decide_by = now() - interval '2 hours', expires_at = now() - interval '1 hour'",
    )
    .await;
    let claim = Uuid::parse_str(&token).unwrap();
    let used = lifecycle::use_exploration(&pool, repair, claim, id.parse().unwrap(), 1)
        .await
        .unwrap();
    assert!(used.is_err());
    assert_eq!(task_state(&pool).await, "offline_replay");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn banning_a_path_keeps_the_supervised_evidence(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    for n in 0..3 {
        let job = completed_job(&pool, &org_key, &format!("DUMMY-OK-7{n}")).await;
        assert_eq!(supervised(&pool, &key, job, 0).await.status, 201);
    }
    let reply = step(&pool, &key, json!({"step": "ban_path", "pathId": "P-x"})).await;
    assert_eq!(reply.body["state"], "supervised", "{:?}", reply.body);
    // An accepted repair changed the script: its evidence starts again.
    sql(
        &pool,
        "INSERT INTO daf_lifecycle_events (task_key, from_state, to_state, gate, criteria, approved_by, at)
         SELECT task_key, 'supervised', 'supervised', 'G6', '[]', approved_by, now() + interval '1 hour'
           FROM daf_lifecycle_events ORDER BY id DESC LIMIT 1",
    )
    .await;
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert!(failing(&reply).contains(&"clean_supervised_runs".to_string()));
    sql(
        &pool,
        "ALTER TABLE daf_lifecycle_events DISABLE TRIGGER USER",
    )
    .await;
    sql(
        &pool,
        "UPDATE daf_lifecycle_events SET gate = NULL WHERE at > now()",
    )
    .await;
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(reply.body["state"], "production", "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn g4_needs_every_request_type_the_charter_names(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    for n in 0..3 {
        let job = completed_job(&pool, &org_key, &format!("DUMMY-OK-8{n}")).await;
        assert_eq!(supervised(&pool, &key, job, 0).await.status, 201);
    }
    let job = completed_job(&pool, &org_key, "DUMMY-OK-89").await;
    let reply = call(
        &app(&pool),
        Method::POST,
        "/v1/tasks/dummy/supervised-runs",
        Some(&key),
        Some(
            json!({"jobId": job, "requestType": "pod", "agentActions": 0, "humanOverride": false,
                    "logoutVerified": true, "accepted": true}),
        ),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
    sql(&pool, "ALTER TABLE daf_charters DISABLE TRIGGER USER").await;
    sql(
        &pool,
        "UPDATE daf_charters SET charter = jsonb_set(charter, '{requestTypes}', '[\"track\", \"pod\"]')",
    )
    .await;
    let reply = step(&pool, &key, json!({"step": "promote"})).await;
    assert_eq!(failing(&reply), ["clean_supervised_runs"]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_main_path_used_every_day_is_not_stale(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    to_supervised(&pool, &key).await;
    let (_, org_key) = user(&pool, "lookups@example.com").await;
    completed_job(&pool, &org_key, "DUMMY-OK-91").await;
    sql(
        &pool,
        "UPDATE daf_path_inventory SET state = 'live_proven', last_seen_at = now() - interval '181 days'",
    )
    .await;
    assert_eq!(lifecycle::settle_paths(&pool).await.unwrap(), 0);
    assert_eq!(path_state(&pool, "P-happy").await, "live_proven");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_older_merged_build_does_not_vouch_for_the_latest(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (repair, token) = to_synthesising(&pool, &key).await;
    built(&pool, (repair, &token), &["rec_one"]).await;
    let (later, token) = claim(&pool).await;
    post_recording(
        &pool,
        (later, &token),
        recording("rec_two", "recovery", "success", &[]),
    )
    .await;
    let map = json!({"recId": "rec_two", "stepsTotal": 1, "stepsMapped": 1, "actionsTotal": 1,
                     "actionsMapped": 1});
    synthesis(&pool, (later, &token), map).await;
    step(&pool, &key, json!({"step": "skip_exploration"})).await;
    let reply = step(
        &pool,
        &key,
        json!({"step": "offline_passed", "ref": "ci/2"}),
    )
    .await;
    assert_eq!(failing(&reply), ["build_merged"]);
}
