//! What the server does on its own: the registry sync at startup and once a
//! day, and keeping the index fresh. There is no cron anywhere.

use std::time::{Duration, Instant};

use crate::AppState;

/// How often the index is rebuilt from the database, to pick up install
/// counts and what `admin` commands changed.
const INDEX_REFRESH: Duration = Duration::from_secs(60);
/// How often the registry is synced without a webhook asking. The sync
/// also refreshes every repository's stars.
const SYNC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// How soon a failed sync is tried again.
const SYNC_RETRY: Duration = Duration::from_secs(10 * 60);

/// Runs until the task is dropped: syncs the registry now and daily, and
/// refreshes the index every minute.
pub async fn run(state: AppState) {
    let mut next_sync = Instant::now();
    let mut ticks = tokio::time::interval(INDEX_REFRESH);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if Instant::now() >= next_sync {
            next_sync = Instant::now()
                + match state.sync_registry(None).await {
                    Ok(_) => SYNC_INTERVAL,
                    Err(error) => {
                        tracing::warn!(error = format!("{error:#}"), "the registry sync failed");
                        SYNC_RETRY
                    }
                };
        }
        if let Err(error) = state.index.rebuild(&state.db).await {
            tracing::warn!(%error, "cannot rebuild the index");
        }
        state.prune_rate_limits();
    }
}
