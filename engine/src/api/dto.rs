//! Request and response bodies of the public API.
//!
//! Responses expose a shipment only through the caller's own request. They never contain
//! other subscribers, raw provider responses or internal shipment IDs.

use crate::timestamp::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::db::tracking::{EventRow, JobRow, RequestRow};
use crate::domain::{ErrorClass, ExecutionStatus, JobOutcome, JobTrigger, ShipmentStatus};
use crate::secret::Secret;

/// A misspelt field (`refrence`) is refused, not silently dropped (audit 2026-12-04 L3).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTrackingRequest {
    /// The courier's code, when the caller knows it. Wins over `provider_name`.
    #[serde(default)]
    pub provider_code: Option<String>,
    /// The courier's name as the user knows it, in any spelling (Phase 3): matched against the
    /// couriers the caller sees, and the courier is started when none matches. With
    /// `provider_code` for an unknown courier (an admin's), the name it is added by.
    #[serde(default)]
    pub provider_name: Option<String>,
    pub tracking_number: String,
    pub reference: Option<String>,
    /// Whatever else the courier gave the user. Every value but the extra numbers is a secret.
    #[serde(default)]
    pub extras: Option<Extras>,
    /// The caller saw `did_you_mean` and says the courier is another one.
    #[serde(default)]
    pub new_courier: bool,
    /// The caller saw `number_format` and sends the number anyway: the courier's examples
    /// are a soft check only, a courier may print numbers of more than one shape.
    #[serde(default)]
    pub force: bool,
}

/// The fixed slots of what a courier gave a user (Phase 3). Each value is a [`Secret`]: it is
/// never printed, logged or echoed in an error, and is stored only encrypted and held.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extras {
    pub api_key: Option<Secret>,
    pub token: Option<Secret>,
    pub username: Option<Secret>,
    pub password: Option<Secret>,
    pub client_id: Option<Secret>,
    pub client_secret: Option<Secret>,
    /// Account or customer codes are secrets (the owner's rule).
    pub account_code: Option<Secret>,
    /// A secret until it has been split: only its scheme, host and path may become readable.
    pub link: Option<Secret>,
    #[serde(default)]
    pub extra_tracking_numbers: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListParams {
    pub limit: Option<String>,
    pub cursor: Option<String>,
    /// `mine` (the default) or `organization` (an organization's admin: every request of the
    /// organization's users). Only the tracking requests' list reads it.
    #[serde(default)]
    pub scope: Option<String>,
}

impl ListParams {
    /// The page size asked for: `default` when not given, otherwise 1 to `max`.
    pub fn page_size(&self, default: i64, max: i64) -> Result<i64, crate::error::ApiError> {
        match self.limit.as_deref() {
            None => Ok(default),
            Some(raw) => raw
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=max).contains(n))
                .ok_or_else(|| {
                    crate::error::ApiError::validation(
                        "limit",
                        format!("must be a number between 1 and {max}"),
                    )
                }),
        }
    }

    /// The cursor of a list whose cursors are text (a courier's code). One with a NUL byte
    /// cannot be text in Postgres and is no cursor (it was a 500; bug fixes 6c).
    pub fn text_cursor(&self) -> Result<Option<&str>, crate::error::ApiError> {
        match self.cursor.as_deref() {
            Some(raw) if raw.contains('\0') => Err(crate::error::ApiError::validation(
                "cursor",
                "is not a valid cursor",
            )),
            cursor => Ok(cursor),
        }
    }

    /// The cursor of a list whose cursors are ids.
    pub fn id_cursor(&self) -> Result<Option<Uuid>, crate::error::ApiError> {
        self.cursor
            .as_deref()
            .map(|raw| {
                Uuid::parse_str(raw).map_err(|_| {
                    crate::error::ApiError::validation("cursor", "is not a valid cursor")
                })
            })
            .transpose()
    }
}

/// One page: the items, and the cursor of the next page when there is one. `rows` holds one
/// row more than `limit` when another page exists.
pub fn page<R, V: Serialize>(
    mut rows: Vec<R>,
    limit: i64,
    cursor: impl Fn(&R) -> serde_json::Value,
    view: impl Fn(R) -> V,
) -> serde_json::Value {
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = if has_more {
        rows.last().map(&cursor)
    } else {
        None
    };
    let items: Vec<V> = rows.into_iter().map(view).collect();
    serde_json::json!({ "items": items, "next_cursor": next_cursor })
}

#[derive(Debug, Serialize)]
pub struct JobView {
    pub id: Uuid,
    pub status: ExecutionStatus,
    pub attempt: i32,
    pub max_attempts: i32,
    pub trigger: JobTrigger,
    pub outcome: Option<JobOutcome>,
    pub last_error_class: Option<ErrorClass>,
    /// Physical executions across all attempts (redeliveries included).
    pub execution_count: i32,
    pub created_at: Timestamp,
    pub completed_at: Option<Timestamp>,
    /// DAF Phase 3 (M6): the one progress text, from the task manifest and the job's run state.
    pub progress: Option<String>,
    /// DAF Phase 3 (M7): the last error in the closed taxonomy (class and reason).
    pub exception: Option<crate::task::taxonomy::Exception>,
    /// DAF Phase 11 (09 §2 budgets and retry): told while the run is still working, once it
    /// retries after `notifyUserAfterAttempt` attempts, or once it runs longer than
    /// `slowNoticeMs`. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// The notice of a running job (see [`JobView::notice`]).
pub fn job_notice(
    run_state: Option<&str>,
    attempt: i32,
    max_attempts: i32,
    created_at: Timestamp,
    now: Timestamp,
) -> Option<String> {
    let stage = run_state?.strip_prefix("running:")?;
    let m = crate::task::courier::load().ok()?;
    let notify_after = m
        .stages
        .get(stage)
        .and_then(|s| s.retry.as_ref())
        .and_then(|r| r.notify_user_after_attempt)
        .unwrap_or(1);
    if attempt > i32::try_from(notify_after).unwrap_or(i32::MAX) {
        return Some(format!(
            "The first try did not work; trying again (attempt {attempt} of {max_attempts})."
        ));
    }
    let slow_ms = m.budgets.slow_notice_ms.unwrap_or(15_000);
    let running_ms = (now.unix_micros() - created_at.unix_micros()) / 1000;
    (running_ms > i64::try_from(slow_ms).unwrap_or(i64::MAX))
        .then(|| "This is taking longer than usual; it is still running.".to_owned())
}

/// The progress text and exception of a job (DAF Phase 3); none if the manifest is not loaded
/// (the Engine refuses to start without it).
fn daf_view(
    run_state: Option<&str>,
    error: Option<ErrorClass>,
    challenge_kind: Option<&str>,
) -> (Option<String>, Option<crate::task::taxonomy::Exception>) {
    let Ok(m) = crate::task::courier::load() else {
        return (None, None);
    };
    let progress = run_state.map(|state| crate::task::taxonomy::progress(m, state));
    let exception = error.and_then(|class| {
        let code = serde_json::to_value(class).ok()?;
        Some(crate::task::taxonomy::classify(
            m,
            code.as_str()?,
            challenge_kind,
        ))
    });
    (progress, exception)
}

impl From<JobRow> for JobView {
    fn from(j: JobRow) -> Self {
        let (progress, exception) = daf_view(
            Some(&j.run_state),
            j.last_error_class,
            j.challenge_kind.as_deref(),
        );
        JobView {
            id: j.id,
            status: j.status,
            attempt: j.attempt,
            max_attempts: j.max_attempts,
            trigger: j.trigger,
            outcome: j.outcome,
            last_error_class: j.last_error_class,
            execution_count: j.execution_count,
            created_at: j.created_at,
            completed_at: j.completed_at,
            notice: job_notice(
                Some(&j.run_state),
                j.attempt,
                j.max_attempts,
                j.created_at,
                Timestamp::now(),
            ),
            progress,
            exception,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TrackingRequestView {
    pub id: Uuid,
    pub provider_code: String,
    pub provider_name: String,
    /// Where the request stands, as a word a program can test (`looking_up`, `first_result`,
    /// `tracked`, ...; see [`user_stage`]). Plain for every user (Phase 9, 0b): it never names
    /// a backend step (building, reviewing, approving), which is the system's business.
    pub stage: &'static str,
    /// The same, as a plain sentence for a person. Never the build's failure text or the AI's,
    /// and never a command to run (2026-12-09: `courier track` asks for what is needed itself).
    pub message: String,
    /// The command that gives what the request waits for, for someone not waiting in
    /// `courier track` (`courier answer <id>`, `courier login-for <id>`). Left out when the
    /// request waits for nothing the caller can give.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Platform admins only: the backend stage behind it (`searching_site`, `building`,
    /// `waiting_review`, ...; see [`detail_stage`]) and its sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_stage: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_message: Option<String>,
    /// Whether the system is working on the request right now (a lookup, a site search or a
    /// build running, or its next try within a few minutes). False while it waits a long time
    /// (a later try, a person, a review): `courier track` stops waiting then (2026-12-09).
    pub in_progress: bool,
    /// When the next search or build try of the courier starts, after one that failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_try_at: Option<Timestamp>,
    /// The user who asked: only in an organization admin's view of the organization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
    /// `live`; `building` while the courier's adapter is being written (the lookup starts by
    /// itself once it is ready); `failed` when no adapter could be built.
    pub provider_status: String,
    pub tracking_number: String,
    pub reference: Option<String>,
    /// Normalized shipment status — where the parcel is.
    pub shipment_status: ShipmentStatus,
    pub last_event_at: Option<Timestamp>,
    /// When the Engine will look the shipment up again by itself; null when it will not
    /// (finished, archived, or the provider is not polled).
    pub next_check_at: Option<Timestamp>,
    /// Set when this shipment is a closed generation of its tracking number: it no longer
    /// changes, and a new request for the same number starts a new shipment.
    pub archived_at: Option<Timestamp>,
    pub created_at: Timestamp,
    /// When the courier expects to deliver, where the parcel comes from and goes to, and its
    /// weight, as the courier shows them (Review_1 part 3c); null when it does not.
    pub eta: Option<Timestamp>,
    pub origin: Option<LocationView>,
    pub destination: Option<LocationView>,
    pub weight: Option<WeightView>,
    /// The courier shows more (the full history) after the customer's own details (2026-12-10):
    /// "mobile" or "email" (given at booking; then a code it sends there) or "login" (their
    /// sign-in at the courier); null: nothing more. Fetched by a refresh with `?details=true`.
    pub more_details: Option<String>,
    /// What the last such lookup of this request found: `{fetched_at, events}` (each event as
    /// the courier worded it), or null. The requester's alone: it is behind their own details,
    /// and is never part of the shipment's history every user of the number shares.
    pub details: Option<Value>,
    /// The shipment's most recent lookup job — how the lookup is going.
    pub latest_job: Option<JobView>,
    /// Phase 6: what a courier that needs a login asks for (names only, never a value), and a
    /// host the AI asked for that waits for a platform admin. Left out when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credential_kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_host: Option<String>,
    /// The label given with the number ("LR" for "IND-67101 (LR)"); left out when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_type: Option<String>,
    /// The spelling the courier knows the number by, when not as typed (A12: left zeros).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub looked_up_as: Option<String>,
    /// What the courier says now (A9): its newest wording, classified or not. Null before
    /// the courier showed anything.
    pub courier_says: Option<CourierSays>,
}

/// The courier's newest event as it wrote it (A9). Personal data masked as stored (A15).
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CourierSays {
    pub raw_status: String,
    pub raw_description: Option<String>,
    pub occurred_at: Timestamp,
    /// False while the wording is not mapped to a status yet.
    pub classified: bool,
    /// While it is not classified: the status it most likely means, shown as provisional and
    /// never applied (2026-12-09): the status the courier's new adapter maps this wording to
    /// once it is installed (`adapters/india.py`'s codes), or what the AI proposed and no
    /// admin decided yet. Left out when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provisional_status: Option<ShipmentStatus>,
}

/// A place, as the courier names it (Review_1 part 3c: typed, not any JSON).
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct LocationView {
    pub city: Option<String>,
    pub state: Option<String>,
    pub country: Option<String>,
    pub postal_code: Option<String>,
    /// The courier's own words for the place.
    pub raw: Option<String>,
}

impl LocationView {
    /// The place in stored JSON: only its known text fields; None when none is set.
    pub fn from_stored(value: Option<&Value>) -> Option<Self> {
        let place = value?.as_object()?;
        let text = |key: &str| {
            place
                .get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let view = LocationView {
            city: text("city"),
            state: text("state"),
            country: text("country"),
            postal_code: text("postal_code"),
            raw: text("raw"),
        };
        (view.city.is_some()
            || view.state.is_some()
            || view.country.is_some()
            || view.postal_code.is_some()
            || view.raw.is_some())
        .then_some(view)
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub struct WeightView {
    pub value: f64,
    /// `kg`, `g`, `lb` or `oz`.
    pub unit: String,
}

impl From<RequestRow> for TrackingRequestView {
    /// The view every user gets: the plain stage only.
    fn from(r: RequestRow) -> Self {
        TrackingRequestView::for_caller(r, false)
    }
}

impl TrackingRequestView {
    /// The view of a request for its caller: a platform admin also gets the backend stage
    /// (`detail_stage`, `detail_message`); everyone else, organization admins too, only the
    /// plain one.
    pub fn for_caller(r: RequestRow, platform_admin: bool) -> Self {
        // The job columns come from a LEFT JOIN: either all present or all absent.
        let latest_job = match (
            r.job_id,
            r.job_status,
            r.job_attempt,
            r.job_max_attempts,
            r.job_trigger,
            r.job_created_at,
        ) {
            (
                Some(id),
                Some(status),
                Some(attempt),
                Some(max_attempts),
                Some(trigger),
                Some(created_at),
            ) => Some(JobView {
                id,
                status,
                attempt,
                max_attempts,
                trigger,
                outcome: r.job_outcome,
                last_error_class: r.job_last_error_class,
                execution_count: r.job_execution_count.unwrap_or(0),
                created_at,
                completed_at: r.job_completed_at,
                progress: daf_view(
                    r.job_run_state.as_deref(),
                    r.job_last_error_class,
                    r.job_challenge_kind.as_deref(),
                )
                .0,
                exception: daf_view(
                    None,
                    r.job_last_error_class,
                    r.job_challenge_kind.as_deref(),
                )
                .1,
                notice: job_notice(
                    r.job_run_state.as_deref(),
                    attempt,
                    max_attempts,
                    created_at,
                    Timestamp::now(),
                ),
            }),
            _ => None,
        };
        let (detail, detail_message) = detail_stage(&r, latest_job.as_ref());
        let (stage, message) = user_stage(detail, &r, latest_job.as_ref());
        let in_progress = in_progress(detail, &r, latest_job.as_ref());
        let provisional_status = provisional(&r);
        let next_try_at = r
            .retry_at
            .or(r.next_round_at.filter(|_| detail == "retry_scheduled"));
        let next = next_command(stage, &r);
        TrackingRequestView {
            next,
            in_progress,
            next_try_at,
            id: r.id,
            provider_code: r.provider_code,
            provider_name: r.provider_name,
            stage,
            message,
            detail_stage: platform_admin.then_some(detail),
            detail_message: platform_admin.then_some(detail_message),
            requested_by: r.requested_by,
            provider_status: r.provider_status,
            tracking_number: r.tracking_number,
            reference: r.reference,
            shipment_status: r.shipment_status,
            last_event_at: r.last_event_at,
            next_check_at: r.next_poll_at,
            archived_at: r.archived_at,
            created_at: r.created_at,
            eta: r.eta,
            origin: LocationView::from_stored(r.origin.as_ref()),
            destination: LocationView::from_stored(r.destination.as_ref()),
            more_details: r.more_details,
            details: r
                .details_events
                .map(|events| serde_json::json!({ "fetched_at": r.details_at, "events": events })),
            weight: match (r.weight_value, r.weight_unit) {
                (Some(value), Some(unit)) => Some(WeightView { value, unit }),
                _ => None,
            },
            latest_job,
            credential_kinds: if detail == "needs_login" {
                r.credential_kinds
            } else {
                Vec::new()
            },
            pending_host: r.pending_host,
            number_type: r.number_type,
            looked_up_as: r.lookup_number,
            courier_says: match (r.latest_raw_status, r.latest_occurred_at) {
                (Some(raw_status), Some(occurred_at)) => Some(CourierSays {
                    raw_status,
                    raw_description: r.latest_raw_description,
                    occurred_at,
                    classified: r
                        .latest_normalized
                        .is_some_and(|s| s != ShipmentStatus::Unknown),
                    provisional_status,
                }),
                _ => None,
            },
        }
    }
}

/// A next try further away than this is a long wait: `courier track` stops waiting for it.
pub const SOON_MINUTES: i64 = 3;

/// Whether the system works on the request right now (2026-12-09): a lookup that is not
/// finished, a site search or build that runs or starts within [`SOON_MINUTES`], or a merged
/// adapter being installed. Waiting for a person, a review, an approval or a try hours or days
/// away is not.
pub fn in_progress(detail: &str, r: &RequestRow, latest_job: Option<&JobView>) -> bool {
    let soon = |at: Option<Timestamp>| {
        at.is_none_or(|at| at <= Timestamp::now() + time::Duration::minutes(SOON_MINUTES))
    };
    match detail {
        "searching_site" | "building" => r.task_open || soon(r.retry_at),
        "deploying" => true,
        "under_repair" => r.task_open,
        // A lookup waiting in the queue (for a worker that is starting, say) or due within
        // minutes is work under way too (2026-12-09: a courier just deployed said "It goes on
        // by itself" while its lookup ended seconds later).
        "looking_up" => latest_job.is_some_and(|j| !j.status.is_terminal()) || r.lookup_soon,
        _ => false,
    }
}

/// Where a request stands for its user (Phase 9, 0b): the plain stage and sentence. Every
/// user, organization admins too, gets this; only platform admins also see the backend stage.
pub fn stage(r: &RequestRow, latest_job: Option<&JobView>) -> (&'static str, String) {
    let (detail, _) = detail_stage(r, latest_job);
    user_stage(detail, r, latest_job)
}

/// The plain stage behind a backend stage `detail` (Phase 9, 2.4). The user is never told
/// about building, reviews, approvals or repairs: while the system works on a courier, their
/// parcel "is being looked up"; once the build read it, they see that first result. Only what
/// they can act on (a login, a challenge, a number the courier does not know, no online
/// tracking) is said as such.
pub fn user_stage(
    detail: &'static str,
    r: &RequestRow,
    latest_job: Option<&JobView>,
) -> (&'static str, String) {
    let name = r.provider_name.as_str();
    let looking = format!("Looking up your parcel at {name}.");
    match detail {
        "searching_site"
        | "building"
        | "waiting_review"
        | "deploying"
        | "needs_host"
        | "under_repair"
        | "waiting_site_approval"
        | "retry_scheduled" => {
            if detail == "waiting_site_approval" && r.secrets_held {
                return (
                    "looking_up",
                    format!(
                        "{looking} Your login is kept encrypted and sent only to {name}'s own \
                         website."
                    ),
                );
            }
            if r.last_event_at.is_some() {
                // The build's first result, or what the courier showed before (a repair).
                let (_, status) = status_sentence(r);
                if detail == "retry_scheduled" {
                    // Nothing is looked up while the courier cannot be read (Phase 10, B10):
                    // what the user recorded is shown, with when the system tries again.
                    return (
                        "tracked",
                        format!(
                            "{status} {name}'s tracking cannot be read yet; the system tries \
                             again by itself after {} UTC.",
                            r.next_round_at.map(|at| at.minute()).unwrap_or_default()
                        ),
                    );
                }
                if r.early_result && r.first_result_at.is_none() && detail != "under_repair" {
                    // Read while the courier's site was explored (2026-12-09): shown at once,
                    // and said to be confirmed still.
                    return (
                        "first_result",
                        format!(
                            "{status} Early result from {name}'s website; it is confirmed by \
                             itself."
                        ),
                    );
                }
                return if r.first_result_at.is_some() && detail != "under_repair" {
                    (
                        "first_result",
                        format!("{status} First result; it is checked again by itself."),
                    )
                } else {
                    (
                        "tracked",
                        format!("{status} It is checked again by itself."),
                    )
                };
            }
            if r.provider_status == "building" && r.number_type.as_deref() == Some("PHONE") {
                // A phone number is kept private (A16) and never used to set a courier up
                // (review of Phase 9): say how to send a parcel's number shaped like one.
                return (
                    "looking_up",
                    format!(
                        "{looking} A phone number cannot be used to set {name} up. If {} is \
                         the parcel's tracking number, send it again with its label (for \
                         example: AWB {}).",
                        r.tracking_number, r.tracking_number
                    ),
                );
            }
            if r.not_found_checks > 0 && r.provider_status == "building" {
                // The site the system found does not know this number (its proof). A courier may
                // track each kind of number apart (2026-12-10: Delhivery's LRN is not an AWB):
                // say how to give the kind.
                let n = r.tracking_number.as_str();
                let kind = match r.number_type.as_deref() {
                    Some(given) => format!(
                        " It was looked up as {} number; if it is another kind, send it again \
                         with that kind (for example: {n} (AWB)).",
                        kind_name(given)
                    ),
                    None => format!(
                        " If it is a particular kind of number, send it again with its kind \
                         (for example: {n} (LRN), or AWB {n})."
                    ),
                };
                return (
                    "number_not_found",
                    format!(
                        "{name} does not know number {n}: check it and try again.{}{kind}",
                        looks_like(r)
                    ),
                );
            }
            // A failed try's next time is said only while a try is what the request waits
            // for: waiting for an administrator's approval or a review says that instead
            // (2026-12-09: a failed proof sends the courier to a site an admin must allow).
            let retry_at = r
                .retry_at
                .filter(|_| matches!(detail, "searching_site" | "building"));
            if let Some(at) = retry_at.filter(|_| r.retry_offline) {
                // The last try could not reach the internet at all (2026-12-09).
                return (
                    "looking_up",
                    format!(
                        "{name}: couldn't reach the internet; trying again at {} UTC.",
                        at.minute()
                    ),
                );
            }
            if let Some(at) = retry_at {
                return (
                    "looking_up",
                    format!(
                        "{looking} The last try did not work; the next is at {} UTC.",
                        at.minute()
                    ),
                );
            }
            if detail == "retry_scheduled"
                && let Some(at) = r.next_round_at
            {
                return (
                    "looking_up",
                    // Said honestly (2026-12-09): the build failed, and nothing happens before
                    // the next try. With its time and zone: a date alone is UTC's, and read in
                    // India the evening before it is "today"; `next_try_at` carries it for a
                    // program (the `courier` tool shows it in local time).
                    format!(
                        "The system could not learn to read {name}'s tracking yet. It tries \
                         again by itself after {} UTC, and your result comes then.",
                        at.minute()
                    ),
                );
            }
            ("looking_up", looking)
        }
        "site_not_found" | "failed" | "switched_off" => (
            "not_available",
            format!(
                "{name}'s tracking cannot be read right now. Try again later, or record what \
                 they tell you: courier update {} \"...\"",
                r.id
            ),
        ),
        "courier_unreachable" => (
            "courier_unreachable",
            format!(
                "Could not reach {name}; trying again at {} UTC.",
                r.breaker_until.map(|at| at.minute()).unwrap_or_default()
            ),
        ),
        "bot_wall" => (
            "bot_wall",
            format!(
                "{name}'s website blocks automated tracking. Ask {name} directly, or record \
                 updates with courier update {} \"...\"",
                r.id
            ),
        ),
        "site_not_confirmed" => (
            "site_not_confirmed",
            format!(
                "{name}'s website could not be confirmed, so your login was not sent anywhere. \
                 Try again later."
            ),
        ),
        // tracked, lookup_failed, looking_up, needs_login, login_refused, needs_person, number_not_found,
        // no_online_tracking: already the user's side, said as it is.
        _ => detail_stage(r, latest_job),
    }
}

/// The shipment's status as a sentence: "Status: in transit (last update ...)."
fn status_sentence(r: &RequestRow) -> (&'static str, String) {
    let status = serde_json::to_value(r.shipment_status)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_ascii_lowercase().replace('_', " ")))
        .unwrap_or_else(|| "unknown".into());
    let mut message = match r.last_event_at {
        Some(at) => format!("Status: {status} (last update {} UTC).", at.minute()),
        None => format!("Status: {status}."),
    };
    // The courier's newest wording is not classified yet (A9): said beside the status, so a
    // new kind of update is not hidden behind the last known one.
    if r.latest_normalized == Some(ShipmentStatus::Unknown)
        && let Some(raw) = &r.latest_raw_status
    {
        let shown: String = crate::text::shown(raw).chars().take(80).collect();
        let name = &r.provider_name;
        match provisional(r) {
            // A courier's words no mapping classifies yet (2026-12-09; most often a new courier's,
            // waiting for an admin-approved mapping, but any courier's): what they most likely
            // mean is shown, said to be provisional, and never applied.
            Some(guess) if r.shipment_status == ShipmentStatus::Unknown => {
                let guess = status_words(guess);
                message = match r.last_event_at {
                    Some(at) => format!(
                        "Status: {guess} (provisional: {name} says \"{shown}\"; last update {} UTC).",
                        at.minute()
                    ),
                    None => format!("Status: {guess} (provisional: {name} says \"{shown}\")."),
                };
            }
            Some(guess) => message.push_str(&format!(
                " {name} says \"{shown}\" (not yet classified; provisionally {}).",
                status_words(guess)
            )),
            None => message.push_str(&format!(" {name} says \"{shown}\" (not yet classified).")),
        }
    }
    ("tracked", message)
}

/// A status in words: "out for delivery".
fn status_words(status: ShipmentStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_ascii_lowercase().replace('_', " ")))
        .unwrap_or_else(|| "unknown".into())
}

/// The status the courier's newest wording most likely means while no mapping classifies it
/// (2026-12-09), shown as provisional only: the AI's proposal no admin decided yet, or, for
/// one of the codes of `adapters/india.py` that new adapters report, the status the new
/// adapter's migration maps it to (`ai_repair/scaffold.py`, `_MAPPINGS`). None otherwise.
/// It holds for any courier, not only new ones: a hand-written adapter's unmapped raw word
/// that happens to be one of those codes ("delivered") is shown as provisional too. That is
/// only display, never applied, so it is left so on purpose.
pub fn provisional(r: &RequestRow) -> Option<ShipmentStatus> {
    if r.latest_normalized != Some(ShipmentStatus::Unknown) {
        return None;
    }
    r.latest_proposed
        .filter(|s| *s != ShipmentStatus::Unknown)
        .or_else(|| r.latest_raw_status.as_deref().and_then(standard_code))
}

/// The status of one of the codes `adapters/india.py`'s `status_code` gives, as every new
/// adapter's migration maps it (`ai_repair/scaffold.py`, `_MAPPINGS`).
fn standard_code(raw: &str) -> Option<ShipmentStatus> {
    Some(match raw {
        "booked" => ShipmentStatus::Created,
        "picked-up" => ShipmentStatus::PickedUp,
        "in-transit" => ShipmentStatus::InTransit,
        "out-for-delivery" => ShipmentStatus::OutForDelivery,
        "delivered" => ShipmentStatus::Delivered,
        "undelivered" => ShipmentStatus::Exception,
        "returned" => ShipmentStatus::Returned,
        _ => return None,
    })
}

/// " This number looks like a UPS number." for a number the courier does not know that has the
/// shape of a recognised format the courier's own examples do not have (A13).
/// A stored number kind as a sentence says it: "an LR", "an AWB", "a docket".
fn kind_name(kind: &str) -> String {
    let word = match kind {
        "LR" => "an LR",
        "AWB" => "an AWB",
        "DOCKET" => "a docket",
        "CONSIGNMENT" => "a consignment",
        "CNOTE" => "a C-note",
        "WAYBILL" => "a waybill",
        "GR" => "a GR",
        "BILTY" => "a bilty",
        _ => "another",
    };
    word.to_string()
}

fn looks_like(r: &RequestRow) -> String {
    use crate::domain::number_kinds;
    let Some(kind) = number_kinds::recognise(&r.tracking_number) else {
        return String::new();
    };
    if r.number_examples
        .iter()
        .any(|e| number_kinds::recognise(e) == Some(kind))
    {
        return String::new();
    }
    format!(
        " This number looks like {}.",
        number_kinds::family_name(kind)
    )
}

/// Where a request stands in the backend: a stage word and a plain sentence (Phase 3; shown to
/// platform admins only since Phase 9). The first rule that holds wins. The sentence names the
/// courier and says what happens next; it never carries `build_failure` or anything the AI
/// wrote, which can hold a stranger's page text.
pub fn detail_stage(r: &RequestRow, latest_job: Option<&JobView>) -> (&'static str, String) {
    let name = r.provider_name.as_str();
    let status = r.provider_status.as_str();
    let failure = r.build_failure.as_deref().unwrap_or_default();
    let published = r.task_status.as_deref() == Some("published");
    match status {
        // First: held secrets or a site waiting change nothing for a courier that has no online
        // tracking (Phase 7.1). Said plainly, with what the user can do.
        "no_online_tracking" => (
            "no_online_tracking",
            format!(
                "{name} has no online tracking. Ask them directly, or record updates with: \
                 courier update {} \"what they said\"",
                r.id
            ),
        ),
        // Its login cannot be sent to a site the system could not confirm (Phase 9, 1.3): said
        // before the held login, which is never sent there.
        "failed" if failure == crate::services::discovery::SITE_NOT_TRUSTED_FAILURE => (
            "site_not_confirmed",
            format!("{name}'s website could not be confirmed well enough to send a login to it."),
        ),
        // The courier closed its tracking (A17): its requests ended, and the successor, if
        // one is named, is the courier to track new parcels with.
        _ if r.retired_at.is_some() => {
            let mut message = format!("{name} has closed its tracking.");
            if let Some(successor) = &r.successor_name {
                message.push_str(&format!(" Track new parcels with {successor}."));
            }
            ("retired", message)
        }
        // Its website shows a bot-protection page to every lookup (A19): not the system's to
        // get past.
        "failed" if failure == crate::services::repairs::BOT_WALL_FAILURE => (
            "bot_wall",
            format!("{name}'s website blocks automated tracking."),
        ),
        // An admin switched the courier off (its chosen site rejected, say): nothing is
        // looked up.
        _ if !r.provider_enabled => (
            "switched_off",
            format!("{name} is switched off by an administrator."),
        ),
        "building" if r.discovery.as_deref() == Some("searching") && !r.secrets_held => {
            ("searching_site", format!("Looking for {name}'s website."))
        }
        _ if (status == "building" && r.discovery.as_deref() == Some("waiting"))
            || r.secrets_held =>
        {
            (
                "waiting_site_approval",
                format!(
                    "Waiting for an administrator to confirm {name}'s website. Your key or \
                     password is stored encrypted and is not sent anywhere until then."
                ),
            )
        }
        "building" if r.pending_host.is_some() => (
            "needs_host",
            format!(
                "Waiting for an administrator to allow {} for {name}.",
                r.pending_host.as_deref().unwrap_or_default()
            ),
        ),
        "building" if r.needs_login_since.is_some() => ("needs_login", needs_login_message(r)),
        // The build asks this request's user for a code, a picture check or a sign-in
        // (2026-12-09): said plainly, with the command that answers it.
        "building" if r.build_question_kind.is_some() => {
            ("needs_person", build_question_message(r))
        }
        // The adapter is there already (the automatic update can deploy a merge before the
        // Engine hears of it): it is being installed, not waiting for a review (2026-12-09).
        "building" if published && r.task_merged_at.is_none() && !r.adapter_ready => (
            "waiting_review",
            format!("The new {name} reader is waiting for the owner's review."),
        ),
        "building" if published => (
            "deploying",
            format!("The new {name} reader is being installed."),
        ),
        "building" => (
            "building",
            format!("Teaching the system to read {name}'s tracking. Your lookup starts by itself."),
        ),
        "failed" if failure == crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE => {
            ("needs_login", needs_login_message(r))
        }

        "failed" if r.waiting_for_login => (
            "login_refused",
            format!(
                "{name} refused the stored login. Your organization's admin must store a new one."
            ),
        ),
        // Its build starts again by itself (Phase 7.4).
        "failed" if r.next_round_at.is_some() => (
            "retry_scheduled",
            format!(
                "The system could not learn to read {name} yet. It tries again by itself after \
                 {} UTC.",
                r.next_round_at.map(|at| at.minute()).unwrap_or_default()
            ),
        ),
        "failed"
            if failure == crate::services::discovery::REJECTED_FAILURE
                || failure == crate::services::discovery::SITE_NOT_FOUND_FAILURE
                || failure.contains("could not be found") =>
        {
            (
                "site_not_found",
                format!(
                    "{name}'s website could not be found. Try again with its link \
                     (courier track --extra)."
                ),
            )
        }
        "failed" => (
            "failed",
            format!("The system could not learn to read {name}. An administrator can try again."),
        ),
        // A live courier that needs a login nobody in this request's scope gave (Phase 6):
        // the request is kept and waits for it.
        "live" if r.login_missing && latest_job.is_none() => {
            ("needs_login", needs_login_message(r))
        }
        // The site answered with a bot wall (A19), or stopped answering (A17): looked up
        // again when the breaker ends.
        _ if r.bot_wall_since.is_some() && !latest_job.is_some_and(|j| !j.status.is_terminal()) => {
            (
                "bot_wall",
                format!("{name}'s website blocks automated tracking."),
            )
        }
        _ if r.breaker_until.is_some() && !latest_job.is_some_and(|j| !j.status.is_terminal()) => (
            "courier_unreachable",
            format!(
                "Could not reach {name}; trying again at {} UTC.",
                r.breaker_until.map(|at| at.minute()).unwrap_or_default()
            ),
        ),
        _ if r.under_repair => (
            "under_repair",
            format!("{name}'s reader is being repaired. Lookups resume by themselves."),
        ),
        _ if r.needs_person => ("needs_person", needs_person_message(r)),
        _ if latest_job.is_some_and(|j| !j.status.is_terminal()) => {
            ("looking_up", "Looking the parcel up.".to_string())
        }
        // No lookup yet, but one starts within minutes (2026-12-09).
        _ if r.lookup_soon => ("looking_up", "Looking the parcel up.".to_string()),
        // The courier answered that it does not know the number, and never showed it: say so
        // plainly, and when it is asked again by itself (a new consignment can appear hours
        // after booking).
        _ if r.not_found_checks > 0 && r.last_event_at.is_none() && latest_job.is_some() => {
            let number = r.tracking_number.as_str();
            let mut message = format!(
                "{name} does not know number {number}: check it and try again.{}",
                looks_like(r)
            );
            if let Some(at) = r.next_poll_at {
                message.push_str(&format!(
                    " It is looked up again by itself at {} UTC.",
                    at.minute()
                ));
            }
            ("number_not_found", message)
        }
        // The lookup failed for good and the courier never showed the parcel: why, and what
        // happens next ("Status: unknown." said neither).
        _ if r.last_event_at.is_none()
            && r.latest_raw_status.is_none()
            && r.shipment_status == ShipmentStatus::Unknown
            && latest_job.is_some_and(|j| {
                // Nobody answered what the courier asked: EXPIRED; an operator ended it: CANCELLED.
                matches!(
                    j.status,
                    ExecutionStatus::Failed | ExecutionStatus::Expired | ExecutionStatus::Cancelled
                )
            }) =>
        {
            let class = latest_job.and_then(|j| j.last_error_class);
            let why = if latest_job.is_some_and(|j| j.status == ExecutionStatus::Cancelled) {
                "it was stopped".to_owned()
            } else {
                why_it_failed(name, class)
            };
            let later = r.next_poll_at.filter(|at| *at > Timestamp::now());
            let next = match (class, later) {
                // Asking again is refused until then, and so is the next poll.
                (Some(ErrorClass::AuthInvalid), _) => {
                    "Your organization's admin must store a new login; then track the same number \
                     again."
                        .to_owned()
                }
                (Some(ErrorClass::Disabled), _) => {
                    "Track the same number again once the courier is back.".to_owned()
                }
                (_, Some(at)) => format!(
                    "It is tried again by itself at {} UTC, or now if you track the same number again.",
                    at.minute()
                ),
                // The courier's program is being repaired: its failed lookups run again after
                // (`repairs::look_up_again`), if the repair works.
                _ if r.task_open => {
                    "The system is working on it. You can also track the same number again."
                        .to_owned()
                }
                _ => "Track the same number again to try once more.".to_owned(),
            };
            (
                "lookup_failed",
                format!("The lookup did not work: {why}. {next}"),
            )
        }
        _ => status_sentence(r),
    }
}

/// Why a lookup failed, for its user: what the courier's website did or what was missing,
/// never a step of the system.
fn why_it_failed(name: &str, class: Option<ErrorClass>) -> String {
    use ErrorClass as E;
    match class {
        Some(E::NetworkTimeout | E::NetworkConnect | E::Http5xx) => {
            format!("{name}'s website did not answer properly")
        }
        Some(E::AdapterTimeout) => format!("{name}'s website took too long"),
        Some(E::RateLimited) => format!("{name}'s website was asked too often"),
        Some(E::Blocked) => format!("{name}'s website refused it"),
        Some(E::AuthInvalid | E::AuthExpired) => format!("{name} did not accept the login"),
        Some(E::ParseError | E::SchemaDrift) => {
            format!("{name}'s website showed something unexpected")
        }
        Some(E::InterventionExpired) => format!("nobody answered what {name} asked in time"),
        Some(E::ChallengeLimitExceeded) => format!("{name} did not accept the answers given"),
        Some(E::AmbiguousLookup) => {
            format!("the answer was sent to {name}, but nothing came back")
        }
        Some(E::Disabled) => "it was stopped while the courier was paused".to_owned(),
        Some(E::NotPossible) => format!("{name} cannot do this"),
        Some(
            E::Internal
            | E::Unknown
            | E::SessionLost
            | E::DeliveryLimitExceeded
            | E::QueueWaitExceeded
            | E::WorkerLost,
        )
        | None => "something went wrong on our side".to_owned(),
    }
}

/// The command that gives what a request at `stage` waits for (2026-12-09), kept out of the
/// message: `courier track` asks for it in place, and only someone not waiting there needs it.
pub fn next_command(stage: &str, r: &RequestRow) -> Option<String> {
    match stage {
        "needs_person" if r.requester_answers || r.build_question_kind.is_some() => {
            Some(format!("courier answer {}", r.id))
        }
        "needs_login" => Some(format!("courier login-for {}", r.id)),
        _ => None,
    }
}

/// What the courier asks a person for, by the challenge's kind: one wording for a lookup's
/// challenge and a build's question (2026-12-09).
fn asks_for(kind: Option<&str>) -> &'static str {
    match kind {
        Some("otp") => "a one-time code sent to you",
        Some("captcha") => "a picture check",
        Some("login" | "relogin") => "your login",
        // A signed-in session, or the customer's own details (2026-12-10): the question says which.
        Some("session") => "a few details",
        _ => "a code or a picture check",
    }
}

/// What a request whose lookup waits for a person says (Phase 10, B3/B4): what the courier
/// asks for, by the challenge's kind, and, when the requester may not answer (a challenge on
/// the platform's own login), that the service's staff answer it. Never a command
/// ([`next_command`]).
fn needs_person_message(r: &RequestRow) -> String {
    let name = r.provider_name.as_str();
    let what = asks_for(r.needs_person_kind.as_deref());
    if r.requester_answers {
        return format!("{name} asks for {what}.");
    }
    // Only the service's staff may answer (2026-12-09: said plainly, as what the staff do).
    match r.needs_person_kind.as_deref() {
        // Held from the user after too many wrong codes (2026-12-10), or a lookup nobody
        // started: said so, since the code itself goes to the customer's phone.
        Some("otp") => format!(
            "{name} asks for a one-time code that the service's staff must answer now (for \
             example after too many wrong codes); the lookup goes on by itself once they do."
        ),
        Some("captcha") => format!(
            "{name} asks the service's staff to solve a picture check; the lookup goes on by \
             itself once they do."
        ),
        Some("login" | "relogin" | "session") => format!(
            "{name} asks the service's staff to sign in; the lookup goes on by itself once \
             they do."
        ),
        _ => format!(
            "{name} is waiting for the service's staff; the lookup goes on by itself once they \
             answer."
        ),
    }
}

/// What a request waiting for a login says: the kinds the courier asks for in plain words,
/// and the command that gives them. Never a value; kinds are the canonical names only.
fn needs_login_message(r: &RequestRow) -> String {
    // Who signs in first, then the secret: "(email or username, password)".
    const ORDER: [&str; 7] = [
        "api_key",
        "token",
        "username",
        "password",
        "client_id",
        "client_secret",
        "account_code",
    ];
    let words: Vec<&str> = ORDER
        .iter()
        .filter(|kind| r.credential_kinds.iter().any(|k| k == *kind))
        .filter_map(|kind| {
            Some(match *kind {
                "api_key" => "API key",
                "token" => "token",
                "username" => "email or username",
                "password" => "password",
                "client_id" => "client ID",
                "client_secret" => "client secret",
                "account_code" => "account code",
                _ => return None,
            })
        })
        .collect();
    let what = if words.is_empty() {
        String::new()
    } else {
        format!(" ({})", words.join(", "))
    };
    format!(
        "{} needs your login{what}. The lookup starts by itself once it is given.",
        r.provider_name
    )
}

/// What a request whose courier's build asks its user something says (2026-12-09): what the
/// courier asks for, by the question's kind, worded as for a lookup's challenge. Never the
/// question's own text, which the AI wrote after reading the courier's site, nor a command
/// ([`next_command`]).
fn build_question_message(r: &RequestRow) -> String {
    let name = r.provider_name.as_str();
    match r.build_question_kind.as_deref() {
        Some(kind @ ("otp" | "captcha" | "login" | "relogin" | "session")) => {
            format!("{name} asks for {}.", asks_for(Some(kind)))
        }
        _ => format!("{name} asks you something."),
    }
}

#[derive(Debug, Serialize)]
pub struct EventView {
    pub id: Uuid,
    /// The provider's own wording, always preserved.
    pub raw_status: String,
    pub raw_description: Option<String>,
    pub normalized_status: ShipmentStatus,
    pub occurred_at: Timestamp,
    pub location: Option<LocationView>,
    /// `courier`, or `manual`: recorded by a user of the organization (Phase 7.2), whose
    /// email is `recorded_by` (null for the courier's own events).
    pub source: String,
    pub recorded_by: Option<String>,
    /// `exact`; `date` when the courier gave a day only (its local midnight); `none` when it
    /// gave no date (the time it was seen).
    pub time_precision: String,
    /// The courier stopped showing it (A6): kept for the record, not the status.
    pub withdrawn: bool,
}

impl From<EventRow> for EventView {
    fn from(e: EventRow) -> Self {
        EventView {
            id: e.id,
            raw_status: e.raw_status,
            raw_description: e.raw_description,
            normalized_status: e.normalized_status,
            occurred_at: e.occurred_at,
            location: LocationView::from_stored(e.location.as_ref()),
            source: e.source,
            recorded_by: e.recorded_by,
            time_precision: e.time_precision,
            withdrawn: e.withdrawn,
        }
    }
}

/// An update a user records for a request (Phase 7.2): what the courier told them by phone or
/// at its counter.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualUpdateBody {
    pub description: String,
    /// CREATED, PICKED_UP, IN_TRANSIT, OUT_FOR_DELIVERY, DELIVERED, RETURNED or EXCEPTION;
    /// left out: a note (UNKNOWN).
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub place: Option<String>,
    /// RFC 3339; left out: now.
    #[serde(default)]
    pub occurred_at: Option<String>,
}

#[cfg(test)]
mod stage_tests {
    use super::*;

    const SENTINEL: &str = "SENTINEL-FAILURE-TEXT from a stranger's page";

    fn row() -> RequestRow {
        RequestRow {
            id: Uuid::now_v7(),
            provider_code: "skyking".into(),
            provider_name: "Sky King".into(),
            provider_status: "building".into(),
            tracking_number: "SK1".into(),
            reference: None,
            shipment_status: ShipmentStatus::Unknown,
            last_event_at: None,
            next_poll_at: None,
            archived_at: None,
            created_at: Timestamp::now(),
            eta: None,
            origin: None,
            destination: None,
            weight_value: None,
            weight_unit: None,
            more_details: None,
            details_events: None,
            details_at: None,
            job_id: None,
            job_status: None,
            job_attempt: None,
            job_max_attempts: None,
            job_trigger: None,
            job_outcome: None,
            job_last_error_class: None,
            job_execution_count: None,
            job_created_at: None,
            job_completed_at: None,
            job_run_state: None,
            job_challenge_kind: None,
            discovery: None,
            waiting_for_login: false,
            build_failure: Some(SENTINEL.into()),
            task_status: None,
            task_merged_at: None,
            needs_person: false,
            needs_person_kind: None,
            requester_answers: false,
            under_repair: false,
            secrets_held: false,
            requested_by: None,
            needs_login_since: None,
            credential_kinds: Vec::new(),
            pending_host: None,
            login_missing: false,
            not_found_checks: 0,
            number_type: None,
            next_round_at: None,
            first_result_at: None,
            provider_enabled: true,
            breaker_until: None,
            bot_wall_since: None,
            retired_at: None,
            successor_name: None,
            lookup_number: None,
            number_examples: Vec::new(),
            latest_raw_status: None,
            latest_raw_description: None,
            latest_occurred_at: None,
            latest_normalized: None,
            retry_at: None,
            retry_offline: false,
            task_open: false,
            early_result: false,
            build_question_kind: None,
            adapter_ready: false,
            lookup_soon: false,
            latest_proposed: None,
        }
    }

    fn running_job() -> JobView {
        JobView {
            id: Uuid::now_v7(),
            status: ExecutionStatus::Processing,
            attempt: 1,
            max_attempts: 3,
            trigger: JobTrigger::Initial,
            outcome: None,
            last_error_class: None,
            execution_count: 1,
            created_at: Timestamp::now(),
            completed_at: None,
            progress: None,
            notice: None,
            exception: None,
        }
    }

    #[test]
    fn a_request_is_in_progress_only_while_the_system_works_on_it_now() {
        let soon = Timestamp::now() + time::Duration::minutes(2);
        let later = Timestamp::now() + time::Duration::minutes(10);
        let building = |retry_at, task_open| RequestRow {
            retry_at,
            task_open,
            ..row()
        };
        assert!(in_progress("building", &building(None, false), None));
        assert!(in_progress(
            "searching_site",
            &building(Some(soon), false),
            None
        ));
        assert!(!in_progress(
            "searching_site",
            &building(Some(later), false),
            None
        ));
        assert!(in_progress("building", &building(Some(later), true), None));
        for waiting in [
            "waiting_review",
            "waiting_site_approval",
            "needs_host",
            "retry_scheduled",
        ] {
            assert!(!in_progress(waiting, &row(), None), "{waiting}");
        }
        assert!(in_progress("looking_up", &row(), Some(&running_job())));
        assert!(!in_progress("tracked", &row(), None));
    }

    #[test]
    fn a_try_that_could_not_reach_the_internet_says_so_with_its_time() {
        let at = Timestamp::now() + time::Duration::minutes(5);
        let offline = RequestRow {
            discovery: Some("searching".into()),
            retry_at: Some(at),
            retry_offline: true,
            ..row()
        };
        let (word, message) = stage(&offline, None);
        assert_eq!(word, "looking_up");
        assert_eq!(
            message,
            format!(
                "Sky King: couldn't reach the internet; trying again at {} UTC.",
                at.minute()
            )
        );
        assert!(!message.contains("SENTINEL"));
    }

    #[test]
    fn a_request_waiting_for_an_administrator_never_says_when_the_next_try_is() {
        let at = Timestamp::now() + time::Duration::minutes(5);
        for (discovery, pending_host) in
            [(Some("waiting"), None), (None, Some("api.other.example"))]
        {
            let waiting = RequestRow {
                discovery: discovery.map(Into::into),
                pending_host: pending_host.map(Into::into),
                retry_at: Some(at),
                ..row()
            };
            let (word, message) = stage(&waiting, None);
            assert_eq!(word, "looking_up");
            assert!(!message.contains("next is at"), "{message}");
            assert!(!message.contains("trying again at"), "{message}");
            let (detail, _) = detail_stage(&waiting, None);
            assert!(
                ["waiting_site_approval", "needs_host"].contains(&detail),
                "{detail}"
            );
            assert!(!in_progress(detail, &waiting, None), "{detail}");
        }
    }

    #[test]
    fn every_stage_has_a_plain_message_and_never_the_failure_text() {
        let live = |mut r: RequestRow| {
            r.provider_status = "live".into();
            r
        };
        let failed = |mut r: RequestRow| {
            r.provider_status = "failed".into();
            r
        };
        let cases: Vec<(&str, RequestRow, Option<JobView>)> = vec![
            (
                "searching_site",
                RequestRow {
                    discovery: Some("searching".into()),
                    ..row()
                },
                None,
            ),
            (
                "waiting_site_approval",
                RequestRow {
                    discovery: Some("waiting".into()),
                    ..row()
                },
                None,
            ),
            (
                "waiting_site_approval",
                RequestRow {
                    secrets_held: true,
                    ..live(row())
                },
                None,
            ),
            ("building", row(), None),
            (
                "waiting_review",
                RequestRow {
                    task_status: Some("published".into()),
                    ..row()
                },
                None,
            ),
            (
                "deploying",
                RequestRow {
                    task_status: Some("published".into()),
                    task_merged_at: Some(Timestamp::now()),
                    ..row()
                },
                None,
            ),
            (
                "needs_login",
                RequestRow {
                    build_failure: Some(
                        crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE.into(),
                    ),
                    waiting_for_login: true,
                    ..failed(row())
                },
                None,
            ),
            (
                "login_refused",
                RequestRow {
                    waiting_for_login: true,
                    ..failed(row())
                },
                None,
            ),
            (
                "site_not_found",
                RequestRow {
                    build_failure: Some(format!(
                        "the courier's site could not be found ({SENTINEL})"
                    )),
                    ..failed(row())
                },
                None,
            ),
            ("failed", failed(row()), None),
            (
                "under_repair",
                RequestRow {
                    under_repair: true,
                    ..live(row())
                },
                None,
            ),
            (
                "needs_person",
                RequestRow {
                    needs_person: true,
                    ..live(row())
                },
                None,
            ),
            ("looking_up", live(row()), Some(running_job())),
            ("tracked", live(row()), None),
        ];
        for (expected, row, job) in cases {
            let (stage, message) = detail_stage(&row, job.as_ref());
            assert_eq!(stage, expected, "{message}");
            assert!(!message.contains("SENTINEL"), "{stage}: {message}");
            assert!(!message.trim().is_empty());
            assert!(message.ends_with('.'), "{message}");
        }
    }

    #[test]
    fn stage_messages_for_needs_login_and_needs_host_hold_no_secret() {
        let paused = RequestRow {
            needs_login_since: Some(Timestamp::now()),
            credential_kinds: vec!["api_key".into(), "SENTINEL-KIND".into(), "client_id".into()],
            ..row()
        };
        let (stage_word, message) = detail_stage(&paused, None);
        assert_eq!(stage_word, "needs_login");
        assert!(message.contains("(API key, client ID)"), "{message}");
        // The command is in `next`, not in the sentence (2026-12-09).
        assert!(!message.contains("courier "), "{message}");
        assert_eq!(
            next_command(stage_word, &paused),
            Some(format!("courier login-for {}", paused.id))
        );
        assert!(!message.contains("SENTINEL"), "{message}");
        assert!(message.ends_with('.'));

        let failed = RequestRow {
            provider_status: "failed".into(),
            waiting_for_login: true,
            build_failure: Some(crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE.into()),
            ..row()
        };
        let (stage_word, message) = detail_stage(&failed, None);
        assert_eq!(stage_word, "needs_login");
        assert!(
            message.contains("needs your login. The lookup starts"),
            "{message}"
        );

        let live = RequestRow {
            provider_status: "live".into(),
            login_missing: true,
            credential_kinds: vec!["username".into(), "password".into()],
            ..row()
        };
        assert_eq!(detail_stage(&live, None).0, "needs_login");
        // Once a lookup ran, the request shows the lookup, not the missing login.
        assert_eq!(detail_stage(&live, Some(&running_job())).0, "looking_up");

        let host = RequestRow {
            pending_host: Some("api.other.example".into()),
            ..row()
        };
        let (stage_word, message) = detail_stage(&host, None);
        assert_eq!(stage_word, "needs_host");
        assert_eq!(
            message,
            "Waiting for an administrator to allow api.other.example for Sky King."
        );
        assert!(!message.contains("SENTINEL"));
    }

    #[test]
    fn a_courier_with_no_online_tracking_says_so_first_and_names_the_update_command() {
        // Even with secrets held or a site waiting, the plain answer comes first.
        let offline = RequestRow {
            provider_status: "no_online_tracking".into(),
            secrets_held: true,
            discovery: Some("waiting".into()),
            build_failure: Some(SENTINEL.into()),
            ..row()
        };
        let (stage_word, message) = detail_stage(&offline, None);
        assert_eq!(stage_word, "no_online_tracking");
        assert_eq!(
            message,
            format!(
                "Sky King has no online tracking. Ask them directly, or record updates with: \
                 courier update {} \"what they said\"",
                offline.id
            )
        );
        assert!(!message.contains("SENTINEL"));
    }

    #[test]
    fn a_failed_build_with_a_round_to_come_says_the_day_it_tries_again() {
        let at = Timestamp::parse_rfc3339("2026-12-09T08:00:00Z").unwrap();
        let failed = RequestRow {
            provider_status: "failed".into(),
            build_failure: Some(SENTINEL.into()),
            next_round_at: Some(at),
            ..row()
        };
        let (stage_word, message) = detail_stage(&failed, None);
        assert_eq!(stage_word, "retry_scheduled");
        assert_eq!(
            message,
            "The system could not learn to read Sky King yet. It tries again by itself after \
             2026-12-09 08:00 UTC."
        );
        // Waiting for a login wins: storing one starts the build, not the calendar.
        let login = RequestRow {
            waiting_for_login: true,
            ..failed
        };
        assert_eq!(detail_stage(&login, None).0, "login_refused");
        // An update the user recorded by hand on it (Phase 10, B10): shown, and nothing says
        // the parcel is checked again, since nothing is looked up until the courier is read.
        let recorded = RequestRow {
            provider_status: "failed".into(),
            build_failure: Some(SENTINEL.into()),
            next_round_at: Some(at),
            last_event_at: Some(at),
            ..row()
        };
        let (stage_word, message) = stage(&recorded, None);
        assert_eq!(stage_word, "tracked");
        assert!(message.starts_with("Status: "), "{message}");
        assert!(!message.contains("checked again"), "{message}");
        assert!(
            message.ends_with("the system tries again by itself after 2026-12-09 08:00 UTC."),
            "{message}"
        );
    }

    #[test]
    fn a_number_the_courier_does_not_know_is_said_plainly_with_the_next_check() {
        let finished = JobView {
            status: ExecutionStatus::Completed,
            outcome: Some(JobOutcome::NotFound),
            completed_at: Some(Timestamp::now()),
            ..running_job()
        };
        let row = RequestRow {
            provider_status: "live".into(),
            tracking_number: "AB 12/3".into(),
            not_found_checks: 1,
            next_poll_at: Some(Timestamp::parse_rfc3339("2026-12-08T22:15:58.246491Z").unwrap()),
            ..row()
        };
        let (stage_word, message) = detail_stage(&row, Some(&finished));
        assert_eq!(stage_word, "number_not_found");
        // To the minute, as every other time a user is told (Phase 10, B8).
        assert!(
            message.ends_with("looked up again by itself at 2026-12-08 22:15 UTC."),
            "{message}"
        );
        assert!(
            message.starts_with("Sky King does not know number AB 12/3: check it"),
            "{message}"
        );
        assert!(message.contains("looked up again by itself"), "{message}");
        assert!(!message.contains("SENTINEL"));
        // After the last re-check nothing more is promised.
        let stopped = RequestRow {
            next_poll_at: None,
            ..row
        };
        assert!(
            !detail_stage(&stopped, Some(&finished))
                .1
                .contains("again by itself")
        );
        // While a lookup runs, the lookup is shown.
        assert_eq!(detail_stage(&stopped, Some(&running_job())).0, "looking_up");
    }

    /// Every backend arm, as a row and a lookup: (detail word, row, job).
    fn every_detail_arm() -> Vec<(&'static str, RequestRow, Option<JobView>)> {
        let live = |mut r: RequestRow| {
            r.provider_status = "live".into();
            r
        };
        let failed = |mut r: RequestRow| {
            r.provider_status = "failed".into();
            r
        };
        let finished = JobView {
            status: ExecutionStatus::Completed,
            outcome: Some(JobOutcome::NotFound),
            completed_at: Some(Timestamp::now()),
            ..running_job()
        };
        vec![
            (
                "searching_site",
                RequestRow {
                    discovery: Some("searching".into()),
                    ..row()
                },
                None,
            ),
            (
                "waiting_site_approval",
                RequestRow {
                    discovery: Some("waiting".into()),
                    ..row()
                },
                None,
            ),
            (
                "waiting_site_approval",
                RequestRow {
                    secrets_held: true,
                    ..live(row())
                },
                None,
            ),
            (
                "needs_host",
                RequestRow {
                    pending_host: Some("api.x.example".into()),
                    ..row()
                },
                None,
            ),
            (
                "needs_login",
                RequestRow {
                    needs_login_since: Some(Timestamp::now()),
                    ..row()
                },
                None,
            ),
            (
                "waiting_review",
                RequestRow {
                    task_status: Some("published".into()),
                    ..row()
                },
                None,
            ),
            (
                "deploying",
                RequestRow {
                    task_status: Some("published".into()),
                    task_merged_at: Some(Timestamp::now()),
                    ..row()
                },
                None,
            ),
            ("building", row(), None),
            (
                "needs_login",
                RequestRow {
                    build_failure: Some(
                        crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE.into(),
                    ),
                    ..failed(row())
                },
                None,
            ),
            (
                "site_not_confirmed",
                RequestRow {
                    build_failure: Some(
                        crate::services::discovery::SITE_NOT_TRUSTED_FAILURE.into(),
                    ),
                    ..failed(row())
                },
                None,
            ),
            (
                "login_refused",
                RequestRow {
                    waiting_for_login: true,
                    ..failed(row())
                },
                None,
            ),
            (
                "retry_scheduled",
                RequestRow {
                    next_round_at: Some(Timestamp::now()),
                    ..failed(row())
                },
                None,
            ),
            (
                "site_not_found",
                RequestRow {
                    build_failure: Some(crate::services::discovery::SITE_NOT_FOUND_FAILURE.into()),
                    ..failed(row())
                },
                None,
            ),
            ("failed", failed(row()), None),
            (
                "switched_off",
                RequestRow {
                    provider_enabled: false,
                    ..live(row())
                },
                None,
            ),
            (
                "under_repair",
                RequestRow {
                    under_repair: true,
                    ..live(row())
                },
                None,
            ),
            (
                "needs_person",
                RequestRow {
                    needs_person: true,
                    ..live(row())
                },
                None,
            ),
            ("looking_up", live(row()), Some(running_job())),
            (
                "number_not_found",
                RequestRow {
                    not_found_checks: 1,
                    ..live(row())
                },
                Some(finished),
            ),
            (
                "no_online_tracking",
                RequestRow {
                    provider_status: "no_online_tracking".into(),
                    ..row()
                },
                None,
            ),
            ("tracked", live(row()), None),
            (
                "lookup_failed",
                live(row()),
                Some(JobView {
                    status: ExecutionStatus::Failed,
                    outcome: Some(JobOutcome::Failure),
                    last_error_class: Some(ErrorClass::Blocked),
                    ..running_job()
                }),
            ),
            // Phase 9: a site that does not answer (A17), a bot wall (A19), a retired courier.
            (
                "courier_unreachable",
                RequestRow {
                    breaker_until: Some(Timestamp::now() + time::Duration::hours(1)),
                    ..live(row())
                },
                None,
            ),
            (
                "bot_wall",
                RequestRow {
                    bot_wall_since: Some(Timestamp::now()),
                    ..live(row())
                },
                None,
            ),
            (
                "bot_wall",
                RequestRow {
                    build_failure: Some(crate::services::repairs::BOT_WALL_FAILURE.into()),
                    ..failed(row())
                },
                None,
            ),
            (
                "retired",
                RequestRow {
                    retired_at: Some(Timestamp::now()),
                    successor_name: Some("Sky Queen".into()),
                    provider_enabled: false,
                    ..live(row())
                },
                None,
            ),
        ]
    }

    #[test]
    fn a_retired_courier_names_its_successor_and_an_unreachable_one_says_when() {
        let arms = every_detail_arm();
        let said = |detail: &str| {
            let (_, row, job) = arms.iter().find(|(d, _, _)| *d == detail).unwrap();
            stage(row, job.as_ref())
        };
        assert_eq!(
            said("retired"),
            (
                "retired",
                "Sky King has closed its tracking. Track new parcels with Sky Queen.".to_string()
            )
        );
        let (word, message) = said("courier_unreachable");
        assert_eq!(word, "courier_unreachable");
        assert!(
            message.starts_with("Could not reach Sky King; trying again at "),
            "{message}"
        );
        assert!(message.ends_with(" UTC."), "{message}");
    }

    #[test]
    fn an_unclassified_newest_wording_is_shown_beside_the_status() {
        let says = RequestRow {
            shipment_status: ShipmentStatus::InTransit,
            latest_raw_status: Some("Held at customs \u{1b}[2J".into()),
            latest_normalized: Some(ShipmentStatus::Unknown),
            provider_status: "live".into(),
            ..row()
        };
        let (_, message) = stage(&says, None);
        assert!(
            message.ends_with("Sky King says \"Held at customs [2J\" (not yet classified)."),
            "{message}"
        );
        let classified = RequestRow {
            latest_normalized: Some(ShipmentStatus::InTransit),
            ..says
        };
        assert!(!stage(&classified, None).1.contains("not yet classified"));
    }

    #[test]
    fn no_user_message_names_a_backend_step() {
        const BANNED: [&str; 8] = [
            "build",
            "reader",
            "review",
            "approve",
            "administrator",
            "repair",
            "pull request",
            "rejected",
        ];
        for (detail, row, job) in every_detail_arm() {
            assert_eq!(
                detail_stage(&row, job.as_ref()).0,
                detail,
                "the row builds the arm"
            );
            let (word, message) = stage(&row, job.as_ref());
            let lower = message.to_lowercase();
            for banned in BANNED {
                assert!(!lower.contains(banned), "{detail} -> {word}: {message}");
                assert!(!word.contains(banned), "{detail} -> {word}");
            }
            assert!(!message.contains("SENTINEL"), "{detail}: {message}");
            assert!(!message.trim().is_empty());
        }
    }

    #[test]
    fn a_failed_lookup_says_why_and_what_happens_next() {
        let live = || RequestRow {
            provider_status: "live".into(),
            ..row()
        };
        let failed = |class| JobView {
            status: ExecutionStatus::Failed,
            last_error_class: class,
            ..running_job()
        };
        let said = |r: &RequestRow, class| stage(r, Some(&failed(class)));
        assert_eq!(
            said(&live(), Some(ErrorClass::Blocked)),
            (
                "lookup_failed",
                "The lookup did not work: Sky King's website refused it. Track the same number \
                 again to try once more."
                    .to_owned()
            )
        );
        for class in ErrorClass::ALL.iter().copied().map(Some).chain([None]) {
            let (word, message) = said(&live(), class);
            assert_eq!(word, "lookup_failed");
            assert!(!message.contains("unknown"), "{message}");
        }
        let polled = RequestRow {
            next_poll_at: Some(Timestamp::now() + time::Duration::hours(2)),
            ..live()
        };
        assert!(
            said(&polled, None)
                .1
                .contains("It is tried again by itself at ")
        );
        // A time that has passed (the courier is paused, say) is not promised.
        let past = RequestRow {
            next_poll_at: Some(Timestamp::now() - time::Duration::hours(2)),
            ..live()
        };
        assert!(!said(&past, None).1.contains("by itself"));
        // A refused login is not tried again, whatever is planned.
        let message = said(&polled, Some(ErrorClass::AuthInvalid)).1;
        assert!(message.contains("must store a new login") && !message.contains("by itself"));
        // A question nobody answered ends EXPIRED, a lookup an operator ended CANCELLED.
        for (status, why) in [
            (
                ExecutionStatus::Expired,
                "nobody answered what Sky King asked in time",
            ),
            (ExecutionStatus::Cancelled, "it was stopped"),
        ] {
            let class =
                (status == ExecutionStatus::Expired).then_some(ErrorClass::InterventionExpired);
            let job = JobView {
                status,
                ..failed(class)
            };
            let (word, message) = stage(&live(), Some(&job));
            assert_eq!(word, "lookup_failed");
            assert!(message.contains(why), "{message}");
        }
        let worked_on = RequestRow {
            task_open: true,
            ..live()
        };
        assert!(
            said(&worked_on, Some(ErrorClass::SchemaDrift)).1.ends_with(
                "The system is working on it. You can also track the same number again."
            )
        );
        // What the courier showed before stays what is said.
        let shown = RequestRow {
            last_event_at: Some(Timestamp::now()),
            shipment_status: ShipmentStatus::InTransit,
            ..live()
        };
        assert_eq!(said(&shown, Some(ErrorClass::Blocked)).0, "tracked");
    }

    #[test]
    fn backend_steps_read_as_looking_up_and_failures_as_not_available() {
        let plain: Vec<(&str, &str)> = every_detail_arm()
            .iter()
            .map(|(detail, row, job)| (*detail, stage(row, job.as_ref()).0))
            .collect();
        for (detail, word) in plain {
            let expected = match detail {
                "searching_site"
                | "waiting_site_approval"
                | "needs_host"
                | "waiting_review"
                | "deploying"
                | "building"
                | "retry_scheduled"
                | "under_repair" => "looking_up",
                "site_not_found" | "failed" | "switched_off" => "not_available",
                other => other,
            };
            assert_eq!(word, expected, "{detail}");
        }
    }

    #[test]
    fn a_held_login_is_said_to_go_only_to_the_couriers_own_website() {
        let held = RequestRow {
            secrets_held: true,
            provider_status: "live".into(),
            ..row()
        };
        let (word, message) = stage(&held, None);
        assert_eq!(word, "looking_up");
        assert_eq!(
            message,
            "Looking up your parcel at Sky King. Your login is kept encrypted and sent only to \
             Sky King's own website."
        );
    }

    #[test]
    fn a_build_that_read_the_parcel_shows_its_first_result() {
        let first = RequestRow {
            first_result_at: Some(Timestamp::now()),
            last_event_at: Some(Timestamp::now()),
            shipment_status: ShipmentStatus::InTransit,
            task_status: Some("published".into()),
            ..row()
        };
        let (word, message) = stage(&first, None);
        assert_eq!(word, "first_result");
        assert!(
            message.starts_with("Status: in transit (last update "),
            "{message}"
        );
        assert!(
            message.ends_with("First result; it is checked again by itself."),
            "{message}"
        );
        // The platform admin still sees the backend step behind it.
        assert_eq!(detail_stage(&first, None).0, "waiting_review");
    }

    #[test]
    fn a_number_the_found_site_does_not_know_is_said_while_the_courier_is_built() {
        let unknown = RequestRow {
            not_found_checks: 1,
            tracking_number: "ZZ 1".into(),
            ..row()
        };
        let (word, message) = stage(&unknown, None);
        assert_eq!(word, "number_not_found");
        assert_eq!(
            message,
            "Sky King does not know number ZZ 1: check it and try again. If it is a particular \
             kind of number, send it again with its kind (for example: ZZ 1 (LRN), or AWB ZZ 1)."
        );
        // Given with a kind, the message names it and says how to give another (2026-12-10).
        let as_lr = RequestRow {
            number_type: Some("LR".into()),
            ..unknown
        };
        let (_, message) = stage(&as_lr, None);
        assert!(
            message.ends_with(
                "It was looked up as an LR number; if it is another kind, send it again with \
                 that kind (for example: ZZ 1 (AWB))."
            ),
            "{message}"
        );
    }

    #[test]
    fn a_platform_admin_also_gets_the_backend_stage_and_others_only_the_plain_one() {
        let view = TrackingRequestView::for_caller(row(), true);
        assert_eq!(view.stage, "looking_up");
        assert_eq!(view.detail_stage, Some("building"));
        assert!(view.detail_message.as_deref().unwrap().contains("Teaching"));
        let plain = TrackingRequestView::for_caller(row(), false);
        assert_eq!(plain.detail_stage, None);
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("detail_stage").is_none(), "{json}");
        assert!(json.get("detail_message").is_none(), "{json}");
    }

    /// Phase 10, B3/B4: a challenge is described by its kind, and only one the requester may
    /// answer has a `next` command (2026-12-09: never in the sentence).
    #[test]
    fn a_challenge_is_described_by_its_kind_and_who_answers_it() {
        let row = || RequestRow {
            provider_status: "live".into(),
            needs_person: true,
            ..row()
        };
        for (kind, words) in [
            ("otp", "a one-time code sent to you"),
            ("captcha", "a picture check"),
            ("login", "your login"),
            ("relogin", "your login"),
            ("session", "a few details"),
        ] {
            let mine = RequestRow {
                needs_person_kind: Some(kind.into()),
                requester_answers: true,
                ..row()
            };
            let (stage, message) = detail_stage(&mine, None);
            assert_eq!(stage, "needs_person");
            assert!(message.contains(words), "{kind}: {message}");
            // No command in the sentence (2026-12-09): it is in `next`.
            assert!(!message.contains("courier "), "{message}");
            assert_eq!(
                next_command(stage, &mine),
                Some(format!("courier answer {}", mine.id))
            );
            let staff = RequestRow {
                requester_answers: false,
                ..mine
            };
            let (_, message) = detail_stage(&staff, None);
            assert!(message.contains("the service's staff"), "{kind}: {message}");
            assert!(
                message.contains("the lookup goes on by itself"),
                "{message}"
            );
            assert!(
                !message.contains("on the service's own account"),
                "{message}"
            );
            assert!(!message.contains("courier challenges"), "{message}");
            assert_eq!(next_command("needs_person", &staff), None);
            assert!(message.ends_with('.'), "{message}");
        }
    }
}
