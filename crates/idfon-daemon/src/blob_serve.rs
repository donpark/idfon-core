//! The blob provider under the `bulk` path policy (idfon-home
//! `docs/stream-affinity.md` §3).
//!
//! iroh-blobs' own `BlobsProtocol` answers every request on whatever path
//! iroh picks. This runs the same per-stream handlers, but first sticks the
//! response stream to an allowed path ([`idfon_core::affinity`]): under the
//! default `auto`, a direct path or a relay other than the shared free ones
//! (ours, n0's: `affinity::shared_relays`). With
//! no allowed path, the response waits up to [`HOLD`] and then resets; the
//! fetcher's retry resumes from the ranges it already has.

use std::{sync::Arc, time::Duration};

use idfon_core::affinity::{Paths, Pin, NO_ALLOWED_PATH};
use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::{
    api::{proto::BlobStatus, Store},
    protocol::Request,
    provider::{self, events::EventSender, StreamPair},
};

/// Blobs up to this size skip the policy: holding a thumbnail for a direct
/// path costs more than relaying it.
pub const SMALL_BLOB_BYTES: u64 = 256 * 1024;

/// How long a response waits for an allowed path before it resets. Under the
/// fetcher's 30 s per-attempt timeout.
pub const HOLD: Duration = Duration::from_secs(15);

/// How long attached streams stay blocked after the last allowed path closes
/// before they reset (a Wi-Fi↔cellular switch usually finds a new direct
/// path well within this).
pub const GRACE: Duration = Duration::from_secs(10);

/// A `BLOBS_ALPN` protocol handler that applies the path policy.
#[derive(Debug, Clone)]
pub struct PolicedBlobs {
    store: Store,
    /// `None`: resolve the process's `bulk` policy per connection, so a
    /// changed setting applies to the next fetch.
    paths: Option<Paths>,
    hold: Duration,
}

impl PolicedBlobs {
    /// Serves `store` under the process's resolved `bulk` policy.
    pub fn new(store: &Store) -> Self {
        Self {
            store: store.clone(),
            paths: None,
            hold: HOLD,
        }
    }

    /// Serves `store` under a fixed policy and hold (tests).
    pub fn with_paths(store: &Store, paths: Paths, hold: Duration) -> Self {
        Self {
            store: store.clone(),
            paths: Some(paths),
            hold,
        }
    }

    /// Serves one connection until it closes.
    pub async fn serve(&self, conn: Connection) {
        let paths = self
            .paths
            .clone()
            .unwrap_or_else(|| Paths::for_bulk(idfon_core::relay::resolve().bulk()));
        serve_connection(conn, self.store.clone(), paths, self.hold).await;
    }
}

impl ProtocolHandler for PolicedBlobs {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        self.serve(conn).await;
        Ok(())
    }
}

async fn serve_connection(conn: Connection, store: Store, paths: Paths, hold: Duration) {
    // One pin per connection, shared by its streams: each stream task holds
    // it until its handler is done, because dropping the pin drops its clones
    // of the streams, and dropping a clone finishes the stream.
    let pin = Arc::new(Pin::new(conn.clone(), paths, GRACE));
    let connection_id = conn.stable_id() as u64;
    let peer = conn.remote_id().fmt_short().to_string();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let peer = peer.clone();
        let pin = pin.clone();
        let store = store.clone();
        tokio::spawn(async move {
            let mut pair = StreamPair::new(connection_id, recv, send.clone(), EventSender::DEFAULT);
            let Ok(request) = pair.read_request().await else {
                return;
            };
            if is_bulk(&request, &store).await && pin.attach(&send, hold).await.is_err() {
                tracing::info!(target: "idfon.blob", %peer, "no allowed path for a blob response; resetting");
                let mut send = send;
                send.reset(NO_ALLOWED_PATH).ok();
                return;
            }
            let result = match request {
                Request::Get(request) => provider::handle_get(pair, store, request).await,
                Request::GetMany(request) => provider::handle_get_many(pair, store, request).await,
                Request::Observe(request) => provider::handle_observe(pair, store, request).await,
                Request::Push(request) => provider::handle_push(pair, store, request).await,
                _ => Ok(()),
            };
            if let Err(error) = result {
                tracing::debug!(target: "idfon.blob", "blob stream failed: {error:#}");
            }
            drop(send);
            drop(pin);
        });
    }
}

/// Whether the response to `request` is bulk data the policy applies to.
async fn is_bulk(request: &Request, store: &Store) -> bool {
    match request {
        // A collection's children can be any size; only a single blob's
        // size is known up front.
        Request::Get(get) if get.ranges.is_blob() => match store.blobs().status(get.hash).await {
            Ok(BlobStatus::Complete { size }) => size > SMALL_BLOB_BYTES,
            Ok(BlobStatus::Partial { size }) => size.is_none_or(|size| size > SMALL_BLOB_BYTES),
            // Not here: the answer is an error, not data.
            Ok(BlobStatus::NotFound) => false,
            Err(_) => true,
        },
        Request::Get(_) | Request::GetMany(_) => true,
        // Observe answers with bitfields, push receives: little to send.
        _ => false,
    }
}
