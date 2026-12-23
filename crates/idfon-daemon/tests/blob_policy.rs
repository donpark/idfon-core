//! The blob provider's `bulk` path policy over a relay-only connection
//! (idfon-home docs/stream-affinity.md §3): an excluded relay (as n0's public
//! relays are under `auto`) carries no file data; an allowed one does; small
//! blobs are exempt.

use std::time::Duration;

use idfon_core::affinity::Paths;
use idfon_daemon::blob_serve::{PolicedBlobs, SMALL_BLOB_BYTES};
use iroh::{
    endpoint::{presets, Builder},
    protocol::Router,
    tls::CaTlsConfig,
    Endpoint, RelayMap, RelayMode, RelayUrl,
};
use iroh_blobs::{store::mem::MemStore, Hash, ALPN as BLOBS_ALPN};

const HOLD: Duration = Duration::from_millis(500);

/// Plain iroh, not idfon's builder: on this Mac only, as every test.
#[expect(clippy::disallowed_methods, reason = "plain iroh is what this tests")]
fn plain() -> Builder {
    idfon_core::relay::loopback_only(Endpoint::builder(presets::Minimal))
}

async fn relay_only(map: &RelayMap) -> Endpoint {
    plain()
        .relay_mode(RelayMode::Custom(map.clone()))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .clear_ip_transports()
        .bind()
        .await
        .unwrap()
}

/// Serves `size` bytes under `paths` and fetches them over the relay.
async fn fetch_through_relay(paths: impl FnOnce(&RelayUrl) -> Paths, size: usize) -> anyhow::Result<()> {
    let (map, url, _relay) = iroh::test_utils::run_relay_server().await?;
    let provider_store = MemStore::new();
    let hash: Hash = provider_store.blobs().add_slice(vec![0x42u8; size]).await?.hash;
    let provider = relay_only(&map).await;
    let _router = Router::builder(provider.clone())
        .accept(BLOBS_ALPN, PolicedBlobs::with_paths(&provider_store, paths(&url), HOLD))
        .spawn();
    tokio::time::timeout(Duration::from_secs(10), provider.online()).await?;

    let fetcher = relay_only(&map).await;
    let conn = fetcher.connect(provider.addr(), BLOBS_ALPN).await?;
    let fetcher_store = MemStore::new();
    tokio::time::timeout(Duration::from_secs(20), fetcher_store.remote().fetch(conn, hash)).await??;
    let got = fetcher_store.blobs().get_bytes(hash).await?;
    anyhow::ensure!(got.len() == size, "fetched {} of {size} bytes", got.len());
    Ok(())
}

fn excluded(url: &RelayUrl) -> Paths {
    Paths::DirectOrRelayExcept(vec![url.clone()].into())
}

#[tokio::test]
async fn large_blob_is_not_served_over_an_excluded_relay() {
    let started = tokio::time::Instant::now();
    let result = fetch_through_relay(excluded, 512 * 1024).await;
    assert!(result.is_err(), "the transfer must not run over an excluded relay");
    assert!(
        started.elapsed() >= HOLD,
        "the provider waited for an allowed path first"
    );
}

#[tokio::test]
async fn large_blob_is_served_over_an_allowed_relay() {
    fetch_through_relay(|_| Paths::direct_or_private_relay(), 512 * 1024)
        .await
        .unwrap();
}

#[tokio::test]
async fn small_blob_is_exempt() {
    fetch_through_relay(excluded, SMALL_BLOB_BYTES as usize).await.unwrap();
}

#[tokio::test]
async fn any_serves_over_any_relay() {
    fetch_through_relay(|_| Paths::Any, 512 * 1024).await.unwrap();
}

/// The policed provider keeps iroh-blobs' default reach: a peer's push (a
/// write into our store) is refused, as `BlobsProtocol` refused it. The
/// attacker is any peer that can dial the blob ALPN.
#[tokio::test]
async fn push_from_a_peer_is_refused() {
    use iroh_blobs::protocol::{ChunkRangesSeq, PushRequest};
    let (map, _url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let provider_store = MemStore::new();
    let provider = relay_only(&map).await;
    let _router = Router::builder(provider.clone())
        .accept(BLOBS_ALPN, PolicedBlobs::with_paths(&provider_store, Paths::Any, HOLD))
        .spawn();
    tokio::time::timeout(Duration::from_secs(10), provider.online())
        .await
        .unwrap();

    let pusher = relay_only(&map).await;
    let pusher_store = MemStore::new();
    let hash = pusher_store.blobs().add_slice(vec![7u8; 64 * 1024]).await.unwrap().hash;
    let conn = pusher.connect(provider.addr(), BLOBS_ALPN).await.unwrap();
    let push = pusher_store
        .remote()
        .execute_push(conn, PushRequest::new(hash, ChunkRangesSeq::all()));
    let _ = tokio::time::timeout(Duration::from_secs(5), push).await;
    let status = provider_store.blobs().status(hash).await.unwrap();
    assert!(
        matches!(status, iroh_blobs::api::proto::BlobStatus::NotFound),
        "a pushed blob must not land in the provider's store: {status:?}"
    );
}
