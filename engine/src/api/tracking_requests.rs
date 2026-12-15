//! `/v1/tracking-requests` — the request-centric API.
//!
//! Every handler resolves the `{id}` together with the caller's user ID. A request that does
//! not exist and a request that belongs to someone else are indistinguishable: both are 404.
//! An organization's admin may also read and cancel (never refresh) the requests of the
//! organization's users (Phase 3; cancel since Phase 9, A23); another organization's stay 404.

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
    dto::{
        CreateTrackingRequest, EventView, JobView, ListParams, ManualUpdateBody,
        TrackingRequestView, page,
    },
};
use crate::{
    db::tracking,
    domain::{ShipmentStatus, tracking_number},
    error::ApiError,
    services::{
        api_keys::{Caller, Role},
        dispatch::{self, DispatchError, NewTrackingRequest, RefreshResult},
        events::{self, ManualUpdate, RecordedManual, Recorder},
        intake::{self, Match},
        onboarding::{self, Adder, NewCourier, OnboardError},
    },
    state::AppState,
    timestamp::Timestamp,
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
            DispatchError::NoMoreDetails => ApiError::Conflict {
                code: "no_more_details",
                message: "the courier shows nothing more for this number",
            },
            DispatchError::DetailsLimit => ApiError::Conflict {
                code: "details_limit",
                message: "more details were asked for this number five times within the hour; \
                          ask again later",
            },
            DispatchError::LookupRunning => ApiError::Conflict {
                code: "lookup_running",
                message: "a lookup of this number is running; ask for the details again when \
                          it has ended",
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
            DispatchError::NoOnlineTracking => ApiError::Conflict {
                code: "no_online_tracking",
                message: "this courier has no online tracking, so there is nothing to look up; \
                          ask the courier directly and record what it says (courier update)",
            },
            DispatchError::CourierUnreachable { name, until } => ApiError::ConflictWith {
                code: "courier_unreachable",
                message: format!(
                    "could not reach {name}; trying again at {} UTC",
                    until.minute()
                ),
                details: serde_json::json!({ "retry_at": until }),
            },
            DispatchError::NoCredentialStore => ApiError::Unavailable("credential store"),
            DispatchError::Credential(e) => e.into(),
            DispatchError::Database(e) => e.into(),
        }
    }
}

/// Asks before a number of another shape than the courier's examples is stored or sent
/// (409 `number_format`). Only a courier the caller may see is checked, so its name never
/// tells a stranger that another organization's courier exists; a courier without examples
/// is never checked. Each further number is checked the same way.
async fn check_number_format(
    state: &AppState,
    caller: &Caller,
    code: &str,
    join_building: bool,
    body: &CreateTrackingRequest,
    intake: &intake::Intake,
) -> Result<(), ApiError> {
    let mut conn = state.pool.acquire().await?;
    let visible = crate::db::providers::state_by_code(&mut conn, code)
        .await?
        .is_some_and(|p| {
            caller.is_admin()
                || p.visible_to(caller.organization_id)
                || (join_building
                    && p.enabled
                    && (p.status == "building" || p.status == "no_online_tracking"))
        });
    if !visible {
        return Ok(());
    }
    let Some((name, examples)) = sqlx::query_as::<_, (String, Vec<String>)>(
        "SELECT name, number_examples FROM providers WHERE code = $1",
    )
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(());
    };
    let Some(first) = examples.first() else {
        return Ok(());
    };
    let shapes: Vec<String> = examples.iter().map(|e| tracking_number::shape(e)).collect();
    let numbers = std::iter::once(&body.tracking_number).chain(&intake.extra_numbers);
    for number in numbers {
        // Already checked: every number here parses.
        let Ok(stored) = tracking_number::normalize(number) else {
            continue;
        };
        if !shapes.contains(&tracking_number::shape(&stored)) {
            return Err(ApiError::NumberFormat {
                courier: name,
                example: first.clone(),
            });
        }
    }
    Ok(())
}

/// An ID that is not a UUID cannot name anything, so it is a 404 like any other unknown ID.
fn parse_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| NOT_FOUND)
}

pub(crate) fn is_valid_provider_code(code: &str) -> bool {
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
    // DAF Phase 3 (M6): the kill switch is checked at entry. A courier picked by name is
    // checked at launch (the relay holds its job).
    {
        let mut conn = state.pool.acquire().await?;
        let paused = match code {
            Some(code) => crate::services::kill_switch::paused(&mut conn, code).await?,
            None => crate::services::kill_switch::paused_all(&mut conn).await?,
        };
        if paused.is_some() {
            return Err(ApiError::Paused);
        }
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
                body.new_courier,
                &intake,
            )
            .await?
        }
    };
    if !body.force {
        check_number_format(&state, &caller, &code, join_building, &body, &intake).await?;
    }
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
        // The number as stored (checked by `intake::classify`, so it parses).
        let stored = tracking_number::normalize(number).unwrap_or_else(|_| number.clone());
        extra_requests.push(json!({ "id": id, "tracking_number": stored }));
    }

    // A link outside the courier's site waits for a platform admin (Phase 6, M6).
    if let Some(link) = &intake.link {
        onboarding::note_user_link(&state.pool, &code, link).await?;
    }
    // The courier was picked from a "did you mean" for the typed name: that spelling finds
    // it next time, for the caller's organization (2026-12-09).
    if body.provider_code.is_some()
        && let Some(name) = name
    {
        remember_choice(&state, &caller, name, &code).await;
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
    // A13: a recognised format whose check digit is wrong is a warning, never a refusal: the
    // courier is the authority on its numbers.
    let warnings = check_digit_warnings(&row.tracking_number);
    let request_id = row.id;
    let mut answer = json!(TrackingRequestView::for_caller(row, caller.is_admin()));
    // 03 §2.2 rule 6 (DAF Phase 9): a new lookup never drops an open handoff; the reply says
    // that an earlier run of this shipment still needs attention.
    let earlier: i64 = sqlx::query_scalar(
        // Only runs started while the caller was already waiting on the shipment (never
        // another user's), and only those the monitor handed over and nothing settled.
        "SELECT count(*) FROM tracking_jobs j
           JOIN tracking_requests r ON r.shipment_id = j.shipment_id
           JOIN daf_handoff_state s ON s.job_id = j.id
          WHERE r.id = $1 AND j.run_state = 'agent_review_required'
            AND NOT s.superseded AND NOT s.escalated
            AND s.disposition IS DISTINCT FROM 'delivered'
            AND EXISTS (SELECT 1 FROM tracking_requests mine
                         WHERE mine.shipment_id = j.shipment_id AND mine.user_id = $2
                           AND mine.created_at <= j.created_at)",
    )
    .bind(request_id)
    .bind(caller.user_id)
    .fetch_one(&state.pool)
    .await?;
    if earlier > 0 {
        answer["earlier_runs"] = json!({
            "open": earlier,
            "message": if earlier == 1 {
                "One earlier run still needs attention.".to_string()
            } else {
                format!("{earlier} earlier runs still need attention.")
            },
        });
    }
    if !warnings.is_empty() {
        answer["warnings"] = json!(warnings);
    }
    if !intake.secrets.is_empty() {
        // Names only: a value is never sent back.
        answer["secrets_held"] = json!(intake.secrets.keys().collect::<Vec<_>>());
    }
    if !extra_requests.is_empty() {
        answer["extra_requests"] = json!(extra_requests);
    }
    Ok((status, Json(answer)).into_response())
}

/// The warnings about a stored number (A13): a UPU, UPS, container or air waybill number
/// whose check digit does not match.
fn check_digit_warnings(number: &str) -> Vec<serde_json::Value> {
    use crate::domain::number_kinds;
    match number_kinds::recognise(number) {
        Some(kind) if !number_kinds::check_digit_ok(kind, number) => vec![json!({
            "code": "check_digit",
            "message": format!(
                "the check digit of this {} does not match: check the number for a typo",
                number_kinds::family_noun(kind)
            ),
        })],
        _ => Vec::new(),
    }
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
          WHERE r.id = $1 AND r.user_id = $2 AND r.status = 'active' AND s.inputs IS NULL",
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
        released = crate::services::credentials::release_if_trusted(
            &mut tx,
            provider_id,
            Some(organization),
        )
        .await?;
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
    new_courier: bool,
    intake: &intake::Intake,
) -> Result<(String, bool), ApiError> {
    let typed = intake::normalise(name);
    {
        let mut conn = state.pool.acquire().await?;
        match intake::match_courier(&mut conn, &typed, caller).await? {
            Match::Known(code) => return Ok((code, false)),
            Match::Suggest(candidates) if !new_courier => {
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
    if !new_courier {
        // A courier of exactly this name that a request joins (another organization's being
        // built, or one without online tracking) is joined without asking, as before.
        if let Some(joined) = joinable_by_name(state, caller, name, &typed).await? {
            return Ok((joined, true));
        }
        // Nothing is started on a name nobody knows until the caller says it is a new
        // courier (2026-12-09: "Dumy Couer" started a courier of its own, unasked).
        let shown: String = crate::text::shown(name).chars().take(200).collect();
        return Err(ApiError::ConflictWith {
            code: "unknown_courier",
            message: format!(
                "No courier named {shown} is known yet. Add it as a new courier? \
                 (send new_courier: true)"
            ),
            details: json!({ "name": shown }),
        });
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
        // The name, status, switch and adder of the courier holding the code, and whether the
        // typed name is one of its aliases (a name it was added or joined by).
        let taken: Option<(String, String, bool, Option<uuid::Uuid>, bool)> = sqlx::query_as(
            "SELECT p.name, p.status, p.enabled, p.added_by_organization,
                    EXISTS (SELECT 1 FROM provider_aliases a
                             WHERE a.provider_id = p.id AND a.normalized = $2) AS alias
               FROM providers p
              WHERE p.code = $1
             UNION ALL
             SELECT '', 'adapter', false, NULL, false FROM adapters a
              WHERE a.key = $1 AND NOT EXISTS (SELECT 1 FROM providers q WHERE q.code = $1)
             LIMIT 1",
        )
        .bind(&code)
        .bind(&typed.key)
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
            Some((existing, status, enabled, by, _))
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
            Some((existing, status, enabled, _, alias))
                if enabled
                    && status == "no_online_tracking"
                    && !typed.key.is_empty()
                    && (alias || intake::normalise(&existing).key == typed.key) =>
            {
                // A courier of this very name was found to have no online tracking (D9): the
                // request joins it and is answered so at once, instead of a second search and
                // build for the same courier. Only on the exact name or one of its aliases:
                // it is never offered as a "did you mean" to another organization.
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

/// Remembers that the caller picked courier `code` for the typed `name` from a "did you mean"
/// (`intake::remember_choice`). A failure is logged, never the caller's problem.
async fn remember_choice(state: &AppState, caller: &Caller, name: &str, code: &str) {
    let typed = intake::normalise(name);
    let stored = async {
        let mut conn = state.pool.acquire().await?;
        intake::remember_choice(&mut conn, &typed, caller, code).await
    }
    .await;
    match stored {
        Ok(true) => tracing::info!(provider = %code, "a spelling picked from a list is remembered"),
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, "a picked spelling could not be remembered"),
    }
}

/// The courier a name joins without starting one: one of exactly this name (its plain code)
/// that another organization is building, or that has no online tracking (by its name or one
/// of its aliases). The same rules as the code loop of [`by_name`].
async fn joinable_by_name(
    state: &AppState,
    caller: &Caller,
    name: &str,
    typed: &intake::Normalised,
) -> Result<Option<String>, ApiError> {
    let Some(code) = (if typed.non_latin {
        None
    } else {
        onboarding::code_from_name(name)
    }) else {
        return Ok(None);
    };
    let taken: Option<(String, String, bool, Option<uuid::Uuid>, bool)> = sqlx::query_as(
        "SELECT p.name, p.status, p.enabled, p.added_by_organization,
                EXISTS (SELECT 1 FROM provider_aliases a
                         WHERE a.provider_id = p.id AND a.normalized = $2) AS alias
           FROM providers p
          WHERE p.code = $1",
    )
    .bind(&code)
    .bind(&typed.key)
    .fetch_optional(&state.pool)
    .await?;
    let joins = match taken {
        Some((existing, status, enabled, by, alias)) => {
            enabled
                && !typed.key.is_empty()
                && ((status == "building"
                    && !caller.is_admin()
                    && by.is_some()
                    && by != caller.organization_id
                    && intake::normalise(&existing).key == typed.key)
                    || (status == "no_online_tracking"
                        && (alias || intake::normalise(&existing).key == typed.key)))
        }
        None => false,
    };
    Ok(joins.then_some(code))
}

/// POST /v1/couriers/find `{"provider_name": "..."}` (Phase 9, 2.2): a user gives a courier's
/// name and no number. The courier is matched as a tracking request would match it (or a
/// "did you mean" answered, 300), or started: its site is searched for, and nothing is built
/// until a number arrives. No shipment is made. The answer says where it stands in plain words.
pub async fn find_courier(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<FindCourierBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let name = body.provider_name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(ApiError::validation("provider_name", "1 to 200 characters"));
    }
    if intake::looks_like_key(name) {
        return Err(ApiError::validation(
            "provider_name",
            intake::KEY_IN_PLAIN_FIELD,
        ));
    }
    let code = match body.provider_code.as_deref().map(str::trim) {
        // Picked from a "did you mean" (2026-12-09): remembered for the typed name, and its
        // state answered as `GET /v1/couriers/find?code=` would.
        Some(code) => {
            if !is_valid_provider_code(code) || !visible_code(&state, &caller, code).await? {
                return Err(ApiError::NotFound("provider"));
            }
            remember_choice(&state, &caller, name, code).await;
            code.to_string()
        }
        None => {
            by_name(
                &state,
                &caller,
                name,
                body.new_courier,
                &intake::Intake::default(),
            )
            .await?
            .0
        }
    };
    courier_state(&state, &caller, &code)
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound("provider"))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindCourierBody {
    provider_name: String,
    /// The caller saw `did_you_mean` and says the courier is another one.
    #[serde(default)]
    new_courier: bool,
    /// The caller saw `did_you_mean` and picked this courier (2026-12-09).
    #[serde(default)]
    provider_code: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindCourierQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// GET /v1/couriers/find?code=<code> or ?name=<name>: how a courier stands, read-only (the
/// `courier track "<name>"` command asks again while it is looked for). By code, only a
/// courier the caller sees; by name, the one the name matches, or a courier of exactly that
/// name another organization started (which a request would join). Nothing is started here.
pub async fn find_courier_state(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiQuery(query): super::ApiQuery<FindCourierQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let code = match (query.code.as_deref(), query.name.as_deref().map(str::trim)) {
        (Some(code), None) if is_valid_provider_code(code) => {
            if !visible_code(&state, &caller, code).await? {
                return Err(ApiError::NotFound("provider"));
            }
            code.to_string()
        }
        (None, Some(name)) if !name.is_empty() && name.chars().count() <= 200 => {
            let typed = intake::normalise(name);
            let mut conn = state.pool.acquire().await?;
            match intake::match_courier(&mut conn, &typed, &caller).await? {
                Match::Known(code) => code,
                _ => {
                    // A courier of exactly this name being built, or found to have no online
                    // tracking, by another organization: the one a request would join.
                    let joined: Option<(String, String)> = sqlx::query_as(
                        "SELECT code, name FROM providers
                          WHERE code = $1 AND enabled
                            AND status IN ('building', 'no_online_tracking')",
                    )
                    .bind(onboarding::code_from_name(name).unwrap_or_default())
                    .fetch_optional(&mut *conn)
                    .await?;
                    joined
                        .filter(|(_, existing)| {
                            !typed.key.is_empty() && intake::normalise(existing).key == typed.key
                        })
                        .map(|(code, _)| code)
                        .ok_or(ApiError::NotFound("provider"))?
                }
            }
        }
        _ => {
            return Err(ApiError::validation(
                "code",
                "give either a courier's code or its name",
            ));
        }
    };
    courier_state(&state, &caller, &code)
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound("provider"))
}

/// Whether the caller sees the courier `code` (as `GET /v1/couriers/find?code=` does): a
/// platform admin every one; anyone else one switched on that is live, the platform's, or
/// their organization's.
async fn visible_code(state: &AppState, caller: &Caller, code: &str) -> Result<bool, ApiError> {
    let visible: Option<bool> = sqlx::query_scalar(
        "SELECT $3 OR (p.enabled AND (p.status = 'live' OR p.added_by_organization IS NULL
                                      OR p.added_by_organization = $2))
           FROM providers p WHERE p.code = $1",
    )
    .bind(code)
    .bind(caller.organization_id)
    .bind(caller.is_admin())
    .fetch_optional(&state.pool)
    .await?;
    Ok(visible == Some(true))
}

/// Where a courier stands for someone who gave its name: `ready` (send a number), `found` (its
/// site is known; send a number), `looking`, `no_online_tracking` or `not_available`. Plain
/// words; platform admins also get the backend stage.
async fn courier_state(
    state: &AppState,
    caller: &Caller,
    code: &str,
) -> Result<Option<serde_json::Value>, ApiError> {
    type Row = (String, String, bool, bool, Option<String>, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT p.name, p.status, p.enabled,
                EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id),
                p.discovery, p.hosts[1]
           FROM providers p WHERE p.code = $1",
    )
    .bind(code)
    .fetch_optional(&state.pool)
    .await?;
    let Some((name, status, enabled, has_adapter, discovery, host)) = row else {
        return Ok(None);
    };
    let name = crate::text::shown(&name);
    let (word, site, message, detail) = match (status.as_str(), enabled) {
        (_, false) => (
            "not_available",
            None,
            format!("{name}'s tracking cannot be read right now. Try again later."),
            "switched_off",
        ),
        ("live", true) if has_adapter => (
            "ready",
            host.clone(),
            format!("{name} is ready; send a tracking number to track."),
            "live",
        ),
        ("building", true)
            if discovery.as_deref().is_none_or(|d| d == "approved") && host.is_some() =>
        {
            (
                "found",
                host.clone(),
                format!(
                    "Found {name} ({}); send a tracking number to track.",
                    host.as_deref().unwrap_or_default()
                ),
                "building",
            )
        }
        ("no_online_tracking", true) => (
            "no_online_tracking",
            None,
            format!("{name} has no online tracking. Ask them directly."),
            "no_online_tracking",
        ),
        ("failed", true) => (
            "not_available",
            None,
            format!("{name}'s tracking cannot be read right now. Try again later."),
            "failed",
        ),
        _ => (
            "looking",
            None,
            format!("Looking for {name}'s tracking."),
            match discovery.as_deref() {
                Some("searching") => "searching_site",
                Some("waiting") => "waiting_site_approval",
                _ => "building",
            },
        ),
    };
    let mut answer = json!({ "code": code, "name": name, "state": word, "site": site,
                             "message": message });
    if caller.is_admin() {
        answer["detail_stage"] = json!(detail);
    }
    Ok(Some(answer))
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
        // Every user's requests, with who asked: a platform admin's (2026-12-09), so a
        // request's id can be found from its start (`courier answer 0193a1b2`).
        Some("all") => {
            if !caller.is_admin() {
                return Err(ApiError::Forbidden {
                    code: "platform_admins_only",
                    message: "only a platform admin sees every request",
                });
            }
            tracking::list_all_requests(&state.pool, before, limit + 1).await?
        }
        Some(_) => {
            return Err(ApiError::validation(
                "scope",
                "mine, organization or (platform admins) all",
            ));
        }
    };
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = if has_more {
        rows.last().map(|r| r.id)
    } else {
        None
    };

    let platform_admin = caller.is_admin();
    let items: Vec<TrackingRequestView> = rows
        .into_iter()
        .map(|row| TrackingRequestView::for_caller(row, platform_admin))
        .collect();
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })).into_response())
}

/// GET /v1/tracking-requests/{id} — the caller's own; an organization's admin also reads its
/// users', and a platform admin every one (read-only).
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
    if row.is_none() && caller.is_admin() {
        // A platform admin answers every request's challenges (2026-12-09), so reads every
        // request too.
        row = tracking::find_request_any(&state.pool, id).await?;
    }
    Ok(Json(TrackingRequestView::for_caller(
        row.ok_or(NOT_FOUND)?,
        caller.is_admin(),
    )))
}

/// The shipment behind a request the caller may read: its own, (an organization's admin) one
/// of its users', or (a platform admin) any.
async fn readable_shipment(state: &AppState, caller: &Caller, id: &str) -> Result<Uuid, ApiError> {
    let id = parse_id(id)?;
    if let Some(shipment) =
        tracking::shipment_id_for_request(&state.pool, caller.user_id, id).await?
    {
        return Ok(shipment);
    }
    if caller.is_admin() {
        return tracking::shipment_id_for_any_request(&state.pool, id)
            .await?
            .ok_or(NOT_FOUND);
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

/// GET /v1/tracking-requests/{id}/challenges — the challenges waiting on this request's behalf
/// that the caller may answer (its lookups', and its courier's build's questions), oldest
/// first, and `answered_by_others`: how many more wait that only somebody else may answer (the
/// service's staff). `courier answer <request id>` uses it (2026-12-09). A request the caller
/// may not read is as unknown as one that does not exist.
pub async fn challenges(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let shipment = readable_shipment(&state, &caller, &id).await?;
    let (rows, others) =
        crate::services::interventions::waiting_for_request(&state.pool, caller.user_id, shipment)
            .await?;
    Ok(Json(json!({
        "items": rows.iter().map(super::interventions::view).collect::<Vec<_>>(),
        "answered_by_others": others,
    })))
}

/// GET /v1/tracking-requests/{id}/events — tracking history, oldest first: the courier's
/// events and the updates the request's organization recorded by hand.
pub async fn events(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    super::ApiQuery(params): super::ApiQuery<ListParams>,
) -> Result<Response, ApiError> {
    let shipment_id = readable_shipment(&state, &caller, &id).await?;
    let limit = params.page_size(MAX_PAGE_SIZE, MAX_PAGE_SIZE)?;
    let rows = tracking::list_events(
        &state.pool,
        shipment_id,
        parse_id(&id)?,
        params.id_cursor()?,
        limit + 1,
    )
    .await?;
    Ok(Json(page(rows, limit, |r| json!(r.id), EventView::from)).into_response())
}

/// The statuses a user may record by hand: what a courier can say; UNKNOWN is a note and is
/// recorded by leaving the status out.
const MANUAL_STATUSES: [(&str, ShipmentStatus); 7] = [
    ("CREATED", ShipmentStatus::Created),
    ("PICKED_UP", ShipmentStatus::PickedUp),
    ("IN_TRANSIT", ShipmentStatus::InTransit),
    ("OUT_FOR_DELIVERY", ShipmentStatus::OutForDelivery),
    ("DELIVERED", ShipmentStatus::Delivered),
    ("RETURNED", ShipmentStatus::Returned),
    ("EXCEPTION", ShipmentStatus::Exception),
];

/// The update, checked: plain text without control or direction characters (it is shown on
/// terminals), within the sizes, a known status, and a time given as RFC 3339.
fn manual_update(body: ManualUpdateBody) -> Result<ManualUpdate, ApiError> {
    let plain = |text: &str| !text.chars().any(crate::text::unsafe_to_show);
    let description = body.description.trim();
    if description.is_empty() || description.chars().count() > 2000 {
        return Err(ApiError::validation("description", "1 to 2000 characters"));
    }
    if !plain(description) {
        return Err(ApiError::validation(
            "description",
            "one line of plain text: no line breaks, control or text-direction characters",
        ));
    }
    let status = match body.status.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(given) => Some(
            MANUAL_STATUSES
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(given))
                .map(|(_, status)| *status)
                .ok_or_else(|| {
                    ApiError::validation(
                        "status",
                        "CREATED, PICKED_UP, IN_TRANSIT, OUT_FOR_DELIVERY, DELIVERED, RETURNED \
                         or EXCEPTION; leave it out for a note",
                    )
                })?,
        ),
    };
    let place = body
        .place
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if let Some(place) = place
        && (place.chars().count() > 200 || !plain(place))
    {
        return Err(ApiError::validation(
            "place",
            "at most 200 characters of plain text",
        ));
    }
    let occurred_at = match body.occurred_at.as_deref().map(str::trim) {
        None | Some("") => Timestamp::now(),
        Some(given) => Timestamp::parse_rfc3339(given).map_err(|_| {
            ApiError::validation("occurred_at", "a time such as 2026-12-08T10:00:00Z")
        })?,
    };
    Ok(ManualUpdate {
        description: description.to_string(),
        status,
        place: place.map(str::to_string),
        occurred_at,
    })
}

/// POST /v1/tracking-requests/{id}/updates — records what the courier told the user by phone
/// or at its counter (Phase 7.2): `{"description", "status"?, "place"?, "occurred_at"?}`.
/// The request's owner, or an admin of the owner's organization, may; anyone else gets 404.
/// The update is seen only inside the owner's organization and never changes the shipment
/// others share. 201 with the event; 200 with the existing one when it was recorded before.
pub async fn add_update(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
    ApiJson(body): ApiJson<ManualUpdateBody>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    let update = manual_update(body)?;
    let recorder = Recorder {
        user_id: caller.user_id,
        organization_id: caller.organization_id,
        org_admin: caller.role == Role::OrgAdmin,
    };
    let (status, event_id) = match events::record_manual(&state.pool, recorder, id, &update).await?
    {
        RecordedManual::New(event) => (StatusCode::CREATED, event),
        RecordedManual::Existing(event) => (StatusCode::OK, event),
        RecordedManual::NotFound => return Err(NOT_FOUND),
        RecordedManual::RequestNotActive => {
            return Err(ApiError::Conflict {
                code: "request_not_active",
                message: "this tracking request was cancelled; updates are recorded for active \
                          requests only",
            });
        }
        RecordedManual::ShipmentArchived => {
            return Err(DispatchError::ShipmentArchived.into());
        }
        RecordedManual::TooMany => {
            return Err(ApiError::Conflict {
                code: "too_many_updates",
                message: "this request holds 500 updates recorded by hand, the most it may",
            });
        }
        RecordedManual::OutOfRange => {
            return Err(ApiError::validation(
                "occurred_at",
                "not more than a day ahead, nor more than a year before the request",
            ));
        }
    };
    let event = tracking::event_by_id(&state.pool, event_id)
        .await?
        .ok_or(NOT_FOUND)?;
    tracing::info!(request_id = %id, %event_id, "an update was recorded by hand");
    Ok((status, Json(EventView::from(event))).into_response())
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

#[derive(serde::Deserialize)]
pub struct RefreshQuery {
    #[serde(default)]
    details: bool,
}

/// POST /v1/tracking-requests/{id}/refresh — an explicit, user-initiated lookup.
///
/// - 202 `result: "job_created"`        a new lookup job was created
/// - 200 `result: "job_already_active"` a lookup was already running; that job is returned
/// - 409 `shipment_archived`            the shipment is a closed generation of its number
///
/// `shipment_terminal` tells the client the shipment was DELIVERED or RETURNED when it asked.
/// Refreshing does not change the shipment status; only a processed provider result does.
///
/// `?details=true` (2026-12-10): the lookup also fetches the more the courier shows after the
/// customer's own details (`more_details` of the request), asking the caller for them, one
/// step at a time. 409 `no_more_details` where the courier shows nothing more, 409
/// `lookup_running` while another lookup of the number runs, 409 `details_limit` after five
/// within an hour.
pub async fn refresh(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(CorrelationId(correlation_id)): Extension<CorrelationId>,
    super::ApiPath(id): super::ApiPath<String>,
    super::ApiQuery(query): super::ApiQuery<RefreshQuery>,
) -> Result<Response, ApiError> {
    let request_id = parse_id(&id)?;
    // DAF Phase 3 (M6): the kill switch is checked at entry (the caller's own request only;
    // anything else is left to `dispatch::refresh`, which answers "not found").
    {
        let mut conn = state.pool.acquire().await?;
        let code: Option<String> = sqlx::query_scalar(
            "SELECT p.code FROM tracking_requests r
               JOIN shipments s ON s.id = r.shipment_id
               JOIN providers p ON p.id = s.provider_id
              WHERE r.id = $1 AND r.user_id = $2",
        )
        .bind(request_id)
        .bind(caller.user_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(code) = code
            && crate::services::kill_switch::paused(&mut conn, &code)
                .await?
                .is_some()
        {
            return Err(ApiError::Paused);
        }
    }
    let refreshed = dispatch::refresh(
        &state.pool,
        caller.user_id,
        request_id,
        correlation_id,
        query.details,
    )
    .await?;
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

/// DELETE /v1/tracking-requests/{id} — cancels the caller's subscription, or (an organization's
/// admin) a colleague's (Phase 9, A23).
pub async fn cancel(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(id): super::ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    let admin_of = caller
        .organization_id
        .filter(|_| caller.role == crate::db::api_keys::Role::OrgAdmin);
    if tracking::cancel_request_as(&state.pool, caller.user_id, admin_of, parse_id(&id)?).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(NOT_FOUND)
    }
}
