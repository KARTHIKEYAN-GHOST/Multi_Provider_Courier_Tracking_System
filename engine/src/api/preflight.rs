//! DAF Phase 17: `GET /v1/preflight[?task=]`, what each task's workers proved before they took
//! work, and what the site's start page said after the last change. Platform admins only.

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::ApiError,
    services::{api_keys::Caller, lifecycle, preflight},
    state::AppState,
};

#[derive(Debug, Deserialize)]
pub struct ViewQuery {
    #[serde(default)]
    task: Option<String>,
}

pub async fn view(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<ViewQuery>,
) -> Result<Json<Value>, ApiError> {
    if !caller.is_admin() {
        return Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin sees what the workers checked",
        });
    }
    if query
        .task
        .as_deref()
        .is_some_and(|key| !lifecycle::valid_key(key))
    {
        return Err(ApiError::NotFound("task"));
    }
    let items = preflight::view(&state.pool, query.task.as_deref()).await?;
    if query.task.is_some() && items.is_empty() {
        return Err(ApiError::NotFound("task"));
    }
    Ok(Json(
        json!({"items": items, "maxAgeDays": preflight::MAX_AGE_DAYS}),
    ))
}
