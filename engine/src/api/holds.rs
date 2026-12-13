//! `/v1/jobs/{id}/hold`, `/v1/jobs/{id}/handback`, `/v1/holds` (DAF Phase 5, M10): a platform
//! admin holds one job's result before it is shown, then continues or aborts it. See
//! `services::holds`.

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
        close_attempt::RetryPolicy,
        holds::{self, Action, HoldError},
    },
    state::AppState,
};

fn platform_admin(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin holds a result or decides on it",
        })
    }
}

fn refused(error: HoldError) -> ApiError {
    match error {
        HoldError::UnknownJob => ApiError::NotFound("job"),
        HoldError::NotHoldable => ApiError::Conflict {
            code: "not_holdable",
            message: "the job has reported its result already, or the task has no hold point",
        },
        HoldError::AlreadyArmed => ApiError::Conflict {
            code: "already_armed",
            message: "the job already has a hold",
        },
        HoldError::TooLong { max_ms } => ApiError::validation(
            "minutes",
            format!("1 second to {} minutes", max_ms / 60_000),
        ),
        HoldError::NotHeld => ApiError::Conflict {
            code: "not_held",
            message: "no result of this job is held (not yet, or no hold)",
        },
        HoldError::WrongNonce => ApiError::Conflict {
            code: "wrong_nonce",
            message: "the nonce is not this hold's",
        },
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldBody {
    #[serde(default)]
    minutes: Option<u32>,
}

/// `POST /v1/jobs/{id}/hold` `{"minutes"?}`: arms a hold bound to this job.
pub async fn arm(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(job_id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<HoldBody>,
) -> Result<Response, ApiError> {
    platform_admin(&caller)?;
    let hold_ms = body.minutes.map(|m| u64::from(m) * 60_000);
    match holds::arm(&state.pool, caller.user_id, job_id, hold_ms).await? {
        Ok(armed) => Ok((StatusCode::CREATED, Json(json!(armed))).into_response()),
        Err(error) => Err(refused(error)),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandbackBody {
    nonce: Uuid,
    action: Action,
}

/// `POST /v1/jobs/{id}/handback` `{"nonce", "action": "continue"|"abort"}`: the decision; the
/// reply is the real outcome (`{action, ended, final_state}`).
pub async fn handback(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(job_id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<HandbackBody>,
) -> Result<Json<Value>, ApiError> {
    platform_admin(&caller)?;
    let policy = RetryPolicy {
        max_dead_letter_retries: state.config.max_dead_letter_retries,
    };
    match holds::decide(
        &state.pool,
        caller.user_id,
        job_id,
        body.nonce,
        body.action,
        policy,
    )
    .await?
    {
        Ok(outcome) => Ok(Json(json!(outcome))),
        Err(error) => Err(refused(error)),
    }
}

/// `GET /v1/holds`: the holds, open ones first.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    platform_admin(&caller)?;
    let items = holds::list(&state.pool, 100).await?;
    Ok(Json(json!({ "items": items })))
}
