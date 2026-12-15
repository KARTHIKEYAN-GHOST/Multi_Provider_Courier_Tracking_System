//! DAF Phase 7 (M15): the transport ladder's owner gates. Platform admins only (the owner):
//!
//! - `GET  /v1/transport[?task=]`: the kill switch, the steps, the endpoint catalogue
//! - `POST /v1/transport/switch` `{"scope", "probing"}`: probing on (clears a trip) or off
//! - `POST /v1/tasks/{key}/transport/{stage}/{step}/budget` `{"level", "total", "perDay",
//!   "days", "termsConfirmed"}`: gate T1
//! - `POST /v1/tasks/{key}/transport/{stage}/{step}/decide` `{"action"}`: T2 `promote`, `ban`,
//!   `reject`, `reset`
//!
//! The worker's plan request is in `api::internal`.

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiJson, ApiPath};
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        lifecycle,
        transport::{self, Budget, OwnerError},
    },
    state::AppState,
};

fn owner(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "platform_admins_only",
            message: "only a platform admin decides a step's transport",
        })
    }
}

fn names_ok(key: &str, stage: &str, step: &str) -> Result<(), ApiError> {
    let word = |w: &str| {
        !w.is_empty()
            && w.len() <= 40
            && w.starts_with(|c: char| c.is_ascii_lowercase())
            && w.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if lifecycle::valid_key(key) && word(stage) && word(step) {
        Ok(())
    } else {
        Err(ApiError::NotFound("transport step"))
    }
}

fn refused(error: OwnerError) -> Response {
    let conflict = |code: &'static str, message: String| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": {"code": code, "message": message}})),
        )
            .into_response()
    };
    match error {
        OwnerError::NotFound => ApiError::NotFound("transport step").into_response(),
        OwnerError::WrongState(state) => {
            conflict("wrong_state", format!("not allowed from the state {state}"))
        }
        OwnerError::TermsNotConfirmed => conflict(
            "terms_not_confirmed",
            "a budget of level L2 or L4 needs the site's terms confirmed".into(),
        ),
        OwnerError::Invalid(why) => ApiError::validation("body", why).into_response(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewQuery {
    task: Option<String>,
}

pub async fn view(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<ViewQuery>,
) -> Result<Json<Value>, ApiError> {
    owner(&caller)?;
    if let Some(task) = &query.task
        && !lifecycle::valid_key(task)
    {
        return Err(ApiError::validation("task", "a courier's or task's code"));
    }
    Ok(Json(
        transport::view(&state.pool, query.task.as_deref()).await?,
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
    scope: String,
    probing: bool,
}

pub async fn switch(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<SwitchBody>,
) -> Result<Response, ApiError> {
    owner(&caller)?;
    if body.scope != "all" && !lifecycle::valid_key(&body.scope) {
        return Err(ApiError::validation(
            "scope",
            "all, or a courier's or task's code",
        ));
    }
    transport::set_switch(&state.pool, caller.user_id, &body.scope, body.probing).await?;
    Ok(Json(json!({"scope": body.scope, "probing": body.probing})).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BudgetBody {
    level: String,
    total: i32,
    per_day: i32,
    days: i32,
    #[serde(default)]
    terms_confirmed: bool,
}

pub async fn budget(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath((key, stage, step)): ApiPath<(String, String, String)>,
    ApiJson(body): ApiJson<BudgetBody>,
) -> Result<Response, ApiError> {
    owner(&caller)?;
    names_ok(&key, &stage, &step)?;
    let budget = Budget {
        level: body.level,
        total: body.total,
        per_day: body.per_day,
        days: body.days,
        terms_confirmed: body.terms_confirmed,
    };
    Ok(
        match transport::approve_budget(&state.pool, caller.user_id, &key, &stage, &step, budget)
            .await?
        {
            Ok(id) => (
                StatusCode::CREATED,
                Json(json!({"budget": id, "state": "approved_shadow"})),
            )
                .into_response(),
            Err(error) => refused(error),
        },
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideBody {
    action: String,
}

pub async fn decide(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath((key, stage, step)): ApiPath<(String, String, String)>,
    ApiJson(body): ApiJson<DecideBody>,
) -> Result<Response, ApiError> {
    owner(&caller)?;
    names_ok(&key, &stage, &step)?;
    Ok(
        match transport::decide_step(
            &state.pool,
            caller.user_id,
            &key,
            &stage,
            &step,
            &body.action,
        )
        .await?
        {
            Ok(to) => Json(json!({"task": key, "stage": stage, "step": step, "state": to}))
                .into_response(),
            Err(error) => refused(error),
        },
    )
}
