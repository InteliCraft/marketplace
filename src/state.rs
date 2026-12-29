//! What every request handler shares.

use std::{num::NonZeroU32, ops::Deref, sync::Arc, time::Duration};

use governor::{
    DefaultKeyedRateLimiter,
    clock::{Clock as _, DefaultClock, QuantaInstant},
    middleware::NoOpMiddleware,
};
use sqlx::SqlitePool;
use tokio::sync::Mutex;
use tower_governor::governor::{GovernorConfig, GovernorConfigBuilder};

use crate::{
    config::{Config, Quota},
    db,
    error::ApiError,
    github::GitHub,
    index::IndexCache,
    installs::InstallCounter,
    net::ClientIpKey,
    oidc::OidcVerifier,
    registry::{self, SyncReport},
    session::SessionClient,
    signing::IndexSigner,
};

/// A per-IP rate limit, as `tower_governor` configures one.
pub type IpLimit = Arc<GovernorConfig<ClientIpKey, NoOpMiddleware<QuantaInstant>>>;

/// The per-IP rate limits of the route groups.
#[derive(Clone, Debug)]
pub struct IpLimits {
    /// The index, its signature and downloads.
    pub public: IpLimit,
    /// The account and rating API.
    pub account: IpLimit,
    /// Publishing and yanking.
    pub publish: IpLimit,
    /// The registry webhook.
    pub hooks: IpLimit,
}

impl IpLimits {
    fn all(&self) -> [&IpLimit; 4] {
        [&self.public, &self.account, &self.publish, &self.hooks]
    }
}

fn ip_limit(quota: Quota) -> IpLimit {
    let mut builder = GovernorConfigBuilder::default().key_extractor(ClientIpKey);
    builder
        .period(quota.period.max(Duration::from_millis(1)))
        .burst_size(quota.burst.max(1));
    Arc::new(
        builder
            .finish()
            .expect("a quota with a positive period and burst is valid"),
    )
}

fn governor_quota(quota: Quota) -> governor::Quota {
    let burst = NonZeroU32::new(quota.burst).unwrap_or(NonZeroU32::MIN);
    governor::Quota::with_period(quota.period.max(Duration::from_millis(1)))
        .expect("a positive period is a valid quota")
        .allow_burst(burst)
}

/// The shared state; cheap to clone.
#[derive(Clone, Debug)]
pub struct AppState(Arc<Inner>);

/// What [`AppState`] holds.
#[derive(Debug)]
pub struct Inner {
    /// The settings.
    pub config: Config,
    /// The database.
    pub db: SqlitePool,
    /// GitHub.
    pub github: GitHub,
    /// The CI token verifier.
    pub oidc: OidcVerifier,
    /// The website's session check.
    pub sessions: SessionClient,
    /// The current index.
    pub index: IndexCache,
    /// The install counter.
    pub installs: InstallCounter,
    /// The per-IP rate limits.
    pub ip_limits: IpLimits,
    /// The per-user limit of rating writes, keyed by the user's id.
    user_writes: DefaultKeyedRateLimiter<String>,
    /// Held while the registry is synced.
    syncing: Mutex<()>,
}

impl Deref for AppState {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// Opens the database, loads the signing key and builds the first
    /// index.
    pub async fn new(config: Config) -> anyhow::Result<Self> {
        let db = db::open(&config.database).await?;
        let signer = IndexSigner::load(&config.signing_key_file)?;
        tracing::info!(key_id = signer.key_id(), "loaded the index signing key");
        let index = IndexCache::new(&db, signer, &config.public_url).await?;
        Ok(Self(Arc::new(Inner {
            github: GitHub::new(config.github.clone())?,
            oidc: OidcVerifier::new(config.oidc.clone())?,
            sessions: SessionClient::new(
                &config.website_api_url,
                config.website_session_secret.clone(),
            )?,
            installs: InstallCounter::new(&db).await?,
            ip_limits: IpLimits {
                public: ip_limit(config.limits.public),
                account: ip_limit(config.limits.account),
                publish: ip_limit(config.limits.publish),
                hooks: ip_limit(config.limits.hooks),
            },
            user_writes: governor::RateLimiter::keyed(governor_quota(config.limits.user_writes)),
            syncing: Mutex::new(()),
            index,
            db,
            config,
        })))
    }

    /// Rebuilds the index after a change.
    pub async fn rebuild_index(&self) -> Result<(), ApiError> {
        self.index.rebuild(&self.db).await?;
        Ok(())
    }

    /// Syncs the registry at `git_ref` (the default branch when `None`) and
    /// rebuilds the index. One sync runs at a time.
    pub async fn sync_registry(&self, git_ref: Option<&str>) -> anyhow::Result<SyncReport> {
        let _guard = self.syncing.lock().await;
        let report = registry::sync(&self.db, &self.github, git_ref).await?;
        self.index.rebuild(&self.db).await?;
        Ok(report)
    }

    /// Counts a rating write of the user `user_id`; 429 when they write too
    /// fast.
    pub fn check_user_write(&self, user_id: &str) -> Result<(), ApiError> {
        self.user_writes
            .check_key(&user_id.to_owned())
            .map_err(|not_until| {
                let wait = not_until.wait_time_from(DefaultClock::default().now());
                ApiError::rate_limited(wait.as_secs_f64().ceil() as u64)
            })
    }

    /// Drops rate-limit state of clients that have not been seen for a
    /// while.
    pub fn prune_rate_limits(&self) {
        for limit in self.ip_limits.all() {
            limit.limiter().retain_recent();
        }
        self.user_writes.retain_recent();
    }
}
