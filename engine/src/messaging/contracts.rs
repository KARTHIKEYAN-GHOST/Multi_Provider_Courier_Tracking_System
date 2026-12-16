//! Rust mirror of the JSON Schemas in `contracts/schemas/v1`.
//! The schemas are the source of truth; tests validate what this module produces against them.

use crate::timestamp::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::{ErrorClass, JobOutcome};

pub const SCHEMA_VERSION: &str = "1.0";
pub const JOB_TRACK: &str = "job.track";

/// Wrapper around every message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<P> {
    /// Unique per message; consumers deduplicate on it.
    pub message_id: Uuid,
    #[serde(rename = "type")]
    pub message_type: String,
    pub schema_version: String,
    #[serde(with = "utc_timestamp")]
    pub occurred_at: Timestamp,
    /// Constant across everything caused by one API request.
    pub correlation_id: Uuid,
    pub causation_id: Option<Uuid>,
    pub producer: String,
    pub payload: P,
}

impl<P> Envelope<P> {
    pub fn new(
        message_type: &str,
        correlation_id: Uuid,
        occurred_at: Timestamp,
        payload: P,
    ) -> Self {
        Self::with_id(
            Uuid::now_v7(),
            message_type,
            correlation_id,
            occurred_at,
            payload,
        )
    }

    /// As [`Envelope::new`] with the message ID supplied by the caller. Production code uses
    /// `new`; the contract test uses this to produce a byte-for-byte reproducible message.
    pub fn with_id(
        message_id: Uuid,
        message_type: &str,
        correlation_id: Uuid,
        occurred_at: Timestamp,
        payload: P,
    ) -> Self {
        Envelope {
            message_id,
            message_type: message_type.to_string(),
            schema_version: SCHEMA_VERSION.to_string(),
            occurred_at,
            correlation_id,
            causation_id: None,
            producer: format!("engine@{}", env!("CARGO_PKG_VERSION")),
            payload,
        }
    }
}

/// `job.track`: asks a worker to look up one shipment. One message per logical attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobTrack {
    pub job_id: Uuid,
    pub attempt: i32,
    pub adapter_key: String,
    pub provider_code: String,
    pub tracking_number: String,
    pub params: serde_json::Map<String, serde_json::Value>,
    /// Adapter execution budget, measured by the worker from the start of execution.
    pub timeout_ms: i32,
    /// Queue-wait deadline; independent of `timeout_ms`.
    #[serde(with = "utc_timestamp")]
    pub expires_at: Timestamp,
    /// Opaque reference to the credential the adapter needs. Never the secret itself: the
    /// worker exchanges it for the secret over the Engine's internal API. Absent when the
    /// provider needs no credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<Uuid>,
    /// `job.resume` only: the answered intervention. The worker exchanges it for the user's
    /// answer over the internal API; the answer itself never travels in a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intervention_id: Option<Uuid>,
    /// `job.resume` only: the session reference the worker sent with its challenge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<Uuid>,
    /// The courier's least time between two calls, for a rate-limited courier. The Engine
    /// publishes each lookup at its own slot, but lookups that wait in the queue reach a
    /// worker together; the worker keeps this much time between the calls it starts to the
    /// courier (audit 2026-12-04 M18). Absent when the courier has no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_interval_ms: Option<i32>,
}

/// `job.resume`: continues a lookup that stopped for a human answer. Same payload as
/// `job.track` with `intervention_id` and `session_ref` set.
pub const JOB_RESUME: &str = "job.resume";
pub const JOB_INTERVENTION_REQUIRED: &str = "job.intervention_required";

/// `job.intervention_required`: an execution stopped because the provider wants a one-time
/// code, a CAPTCHA answer, a login or a session (Review_1 part 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterventionRequired {
    pub job_id: Uuid,
    pub attempt: i32,
    pub execution_id: Uuid,
    pub delivery_count: i32,
    pub worker_id: String,
    pub adapter_key: String,
    pub adapter_version: String,
    #[serde(with = "utc_timestamp")]
    pub started_at: Timestamp,
    #[serde(with = "utc_timestamp")]
    pub finished_at: Timestamp,
    /// `otp`, `captcha`, `login`, `relogin` or `session`.
    pub kind: String,
    pub prompt: String,
    pub session_ref: Uuid,
    #[serde(default)]
    pub expires_in_s: Option<i32>,
    #[serde(default)]
    pub response_format: Option<ResponseFormat>,
    #[serde(default)]
    pub image: Option<ChallengeImage>,
    /// What a login, relogin or session challenge asks for (checked by `check`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseFormat {
    pub min_length: i32,
    pub max_length: i32,
    /// `digits`, `alphanumeric` or `any`.
    pub charset: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChallengeImage {
    pub content_type: String,
    /// Base64.
    pub data: String,
}

pub const JOB_STARTED: &str = "job.started";
pub const JOB_RESULT: &str = "job.result";

/// Contract limit on the size of one message (`limits.max_message_bytes` in topology.yaml).
pub const MAX_MESSAGE_BYTES: usize = 262_144;

/// `job.started`: a worker began one physical execution of an attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStarted {
    pub job_id: Uuid,
    pub attempt: i32,
    /// Generated by the worker for each delivery it executes.
    pub execution_id: Uuid,
    pub delivery_count: i32,
    pub worker_id: String,
    pub adapter_key: String,
    pub adapter_version: String,
    #[serde(with = "utc_timestamp")]
    pub started_at: Timestamp,
}

/// `job.result`: the outcome of one physical execution. Complete on its own: it carries
/// `started_at` too, so the Engine does not depend on `job.started` having arrived first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub job_id: Uuid,
    pub attempt: i32,
    pub execution_id: Uuid,
    pub delivery_count: i32,
    pub worker_id: String,
    pub adapter_key: String,
    pub adapter_version: String,
    #[serde(with = "utc_timestamp")]
    pub started_at: Timestamp,
    #[serde(with = "utc_timestamp")]
    pub finished_at: Timestamp,
    pub outcome: JobOutcome,
    #[serde(default)]
    pub raw_response: Option<RawResponse>,
    #[serde(default)]
    pub events: Vec<ProviderEvent>,
    /// The ETA, origin, destination and weight the courier shows (Review_1 part 3c), checked
    /// by `checks::job_result`; on a SUCCESS only. Nothing about the recipient.
    #[serde(default)]
    pub shipment: Option<serde_json::Value>,
    /// What a general task gave back (DAF Phase 13), on a SUCCESS only: checked against the
    /// task's own schema by `services::tasks`.
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<WorkerError>,
    #[serde(default)]
    pub metrics: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawResponse {
    pub content_type: String,
    pub body: serde_json::Value,
}

/// One provider event exactly as the adapter extracted it. Untrusted input: the Engine
/// stores `raw_status` and maps it to a normalized status itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEvent {
    pub raw_status: String,
    #[serde(default)]
    pub raw_description: Option<String>,
    #[serde(with = "utc_timestamp")]
    pub occurred_at: Timestamp,
    #[serde(default)]
    pub location: Option<serde_json::Value>,
    /// How precise `occurred_at` is (Phase 9, A3 + A4): absent means exact, as before.
    #[serde(default)]
    pub time_precision: TimePrecision,
}

/// How precise an event's time is. A courier that prints only a date gives `Date` (its local
/// midnight); one that prints no date at all gives `None` (the time is when it was read).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimePrecision {
    #[default]
    Exact,
    Date,
    None,
}

impl TimePrecision {
    /// The word stored in `tracking_events.time_precision`.
    pub fn word(self) -> &'static str {
        match self {
            TimePrecision::Exact => "exact",
            TimePrecision::Date => "date",
            TimePrecision::None => "none",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerError {
    pub class: ErrorClass,
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub retry_after_ms: Option<i64>,
}

/// A message the Engine consumes from `engine.events`.
#[derive(Debug, Clone)]
pub enum IncomingEvent {
    Started(Envelope<JobStarted>),
    Result(Envelope<JobResult>),
    InterventionRequired(Envelope<InterventionRequired>),
}

impl IncomingEvent {
    pub fn message_id(&self) -> Uuid {
        match self {
            IncomingEvent::Started(e) => e.message_id,
            IncomingEvent::Result(e) => e.message_id,
            IncomingEvent::InterventionRequired(e) => e.message_id,
        }
    }

    pub fn job_id(&self) -> Uuid {
        match self {
            IncomingEvent::Started(e) => e.payload.job_id,
            IncomingEvent::Result(e) => e.payload.job_id,
            IncomingEvent::InterventionRequired(e) => e.payload.job_id,
        }
    }

    /// The adapter the event says it comes from (checked against the sender's account).
    pub fn adapter_key(&self) -> &str {
        match self {
            IncomingEvent::Started(e) => &e.payload.adapter_key,
            IncomingEvent::Result(e) => &e.payload.adapter_key,
            IncomingEvent::InterventionRequired(e) => &e.payload.adapter_key,
        }
    }
}

/// Why a message was refused. Shown in logs; never contains message content beyond field names.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub String);

/// Parses and validates a message received on `engine.events`.
///
/// This is the Engine's trust boundary for worker input. It enforces the same rules as the
/// JSON Schemas in `contracts` (the shared fixtures are run through it in
/// `tests/contracts.rs`), without pulling a JSON Schema engine into the binary.
pub fn parse_incoming_event(body: &[u8]) -> Result<IncomingEvent, Invalid> {
    let value = parse_json(body)?;
    match value.get("type").and_then(Value::as_str) {
        Some(JOB_STARTED) => {
            validate::envelope(&value, JOB_STARTED)?;
            validate::job_started(&value["payload"])?;
            Ok(IncomingEvent::Started(typed(value)?))
        }
        Some(JOB_RESULT) => {
            validate::envelope(&value, JOB_RESULT)?;
            validate::job_result(&value["payload"])?;
            Ok(IncomingEvent::Result(typed(value)?))
        }
        Some(JOB_INTERVENTION_REQUIRED) => {
            validate::envelope(&value, JOB_INTERVENTION_REQUIRED)?;
            validate::intervention_required(&value["payload"])?;
            Ok(IncomingEvent::InterventionRequired(typed(value)?))
        }
        Some(other) => Err(Invalid(format!("unsupported message type {other:?}"))),
        None => Err(Invalid("type is missing or not a string".into())),
    }
}

/// Parses and validates a `job.track` message (the Engine reads its own messages back when
/// they are dead-lettered).
pub fn parse_job_track(body: &[u8]) -> Result<Envelope<JobTrack>, Invalid> {
    let value = parse_json(body)?;
    // A dead-lettered job.resume names its job and attempt in the same fields and is
    // handled the same way.
    if value.get("type").and_then(Value::as_str) == Some(JOB_RESUME) {
        validate::envelope(&value, JOB_RESUME)?;
        validate::job_resume(&value["payload"])?;
    } else {
        validate::envelope(&value, JOB_TRACK)?;
        validate::job_track(&value["payload"])?;
    }
    typed(value)
}

fn parse_json(body: &[u8]) -> Result<Value, Invalid> {
    if body.len() > MAX_MESSAGE_BYTES {
        return Err(Invalid(format!(
            "message is {} bytes; the limit is {MAX_MESSAGE_BYTES}",
            body.len()
        )));
    }
    let mut value: Value =
        serde_json::from_slice(body).map_err(|_| Invalid("body is not valid JSON".into()))?;
    without_nul(&mut value);
    Ok(value)
}

/// Removes NUL characters from every string and key. PostgreSQL stores none (in text or in
/// jsonb), so a courier page with one in a status text made its result fail for good; losing
/// an invisible character keeps the result (bug fixes 4c2b).
pub fn without_nul(value: &mut Value) {
    match value {
        Value::String(text) if text.contains('\0') => text.retain(|c| c != '\0'),
        Value::Array(items) => items.iter_mut().for_each(without_nul),
        Value::Object(map) => {
            if map.keys().any(|key| key.contains('\0')) {
                let entries = std::mem::take(map);
                for (key, item) in entries {
                    map.insert(key.replace('\0', ""), item);
                }
            }
            map.values_mut().for_each(without_nul);
        }
        _ => {}
    }
}

/// Whether any string or key holds a NUL character.
pub fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(has_nul),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| key.contains('\0') || has_nul(item)),
        _ => false,
    }
}

fn typed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Invalid> {
    serde_json::from_value(value).map_err(|e| Invalid(format!("does not match the contract: {e}")))
}

/// Hand-written equivalents of the JSON Schema rules, one function per schema.
pub mod validate {
    use super::{Invalid, Value};
    use crate::domain::{ErrorClass, JobOutcome};

    type Check = Result<(), Invalid>;

    fn fail<T>(path: &str, problem: &str) -> Result<T, Invalid> {
        Err(Invalid(format!("{path}: {problem}")))
    }

    /// How a lookup's cleanup may end (DAF Phase 3, M6; 09 §7).
    pub const CLEANUP_RESULTS: &[&str] = &[
        "logout_verified",
        "external_expiry",
        "resource_closed",
        "unknown",
    ];

    fn pattern_ok(text: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
        !text.is_empty() && text.chars().count() <= max && text.chars().all(allowed)
    }

    fn fp_ok(value: &Value) -> bool {
        value.as_str().is_some_and(|fp| {
            fp == "h:REDACTED"
                || (fp.len() == 10
                    && fp.starts_with("h:")
                    && fp[2..]
                        .chars()
                        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
        })
    }

    /// A field's name: no value can hide in it as a run of 6 digits or more.
    fn field_name_ok(name: &str) -> bool {
        pattern_ok(name, 64, |c| {
            c.is_ascii_alphanumeric() || "_.[]:-".contains(c)
        }) && !name
            .as_bytes()
            .windows(6)
            .any(|w| w.iter().all(u8::is_ascii_digit))
    }

    fn word_ok(value: Option<&Value>) -> bool {
        value.and_then(Value::as_str).is_some_and(|w| {
            w.len() <= 40
                && w.starts_with(|c: char| c.is_ascii_lowercase())
                && w.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
    }

    /// One line of the network journal v2 (DAF Phase 7, M14): names, shapes and per-run
    /// fingerprints only (no value can pass: every string is a name, a template or a digest).
    fn journal_line(line: &Value) -> Check {
        let path = "payload.metrics.journal";
        let Some(fields) = line.as_object() else {
            return fail(path, "a line must be an object");
        };
        const KEYS: &[&str] = &[
            "v",
            "seq",
            "phase",
            "req_id",
            "stage",
            "step",
            "method",
            "origin",
            "path_template",
            "initiator",
            "third_party",
            "content_type",
            "fields",
            "shape_digest",
            "status",
            "download",
            "dur_ms",
            "req_bytes",
            "resp_bytes",
        ];
        if fields.keys().any(|k| !KEYS.contains(&k.as_str())) {
            return fail(path, "a line holds an unknown field");
        }
        let positive = |k: &str| {
            fields
                .get(k)
                .and_then(Value::as_i64)
                .is_some_and(|n| n >= 1)
        };
        if fields.get("v").and_then(Value::as_i64) != Some(2)
            || !positive("seq")
            || !positive("req_id")
        {
            return fail(path, "v must be 2, seq and req_id positive integers");
        }
        if !matches!(
            fields.get("phase").and_then(Value::as_str),
            Some("request" | "response")
        ) {
            return fail(path, "phase must be request or response");
        }
        for key in ["stage", "step"] {
            if fields.get(key).is_some_and(|v| !word_ok(Some(v))) {
                return fail(path, "stage and step are lowercase names");
            }
        }
        let text = |k: &str, max: usize, allowed: fn(char) -> bool| {
            fields
                .get(k)
                .is_none_or(|v| v.as_str().is_some_and(|t| pattern_ok(t, max, allowed)))
        };
        if !text("method", 10, |c| c.is_ascii_uppercase())
            || !text("origin", 253, |c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c)
            })
            || !text("content_type", 80, |c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || ".+/-".contains(c)
            })
            || !fields.get("path_template").is_none_or(|v| {
                v.as_str().is_some_and(|t| {
                    t.starts_with('/')
                        && t.chars().count() <= 200
                        && t.chars().all(|c| c.is_ascii_alphanumeric() || "_.{}/-".contains(c))
                        // A path template holds no digit outside its placeholders.
                        && !t.chars().any(|c| c.is_ascii_digit())
                })
            })
            || !fields.get("shape_digest").is_none_or(|v| {
                v.as_str().is_some_and(|t| {
                    t.len() == 11
                        && t.starts_with("fn:")
                        && t[3..].chars().all(|c| c.is_ascii_hexdigit())
                })
            })
        {
            return fail(path, "a name, template or digest is not well formed");
        }
        if !fields.get("initiator").is_none_or(|v| {
            matches!(
                v.as_str(),
                Some("http" | "xhr" | "fetch" | "document" | "form" | "nav" | "script" | "other")
            )
        }) || !["third_party", "download"]
            .iter()
            .all(|k| fields.get(*k).is_none_or(Value::is_boolean))
            || !fields
                .get("status")
                .is_none_or(|v| v.as_i64().is_some_and(|n| (100..=599).contains(&n)))
            // DAF Phase 11 (13 §5): timing and sizes, plain counts.
            || !fields
                .get("dur_ms")
                .is_none_or(|v| v.as_i64().is_some_and(|n| (0..=3_600_000).contains(&n)))
            || !["req_bytes", "resp_bytes"]
                .iter()
                .all(|k| fields.get(*k).is_none_or(|v| v.as_i64().is_some_and(|n| n >= 0)))
        {
            return fail(path, "initiator, flags, status, timing or sizes not valid");
        }
        match fields.get("fields") {
            None => Ok(()),
            Some(Value::Array(list)) if list.len() <= 60 => {
                for field in list {
                    let Some(f) = field.as_object() else {
                        return fail(path, "a field must be an object");
                    };
                    if f.keys()
                        .any(|k| !matches!(k.as_str(), "name" | "in" | "fp" | "shape"))
                        || !f
                            .get("name")
                            .and_then(Value::as_str)
                            .is_some_and(field_name_ok)
                        || !matches!(
                            f.get("in").and_then(Value::as_str),
                            Some("query" | "body" | "json" | "hidden")
                        )
                        || !f.get("fp").is_some_and(fp_ok)
                        || !f.get("shape").is_none_or(|v| {
                            v.as_str().is_some_and(|t| {
                                let mut parts = t.split(':');
                                parts.next() == Some("s")
                                    && parts.next().is_some_and(|k| {
                                        (1..=8).contains(&k.len())
                                            && k.chars().all(|c| c.is_ascii_lowercase())
                                    })
                                    && parts.next().is_some_and(|n| {
                                        (1..=4).contains(&n.len())
                                            && n.chars().all(|c| c.is_ascii_digit())
                                    })
                                    && parts.next().is_none()
                            })
                        })
                    {
                        return fail(
                            path,
                            "a field holds only a name, where, a fingerprint and a shape",
                        );
                    }
                }
                Ok(())
            }
            Some(_) => fail(path, "fields must be a list of at most 60"),
        }
    }

    /// One transport attempt (DAF Phase 7, M15). Values-free.
    fn transport_attempt(attempt: &Value) -> Check {
        let path = "payload.metrics.transport";
        let Some(a) = attempt.as_object() else {
            return fail(path, "an attempt must be an object");
        };
        let one_of = |k: &str, options: &[&str], required: bool| match a.get(k) {
            None | Some(Value::Null) => !required,
            Some(v) => v.as_str().is_some_and(|s| options.contains(&s)),
        };
        const KEYS: &[&str] = &[
            "stage",
            "step",
            "transport",
            "mode",
            "endpoint_id",
            "budget_id",
            "precheck_ok",
            "sent",
            "dur_ms",
            "browser_ms",
            "equivalence",
            "equal",
            "session_after",
            "outcome",
            "fallback_reason",
            "stop",
            "variant",
        ];
        let ok = a.keys().all(|k| KEYS.contains(&k.as_str()))
            && word_ok(a.get("stage"))
            && word_ok(a.get("step"))
            && one_of(
                "transport",
                &["browser", "hybrid:tap", "hybrid:inpage", "direct"],
                true,
            )
            && one_of(
                "mode",
                &[
                    "browser",
                    "keepalive_browser",
                    "shadow",
                    "primary",
                    "tap_compare",
                    "fallback",
                ],
                true,
            )
            && one_of(
                "equivalence",
                &["byte", "events", "text", "tap", "json", "csv"],
                false,
            )
            && one_of("session_after", &["alive", "expired", "unknown"], false)
            && one_of(
                "outcome",
                &["ok", "equal", "mismatch", "failed", "skipped"],
                false,
            )
            && one_of(
                "fallback_reason",
                &["precheck", "invalid", "timeout"],
                false,
            )
            && one_of(
                "stop",
                &[
                    "login_page",
                    "error_page",
                    "unexpected_status",
                    "session_check_failed",
                    "new_anti_automation",
                    "security_notice",
                ],
                false,
            )
            && ["precheck_ok", "sent", "equal"]
                .iter()
                .all(|k| a.get(*k).is_none_or(|v| v.is_boolean() || v.is_null()))
            && ["dur_ms", "browser_ms"].iter().all(|k| {
                a.get(*k)
                    .is_none_or(|v| v.as_i64().is_some_and(|n| (0..=3_600_000).contains(&n)))
            })
            && a.get("endpoint_id").is_none_or(|v| {
                v.is_null()
                    || v.as_str().is_some_and(|t| {
                        t.len() == 11
                            && t.starts_with("ep_")
                            && t[3..].chars().all(|c| c.is_ascii_hexdigit())
                    })
            })
            && a.get("budget_id").is_none_or(|v| {
                v.is_null() || v.as_str().is_some_and(|t| uuid::Uuid::parse_str(t).is_ok())
            })
            && a.get("variant").is_none_or(|v| {
                v.is_null()
                    || v.as_str().is_some_and(|t| {
                        (1..=20).contains(&t.len())
                            && t.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                    })
            });
        if ok {
            Ok(())
        } else {
            fail(path, "an attempt holds an unknown or invalid field")
        }
    }

    /// One line of the sanitised network journal (DAF Phase 3, M7): a method, an http(s)
    /// address without query or fragment, a status; nothing else (no headers, bodies, cookies).
    fn network_line(line: &Value) -> Check {
        let path = "payload.metrics.network";
        let Some(fields) = line.as_object() else {
            return fail(path, "a line must be an object");
        };
        if fields
            .keys()
            .any(|k| !matches!(k.as_str(), "method" | "url" | "status"))
        {
            return fail(path, "a line holds only method, url and status");
        }
        const METHODS: &[&str] = &[
            "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "OTHER",
        ];
        if !fields
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|m| METHODS.contains(&m))
        {
            return fail(path, "method is not a known method");
        }
        let url = fields.get("url").and_then(Value::as_str).unwrap_or("");
        if url.is_empty()
            || url.chars().count() > 400
            || !(url.starts_with("http://") || url.starts_with("https://"))
            || url.contains(['?', '#'])
        {
            return fail(
                path,
                "url must be an http(s) address without query or fragment",
            );
        }
        match fields.get("status") {
            None | Some(Value::Null) => Ok(()),
            Some(v) if v.as_i64().is_some_and(|n| (100..=599).contains(&n)) => Ok(()),
            Some(_) => fail(path, "status must be an HTTP status"),
        }
    }

    fn object<'a>(v: &'a Value, path: &str) -> Result<&'a serde_json::Map<String, Value>, Invalid> {
        v.as_object()
            .map_or_else(|| fail(path, "must be an object"), Ok)
    }

    fn string<'a>(parent: &'a Value, key: &str, path: &str) -> Result<&'a str, Invalid> {
        match parent.get(key) {
            None => fail(path, &format!("{key} is required")),
            Some(v) => v
                .as_str()
                .map_or_else(|| fail(path, &format!("{key} must be a string")), Ok),
        }
    }

    fn integer(parent: &Value, key: &str, path: &str, min: i64, max: i64) -> Result<i64, Invalid> {
        match parent.get(key) {
            None => fail(path, &format!("{key} is required")),
            Some(v) => match v.as_i64() {
                Some(n) if (min..=max).contains(&n) => Ok(n),
                Some(_) => fail(path, &format!("{key} is out of range")),
                None => fail(path, &format!("{key} must be an integer")),
            },
        }
    }

    fn length(text: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&text.chars().count())
    }

    /// `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$` — lowercase only.
    pub fn is_uuid(text: &str) -> bool {
        let bytes = text.as_bytes();
        bytes.len() == 36
            && bytes.iter().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
            })
    }

    /// `^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?Z$`, and a real instant.
    /// A checked timestamp (`is_timestamp`) whose seconds and fraction are all zeros.
    fn whole_minute(text: &str) -> bool {
        let b = text.as_bytes();
        b.len() >= 20 && b[17..b.len() - 1].iter().all(|c| matches!(c, b'0' | b'.'))
    }

    pub fn is_timestamp(text: &str) -> bool {
        let b = text.as_bytes();
        if b.len() < 20 || b[b.len() - 1] != b'Z' {
            return false;
        }
        let shape = b[..19].iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            _ => c.is_ascii_digit(),
        });
        let fraction = &b[19..b.len() - 1];
        let fraction_ok = fraction.is_empty()
            || (fraction[0] == b'.'
                && (2..=10).contains(&fraction.len())
                && fraction[1..].iter().all(u8::is_ascii_digit));
        // Year 0 is no year PostgreSQL stores: one such value would fail the whole result.
        shape
            && fraction_ok
            && &b[..4] != b"0000"
            && crate::timestamp::Timestamp::parse_rfc3339(text).is_ok()
    }

    /// `^[a-z][a-z0-9_]{0,49}$`
    pub fn is_key(text: &str) -> bool {
        let b = text.as_bytes();
        (1..=50).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
    }

    /// `^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$`
    pub fn is_version(text: &str) -> bool {
        let (core, suffix) = match text.find(['-', '+']) {
            Some(i) => (&text[..i], Some(&text[i + 1..])),
            None => (text, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
            && suffix.is_none_or(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
            })
    }

    /// Any printable text of 1 to 100 characters: `domain::tracking_number::is_stored_form`
    /// is the rule, and the adapter SDK's `TrackingNumber` mirrors it. ASCII lower case is
    /// allowed here, as the contract has always allowed it (the Engine itself only stores and
    /// sends upper case); the contract's `trackingNumber` pattern is a looser subset.
    pub fn is_tracking_number(text: &str) -> bool {
        crate::domain::tracking_number::is_stored_form(&text.to_ascii_uppercase())
    }

    /// `^1\.(0|[1-9][0-9]*)$` — only major version 1 is understood.
    fn is_supported_version(text: &str) -> bool {
        text.strip_prefix("1.").is_some_and(|minor| {
            minor == "0"
                || (!minor.is_empty()
                    && !minor.starts_with('0')
                    && minor.bytes().all(|c| c.is_ascii_digit()))
        })
    }

    fn uuid_field(parent: &Value, key: &str, path: &str) -> Check {
        if is_uuid(string(parent, key, path)?) {
            Ok(())
        } else {
            fail(path, &format!("{key} must be a lowercase UUID"))
        }
    }

    fn timestamp_field(parent: &Value, key: &str, path: &str) -> Check {
        if is_timestamp(string(parent, key, path)?) {
            Ok(())
        } else {
            fail(path, &format!("{key} must be a UTC timestamp ending in Z"))
        }
    }

    /// A place: city, state, country, postal code and the courier's own text, each optional.
    fn location(place: &Value, path: &str) -> Check {
        object(place, path)?;
        for (key, max) in [
            ("city", 200),
            ("state", 200),
            ("country", 200),
            ("postal_code", 50),
            ("raw", 500),
        ] {
            optional_text(place, key, path, max)?;
        }
        Ok(())
    }

    fn optional_text(parent: &Value, key: &str, path: &str, max: usize) -> Check {
        match parent.get(key) {
            None | Some(Value::Null) => Ok(()),
            Some(Value::String(s)) if length(s, 0, max) => Ok(()),
            Some(Value::String(_)) => fail(path, &format!("{key} is too long")),
            Some(_) => fail(path, &format!("{key} must be a string or null")),
        }
    }

    pub fn envelope(v: &Value, expected_type: &str) -> Check {
        let path = "envelope";
        object(v, path)?;
        uuid_field(v, "message_id", path)?;
        if string(v, "type", path)? != expected_type {
            return fail(path, "type does not match the expected message type");
        }
        if !is_supported_version(string(v, "schema_version", path)?) {
            return fail(path, "schema_version is not a supported 1.x version");
        }
        timestamp_field(v, "occurred_at", path)?;
        uuid_field(v, "correlation_id", path)?;
        match v.get("causation_id") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if is_uuid(s) => {}
            Some(_) => return fail(path, "causation_id must be a lowercase UUID or null"),
        }
        if !length(string(v, "producer", path)?, 1, 100) {
            return fail(path, "producer must be 1 to 100 characters");
        }
        match v.get("payload") {
            Some(Value::Object(_)) => Ok(()),
            Some(_) => fail(path, "payload must be an object"),
            None => fail(path, "payload is required"),
        }
    }

    pub fn job_track(p: &Value) -> Check {
        let path = "payload";
        uuid_field(p, "job_id", path)?;
        integer(p, "attempt", path, 1, i64::from(i32::MAX))?;
        for key in ["adapter_key", "provider_code"] {
            if !is_key(string(p, key, path)?) {
                return fail(path, &format!("{key} is not a valid key"));
            }
        }
        if !is_tracking_number(string(p, "tracking_number", path)?) {
            return fail(path, "tracking_number is not valid");
        }
        if p.get("params").is_some_and(|v| !v.is_object()) {
            return fail(path, "params must be an object");
        }
        integer(p, "timeout_ms", path, 1, 600_000)?;
        if p.get("min_interval_ms").is_some() {
            integer(p, "min_interval_ms", path, 1, 3_600_000)?;
        }
        if p.get("credential_ref").is_some() {
            uuid_field(p, "credential_ref", path)?;
        }
        timestamp_field(p, "expires_at", path)
    }

    pub fn job_resume(p: &Value) -> Check {
        job_track(p)?;
        uuid_field(p, "intervention_id", "payload")?;
        uuid_field(p, "session_ref", "payload")
    }

    pub fn intervention_required(p: &Value) -> Check {
        let path = "payload";
        execution_identity(p, path)?;
        timestamp_field(p, "finished_at", path)?;
        let kind = string(p, "kind", path)?;
        if !crate::services::answers::KINDS.contains(&kind) {
            return fail(path, "kind must be otp, captcha, login, relogin or session");
        }
        if crate::services::answers::takes_fields(kind) {
            let Some(fields) = p.get("fields") else {
                return fail(
                    path,
                    "a login, relogin or session challenge must list its fields",
                );
            };
            if let Err(problem) = crate::services::answers::check_fields(fields) {
                return fail("payload.fields", problem);
            }
            if p.get("response_format").is_some() || p.get("image").is_some() {
                return fail(path, "fields take no response_format and no image");
            }
        } else if p.get("fields").is_some() {
            return fail(
                path,
                "an otp or captcha answer is one text value, not fields",
            );
        }
        if !length(string(p, "prompt", path)?, 1, 500) {
            return fail(path, "prompt must be 1 to 500 characters");
        }
        uuid_field(p, "session_ref", path)?;
        if p.get("expires_in_s").is_some() {
            integer(p, "expires_in_s", path, 30, 3600)?;
        }
        if let Some(format) = p.get("response_format") {
            let path = "payload.response_format";
            object(format, path)?;
            let min = integer(format, "min_length", path, 1, 64)?;
            let max = integer(format, "max_length", path, 1, 64)?;
            if min > max {
                return fail(path, "min_length is greater than max_length");
            }
            if !matches!(
                string(format, "charset", path)?,
                "digits" | "alphanumeric" | "any"
            ) {
                return fail(path, "charset is not a known character set");
            }
        }
        if let Some(image) = p.get("image") {
            let path = "payload.image";
            object(image, path)?;
            if !matches!(
                string(image, "content_type", path)?,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                return fail(path, "content_type is not an accepted image type");
            }
            let data = string(image, "data", path)?;
            let body = data.trim_end_matches('=');
            let well_formed = (4..=140_000).contains(&data.len())
                && data.len() - body.len() <= 2
                && body
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/');
            if !well_formed {
                return fail(path, "data is not base64 of an acceptable size");
            }
        }
        Ok(())
    }

    /// Fields shared by `job.started` and `job.result`.
    fn execution_identity(p: &Value, path: &str) -> Check {
        uuid_field(p, "job_id", path)?;
        integer(p, "attempt", path, 1, i64::from(i32::MAX))?;
        uuid_field(p, "execution_id", path)?;
        integer(p, "delivery_count", path, 0, i64::from(i32::MAX))?;
        if !length(string(p, "worker_id", path)?, 1, 100) {
            return fail(path, "worker_id must be 1 to 100 characters");
        }
        if !is_key(string(p, "adapter_key", path)?) {
            return fail(path, "adapter_key is not a valid key");
        }
        if !is_version(string(p, "adapter_version", path)?) {
            return fail(path, "adapter_version is not a version number");
        }
        timestamp_field(p, "started_at", path)
    }

    pub fn job_started(p: &Value) -> Check {
        execution_identity(p, "payload")
    }

    /// A result's events: at most 1000, each with its wording (1-200 characters), an optional
    /// description, a UTC time and an optional place. Shared by a worker's job.result and a
    /// build's first result (Phase 9).
    pub fn events(events: &Value, path: &str) -> Check {
        let Some(events) = events.as_array() else {
            return fail(path, "events must be an array");
        };
        if events.len() > 1000 {
            return fail(path, "events has more than 1000 items");
        }
        for (i, event) in events.iter().enumerate() {
            let path = format!("payload.events[{i}]");
            object(event, &path)?;
            if !length(string(event, "raw_status", &path)?, 1, 200) {
                return fail(&path, "raw_status must be 1 to 200 characters");
            }
            optional_text(event, "raw_description", &path, 2000)?;
            timestamp_field(event, "occurred_at", &path)?;
            match event.get("time_precision") {
                None | Some(Value::Null) => {}
                Some(Value::String(word)) if word == "exact" || word == "none" => {}
                // A date is its local midnight: always a whole minute. Anything else is a time
                // read as a date (and would be keyed and ranked as a day).
                Some(Value::String(word)) if word == "date" => {
                    let at = string(event, "occurred_at", &path)?;
                    if !whole_minute(at) {
                        return fail(
                            &path,
                            "a date-only event's occurred_at must be a whole minute",
                        );
                    }
                }
                Some(_) => return fail(&path, "time_precision must be exact, date or none"),
            }
            if let Some(location) = event.get("location") {
                self::location(location, &format!("{path}.location"))?;
            }
        }
        Ok(())
    }

    /// What a SUCCESS says about the parcel: ETA, origin, destination and weight.
    pub fn shipment(shipment: &Value) -> Check {
        let path = "payload.shipment";
        object(shipment, path)?;
        if !matches!(shipment.get("eta"), None | Some(Value::Null)) {
            timestamp_field(shipment, "eta", path)?;
        }
        for key in ["origin", "destination"] {
            match shipment.get(key) {
                None | Some(Value::Null) => {}
                Some(place) => self::location(place, &format!("{path}.{key}"))?,
            }
        }
        match shipment.get("more_details") {
            None | Some(Value::Null) => {}
            Some(Value::String(m)) if matches!(m.as_str(), "mobile" | "email" | "login") => {}
            Some(_) => return fail(path, "more_details must be mobile, email, login or null"),
        }
        match shipment.get("weight") {
            None | Some(Value::Null) => {}
            Some(weight) => {
                let path = "payload.shipment.weight";
                object(weight, path)?;
                if !weight
                    .get("value")
                    .and_then(Value::as_f64)
                    .is_some_and(|v| v > 0.0 && v <= 1_000_000.0)
                {
                    return fail(path, "value must be a number above 0, at most 1000000");
                }
                if !matches!(string(weight, "unit", path)?, "kg" | "g" | "lb" | "oz") {
                    return fail(path, "unit must be kg, g, lb or oz");
                }
            }
        }
        Ok(())
    }

    pub fn job_result(p: &Value) -> Check {
        let path = "payload";
        execution_identity(p, path)?;
        timestamp_field(p, "finished_at", path)?;

        let outcome: JobOutcome =
            match serde_json::from_value(p.get("outcome").cloned().unwrap_or(Value::Null)) {
                Ok(outcome) => outcome,
                Err(_) => return fail(path, "outcome is missing or not a known outcome"),
            };

        if let Some(raw) = p.get("raw_response") {
            let path = "payload.raw_response";
            object(raw, path)?;
            if !length(string(raw, "content_type", path)?, 1, 200) {
                return fail(path, "content_type must be 1 to 200 characters");
            }
            if raw.get("body").is_none() {
                return fail(path, "body is required");
            }
        }

        if let Some(events) = p.get("events") {
            self::events(events, path)?;
        }

        match p.get("shipment") {
            None | Some(Value::Null) => {}
            Some(_) if outcome != JobOutcome::Success => {
                return fail(path, "only SUCCESS describes the shipment");
            }
            Some(shipment) => self::shipment(shipment)?,
        }

        match p.get("result") {
            None => {}
            Some(_) if outcome != JobOutcome::Success => {
                return fail(path, "only SUCCESS carries a result");
            }
            Some(result) => {
                object(result, "payload.result")?;
            }
        }

        if let Some(error) = p.get("error") {
            let path = "payload.error";
            object(error, path)?;
            let class: Option<ErrorClass> =
                serde_json::from_value(error.get("class").cloned().unwrap_or(Value::Null)).ok();
            match class {
                // The Engine-assigned classes (`ErrorClass::is_engine_assigned`) are not in the
                // worker's vocabulary.
                Some(class) if !class.is_engine_assigned() => {}
                _ => return fail(path, "class is missing or not a class a worker may report"),
            }
            if !length(string(error, "message", path)?, 0, 2000) {
                return fail(path, "message is too long");
            }
            if !error.get("retryable").is_some_and(Value::is_boolean) {
                return fail(path, "retryable must be a boolean");
            }
            match error.get("retry_after_ms") {
                None | Some(Value::Null) => {}
                Some(v) if v.as_i64().is_some_and(|n| n >= 0) => {}
                Some(_) => {
                    return fail(
                        path,
                        "retry_after_ms must be a non-negative integer or null",
                    );
                }
            }
        }

        if let Some(metrics) = p.get("metrics") {
            let path = "payload.metrics";
            object(metrics, path)?;
            if let Some(d) = metrics.get("duration_ms")
                && !d.as_i64().is_some_and(|n| n >= 0)
            {
                return fail(path, "duration_ms must be a non-negative integer");
            }
            // DAF Phase 3 (M6): how the cleanup ended.
            match metrics.get("cleanup") {
                None | Some(Value::Null) => {}
                Some(Value::String(c)) if CLEANUP_RESULTS.contains(&c.as_str()) => {}
                Some(_) => return fail(path, "cleanup is not a known cleanup result"),
            }
            // DAF Phase 3 (M7): the sanitised network journal of a failure.
            match metrics.get("network") {
                None | Some(Value::Null) => {}
                Some(Value::Array(lines)) if lines.len() <= 50 => {
                    for line in lines {
                        network_line(line)?;
                    }
                }
                Some(_) => return fail(path, "network must be a list of at most 50 lines"),
            }
            // DAF Phase 7 (M14, M15): the journal v2, the run's parameters, the transport steps.
            match metrics.get("journal") {
                None | Some(Value::Null) => {}
                Some(Value::Array(lines)) if lines.len() <= 100 => {
                    for line in lines {
                        journal_line(line)?;
                    }
                }
                Some(_) => return fail(path, "journal must be a list of at most 100 lines"),
            }
            match metrics.get("run_params") {
                None | Some(Value::Null) => {}
                Some(Value::Object(params))
                    if params.len() <= 20
                        && params.iter().all(|(k, v)| field_name_ok(k) && fp_ok(v)) => {}
                Some(_) => return fail(path, "run_params maps up to 20 names to fingerprints"),
            }
            match metrics.get("transport") {
                None | Some(Value::Null) => {}
                Some(Value::Array(attempts)) if attempts.len() <= 5 => {
                    for attempt in attempts {
                        transport_attempt(attempt)?;
                    }
                }
                Some(_) => return fail(path, "transport must be a list of at most 5 attempts"),
            }
        }

        let has = |key: &str| p.get(key).is_some();
        match outcome {
            JobOutcome::Success if !has("raw_response") || !has("events") => {
                fail(path, "SUCCESS requires raw_response and events")
            }
            JobOutcome::Success | JobOutcome::NotFound if has("error") => {
                fail(path, "only FAILURE may carry an error")
            }
            JobOutcome::Failure if !has("error") => fail(path, "FAILURE requires an error"),
            _ => Ok(()),
        }
    }
}

/// The contract requires UTC timestamps with a `Z` suffix (never `+00:00`).
pub mod utc_timestamp {
    use crate::timestamp::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_rfc3339_micros())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        let text = String::deserialize(deserializer)?;
        if !text.ends_with('Z') {
            return Err(serde::de::Error::custom(
                "timestamp must be UTC with a Z suffix",
            ));
        }
        Timestamp::parse_rfc3339(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_serialize_with_a_z_suffix() {
        let at = Timestamp::parse_rfc3339("2026-11-24T10:00:00Z").unwrap();
        let envelope = Envelope::new(JOB_TRACK, Uuid::now_v7(), at, serde_json::json!({}));
        let json = serde_json::to_value(&envelope).unwrap();
        assert_eq!(json["occurred_at"], "2026-11-24T10:00:00.000000Z");
        assert_eq!(json["type"], "job.track");
        assert_eq!(json["schema_version"], "1.0");
        assert!(json["causation_id"].is_null());
    }

    #[test]
    fn non_utc_timestamps_are_rejected() {
        let text = r#"{"message_id":"019355a0-aaaa-7000-8000-000000000001","type":"job.track",
            "schema_version":"1.0","occurred_at":"2026-11-24T15:30:00+05:30",
            "correlation_id":"019355a0-0000-7000-8000-00000000c0de","causation_id":null,
            "producer":"engine@0.1.0","payload":{}}"#;
        assert!(serde_json::from_str::<Envelope<serde_json::Value>>(text).is_err());
    }

    #[test]
    fn year_zero_is_no_timestamp() {
        assert!(validate::is_timestamp("0001-01-01T00:00:00Z"));
        assert!(!validate::is_timestamp("0000-01-01T00:00:00Z"));
    }
}
