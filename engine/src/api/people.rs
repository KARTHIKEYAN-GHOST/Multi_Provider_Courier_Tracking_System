//! People and couriers that leave (Phase 9, A17 and A23):
//!
//! - `POST /v1/users/{user}/disable` (`{user}`: an id or an email): a platform admin disables
//!   anyone but themselves; an organization's admin the other users of their organization,
//!   never a platform admin. Anybody else, or a user the caller may not disable: 404. The
//!   body is a JSON object (`{}` when nothing is moved).
//! - `GET /v1/api-keys[?email=&organization=]`: keys without their secret; a platform admin's
//!   view holds every key, an organization admin's their organization's.
//! - `POST /v1/providers/{code}/retire`: platform admins only (404 for anyone else).

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiJson, ApiPath};
use crate::{
    db::api_keys::Role,
    error::ApiError,
    services::{
        api_keys::Caller,
        people::{self, Acting, Disabled, Retired},
    },
    state::AppState,
};

fn acting(caller: &Caller) -> Acting {
    Acting {
        user_id: Some(caller.user_id),
        role: caller.role,
        organization_id: caller.organization_id,
    }
}

/// A user named by id or email; None when there is none.
async fn user_named(state: &AppState, named: &str) -> Result<Option<Uuid>, ApiError> {
    if let Ok(id) = Uuid::parse_str(named) {
        return Ok(Some(id));
    }
    if named.contains('\0') || named.len() > 320 {
        return Ok(None);
    }
    Ok(people::user_by_email(&state.pool, named).await?)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisableBody {
    /// The colleague (id or email) who takes over the user's requests; left out: they end.
    #[serde(default)]
    transfer_to: Option<String>,
}

/// POST /v1/users/{user}/disable
pub async fn disable_user(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(user): ApiPath<String>,
    ApiJson(body): ApiJson<DisableBody>,
) -> Result<Json<Value>, ApiError> {
    const NOT_FOUND: ApiError = ApiError::NotFound("user");
    if caller.role == Role::OrgUser {
        return Err(NOT_FOUND);
    }
    let Some(target) = user_named(&state, &user).await? else {
        return Err(NOT_FOUND);
    };
    let transfer_to = match body.transfer_to.as_deref() {
        None => None,
        Some(named) => Some(user_named(&state, named).await?.ok_or_else(|| {
            ApiError::validation("transfer_to", "an active user of the same organization")
        })?),
    };
    match people::disable_user(&state.pool, acting(&caller), target, transfer_to).await? {
        Disabled::Done {
            keys_revoked,
            requests_moved,
            requests_cancelled,
        } => Ok(Json(json!({
            "user_id": target, "status": "disabled", "keys_revoked": keys_revoked,
            "requests_moved": requests_moved, "requests_cancelled": requests_cancelled,
        }))),
        Disabled::NotFound => Err(NOT_FOUND),
        Disabled::BadTransfer => Err(ApiError::Conflict {
            code: "bad_transfer",
            message: "requests can move only to another active user of the same organization",
        }),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeysQuery {
    email: Option<String>,
    organization: Option<String>,
}

/// GET /v1/api-keys
pub async fn api_keys(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    found: Result<Query<KeysQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let only = match caller.role {
        Role::Admin => None,
        Role::OrgAdmin => caller.organization_id,
        Role::OrgUser => {
            return Err(ApiError::Forbidden {
                code: "admins_only",
                message: "only an organization's admin or a platform admin lists API keys",
            });
        }
    };
    let Query(query) =
        found.map_err(|rejection| ApiError::validation("query", rejection.body_text()))?;
    for (field, value) in [
        ("email", &query.email),
        ("organization", &query.organization),
    ] {
        if value
            .as_ref()
            .is_some_and(|v| v.contains('\0') || v.len() > 320)
        {
            return Err(ApiError::validation(field, "at most 320 characters"));
        }
    }
    let keys = people::list_api_keys(
        &state.pool,
        only,
        query.email.as_deref(),
        query.organization.as_deref(),
    )
    .await?;
    Ok(Json(json!({ "items": keys })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireBody {
    #[serde(default)]
    successor: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// POST /v1/providers/{code}/retire
pub async fn retire(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(code): ApiPath<String>,
    ApiJson(body): ApiJson<RetireBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !caller.is_admin() || code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    if body
        .reason
        .as_ref()
        .is_some_and(|r| r.chars().count() > 200)
    {
        return Err(ApiError::validation("reason", "at most 200 characters"));
    }
    if body.successor.as_ref().is_some_and(|s| s.contains('\0')) {
        return Err(ApiError::validation("successor", "a courier's code"));
    }
    match people::retire_provider(
        &state.pool,
        acting(&caller),
        &code,
        body.successor.as_deref(),
        body.reason.as_deref(),
    )
    .await?
    {
        Retired::Done { requests_ended } => Ok((
            StatusCode::OK,
            Json(
                json!({ "code": code, "status": "retired", "requests_ended": requests_ended,
                         "successor": body.successor }),
            ),
        )),
        Retired::UnknownCourier => Err(ApiError::NotFound("provider")),
        Retired::BadSuccessor => Err(ApiError::validation(
            "successor",
            "another courier's code, not retired",
        )),
    }
}
