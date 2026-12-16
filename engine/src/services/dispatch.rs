//! Creating tracking requests and jobs.
//!
//! Everything a request creates — shipment, subscription, job, attempt and the outgoing
//! `job.track` message — is written in ONE transaction. Concurrent requests for the same
//! shipment are serialized by a row lock on the shipment, and three partial unique indexes
//! are the final guard against duplicates:
//!   - `ux_shipments_active`          one active shipment per (provider, number, scope)
//!   - `ux_tracking_requests_active`  one active subscription per (user, shipment)
//!   - `ux_tracking_jobs_one_active`  one non-terminal job per shipment

use crate::timestamp::Timestamp;
use sqlx::{PgConnection, PgPool};
use time::Duration;
use uuid::Uuid;

use super::credentials::{self, CredentialError, PgSecretStore, SecretFields};
use crate::db::{
    self,
    providers::DispatchTarget,
    tracking::{self, NewJob},
};
use crate::domain::{JobTrigger, ShipmentStatus, tracking_number};
use crate::messaging::{
    contracts::{Envelope, JOB_TRACK, JobTrack},
    outbox, routing,
};

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("unknown provider")]
    UnknownProvider,
    #[error("invalid tracking number: {0}")]
    InvalidTrackingNumber(&'static str),
    #[error("tracking request not found")]
    RequestNotFound,
    #[error("shipment is archived")]
    ShipmentArchived,
    #[error("provider is not available")]
    ProviderUnavailable,
    #[error("the courier refused the stored login")]
    LoginRefused,
    /// The courier needs a login and the caller's organization has none (nor the platform):
    /// the request is kept, and starts once one is given (Phase 6). It was lost before.
    #[error("the courier needs a login")]
    NeedsLogin {
        request_id: Uuid,
        kinds: Vec<String>,
    },
    #[error("the provider's adapter is being repaired")]
    UnderRepair,
    /// More details were asked for, but the courier shows nothing more (2026-12-10).
    #[error("the courier shows no more details")]
    NoMoreDetails,
    /// More details were asked for too often (each may make the courier text the customer).
    #[error("too many details lookups")]
    DetailsLimit,
    /// More details were asked for while a lookup of the shipment runs: asked again after it.
    #[error("a lookup is running")]
    LookupRunning,
    #[error("the provider's adapter is being built")]
    AdapterBeingBuilt,
    #[error("no adapter could be built for the provider")]
    AdapterBuildFailed,
    /// The courier has no online tracking (Phase 7.1): there is nothing to look up.
    #[error("the courier has no online tracking")]
    NoOnlineTracking,
    /// The courier's site is not answering and its breaker is open (A17).
    #[error("could not reach {name}; trying again at {until}")]
    CourierUnreachable { name: String, until: Timestamp },
    /// Secrets were given, but the Engine has no CREDENTIAL_MASTER_KEY to store them with.
    #[error("secrets cannot be stored: no credential store")]
    NoCredentialStore,
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Clone, Copy)]
pub struct NewTrackingRequest<'a> {
    pub user_id: Uuid,
    /// The caller's organization (`None` for an admin): its own login, if it has one for the
    /// provider, is used, and such lookups are shared only inside the organization.
    pub organization_id: Option<Uuid>,
    /// A platform admin: sees every courier switched on, another organization's being built
    /// too (bug fixes 4c4).
    pub sees_everything: bool,
    /// The request named, by its name, another organization's courier still being built: it
    /// waits on it (Phase 3, the owner's decision) instead of a second one being built.
    pub join_building: bool,
    pub provider_code: &'a str,
    pub tracking_number: &'a str,
    pub reference: Option<&'a str>,
    pub correlation_id: Uuid,
    /// What the requester typed as secrets (Phase 3): stored encrypted and held, in the same
    /// transaction as the request, before the shipment's scope is chosen.
    pub held: Option<&'a SecretFields>,
    pub store: Option<&'a PgSecretStore>,
}

#[derive(Debug)]
pub struct Subscribed {
    pub request_id: Uuid,
    /// False when the caller already had an active subscription to this shipment.
    pub created: bool,
    /// Set when this call created a new job.
    pub job_id: Option<Uuid>,
}

/// Subscribes the caller to a shipment, creating the shipment and a lookup job when needed.
pub async fn create_tracking_request(
    pool: &PgPool,
    input: &NewTrackingRequest<'_>,
) -> Result<Subscribed, DispatchError> {
    let parsed = tracking_number::parse(input.tracking_number)
        .map_err(DispatchError::InvalidTrackingNumber)?;

    // The shipment row lock makes a unique violation very unlikely, but the indexes are the
    // authority. If one still fires, the conflicting row is committed by now, so a single
    // retry finds it. A violation must never reach the client as a 500.
    match try_create(pool, input, &parsed).await {
        Err(DispatchError::Database(e)) if db::is_unique_violation(&e) => {
            tracing::warn!(error = %e, "unique violation while creating tracking request; retrying once");
            try_create(pool, input, &parsed).await
        }
        other => other,
    }
}

async fn try_create(
    pool: &PgPool,
    input: &NewTrackingRequest<'_>,
    parsed: &tracking_number::Parsed,
) -> Result<Subscribed, DispatchError> {
    let number = parsed.number.as_str();
    let mut tx = pool.begin().await?;
    let number_type = phone_unless_examples(
        &mut tx,
        input.provider_code,
        number,
        parsed.number_type.map(tracking_number::NumberType::as_str),
    )
    .await?;

    let Some(target) = db::providers::dispatch_target_by_code(&mut tx, input.provider_code).await?
    else {
        // No adapter (yet). A courier whose adapter is being built accepts the request; the
        // lookup starts by itself once the adapter is live.
        // Another organization's courier being built is not shown (bug fixes 4c4).
        let state = db::providers::state_by_code(&mut tx, input.provider_code)
            .await?
            .filter(|p| {
                input.sees_everything
                    || (input.join_building
                        && p.enabled
                        && (p.status == "building" || p.status == "no_online_tracking"))
                    || p.visible_to(input.organization_id)
            });
        return match state {
            Some(p) if p.enabled && p.status == "building" => {
                hold_secrets(&mut tx, input, p.id).await?;
                let subscribed =
                    subscribe_waiting(&mut tx, input, number, number_type, p.id, true).await?;
                tx.commit().await?;
                Ok(subscribed)
            }
            // No online tracking (Phase 7.1): the request is kept and answered plainly at once;
            // nothing is searched for or built, and nothing is looked up until a re-check finds
            // tracking. The user may record what the courier says (`courier update`). Typed
            // secrets are held as for a courier being built: a re-check may find a site.
            Some(p) if p.enabled && p.status == "no_online_tracking" => {
                hold_secrets(&mut tx, input, p.id).await?;
                let subscribed =
                    subscribe_waiting(&mut tx, input, number, number_type, p.id, false).await?;
                tx.commit().await?;
                Ok(subscribed)
            }
            // A live courier with no adapter at all (a row added by hand): its adapter is built
            // now and the request waits for it, as for a new courier (Phase 7.5).
            Some(p) if p.enabled && p.status == "live" && !p.has_adapter => {
                super::onboarding::build_live_without_adapter(&mut tx, p.id).await?;
                hold_secrets(&mut tx, input, p.id).await?;
                let subscribed =
                    subscribe_waiting(&mut tx, input, number, number_type, p.id, true).await?;
                tx.commit().await?;
                // The build is asked for now; the background loop would within a minute.
                if let Err(error) = super::onboarding::open_build_tasks(pool).await {
                    tracing::error!(%error, "the build of a live courier without an adapter is asked for later");
                }
                Ok(subscribed)
            }
            Some(p)
                if p.enabled
                    && p.status == "failed"
                    && p.waiting_for_login
                    && p.build_failure.as_deref()
                        == Some(super::repairs::LOGIN_MISSING_BUILD_FAILURE) =>
            {
                // Its build waits for a first login (bug fixes 2026-12-06): the request is
                // kept and starts by itself once the build has one and is done (Phase 6; it
                // was refused and lost before).
                hold_secrets(&mut tx, input, p.id).await?;
                let subscribed =
                    subscribe_waiting(&mut tx, input, number, number_type, p.id, true).await?;
                tx.commit().await?;
                Err(DispatchError::NeedsLogin {
                    request_id: subscribed.request_id,
                    kinds: p.credential_kinds,
                })
            }
            // Waiting for a new login after the courier refused one.
            Some(p) if p.enabled && p.status == "failed" && p.waiting_for_login => {
                Err(DispatchError::LoginRefused)
            }
            // Its build starts again by itself on a day already set (Phase 7.4): the request
            // is kept like one for a courier being built, and says when.
            Some(p) if p.enabled && p.status == "failed" && p.next_round_at.is_some() => {
                hold_secrets(&mut tx, input, p.id).await?;
                let subscribed =
                    subscribe_waiting(&mut tx, input, number, number_type, p.id, true).await?;
                tx.commit().await?;
                Ok(subscribed)
            }
            Some(p) if p.enabled && p.status == "failed" => Err(DispatchError::AdapterBuildFailed),
            // A disabled courier is not shown to users: as unknown as one that never existed.
            _ => Err(DispatchError::UnknownProvider),
        };
    };

    // An adapter can be registered while its courier is still 'building' (until the
    // background loop marks it live): it is not another organization's yet (bug fixes 4c4).
    if !input.sees_everything
        && !db::providers::state_by_code(&mut tx, input.provider_code)
            .await?
            .is_some_and(|p| {
                p.visible_to(input.organization_id)
                    || (input.join_building
                        && (p.status == "building" || p.status == "no_online_tracking"))
            })
    {
        return Err(DispatchError::UnknownProvider);
    }

    hold_secrets(&mut tx, input, target.provider_id).await?;

    // 1. Shipment: find or create, and lock the row for the rest of this transaction.
    let scope = request_scope(&mut tx, target.provider_id, input, number_type).await?;
    // A private number's shipment (A16) is looked up with the platform's login, as a public one.
    let platform_login = scope == "public" || scope.starts_with("priv:");
    let target = DispatchTarget {
        credential_id: if platform_login {
            target.credential_id
        } else {
            None
        },
        credential_refused: platform_login && target.credential_refused,
        ..target
    };
    let shipment =
        tracking::upsert_active_shipment(&mut tx, target.provider_id, number, number_type, &scope)
            .await?;
    let target = db::providers::scoped(&mut tx, target, shipment.id).await?;
    if target.blocked_reason().is_some()
        && target.credential_id.is_none()
        && secrets_held_for(&mut tx, target.provider_id, input.organization_id).await?
    {
        // The organization's only login is a requester's, held until a platform admin
        // approves the courier's site. Refusing here rolled the held secret back with the
        // request, so the courier never reached `list-discoveries` and could never be approved
        // (review of Phase 4). The request waits instead: polling looks again and starts the
        // lookup once the secret is released (`confirm-site`).
        let (request_id, created) = subscribe(&mut tx, input, shipment.id, number_type).await?;
        if created {
            super::polling::defer_for_build(&mut tx, shipment.id).await?;
        }
        tx.commit().await?;
        return Ok(Subscribed {
            request_id,
            created,
            job_id: None,
        });
    }
    if target.login_refused() {
        tracing::warn!(provider = %target.provider_code, "tracking request refused: the courier refused the stored login");
        return Err(DispatchError::LoginRefused);
    }
    if target.blocked_reason().is_some() {
        // The courier needs a login, and neither the organization nor the platform has one:
        // the request is kept and waits (Phase 6; it was refused and rolled back before, so
        // the user had to ask again once a login was stored). Polling starts it once a login
        // is stored (`credentials::move_waiting_requests`, or the platform's login).
        let (request_id, created) = subscribe(&mut tx, input, shipment.id, number_type).await?;
        if created {
            super::polling::defer_for_build(&mut tx, shipment.id).await?;
        }
        tx.commit().await?;
        tracing::info!(provider = %target.provider_code, %request_id, "tracking request kept: the courier needs a login");
        return Err(DispatchError::NeedsLogin {
            request_id,
            kinds: target.credential_kinds.clone(),
        });
    }

    // 2. Subscription: create, or find the caller's existing one.
    let (request_id, created) = subscribe(&mut tx, input, shipment.id, number_type).await?;
    // A request kept while the courier had no login (Phase 6) is looked up when its user asks
    // again, now that it can be: its shipment never had a lookup. So is a number sent again
    // with a kind not tried before (2026-12-10): its user waits for that lookup.
    // And so is a number whose lookup failed for good before the courier ever showed it: its
    // user asks again because nothing came.
    let start = created || shipment.rekinded || nothing_came(&mut tx, shipment.id).await?;

    // 3. Job: only for a new subscription, only if the shipment can still change,
    //    and only if no job is already active for the shipment.
    // The courier's site is not answering (A17): the request is kept and looked up when the
    // breaker ends.
    let breaker_until: Option<Timestamp> = sqlx::query_scalar(
        "SELECT breaker_until FROM providers WHERE id = $1 AND breaker_until > clock_timestamp()",
    )
    .bind(target.provider_id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    let job_id = if let (true, Some(until)) = (start, breaker_until) {
        sqlx::query(
            "UPDATE shipments SET next_poll_at = $2
              WHERE id = $1 AND (next_poll_at IS NULL OR next_poll_at < $2)",
        )
        .bind(shipment.id)
        .bind(until)
        .execute(&mut *tx)
        .await?;
        None
    } else if start && !shipment.current_status.is_terminal() && target.under_repair {
        // The adapter is being repaired: the request is accepted, and the lookup starts by
        // itself once the repair has ended.
        super::polling::defer_for_repair(&mut tx, shipment.id).await?;
        None
    } else if start && !shipment.current_status.is_terminal() {
        let job_id = ensure_job(
            &mut tx,
            &target,
            shipment.id,
            number,
            JobTrigger::Initial,
            input.correlation_id,
            Some(input.user_id),
        )
        .await?;
        // A shipment nobody was subscribed to has stopped being polled; a new subscriber
        // starts it again even when a lookup is already running.
        super::polling::schedule_next_poll_if_unset(&mut tx, shipment.id).await?;
        job_id
    } else {
        None
    };

    tx.commit().await?;
    Ok(Subscribed {
        request_id,
        created,
        job_id,
    })
}

/// A bare 10-digit number starting with 6 to 9 is taken for a phone number (A16) and kept
/// private, but many couriers' numbers have exactly that shape. When the courier's own number
/// examples are all-digit numbers of the same length, it is a tracking number (review of
/// Phase 9). A number written with "+" or "00" stays a phone number.
async fn phone_unless_examples<'a>(
    conn: &mut PgConnection,
    provider_code: &str,
    number: &str,
    number_type: Option<&'a str>,
) -> Result<Option<&'a str>, sqlx::Error> {
    if number_type != Some("PHONE") || number.starts_with('+') || number.starts_with("00") {
        return Ok(number_type);
    }
    let examples: Vec<String> =
        sqlx::query_scalar("SELECT number_examples FROM providers WHERE code = $1")
            .bind(provider_code)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default();
    let digits = |text: &str| -> String {
        text.chars()
            .filter(|c| !matches!(c, ' ' | '-' | '(' | ')'))
            .collect()
    };
    let shape = digits(number);
    let like_a_number = examples.iter().any(|example| {
        let example = digits(example);
        example.len() == shape.len() && example.chars().all(|c| c.is_ascii_digit())
    });
    Ok(if like_a_number { None } else { number_type })
}

/// The scope of the caller's shipment: shared as `scope_for` decides, except a phone number or
/// an e-mail address given as the number (A16), which is a person's and kept to the caller's
/// organization (or the caller, without one): never shared, never used to prove a site.
async fn request_scope(
    conn: &mut PgConnection,
    provider_id: Uuid,
    input: &NewTrackingRequest<'_>,
    number_type: Option<&str>,
) -> Result<String, sqlx::Error> {
    if matches!(number_type, Some("PHONE" | "EMAIL")) {
        return Ok(match input.organization_id {
            Some(organization) => format!("priv:org:{organization}"),
            None => format!("priv:user:{}", input.user_id),
        });
    }
    db::providers::scope_for(conn, provider_id, input.organization_id).await
}

/// Stores the requester's secrets held (Phase 3). They are released at once only to a trusted
/// site (`site_trusted!`: a platform admin approved it, it is the requester's own
/// organization's address, or the system chose it and a requester's own number proved it,
/// Phase 9) and when the organization has no login in use: nothing else ever makes a typed
/// secret usable.
async fn hold_secrets(
    conn: &mut PgConnection,
    input: &NewTrackingRequest<'_>,
    provider_id: Uuid,
) -> Result<(), DispatchError> {
    let Some(secrets) = input.held.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let store = input.store.ok_or(DispatchError::NoCredentialStore)?;
    credentials::hold_in(
        &mut *conn,
        store,
        provider_id,
        input.organization_id,
        input.user_id,
        secrets,
    )
    .await?;
    credentials::release_if_trusted(&mut *conn, provider_id, input.organization_id).await?;
    Ok(())
}

/// The caller's subscription to the shipment: created, or the one it already has (false).
async fn subscribe(
    conn: &mut PgConnection,
    input: &NewTrackingRequest<'_>,
    shipment_id: Uuid,
    number_type: Option<&str>,
) -> Result<(Uuid, bool), DispatchError> {
    Ok(
        match tracking::insert_request(&mut *conn, input.user_id, shipment_id, input.reference)
            .await?
        {
            Some(id) => {
                // The label this requester gave ("(LR)"), shown back in the request's view.
                if number_type.is_some() {
                    sqlx::query("UPDATE tracking_requests SET number_type = $2 WHERE id = $1")
                        .bind(id)
                        .bind(number_type)
                        .execute(&mut *conn)
                        .await?;
                }
                (id, true)
            }
            None => {
                let id = tracking::find_active_request_id(conn, input.user_id, shipment_id)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                // The kind given again is the requester's latest word (review, 2026-12-10).
                if number_type.is_some() {
                    sqlx::query("UPDATE tracking_requests SET number_type = $2 WHERE id = $1")
                        .bind(id)
                        .bind(number_type)
                        .execute(&mut *conn)
                        .await?;
                }
                (id, false)
            }
        },
    )
}

/// Whether no lookup was ever made for the shipment, or the newest one ended without an answer
/// and the courier never showed the parcel (what a person recorded by hand does not count: it
/// may be another organization's).
async fn nothing_came(conn: &mut PgConnection, shipment_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT j.status IN ('FAILED', 'EXPIRED', 'CANCELLED')
                                 AND NOT EXISTS (SELECT 1 FROM tracking_events e
                                                  WHERE e.shipment_id = $1 AND e.source = 'courier')
                            FROM tracking_jobs j WHERE j.shipment_id = $1
                           ORDER BY j.created_at DESC, j.id DESC LIMIT 1), true)",
    )
    .bind(shipment_id)
    .fetch_one(conn)
    .await
}

/// Whether `organization` has a requester's secret held (not yet released) for the courier.
async fn secrets_held_for(
    conn: &mut PgConnection,
    provider_id: Uuid,
    organization: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let Some(organization) = organization else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM provider_credentials
                         WHERE provider_id = $1 AND organization_id = $2 AND revoked_at IS NULL
                           AND held_at IS NOT NULL AND origin = 'requester'
                           -- A link given alone is no login and is never released: the
                           -- request must not wait for it, but ask for a login (409).
                           AND NOT link_only)",
    )
    .bind(provider_id)
    .bind(organization)
    .fetch_one(conn)
    .await
}

/// Subscribes the caller to a shipment of a courier whose adapter is still being built. No
/// job is created: the polling scheduler looks again shortly (`defer`) and starts the lookup
/// once the adapter is live. Without `defer` (a courier with no online tracking) nothing is
/// scheduled: a re-check that starts a build schedules its waiting lookups
/// (`onboarding::requeue_waiting`).
async fn subscribe_waiting(
    conn: &mut PgConnection,
    input: &NewTrackingRequest<'_>,
    number: &str,
    number_type: Option<&str>,
    provider_id: Uuid,
    defer: bool,
) -> Result<Subscribed, DispatchError> {
    let scope = request_scope(conn, provider_id, input, number_type).await?;
    let shipment =
        tracking::upsert_active_shipment(conn, provider_id, number, number_type, &scope).await?;
    let (request_id, created) = subscribe(conn, input, shipment.id, number_type).await?;
    if defer {
        super::polling::defer_for_build(conn, shipment.id).await?;
    }
    Ok(Subscribed {
        request_id,
        created,
        job_id: None,
    })
}

/// What a refresh did. The two cases are reported separately so a client can tell
/// "your refresh started a lookup" from "a lookup was already running".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshResult {
    JobCreated,
    JobAlreadyActive,
}

#[derive(Debug)]
pub struct Refreshed {
    pub shipment_id: Uuid,
    pub result: RefreshResult,
    /// The shipment's status at the time of the refresh. A refresh never changes it:
    /// the status only moves when a provider result is processed.
    pub shipment_status: ShipmentStatus,
}

/// Details lookups one user may start for one number within an hour (2026-12-10).
pub const MAX_DETAILS_PER_HOUR: i64 = 5;

/// Starts a fresh lookup at the caller's explicit request.
///
/// - A lookup already running for the shipment is reused; a second job is never created.
/// - A DELIVERED or RETURNED shipment CAN be refreshed this way (a provider can be wrong, and
///   the user asked). Automatic lookups for terminal shipments stay disabled; that rule lives
///   in `create_tracking_request` and, later, the polling scheduler.
/// - An archived shipment is a closed generation of its tracking number and is never refreshed.
pub async fn refresh(
    pool: &PgPool,
    user_id: Uuid,
    request_id: Uuid,
    correlation_id: Uuid,
    details: bool,
) -> Result<Refreshed, DispatchError> {
    let mut tx = pool.begin().await?;

    let owned = tracking::lock_shipment_for_request(&mut tx, user_id, request_id)
        .await?
        .ok_or(DispatchError::RequestNotFound)?;
    if owned.archived_at.is_some() {
        return Err(DispatchError::ShipmentArchived);
    }
    // The more a courier shows after the customer's own details (2026-12-10): only where its
    // adapter said there is more.
    if details
        && sqlx::query_scalar::<_, Option<String>>(
            "SELECT more_details FROM shipments WHERE id = $1",
        )
        .bind(owned.shipment_id)
        .fetch_one(&mut *tx)
        .await?
        .is_none()
    {
        return Err(DispatchError::NoMoreDetails);
    }
    // Each details lookup may make the courier text a code to the customer's phone: at most
    // MAX_DETAILS_PER_HOUR per user and number (review, 2026-12-10).
    if details
        && sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM tracking_jobs
              WHERE shipment_id = $1 AND initiated_by = $2 AND wants_details
                AND created_at > clock_timestamp() - interval '1 hour'",
        )
        .bind(owned.shipment_id)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?
            >= MAX_DETAILS_PER_HOUR
    {
        return Err(DispatchError::DetailsLimit);
    }
    let Some(target) = db::providers::dispatch_target_by_id(&mut tx, owned.provider_id).await?
    else {
        let status: Option<(String, bool)> = sqlx::query_as(
            "SELECT status, waiting_for_login FROM providers WHERE id = $1 AND enabled",
        )
        .bind(owned.provider_id)
        .fetch_optional(&mut *tx)
        .await?;
        return Err(match status.as_ref().map(|(s, w)| (s.as_str(), *w)) {
            Some(("failed", true)) => DispatchError::LoginRefused,
            Some(("building", _)) => DispatchError::AdapterBeingBuilt,
            Some(("no_online_tracking", _)) => DispatchError::NoOnlineTracking,
            Some(("failed", _)) => DispatchError::AdapterBuildFailed,
            _ => DispatchError::ProviderUnavailable,
        });
    };
    let target = db::providers::scoped(&mut tx, target, owned.shipment_id).await?;
    if let Some(reason) = target.blocked_reason() {
        tracing::warn!(provider = %target.provider_code, reason, "refresh refused");
        return Err(if target.login_refused() {
            DispatchError::LoginRefused
        } else {
            // The request stays; it starts once a login is given (Phase 6).
            DispatchError::NeedsLogin {
                request_id,
                kinds: target.credential_kinds.clone(),
            }
        });
    }
    if target.under_repair {
        return Err(DispatchError::UnderRepair);
    }
    if let Some(until) = sqlx::query_scalar::<_, Option<Timestamp>>(
        "SELECT breaker_until FROM providers WHERE id = $1 AND breaker_until > clock_timestamp()",
    )
    .bind(target.provider_id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten()
    {
        return Err(DispatchError::CourierUnreachable {
            name: target.provider_code.clone(),
            until,
        });
    }
    // A number the courier did not know after every re-check: the user asked again, so it
    // gets this lookup and one more bounded re-check (24 h) if the courier still says no.
    sqlx::query(
        "UPDATE shipments SET number_not_found_at = NULL, not_found_checks = 2
          WHERE id = $1 AND number_not_found_at IS NOT NULL",
    )
    .bind(owned.shipment_id)
    .execute(&mut *tx)
    .await?;

    let result = match ensure_job_as(
        &mut tx,
        &target,
        owned.shipment_id,
        &owned.tracking_number,
        JobTrigger::Manual,
        correlation_id,
        Some(user_id),
        None,
        details,
    )
    .await?
    {
        Some(_) => RefreshResult::JobCreated,
        None if details => return Err(DispatchError::LookupRunning),
        None => RefreshResult::JobAlreadyActive,
    };

    tx.commit().await?;
    Ok(Refreshed {
        shipment_id: owned.shipment_id,
        result,
        shipment_status: owned.current_status,
    })
}

/// Creates a QUEUED job, its first attempt, and the `job.track` outbox message — or nothing
/// at all if the shipment already has a non-terminal job. Returns the new job's ID.
///
/// Used by the first request, a manual refresh and the polling scheduler alike; the caller
/// holds the shipment row lock. Creating a job also schedules the shipment's next automatic
/// lookup, so the polling cadence is counted from the most recent lookup of any kind.
pub(crate) async fn ensure_job(
    conn: &mut PgConnection,
    target: &DispatchTarget,
    shipment_id: Uuid,
    tracking_number: &str,
    trigger: JobTrigger,
    correlation_id: Uuid,
    initiated_by: Option<Uuid>,
) -> Result<Option<Uuid>, sqlx::Error> {
    ensure_job_as(
        conn,
        target,
        shipment_id,
        tracking_number,
        trigger,
        correlation_id,
        initiated_by,
        None,
        false,
    )
    .await
}

/// `ensure_job`, optionally asking the courier for another spelling of the number (`lookup`:
/// the number with left zeros, A12). The job remembers it, so its retries ask the same and a
/// success makes it the shipment's lookup number.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_job_as(
    conn: &mut PgConnection,
    target: &DispatchTarget,
    shipment_id: Uuid,
    tracking_number: &str,
    trigger: JobTrigger,
    correlation_id: Uuid,
    initiated_by: Option<Uuid>,
    lookup: Option<&str>,
    details: bool,
) -> Result<Option<Uuid>, sqlx::Error> {
    // PostgreSQL's clock is the single time source for everything the scheduler, reaper and
    // relay will later compare against now(): the queue-wait deadline, the message's
    // expires_at and the outbox available_at. The Engine's own clock is not used, so clock
    // skew between the Engine host and the database cannot shift a deadline.
    let now: Timestamp = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    // Queue-wait deadline: how long this attempt may wait for a worker to start it.
    // It is unrelated to timeout_ms, the adapter's execution budget.
    let queue_deadline_at = now + Duration::milliseconds(i64::from(target.queue_wait_max_ms));

    let job = NewJob {
        id: Uuid::now_v7(),
        shipment_id,
        adapter_id: target.adapter_id,
        trigger,
        max_attempts: target.max_attempts,
        queue_deadline_at,
        correlation_id,
        initiated_by,
    };
    if !tracking::insert_job_if_none_active(conn, &job).await? {
        return Ok(None);
    }

    if let Some(lookup) = lookup {
        sqlx::query("UPDATE tracking_jobs SET lookup_number = $2 WHERE id = $1")
            .bind(job.id)
            .bind(lookup)
            .execute(&mut *conn)
            .await?;
    }
    // Before the message is written: its params say so (2026-12-10).
    if details {
        sqlx::query("UPDATE tracking_jobs SET wants_details = true WHERE id = $1")
            .bind(job.id)
            .execute(&mut *conn)
            .await?;
    }
    let attempt = 1;
    tracking::insert_attempt(conn, job.id, attempt, now).await?;
    enqueue_job_track(
        conn,
        target,
        job.id,
        attempt,
        tracking_number,
        correlation_id,
        now,
    )
    .await?;
    super::polling::schedule_next_poll(conn, shipment_id).await?;
    Ok(Some(job.id))
}

/// What a job asks the courier for, the same in `job.track` and in `job.resume` (review of
/// Phase 7.3: a resume lost the label): the number to send, when not the stored one (the job's
/// padded spelling, A12, else the spelling the courier answered to before), and the params:
/// `padded`, the label the user gave ("LR", "AWB"), by which an adapter with several kinds
/// of lookup may choose, and `person_waiting`. Each is absent when it does not apply.
pub(crate) async fn lookup_of(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<Lookup, sqlx::Error> {
    let (number_type, lookup, padded, person, details, platform, task): (
        Option<String>,
        Option<String>,
        bool,
        bool,
        bool,
        bool,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT s.number_type, COALESCE(j.lookup_number, s.lookup_number),
                j.lookup_number IS NOT NULL, j.initiated_by IS NOT NULL,
                j.wants_details AND j.initiated_by IS NOT NULL,
                s.access_scope NOT LIKE 'org:%',
                -- A run of a general task (DAF Phase 13): what was asked. `once`: it cannot be
                -- taken back, so the worker never does it twice.
                CASE WHEN s.inputs IS NOT NULL THEN jsonb_build_object(
                    'request', s.request_type, 'inputs', s.inputs,
                    'once', COALESCE((p.task_definition->'requests'->s.request_type->>'once')::boolean,
                                     true)) END
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE j.id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or((None, None, false, false, false, false, None));
    let mut params = serde_json::Map::new();
    if padded {
        params.insert("padded".into(), serde_json::Value::Bool(true));
    }
    // A person asked for this lookup (a request or a refresh, not the automatic re-check): an
    // adapter may ask them for more than the lookup needs, such as the mobile number and code
    // behind a courier's detailed history (2026-12-10). Absent for an automatic lookup.
    if person {
        params.insert("person_waiting".into(), serde_json::Value::Bool(true));
    }
    // The person asked for the more a courier shows after their own details (2026-12-10): only
    // this lookup may ask them for those details.
    if details {
        params.insert("details".into(), serde_json::Value::Bool(true));
    }
    if let Some(task) = task {
        params.insert("task".into(), task);
    }
    if let Some(number_type) = number_type {
        params.insert("number_type".into(), serde_json::Value::String(number_type));
    }
    Ok(Lookup {
        number: lookup,
        params,
        // A details lookup asks the customer for their own details and sign-in: the
        // platform's login is never handed to it, so nothing the customer types is mixed into
        // the platform's session (review, 2026-12-10). An organization's own login stays.
        with_login: !(details && platform),
    })
}

/// What `lookup_of` says a job asks the courier for.
pub(crate) struct Lookup {
    /// The number to send, when not the stored one.
    pub number: Option<String>,
    pub params: serde_json::Map<String, serde_json::Value>,
    /// Whether the job's login may be handed to the worker.
    pub with_login: bool,
}

/// Writes the `job.track` outbox message of one attempt, honouring the provider's rate limit.
///
/// For a rate-limited provider the attempt gets the provider's next free dispatch slot: the
/// message becomes publishable at that time, and the queue-wait deadline (already stored as
/// `now + queue_wait_max_ms` by the caller) is moved to `slot + queue_wait_max_ms`, so waiting
/// for a slot is never mistaken for waiting for a worker. Shared by first dispatch and retries.
pub(crate) async fn enqueue_job_track(
    conn: &mut PgConnection,
    target: &DispatchTarget,
    job_id: Uuid,
    attempt: i32,
    tracking_number: &str,
    correlation_id: Uuid,
    now: Timestamp,
) -> Result<(), sqlx::Error> {
    let slot = if target.min_dispatch_interval_ms > 0 {
        db::providers::reserve_dispatch_slot(conn, target.provider_id, now).await?
    } else {
        now
    };
    let queue_deadline_at = slot + Duration::milliseconds(i64::from(target.queue_wait_max_ms));
    if slot > now {
        sqlx::query("UPDATE tracking_jobs SET queue_deadline_at = $2 WHERE id = $1")
            .bind(job_id)
            .bind(queue_deadline_at)
            .execute(&mut *conn)
            .await?;
    }
    let lookup = lookup_of(conn, job_id).await?;
    let mut message = job_track_message(
        Uuid::now_v7(),
        target,
        job_id,
        attempt,
        lookup.number.as_deref().unwrap_or(tracking_number),
        correlation_id,
        now,
        queue_deadline_at,
    );
    message.payload.params = lookup.params;
    if !lookup.with_login {
        message.payload.credential_ref = None;
    }
    outbox::enqueue_at(
        conn,
        routing::JOBS_EXCHANGE,
        &routing::job_track(&target.adapter_key),
        &message,
        slot,
    )
    .await
}

/// Builds the `job.track` message for one logical attempt.
///
/// This is the only place the Engine constructs that message. It has no hidden inputs (no
/// clock, no randomness), which is what lets `tests/contracts.rs` call it with fixed values
/// and compare the result byte-for-byte with the committed fixture that the Python contract
/// tests validate against the JSON Schema.
#[allow(clippy::too_many_arguments)]
pub fn job_track_message(
    message_id: Uuid,
    target: &DispatchTarget,
    job_id: Uuid,
    attempt: i32,
    tracking_number: &str,
    correlation_id: Uuid,
    dispatched_at: Timestamp,
    queue_deadline_at: Timestamp,
) -> Envelope<JobTrack> {
    Envelope::with_id(
        message_id,
        JOB_TRACK,
        correlation_id,
        dispatched_at,
        JobTrack {
            job_id,
            attempt,
            adapter_key: target.adapter_key.clone(),
            provider_code: target.provider_code.clone(),
            tracking_number: tracking_number.to_string(),
            params: serde_json::Map::new(),
            timeout_ms: target.timeout_ms,
            // The queue-wait deadline; unrelated to timeout_ms.
            expires_at: queue_deadline_at,
            credential_ref: target.credential_ref(),
            intervention_id: None,
            session_ref: None,
            // At most an hour, as the contract allows (review of M18).
            min_interval_ms: (target.min_dispatch_interval_ms > 0)
                .then_some(target.min_dispatch_interval_ms.min(3_600_000)),
        },
    )
}
