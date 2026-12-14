//! Phase 9: failure samples, repair tasks and the repair service's internal endpoints.

mod common;

use axum::{Router, http::Method};
use common::{app, call, call_with_claim, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        polling::poll_due,
        repairs::{self, Finish, NewProvider, Reported, RequestError},
        worker_tokens,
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
const TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";
const PAGE: &str = "<html><body><div class='new'>layout changed</div></body></html>";

async fn new_job(pool: &PgPool, tracking_number: &str) -> Uuid {
    let key = match sqlx::query_scalar::<_, Uuid>("SELECT id FROM users LIMIT 1")
        .fetch_optional(pool)
        .await
        .unwrap()
    {
        Some(user_id) => courier_engine::services::api_keys::issue(pool, user_id, None)
            .await
            .unwrap(),
        None => user(pool, "a@example.com").await.1,
    };
    let reply = track(&app(pool), &key, tracking_number).await;
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

/// A failed result as a worker sends it, optionally with the answer it could not read.
async fn fail(pool: &PgPool, job_id: Uuid, version: &str, class: &str, evidence: Option<&str>) {
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": version,
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
        "outcome": "FAILURE",
        "error": { "class": class, "message": "no history table", "retryable": false, "retry_after_ms": null },
    });
    if let Some(body) = evidence {
        payload["raw_response"] = json!({ "content_type": "text/html", "body": body });
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

/// `count` lookups that all end with an unreadable answer.
async fn drift(pool: &PgPool, prefix: &str, version: &str, count: usize) {
    for i in 0..count {
        let job_id = new_job(pool, &format!("{prefix}-{i}")).await;
        fail(pool, job_id, version, "SCHEMA_DRIFT", Some(PAGE)).await;
    }
}

/// Every merged fix was merged an hour ago and seen working 15 minutes later (Review_1 part
/// 3a: the pause ends then, not at a time after the merge).
async fn deployed(pool: &PgPool) {
    sqlx::query(
        "UPDATE repair_tasks SET merged_at = now() - interval '1 hour',
                verification = 'passed', verified_at = now() - interval '45 minutes'
          WHERE merged_at IS NOT NULL",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn samples(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM adapter_failure_samples")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn tasks(pool: &PgPool) -> Vec<(String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT kind, adapter_key, status, adapter_version FROM repair_tasks ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn internal(pool: &PgPool, token: Option<&str>) -> Router {
    let mut config = Config::for_tests();
    config.engine_repair_token = token.map(str::to_string);
    api::internal::router(AppState::new(pool.clone(), config))
}

type Change = Box<dyn Fn(&mut NewProvider)>;

fn spec() -> NewProvider {
    NewProvider {
        code: "bluedart".into(),
        name: "Blue Dart".into(),
        method: Some("api".into()),
        hosts: vec!["api.bluedart.example".into()],
        needs_credential: true,
        notes: "GET /track?awb=<number> returns JSON with a scans list".into(),
        sample: Some("{\"scans\": []}".into()),
        tracking_url: None,
        login: false,
        domain: None,
        verify_site: false,
        site_trusted: false,
        credential_mode: None,
        doc_hosts: Vec::new(),
        has_link: false,
        review_notes: None,
    }
}

// ----------------------------------------------------------------------------- samples and tasks

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unreadable_answer_is_kept_and_the_third_lookup_opens_a_task(pool: PgPool) {
    drift(&pool, "DUMMY-A", "0.1.0", 2).await;
    assert_eq!(samples(&pool).await, 2);
    assert!(
        tasks(&pool).await.is_empty(),
        "two odd shipments are not a broken adapter"
    );

    drift(&pool, "DUMMY-B", "0.1.0", 1).await;
    assert_eq!(
        tasks(&pool).await,
        [(
            "repair".to_string(),
            "dummy".to_string(),
            "pending".to_string(),
            Some("0.1.0".to_string())
        )]
    );
    let (class, number, body): (String, String, Value) = sqlx::query_as(
        "SELECT error_class, tracking_number, body FROM adapter_failure_samples ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (class.as_str(), number.as_str(), body),
        ("SCHEMA_DRIFT", "DUMMY-B-0", json!(PAGE))
    );

    // More failures do not pile up tasks, and old samples are dropped. (A task that has been
    // open for longer than the pause no longer holds lookups back.)
    sqlx::query("UPDATE repair_tasks SET created_at = created_at - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    drift(&pool, "DUMMY-C", "0.1.0", 12).await;
    assert_eq!(tasks(&pool).await.len(), 1);
    assert_eq!(samples(&pool).await, 10);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn other_failures_and_failures_without_the_answer_leave_no_sample(pool: PgPool) {
    for (i, (class, evidence)) in [
        ("HTTP_5XX", Some(PAGE)),
        ("NETWORK_TIMEOUT", Some(PAGE)),
        ("SCHEMA_DRIFT", None),
        ("PARSE_ERROR", None),
        // A crash without the answer: not one in the adapter's reading (bug fixes 8a).
        ("INTERNAL", None),
        ("ADAPTER_TIMEOUT", Some(PAGE)),
    ]
    .into_iter()
    .enumerate()
    {
        let job_id = new_job(&pool, &format!("DUMMY-X-{i}")).await;
        fail(&pool, job_id, "0.1.0", class, evidence).await;
    }
    // Phase 6: a timeout leaves a signal without the answer (it counts toward a repair only
    // over two hours without any success); nothing else leaves anything.
    let (answers, timeouts): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE signal IS NULL),
                count(*) FILTER (WHERE signal = 'timeout' AND body IS NULL AND content_type IS NULL)
           FROM adapter_failure_samples",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((answers, timeouts), (0, 2));
    assert_eq!(samples(&pool).await, 2);
    assert!(tasks(&pool).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_published_repair_is_not_reopened_by_workers_still_running_the_old_version(pool: PgPool) {
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(
        (task.kind.as_str(), task.adapter_key.as_str(), task.attempts),
        ("repair", "dummy", 1)
    );
    assert_eq!(task.samples.len(), 3);
    assert!(
        repairs::claim(&pool).await.unwrap().is_none(),
        "a running task is not handed out twice"
    );

    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123abc".into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    assert!(
        !repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap(),
        "only once"
    );
    // The pull request is merged and the fix deployed (bug fixes 2, item 3): lookups resume.
    assert!(repairs::merged(&pool, task.id, "0123abc").await.unwrap() == Reported::Recorded);
    deployed(&pool).await;

    drift(&pool, "DUMMY-B", "0.1.0", 4).await;
    assert_eq!(
        tasks(&pool).await.len(),
        1,
        "same version: the fix is already published"
    );
    drift(&pool, "DUMMY-C", "0.1.1", 3).await;
    let all = tasks(&pool).await;
    assert_eq!(all.len(), 2, "the repaired version fails too: a new task");
    assert_eq!(all[1].3.as_deref(), Some("0.1.1"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_repair_is_retried_only_after_a_pause_and_a_silent_claim_is_handed_out_again(
    pool: PgPool,
) {
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let failed = Finish::Failed {
        reason: "tests did not pass".into(),
        login_refused: false,
        login_missing: false,
        dry_run: false,
        site_unverified: false,
        needs_login: None,
        needs_host: None,
        no_online_tracking: None,
        proof: None,
        proof_numbers: Vec::new(),
        site_not_trusted: false,
        courier_unreachable: false,
        bot_wall: false,
        token_cap: false,
        network_unreachable: false,
        stalled: None,
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &failed)
            .await
            .unwrap()
    );
    drift(&pool, "DUMMY-B", "0.1.0", 3).await;
    assert_eq!(tasks(&pool).await.len(), 1, "not again right away");

    sqlx::query("UPDATE repair_tasks SET finished_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    drift(&pool, "DUMMY-C", "0.1.0", 1).await;
    assert_eq!(tasks(&pool).await.len(), 2);

    let second = repairs::claim(&pool).await.unwrap().unwrap();
    sqlx::query("UPDATE repair_tasks SET claimed_at = now() - interval '3 hours' WHERE id = $1")
        .bind(second.id)
        .execute(&pool)
        .await
        .unwrap();
    let again = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!((again.id, again.attempts), (second.id, 2));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_failed_build_try_or_site_search_does_not_hold_back_a_repair(pool: PgPool) {
    // Bug fixes 2026-12-06: the courier's failed first build try (a later try built the
    // adapter) kept its broken adapter from being repaired for six hours.
    for kind in ["new_provider", "discover"] {
        sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, status, finished_at)
             VALUES ($1, $2, 'dummy', 'failed', now())",
        )
        .bind(Uuid::now_v7())
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap();
    }
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let repairs: Vec<_> = tasks(&pool)
        .await
        .into_iter()
        .filter(|(kind, ..)| kind == "repair")
        .collect();
    assert_eq!(repairs.len(), 1, "the repair opens");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_whose_pull_request_is_closed_unmerged_fails_and_pauses_before_the_next(
    pool: PgPool,
) {
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123abc".into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    // Published long ago, and the pull request waited for review all that time.
    sqlx::query("UPDATE repair_tasks SET finished_at = now() - interval '30 days'")
        .execute(&pool)
        .await
        .unwrap();

    let reason = "the pull request was closed without being merged: https://github.com/o/r/pull/9";
    // Bug fixes 3b: someone opened and closed a pull request from a branch of the same name;
    // it proposed another commit, so it cannot fail the AI's real proposal.
    assert_eq!(
        repairs::not_merged(&pool, task.id, "f00ba4", reason)
            .await
            .unwrap(),
        Reported::WrongCommit
    );
    assert_eq!(
        repairs::merged(&pool, task.id, "f00ba4").await.unwrap(),
        Reported::WrongCommit
    );
    let (status, merged): (String, bool) =
        sqlx::query_as("SELECT status, merged_at IS NOT NULL FROM repair_tasks WHERE id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), merged),
        ("published", false),
        "nothing changed"
    );
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE reason = 'commit_mismatch' AND outcome = 'denied'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(refused, 2, "each refusal is audited");
    assert!(
        repairs::awaiting_review(&pool).await.unwrap().is_empty(),
        "a commit id GitHub cannot be asked about is not listed"
    );
    sqlx::query("UPDATE repair_tasks SET commit_sha = repeat('0123abcd', 5)")
        .execute(&pool)
        .await
        .unwrap();
    let waiting = repairs::awaiting_review(&pool).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].0, task.id);
    sqlx::query("UPDATE repair_tasks SET commit_sha = '0123abc'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        repairs::not_merged(&pool, task.id, "0123abc", reason)
            .await
            .unwrap()
            == Reported::Recorded
    );
    assert!(
        repairs::not_merged(&pool, task.id, "0123abc", reason)
            .await
            .unwrap()
            == Reported::Unknown,
        "only once"
    );
    let (status, failure): (String, String) =
        sqlx::query_as("SELECT status, failure_reason FROM repair_tasks WHERE id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), failure.as_str()), ("failed", reason));

    // The adapter still fails, but the person just turned the AI's fix down: no new pull
    // request right away (the pause counts from the close, not from the publication).
    drift(&pool, "DUMMY-B", "0.1.0", 3).await;
    assert_eq!(tasks(&pool).await.len(), 1);
}

// ----------------------------------------------------------------------------- bug fixes 4c3

/// A lookup of `number` by a user of its own, so that the same shipment can be looked up again.
async fn lookup_as(pool: &PgPool, email: &str, number: &str) -> Value {
    let (_, key) = user(pool, email).await;
    let reply = track(&app(pool), &key, number).await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    reply.body
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn failures_stored_at_the_same_moment_still_open_the_repair(pool: PgPool) {
    // M4: each counted the shipments without the other's sample and fell one short.
    let jobs = [
        new_job(&pool, "DUMMY-M-0").await,
        new_job(&pool, "DUMMY-M-1").await,
        new_job(&pool, "DUMMY-M-2").await,
    ];
    fail(&pool, jobs[0], "0.1.0", "SCHEMA_DRIFT", Some(PAGE)).await;
    let mut hold = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('adapter-failures:' || 'dummy', 0))",
    )
    .execute(&mut *hold)
    .await
    .unwrap();
    let both: Vec<_> = jobs[1..]
        .iter()
        .map(|&job| {
            let pool = pool.clone();
            tokio::spawn(async move { fail(&pool, job, "0.1.0", "SCHEMA_DRIFT", Some(PAGE)).await })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        samples(&pool).await,
        1,
        "a failure of the adapter waits for the one before it"
    );
    hold.rollback().await.unwrap();
    for task in both {
        task.await.unwrap();
    }
    assert_eq!(samples(&pool).await, 3);
    assert_eq!(
        tasks(&pool).await.len(),
        1,
        "the third shipment opens the repair"
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn one_shipment_failing_again_and_again_keeps_one_sample(pool: PgPool) {
    // M9: it filled every place, and the repair saw only its page.
    for i in 0..5 {
        let body = lookup_as(&pool, &format!("same{i}@example.com"), "DUMMY-SAME").await;
        let job = Uuid::parse_str(body["latest_job"]["id"].as_str().unwrap()).unwrap();
        fail(
            &pool,
            job,
            "0.1.0",
            "SCHEMA_DRIFT",
            Some(&format!("<html>{i}</html>")),
        )
        .await;
    }
    assert_eq!(samples(&pool).await, 1);
    let kept: Value = sqlx::query_scalar("SELECT body FROM adapter_failure_samples")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, json!("<html>4</html>"), "the newest is kept");
    assert!(tasks(&pool).await.is_empty(), "one shipment is not three");

    // A lookup of it still running when the repair opens.
    let body = lookup_as(&pool, "same9@example.com", "DUMMY-SAME").await;
    let in_flight = Uuid::parse_str(body["latest_job"]["id"].as_str().unwrap()).unwrap();
    drift(&pool, "DUMMY-OTHER", "0.1.0", 2).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let mut numbers: Vec<&str> = task
        .samples
        .iter()
        .map(|s| s.tracking_number.as_str())
        .collect();
    numbers.sort();
    assert_eq!(numbers, ["DUMMY-OTHER-0", "DUMMY-OTHER-1", "DUMMY-SAME"]);

    // Other adapters' samples of the same number are not touched; neither is this shipment's
    // sample from before the running task (it ties an organization's login to the task).
    sqlx::query(
        "INSERT INTO adapter_failure_samples (id, adapter_key, adapter_version, provider_id, job_id,
              execution_id, error_class, error_message, tracking_number, content_type, body)
         SELECT gen_random_uuid(), 'other', '1.0.0', provider_id, job_id, gen_random_uuid(),
                error_class, error_message, tracking_number, content_type, body
           FROM adapter_failure_samples WHERE tracking_number = 'DUMMY-SAME'",
    )
    .execute(&pool)
    .await
    .unwrap();
    fail(&pool, in_flight, "0.1.0", "SCHEMA_DRIFT", Some(PAGE)).await;
    let per_adapter: Vec<(String, i64)> = sqlx::query_as(
        "SELECT adapter_key, count(*) FROM adapter_failure_samples
          WHERE tracking_number = 'DUMMY-SAME' GROUP BY 1 ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        per_adapter,
        [("dummy".to_string(), 2), ("other".to_string(), 1)]
    );
    // Once the task has ended, the shipment is down to its newest again.
    let failed = Finish::Failed {
        reason: "no".into(),
        login_refused: false,
        login_missing: false,
        dry_run: false,
        site_unverified: false,
        needs_login: None,
        needs_host: None,
        no_online_tracking: None,
        proof: None,
        proof_numbers: Vec::new(),
        site_not_trusted: false,
        courier_unreachable: false,
        bot_wall: false,
        token_cap: false,
        network_unreachable: false,
        stalled: None,
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &failed)
            .await
            .unwrap()
    );
    let body = lookup_as(&pool, "same10@example.com", "DUMMY-SAME").await;
    let job = Uuid::parse_str(body["latest_job"]["id"].as_str().unwrap()).unwrap();
    fail(&pool, job, "0.1.0", "SCHEMA_DRIFT", Some(PAGE)).await;
    let dummy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM adapter_failure_samples
          WHERE tracking_number = 'DUMMY-SAME' AND adapter_key = 'dummy'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dummy, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_fix_that_is_not_running_a_day_after_its_merge_is_repaired_again(pool: PgPool) {
    // M7: a published fix blocked every later repair of its version for good.
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    assert_eq!(
        repairs::merged(&pool, task.id, "0123456789abcdef0123456789abcdef01234567")
            .await
            .unwrap(),
        Reported::Recorded
    );
    // Merged a day and a minute ago; the samples it fixed are from before.
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE repair_tasks SET merged_at = now() - interval '1 day 1 minute';
         UPDATE adapter_failure_samples SET created_at = now() - interval '1 day 2 hours';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    // Failures while the fix was being deployed do not count …
    drift(&pool, "DUMMY-B", "0.1.0", 2).await;
    sqlx::query(
        "UPDATE adapter_failure_samples SET created_at = now() - interval '1 day' + interval '5 minutes'
          WHERE tracking_number LIKE 'DUMMY-B-%'",
    )
    .execute(&pool)
    .await
    .unwrap();
    drift(&pool, "DUMMY-C", "0.1.0", 2).await;
    assert_eq!(
        tasks(&pool).await.len(),
        1,
        "two after the deploy grace are not three"
    );
    // … the version still failing well after it does.
    drift(&pool, "DUMMY-D", "0.1.0", 1).await;
    let all = tasks(&pool).await;
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(
        (all[1].2.as_str(), all[1].3.as_deref()),
        ("pending", Some("0.1.0"))
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_asked_for_by_hand_has_its_version_from_the_start(pool: PgPool) {
    // L14: the version was written after the task, so a claim in between got none.
    drift(&pool, "DUMMY-A", "0.1.0", 1).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "CREATE FUNCTION no_late_version() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF OLD.adapter_version IS DISTINCT FROM NEW.adapter_version THEN
                 RAISE EXCEPTION 'the version was written after the task';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER no_late_version BEFORE UPDATE ON repair_tasks
             FOR EACH ROW EXECUTE FUNCTION no_late_version();",
    ))
    .execute(&pool)
    .await
    .unwrap();
    repairs::request_repair(&pool, "dummy").await.unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(task.adapter_version.as_deref(), Some("0.1.0"));
}

async fn audited(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_admin_can_fail_a_task_that_will_not_end_by_itself(pool: PgPool) {
    // L5.
    use courier_engine::services::repairs::FailedByAdmin;
    assert_eq!(
        repairs::fail_by_admin(&pool, Uuid::now_v7(), "x")
            .await
            .unwrap(),
        FailedByAdmin::Unknown
    );

    // A running repair: its courier is held no longer, and the service's report is refused.
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(
        repairs::fail_by_admin(&pool, task.id, "the service is gone")
            .await
            .unwrap(),
        FailedByAdmin::Failed {
            adapter_key: "dummy".into(),
            was: "running".into()
        }
    );
    let reason: String =
        sqlx::query_scalar("SELECT failure_reason FROM repair_tasks WHERE id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason, "failed by an administrator: the service is gone");
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        summary: "late".into(),
    };
    assert!(
        !repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    let reply = lookup_as(&pool, "after@example.com", "DUMMY-AFTER").await;
    assert_ne!(
        reply["latest_job"],
        Value::Null,
        "the courier is not held any more"
    );
    assert_eq!(
        repairs::fail_by_admin(&pool, task.id, "again")
            .await
            .unwrap(),
        FailedByAdmin::Ended {
            status: "failed".into()
        }
    );

    // A courier being built from a pull request nobody reviews stops waiting.
    let id = repairs::request_new_provider(&pool, &spec()).await.unwrap();
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms, status)
         VALUES (gen_random_uuid(), 'bluedart', 'Blue Dart', 'api', 20000, 900000, 30000, 3,
                 5000, 300000, 'building')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(task.id, id);
    let published = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        summary: "new adapter".into(),
    };
    assert!(
        repairs::finish(&pool, id, task.claim_token, &published)
            .await
            .unwrap()
    );
    assert!(matches!(
        repairs::fail_by_admin(&pool, id, "nobody reviews it").await.unwrap(),
        FailedByAdmin::Failed { was, .. } if was == "published"
    ));
    let (status, failure): (String, Option<String>) =
        sqlx::query_as("SELECT status, build_failure FROM providers WHERE code = 'bluedart'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(failure.unwrap().contains("admin retry-provider bluedart"));
    assert!(repairs::awaiting_review(&pool).await.unwrap().is_empty());
    assert_eq!(audited(&pool, "repair.failed_by_admin").await, 2);

    // A merged fix has done its work: nothing to fail.
    drift(&pool, "DUMMY-B", "0.1.0", 3).await;
    sqlx::query(
        "UPDATE repair_tasks SET finished_at = now() - interval '7 hours' WHERE status = 'failed'",
    )
    .execute(&pool)
    .await
    .unwrap();
    drift(&pool, "DUMMY-C", "0.1.0", 1).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &published)
            .await
            .unwrap()
    );
    repairs::merged(&pool, task.id, "0123456789abcdef0123456789abcdef01234567")
        .await
        .unwrap();
    assert_eq!(
        repairs::fail_by_admin(&pool, task.id, "x").await.unwrap(),
        FailedByAdmin::Ended {
            status: "published".into()
        }
    );
    assert_eq!(audited(&pool, "repair.failed_by_admin").await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_asked_for_during_a_repair_runs_after_it_even_for_a_quiet_shipment(pool: PgPool) {
    // M5: handed to the poller, it was dropped for a shipment with nothing new for the
    // courier's give-up time.
    use courier_engine::services::polling;
    let first = new_job(&pool, "DUMMY-QUIET").await;
    fail(&pool, first, "0.1.0", "SCHEMA_DRIFT", None).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET poll_give_up_days = 1 WHERE code = 'dummy';
         UPDATE shipments SET created_at = now() - interval '3 days',
                              last_change_at = now() - interval '3 days';
         UPDATE tracking_requests SET created_at = now() - interval '3 days';
         UPDATE tracking_jobs SET created_at = now() - interval '3 days';
         INSERT INTO repair_tasks (id, kind, adapter_key, status)
              VALUES (gen_random_uuid(), 'repair', 'dummy', 'pending');",
    ))
    .execute(&pool)
    .await
    .unwrap();
    lookup_as(&pool, "late@example.com", "DUMMY-QUIET").await;
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs, 1, "held for the repair");

    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "DELETE FROM repair_tasks; UPDATE shipments SET next_poll_at = now() - interval '1 second';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    let stats = polling::poll_due(&pool, 10).await.unwrap();
    assert_eq!((stats.started, stats.stopped), (1, 0));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs, 2);

    // Owed once: after that lookup the quiet shipment stops being polled, as before.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{}
         UPDATE tracking_jobs SET status = 'COMPLETED', outcome = 'SUCCESS', completed_at = now(),
                                  queue_deadline_at = NULL
          WHERE status = 'QUEUED';
         UPDATE shipments SET next_poll_at = now() - interval '1 second';",
        common::receipt_sql("j.status = 'QUEUED'")
    )))
    .execute(&pool)
    .await
    .unwrap();
    let stats = polling::poll_due(&pool, 10).await.unwrap();
    assert_eq!((stats.started, stats.stopped), (0, 1));
}

// ----------------------------------------------------------------------------- operator requests

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_operator_can_ask_for_an_adapter_for_a_new_provider(pool: PgPool) {
    let id = repairs::request_new_provider(&pool, &spec()).await.unwrap();
    assert!(matches!(
        repairs::request_new_provider(&pool, &spec()).await,
        Err(RequestError::AlreadyOpen)
    ));
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(
        (task.id, task.kind.as_str(), task.adapter_key.as_str()),
        (id, "new_provider", "bluedart")
    );
    assert_eq!(task.request["hosts"], json!(["api.bluedart.example"]));
    assert_eq!(task.request["needs_credential"], json!(true));
    assert!(task.samples.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_request_that_could_harm_the_generated_files_is_refused(pool: PgPool) {
    let bad: Vec<Change> = vec![
        Box::new(|s| s.code = "dummy".into()),
        Box::new(|s| s.code = "Blue-Dart".into()),
        Box::new(|s| s.code = "../etc".into()),
        Box::new(|s| s.name = "Blue'); DROP TABLE providers; --".into()),
        Box::new(|s| s.method = Some("selenium".into())),
        Box::new(|s| s.hosts = vec![]),
        Box::new(|s| s.hosts = vec!["https://api.example.com/x".into()]),
        Box::new(|s| s.hosts = vec!["localhost".into()]),
        // Bug fixes 4c3: the checks of a courier added through the API.
        Box::new(|s| s.name = "Blue\u{2028}Dart".into()),
        Box::new(|s| s.name = "Blue\u{202e}Dart".into()),
        Box::new(|s| s.hosts = vec!["127.0.0.1".into()]),
        Box::new(|s| s.hosts = vec!["db.internal".into()]),
        Box::new(|s| s.hosts = vec!["printer.local".into()]),
        Box::new(|s| s.notes = " ".into()),
        Box::new(|s| s.sample = Some("x".repeat(100_001))),
    ];
    for change in bad {
        let mut request = spec();
        change(&mut request);
        assert!(
            matches!(
                repairs::request_new_provider(&pool, &request).await,
                Err(RequestError::Invalid(_))
            ),
            "{request:?}"
        );
    }
    assert!(tasks(&pool).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_can_be_requested_by_hand_once_there_is_something_to_repair_from(pool: PgPool) {
    assert!(matches!(
        repairs::request_repair(&pool, "dummy").await,
        Err(RequestError::Invalid(_))
    ));
    drift(&pool, "DUMMY-A", "0.1.0", 1).await;
    repairs::request_repair(&pool, "dummy").await.unwrap();
    assert_eq!(
        tasks(&pool).await,
        [(
            "repair".to_string(),
            "dummy".to_string(),
            "pending".to_string(),
            Some("0.1.0".to_string())
        )]
    );
    assert_eq!(repairs::list(&pool, 10).await.unwrap().len(), 1);
}

// ----------------------------------------------------------------------------- internal endpoints

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_repair_endpoints_accept_the_repair_token_and_nothing_else(pool: PgPool) {
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let worker = worker_tokens::issue(&pool, "dummy", Some("test"))
        .await
        .unwrap()
        .unwrap();
    let claim = "/internal/v1/repairs/claim";

    let unset = internal(&pool, None);
    assert_eq!(
        call(&unset, Method::POST, claim, Some(TOKEN), None)
            .await
            .status,
        401
    );
    let short = internal(&pool, Some("short"));
    assert_eq!(
        call(&short, Method::POST, claim, Some("short"), None)
            .await
            .status,
        401
    );
    // Bug fixes 4c3: spaces around the configured token are not part of it.
    let spaced = format!("  {TOKEN}\n");
    let padded = internal(&pool, Some(&spaced));
    assert_eq!(
        call(
            &padded,
            Method::POST,
            claim,
            Some("wrong-token-0123456789-0123456789-abcdef"),
            None
        )
        .await
        .status,
        401
    );
    let reply = call(
        &padded,
        Method::GET,
        "/internal/v1/repairs/awaiting-review",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);

    let api = internal(&pool, Some(TOKEN));
    for wrong in [
        None,
        Some("wrong-token-0123456789-0123456789-abcdef"),
        Some(worker.as_str()),
    ] {
        assert_eq!(
            call(&api, Method::POST, claim, wrong, None).await.status,
            401,
            "{wrong:?}"
        );
    }
    // The repair token opens nothing else on the internal API.
    let body = json!({ "credential_ref": Uuid::now_v7(), "job_id": Uuid::now_v7(), "attempt": 1 });
    let resolve = call(
        &api,
        Method::POST,
        "/internal/v1/credentials/resolve",
        Some(TOKEN),
        Some(body),
    )
    .await;
    assert_eq!(resolve.status, 401);
    assert_eq!(tasks(&pool).await[0].2, "pending", "nobody has claimed it");

    let claimed = call(&api, Method::POST, claim, Some(TOKEN), None).await;
    assert_eq!(claimed.status, 200, "{:?}", claimed.body);
    assert_eq!(claimed.body["adapter_key"], "dummy");
    assert_eq!(claimed.body["samples"][0]["body"], json!(PAGE));
    assert_eq!(
        call(&api, Method::POST, claim, Some(TOKEN), None)
            .await
            .status,
        204
    );

    let path = format!(
        "/internal/v1/repairs/{}/result",
        claimed.body["id"].as_str().unwrap()
    );
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    let bad = call_with_claim(
        &api,
        Method::POST,
        &path,
        Some(TOKEN),
        Some(&claim),
        Some(json!({ "status": "merged" })),
    )
    .await;
    assert!(bad.status.is_client_error());
    // Bug fixes 4c3: only a full commit id; a short one was never asked about, and the courier
    // stayed paused for good. The task keeps running, for a report with the full id.
    for short in [
        "abc123",
        "0123456789ABCDEF0123456789ABCDEF01234567",
        "0123456789abcdef0123456789abcdef0123456",
        "0123456789abcdef0123456789abcdef012345678",
        " 0123456789abcdef0123456789abcdef0123456",
        "g123456789abcdef0123456789abcdef01234567",
    ] {
        let reply = call_with_claim(
            &api,
            Method::POST,
            &path,
            Some(TOKEN),
            Some(&claim),
            Some(json!({ "status": "published", "commit_sha": short, "summary": "fixed" })),
        )
        .await;
        assert_eq!(reply.status, 422, "{short:?} {:?}", reply.body);
    }
    assert_eq!(tasks(&pool).await[0].2, "running");
    let done = json!({ "status": "published", "commit_sha": "0123456789abcdef0123456789abcdef01234567", "summary": "fixed" });
    // Bug fixes 2, item 9: only the current claim may report the result.
    let unclaimed = call(&api, Method::POST, &path, Some(TOKEN), Some(done.clone())).await;
    assert_eq!(unclaimed.status, 403, "{:?}", unclaimed.body);
    let stranger = Uuid::now_v7().to_string();
    let other = call_with_claim(
        &api,
        Method::POST,
        &path,
        Some(TOKEN),
        Some(&stranger),
        Some(done.clone()),
    )
    .await;
    assert_eq!(other.status, 404, "another claim's result is not taken");
    assert_eq!(
        call_with_claim(
            &api,
            Method::POST,
            &path,
            Some(TOKEN),
            Some(&claim),
            Some(done.clone())
        )
        .await
        .status,
        204
    );
    assert_eq!(
        call_with_claim(
            &api,
            Method::POST,
            &path,
            Some(TOKEN),
            Some(&claim),
            Some(done)
        )
        .await
        .status,
        404
    );

    let (status, sha): (String, Option<String>) =
        sqlx::query_as("SELECT status, commit_sha FROM repair_tasks")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), sha.as_deref()),
        (
            "published",
            Some("0123456789abcdef0123456789abcdef01234567")
        )
    );
    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_log WHERE action LIKE 'repair.%' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        actions,
        ["repair.opened", "repair.claimed", "repair.finished"]
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_provider_under_repair_starts_no_lookup_until_the_repair_has_ended(pool: PgPool) {
    drift(&pool, "DUMMY-P", "0.1.0", 3).await;
    assert_eq!(tasks(&pool).await[0].2, "pending");
    let jobs_before: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();

    // A new request is accepted, but its lookup is held back.
    let (_, key) = user(&pool, "later@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-OK-LATER").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    assert_eq!(reply.body["latest_job"], Value::Null);
    let request_id = reply.body["id"].as_str().unwrap().to_string();
    let waits: i64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM next_poll_at - clock_timestamp()))::bigint FROM shipments
         WHERE tracking_number = 'DUMMY-OK-LATER'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        (200..=300).contains(&waits),
        "asked again in five minutes, not {waits} s"
    );

    // A manual refresh says why nothing starts.
    let refresh = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{request_id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.status, 409);
    assert_eq!(refresh.body["error"]["code"], "provider_under_repair");

    // The scheduler looks again, finds the repair still open and waits on.
    let due = "UPDATE shipments SET next_poll_at = clock_timestamp() - interval '1 second'
               WHERE tracking_number = 'DUMMY-OK-LATER'";
    sqlx::query(due).execute(&pool).await.unwrap();
    let stats = poll_due(&pool, 10).await.unwrap();
    assert_eq!((stats.started, stats.postponed), (0, 1));
    let jobs_now: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs_now, jobs_before, "no lookup was started meanwhile");

    // The fix is proposed in a pull request: still held while it waits for review, however
    // long that takes (bug fixes 2, item 3), and just after the merge, until it is deployed.
    let task = repairs::claim(&pool).await.unwrap().expect("the open task");
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123abc".into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE repair_tasks SET created_at = now() - interval '30 days', finished_at = now() - interval '29 days'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(due).execute(&pool).await.unwrap();
    let stats = poll_due(&pool, 10).await.unwrap();
    assert_eq!((stats.started, stats.postponed), (0, 1), "in review");
    assert!(repairs::merged(&pool, task.id, "0123abc").await.unwrap() == Reported::Recorded);
    assert!(
        repairs::merged(&pool, task.id, "0123abc").await.unwrap() == Reported::Unknown,
        "reported once"
    );
    assert_eq!(
        repairs::not_merged(&pool, task.id, "0123abc", "closed")
            .await
            .unwrap(),
        Reported::Unknown,
        "a merged task is never failed afterwards"
    );
    sqlx::query(due).execute(&pool).await.unwrap();
    let stats = poll_due(&pool, 10).await.unwrap();
    assert_eq!(
        (stats.started, stats.postponed),
        (0, 1),
        "merged, not yet deployed"
    );

    // Deployed: the held lookup starts by itself.
    deployed(&pool).await;
    sqlx::query(due).execute(&pool).await.unwrap();
    let stats = poll_due(&pool, 10).await.unwrap();
    assert_eq!((stats.started, stats.postponed), (1, 0));
    let (trigger, status): (String, String) = sqlx::query_as(
        "SELECT j.trigger::text, j.status::text FROM tracking_jobs j
         JOIN shipments s ON s.id = j.shipment_id WHERE s.tracking_number = 'DUMMY-OK-LATER'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((trigger.as_str(), status.as_str()), ("poll", "QUEUED"));
    let refresh = call(
        &app(&pool),
        Method::POST,
        &format!("/v1/tracking-requests/{request_id}/refresh"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(refresh.status, 200, "{:?}", refresh.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_for_a_new_provider_or_another_adapter_pauses_nothing(pool: PgPool) {
    repairs::request_new_provider(&pool, &spec()).await.unwrap();
    let (_, key) = user(&pool, "a@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-OK-1").await;
    assert_eq!(reply.status, 201);
    assert_ne!(reply.body["latest_job"], Value::Null);
}

// ----------------------------------------------------------------------------- Phase 12 triggers

/// A result of another outcome, with an answer.
async fn report(pool: &PgPool, job_id: Uuid, outcome: &str, class: Option<&str>) {
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
        "outcome": outcome,
        "raw_response": { "content_type": "text/html", "body": PAGE },
    });
    if let Some(class) = class {
        payload["error"] = json!({ "class": class, "message": "login page says no", "retryable": false, "retry_after_ms": null });
    }
    if outcome == "SUCCESS" {
        payload["events"] = json!([{ "raw_status": "PKG_OUT_FOR_DELIVERY", "raw_description": "On the way",
                                     "occurred_at": "2026-11-24T09:00:00Z" }]);
        payload["metrics"] = json!({ "duration_ms": 200 });
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn not_found_for_shipments_found_before_opens_a_repair(pool: PgPool) {
    // Never found: an unknown number is the user's mistake, not the adapter's.
    for i in 0..3 {
        let job = new_job(&pool, &format!("DUMMY-NEW-{i}")).await;
        report(&pool, job, "NOT_FOUND", None).await;
    }
    assert_eq!(samples(&pool).await, 0);

    // Found once, then "not found": the adapter probably misreads the courier now.
    for i in 0..3 {
        let number = format!("DUMMY-SEEN-{i}");
        let job = new_job(&pool, &number).await;
        report(&pool, job, "SUCCESS", None).await;
        sqlx::query(
            "UPDATE shipments SET current_status = 'IN_TRANSIT' WHERE tracking_number = $1",
        )
        .bind(&number)
        .execute(&pool)
        .await
        .unwrap();
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tracking_events e JOIN shipments s ON s.id = e.shipment_id WHERE s.tracking_number = $1",
        )
        .bind(&number)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1, "the first lookup found it");
        let user_id: Uuid = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        let key = courier_engine::services::api_keys::issue(&pool, user_id, None)
            .await
            .unwrap();
        let request: Uuid = sqlx::query_scalar(
            "SELECT r.id FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id WHERE s.tracking_number = $1",
        )
        .bind(&number)
        .fetch_one(&pool)
        .await
        .unwrap();
        let refreshed = call(
            &app(&pool),
            Method::POST,
            &format!("/v1/tracking-requests/{request}/refresh"),
            Some(&key),
            None,
        )
        .await;
        let job = Uuid::parse_str(refreshed.body["job"]["id"].as_str().unwrap_or_else(|| {
            refreshed.body["latest_job"]["id"]
                .as_str()
                .expect("a new job")
        }))
        .unwrap();
        report(&pool, job, "NOT_FOUND", None).await;
    }
    assert_eq!(samples(&pool).await, 3);
    let opened = tasks(&pool).await;
    assert_eq!(opened.len(), 1);
    assert_eq!(
        (opened[0].0.as_str(), opened[0].1.as_str()),
        ("repair", "dummy")
    );
    let class: String =
        sqlx::query_scalar("SELECT DISTINCT error_class FROM adapter_failure_samples")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(class, "NOT_FOUND");
}

fn test_store() -> courier_engine::services::credentials::PgSecretStore {
    courier_engine::services::credentials::PgSecretStore::new(
        courier_engine::services::crypto::MasterKey::from_hex(&"5a".repeat(32), 1).unwrap(),
    )
}

/// The worker of the job's attempt is handed the courier's login, as before it signs in: a
/// refusal is that login's (bug fixes 6c).
async fn signs_in(pool: &PgPool, job_id: Uuid) {
    use courier_engine::services::{
        credentials::{ResolveRequest, Resolved, resolve},
        worker_tokens,
    };
    let token = worker_tokens::issue(pool, "dummy", Some("t"))
        .await
        .unwrap()
        .unwrap();
    let worker = worker_tokens::authenticate(pool, &token)
        .await
        .unwrap()
        .unwrap();
    let reference: Uuid = sqlx::query_scalar(
        "SELECT c.id FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
          WHERE p.code = 'dummy' ORDER BY c.created_at LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let request = ResolveRequest {
        credential_ref: reference,
        job_id,
        attempt: 1,
    };
    let resolved = resolve(pool, &test_store(), &worker, request)
        .await
        .unwrap();
    assert!(
        matches!(resolved, Resolved::Secret(..)),
        "the login is handed out"
    );
}

async fn store_login(pool: &PgPool, password: &str) -> Uuid {
    courier_engine::services::credentials::set_credential(
        pool,
        &test_store(),
        "dummy",
        "t",
        json!({ "password": password }).as_object().unwrap(),
    )
    .await
    .unwrap()
}

async fn refused(pool: &PgPool, credential: Uuid) -> bool {
    sqlx::query_scalar("SELECT refused_at IS NOT NULL FROM provider_credentials WHERE id = $1")
        .bind(credential)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_login_is_never_a_repair_and_stops_lookups_until_a_new_login(pool: PgPool) {
    // The dummy courier is told to need a login for this test.
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'dummy'")
        .execute(&pool)
        .await
        .unwrap();
    let first = store_login(&pool, "pw").await;

    // It worked once ...
    let job = new_job(&pool, "DUMMY-AUTH-OK").await;
    report(&pool, job, "SUCCESS", None).await;
    // ... and is refused now: a wrong or changed password, not a broken adapter.
    let job = new_job(&pool, "DUMMY-AUTH-0").await;
    signs_in(&pool, job).await;
    report(&pool, job, "FAILURE", Some("AUTH_INVALID")).await;
    assert_eq!(samples(&pool).await, 0);
    assert!(tasks(&pool).await.is_empty());
    assert!(refused(&pool, first).await);
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'credential.refused'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 1);

    // The login is not tried again: new lookups and refreshes are refused with a clear answer.
    let (_, key) = user(&pool, "b@example.com").await;
    let reply = track(&app(&pool), &key, "DUMMY-AUTH-1").await;
    assert_eq!(reply.status, 409);
    assert_eq!(
        reply.body["error"]["code"], "login_refused",
        "{:?}",
        reply.body
    );
    // Polling leaves the courier alone too.
    sqlx::query("UPDATE shipments SET next_poll_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let jobs_before: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    poll_due(&pool, 100).await.unwrap();
    let jobs_after: i64 = sqlx::query_scalar("SELECT count(*) FROM tracking_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs_before, jobs_after);

    // A new login replaces the refused one, and lookups go on.
    let second = store_login(&pool, "pw2").await;
    assert!(!refused(&pool, second).await);
    let reply = track(&app(&pool), &key, "DUMMY-AUTH-2").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_login_stored_after_the_lookup_was_sent_is_not_marked_refused(pool: PgPool) {
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'dummy'")
        .execute(&pool)
        .await
        .unwrap();
    store_login(&pool, "old").await;
    let job = new_job(&pool, "DUMMY-AUTH-RACE").await;
    signs_in(&pool, job).await;
    // The user fixes the password while the lookup with the old one is under way.
    sqlx::query("UPDATE job_attempts SET dispatched_at = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();
    let fixed = store_login(&pool, "new").await;
    report(&pool, job, "FAILURE", Some("AUTH_INVALID")).await;
    assert!(!refused(&pool, fixed).await);
}

async fn job_state(pool: &PgPool, job: Uuid) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT j.status::text, a.closed_by::text, a.error_class::text
           FROM tracking_jobs j JOIN job_attempts a ON a.job_id = j.id AND a.attempt = 1
          WHERE j.id = $1",
    )
    .bind(job)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_refused_login_closes_the_lookups_queued_with_it_and_no_others(pool: PgPool) {
    // Bug fixes 4c1: lookups queued before the refusal were still handed the login; each
    // sign-in with it could count towards locking the account.
    sqlx::query("UPDATE providers SET requires_credential = true WHERE code = 'dummy'")
        .execute(&pool)
        .await
        .unwrap();
    store_login(&pool, "pw").await;
    let first = new_job(&pool, "DUMMY-QUEUED-1").await;
    let queued = new_job(&pool, "DUMMY-QUEUED-2").await;
    // Another organization, with its own login: its lookups are not touched.
    let (_, globex_key) = common::user_of(&pool, "g@globex.example.com", "Globex").await;
    let globex = common::organization(&pool, "Globex").await;
    courier_engine::services::credentials::set_credential_for(
        &pool,
        &test_store(),
        "dummy",
        "globex",
        json!({ "password": "globex-pw" }).as_object().unwrap(),
        Some(globex),
        courier_engine::services::credentials::Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    let reply = track(&app(&pool), &globex_key, "DUMMY-QUEUED-3").await;
    assert_eq!(reply.status, 201, "{:?}", reply.body);
    let theirs = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();

    signs_in(&pool, first).await;
    report(&pool, first, "FAILURE", Some("AUTH_INVALID")).await;

    let (status, closed_by, class) = job_state(&pool, queued).await;
    assert_eq!(
        (closed_by.as_deref(), class.as_deref()),
        (Some("engine"), Some("AUTH_INVALID"))
    );
    assert!(
        ["RETRYING", "FAILED"].contains(&status.as_str()),
        "{status}"
    );
    // The retry scheduler then ends it: the courier needs a login, and it was refused.
    sqlx::query("UPDATE tracking_jobs SET next_attempt_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(queued)
        .execute(&pool)
        .await
        .unwrap();
    courier_engine::services::retry_scheduler::open_due_attempts(&pool, 100)
        .await
        .unwrap();
    assert_eq!(job_state(&pool, queued).await.0, "FAILED");
    let sent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox_messages WHERE payload -> 'payload' ->> 'job_id' = $1",
    )
    .bind(queued.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sent, 1, "no second sign-in");

    let (status, closed_by, _) = job_state(&pool, theirs).await;
    assert_eq!((status.as_str(), closed_by), ("QUEUED", None));
    let audited: Value =
        sqlx::query_scalar("SELECT details FROM audit_log WHERE action = 'credential.refused'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited["lookups_closed"], 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_lookup_on_its_last_try_goes_on_without_an_optional_login_the_courier_refused(
    pool: PgPool,
) {
    // The dummy courier works without a login. Bug fixes 4c1 (review): closing the queued
    // lookup must not use up its last try.
    store_login(&pool, "pw").await;
    let first = new_job(&pool, "DUMMY-LAST-1").await;
    let last = new_job(&pool, "DUMMY-LAST-2").await;
    // A worker has picked it up already, and it is on its last try.
    sqlx::query("UPDATE tracking_jobs SET status = 'PROCESSING', max_attempts = 1, execution_deadline_at = now() + interval '1 minute' WHERE id = $1")
        .bind(last)
        .execute(&pool)
        .await
        .unwrap();
    signs_in(&pool, first).await;
    report(&pool, first, "FAILURE", Some("AUTH_INVALID")).await;
    let (status, closed_by, _) = job_state(&pool, last).await;
    assert_eq!(
        (status.as_str(), closed_by.as_deref()),
        ("RETRYING", Some("engine"))
    );
    sqlx::query("UPDATE tracking_jobs SET next_attempt_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(last)
        .execute(&pool)
        .await
        .unwrap();
    courier_engine::services::retry_scheduler::open_due_attempts(&pool, 100)
        .await
        .unwrap();
    // It runs again, without the refused login.
    let (status, reference): (String, Option<String>) = sqlx::query_as(
        "SELECT j.status::text, o.payload -> 'payload' ->> 'credential_ref'
           FROM tracking_jobs j JOIN outbox_messages o ON o.payload -> 'payload' ->> 'job_id' = j.id::text
                                                     AND (o.payload -> 'payload' ->> 'attempt')::int = 2
          WHERE j.id = $1",
    )
    .bind(last)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), reference), ("QUEUED", None));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_optional_login_the_courier_refused_is_not_sent_with_lookups(pool: PgPool) {
    // The dummy courier works without a login; one is stored and has been refused.
    let login = store_login(&pool, "pw").await;
    sqlx::query("UPDATE provider_credentials SET refused_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    let job = new_job(&pool, "DUMMY-OPTIONAL-1").await;
    let reference: Option<String> = sqlx::query_scalar(
        "SELECT payload -> 'payload' ->> 'credential_ref' FROM outbox_messages
          WHERE payload -> 'payload' ->> 'job_id' = $1",
    )
    .bind(job.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reference, None);
    // Until a login is stored that was not refused.
    let fresh = store_login(&pool, "pw2").await;
    assert_ne!(fresh, login);
    let job = new_job(&pool, "DUMMY-OPTIONAL-2").await;
    let reference: Option<String> = sqlx::query_scalar(
        "SELECT payload -> 'payload' ->> 'credential_ref' FROM outbox_messages
          WHERE payload -> 'payload' ->> 'job_id' = $1",
    )
    .bind(job.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reference, Some(fresh.to_string()));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_with_a_nul_character_is_kept_without_it(pool: PgPool) {
    // Bug fixes 4c2b: a courier page with a NUL in a status text made its result fail for
    // good; PostgreSQL stores none.
    let job = new_job(&pool, "DUMMY-NUL-1").await;
    let payload = json!({
        "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
        "outcome": "SUCCESS",
        "raw_response": { "content_type": "text/html", "body": "<p>On\u{0} the way</p>" },
        "events": [{ "raw_status": "PKG_OUT_FOR_DELIVERY", "raw_description": "On\u{0} the way",
                     "occurred_at": "2026-11-24T09:00:00Z", "location": { "city\u{0}": "Pune\u{0}" } }],
        "metrics": { "duration_ms": 200 },
    });
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0", "payload": payload,
    })
    .to_string();
    let handled = handle_event(&pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
    assert!(
        matches!(
            handled,
            courier_engine::services::events::Handled::Processed
        ),
        "{handled:?}"
    );
    let (description, location): (String, Value) =
        sqlx::query_as("SELECT raw_description, location FROM tracking_events")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(description, "On the way");
    assert_eq!(location, json!({ "city": "Pune" }));
    let status: String = sqlx::query_scalar("SELECT status::text FROM tracking_jobs WHERE id = $1")
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "COMPLETED");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_event_dated_years_ahead_does_not_pin_the_status(pool: PgPool) {
    // Bug fixes 4c2b: a misread date (2099) stayed the latest event for ever.
    new_job(&pool, "DUMMY-FUTURE-1").await;
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at,
                                      created_at, dedupe_key)
         SELECT gen_random_uuid(), s.id, e.raw, e.status::shipment_status, e.occurred, e.recorded,
                tracking_event_key(e.raw, e.occurred, NULL, NULL)
           FROM shipments s, (VALUES
               ('PKG_OUT_FOR_DELIVERY', 'OUT_FOR_DELIVERY', timestamptz '2099-01-01', now() - interval '2 hours'),
               ('PKG_DELIVERED', 'DELIVERED', now() - interval '1 hour', now())
           ) AS e (raw, status, occurred, recorded)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let shipment: Uuid = sqlx::query_scalar("SELECT id FROM shipments")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    courier_engine::services::events::recompute_shipment_status(&mut tx, shipment)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (status, future): (String, bool) =
        sqlx::query_as("SELECT current_status::text, last_event_at > now() FROM shipments")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), future), ("DELIVERED", false));
}

/// A successful result with one event of the given wording.
fn result_with(job: Uuid, raw_status: &str) -> Vec<u8> {
    json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": Uuid::now_v7(), "causation_id": null,
        "producer": "adapter-dummy@0.1.0",
        "payload": {
            "job_id": job, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
            "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": "0.1.0",
            "started_at": "2026-11-24T10:00:00.100Z", "finished_at": "2026-11-24T10:00:00.300Z",
            "outcome": "SUCCESS",
            "raw_response": { "content_type": "text/html", "body": PAGE },
            "events": [{ "raw_status": raw_status, "occurred_at": "2026-11-24T09:00:00Z" }],
            "metrics": { "duration_ms": 200 },
        },
    })
    .to_string()
    .into_bytes()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_mapping_waits_for_a_result_being_stored_and_then_applies_to_it(pool: PgPool) {
    // Bug fixes 4c2b: the result's event was inserted UNKNOWN (the mapping was not committed
    // yet), and the mapping change did not see the event: it stayed UNKNOWN.
    new_job(&pool, "DUMMY-RACE-1").await;
    // A result being stored: it holds the courier's mappings (shared) and has inserted its
    // event, still UNKNOWN, but has not committed.
    let mut result = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('status-mappings:' || (SELECT id FROM providers WHERE code = 'dummy')::text, 0))")
    .execute(&mut *result)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at, dedupe_key)
         SELECT gen_random_uuid(), id, 'PKG_ODD_WORDING', 'UNKNOWN', now(),
                tracking_event_key('PKG_ODD_WORDING', now(), NULL, NULL) FROM shipments",
    )
    .execute(&mut *result)
    .await
    .unwrap();
    let mapping = tokio::spawn({
        let pool = pool.clone();
        async move {
            courier_engine::services::mappings::set_mapping(
                &pool,
                "dummy",
                "PKG_ODD_WORDING",
                courier_engine::domain::ShipmentStatus::InTransit,
                "admin",
            )
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !mapping.is_finished(),
        "the mapping change waits for the result"
    );
    result.commit().await.unwrap();
    let applied = mapping.await.unwrap();
    assert_eq!(applied.events_updated, 1);
    let status: String = sqlx::query_scalar("SELECT normalized_status::text FROM tracking_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "IN_TRANSIT");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_waits_for_a_mapping_change_and_then_uses_it(pool: PgPool) {
    let job = new_job(&pool, "DUMMY-RACE-2").await;
    // A mapping change holds the courier's mappings and has inserted its mapping.
    let mut change = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('status-mappings:' || (SELECT id FROM providers WHERE code = 'dummy')::text, 0))")
        .execute(&mut *change)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO provider_status_mappings (id, provider_id, raw_status, normalized_status, source)
         SELECT gen_random_uuid(), id, 'PKG_ODD_WORDING', 'IN_TRANSIT', 'admin' FROM providers WHERE code = 'dummy'",
    )
    .execute(&mut *change)
    .await
    .unwrap();
    let stored = tokio::spawn({
        let pool = pool.clone();
        async move {
            handle_event(
                &pool,
                &result_with(job, "PKG_ODD_WORDING"),
                Sender::Engine,
                POLICY,
            )
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !stored.is_finished(),
        "the result waits for the mapping change"
    );
    change.commit().await.unwrap();
    stored.await.unwrap();
    let status: String = sqlx::query_scalar("SELECT normalized_status::text FROM tracking_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "IN_TRANSIT");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unreadable_dead_letter_with_a_nul_is_recorded(pool: PgPool) {
    // Bug fixes 4c2b: its text was stored as it came; PostgreSQL refused the NUL and the
    // record was lost.
    let handled = courier_engine::services::dead_letter::handle_dead_letter(
        &pool,
        b"not json \0 at all",
        "adapter.dummy.jobs",
        None,
        &json!({ "x-note\u{0}": "a\u{0}b" }),
        POLICY,
    )
    .await
    .unwrap();
    assert_eq!(
        handled,
        courier_engine::services::dead_letter::DeadLetterHandled::RecordedOnly
    );
    let payload: Value = sqlx::query_scalar("SELECT payload FROM dead_letters")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payload, json!("not json  at all"));
    let headers: Value = sqlx::query_scalar("SELECT headers FROM dead_letters")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(headers, json!({ "x-note": "ab" }));

    // A readable one: the broker's reason is stored without a NUL as well.
    let job = new_job(&pool, "DUMMY-DLQ-NUL").await;
    let message: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_messages WHERE payload -> 'payload' ->> 'job_id' = $1",
    )
    .bind(job.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    courier_engine::services::dead_letter::handle_dead_letter(
        &pool,
        message.to_string().as_bytes(),
        "adapter.dummy.jobs",
        Some("delivery\0_limit"),
        &json!({}),
        POLICY,
    )
    .await
    .unwrap();
    let reason: String = sqlx::query_scalar("SELECT reason FROM dead_letters WHERE job_id = $1")
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reason, "delivery_limit");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn future_dated_events_of_one_result_keep_the_couriers_order(pool: PgPool) {
    // All of one result's far-future events count as recorded at the same moment; the
    // courier's dates then decide, not the order the adapter listed them in (newest first).
    new_job(&pool, "DUMMY-FUTURE-2").await;
    for (raw, status, occurred) in [
        (
            "PKG_OUT_FOR_DELIVERY",
            "OUT_FOR_DELIVERY",
            "2099-02-01T00:00:00Z",
        ),
        ("PKG_IN_TRANSIT", "IN_TRANSIT", "2099-01-01T00:00:00Z"),
    ] {
        sqlx::query(
            "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at,
                                          created_at, dedupe_key)
             SELECT $1, s.id, $2, $3::shipment_status, $4::timestamptz, timestamptz '2026-12-01',
                    tracking_event_key($2, $4::timestamptz, NULL, NULL)
               FROM shipments s",
        )
        .bind(Uuid::now_v7())
        .bind(raw)
        .bind(status)
        .bind(occurred)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    let shipment: Uuid = sqlx::query_scalar("SELECT id FROM shipments")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    courier_engine::services::events::recompute_shipment_status(&mut tx, shipment)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let status: String = sqlx::query_scalar("SELECT current_status::text FROM shipments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "OUT_FOR_DELIVERY");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_adapter_gets_at_most_three_repairs_a_day(pool: PgPool) {
    // Three repairs today already (each published a new version that broke again).
    for version in ["0.0.7", "0.0.8", "0.0.9"] {
        sqlx::query(
            "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, status, finished_at, merged_at,
                                       verification, verified_at)
             VALUES ($1, 'repair', 'dummy', $2, 'published', now(), now() - interval '1 hour',
                     'failed', now() - interval '30 minutes')",
        )
        .bind(Uuid::now_v7())
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    }
    drift(&pool, "DUMMY-CAP", "0.1.0", 3).await;
    assert_eq!(samples(&pool).await, 3, "the answers are still kept");
    assert_eq!(tasks(&pool).await.len(), 3, "but no fourth repair opens");

    // A day later the adapter may be repaired again.
    sqlx::query("UPDATE repair_tasks SET created_at = now() - interval '25 hours'")
        .execute(&pool)
        .await
        .unwrap();
    drift(&pool, "DUMMY-CAP-LATER", "0.1.0", 1).await;
    assert_eq!(tasks(&pool).await.len(), 4);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn not_found_for_old_or_finished_shipments_is_no_fault_of_the_adapter(pool: PgPool) {
    // Couriers delete shipments that ended or went quiet long ago.
    for (i, change) in [
        // Delivered.
        "UPDATE tracking_events e SET normalized_status = 'DELIVERED' FROM shipments s
          WHERE s.id = e.shipment_id AND s.tracking_number = $1",
        // Quiet for 40 days.
        "UPDATE tracking_events e SET occurred_at = now() - interval '40 days' FROM shipments s
          WHERE s.id = e.shipment_id AND s.tracking_number = $1",
        // Returned to the sender.
        "UPDATE tracking_events e SET normalized_status = 'RETURNED' FROM shipments s
          WHERE s.id = e.shipment_id AND s.tracking_number = $1",
    ]
    .iter()
    .enumerate()
    {
        let number = format!("DUMMY-OLD-{i}");
        let job = new_job(&pool, &number).await;
        report(&pool, job, "SUCCESS", None).await;
        sqlx::query(*change)
            .bind(&number)
            .execute(&pool)
            .await
            .unwrap();
        // The next lookup of the same shipment says "not found".
        let next = Uuid::now_v7();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO tracking_jobs (id, shipment_id, adapter_id, trigger, status, attempt,
                                        max_attempts, correlation_id, queue_deadline_at)
             SELECT $1, j.shipment_id, j.adapter_id, j.trigger, 'QUEUED', 1, j.max_attempts, $1,
                    now() + interval '10 minutes'
               FROM tracking_jobs j WHERE j.id = $2",
        )
        .bind(next)
        .bind(job)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_attempts (id, job_id, attempt, dispatched_at) VALUES ($2, $1, 1, now())",
        )
        .bind(next)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        report(&pool, next, "NOT_FOUND", None).await;
    }
    assert_eq!(samples(&pool).await, 0);
    assert!(tasks(&pool).await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_task_carries_numbers_the_adapter_read_before_for_its_trial_run(pool: PgPool) {
    // Read once successfully ...
    let job = new_job(&pool, "DUMMY-GOOD-1").await;
    report(&pool, job, "SUCCESS", None).await;
    // ... then the adapter breaks.
    drift(&pool, "DUMMY-TRIAL", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().expect("a task");
    let numbers: Vec<(&str, &str, i64)> = task
        .trial_numbers
        .iter()
        .map(|n| (n.tracking_number.as_str(), n.expect.as_str(), n.events))
        .collect();
    // Phase 8.5: one shipment it failed on is tried live too, after the found ones.
    assert_eq!(numbers.len(), 2, "{numbers:?}");
    assert_eq!(numbers[0], ("DUMMY-GOOD-1", "found", 1));
    assert!(numbers[1].0.starts_with("DUMMY-TRIAL"), "{numbers:?}");
    assert_eq!((numbers[1].1, numbers[1].2), ("failed", 0));
    let shown = serde_json::to_value(&task).unwrap();
    assert_eq!(shown["trial_numbers"][0]["expect"], "found");
    assert_eq!(shown["trial_numbers"][1]["expect"], "failed");
}

// ----------------------------------------------------------------------------- bug fixes 2

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_handed_out_three_times_without_a_result_fails(pool: PgPool) {
    drift(&pool, "DUMMY-A", "0.1.0", 3).await;
    let first = repairs::claim(&pool).await.unwrap().unwrap();
    let silent = "UPDATE repair_tasks SET claimed_at = now() - interval '3 hours'";
    let mut tokens = vec![first.claim_token];
    for _ in 1..repairs::MAX_CLAIMS {
        sqlx::query(silent).execute(&pool).await.unwrap();
        let again = repairs::claim(&pool)
            .await
            .unwrap()
            .expect("handed out again");
        assert_eq!(again.id, first.id);
        tokens.push(again.claim_token);
    }
    tokens.dedup();
    assert_eq!(tokens.len(), 3, "a new token for each claim");

    // An earlier claim's late result is not taken.
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: "0123abc".into(),
        summary: "late".into(),
    };
    assert!(
        !repairs::finish(&pool, first.id, tokens[0], &done)
            .await
            .unwrap()
    );

    sqlx::query(silent).execute(&pool).await.unwrap();
    assert!(
        repairs::claim(&pool).await.unwrap().is_none(),
        "not a fourth time"
    );
    let (status, reason): (String, String) =
        sqlx::query_as("SELECT status, failure_reason FROM repair_tasks")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(reason.contains("3 times"), "{reason}");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_uses_only_the_login_of_an_organization_whose_lookups_failed(pool: PgPool) {
    use courier_engine::services::credentials::{login_for_repair, set_credential_for};
    let store = test_store();
    let (_, key_a) = common::user_of(&pool, "a@a.example.com", "Org A").await;
    let org_a = common::organization(&pool, "Org A").await;
    let org_b = common::organization(&pool, "Org B").await;
    let login = |password: &str| json!({ "password": password }).as_object().unwrap().clone();
    set_credential_for(
        &pool,
        &store,
        "dummy",
        "a",
        &login("org-a-secret"),
        Some(org_a),
        courier_engine::services::credentials::Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();

    // Org A's lookups fail with the broken adapter.
    for i in 0..3 {
        let reply = track(&app(&pool), &key_a, &format!("DUMMY-A-{i}")).await;
        let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
        fail(&pool, job, "0.1.0", "SCHEMA_DRIFT", Some(PAGE)).await;
    }
    // Org B stores a login later; it asked for nothing.
    set_credential_for(
        &pool,
        &store,
        "dummy",
        "b",
        &login("org-b-secret"),
        Some(org_b),
        courier_engine::services::credentials::Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();

    let task = repairs::claim(&pool).await.unwrap().expect("a repair task");
    let used = login_for_repair(&pool, &store, task.id, task.claim_token)
        .await
        .unwrap()
        .expect("org A's login");
    assert_eq!(used["password"], "org-a-secret");
    assert!(
        login_for_repair(&pool, &store, task.id, Uuid::now_v7())
            .await
            .unwrap()
            .is_none(),
        "another claim gets nothing"
    );

    // Without org A's login there is none to use: org B's is never taken.
    sqlx::query("UPDATE provider_credentials SET revoked_at = now() WHERE organization_id = $1")
        .bind(org_a)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        login_for_repair(&pool, &store, task.id, task.claim_token)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dry_run_is_shown_as_a_dry_run_not_as_a_failed_repair(pool: PgPool) {
    // Audit 2026-12-04 M16. The service reports it as it arrives over the internal API.
    let dry: Finish = serde_json::from_value(json!({
        "status": "failed", "reason": "dry run: checked and committed locally, not pushed",
        "dry_run": true,
    }))
    .unwrap();
    let failed: Finish =
        serde_json::from_value(json!({ "status": "failed", "reason": "tests did not pass" }))
            .unwrap();
    drift(&pool, "DUMMY-DRY", "0.1.0", 3).await;
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &dry)
            .await
            .unwrap()
    );
    let rows = repairs::list(&pool, 10).await.unwrap();
    let row = rows.iter().find(|r| r.id == task.id).unwrap();
    assert_eq!(
        row.status, "failed",
        "it still ends without a fix, and the repair waits"
    );
    assert!(row.dry_run);
    assert_eq!(row.shown_status(), "dry run");
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM audit_log WHERE action = 'repair.finished' ORDER BY occurred_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reason.as_deref(), Some("dry_run"));

    // A real failure is still shown as one.
    repairs::request_repair(&pool, "dummy").await.unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert!(
        repairs::finish(&pool, task.id, task.claim_token, &failed)
            .await
            .unwrap()
    );
    let rows = repairs::list(&pool, 10).await.unwrap();
    let row = rows.iter().find(|r| r.id == task.id).unwrap();
    assert_eq!(row.shown_status(), "failed");
}
