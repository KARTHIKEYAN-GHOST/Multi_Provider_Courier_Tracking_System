//! RabbitMQ integration: the Engine against a real broker (acceptance criteria 15, 21, 31).
//!
//! Needs the Compose RabbitMQ (`make up-deps`) and `ENGINE_AMQP_URL`. Every test declares the
//! whole topology under its own unique name prefix and deletes it afterwards, so tests never
//! touch the real queues or each other. The test plays the worker's part by hand; the real
//! Python worker arrives in Phase 4.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{app, get, track, user};
use courier_engine::{
    api,
    config::Config,
    db,
    messaging::{
        broker::{self, BrokerHealth, BrokerPublisher, BrokerSettings},
        relay::relay_once,
        topology::Topology,
    },
    services::close_attempt::RetryPolicy,
    state::AppState,
};
use lapin::{
    BasicProperties, Channel, Connection,
    options::{
        BasicAckOptions, BasicGetOptions, BasicPublishOptions, ExchangeDeleteOptions,
        QueueDeclareOptions, QueueDeleteOptions,
    },
    types::FieldTable,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MIGRATOR: &sqlx::migrate::Migrator = &db::MIGRATOR;

fn amqp_url() -> String {
    std::env::var("ENGINE_AMQP_URL")
        .expect("ENGINE_AMQP_URL must be set (see .env); run `make up-deps`")
}

/// A private copy of the topology on the real broker.
struct Broker {
    connection: Connection,
    channel: Channel,
    topology: Topology,
    /// Set by `delete`. A test that fails before it ends still deletes its topology, in `Drop`
    /// (audit 2026-12-04 #65: hundreds of test queues were left on the shared broker).
    deleted: bool,
}

impl Drop for Broker {
    fn drop(&mut self) {
        if self.deleted {
            return;
        }
        let queues: Vec<String> = self
            .topology
            .queues
            .iter()
            .map(|q| self.name(&q.name))
            .collect();
        let exchanges: Vec<String> = self
            .topology
            .exchanges
            .iter()
            .map(|e| self.name(&e.name))
            .collect();
        // The test's own runtime may be ending (a panic): clean up on a thread of our own.
        let cleanup = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                let Ok(connection) = broker::connect(&amqp_url()).await else {
                    return;
                };
                let Ok(channel) = connection.create_channel().await else {
                    return;
                };
                for queue in queues {
                    let _ = channel
                        .queue_delete(queue.into(), QueueDeleteOptions::default())
                        .await;
                }
                for exchange in exchanges {
                    let _ = channel
                        .exchange_delete(exchange.into(), ExchangeDeleteOptions::default())
                        .await;
                }
                let _ = connection.close(200, "cleaned up".into()).await;
            });
        });
        let _ = cleanup.join();
    }
}

impl Broker {
    async fn start() -> Self {
        let prefix = format!("test-{}.", &Uuid::now_v7().simple().to_string()[20..]);
        let topology = Topology::load().unwrap().with_prefix(&prefix);
        let connection = broker::connect(&amqp_url())
            .await
            .expect("RabbitMQ is reachable");
        let channel = connection.create_channel().await.unwrap();
        broker::declare_topology(&channel, &topology).await.unwrap();
        Broker {
            connection,
            channel,
            topology,
            deleted: false,
        }
    }

    fn settings(&self) -> BrokerSettings {
        BrokerSettings {
            amqp_url: amqp_url(),
            topology: self.topology.clone(),
            policy: RetryPolicy::default(),
            event_prefetch: 10,
            outbox_batch: 50,
            outbox_poll: Duration::from_millis(50),
            parked_check: Duration::from_millis(200),
        }
    }

    fn name(&self, logical: &str) -> String {
        self.topology.physical(logical)
    }

    /// Takes one message from a queue, waiting up to ten seconds for it.
    async fn take(&self, queue: &str) -> Option<lapin::message::Delivery> {
        self.take_within(queue, Duration::from_secs(10)).await
    }

    async fn take_within(&self, queue: &str, wait: Duration) -> Option<lapin::message::Delivery> {
        for _ in 0..(wait.as_millis() / 100) {
            let got = self
                .channel
                .basic_get(self.name(queue).into(), BasicGetOptions::default())
                .await
                .unwrap();
            if let Some(message) = got {
                return Some(message.delivery);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    async fn depth(&self, queue: &str) -> u32 {
        self.channel
            .queue_declare(
                self.name(queue).into(),
                QueueDeclareOptions {
                    passive: true,
                    ..Default::default()
                },
                FieldTable::default(),
            )
            .await
            .unwrap()
            .message_count()
    }

    /// Publishes as a worker would: to the events exchange, naming its account (here the
    /// Engine's own, which these tests connect with) as RabbitMQ-checked `user_id`.
    async fn publish_event(&self, routing_key: &str, body: &[u8]) {
        let user = amqp_url()
            .parse::<lapin::uri::AMQPUri>()
            .unwrap()
            .authority
            .userinfo
            .username;
        self.publish_event_as(routing_key, body, Some(&user)).await;
    }

    async fn publish_event_as(&self, routing_key: &str, body: &[u8], user: Option<&str>) {
        let mut properties = BasicProperties::default().with_delivery_mode(2);
        if let Some(user) = user {
            properties = properties.with_user_id(user.into());
        }
        self.channel
            .basic_publish(
                self.name("courier.events").into(),
                routing_key.into(),
                BasicPublishOptions::default(),
                body,
                properties,
            )
            .await
            .unwrap()
            .await
            .unwrap();
    }

    async fn delete(mut self) {
        self.deleted = true;
        for queue in &self.topology.queues {
            let _ = self
                .channel
                .queue_delete(self.name(&queue.name).into(), QueueDeleteOptions::default())
                .await;
        }
        for exchange in &self.topology.exchanges {
            let _ = self
                .channel
                .exchange_delete(
                    self.name(&exchange.name).into(),
                    ExchangeDeleteOptions::default(),
                )
                .await;
        }
        let _ = self.connection.close(200, "done".into()).await;
    }
}

/// The Engine's broker session running in the background.
struct Session {
    shutdown: CancellationToken,
    health: BrokerHealth,
    task: tokio::task::JoinHandle<()>,
}

impl Session {
    async fn start(settings: BrokerSettings, pool: &PgPool) -> Self {
        let shutdown = CancellationToken::new();
        let health = BrokerHealth::default();
        let task = tokio::spawn(broker::run(
            settings,
            pool.clone(),
            health.clone(),
            shutdown.clone(),
        ));
        let session = Session {
            shutdown,
            health,
            task,
        };
        for _ in 0..100 {
            if session.health.is_connected() {
                return session;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the broker session did not come up");
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("the session stops promptly")
            .unwrap();
    }
}

async fn new_job(pool: &PgPool, tracking_number: &str) -> Uuid {
    let (_, key) = user(pool, &format!("{}@example.com", Uuid::now_v7().simple())).await;
    let reply = track(&app(pool), &key, tracking_number).await;
    Uuid::parse_str(reply.body["latest_job"]["id"].as_str().unwrap()).unwrap()
}

/// Polls until the query returns the expected text, for up to fifteen seconds.
async fn eventually(pool: &PgPool, sql: &'static str, expected: &str) {
    let mut last = String::new();
    for _ in 0..150 {
        last = sqlx::query_scalar::<_, Option<String>>(sql)
            .fetch_one(pool)
            .await
            .unwrap()
            .unwrap_or_default();
        if last == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("expected {expected:?} from `{sql}`, last saw {last:?}");
}

fn worker_message(message_type: &str, job: &Value, extra: Value) -> Vec<u8> {
    let mut payload = json!({
        "job_id": job["payload"]["job_id"], "attempt": job["payload"]["attempt"],
        "execution_id": Uuid::now_v7(), "delivery_count": 0, "worker_id": "test-worker",
        "adapter_key": "dummy", "adapter_version": "0.1.0", "started_at": "2026-11-24T10:00:00.100Z",
    });
    for (key, value) in extra.as_object().unwrap() {
        payload[key] = value.clone();
    }
    json!({
        "message_id": Uuid::now_v7(), "type": message_type, "schema_version": "1.0",
        "occurred_at": "2026-11-24T10:00:00Z", "correlation_id": job["correlation_id"],
        "causation_id": job["message_id"], "producer": "test-worker@0.1.0", "payload": payload,
    })
    .to_string()
    .into_bytes()
}

fn success_extra() -> Value {
    json!({
        "finished_at": "2026-11-24T10:00:00.300Z", "outcome": "SUCCESS",
        "raw_response": { "content_type": "application/json", "body": {} },
        "events": [{ "raw_status": "PKG_DELIVERED", "occurred_at": "2026-11-24T09:45:00Z" }],
    })
}

// ----------------------------------------------------------------------------- tests

#[sqlx::test(migrator = "MIGRATOR")]
async fn declaring_the_topology_twice_changes_nothing(_pool: PgPool) {
    let broker = Broker::start().await;
    // Re-declaring with identical arguments succeeds; RabbitMQ would close the channel with
    // PRECONDITION_FAILED if any argument (queue type, delivery limit, DLX) differed.
    broker::declare_topology(&broker.channel, &broker.topology)
        .await
        .unwrap();
    for queue in [
        "adapter.dummy.jobs",
        "engine.events",
        "adapter.dummy.jobs.dlq",
        "engine.events.dlq",
    ] {
        assert_eq!(broker.depth(queue).await, 0, "{queue} exists and is empty");
    }
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn the_relay_delivers_the_job_message_to_the_adapter_queue_with_its_properties(pool: PgPool) {
    let broker = Broker::start().await;
    let job_id = new_job(&pool, "DUMMY-OK-1").await;
    let publisher = BrokerPublisher::new(
        broker.connection.create_channel().await.unwrap(),
        broker.topology.clone(),
    )
    .await
    .unwrap();

    let stats = relay_once(&pool, &publisher, 50).await.unwrap();
    assert_eq!((stats.sent, stats.failed), (1, 0));

    let delivery = broker
        .take("adapter.dummy.jobs")
        .await
        .expect("the message is in the worker's queue");
    let body: Value = serde_json::from_slice(&delivery.data).unwrap();
    let stored: Value = sqlx::query_scalar("SELECT payload FROM outbox_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(body, stored, "the wire message is the outbox envelope");
    assert_eq!(body["payload"]["job_id"], json!(job_id));

    let p = &delivery.properties;
    assert_eq!(
        p.message_id().as_ref().unwrap().as_str(),
        body["message_id"].as_str().unwrap()
    );
    assert_eq!(
        p.correlation_id().as_ref().unwrap().as_str(),
        body["correlation_id"].as_str().unwrap()
    );
    assert_eq!(p.kind().as_ref().unwrap().as_str(), "job.track");
    assert_eq!(
        p.content_type().as_ref().unwrap().as_str(),
        "application/json"
    );
    assert_eq!(*p.delivery_mode(), Some(2), "persistent");
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    eventually(&pool, "SELECT status::text FROM outbox_messages", "sent").await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_unroutable_message_is_not_marked_sent(pool: PgPool) {
    let broker = Broker::start().await;
    new_job(&pool, "DUMMY-OK-1").await;
    sqlx::query("UPDATE outbox_messages SET routing_key = 'job.track.v1.no_such_adapter'")
        .execute(&pool)
        .await
        .unwrap();
    let publisher = BrokerPublisher::new(
        broker.connection.create_channel().await.unwrap(),
        broker.topology.clone(),
    )
    .await
    .unwrap();

    let stats = relay_once(&pool, &publisher, 50).await.unwrap();
    assert_eq!((stats.sent, stats.failed), (0, 1));
    eventually(
        &pool,
        "SELECT status::text || ':' || (last_error LIKE 'unroutable%')::text FROM outbox_messages",
        "pending:true",
    )
    .await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_travels_to_the_worker_queue_and_its_result_completes_it(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    new_job(&pool, "DUMMY-OK-1").await;

    // The worker's side, by hand.
    let delivery = broker
        .take("adapter.dummy.jobs")
        .await
        .expect("job.track reaches the worker queue");
    let job: Value = serde_json::from_slice(&delivery.data).unwrap();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    let started = worker_message("job.started", &job, json!({}));
    broker.publish_event("job.started.v1", &started).await;
    eventually(
        &pool,
        "SELECT status::text FROM tracking_jobs",
        "PROCESSING",
    )
    .await;

    let mut result: Value =
        serde_json::from_slice(&worker_message("job.result", &job, success_extra())).unwrap();
    result["payload"]["execution_id"] =
        serde_json::from_slice::<Value>(&started).unwrap()["payload"]["execution_id"].clone();
    let result = result.to_string().into_bytes();
    broker.publish_event("job.result.v1", &result).await;
    // The same result again: at-least-once delivery must not change the outcome.
    broker.publish_event("job.result.v1", &result).await;

    eventually(&pool, "SELECT status::text FROM tracking_jobs", "COMPLETED").await;
    eventually(
        &pool,
        "SELECT current_status::text FROM shipments",
        "DELIVERED",
    )
    .await;
    eventually(
        &pool,
        "SELECT count(*)::text FROM processed_messages WHERE consumer = 'engine.events'",
        "2",
    )
    .await;
    assert_eq!(
        broker.depth("engine.events").await,
        0,
        "every event was acknowledged"
    );
    let counts: String = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM adapter_execution_logs) || '/' || (SELECT count(*) FROM tracking_events)
             || '/' || (SELECT count(*) FROM raw_tracking_responses)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, "1/1/1");

    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn invalid_events_are_parked_in_the_events_dlq_and_do_not_block_later_ones(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    new_job(&pool, "DUMMY-OK-1").await;
    let delivery = broker.take("adapter.dummy.jobs").await.unwrap();
    let job: Value = serde_json::from_slice(&delivery.data).unwrap();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    let valid = worker_message("job.result", &job, success_extra());
    let text = String::from_utf8(valid.clone()).unwrap();
    broker
        .publish_event(
            "job.result.v1",
            text.replace("\"outcome\":\"SUCCESS\"", "\"outcome\":\"MAYBE\"")
                .as_bytes(),
        )
        .await;
    broker
        .publish_event(
            "job.result.v1",
            text.replace("\"schema_version\":\"1.0\"", "\"schema_version\":\"2.0\"")
                .as_bytes(),
        )
        .await;
    // S3: a valid event that names no account is parked too, and leaves the job open.
    broker.publish_event_as("job.result.v1", &valid, None).await;
    broker.publish_event("job.result.v1", &valid).await;

    eventually(&pool, "SELECT status::text FROM tracking_jobs", "COMPLETED").await;
    // Item 5: the three parked events are counted for /readyz (and logged as a warning).
    let mut counted = 0;
    for _ in 0..100 {
        counted = session.health.parked_events();
        if counted == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(counted, 3, "parked events are counted");
    let first = broker
        .take("engine.events.dlq")
        .await
        .expect("first invalid event is parked");
    let second = broker
        .take("engine.events.dlq")
        .await
        .expect("second invalid event is parked");
    let parked: Vec<String> = [&first, &second]
        .iter()
        .map(|d| String::from_utf8_lossy(&d.data).into_owned())
        .collect();
    assert!(parked.iter().any(|m| m.contains("MAYBE")));
    assert!(
        parked
            .iter()
            .any(|m| m.contains("\"schema_version\":\"2.0\""))
    );
    let unsigned = broker
        .take("engine.events.dlq")
        .await
        .expect("the event without an account is parked");
    assert_eq!(unsigned.data, valid, "parked unchanged");
    first.ack(BasicAckOptions::default()).await.unwrap();
    second.ack(BasicAckOptions::default()).await.unwrap();
    unsigned.ack(BasicAckOptions::default()).await.unwrap();
    assert_eq!(broker.depth("engine.events").await, 0);
    for _ in 0..100 {
        if session.health.parked_events() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        session.health.parked_events(),
        0,
        "and the count follows the queue"
    );

    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_job_message_that_exceeds_the_delivery_limit_is_dead_lettered_and_retried(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    new_job(&pool, "DUMMY-CRASH-1").await;

    // A worker that dies on every delivery: it receives the message and its channel closes
    // without an acknowledgement. RabbitMQ returns the message to the queue and counts the
    // failed delivery (x-delivery-limit: 3 → the fourth failure dead-letters it).
    // An explicit nack-with-requeue would NOT be counted by RabbitMQ 4 quorum queues.
    let mut deliveries = 0;
    loop {
        let worker = broker.connection.create_channel().await.unwrap();
        let mut received = None;
        for _ in 0..30 {
            received = worker
                .basic_get(
                    broker.name("adapter.dummy.jobs").into(),
                    BasicGetOptions::default(),
                )
                .await
                .unwrap();
            if received.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if received.is_none() {
            break;
        }
        deliveries += 1;
        worker.close(200, "worker crashed".into()).await.unwrap();
        assert!(deliveries <= 10, "the delivery limit must stop the loop");
    }
    assert_eq!(deliveries, 4, "first delivery plus three redeliveries");

    eventually(&pool, "SELECT status::text || '/' || dead_letter_count || '/' || last_error_class::text FROM tracking_jobs", "RETRYING/1/DELIVERY_LIMIT_EXCEEDED").await;
    eventually(
        &pool,
        "SELECT source_queue || '/' || reason || '/' || applied::text || '/' || attempt || '/' || (headers ? 'x-death')::text FROM dead_letters",
        "adapter.dummy.jobs/delivery_limit/true/1/true",
    )
    .await;
    assert_eq!(
        broker.depth("adapter.dummy.jobs.dlq").await,
        0,
        "the DLQ is emptied; the database holds the record"
    );

    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn readiness_follows_the_broker_session(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    let (_, key) = user(&pool, "a@example.com").await;
    let app = api::router(
        AppState::new(pool.clone(), Config::for_tests()).with_broker(session.health.clone()),
    );

    let ready = get(&app, "/readyz", &key).await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(
        ready.body["checks"],
        json!({ "database": "ok", "broker": "ok" })
    );

    session.stop().await;
    let not_ready = get(&app, "/readyz", &key).await;
    assert_eq!(not_ready.status, StatusCode::SERVICE_UNAVAILABLE);
    // Liveness is unaffected, and the API still accepts work while the broker is away.
    assert_eq!(get(&app, "/healthz", &key).await.status, StatusCode::OK);
    assert_eq!(
        track(&app, &key, "DUMMY-OK-1").await.status,
        StatusCode::CREATED
    );
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn messages_wait_in_the_outbox_while_the_broker_is_unreachable_and_flow_when_it_returns(
    pool: PgPool,
) {
    new_job(&pool, "DUMMY-OK-1").await;
    new_job(&pool, "DUMMY-OK-2").await;

    // Nothing listens on this port.
    let broker = Broker::start().await;
    let mut unreachable = broker.settings();
    unreachable.amqp_url = "amqp://engine:wrong@127.0.0.1:1/courier".to_string();
    let shutdown = CancellationToken::new();
    let health = BrokerHealth::default();
    let task = tokio::spawn(broker::run(
        unreachable,
        pool.clone(),
        health.clone(),
        shutdown.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!health.is_connected());
    eventually(
        &pool,
        "SELECT count(*)::text FROM outbox_messages WHERE status = 'pending'",
        "2",
    )
    .await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();

    // The broker "returns".
    let session = Session::start(broker.settings(), &pool).await;
    eventually(
        &pool,
        "SELECT count(*)::text FROM outbox_messages WHERE status = 'sent'",
        "2",
    )
    .await;
    assert!(broker.take("adapter.dummy.jobs").await.is_some());
    assert!(broker.take("adapter.dummy.jobs").await.is_some());
    session.stop().await;
    broker.delete().await;
}

// ----------------------------------------------------------------------------- bug fixes 4c2a

/// A pool for the Engine's session whose statements give up on a lock after 100 ms: a table
/// the test locks then looks to the Engine like a database that is briefly unreachable.
async fn impatient_pool(pool: &PgPool) -> PgPool {
    use sqlx::Executor;
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection.execute("SET lock_timeout = '100ms'").await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_waits_while_the_database_is_unreachable_and_is_not_lost(pool: PgPool) {
    let broker = Broker::start().await;
    let engine_pool = impatient_pool(&pool).await;
    let session = Session::start(broker.settings(), &engine_pool).await;
    new_job(&pool, "DUMMY-OK-WAIT").await;
    let delivery = broker.take("adapter.dummy.jobs").await.unwrap();
    let job: Value = serde_json::from_slice(&delivery.data).unwrap();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    // The inbox table is locked for eight seconds (longer than five tries a second apart):
    // every try fails like a database outage.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE processed_messages IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let result = worker_message("job.result", &job, success_extra());
    broker.publish_event("job.result.v1", &result).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(broker.depth("engine.events.dlq").await, 0, "not parked");
    lock.rollback().await.unwrap();

    eventually(&pool, "SELECT status::text FROM tracking_jobs", "COMPLETED").await;
    assert_eq!(broker.depth("engine.events.dlq").await, 0);
    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_result_waits_while_the_engine_has_no_database_connection_and_is_not_lost(pool: PgPool) {
    // The Engine's pool has one connection, which the test holds: every try fails with
    // PoolTimedOut, as when the database cannot be reached at all.
    let broker = Broker::start().await;
    let engine_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(200))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let session = Session::start(broker.settings(), &engine_pool).await;
    new_job(&pool, "DUMMY-OK-NOPOOL").await;
    let delivery = broker.take("adapter.dummy.jobs").await.unwrap();
    let job: Value = serde_json::from_slice(&delivery.data).unwrap();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    let held = engine_pool.acquire().await.unwrap();
    let result = worker_message("job.result", &job, success_extra());
    broker.publish_event("job.result.v1", &result).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(broker.depth("engine.events.dlq").await, 0, "not parked");
    drop(held);

    eventually(&pool, "SELECT status::text FROM tracking_jobs", "COMPLETED").await;
    assert_eq!(broker.depth("engine.events.dlq").await, 0);
    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn an_event_that_always_fails_is_parked_after_a_few_tries(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    new_job(&pool, "DUMMY-OK-POISON").await;
    let delivery = broker.take("adapter.dummy.jobs").await.unwrap();
    let job: Value = serde_json::from_slice(&delivery.data).unwrap();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    // Handling fails every time, for a reason that is not the database being away.
    sqlx::query(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse BEFORE INSERT ON processed_messages FOR EACH ROW EXECUTE FUNCTION refuse()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let result = worker_message("job.result", &job, success_extra());
    broker.publish_event("job.result.v1", &result).await;
    let mut parked = 0;
    for _ in 0..150 {
        parked = broker.depth("engine.events.dlq").await;
        if parked == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(parked, 1, "parked, not tried for ever");
    assert!(session.health.is_connected());
    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_dead_letter_that_cannot_be_recorded_is_dropped_after_a_few_tries(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    new_job(&pool, "DUMMY-OK-DLQ").await;
    let delivery = broker.take("adapter.dummy.jobs").await.unwrap();
    let body = delivery.data.clone();
    delivery.ack(BasicAckOptions::default()).await.unwrap();

    sqlx::query(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse BEFORE INSERT ON dead_letters FOR EACH ROW EXECUTE FUNCTION refuse()",
    )
    .execute(&pool)
    .await
    .unwrap();
    // As if RabbitMQ had dead-lettered it: through the dead-letter exchange with the queue's
    // dead-letter routing key (the Engine's account may not write to the default exchange).
    broker
        .channel
        .basic_publish(
            broker.name("courier.dlx").into(),
            "adapter.dummy.jobs".into(),
            BasicPublishOptions::default(),
            &body,
            BasicProperties::default().with_delivery_mode(2),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    // Five tries a second apart, then it is dropped: the job DLQs have no delivery limit.
    tokio::time::sleep(Duration::from_secs(8)).await;
    sqlx::query("DROP TRIGGER refuse ON dead_letters")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM dead_letters")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, 0, "no longer tried after it was dropped");
    assert_eq!(broker.depth("adapter.dummy.jobs.dlq").await, 0);
    assert!(session.health.is_connected());
    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn a_message_the_broker_refuses_does_not_stop_the_messages_behind_it(pool: PgPool) {
    let broker = Broker::start().await;
    let session = Session::start(broker.settings(), &pool).await;
    // A message for an exchange that does not exist: RabbitMQ closes the publishing channel.
    sqlx::query(
        "INSERT INTO outbox_messages (message_id, message_type, exchange, routing_key, payload)
         VALUES ($1, 'job.track', 'courier.nosuch', 'job.track.v1.dummy',
                 jsonb_build_object('message_id', $1::text, 'type', 'job.track'))",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    new_job(&pool, "DUMMY-OK-BEHIND").await;
    assert!(
        broker.take("adapter.dummy.jobs").await.is_some(),
        "the next message is still published"
    );
    eventually(
        &pool,
        "SELECT (last_error LIKE 'unroutable: the broker refused it%')::text FROM outbox_messages WHERE exchange = 'courier.nosuch'",
        "true",
    )
    .await;
    session.stop().await;
    broker.delete().await;
}

#[sqlx::test(migrator = "MIGRATOR")]
async fn only_errors_from_the_message_itself_are_permanent(pool: PgPool) {
    async fn error_of(pool: &PgPool, sql: &'static str) -> sqlx::Error {
        sqlx::query(sql).execute(pool).await.unwrap_err()
    }
    // From the message's data: tried a few times, then given up.
    for sql in [
        "SELECT 1/0",
        "INSERT INTO organizations (id, name) VALUES (NULL, 'x')",
        "DO $$ BEGIN RAISE EXCEPTION 'x'; END $$",
    ] {
        assert!(!broker::is_transient(&error_of(&pool, sql).await), "{sql}");
    }
    // A NUL in a value the message carries.
    let nul = sqlx::query("SELECT $1::text")
        .bind("a\0b")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(!broker::is_transient(&nul), "{nul}");
    assert!(!broker::is_transient(&sqlx::Error::RowNotFound));
    // Anything else says nothing about the message and must never lose it: a table or
    // permission missing (an Engine ahead of its migration), a read-only database, no
    // connection.
    assert!(broker::is_transient(
        &error_of(&pool, "SELECT * FROM no_such_table").await
    ));
    let mut read_only = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *read_only)
        .await
        .unwrap();
    let error = sqlx::query("CREATE TABLE t (x int)")
        .execute(&mut *read_only)
        .await
        .unwrap_err();
    assert!(broker::is_transient(&error), "{error}");
    assert!(broker::is_transient(&sqlx::Error::PoolTimedOut));
}
