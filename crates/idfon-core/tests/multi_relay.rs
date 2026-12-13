//! Several relays and no lookup service (docs/relay-config.md, "Several
//! relays"). `relay::RelayLookup` answers every endpoint id with every relay
//! in the map, and iroh sends a dial's first packets to every address it
//! knows for the peer, so they reach the peer through its home relay (or any
//! relay it is connected to), and the connection stays there.
//!
//! Each endpoint here has only its home relay in its map, so its home is
//! fixed, and `relay_map_only` off, so it may still send through the others
//! (tests only: every app endpoint keeps it on). In the apps every relay is in
//! the map and the closest becomes home; the dial is the same.

use std::time::Duration;

use idfon_core::relay::RelayLookup;
use iroh::{
    endpoint::Connection, tls::CaTlsConfig, Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, TransportAddr,
    Watcher,
};
use iroh_relay::server::Server;

const ALPN: &[u8] = b"idfon-test/multi-relay/0";

struct Relay {
    map: RelayMap,
    url: RelayUrl,
    server: Server,
}

async fn relay() -> Relay {
    let (map, url, server) = iroh::test_utils::run_relay_server().await.unwrap();
    Relay { map, url, server }
}

/// A relay host that takes TCP connections and never answers (hung, not down).
fn hung_relay() -> (RelayUrl, std::net::TcpListener) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap()).parse().unwrap();
    (url, listener)
}

/// A relay-only endpoint homed on `home`, whose lookup answers every id with
/// `all`, serving [`ALPN`] (reads each uni stream to its end).
async fn endpoint(home: &Relay, all: &[&RelayUrl]) -> Endpoint {
    let all = RelayMap::from_iter(all.iter().map(|url| RelayConfig::from((*url).clone())));
    let endpoint = idfon_core::tls::builder()
        .relay_mode(RelayMode::Custom(home.map.clone()))
        .relay_map_only(false)
        .address_lookup(RelayLookup::new(&all))
        .clear_ip_transports()
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .expect("online");
    assert_eq!(home_of(&endpoint), Some(home.url.clone()));
    let accept = endpoint.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accept.accept().await {
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                while let Ok(mut recv) = conn.accept_uni().await {
                    let _ = recv.read_to_end(64).await;
                }
            });
        }
    });
    endpoint
}

fn home_of(endpoint: &Endpoint) -> Option<RelayUrl> {
    endpoint.addr().relay_urls().next().cloned()
}

/// Dials `peer` by id alone, as a live ticket or a card does.
async fn dial(from: &Endpoint, peer: &Endpoint, limit: Duration) -> Connection {
    tokio::time::timeout(limit, from.connect(peer.id(), ALPN))
        .await
        .expect("dial timed out")
        .expect("dial")
}

/// Sends a stream and waits until the peer has read all of it.
async fn round_trip(conn: &Connection) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut send = conn.open_uni().await.unwrap();
        send.write_all(b"hello").await.unwrap();
        send.finish().unwrap();
        send.stopped().await.unwrap();
    })
    .await
    .expect("round trip timed out");
}

fn selected_relay(conn: &Connection) -> Option<RelayUrl> {
    conn.paths()
        .iter()
        .find(|path| path.is_selected())
        .and_then(|path| match path.remote_addr() {
            TransportAddr::Relay(url) => Some(url.clone()),
            _ => None,
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dial_by_id_meets_the_peer_on_its_home_relay() {
    let (r1, r2) = (relay().await, relay().await);
    let all = [&r1.url, &r2.url];
    let client = endpoint(&r1, &all).await;
    let server = endpoint(&r2, &all).await;

    let conn = dial(&client, &server, Duration::from_secs(10)).await;
    round_trip(&conn).await;
    assert_eq!(selected_relay(&conn), Some(r2.url.clone()));
    client.close().await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_relay_in_the_lookup_delays_no_dial() {
    let (r1, r2) = (relay().await, relay().await);
    let (hung, _hold) = hung_relay();
    let all = [&r1.url, &r2.url, &hung];
    let client = endpoint(&r1, &all).await;
    let server = endpoint(&r2, &all).await;

    for _ in 0..3 {
        let conn = dial(&client, &server, Duration::from_secs(2)).await;
        round_trip(&conn).await;
        conn.close(0u32.into(), b"done");
    }
    client.close().await;
    server.close().await;
}

/// A relay's death leaves its endpoints homed on it until their next net
/// report (iroh runs one every 20-26 s; 43-44 s to move, measured), and dials
/// by id can't reach them meanwhile: nothing re-homes on relay loss itself.
/// After the report they are homed on the next closest relay and new dials
/// find them there. Here adding the fallback relay to the map runs that report
/// at once. Connections open through the dead relay don't move (iroh opens no
/// relay path on an existing connection): they close at their idle timeout.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_relays_endpoints_move_at_their_next_net_report() {
    let (r1, r2) = (relay().await, relay().await);
    let all = [&r1.url, &r2.url];
    let client = endpoint(&r1, &all).await;
    let server = endpoint(&r2, &all).await;
    let conn = dial(&client, &server, Duration::from_secs(10)).await;
    assert_eq!(selected_relay(&conn), Some(r2.url.clone()));
    conn.close(0u32.into(), b"done");

    r2.server.shutdown().await.unwrap();
    let unreachable = tokio::time::timeout(Duration::from_secs(3), client.connect(server.id(), ALPN)).await;
    assert!(
        !matches!(unreachable, Ok(Ok(_))),
        "reached the server with its home relay dead"
    );

    let fallback = r1.map.get(&r1.url).expect("r1 config");
    server.insert_relay(r1.url.clone(), fallback).await;
    let mut addr = server.watch_addr();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !addr.get().relay_urls().any(|url| *url == r1.url) {
            addr.updated().await.unwrap();
        }
    })
    .await
    .expect("server moved home to r1");

    let conn = dial(&client, &server, Duration::from_secs(10)).await;
    round_trip(&conn).await;
    assert_eq!(selected_relay(&conn), Some(r1.url.clone()));
    client.close().await;
    server.close().await;
}
