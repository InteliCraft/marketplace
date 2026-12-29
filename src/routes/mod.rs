//! The HTTP API, as `docs/marketplace-api.md` describes it.

use std::iter::once;

use axum::{
    Router,
    body::Body,
    http::{
        Method,
        header::{AUTHORIZATION, COOKIE, SET_COOKIE},
    },
    middleware,
    response::{IntoResponse as _, Response},
    routing::{get, post, put},
};
use tower_governor::{GovernorError, GovernorLayer};
use tower_http::{
    cors::{Any, CorsLayer},
    limit::RequestBodyLimitLayer,
    sensitive_headers::{SetSensitiveRequestHeadersLayer, SetSensitiveResponseHeadersLayer},
    trace::TraceLayer,
};

use crate::{ApiError, AppState, state::IpLimit};

pub mod account;
pub mod ci;
pub mod cors;
pub mod hooks;
pub mod public;

/// The largest body of an API request.
const MAX_BODY_BYTES: usize = 16 * 1024;
/// The largest webhook delivery read; GitHub's push events can be big.
const MAX_HOOK_BYTES: usize = 5 * 1024 * 1024;

/// The whole API.
pub fn router(state: AppState) -> Router {
    let limits = &state.ip_limits;

    // Public and cacheable: any origin, no credentials.
    let public = Router::new()
        .route("/v1/index.json", get(public::index))
        .route("/v1/index.json.sig", get(public::signature))
        .route("/v1/download/{id}/{version}", get(public::download))
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(rate_limit(&limits.public))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::HEAD]),
        );

    // For the website's pages: its origin only, with the session cookie.
    let account = Router::new()
        .route("/v1/me", get(account::me).delete(account::delete_me))
        .route(
            "/v1/plugins/{id}/rating",
            put(account::put_rating).delete(account::delete_rating),
        )
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(rate_limit(&limits.account))
        // Outside the rate limit, so a 429 is readable by the website too.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            cors::website_cors,
        ));

    // For plugin CI.
    let ci = Router::new()
        .route("/v1/publish", post(ci::publish))
        .route("/v1/yank", post(ci::yank))
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(rate_limit(&limits.publish));

    // For GitHub.
    let hooks = Router::new()
        .route("/v1/hooks/registry", post(hooks::registry))
        .layer(RequestBodyLimitLayer::new(MAX_HOOK_BYTES))
        .layer(rate_limit(&limits.hooks));

    Router::new()
        .route("/healthz", get(async || "ok\n"))
        .merge(public)
        .merge(account)
        .merge(ci)
        .merge(hooks)
        .fallback(async || ApiError::not_found("not_found", "there is nothing here"))
        .layer(TraceLayer::new_for_http())
        // Cookies and tokens never reach a log, whatever logs headers.
        .layer(SetSensitiveRequestHeadersLayer::new([
            AUTHORIZATION,
            COOKIE,
        ]))
        .layer(SetSensitiveResponseHeadersLayer::new(once(SET_COOKIE)))
        .with_state(state)
}

/// A per-IP rate limit answering 429 `rate_limited` with `Retry-After`.
fn rate_limit(
    limit: &IpLimit,
) -> GovernorLayer<
    crate::net::ClientIpKey,
    governor::middleware::NoOpMiddleware<governor::clock::QuantaInstant>,
    Body,
> {
    GovernorLayer::new(limit.clone()).error_handler(rate_limit_error)
}

fn rate_limit_error(error: GovernorError) -> Response {
    match error {
        GovernorError::TooManyRequests { wait_time, .. } => {
            ApiError::rate_limited(wait_time).into_response()
        }
        GovernorError::UnableToExtractKey => {
            ApiError::internal("a request has no client address").into_response()
        }
        GovernorError::Other { code, msg, .. } => {
            ApiError::new(code, "rate_limited", msg.unwrap_or_default()).into_response()
        }
    }
}
