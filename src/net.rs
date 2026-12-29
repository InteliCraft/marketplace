//! Who a request comes from.

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::ConnectInfo,
    http::{HeaderMap, Request},
};
use tower_governor::{GovernorError, key_extractor::KeyExtractor};

/// The header a reverse proxy names the client in.
const X_FORWARDED_FOR: &str = "x-forwarded-for";

/// The client's IP address.
///
/// The server listens on loopback behind a reverse proxy (Caddy), so the
/// peer is the proxy and the client is the last address the proxy put in
/// `X-Forwarded-For`. The header is believed only when the peer is
/// loopback: anyone else connecting directly could write what they like.
pub fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    let behind_proxy = peer.is_none_or(|peer| peer.is_loopback());
    if behind_proxy
        && let Some(forwarded) = headers
            .get_all(X_FORWARDED_FOR)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .filter_map(|address| address.trim().parse().ok())
            .next_back()
    {
        return Some(forwarded);
    }
    peer
}

/// The peer address axum recorded for the connection.
pub fn peer_ip<B>(request: &Request<B>) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip())
}

/// Rate-limits by [`client_ip`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientIpKey;

impl KeyExtractor for ClientIpKey {
    type Key = IpAddr;

    fn extract<T>(&self, request: &Request<T>) -> Result<Self::Key, GovernorError> {
        client_ip(peer_ip(request), request.headers()).ok_or(GovernorError::UnableToExtractKey)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(forwarded: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append(X_FORWARDED_FOR, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn the_proxy_names_the_client_last() {
        let loopback = Some("127.0.0.1".parse().unwrap());
        assert_eq!(
            client_ip(loopback, &headers(&["10.0.0.1, 203.0.113.9"])),
            Some("203.0.113.9".parse().unwrap())
        );
        assert_eq!(client_ip(loopback, &headers(&[])), loopback);
        assert_eq!(client_ip(loopback, &headers(&["nonsense"])), loopback);
    }

    #[test]
    fn a_direct_peer_cannot_name_itself() {
        let peer = Some("198.51.100.7".parse().unwrap());
        assert_eq!(client_ip(peer, &headers(&["203.0.113.9"])), peer);
    }
}
