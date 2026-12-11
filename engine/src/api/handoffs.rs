//! `/v1/handoffs` (DAF Phase 4): the agent handoffs, as a platform admin sees them.

use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};

use crate::{error::ApiError, services::api_keys::Caller, state::AppState};

/// `GET /v1/handoffs` (DAF Phase 4): the agent handoffs, open ones first; platform admins.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    if !caller.is_admin() {
        return Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin sees the agent handoffs",
        });
    }
    let items = crate::services::handoffs::list(&state.pool, 100).await?;
    Ok(Json(json!({ "items": items })))
}

