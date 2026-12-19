// SPDX-License-Identifier: GPL-3.0-or-later
//! Listening: TCP (plain or TLS with the hub's own certificate) carrying HTTP/1.1 and WebSocket upgrades.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use crate::http::{ClientIp, Peer};

/// A TCP listener on `port` of `host`, or of every address (IPv6 and IPv4 both, where the system has IPv6).
pub fn listen(host: Option<IpAddr>, port: u16) -> io::Result<TcpListener> {
    let bind = |address: SocketAddr, dual: bool| -> io::Result<TcpListener> {
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
        if dual {
            socket.set_only_v6(false)?;
        }
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        TcpListener::from_std(socket.into())
    };
    match host {
        Some(host) => bind(SocketAddr::new(host, port), false),
        None => bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port), true)
            .or_else(|_| bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port), false)),
    }
}

/// Serves `router` on every connection `listener` takes, through TLS if `tls` is given.
pub async fn serve(listener: TcpListener, tls: Option<Arc<rustls::ServerConfig>>, router: Router) {
    serve_with(listener, tls, router, None).await
}

/// As `serve`, and with `proxies` (a cloud hub's) each request also carries its client's address (`ClientIp`): the
/// peer's, or behind one of these proxies the one its `X-Forwarded-For` names.
pub async fn serve_with(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    router: Router,
    proxies: Option<Arc<Vec<Cidr>>>,
) {
    let acceptor = tls.map(TlsAcceptor::from);
    loop {
        let (stream, address) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // Out of file descriptors and the like: wait a little rather than spin.
                tracing::warn!("accept: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let acceptor = acceptor.clone();
        let proxies = proxies.clone();
        tokio::spawn(async move {
            let peer = Peer(SocketAddr::new(address.ip().to_canonical(), address.port()));
            match acceptor {
                Some(acceptor) => {
                    let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
                    else {
                        return;
                    };
                    connection(TokioIo::new(stream), router, peer, proxies).await;
                }
                None => connection(TokioIo::new(stream), router, peer, proxies).await,
            }
        });
    }
}

/// Requests being answered.
static BUSY: AtomicUsize = AtomicUsize::new(0);

struct Busy;

impl Busy {
    fn new() -> Busy {
        BUSY.fetch_add(1, Ordering::Relaxed);
        Busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Waits until what is being answered is, but not longer than `most` (and a moment for the last bytes to go out).
pub async fn finish(most: Duration) {
    let until = tokio::time::Instant::now() + most;
    tokio::time::sleep(Duration::from_millis(300)).await;
    while BUSY.load(Ordering::Relaxed) > 0 && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn connection<I>(io: I, router: Router, peer: Peer, proxies: Option<Arc<Vec<Cidr>>>)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |mut request: hyper::Request<Incoming>| {
        if let Some(proxies) = &proxies {
            let client = client_ip(peer.0.ip(), request.headers(), proxies);
            request.extensions_mut().insert(ClientIp(client));
        }
        request.extensions_mut().insert(peer);
        let busy = Busy::new();
        let answer = router.clone().oneshot(request.map(axum::body::Body::new));
        async move {
            let answer = answer.await;
            drop(busy);
            answer
        }
    });
    let served = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30))
        .serve_connection(io, service)
        .with_upgrades()
        .await;
    if let Err(error) = served {
        tracing::debug!("connection: {error}");
    }
}

/// The client behind `peer`: `peer` itself unless it is one of `proxies`; then `X-Forwarded-For` read from the right,
/// the first address that is not one of them (all of them proxies, or one unreadable: the last proxy seen).
pub fn client_ip(peer: IpAddr, headers: &hyper::HeaderMap, proxies: &[Cidr]) -> IpAddr {
    let peer = peer.to_canonical();
    let trusted = |address: IpAddr| proxies.iter().any(|range| range.contains(address));
    if !trusted(peer) {
        return peer;
    }
    let forwarded: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .collect();
    let mut last = peer;
    for hop in forwarded.iter().rev() {
        let Ok(address) = hop.trim().parse::<IpAddr>() else {
            return last;
        };
        let address = address.to_canonical();
        if !trusted(address) {
            return address;
        }
        last = address;
    }
    last
}

/// A range of addresses, `10.0.0.0/8` or `fd00::/8` (a plain address is a range of one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    bits: u8,
}

impl Cidr {
    pub fn parse(text: &str) -> Option<Cidr> {
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, Some(bits.parse::<u8>().ok()?)),
            None => (text, None),
        };
        let network: IpAddr = address.trim().parse().ok()?;
        let network = network.to_canonical();
        let most = if network.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(most);
        (bits <= most).then_some(Cidr { network, bits })
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        match (self.network, address.to_canonical()) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.bits)).unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cidr, client_ip};
    use crate::http::ClientIp;

    fn forwarded(values: &[&str]) -> hyper::HeaderMap {
        let mut headers = hyper::HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn the_client_is_believed_only_from_a_trusted_proxy() {
        let proxies = [Cidr::parse("10.0.0.0/8").unwrap(), Cidr::parse("fd00::/8").unwrap()];
        let ip = |text: &str| text.parse::<std::net::IpAddr>().unwrap();
        // Not from a proxy: the peer, whatever it says.
        let spoofed = forwarded(&["198.51.100.9"]);
        assert_eq!(client_ip(ip("203.0.113.5"), &spoofed, &proxies), ip("203.0.113.5"));
        assert_eq!(client_ip(ip("203.0.113.5"), &spoofed, &[]), ip("203.0.113.5"));
        // From a proxy: the first address from the right that is not a proxy (what the client put first is not
        // believed).
        let chain = forwarded(&["198.51.100.9, 203.0.113.7", "10.1.1.1"]);
        assert_eq!(client_ip(ip("10.0.0.2"), &chain, &proxies), ip("203.0.113.7"));
        assert_eq!(client_ip(ip("::ffff:10.0.0.2"), &chain, &proxies), ip("203.0.113.7"));
        assert_eq!(
            client_ip(ip("fd00::2"), &forwarded(&["2001:db8::1"]), &proxies),
            ip("2001:db8::1")
        );
        // Nothing forwarded, only proxies, or something unreadable: the last proxy.
        assert_eq!(client_ip(ip("10.0.0.2"), &forwarded(&[]), &proxies), ip("10.0.0.2"));
        assert_eq!(
            client_ip(ip("10.0.0.2"), &forwarded(&["10.9.9.9"]), &proxies),
            ip("10.9.9.9")
        );
        assert_eq!(
            client_ip(ip("10.0.0.2"), &forwarded(&["203.0.113.7, junk"]), &proxies),
            ip("10.0.0.2")
        );
    }

    #[test]
    fn ipv6_clients_are_counted_by_their_64() {
        let key = |text: &str| ClientIp(text.parse().unwrap()).key();
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff:ffff:ffff:ffff"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("2001:db8:1:2::1"), "2001:db8:1:2::/64");
        assert_eq!(key("203.0.113.7"), "203.0.113.7");
    }

    #[test]
    fn ranges() {
        let range = Cidr::parse("10.1.0.0/16").unwrap();
        assert!(range.contains("10.1.200.3".parse().unwrap()));
        assert!(range.contains("::ffff:10.1.0.9".parse().unwrap()));
        assert!(!range.contains("10.2.0.1".parse().unwrap()));
        assert!(!range.contains("fd00::1".parse().unwrap()));
        let one = Cidr::parse("192.0.2.7").unwrap();
        assert!(one.contains("192.0.2.7".parse().unwrap()));
        assert!(!one.contains("192.0.2.8".parse().unwrap()));
        let six = Cidr::parse("fd00::/8").unwrap();
        assert!(six.contains("fd12::1".parse().unwrap()));
        assert!(!six.contains("fe80::1".parse().unwrap()));
        assert!(
            Cidr::parse("0.0.0.0/0")
                .unwrap()
                .contains("203.0.113.1".parse().unwrap())
        );
        for wrong in ["10.0.0.0/33", "fd00::/129", "nothing", "10.0.0.0/x", ""] {
            assert!(Cidr::parse(wrong).is_none(), "{wrong}");
        }
    }
}
