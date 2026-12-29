//! Publishing and yanking from plugin CI, authenticated with a GitHub
//! Actions OIDC token.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
};
use bytes::Bytes;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{
    ApiError, AppState, db,
    index::index_version,
    oidc::{Claims, bearer_token},
    publish::{self, PublishRequest, Published},
};

/// The body of `POST /v1/yank`.
#[derive(Clone, Debug, Deserialize)]
pub struct YankRequest {
    /// The version to withdraw.
    pub version: String,
    /// The plugin, for a repository that holds several.
    #[serde(default)]
    pub id: Option<String>,
}

async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Claims, ApiError> {
    let token = bearer_token(headers).ok_or_else(|| {
        ApiError::invalid_token("send the GitHub Actions OIDC token as Authorization: Bearer")
    })?;
    Ok(state.oidc.verify(token).await?)
}

fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|error| {
        ApiError::bad_request(format!("the body is not what is expected: {error}"))
    })
}

/// `POST /v1/publish`
pub async fn publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let claims = authenticate(&state, &headers).await?;
    let request: PublishRequest = parse(&body)?;
    let published = publish::publish(&state.db, &state.github, &claims, &request).await?;
    let status = match &published {
        Published::Created(_) => {
            state.rebuild_index().await?;
            StatusCode::CREATED
        }
        Published::Existing(_) => StatusCode::OK,
    };
    let version = published.version();
    let installs = db::install_totals(&state.db)
        .await?
        .get(&(version.plugin_id.clone(), version.version.clone()))
        .copied()
        .unwrap_or(0);
    let body = index_version(version, &state.config.public_url, installs);
    Ok((status, Json(body)).into_response())
}

/// `POST /v1/yank`
pub async fn yank(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let claims = authenticate(&state, &headers).await?;
    let request: YankRequest = parse(&body)?;
    let plugins = publish::registered_plugins(&state.db, &claims).await?;
    let plugin = match (&request.id, plugins.as_slice()) {
        (Some(id), plugins) => plugins
            .iter()
            .find(|plugin| plugin.id == *id)
            .ok_or_else(|| {
                ApiError::forbidden(
                    "not_registered",
                    format!("{id} is not a plugin of {}", claims.repository),
                )
            })?,
        (None, [plugin]) => plugin,
        (None, _) => {
            return Err(ApiError::bad_request(format!(
                "{} holds several plugins; name one with `id`",
                claims.repository
            )));
        }
    };
    if !db::yank(&state.db, &plugin.id, &request.version).await? {
        return Err(ApiError::not_found(
            "unknown_version",
            format!("{} has no version {}", plugin.id, request.version),
        ));
    }
    tracing::info!(
        plugin = plugin.id,
        version = request.version,
        run = claims.run_url(),
        "yanked a version"
    );
    state.rebuild_index().await?;
    Ok(StatusCode::NO_CONTENT)
}
