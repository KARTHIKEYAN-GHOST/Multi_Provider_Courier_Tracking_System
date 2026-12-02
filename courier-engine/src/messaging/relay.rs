//! Outbox relay: publishes pending `outbox_messages` rows to the broker, at least once.
//!
//! A row is marked `sent` only after the broker has confirmed the message. If the relay
//! stops between the confirm and the mark, the row is still pending and is published again
//! with the same `message_id`; consumers deduplicate on that ID. A message is therefore
//! never lost, and may occasionally be delivered twice.

use std::future::Future;

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// One message to publish.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboxMessage {
    pub message_id: Uuid,
    pub message_type: String,
    pub exchange: String,
    pub routing_key: String,
    /// The complete envelope.
    pub payload: Value,
    pub attempts: i32,
    /// When it became publishable (the claim's order).
    pub available_at: chrono::DateTime<chrono::Utc>,
}

/// Something that can deliver a message to the broker and wait for its confirmation.
/// The real implementation is `broker::BrokerPublisher`; tests substitute their own.
pub trait Publish {
    /// `Ok` only when the broker has taken responsibility for the message.
    fn publish(&self, message: &OutboxMessage) -> impl Future<Output = Result<(), String>> + Send;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RelayStats {
    pub sent: usize,
    pub failed: usize,
}

/// A claimed row is not offered to another relay for this long. A relay that stops while
/// publishing leaves its rows to be published again after it (at least once).
const LEASE_SECONDS: i32 = 60;
/// A message the broker cannot route (no queue is bound for it) is parked after this many
/// tries instead of being retried for ever (bug fixes 2, item 8). `/readyz` counts parked
/// messages; once the cause is fixed an operator sets them back to 'pending'.
pub const PARK_UNROUTABLE_AFTER: i32 = 5;

/// Publishes up to `batch` pending messages.
///
/// The rows are claimed in a short transaction that moves their `available_at` a lease ahead
/// (`FOR UPDATE SKIP LOCKED`, so several relays never claim the same row), and each is marked
/// on its own after its publish: no row lock is held while waiting for the broker. A failed
/// publish gets an exponential back-off (capped at one minute). An unroutable message only
/// affects itself; any other failure means the broker is most likely unreachable, so the
/// batch ends and its remaining rows are released at once.
pub async fn relay_once<P: Publish>(
    pool: &PgPool,
    publisher: &P,
    batch: i64,
) -> Result<RelayStats, sqlx::Error> {
    let claimed = sqlx::query_as::<_, OutboxMessage>(
        "WITH claimed AS (
             SELECT message_id FROM outbox_messages
              WHERE status = 'pending' AND available_at <= clock_timestamp()
              ORDER BY available_at, message_id
              LIMIT $1
              FOR UPDATE SKIP LOCKED)
         UPDATE outbox_messages o SET available_at = clock_timestamp() + $2 * interval '1 second'
           FROM claimed WHERE o.message_id = claimed.message_id
         RETURNING o.message_id, o.message_type, o.exchange, o.routing_key, o.payload, o.attempts,
                   o.available_at",
    )
    .bind(batch)
    .bind(LEASE_SECONDS)
    .fetch_all(pool)
    .await?;
    let mut claimed = claimed;
    // In the order they were waiting (RETURNING does not keep the order of the claim).
    claimed.sort_by_key(|message| (message.available_at, message.message_id));

    let mut stats = RelayStats::default();
    let mut rest = claimed.iter();
    for message in rest.by_ref() {
        match publisher.publish(message).await {
            Ok(()) => {
                sqlx::query(
                    "UPDATE outbox_messages SET status = 'sent', sent_at = clock_timestamp(),
                         attempts = attempts + 1, last_error = NULL
                     WHERE message_id = $1",
                )
                .bind(message.message_id)
                .execute(pool)
                .await?;
                stats.sent += 1;
            }
            Err(error) => {
                let unroutable = error.starts_with("unroutable");
                let park = unroutable && message.attempts + 1 >= PARK_UNROUTABLE_AFTER;
                if park {
                    tracing::error!(message_id = %message.message_id, routing_key = %message.routing_key,
                        attempts = message.attempts + 1, %error,
                        "no queue takes this message; parked (see /readyz parked_outbox)");
                } else {
                    tracing::warn!(message_id = %message.message_id, attempts = message.attempts + 1, %error, "publish failed; will retry");
                }
                sqlx::query(
                    "UPDATE outbox_messages SET attempts = attempts + 1, last_error = $2,
                         status = CASE WHEN $3 THEN 'parked'::outbox_status ELSE status END,
                         available_at = clock_timestamp()
                             + LEAST(60000, 500 * power(2, LEAST(attempts, 10))) * interval '1 millisecond'
                     WHERE message_id = $1",
                )
                .bind(message.message_id)
                .bind(&error)
                .bind(park)
                .execute(pool)
                .await?;
                stats.failed += 1;
                if !unroutable {
                    break;
                }
            }
        }
    }
    // The broker is unreachable: what this relay claimed but did not try waits for no lease.
    let untried: Vec<uuid::Uuid> = rest.map(|message| message.message_id).collect();
    if !untried.is_empty() {
        sqlx::query("UPDATE outbox_messages SET available_at = clock_timestamp() WHERE message_id = ANY($1)")
            .bind(&untried)
            .execute(pool)
            .await?;
    }
    Ok(stats)
}

/// Messages parked because no queue takes them (shown by `/readyz` as `parked_outbox`).
pub async fn parked_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM outbox_messages WHERE status = 'parked'")
        .fetch_one(pool)
        .await
}
