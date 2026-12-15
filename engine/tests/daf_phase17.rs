//! DAF v3 Phase 17 (spec 02 §8-§11, 09 §18): what a worker proves before it takes work, and what
//! the Engine does with it.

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
    services::{deliveries, preflight, schedules, tasks, worker_tokens},
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

struct World {
    pool: PgPool,
    app: Router,
    internal: Router,
    key: String,
    worker: String,
}

async fn world(pool: PgPool) -> World {
    let tasks_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks");
    tasks::register(&pool, &tasks_dir).await.unwrap();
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
    }
}

fn environment(source: &str) -> Value {
    json!({"adapter_version": "1.0.0", "source_digest": source, "packages_digest": "00000000000000aa",
           "runtime_binary": "/app/.venv/bin/python", "runtime_version": "3.13.1",
           "browser_version": "chromium-1200"})
}

const ONE: &str = "1111111111111111";
const TWO: &str = "2222222222222222";
const QUICK: [&str; 3] = ["program", "messages", "fence"];
const ALL: [&str; 4] = ["program", "messages", "fence", "browser"];

impl World {
    async fn tell(&self, about: &str, body: Value) -> Reply {
        let path = format!("/internal/v1/preflight/{about}");
        call(
            &self.internal,
            Method::POST,
            &path,
            Some(&self.worker),
            Some(body),
        )
        .await
    }

    async fn open(&self, source: &str) -> Value {
        let body = json!({"environment": environment(source), "worker_id": "w1"});
        let reply = self.tell("open", body).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    }

    /// Reports `names`, the last one with `last` as its result; whether it passed.
    async fn done(&self, source: &str, mode: &str, names: &[&str], last: &str) -> bool {
        let suites: Vec<Value> = names
            .iter()
            .enumerate()
            .map(|(n, name)| {
                let result = if n + 1 == names.len() { last } else { "passed" };
                json!({"name": name, "result": result, "dur_ms": 5})
            })
            .collect();
        let body = json!({"environment": environment(source), "worker_id": "w1", "mode": mode,
                          "suites": suites});
        let reply = self.tell("done", body).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body["passed"].as_bool().unwrap()
    }

    async fn start(&self, text: &str) -> Reply {
        let body = json!({"request": "summary", "inputs": {"text": text}});
        call(
            &self.app,
            Method::POST,
            "/v1/tasks/demo-desk/runs",
            Some(&self.key),
            Some(body),
        )
        .await
    }

    async fn seen(&self) -> Value {
        let reply = get(&self.app, "/v1/preflight?task=demo_desk", &self.key).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body["items"][0].clone()
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.pool).await.unwrap();
    }

    async fn events(&self, kind: &str) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT event->'data' FROM telemetry_events WHERE type = $1 ORDER BY at, id",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn all_checks_run_after_a_change_and_the_quick_ones_otherwise(pool: PgPool) {
    let w = world(pool).await;
    assert_eq!(
        w.open(ONE).await,
        json!({"mode": "full", "trigger": "changed", "look": true})
    );
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    assert_eq!(w.open(ONE).await["mode"], "fast");
    assert!(w.done(ONE, "fast", &QUICK, "passed").await);
    assert_eq!(w.open(TWO).await["mode"], "full", "another program");

    w.sql("UPDATE daf_attestations SET full_passed_at = now() - interval '8 days'")
        .await;
    let old = w.open(ONE).await;
    assert_eq!(
        (&old["mode"], &old["trigger"]),
        (&json!("full"), &json!("old"))
    );
    assert!(
        !w.done(ONE, "fast", &QUICK, "passed").await,
        "quick checks prove nothing here"
    );
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    assert_eq!(w.seen().await["state"], "passed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn another_stored_login_asks_for_the_checks_again(pool: PgPool) {
    let w = world(pool).await;
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    w.sql(
        "INSERT INTO provider_credentials (id, provider_id, label, key_version, wrapped_key, key_nonce, ciphertext, nonce)
         SELECT gen_random_uuid(), provider_id, 'x', 1, '\\x00', decode(repeat('00', 12), 'hex'), '\\x00',
                decode(repeat('00', 12), 'hex') FROM adapters WHERE key = 'demo_desk'",
    )
    .await;
    assert_eq!(w.open(ONE).await["trigger"], "logins_changed");
    assert!(w.done(ONE, "fast", &QUICK, "passed").await);
    assert_eq!(w.open(ONE).await["trigger"], "unchanged");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_missing_failed_or_hung_check_is_no_pass(pool: PgPool) {
    let w = world(pool).await;
    assert!(
        !w.done(ONE, "full", &QUICK, "passed").await,
        "no browser check"
    );
    assert!(!w.done(ONE, "full", &ALL, "timeout").await);
    assert!(!w.done(ONE, "full", &ALL, "failed").await);
    assert!(!w.done(ONE, "full", &[], "passed").await);
    assert_eq!(w.open(ONE).await["trigger"], "failed");
    let told = w.events("preflight.done").await;
    assert_eq!(told.len(), 1, "the same failure is told once: {told:?}");
    assert_eq!(told[0]["passed"], false);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_is_refused_at_once_while_no_worker_passes(pool: PgPool) {
    let w = world(pool).await;
    assert_eq!(
        w.start("before anybody reported").await.status,
        StatusCode::CREATED
    );

    w.done(TWO, "full", &ALL, "failed").await;
    assert_eq!(
        w.start("it may pass in a moment").await.status,
        StatusCode::CREATED
    );
    w.sql("UPDATE daf_attestations SET failing_since = now() - interval '2 minutes'")
        .await;
    let refused = w.start("broken").await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert_eq!(refused.body["error"]["code"], "task_not_checked");
    assert_eq!(w.seen().await["state"], "failed");

    // Another copy works: its word keeps the task open, however often the broken one fails.
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    w.done(TWO, "full", &ALL, "failed").await;
    assert_eq!(w.start("one works").await.status, StatusCode::CREATED);
    assert_eq!(w.seen().await["state"], "partly");
    w.sql("UPDATE daf_attestations SET working_at = now() - interval '20 minutes'")
        .await;
    assert_eq!(w.start("it went away").await.status, StatusCode::CONFLICT);
    let working = json!({"environment": environment(ONE), "worker_id": "w1", "working": true});
    assert_eq!(w.tell("open", working).await.status, StatusCode::OK);
    assert_eq!(w.start("it is back").await.status, StatusCode::CREATED);

    // A worker that is gone does not refuse anything for ever.
    w.sql(
        "UPDATE daf_attestations SET working_at = NULL, checked_at = now() - interval '20 minutes'",
    )
    .await;
    assert_eq!(w.start("long ago").await.status, StatusCode::CREATED);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_person_is_told_once_when_it_goes_on(pool: PgPool) {
    let w = world(pool).await;
    let alerts = async || -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM alerts WHERE details->>'reason' = 'preflight_failed'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap()
    };
    w.done(ONE, "full", &ALL, "failed").await;
    assert_eq!(alerts().await, 0, "it may pass at the next try");
    w.sql("UPDATE daf_attestations SET failing_since = now() - interval '6 minutes'")
        .await;
    w.done(ONE, "full", &ALL, "failed").await;
    w.done(ONE, "full", &ALL, "failed").await;
    assert_eq!(alerts().await, 1);
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    assert!(w.seen().await["failingSince"].is_null());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_look_is_kept_shown_and_stops_nothing(pool: PgPool) {
    let w = world(pool).await;
    let look = |source: &str, result: &str, digest: &str, missing: Value| {
        json!({"environment": environment(source), "worker_id": "w1",
               "look": {"result": result, "dur_ms": 90, "status": 200, "structure_digest": digest,
                        "missing": missing}})
    };
    let first = look(ONE, "as_expected", "sha256:0123456789ab", json!([]));
    assert_eq!(
        w.tell("look", first.clone()).await.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "nothing was checked yet"
    );
    assert!(w.done(ONE, "full", &ALL, "passed").await);
    assert_eq!(w.tell("look", first).await.status, StatusCode::OK);
    assert_eq!(w.open(ONE).await["look"], false, "once for each change");

    assert!(w.done(TWO, "full", &ALL, "passed").await);
    assert_eq!(w.open(TWO).await["look"], true);
    let second = look(
        TWO,
        "changed",
        "sha256:ba9876543210",
        json!(["form#search"]),
    );
    assert_eq!(w.tell("look", second).await.status, StatusCode::OK);
    let seen = w.seen().await;
    assert_eq!(seen["look"]["missing"], json!(["form#search"]));
    assert_eq!(seen["pageDiffers"], true);
    assert_eq!(w.start("still done").await.status, StatusCode::CREATED);

    let told = w.events("canary.done").await;
    assert_eq!(told.len(), 2);
    assert!(!told[1].to_string().contains("form#search"), "{}", told[1]);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn odd_reports_are_refused_and_only_platform_admins_see_them(pool: PgPool) {
    let w = world(pool).await;
    let mut bad = environment(ONE);
    bad["source_digest"] = json!("x");
    let reply = w
        .tell("open", json!({"environment": bad, "worker_id": "w1"}))
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut odd = environment(ONE);
    odd["password"] = json!("x");
    let reply = w
        .tell("open", json!({"environment": odd, "worker_id": "w1"}))
        .await;
    assert!(reply.status.is_client_error());
    let body = json!({"environment": environment(ONE), "worker_id": "w1", "mode": "full",
                      "suites": [{"name": "a b", "result": "passed", "dur_ms": 1}]});
    assert_eq!(
        w.tell("done", body).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let none = call(
        &w.internal,
        Method::POST,
        "/internal/v1/preflight/open",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);

    let (_, theirs) = user(&w.pool, "someone@example.com").await;
    assert_eq!(
        get(&w.app, "/v1/preflight", &theirs).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&w.app, "/v1/preflight?task=nobody", &w.key)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let all = get(&w.app, "/v1/preflight", &w.key).await;
    assert_eq!(all.body["maxAgeDays"], preflight::MAX_AGE_DAYS);
    assert!(
        all.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["state"] == "not_reported")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_worker_cannot_fill_the_database(pool: PgPool) {
    let w = world(pool).await;
    for n in 0..45 {
        w.done(&format!("{n:016}"), "full", &ALL, "failed").await;
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM daf_attestations")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 20);
    assert_eq!(w.events("preflight.done").await.len(), 30);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nobody_looks_at_a_paused_site(pool: PgPool) {
    let w = world(pool).await;
    let path = "/v1/kill-switch/all";
    let body = json!({"reason": "stop"});
    let paused = call(&w.app, Method::PUT, path, Some(&w.key), Some(body)).await;
    assert!(paused.status.is_success(), "{}", paused.body);
    assert_eq!(w.open(ONE).await["look"], false);
    let cleared = call(&w.app, Method::DELETE, path, Some(&w.key), None).await;
    assert!(cleared.status.is_success(), "{}", cleared.body);
    assert_eq!(w.open(ONE).await["look"], true);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_schedule_is_not_paused_by_a_worker_that_fails(pool: PgPool) {
    let w = world(pool).await;
    let body = json!({"task": "demo-desk", "request": "summary", "inputs": {"text": "x"},
                      "cron": "0 6 * * *", "timezone": "UTC"});
    let made = call(
        &w.app,
        Method::POST,
        "/v1/schedules",
        Some(&w.key),
        Some(body),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    w.done(ONE, "full", &ALL, "failed").await;
    w.sql("UPDATE daf_attestations SET failing_since = now() - interval '2 minutes'")
        .await;
    w.sql("UPDATE task_schedules SET next_run_at = now(), refused = 9")
        .await;
    let settings = deliveries::Settings {
        folder: None,
        mail: None,
    };
    assert!(schedules::fire_one(&w.pool, &settings).await.unwrap());
    let (refused, next): (i32, bool) =
        sqlx::query_as("SELECT refused, next_run_at IS NOT NULL FROM task_schedules")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((refused, next), (9, true));
}
