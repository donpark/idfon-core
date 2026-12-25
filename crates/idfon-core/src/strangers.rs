//! What an endpoint allows remotes that its owner doesn't know.
//!
//! Anyone who knows an endpoint id can connect, as often as they like, and
//! keys are free. A QUIC handshake grants every remote a hundred streams each
//! way of a megabyte and more, with no total: one stranger's connection held
//! 125 MB of a phone for as long as it stayed open. So an endpoint that knows
//! its remotes ([`KnownRemotes`], kept by the daemon) accepts connections with
//! a small receive window for all their streams together, and lifts it right
//! after the handshake for the remotes it knows and for call media, which is
//! never limited. Strangers' connections are counted as well: past
//! [`STRANGER_CONNECTIONS`] of a protocol the oldest closes. Not the newest: that may be
//! someone who just got the owner's card, and whoever fills the places could
//! then keep everybody new out.
//!
//! Connections we dial are left alone.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use iroh::endpoint::{Connection, QuicTransportConfig, ServerConfig, WeakConnectionHandle};
use iroh::Endpoint;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout, timeout_at, Instant};

use crate::transport::KnownRemotes;

/// What a stranger may send on one connection before we have read it, all
/// streams together: the two messages served at once ([`STRANGER_STREAMS`]),
/// each a whole frame.
pub(crate) const STRANGER_WINDOW: u32 = 2 * 1024 * 1024 + 64 * 1024;

/// The same for everybody else, once the handshake says who it is: more than
/// a connection's streams add up to.
const OPEN_WINDOW: u32 = 1 << 30;

/// Message streams served at once on a stranger's connection.
pub(crate) const STRANGER_STREAMS: usize = 2;

/// Strangers' connections open at once on each protocol that counts them
/// ([`Reach::Counted`]): 64 MB at the very most. Each has its own, or the idle
/// connections of people who wrote would end a stranger's download.
const STRANGER_CONNECTIONS: usize = 32;

/// How long a stranger's message keeps its place while others wait for one.
/// A sender writes its message at once, so a place held longer is held by a
/// slow line or on purpose: two silent strangers held all of them, and made a
/// newcomer's first message wait ten seconds.
const PATIENCE: Duration = Duration::from_secs(1);

/// How far strangers get on a protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// As far as anyone: call media, and protocols this crate doesn't know.
    Open,
    /// A small window. The protocol bounds its connections by itself.
    Small,
    /// A small window, and their connections are counted.
    Counted,
}

/// The strangers on one endpoint.
pub(crate) struct Strangers {
    /// What inbound connections are accepted with. `None` on a gated endpoint
    /// (`relay-gate`): one config of its own per connection would drop the
    /// gate, so there the endpoint's own config has the small window.
    config: RwLock<Option<Arc<ServerConfig>>>,
    /// Their open connections on each protocol, oldest first.
    // carried-state: scope=connection, ends=meet() drops closed ones and those of remotes known since;
    // drops with the transport
    open: Mutex<HashMap<Vec<u8>, VecDeque<WeakConnectionHandle>>>,
    /// [`STRANGER_CONNECTIONS`], fewer in tests.
    most: usize,
}

impl Strangers {
    pub(crate) fn new() -> Self {
        Self {
            config: RwLock::default(),
            open: Mutex::default(),
            most: STRANGER_CONNECTIONS,
        }
    }

    #[cfg(test)]
    pub(crate) fn at_most(most: usize) -> Self {
        Self { most, ..Self::new() }
    }

    /// The endpoint accepts `alpns` from now on.
    pub(crate) fn accept(&self, endpoint: &Endpoint, alpns: Vec<Vec<u8>>, transport: QuicTransportConfig) {
        let config = endpoint
            .create_server_config_builder(alpns)
            .set_transport_config(transport)
            .build();
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(config));
    }

    pub(crate) fn config(&self) -> Option<Arc<ServerConfig>> {
        self.config.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// An inbound connection is up, on a protocol that lets strangers `reach`
    /// this far.
    pub(crate) fn meet(&self, connection: &Connection, reach: Reach, known: &KnownRemotes) {
        if reach == Reach::Open || known.contains(&connection.remote_id()) {
            lift(connection);
            return;
        }
        if reach == Reach::Small {
            return;
        }
        let mut protocols = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let open = protocols.entry(connection.alpn().to_vec()).or_default();
        open.retain(|handle| {
            handle
                .upgrade()
                .is_some_and(|other| other.close_reason().is_none() && !known.contains(&other.remote_id()))
        });
        while open.len() >= self.most {
            if let Some(oldest) = open.pop_front().and_then(|handle| handle.upgrade()) {
                tracing::debug!(target: "idfon.core", "too many strangers: the oldest connection closes");
                oldest.close(0u8.into(), b"making room");
            }
        }
        open.push_back(connection.weak_handle());
    }
}

/// Takes the small window off `connection`.
pub(crate) fn lift(connection: &Connection) {
    connection.set_receive_window(OPEN_WINDOW.into());
}

/// The strangers' messages being read, oldest first: whoever needs a place
/// takes that of the one that has been at it longest, after [`PATIENCE`].
#[derive(Debug, Default)]
pub(crate) struct Readers {
    // carried-state: scope=message, ends=Turn::drop removes its own entry, take_from_oldest() the ones it cuts off
    reading: Mutex<VecDeque<(Instant, Arc<Notify>)>>,
}

/// One stranger's message being read. Dropped, it can't be cut off any more.
pub(crate) struct Turn {
    readers: Arc<Readers>,
    cut: Arc<Notify>,
}

impl Turn {
    /// Resolves when another stranger takes this place.
    pub(crate) async fn is_over(&self) {
        self.cut.notified().await;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut reading = self.readers.reading.lock().unwrap_or_else(PoisonError::into_inner);
        reading.retain(|(_, cut)| !Arc::ptr_eq(cut, &self.cut));
    }
}

impl Readers {
    /// A place out of `places`. `None` when they are closed.
    pub(crate) async fn place(self: &Arc<Self>, places: &Arc<Semaphore>) -> Option<(OwnedSemaphorePermit, Turn)> {
        let free = Arc::clone(places).acquire_owned();
        tokio::pin!(free);
        let place = loop {
            if let Ok(place) = timeout_at(self.patience_ends(), &mut free).await {
                break place.ok()?;
            }
            // One at a time: the place it leaves goes to whoever waited
            // longest, and each who waits takes one.
            if self.take_from_oldest() {
                if let Ok(place) = timeout(PATIENCE, &mut free).await {
                    break place.ok()?;
                }
            }
        };
        let cut = Arc::new(Notify::new());
        let mut reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        reading.push_back((Instant::now(), Arc::clone(&cut)));
        drop(reading);
        Some((
            place,
            Turn {
                readers: Arc::clone(self),
                cut,
            },
        ))
    }

    fn patience_ends(&self) -> Instant {
        let reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        reading.front().map_or_else(Instant::now, |(since, _)| *since) + PATIENCE
    }

    /// Whether one was cut off.
    fn take_from_oldest(&self) -> bool {
        let mut reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        if reading.front().is_none_or(|(since, _)| since.elapsed() < PATIENCE) {
            return false;
        }
        if let Some((_, cut)) = reading.pop_front() {
            cut.notify_one();
        }
        true
    }
}
