//! The direct-path gate against real iroh connections through a local relay
//! (security review H10, idfon-home docs/ip-exposure.md): a remote outside the
//! allow list never gets a direct path, mutual contacts do, and allowing a
//! remote mid-connection upgrades its connection.
//!
//! On loopback an ungated pair goes direct in well under a second, so a pair
//! still relayed after `OBSERVE` shows the gate held.
#![cfg(feature = "relay-gate")]

use std::{sync::Arc, time::Duration};

use idfon_core::affinity::{self, Paths};
use idfon_core::direct_gate::DirectGate;
use iroh::{
    endpoint::{presets, Connection},
    tls::CaTlsConfig,
    Endpoint, EndpointAddr, RelayMap, RelayMode,
};

const ALPN: &[u8] = b"idfon-test/direct-gate/0";
const OBSERVE: Duration = Duration::from_secs(3);
const UPGRADE: Duration = Duration::from_secs(15);

async fn endpoint(map: &RelayMap, gate: Option<&Arc<DirectGate>>) -> Endpoint {
    let mut builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(map.clone()))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .alpns(vec![ALPN.to_vec()]);
    if let Some(gate) = gate {
        builder = gate.attach(builder);
    }
    let endpoint = builder.bind().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .expect("relay online");
    endpoint
}

/// The relay URL only, as an IP-less card carries.
fn card(endpoint: &Endpoint) -> EndpointAddr {
    let mut addr = endpoint.addr();
    addr.addrs.retain(|addr| addr.is_relay());
    addr
}

async fn connect(
    client: &Endpoint,
    server: &Endpoint,
    addr: EndpointAddr,
) -> (Connection, Connection) {
    let accept = async {
        server
            .accept()
            .await
            .expect("incoming")
            .await
            .expect("accepted")
    };
    let (dialed, accepted) = tokio::join!(client.connect(addr, ALPN), accept);
    (dialed.expect("connected"), accepted)
}

async fn assert_relayed(conns: [&Connection; 2], why: &str) {
    assert_eq!(
        affinity::wait(conns[0], &Paths::Direct, OBSERVE).await,
        None,
        "{why}"
    );
    for conn in conns {
        assert!(conn.paths().iter().all(|path| !path.is_ip()), "{why}");
    }
}

#[tokio::test]
async fn a_stranger_stays_on_the_relay() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let gate = DirectGate::new();
    let me = endpoint(&map, Some(&gate)).await;
    // A stock endpoint: holepunches as soon as it learns an address.
    let stranger = endpoint(&map, None).await;
    let (dialed, accepted) = connect(&stranger, &me, card(&me)).await;
    assert!(accepted.is_relay_only());
    assert_relayed(
        [&dialed, &accepted],
        "a stranger who dialed us got a direct path",
    )
    .await;
}

#[tokio::test]
async fn we_dial_a_stranger_through_the_relay_only() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let gate = DirectGate::new();
    let me = endpoint(&map, Some(&gate)).await;
    let stranger = endpoint(&map, None).await;
    // The stranger's full address, IPs included: we must not send to them.
    let addr = stranger.addr();
    assert!(
        addr.ip_addrs().next().is_some(),
        "stranger has IP addresses"
    );
    let (dialed, accepted) = connect(&me, &stranger, addr).await;
    assert!(dialed.is_relay_only());
    assert_relayed(
        [&dialed, &accepted],
        "a stranger we dialed got a direct path",
    )
    .await;
}

#[tokio::test]
async fn mutual_contacts_go_direct() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (alice_gate, bob_gate) = (DirectGate::new(), DirectGate::new());
    let alice = endpoint(&map, Some(&alice_gate)).await;
    let bob = endpoint(&map, Some(&bob_gate)).await;
    alice_gate.set_allowed([bob.id()]);
    bob_gate.set_allowed([alice.id()]);
    let (dialed, _accepted) = connect(&bob, &alice, card(&alice)).await;
    assert!(!dialed.is_relay_only());
    assert!(
        affinity::wait(&dialed, &Paths::Direct, UPGRADE)
            .await
            .is_some(),
        "mutual contacts stayed on the relay"
    );
}

#[tokio::test]
async fn allowing_a_remote_mid_connection_goes_direct() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (alice_gate, bob_gate) = (DirectGate::new(), DirectGate::new());
    let alice = endpoint(&map, Some(&alice_gate)).await;
    let bob = endpoint(&map, Some(&bob_gate)).await;
    // Bob added Alice; Alice hasn't accepted Bob yet.
    bob_gate.set_allowed([alice.id()]);
    let (dialed, accepted) = connect(&bob, &alice, card(&alice)).await;
    assert_relayed(
        [&dialed, &accepted],
        "direct path before Alice accepted Bob",
    )
    .await;

    alice_gate.set_allowed([bob.id()]);
    assert!(!accepted.is_relay_only());
    assert!(
        affinity::wait(&dialed, &Paths::Direct, UPGRADE)
            .await
            .is_some(),
        "accepting mid-connection did not go direct"
    );
}
