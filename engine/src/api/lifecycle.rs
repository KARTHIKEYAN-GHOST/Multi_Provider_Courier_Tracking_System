//! DAF Phase 6 (M13): a courier task's lifecycle and gates. Platform admins only (the owner):
//!
//! - `GET  /v1/tasks/{key}/lifecycle`
//! - `POST /v1/tasks/{key}/lifecycle` `{"riskClass"?}`: proposed
//! - `POST /v1/tasks/{key}/lifecycle/step` `{"step", "ref"?, "repairId"?, "charter"?, "pathId"?}`
//! - `POST /v1/tasks/{key}/supervised-runs` `{"jobId", ...}`: G4's evidence
//! - `GET  /v1/explorations`, `POST /v1/explorations/{id}/decide` `{"approve": [pathId]}`
//!
//! The agent's side (repair token and the claim's `X-Claim-Token`) is in `api::internal`.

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
        lifecycle::{self, LifecycleError, Risk, Step, SupervisedRun},
    },
    state::AppState,
};

fn platform_admin(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin moves a task through its lifecycle",
        })
    }
}

pub(crate) fn refused(error: LifecycleError) -> Response {
    let conflict = |code: &'static str, message: String| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": {"code": code, "message": message}})),
        )
            .into_response()
    };
    match error {
        LifecycleError::UnknownTask => ApiError::NotFound("task lifecycle").into_response(),
        LifecycleError::NotFound(what) => ApiError::NotFound(what).into_response(),
        LifecycleError::AlreadyProposed => conflict(
            "already_proposed",
            "the task has a lifecycle already".into(),
        ),
        LifecycleError::WrongState(state) => conflict(
            "wrong_state",
            format!("not a step taken from the state {state}"),
        ),
        LifecycleError::GateFailed { gate, criteria } => (
            StatusCode::CONFLICT,
            Json(json!({"error": {
                "code": "gate_failed",
                "message": format!("{gate} is not passed"),
                "gate": gate,
                "criteria": criteria,
            }})),
        )
            .into_response(),
        LifecycleError::Expired => conflict(
            "expired",
            "its time ran out: no decision in time is a refusal".into(),
        ),
        LifecycleError::NotApproved => {
            conflict("not_approved", "the exploration is not approved".into())
        }
        LifecycleError::OverBudget { left } => conflict(
            "over_budget",
            format!("the exploration's budget has {left} actions left"),
        ),
        LifecycleError::Invalid(field, problem) => {
            ApiError::validation(field, problem).into_response()
        }
    }
}

fn key_ok(key: &str) -> Result<(), ApiError> {
    if lifecycle::valid_key(key) {
        Ok(())
    } else {
        Err(ApiError::NotFound("task lifecycle"))
    }
}

pub async fn view(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(key): ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    platform_admin(&caller)?;
    key_ok(&key)?;
    lifecycle::view(&state.pool, &key)
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound("task lifecycle"))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProposeBody {
    #[serde(default)]
    risk_class: Option<String>,
}

pub async fn propose(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(key): ApiPath<String>,
    ApiJson(body): ApiJson<ProposeBody>,
) -> Result<Response, ApiError> {
    platform_admin(&caller)?;
    let risk = match body.risk_class.as_deref() {
        None => Risk::B,
        Some(text) => {
            Risk::parse(text).ok_or_else(|| ApiError::validation("riskClass", "A, B or C"))?
        }
    };
    Ok(
        match lifecycle::propose(&state.pool, caller.user_id, &key, risk).await? {
            Ok(()) => (
                StatusCode::CREATED,
                Json(json!({"task": key, "state": "proposed"})),
            )
                .into_response(),
            Err(error) => refused(error),
        },
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StepBody {
    step: String,
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    repair_id: Option<Uuid>,
    /// The document signed at G0 (12 §2).
    #[serde(default)]
    charter: Option<Value>,
    #[serde(default)]
    path_id: Option<String>,
}

pub async fn step(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(key): ApiPath<String>,
    ApiJson(body): ApiJson<StepBody>,
) -> Result<Response, ApiError> {
    platform_admin(&caller)?;
    key_ok(&key)?;
    let reference = || {
        body.reference
            .clone()
            .ok_or_else(|| ApiError::validation("ref", "required for this step"))
    };
    let step = match body.step.as_str() {
        "charter" => Step::Charter {
            charter: body.charter.clone().ok_or_else(|| {
                ApiError::validation("charter", "the charter document is required for this step")
            })?,
            reference: body.reference.clone(),
        },
        "skip_exploration" => Step::SkipExploration,
        "offline_passed" => Step::OfflinePassed {
            reference: reference()?,
        },
        "promote" => Step::Promote,
        "exit_probation" => Step::ExitProbation,
        "ban_path" => Step::BanPath {
            path_id: body
                .path_id
                .clone()
                .ok_or_else(|| ApiError::validation("pathId", "required for ban_path"))?,
        },
        "degrade" => Step::Degrade {
            reference: reference()?,
        },
        "rerecord" => Step::Rerecord,
        "unblock" => Step::Unblock,
        "retire" => Step::Retire,
        "accept_fix" => Step::AcceptFix {
            repair_id: body
                .repair_id
                .ok_or_else(|| ApiError::validation("repairId", "required for accept_fix"))?,
        },
        _ => {
            return Err(ApiError::validation(
                "step",
                "charter, skip_exploration, offline_passed, promote, exit_probation, ban_path, \
                 degrade, rerecord, unblock, retire or accept_fix",
            ));
        }
    };
    Ok(
        match lifecycle::step(&state.pool, caller.user_id, &key, step).await? {
            Ok(to) => Json(json!({"task": key, "state": to})).into_response(),
            Err(error) => refused(error),
        },
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SupervisedBody {
    job_id: Uuid,
    #[serde(default)]
    request_type: Option<String>,
    agent_actions: i32,
    human_override: bool,
    logout_verified: bool,
    accepted: bool,
}

pub async fn supervised(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(key): ApiPath<String>,
    ApiJson(body): ApiJson<SupervisedBody>,
) -> Result<Response, ApiError> {
    platform_admin(&caller)?;
    key_ok(&key)?;
    let run = SupervisedRun {
        job_id: body.job_id,
        request_type: body.request_type.unwrap_or_else(|| "track".into()),
        agent_actions: body.agent_actions,
        human_override: body.human_override,
        logout_verified: body.logout_verified,
        accepted: body.accepted,
    };
    Ok(
        match lifecycle::record_supervised(&state.pool, caller.user_id, &key, run).await? {
            Ok(()) => StatusCode::CREATED.into_response(),
            Err(error) => refused(error),
        },
    )
}

pub async fn explorations(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    platform_admin(&caller)?;
    let items = lifecycle::explorations(&state.pool, None).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideBody {
    approve: Vec<String>,
}

pub async fn decide(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<DecideBody>,
) -> Result<Response, ApiError> {
    platform_admin(&caller)?;
    if body.approve.len() > 10 {
        return Err(ApiError::validation("approve", "up to 10 pathIds"));
    }
    Ok(
        match lifecycle::decide_exploration(&state.pool, caller.user_id, id, body.approve).await? {
            Ok(decision) => Json(json!({"exploration": id, "state": decision})).into_response(),
            Err(error) => refused(error),
        },
    )
}
