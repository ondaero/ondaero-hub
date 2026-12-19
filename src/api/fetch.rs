// SPDX-License-Identifier: GPL-3.0-or-later
//! Fetching an MCP client's metadata document (its `client_id` is an https address): https only, port 443, only
//! public addresses (not the hub's own network), a few kilobytes, a few seconds, no redirects.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const LIMIT: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || a >= 224)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public(IpAddr::V4(v4));
            }
            let [first, second, third, .., high, low] = v6.segments();
            // Addresses that carry an IPv4 one inside (NAT64, 6to4).
            let inside = |high: u16, low: u16| {
                let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
                public(IpAddr::V4([a, b, c, d].into()))
            };
            if (first, second) == (0x64, 0xff9b) {
                return inside(high, low);
            }
            if first == 0x2002 {
                return inside(second, third);
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

pub(crate) fn connector() -> TlsConnector {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)] // the ring provider: see identity.rs
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

/// The JSON document at `address`, or why not.
pub async fn json(address: &str) -> Result<Value, String> {
    tokio::time::timeout(TIMEOUT, fetch(address))
        .await
        .map_err(|_| "it took too long".to_string())?
}

async fn fetch(address: &str) -> Result<Value, String> {
    let url = url::Url::parse(address).map_err(|_| "not an address".to_string())?;
    if url.scheme() != "https" || url.port().is_some_and(|port| port != 443) || !url.username().is_empty() {
        return Err("only https on port 443".into());
    }
    let host = url.host_str().ok_or("no host")?.to_string();
    let found: Vec<_> = tokio::net::lookup_host((host.as_str(), 443))
        .await
        .map_err(|_| "its host is not found".to_string())?
        .collect();
    let Some(target) = found.iter().find(|address| public(address.ip())) else {
        return Err("its host is not on the public internet".into());
    };
    if found.iter().any(|address| !public(address.ip())) {
        return Err("its host is not on the public internet".into());
    }
    let tcp = TcpStream::connect(target)
        .await
        .map_err(|_| "it could not be reached".to_string())?;
    let name = ServerName::try_from(host.clone()).map_err(|_| "a bad host name".to_string())?;
    let tls = connector()
        .connect(name, tcp)
        .await
        .map_err(|_| "its TLS failed".to_string())?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|_| "HTTP failed".to_string())?;
    tokio::spawn(connection);
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let request = hyper::Request::get(path)
        .header(hyper::header::HOST, host)
        .header(hyper::header::ACCEPT, "application/json")
        .header(
            hyper::header::USER_AGENT,
            concat!("ondaero-hub/", env!("CARGO_PKG_VERSION")),
        )
        .body(Empty::<Bytes>::new())
        .map_err(|_| "a bad request".to_string())?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| "HTTP failed".to_string())?;
    if response.status() != hyper::StatusCode::OK {
        return Err(format!("it answered {}", response.status().as_u16()));
    }
    let body = Limited::new(response.into_body(), LIMIT)
        .collect()
        .await
        .map_err(|_| "its document is too big".to_string())?
        .to_bytes();
    serde_json::from_slice(&body).map_err(|_| "its document is not JSON".to_string())
}

#[cfg(test)]
mod tests {
    use super::public;

    #[test]
    fn only_public_addresses() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.5",
            "172.16.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.0.1",
            "0.0.0.0",
            "64:ff9b::a00:1",
            "2002:7f00:1::1",
        ] {
            assert!(!public(private.parse().unwrap()), "{private}");
        }
        for open in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(public(open.parse().unwrap()), "{open}");
        }
    }
}
