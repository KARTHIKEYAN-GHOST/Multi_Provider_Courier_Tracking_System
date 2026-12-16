//! Public HTTP API.

pub mod alerts;
pub mod auth;
pub mod dto;
pub mod files;
pub mod handoffs;
pub mod health;
pub mod holds;
pub mod internal;
pub mod interventions;
pub mod kill_switch;
pub mod lifecycle;
pub mod people;
pub mod preflight;
pub mod providers;
pub mod rate_limit;
pub mod recipients;
pub mod schedules;
pub mod status_mappings;
pub mod task_requests;
pub mod tasks;
pub mod tracking_requests;
pub mod transport;
pub mod webhooks;

use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{HeaderName, HeaderValue},
    middleware::{self, Next},
    response::Response,
    routing::{get, post, put},
};
use serde::de::DeserializeOwned;
use tracing::Instrument;
use uuid::Uuid;

use crate::{error::ApiError, state::AppState};

pub static CORRELATION_HEADER: HeaderName = HeaderName::from_static("x-correlation-id");

/// Identifies one API request across logs and every message it causes.
#[derive(Debug, Clone, Copy)]
pub struct CorrelationId(pub Uuid);

pub fn router(state: AppState) -> Router {
    // Every /v1 route sits behind the API-key check. It is applied as a layer on the group,
    // so a handler cannot accidentally be left unauthenticated.
    let v1 = Router::new()
        .route("/providers", get(providers::list).post(providers::add))
        .route("/logins", get(providers::list_logins))
        .route(
            "/providers/{code}/login",
            put(providers::set_login).delete(providers::revoke_login),
        )
        .route(
            "/providers/{code}/discovery",
            get(providers::discovery_view),
        )
        .route(
            "/providers/{code}/discovery/approve",
            post(providers::discovery_approve),
        )
        .route(
            "/providers/{code}/discovery/reject",
            post(providers::discovery_reject),
        )
        .route(
            "/providers/{code}/discovery/confirm",
            post(providers::discovery_confirm),
        )
        .route("/discoveries", get(providers::discoveries))
        .route(
            "/providers/{code}/hosts/approve",
            post(providers::approve_host),
        )
        .route(
            "/providers/{code}/hosts/reject",
            post(providers::reject_host),
        )
        .route(
            "/tracking-requests",
            post(tracking_requests::create).get(tracking_requests::list),
        )
        .route(
            "/tracking-requests/{id}",
            get(tracking_requests::get_one).delete(tracking_requests::cancel),
        )
        .route(
            "/tracking-requests/{id}/events",
            get(tracking_requests::events),
        )
        .route("/tracking-requests/{id}/jobs", get(tracking_requests::jobs))
        .route(
            "/tracking-requests/{id}/challenges",
            get(tracking_requests::challenges),
        )
        .route(
            "/tracking-requests/{id}/extras",
            put(tracking_requests::put_extras),
        )
        .route(
            "/tracking-requests/{id}/refresh",
            post(tracking_requests::refresh),
        )
        .route(
            "/tracking-requests/{id}/updates",
            post(tracking_requests::add_update),
        )
        .route(
            "/providers/{code}/no-tracking",
            post(providers::mark_no_tracking),
        )
        .route("/providers/{code}/retry", post(providers::retry))
        .route("/providers/{code}/retire", post(people::retire))
        .route("/users/{user}/disable", post(people::disable_user))
        .route("/api-keys", get(people::api_keys))
        .route(
            "/couriers/find",
            get(tracking_requests::find_courier_state).post(tracking_requests::find_courier),
        )
        .route("/interventions", get(interventions::list))
        .route("/interventions/{id}", get(interventions::get_one))
        .route("/interventions/{id}/response", post(interventions::respond))
        .route(
            "/webhook",
            get(webhooks::get)
                .put(webhooks::put)
                .delete(webhooks::delete),
        )
        .route(
            "/status-mappings",
            get(status_mappings::list)
                .put(status_mappings::set)
                .delete(status_mappings::remove),
        )
        .route("/status-mappings/unmapped", get(status_mappings::unmapped))
        .route(
            "/status-mappings/proposals",
            get(status_mappings::proposals),
        )
        .route(
            "/status-mappings/proposals/{id}/accept",
            post(status_mappings::accept),
        )
        .route(
            "/status-mappings/proposals/{id}/reject",
            post(status_mappings::reject),
        )
        .route("/alerts", get(alerts::list))
        .route("/kill-switch", get(kill_switch::list))
        .route("/handoffs", get(handoffs::list))
        .route("/holds", get(holds::list))
        .route("/jobs/{id}/hold", post(holds::arm))
        .route("/jobs/{id}/handback", post(holds::handback))
        .route("/tasks", get(tasks::list))
        .route("/tasks/{key}", get(tasks::get_one))
        .route("/tasks/{key}/runs", post(tasks::start))
        .route(
            "/task-requests",
            get(task_requests::list).post(task_requests::create),
        )
        .route(
            "/task-requests/{id}",
            get(task_requests::get_one).delete(task_requests::remove),
        )
        .route("/task-requests/{id}/approve", post(task_requests::approve))
        .route("/task-requests/{id}/revise", post(task_requests::revise))
        .route("/runs", get(tasks::runs))
        .route("/runs/{id}", get(tasks::run).delete(tasks::remove))
        .route("/runs/{id}/questions", get(tasks::questions))
        .route(
            "/runs/{id}/deliveries/{delivery}",
            post(tasks::decide_delivery),
        )
        .route("/files", post(files::upload).layer(files::limit()))
        .route("/files/{id}", get(files::get_one).delete(files::remove))
        .route("/schedules", get(schedules::list).post(schedules::create))
        .route(
            "/schedules/{id}",
            get(schedules::get_one).delete(schedules::remove),
        )
        .route("/schedules/{id}/pause", post(schedules::pause))
        .route("/schedules/{id}/resume", post(schedules::resume))
        .route("/recipients", get(recipients::list).post(recipients::add))
        .route(
            "/recipients/{address}",
            axum::routing::delete(recipients::remove),
        )
        .route(
            "/tasks/{key}/lifecycle",
            get(lifecycle::view).post(lifecycle::propose),
        )
        .route("/tasks/{key}/lifecycle/step", post(lifecycle::step))
        .route("/tasks/{key}/supervised-runs", post(lifecycle::supervised))
        .route("/explorations", get(lifecycle::explorations))
        .route("/explorations/{id}/decide", post(lifecycle::decide))
        .route("/preflight", get(preflight::view))
        .route("/transport", get(transport::view))
        .route("/transport/switch", post(transport::switch))
        .route(
            "/tasks/{key}/transport/{stage}/{step}/budget",
            post(transport::budget),
        )
        .route(
            "/tasks/{key}/transport/{stage}/{step}/decide",
            post(transport::decide),
        )
        .route(
            "/kill-switch/{scope}",
            put(kill_switch::set).delete(kill_switch::clear),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_api_key,
        ));

    Router::new()
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .nest("/v1", v1)
        .fallback(|| async { ApiError::NotFound("resource") })
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_context,
        ))
        .with_state(state)
}

/// The largest page of the lists other than the tracking requests' own (bug fixes 4c4: they
/// had no limit); also their default.
pub(crate) const MAX_LIST_PAGE: i64 = 200;

/// How long a request that carries a file may take.
const FILE_TIMEOUT: Duration = Duration::from_secs(120);

fn carries_a_file(path: &str) -> bool {
    path.starts_with("/v1/files")
        || path.starts_with("/internal/v1/runs/files")
        || path.starts_with("/internal/v1/repairs/")
            && (path.ends_with("/trial-result") || path.contains("/files/"))
}

/// Outermost middleware: assigns the correlation ID, enforces the request timeout, logs one
/// line per request, and returns the correlation ID to the client.
///
/// A caller may supply its own `X-Correlation-Id` (must be a UUID); otherwise one is generated.
/// Request headers and bodies are never logged, so API keys cannot leak into logs.
pub(crate) async fn request_context(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let correlation_id = request
        .headers()
        .get(&CORRELATION_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Uuid::parse_str(v).ok())
        .unwrap_or_else(Uuid::now_v7);
    request
        .extensions_mut()
        .insert(CorrelationId(correlation_id));

    let span = tracing::info_span!(
        "http_request",
        correlation_id = %correlation_id,
        method = %request.method(),
        path = %request.uri().path(),
        user_id = tracing::field::Empty,
    );
    let started = Instant::now();
    let mut timeout = Duration::from_millis(state.config.request_timeout_ms);
    // Ten megabytes over a slow line take longer than any other request (DAF Phase 15).
    if carries_a_file(request.uri().path()) {
        timeout = timeout.max(FILE_TIMEOUT);
    }

    let mut response =
        match tokio::time::timeout(timeout, next.run(request).instrument(span.clone())).await {
            Ok(response) => response,
            Err(_) => axum::response::IntoResponse::into_response(ApiError::Timeout),
        };

    span.in_scope(|| {
        tracing::info!(
            status = response.status().as_u16(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "request completed"
        );
    });
    response.headers_mut().insert(
        CORRELATION_HEADER.clone(),
        HeaderValue::from_str(&correlation_id.to_string()).expect("a UUID is a valid header value"),
    );
    response
}

/// Query-string extractor that answers a malformed or unknown parameter in the API's own
/// error shape (422), not with axum's plain-text 400 (audit 2026-12-04 L2).
pub struct ApiQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| ApiQuery(value))
            .map_err(|rejection| ApiError::validation("query", rejection.body_text()))
    }
}

/// Path extractor: a path segment that is not what the route names (an id that is no UUID,
/// text that is not UTF-8) names nothing, so the answer is the API's own 404, not axum's
/// plain-text 400 (audit 2026-12-04 L2).
pub struct ApiPath<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| ApiPath(value))
            .map_err(|_| ApiError::NotFound("resource"))
    }
}

/// JSON body extractor that reports malformed or mistyped bodies in the API's own error
/// shape (422) instead of axum's default plain-text responses.
///
/// The body must be a JSON object. serde would otherwise also accept a JSON array as a
/// positional form of a struct (`["dummy", "X1"]`), which is not part of this API.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<serde_json::Value>::from_request(request, state)
            .await
            .map_err(|rejection| ApiError::validation("body", rejection.body_text()))?;
        if !value.is_object() {
            return Err(ApiError::validation("body", "must be a JSON object"));
        }
        // PostgreSQL stores no NUL character: it was a 500 (bug fixes 4c2b).
        if crate::messaging::contracts::has_nul(&value) {
            return Err(ApiError::validation(
                "body",
                "text must not contain NUL characters (\\u0000)",
            ));
        }
        serde_json::from_value::<T>(value)
            .map(ApiJson)
            .map_err(|e| ApiError::validation("body", value_free(&e)))
    }
}

/// serde's message without the value that was sent. serde quotes it (`invalid type: string
/// "sk-live-…", expected a boolean`), and the value can be a tracking number or a secret the
/// caller put in the wrong place: it must not come back in the answer, or reach a log that
/// records answers (Phase 3).
pub(crate) fn value_free(error: &serde_json::Error) -> String {
    let message = error.to_string();
    let named = |prefix: &str| {
        let name = message
            .strip_prefix(prefix)?
            .strip_prefix('`')?
            .split('`')
            .next()?;
        let plain = !name.is_empty()
            && name.len() <= 40
            && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        Some(plain.then(|| name.to_string()))
    };
    if ["invalid type", "invalid value", "invalid length"]
        .iter()
        .any(|p| message.starts_with(p))
    {
        // "expected …" is written by the API's own types, never by the caller.
        return match message.find("expected ") {
            Some(at) => strip_position(&message[at..]).to_string(),
            None => "the body is not in the expected form".into(),
        };
    }
    if let Some(name) = named("unknown field ") {
        return match name {
            Some(name) => format!("unknown field `{name}`"),
            None => "an unknown field".into(),
        };
    }
    if let Some(Some(name)) = named("missing field ") {
        return format!("missing field `{name}`");
    }
    if message.starts_with("must be text") {
        return "a secret must be text".into();
    }
    "the body is not in the expected form".into()
}

/// serde_json appends where in the text the error was; a parsed value has no position.
fn strip_position(message: &str) -> &str {
    match message.rfind(" at line ") {
        Some(at) => &message[..at],
        None => message,
    }
}

#[cfg(test)]
mod value_free_tests {
    use super::value_free;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Body {
        number: String,
        flag: Option<bool>,
        list: Option<Vec<String>>,
    }

    fn error(body: serde_json::Value) -> String {
        value_free(&serde_json::from_value::<Body>(body).unwrap_err())
    }

    #[test]
    fn a_mistyped_value_is_never_repeated_in_the_answer() {
        let answer = error(serde_json::json!({ "number": "X", "flag": "sk-live-SECRETVALUE" }));
        assert!(!answer.contains("SECRETVALUE"), "{answer}");
        assert!(answer.starts_with("expected"), "{answer}");
        let answer = error(serde_json::json!({ "number": ["SECRETVALUE"] }));
        assert!(!answer.contains("SECRETVALUE"), "{answer}");
        let answer = error(serde_json::json!({ "number": "X", "list": "SECRETVALUE" }));
        assert!(!answer.contains("SECRETVALUE"), "{answer}");
    }

    #[test]
    fn an_unknown_field_is_named_only_when_its_name_is_plain() {
        assert_eq!(
            error(serde_json::json!({ "number": "X", "refrence": "a" })),
            "unknown field `refrence`"
        );
        assert_eq!(
            error(serde_json::json!({ "number": "X", "sk-SECRETVALUE": "a" })),
            "an unknown field"
        );
        assert_eq!(error(serde_json::json!({})), "missing field `number`");
    }
}
