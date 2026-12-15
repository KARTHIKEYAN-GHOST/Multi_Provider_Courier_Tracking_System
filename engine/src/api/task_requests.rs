//! `/v1/task-requests`: a person asks for a task the system does not have yet (DAF Phase 14).
//!
//! A request is its person's alone, like a run. Nothing written in one is logged.

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiJson, ApiPath, ApiQuery,
    dto::{ListParams, page},
};
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        interventions,
        task_requests::{self, RequestError},
    },
    state::AppState,
};

const DEFAULT_PAGE_SIZE: i64 = 50;
const MAX_PAGE_SIZE: i64 = 200;

impl From<RequestError> for ApiError {
    fn from(error: RequestError) -> Self {
        let message = error.to_string();
        let conflict = |code: &'static str| ApiError::ConflictWith {
            code,
            message: message.clone(),
            details: Value::Null,
        };
        match error {
            RequestError::NotFound => ApiError::NotFound("request"),
            RequestError::Invalid(problem) => {
                let field = problem.split(':').next().unwrap_or("body").to_string();
                ApiError::Validation {
                    message,
                    details: json!({ "field": field }),
                }
            }
            RequestError::TooManyOpen => conflict("too_many_requests_open"),
            RequestError::TooManyToday => conflict("too_many_requests_today"),
            RequestError::NotNow(_) => conflict("not_now"),
            RequestError::Example {
                request,
                problems,
                needs,
            } => ApiError::Validation {
                message: message.clone(),
                details: json!({
                    "field": "examples",
                    "request": request,
                    "problems": problems.iter()
                        .map(|p| json!({ "input": p.at, "problem": p.problem }))
                        .collect::<Vec<_>>(),
                    "needs": needs,
                }),
            },
            RequestError::ExampleMissing { missing } => ApiError::Validation {
                message: message.clone(),
                details: json!({ "field": "examples", "missing": missing }),
            },
            RequestError::Database(error) => error.into(),
        }
    }
}

fn parse_id(id: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(id).map_err(|_| RequestError::NotFound.into())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    need: String,
    #[serde(default)]
    site: Option<String>,
}

/// POST /v1/task-requests: 201; the AI drafts the task.
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<CreateBody>,
) -> Result<Response, ApiError> {
    let id = task_requests::create(
        &state.pool,
        caller.user_id,
        &body.need,
        body.site.as_deref(),
    )
    .await?;
    let view = task_requests::get(&state.pool, caller.user_id, id)
        .await?
        .view();
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// GET /v1/task-requests: the caller's requests, newest first.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiQuery(params): ApiQuery<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let limit = params.page_size(DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let rows =
        task_requests::list(&state.pool, caller.user_id, params.id_cursor()?, limit + 1).await?;
    Ok(Json(page(rows, limit, |r| json!(r.id), |r| r.view())))
}

/// GET /v1/task-requests/{id}: where it stands, its draft, and what the AI asks the caller now.
pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    let mut view = task_requests::get(&state.pool, caller.user_id, id)
        .await?
        .view();
    let questions =
        interventions::waiting_for_task_request(&state.pool, caller.user_id, id).await?;
    view["questions"] = questions
        .iter()
        .map(super::interventions::view)
        .collect::<Vec<_>>()
        .into();
    Ok(Json(view))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveBody {
    /// One example's inputs for each thing the task does.
    examples: serde_json::Map<String, Value>,
}

/// POST /v1/task-requests/{id}/approve: the task is built as drafted.
pub async fn approve(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<ApproveBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    task_requests::approve(&state.pool, caller.user_id, id, &body.examples).await?;
    let row = task_requests::get(&state.pool, caller.user_id, id).await?;
    Ok(Json(row.view()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviseBody {
    comment: String,
}

/// POST /v1/task-requests/{id}/revise: drafted again with what the caller wants changed.
pub async fn revise(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<ReviseBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    task_requests::revise(&state.pool, caller.user_id, id, &body.comment).await?;
    let row = task_requests::get(&state.pool, caller.user_id, id).await?;
    Ok(Json(row.view()))
}

/// DELETE /v1/task-requests/{id}: withdrawn, and what the caller wrote is deleted.
pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    task_requests::remove(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
