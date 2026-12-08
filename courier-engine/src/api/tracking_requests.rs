//! `/v1/tracking-requests` — the request-centric API.
//!
//! Every handler resolves the `{id}` together with the caller's user ID. A request that does
//! not exist and a request that belongs to someone else are indistinguishable: both are 404.
//! An organization's admin may also read (never refresh or cancel) the requests of the
//! organization's users (Phase 3); another organization's stay 404.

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
    domain::tracking_number,
    error::ApiError,
    services::{
        api_keys::{Caller, Role},
        dispatch::{self, DispatchError, NewTrackingRequest, RefreshResult},
        intake::{self, Match},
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
            DispatchError::NeedsLogin { request_id, kinds } => ApiError::NeedsLogin {
                request_id,
                kinds,
                extra_requests: Vec::new(),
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
            DispatchError::NoCredentialStore => ApiError::Unavailable("credential store"),
            DispatchError::Credential(e) => e.into(),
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
///
/// The courier is named by its code, or by its name in any spelling (Phase 3): a name nobody
/// knows starts the courier, for any user; a name that nearly matches answers 409
/// `did_you_mean`. `extras` holds what the courier gave the user: secrets are stored encrypted
/// and held until a platform admin approves the courier's site. Nothing of the body is logged.
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(CorrelationId(correlation_id)): Extension<CorrelationId>,
    ApiJson(body): ApiJson<CreateTrackingRequest>,
) -> Result<Response, ApiError> {
    let code = body
        .provider_code
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    if code.is_some_and(|c| !is_valid_provider_code(c)) {
        return Err(ApiError::validation(
            "provider_code",
            "must be a lowercase provider code such as \"dummy\"",
        ));
    }
    let name = body
        .provider_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if code.is_none() && name.is_none() {
        return Err(ApiError::validation(
            "provider_name",
            "give the courier's name (or its provider_code)",
        ));
    }
    // A key pasted into a plain field is refused before it is stored or logged anywhere.
    if intake::looks_like_key(&body.tracking_number) {
        return Err(ApiError::validation(
            "tracking_number",
            intake::KEY_IN_PLAIN_FIELD,
        ));
    }
    if body
        .reference
        .as_deref()
        .is_some_and(intake::looks_like_key)
    {
        return Err(ApiError::validation(
            "reference",
            intake::KEY_IN_PLAIN_FIELD,
        ));
    }
    if name.is_some_and(intake::looks_like_key) {
        return Err(ApiError::validation(
            "provider_name",
            intake::KEY_IN_PLAIN_FIELD,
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
    // Checked before a courier is started for it.
    tracking_number::normalize(&body.tracking_number)
        .map_err(|problem| ApiError::validation("tracking_number", problem))?;
    let intake = match &body.extras {
        Some(extras) => intake::classify(extras).map_err(|(field, problem)| {
            ApiError::validation(&format!("extras.{field}"), problem)
        })?,
        None => intake::Intake::default(),
    };
    refuse_paste_link(&intake)?;
    let held = (!intake.secrets.is_empty()).then_some(&intake.secrets);
    if held.is_some() && state.secrets.is_none() {
        return Err(ApiError::Unavailable("credential store"));
    }

    let (code, join_building) = match code {
        Some(code) => (code.to_string(), false),
        None => {
            by_name(
                &state,
                &caller,
                name.expect("checked above"),
                &body,
                &intake,
            )
            .await?
        }
    };
    let request = NewTrackingRequest {
        user_id: caller.user_id,
        organization_id: caller.organization_id,
        sees_everything: caller.is_admin(),
        join_building,
        provider_code: &code,
        tracking_number: &body.tracking_number,
        reference,
        correlation_id,
        held,
        store: state.secrets.as_deref(),
    };
    let first = match dispatch::create_tracking_request(&state.pool, &request).await {
        // A courier code nobody has added: an organization's admin or a platform admin starts
        // it here (Phase 1), and the lookup waits for it like any courier being built. A plain
        // user's unknown CODE starts nothing: a mistyped code must not start a build (a name
        // does, above).
        Err(DispatchError::UnknownProvider)
            if body.provider_code.is_some() && caller.may_add_couriers() =>
        {
            add_unknown_courier(&state, &caller, &code, name, intake.link.clone()).await?;
            // Another organization's courier being built stays as unknown as before (bug
            // fixes 4c4, L6): 404, without saying that someone is adding it.
            dispatch::create_tracking_request(&state.pool, &request).await
        }
        other => other,
    };
    // A courier that needs a login the organization lacks keeps the request (409 below); the
    // further numbers and the link are still taken, so none of them is lost.
    let (subscribed, needs_login) = match first {
        Ok(subscribed) => (Some(subscribed), None),
        Err(DispatchError::NeedsLogin { request_id, kinds }) => (None, Some((request_id, kinds))),
        Err(other) => return Err(other.into()),
    };

    // Each further number is its own request on the same courier, without the secrets.
    let mut extra_requests = Vec::new();
    for number in &intake.extra_numbers {
        let extra = NewTrackingRequest {
            tracking_number: number,
            held: None,
            ..request
        };
        let id = match dispatch::create_tracking_request(&state.pool, &extra).await {
            Ok(made) => made.request_id,
            Err(DispatchError::NeedsLogin { request_id, .. }) => request_id,
            Err(other) => return Err(other.into()),
        };
        extra_requests.push(json!({ "id": id, "tracking_number": number }));
    }

    // A link outside the courier's site waits for a platform admin (Phase 6, M6).
    if let Some(link) = &intake.link {
        onboarding::note_user_link(&state.pool, &code, link).await?;
    }
    let Some(subscribed) = subscribed else {
        let (request_id, kinds) = needs_login.expect("set when no request was subscribed");
        return Err(ApiError::NeedsLogin {
            request_id,
            kinds,
            extra_requests,
        });
    };

    let row = tracking::find_request(&state.pool, caller.user_id, subscribed.request_id)
        .await?
        .ok_or(NOT_FOUND)?;
    tracing::info!(provider = %row.provider_code, request_id = %row.id, "tracking request accepted");
    let status = if subscribed.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut answer = json!(TrackingRequestView::from(row));
    if !intake.secrets.is_empty() {
        // Names only: a value is never sent back.
        answer["secrets_held"] = json!(intake.secrets.keys().collect::<Vec<_>>());
    }
    if !extra_requests.is_empty() {
        answer["extra_requests"] = json!(extra_requests);
    }
    Ok((status, Json(answer)).into_response())
}

/// A link to a paste site or a file-sharing host is refused (Phase 6, M6): it is never a
/// courier's page, and anyone can put anything there. Without a readable host (a link with a
/// user part, say) it stays a held secret as before.
fn refuse_paste_link(intake: &intake::Intake) -> Result<(), ApiError> {
    if intake
        .link
        .as_deref()
        .and_then(onboarding::host_of)
        .is_some_and(|host| crate::services::psl::paste_or_file_host(&host))
    {
        return Err(ApiError::validation(
            "extras.link",
            "links to paste or file-sharing sites are not used",
        ));
    }
    Ok(())
}

/// PUTs of extras one request may take per day (Phase 6): enough to correct a typo, too few
/// to try passwords against a courier through the system.
const MAX_EXTRAS_PER_DAY: i64 = 10;

/// PUT /v1/tracking-requests/{id}/extras — what the courier gave the user, for a request the
/// user already made (Phase 6: `courier login-for`). The request must be the caller's own and
/// active; any other answers 404, so its existence is not told. Stored encrypted and held in
/// the caller's organization's scope, and released as a request's extras are (`hold_secrets`):
/// at once where a platform admin approved the courier's site (or it is the organization's own
/// address); a release resumes a build paused for the adding organization's login and starts
/// the organization's waiting requests. A value is never echoed, logged or put in an error.
pub async fn put_extras(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    ApiJson(body): ApiJson<crate::api::dto::Extras>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    let request: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT s.provider_id, p.code FROM tracking_requests r
           JOIN shipments s ON s.id = r.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active'",
    )
    .bind(id)
    .bind(caller.user_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((provider_id, code)) = request else {
        return Err(NOT_FOUND);
    };
    // A requester's typed secret never becomes the platform's login, which every organization
    // uses (the critique; the owner decides about POST).
    let Some(organization) = caller.organization_id else {
        return Err(ApiError::validation(
            "extras",
            "you belong to no organization: store the platform's login with \
             `courier-admin set-credential`",
        ));
    };
    if !body.extra_tracking_numbers.is_empty() {
        return Err(ApiError::validation(
            "extras.extra_tracking_numbers",
            "not here: track each further number with its own request",
        ));
    }
    let intake = intake::classify(&body)
        .map_err(|(field, problem)| ApiError::validation(&format!("extras.{field}"), problem))?;
    refuse_paste_link(&intake)?;
    if intake.secrets.is_empty() && intake.link.is_none() {
        return Err(ApiError::validation(
            "extras",
            "give at least one value (api_key, token, username, password, client_id, \
             client_secret, account_code or link)",
        ));
    }
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("credential store"));
    };
    let mut tx = state.pool.begin().await?;
    // One at a time per request, so the day's count cannot be passed by sending at once.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('extras:' || $1::text, 0))")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let today: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
          WHERE action = 'tracking_request.extras' AND details->>'request_id' = $1::text
            AND occurred_at > now() - interval '1 day'",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if today >= MAX_EXTRAS_PER_DAY {
        return Err(ApiError::TooManyRequests(std::time::Duration::from_secs(
            3600,
        )));
    }
    let mut released = false;
    if !intake.secrets.is_empty() {
        crate::services::credentials::hold_in(
            &mut tx,
            store,
            provider_id,
            Some(organization),
            caller.user_id,
            &intake.secrets,
        )
        .await?;
        let approved: Option<bool> = sqlx::query_scalar(
            "SELECT site_approved_by = 'admin'
                    OR (site_approved_by = 'adder' AND added_by_organization = $2)
               FROM providers WHERE id = $1",
        )
        .bind(provider_id)
        .bind(organization)
        .fetch_one(&mut *tx)
        .await?;
        if approved.unwrap_or(false) {
            released = crate::services::credentials::release_held_of(
                &mut tx,
                provider_id,
                Some(Some(organization)),
            )
            .await?
                > 0;
        }
    }
    crate::services::credentials::audit(
        &mut tx,
        crate::services::credentials::Audit {
            actor_type: "user",
            actor_id: Some(caller.user_id.to_string()),
            action: "tracking_request.extras",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "request_id": id,
                                  "fields": intake.secrets.keys().collect::<Vec<_>>(),
                                  "released": released })),
            ..Default::default()
        },
    )
    .await?;
    tx.commit().await?;
    if released {
        // A build paused for this organization's login goes on now; the loop would within a
        // minute anyway.
        if let Err(error) = onboarding::open_build_tasks(&state.pool).await {
            tracing::warn!(%error, "the resumed build is asked for later");
        }
        // The request's own lookup is looked at again at once (it may have moved to the
        // organization's own shipment).
        sqlx::query(
            "UPDATE shipments s SET next_poll_at = clock_timestamp()
               FROM tracking_requests r
              WHERE r.id = $1 AND s.id = r.shipment_id AND s.archived_at IS NULL
                AND s.next_poll_at IS NOT NULL",
        )
        .bind(id)
        .execute(&state.pool)
        .await?;
    }
    if let Some(link) = &intake.link {
        onboarding::note_user_link(&state.pool, &code, link).await?;
    }
    let row = tracking::find_request(&state.pool, caller.user_id, id)
        .await?
        .ok_or(NOT_FOUND)?;
    let (stage, message) = crate::api::dto::stage(&row, None);
    tracing::info!(request_id = %id, released, "extras stored for a tracking request");
    Ok(Json(json!({
        "id": id,
        "stage": stage,
        "message": message,
        // Names only: a value is never sent back.
        "secrets_held": intake.secrets.keys().collect::<Vec<_>>(),
        "released": released,
    }))
    .into_response())
}

/// The courier a typed name stands for: the one it matches, one started for it, or (the
/// owner's choice) another organization's courier of the same name still being built, which
/// the request then waits on instead of building it twice. Returns the code and whether the
/// request joins such a courier.
async fn by_name(
    state: &AppState,
    caller: &Caller,
    name: &str,
    body: &CreateTrackingRequest,
    intake: &intake::Intake,
) -> Result<(String, bool), ApiError> {
    let typed = intake::normalise(name);
    {
        let mut conn = state.pool.acquire().await?;
        match intake::match_courier(&mut conn, &typed, caller).await? {
            Match::Known(code) => return Ok((code, false)),
            Match::Suggest(candidates) if !body.new_courier => {
                return Err(ApiError::Suggest(candidates));
            }
            Match::Suggest(_) | Match::Unknown => {}
        }
    }
    if typed.non_latin && intake.link.is_none() {
        return Err(ApiError::validation(
            "provider_name",
            "a name without Latin letters needs the courier's website: give it as the link \
             (courier track --extra)",
        ));
    }
    // A name in another script makes no code of its own (`Ѕkyking` would become `kyking`):
    // the code comes from the link's host instead.
    let base = if typed.non_latin {
        intake
            .link
            .as_deref()
            .and_then(onboarding::host_of)
            .and_then(|host| onboarding::code_from_name(host.strip_prefix("www.").unwrap_or(&host)))
    } else {
        onboarding::code_from_name(name)
    }
    .ok_or_else(|| {
        ApiError::validation(
            "provider_name",
            "the name has no letters to make a courier code from",
        )
    })?;
    for attempt in 1..=9 {
        // The next code has a random suffix, never `skyking2`: a numbered one counted the
        // hidden couriers (another organization's being built, switched-off ones) holding the
        // codes before it (review of Phase 4; bug fixes 4c4 L6 keeps those hidden). That the
        // plain code is in use is still seen, as it is for any code a caller picks.
        let code = if attempt == 1 {
            base.clone()
        } else {
            format!("{}{}", &base[..base.len().min(26)], random_suffix())
        };
        let taken: Option<(String, String, bool, Option<uuid::Uuid>)> = sqlx::query_as(
            "SELECT p.name, p.status, p.enabled, p.added_by_organization FROM providers p
              WHERE p.code = $1
             UNION ALL
             SELECT '', 'adapter', false, NULL FROM adapters a
              WHERE a.key = $1 AND NOT EXISTS (SELECT 1 FROM providers q WHERE q.code = $1)
             LIMIT 1",
        )
        .bind(&code)
        .fetch_optional(&state.pool)
        .await?;
        match taken {
            None => {
                let added = onboarding::add_courier(
                    &state.pool,
                    state.secrets.as_deref(),
                    Adder {
                        user_id: Some(caller.user_id),
                        organization_id: caller.organization_id,
                        is_admin: caller.is_admin(),
                    },
                    NewCourier {
                        code: Some(code.clone()),
                        name: name.to_string(),
                        site_link: intake.link.clone(),
                        ..NewCourier::default()
                    },
                )
                .await;
                match added {
                    Ok(added) => return Ok((added.code, false)),
                    // Added by someone else at this moment: looked at again as taken.
                    Err(OnboardError::Exists(_)) => continue,
                    Err(OnboardError::Invalid(problem)) if problem.starts_with("link") => {
                        return Err(ApiError::validation("extras.link", problem));
                    }
                    Err(OnboardError::Invalid(problem)) => {
                        return Err(ApiError::validation("provider_name", problem));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Some((existing, status, enabled, by))
                if enabled
                    && status == "building"
                    && !caller.is_admin()
                    && by.is_some()
                    && by != caller.organization_id
                    && intake::normalise(&existing).key == typed.key =>
            {
                // Another organization's courier of this very name, being built: the request
                // waits on it. It answers "being built" as a new one would, so nothing more is
                // told (the owner's decision; by code it stays 404, bug fixes 4c4 L6).
                return Ok((code, true));
            }
            // Another courier's code, one the caller sees (then it was not wanted:
            // new_courier), or switched off: the next code.
            Some(_) => continue,
        }
    }
    Err(ApiError::Conflict {
        code: "provider_exists",
        message: "a courier with this code exists already",
    })
}

/// Four random lower-case letters and digits, for a courier code whose plain form is taken.
fn random_suffix() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..4)
        .map(|_| CHARS[rand::random::<u32>() as usize % CHARS.len()] as char)
        .collect()
}

/// Adds the courier a tracking request names by an unknown code, by its name only: its site
/// is searched for (or the requester's link waits for approval), a platform admin approves it,
/// and its adapter is built.
async fn add_unknown_courier(
    state: &AppState,
    caller: &Caller,
    code: &str,
    name: Option<&str>,
    site_link: Option<String>,
) -> Result<(), ApiError> {
    let added = onboarding::add_courier(
        &state.pool,
        state.secrets.as_deref(),
        Adder {
            user_id: Some(caller.user_id),
            organization_id: caller.organization_id,
            is_admin: caller.is_admin(),
        },
        NewCourier {
            code: Some(code.to_string()),
            name: name.unwrap_or(code).to_string(),
            site_link,
            ..NewCourier::default()
        },
    )
    .await;
    match added {
        Ok(_) => Ok(()),
        // Added by someone else meanwhile, or there already (switched off, or another
        // organization's being built): the lookup is tried once more and answers as it does.
        Err(OnboardError::Exists(_)) => Ok(()),
        Err(OnboardError::Invalid(problem)) if problem.starts_with("link") => {
            Err(ApiError::validation("extras.link", problem))
        }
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

/// The organization an organization's admin sees every request of; none for anyone else.
fn admin_organization(caller: &Caller) -> Option<Uuid> {
    (caller.role == Role::OrgAdmin)
        .then_some(caller.organization_id)
        .flatten()
}

/// GET /v1/tracking-requests — the caller's own requests, newest first. `scope=organization`:
/// an organization's admin sees every request of the organization's users, with who asked.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let limit = params.page_size(DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let before = params.id_cursor()?;

    // One extra row tells us whether another page exists.
    let mut rows = match params.scope.as_deref() {
        None | Some("mine") => {
            tracking::list_requests(&state.pool, caller.user_id, before, limit + 1).await?
        }
        Some("organization") => {
            if caller.is_admin() {
                return Err(ApiError::validation(
                    "scope",
                    "platform admins have no organization",
                ));
            }
            let Some(organization) = admin_organization(&caller) else {
                return Err(ApiError::Forbidden {
                    code: "organization_admins_only",
                    message: "only an organization's admin sees the organization's requests",
                });
            };
            tracking::list_requests_of_organization(&state.pool, organization, before, limit + 1)
                .await?
        }
        Some(_) => {
            return Err(ApiError::validation("scope", "mine or organization"));
        }
    };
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

/// GET /v1/tracking-requests/{id} — the caller's own; an organization's admin also reads its
/// users' (read-only).
pub async fn get_one(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<Json<TrackingRequestView>, ApiError> {
    let id = parse_id(&id)?;
    let mut row = tracking::find_request(&state.pool, caller.user_id, id).await?;
    if row.is_none()
        && let Some(organization) = admin_organization(&caller)
    {
        row = tracking::find_request_in_organization(&state.pool, organization, id).await?;
    }
    Ok(Json(row.ok_or(NOT_FOUND)?.into()))
}

/// The shipment behind a request the caller may read: its own, or (an organization's admin)
/// one of its users'.
async fn readable_shipment(state: &AppState, caller: &Caller, id: &str) -> Result<Uuid, ApiError> {
    let id = parse_id(id)?;
    if let Some(shipment) =
        tracking::shipment_id_for_request(&state.pool, caller.user_id, id).await?
    {
        return Ok(shipment);
    }
    match admin_organization(caller) {
        Some(organization) => {
            tracking::shipment_id_for_request_in_organization(&state.pool, organization, id)
                .await?
                .ok_or(NOT_FOUND)
        }
        None => Err(NOT_FOUND),
    }
}

/// GET /v1/tracking-requests/{id}/events — tracking history, oldest first.
pub async fn events(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let shipment_id = readable_shipment(&state, &caller, &id).await?;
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
    let shipment_id = readable_shipment(&state, &caller, &id).await?;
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
