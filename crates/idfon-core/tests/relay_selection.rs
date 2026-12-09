//! Endpoints use only the configured relays. They never send through a relay
//! outside the map (`tls::builder` sets `relay_map_only`), and every endpoint
//! id resolves to the configured relays (`relay::RelayLookup`), so a stale
//! address naming another relay (an old contact card's n0 relay) still
//! connects through ours.

use std::time::Duration;

use idfon_core::relay::{apply, RelayConfig};
use iroh::{tls::CaTlsConfig, Endpoint, EndpointAddr, RelayUrl, TransportAddr};

const ALPN: &[u8] = b"idfon-test/relay-selection/0";

/// Relay-only, so the relay is the only path.
async fn bind(relay: &RelayUrl) -> Endpoint {
    let config = RelayConfig {
        urls: Some(relay.to_string()),
        only: true,
        ..RelayConfig::default()
    };
    apply(idfon_core::tls::builder(), &config)
        .unwrap()
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap()
}

async fn serve(relay: &RelayUrl) -> Endpoint {
    let server = bind(relay).await;
    tokio::time::timeout(Duration::from_secs(10), server.online())
        .await
        .expect("online");
    let accept = server.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accept.accept().await {
            if let Ok(conn) = incoming.await {
                tokio::spawn(async move { conn.closed().await });
            }
        }
    });
    server
}

/// The address an old card holds: the peer's id and a relay that isn't ours.
fn stale_addr(server: &Endpoint, relay: &RelayUrl) -> EndpointAddr {
    EndpointAddr::from_parts(server.id(), [TransportAddr::Relay(relay.clone())])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_relay_address_connects_through_our_relay() {
    let (_ours_map, ours, _ours_guard) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_other_map, other, _other_guard) = iroh::test_utils::run_relay_server().await.unwrap();
    let server = serve(&ours).await;
    let client = bind(&ours).await;

    let conn = tokio::time::timeout(
        Duration::from_secs(10),
        client.connect(stale_addr(&server, &other), ALPN),
    )
    .await
    .expect("connect timed out")
    .expect("connect through our relay");
    conn.close(0u32.into(), b"done");
    client.close().await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_on_another_relay_is_never_reached_through_it() {
    let (_ours_map, ours, _ours_guard) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_other_map, other, _other_guard) = iroh::test_utils::run_relay_server().await.unwrap();
    let server = serve(&other).await;
    let client = bind(&ours).await;

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.connect(stale_addr(&server, &other), ALPN),
    )
    .await;
    assert!(
        !matches!(result, Ok(Ok(_))),
        "connected through a relay outside the map"
    );
    client.close().await;
    server.close().await;
}
