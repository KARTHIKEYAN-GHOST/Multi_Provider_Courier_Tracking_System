//! One error type for the HTTP API. Every error is rendered in the same JSON shape:
//! `{"error": {"code": "...", "message": "...", "details": ...}}`.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("authentication required")]
    Unauthorized,
    /// Also returned for resources that exist but belong to another user, so that
    /// request IDs cannot be probed.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// A missing thing somebody named, with what there is instead (DAF Phase 13).
    #[error("{message}")]
    NotFoundWith {
        code: &'static str,
        message: String,
        details: Value,
    },
    #[error("{message}")]
    Validation { message: String, details: Value },
    /// The request is well-formed but cannot be carried out in the resource's current state.
    #[error("{message}")]
    Conflict {
        code: &'static str,
        message: &'static str,
    },
    /// A conflict whose message names something (a courier, a time) and carries details.
    #[error("{message}")]
    ConflictWith {
        code: &'static str,
        message: String,
        details: Value,
    },
    /// The caller is known but may not do this.
    #[error("{message}")]
    Forbidden {
        code: &'static str,
        message: &'static str,
    },
    /// The resource existed but can no longer be acted on.
    #[error("{message}")]
    Gone {
        code: &'static str,
        message: &'static str,
    },
    /// A courier name matched more than one courier, or only nearly matched one: the caller
    /// picks (Phase 3). The candidates are couriers the caller may see, with their status
    /// (`live` first, then `building`).
    #[error(
        "Did you mean one of these couriers? Send provider_code, or new_courier: true if it is another one."
    )]
    Suggest(Vec<crate::services::intake::Suggestion>),
    /// The courier needs a login the caller's organization has not given (Phase 6). The
    /// request is kept: its id and the kinds asked for are in the answer, never a value.
    #[error(
        "this courier needs a login, and your organization has none stored; your request is kept and starts once it is given"
    )]
    NeedsLogin {
        request_id: uuid::Uuid,
        kinds: Vec<String>,
        /// The further numbers of the same POST, kept the same way (`{id, tracking_number}`).
        extra_requests: Vec<Value>,
    },
    /// The number does not look like the courier's (its examples' shape): asked about before
    /// anything is stored or sent. `force: true` sends it anyway. The example is an invented
    /// number written by the adapter's build, never a real one.
    #[error(
        "this does not look like a {courier} number (example: {example}): check it, or send it anyway with force=true (courier track --force)"
    )]
    NumberFormat { courier: String, example: String },
    #[error("request timed out")]
    Timeout,
    #[error("service unavailable: {0}")]
    Unavailable(&'static str),
    /// The platform's kill switch stops these lookups (DAF Phase 3, M6).
    #[error("lookups of this courier are paused by the platform's kill switch; try again later")]
    Paused,
    /// Over the API's rate limit; how long until the next request is allowed (bug fixes 7b).
    #[error("too many requests; try again later")]
    TooManyRequests(std::time::Duration),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    pub fn validation(field: &str, problem: impl Into<String>) -> Self {
        let problem = problem.into();
        ApiError::Validation {
            message: format!("{field}: {problem}"),
            details: json!({ "field": field, "problem": problem }),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::Internal(anyhow::Error::new(e))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message, details) = match &self {
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                self.to_string(),
                Value::Null,
            ),
            ApiError::NotFound(_) => (
                StatusCode::NOT_FOUND,
                "not_found",
                self.to_string(),
                Value::Null,
            ),
            ApiError::NotFoundWith { code, details, .. } => (
                StatusCode::NOT_FOUND,
                *code,
                self.to_string(),
                details.clone(),
            ),
            ApiError::Validation { details, .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation_failed",
                self.to_string(),
                details.clone(),
            ),
            ApiError::Conflict { code, .. } => {
                (StatusCode::CONFLICT, *code, self.to_string(), Value::Null)
            }
            ApiError::ConflictWith { code, details, .. } => (
                StatusCode::CONFLICT,
                *code,
                self.to_string(),
                details.clone(),
            ),
            ApiError::Forbidden { code, .. } => {
                (StatusCode::FORBIDDEN, *code, self.to_string(), Value::Null)
            }
            ApiError::Gone { code, .. } => (StatusCode::GONE, *code, self.to_string(), Value::Null),
            ApiError::Suggest(candidates) => (
                StatusCode::CONFLICT,
                "did_you_mean",
                self.to_string(),
                json!({ "candidates": candidates.iter()
                    .map(|s| json!({ "code": s.code, "name": s.name, "status": s.status }))
                    .collect::<Vec<_>>() }),
            ),
            ApiError::NeedsLogin { .. } => (
                StatusCode::CONFLICT,
                "needs_login",
                self.to_string(),
                Value::Null,
            ),
            ApiError::NumberFormat { .. } => (
                StatusCode::CONFLICT,
                "number_format",
                self.to_string(),
                Value::Null,
            ),
            ApiError::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                self.to_string(),
                Value::Null,
            ),
            ApiError::Unavailable(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                self.to_string(),
                Value::Null,
            ),
            ApiError::Paused => (
                StatusCode::SERVICE_UNAVAILABLE,
                "paused",
                self.to_string(),
                Value::Null,
            ),
            ApiError::TooManyRequests(_) => (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                self.to_string(),
                Value::Null,
            ),
            ApiError::Internal(e) => {
                // The cause is logged, never sent to the client.
                // The messages of the chain only: the Debug form of a database error carries
                // its detail, which can hold the values of a row (audit 2026-12-04 L9).
                tracing::error!(error = %format_args!("{e:#}"), "internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal error".to_string(),
                    Value::Null,
                )
            }
        };
        let mut body = json!({ "error": { "code": code, "message": message, "details": details } });
        if let ApiError::NeedsLogin {
            request_id,
            kinds,
            extra_requests,
        } = &self
        {
            body["error"]["request_id"] = json!(request_id);
            body["error"]["kinds"] = json!(kinds);
            if !extra_requests.is_empty() {
                body["error"]["extra_requests"] = json!(extra_requests);
            }
            body["error"]["next"] = json!(format!("courier login-for {request_id}"));
        }
        if let ApiError::NumberFormat { example, .. } = &self {
            body["error"]["example"] = json!(example);
        }
        let mut response = (status, Json(body)).into_response();
        if let ApiError::TooManyRequests(wait) = self {
            // Whole seconds, rounded up, at least one.
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(seconds.max(1)),
            );
        }
        response
    }
}
