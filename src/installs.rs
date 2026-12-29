//! Counting installs without keeping IPs.
//!
//! An install counts once per (client IP, plugin, version, UTC day). To
//! know a client was counted, only `SHA-256(salt, ip, plugin, version)` is
//! stored; the salt is random, lives in memory for one day and is never
//! written anywhere, so the hashes cannot be turned back into addresses.

use std::net::IpAddr;

use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
use time::Date;
use tokio::sync::Mutex;

use crate::{db, util::today};

struct DailySalt {
    day: Date,
    salt: [u8; 32],
}

/// Counts deduplicated installs.
pub struct InstallCounter {
    salt: Mutex<DailySalt>,
}

impl std::fmt::Debug for InstallCounter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallCounter").finish_non_exhaustive()
    }
}

impl InstallCounter {
    /// A counter with a fresh salt. Hashes left from an earlier run were
    /// made with a salt that is gone, so they are dropped.
    pub async fn new(db: &SqlitePool) -> sqlx::Result<Self> {
        db::clear_install_seen(db).await?;
        Ok(Self {
            salt: Mutex::new(DailySalt {
                day: today(),
                salt: rand::random(),
            }),
        })
    }

    /// Counts an install of `version` of `plugin_id` by `ip`, unless that
    /// client was already counted for it today. Returns whether it counted.
    pub async fn record(
        &self,
        db: &SqlitePool,
        ip: IpAddr,
        plugin_id: &str,
        version: &str,
    ) -> sqlx::Result<bool> {
        self.record_on(db, today(), ip, plugin_id, version).await
    }

    /// [`record`](Self::record) on a given day.
    pub async fn record_on(
        &self,
        db: &SqlitePool,
        day: Date,
        ip: IpAddr,
        plugin_id: &str,
        version: &str,
    ) -> sqlx::Result<bool> {
        let hash = {
            let mut salt = self.salt.lock().await;
            if salt.day != day {
                // A new day: a new salt, and yesterday's hashes go.
                db::clear_install_seen(db).await?;
                *salt = DailySalt {
                    day,
                    salt: rand::random(),
                };
            }
            let mut hasher = Sha256::new();
            hasher.update(salt.salt);
            match ip {
                IpAddr::V4(ip) => hasher.update(ip.octets()),
                IpAddr::V6(ip) => hasher.update(ip.octets()),
            }
            // Length-prefixed, so (`ab`, `c`) and (`a`, `bc`) differ.
            hasher.update((plugin_id.len() as u64).to_be_bytes());
            hasher.update(plugin_id.as_bytes());
            hasher.update(version.as_bytes());
            hasher.finalize()
        };
        db::record_install(db, &hash, plugin_id, version, &day.to_string()).await
    }
}
