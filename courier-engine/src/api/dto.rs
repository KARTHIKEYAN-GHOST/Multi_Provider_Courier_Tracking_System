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
}

impl From<JobRow> for JobView {
    fn from(j: JobRow) -> Self {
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
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TrackingRequestView {
    pub id: Uuid,
    pub provider_code: String,
    pub provider_name: String,
    /// Where the request stands, as a word a program can test (`searching_site`, `tracked`,
    /// ...; see [`stage`]).
    pub stage: &'static str,
    /// The same, as a plain sentence for a person. Never the build's failure text or the AI's.
    pub message: String,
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
    /// The shipment's most recent lookup job — how the lookup is going.
    pub latest_job: Option<JobView>,
    /// Phase 6: what a courier that needs a login asks for (names only, never a value), and a
    /// host the AI asked for that waits for a platform admin. Left out when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credential_kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_host: Option<String>,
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
    fn from(r: RequestRow) -> Self {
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
            }),
            _ => None,
        };
        let (stage, message) = stage(&r, latest_job.as_ref());
        TrackingRequestView {
            id: r.id,
            provider_code: r.provider_code,
            provider_name: r.provider_name,
            stage,
            message,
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
            weight: match (r.weight_value, r.weight_unit) {
                (Some(value), Some(unit)) => Some(WeightView { value, unit }),
                _ => None,
            },
            latest_job,
            credential_kinds: if stage == "needs_login" {
                r.credential_kinds
            } else {
                Vec::new()
            },
            pending_host: r.pending_host,
        }
    }
}

/// Where a request stands: a stage word and a plain sentence (Phase 3). The first rule that
/// holds wins. The sentence names the courier and says what happens next; it never carries
/// `build_failure` or anything the AI wrote, which can hold a stranger's page text.
pub fn stage(r: &RequestRow, latest_job: Option<&JobView>) -> (&'static str, String) {
    let name = r.provider_name.as_str();
    let status = r.provider_status.as_str();
    let failure = r.build_failure.as_deref().unwrap_or_default();
    let published = r.task_status.as_deref() == Some("published");
    match status {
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
        "building" if published && r.task_merged_at.is_none() => (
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
        "failed"
            if failure == crate::services::discovery::REJECTED_FAILURE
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
        _ if r.under_repair => (
            "under_repair",
            format!("{name}'s reader is being repaired. Lookups resume by themselves."),
        ),
        _ if r.needs_person => (
            "needs_person",
            format!("{name} asks for a code or a picture check. Run: courier challenges"),
        ),
        _ if latest_job.is_some_and(|j| !j.status.is_terminal()) => {
            ("looking_up", "Looking the parcel up.".to_string())
        }
        _ => {
            let status = serde_json::to_value(r.shipment_status)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_ascii_lowercase().replace('_', " ")))
                .unwrap_or_else(|| "unknown".into());
            let message = match r.last_event_at {
                Some(at) => format!("Status: {status} (last update {at})."),
                None => format!("Status: {status}."),
            };
            ("tracked", message)
        }
    }
}

/// What a request waiting for a login says: the kinds the courier asks for in plain words,
/// and the command that gives them. Never a value; kinds are the canonical names only.
fn needs_login_message(r: &RequestRow) -> String {
    let words: Vec<&str> = r
        .credential_kinds
        .iter()
        .filter_map(|kind| {
            Some(match kind.as_str() {
                "api_key" => "API key",
                "token" => "token",
                "username" => "username",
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
        "{} needs a login{what}. Give it with courier login-for {}, and the lookup starts by itself.",
        r.provider_name, r.id
    )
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
        }
    }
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
            discovery: None,
            waiting_for_login: false,
            build_failure: Some(SENTINEL.into()),
            task_status: None,
            task_merged_at: None,
            needs_person: false,
            under_repair: false,
            secrets_held: false,
            requested_by: None,
            needs_login_since: None,
            credential_kinds: Vec::new(),
            pending_host: None,
            login_missing: false,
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
            let (stage, message) = stage(&row, job.as_ref());
            assert_eq!(stage, expected, "{message}");
            assert!(!message.contains("SENTINEL"), "{stage}: {message}");
            assert!(!message.trim().is_empty());
            assert!(
                message.ends_with('.') || message.ends_with("challenges"),
                "{message}"
            );
        }
    }

    #[test]
    fn stage_messages_for_needs_login_and_needs_host_hold_no_secret() {
        let paused = RequestRow {
            needs_login_since: Some(Timestamp::now()),
            credential_kinds: vec!["api_key".into(), "SENTINEL-KIND".into(), "client_id".into()],
            ..row()
        };
        let (stage_word, message) = stage(&paused, None);
        assert_eq!(stage_word, "needs_login");
        assert!(message.contains("(API key, client ID)"), "{message}");
        assert!(
            message.contains(&format!("courier login-for {}", paused.id)),
            "{message}"
        );
        assert!(!message.contains("SENTINEL"), "{message}");
        assert!(message.ends_with('.'));

        let failed = RequestRow {
            provider_status: "failed".into(),
            waiting_for_login: true,
            build_failure: Some(crate::services::repairs::LOGIN_MISSING_BUILD_FAILURE.into()),
            ..row()
        };
        let (stage_word, message) = stage(&failed, None);
        assert_eq!(stage_word, "needs_login");
        assert!(message.contains("needs a login. Give it"), "{message}");

        let live = RequestRow {
            provider_status: "live".into(),
            login_missing: true,
            credential_kinds: vec!["username".into(), "password".into()],
            ..row()
        };
        assert_eq!(stage(&live, None).0, "needs_login");
        // Once a lookup ran, the request shows the lookup, not the missing login.
        assert_eq!(stage(&live, Some(&running_job())).0, "looking_up");

        let host = RequestRow {
            pending_host: Some("api.other.example".into()),
            ..row()
        };
        let (stage_word, message) = stage(&host, None);
        assert_eq!(stage_word, "needs_host");
        assert_eq!(
            message,
            "Waiting for an administrator to allow api.other.example for Sky King."
        );
        assert!(!message.contains("SENTINEL"));
    }
}
