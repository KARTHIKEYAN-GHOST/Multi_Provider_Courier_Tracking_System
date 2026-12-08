//! The per-courier breaker (Phase 9, A17): a courier whose site stops answering (timeouts,
//! refused connections, 5xx, rate limits, blocks) is left alone for a while instead of being
//! asked again and again by every shipment, which only makes a rate limit or a block last
//! longer.
//!
//! It opens after `OPEN_AFTER` courier-side failures of at least `MIN_SHIPMENTS` shipments of
//! at least `MIN_PARTIES` organizations (or users without one) within `WINDOW_MINUTES`, for 1
//! hour, then 4, then 24 (capped). One bad number, or one organization's own numbers, cannot
//! pause a courier for everybody (review of Phase 9); nor can a private shipment (an
//! organization's own login, a phone number), whose failures are not counted. When it ends,
//! one shipment is looked up first (the probe, `polling`): its failure opens it again, a level
//! up only when that shipment was answered before (a number the courier never answered says
//! little about the courier); an answer (found or not found) closes it. A bot wall (A19) opens it for a
//! day at once: the site blocks automated lookups, and asking again will not change that.
//!
//! The users see "could not reach <courier>; trying again at <time>" (stage
//! `courier_unreachable`), and the platform admins get one `courier_unreachable` alert after a
//! day and again each week.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::domain::ErrorClass;

pub const OPEN_AFTER: i64 = 5;
pub const MIN_SHIPMENTS: i64 = 2;
pub const MIN_PARTIES: i64 = 2;
pub const WINDOW_MINUTES: i32 = 30;
/// How long the breaker stays open at levels 1, 2 and 3.
pub const LEVEL_HOURS: [i32; 3] = [1, 4, 24];
/// The message prefix of a BLOCKED answer that is a bot-protection page (P19, the SDK's
/// `botwall.detect`).
pub const BOT_WALL_PREFIX: &str = "bot_wall: ";

/// A failure on the courier's side, not the adapter's or the user's: the site did not answer,
/// answered with an error, limited or blocked us. A "moved:" block is the courier's site having
/// moved: a repair's job, not a pause.
pub fn courier_side(class: ErrorClass, message: &str) -> bool {
    match class {
        ErrorClass::RateLimited
        | ErrorClass::NetworkTimeout
        | ErrorClass::NetworkConnect
        | ErrorClass::Http5xx => true,
        ErrorClass::Blocked => !message.starts_with("moved:"),
        _ => false,
    }
}

/// What a lookup's accepted result means for the breaker. Called in the result's transaction.
pub async fn on_answer(
    conn: &mut PgConnection,
    provider_id: Uuid,
    shipment_id: Uuid,
    failure: Option<(ErrorClass, &str)>,
) -> Result<(), sqlx::Error> {
    match failure {
        None => close(conn, provider_id).await,
        Some((ErrorClass::Blocked, message)) if message.starts_with(BOT_WALL_PREFIX) => {
            bot_wall(conn, provider_id).await
        }
        Some((class, message)) if courier_side(class, message) => {
            failed(conn, provider_id, shipment_id, class).await
        }
        Some(_) => Ok(()),
    }
}

/// The courier answered: the breaker closes and the count starts again.
async fn close(conn: &mut PgConnection, provider_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE providers SET breaker_level = 0, breaker_until = NULL, unreachable_since = NULL,
                unreachable_alerted_at = NULL, bot_wall_since = NULL
          WHERE id = $1 AND (breaker_level > 0 OR breaker_until IS NOT NULL
                             OR unreachable_since IS NOT NULL OR bot_wall_since IS NOT NULL)",
    )
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM courier_failures WHERE provider_id = $1")
        .bind(provider_id)
        .execute(conn)
        .await?;
    Ok(())
}

async fn failed(
    conn: &mut PgConnection,
    provider_id: Uuid,
    shipment_id: Uuid,
    class: ErrorClass,
) -> Result<(), sqlx::Error> {
    // Lookups already on their way while the breaker is open change nothing.
    let (open, level): (bool, i32) = sqlx::query_as(
        "SELECT COALESCE(breaker_until > clock_timestamp(), false), breaker_level
           FROM providers WHERE id = $1 FOR UPDATE",
    )
    .bind(provider_id)
    .fetch_one(&mut *conn)
    .await?;
    if open {
        return Ok(());
    }
    let (private, answered_before): (bool, bool) = sqlx::query_as(
        "SELECT s.access_scope LIKE 'org:%' OR s.access_scope LIKE 'priv:%',
                EXISTS (SELECT 1 FROM tracking_events e WHERE e.shipment_id = s.id)
           FROM shipments s WHERE s.id = $1",
    )
    .bind(shipment_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or((false, false));
    if private {
        // An organization's own login, or a person's number: not evidence for everybody.
        return Ok(());
    }
    // The probe after an open breaker failed: open again, one level up only for a shipment
    // the courier answered before.
    if level > 0 {
        let next = if answered_before { level + 1 } else { level };
        return open_at(conn, provider_id, next).await;
    }
    sqlx::query(
        "INSERT INTO courier_failures (provider_id, shipment_id, error_class) VALUES ($1, $2, $3)",
    )
    .bind(provider_id)
    .bind(shipment_id)
    .bind(
        serde_json::to_value(class)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
    )
    .execute(&mut *conn)
    .await?;
    // Whose shipment each failure is: the organization (or the user without one) that asked
    // for it first.
    let (failures, shipments, parties): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT f.shipment_id),
                count(DISTINCT COALESCE(
                    (SELECT COALESCE(u.organization_id::text, 'user:' || u.id::text)
                       FROM tracking_requests r JOIN users u ON u.id = r.user_id
                      WHERE r.shipment_id = f.shipment_id
                      ORDER BY r.created_at, r.id LIMIT 1),
                    'shipment:' || f.shipment_id::text))
           FROM courier_failures f
          WHERE f.provider_id = $1 AND f.at > clock_timestamp() - make_interval(mins => $2)",
    )
    .bind(provider_id)
    .bind(WINDOW_MINUTES)
    .fetch_one(&mut *conn)
    .await?;
    if failures >= OPEN_AFTER && shipments >= MIN_SHIPMENTS && parties >= MIN_PARTIES {
        open_at(conn, provider_id, 1).await?;
    }
    Ok(())
}

/// Opens the breaker at `level` (capped at 3).
async fn open_at(
    conn: &mut PgConnection,
    provider_id: Uuid,
    level: i32,
) -> Result<(), sqlx::Error> {
    let level = level.clamp(1, 3);
    sqlx::query(
        "UPDATE providers SET breaker_level = $2,
                breaker_until = clock_timestamp() + make_interval(hours => $3),
                unreachable_since = COALESCE(unreachable_since, clock_timestamp())
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(level)
    .bind(LEVEL_HOURS[(level - 1) as usize])
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM courier_failures WHERE provider_id = $1")
        .bind(provider_id)
        .execute(conn)
        .await?;
    tracing::warn!(%provider_id, level, "courier unreachable: lookups paused");
    Ok(())
}

/// The repair service found the courier's site not answering before a repair (A17), or behind
/// a bot wall (A19): the breaker opens a level up (or for a day).
pub async fn service_found(
    conn: &mut PgConnection,
    provider_id: Uuid,
    bot_wall: bool,
) -> Result<(), sqlx::Error> {
    if bot_wall {
        return self::bot_wall(conn, provider_id).await;
    }
    let level: i32 =
        sqlx::query_scalar("SELECT breaker_level FROM providers WHERE id = $1 FOR UPDATE")
            .bind(provider_id)
            .fetch_one(&mut *conn)
            .await?;
    open_at(conn, provider_id, level + 1).await
}

/// A bot-protection page: paused for a day at once, and marked.
async fn bot_wall(conn: &mut PgConnection, provider_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE providers SET bot_wall_since = COALESCE(bot_wall_since, clock_timestamp()),
                breaker_level = 3,
                breaker_until = GREATEST(COALESCE(breaker_until, clock_timestamp()),
                                         clock_timestamp() + make_interval(hours => $2))
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(LEVEL_HOURS[2])
    .execute(conn)
    .await?;
    Ok(())
}

/// Maintenance: one `courier_unreachable` alert when a courier has been unreachable for a day,
/// and again each week it stays so; failures older than a day are forgotten. Returns how many
/// alerts were raised.
pub async fn check(pool: &sqlx::PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM courier_failures WHERE at < now() - interval '1 day'")
        .execute(pool)
        .await?;
    let raised = sqlx::query(
        "WITH due AS (
             UPDATE providers SET unreachable_alerted_at = now()
              WHERE unreachable_since < now() - interval '1 day'
                AND (unreachable_alerted_at IS NULL
                     OR unreachable_alerted_at < now() - interval '7 days')
              RETURNING code, unreachable_since, breaker_level)
         SELECT raise_alert('courier_unreachable', d.code,
                            jsonb_build_object('code', d.code, 'since', d.unreachable_since,
                                               'level', d.breaker_level),
                            d.code || ':' || to_char(now(), 'YYYY-MM-DD'))
           FROM due d",
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(raised)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_couriers_own_failures_count() {
        assert!(courier_side(ErrorClass::NetworkTimeout, ""));
        assert!(courier_side(ErrorClass::Http5xx, ""));
        assert!(courier_side(ErrorClass::Blocked, "HTTP 403"));
        assert!(!courier_side(
            ErrorClass::Blocked,
            "moved: https://new.example/"
        ));
        assert!(!courier_side(ErrorClass::ParseError, ""));
        assert!(!courier_side(ErrorClass::AuthInvalid, ""));
    }
}
