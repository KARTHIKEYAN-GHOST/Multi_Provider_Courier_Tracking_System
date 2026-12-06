//! `/v1/webhook` — an organization's webhook: told when a challenge on the organization's own
//! login waits (Review_1 part 2). Only the organization's admins set, see and remove it; the
//! platform's is a setting of the Engine (`ENGINE_WEBHOOK_URL`).

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::ApiJson;
use crate::{
    error::ApiError,
    services::{
        api_keys::{Caller, Role},
        credentials::{Audit, audit},
        webhooks,
    },
    state::AppState,
};

fn organization_admin(caller: &Caller) -> Result<Uuid, ApiError> {
    match (caller.role, caller.organization_id) {
        (Role::OrgAdmin, Some(organization)) => Ok(organization),
        _ => Err(ApiError::Forbidden {
            code: "org_admins_only",
            message: "only an organization's admins manage its webhook; the platform's is set in the Engine's settings",
        }),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookBody {
    url: String,
}

/// Who changed where the organization's notices go (the host only: a path can hold a token).
async fn audit_change(
    state: &AppState,
    caller: &Caller,
    action: &'static str,
    host: Option<&str>,
) -> Result<(), ApiError> {
    let mut conn = state.pool.acquire().await?;
    audit(
        &mut conn,
        Audit {
            actor_type: "user",
            actor_id: Some(caller.user_id.to_string()),
            action,
            details: Some(json!({ "organization_id": caller.organization_id, "host": host })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(())
}

/// PUT /v1/webhook — set the webhook, with a new signing secret shown only in this answer.
pub async fn put(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<WebhookBody>,
) -> Result<Response, ApiError> {
    let organization = organization_admin(&caller)?;
    let url = body.url.trim();
    let parsed =
        webhooks::check_url(url).map_err(|problem| ApiError::validation("url", problem))?;
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("secret store"));
    };
    let (webhook, secret) = webhooks::set(
        &state.pool,
        store.master(),
        organization,
        caller.user_id,
        url,
    )
    .await?;
    audit_change(&state, &caller, "webhook.set", parsed.host_str()).await?;
    // The secret is in this answer only: no cache may keep it.
    let mut response = Json(json!({
        "url": webhook.url,
        "secret": secret,
        "created_at": webhook.created_at,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// GET /v1/webhook — the webhook's address (never its secret).
pub async fn get(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    let organization = organization_admin(&caller)?;
    let webhook = webhooks::get(&state.pool, organization)
        .await?
        .ok_or(ApiError::NotFound("webhook"))?;
    Ok(Json(
        json!({ "url": webhook.url, "created_at": webhook.created_at }),
    ))
}

/// DELETE /v1/webhook — no more calls.
pub async fn delete(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Response, ApiError> {
    let organization = organization_admin(&caller)?;
    if let Some(url) = webhooks::delete(&state.pool, organization).await? {
        // The host only, as at `webhook.set` (it was recorded as none, bug fixes 2026-12-06).
        let host = reqwest::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned));
        audit_change(&state, &caller, "webhook.delete", host.as_deref()).await?;
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::NotFound("webhook"))
    }
}
