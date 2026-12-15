//! DAF v3 Phase 14: a person describes any need; the AI drafts the task, the person approves it
//! with examples, the AI builds and tries it, and it is repaired later. What cannot be done is
//! said. A request is its person's alone.

mod common;

use std::path::Path;

use axum::{Router, http::Method, http::StatusCode};
use common::{Reply, admin, app, call, call_with_claim, get, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        interventions::{self, Asked, Question},
        repairs::{self, Finish},
        retention, task_requests, tasks,
    },
    state::AppState,
    task::general,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const TOKEN: &str = "repair-token-for-tests-0123456789abcdef";

fn internal(pool: &PgPool) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(TOKEN.into());
    api::internal::router(AppState::new(pool.clone(), config))
}

async fn post(pool: &PgPool, key: &str, path: &str, body: Value) -> Reply {
    call(&app(pool), Method::POST, path, Some(key), Some(body)).await
}

async fn ask(pool: &PgPool, key: &str, need: &str) -> String {
    let reply = post(pool, key, "/v1/task-requests", json!({ "need": need })).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["state"], "drafting");
    reply.id()
}

async fn view(pool: &PgPool, key: &str, id: &str) -> Value {
    let reply = get(&app(pool), &format!("/v1/task-requests/{id}"), key).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.body
}

/// A task's two files as the AI service writes them: the demo task's, under another name.
fn files(id: &str) -> (String, String) {
    let read = |name: &str| -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks/demo-desk");
        serde_json::from_str(&std::fs::read_to_string(path.join(name)).unwrap()).unwrap()
    };
    let (mut task, mut service) = (read("task.json"), read("service.json"));
    task["id"] = json!(id);
    service["title"] = json!("Word counter");
    service.as_object_mut().unwrap().remove("test");
    without_files(&mut task, &mut service);
    (task.to_string(), service.to_string())
}

/// The demo task without its request with files (tests/daf_phase15.rs has those).
fn without_files(task: &mut Value, service: &mut Value) {
    task["requestTypes"]
        .as_object_mut()
        .unwrap()
        .remove("report");
    service["requests"]
        .as_object_mut()
        .unwrap()
        .remove("report");
    task["stages"]
        .as_object_mut()
        .unwrap()
        .remove("make_report");
    let not_it = |v: &mut Vec<Value>| v.retain(|one| one != "make_report");
    not_it(task["stages"]["queue"]["next"].as_array_mut().unwrap());
    for s in task["exceptions"]["signatures"].as_array_mut().unwrap() {
        not_it(s["stages"].as_array_mut().unwrap());
    }
    task["artifacts"]
        .as_object_mut()
        .unwrap()
        .retain(|name, _| !name.starts_with("report_"));
    task["delivery"]
        .as_array_mut()
        .unwrap()
        .retain(|d| d["requestTypes"] != json!(["report"]));
}

fn draft_of(id: &str) -> Value {
    let (task_json, service_json) = files(id);
    json!({ "spec": { "id": id, "hosts": ["words.example.com"] },
            "task_json": task_json, "service_json": service_json })
}

struct Claimed {
    id: Uuid,
    token: Uuid,
    kind: String,
    request: Value,
    body: Value,
}

async fn claim(pool: &PgPool) -> Claimed {
    let reply = call(
        &internal(pool),
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let uuid = |name: &str| Uuid::parse_str(reply.body[name].as_str().unwrap()).unwrap();
    Claimed {
        id: uuid("id"),
        token: uuid("claim_token"),
        kind: reply.body["kind"].as_str().unwrap().into(),
        request: reply.body["request"].clone(),
        body: reply.body.clone(),
    }
}

async fn tell(pool: &PgPool, task: &Claimed, what: &str, body: Value) -> Reply {
    call_with_claim(
        &internal(pool),
        Method::POST,
        &format!("/internal/v1/repairs/{}/{what}", task.id),
        Some(TOKEN),
        Some(&task.token.to_string()),
        Some(body),
    )
    .await
}

fn examples() -> Value {
    json!({ "examples": { "summary": { "text": "my own words" },
                          "order": { "item": "pen", "quantity": 1 } } })
}

/// A request drafted as task `code`.
async fn drafted(pool: &PgPool, key: &str, code: &str) -> String {
    let id = ask(pool, key, "count the words of my letters").await;
    let task = claim(pool).await;
    assert_eq!(task.kind, "draft_task");
    let reply = tell(pool, &task, "draft", draft_of(code)).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    id
}

/// One approved, with its build claimed.
async fn building(pool: &PgPool, key: &str, code: &str) -> (String, Claimed) {
    let id = drafted(pool, key, code).await;
    let reply = post(
        pool,
        key,
        &format!("/v1/task-requests/{id}/approve"),
        examples(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let task = claim(pool).await;
    assert_eq!(task.kind, "new_task");
    (id, task)
}

fn failed(extra: Value) -> Finish {
    let mut body = json!({ "status": "failed", "reason": "the trial did not pass" });
    for (name, value) in extra.as_object().unwrap() {
        body[name] = value.clone();
    }
    serde_json::from_value(body).unwrap()
}

async fn finish(pool: &PgPool, task: &Claimed, outcome: &Finish) {
    assert!(
        repairs::finish(pool, task.id, task.token, outcome)
            .await
            .unwrap()
    );
}

/// The task's files are installed and the Engine started again, as after a merge. Its queue
/// is the demo task's: the topology file is compiled in.
async fn install(pool: &PgPool) {
    let dir = std::env::temp_dir().join(format!("daf14-{}", Uuid::now_v7()));
    let home = dir.join("demo-desk");
    std::fs::create_dir_all(&home).unwrap();
    let (task, service) = files("demo-desk");
    std::fs::write(home.join("task.json"), task).unwrap();
    std::fs::write(home.join("service.json"), service).unwrap();
    let done = tasks::register(pool, &dir).await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(done.tasks, ["demo_desk"], "{done:?}");
}

// ------------------------------------------------------------------------------- the flow

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_need_becomes_a_draft_an_approved_build_and_a_first_result(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = post(
        &pool,
        &key,
        "/v1/task-requests",
        json!({ "need": "  count my words ", "site": "words.example.com/count" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let id = reply.id();
    let path = format!("/v1/task-requests/{id}");

    let task = claim(&pool).await;
    assert_eq!(task.kind, "draft_task");
    assert_eq!(
        task.request,
        json!({ "need": "count my words", "site": "https://words.example.com/count" })
    );
    // Not approved before there is a draft.
    let early = post(&pool, &key, &format!("{path}/approve"), examples()).await;
    assert_eq!(early.status, StatusCode::CONFLICT);

    assert_eq!(
        tell(&pool, &task, "draft", draft_of("wordcount"))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "waiting_for_approval");
    assert_eq!(shown["task"], "wordcount");
    assert_eq!(shown["draft"]["title"], "Word counter");
    assert_eq!(shown["draft"]["sites"], json!(["words.example.com"]));
    assert_eq!(shown["draft"]["requests"][0]["cannot_be_undone"], true);
    assert!(
        shown["draft"]["shared"]
            .as_str()
            .unwrap()
            .contains("Everybody")
    );
    // Nothing is built before the approval.
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE kind = 'new_task'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(open, 0);

    // The examples are checked by what the draft says.
    for (body, field) in [
        (json!({ "examples": {} }), "missing"),
        (
            json!({ "examples": { "summary": { "text": "" }, "order": { "item": "pen", "quantity": 1 } } }),
            "problems",
        ),
    ] {
        let reply = post(&pool, &key, &format!("{path}/approve"), body).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            reply.body
        );
        assert!(
            reply.body["error"]["details"][field].is_array(),
            "{}",
            reply.body
        );
    }
    let mut unknown = examples();
    unknown["examples"]["fly"] = json!({});
    let reply = post(&pool, &key, &format!("{path}/approve"), unknown).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);

    let reply = post(&pool, &key, &format!("{path}/approve"), examples()).await;
    assert_eq!(reply.body["state"], "building", "{}", reply.body);
    // Twice is refused and opens nothing more.
    let again = post(&pool, &key, &format!("{path}/approve"), examples()).await;
    assert_eq!(again.status, StatusCode::CONFLICT);

    let build = claim(&pool).await;
    assert_eq!(build.kind, "new_task");
    assert_eq!(build.body["adapter_key"], "wordcount");
    assert_eq!(build.request["spec"]["id"], "wordcount");
    assert_eq!(build.request["examples"], examples()["examples"]);

    // A result of another shape is the AI's to fix and is not shown.
    let wrong = tell(
        &pool,
        &build,
        "trial-result",
        json!({ "request": "summary", "result": { "words": "three" } }),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::OK);
    assert!(!wrong.body["problems"].as_array().unwrap().is_empty());
    assert_eq!(view(&pool, &key, &id).await["first_results"], Value::Null);
    let good = json!({ "words": 3, "characters": 12, "longest_word": "words" });
    let right = tell(
        &pool,
        &build,
        "trial-result",
        json!({ "request": "summary", "result": good }),
    )
    .await;
    assert_eq!(right.body["problems"], json!([]));
    assert_eq!(
        view(&pool, &key, &id).await["first_results"],
        json!({ "summary": good })
    );
    // Something the task does not do.
    let nothing = tell(
        &pool,
        &build,
        "trial-result",
        json!({ "request": "fly", "result": {} }),
    )
    .await;
    assert_eq!(nothing.status, StatusCode::NOT_FOUND);

    finish(
        &pool,
        &build,
        &Finish::Published {
            commit_sha: "ab12".into(),
            summary: "a word counter".into(),
            proven: false,
            record: None,
        },
    )
    .await;
    assert_eq!(view(&pool, &key, &id).await["state"], "in_review");
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    repairs::merged(&pool, build.id, "ab12").await.unwrap();
    assert_eq!(view(&pool, &key, &id).await["state"], "installing");
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_installed_task_is_ready_for_everybody(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user_of(&pool, "b@example.com", "Other Ltd").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    finish(
        &pool,
        &build,
        &Finish::Published {
            commit_sha: "ab12".into(),
            summary: "a word counter".into(),
            proven: false,
            record: None,
        },
    )
    .await;
    // The compiled topology knows the demo task's queue only.
    sqlx::query("ALTER TABLE task_requests DROP CONSTRAINT task_requests_code_check")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task_requests SET code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    install(&pool).await;
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "ready", "{shown}");
    let run = post(
        &pool,
        &other,
        "/v1/tasks/demo-desk/runs",
        json!({ "request": "summary", "inputs": { "text": "one three" } }),
    )
    .await;
    assert_eq!(run.status, StatusCode::CREATED, "{}", run.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_cannot_be_done_is_answered_with_the_reason(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let id = ask(&pool, &key, "make it rain tomorrow").await;
    let task = claim(&pool).await;
    let empty = tell(&pool, &task, "draft", json!({ "not_possible": " " })).await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    let reply = tell(
        &pool,
        &task,
        "draft",
        json!({ "not_possible": "No website or calculation can change the weather." }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "not_possible");
    assert_eq!(
        shown["message"],
        "This cannot be done: No website or calculation can change the weather."
    );
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);

    // Put differently, it is drafted again with what was said.
    let path = format!("/v1/task-requests/{id}/revise");
    let reply = post(
        &pool,
        &key,
        &path,
        json!({ "comment": "only tell me whether it will rain" }),
    )
    .await;
    assert_eq!(reply.body["state"], "drafting", "{}", reply.body);
    let again = claim(&pool).await;
    assert_eq!(
        again.request["comment"],
        "only tell me whether it will rain"
    );

    // A site that lets no automated visitor in, found while building.
    let (id, build) = {
        tell(&pool, &again, "draft", draft_of("rain")).await;
        post(
            &pool,
            &key,
            &format!("/v1/task-requests/{id}/approve"),
            examples(),
        )
        .await;
        (id, claim(&pool).await)
    };
    finish(&pool, &build, &failed(json!({ "bot_wall": true }))).await;
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "not_possible");
    assert!(
        shown["message"]
            .as_str()
            .unwrap()
            .contains("automated visitors")
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_is_changed_until_the_person_agrees(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let id = drafted(&pool, &key, "wordcount").await;
    let path = format!("/v1/task-requests/{id}/revise");
    let empty = post(&pool, &key, &path, json!({ "comment": "  " })).await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    let reply = post(
        &pool,
        &key,
        &path,
        json!({ "comment": "call it lettercount" }),
    )
    .await;
    assert_eq!(reply.body["state"], "drafting");
    // Not while it is being drafted.
    let twice = post(&pool, &key, &path, json!({ "comment": "more" })).await;
    assert_eq!(twice.status, StatusCode::CONFLICT);
    let task = claim(&pool).await;
    assert_eq!(task.request["comment"], "call it lettercount");
    assert_eq!(task.request["draft"]["id"], "wordcount");
    assert_eq!(
        tell(&pool, &task, "draft", draft_of("lettercount"))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(view(&pool, &key, &id).await["task"], "lettercount");
}

// ------------------------------------------------------------------------ what is refused

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_draft_the_engine_would_not_load_goes_back_to_the_ai(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let id = ask(&pool, &key, "count words").await;
    let task = claim(&pool).await;
    let broken = |change: &dyn Fn(&mut Value, &mut Value, &mut Value)| {
        let mut draft = draft_of("wordcount");
        let mut task: Value = serde_json::from_str(draft["task_json"].as_str().unwrap()).unwrap();
        let mut service: Value =
            serde_json::from_str(draft["service_json"].as_str().unwrap()).unwrap();
        change(&mut draft, &mut task, &mut service);
        draft["task_json"] = json!(task.to_string());
        draft["service_json"] = json!(service.to_string());
        draft
    };
    for draft in [
        broken(&|_, t, _| t["surprise"] = json!(1)),
        broken(&|_, t, _| t["id"] = json!("dummy-x")),
        broken(&|d, _, _| d["spec"]["id"] = json!("another")),
        broken(&|d, _, _| d["spec"]["hosts"] = json!(["localhost"])),
        broken(&|d, _, _| d["spec"]["hosts"] = json!(["10.0.0.1"])),
        broken(&|d, _, _| d["spec"]["hosts"] = json!(vec!["a.example.com"; 6])),
        broken(&|d, _, _| {
            d["spec"].as_object_mut().unwrap().remove("hosts");
        }),
        broken(&|_, _, s| s["test"] = json!(true)),
        broken(&|_, _, s| s["requests"]["summary"]["result"]["pattern"] = json!("x")),
    ] {
        let reply = tell(&pool, &task, "draft", draft.clone()).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{draft}: {}",
            reply.body
        );
    }
    assert_eq!(view(&pool, &key, &id).await["state"], "drafting");
    // A courier's name is taken; so is another person's draft's.
    let reply = tell(&pool, &task, "draft", draft_of("dummy")).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.body["error"]["code"], "code_taken");
    tell(&pool, &task, "draft", draft_of("wordcount")).await;
    let (_, other) = user(&pool, "b@example.com").await;
    ask(&pool, &other, "count words too").await;
    let second = claim(&pool).await;
    let reply = tell(&pool, &second, "draft", draft_of("wordcount")).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    // Another claim's token, and a task already done.
    let stolen = Claimed {
        token: Uuid::now_v7(),
        ..second
    };
    let reply = tell(&pool, &stolen, "draft", draft_of("fresh")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = tell(&pool, &task, "draft", draft_of("fresh")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn what_a_person_may_ask_is_bounded(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for body in [
        json!({ "need": " " }),
        json!({ "need": "x".repeat(4001) }),
        json!({ "need": "x", "site": "http://localhost/x" }),
        json!({ "need": "x", "site": "https://169.254.169.254/latest" }),
        json!({ "need": "x", "site": "file:///etc/passwd" }),
        json!({ "need": "x", "site": "https://user:pw@example.com/" }),
        json!({ "need": "x", "surprise": true }),
    ] {
        let reply = post(&pool, &key, "/v1/task-requests", body.clone()).await;
        assert!(
            reply.status == StatusCode::UNPROCESSABLE_ENTITY
                || reply.status == StatusCode::BAD_REQUEST,
            "{body}: {}",
            reply.body
        );
    }
    for n in 0..5 {
        ask(&pool, &key, &format!("need {n}")).await;
    }
    let reply = post(&pool, &key, "/v1/task-requests", json!({ "need": "x" })).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.body["error"]["code"], "too_many_requests_open");
    // Somebody else is not held up.
    let (_, other) = user(&pool, "b@example.com").await;
    ask(&pool, &other, "mine").await;
    // A day's number, finished or not.
    sqlx::query(
        "INSERT INTO task_requests (id, user_id, need, status)
         SELECT gen_random_uuid(), (SELECT id FROM users WHERE email = 'b@example.com'), 'x', 'failed'
           FROM generate_series(1, 19)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let reply = post(&pool, &other, "/v1/task-requests", json!({ "need": "x" })).await;
    assert_eq!(reply.body["error"]["code"], "too_many_requests_today");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_is_its_persons_alone(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, colleague) = user(&pool, "b@example.com").await;
    let (_, boss) = admin(&pool, "root@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    // What the AI asks while it builds goes to the person only.
    let asked = interventions::ask(
        &pool,
        build.id,
        build.token,
        &Question {
            kind: "otp".into(),
            prompt: "The code from your mail".into(),
            fields: None,
            response_format: None,
            image: None,
        },
    )
    .await
    .unwrap();
    let Asked::Asked { id: question, .. } = asked else {
        panic!("not asked: {asked:?}");
    };
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["questions"][0]["id"], json!(question));

    for nosy in [&colleague, &boss] {
        let path = format!("/v1/task-requests/{id}");
        assert_eq!(get(&app(&pool), &path, nosy).await.status, 404);
        for (way, body) in [
            ("approve", examples()),
            ("revise", json!({ "comment": "x" })),
        ] {
            let reply = post(&pool, nosy, &format!("{path}/{way}"), body).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{way}");
        }
        let reply = call(&app(&pool), Method::DELETE, &path, Some(nosy), None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        let list = get(&app(&pool), "/v1/task-requests", nosy).await;
        assert_eq!(list.body["items"], json!([]));
        let list = get(&app(&pool), "/v1/interventions", nosy).await;
        assert_eq!(list.body["items"], json!([]));
        let reply = get(&app(&pool), &format!("/v1/interventions/{question}"), nosy).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
    let mine = get(&app(&pool), "/v1/task-requests", &key).await;
    assert_eq!(mine.body["items"][0]["id"], json!(id));
    let mine = get(&app(&pool), "/v1/interventions", &key).await;
    assert_eq!(mine.body["items"][0]["id"], json!(question));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_withdrawn_request_leaves_none_of_the_persons_words(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    let path = format!("/v1/task-requests/{id}");
    let reply = call(&app(&pool), Method::DELETE, &path, Some(&key), None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(get(&app(&pool), &path, &key).await.status, 404);
    let left: String = sqlx::query_scalar(
        "SELECT (SELECT string_agg(q::text, ' ') FROM task_requests q)
             || (SELECT string_agg(t::text, ' ') FROM repair_tasks t)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for words in ["my own words", "my letters"] {
        assert!(!left.contains(words), "{left}");
    }
    // The AI service is told to stop. What it used until then is still counted, each report.
    let withdrawn = |task: Uuid| {
        let path = format!("/internal/v1/repairs/{task}/withdrawn");
        let internal = internal(&pool);
        async move {
            call(&internal, Method::GET, &path, Some(TOKEN), None)
                .await
                .body
        }
    };
    assert_eq!(withdrawn(build.id).await, json!({ "withdrawn": true }));
    assert_eq!(
        withdrawn(Uuid::now_v7()).await,
        json!({ "withdrawn": false })
    );
    for _ in 0..2 {
        let usage = json!({ "input_tokens": 40, "output_tokens": 2 });
        let reply = tell(&pool, &build, "usage", usage).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
    }
    let counted: (i64, i64, bool) = sqlx::query_as(
        "SELECT (SELECT sum(input_tokens + output_tokens)::bigint FROM ai_usage),
                tokens_in + tokens_out, ended_at IS NOT NULL
           FROM agent_sessions WHERE repair_task_id = $1",
    )
    .bind(build.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counted, (84, 84, true));
    // The build under way can report nothing else any more, and nothing starts again.
    let result = json!({ "request": "summary",
                         "result": { "words": 3, "characters": 12, "longest_word": "words" } });
    assert_eq!(
        tell(&pool, &build, "trial-result", result).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        !repairs::finish(&pool, build.id, build.token, &failed(json!({})))
            .await
            .unwrap()
    );
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    // The name is free again.
    drafted(&pool, &key, "wordcount").await;
}

/// The build's pull request is opened, and merged `hours` ago.
async fn merged(pool: &PgPool, build: &Claimed, hours: i32) {
    let commit_sha = "ab".repeat(20);
    let outcome = Finish::Published {
        commit_sha,
        summary: "reads my own words".into(),
        proven: false,
        record: None,
    };
    finish(pool, build, &outcome).await;
    sqlx::query(
        "UPDATE repair_tasks SET merged_at = now() - make_interval(hours => $2) WHERE id = $1",
    )
    .bind(build.id)
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_withdrawn_in_review_has_its_pull_request_closed(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    merged(&pool, &build, 0).await;
    sqlx::query("UPDATE repair_tasks SET merged_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let listed = || async {
        let path = "/internal/v1/repairs/awaiting-review";
        let reply = call(&internal(&pool), Method::GET, path, Some(TOKEN), None).await;
        reply.body["items"][0]["withdrawn"].clone()
    };
    assert_eq!(listed().await, json!(false));
    let path = format!("/v1/task-requests/{id}");
    call(&app(&pool), Method::DELETE, &path, Some(&key), None).await;
    assert_eq!(listed().await, json!(true));
    let left: Option<String> = sqlx::query_scalar("SELECT summary FROM repair_tasks WHERE id = $1")
        .bind(build.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_merged_task_that_is_never_installed_is_said_and_may_still_come(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    merged(&pool, &build, 5).await;
    task_requests::sweep(&pool).await.unwrap();
    assert_eq!(view(&pool, &key, &id).await["state"], "installing");
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    }
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "failed");
    assert!(
        shown["message"]
            .as_str()
            .unwrap()
            .contains("could not be installed yet. An administrator was told")
    );
    let alerts: i64 = sqlx::query_scalar("SELECT count(*) FROM alerts WHERE kind = 'needs_person'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(alerts, 1);
    // Its code is merged: no second build beside it (it was left drafting for ever).
    let path = format!("/v1/task-requests/{id}/revise");
    let refused = post(&pool, &key, &path, json!({ "comment": "also the letters" })).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert_eq!(view(&pool, &key, &id).await["state"], "failed");
    // Installed after all (the demo task's files stand for it).
    sqlx::query("ALTER TABLE task_requests DROP CONSTRAINT task_requests_code_check")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task_requests SET code = 'demo_desk'")
        .execute(&pool)
        .await
        .unwrap();
    install(&pool).await;
    assert_eq!(view(&pool, &key, &id).await["state"], "ready");
}

// ------------------------------------------------------------------- failures and tries

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_build_is_tried_once_more_and_then_the_person_is_told(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0, "under way");
    finish(&pool, &build, &failed(json!({}))).await;
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 1);
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    let second = claim(&pool).await;
    assert_eq!(second.request, build.request);
    finish(&pool, &second, &failed(json!({}))).await;
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "failed");
    assert_eq!(
        shown["message"],
        "It could not be built: the trial did not pass"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dry_run_is_not_built_a_second_time(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    finish(&pool, &build, &failed(json!({ "dry_run": true }))).await;
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    assert_eq!(view(&pool, &key, &id).await["state"], "failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_site_that_did_not_answer_costs_no_try_but_does_not_go_on_for_ever(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, mut build) = building(&pool, &key, "wordcount").await;
    let later = || async {
        sqlx::query(
            "UPDATE repair_tasks SET finished_at = finished_at - interval '31 minutes'
              WHERE finished_at IS NOT NULL",
        )
        .execute(&pool)
        .await
        .unwrap();
    };
    for n in 1..12 {
        finish(
            &pool,
            &build,
            &failed(json!({ "courier_unreachable": true })),
        )
        .await;
        assert_eq!(
            task_requests::sweep(&pool).await.unwrap(),
            0,
            "not at once ({n})"
        );
        later().await;
        assert_eq!(task_requests::sweep(&pool).await.unwrap(), 1, "{n}");
        build = claim(&pool).await;
    }
    finish(
        &pool,
        &build,
        &failed(json!({ "courier_unreachable": true })),
    )
    .await;
    later().await;
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
    assert_eq!(view(&pool, &key, &id).await["state"], "failed");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_pull_request_turned_down_is_told_with_the_reviewers_words(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (id, build) = building(&pool, &key, "wordcount").await;
    finish(
        &pool,
        &build,
        &Finish::Published {
            commit_sha: "ab12".into(),
            summary: "x".into(),
            proven: false,
            record: None,
        },
    )
    .await;
    repairs::not_merged_with_review(
        &pool,
        build.id,
        "ab12",
        "closed",
        Some("we have such a tool already"),
    )
    .await
    .unwrap();
    let shown = view(&pool, &key, &id).await;
    assert_eq!(shown["state"], "failed", "{shown}");
    assert!(
        shown["message"]
            .as_str()
            .unwrap()
            .contains("we have such a tool already")
    );
    assert_eq!(task_requests::sweep(&pool).await.unwrap(), 0);
}

// --------------------------------------------------------------------------------- repairs

/// `n` runs of the demo task that fail with `class`.
async fn failing_runs(pool: &PgPool, key: &str, n: usize, class: &str) {
    use courier_engine::services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
    };
    for _ in 0..n {
        let text = format!("private {}", Uuid::now_v7());
        let run = post(
            pool,
            key,
            "/v1/tasks/demo-desk/runs",
            json!({ "request": "order", "inputs": { "item": text, "quantity": 1 } }),
        )
        .await;
        assert_eq!(run.status, StatusCode::CREATED, "{}", run.body);
        let job: Uuid = sqlx::query_scalar("SELECT id FROM tracking_jobs ORDER BY id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
        let body = json!({
            "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
            "occurred_at": "2026-12-15T10:00:00Z", "correlation_id": Uuid::now_v7(),
            "causation_id": null, "producer": "adapter-demo_desk@1.0.0",
            "payload": {
                "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
                "worker_id": "demo-test", "adapter_key": "demo_desk", "adapter_version": "1.0.0",
                "started_at": "2026-12-15T10:00:00.100Z", "finished_at": "2026-12-15T10:00:01Z",
                "outcome": "FAILURE",
                "raw_response": { "content_type": "text/html", "body": "a private page" },
                "error": { "class": class, "message": format!("cannot read {text}"),
                           "retryable": false } },
        });
        handle_event(
            pool,
            body.to_string().as_bytes(),
            Sender::Engine,
            RetryPolicy {
                max_dead_letter_retries: 1,
            },
        )
        .await
        .unwrap();
    }
}

/// The demo task, as one somebody had asked for (with `examples`) or not.
async fn ready_task(pool: &PgPool, key: &str) -> String {
    let id = drafted(pool, key, "wordcount").await;
    sqlx::query("ALTER TABLE task_requests DROP CONSTRAINT task_requests_code_check")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE task_requests SET code = 'demo_desk', status = 'building', approved_at = now(),
                examples = $1",
    )
    .bind(&examples()["examples"])
    .execute(pool)
    .await
    .unwrap();
    install(pool).await;
    id
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failing_task_is_repaired_with_its_examples_and_nothing_of_its_runs(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, other) = user_of(&pool, "b@example.com", "Other Ltd").await;
    let id = ready_task(&pool, &key).await;
    failing_runs(&pool, &other, 3, "PARSE_ERROR").await;
    let repair = claim(&pool).await;
    assert_eq!(repair.kind, "repair");
    assert_eq!(repair.request["task"]["examples"], examples()["examples"]);
    assert_eq!(
        repair.request["task"]["failures"],
        json!([{ "class": "PARSE_ERROR", "runs": 3 }])
    );
    assert_eq!(repair.body["trial_numbers"], json!([]));
    assert_eq!(repair.body["handoffs"], json!([]));
    assert!(
        !repair.body.to_string().contains("private"),
        "{}",
        repair.body
    );

    // Its trial is judged by the installed task's shape; the request keeps its own results.
    let good = json!({ "words": 3, "characters": 12, "longest_word": "words" });
    let reply = tell(
        &pool,
        &repair,
        "trial-result",
        json!({ "request": "summary", "result": good }),
    )
    .await;
    assert_eq!(reply.body["problems"], json!([]));
    let shown = view(&pool, &key, &id).await;
    assert_eq!(
        (shown["state"].clone(), shown["first_results"].clone()),
        (json!("ready"), Value::Null)
    );
    // A run meanwhile is told that the task is being repaired.
    let run = post(
        &pool,
        &other,
        "/v1/tasks/demo-desk/runs",
        json!({ "request": "summary", "inputs": { "text": "x" } }),
    )
    .await;
    assert_eq!(run.status, StatusCode::CONFLICT, "{}", run.body);
    // Once the fix is merged, runs start again: the first one shows whether it works.
    finish(
        &pool,
        &repair,
        &Finish::Published {
            commit_sha: "cd34".into(),
            summary: "x".into(),
            proven: false,
            record: None,
        },
    )
    .await;
    repairs::merged(&pool, repair.id, "cd34").await.unwrap();
    let run = post(
        &pool,
        &other,
        "/v1/tasks/demo-desk/runs",
        json!({ "request": "summary", "inputs": { "text": "x" } }),
    )
    .await;
    assert_eq!(run.status, StatusCode::CREATED, "{}", run.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_nobody_can_try_a_fix_of_calls_a_person(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    install(&pool).await; // written by people: no examples
    failing_runs(&pool, &key, 4, "SCHEMA_DRIFT").await;
    let (repairs, alerts): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM repair_tasks),
                (SELECT count(*) FROM alerts WHERE kind = 'needs_person')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((repairs, alerts), (0, 1));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_administrator_can_ask_for_a_tasks_repair_while_its_examples_are_kept(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let id = ready_task(&pool, &key).await;
    failing_runs(&pool, &key, 1, "SCHEMA_DRIFT").await;
    repairs::request_repair(&pool, "demo_desk").await.unwrap();
    let task = claim(&pool).await;
    assert_eq!(task.kind, "repair");
    assert_eq!(task.request["task"]["examples"], examples()["examples"]);
    finish(&pool, &task, &failed(json!({}))).await;
    let path = format!("/v1/task-requests/{id}");
    call(&app(&pool), Method::DELETE, &path, Some(&key), None).await;
    let refused = repairs::request_repair(&pool, "demo_desk").await;
    assert!(refused.unwrap_err().to_string().contains("no example"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_run_that_could_not_be_done_is_no_reason_for_a_repair(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    ready_task(&pool, &key).await;
    failing_runs(&pool, &key, 4, "NOT_POSSIBLE").await;
    let repairs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM repair_tasks WHERE kind = 'repair'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(repairs, 0);
}

// ------------------------------------------------------------------------------- the rest

#[sqlx::test(migrator = "MIGRATOR")]
async fn old_requests_lose_the_persons_words_and_a_task_in_use_keeps_its_examples(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let id = ready_task(&pool, &key).await;
    let settings = retention::RetentionSettings {
        retention_days: 180,
        outbox_retention_days: 7,
        inbox_retention_days: 7,
        telemetry_retention_days: 400,
        file_retention_days: 0,
        batch: 100,
    };
    let check = || async {
        let row: (String, bool, String) = sqlx::query_as(
            "SELECT q.need, q.examples IS NOT NULL,
                    (SELECT string_agg(t.request::text, '') FROM repair_tasks t)
               FROM task_requests q WHERE q.id = $1",
        )
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
        row
    };
    retention::run_maintenance(&pool, &settings).await.unwrap();
    assert_eq!(check().await.0, "count the words of my letters");
    sqlx::query("UPDATE task_requests SET updated_at = now() - interval '10 years'")
        .execute(&pool)
        .await
        .unwrap();
    retention::run_maintenance(&pool, &settings).await.unwrap();
    assert_eq!(
        check().await,
        ("[deleted]".to_string(), true, "{}".to_string())
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_ais_work_counts_for_the_persons_organization(pool: PgPool) {
    let (user_id, key) = user_of(&pool, "a@example.com", "Acme").await;
    ask(&pool, &key, "count words").await;
    let organization: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {}, (SELECT organization_id FROM users WHERE id = $1) FROM repair_tasks t",
        "(SELECT u.organization_id FROM task_requests q JOIN users u ON u.id = q.user_id
           WHERE q.id = t.task_request_id)"
    )))
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(organization.0.is_some() && organization.0 == organization.1);
    // Its tokens are gone: the draft waits and the person is told so.
    let limits = courier_engine::services::spend::Limits {
        tokens_per_organization_per_day: 10,
        ..Default::default()
    };
    let task = claim(&pool).await;
    assert!(
        courier_engine::services::spend::record_usage(
            &pool,
            task.id,
            task.token,
            40,
            10,
            Default::default()
        )
        .await
        .unwrap()
    );
    tell(&pool, &task, "draft", draft_of("wordcount")).await;
    ask(&pool, &key, "another").await;
    assert!(
        repairs::claim_within(&pool, limits)
            .await
            .unwrap()
            .is_none()
    );
    let list = get(&app(&pool), "/v1/task-requests", &key).await;
    assert!(
        list.body["items"][0]["message"]
            .as_str()
            .unwrap()
            .contains("allowance"),
        "{}",
        list.body
    );
}

#[test]
fn a_draft_loads_by_the_rules_of_an_installed_task() {
    let (task, service) = files("wordcount");
    let loaded = general::load_texts(&task, &service).unwrap();
    assert_eq!(loaded.code(), "wordcount");
    assert!(!loaded.test);
    // Two keys of one name: which of them was approved?
    let twice = task.replacen('{', "{\"id\": \"other\",", 1);
    assert!(general::load_texts(&twice, &service).is_err());
}

/// The files the AI service writes from a spec (agent/tests/test_taskspec.py writes the same
/// two) are a task this Engine loads, with what cannot be taken back marked as such.
#[test]
fn the_files_the_ai_service_writes_are_a_task_the_engine_loads() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/drafted-task");
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let task = courier_engine::task::general::load_texts(&read("task.json"), &read("service.json"))
        .unwrap();
    assert_eq!(task.code(), "bookfinder");
    assert!(!task.test && !task.needs_login);
    assert_eq!(task.timeout_ms, 300_000);
    assert!(task.definition.requests["reserve"].once);
    assert!(!task.definition.requests["search"].once);
}

/// The same for a task that takes a file and gives two (DAF Phase 15).
#[test]
fn the_files_the_ai_service_writes_for_a_task_with_files_load_too() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/drafted-task-with-files");
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let task = courier_engine::task::general::load_texts(&read("task.json"), &read("service.json"))
        .unwrap();
    let report = &task.definition.requests["report"];
    let names: Vec<&str> = report.files.keys().map(String::as_str).collect();
    assert_eq!(names, ["report_page", "report_table"]);
    assert!(report.files["report_page"].rules.optional);
    assert!(report.files["report_table"].substitute);
    assert_eq!(report.file_inputs().len(), 1);
    assert_eq!(report.deliver.len(), 3);
    // It reads and asks nobody (DAF Phase 16): its step may leave the browser, never all the way.
    let step = task.definition.transport["do_report"]["read"]
        .clone()
        .unwrap();
    let rungs: Vec<&str> = step.rungs.iter().map(|r| r.as_str()).collect();
    assert_eq!(rungs, ["hybrid:tap", "hybrid:inpage"]);
    assert!(step.read_only && step.sequence_neutral);
    assert_eq!(step.budget_ms, 10_000);
}
