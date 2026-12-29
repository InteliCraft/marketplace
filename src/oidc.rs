//! GitHub Actions OIDC tokens: how plugin CI proves which repository and
//! tag it runs for.
//!
//! A token is an RS256 JWT signed by GitHub's issuer. It is checked against
//! the issuer's JWKS (cached), and its `iss`, `aud` (this server's public
//! URL) and `exp` are required.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header, errors::ErrorKind, jwk::JwkSet,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{config::OidcConfig, error::ApiError};

/// How long a fetched JWKS is used.
const JWKS_TTL: Duration = Duration::from_secs(60 * 60);
/// How soon the JWKS may be fetched again for a key id it lacks; GitHub
/// rotates keys, and unknown ids must not turn into a request each.
const JWKS_MIN_REFETCH: Duration = Duration::from_secs(60);
/// How long the issuer gets to answer.
const JWKS_TIMEOUT: Duration = Duration::from_secs(10);

/// The claims of a GitHub Actions token this server reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// The repository the workflow ran in, `owner/name`.
    pub repository: String,
    /// Its numeric id, which survives renames. GitHub sends a string.
    pub repository_id: String,
    /// The git ref that triggered the run, `refs/tags/v1.0.0`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The commit the run built.
    pub sha: String,
    /// The workflow file of the job,
    /// `owner/name/.github/workflows/release.yml@refs/tags/v1.0.0`.
    #[serde(default)]
    pub job_workflow_ref: Option<String>,
    /// The workflow that started the run, when the job's is absent.
    #[serde(default)]
    pub workflow_ref: Option<String>,
    /// The run's id.
    pub run_id: String,
}

impl Claims {
    /// The repository's numeric id.
    pub fn repository_id(&self) -> Option<i64> {
        self.repository_id.parse().ok()
    }

    /// The run's page on GitHub.
    pub fn run_url(&self) -> String {
        format!(
            "https://github.com/{}/actions/runs/{}",
            self.repository, self.run_id
        )
    }

    /// The workflow that built the release.
    pub fn workflow(&self) -> &str {
        self.job_workflow_ref
            .as_deref()
            .or(self.workflow_ref.as_deref())
            .unwrap_or_default()
    }
}

/// Why a token was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OidcError {
    /// The token is missing, malformed, expired, for another audience or
    /// not signed by the issuer: 401.
    Invalid(String),
    /// The issuer's keys could not be fetched: 502.
    Unavailable(String),
}

impl From<OidcError> for ApiError {
    fn from(error: OidcError) -> Self {
        match error {
            OidcError::Invalid(message) => Self::invalid_token(message),
            OidcError::Unavailable(message) => Self::github_failed(message),
        }
    }
}

struct CachedKeys {
    keys: Arc<JwkSet>,
    fetched: Instant,
}

/// Verifies GitHub Actions tokens.
pub struct OidcVerifier {
    http: reqwest::Client,
    config: OidcConfig,
    cache: Mutex<Option<CachedKeys>>,
}

impl std::fmt::Debug for OidcVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcVerifier")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OidcVerifier {
    /// A verifier for tokens of `config.issuer` meant for `config.audience`.
    pub fn new(config: OidcConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(JWKS_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::USER_AGENT)
            .build()?;
        Ok(Self {
            http,
            config,
            cache: Mutex::new(None),
        })
    }

    /// Checks `token` and returns its claims.
    pub async fn verify(&self, token: &str) -> Result<Claims, OidcError> {
        let invalid = |message: &str| OidcError::Invalid(message.to_owned());
        let header = decode_header(token).map_err(|_| invalid("the token is not a JWT"))?;
        if header.alg != Algorithm::RS256 {
            return Err(invalid("the token is not signed with RS256"));
        }
        let key_id = header
            .kid
            .ok_or_else(|| invalid("the token names no signing key"))?;
        let keys = self.keys_for(&key_id).await?;
        let key = keys
            .find(&key_id)
            .ok_or_else(|| invalid("the token is signed with a key the issuer does not publish"))?;
        let key = DecodingKey::from_jwk(key)
            .map_err(|_| OidcError::Unavailable("the issuer published an unusable key".into()))?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.config.audience]);
        validation.set_issuer(&[&self.config.issuer]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_nbf = true;

        decode::<Claims>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|error| {
                invalid(match error.kind() {
                    ErrorKind::ExpiredSignature => "the token has expired",
                    ErrorKind::InvalidAudience => "the token is for another audience",
                    ErrorKind::InvalidIssuer => "the token is from another issuer",
                    ErrorKind::InvalidSignature => "the token's signature is wrong",
                    ErrorKind::ImmatureSignature => "the token is not valid yet",
                    ErrorKind::MissingRequiredClaim(_) | ErrorKind::Json(_) => {
                        "the token lacks claims of a GitHub Actions token"
                    }
                    _ => "the token is invalid",
                })
            })
    }

    /// The issuer's keys, fetched again when they are old or lack `key_id`.
    async fn keys_for(&self, key_id: &str) -> Result<Arc<JwkSet>, OidcError> {
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.as_ref() {
            let age = cached.fetched.elapsed();
            let has_key = cached.keys.find(key_id).is_some();
            if (has_key && age < JWKS_TTL) || (!has_key && age < JWKS_MIN_REFETCH) {
                return Ok(cached.keys.clone());
            }
        }
        match self.fetch().await {
            Ok(keys) => {
                let keys = Arc::new(keys);
                *cache = Some(CachedKeys {
                    keys: keys.clone(),
                    fetched: Instant::now(),
                });
                Ok(keys)
            }
            Err(error) => {
                tracing::warn!(%error, "cannot fetch the OIDC issuer's keys");
                Err(OidcError::Unavailable(
                    "cannot fetch the token issuer's keys".into(),
                ))
            }
        }
    }

    async fn fetch(&self) -> Result<JwkSet, reqwest::Error> {
        self.http
            .get(&self.config.jwks_url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}

/// The token of an `Authorization: Bearer <token>` header.
pub fn bearer_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}
