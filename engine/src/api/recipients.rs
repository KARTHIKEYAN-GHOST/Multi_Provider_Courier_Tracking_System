//! `/v1/recipients`: the addresses an organization's people may have results e-mailed to,
//! besides their own (DAF Phase 15). Everybody in it reads the list; its admins change it.

use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiJson, ApiPath};
use crate::{
    error::ApiError,
    services::{
        api_keys::{Caller, Role},
        credentials::{Audit, audit},
        mail::check_address,
    },
    state::AppState,
};

const MAX_RECIPIENTS: i64 = 200;

fn organization(caller: &Caller) -> Result<Uuid, ApiError> {
    caller.organization_id.ok_or(ApiError::Forbidden {
        code: "organizations_only",
        message: "the list belongs to an organization; you are in none",
    })
}

fn admin_of(caller: &Caller) -> Result<Uuid, ApiError> {
    match caller.role {
        Role::OrgAdmin => organization(caller),
        _ => Err(ApiError::Forbidden {
            code: "org_admins_only",
            message: "only an organization's admins change who results may be e-mailed to",
        }),
    }
}

/// GET /v1/recipients
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    let items: Vec<String> = sqlx::query_scalar(
        "SELECT address FROM organization_recipients WHERE organization_id = $1 ORDER BY address",
    )
    .bind(organization(&caller)?)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipientBody {
    address: String,
}

/// Who may get the organization's results is in the audit log, with the address's domain only.
async fn audited(
    conn: &mut sqlx::PgConnection,
    caller: &Caller,
    action: &'static str,
    address: &str,
) -> Result<(), sqlx::Error> {
    audit(
        conn,
        Audit {
            actor_type: "user",
            actor_id: Some(caller.user_id.to_string()),
            action,
            details: Some(json!({
                "organization_id": caller.organization_id,
                "domain": address.rsplit('@').next(),
            })),
            ..Audit::default()
        },
    )
    .await
}

/// POST /v1/recipients `{address}`
pub async fn add(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<RecipientBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let organization = admin_of(&caller)?;
    let address = check_address(&body.address).map_err(|e| ApiError::validation("address", e))?;
    let mut tx = state.pool.begin().await?;
    let added = sqlx::query(
        "INSERT INTO organization_recipients (organization_id, address, created_by)
         SELECT $1, $2, $3
          WHERE (SELECT count(*) FROM organization_recipients WHERE organization_id = $1) < $4
         ON CONFLICT (organization_id, address) DO UPDATE SET address = EXCLUDED.address",
    )
    .bind(organization)
    .bind(&address)
    .bind(caller.user_id)
    .bind(MAX_RECIPIENTS)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if added == 0 {
        return Err(ApiError::Conflict {
            code: "too_many_recipients",
            message: "the list holds 200 addresses; remove one first",
        });
    }
    audited(&mut tx, &caller, "recipient.added", &address).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "address": address }))))
}

/// DELETE /v1/recipients/{address}: nothing more is sent there, also not for runs under way.
pub async fn remove(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiPath(address): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    let organization = admin_of(&caller)?;
    let address = check_address(&address).map_err(|_| ApiError::NotFound("recipient"))?;
    let mut tx = state.pool.begin().await?;
    let gone = sqlx::query(
        "DELETE FROM organization_recipients WHERE organization_id = $1 AND address = $2",
    )
    .bind(organization)
    .bind(&address)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if gone == 0 {
        return Err(ApiError::NotFound("recipient"));
    }
    audited(&mut tx, &caller, "recipient.removed", &address).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
