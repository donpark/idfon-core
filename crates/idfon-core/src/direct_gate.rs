//! Direct paths for allowed remotes only (`relay-gate` feature).
//!
//! iroh hands a device's IP addresses to anyone who connects to it: QUIC NAT
//! traversal advertises them to the remote and probes the addresses the remote
//! sends back, and a dialer sends its first packets to every IP address it knows
//! (idfon-home `docs/ip-exposure.md`, security review H10).
//!
//! An endpoint carrying a [`DirectGate`] keeps every remote outside the allow
//! list on the relay: it advertises none of its addresses to that remote,
//! ignores the remote's, and dials it through the relay only. A direct path
//! forms only when both ends allow each other. Allowing a remote later lifts
//! the gate on its live connections; revoking one keeps it off new connections
//! (a path that is already direct stays direct until the connection closes).
//!
//! Needs the iroh and noq forks pinned in the workspace `Cargo.toml`
//! (`AcceptRelayOnly`, `allow_nat_traversal`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use iroh::endpoint::{
    AfterHandshakeOutcome, BeforeConnectOutcome, Builder, Connection, EndpointHooks, Side, WeakConnectionHandle,
};
use iroh::{EndpointAddr, EndpointId};

/// The allow list for one endpoint, shared by its hook and the code that
/// keeps it current (the daemon's contacts and own devices).
#[derive(Debug, Default)]
pub struct DirectGate {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    allowed: HashSet<EndpointId>,
    /// Live connections kept on the relay, to release when their remote is
    /// allowed.
    held: HashMap<EndpointId, Vec<WeakConnectionHandle>>,
}

impl DirectGate {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Installs the gate on an endpoint builder.
    pub fn attach(self: &Arc<Self>, builder: Builder) -> Builder {
        builder.hooks(DirectGateHook(Arc::clone(self)))
    }

    pub fn is_allowed(&self, remote: &EndpointId) -> bool {
        self.lock().allowed.contains(remote)
    }

    /// Replaces the allow list. Live connections of newly allowed remotes
    /// switch to direct paths.
    pub fn set_allowed(&self, allowed: impl IntoIterator<Item = EndpointId>) {
        let released: Vec<Connection> = {
            let mut inner = self.lock();
            inner.allowed = allowed.into_iter().collect();
            let Inner { allowed, held } = &mut *inner;
            let newly: Vec<EndpointId> = held.keys().filter(|id| allowed.contains(*id)).copied().collect();
            newly
                .iter()
                .filter_map(|id| held.remove(id))
                .flatten()
                .filter_map(|handle| handle.upgrade())
                .collect()
        };
        for conn in released {
            tracing::debug!(target: "idfon.core", remote = %conn.remote_id().fmt_short(), "direct paths allowed");
            conn.allow_nat_traversal();
        }
    }

    /// Checks `conn`'s remote and, when it isn't allowed, holds the
    /// connection for [`Self::set_allowed`], in one step so an update cannot
    /// slip between the check and the hold.
    fn admit(&self, conn: &Connection) -> bool {
        let remote = conn.remote_id();
        let mut inner = self.lock();
        if inner.allowed.contains(&remote) {
            return true;
        }
        let held = inner.held.entry(remote).or_default();
        held.retain(|handle| handle.upgrade().is_some_and(|conn| conn.close_reason().is_none()));
        held.push(conn.weak_handle());
        false
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct DirectGateHook(Arc<DirectGate>);

impl EndpointHooks for DirectGateHook {
    async fn before_connect(&self, remote_addr: &EndpointAddr, _alpn: &[u8]) -> BeforeConnectOutcome {
        if self.0.is_allowed(&remote_addr.id) {
            BeforeConnectOutcome::Accept
        } else {
            BeforeConnectOutcome::AcceptRelayOnly
        }
    }

    async fn after_handshake(&self, conn: &Connection) -> AfterHandshakeOutcome {
        // A gated endpoint has the strangers' small window in its own config
        // (`strangers::Strangers`), and that covers what we dial too.
        if conn.side() == Side::Client {
            crate::strangers::lift(conn);
        }
        if self.0.admit(conn) {
            AfterHandshakeOutcome::accept()
        } else {
            tracing::debug!(target: "idfon.core", remote = %conn.remote_id().fmt_short(), "relay only: remote not allowed");
            AfterHandshakeOutcome::accept_relay_only()
        }
    }
}
