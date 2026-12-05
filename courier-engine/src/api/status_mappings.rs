//! The status mappings over the API (bug fixes 9a): until now only the command line could see
//! the wordings no mapping covers and map them.
//!
//! A mapping belongs to a courier, which every organization shares: only a platform admin
//! sees or changes them. Changes go through `services::mappings`, as from the command line,
//! so the stored events and shipments follow in the same transaction and every change is
//! audited, here with the admin who made it.

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiJson, MAX_LIST_PAGE};
use crate::{
    domain::ShipmentStatus,
    error::ApiError,
    services::{
        api_keys::Caller,
        mappings::{self, Applied, MappingError},
    },
    state::AppState,
    text::shown,
};

fn require_admin(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "admins_only",
            message: "only admins see and change status mappings: every organization shares them",
        })
    }
}

/// The admin, recorded in the audit as other actions record a user: the bare id.
fn actor(caller: &Caller) -> Option<String> {
    Some(caller.user_id.to_string())
}

impl From<MappingError> for ApiError {
    fn from(error: MappingError) -> Self {
        match error {
            MappingError::UnknownProvider => ApiError::NotFound("provider"),
            MappingError::InvalidRawStatus => {
                ApiError::validation("raw_status", "must be 1 to 200 characters, without NUL")
            }
            MappingError::Database(error) => error.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    provider_code: Option<String>,
    limit: Option<i64>,
    /// Where the previous page ended (its `next_cursor`).
    cursor: Option<String>,
}

impl ListQuery {
    /// The courier, the offset and the page size.
    fn parts(&self) -> Result<(Option<&str>, i64, i64), ApiError> {
        let limit = self.limit.unwrap_or(MAX_LIST_PAGE);
        if !(1..=MAX_LIST_PAGE).contains(&limit) {
            return Err(ApiError::validation(
                "limit",
                format!("must be 1 to {MAX_LIST_PAGE}"),
            ));
        }
        let offset = match self.cursor.as_deref() {
            None => 0,
            Some(raw) => raw
                .parse::<i64>()
                .ok()
                .filter(|n| (0..=1_000_000).contains(n))
                .ok_or_else(|| ApiError::validation("cursor", "is not a valid cursor"))?,
        };
        Ok((
            no_nul("provider_code", self.provider_code.as_deref())?,
            offset,
            limit,
        ))
    }
}

/// One page and, when more follow, the cursor of the next (the offset after it). `rows` holds
/// one row more than `limit` when another page exists.
fn paged<R>(mut rows: Vec<R>, offset: i64, limit: i64, view: impl Fn(R) -> Value) -> Json<Value> {
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = more.then(|| (offset + limit).to_string());
    let items: Vec<Value> = rows.into_iter().map(view).collect();
    Json(json!({ "items": items, "next_cursor": next_cursor }))
}

/// PostgreSQL stores no NUL character (a query string can carry `%00`).
fn no_nul<'a>(field: &str, value: Option<&'a str>) -> Result<Option<&'a str>, ApiError> {
    match value {
        Some(text) if text.contains('\0') => Err(ApiError::validation(
            field,
            "must not contain NUL characters",
        )),
        value => Ok(value),
    }
}

fn query<T>(found: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    found
        .map(|Query(value)| value)
        .map_err(|rejection| ApiError::validation("query", rejection.body_text()))
}

/// GET /v1/status-mappings[?provider_code=&limit=&cursor=]: the mappings, by courier and wording.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    found: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&caller)?;
    let params = query(found)?;
    let (provider, offset, limit) = params.parts()?;
    let rows = mappings::list_mappings_page(&state.pool, provider, offset, limit + 1).await?;
    Ok(paged(rows, offset, limit, |m| {
        json!({
            "provider_code": m.provider_code,
            "raw_status": m.raw_status,
            "normalized_status": m.normalized_status,
            "source": m.source,
            "updated_at": m.updated_at,
        })
    }))
}

/// GET /v1/status-mappings/unmapped[?provider_code=&limit=&cursor=]: wordings that events carry but no
/// mapping covers, most frequent first. `raw_status` is exactly as stored (what a mapping
/// must name); the example description is courier text, shown without control characters.
pub async fn unmapped(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    found: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&caller)?;
    let params = query(found)?;
    let (provider, offset, limit) = params.parts()?;
    let rows = mappings::list_unmapped_page(&state.pool, provider, offset, limit + 1).await?;
    Ok(paged(rows, offset, limit, |u| {
        json!({
            "provider_code": u.provider_code,
            "raw_status": u.raw_status,
            "events": u.events,
            "shipments": u.shipments,
            "last_seen_at": u.last_seen_at,
            "example": u.sample_description.as_deref().map(|d| shown(d).chars().take(200).collect::<String>()),
        })
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetBody {
    provider_code: String,
    raw_status: String,
    /// CREATED, PICKED_UP, IN_TRANSIT, OUT_FOR_DELIVERY, DELIVERED, RETURNED, EXCEPTION or UNKNOWN.
    normalized_status: ShipmentStatus,
}

fn applied(applied: Applied) -> Json<Value> {
    Json(json!({
        "events_updated": applied.events_updated,
        "shipments_changed": applied.shipments_changed,
    }))
}

/// PUT /v1/status-mappings: maps a courier's wording to a status (creating or replacing the
/// mapping) and applies it to the events already stored.
pub async fn set(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<SetBody>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&caller)?;
    let done = mappings::set_mapping_as(
        &state.pool,
        &body.provider_code,
        &body.raw_status,
        body.normalized_status,
        "manual",
        actor(&caller),
    )
    .await?;
    Ok(applied(done))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveQuery {
    provider_code: String,
    raw_status: String,
}

/// DELETE /v1/status-mappings?provider_code=&raw_status=: removes a mapping; the stored events with
/// that wording become UNKNOWN again.
pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    found: Result<Query<RemoveQuery>, QueryRejection>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    require_admin(&caller)?;
    let params = query(found)?;
    let provider = no_nul("provider_code", Some(&params.provider_code))?.unwrap_or_default();
    let raw_status = no_nul("raw_status", Some(&params.raw_status))?.unwrap_or_default();
    match mappings::remove_mapping_as(&state.pool, provider, raw_status, actor(&caller)).await? {
        Some(done) => Ok((StatusCode::OK, applied(done))),
        None => Err(ApiError::NotFound("status mapping")),
    }
}
