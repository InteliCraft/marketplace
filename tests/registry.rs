//! The registry sync and its webhook.

mod common;

use common::*;
use hmac::{Hmac, KeyInit as _, Mac as _};
use intelicraft_marketplace::{db, util::to_hex};
use serde_json::{Value, json};
use sha2::Sha256;
use wiremock::{
    Mock, ResponseTemplate,
    matchers::{method, path, query_param},
};

const COMMIT: &str = "1111111111111111111111111111111111111111";

fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", to_hex(&mac.finalize().into_bytes()))
}

fn push(git_ref: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "ref": git_ref,
        "after": COMMIT,
        "repository": {"full_name": REGISTRY, "default_branch": "main"},
    }))
    .unwrap()
}

async fn deliver(harness: &Harness, event: &str, body: Vec<u8>, signature: &str) -> u16 {
    harness
        .http
        .post(harness.at("/v1/hooks/registry"))
        .header("x-github-event", event)
        .header("x-hub-signature-256", signature)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_signed_push_syncs_the_registry_at_the_pushed_commit() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &["Octo"]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;

    let body = push("refs/heads/main");
    let signature = sign(WEBHOOK_SECRET, &body);
    assert_eq!(deliver(&harness, "push", body, &signature).await, 204);

    let plugin = db::plugin(&harness.state.db, "hello")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plugin.repository_id, 1001);
    assert_eq!(plugin.repo, "octo/hello");
    assert_eq!(plugin.stars, 7);
    assert!(plugin.verified, "owners.toml names the owner");
    assert_eq!(plugin.tags, r#"["sample"]"#);

    // The files were read at the pushed commit.
    let requests = harness.github.received_requests().await.unwrap();
    let contents: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path().contains("/contents/"))
        .collect();
    assert_eq!(contents.len(), 3);
    for request in contents {
        assert_eq!(request.url.query(), Some(format!("ref={COMMIT}").as_str()));
    }
}

#[tokio::test]
async fn a_delivery_with_a_bad_signature_is_refused() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    let body = push("refs/heads/main");

    let wrong_secret = sign("another secret", &body);
    assert_eq!(
        deliver(&harness, "push", body.clone(), &wrong_secret).await,
        401
    );
    assert_eq!(deliver(&harness, "push", body.clone(), "").await, 401);
    assert_eq!(
        deliver(&harness, "push", body.clone(), "sha256=00").await,
        401
    );
    // A signature of another body.
    let other = sign(WEBHOOK_SECRET, b"{}");
    assert_eq!(deliver(&harness, "push", body, &other).await, 401);

    assert!(
        db::plugin(&harness.state.db, "hello")
            .await
            .unwrap()
            .is_none()
    );
    assert!(harness.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn pings_and_other_branches_do_not_sync() {
    let harness = Harness::start().await;
    let ping = br#"{"zen": "Keep it logically awesome."}"#.to_vec();
    let signature = sign(WEBHOOK_SECRET, &ping);
    assert_eq!(deliver(&harness, "ping", ping, &signature).await, 204);

    let branch = push("refs/heads/feature");
    let signature = sign(WEBHOOK_SECRET, &branch);
    assert_eq!(deliver(&harness, "push", branch, &signature).await, 204);
    assert!(harness.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_sync_pins_repository_ids_and_follows_renames() {
    let harness = Harness::start().await;
    mock_registry(
        &harness.github,
        &[("hello", "octo/hello"), ("other", "someone/other")],
        &["octo"],
    )
    .await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    mock_repository(&harness.github, "someone/other", 2002, "someone/other").await;

    let report = harness.state.sync_registry(None).await.unwrap();
    assert_eq!(report.added, ["hello", "other"]);
    let hello = db::plugin(&harness.state.db, "hello")
        .await
        .unwrap()
        .unwrap();
    let other = db::plugin(&harness.state.db, "other")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((hello.repository_id, other.repository_id), (1001, 2002));
    assert!(hello.verified);
    assert!(!other.verified);
    harness.seed_version("hello", "1.0.0").await;

    // The repository is renamed: GitHub answers the old name with the same
    // id and the new name.
    harness.github.reset().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &["octo"]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello-renamed").await;
    let report = harness.state.sync_registry(None).await.unwrap();
    assert_eq!(report.updated, ["hello"]);
    // `other` left the registry.
    assert_eq!(report.unlisted, ["other"]);
    let hello = db::plugin(&harness.state.db, "hello")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hello.repo, "octo/hello-renamed");
    assert_eq!(hello.repository_id, 1001);
    assert!(
        !db::plugin(&harness.state.db, "other")
            .await
            .unwrap()
            .unwrap()
            .listed
    );
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    assert_eq!(index["plugins"][0]["repo"], "octo/hello-renamed");
    assert_eq!(index["plugins"][0]["verified"], true);
}

#[tokio::test]
async fn a_repository_created_again_under_the_name_is_refused() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    harness.state.sync_registry(None).await.unwrap();
    harness.seed_version("hello", "1.0.0").await;
    assert!(harness.index_plugin("hello").await.is_some());

    // Deleted and created again: the same name, a new id.
    harness.github.reset().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks()))
        .mount(&harness.github)
        .await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 6666, "octo/hello").await;
    let report = harness.state.sync_registry(None).await.unwrap();
    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].0, "hello");
    assert!(report.updated.is_empty());

    // The pin holds, the plugin is out of the index, and neither
    // repository id can publish it.
    let plugin = db::plugin(&harness.state.db, "hello")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plugin.repository_id, 1001);
    assert!(plugin.sync_error.is_some());
    let index: Value = serde_json::from_slice(&harness.state.index.snapshot().bytes).unwrap();
    assert_eq!(index["plugins"], json!([]));
    for repository_id in [6666, 1001] {
        let response = harness
            .http
            .post(harness.at("/v1/publish"))
            .bearer_auth(token(&claims("octo/hello", repository_id, "v2.0.0")))
            .json(&json!({"tag": "v2.0.0", "asset": "hello-2.0.0.zip"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "repository id {repository_id}");
    }

    // The original repository is back: the plugin is too.
    harness.github.reset().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    harness.state.sync_registry(None).await.unwrap();
    assert!(harness.index_plugin("hello").await.is_some());
}

#[tokio::test]
async fn a_registry_that_cannot_be_read_changes_nothing() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    harness.state.sync_registry(None).await.unwrap();

    harness.github.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&harness.github)
        .await;
    assert!(harness.state.sync_registry(None).await.is_err());
    let plugin = db::plugin(&harness.state.db, "hello")
        .await
        .unwrap()
        .unwrap();
    assert!(plugin.listed);

    // A broken entry is skipped; the rest still syncs.
    harness.github.reset().await;
    mock_registry(
        &harness.github,
        &[("hello", "octo/hello"), ("broken", "not a repository")],
        &[],
    )
    .await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    let report = harness.state.sync_registry(None).await.unwrap();
    assert_eq!(report.updated, ["hello"]);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, "broken");
}

#[tokio::test]
async fn a_sync_at_a_ref_asks_for_that_ref() {
    let harness = Harness::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REGISTRY}/contents/plugins")))
        .and(query_param("ref", COMMIT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&harness.github)
        .await;
    let report = harness.state.sync_registry(Some(COMMIT)).await.unwrap();
    assert!(report.added.is_empty());
    harness.github.verify().await;
}
