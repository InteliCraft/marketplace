//! The SQLite database: plugins, versions, ratings and install counts.
//!
//! The schema is in `migrations/`, embedded in the binary and applied when
//! the database is opened.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    time::Duration,
};

use anyhow::Context as _;
use sqlx::{
    FromRow, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

use crate::util::now_rfc3339;

/// How long a writer waits for another one.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: u32 = 8;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Opens (and creates) the database at `path`, in WAL mode, and applies
/// the migrations.
pub async fn open(path: &Path) -> anyhow::Result<SqlitePool> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    let pool = SqlitePoolOptions::new()
        .max_connections(MAX_CONNECTIONS)
        .connect_with(options)
        .await
        .with_context(|| format!("cannot open the database {}", path.display()))?;
    MIGRATOR
        .run(&pool)
        .await
        .context("cannot migrate the database")?;
    Ok(pool)
}

/// A row of `plugins`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct PluginRow {
    /// The plugin id.
    pub id: String,
    /// The repository, `owner/name`.
    pub repo: String,
    /// The pinned GitHub repository id.
    pub repository_id: i64,
    /// The tags, a JSON array.
    pub tags: String,
    /// Whether the owner is a verified publisher.
    pub verified: bool,
    /// GitHub stars.
    pub stars: i64,
    /// The repository's homepage.
    pub homepage: Option<String>,
    /// The repository's description.
    pub description: Option<String>,
    /// Hidden by an admin.
    pub hidden: bool,
    /// Still in the registry.
    pub listed: bool,
    /// Why the last sync refused the entry.
    pub sync_error: Option<String>,
    /// How many users rated it.
    pub rating_count: i64,
    /// The sum of their stars.
    pub rating_sum: i64,
}

impl PluginRow {
    /// Whether the plugin is shown: in the registry, not hidden, and not
    /// refused by the last sync.
    pub fn is_visible(&self) -> bool {
        self.listed && !self.hidden && self.sync_error.is_none()
    }

    /// The owner part of the repository.
    pub fn owner(&self) -> &str {
        self.repo.split('/').next().unwrap_or_default()
    }
}

const PLUGIN_COLUMNS: &str = "id, repo, repository_id, tags, verified, stars, homepage, \
     description, hidden, listed, sync_error, rating_count, rating_sum";

/// What a registry sync knows about an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryPlugin<'a> {
    /// The plugin id.
    pub id: &'a str,
    /// The repository as GitHub names it now.
    pub repo: &'a str,
    /// The repository's numeric id.
    pub repository_id: i64,
    /// The tags, a JSON array.
    pub tags: &'a str,
    /// GitHub stars.
    pub stars: i64,
    /// The repository's homepage.
    pub homepage: Option<&'a str>,
    /// The repository's description.
    pub description: Option<&'a str>,
}

/// A row of `versions`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct VersionRow {
    /// The plugin id.
    pub plugin_id: String,
    /// Semver, without `v`.
    pub version: String,
    /// The release tag.
    pub tag: String,
    /// The asset's file name.
    pub asset_name: String,
    /// The asset on GitHub.
    pub asset_url: String,
    /// The asset's SHA-256, hex.
    pub sha256: String,
    /// The asset's size in bytes.
    pub size: i64,
    /// The plugin API, `"0.3"`.
    pub api: String,
    /// The plugin's name in this release.
    pub name: String,
    /// Its description in this release.
    pub description: String,
    /// `IndexCapabilities` as JSON.
    pub capabilities_json: String,
    /// `Vec<Grammar>` as JSON.
    pub grammars_json: String,
    /// The packed `plugin.toml`.
    pub manifest_toml: String,
    /// The packed README.
    pub readme: Option<String>,
    /// The packed icon, SVG text.
    pub icon: Option<String>,
    /// Marked as a pre-release on GitHub.
    pub prerelease: bool,
    /// `Provenance` as JSON; `None` for an imported release.
    pub provenance_json: Option<String>,
    /// Withdrawn.
    pub yanked: bool,
    /// When it was published (RFC 3339).
    pub published_at: String,
}

const VERSION_COLUMNS: &str = "plugin_id, version, tag, asset_name, asset_url, sha256, size, api, \
     name, description, capabilities_json, grammars_json, manifest_toml, readme, icon, \
     prerelease, provenance_json, yanked, published_at";

/// Totals for `admin stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Plugins in the registry.
    pub plugins: i64,
    /// Of those, hidden ones.
    pub hidden: i64,
    /// Published versions.
    pub versions: i64,
    /// Of those, yanked ones.
    pub yanked: i64,
    /// Ratings.
    pub ratings: i64,
    /// Users who rated something.
    pub raters: i64,
    /// Counted installs.
    pub installs: i64,
    /// Installs per plugin, most first.
    pub installs_by_plugin: Vec<(String, i64)>,
}

/// The plugin `id`, listed or not.
pub async fn plugin(db: &SqlitePool, id: &str) -> sqlx::Result<Option<PluginRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLUGIN_COLUMNS} FROM plugins WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Every plugin, by id.
pub async fn plugins(db: &SqlitePool) -> sqlx::Result<Vec<PluginRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLUGIN_COLUMNS} FROM plugins ORDER BY id"
    )))
    .fetch_all(db)
    .await
}

/// The registered plugins of the repository with this GitHub id.
pub async fn plugins_of_repository(
    db: &SqlitePool,
    repository_id: i64,
) -> sqlx::Result<Vec<PluginRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLUGIN_COLUMNS} FROM plugins WHERE repository_id = ?1 AND listed = 1 ORDER BY id"
    )))
    .bind(repository_id)
    .fetch_all(db)
    .await
}

/// Adds a plugin the registry lists for the first time, pinning its
/// repository id.
pub async fn insert_plugin(db: &SqlitePool, plugin: &RegistryPlugin<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO plugins (id, repo, repository_id, tags, stars, homepage, description, \
         registered_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(plugin.id)
    .bind(plugin.repo)
    .bind(plugin.repository_id)
    .bind(plugin.tags)
    .bind(plugin.stars)
    .bind(plugin.homepage)
    .bind(plugin.description)
    .bind(now_rfc3339())
    .execute(db)
    .await?;
    Ok(())
}

/// Updates a known plugin from the registry and GitHub. The pinned
/// repository id is never changed.
pub async fn update_plugin(db: &SqlitePool, plugin: &RegistryPlugin<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE plugins SET repo = ?2, tags = ?3, stars = ?4, homepage = ?5, description = ?6, \
         listed = 1, sync_error = NULL WHERE id = ?1 AND repository_id = ?7",
    )
    .bind(plugin.id)
    .bind(plugin.repo)
    .bind(plugin.tags)
    .bind(plugin.stars)
    .bind(plugin.homepage)
    .bind(plugin.description)
    .bind(plugin.repository_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Records the repository's new name after a rename seen at publish time.
pub async fn set_repo(db: &SqlitePool, id: &str, repo: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE plugins SET repo = ?2 WHERE id = ?1")
        .bind(id)
        .bind(repo)
        .execute(db)
        .await?;
    Ok(())
}

/// Records why a sync refused an entry.
pub async fn set_sync_error(db: &SqlitePool, id: &str, reason: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE plugins SET sync_error = ?2 WHERE id = ?1")
        .bind(id)
        .bind(reason)
        .execute(db)
        .await?;
    Ok(())
}

/// Marks whether the registry still lists a plugin.
pub async fn set_listed(db: &SqlitePool, id: &str, listed: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE plugins SET listed = ?2 WHERE id = ?1")
        .bind(id)
        .bind(listed)
        .execute(db)
        .await?;
    Ok(())
}

/// Hides or shows a plugin; `false` when there is no such plugin.
pub async fn set_hidden(db: &SqlitePool, id: &str, hidden: bool) -> sqlx::Result<bool> {
    let result = sqlx::query("UPDATE plugins SET hidden = ?2 WHERE id = ?1")
        .bind(id)
        .bind(hidden)
        .execute(db)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Replaces the verified owners the registry's `owners.toml` names.
pub async fn replace_registry_owners(db: &SqlitePool, owners: &[String]) -> sqlx::Result<()> {
    let mut transaction = db.begin().await?;
    sqlx::query("DELETE FROM verified_owners WHERE source = 'registry'")
        .execute(&mut *transaction)
        .await?;
    for owner in owners {
        sqlx::query(
            "INSERT OR IGNORE INTO verified_owners (login, source) VALUES (?1, 'registry')",
        )
        .bind(owner.to_lowercase())
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await
}

/// Adds a verified owner by hand (`admin verify-owner`).
pub async fn add_admin_owner(db: &SqlitePool, login: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO verified_owners (login, source) VALUES (?1, 'admin')")
        .bind(login.to_lowercase())
        .execute(db)
        .await?;
    Ok(())
}

/// Sets every plugin's `verified` from the verified owners.
pub async fn refresh_verified(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE plugins SET verified = EXISTS (SELECT 1 FROM verified_owners WHERE login = \
         lower(substr(plugins.repo, 1, instr(plugins.repo, '/') - 1)))",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// One version of a plugin, yanked or not.
pub async fn version(
    db: &SqlitePool,
    plugin_id: &str,
    version: &str,
) -> sqlx::Result<Option<VersionRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM versions WHERE plugin_id = ?1 AND version = ?2"
    )))
    .bind(plugin_id)
    .bind(version)
    .fetch_optional(db)
    .await
}

/// Every version that is not yanked.
pub async fn live_versions(db: &SqlitePool) -> sqlx::Result<Vec<VersionRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM versions WHERE yanked = 0"
    )))
    .fetch_all(db)
    .await
}

/// Stores a new version. `Ok(false)` when the version already exists (a
/// concurrent publish won).
pub async fn insert_version(db: &SqlitePool, row: &VersionRow) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "INSERT OR IGNORE INTO versions (plugin_id, version, tag, asset_name, asset_url, sha256, \
         size, api, name, description, capabilities_json, grammars_json, manifest_toml, readme, \
         icon, prerelease, provenance_json, yanked, published_at) VALUES (?1, ?2, ?3, ?4, ?5, \
         ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
    )
    .bind(&row.plugin_id)
    .bind(&row.version)
    .bind(&row.tag)
    .bind(&row.asset_name)
    .bind(&row.asset_url)
    .bind(&row.sha256)
    .bind(row.size)
    .bind(&row.api)
    .bind(&row.name)
    .bind(&row.description)
    .bind(&row.capabilities_json)
    .bind(&row.grammars_json)
    .bind(&row.manifest_toml)
    .bind(&row.readme)
    .bind(&row.icon)
    .bind(row.prerelease)
    .bind(&row.provenance_json)
    .bind(row.yanked)
    .bind(&row.published_at)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Yanks a version; `false` when there is no such version.
pub async fn yank(db: &SqlitePool, plugin_id: &str, version: &str) -> sqlx::Result<bool> {
    let result =
        sqlx::query("UPDATE versions SET yanked = 1 WHERE plugin_id = ?1 AND version = ?2")
            .bind(plugin_id)
            .bind(version)
            .execute(db)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// Recomputes the rating aggregates of the plugins in `ids` from `ratings`.
async fn recompute_ratings(
    connection: &mut sqlx::SqliteConnection,
    ids: &[String],
) -> sqlx::Result<()> {
    for id in ids {
        sqlx::query(
            "UPDATE plugins SET \
             rating_count = (SELECT COUNT(*) FROM ratings WHERE plugin_id = ?1), \
             rating_sum = (SELECT COALESCE(SUM(stars), 0) FROM ratings WHERE plugin_id = ?1) \
             WHERE id = ?1",
        )
        .bind(id)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

/// Sets (or replaces) a user's rating of a plugin and recomputes the
/// plugin's aggregate.
pub async fn set_rating(
    db: &SqlitePool,
    plugin_id: &str,
    user_id: &str,
    stars: u8,
) -> sqlx::Result<()> {
    let mut transaction = db.begin().await?;
    sqlx::query(
        "INSERT INTO ratings (plugin_id, github_user_id, stars, updated_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (plugin_id, github_user_id) DO UPDATE SET \
         stars = excluded.stars, updated_at = excluded.updated_at",
    )
    .bind(plugin_id)
    .bind(user_id)
    .bind(i64::from(stars))
    .bind(now_rfc3339())
    .execute(&mut *transaction)
    .await?;
    recompute_ratings(&mut transaction, &[plugin_id.to_owned()]).await?;
    transaction.commit().await
}

/// Removes a user's rating of a plugin; `false` when there was none.
pub async fn delete_rating(db: &SqlitePool, plugin_id: &str, user_id: &str) -> sqlx::Result<bool> {
    let mut transaction = db.begin().await?;
    let result = sqlx::query("DELETE FROM ratings WHERE plugin_id = ?1 AND github_user_id = ?2")
        .bind(plugin_id)
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
    recompute_ratings(&mut transaction, &[plugin_id.to_owned()]).await?;
    transaction.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Erases everything held for a user (their ratings) and recomputes the
/// aggregates of the plugins they rated. Returns how many ratings went.
pub async fn delete_user(db: &SqlitePool, user_id: &str) -> sqlx::Result<u64> {
    let mut transaction = db.begin().await?;
    let rated: Vec<String> =
        sqlx::query_scalar("SELECT plugin_id FROM ratings WHERE github_user_id = ?1")
            .bind(user_id)
            .fetch_all(&mut *transaction)
            .await?;
    let result = sqlx::query("DELETE FROM ratings WHERE github_user_id = ?1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
    recompute_ratings(&mut transaction, &rated).await?;
    transaction.commit().await?;
    Ok(result.rows_affected())
}

/// A user's ratings of visible plugins: plugin id to stars.
pub async fn ratings_of(db: &SqlitePool, user_id: &str) -> sqlx::Result<BTreeMap<String, u8>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT ratings.plugin_id, ratings.stars FROM ratings \
         JOIN plugins ON plugins.id = ratings.plugin_id \
         WHERE ratings.github_user_id = ?1 AND plugins.listed = 1 AND plugins.hidden = 0 \
         AND plugins.sync_error IS NULL",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(plugin, stars)| (plugin, u8::try_from(stars).unwrap_or_default()))
        .collect())
}

/// Counts an install unless `hash` was seen today. Returns whether it
/// counted.
pub async fn record_install(
    db: &SqlitePool,
    hash: &[u8],
    plugin_id: &str,
    version: &str,
    day: &str,
) -> sqlx::Result<bool> {
    let mut transaction = db.begin().await?;
    let seen = sqlx::query("INSERT OR IGNORE INTO install_seen (hash) VALUES (?1)")
        .bind(hash)
        .execute(&mut *transaction)
        .await?;
    let counted = seen.rows_affected() > 0;
    if counted {
        sqlx::query(
            "INSERT INTO installs_daily (plugin_id, version, day, count) VALUES (?1, ?2, ?3, 1) \
             ON CONFLICT (plugin_id, version, day) DO UPDATE SET count = count + 1",
        )
        .bind(plugin_id)
        .bind(version)
        .bind(day)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(counted)
}

/// Forgets who was counted; called when the day's salt changes.
pub async fn clear_install_seen(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM install_seen").execute(db).await?;
    Ok(())
}

/// Installs per (plugin, version), over all days.
pub async fn install_totals(db: &SqlitePool) -> sqlx::Result<HashMap<(String, String), u64>> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT plugin_id, version, SUM(count) FROM installs_daily GROUP BY plugin_id, version",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(plugin, version, count)| ((plugin, version), u64::try_from(count).unwrap_or(0)))
        .collect())
}

/// Totals for `admin stats`.
pub async fn stats(db: &SqlitePool) -> sqlx::Result<Stats> {
    let count = async |sql: &'static str| -> sqlx::Result<i64> {
        sqlx::query_scalar(sql).fetch_one(db).await
    };
    Ok(Stats {
        plugins: count("SELECT COUNT(*) FROM plugins WHERE listed = 1").await?,
        hidden: count("SELECT COUNT(*) FROM plugins WHERE hidden = 1").await?,
        versions: count("SELECT COUNT(*) FROM versions").await?,
        yanked: count("SELECT COUNT(*) FROM versions WHERE yanked = 1").await?,
        ratings: count("SELECT COUNT(*) FROM ratings").await?,
        raters: count("SELECT COUNT(DISTINCT github_user_id) FROM ratings").await?,
        installs: count("SELECT COALESCE(SUM(count), 0) FROM installs_daily").await?,
        installs_by_plugin: sqlx::query_as(
            "SELECT plugin_id, SUM(count) AS total FROM installs_daily GROUP BY plugin_id \
             ORDER BY total DESC, plugin_id LIMIT 20",
        )
        .fetch_all(db)
        .await?,
    })
}

/// Writes a consistent copy of the live database to `path` (SQLite's
/// `VACUUM INTO`), without stopping writers. `path` must not exist.
pub async fn backup(db: &SqlitePool, path: &Path) -> anyhow::Result<()> {
    let target = path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    if path.exists() {
        anyhow::bail!("{} already exists", path.display());
    }
    sqlx::query("VACUUM INTO ?1")
        .bind(target)
        .execute(db)
        .await
        .with_context(|| format!("cannot back up to {}", path.display()))?;
    Ok(())
}
