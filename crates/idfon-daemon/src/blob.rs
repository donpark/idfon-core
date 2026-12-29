use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
};

use crate::blob_serve::{served_tag, PolicedBlobs};
use futures_util::StreamExt;
use idfon_core::strangers::Reach;
use idfon_core::transport::{IrohTransport, SideChannelGuard};
use iroh::protocol::Router;
use iroh::{address_lookup::memory::MemoryLookup, Endpoint};
use iroh_blobs::{
    api::remote::GetProgressItem, store::fs::FsStore, ticket::BlobTicket, BlobFormat, ALPN as BLOBS_ALPN,
};

mod forget;
pub use forget::run_forget;

/// A fetch that receives nothing for this long fails (`fetch_with`).
const FETCH_IDLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The daemon's blob store, served on identity endpoints. Blobs ride the
/// identity endpoint (a side channel on `BLOBS_ALPN`) instead of an endpoint
/// of their own: a relay in webhook mode (idfon-edge docs/relay-auth.md)
/// admits only known endpoint ids, and a random-key blob endpoint never is.
struct BlobProvider {
    store: FsStore,
    /// Identity transports serving `BLOBS_ALPN`, by endpoint id. The transport
    /// is kept to notice a rebind (a new transport for the same id).
    served: HashMap<iroh::EndpointId, (Arc<IrohTransport>, SideChannelGuard)>,
    /// Fallback provider endpoint for the fake transport (tests,
    /// `--transport fake`), which has no identity endpoint to ride.
    fallback: Option<(Endpoint, Router)>,
}

/// One provider per store root (the daemon has one; tests each bring their own).
// carried-state: scope=launch, ends=never removed: a root's store stays open to serve until exit;
// serve_on replaces a rebound transport
static PROVIDERS: OnceLock<tokio::sync::Mutex<HashMap<PathBuf, BlobProvider>>> = OnceLock::new();

/// A fetch root's store while fetch attempts use it.
struct FetchStore {
    store: FsStore,
    /// The attempts using it now.
    users: usize,
}

/// One store per fetch root, shared by the fetches under way. Each attempt
/// used to open its own: a second `FsStore` on a root whose blobs.db is open
/// fails at once ("Database already open"), so a download that overlapped a
/// longer one used up its retries and failed. Closed with the last attempt
/// (`close_fetch_store`): nothing stays open between downloads.
// carried-state: scope=request, ends=close_fetch_store removes a root's store when the last attempt using it ends
static FETCH_STORES: OnceLock<tokio::sync::Mutex<HashMap<PathBuf, FetchStore>>> = OnceLock::new();

fn fetch_stores() -> &'static tokio::sync::Mutex<HashMap<PathBuf, FetchStore>> {
    FETCH_STORES.get_or_init(Default::default)
}

/// `root`'s store for one fetch attempt: opened for the first, shared with
/// those that overlap it. Every success is paired with `close_fetch_store`.
async fn open_fetch_store(root: &Path) -> anyhow::Result<FsStore> {
    let mut stores = fetch_stores().lock().await;
    if let Some(open) = stores.get_mut(root) {
        open.users += 1;
        return Ok(open.store.clone());
    }
    let store = FsStore::load(root).await?;
    stores.insert(
        root.to_path_buf(),
        FetchStore {
            store: store.clone(),
            users: 1,
        },
    );
    Ok(store)
}

/// Ends one attempt's use of `root`'s store; the last one closes it.
async fn close_fetch_store(root: &Path) {
    let mut stores = fetch_stores().lock().await;
    let Some(open) = stores.get_mut(root) else {
        return;
    };
    open.users -= 1;
    if open.users > 0 {
        return;
    }
    let Some(FetchStore { store, .. }) = stores.remove(root) else {
        return;
    };
    // `Drop` shuts the store down in the background: pending DB commits are
    // lost and blobs.db stays locked for a moment (the per-request retry loop
    // used to eat that as a 1s sleep). Close it deliberately; the cache file is
    // already durable, so a failure (or a stuck shutdown) must not fail the
    // fetch or hang the request.
    //
    // Wait for idle first. A stopped transfer counted up to 64 items (about
    // 512 KiB) that the store's import task had not written yet. That task
    // writes them after the stop and records the partial entry in the
    // database. If `shutdown` closes the database first, nothing is recorded
    // and the next fetch starts from zero.
    //
    // The lock is held across the close, so the next fetch opens the store
    // only once blobs.db is free again.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        store.wait_idle().await.ok();
        store.shutdown().await
    })
    .await;
    // Blobs forgotten while it was open.
    forget::purge(root).await;
}

/// Shared runtime for the blocking `run_*` entry points. The blob provider's
/// endpoint/router tasks live on this runtime; a runtime dropped after
/// `block_on` returns would tear them down and leave the blob unservable.
// carried-state: scope=process, ends=process exit, by design: the provider's tasks must outlive each block_on
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| tokio::runtime::Runtime::new().expect("tokio runtime"))
}

/// Fetches in flight, by blob hash: how many are running, the payload bytes
/// on this device so far (what an earlier, stopped fetch left included), and
/// the switch `cancel_fetch` throws. `blob.get`'s first chunk blocks for the
/// whole transfer, so this is what `blob.progress` reports meanwhile.
// carried-state: scope=request, ends=FetchingGuard::drop removes the entry with its last fetch; cancel_fetch removes it
static FETCHING: OnceLock<std::sync::Mutex<HashMap<iroh_blobs::Hash, Fetching>>> = OnceLock::new();

struct Fetching {
    count: usize,
    received: u64,
    /// Tells this entry from a newer one for the same hash, made by a fetch
    /// that starts after `cancel_fetch` removed this one.
    id: u64,
    cancel: tokio::sync::watch::Sender<bool>,
}

fn fetching() -> std::sync::MutexGuard<'static, HashMap<iroh_blobs::Hash, Fetching>> {
    FETCHING
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers a fetch of `hash` for its lifetime (dial, retries, transfer).
struct FetchingGuard {
    hash: iroh_blobs::Hash,
    id: u64,
    cancelled: tokio::sync::watch::Receiver<bool>,
}

impl FetchingGuard {
    fn new(hash: iroh_blobs::Hash) -> Self {
        // carried-state: scope=process, ends=process exit; only tells entries apart, steers nothing
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let mut fetching = fetching();
        let entry = fetching.entry(hash).or_insert_with(|| Fetching {
            count: 0,
            received: 0,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            cancel: tokio::sync::watch::channel(false).0,
        });
        entry.count += 1;
        Self {
            hash,
            id: entry.id,
            cancelled: entry.cancel.subscribe(),
        }
    }

    /// Resolves once `cancel_fetch` stops this fetch; never otherwise.
    async fn cancelled(&self) {
        let mut cancelled = self.cancelled.clone();
        if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }
}

impl Drop for FetchingGuard {
    fn drop(&mut self) {
        let mut fetching = fetching();
        if let Some(entry) = fetching.get_mut(&self.hash).filter(|entry| entry.id == self.id) {
            entry.count -= 1;
            if entry.count == 0 {
                fetching.remove(&self.hash);
            }
        }
    }
}

fn record_received(hash: iroh_blobs::Hash, bytes: u64) {
    if let Some(entry) = fetching().get_mut(&hash) {
        entry.received = entry.received.max(bytes);
    }
}

/// `blob.cancel`: stops every fetch of `ticket`'s blob under way. What came
/// down stays in the fetch store, so the next fetch asks only for the rest.
/// False when none was running.
pub fn cancel_fetch(ticket: &str) -> anyhow::Result<bool> {
    let ticket: BlobTicket = ticket.parse()?;
    let Some(entry) = fetching().remove(&ticket.hash()) else {
        return Ok(false);
    };
    entry.cancel.send_replace(true);
    Ok(true)
}

/// A fetch `cancel_fetch` stopped (`blob.get` answers `cancelled`).
#[derive(Debug)]
pub struct FetchCancelled;

impl std::fmt::Display for FetchCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("download cancelled")
    }
}

impl std::error::Error for FetchCancelled {}

/// Where a fetch of a ticket's blob stands (`blob.progress`).
#[derive(Debug, PartialEq, Eq)]
pub enum FetchProgress {
    /// In flight: payload bytes on this device so far, counting what a
    /// stopped fetch left (0 while dialing a first fetch).
    Fetching(u64),
    /// The verified copy is cached under `root`: its size.
    Cached(u64),
    /// Neither: not asked for yet, or the last fetch failed.
    Idle,
}

/// `ticket`'s fetch state; `root` is the cache `run_fetch` writes to.
pub fn fetch_progress(ticket: &str, root: &Path) -> anyhow::Result<FetchProgress> {
    let ticket: BlobTicket = ticket.parse()?;
    if let Some(entry) = fetching().get(&ticket.hash()) {
        return Ok(FetchProgress::Fetching(entry.received));
    }
    Ok(match std::fs::metadata(root.join(format!("{}.blob", ticket.hash()))) {
        Ok(meta) => FetchProgress::Cached(meta.len()),
        Err(_) => FetchProgress::Idle,
    })
}

/// Forward `BLOBS_ALPN` connections on `transport` to the blob protocol.
fn serve_on(provider: &mut BlobProvider, transport: &Arc<IrohTransport>) {
    let id = transport.endpoint().id();
    if let Some((served, _)) = provider.served.get(&id) {
        if Arc::ptr_eq(served, transport) {
            return;
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<iroh::endpoint::Connection>(8);
    let guard = transport.add_limited_side_channel(BLOBS_ALPN, tx, Reach::Requests);
    // Under the `bulk` path policy, and only this endpoint's blobs.
    let protocol = PolicedBlobs::new(provider.store.as_ref(), id, transport.known_remotes());
    runtime().spawn(async move {
        while let Some(connection) = rx.recv().await {
            let protocol = protocol.clone();
            tokio::spawn(async move {
                protocol.serve(connection).await;
            });
        }
    });
    provider.served.insert(id, (transport.clone(), guard));
}

type Providers = tokio::sync::MutexGuard<'static, HashMap<PathBuf, BlobProvider>>;

/// The providers, with the one for `root` loaded. One store per process,
/// created lazily and reused. It locks blobs.db: opening a second FsStore on
/// the same root while this one is alive deadlocks, and the store must stay
/// alive anyway to serve fetchers. Callers hold the guard across store access
/// to serialize it.
async fn providers_with(root: &Path) -> anyhow::Result<Providers> {
    let mut providers = PROVIDERS
        .get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
        .lock()
        .await;
    if !providers.contains_key(root) {
        // What was unsent in an earlier run goes before the store opens to
        // stay open.
        forget::purge(root).await;
        let store = FsStore::load(root).await?;
        providers.insert(
            root.to_path_buf(),
            BlobProvider {
                store,
                served: HashMap::new(),
                fallback: None,
            },
        );
    }
    Ok(providers)
}

/// Serves the store at `root` on `transport` (the identity endpoint) without
/// adding anything: the daemon calls it at start, so tickets minted by an
/// earlier run keep working after a restart.
pub async fn serve(root: PathBuf, transport: Arc<IrohTransport>) -> anyhow::Result<()> {
    let mut providers = providers_with(&root).await?;
    let provider = providers.get_mut(&root).expect("provider just set");
    serve_on(provider, &transport);
    Ok(())
}

/// The store that holds `ticket`'s blob, when the ticket names an endpoint this
/// process serves blobs on: our own blob. `Ok(None)` means it is someone else's
/// (dial them). An endpoint can't dial itself, so our own tickets are read from the
/// store: no throwaway endpoint, no network. A throwaway endpoint in the same
/// process once never connected to ours (`idfon get` hung on our own blob);
/// with the relay off it now connects in 0.2 s (2026-12-20), but the store
/// read is still the cheaper path.
async fn own_store(ticket: &BlobTicket) -> anyhow::Result<Option<FsStore>> {
    let Some(providers) = PROVIDERS.get() else {
        return Ok(None);
    };
    let providers = providers.lock().await;
    let id = ticket.addr().id;
    let Some(provider) = providers.values().find(|provider| {
        provider.served.contains_key(&id)
            || provider
                .fallback
                .as_ref()
                .is_some_and(|(endpoint, _)| endpoint.id() == id)
    }) else {
        return Ok(None);
    };
    if !provider.store.blobs().has(ticket.hash()).await? {
        anyhow::bail!("this blob is no longer in your store");
    }
    Ok(Some(provider.store.clone()))
}

/// What a put adds to the store.
pub enum Source {
    Bytes(Vec<u8>),
    /// A file, copied into the store piece by piece: never whole in memory,
    /// which on an iPhone is the app's own (a 400 MB video read whole got the
    /// app killed).
    File(PathBuf),
}

impl From<Vec<u8>> for Source {
    fn from(data: Vec<u8>) -> Self {
        Self::Bytes(data)
    }
}

/// Adds `source` to the store and returns a ticket that names `transport`'s
/// endpoint (the identity endpoint), or a fallback endpoint without one.
pub async fn put(
    root: PathBuf,
    source: impl Into<Source>,
    transport: Option<Arc<IrohTransport>>,
) -> anyhow::Result<BlobTicket> {
    let mut providers = providers_with(&root).await?;
    let provider = providers.get_mut(&root).expect("provider just set");
    let endpoint = match &transport {
        Some(transport) => {
            serve_on(provider, transport);
            transport.endpoint().clone()
        }
        None => match &provider.fallback {
            Some((endpoint, _)) => endpoint.clone(),
            None => {
                let endpoint = idfon_core::relay::endpoint_builder()?.bind().await?;
                let router = Router::builder(endpoint.clone())
                    .accept(
                        BLOBS_ALPN,
                        PolicedBlobs::new(provider.store.as_ref(), endpoint.id(), Arc::default()),
                    )
                    .spawn();
                provider.fallback = Some((endpoint.clone(), router));
                endpoint
            }
        },
    };
    let blobs = provider.store.blobs();
    let added = match source.into() {
        Source::Bytes(data) => blobs.add_bytes(data).temp_tag().await?,
        // The store takes absolute paths only.
        Source::File(path) => blobs.add_path(std::path::absolute(path)?).temp_tag().await?,
    };
    // Served only on the endpoint the ticket names (`blob_serve`).
    let content = added.hash_and_format();
    provider
        .store
        .tags()
        .set(served_tag(endpoint.id(), content.hash), content)
        .await?;
    drop(added);
    // The ticket carries the address, so it must be minted after the endpoint
    // knows one (same wait as the other bind sites). A ticket built mid-connect
    // has no route and forces the receiver into the retry loop in `fetch`.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        idfon_core::relay::dialable(&endpoint),
    )
    .await;
    Ok(BlobTicket::new(endpoint.addr(), content.hash, content.format))
}

/// A fetch stopped because the blob is bigger than the caller allowed
/// (`max_bytes`): the sender's envelope understated its size. Not retried.
#[derive(Debug)]
pub struct BlobTooLarge(pub u64);

impl std::fmt::Display for BlobTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "blob is larger than the {} bytes allowed", self.0)
    }
}

impl std::error::Error for BlobTooLarge {}

/// Fetches `ticket` into `root`, dialing from `endpoint` (the requesting
/// identity's endpoint) or, without one, from a throwaway endpoint. With
/// `max_bytes`, the transfer stops once more than that has arrived
/// (`BlobTooLarge`): an automatic download can't be made to pull a blob far
/// bigger than its envelope said.
pub async fn fetch(
    ticket: String,
    root: PathBuf,
    endpoint: Option<Endpoint>,
    max_bytes: Option<u64>,
) -> anyhow::Result<PathBuf> {
    let ticket: BlobTicket = ticket.parse()?;
    // A collection ticket (what `sendme send` prints) names a HashSeq, not a
    // file: `export` would write the 32-byte entries. Refuse instead of
    // handing the caller that as the payload.
    if ticket.format() != BlobFormat::Raw {
        anyhow::bail!(
            "ticket names a {:?} blob; only single-file (Raw) tickets are supported",
            ticket.format()
        );
    }
    let output = root.join(format!("{}.blob", ticket.hash()));
    // A completed transfer is the cache for all later chunk requests: check it
    // before dialing or opening the store, so a cache hit costs one local read
    // and no network, no blobs.db lock, and no retry sleep.
    if cache_matches(&output, ticket.hash()) {
        return Ok(output);
    }
    if let Some(store) = own_store(&ticket).await? {
        write_cache(&store, &root, &ticket, &output).await?;
        return Ok(output);
    }
    // The ticket carries the provider's own addresses (direct and relay), and
    // `connect` dials them as given, so the fetch does not depend on pkarr
    // having propagated. Retries cover a provider that is still coming online.
    // ponytail: 6 attempts x 1s.
    // Our own endpoint can't dial itself; `own_store` covered our own blobs, so
    // a ticket naming us here is a blob this process doesn't serve (yet):
    // dial from a throwaway endpoint, as for any provider.
    let endpoint = endpoint.filter(|endpoint| endpoint.id() != ticket.addr().id);
    let guard = FetchingGuard::new(ticket.hash());
    forget::unmark(&root, ticket.hash());
    let mut last = None;
    for attempt in 0..6 {
        if attempt > 0 {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                _ = guard.cancelled() => return Err(FetchCancelled.into()),
            }
        }
        let result = match &endpoint {
            Some(endpoint) => fetch_with(&ticket, endpoint, &root, &output, max_bytes, &guard).await,
            None => {
                let lookup = MemoryLookup::from_endpoint_info([ticket.addr().clone()]);
                let endpoint = idfon_core::relay::endpoint_builder()?
                    .address_lookup(lookup)
                    .bind()
                    .await?;
                let result = fetch_with(&ticket, &endpoint, &root, &output, max_bytes, &guard).await;
                // A stopped fetch answers now; the close (which can wait
                // seconds on an unanswered dial) finishes behind it.
                if guard.is_cancelled() {
                    tokio::spawn(async move { endpoint.close().await });
                } else {
                    endpoint.close().await;
                }
                result
            }
        };
        match result {
            Ok(path) => return Ok(path),
            // Another attempt would pull the same too-large blob again, and
            // a stopped fetch stays stopped.
            Err(error) if error.is::<BlobTooLarge>() || error.is::<FetchCancelled>() => return Err(error),
            Err(error) => last = Some(error),
        }
    }
    Err(last.expect("at least one attempt"))
}

/// Copies `ticket`'s blob out of `store` as its cache file: not with `export`,
/// but to a temp file of its own, fsync, then rename. A reader therefore never
/// sees a half-written cache file, and concurrent fetches cannot interleave.
async fn write_cache(store: &FsStore, root: &Path, ticket: &BlobTicket, output: &Path) -> std::io::Result<()> {
    // carried-state: scope=process, ends=process exit; only makes temp names unique
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    tokio::fs::create_dir_all(root).await?;
    let tmp = root.join(format!(
        "{}.blob.tmp.{}.{}",
        ticket.hash(),
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let write = async {
        // The store copies (or clones) the file itself. Read out through its
        // reader, 8 KB at a time, 200 MB took a phone 30 s.
        let target = std::path::absolute(&tmp)?;
        store
            .blobs()
            .export(ticket.hash(), target)
            .await
            .map_err(std::io::Error::other)?;
        tokio::fs::File::open(&tmp).await?.sync_all().await?;
        tokio::fs::rename(&tmp, output).await
    }
    .await;
    match write {
        Ok(()) => record_written(output),
        Err(_) => {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
    }
    write
}

/// A cache file as it stands on disk: a rewrite changes its modification
/// time, a rename into place its inode.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    inode: u64,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(meta);
        #[cfg(not(unix))]
        let inode = 0;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            inode,
        }
    }
}

/// Cache files known to hold their blob's bytes, each with the stamp it had
/// then. `blob.get` reads a blob in 400 KB chunks and every chunk checks the
/// cache: when each check hashed the whole file, reading a blob cost its size
/// squared (100 MB: 12 s of hashing instead of under 0.1 s).
// carried-state: scope=cache, ends=cache_matches checks the file's stamp on every read (a mismatch removes it);
// cleared past VERIFIED_LIMIT
static VERIFIED: OnceLock<std::sync::Mutex<HashMap<PathBuf, Stamp>>> = OnceLock::new();

/// Past this many files the record starts over; a forgotten file costs one hash.
const VERIFIED_LIMIT: usize = 4096;

/// A file changed this recently can change again without a new stamp (some
/// file systems keep coarse times), so a hash of it is not recorded yet.
const SETTLED_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

fn verified() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Stamp>> {
    VERIFIED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn record_verified(path: &Path, stamp: Stamp) {
    let mut verified = verified();
    if verified.len() >= VERIFIED_LIMIT {
        verified.clear();
    }
    verified.insert(path.to_path_buf(), stamp);
}

/// Records `path`, just renamed into place from bytes the blob store verified
/// (or our own store's), as holding its blob.
fn record_written(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        record_verified(path, Stamp::of(&meta));
    }
}

/// True only for a cache file whose bytes hash to the blob's hash. Exports can
/// be interrupted, and older builds wrote the target non-atomically, so the
/// file's presence alone proves nothing. Each version of a file is hashed
/// once: one recorded as written or as matching, and unchanged since, matches
/// without being read.
fn cache_matches(path: &Path, hash: iroh_blobs::Hash) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let stamp = Stamp::of(&meta);
    if verified().get(path) == Some(&stamp) {
        return true;
    }
    #[cfg(test)]
    HASHED.with(|count| count.set(count.get() + 1));
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let matches = loop {
        match file.read(&mut buf) {
            Ok(0) => break hasher.finalize().as_bytes() == hash.as_bytes(),
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(_) => break false,
        }
    };
    if !matches {
        verified().remove(path);
    } else if meta
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= SETTLED_AFTER)
    {
        record_verified(path, stamp);
    }
    matches
}

// carried-state: scope=test, ends=thread exit; tests read the count as deltas
#[cfg(test)]
thread_local! {
    /// Whole-file hashes `cache_matches` ran on this thread.
    // carried-state: scope=test, ends=thread exit; tests read the count as deltas
    static HASHED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Waits until a direct IP path is selected, or `limit` elapses. The relay
/// path already works; this only decides whether the transfer starts before or
/// after hole punching wins.
async fn wait_for_direct_path(conn: &iroh::endpoint::Connection, limit: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if conn.paths().iter().any(|path| path.is_ip() && path.is_selected()) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

async fn fetch_with(
    ticket: &BlobTicket,
    endpoint: &Endpoint,
    root: &Path,
    output: &Path,
    max_bytes: Option<u64>,
    guard: &FetchingGuard,
) -> anyhow::Result<PathBuf> {
    if guard.is_cancelled() {
        return Err(FetchCancelled.into());
    }
    let store = open_fetch_store(root).await?;
    let result = async {
        // What an earlier, stopped fetch left: the transfer asks only for
        // the rest, and progress counts from here.
        let local = store.remote().local(ticket.hash()).await?.local_bytes();
        record_received(ticket.hash(), local);
        // Dial, then give hole punching a moment before the transfer starts:
        // a direct path found here keeps a short transfer off the relay.
        let conn = tokio::select! {
            conn = endpoint.connect(ticket.addr().clone(), BLOBS_ALPN) => conn?,
            _ = guard.cancelled() => return Err(FetchCancelled.into()),
        };
        let direct = wait_for_direct_path(&conn, std::time::Duration::from_secs(2)).await;
        tracing::debug!(target: "idfon.blob", direct, local, "blob fetch connected");
        // The transfer has no internal timeout; a stuck connection must not
        // hang the daemon request (and worker) indefinitely. The limit is on
        // silence, not on the whole transfer, so a large file on a slow link
        // still finishes while its progress moves.
        let mut transfer = std::pin::pin!(store.remote().fetch(conn.clone(), ticket.hash()).stream());
        loop {
            // A stop leaves the loop here, so the store below shuts down
            // cleanly and keeps what arrived for the next fetch.
            let item = tokio::select! {
                item = tokio::time::timeout(FETCH_IDLE_LIMIT, transfer.next()) => {
                    item.map_err(|_| anyhow::anyhow!("blob fetch stalled"))?
                }
                _ = guard.cancelled() => return Err(FetchCancelled.into()),
            };
            match item {
                Some(GetProgressItem::Progress(bytes)) => {
                    let bytes = local + bytes;
                    record_received(ticket.hash(), bytes);
                    if let Some(max) = max_bytes.filter(|max| bytes > *max) {
                        return Err(BlobTooLarge(max).into());
                    }
                }
                Some(GetProgressItem::Done(_)) => break,
                Some(GetProgressItem::Error(error)) => return Err(error.into()),
                None => anyhow::bail!("blob fetch ended without completing"),
            }
        }
        write_cache(&store, root, ticket, output).await?;
        drop(conn);
        Ok::<PathBuf, anyhow::Error>(output.to_path_buf())
    }
    .await;
    drop(store);
    close_fetch_store(root).await;
    result
}

pub fn run_fetch(
    ticket: String,
    root: PathBuf,
    endpoint: Option<Endpoint>,
    max_bytes: Option<u64>,
) -> anyhow::Result<PathBuf> {
    // block_on on a fresh thread: the daemon calls this from tokio workers,
    // where blocking panics ("cannot start a runtime from within a runtime").
    std::thread::spawn(move || runtime().block_on(fetch(ticket, root, endpoint, max_bytes)))
        .join()
        .map_err(|_| anyhow::anyhow!("blob worker panicked"))?
}

pub fn run_serve(root: PathBuf, transport: Arc<IrohTransport>) -> anyhow::Result<()> {
    std::thread::spawn(move || runtime().block_on(serve(root, transport)))
        .join()
        .map_err(|_| anyhow::anyhow!("blob worker panicked"))?
}

pub fn run_put(
    root: PathBuf,
    source: impl Into<Source>,
    transport: Option<Arc<IrohTransport>>,
) -> anyhow::Result<BlobTicket> {
    let source = source.into();
    std::thread::spawn(move || runtime().block_on(put(root, source, transport)))
        .join()
        .map_err(|_| anyhow::anyhow!("blob worker panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Direct on loopback: tests never use a public relay. The relay
    /// selection is per process; every test that binds an endpoint sets it.
    fn no_relay() {
        idfon_core::relay::test_without_relay();
    }

    /// Our own ticket is read from our store: no dial (which once never
    /// connected: `idfon get` hung on a blob the same daemon had stored).
    /// Every dial goes through `fetch_with`, which opens a store in the fetch
    /// root before it connects, so a root that holds only the cache file
    /// shows no dial was made. No clock bound: it flaked (the local read once
    /// took 2.19 s in the busy parallel suite), and the dial now connects in
    /// 0.2 s here (relay off), so a bound no longer tells the paths apart.
    #[test]
    fn own_ticket_reads_from_the_store() {
        no_relay();
        let dir = std::env::temp_dir().join(format!("idfon-blob-own-{}", std::process::id()));
        let ticket = run_put(dir.join("blobs"), b"own bytes".to_vec(), None).unwrap();
        let root = dir.join("fetched");
        let path = run_fetch(ticket.to_string(), root.clone(), None, None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"own bytes");
        let entries: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            [path.file_name().unwrap()],
            "the fetch opened a store: it dialed"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `blob.progress` reads: idle before a fetch, bytes received while one
    /// runs (the larger of two concurrent fetches' counts, kept until the
    /// last ends), the cached size after.
    #[test]
    fn fetch_progress_follows_a_fetch() {
        no_relay();
        let dir = std::env::temp_dir().join(format!("idfon-blob-progress-{}", std::process::id()));
        let ticket = run_put(dir.join("blobs"), b"progress bytes".to_vec(), None).unwrap();
        let root = dir.join("fetched");
        let text = ticket.to_string();
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Idle);
        let first = FetchingGuard::new(ticket.hash());
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Fetching(0));
        let second = FetchingGuard::new(ticket.hash());
        record_received(ticket.hash(), 9);
        record_received(ticket.hash(), 4);
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Fetching(9));
        drop(first);
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Fetching(9));
        drop(second);
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Idle);
        run_fetch(text.clone(), root.clone(), None, None).unwrap();
        assert_eq!(fetch_progress(&text, &root).unwrap(), FetchProgress::Cached(14));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Fails before any network work: a collection ticket is never kept.
    #[test]
    fn rejects_collection_ticket() {
        let id = iroh::SecretKey::generate().public();
        let hashseq = BlobTicket::new(
            iroh::EndpointAddr::new(id),
            iroh_blobs::Hash::new(b"entries"),
            BlobFormat::HashSeq,
        );
        let error = runtime()
            .block_on(fetch(
                hashseq.to_string(),
                std::env::temp_dir().join("idfon-blob-guard-test"),
                None,
                None,
            ))
            .unwrap_err();
        assert!(error.to_string().contains("Raw"), "{error}");
    }

    /// A second fetch of the same ticket must come from the verified cache
    /// file, not the network and not the store's own copy (a chunked transfer
    /// asks for the same blob once per chunk).
    #[test]
    fn second_fetch_uses_verified_cache() {
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-cache-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            // Provider side, built by hand so we can shut it down.
            no_relay();
            let provider = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let provider_store = FsStore::load(base.join("blobs")).await.unwrap();
            let protocol = PolicedBlobs::new(provider_store.as_ref(), provider.id(), Arc::default());
            let router = iroh::protocol::Router::builder(provider.clone())
                .accept(BLOBS_ALPN, protocol)
                .spawn();
            let data = vec![7u8; 512 * 1024];
            let content = provider_store
                .blobs()
                .add_slice(&data)
                .with_named_tag(served_tag(provider.id(), iroh_blobs::Hash::new(&data)))
                .await
                .unwrap();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                idfon_core::relay::dialable(&provider),
            )
            .await;
            let ticket = BlobTicket::new(provider.addr(), content.hash, content.format);
            let fetch_root = base.join("fetched");

            let first = fetch(ticket.to_string(), fetch_root.clone(), None, None).await.unwrap();
            // Keep only the cache file, so the store's local copy cannot be
            // what makes the second fetch succeed.
            let bytes = std::fs::read(&first).unwrap();
            std::fs::remove_dir_all(&fetch_root).unwrap();
            std::fs::create_dir_all(&fetch_root).unwrap();
            std::fs::write(fetch_root.join(first.file_name().unwrap()), &bytes).unwrap();

            router.shutdown().await.ok();
            provider.close().await;
            drop(provider_store);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let second = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                fetch(ticket.to_string(), fetch_root.clone(), None, None),
            )
            .await
            .expect("cache miss: the second fetch needed the network")
            .unwrap();
            assert_eq!(second, fetch_root.join(format!("{}.blob", ticket.hash())));
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// Downloads that overlap share the fetch root's store. Each attempt used
    /// to open its own, and a second open fails while the first is alive: a
    /// download that started during a longer one failed once its retries ran
    /// out (pre-launch review, 2026-12-10). The store still closes with the
    /// last of them.
    #[test]
    fn overlapping_fetches_share_the_fetch_store() {
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-overlap-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            no_relay();
            let provider = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let provider_store = FsStore::load(base.join("blobs")).await.unwrap();
            let protocol = PolicedBlobs::new(provider_store.as_ref(), provider.id(), Arc::default());
            let router = iroh::protocol::Router::builder(provider.clone())
                .accept(BLOBS_ALPN, protocol)
                .spawn();
            let mut tickets = Vec::new();
            let blobs = [vec![3u8; 300 * 1024], vec![5u8; 700 * 1024]];
            for data in &blobs {
                let content = provider_store
                    .blobs()
                    .add_slice(data)
                    .with_named_tag(served_tag(provider.id(), iroh_blobs::Hash::new(data)))
                    .await
                    .unwrap();
                tickets.push((content.hash, content.format));
            }
            // A provider that takes the connection and never answers: the
            // fetch from it stays in flight, as a long download does.
            let silent = idfon_core::relay::endpoint_builder()
                .unwrap()
                .alpns(vec![BLOBS_ALPN.to_vec()])
                .bind()
                .await
                .unwrap();
            let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
            let holding = tokio::spawn({
                let silent = silent.clone();
                async move {
                    let mut connected = Some(connected_tx);
                    let mut held = Vec::new();
                    while let Some(incoming) = silent.accept().await {
                        if let Ok(connection) = incoming.await {
                            held.push(connection);
                            if let Some(connected) = connected.take() {
                                let _ = connected.send(());
                            }
                        }
                    }
                }
            });
            for endpoint in [&provider, &silent] {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), idfon_core::relay::dialable(endpoint))
                    .await;
            }
            let fetch_root = base.join("fetched");
            let stuck_ticket = BlobTicket::new(silent.addr(), iroh_blobs::Hash::new(b"never sent"), BlobFormat::Raw);
            let stuck = tokio::spawn(fetch(stuck_ticket.to_string(), fetch_root.clone(), None, None));
            tokio::time::timeout(std::time::Duration::from_secs(10), connected_rx)
                .await
                .expect("the stuck fetch connected")
                .unwrap();

            // A download that starts while the stuck one holds the store.
            let ticket = BlobTicket::new(provider.addr(), tickets[0].0, tickets[0].1);
            let path = fetch(ticket.to_string(), fetch_root.clone(), None, None)
                .await
                .expect("a download that overlaps another");
            assert_eq!(std::fs::read(&path).unwrap(), blobs[0]);
            // Two of the same blob at once, as two requests for one attachment are.
            let ticket = BlobTicket::new(provider.addr(), tickets[1].0, tickets[1].1).to_string();
            let (one, other) = tokio::join!(
                fetch(ticket.clone(), fetch_root.clone(), None, None),
                fetch(ticket, fetch_root.clone(), None, None),
            );
            assert_eq!(std::fs::read(one.expect("first of two")).unwrap(), blobs[1]);
            assert_eq!(std::fs::read(other.expect("second of two")).unwrap(), blobs[1]);

            // Still shared with the stuck fetch; closed once that ends.
            assert!(fetch_stores().lock().await.contains_key(&fetch_root));
            assert!(cancel_fetch(&stuck_ticket.to_string()).unwrap());
            let error = stuck.await.unwrap().unwrap_err();
            assert!(error.is::<FetchCancelled>(), "{error}");
            assert!(!fetch_stores().lock().await.contains_key(&fetch_root));
            let reopened = FsStore::load(&fetch_root)
                .await
                .expect("the last fetch closed the store");
            reopened.shutdown().await.ok();

            holding.abort();
            silent.close().await;
            router.shutdown().await.ok();
            provider.close().await;
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// `PolicedBlobs`, counting the connections it is given.
    #[derive(Debug)]
    struct CountedBlobs {
        blobs: PolicedBlobs,
        connections: Arc<AtomicU64>,
    }

    impl iroh::protocol::ProtocolHandler for CountedBlobs {
        async fn accept(&self, conn: iroh::endpoint::Connection) -> Result<(), iroh::protocol::AcceptError> {
            self.connections.fetch_add(1, Ordering::Relaxed);
            self.blobs.accept(conn).await
        }
    }

    /// A blob bigger than the caller allowed stops the transfer with
    /// `BlobTooLarge` and without the retry loop: an automatic download whose
    /// envelope understated the size pulls no more than that. The provider
    /// counts the connections it gets, one per attempt. No clock bound: a
    /// stalled machine once took 12 s over a single attempt (issue #120).
    #[test]
    fn fetch_stops_past_max_bytes() {
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-max-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            no_relay();
            let provider = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let provider_store = FsStore::load(base.join("blobs")).await.unwrap();
            let connections = Arc::new(AtomicU64::new(0));
            let protocol = CountedBlobs {
                blobs: PolicedBlobs::new(provider_store.as_ref(), provider.id(), Arc::default()),
                connections: connections.clone(),
            };
            let router = iroh::protocol::Router::builder(provider.clone())
                .accept(BLOBS_ALPN, protocol)
                .spawn();
            let data = vec![9u8; 2 * 1024 * 1024];
            let content = provider_store
                .blobs()
                .add_slice(&data)
                .with_named_tag(served_tag(provider.id(), iroh_blobs::Hash::new(&data)))
                .await
                .unwrap();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                idfon_core::relay::dialable(&provider),
            )
            .await;
            let ticket = BlobTicket::new(provider.addr(), content.hash, content.format);
            let fetch_root = base.join("fetched");

            let error = fetch(ticket.to_string(), fetch_root.clone(), None, Some(256 * 1024))
                .await
                .unwrap_err();
            assert!(error.is::<BlobTooLarge>(), "{error}");
            assert_eq!(connections.load(Ordering::Relaxed), 1, "retried");
            assert!(!fetch_root.join(format!("{}.blob", ticket.hash())).exists());

            // Allowed in full, the same blob comes through.
            let path = fetch(ticket.to_string(), fetch_root.clone(), None, Some(data.len() as u64))
                .await
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap().len(), data.len());

            router.shutdown().await.ok();
            provider.close().await;
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// A fetch stopped part way keeps what arrived in the fetch store, and
    /// the next fetch of the same blob completes from there (iroh-blobs asks
    /// only for the missing ranges).
    #[test]
    fn stopped_fetch_resumes_from_what_arrived() {
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-resume-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            no_relay();
            let provider = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let provider_store = FsStore::load(base.join("blobs")).await.unwrap();
            let protocol = PolicedBlobs::new(provider_store.as_ref(), provider.id(), Arc::default());
            let router = iroh::protocol::Router::builder(provider.clone())
                .accept(BLOBS_ALPN, protocol)
                .spawn();
            let data: Vec<u8> = (0..4 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
            let content = provider_store
                .blobs()
                .add_slice(&data)
                .with_named_tag(served_tag(provider.id(), iroh_blobs::Hash::new(&data)))
                .await
                .unwrap();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                idfon_core::relay::dialable(&provider),
            )
            .await;
            let ticket = BlobTicket::new(provider.addr(), content.hash, content.format);
            let fetch_root = base.join("fetched");

            let error = fetch(ticket.to_string(), fetch_root.clone(), None, Some(512 * 1024))
                .await
                .unwrap_err();
            assert!(error.is::<BlobTooLarge>(), "{error}");
            let store = FsStore::load(&fetch_root).await.unwrap();
            let kept = store.remote().local(ticket.hash()).await.unwrap().local_bytes();
            store.shutdown().await.unwrap();
            assert!(kept > 0 && kept < data.len() as u64, "kept {kept} of {}", data.len());

            let path = fetch(ticket.to_string(), fetch_root.clone(), None, None).await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), data);

            router.shutdown().await.ok();
            provider.close().await;
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// `cancel_fetch` stops a fetch still dialing at once (`FetchCancelled`,
    /// no retries), and a fetch of the same blob started after it isn't
    /// stopped too.
    #[test]
    fn cancel_stops_a_fetch() {
        no_relay();
        let base = std::env::temp_dir().join(format!("idfon-blob-cancel-test-{}", std::process::id()));
        // A provider nobody answers for: the dial hangs until its timeout.
        let nobody = iroh::SecretKey::generate().public();
        let addr = iroh::EndpointAddr::new(nobody).with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
        let ticket = BlobTicket::new(addr, iroh_blobs::Hash::new(b"never served"), BlobFormat::Raw);
        let text = ticket.to_string();
        assert!(!cancel_fetch(&text).unwrap(), "nothing to cancel yet");
        let root = base.join("fetched");
        let fetch = runtime().spawn(fetch(text.clone(), root, None, None));
        let started = std::time::Instant::now();
        while !fetching().contains_key(&ticket.hash()) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "fetch never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let stopped_at = std::time::Instant::now();
        assert!(cancel_fetch(&text).unwrap());
        let error = runtime().block_on(fetch).unwrap().unwrap_err();
        assert!(error.is::<FetchCancelled>(), "{error}");
        assert!(
            stopped_at.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            stopped_at.elapsed()
        );
        let next = FetchingGuard::new(ticket.hash());
        assert!(!next.is_cancelled());
        drop(next);
        assert!(!fetching().contains_key(&ticket.hash()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Blobs ride the identity endpoint: the ticket names the provider's
    /// identity endpoint id, and the receiver fetches from its own identity
    /// endpoint (so a webhook-mode relay that admits identities admits both).
    #[test]
    fn put_and_fetch_ride_identity_endpoints() {
        no_relay();
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-identity-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let serve = |transport: Arc<IrohTransport>| {
                tokio::spawn(async move {
                    let _ = transport
                        .serve(|_| async { Err(idfon_core::transport::TransportError::Failed("unused".into())) })
                        .await;
                })
            };
            let provider = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            serve(provider.clone());
            serve(receiver.clone());

            let data = vec![9u8; 256 * 1024];
            let ticket = put(base.join("blobs"), data.clone(), Some(provider.clone()))
                .await
                .unwrap();
            assert_eq!(ticket.addr().id, provider.endpoint().id());

            let path = fetch(
                ticket.to_string(),
                base.join("fetched"),
                Some(receiver.endpoint().clone()),
                None,
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), data);
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// One store backs both identity endpoints, but each serves only the
    /// blobs put for it: asked for the other's blob, an endpoint refuses as
    /// it would for a hash it never had, so a fetcher holding a hash from
    /// one card cannot tie the other card to it.
    #[test]
    fn an_endpoint_serves_only_its_own_blobs() {
        no_relay();
        runtime().block_on(async {
            let base = std::env::temp_dir().join(format!("idfon-blob-scope-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let accept = |transport: Arc<IrohTransport>| {
                tokio::spawn(async move {
                    let _ = transport
                        .serve(|_| async { Err(idfon_core::transport::TransportError::Failed("unused".into())) })
                        .await;
                })
            };
            let named = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let anonymous = Arc::new(IrohTransport::builder().bind().await.unwrap());
            accept(named.clone());
            accept(anonymous.clone());
            let root = base.join("blobs");
            serve(root.clone(), named.clone()).await.unwrap();
            let data = vec![5u8; 64 * 1024];
            let ticket = put(root.clone(), data.clone(), Some(anonymous.clone())).await.unwrap();

            let fetcher = idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap();
            let fetch_from = |addr: iroh::EndpointAddr, name: &'static str| {
                let fetcher = fetcher.clone();
                let root = base.join(name);
                let hash = ticket.hash();
                async move {
                    let store = FsStore::load(root).await.unwrap();
                    let conn = fetcher.connect(addr, BLOBS_ALPN).await?;
                    let fetched = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        store.remote().fetch(conn, hash).complete(),
                    )
                    .await?;
                    let bytes = match fetched {
                        Ok(_) => Some(store.blobs().get_bytes(hash).await?.to_vec()),
                        Err(_) => None,
                    };
                    store.shutdown().await.ok();
                    anyhow::Ok(bytes)
                }
            };
            let refused = fetch_from(named.endpoint().addr(), "from-named").await.unwrap();
            assert_eq!(refused, None, "the named endpoint served the anonymous card's blob");
            let served = fetch_from(ticket.addr().clone(), "from-anonymous").await.unwrap();
            assert_eq!(served, Some(data));
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    /// A truncated or tampered cache file must not be served.
    #[test]
    fn cache_rejects_corrupt_file() {
        let root = std::env::temp_dir().join(format!("idfon-blob-cache-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let data = b"cache me";
        let hash = iroh_blobs::Hash::new(data);
        let path = root.join(format!("{hash}.blob"));
        std::fs::write(&path, data).unwrap();
        assert!(cache_matches(&path, hash));
        std::fs::write(&path, b"cache m3").unwrap();
        assert!(!cache_matches(&path, hash));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `blob.get` checks the cache once per 400 KB chunk: a file the daemon
    /// wrote is not hashed again for each one (that made reading a blob
    /// quadratic in its size), and a file renamed over it is.
    #[test]
    fn cache_hashes_a_written_file_once() {
        let root = std::env::temp_dir().join(format!("idfon-blob-cache-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = vec![7u8; 1 << 20];
        let hash = iroh_blobs::Hash::new(&data);
        let id = iroh::SecretKey::generate().public();
        let ticket = BlobTicket::new(iroh::EndpointAddr::new(id), hash, BlobFormat::Raw);
        let path = root.join(format!("{hash}.blob"));
        runtime().block_on(async {
            let store = FsStore::load(root.join("store")).await.unwrap();
            store.blobs().add_slice(&data).await.unwrap();
            write_cache(&store, &root, &ticket, &path).await.unwrap();
        });
        let hashed = || HASHED.with(std::cell::Cell::get);
        let before = hashed();
        for _ in 0..50 {
            assert!(cache_matches(&path, hash));
        }
        assert_eq!(hashed(), before, "a file the daemon wrote is not hashed again");
        let mut tampered = data.clone();
        tampered[0] ^= 1;
        let replacement = root.join("replacement");
        std::fs::write(&replacement, &tampered).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(!cache_matches(&path, hash));
        assert_eq!(hashed(), before + 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file found to match is hashed once it has settled; rewritten in
    /// place (same length, new modification time) it is hashed again and
    /// refused.
    #[test]
    fn cache_remembers_a_settled_match_until_rewritten() {
        let root = std::env::temp_dir().join(format!("idfon-blob-cache-settled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let data = b"cache me";
        let hash = iroh_blobs::Hash::new(data);
        let path = root.join(format!("{hash}.blob"));
        std::fs::write(&path, data).unwrap();
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(settled)
            .unwrap();
        let hashed = || HASHED.with(std::cell::Cell::get);
        let before = hashed();
        assert!(cache_matches(&path, hash));
        assert!(cache_matches(&path, hash));
        assert_eq!(hashed(), before + 1, "a settled match is hashed once");
        std::fs::write(&path, b"cache m3").unwrap();
        assert!(!cache_matches(&path, hash));
        let _ = std::fs::remove_dir_all(&root);
    }
}
