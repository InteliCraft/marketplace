//! Publishing a release: the checks between "CI says tag `v1.2.3` is out"
//! and a new version in the index.
//!
//! 1. Fetch the release by tag through the GitHub API and download its
//!    asset, from GitHub's release hosts only and up to a size cap.
//! 2. Hash it. A version that exists with the same SHA-256 is done; with
//!    another, refused: releases are immutable.
//! 3. Check the package and its manifest ([`crate::package`]).
//! 4. Require a GitHub build-provenance attestation of that SHA-256 made by
//!    a workflow of the same repository.
//!
//! `POST /v1/publish` gets here after checking the CI token;
//! `admin import-release` gets here without one.

use plugin_manifest::index::Provenance;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::{
    db::{self, PluginRow, VersionRow},
    error::ApiError,
    github::{GitHub, GitHubError},
    oidc::Claims,
    package::{self, asset_name, release_version},
    registry,
    util::{now_rfc3339, parse_rfc3339, rfc3339, sha256_hex},
};

/// The in-toto predicate type of a SLSA v1 build provenance.
const SLSA_PROVENANCE_V1: &str = "https://slsa.dev/provenance/v1";
const REF_TAG_PREFIX: &str = "refs/tags/";

/// The body of `POST /v1/publish`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PublishRequest {
    /// The release tag, `v0.2.2`.
    pub tag: String,
    /// The asset's file name, `<id>-<version>.zip`.
    pub asset: String,
}

/// How a publish ended well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Published {
    /// A new version was stored: 201.
    Created(VersionRow),
    /// This exact asset was already published: 200.
    Existing(VersionRow),
}

impl Published {
    /// The version, new or not.
    pub fn version(&self) -> &VersionRow {
        match self {
            Self::Created(version) | Self::Existing(version) => version,
        }
    }
}

impl From<GitHubError> for ApiError {
    fn from(error: GitHubError) -> Self {
        Self::github_failed(error.to_string())
    }
}

/// Publishes the release `request` names for the repository the verified
/// CI token `claims` speaks for.
pub async fn publish(
    db: &SqlitePool,
    github: &GitHub,
    claims: &Claims,
    request: &PublishRequest,
) -> Result<Published, ApiError> {
    let candidates = registered_plugins(db, claims).await?;
    if claims.git_ref.strip_prefix(REF_TAG_PREFIX) != Some(request.tag.as_str()) {
        return Err(ApiError::forbidden(
            "wrong_ref",
            format!(
                "the token is for {}, not for the tag {}",
                claims.git_ref, request.tag
            ),
        ));
    }
    let version = release_version(&request.tag).ok_or_else(|| {
        ApiError::bad_request(format!(
            "the tag {} names no version; use a tag such as v1.2.3",
            request.tag
        ))
    })?;
    // A repository may hold several plugins; the asset's name tells which.
    // An asset named for a plugin that is not registered (yet) is refused
    // as for a repository without plugins, so CI can say to register it.
    let Some(plugin) = candidates
        .iter()
        .find(|plugin| asset_name(&plugin.id, version) == request.asset)
    else {
        let named = request
            .asset
            .strip_suffix(&format!("-{version}.zip"))
            .filter(|id| registry::is_valid_id(id));
        return Err(match named {
            Some(id) => ApiError::forbidden(
                "not_registered",
                format!("{id} is not a registered plugin of {}", claims.repository),
            ),
            None => ApiError::bad_request(format!(
                "the asset must be named <id>-{version}.zip, such as {}",
                asset_name(&candidates[0].id, version)
            )),
        });
    };
    if plugin.repo != claims.repository {
        // Same repository id, new name: the repository was renamed.
        db::set_repo(db, &plugin.id, &claims.repository).await?;
    }
    let provenance = Provenance {
        repo: claims.repository.clone(),
        workflow: claims.workflow().to_owned(),
        commit: claims.sha.clone(),
        run_url: claims.run_url(),
    };
    publish_release(
        db,
        github,
        &plugin.id,
        &claims.repository,
        &request.tag,
        Some(provenance),
    )
    .await
}

/// The registered plugins of the token's repository; 403 when there are
/// none.
pub async fn registered_plugins(
    db: &SqlitePool,
    claims: &Claims,
) -> Result<Vec<PluginRow>, ApiError> {
    let not_registered = || {
        ApiError::forbidden(
            "not_registered",
            format!(
                "{} is not the repository of a registered plugin",
                claims.repository
            ),
        )
    };
    let repository_id = claims.repository_id().ok_or_else(not_registered)?;
    let plugins: Vec<PluginRow> = db::plugins_of_repository(db, repository_id)
        .await?
        .into_iter()
        .filter(|plugin| plugin.sync_error.is_none())
        .collect();
    if plugins.is_empty() {
        return Err(not_registered());
    }
    Ok(plugins)
}

/// Runs the publish checks for the release `tag` of `repo` as a version of
/// the plugin `plugin_id`, and stores it. `provenance` is what the CI token
/// said about the run; an imported release has none.
pub async fn publish_release(
    db: &SqlitePool,
    github: &GitHub,
    plugin_id: &str,
    repo: &str,
    tag: &str,
    provenance: Option<Provenance>,
) -> Result<Published, ApiError> {
    let version = release_version(tag)
        .ok_or_else(|| ApiError::bad_request(format!("the tag {tag} names no version")))?;
    let asset_name = asset_name(plugin_id, version);

    let release = match github.release_by_tag(repo, tag).await {
        Ok(release) => release,
        Err(GitHubError::NotFound(_)) => {
            return Err(ApiError::bad_request(format!(
                "{repo} has no release for the tag {tag}"
            )));
        }
        Err(error) => return Err(error.into()),
    };
    if release.draft {
        return Err(ApiError::bad_request(format!(
            "the release {tag} is still a draft"
        )));
    }
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == asset_name)
        .ok_or_else(|| {
            ApiError::bad_request(format!("the release {tag} has no asset {asset_name}"))
        })?;
    let data = match github.download_asset(&asset.browser_download_url).await {
        Ok(data) => data,
        Err(error @ GitHubError::TooLarge(_)) => {
            return Err(ApiError::bad_request(error.to_string()));
        }
        Err(error) => return Err(error.into()),
    };
    let sha256 = sha256_hex(&data);

    if let Some(existing) = db::version(db, plugin_id, version).await? {
        return same_or_conflict(existing, &sha256);
    }

    let package = package::read_package(&data, plugin_id, version)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;

    let statements = github.attestation_statements(repo, &sha256).await?;
    if !statements
        .iter()
        .any(|statement| attests(statement, &sha256, repo))
    {
        return Err(ApiError::not_attested(format!(
            "GitHub has no build-provenance attestation of {asset_name} (sha256 {sha256}) made \
             by a workflow of {repo}"
        )));
    }

    let row = VersionRow {
        plugin_id: plugin_id.to_owned(),
        version: version.to_owned(),
        tag: tag.to_owned(),
        asset_name,
        asset_url: asset.browser_download_url.clone(),
        sha256: sha256.clone(),
        size: i64::try_from(data.len()).unwrap_or(i64::MAX),
        api: package.api,
        name: package.manifest.name().to_owned(),
        description: package.manifest.description().to_owned(),
        capabilities_json: to_json(&package.capabilities)?,
        grammars_json: to_json(&package.grammars)?,
        manifest_toml: package.manifest_toml,
        readme: package.readme,
        icon: package.icon,
        prerelease: release.prerelease || !package.manifest.version().pre.is_empty(),
        provenance_json: provenance.as_ref().map(to_json).transpose()?,
        yanked: false,
        published_at: release
            .published_at
            .as_deref()
            .and_then(parse_rfc3339)
            .map(rfc3339)
            .unwrap_or_else(now_rfc3339),
    };
    if db::insert_version(db, &row).await? {
        tracing::info!(plugin = plugin_id, version, repo, "published a version");
        return Ok(Published::Created(row));
    }
    // Another request published the same version in the meantime.
    match db::version(db, plugin_id, version).await? {
        Some(existing) => same_or_conflict(existing, &sha256),
        None => Err(ApiError::internal("a version vanished while publishing")),
    }
}

fn same_or_conflict(existing: VersionRow, sha256: &str) -> Result<Published, ApiError> {
    if existing.sha256 == sha256 {
        Ok(Published::Existing(existing))
    } else {
        Err(ApiError::conflict(format!(
            "{} {} is already published with other content (sha256 {}); releases are \
             immutable, so publish a new version",
            existing.plugin_id, existing.version, existing.sha256
        )))
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String, ApiError> {
    serde_json::to_string(value).map_err(ApiError::internal)
}

/// Whether an in-toto statement is a SLSA build provenance of an artifact
/// with this SHA-256, built by a workflow of `repo`.
pub fn attests(statement: &serde_json::Value, sha256: &str, repo: &str) -> bool {
    let has_subject = statement
        .get("subject")
        .and_then(|subject| subject.as_array())
        .is_some_and(|subjects| {
            subjects.iter().any(|subject| {
                subject
                    .pointer("/digest/sha256")
                    .and_then(|digest| digest.as_str())
                    .is_some_and(|digest| digest.eq_ignore_ascii_case(sha256))
            })
        });
    let is_provenance = statement
        .get("predicateType")
        .and_then(|kind| kind.as_str())
        == Some(SLSA_PROVENANCE_V1);
    let built_in_repo = statement
        .pointer("/predicate/buildDefinition/externalParameters/workflow/repository")
        .and_then(|repository| repository.as_str())
        .is_some_and(|repository| {
            repository.eq_ignore_ascii_case(&format!("https://github.com/{repo}"))
        });
    has_subject && is_provenance && built_in_repo
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn statement(sha256: &str, repository: &str) -> serde_json::Value {
        json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [{"name": "a-1.0.0.zip", "digest": {"sha256": sha256}}],
            "predicateType": "https://slsa.dev/provenance/v1",
            "predicate": {"buildDefinition": {"externalParameters": {"workflow": {
                "ref": "refs/tags/v1.0.0",
                "repository": repository,
                "path": ".github/workflows/release.yml",
            }}}},
        })
    }

    #[test]
    fn a_provenance_of_the_digest_from_the_repository_attests() {
        assert!(attests(
            &statement("ab12", "https://github.com/o/a"),
            "ab12",
            "o/a"
        ));
        assert!(attests(
            &statement("AB12", "https://github.com/O/A"),
            "ab12",
            "o/a"
        ));
    }

    #[test]
    fn another_digest_repository_or_predicate_does_not() {
        assert!(!attests(
            &statement("ffff", "https://github.com/o/a"),
            "ab12",
            "o/a"
        ));
        assert!(!attests(
            &statement("ab12", "https://github.com/o/other"),
            "ab12",
            "o/a"
        ));
        assert!(!attests(
            &statement("ab12", "https://github.com/o/a/evil"),
            "ab12",
            "o/a"
        ));
        let mut sbom = statement("ab12", "https://github.com/o/a");
        sbom["predicateType"] = json!("https://spdx.dev/Document/v2.3");
        assert!(!attests(&sbom, "ab12", "o/a"));
        assert!(!attests(&json!({}), "ab12", "o/a"));
    }
}
