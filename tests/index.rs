//! The index, its signature and counted downloads.

mod common;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::*;
use ed25519_dalek::{Signature, VerifyingKey};
use intelicraft_marketplace::{admin, db, signing::key_id};
use plugin_manifest::index::{INDEX_SCHEMA, IndexDocument};
use serde_json::json;

/// Checks a `.sig` line the way the editor does
/// (`plugin-host/src/marketplace/signature.rs`).
fn verify(index: &[u8], line: &str, trusted: &[u8; 32]) -> bool {
    let mut parts = line.split_ascii_whitespace();
    let (Some("ed25519"), Some(signed_by), Some(encoded), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(&bytes) else {
        return false;
    };
    signed_by == key_id(trusted)
        && VerifyingKey::from_bytes(trusted)
            .is_ok_and(|key| key.verify_strict(index, &signature).is_ok())
}

#[tokio::test]
async fn the_index_round_trips_through_the_shared_types() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    harness.seed_version("hello", "1.1.0").await;
    harness.seed_version("hello", "1.2.0-rc.1").await;
    db::set_rating(&harness.state.db, "hello", "1", 5)
        .await
        .unwrap();
    db::set_rating(&harness.state.db, "hello", "2", 4)
        .await
        .unwrap();
    harness.state.rebuild_index().await.unwrap();

    let response = harness
        .http
        .get(harness.at("/v1/index.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["cache-control"], "public, max-age=60");
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-credentials")
    );
    let bytes = response.bytes().await.unwrap();

    let document: IndexDocument = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document.schema, INDEX_SCHEMA);
    assert!(document.generated.is_some());
    let plugin = &document.plugins[0];
    assert_eq!(plugin.id, "hello");
    assert_eq!(plugin.repo, "octo/hello");
    assert_eq!(plugin.name.as_deref(), Some("Plugin hello"));
    assert_eq!(plugin.tags, ["sample"]);
    assert_eq!(plugin.stars, 3);
    assert_eq!(
        plugin.homepage.as_deref(),
        Some("https://github.com/octo/hello")
    );
    let rating = plugin.rating.unwrap();
    assert_eq!((rating.average, rating.count), (4.5, 2));
    // Newest first, a release before its pre-releases' successors.
    let versions: Vec<&str> = plugin
        .versions
        .iter()
        .map(|version| version.version.as_str())
        .collect();
    assert_eq!(versions, ["1.2.0-rc.1", "1.1.0", "1.0.0"]);
    assert_eq!(
        plugin.versions[1].download_url.as_deref(),
        Some("https://plugins.test/v1/download/hello/1.1.0")
    );
    assert!(plugin.versions[1].attested);
    // Writing the parsed document again gives the same bytes: the server
    // and the editor agree on the format.
    assert_eq!(serde_json::to_vec(&document).unwrap(), bytes);
}

#[tokio::test]
async fn an_unrated_plugin_has_no_rating() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    let plugin = harness.index_plugin("hello").await.unwrap();
    assert_eq!(
        plugin["rating"],
        serde_json::json!({"average": 0.0, "count": 0})
    );
    assert_eq!(plugin["installs"], 0);
}

#[tokio::test]
async fn the_etag_answers_conditional_requests() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;

    let first = harness
        .http
        .get(harness.at("/v1/index.json"))
        .send()
        .await
        .unwrap();
    let etag = first.headers()["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");

    let conditional = |value: String| {
        let request = harness
            .http
            .get(harness.at("/v1/index.json"))
            .header("if-none-match", value);
        async move { request.send().await.unwrap() }
    };
    let unchanged = conditional(etag.clone()).await;
    assert_eq!(unchanged.status(), 304);
    assert_eq!(unchanged.headers()["etag"].to_str().unwrap(), etag);
    assert!(unchanged.bytes().await.unwrap().is_empty());
    assert_eq!(
        conditional(format!("\"other\", W/{etag}")).await.status(),
        304
    );
    assert_eq!(conditional("\"other\"".into()).await.status(), 200);

    // A rebuild without a change keeps the ETag; a change moves it.
    assert!(
        !harness
            .state
            .index
            .rebuild(&harness.state.db)
            .await
            .unwrap()
    );
    assert_eq!(harness.state.index.snapshot().etag, etag);
    harness.seed_version("hello", "1.1.0").await;
    let changed = conditional(etag.clone()).await;
    assert_eq!(changed.status(), 200);
    assert_ne!(changed.headers()["etag"].to_str().unwrap(), etag);
}

#[tokio::test]
async fn the_signature_verifies_over_the_served_bytes() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;

    let index = harness
        .http
        .get(harness.at("/v1/index.json"))
        .send()
        .await
        .unwrap();
    let etag = index.headers()["etag"].clone();
    let index = index.bytes().await.unwrap();
    let signature = harness
        .http
        .get(harness.at("/v1/index.json.sig"))
        .send()
        .await
        .unwrap();
    assert_eq!(signature.status(), 200);
    // The pair comes from one snapshot.
    assert_eq!(signature.headers()["etag"], etag);
    let line = signature.text().await.unwrap();

    let key = harness.public_key();
    assert!(
        line.ends_with('\n') && line.lines().count() == 1,
        "{line:?}"
    );
    assert!(line.starts_with(&format!("ed25519 {} ", key_id(&key))));
    assert!(verify(&index, &line, &key));
    // Not over other bytes, and not by another key.
    assert!(!verify(b"{}", &line, &key));
    assert!(!verify(&index, &line, &[9; 32]));

    // After a change, the new pair verifies and the old signature does not
    // fit the new index.
    harness.seed_version("hello", "2.0.0").await;
    let snapshot = harness.state.index.snapshot();
    assert!(verify(&snapshot.bytes, &snapshot.signature, &key));
    assert!(!verify(&snapshot.bytes, &line, &key));
}

#[tokio::test]
async fn yanked_versions_and_hidden_plugins_are_left_out() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_plugin("shy", "octo/shy", 2).await;
    harness.seed_plugin("empty", "octo/empty", 3).await;
    harness.seed_version("hello", "1.0.0").await;
    harness.seed_version("hello", "1.1.0").await;
    harness.seed_version("shy", "1.0.0").await;

    admin::yank(&harness.state.db, "hello", "1.1.0")
        .await
        .unwrap();
    admin::set_hidden(&harness.state.db, "shy", true)
        .await
        .unwrap();

    let index = harness.index().await;
    // `empty` has no version; `shy` is hidden.
    assert_eq!(index["plugins"].as_array().unwrap().len(), 1);
    let hello = &index["plugins"][0];
    assert_eq!(hello["id"], "hello");
    assert_eq!(hello["versions"].as_array().unwrap().len(), 1);
    assert_eq!(hello["versions"][0]["version"], "1.0.0");

    // Neither can be downloaded.
    for path in ["/v1/download/hello/1.1.0", "/v1/download/shy/1.0.0"] {
        let response = harness.http.get(harness.at(path)).send().await.unwrap();
        assert_eq!(response.status(), 404, "{path}");
    }

    admin::set_hidden(&harness.state.db, "shy", false)
        .await
        .unwrap();
    assert!(harness.index_plugin("shy").await.is_some());
    assert!(
        admin::set_hidden(&harness.state.db, "nope", true)
            .await
            .is_err()
    );
    assert!(
        admin::yank(&harness.state.db, "hello", "9.9.9")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_download_redirects_and_counts_once_per_client_and_day() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    let version = harness.seed_version("hello", "1.0.0").await;
    harness.seed_version("hello", "1.1.0").await;

    let download = |version: &str, client: &str| {
        let request = harness
            .http
            .get(harness.at(&format!("/v1/download/hello/{version}")))
            // What the reverse proxy in front of the server adds.
            .header("x-forwarded-for", client);
        async move { request.send().await.unwrap() }
    };

    let response = download("1.0.0", "203.0.113.1").await;
    assert_eq!(response.status(), 302);
    assert_eq!(
        response.headers()["location"].to_str().unwrap(),
        version.asset_url
    );
    assert_eq!(response.headers()["access-control-allow-origin"], "*");

    // The same client again: redirected, not counted.
    assert_eq!(download("1.0.0", "203.0.113.1").await.status(), 302);
    assert_eq!(download("1.0.0", "203.0.113.1").await.status(), 302);
    // Another client, and the first client taking another version, count.
    download("1.0.0", "203.0.113.2").await;
    download("1.0.0", "2001:db8::7").await;
    download("1.1.0", "203.0.113.1").await;

    let plugin = harness.index_plugin("hello").await.unwrap();
    assert_eq!(plugin["installs"], 4);
    assert_eq!(plugin["versions"][0]["version"], "1.1.0");
    assert_eq!(plugin["versions"][0]["installs"], 1);
    assert_eq!(plugin["versions"][1]["installs"], 3);

    // No address is kept: only salted hashes, 32 bytes each.
    let hashes: Vec<(Vec<u8>,)> = sqlx::query_as("SELECT hash FROM install_seen")
        .fetch_all(&harness.state.db)
        .await
        .unwrap();
    assert_eq!(hashes.len(), 4);
    assert!(hashes.iter().all(|(hash,)| hash.len() == 32));

    // The next day the same client counts again, and yesterday's hashes go.
    let tomorrow = intelicraft_marketplace::util::today().next_day().unwrap();
    let counted = harness
        .state
        .installs
        .record_on(
            &harness.state.db,
            tomorrow,
            "203.0.113.1".parse().unwrap(),
            "hello",
            "1.0.0",
        )
        .await
        .unwrap();
    assert!(counted);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM install_seen")
        .fetch_one(&harness.state.db)
        .await
        .unwrap();
    assert_eq!(left, 1);
    assert_eq!(harness.index_plugin("hello").await.unwrap()["installs"], 5);

    let stats = admin::stats(&harness.state.db).await.unwrap();
    assert!(stats.contains("installs  5"), "{stats}");
}

#[tokio::test]
async fn unknown_downloads_and_paths_are_not_found() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    for path in ["/v1/download/hello/2.0.0", "/v1/download/nope/1.0.0"] {
        let response = harness.http.get(harness.at(path)).send().await.unwrap();
        assert_eq!(response.status(), 404);
        assert_eq!(error_code(response).await, "unknown_version");
    }
    let response = harness.http.get(harness.at("/v2")).send().await.unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["error"],
        json!("not_found")
    );
    let health = harness
        .http
        .get(harness.at("/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
}

#[tokio::test]
async fn too_many_requests_are_told_when_to_retry() {
    use std::time::Duration;

    use intelicraft_marketplace::config::Quota;

    let harness = Harness::start_with(|config| {
        config.limits.public = Quota::new(2, Duration::from_secs(30));
    })
    .await;
    let get = |client: &str| {
        let request = harness
            .http
            .get(harness.at("/v1/index.json"))
            .header("x-forwarded-for", client);
        async move { request.send().await.unwrap() }
    };
    assert_eq!(get("203.0.113.1").await.status(), 200);
    assert_eq!(get("203.0.113.1").await.status(), 200);
    let limited = get("203.0.113.1").await;
    assert_eq!(limited.status(), 429);
    let retry_after: u64 = limited.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=30).contains(&retry_after), "{retry_after}");
    assert_eq!(error_code(limited).await, "rate_limited");
    // Another client is not held back.
    assert_eq!(get("203.0.113.2").await.status(), 200);
}
