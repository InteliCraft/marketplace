//! `POST /v1/publish` and `POST /v1/yank`: the CI token checks and the
//! publish flow, against stand-ins for GitHub and its OIDC issuer.

mod common;

use common::*;
use plugin_manifest::index::IndexVersion;
use serde_json::{Value, json};
use wiremock::{
    Mock, ResponseTemplate,
    matchers::{method, path},
};

const REPO: &str = "octo/hello";
const REPO_ID: i64 = 1001;
const TAG: &str = "v1.0.0";
const ASSET: &str = "hello-1.0.0.zip";

/// A registered plugin with a release that passes every check. Returns the
/// asset's SHA-256.
async fn ready(harness: &Harness) -> String {
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "first build");
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    mock_attestation(&harness.github, REPO, &sha256, REPO).await;
    sha256
}

async fn publish(harness: &Harness, token: &str, body: &Value) -> reqwest::Response {
    harness
        .http
        .post(harness.at("/v1/publish"))
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap()
}

fn body() -> Value {
    json!({"tag": TAG, "asset": ASSET})
}

#[tokio::test]
async fn a_valid_token_publishes_the_release() {
    let harness = Harness::start().await;
    let sha256 = ready(&harness).await;

    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 201);
    let version: IndexVersion = response.json().await.unwrap();
    assert_eq!(version.version, "1.0.0");
    assert_eq!(version.sha256, sha256);
    assert_eq!(version.api, "0.3");
    assert!(version.attested);
    assert_eq!(
        version.download_url.as_deref(),
        Some("https://plugins.test/v1/download/hello/1.0.0")
    );
    // Provenance is what the token said about the run.
    let provenance = version.provenance.unwrap();
    assert_eq!(provenance.repo, REPO);
    assert_eq!(
        provenance.workflow,
        "octo/hello/.github/workflows/release.yml@refs/tags/v1.0.0"
    );
    assert_eq!(
        provenance.commit,
        "0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(
        provenance.run_url,
        "https://github.com/octo/hello/actions/runs/4242"
    );

    // It is in the index at once, without a rebuild by hand.
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    let plugin = &index["plugins"][0];
    assert_eq!(plugin["id"], "hello");
    assert_eq!(plugin["name"], "Hello");
    assert_eq!(plugin["description"], "Says hello.");
    assert_eq!(plugin["readme"], "# Hello\n");
    assert_eq!(plugin["versions"][0]["sha256"], sha256.as_str());
    assert_eq!(
        plugin["versions"][0]["capabilities"]["fs"][0],
        json!({"root": "data", "access": "read-write"})
    );

    // The JWKS was fetched once and is cached from then on.
    publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(requests_to(&harness.github, "/.well-known/jwks").await, 1);
}

#[tokio::test]
async fn sending_the_same_release_again_changes_nothing() {
    let harness = Harness::start().await;
    let sha256 = ready(&harness).await;
    let token = token(&claims(REPO, REPO_ID, TAG));

    assert_eq!(publish(&harness, &token, &body()).await.status(), 201);
    let etag = harness.state.index.snapshot().etag.clone();
    let again = publish(&harness, &token, &body()).await;
    assert_eq!(again.status(), 200);
    let version: IndexVersion = again.json().await.unwrap();
    assert_eq!(version.sha256, sha256);
    assert_eq!(harness.state.index.snapshot().etag, etag);
}

#[tokio::test]
async fn a_version_with_other_content_is_a_conflict() {
    let harness = Harness::start().await;
    let first = ready(&harness).await;
    let token = token(&claims(REPO, REPO_ID, TAG));
    assert_eq!(publish(&harness, &token, &body()).await.status(), 201);

    // The asset of the release is replaced by another build.
    harness.github.reset().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks()))
        .mount(&harness.github)
        .await;
    let rebuilt = plugin_zip("hello", "1.0.0", "second build");
    let second = mock_release(&harness.github, REPO, TAG, ASSET, &rebuilt).await;
    mock_attestation(&harness.github, REPO, &second, REPO).await;
    assert_ne!(first, second);

    let response = publish(&harness, &token, &body()).await;
    assert_eq!(response.status(), 409);
    assert_eq!(error_code(response).await, "version_exists");
    let plugin = harness.index_plugin("hello").await.unwrap();
    assert_eq!(plugin["versions"][0]["sha256"], first.as_str());
}

#[tokio::test]
async fn a_token_for_another_audience_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;
    let mut claims = claims(REPO, REPO_ID, TAG);
    claims["aud"] = json!("https://elsewhere.example");
    let response = publish(&harness, &token(&claims), &body()).await;
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "invalid_token");
}

#[tokio::test]
async fn an_expired_token_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;
    let mut claims = claims(REPO, REPO_ID, TAG);
    claims["exp"] = json!(now() - 3600);
    let response = publish(&harness, &token(&claims), &body()).await;
    assert_eq!(response.status(), 401);
    assert_eq!(error_code(response).await, "invalid_token");
}

#[tokio::test]
async fn a_token_from_another_issuer_or_key_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;

    let mut other_issuer = claims(REPO, REPO_ID, TAG);
    other_issuer["iss"] = json!("https://issuer.example");
    assert_eq!(
        publish(&harness, &token(&other_issuer), &body())
            .await
            .status(),
        401
    );

    let forged = forged_token(&claims(REPO, REPO_ID, TAG));
    assert_eq!(publish(&harness, &forged, &body()).await.status(), 401);

    let missing = harness
        .http
        .post(harness.at("/v1/publish"))
        .json(&body())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 401);
    assert_eq!(publish(&harness, "not-a-jwt", &body()).await.status(), 401);
    assert!(harness.index_plugin("hello").await.is_none());
}

#[tokio::test]
async fn a_repository_that_is_not_registered_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;
    // The same name, another repository id: a re-created repository.
    let response = publish(&harness, &token(&claims(REPO, 9999, TAG)), &body()).await;
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "not_registered");
}

#[tokio::test]
async fn an_unregistered_plugin_of_a_registered_repository_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;
    // The repository holds `hello`, registered, and `other`, not yet.
    let other = json!({"tag": TAG, "asset": "other-1.0.0.zip"});
    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &other).await;
    assert_eq!(response.status(), 403);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"], "not_registered");
    assert!(
        error["message"].as_str().unwrap().contains("other"),
        "{error}"
    );
    assert!(harness.index_plugin("other").await.is_none());
}

#[tokio::test]
async fn a_token_for_another_ref_is_refused() {
    let harness = Harness::start().await;
    ready(&harness).await;

    let mut branch = claims(REPO, REPO_ID, TAG);
    branch["ref"] = json!("refs/heads/main");
    let response = publish(&harness, &token(&branch), &body()).await;
    assert_eq!(response.status(), 403);
    assert_eq!(error_code(response).await, "wrong_ref");

    let other_tag = token(&claims(REPO, REPO_ID, "v0.9.0"));
    assert_eq!(publish(&harness, &other_tag, &body()).await.status(), 403);
}

#[tokio::test]
async fn a_release_without_an_attestation_is_unprocessable() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "build");
    mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    // GitHub answers 404 when it holds no attestation of the digest.

    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 422);
    assert_eq!(error_code(response).await, "not_attested");
    assert!(harness.index_plugin("hello").await.is_none());
}

#[tokio::test]
async fn an_attestation_from_another_repository_is_unprocessable() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "build");
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    mock_attestation(&harness.github, REPO, &sha256, "mallory/hello").await;

    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 422);
}

#[tokio::test]
async fn an_attestation_of_another_digest_is_unprocessable() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "build");
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    // GitHub lists, for this digest, a statement about another artifact.
    let other = "f".repeat(64);
    mock_attestation(&harness.github, REPO, &other, REPO).await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO}/attestations/sha256:{sha256}")))
        .respond_with(move |_: &wiremock::Request| {
            // Hand out the other digest's bundle under this digest's URL.
            ResponseTemplate::new(200).set_body_json(json!({"attestations": [{"bundle": {
                "dsseEnvelope": {"payload": base64_statement(&other, REPO)},
            }}]}))
        })
        .mount(&harness.github)
        .await;

    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 422);
}

fn base64_statement(sha256: &str, repo: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(
        serde_json::to_vec(&json!({
            "subject": [{"digest": {"sha256": sha256}}],
            "predicateType": "https://slsa.dev/provenance/v1",
            "predicate": {"buildDefinition": {"externalParameters": {"workflow": {
                "repository": format!("https://github.com/{repo}"),
            }}}},
        }))
        .unwrap(),
    )
}

#[tokio::test]
async fn a_bad_manifest_or_body_is_a_bad_request() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let token = token(&claims(REPO, REPO_ID, TAG));

    // The manifest names another version than the tag.
    let wrong_version = plugin_zip("hello", "2.0.0", "build");
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &wrong_version).await;
    mock_attestation(&harness.github, REPO, &sha256, REPO).await;
    let response = publish(&harness, &token, &body()).await;
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"], "bad_request");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("manifest version"),
        "{error}"
    );

    // Not a body at all, and an asset that is not this plugin's.
    let not_json = harness
        .http
        .post(harness.at("/v1/publish"))
        .bearer_auth(&token)
        .body("tag=v1.0.0")
        .send()
        .await
        .unwrap();
    assert_eq!(not_json.status(), 400);
    let other_version = json!({"tag": TAG, "asset": "hello-2.0.0.zip"});
    assert_eq!(
        publish(&harness, &token, &other_version).await.status(),
        400
    );
    let no_id = json!({"tag": TAG, "asset": "Hello.zip"});
    assert_eq!(publish(&harness, &token, &no_id).await.status(), 400);
    assert!(harness.index_plugin("hello").await.is_none());
}

#[tokio::test]
async fn a_package_that_is_not_a_plugin_is_a_bad_request() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let token = token(&claims(REPO, REPO_ID, TAG));
    let unsupported = manifest("hello", "1.0.0").replace(r#"api = "0.3""#, r#"api = "7.0""#);
    let data = zip(&[
        ("plugin.toml", unsupported.as_bytes()),
        ("plugin.wasm", b"x"),
    ]);
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    mock_attestation(&harness.github, REPO, &sha256, REPO).await;
    assert_eq!(publish(&harness, &token, &body()).await.status(), 400);
}

#[tokio::test]
async fn an_asset_redirecting_off_github_is_not_fetched() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    // Another server holds a perfectly valid package.
    let elsewhere = wiremock::MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(plugin_zip("hello", "1.0.0", "build")),
        )
        .mount(&elsewhere)
        .await;
    let download = format!("/{REPO}/releases/download/{TAG}/{ASSET}");
    mock_release_at(
        &harness.github,
        REPO,
        TAG,
        ASSET,
        &format!("{}{download}", harness.github.uri()),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(download))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!("{}/asset.zip", elsewhere.uri()).as_str(),
        ))
        .mount(&harness.github)
        .await;

    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 502);
    assert_eq!(error_code(response).await, "github_failed");
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_asset_url_off_github_is_not_fetched() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let elsewhere = wiremock::MockServer::start().await;
    mock_release_at(
        &harness.github,
        REPO,
        TAG,
        ASSET,
        &format!("{}/asset.zip", elsewhere.uri()),
    )
    .await;
    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 502);
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_allowed_redirect_is_followed_and_github_failures_are_bad_gateway() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let token = token(&claims(REPO, REPO_ID, TAG));

    // No release yet, and GitHub is down for the lookup.
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO}/releases/tags/{TAG}")))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&harness.github)
        .await;
    assert_eq!(publish(&harness, &token, &body()).await.status(), 502);

    // The asset redirects within the allowed hosts, as GitHub's do.
    let data = plugin_zip("hello", "1.0.0", "build");
    let sha256 = intelicraft_marketplace::util::sha256_hex(&data);
    let download = format!("/{REPO}/releases/download/{TAG}/{ASSET}");
    mock_release_at(
        &harness.github,
        REPO,
        TAG,
        ASSET,
        &format!("{}{download}", harness.github.uri()),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(download))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/storage/blob"))
        .mount(&harness.github)
        .await;
    Mock::given(method("GET"))
        .and(path("/storage/blob"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(data))
        .mount(&harness.github)
        .await;
    mock_attestation(&harness.github, REPO, &sha256, REPO).await;
    assert_eq!(publish(&harness, &token, &body()).await.status(), 201);

    // The asset download carries no API token.
    let requests = harness.github.received_requests().await.unwrap();
    let blob = requests
        .iter()
        .find(|request| request.url.path() == "/storage/blob")
        .unwrap();
    assert!(!blob.headers.contains_key("authorization"));
    let api = requests
        .iter()
        .find(|request| request.url.path().starts_with("/repos/"))
        .unwrap();
    assert_eq!(api.headers["authorization"], "Bearer github-api-token");
}

#[tokio::test]
async fn an_asset_over_the_size_cap_is_refused() {
    let harness = Harness::start_with(|config| config.github.max_asset_bytes = 64).await;
    harness.seed_plugin("hello", REPO, REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "build");
    assert!(data.len() > 64);
    mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn a_renamed_repository_keeps_publishing() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/old-name", REPO_ID).await;
    let data = plugin_zip("hello", "1.0.0", "build");
    let sha256 = mock_release(&harness.github, REPO, TAG, ASSET, &data).await;
    mock_attestation(&harness.github, REPO, &sha256, REPO).await;
    // The token names the repository as it is called now; its id is the
    // pinned one.
    let response = publish(&harness, &token(&claims(REPO, REPO_ID, TAG)), &body()).await;
    assert_eq!(response.status(), 201);
    assert_eq!(harness.index_plugin("hello").await.unwrap()["repo"], REPO);
}

#[tokio::test]
async fn yanking_takes_a_version_out_of_the_index() {
    let harness = Harness::start().await;
    ready(&harness).await;
    let token = token(&claims(REPO, REPO_ID, TAG));
    assert_eq!(publish(&harness, &token, &body()).await.status(), 201);

    let yank = |token: String, body: Value| {
        let request = harness
            .http
            .post(harness.at("/v1/yank"))
            .bearer_auth(token)
            .json(&body);
        async move { request.send().await.unwrap().status() }
    };
    assert_eq!(yank(token.clone(), json!({"version": "1.0.0"})).await, 204);
    // Its only version is gone, so the plugin is too.
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    assert_eq!(index["plugins"], json!([]));
    // Idempotent; and the download no longer redirects.
    assert_eq!(yank(token.clone(), json!({"version": "1.0.0"})).await, 204);
    let download = harness
        .http
        .get(harness.at("/v1/download/hello/1.0.0"))
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), 404);

    assert_eq!(yank(token.clone(), json!({"version": "9.9.9"})).await, 404);
    assert_eq!(yank("nope".into(), json!({"version": "1.0.0"})).await, 401);
    let stranger = common::token(&claims("mallory/x", 5, TAG));
    assert_eq!(yank(stranger, json!({"version": "1.0.0"})).await, 403);
}
