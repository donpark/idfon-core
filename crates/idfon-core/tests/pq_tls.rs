//! Key exchange negotiated by real iroh connections over loopback: idfon
//! endpoints agree on hybrid X25519MLKEM768 and fall back to X25519 with a
//! peer that has no ML-KEM (iroh's ring default; older idfon builds).

use std::net::Ipv4Addr;

use iroh::{
    endpoint::{presets, Builder, Connection},
    Endpoint, EndpointAddr, RelayMode,
};
use noq_proto::crypto::rustls::HandshakeData;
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
    idfon_core::tls::n0_builder()
}

fn ring_only() -> Builder {
    Endpoint::builder(presets::Minimal)
}

fn group(conn: &Connection) -> Option<NamedGroup> {
    conn.handshake_data()?.downcast::<HandshakeData>().ok()?.negotiated_key_exchange_group
}

/// The group each side negotiated when `client` dials `server`.
async fn negotiated(client: Builder, server: Builder) -> (Option<NamedGroup>, Option<NamedGroup>) {
    let (client, server) = (bind(client).await, bind(server).await);
    let port = server.bound_sockets()[0].port();
    let addr = EndpointAddr::new(server.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
    let accept = async { server.accept().await.expect("incoming").await.expect("accepted") };
    let (dialed, accepted) = tokio::join!(client.connect(addr, ALPN), accept);
    (group(&dialed.expect("connected")), group(&accepted))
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
