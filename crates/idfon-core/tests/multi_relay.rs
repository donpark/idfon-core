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

use idfon_core::{affinity::IDFON_RELAYS, relay::RelayLookup, relay_list::MAX_RELAYS};
use iroh::{
    endpoint::Connection, tls::CaTlsConfig, Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, TransportAddr,
    Watcher,
};
use iroh_relay::{server::Server, RelayQuicConfig};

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

/// A relay that doesn't run: nothing listens on `port`, over TCP or UDP.
fn stopped_relay(port: u16) -> RelayUrl {
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        "port {port}"
    );
    format!("https://127.0.0.1:{port}").parse().unwrap()
}

/// An endpoint as the apps bind it, with UDP on loopback: `map` is the relays
/// it may use and what its lookup answers, shared and not copied.
async fn app_endpoint(map: &RelayMap) -> Endpoint {
    let builder = idfon_core::tls::builder()
        .relay_mode(RelayMode::Custom(map.clone()))
        .address_lookup(RelayLookup::new(map))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify());
    idfon_core::relay::loopback_only(builder).bind().await.unwrap()
}

async fn homed_on(endpoint: &Endpoint, url: &RelayUrl) {
    let mut addr = endpoint.watch_addr();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !addr.get().relay_urls().any(|home| home == url) {
            addr.updated().await.unwrap();
        }
    })
    .await
    .expect("home relay");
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

/// What `relay_list` does with a relay it learns of: it adds it to the map the
/// running endpoints share. They reach peers homed there at once, with no
/// restart, and can settle there themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_added_while_running_is_used_without_a_restart() {
    let (r1, r2) = (relay().await, relay().await);
    let map = RelayMap::from_iter([r1.map.get(&r1.url).unwrap()]);
    let client = app_endpoint(&map).await;
    homed_on(&client, &r1.url).await;
    let server = endpoint(&r2, &[&r1.url, &r2.url]).await;

    let unknown = tokio::time::timeout(Duration::from_secs(2), client.connect(server.id(), ALPN)).await;
    assert!(!matches!(unknown, Ok(Ok(_))), "used a relay outside its map");

    map.insert(r2.url.clone(), r2.map.get(&r2.url).unwrap());
    let conn = dial(&client, &server, Duration::from_secs(5)).await;
    round_trip(&conn).await;
    assert_eq!(selected_relay(&conn), Some(r2.url.clone()));

    // It is in the shared map already; this only runs the next full net report
    // now (by itself: 46 s after a home died, measured, or within 5 minutes).
    r1.server.shutdown().await.unwrap();
    client.insert_relay(r2.url.clone(), r2.map.get(&r2.url).unwrap()).await;
    homed_on(&client, &r2.url).await;
    client.close().await;
    server.close().await;
}

/// A new relay is listed before it runs (the private repo's
/// `docs/relay-list.md`), and a forged DNS answer can list relays that were
/// never there. A full list of them, ahead of the running ones in the order
/// iroh asks in, must cost a start or a dial next to nothing, nor the
/// endpoint's public address, without which it finds few direct paths. Also
/// where UDP is blocked and iroh asks every relay over HTTPS before it picks a
/// home.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_list_of_stopped_relays_slows_nothing() {
    let mut running = Vec::new();
    for _ in IDFON_RELAYS {
        running.push(relay().await);
    }
    let home = running.last().unwrap();
    let all: Vec<_> = running.iter().map(|relay| &relay.url).collect();
    let server = endpoint(home, &all).await;
    for udp in [true, false] {
        let quic = |config: Option<RelayQuicConfig>| config.filter(|_| udp);
        let map = RelayMap::from_iter(running.iter().map(|relay| {
            let config = relay.map.get(&relay.url).unwrap();
            RelayConfig::new(relay.url.clone(), quic(config.quic.clone()))
        }));
        let first = map.urls::<Vec<_>>().remove(0);
        for port in 10..10 + (MAX_RELAYS - running.len()) as u16 {
            let url = stopped_relay(port);
            assert!(url < first, "{url} goes before the running ones");
            let config = RelayConfig::new(url.clone(), quic(Some(RelayQuicConfig::new(port))));
            map.insert(url, config.into());
        }
        assert_eq!(map.len(), MAX_RELAYS);

        let started = std::time::Instant::now();
        let client = app_endpoint(&map).await;
        let mut reports = client.net_report();
        let report = tokio::time::timeout(Duration::from_secs(10), reports.initialized())
            .await
            .expect("net report");
        let ready = started.elapsed();
        // Waiting for the stopped ones takes iroh 3 s.
        assert!(ready < Duration::from_millis(2_500), "udp {udp}: ready after {ready:?}");
        assert_eq!(report.global_v4.is_some(), udp, "public address, udp {udp}");
        let conn = dial(&client, &server, Duration::from_secs(2)).await;
        round_trip(&conn).await;
        client.close().await;
    }
    server.close().await;
}
