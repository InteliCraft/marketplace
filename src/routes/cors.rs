//! CORS and the write guard of the account API.
//!
//! Only the website's origin gets credentialed CORS; every other origin
//! gets no CORS headers at all, so a browser keeps their pages away from
//! the answers. Writes also need that exact `Origin` and a JSON content
//! type: a form on another site can send neither, which rules out CSRF.

use axum::{
    extract::{Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode,
        header::{
            ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
            ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE,
            CONTENT_TYPE, ORIGIN, VARY,
        },
    },
    middleware::Next,
    response::{IntoResponse as _, Response},
};

use crate::{ApiError, AppState};

const ALLOWED_METHODS: HeaderValue = HeaderValue::from_static("GET, PUT, DELETE");
const ALLOWED_HEADERS: HeaderValue = HeaderValue::from_static("Content-Type");
/// How long a browser may remember a preflight, in seconds.
const PREFLIGHT_MAX_AGE: HeaderValue = HeaderValue::from_static("600");
const JSON: &str = "application/json";

/// Whether the request's `Origin` is exactly the website's.
fn is_website_origin(state: &AppState, headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    matches!(
        (origins.next(), origins.next()),
        (Some(origin), None) if origin.as_bytes() == state.config.website_origin.as_bytes()
    )
}

/// Whether the request says its body is JSON; parameters such as
/// `; charset=utf-8` are fine.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case(JSON))
}

/// The guard of every write: 403 `bad_origin` unless the request carries
/// the website's exact `Origin` and `Content-Type: application/json`.
pub fn require_website_write(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    if is_website_origin(state, headers) && is_json(headers) {
        Ok(())
    } else {
        Err(ApiError::bad_origin())
    }
}

/// Answers preflights and adds the CORS headers for the website's origin.
pub async fn website_cors(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let allowed = is_website_origin(&state, request.headers())
        .then(|| HeaderValue::from_str(&state.config.website_origin).ok())
        .flatten();
    let preflight = request.method() == Method::OPTIONS;
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    // The answer depends on who asks; a cache must not mix them up.
    headers.append(VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = allowed {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        if preflight {
            headers.insert(ACCESS_CONTROL_ALLOW_METHODS, ALLOWED_METHODS);
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, ALLOWED_HEADERS);
            headers.insert(ACCESS_CONTROL_MAX_AGE, PREFLIGHT_MAX_AGE);
        }
    }
    response
}
