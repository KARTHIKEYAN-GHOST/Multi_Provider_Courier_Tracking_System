//! GET /v1/alerts (bug fixes 9b): the alerts, newest first, for platform admins only: they are
//! about couriers and adapters, which every organization shares.

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{MAX_LIST_PAGE, dto::page};
use crate::{
    error::ApiError,
    services::{alerts, api_keys::Caller},
    state::AppState,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    kind: Option<String>,
    cursor: Option<Uuid>,
    limit: Option<i64>,
}

/// GET /v1/alerts[?kind=&cursor=&limit=]
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    found: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    if !caller.is_admin() {
        return Err(ApiError::Forbidden {
            code: "admins_only",
            message: "only admins see alerts",
        });
    }
    let Query(params) =
        found.map_err(|rejection| ApiError::validation("query", rejection.body_text()))?;
    let limit = params.limit.unwrap_or(MAX_LIST_PAGE);
    if !(1..=MAX_LIST_PAGE).contains(&limit) {
        return Err(ApiError::validation(
            "limit",
            format!("must be 1 to {MAX_LIST_PAGE}"),
        ));
    }
    let kind = params.kind.as_deref();
    if let Some(kind) = kind
        && !alerts::KINDS.contains(&kind)
    {
        return Err(ApiError::validation(
            "kind",
            format!("must be one of {}", alerts::KINDS.join(", ")),
        ));
    }
    // One row more than the page: a next page is announced only when it exists.
    let rows = alerts::list(&state.pool, kind, params.cursor, limit + 1).await?;
    Ok(Json(page(
        rows,
        limit,
        |a| json!(a.id),
        |a| {
            json!({
                "id": a.id,
                "kind": a.kind,
                "provider_code": a.provider_code,
                "details": a.details,
                "created_at": a.created_at,
            })
        },
    )))
}
