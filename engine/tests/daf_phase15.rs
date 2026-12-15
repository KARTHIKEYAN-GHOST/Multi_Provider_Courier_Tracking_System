//! DAF v3 Phase 15: a run is given files and gives files back; its result is delivered to a
//! folder, by e-mail or to a webhook, with proof and never twice by itself; runs start at set
//! times. A file is its person's alone, and one that is not what the task promises fails the run.

mod common;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use common::{
    Reply, admin, app as plain_app, call, call_with_claim, get, org_admin, user, user_of,
};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        deliveries::{self, Carrier, Carriers, Parcel, Settings},
        events::{Handled, Sender, handle_event},
        files,
        mail::{MailSettings, Outcome, Security},
        schedules, tasks, webhooks, worker_tokens,
    },
    state::AppState,
    task::general::Target,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tower::ServiceExt;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const ORDERS: &str = "item,quantity,price\npen,2,1.50\ncup,1,4\n";
const REPORT: &str = "week_ending,item,quantity,total\n2026-12-13,cup,1,4.00\n";

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let path = std::env::temp_dir().join(format!("daf15-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn register(pool: &PgPool) {
    let tasks = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks");
    let done = tasks::register(pool, &tasks).await.unwrap();
    assert!(done.tasks.contains(&"demo_desk".to_string()), "{done:?}");
}

fn app(pool: &PgPool, settings: &Settings) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_deliveries(settings.clone()))
}

fn internal(pool: &PgPool) -> Router {
    api::internal::router(AppState::new(pool.clone(), Config::for_tests()))
}

async fn raw(
    app: &Router,
    method: Method,
    path: &str,
    key: &str,
    body: Vec<u8>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    (
        status,
        headers,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

async fn upload(app: &Router, key: &str, name: &str, data: &[u8]) -> (StatusCode, Value) {
    let path = format!("/v1/files?name={}", name.replace(' ', "%20"));
    let (status, _, body) = raw(app, Method::POST, &path, key, data.to_vec()).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn file(app: &Router, key: &str) -> String {
    let (status, kept) = upload(app, key, "orders.csv", ORDERS.as_bytes()).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    kept["id"].as_str().unwrap().into()
}

async fn report_run(app: &Router, key: &str, file: &str, deliver: Value) -> Reply {
    call(
        app,
        Method::POST,
        "/v1/tasks/demo-desk/runs",
        Some(key),
        Some(json!({ "request": "report", "deliver": deliver,
                     "inputs": { "orders": file, "week_ending": "2026-12-13" } })),
    )
    .await
}

fn said(reply: &Reply) -> (StatusCode, String) {
    (reply.status, reply.body["error"].to_string())
}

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

async fn token(pool: &PgPool, adapter: &str) -> String {
    worker_tokens::issue(pool, adapter, Some("test"))
        .await
        .unwrap()
        .unwrap()
}

/// One file handed over as a worker does it.
#[allow(clippy::too_many_arguments)]
async fn give(
    pool: &PgPool,
    worker: &str,
    job: Uuid,
    execution: Uuid,
    artifact: &str,
    name: &str,
    data: &[u8],
    generated: bool,
) -> (StatusCode, String) {
    let path = format!(
        "/internal/v1/runs/files?job_id={job}&attempt=1&execution_id={execution}&artifact={artifact}&name={name}&generated={generated}"
    );
    let (status, _, body) = raw(&internal(pool), Method::POST, &path, worker, data.to_vec()).await;
    (status, String::from_utf8(body).unwrap())
}

async fn result(pool: &PgPool, job: Uuid, execution: Uuid) -> Handled {
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM tracking_jobs WHERE id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap();
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-15T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": "adapter-demo_desk@1.1.0", "payload": {
            "job_id": job, "attempt": attempt, "execution_id": execution, "delivery_count": 0,
            "worker_id": "demo-test", "adapter_key": "demo_desk", "adapter_version": "1.1.0",
            "started_at": "2026-12-15T10:00:00.100Z", "finished_at": "2026-12-15T10:00:01Z",
            "outcome": "SUCCESS", "events": [], "result": { "lines": 1, "total": 4.0 },
            "raw_response": { "content_type": "application/json", "body": {} } },
    });
    handle_event(pool, body.to_string().as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap()
}

/// A run with its result and file, delivered as asked.
async fn done(pool: &PgPool, app: &Router, key: &str, deliver: Value) -> String {
    let orders = file(app, key).await;
    let run = report_run(app, key, &orders, deliver).await;
    assert_eq!(run.status, StatusCode::CREATED, "{}", run.body);
    let (job, execution) = (job_of(pool, &run.id()).await, Uuid::now_v7());
    let worker = token(pool, "demo_desk").await;
    let given = give(
        pool,
        &worker,
        job,
        execution,
        "report_csv",
        "orders.csv",
        REPORT.as_bytes(),
        false,
    )
    .await;
    assert_eq!(given.0, StatusCode::NO_CONTENT, "{}", given.1);
    result(pool, job, execution).await;
    run.id()
}

async fn view(app: &Router, key: &str, run: &str) -> Value {
    let reply = get(app, &format!("/v1/runs/{run}"), key).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.body
}

fn folder(dir: &Dir) -> Settings {
    Settings {
        folder: Some(dir.0.clone()),
        mail: None,
    }
}

fn carriers(settings: &Settings) -> Carriers {
    Carriers {
        settings: settings.clone(),
        http: webhooks::HttpSender::default(),
    }
}

async fn deliver(pool: &PgPool, settings: &Settings) -> usize {
    deliveries::deliver_due(pool, None, settings, &carriers(settings))
        .await
        .unwrap()
}

async fn due_now(pool: &PgPool) {
    sqlx::query("UPDATE run_deliveries SET next_attempt_at = now() - interval '1 second'")
        .execute(pool)
        .await
        .unwrap();
}

// ------------------------------------------------------------------------------------ files

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_uploaded_file_is_its_persons_alone_and_only_ever_a_download(pool: PgPool) {
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, colleague) = user(&pool, "b@example.com").await;
    let page = b"a,b\n<script>alert(1)</script>,2\n";
    let (status, kept) = upload(&app, &key, "Week 1.csv", page).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        (&kept["type"], &kept["size"]),
        (&json!("csv"), &json!(page.len()))
    );
    let path = format!("/v1/files/{}", kept["id"].as_str().unwrap());

    let (status, headers, body) = raw(&app, Method::GET, &path, &key, vec![]).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, &page[..]));
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"Week 1.csv\"")
    );

    // Nobody else sees that it exists.
    for method in [Method::GET, Method::DELETE] {
        let (status, ..) = raw(&app, method, &path, &colleague, vec![]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // The same file again is the same file.
    assert_eq!(
        upload(&app, &key, "Week 1.csv", page).await.1["id"],
        kept["id"]
    );
    assert_eq!(
        raw(&app, Method::DELETE, &path, &key, vec![]).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        raw(&app, Method::GET, &path, &key, vec![]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_that_is_not_what_its_name_says_or_too_large_is_refused(pool: PgPool) {
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    for (name, data) in [
        ("a.pdf", &b"<html>not a pdf</html>"[..]),
        ("a.png", b"GIF89a"),
        ("a.xlsx", b"plain text"),
        ("a.json", b"{not json"),
        ("a.csv", b"\xff\xfe\x00\x01"),
        ("a.csv", b""),
        ("", b"x"),
    ] {
        let (status, body) = upload(&app, &key, name, data).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
    }
    let (status, body) = upload(&app, &key, "a.txt", &vec![b'a'; 10 * 1024 * 1024 + 1]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.to_string().contains("larger than 10 MB"), "{body}");
    // A path in a name is no path here.
    let (_, kept) = upload(&app, &key, "..%2F..%2Fetc%2Fx.txt", b"text").await;
    assert!(!kept["name"].as_str().unwrap_or("").contains('/'), "{kept}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_takes_only_the_persons_own_file_of_the_right_kind(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user(&pool, "b@example.com").await;
    let theirs = file(&app, &other).await;
    let (_, text) = upload(&app, &key, "orders.txt", b"hello").await;
    for (given, why) in [
        (theirs.as_str(), "no file you uploaded"),
        (text["id"].as_str().unwrap(), "must be a file of type csv"),
        ("not-an-id", "orders"),
        (&file(&app, &key).await.to_uppercase(), "orders"),
    ] {
        let reply = report_run(&app, &key, given, json!([])).await;
        let (status, body) = said(&reply);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains(why), "{body}");
    }
    assert_eq!(common::count(&pool, "shipments").await, 0);
    assert_eq!(
        report_run(&app, &key, &file(&app, &key).await, json!([]))
            .await
            .status,
        StatusCode::CREATED
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_worker_reads_the_files_of_its_running_job_and_no_others(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let orders = file(&app, &key).await;
    let (_, private) = upload(&app, &key, "private.csv", b"a,b\n1,2\n").await;
    let run = report_run(&app, &key, &orders, json!([])).await;
    let job = job_of(&pool, &run.id()).await;
    let (desk, dummy) = (token(&pool, "demo_desk").await, token(&pool, "dummy").await);
    let read = |who: &str, job: Uuid, attempt: i32, file: &str| {
        let (pool, who) = (pool.clone(), who.to_string());
        let body = json!({ "job_id": job, "attempt": attempt, "file": file });
        async move { raw_json(&internal(&pool), "/internal/v1/runs/files/read", &who, body).await }
    };
    let (status, body) = read(&desk, job, 1, &orders).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, ORDERS.as_bytes())
    );
    assert_eq!(read(&dummy, job, 1, &orders).await.0, StatusCode::FORBIDDEN);
    assert_eq!(read(&desk, job, 2, &orders).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        read(&desk, job, 1, private["id"].as_str().unwrap()).await.0,
        StatusCode::FORBIDDEN
    );
    // Once the run ended, its worker has nothing more to read or write.
    let execution = Uuid::now_v7();
    assert_eq!(
        give(
            &pool,
            &desk,
            job,
            execution,
            "report_csv",
            "r.csv",
            REPORT.as_bytes(),
            false
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    result(&pool, job, execution).await;
    assert_eq!(read(&desk, job, 1, &orders).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        give(
            &pool,
            &desk,
            job,
            execution,
            "report_csv",
            "r.csv",
            REPORT.as_bytes(),
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

async fn raw_json(app: &Router, path: &str, key: &str, body: Value) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_given_back_is_checked_and_belongs_to_the_run(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = report_run(&app, &key, &file(&app, &key).await, json!([])).await;
    let job = job_of(&pool, &run.id()).await;
    let (desk, dummy) = (token(&pool, "demo_desk").await, token(&pool, "dummy").await);
    let execution = Uuid::now_v7();
    let no_week = REPORT.replace("2026-12-13", "last week");
    for (artifact, name, data, why) in [
        ("other_csv", "r.csv", REPORT.as_bytes(), "promises no file"),
        ("report_csv", "r.txt", REPORT.as_bytes(), "must end in .csv"),
        (
            "report_csv",
            "r.csv",
            b"item,quantity\npen,1\n",
            "week_ending",
        ),
        (
            "report_csv",
            "r.csv",
            b"week_ending,item,quantity,total\n",
            "below the first",
        ),
        ("report_csv", "r.csv", no_week.as_bytes(), "week_ending"),
    ] {
        let (status, body) = give(&pool, &desk, job, execution, artifact, name, data, false).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains(why), "{why}: {body}");
        assert!(!body.contains("last week"), "{body}");
    }
    assert_eq!(
        give(
            &pool,
            &dummy,
            job,
            execution,
            "report_csv",
            "r.csv",
            REPORT.as_bytes(),
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Of two executions only the one whose result counts leaves its file.
    let lost = Uuid::now_v7();
    for one in [lost, execution] {
        assert_eq!(
            give(
                &pool,
                &desk,
                job,
                one,
                "report_csv",
                "r.csv",
                REPORT.as_bytes(),
                true
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        view(&app, &key, &run.id()).await["files"],
        json!([]),
        "not before the result"
    );
    result(&pool, job, execution).await;
    let seen = view(&app, &key, &run.id()).await;
    assert_eq!(
        (&seen["state"], seen["files"].as_array().unwrap().len()),
        (&json!("done"), 1),
        "{seen}"
    );
    let one = &seen["files"][0];
    assert_eq!(
        (&one["file"], &one["name"], &one["generated"]),
        (&json!("report_csv"), &json!("r.csv"), &json!(true))
    );
    assert_eq!(one["sha256"], json!(hex::encode(Sha256::digest(REPORT))));
    let path = format!("/v1/files/{}", one["id"].as_str().unwrap());
    assert_eq!(
        raw(&app, Method::GET, &path, &key, vec![]).await.2,
        REPORT.as_bytes()
    );
    let (_, stranger) = user_of(&pool, "c@example.com", "Elsewhere").await;
    assert_eq!(
        raw(&app, Method::GET, &path, &stranger, vec![]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_without_its_promised_file_is_never_shown(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = report_run(&app, &key, &file(&app, &key).await, json!([])).await;
    result(&pool, job_of(&pool, &run.id()).await, Uuid::now_v7()).await;
    let seen = view(&app, &key, &run.id()).await;
    assert_ne!(seen["state"], "done", "{seen}");
    assert_eq!(seen["result"], Value::Null);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn files_are_deleted_in_time_but_never_while_they_are_needed(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!(["folder"])).await;
    let (_, unused) = upload(&app, &key, "unused.csv", b"a,b\n1,2\n").await;
    sqlx::query("UPDATE task_files SET created_at = now() - interval '40 days', used_at = used_at - interval '40 days'")
        .execute(&pool).await.unwrap();
    files::clean(&pool, 30, 100).await.unwrap();
    let path = format!("/v1/files/{}", unused["id"].as_str().unwrap());
    assert_eq!(
        raw(&app, Method::GET, &path, &key, vec![]).await.0,
        StatusCode::NOT_FOUND
    );
    // The report still waits to be delivered.
    assert_eq!(view(&app, &key, &run).await["files"][0]["deleted"], false);
    deliver(&pool, &settings).await;
    files::clean(&pool, 0, 100).await.unwrap();
    assert_eq!(
        view(&app, &key, &run).await["files"][0]["deleted"],
        false,
        "0 keeps them"
    );
    files::clean(&pool, 30, 100).await.unwrap();
    let seen = view(&app, &key, &run).await;
    assert_eq!(
        (&seen["files"][0]["deleted"], &seen["result"]["lines"]),
        (&json!(true), &json!(1)),
        "{seen}"
    );
    let path = format!("/v1/files/{}", seen["files"][0]["id"].as_str().unwrap());
    assert_eq!(
        raw(&app, Method::GET, &path, &key, vec![]).await.0,
        StatusCode::GONE
    );
}

// --------------------------------------------------------------------------------- delivery

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_says_at_once_where_it_cannot_deliver(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let orders = file(&app, &key).await;
    for (to, status, why) in [
        ("folder", StatusCode::CONFLICT, "no folder is set up"),
        ("email", StatusCode::CONFLICT, "no mail server"),
        ("webhook", StatusCode::CONFLICT, "no webhook"),
        ("fax", StatusCode::UNPROCESSABLE_ENTITY, "say folder"),
        (
            "folder:/etc",
            StatusCode::UNPROCESSABLE_ENTITY,
            "only email",
        ),
    ] {
        let reply = report_run(&app, &key, &orders, json!([to])).await;
        let (got, body) = said(&reply);
        assert_eq!(got, status, "{to}: {body}");
        assert!(body.contains(why), "{to}: {body}");
    }
    assert_eq!(common::count(&pool, "shipments").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_folder_gets_the_whole_result_once_with_a_receipt(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!(["folder"])).await;
    let seen = view(&app, &key, &run).await;
    assert_eq!(
        (&seen["state"], &seen["ended"]),
        (&json!("delivering"), &json!(false)),
        "{seen}"
    );
    assert_eq!(seen["result"]["lines"], 1, "the result is there already");
    assert_eq!(deliver(&pool, &settings).await, 1);
    let seen = view(&app, &key, &run).await;
    assert_eq!(
        (&seen["state"], &seen["ended"]),
        (&json!("done"), &json!(true)),
        "{seen}"
    );
    let receipt = &seen["deliveries"][0]["receipt"];
    let at = PathBuf::from(receipt["path"].as_str().unwrap());
    assert!(at.starts_with(&dir.0), "{at:?}");
    assert_eq!(
        std::fs::read_to_string(at.join("orders.csv")).unwrap(),
        REPORT
    );
    assert_eq!(
        receipt["sha256"]["orders.csv"],
        json!(hex::encode(Sha256::digest(REPORT)))
    );
    let result: Value =
        serde_json::from_slice(&std::fs::read(at.join("result.json")).unwrap()).unwrap();
    assert_eq!(
        (&result["result"]["total"], &result["run_id"]),
        (&json!(4.0), &json!(run))
    );
    assert_eq!(deliver(&pool, &settings).await, 0, "nothing is left to do");

    // The Engine stopped right after it wrote the folder: it is found, not written again.
    sqlx::query(
        "UPDATE run_deliveries SET status = 'sending', receipt = NULL, settled_at = NULL,
                        sending_since = now() - interval '1 hour'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(deliver(&pool, &settings).await, 1);
    assert_eq!(view(&app, &key, &run).await["state"], "done");
    // Somebody else's folder of that name is never written over.
    std::fs::write(at.join("orders.csv"), "changed by a person").unwrap();
    sqlx::query("UPDATE run_deliveries SET status = 'waiting', receipt = NULL, settled_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    due_now(&pool).await;
    deliver(&pool, &settings).await;
    assert_eq!(view(&app, &key, &run).await["state"], "undelivered");
    assert_eq!(
        std::fs::read_to_string(at.join("orders.csv")).unwrap(),
        "changed by a person"
    );
}

/// Says what it is told and keeps what it was given.
struct Told {
    outcome: Mutex<Vec<Outcome>>,
    seen: Mutex<Vec<(String, Option<String>, Value)>>,
}

impl Told {
    fn new(outcomes: Vec<Outcome>) -> Told {
        Told {
            outcome: Mutex::new(outcomes),
            seen: Mutex::default(),
        }
    }
}

impl Carrier for Told {
    async fn hand_over(
        &self,
        target: Target,
        recipient: Option<&str>,
        _: Option<(reqwest::Url, Vec<u8>)>,
        parcel: &Parcel,
    ) -> Outcome {
        self.seen.lock().unwrap().push((
            target.name().into(),
            recipient.map(Into::into),
            parcel.result.clone(),
        ));
        self.outcome.lock().unwrap().remove(0)
    }

    async fn look(&self, _: Target, _: &Parcel) -> Option<Outcome> {
        None
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_may_have_arrived_is_never_sent_again_by_itself(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, colleague) = user(&pool, "b@example.com").await;
    let run = done(&pool, &app, &key, json!(["folder"])).await;
    let told = Told::new(vec![
        Outcome::NotSent("busy".into()),
        Outcome::Uncertain("no answer".into()),
        Outcome::Uncertain("no answer".into()),
    ]);
    let go = || deliveries::deliver_due(&pool, None, &settings, &told);
    go().await.unwrap();
    assert_eq!(
        view(&app, &key, &run).await["state"],
        "delivering",
        "tried again by itself"
    );
    assert_eq!(go().await.unwrap(), 0, "not at once");
    due_now(&pool).await;
    go().await.unwrap();
    due_now(&pool).await;
    assert_eq!(go().await.unwrap(), 0);
    let seen = view(&app, &key, &run).await;
    assert_eq!(
        (&seen["state"], &seen["ended"]),
        (&json!("undelivered"), &json!(true)),
        "{seen}"
    );
    assert!(
        seen["message"]
            .as_str()
            .unwrap()
            .contains("nobody knows whether it arrived"),
        "{seen}"
    );

    let path = format!(
        "/v1/runs/{run}/deliveries/{}",
        seen["deliveries"][0]["id"].as_str().unwrap()
    );
    let decide = |key: String, action: &'static str| {
        let (app, path) = (app.clone(), path.clone());
        async move {
            call(
                &app,
                Method::POST,
                &path,
                Some(&key),
                Some(json!({ "action": action })),
            )
            .await
        }
    };
    assert_eq!(
        decide(colleague, "send").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        decide(key.clone(), "burn").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        decide(key.clone(), "send").await.body["state"],
        "delivering"
    );
    go().await.unwrap();
    let after = decide(key.clone(), "arrived").await;
    assert_eq!(after.body["state"], "done", "{}", after.body);
    assert_eq!(
        after.body["deliveries"][0]["receipt"]["confirmedBy"],
        "person"
    );
    assert_eq!(
        decide(key, "send").await.status,
        StatusCode::CONFLICT,
        "it is settled"
    );
    assert_eq!(told.seen.lock().unwrap().len(), 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_email_or_webhook_the_engine_lost_sight_of_is_uncertain(pool: PgPool) {
    register(&pool).await;
    let settings = Settings {
        folder: None,
        mail: Some(smtp(1, Security::None, None)),
    };
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!(["email"])).await;
    sqlx::query("UPDATE run_deliveries SET status = 'sending', attempts = 1, sending_since = now() - interval '1 hour'")
        .execute(&pool).await.unwrap();
    let told = Told::new(vec![]);
    deliveries::deliver_due(&pool, None, &settings, &told)
        .await
        .unwrap();
    let seen = view(&app, &key, &run).await;
    assert_eq!(seen["deliveries"][0]["status"], "uncertain", "{seen}");
    assert!(told.seen.lock().unwrap().is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn nothing_is_sent_for_a_run_that_was_removed_or_failed_or_a_person_who_left(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let status = |pool: PgPool, run: String| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT d.status FROM run_deliveries d JOIN tracking_requests r ON r.shipment_id = d.shipment_id WHERE r.id = $1",
        ).bind(Uuid::parse_str(&run).unwrap()).fetch_one(&pool).await.unwrap()
    };
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!(["folder"])).await;
    assert_eq!(
        call(
            &app,
            Method::DELETE,
            &format!("/v1/runs/{run}"),
            Some(&key),
            None
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    let (gone, theirs) = user(&pool, "b@example.com").await;
    let left = done(&pool, &app, &theirs, json!(["folder"])).await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();
    deliver(&pool, &settings).await;
    assert_eq!(status(pool.clone(), run).await, "dropped");
    assert_eq!(status(pool.clone(), left).await, "dropped");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}

// ------------------------------------------------------------------------------------- mail

#[derive(Clone, Copy, PartialEq)]
enum Server {
    Takes,
    RefusesTheRecipient,
    HangsUpAfterTheMessage,
}

fn smtp(port: u16, security: Security, login: Option<(&str, &str)>) -> MailSettings {
    MailSettings {
        host: "localhost".into(),
        port,
        security,
        login: login.map(|(u, p)| (u.into(), p.into())),
        from: "results@desk.example.com".into(),
        tls: Arc::new(roots(None)),
    }
}

fn roots(ca: Option<&[u8]>) -> rustls::ClientConfig {
    let mut store = rustls::RootCertStore::empty();
    if let Some(der) = ca {
        store
            .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
            .unwrap();
    }
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth()
}

#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A mail server for one conversation: what it was told.
async fn converse(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    kind: Server,
    greet: bool,
) -> Vec<String> {
    let mut wire = BufReader::new(stream);
    let mut heard = Vec::new();
    if greet {
        wire.write_all(b"220 ready\r\n").await.unwrap();
    }
    let mut data = false;
    loop {
        let mut line = String::new();
        if wire.read_line(&mut line).await.unwrap_or(0) == 0 {
            return heard;
        }
        let line = line.trim_end().to_string();
        heard.push(line.clone());
        let answer = match line.split(' ').next().unwrap() {
            _ if data => {
                if line != "." {
                    continue;
                }
                data = false;
                if kind == Server::HangsUpAfterTheMessage {
                    return heard;
                }
                "250 queued as 42"
            }
            "EHLO" => "250-hello\r\n250-STARTTLS\r\n250 AUTH PLAIN",
            "AUTH" => "235 welcome",
            "STARTTLS" => {
                wire.write_all(b"220 go\r\n").await.unwrap();
                return heard;
            }
            "RCPT" if kind == Server::RefusesTheRecipient => "550 no such person",
            "DATA" => {
                data = true;
                "354 go on"
            }
            "QUIT" => "221 bye",
            _ => "250 ok",
        };
        wire.write_all(format!("{answer}\r\n").as_bytes())
            .await
            .unwrap();
    }
}

async fn mail_server(kind: Server) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (
        port,
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            converse(stream, kind, true).await
        }),
    )
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_is_emailed_to_the_person_with_its_files(pool: PgPool) {
    register(&pool).await;
    let (port, server) = mail_server(Server::Takes).await;
    let settings = Settings {
        folder: None,
        mail: Some(smtp(port, Security::None, Some(("desk", "s3cret")))),
    };
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!(["email"])).await;
    deliver(&pool, &settings).await;
    let seen = view(&app, &key, &run).await;
    assert_eq!(seen["state"], "done", "{seen}");
    let one = &seen["deliveries"][0];
    assert_eq!(one["recipient"], "a@example.com");
    assert!(
        one["receipt"]["serverReply"]
            .as_str()
            .unwrap()
            .contains("queued as 42"),
        "{one}"
    );
    let heard = server.await.unwrap().join("\n");
    assert!(heard.contains("RCPT TO:<a@example.com>"), "{heard}");
    assert!(heard.contains("orders.csv"), "{heard}");
    use base64::Engine as _;
    assert!(
        heard
            .replace('\n', "")
            .contains(&base64::engine::general_purpose::STANDARD.encode(REPORT)),
        "{heard}"
    );
    assert!(!seen.to_string().contains("s3cret"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_email_failed_and_one_without_an_answer_is_uncertain(pool: PgPool) {
    register(&pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    for (kind, status) in [
        (Server::RefusesTheRecipient, "failed"),
        (Server::HangsUpAfterTheMessage, "uncertain"),
    ] {
        let (port, _server) = mail_server(kind).await;
        let settings = Settings {
            folder: None,
            mail: Some(smtp(port, Security::None, None)),
        };
        let app = app(&pool, &settings);
        let run = done(&pool, &app, &key, json!(["email"])).await;
        deliver(&pool, &settings).await;
        let seen = view(&app, &key, &run).await;
        assert_eq!(
            (&seen["deliveries"][0]["status"], &seen["state"]),
            (&json!(status), &json!("undelivered")),
            "{seen}"
        );
        assert_eq!(seen["result"]["lines"], 1, "the result stays");
    }
}

/// The sign-in and the mail go over TLS only, to a server whose certificate is valid.
#[tokio::test]
async fn mail_is_encrypted_and_a_false_server_gets_no_password() {
    use courier_engine::services::mail::{Mail, send};
    let dir = Dir::new();
    let (cert, key) = (dir.0.join("cert.pem"), dir.0.join("key.pem"));
    let made = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "2",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
        ])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output()
        .expect("openssl is needed");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    use base64::Engine as _;
    let der = |path: &Path| -> Vec<u8> {
        let text = std::fs::read_to_string(path).unwrap();
        let inner: String = text.lines().filter(|l| !l.starts_with("-----")).collect();
        base64::engine::general_purpose::STANDARD
            .decode(inner)
            .unwrap()
    };
    let (cert, key) = (der(&cert), der(&key));
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert.clone())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()),
            )
            .unwrap(),
    ));
    let mail = Mail {
        to: "a@example.com",
        subject: "Result",
        text: "hello",
        attachments: &[],
        id: "1",
    };
    for security in [Security::Tls, Security::StartTls] {
        for trusted in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = acceptor.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut heard = Vec::new();
                if security == Security::StartTls {
                    heard = converse(&mut stream, Server::Takes, true).await;
                }
                if let Ok(stream) = acceptor.accept(stream).await {
                    heard.extend(converse(stream, Server::Takes, security == Security::Tls).await);
                }
                heard
            });
            let mut settings = smtp(port, security, Some(("desk", "s3cret")));
            if trusted {
                settings.tls = Arc::new(roots(Some(&cert)));
            }
            let outcome = send(&settings, &mail).await;
            let heard = server.await.unwrap();
            let signed_in = heard.iter().position(|l| l.starts_with("AUTH"));
            if trusted {
                assert!(
                    matches!(outcome, Outcome::Sent(_)),
                    "{security:?}: {outcome:?}"
                );
                let encrypted = heard.iter().position(|l| l == "STARTTLS");
                assert!(signed_in > encrypted, "{heard:?}");
            } else {
                assert!(
                    matches!(outcome, Outcome::NotSent(_)),
                    "{security:?}: {outcome:?}"
                );
                assert_eq!(signed_in, None, "{heard:?}");
            }
        }
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_an_admins_list_lets_results_go_to_others(pool: PgPool) {
    register(&pool).await;
    let settings = Settings {
        folder: None,
        mail: Some(smtp(1, Security::None, None)),
    };
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, boss) = org_admin(&pool, "boss@example.com").await;
    let (_, platform) = admin(&pool, "root@example.com").await;
    let orders = file(&app, &key).await;
    let to = json!(["email:Books@Partner.example.com"]);
    assert_eq!(
        report_run(&app, &key, &orders, to.clone()).await.status,
        StatusCode::CONFLICT
    );
    let add = |who: String| {
        let app = app.clone();
        async move {
            call(
                &app,
                Method::POST,
                "/v1/recipients",
                Some(&who),
                Some(json!({ "address": "books@partner.example.com" })),
            )
            .await
        }
    };
    assert_eq!(add(key.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(add(platform).await.status, StatusCode::FORBIDDEN);
    for _ in 0..2 {
        assert_eq!(add(boss.clone()).await.status, StatusCode::CREATED);
    }
    assert_eq!(
        get(&app, "/v1/recipients", &key).await.body["items"],
        json!(["books@partner.example.com"])
    );
    let (_, elsewhere) = user_of(&pool, "c@example.com", "Elsewhere").await;
    assert_eq!(
        get(&app, "/v1/recipients", &elsewhere).await.body["items"],
        json!([])
    );
    assert_eq!(
        report_run(&app, &elsewhere, &file(&app, &elsewhere).await, to.clone())
            .await
            .status,
        StatusCode::CONFLICT
    );
    let run = done(&pool, &app, &key, to).await;
    // Taken off the list before it went out: nothing goes there.
    let path = "/v1/recipients/books@partner.example.com";
    assert_eq!(
        call(&app, Method::DELETE, path, Some(&boss), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let told = Told::new(vec![]);
    deliveries::deliver_due(&pool, None, &settings, &told)
        .await
        .unwrap();
    let seen = view(&app, &key, &run).await;
    assert_eq!(
        (&seen["state"], &seen["deliveries"][0]["status"]),
        (&json!("undelivered"), &json!("dropped")),
        "{seen}"
    );
    let audited: Vec<String> =
        sqlx::query_scalar("SELECT details::text FROM audit_log WHERE action LIKE 'recipient.%'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(audited.len(), 3);
    assert!(
        audited
            .iter()
            .all(|d| d.contains("partner.example.com") && !d.contains("books")),
        "{audited:?}"
    );
}

// -------------------------------------------------------------------------------- schedules

async fn plan(app: &Router, key: &str, extra: Value) -> Reply {
    let mut body = json!({ "task": "demo-desk", "request": "summary", "inputs": { "text": "one two" },
                           "cron": "0 8 * * 1", "timezone": "Asia/Kolkata" });
    for (name, value) in extra.as_object().unwrap() {
        body[name] = value.clone();
    }
    call(app, Method::POST, "/v1/schedules", Some(key), Some(body)).await
}

async fn make_due(pool: &PgPool, ago: &str) {
    sqlx::query("UPDATE task_schedules SET next_run_at = now() - $1::interval WHERE next_run_at IS NOT NULL")
        .bind(ago).execute(pool).await.unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_schedule_starts_the_run_at_its_time_once(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user(&pool, "b@example.com").await;
    let made = plan(
        &app,
        &key,
        json!({ "request": "report", "deliver": ["folder"],
        "inputs": { "orders": file(&app, &key).await, "week_ending": "2026-12-13" } }),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    // 08:00 in India is 02:30 UTC.
    assert!(
        made.body["next_run_at"]
            .as_str()
            .unwrap()
            .contains("T02:30:00"),
        "{}",
        made.body
    );
    assert!(
        !schedules::fire_one(&pool, &settings).await.unwrap(),
        "not yet"
    );
    make_due(&pool, "1 minute").await;
    // Two Engines at once: one run.
    let (one, two) = tokio::join!(
        schedules::fire_one(&pool, &settings),
        schedules::fire_one(&pool, &settings)
    );
    assert!(one.unwrap() ^ two.unwrap());
    let runs = get(&app, "/v1/runs", &key).await.body;
    assert_eq!(runs["items"].as_array().unwrap().len(), 1, "{runs}");
    let path = format!("/v1/schedules/{}", made.id());
    let seen = get(&app, &path, &key).await.body;
    assert_eq!(
        seen["last_times"][0]["run_id"], runs["items"][0]["id"],
        "{seen}"
    );
    assert_eq!(
        view(&app, &key, runs["items"][0]["id"].as_str().unwrap()).await["deliveries"][0]["target"],
        "folder"
    );
    // Its file may not be taken from under it, and nobody else sees it.
    let orders = seen["inputs"]["orders"].as_str().unwrap();
    assert_eq!(
        raw(
            &app,
            Method::DELETE,
            &format!("/v1/files/{orders}"),
            &key,
            vec![]
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    for (method, at) in [
        (Method::GET, path.clone()),
        (Method::DELETE, path.clone()),
        (Method::POST, format!("{path}/pause")),
    ] {
        assert_eq!(
            call(&app, method, &at, Some(&other), None).await.status,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        call(&app, Method::DELETE, &path, Some(&key), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_schedule_that_cannot_work_is_refused_when_it_is_made(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    for (extra, status, why) in [
        (
            json!({ "cron": "* * * * *" }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "cron",
        ),
        (
            json!({ "cron": "0 8 30 2 *" }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "never",
        ),
        (
            json!({ "cron": "every day" }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "cron",
        ),
        (
            json!({ "timezone": "Mars/Base" }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "timezone",
        ),
        (
            json!({ "inputs": {} }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "text",
        ),
        (
            json!({ "deliver": ["folder"] }),
            StatusCode::CONFLICT,
            "not delivered anywhere",
        ),
        (json!({ "task": "fly" }), StatusCode::NOT_FOUND, "fly"),
        (
            json!({ "request": "order", "inputs": { "item": "pen", "quantity": 1 } }),
            StatusCode::CONFLICT,
            "confirm_repeats",
        ),
    ] {
        let reply = plan(&app, &key, extra.clone()).await;
        assert_eq!(reply.status, status, "{extra}: {}", reply.body);
        assert!(
            reply.body.to_string().contains(why),
            "{extra}: {}",
            reply.body
        );
    }
    for _ in 0..20 {
        assert_eq!(
            plan(&app, &key, json!({})).await.status,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        plan(&app, &key, json!({})).await.status,
        StatusCode::CONFLICT
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_missed_time_is_said_and_a_schedule_that_keeps_failing_is_paused(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let settings = Settings::default();
    let (who, key) = user(&pool, "a@example.com").await;
    let made = plan(&app, &key, json!({})).await;
    let path = format!("/v1/schedules/{}", made.id());
    make_due(&pool, "3 hours").await;
    assert!(schedules::fire_one(&pool, &settings).await.unwrap());
    let seen = get(&app, &path, &key).await.body;
    assert!(
        seen["last_times"][0]["note"]
            .as_str()
            .unwrap()
            .starts_with("Missed"),
        "{seen}"
    );
    assert!(
        seen["next_run_at"].is_string() && seen["paused"].is_null(),
        "{seen}"
    );
    assert_eq!(
        common::count(&pool, "shipments").await,
        0,
        "a late run is not made up for"
    );

    // The task goes away: each time says why, and after ten the schedule stops.
    sqlx::query("UPDATE providers SET enabled = false WHERE code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..10 {
        make_due(&pool, "1 second").await;
        assert!(schedules::fire_one(&pool, &settings).await.unwrap());
    }
    let seen = get(&app, &path, &key).await.body;
    assert!(
        seen["paused"]
            .as_str()
            .unwrap()
            .starts_with("Refused 10 times"),
        "{seen}"
    );
    sqlx::query("UPDATE providers SET enabled = true WHERE code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    let again = call(
        &app,
        Method::POST,
        &format!("{path}/resume"),
        Some(&key),
        None,
    )
    .await;
    assert!(
        again.body["paused"].is_null() && again.body["next_run_at"].is_string(),
        "{}",
        again.body
    );

    // Somebody who left gets no more runs.
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(who)
        .execute(&pool)
        .await
        .unwrap();
    make_due(&pool, "1 minute").await;
    assert!(schedules::fire_one(&pool, &settings).await.unwrap());
    assert!(!schedules::fire_one(&pool, &settings).await.unwrap());
    assert_eq!(common::count(&pool, "shipments").await, 0);
}

/// The next set time as PostgreSQL's zones have it, over both changes of the clock.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_set_time_is_the_persons_clock(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let made = plan(
        &app,
        &key,
        json!({ "cron": "30 8 * * *", "timezone": "europe/berlin" }),
    )
    .await;
    assert_eq!(made.body["timezone"], "Europe/Berlin", "{}", made.body);
    let local: String = sqlx::query_scalar(
        "SELECT to_char(next_run_at AT TIME ZONE 'Europe/Berlin', 'HH24:MI') FROM task_schedules",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(local, "08:30");
}

// ------------------------------------------------------------------------------- the AI side

/// A task being built is tried with the person's example file, and what it gives is judged as
/// a worker's is.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_task_with_files_is_tried_with_the_persons_file(pool: PgPool) {
    const TOKEN: &str = "repair-token-for-tests-0123456789abcdef";
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(TOKEN.into());
    let service = api::internal::router(AppState::new(pool.clone(), config));
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user(&pool, "b@example.com").await;
    let asked = call(
        &app,
        Method::POST,
        "/v1/task-requests",
        Some(&key),
        Some(json!({ "need": "a weekly report of my orders" })),
    )
    .await;
    let claim = || async {
        let reply = call(
            &service,
            Method::POST,
            "/internal/v1/repairs/claim",
            Some(TOKEN),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        (
            reply.id(),
            reply.body["claim_token"].as_str().unwrap().to_string(),
        )
    };
    let tell = |task: (String, String), what: String, method: Method, body: Option<Value>| {
        let service = service.clone();
        async move {
            call_with_claim(
                &service,
                method,
                &format!("/internal/v1/repairs/{}/{what}", task.0),
                Some(TOKEN),
                Some(&task.1),
                body,
            )
            .await
        }
    };
    let read = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../tasks/demo-desk")
                .join(name),
        )
        .unwrap()
    };
    let mut task: Value = serde_json::from_str(&read("task.json")).unwrap();
    task["id"] = json!("weekreport");
    let mut service_json: Value = serde_json::from_str(&read("service.json")).unwrap();
    service_json.as_object_mut().unwrap().remove("test");
    service_json["title"] = json!("Week report");
    let draft = claim().await;
    let reply = tell(
        draft,
        "draft".into(),
        Method::POST,
        Some(json!({
        "spec": { "id": "weekreport", "hosts": ["orders.example.com"] },
        "task_json": task.to_string(), "service_json": service_json.to_string() })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);

    let approve = |file: String| {
        let (app, key, id) = (app.clone(), key.clone(), asked.id());
        async move {
            call(
                &app,
                Method::POST,
                &format!("/v1/task-requests/{id}/approve"),
                Some(&key),
                Some(json!({ "examples": {
                "summary": { "text": "my words" }, "order": { "item": "pen", "quantity": 1 },
                "report": { "orders": file, "week_ending": "2026-12-13" } } })),
            )
            .await
        }
    };
    let foreign = approve(file(&app, &other).await).await;
    assert_eq!(
        foreign.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        foreign.body
    );
    let mine = file(&app, &key).await;
    let good = approve(mine.clone()).await;
    assert_eq!(good.status, StatusCode::OK, "{}", good.body);
    let build = claim().await;
    let got = tell(build.clone(), format!("files/{mine}"), Method::GET, None).await;
    assert_eq!((got.status, got.body), (StatusCode::OK, json!(ORDERS)));
    let (_, private) = upload(&app, &key, "private.csv", b"a,b\n1,2\n").await;
    let got = tell(
        build.clone(),
        format!("files/{}", private["id"].as_str().unwrap()),
        Method::GET,
        None,
    )
    .await;
    assert_eq!(got.status, StatusCode::NOT_FOUND);

    use base64::Engine as _;
    let result = |files: Value| json!({ "request": "report", "result": { "lines": 1, "total": 4.0 }, "files": files });
    let one = |data: &str| json!([{ "artifact": "report_csv", "name": "r.csv", "data": base64::engine::general_purpose::STANDARD.encode(data) }]);
    for (files, good) in [
        (json!([]), false),
        (one("item\npen\n"), false),
        (one(REPORT), true),
    ] {
        let reply = tell(
            build.clone(),
            "trial-result".into(),
            Method::POST,
            Some(result(files.clone())),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(
            reply.body["problems"] == json!([]),
            good,
            "{files}: {}",
            reply.body
        );
    }
}

// ------------------------------------------------------------------- the review's findings

/// Ten million lines of one cell are a file like any other, not a gigabyte of memory.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_file_of_many_short_lines_is_taken_and_comes_back_whole(pool: PgPool) {
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let mut data = vec![b'\n'; 9_000_000];
    data[0] = b'a';
    *data.last_mut().unwrap() = b'z';
    let (status, kept) = upload(&app, &key, "many.csv", &data).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let path = format!("/v1/files/{}", kept["id"].as_str().unwrap());
    let (_, headers, back) = raw(&app, Method::GET, &path, &key, vec![]).await;
    assert_eq!(headers["content-length"], "9000000");
    assert!(back == data, "read in parts, and whole");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_schedule_never_repeats_what_became_irreversible(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let made = plan(&app, &key, json!({})).await;
    sqlx::query(
        "UPDATE providers SET task_definition =
                jsonb_set(task_definition, '{requests,summary,once}', 'true') WHERE code = 'demo_desk'",
    )
    .execute(&pool)
    .await
    .unwrap();
    make_due(&pool, "1 minute").await;
    assert!(
        schedules::fire_one(&pool, &Settings::default())
            .await
            .unwrap()
    );
    let seen = get(&app, &format!("/v1/schedules/{}", made.id()), &key)
        .await
        .body;
    assert!(
        seen["paused"]
            .as_str()
            .unwrap()
            .contains("cannot be undone"),
        "{seen}"
    );
    assert_eq!(common::count(&pool, "shipments").await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_missed_time_is_counted(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let made = plan(
        &app,
        &key,
        json!({ "cron": "0 * * * *", "timezone": "UTC" }),
    )
    .await;
    sqlx::query(
        "UPDATE task_schedules SET next_run_at = date_trunc('hour', now()) - interval '5 hours'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        schedules::fire_one(&pool, &Settings::default())
            .await
            .unwrap()
    );
    let seen = get(&app, &format!("/v1/schedules/{}", made.id()), &key)
        .await
        .body;
    let note = seen["last_times"][0]["note"].as_str().unwrap();
    assert!(
        note.starts_with("Missed") && note.contains("5 later set time"),
        "{note}"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn files_kept_with_their_run_go_with_it(pool: PgPool) {
    register(&pool).await;
    let dir = Dir::new();
    let settings = folder(&dir);
    let app = app(&pool, &settings);
    let (_, key) = user(&pool, "a@example.com").await;
    let run = done(&pool, &app, &key, json!([])).await;
    sqlx::query("UPDATE task_files SET used_at = now() - interval '2 days' WHERE job_id IS NULL")
        .execute(&pool)
        .await
        .unwrap();
    let left = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_files")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    files::clean(&pool, 0, 100).await.unwrap();
    assert_eq!(left().await, 2, "its run still names the upload");
    // Removed: what the run gave goes at once.
    let path = format!("/v1/runs/{run}");
    assert_eq!(
        call(&app, Method::DELETE, &path, Some(&key), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(left().await, 1);
    sqlx::query("UPDATE shipments SET inputs = '{}', inputs_key = NULL, archived_at = now(), purged_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    files::clean(&pool, 0, 100).await.unwrap();
    assert_eq!(left().await, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_person_whose_runs_gave_too_much_starts_no_run_that_gives_more(pool: PgPool) {
    register(&pool).await;
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    done(&pool, &app, &key, json!([])).await;
    sqlx::query("UPDATE task_files SET size = 1024 * 1024 * 1024 WHERE job_id IS NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    let (_, other) = upload(
        &app,
        &key,
        "more.csv",
        ORDERS.replace("pen", "ink").as_bytes(),
    )
    .await;
    let reply = report_run(&app, &key, other["id"].as_str().unwrap(), json!([])).await;
    assert_eq!(
        reply.body["error"]["code"], "too_many_files",
        "{}",
        reply.body
    );
    assert_eq!(
        plan(&app, &key, json!({})).await.status,
        StatusCode::CREATED
    );
}

/// One slow sender takes one place, whatever they try; everybody else goes on.
#[sqlx::test(migrator = "MIGRATOR")]
async fn a_person_sends_one_file_at_a_time(pool: PgPool) {
    let app = plain_app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user(&pool, "b@example.com").await;
    let slow = Request::builder()
        .method(Method::POST)
        .uri("/v1/files?name=slow.csv")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >()))
        .unwrap();
    let sending = tokio::spawn(app.clone().oneshot(slow));
    let mut refused = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (status, body) = upload(&app, &key, "two.csv", b"a,b\n1,2\n").await;
        if status == StatusCode::CONFLICT {
            refused = body;
            break;
        }
    }
    assert_eq!(refused["error"]["code"], "upload_under_way", "{refused}");
    file(&app, &other).await;
    // Hung up: their turn is over.
    sending.abort();
    let _ = sending.await;
    file(&app, &key).await;
}
