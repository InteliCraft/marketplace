//! Cookies and secrets stay out of the logs. This file holds one test: it
//! installs the process's log subscriber.

mod common;

use std::{
    io,
    sync::{Arc, Mutex},
};

use common::*;
use reqwest::Method;
use serde_json::json;
use tracing_subscriber::{EnvFilter, fmt::MakeWriter};
use wiremock::ResponseTemplate;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

#[tokio::test]
async fn cookies_tokens_and_secrets_are_not_logged() {
    let captured = Captured::default();
    tracing_subscriber::fmt()
        // Far more than production's `info`. The stand-in servers run in
        // this process and print the requests they get; they are not the
        // server under test.
        .with_env_filter(EnvFilter::new(
            "debug,intelicraft_marketplace=trace,tower_http=trace,wiremock=off",
        ))
        .with_writer(captured.clone())
        .with_ansi(false)
        .init();

    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    harness
        .sign_in("cookie-value-123", profile("583231", "octocat"))
        .await;

    // Signed in, then with the website failing in every logged way.
    let rate = || async {
        harness
            .website_request(Method::PUT, "/v1/plugins/hello/rating", "cookie-value-123")
            .json(&json!({"stars": 5}))
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(rate().await, 204);
    for status in [401, 403, 500] {
        harness.website.reset().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(status))
            .mount(&harness.website)
            .await;
        rate().await;
    }
    // A CI token, valid and not.
    let ci_token = token(&claims("octo/hello", 1, "v9.9.9"));
    for bearer in [ci_token.as_str(), "bearer-value-456"] {
        harness
            .http
            .post(harness.at("/v1/publish"))
            .bearer_auth(bearer)
            .json(&json!({"tag": "v9.9.9", "asset": "hello-9.9.9.zip"}))
            .send()
            .await
            .unwrap();
    }
    // A webhook delivery with a wrong signature.
    harness
        .http
        .post(harness.at("/v1/hooks/registry"))
        .header("x-hub-signature-256", "sha256=00")
        .body("{}")
        .send()
        .await
        .unwrap();

    let logs = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(
        logs.contains("/v1/plugins/hello/rating"),
        "requests are traced"
    );
    for secret in [
        "cookie-value-123",
        SESSION_SECRET,
        WEBHOOK_SECRET,
        "github-api-token",
        "bearer-value-456",
        ci_token.as_str(),
    ] {
        assert!(!logs.contains(secret), "`{secret}` was logged");
    }
}
