//! The plugin index, `index.json` (schema 2), and its signature.
//!
//! The index is built from the database, serialised once and kept in
//! memory with its ETag and signature as one [`Snapshot`]. A rebuild swaps
//! the whole snapshot atomically, so the index and the `.sig` a client
//! fetches always belong together.

use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use bytes::Bytes;
use plugin_manifest::index::{INDEX_SCHEMA, IndexDocument, IndexPlugin, IndexVersion, Rating};
use sqlx::SqlitePool;
use tokio::sync::Mutex;

use crate::{
    db::{self, PluginRow, VersionRow},
    signing::IndexSigner,
    util::{now_rfc3339, sha256_hex},
};

/// The hex digits of the index's SHA-256 an ETag carries.
const ETAG_LENGTH: usize = 32;

/// One state of the index: its bytes, their ETag and their signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The exact bytes of `index.json`.
    pub bytes: Bytes,
    /// A strong ETag of `bytes`, quotes included.
    pub etag: String,
    /// The text of `index.json.sig` for `bytes`.
    pub signature: String,
    /// A digest of the plugins alone, to tell a real change from a new
    /// `generated` time.
    content: String,
}

/// The current index, rebuilt on every change.
#[derive(Debug)]
pub struct IndexCache {
    current: ArcSwap<Snapshot>,
    signer: IndexSigner,
    public_url: String,
    rebuilding: Mutex<()>,
}

impl IndexCache {
    /// Builds the first snapshot from `db`.
    pub async fn new(db: &SqlitePool, signer: IndexSigner, public_url: &str) -> sqlx::Result<Self> {
        let plugins = build_plugins(db, public_url).await?;
        Ok(Self {
            current: ArcSwap::from_pointee(snapshot(plugins, &signer)),
            signer,
            public_url: public_url.to_owned(),
            rebuilding: Mutex::new(()),
        })
    }

    /// The index as it is now.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.current.load_full()
    }

    /// The key that signs the index.
    pub fn signer(&self) -> &IndexSigner {
        &self.signer
    }

    /// Rebuilds the index from `db`. The snapshot (and so the ETag) changes
    /// only when a plugin, version, rating or count did. Returns whether it
    /// changed.
    pub async fn rebuild(&self, db: &SqlitePool) -> sqlx::Result<bool> {
        // One rebuild at a time, so an older read never replaces a newer.
        let _guard = self.rebuilding.lock().await;
        let plugins = build_plugins(db, &self.public_url).await?;
        let next = snapshot(plugins, &self.signer);
        if next.content == self.current.load().content {
            return Ok(false);
        }
        self.current.store(Arc::new(next));
        Ok(true)
    }
}

fn snapshot(plugins: Vec<IndexPlugin>, signer: &IndexSigner) -> Snapshot {
    let content = sha256_hex(&serde_json::to_vec(&plugins).unwrap_or_default());
    let document = IndexDocument {
        schema: INDEX_SCHEMA,
        generated: Some(now_rfc3339()),
        plugins,
    };
    let bytes = serde_json::to_vec(&document).unwrap_or_default();
    let mut etag = sha256_hex(&bytes);
    etag.truncate(ETAG_LENGTH);
    Snapshot {
        signature: signer.sign(&bytes),
        etag: format!("\"{etag}\""),
        bytes: Bytes::from(bytes),
        content,
    }
}

/// The plugins of the index: visible plugins with at least one version
/// that is not yanked, by id.
pub async fn build_plugins(db: &SqlitePool, public_url: &str) -> sqlx::Result<Vec<IndexPlugin>> {
    let plugins = db::plugins(db).await?;
    let installs = db::install_totals(db).await?;
    let mut versions: HashMap<String, Vec<VersionRow>> = HashMap::new();
    for version in db::live_versions(db).await? {
        versions
            .entry(version.plugin_id.clone())
            .or_default()
            .push(version);
    }
    Ok(plugins
        .iter()
        .filter(|plugin| plugin.is_visible())
        .filter_map(|plugin| {
            let versions = versions.remove(&plugin.id)?;
            Some(index_plugin(plugin, versions, &installs, public_url))
        })
        .collect())
}

fn index_plugin(
    plugin: &PluginRow,
    mut versions: Vec<VersionRow>,
    installs: &HashMap<(String, String), u64>,
    public_url: &str,
) -> IndexPlugin {
    // Newest first; a release sorts after its pre-releases.
    versions.sort_by(|a, b| {
        let key = |row: &VersionRow| semver::Version::parse(&row.version).ok();
        key(b).cmp(&key(a)).then_with(|| b.version.cmp(&a.version))
    });
    let latest = versions
        .iter()
        .find(|version| !version.prerelease)
        .or(versions.first());
    let description = latest
        .map(|version| version.description.as_str())
        .filter(|description| !description.is_empty())
        .or(plugin.description.as_deref())
        .unwrap_or_default();
    // Installs of yanked versions still count for the plugin.
    let total_installs = installs
        .iter()
        .filter(|((id, _), _)| *id == plugin.id)
        .map(|(_, count)| count)
        .sum();
    IndexPlugin {
        id: plugin.id.clone(),
        name: latest.map(|version| version.name.clone()),
        description: Some(description.to_owned()),
        repo: plugin.repo.clone(),
        homepage: Some(
            plugin
                .homepage
                .clone()
                .filter(|homepage| !homepage.is_empty())
                .unwrap_or_else(|| format!("https://github.com/{}", plugin.repo)),
        ),
        tags: serde_json::from_str(&plugin.tags).unwrap_or_default(),
        verified: plugin.verified,
        stars: u64::try_from(plugin.stars).unwrap_or(0),
        installs: total_installs,
        rating: rating(plugin),
        updated: latest.map(|version| version.published_at.clone()),
        readme: latest.and_then(|version| version.readme.clone()),
        icon: latest.and_then(|version| version.icon.clone()),
        versions: versions
            .iter()
            .map(|version| {
                let count = installs
                    .get(&(version.plugin_id.clone(), version.version.clone()))
                    .copied()
                    .unwrap_or(0);
                index_version(version, public_url, count)
            })
            .collect(),
    }
}

/// The users' rating of a plugin; `{average: 0, count: 0}` when nobody
/// rated it. Always present, because the website reads it unconditionally;
/// readers treat a zero count as unrated.
fn rating(plugin: &PluginRow) -> Option<Rating> {
    let count = u64::try_from(plugin.rating_count).unwrap_or(0);
    if count == 0 {
        return Some(Rating {
            average: 0.0,
            count: 0,
        });
    }
    let average = plugin.rating_sum as f64 / count as f64;
    Some(Rating {
        // Two decimals are plenty for stars and keep the index stable.
        average: (average * 100.0).round() / 100.0,
        count,
    })
}

/// A version as the index lists it.
pub fn index_version(row: &VersionRow, public_url: &str, installs: u64) -> IndexVersion {
    IndexVersion {
        version: row.version.clone(),
        api: row.api.clone(),
        url: row.asset_url.clone(),
        download_url: Some(download_url(public_url, &row.plugin_id, &row.version)),
        sha256: row.sha256.clone(),
        size: u64::try_from(row.size).unwrap_or(0),
        installs,
        published: Some(row.published_at.clone()),
        prerelease: row.prerelease,
        capabilities: serde_json::from_str(&row.capabilities_json).unwrap_or_default(),
        grammars: serde_json::from_str(&row.grammars_json).unwrap_or_default(),
        // Nothing is published without a build-provenance attestation.
        attested: true,
        provenance: row
            .provenance_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok()),
    }
}

/// The counted download URL of a version.
pub fn download_url(public_url: &str, plugin_id: &str, version: &str) -> String {
    // Ids are `[a-z0-9._-]`; a version may carry `+build`.
    let version: String = url::form_urlencoded::byte_serialize(version.as_bytes()).collect();
    format!("{public_url}/v1/download/{plugin_id}/{version}")
}
