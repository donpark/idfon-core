//! Stream affinity: which network paths a stream's data may use
//! (idfon-home `docs/stream-affinity.md`).
//!
//! iroh 1.5 lets the sending side stick a stream to one path
//! (`SendStream::set_affinity`). Affinity covers only that stream's STREAM
//! frames, retransmits included; ACKs, flow control and path probes still use
//! any path. When the sticky path closes the stream stalls until it is moved,
//! so [`Pin`] watches the connection's paths and moves its streams.

use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use futures_util::StreamExt;
use iroh::{
    endpoint::{Connection, Path, PathId, SendStream, VarInt},
    RelayUrl, TransportAddr,
};
use noq_proto::StreamAffinity;

use crate::relay::BulkPolicy;

/// Reset code for a stream that had no allowed path in time.
pub const NO_ALLOWED_PATH: VarInt = VarInt::from_u32(0x1d_f0);

/// Which paths a stream's data may use.
#[derive(Debug, Clone)]
pub enum Paths {
    /// No restriction: iroh's own path scheduling.
    Any,
    /// Direct (IP) paths only.
    Direct,
    /// Direct paths, plus relay paths through any relay except the shared
    /// free ones ([`is_shared_relay`]).
    DirectOrPrivateRelay,
    /// Direct paths, plus relay paths through any relay not listed.
    DirectOrRelayExcept(Arc<[RelayUrl]>),
}

impl Paths {
    /// The paths file-transfer data may use under `policy`.
    pub fn for_bulk(policy: BulkPolicy) -> Self {
        match policy {
            BulkPolicy::Auto => Self::DirectOrPrivateRelay,
            BulkPolicy::DirectOnly => Self::Direct,
            BulkPolicy::Any => Self::Any,
        }
    }

    /// Whether `path` may carry the data.
    pub fn allows(&self, path: &Path<'_>) -> bool {
        match self {
            Self::Any => true,
            Self::Direct => path.is_ip(),
            Self::DirectOrPrivateRelay => {
                path.is_ip() || matches!(path.remote_addr(), TransportAddr::Relay(url) if !is_shared_relay(url))
            }
            Self::DirectOrRelayExcept(excluded) => {
                path.is_ip() || matches!(path.remote_addr(), TransportAddr::Relay(url) if !excluded.contains(url))
            }
        }
    }

    /// True for [`Paths::Any`], where no affinity is set at all.
    pub fn is_any(&self) -> bool {
        matches!(self, Self::Any)
    }
}

/// Our free-tier relays, one per region (idfon-home
/// `docs/relay-capacity-2026-12-12.md`): San Francisco, Seoul, New Jersey.
/// These are the ones built in; a process may learn of more
/// ([`crate::relay_list`]). A new region goes in here once it runs, for the
/// next release; it is `https://<region>.relay.idfon.net`, as the list spells
/// it.
pub const IDFON_RELAYS: &[&str] = &[
    "https://relay.idfon.net:8443",
    "https://icn.relay.idfon.net",
    "https://ewr.relay.idfon.net",
];

/// Whether `url` is one of the shared free relays file data stays off under
/// `bulk = auto`: ours, or n0's public ones (production and staging; idfon
/// never uses them, but a peer's stale address may still name one). Relay
/// bandwidth is a cost, so the free tier relays only small traffic. Ours go by
/// name, `relay.idfon.net` and everything under it, so one this build doesn't
/// list counts too.
pub fn is_shared_relay(url: &RelayUrl) -> bool {
    // carried-state: scope=build, ends=never needed: built once from compiled-in relay lists, nothing to go stale
    static N0: OnceLock<Vec<RelayUrl>> = OnceLock::new();
    let ours = url.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.');
        host.strip_suffix("relay.idfon.net")
            .is_some_and(|region| region.is_empty() || region.ends_with('.'))
    });
    ours || N0
        .get_or_init(|| {
            let mut urls: Vec<RelayUrl> = iroh::defaults::prod::default_relay_map().urls();
            urls.extend(iroh::defaults::staging::default_relay_map().urls::<Vec<RelayUrl>>());
            urls
        })
        .contains(url)
}

/// The best open path `paths` allows: direct before relay, the selected
/// path first, then the lowest RTT.
fn best<'a>(list: impl Iterator<Item = Path<'a>>, paths: &Paths) -> Option<PathId> {
    list.filter(|path| paths.allows(path))
        .min_by_key(|path| (path.is_relay(), !path.is_selected(), path.rtt()))
        .map(|path| path.id())
}

/// The best path `paths` allows on `conn` now, if any.
pub fn pick(conn: &Connection, paths: &Paths) -> Option<PathId> {
    best(conn.paths().iter(), paths)
}

/// Waits up to `limit` for a path `paths` allows, then returns the best one.
pub async fn wait(conn: &Connection, paths: &Paths, limit: Duration) -> Option<PathId> {
    if let Some(id) = pick(conn, paths) {
        return Some(id);
    }
    let mut stream = conn.paths_stream();
    let found = tokio::time::timeout(limit, async {
        stream.wait_any(|path| paths.allows(path)).await.map(|path| path.id())
    })
    .await
    .ok()
    .flatten()?;
    Some(pick(conn, paths).unwrap_or(found))
}

/// No allowed path appeared in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no allowed path")]
pub struct NoPath;

/// Keeps one connection's streams on allowed paths.
///
/// [`attach`](Pin::attach) sticks a stream to the best allowed path. A watcher
/// task moves every attached stream when a better allowed path appears or
/// the current one closes. With no allowed path left it blocks them, and
/// resets them if none comes back within `grace`.
///
/// Holds a clone of each attached `SendStream`, and dropping any clone of a
/// noq stream *finishes* it: keep the `Pin` alive until every attached
/// stream's writer is done. Clones are released only once their stream has
/// closed (or the connection has, when dropping is a no-op).
#[derive(Debug)]
pub struct Pin {
    conn: Connection,
    paths: Paths,
    state: Arc<Mutex<PinState>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct PinState {
    /// The path every attached stream is stuck to; `None` while blocked.
    current: Option<PathId>,
    streams: Vec<SendStream>,
}

impl PinState {
    /// Sticks every stream to `current` (or blocks them), dropping streams
    /// that have closed.
    fn apply(&mut self) {
        let affinity = match self.current {
            Some(id) => StreamAffinity::Sticky(id),
            None => StreamAffinity::Block,
        };
        self.streams.retain(|stream| stream.set_affinity(affinity).is_ok());
    }

    fn reset_all(&mut self) {
        for mut stream in self.streams.drain(..) {
            stream.reset(NO_ALLOWED_PATH).ok();
        }
    }
}

impl Pin {
    /// Starts watching `conn`. With [`Paths::Any`] nothing is watched and
    /// [`attach`](Pin::attach) is a no-op.
    pub fn new(conn: Connection, paths: Paths, grace: Duration) -> Self {
        let state = Arc::new(Mutex::new(PinState::default()));
        let task = (!paths.is_any()).then(|| tokio::spawn(watch(conn.clone(), paths.clone(), state.clone(), grace)));
        Self {
            conn,
            paths,
            state,
            task,
        }
    }

    /// Sticks `stream` to the best allowed path, waiting up to `hold` for one,
    /// and keeps it there until it closes. Call before the stream's first
    /// write. On [`NoPath`] the stream is untouched; the caller resets it.
    pub async fn attach(&self, stream: &SendStream, hold: Duration) -> Result<(), NoPath> {
        if self.paths.is_any() {
            return Ok(());
        }
        let found = wait(&self.conn, &self.paths, hold).await.ok_or(NoPath)?;
        let mut state = self.state.lock().expect("pin state poisoned");
        // Attached streams share one path: keep the watcher's choice when it
        // has one. If it had blocked the others, the path just found frees
        // them too (and the watcher's reset deadline sees a path again).
        let was_blocked = state.current.is_none();
        let id = *state.current.get_or_insert(found);
        stream.set_affinity(StreamAffinity::Sticky(id)).map_err(|_| NoPath)?;
        state.streams.push(stream.clone());
        if was_blocked {
            state.apply();
        }
        Ok(())
    }

    /// The path attached streams are stuck to now (`None` while blocked or
    /// before the first attach).
    pub fn current(&self) -> Option<PathId> {
        self.state.lock().expect("pin state poisoned").current
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// The watcher: follows the connection's path list until it closes.
async fn watch(conn: Connection, paths: Paths, state: Arc<Mutex<PinState>>, grace: Duration) {
    let mut stream = conn.paths_stream();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        let list = tokio::select! {
            list = stream.next() => match list {
                Some(list) => list,
                None => break,
            },
            _ = sleep_until(deadline) => {
                deadline = None;
                let mut state = state.lock().expect("pin state poisoned");
                if state.current.is_none() {
                    tracing::info!(target: "idfon.affinity", streams = state.streams.len(), "no allowed path in time; resetting");
                    state.reset_all();
                }
                continue;
            }
        };
        let next = best(list.iter(), &paths);
        let mut state = state.lock().expect("pin state poisoned");
        if state.streams.is_empty() {
            // Nothing attached: track the best path for the next attach.
            state.current = next;
            deadline = None;
            continue;
        }
        if next != state.current {
            tracing::info!(target: "idfon.affinity", from = ?state.current, to = ?next, "moving streams");
            state.current = next;
            state.apply();
            deadline = match next {
                None if !state.streams.is_empty() => Some(tokio::time::Instant::now() + grace),
                _ => None,
            };
        }
    }
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
