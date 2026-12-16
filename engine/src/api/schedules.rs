//! `/v1/schedules`: a person's runs at set times (DAF Phase 15).

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiJson, ApiPath};
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        schedules::{self, NewSchedule, ScheduleError},
    },
    state::AppState,
};

impl From<ScheduleError> for ApiError {
    fn from(error: ScheduleError) -> Self {
        let message = error.to_string();
        let conflict = |code: &'static str| ApiError::ConflictWith {
            code,
            message: message.clone(),
            details: Value::Null,
        };
        match error {
            ScheduleError::Invalid(field, problem) => ApiError::validation(field, problem),
            ScheduleError::Unconfirmed => conflict("confirm_repeats"),
            ScheduleError::TooMany => conflict("too_many_schedules"),
            ScheduleError::NotFound => ApiError::NotFound("schedule"),
            ScheduleError::Task(error) => error.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleBody {
    task: String,
    #[serde(default)]
    request: Option<String>,
    #[serde(default)]
    inputs: serde_json::Map<String, Value>,
    #[serde(default)]
    deliver: Vec<String>,
    /// minute, hour, day, month, day of the week.
    cron: String,
    timezone: String,
    /// Something that cannot be undone is to be done at every set time.
    #[serde(default)]
    confirm_repeats: bool,
}

fn parse_id(id: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(id).map_err(|_| ApiError::NotFound("schedule"))
}

/// POST /v1/schedules
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<ScheduleBody>,
) -> Result<Response, ApiError> {
    let id = schedules::create(
        &state.pool,
        &state.deliveries,
        &NewSchedule {
            user_id: caller.user_id,
            organization_id: caller.organization_id,
            task: &body.task,
            request: body.request.as_deref(),
            inputs: Value::Object(body.inputs),
            deliver: &body.deliver,
            cron: &body.cron,
            timezone: &body.timezone,
            confirmed: body.confirm_repeats,
        },
    )
    .await?;
    let view = schedules::get(&state.pool, caller.user_id, id).await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// GET /v1/schedules: the caller's, each with what became of its last times.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        json!({ "items": schedules::list(&state.pool, caller.user_id).await? }),
    ))
}

pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        schedules::get(&state.pool, caller.user_id, parse_id(&id)?).await?,
    ))
}

pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    schedules::remove(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_paused(
    state: &AppState,
    caller: &Caller,
    id: &str,
    paused: bool,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(id)?;
    schedules::pause(&state.pool, caller.user_id, id, paused).await?;
    Ok(Json(schedules::get(&state.pool, caller.user_id, id).await?))
}

/// POST /v1/schedules/{id}/pause
pub async fn pause(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    set_paused(&state, &caller, &id, true).await
}

/// POST /v1/schedules/{id}/resume
pub async fn resume(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    set_paused(&state, &caller, &id, false).await
}
