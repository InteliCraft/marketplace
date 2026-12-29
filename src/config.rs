//! Settings, read from the environment at start.
//!
//! The variables are documented in `docs/marketplace-api.md` ("Server
//! settings") and `docs/deployment.md`.

use std::{fmt, net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context as _, bail};
use url::Url;

/// The file name of the database inside the state directory.
const DATABASE_FILE: &str = "marketplace.sqlite";
/// The credential the NixOS module passes the signing key as.
const SIGNING_KEY_CREDENTIAL: &str = "signing-key";

/// A secret setting. Its `Debug` and `Display` never show the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// How the server reaches GitHub.
#[derive(Clone, Debug)]
pub struct GitHubConfig {
    /// The REST API's base, `https://api.github.com`.
    pub api_url: String,
    /// A read-only token, for the API's rate limits.
    pub token: Option<Secret>,
    /// The registry repository, `InteliCraft/plugins`.
    pub registry_repo: String,
    /// The origins (`https://github.com`) a release asset may be fetched
    /// from, redirects included.
    pub download_origins: Vec<String>,
    /// The largest release asset accepted, in bytes.
    pub max_asset_bytes: u64,
}

impl GitHubConfig {
    /// The production API.
    pub const DEFAULT_API_URL: &str = "https://api.github.com";
    /// The registry repository.
    pub const DEFAULT_REGISTRY_REPO: &str = "InteliCraft/plugins";
    /// 64 MiB.
    pub const DEFAULT_MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;

    /// The hosts GitHub serves release assets from.
    pub fn default_download_origins() -> Vec<String> {
        [
            "https://github.com",
            "https://objects.githubusercontent.com",
            "https://release-assets.githubusercontent.com",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// The settings for GitHub, from the environment.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let mut download_origins = Self::default_download_origins();
        let api_url = match get("GITHUB_API_URL") {
            // A stand-in for GitHub (tests) serves the assets as well.
            Some(url) => {
                let url = base_url("GITHUB_API_URL", &url)?;
                download_origins.push(origin_of("GITHUB_API_URL", &url)?);
                url
            }
            None => Self::DEFAULT_API_URL.to_owned(),
        };
        Ok(Self {
            api_url,
            token: get("GITHUB_TOKEN").map(Secret::new),
            registry_repo: get("REGISTRY_REPO")
                .unwrap_or_else(|| Self::DEFAULT_REGISTRY_REPO.to_owned()),
            download_origins,
            max_asset_bytes: Self::DEFAULT_MAX_ASSET_BYTES,
        })
    }
}

/// How CI tokens (GitHub Actions OIDC) are checked.
#[derive(Clone, Debug)]
pub struct OidcConfig {
    /// The `iss` a token must carry.
    pub issuer: String,
    /// Where the issuer's signing keys are.
    pub jwks_url: String,
    /// The `aud` a token must carry: the server's public URL.
    pub audience: String,
}

impl OidcConfig {
    /// GitHub Actions' token issuer.
    pub const DEFAULT_ISSUER: &str = "https://token.actions.githubusercontent.com";
}

/// Rate limits. Each is a burst and the time one more request takes to
/// become available again.
#[derive(Clone, Debug)]
pub struct Limits {
    /// The index, its signature and downloads, per IP.
    pub public: Quota,
    /// The account and rating API, per IP.
    pub account: Quota,
    /// Publishing and yanking, per IP.
    pub publish: Quota,
    /// The registry webhook, per IP.
    pub hooks: Quota,
    /// Rating writes, per signed-in user.
    pub user_writes: Quota,
}

/// A burst and its refill period.
#[derive(Clone, Copy, Debug)]
pub struct Quota {
    /// How many requests may come at once.
    pub burst: u32,
    /// How long until one more is allowed.
    pub period: Duration,
}

impl Quota {
    /// `burst` requests at once, one more every `period`.
    pub const fn new(burst: u32, period: Duration) -> Self {
        Self { burst, period }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            public: Quota::new(120, Duration::from_millis(500)),
            account: Quota::new(60, Duration::from_secs(1)),
            publish: Quota::new(10, Duration::from_secs(6)),
            hooks: Quota::new(10, Duration::from_secs(6)),
            user_writes: Quota::new(30, Duration::from_secs(2)),
        }
    }
}

/// Everything `serve` needs.
#[derive(Clone, Debug)]
pub struct Config {
    /// The address to listen on (`BIND`).
    pub bind: SocketAddr,
    /// The SQLite database file.
    pub database: PathBuf,
    /// The server's own URL (`PUBLIC_URL`), without a trailing slash: the
    /// OIDC audience and the base of `download_url`.
    pub public_url: String,
    /// The website's origin (`WEBSITE_ORIGIN`): the only origin allowed
    /// credentialed CORS and writes.
    pub website_origin: String,
    /// Where the website's API is; the origin unless a test moved it.
    pub website_api_url: String,
    /// The service secret for the website's `/api/session`.
    pub website_session_secret: Secret,
    /// The HMAC secret of the registry webhook.
    pub registry_webhook_secret: Secret,
    /// The Ed25519 key that signs the index.
    pub signing_key_file: PathBuf,
    /// GitHub.
    pub github: GitHubConfig,
    /// CI tokens.
    pub oidc: OidcConfig,
    /// Rate limits.
    pub limits: Limits,
}

impl Config {
    /// The default of `BIND`.
    pub const DEFAULT_BIND: &str = "127.0.0.1:8787";

    /// Reads the settings from the process environment.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&env)
    }

    /// Reads the settings through `get`, which answers for a variable name.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let required = |name: &str| get(name).with_context(|| format!("{name} is not set"));

        let bind = get("BIND").unwrap_or_else(|| Self::DEFAULT_BIND.to_owned());
        let bind = bind
            .parse()
            .with_context(|| format!("BIND `{bind}` is not an address such as 127.0.0.1:8787"))?;

        let public_url = base_url("PUBLIC_URL", &required("PUBLIC_URL")?)?;
        let website_origin = required("WEBSITE_ORIGIN")?;
        let website_origin = origin_of("WEBSITE_ORIGIN", &website_origin)
            .and_then(|origin| {
                if origin == website_origin.trim_end_matches('/') {
                    Ok(origin)
                } else {
                    bail!("WEBSITE_ORIGIN `{website_origin}` must be an origin such as https://intelicraft.dev, without a path")
                }
            })?;
        let website_api_url = match get("WEBSITE_API_URL") {
            Some(url) => base_url("WEBSITE_API_URL", &url)?,
            None => website_origin.clone(),
        };

        let issuer = get("OIDC_ISSUER").unwrap_or_else(|| OidcConfig::DEFAULT_ISSUER.to_owned());
        let jwks_url = get("OIDC_JWKS_URL").unwrap_or_else(|| format!("{issuer}/.well-known/jwks"));

        Ok(Self {
            bind,
            database: database_path(get),
            website_origin,
            website_api_url,
            website_session_secret: non_empty_secret(
                "WEBSITE_SESSION_SECRET",
                required("WEBSITE_SESSION_SECRET")?,
            )?,
            registry_webhook_secret: non_empty_secret(
                "REGISTRY_WEBHOOK_SECRET",
                required("REGISTRY_WEBHOOK_SECRET")?,
            )?,
            signing_key_file: signing_key_file(get)?,
            github: GitHubConfig::from_lookup(get)?,
            oidc: OidcConfig {
                issuer,
                jwks_url,
                audience: public_url.clone(),
            },
            public_url,
            limits: Limits::default(),
        })
    }
}

/// The process environment; an empty variable counts as unset.
pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Where the database is: `DATABASE_URL` (a path, or `sqlite:<path>`), else
/// `marketplace.sqlite` in `STATE_DIRECTORY` (systemd sets it), else in the
/// working directory.
pub fn database_path(get: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(url) = get("DATABASE_URL") {
        let path = url
            .strip_prefix("sqlite://")
            .or_else(|| url.strip_prefix("sqlite:"))
            .unwrap_or(&url);
        return PathBuf::from(path);
    }
    match get("STATE_DIRECTORY") {
        // systemd joins several state directories with `:`.
        Some(directories) => {
            PathBuf::from(directories.split(':').next().unwrap_or_default()).join(DATABASE_FILE)
        }
        None => PathBuf::from(DATABASE_FILE),
    }
}

/// `SIGNING_KEY_FILE`, else the `signing-key` systemd credential.
fn signing_key_file(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<PathBuf> {
    if let Some(path) = get("SIGNING_KEY_FILE") {
        return Ok(PathBuf::from(path));
    }
    match get("CREDENTIALS_DIRECTORY") {
        Some(directory) => Ok(PathBuf::from(directory).join(SIGNING_KEY_CREDENTIAL)),
        None => bail!("SIGNING_KEY_FILE is not set"),
    }
}

fn non_empty_secret(name: &str, value: String) -> anyhow::Result<Secret> {
    if value.trim().is_empty() {
        bail!("{name} is empty");
    }
    Ok(Secret::new(value))
}

/// An http(s) URL without a trailing slash.
fn base_url(name: &str, value: &str) -> anyhow::Result<String> {
    let url = Url::parse(value).with_context(|| format!("{name} `{value}` is not a URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("{name} `{value}` must be an http(s) URL");
    }
    Ok(value.trim_end_matches('/').to_owned())
}

/// The origin (`scheme://host[:port]`) of a URL.
fn origin_of(name: &str, value: &str) -> anyhow::Result<String> {
    let url = Url::parse(value).with_context(|| format!("{name} `{value}` is not a URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("{name} `{value}` must be an http(s) URL");
    }
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    const REQUIRED: [(&str, &str); 5] = [
        ("PUBLIC_URL", "https://plugins.intelicraft.dev/"),
        ("WEBSITE_ORIGIN", "https://intelicraft.dev"),
        ("WEBSITE_SESSION_SECRET", "s3cret"),
        ("REGISTRY_WEBHOOK_SECRET", "hook"),
        ("SIGNING_KEY_FILE", "/run/key"),
    ];

    #[test]
    fn production_settings_have_defaults() {
        let config = Config::from_lookup(&lookup(&REQUIRED)).unwrap();
        assert_eq!(config.bind.to_string(), "127.0.0.1:8787");
        assert_eq!(config.public_url, "https://plugins.intelicraft.dev");
        assert_eq!(config.oidc.audience, "https://plugins.intelicraft.dev");
        assert_eq!(config.website_api_url, "https://intelicraft.dev");
        assert_eq!(
            config.oidc.jwks_url,
            "https://token.actions.githubusercontent.com/.well-known/jwks"
        );
        assert_eq!(config.github.api_url, "https://api.github.com");
        assert_eq!(config.github.download_origins.len(), 3);
        assert_eq!(config.database, PathBuf::from("marketplace.sqlite"));
    }

    #[test]
    fn a_missing_secret_is_an_error_and_secrets_do_not_print() {
        let mut pairs = REQUIRED.to_vec();
        pairs.retain(|(name, _)| *name != "WEBSITE_SESSION_SECRET");
        let error = Config::from_lookup(&lookup(&pairs)).unwrap_err();
        assert!(error.to_string().contains("WEBSITE_SESSION_SECRET"));

        let config = Config::from_lookup(&lookup(&REQUIRED)).unwrap();
        assert!(!format!("{config:?}").contains("s3cret"));
    }

    #[test]
    fn the_website_origin_has_no_path() {
        let mut pairs = REQUIRED.to_vec();
        pairs.retain(|(name, _)| *name != "WEBSITE_ORIGIN");
        pairs.push(("WEBSITE_ORIGIN", "https://intelicraft.dev/app"));
        assert!(Config::from_lookup(&lookup(&pairs)).is_err());
    }

    #[test]
    fn the_database_follows_the_state_directory() {
        assert_eq!(
            database_path(&lookup(&[("STATE_DIRECTORY", "/var/lib/m:/var/lib/other")])),
            PathBuf::from("/var/lib/m/marketplace.sqlite")
        );
        assert_eq!(
            database_path(&lookup(&[
                ("STATE_DIRECTORY", "/var/lib/m"),
                ("DATABASE_URL", "sqlite:///tmp/x.sqlite"),
            ])),
            PathBuf::from("/tmp/x.sqlite")
        );
    }

    #[test]
    fn the_signing_key_may_be_a_systemd_credential() {
        let mut pairs = REQUIRED.to_vec();
        pairs.retain(|(name, _)| *name != "SIGNING_KEY_FILE");
        pairs.push(("CREDENTIALS_DIRECTORY", "/run/credentials/x"));
        let config = Config::from_lookup(&lookup(&pairs)).unwrap();
        assert_eq!(
            config.signing_key_file,
            PathBuf::from("/run/credentials/x/signing-key")
        );
    }

    #[test]
    fn a_stand_in_for_github_may_serve_assets() {
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("GITHUB_API_URL", "http://127.0.0.1:4010/"));
        let config = Config::from_lookup(&lookup(&pairs)).unwrap();
        assert_eq!(config.github.api_url, "http://127.0.0.1:4010");
        assert!(
            config
                .github
                .download_origins
                .contains(&"http://127.0.0.1:4010".to_owned())
        );
    }
}
