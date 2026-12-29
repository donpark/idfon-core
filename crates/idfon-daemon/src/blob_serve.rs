//! The blob provider under the `bulk` path policy (idfon-home
//! `docs/stream-affinity.md` §3).
//!
//! iroh-blobs' own `BlobsProtocol` answers every request on whatever path
//! iroh picks. This runs the same per-stream handlers, but first sticks the
//! response stream to an allowed path ([`idfon_core::affinity`]): under the
//! default `auto`, a direct path or a relay other than the shared free ones
//! (ours, n0's: `affinity::is_shared_relay`). With
//! no allowed path, the response waits up to [`HOLD`] and then resets; the
//! fetcher's retry resumes from the ranges it already has.
//!
//! One store backs every identity endpoint, but each endpoint answers only
//! the blobs put for it ([`served_tag`]): anyone may dial any endpoint, and
//! one that served the others' blobs would show both are yours.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::Duration,
};

use idfon_core::affinity::{Paths, Pin, NO_ALLOWED_PATH};
use idfon_core::transport::{next_bi_stream, KnownRemotes};
use iroh::{
    endpoint::{Connection, VarInt},
    protocol::{AcceptError, ProtocolHandler},
    EndpointId,
};
use iroh_blobs::{
    api::{proto::BlobStatus, Store},
    protocol::Request,
    provider::{self, events::EventSender, StreamPair},
    Hash,
};
use tokio::{sync::Semaphore, time::timeout};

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

/// How long a request may wait for its turn, and then take to arrive: a
/// fetcher writes it at once.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Requests read at once: of one remote, over all its connections (the next
/// waits, and the rest unaccepted), of all contacts and own devices, and of
/// everyone else. A request may take a megabyte and is judged only once it is
/// read, and anyone may dial.
const REMOTE_REQUESTS: usize = 8;
const KNOWN_REQUESTS: usize = 64;
const STRANGER_REQUESTS: usize = 16;

/// The stream reset for a blob this endpoint was not given: the same for
/// every such hash, whether or not the store holds it.
pub const NOT_OFFERED: VarInt = VarInt::from_u32(0x1d_f0_0b);

/// The stream reset for a request that waited too long for its turn: the
/// fetcher may ask again.
const BUSY: VarInt = VarInt::from_u32(0x1d_f0_0c);

/// The store tag that lets `endpoint` serve `hash`; `blob::put` sets it.
pub fn served_tag(endpoint: EndpointId, hash: Hash) -> String {
    format!("served-{endpoint}-{hash}")
}

/// A `BLOBS_ALPN` protocol handler that applies the path policy.
#[derive(Debug, Clone)]
pub struct PolicedBlobs {
    store: Store,
    /// `None`: resolve the process's `bulk` policy per connection, so a
    /// changed setting applies to the next fetch.
    paths: Option<Paths>,
    hold: Duration,
    /// The endpoint it answers for: only blobs tagged for it. `None` answers
    /// the whole store (the path-policy tests only).
    endpoint: Option<EndpointId>,
    reading: Reading,
}

/// Whose requests are being read, over all connections. Strangers have their
/// own share, so they can't hold up a contact's.
#[derive(Debug, Clone)]
struct Reading {
    remotes: Arc<KnownRemotes>,
    known: Arc<Semaphore>,
    strangers: Arc<Semaphore>,
    /// The turns of each remote connected now ([`REMOTE_REQUESTS`]).
    // carried-state: scope=connection, ends=a remote's last connection drops its turns; turns_of removes
    // the dead entries when it adds one
    turns: Arc<Mutex<HashMap<EndpointId, Weak<Semaphore>>>>,
    timeout: Duration,
}

/// How a request's stream began.
enum Asked {
    For(Request),
    /// Not a request, or taken back.
    Nothing,
    /// Its turn didn't come in time.
    Busy,
    /// It had its turn, and the request didn't come.
    Silent,
}

impl Reading {
    fn new(remotes: Arc<KnownRemotes>) -> Self {
        Self {
            remotes,
            known: Arc::new(Semaphore::new(KNOWN_REQUESTS)),
            strangers: Arc::new(Semaphore::new(STRANGER_REQUESTS)),
            turns: Arc::default(),
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// The turns `remote`'s connections share.
    fn turns_of(&self, remote: EndpointId) -> Arc<Semaphore> {
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(theirs) = turns.get(&remote).and_then(Weak::upgrade) {
            return theirs;
        }
        turns.retain(|_, theirs| theirs.strong_count() > 0);
        let theirs = Arc::new(Semaphore::new(REMOTE_REQUESTS));
        turns.insert(remote, Arc::downgrade(&theirs));
        theirs
    }

    async fn request(&self, pair: &mut StreamPair, remote: &EndpointId) -> Asked {
        let share = if self.remotes.contains(remote) {
            &self.known
        } else {
            &self.strangers
        };
        let Ok(Ok(_turn)) = timeout(self.timeout, share.acquire()).await else {
            return Asked::Busy;
        };
        match timeout(self.timeout, pair.read_request()).await {
            Ok(Ok(request)) => Asked::For(request),
            Ok(Err(_)) => Asked::Nothing,
            Err(_) => Asked::Silent,
        }
    }
}

impl PolicedBlobs {
    /// Serves `endpoint`'s blobs in `store` under the process's resolved
    /// `bulk` policy. `known`: its contacts and own devices.
    pub fn new(store: &Store, endpoint: EndpointId, known: Arc<KnownRemotes>) -> Self {
        Self {
            store: store.clone(),
            paths: None,
            hold: HOLD,
            endpoint: Some(endpoint),
            reading: Reading::new(known),
        }
    }

    /// Serves all of `store` under a fixed policy and hold (tests).
    pub fn with_paths(store: &Store, paths: Paths, hold: Duration) -> Self {
        Self {
            store: store.clone(),
            paths: Some(paths),
            hold,
            endpoint: None,
            reading: Reading::new(Arc::default()),
        }
    }

    /// Serves one connection until it closes.
    pub async fn serve(&self, conn: Connection) {
        let paths = self
            .paths
            .clone()
            .unwrap_or_else(|| Paths::for_bulk(idfon_core::relay::resolve().bulk()));
        serve_connection(conn, self.store.clone(), paths, self.hold, self.endpoint, &self.reading).await;
    }
}

impl ProtocolHandler for PolicedBlobs {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        self.serve(conn).await;
        Ok(())
    }
}

async fn serve_connection(
    conn: Connection,
    store: Store,
    paths: Paths,
    hold: Duration,
    endpoint: Option<EndpointId>,
    reading: &Reading,
) {
    conn.set_max_concurrent_uni_streams(0u8.into());
    // One pin per connection, shared by its streams: each stream task holds
    // it until its handler is done, because dropping the pin drops its clones
    // of the streams, and dropping a clone finishes the stream.
    let pin = Arc::new(Pin::new(conn.clone(), paths, GRACE));
    let connection_id = conn.stable_id() as u64;
    let remote = conn.remote_id();
    let peer = remote.fmt_short().to_string();
    let turns = reading.turns_of(remote);
    while let Some((send, recv)) = next_bi_stream(&conn).await {
        let Ok(turn) = turns.clone().acquire_owned().await else {
            return;
        };
        let peer = peer.clone();
        let pin = pin.clone();
        let store = store.clone();
        let reading = reading.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            let mut send = send;
            let mut pair = StreamPair::new(connection_id, recv, send.clone(), EventSender::DEFAULT);
            let request = match reading.request(&mut pair, &remote).await {
                Asked::For(request) => request,
                Asked::Nothing => return,
                Asked::Busy => {
                    tracing::debug!(target: "idfon.blob", %peer, "too many blob requests at once; resetting one");
                    send.reset(BUSY).ok();
                    return;
                }
                Asked::Silent => {
                    tracing::debug!(target: "idfon.blob", %peer, "no blob request in time; closing");
                    conn.close(1u8.into(), b"no request in time");
                    return;
                }
            };
            // Only while it is read: an answer may take as long as its file.
            drop(turn);
            // Before anything reads the store: a refused hash must look the
            // same whether or not it is here.
            if let Some(endpoint) = endpoint {
                if !offered(&request, &store, endpoint).await {
                    tracing::debug!(target: "idfon.blob", %peer, "blob not offered on this endpoint; resetting");
                    send.reset(NOT_OFFERED).ok();
                    return;
                }
            }
            if is_bulk(&request, &store).await && pin.attach(&send, hold).await.is_err() {
                tracing::info!(target: "idfon.blob", %peer, "no allowed path for a blob response; resetting");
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

/// Whether every blob `request` asks for was put for `endpoint`. Push (and
/// anything newer) is never offered.
async fn offered(request: &Request, store: &Store, endpoint: EndpointId) -> bool {
    let hashes: Vec<Hash> = match request {
        Request::Get(get) => vec![get.hash],
        Request::GetMany(get) => get.hashes.clone(),
        Request::Observe(observe) => vec![observe.hash],
        _ => return false,
    };
    for hash in hashes {
        if !matches!(store.tags().get(served_tag(endpoint, hash)).await, Ok(Some(_))) {
            return false;
        }
    }
    true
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

#[cfg(test)]
mod tests {
    use iroh::endpoint::RecvStream;
    use iroh_blobs::{store::mem::MemStore, ALPN};

    use super::*;

    async fn endpoint() -> iroh::Endpoint {
        idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap()
    }

    /// Requests that begin and never go on, held open while this lives.
    async fn begin(connection: &Connection, count: usize) -> Vec<(iroh::endpoint::SendStream, RecvStream)> {
        let mut streams = Vec::new();
        for _ in 0..count {
            let (mut send, recv) = connection.open_bi().await.unwrap();
            send.write_all(&[0]).await.unwrap();
            streams.push((send, recv));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        streams
    }

    /// Security invariant (AGENTS.md, "Inbound streams are bounded before
    /// anyone is authorized"): the blob provider read a stranger's requests
    /// for as long as they took to arrive, a megabyte each, a hundred at once
    /// on each connection. Now a connection that doesn't say what it wants is
    /// closed, however many there are one stranger has only their part of the
    /// strangers' share, and a contact is served meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn requests_that_never_arrive_hold_up_no_contact() {
        idfon_core::relay::test_without_relay();
        let (provider, stranger, contact) = (endpoint().await, endpoint().await, endpoint().await);
        let store = MemStore::new();
        let hash = store.blobs().add_slice(b"a photo").await.unwrap().hash;
        let mut protocol = PolicedBlobs::with_paths(&store, Paths::Any, HOLD);
        protocol.reading.remotes.set([contact.id()], []);
        protocol.reading.timeout = Duration::from_secs(2);
        let strangers = protocol.reading.strangers.clone();
        let _router = iroh::protocol::Router::builder(provider.clone())
            .accept(ALPN, protocol)
            .spawn();

        let silent = stranger.connect(provider.addr(), ALPN).await.unwrap();
        let _streams = begin(&silent, REMOTE_REQUESTS + 1).await;
        let theirs_too = stranger.connect(provider.addr(), ALPN).await.unwrap();
        let _more = begin(&theirs_too, REMOTE_REQUESTS).await;
        assert_eq!(strangers.available_permits(), STRANGER_REQUESTS - REMOTE_REQUESTS);

        let fetched = MemStore::new();
        let connection = contact.connect(provider.addr(), ALPN).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), fetched.remote().fetch(connection, hash))
            .await
            .expect("a contact is served at once")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), silent.closed())
            .await
            .expect("the silent connection is closed");
        for endpoint in [stranger, contact, provider] {
            endpoint.close().await;
        }
    }

    /// A request that finds its lane full ends alone: the downloads on the
    /// connection's other streams go on, and the next request is answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_waits_too_long_for_its_turn_ends_alone() {
        idfon_core::relay::test_without_relay();
        let (provider, friend) = (endpoint().await, endpoint().await);
        let store = MemStore::new();
        let hash = store.blobs().add_slice(b"a photo").await.unwrap().hash;
        let mut protocol = PolicedBlobs::with_paths(&store, Paths::Any, HOLD);
        protocol.reading.timeout = Duration::from_millis(500);
        let lane = protocol.reading.strangers.clone();
        let _router = iroh::protocol::Router::builder(provider.clone())
            .accept(ALPN, protocol)
            .spawn();

        let connection = friend.connect(provider.addr(), ALPN).await.unwrap();
        let fetched = MemStore::new();
        let full = lane
            .acquire_many(u32::try_from(STRANGER_REQUESTS).unwrap())
            .await
            .unwrap();
        let fetch = || tokio::time::timeout(Duration::from_secs(5), fetched.remote().fetch(connection.clone(), hash));
        assert!(fetch().await.expect("it is told").is_err());
        assert!(connection.close_reason().is_none());
        drop(full);
        fetch().await.unwrap().expect("the same connection is served");
        for endpoint in [friend, provider] {
            endpoint.close().await;
        }
    }
}
