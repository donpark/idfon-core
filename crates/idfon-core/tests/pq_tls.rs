//! Key exchange negotiated by real iroh connections over loopback: idfon
//! endpoints agree on hybrid X25519MLKEM768 and fall back to X25519 with a
//! peer that has no ML-KEM (iroh's ring default; older idfon builds), unless
//! `tls.key_exchange` requires hybrid.

use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use idfon_core::tls::{builder_with, is_post_quantum, negotiated_group, KeyExchange};
use iroh::{
    endpoint::{presets, Builder, ConnectError, Connection},
    Endpoint, EndpointAddr, RelayMode,
};
use rustls::NamedGroup;

const ALPN: &[u8] = b"idfon-test/pq-tls/0";

async fn bind(builder: Builder) -> Endpoint {
    builder
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap()
}

fn idfon() -> Builder {
    builder_with(KeyExchange::PreferHybrid)
}

fn requiring_hybrid() -> Builder {
    builder_with(KeyExchange::RequireHybrid)
}

fn ring_only() -> Builder {
    Endpoint::builder(presets::Minimal)
}

fn group(conn: &Connection) -> Option<NamedGroup> {
    let group = negotiated_group(conn)?;
    assert_eq!(is_post_quantum(group), group == NamedGroup::X25519MLKEM768, "{group:?}");
    Some(group)
}

fn addr(server: &Endpoint) -> EndpointAddr {
    let port = server.bound_sockets()[0].port();
    EndpointAddr::new(server.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into())
}

/// The group each side negotiated when `client` dials `server`.
async fn negotiated(client: Builder, server: Builder) -> (Option<NamedGroup>, Option<NamedGroup>) {
    let (client, server) = (bind(client).await, bind(server).await);
    let accept = async { server.accept().await.expect("incoming").await.expect("accepted") };
    let (dialed, accepted) = tokio::join!(client.connect(addr(&server), ALPN), accept);
    (group(&dialed.expect("connected")), group(&accepted))
}

/// `client` dials `server`, which accepts whatever arrives; how the dial
/// ended and how long it took. A dial still waiting after 20 s counts as
/// hung (iroh's idle timeout is longer).
async fn dial(client: Builder, server: Builder) -> (Option<Result<Connection, ConnectError>>, Duration) {
    let (client, server) = (bind(client).await, bind(server).await);
    let accepting = server.clone();
    let acceptor = tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            let _ = incoming.await;
        }
    });
    let started = Instant::now();
    let dialed = tokio::time::timeout(Duration::from_secs(20), client.connect(addr(&server), ALPN))
        .await
        .ok();
    let took = started.elapsed();
    acceptor.abort();
    (dialed, took)
}

#[tokio::test]
async fn idfon_endpoints_agree_on_hybrid_post_quantum() {
    let hybrid = Some(NamedGroup::X25519MLKEM768);
    assert_eq!(negotiated(idfon(), idfon()).await, (hybrid, hybrid));
}

#[tokio::test]
async fn peers_without_ml_kem_fall_back_to_x25519() {
    let x25519 = Some(NamedGroup::X25519);
    assert_eq!(negotiated(idfon(), ring_only()).await, (x25519, x25519));
    assert_eq!(negotiated(ring_only(), idfon()).await, (x25519, x25519));
}

#[tokio::test]
async fn requiring_hybrid_agrees_with_idfon_endpoints() {
    let hybrid = Some(NamedGroup::X25519MLKEM768);
    assert_eq!(negotiated(requiring_hybrid(), idfon()).await, (hybrid, hybrid));
    assert_eq!(negotiated(idfon(), requiring_hybrid()).await, (hybrid, hybrid));
}

/// Requiring hybrid refuses a peer without ML-KEM in either direction, at
/// once. The hybrid-only ClientHello spans two QUIC Initials, and a server
/// that rejected one never sent CONNECTION_CLOSE, so the dial hung until its
/// idle timeout (n0-computer/noq#892; fixed in our noq fork).
#[tokio::test]
async fn requiring_hybrid_refuses_peers_without_ml_kem_promptly() {
    for (name, client, server) in [
        ("requiring client, ring server", requiring_hybrid(), ring_only()),
        ("ring client, requiring server", ring_only(), requiring_hybrid()),
    ] {
        let (dialed, took) = dial(client, server).await;
        let dialed = dialed.unwrap_or_else(|| panic!("{name}: the dial hung"));
        assert!(dialed.is_err(), "{name}: connected without ML-KEM");
        assert!(took < Duration::from_secs(5), "{name}: refused only after {took:?}");
    }
}
