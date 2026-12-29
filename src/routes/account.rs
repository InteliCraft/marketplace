//! The account and rating API, for users signed in on the website.
//!
//! Who the user is comes only from the website's answer about the session
//! cookie ([`crate::session`]); nothing else the client sends is believed.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use bytes::Bytes;
use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::{ApiError, AppState, db, routes::cors::require_website_write, session::Profile};

/// How old a GitHub account must be to rate; throwaway accounts are the
/// cheap way to stuff a rating.
pub const MIN_ACCOUNT_AGE: Duration = Duration::days(30);

/// The answer of `GET /v1/me`.
#[derive(Clone, Debug, Serialize)]
pub struct Me {
    /// The profile, as the website gave it.
    #[serde(flatten)]
    pub profile: Profile,
    /// The user's ratings: plugin id to stars.
    pub ratings: BTreeMap<String, u8>,
}

/// `GET /v1/me`: the profile and the user's ratings.
pub async fn me(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Me>, ApiError> {
    let profile = state.sessions.user(&headers).await?;
    let ratings = db::ratings_of(&state.db, &profile.id).await?;
    Ok(Json(Me { profile, ratings }))
}

/// The signed-in user of a write, after the origin and rate checks.
async fn writer(state: &AppState, headers: &HeaderMap) -> Result<Profile, ApiError> {
    require_website_write(state, headers)?;
    let profile = state.sessions.user(headers).await?;
    state.check_user_write(&profile.id)?;
    Ok(profile)
}

/// 404 unless `id` is a plugin people can see.
async fn require_plugin(state: &AppState, id: &str) -> Result<(), ApiError> {
    db::plugin(&state.db, id)
        .await?
        .filter(|plugin| plugin.is_visible())
        .map(|_| ())
        .ok_or_else(ApiError::unknown_plugin)
}

/// The `stars` of a `{"stars": 1..5}` body.
fn parse_stars(body: &Bytes) -> Result<u8, ApiError> {
    let invalid = || ApiError::bad_request("send {\"stars\": n} with n an integer from 1 to 5");
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .as_ref()
        .and_then(|value| value.get("stars"))
        .and_then(|stars| stars.as_u64())
        .and_then(|stars| u8::try_from(stars).ok())
        .filter(|stars| (1..=5).contains(stars))
        .ok_or_else(invalid)
}

/// `PUT /v1/plugins/<id>/rating`: sets or replaces the user's rating.
pub async fn put_rating(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let profile = writer(&state, &headers).await?;
    require_plugin(&state, &id).await?;
    let stars = parse_stars(&body)?;
    let old_enough = profile
        .created()
        .is_some_and(|created| OffsetDateTime::now_utc() - created >= MIN_ACCOUNT_AGE);
    if !old_enough {
        return Err(ApiError::forbidden(
            "account_too_new",
            "GitHub accounts younger than 30 days cannot rate plugins yet",
        ));
    }
    db::set_rating(&state.db, &id, &profile.id, stars).await?;
    state.rebuild_index().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/plugins/<id>/rating`: removes the user's rating, if any. The
/// body is not read.
pub async fn delete_rating(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let profile = writer(&state, &headers).await?;
    require_plugin(&state, &id).await?;
    if db::delete_rating(&state.db, &id, &profile.id).await? {
        state.rebuild_index().await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/me`: erases everything held for the user and recomputes the
/// aggregates. Idempotent; the body is not read.
pub async fn delete_me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let profile = writer(&state, &headers).await?;
    let erased = db::delete_user(&state.db, &profile.id).await?;
    if erased > 0 {
        tracing::info!(ratings = erased, "erased a user's marketplace data");
        state.rebuild_index().await?;
    }
    Ok(StatusCode::NO_CONTENT)
}
