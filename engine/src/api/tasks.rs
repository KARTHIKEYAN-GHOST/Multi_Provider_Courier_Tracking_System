//! `/v1/tasks` and `/v1/runs`: any task, run by its name with its inputs (DAF Phase 13).
//!
//! A run is its user's alone: every read is by the caller's user ID, and anybody else's run is
//! as unknown as one that never was. What cannot be done is answered in plain words, with
//! what the task needs.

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
    ApiJson, ApiPath, ApiQuery, CorrelationId,
    dto::{ListParams, page},
};
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        interventions,
        tasks::{self, NewRun, TaskError},
    },
    state::AppState,
};

const DEFAULT_PAGE_SIZE: i64 = 50;
const MAX_PAGE_SIZE: i64 = 200;

impl From<TaskError> for ApiError {
    fn from(error: TaskError) -> Self {
        let message = error.to_string();
        let conflict = |code: &'static str, details: Value| ApiError::ConflictWith {
            code,
            message: message.clone(),
            details,
        };
        match error {
            TaskError::Unknown { offered, .. } => ApiError::NotFoundWith {
                code: "unknown_task",
                message: message.clone(),
                details: json!({ "tasks": offered }),
            },
            TaskError::OwnPath => conflict("own_path", Value::Null),
            TaskError::UnknownRequest { offered, .. } => {
                conflict("unknown_request", json!({ "requests": offered }))
            }
            TaskError::Inputs { problems, needs } => ApiError::Validation {
                message: message.clone(),
                details: json!({
                    "field": "inputs",
                    "problems": problems.iter()
                        .map(|p| json!({ "input": p.at, "problem": p.problem }))
                        .collect::<Vec<_>>(),
                    "needs": needs,
                }),
            },
            TaskError::TooLarge => ApiError::validation("inputs", message),
            TaskError::Paused => conflict("task_paused", Value::Null),
            TaskError::NeedsLogin { kinds, .. } => {
                conflict("task_needs_login", json!({ "credential_kinds": kinds }))
            }
            TaskError::LoginRefused { .. } => conflict("login_refused", Value::Null),
            TaskError::LoginUnreadable { .. } => conflict("login_unreadable", Value::Null),
            TaskError::UnderRepair => conflict("under_repair", Value::Null),
            TaskError::NotChecked => conflict("task_not_checked", Value::Null),
            TaskError::Unreachable { until } => {
                conflict("site_unreachable", json!({ "retry_at": until }))
            }
            TaskError::TooMany => conflict("too_many_runs", Value::Null),
            TaskError::StillRunning => conflict("still_running", Value::Null),
            TaskError::CannotDeliver(_) => conflict("cannot_deliver", Value::Null),
            TaskError::TooManyFiles => conflict("too_many_files", Value::Null),
            TaskError::NoDelivery => conflict("no_delivery", Value::Null),
            TaskError::RunNotFound => ApiError::NotFound("run"),
            TaskError::Database(error) => error.into(),
        }
    }
}

/// GET /v1/tasks: every task this system can do, with what each needs and gives back.
pub async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "items": tasks::list(&state.pool).await? })))
}

/// GET /v1/tasks/{key}: one task.
pub async fn get_one(
    State(state): State<AppState>,
    ApiPath(key): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(tasks::find(&state.pool, &key).await?))
}

/// Unknown fields are refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunBody {
    /// Which of the things the task does; may be left out when it does one only.
    #[serde(default)]
    request: Option<String>,
    #[serde(default)]
    inputs: serde_json::Map<String, Value>,
    /// Where the result goes besides this API (DAF Phase 15): `folder`, `webhook`, `email`
    /// (the caller's own address) or `email:<address>`.
    #[serde(default)]
    deliver: Vec<String>,
}

/// POST /v1/tasks/{key}/runs: 201 for a new run, 200 when the same thing is already under way
/// for the caller (that run is returned). Neither the inputs nor their problems are logged.
pub async fn start(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(CorrelationId(correlation_id)): Extension<CorrelationId>,
    ApiPath(key): ApiPath<String>,
    ApiJson(body): ApiJson<RunBody>,
) -> Result<Response, ApiError> {
    let deliver = crate::services::deliveries::parse(&body.deliver)
        .map_err(|problem| ApiError::validation("deliver", problem))?;
    let started = tasks::start(
        &state.pool,
        &NewRun {
            user_id: caller.user_id,
            organization_id: caller.organization_id,
            task: &key,
            request: body.request.as_deref(),
            inputs: Value::Object(body.inputs),
            deliver: &deliver,
            settings: &state.deliveries,
            correlation_id,
        },
    )
    .await?;
    let run = tasks::run(&state.pool, caller.user_id, started.run_id).await?;
    let status = if started.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(run.view())).into_response())
}

/// GET /v1/runs: the caller's runs, newest first.
pub async fn runs(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiQuery(params): ApiQuery<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let limit = params.page_size(DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let rows = tasks::runs(&state.pool, caller.user_id, params.id_cursor()?, limit + 1).await?;
    Ok(Json(page(rows, limit, |r| json!(r.id), |r| r.view())))
}

fn parse_id(id: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(id).map_err(|_| TaskError::RunNotFound.into())
}

/// GET /v1/runs/{id}: where the run stands, and its result or why there is none.
pub async fn run(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    let row = tasks::run(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(Json(row.view()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryBody {
    /// `send`: it did not arrive, send it (again). `arrived`: it is there.
    action: crate::services::deliveries::Decision,
}

/// POST /v1/runs/{id}/deliveries/{delivery}: what became of a delivery that failed, or of
/// which nobody knows whether it arrived (DAF Phase 15).
pub async fn decide_delivery(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath((id, delivery)): ApiPath<(String, String)>,
    ApiJson(body): ApiJson<DeliveryBody>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    tasks::run(&state.pool, caller.user_id, id).await?;
    let delivery = Uuid::parse_str(&delivery).map_err(|_| ApiError::NotFound("delivery"))?;
    let done =
        crate::services::deliveries::decide(&state.pool, caller.user_id, id, delivery, body.action)
            .await?;
    if !done {
        return Err(TaskError::NoDelivery.into());
    }
    Ok(Json(
        tasks::run(&state.pool, caller.user_id, id).await?.view(),
    ))
}

/// DELETE /v1/runs/{id}: takes an ended run off the caller's list.
pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    tasks::remove(&state.pool, caller.user_id, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /v1/runs/{id}/questions: what the site asks for this run that the caller may answer
/// (POST /v1/interventions/{id}/response), and how many only somebody else may.
pub async fn questions(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = parse_id(&id)?;
    // The caller's own run only (a tracking request has its own address).
    let shipment = tasks::shipment_of(&state.pool, caller.user_id, id).await?;
    let (rows, others) =
        interventions::waiting_for_request(&state.pool, caller.user_id, shipment).await?;
    Ok(Json(json!({
        "items": rows.iter().map(super::interventions::view).collect::<Vec<_>>(),
        "answered_by_others": others,
    })))
}
