//! API-key authentication for every `/v1` route.

use std::{net::SocketAddr, time::Instant};

use axum::{
    extract::{ConnectInfo, Request, State, connect_info::MockConnectInfo},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::Response,
};

use crate::{api::rate_limit, error::ApiError, services::api_keys, state::AppState};

/// Requires `Authorization: Bearer <api key>`. On success the authenticated
/// [`api_keys::Caller`] is attached to the request for handlers to read.
/// Missing, malformed, unknown and revoked keys all produce the same 401.
///
/// Rate limits (bug fixes 7b): each key has its own allowance, and an address whose key was
/// refused has one for such requests only, so a client with a valid key is never held back by
/// someone else's wrong ones from the same address (behind a proxy every client is one). Over
/// either: 429 with `Retry-After`.
pub async fn require_api_key(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let presented = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let caller = match presented {
        Some(presented) => api_keys::authenticate(&state.pool, presented).await?,
        None => None,
    };
    let Some(caller) = caller else {
        // The connection's own address, read as axum's `ConnectInfo` extractor does (a test's
        // `MockConnectInfo` too); a request built without a connection has none.
        let extensions = request.extensions();
        let address = extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| address.ip())
            .or_else(|| {
                extensions
                    .get::<MockConnectInfo<SocketAddr>>()
                    .map(|MockConnectInfo(address)| address.ip())
            });
        if let Some(address) = address {
            state
                .limits
                .per_refused_address
                .take(&rate_limit::counted_address(address), Instant::now())
                .map_err(ApiError::TooManyRequests)?;
        }
        return Err(ApiError::Unauthorized);
    };
    state
        .limits
        .per_key
        .take(&caller.api_key_id, Instant::now())
        .map_err(ApiError::TooManyRequests)?;

    tracing::Span::current().record("user_id", tracing::field::display(caller.user_id));
    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}
