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

/// A misspelt field (`refrence`) is refused, not silently dropped (audit 2026-12-04 L3).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTrackingRequest {
    pub provider_code: String,
    pub tracking_number: String,
    pub reference: Option<String>,
    /// For a courier the system does not know yet: its name, as shown to users (Phase 1).
    /// When an organization's admin or a platform admin asks for an unknown courier, it is
    /// added by this name (the code's own when left out) and its site searched for. Ignored
    /// for a known courier.
    #[serde(default)]
    pub provider_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListParams {
    pub limit: Option<String>,
    pub cursor: Option<String>,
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
        TrackingRequestView {
            id: r.id,
            provider_code: r.provider_code,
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
        }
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
