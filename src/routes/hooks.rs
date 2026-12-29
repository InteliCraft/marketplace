//! The registry's push webhook.

use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
};
use bytes::Bytes;
use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::Deserialize;
use sha2::Sha256;

use crate::{ApiError, AppState, util::from_hex};

const SIGNATURE_HEADER: &str = "x-hub-signature-256";
const SIGNATURE_PREFIX: &str = "sha256=";
const EVENT_HEADER: &str = "x-github-event";
const PUSH_EVENT: &str = "push";
/// How long the answer waits for the sync; GitHub gives a delivery ten
/// seconds. A longer sync finishes on its own.
const SYNC_WAIT: Duration = Duration::from_secs(8);

/// The parts of a push event the sync needs.
#[derive(Deserialize)]
struct Push {
    #[serde(rename = "ref")]
    git_ref: String,
    after: String,
    repository: PushRepository,
}

#[derive(Deserialize)]
struct PushRepository {
    full_name: String,
    default_branch: String,
}

/// Whether `signature` (`sha256=<hex>`) is the HMAC-SHA256 of `body` under
/// `secret`. The comparison takes constant time.
pub fn verify_signature(secret: &[u8], body: &[u8], signature: &str) -> bool {
    let Some(expected) = signature.strip_prefix(SIGNATURE_PREFIX).and_then(from_hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// `POST /v1/hooks/registry`: re-reads the registry at the pushed commit.
pub async fn registry(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let secret = state.config.registry_webhook_secret.expose().as_bytes();
    if !verify_signature(secret, &body, signature) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "bad_signature",
            "the delivery is not signed with the webhook secret",
        ));
    }
    let event = headers
        .get(EVENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if event != PUSH_EVENT {
        // `ping`, when the webhook is created.
        return Ok(StatusCode::NO_CONTENT);
    }
    let push: Push = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("not a push event: {error}")))?;
    let is_registry = push
        .repository
        .full_name
        .eq_ignore_ascii_case(state.github.registry_repo());
    let on_default_branch =
        push.git_ref == format!("refs/heads/{}", push.repository.default_branch);
    let deleted = push.after.bytes().all(|byte| byte == b'0');
    if !is_registry || !on_default_branch || deleted {
        return Ok(StatusCode::NO_CONTENT);
    }

    let sync = tokio::spawn({
        let state = state.clone();
        async move {
            if let Err(error) = state.sync_registry(Some(&push.after)).await {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "the registry sync after a push failed"
                );
            }
        }
    });
    // Usually done well within the wait; if not, it carries on alone.
    let _ = tokio::time::timeout(SYNC_WAIT, sync).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn githubs_documented_example_verifies() {
        // From GitHub's "Validating webhook deliveries".
        let signature = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(verify_signature(
            b"It's a Secret to Everybody",
            b"Hello, World!",
            signature
        ));
        assert!(!verify_signature(b"another", b"Hello, World!", signature));
        assert!(!verify_signature(
            b"It's a Secret to Everybody",
            b"Hello, World?",
            signature
        ));
        assert!(!verify_signature(
            b"It's a Secret to Everybody",
            b"Hello, World!",
            signature.trim_start_matches("sha256=")
        ));
        assert!(!verify_signature(b"s", b"b", "sha256=zz"));
        assert!(!verify_signature(b"s", b"b", ""));
    }
}
