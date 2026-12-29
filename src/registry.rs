//! Syncing with the registry, the `InteliCraft/plugins` repository.
//!
//! The registry holds one `plugins/<id>.toml` per plugin (`id`, `repo`,
//! `tags`) and `owners.toml`, the verified publishers. A sync reads both
//! through GitHub's contents API and updates the `plugins` table.
//!
//! The first time an entry is seen, the numeric id of its repository is
//! pinned. From then on only that repository may publish the plugin: a
//! rename or transfer keeps the id and is followed, while a repository
//! deleted and created again under the same name has a new id and is
//! refused.

use std::collections::BTreeSet;

use anyhow::Context as _;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::{
    db::{self, RegistryPlugin},
    github::{GitHub, GitHubError},
};

/// The registry directory holding the entries.
const ENTRIES_DIRECTORY: &str = "plugins";
/// The registry file naming the verified owners.
const OWNERS_FILE: &str = "owners.toml";
const ENTRY_EXTENSION: &str = ".toml";
const MAX_ID_LENGTH: usize = 64;
const MAX_TAGS: usize = 8;
const MAX_TAG_LENGTH: usize = 32;

/// A registry entry, `plugins/<id>.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The plugin id; also the file's name.
    pub id: String,
    /// The GitHub repository whose releases carry the plugin.
    pub repo: String,
    /// Short lowercase words to find it by.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Entry {
    /// Parses and validates the entry in the file `<stem>.toml`.
    pub fn parse(text: &str, stem: &str) -> Result<Self, String> {
        let entry: Self = toml::from_str(text).map_err(|error| format!("{stem}: {error}"))?;
        if !is_valid_id(&entry.id) {
            return Err(format!(
                "{stem}: `id` must be 1 to {MAX_ID_LENGTH} of a-z, 0-9, `.`, `_`, `-`, starting \
                 with a letter or digit"
            ));
        }
        if entry.id != stem {
            return Err(format!("{stem}: the file must be named {}.toml", entry.id));
        }
        if !is_valid_repo(&entry.repo) {
            return Err(format!("{stem}: `repo` must be `owner/name`"));
        }
        if entry.tags.len() > MAX_TAGS {
            return Err(format!("{stem}: at most {MAX_TAGS} tags"));
        }
        if !entry.tags.iter().all(|tag| is_valid_tag(tag)) {
            return Err(format!("{stem}: `tags` must be short lowercase words"));
        }
        Ok(entry)
    }
}

/// `^[a-z0-9][a-z0-9._-]{0,63}$`
pub fn is_valid_id(id: &str) -> bool {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
    (1..=MAX_ID_LENGTH).contains(&id.len())
        && id.chars().all(allowed)
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !id.contains("..")
}

/// `^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$`
fn is_valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && name != "."
        && name != ".."
}

/// `^[a-z0-9-]{1,32}$`
fn is_valid_tag(tag: &str) -> bool {
    (1..=MAX_TAG_LENGTH).contains(&tag.len())
        && tag
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[derive(Deserialize)]
struct Owners {
    #[serde(default)]
    owners: Vec<String>,
}

/// The verified owners `owners.toml` names.
pub fn parse_owners(text: &str) -> Result<Vec<String>, String> {
    toml::from_str::<Owners>(text)
        .map(|owners| owners.owners)
        .map_err(|error| format!("{OWNERS_FILE}: {error}"))
}

/// What a sync did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Plugins seen for the first time; their repository ids are now pinned.
    pub added: Vec<String>,
    /// Known plugins refreshed from the registry and GitHub.
    pub updated: Vec<String>,
    /// Entries refused, each with the reason.
    pub refused: Vec<(String, String)>,
    /// Entries skipped because they or GitHub could not be read this time.
    pub skipped: Vec<(String, String)>,
    /// Plugins the registry no longer lists.
    pub unlisted: Vec<String>,
}

/// Reads the registry at `git_ref` (the default branch when `None`) and
/// updates the plugins. Nothing changes when the registry itself cannot be
/// read.
pub async fn sync(
    db: &SqlitePool,
    github: &GitHub,
    git_ref: Option<&str>,
) -> anyhow::Result<SyncReport> {
    let registry = github.registry_repo();
    let listing = github
        .directory(registry, ENTRIES_DIRECTORY, git_ref)
        .await
        .context("cannot list the registry's entries")?;
    let owners = match github.file(registry, OWNERS_FILE, git_ref).await {
        Ok(text) => parse_owners(&text).map_err(anyhow::Error::msg)?,
        Err(GitHubError::NotFound(_)) => Vec::new(),
        Err(error) => return Err(error).context("cannot read the registry's owners.toml"),
    };

    let mut report = SyncReport::default();
    // Every entry file, readable or not: a plugin is unlisted only when its
    // file is gone.
    let mut present = BTreeSet::new();
    for file in &listing {
        let Some(stem) = file.name.strip_suffix(ENTRY_EXTENSION) else {
            continue;
        };
        if file.kind != "file" {
            continue;
        }
        present.insert(stem.to_owned());
        let entry = match github.file(registry, &file.path, git_ref).await {
            Ok(text) => Entry::parse(&text, stem),
            Err(error) => Err(error.to_string()),
        };
        match entry {
            Ok(entry) => sync_entry(db, github, &entry, &mut report).await?,
            Err(reason) => {
                tracing::warn!(entry = stem, %reason, "skipping a registry entry");
                report.skipped.push((stem.to_owned(), reason));
            }
        }
    }

    for plugin in db::plugins(db).await? {
        if plugin.listed && !present.contains(&plugin.id) {
            db::set_listed(db, &plugin.id, false).await?;
            report.unlisted.push(plugin.id);
        }
    }
    db::replace_registry_owners(db, &owners).await?;
    db::refresh_verified(db).await?;
    tracing::info!(
        added = report.added.len(),
        updated = report.updated.len(),
        refused = report.refused.len(),
        skipped = report.skipped.len(),
        unlisted = report.unlisted.len(),
        "registry synced"
    );
    Ok(report)
}

async fn sync_entry(
    db: &SqlitePool,
    github: &GitHub,
    entry: &Entry,
    report: &mut SyncReport,
) -> anyhow::Result<()> {
    let known = db::plugin(db, &entry.id).await?;
    let repository = match github.repository(&entry.repo).await {
        Ok(repository) => repository,
        Err(GitHubError::NotFound(_)) => {
            let reason = format!("the repository {} does not exist", entry.repo);
            if known.is_some() {
                db::set_sync_error(db, &entry.id, &reason).await?;
            }
            tracing::warn!(plugin = entry.id, %reason, "refusing a registry entry");
            report.refused.push((entry.id.clone(), reason));
            return Ok(());
        }
        Err(error) => {
            // GitHub is having a moment; the plugin stays as it is.
            report.skipped.push((entry.id.clone(), error.to_string()));
            return Ok(());
        }
    };
    let tags = serde_json::to_string(&entry.tags)?;
    let plugin = RegistryPlugin {
        id: &entry.id,
        // GitHub answers a renamed repository under its old name with the
        // new one; the id tells it is the same repository.
        repo: &repository.full_name,
        repository_id: repository.id,
        tags: &tags,
        stars: repository.stargazers_count,
        homepage: repository
            .homepage
            .as_deref()
            .filter(|homepage| !homepage.is_empty())
            .or(repository.html_url.as_deref()),
        description: repository.description.as_deref(),
    };
    match known {
        None => {
            db::insert_plugin(db, &plugin).await?;
            tracing::info!(
                plugin = entry.id,
                repo = repository.full_name,
                repository_id = repository.id,
                "registered a plugin and pinned its repository"
            );
            report.added.push(entry.id.clone());
        }
        Some(known) if known.repository_id == repository.id => {
            db::update_plugin(db, &plugin).await?;
            report.updated.push(entry.id.clone());
        }
        Some(known) => {
            let reason = format!(
                "{} is not the repository this plugin was registered with (GitHub id {} now, \
                 {} then); a repository created again under an old name cannot take a plugin \
                 over",
                entry.repo, repository.id, known.repository_id
            );
            db::set_sync_error(db, &entry.id, &reason).await?;
            tracing::warn!(plugin = entry.id, %reason, "refusing a registry entry");
            report.refused.push((entry.id.clone(), reason));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_entry_parses() {
        let entry = Entry::parse(
            "id = \"hello-toolwindow\"\nrepo = \"InteliCraft/hello-toolwindow\"\n\
             tags = [\"sample\", \"tool-window\"]\n",
            "hello-toolwindow",
        )
        .unwrap();
        assert_eq!(entry.repo, "InteliCraft/hello-toolwindow");
        assert_eq!(entry.tags, ["sample", "tool-window"]);
    }

    #[test]
    fn invalid_entries_are_refused() {
        let parse = |text: &str| Entry::parse(text, "a").unwrap_err();
        assert!(parse("id = \"b\"\nrepo = \"o/r\"").contains("must be named"));
        assert!(parse("id = \"a\"\nrepo = \"nope\"").contains("owner/name"));
        assert!(parse("id = \"a\"\nrepo = \"o/r/x\"").contains("owner/name"));
        assert!(parse("id = \"a\"\nrepo = \"o/r\"\nextra = 1").contains("unknown field"));
        assert!(parse("id = \"a\"\nrepo = \"o/r\"\ntags = [\"Not Lower\"]").contains("tags"));
        assert!(
            parse("id = \"a\"\nrepo = \"o/r\"\ntags = [\"a\",\"b\",\"c\",\"d\",\"e\",\"f\",\"g\",\"h\",\"i\"]")
                .contains("at most")
        );
        assert!(Entry::parse("id = \"A\"\nrepo = \"o/r\"", "A").is_err());
    }

    #[test]
    fn owners_parse() {
        assert_eq!(
            parse_owners("# comment\nowners = [\"InteliCraft\"]").unwrap(),
            ["InteliCraft"]
        );
        assert_eq!(parse_owners("").unwrap(), Vec::<String>::new());
        assert!(parse_owners("owners = 1").is_err());
    }
}
