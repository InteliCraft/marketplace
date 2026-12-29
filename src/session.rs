//! Who is signed in, as the website says.
//!
//! The website (`WEBSITE_ORIGIN`) owns GitHub sign-in, accounts and
//! sessions; the marketplace issues none. For each request that needs a
//! user, the browser's `__Secure-intelicraft_session` cookie, and nothing
//! else of the request, is forwarded to the website's `GET /api/session`
//! with the shared service secret. The answer is never cached, so a
//! sign-out on the website holds here at once.

use std::time::Duration;

use axum::http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{AUTHORIZATION, COOKIE},
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{config::Secret, error::ApiError, util::parse_rfc3339};

/// The website's session cookie.
pub const SESSION_COOKIE: &str = "__Secure-intelicraft_session";
/// How long the website gets to answer.
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(3);
/// The path of the session check on the website.
const SESSION_PATH: &str = "/api/session";
/// The largest answer read.
const MAX_BODY_BYTES: usize = 64 * 1024;
/// The longest cookie value forwarded.
const MAX_COOKIE_BYTES: usize = 4096;

/// A signed-in user, as the website's `/api/session` describes them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// The GitHub numeric user id, as a decimal string. Ratings are keyed
    /// by it.
    pub id: String,
    /// The GitHub login.
    pub login: String,
    /// The display name, when the account has one.
    pub name: Option<String>,
    /// The avatar's URL.
    pub avatar_url: Option<String>,
    /// When the GitHub account was created (RFC 3339).
    pub created_at: String,
}

impl Profile {
    /// When the GitHub account was created.
    pub fn created(&self) -> Option<OffsetDateTime> {
        parse_rfc3339(&self.created_at)
    }

    /// Whether the fields are what the contract promises.
    fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 20
            && self.id.bytes().all(|byte| byte.is_ascii_digit())
            && !self.login.is_empty()
            && self.created().is_some()
    }
}

/// Why there is no user for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// No cookie, or the website says the session is gone: 401.
    NoSession,
    /// The website could not vouch for the session: 503.
    Unavailable,
}

impl From<SessionError> for ApiError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NoSession => Self::no_session(),
            SessionError::Unavailable => Self::accounts_unavailable(),
        }
    }
}

/// Asks the website who a session cookie belongs to.
#[derive(Clone, Debug)]
pub struct SessionClient {
    http: reqwest::Client,
    url: String,
    secret: Secret,
}

impl SessionClient {
    /// A client for the website at `website_api_url`, authenticating with
    /// `secret`.
    pub fn new(website_api_url: &str, secret: Secret) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(SESSION_TIMEOUT)
            // A redirect is not an answer; following one could also carry
            // the cookie and the secret somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::USER_AGENT)
            .build()?;
        Ok(Self {
            http,
            url: format!("{website_api_url}{SESSION_PATH}"),
            secret,
        })
    }

    /// The user the request's session cookie belongs to.
    ///
    /// Identity comes from nowhere else: no other header, cookie or body
    /// field of the request is read or forwarded.
    pub async fn user(&self, headers: &HeaderMap) -> Result<Profile, SessionError> {
        let cookie = session_cookie(headers).ok_or(SessionError::NoSession)?;
        let mut cookie = HeaderValue::from_str(&format!("{SESSION_COOKIE}={cookie}"))
            .map_err(|_| SessionError::NoSession)?;
        cookie.set_sensitive(true);
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", self.secret.expose()))
            .map_err(|_| {
                tracing::error!("WEBSITE_SESSION_SECRET cannot be sent in a header");
                SessionError::Unavailable
            })?;
        authorization.set_sensitive(true);

        let response = self
            .http
            .get(&self.url)
            .header(COOKIE, cookie)
            .header(AUTHORIZATION, authorization)
            .send()
            .await
            .map_err(|error| {
                // `without_url` keeps the log to the kind of failure.
                tracing::warn!(error = %error.without_url(), "the session check failed");
                SessionError::Unavailable
            })?;
        let status = response.status();
        let body = read_capped(response).await.ok_or_else(|| {
            tracing::warn!(%status, "the session check's answer could not be read");
            SessionError::Unavailable
        })?;

        match status {
            StatusCode::OK => match serde_json::from_slice::<Profile>(&body) {
                Ok(profile) if profile.is_valid() => Ok(profile),
                _ => {
                    tracing::warn!("the session check answered 200 with an unexpected body");
                    Err(SessionError::Unavailable)
                }
            },
            // Missing, expired or revoked; the website promises no body.
            StatusCode::UNAUTHORIZED => Err(SessionError::NoSession),
            status => {
                // Includes 403: the website refusing the service secret.
                tracing::warn!(%status, "the website could not vouch for a session");
                Err(SessionError::Unavailable)
            }
        }
    }
}

/// The value of the session cookie among the request's `Cookie` headers.
fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == SESSION_COOKIE)
        .map(|(_, value)| value)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= MAX_COOKIE_BYTES
                // RFC 6265 cookie octets, optionally quoted.
                && value.bytes().all(|byte| {
                    byte.is_ascii_graphic() && !matches!(byte, b',' | b';' | b'\\')
                })
        })
}

/// The body, unless it is larger than anything the website should send.
async fn read_capped(mut response: reqwest::Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookies(values: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(COOKIE, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn only_the_session_cookie_is_picked() {
        let headers = cookies(&["theme=dark; __Secure-intelicraft_session=abc.DEF-123; other=1"]);
        assert_eq!(session_cookie(&headers), Some("abc.DEF-123"));
        let headers = cookies(&["a=b", "__Secure-intelicraft_session=xyz"]);
        assert_eq!(session_cookie(&headers), Some("xyz"));
    }

    #[test]
    fn a_missing_or_malformed_cookie_is_no_session() {
        assert_eq!(session_cookie(&cookies(&[])), None);
        assert_eq!(session_cookie(&cookies(&["intelicraft_session=abc"])), None);
        assert_eq!(
            session_cookie(&cookies(&["__Secure-intelicraft_session="])),
            None
        );
        assert_eq!(
            session_cookie(&cookies(&["__Secure-intelicraft_session=a b"])),
            None
        );
    }

    #[test]
    fn a_profile_needs_a_numeric_id_and_a_timestamp() {
        let profile = |id: &str, created_at: &str| Profile {
            id: id.into(),
            login: "octocat".into(),
            name: None,
            avatar_url: None,
            created_at: created_at.into(),
        };
        assert!(profile("583231", "2011-01-25T18:44:36Z").is_valid());
        assert!(!profile("octocat", "2011-01-25T18:44:36Z").is_valid());
        assert!(!profile("", "2011-01-25T18:44:36Z").is_valid());
        assert!(!profile("583231", "yesterday").is_valid());
    }
}
