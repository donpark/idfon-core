//! How the daemon reaches a peer right now (`peer.status` `path`), for
//! callers that weigh relay cost: the apps' automatic downloads take a smaller
//! budget when a sender is only reachable through a relay.
//!
//! The answer comes from iroh's own record of the remote (`remote_info`) on
//! the requesting identity's endpoint: which of the peer's transport
//! addresses are in an open path now. A picture's blob is fetched from the
//! ticket's provider, which is the sender's identity endpoint (blobs ride the
//! identity endpoint, `blob.rs`), so the path to the sender's endpoints is
//! the path the download would take.
//!
//! Limits, by design on the safe side:
//! - A snapshot, not a watcher: a path can open or close right after.
//! - Without a recent connection iroh forgets the remote, and an idle one has
//!   no open path: both read `unknown`, never a guess.
//! - A multi-device peer is `direct` when any of its endpoints has an open
//!   direct path, since the sending device is not known here.

use std::time::Duration;

use iroh::endpoint::TransportAddrUsage;
use iroh::{Endpoint, EndpointId, TransportAddr};

/// One peer's path from here, as `peer.status` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerPath {
    /// An open path over IP (hole punched, or on the same network).
    Direct,
    /// Open only through a relay server.
    Relay,
    /// No open path known (no recent connection, or no transport yet).
    Unknown,
}

impl PeerPath {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relay => "relay",
            Self::Unknown => "unknown",
        }
    }
}

/// What kind of transport address an open path uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddrKind {
    Ip,
    Relay,
    Other,
}

/// The path from the peer's known addresses and whether each is in use: any
/// open IP path wins, then an open relay path; nothing open is `Unknown`.
pub(crate) fn classify(addrs: impl IntoIterator<Item = (AddrKind, bool)>) -> PeerPath {
    let mut relay = false;
    for (kind, active) in addrs {
        if !active {
            continue;
        }
        match kind {
            AddrKind::Ip => return PeerPath::Direct,
            AddrKind::Relay => relay = true,
            AddrKind::Other => {}
        }
    }
    if relay {
        PeerPath::Relay
    } else {
        PeerPath::Unknown
    }
}

/// Asks `endpoint` about each of `endpoint_ids` (unparsable ids are skipped),
/// each answer bounded so a busy socket actor can't stall the request.
pub(crate) async fn lookup(endpoint: &Endpoint, endpoint_ids: &[String]) -> PeerPath {
    let mut addrs = Vec::new();
    for id in endpoint_ids.iter().filter_map(|id| id.parse::<EndpointId>().ok()) {
        let Ok(Some(info)) = tokio::time::timeout(Duration::from_millis(500), endpoint.remote_info(id)).await else {
            continue;
        };
        addrs.extend(info.addrs().map(|addr| {
            let kind = match addr.addr() {
                TransportAddr::Ip(_) => AddrKind::Ip,
                TransportAddr::Relay(_) => AddrKind::Relay,
                _ => AddrKind::Other,
            };
            (kind, matches!(addr.usage(), TransportAddrUsage::Active))
        }));
    }
    classify(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_ip_path_is_direct_even_beside_a_relay() {
        let path = classify([(AddrKind::Relay, true), (AddrKind::Ip, true)]);
        assert_eq!(path, PeerPath::Direct);
    }

    #[test]
    fn only_a_relay_open_is_relay() {
        let path = classify([(AddrKind::Ip, false), (AddrKind::Relay, true)]);
        assert_eq!(path, PeerPath::Relay);
    }

    #[test]
    fn nothing_open_is_unknown_not_a_guess() {
        assert_eq!(classify([]), PeerPath::Unknown);
        assert_eq!(
            classify([(AddrKind::Ip, false), (AddrKind::Relay, false)]),
            PeerPath::Unknown
        );
        assert_eq!(classify([(AddrKind::Other, true)]), PeerPath::Unknown);
    }

    #[test]
    fn names_on_the_wire() {
        assert_eq!(PeerPath::Direct.as_str(), "direct");
        assert_eq!(PeerPath::Relay.as_str(), "relay");
        assert_eq!(PeerPath::Unknown.as_str(), "unknown");
    }

    const ALPN: &[u8] = b"idfon-test/peer-path/0";

    /// Connects `client` to `server` at `addr`; returns the dialed connection.
    async fn connect(
        client: &Endpoint,
        server: &Endpoint,
        addr: iroh::EndpointAddr,
    ) -> (iroh::endpoint::Connection, iroh::endpoint::Connection) {
        let accept = async { server.accept().await.expect("incoming").await.expect("accepted") };
        let (dialed, accepted) = tokio::join!(client.connect(addr, ALPN), accept);
        (dialed.expect("connected"), accepted)
    }

    /// Polls `lookup` until it reads `want` (paths open a moment after the
    /// handshake), returning the last answer.
    async fn settle(client: &Endpoint, id: &str, want: PeerPath) -> PeerPath {
        let mut path = PeerPath::Unknown;
        for _ in 0..60 {
            path = lookup(client, &[id.to_string()]).await;
            if path == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        path
    }

    /// Plain iroh, on this Mac only, as every test.
    #[expect(clippy::disallowed_methods, reason = "any iroh connection has a path to read")]
    fn plain() -> iroh::endpoint::Builder {
        idfon_core::relay::loopback_only(Endpoint::builder(iroh::endpoint::presets::Minimal))
    }

    /// A loopback pair with no relay: direct. A stranger iroh never met, and
    /// an id that doesn't parse, read unknown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_loopback_connection_reads_direct_and_a_stranger_unknown() {
        let bind = || {
            plain()
                .relay_mode(iroh::RelayMode::Disabled)
                .alpns(vec![ALPN.to_vec()])
                .bind()
        };
        let (client, server) = (bind().await.unwrap(), bind().await.unwrap());
        let port = server.bound_sockets()[0].port();
        let addr = iroh::EndpointAddr::new(server.id()).with_ip_addr((std::net::Ipv4Addr::LOCALHOST, port).into());
        let (_dialed, _accepted) = connect(&client, &server, addr).await;
        let path = settle(&client, &server.id().to_string(), PeerPath::Direct).await;
        assert_eq!(path, PeerPath::Direct);
        let stranger = iroh::SecretKey::generate().public().to_string();
        assert_eq!(
            lookup(&client, &[stranger, "not-an-id".into()]).await,
            PeerPath::Unknown
        );
    }

    /// Two relay-only endpoints through a local relay: relay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_only_connection_reads_relay() {
        let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let bind = || {
            plain()
                .relay_mode(iroh::RelayMode::Custom(map.clone()))
                .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
                .clear_ip_transports()
                .alpns(vec![ALPN.to_vec()])
                .bind()
        };
        let (client, server) = (bind().await.unwrap(), bind().await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), server.online())
            .await
            .expect("relay online");
        let (_dialed, _accepted) = connect(&client, &server, server.addr()).await;
        let path = settle(&client, &server.id().to_string(), PeerPath::Relay).await;
        assert_eq!(path, PeerPath::Relay);
    }
}
