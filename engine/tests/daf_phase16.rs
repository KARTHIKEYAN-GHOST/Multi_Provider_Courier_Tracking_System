//! DAF v3 Phase 16 (spec 14): the transport ladder for any task. A step is judged by its own
//! task's definition; what is approved is what is compared, and what is compared is what is used.

mod common;

use std::path::Path;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use common::{Reply, admin, call, get, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Handled, Sender, handle_event},
        tasks, transport, worker_tokens,
    },
    state::AppState,
    task::courier,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const STEP: &str = "/v1/tasks/demo_desk/transport/read/read";

struct World {
    pool: PgPool,
    app: Router,
    internal: Router,
    key: String,
    worker: String,
    version: &'static str,
    /// What tells the adapter's files apart.
    code: &'static str,
}

/// The demo task, its step `read.read` allowed what `declared` says.
async fn world(pool: PgPool, declared: Value) -> World {
    let root = std::env::temp_dir().join(format!("ladder-{}", Uuid::now_v7()));
    let dir = root.join("demo-desk");
    std::fs::create_dir_all(&dir).unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks/demo-desk");
    let mut task: Value =
        serde_json::from_str(&std::fs::read_to_string(from.join("task.json")).unwrap()).unwrap();
    task["stages"]["read"]["steps"]["read"]["transport"] = declared;
    std::fs::write(dir.join("task.json"), task.to_string()).unwrap();
    std::fs::copy(from.join("service.json"), dir.join("service.json")).unwrap();
    let done = tasks::register(&pool, &root).await.unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(done.tasks, ["demo_desk"], "{done:?}");
    let (_, key) = admin(&pool, "owner@example.com").await;
    let worker = worker_tokens::issue(&pool, "demo_desk", Some("t"))
        .await
        .unwrap()
        .unwrap();
    let state = AppState::new(pool.clone(), Config::for_tests());
    World {
        app: api::router(state.clone()),
        internal: api::internal::router(state),
        pool,
        key,
        worker,
        version: "1.0.0",
        code: "00aa",
    }
}

fn declared() -> Value {
    json!({
        "current": "browser", "allowed": ["browser", "hybrid:tap", "hybrid:inpage"],
        "neverDirect": true, "budgetMs": 7000,
        "properties": {"readOnly": true, "sequenceNeutral": true},
    })
}

/// What a run's browser did: a script of the site's own, then the one request of the step, with
/// the person's text, a fixed value and (in `odd`) one nobody can explain.
fn journal(seed: u32, odd: bool) -> Value {
    let fp = |n: u32| format!("h:{:08x}", seed * 16 + n);
    let line = |seq: u32, initiator: &str, path: &str, fields: Value, digest: &str| {
        json!({"v": 2, "seq": seq, "phase": "request", "req_id": seq, "stage": "read", "step": "read",
               "method": "GET", "origin": "shop.test", "path_template": path, "initiator": initiator,
               "third_party": false, "fields": fields, "shape_digest": digest})
    };
    let field = |name: &str, n: u32| json!({"name": name, "in": "query", "fp": fp(n), "shape": "s:mixed:9"});
    let mut asked = vec![field("q", 1), field("lang", 2)];
    if odd {
        asked.push(field("sid", 9));
    }
    json!({
        "journal": [
            line(1, "script", "/app.js", json!([]), "fn:00000000"),
            line(2, "fetch", "/api/count", json!(asked), if odd { "fn:bbbbbbbb" } else { "fn:aaaaaaaa" }),
        ],
        "run_params": {"tracking_number": fp(0), "text": fp(1), "config.lang": fp(2)},
    })
}

impl World {
    /// A run asked for and started by its worker; with what every event of it says.
    async fn begin(&self, text: &str) -> (Uuid, Value) {
        let run = self
            .post(
                "/v1/tasks/demo-desk/runs",
                json!({"request": "summary", "inputs": {"text": text}}),
            )
            .await;
        assert_eq!(run.status, StatusCode::CREATED, "{}", run.body);
        let job: Uuid = sqlx::query_scalar(
            "SELECT j.id FROM tracking_jobs j JOIN tracking_requests r ON r.shipment_id = j.shipment_id
              WHERE r.id = $1::uuid",
        )
        .bind(run.id())
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let payload = json!({
            "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "demo", "adapter_key": "demo_desk", "adapter_version": self.version,
            "started_at": "2026-12-15T10:00:00.100Z",
        });
        self.event("job.started", &payload).await;
        (job, payload)
    }

    async fn run(&self, text: &str, seed: u32, report: impl Fn(&Value) -> Option<Value>) -> Value {
        self.run_at("/api/count", text, seed, report).await
    }

    /// One run from beginning to end: its worker's plan, then its result with the journal and
    /// what `report` says of the plan. The plan comes back.
    async fn run_at(
        &self,
        path: &str,
        text: &str,
        seed: u32,
        report: impl Fn(&Value) -> Option<Value>,
    ) -> Value {
        let (job, mut payload) = self.begin(text).await;
        let plan = self.plan(job, "read", "read").await;
        let mut metrics = journal(seed, false);
        metrics["journal"][1]["path_template"] = json!(path);
        if let Some(attempt) = report(&plan) {
            metrics["transport"] = json!([attempt]);
        }
        for (k, v) in [
            ("finished_at", json!("2026-12-15T10:00:01.300Z")),
            ("outcome", json!("SUCCESS")),
            (
                "raw_response",
                json!({"content_type": "application/json", "body": {}}),
            ),
            ("events", json!([])),
            (
                "result",
                json!({"words": 2, "characters": 9, "longest_word": "words"}),
            ),
            ("metrics", metrics),
        ] {
            payload[k] = v;
        }
        self.event("job.result", &payload).await;
        self.mine().await;
        plan
    }

    async fn event(&self, kind: &str, payload: &Value) {
        let message = json!({
            "message_id": Uuid::now_v7(), "type": kind, "schema_version": "1.0",
            "occurred_at": "2026-12-15T10:00:00Z", "correlation_id": Uuid::now_v7(),
            "causation_id": null, "producer": "adapter-demo_desk@1.0.0", "payload": payload,
        });
        let done = handle_event(
            &self.pool,
            message.to_string().as_bytes(),
            Sender::Engine,
            POLICY,
        )
        .await
        .unwrap();
        assert_eq!(done, Handled::Processed, "{kind}");
    }

    async fn plan(&self, job: Uuid, stage: &str, step: &str) -> Value {
        let body =
            json!({"job_id": job, "attempt": 1, "stage": stage, "step": step, "code": self.code});
        let path = "/internal/v1/transport/plan";
        let reply = call(
            &self.internal,
            Method::POST,
            path,
            Some(&self.worker),
            Some(body),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    }

    async fn mine(&self) {
        transport::mine(&self.pool, courier::load().unwrap(), 50)
            .await
            .unwrap();
    }

    async fn post(&self, path: &str, body: Value) -> Reply {
        call(&self.app, Method::POST, path, Some(&self.key), Some(body)).await
    }

    async fn budget(&self, level: &str) -> Reply {
        let body =
            json!({"level": level, "total": 50, "perDay": 20, "days": 7, "termsConfirmed": true});
        self.post(&format!("{STEP}/budget"), body).await
    }

    async fn step(&self) -> Value {
        let seen = get(&self.app, "/v1/transport?task=demo_desk", &self.key).await;
        assert_eq!(seen.status, StatusCode::OK, "{}", seen.body);
        seen.body["steps"][0].clone()
    }

    /// Five runs, probing on and an approval.
    async fn approved(&self, level: &str) {
        for n in 1..=5 {
            self.run(&format!("text {n}"), n, |_| None).await;
        }
        assert_eq!(
            self.step().await["state"],
            "candidate",
            "{}",
            self.step().await
        );
        let on = json!({"scope": "all", "probing": true});
        assert_eq!(
            self.post("/v1/transport/switch", on).await.status,
            StatusCode::OK
        );
        let reply = self.budget(level).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    }

    async fn shadows(&self, from: u32, how_many: u32) {
        for n in from..from + how_many {
            let plan = self.run(&format!("text {n}"), n, faithful("found")).await;
            assert_eq!(plan["mode"], "shadow", "{plan}");
        }
    }
}

/// The worker did what the plan said, and it was right.
fn faithful(variant: &'static str) -> impl Fn(&Value) -> Option<Value> {
    move |plan| {
        let mode = plan["mode"].as_str().unwrap();
        let mut a = json!({
            "stage": "read", "step": "read", "transport": plan["transport"], "mode": mode,
            "precheck_ok": true, "sent": true, "dur_ms": 100, "variant": variant,
        });
        match mode {
            "shadow" => {
                a["outcome"] = json!("equal");
                a["equal"] = json!(true);
                a["equivalence"] = json!("json");
                a["browser_ms"] = json!(900);
            }
            "primary" => a["outcome"] = json!("ok"),
            _ => return None,
        }
        Some(a)
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_general_tasks_step_climbs_by_its_own_definition(pool: PgPool) {
    let mut w = world(pool, declared()).await;
    w.approved("L2").await;
    let step = w.step().await;
    assert_eq!(step["state"], "approved_shadow");
    assert_eq!(step["transport"], "hybrid:inpage");
    assert_eq!(step["rungs"], json!(["hybrid:tap", "hybrid:inpage"]));
    // The site's own script is no second request; the fixed value is known as one.
    let seen = get(&w.app, "/v1/transport?task=demo_desk", &w.key)
        .await
        .body;
    assert_eq!(seen["endpoints"].as_array().unwrap().len(), 1, "{seen}");
    let params = seen["endpoints"][0]["params"].to_string();
    assert!(
        params.contains("\"config\"") && params.contains("\"param\""),
        "{params}"
    );

    let plan = w.run("text 10", 10, faithful("found")).await;
    assert_eq!(plan["mode"], "shadow");
    assert_eq!(plan["transport"], "hybrid:inpage");
    assert_eq!(plan["budgetMs"], 7000);
    assert_eq!(plan["sequenceNeutral"], true);
    w.shadows(11, 9).await;
    let step = w.step().await;
    assert_eq!(step["state"], "promotable", "{step}");
    assert_eq!(step["last30Days"]["browserMs"], 900);
    assert_eq!(step["last30Days"]["cheaperMs"], 100);
    assert_eq!(step["budget"]["used"], 10);
    let reply = w
        .post(&format!("{STEP}/decide"), json!({"action": "promote"}))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        w.run("text 30", 30, faithful("found")).await["mode"],
        "primary"
    );
    assert_eq!(w.step().await["primaryRuns"], 1);

    // Another version of the adapter was never compared: it is, before it is used.
    w.version = "1.0.1";
    assert_eq!(
        w.run("text 31", 31, faithful("found")).await["mode"],
        "shadow"
    );
    let step = w.step().await;
    assert_eq!(step["state"], "shadowing", "{step}");
    assert_eq!(step["shadowEqual"], 1);
    assert_eq!(step["primaryRuns"], 0);
    // So are other files that say the same version.
    w.code = "00bb";
    assert_eq!(
        w.run("text 32", 32, faithful("found")).await["mode"],
        "shadow"
    );
    assert_eq!(w.step().await["shadowEqual"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_difference_found_late_still_counts(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L2").await;
    // A run that has its probe, and is slower than the ten that make the step promotable.
    let (slow, _) = w.begin("the slow one").await;
    let plan = w.plan(slow, "read", "read").await;
    assert_eq!(plan["mode"], "shadow");
    w.shadows(10, 10).await;
    assert_eq!(w.step().await["state"], "promotable");
    let mut differs = faithful("found")(&plan).unwrap();
    differs["outcome"] = json!("mismatch");
    differs["equal"] = json!(false);
    let mut metrics = journal(50, false);
    metrics["transport"] = json!([differs]);
    let mut conn = w.pool.acquire().await.unwrap();
    transport::store(&mut conn, slow, 1, Some(&metrics))
        .await
        .unwrap();
    let step = w.step().await;
    assert_eq!(step["reason"], "mismatch", "{step}");
    assert_eq!(step["state"], "demoted");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_site_that_asks_in_another_way_can_be_approved_again(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L2").await;
    let before = w.step().await["endpointId"].clone();
    assert!(before.is_string(), "{}", w.step().await);
    // The site renames its address: five runs later that is the candidate.
    for n in 20..26 {
        w.run_at("/api/v/count", &format!("text {n}"), n, |_| None)
            .await;
    }
    let step = w.step().await;
    assert_eq!(step["state"], "candidate", "{step}");
    assert_ne!(step["endpointId"], before);
    assert_eq!(w.budget("L2").await.status, StatusCode::CREATED);
    let plan = w
        .run_at("/api/v/count", "text 30", 30, faithful("found"))
        .await;
    assert_eq!(plan["mode"], "shadow");
    assert_eq!(w.step().await["state"], "shadowing");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_without_the_approved_way_says_so(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L1").await;
    w.run("text 10", 10, |_| {
        Some(
            json!({"stage": "read", "step": "read", "transport": "browser", "mode": "shadow",
                    "precheck_ok": true, "sent": false, "dur_ms": 0, "outcome": "ok"}),
        )
    })
    .await;
    let step = w.step().await;
    assert_eq!(
        (&step["state"], &step["reason"]),
        (&json!("approved_shadow"), &json!("rung_not_written"))
    );
    assert_eq!(w.budget("L2").await.status, StatusCode::CREATED);
    assert_eq!(w.step().await["reason"], Value::Null);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_approval_is_for_one_way_and_another_starts_from_nothing(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L1").await;
    // Nothing beyond what the task allows, whatever the owner asks.
    assert_eq!(
        w.budget("L4").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    w.shadows(10, 10).await;
    let step = w.step().await;
    assert_eq!(
        (&step["state"], &step["transport"]),
        (&json!("promotable"), &json!("hybrid:tap"))
    );
    w.post(&format!("{STEP}/decide"), json!({"action": "promote"}))
        .await;
    // What is used is what was compared: the tap, though the task allows more.
    let plan = w.run("text 30", 30, faithful("found")).await;
    assert_eq!(
        (&plan["mode"], &plan["transport"]),
        (&json!("primary"), &json!("hybrid:tap"))
    );
    // The next rung is compared from nothing.
    let reply = w.budget("L2").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let step = w.step().await;
    assert_eq!(step["state"], "approved_shadow");
    assert_eq!(
        (&step["shadowEqual"], &step["inputsSeen"]),
        (&json!(0), &json!(0))
    );
    let plan = w.run("text 31", 31, faithful("found")).await;
    assert_eq!(
        (&plan["mode"], &plan["transport"]),
        (&json!("shadow"), &json!("hybrid:inpage"))
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_input_or_a_kind_never_compared_is_not_enough(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L2").await;
    for n in 10..20 {
        w.run("always this", n, faithful("found")).await;
    }
    let step = w.step().await;
    assert_eq!(
        (&step["state"], &step["inputsSeen"]),
        (&json!("shadowing"), &json!(1)),
        "{step}"
    );
    // A kind of result seen in the browser only.
    sqlx::query(
        "INSERT INTO daf_transport_attempts (job_id, task_key, stage, step, transport, mode, outcome, attempt)
         VALUES ($1, 'demo_desk', 'read', 'read', 'browser', 'browser', 'ok', '{\"variant\": \"empty\"}')",
    )
    .bind(Uuid::now_v7())
    .execute(&w.pool)
    .await
    .unwrap();
    w.run("another", 20, faithful("found")).await;
    assert_eq!(w.step().await["state"], "shadowing");
    w.run("a third", 21, faithful("empty")).await;
    assert_eq!(w.step().await["state"], "promotable");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_that_declares_nothing_never_leaves_the_browser(pool: PgPool) {
    let w = world(pool, json!({"current": "browser", "allowed": ["browser"]})).await;
    for n in 1..=6 {
        let plan = w.run(&format!("text {n}"), n, |_| None).await;
        assert_eq!(
            (&plan["mode"], &plan["why"]),
            (&json!("browser"), &json!("not_allowed"))
        );
    }
    let steps: i64 = sqlx::query_scalar("SELECT count(*) FROM daf_transport_steps")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(steps, 0);
    assert_eq!(w.budget("L2").await.status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_definition_that_takes_it_back_holds_at_once(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L2").await;
    sqlx::query("UPDATE providers SET task_definition = task_definition - 'transport' WHERE code = 'demo_desk'")
        .execute(&w.pool)
        .await
        .unwrap();
    let plan = w.run("text 10", 10, |_| None).await;
    assert_eq!(plan["why"], "not_allowed");
    let reply = w.budget("L2").await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_value_nobody_can_explain_and_a_question_to_a_person_keep_the_browser(pool: PgPool) {
    let w = world(pool, declared()).await;
    w.approved("L2").await;
    // A run that had to ask a person is never probed.
    let (_, other) = user(&w.pool, "b@example.com").await;
    let body = json!({"request": "summary", "inputs": {"text": "asked"}});
    let run = call(
        &w.app,
        Method::POST,
        "/v1/tasks/demo-desk/runs",
        Some(&other),
        Some(body),
    )
    .await;
    let job: Uuid = sqlx::query_scalar(
        "UPDATE tracking_jobs SET status = 'PROCESSING', queue_deadline_at = NULL,
                execution_deadline_at = now() + interval '5 minutes'
          WHERE shipment_id = (SELECT shipment_id FROM tracking_requests WHERE id = $1::uuid) RETURNING id",
    )
    .bind(run.id())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO human_interventions (id, job_id, attempt, sequence, kind, prompt, expires_at, execution_id, session_ref)
         VALUES ($1, $2, 1, 1, 'otp', 'The code?', now() + interval '1 hour', $1, $1)",
    )
    .bind(Uuid::now_v7())
    .bind(job)
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(w.plan(job, "read", "read").await["why"], "excluded");
    // An unexplained value: another request than the approved one.
    w.run("text 20", 20, |_| None).await;
    let odd = journal(40, true);
    sqlx::query("INSERT INTO daf_run_journals (job_id, attempt, task_key, lines, run_params) VALUES ($1, 2, 'demo_desk', $2, $3)")
        .bind(job)
        .bind(&odd["journal"])
        .bind(&odd["run_params"])
        .execute(&w.pool)
        .await
        .unwrap();
    w.mine().await;
    let step = w.step().await;
    assert_eq!(
        (&step["state"], &step["reason"]),
        (&json!("demoted"), &json!("drift"))
    );
}
