//! `/v1/interventions` — challenges (one-time codes, CAPTCHAs, logins, sessions) waiting for an
//! answer, from lookups and from the AI building a courier's adapter.
//!
//! A platform admin sees and answers every one; an organization's admin those on the
//! organization's own login; a user those their own lookup hit on it (Review_1 part 2). Any
//! other challenge is as unknown as one that does not exist. The answer is write-only: it can
//! be submitted once and is never returned by any endpoint.

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::ApiJson;
use crate::{
    error::ApiError,
    services::{
        api_keys::Caller,
        interventions::{self, Answer, InterventionRow, SubmitError},
    },
    state::AppState,
};

const NOT_FOUND: ApiError = ApiError::NotFound("intervention");

pub(crate) fn view(row: &InterventionRow) -> Value {
    json!({
        "id": row.id,
        "kind": row.kind,
        "prompt": row.prompt,
        "status": row.status,
        "response_format": row.response_format,
        "fields": row.fields,
        "has_image": row.has_image,
        "expires_at": row.expires_at,
        "created_at": row.created_at,
        "provider_code": row.provider_code,
        "tracking_number": row.tracking_number,
        "purpose": row.purpose,
        "request_id": row.request_id,
        "is_run": row.is_run,
    })
}

/// GET /v1/interventions — every open challenge, oldest first.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiQuery(params): super::ApiQuery<super::dto::ListParams>,
) -> Result<Json<Value>, ApiError> {
    let limit = params.page_size(super::MAX_LIST_PAGE, super::MAX_LIST_PAGE)?;
    let rows =
        interventions::list_pending(&state.pool, caller.user_id, params.id_cursor()?, limit + 1)
            .await?;
    Ok(Json(super::dto::page(
        rows,
        limit,
        |r| json!(r.id),
        |r| view(&r),
    )))
}

/// GET /v1/interventions/{id} — one challenge, with its picture (base64) if it has one.
pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = Uuid::parse_str(&id).map_err(|_| NOT_FOUND)?;
    let (row, image) = interventions::find(&state.pool, caller.user_id, id)
        .await?
        .ok_or(NOT_FOUND)?;
    let mut body = view(&row);
    body["image"] = match image {
        Some((content_type, bytes)) => json!({
            "content_type": content_type,
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        }),
        None => Value::Null,
    };
    Ok(Json(body))
}

/// Unknown fields are refused (audit 2026-12-04 L3).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseBody {
    /// The answer to a code or CAPTCHA.
    #[serde(default)]
    response: Option<String>,
    /// The values of a login, relogin or session, by field name.
    #[serde(default)]
    answer: Option<serde_json::Map<String, Value>>,
}

/// POST /v1/interventions/{id}/response — answer a challenge. 202: the lookup continues.
pub async fn respond(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    ApiJson(body): ApiJson<ResponseBody>,
) -> Result<Response, ApiError> {
    let id = Uuid::parse_str(&id).map_err(|_| NOT_FOUND)?;
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("answer store"));
    };
    let (answer, field) = match (body.response, body.answer) {
        (Some(text), None) => (Answer::Text(text.trim().to_owned()), "response"),
        // Values are kept as typed: a password may begin or end with a space.
        (None, Some(values)) => (Answer::Fields(values), "answer"),
        _ => {
            return Err(ApiError::validation(
                "response",
                "send either \"response\" (one value) or \"answer\" (the values asked for)",
            ));
        }
    };
    match interventions::submit(&state.pool, store.master(), caller.user_id, id, &answer).await {
        Ok(()) => Ok((StatusCode::ACCEPTED, Json(json!({ "status": "answered" }))).into_response()),
        Err(SubmitError::NotFound) => Err(NOT_FOUND),
        Err(SubmitError::NotPending) => Err(ApiError::Conflict {
            code: "already_answered",
            message: "this challenge has already been answered",
        }),
        Err(SubmitError::Expired) => Err(ApiError::Gone {
            code: "intervention_expired",
            message: "this challenge is no longer open",
        }),
        Err(SubmitError::TooManyAttempts) => Err(ApiError::Gone {
            code: "too_many_invalid_answers",
            message: "too many invalid answers were submitted for this challenge",
        }),
        Err(SubmitError::Invalid(problem)) => Err(ApiError::validation(field, problem)),
        Err(SubmitError::Unavailable(reason)) => Err(ApiError::Conflict {
            code: "lookup_cannot_continue",
            message: reason,
        }),
        Err(SubmitError::HeldForRepair) => Err(ApiError::Conflict {
            code: "lookup_held_for_repair",
            message: "the courier's adapter is being repaired; this answer was not used. The \
                      lookup starts again by itself once the repair is done",
        }),
        Err(SubmitError::Database(e)) => Err(e.into()),
    }
}
