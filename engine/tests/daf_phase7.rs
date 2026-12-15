//! DAF v3 Phase 7 (M14 passive miner, M15 transport ladder; spec 14). Offline, against a mock
//! portal's journals: an endpoint becomes a candidate only after 5 stable explained runs; the
//! owner's budget (T1) lets the step shadow; 10 equal shadows over two kinds of result make it
//! promotable; T2 makes it primary; every 10th run uses the browser; 10 primary runs promote
//! it; a drifted template demotes it before its next use. Probes are refused with the switch
//! off, over budget, during a hold or a recording task, and a stop condition trips the switch.

mod common;

use axum::{Router, http::Method};
use common::{admin, call, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Handled, Sender, handle_event},
        transport, worker_tokens,
    },
    state::AppState,
    task::{
        load,
        manifest::{Manifest, TransportKind},
    },
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

fn app(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()))
}

fn internal(pool: &PgPool) -> Router {
    api::internal::router(AppState::new(pool.clone(), Config::for_tests()))
}

/// The courier manifest, with its `lookup.search` step allowed to go hybrid (a mock portal:
/// no human input on the path, read-only and sequence-neutral).
fn mock_manifest(never_direct: bool) -> Manifest {
    let mut m: Value = serde_json::from_str(courier_engine::task::courier::MANIFEST_JSON).unwrap();
    let lookup = &mut m["stages"]["lookup"];
    lookup.as_object_mut().unwrap().remove("humanInput");
    lookup["steps"]["search"]["transport"] = json!({
        "current": "browser",
        "allowed": ["browser", "hybrid:tap", "hybrid:inpage", "direct"],
        "neverDirect": never_direct,
        "properties": {"readOnly": true, "sequenceNeutral": true},
    });
    load::parse(&m.to_string()).unwrap()
}

fn ask_of(job: Uuid, attempt: i32) -> transport::Ask<'static> {
    transport::Ask {
        job_id: job,
        attempt,
        stage: "lookup",
        step: "search",
        code: None,
    }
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

async fn step_state(pool: &PgPool) -> String {
    text(
        pool,
        "SELECT state FROM daf_transport_steps WHERE task_key = 'dummy'",
    )
    .await
}

fn fp(seed: u32) -> String {
    format!("h:{seed:08x}")
}

/// One run's journal of the mock portal: a form page whose answer carries a token, then the
/// search with the tracking number and that token (fingerprints differ from run to run).
/// `drift`: the search's token no longer comes from the form's answer (same fields, another
/// template).
fn journal(run: u32, drift: bool) -> (Value, Value) {
    let number = fp(run * 1000 + 1);
    let token = fp(run * 1000 + 2);
    let sent = if drift {
        fp(run * 1000 + 3)
    } else {
        token.clone()
    };
    let fields = vec![
        json!({"name": "awb", "in": "query", "fp": number, "shape": "s:digits:10"}),
        json!({"name": "csrf", "in": "query", "fp": sent, "shape": "s:alnum:32"}),
    ];
    let lines = json!([
        {"v": 2, "seq": 1, "phase": "request", "req_id": 1, "stage": "lookup", "step": "form",
         "method": "GET", "origin": "portal.test", "path_template": "/form", "initiator": "http",
         "third_party": false, "fields": [], "shape_digest": "fn:00000000"},
        {"v": 2, "seq": 2, "phase": "response", "req_id": 1, "status": 200, "content_type": "text/html",
         "download": false, "fields": [{"name": "csrf", "in": "hidden", "fp": token}]},
        {"v": 2, "seq": 3, "phase": "request", "req_id": 3, "stage": "lookup", "step": "search",
         "method": "GET", "origin": "portal.test", "path_template": "/track", "initiator": "http",
         "third_party": false, "fields": fields, "shape_digest": "fn:aaaaaaaa"},
        {"v": 2, "seq": 4, "phase": "response", "req_id": 3, "status": 200,
         "content_type": "application/json", "download": false, "fields": []},
    ]);
    (lines, json!({"tracking_number": number}))
}

struct Run {
    plan: Option<Value>,
}

/// One lookup of the dummy courier: started, (optionally) the worker asks the plan for
/// `lookup.search`, then the result with the journal and what `report` makes of the plan.
async fn lookup(
    pool: &PgPool,
    key: &str,
    worker: &str,
    run: u32,
    ask: bool,
    drift: bool,
    report: impl Fn(&Value) -> Option<Value>,
) -> Run {
    let reply = track(&app(pool), key, &format!("70000{run:05}")).await;
    let job = Uuid::parse_str(
        reply.body["latest_job"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{}", reply.body)),
    )
    .unwrap();
    let execution = Uuid::now_v7();
    let identity = json!({
        "job_id": job, "attempt": 1, "execution_id": execution, "delivery_count": 0,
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
    let handled = handle_event(
        pool,
        &envelope("job.started", identity.clone()),
        Sender::Engine,
        POLICY,
    )
    .await
    .unwrap();
    assert_eq!(handled, Handled::Processed);
    // The worker's route plans with the courier manifest (every step on the browser, see
    // `the_plan_route_answers_only_the_workers_own_running_job`); the ladder is driven with
    // the mock portal's.
    let _ = worker;
    let plan = if ask {
        let adapter = adapter(pool).await;
        let plan = transport::plan(pool, &mock_manifest(false), adapter, ask_of(job, 1))
            .await
            .unwrap()
            .unwrap();
        Some(serde_json::to_value(plan).unwrap())
    } else {
        None
    };
    let (lines, params) = journal(run, drift);
    let mut metrics = json!({"duration_ms": 200, "journal": lines, "run_params": params});
    // Without a plan, what the worker would claim anyway (a forged attempt).
    let basis = plan.clone().unwrap_or_else(|| {
        json!({"mode": "shadow", "transport": "hybrid:inpage", "endpointId": null, "budgetId": null})
    });
    if let Some(attempt) = report(&basis) {
        metrics["transport"] = json!([attempt]);
    }
    let mut result = identity;
    for (k, v) in json!({"finished_at": "2026-11-24T10:00:00.300Z", "outcome": "SUCCESS",
        "raw_response": {"content_type": "application/json", "body": {}},
        "events": [{"raw_status": "PKG_DELIVERED", "raw_description": "Delivered",
                    "occurred_at": "2026-11-24T09:45:00Z"}],
        "metrics": metrics})
    .as_object()
    .unwrap()
    {
        result[k] = v.clone();
    }
    let handled = handle_event(
        pool,
        &envelope("job.result", result),
        Sender::Engine,
        POLICY,
    )
    .await
    .unwrap();
    assert_eq!(handled, Handled::Processed);
    Run { plan }
}

/// What the worker reports for a plan: the shadow equal (variant alternating), a primary ok.
fn faithful(run: u32) -> impl Fn(&Value) -> Option<Value> {
    move |plan: &Value| {
        let mode = plan["mode"].as_str().unwrap();
        let mut a = json!({"stage": "lookup", "step": "search", "transport": plan["transport"],
                           "mode": mode, "endpoint_id": plan["endpointId"], "budget_id": plan["budgetId"],
                           "precheck_ok": true, "sent": true, "dur_ms": 120, "session_after": "alive",
                           "variant": if run.is_multiple_of(2) { "found" } else { "not_found" }});
        match mode {
            "shadow" => {
                a["equivalence"] = json!("events");
                a["equal"] = json!(true);
                a["outcome"] = json!("equal");
            }
            "primary" => a["outcome"] = json!("ok"),
            _ => return None,
        }
        Some(a)
    }
}

async fn worker_token(pool: &PgPool) -> String {
    worker_tokens::issue(pool, "dummy", Some("t"))
        .await
        .unwrap()
        .unwrap()
}

async fn mined(pool: &PgPool, manifest: &Manifest) {
    transport::mine(pool, manifest, 100).await.unwrap();
}

async fn owner_post(pool: &PgPool, key: &str, path: &str, body: Value) -> common::Reply {
    call(&app(pool), Method::POST, path, Some(key), Some(body)).await
}

const BUDGET: &str = "/v1/tasks/dummy/transport/lookup/search/budget";
const DECIDE: &str = "/v1/tasks/dummy/transport/lookup/search/decide";

/// Five mined runs make the step a candidate; probing on and the owner's L1 budget.
async fn to_approved(pool: &PgPool, key: &str, worker: &str, m: &Manifest) {
    for run in 1..=5 {
        lookup(pool, key, worker, run, false, false, |_| None).await;
        mined(pool, m).await;
    }
    assert_eq!(step_state(pool).await, "candidate");
    let reply = owner_post(
        pool,
        key,
        "/v1/transport/switch",
        json!({"scope": "all", "probing": true}),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let reply = owner_post(
        pool,
        key,
        BUDGET,
        json!({"level": "L1", "total": 30, "perDay": 20, "days": 7}),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_mock_portal_step_is_promoted_to_hybrid_and_demoted_by_drift(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let (_, user_key) = user(&pool, "someone@example.com").await;
    let worker = worker_token(&pool).await;
    let m = mock_manifest(false);

    // M14: candidacy only after 5 stable, explained runs; zero traffic (the miner reads rows).
    for run in 1..=4 {
        lookup(&pool, &key, &worker, run, false, false, |_| None).await;
        mined(&pool, &m).await;
    }
    let search = "SELECT status FROM daf_endpoints WHERE step = 'search'";
    assert_eq!(text(&pool, search).await, "explained");
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_transport_steps").await,
        0
    );
    let params = text(
        &pool,
        "SELECT params::text FROM daf_endpoints WHERE step = 'search'",
    )
    .await;
    assert!(
        params.contains("\"param\"") && params.contains("token:response"),
        "{params}"
    );
    // The journals are emptied once mined; the catalogue holds no fingerprint.
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_run_journals WHERE lines <> '[]'::jsonb"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_endpoints WHERE params::text LIKE '%h:%'"
        )
        .await,
        0
    );
    lookup(&pool, &key, &worker, 5, false, false, |_| None).await;
    mined(&pool, &m).await;
    assert_eq!(text(&pool, search).await, "candidate");
    assert_eq!(step_state(&pool).await, "candidate");
    // The form step has no parameter that needs explaining but is its own endpoint.
    assert_eq!(scalar(&pool, "SELECT count(*) FROM daf_endpoints").await, 2);

    // Probing is off until a person turns it on: the browser.
    let run = lookup(&pool, &key, &worker, 6, true, false, |_| None).await;
    assert_eq!(run.plan.unwrap()["mode"], "browser");
    // Only the owner sets the switch or a budget.
    let reply = owner_post(
        &pool,
        &user_key,
        "/v1/transport/switch",
        json!({"scope": "all", "probing": true}),
    )
    .await;
    assert_eq!(reply.status, 403);
    let reply = owner_post(
        &pool,
        &key,
        "/v1/transport/switch",
        json!({"scope": "all", "probing": true}),
    )
    .await;
    assert_eq!(reply.status, 200);
    let run = lookup(&pool, &key, &worker, 7, true, false, |_| None).await;
    assert_eq!(run.plan.unwrap()["why"], "state", "no budget yet: no probe");
    // T1: direct needs the terms confirmed; an L1 budget makes it approved_shadow.
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L2", "total": 30, "perDay": 20, "days": 7}),
    )
    .await;
    assert_eq!(reply.body["error"]["code"], "terms_not_confirmed");
    let reply = owner_post(
        &pool,
        &user_key,
        BUDGET,
        json!({"level": "L1", "total": 30, "perDay": 20, "days": 7}),
    )
    .await;
    assert_eq!(reply.status, 403);
    // 14 §5: L4 (direct) needs the terms confirmed too; L2 is the in-page shadow.
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L4", "total": 30, "perDay": 20, "days": 7}),
    )
    .await;
    assert_eq!(reply.body["error"]["code"], "terms_not_confirmed");
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L3", "total": 30, "perDay": 20, "days": 7, "termsConfirmed": true}),
    )
    .await;
    assert_eq!(
        reply.status, 422,
        "L3 is a promotion, not a budget: {:?}",
        reply.body
    );
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L2", "total": 30, "perDay": 20, "days": 7, "termsConfirmed": true}),
    )
    .await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(step_state(&pool).await, "approved_shadow");

    // Shadowing: 10 equal probes over two kinds of result → promotable. L2 caps the rung at
    // hybrid:inpage, though the manifest allows direct.
    for run in 10..20 {
        let r = lookup(&pool, &key, &worker, run, true, false, faithful(run)).await;
        let plan = r.plan.unwrap();
        assert_eq!(plan["mode"], "shadow", "{plan}");
        assert_eq!(plan["transport"], "hybrid:inpage");
        mined(&pool, &m).await;
    }
    assert_eq!(step_state(&pool).await, "promotable");
    // Promotable waits for the owner: the browser.
    let r = lookup(&pool, &key, &worker, 20, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["mode"], "browser");
    // T2.
    let reply = owner_post(&pool, &user_key, DECIDE, json!({"action": "promote"})).await;
    assert_eq!(reply.status, 403);
    let reply = owner_post(&pool, &key, DECIDE, json!({"action": "promote"})).await;
    assert_eq!(
        reply.body["state"], "primary_with_fallback",
        "{:?}",
        reply.body
    );

    // Primary, with every 10th run on the browser; 10 primary runs → promoted.
    let mut modes = Vec::new();
    for run in 30..41 {
        let r = lookup(&pool, &key, &worker, run, true, false, faithful(run)).await;
        modes.push(r.plan.unwrap()["mode"].as_str().unwrap().to_string());
        mined(&pool, &m).await;
    }
    assert_eq!(
        modes.iter().filter(|m| *m == "keepalive_browser").count(),
        1,
        "{modes:?}"
    );
    assert_eq!(modes[9], "keepalive_browser");
    assert_eq!(step_state(&pool).await, "promoted");
    assert!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_transport_attempts WHERE decision = 'promoted'"
        )
        .await
            == 1
    );
    // Every attempt is a telemetry line.
    assert!(
        scalar(
            &pool,
            "SELECT count(*) FROM telemetry_events WHERE type = 'transport.attempt'"
        )
        .await
            >= 20
    );

    // Drift: the template changes; the step is demoted before its next use.
    lookup(&pool, &key, &worker, 50, false, true, |_| None).await;
    mined(&pool, &m).await;
    assert_eq!(step_state(&pool).await, "demoted");
    assert_eq!(text(&pool, search).await, "observed");
    let r = lookup(&pool, &key, &worker, 52, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["mode"], "browser");
    assert!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'transport.demoted'"
        )
        .await
            >= 1
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn probes_are_refused_and_a_stop_condition_trips_the_switch(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let worker = worker_token(&pool).await;
    let m = mock_manifest(false);
    to_approved(&pool, &key, &worker, &m).await;

    // A hold armed on the job: no probe.
    let reply = track(&app(&pool), &key, "7100000001").await;
    let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    sqlx::query("INSERT INTO daf_holds (job_id, hold_point, hold_ms, armed_by) VALUES ($1, 'before_show', 60000, gen_random_uuid())")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tracking_jobs SET status = 'PROCESSING', queue_deadline_at = NULL, execution_deadline_at = now() + interval '5 minutes' WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    let plan = transport::plan(&pool, &m, adapter(&pool).await, ask_of(job, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.why, "excluded");
    // A step asked again in the same attempt: the browser.
    let plan = transport::plan(&pool, &m, adapter(&pool).await, ask_of(job, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.why, "asked_before");
    // Another adapter's worker, or a job not running: refused.
    let other = Uuid::now_v7();
    assert_eq!(
        transport::plan(&pool, &m, other, ask_of(job, 1))
            .await
            .unwrap(),
        Err(transport::PlanError::NotYours)
    );
    assert_eq!(
        transport::plan(&pool, &m, adapter(&pool).await, ask_of(job, 2))
            .await
            .unwrap(),
        Err(transport::PlanError::NotYours)
    );

    // A forged attempt (no plan handed out for it) changes nothing.
    lookup(&pool, &key, &worker, 60, false, false, |_| None).await;
    let before = scalar(&pool, "SELECT count(*) FROM daf_transport_attempts").await;
    lookup(&pool, &key, &worker, 61, false, false, faithful(61)).await;
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_transport_attempts").await,
        before
    );

    // A stop condition on a probe: the switch trips for the courier, the step is rejected.
    let r = lookup(&pool, &key, &worker, 62, true, false, |plan| {
        let mut a = faithful(62)(plan)?;
        a["outcome"] = json!("failed");
        a["equal"] = json!(null);
        a["stop"] = json!("login_page");
        Some(a)
    })
    .await;
    assert_eq!(r.plan.unwrap()["mode"], "shadow");
    assert_eq!(step_state(&pool).await, "rejected");
    assert_eq!(
        text(
            &pool,
            "SELECT tripped FROM daf_transport_switch WHERE scope = 'dummy'"
        )
        .await,
        "lookup.search: login_page"
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'transport.switch_tripped'"
        )
        .await,
        1
    );
    let r = lookup(&pool, &key, &worker, 63, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["why"], "switch_off");
    // Only a person resets: rejected → candidate, the switch on again; a new budget is needed.
    let reply = owner_post(&pool, &key, DECIDE, json!({"action": "reset"})).await;
    assert_eq!(reply.body["state"], "candidate");
    let reply = owner_post(
        &pool,
        &key,
        "/v1/transport/switch",
        json!({"scope": "dummy", "probing": true}),
    )
    .await;
    assert_eq!(reply.status, 200);
    let r = lookup(&pool, &key, &worker, 64, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["why"], "state");

    // Over budget: a budget of one probe.
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L1", "total": 1, "perDay": 1, "days": 1}),
    )
    .await;
    assert_eq!(reply.status, 201);
    let r = lookup(&pool, &key, &worker, 65, true, false, faithful(65)).await;
    assert_eq!(r.plan.unwrap()["mode"], "shadow");
    let r = lookup(&pool, &key, &worker, 66, true, false, faithful(66)).await;
    assert_eq!(r.plan.unwrap()["why"], "no_budget");

    // A mismatch demotes; a second demotion within 30 days sends it back to candidate.
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L1", "total": 5, "perDay": 5, "days": 1}),
    )
    .await;
    assert_eq!(reply.status, 201);
    let mismatch = |run: u32| {
        move |plan: &Value| {
            let mut a = faithful(run)(plan)?;
            a["equal"] = json!(false);
            a["outcome"] = json!("mismatch");
            Some(a)
        }
    };
    lookup(&pool, &key, &worker, 67, true, false, mismatch(67)).await;
    assert_eq!(step_state(&pool).await, "demoted");
    // The demotion revoked the budget.
    let r = lookup(&pool, &key, &worker, 68, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["why"], "state");
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L1", "total": 5, "perDay": 5, "days": 1}),
    )
    .await;
    assert_eq!(reply.status, 201);
    lookup(&pool, &key, &worker, 69, true, false, mismatch(69)).await;
    assert_eq!(step_state(&pool).await, "candidate");

    // A recording task: no probe.
    let reply = owner_post(
        &pool,
        &key,
        BUDGET,
        json!({"level": "L1", "total": 5, "perDay": 5, "days": 1}),
    )
    .await;
    assert_eq!(reply.status, 201);
    let reply = owner_post(&pool, &key, "/v1/tasks/dummy/lifecycle", json!({})).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let r = lookup(&pool, &key, &worker, 70, true, false, |_| None).await;
    assert_eq!(r.plan.unwrap()["why"], "excluded");
    // Banned needs the owner, and stays banned.
    let reply = owner_post(&pool, &key, DECIDE, json!({"action": "ban"})).await;
    assert_eq!(reply.body["state"], "banned");
    let reply = owner_post(&pool, &key, DECIDE, json!({"action": "promote"})).await;
    assert_eq!(reply.body["error"]["code"], "wrong_state");
}

async fn adapter(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM adapters WHERE key = 'dummy'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn ineligible_steps_and_seeded_values_never_pass(pool: PgPool) {
    // neverDirect caps the rung at hybrid; a human-input stage stays on the browser.
    assert_eq!(
        transport::allowed(&mock_manifest(true), "lookup", "search").0,
        TransportKind::HybridInpage
    );
    assert_eq!(
        transport::allowed(&mock_manifest(false), "lookup", "search").0,
        TransportKind::Direct
    );
    let courier = courier_engine::task::courier::load().unwrap();
    assert_eq!(
        transport::allowed(courier, "lookup", "search").1,
        Some("human_input")
    );
    assert_eq!(
        transport::allowed(&mock_manifest(false), "lookup", "submit_answer").1,
        Some("irreversible")
    );

    let (_, key) = admin(&pool, "owner@example.com").await;
    let worker = worker_token(&pool).await;
    let m = mock_manifest(false);
    // A secret (REDACTED) or fingerprint parameter makes the endpoint ineligible for good.
    for run in 1..=6 {
        lookup(&pool, &key, &worker, run, false, false, |_| None).await;
    }
    sqlx::query(
        "UPDATE daf_run_journals SET lines = jsonb_set(lines, '{2,fields}',
             (lines #> '{2,fields}') || '[{\"name\": \"sensor_data\", \"in\": \"body\", \"fp\": \"h:12345678\"}]'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();
    mined(&pool, &m).await;
    assert_eq!(
        text(
            &pool,
            "SELECT blocked_by FROM daf_endpoints WHERE step = 'search'"
        )
        .await,
        "fingerprint_parameter"
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM daf_transport_steps").await,
        0
    );

    // A journal line that carries a value is refused by the contract (the result is rejected).
    let reply = track(&app(&pool), &key, "7200000001").await;
    let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    let message = |journal: Value| {
        let payload = json!({
            "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "w", "adapter_key": "dummy", "adapter_version": "0.1.0",
            "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
            "outcome": "SUCCESS", "raw_response": {"content_type": "application/json", "body": {}},
            "events": [], "metrics": {"journal": journal},
        });
        json!({"message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
            "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
            "producer": "adapter-dummy@0.1.0", "payload": payload}).to_string().into_bytes()
    };
    for (bad, why) in [
        (
            json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1,
                   "fields": [{"name": "awb7200000001", "in": "query", "fp": "h:0a0b0c0d"}]}),
            "a number in a name",
        ),
        (
            json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1, "value": "7200000001"}),
            "unknown key",
        ),
        (
            json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1, "path_template": "/track/7200000001"}),
            "digits in a path",
        ),
        (
            json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1,
                "fields": [{"name": "awb", "in": "query", "fp": "7200000001"}]}),
            "a raw value as fingerprint",
        ),
    ] {
        let handled = handle_event(&pool, &message(json!([bad])), Sender::Engine, POLICY)
            .await
            .unwrap();
        assert!(
            matches!(handled, Handled::Rejected(_)),
            "{why}: {handled:?}"
        );
    }
    // The control: a well-formed line passes.
    let good = json!({"v": 2, "seq": 1, "phase": "request", "req_id": 1, "path_template": "/track/{n}",
                      "fields": [{"name": "awb", "in": "query", "fp": "h:0a0b0c0d", "shape": "s:digits:10"}]});
    let handled = handle_event(&pool, &message(json!([good])), Sender::Engine, POLICY)
        .await
        .unwrap();
    assert_eq!(handled, Handled::Processed);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_plan_route_answers_only_the_workers_own_running_job(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let worker = worker_token(&pool).await;
    let reply = track(&app(&pool), &key, "7300000001").await;
    let job = reply.body["latest_job"]["id"].as_str().unwrap().to_string();
    let body = json!({"job_id": job, "attempt": 1, "stage": "lookup", "step": "search"});
    let path = "/internal/v1/transport/plan";
    // Not running yet: refused. No token: refused.
    let reply = call(
        &internal(&pool),
        Method::POST,
        path,
        Some(&worker),
        Some(body.clone()),
    )
    .await;
    assert_eq!(reply.status, 403, "{:?}", reply.body);
    let reply = call(
        &internal(&pool),
        Method::POST,
        path,
        None,
        Some(body.clone()),
    )
    .await;
    assert_eq!(reply.status, 401);
    sqlx::query("UPDATE tracking_jobs SET status = 'PROCESSING', queue_deadline_at = NULL, execution_deadline_at = now() + interval '5 minutes' WHERE id = $1::uuid")
        .bind(&job)
        .execute(&pool)
        .await
        .unwrap();
    // The courier manifest keeps the lookup (a human-input stage) on the browser.
    let reply = call(
        &internal(&pool),
        Method::POST,
        path,
        Some(&worker),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    assert_eq!(reply.body["mode"], "browser");
    assert_eq!(reply.body["why"], "not_allowed");
    let bad = json!({"job_id": job, "attempt": 1, "stage": "Lookup!", "step": "x"});
    let reply = call(
        &internal(&pool),
        Method::POST,
        path,
        Some(&worker),
        Some(bad),
    )
    .await;
    assert_eq!(reply.status, 422, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_field_added_to_a_step_in_use_is_drift(pool: PgPool) {
    let (_, key) = admin(&pool, "owner@example.com").await;
    let worker = worker_token(&pool).await;
    let m = mock_manifest(false);
    to_approved(&pool, &key, &worker, &m).await;
    assert_eq!(step_state(&pool).await, "approved_shadow");
    // The search now sends one more field: another endpoint (its field names differ). The
    // step's own endpoint is no longer what the step does, so it is demoted.
    lookup(&pool, &key, &worker, 80, false, false, |_| None).await;
    sqlx::query(
        r#"UPDATE daf_run_journals SET lines = jsonb_set(jsonb_set(lines, '{2,fields}',
             (lines #> '{2,fields}') || '[{"name": "page", "in": "query", "fp": "h:12121212", "shape": "s:empty:0"}]'::jsonb),
             '{2,shape_digest}', '"fn:cccccccc"') WHERE mined_at IS NULL"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    mined(&pool, &m).await;
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM daf_endpoints WHERE step = 'search'"
        )
        .await,
        2
    );
    assert_eq!(step_state(&pool).await, "demoted");
    assert_eq!(
        text(&pool, "SELECT reason FROM daf_transport_steps").await,
        "drift"
    );
}
