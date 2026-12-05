//! `/v1/tracking-requests` — the request-centric API.
//!
//! Every handler resolves the `{id}` together with the caller's user ID. A request that does
//! not exist and a request that belongs to someone else are indistinguishable: both are 404.

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

use super::{
    ApiJson, CorrelationId,
    dto::{CreateTrackingRequest, EventView, JobView, ListParams, TrackingRequestView, page},
};
use crate::{
    db::tracking,
    error::ApiError,
    services::{
        api_keys::Caller,
        dispatch::{self, DispatchError, NewTrackingRequest, RefreshResult},
        onboarding::{self, Adder, NewCourier, OnboardError},
    },
    state::AppState,
};

const DEFAULT_PAGE_SIZE: i64 = 50;
const MAX_PAGE_SIZE: i64 = 200;
const MAX_REFERENCE_LEN: usize = 200;
const NOT_FOUND: ApiError = ApiError::NotFound("tracking request");

impl From<DispatchError> for ApiError {
    fn from(error: DispatchError) -> Self {
        match error {
            DispatchError::UnknownProvider => ApiError::NotFound("provider"),
            DispatchError::InvalidTrackingNumber(problem) => {
                ApiError::validation("tracking_number", problem)
            }
            DispatchError::RequestNotFound => NOT_FOUND,
            DispatchError::ShipmentArchived => ApiError::Conflict {
                code: "shipment_archived",
                message: "this shipment is archived and can no longer be refreshed; \
                          create a new tracking request for the tracking number",
            },
            DispatchError::ProviderUnavailable => ApiError::Conflict {
                code: "provider_unavailable",
                message: "the courier cannot be used at the moment: it is switched off, or it \
                          needs a login and none is stored for it",
            },
            DispatchError::LoginRefused => ApiError::Conflict {
                code: "login_refused",
                message: "the courier refused the stored login (wrong or changed password); \
                          an organization's admin must store a new login for this courier, then \
                          look the shipment up again",
            },
            DispatchError::UnderRepair => ApiError::Conflict {
                code: "provider_under_repair",
                message: "the adapter for this provider is being repaired; the lookup starts by \
                          itself when the repair has ended",
            },
            DispatchError::AdapterBeingBuilt => ApiError::Conflict {
                code: "adapter_being_built",
                message: "the adapter for this courier is being built; the lookup starts by \
                          itself when it is ready",
            },
            DispatchError::AdapterBuildFailed => ApiError::Conflict {
                code: "adapter_build_failed",
                message: "no adapter could be built for this courier; an admin can try again",
            },
            DispatchError::Database(e) => e.into(),
        }
    }
}

/// An ID that is not a UUID cannot name anything, so it is a 404 like any other unknown ID.
fn parse_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| NOT_FOUND)
}

fn is_valid_provider_code(code: &str) -> bool {
    let mut chars = code.chars();
    code.len() <= 50
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// POST /v1/tracking-requests — 201 for a new subscription, 200 if the caller already had one.
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(CorrelationId(correlation_id)): Extension<CorrelationId>,
    ApiJson(body): ApiJson<CreateTrackingRequest>,
) -> Result<Response, ApiError> {
    if !is_valid_provider_code(&body.provider_code) {
        return Err(ApiError::validation(
            "provider_code",
            "must be a lowercase provider code such as \"dummy\"",
        ));
    }
    let reference = body
        .reference
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if reference.is_some_and(|r| r.chars().count() > MAX_REFERENCE_LEN) {
        return Err(ApiError::validation(
            "reference",
            "must be at most 200 characters",
        ));
    }

    let request = NewTrackingRequest {
        user_id: caller.user_id,
        organization_id: caller.organization_id,
        sees_everything: caller.is_admin(),
        provider_code: &body.provider_code,
        tracking_number: &body.tracking_number,
        reference,
        correlation_id,
    };
    let subscribed = match dispatch::create_tracking_request(&state.pool, &request).await {
        // A courier nobody has added: an organization's admin or a platform admin starts it
        // here (Phase 1), and the lookup waits for it like any courier being built. A plain
        // user's request starts nothing: a typo must not start a search and an AI build.
        Err(DispatchError::UnknownProvider) if caller.may_add_couriers() => {
            add_unknown_courier(&state, &caller, &body).await?;
            // Another organization's courier being built stays as unknown as before (bug
            // fixes 4c4, L6): 404, without saying that someone is adding it.
            dispatch::create_tracking_request(&state.pool, &request).await?
        }
        other => other?,
    };

    let row = tracking::find_request(&state.pool, caller.user_id, subscribed.request_id)
        .await?
        .ok_or(NOT_FOUND)?;
    let status = if subscribed.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(TrackingRequestView::from(row))).into_response())
}

/// Adds the courier a tracking request names but nobody has added, by its name only: its site
/// is searched for, a platform admin approves it, and its adapter is built.
async fn add_unknown_courier(
    state: &AppState,
    caller: &Caller,
    body: &CreateTrackingRequest,
) -> Result<(), ApiError> {
    let name = body
        .provider_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(&body.provider_code);
    let added = onboarding::add_courier(
        &state.pool,
        state.secrets.as_deref(),
        Adder {
            user_id: Some(caller.user_id),
            organization_id: caller.organization_id,
            is_admin: caller.is_admin(),
        },
        NewCourier {
            code: Some(body.provider_code.clone()),
            name: name.to_string(),
            ..NewCourier::default()
        },
    )
    .await;
    match added {
        Ok(_) => Ok(()),
        // Added by someone else meanwhile, or there already (switched off, or another
        // organization's being built): the lookup is tried once more and answers as it does.
        Err(OnboardError::Exists(_)) => Ok(()),
        // A bad name, or one that cannot be searched for: the caller's to fix.
        Err(OnboardError::Invalid(problem))
            if problem.starts_with("name") || problem.starts_with("tracking_url") =>
        {
            Err(ApiError::validation("provider_name", problem))
        }
        // A code no courier can have (reserved, too long, an underscore): as unknown as before.
        Err(OnboardError::Invalid(_)) => Err(ApiError::NotFound("provider")),
        Err(error) => Err(error.into()),
    }
}

/// GET /v1/tracking-requests — the caller's own requests, newest first.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let limit = params.page_size(DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let before = params.id_cursor()?;

    // One extra row tells us whether another page exists.
    let mut rows = tracking::list_requests(&state.pool, caller.user_id, before, limit + 1).await?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = if has_more {
        rows.last().map(|r| r.id)
    } else {
        None
    };

    let items: Vec<TrackingRequestView> = rows.into_iter().map(Into::into).collect();
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })).into_response())
}

/// GET /v1/tracking-requests/{id}
pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<Json<TrackingRequestView>, ApiError> {
    let row = tracking::find_request(&state.pool, caller.user_id, parse_id(&id)?)
        .await?
        .ok_or(NOT_FOUND)?;
    Ok(Json(row.into()))
}

/// GET /v1/tracking-requests/{id}/events — tracking history, oldest first.
pub async fn events(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let shipment_id =
        tracking::shipment_id_for_request(&state.pool, caller.user_id, parse_id(&id)?)
            .await?
            .ok_or(NOT_FOUND)?;
    let limit = params.page_size(MAX_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let rows =
        tracking::list_events(&state.pool, shipment_id, params.id_cursor()?, limit + 1).await?;
    Ok(Json(page(rows, limit, |r| json!(r.id), EventView::from)).into_response())
}

/// GET /v1/tracking-requests/{id}/jobs — lookup jobs for the shipment, newest first.
pub async fn jobs(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let shipment_id =
        tracking::shipment_id_for_request(&state.pool, caller.user_id, parse_id(&id)?)
            .await?
            .ok_or(NOT_FOUND)?;
    let limit = params.page_size(MAX_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let rows =
        tracking::list_jobs(&state.pool, shipment_id, params.id_cursor()?, limit + 1).await?;
    Ok(Json(page(rows, limit, |r| json!(r.id), JobView::from)).into_response())
}

/// POST /v1/tracking-requests/{id}/refresh — an explicit, user-initiated lookup.
///
/// - 202 `result: "job_created"`        a new lookup job was created
/// - 200 `result: "job_already_active"` a lookup was already running; that job is returned
/// - 409 `shipment_archived`            the shipment is a closed generation of its number
///
/// `shipment_terminal` tells the client the shipment was DELIVERED or RETURNED when it asked.
/// Refreshing does not change the shipment status; only a processed provider result does.
pub async fn refresh(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(CorrelationId(correlation_id)): Extension<CorrelationId>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<Response, ApiError> {
    let refreshed =
        dispatch::refresh(&state.pool, caller.user_id, parse_id(&id)?, correlation_id).await?;
    let job: Option<JobView> = tracking::latest_job(&state.pool, refreshed.shipment_id)
        .await?
        .map(Into::into);
    let status = match refreshed.result {
        RefreshResult::JobCreated => StatusCode::ACCEPTED,
        RefreshResult::JobAlreadyActive => StatusCode::OK,
    };
    let body = json!({
        "result": refreshed.result,
        "shipment_status": refreshed.shipment_status,
        "shipment_terminal": refreshed.shipment_status.is_terminal(),
        "job": job,
    });
    Ok((status, Json(body)).into_response())
}

/// DELETE /v1/tracking-requests/{id} — cancels the caller's subscription only.
pub async fn cancel(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    if tracking::cancel_request(&state.pool, caller.user_id, parse_id(&id)?).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(NOT_FOUND)
    }
}
