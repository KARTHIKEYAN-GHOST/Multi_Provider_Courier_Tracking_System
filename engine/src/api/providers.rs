//! `/v1/providers`: the couriers, and adding one that has no adapter yet (Phase 12).
//!
//! An organization's admin or a platform admin may add a courier, by its name alone if its
//! tracking address is not known: its site is then searched for, and a platform admin approves
//! it (`/v1/providers/{code}/discovery`, Phase 1). Its adapter is then built by the AI repair service;
//! tracking requests for it are accepted and wait until it is ready. A login given here is
//! stored encrypted as the caller's organization's own (an admin's: the platform's) and is
//! never returned by any endpoint.

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api::ApiJson,
    db,
    error::ApiError,
    services::{
        api_keys::Caller,
        credentials::{self, CredentialError, SecretFields},
        discovery::{self, Decider, DiscoveryError, HostError, HostUse, Rejected},
        onboarding::{self, Adder, NewCourier, OnboardError},
    },
    state::AppState,
};

/// GET /v1/providers: the couriers the caller may use or wait for, by code, a page at a time
/// (`limit`, and `cursor`: the code of the previous page's last). A courier another
/// organization is still building (or failed to build) is not shown (bug fixes 4c4).
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiQuery(params): super::ApiQuery<super::dto::ListParams>,
) -> Result<Json<Value>, ApiError> {
    let limit = params.page_size(super::MAX_LIST_PAGE, super::MAX_LIST_PAGE)?;
    let rows = db::providers::list_visible(
        &state.pool,
        caller.organization_id,
        caller.is_admin(),
        params.text_cursor()?,
        limit + 1,
    )
    .await?;
    Ok(Json(super::dto::page(
        rows,
        limit,
        |r| json!(r.code),
        |r| r,
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddBody {
    code: Option<String>,
    name: String,
    /// Usually left out: whether the courier has an API or a website is for the AI to find
    /// out. `api` or `scrape` if the caller happens to know.
    #[serde(default)]
    method: Option<String>,
    /// Left out: the courier's site is searched for and approved by a platform admin first.
    #[serde(default)]
    tracking_url: Option<String>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    notes: String,
    /// No longer used (Phase 13: no permission is recorded); accepted so that older
    /// callers still work.
    #[serde(default, rename = "permitted")]
    _permitted: Option<bool>,
    #[serde(default)]
    needs_login: bool,
    login: Option<SecretFields>,
    sample: Option<String>,
}

fn adder(caller: &Caller) -> Adder {
    Adder {
        user_id: Some(caller.user_id),
        organization_id: caller.organization_id,
        is_admin: caller.is_admin(),
    }
}

impl From<OnboardError> for ApiError {
    fn from(error: OnboardError) -> Self {
        match error {
            OnboardError::Invalid(problem) => {
                let field = problem.split(':').next().unwrap_or("body");
                ApiError::validation(field, problem)
            }
            OnboardError::Exists(_) => ApiError::Conflict {
                code: "provider_exists",
                message: "a courier with this code exists already",
            },
            OnboardError::NoMasterKey => ApiError::Unavailable("credential store"),
            OnboardError::Credential(error) => error.into(),
            OnboardError::Database(error) => error.into(),
        }
    }
}

impl From<CredentialError> for ApiError {
    fn from(error: CredentialError) -> Self {
        match error {
            CredentialError::UnknownProvider => ApiError::NotFound("provider"),
            CredentialError::Database(error) => error.into(),
            // Field names or sizes only; a secret value is never part of the message.
            CredentialError::OnlyAnOrganizations => ApiError::Conflict {
                code: "login_for_everybody_not_taken",
                message: "this task asks each person to sign in, so it takes no login for everybody: an organization's admin stores the organization's own",
            },
            CredentialError::InvalidSecret(problem) => ApiError::validation("login", problem),
            CredentialError::InvalidLabel(problem) => ApiError::validation("label", problem),
            CredentialError::Crypto(_) => {
                ApiError::Internal(anyhow::anyhow!("credential encryption failed"))
            }
        }
    }
}

/// POST /v1/providers: adds a courier; its adapter is built by itself. Only a platform admin
/// or an organization's admin may: every organization shares the courier, and its adder
/// chooses its address and hosts (bug fixes 4c1; decided by the owner).
pub async fn add(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    ApiJson(body): ApiJson<AddBody>,
) -> Result<Response, ApiError> {
    if !caller.may_add_couriers() {
        return Err(ApiError::Forbidden {
            code: "not_allowed_to_add_couriers",
            message: "only an organization's admin may add a courier; ask yours",
        });
    }
    let added = onboarding::add_courier(
        &state.pool,
        state.secrets.as_deref(),
        adder(&caller),
        NewCourier {
            code: body.code,
            name: body.name,
            method: body.method,
            tracking_url: body.tracking_url.unwrap_or_default(),
            hosts: body.hosts,
            notes: body.notes,
            needs_login: body.needs_login,
            login: body.login,
            sample: body.sample,
            site_link: None,
        },
    )
    .await?;
    let mut body = json!({ "code": added.code, "status": "building" });
    if added.discovery {
        // Only then: the answer for a courier added with its address is as before.
        body["discovery"] = json!("searching");
    }
    Ok((StatusCode::ACCEPTED, Json(body)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginBody {
    login: SecretFields,
    label: Option<String>,
    /// When the login stops working (RFC 3339, A22): the organization is warned 7 days before.
    #[serde(default)]
    expires_at: Option<String>,
}

/// GET /v1/logins (DAF Phase 18): the logins stored now, and never a value: an organization's
/// admin sees the organization's own, a platform admin all of them.
pub async fn list_logins(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    if !caller.may_manage_logins() {
        return Err(ApiError::Forbidden {
            code: "not_allowed_to_manage_logins",
            message: "only an organization's admin may see its stored logins; ask yours",
        });
    }
    let organization = match (caller.is_admin(), caller.organization_id) {
        (true, _) => None,
        (false, Some(own)) => Some(own),
        // Never "all of them" for somebody without an organization.
        (false, None) => return Ok(Json(json!({ "items": [] }))),
    };
    let items: Vec<Value> = credentials::logins(&state.pool, organization)
        .await?
        .iter()
        .map(|login| {
            json!({
                "ref": format!("secret://{}/login", login.code),
                "code": login.code,
                "name": login.name,
                "task": login.kind == "task",
                "label": login.label,
                "organization": login.organization,
                // Whether the caller may replace it or take it back.
                "yours": login.organization.is_none() == caller.is_admin(),
                "state": login.state,
                "stored_at": login.stored_at,
                "stored_by": login.stored_by,
                "last_used_at": login.last_used_at,
                "expires_at": login.expires_at,
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// PUT /v1/providers/{code}/login: stores the caller's organization's own login for a courier
/// (an admin's: the platform's login), replacing the previous one.
pub async fn set_login(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<LoginBody>,
) -> Result<StatusCode, ApiError> {
    if !caller.may_manage_logins() {
        return Err(ApiError::Forbidden {
            code: "not_allowed_to_manage_logins",
            message: "only an organization's admin may store or take back its courier login; ask yours",
        });
    }
    // No courier's code holds a NUL; PostgreSQL would refuse it with a 500 (bug fixes 4c2b).
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    // A courier the caller does not see (switched off, or another organization's being built)
    // is as unknown as one that does not exist, and takes no login (bug fixes 4c4). A platform
    // admin may prepare one.
    if !caller.is_admin()
        && !db::providers::is_visible(&state.pool, &code, caller.organization_id).await?
    {
        return Err(ApiError::NotFound("provider"));
    }
    let Some(store) = state.secrets.as_deref() else {
        return Err(ApiError::Unavailable("credential store"));
    };
    let organization = if caller.is_admin() {
        None
    } else {
        caller.organization_id
    };
    let actor = if caller.is_admin() { "admin" } else { "user" };
    // Checked where it is stored (`credentials::validate_label`), as from the command line.
    let label = body.label.unwrap_or_else(|| "login".into());
    let expires_at = match body.expires_at.as_deref() {
        None => None,
        Some(text) => {
            let at = crate::timestamp::Timestamp::parse_rfc3339(text).map_err(|_| {
                ApiError::validation(
                    "expires_at",
                    "an RFC 3339 time, such as 2027-01-31T00:00:00Z",
                )
            })?;
            credentials::check_expiry(at).map_err(|why| ApiError::validation("expires_at", why))?;
            Some(at)
        }
    };
    let credential_id = credentials::set_credential_for(
        &state.pool,
        store,
        &code,
        &label,
        &body.login,
        organization,
        credentials::Actor {
            kind: actor,
            user_id: Some(caller.user_id),
        },
    )
    .await?;
    if expires_at.is_some() {
        credentials::set_expiry(&state.pool, credential_id, expires_at).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /v1/providers/{code}/login: takes back the caller's organization's own login (an
/// admin's: the platform's); see `credentials::revoke_credential_for`. 404 if there is none in use
/// (bug fixes 4c1: it could be stored but not taken back).
pub async fn revoke_login(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    if !caller.may_manage_logins() {
        return Err(ApiError::Forbidden {
            code: "not_allowed_to_manage_logins",
            message: "only an organization's admin may store or take back its courier login; ask yours",
        });
    }
    // No courier's code holds a NUL; PostgreSQL would refuse it with a 500 (bug fixes 4c2b).
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let organization = if caller.is_admin() {
        None
    } else {
        caller.organization_id
    };
    let actor = if caller.is_admin() { "admin" } else { "user" };
    // A courier that does not exist answers 404 `provider` from here.
    let revoked = credentials::revoke_credential_for(
        &state.pool,
        &code,
        organization,
        credentials::Actor {
            kind: actor,
            user_id: Some(caller.user_id),
        },
    )
    .await?;
    if revoked {
        // Its own login is always taken back, the courier switched off or not.
        Ok(StatusCode::NO_CONTENT)
    } else if caller.is_admin()
        || db::providers::is_visible(&state.pool, &code, caller.organization_id).await?
    {
        Err(ApiError::NotFound("login"))
    } else {
        // "No login" would tell that the courier exists (bug fixes 4c4).
        Err(ApiError::NotFound("provider"))
    }
}

pub(crate) fn platform_admin_only(caller: &Caller) -> Result<(), ApiError> {
    if caller.is_admin() {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "platform_admin_only",
            message: "only a platform admin approves the site of a courier",
        })
    }
}

impl From<DiscoveryError> for ApiError {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Invalid(problem) => {
                let field = problem.split(':').next().unwrap_or("body");
                ApiError::validation(field, problem)
            }
            DiscoveryError::NotWaiting => ApiError::Conflict {
                code: "not_waiting_for_approval",
                message: "this courier is not waiting for its site to be approved",
            },
            DiscoveryError::NoTask => ApiError::NotFound("repair task"),
            DiscoveryError::NothingToConfirm => ApiError::Conflict {
                code: "nothing_to_confirm",
                message: "this courier has no site in use to confirm; approve its waiting site \
                          instead",
            },
            DiscoveryError::NoCredentialStore => ApiError::Unavailable("credential store"),
            DiscoveryError::Database(error) => error.into(),
        }
    }
}

/// GET /v1/providers/{code}/discovery: how the search for a courier's site stands, with what
/// the checks saw (platform admins). The evidence was read from search results and the
/// courier's own page: it is shown as data, never as advice.
pub async fn discovery_view(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let view = discovery::view(&state.pool, &code)
        .await?
        .ok_or(ApiError::NotFound("provider"))?;
    Ok(Json(json!(view)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveBody {
    /// The admin's own address instead of the one found.
    #[serde(default)]
    tracking_url: Option<String>,
}

/// POST /v1/providers/{code}/discovery/approve: the found site (or the admin's own
/// `tracking_url`) becomes the courier's tracking address and only host; its adapter is built.
pub async fn discovery_approve(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<ApproveBody>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let own = body
        .tracking_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let approved = discovery::approve(
        &state.pool,
        state.secrets.as_deref(),
        &code,
        Decider {
            user_id: Some(caller.user_id),
        },
        own,
    )
    .await?;
    let mut answer = json!({ "code": code, "discovery": "approved", "site_approved_by": "admin",
                             "host": approved.host, "domain": approved.domain });
    if approved.domain.is_none() {
        answer["note"] = json!(discovery::EXACT_HOST_ONLY);
    }
    Ok(Json(answer))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectBody {
    #[serde(default)]
    reason: Option<String>,
}

/// POST /v1/providers/{code}/discovery/reject: the found site is not the courier's; its host
/// is never proposed again and the search starts over (after three, the courier fails).
pub async fn discovery_reject(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<RejectBody>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let outcome = discovery::reject(
        &state.pool,
        &code,
        Decider {
            user_id: Some(caller.user_id),
        },
        body.reason.as_deref(),
    )
    .await?;
    Ok(Json(match outcome {
        Rejected::SearchingAgain => {
            json!({ "code": code, "status": "building", "discovery": "searching" })
        }
        Rejected::Failed => {
            json!({ "code": code, "status": "failed", "build_failure": discovery::REJECTED_FAILURE })
        }
        Rejected::NextCandidate => {
            json!({ "code": code, "discovery": "approved", "next_candidate": true })
        }
        Rejected::SwitchedOff => {
            json!({ "code": code, "enabled": false, "switched_off": true })
        }
    }))
}

/// GET /v1/discoveries: every courier whose site is searched for or waits for a platform
/// admin, and those whose held secrets wait for a confirmation (platform admins; the
/// `courier approve` command reads it). Evidence is untrusted text, shown as data.
pub async fn discoveries(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    let items = discovery::pending(&state.pool).await?;
    Ok(Json(json!({ "items": items })))
}

/// POST /v1/providers/{code}/discovery/confirm: a platform admin confirms the site a courier
/// is reached at (its adder's address, or one approved automatically), which releases the
/// secrets requesters gave for it (Phase 3).
pub async fn discovery_confirm(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let released = discovery::confirm(
        &state.pool,
        &code,
        Decider {
            user_id: Some(caller.user_id),
        },
    )
    .await?;
    Ok(Json(
        json!({ "code": code, "site_approved_by": "admin", "held_secrets_released": released }),
    ))
}

impl From<HostError> for ApiError {
    fn from(error: HostError) -> Self {
        match error {
            HostError::NotWaiting => ApiError::Conflict {
                code: "no_host_waiting",
                message: "no host of this courier waits for approval",
            },
            HostError::Invalid(problem) => {
                let field = problem.split(':').next().unwrap_or("body");
                ApiError::validation(field, problem)
            }
            HostError::Database(error) => error.into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostBody {
    host: String,
    /// `doc` (read once as plain text; the default) or `api` (one of the courier's hosts).
    #[serde(default, rename = "as")]
    use_as: Option<String>,
}

/// POST /v1/providers/{code}/hosts/approve: a platform admin lets in the host waiting for a
/// courier (Phase 6, M6), exactly as it waits. `doc`: the AI may read it once as plain text,
/// never with a secret; `api` (only a host the AI asked for): it becomes one of the courier's
/// hosts, which its login may be sent to. Checked here, on the server, never by the client.
pub async fn approve_host(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<HostBody>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let use_as = match body.use_as.as_deref().unwrap_or("doc") {
        "doc" => HostUse::Doc,
        "api" => HostUse::Api,
        _ => return Err(ApiError::validation("as", "doc or api")),
    };
    discovery::approve_host(
        &state.pool,
        &code,
        Decider {
            user_id: Some(caller.user_id),
        },
        &body.host,
        use_as,
    )
    .await?;
    Ok(Json(
        json!({ "code": code, "host": body.host.trim().to_ascii_lowercase(),
                    "as": if use_as == HostUse::Doc { "doc" } else { "api" } }),
    ))
}

/// POST /v1/providers/{code}/hosts/reject: the waiting host is not let in. A host the AI
/// asked for fails the courier's build with a plain reason.
pub async fn reject_host(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    platform_admin_only(&caller)?;
    if code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    discovery::reject_host(
        &state.pool,
        &code,
        Decider {
            user_id: Some(caller.user_id),
        },
    )
    .await?;
    Ok(Json(json!({ "code": code, "rejected": true })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoTrackingBody {
    #[serde(default)]
    reason: Option<String>,
}

/// One courier as a platform admin sees it after acting on it.
#[derive(serde::Serialize, sqlx::FromRow)]
struct AdminView {
    code: String,
    name: String,
    status: String,
    no_tracking_reason: Option<String>,
    recheck_at: Option<crate::timestamp::Timestamp>,
    build_round: i32,
    next_round_at: Option<crate::timestamp::Timestamp>,
}

/// The view of one courier a platform admin acted on: as `GET /v1/providers` shows it to them.
async fn admin_view(state: &AppState, code: &str) -> Result<Value, ApiError> {
    let row: Option<AdminView> = sqlx::query_as(
        "SELECT code, name, status, no_tracking_reason, recheck_at, build_round, next_round_at
           FROM providers WHERE code = $1",
    )
    .bind(code)
    .fetch_optional(&state.pool)
    .await?;
    Ok(json!(row.ok_or(ApiError::NotFound("provider"))?))
}

/// POST /v1/providers/{code}/no-tracking: a platform admin says the courier has no online
/// tracking (Phase 7.1), from 'building' (its open tasks end), 'failed', or
/// 'no_online_tracking' (the reason is updated). Its users are told plainly, nothing is built,
/// and it is looked at again after the re-check wait. A courier with an adapter: 409. Anyone
/// else gets 404, as if the route did not exist.
pub async fn mark_no_tracking(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
    ApiJson(body): ApiJson<NoTrackingBody>,
) -> Result<Json<Value>, ApiError> {
    if !caller.is_admin() || code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    let reason = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > 500 || r.chars().any(crate::text::unsafe_to_show))
    {
        return Err(ApiError::validation(
            "reason",
            "at most 500 characters of plain text, on one line",
        ));
    }
    match onboarding::mark_no_tracking_by_admin(&state.pool, &code, reason, Some(caller.user_id))
        .await?
    {
        onboarding::AdminMarked::Marked => Ok(Json(admin_view(&state, &code).await?)),
        onboarding::AdminMarked::Unknown => Err(ApiError::NotFound("provider")),
        onboarding::AdminMarked::HasAdapter => Err(ApiError::Conflict {
            code: "courier_has_adapter",
            message: "this courier has an adapter (or is live): switch it off first",
        }),
    }
}

/// POST /v1/providers/{code}/retry: a platform admin starts a failed courier's build again
/// (a new round, automatic rounds counted from one), or looks at a courier with no online
/// tracking again at once. 409 `not_failed`, or `adapter_merged_not_deployed` when its adapter
/// waits to be deployed (a second build would make a second adapter). Others get 404.
pub async fn retry(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    super::ApiPath(code): super::ApiPath<String>,
) -> Result<Json<Value>, ApiError> {
    if !caller.is_admin() || code.contains('\0') {
        return Err(ApiError::NotFound("provider"));
    }
    match onboarding::retry_provider(&state.pool, &code).await? {
        onboarding::Retried::Started => Ok(Json(json!({ "code": code, "status": "building" }))),
        onboarding::Retried::NotFailed => Err(ApiError::Conflict {
            code: "not_failed",
            message: "no courier with this code is failed or without online tracking",
        }),
        onboarding::Retried::MergedNotDeployed => Err(ApiError::Conflict {
            code: "adapter_merged_not_deployed",
            message: onboarding::MERGED_NOT_DEPLOYED,
        }),
    }
}
