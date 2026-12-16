//! DAF v3 Phase 13: any task, not only courier tracking. A task of `tasks/` is offered when the
//! Engine starts; a user runs it by name with its inputs and gets its own result, or a clear
//! reason why not; a run is its user's alone, and what cannot be taken back is tried once.
//! Courier tracking does not notice.

mod common;

use std::path::{Path, PathBuf};

use axum::{Router, http::Method, http::StatusCode};
use common::{Reply, admin, app, call, count, get, org_admin, track, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    domain::ErrorClass,
    services::{
        close_attempt::RetryPolicy,
        credentials::PgSecretStore,
        crypto::MasterKey,
        events::{Handled, Sender, handle_event},
        kill_switch, people, polling, reaper, retention,
        tasks::{self, Registered},
        worker_tokens,
    },
    state::AppState,
    task::general,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};

fn repo_tasks() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks")
}

async fn register(pool: &PgPool) -> Registered {
    tasks::register(pool, &repo_tasks()).await.unwrap()
}

/// A tasks directory of its own with the demo task, changed by `change(task, service)`.
fn changed(change: impl Fn(&mut Value, &mut Value)) -> tempdir::Dir {
    let dir = tempdir::Dir::new();
    let read = |name: &str| -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(repo_tasks().join("demo-desk").join(name)).unwrap(),
        )
        .unwrap()
    };
    let (mut task, mut service) = (read("task.json"), read("service.json"));
    change(&mut task, &mut service);
    let home = dir.0.join(task["id"].as_str().unwrap());
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("task.json"), task.to_string()).unwrap();
    std::fs::write(home.join("service.json"), service.to_string()).unwrap();
    dir
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new() -> Dir {
            let path = std::env::temp_dir().join(format!("daf13-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The API with a master key: logins and answers can be stored.
fn keyed_app(pool: &PgPool) -> Router {
    let master = MasterKey::from_hex(&"7c".repeat(32), 1).unwrap();
    api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_secrets(PgSecretStore::new(master)),
    )
}

async fn run(app: &Router, key: &str, request: &str, inputs: Value) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/tasks/demo-desk/runs",
        Some(key),
        Some(json!({ "request": request, "inputs": inputs })),
    )
    .await
}

async fn summary(pool: &PgPool, key: &str, text: &str) -> Reply {
    run(&app(pool), key, "summary", json!({ "text": text })).await
}

fn error(reply: &Reply) -> (StatusCode, &str, &str) {
    (
        reply.status,
        reply.body["error"]["code"].as_str().unwrap_or(""),
        reply.body["error"]["message"].as_str().unwrap_or(""),
    )
}

/// The job of the caller's run.
async fn job_of(pool: &PgPool, run: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT j.id FROM tracking_jobs j JOIN tracking_requests r ON r.shipment_id = j.shipment_id
          WHERE r.id = $1 ORDER BY j.created_at DESC LIMIT 1",
    )
    .bind(Uuid::parse_str(run).unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Sends what a worker reports for the job's current attempt.
async fn report(pool: &PgPool, job: Uuid, kind: &str, extra: Value) -> Handled {
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM tracking_jobs WHERE id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut payload = json!({
        "job_id": job, "attempt": attempt, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "demo-test", "adapter_key": "demo_desk", "adapter_version": "1.0.0",
        "started_at": "2026-12-15T10:00:00.100Z",
    });
    if kind != "job.started" {
        payload["finished_at"] = json!("2026-12-15T10:00:01Z");
    }
    for (name, value) in extra.as_object().unwrap() {
        payload[name] = value.clone();
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": kind, "schema_version": "1.0",
        "occurred_at": "2026-12-15T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-demo_desk@1.0.0", "payload": payload,
    });
    handle_event(pool, body.to_string().as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap()
}

async fn succeed(pool: &PgPool, job: Uuid, result: Option<Value>) -> Handled {
    let mut extra = json!({ "outcome": "SUCCESS", "events": [],
                            "raw_response": { "content_type": "application/json", "body": {} } });
    if let Some(result) = result {
        extra["result"] = result;
    }
    report(pool, job, "job.result", extra).await
}

async fn fail(pool: &PgPool, job: Uuid, class: &str, message: &str, retryable: bool) -> Handled {
    report(
        pool,
        job,
        "job.result",
        json!({ "outcome": "FAILURE",
                "error": { "class": class, "message": message, "retryable": retryable } }),
    )
    .await
}

fn good() -> Value {
    json!({ "words": 2, "characters": 7, "longest_word": "three" })
}

// ------------------------------------------------------------------------ registration

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_tasks_directory_is_what_the_system_offers(pool: PgPool) {
    let done = register(&pool).await;
    assert_eq!(done.tasks, ["demo_desk"]);
    assert_eq!((done.refused.len(), done.withdrawn.len()), (0, 0));
    // Again (every start of the Engine): the same rows.
    assert_eq!(register(&pool).await, done);

    let (_, key) = user(&pool, "a@example.com").await;
    let list = get(&app(&pool), "/v1/tasks", &key).await;
    let names: Vec<&str> = list.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["task"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["courier_tracking", "demo_desk"]);
    let task = get(&app(&pool), "/v1/tasks/demo-desk", &key).await;
    assert_eq!(task.body["requests"][0]["request"], "order");
    assert_eq!(task.body["requests"][0]["cannot_be_undone"], true);
    assert_eq!(task.body["requests"][2]["cannot_be_undone"], false);
    assert_eq!(task.body["requests"][2]["inputs"]["required"][0], "text");

    // It is gone from the next release: not offered, its runs stay readable.
    let run = summary(&pool, &key, "one three").await;
    let empty = tempdir::Dir::new();
    let gone = tasks::register(&pool, &empty.0).await.unwrap();
    assert_eq!(gone.withdrawn, ["demo_desk"]);
    assert_eq!(error(&summary(&pool, &key, "two").await).1, "unknown_task");
    let path = format!("/v1/runs/{}", run.id());
    assert_eq!(get(&app(&pool), &path, &key).await.status, StatusCode::OK);
    // And back.
    register(&pool).await;
    assert_eq!(
        summary(&pool, &key, "two").await.status,
        StatusCode::CREATED
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_directory_that_cannot_be_read_withdraws_nothing(pool: PgPool) {
    register(&pool).await;
    assert!(
        tasks::register(&pool, Path::new("/nowhere/tasks"))
            .await
            .is_err()
    );
    let withdrawn: i64 =
        sqlx::query_scalar("SELECT count(*) FROM providers WHERE task_withdrawn_at IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(withdrawn, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_never_takes_a_couriers_name_and_a_switched_off_one_stays_off(pool: PgPool) {
    sqlx::query("UPDATE providers SET code = 'demo_desk' WHERE code = 'demosite'")
        .execute(&pool)
        .await
        .unwrap();
    let done = register(&pool).await;
    assert!(done.tasks.is_empty());
    assert!(done.refused[0].1.contains("a courier already has the code"));
    let kind: String = sqlx::query_scalar("SELECT kind FROM providers WHERE code = 'demo_desk'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kind, "courier");
    sqlx::query("UPDATE providers SET code = 'demosite' WHERE code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    register(&pool).await;
    sqlx::query("UPDATE providers SET enabled = false WHERE code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    assert_eq!(error(&summary(&pool, &key, "x").await).1, "unknown_task");
}

#[test]
fn a_task_the_engine_would_do_only_in_part_is_refused_with_the_reason() {
    type Change = fn(&mut Value, &mut Value);
    let cases: [(&str, Change); 10] = [
        ("looks like a secret", |t, _| {
            t["requestTypes"]["summary"]["parameters"]["properties"]["shop_password"] =
                json!({ "type": "string" });
        }),
        ("additionalProperties must be false", |t, _| {
            t["requestTypes"]["summary"]["parameters"]["additionalProperties"] = json!(true);
        }),
        ("pattern is not a rule this system enforces", |t, _| {
            t["requestTypes"]["summary"]["parameters"]["properties"]["text"]["pattern"] =
                json!("a");
        }),
        ("result must be of type object", |_, s| {
            s["requests"]["summary"]["result"] = json!({ "type": "array" });
        }),
        ("does not describe the request type order", |_, s| {
            s["requests"].as_object_mut().unwrap().remove("order");
        }),
        ("which task.json does not have", |_, s| {
            s["requests"]["other"] = s["requests"]["order"].clone();
        }),
        ("unknown field", |_, s| s["colour"] = json!("red")),
        ("600000 ms at most", |t, _| {
            t["stages"]["read"]["budgetMs"] = json!(700_000);
        }),
        ("needs a title", |_, s| s["title"] = json!(" ")),
        ("credentialKinds", |_, s| {
            s["credentialKinds"] = json!(["username_password"]);
        }),
    ];
    for (reason, change) in cases {
        let dir = changed(change);
        let said = general::load(&dir.0.join("demo-desk")).unwrap_err();
        assert!(said.contains(reason), "{reason}: {said}");
        // One broken task never hides the others.
        let (good, broken) = general::load_all(&dir.0).unwrap();
        assert_eq!((good.len(), broken.len()), (0, 1));
    }
    let dir = changed(|_, _| {});
    general::load(&dir.0.join("demo-desk")).unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_without_its_queue_is_not_offered(pool: PgPool) {
    let dir = changed(|t, _| t["id"] = json!("other-desk"));
    let done = tasks::register(&pool, &dir.0).await.unwrap();
    assert!(done.tasks.is_empty());
    assert!(done.refused[0].1.contains("topology.yaml"), "{done:?}");
}

// ------------------------------------------------------------------------------- a run

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_goes_to_its_worker_and_gives_back_its_own_result(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = summary(&pool, &key, "one three").await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(reply.body["state"], "waiting");
    assert_eq!(reply.body["ended"], false);
    let (routing, message): (String, Value) =
        sqlx::query_as("SELECT routing_key, payload FROM outbox_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(routing, "job.track.v1.demo_desk");
    assert_eq!(
        message["payload"]["params"]["task"],
        json!({ "request": "summary", "inputs": { "text": "one three" }, "once": false })
    );

    let job = job_of(&pool, &reply.id()).await;
    report(&pool, job, "job.started", json!({})).await;
    let path = format!("/v1/runs/{}", reply.id());
    assert_eq!(get(&app(&pool), &path, &key).await.body["state"], "running");
    assert_eq!(succeed(&pool, job, Some(good())).await, Handled::Processed);
    let done = get(&app(&pool), &path, &key).await.body;
    assert_eq!(
        (&done["state"], &done["ended"]),
        (&json!("done"), &json!(true))
    );
    assert_eq!(done["result"], good());
    assert_eq!(done["error_class"], Value::Null);

    // Asked again after it ended: a new run.
    let again = summary(&pool, &key, "one three").await;
    assert_eq!(again.status, StatusCode::CREATED);
    let list = get(&app(&pool), "/v1/runs?limit=1", &key).await.body;
    assert_eq!(list["items"][0]["id"], again.id());
    let next = format!(
        "/v1/runs?limit=1&cursor={}",
        list["next_cursor"].as_str().unwrap()
    );
    assert_eq!(
        get(&app(&pool), &next, &key).await.body["items"][0]["id"],
        reply.id()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_cannot_be_started_says_why_and_leaves_nothing(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let at = async |path: &str, body: Value| {
        call(&app, Method::POST, path, Some(&key), Some(body)).await
    };
    let unknown = at("/v1/tasks/book-a-flight/runs", json!({ "inputs": {} })).await;
    let (status, code, text) = error(&unknown);
    assert_eq!((status, code), (StatusCode::NOT_FOUND, "unknown_task"));
    assert!(
        text.contains("no task named book-a-flight") && text.contains("demo_desk"),
        "{text}"
    );
    for odd in ["%00", "a%00b", "%E2%80%AE", "'%3B--"] {
        let reply = at(&format!("/v1/tasks/{odd}/runs"), json!({ "inputs": {} })).await;
        assert_eq!(error(&reply).1, "unknown_task", "{odd}");
    }
    let courier = at("/v1/tasks/courier-tracking/runs", json!({ "inputs": {} })).await;
    assert!(error(&courier).2.contains("track"), "{:?}", courier.body);

    let none = at("/v1/tasks/demo-desk/runs", json!({ "inputs": {} })).await;
    assert!(
        error(&none)
            .2
            .contains("this task does order, report, summary")
    );
    let other = run(&app, &key, "refund", json!({})).await;
    assert!(
        error(&other)
            .2
            .contains("does not do refund; it does: order, report, summary")
    );

    let wrong = run(
        &app,
        &key,
        "order",
        json!({ "quantity": "SECRET", "size": 1 }),
    )
    .await;
    let (status, _, text) = error(&wrong);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for part in [
        "item: is missing",
        "quantity: must be integer",
        "size: is not expected here",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!wrong.body.to_string().contains("SECRET"));
    assert_eq!(
        wrong.body["error"]["details"]["needs"]["required"][0],
        "item"
    );

    let nul = summary(&pool, &key, "a\0b").await;
    assert!(error(&nul).2.contains("NUL"), "{:?}", nul.body);
    let large = run(&app, &key, "summary", json!({ "text": "x".repeat(40_000) })).await;
    assert!(error(&large).2.contains("too large"));

    let (admin_id, _) = admin(&pool, "admin@example.com").await;
    let mut conn = pool.acquire().await.unwrap();
    kill_switch::set(&mut conn, "demo_desk", "maintenance", admin_id)
        .await
        .unwrap();
    assert_eq!(error(&summary(&pool, &key, "x").await).1, "task_paused");

    assert_eq!(count(&pool, "shipments").await, 0);
    assert_eq!(count(&pool, "tracking_requests").await, 0);
    assert_eq!(count(&pool, "outbox_messages").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_is_not_possible_is_answered_with_the_reason_and_never_retried(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "pen", "quantity": 101 }),
    )
    .await;
    let job = job_of(&pool, &reply.id()).await;
    // Even a worker that says it may be tried again: tried once (order cannot be taken back).
    fail(
        &pool,
        job,
        "NOT_POSSIBLE",
        "The desk sells at most 100 of one item.",
        true,
    )
    .await;
    let run = get(&app(&pool), &format!("/v1/runs/{}", reply.id()), &key)
        .await
        .body;
    assert_eq!(run["state"], "not_possible");
    assert_eq!(
        run["message"],
        "This cannot be done: The desk sells at most 100 of one item."
    );
    assert_eq!(run["result"], Value::Null);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_cannot_be_taken_back_is_tried_once_and_the_rest_again(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    for (request, inputs, state) in [
        ("order", json!({ "item": "pen", "quantity": 1 }), "failed"),
        ("summary", json!({ "text": "x" }), "waiting"),
    ] {
        let reply = run(&app(&pool), &key, request, inputs).await;
        let job = job_of(&pool, &reply.id()).await;
        fail(&pool, job, "NETWORK_TIMEOUT", "slow", true).await;
        let run = get(&app(&pool), &format!("/v1/runs/{}", reply.id()), &key)
            .await
            .body;
        assert_eq!(run["state"], state, "{run}");
        assert_eq!(
            run["message"]
                .as_str()
                .unwrap()
                .contains("check before you run it again"),
            request == "order"
        );
    }
    // Nothing plans another look at a run by itself.
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 day'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(polling::poll_due(&pool, 10).await.unwrap().total(), 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lost_worker_never_repeats_an_order(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "pen", "quantity": 1 }),
    )
    .await;
    let job = job_of(&pool, &reply.id()).await;
    report(&pool, job, "job.started", json!({})).await;
    sqlx::query("UPDATE tracking_jobs SET execution_deadline_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    reaper::reap_expired(&pool, 10, POLICY).await.unwrap();
    let run = get(&app(&pool), &format!("/v1/runs/{}", reply.id()), &key)
        .await
        .body;
    assert_eq!(
        (&run["state"], &run["error_class"]),
        (&json!("failed"), &json!("WORKER_LOST"))
    );
    assert_eq!(count(&pool, "job_attempts").await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_of_the_wrong_shape_is_never_shown(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    for (n, wrong) in [
        None,
        Some(json!({})),
        Some(json!({ "words": "SECRET", "characters": 7, "longest_word": "three" })),
        Some(json!({ "words": 2, "characters": 7, "longest_word": "three", "more": "SECRET" })),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = summary(&pool, &key, &format!("text {n}")).await;
        let job = job_of(&pool, &reply.id()).await;
        assert_eq!(succeed(&pool, job, wrong).await, Handled::Processed);
        let run = get(&app(&pool), &format!("/v1/runs/{}", reply.id()), &key)
            .await
            .body;
        assert_eq!(run["state"], "failed", "{run}");
        assert_eq!(run["error_class"], json!(ErrorClass::SchemaDrift));
        assert_eq!(run["result"], Value::Null);
        assert!(!run.to_string().contains("SECRET"));
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM task_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    // The AI repair service knows couriers only until Phase 14.
    assert_eq!(count(&pool, "repair_tasks").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_same_thing_asked_twice_is_one_run_and_there_is_a_limit(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let first = run(&app, &key, "order", json!({ "item": "pen", "quantity": 1 })).await;
    // At the same moment, and with the inputs in another order.
    let (a, b) = tokio::join!(
        run(&app, &key, "order", json!({ "quantity": 1, "item": "pen" })),
        run(&app, &key, "order", json!({ "item": "pen", "quantity": 1 })),
    );
    assert_eq!((a.status, b.status), (StatusCode::OK, StatusCode::OK));
    assert_eq!((a.id(), b.id()), (first.id(), first.id()));
    assert_eq!(count(&pool, "tracking_jobs").await, 1);
    // Somebody else's same order is their own.
    let (_, other) = user(&pool, "b@example.com").await;
    let theirs = run(
        &app,
        &other,
        "order",
        json!({ "item": "pen", "quantity": 1 }),
    )
    .await;
    assert_eq!(theirs.status, StatusCode::CREATED);
    assert_ne!(theirs.id(), first.id());

    for n in 1..tasks::MAX_ACTIVE_RUNS {
        let reply = summary(&pool, &key, &format!("text {n}")).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    assert_eq!(
        error(&summary(&pool, &key, "one more").await).1,
        "too_many_runs"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_is_its_users_alone(pool: PgPool) {
    register(&pool).await;
    let (owner, key) = user(&pool, "a@example.com").await;
    let reply = summary(&pool, &key, "my private text").await;
    let (_, colleague) = user(&pool, "b@example.com").await;
    let (_, stranger) = user_of(&pool, "c@example.com", "Another organization").await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, platform) = admin(&pool, "admin@example.com").await;
    let app = app(&pool);
    let path = format!("/v1/runs/{}", reply.id());
    let questions = format!("{path}/questions");
    let request = format!("/v1/tracking-requests/{}", reply.id());
    let (jobs, events) = (format!("{request}/jobs"), format!("{request}/events"));
    let challenges = format!("{request}/challenges");
    for at in [&jobs, &events, &challenges] {
        assert_eq!(get(&app, at, &key).await.status, StatusCode::NOT_FOUND);
    }
    for other in [&key, &colleague, &stranger, &boss, &platform] {
        let removed = call(&app, Method::DELETE, &request, Some(other), None).await;
        assert_eq!(removed.status, StatusCode::NOT_FOUND);
    }
    for other in [&colleague, &stranger, &boss, &platform] {
        for at in [&path, &questions, &jobs, &events, &challenges] {
            assert_eq!(get(&app, at, other).await.status, StatusCode::NOT_FOUND);
        }
        let removed = call(&app, Method::DELETE, &path, Some(other), None).await;
        assert_eq!(removed.status, StatusCode::NOT_FOUND);
        for list in [
            "/v1/runs",
            "/v1/tracking-requests",
            "/v1/tracking-requests?scope=organization",
        ] {
            let body = get(&app, list, other).await.body.to_string();
            assert!(
                !body.contains("my private text") && !body.contains(&reply.id()),
                "{list}"
            );
        }
    }
    // No courier's route reads it either, not even for its owner.
    let as_request = format!("/v1/tracking-requests/{}", reply.id());
    assert_eq!(
        get(&app, &as_request, &key).await.status,
        StatusCode::NOT_FOUND
    );
    let refresh = call(
        &app,
        Method::POST,
        &format!("{as_request}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.status, StatusCode::NOT_FOUND);
    let body = get(&app, "/v1/tracking-requests", &key).await.body;
    assert_eq!(body["items"], json!([]));

    // Still under way: it cannot be put out of sight.
    let early = call(&app, Method::DELETE, &path, Some(&key), None).await;
    assert_eq!(error(&early).1, "still_running");
    let job = job_of(&pool, &reply.id()).await;
    succeed(&pool, job, Some(good())).await;
    // Its user leaves: a colleague gets their parcels, never their runs.
    let colleague_id: Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'b@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    people::disable_user(
        &pool,
        people::Acting::command_line(),
        owner,
        Some(colleague_id),
    )
    .await
    .unwrap();
    assert_eq!(
        get(&app, "/v1/runs", &colleague).await.body["items"],
        json!([])
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_question_is_answered_by_the_person_who_asked(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user(&pool, "b@example.com").await;
    let reply = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "pen", "quantity": 1 }),
    )
    .await;
    let job = job_of(&pool, &reply.id()).await;
    report(
        &pool,
        job,
        "job.intervention_required",
        json!({ "kind": "otp", "prompt": "Enter the code.", "session_ref": Uuid::now_v7() }),
    )
    .await;
    let app = keyed_app(&pool);
    let path = format!("/v1/runs/{}", reply.id());
    assert_eq!(get(&app, &path, &key).await.body["state"], "needs_answer");
    let asked = get(&app, &format!("{path}/questions"), &key).await.body;
    assert_eq!(asked["items"][0]["prompt"], "Enter the code.", "{asked}");
    assert_eq!(asked["items"][0]["is_run"], true);
    assert_eq!(asked["items"][0]["request_id"], reply.id());
    // Nobody else sees or answers it: no colleague, no admin.
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, platform) = admin(&pool, "admin@example.com").await;
    let question = format!(
        "/v1/interventions/{}",
        asked["items"][0]["id"].as_str().unwrap()
    );
    for who in [&other, &boss, &platform] {
        let theirs = get(&app, "/v1/interventions", who).await.body;
        assert_eq!(theirs["items"], json!([]));
        assert_eq!(
            get(&app, &question, who).await.status,
            StatusCode::NOT_FOUND
        );
        let at = format!("{question}/response");
        let sent = call(
            &app,
            Method::POST,
            &at,
            Some(who),
            Some(json!({ "response": "1" })),
        )
        .await;
        assert_eq!(sent.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(get(&app, &question, &key).await.status, StatusCode::OK);
}

/// A task without a stored login that asks for a sign-in asks the person, not the staff.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_sign_in_for_the_persons_own_account_is_asked_of_them(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "pen", "quantity": 1 }),
    )
    .await;
    let job = job_of(&pool, &reply.id()).await;
    let fields = json!([{ "name": "password", "label": "Password", "secret": true }]);
    report(
        &pool,
        job,
        "job.intervention_required",
        json!({ "kind": "login", "prompt": "Sign in.", "session_ref": Uuid::now_v7(), "fields": fields }),
    )
    .await;
    let asked = get(
        &app(&pool),
        &format!("/v1/runs/{}/questions", reply.id()),
        &key,
    )
    .await
    .body;
    assert_eq!(asked["items"][0]["kind"], "login", "{asked}");
    assert_eq!(asked["answered_by_others"], 0);
}

/// A task that signs in: refused in plain words until a login is stored, and the run then
/// carries the login's reference, never the login.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_that_needs_a_login_says_so_and_runs_once_it_is_stored(pool: PgPool) {
    let dir = changed(|t, s| {
        t["resources"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "account", "scope": "credential", "maxConcurrent": 1, "onBusy": "reject" }));
        s["credentialKinds"] = json!(["username", "password"]);
    });
    let done = tasks::register(&pool, &dir.0).await.unwrap();
    assert_eq!(done.tasks, ["demo_desk"], "{done:?}");
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let refused = summary(&pool, &key, "x").await;
    assert_eq!(error(&refused).1, "task_needs_login", "{:?}", refused.body);
    assert_eq!(count(&pool, "shipments").await, 0);

    let app = keyed_app(&pool);
    let login = json!({ "login": { "username": "shop", "password": "HIDDEN-PW" } });
    let at = "/v1/providers/demo_desk/login";
    let by_user = call(&app, Method::PUT, at, Some(&key), Some(login.clone())).await;
    assert_eq!(by_user.status, StatusCode::FORBIDDEN);
    let stored = call(&app, Method::PUT, at, Some(&boss), Some(login)).await;
    assert!(stored.status.is_success(), "{:?}", stored.body);

    let reply = run(&app, &key, "summary", json!({ "text": "x" })).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
    let message: Value = sqlx::query_scalar("SELECT payload FROM outbox_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(message["payload"]["credential_ref"].is_string());
    assert!(!message.to_string().contains("HIDDEN-PW"));
    // The site refuses the login in another run: the one under way is not ended, nor tried again
    // (it could be an order half placed).
    let job = job_of(&pool, &reply.id()).await;
    report(&pool, job, "job.started", json!({})).await;
    let second = run(&app, &key, "summary", json!({ "text": "y" })).await;
    let refusing = job_of(&pool, &second.id()).await;
    // Both were handed the login, as the worker's request for it records.
    sqlx::query("UPDATE job_attempts SET credential_id = (SELECT id FROM provider_credentials)")
        .execute(&pool)
        .await
        .unwrap();
    fail(&pool, refusing, "AUTH_INVALID", "wrong password", false).await;
    let (status, attempts): (String, i32) = sqlx::query_as(
        "SELECT status::text, max_attempts - attempt FROM tracking_jobs WHERE id = $1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), attempts), ("PROCESSING", 2));
    succeed(&pool, job, Some(good())).await;
    let path = format!("/v1/runs/{}", reply.id());
    assert_eq!(get(&app, &path, &key).await.body["state"], "done");
    let refused = run(&app, &key, "summary", json!({ "text": "z" })).await;
    assert_eq!(error(&refused).1, "login_refused");

    // Another organization has no login: theirs is not lent to it.
    let (_, stranger) = user_of(&pool, "c@example.com", "Another organization").await;
    let theirs = run(&app, &stranger, "summary", json!({ "text": "x" })).await;
    assert_eq!(error(&theirs).1, "task_needs_login");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn numbers_too_long_for_the_database_are_too_large_not_an_error(pool: PgPool) {
    let dir = changed(|t, _| {
        t["requestTypes"]["summary"]["parameters"]["properties"]["numbers"] =
            json!({ "type": "array", "items": { "type": "number" } });
    });
    tasks::register(&pool, &dir.0).await.unwrap();
    let (_, key) = user(&pool, "a@example.com").await;
    let numbers: Vec<f64> = vec![1e300; 1000];
    let reply = run(
        &app(&pool),
        &key,
        "summary",
        json!({ "text": "x", "numbers": numbers }),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        reply.body
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_a_run_was_given_and_gave_is_deleted_when_its_time_is_over(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = summary(&pool, &key, "my private text").await;
    succeed(&pool, job_of(&pool, &reply.id()).await, Some(good())).await;
    let no = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "SECRET pen", "quantity": 101 }),
    )
    .await;
    let job = job_of(&pool, &no.id()).await;
    report(
        &pool,
        job,
        "job.intervention_required",
        json!({ "kind": "otp", "prompt": "Code for SECRET pen?", "session_ref": Uuid::now_v7() }),
    )
    .await;
    sqlx::raw_sql(
        "UPDATE tracking_jobs SET status = 'PROCESSING', intervention_deadline_at = NULL,
                execution_deadline_at = now() + interval '1 minute' WHERE status = 'WAITING_FOR_OTP'",
    )
    .execute(&pool)
    .await
    .unwrap();
    fail(&pool, job, "NOT_POSSIBLE", "No SECRET pen today.", false).await;
    retention::archive_due(&pool, 10).await.unwrap();
    assert_eq!(count(&pool, "active_shipments").await, 2);
    sqlx::query("UPDATE shipments SET created_at = now() - interval '400 days'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(retention::archive_due(&pool, 10).await.unwrap(), 2);
    sqlx::query("UPDATE shipments SET archived_at = now() - interval '400 days'")
        .execute(&pool)
        .await
        .unwrap();
    retention::purge_due(&pool, 90, 10).await.unwrap();
    let run = get(&app(&pool), &format!("/v1/runs/{}", reply.id()), &key)
        .await
        .body;
    assert_eq!((&run["inputs"], &run["result"]), (&json!({}), &Value::Null));
    assert!(
        run["message"].as_str().unwrap().contains("deleted"),
        "{run}"
    );
    // Nor do the sentences that repeated it stay.
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM tracking_jobs WHERE last_error_message LIKE '%SECRET%')
              + (SELECT count(*) FROM job_attempts WHERE error_message LIKE '%SECRET%')
              + (SELECT count(*) FROM adapter_execution_logs WHERE error_message LIKE '%SECRET%')
              + (SELECT count(*) FROM human_interventions WHERE prompt LIKE '%SECRET%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

// ------------------------------------------------------------- courier tracking is as before

#[sqlx::test(migrator = "MIGRATOR")]
async fn couriers_do_not_notice_the_tasks(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    // A task is no courier: not listed, not matched by name, not tracked.
    let listed = get(&app, "/v1/providers", &key).await.body.to_string();
    assert!(
        listed.contains("dummy") && !listed.contains("demo_desk"),
        "{listed}"
    );
    for body in [
        json!({ "provider_code": "demo_desk", "tracking_number": "X1" }),
        json!({ "provider_name": "Demo Desk", "tracking_number": "X1" }),
    ] {
        let reply = call(
            &app,
            Method::POST,
            "/v1/tracking-requests",
            Some(&key),
            Some(body),
        )
        .await;
        assert!(reply.status.is_client_error(), "{:?}", reply.body);
    }
    assert_eq!(count(&pool, "tracking_jobs").await, 0);
    // A parcel is tracked as before, and is no run.
    let parcel = track(&app, &key, "DUMMY-OK-1").await;
    assert_eq!(parcel.status, StatusCode::CREATED);
    let message: Value = sqlx::query_scalar("SELECT payload FROM outbox_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        message["payload"]["params"].get("task").is_none(),
        "{message}"
    );
    let path = format!("/v1/runs/{}", parcel.id());
    assert_eq!(get(&app, &path, &key).await.status, StatusCode::NOT_FOUND);
}

/// What the worker asks before it begins something that cannot be taken back: one execution
/// gets a yes, ever, and the answer is in the database, so no restart forgets it.
#[sqlx::test(migrator = "MIGRATOR")]
async fn one_execution_of_a_run_may_begin_it(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let token = |adapter: &'static str| {
        let pool = pool.clone();
        async move {
            worker_tokens::issue(&pool, adapter, Some("test"))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let (desk, other) = (token("demo_desk").await, token("dummy").await);
    let internal = api::internal::router(AppState::new(pool.clone(), Config::for_tests()));
    let ask = |who: Option<String>, job: Uuid, attempt: i32| {
        let internal = internal.clone();
        async move {
            let body = json!({ "job_id": job, "attempt": attempt, "execution_id": Uuid::now_v7() });
            call(
                &internal,
                Method::POST,
                "/internal/v1/runs/begin",
                who.as_deref(),
                Some(body),
            )
            .await
        }
    };
    let reply = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "pen", "quantity": 1 }),
    )
    .await;
    let job = job_of(&pool, &reply.id()).await;
    assert_eq!(ask(None, job, 1).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(ask(Some(other), job, 1).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        ask(Some(desk.clone()), job, 2).await.status,
        StatusCode::FORBIDDEN
    );
    let asked =
        futures_util::future::join_all((0..5).map(|_| ask(Some(desk.clone()), job, 1))).await;
    let yes = asked.iter().filter(|r| r.body["begin"] == true).count();
    let no = asked.iter().filter(|r| r.body["begin"] == false).count();
    assert_eq!((yes, no), (1, 4));

    // A run the Engine closed is not begun any more; a lookup of a parcel is not a run.
    let closed = run(
        &app(&pool),
        &key,
        "order",
        json!({ "item": "cup", "quantity": 1 }),
    )
    .await;
    let closed = job_of(&pool, &closed.id()).await;
    fail(&pool, closed, "INTERNAL", "broken", false).await;
    assert_eq!(
        ask(Some(desk.clone()), closed, 1).await.status,
        StatusCode::FORBIDDEN
    );
    let parcel = track(&app(&pool), &key, "7300000001").await;
    let parcel = Uuid::parse_str(parcel.body["latest_job"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        ask(Some(desk), parcel, 1).await.status,
        StatusCode::FORBIDDEN
    );
}

/// Too many wrong answers on the platform's account end the next run that asks: its question
/// never goes to somebody else.
#[sqlx::test(migrator = "MIGRATOR")]
async fn after_too_many_wrong_answers_a_run_ends_and_nobody_else_is_asked(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let mut states = Vec::new();
    for n in 0..40 {
        let reply = run(
            &app(&pool),
            &key,
            "summary",
            json!({ "text": format!("t{n}") }),
        )
        .await;
        let job = job_of(&pool, &reply.id()).await;
        // The task uses the platform's account (its login is not the subject here).
        sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'demo_desk'")
            .execute(&pool)
            .await
            .unwrap();
        let question = json!({ "kind": "otp", "prompt": "Code?", "session_ref": Uuid::now_v7() });
        report(&pool, job, "job.intervention_required", question).await;
        let at = format!("/v1/runs/{}", reply.id());
        let state = get(&app(&pool), &at, &key).await.body["state"]
            .as_str()
            .unwrap()
            .to_string();
        states.push(state.clone());
        if state == "failed" {
            break;
        }
        sqlx::raw_sql(
            "UPDATE human_interventions SET status = 'rejected', answered_at = now(), answered_by = requester_id
              WHERE status = 'pending';
             UPDATE tracking_jobs SET status = 'FAILED', outcome = 'FAILURE', completed_at = now(),
                    intervention_deadline_at = NULL WHERE status = 'WAITING_FOR_OTP';
             UPDATE job_attempts SET closed_at = now(), outcome = 'FAILURE', closed_by = 'result'
              WHERE closed_at IS NULL;
             UPDATE providers SET requires_credential = false WHERE code = 'demo_desk'",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(
        states.last().map(String::as_str),
        Some("failed"),
        "{states:?}"
    );
    assert!(states.len() > 1, "{states:?}");
    let to_others: i64 =
        sqlx::query_scalar("SELECT count(*) FROM human_interventions WHERE requester_id IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(to_others, 0);
}
