//! What an endpoint allows the remotes that connect to it.
//!
//! Anyone who knows an endpoint id can connect, as often as they like, and
//! keys are free. A QUIC handshake grants every remote a hundred streams each
//! way of a megabyte and more, with no total: one stranger's connection held
//! 125 MB of a phone for as long as it stayed open. So an endpoint that knows
//! its remotes ([`KnownRemotes`], kept by the daemon) accepts connections with
//! a small receive window for all their streams together, and widens it right
//! after the handshake for contacts and own devices ([`CONTACT_WINDOW`]) and for
//! call media, which is never limited. Strangers' connections are counted as well: past
//! [`STRANGER_CONNECTIONS`] of a protocol the oldest closes. Not the newest: that may be
//! someone who just got the owner's card, and whoever fills the places could
//! then keep everybody new out. A remote the endpoint knows has a few of its
//! own on each protocol, counted apart: a contact is not always a friend.
//!
//! Connections we dial are left alone.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use iroh::endpoint::{Connection, QuicTransportConfig, ServerConfig, WeakConnectionHandle};
use iroh::{Endpoint, EndpointId};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout, timeout_at, Instant};

use crate::transport::{KnownRemotes, Standing};

/// What a stranger may send on one connection before we have read it, all
/// streams together: the two messages served at once ([`STRANGER_STREAMS`]),
/// each a whole frame.
pub(crate) const STRANGER_WINDOW: u32 = 2 * 1024 * 1024 + 64 * 1024;

/// The same for a contact or an own device, once the handshake says who it is:
/// the eight messages served at once, each a whole frame. It was a gigabyte,
/// so one contact could still fill a phone's memory.
pub(crate) const CONTACT_WINDOW: u32 = 8 * 1024 * 1024;

/// The same for call media and for what we dial: more than a connection's
/// streams add up to.
const OPEN_WINDOW: u32 = 1 << 30;

/// Message streams served at once on a stranger's connection.
pub(crate) const STRANGER_STREAMS: usize = 2;

/// Strangers' connections open at once on each protocol that counts them
/// ([`Reach::Counted`]): 64 MB at the very most. Each has its own, or the idle
/// connections of people who wrote would end a stranger's download.
const STRANGER_CONNECTIONS: usize = 32;

/// One known remote's connections open at once on each such protocol, the
/// oldest closes: the one it keeps, redials after its network changed, and
/// messages sent side by side before one is kept, which dial one each.
const KNOWN_CONNECTIONS: usize = 8;

/// The same on a protocol that only answers requests ([`Reach::Requests`]):
/// a phone opens a connection per file, and an album is many.
const KNOWN_REQUEST_CONNECTIONS: usize = 32;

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
    /// As `Counted`, and the window stays small for contacts too: only
    /// requests come in (files).
    Requests,
}

/// A protocol, and the known remote on it; `None` is all the strangers.
type Whose = (Vec<u8>, Option<EndpointId>);

/// The strangers on one endpoint.
pub(crate) struct Strangers {
    /// What inbound connections are accepted with. `None` on a gated endpoint
    /// (`relay-gate`): one config of its own per connection would drop the
    /// gate, so there the endpoint's own config has the small window.
    config: RwLock<Option<Arc<ServerConfig>>>,
    /// The open connections, oldest first.
    // carried-state: scope=connection, ends=meet() drops closed ones and strangers' whose remote is known
    // since; drops with the transport
    open: Mutex<HashMap<Whose, VecDeque<WeakConnectionHandle>>>,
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
        if reach == Reach::Open {
            lift(connection);
            return;
        }
        let remote = connection.remote_id();
        let standing = known.standing(&remote);
        // Not for a group's member: any of them can add more, with free keys,
        // and what they send fits the small one (a group's state is 512 KB).
        if standing == Standing::Contact && reach != Reach::Requests {
            connection.set_receive_window(CONTACT_WINDOW.into());
        }
        if reach == Reach::Small {
            return;
        }
        let (whose, most) = match (standing, reach) {
            (Standing::Stranger, _) => (None, self.most),
            (_, Reach::Requests) => (Some(remote), KNOWN_REQUEST_CONNECTIONS),
            _ => (Some(remote), KNOWN_CONNECTIONS),
        };
        let mut all = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|(_, whose), open| {
            open.retain(|handle| {
                handle.upgrade().is_some_and(|other| {
                    other.close_reason().is_none() && (whose.is_some() || !known.contains(&other.remote_id()))
                })
            });
            !open.is_empty()
        });
        let open = all.entry((connection.alpn().to_vec(), whose)).or_default();
        while open.len() >= most {
            if let Some(oldest) = open.pop_front().and_then(|handle| handle.upgrade()) {
                tracing::debug!(target: "idfon.core", known = whose.is_some(), "too many connections: the oldest closes");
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
    // carried-state: scope=request, ends=Turn::drop removes its own entry, take_from_oldest() the ones it cuts off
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
