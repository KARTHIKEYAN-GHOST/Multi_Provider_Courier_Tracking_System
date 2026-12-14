//! Review_1 part 3a: a repair is done when its fix is seen working; every failure counts
//! towards an adapter's health; a person is told when nothing else will help.

mod common;

use common::{app, track, user};
use courier_engine::{
    db,
    services::{
        close_attempt::RetryPolicy,
        events::{Sender, handle_event},
        health,
        repairs::{self, Finish, Reported},
        verification,
    },
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const POLICY: RetryPolicy = RetryPolicy {
    max_dead_letter_retries: 1,
};
const PAGE: &str = "<html><body><div class='new'>layout changed</div></body></html>";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

async fn new_job(pool: &PgPool, key: &str, tracking_number: &str) -> Uuid {
    let reply = track(&app(pool), key, tracking_number).await;
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

/// A worker's result for `job_id`: SUCCESS, NOT_FOUND, or FAILURE of `class`.
async fn finish(pool: &PgPool, job_id: Uuid, version: &str, outcome: &str, class: Option<&str>) {
    let mut payload = json!({
        "job_id": job_id, "attempt": 1, "execution_id": Uuid::now_v7(), "delivery_count": 0,
        "worker_id": "dummy-test", "adapter_key": "dummy", "adapter_version": version,
        "started_at": "2026-12-06T10:00:00.100Z", "finished_at": "2026-12-06T10:00:00.300Z",
        "outcome": outcome,
    });
    match outcome {
        "SUCCESS" => {
            payload["raw_response"] = json!({ "content_type": "text/html", "body": PAGE });
            payload["events"] =
                json!([{ "raw_status": "In transit", "occurred_at": "2026-12-06T09:00:00Z" }]);
            payload["metrics"] = json!({ "duration_ms": 200 });
        }
        "FAILURE" => {
            payload["error"] = json!({ "class": class.unwrap(), "message": "it went wrong",
                                       "retryable": false, "retry_after_ms": null });
            payload["raw_response"] = json!({ "content_type": "text/html", "body": PAGE });
        }
        _ => {}
    }
    let body = json!({
        "message_id": Uuid::now_v7(), "type": "job.result", "schema_version": "1.0",
        "occurred_at": "2026-12-06T10:00:00Z", "correlation_id": Uuid::now_v7(),
        "causation_id": null, "producer": format!("adapter-dummy@{version}"), "payload": payload,
    })
    .to_string();
    handle_event(pool, body.as_bytes(), Sender::Engine, POLICY)
        .await
        .unwrap();
}

/// Three shipments the adapter cannot read open a repair; the AI publishes it; it is merged.
async fn merged(pool: &PgPool, key: &str) -> Uuid {
    for number in ["DUMMY-F1", "DUMMY-F2", "DUMMY-F3"] {
        let job = new_job(pool, key, number).await;
        finish(pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
    }
    let task = repairs::claim(pool).await.unwrap().unwrap();
    let done = Finish::Published {
        proven: false,
        record: None,
        commit_sha: SHA.into(),
        summary: "reads the new layout".into(),
    };
    assert!(
        repairs::finish(pool, task.id, task.claim_token, &done)
            .await
            .unwrap()
    );
    assert_eq!(
        repairs::merged(pool, task.id, SHA).await.unwrap(),
        Reported::Recorded
    );
    task.id
}

async fn held(pool: &PgPool) -> bool {
    let mut conn = pool.acquire().await.unwrap();
    db::providers::dispatch_target_by_code(&mut conn, "dummy")
        .await
        .unwrap()
        .unwrap()
        .under_repair
}

async fn verification_of(pool: &PgPool, task: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT verification FROM repair_tasks WHERE id = $1")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn alerts(pool: &PgPool, kind: &str) -> Vec<serde_json::Value> {
    sqlx::query_scalar("SELECT details FROM alerts WHERE kind = $1 ORDER BY created_at")
        .bind(kind)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The merge was `minutes` ago; sends the canaries due and returns the newest canary's job.
async fn canary_after(pool: &PgPool, task: Uuid, minutes: i32) -> Option<Uuid> {
    sqlx::query(
        "UPDATE repair_tasks SET merged_at = now() - make_interval(mins => $2) WHERE id = $1",
    )
    .bind(task)
    .bind(minutes)
    .execute(pool)
    .await
    .unwrap();
    if verification::send_canaries(pool).await.unwrap() == 0 {
        return None;
    }
    sqlx::query_scalar("SELECT canary_job_id FROM repair_tasks WHERE id = $1")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_merged_fix_holds_the_lookups_until_a_new_version_works(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let task = merged(&pool, &key).await;
    assert!(held(&pool).await, "merged is not deployed");
    assert!(
        alerts(&pool, "adapter_repaired").await.is_empty(),
        "not at the merge any more"
    );

    // Not before the automatic update could have deployed it.
    assert_eq!(canary_after(&pool, task, 1).await, None);
    let canary = canary_after(&pool, task, 5).await.expect("a canary lookup");
    let mut conn = pool.acquire().await.unwrap();
    assert!(verification::is_canary(&mut conn, canary).await.unwrap());
    drop(conn);
    // One at a time: a second is not sent while the first is under way.
    sqlx::query("UPDATE repair_tasks SET canary_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(verification::send_canaries(&pool).await.unwrap(), 0);
    sqlx::query("UPDATE repair_tasks SET canary_at = now()")
        .execute(&pool)
        .await
        .unwrap();

    // The old version answers: the fix is not running yet. Nothing is decided.
    finish(&pool, canary, "0.1.0", "SUCCESS", None).await;
    assert_eq!(verification_of(&pool, task).await, None);
    assert!(held(&pool).await);
    // Sent again only after CANARY_EVERY_MINUTES.
    assert_eq!(verification::send_canaries(&pool).await.unwrap(), 0);
    sqlx::query("UPDATE repair_tasks SET canary_at = now() - interval '11 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(verification::send_canaries(&pool).await.unwrap(), 1);
    let second: Uuid = sqlx::query_scalar("SELECT canary_job_id FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(second, canary);

    // The new version answers and works.
    finish(&pool, second, "0.2.0", "SUCCESS", None).await;
    assert_eq!(
        verification_of(&pool, task).await.as_deref(),
        Some("passed")
    );
    assert!(!held(&pool).await);
    assert_eq!(alerts(&pool, "adapter_repaired").await.len(), 1);
    assert!(alerts(&pool, "needs_person").await.is_empty());
    let mut conn = pool.acquire().await.unwrap();
    assert!(!verification::is_canary(&mut conn, second).await.unwrap());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_new_version_that_cannot_read_the_page_either_asks_a_person(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let task = merged(&pool, &key).await;
    let canary = canary_after(&pool, task, 5).await.unwrap();
    finish(&pool, canary, "0.2.0", "FAILURE", Some("PARSE_ERROR")).await;
    assert_eq!(
        verification_of(&pool, task).await.as_deref(),
        Some("failed")
    );
    assert!(
        !held(&pool).await,
        "the pause ends: its failures count for a new repair"
    );
    let needs = alerts(&pool, "needs_person").await;
    assert_eq!(needs.len(), 1);
    assert_eq!(needs[0]["reason"], "repair_did_not_help");
    assert!(alerts(&pool, "adapter_repaired").await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_blocked_or_not_found_canary_decides_nothing(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let task = merged(&pool, &key).await;
    // The failures were before the merge (as they are: the repair took a while).
    sqlx::query("UPDATE tracking_jobs SET created_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    let canary = canary_after(&pool, task, 5).await.unwrap();
    finish(&pool, canary, "0.2.0", "FAILURE", Some("BLOCKED")).await;
    assert_eq!(verification_of(&pool, task).await, None);
    assert!(held(&pool).await);

    // The next canary asks another shipment: the first one may stay unreadable for hours.
    let shipment_of = |job: Uuid| {
        sqlx::query_scalar::<_, Uuid>("SELECT shipment_id FROM tracking_jobs WHERE id = $1")
            .bind(job)
            .fetch_one(&pool)
    };
    let first = shipment_of(canary).await.unwrap();
    sqlx::query("UPDATE repair_tasks SET canary_at = now() - interval '11 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(verification::send_canaries(&pool).await.unwrap(), 1);
    let second: Uuid = sqlx::query_scalar("SELECT canary_job_id FROM repair_tasks WHERE id = $1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(shipment_of(second).await.unwrap(), first);
    finish(&pool, second, "0.2.0", "NOT_FOUND", None).await;
    assert_eq!(
        verification_of(&pool, task).await,
        None,
        "not found proves nothing either"
    );
    assert!(held(&pool).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_fix_never_seen_working_is_given_up_on_and_a_person_told(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let task = merged(&pool, &key).await;
    assert_eq!(verification::expire_verifications(&pool).await.unwrap(), 0);
    sqlx::query("UPDATE repair_tasks SET merged_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !held(&pool).await,
        "the pause itself ends after VERIFY_WAIT_HOURS"
    );
    assert_eq!(verification::expire_verifications(&pool).await.unwrap(), 1);
    assert_eq!(
        verification_of(&pool, task).await.as_deref(),
        Some("timed_out")
    );
    let needs = alerts(&pool, "needs_person").await;
    assert_eq!(needs.len(), 1);
    assert_eq!(needs[0]["reason"], "repair_not_verified");
    assert_eq!(verification::expire_verifications(&pool).await.unwrap(), 0);
    // The failed lookups run again.
    let due: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shipments WHERE next_poll_at <= now() + interval '1 second'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(due, 3);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn failures_while_the_fix_was_not_yet_running_do_not_open_another_repair(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // Lookups under way before the repair held the courier finish after the merge, with the
    // old version: the fix was not deployed yet, not broken.
    let mut late = Vec::new();
    for number in ["DUMMY-G1", "DUMMY-G2", "DUMMY-G3"] {
        late.push(new_job(&pool, &key, number).await);
    }
    merged(&pool, &key).await;
    for job in late {
        finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
    }
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tasks, 1);
    assert!(held(&pool).await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_courier_with_few_lookups_gets_a_repair_over_a_week(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // One failure a day for three days: never three in 24 hours.
    for (days, number) in [(3, "DUMMY-L1"), (2, "DUMMY-L2")] {
        let job = new_job(&pool, &key, number).await;
        finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
        sqlx::query(
            "UPDATE adapter_failure_samples SET created_at = now() - make_interval(days => $1)
              WHERE tracking_number = $2",
        )
        .bind(days)
        .bind(number)
        .execute(&pool)
        .await
        .unwrap();
    }
    let job = new_job(&pool, &key, "DUMMY-L3").await;
    finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tasks, 1, "three shipments in a week, and no success since");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_success_in_between_means_the_odd_failures_are_not_a_broken_adapter(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for (days, number) in [(3, "DUMMY-L1"), (2, "DUMMY-L2")] {
        let job = new_job(&pool, &key, number).await;
        finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
        sqlx::query(
            "UPDATE adapter_failure_samples SET created_at = now() - make_interval(days => $1)
              WHERE tracking_number = $2",
        )
        .bind(days)
        .bind(number)
        .execute(&pool)
        .await
        .unwrap();
    }
    let ok = new_job(&pool, &key, "DUMMY-OK").await;
    finish(&pool, ok, "0.1.0", "SUCCESS", None).await;
    let job = new_job(&pool, &key, "DUMMY-L3").await;
    finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tasks, 0);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn mostly_failing_lookups_raise_a_degraded_alert_once(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // The adapter's own failures: blocks and timeouts on the courier's side would open the
    // courier's breaker instead (Phase 9, A17), which is no adapter's fault.
    for i in 0..10 {
        let job = new_job(&pool, &key, &format!("DUMMY-H{i}")).await;
        if i < 4 {
            finish(&pool, job, "0.1.0", "SUCCESS", None).await;
        } else if i < 7 {
            finish(&pool, job, "0.1.0", "FAILURE", Some("UNKNOWN")).await;
        } else {
            finish(&pool, job, "0.1.0", "FAILURE", Some("ADAPTER_TIMEOUT")).await;
        }
    }
    assert_eq!(health::check_health(&pool).await.unwrap(), 1);
    assert_eq!(health::check_health(&pool).await.unwrap(), 1);
    let degraded = alerts(&pool, "adapter_degraded").await;
    assert_eq!(degraded.len(), 1, "once a day per version");
    assert_eq!(degraded[0]["runs"], 10);
    assert_eq!(degraded[0]["succeeded"], 4);
    assert_eq!(
        degraded[0]["failures"],
        json!({ "UNKNOWN": 3, "ADAPTER_TIMEOUT": 3 })
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_users_own_failures_and_a_healthy_adapter_raise_nothing(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    for i in 0..12 {
        let job = new_job(&pool, &key, &format!("DUMMY-U{i}")).await;
        match i {
            0..4 => finish(&pool, job, "0.1.0", "SUCCESS", None).await,
            4..6 => finish(&pool, job, "0.1.0", "NOT_FOUND", None).await,
            _ => finish(&pool, job, "0.1.0", "FAILURE", Some("AUTH_INVALID")).await,
        }
    }
    assert_eq!(
        health::check_health(&pool).await.unwrap(),
        0,
        "6 counted runs, all fine"
    );
    assert!(alerts(&pool, "adapter_degraded").await.is_empty());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_nobody_picks_up_for_a_day_asks_a_person_once(pool: PgPool) {
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, created_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', now() - interval '25 hours'),
                ($2, 'repair', 'other', '0.0.9', now() - interval '2 hours')",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(health::flag_unclaimed_tasks(&pool).await.unwrap(), 1);
    assert_eq!(health::flag_unclaimed_tasks(&pool).await.unwrap(), 0);
    let needs = alerts(&pool, "needs_person").await;
    assert_eq!(needs.len(), 1);
    assert_eq!(needs[0]["reason"], "task_not_picked_up");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn every_version_a_worker_runs_is_recorded_with_its_last_success(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    let job = new_job(&pool, &key, "DUMMY-V1").await;
    finish(&pool, job, "0.3.0", "FAILURE", Some("BLOCKED")).await;
    let job = new_job(&pool, &key, "DUMMY-V2").await;
    finish(&pool, job, "0.3.1", "SUCCESS", None).await;
    let versions: Vec<(String, bool)> = sqlx::query_as(
        "SELECT version, last_success_at IS NOT NULL FROM adapter_versions ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        versions,
        [("0.3.0".to_string(), false), ("0.3.1".to_string(), true)]
    );
}

// ----------------------------------------------------------------------------- Phase 8.5 / 8.6

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_task_not_picked_up_for_6_hours_raises_needs_person(pool: PgPool) {
    assert_eq!(
        health::UNCLAIMED_HOURS,
        6,
        "as long as a repair pauses its courier"
    );
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version, created_at)
         VALUES ($1, 'repair', 'dummy', '0.1.0', now() - interval '6 hours 1 minute'),
                ($2, 'repair', 'other', '0.0.9', now() - interval '5 hours 50 minutes')",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(health::flag_unclaimed_tasks(&pool).await.unwrap(), 1);
    let needs = alerts(&pool, "needs_person").await;
    assert_eq!(needs.len(), 1);
    assert_eq!(needs[0]["adapter_key"], "dummy");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_tasks_trial_numbers_include_the_failed_shipments(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    // One shipment read last week: it must still be found.
    let good = new_job(&pool, &key, "DUMMY-OK-9").await;
    finish(&pool, good, "0.1.0", "SUCCESS", None).await;
    for number in ["DUMMY-F1", "DUMMY-F2", "DUMMY-F3"] {
        let job = new_job(&pool, &key, number).await;
        finish(&pool, job, "0.1.0", "FAILURE", Some("SCHEMA_DRIFT")).await;
    }
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(task.kind, "repair");
    let numbers: Vec<(&str, &str)> = task
        .trial_numbers
        .iter()
        .map(|n| (n.tracking_number.as_str(), n.expect.as_str()))
        .collect();
    assert_eq!(numbers[0], ("DUMMY-OK-9", "found"));
    let failed: Vec<&str> = numbers
        .iter()
        .filter(|(_, e)| *e == "failed")
        .map(|(n, _)| *n)
        .collect();
    assert_eq!(
        failed.len(),
        1,
        "at most half of the trial numbers: {numbers:?}"
    );
    assert!(failed[0].starts_with("DUMMY-F"));
    assert!(
        task.samples.iter().any(|s| s.tracking_number == failed[0]),
        "a number of this claim's own samples"
    );
}

/// Three failures with `version`, each a new shipment.
async fn failures_of(pool: &PgPool, key: &str, version: &str, prefix: &str) {
    for n in 1..=3 {
        let job = new_job(pool, key, &format!("{prefix}{n}")).await;
        finish(pool, job, version, "FAILURE", Some("SCHEMA_DRIFT")).await;
    }
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_gets_the_samples_of_its_own_version_only(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    failures_of(&pool, &key, "0.1.0", "DUMMY-V-").await;
    // Two of the shipments failed again with the newer version the task repairs.
    sqlx::query(
        "UPDATE adapter_failure_samples SET adapter_version = '0.2.0'
          WHERE tracking_number IN ('DUMMY-V-2', 'DUMMY-V-3')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE repair_tasks SET adapter_version = '0.2.0'")
        .execute(&pool)
        .await
        .unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    let mut numbers: Vec<&str> = task
        .samples
        .iter()
        .map(|s| s.tracking_number.as_str())
        .collect();
    numbers.sort_unstable();
    assert_eq!(
        numbers,
        ["DUMMY-V-2", "DUMMY-V-3"],
        "an older version's failure may be fixed already"
    );
    assert!(task.samples.iter().all(|s| s.adapter_version == "0.2.0"));
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_whose_version_left_no_sample_gets_the_older_ones_labelled(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    failures_of(&pool, &key, "0.1.0", "DUMMY-OLD-").await;
    sqlx::query("UPDATE repair_tasks SET adapter_version = '0.2.0'")
        .execute(&pool)
        .await
        .unwrap();
    let task = repairs::claim(&pool).await.unwrap().unwrap();
    assert_eq!(task.adapter_version.as_deref(), Some("0.2.0"));
    assert!(!task.samples.is_empty(), "falls back to every version");
    assert!(task.samples.iter().all(|s| s.adapter_version == "0.1.0"));
}
