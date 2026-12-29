//! The test harness: the server on a loopback port with a temporary
//! database, and wiremock standing in for GitHub (the API, release assets
//! and the OIDC issuer's JWKS) and for the website.

#![allow(dead_code)]

use std::{
    io::{Cursor, Write as _},
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use intelicraft_marketplace::{
    AppState, Config,
    config::{GitHubConfig, Limits, OidcConfig, Quota, Secret},
    db::{self, RegistryPlugin, VersionRow},
    routes,
    signing::IndexSigner,
    util::sha256_hex,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, jwk::Jwk};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

pub const WEBSITE_ORIGIN: &str = "https://intelicraft.dev";
pub const PUBLIC_URL: &str = "https://plugins.test";
pub const ISSUER: &str = "https://token.actions.githubusercontent.com";
pub const SESSION_SECRET: &str = "website-service-secret";
pub const WEBHOOK_SECRET: &str = "registry-webhook-secret";
pub const SESSION_COOKIE: &str = "__Secure-intelicraft_session";
pub const REGISTRY: &str = "InteliCraft/plugins";
pub const KEY_ID: &str = "test-key";
pub const SIGNING_SEED: [u8; 32] = [42; 32];

const OIDC_KEY: &[u8] = include_bytes!("../fixtures/oidc-test-key.pem");
const OTHER_OIDC_KEY: &[u8] = include_bytes!("../fixtures/oidc-other-key.pem");

/// A running server and its stand-in neighbours.
pub struct Harness {
    pub state: AppState,
    /// The server's base URL.
    pub url: String,
    pub github: MockServer,
    pub website: MockServer,
    /// A client that follows no redirects and keeps no cookies.
    pub http: reqwest::Client,
    pub directory: TempDir,
}

impl Harness {
    /// Starts a server with roomy rate limits.
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// Starts a server after `adjust` changed its settings.
    pub async fn start_with(adjust: impl FnOnce(&mut Config)) -> Self {
        let github = MockServer::start().await;
        let website = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let key_file = directory.path().join("index.key");
        IndexSigner::from_seed(&SIGNING_SEED)
            .write_new(&key_file)
            .unwrap();

        let roomy = Quota::new(10_000, Duration::from_millis(1));
        let mut download_origins = GitHubConfig::default_download_origins();
        download_origins.push(github.uri());
        let mut config = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            database: directory.path().join("marketplace.sqlite"),
            public_url: PUBLIC_URL.into(),
            website_origin: WEBSITE_ORIGIN.into(),
            website_api_url: website.uri(),
            website_session_secret: Secret::new(SESSION_SECRET),
            registry_webhook_secret: Secret::new(WEBHOOK_SECRET),
            signing_key_file: key_file,
            github: GitHubConfig {
                api_url: github.uri(),
                token: Some(Secret::new("github-api-token")),
                registry_repo: REGISTRY.into(),
                download_origins,
                max_asset_bytes: 1024 * 1024,
            },
            oidc: OidcConfig {
                issuer: ISSUER.into(),
                jwks_url: format!("{}/.well-known/jwks", github.uri()),
                audience: PUBLIC_URL.into(),
            },
            limits: Limits {
                public: roomy,
                account: roomy,
                publish: roomy,
                hooks: roomy,
                user_writes: roomy,
            },
        };
        adjust(&mut config);

        Mock::given(method("GET"))
            .and(path("/.well-known/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(jwks()))
            .mount(&github)
            .await;

        let state = AppState::new(config).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = routes::router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self {
            state,
            url: format!("http://{address}"),
            github,
            website,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            directory,
        }
    }

    pub fn at(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    /// The public key the index is signed with.
    pub fn public_key(&self) -> [u8; 32] {
        IndexSigner::from_seed(&SIGNING_SEED).public_key()
    }

    /// The index, parsed, after a rebuild.
    pub async fn index(&self) -> Value {
        self.state.index.rebuild(&self.state.db).await.unwrap();
        serde_json::from_slice(&self.state.index.snapshot().bytes).unwrap()
    }

    /// The index entry of a plugin, after a rebuild.
    pub async fn index_plugin(&self, id: &str) -> Option<Value> {
        self.index().await["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["id"] == id)
            .cloned()
    }

    /// Registers a plugin directly in the database.
    pub async fn seed_plugin(&self, id: &str, repo: &str, repository_id: i64) {
        db::insert_plugin(
            &self.state.db,
            &RegistryPlugin {
                id,
                repo,
                repository_id,
                tags: r#"["sample"]"#,
                stars: 3,
                homepage: None,
                description: Some("From the repository."),
            },
        )
        .await
        .unwrap();
    }

    /// Stores a published version directly in the database.
    pub async fn seed_version(&self, id: &str, version: &str) -> VersionRow {
        let row = VersionRow {
            plugin_id: id.into(),
            version: version.into(),
            tag: format!("v{version}"),
            asset_name: format!("{id}-{version}.zip"),
            asset_url: format!(
                "https://github.com/octo/{id}/releases/download/v{version}/{id}-{version}.zip"
            ),
            sha256: sha256_hex(format!("{id}-{version}").as_bytes()),
            size: 1234,
            api: "0.3".into(),
            name: format!("Plugin {id}"),
            description: "A plugin.".into(),
            capabilities_json: r#"{"editor":"read","process":false}"#.into(),
            grammars_json: "[]".into(),
            manifest_toml: String::new(),
            readme: Some("# Readme".into()),
            icon: None,
            prerelease: false,
            provenance_json: None,
            yanked: false,
            published_at: "2026-12-20T10:00:00Z".into(),
        };
        assert!(db::insert_version(&self.state.db, &row).await.unwrap());
        self.state.index.rebuild(&self.state.db).await.unwrap();
        row
    }

    /// Makes the website vouch for `cookie` as `profile`.
    pub async fn sign_in(&self, cookie: &str, profile: Value) {
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .and(wiremock::matchers::header(
                "cookie",
                format!("{SESSION_COOKIE}={cookie}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(profile))
            .mount(&self.website)
            .await;
    }

    /// A request to the account API as the website's page sends it: the
    /// website's origin, a JSON content type and the session cookie.
    pub fn website_request(
        &self,
        method: reqwest::Method,
        path: &str,
        cookie: &str,
    ) -> reqwest::RequestBuilder {
        self.http
            .request(method, self.at(path))
            .header("origin", WEBSITE_ORIGIN)
            .header("content-type", "application/json")
            .header("cookie", format!("{SESSION_COOKIE}={cookie}"))
    }
}

/// A profile as the website's `/api/session` answers, of an old account.
pub fn profile(id: &str, login: &str) -> Value {
    json!({
        "id": id,
        "login": login,
        "name": "The Octocat",
        "avatar_url": format!("https://avatars.githubusercontent.com/u/{id}"),
        "created_at": "2011-01-25T18:44:36Z",
    })
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The JWKS of the stand-in OIDC issuer.
pub fn jwks() -> Value {
    let key = EncodingKey::from_rsa_pem(OIDC_KEY).unwrap();
    let mut jwk = Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap();
    jwk.common.key_id = Some(KEY_ID.into());
    json!({ "keys": [jwk] })
}

/// The claims of a GitHub Actions token for the tag `tag` of `repository`.
pub fn claims(repository: &str, repository_id: i64, tag: &str) -> Value {
    json!({
        "iss": ISSUER,
        "aud": PUBLIC_URL,
        "exp": now() + 300,
        "iat": now(),
        "nbf": now() - 5,
        "sub": format!("repo:{repository}:ref:refs/tags/{tag}"),
        "repository": repository,
        "repository_id": repository_id.to_string(),
        "repository_owner": repository.split('/').next().unwrap(),
        "ref": format!("refs/tags/{tag}"),
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "job_workflow_ref": format!("{repository}/.github/workflows/release.yml@refs/tags/{tag}"),
        "workflow_ref": format!("{repository}/.github/workflows/release.yml@refs/tags/{tag}"),
        "run_id": "4242",
    })
}

/// Signs `claims` as the stand-in issuer.
pub fn token(claims: &Value) -> String {
    sign(claims, OIDC_KEY)
}

/// Signs `claims` with a key the issuer does not publish, under its key id.
pub fn forged_token(claims: &Value) -> String {
    sign(claims, OTHER_OIDC_KEY)
}

fn sign(claims: &Value, key: &[u8]) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(KEY_ID.into());
    jsonwebtoken::encode(&header, claims, &EncodingKey::from_rsa_pem(key).unwrap()).unwrap()
}

/// A `plugin.toml` of `id` at `version`.
pub fn manifest(id: &str, version: &str) -> String {
    format!(
        r#"id = "{id}"
name = "Hello"
version = "{version}"
description = "Says hello."
api = "0.3"
component = "plugin.wasm"

[capabilities]
editor = "read"
fs = [{{ root = "data", access = "read-write" }}]
"#
    )
}

/// A zip of `files`.
pub fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// A valid release asset of `id` at `version`; `salt` makes two builds of
/// the same version differ.
pub fn plugin_zip(id: &str, version: &str, salt: &str) -> Vec<u8> {
    zip(&[
        ("plugin.toml", manifest(id, version).as_bytes()),
        ("plugin.wasm", salt.as_bytes()),
        ("README.md", b"# Hello\n"),
    ])
}

/// Mounts `GET /repos/{repo}` on the stand-in GitHub.
pub async fn mock_repository(github: &MockServer, name: &str, id: i64, full_name: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/{name}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": id,
            "full_name": full_name,
            "stargazers_count": 7,
            "description": "A repository.",
            "homepage": "",
            "html_url": format!("https://github.com/{full_name}"),
        })))
        .mount(github)
        .await;
}

/// Mounts the registry: `plugins/<id>.toml` for each entry, and
/// `owners.toml`.
pub async fn mock_registry(github: &MockServer, entries: &[(&str, &str)], owners: &[&str]) {
    let listing: Vec<Value> = entries
        .iter()
        .map(|(id, _)| {
            json!({
                "name": format!("{id}.toml"),
                "path": format!("plugins/{id}.toml"),
                "type": "file",
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REGISTRY}/contents/plugins")))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .mount(github)
        .await;
    for (id, repo) in entries {
        Mock::given(method("GET"))
            .and(path(format!(
                "/repos/{REGISTRY}/contents/plugins/{id}.toml"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "id = \"{id}\"\nrepo = \"{repo}\"\ntags = [\"sample\"]\n"
            )))
            .mount(github)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REGISTRY}/contents/owners.toml")))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("owners = {owners:?}\n")))
        .mount(github)
        .await;
}

/// Mounts a release of `repo` with one asset, served by the stand-in
/// GitHub. Returns the asset's SHA-256.
pub async fn mock_release(
    github: &MockServer,
    repo: &str,
    tag: &str,
    asset: &str,
    data: &[u8],
) -> String {
    let download = format!("/{repo}/releases/download/{tag}/{asset}");
    mock_release_at(
        github,
        repo,
        tag,
        asset,
        &format!("{}{download}", github.uri()),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(download))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data))
        .mount(github)
        .await;
    sha256_hex(data)
}

/// Mounts the release alone, with its asset at `download_url`.
pub async fn mock_release_at(
    github: &MockServer,
    repo: &str,
    tag: &str,
    asset: &str,
    download_url: &str,
) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/{repo}/releases/tags/{tag}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-20T10:00:00Z",
            "assets": [{
                "name": asset,
                "size": 1,
                "browser_download_url": download_url,
            }],
        })))
        .mount(github)
        .await;
}

/// Mounts a build-provenance attestation of `sha256`, held for `repo` and
/// made by a workflow of `built_in`.
pub async fn mock_attestation(github: &MockServer, repo: &str, sha256: &str, built_in: &str) {
    let statement = json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{"name": "asset.zip", "digest": {"sha256": sha256}}],
        "predicateType": "https://slsa.dev/provenance/v1",
        "predicate": {"buildDefinition": {
            "buildType": "https://actions.github.io/buildtypes/workflow/v1",
            "externalParameters": {"workflow": {
                "ref": "refs/tags/v1.0.0",
                "repository": format!("https://github.com/{built_in}"),
                "path": ".github/workflows/release.yml",
            }},
        }},
    });
    Mock::given(method("GET"))
        .and(path(format!("/repos/{repo}/attestations/sha256:{sha256}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "attestations": [{
                "bundle": {
                    "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
                    "dsseEnvelope": {
                        "payload": STANDARD.encode(serde_json::to_vec(&statement).unwrap()),
                        "payloadType": "application/vnd.in-toto+json",
                        "signatures": [{"sig": "AAAA"}],
                    },
                },
                "repository_id": 1,
            }],
        })))
        .mount(github)
        .await;
}

/// How many requests the stand-in got for `request_path`.
pub async fn requests_to(server: &MockServer, request_path: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == request_path)
        .count()
}

/// The `error` code of an error answer.
pub async fn error_code(response: reqwest::Response) -> String {
    let body: Value = response.json().await.unwrap();
    body["error"].as_str().unwrap_or_default().to_owned()
}
