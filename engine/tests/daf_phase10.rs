//! DAF v3 Phase 10 (03 §9.2-9.4, 13 §8 and record 9): every handoff carries a fix brief; the
//! agent queries bounded presets about its own courier only; a published repair writes its
//! repair record (root cause, fail-before/pass-after) once; the first agent-free lookup after
//! the merge is its live proof.

mod common;

use axum::{Router, http::Method};
use common::{admin, call_with_claim, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    observe::query::{self, Preset},
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        handoffs,
        repairs::{self, Finish},
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

fn master() -> MasterKey {
    MasterKey::from_hex(&"7c".repeat(32), 1).unwrap()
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

fn started(job_id: Uuid, execution_id: Uuid) -> Vec<u8> {
    envelope("job.started", identity(job_id, execution_id))
}

fn result(job_id: Uuid, execution_id: Uuid, body: Value) -> Vec<u8> {
    let mut payload = identity(job_id, execution_id);
    payload["finished_at"] = json!("2026-11-24T10:00:00.300Z");
    for (key, value) in body.as_object().unwrap() {
        payload[key] = value.clone();
    }
    envelope("job.result", payload)
}

fn failure(job_id: Uuid, execution_id: Uuid, class: &str, retryable: bool) -> Vec<u8> {
    result(
        job_id,
        execution_id,
        json!({ "outcome": "FAILURE",
                "error": { "class": class, "message": "simulated", "retryable": retryable,
                           "retry_after_ms": null } }),
    )
}

async fn handle(pool: &PgPool, body: &[u8]) -> Handled {
    handle_event(pool, body, Sender::Engine, POLICY)
        .await
        .unwrap()
}

#[allow(dead_code)]
async fn text(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn scalar(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A lookup of an organization user that is running (started by a worker).
async fn running_job(pool: &PgPool) -> (String, Uuid, Uuid, String) {
    let (_, key) = user(pool, "owner@example.com").await;
    let (_, admin_key) = admin(pool, "admin@example.com").await;
    let reply = track(&app(pool), &key, "DUMMY-OK-1").await;
    let job_id = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let execution = Uuid::now_v7();
    assert_eq!(
        handle(pool, &started(job_id, execution)).await,
        Handled::Processed
    );
    (admin_key, job_id, execution, key)
}

/// A lookup that ended with `code` (not retried): its job id and the user's key.
async fn stopped(pool: &PgPool, code: &str) -> (Uuid, String, String) {
    let (_, job_id, execution, key) = running_job(pool).await;
    assert_eq!(
        handle(pool, &failure(job_id, execution, code, false)).await,
        Handled::Processed
    );
    // A test owns the repairs: none opened by the failure itself.
    sqlx::query("DELETE FROM repair_tasks")
        .execute(pool)
        .await
        .unwrap();
    (job_id, key, code.to_string())
}

#[allow(dead_code)]
async fn events_of(pool: &PgPool, job_id: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event || COALESCE(':' || followup_count::text, '')
                      || COALESCE(':' || disposition, '')
           FROM daf_handoffs WHERE job_id = $1 ORDER BY at, id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A running repair of the dummy courier; its id and claim token.
async fn running_repair(pool: &PgPool) -> (Uuid, Uuid) {
    let (id, token) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO repair_tasks
             (id, kind, adapter_key, adapter_version, status, claim_token, claimed_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', 'running', $2, clock_timestamp())",
    )
    .bind(id)
    .bind(token)
    .execute(pool)
    .await
    .unwrap();
    (id, token)
}

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    api::internal::router(AppState::new(pool.clone(), config))
}

async fn ask(pool: &PgPool, id: Uuid, token: Uuid, body: Value) -> common::Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{id}/query"),
        Some(REPAIR_TOKEN),
        Some(&token.to_string()),
        Some(body),
    )
    .await
}

async fn publish(pool: &PgPool, id: Uuid, token: Uuid, record: Option<Value>) -> bool {
    repairs::finish(
        pool,
        id,
        token,
        &Finish::Published {
            commit_sha: SHA.into(),
            summary: "fixed".into(),
            proven: false,
            record,
        },
    )
    .await
    .unwrap()
}

fn record(confidence: &str, fbpa: bool) -> Value {
    json!({
        "rootCause": { "category": "selector_drift",
                       "statement": "The status table moved; order 1234567 shows it.",
                       "confidence": confidence, "evidenceRefs": ["failure_sample"] },
        "failBeforePassAfter": fbpa,
        "regressionTests": ["workers/tests/test_dummy_repairs.py", "/etc/passwd"],
        "scriptDigestBefore": format!("sha256:{}", "a".repeat(64)),
        "scriptDigestAfter": format!("sha256:{}", "b".repeat(64)),
        "suiteResult": "pass",
    })
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_handoff_carries_a_fix_brief_without_a_number(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    let brief: Value =
        sqlx::query_scalar("SELECT brief FROM daf_handoffs WHERE event = 'enqueued'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(brief["runId"], json!(job_id));
    assert_eq!(brief["code"], "PARSE_ERROR");
    assert_eq!(brief["divergedAt"]["stage"], "lookup");
    assert!(
        brief["evidence"]
            .as_array()
            .unwrap()
            .contains(&json!("telemetry_events")),
        "{brief}"
    );
    assert!(!brief.to_string().contains("DUMMY-OK-1"));
    // The same through the preset, logged as agent.query.
    let key = format!("{job_id}:1:lookup");
    let answer = query::run(&pool, &Preset::Brief { handoff: key })
        .await
        .unwrap();
    assert_eq!(answer["rows"][0], brief);
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'agent.query'"
        )
        .await,
        1
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_agent_queries_its_own_courier_only(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    let (id, token) = running_repair(&pool).await;
    let handoff = format!("{job_id}:1:lookup");
    let ok = ask(
        &pool,
        id,
        token,
        json!({"preset": "brief", "args": {"handoff": handoff}}),
    )
    .await;
    assert_eq!(ok.status, 200, "{:?}", ok.body);
    assert_eq!(ok.body["rows"][0]["code"], "PARSE_ERROR");
    // A run that is not the courier's: refused.
    let other = ask(
        &pool,
        id,
        token,
        json!({"preset": "run", "args": {"run": Uuid::now_v7()}}),
    )
    .await;
    assert_eq!(other.status, 404);
    // A preset the task does not list, a bad argument, a stale claim.
    assert_eq!(
        ask(&pool, id, token, json!({"preset": "sql", "args": {}}))
            .await
            .status,
        422
    );
    assert_eq!(
        ask(
            &pool,
            id,
            token,
            json!({"preset": "endpoint", "args": {"id": "x"}})
        )
        .await
        .status,
        422
    );
    assert_eq!(
        ask(
            &pool,
            id,
            Uuid::now_v7(),
            json!({"preset": "brief", "args": {"handoff": handoff}})
        )
        .await
        .status,
        404
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_published_repair_writes_its_record_once(pool: PgPool) {
    let (job_id, _, _) = stopped(&pool, "PARSE_ERROR").await;
    handoffs::monitor_once(&pool, 300).await.unwrap();
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    let (id, token) = running_repair(&pool).await;
    assert!(publish(&pool, id, token, Some(record("proven", true))).await);
    let (keys, root, tests, fbpa, status): (Vec<String>, Value, Vec<String>, bool, String) =
        sqlx::query_as(
            "SELECT handoff_keys, root_cause, regression_tests, fail_before_pass_after,
                    prevention_status FROM daf_repair_records WHERE repair_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(keys, [format!("{job_id}:1:lookup")]);
    assert_eq!(root["confidence"], "proven");
    // The statement is linted for identifiers; a test outside workers/tests is dropped.
    assert_eq!(
        root["statement"],
        "The status table moved; order [id] shows it."
    );
    assert_eq!(tests, ["workers/tests/test_dummy_repairs.py"]);
    assert!(fbpa);
    assert_eq!(status, "V");
    // Written once: no update, no delete.
    assert!(
        sqlx::query("UPDATE daf_repair_records SET suite_result = 'fail'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM daf_repair_records")
            .execute(&pool)
            .await
            .is_err()
    );
    // The repairs preset shows it.
    let answer = query::run(
        &pool,
        &Preset::Repairs {
            stage: "lookup".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(answer["rows"][0]["preventionStatus"], "V");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn proven_needs_the_failure_fixed_and_a_missing_cause_is_unproven(pool: PgPool) {
    let (id, token) = running_repair(&pool).await;
    assert!(publish(&pool, id, token, Some(record("proven", false))).await);
    let root: Value = sqlx::query_scalar("SELECT root_cause FROM daf_repair_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(root["confidence"], "probable");
    sqlx::query("DELETE FROM repair_tasks WHERE status = 'running'")
        .execute(&pool)
        .await
        .unwrap();
    let (id, token) = running_repair(&pool).await;
    assert!(publish(&pool, id, token, None).await);
    let (root, status): (Value, String) = sqlx::query_as(
        "SELECT root_cause, prevention_status FROM daf_repair_records WHERE repair_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(root["confidence"], "unproven");
    assert_eq!(root["unprovenBecause"], "no_time");
    assert_eq!(status, "N");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_first_agent_free_lookup_after_the_merge_is_the_live_proof(pool: PgPool) {
    let (_, key, _) = stopped(&pool, "PARSE_ERROR").await;
    // Another lookup, which completes with no agent after the merge.
    let reply = track(&app(&pool), &key, "DUMMY-OK-2").await;
    let job_id = Uuid::parse_str(
        reply.body["latest_job"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{:?}", reply.body)),
    )
    .unwrap();
    handoffs::monitor_once(&pool, 300).await.unwrap();
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    let (id, token) = running_repair(&pool).await;
    assert!(publish(&pool, id, token, Some(record("probable", true))).await);
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        handoffs::monitor_once(&pool, 300)
            .await
            .unwrap()
            .live_proofs,
        0
    );
    common::complete_all_jobs(&pool).await;
    let _ = job_id;
    assert_eq!(
        handoffs::monitor_once(&pool, 300)
            .await
            .unwrap()
            .live_proofs,
        1
    );
    let proof: Option<Uuid> =
        sqlx::query_scalar("SELECT first_live_proof_run_id FROM daf_repair_records")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(proof, Some(job_id));
    // Once.
    assert!(
        sqlx::query("UPDATE daf_repair_records SET first_live_proof_run_id = gen_random_uuid()")
            .execute(&pool)
            .await
            .is_err()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_record_outlives_its_repair_task(pool: PgPool) {
    let (id, token) = running_repair(&pool).await;
    assert!(publish(&pool, id, token, Some(record("probable", true))).await);
    sqlx::query("DELETE FROM repair_tasks")
        .execute(&pool)
        .await
        .unwrap();
    let linked: Option<Uuid> = sqlx::query_scalar("SELECT repair_id FROM daf_repair_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(linked, None);
    assert!(
        sqlx::query("TRUNCATE daf_repair_records")
            .execute(&pool)
            .await
            .is_err()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_agents_presets_see_its_own_courier_only(pool: PgPool) {
    sqlx::query(
        "INSERT INTO daf_repair_records (adapter_key, handoff_keys, root_cause, commit_sha,
                                         fail_before_pass_after, suite_result, prevention_status)
         VALUES ('othercourier', '{}', '{\"category\":\"logic\",\"statement\":\"x\",\"confidence\":\"probable\"}',
                 'abcdef0', false, 'pass', 'N')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let all = query::run(
        &pool,
        &Preset::Repairs {
            stage: "lookup".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(all["rows"].as_array().unwrap().len(), 1);
    let mine = query::run_for(
        &pool,
        &Preset::Repairs {
            stage: "lookup".into(),
        },
        Some("dummy"),
    )
    .await
    .unwrap();
    assert!(mine["rows"].as_array().unwrap().is_empty());
}
