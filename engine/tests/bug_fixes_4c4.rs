//! Bug fixes 4c4: smaller problems of the API, found by the audit after 4b2.

mod common;

use axum::{Router, http::Method};
use common::{app, call, get, org_admin_of, track, user, user_of};
use courier_engine::{
    api,
    config::Config,
    db,
    services::{
        close_attempt::{ClosedBy, Closure, RetryPolicy, close_attempt},
        credentials::{self, PgSecretStore, SecretFields},
        crypto::MasterKey,
    },
    state::AppState,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn store() -> PgSecretStore {
    PgSecretStore::new(MasterKey::from_hex(&"5a".repeat(32), 1).unwrap())
}

fn app_with_store(pool: &PgPool) -> Router {
    api::router(AppState::new(pool.clone(), Config::for_tests()).with_secrets(store()))
}

fn courier(name: &str) -> Value {
    json!({
        "name": name,
        "tracking_url": "https://track.newcourier.example/status",
        "notes": "Enter the number, press Track; a table of scans appears.",
    })
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

async fn codes(app: &Router, key: &str) -> Vec<String> {
    let reply = get(app, "/v1/providers", key).await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    reply.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["code"].as_str().unwrap().to_string())
        .collect()
}

async fn put_login(app: &Router, key: &str, code: &str) -> common::Reply {
    call(
        app,
        Method::PUT,
        &format!("/v1/providers/{code}/login"),
        Some(key),
        Some(json!({ "login": { "api_key": "k-123" } })),
    )
    .await
}

async fn delete_login(app: &Router, key: &str, code: &str) -> common::Reply {
    call(
        app,
        Method::DELETE,
        &format!("/v1/providers/{code}/login"),
        Some(key),
        None,
    )
    .await
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn two_additions_of_one_courier_at_the_same_moment_get_202_and_409(pool: PgPool) {
    // L1: the second passed the check before the first was committed, and the unique code
    // answered 500.
    let (_, acme) = org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let app = app_with_store(&pool);
    let mut first = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms, status)
         VALUES (gen_random_uuid(), 'racecourier', 'Race Courier', 'api', 20000, 900000, 30000,
                 3, 5000, 300000, 'building')",
    )
    .execute(&mut *first)
    .await
    .unwrap();
    let second = {
        let app = app.clone();
        tokio::spawn(async move {
            call(
                &app,
                Method::POST,
                "/v1/providers",
                Some(&acme),
                Some(courier("Race Courier")),
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    first.commit().await.unwrap();
    let reply = second.await.unwrap();
    assert_eq!(reply.status, 409, "{:?}", reply.body);
    assert_eq!(reply.body["error"]["code"], "provider_exists");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_added_is_202_even_when_its_build_cannot_be_asked_for_yet(pool: PgPool) {
    // L7: the courier was added, then asking for its build failed and the answer was 500;
    // the caller tried again and got 409.
    let (_, acme) = org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    exec(
        &pool,
        "CREATE FUNCTION no_tasks() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'the build cannot be asked for now'; END $$;
         CREATE TRIGGER no_tasks BEFORE INSERT ON repair_tasks
             FOR EACH ROW EXECUTE FUNCTION no_tasks();",
    )
    .await;
    let app = app_with_store(&pool);
    let reply = call(
        &app,
        Method::POST,
        "/v1/providers",
        Some(&acme),
        Some(courier("Late Courier")),
    )
    .await;
    assert_eq!(reply.status, 202, "{:?}", reply.body);
    let status: String =
        sqlx::query_scalar("SELECT status FROM providers WHERE code = 'latecourier'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "building");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_courier_another_organization_is_building_or_one_switched_off_is_unknown(pool: PgPool) {
    // L6 and L8.
    let (_, acme) = org_admin_of(&pool, "a@acme.example.com", "Acme").await;
    let (_, acme_user) = user_of(&pool, "u@acme.example.com", "Acme").await;
    let (_, globex) = org_admin_of(&pool, "g@globex.example.com", "Globex").await;
    let (_, admin) = common::admin(&pool, "admin@example.com").await;
    let app = app_with_store(&pool);
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/v1/providers",
            Some(&acme),
            Some(courier("Acme Courier"))
        )
        .await
        .status,
        202
    );

    // Being built: Acme sees it; Globex does not, anywhere.
    assert!(
        codes(&app, &acme_user)
            .await
            .contains(&"acmecourier".to_string())
    );
    assert!(
        !codes(&app, &globex)
            .await
            .contains(&"acmecourier".to_string())
    );
    let tracked = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&globex),
        Some(json!({ "provider_code": "acmecourier", "tracking_number": "AC123456" })),
    )
    .await;
    assert_eq!(tracked.status, 404, "{:?}", tracked.body);
    assert_eq!(tracked.body["error"]["message"], "provider not found");
    assert_eq!(put_login(&app, &globex, "acmecourier").await.status, 404);
    let reply = delete_login(&app, &globex, "acmecourier").await;
    assert_eq!(reply.body["error"]["message"], "provider not found");
    assert_eq!(
        put_login(&app, &globex, "nosuchcourier").await.body,
        reply.body
    );
    // Acme's users wait for it, as before.
    let tracked = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&acme_user),
        Some(json!({ "provider_code": "acmecourier", "tracking_number": "AC123456" })),
    )
    .await;
    assert_eq!(tracked.status, 201, "{:?}", tracked.body);
    // A platform admin sees and uses every courier switched on.
    assert!(
        codes(&app, &admin)
            .await
            .contains(&"acmecourier".to_string())
    );
    let tracked = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&admin),
        Some(json!({ "provider_code": "acmecourier", "tracking_number": "AC654321" })),
    )
    .await;
    assert_eq!(tracked.status, 201, "{:?}", tracked.body);
    // Its adapter registered while it is still 'building' (until the background loop marks it
    // live): still Acme's.
    exec(
        &pool,
        "INSERT INTO adapters (id, provider_id, key, method, queue_name)
         SELECT gen_random_uuid(), id, 'acmecourier', 'api', 'adapter.acmecourier.jobs'
           FROM providers WHERE code = 'acmecourier'",
    )
    .await;
    let tracked = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&globex),
        Some(json!({ "provider_code": "acmecourier", "tracking_number": "AC123456" })),
    )
    .await;
    assert_eq!(tracked.status, 404, "{:?}", tracked.body);
    exec(&pool, "DELETE FROM adapters WHERE key = 'acmecourier'").await;
    // A build that failed is Acme's business too.
    exec(
        &pool,
        "UPDATE providers SET status = 'failed' WHERE code = 'acmecourier'",
    )
    .await;
    assert!(
        !codes(&app, &globex)
            .await
            .contains(&"acmecourier".to_string())
    );
    // Live, it is everybody's.
    exec(
        &pool,
        "UPDATE providers SET status = 'live' WHERE code = 'acmecourier'",
    )
    .await;
    assert!(
        codes(&app, &globex)
            .await
            .contains(&"acmecourier".to_string())
    );
    assert_eq!(put_login(&app, &globex, "acmecourier").await.status, 204);

    // Switched off: unknown to everybody but a platform admin, who may prepare it; a login
    // stored before can still be taken back.
    exec(
        &pool,
        "UPDATE providers SET enabled = false WHERE code = 'acmecourier'",
    )
    .await;
    assert!(
        !codes(&app, &acme_user)
            .await
            .contains(&"acmecourier".to_string())
    );
    assert_eq!(put_login(&app, &acme, "acmecourier").await.status, 404);
    // A plain member may store no login at all (audit M4).
    assert_eq!(put_login(&app, &acme_user, "acmecourier").await.status, 403);
    assert_eq!(delete_login(&app, &globex, "acmecourier").await.status, 204);
    let again = delete_login(&app, &globex, "acmecourier").await;
    assert_eq!(again.body["error"]["message"], "provider not found");
    assert_eq!(put_login(&app, &admin, "acmecourier").await.status, 204);
    let reply = delete_login(&app, &acme, "acmecourier").await;
    assert_eq!(reply.body["error"]["message"], "provider not found");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_lists_come_a_page_at_a_time(pool: PgPool) {
    // L2: events, jobs, providers and challenges came whole.
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    let reply = track(&app, &key, "DUMMY-PAGES").await;
    let id = reply.body["id"].as_str().unwrap().to_string();
    exec(
        &pool,
        "INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at, created_at, dedupe_key)
         SELECT gen_random_uuid(), s.id, 'PKG_' || n, 'IN_TRANSIT',
                now() - (10 - n) * interval '1 hour', now(), 'k' || n
           FROM shipments s, generate_series(1, 5) n;
         -- One dated years ahead: it counts as recorded now, so it comes last.
         INSERT INTO tracking_events (id, shipment_id, raw_status, normalized_status, occurred_at, created_at, dedupe_key)
         SELECT gen_random_uuid(), s.id, 'PKG_FUTURE', 'IN_TRANSIT', timestamptz '2099-01-01', now(), 'kf'
           FROM shipments s;
         BEGIN;
         INSERT INTO tracking_jobs (id, shipment_id, adapter_id, trigger, status, attempt, max_attempts,
                                    correlation_id, created_at, completed_at, outcome)
         SELECT gen_random_uuid(), s.id, a.id, 'poll', 'COMPLETED', 1, 3, gen_random_uuid(),
                now() - n * interval '1 minute', now(), 'SUCCESS'
           FROM shipments s, adapters a, generate_series(1, 4) n WHERE a.key = 'dummy';
         INSERT INTO job_attempts (id, job_id, attempt, dispatched_at, closed_at, outcome, closed_by,
                                   accepted_execution_id)
         SELECT gen_random_uuid(), j.id, 1, j.created_at, now(), 'SUCCESS', 'result', gen_random_uuid()
           FROM tracking_jobs j WHERE j.status = 'COMPLETED';
         COMMIT;",
    )
    .await;

    async fn walk(app: &Router, key: &str, path: &str, field: &str) -> Vec<String> {
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let url = match &cursor {
                Some(c) => format!("{path}?limit=2&cursor={c}"),
                None => format!("{path}?limit=2"),
            };
            let reply = get(app, &url, key).await;
            assert_eq!(reply.status, 200, "{url} {:?}", reply.body);
            let items = reply.body["items"].as_array().unwrap();
            assert!(items.len() <= 2);
            seen.extend(items.iter().map(|i| i[field].as_str().unwrap().to_string()));
            match reply.body["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => return seen,
            }
        }
    }
    let events = walk(
        &app,
        &key,
        &format!("/v1/tracking-requests/{id}/events"),
        "raw_status",
    )
    .await;
    assert_eq!(
        events,
        ["PKG_1", "PKG_2", "PKG_3", "PKG_4", "PKG_5", "PKG_FUTURE"]
    );
    let whole = get(&app, &format!("/v1/tracking-requests/{id}/events"), &key).await;
    assert_eq!(whole.body["items"].as_array().unwrap().len(), 6);
    assert_eq!(whole.body["next_cursor"], Value::Null);

    let jobs = walk(
        &app,
        &key,
        &format!("/v1/tracking-requests/{id}/jobs"),
        "id",
    )
    .await;
    let all: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM tracking_jobs ORDER BY created_at DESC, id DESC")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(jobs, all, "newest first, each once");
    assert_eq!(jobs.len(), 5);

    exec(
        &pool,
        "INSERT INTO providers (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms,
                                result_grace_ms, max_attempts, retry_base_ms, retry_max_ms, status)
         SELECT gen_random_uuid(), 'courier' || n, 'Courier ' || n, 'api', 20000, 900000, 30000,
                3, 5000, 300000, 'live'
           FROM generate_series(1, 4) n;",
    )
    .await;
    let providers = walk(&app, &key, "/v1/providers", "code").await;
    let mut sorted = providers.clone();
    sorted.sort();
    assert_eq!(providers, sorted);
    assert!(providers.len() >= 5);
    assert_eq!(
        providers
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        providers.len()
    );

    for bad in ["limit=0", "limit=201", "limit=x", "cursor=nope"] {
        let reply = get(
            &app,
            &format!("/v1/tracking-requests/{id}/jobs?{bad}"),
            &key,
        )
        .await;
        assert_eq!(reply.status, 422, "{bad}");
        let reply = get(
            &app,
            &format!("/v1/tracking-requests/{id}/events?{bad}"),
            &key,
        )
        .await;
        assert_eq!(reply.status, 422, "{bad}");
    }
    let reply = get(&app, "/v1/providers?limit=500", &key).await;
    assert_eq!(reply.status, 422);
}

#[sqlx::test(migrator = "db::MIGRATOR", fixtures("keyed_courier"))]
async fn a_user_who_leaves_an_organization_stops_following_its_own_shipments(pool: PgPool) {
    // L9.
    let (_, key) = user_of(&pool, "u@acme.example.com", "Acme").await;
    let acme: Uuid = sqlx::query_scalar("SELECT id FROM organizations WHERE name = 'Acme'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let login: SecretFields = serde_json::from_value(json!({ "api_key": "acme-key" })).unwrap();
    credentials::set_credential_for(
        &pool,
        &store(),
        "keyed",
        "login",
        &login,
        Some(acme),
        credentials::Actor {
            kind: "user",
            user_id: None,
        },
    )
    .await
    .unwrap();
    let app = app(&pool);
    let own = call(
        &app,
        Method::POST,
        "/v1/tracking-requests",
        Some(&key),
        Some(json!({ "provider_code": "keyed", "tracking_number": "KEYED-ACME-1" })),
    )
    .await;
    assert_eq!(own.status, 201, "{:?}", own.body);
    let shared = track(&app, &key, "DUMMY-SHARED-1").await;
    assert_eq!(shared.status, 201);
    let scopes: Vec<String> =
        sqlx::query_scalar("SELECT access_scope FROM shipments ORDER BY tracking_number")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(scopes, ["public".to_string(), format!("org:{acme}")]);

    // Moved within Acme (made its admin): nothing changes.
    assert!(
        db::api_keys::set_membership(
            &pool,
            "u@acme.example.com",
            db::api_keys::Membership::OrganizationAdmin(acme)
        )
        .await
        .unwrap()
    );
    let path = |reply: &common::Reply| {
        format!(
            "/v1/tracking-requests/{}",
            reply.body["id"].as_str().unwrap()
        )
    };
    assert_eq!(get(&app, &path(&own), &key).await.status, 200);

    // Moved to Globex: Acme's own shipment is gone, the shared one stays.
    let globex = common::organization(&pool, "Globex").await;
    assert!(
        db::api_keys::set_membership(
            &pool,
            "U@ACME.example.com",
            db::api_keys::Membership::Organization(globex)
        )
        .await
        .unwrap()
    );
    assert_eq!(get(&app, &path(&own), &key).await.status, 404);
    assert_eq!(get(&app, &path(&shared), &key).await.status, 200);
    assert!(
        !db::api_keys::set_membership(&pool, "nobody@example.com", db::api_keys::Membership::Admin)
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_retry_waits_at_most_the_couriers_maximum(pool: PgPool) {
    // L16: the ±20 % jitter was applied after the cap, so a retry could wait 20 % longer.
    let (_, key) = user(&pool, "a@example.com").await;
    let app = app(&pool);
    exec(
        &pool,
        "UPDATE providers SET retry_base_ms = 1000000, retry_max_ms = 1000000, max_attempts = 5",
    )
    .await;
    let mut longest = 0.0_f64;
    let mut shortest = f64::MAX;
    let mut at_the_cap = 0;
    for i in 0..30 {
        let reply = track(&app, &key, &format!("DUMMY-JIT-{i}")).await;
        let job = Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let closure = Closure::Failed {
            class: courier_engine::domain::ErrorClass::Http5xx,
            message: "down",
            retryable: true,
            retry_after_ms: None,
            closed_by: ClosedBy::Engine,
            execution_id: None,
        };
        close_attempt(&mut conn, job, 1, &closure, RetryPolicy::default())
            .await
            .unwrap()
            .unwrap();
        let wait: f64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM next_attempt_at - now())::float8 FROM tracking_jobs WHERE id = $1",
        )
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
        longest = longest.max(wait);
        shortest = shortest.min(wait);
        if wait > 999.0 {
            at_the_cap += 1;
        }
    }
    assert!(longest <= 1001.0, "{longest}");
    assert!(longest > 900.0, "{longest}");
    // At the cap they are still spread (80-100 % of it), not bunched at the maximum.
    assert!(shortest < 980.0, "{shortest}");
    assert!(shortest >= 799.0, "{shortest}");
    // Capped after the jitter, half of them waited exactly the maximum.
    assert!(at_the_cap <= 3, "{at_the_cap} of 30 at the maximum");
}
