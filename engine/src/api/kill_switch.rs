//! `/v1/kill-switch` (DAF Phase 3, M6): a platform admin stops every lookup (`all`) or one
//! courier's (its code), and clears it again. See `services::kill_switch`.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiJson;
use crate::{
    error::ApiError,
    services::{api_keys::Caller, kill_switch},
    state::AppState,
};

fn platform_admin(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin sets or clears the kill switch",
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
    reason: String,
}

/// `all`, or the code of a courier that exists.
async fn scope(state: &AppState, scope: &str) -> Result<(), ApiError> {
    if scope == kill_switch::ALL {
        return Ok(());
    }
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM providers WHERE code = $1)")
            .bind(scope)
            .fetch_one(&state.pool)
            .await?;
    if exists && super::tracking_requests::is_valid_provider_code(scope) {
        Ok(())
    } else {
        Err(ApiError::NotFound("courier"))
    }
}

pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    platform_admin(&caller)?;
    let mut conn = state.pool.acquire().await?;
    Ok(Json(
        json!({ "items": kill_switch::list(&mut conn).await? }),
    ))
}

pub async fn set(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<SwitchBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    platform_admin(&caller)?;
    let reason = body.reason.trim();
    if reason.is_empty() || reason.chars().count() > 200 || reason.contains('\0') {
        return Err(ApiError::validation(
            "reason",
            "must be 1 to 200 characters",
        ));
    }
    scope(&state, &code).await?;
    let mut tx = state.pool.begin().await?;
    kill_switch::set(&mut tx, &code, reason, caller.user_id).await?;
    tx.commit().await?;
    tracing::warn!(scope = %code, "kill switch set");
    Ok((
        StatusCode::OK,
        Json(json!({ "scope": code, "reason": reason, "set": true })),
    ))
}

pub async fn clear(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    platform_admin(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("kill switch"));
    }
    let mut tx = state.pool.begin().await?;
    let cleared = kill_switch::clear(&mut tx, &code, caller.user_id).await?;
    tx.commit().await?;
    if cleared {
        tracing::warn!(scope = %code, "kill switch cleared");
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound("kill switch"))
    }
}
