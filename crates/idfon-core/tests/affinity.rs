//! Stream affinity against real iroh connections: a direct (loopback) pair
//! and a relay-only pair through a local relay.

use std::{net::Ipv4Addr, time::Duration};

use idfon_core::affinity::{self, NoPath, Paths, Pin, NO_ALLOWED_PATH};
use iroh::{
    endpoint::{presets, Builder, Connection},
    tls::CaTlsConfig,
    Endpoint, EndpointAddr, RelayMap, RelayMode, RelayUrl,
};

const ALPN: &[u8] = b"idfon-test/affinity/0";

/// Plain iroh, not idfon's builder: on this Mac only, as every test.
#[expect(clippy::disallowed_methods, reason = "plain iroh is what this tests")]
fn plain() -> Builder {
    idfon_core::relay::loopback_only(Endpoint::builder(presets::Minimal))
}

/// Connects two endpoints over loopback with no relay: only direct paths.
async fn direct_pair() -> (Endpoint, Endpoint, Connection, Connection) {
    let bind = || {
        plain()
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
    };
    let (client, server) = (bind().await.unwrap(), bind().await.unwrap());
    let port = server.bound_sockets()[0].port();
    let addr = EndpointAddr::new(server.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
    connect(client, server, addr).await
}

/// Connects two relay-only endpoints through the local relay: only a relay path.
async fn relay_pair(map: &RelayMap) -> (Endpoint, Endpoint, Connection, Connection) {
    let bind = || {
        plain()
            .relay_mode(RelayMode::Custom(map.clone()))
            .ca_tls_config(CaTlsConfig::insecure_skip_verify())
            .clear_ip_transports()
            .alpns(vec![ALPN.to_vec()])
            .bind()
    };
    let (client, server) = (bind().await.unwrap(), bind().await.unwrap());
    tokio::time::timeout(Duration::from_secs(10), server.online())
        .await
        .expect("relay online");
    let addr = server.addr();
    assert!(addr.ip_addrs().next().is_none(), "relay-only: no direct address");
    connect(client, server, addr).await
}

async fn connect(
    client: Endpoint,
    server: Endpoint,
    addr: EndpointAddr,
) -> (Endpoint, Endpoint, Connection, Connection) {
    let accept = async { server.accept().await.expect("incoming").await.expect("accepted") };
    let (dialed, accepted) = tokio::join!(client.connect(addr, ALPN), accept);
    (client, server, dialed.expect("connected"), accepted)
}

fn except(url: &RelayUrl) -> Paths {
    Paths::DirectOrRelayExcept(vec![url.clone()].into())
}

#[tokio::test]
async fn direct_paths_are_allowed_everywhere() {
    let (_client, _server, conn, _accepted) = direct_pair().await;
    let direct = affinity::wait(&conn, &Paths::Direct, Duration::from_secs(5)).await;
    assert!(direct.is_some(), "a loopback pair has a direct path");
    assert_eq!(affinity::pick(&conn, &Paths::DirectOrPrivateRelay), direct);
}

#[tokio::test]
async fn relay_paths_follow_the_excluded_list() {
    let (map, url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_client, _server, conn, _accepted) = relay_pair(&map).await;
    // The local relay is not one of n0's public relays: allowed under auto.
    assert!(affinity::pick(&conn, &Paths::DirectOrPrivateRelay).is_some());
    // Listed as excluded (as n0's relays are under auto), it is not.
    assert_eq!(affinity::pick(&conn, &except(&url)), None);
    assert_eq!(affinity::pick(&conn, &Paths::Direct), None);
    assert_eq!(
        affinity::wait(&conn, &Paths::Direct, Duration::from_millis(300)).await,
        None
    );
}

/// Ours count by name: a relay added since this build must not carry file
/// data either.
#[test]
fn shared_relays_are_ours_and_the_n0_defaults() {
    let shared = |url: &str| affinity::is_shared_relay(&url.parse().unwrap());
    assert!(affinity::IDFON_RELAYS.iter().all(|url| shared(url)));
    assert!(shared("https://sjc.relay.idfon.net"), "not built in");
    let n0: Vec<RelayUrl> = iroh::defaults::prod::default_relay_map().urls();
    assert!(!n0.is_empty() && n0.iter().all(affinity::is_shared_relay));
    for private in [
        "https://relay.corp:8443",
        "https://myrelay.idfon.net",
        "https://relay.idfon.net.corp",
    ] {
        assert!(!shared(private), "{private}");
    }
}

/// A stream attached with no allowed path is refused, untouched; the
/// caller resets it, and the peer sees `NO_ALLOWED_PATH`.
#[tokio::test]
async fn attach_without_an_allowed_path_is_refused() {
    let (map, url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_client, _server, conn, accepted) = relay_pair(&map).await;
    let pin = Pin::new(conn.clone(), except(&url), Duration::from_secs(1));
    let mut send = conn.open_uni().await.unwrap();
    let started = tokio::time::Instant::now();
    assert_eq!(pin.attach(&send, Duration::from_millis(300)).await, Err(NoPath));
    assert!(started.elapsed() >= Duration::from_millis(300), "waited for a path");
    send.write_all(b"x").await.unwrap();
    send.reset(NO_ALLOWED_PATH).unwrap();
    let mut recv = accepted.accept_uni().await.unwrap();
    let error = recv.read_to_end(16).await.unwrap_err();
    assert!(
        error.to_string().contains(&format!("{}", NO_ALLOWED_PATH.into_inner())),
        "{error}"
    );
}

/// An attached stream on an allowed path delivers all its data.
#[tokio::test]
async fn attached_stream_delivers_on_an_allowed_relay() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_client, _server, conn, accepted) = relay_pair(&map).await;
    let pin = Pin::new(conn.clone(), Paths::DirectOrPrivateRelay, Duration::from_secs(1));
    let mut send = conn.open_uni().await.unwrap();
    pin.attach(&send, Duration::from_secs(5)).await.unwrap();
    assert!(pin.current().is_some());
    let data = vec![0xa5u8; 256 * 1024];
    send.write_all(&data).await.unwrap();
    send.finish().unwrap();
    let mut recv = accepted.accept_uni().await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(10), recv.read_to_end(data.len()))
        .await
        .expect("delivered in time")
        .unwrap();
    assert_eq!(got.len(), data.len());
    send.stopped().await.ok();
}

/// A stream stuck to a path that cannot carry it stalls: nothing arrives.
/// (Guards the premise the policy rests on.)
#[tokio::test]
async fn blocked_stream_sends_nothing() {
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let (_client, _server, conn, accepted) = relay_pair(&map).await;
    let mut send = conn.open_uni().await.unwrap();
    send.set_affinity(noq_proto::StreamAffinity::Block).unwrap();
    send.write_all(b"held").await.unwrap();
    let accept = tokio::time::timeout(Duration::from_millis(500), accepted.accept_uni()).await;
    assert!(accept.is_err(), "a blocked stream's data must not reach the peer");
    send.set_affinity(noq_proto::StreamAffinity::Any).unwrap();
    send.finish().unwrap();
    let mut recv = accepted.accept_uni().await.unwrap();
    assert_eq!(recv.read_to_end(16).await.unwrap(), b"held");
}
