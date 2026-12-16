//! Audit 2026-12-04: the Engine's smaller fixes (L2, L3, L6, L8).

mod common;

use axum::http::{Method, StatusCode};
use common::{admin, app, call, complete_all_jobs, track, user};
use courier_engine::{db, services::polling::poll_due};
use serde_json::json;
use sqlx::PgPool;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

async fn next_poll_set(pool: &PgPool, number: &str) -> bool {
    sqlx::query_scalar("SELECT next_poll_at IS NOT NULL FROM shipments WHERE tracking_number = $1")
        .bind(number)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn jobs(pool: &PgPool, number: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
          WHERE s.tracking_number = $1",
    )
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_held_lookup_for_a_blocked_courier_that_is_never_polled_is_kept(pool: PgPool) {
    // L8. The dummy courier is never polled; a lookup held back by a repair is due now, but
    // the courier needs a login it does not have.
    let (_, key) = user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-H1").await;
    complete_all_jobs(&pool).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET poll_interval_ms = 0, requires_credential = true WHERE code = 'dummy';
         UPDATE shipments SET next_poll_at = now() - interval '1 second';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(
        jobs(&pool, "DUMMY-H1").await,
        1,
        "no lookup without the login"
    );
    assert!(next_poll_set(&pool, "DUMMY-H1").await, "held, not dropped");

    // The courier is available again: the held lookup happens.
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET requires_credential = false WHERE code = 'dummy';
         UPDATE shipments SET next_poll_at = now() - interval '1 second';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(jobs(&pool, "DUMMY-H1").await, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_finished_shipment_of_a_blocked_courier_is_not_held(pool: PgPool) {
    let (_, key) = user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-H2").await;
    complete_all_jobs(&pool).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET poll_interval_ms = 0, requires_credential = true WHERE code = 'dummy';
         UPDATE shipments SET next_poll_at = now() - interval '1 second', current_status = 'DELIVERED';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert!(!next_poll_set(&pool, "DUMMY-H2").await);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn bad_query_strings_and_paths_answer_in_the_apis_own_shape(pool: PgPool) {
    // L2: they were axum's plain-text 400.
    let app = app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let (_, ops) = admin(&pool, "ops@example.com").await;
    for (who, path) in [
        (&key, "/v1/tracking-requests?limit=1&limit=2"),
        (&key, "/v1/tracking-requests?limit=x"),
        (&key, "/v1/interventions?limit=1&limit=2"),
        (&ops, "/v1/providers?limit=1&limit=2"),
    ] {
        let reply = call(&app, Method::GET, path, Some(who), None).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {:?}",
            reply.body
        );
        assert_eq!(reply.body["error"]["code"], "validation_failed", "{path}");
    }
    // The neighbours still work.
    let reply = call(
        &app,
        Method::GET,
        "/v1/tracking-requests?limit=5",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    // An internal route's id that is not a UUID names nothing.
    let reply = call(
        &app,
        Method::POST,
        "/internal/v1/repairs/not-a-uuid/login",
        None,
        None,
    )
    .await;
    assert_ne!(reply.status, StatusCode::BAD_REQUEST, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn unknown_body_fields_are_refused(pool: PgPool) {
    // L3: a misspelt field was silently dropped.
    let app = app(&pool);
    let (_, key) = user(&pool, "a@example.com").await;
    let body = json!({ "provider_code": "dummy", "tracking_number": "DUMMY-1", "refrence": "x" });
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(body),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        reply.body
    );
    let body = json!({ "provider_code": "dummy", "tracking_number": "DUMMY-1", "reference": "x" });
    let reply = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{:?}", reply.body);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn readiness_tells_whether_something_is_parked_not_how_much(pool: PgPool) {
    // L6.
    let reply = call(&app(&pool), Method::GET, "/readyz", None, None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["outbox_parked"], false);
    assert!(reply.body.get("parked_outbox").is_none());
    assert!(reply.body.get("parked_events").is_none());
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unreadable_dead_letter_delivered_twice_is_stored_once(pool: PgPool) {
    // L4.
    use courier_engine::services::{
        close_attempt::RetryPolicy,
        dead_letter::{DeadLetterHandled, handle_dead_letter},
    };
    let policy = RetryPolicy {
        max_dead_letter_retries: 1,
    };
    let headers = json!({});
    let first = handle_dead_letter(
        &pool,
        b"not a job",
        "adapter.dummy.jobs.dlq",
        None,
        &headers,
        policy,
    )
    .await
    .unwrap();
    let again = handle_dead_letter(
        &pool,
        b"not a job",
        "adapter.dummy.jobs.dlq",
        None,
        &headers,
        policy,
    )
    .await
    .unwrap();
    let other = handle_dead_letter(
        &pool,
        b"another",
        "adapter.dummy.jobs.dlq",
        None,
        &headers,
        policy,
    )
    .await
    .unwrap();
    assert_eq!(first, DeadLetterHandled::RecordedOnly);
    assert_eq!(again, DeadLetterHandled::Duplicate);
    assert_eq!(
        other,
        DeadLetterHandled::RecordedOnly,
        "a different body is its own record"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM dead_letters")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn old_dead_letters_are_deleted_with_the_retention(pool: PgPool) {
    use courier_engine::services::retention::{RetentionSettings, run_maintenance};
    sqlx::query(
        "INSERT INTO dead_letters (id, source_queue, applied, created_at) VALUES
            (gen_random_uuid(), 'q', false, now() - interval '31 days'),
            (gen_random_uuid(), 'q', false, now() - interval '29 days')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut settings = RetentionSettings {
        retention_days: 0,
        outbox_retention_days: 0,
        inbox_retention_days: 0,
        telemetry_retention_days: 0,
        file_retention_days: 0,
        batch: 1,
    };
    run_maintenance(&pool, &settings).await.unwrap();
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM dead_letters")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(count().await, 2, "kept when nothing is ever deleted");
    settings.retention_days = 30;
    let report = run_maintenance(&pool, &settings).await.unwrap();
    assert_eq!(report.dead_letters_deleted, 1);
    assert_eq!(count().await, 1);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_held_lookup_for_a_switched_off_courier_is_kept_too(pool: PgPool) {
    // Review of L8: a switched-off courier has no dispatch target at all.
    let (_, key) = user(&pool, "a@example.com").await;
    track(&app(&pool), &key, "DUMMY-H3").await;
    complete_all_jobs(&pool).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET poll_interval_ms = 0, enabled = false WHERE code = 'dummy';
         UPDATE shipments SET next_poll_at = now() - interval '1 second';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(jobs(&pool, "DUMMY-H3").await, 1);
    assert!(next_poll_set(&pool, "DUMMY-H3").await, "held, not dropped");
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "UPDATE providers SET enabled = true WHERE code = 'dummy';
         UPDATE shipments SET next_poll_at = now() - interval '1 second';",
    ))
    .execute(&pool)
    .await
    .unwrap();
    poll_due(&pool, 10).await.unwrap();
    assert_eq!(
        jobs(&pool, "DUMMY-H3").await,
        2,
        "the lookup happens once it is back"
    );
}
