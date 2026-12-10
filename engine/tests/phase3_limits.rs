//! Review_1 part 3b: the AI's tokens are counted and capped per day, for the platform and for
//! each organization; a task held by a cap says so and a person is told.

mod common;

use axum::http::Method;
use common::{call, call_with_claim};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        onboarding,
        repairs::{self, ClaimedTask},
        spend::{self, Limits},
    },
    state::AppState,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;
const REPAIR_TOKEN: &str = "repair-token-0123456789-0123456789-abcdef";

/// An organization's admin adds a courier: its build task is the organization's.
async fn organizations_build(pool: &PgPool) -> Uuid {
    let (_, key) = common::org_admin(pool, "asha@example.com").await;
    let reply = call(
        &common::app(pool),
        Method::POST,
        "/v1/providers",
        Some(&key),
        Some(json!({ "name": "New Courier",
                     "tracking_url": "https://track.newcourier.example/status",
                     "notes": "Enter the number, press Track." })),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    onboarding::open_build_tasks(pool).await.unwrap();
    sqlx::query_scalar("SELECT added_by_organization FROM providers WHERE code = 'newcourier'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A repair task waiting for the AI: the platform's.
async fn platforms_repair(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, adapter_version)
         VALUES ($1, 'repair', 'dummy', '0.1.0')",
    )
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .unwrap();
}

async fn used(pool: &PgPool, organization: Option<Uuid>, tokens: i64, hours_ago: i32) {
    sqlx::query(
        "INSERT INTO ai_usage (id, organization_id, input_tokens, output_tokens, recorded_at)
         VALUES ($1, $2, $3, 0, now() - make_interval(hours => $4))",
    )
    .bind(Uuid::now_v7())
    .bind(organization)
    .bind(tokens)
    .bind(hours_ago)
    .execute(pool)
    .await
    .unwrap();
}

async fn held(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT kind, held_reason FROM repair_tasks WHERE status = 'pending' ORDER BY kind",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn needs_person(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT details->>'reason' FROM alerts WHERE kind = 'needs_person' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn claim(pool: &PgPool, limits: Limits) -> Option<ClaimedTask> {
    repairs::claim_within(pool, limits).await.unwrap()
}

const ORGANIZATION_CAP: Limits = Limits {
    tasks_per_day: 0,
    tokens_per_day: 0,
    tokens_per_organization_per_day: 1000,
};

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_organization_over_its_cap_waits_and_a_person_is_told_once_a_day(pool: PgPool) {
    let organization = organizations_build(&pool).await;
    used(&pool, Some(organization), 1000, 1).await;
    // Another organization's tokens and the platform's do not count for it.
    used(&pool, None, 50_000, 1).await;

    assert!(claim(&pool, ORGANIZATION_CAP).await.is_none());
    assert_eq!(
        held(&pool).await,
        [(
            "new_provider".to_string(),
            Some("organization_tokens".to_string())
        )]
    );
    assert!(claim(&pool, ORGANIZATION_CAP).await.is_none());
    assert_eq!(needs_person(&pool).await, ["organization_tokens_used_up"]);

    // A day later its tokens are free again: handed out with what is left as its budget.
    sqlx::query("UPDATE ai_usage SET recorded_at = now() - interval '25 hours' WHERE organization_id IS NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    used(&pool, Some(organization), 400, 1).await;
    let task = claim(&pool, ORGANIZATION_CAP).await.expect("tokens left");
    assert_eq!(task.kind, "new_provider");
    assert_eq!(task.token_budget, Some(600));
    let reason: Option<String> = sqlx::query_scalar("SELECT held_reason FROM repair_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reason, None);
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_repair_is_the_platforms_and_not_held_by_an_organizations_cap(pool: PgPool) {
    let organization = organizations_build(&pool).await;
    used(&pool, Some(organization), 5000, 1).await;
    platforms_repair(&pool).await;
    let task = claim(&pool, ORGANIZATION_CAP).await.expect("the repair");
    assert_eq!(task.kind, "repair");
    assert_eq!(task.token_budget, None, "no platform cap");
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_platforms_cap_holds_every_ai_task_but_a_site_search(pool: PgPool) {
    organizations_build(&pool).await;
    platforms_repair(&pool).await;
    let limits = Limits {
        tasks_per_day: 0,
        tokens_per_day: 500,
        tokens_per_organization_per_day: 1000,
    };
    used(&pool, None, 200, 2).await;
    // The oldest first (the build), with the smaller of what is left: 300 of the platform's.
    let first = claim(&pool, limits).await.unwrap();
    assert_eq!(
        (first.kind.as_str(), first.token_budget),
        ("new_provider", Some(300))
    );
    used(&pool, None, 300, 1).await;
    assert!(claim(&pool, limits).await.is_none());
    assert_eq!(
        held(&pool).await,
        [("repair".to_string(), Some("platform_tokens".to_string()))]
    );
    assert_eq!(needs_person(&pool).await, ["platform_tokens_used_up"]);

    // A site search uses no model: never held, no budget.
    sqlx::query(
        "INSERT INTO repair_tasks (id, kind, adapter_key, request)
         VALUES ($1, 'discover', 'othercourier', '{}'::jsonb)",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let search = claim(&pool, limits).await.expect("the site search");
    assert_eq!(
        (search.kind.as_str(), search.token_budget),
        ("discover", None)
    );
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn usage_is_taken_only_for_the_running_task_of_the_claim(pool: PgPool) {
    let organization = organizations_build(&pool).await;
    let mut config = Config::for_tests();
    config.engine_repair_token = Some(REPAIR_TOKEN.into());
    let internal = api::internal::router(AppState::new(pool.clone(), config));
    let claimed = call(
        &internal,
        Method::POST,
        "/internal/v1/repairs/claim",
        Some(REPAIR_TOKEN),
        None,
    )
    .await;
    assert_eq!(claimed.status, 200);
    let task = claimed.body["id"].as_str().unwrap().to_string();
    let claim = claimed.body["claim_token"].as_str().unwrap().to_string();
    let path = format!("/internal/v1/repairs/{task}/usage");
    let report = |claim: String, body: serde_json::Value| {
        let internal = internal.clone();
        let path = path.clone();
        async move {
            call_with_claim(
                &internal,
                Method::POST,
                &path,
                Some(REPAIR_TOKEN),
                Some(&claim),
                Some(body),
            )
            .await
            .status
        }
    };
    let ok = json!({ "input_tokens": 1200, "output_tokens": 300 });
    assert_eq!(
        report(Uuid::now_v7().to_string(), ok.clone()).await,
        404,
        "another claim"
    );
    for bad in [
        json!({ "input_tokens": -1, "output_tokens": 0 }),
        json!({ "input_tokens": 0, "output_tokens": 100_000_001 }),
        json!({ "input_tokens": 1, "output_tokens": 1, "cost": 3 }),
    ] {
        assert_eq!(report(claim.clone(), bad.clone()).await, 422, "{bad}");
    }
    assert_eq!(report(claim.clone(), ok.clone()).await, 204);
    let rows: Vec<(Option<Uuid>, i64, i64)> =
        sqlx::query_as("SELECT organization_id, input_tokens, output_tokens FROM ai_usage")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [(Some(organization), 1200, 300)],
        "counted for the adder's organization"
    );

    // Finished: no more usage taken for it.
    sqlx::query(
        "UPDATE repair_tasks SET status = 'failed', finished_at = now(), claim_token = NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(report(claim, ok).await, 404);
    assert!(
        !spend::record_usage(
            &pool,
            Uuid::parse_str(&task).unwrap(),
            Uuid::now_v7(),
            1,
            1,
            spend::UsageDetail::default()
        )
        .await
        .unwrap()
    );
}
