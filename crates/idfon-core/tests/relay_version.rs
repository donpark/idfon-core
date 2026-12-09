//! Every endpoint requires relay protocol v3 (`tls::builder`): a relay that
//! doesn't offer it (iroh-relay older than 1.6, or no `relay_urls`) is refused,
//! and one that does is used.

use std::{net::Ipv4Addr, time::Duration};

use idfon_core::tls::builder;
use iroh::{tls::CaTlsConfig, Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, Watcher};
use iroh_relay::server::{
    testing::self_signed_tls_certs_and_config, CertConfig, RelayConfig as RelayServerConfig, Server, ServerConfig,
    TlsConfig,
};

/// A local relay with no `relay_urls`: it offers only v1 and v2.
async fn relay_without_v3() -> (RelayMap, Server) {
    let (_certs, server_config) = self_signed_tls_certs_and_config();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let tls = TlsConfig::from_https_listener(listener, CertConfig::Manual { server_config }).unwrap();
    let mut relay = RelayServerConfig::new((Ipv4Addr::LOCALHOST, 0));
    relay.tls = Some(tls);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await.unwrap();
    let url: RelayUrl = format!("https://{}", server.https_addr().unwrap()).parse().unwrap();
    (RelayConfig::new(url, None).into(), server)
}

async fn bind(map: RelayMap) -> Endpoint {
    builder()
        .relay_mode(RelayMode::Custom(map))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .clear_address_lookup()
        .bind()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_without_v3_is_refused() {
    let (map, _relay) = relay_without_v3().await;
    let endpoint = bind(map).await;
    let mut status = endpoint.home_relay_status();
    let refused = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if status.get().iter().any(|relay| relay.is_protocol_incompatible()) {
                return;
            }
            status.updated().await.unwrap();
        }
    })
    .await;
    assert!(
        refused.is_ok(),
        "home relay status: {:?}",
        endpoint.home_relay_status().get()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_with_v3_is_used() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let endpoint = bind(map).await;
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .expect("relay online");
}
