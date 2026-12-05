use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{error::ApiError, state::AppState};

/// Liveness: the process is running.
pub async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Readiness: PostgreSQL answers and the broker session is up.
///
/// The API itself keeps accepting requests while RabbitMQ is down (jobs wait in the outbox),
/// but the Engine reports not-ready so an orchestrator or operator can see it.
pub async fn readyz(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "readiness check failed: database");
            ApiError::Unavailable("database")
        })?;
    let (broker, parked) = match &state.broker {
        Some(health) if health.is_connected() => ("ok", Some(health.parked_events())),
        Some(_) => {
            tracing::warn!("readiness check failed: broker");
            return Err(ApiError::Unavailable("broker"));
        }
        None => ("not_configured", None),
    };
    // Messages no queue takes (bug fixes 2, item 8), parked by the outbox relay.
    let parked_outbox = crate::messaging::relay::parked_count(&state.pool)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "readiness check failed: database");
            ApiError::Unavailable("database")
        })?;
    // Parked events and messages do not make the Engine unready (everything else keeps
    // working), but they are shown here so that a refused worker or a missing queue does not
    // go unnoticed. Only whether there are any: this answer needs no key (audit 2026-12-04
    // L6). The parked events' count is in the Engine's warnings, each parked outbox message
    // is logged, and `relay::parked_count` counts them.
    Ok(Json(json!({
        "status": "ready",
        "checks": { "database": "ok", "broker": broker },
        "events_parked": parked.map(|count| count > 0),
        "outbox_parked": parked_outbox > 0,
    })))
}
