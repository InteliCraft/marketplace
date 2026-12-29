//! The index, its signature and counted downloads.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, LOCATION},
    },
    response::{IntoResponse as _, Response},
};
use bytes::Bytes;

use crate::{ApiError, AppState, db, net::client_ip};

const INDEX_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("public, max-age=60");
const JSON: HeaderValue = HeaderValue::from_static("application/json");
const TEXT: HeaderValue = HeaderValue::from_static("text/plain; charset=utf-8");

/// `GET /v1/index.json`
pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let snapshot = state.index.snapshot();
    cached(&headers, &snapshot.etag, JSON, snapshot.bytes.clone())
}

/// `GET /v1/index.json.sig`
pub async fn signature(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let snapshot = state.index.snapshot();
    cached(
        &headers,
        &snapshot.etag,
        TEXT,
        Bytes::from(snapshot.signature.clone()),
    )
}

/// `body` with its ETag, or 304 when the client has it.
fn cached(request: &HeaderMap, etag: &str, content_type: HeaderValue, body: Bytes) -> Response {
    let mut response = if has_etag(request, etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut response = body.into_response();
        response.headers_mut().insert(CONTENT_TYPE, content_type);
        response
    };
    let headers = response.headers_mut();
    if let Ok(etag) = HeaderValue::from_str(etag) {
        headers.insert(ETAG, etag);
    }
    headers.insert(CACHE_CONTROL, INDEX_CACHE_CONTROL);
    response
}

/// Whether `If-None-Match` names `etag` (or is `*`).
fn has_etag(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        // `If-None-Match` compares weakly.
        .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == etag)
}

/// `GET /v1/download/<id>/<version>`: counts an install and redirects to
/// the asset on GitHub.
pub async fn download(
    State(state): State<AppState>,
    Path((id, version)): Path<(String, String)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let unknown = || ApiError::not_found("unknown_version", "there is no such version");
    let plugin = db::plugin(&state.db, &id)
        .await?
        .filter(|plugin| plugin.is_visible())
        .ok_or_else(unknown)?;
    let version = db::version(&state.db, &plugin.id, &version)
        .await?
        .filter(|version| !version.yanked)
        .ok_or_else(unknown)?;
    let location = HeaderValue::from_str(&version.asset_url).map_err(ApiError::internal)?;

    if let Some(ip) = client_ip(Some(peer.ip()), &headers)
        && let Err(error) = state
            .installs
            .record(&state.db, ip, &plugin.id, &version.version)
            .await
    {
        // A lost count must not cost the user their install.
        tracing::warn!(%error, "cannot count an install");
    }

    let mut response = StatusCode::FOUND.into_response();
    let headers = response.headers_mut();
    headers.insert(LOCATION, location);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
