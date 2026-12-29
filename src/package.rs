//! Reading and checking a release asset: a zip holding `plugin.toml`, the
//! component it names, the files and grammars it declares, and optionally
//! `README.md` and `icon.svg`.
//!
//! This is the check the registry's `scripts/registry.py` ran when it built
//! the index (`read_package`, `check_manifest`), with the manifest rules
//! themselves coming from `plugin_manifest`.

use std::{
    collections::BTreeSet,
    io::{Cursor, Read as _},
    path::Path,
};

use plugin_manifest::{
    MANIFEST_FILE_NAME, PluginManifest, RequestedCapabilities,
    index::{Grammar, IndexCapabilities, IndexDownloadRule, IndexFsRequest, IndexProcessRule},
};
use serde::Deserialize;
use zip::ZipArchive;

/// The most entries a package may hold.
const MAX_ENTRIES: usize = 4096;
/// The largest `plugin.toml` or `grammars/<name>.toml` read.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// How much of `README.md` goes into the index.
const MAX_README_BYTES: u64 = 256 * 1024;
/// The largest `icon.svg` that goes into the index.
const MAX_ICON_BYTES: u64 = 64 * 1024;
const README_FILE_NAME: &str = "README.md";
const ICON_FILE_NAME: &str = "icon.svg";

/// Why a release asset cannot be published; the text is for the plugin's
/// author.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PackageError(pub String);

fn error(message: impl Into<String>) -> PackageError {
    PackageError(message.into())
}

/// A checked release asset.
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    /// The validated manifest.
    pub manifest: PluginManifest,
    /// `plugin.toml` as packed.
    pub manifest_toml: String,
    /// The plugin API it targets, `"0.3"`.
    pub api: String,
    /// The capabilities it asks for, as the index lists them.
    pub capabilities: IndexCapabilities,
    /// The grammars built into it.
    pub grammars: Vec<Grammar>,
    /// `README.md`, when packed.
    pub readme: Option<String>,
    /// `icon.svg`, when packed and small enough.
    pub icon: Option<String>,
}

/// The version a release tag names: `v1.2.3`, `1.2.3` and `<prefix>-v1.2.3`
/// (also `<prefix>/v1.2.3`) name 1.2.3.
pub fn release_version(tag: &str) -> Option<&str> {
    // A pre-release (`v1.0.0-rc.1`) has dashes of its own: take the
    // longest suffix, starting at the tag or after a `-` or `/`, that is a
    // version.
    std::iter::once(0)
        .chain(tag.match_indices(['-', '/']).map(|(at, _)| at + 1))
        .map(|at| &tag[at..])
        .map(|suffix| suffix.strip_prefix('v').unwrap_or(suffix))
        .find(|version| is_plain_version(version))
}

/// `MAJOR.MINOR.PATCH` with an optional pre-release or build part.
fn is_plain_version(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit()) && semver::Version::parse(text).is_ok()
}

/// The asset name a release of `id` must use.
pub fn asset_name(id: &str, version: &str) -> String {
    format!("{id}-{version}.zip")
}

/// Opens a release asset and validates it as version `version` of the
/// plugin `id`.
pub fn read_package(data: &[u8], id: &str, version: &str) -> Result<Package, PackageError> {
    let mut archive = ZipArchive::new(Cursor::new(data))
        .map_err(|cause| error(format!("the asset is not a zip archive: {cause}")))?;
    if archive.len() > MAX_ENTRIES {
        return Err(error(format!(
            "the archive has more than {MAX_ENTRIES} entries"
        )));
    }
    let mut names = BTreeSet::new();
    for name in archive.file_names() {
        let name = name.map_err(|cause| error(format!("unreadable archive entry: {cause}")))?;
        if name.starts_with('/') || name.contains('\\') || name.split('/').any(|part| part == "..")
        {
            return Err(error(format!("unsafe path in the archive: {name}")));
        }
        names.insert(name.into_owned());
    }
    if !names.contains(MANIFEST_FILE_NAME) {
        return Err(error("the archive has no plugin.toml at its root"));
    }

    let manifest_toml = read_text(&mut archive, MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES)?;
    let manifest = PluginManifest::parse(&manifest_toml)
        .map_err(|cause| error(format!("plugin.toml: {cause}")))?;
    if manifest.id() != id {
        return Err(error(format!(
            "manifest id `{}` is not `{id}`",
            manifest.id()
        )));
    }
    if manifest.version().to_string() != version {
        return Err(error(format!(
            "manifest version `{}` is not the release's `{version}`",
            manifest.version()
        )));
    }
    check_declared_files(&manifest, &names)?;
    let grammars = read_grammars(&manifest, &mut archive, &names)?;

    let readme = if names.contains(README_FILE_NAME) {
        let bytes = read_bytes(&mut archive, README_FILE_NAME, MAX_README_BYTES)?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        None
    };
    let icon = if names.contains(ICON_FILE_NAME) {
        // One byte more than the cap tells a too-large icon from a full one.
        let bytes = read_bytes(&mut archive, ICON_FILE_NAME, MAX_ICON_BYTES + 1)?;
        (bytes.len() as u64 <= MAX_ICON_BYTES).then(|| String::from_utf8_lossy(&bytes).into_owned())
    } else {
        None
    };

    let api = manifest.api();
    let api = if api.patch == 0 {
        format!("{}.{}", api.major, api.minor)
    } else {
        api.to_string()
    };
    Ok(Package {
        capabilities: index_capabilities(manifest.capabilities()),
        api,
        manifest,
        manifest_toml,
        grammars,
        readme,
        icon,
    })
}

/// The capabilities of a manifest, as the index lists them. `process` stays
/// a boolean for readers from before the rules; `process_rules` and
/// `download` carry the rules themselves.
pub fn index_capabilities(capabilities: &RequestedCapabilities) -> IndexCapabilities {
    let process_rules: Vec<IndexProcessRule> = capabilities
        .process_rules()
        .iter()
        .map(|rule| IndexProcessRule {
            command: rule.command().to_owned(),
            args: rule.args().to_vec(),
        })
        .collect();
    IndexCapabilities {
        editor: capabilities.editor(),
        process: capabilities.wants_process(),
        process_rules: (!process_rules.is_empty()).then_some(process_rules),
        download: capabilities
            .download_rules()
            .iter()
            .map(|rule| IndexDownloadRule {
                host: rule.host().to_owned(),
                path: rule.path().to_owned(),
            })
            .collect(),
        fs: capabilities
            .fs()
            .iter()
            .map(|request| IndexFsRequest {
                root: request.root(),
                access: request.access(),
            })
            .collect(),
    }
}

/// A manifest path as the archive names it.
fn archive_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Checks that the archive holds what the manifest says it does: the
/// component, one `grammars/<name>.wasm` per grammar, the files of themes,
/// colour schemes and keymaps, and the query directories of languages.
fn check_declared_files(
    manifest: &PluginManifest,
    names: &BTreeSet<String>,
) -> Result<(), PackageError> {
    if let Some(component) = manifest.component() {
        let component = archive_path(component);
        if !names.contains(&component) {
            return Err(error(format!(
                "the component {component} is not in the archive"
            )));
        }
    }
    let contributions = manifest.contributions();
    let files = contributions
        .grammars()
        .iter()
        .map(|grammar| archive_path(&grammar.wasm_path()))
        .chain(
            contributions
                .themes()
                .iter()
                .chain(contributions.color_schemes())
                .chain(contributions.keymaps())
                .map(|path| archive_path(path)),
        );
    for file in files {
        if !names.contains(&file) {
            return Err(error(format!(
                "the declared file {file} is not in the archive"
            )));
        }
    }
    for language in contributions.languages() {
        let Some(queries) = language.queries() else {
            continue;
        };
        let directory = format!("{}/", archive_path(queries));
        let has_file = names
            .iter()
            .any(|name| name.starts_with(&directory) && !name.ends_with('/'));
        if !has_file {
            return Err(error(format!(
                "the declared directory {} is not in the archive",
                directory.trim_end_matches('/')
            )));
        }
    }
    Ok(())
}

/// `grammars/<name>.toml`, which the publish action records next to a built
/// grammar.
#[derive(Deserialize)]
struct BuiltGrammar {
    repository: Option<String>,
    rev: Option<String>,
    #[serde(alias = "licence")]
    license: Option<String>,
}

/// The grammars built into a package: what the manifest declares, with the
/// licence recorded in `grammars/<name>.toml` (`None` when the package was
/// packed without it).
fn read_grammars(
    manifest: &PluginManifest,
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    names: &BTreeSet<String>,
) -> Result<Vec<Grammar>, PackageError> {
    let mut grammars = Vec::new();
    for source in manifest.contributions().grammars() {
        let record = format!("grammars/{}.toml", source.name());
        let mut license = None;
        if names.contains(&record) {
            let text = read_text(archive, &record, MAX_MANIFEST_BYTES)?;
            let built: BuiltGrammar =
                toml::from_str(&text).map_err(|cause| error(format!("{record}: {cause}")))?;
            let same_source = built.repository.as_deref() == Some(source.repository())
                && built
                    .rev
                    .as_deref()
                    .is_some_and(|rev| rev.eq_ignore_ascii_case(source.rev()));
            if !same_source {
                return Err(error(format!(
                    "{record} was built from another source than plugin.toml declares"
                )));
            }
            license = built.license;
        }
        grammars.push(Grammar {
            name: source.name().to_owned(),
            repository: source.repository().to_owned(),
            rev: source.rev().to_ascii_lowercase(),
            path: source.path().map(archive_path),
            license,
        });
    }
    grammars.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(grammars)
}

/// At most `limit` bytes of an entry.
fn read_bytes(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, PackageError> {
    let entry = archive
        .by_name(name)
        .map_err(|cause| error(format!("{name}: {cause}")))?;
    let mut bytes = Vec::new();
    entry
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|cause| error(format!("{name}: {cause}")))?;
    Ok(bytes)
}

/// An entry as UTF-8 text; an error when it is longer than `limit`.
fn read_text(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    limit: u64,
) -> Result<String, PackageError> {
    let bytes = read_bytes(archive, name, limit + 1)?;
    if bytes.len() as u64 > limit {
        return Err(error(format!("{name} is larger than {limit} bytes")));
    }
    String::from_utf8(bytes).map_err(|_| error(format!("{name} is not UTF-8")))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use plugin_manifest::manifest::{EditorAccess, FsAccess, FsRootKind};
    use zip::write::SimpleFileOptions;

    use super::*;

    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    const MANIFEST: &str = r#"
id = "hello"
name = "Hello"
version = "1.2.3"
description = "Says hello."
api = "0.3"
component = "hello.wasm"

[capabilities]
editor = "read"
fs = [{ root = "data", access = "read-write" }]

[[capabilities.process]]
command = "uname"
args = ["-sm"]

[[capabilities.download]]
host = "github.com"
path = "/o/**"
"#;

    #[test]
    fn tags_name_versions() {
        assert_eq!(release_version("v1.2.3"), Some("1.2.3"));
        assert_eq!(release_version("1.2.3"), Some("1.2.3"));
        assert_eq!(release_version("hello-v1.2.3"), Some("1.2.3"));
        assert_eq!(release_version("plugins/hello-1.2.3"), Some("1.2.3"));
        assert_eq!(release_version("v1.0.0-rc.1"), Some("1.0.0-rc.1"));
        assert_eq!(release_version("hello-v1.0.0-rc.1"), Some("1.0.0-rc.1"));
        assert_eq!(release_version("v1.2"), None);
        assert_eq!(release_version("latest"), None);
        assert_eq!(release_version("version1.2.3"), None);
    }

    #[test]
    fn a_complete_package_is_read() {
        let data = zip(&[
            ("plugin.toml", MANIFEST.as_bytes()),
            ("hello.wasm", b"\0asm"),
            ("README.md", b"# Hello"),
            ("icon.svg", b"<svg/>"),
        ]);
        let package = read_package(&data, "hello", "1.2.3").unwrap();
        assert_eq!(package.api, "0.3");
        assert_eq!(package.manifest.name(), "Hello");
        assert_eq!(package.readme.as_deref(), Some("# Hello"));
        assert_eq!(package.icon.as_deref(), Some("<svg/>"));
        assert_eq!(package.capabilities.editor, EditorAccess::Read);
        assert!(package.capabilities.process);
        assert_eq!(
            package.capabilities.process_rules,
            Some(vec![IndexProcessRule {
                command: "uname".into(),
                args: vec!["-sm".into()],
            }])
        );
        assert_eq!(package.capabilities.download[0].host, "github.com");
        assert_eq!(
            package.capabilities.fs,
            vec![IndexFsRequest {
                root: FsRootKind::Data,
                access: FsAccess::ReadWrite,
            }]
        );
    }

    #[test]
    fn the_manifest_must_match_the_entry_and_the_release() {
        let data = zip(&[("plugin.toml", MANIFEST.as_bytes()), ("hello.wasm", b"")]);
        let other_id = read_package(&data, "other", "1.2.3").unwrap_err();
        assert!(other_id.0.contains("manifest id"), "{other_id}");
        let other_version = read_package(&data, "hello", "1.2.4").unwrap_err();
        assert!(
            other_version.0.contains("manifest version"),
            "{other_version}"
        );
    }

    #[test]
    fn broken_packages_are_refused() {
        let not_zip = read_package(b"hello", "hello", "1.2.3").unwrap_err();
        assert!(not_zip.0.contains("not a zip"), "{not_zip}");

        let no_manifest = read_package(&zip(&[("hello.wasm", b"")]), "hello", "1.2.3").unwrap_err();
        assert!(no_manifest.0.contains("no plugin.toml"), "{no_manifest}");

        let no_component = read_package(
            &zip(&[("plugin.toml", MANIFEST.as_bytes())]),
            "hello",
            "1.2.3",
        )
        .unwrap_err();
        assert!(no_component.0.contains("component"), "{no_component}");

        let future_api = MANIFEST.replace(r#"api = "0.3""#, r#"api = "9.0""#);
        let future_api = read_package(
            &zip(&[("plugin.toml", future_api.as_bytes()), ("hello.wasm", b"")]),
            "hello",
            "1.2.3",
        )
        .unwrap_err();
        assert!(future_api.0.contains("API"), "{future_api}");

        let network = MANIFEST.replace(r#"editor = "read""#, "network = true");
        let network = read_package(
            &zip(&[("plugin.toml", network.as_bytes()), ("hello.wasm", b"")]),
            "hello",
            "1.2.3",
        )
        .unwrap_err();
        assert!(network.0.contains("network"), "{network}");

        let escaping = read_package(
            &zip(&[
                ("plugin.toml", MANIFEST.as_bytes()),
                ("hello.wasm", b""),
                ("../evil", b""),
            ]),
            "hello",
            "1.2.3",
        )
        .unwrap_err();
        assert!(escaping.0.contains("unsafe path"), "{escaping}");
    }
}
