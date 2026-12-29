//! The operator's commands, run next to the server against its database.
//!
//! The running server picks up what they change within a minute, when it
//! next refreshes the index.

use std::path::Path;

use anyhow::{Context as _, bail};
use sqlx::SqlitePool;

use crate::{
    db,
    github::GitHub,
    publish::{Published, publish_release},
    registry,
};

/// `admin hide <id>` and `admin unhide <id>`: takes a plugin out of the
/// index, or puts it back.
pub async fn set_hidden(db: &SqlitePool, id: &str, hidden: bool) -> anyhow::Result<String> {
    if !db::set_hidden(db, id, hidden).await? {
        bail!("there is no plugin {id}");
    }
    Ok(format!(
        "{id} is now {}",
        if hidden { "hidden" } else { "visible" }
    ))
}

/// `admin yank <id> <version>`: withdraws a version.
pub async fn yank(db: &SqlitePool, id: &str, version: &str) -> anyhow::Result<String> {
    if !db::yank(db, id, version).await? {
        bail!("{id} has no version {version}");
    }
    Ok(format!("{id} {version} is yanked"))
}

/// `admin verify-owner <login>`: marks a GitHub user or organisation as a
/// verified publisher, in addition to the registry's `owners.toml`.
pub async fn verify_owner(db: &SqlitePool, login: &str) -> anyhow::Result<String> {
    let valid = !login.is_empty() && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        bail!("`{login}` is not a GitHub login");
    }
    db::add_admin_owner(db, login).await?;
    db::refresh_verified(db).await?;
    Ok(format!("{login} is a verified owner"))
}

/// `admin stats`: totals, and installs per plugin.
pub async fn stats(db: &SqlitePool) -> anyhow::Result<String> {
    use std::fmt::Write as _;

    let stats = db::stats(db).await?;
    let mut text = String::new();
    writeln!(
        text,
        "plugins   {} ({} hidden)",
        stats.plugins, stats.hidden
    )?;
    writeln!(
        text,
        "versions  {} ({} yanked)",
        stats.versions, stats.yanked
    )?;
    writeln!(
        text,
        "ratings   {} by {} users",
        stats.ratings, stats.raters
    )?;
    writeln!(text, "installs  {}", stats.installs)?;
    for (plugin, installs) in &stats.installs_by_plugin {
        writeln!(text, "  {installs:>8}  {plugin}")?;
    }
    Ok(text.trim_end().to_owned())
}

/// `admin backup <path>`: a consistent copy of the live database.
pub async fn backup(db: &SqlitePool, path: &Path) -> anyhow::Result<String> {
    db::backup(db, path).await?;
    Ok(format!("backed up to {}", path.display()))
}

/// `admin import-release <id> <tag>`: publishes an existing release without
/// a CI token. Every other publish check runs, the attestation included;
/// the version carries no provenance, as no run vouched for it.
pub async fn import_release(
    db: &SqlitePool,
    github: &GitHub,
    id: &str,
    tag: &str,
) -> anyhow::Result<String> {
    if db::plugin(db, id).await?.is_none() {
        // A fresh database: the registry was never read.
        registry::sync(db, github, None)
            .await
            .context("cannot sync the registry")?;
    }
    let Some(plugin) = db::plugin(db, id).await? else {
        bail!("{id} is not in the registry ({})", github.registry_repo());
    };
    if let Some(reason) = &plugin.sync_error {
        bail!("{id} is refused: {reason}");
    }
    let published = publish_release(db, github, id, &plugin.repo, tag, None)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message))?;
    let version = published.version();
    Ok(match &published {
        Published::Created(_) => format!(
            "imported {id} {} (sha256 {})",
            version.version, version.sha256
        ),
        Published::Existing(_) => format!("{id} {} was already published", version.version),
    })
}
