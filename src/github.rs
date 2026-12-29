//! The GitHub REST API, as far as the marketplace needs it: repositories,
//! the registry's files, releases, release assets and attestations.

use std::time::Duration;

use axum::http::StatusCode;
use bytes::Bytes;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, LOCATION};
use serde::{Deserialize, de::DeserializeOwned};
use url::Url;

use crate::config::GitHubConfig;

/// How long an API call may take.
const API_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an asset download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// How many redirects an asset download follows.
const MAX_REDIRECTS: usize = 5;
const ACCEPT_JSON: &str = "application/vnd.github+json";
const ACCEPT_RAW: &str = "application/vnd.github.raw+json";
const API_VERSION_HEADER: &str = "x-github-api-version";
const API_VERSION: &str = "2022-11-28";

/// Why a GitHub call gave nothing.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GitHubError {
    /// GitHub answered 404.
    #[error("GitHub has no such thing: {0}")]
    NotFound(String),
    /// GitHub failed or answered something unexpected; a retry may help.
    #[error("GitHub failed: {0}")]
    Failed(String),
    /// A download left the hosts GitHub serves release assets from.
    #[error("refusing to download from {0}: not a GitHub release host")]
    ForeignHost(String),
    /// A release asset is larger than the server accepts.
    #[error("the asset is larger than {0} bytes")]
    TooLarge(u64),
}

/// A repository (`GET /repos/{owner}/{name}`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Repository {
    /// The numeric id, which survives renames and transfers.
    pub id: i64,
    /// `owner/name`, as it is now.
    pub full_name: String,
    /// The star count.
    #[serde(default)]
    pub stargazers_count: i64,
    /// The description.
    #[serde(default)]
    pub description: Option<String>,
    /// The homepage the repository names.
    #[serde(default)]
    pub homepage: Option<String>,
    /// The repository's page on GitHub.
    #[serde(default)]
    pub html_url: Option<String>,
}

/// An entry of a directory listing (`GET /repos/…/contents/{dir}`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DirectoryEntry {
    /// The file name.
    pub name: String,
    /// The path in the repository.
    pub path: String,
    /// `file`, `dir`, `symlink` or `submodule`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// A release (`GET /repos/…/releases/tags/{tag}`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Release {
    /// The tag.
    pub tag_name: String,
    /// Whether it is an unpublished draft.
    #[serde(default)]
    pub draft: bool,
    /// Whether it is marked as a pre-release.
    #[serde(default)]
    pub prerelease: bool,
    /// When it was published (RFC 3339).
    #[serde(default)]
    pub published_at: Option<String>,
    /// The attached files.
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// A file attached to a release.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    /// The file name.
    pub name: String,
    /// The size GitHub recorded, in bytes.
    #[serde(default)]
    pub size: u64,
    /// The public download URL on github.com.
    pub browser_download_url: String,
}

#[derive(Deserialize)]
struct Attestations {
    #[serde(default)]
    attestations: Vec<Attestation>,
}

#[derive(Deserialize)]
struct Attestation {
    bundle: serde_json::Value,
}

/// A GitHub API client.
#[derive(Clone, Debug)]
pub struct GitHub {
    api: reqwest::Client,
    downloads: reqwest::Client,
    config: GitHubConfig,
}

impl GitHub {
    /// A client for `config.api_url`.
    pub fn new(config: GitHubConfig) -> anyhow::Result<Self> {
        let api = reqwest::Client::builder()
            .timeout(API_TIMEOUT)
            .user_agent(crate::USER_AGENT)
            .build()?;
        let downloads = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            // Redirects are followed by hand, each checked against the
            // allowed hosts.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(crate::USER_AGENT)
            .build()?;
        Ok(Self {
            api,
            downloads,
            config,
        })
    }

    /// The registry repository, `InteliCraft/plugins`.
    pub fn registry_repo(&self) -> &str {
        &self.config.registry_repo
    }

    /// A repository by name. A renamed repository answers under its old
    /// name with its new `full_name`.
    pub async fn repository(&self, repo: &str) -> Result<Repository, GitHubError> {
        self.json(&format!("repos/{repo}"), ACCEPT_JSON).await
    }

    /// The entries of a directory at `git_ref` (the default branch when
    /// `None`).
    pub async fn directory(
        &self,
        repo: &str,
        path: &str,
        git_ref: Option<&str>,
    ) -> Result<Vec<DirectoryEntry>, GitHubError> {
        self.json(&contents_path(repo, path, git_ref), ACCEPT_JSON)
            .await
    }

    /// The text of a file at `git_ref` (the default branch when `None`).
    pub async fn file(
        &self,
        repo: &str,
        path: &str,
        git_ref: Option<&str>,
    ) -> Result<String, GitHubError> {
        let path = contents_path(repo, path, git_ref);
        let response = self.get(&path, ACCEPT_RAW).await?;
        response.text().await.map_err(|error| failed(&path, &error))
    }

    /// The release with `tag`.
    pub async fn release_by_tag(&self, repo: &str, tag: &str) -> Result<Release, GitHubError> {
        self.json(
            &format!("repos/{repo}/releases/tags/{}", encode_segment(tag)),
            ACCEPT_JSON,
        )
        .await
    }

    /// The decoded DSSE payloads (in-toto statements) of the attestations
    /// GitHub holds for an artifact of `repo` with this SHA-256. Empty when
    /// there are none.
    pub async fn attestation_statements(
        &self,
        repo: &str,
        sha256: &str,
    ) -> Result<Vec<serde_json::Value>, GitHubError> {
        use base64::Engine as _;

        let path = format!("repos/{repo}/attestations/sha256:{sha256}");
        let listed: Attestations = match self.json(&path, ACCEPT_JSON).await {
            Ok(listed) => listed,
            Err(GitHubError::NotFound(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(listed
            .attestations
            .iter()
            .filter_map(|attestation| {
                let payload = attestation
                    .bundle
                    .pointer("/dsseEnvelope/payload")?
                    .as_str()?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .ok()?;
                serde_json::from_slice(&bytes).ok()
            })
            .collect())
    }

    /// Downloads a release asset. The URL and every redirect must be on a
    /// host GitHub serves release assets from, and the body may not exceed
    /// the size cap. The API token is not sent.
    pub async fn download_asset(&self, url: &str) -> Result<Bytes, GitHubError> {
        let limit = self.config.max_asset_bytes;
        let mut url = Url::parse(url).map_err(|_| GitHubError::ForeignHost(url.to_owned()))?;
        for _ in 0..=MAX_REDIRECTS {
            self.check_download_origin(&url)?;
            let mut response = self
                .downloads
                .get(url.clone())
                .header(ACCEPT, "application/octet-stream")
                .send()
                .await
                .map_err(|error| failed("the asset", &error))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| {
                        GitHubError::Failed("a redirect of the asset names no location".into())
                    })?;
                url = url.join(location).map_err(|_| {
                    GitHubError::Failed("a redirect of the asset is not a URL".into())
                })?;
                continue;
            }
            if status == StatusCode::NOT_FOUND {
                return Err(GitHubError::NotFound("the asset".into()));
            }
            if !status.is_success() {
                return Err(GitHubError::Failed(format!(
                    "the asset download answered {status}"
                )));
            }
            if response
                .content_length()
                .is_some_and(|length| length > limit)
            {
                return Err(GitHubError::TooLarge(limit));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| failed("the asset", &error))?
            {
                if (body.len() + chunk.len()) as u64 > limit {
                    return Err(GitHubError::TooLarge(limit));
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(Bytes::from(body));
        }
        Err(GitHubError::Failed(
            "the asset download redirects too often".into(),
        ))
    }

    fn check_download_origin(&self, url: &Url) -> Result<(), GitHubError> {
        let origin = url.origin().ascii_serialization();
        if self.config.download_origins.contains(&origin) {
            Ok(())
        } else {
            Err(GitHubError::ForeignHost(origin))
        }
    }

    async fn json<T: DeserializeOwned>(&self, path: &str, accept: &str) -> Result<T, GitHubError> {
        let response = self.get(path, accept).await?;
        response.json().await.map_err(|error| failed(path, &error))
    }

    async fn get(&self, path: &str, accept: &str) -> Result<reqwest::Response, GitHubError> {
        let mut request = self
            .api
            .get(format!("{}/{path}", self.config.api_url))
            .header(ACCEPT, accept)
            .header(API_VERSION_HEADER, API_VERSION);
        if let Some(token) = &self.config.token
            && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        {
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        let response = request.send().await.map_err(|error| failed(path, &error))?;
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::NOT_FOUND => Err(GitHubError::NotFound(path.to_owned())),
            status => Err(GitHubError::Failed(format!("{path} answered {status}"))),
        }
    }
}

fn failed(what: &str, error: &reqwest::Error) -> GitHubError {
    let kind = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "could not connect"
    } else if error.is_decode() {
        "answered something unexpected"
    } else {
        "failed"
    };
    GitHubError::Failed(format!("{what} {kind}"))
}

fn contents_path(repo: &str, path: &str, git_ref: Option<&str>) -> String {
    let path = path
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    match git_ref {
        Some(git_ref) => format!(
            "repos/{repo}/contents/{path}?ref={}",
            encode_segment(git_ref)
        ),
        None => format!("repos/{repo}/contents/{path}"),
    }
}

/// Percent-encodes one path segment or query value.
fn encode_segment(segment: &str) -> String {
    url::form_urlencoded::byte_serialize(segment.as_bytes())
        .collect::<String>()
        // Form encoding writes a space as `+`; a path wants `%20`.
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_encoded() {
        assert_eq!(
            contents_path("o/r", "plugins/a b.toml", Some("feature/x")),
            "repos/o/r/contents/plugins/a%20b.toml?ref=feature%2Fx"
        );
        assert_eq!(
            contents_path("o/r", "owners.toml", None),
            "repos/o/r/contents/owners.toml"
        );
    }

    #[test]
    fn only_release_hosts_are_downloaded_from() {
        let github = GitHub::new(GitHubConfig {
            api_url: GitHubConfig::DEFAULT_API_URL.into(),
            token: None,
            registry_repo: GitHubConfig::DEFAULT_REGISTRY_REPO.into(),
            download_origins: GitHubConfig::default_download_origins(),
            max_asset_bytes: 1,
        })
        .unwrap();
        let check = |url: &str| github.check_download_origin(&Url::parse(url).unwrap());
        assert!(check("https://github.com/o/r/releases/download/v1/a.zip").is_ok());
        assert!(check("https://release-assets.githubusercontent.com/x").is_ok());
        assert!(check("https://objects.githubusercontent.com/x").is_ok());
        assert!(check("http://github.com/o/r").is_err());
        assert!(check("https://github.com.evil.example/o/r").is_err());
        assert!(check("https://github.com:8443/o/r").is_err());
        assert!(check("https://gist.githubusercontent.com/x").is_err());
    }
}
