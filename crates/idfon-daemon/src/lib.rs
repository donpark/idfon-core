#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::Duration,
};

/// Logs at info, or at debug when `$quiet`: for a room call control
/// (`is_time_bound`). A room refreshed every member every 10 s (now every
/// 2 min), and at info those sends and receipts grew a quiet 4-member room's
/// log by ~3 MB/h, which nothing trims until the next launch.
macro_rules! info_unless {
    ($quiet:expr, $($arg:tt)+) => {
        if $quiet {
            tracing::debug!($($arg)+)
        } else {
            tracing::info!($($arg)+)
        }
    };
}

mod blob;
pub mod blob_serve;
mod build_info;
mod contacts;
mod devices;
mod diag_views;
mod doorbell;
mod event_log;
mod inbound_hold;
mod introductions;
mod links;
mod live;
mod markdown;
mod mcp;
mod peer_path;
mod records;
mod relay_auth;
mod room_calls;
mod swaps;

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::{IntoResponse, Response as AxumResponse},
    routing::get,
    Router as AxumRouter,
};
use futures_util::StreamExt;
use idfon_core::transport::{room_topic, FakeTransport, IrohTransport, MessageTransport, SideChannelGuard, SYNC_ALPN};
use idfon_gateway::{
    issue_scoped_token, resource_scope_path, AccountResolver, Authorizer, Backend, Caller, Config as GatewayConfig,
    EdgeBackend, FallbackBackend, GatewayError, GatewayHandle, IrohBackend, Resource, StaticToken,
};
use idfon_h3::{serve_router, H3Server, RemoteId};
use idfon_media::service::MediaService;
use idfon_protocol::{
    encode_json, validate_request, ApiError, ErrorCode, Identity, Request, Response, ResponseBody, PROTOCOL_VERSION,
};
use iroh::endpoint::Connection;
use iroh::EndpointAddr;
use iroh_gossip::{Event as GossipEvent, GossipSender};
use records::{Records, Row};
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};

const DEFAULT_TRANSPORT: &str = "iroh";
/// The named identity: your name, your contacts so far. Requests that name
/// no contact act as it.
const DEFAULT_IDENTITY: &str = "default";
/// The anonymous identity (idfon-home docs/identity-cards.md "Nearby and the
/// anonymous card"): its own key, endpoint, doorbell key and name, so its
/// card links to nothing else of yours. Its endpoint starts on first use.
const ANONYMOUS_IDENTITY: &str = "anonymous";
const EVENT_RETENTION: usize = 1000;
const MAX_RESOURCE_BYTES: usize = 512 * 1024;
/// Cap on the unsigned per-turn `context` a sender may attach. Pushed by the
/// UI for active caller-side state; receivers treat it as untrusted data.
const MAX_CONTEXT_CHARS: usize = 4096;
/// A joined room topic: its sender and the task reading it.
struct GossipTopicHandle {
    sender: GossipSender,
    task: AbortOnDrop,
    /// Which join made it: a task that ends removes only its own entry.
    join: u64,
}

const GOSSIP_ROOM_MEMBER_THRESHOLD: usize = 5;

/// A task that ends when its handle goes: dropped with a store's
/// [`RunScoped`], or replaced.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(task: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    fn is_finished(&self) -> bool {
        self.0.as_ref().is_none_or(tokio::task::JoinHandle::is_finished)
    }

    /// Lets the task run on without the handle: for a task removing its
    /// own entry, which aborting would stop half way.
    fn detach(mut self) {
        self.0.take();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// What one `run` started on a store's endpoints, kept with that store and
/// cleared when the run ends ([`LiveGuard`]). These were process statics:
/// iOS calls `idfon_daemon_run` again in the same process when it returns,
/// and the second run found the first one's (a group-call ticker marked
/// started, room topics, providers and gateways on closed endpoints, the
/// old media service), so it had no group-call clock and skipped every
/// room join and provider start it was asked for.
#[derive(Default)]
struct RunScoped {
    /// A `run` owns the store: background work may start more of its own.
    active: bool,
    media: MediaService,
    /// Joined room topics, by `identity:room`.
    gossip: HashMap<String, GossipTopicHandle>,
    gateways: HashMap<String, GatewayInstance>,
    providers: HashMap<String, ProviderInstance>,
    sync_guards: Vec<SideChannelGuard>,
    /// The group-call clock (`room_calls::tick_all`).
    ticker: Option<AbortOnDrop>,
    /// The broadcasts `live.publish` started.
    live: live::Publishers,
    /// The outbox queues a round is sending now (`OutboxRound`).
    // carried-state: scope=launch, ends=each round removes its queue when it ends (OutboxRound::next,
    // ::send, ::drop); dropped with the run
    outbox_rounds: HashSet<OutboxQueue>,
    /// The outbox clock (`OUTBOX_TICK`), dropped (aborted) with the run.
    outbox_ticker: Option<AbortOnDrop>,
    /// Starts the identities whose endpoints failed to at launch
    /// (`start_identities`); ends once all run.
    identity_retries: Option<AbortOnDrop>,
}

impl std::fmt::Debug for RunScoped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunScoped")
            .field("active", &self.active)
            .field("gossip", &self.gossip.len())
            .field("gateways", &self.gateways.len())
            .field("providers", &self.providers.len())
            .field("sync_guards", &self.sync_guards.len())
            .field("ticker", &self.ticker.is_some())
            .field("live", &self.live.len())
            .field("outbox_rounds", &self.outbox_rounds.len())
            .field("outbox_ticker", &self.outbox_ticker.is_some())
            .field("identity_retries", &self.identity_retries.is_some())
            .finish()
    }
}

enum TransportMode {
    Fake(FakeTransport),
    Iroh(Arc<idfon_core::transport::TransportManager>),
}

impl TransportMode {
    async fn new(name: &str, key: Option<[u8; 32]>, port: Option<u16>) -> io::Result<Self> {
        match name {
            "fake" => Ok(Self::Fake(FakeTransport::default())),
            "iroh" => Self::bind_iroh(key, port)
                .await
                .map(Arc::new)
                .map(Self::Iroh)
                .map_err(io::Error::other),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transport must be fake or iroh",
            )),
        }
    }

    /// Gated (direct paths for contacts only) unless `IDFON_DIRECT_PATHS` is
    /// `everyone` (agents, servers, enterprise deployments on a trusted network).
    #[cfg(feature = "relay-gate")]
    async fn bind_iroh(
        key: Option<[u8; 32]>,
        port: Option<u16>,
    ) -> Result<idfon_core::transport::TransportManager, idfon_core::transport::TransportError> {
        use idfon_core::transport::TransportManager;
        match idfon_config::get("IDFON_DIRECT_PATHS").as_deref().map(str::trim) {
            Some("everyone") => TransportManager::bind(key, port).await,
            Some("contacts") | None => TransportManager::bind_gated(key, port).await,
            Some(other) => {
                tracing::warn!(target: "idfon.daemon", value = other, "IDFON_DIRECT_PATHS must be contacts or everyone; using contacts");
                TransportManager::bind_gated(key, port).await
            }
        }
    }

    #[cfg(not(feature = "relay-gate"))]
    async fn bind_iroh(
        key: Option<[u8; 32]>,
        port: Option<u16>,
    ) -> Result<idfon_core::transport::TransportManager, idfon_core::transport::TransportError> {
        idfon_core::transport::TransportManager::bind(key, port).await
    }

    fn endpoint_ticket_for(&self, identity: &str) -> Option<Vec<u8>> {
        match self {
            Self::Fake(fake) => fake.endpoint_ticket(identity),
            Self::Iroh(transport) => transport.endpoint_ticket(identity),
        }
    }

    /// An identity's iroh transport (`None` with the fake transport).
    fn current_transport(&self, identity: &str) -> Option<Arc<idfon_core::transport::IrohTransport>> {
        match self {
            Self::Iroh(manager) => manager.current(identity),
            Self::Fake(_) => None,
        }
    }

    fn ensure_identity(&self, identity: &str, key: [u8; 32]) -> io::Result<Option<String>> {
        let Self::Iroh(manager) = self else {
            return Ok(None);
        };
        if let Some(endpoint_id) = manager.endpoint_id(identity) {
            return Ok(Some(endpoint_id));
        }
        // Bound on the daemon runtime, so the endpoint's tasks outlive this
        // request.
        block_on_runtime(manager.add_identity(identity, key))
            .map(Some)
            .map_err(io::Error::other)
    }

    /// One delivery attempt to `peer`'s devices, from a sync handler: see
    /// [`Self::send_async`].
    fn send(
        &self,
        identity: &str,
        peer: &idfon_protocol::Peer,
        message: &idfon_protocol::MessageEnvelope,
        policy: Option<&idfon_protocol::DeliveryPolicy>,
        deadline: Option<SendDeadline>,
    ) -> io::Result<idfon_protocol::MessageAck> {
        block_on_runtime(self.send_async(identity, peer, message, policy, deadline))
    }

    /// One delivery attempt to `peer`'s devices (`deliver`). With a
    /// `deadline`, every dial and exchange ends when it passes, finished or
    /// not (a call signal must not land after its moment, `send_message`),
    /// and the devices are dialed together, each with the whole window.
    async fn send_async(
        &self,
        identity: &str,
        peer: &idfon_protocol::Peer,
        message: &idfon_protocol::MessageEnvelope,
        policy: Option<&idfon_protocol::DeliveryPolicy>,
        deadline: Option<SendDeadline>,
    ) -> io::Result<idfon_protocol::MessageAck> {
        let targets = dialable(peer).dial_targets_with(policy);
        if targets.is_empty() && matches!(self, Self::Fake(_)) {
            // A test peer without devices: the fake dials a placeholder.
            let placeholder = "0".repeat(64);
            return self.send_to(identity, &placeholder, message, deadline).await;
        }
        let quiet = is_time_bound_envelope(message);
        deliver(policy, targets, deadline.is_some(), |endpoint_id, address| async move {
            info_unless!(quiet, target: "idfon.daemon", identity = %identity, peer = %peer.id, device = %endpoint_id, message_id = %message.message_id, trace = ?message.trace, telemetry = ?message.telemetry, target_bytes = address.len(), "transport send attempt");
            let result = self.send_to(identity, &address, message, deadline).await;
            match &result {
                Ok(ack) => {
                    info_unless!(quiet, target: "idfon.daemon", identity = %identity, peer = %peer.id, device = %endpoint_id, message_id = %message.message_id, trace = ?message.trace, status = ?ack.status, "transport send acknowledged")
                }
                Err(error) => {
                    tracing::error!(target: "idfon.daemon", identity = %identity, peer = %peer.id, device = %endpoint_id, message_id = %message.message_id, trace = ?message.trace, error = %error, "transport send failed")
                }
            }
            result
        })
        .await
    }

    /// One dial attempt against a single serialized `EndpointAddr`, cut off
    /// at `deadline` (`ErrorKind::TimedOut`).
    async fn send_to(
        &self,
        identity: &str,
        address: &str,
        message: &idfon_protocol::MessageEnvelope,
        deadline: Option<SendDeadline>,
    ) -> io::Result<idfon_protocol::MessageAck> {
        let target = serde_json::from_str(address)
            .map_err(|error| io::Error::other(format!("invalid endpoint address: {error}")))?;
        let send = async {
            match self {
                Self::Fake(transport) => transport.send(&target, message).await,
                Self::Iroh(transport) => transport.send(identity, &target, message).await,
            }
        };
        match deadline {
            Some(deadline) => tokio::select! {
                biased;
                result = send => result.map_err(io::Error::other),
                () = deadline.reached() => Err(deadline_passed()),
            },
            None => send.await.map_err(io::Error::other),
        }
    }
}

/// A time-bound send's deadline, on both clocks ([`idfon_core::memo::Stamp`]).
/// It was a `tokio::time::Instant`, which stops while an Apple device
/// sleeps: a call signal's 30 s ran on for as long as the phone slept, and
/// the signal could land minutes after its moment.
#[derive(Clone, Copy, Debug)]
struct SendDeadline {
    start: idfon_core::memo::Stamp,
    window: Duration,
}

impl SendDeadline {
    fn after(window: Duration) -> Self {
        SendDeadline {
            start: idfon_core::memo::Stamp::now(),
            window,
        }
    }

    /// Passed already, or will have within `pause`.
    fn passed_within(&self, pause: Duration) -> bool {
        self.start.elapsed().saturating_add(pause) >= self.window
    }

    /// Completes once it has passed: sleeps toward it a second at most at a
    /// time, so the wall clock is read again soon after a wake.
    async fn reached(self) {
        while !self.passed_within(Duration::ZERO) {
            let left = self.window.saturating_sub(self.start.elapsed());
            tokio::time::sleep(left.min(Duration::from_secs(1))).await;
        }
    }
}

/// A send its deadline cut off: no ack came in time (the frame may have
/// been written all the same).
fn deadline_passed() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "its deadline passed")
}

/// Runs `future` to completion from a sync handler on the daemon runtime that
/// called it: from a `spawn_blocking` worker (sends) or from a runtime worker
/// (`dispatch`), where `block_in_place` hands the worker's other tasks off
/// first. The daemon runtime is multi-thread (`run_blocking`).
fn block_on_runtime<F: std::future::Future>(future: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(future))
}

/// Runs a sync request handler that may block for as long as its caller asked
/// (`live.answer` waits for a call, `blob.get` for a file). On a worker of a
/// multi-thread runtime, that worker first hands its other tasks off: blocked
/// as it was, it could take the runtime's I/O with it, and then nothing on the
/// endpoint moved until the request was done. Anywhere else the call just runs.
fn blocking<T>(call: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(call)
        }
        _ => call(),
    }
}

/// How `identity`'s endpoint reaches a peer at `endpoints` right now
/// (`peer_path`): `Unknown` without a bound iroh transport (the fake one, or
/// still starting), never a guess.
fn peer_path_for(transport: Option<&Arc<TransportMode>>, identity: &str, endpoints: &[String]) -> peer_path::PeerPath {
    let Some(transport) = transport.and_then(|transport| transport.current_transport(identity)) else {
        return peer_path::PeerPath::Unknown;
    };
    if endpoints.is_empty() {
        return peer_path::PeerPath::Unknown;
    }
    let endpoint = transport.endpoint().clone();
    block_on_runtime(peer_path::lookup(&endpoint, endpoints))
}

/// The device-delivery loop (`docs/multi-device.md`): no policy or `One`
/// dials the first target only; `Failover` walks the device list until one
/// acknowledges; `All` delivers to every device. `together` (a send with a
/// deadline) dials them all at once instead, so each device has the whole
/// window: walked in turn, one unreachable device (a sleeping Mac listed
/// first, 3 dials of 10 s) used it all up, and the phone was never tried.
/// Together, `Failover` takes the first ack and drops the other dials, so a
/// second device may get it too. Extracted so the policy semantics are
/// host-testable.
async fn deliver<Fut>(
    policy: Option<&idfon_protocol::DeliveryPolicy>,
    mut targets: Vec<(String, String)>,
    together: bool,
    mut send_to: impl FnMut(String, String) -> Fut,
) -> io::Result<idfon_protocol::MessageAck>
where
    Fut: std::future::Future<Output = io::Result<idfon_protocol::MessageAck>>,
{
    use futures_util::StreamExt as _;
    let mode = policy.map(|policy| &policy.mode);
    if matches!(mode, Some(idfon_protocol::DeliveryMode::One) | None) {
        targets.truncate(1);
    }
    if targets.is_empty() {
        return Err(io::Error::other("peer has no endpoint address"));
    }
    let all = matches!(mode, Some(idfon_protocol::DeliveryMode::All));
    let mut last_error = None;
    let mut last_ack = None;
    if together {
        let mut dials = targets
            .into_iter()
            .map(|(endpoint_id, address)| send_to(endpoint_id, address))
            .collect::<futures_util::stream::FuturesUnordered<_>>();
        while let Some(result) = dials.next().await {
            match result {
                Ok(ack) if !all => return Ok(ack),
                Ok(ack) => last_ack = Some(ack),
                Err(error) => last_error = Some(error),
            }
        }
    } else {
        for (endpoint_id, address) in targets {
            match send_to(endpoint_id, address).await {
                Ok(ack) => {
                    if !all {
                        return Ok(ack);
                    }
                    last_ack = Some(ack);
                }
                Err(error) => {
                    last_error = Some(error);
                    // Failover keeps walking the device list; only `One` (a
                    // single target anyway) stops at the first failure. Breaking
                    // here used to disable failover entirely (C17).
                    if matches!(mode, Some(idfon_protocol::DeliveryMode::One)) {
                        break;
                    }
                }
            }
        }
    }
    match (last_ack, last_error) {
        (Some(ack), _) => Ok(ack),
        (None, Some(error)) => Err(error),
        (None, None) => Err(io::Error::other("peer has no endpoint address")),
    }
}

/// Identity (account signing) key on disk. Plain files in the profile dir —
/// no store involved — so endpoint binding can start before the store loads.
fn identity_key_in(data_dir: &Path, identity_id: &str) -> io::Result<idfon_core::IdentityKey> {
    let path = data_dir.join(format!("identity-{identity_id}.key"));
    let value = std::fs::read_to_string(path)?;
    idfon_core::IdentityKey::decode(value.trim())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid identity key"))
}

/// Writes a new key file whole or not at all: a temporary file (owner-only
/// from its first byte), synced, then renamed over `path`. A crash part-way
/// through a plain write left an empty or cut-off key file, which the next
/// launch refused as invalid, for good. An error names the file and the step
/// that failed, and keeps its kind.
fn write_key_file(path: &Path, value: &str) -> io::Result<()> {
    use std::io::Write as _;
    let temporary = path.with_extension("key.tmp");
    let failed = |step: &'static str| {
        move |error: io::Error| io::Error::new(error.kind(), format!("{step} for {}: {error}", path.display()))
    };
    // Left by a crash before the rename: never a key anyone used.
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(failed("removing the old temporary key file")(error))
        }
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&temporary)
        .map_err(failed("creating the temporary key file"))?;
    file.write_all(value.as_bytes())
        .map_err(failed("writing the temporary key file"))?;
    file.sync_all().map_err(failed("syncing the temporary key file"))?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(failed("renaming the temporary key file"))?;
    // The rename itself, where the directory can be synced.
    if let Some(directory) = path.parent().and_then(|parent| std::fs::File::open(parent).ok()) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// This device's endpoint (transport) key for an identity (see
/// `Store::endpoint_key`): `endpoint-<id>.key`, which loading the store
/// makes when missing (`devices::ensure_endpoint_key`). Never the identity
/// key.
fn endpoint_key_in(data_dir: &Path, identity_id: &str) -> io::Result<idfon_core::IdentityKey> {
    let value = std::fs::read_to_string(data_dir.join(format!("endpoint-{identity_id}.key")))?;
    idfon_core::IdentityKey::decode(value.trim())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid endpoint key"))
}

/// The anonymous identity's name: "Anonymous (3f9a2c)", the first six
/// characters of its public key, as the apps name a nameless contact
/// "Someone (3f9a2c)".
fn anonymous_name(public_key: &str) -> String {
    let short: String = public_key.chars().take(6).collect::<String>().to_ascii_lowercase();
    format!("Anonymous ({short})")
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Store {
    identities: Vec<Identity>,
    peers: Vec<idfon_protocol::Peer>,
    /// The three large collections are saved a row per record (`records` in
    /// `state.db`, see `records.rs`), never in the `state` row's JSON; stores
    /// from before 2026-12-19 still load them from it.
    #[serde(default, skip_serializing)]
    operations: Records<idfon_protocol::Operation>,
    #[serde(default, skip_serializing)]
    events: event_log::EventLog,
    /// The receive path's duplicate index, newest last, capped by
    /// `trim_history`. Older stores kept whole envelopes under `messages`;
    /// that field is dropped on the next save.
    #[serde(default)]
    received: Vec<ReceivedKey>,
    #[serde(default, skip_serializing)]
    grants: Records<idfon_protocol::CapabilityGrant>,
    /// Local rooms (topic id + member list); see `docs/chatrooms.md`.
    #[serde(default)]
    rooms: Vec<idfon_protocol::Room>,
    #[serde(default)]
    policies: Vec<idfon_protocol::LocalPolicy>,
    #[serde(default)]
    revoked_tickets: Vec<String>,
    /// Held messages from senders who aren't peers (docs/protocol.md
    /// "Contact requests"), oldest first.
    #[serde(default)]
    contact_requests: Vec<idfon_protocol::ContactRequest>,
    /// Senders whose request was declined with `block`: refused without a
    /// request while they aren't peers.
    #[serde(default)]
    blocked_senders: Vec<BlockedSender>,
    /// Introduction tokens attached to messages to a contact until a message
    /// from them arrives (docs/protocol.md "Introductions").
    #[serde(default)]
    pending_introductions: Vec<introductions::PendingIntroduction>,
    /// Swap tokens this daemon's identities minted for an invite or QR code,
    /// until used or expired (docs/protocol.md "Swap tokens").
    #[serde(default)]
    swap_tokens: Vec<swaps::SwapToken>,
    /// Swap tokens from cards we added, attached to messages to their owner
    /// until a message from them arrives.
    #[serde(default)]
    pending_swaps: Vec<swaps::PendingSwap>,
    /// Used invites' short links the edge hasn't confirmed deleting.
    #[serde(default)]
    invite_deletes: Vec<swaps::InviteDelete>,
    /// Endpoint ids this daemon admitted at the relay's auth service
    /// (`relay_auth`); revocation is the set difference against live
    /// peers/identities (idfon-edge/docs/relay-auth.md §6).
    #[serde(default)]
    relay_admitted: Vec<String>,
    #[serde(default)]
    mcp_discovery: Vec<idfon_protocol::McpDiscoveryRecord>,
    /// Local MCP server command the inbound `idfon/mcp/1` relay splices to
    /// (set by `mcp.configure`; `IDFON_MCP_COMMAND` overrides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mcp_command: Option<String>,
    #[serde(default)]
    sessions: Vec<idfon_protocol::MediaSession>,
    /// Which of the store's migrations have run ([`Store::migrate`]): a
    /// store at a lower version runs the ones above it at load, once. 0: a
    /// store from before 2026-12-20, which kept one-shot bool markers
    /// instead (read below, no longer written).
    #[serde(default)]
    schema_version: u32,
    /// Legacy one-shot marker of the D4 preset identities (Work / Personal /
    /// Private). Presets are no longer created (identities are tags,
    /// 2026-11-24). Read from old stores, never written.
    #[serde(default, skip_serializing)]
    presets_v1: bool,
    /// Legacy one-shot marker of the 2026-11-24 collapse into `default`.
    /// The collapse now runs on every load for any identity outside the
    /// fixed pair (`ensure_identity_pair`). Read, never written.
    #[serde(default, skip_serializing)]
    single_identity_v1: bool,
    /// What contacts with each tag can't see of you (docs/identity.md).
    #[serde(default)]
    tag_rules: Vec<idfon_protocol::TagRule>,
    /// What contacts see of you unless a tag or their own override says
    /// otherwise (`None` = never chosen: `Visibility::shown_by_default`).
    #[serde(default)]
    visibility: idfon_protocol::Visibility,
    /// Legacy one-shot marker of migration 1 (`schema_version`): a store
    /// that set it had already cleared its implicit `call_mode: bar`
    /// values. Read from old stores, never written.
    #[serde(default, skip_serializing)]
    call_mode_auto_v1: bool,
    /// Legacy one-shot marker of migration 2: legacy `call_mode` values
    /// were folded into `ring_score`. Read, never written.
    #[serde(default, skip_serializing)]
    ring_score_v1: bool,
    /// The last local message number (`msg_<n>`). Time-bound sends take
    /// numbers but leave no operation, so ids can't come from the count.
    #[serde(default)]
    message_counter: u64,
    #[serde(skip)]
    data_dir: PathBuf,
    /// Group-call sessions (G1): runtime only, rebuilt as members re-announce.
    #[serde(skip)]
    room_calls: room_calls::RoomCalls,
    /// The bound endpoints' direct-path gates, refreshed on every save.
    #[cfg(feature = "relay-gate")]
    #[serde(skip)]
    direct_gates: Option<DirectGates>,
    /// The transports whose known remotes every save refreshes.
    #[serde(skip)]
    known_remotes: Option<KnownRemoteLists>,
    /// What the last save (or the load) left in the database.
    #[serde(skip)]
    persisted: Mutex<Option<Persisted>>,
    /// The last save failed: memory is ahead of the database, and a crash now
    /// loses the difference. See [`Store::save_unsaved`].
    // carried-state: scope=launch, ends=the next save that works clears it
    #[serde(skip)]
    unsaved: AtomicBool,
    /// What this store's run started (`RunScoped`).
    #[serde(skip)]
    run: RunScoped,
}

/// What a store's last save wrote, or its load read: the base of the next
/// save's diff. Good for the database it names only while that database's
/// `meta` row still carries `generation` (each save bumps it), so a second
/// store saving to the same data dir, or a replaced file, makes the next
/// save write everything again rather than a diff against stale rows.
struct Persisted {
    data_dir: PathBuf,
    db_id: i64,
    generation: i64,
    next_seq: i64,
    /// The `state` row: the store without the record collections.
    state: String,
    operations: Vec<Row<idfon_protocol::Operation>>,
    events: Vec<Row<idfon_protocol::Event>>,
    grants: Vec<Row<idfon_protocol::CapabilityGrant>>,
}

impl std::fmt::Debug for Persisted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Persisted")
            .field("db_id", &self.db_id)
            .field("generation", &self.generation)
            .field("rows", &(self.operations.len() + self.events.len() + self.grants.len()))
            .finish()
    }
}

/// The transport manager whose endpoints read known remotes' messages in a
/// lane of their own (`idfon_core::transport::KnownRemotes`).
struct KnownRemoteLists(Arc<idfon_core::transport::TransportManager>);

impl std::fmt::Debug for KnownRemoteLists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KnownRemoteLists")
    }
}

/// The transport manager whose identity endpoints carry direct-path gates.
#[cfg(feature = "relay-gate")]
struct DirectGates(Arc<idfon_core::transport::TransportManager>);

#[cfg(feature = "relay-gate")]
impl std::fmt::Debug for DirectGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectGates")
    }
}

/// A sender blocked from making contact requests to `identity`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BlockedSender {
    identity: String,
    peer_id: String,
    blocked_at: String,
}

/// Finished operations, and duplicate-index entries, kept before the oldest
/// go. Pending sends (the outbox) always stay, and nothing younger than
/// `HISTORY_FLOOR_SECS` goes, so a sender's retries (about 12 s) still meet
/// their first copy.
const HISTORY_KEEP: usize = 1000;
const HISTORY_FLOOR_SECS: u64 = 15;

/// What the receive path remembers of a message to drop repeats.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ReceivedKey {
    /// The identity it arrived at: a sender who knows both of your cards
    /// writes to each on its own, and one must not swallow the other.
    #[serde(default = "default_identity_id")]
    identity: String,
    peer_id: String,
    idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation: Option<String>,
    message_id: String,
    /// BLAKE3 of the text: a repeat must say the same thing.
    content: String,
    /// When it arrived (Unix seconds).
    at: u64,
}

fn default_identity_id() -> String {
    DEFAULT_IDENTITY.into()
}

impl ReceivedKey {
    fn new(
        identity: &str,
        peer_id: &str,
        idempotency_key: &str,
        conversation: Option<&str>,
        message_id: &str,
        text: &str,
    ) -> Self {
        Self {
            identity: identity.into(),
            peer_id: peer_id.into(),
            idempotency_key: idempotency_key.into(),
            conversation: conversation.map(str::to_owned),
            message_id: message_id.into(),
            content: content_hash(text),
            at: now_secs(),
        }
    }
}

fn content_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Done: no longer in the outbox.
fn is_finished(operation: &idfon_protocol::Operation) -> bool {
    use idfon_protocol::OperationStatus::{Cancelled, Delivered, Expired, Failed, RemoteAck};
    matches!(operation.status, Delivered | RemoteAck | Failed | Expired | Cancelled)
}

/// Each data dir's state database, kept open between saves. A connection
/// opened per save was also closed per save, and the last connection's close
/// checkpoints the WAL into the database and deletes it: every save wrote
/// the whole store twice and ran the open's pragmas again. The data dir's
/// lock (`DataLock`) keeps other daemons out of it.
// carried-state: scope=cache, ends=with_state_db reopens a removed or replaced db file on every save,
// drops it on a failed write
static STATE_DBS: OnceLock<Mutex<KeptDbs>> = OnceLock::new();

/// Each data dir's connection and the database file it opened.
type KeptDbs = HashMap<PathBuf, (rusqlite::Connection, Option<FileId>)>;

/// A file's device and inode.
type FileId = (u64, u64);

/// Most connections [`STATE_DBS`] keeps; past it, all close.
const STATE_DBS_KEPT: usize = 4;

/// The database file's device and inode, or None when it is not there.
fn state_db_file(data_dir: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(data_dir.join("state.db"))
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        data_dir.join("state.db").exists().then_some((0, 0))
    }
}

/// Runs `write` on `data_dir`'s kept connection, opening it first, or again
/// when the database file was removed or replaced since (a stale connection
/// would write to the old file). A failed write drops the connection, so the
/// next save opens a fresh one.
fn with_state_db<T>(
    data_dir: &Path,
    write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> io::Result<T> {
    let mut dbs = STATE_DBS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let file = state_db_file(data_dir);
    let stale = dbs
        .get(data_dir)
        .is_none_or(|(_, opened)| file.is_none() || *opened != file);
    if stale {
        dbs.remove(data_dir);
        // A daemon has one data dir; tests use many, and each kept
        // connection holds three files open.
        if dbs.len() >= STATE_DBS_KEPT {
            dbs.clear();
        }
        let connection = Store::db(data_dir)?;
        dbs.insert(data_dir.to_path_buf(), (connection, state_db_file(data_dir)));
    }
    let (connection, _) = dbs.get(data_dir).expect("inserted above");
    let result = write(connection);
    if result.is_err() {
        dbs.remove(data_dir);
    }
    result.map_err(io::Error::other)
}

/// Closes `data_dir`'s kept connection, as the end of the daemon that saved
/// there would. A test that changes the database's files behind SQLite's
/// back closes it first: whenever it closes (another test's save past
/// [`STATE_DBS_KEPT`] closes them all), its last checkpoint writes the WAL it
/// still holds open into the database file.
#[cfg(test)]
fn close_state_db(data_dir: &Path) {
    if let Some(dbs) = STATE_DBS.get() {
        dbs.lock().unwrap_or_else(|poison| poison.into_inner()).remove(data_dir);
    }
}

// carried-state: scope=test, ends=thread exit; tests read the count as deltas
#[cfg(test)]
thread_local! {
    /// Rows this thread's saves wrote or deleted (records, state, meta).
    // carried-state: scope=test, ends=thread exit; tests read the count as deltas
    static ROWS_WRITTEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts `rows` toward [`ROWS_WRITTEN`] in tests.
fn count_rows(rows: usize) {
    #[cfg(test)]
    ROWS_WRITTEN.with(|written| written.set(written.get() + rows as u64));
    #[cfg(not(test))]
    let _ = rows;
}

/// A database's id for [`Persisted`]: random, so another data dir's database
/// never passes for this one.
fn new_db_id() -> i64 {
    getrandom::u64().map_or_else(|_| now_secs() as i64, |id| (id >> 1) as i64)
}

/// What a row that doesn't decode does to the load.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Undecodable {
    /// Left out, counted in the log: one bad send or event must not cost
    /// the person every contact and message (the daemon didn't start).
    Skip,
    /// Fails it: leaving out a grant, like a block, changes what others may
    /// do without a word.
    Fail,
}

/// One collection's rows, in order; `next_seq` ends past the largest. A row
/// left out ([`Undecodable::Skip`]) stays in the database: saves only touch
/// the rows read here, and `next_seq` is past it.
fn read_rows<T: serde::de::DeserializeOwned>(
    connection: &rusqlite::Connection,
    collection: &str,
    next_seq: &mut i64,
    undecodable: Undecodable,
) -> io::Result<Vec<Row<T>>> {
    let mut statement = connection
        .prepare_cached("SELECT seq, json FROM records WHERE collection = ?1 ORDER BY seq")
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([collection], |row| {
            // The value's own error (not text, or not UTF-8) is the row's;
            // one from reading the database fails the load either way.
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)))
        })
        .map_err(io::Error::other)?;
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        let (seq, json) = row.map_err(io::Error::other)?;
        *next_seq = (*next_seq).max(seq + 1);
        let record = json
            .map_err(io::Error::other)
            .and_then(|json| serde_json::from_str::<T>(&json).map_err(io::Error::other));
        match record {
            Ok(record) => out.push((seq, Arc::new(record))),
            Err(_) if undecodable == Undecodable::Skip => skipped += 1,
            Err(error) => return Err(error),
        }
    }
    if skipped > 0 {
        // Never what they hold, nor serde's message, which can quote it.
        tracing::error!(target: "idfon.daemon", collection, skipped, loaded = out.len(), "records that can't be read were left out");
    }
    Ok(out)
}

/// Writes what changed in one collection since `rows` (see
/// [`records::diff`]); returns its rows after the write.
fn write_rows<T: Clone + serde::Serialize>(
    transaction: &rusqlite::Transaction<'_>,
    collection: &str,
    rows: &[Row<T>],
    records: &Records<T>,
    next_seq: &mut i64,
) -> rusqlite::Result<Vec<Row<T>>> {
    let diff = records::diff(rows, records.shared(), next_seq);
    count_rows(diff.delete.len() + diff.write.len());
    if !diff.delete.is_empty() {
        let mut delete = transaction.prepare_cached("DELETE FROM records WHERE collection = ?1 AND seq = ?2")?;
        for seq in &diff.delete {
            delete.execute(rusqlite::params![collection, seq])?;
        }
    }
    if !diff.write.is_empty() {
        let mut write = transaction.prepare_cached(
            "INSERT INTO records (collection, seq, json) VALUES (?1, ?2, ?3)
             ON CONFLICT(collection, seq) DO UPDATE SET json = excluded.json",
        )?;
        for (seq, record) in &diff.write {
            let json = serde_json::to_string(&**record)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            write.execute(rusqlite::params![collection, seq, json])?;
        }
    }
    Ok(diff.rows)
}

impl Store {
    fn db(data_dir: &Path) -> io::Result<rusqlite::Connection> {
        idfon_config::paths::private_data_dir(data_dir)?;
        let connection = rusqlite::Connection::open(data_dir.join("state.db")).map_err(io::Error::other)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(io::Error::other)?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(io::Error::other)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY CHECK (id = 1), json TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS records (collection TEXT NOT NULL, seq INTEGER NOT NULL,
                     json TEXT NOT NULL, PRIMARY KEY (collection, seq)) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS meta (id INTEGER PRIMARY KEY CHECK (id = 1),
                     db_id INTEGER NOT NULL, generation INTEGER NOT NULL);",
            )
            .map_err(io::Error::other)?;
        Ok(connection)
    }

    /// The store `connection` holds: the `state` row, and, once a save has
    /// written them (a `meta` row says so), the record collections from
    /// their rows. None when nothing was saved yet.
    fn read(connection: &rusqlite::Connection, data_dir: &Path) -> io::Result<Option<Self>> {
        let Some(state) = connection
            .query_row("SELECT json FROM state WHERE id = 1", [], |row| row.get::<_, String>(0))
            .optional()
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let mut store: Self = serde_json::from_str(&state).map_err(io::Error::other)?;
        let meta = connection
            .query_row("SELECT db_id, generation FROM meta WHERE id = 1", [], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()
            .map_err(io::Error::other)?;
        // Without one, the collections came from the `state` row's JSON (a
        // store from before 2026-12-19): the first save writes their rows.
        // With one but records in the JSON anyway, a build from before then
        // saved over this database after a newer one: its records are the
        // newer ones, and the rows are stale (the first save rewrites them).
        let older_build_saved = !(store.operations.is_empty() && store.events.is_empty() && store.grants.is_empty());
        if let Some((db_id, generation)) = meta.filter(|_| !older_build_saved) {
            let mut next_seq = 1;
            let operations = read_rows(connection, "operations", &mut next_seq, Undecodable::Skip)?;
            let events = read_rows(connection, "events", &mut next_seq, Undecodable::Skip)?;
            let grants = read_rows(connection, "grants", &mut next_seq, Undecodable::Fail)?;
            store.operations = Records::from_rows(&operations);
            store.events = event_log::EventLog::from_rows(&events);
            store.grants = Records::from_rows(&grants);
            store.persisted = Mutex::new(Some(Persisted {
                data_dir: data_dir.to_path_buf(),
                db_id,
                generation,
                next_seq,
                state,
                operations,
                events,
                grants,
            }));
        }
        Ok(Some(store))
    }

    fn load(data_dir: &Path) -> io::Result<Self> {
        // A database that is there but cannot be opened is an error, never
        // "no state yet": going on to the JSON export (older when its write
        // failed) or to a fresh store would later be saved over the real one.
        let database = data_dir.join("state.db");
        let existed = database.exists();
        let connection = match Self::db(data_dir) {
            Ok(connection) => Some(connection),
            Err(error) if existed => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("the state database {} cannot be opened: {error}", database.display()),
                ))
            }
            // None yet, and none could be made: a profile from before the
            // database may still load from its JSON.
            Err(_) => None,
        };
        if let Some(connection) = connection {
            // One read transaction: the state row, meta and rows of one save.
            let read = connection.unchecked_transaction().map_err(io::Error::other)?;
            let store = Self::read(&read, data_dir)?;
            drop(read);
            if let Some(mut store) = store {
                // Builds before 2026-12-19 also wrote a pretty `state.json`
                // on every save; saves no longer do, so an old one only goes
                // stale (docs/daemon.md says how to read the database).
                let _ = std::fs::remove_file(data_dir.join("state.json"));
                store.data_dir = data_dir.to_path_buf();
                store.ensure_identity_pair(data_dir)?;
                store.migrate(data_dir);
                return Ok(store);
            }
        }
        let path = data_dir.join("state.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let mut store: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                store.data_dir = data_dir.to_path_buf();
                store.ensure_identity_pair(data_dir)?;
                store.migrate(data_dir);
                Ok(store)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let store = Self {
                    identities: vec![Identity {
                        device_set: None,
                        devices_announced: None,
                        id: DEFAULT_IDENTITY.into(),
                        name: "Default".into(),
                        endpoint_id: None,
                        public_key: None,
                        active: true,
                        share: None,
                        anonymous: false,
                        handed_out: false,
                    }],
                    peers: Vec::new(),
                    operations: Records::default(),
                    events: event_log::EventLog::default(),
                    received: Vec::new(),
                    grants: Records::default(),
                    rooms: Vec::new(),
                    policies: Vec::new(),
                    revoked_tickets: Vec::new(),
                    contact_requests: Vec::new(),
                    blocked_senders: Vec::new(),
                    pending_introductions: Vec::new(),
                    swap_tokens: Vec::new(),
                    pending_swaps: Vec::new(),
                    invite_deletes: Vec::new(),
                    relay_admitted: Vec::new(),
                    mcp_discovery: Vec::new(),
                    mcp_command: None,
                    sessions: Vec::new(),
                    // A fresh store has nothing to migrate.
                    schema_version: SCHEMA_VERSION,
                    presets_v1: true,
                    single_identity_v1: true,
                    tag_rules: Vec::new(),
                    visibility: Default::default(),
                    call_mode_auto_v1: true,
                    ring_score_v1: true,
                    message_counter: 0,
                    data_dir: data_dir.to_path_buf(),
                    room_calls: Default::default(),
                    #[cfg(feature = "relay-gate")]
                    direct_gates: None,
                    known_remotes: None,
                    persisted: Mutex::new(None),
                    unsaved: AtomicBool::new(false),
                    run: RunScoped::default(),
                };
                let mut store = store;
                store.ensure_identity_pair(data_dir)?;
                Ok(store)
            }
            Err(error) => Err(error),
        }
    }

    /// The store's numbered migrations, each run once at load on a store
    /// whose `schema_version` is below its number, in order; then the store
    /// is at [`SCHEMA_VERSION`] and saved. A store a newer build wrote (a
    /// higher version) runs none and keeps its number. Logged.
    ///
    /// 1. (2026-11-17) `call_mode` used to be stored as `bar` for every
    ///    peer that never chose (the serde default). It is optional now,
    ///    and unset means the shell's default for the contact's kind
    ///    (people → System call): clear those implicit values. Explicit
    ///    `call_kit` choices stay; an explicit `bar` can't be told apart
    ///    and is reset too. Skipped when the old marker says it ran.
    /// 2. (2026-11-17) Per-contact handling became a ring score: fold any
    ///    `call_mode` left into `ring_score` (`call_kit` → the person
    ///    default, `bar` → the agent default) and drop it. An existing
    ///    `ring_score` wins. Skipped when the old marker says it ran.
    /// 3. (2026-12-20) Received messages' records took `op_<message id>`
    ///    before they had their own `op_in_` ids, and a send of ours can
    ///    hold the same id: rename them (lookups still prefer the send,
    ///    `operation_index`).
    /// 4. (2026-12-21) Direct addresses are dated (`endpoint_addr_at`) and
    ///    not dialed past [`DIRECT_ADDRESS_KEEP_SECS`]; one stored before
    ///    that has no date, which reads as stale. Date them now, so a
    ///    contact stored earlier keeps dialing direct for that window (not
    ///    through the relay until its next direct message).
    /// 5. (2026-12-22) `peer.remove` left the contact's grants behind: drop
    ///    them ([`Self::drop_grants_of_removed_contacts`]).
    fn migrate(&mut self, data_dir: &Path) {
        let from = self.schema_version;
        if from >= SCHEMA_VERSION {
            return;
        }
        if from < 1 && !self.call_mode_auto_v1 {
            for peer in &mut self.peers {
                if peer.call_mode == Some(idfon_protocol::IncomingCallMode::Bar) {
                    peer.call_mode = None;
                }
            }
        }
        if from < 2 && !self.ring_score_v1 {
            for peer in &mut self.peers {
                if let Some(mode) = peer.call_mode.take() {
                    peer.ring_score.get_or_insert(mode.ring_score());
                }
            }
        }
        let mut renamed = 0;
        if from < 3 {
            let taken: HashSet<(String, String)> = self
                .operations
                .iter()
                .map(|operation| (operation.identity.clone(), operation.operation_id.clone()))
                .collect();
            for mut operation in self.operations.iter_mut() {
                let Some(rest) = operation.operation_id.strip_prefix("op_") else {
                    continue;
                };
                let renamed_id = format!("op_in_{rest}");
                if operation.outbound.is_none()
                    && operation.method == "message.receive"
                    && !rest.starts_with("in_")
                    && !taken.contains(&(operation.identity.clone(), renamed_id.clone()))
                {
                    operation.operation_id = renamed_id;
                    renamed += 1;
                }
            }
        }
        let mut dated = 0;
        if from < 4 {
            let now = now_secs();
            for peer in &mut self.peers {
                if peer.endpoint_addr.is_some() && peer.endpoint_addr_at.is_none() {
                    peer.endpoint_addr_at = Some(now);
                    dated += 1;
                }
                for device in &mut peer.devices {
                    if device.endpoint_addr.is_some() && device.endpoint_addr_at.is_none() {
                        device.endpoint_addr_at = Some(now);
                        dated += 1;
                    }
                }
            }
        }
        let grants = self.grants.len();
        if from < 5 {
            self.drop_grants_of_removed_contacts();
        }
        let ended = grants - self.grants.len();
        self.schema_version = SCHEMA_VERSION;
        tracing::info!(target: "idfon.daemon", from, to = SCHEMA_VERSION, renamed, dated, ended, "store migrated");
        let _ = self.save_loaded(data_dir, false);
    }

    /// Migration 5. Who was removed is read from the retained events. A key
    /// may be granted before it is added (`access.grant`), so one that isn't
    /// a contact keeps its grants unless it was removed and not granted
    /// anything since; a contact added again keeps its own.
    fn drop_grants_of_removed_contacts(&mut self) {
        let mut removed: HashSet<(&str, &str)> = HashSet::new();
        for event in self.events.iter() {
            if let ("peer.removed", Some(id)) = (event.r#type.as_str(), event.data["peer"]["id"].as_str()) {
                removed.insert((&event.identity, id));
            } else if let ("grant.created", Some(id)) = (event.r#type.as_str(), event.data["grant"]["subject"].as_str())
            {
                removed.remove(&(event.identity.as_str(), id));
            }
        }
        for peer in &self.peers {
            removed.remove(&(peer.identity.as_str(), peer.id.as_str()));
        }
        self.grants
            .retain(|grant| !removed.contains(&(grant.identity.as_str(), grant.subject.as_str())));
    }

    /// A save while loading. Unless loading made something that exists
    /// nowhere else yet (`required`: a new key's public half), a failure is
    /// logged and loading goes on: what was read is intact, and what loading
    /// derived is derived again next time. Failing here kept a phone with a
    /// full disk from starting at every launch.
    fn save_loaded(&self, data_dir: &Path, required: bool) -> io::Result<()> {
        match self.save(data_dir) {
            Err(error) if !required => {
                tracing::warn!(target: "idfon.daemon", error = %error, "saving state while loading failed; going on with what was read");
                Ok(())
            }
            result => result,
        }
    }

    /// The fixed pair (2026-12-09): the named identity `default` and the
    /// anonymous one, each with its key; the anonymous identity is named
    /// "Anonymous (3f9a2c)" after its key. Any other identity collapses into
    /// `default` ([`Self::collapse_other_identities`]). Saves.
    fn ensure_identity_pair(&mut self, data_dir: &Path) -> io::Result<()> {
        self.single_identity_v1 = true;
        self.presets_v1 = true;
        if !self.identities.iter().any(|identity| identity.id == DEFAULT_IDENTITY) {
            self.identities.insert(
                0,
                Identity {
                    device_set: None,
                    devices_announced: None,
                    id: DEFAULT_IDENTITY.into(),
                    name: "Default".into(),
                    endpoint_id: None,
                    public_key: None,
                    active: true,
                    share: None,
                    anonymous: false,
                    handed_out: false,
                },
            );
        }
        self.collapse_other_identities();
        if !self.identities.iter().any(|identity| identity.id == ANONYMOUS_IDENTITY) {
            self.identities.push(Identity {
                device_set: None,
                devices_announced: None,
                id: ANONYMOUS_IDENTITY.into(),
                name: String::new(),
                endpoint_id: None,
                public_key: None,
                active: false,
                share: None,
                anonymous: true,
                handed_out: false,
            });
        }
        for identity in &mut self.identities {
            identity.active = identity.id == DEFAULT_IDENTITY;
            identity.anonymous = identity.id == ANONYMOUS_IDENTITY;
        }
        // Saves.
        self.ensure_identity_keys(data_dir)?;
        let anonymous = self
            .identities
            .iter_mut()
            .find(|identity| identity.id == ANONYMOUS_IDENTITY)
            .expect("the anonymous identity was just ensured");
        let name = anonymous_name(anonymous.public_key.as_deref().unwrap_or_default());
        if anonymous.name != name {
            anonymous.name = name;
            self.save_loaded(data_dir, false)?;
        }
        Ok(())
    }

    /// 2026-11-24 (Don): identities are tags that decide what a contact can
    /// see of you, not separate selves. Collapse every identity other than
    /// the pair into `default`. Each other identity's contacts move to
    /// `default` tagged with that identity's name (merged when the same
    /// contact was under both), and its grants, rooms, events, operations,
    /// policies and sessions follow. Its key files stay on disk but no longer
    /// bind, so contacts who knew you only through that identity must add
    /// you again (docs/identity.md; no users yet). The caller saves.
    fn collapse_other_identities(&mut self) {
        let others: Vec<(String, String)> = self
            .identities
            .iter()
            .filter(|identity| identity.id != DEFAULT_IDENTITY && identity.id != ANONYMOUS_IDENTITY)
            .map(|identity| (identity.id.clone(), identity.name.clone()))
            .collect();
        if others.is_empty() {
            return;
        }
        for (id, tag) in &others {
            let moving: Vec<idfon_protocol::Peer> =
                self.peers.iter().filter(|peer| &peer.identity == id).cloned().collect();
            self.peers.retain(|peer| &peer.identity != id);
            for mut peer in moving {
                if let Some(existing) = self
                    .peers
                    .iter_mut()
                    .find(|other| other.identity == "default" && other.id == peer.id)
                {
                    add_tag(&mut existing.tags, tag);
                    continue;
                }
                peer.identity = "default".into();
                add_tag(&mut peer.tags, tag);
                if self
                    .peers
                    .iter()
                    .any(|other| other.identity == "default" && other.name == peer.name)
                {
                    peer.name = format!("{} ({tag})", peer.name);
                }
                self.peers.push(peer);
            }
            for mut grant in self.grants.iter_mut() {
                if &grant.identity == id {
                    grant.identity = "default".into();
                }
            }
            let default_rooms: Vec<String> = self
                .rooms
                .iter()
                .filter(|room| room.identity == "default")
                .map(|room| room.id.clone())
                .collect();
            self.rooms
                .retain(|room| !(&room.identity == id && default_rooms.contains(&room.id)));
            for room in &mut self.rooms {
                if &room.identity == id {
                    room.identity = "default".into();
                }
            }
            for mut event in self.events.iter_mut() {
                if &event.identity == id {
                    event.identity = "default".into();
                }
            }
            for mut operation in self.operations.iter_mut() {
                if &operation.identity == id {
                    operation.identity = "default".into();
                }
            }
            for policy in &mut self.policies {
                if &policy.identity == id {
                    policy.identity = "default".into();
                }
            }
            for session in &mut self.sessions {
                if &session.identity == id {
                    session.identity = "default".into();
                }
            }
            for record in &mut self.mcp_discovery {
                if &record.identity == id {
                    record.identity = "default".into();
                }
            }
            if !self.tag_rules.iter().any(|rule| rule.name.eq_ignore_ascii_case(tag)) {
                self.tag_rules.push(idfon_protocol::TagRule {
                    name: tag.clone(),
                    hide_presence: false,
                    hide_photo: false,
                });
            }
        }
        self.identities
            .retain(|identity| identity.id == DEFAULT_IDENTITY || identity.id == ANONYMOUS_IDENTITY);
    }

    fn ensure_identity_keys(&mut self, data_dir: &Path) -> io::Result<()> {
        idfon_config::paths::private_data_dir(data_dir)?;
        let mut generated = false;
        let mut keys = Vec::with_capacity(self.identities.len());
        for identity in &mut self.identities {
            let path = data_dir.join(format!("identity-{}.key", identity.id));
            let key = match std::fs::read_to_string(&path) {
                Ok(value) => idfon_core::IdentityKey::decode(value.trim())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid identity key"))?,
                // The state says this identity had a key, and the file is
                // gone. A new key would be a new identity under the old
                // name: every contact still holds the old one, and nothing
                // would say so. Stop instead. A first launch, Delete All
                // Data and a newly added identity record no key yet.
                Err(error) if error.kind() == io::ErrorKind::NotFound && identity.public_key.is_some() => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "the key of identity \"{}\" is missing ({}): not replacing it with a new identity. \
                             Restore the file, or delete all data to start over",
                            identity.id,
                            path.display()
                        ),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let key = idfon_core::IdentityKey::generate();
                    write_key_file(&path, &key.encode())?;
                    generated = true;
                    key
                }
                Err(error) => return Err(error),
            };
            identity.public_key = Some(key.peer_id());
            let (endpoint, made) = devices::ensure_endpoint_key(data_dir, &identity.id, &key)?;
            generated |= made;
            keys.push((key, endpoint.peer_id()));
        }
        // Each identity signs the devices it runs on, this one first.
        for (index, (key, endpoint)) in keys.iter().enumerate() {
            let identity = &mut self.identities[index];
            let held = devices::own_version(identity);
            let endpoints = devices::own_endpoints(&self.peers, identity, endpoint);
            devices::refresh_own_set(identity, key, &endpoints);
            // A store from before announcements counts the set it held as
            // told; with none held, the first set has no one to tell. Only a
            // set signed from here on is news (`announce_devices`).
            if identity.devices_announced.is_none() {
                identity.devices_announced = held.or_else(|| devices::own_version(identity));
            }
        }
        // Backfill the derived account handle for peers stored before it existed.
        for peer in &mut self.peers {
            ensure_account_alias(peer);
        }
        // And take out what a contact's set claimed before this was checked.
        self.leave_out_identity_keys();
        // Media sessions belong to the process that started them (their
        // handles live in its media service): rows from an earlier one,
        // `active` or not, describe nothing that runs.
        if !self.sessions.is_empty() {
            tracing::info!(target: "idfon.daemon", sessions = self.sessions.len(), "dropped media session rows of an earlier process");
            self.sessions.clear();
        }
        // Expiries written before they were checked: one that doesn't read
        // as a time counts as passed (`expired`). Said once, here.
        self.heal_grant_times();
        self.save_loaded(data_dir, generated)
    }

    fn identity_key(&self, identity_id: &str) -> io::Result<idfon_core::IdentityKey> {
        identity_key_in(&self.data_dir, identity_id)
    }

    /// Grant and policy times older builds stored unchecked, rewritten as
    /// epoch seconds (the form `access.grant` now stores): milliseconds and
    /// RFC 3339 values become seconds; an expiry that reads as no time
    /// becomes `"0"` (expired, as it was already read). An `active_at` that
    /// reads as no time becomes the end of year 9999: never started, where
    /// before it was never checked (fail closed; no app sets it). Logged;
    /// the load saves it.
    fn heal_grant_times(&mut self) {
        let mut rewritten = 0;
        let mut unreadable = 0;
        let mut heal = |value: &mut String, unknown: &str| {
            if idfon_core::expiry_epoch(value).is_none() {
                unreadable += 1;
                *value = unknown.to_owned();
            } else if let Some(seconds) = canonical_time(value) {
                rewritten += 1;
                *value = seconds;
            }
        };
        let never = "253402300799";
        for mut grant in self.grants.iter_mut() {
            heal(&mut grant.active_at, never);
            if let Some(expires_at) = grant.expires_at.as_mut() {
                heal(expires_at, "0");
            }
        }
        for policy in self.policies.iter_mut() {
            if let Some(expires_at) = policy.expires_at.as_mut() {
                heal(expires_at, "0");
            }
        }
        if rewritten + unreadable > 0 {
            tracing::warn!(target: "idfon.daemon", rewritten, unreadable, "grant and policy times rewritten as epoch seconds (unreadable: expired, or never started)");
        }
    }

    /// Signs each identity's device set again when its own devices changed
    /// (one enrolled on or dropped from its own account's record here).
    fn refresh_own_sets(&mut self) {
        for index in 0..self.identities.len() {
            let id = self.identities[index].id.clone();
            let (Ok(key), Ok(endpoint)) = (self.identity_key(&id), self.endpoint_key(&id)) else {
                continue;
            };
            let endpoints = devices::own_endpoints(&self.peers, &self.identities[index], &endpoint.peer_id());
            devices::refresh_own_set(&mut self.identities[index], &key, &endpoints);
        }
    }

    /// [`devices::leave_out_identity_keys`], after contacts or the endpoints
    /// they name changed.
    fn leave_out_identity_keys(&mut self) {
        if devices::leave_out_identity_keys(&mut self.peers, &self.identities) {
            tracing::warn!(target: "idfon.daemon", "a contact's device set names another identity's key as a device; not used");
        }
    }

    /// This device's endpoint (transport) key for an identity: its own
    /// `endpoint-<id>.key`, never copied and never the identity key, which
    /// only signs (docs/multi-device.md §5). The identity's device set
    /// names it.
    fn endpoint_key(&self, identity_id: &str) -> io::Result<idfon_core::IdentityKey> {
        endpoint_key_in(&self.data_dir, identity_id)
    }

    /// The inbound MCP relay command: `IDFON_MCP_COMMAND` (per-process, keeps
    /// the C ABI unchanged) overrides the persisted `mcp.configure` value.
    fn configured_mcp_command(&self) -> Option<String> {
        idfon_config::get("IDFON_MCP_COMMAND")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                self.mcp_command
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
    }

    fn save(&self, data_dir: &Path) -> io::Result<()> {
        let result = self.write(data_dir);
        if self.unsaved.swap(result.is_err(), Ordering::Relaxed) && result.is_ok() {
            tracing::info!(target: "idfon.daemon", "state saved again after saves had failed");
        }
        result
    }

    /// Saves what an earlier failed save left only in memory, if any did.
    ///
    /// A failed save is answered with an error, but the change stays in
    /// memory, so the retry finds nothing left to do: a message's was
    /// answered "duplicate" and the sender dropped it, a revocation's "grant
    /// not found", and a restart then brought back the old state. So an
    /// answer that says a change is in place already, or that there is
    /// nothing to change, calls this first and passes its error on.
    fn save_unsaved(&self) -> io::Result<()> {
        if self.unsaved.load(Ordering::Relaxed) {
            self.save(&self.data_dir)
        } else {
            Ok(())
        }
    }

    fn write(&self, data_dir: &Path) -> io::Result<()> {
        // Every peer change is saved, whether made here, synced from our
        // other devices, or carried by a remote's accept.
        #[cfg(feature = "relay-gate")]
        self.refresh_direct_gates();
        self.refresh_known_remotes();
        // Without the record collections (`skip_serializing`): those go a
        // row per record, and only the ones that changed.
        let state = serde_json::to_string(self).map_err(io::Error::other)?;
        let mut persisted = self.persisted.lock().unwrap_or_else(|poison| poison.into_inner());
        let saved = with_state_db(data_dir, |connection| {
            let transaction = connection.unchecked_transaction()?;
            let meta = transaction
                .query_row("SELECT db_id, generation FROM meta WHERE id = 1", [], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })
                .optional()?;
            // The base of the diff, if it still is what this database holds.
            let base = persisted
                .as_ref()
                .filter(|last| last.data_dir == data_dir && meta == Some((last.db_id, last.generation)));
            let (db_id, generation) = meta.unwrap_or_else(|| (new_db_id(), 0));
            let mut next_seq = match base {
                Some(last) => last.next_seq,
                None => {
                    transaction.execute("DELETE FROM records", [])?;
                    1
                }
            };
            let operations = write_rows(
                &transaction,
                "operations",
                base.map_or(&[][..], |last| &last.operations),
                &self.operations,
                &mut next_seq,
            )?;
            let events = write_rows(
                &transaction,
                "events",
                base.map_or(&[][..], |last| &last.events),
                &self.events,
                &mut next_seq,
            )?;
            let grants = write_rows(
                &transaction,
                "grants",
                base.map_or(&[][..], |last| &last.grants),
                &self.grants,
                &mut next_seq,
            )?;
            if base.is_none_or(|last| last.state != state) {
                count_rows(1);
                transaction.execute(
                    "INSERT INTO state (id, json) VALUES (1, ?1) ON CONFLICT(id) DO UPDATE SET json = excluded.json",
                    rusqlite::params![state],
                )?;
            }
            count_rows(1);
            transaction.execute(
                "INSERT INTO meta (id, db_id, generation) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET db_id = excluded.db_id, generation = excluded.generation",
                rusqlite::params![db_id, generation + 1],
            )?;
            transaction.commit()?;
            Ok(Persisted {
                data_dir: data_dir.to_path_buf(),
                db_id,
                generation: generation + 1,
                next_seq,
                state,
                operations,
                events,
                grants,
            })
        })?;
        // Only after the commit: a failed save leaves the base as the
        // database still is.
        *persisted = Some(saved);
        Ok(())
    }

    /// [`Self::save`] to the store's own data dir, for callers that go on
    /// either way: a failed save is logged, not returned.
    /// Allows direct paths to each identity's peers: contacts (room members
    /// are peers too) and our own enrolled devices. Everyone else stays on the
    /// relay (security review H10, idfon-home docs/ip-exposure.md).
    #[cfg(feature = "relay-gate")]
    fn refresh_direct_gates(&self) {
        let Some(DirectGates(manager)) = &self.direct_gates else {
            return;
        };
        for identity in &self.identities {
            // Gates exist for every identity, bound or not (the anonymous
            // one binds later); `None` only when the manager is ungated.
            let Some(gate) = manager.direct_gate(&identity.id) else {
                return;
            };
            gate.set_allowed(self.peer_endpoints(&identity.id));
        }
    }

    /// The same peers' messages take the known lane: a stranger's streams
    /// can't hold them up. The relay must let the same endpoints in, so a
    /// change here also wakes the enrollment, however it came: an RPC, a
    /// synced event, a swap, or a contact's new device in their message.
    fn refresh_known_remotes(&self) {
        let Some(KnownRemoteLists(manager)) = &self.known_remotes else {
            return;
        };
        let mut changed = false;
        for identity in &self.identities {
            changed |= manager
                .known_remotes(&identity.id)
                .set(self.peer_endpoints(&identity.id));
        }
        if changed {
            relay_auth::poke();
        }
    }

    /// `identity`'s peers' endpoints: contacts (room members are peers too)
    /// and our own enrolled devices.
    fn peer_endpoints(&self, identity: &str) -> Vec<iroh::EndpointId> {
        self.peers
            .iter()
            .filter(|peer| peer.identity == identity)
            .flat_map(|peer| {
                let devices = peer.devices.iter().map(|device| device.endpoint_id.as_str());
                peer.endpoint_id.as_deref().into_iter().chain(devices)
            })
            .filter_map(|id| id.parse::<iroh::EndpointId>().ok())
            .collect()
    }

    fn save_or_warn(&self) {
        if let Err(error) = self.save(&self.data_dir) {
            tracing::warn!(target: "idfon.daemon", error = %error, "saving state failed");
        }
    }

    /// Keeps the newest `HISTORY_KEEP` finished operations and duplicate-index
    /// entries. Older ones go, except any younger than `HISTORY_FLOOR_SECS`.
    /// Pending operations always stay.
    fn trim_history(&mut self) {
        let now = now_secs();
        let young = |at: u64| now.saturating_sub(at) < HISTORY_FLOOR_SECS;
        let finished = self
            .operations
            .iter()
            .filter(|operation| is_finished(operation))
            .count();
        let mut excess = finished.saturating_sub(HISTORY_KEEP);
        if excess > 0 {
            self.operations.retain(|operation| {
                if excess == 0 || !is_finished(operation) || young(operation.updated_at.parse().unwrap_or(0)) {
                    return true;
                }
                excess -= 1;
                false
            });
        }
        let mut excess = self.received.len().saturating_sub(HISTORY_KEEP);
        if excess > 0 {
            self.received.retain(|key| {
                if excess == 0 || young(key.at) {
                    return true;
                }
                excess -= 1;
                false
            });
        }
    }

    /// The next local message id. Never below the operation count, so a
    /// store saved before the counter existed doesn't reuse an id.
    fn next_message_id(&mut self) -> String {
        self.message_counter = self.message_counter.max(self.operations.len() as u64) + 1;
        format!("msg_{}", self.message_counter)
    }

    /// Index of the identity `reference` names: its id, else its display
    /// name. Ids first: a named identity once renamed "anonymous" must not
    /// answer for the anonymous one.
    fn identity_index(&self, reference: &str) -> Option<usize> {
        self.identities
            .iter()
            .position(|identity| identity.id == reference)
            .or_else(|| self.identities.iter().position(|identity| identity.name == reference))
    }

    /// The identity `reference` names: its id or its display name.
    fn find_identity(&self, reference: &str) -> Option<&Identity> {
        self.identity_index(reference).map(|index| &self.identities[index])
    }

    /// Whether `identity`'s endpoint should run: always for the named
    /// identity; for the anonymous one once its card was handed out or a
    /// contact is bound to it.
    fn identity_in_use(&self, identity: &str) -> bool {
        self.identities.iter().any(|item| {
            item.id == identity
                && (!item.anonymous || item.handed_out || self.peers.iter().any(|peer| peer.identity == item.id))
        })
    }
}

/// Daemon configuration for [`run`]/[`run_blocking`]. `transport` defaults
/// to "iroh" when empty/None; the only other valid value is "fake".
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket: PathBuf,
    pub data_dir: PathBuf,
    pub transport: Option<String>,
    /// Exit gracefully after this long with zero connected clients.
    /// None (default) = run until ctrl_c or `daemon.shutdown`.
    pub idle_exit: Option<Duration>,
}

/// The feature set for in-process callers: the store the moment it opens,
/// the transport once the endpoints are bound, and the daemon's runtime —
/// request handling runs on it so spawned work (send delivery, gateways)
/// lands on the long-lived runtime, never on a caller's throwaway one.
#[derive(Clone)]
struct Live {
    store: Arc<Mutex<Store>>,
    transport: Option<Arc<TransportMode>>,
    runtime: tokio::runtime::Handle,
}

// carried-state: scope=launch, ends=LiveGuard::drop clears it when the daemon run ends (panic included)
static LIVE: RwLock<Option<Live>> = RwLock::new(None);

/// `identity`'s transport in the daemon running in this process, once its
/// endpoint is bound; `None` without one (or with the fake transport).
/// In-process packagings (iOS, and the mac app once it hosts the daemon) put
/// a call's media on the endpoint of the identity the call's contact is
/// bound to, rather than one of their own: a webhook-mode relay admits only
/// known endpoint ids (idfon-edge docs/relay-auth.md), and the identity
/// endpoint is one, and a call with an anonymous contact must not show them
/// the named identity's endpoint. An identity with a contact runs from
/// startup or from the moment the contact is added, so a call never needs to
/// start one.
pub fn in_process_transport(identity: &str) -> Option<Arc<IrohTransport>> {
    let live = LIVE.read().ok()?.clone()?;
    live.transport?.current_transport(identity)
}

/// Registers [`LIVE`] while a `run` is active and clears it on exit (panic
/// included), so `request_json` never serves a stopped runtime. The run's
/// own handles (`RunScoped`) end with it too.
struct LiveGuard(Arc<Mutex<Store>>);

impl LiveGuard {
    fn install(store: Arc<Mutex<Store>>) -> Self {
        store.lock().expect("store mutex poisoned").run.active = true;
        *LIVE.write().expect("live lock poisoned") = Some(Live {
            store: Arc::clone(&store),
            transport: None,
            runtime: tokio::runtime::Handle::current(),
        });
        Self(store)
    }

    fn bind(&self, transport: Arc<TransportMode>) {
        if let Some(live) = LIVE.write().expect("live lock poisoned").as_mut() {
            live.transport = Some(transport);
        }
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        *LIVE.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // Out of the lock before they drop: their tasks and servers stop.
        let ended = std::mem::take(&mut self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).run);
        tracing::info!(target: "idfon.daemon", run = ?ended, "run ended; its handles stop");
        drop(ended);
    }
}

/// In-process entry into the feature functions, for packagings that embed
/// them (the iOS app links this crate and calls directly — no socket, no
/// separate lifecycle). Same Request/Response contract as the RPC bridge
/// (`idfon-client`), so a target build only chooses its call path. Store-only
/// requests are served as soon as the store is open — display data never
/// waits for endpoints to bind. Returns `ErrorKind::NotConnected` before
/// that (callers retry, exactly like the bridge's connect error). Returns
/// the response frame plus `response.ok` (binary `*.compact` payloads cannot
/// fail and report `true` — the `idfon-client` convention). Must not be
/// called from inside an async runtime.
pub fn request_json(payload: &[u8]) -> io::Result<(Vec<u8>, bool)> {
    let body = match serde_json::from_slice::<Request>(payload) {
        Ok(request) => {
            let live = LIVE.read().expect("live lock poisoned").clone();
            let Some(live) = live else {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "feature set not started"));
            };
            live.runtime
                .block_on(handle_request(request, &live.store, live.transport.as_ref()))?
        }
        Err(error) => encode_json(&error_response(
            "unknown".into(),
            "protocol",
            ErrorCode::InvalidJson,
            error.to_string(),
            false,
        ))
        .map_err(io::Error::other)?,
    };
    if body.len() > idfon_protocol::MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    // Same convention as `idfon-client`: a frame that is not a protocol
    // Response is a `*.compact` binary payload, which cannot fail.
    let ok = serde_json::from_slice::<Response>(&body)
        .map(|response| response.ok)
        .unwrap_or(true);
    Ok((body, ok))
}

/// Blocking entry point: builds its own tokio runtime and runs the daemon
/// until ctrl_c or an error. Used by the thin `idfond` binary through the
/// dylib's `idfon_daemon_run` C ABI.
pub fn run_blocking(config: DaemonConfig) -> io::Result<()> {
    // Hybrid post-quantum TLS for every client in the process, before
    // anything (telemetry's OTLP exporter included) installs another default.
    idfon_core::tls::install_process_default();
    // Install the shared subscriber unless the embedding app already did
    // (first call wins), so a CLI-spawned daemon's tracing reaches a log file
    // instead of the discarded stderr. `IDFON_LOG_FILE` picks the sink.
    idfon_telemetry::init("idfond", "info");
    // IDFON_IDLE_EXIT_SECS lets the thin `idfond` binary / CLI-spawned
    // daemons opt into idle shutdown without touching the C ABI. "0" = off.
    let env_idle_exit = idfon_config::get("IDFON_IDLE_EXIT_SECS")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs);
    let idle_exit = config
        .idle_exit
        .or(env_idle_exit)
        .filter(|duration| !duration.is_zero());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;
    runtime.block_on(run(DaemonConfig { idle_exit, ..config }))
}

pub async fn run(config: DaemonConfig) -> io::Result<()> {
    idfon_core::tls::install_process_default();
    let DaemonConfig {
        socket,
        data_dir,
        transport,
        idle_exit,
    } = config;
    let transport = transport.unwrap_or_else(|| DEFAULT_TRANSPORT.into());
    if transport != "fake" && transport != "iroh" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--transport must be fake or iroh",
        ));
    }
    let _data_lock = DataLock::acquire(&data_dir)?;
    build_info::record_start();
    // Chunked-upload staging is transient by definition; a crash can leave an
    // accumulator behind, so sweep it on every boot.
    let _ = std::fs::remove_dir_all(data_dir.join("staging"));
    // Keep the default identity's endpoint address stable across restarts so
    // paired apps do not need re-pairing. Extra identities stay ephemeral
    // (see TransportManager); a taken port falls back to ephemeral too.
    // The IDFON_ENDPOINT_PORT setting wins; else a port derived from the
    // data dir (stable per profile, different across profiles).
    let endpoint_port = idfon_config::get("IDFON_ENDPOINT_PORT")
        .and_then(|value| value.trim().parse::<u16>().ok())
        .or_else(|| {
            let hash = data_dir.to_string_lossy().bytes().fold(2_166_136_261u32, |acc, byte| {
                (acc ^ byte as u32).wrapping_mul(16_777_619)
            });
            Some(59_000 + (hash % 900) as u16)
        });
    let store = Arc::new(Mutex::new(Store::load(&data_dir)?));
    // The feature set serves in-process callers the moment the store is open:
    // local reads (contacts, identities, rooms) never wait on endpoint binds.
    let live = LiveGuard::install(Arc::clone(&store));
    let default_endpoint_key = store.lock().expect("store mutex poisoned").endpoint_key("default")?;
    // Bind endpoints ASAP — concurrent with whatever the first requests
    // need, not serialized before them (the key material comes from the
    // profile files the store just loaded).
    let bind_name = transport.clone();
    let bound = tokio::spawn(async move {
        TransportMode::new(&bind_name, Some(default_endpoint_key.secret_bytes()), endpoint_port).await
    });
    let transport = Arc::new(bound.await.map_err(io::Error::other)??);
    live.bind(Arc::clone(&transport));
    // The endpoint key is separate from the identity (account) signing key for
    // identities created since the split; older ones fall back to the identity
    // key so their endpoint id — and peers' records — do not change.
    let in_use: Vec<String> = {
        let state = store.lock().expect("store mutex poisoned");
        // The named identity always binds; the anonymous one only once
        // someone can reach it (`Store::identity_in_use`), so a phone that
        // never hands its card out pays no second relay connection.
        state
            .identities
            .iter()
            .filter(|identity| state.identity_in_use(&identity.id))
            .map(|identity| identity.id.clone())
            .collect()
    };
    // On iroh, the other identities start below through
    // `ensure_identity_live`, the path a first use takes: in-process callers
    // are served from here on, and one handing the anonymous card out now
    // would otherwise bind its endpoint a second time.
    let iroh = matches!(transport.as_ref(), TransportMode::Iroh(_));
    if iroh {
        // Group-call clock: refreshes and expiry, one per run.
        let ticker = {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    let store = Arc::clone(&store);
                    let _ = tokio::task::spawn_blocking(move || room_calls::tick_all(&store)).await;
                }
            })
        };
        store.lock().expect("store mutex poisoned").run.ticker = Some(AbortOnDrop::new(ticker));
    }
    let (wired_here, started_live): (Vec<_>, Vec<_>) =
        in_use.into_iter().partition(|id| !iroh || id == DEFAULT_IDENTITY);
    if let TransportMode::Iroh(manager) = transport.as_ref() {
        let mut state = store.lock().expect("store mutex poisoned");
        for identity in &mut state.identities {
            if let Some(endpoint_id) = manager.endpoint_id(&identity.id) {
                identity.endpoint_id = Some(endpoint_id);
            }
        }
        // The save below fills the gates' allow lists and the known lanes.
        #[cfg(feature = "relay-gate")]
        {
            state.direct_gates = Some(DirectGates(Arc::clone(manager)));
        }
        state.known_remotes = Some(KnownRemoteLists(Arc::clone(manager)));
        // Endpoint ids are derived from the keys at every start: a failed
        // save (a full disk) loses nothing and must not stop the daemon.
        state.save_or_warn();
    }
    // Per-identity inbound work (message receiver, MCP relay, gossip, rooms)
    // is wired for every identity: all are live at once (D20). The relay
    // reads its command per connection (env overrides the persisted
    // `mcp.configure` value), so runtime configuration needs no
    // re-registration. The env var keeps the C ABI unchanged (same precedent
    // as IDFON_IDLE_EXIT_SECS).
    for identity in &wired_here {
        wire_identity(Arc::clone(&transport), Arc::clone(&store), identity.clone());
        wire_sync_identity(Arc::clone(&transport), Arc::clone(&store), identity.clone()).await;
    }
    // Blobs from an earlier run stay fetchable: serve the store on every
    // identity endpoint now, not only after this run's first `put`.
    if let TransportMode::Iroh(manager) = transport.as_ref() {
        for identity in &wired_here {
            serve_stored_blobs(&data_dir, manager, identity);
        }
    }
    start_identities(&store, &transport, started_live, IDENTITY_RETRY_FIRST).await;
    resume_pending_operations(Arc::clone(&store), Arc::clone(&transport));
    if iroh {
        // The outbox clock: a queue whose head's put-off ran out goes again.
        let ticker = {
            let (store, transport) = (Arc::clone(&store), Arc::clone(&transport));
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(OUTBOX_TICK);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    interval.tick().await;
                    let (store, transport) = (Arc::clone(&store), Arc::clone(&transport));
                    let _ = tokio::task::spawn_blocking(move || {
                        // What a full disk refused, once there is room.
                        if let Err(error) = store.lock().expect("store mutex poisoned").save_unsaved() {
                            tracing::debug!(target: "idfon.daemon", error = %error, "saving state still fails");
                        }
                        resume_queued(&store, &transport, None, None, false, 1);
                    })
                    .await;
                }
            })
        };
        store.lock().expect("store mutex poisoned").run.outbox_ticker = Some(AbortOnDrop::new(ticker));
    }
    // Used invites whose links the edge didn't delete last run (swaps.rs).
    links::delete_used_invites_later(Arc::clone(&store));
    // Relay auto-enrollment (idfon-edge/docs/relay-auth.md §6): keeps every identity and
    // peer device endpoint admitted at the relay's auth service. No-op unless
    // IDFON_RELAY_ENROLL_URL is set.
    relay_auth::spawn(Arc::clone(&store));
    let listener = listen(&socket, SOCKET_REQUIRED)?;
    let _cleanup = listener.is_some().then(|| SocketCleanup(socket.clone()));

    let shutdown = Arc::new(tokio::sync::Notify::new());
    let connections = Arc::new(AtomicUsize::new(0));
    if let Some(idle_exit) = idle_exit {
        let connections = Arc::clone(&connections);
        let shutdown = Arc::clone(&shutdown);
        tokio::spawn(async move {
            let mut idle_since: Option<tokio::time::Instant> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if connections.load(Ordering::Relaxed) > 0 {
                    idle_since = None;
                } else {
                    let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= idle_exit {
                        tracing::info!(target: "idfon.daemon", idle_exit = ?idle_exit, "no connected clients; shutting down");
                        shutdown.notify_waiters();
                        return;
                    }
                }
            }
        });
    }
    let serving = async {
        match listener {
            Some(listener) => {
                let ended = accept_loop(
                    listener,
                    store,
                    transport,
                    Arc::clone(&shutdown),
                    Arc::clone(&connections),
                )
                .await;
                match ended {
                    Err(error) if !SOCKET_REQUIRED => {
                        tracing::warn!(target: "idfon.daemon", error = %error, "the RPC socket ended; serving in-process callers only");
                        std::future::pending().await
                    }
                    ended => ended,
                }
            }
            // No socket (`listen`): in-process callers are all there is.
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = serving => result,
        _ = shutdown.notified() => Ok(()),
        result = tokio::signal::ctrl_c() => result.map_err(io::Error::other),
    }
}

/// Whether the daemon is of no use without its socket. Not on an iPhone:
/// the app hosts the daemon and calls it in-process (`request_json`), and
/// nothing else can reach the socket in its sandbox, so a socket that cannot
/// be set up must not take the app's daemon down. Everywhere else (and in
/// the simulator, where the CLI drives the app's daemon through it) the
/// socket is how clients reach the daemon.
const SOCKET_REQUIRED: bool = !cfg!(all(target_os = "ios", not(target_abi = "sim")));

/// Binds the RPC socket (owner-only). `Ok(None)` when it cannot be set up
/// and is not `required`.
fn listen(socket: &Path, required: bool) -> io::Result<Option<UnixListener>> {
    let bound = (|| {
        // The directory first: what answers in somebody else's is not
        // another daemon of ours.
        if let Some(parent) = socket.parent() {
            idfon_config::paths::own_socket_dir(parent)?;
        }
        prepare_socket(socket)?;
        let listener = UnixListener::bind(socket)?;
        #[cfg(unix)]
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    })();
    match bound {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if !required => {
            tracing::warn!(target: "idfon.daemon", socket = %socket.display(), error = %error, "no RPC socket; serving in-process callers only");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// How long accepting pauses when the system is out of what it needs: the
/// client stays in the listener's queue meanwhile, so an error returns at
/// once, over and over.
const ACCEPT_PAUSE: Duration = Duration::from_millis(200);

/// The next client. Running out of descriptors or memory for a moment is
/// waited out: returned, it ended the daemon, its calls and transfers with
/// it. Any other error means the listener itself is gone.
async fn next_client<T, F>(mut accept: impl FnMut() -> F) -> io::Result<T>
where
    F: std::future::Future<Output = io::Result<T>>,
{
    let mut failing = false;
    loop {
        match accept().await {
            Ok(client) => return Ok(client),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::ECONNABORTED | libc::EINTR)
                ) =>
            {
                // Once, not five times a second.
                if !std::mem::replace(&mut failing, true) {
                    tracing::warn!(target: "idfon.daemon", error = %error, "accepting a client failed; trying again");
                }
                tokio::time::sleep(ACCEPT_PAUSE).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn accept_loop(
    listener: UnixListener,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
    shutdown: Arc<tokio::sync::Notify>,
    connections: Arc<AtomicUsize>,
) -> io::Result<()> {
    loop {
        let (stream, _) = next_client(|| listener.accept()).await?;
        let store = Arc::clone(&store);
        let transport = Arc::clone(&transport);
        let shutdown = Arc::clone(&shutdown);
        let connections = Arc::clone(&connections);
        connections.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            // Counts as an active client for the whole connection, which is
            // what long-poll (`wait`) and `events --follow` hold open.
            let _conn = ConnGuard(connections);
            let _client = build_info::ClientGuard::new();
            if let Err(error) = serve(stream, store, transport, shutdown).await {
                tracing::warn!(target: "idfon.daemon", error = %error, "client error");
            }
        });
    }
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn serve(
    mut stream: UnixStream,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
    shutdown: Arc<tokio::sync::Notify>,
) -> io::Result<()> {
    loop {
        let Some(frame) = read_frame(&mut stream).await? else {
            return Ok(());
        };
        let mut request = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => request,
            Err(error) => {
                let response = error_response(
                    "unknown".into(),
                    "protocol",
                    ErrorCode::InvalidJson,
                    error.to_string(),
                    false,
                );
                write_frame(&mut stream, &encode_json(&response).map_err(io::Error::other)?).await?;
                continue;
            }
        };
        // An ambiguous target is refused by the dispatch below.
        let _ = prepare_request(&mut request, &store);
        if request.method == "event.list"
            && request
                .params
                .get("follow")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        {
            let mut follow_request = request;
            loop {
                let response = dispatch_with_transport(follow_request.clone(), &store, Some(&transport));
                write_frame(&mut stream, &encode_json(&response).map_err(io::Error::other)?).await?;
                let ResponseBody::Success { result, .. } = &response.body else {
                    // The same request gets the same refusal (a cursor too
                    // old): the reader is told once, not four times a second.
                    break;
                };
                // Past the events that did not match too: a follower of a
                // rare type fell behind the retained history without them.
                if let (Some(cursor), Some(params)) = (result.get("cursor"), follow_request.params.as_object_mut()) {
                    params.insert("after".into(), cursor.clone());
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            continue;
        }
        if request.method == "daemon.shutdown" {
            let response = success(&request, serde_json::json!({"shutdown": true}));
            write_frame(&mut stream, &encode_json(&response).map_err(io::Error::other)?).await?;
            shutdown.notify_waiters();
            return Ok(());
        }
        let payload = handle_request(request, &store, Some(&transport)).await?;
        write_frame(&mut stream, &payload).await?
    }
}

/// Per-request canonicalization (`rpc::normalize_request`: legacy method
/// names and the `peer` param), then [`route_identity`]. Idempotent.
fn prepare_request(request: &mut Request, store: &Arc<Mutex<Store>>) -> Result<(), Refused> {
    idfon_protocol::rpc::normalize_request(request);
    let state = store.lock().expect("store mutex poisoned");
    qualified_refs(request, &state)?;
    route_identity(request, &state)?;
    endpoint_refs_to_accounts(request, &state);
    Ok(())
}

/// A contact named by one of its endpoint ids is that contact's account:
/// grants, tickets and sessions are keyed on accounts, and a device's
/// endpoint changes with the device (docs/multi-device.md §5). Replaces a
/// contact param that names no contact by id, name or alias but is one
/// contact's endpoint, among the request's identity's contacts
/// ([`contacts::matching`]).
fn endpoint_refs_to_accounts(request: &mut Request, state: &Store) {
    // `web.url` names a device: the edge dials its host as an endpoint.
    if request.method == "web.url" {
        return;
    }
    let identity = request_text(&request.params, "identity");
    let account_of = |reference: &str| -> Option<String> {
        let mut owners = contacts::matching(&state.peers, identity.as_deref(), reference)
            .filter(|(_, how, _)| *how == contacts::Named::Endpoint)
            .map(|(_, _, peer)| &peer.id);
        let owner = owners.next()?;
        owners.all(|other| other == owner).then(|| owner.clone())
    };
    let Some(params) = request.params.as_object_mut() else {
        return;
    };
    for key in CONTACT_REF_PARAMS {
        if let Some(account) = params.get(key).and_then(serde_json::Value::as_str).and_then(account_of) {
            params.insert(key.into(), serde_json::Value::String(account));
        }
    }
    if let Some(members) = params.get_mut("members").and_then(serde_json::Value::as_array_mut) {
        for member in members {
            if let Some(account) = member.as_str().and_then(account_of) {
                *member = serde_json::Value::String(account);
            }
        }
    }
}

/// Why [`prepare_request`] can't route a request.
#[derive(Debug, PartialEq)]
enum Refused {
    /// See [`Ambiguous`].
    Ambiguous,
    /// Contact references naming different cards (`bob@anonymous` beside
    /// `ann@default`), or a card other than the request's `identity`.
    MixedCards,
}

impl From<Ambiguous> for Refused {
    fn from(_: Ambiguous) -> Self {
        Refused::Ambiguous
    }
}

/// The params that hold contact references.
const CONTACT_REF_PARAMS: [&str; 6] = ["to", "peer", "subject", "from", "ref", "peer_id"];

/// The params whose card a request acts as, first present wins: the same
/// targets [`routed_identity`] routes by. Other contact params (the contact
/// being introduced, say) only pick which of your records of them is meant.
fn acting_ref_params(method: &str) -> &'static [&'static str] {
    match method {
        "contact.introduce" => &["to", "ref"],
        "peer.doorbell" | "session.start" | "blob.put" | "blob.get" => &["peer"],
        "policy.set" | "policy.dry_run" => &["subject"],
        "room.create" | "room.update" => &["members"],
        "request.unblock" => &["peer_id"],
        _ => match idfon_protocol::rpc::peer_param_key(method) {
            Some("ref") => &["ref"],
            Some("to") => &["to"],
            Some("subject") => &["subject"],
            Some("from") => &["from"],
            _ => &[],
        },
    }
}

/// Rule 3 (idfon-home docs/identity-cards.md): someone who holds two of your
/// cards is two contacts, one per card, so a reference may name the card:
/// `<ref>@<identity>` (`bob@anonymous`). This strips the card from every
/// contact param (and each of `members`), and a request without `identity`
/// acts as the card its target names ([`acting_ref_params`]). A suffix that
/// is no identity of yours, or a reference that already names a contact as
/// written, is left alone (names may hold `@`). Cards that disagree are
/// [`Refused::MixedCards`], and the request is left as it was.
fn qualified_refs(request: &mut Request, state: &Store) -> Result<(), Refused> {
    let Some(params) = request.params.as_object() else {
        return Ok(());
    };
    let split = |text: &str| -> Option<(String, String)> {
        let (reference, identity) = text.rsplit_once('@')?;
        let qualified = !reference.is_empty()
            && state.identities.iter().any(|item| item.id == identity)
            && contacts::find(&state.peers, None, text).is_none();
        qualified.then(|| (reference.to_owned(), identity.to_owned()))
    };
    // Every (param, member index, plain ref, card) to rewrite.
    let mut found: Vec<(&'static str, Option<usize>, String, String)> = Vec::new();
    for key in CONTACT_REF_PARAMS {
        if let Some((reference, identity)) = params.get(key).and_then(serde_json::Value::as_str).and_then(split) {
            found.push((key, None, reference, identity));
        }
    }
    for (index, member) in params
        .get("members")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some((reference, identity)) = member.as_str().and_then(split) {
            found.push(("members", Some(index), reference, identity));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let acting_key = acting_ref_params(&request.method)
        .iter()
        .find(|key| params.get(**key).is_some_and(|value| !value.is_null()));
    let mut acting: Option<&str> = None;
    for (key, _, _, identity) in &found {
        if Some(key) != acting_key {
            continue;
        }
        match acting {
            Some(existing) if existing != identity => return Err(Refused::MixedCards),
            _ => acting = Some(identity),
        }
    }
    let explicit = params
        .get("identity")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if let (Some(explicit), Some(acting)) = (explicit.as_deref(), acting) {
        if explicit != acting {
            return Err(Refused::MixedCards);
        }
    }
    let acting = acting.map(str::to_owned);
    let found: Vec<(&'static str, Option<usize>, String)> = found
        .into_iter()
        .map(|(key, index, reference, _)| (key, index, reference))
        .collect();
    for (key, index, reference) in found {
        match index {
            Some(index) => request.params[key][index] = serde_json::Value::String(reference),
            None => request.params[key] = serde_json::Value::String(reference),
        }
    }
    if let (Some(acting), None) = (acting, explicit) {
        request.params["identity"] = serde_json::Value::String(acting);
    }
    Ok(())
}

/// A request without `identity` aimed at a contact (or room, key, request)
/// that more than one of your identities knows: acting as either could
/// answer one card's thread as the other, so the caller must pick.
#[derive(Debug, PartialEq)]
struct Ambiguous;

/// Where a request is aimed, for [`routed_identity`]: `None` at nothing
/// bound to an identity, else the one identity, or [`Ambiguous`].
type Route = Option<Result<String, Ambiguous>>;

/// Identity follows the contact (idfon-home docs/identity-cards.md
/// "Identity follows the card"): an explicit `identity` param wins; a request
/// aimed at a contact, a room or a contact request acts as the identity that
/// one is bound to ([`routed_identity`]), filled in here. Anything else
/// carries no `identity`: handlers act as `default` ([`request_identity`]),
/// and lists answer for every identity, each item naming its own. A target
/// more than one identity knows is [`Ambiguous`]: pass `identity`.
fn route_identity(request: &mut Request, state: &Store) -> Result<(), Ambiguous> {
    let Some(params) = request.params.as_object() else {
        return Ok(());
    };
    // An explicit `null` counts as absent, like a missing key.
    if params.get("identity").is_some_and(|value| !value.is_null()) {
        return Ok(());
    }
    if let Some(identity) = routed_identity(state, &request.method, &request.params).transpose()? {
        request.params["identity"] = serde_json::Value::String(identity);
    }
    Ok(())
}

/// The identity a request without `identity` acts as, from what it is aimed
/// at: the contact (`to`, `ref`, `subject`, `from`, `peer`), the room, the
/// held contact request or blocked sender, or the contact whose doorbell
/// key is being sealed to. `None` when it names none of these; [`Ambiguous`]
/// when the reference matches contacts of more than one identity.
fn routed_identity(state: &Store, method: &str, params: &serde_json::Value) -> Route {
    let text = |key: &str| request_text(params, key).filter(|value| !value.is_empty());
    let room = || {
        let room = text("room")?;
        route_of(
            state
                .rooms
                .iter()
                .filter(|item| room_matches(item, &room))
                .map(|item| &item.identity),
        )
    };
    let peer = |key: &str| {
        let reference = text(key)?;
        route_of(contacts::matching(&state.peers, None, &reference).map(|(_, _, peer)| &peer.identity))
    };
    match method {
        // Lists and lookups answer for every identity; `peer.add` binds to
        // the contact's existing identity itself (`peer_add`).
        "peer.add" | "peer.resolve" | "peer.show" | "peer.status" | "event.list" | "event.wait" | "contact.import" => {
            None
        }
        "room.send"
        | "room.leave"
        | "room.update"
        | "room.join"
        | "room.call.join"
        | "room.call.leave"
        | "room.call.status"
        | "room.call.peer_lost" => room(),
        // A new room acts as the one identity every member knows; members
        // that know both leave the choice open (`room_create` refuses a mix).
        "room.create" => {
            let mut shared: Option<Vec<&String>> = None;
            for member in params
                .get("members")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                let known: Vec<&String> = contacts::matching(&state.peers, None, member)
                    .map(|(_, _, peer)| &peer.identity)
                    .collect();
                if known.is_empty() {
                    continue;
                }
                shared = Some(match shared {
                    None => known,
                    Some(shared) => shared.into_iter().filter(|identity| known.contains(identity)).collect(),
                });
            }
            route_of(shared?.into_iter())
        }
        "request.accept" | "request.decline" => {
            let id = text("request_id")?;
            route_of(
                state
                    .contact_requests
                    .iter()
                    .filter(|held| held.request_id == id)
                    .map(|held| &held.identity),
            )
        }
        "request.unblock" => {
            let id = text("peer_id")?;
            route_of(
                state
                    .blocked_senders
                    .iter()
                    .filter(|blocked| blocked.peer_id == id)
                    .map(|blocked| &blocked.identity),
            )
        }
        // The doorbell is sealed by the identity the key's owner knows.
        "doorbell.seal" => {
            let key = text("key")?;
            route_of(
                state
                    .peers
                    .iter()
                    .filter(|peer| peer.doorbell_key.as_deref() == Some(key.as_str()))
                    .map(|peer| &peer.identity),
            )
        }
        // The token is for the chat it goes to (`to`); else the subject's.
        "contact.introduce" => peer("to").or_else(|| peer("ref")),
        "peer.doorbell" | "session.start" | "blob.put" => peer("peer"),
        // A fetch dials from the identity that knows the blob's sender.
        "blob.get" => peer("peer").or_else(|| {
            let ticket: iroh_blobs::ticket::BlobTicket = text("blob_ticket")?.parse().ok()?;
            let provider = ticket.addr().id.to_string();
            route_of(
                state
                    .peers
                    .iter()
                    .filter(|peer| peer.knows_endpoint(&provider))
                    .map(|peer| &peer.identity),
            )
        }),
        "policy.set" | "policy.dry_run" => peer("subject"),
        _ => idfon_protocol::rpc::peer_param_key(method).and_then(peer),
    }
}

/// The [`Route`] for the identities a target's matches are bound to.
fn route_of<'a>(identities: impl Iterator<Item = &'a String>) -> Route {
    let mut found: Option<&String> = None;
    for identity in identities {
        match found {
            Some(existing) if existing != identity => return Some(Err(Ambiguous)),
            _ => found = Some(identity),
        }
    }
    found.cloned().map(Ok)
}

/// The single identity among `identities`; `None` for none or several.
fn one_identity<'a>(identities: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut found: Option<&String> = None;
    for identity in identities {
        match found {
            Some(existing) if existing != identity => return None,
            _ => found = Some(identity),
        }
    }
    found.cloned()
}

/// How often `event.wait` looks again on its own. Every event added wakes it
/// ([`event_log::EventLog::push`]), so this only bounds the delay if one ever
/// didn't.
const EVENT_RECHECK: Duration = Duration::from_secs(2);

/// How long a woken `event.wait` lets the store settle before it looks. An
/// event is added under the store lock, which is held until the save is
/// done: looking at once would only block on it. A burst of events is one
/// look, not one each.
const EVENT_SETTLE: Duration = Duration::from_millis(5);

/// Runs `check` now, and again whenever an event was added, until it says it
/// is done (`true`) or `deadline` passes; then the last answer. The store is
/// locked only to take the signal and by `check` itself, never while waiting.
async fn at_each_event<T>(
    store: &Arc<Mutex<Store>>,
    deadline: tokio::time::Instant,
    mut check: impl FnMut() -> (bool, T),
) -> T {
    loop {
        // Listening starts here, before the look: an event added between the
        // look and the wait still ends the wait.
        let signal = store.lock().expect("store mutex poisoned").events.added();
        let added = signal.notified();
        let (done, answer) = check();
        let now = tokio::time::Instant::now();
        if done || now >= deadline {
            return answer;
        }
        if tokio::time::timeout_at(deadline.min(now + EVENT_RECHECK), added)
            .await
            .is_ok()
        {
            tokio::time::sleep(EVENT_SETTLE).await;
        }
    }
}

/// One request through the feature pipeline — identity defaulting, the
/// `wait` long-poll, the compact payloads, the gateway/provider/web methods,
/// and `dispatch_with_transport` for everything else — returning the encoded
/// response frame. This is the whole feature layer, shared by the two
/// packagings: `idfond` serves it over the unix socket (`serve`) and an
/// embedder calls it in-process (`request_json`). `transport` is optional by
/// design: store-only functions run without one, so local data is never
/// gated on endpoints binding. `events --follow` (multi-frame stream) and
/// `daemon.shutdown` (connection teardown) stay in `serve` — they act on the
/// connection, not on the request.
async fn handle_request(
    mut request: Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> io::Result<Vec<u8>> {
    // An ambiguous target is refused by the dispatch below.
    let _ = prepare_request(&mut request, store);
    if request.method == "event.wait" {
        let timeout = request
            .params
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(30_000)
            .min(300_000);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout);
        let response = at_each_event(store, deadline, || {
            let response = dispatch_with_transport(request.clone(), store, transport);
            let found = matches!(&response.body, ResponseBody::Success { result, .. } if result.get("events").and_then(serde_json::Value::as_array).is_some_and(|events| !events.is_empty()));
            // A refusal (a cursor from another store) is the answer now: it
            // waited out the timeout first, and the reader's reset with it.
            (found || !response.ok, response)
        })
        .await;
        return encode_json(&response).map_err(io::Error::other);
    }
    if request.method == "operation.wait" {
        // Without `timeout_ms` it answers at once (the CLI waits in rounds).
        let timeout = request
            .params
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .min(300_000);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout);
        loop {
            let response = dispatch_with_transport(request.clone(), store, transport);
            if operation_settled(&response) || tokio::time::Instant::now() >= deadline {
                return encode_json(&response).map_err(io::Error::other);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    if request.method == "peer.list.compact" {
        return Ok(compact_peers(
            store,
            request_text(&request.params, "identity").as_deref(),
        ));
    }
    if request.method == "identity.list.compact" {
        return Ok(compact_identities(store));
    }
    if request.method == "gateway.start" {
        let identity = request_identity(&request);
        let response = gateway_start(&request, store, transport, &identity).await;
        return encode_json(&response).map_err(io::Error::other);
    }
    if request.method == "gateway.stop" {
        let identity = request_identity(&request);
        return encode_json(&gateway_stop(&request, store, &identity)).map_err(io::Error::other);
    }
    if request.method == "web.url" {
        return encode_json(&web_url(&request, store)).map_err(io::Error::other);
    }
    if request.method == "file.publish" {
        return encode_json(&files_publish(&request).await).map_err(io::Error::other);
    }
    if request.method == "peer.doorbell" {
        return encode_json(&doorbell::ring_request(&request, store).await).map_err(io::Error::other);
    }
    if request.method == "contact.link" {
        return encode_json(&links::link_request(&request, store, transport).await).map_err(io::Error::other);
    }
    if request.method == "contact.resolve" {
        return encode_json(&links::resolve_request(&request).await).map_err(io::Error::other);
    }
    if request.method == "doorbell.seal" {
        return encode_json(&doorbell::seal_request(&request, store)).map_err(io::Error::other);
    }
    if request.method == "provider.start" {
        let identity = request_identity(&request);
        let response = provider_start(&request, store, transport, &identity).await;
        return encode_json(&response).map_err(io::Error::other);
    }
    if request.method == "provider.stop" {
        let identity = request_identity(&request);
        return encode_json(&provider_stop(&request, store, &identity)).map_err(io::Error::other);
    }
    // WARNING: Regression Zone. `idfon recv --stream` waiting for a call froze
    // its daemon until the wait was over, so the call it waited for could not
    // connect (2026-12-22). Check:
    // `a_request_that_waits_leaves_the_daemon_running`, and the 1:1 halves of
    // idfon-sdk `scripts/stream-e2e.sh` and `video-e2e.sh`.
    let response = blocking(|| dispatch_with_transport(request, store, transport));
    encode_json(&response).map_err(io::Error::other)
}

async fn wire_sync_identity(transport: Arc<TransportMode>, store: Arc<Mutex<Store>>, identity: String) {
    let TransportMode::Iroh(manager) = transport.as_ref() else {
        return;
    };
    let Some(endpoint) = manager.current(&identity) else {
        return;
    };
    let (tx, mut rx) = mpsc::channel::<Connection>(16);
    let guard = endpoint.add_side_channel(SYNC_ALPN, tx);
    store.lock().expect("store mutex poisoned").run.sync_guards.push(guard);
    tokio::spawn(async move {
        let slots = Arc::new(tokio::sync::Semaphore::new(SYNC_CONNECTIONS));
        while let Some(connection) = rx.recv().await {
            let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                connection.close(1u32.into(), b"sync busy");
                continue;
            };
            let store = Arc::clone(&store);
            let identity = identity.clone();
            tokio::spawn(async move {
                let _slot = slot;
                serve_sync(connection, &store, &identity, SYNC_READ_TIMEOUT).await;
            });
        }
    });
}

/// Sync connections served at once per identity; more are closed. Sync is
/// between the user's own few devices, but anyone who knows the endpoint id
/// can connect: the batch is authorized only after it is read.
const SYNC_CONNECTIONS: usize = 8;

/// How long a sync connection has to open its stream and deliver its batch.
const SYNC_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One `idfon/sync/1` connection: one batch, read within `read_timeout`
/// (a connection that sent nothing used to hold its task for ever), admitted
/// by `sync_sender_allowed`, answered with how many events were new.
async fn serve_sync(
    connection: Connection,
    store: &Arc<Mutex<Store>>,
    identity: &str,
    read_timeout: std::time::Duration,
) {
    // One batch on one stream: the peer gets no credit for more.
    connection.set_max_concurrent_uni_streams(0u8.into());
    connection.set_max_concurrent_bi_streams(1u8.into());
    let result = async {
        let remote = connection.remote_id().to_string();
        let (mut send, bytes) = tokio::time::timeout(read_timeout, async {
            let (send, mut recv) = connection.accept_bi().await.map_err(io::Error::other)?;
            let bytes = recv.read_to_end(1024 * 1024).await.map_err(io::Error::other)?;
            Ok::<_, io::Error>((send, bytes))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no sync batch in time"))??;
        let envelope: idfon_protocol::StateSyncEnvelope = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        idfon_core::verify_state_sync(&envelope).map_err(io::Error::other)?;
        let accepted = sync_sender_allowed(
            &store.lock().expect("store mutex poisoned"),
            identity,
            &envelope.account_id,
            &remote,
        );
        if !accepted {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "sync endpoint is not an enrolled account device",
            ));
        }
        let added = merge_state_events(store, identity, &envelope)?;
        let response = serde_json::to_vec(&serde_json::json!({"added": added})).map_err(io::Error::other)?;
        tokio::time::timeout(read_timeout, send.write_all(&response))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the sync answer was not taken in time"))?
            .map_err(io::Error::other)?;
        send.finish().map_err(io::Error::other)?;
        Ok::<(), io::Error>(())
    }
    .await;
    if let Err(error) = result {
        connection.close(1u32.into(), error.to_string().as_bytes());
    }
}

/// Whether `account_id` is the account key of `identity` (any local identity
/// when `None`). State sync is between the user's own devices: every contact
/// can sign a batch with their own key, and a batch can grant capabilities
/// and rewrite or remove peers.
/// Whether `account_id` is one of this store's own identities' keys.
fn is_own_account(state: &Store, account_id: &str) -> bool {
    own_account(state, None, account_id)
}

fn own_account(state: &Store, identity: Option<&str>, account_id: &str) -> bool {
    state.identities.iter().any(|item| {
        identity.is_none_or(|identity| item.id == identity) && item.public_key.as_deref() == Some(account_id)
    })
}

/// `idfon/sync/1` admission: the batch is signed by `identity`'s own account
/// key and arrives from an endpoint enrolled for that account.
fn sync_sender_allowed(state: &Store, identity: &str, account_id: &str, remote: &str) -> bool {
    own_account(state, Some(identity), account_id)
        && state
            .peers
            .iter()
            .any(|peer| peer.identity == identity && peer.id == account_id && peer.knows_endpoint(remote))
}

/// Applies a verified batch's new events (deduplicated by event id) and
/// appends them with local cursors: a remote cursor is the sender's, and
/// keeping it would break cursor order (a `u64::MAX` cursor would freeze
/// every later event's number).
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn merge_synced_events(state: &mut Store, identity: &str, events: &[idfon_protocol::Event]) -> Result<usize, Response> {
    let mut added = 0;
    for event in events {
        if !synced_for(event, identity) || state.events.iter().any(|existing| existing.event_id == event.event_id) {
            continue;
        }
        apply_state_event(state, event)?;
        let number = next_event_number(&state.events);
        let mut event = event.clone();
        event.cursor = format!("cur_{number:020}");
        state.events.push(event);
        added += 1;
    }
    if state.events.len() > EVENT_RETENTION {
        let excess = state.events.len() - EVENT_RETENTION;
        state.events.remove_range(..excess);
    }
    Ok(added)
}

/// The events that sync between a person's own devices: the ones
/// `apply_state_event` can apply. All others stay on their device; one of
/// them (any received message) used to stop the batch at it, half applied.
const SYNCED_EVENTS: &[&str] = &[
    "peer.created",
    "peer.updated",
    "peer.device_added",
    "peer.device_updated",
    "peer.device_removed",
    "peer.removed",
    "grant.created",
    "room.created",
];

/// What `event.sync` sends: `identity`'s events of those types, less the
/// grants since revoked. No event says a grant was revoked, so the other
/// device would allow what this one no longer does.
fn events_to_sync(state: &Store, identity: &str) -> Vec<idfon_protocol::Event> {
    let revoked = |event: &idfon_protocol::Event| {
        event.r#type == "grant.created"
            && serde_json::from_value::<idfon_protocol::CapabilityGrant>(event.data["grant"].clone()).is_ok_and(
                |grant| {
                    !state.grants.iter().any(|held| {
                        held.identity == grant.identity
                            && held.subject == grant.subject
                            && held.capability == grant.capability
                            && held.conversation == grant.conversation
                            && held.revoked_at.is_none()
                    })
                },
            )
    };
    state
        .events
        .iter()
        .filter(|event| synced_for(event, identity) && !revoked(event))
        .cloned()
        .collect()
}

/// Whether an event syncs and is about `identity` alone, the identity whose
/// devices sync it: each device has its own anonymous identity, so another
/// identity's events (or a new identity) never come across.
fn synced_for(event: &idfon_protocol::Event, identity: &str) -> bool {
    event.identity == identity
        && SYNCED_EVENTS.contains(&event.r#type.as_str())
        && event.data.as_object().is_none_or(|data| {
            data.values().all(|value| {
                value
                    .get("identity")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|inner| inner == identity)
            })
        })
}

fn merge_state_events(
    store: &Arc<Mutex<Store>>,
    identity: &str,
    envelope: &idfon_protocol::StateSyncEnvelope,
) -> io::Result<usize> {
    let mut state = store.lock().expect("store mutex poisoned");
    if inbound_hold::refuses(&state.data_dir) {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, inbound_hold::REFUSAL));
    }
    let added = merge_synced_events(&mut state, identity, &envelope.events)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid state event"))?;
    let data_dir = state.data_dir.clone();
    state.save(&data_dir)?;
    Ok(added)
}

/// How long a send that is not `durable` (call signals, presence, typing)
/// has, unless it names its own (`deadline_ms`): past it no attempt starts,
/// one under way is cut off, and the send ends `expired`. Its retries used
/// to run for minutes (each attempt dials every device up to three times
/// for 10 s), so the invite of a call the caller had hung up on could ring
/// minutes later, and a start and a stop, retried apart, could land
/// reversed. The apps' signal-age check reads the receiving daemon's clock
/// at arrival, so it can't catch that. Durable sends wait in the outbox
/// instead and have none.
const SEND_DEADLINE: Duration = Duration::from_secs(30);

/// The longest `deadline_ms` a send may ask for.
const MAX_SEND_DEADLINE_MS: u64 = 10 * 60 * 1000;

/// Where a send ends: delivered; back in the outbox (`Queued`, "not sent
/// yet") for a durable send that failed, unless the receiver refused it for
/// good; or failed.
fn final_send_status(
    delivery: &io::Result<idfon_protocol::MessageAck>,
    durable: bool,
) -> idfon_protocol::OperationStatus {
    match delivery {
        Ok(_) => idfon_protocol::OperationStatus::Delivered,
        Err(error) if durable && !refused(error) => idfon_protocol::OperationStatus::Queued,
        Err(_) => idfon_protocol::OperationStatus::Failed,
    }
}

/// The receiver's refusal behind a failed send (`AckStatus::Rejected`).
fn rejection(error: &io::Error) -> Option<&idfon_protocol::ApiError> {
    match error
        .get_ref()?
        .downcast_ref::<idfon_core::transport::TransportError>()?
    {
        idfon_core::transport::TransportError::Rejected(error) => Some(error),
        _ => None,
    }
}

/// Refused for good: resending the same message gets the same answer. One
/// too long to send at all is; held for another try, it kept every later
/// message to that contact waiting behind it.
fn refused(error: &io::Error) -> bool {
    too_large(error) || rejection(error).is_some_and(|error| !error.retryable)
}

fn too_large(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<idfon_core::transport::TransportError>())
        .is_some_and(|error| matches!(error, idfon_core::transport::TransportError::MessageTooLarge))
}

/// Startup: an identity whose own devices changed since its contacts were
/// last told (a new endpoint key after a transfer, a device enrolled or
/// dropped) sends each contact that keeps sets one [`devices::ANNOUNCEMENT`],
/// in the outbox, so one offline now hears it on a later retry. Silent at
/// both ends: the receiving daemon takes the set in and drops the message,
/// and the apps track only the sends they made. Without it, a contact that
/// can't see the person's presence (whose pings carry the set too) dialed
/// the old phone until the new one messaged them.
fn announce_devices(store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>) {
    let due: Vec<(String, u64, Vec<String>)> = {
        let state = store.lock().expect("store mutex poisoned");
        state
            .identities
            .iter()
            .filter_map(|identity| {
                let version = devices::unannounced(identity)?;
                Some((
                    identity.id.clone(),
                    version,
                    devices::announce_to(&state.peers, identity),
                ))
            })
            .collect()
    };
    for (identity, version, contacts) in due {
        let mut sent = 0;
        for contact in &contacts {
            let request = Request {
                version: PROTOCOL_VERSION,
                id: format!("devices-{version}"),
                method: "message.send".into(),
                params: serde_json::json!({
                    "identity": identity,
                    "to": contact,
                    "text": devices::ANNOUNCEMENT,
                    // One per contact and set: a restart before the version is
                    // marked told finds the queued send, not a second one.
                    "idempotency_key": format!("devices-{version}"),
                    "durable": true,
                    "retries": 2,
                }),
            };
            match send_message(&request, store, Some(transport)).body {
                idfon_protocol::ResponseBody::Success { .. } => sent += 1,
                idfon_protocol::ResponseBody::Failure { error, .. } => {
                    tracing::warn!(target: "idfon.daemon", identity = %identity, error = %error.message, "could not queue a device announcement");
                }
            }
        }
        tracing::info!(target: "idfon.daemon", identity = %identity, version, contacts = contacts.len(), sent, "announced this identity's devices");
        let mut state = store.lock().expect("store mutex poisoned");
        if let Some(entry) = state.identities.iter_mut().find(|entry| entry.id == identity) {
            entry.devices_announced = Some(version);
        }
        state.save_or_warn();
    }
}

/// The outbox's pace (docs/protocol.md "Outbox"). A round of a peer's
/// queue that fails puts its head off: 5 s after the first failure,
/// doubling up to five minutes. A message from the peer, a new send to them
/// or a resume aimed at them makes their queue due at once.
const OUTBOX_FIRST_RETRY_SECS: u64 = 5;
/// The longest wait is about how late a message can be once the peer is
/// back: a Mac that wakes, or an iPhone opened by hand, says nothing to
/// contacts who can't see its presence (everyone, until its user turns that
/// on), so only our own next try finds it.
const OUTBOX_MAX_RETRY_SECS: u64 = 5 * 60;
/// How long a durable send may wait undelivered before it ends `failed`
/// (`failure: too_old`). There is no mailbox: delivery is best effort, and
/// a message to someone gone for two weeks is news no longer.
const OUTBOX_MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;

/// How recent a send an older build failed must be for the heal to queue
/// it again ([`heal_failed_sends`]). Older builds never told the daemon a
/// failed bubble was deleted (a cancel of a failed op is refused), so an
/// older one may be a message the user gave up on: it is marked `too_old`
/// instead of going out days late.
const HEAL_REQUEUE_MAX_AGE_SECS: u64 = 2 * 24 * 60 * 60;
/// How often the run looks for queues whose head is due again.
const OUTBOX_TICK: Duration = Duration::from_secs(5);

/// How long the outbox waits before the next round after `attempts` failed.
fn outbox_retry_after(attempts: u32) -> u64 {
    (OUTBOX_FIRST_RETRY_SECS << attempts.saturating_sub(1).min(16)).min(OUTBOX_MAX_RETRY_SECS)
}

/// An outbox item: a durable send waiting to go.
fn is_outbox_item(operation: &idfon_protocol::Operation) -> bool {
    operation.durable && operation.outbound.is_some() && operation.status == idfon_protocol::OperationStatus::Queued
}

/// Past the outbox's age limit at `now`. A send whose age can't be read
/// counts as past it: unknown is not fresh.
fn outbox_item_too_old(operation: &idfon_protocol::Operation, now: u64) -> bool {
    older_than(operation, now, OUTBOX_MAX_AGE_SECS)
}

/// Created more than `secs` before `now`; an unreadable time counts as
/// older (unknown is not fresh).
fn older_than(operation: &idfon_protocol::Operation, now: u64, secs: u64) -> bool {
    operation
        .created_at
        .parse::<u64>()
        .map_or(true, |queued| now.saturating_sub(queued) > secs)
}

/// The item's next try is still ahead at `now`. A time further ahead than
/// the longest backoff can't have come from one (the clock was set back
/// since): it counts as due, or the queue would wait out the jump.
fn outbox_item_waits(operation: &idfon_protocol::Operation, now: u64) -> bool {
    operation
        .next_attempt_at
        .is_some_and(|at| at > now && at <= now.saturating_add(OUTBOX_MAX_RETRY_SECS))
}

/// A peer's outbox, one queue per (identity, peer).
type OutboxQueue = (String, String);

/// Startup: retry the outbox a previous process left queued or mid-send.
/// Time-bound sends (call signals; not `durable`) it left behind are failed
/// instead: delivered now, an invite or hang-up from a call long over would
/// act on the call the peer is in now. Failed sends an older build left are
/// healed ([`heal_failed_sends`]). The previous process's sends are queued
/// ahead of this start's device announcement, so they leave first.
fn resume_pending_operations(store: Arc<Mutex<Store>>, transport: Arc<TransportMode>) {
    release_interrupted(&store);
    heal_failed_sends(&store);
    // A new phone (Transfer to New iPhone leaves the endpoint key behind)
    // tells its contacts where it is now.
    announce_devices(&store, &transport);
    resume_queued(&store, &transport, None, None, false, 4);
}

/// Sends a previous process left mid-send (`Transmitting`): a durable one
/// goes back to its queue, due now; a time-bound one is failed.
fn release_interrupted(store: &Arc<Mutex<Store>>) {
    let mut state = store.lock().expect("store mutex poisoned");
    let left: Vec<(String, String, bool)> = state
        .operations
        .iter()
        .filter(|operation| {
            operation.status == idfon_protocol::OperationStatus::Transmitting && operation.outbound.is_some()
        })
        .map(|operation| {
            (
                operation.operation_id.clone(),
                operation.identity.clone(),
                operation.durable,
            )
        })
        .collect();
    if left.is_empty() {
        return;
    }
    let (mut requeued, mut expired) = (0, 0);
    for (operation_id, identity, durable) in left {
        if durable {
            set_operation_status(
                &mut state,
                &operation_id,
                &identity,
                idfon_protocol::OperationStatus::Queued,
            );
            requeued += 1;
        } else {
            set_operation_failed(&mut state, &operation_id, &identity, "unreachable");
            expired += 1;
        }
    }
    tracing::info!(target: "idfon.daemon", requeued, expired, "sends left by a previous process: durable ones queued again, time-bound ones failed");
    state.save_or_warn();
}

/// The message a send's idempotency key stands for: the part before the
/// first `:`. The apps send a failed bubble again as `<message key>:<uuid>`,
/// and a group message to each member as `<message key>[:<uuid>]:<member>`
/// (`room.send`).
fn message_key(key: &str) -> &str {
    key.split(':').next().unwrap_or(key)
}

/// Durable sends an older build failed are healed, at start and on every
/// resume. A durable send ends `failed` now only for a reason that stays
/// true (`failure` says which), but older builds failed them for reasons
/// that didn't (a device set the receiver refused, few attempts), and the
/// user's message was lost. One the user sent again since (a newer send of
/// the same message to the same peer, under `<message key>:<uuid>`) is
/// cancelled as superseded; one made within [`HEAL_REQUEUE_MAX_AGE_SECS`]
/// goes back to its queue; an older one is marked `too_old`. Logged.
fn heal_failed_sends(store: &Arc<Mutex<Store>>) {
    let mut state = store.lock().expect("store mutex poisoned");
    let now = now_secs();
    let unexplained: Vec<usize> = state
        .operations
        .iter()
        .enumerate()
        .filter(|(_, operation)| {
            operation.status == idfon_protocol::OperationStatus::Failed
                && operation.durable
                && operation.outbound.is_some()
                && operation.failure.is_none()
        })
        .map(|(index, _)| index)
        .collect();
    if unexplained.is_empty() {
        return;
    }
    let (mut requeued, mut superseded, mut too_old) = (0, 0, 0);
    for index in unexplained {
        let Some(operation) = state.operations.iter().nth(index).cloned() else {
            continue;
        };
        let key = operation.idempotency_key.as_deref().map(message_key);
        let resent = state.operations.iter().skip(index + 1).any(|later| {
            later.identity == operation.identity
                && later.target == operation.target
                && later.outbound.is_some()
                && key.is_some_and(|key| later.idempotency_key.as_deref().map(message_key) == Some(key))
        });
        if resent {
            set_operation_status(
                &mut state,
                &operation.operation_id,
                &operation.identity,
                idfon_protocol::OperationStatus::Cancelled,
            );
            superseded += 1;
        } else if older_than(&operation, now, HEAL_REQUEUE_MAX_AGE_SECS) {
            if let Some(mut stored) = state.operations.get_mut(index) {
                stored.failure = Some("too_old".into());
            }
            too_old += 1;
        } else {
            set_operation_status(
                &mut state,
                &operation.operation_id,
                &operation.identity,
                idfon_protocol::OperationStatus::Queued,
            );
            requeued += 1;
        }
    }
    tracing::info!(target: "idfon.daemon", requeued, superseded, too_old, "healed durable sends an older build failed");
    state.save_or_warn();
}

/// Retry the outbox: start a round of each queue whose head is due (only
/// `target`'s and `identity`'s when given). `target` makes that peer's
/// queue due at once first: a message from them, or a resume aimed at
/// them. `stale` also takes sends a previous process left `Transmitting`
/// ([`release_interrupted`]). Returns how many items wait in the queues
/// whose round this call started.
fn resume_queued(
    store: &Arc<Mutex<Store>>,
    transport: &Arc<TransportMode>,
    target: Option<&str>,
    identity: Option<&str>,
    stale: bool,
    attempts: usize,
) -> usize {
    if stale {
        release_interrupted(store);
    }
    let due: Vec<(OutboxQueue, usize)> = {
        let mut state = store.lock().expect("store mutex poisoned");
        if let Some(target) = target {
            make_due(&mut state, identity, target);
        }
        due_queues(&state, now_secs(), target, identity)
    };
    due.into_iter()
        .filter(|(queue, _)| start_round(store, transport, queue, attempts))
        .map(|(_, waiting)| waiting)
        .sum()
}

/// Clears the put-off of every item waiting for `peer` (of `identity`,
/// when given).
fn make_due(state: &mut Store, identity: Option<&str>, peer: &str) {
    for mut operation in state.operations.iter_mut() {
        if is_outbox_item(&operation)
            && operation.target.as_deref() == Some(peer)
            && identity.is_none_or(|identity| operation.identity == identity)
            && operation.next_attempt_at.is_some()
        {
            operation.next_attempt_at = None;
        }
    }
}

/// The queues whose head (first item, queue order) is due at `now`, with
/// how many items each holds.
fn due_queues(state: &Store, now: u64, target: Option<&str>, identity: Option<&str>) -> Vec<(OutboxQueue, usize)> {
    let mut queues: Vec<(OutboxQueue, bool, usize)> = Vec::new();
    for operation in state.operations.iter().filter(|operation| is_outbox_item(operation)) {
        let Some(peer) = operation.target.as_deref() else {
            continue;
        };
        if target.is_some_and(|target| target != peer)
            || identity.is_some_and(|identity| identity != operation.identity)
        {
            continue;
        }
        match queues
            .iter_mut()
            .find(|((owner, queued), _, _)| *owner == operation.identity && queued == peer)
        {
            Some((_, _, waiting)) => *waiting += 1,
            None => {
                let due = !outbox_item_waits(operation, now) || outbox_item_too_old(operation, now);
                queues.push(((operation.identity.clone(), peer.to_owned()), due, 1));
            }
        }
    }
    queues
        .into_iter()
        .filter(|(_, due, _)| *due)
        .map(|(queue, _, waiting)| (queue, waiting))
        .collect()
}

/// Starts a round of `queue` unless one runs: its items go one at a time,
/// in queue order, so a later control never lands before an earlier one
/// (last writer wins at the receiver). True when this call started it.
fn start_round(
    store: &Arc<Mutex<Store>>,
    transport: &Arc<TransportMode>,
    queue: &OutboxQueue,
    attempts: usize,
) -> bool {
    if !store
        .lock()
        .expect("store mutex poisoned")
        .run
        .outbox_rounds
        .insert(queue.clone())
    {
        return false;
    }
    let round = OutboxRound {
        store: Arc::clone(store),
        queue: Some(queue.clone()),
    };
    let transport = Arc::clone(transport);
    tokio::spawn(async move { round.run(&transport, attempts).await });
    true
}

/// One round of a peer's queue. Its entry in `RunScoped::outbox_rounds`
/// leaves under the same lock as the look for a next item that found none,
/// so a send queued meanwhile either is found or starts its own round; and
/// a round that ends any other way (a panic) still takes it out on drop.
struct OutboxRound {
    store: Arc<Mutex<Store>>,
    queue: Option<OutboxQueue>,
}

/// How an outbox item's attempt ended for its queue.
enum Sent {
    /// Delivered, refused, cancelled or gone: on to the next item.
    Next,
    /// Undelivered: the queue waits behind it.
    Stop,
}

impl Drop for OutboxRound {
    /// A round still holding its queue here ended abnormally (a panic, or
    /// its task dropped mid-send): the item it claimed goes back to
    /// `Queued` at the head, or later items would overtake it until the
    /// next process start released it.
    fn drop(&mut self) {
        if let Some((identity, peer)) = self.queue.take() {
            let mut state = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let claimed: Vec<String> = state
                .operations
                .iter()
                .filter(|operation| {
                    operation.status == idfon_protocol::OperationStatus::Transmitting
                        && operation.durable
                        && operation.outbound.is_some()
                        && operation.identity == identity
                        && operation.target.as_deref() == Some(peer.as_str())
                })
                .map(|operation| operation.operation_id.clone())
                .collect();
            for operation_id in &claimed {
                set_operation_status(
                    &mut state,
                    operation_id,
                    &identity,
                    idfon_protocol::OperationStatus::Queued,
                );
            }
            state.run.outbox_rounds.remove(&(identity, peer));
            if !claimed.is_empty() {
                state.save_or_warn();
            }
        }
    }
}

impl OutboxRound {
    async fn run(mut self, transport: &Arc<TransportMode>, attempts: usize) {
        while let Some((operation, peer)) = self.next() {
            if let Sent::Stop = self.send(transport, operation, peer, attempts).await {
                break;
            }
        }
        // Ended by `next` (nothing due) or by a failed item, under the lock
        // that recorded it.
        self.queue = None;
    }

    /// The queue's next item, claimed (`Transmitting`, its envelope brought
    /// up to date by [`refresh_outbound`]) with the peer to send it to; or
    /// `None`, ending the round, when the queue is empty or its head waits.
    /// Items past the outbox's age limit, and items whose peer is gone, end
    /// `failed` on the way.
    fn next(&mut self) -> Option<(idfon_protocol::Operation, idfon_protocol::Peer)> {
        let (identity, peer_id) = self.queue.clone()?;
        let mut state = self.store.lock().expect("store mutex poisoned");
        let now = now_secs();
        let mut changed = false;
        let found = loop {
            let Some(head) = state
                .operations
                .iter()
                .find(|operation| {
                    is_outbox_item(operation)
                        && operation.identity == identity
                        && operation.target.as_deref() == Some(peer_id.as_str())
                })
                .cloned()
            else {
                break None;
            };
            if outbox_item_too_old(&head, now) {
                tracing::info!(target: "idfon.daemon", identity = %identity, operation_id = %head.operation_id, "outbox send undelivered past the age limit; failed");
                set_operation_failed(&mut state, &head.operation_id, &identity, "too_old");
                changed = true;
                continue;
            }
            let Some(peer) = state
                .peers
                .iter()
                .find(|peer| peer.identity == identity && peer.id == peer_id)
                .cloned()
            else {
                // The peer is gone (deleted): nothing will ever deliver this.
                set_operation_failed(&mut state, &head.operation_id, &identity, "peer_gone");
                changed = true;
                continue;
            };
            if outbox_item_waits(&head, now) {
                break None;
            }
            set_operation_status(
                &mut state,
                &head.operation_id,
                &identity,
                idfon_protocol::OperationStatus::Transmitting,
            );
            let refreshed = refresh_outbound(&state, &head);
            let mut claimed = head;
            if let Some(envelope) = refreshed {
                if let Some(mut stored) = state
                    .operations
                    .iter_mut()
                    .find(|operation| is_send_operation(operation, &claimed.operation_id, &identity))
                {
                    stored.outbound = Some(envelope.clone());
                }
                claimed.outbound = Some(envelope);
            }
            changed = true;
            break Some((claimed, peer));
        };
        if found.is_none() {
            if let Some(queue) = self.queue.take() {
                state.run.outbox_rounds.remove(&queue);
            }
        }
        if changed {
            state.save_or_warn();
        }
        found
    }

    /// Sends one claimed item, up to `attempts` times, and records how it
    /// ended: delivered; failed (refused for good); or back at the head of
    /// its queue, put off by [`outbox_retry_after`], which ends the round.
    async fn send(
        &mut self,
        transport: &Arc<TransportMode>,
        operation: idfon_protocol::Operation,
        peer: idfon_protocol::Peer,
        attempts: usize,
    ) -> Sent {
        let Some(envelope) = operation.outbound.clone() else {
            return Sent::Next;
        };
        let mut result = Err(io::Error::other("no transport attempt"));
        for attempt in 0..attempts.max(1) {
            if is_cancelled(&self.store, &operation.operation_id, &operation.identity) {
                return Sent::Next;
            }
            let transport = Arc::clone(transport);
            let identity = operation.identity.clone();
            let peer = peer.clone();
            let envelope = envelope.clone();
            let policy = operation.delivery.clone();
            result =
                tokio::task::spawn_blocking(move || transport.send(&identity, &peer, &envelope, policy.as_ref(), None))
                    .await
                    .unwrap_or_else(|error| Err(io::Error::other(error)));
            if let Err(error) = &result {
                if refused(error) {
                    tracing::warn!(target: "idfon.daemon", identity = %operation.identity, operation_id = %operation.operation_id, error = %error, "outbox send refused by the receiver");
                }
            }
            if result.as_ref().map_or_else(refused, |_| true) {
                break;
            }
            if attempt + 1 < attempts {
                tokio::time::sleep(std::time::Duration::from_millis(500 << attempt.min(3))).await;
            }
        }
        if result.is_ok() {
            // Delivered: the next wait for them may ring their doorbell
            // again. Only the first send's worker said so, so a peer
            // reached through the outbox stayed spaced out.
            doorbell::delivered(&operation.identity, &peer.id);
        }
        let mut state = self.store.lock().expect("store mutex poisoned");
        let sent = match &result {
            Ok(_) => {
                set_operation_status(
                    &mut state,
                    &operation.operation_id,
                    &operation.identity,
                    idfon_protocol::OperationStatus::Delivered,
                );
                Sent::Next
            }
            Err(error) if refused(error) => {
                set_operation_failed(&mut state, &operation.operation_id, &operation.identity, "refused");
                Sent::Next
            }
            Err(_) => {
                set_operation_status(
                    &mut state,
                    &operation.operation_id,
                    &operation.identity,
                    idfon_protocol::OperationStatus::Queued,
                );
                let now = now_secs();
                if let Some(mut stored) = state
                    .operations
                    .iter_mut()
                    .find(|stored| is_send_operation(stored, &operation.operation_id, &operation.identity))
                {
                    if stored.status == idfon_protocol::OperationStatus::Queued {
                        stored.attempts = stored.attempts.saturating_add(1);
                        stored.next_attempt_at = Some(now + outbox_retry_after(stored.attempts));
                    }
                }
                if let Some(queue) = self.queue.take() {
                    state.run.outbox_rounds.remove(&queue);
                }
                Sent::Stop
            }
        };
        tracing::info!(target: "idfon.daemon", identity = %operation.identity, operation_id = %operation.operation_id, delivered = result.is_ok(), "outbox send finished");
        state.save_or_warn();
        sent
    }
}

/// A queued send's envelope as it leaves now, or `None` when it already
/// is: what it carries outside its signature (this identity's device set,
/// the swap token, the introduction) as the store holds them now; the
/// newest capability ticket a send to this peer carried, when the queued
/// one expired or was replaced since ([`current_ticket`]); and, when this
/// device's endpoint is no longer the one it was signed for, or the ticket
/// changed, signed again (same id, key and content). A send can wait in the
/// outbox for days; frozen at queue time, the messages queued before
/// Transfer to New iPhone left the new phone with the old set, the
/// contact's daemon refused them for good (`devices::vouches`), and the
/// chat was lost; one with a ticket that expired meanwhile was refused too.
/// The receiver's checks are unchanged: the set is the one this identity's
/// key signed for the devices it runs on now, and a ticket is the peer's.
fn refresh_outbound(state: &Store, operation: &idfon_protocol::Operation) -> Option<idfon_protocol::MessageEnvelope> {
    let queued = operation.outbound.as_ref()?;
    let identity = state
        .identities
        .iter()
        .find(|identity| identity.id == operation.identity)?;
    let peer = operation.target.as_deref()?;
    let mut envelope = queued.clone();
    envelope.device_set = identity.device_set.clone();
    envelope.introduction = introductions::pending_token(state, &identity.id, peer);
    envelope.swap = swaps::pending_token(state, &identity.id, peer, introductions::epoch_now());
    envelope.capability_ticket = current_ticket(state, operation, now_secs());
    let moved = identity
        .endpoint_id
        .as_deref()
        .filter(|endpoint| !endpoint.is_empty() && *endpoint != envelope.sender.endpoint_id);
    if moved.is_some() || envelope.capability_ticket != queued.capability_ticket {
        let endpoint = moved.unwrap_or(&envelope.sender.endpoint_id).to_owned();
        let resigned = state
            .identity_key(&identity.id)
            .map_err(|error| error.to_string())
            .and_then(|key| idfon_core::resign_message(&key, endpoint, &envelope).map_err(|error| error.to_string()));
        match resigned {
            Ok(resigned) => envelope = resigned,
            Err(error) => {
                tracing::warn!(target: "idfon.daemon", identity = %identity.id, operation_id = %operation.operation_id, error = %error, "a queued message could not be signed again; it leaves as queued");
                return None;
            }
        }
    }
    if envelope == *queued {
        return None;
    }
    tracing::info!(
        target: "idfon.daemon",
        identity = %identity.id,
        operation_id = %operation.operation_id,
        device_set = envelope.device_set != queued.device_set,
        endpoint = envelope.sender.endpoint_id != queued.sender.endpoint_id,
        ticket = envelope.capability_ticket != queued.capability_ticket,
        "a queued message leaves with what this device holds now"
    );
    Some(envelope)
}

/// The capability ticket a queued send leaves with: the newest one a send
/// to the same peer carried (the app passes the peer's ticket with every
/// send, so a later send carries a rotated one) when it is still good at
/// `now` for this message; else the queued one if still good; else none.
/// An expired ticket is refused by the receiver even when its grant would
/// let the message in, so a ticket that expired in the outbox is dropped.
fn current_ticket(state: &Store, operation: &idfon_protocol::Operation, now: u64) -> Option<String> {
    let queued = operation.outbound.as_ref()?;
    let good = |token: &str| {
        idfon_core::CapabilityTicket::decode(token).is_ok_and(|ticket| {
            !ticket.is_expired(now)
                && ticket
                    .conversation()
                    .is_none_or(|scope| Some(scope) == queued.conversation.as_deref())
        })
    };
    let newest = state
        .operations
        .iter()
        .rev()
        .filter(|other| other.identity == operation.identity && other.target == operation.target)
        .filter_map(|other| other.outbound.as_ref()?.capability_ticket.as_deref())
        .find(|token| good(token));
    match (newest, queued.capability_ticket.as_deref()) {
        (Some(newest), _) => Some(newest.to_owned()),
        (None, Some(token)) if good(token) => Some(token.to_owned()),
        (None, _) => None,
    }
}

/// `operation.resume` — retry the outbox now (all peers, or `target`'s). The
/// app calls it on its own reachability signals (foreground, network change,
/// opening a chat); the daemon also retries a peer's sends when that peer
/// messages us, and every [`OUTBOX_TICK`] a queue whose head is due. Aimed
/// at a peer (or room), it makes their queue due at once. Without a target
/// it is this device's network signal: kept connections are dropped and
/// iroh re-checks its paths, and only queues whose head is due go. Either
/// way, failed sends an older build left are healed first.
fn operation_resume(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    heal_failed_sends(store);
    // A peer first; else a room's id or name resumes what waits for each of
    // its members (a durable `room.send` queues one send per member).
    let targets: Option<Vec<String>> = request_text(&request.params, "target").map(|target| {
        let state = store.lock().expect("store mutex poisoned");
        if let Some(peer) = contacts::find(&state.peers, None, &target) {
            return vec![peer.id.clone()];
        }
        match state.rooms.iter().find(|room| room_matches(room, &target)) {
            Some(room) => room.members.clone(),
            None => vec![target],
        }
    });
    let resumed = match targets {
        Some(targets) => targets
            .iter()
            .map(|target| resume_queued(store, transport, Some(target), None, false, 2))
            .sum(),
        None => {
            if let TransportMode::Iroh(manager) = transport.as_ref() {
                let forgotten = manager.forget_kept();
                tracing::info!(target: "idfon.daemon", forgotten, "resume: kept connections dropped; iroh re-checks its paths");
                let manager = Arc::clone(manager);
                tokio::spawn(async move { manager.network_change().await });
            }
            resume_queued(store, transport, None, None, false, 2)
        }
    };
    success(request, serde_json::json!({"resumed": resumed}))
}

fn spawn_receiver(
    manager: Arc<idfon_core::transport::TransportManager>,
    store: Arc<Mutex<Store>>,
    identity: String,
    transport: Arc<TransportMode>,
) {
    tokio::spawn(async move {
        let receiver_identity = identity.clone();
        let result = manager
            .serve_with_remote_addr(&identity, move |message, remote| {
                let store = Arc::clone(&store);
                let identity = receiver_identity.clone();
                let transport = Arc::clone(&transport);
                async move {
                    // A message from a peer proves it is reachable: retry
                    // whatever is waiting for it in the outbox.
                    let sender = message.sender.peer_id.clone();
                    let message_id = message.message_id.clone();
                    // The connection's view of the sender's address, kept
                    // with a contact request so accepting can dial back. Only
                    // when the authenticated remote is the claimed endpoint.
                    let remote_addr = (remote.id.to_string() == message.sender.endpoint_id)
                        .then(|| serde_json::to_string(&remote).ok())
                        .flatten();
                    let mut params = serde_json::to_value(message)
                        .map_err(|error| idfon_core::transport::TransportError::Failed(error.to_string()))?;
                    params["identity"] = serde_json::Value::String(identity.clone());
                    params[REMOTE_ID_PARAM] = serde_json::Value::String(remote.id.to_string());
                    if let Some(remote_addr) = remote_addr {
                        params[REMOTE_ADDR_PARAM] = serde_json::Value::String(remote_addr);
                    }
                    let request = Request {
                        version: PROTOCOL_VERSION,
                        id: format!("transport-{}", params["message_id"].as_str().unwrap_or("unknown")),
                        method: "message.receive".into(),
                        params,
                    };
                    let response = dispatch(request, &store);
                    // Only what waits on this identity: resending the other
                    // card's queue the moment this one hears from someone
                    // who knows both would tie the two together in time.
                    if response.ok && !sender.is_empty() {
                        resume_queued(&store, &transport, Some(&sender), Some(&identity), false, 2);
                    }
                    match response.body {
                        ResponseBody::Success { result, .. } => Ok(idfon_protocol::MessageAck {
                            message_id: result["message_id"].as_str().unwrap_or_default().into(),
                            status: idfon_protocol::AckStatus::Accepted,
                        }),
                        // Refused: tell the sender why, so it stops resending
                        // what would be refused again.
                        ResponseBody::Failure { error, .. } => Ok(idfon_protocol::MessageAck {
                            message_id,
                            status: idfon_protocol::AckStatus::Rejected(error),
                        }),
                    }
                }
            })
            .await;
        if let Err(error) = result {
            tracing::warn!(target: "idfon.daemon", identity = %identity, error = %error, "iroh receiver stopped");
        }
    });
}

/// Wires the per-identity background work for an already-bound transport:
/// message receiver, MCP inbound relay, gossip, and rooms. Called at startup
/// for the bound set and from `ensure_identity_live` when a lazily-bound
/// identity comes online; a no-op for the fake transport.
fn wire_identity(transport: Arc<TransportMode>, store: Arc<Mutex<Store>>, identity: String) {
    let TransportMode::Iroh(manager) = transport.as_ref() else {
        return;
    };
    room_calls::set_live_transport(&store, Arc::clone(&transport));
    let manager = Arc::clone(manager);
    spawn_receiver(
        Arc::clone(&manager),
        Arc::clone(&store),
        identity.clone(),
        Arc::clone(&transport),
    );
    let mcp_manager = Arc::clone(&manager);
    let mcp_store = Arc::clone(&store);
    let mcp_identity = identity.clone();
    tokio::spawn(async move {
        mcp::spawn_inbound(mcp_manager, mcp_store, mcp_identity).await;
    });
    let gossip_manager = Arc::clone(&manager);
    tokio::spawn(async move {
        if let Some(current) = gossip_manager.current(&identity) {
            current.enable_gossip();
        }
        let rooms = store
            .lock()
            .expect("store mutex poisoned")
            .rooms
            .iter()
            .filter(|room| room.identity == identity)
            .cloned()
            .collect::<Vec<_>>();
        for room in rooms {
            let store = Arc::clone(&store);
            let transport = Arc::clone(&transport);
            tokio::spawn(async move {
                join_gossip_room(room.identity, room.id, room.members, store, transport).await;
            });
        }
    });
}

/// Serves the blob store an earlier run left on `identity`'s endpoint, so
/// the tickets it minted keep working. A no-op without stored blobs.
fn serve_stored_blobs(data_dir: &Path, manager: &idfon_core::transport::TransportManager, identity: &str) {
    let root = data_dir.join("blobs");
    if !root.is_dir() {
        return;
    }
    let Some(identity_transport) = manager.current(identity) else {
        return;
    };
    // Off the daemon runtime: the blob worker blocks on its own.
    tokio::task::spawn_blocking(move || {
        if let Err(error) = blob::run_serve(root, identity_transport) {
            tracing::warn!(target: "idfon.blob", error = %error, "serving stored blobs failed");
        }
    });
}

/// Serializes first binds: two first uses at once would bind an identity
/// twice.
// carried-state: scope=process, ends=holds no data: a lock only, released when ensure_identity_live returns
static IDENTITY_BIND: Mutex<()> = Mutex::new(());

/// Starts `identity`'s endpoint if it isn't running, with everything startup
/// wires for a bound identity: receiver, MCP relay, gossip and rooms, own
/// device sync, stored blobs, its direct-path gate and relay admission. The
/// anonymous identity starts here on first use. A no-op once bound, and for
/// the fake transport. Blocks on the daemon runtime (multi-thread).
fn ensure_identity_live(store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>, identity: &str) -> io::Result<()> {
    let TransportMode::Iroh(manager) = transport.as_ref() else {
        return Ok(());
    };
    if manager.current(identity).is_some() {
        return Ok(());
    }
    let _bind = IDENTITY_BIND.lock().unwrap_or_else(|poison| poison.into_inner());
    if manager.current(identity).is_some() {
        return Ok(());
    }
    let (key, data_dir) = {
        let state = store.lock().expect("store mutex poisoned");
        if !state.identities.iter().any(|item| item.id == identity) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "unknown identity"));
        }
        (state.endpoint_key(identity)?, state.data_dir.clone())
    };
    let endpoint_id = transport.ensure_identity(identity, key.secret_bytes())?;
    {
        let mut state = store.lock().expect("store mutex poisoned");
        if let Some(item) = state.identities.iter_mut().find(|item| item.id == identity) {
            item.endpoint_id = endpoint_id;
        }
        // Also fills the new endpoint's direct-path gate. A failed save
        // must not leave the endpoint bound but deaf: wire it anyway.
        if let Err(error) = state.save(&data_dir) {
            tracing::warn!(target: "idfon.daemon", identity, "identity endpoint started unsaved: {error}");
        }
    }
    // wire_identity locks the store itself: never call it holding the lock.
    wire_identity(Arc::clone(transport), Arc::clone(store), identity.to_owned());
    block_on_runtime(wire_sync_identity(
        Arc::clone(transport),
        Arc::clone(store),
        identity.to_owned(),
    ));
    serve_stored_blobs(&data_dir, manager, identity);
    // Its endpoint id is now one to admit at the relay.
    relay_auth::poke();
    tracing::info!(target: "idfon.daemon", identity, "identity endpoint started");
    Ok(())
}

/// The first wait before an identity whose endpoint did not start is tried
/// again; each further one doubles it, up to [`IDENTITY_RETRY_MAX`].
const IDENTITY_RETRY_FIRST: Duration = Duration::from_secs(5);
const IDENTITY_RETRY_MAX: Duration = Duration::from_secs(5 * 60);

/// Starts `identities`' endpoints at launch. One that fails (no socket to be
/// had, a key that cannot be read yet) is tried again until it runs: nothing
/// else starts it before the owner uses that identity, and until then
/// everyone who holds its card cannot reach them.
async fn start_identities(
    store: &Arc<Mutex<Store>>,
    transport: &Arc<TransportMode>,
    identities: Vec<String>,
    first_retry: Duration,
) {
    let mut waiting = start_each_identity(store, transport, identities).await;
    if waiting.is_empty() {
        return;
    }
    let retries = {
        let (store, transport) = (Arc::clone(store), Arc::clone(transport));
        tokio::spawn(async move {
            let mut pause = first_retry;
            while !waiting.is_empty() {
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(IDENTITY_RETRY_MAX);
                waiting = start_each_identity(&store, &transport, waiting).await;
            }
        })
    };
    store.lock().expect("store mutex poisoned").run.identity_retries = Some(AbortOnDrop::new(retries));
}

/// Starts each of `identities`' endpoints; the ones that did not start.
async fn start_each_identity(
    store: &Arc<Mutex<Store>>,
    transport: &Arc<TransportMode>,
    identities: Vec<String>,
) -> Vec<String> {
    let mut failed = Vec::new();
    for identity in identities {
        let started = tokio::spawn({
            let (store, transport, identity) = (Arc::clone(store), Arc::clone(transport), identity.clone());
            // On a runtime worker: it blocks in place.
            async move { ensure_identity_live(&store, &transport, &identity) }
        });
        if let Err(error) = started.await.map_err(io::Error::other).flatten() {
            tracing::warn!(target: "idfon.daemon", %identity, "an identity endpoint did not start; will retry: {error}");
            failed.push(identity);
        }
    }
    failed
}

/// Before an identity's own card leaves the device (`contact.export`,
/// `contact.ticket`, `contact.link`): its endpoint runs, and the anonymous
/// identity records that its card is out, so its endpoint starts with the
/// daemon from then on. An unknown identity is left to the caller's lookup.
fn hand_out_card(
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    identity_ref: &str,
) -> io::Result<()> {
    let Some(transport) = transport else {
        return Ok(());
    };
    let identity = {
        let state = store.lock().expect("store mutex poisoned");
        match state.find_identity(identity_ref) {
            Some(identity) => identity.id.clone(),
            None => return Ok(()),
        }
    };
    ensure_identity_live(store, transport, &identity)?;
    let mut state = store.lock().expect("store mutex poisoned");
    let data_dir = state.data_dir.clone();
    match state
        .identities
        .iter_mut()
        .find(|item| item.id == identity && item.anonymous && !item.handed_out)
    {
        Some(item) => {
            item.handed_out = true;
            state.save(&data_dir)
        }
        None => state.save_unsaved(),
    }
}

/// Resolves the request's `identity` param to the stored identity id (same
/// lookup as message.send; falls back to the raw ref).
fn resolved_identity_id(request: &Request, store: &Arc<Mutex<Store>>) -> String {
    identity_id_of(&store.lock().expect("store mutex poisoned"), &request_identity(request))
}

/// The endpoint ids (primary and devices) `live.answer` accepts calls from.
/// Without `from`: every contact of the identity. With `from`: the one
/// contact it names (id, name, alias or endpoint id), so a caller on any of
/// that contact's devices gets through; a name that matches more than one
/// contact is refused, never guessed. A `from` that names no contact but is
/// an endpoint id stays a caller of its own (answering a stranger by id is a
/// local choice, and the e2e scripts rely on it).
fn answer_callers(state: &Store, identity_id: &str, from: Option<&str>) -> Result<Vec<String>, (ErrorCode, String)> {
    let endpoints = |peer: &idfon_protocol::Peer| {
        let devices = peer.devices.iter().map(|device| device.endpoint_id.clone());
        peer.endpoint_id.iter().cloned().chain(devices).collect::<Vec<_>>()
    };
    let is_endpoint = |id: &str| id.parse::<iroh::EndpointId>().is_ok();
    let mut ids = match from {
        None => state
            .peers
            .iter()
            .filter(|peer| peer.identity == identity_id)
            .flat_map(endpoints)
            .collect(),
        Some(reference) => match find_peer(state, Some(identity_id), reference) {
            Ok(peer) => {
                let mut ids = endpoints(peer);
                // A caller named by an endpoint id is accepted as before.
                if is_endpoint(reference) {
                    ids.push(reference.to_owned());
                }
                if ids.is_empty() {
                    return Err((
                        ErrorCode::InvalidRequest,
                        format!("contact {reference:?} has no endpoint id to answer"),
                    ));
                }
                ids
            }
            Err(PeerLookup::NotFound) if is_endpoint(reference) => vec![reference.to_owned()],
            Err(PeerLookup::NotFound) => return Err((ErrorCode::InvalidRequest, "peer not found".into())),
            Err(PeerLookup::Ambiguous) => return Err((ErrorCode::AmbiguousPeer, "peer reference is ambiguous".into())),
        },
    };
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Resolves the dial target peer (MessageSend grant enforced, matching the
/// message path) and hands the serialized endpoint address to the live dial
/// handler, which dials from the identity's own endpoint: the callee answers
/// only callers it knows by endpoint id.
fn live_dial_dispatch(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let Some(to) = request_text(&request.params, "to").filter(|value| !value.is_empty()) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "to is required (peer reference)".into(),
            false,
        );
    };
    let state = store.lock().expect("store mutex poisoned");
    // The contact's identity (`route_identity`) or an explicit one.
    let identity_id = identity_id_of(&state, &request_identity(request));
    let Some(peer) = contacts::find(&state.peers, Some(&identity_id), &to) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    };
    let has_grant = state.grants.iter().any(|grant| {
        grant.identity == identity_id
            && grant.subject == peer.id
            && grant.capability == idfon_protocol::Capability::MessageSend
            && in_force(grant)
    });
    if !has_grant {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            "media.live.dial requires a message.send grant to the peer".into(),
            false,
        );
    }
    let delivery = request
        .params
        .get("delivery")
        .cloned()
        .and_then(|value| serde_json::from_value::<idfon_protocol::DeliveryPolicy>(value).ok());
    if matches!(
        delivery.as_ref().map(|policy| &policy.mode),
        Some(idfon_protocol::DeliveryMode::All)
    ) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "live calls require one endpoint or failover, not fan-out".into(),
            false,
        );
    }
    let targets = dialable(peer).dial_targets_with(delivery.as_ref());
    if targets.is_empty() {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer has no endpoint address".into(),
            false,
        );
    }
    drop(state);
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let Some(transport) = transport.current_transport(&identity_id) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "no transport for identity".into(),
            false,
        );
    };
    let mut last = None;
    for (_, address) in targets {
        let response = live::live_dial(request, &address, Arc::clone(&transport));
        if response.ok {
            return response;
        }
        last = Some(response);
    }
    last.expect("dial targets is non-empty")
}

/// A card's dial address (`relay-gate` builds): the relay URL only, so a
/// card doesn't hand out IP addresses (security review H10), unless `direct`
/// asks for ours (Nearby exchange, test tools). Another person's stored IPs
/// are never passed on: [`peer_card`] always strips them.
fn card_address(endpoint_addr: String, direct: bool) -> String {
    #[cfg(feature = "relay-gate")]
    {
        if !direct {
            if let Ok(mut addr) = serde_json::from_str::<iroh::EndpointAddr>(&endpoint_addr) {
                addr.addrs.retain(|addr| addr.is_relay());
                return serde_json::to_string(&addr).expect("endpoint address serializes");
            }
        }
    }
    let _ = direct;
    endpoint_addr
}

/// The store's newest migration ([`Store::migrate`]).
const SCHEMA_VERSION: u32 = 5;

/// How long a contact's direct (IP) addresses are dialed, and shared on
/// their card, after we learned them. Phones change networks, and a stored
/// IP outlives the network it was on: dialing it costs a timeout at best
/// and reaches whoever has that address now at worst. Past this, or when
/// it is unknown when they were learned (stored before 2026-12-20), only
/// the relay and the endpoint id are used, and iroh finds the current
/// paths through our relays. Every message that comes straight from a
/// contact's device learns its addresses again ([`learn_address`]).
const DIRECT_ADDRESS_KEEP_SECS: u64 = 7 * 24 * 3600;

/// `endpoint_addr` without its direct addresses when they were learned more
/// than [`DIRECT_ADDRESS_KEEP_SECS`] ago, or at an unknown time; the relay
/// and the id stay. A value that is no endpoint address stays as it is.
fn fresh_address(endpoint_addr: &str, learned_at: Option<u64>, now: u64) -> String {
    if learned_at.is_some_and(|at| now.saturating_sub(at) <= DIRECT_ADDRESS_KEEP_SECS) {
        return endpoint_addr.to_owned();
    }
    let Ok(mut addr) = serde_json::from_str::<EndpointAddr>(endpoint_addr) else {
        return endpoint_addr.to_owned();
    };
    if !addr.addrs.iter().any(|addr| addr.is_ip()) {
        return endpoint_addr.to_owned();
    }
    addr.addrs.retain(|addr| !addr.is_ip());
    serde_json::to_string(&addr).expect("endpoint address serializes")
}

/// `peer` as it is dialed: each device's address [`fresh_address`], and only
/// ever an address of that device ([`devices::address_for`]).
fn dialable(peer: &idfon_protocol::Peer) -> idfon_protocol::Peer {
    let now = now_secs();
    let mut peer = peer.clone();
    if let Some(address) = peer.endpoint_addr.as_mut() {
        *address = fresh_address(address, peer.endpoint_addr_at, now);
        if let Some(endpoint) = peer.endpoint_id.as_deref() {
            *address = devices::address_for(endpoint, std::mem::take(address));
        }
    }
    for device in &mut peer.devices {
        if let Some(address) = device.endpoint_addr.as_mut() {
            *address = fresh_address(address, device.endpoint_addr_at, now);
            *address = devices::address_for(&device.endpoint_id, std::mem::take(address));
        }
    }
    peer
}

/// A message that came straight from `endpoint`, one of `peer_id`'s stored
/// devices: keep the connection's view of its address (`address`, which
/// the transport sets only when the QUIC remote is that endpoint), dated,
/// so its direct addresses stay fresh while the contact is in touch. Never
/// adds an endpoint (those come only from the signed device set). Rewrites
/// only a changed address or one learned over a day ago. Returns whether
/// the store changed.
fn learn_address(state: &mut Store, peer_id: &str, endpoint: &str, address: &str) -> bool {
    const RELEARN_SECS: u64 = 24 * 3600;
    if address.len() > MAX_REQUEST_ADDR_BYTES
        || !serde_json::from_str::<EndpointAddr>(address).is_ok_and(|parsed| parsed.id.to_string() == endpoint)
    {
        return false;
    }
    let now = now_secs();
    let stale = |stored: &Option<String>, at: Option<u64>| {
        stored.as_deref() != Some(address) || at.is_none_or(|at| now.saturating_sub(at) > RELEARN_SECS)
    };
    let mut changed = false;
    for peer in state.peers.iter_mut().filter(|peer| peer.id == peer_id) {
        if peer.endpoint_id.as_deref() == Some(endpoint) {
            if stale(&peer.endpoint_addr, peer.endpoint_addr_at) {
                peer.endpoint_addr = Some(address.to_owned());
                peer.endpoint_addr_at = Some(now);
                changed = true;
            }
        } else if let Some(device) = peer.devices.iter_mut().find(|device| device.endpoint_id == endpoint) {
            if stale(&device.endpoint_addr, device.endpoint_addr_at) {
                device.endpoint_addr = Some(address.to_owned());
                device.endpoint_addr_at = Some(now);
                changed = true;
            }
        }
    }
    changed
}

/// The request's `direct` flag: include our IP addresses in the card.
fn request_direct(request: &Request) -> bool {
    request
        .params
        .get("direct")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn contact_ticket_value(
    state: &Store,
    transport: Option<&Arc<TransportMode>>,
    identity_id: &str,
    direct: bool,
) -> Option<idfon_protocol::ContactTicket> {
    let identity = state.identities.iter().find(|identity| identity.id == identity_id)?;
    let endpoint_id = identity.endpoint_id.clone()?;
    let endpoint_addr = String::from_utf8(transport?.endpoint_ticket_for(identity_id)?).ok()?;
    let endpoint_addr = card_address(endpoint_addr, direct);
    Some(idfon_protocol::ContactTicket {
        device_set: identity.device_set.clone(),
        version: 1,
        account_id: identity.public_key.clone()?,
        endpoint_id,
        endpoint_addr,
        label: Some(identity.name.clone()),
        device_class: None,
        capabilities: vec!["chat".into(), "live_audio".into(), "live_video".into()],
        share: identity.share.clone(),
    })
}

/// A saved peer's bare card (what `contact.export {ref}` and
/// `contact.introduce` share): id, address, name and the peer's sharing
/// preference; never capabilities. `None` without a dial address. With
/// `relay-gate`, the address keeps the relay URL only: their IPs are theirs
/// to share.
fn peer_card(peer: &idfon_protocol::Peer) -> Option<idfon_protocol::ContactTicket> {
    let peer = dialable(peer);
    Some(idfon_protocol::ContactTicket {
        device_set: peer.device_set.clone(),
        version: 1,
        account_id: peer.id.clone(),
        endpoint_id: peer.endpoint_id.clone()?,
        endpoint_addr: card_address(peer.endpoint_addr.clone()?, false),
        label: Some(peer.name.clone()),
        device_class: None,
        capabilities: vec![],
        share: peer.share.clone(),
    })
}

/// `contact.export`: a vCard 3.0 card carrying this identity's contact ticket,
/// or a saved peer's (`ref`). The card embeds the ticket twice —
/// `X-IDFON-TICKET` and the `idfon://add/<base64url>` deep link that survives
/// an AirDrop round-trip through the Contacts app (docs/contact-exchange.md).
fn contact_export(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let reference = request_text(&request.params, "ref");
    if reference.is_none() {
        if let Err(error) = hand_out_card(store, transport, &request_identity(request)) {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            );
        }
    }
    let swap = request
        .params
        .get("swap")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if swap && reference.is_some() {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "swap is for your own card (leave out ref)".into(),
            false,
        );
    }
    let mut state = store.lock().expect("store mutex poisoned");
    let ticket = match reference {
        None => {
            // An identity's own card: `identity` names the line by id or name
            // (like `status`), defaulting to `default`.
            let bound = state
                .find_identity(&request_identity(request))
                .and_then(|identity| contact_ticket_value(&state, transport, &identity.id, request_direct(request)));
            match bound {
                Some(ticket) => ticket,
                None => {
                    return error_response(
                        request.id.clone(),
                        &request.method,
                        ErrorCode::InvalidRequest,
                        "identity has no bound endpoint".into(),
                        false,
                    )
                }
            }
        }
        Some(reference) => {
            let peer = contacts::find(&state.peers, None, &reference);
            let Some(card) = peer.and_then(peer_card) else {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "peer has no endpoint address".into(),
                    false,
                );
            };
            card
        }
    };
    // The QR code on screen: a swap token for whoever scans it in the next
    // ten minutes (swaps.rs). The vCard stays a plain card.
    if swap {
        let identity = state
            .find_identity(&request_identity(request))
            .map(|identity| identity.id.clone())
            .unwrap_or_default();
        let minted = swaps::mint(
            &mut state,
            &identity,
            swaps::VIA_QR,
            swaps::QR_TTL_SECS,
            introductions::epoch_now(),
        )
        .and_then(|minted| {
            let data_dir = state.data_dir.clone();
            state.save(&data_dir).map(|()| minted)
        });
        let (token, expires) = match minted {
            Ok(minted) => minted,
            Err(error) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::Internal,
                    format!("minting the swap token: {error}"),
                    true,
                )
            }
        };
        drop(state);
        let link = idfon_protocol::AddLink {
            contact: ticket.clone(),
            intro: None,
            swap: Some(token),
        };
        return success(
            request,
            serde_json::json!({
                "vcard": idfon_protocol::vcf::contact_ticket_vcard(&ticket),
                "link": idfon_protocol::vcf::add_link(&link),
                "expires": expires,
            }),
        );
    }
    drop(state);
    success(
        request,
        serde_json::json!({
            "vcard": idfon_protocol::vcf::contact_ticket_vcard(&ticket),
            "link": idfon_protocol::vcf::contact_ticket_link(&ticket),
        }),
    )
}

/// `contact.import`: adds every idfon card in a vCard file as a peer (the
/// existing `peer.add` upsert per card; a card that fails validation aborts
/// the import, and re-importing is idempotent). Cards without a ticket are
/// skipped by the parser.
fn contact_import(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(text) = request_text(&request.params, "text") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "text is required".into(),
            false,
        );
    };
    let links = match idfon_protocol::vcf::vcard_add_links(&text) {
        Ok(links) => links,
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                message,
                false,
            )
        }
    };
    let mut peers = Vec::new();
    for link in links {
        let mut params = serde_json::json!({"contact_ticket": link.contact});
        if let Some(intro) = link.intro {
            params["intro"] = serde_json::to_value(intro).expect("introduction serializes");
        }
        if let Some(identity) = request_text(&request.params, "identity") {
            params["identity"] = identity.into();
        }
        let call = Request {
            version: PROTOCOL_VERSION,
            id: request.id.clone(),
            method: "peer.add".into(),
            params,
        };
        let response = peer_add(&call, store, transport);
        let ResponseBody::Success { result, .. } = response.body else {
            return response;
        };
        peers.push(result["peer"].clone());
    }
    success(request, serde_json::json!({"peers": peers}))
}

fn contact_ticket(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let identity = request_identity(request);
    if let Err(error) = hand_out_card(store, Some(transport), &identity) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    let state = store.lock().expect("store mutex poisoned");
    let identity = identity_id_of(&state, &identity);
    match contact_ticket_value(&state, Some(transport), &identity, request_direct(request)) {
        Some(ticket) => success(
            request,
            serde_json::to_value(ticket).expect("contact ticket serializes"),
        ),
        None => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "identity has no bound endpoint".into(),
            false,
        ),
    }
}

/// One loopback gateway per identity, started on demand by `gateway.start`.
struct GatewayInstance {
    addr: std::net::SocketAddr,
    token: String,
    /// Routing mode the instance was built with (`direct`/`edge`/`auto`).
    prefer: String,
    // Dropped (and thus aborted) with the registry entry.
    _handle: GatewayHandle,
}

/// Direct-vs-edge routing for the loopback gateway. `Auto` is direct-first with
/// an edge fallback when `IDFON_EDGE_URL` is set (P2 hybrid).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prefer {
    Direct,
    Edge,
    Auto,
}

impl Prefer {
    fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("direct") => Self::Direct,
            Some("edge") => Self::Edge,
            _ => Self::Auto,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Edge => "edge",
            Self::Auto => "auto",
        }
    }
}

/// The gateway's backend, chosen by [`Prefer`]. A concrete enum because
/// `Backend`'s `async fn` is not object-safe.
enum GatewayBackend {
    Direct(IrohBackend),
    Edge(EdgeToDevice),
    Auto(FallbackBackend<IrohBackend, EdgeToDevice>),
}

impl Backend for GatewayBackend {
    async fn fetch(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        match self {
            Self::Direct(backend) => backend.fetch(caller, account, path).await,
            Self::Edge(backend) => backend.fetch(caller, account, path).await,
            Self::Auto(backend) => backend.fetch(caller, account, path).await,
        }
    }
}

/// Edge base URL + opaque credentials from the environment. An empty URL means
/// no edge leg.
fn edge_config() -> (Option<String>, Vec<(String, String)>) {
    let base = idfon_config::get("IDFON_EDGE_URL");
    let mut headers = Vec::new();
    if let Some(token) = idfon_config::get("IDFON_EDGE_TOKEN") {
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
    }
    if let Some(ticket) = idfon_config::get("IDFON_EDGE_TICKET") {
        headers.push(("x-idfon-ticket".to_owned(), ticket));
    }
    (base, headers)
}

/// The edge leg. The edge dials the ref in the URL as an endpoint, and a
/// contact's account key is not one (docs/multi-device.md §5): a ref naming
/// a contact of `identity` goes to the edge as its device's endpoint id
/// ([`device_ref`]); any other ref as given.
struct EdgeToDevice {
    edge: EdgeBackend,
    store: Arc<Mutex<Store>>,
    identity: String,
}

impl Backend for EdgeToDevice {
    async fn fetch(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        let device = {
            let state = self.store.lock().expect("store mutex poisoned");
            device_ref(&state, Some(&self.identity), account)
        };
        self.edge.fetch(caller, &device, path).await
    }
}

/// The endpoint id an edge URL names for `reference`: the device of one of
/// your identities (by account key or handle) or of a contact (by id, name,
/// alias or endpoint; of `identity` when given), else `reference` itself.
fn device_ref(state: &Store, identity: Option<&str>, reference: &str) -> String {
    let own = state.identities.iter().find(|own| {
        own.public_key
            .as_deref()
            .is_some_and(|key| key.eq_ignore_ascii_case(reference) || idfon_core::account_alias(key) == reference)
    });
    own.and_then(|own| own.endpoint_id.clone())
        .or_else(|| contacts::find(&state.peers, identity, reference).and_then(|peer| peer.endpoint_id.clone()))
        .unwrap_or_else(|| reference.to_owned())
}

/// Builds the gateway backend for `prefer`. `Edge` without `IDFON_EDGE_URL` is
/// an operator error; `Auto` degrades to direct.
fn gateway_backend(
    direct: IrohBackend,
    prefer: Prefer,
    store: Arc<Mutex<Store>>,
    identity: &str,
) -> Result<GatewayBackend, String> {
    let (base, headers) = edge_config();
    let edge = |base: String| -> Result<EdgeToDevice, String> {
        Ok(EdgeToDevice {
            edge: EdgeBackend::new(base, headers.clone()).map_err(|error| error.to_string())?,
            store: store.clone(),
            identity: identity.to_owned(),
        })
    };
    match prefer {
        Prefer::Direct => Ok(GatewayBackend::Direct(direct)),
        Prefer::Edge => {
            let base = base.ok_or("--prefer edge requires IDFON_EDGE_URL")?;
            Ok(GatewayBackend::Edge(edge(base)?))
        }
        Prefer::Auto => match base {
            Some(base) => Ok(GatewayBackend::Auto(FallbackBackend::new(direct, edge(base)?))),
            None => Ok(GatewayBackend::Direct(direct)),
        },
    }
}

/// Resolves an `idfon://` account ref against the peer store, exactly as
/// `peer.show` and message send do: id, name, alias, or endpoint id. Uses the
/// peer's dial target, so multi-device routing is preserved.
struct PeerStoreResolver {
    store: Arc<Mutex<Store>>,
    identity: String,
}

impl AccountResolver for PeerStoreResolver {
    fn resolve(&self, account: &str) -> Option<EndpointAddr> {
        let state = self.store.lock().expect("store mutex poisoned");
        let peer = contacts::find(&state.peers, Some(&self.identity), account)?;
        let (_, address) = dialable(peer).dial_targets().into_iter().next()?;
        serde_json::from_str(&address).ok()
    }
}

/// The loopback gateway is bearer-token gated; the token is the boundary and is
/// only handed out over the 0600 daemon socket.
struct TokenOnly;

impl Authorizer for TokenOnly {
    fn authorize(&self, caller: &Caller, account: &str, path: &str) -> bool {
        caller.scope.as_ref().is_none_or(|scope| scope.allows(account, path))
    }
}

/// Binds a loopback gateway for `identity` using its live iroh transport.
///
/// ponytail: the endpoint is captured at start, so `transport.rebind` leaves it
/// stale; restart the gateway after a rebind once anything rebinds in practice.
async fn start_gateway(
    store: Arc<Mutex<Store>>,
    identity: &str,
    transport: &Arc<IrohTransport>,
    prefer: Prefer,
) -> io::Result<GatewayInstance> {
    let direct = IrohBackend::new(
        transport,
        PeerStoreResolver {
            store: store.clone(),
            identity: identity.to_owned(),
        },
    )
    .map_err(io::Error::other)?;
    let backend = gateway_backend(direct, prefer, store, identity).map_err(io::Error::other)?;
    let token = idfon_core::IdentityKey::generate().encode();
    let handle = idfon_gateway::serve(
        GatewayConfig {
            auth: Some(std::sync::Arc::new(StaticToken::new(token.clone()))),
            strict_origin: true,
            ..GatewayConfig::default()
        },
        backend,
        TokenOnly,
    )
    .await?;
    Ok(GatewayInstance {
        addr: handle.local_addr(),
        token,
        prefer: prefer.as_str().to_owned(),
        _handle: handle,
    })
}

fn scoped_gateway_token(secret: &str, account: &str, path: &str) -> Option<String> {
    let path_prefix = resource_scope_path(path)?;
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs()
        .saturating_add(3600);
    issue_scoped_token(secret, account, &path_prefix, expires_at)
}

fn gateway_value(identity: &str, addr: std::net::SocketAddr, token: &str, prefer: &str) -> serde_json::Value {
    serde_json::json!({
        "identity": identity,
        "addr": addr.to_string(),
        "url": format!("http://127.0.0.1:{}/", addr.port()),
        "token": token,
        "prefer": prefer,
    })
}

/// Idempotently starts the identity's gateway and returns its address + token.
async fn gateway_start(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    identity: &str,
) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let scoped_to = match (
        request_text(&request.params, "account"),
        request_text(&request.params, "path"),
    ) {
        (None, None) => None,
        (Some(account), Some(path)) if !account.is_empty() => Some((account, path)),
        _ => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "gateway.start account and path must be supplied together".into(),
                false,
            )
        }
    };
    if scoped_to
        .as_ref()
        .is_some_and(|(_, path)| resource_scope_path(path).is_none())
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "gateway.start path must be a safe absolute resource path".into(),
            false,
        );
    }
    let prefer = Prefer::parse(request_text(&request.params, "prefer").as_deref());
    let running = {
        let state = store.lock().expect("store mutex poisoned");
        state
            .run
            .gateways
            .get(identity)
            .map(|instance| (instance.prefer.clone(), instance.addr, instance.token.clone()))
    };
    if let Some((instance_prefer, instance_addr, instance_token)) = running {
        if instance_prefer == prefer.as_str() {
            let token = scoped_to.as_ref().map_or_else(
                || Some(instance_token.clone()),
                |(account, path)| scoped_gateway_token(&instance_token, account, path),
            );
            let Some(token) = token else {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "could not issue a scoped gateway credential".into(),
                    false,
                );
            };
            return success(
                request,
                gateway_value(identity, instance_addr, &token, &instance_prefer),
            );
        }
    }
    // A different preference rebuilds the backend; drop the stale instance.
    store
        .lock()
        .expect("store mutex poisoned")
        .run
        .gateways
        .remove(identity);
    let Some(iroh) = transport.current_transport(identity) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("identity {identity} has no iroh transport"),
            false,
        );
    };
    match start_gateway(Arc::clone(store), identity, &iroh, prefer).await {
        Ok(instance) => {
            let token = scoped_to.as_ref().map_or_else(
                || Some(instance.token.clone()),
                |(account, path)| scoped_gateway_token(&instance.token, account, path),
            );
            let Some(token) = token else {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "could not issue a scoped gateway credential".into(),
                    false,
                );
            };
            let value = gateway_value(identity, instance.addr, &token, &instance.prefer);
            store
                .lock()
                .expect("store mutex poisoned")
                .run
                .gateways
                .insert(identity.to_owned(), instance);
            success(request, value)
        }
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("gateway.start failed: {error}"),
            false,
        ),
    }
}

fn gateway_stop(request: &Request, store: &Arc<Mutex<Store>>, identity: &str) -> Response {
    let stopped = store
        .lock()
        .expect("store mutex poisoned")
        .run
        .gateways
        .remove(identity)
        .is_some();
    success(request, serde_json::json!({"identity": identity, "stopped": stopped}))
}

/// `web.url { ref, path }` — the public edge URL for a resource, or an error
/// when no edge is configured (`IDFON_EDGE_URL`). The edge dials the URL's
/// host as an endpoint, so a contact (or one of your identities) named by
/// id, name or alias goes in as its device's endpoint id; any other ref as
/// given.
fn web_url(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let reference = request_text(&request.params, "ref").unwrap_or_default();
    let reference = device_ref(&store.lock().expect("store mutex poisoned"), None, &reference);
    let path = request_text(&request.params, "path").unwrap_or_default();
    match edge_url(edge_config().0, &reference, &path) {
        Ok(url) => success(request, serde_json::json!({"url": url})),
        Err(message) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message,
            false,
        ),
    }
}

/// `files.publish { path, name?, url?, token? }` — pin a file on the edge's
/// durable store (`docs/durable-files.md`) and return its content-addressed URL.
/// The free tier is `idfon put` (a connected-only `BlobTicket`), not this path.
async fn files_publish(request: &Request) -> Response {
    match publish_file(request).await {
        Ok(result) => success(request, result),
        Err(message) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message,
            false,
        ),
    }
}

async fn publish_file(request: &Request) -> Result<serde_json::Value, String> {
    let path = request_text(&request.params, "path").ok_or("path is required")?;
    let name = request_text(&request.params, "name").filter(|name| !name.is_empty());
    // Rental term, in seconds; the edge clamps it to its configured cap.
    let expires_in = request
        .params
        .get("expires_in")
        .and_then(serde_json::Value::as_u64)
        .filter(|seconds| *seconds > 0);
    let (configured, _) = edge_config();
    let base = request_text(&request.params, "url")
        .or_else(|| configured.clone())
        .ok_or("no edge configured (pass url or set IDFON_EDGE_URL)")?
        .trim_end_matches('/')
        .to_owned();
    upload_url_allowed(&base)?;
    // The saved tokens are for the configured edge. Sent to any `url` a
    // caller names, they would be theirs (security review M6).
    let ours = configured.is_some_and(|configured| same_origin(&configured, &base));
    // Permanent pins are an operations privilege: they need the ops token.
    let permanent = request
        .params
        .get("permanent")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let token = match request_text(&request.params, "token") {
        Some(token) => token,
        None if !ours => return Err(format!("{base} is not the configured edge: pass a token for it")),
        None if permanent => {
            env_value("IDFON_FILES_OPS_TOKEN").ok_or("no operations token (set IDFON_FILES_OPS_TOKEN)")?
        }
        None => env_value("IDFON_FILES_TOKEN")
            .or_else(|| env_value("IDFON_EDGE_TOKEN"))
            .ok_or("no upload token (pass token or set IDFON_FILES_TOKEN)")?,
    };

    let (sha256, size) = hash_file(&path)
        .await
        .map_err(|error| format!("reading {path}: {error}"))?;
    // The content URL sits under the name's directory so a bundle can list
    // relative `sha256/<hash>` paths.
    let content_path = content_path(name.as_deref(), &sha256);

    let client = reqwest::Client::new();
    let uploaded = client
        .head(format!("{base}{content_path}"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|error| format!("edge unreachable: {error}"))?;
    let existed = uploaded.status().is_success();
    let upload = Upload {
        client: &client,
        base: &base,
        token: &token,
        file: &path,
        size,
        expires_in,
        permanent,
    };
    if !existed {
        upload.put(&content_path).await?;
    }
    if let Some(name) = &name {
        upload.put(&format!("/files/{name}")).await?;
    }
    Ok(serde_json::json!({
        "url": format!("{base}{content_path}"),
        "sha256": sha256,
        "size": size,
        "existed": existed,
        "expires_in": expires_in,
        "permanent": permanent,
    }))
}

/// An upload carries a bearer token and the file: https, or this machine.
fn upload_url_allowed(base: &str) -> Result<(), String> {
    let url = url::Url::parse(base).map_err(|error| format!("invalid edge url {base}: {error}"))?;
    let local = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => Ok(()),
        "http" if local => Ok(()),
        _ => Err(format!("{base}: an upload needs https")),
    }
}

/// Whether two base URLs name the same server: scheme, host and port.
fn same_origin(one: &str, other: &str) -> bool {
    let origin = |raw: &str| {
        let url = url::Url::parse(raw).ok()?;
        let host = url.host_str()?.to_owned();
        Some((url.scheme().to_owned(), host, url.port_or_known_default()))
    };
    origin(one).is_some_and(|one| Some(one) == origin(other))
}

/// The content URL sits under the name's directory, so a bundle published by
/// name can list relative `sha256/<hash>` paths.
fn content_path(name: Option<&str>, sha256: &str) -> String {
    match name.and_then(|name| name.rsplit_once('/')) {
        Some((dir, _)) if !dir.is_empty() => format!("/files/{dir}/sha256/{sha256}"),
        _ => format!("/files/sha256/{sha256}"),
    }
}

/// One file's upload to the edge: everything but the target path, which
/// differs between the content URL and the name alias.
struct Upload<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
    token: &'a str,
    file: &'a str,
    size: u64,
    expires_in: Option<u64>,
    permanent: bool,
}

impl Upload<'_> {
    async fn put(&self, path: &str) -> Result<(), String> {
        let Self {
            client,
            base,
            token,
            file,
            size,
            expires_in,
            permanent,
        } = *self;
        let body = tokio::fs::File::open(file)
            .await
            .map_err(|error| format!("reading {file}: {error}"))?;
        let mut request = client
            .put(format!("{base}{path}"))
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_LENGTH, size);
        if let Some(seconds) = expires_in {
            request = request.header("x-idfon-expires-in", seconds);
        }
        if permanent {
            request = request.header("x-idfon-pin", "permanent");
        }
        let response = request
            .body(reqwest::Body::from(body))
            .send()
            .await
            .map_err(|error| format!("uploading to {base}{path}: {error}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!("edge returned {status}: {}", body.trim()));
        }
        Ok(())
    }
}

async fn hash_file(path: &str) -> std::io::Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

/// A setting: env var, else `~/.idfon/config.toml` (see `idfon_config`).
fn env_value(name: &str) -> Option<String> {
    idfon_config::get(name)
}

/// The public edge URL for a resource. A real endpoint id on an `https://`
/// domain uses the wildcard host form `<z-base-32>.<domain><path>` (the 64-hex
/// id exceeds the 63-octet DNS label limit); aliases and IP/port bases use
/// `<base>/<ref><path>`. Errors on a missing base or an empty ref.
fn edge_url(base: Option<String>, reference: &str, path: &str) -> Result<String, String> {
    let base = base.ok_or("no edge configured (set IDFON_EDGE_URL on the daemon)")?;
    if reference.trim().is_empty() {
        return Err("ref is required".to_owned());
    }
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let reference = reference.trim();

    if let Some(id) = idfon_core::parse_endpoint_ref(reference) {
        if let Some(host) = wildcard_host(&base) {
            return Ok(format!("https://{}.{}{}", idfon_core::endpoint_ref(&id), host, path));
        }
    }
    Ok(format!("{}/{}{}", base.trim_end_matches('/'), reference, path))
}

/// The host of an `https://` base that can take a wildcard subdomain
/// (`*.<host>`), or `None` for an IP / `localhost` / explicit-port base.
fn wildcard_host(base: &str) -> Option<&str> {
    let host = base.strip_prefix("https://")?.split('/').next()?;
    if host.is_empty() || host.contains(':') || host == "localhost" || !host.contains('.') {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() == 4 && labels.iter().all(|label| label.parse::<u8>().is_ok()) {
        return None;
    }
    Some(host)
}

/// Capability a caller must hold to read this identity's media resources.
const CAPABILITY_RESOURCE_READ: &str = "resource.read";

/// Per-identity HTTP/3 provider over the local media-resource store.
struct ProviderInstance {
    // Dropping the server aborts it and unregisters the ALPN forwarder.
    _h3: H3Server,
}

#[derive(Clone)]
struct ProviderState {
    store: Arc<Mutex<Store>>,
    identity: String,
    /// This identity's peer id (public key), the issuer of resource tickets.
    peer_id: Option<String>,
    /// Live, user-visible directory served in place. The daemon keeps no copy
    /// and no inventory: a path is resolved on request, so a rename or delete on
    /// disk is reflected immediately.
    root: PathBuf,
}

/// Authorizes the caller. A caller-presented `x-idfon-ticket` is a resource
/// ticket issued by this peer (bearer) or by a contact this peer granted
/// `resource.read` (a delegate, e.g. the edge) (P3); otherwise fall back to the
/// QUIC peer + `resource.read` grant (P0/P1). `Ok` holds the folder the
/// caller is limited to (a ticket's path scope), if any.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the HTTP response the handler returns as is"
)]
fn authorize_resource_read(
    state: &ProviderState,
    remote: &str,
    path: &str,
    ticket: Option<&str>,
) -> Result<Option<String>, AxumResponse> {
    if let Some(raw) = ticket {
        return match ticket_authorizes(state, raw, path) {
            Some(ticket) => Ok(ticket.path_scope().map(str::to_owned)),
            None => Err((StatusCode::FORBIDDEN, "resource ticket not authorized").into_response()),
        };
    }
    let store = state.store.lock().expect("store mutex poisoned");
    let resource_read = idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ);
    if endpoint_holds_grant(&store, &state.identity, remote, &resource_read) {
        return Ok(None);
    }
    let known = store
        .peers
        .iter()
        .any(|peer| peer.identity == state.identity && peer.knows_endpoint(remote));
    let refusal = if known {
        "resource.read not granted"
    } else {
        "unknown caller"
    };
    Err((StatusCode::FORBIDDEN, refusal).into_response())
}

/// The ticket in `raw`, when it is a valid, unexpired and unrevoked
/// `resource.read` ticket whose path prefix covers `path`, issued either by
/// this peer or by a contact this peer granted `resource.read` (a delegate,
/// e.g. the edge).
///
/// WARNING: Regression Zone. It is a bearer ticket, also when it names its
/// holder: a page opened through an edge arrives from the edge's endpoint with
/// the reader's ticket, so never compare the subject with the caller's
/// endpoint (idfon-edge docs/idfon-edge.md "P3"; idfon-sdk
/// `scripts/edge-e2e.sh`). What its holder may no longer read ends it instead.
fn ticket_authorizes(state: &ProviderState, raw: &str, path: &str) -> Option<idfon_core::CapabilityTicket> {
    // Decoding verifies the issuer's signature.
    let ticket = idfon_core::CapabilityTicket::decode(raw.trim()).ok()?;
    let issuer = ticket.issuer();
    let store = state.store.lock().expect("store mutex poisoned");
    let resource_read = idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ);
    // Taking the right back from its holder takes back the ticket.
    if ticket
        .subject()
        .is_some_and(|holder| revoked_here(&store, &state.identity, &holder, &resource_read))
    {
        return None;
    }
    // For one conversation, and a file is in none.
    if ticket.conversation().is_some() {
        return None;
    }
    if Some(issuer.as_str()) == state.peer_id.as_deref() {
        // The list holds ids of tickets issued here.
        if store.revoked_tickets.iter().any(|id| id == ticket.ticket_id()) {
            return None;
        }
    } else {
        // Not a self-issued ticket: the issuer must be a contact and hold
        // the matching grant. The peer, not the forwarding transport, stays
        // the authority.
        let is_contact = store
            .peers
            .iter()
            .any(|peer| peer.identity == state.identity && (peer.id == issuer || peer.knows_endpoint(&issuer)));
        if !is_contact || !has_grant(&store, &state.identity, &issuer, &resource_read) {
            return None;
        }
    }
    let reads = ticket.capabilities().contains(&resource_read);
    let in_scope = ticket
        .path_scope()
        .is_none_or(|scope| idfon_core::path_in_scope(path, scope));
    (reads && in_scope && !ticket.is_expired(now_secs())).then_some(ticket)
}

/// `<data_dir>/staging/<identity>/<id>` for a validated relative `id`. This is
/// the transient accumulator for a chunked `media.resource.put`: the bytes are
/// published to the blob store and the ticket is the artifact, so there is no
/// durable resource directory. Staging is swept on startup and pruned by age;
/// `None` when the id is not a safe relative path.
fn staging_file(data_dir: &Path, identity: &str, id: &str) -> Option<PathBuf> {
    Some(
        data_dir
            .join("staging")
            .join(idfon_core::path::safe_relative_path(identity)?)
            .join(idfon_core::path::safe_relative_path(id)?),
    )
}

/// Removes staging files older than an hour. A single-chunk put has no `finish`
/// to consume its staging copy, so leaked accumulators are bounded by age.
fn prune_staging(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            prune_staging(&path);
            continue;
        }
        if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) {
            if modified.elapsed().map(|age| age.as_secs() > 3600).unwrap_or(false) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// `GET /fs/<path>` — reads a file from the identity's live shared root for a
/// granted caller. The root is served in place: no copy, no registry, so a
/// rename or delete on disk shows up on the next request. The path is validated
/// lexically and re-checked after canonicalization so a symlink cannot escape
/// the root, nor the folder a ticket is limited to. The file is streamed: one
/// request for a film must not hold it in memory.
async fn provider_resource_get(
    State(state): State<ProviderState>,
    RemoteId(remote): RemoteId,
    headers: axum::http::HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> AxumResponse {
    let ticket = headers.get("x-idfon-ticket").and_then(|value| value.to_str().ok());
    let request_path = format!("/fs/{path}");
    let scope = match authorize_resource_read(&state, &remote.to_string(), &request_path, ticket) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(rel) = idfon_core::path::safe_relative_path(&path) else {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    };
    let Ok(root) = std::fs::canonicalize(&state.root) else {
        return (StatusCode::NOT_FOUND, "shared root unavailable").into_response();
    };
    let Ok(target) = std::fs::canonicalize(root.join(rel)) else {
        return (StatusCode::NOT_FOUND, "no such file").into_response();
    };
    if !target.starts_with(&root) {
        return (StatusCode::FORBIDDEN, "path escapes the shared root").into_response();
    }
    if scope.is_some_and(|scope| !within_scope(&root, &scope, &target)) {
        return (StatusCode::FORBIDDEN, "path escapes the ticket's folder").into_response();
    }
    let file = match tokio::fs::File::open(&target).await {
        Ok(file) if file.metadata().await.is_ok_and(|found| found.is_file()) => file,
        _ => return (StatusCode::NOT_FOUND, "no such file").into_response(),
    };
    let mime = idfon_core::path::mime_for(&target);
    ([(axum::http::header::CONTENT_TYPE, mime)], file_body(file)).into_response()
}

/// Whether `target` is in the folder (or is the file) a ticket's path scope
/// (`/fs/<path>`) names, both with their links resolved.
fn within_scope(root: &Path, scope: &str, target: &Path) -> bool {
    let folder = scope.trim_matches('/');
    let folder = folder.strip_prefix("fs").unwrap_or(folder).trim_matches('/');
    if folder.is_empty() {
        return true;
    }
    idfon_core::path::safe_relative_path(folder)
        .and_then(|folder| std::fs::canonicalize(root.join(folder)).ok())
        .is_some_and(|folder| target.starts_with(folder))
}

/// A file as a response body, read a piece at a time as it is sent.
fn file_body(file: tokio::fs::File) -> axum::body::Body {
    axum::body::Body::from_stream(futures_util::stream::unfold(file, |mut file| async move {
        let mut piece = Vec::with_capacity(64 * 1024);
        match (&mut file).take(64 * 1024).read_to_end(&mut piece).await {
            Ok(0) => None,
            Ok(_) => Some((Ok::<_, io::Error>(piece), file)),
            Err(error) => Some((Err(error), file)),
        }
    }))
}

fn provider_router(state: ProviderState) -> AxumRouter {
    AxumRouter::new()
        .route("/fs/{*path}", get(provider_resource_get))
        .with_state(state)
}

/// Idempotently starts the identity's H3 resource provider.
async fn provider_start(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    identity: &str,
) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    if store
        .lock()
        .expect("store mutex poisoned")
        .run
        .providers
        .contains_key(identity)
    {
        return success(request, serde_json::json!({"identity": identity, "serving": true}));
    }
    let Some(root) = request_text(&request.params, "root") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "root is required (the user-visible directory to serve)".into(),
            false,
        );
    };
    let root = match std::fs::canonicalize(&root) {
        Ok(path) if path.is_dir() => path,
        _ => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("root is not a directory: {root}"),
                false,
            )
        }
    };
    let Some(iroh) = transport.current_transport(identity) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("identity {identity} has no iroh transport"),
            false,
        );
    };
    let served = root.display().to_string();
    let peer_id = {
        let state = store.lock().expect("store mutex poisoned");
        state
            .find_identity(identity)
            .and_then(|candidate| candidate.public_key.clone())
    };
    let router = provider_router(ProviderState {
        store: Arc::clone(store),
        identity: identity.to_owned(),
        peer_id,
        root,
    });
    // Looked up and started under one lock: two starts at once each took the
    // endpoint's ALPN, and the one replaced here gave it up for both.
    {
        let mut state = store.lock().expect("store mutex poisoned");
        if state.run.providers.contains_key(identity) {
            return success(request, serde_json::json!({"identity": identity, "serving": true}));
        }
        let h3 = serve_router(&iroh, router);
        state
            .run
            .providers
            .insert(identity.to_owned(), ProviderInstance { _h3: h3 });
    }
    success(
        request,
        serde_json::json!({"identity": identity, "serving": true, "root": served}),
    )
}

fn provider_stop(request: &Request, store: &Arc<Mutex<Store>>, identity: &str) -> Response {
    let stopped = store
        .lock()
        .expect("store mutex poisoned")
        .run
        .providers
        .remove(identity)
        .is_some();
    success(request, serde_json::json!({"identity": identity, "stopped": stopped}))
}

/// Methods that answer by what is there without saving when it already is as
/// asked, or already gone ([`Store::save_unsaved`]).
const ANSWERED_WITHOUT_SAVING: &[&str] = &[
    "access.revoke",
    "peer.remove",
    "peer.device.add",
    "peer.device.remove",
    "request.accept",
    "request.decline",
    "tag.rename",
];

/// An answer to try again: the state could not be saved.
fn not_saved(request: &Request, error: &io::Error) -> Response {
    error_response(
        request.id.clone(),
        &request.method,
        ErrorCode::Internal,
        error.to_string(),
        true,
    )
}

fn dispatch(request: Request, store: &Arc<Mutex<Store>>) -> Response {
    let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
    dispatch_with_transport(request, store, Some(&transport))
}

/// Transport-dependent methods fail closed, retryably, while the endpoints
/// are still binding — and before touching any state (a send must never
/// record an operation that is doomed to fail). Store-only functions never
/// take this path, so local data is available the moment the store opens.
fn transport_not_ready(request: &Request) -> Response {
    error_response(
        request.id.clone(),
        &request.method,
        ErrorCode::Internal,
        "transport is still starting".into(),
        true,
    )
}

fn dispatch_with_transport(
    mut request: Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    match prepare_request(&mut request, store) {
        Ok(()) => {}
        Err(Refused::Ambiguous) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::AmbiguousPeer,
                "more than one of your identities knows this contact; pass identity, or name the card (<ref>@<identity>)"
                    .into(),
                false,
            );
        }
        Err(Refused::MixedCards) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "contact references name different cards of yours".into(),
                false,
            );
        }
    }
    if let Err(error) = validate_request(&request) {
        let (code, message) = match error {
            idfon_protocol::ProtocolError::InvalidVersion(version) => (
                ErrorCode::InvalidVersion,
                format!("unsupported protocol version {version}"),
            ),
            idfon_protocol::ProtocolError::FrameTooLarge => (ErrorCode::FrameTooLarge, "frame is too large".into()),
        };
        return error_response(request.id, &request.method, code, message, false);
    }
    if ANSWERED_WITHOUT_SAVING.contains(&request.method.as_str()) {
        if let Err(error) = store.lock().expect("store mutex poisoned").save_unsaved() {
            return not_saved(&request, &error);
        }
    }

    match request.method.as_str() {
        "message.receive" => receive_message(&request, store),
        "inbound.hold" => inbound_hold::inbound_hold(&request, store),
        "message.send" => send_message(&request, store, transport),
        "room.create" => room_create(&request, store, transport),
        "room.join" => room_join(&request, store, transport),
        "room.list" => room_list(&request, store),
        "room.send" => room_send(&request, store, transport),
        "room.leave" => room_leave(&request, store),
        "room.update" => room_update(&request, store, transport),
        "room.call.join" => room_calls::join(&request, store, transport),
        "room.call.leave" => room_calls::leave(&request, store, transport),
        "room.call.status" => room_calls::status(&request, store),
        "room.call.peer_lost" => room_calls::peer_lost(&request, store, transport),
        "operation.get" => operation_get(&request, store),
        "operation.find" => operation_find(&request, store),
        "operation.wait" => operation_wait(&request, store),
        "operation.cancel" => operation_cancel(&request, store),
        "operation.resume" => operation_resume(&request, store, transport),
        "event.list" => events(&request, store),
        "event.export" => events_export(&request, store),
        "event.sync" => events_sync(&request, store, transport),
        "event.merge" => events_merge(&request, store),
        "event.wait" => wait_event(&request, store),
        "contact.ticket" => contact_ticket(&request, store, transport),
        "contact.export" => contact_export(&request, store, transport),
        "contact.import" => contact_import(&request, store, transport),
        "contact.introduce" => introductions::contact_introduce(&request, store),
        "contact.inspect" => introductions::contact_inspect(&request, store),
        "request.list" => request_list(&request, store),
        "request.accept" => request_accept(&request, store),
        "request.decline" => request_decline(&request, store),
        "request.unblock" => request_unblock(&request, store),
        "markdown.render" => markdown::dispatch(&request),
        "daemon.status" => {
            let state = store.lock().expect("store mutex poisoned");
            let identity = state.find_identity(&request_identity(&request));
            let identity_id = identity.map(|identity| identity.id.as_str()).unwrap_or("default");
            success(&request, {
                let mut status = serde_json::json!({
                    "identity": identity,
                    "daemon": "idfond",
                    "ready": true,
                    "protocol_version": PROTOCOL_VERSION,
                    "ticket": transport
                        .and_then(|transport| transport.endpoint_ticket_for(identity_id))
                        .unwrap_or_default(),
                    "contact_ticket": contact_ticket_value(&state, transport, identity_id, false),
                });
                if let (Some(status), serde_json::Value::Object(build)) =
                    (status.as_object_mut(), build_info::status_fields())
                {
                    status.extend(build);
                }
                status
            })
        }
        "identity.list" => {
            let state = store.lock().expect("store mutex poisoned");
            // Each with its account `handle` (`idfon://<handle>/…`), so an
            // app can tell which of its cards a link carries.
            let identities: Vec<serde_json::Value> = state
                .identities
                .iter()
                .map(|identity| {
                    let mut item = serde_json::to_value(identity).unwrap_or_default();
                    if let Some(key) = identity.public_key.as_deref().filter(|key| !key.is_empty()) {
                        item["handle"] = idfon_core::account_alias(key).into();
                    }
                    item
                })
                .collect();
            success(&request, serde_json::json!({"identities": identities}))
        }
        "identity.list.compact" => success(&request, serde_json::json!(compact_identities(store))),
        "peer.list" => {
            let state = store.lock().expect("store mutex poisoned");
            let identity = request_text(&request.params, "identity");
            let peers: Vec<_> = state
                .peers
                .iter()
                .filter(|peer| identity.as_deref().is_none_or(|value| peer.identity == value))
                .collect();
            success(&request, serde_json::json!({"peers": peers}))
        }
        "peer.add" => peer_add(&request, store, transport),
        "peer.update" => peer_update(&request, store),
        "tag.list" => tag_list(&request, store),
        "tag.set" => tag_set(&request, store),
        "tag.rename" => tag_rename(&request, store),
        "tag.delete" => tag_delete(&request, store),
        "visibility.get" => {
            let state = store.lock().expect("store mutex poisoned");
            success(
                &request,
                serde_json::json!({"visibility": visibility_view(&state.visibility)}),
            )
        }
        "visibility.set" => visibility_set(&request, store),
        "visibility.audience" => visibility_audience(&request, store),
        "peer.device.add" => peer_device_add(&request, store),
        "peer.device.update" => peer_device_update(&request, store),
        "peer.device.remove" => peer_device_remove(&request, store),
        "peer.remove" => peer_remove(&request, store),
        "peer.show" | "peer.status" => {
            let reference = request.params.get("ref").and_then(serde_json::Value::as_str);
            let state = store.lock().expect("store mutex poisoned");
            let peer = reference.and_then(|reference| contacts::find(&state.peers, None, reference));
            match peer {
                Some(peer) => {
                    // `peer.status` also says how we reach them now (direct,
                    // relay or unknown), looked up after the store lock goes.
                    let path_query = (request.method == "peer.status").then(|| {
                        let endpoints: Vec<String> = peer
                            .endpoint_id
                            .iter()
                            .cloned()
                            .chain(peer.devices.iter().map(|device| device.endpoint_id.clone()))
                            .collect();
                        (peer.identity.clone(), endpoints)
                    });
                    let discovery = state
                        .mcp_discovery
                        .iter()
                        .find(|record| record.identity == peer.identity && record.peer_id == peer.id)
                        .map(|record| record.discover.clone());
                    let mcp_transport = has_grant(
                        &state,
                        &peer.identity,
                        &peer.id,
                        &idfon_protocol::Capability::McpTransport,
                    );
                    let mut answer = serde_json::json!({
                        "peer": peer,
                        "status": "known",
                        "mcp_discovery": discovery,
                        "mcp_transport_granted": mcp_transport,
                    });
                    drop(state);
                    if let Some((identity, endpoints)) = path_query {
                        answer["path"] = peer_path_for(transport, &identity, &endpoints).as_str().into();
                    }
                    success(&request, answer)
                }
                None => error_response(
                    request.id,
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "peer not found".into(),
                    false,
                ),
            }
        }
        "mcp.listen" => mcp::listen(&request, store, transport),
        "mcp.configure" => mcp_configure(&request, store),
        "access.grant" => access_grant(&request, store),
        "access.ticket" => capability_ticket_issue(&request, store),
        "access.ticket.revoke" => capability_ticket_revoke(&request, store),
        "access.revoke" => access_revoke(&request, store),
        "access.check" => access_check(&request, store),
        "session.start" => media_session_start(&request, store),
        "session.stop" => media_session_stop(&request, store),
        "blob.put" => media_resource_put(&request, store, transport),
        "blob.get" => media_resource_fetch(&request, store, transport),
        "blob.progress" => media_resource_progress(&request, store),
        "blob.cancel" => media_resource_cancel(&request),
        "blob.forget" => media_resource_forget(&request, store),
        "session.list" => media_sessions(&request, store),
        "live.publish" => live::live_publish(&request, store),
        "live.dial" => live_dial_dispatch(&request, store, transport),
        "live.answer" => {
            let identity_id = resolved_identity_id(&request, store);
            let from = request_text(&request.params, "from").filter(|from| !from.is_empty());
            let callers = answer_callers(
                &store.lock().expect("store mutex poisoned"),
                &identity_id,
                from.as_deref(),
            );
            match callers {
                Ok(callers) => live::live_answer(&request, transport, &identity_id, callers),
                Err((code, message)) => error_response(request.id, &request.method, code, message, false),
            }
        }
        "live.stop" => live::live_stop(&request, store),
        "live.subscribe" => live::live_subscribe(&request),
        "live.list" => live::live_publishers(&request, store),
        "policy.set" => policy_set(&request, store),
        "policy.dry_run" => policy_dry_run(&request, store),
        // Two identities, fixed (2026-12-09): the named one and the
        // anonymous one. Other selves are tags (docs/identity.md).
        "identity.create" => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "you have two identities, your named one and your anonymous one; tag contacts instead (tag.set, peer.update tags)".into(),
            false,
        ),
        "identity.rename" => identity_rename(&request, store),
        "identity.update" => introductions::identity_update(&request, store),
        "identity.delete" => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "your named and anonymous identities can't be deleted; delete all data instead".into(),
            false,
        ),
        "peer.resolve" => {
            let reference = request.params.get("ref").and_then(serde_json::Value::as_str);
            let state = store.lock().expect("store mutex poisoned");
            let identity = request_text(&request.params, "identity").map(|identity| identity_id_of(&state, &identity));
            match reference.map(|reference| find_peer(&state, identity.as_deref(), reference)) {
                Some(Ok(peer)) => success(&request, serde_json::json!({"peer": peer})),
                None | Some(Err(PeerLookup::NotFound)) => error_response(
                    request.id,
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "peer not found".into(),
                    false,
                ),
                Some(Err(PeerLookup::Ambiguous)) => error_response(
                    request.id,
                    &request.method,
                    ErrorCode::AmbiguousPeer,
                    "peer reference is ambiguous".into(),
                    false,
                ),
            }
        }
        _ => error_response(
            request.id,
            &request.method,
            ErrorCode::UnknownMethod,
            format!("unknown method '{}'", request.method),
            false,
        ),
    }
}

/// The request's `identity` param, `default` when absent.
fn request_identity(request: &Request) -> String {
    request_text(&request.params, "identity").unwrap_or_else(|| "default".into())
}

fn request_text(params: &serde_json::Value, name: &str) -> Option<String> {
    if let Some(value) = params.get(name).and_then(serde_json::Value::as_str) {
        return Some(value.to_owned());
    }
    let bytes = params
        .get(format!("{name}_bytes"))
        .and_then(serde_json::Value::as_array)?;
    let mut output = String::with_capacity(bytes.len());
    for byte in bytes {
        output.push(byte.as_u64()?.try_into().ok().and_then(char::from_u32)?);
    }
    Some(output)
}

/// 128-bit random room id (`r_` + 32 hex). Reuses the identity generator for OS
/// randomness rather than taking on an RNG dependency.
fn random_room_id() -> String {
    let key = idfon_core::IdentityKey::generate();
    format!("r_{}", &key.peer_id()[..32])
}

/// A list of tag names from `params[key]`, trimmed and deduplicated.
fn request_tags(params: &serde_json::Value, key: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for tag in params
        .get(key)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        add_tag(&mut tags, tag);
    }
    tags
}

/// The grant that lets a peer receive pictures of your screen.
const SCREEN_READ: &str = "screen.read";

/// A screen capture on the wire: a file envelope marked `screen=1`.
fn is_screen_capture(text: &str) -> bool {
    text.starts_with("IDFON-FILE/1\n") && text.lines().any(|line| line.trim() == "screen=1")
}

/// Add `tag` once (case-insensitive).
fn add_tag(tags: &mut Vec<String>, tag: &str) {
    let tag = tag.trim();
    if !tag.is_empty() && !tags.iter().any(|existing| existing.eq_ignore_ascii_case(tag)) {
        tags.push(tag.to_owned());
    }
}

/// Whether `peer` may see `aspect` ("presence" | "photo") of you: their own
/// override, else hidden when any of their tags hides it, else your default
/// (`Visibility::shows`). docs/identity.md.
fn peer_sees(state: &Store, peer: &idfon_protocol::Peer, aspect: &str) -> bool {
    // Linkability: a contact of the anonymous identity sees no photo and no
    // presence, whatever the settings. The named identity's photo, or online
    // and offline times that match it, would tie the two cards together.
    if state
        .identities
        .iter()
        .any(|identity| identity.anonymous && identity.id == peer.identity)
    {
        return false;
    }
    if let Some(choice) = peer.visibility.as_ref().and_then(|v| v.choice(aspect)) {
        return choice;
    }
    let hidden = peer.tags.iter().any(|tag| {
        state
            .tag_rules
            .iter()
            .any(|rule| rule.name.eq_ignore_ascii_case(tag) && rule.hides(aspect))
    });
    !hidden && state.visibility.shows(aspect)
}

fn identity_id_of(state: &Store, identity_ref: &str) -> String {
    state
        .find_identity(identity_ref)
        .map_or_else(|| identity_ref.to_owned(), |identity| identity.id.clone())
}

/// Ensures a peer carries its derived account handle (`blake3(peer.id)`) as an
/// alias, so `idfon://<handle>` resolves without the handle being carried in
/// tickets. Idempotent; never removes caller aliases — a 64-hex alias may be a
/// device endpoint id, which `ref` matching also accepts.
fn ensure_account_alias(peer: &mut idfon_protocol::Peer) {
    if peer.id.is_empty() {
        return;
    }
    let handle = idfon_core::account_alias(&peer.id);
    if !peer.aliases.iter().any(|alias| alias == &handle) {
        peer.aliases.push(handle);
    }
}

/// Why [`find_peer`] found no single peer.
#[derive(Debug, PartialEq)]
enum PeerLookup {
    NotFound,
    Ambiguous,
}

/// The one stored peer `reference` names ([`contacts::matching`]: by id, else
/// by name or alias, else by endpoint). `identity` (an id) narrows the search
/// to that identity's contacts. Two or more matches are an error, never a
/// guess: callers that act on the peer (grants, answering) must not pick one.
fn find_peer<'a>(
    state: &'a Store,
    identity: Option<&str>,
    reference: &str,
) -> Result<&'a idfon_protocol::Peer, PeerLookup> {
    let mut matches = contacts::matching(&state.peers, identity, reference);
    match (matches.next(), matches.next()) {
        (Some((_, _, peer)), None) => Ok(peer),
        (None, _) => Err(PeerLookup::NotFound),
        (Some(_), Some(_)) => Err(PeerLookup::Ambiguous),
    }
}

/// Resolve a peer ref (id, name, alias, or one of its endpoint ids) to a
/// peer id. Unknown refs are kept verbatim so a peer id that is not yet in
/// the peer list still works.
fn resolve_peer_id(state: &Store, identity_id: &str, peer_ref: &str) -> String {
    contacts::find(&state.peers, Some(identity_id), peer_ref)
        .map(|peer| peer.id.clone())
        .unwrap_or_else(|| peer_ref.to_owned())
}

/// Rule 2 (idfon-home docs/identity-cards.md): a group acts as one of your
/// identities, so each member must know that one. A group of Ann (who knows
/// your anonymous card) and Bob (who knows your name) would show each the
/// other card. The names of the members only another identity knows; refs
/// that name no contact are not counted.
fn members_knowing_another_you(state: &Store, identity_id: &str, member_refs: &[String]) -> Vec<String> {
    member_refs
        .iter()
        .filter_map(|member_ref| {
            let mut other = None;
            for (_, _, peer) in contacts::matching(&state.peers, None, member_ref) {
                if peer.identity == identity_id {
                    return None;
                }
                other.get_or_insert_with(|| {
                    if peer.name.is_empty() {
                        member_ref.clone()
                    } else {
                        peer.name.clone()
                    }
                });
            }
            other
        })
        .collect()
}

/// The refusal for [`members_knowing_another_you`], or `None` when every
/// member knows `identity_id`.
fn refuse_mixed_identities(
    request: &Request,
    state: &Store,
    identity_id: &str,
    member_refs: &[String],
) -> Option<Response> {
    let others = members_knowing_another_you(state, identity_id, member_refs);
    if others.is_empty() {
        return None;
    }
    let verb = if others.len() == 1 { "knows" } else { "know" };
    Some(error_response(
        request.id.clone(),
        &request.method,
        ErrorCode::InvalidRequest,
        format!(
            "mixed identities: {} {verb} a different you; leave them out or make a separate group",
            others.join(", ")
        ),
        false,
    ))
}

fn room_matches(room: &idfon_protocol::Room, room_ref: &str) -> bool {
    room.id == room_ref || room.name.as_deref() == Some(room_ref)
}

/// Join a room's gossip topic and feed received signed envelopes through the
/// ordinary message receiver. A missing/unjoined topic is intentionally not an
/// error: room.send falls back to direct fan-out.
/// A message from `room_id`'s topic as `message.receive` takes it, for
/// `identity`. The content is whatever a room member published, so what only
/// the transport may say goes: `remote_endpoint_addr` and
/// `remote_endpoint_id` claim the sender's own connection (contact requests,
/// swap tokens, device checks).
///
/// `None` unless the message was signed for this room. A signature names its
/// sender but not its recipient, and gossip has no sender's connection to
/// check (`devices::vouches`), so anyone in the room could otherwise pass on
/// a message a contact sent them 1:1, a call invite included, and it would
/// arrive as that contact's. `conversation` is signed, so a relayer can't
/// change it.
fn gossip_receive_request(content: &[u8], identity: &str, room_id: &str) -> Option<Request> {
    let mut params = serde_json::from_slice::<serde_json::Value>(content).ok()?;
    let object = params.as_object_mut()?;
    if object.get("conversation").and_then(serde_json::Value::as_str) != Some(room_id) {
        tracing::warn!(target: "idfon.daemon", room = %room_id, "room gossip dropped: a message not signed for this room");
        return None;
    }
    // Its signature doesn't say when it was sent, and here any member may be
    // passing it on: an old `leave` would take its signer out of today's
    // call. Members send call controls to each other directly.
    if object
        .get("content")
        .and_then(|content| content.get("text"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_time_bound)
    {
        tracing::warn!(target: "idfon.daemon", room = %room_id, "room gossip dropped: a call control");
        return None;
    }
    for param in [REMOTE_ADDR_PARAM, REMOTE_ID_PARAM] {
        object.remove(param);
        object.remove(&format!("{param}_bytes"));
    }
    object.insert("identity".into(), serde_json::Value::String(identity.into()));
    Some(Request {
        version: PROTOCOL_VERSION,
        id: format!("gossip-{}", now()),
        method: "message.receive".into(),
        params,
    })
}

/// Joins a room's gossip topic; one that can't be joined now (no endpoint
/// yet, the subscribe failed) is tried again later (`rejoin_gossip_room_later`).
async fn join_gossip_room(
    identity: String,
    room_id: String,
    members: Vec<String>,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
) {
    let joined = try_join_gossip_room(
        identity.clone(),
        room_id.clone(),
        members,
        Arc::clone(&store),
        Arc::clone(&transport),
    )
    .await;
    if !joined {
        rejoin_gossip_room_later(identity, room_id, store, transport);
    }
}

/// One join: false when the room couldn't be joined now and is worth
/// trying again; true when it is joined (or already was, or the transport
/// has no gossip).
async fn try_join_gossip_room(
    identity: String,
    room_id: String,
    members: Vec<String>,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
) -> bool {
    let TransportMode::Iroh(manager) = transport.as_ref() else {
        return true;
    };
    let key = format!("{identity}:{room_id}");
    // A topic whose reader ended is no join: take it again.
    if store
        .lock()
        .expect("store mutex poisoned")
        .run
        .gossip
        .get(&key)
        .is_some_and(|topic| !topic.task.is_finished())
    {
        return true;
    }
    let Some(iroh) = manager.current(&identity) else {
        tracing::info!(target: "idfon.daemon", room = %room_id, "gossip room join waits for the identity's endpoint");
        return false;
    };
    let service = iroh.enable_gossip();
    let bootstrap = {
        let state = store.lock().expect("store mutex poisoned");
        members
            .iter()
            .filter_map(|member| {
                state
                    .peers
                    .iter()
                    .find(|peer| peer.identity == identity && peer.id == *member)
                    .and_then(|peer| peer.endpoint_id.as_deref())
                    .and_then(|id| id.parse().ok())
            })
            .collect()
    };
    let topic = match service.subscribe(room_topic(&room_id), bootstrap).await {
        Ok(topic) => topic,
        Err(error) => {
            tracing::warn!(target: "idfon.daemon", room = %room_id, error = %error, "gossip room join failed");
            return false;
        }
    };
    let (sender, receiver) = topic.split();
    install_gossip_topic(identity, room_id, sender, receiver, store, transport);
    true
}

/// Registers a joined topic with a task reading `receiver`. When the topic
/// ends under it (its endpoint closed, gossip gave up), the task drops its
/// own entry and, while the run lasts and the room is still ours, the room
/// is joined again. Returns the join's number.
fn install_gossip_topic<E: Send + 'static>(
    identity: String,
    room_id: String,
    sender: GossipSender,
    mut receiver: impl futures_util::Stream<Item = Result<GossipEvent, E>> + Send + Unpin + 'static,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
) -> u64 {
    // carried-state: scope=process, ends=process exit; only tells joins apart, steers nothing
    static JOINS: AtomicU64 = AtomicU64::new(0);
    let join = JOINS.fetch_add(1, Ordering::Relaxed);
    let key = format!("{identity}:{room_id}");
    let task = {
        let (store, key) = (Arc::clone(&store), key.clone());
        tokio::spawn(async move {
            while let Some(Ok(event)) = receiver.next().await {
                let GossipEvent::Received(message) = event else {
                    continue;
                };
                let Some(request) = gossip_receive_request(&message.content, &identity, &room_id) else {
                    continue;
                };
                let _ = receive_message(&request, &store);
            }
            // Its entry stayed: sends went to a dead topic and every join
            // skipped the room until a restart. Drop it (only this join's).
            let rejoin = {
                let mut state = store.lock().expect("store mutex poisoned");
                if state.run.gossip.get(&key).is_some_and(|topic| topic.join == join) {
                    if let Some(topic) = state.run.gossip.remove(&key) {
                        topic.task.detach();
                    }
                }
                state.run.active && room_members(&state, &identity, &room_id).is_some()
            };
            tracing::info!(target: "idfon.daemon", room = %room_id, rejoin, "a room's gossip topic ended");
            if rejoin {
                rejoin_gossip_room_later(identity, room_id, store, transport);
            }
        })
    };
    let replaced = store.lock().expect("store mutex poisoned").run.gossip.insert(
        key,
        GossipTopicHandle {
            sender,
            task: AbortOnDrop::new(task),
            join,
        },
    );
    // A join that raced this one: its reader stops.
    drop(replaced);
    join
}

/// The members of `identity`'s room `room_id`, while it exists.
fn room_members(state: &Store, identity: &str, room_id: &str) -> Option<Vec<String>> {
    state
        .rooms
        .iter()
        .find(|room| room.identity == identity && room.id == room_id)
        .map(|room| room.members.clone())
}

/// How long a room that couldn't be joined (or whose topic ended) waits
/// before the next try; each failed try doubles it, up to
/// [`GOSSIP_REJOIN_MAX_PAUSE`].
const GOSSIP_REJOIN_PAUSE: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(5)
};

/// The longest wait between two joins of a room that keeps failing.
const GOSSIP_REJOIN_MAX_PAUSE: Duration = Duration::from_secs(300);

/// Joins a room again after [`GOSSIP_REJOIN_PAUSE`], and keeps trying, each
/// wait twice the last, until it is joined, the room is gone or the run
/// ended. It used to try once: a join that found no endpoint or whose
/// subscribe failed left the room off gossip until a restart. A plain
/// function, so the join's future doesn't hold itself.
fn rejoin_gossip_room_later(
    identity: String,
    room_id: String,
    store: Arc<Mutex<Store>>,
    transport: Arc<TransportMode>,
) {
    tokio::spawn(async move {
        let mut pause = GOSSIP_REJOIN_PAUSE;
        for tries in 1u32.. {
            tokio::time::sleep(pause).await;
            // The members as they are now; none once the room or the run is gone.
            let members = {
                let state = store.lock().expect("store mutex poisoned");
                room_members(&state, &identity, &room_id).filter(|_| state.run.active)
            };
            let Some(members) = members else {
                return;
            };
            let joined = try_join_gossip_room(
                identity.clone(),
                room_id.clone(),
                members,
                Arc::clone(&store),
                Arc::clone(&transport),
            )
            .await;
            if joined {
                tracing::info!(target: "idfon.daemon", room = %room_id, tries, "room joined again");
                return;
            }
            pause = (pause * 2).min(GOSSIP_REJOIN_MAX_PAUSE);
            tracing::info!(target: "idfon.daemon", room = %room_id, tries, next_in = ?pause, "room join failed; trying again");
        }
    });
}

/// Whether a room message may go out as one broadcast on the room's topic,
/// which nobody has to receive: neither a chat message nor a call control.
fn may_broadcast(request: &Request, text: &str) -> bool {
    let durable = request.params.get("durable").and_then(serde_json::Value::as_bool);
    durable != Some(true) && !is_time_bound(text)
}

fn gossip_room_send(request: &Request, store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>) -> Option<Response> {
    let identity_ref = request_identity(request);
    let room_ref = request_text(&request.params, "room")?;
    let text = request_text(&request.params, "text")?;
    let key = request_text(&request.params, "idempotency_key")?;
    // A broadcast succeeds with nobody listening, and names no one it
    // reached. A chat message (`durable`) must wait for each member who is
    // away and say who has it; a call control lost this way leaves a member
    // out of the call, and one off the topic proves nothing about when it was
    // sent (`gossip_receive_request`). Both go to each member directly.
    if !may_broadcast(request, &text) || tokio::runtime::Handle::try_current().is_err() {
        return None;
    }
    let (identity_id, room_id) = {
        let state = store.lock().expect("store mutex poisoned");
        let identity_id = identity_id_of(&state, &identity_ref);
        let room_id = state
            .rooms
            .iter()
            .find(|room| room.identity == identity_id && room_matches(room, &room_ref))
            .map(|room| room.id.clone())?;
        (identity_id, room_id)
    };
    let sender = store
        .lock()
        .expect("store mutex poisoned")
        .run
        .gossip
        .get(&format!("{identity_id}:{room_id}"))
        .filter(|topic| !topic.task.is_finished())
        .map(|topic| topic.sender.clone())?;
    let capability_ticket = request
        .params
        .get("capability_ticket")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let (operation, envelope, members) = {
        let mut state = store.lock().expect("store mutex poisoned");
        let identity = state.find_identity(&identity_id)?.clone();
        let room = state
            .rooms
            .iter()
            .find(|room| room.identity == identity.id && room_matches(room, &room_ref))?
            .clone();
        if room.members.len() < GOSSIP_ROOM_MEMBER_THRESHOLD {
            return None;
        }
        if room.members.iter().any(|member| {
            !state.grants.iter().any(|grant| {
                grant.identity == identity.id
                    && grant.subject == *member
                    && grant.capability == idfon_protocol::Capability::MessageSend
                    && in_force(grant)
            })
        }) {
            return None;
        }
        let fingerprint = serde_json::to_string(&serde_json::json!({"room": room.id, "text": text})).ok()?;
        let existing = state.operations.iter().find(|operation| {
            operation.target.as_deref() == Some(room.id.as_str()) && operation.idempotency_key.as_deref() == Some(&key)
        });
        if let Some(existing) = existing {
            return Some(success(
                request,
                serde_json::json!({"room": room.id, "operation_ids": [existing.operation_id], "transport": "gossip", "status": existing.status}),
            ));
        }
        let signing_key = state.identity_key(&identity.id).ok()?;
        let message_id = state.next_message_id();
        let mut envelope = idfon_core::sign_message_with_ticket(
            &signing_key,
            identity.endpoint_id.unwrap_or_default(),
            message_id.clone(),
            idfon_protocol::MessageContent::Text { text },
            &key,
            Some(room.id.clone()),
            capability_ticket,
        )
        .ok()?;
        // Members learn this identity's devices from its room messages too.
        envelope.device_set = identity.device_set.clone();
        envelope.trace = Some(idfon_core::new_traceparent());
        envelope.telemetry = Some(idfon_telemetry::mode().to_string());
        let timestamp = now();
        let operation = idfon_protocol::Operation {
            identity: identity.id,
            operation_id: format!("op_{message_id}"),
            method: request.method.clone(),
            status: idfon_protocol::OperationStatus::Queued,
            target: Some(room.id),
            request_fingerprint: Some(fingerprint),
            created_at: timestamp.clone(),
            updated_at: timestamp,
            idempotency_key: Some(key),
            message_id: Some(message_id),
            outbound: Some(envelope.clone()),
            delivery: None,
            durable: false,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        };
        state.operations.push(operation.clone());
        state.trim_history();
        state.save_or_warn();
        (operation, envelope, room.members)
    };
    let operation_id = operation.operation_id.clone();
    let identity = operation.identity.clone();
    let worker_store = Arc::clone(store);
    let worker_transport = Arc::clone(transport);
    let deadline = SendDeadline::after(SEND_DEADLINE);
    tokio::spawn(async move {
        let result = sender
            .broadcast(serde_json::to_vec(&envelope).unwrap_or_default().into())
            .await;
        let status = if result.is_ok() {
            idfon_protocol::OperationStatus::Delivered
        } else {
            let peers = {
                let state = worker_store.lock().expect("store mutex poisoned");
                members
                    .iter()
                    .filter_map(|member| state.peers.iter().find(|peer| peer.id == *member).cloned())
                    .collect::<Vec<_>>()
            };
            // Every member at once, each with the whole window: in turn, the
            // first unreachable one used it up and stopped the rest.
            let results = futures_util::future::join_all(
                peers
                    .iter()
                    .map(|peer| worker_transport.send_async(&identity, peer, &envelope, None, Some(deadline))),
            )
            .await;
            fan_out_status(&results)
        };
        let _ = tokio::task::spawn_blocking(move || update_operation(&worker_store, &operation_id, &identity, status))
            .await;
    });
    Some(success(
        request,
        serde_json::json!({"room": operation.target, "operation_ids": [operation.operation_id], "transport": "gossip", "status": "queued"}),
    ))
}

/// How a room message sent to each member directly ended: `delivered` when
/// every member acked, `expired` when the deadline cut an attempt off (its
/// ack didn't come in time), else `failed`.
fn fan_out_status(results: &[io::Result<idfon_protocol::MessageAck>]) -> idfon_protocol::OperationStatus {
    if results.iter().all(Result::is_ok) {
        idfon_protocol::OperationStatus::Delivered
    } else if results.iter().any(|result| {
        result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
    }) {
        idfon_protocol::OperationStatus::Expired
    } else {
        idfon_protocol::OperationStatus::Failed
    }
}

/// `room.create { id?, name?, members? }`. `id` defaults to a random topic id;
/// members are stored as **resolved peer ids** so a rename cannot drop one.
/// Membership is local state — nothing here is shared or authoritative.
fn room_create(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let identity_ref = request_identity(request);
    let id = request_text(&request.params, "id").unwrap_or_else(random_room_id);
    let name = request_text(&request.params, "name");
    // P6 project metadata: type + icon + repo (D5 keeps "task" out of here).
    let kind = request_text(&request.params, "kind").unwrap_or_else(|| "project".into());
    let icon = request_text(&request.params, "icon");
    let repo = request_text(&request.params, "repo");
    let call_auto_close = request
        .params
        .get("call_auto_close")
        .and_then(serde_json::Value::as_bool);
    let member_refs: Vec<String> = request
        .params
        .get("members")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut state = store.lock().expect("store mutex poisoned");
    let identity_id = identity_id_of(&state, &identity_ref);
    let members: Vec<String> = member_refs
        .iter()
        .map(|member_ref| resolve_peer_id(&state, &identity_id, member_ref))
        .collect();
    if !state.identities.iter().any(|identity| identity.id == identity_id) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "no active identity".into(),
            false,
        );
    }
    if let Some(response) = refuse_mixed_identities(request, &state, &identity_id, &member_refs) {
        return response;
    }
    if state
        .rooms
        .iter()
        .any(|room| room.identity == identity_id && room_matches(room, &id))
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("room already exists: {id}"),
            false,
        );
    }
    let room = idfon_protocol::Room {
        id,
        identity: identity_id,
        name,
        members,
        kind,
        icon,
        repo,
        call_auto_close,
    };
    state.rooms.push(room.clone());
    record_state_event(
        &mut state,
        &room.identity,
        "room.created",
        serde_json::json!({"room": room}),
    );
    state.save_or_warn();
    let identity = room.identity.clone();
    let members = room.members.clone();
    let room_id = room.id.clone();
    let store = Arc::clone(store);
    let transport = Arc::clone(transport);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            join_gossip_room(identity, room_id, members, store, transport).await;
        });
    }
    success(request, serde_json::json!({ "room": room }))
}

/// `room.join { room, name?, members? }` — imports a room id into local state.
/// Membership remains local because the current invite is intentionally just an
/// opaque room id; callers provide the peers they want to fan out to.
fn room_join(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let room_id = match request_text(&request.params, "room") {
        Some(room) if !room.is_empty() => room,
        _ => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "room is required".into(),
                false,
            )
        }
    };
    let identity_ref = request_identity(request);
    let identity_id = {
        let state = store.lock().expect("store mutex poisoned");
        identity_id_of(&state, &identity_ref)
    };
    {
        let state = store.lock().expect("store mutex poisoned");
        if let Some(existing) = state
            .rooms
            .iter()
            .find(|room| room.identity == identity_id && room.id == room_id)
        {
            return success(request, serde_json::json!({ "room": existing }));
        }
    }
    let mut params = request.params.clone();
    let Some(object) = params.as_object_mut() else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "room params must be an object".into(),
            false,
        );
    };
    object.insert("id".into(), serde_json::Value::String(room_id));
    let create = Request {
        method: "room.create".into(),
        params,
        ..request.clone()
    };
    let response = room_create(&create, store, Some(transport));
    match response.body {
        ResponseBody::Success { result, .. } => success(request, result),
        ResponseBody::Failure { error, .. } => {
            error_response(request.id.clone(), &request.method, error.code, error.message, false)
        }
    }
}

/// `room.list` — rooms for the calling identity.
/// `room.list { identity? }`: every identity's rooms (each names its
/// `identity`), or one identity's.
fn room_list(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let state = store.lock().expect("store mutex poisoned");
    let identity_id = request_text(&request.params, "identity").map(|identity| identity_id_of(&state, &identity));
    let rooms: Vec<idfon_protocol::Room> = state
        .rooms
        .iter()
        .filter(|room| identity_id.as_deref().is_none_or(|identity| room.identity == identity))
        .cloned()
        .collect();
    success(request, serde_json::json!({ "rooms": rooms }))
}

/// `room.update { room, name?, members?, icon?, repo?, kind? }` — change a
/// room's local record: the given fields replace the stored ones (`members`
/// replaces the whole list). Membership stays local (docs/chatrooms.md);
/// apps tell the other members with their own invite message. A changed
/// member list re-joins the gossip topic with the new peers.
fn room_update(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let room_ref = request_text(&request.params, "room").unwrap_or_default();
    let identity_ref = request_identity(request);
    let member_refs: Option<Vec<String>> =
        request
            .params
            .get("members")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
    let mut state = store.lock().expect("store mutex poisoned");
    let identity_id = identity_id_of(&state, &identity_ref);
    if let Some(response) = member_refs
        .as_ref()
        .and_then(|refs| refuse_mixed_identities(request, &state, &identity_id, refs))
    {
        return response;
    }
    let members = member_refs.map(|refs| {
        refs.iter()
            .map(|member_ref| resolve_peer_id(&state, &identity_id, member_ref))
            .collect::<Vec<_>>()
    });
    let Some(room) = state
        .rooms
        .iter_mut()
        .find(|room| room.identity == identity_id && room_matches(room, &room_ref))
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("room not found: {room_ref}"),
            false,
        );
    };
    if let Some(name) = request_text(&request.params, "name") {
        room.name = (!name.is_empty()).then_some(name);
    }
    if let Some(icon) = request_text(&request.params, "icon") {
        room.icon = (!icon.is_empty()).then_some(icon);
    }
    if let Some(repo) = request_text(&request.params, "repo") {
        room.repo = (!repo.is_empty()).then_some(repo);
    }
    if let Some(kind) = request_text(&request.params, "kind").filter(|kind| !kind.is_empty()) {
        room.kind = kind;
    }
    let members_changed = members.as_ref().is_some_and(|members| members != &room.members);
    if let Some(members) = members {
        room.members = members;
    }
    let room = room.clone();
    record_state_event(
        &mut state,
        &room.identity,
        "room.updated",
        serde_json::json!({"room": room}),
    );
    if members_changed {
        room_calls::members_changed(&mut state, &room);
    }
    // The change holds from here on, saved or not; a member taken out who
    // would be back after a restart must not be answered as gone.
    let saved = state.save(&state.data_dir);
    drop(state);
    if members_changed {
        room_calls::flush_live(store);
        let key = format!("{}:{}", room.identity, room.id);
        // Dropped: its reader stops.
        let left = store.lock().expect("store mutex poisoned").run.gossip.remove(&key);
        drop(left);
        if let (Some(transport), Ok(handle)) = (transport, tokio::runtime::Handle::try_current()) {
            let (identity, room_id, members) = (room.identity.clone(), room.id.clone(), room.members.clone());
            let store = Arc::clone(store);
            let transport = Arc::clone(transport);
            handle.spawn(async move {
                join_gossip_room(identity, room_id, members, store, transport).await;
            });
        }
    }
    if let Err(error) = saved {
        return not_saved(request, &error);
    }
    success(request, serde_json::json!({ "room": room }))
}

/// `room.leave { room }` — local only; the other members are not told.
fn room_leave(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let room_ref = request_text(&request.params, "room").unwrap_or_default();
    let identity_ref = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    let identity_id = identity_id_of(&state, &identity_ref);
    let topic_room_id = state
        .rooms
        .iter()
        .find(|room| room.identity == identity_id && room_matches(room, &room_ref))
        .map(|room| room.id.clone());
    // Out of the group is out of its call; said while the room can still
    // carry it.
    if let Some(room_id) = topic_room_id.as_deref() {
        if room_calls::leave_room(&mut state, &identity_id, room_id) {
            drop(state);
            room_calls::flush_live(store);
            state = store.lock().expect("store mutex poisoned");
        }
    }
    let before = state.rooms.len();
    state
        .rooms
        .retain(|room| !(room.identity == identity_id && room_matches(room, &room_ref)));
    let removed = before != state.rooms.len();
    // Answered as done, a group left while the disk was full came back at the
    // next start.
    let saved = state.save(&state.data_dir);
    drop(state);
    if let Some(room_id) = topic_room_id {
        let key = format!("{identity_id}:{room_id}");
        // Dropped: its reader stops.
        let left = store.lock().expect("store mutex poisoned").run.gossip.remove(&key);
        drop(left);
    }
    if let Err(error) = saved {
        return not_saved(request, &error);
    }
    success(request, serde_json::json!({ "removed": removed }))
}

/// The other identity whose endpoint a blob ticket in `text` names, when
/// `identity` sends it: the receiver would fetch from that endpoint and
/// learn both are yours. `blob.put` with `peer` (or `identity`) mints the
/// ticket on the right one.
fn ticket_from_another_identity(state: &Store, identity: &str, text: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("ticket="))
        .filter_map(|ticket| ticket.parse::<iroh_blobs::ticket::BlobTicket>().ok())
        .find_map(|ticket| {
            let provider = ticket.addr().id.to_string();
            state
                .identities
                .iter()
                .find(|other| other.id != identity && other.endpoint_id.as_deref() == Some(provider.as_str()))
                .map(|other| other.id.clone())
        })
}

/// A time-bound send: a group-call control (`IDFON-LIVE/1` with `room=`).
/// The next refresh replaces it, and a member unheard for long is dropped
/// (`room_call::REFRESH_MS`, `EXPIRE_MS`), so it skips what a chat message
/// needs. Sent: no idempotency lookup, no operation, no events, no saves.
/// Received: no duplicate index, operation, event or save (the room's call
/// drops stale and repeated controls by sequence number). Each refresh (then
/// every 10 s) used to be stored on both ends and saved up to four times, so
/// a long group call grew the state until saving it stalled the daemon.
fn is_time_bound(text: &str) -> bool {
    idfon_protocol::room_call::is_room_call_control(text)
}

/// [`is_time_bound`] for a whole envelope.
fn is_time_bound_envelope(envelope: &idfon_protocol::MessageEnvelope) -> bool {
    matches!(&envelope.content, idfon_protocol::MessageContent::Text { text } if is_time_bound(text))
}

/// `room.send { room, text, idempotency_key, capability_ticket?, retries?, durable? }`
///
/// Fan-out: one ordinary `message.send` per member carrying the same
/// `conversation`, so grants, tickets, retries and operations behave exactly as
/// they do for a 1:1 send. The per-member idempotency key is derived
/// deterministically from the caller's base key (`{base}:{member}`), so a
/// retried `room.send` dedupes per recipient instead of all-or-nothing.
/// `durable` makes each member's send an outbox item, as for 1:1: a member
/// who can't be reached stays `queued` (not sent yet) and gets it when they
/// next message us or on `operation.resume` (the room, or that member).
/// `deliveries` names each member's operation, so the apps can follow each
/// one and ring the doorbell of a member who stays unreachable. Room call
/// controls never set it: they are time-bound.
fn room_send(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let room_ref = request_text(&request.params, "room");
    let text = request_text(&request.params, "text");
    let base_key = request_text(&request.params, "idempotency_key");
    let identity_ref = request_identity(request);
    if room_ref.is_none() || text.is_none() || base_key.is_none() {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "room, text and idempotency_key are required".into(),
            false,
        );
    }
    let room_ref = room_ref.unwrap();
    let text = text.unwrap();
    let base_key = base_key.unwrap();
    let room = {
        let state = store.lock().expect("store mutex poisoned");
        let identity_id = identity_id_of(&state, &identity_ref);
        state
            .rooms
            .iter()
            .find(|room| room.identity == identity_id && room_matches(room, &room_ref))
            .cloned()
    };
    let room = match room {
        Some(room) => room,
        None => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("room not found: {room_ref}"),
                false,
            )
        }
    };
    if let Some(response) = gossip_room_send(request, store, transport) {
        return response;
    }
    let capability_ticket = request.params.get("capability_ticket").cloned();
    let delivery = request.params.get("delivery").cloned();
    let retries = request.params.get("retries").cloned();
    let durable = request.params.get("durable").cloned();
    let mut operation_ids: Vec<String> = Vec::new();
    let mut deliveries: Vec<serde_json::Value> = Vec::new();
    let mut failures: Vec<serde_json::Value> = Vec::new();
    for member in &room.members {
        let mut params = serde_json::json!({
            "identity": room.identity,
            "to": member,
            "text": text,
            "idempotency_key": format!("{base_key}:{member}"),
            "conversation": room.id,
        });
        if let Some(ticket) = &capability_ticket {
            params["capability_ticket"] = ticket.clone();
        }
        if let Some(delivery) = &delivery {
            params["delivery"] = delivery.clone();
        }
        if let Some(retries) = &retries {
            params["retries"] = retries.clone();
        }
        if let Some(durable) = &durable {
            params["durable"] = durable.clone();
        }
        let sub_request = Request {
            version: PROTOCOL_VERSION,
            id: format!("{}-{member}", request.id),
            method: "message.send".into(),
            params,
        };
        match send_message(&sub_request, store, Some(transport)).body {
            ResponseBody::Success { result, .. } => {
                if let Some(operation_id) = result.get("operation_id").and_then(serde_json::Value::as_str) {
                    operation_ids.push(operation_id.to_owned());
                    deliveries.push(serde_json::json!({"peer": member, "operation_id": operation_id}));
                }
            }
            ResponseBody::Failure { error, .. } => failures.push(serde_json::json!({
                "peer": member,
                "code": format!("{:?}", error.code),
                "message": error.message,
            })),
        }
    }
    success(
        request,
        serde_json::json!({
            "room": room.id,
            "operation_ids": operation_ids,
            "deliveries": deliveries,
            "failures": failures,
        }),
    )
}

fn send_message(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    // Fail closed before recording anything: a send queued with no transport
    // would end up marked Failed instead of waiting for the bind to finish.
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let to = request_text(&request.params, "to");
    // The contact's identity (`route_identity`) or an explicit one.
    let identity_id = identity_id_of(&store.lock().expect("store mutex poisoned"), &request_identity(request));
    let text = request_text(&request.params, "text");
    let key = request_text(&request.params, "idempotency_key");
    let conversation = request
        .params
        .get("conversation")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let capability_ticket = request
        .params
        .get("capability_ticket")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());
    let delivery_policy = request
        .params
        .get("delivery")
        .cloned()
        .and_then(|value| serde_json::from_value::<idfon_protocol::DeliveryPolicy>(value).ok());
    // Outbox semantics (Operation::durable): undeliverable stays Queued.
    let durable = request
        .params
        .get("durable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let retries = request
        .params
        .get("retries")
        .and_then(serde_json::Value::as_u64)
        // A push-woken callee's transport needs seconds to come up (its
        // endpoint binds before it starts accepting), so a single attempt
        // fails within ~0.25s of the wake — the call invite never arrives and
        // an answered call can never connect (the #51 wake legs). Default to
        // a few backoff-paced retries.
        .unwrap_or(4)
        .min(5) as usize;
    // A send that can't wait in the outbox has until its deadline
    // ([`SEND_DEADLINE`]), counted from now.
    let deadline = (!durable).then(|| {
        let after = request
            .params
            .get("deadline_ms")
            .and_then(serde_json::Value::as_u64)
            .map_or(SEND_DEADLINE, |ms| Duration::from_millis(ms.min(MAX_SEND_DEADLINE_MS)));
        SendDeadline::after(after)
    });
    if to.is_none()
        || text.is_none()
        || key.is_none()
        || text.as_deref().is_some_and(str::is_empty)
        || key.as_deref().is_some_and(str::is_empty)
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "text is required (use --text, --file, or --stream)".into(),
            false,
        );
    }
    let to = to.unwrap();
    let text = text.unwrap();
    let key = key.unwrap();
    // What every receiver refuses (`receive_message`).
    if text_exceeds_an_event(&text) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "message text is too long; send it as a file".into(),
            false,
        );
    }
    let time_bound = is_time_bound(&text);
    let fingerprint =
        serde_json::to_string(&serde_json::json!({"to": to, "text": text, "conversation": conversation})).unwrap();
    // Diagnostics pass through here on their way to the monitor: keep a copy
    // as queryable views (`docs/mcp-control.md` slice 1). Best-effort.
    let mut state = store.lock().expect("store mutex poisoned");
    crate::diag_views::record(&state.data_dir, &text);
    let identity = match state.find_identity(&identity_id).cloned() {
        Some(identity) => identity,
        None => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "no active identity".into(),
                false,
            )
        }
    };
    if let Some(other) = ticket_from_another_identity(&state, &identity.id, &text) {
        tracing::warn!(target: "idfon.daemon", identity = %identity.id, other = %other, "message send refused: a file ticket names another identity's endpoint");
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!(
                "this file was stored as your {other} identity; send it again as {}",
                identity.id
            ),
            false,
        );
    }
    let peer = match contacts::find(&state.peers, Some(&identity.id), &to) {
        Some(peer) => peer.clone(),
        None => {
            tracing::warn!(target: "idfon.daemon", identity = %identity.id, target_peer = %to, "message send peer lookup failed");
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "peer not found".into(),
                false,
            );
        }
    };
    info_unless!(time_bound, target: "idfon.daemon", identity = %identity.id, target_peer = %to, peer = %peer.id, endpoint_id = ?peer.endpoint_id, endpoint_addr_len = ?peer.endpoint_addr.as_ref().map(String::len), key = %key, "message send peer resolved");
    let is_self = identity
        .public_key
        .as_deref()
        .is_some_and(|public_key| public_key == peer.id)
        || identity
            .endpoint_id
            .as_deref()
            .is_some_and(|endpoint_id| peer.endpoint_id.as_deref() == Some(endpoint_id));
    if is_self {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "cannot send a message to the sending identity".into(),
            false,
        );
    }
    if !has_grant_for_conversation(
        &state,
        &identity.id,
        &peer.id,
        &idfon_protocol::Capability::MessageSend,
        conversation.as_deref(),
    ) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            "message.send capability denied".into(),
            false,
        );
    }
    // A picture of your screen (an `IDFON-FILE/1` marked `screen=1`) leaves
    // only for a peer you let see it: the `screen.read` grant (the app makes
    // a short one for "Allow once"). The app asks; the daemon holds the line
    // even if the app gets it wrong (idfon-home docs/ios-ui-audit.md §5.4).
    if is_screen_capture(&text)
        && !has_grant(
            &state,
            &identity.id,
            &peer.id,
            &idfon_protocol::Capability::new(SCREEN_READ),
        )
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            "screen.read capability denied".into(),
            false,
        );
    }
    // A successful send also establishes the local receive side of the reply path.
    let mut grant_added = false;
    if !state.grants.iter().any(|grant| {
        grant.identity == identity.id
            && grant.subject == peer.id
            && grant.capability == idfon_protocol::Capability::MessageReceive
    }) {
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: identity.id.clone(),
            subject: peer.id.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        grant_added = true;
    }
    // A time-bound send has a fresh key every time: nothing to look up.
    let existing = if time_bound {
        None
    } else {
        state.operations.iter().find(|operation| {
            operation.identity == identity.id
                && operation.target.as_deref() == Some(peer.id.as_str())
                && operation.idempotency_key.as_deref() == Some(&key)
        })
    };
    if let Some(existing) = existing {
        if existing.request_fingerprint.as_deref() != Some(fingerprint.as_str()) {
            // Log it: clients reuse keys after restarts and a silent conflict
            // looks like a vanished message (found via a stuck video call).
            tracing::warn!(target: "idfon.daemon", identity = %identity.id, key = %key, existing_operation = %existing.operation_id, "message send idempotency conflict");
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::IdempotencyKeyConflict,
                "idempotency key was reused with different content".into(),
                false,
            );
        }
        return success(
            request,
            serde_json::json!({"operation_id": existing.operation_id, "status": existing.status}),
        );
    }
    let signing_key = match state.identity_key(&identity.id) {
        Ok(key) => key,
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                false,
            )
        }
    };
    let message_id = state.next_message_id();
    let mut envelope = match idfon_core::sign_message_with_ticket(
        &signing_key,
        identity.endpoint_id.unwrap_or_default(),
        message_id.clone(),
        idfon_protocol::MessageContent::Text { text },
        &key,
        conversation,
        capability_ticket,
    ) {
        Ok(envelope) => envelope,
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                false,
            )
        }
    };
    // Correlation id for the logical send. A caller-supplied `trace` wins;
    // otherwise mint one so every outbound flow is joinable end to end. A
    // room call control (time-bound) gets none unless the caller gave one:
    // its refreshes join nothing.
    envelope.trace = request_text(&request.params, "trace").or_else(|| (!time_bound).then(idfon_core::new_traceparent));
    // This identity's devices, signed: the receiver takes a message only from
    // an endpoint its sender's set names, and learns a new phone from it.
    envelope.device_set = identity.device_set.clone();
    // Advertise this process's telemetry participation alongside the trace.
    envelope.telemetry = envelope.trace.is_some().then(|| idfon_telemetry::mode().to_string());
    // Caller-pushed per-turn context (e.g. the active per-contact speech
    // settings). Unsigned like `trace`; bounded so it cannot bloat the envelope.
    envelope.context = request_text(&request.params, "context")
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(MAX_CONTEXT_CHARS).collect());
    // Added with an introduction and nothing heard from them yet: tell them
    // who introduced us (docs/protocol.md "Introductions").
    envelope.introduction = introductions::pending_token(&state, &identity.id, &peer.id);
    // Added from their invite or QR code and nothing heard yet: bring its
    // token back, so they add us too (swaps.rs).
    envelope.swap = swaps::pending_token(&state, &identity.id, &peer.id, introductions::epoch_now());
    let timestamp = now();
    let operation = idfon_protocol::Operation {
        identity: identity.id.clone(),
        operation_id: format!("op_{message_id}"),
        method: request.method.clone(),
        status: idfon_protocol::OperationStatus::Queued,
        target: Some(peer.id.clone()),
        request_fingerprint: Some(fingerprint),
        created_at: timestamp.clone(),
        updated_at: timestamp,
        idempotency_key: Some(key),
        message_id: Some(envelope.message_id.clone()),
        outbound: Some(envelope.clone()),
        delivery: delivery_policy.clone(),
        durable,
        attempts: 0,
        next_attempt_at: None,
        failure: None,
    };
    // A time-bound send leaves no operation, and saves only a new grant.
    let result = if !time_bound {
        state.operations.push(operation.clone());
        state.trim_history();
        let saved = state.save(&state.data_dir);
        if saved.is_err() {
            // Not sent, and answered so: left here, the retry found this and
            // was answered "queued" for a send nothing would ever start.
            state
                .operations
                .retain(|kept| kept.identity != operation.identity || kept.operation_id != operation.operation_id);
        }
        saved
    } else if grant_added {
        state.save(&state.data_dir)
    } else {
        Ok(())
    };
    drop(state);
    if let Err(error) = result {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    info_unless!(
        time_bound,
        target: "idfon.daemon",
        identity = %operation.identity,
        operation_id = %operation.operation_id,
        message_id = %operation.message_id.as_deref().unwrap_or(""),
        peer = %peer.id,
        trace = ?envelope.trace,
        "message send queued"
    );
    let operation_id = operation.operation_id.clone();
    let response_message_id = envelope.message_id.clone();
    if durable && !time_bound {
        // An outbox item from the start: it goes in queue order with what
        // waits for this peer already (`OutboxRound`), and a new send makes
        // that queue due at once (the user is writing to them now).
        let queue = (identity.id.clone(), peer.id.clone());
        make_due(
            &mut store.lock().expect("store mutex poisoned"),
            Some(&queue.0),
            &queue.1,
        );
        start_round(store, transport, &queue, retries + 1);
        return success(
            request,
            serde_json::json!({"operation_id": operation.operation_id, "message_id": response_message_id, "status": "queued", "authenticated": true}),
        );
    }
    let worker_store = Arc::clone(store);
    let worker_transport = Arc::clone(transport);
    let worker_envelope = envelope.clone();
    let worker_peer = peer.clone();
    let worker_policy = delivery_policy.clone();
    let worker_identity = identity.id.clone();
    tokio::spawn(async move {
        if !time_bound {
            let transition = tokio::task::spawn_blocking({
                let store = Arc::clone(&worker_store);
                let operation_id = operation_id.clone();
                let identity = worker_identity.clone();
                move || {
                    update_operation(
                        &store,
                        &operation_id,
                        &identity,
                        idfon_protocol::OperationStatus::Transmitting,
                    )
                }
            })
            .await;
            // Sent all the same: the caller was told it is on its way, and a
            // send given up here stayed "transmitting" until a restart.
            if let Err(error) = transition.map_err(io::Error::other).flatten() {
                tracing::warn!(target: "idfon.daemon", operation_id = %operation_id, error = %error, "saving a send's status failed; sending");
            }
        }
        let mut delivery = Err(io::Error::other("no transport attempt"));
        let past = |deadline: Option<SendDeadline>, pause: Duration| {
            deadline.is_some_and(|deadline| deadline.passed_within(pause))
        };
        let mut expired = false;
        for attempt in 0..=retries {
            if past(deadline, Duration::ZERO) {
                expired = true;
                break;
            }
            info_unless!(time_bound, target: "idfon.daemon", identity = %worker_identity, operation_id = %operation_id, message_id = %worker_envelope.message_id, attempt, "message send transport attempt");
            if !time_bound && is_cancelled(&worker_store, &operation_id, &worker_identity) {
                let _ = update_operation(
                    &worker_store,
                    &operation_id,
                    &worker_identity,
                    idfon_protocol::OperationStatus::Cancelled,
                );
                return;
            }
            let transport = Arc::clone(&worker_transport);
            let peer = worker_peer.clone();
            let envelope = worker_envelope.clone();
            let identity = worker_identity.clone();
            let policy = worker_policy.clone();
            delivery = match tokio::task::spawn_blocking(move || {
                transport.send(&identity, &peer, &envelope, policy.as_ref(), deadline)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(io::Error::other(error)),
            };
            match &delivery {
                Ok(ack) => {
                    info_unless!(time_bound, target: "idfon.daemon", identity = %worker_identity, operation_id = %operation_id, message_id = %worker_envelope.message_id, status = ?ack.status, "message send delivered")
                }
                Err(error) if refused(error) => {
                    tracing::warn!(target: "idfon.daemon", identity = %worker_identity, operation_id = %operation_id, message_id = %worker_envelope.message_id, error = %error, "message send refused by the receiver")
                }
                Err(error) => {
                    tracing::error!(target: "idfon.daemon", identity = %worker_identity, operation_id = %operation_id, message_id = %worker_envelope.message_id, error = %error, "message send attempt failed")
                }
            }
            if delivery.as_ref().map_or_else(refused, |_| true) {
                break;
            }
            if attempt < retries {
                // Backoff: the peer may just be waking (transport cold).
                let pause = Duration::from_millis(500 << attempt.min(3));
                if past(deadline, pause) {
                    expired = true;
                    break;
                }
                tokio::time::sleep(pause).await;
            }
        }
        // Undelivered at its deadline (a last attempt cut off by it too).
        let expired =
            (expired || past(deadline, Duration::ZERO)) && delivery.as_ref().is_err_and(|error| !refused(error));
        let status = if expired {
            idfon_protocol::OperationStatus::Expired
        } else {
            final_send_status(&delivery, durable)
        };
        info_unless!(
            time_bound,
            target: "idfon.daemon",
            identity = %worker_identity,
            operation_id = %operation_id,
            message_id = %worker_envelope.message_id,
            status = ?status,
            "message send finished"
        );
        if delivery.is_ok() {
            // Delivered: the next wait for them may ring their doorbell again.
            doorbell::delivered(&worker_identity, &worker_peer.id);
        }
        if !time_bound {
            let identity = worker_identity.clone();
            let reason = failure_reason(&delivery);
            let _ = tokio::task::spawn_blocking(move || {
                if status == idfon_protocol::OperationStatus::Failed {
                    let mut state = worker_store.lock().expect("store mutex poisoned");
                    set_operation_failed(&mut state, &operation_id, &identity, reason);
                    state.save_or_warn();
                    Ok(())
                } else {
                    update_operation(&worker_store, &operation_id, &identity, status)
                }
            })
            .await;
        }
    });
    success(
        request,
        serde_json::json!({"operation_id": operation.operation_id, "message_id": response_message_id, "status": "queued", "authenticated": true}),
    )
}

fn is_cancelled(store: &Arc<Mutex<Store>>, operation_id: &str, identity: &str) -> bool {
    store
        .lock()
        .expect("store mutex poisoned")
        .operations
        .iter()
        .any(|operation| {
            is_send_operation(operation, operation_id, identity)
                && operation.status == idfon_protocol::OperationStatus::Cancelled
        })
}

/// Whether `operation` is the send `operation_id` names for `identity`. The
/// send path matches on the outbound message as well as the id: a store
/// written before received messages got their own ids (`op_in_`) can hold a
/// received message's record under a send's id, ahead of it.
fn is_send_operation(operation: &idfon_protocol::Operation, operation_id: &str, identity: &str) -> bool {
    operation.operation_id == operation_id && operation.identity == identity && operation.outbound.is_some()
}

/// The operation `id` names (of `identity`, when given), a send first. A
/// received message took the id of a queued send (`op_<message id>`; they
/// are `op_in_` now), and a store written before still holds both: the
/// received one answered, so a queued message showed as delivered and its
/// cancel missed it (the resume then sent a message the user deleted).
fn operation_index(operations: &Records<idfon_protocol::Operation>, id: &str, identity: Option<&str>) -> Option<usize> {
    let named = |operation: &idfon_protocol::Operation| {
        operation.operation_id == id && identity.is_none_or(|identity| operation.identity == identity)
    };
    operations
        .iter()
        .position(|operation| named(operation) && operation.outbound.is_some())
        .or_else(|| operations.iter().position(named))
}

fn operation_cancel(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(id) = request.params.get("operation_id").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation_id is required".into(),
            false,
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let identity = request_text(&request.params, "identity");
    let Some(mut operation) =
        operation_index(&state.operations, id, identity.as_deref()).and_then(|index| state.operations.get_mut(index))
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation not found".into(),
            false,
        );
    };
    if matches!(
        operation.status,
        idfon_protocol::OperationStatus::Delivered
            | idfon_protocol::OperationStatus::Failed
            | idfon_protocol::OperationStatus::Expired
    ) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation is already terminal".into(),
            false,
        );
    }
    operation.status = idfon_protocol::OperationStatus::Cancelled;
    operation.updated_at = now();
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"operation_id": id, "status": "cancelled"}))
}

fn update_operation(
    store: &Arc<Mutex<Store>>,
    operation_id: &str,
    identity: &str,
    status: idfon_protocol::OperationStatus,
) -> io::Result<()> {
    let mut state = store.lock().expect("store mutex poisoned");
    set_operation_status(&mut state, operation_id, identity, status);
    let data_dir = state.data_dir.clone();
    state.save(&data_dir)
}

/// The status change and its `operation.state_changed` event, under a held
/// store lock (no save).
fn set_operation_status(
    state: &mut Store,
    operation_id: &str,
    identity: &str,
    status: idfon_protocol::OperationStatus,
) {
    let Some(mut operation) = state
        .operations
        .iter_mut()
        .find(|operation| is_send_operation(operation, operation_id, identity))
    else {
        return;
    };
    // A cancel is final. An attempt in flight when it came used to queue
    // the message again, and a later resume sent what the user deleted;
    // only a delivery that happened anyway is recorded over it.
    if operation.status == idfon_protocol::OperationStatus::Cancelled
        && !matches!(
            status,
            idfon_protocol::OperationStatus::Cancelled | idfon_protocol::OperationStatus::Delivered
        )
    {
        return;
    }
    tracing::info!(target: "idfon.daemon", identity = %identity, operation_id = %operation_id, message_id = ?operation.message_id, status = ?status, "operation state changed");
    if status != idfon_protocol::OperationStatus::Failed {
        operation.failure = None;
    }
    if !matches!(
        status,
        idfon_protocol::OperationStatus::Queued | idfon_protocol::OperationStatus::Transmitting
    ) {
        // Out of the outbox: no round counts for it any more.
        operation.attempts = 0;
        operation.next_attempt_at = None;
    }
    operation.status = status.clone();
    operation.updated_at = now();
    let message_id = operation.message_id.clone();
    let failure = operation.failure.clone();
    let event_number = next_event_number(&state.events);
    let cursor = format!("cur_{event_number:020}");
    state.events.push(idfon_protocol::Event {
        event_id: format!("evt_{operation_id}_{event_number}"),
        cursor,
        r#type: "operation.state_changed".into(),
        timestamp: now(),
        identity: "default".into(),
        data: serde_json::json!({"operation_id": operation_id, "status": status, "message_id": message_id, "failure": failure}),
    });
    if state.events.len() > EVENT_RETENTION {
        let excess = state.events.len() - EVENT_RETENTION;
        state.events.remove_range(..excess);
    }
}

/// The send ends `failed` for `reason` (`Operation::failure`), with its
/// event, under a held store lock (no save).
fn set_operation_failed(state: &mut Store, operation_id: &str, identity: &str, reason: &str) {
    if let Some(mut operation) = state
        .operations
        .iter_mut()
        .find(|operation| is_send_operation(operation, operation_id, identity))
    {
        if operation.status == idfon_protocol::OperationStatus::Cancelled {
            return;
        }
        operation.failure = Some(reason.to_owned());
    }
    set_operation_status(state, operation_id, identity, idfon_protocol::OperationStatus::Failed);
}

/// Why a send that did not deliver failed (`Operation::failure`).
fn failure_reason(delivery: &io::Result<idfon_protocol::MessageAck>) -> &'static str {
    match delivery {
        Err(error) if refused(error) => "refused",
        _ => "unreachable",
    }
}

fn receive_message(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let envelope = match serde_json::from_value::<idfon_protocol::MessageEnvelope>(request.params.clone()) {
        Ok(envelope) => envelope,
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("invalid message envelope: {error}"),
                false,
            )
        }
    };
    // Before anything logs or stores a field: the sender may be anyone.
    if let Some(field) = oversized_field(&envelope) {
        tracing::warn!(target: "idfon.daemon", field, "message receive rejected: field too long");
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("message {field} is longer than {MAX_MESSAGE_FIELD_BYTES} bytes"),
            false,
        );
    }
    // The app reads a message as an event, and an event must fit a response.
    let idfon_protocol::MessageContent::Text { text } = &envelope.content;
    if text_exceeds_an_event(text) {
        tracing::warn!(target: "idfon.daemon", "message receive rejected: text too long");
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "message text is too long".into(),
            false,
        );
    }
    if let Err(error) = idfon_core::verify_message(&envelope) {
        tracing::error!(
            target: "idfon.daemon",
            message_id = %envelope.message_id,
            sender = %envelope.sender.peer_id,
            error = %error,
            "message receive authentication failed"
        );
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Unauthorized,
            error.to_string(),
            false,
        );
    }
    // The sender's devices, when the message brings them: a set its account
    // key signed. A set that doesn't verify is refused like a bad signature.
    let sender_set = match envelope.device_set.as_deref() {
        Some(token) => match idfon_core::devices::DeviceSet::decode(&envelope.sender.peer_id, token) {
            Ok(set) => Some(set),
            Err(error) => {
                tracing::warn!(target: "idfon.daemon", message_id = %envelope.message_id, sender = %envelope.sender.peer_id, error = %error, "message receive rejected: invalid device set");
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::Unauthorized,
                    format!("invalid device set: {error}"),
                    false,
                );
            }
        },
        None => None,
    };
    let remote = transport_remote_id(&request.params);
    let mut state = store.lock().expect("store mutex poisoned");
    // Straight from its sender: the connection's endpoint must be one the
    // signer's newest set names (or its own key, for a single-key node). A
    // signed message replayed from another endpoint, or from a device the
    // account has since dropped, is refused.
    if let Some(remote) = &remote {
        if !devices::vouches(&state.peers, &envelope.sender.peer_id, sender_set.as_ref(), remote) {
            tracing::warn!(target: "idfon.daemon", message_id = %envelope.message_id, sender = %envelope.sender.peer_id, remote = %remote, "message receive rejected: not one of the sender's devices");
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Unauthorized,
                "the sending endpoint is not one of the sender's devices".into(),
                false,
            );
        }
    }
    // Before anything is stored, from anyone: see the module.
    if inbound_hold::refuses(&state.data_dir) {
        return inbound_hold::refusal(request);
    }
    // A newer set moves every record of the account to its devices.
    if let Some(set) = &sender_set {
        let address = transport_remote_addr(&request.params);
        if devices::adopt(
            &mut state.peers,
            set,
            remote.as_deref().map(|remote| (remote, address.as_deref())),
        ) {
            state.leave_out_identity_keys();
            tracing::info!(target: "idfon.daemon", sender = %envelope.sender.peer_id, version = set.version(), "contact's devices updated from their signed set");
            state.save_or_warn();
        }
    }
    // Straight from one of their devices (vouched for above): its current
    // address, so the direct ones stay fresh (`DIRECT_ADDRESS_KEEP_SECS`).
    if let (Some(remote), Some(address)) = (remote.as_deref(), transport_remote_addr(&request.params)) {
        if learn_address(&mut state, &envelope.sender.peer_id, remote, &address) {
            state.save_or_warn();
        }
    }
    // The sender's endpoint as far as this message proves it: the
    // connection's, or a claim its signed devices back (room gossip).
    let sender_endpoint = remote.clone().or_else(|| {
        let claim = &envelope.sender.endpoint_id;
        (!claim.is_empty() && devices::vouches(&state.peers, &envelope.sender.peer_id, sender_set.as_ref(), claim))
            .then(|| claim.clone())
    });
    let receiving_identity = request_identity(request);
    let time_bound = is_time_bound_envelope(&envelope);
    info_unless!(time_bound, target: "idfon.daemon", identity = %receiving_identity, message_id = %envelope.message_id, sender = %envelope.sender.peer_id, sender_endpoint = %envelope.sender.endpoint_id, trace = ?envelope.trace, telemetry = ?envelope.telemetry, "message receive authenticated");
    if let Some(token) = &envelope.capability_ticket {
        let Ok(ticket) = idfon_core::CapabilityTicket::decode(token) else {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::CapabilityDenied,
                "invalid or expired capability ticket".into(),
                false,
            );
        };
        if ticket.issuer()
            != state
                .identities
                .iter()
                .find(|identity| identity.id == receiving_identity)
                .and_then(|identity| identity.public_key.clone())
                .unwrap_or_default()
            || ticket
                .subject()
                .as_deref()
                .is_some_and(|subject| subject != envelope.sender.peer_id)
            || ticket
                .conversation()
                .is_some_and(|scope| Some(scope) != envelope.conversation.as_deref())
            || !ticket
                .capabilities()
                .contains(&idfon_protocol::Capability::MessageReceive)
            || state.revoked_tickets.iter().any(|id| id == ticket.ticket_id())
            || ticket.is_expired(now().parse::<u64>().unwrap_or(0))
        {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::CapabilityDenied,
                "invalid or expired capability ticket".into(),
                false,
            );
        }
    }
    // Split identities (#56): either key counts (`is_known_sender`).
    let known_peer = is_known_sender(&state, &receiving_identity, &envelope, sender_endpoint.as_deref());
    // A verified ticket (issuer = this identity, unexpired, unrevoked,
    // subject-bound, contains message.receive) is the sender's standing
    // authorization: it satisfies the gate even when the grant has not been
    // materialized yet — always the case on a fresh cross-daemon pairing.
    // `access.revoke` is newer than any ticket they hold, and ends it; only
    // `access.grant` undoes that.
    let ticket_counts = envelope.capability_ticket.is_some()
        && !revoked_here(
            &state,
            &receiving_identity,
            &envelope.sender.peer_id,
            &idfon_protocol::Capability::MessageReceive,
        );
    let allowed = ticket_counts
        || has_grant_for_conversation(
            &state,
            &receiving_identity,
            &envelope.sender.peer_id,
            &idfon_protocol::Capability::MessageReceive,
            envelope.conversation.as_deref(),
        );
    let blocked = !known_peer
        && state
            .blocked_senders
            .iter()
            .any(|blocked| blocked.identity == receiving_identity && blocked.peer_id == envelope.sender.peer_id);
    drop(state);
    // A contact telling us its devices changed (`IDFON-DEVICES/1`): the set
    // taken in above is the whole message. Never shown: no event, no chat
    // row, no contact request. Anyone who can connect reaches this, a
    // stranger included, and gains nothing past the checks above: the
    // signature, an endpoint the signer's newest set names (`vouches`),
    // and `adopt`, which moves only the signer's own records and only to a
    // newer set its key signed. A stranger's is dropped, not held; one this
    // identity blocked gets the refusal their other messages get.
    if devices::is_announcement(text) {
        if blocked {
            return refuse_unknown_sender(request, &receiving_identity, &envelope, "blocked");
        }
        return success(
            request,
            serde_json::json!({"message_id": envelope.message_id, "status": "delivered"}),
        );
    }
    if known_peer && envelope.swap.is_some() {
        // A contact who added our card again from an invite or QR code:
        // nothing to add, but the token is spent, so a copy adds no one.
        use_up_swap(store, &receiving_identity, &envelope);
    }
    if !known_peer {
        // They added us from our invite or QR code and brought its token
        // back: now a contact, the message arrives as one (swaps.rs).
        if admit_by_swap(request, store, &receiving_identity, &envelope) {
            return receive_message(request, store);
        }
        // Not a contact: hold plain text as a contact request instead of
        // refusing it (docs/protocol.md "Contact requests").
        return hold_contact_request(request, store, &receiving_identity, &envelope);
    }
    if !allowed {
        tracing::warn!(target: "idfon.daemon", identity = %receiving_identity, message_id = %envelope.message_id, sender = %envelope.sender.peer_id, trace = ?envelope.trace, "message receive rejected: capability denied");
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            "sender lacks message.receive capability".into(),
            false,
        );
    }
    info_unless!(
        time_bound,
        target: "idfon.daemon",
        identity = %receiving_identity,
        message_id = %envelope.message_id,
        sender = %envelope.sender.peer_id,
        trace = ?envelope.trace,
        telemetry = ?envelope.telemetry,
        "message receive accepted"
    );
    let mut state = store.lock().expect("store mutex poisoned");
    let grants_before = state.grants.len();
    // A message from them: they know who we are, so stop attaching the
    // introduction (persisted now, since a duplicate returns early).
    // The same for a swap token from their card: they have us now.
    let cleared_intro = introductions::clear_pending(&mut state, &receiving_identity, &envelope.sender.peer_id);
    let cleared_swap = swaps::clear_pending(&mut state, &receiving_identity, &envelope.sender.peer_id);
    if cleared_intro || cleared_swap {
        let data_dir = state.data_dir.clone();
        if let Err(error) = state.save(&data_dir) {
            tracing::warn!(target: "idfon.daemon", error = %error, "could not persist the cleared introduction or swap token");
        }
    }
    // Receiving an authorized message establishes the reciprocal reply path.
    // Do not resurrect a grant that was explicitly revoked or expired.
    if !state.grants.iter().any(|grant| {
        grant.identity == receiving_identity
            && grant.subject == envelope.sender.peer_id
            && grant.capability == idfon_protocol::Capability::MessageSend
    }) {
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: receiving_identity.clone(),
            subject: envelope.sender.peer_id.clone(),
            conversation: envelope.conversation.clone(),
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
    }
    // The sender presented this identity's verified ticket: materialize its
    // capabilities as grants (message.receive, live.audio.subscribe, …) so
    // replies and live sessions work across daemons, where pairing creates
    // no grants (no shared store).
    let mut grants_changed = state.grants.len() != grants_before;
    if let Some(ticket) = envelope
        .capability_ticket
        .as_deref()
        .and_then(|token| idfon_core::CapabilityTicket::decode(token).ok())
    {
        grants_changed |= grant_from_ticket(
            &mut state,
            &receiving_identity,
            &envelope.sender.peer_id,
            envelope.conversation.as_deref(),
            &ticket,
        );
    }
    // A group-call control is time-bound (`is_time_bound`): only the room's
    // call sees it, and it is saved only for a grant it brought.
    let idfon_protocol::MessageContent::Text { text } = &envelope.content;
    if is_time_bound(text) {
        room_calls::on_received(
            &mut state,
            &receiving_identity,
            &envelope.sender.peer_id,
            envelope.conversation.as_deref(),
            text,
        );
        if grants_changed {
            state.save_or_warn();
        }
        drop(state);
        room_calls::flush_live(store);
        return success(
            request,
            serde_json::json!({"message_id": envelope.message_id, "status": "delivered"}),
        );
    }
    if let Some(existing) = state.received.iter().find(|known| {
        known.identity == receiving_identity
            && known.peer_id == envelope.sender.peer_id
            && known.idempotency_key == envelope.idempotency_key
            && known.conversation == envelope.conversation
    }) {
        if existing.content != content_hash(text) {
            tracing::warn!(target: "idfon.daemon", identity = %receiving_identity, message_id = %envelope.message_id, sender = %envelope.sender.peer_id, "message receive rejected: duplicate key with different content");
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::IdempotencyKeyConflict,
                "idempotency key was reused with different content".into(),
                false,
            );
        }
        tracing::info!(
            target: "idfon.daemon",
            identity = %receiving_identity,
            message_id = %existing.message_id,
            sender = %envelope.sender.peer_id,
            trace = ?envelope.trace,
            "message receive duplicate"
        );
        // The sender forgets the message on this answer.
        if let Err(error) = state.save_unsaved() {
            return not_saved(request, &error);
        }
        return success(
            request,
            serde_json::json!({
                "message_id": existing.message_id,
                "status": "duplicate",
            }),
        );
    }
    let now = now();
    let operation = idfon_protocol::Operation {
        identity: receiving_identity.clone(),
        // `op_in_`, never `op_`: the id is the sender's, and every store
        // numbers its own sends `msg_1`, `msg_2`, …, so a received `msg_7`
        // took the id of our own send `msg_7`. Lookups take the first match:
        // a queued send behind such a record was never sent
        // (`is_send_operation`).
        operation_id: format!("op_in_{}", envelope.message_id),
        method: request.method.clone(),
        status: idfon_protocol::OperationStatus::Delivered,
        target: Some(envelope.sender.peer_id.clone()),
        request_fingerprint: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        idempotency_key: Some(envelope.idempotency_key.clone()),
        message_id: Some(envelope.message_id.clone()),
        outbound: None,
        delivery: None,
        durable: false,
        attempts: 0,
        next_attempt_at: None,
        failure: None,
    };
    state.received.push(ReceivedKey::new(
        &receiving_identity,
        &envelope.sender.peer_id,
        &envelope.idempotency_key,
        envelope.conversation.as_deref(),
        &envelope.message_id,
        text,
    ));
    state.operations.push(operation.clone());
    state.trim_history();
    let cursor = format!("cur_{:020}", next_event_number(&state.events));
    let identity = receiving_identity.clone();
    state.events.push(idfon_protocol::Event {
        event_id: format!("evt_{}", envelope.message_id),
        cursor,
        r#type: "message.received".into(),
        timestamp: now,
        identity,
        // `idempotency_key` is the sender's key for this message: unlike
        // `message_id` (per recipient), a room send carries one base key to
        // every member, so apps use it to name a message (reactions, edits,
        // receipts: docs/chat-envelopes.md).
        // `endpoint_id`: the sender's device (its endpoint), when the message
        // proves it; what a call's media admits (`media_live_admit`).
        data: serde_json::json!({"message_id": envelope.message_id, "peer_id": envelope.sender.peer_id, "endpoint_id": sender_endpoint, "conversation": envelope.conversation, "idempotency_key": envelope.idempotency_key, "text": match &envelope.content { idfon_protocol::MessageContent::Text { text } => text }}),
    });
    if state.events.len() > EVENT_RETENTION {
        let excess = state.events.len() - EVENT_RETENTION;
        state.events.remove_range(..excess);
    }
    // Their doorbell key (`IDFON-DOORBELL/2`): kept for `peer.doorbell`.
    doorbell::on_received(&mut state, &receiving_identity, &envelope.sender.peer_id, text);
    let result = state.save(&state.data_dir);
    drop(state);
    if let Err(error) = result {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(
        request,
        serde_json::json!({
            "message_id": operation.message_id,
            "operation_id": operation.operation_id,
            "status": "delivered",
        }),
    )
}

/// Turns a ticket `subject` presented into grants that last as long as the
/// ticket does. The caller has verified it (issuer, subject, conversation,
/// expiry, revocation). Returns whether any grant changed.
///
/// The holder decides when to present a ticket, so a grant must never give
/// more than the ticket did: it ends when the ticket expires or is revoked
/// (`access.ticket.revoke` drops it by `ticket_id`), and a `resource.read`
/// limited to a path makes no grant, because a grant has no path and would
/// let its holder sign tickets for any (`ticket_authorizes`). That ticket
/// still works where it is presented, on `/fs`.
///
/// A longer-lasting ticket extends the grant an earlier one made, and takes
/// its place once it has expired. A grant made here, or one `access.revoke`
/// ended, is left as it is.
fn grant_from_ticket(
    state: &mut Store,
    identity: &str,
    subject: &str,
    conversation: Option<&str>,
    ticket: &idfon_core::CapabilityTicket,
) -> bool {
    let expires_at = ticket.expires_at().map(|seconds| seconds.to_string());
    let mut changed = false;
    for capability in ticket.capabilities() {
        if ticket.path_scope().is_some() && capability.as_str() == CAPABILITY_RESOURCE_READ {
            continue;
        }
        let concerns = |grant: &idfon_protocol::CapabilityGrant| {
            grant.identity == identity && grant.subject == subject && grant.capability == *capability
        };
        if state
            .grants
            .iter()
            .any(|grant| concerns(grant) && (grant.ticket_id.is_none() || grant.revoked_at.is_some()))
        {
            continue;
        }
        let Some(mut held) = state.grants.iter_mut().find(|grant| concerns(grant)) else {
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: capability.clone(),
                identity: identity.into(),
                subject: subject.into(),
                conversation: conversation.map(str::to_owned),
                active_at: "0".into(),
                expires_at: expires_at.clone(),
                revision: 1,
                revoked_at: None,
                ticket_id: Some(ticket.ticket_id().to_owned()),
            });
            changed = true;
            continue;
        };
        let held_until = held
            .expires_at
            .as_deref()
            .map(|value| idfon_core::expiry_epoch(value).unwrap_or(0));
        let lasts_longer = match (ticket.expires_at(), held_until) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(new), Some(old)) => new > old,
        };
        // One grant per capability, whatever conversations a holder names:
        // while it counts, only a ticket for the same one extends it.
        if !in_force(&held) || (lasts_longer && held.conversation.as_deref() == conversation) {
            held.conversation = conversation.map(str::to_owned);
            held.expires_at = expires_at.clone();
            held.ticket_id = Some(ticket.ticket_id().to_owned());
            held.revision += 1;
            changed = true;
        }
    }
    changed
}

/// Bytes allowed in each of a received message's ids: `message_id`,
/// `idempotency_key`, `conversation`, the sender's ids, and the unsigned
/// `trace` and `telemetry`. They go as they are into operations, the
/// duplicate table, every event and the log, and a frame allows a megabyte.
/// Ours are far shorter (`msg_N`, a UUID key plus a member id for a room
/// send); the longest in use is a key built from a blob ticket.
const MAX_MESSAGE_FIELD_BYTES: usize = 512;

/// The first field of `envelope` past [`MAX_MESSAGE_FIELD_BYTES`], for
/// contacts and strangers alike.
fn oversized_field(envelope: &idfon_protocol::MessageEnvelope) -> Option<&'static str> {
    [
        ("message_id", Some(envelope.message_id.as_str())),
        ("idempotency_key", Some(envelope.idempotency_key.as_str())),
        ("conversation", envelope.conversation.as_deref()),
        ("sender.peer_id", Some(envelope.sender.peer_id.as_str())),
        ("sender.endpoint_id", Some(envelope.sender.endpoint_id.as_str())),
        ("trace", envelope.trace.as_deref()),
        ("telemetry", envelope.telemetry.as_deref()),
        ("swap", envelope.swap.as_deref()),
        ("device_set", envelope.device_set.as_deref()),
    ]
    .into_iter()
    .find(|(_, value)| value.is_some_and(|value| value.len() > MAX_MESSAGE_FIELD_BYTES))
    .map(|(field, _)| field)
}

/// Param the transport receiver adds to `message.receive`: the sender's dial
/// address as the connection saw it (JSON text). Kept with a contact request.
const REMOTE_ADDR_PARAM: &str = "remote_endpoint_addr";

/// Param the transport receiver adds to `message.receive`: the endpoint id
/// the connection authenticated. A direct message is taken only from an
/// endpoint its signer's device set names (`devices::vouches`); room gossip
/// carries no such param (`gossip_receive_request` strips it).
const REMOTE_ID_PARAM: &str = "remote_endpoint_id";

/// The endpoint the connection a message came over authenticated, when it
/// came straight from its sender.
fn transport_remote_id(params: &serde_json::Value) -> Option<String> {
    params
        .get(REMOTE_ID_PARAM)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The transport's address for the connection a message came over: only the
/// string form the transport writes, never `request_text`'s `_bytes`
/// fallback, which room gossip could carry.
fn transport_remote_addr(params: &serde_json::Value) -> Option<String> {
    params
        .get(REMOTE_ADDR_PARAM)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}
/// Contact-request bounds (docs/protocol.md "Contact requests"): pending
/// senders per identity (the oldest is dropped), messages held per sender,
/// and bytes per held text.
const MAX_REQUEST_SENDERS: usize = 64;
const MAX_REQUEST_MESSAGES: usize = 20;
const MAX_REQUEST_TEXT_BYTES: usize = 8 * 1024;
/// A stranger's whole message, as JSON: the text plus everything around it
/// (ids, the introduction with its free-text name and note, a ticket, the
/// unsigned context). Nothing a stranger sends is held past this.
const MAX_REQUEST_ENVELOPE_BYTES: usize = 16 * 1024;
/// The dial address kept with a request (JSON text); a longer one is not kept.
const MAX_REQUEST_ADDR_BYTES: usize = 4 * 1024;

/// What the apps and the CLI write after the text of a first message: the
/// sender's name, who it mentions, its link's preview. They only describe the
/// text (docs/chat-envelopes.md), so it is held with them.
const REQUEST_TRAILERS: [&str; 3] = ["IDFON-FROM/1", "IDFON-MENTION/1", "IDFON-LINK/1"];

/// Text with an `IDFON-*/N` envelope (a file, call, receipt, card…) in it.
/// The apps start one wherever a line ends in a header, so a check of the
/// first line alone let "hi", then a card, wait as a request and open as the
/// card later. Never held as a contact request. [`REQUEST_TRAILERS`] below the
/// first line are not counted, but don't excuse what follows them.
fn has_envelope(text: &str) -> bool {
    text.lines().enumerate().any(|(index, line)| {
        let trailer = index > 0 && REQUEST_TRAILERS.contains(&line.trim_end());
        !trailer && ends_in_envelope_header(line)
    })
}

fn ends_in_envelope_header(line: &str) -> bool {
    let line = line.trim_end();
    line.rfind("IDFON-")
        .and_then(|start| line[start..].strip_prefix("IDFON-"))
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(name, version)| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
                && !version.is_empty()
                && version.chars().all(|c| c.is_ascii_digit())
        })
}

/// The refusal an unknown sender got before contact requests, unchanged so a
/// blocked sender can't tell they are blocked.
fn refuse_unknown_sender(
    request: &Request,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
    reason: &str,
) -> Response {
    tracing::warn!(target: "idfon.daemon", identity = %identity, message_id = %envelope.message_id, sender = %envelope.sender.peer_id, sender_endpoint = %envelope.sender.endpoint_id, trace = ?envelope.trace, reason, "message receive rejected: unknown peer");
    error_response(
        request.id.clone(),
        &request.method,
        ErrorCode::Unauthorized,
        "sender is not a persisted peer".into(),
        false,
    )
}

fn contact_request_id(identity: &str, peer_id: &str, message_id: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [identity, peer_id, message_id] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    format!("req_{}", hex::encode(&hasher.finalize()[..8]))
}

fn push_event(state: &mut Store, identity: &str, event_id: String, event_type: &str, data: serde_json::Value) {
    let cursor = format!("cur_{:020}", next_event_number(&state.events));
    state.events.push(idfon_protocol::Event {
        event_id,
        cursor,
        r#type: event_type.into(),
        timestamp: now(),
        identity: identity.into(),
        data,
    });
    if state.events.len() > EVENT_RETENTION {
        let excess = state.events.len() - EVENT_RETENTION;
        state.events.remove_range(..excess);
    }
}

/// A verified message from a sender who isn't a peer of `identity`, carrying
/// a swap token (swaps.rs, which states the attacker and the authorization):
/// when the token is one `identity` minted, unused and unexpired, and the
/// connection's authenticated remote is the endpoint the message claims,
/// the signer becomes a contact, the token is used up and its invite link
/// deleted. True when they were added; the caller then receives the message
/// as a contact's.
fn admit_by_swap(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
) -> bool {
    let Some(token) = envelope.swap.as_deref() else {
        return false;
    };
    let sender = &envelope.sender.peer_id;
    let mut state = store.lock().expect("store mutex poisoned");
    // Added since the caller looked (their messages come on parallel
    // streams, each with the token): receive this one as a contact's.
    if is_known_sender(
        &state,
        identity,
        envelope,
        transport_remote_id(&request.params).as_deref(),
    ) {
        return true;
    }
    // Set by the transport only when the QUIC remote is the claimed
    // endpoint, and dropped from room gossip; the id check is a second
    // guard against a relayed copy.
    let Some(remote_addr) = transport_remote_addr(&request.params).filter(|addr| {
        addr.len() <= MAX_REQUEST_ADDR_BYTES
            && serde_json::from_str::<EndpointAddr>(addr)
                .is_ok_and(|parsed| parsed.id.to_string() == envelope.sender.endpoint_id)
    }) else {
        tracing::info!(target: "idfon.daemon", identity = %identity, sender = %sender, "swap token ignored: not over the sender's own connection");
        return false;
    };
    if state
        .blocked_senders
        .iter()
        .any(|blocked| blocked.identity == identity && &blocked.peer_id == sender)
    {
        return false;
    }
    let Some(used) = swaps::take(&mut state, identity, token, introductions::epoch_now()) else {
        tracing::info!(target: "idfon.daemon", identity = %identity, sender = %sender, "swap token not valid here: held as a request");
        return false;
    };
    let name = swaps::contact_name(&state, identity, envelope);
    // What they wrote before they had our card waits in Requests: it is a
    // contact's now.
    let held = state
        .contact_requests
        .iter()
        .position(|held| held.identity == identity && &held.peer_id == sender)
        .map(|index| state.contact_requests.remove(index));
    let peer = admit_contact(
        &mut state,
        identity,
        Admitted {
            peer_id: sender,
            endpoint_id: &envelope.sender.endpoint_id,
            endpoint_addr: Some(remote_addr),
            endpoint_addr_at: Some(now_secs()),
            device_set: envelope.device_set.clone(),
            name,
            introduced_by: held
                .as_ref()
                .and_then(|held| held.introduction.as_ref())
                .map(idfon_protocol::IntroducedBy::from),
            conversation: None,
        },
    );
    if let Some(held) = &held {
        deliver_held(&mut state, held, None);
    }
    push_event(
        &mut state,
        identity,
        format!("evt_swap_{}", envelope.message_id),
        "contact.swapped",
        serde_json::json!({"peer": peer, "via": used.via}),
    );
    state.save_or_warn();
    drop(state);
    tracing::info!(target: "idfon.daemon", identity = %identity, peer = %peer.id, via = %used.via, "contact added by swap token");
    links::delete_used_invites_later(Arc::clone(store));
    true
}

/// A contact brought back a token `identity` minted: it is used up (and an
/// invite's link deleted) without adding anyone.
fn use_up_swap(store: &Arc<Mutex<Store>>, identity: &str, envelope: &idfon_protocol::MessageEnvelope) {
    let Some(token) = envelope.swap.as_deref() else {
        return;
    };
    let mut state = store.lock().expect("store mutex poisoned");
    if swaps::take(&mut state, identity, token, introductions::epoch_now()).is_none() {
        return;
    }
    state.save_or_warn();
    drop(state);
    tracing::info!(target: "idfon.daemon", identity = %identity, sender = %envelope.sender.peer_id, "swap token used up by a contact");
    links::delete_used_invites_later(Arc::clone(store));
}

/// Whether `envelope`'s sender is a peer of `identity`.
///
/// Split identities (#56): a peer record may be keyed on either the
/// sender's identity key (`sender.peer_id` — what everything downstream is
/// attributed to) or its iroh endpoint id (`sender.endpoint_id`), because
/// pairing by endpoint ref records the latter while messages always sign
/// with the former. Attribution and grants stay keyed on the
/// signature-verified signer, so accepting either key only widens "is a
/// known record" — never whose conversation a message lands in.
///
/// An exact signer match is sufficient on its own: the signature is the
/// authentication. The endpoint-keyed match needs `sender_endpoint`: the
/// sender's endpoint as the message proves it (the connection's, or a claim
/// the signer's device set backs), never the bare claim in the payload.
fn is_known_sender(
    state: &Store,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
    sender_endpoint: Option<&str>,
) -> bool {
    state.peers.iter().any(|peer| {
        peer.identity == identity
            && (peer.id == envelope.sender.peer_id
                || sender_endpoint.is_some_and(|endpoint| peer.id == endpoint && peer.knows_endpoint(endpoint)))
    })
}

/// A verified message from a sender who isn't a peer: hold plain text as a
/// contact request and acknowledge it, so the sender's outbox marks it
/// delivered. Envelopes (files and the like), blocked senders and messages
/// past the bounds are refused.
fn hold_contact_request(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
) -> Response {
    let idfon_protocol::MessageContent::Text { text } = &envelope.content;
    let sender = &envelope.sender.peer_id;
    let mut state = store.lock().expect("store mutex poisoned");
    if state
        .blocked_senders
        .iter()
        .any(|blocked| blocked.identity == identity && &blocked.peer_id == sender)
    {
        return refuse_unknown_sender(request, identity, envelope, "blocked");
    }
    if has_envelope(text) {
        return refuse_unknown_sender(request, identity, envelope, "not text");
    }
    let refuse = |message: &str| {
        tracing::warn!(target: "idfon.daemon", identity = %identity, message_id = %envelope.message_id, sender = %sender, reason = message, "contact request refused");
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            message.into(),
            false,
        )
    };
    if text.len() > MAX_REQUEST_TEXT_BYTES
        || serde_json::to_vec(envelope).map_or(true, |json| json.len() > MAX_REQUEST_ENVELOPE_BYTES)
    {
        return refuse("message is too long for a contact request");
    }
    // Who introduced them, when the message carries a token valid for this
    // identity and this sender; anything else is dropped silently. It never
    // accepts anything (docs/protocol.md "Introductions").
    let introduction = envelope
        .introduction
        .as_deref()
        .and_then(|token| introductions::request_introduction(&state, identity, sender, token));
    let position = state
        .contact_requests
        .iter()
        .position(|held| held.identity == identity && &held.peer_id == sender);
    if let Some(index) = position {
        let held = &state.contact_requests[index];
        if let Some(existing) = held.messages.iter().find(|message| {
            message.idempotency_key == envelope.idempotency_key && message.conversation == envelope.conversation
        }) {
            if &existing.text != text {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::IdempotencyKeyConflict,
                    "idempotency key was reused with different content".into(),
                    false,
                );
            }
            if let Err(error) = state.save_unsaved() {
                return not_saved(request, &error);
            }
            return success(
                request,
                serde_json::json!({"message_id": existing.message_id, "status": "duplicate"}),
            );
        }
        if held.messages.len() >= MAX_REQUEST_MESSAGES {
            return refuse("contact request is full");
        }
    }
    let received_at = now();
    let request_id = match position {
        Some(index) => state.contact_requests[index].request_id.clone(),
        None => {
            while state
                .contact_requests
                .iter()
                .filter(|held| held.identity == identity)
                .count()
                >= MAX_REQUEST_SENDERS
            {
                let oldest = state
                    .contact_requests
                    .iter()
                    .position(|held| held.identity == identity)
                    .expect("counted above");
                let dropped = state.contact_requests.remove(oldest);
                tracing::info!(target: "idfon.daemon", identity = %identity, request_id = %dropped.request_id, "contact request dropped: too many pending");
            }
            let request_id = contact_request_id(identity, sender, &envelope.message_id);
            state.contact_requests.push(idfon_protocol::ContactRequest {
                request_id: request_id.clone(),
                identity: identity.into(),
                peer_id: sender.clone(),
                endpoint_id: envelope.sender.endpoint_id.clone(),
                endpoint_addr: None,
                received_at: received_at.clone(),
                messages: Vec::new(),
                introduction: None,
                device_set: None,
            });
            request_id
        }
    };
    let held = state
        .contact_requests
        .iter_mut()
        .find(|held| held.request_id == request_id)
        .expect("held above");
    // The latest claim and address win: they are what a reply should dial.
    if !envelope.sender.endpoint_id.is_empty() {
        held.endpoint_id = envelope.sender.endpoint_id.clone();
    }
    // The newest of their sets (each verified on receipt).
    if let Some(set) = envelope
        .device_set
        .as_deref()
        .and_then(|token| idfon_core::devices::DeviceSet::decode(sender, token).ok())
    {
        let held_version = held
            .device_set
            .as_deref()
            .and_then(|token| idfon_core::devices::DeviceSet::decode(sender, token).ok())
            .map(|held| held.version());
        if held_version.is_none_or(|version| set.version() > version) {
            held.device_set = Some(set.encode());
        }
    }
    // Only an address for the signed endpoint claim: room gossip hands raw
    // JSON to `message.receive`, so a relayer could add this param.
    if let Some(address) = transport_remote_addr(&request.params).filter(|address| {
        address.len() <= MAX_REQUEST_ADDR_BYTES
            && serde_json::from_str::<EndpointAddr>(address)
                .is_ok_and(|parsed| parsed.id.to_string() == envelope.sender.endpoint_id)
    }) {
        held.endpoint_addr = Some(address);
    }
    held.messages.push(idfon_protocol::HeldMessage {
        message_id: envelope.message_id.clone(),
        text: text.clone(),
        conversation: envelope.conversation.clone(),
        idempotency_key: envelope.idempotency_key.clone(),
        received_at,
    });
    // The first valid introduction is kept.
    if held.introduction.is_none() {
        held.introduction = introduction;
    }
    let endpoint_id = held.endpoint_id.clone();
    let mut data = serde_json::json!({
        "request_id": request_id,
        "peer_id": sender,
        "endpoint_id": endpoint_id,
        "conversation": envelope.conversation,
        "text": text,
        "idempotency_key": envelope.idempotency_key,
    });
    if let Some(introduction) = &held.introduction {
        data["introduction"] = serde_json::to_value(introduction).expect("introduction serializes");
    }
    push_event(
        &mut state,
        identity,
        format!("evt_req_{}", envelope.message_id),
        "contact.request",
        data,
    );
    tracing::info!(target: "idfon.daemon", identity = %identity, message_id = %envelope.message_id, sender = %sender, request_id = %request_id, "message held as contact request");
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(
        request,
        serde_json::json!({
            "message_id": envelope.message_id,
            "status": "held",
            "request_id": request_id,
        }),
    )
}

/// `request.list` — pending contact requests, newest first.
fn request_list(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let identity = request_text(&request.params, "identity");
    let state = store.lock().expect("store mutex poisoned");
    let requests: Vec<_> = state
        .contact_requests
        .iter()
        .rev()
        .filter(|held| identity.as_deref().is_none_or(|value| held.identity == value))
        .cloned()
        .map(|mut held| {
            introductions::refresh_request(&state, &mut held);
            held
        })
        .collect();
    success(request, serde_json::json!({"requests": requests}))
}

/// A short, unused contact name for an accepted sender: a prefix of its id.
fn short_peer_name(state: &Store, identity: &str, peer_id: &str) -> String {
    let taken = |name: &str| {
        state
            .peers
            .iter()
            .any(|peer| peer.identity == identity && peer.name == name)
    };
    let chars: Vec<char> = peer_id.chars().collect();
    (8..chars.len())
        .step_by(4)
        .map(|length| chars[..length].iter().collect::<String>())
        .find(|name| !taken(name))
        .unwrap_or_else(|| peer_id.to_owned())
}

/// Who [`admit_contact`] makes a contact, and how.
struct Admitted<'a> {
    peer_id: &'a str,
    endpoint_id: &'a str,
    /// The connection's view of their address (JSON text), if any.
    endpoint_addr: Option<String>,
    /// When the connection showed it (Unix seconds).
    endpoint_addr_at: Option<u64>,
    /// Their signed device set (a `d1.` token), if their messages brought
    /// one: a new record dials what it names.
    device_set: Option<String>,
    /// Used only for a new record; the caller made sure it's free.
    name: String,
    introduced_by: Option<idfon_protocol::IntroducedBy>,
    /// Chat granted in this conversation only (`None`: 1:1).
    conversation: Option<String>,
}

/// Makes `who` a contact of `identity` (keeping a record that exists) with
/// chat both ways, and unblocks them: what accepting a request does, and
/// what a used swap token does. The caller saves.
fn admit_contact(state: &mut Store, identity: &str, who: Admitted<'_>) -> idfon_protocol::Peer {
    let existing = state
        .peers
        .iter()
        .find(|peer| peer.identity == identity && peer.id == who.peer_id)
        .cloned();
    let peer = match existing {
        Some(peer) => peer,
        None => {
            // No address from the connection (the message came over a room's
            // gossip): an id-only address, which iroh resolves by discovery.
            let endpoint_addr = who.endpoint_addr.clone().or_else(|| {
                who.endpoint_id
                    .parse::<iroh::EndpointId>()
                    .ok()
                    .and_then(|id| serde_json::to_string(&EndpointAddr::new(id)).ok())
            });
            let mut peer = idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: who.endpoint_addr.as_ref().and(who.endpoint_addr_at),
                id: who.peer_id.into(),
                identity: identity.into(),
                name: who.name,
                endpoint_id: (!who.endpoint_id.is_empty()).then(|| who.endpoint_id.into()),
                endpoint_addr,
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: who.introduced_by,
                share: None,
            };
            // Their endpoints come from their signed set; with none, only
            // their account key (a single-key node) is one.
            match who
                .device_set
                .as_deref()
                .and_then(|token| idfon_core::devices::DeviceSet::decode(who.peer_id, token).ok())
            {
                Some(set) => devices::apply(
                    &mut peer,
                    &set,
                    (!who.endpoint_id.is_empty()).then_some((who.endpoint_id, who.endpoint_addr.as_deref())),
                ),
                None if who.endpoint_id != who.peer_id => {
                    peer.endpoint_id = None;
                    peer.endpoint_addr = None;
                }
                None => {}
            }
            ensure_account_alias(&mut peer);
            state.peers.push(peer);
            state.leave_out_identity_keys();
            let peer = state.peers.last().expect("just added").clone();
            record_state_event(state, identity, "peer.created", serde_json::json!({"peer": peer}));
            peer
        }
    };
    state
        .blocked_senders
        .retain(|blocked| !(blocked.identity == identity && blocked.peer_id == peer.id));
    for capability in [
        idfon_protocol::Capability::MessageSend,
        idfon_protocol::Capability::MessageReceive,
    ] {
        if state.grants.iter().any(|grant| {
            grant.identity == identity
                && grant.subject == peer.id
                && grant.capability == capability
                && grant.conversation == who.conversation
                && grant.revoked_at.is_none()
                // One that ends is no contact's: accepted beside a ticket's
                // grant that had run out, they stayed refused.
                && grant.expires_at.is_none()
        }) {
            continue;
        }
        let revision = state
            .grants
            .iter()
            .filter(|grant| grant.identity == identity && grant.subject == peer.id && grant.capability == capability)
            .map(|grant| grant.revision)
            .max()
            .unwrap_or(0)
            + 1;
        let grant = idfon_protocol::CapabilityGrant {
            capability,
            identity: identity.into(),
            subject: peer.id.clone(),
            conversation: who.conversation.clone(),
            active_at: "0".into(),
            expires_at: None,
            revision,
            revoked_at: None,
            ticket_id: None,
        };
        state.grants.push(grant.clone());
        record_state_event(state, identity, "grant.created", serde_json::json!({"grant": grant}));
    }
    peer
}

/// `request.accept` — make the sender a peer, grant `message.send` and
/// `message.receive` (scoped to `conversation` when given), then deliver the
/// held messages the grant covers as ordinary `message.received` events.
/// A held request's messages as received from a contact now (its sender was
/// just admitted). Held messages outside `conversation`, when one is given,
/// stay undelivered: the sender is admitted to that conversation only.
fn deliver_held(state: &mut Store, held: &idfon_protocol::ContactRequest, conversation: Option<&str>) {
    let identity = &held.identity;
    for message in held
        .messages
        .iter()
        .filter(|message| conversation.is_none() || message.conversation.as_deref() == conversation)
    {
        if state.received.iter().any(|known| {
            &known.identity == identity
                && known.peer_id == held.peer_id
                && known.idempotency_key == message.idempotency_key
                && known.conversation == message.conversation
        }) {
            continue;
        }
        // Into the receive path's duplicate index; the signature was
        // verified when the message was held.
        state.received.push(ReceivedKey::new(
            identity,
            &held.peer_id,
            &message.idempotency_key,
            message.conversation.as_deref(),
            &message.message_id,
            &message.text,
        ));
        state.trim_history();
        push_event(
            state,
            identity,
            format!("evt_{}", message.message_id),
            "message.received",
            serde_json::json!({
                "message_id": message.message_id,
                "peer_id": held.peer_id,
                "conversation": message.conversation,
                "idempotency_key": message.idempotency_key,
                "text": message.text,
            }),
        );
    }
}

fn request_accept(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let invalid = |message: &str| {
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message.into(),
            false,
        )
    };
    let Some(request_id) = request_text(&request.params, "request_id") else {
        return invalid("request_id is required");
    };
    let name = request_text(&request.params, "name").filter(|value| !value.trim().is_empty());
    let conversation = request_text(&request.params, "conversation").filter(|value| !value.is_empty());
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = state
        .contact_requests
        .iter()
        .position(|held| held.request_id == request_id)
    else {
        return invalid("contact request not found");
    };
    let held = state.contact_requests[index].clone();
    let identity = held.identity.clone();
    let existing = state
        .peers
        .iter()
        .any(|peer| peer.identity == identity && peer.id == held.peer_id);
    // Added some other way since: that record stays as it is.
    let name = if existing {
        String::new()
    } else {
        match name {
            Some(name) => {
                if state
                    .peers
                    .iter()
                    .any(|peer| peer.identity == identity && peer.name == name)
                {
                    return invalid("peer name already exists");
                }
                name
            }
            None => short_peer_name(&state, &identity, &held.peer_id),
        }
    };
    let peer = admit_contact(
        &mut state,
        &identity,
        Admitted {
            peer_id: &held.peer_id,
            endpoint_id: &held.endpoint_id,
            endpoint_addr: held.endpoint_addr.clone(),
            // Seen on the connection of their latest message.
            endpoint_addr_at: held
                .messages
                .last()
                .and_then(|message| message.received_at.parse().ok()),
            device_set: held.device_set.clone(),
            name,
            // Accepting a request that carried an introduction keeps it on
            // the new contact.
            introduced_by: held.introduction.as_ref().map(idfon_protocol::IntroducedBy::from),
            conversation: conversation.clone(),
        },
    );
    deliver_held(&mut state, &held, conversation.as_deref());
    state.contact_requests.remove(index);
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        // Still there to accept again, which repeats nothing done so far.
        state.contact_requests.insert(index, held);
        return not_saved(request, &error);
    }
    tracing::info!(target: "idfon.daemon", identity = %identity, request_id = %request_id, peer = %peer.id, conversation = ?conversation, "contact request accepted");
    success(request, serde_json::json!({"peer": peer}))
}

/// `request.decline` — drop a contact request; `block` also refuses the
/// sender's future messages (until `request.unblock` or they become a peer).
fn request_decline(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(request_id) = request_text(&request.params, "request_id") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "request_id is required".into(),
            false,
        );
    };
    let block = request
        .params
        .get("block")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = state
        .contact_requests
        .iter()
        .position(|held| held.request_id == request_id)
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "contact request not found".into(),
            false,
        );
    };
    let held = state.contact_requests.remove(index);
    if block
        && !state
            .blocked_senders
            .iter()
            .any(|blocked| blocked.identity == held.identity && blocked.peer_id == held.peer_id)
    {
        state.blocked_senders.push(BlockedSender {
            identity: held.identity.clone(),
            peer_id: held.peer_id.clone(),
            blocked_at: now(),
        });
    }
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        // Still there to decline again.
        state.contact_requests.insert(index, held);
        return not_saved(request, &error);
    }
    tracing::info!(target: "idfon.daemon", identity = %held.identity, request_id = %request_id, block, "contact request declined");
    success(
        request,
        serde_json::json!({"request_id": request_id, "peer_id": held.peer_id, "blocked": block}),
    )
}

/// `request.unblock` — let a blocked sender make contact requests again.
fn request_unblock(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(peer_id) = request_text(&request.params, "peer_id") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer_id is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    let before = state.blocked_senders.len();
    state
        .blocked_senders
        .retain(|blocked| !(blocked.identity == identity && blocked.peer_id == peer_id));
    let unblocked = state.blocked_senders.len() != before;
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"peer_id": peer_id, "unblocked": unblocked}))
}

fn operation_wait(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let id = request.params.get("operation_id").and_then(serde_json::Value::as_str);
    let Some(id) = id else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation_id is required".into(),
            false,
        );
    };
    let state = store.lock().expect("store mutex poisoned");
    let identity = request_text(&request.params, "identity");
    match operation_index(&state.operations, id, identity.as_deref()).map(|index| &state.operations[index]) {
        Some(operation) => success(request, serde_json::json!({"operation": operation})),
        None => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation not found".into(),
            false,
        ),
    }
}

/// Whether an `operation.wait` answer is final: an error, or an operation in a
/// terminal status (a durable send resting at `queued` is not).
fn operation_settled(response: &Response) -> bool {
    let ResponseBody::Success { result, .. } = &response.body else {
        return true;
    };
    matches!(
        result["operation"]["status"].as_str(),
        Some("delivered" | "failed" | "expired" | "cancelled")
    )
}

fn capability(value: &str) -> Option<idfon_protocol::Capability> {
    (!value.is_empty()).then(|| idfon_protocol::Capability::new(value))
}

/// `mcp.configure` — persist the local command the inbound `idfon/mcp/1`
/// relay splices to. An empty/absent command disables it; `IDFON_MCP_COMMAND`
/// still overrides per process. The relay is registered at startup, so no
/// transport work is needed here: the next inbound connection reads the new
/// value.
fn mcp_configure(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let command = request
        .params
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut state = store.lock().expect("store mutex poisoned");
    state.mcp_command = command;
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    let effective = state.configured_mcp_command();
    success(request, serde_json::json!({"command": effective}))
}

/// One grant predicate shared by `access.check` and the MCP relay: an active,
/// unexpired, unrevoked grant of `capability` from `identity` to `subject`.
fn has_grant(state: &Store, identity: &str, subject: &str, capability: &idfon_protocol::Capability) -> bool {
    has_grant_for_conversation(state, identity, subject, capability, None)
}

/// Whether any contact of `identity` that `endpoint` belongs to holds
/// `capability`. More than one may name an endpoint (each contact's signed set
/// says which are its), and only one of them may hold the grant.
fn endpoint_holds_grant(
    state: &Store,
    identity: &str,
    endpoint: &str,
    capability: &idfon_protocol::Capability,
) -> bool {
    state.peers.iter().any(|peer| {
        peer.identity == identity && peer.knows_endpoint(endpoint) && has_grant(state, identity, &peer.id, capability)
    })
}

/// Whether `access.revoke` took `capability` from `subject` and nothing gave
/// it back.
fn revoked_here(state: &Store, identity: &str, subject: &str, capability: &idfon_protocol::Capability) -> bool {
    let theirs = |grant: &&idfon_protocol::CapabilityGrant| {
        grant.identity == identity && grant.subject == subject && &grant.capability == capability
    };
    state
        .grants
        .iter()
        .filter(theirs)
        .any(|grant| grant.revoked_at.is_some())
        && !state.grants.iter().filter(theirs).any(in_force)
}

fn has_grant_for_conversation(
    state: &Store,
    identity: &str,
    subject: &str,
    capability: &idfon_protocol::Capability,
    conversation: Option<&str>,
) -> bool {
    state.grants.iter().any(|grant| {
        grant.identity == identity
            && grant.subject == subject
            && &grant.capability == capability
            && grant
                .conversation
                .as_deref()
                .is_none_or(|scope| Some(scope) == conversation)
            && in_force(grant)
    })
}

/// An id no other ticket has: revoking one goes by it, and two issued in one
/// second shared a clock-made one.
fn new_ticket_id() -> String {
    getrandom::u64().map_or_else(|_| format!("ticket-{}", now()), |id| format!("ticket-{id:016x}"))
}

fn capability_ticket_issue(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let identity = request_identity(request);
    let subject = request_text(&request.params, "subject");
    let capabilities = request
        .params
        .get("capabilities")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter_map(capability)
                .collect()
        })
        .unwrap_or_else(|| vec![idfon_protocol::Capability::MessageReceive]);
    let ticket_id = request_text(&request.params, "ticket_id").unwrap_or_else(new_ticket_id);
    let expires_at = request_text(&request.params, "expires_at");
    let state = store.lock().expect("store mutex poisoned");
    // Minted under the named identity's own key, or refused: never another
    // identity's (an anonymous contact must not see the named key).
    let key = state
        .find_identity(&identity)
        .ok_or_else(|| "unknown identity".to_owned())
        .and_then(|identity| state.identity_key(&identity.id).map_err(|error| error.to_string()));
    let key = match key {
        Ok(key) => key,
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("identity not found: {message}"),
                false,
            )
        }
    };
    let conversation = request_text(&request.params, "conversation");
    let path_scope = request_text(&request.params, "path_scope");
    let Ok(ticket) = idfon_core::TicketSpec {
        subject,
        conversation,
        capabilities,
        expires_at,
        ticket_id,
        voice: None,
        path_scope,
    }
    .issue(&key) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "invalid subject or expiry".into(),
            false,
        );
    };
    success(request, serde_json::json!({"ticket": ticket}))
}

fn capability_ticket_revoke(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(ticket_id) = request_text(&request.params, "ticket_id") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ticket_id is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    let issuer = state
        .find_identity(&identity)
        .and_then(|item| item.public_key.clone())
        .unwrap_or_default();
    if issuer.is_empty() {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "identity not found".into(),
            false,
        );
    }
    if !state.revoked_tickets.contains(&ticket_id) {
        state.revoked_tickets.push(ticket_id.clone());
    }
    // What presenting it granted goes too (`grant_from_ticket`). Dropped, not
    // marked revoked: that would also refuse a ticket issued to them later.
    state
        .grants
        .retain(|grant| grant.identity != identity || grant.ticket_id.as_deref() != Some(ticket_id.as_str()));
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(
        request,
        serde_json::json!({"ticket_id": ticket_id, "issuer": issuer, "revoked": true}),
    )
}

fn access_grant(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    // The subject's identity (`route_identity`), else `default`.
    let identity = request_identity(request);
    let identity = identity.as_str();
    let Some(subject) = request.params.get("subject").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "subject is required".into(),
            false,
        );
    };
    let Some(value) = request
        .params
        .get("capability")
        .and_then(serde_json::Value::as_str)
        .and_then(capability)
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "unknown capability".into(),
            false,
        );
    };
    let times = stored_expiry(&request.params)
        .and_then(|expires_at| Ok((expires_at, stored_time(&request.params, "active_at")?)));
    let (expires_at, active_at) = match times {
        Ok((expires_at, active_at)) => (expires_at, active_at.unwrap_or_else(|| "0".into())),
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                message,
                false,
            )
        }
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let revision = state
        .grants
        .iter()
        .filter(|grant| grant.identity == identity && grant.subject == subject && grant.capability == value)
        .map(|grant| grant.revision)
        .max()
        .unwrap_or(0)
        + 1;
    let grant = idfon_protocol::CapabilityGrant {
        capability: value,
        identity: identity.into(),
        subject: subject.into(),
        conversation: request
            .params
            .get("conversation")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        active_at,
        expires_at,
        revision,
        revoked_at: None,
        ticket_id: None,
    };
    state.grants.push(grant.clone());
    record_state_event(
        &mut state,
        identity,
        "grant.created",
        serde_json::json!({"grant": grant}),
    );
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"grant": grant}))
}

fn access_revoke(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    // The subject's identity (`route_identity`), else `default`.
    let identity = request_identity(request);
    let identity = identity.as_str();
    let Some(subject) = request.params.get("subject").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "subject is required".into(),
            false,
        );
    };
    let Some(value) = request
        .params
        .get("capability")
        .and_then(serde_json::Value::as_str)
        .and_then(capability)
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "unknown capability".into(),
            false,
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let mut changed = false;
    let mut revoked_before = false;
    for mut grant in state.grants.iter_mut() {
        if grant.identity == identity && grant.subject == subject && grant.capability == value {
            if grant.revoked_at.is_none() {
                grant.revoked_at = Some(now());
                changed = true;
            } else {
                revoked_before = true;
            }
        }
    }
    // Asked again: done, not an error.
    if !changed && revoked_before {
        return success(request, serde_json::json!({"revoked": true}));
    }
    if !changed {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "grant not found".into(),
            false,
        );
    }
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"revoked": true}))
}

fn access_check(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    // The subject's identity (`route_identity`), else `default`.
    let identity = request_identity(request);
    let identity = identity.as_str();
    let Some(subject) = request.params.get("subject").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "subject is required".into(),
            false,
        );
    };
    let Some(value) = request
        .params
        .get("capability")
        .and_then(serde_json::Value::as_str)
        .and_then(capability)
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "unknown capability".into(),
            false,
        );
    };
    let state = store.lock().expect("store mutex poisoned");
    let allowed = has_grant(&state, identity, subject, &value);
    success(
        request,
        serde_json::json!({"allowed": allowed, "identity": identity, "subject": subject, "capability": value}),
    )
}

fn media_capability(kind: &idfon_protocol::MediaKind) -> idfon_protocol::Capability {
    match kind {
        idfon_protocol::MediaKind::File => idfon_protocol::Capability::RecordingFetch,
        idfon_protocol::MediaKind::Recording => idfon_protocol::Capability::RecordingFetch,
        idfon_protocol::MediaKind::LiveAudio => idfon_protocol::Capability::LiveAudioSubscribe,
        idfon_protocol::MediaKind::LiveVideo => idfon_protocol::Capability::LiveAudioSubscribe,
    }
}

fn media_session_start(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    // The peer's identity (`route_identity`), else `default`.
    let identity_ref = request_identity(request);
    let Some(peer) = request_text(&request.params, "peer") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer is required".into(),
            false,
        );
    };
    let Some(kind) = request
        .params
        .get("kind")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "valid media kind is required".into(),
            false,
        );
    };
    let capability = media_capability(&kind);
    tracing::info!(
        target: "idfon.daemon",
        identity = %identity_ref,
        peer = %peer,
        kind = ?kind,
        capability = ?capability,
        "media session start requested"
    );
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(identity) = state.find_identity(&identity_ref).map(|candidate| candidate.id.clone()) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "identity not found".into(),
            false,
        );
    };
    // ponytail: recording/file sessions still ride on a MessageSend grant;
    // live audio now requires an explicit LiveAudioSubscribe grant created at
    // pairing time — the callee's Answer button remains the consent gate.
    let granted = |cap: &idfon_protocol::Capability| {
        state.grants.iter().any(|grant| {
            grant.identity == identity && grant.subject == peer && grant.capability == *cap && in_force(grant)
        })
    };
    let allowed = if capability == idfon_protocol::Capability::LiveAudioSubscribe {
        granted(&capability)
    } else {
        granted(&capability) || granted(&idfon_protocol::Capability::MessageSend)
    };
    if !allowed {
        tracing::warn!(target: "idfon.daemon", identity = %identity, peer = %peer, capability = ?capability, "media session start rejected: capability denied");
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::CapabilityDenied,
            "media capability denied".into(),
            false,
        );
    }
    // Past the newest id: older rows are dropped (`keep_sessions`), so the
    // count would name one again.
    let number = state
        .sessions
        .iter()
        .filter_map(|session| session.session_id.strip_prefix("session_")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    let session = idfon_protocol::MediaSession {
        session_id: format!("session_{number}"),
        identity: identity.clone(),
        peer: peer.clone(),
        conversation: request
            .params
            .get("conversation")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        kind,
        capability,
        active: true,
        created_at: now(),
    };
    state.run.media.start(
        session.session_id.clone(),
        session.identity.clone(),
        session.peer.clone(),
        session.kind.clone(),
        session.capability.clone(),
    );
    tracing::info!(
        target: "idfon.daemon",
        session_id = %session.session_id,
        identity = %session.identity,
        peer = %session.peer,
        "media session authorized"
    );
    state.sessions.push(session.clone());
    keep_sessions(&mut state);
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    tracing::info!(
        target: "idfon.daemon",
        session_id = %session.session_id,
        "media session started"
    );
    success(request, serde_json::json!({"session": session}))
}

/// The most media session rows a store keeps. The apps start one per call
/// and never stop it, so each stayed `active` for good and every save
/// wrote them all again.
const MAX_SESSIONS: usize = 32;

/// Drops the oldest session rows past [`MAX_SESSIONS`], stopped ones first.
fn keep_sessions(state: &mut Store) {
    while state.sessions.len() > MAX_SESSIONS {
        let oldest = state.sessions.iter().position(|session| !session.active).unwrap_or(0);
        let dropped = state.sessions.remove(oldest);
        state.run.media.remove(&dropped.session_id);
    }
}

fn media_session_stop(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(id) = request.params.get("session_id").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "session_id is required".into(),
            false,
        );
    };
    let identity = request_text(&request.params, "identity");
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(session) = state
        .sessions
        .iter_mut()
        .find(|session| session.session_id == id && identity.as_deref().is_none_or(|value| session.identity == value))
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "session not found".into(),
            false,
        );
    };
    tracing::info!(
        target: "idfon.daemon",
        identity = %session.identity,
        session_id = %session.session_id,
        peer = %session.peer,
        "media session stopping"
    );
    session.active = false;
    let session_identity = session.identity.clone();
    let _ = state.run.media.stop(id);
    tracing::info!(
        target: "idfon.daemon",
        identity = %session_identity,
        session_id = %id,
        "media session stopped"
    );
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"session_id": id, "active": false}))
}

fn media_resource_put(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let Some(id) = request
        .params
        .get("resource_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "resource_id is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let resource_path = {
        let state = store.lock().expect("store mutex poisoned");
        match staging_file(&state.data_dir, &identity, id) {
            Some(path) => path,
            None => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "invalid resource_id".into(),
                    false,
                )
            }
        }
    };
    // Chunked mode: `append: true` appends to the stored resource; `finish:
    // true` publishes the stored resource as a blob and returns its ticket.
    // Together they move payloads larger than one IPC frame.
    if request
        .params
        .get("finish")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return media_resource_finish(request, &resource_path, &identity, id, store, transport);
    }
    let Some(data) = decode_resource_bytes(request) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "bytes are required".into(),
            false,
        );
    };
    if let Some(response) = reject_oversize(request, data.len()) {
        return response;
    }
    if request
        .params
        .get("append")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return media_resource_append(request, &resource_path, &identity, id, &data);
    }
    // Not under the store lock: publishing waits seconds for a relay when
    // there is no network, and everything else waited with it.
    let data_dir = store.lock().expect("store mutex poisoned").data_dir.clone();
    prune_staging(&data_dir.join("staging"));
    let Some(path) = staging_file(&data_dir, &identity, id) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "invalid resource_id".into(),
            false,
        );
    };
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            );
        }
    }
    if let Err(error) = std::fs::write(&path, &data) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    // `more`: the first chunk of several. Only the whole file is a blob.
    if request
        .params
        .get("more")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return success(
            request,
            serde_json::json!({"identity": identity, "resource_id": id, "size_bytes": data.len()}),
        );
    }
    // Served on the identity's own endpoint (relay-admitted), not a blob one.
    let identity_transport = transport.and_then(|transport| transport.current_transport(&identity));
    let blob_ticket = match blob::run_put(data_dir.join("blobs"), data.clone(), identity_transport) {
        Ok((ticket, _)) => ticket.to_string(),
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            )
        }
    };
    success(
        request,
        serde_json::json!({"identity": identity, "resource_id": id, "size_bytes": data.len(), "content_hash": blake3::hash(&data).to_hex().to_string(), "blob_ticket": blob_ticket}),
    )
}

fn media_resource_append(
    request: &Request,
    path: &std::path::Path,
    identity: &str,
    id: &str,
    bytes: &[u8],
) -> Response {
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            );
        }
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(mut file) => {
            if let Err(error) = std::io::Write::write_all(&mut file, bytes) {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::Internal,
                    error.to_string(),
                    true,
                );
            }
            let size_bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            success(
                request,
                serde_json::json!({"identity": identity, "resource_id": id, "size_bytes": size_bytes}),
            )
        }
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        ),
    }
}

fn media_resource_finish(
    request: &Request,
    path: &std::path::Path,
    identity: &str,
    id: &str,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "resource not found".into(),
                false,
            );
        }
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            );
        }
    };
    let data_dir = store.lock().expect("store mutex poisoned").data_dir.clone();
    // Served on the identity's own endpoint (relay-admitted), not a blob one.
    let identity_transport = transport.and_then(|transport| transport.current_transport(identity));
    let blob_ticket = match blob::run_put(data_dir.join("blobs"), bytes.clone(), identity_transport) {
        Ok((ticket, _)) => ticket.to_string(),
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                true,
            );
        }
    };
    // The staging copy is transient; the ticket is the artifact now.
    let _ = std::fs::remove_file(path);
    success(
        request,
        serde_json::json!({"identity": identity, "resource_id": id, "size_bytes": bytes.len(), "content_hash": blake3::hash(&bytes).to_hex().to_string(), "blob_ticket": blob_ticket}),
    )
}

/// Decodes the `bytes` JSON array into a `Vec<u8>`, rejecting non-byte values.
/// A chunk's bytes: `bytes_b64` (standard base64, a third of the size of
/// the JSON array) or `bytes` (an array of numbers).
fn decode_resource_bytes(request: &Request) -> Option<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if let Some(encoded) = request.params.get("bytes_b64").and_then(serde_json::Value::as_str) {
        return STANDARD.decode(encoded).ok();
    }
    let array = request.params.get("bytes").and_then(serde_json::Value::as_array)?;
    let mut data = Vec::with_capacity(array.len());
    for byte in array {
        data.push(byte.as_u64().and_then(|value| u8::try_from(value).ok())?);
    }
    Some(data)
}

fn reject_oversize(request: &Request, size: usize) -> Option<Response> {
    if size > MAX_RESOURCE_BYTES {
        return Some(error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::FrameTooLarge,
            "resource is too large".into(),
            false,
        ));
    }
    None
}

fn media_resource_fetch(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let Some(id) = request.params.get("resource_id").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "resource_id is required".into(),
            false,
        );
    };
    // Only the path is wanted, and the guard must not outlive it: `run_fetch`
    // blocks for the whole transfer (up to its network timeouts), so holding
    // the daemon's store lock across it would stall every other IPC request.
    let data_dir = {
        let state = store.lock().expect("store mutex poisoned");
        state.data_dir.clone()
    };
    let path = if let Some(ticket) = request.params.get("blob_ticket").and_then(serde_json::Value::as_str) {
        // Dial from the requesting identity's endpoint (relay-admitted).
        let identity = request_identity(request);
        let endpoint = transport
            .and_then(|transport| transport.current_transport(&identity))
            .map(|transport| transport.endpoint().clone());
        // `max_bytes`: an automatic download allows little more than the
        // envelope's size; a larger blob stops the transfer, not retried.
        let max_bytes = request.params.get("max_bytes").and_then(serde_json::Value::as_u64);
        match blob::run_fetch(ticket.into(), data_dir.join("blobs-fetched"), endpoint, max_bytes) {
            Ok(path) => path,
            Err(error) if error.is::<blob::BlobTooLarge>() => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    error.to_string(),
                    false,
                )
            }
            Err(error) if error.is::<blob::FetchCancelled>() => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::Cancelled,
                    error.to_string(),
                    false,
                )
            }
            Err(error) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::PeerOffline,
                    error.to_string(),
                    true,
                )
            }
        }
    } else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "blob_ticket is required".into(),
            false,
        );
    };
    // Chunked reads: `offset`/`length` slice the payload so responses stay
    // under the IPC frame limit. `run_fetch` caches the transfer as a
    // content-verified `{hash}.blob` under blobs-fetched, so the first chunk
    // downloads and later chunks are local reads of just their range.
    // ponytail: slice-after-full-download; range requests on the blob
    // protocol would avoid the double transfer for big blobs.
    let offset = request
        .params
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let length = request.params.get("length").and_then(serde_json::Value::as_u64);
    let base64 = request_text(&request.params, "encoding").as_deref() == Some("base64");
    match read_range(&path, offset, length) {
        Ok(Some((slice, total_size))) => {
            let mut result = serde_json::json!({"resource_id": id, "total_size": total_size});
            if base64 {
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                result["bytes_b64"] = STANDARD.encode(&slice).into();
            } else {
                result["bytes"] = slice.into();
            }
            success(request, result)
        }
        Ok(None) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "offset is beyond the resource size".into(),
            false,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "resource not found".into(),
            false,
        ),
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        ),
    }
}

/// `length` bytes of `path` from `offset` (to the end when `length` is
/// absent), and the file's size; `None` when `offset` is past the end.
fn read_range(path: &Path, offset: u64, length: Option<u64>) -> io::Result<Option<(Vec<u8>, u64)>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let total_size = file.metadata()?.len();
    if offset > total_size {
        return Ok(None);
    }
    let end = length.map_or(total_size, |len| offset.saturating_add(len).min(total_size));
    file.seek(SeekFrom::Start(offset))?;
    let mut slice = Vec::with_capacity((end - offset) as usize);
    file.take(end - offset).read_to_end(&mut slice)?;
    Ok(Some((slice, total_size)))
}

/// `blob.progress { blob_ticket }`: where a fetch of that blob stands, for a
/// client showing progress while `blob.get`'s first chunk downloads it.
/// `{ state: "fetching", received }`, `{ state: "cached", total_size }` or
/// `{ state: "idle" }`.
fn media_resource_progress(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(ticket) = request_text(&request.params, "blob_ticket") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "blob_ticket is required".into(),
            false,
        );
    };
    let data_dir = store.lock().expect("store mutex poisoned").data_dir.clone();
    match blob::fetch_progress(&ticket, &data_dir.join("blobs-fetched")) {
        Ok(blob::FetchProgress::Fetching(received)) => {
            success(request, serde_json::json!({"state": "fetching", "received": received}))
        }
        Ok(blob::FetchProgress::Cached(total_size)) => success(
            request,
            serde_json::json!({"state": "cached", "total_size": total_size}),
        ),
        Ok(blob::FetchProgress::Idle) => success(request, serde_json::json!({"state": "idle"})),
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            error.to_string(),
            false,
        ),
    }
}

/// `blob.cancel { blob_ticket }`: stops the fetch of that blob under way
/// (its `blob.get` answers `cancelled`). What came down is kept, so the next
/// `blob.get` downloads only the rest. `{ cancelled }`: false when none was
/// running. Local IPC only, like `blob.get`.
fn media_resource_cancel(request: &Request) -> Response {
    let Some(ticket) = request_text(&request.params, "blob_ticket") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "blob_ticket is required".into(),
            false,
        );
    };
    match blob::cancel_fetch(&ticket) {
        Ok(cancelled) => success(request, serde_json::json!({"cancelled": cancelled})),
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            error.to_string(),
            false,
        ),
    }
}

/// The blobs named in the text of sends that may still go out: their
/// receiver hasn't had the message yet, let alone the file.
fn blobs_in_unsent(state: &Store) -> HashSet<iroh_blobs::Hash> {
    use idfon_protocol::OperationStatus::{Cancelled, Delivered, Expired, Failed};
    state
        .operations
        .iter()
        .filter(|operation| !matches!(operation.status, Delivered | Failed | Expired | Cancelled))
        .filter_map(|operation| operation.outbound.as_ref())
        .flat_map(|envelope| {
            let idfon_protocol::MessageContent::Text { text } = &envelope.content;
            text.split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|word| word.starts_with("blob"))
                .filter_map(|word| word.parse::<iroh_blobs::ticket::BlobTicket>().ok())
                .map(|ticket| ticket.hash())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `blob.forget { blob_tickets, sent? }`: the person deleted these files'
/// messages, so the copies `blob.get` made go; with `sent` (a message
/// unsent for everyone) the ones `blob.put` made too, and nobody can fetch
/// them any more. A blob an unsent message names, or one being fetched right
/// now, is kept; whether another message still shows it is the caller's to
/// know, and it must not ask then. `{ forgotten, kept }`. Local IPC only,
/// like `blob.get`: a remote must never delete what is here.
fn media_resource_forget(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let invalid = |message: String| {
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message,
            false,
        )
    };
    let Some(tickets) = request
        .params
        .get("blob_tickets")
        .and_then(serde_json::Value::as_array)
        .and_then(|tickets| {
            tickets
                .iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()
        })
    else {
        return invalid("blob_tickets is required".into());
    };
    let mut parsed = Vec::with_capacity(tickets.len());
    for ticket in tickets {
        match ticket.parse::<iroh_blobs::ticket::BlobTicket>() {
            Ok(ticket) => parsed.push(ticket),
            Err(error) => return invalid(format!("invalid blob ticket: {error}")),
        }
    }
    let sent = request
        .params
        .get("sent")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let asked = parsed.len();
    let data_dir = {
        let state = store.lock().expect("store mutex poisoned");
        let unsent = blobs_in_unsent(&state);
        parsed.retain(|ticket| !unsent.contains(&ticket.hash()));
        state.data_dir.clone()
    };
    let served = sent.then(|| data_dir.join("blobs"));
    match blob::run_forget(parsed, data_dir.join("blobs-fetched"), served) {
        Ok(forgotten) => success(
            request,
            serde_json::json!({"forgotten": forgotten, "kept": asked - forgotten}),
        ),
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        ),
    }
}

fn media_sessions(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let state = store.lock().expect("store mutex poisoned");
    let identity = request_text(&request.params, "identity");
    let sessions: Vec<_> = state
        .sessions
        .iter()
        .filter(|session| identity.as_deref().is_none_or(|value| session.identity == value))
        .collect();
    success(request, serde_json::json!({"sessions": sessions}))
}

fn policy_set(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let required = ["id", "subject", "mode", "delivery"];
    if required
        .iter()
        .any(|field| request.params.get(*field).and_then(serde_json::Value::as_str).is_none())
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "id, subject, mode, and delivery are required".into(),
            false,
        );
    }
    let start = request
        .params
        .get("schedule_start")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as u8);
    let end = request
        .params
        .get("schedule_end")
        .and_then(serde_json::Value::as_u64)
        .map(|value| value as u8);
    if start.is_some_and(|value| value > 23)
        || end.is_some_and(|value| value > 24)
        || start.is_some() != end.is_some()
        || start.zip(end).is_some_and(|(start, end)| start >= end)
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "schedule must be a valid start/end hour window".into(),
            false,
        );
    }
    let expires_at = match stored_expiry(&request.params) {
        Ok(expires_at) => expires_at,
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                message,
                false,
            )
        }
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let id = request.params["id"].as_str().unwrap();
    let revision = state
        .policies
        .iter()
        .filter(|policy| policy.id == id)
        .map(|policy| policy.revision)
        .max()
        .unwrap_or(0)
        + 1;
    let policy = idfon_protocol::LocalPolicy {
        id: id.into(),
        identity: request_identity(request),
        subject: request.params["subject"].as_str().unwrap().into(),
        mode: request.params["mode"].as_str().unwrap().into(),
        delivery: request.params["delivery"].as_str().unwrap().into(),
        notify: request
            .params
            .get("notify")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        auto_accept: request
            .params
            .get("auto_accept")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        interrupt: request
            .params
            .get("interrupt")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        record: request
            .params
            .get("record")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        expires_at,
        schedule_start: start,
        schedule_end: end,
        revision,
    };
    state.policies.retain(|existing| existing.id != policy.id);
    state.policies.push(policy.clone());
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"policy": policy}))
}

fn policy_dry_run(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let peer = request
        .params
        .get("peer")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let mode = request
        .params
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("text");
    let state = store.lock().expect("store mutex poisoned");
    let policy = state
        .policies
        .iter()
        .find(|policy| policy.subject == peer && policy.mode == mode);
    let hour = request
        .params
        .get("hour")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u8;
    let decision = policy
        .filter(|policy| !expired(policy.expires_at.as_deref()))
        .filter(|policy| {
            policy
                .schedule_start
                .zip(policy.schedule_end)
                .is_none_or(|(start, end)| hour >= start && hour < end)
        })
        .map(|policy| {
            if policy.auto_accept {
                "accept"
            } else if policy.notify {
                "notify"
            } else {
                "queue"
            }
        })
        .unwrap_or("reject");
    success(
        request,
        serde_json::json!({"decision": decision, "peer": peer, "mode": mode}),
    )
}

/// D20 management: rename an identity's display name. The id — and with it
/// every endpoint key, peer record, and paired ticket — never changes.
fn identity_rename(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(name) = request
        .params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "name is required".into(),
            false,
        );
    };
    let identity_ref = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = state.identity_index(&identity_ref) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "unknown identity".into(),
            false,
        );
    };
    if state.identities[index].anonymous {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "the anonymous identity's name comes from its key and can't change".into(),
            false,
        );
    }
    if state
        .identities
        .iter()
        .enumerate()
        .any(|(other, identity)| other != index && (identity.name == name || identity.id == name))
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "identity already exists".into(),
            false,
        );
    }
    state.identities[index].name = name.to_owned();
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(
        request,
        serde_json::json!({"identity": state.identities[index].id, "name": name}),
    )
}

/// The sender's ring score from `peer.add`/`peer.update`: `Ok(None)` when
/// absent (leave it alone), `Ok(Some(None))` for `"auto"` (clear: the shell's
/// default for the contact's kind), `Ok(Some(Some(score)))` otherwise.
/// `ring_score` is an integer `0..=100`. The legacy `call_mode` param is still
/// accepted (`bar`/`call_kit`/`auto`) and mapped to a score.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn requested_ring_score(request: &Request) -> Result<Option<Option<u8>>, Response> {
    let invalid = |message: &str| {
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message.into(),
            false,
        )
    };
    let param = |key: &str| request.params.get(key).filter(|value| !value.is_null());
    if let Some(value) = param("ring_score") {
        if value.as_str() == Some("auto") {
            return Ok(Some(None));
        }
        return match value.as_u64() {
            Some(score) if score <= u64::from(idfon_protocol::ring::MAX) => Ok(Some(Some(score as u8))),
            _ => Err(invalid("ring_score must be an integer 0..=100 or \"auto\"")),
        };
    }
    let Some(value) = param("call_mode") else {
        return Ok(None);
    };
    if value.as_str() == Some("auto") {
        return Ok(Some(None));
    }
    serde_json::from_value::<idfon_protocol::IncomingCallMode>(value.clone())
        .map(|mode| Some(Some(mode.ring_score())))
        .map_err(|_| invalid("call_mode must be \"auto\", \"bar\" or \"call_kit\""))
}

/// Parses an M3 contact ticket passed as a JSON object or a JSON string.
fn parse_contact_ticket(value: &serde_json::Value) -> Result<idfon_protocol::McpContactTicket, String> {
    match value {
        serde_json::Value::String(text) => serde_json::from_str(text).map_err(|error| error.to_string()),
        other => serde_json::from_value(other.clone()).map_err(|error| error.to_string()),
    }
}

/// Refuses a card that mixes up its owner and you. Someone else's card naming
/// this device: paired as one of your identities it replaced the record of your
/// own linked devices. And a card with your account id on a device your account
/// didn't sign for, which would become one of yours.
fn refuse_a_card_that_borrows_yours(
    state: &Store,
    peer: &idfon_protocol::Peer,
    offered: Option<&str>,
) -> Result<(), String> {
    let mut endpoints = peer
        .endpoint_id
        .iter()
        .chain(peer.devices.iter().map(|device| &device.endpoint_id));
    let this_device = |endpoint: &String| {
        state.identities.iter().any(|identity| {
            identity.endpoint_id.as_ref() == Some(endpoint)
                || devices::own_endpoint_signed(
                    identity.public_key.as_deref().unwrap_or_default(),
                    identity.device_set.as_deref(),
                    None,
                    endpoint,
                )
        })
    };
    let Some(own) = state
        .identities
        .iter()
        .find(|identity| identity.public_key.as_deref() == Some(peer.id.as_str()))
    else {
        return if endpoints.any(this_device) {
            Err("this card points at your own device, not at its owner's; ask them for a new one".into())
        } else {
            Ok(())
        };
    };
    if endpoints.all(|endpoint| {
        this_device(endpoint) || devices::own_endpoint_signed(&peer.id, own.device_set.as_deref(), offered, endpoint)
    }) {
        Ok(())
    } else {
        Err("this card says it is yours, but your account never signed for its device".into())
    }
}

fn peer_add(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    // An M3 contact ticket carries the dial address, endpoint id, and an
    // optional cached `server/discover`; it fills any omitted fields.
    let device_ticket = request
        .params
        .get("contact_ticket")
        .filter(|value| !value.is_null())
        .and_then(|value| match value {
            serde_json::Value::String(text) => serde_json::from_str::<idfon_protocol::ContactTicket>(text).ok(),
            other => serde_json::from_value::<idfon_protocol::ContactTicket>(other.clone()).ok(),
        });
    let contact = match request.params.get("mcp_ticket").filter(|value| !value.is_null()) {
        Some(value) => match parse_contact_ticket(value) {
            Ok(contact) => Some(contact),
            Err(message) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    format!("invalid mcp ticket: {message}"),
                    false,
                )
            }
        },
        None => None,
    };
    let id = match request
        .params
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    {
        Some(id) => id,
        None => match (&device_ticket, &contact) {
            (Some(ticket), _) => ticket.account_id.clone(),
            (_, Some(contact)) => contact.peer.account_id.clone(),
            (_, None) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    "id is required".into(),
                    false,
                )
            }
        },
    };
    let name = request
        .params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| contact.as_ref().and_then(|contact| contact.peer.name.clone()))
        // A ContactTicket's `label` is the name the sharer chose (vCard import
        // folds FN into it), so cards name themselves.
        .or_else(|| device_ticket.as_ref().and_then(|ticket| ticket.label.clone()))
        .unwrap_or_else(|| id.clone());
    let given = |param: &str| request.params.get(param).is_some_and(|value| !value.is_null());
    let ring_score = match requested_ring_score(request) {
        Ok(score) => score.flatten(),
        Err(response) => return response,
    };
    // An introduction token from the add link (object or JSON text). One that
    // does not parse, or is not valid for this add, is ignored: the contact
    // is still added (docs/protocol.md "Introductions").
    let intro = request
        .params
        .get("intro")
        .filter(|value| !value.is_null())
        .and_then(|value| idfon_protocol::Introduction::from_value(value).ok());
    let mut state = store.lock().expect("store mutex poisoned");
    // The identity the contact is bound to: `identity` when given (the card
    // you handed them in return); else the one they are already bound to,
    // so re-adding a card keeps the binding; else `default`.
    let identity = match request_text(&request.params, "identity") {
        Some(identity) => identity_id_of(&state, &identity),
        None => one_identity(
            state
                .peers
                .iter()
                .filter(|peer| peer.id == id)
                .map(|peer| &peer.identity),
        )
        .unwrap_or_else(|| DEFAULT_IDENTITY.into()),
    };
    if !state.identities.iter().any(|item| item.id == identity) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "unknown identity".into(),
            false,
        );
    }
    if state
        .peers
        .iter()
        .any(|peer| peer.identity == identity && peer.id != id && peer.name == name)
    {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer name already exists".into(),
            false,
        );
    }
    let mut peer = idfon_protocol::Peer {
        device_set: None,
        doorbell_key: None,
        doorbell_key_issued_at: None,
        endpoint_addr_at: None,
        id,
        identity,
        name,
        endpoint_id: request
            .params
            .get("endpoint_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| device_ticket.as_ref().map(|ticket| ticket.endpoint_id.clone()))
            .or_else(|| contact.as_ref().map(|contact| contact.peer.endpoint_id.clone())),
        endpoint_addr: request
            .params
            .get("endpoint_addr")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| device_ticket.as_ref().map(|ticket| ticket.endpoint_addr.clone()))
            .or_else(|| contact.as_ref().map(|contact| contact.transport.clone())),
        devices: request
            .params
            .get("devices")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| serde_json::from_value(value.clone()).ok())
                    .collect()
            })
            .unwrap_or_default(),
        aliases: request
            .params
            .get("aliases")
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        ring_score,
        call_mode: None,
        pinned: false,
        instant_call: false,
        tags: request_tags(&request.params, "tags"),
        visibility: None,
        introduced_by: None,
        share: None,
    };
    // The addresses given here are learned now: the newest we have.
    let now = now_secs();
    peer.endpoint_addr_at = peer.endpoint_addr.as_ref().map(|_| now);
    for device in &mut peer.devices {
        device.endpoint_addr_at = device.endpoint_addr.as_ref().map(|_| now);
    }
    // Re-adding keeps who introduced them; a card says their sharing
    // preference (absent = ok), otherwise the last known one stays.
    let existing = state
        .peers
        .iter()
        .find(|candidate| candidate.identity == peer.identity && candidate.id == peer.id)
        .cloned();
    peer.share = match &device_ticket {
        Some(ticket) => ticket
            .share
            .clone()
            .filter(|share| share == idfon_protocol::intro::SHARE_ASK),
        None => existing.as_ref().and_then(|existing| existing.share.clone()),
    };
    // And everything you set for them, unless this request sets it: adding
    // their new card is not starting over with them. A photo hidden from
    // them showed again, and they fell out of Favorites.
    if let Some(existing) = existing {
        peer.introduced_by = existing.introduced_by;
        peer.call_mode = existing.call_mode;
        peer.pinned = existing.pinned;
        peer.instant_call = existing.instant_call;
        peer.visibility = existing.visibility;
        peer.doorbell_key = existing.doorbell_key;
        peer.doorbell_key_issued_at = existing.doorbell_key_issued_at;
        if !given("ring_score") {
            peer.ring_score = existing.ring_score;
        }
        if !given("tags") {
            peer.tags = existing.tags;
        }
        if !given("aliases") {
            peer.aliases = existing.aliases;
        }
    }
    let me = introductions::own_peer_id(&state, &peer.identity).unwrap_or_default();
    if let Some(intro) = intro.filter(|intro| introductions::is_valid_for(intro, &peer.id, &me)) {
        peer.introduced_by = Some(idfon_protocol::IntroducedBy::from(&intro));
        introductions::set_pending(&mut state, &peer.identity.clone(), &peer.id.clone(), &intro);
    }
    // Contact metadata (§19 model deltas): Favorites pin (D7) and the
    // instant-call flag (§5.1), settable at add time like `call_mode`.
    if let Some(pinned) = request.params.get("pinned").and_then(serde_json::Value::as_bool) {
        peer.pinned = pinned;
    }
    if let Some(instant_call) = request.params.get("instant_call").and_then(serde_json::Value::as_bool) {
        peer.instant_call = instant_call;
    }
    ensure_account_alias(&mut peer);
    // A contact's endpoints come only from its signed device set (§5 of
    // docs/multi-device.md): a card naming an endpoint its account didn't
    // sign, Mallory's endpoint under Ana's account, is refused.
    let offered = request_text(&request.params, "device_set")
        .or_else(|| device_ticket.as_ref().and_then(|ticket| ticket.device_set.clone()));
    let own_account = is_own_account(&state, &peer.id);
    let settled = devices::settle_local(&state.peers, &mut peer, offered.as_deref(), own_account)
        .and_then(|()| refuse_a_card_that_borrows_yours(&state, &peer, offered.as_deref()));
    if let Err(message) = settled {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message,
            false,
        );
    }
    // Your own anonymous card under the named identity (or the other way
    // round) would pair the two below: refuse it.
    let own = state.identities.iter().find(|candidate| {
        (candidate.endpoint_id.is_some() && candidate.endpoint_id == peer.endpoint_id)
            || candidate.public_key.as_deref() == Some(peer.id.as_str())
    });
    if let Some(own) = own {
        let bound = state.identities.iter().find(|candidate| candidate.id == peer.identity);
        if own.id != peer.identity && (own.anonymous || bound.is_some_and(|bound| bound.anonymous)) {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "that is your own card; your two cards stay apart".into(),
                false,
            );
        }
    }
    // Your own card added on the device it is from links nothing new: the
    // devices linked before stay.
    if own_account && peer.devices.is_empty() {
        let this_device = own.is_some_and(|own| own.endpoint_id == peer.endpoint_id);
        let held = state
            .peers
            .iter()
            .find(|candidate| candidate.identity == peer.identity && candidate.id == peer.id);
        if let Some(held) = held.filter(|_| this_device) {
            peer.endpoint_id = held.endpoint_id.clone();
            peer.endpoint_addr = held.endpoint_addr.clone();
            peer.endpoint_addr_at = held.endpoint_addr_at;
            peer.devices = held.devices.clone();
        }
    }
    // Adding someone deliberately overrides an earlier block of their requests.
    state
        .blocked_senders
        .retain(|blocked| !(blocked.identity == peer.identity && blocked.peer_id == peer.id));
    state
        .peers
        .retain(|candidate| !(candidate.identity == peer.identity && candidate.id == peer.id));
    state.peers.push(peer);
    state.leave_out_identity_keys();
    let peer = state.peers.last().expect("just added").clone();
    if own_account {
        state.refresh_own_sets();
    }
    record_state_event(
        &mut state,
        &peer.identity,
        "peer.created",
        serde_json::json!({"peer": peer}),
    );
    if let Some(discover) = contact.and_then(|contact| contact.discover) {
        state
            .mcp_discovery
            .retain(|record| !(record.identity == peer.identity && record.peer_id == peer.id));
        state.mcp_discovery.push(idfon_protocol::McpDiscoveryRecord {
            peer_id: peer.id.clone(),
            identity: peer.identity.clone(),
            discover,
        });
    }
    // One of our own identities' cards: pair the two locally. An identity
    // not bound yet has no endpoint id and matches nothing.
    if let Some(remote) = state
        .identities
        .iter()
        .find(|candidate| candidate.endpoint_id.is_some() && candidate.endpoint_id == peer.endpoint_id)
        .cloned()
    {
        if let Some(source) = state
            .identities
            .iter()
            .find(|candidate| candidate.id == peer.identity && candidate.id != remote.id)
            .cloned()
        {
            let reciprocal = idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: source.public_key.clone().unwrap_or_default(),
                identity: remote.id.clone(),
                name: source.name.clone(),
                endpoint_id: source.endpoint_id.clone(),
                endpoint_addr: transport
                    .and_then(|transport| transport.endpoint_ticket_for(&source.id))
                    .and_then(|bytes| String::from_utf8(bytes).ok()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            };
            if !reciprocal.id.is_empty() {
                state
                    .peers
                    .retain(|candidate| !(candidate.identity == reciprocal.identity && candidate.id == reciprocal.id));
                state.peers.push(reciprocal);
            }
            for (grant_identity, subject, capability) in [
                (
                    peer.identity.clone(),
                    remote.public_key.clone().unwrap_or_default(),
                    idfon_protocol::Capability::MessageSend,
                ),
                (
                    remote.id.clone(),
                    source.public_key.clone().unwrap_or_default(),
                    idfon_protocol::Capability::MessageReceive,
                ),
                (
                    peer.identity.clone(),
                    remote.public_key.clone().unwrap_or_default(),
                    idfon_protocol::Capability::LiveAudioSubscribe,
                ),
                (
                    remote.id.clone(),
                    source.public_key.clone().unwrap_or_default(),
                    idfon_protocol::Capability::LiveAudioSubscribe,
                ),
            ] {
                if !state.grants.iter().any(|grant| {
                    grant.identity == grant_identity
                        && grant.subject == subject
                        && grant.capability == capability
                        && grant.revoked_at.is_none()
                }) {
                    state.grants.push(idfon_protocol::CapabilityGrant {
                        capability,
                        identity: grant_identity,
                        subject,
                        conversation: None,
                        active_at: "0".into(),
                        expires_at: None,
                        revision: 1,
                        revoked_at: None,
                        ticket_id: None,
                    });
                }
            }
        }
    }
    // A swap token from their invite or QR code (swaps.rs): ride our first
    // messages to them, so they add us too. A malformed one is ignored; the
    // contact is still added.
    let swap = request_text(&request.params, "swap").filter(|token| idfon_protocol::is_swap_token(token));
    if let Some(token) = &swap {
        swaps::set_pending(&mut state, &peer.identity, &peer.id, token, introductions::epoch_now());
    }
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    drop(state);
    // A contact bound to the anonymous identity reaches it on its own
    // endpoint, which starts now if it hasn't. The contact is stored either
    // way; a retry of the same add starts the endpoint again.
    if let Some(transport) = transport {
        if let Err(error) = ensure_identity_live(store, transport, &peer.identity) {
            tracing::warn!(target: "idfon.daemon", identity = %peer.identity, error = %error, "starting the contact's identity endpoint failed");
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                format!("contact added, but its identity's endpoint did not start: {error}"),
                true,
            );
        }
    }
    // `swap`: the caller writes first (the app's greeting), which carries
    // the token back.
    let mut result = serde_json::json!({"peer": peer});
    if swap.is_some() {
        result["swap"] = true.into();
    }
    success(request, result)
}

/// `tag.list` — every tag in use or with a rule: `{name, hide_presence,
/// hide_photo, count}` (count = contacts with it).
fn tag_list(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let state = store.lock().expect("store mutex poisoned");
    let mut names: Vec<String> = state.tag_rules.iter().map(|rule| rule.name.clone()).collect();
    for peer in &state.peers {
        for tag in &peer.tags {
            add_tag(&mut names, tag);
        }
    }
    let tags: Vec<serde_json::Value> = names
        .iter()
        .map(|name| {
            let rule = state.tag_rules.iter().find(|rule| rule.name.eq_ignore_ascii_case(name));
            let count = state
                .peers
                .iter()
                .filter(|peer| peer.tags.iter().any(|tag| tag.eq_ignore_ascii_case(name)))
                .count();
            serde_json::json!({
                "name": name,
                "hide_presence": rule.is_some_and(|rule| rule.hide_presence),
                "hide_photo": rule.is_some_and(|rule| rule.hide_photo),
                "count": count,
            })
        })
        .collect();
    success(request, serde_json::json!({"tags": tags}))
}

/// `tag.set { name, hide_presence?, hide_photo? }` — create a tag or change
/// what its contacts can't see.
fn tag_set(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(name) = request_text(&request.params, "name")
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "name is required".into(),
            false,
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let index = match state
        .tag_rules
        .iter()
        .position(|rule| rule.name.eq_ignore_ascii_case(&name))
    {
        Some(index) => index,
        None => {
            state.tag_rules.push(idfon_protocol::TagRule {
                name: name.clone(),
                hide_presence: false,
                hide_photo: false,
            });
            state.tag_rules.len() - 1
        }
    };
    if let Some(hide) = request.params.get("hide_presence").and_then(serde_json::Value::as_bool) {
        state.tag_rules[index].hide_presence = hide;
    }
    if let Some(hide) = request.params.get("hide_photo").and_then(serde_json::Value::as_bool) {
        state.tag_rules[index].hide_photo = hide;
    }
    let rule = state.tag_rules[index].clone();
    save_or_error(request, &mut state, serde_json::json!({"tag": rule}))
}

/// `tag.rename { name, to }` — on the rule and on every contact.
fn tag_rename(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let (Some(name), Some(to)) = (
        request_text(&request.params, "name"),
        request_text(&request.params, "to")
            .map(|to| to.trim().to_owned())
            .filter(|to| !to.is_empty()),
    ) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "name and to are required".into(),
            false,
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    if !name.eq_ignore_ascii_case(&to) && state.tag_rules.iter().any(|rule| rule.name.eq_ignore_ascii_case(&to)) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            format!("a tag named {to} exists"),
            false,
        );
    }
    for rule in &mut state.tag_rules {
        if rule.name.eq_ignore_ascii_case(&name) {
            rule.name = to.clone();
        }
    }
    for peer in &mut state.peers {
        for tag in &mut peer.tags {
            if tag.eq_ignore_ascii_case(&name) {
                *tag = to.clone();
            }
        }
    }
    save_or_error(request, &mut state, serde_json::json!({"renamed": true}))
}

/// `tag.delete { name }` — the rule, and the tag on every contact.
fn tag_delete(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(name) = request_text(&request.params, "name") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "name is required".into(),
            false,
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    state.tag_rules.retain(|rule| !rule.name.eq_ignore_ascii_case(&name));
    for peer in &mut state.peers {
        peer.tags.retain(|tag| !tag.eq_ignore_ascii_case(&name));
    }
    save_or_error(request, &mut state, serde_json::json!({"deleted": true}))
}

/// The defaults as the apps read them: every aspect resolved
/// (`Visibility::shows`).
fn visibility_view(visibility: &idfon_protocol::Visibility) -> serde_json::Value {
    serde_json::json!({
        "presence": visibility.shows("presence"),
        "photo": visibility.shows("photo"),
    })
}

/// `visibility.set { presence?, photo? }` — what contacts see of you unless
/// a tag or their own override says otherwise (D-4: "Online" has a toggle).
fn visibility_set(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let mut state = store.lock().expect("store mutex poisoned");
    if let Some(value) = request.params.get("presence").and_then(serde_json::Value::as_bool) {
        state.visibility.presence = Some(value);
    }
    if let Some(value) = request.params.get("photo").and_then(serde_json::Value::as_bool) {
        state.visibility.photo = Some(value);
    }
    let view = visibility_view(&state.visibility);
    save_or_error(request, &mut state, serde_json::json!({"visibility": view}))
}

/// `visibility.audience { aspect }` — the contacts who may see `aspect`
/// ("presence" | "photo") of you: who the apps send presence or the photo
/// to. Blocked contacts are the apps' to leave out.
fn visibility_audience(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let aspect = request_text(&request.params, "aspect").unwrap_or_default();
    if aspect != "presence" && aspect != "photo" {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "aspect must be presence or photo".into(),
            false,
        );
    }
    let state = store.lock().expect("store mutex poisoned");
    // `peer_sees` leaves out every contact of the anonymous identity: the
    // apps send your photo and presence to this list only.
    let peers: Vec<&str> = state
        .peers
        .iter()
        .filter(|peer| peer_sees(&state, peer, &aspect))
        .map(|peer| peer.id.as_str())
        .collect();
    success(request, serde_json::json!({"aspect": aspect, "peers": peers}))
}

/// Save the store and answer `result`, or answer the save error.
fn save_or_error(request: &Request, state: &mut Store, result: serde_json::Value) -> Response {
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, result)
}

fn peer_update(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(reference) = request.params.get("ref").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ref is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    // Edited on a copy: a refused edit leaves the record as it was.
    let Some(index) = contacts::position(&state.peers, Some(&identity), reference) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    };
    let mut edited = state.peers[index].clone();
    let peer = &mut edited;
    // The contact's sharing preference, from their `IDFON-SHARE/1`.
    if let Some(value) = request_text(&request.params, "share") {
        match idfon_protocol::intro::parse_share(&value) {
            Ok(share) => peer.share = share,
            Err(message) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::InvalidRequest,
                    message,
                    false,
                )
            }
        }
    }
    if let Some(name) = request.params.get("name").and_then(serde_json::Value::as_str) {
        if name.is_empty() {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "name cannot be empty".into(),
                false,
            );
        }
        peer.name = name.into();
    }
    if let Some(endpoint_id) = request.params.get("endpoint_id").and_then(serde_json::Value::as_str) {
        devices::move_primary(peer, endpoint_id);
    }
    if let Some(endpoint_addr) = request.params.get("endpoint_addr").and_then(serde_json::Value::as_str) {
        if serde_json::from_str::<serde_json::Value>(endpoint_addr).is_err() {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "endpoint_addr must be valid JSON".into(),
                false,
            );
        }
        peer.endpoint_addr = Some(endpoint_addr.into());
        peer.endpoint_addr_at = Some(now_secs());
    }
    if let Some(pinned) = request.params.get("pinned").and_then(serde_json::Value::as_bool) {
        peer.pinned = pinned;
    }
    if let Some(instant_call) = request.params.get("instant_call").and_then(serde_json::Value::as_bool) {
        peer.instant_call = instant_call;
    }
    // Tags (docs/identity.md): `tags` replaces the set; `add_tag` /
    // `remove_tag` change one.
    if request.params.get("tags").is_some_and(serde_json::Value::is_array) {
        peer.tags = request_tags(&request.params, "tags");
    }
    if let Some(tag) = request_text(&request.params, "add_tag") {
        add_tag(&mut peer.tags, &tag);
    }
    if let Some(tag) = request_text(&request.params, "remove_tag") {
        peer.tags.retain(|existing| !existing.eq_ignore_ascii_case(&tag));
    }
    // `visibility`: this contact's overrides ({presence?, photo?}; a null
    // field clears that override, a null object clears them all).
    match request.params.get("visibility") {
        Some(serde_json::Value::Null) => peer.visibility = None,
        Some(serde_json::Value::Object(fields)) => {
            let mut visibility = peer.visibility.clone().unwrap_or_default();
            for (aspect, value) in fields {
                let choice = value.as_bool();
                match aspect.as_str() {
                    "presence" => visibility.presence = choice,
                    "photo" => visibility.photo = choice,
                    _ => {}
                }
            }
            peer.visibility = (visibility != idfon_protocol::Visibility::default()).then_some(visibility);
        }
        _ => {}
    }
    if let Some(devices) = request.params.get("devices").and_then(serde_json::Value::as_array) {
        peer.devices = devices
            .iter()
            .filter_map(|value| serde_json::from_value(value.clone()).ok())
            .collect();
    }
    if let Some(aliases) = request.params.get("aliases").and_then(serde_json::Value::as_array) {
        peer.aliases = aliases
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    let ring_score = match requested_ring_score(request) {
        Ok(score) => score,
        Err(response) => return response,
    };
    if let Some(ring_score) = ring_score {
        peer.ring_score = ring_score;
    }
    // Endpoints only from the contact's signed device set (`device_set`
    // brings a newer one, as a card does). Checked when this edit names
    // endpoints: a rename never fails on an old record.
    let own_account = is_own_account(&state, &peer.id);
    let offered = request_text(&request.params, "device_set");
    let names_endpoints = ["endpoint_id", "devices", "device_set"]
        .iter()
        .any(|param| request.params.get(*param).is_some_and(|value| !value.is_null()));
    let settled = if names_endpoints {
        devices::settle_local(&state.peers, peer, offered.as_deref(), own_account)
    } else if request
        .params
        .get("endpoint_addr")
        .is_some_and(|value| !value.is_null())
    {
        devices::check_addresses(peer)
    } else {
        Ok(())
    };
    if let Err(message) = settled {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message,
            false,
        );
    }
    ensure_account_alias(peer);
    state.peers[index] = edited;
    state.leave_out_identity_keys();
    let updated = state.peers[index].clone();
    if own_account {
        state.refresh_own_sets();
    }
    record_state_event(
        &mut state,
        &updated.identity,
        "peer.updated",
        serde_json::json!({"peer": updated}),
    );
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"peer": updated}))
}

fn peer_device_from_params(request: &Request) -> Result<idfon_protocol::PeerDevice, String> {
    let endpoint_id = request
        .params
        .get("endpoint_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "endpoint_id is required".to_string())?
        .to_owned();
    let endpoint_addr = request
        .params
        .get("endpoint_addr")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if let Some(address) = endpoint_addr.as_deref() {
        serde_json::from_str::<serde_json::Value>(address)
            .map_err(|_| "endpoint_addr must be valid JSON".to_string())?;
        if !devices::address_is_for(&endpoint_id, address) {
            return Err("endpoint_addr is another endpoint's address".into());
        }
    }
    let label = request
        .params
        .get("label")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let device_class = request
        .params
        .get("device_class")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let capabilities = request
        .params
        .get("capabilities")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(idfon_protocol::PeerDevice {
        endpoint_id,
        // Learned now, from whoever adds the device.
        endpoint_addr_at: endpoint_addr.as_ref().map(|_| now_secs()),
        endpoint_addr,
        label,
        device_class,
        capabilities,
    })
}

fn peer_device_add(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(reference) = request_text(&request.params, "ref") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ref is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let device = match peer_device_from_params(request) {
        Ok(device) => device,
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                message,
                false,
            )
        }
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = contacts::position(&state.peers, Some(&identity), &reference) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    };
    // A contact's endpoints come only from its signed device set.
    let own_account = is_own_account(&state, &state.peers[index].id);
    if !devices::endpoint_signed(&state.peers, &state.peers[index], &device.endpoint_id, own_account) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "endpoint is not one of the contact's signed devices".into(),
            false,
        );
    }
    let peer = &mut state.peers[index];
    if peer.knows_endpoint(&device.endpoint_id) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "endpoint already belongs to peer".into(),
            false,
        );
    }
    peer.devices.push(device);
    let updated = peer.clone();
    if is_own_account(&state, &updated.id) {
        state.refresh_own_sets();
    }
    record_state_event(
        &mut state,
        &updated.identity,
        "peer.device_added",
        serde_json::json!({"peer": updated}),
    );
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"peer": updated}))
}

fn peer_device_update(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(reference) = request_text(&request.params, "ref") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ref is required".into(),
            false,
        );
    };
    let Some(endpoint_id) = request_text(&request.params, "endpoint_id") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "endpoint_id is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let replacement = match peer_device_from_params(request) {
        Ok(device) => device,
        Err(message) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                message,
                false,
            )
        }
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = contacts::position(&state.peers, Some(&identity), &reference) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    };
    // A contact's endpoints come only from its signed device set.
    let own_account = is_own_account(&state, &state.peers[index].id);
    if !devices::endpoint_signed(&state.peers, &state.peers[index], &replacement.endpoint_id, own_account) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "endpoint is not one of the contact's signed devices".into(),
            false,
        );
    }
    let peer = &mut state.peers[index];
    let Some(device) = peer.devices.iter_mut().find(|device| device.endpoint_id == endpoint_id) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "device not found".into(),
            false,
        );
    };
    *device = replacement;
    let updated = peer.clone();
    if is_own_account(&state, &updated.id) {
        state.refresh_own_sets();
    }
    record_state_event(
        &mut state,
        &updated.identity,
        "peer.device_updated",
        serde_json::json!({"peer": updated}),
    );
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"peer": updated}))
}

fn peer_device_remove(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(reference) = request_text(&request.params, "ref") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ref is required".into(),
            false,
        );
    };
    let Some(endpoint_id) = request_text(&request.params, "endpoint_id") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "endpoint_id is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(index) = contacts::position(&state.peers, Some(&identity), &reference) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    };
    let peer = &mut state.peers[index];
    let before = peer.devices.len();
    peer.devices.retain(|device| device.endpoint_id != endpoint_id);
    if peer.devices.len() == before {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "device not found".into(),
            false,
        );
    }
    let updated = peer.clone();
    if is_own_account(&state, &updated.id) {
        state.refresh_own_sets();
    }
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"peer": updated}))
}

/// Ends everything `identity` granted `subject`, a contact it removed.
/// Dropped, not marked revoked: that would also refuse a ticket they
/// present after being added again (`grant_from_ticket`).
fn drop_grants(state: &mut Store, identity: &str, subject: &str) {
    state
        .grants
        .retain(|grant| grant.identity != identity || grant.subject != subject);
}

fn peer_remove(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(reference) = request.params.get("ref").and_then(serde_json::Value::as_str) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ref is required".into(),
            false,
        );
    };
    let identity = request_identity(request);
    let mut state = store.lock().expect("store mutex poisoned");
    // By id or name only: an endpoint more than one contact claims would
    // remove them all.
    let named: HashSet<usize> = contacts::matching(&state.peers, Some(&identity), reference)
        .filter(|(_, how, _)| *how != contacts::Named::Endpoint)
        .map(|(index, _, _)| index)
        .collect();
    let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.peers)
        .into_iter()
        .enumerate()
        .partition(|(index, _)| named.contains(index));
    let removed: Vec<_> = removed.into_iter().map(|(_, peer)| peer).collect();
    state.peers = kept.into_iter().map(|(_, peer)| peer).collect();
    if removed.is_empty() {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer not found".into(),
            false,
        );
    }
    for peer in removed {
        // A removed contact's grants, introduction or swap token are not
        // attached to a later re-add.
        drop_grants(&mut state, &identity, &peer.id);
        introductions::clear_pending(&mut state, &identity, &peer.id);
        swaps::clear_pending(&mut state, &identity, &peer.id);
        record_state_event(&mut state, &identity, "peer.removed", serde_json::json!({"peer": peer}));
    }
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(request, serde_json::json!({"removed": reference}))
}

fn operation_get(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let id = request.params.get("operation_id").and_then(serde_json::Value::as_str);
    let state = store.lock().expect("store mutex poisoned");
    match id
        .and_then(|id| operation_index(&state.operations, id, None))
        .map(|index| &state.operations[index])
    {
        Some(operation) => success(request, serde_json::json!({"operation": operation})),
        None => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation not found".into(),
            false,
        ),
    }
}

/// `operation.find { idempotency_key, to?, identity? }`: this daemon's own
/// send (a `message.send`, or one member's of a `room.send`, whose key is
/// `<key>:<member>`) under that key, as `operation.get` returns it, with its
/// id and status. For a client that kept a message's key but not its
/// operation id (the apps' failed bubbles from builds before 2026-12-20,
/// which the daemon may heal: `heal_failed_sends`). `to` (a peer id, name or
/// alias) and `identity` narrow it; a key that several peers' sends use
/// without `to` is ambiguous. The newest send under the key wins. A bare
/// message key (no `:`) stands for the whole message: its first send and
/// its retries (`<key>:<uuid>`, [`message_key`]), the newest winning. A
/// bubble an older build retried kept only its message key, its first send
/// was cancelled by the retry, and the retry is the send to follow. A key
/// with a `:` matches only itself. Local only, as `operation.get`.
fn operation_find(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(key) = request_text(&request.params, "idempotency_key").filter(|key| !key.is_empty()) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "idempotency_key is required".into(),
            false,
        );
    };
    let identity = request
        .params
        .get("identity")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let state = store.lock().expect("store mutex poisoned");
    let to = request_text(&request.params, "to").map(|to| {
        let mut targets: Vec<String> = contacts::matching(&state.peers, identity.as_deref(), &to)
            .map(|(_, _, peer)| peer.id.clone())
            .collect();
        targets.push(to);
        targets
    });
    let ours = |operation: &&idfon_protocol::Operation, exact: bool| {
        operation.outbound.is_some()
            && operation.idempotency_key.as_deref().is_some_and(|sent| {
                if exact {
                    sent == key
                } else {
                    message_key(sent) == key
                }
            })
            && identity
                .as_deref()
                .is_none_or(|identity| operation.identity == identity)
            && to
                .as_ref()
                .is_none_or(|targets| operation.target.as_ref().is_some_and(|target| targets.contains(target)))
    };
    let exact = key.contains(':');
    let found: Vec<&idfon_protocol::Operation> = state
        .operations
        .iter()
        .filter(|operation| ours(operation, exact))
        .collect();
    let peers: HashSet<(&str, Option<&str>)> = found
        .iter()
        .map(|operation| (operation.identity.as_str(), operation.target.as_deref()))
        .collect();
    if peers.len() > 1 {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::AmbiguousPeer,
            "sends to several peers use this key; give `to`".into(),
            false,
        );
    }
    match found.last() {
        Some(operation) => success(
            request,
            serde_json::json!({
                "operation_id": operation.operation_id,
                "status": operation.status,
                "operation": operation,
            }),
        ),
        None => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "operation not found".into(),
            false,
        ),
    }
}

fn wait_event(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    events_page(request, store, Some(1))
}

fn compact_identities(store: &Arc<Mutex<Store>>) -> Vec<u8> {
    let state = store.lock().expect("store mutex poisoned");
    let mut payload = Vec::new();
    payload.extend_from_slice(&(state.identities.len() as u16).to_be_bytes());
    for identity in &state.identities {
        let name = identity.name.as_bytes();
        if name.len() > u16::MAX as usize {
            return Vec::new();
        }
        let id = identity.id.as_bytes();
        payload.extend_from_slice(&(name.len() as u16).to_be_bytes());
        payload.extend_from_slice(name);
        payload.push(if identity.active { 1 } else { 0 });
        // Last: the id peers and events name (`default`, `anonymous`).
        payload.extend_from_slice(&(id.len() as u16).to_be_bytes());
        payload.extend_from_slice(id);
    }
    payload
}

fn compact_peers(store: &Arc<Mutex<Store>>, identity: Option<&str>) -> Vec<u8> {
    let state = store.lock().expect("store mutex poisoned");
    let identity_id = identity
        .and_then(|value| state.find_identity(value))
        .map(|item| item.id.as_str());
    let peers: Vec<_> = state
        .peers
        .iter()
        .filter(|peer| identity_id.is_none_or(|value| peer.identity == value))
        .collect();
    let mut payload = Vec::new();
    payload.extend_from_slice(&(peers.len() as u16).to_be_bytes());
    for peer in peers {
        let name = peer.name.as_bytes();
        let endpoint = peer.endpoint_id.as_deref().unwrap_or("").as_bytes();
        let identity = peer.identity.as_bytes();
        if name.len() > u16::MAX as usize || endpoint.len() > u16::MAX as usize || identity.len() > u16::MAX as usize {
            continue;
        }
        payload.extend_from_slice(&(name.len() as u16).to_be_bytes());
        payload.extend_from_slice(name);
        payload.extend_from_slice(&(endpoint.len() as u16).to_be_bytes());
        payload.extend_from_slice(endpoint);
        // The identity the contact is bound to: the same person can be a
        // contact of both.
        payload.extend_from_slice(&(identity.len() as u16).to_be_bytes());
        payload.extend_from_slice(identity);
    }
    payload
}

fn events_sync(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let identity_ref = request_identity(request);
    let target = request_text(&request.params, "to");
    let Some(target) = target else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "to is required".into(),
            false,
        );
    };
    let (identity, peer, envelope) = {
        let state = store.lock().expect("store mutex poisoned");
        let identity = identity_id_of(&state, &identity_ref);
        let Some(identity_data) = state.identities.iter().find(|item| item.id == identity) else {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "identity not found".into(),
                false,
            );
        };
        let Some(peer) = contacts::find(&state.peers, Some(&identity), &target).cloned() else {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "peer not found".into(),
                false,
            );
        };
        let Some(account_id) = identity_data.public_key.clone() else {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "identity has no account key".into(),
                false,
            );
        };
        // Your history goes to your own devices (the same account) only.
        if peer.id != account_id {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "event.sync goes to your own devices only".into(),
                false,
            );
        }
        let key = match state.identity_key(&identity) {
            Ok(key) => key,
            Err(error) => {
                return error_response(
                    request.id.clone(),
                    &request.method,
                    ErrorCode::Internal,
                    error.to_string(),
                    false,
                )
            }
        };
        let events = events_to_sync(&state, &identity);
        let batch_id = format!("{}-{}", identity, events.len());
        (
            identity,
            peer,
            idfon_core::sign_state_sync(&key, account_id, batch_id, events),
        )
    };
    let Some(address) = dialable(&peer)
        .dial_targets()
        .into_iter()
        .next()
        .map(|(_, address)| address)
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "peer has no endpoint address".into(),
            false,
        );
    };
    let Some(endpoint) = transport.current_transport(&identity) else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "no transport for identity".into(),
            false,
        );
    };
    let result = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Runtime::new().map_err(io::Error::other)?;
                runtime.block_on(async {
                    let target = serde_json::from_str(&address).map_err(io::Error::other)?;
                    let (_connection, mut send, mut recv) = endpoint
                        .open_bi_stream(&target, SYNC_ALPN)
                        .await
                        .map_err(io::Error::other)?;
                    let bytes = serde_json::to_vec(&envelope).map_err(io::Error::other)?;
                    send.write_all(&bytes).await.map_err(io::Error::other)?;
                    send.finish().map_err(io::Error::other)?;
                    recv.read_to_end(1024 * 1024).await.map_err(io::Error::other)
                })
            })
            .join()
            .map_err(|_| io::Error::other("sync worker panicked"))
    })
    .and_then(|value| value);
    match result {
        Ok(bytes) => success(
            request,
            serde_json::json!({"synced": true, "response": serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default()}),
        ),
        Err(error) => error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        ),
    }
}

fn events_export(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let identity_ref = request_identity(request);
    let after = request_text(&request.params, "after");
    let state = store.lock().expect("store mutex poisoned");
    let identity_id = identity_id_of(&state, &identity_ref);
    let Some(account_id) = state
        .identities
        .iter()
        .find(|item| item.id == identity_id)
        .and_then(|item| item.public_key.clone())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "identity has no account key".into(),
            false,
        );
    };
    let events = state
        .events
        .iter()
        .filter(|event| after.as_deref().is_none_or(|cursor| event.cursor.as_str() > cursor))
        .cloned()
        .collect::<Vec<_>>();
    let key = match state.identity_key(&identity_id) {
        Ok(key) => key,
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::Internal,
                error.to_string(),
                false,
            )
        }
    };
    let envelope = idfon_core::sign_state_sync(
        &key,
        account_id,
        format!("{identity_id}-{}", state.events.len()),
        events,
    );
    success(
        request,
        serde_json::to_value(envelope).expect("sync envelope serializes"),
    )
}

fn events_merge(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(value) = request.params.get("envelope") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "envelope is required".into(),
            false,
        );
    };
    let envelope = match serde_json::from_value::<idfon_protocol::StateSyncEnvelope>(value.clone()) {
        Ok(envelope) => envelope,
        Err(error) => {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("invalid sync envelope: {error}"),
                false,
            )
        }
    };
    if let Err(error) = idfon_core::verify_state_sync(&envelope) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Unauthorized,
            error.to_string(),
            false,
        );
    }
    let mut state = store.lock().expect("store mutex poisoned");
    let Some(identity) = state
        .identities
        .iter()
        .find(|item| item.public_key.as_deref() == Some(envelope.account_id.as_str()))
        .map(|item| item.id.clone())
    else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Unauthorized,
            "sync envelope is not signed by a local identity's account".into(),
            false,
        );
    };
    let added = match merge_synced_events(&mut state, &identity, &envelope.events) {
        Ok(added) => added,
        Err(response) => return response,
    };
    let data_dir = state.data_dir.clone();
    if let Err(error) = state.save(&data_dir) {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::Internal,
            error.to_string(),
            true,
        );
    }
    success(
        request,
        serde_json::json!({"added": added, "total": state.events.len()}),
    )
}

#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn apply_state_event(state: &mut Store, event: &idfon_protocol::Event) -> Result<(), Response> {
    let payload = &event.data;
    match event.r#type.as_str() {
        "identity.created" => {
            let identity: Identity = serde_json::from_value(payload["identity"].clone()).map_err(|_| {
                error_response(
                    "merge".into(),
                    "events.merge",
                    ErrorCode::InvalidRequest,
                    "invalid identity event".into(),
                    false,
                )
            })?;
            if !state.identities.iter().any(|item| item.id == identity.id) {
                state.identities.push(identity);
            }
        }
        "peer.created" | "peer.updated" | "peer.device_added" | "peer.device_updated" | "peer.device_removed" => {
            let mut peer: idfon_protocol::Peer = serde_json::from_value(payload["peer"].clone()).map_err(|_| {
                error_response(
                    "merge".into(),
                    "events.merge",
                    ErrorCode::InvalidRequest,
                    "invalid peer event".into(),
                    false,
                )
            })?;
            let held = state
                .peers
                .iter()
                .find(|item| item.identity == peer.identity && item.id == peer.id);
            if let Some(held) = held {
                devices::keep_newer_set(&mut peer, held);
            }
            state
                .peers
                .retain(|item| !(item.identity == peer.identity && item.id == peer.id));
            state.peers.push(peer);
            state.leave_out_identity_keys();
        }
        "peer.removed" => {
            let peer: idfon_protocol::Peer = serde_json::from_value(payload["peer"].clone()).map_err(|_| {
                error_response(
                    "merge".into(),
                    "events.merge",
                    ErrorCode::InvalidRequest,
                    "invalid peer event".into(),
                    false,
                )
            })?;
            state
                .peers
                .retain(|item| !(item.identity == peer.identity && item.id == peer.id));
            drop_grants(state, &peer.identity, &peer.id);
        }
        "grant.created" => {
            let grant: idfon_protocol::CapabilityGrant =
                serde_json::from_value(payload["grant"].clone()).map_err(|_| {
                    error_response(
                        "merge".into(),
                        "events.merge",
                        ErrorCode::InvalidRequest,
                        "invalid grant event".into(),
                        false,
                    )
                })?;
            if !state.grants.iter().any(|item| {
                item.identity == grant.identity
                    && item.subject == grant.subject
                    && item.capability == grant.capability
                    && item.conversation == grant.conversation
            }) {
                state.grants.push(grant);
            }
        }
        "room.created" => {
            let room: idfon_protocol::Room = serde_json::from_value(payload["room"].clone()).map_err(|_| {
                error_response(
                    "merge".into(),
                    "events.merge",
                    ErrorCode::InvalidRequest,
                    "invalid room event".into(),
                    false,
                )
            })?;
            if !state
                .rooms
                .iter()
                .any(|item| item.identity == room.identity && item.id == room.id)
            {
                state.rooms.push(room);
            }
        }
        _ => {
            return Err(error_response(
                "merge".into(),
                "events.merge",
                ErrorCode::InvalidRequest,
                format!("unsupported state event: {}", event.r#type),
                false,
            ))
        }
    }
    Ok(())
}

/// The most event JSON one `event.list`/`event.wait` answer carries. A
/// response is one frame ([`idfon_protocol::MAX_FRAME_BYTES`]); an answer
/// past it is an error, the same error at the same cursor every time, which
/// stalled the iPhone's message loop for good. The rest is for the response
/// around the events.
const EVENT_PAGE_BYTES: usize = idfon_protocol::MAX_FRAME_BYTES - 16 * 1024;

/// The most JSON a received message's text may take, so its event (the text
/// plus its ids, [`MAX_MESSAGE_FIELD_BYTES`] each) always fits a page.
const MAX_RECEIVED_TEXT_JSON_BYTES: usize = idfon_protocol::MAX_FRAME_BYTES - 32 * 1024;

/// Whether `text` is too long for its event to reach the app.
fn text_exceeds_an_event(text: &str) -> bool {
    // JSON escaping grows a string at most six times (`\u00XX`).
    text.len() > MAX_RECEIVED_TEXT_JSON_BYTES / 6
        && serde_json::to_string(text).map_or(true, |json| json.len() > MAX_RECEIVED_TEXT_JSON_BYTES)
}

fn events(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    events_page(request, store, None)
}

/// `event.list` (and `event.wait` with `limit` 1): the matching events in
/// cursor order, at most [`EVENT_PAGE_BYTES`] of them and always at least
/// one. With `after` (or a `limit`) the page is the oldest ones after the
/// cursor; without, the newest ones (a caller with no cursor wants where
/// things stand: the latest cursor, recent history). `more: true` says
/// matching events were left out: read on with `after` = the last cursor
/// (`after: ""` reads from the oldest retained). `cursor` is how far the
/// page read, events that did not match included: `after` for the next one.
fn events_page(request: &Request, store: &Arc<Mutex<Store>>, limit: Option<usize>) -> Response {
    let after = request.params.get("after").and_then(serde_json::Value::as_str);
    let kind = request.params.get("type").and_then(serde_json::Value::as_str);
    // `types`: any of several (an app waits on messages and contact changes
    // in one loop, so every screen hears that the contact list changed).
    let kinds: Option<Vec<&str>> = request
        .params
        .get("types")
        .and_then(serde_json::Value::as_array)
        .map(|list| list.iter().filter_map(serde_json::Value::as_str).collect());
    let peer = request.params.get("peer").and_then(serde_json::Value::as_str);
    let state = store.lock().expect("store mutex poisoned");
    if let Some(after) = after.filter(|after| !after.is_empty()) {
        if let Some(message) = unknown_cursor(after, &state.events) {
            return error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::CursorTooOld,
                message.into(),
                false,
            );
        }
    }
    let identity = request_text(&request.params, "identity");
    let retained = state
        .events
        .iter()
        .skip(state.events.len().saturating_sub(EVENT_RETENTION));
    let matches = |event: &&idfon_protocol::Event| {
        identity.as_deref().is_none_or(|value| event.identity == value)
            && after.is_none_or(|cursor| event.cursor.as_str() > cursor)
            && kind.is_none_or(|value| event.r#type == value)
            && kinds.as_ref().is_none_or(|list| list.contains(&event.r#type.as_str()))
            && peer.is_none_or(|value| event.data.get("peer_id").and_then(serde_json::Value::as_str) == Some(value))
    };
    // Cursor order (oldest first): `wait` returns one event and the shells
    // advance their cursor per delivered event, so a newest-first page
    // strands every older event in the same burst (a hangup stop or an invite
    // lost behind a newer message). `events --follow` also advances by
    // `events.last()`, which is only correct in this order.
    let forward = after.is_some() || limit.is_some();
    let mut candidates: Box<dyn Iterator<Item = &idfon_protocol::Event>> = if forward {
        Box::new(retained.filter(matches))
    } else {
        Box::new(retained.rev().filter(matches))
    };
    let mut events = Vec::new();
    let mut bytes = 0;
    let mut more = false;
    for event in candidates.by_ref() {
        if limit.is_some_and(|limit| events.len() >= limit) {
            more = true;
            break;
        }
        let (event, size) = deliverable(event);
        if !events.is_empty() && bytes + size > EVENT_PAGE_BYTES {
            more = true;
            break;
        }
        bytes += size;
        events.push(event);
    }
    drop(candidates);
    if !forward {
        events.reverse();
    }
    let read_to = if more {
        events.last().map(|event| event.cursor.clone())
    } else {
        state.events.last().map(|event| event.cursor.clone())
    };
    let mut result = serde_json::json!({"events": events});
    if let Some(cursor) = read_to {
        result["cursor"] = cursor.into();
    }
    if more {
        result["more"] = true.into();
    }
    success(request, result)
}

/// Why `after` names no point in this store's retained events, if it
/// doesn't: older than the oldest, or newer than the newest. A newer one
/// came from another store: the app's saved cursor survives an iCloud
/// restore or a lost save while the daemon's store (kept out of backups)
/// starts over at 1, and read as "after" it hid every new event until the
/// store passed it. Both answers are `cursor_too_old` with "cursor" in the
/// message: the apps reset their cursor on that and read on from the
/// retained history.
fn unknown_cursor(after: &str, events: &Records<idfon_protocol::Event>) -> Option<&'static str> {
    if events.first().is_some_and(|oldest| after < oldest.cursor.as_str()) {
        return Some("event cursor is older than retained history");
    }
    if events.last().is_none_or(|newest| after > newest.cursor.as_str()) {
        tracing::warn!(target: "idfon.daemon", after, newest = ?events.last().map(|event| &event.cursor), "an event cursor from another store; the reader starts over");
        return Some(
            "event cursor is newer than any event of this store (another store's cursor); read again without one",
        );
    }
    None
}

/// `event` as a page can carry it, and its JSON size. One too large for any
/// response goes without its data (`{"oversized": true}`): a reader that
/// can never be handed the event would wait at its cursor for ever.
fn deliverable(event: &idfon_protocol::Event) -> (idfon_protocol::Event, usize) {
    let size = serde_json::to_vec(event).map_or(usize::MAX, |json| json.len());
    if size <= EVENT_PAGE_BYTES {
        return (event.clone(), size);
    }
    tracing::warn!(target: "idfon.daemon", event_id = %event.event_id, r#type = %event.r#type, size, "event too large to deliver; sent without its data");
    let stub = idfon_protocol::Event {
        data: serde_json::json!({"oversized": true}),
        ..event.clone()
    };
    let size = serde_json::to_vec(&stub).map_or(0, |json| json.len());
    (stub, size)
}

fn now() -> String {
    now_secs().to_string()
}

/// Whether a stored expiry (a grant's, a policy's) has passed, read as a
/// time: epoch seconds, milliseconds or RFC 3339 (`idfon_core::expiry_epoch`).
/// They were compared as strings with `now()`, so an RFC 3339 or millisecond
/// value never passed. Anything unreadable has passed: unknown is not fresh.
fn expired(expires_at: Option<&str>) -> bool {
    expires_at.is_some_and(|value| idfon_core::expiry_passed(value, now_secs()))
}

/// Whether a grant counts now: not revoked, started (`active_at` at or
/// before now) and not expired. `active_at` was never checked, so a grant
/// set to start later counted at once; one that doesn't read as a time
/// hasn't started (fail closed).
fn in_force(grant: &idfon_protocol::CapabilityGrant) -> bool {
    let now = now_secs();
    grant.revoked_at.is_none()
        && idfon_core::expiry_epoch(&grant.active_at).is_some_and(|start| start <= now)
        && !expired(grant.expires_at.as_deref())
}

/// A grant time param (`expires_at`, `active_at`) as it is stored: epoch
/// seconds, from epoch seconds or milliseconds (a string or a number) or an
/// RFC 3339 time; `None` when absent. Anything else is refused before it is
/// stored.
fn stored_time(params: &serde_json::Value, name: &str) -> Result<Option<String>, String> {
    let value = match params.get(name) {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::String(value)) => value.clone(),
        Some(serde_json::Value::Number(value)) => value.to_string(),
        Some(_) => String::new(),
    };
    idfon_core::expiry_epoch(&value)
        .map(|seconds| Some(seconds.to_string()))
        .ok_or_else(|| format!("{name} must be epoch seconds, milliseconds or an RFC 3339 time"))
}

/// A stored grant or policy time in its canonical form (epoch seconds), or
/// `None` when it already is one, or reads as no time at all.
fn canonical_time(value: &str) -> Option<String> {
    let seconds = idfon_core::expiry_epoch(value)?.to_string();
    (seconds != value).then_some(seconds)
}

/// The `expires_at` param as it is stored ([`stored_time`]). A number used
/// to be dropped, which left the grant without an end.
fn stored_expiry(params: &serde_json::Value) -> Result<Option<String>, String> {
    stored_time(params, "expires_at")
}

fn now_secs() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The next event's number (its cursor `cur_<number>`): one past the
/// newest event's, and at least the clock in microseconds. Counting on from
/// the last event alone reused numbers after a lost save (a crash before
/// the store was written): an app that read the lost events holds a cursor
/// past them, and the new events numbered below it were skipped once the
/// store passed it. The clock keeps a new number past any the app saw; the
/// count keeps numbers rising when the clock is set back.
fn next_event_number(events: &Records<idfon_protocol::Event>) -> u64 {
    let next = events
        .last()
        .and_then(|event| event.cursor.strip_prefix("cur_"))
        .and_then(|number| number.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_micros()).unwrap_or(u64::MAX));
    next.max(clock)
}

fn record_state_event(state: &mut Store, identity: &str, event_type: &str, data: serde_json::Value) {
    let number = next_event_number(&state.events);
    state.events.push(idfon_protocol::Event {
        event_id: format!("state-{event_type}-{number}"),
        cursor: format!("cur_{number:020}"),
        r#type: event_type.into(),
        timestamp: now(),
        identity: identity.into(),
        data,
    });
    if state.events.len() > EVENT_RETENTION {
        let excess = state.events.len() - EVENT_RETENTION;
        state.events.remove_range(..excess);
    }
}

fn success(request: &Request, result: serde_json::Value) -> Response {
    Response {
        version: PROTOCOL_VERSION,
        id: request.id.clone(),
        ok: true,
        body: ResponseBody::Success {
            operation: request.method.clone(),
            result,
        },
    }
}

fn error_response(id: String, operation: &str, code: ErrorCode, message: String, retryable: bool) -> Response {
    Response {
        version: PROTOCOL_VERSION,
        id,
        ok: false,
        body: ResponseBody::Failure {
            operation: operation.into(),
            error: ApiError {
                code,
                message,
                retryable,
                retry_after_ms: None,
                next: Vec::new(),
            },
        },
    }
}

async fn read_frame(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > idfon_protocol::MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame).await?;
    Ok(Some(frame))
}

async fn write_frame(stream: &mut UnixStream, payload: &[u8]) -> io::Result<()> {
    if payload.len() > idfon_protocol::MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    stream.write_all(&(payload.len() as u32).to_be_bytes()).await?;
    stream.write_all(payload).await
}

fn prepare_socket(socket: &Path) -> io::Result<()> {
    if !socket.exists() {
        return Ok(());
    }
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another idfond is already using this socket",
        )),
        Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound) => {
            // Stale socket: remove it (remove_file works on unix sockets too;
            // Path::is_file() is false for sockets, don't use it here).
            std::fs::remove_file(socket)
        }
        Err(error) => Err(error),
    }
}

/// The store's single-host lock: an exclusive advisory file lock that dies
/// with the process. The previous pid-file scheme needed stale-recovery
/// heuristics (a `kill(pid, 0)` probe) that mis-fired on pid reuse and had a
/// create/write crash window; a kernel lock has no stale state at all. The
/// file is never deleted: unlink + recreate would let two hosts lock
/// different inodes.
struct DataLock(std::fs::File);

impl DataLock {
    fn acquire(data_dir: &Path) -> io::Result<Self> {
        idfon_config::paths::private_data_dir(data_dir)?;
        let path = data_dir.join("state.lock");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("data directory is already locked: {}", path.display()),
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        use std::io::Write;
        let _ = writeln!(&file, "{}", std::process::id()); // holder pid, for `ps`
        Ok(Self(file))
    }
}

impl Drop for DataLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn path_scope_matches_whole_segments() {
        assert!(idfon_core::path_in_scope("/fs/public", "/fs/public"));
        assert!(idfon_core::path_in_scope("/fs/public/a.txt", "/fs/public"));
        assert!(idfon_core::path_in_scope("/fs/public/a.txt", "/fs/public/"));
        assert!(!idfon_core::path_in_scope("/fs/publicx/secret", "/fs/public"));
        assert!(!idfon_core::path_in_scope("/fs/publi", "/fs/public"));
        assert!(!idfon_core::path_in_scope("/fs/other", "/fs/public"));
        assert!(idfon_core::path_in_scope("/fs/anything", "/"));
    }
    use super::*;

    /// Local reads run with no transport at all: display data (contacts,
    /// identities, rooms) is available the moment the store opens, never
    /// gated on endpoints binding.
    #[test]
    fn store_reads_serve_without_a_transport() {
        let dir = temp_dir("reads-without-transport");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let response = dispatch_with_transport(
            Request {
                version: PROTOCOL_VERSION,
                id: "peers".into(),
                method: "peers".into(),
                params: serde_json::json!({}),
            },
            &store,
            None,
        );
        assert!(response.ok);
    }

    /// A send before the transport binds fails closed, retryably, and records
    /// nothing: a queued operation would end up marked Failed for good
    /// instead of waiting for the bind to finish.
    #[tokio::test]
    async fn delivery_policy_walks_the_device_list() {
        use idfon_protocol::{AckStatus, DeliveryMode, DeliveryPolicy, MessageAck};
        let targets = || {
            vec![
                ("dev-a".to_owned(), "addr-a".to_owned()),
                ("dev-b".to_owned(), "addr-b".to_owned()),
            ]
        };
        let ok = |id: &str| {
            Ok(MessageAck {
                message_id: id.to_owned(),
                status: AckStatus::Accepted,
            })
        };
        let policy = |mode| DeliveryPolicy {
            mode,
            ..Default::default()
        };

        // Failover (the call path): a dead first device must not stop the
        // second from ringing (C17).
        let mut tried = Vec::new();
        let result = deliver(
            Some(&policy(DeliveryMode::Failover)),
            targets(),
            false,
            |device, _addr| {
                tried.push(device.clone());
                std::future::ready(if device == "dev-a" {
                    Err(io::Error::other("connect timed out"))
                } else {
                    ok("m1")
                })
            },
        )
        .await;
        assert!(result.is_ok(), "failover must try the next device");
        assert_eq!(tried, ["dev-a", "dev-b"]);

        // One: the first target only.
        let mut tried = Vec::new();
        let result = deliver(Some(&policy(DeliveryMode::One)), targets(), false, |device, _addr| {
            tried.push(device);
            std::future::ready(Err(io::Error::other("connect timed out")))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(tried, ["dev-a"]);

        // All: every device; any ack wins.
        let mut tried = Vec::new();
        let result = deliver(Some(&policy(DeliveryMode::All)), targets(), false, |device, _addr| {
            tried.push(device.clone());
            std::future::ready(if device == "dev-a" {
                Err(io::Error::other("connect timed out"))
            } else {
                ok("m1")
            })
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(tried, ["dev-a", "dev-b"]);

        // Failover with every device dead: fail.
        let dead = |_, _| std::future::ready(Err(io::Error::other("down")));
        assert!(deliver(Some(&policy(DeliveryMode::Failover)), targets(), false, dead)
            .await
            .is_err());
        // No policy keeps the classic single-target default.
        let mut tried = Vec::new();
        assert!(deliver(None, targets(), false, |device, _addr| {
            tried.push(device);
            std::future::ready(ok("m1"))
        })
        .await
        .is_ok());
        assert_eq!(tried, ["dev-a"]);
    }

    /// A room message sent to each member directly ends `expired` when the
    /// deadline cut an attempt off (it ended `failed`), `failed` when a
    /// member refused or couldn't be dialed, `delivered` when all acked.
    #[test]
    fn a_room_fan_out_cut_off_by_its_deadline_ends_expired() {
        use idfon_protocol::{AckStatus, MessageAck, OperationStatus};
        let ack = || {
            Ok(MessageAck {
                message_id: "m".into(),
                status: AckStatus::Accepted,
            })
        };
        assert_eq!(fan_out_status(&[ack(), ack()]), OperationStatus::Delivered);
        assert_eq!(
            fan_out_status(&[ack(), Err(deadline_passed())]),
            OperationStatus::Expired
        );
        assert_eq!(
            fan_out_status(&[Err(io::Error::other("refused")), ack()]),
            OperationStatus::Failed
        );
    }

    /// With a deadline the devices are dialed together: a first device that
    /// never answers (a sleeping Mac) no longer holds the second (the phone)
    /// back until the deadline has passed.
    #[tokio::test]
    async fn a_device_that_never_answers_does_not_hold_back_the_next() {
        use idfon_protocol::{AckStatus, DeliveryMode, DeliveryPolicy, MessageAck};
        let targets = || {
            vec![
                ("mac".to_owned(), "addr-mac".to_owned()),
                ("phone".to_owned(), "addr-phone".to_owned()),
            ]
        };
        for mode in [DeliveryMode::All, DeliveryMode::Failover] {
            let policy = DeliveryPolicy {
                mode: mode.clone(),
                ..Default::default()
            };
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                deliver(Some(&policy), targets(), true, |device, _addr| async move {
                    if device == "mac" {
                        std::future::pending::<()>().await;
                    }
                    Ok(MessageAck {
                        message_id: device,
                        status: AckStatus::Accepted,
                    })
                }),
            )
            .await;
            match mode {
                // `All` waits for every device: the stalled one is cut off
                // by the send's deadline (`send_to`), not here.
                DeliveryMode::All => assert!(result.is_err(), "all waits on every device"),
                _ => assert_eq!(result.unwrap().unwrap().message_id, "phone", "{mode:?}"),
            }
        }
    }

    #[test]
    fn sends_fail_closed_before_the_transport_binds() {
        let dir = temp_dir("send-without-transport");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let response = dispatch_with_transport(
            Request {
                version: PROTOCOL_VERSION,
                id: "send".into(),
                method: "message.send".into(),
                params: serde_json::json!({"to": "nobody", "text": "hi", "idempotency_key": "k1"}),
            },
            &store,
            None,
        );
        assert!(!response.ok);
        assert!(matches!(
            &response.body,
            ResponseBody::Failure { error, .. } if error.retryable
        ));
        assert!(store.lock().unwrap().operations.is_empty());
    }

    /// The shared feature pipeline serves reads with no transport installed:
    /// the embedded packaging paints local data before the endpoints finish
    /// binding, through exactly the code the socket packaging runs.
    #[test]
    fn handle_request_serves_reads_before_the_transport_binds() {
        let dir = temp_dir("handle-request");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let frame = runtime
            .block_on(handle_request(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "t".into(),
                    method: "peers".into(),
                    params: serde_json::json!({}),
                },
                &store,
                None,
            ))
            .unwrap();
        let response: Response = serde_json::from_slice(&frame).unwrap();
        assert!(response.ok);
    }

    /// Stands in for a full disk: `dir`'s state database refuses every
    /// write, and reads still work.
    fn refuse_writes(dir: &Path) {
        let connection = Store::db(dir).unwrap();
        for table in ["state", "records", "meta"] {
            for change in ["INSERT", "UPDATE", "DELETE"] {
                connection
                    .execute_batch(&format!(
                        "CREATE TRIGGER full_{table}_{change} BEFORE {change} ON {table}
                         BEGIN SELECT RAISE(FAIL, 'disk full'); END;"
                    ))
                    .unwrap();
            }
        }
    }

    /// The disk has room again after [`refuse_writes`].
    fn allow_writes(dir: &Path) {
        let connection = Store::db(dir).unwrap();
        for table in ["state", "records", "meta"] {
            for change in ["INSERT", "UPDATE", "DELETE"] {
                connection
                    .execute_batch(&format!("DROP TRIGGER full_{table}_{change};"))
                    .unwrap();
            }
        }
    }

    /// A failed save is answered "try again", but its change stays in memory.
    /// The retry found it there and was answered as if it were done: a message
    /// "duplicate" (the sender then drops its copy), a revocation "grant not
    /// found", a send "queued" that nothing would send. Every retry fails the
    /// same way until the state is saved, then says what is true.
    #[test]
    fn a_retry_is_not_answered_as_done_while_the_state_is_unsaved() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("unsaved-answers");
        let key = idfon_core::IdentityKey::generate;
        let (ana, stranger, other) = (key(), key(), key());
        let ben = key().peer_id();
        for (name, id) in [("Ana", ana.peer_id()), ("Ben", ben.clone())] {
            don.rpc("peer.add", card(name, &id, &id, &id, None));
        }
        for capability in ["message.receive", "message.send"] {
            don.rpc(
                "access.grant",
                serde_json::json!({"subject": ana.peer_id(), "capability": capability}),
            );
        }
        don.rpc(
            "access.grant",
            serde_json::json!({"subject": ben, "capability": "mcp.transport"}),
        );
        assert!(
            dispatch(
                signed_text(&stranger, "hello", "hi, it's me", "hello", None),
                &don.store
            )
            .ok
        );
        let request_id = don.store.lock().unwrap().contact_requests[0].request_id.clone();

        let ask = |method: &str, params: serde_json::Value| Request {
            version: PROTOCOL_VERSION,
            id: method.into(),
            method: method.into(),
            params,
        };
        let calls = [
            signed_text(&ana, "m1", "the plan", "m1", None),
            signed_text(&other, "m2", "hello", "m2", None),
            ask(
                "access.revoke",
                serde_json::json!({"subject": ben, "capability": "mcp.transport"}),
            ),
            ask(
                "request.accept",
                serde_json::json!({"request_id": request_id, "name": "Cy"}),
            ),
            ask(
                "message.send",
                serde_json::json!({"to": ana.peer_id(), "text": "yes", "idempotency_key": "s1"}),
            ),
        ];
        // Each fails on its own first, then finds its own unsaved change.
        for request in &calls {
            let send = || dispatch_with_transport(request.clone(), &don.store, Some(&don.transport));
            refuse_writes(&don.dir);
            for attempt in 1..=3 {
                let response = send();
                assert!(
                    matches!(&response.body, ResponseBody::Failure { error, .. } if error.retryable),
                    "{}, try {attempt}: {response:?}",
                    request.id
                );
            }
            allow_writes(&don.dir);
            let response = send();
            assert!(response.ok, "{}: {response:?}", request.id);
        }
        refuse_writes(&don.dir);
        for attempt in 1..=2 {
            let handed_out = hand_out_card(&don.store, Some(&don.transport), ANONYMOUS_IDENTITY);
            assert!(handed_out.is_err(), "a card, try {attempt}");
        }
        // Time-bound signals never wait for a save.
        let join = "IDFON-LIVE/1\naction=join\nroom=r\ncall_id=c\nticket=t";
        assert!(dispatch(signed_text(&ana, "j1", join, "j1", None), &don.store).ok);
        allow_writes(&don.dir);
        hand_out_card(&don.store, Some(&don.transport), ANONYMOUS_IDENTITY).unwrap();
        let sent = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                don.fake.take_sent_to().into_iter().next()
            })
            .expect("the retried send goes out");
        assert_eq!(sent.0, ana.peer_id());

        // A group's members and leaving it: as asked here, back after a
        // restart.
        don.rpc(
            "room.create",
            serde_json::json!({"id": "crew", "name": "Crew", "members": [ana.peer_id(), ben]}),
        );
        refuse_writes(&don.dir);
        for (method, params) in [
            (
                "room.update",
                serde_json::json!({"room": "crew", "members": [ana.peer_id()]}),
            ),
            ("room.leave", serde_json::json!({"room": "crew"})),
        ] {
            for attempt in 1..=2 {
                let response = don.call(method, params.clone());
                assert!(
                    matches!(&response.body, ResponseBody::Failure { error, .. } if error.retryable),
                    "{method}, try {attempt}: {response:?}"
                );
            }
        }
        allow_writes(&don.dir);
        don.rpc("room.leave", serde_json::json!({"room": "crew"}));

        // Removing a contact: gone here, back after a restart.
        refuse_writes(&don.dir);
        for attempt in 1..=2 {
            let response = don.call("peer.remove", serde_json::json!({"ref": ben}));
            assert!(
                matches!(&response.body, ResponseBody::Failure { error, .. } if error.retryable),
                "a removal, try {attempt}: {response:?}"
            );
        }
        allow_writes(&don.dir);
        assert!(don
            .error("peer.remove", serde_json::json!({"ref": ben}))
            .contains("not found"));

        // What a restart finds: all of it, once.
        let saved = Store::load(&don.dir).unwrap();
        let received: Vec<&str> = saved
            .events
            .iter()
            .filter(|event| event.r#type == "message.received")
            .filter_map(|event| event.data["text"].as_str())
            .collect();
        assert_eq!(received, ["the plan", "hi, it's me"]);
        assert!(saved
            .peers
            .iter()
            .any(|peer| peer.id == stranger.peer_id() && peer.name == "Cy"));
        assert!(!saved.peers.iter().any(|peer| peer.id == ben));
        assert_eq!(saved.contact_requests.len(), 1, "the other stranger's");
        assert!(saved
            .identities
            .iter()
            .any(|identity| identity.anonymous && identity.handed_out));
    }

    /// Asking again to revoke what is revoked is done, not an error; what was
    /// never granted still is one.
    #[test]
    fn revoking_twice_is_done_both_times() {
        let don = IntroNode::new("revoke-twice");
        let ana = idfon_core::IdentityKey::generate().peer_id();
        don.rpc("peer.add", card("Ana", &ana, &ana, &ana, None));
        let grant = serde_json::json!({"subject": ana, "capability": "resource.read"});
        assert!(don.error("access.revoke", grant.clone()).contains("not found"));
        don.rpc("access.grant", grant.clone());
        don.rpc("access.revoke", grant.clone());
        don.rpc("access.revoke", grant);
    }

    /// A full disk fails every save. Loading only re-saves what it read or
    /// derived, so it goes on; it stops only when a new key cannot be
    /// recorded.
    #[test]
    fn a_failed_save_does_not_stop_loading() {
        let dir = temp_dir("load-save-fails");
        let mut state = Store::load(&dir).unwrap();
        state.peers.push(test_peer("alice", "default", "Alice"));
        state.save(&dir).unwrap();
        refuse_writes(&dir);
        assert!(state.save(&dir).is_err(), "saves fail now");
        let reloaded = Store::load(&dir).expect("the daemon still starts");
        assert_eq!(reloaded.peers.len(), 1, "with what it had");

        // A first launch makes keys: their public halves must be saved.
        let fresh = temp_dir("load-save-fails-fresh");
        refuse_writes(&fresh);
        assert!(Store::load(&fresh).is_err());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(fresh);
    }

    /// A database that is there and cannot be opened is an error: not the
    /// older JSON export, and not a fresh store, either of which the next
    /// save would write over the real state.
    #[test]
    fn a_database_that_cannot_be_opened_is_an_error_not_a_fresh_store() {
        let dir = temp_dir("load-bad-database");
        let mut state = Store::load(&dir).unwrap();
        state.peers.push(test_peer("alice", "default", "Alice"));
        state.save(&dir).unwrap();
        // What builds before 2026-12-19 wrote beside the database.
        let export = serde_json::to_vec_pretty(&state).unwrap();
        drop(state);
        // The daemon that saved is gone, its connection with it.
        close_state_db(&dir);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.join(format!("state.db{suffix}")));
        }
        let garbage = b"not a database ".repeat(128);
        std::fs::write(dir.join("state.db"), &garbage).unwrap();
        // Saves to other data dirs close the kept connections (past
        // STATE_DBS_KEPT), as any test's may at any time: one still open
        // on this file would write it now, every run.
        for _ in 0..STATE_DBS_KEPT {
            let other = temp_dir("load-bad-database-other");
            Store::load(&other).unwrap();
            let _ = std::fs::remove_dir_all(other);
        }
        for export_there in [true, false] {
            if export_there {
                std::fs::write(dir.join("state.json"), &export).unwrap();
            } else {
                std::fs::remove_file(dir.join("state.json")).unwrap();
            }
            let error = Store::load(&dir).expect_err("no store to save over the real one");
            assert!(error.to_string().contains("cannot be opened"), "{error}");
            assert_eq!(std::fs::read(dir.join("state.db")).unwrap(), garbage, "left as it was");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One stored send or event that no longer decodes is left out, and the
    /// rest loads: it used to stop the daemon from starting, with every
    /// contact and chat behind it. A grant or the state row (contacts,
    /// blocks) that doesn't decode still does: leaving out a block or a
    /// grant would change what others may do without a word.
    #[test]
    fn a_send_or_event_that_does_not_decode_is_left_out() {
        let dir = temp_dir("load-bad-rows");
        let mut state = Store::load(&dir).unwrap();
        state.peers.push(test_peer("bob", "default", "Bob"));
        state.grants.push(test_grant("bob", "message.send"));
        for id in ["a", "b", "c"] {
            let status = idfon_protocol::OperationStatus::Queued;
            state
                .operations
                .push(stored_send(id, &format!("k-{id}"), "bob", status));
            push_event(
                &mut state,
                "default",
                format!("e-{id}"),
                "test.event",
                serde_json::json!({"n": id}),
            );
        }
        state.save(&dir).unwrap();
        let events = state.events.len();
        drop(state);
        let sql = |sql: &str| {
            close_state_db(&dir);
            let connection = rusqlite::Connection::open(dir.join("state.db")).unwrap();
            connection.execute_batch(sql).unwrap();
        };
        let ids = |state: &Store| -> Vec<String> {
            let sends = state.operations.iter();
            sends.map(|operation| operation.operation_id.clone()).collect()
        };
        // Of an older shape, not text at all, and not JSON.
        sql(
            "UPDATE records SET json = '{\"operation_id\":\"b\"}' WHERE collection = 'operations'
                 AND seq = (SELECT seq FROM records WHERE collection = 'operations' ORDER BY seq LIMIT 1 OFFSET 1);
             UPDATE records SET json = x'ff00fe' WHERE collection = 'events'
                 AND seq = (SELECT MIN(seq) FROM records WHERE collection = 'events');
             UPDATE records SET json = 'not json' WHERE collection = 'events'
                 AND seq = (SELECT MAX(seq) FROM records WHERE collection = 'events');",
        );
        let mut state = Store::load(&dir).unwrap();
        assert_eq!(ids(&state), ["a", "c"]);
        assert_eq!(state.events.len(), events - 2);
        assert!(state.peers.iter().any(|peer| peer.id == "bob"));
        assert_eq!(state.grants.len(), 1);

        // What is saved next doesn't land on the rows left out.
        let status = idfon_protocol::OperationStatus::Queued;
        state.operations.push(stored_send("d", "k-d", "bob", status));
        push_event(
            &mut state,
            "default",
            "e-d".into(),
            "test.event",
            serde_json::json!({"n": "d"}),
        );
        state.save(&dir).unwrap();
        drop(state);
        let state = Store::load(&dir).unwrap();
        assert_eq!(ids(&state), ["a", "c", "d"]);
        assert_eq!(state.events.iter().next_back().unwrap().data["n"], "d");
        drop(state);

        sql("UPDATE records SET json = '{}' WHERE collection = 'grants'");
        Store::load(&dir).expect_err("a grant that doesn't decode");
        sql("DELETE FROM records WHERE collection = 'grants'");
        Store::load(&dir).unwrap();
        sql("UPDATE state SET json = '{\"peers\":[{}]}'");
        Store::load(&dir).expect_err("a contact that doesn't decode");
        close_state_db(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The state says an identity had a key and its file is gone: starting
    /// with a new key would replace the identity without a word.
    #[test]
    fn a_missing_key_is_an_error_not_a_new_identity() {
        for identity in ["default", "anonymous"] {
            let dir = temp_dir("load-missing-key");
            let state = Store::load(&dir).unwrap();
            let key_file = dir.join(format!("identity-{identity}.key"));
            let key = std::fs::read_to_string(&key_file).unwrap();
            assert!(state.find_identity(identity).unwrap().public_key.is_some());
            drop(state);

            std::fs::remove_file(&key_file).unwrap();
            let error = Store::load(&dir).expect_err("no new identity");
            assert!(error.to_string().contains("is missing"), "{error}");
            assert!(!key_file.exists(), "no new key was written");

            // The key back in place: the same identity again.
            std::fs::write(&key_file, &key).unwrap();
            assert!(Store::load(&dir).is_ok());

            // Delete All Data removes everything: a first launch again.
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(Store::load(&dir).is_ok());
            assert_ne!(std::fs::read_to_string(&key_file).unwrap(), key);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A new key is written to a temporary file and renamed into place,
    /// owner-only from its first byte; what a crash left behind is replaced.
    #[test]
    fn a_new_key_file_is_written_whole_and_owner_only() {
        let dir = temp_dir("key-file");
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("identity-default.key.tmp");
        std::fs::write(&stale, "half a k").unwrap();
        Store::load(&dir).unwrap();
        for identity in ["default", "anonymous"] {
            let key_file = dir.join(format!("identity-{identity}.key"));
            let value = std::fs::read_to_string(&key_file).unwrap();
            assert!(idfon_core::IdentityKey::decode(value.trim()).is_some());
            let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(!key_file.with_extension("key.tmp").exists(), "nothing left behind");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The socket is how other processes reach the daemon; where there are
    /// none (the iPhone app hosts it and calls in-process), failing to set
    /// it up is not a reason to stop.
    #[tokio::test]
    async fn the_socket_is_optional_where_nothing_uses_it() {
        let dir = PathBuf::from(format!("/tmp/idfond-listen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("not-a-directory");
        std::fs::write(&blocker, "").unwrap();
        let impossible = blocker.join("idfond.sock");
        assert!(listen(&impossible, true).is_err(), "required: an error");
        assert!(listen(&impossible, false).unwrap().is_none(), "optional: none");
        let socket = dir.join("idfond.sock");
        assert!(listen(&socket, false).unwrap().is_some(), "and it binds when it can");
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The response frame of one request, as the in-process entry
    /// (`request_json`) and the socket both send it.
    fn response_frame(store: &Arc<Mutex<Store>>, method: &str, params: serde_json::Value) -> Vec<u8> {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(handle_request(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "frame".into(),
                    method: method.into(),
                    params,
                },
                store,
                None,
            ))
            .unwrap()
    }

    fn events_in(frame: &[u8]) -> (Vec<String>, bool) {
        let response: Response = serde_json::from_slice(frame).unwrap();
        let ResponseBody::Success { result, .. } = response.body else {
            panic!("the event request failed");
        };
        let cursors = result["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["cursor"].as_str().unwrap().to_owned())
            .collect();
        (cursors, result["more"] == true)
    }

    fn push_text_event(store: &Arc<Mutex<Store>>, bytes: usize) -> String {
        let mut state = store.lock().unwrap();
        let number = next_event_number(&state.events);
        push_event(
            &mut state,
            "default",
            format!("evt_{number}"),
            "message.received",
            serde_json::json!({"message_id": format!("m{number}"), "peer_id": "p", "text": "x".repeat(bytes)}),
        );
        state.events.last().unwrap().cursor.clone()
    }

    /// An answer past one frame is an error, the same one at the same
    /// cursor every time: events are paged by size, and a reader pages on.
    #[test]
    fn event_pages_fit_a_frame_and_page_on() {
        let dir = temp_dir("event-pages");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let cursors: Vec<String> = (0..7).map(|_| push_text_event(&store, 300 * 1024)).collect();
        let filter = |after: Option<&str>| {
            let mut params = serde_json::json!({"type": "message.received"});
            if let Some(after) = after {
                params["after"] = after.into();
            }
            params
        };

        // From a cursor: the oldest that fit, then on from the last one.
        let mut read = Vec::new();
        let mut after = String::new();
        loop {
            let frame = response_frame(&store, "event.list", filter(Some(&after)));
            assert!(frame.len() <= idfon_protocol::MAX_FRAME_BYTES, "a page fits a frame");
            let (page, more) = events_in(&frame);
            assert!(!page.is_empty() && page.len() < cursors.len(), "a page, not everything");
            after = page.last().unwrap().clone();
            read.extend(page);
            if !more {
                break;
            }
        }
        assert_eq!(read, cursors, "every event, once, in order");

        // No cursor: the newest that fit, so the last one is the latest.
        let frame = response_frame(&store, "event.list", filter(None));
        assert!(frame.len() <= idfon_protocol::MAX_FRAME_BYTES);
        let (page, more) = events_in(&frame);
        assert!(more, "older events were left out");
        assert_eq!(page, cursors[cursors.len() - page.len()..]);

        // `event.wait` reads one, however much is waiting behind it.
        let mut wait = filter(Some(""));
        wait["timeout_ms"] = 0.into();
        let frame = response_frame(&store, "event.wait", wait);
        assert!(frame.len() <= idfon_protocol::MAX_FRAME_BYTES);
        assert_eq!(events_in(&frame).0, cursors[..1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An event no frame can carry is handed over without its data, so the
    /// reader's cursor moves past it.
    #[test]
    fn an_event_too_large_for_a_frame_does_not_stall_its_reader() {
        let dir = temp_dir("event-oversized");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let huge = push_text_event(&store, 2 * idfon_protocol::MAX_FRAME_BYTES);
        let next = push_text_event(&store, 16);
        let frame = response_frame(
            &store,
            "event.wait",
            serde_json::json!({"type": "message.received", "after": "", "timeout_ms": 0}),
        );
        assert!(frame.len() <= idfon_protocol::MAX_FRAME_BYTES);
        let response: Response = serde_json::from_slice(&frame).unwrap();
        let event = result_of(&response)["events"][0].clone();
        assert_eq!(event["cursor"], huge.as_str());
        assert_eq!(event["data"], serde_json::json!({"oversized": true}));
        let frame = response_frame(
            &store,
            "event.wait",
            serde_json::json!({"type": "message.received", "after": huge, "timeout_ms": 0}),
        );
        assert_eq!(events_in(&frame).0, [next]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A received text always fits the event the app reads it from: one
    /// that would not is refused, so its sender hears about it.
    #[test]
    fn a_text_too_long_for_its_event_is_refused() {
        let dir = temp_dir("event-text-cap");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let contact = idfon_core::IdentityKey::generate();
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer(&contact.peer_id(), "default", "Alice"));
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageReceive,
                identity: "default".into(),
                subject: contact.peer_id(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        // Quotes double when written as JSON: the size on the wire counts.
        let json_bytes = MAX_RECEIVED_TEXT_JSON_BYTES - 2;
        let too_long = "\"".repeat(json_bytes / 2 + 1);
        assert!(!dispatch(signed_text(&contact, "msg-long", &too_long, "k-long", None), &store).ok);
        assert!(store.lock().unwrap().events.is_empty());

        let longest = "\"".repeat(json_bytes / 2);
        let ids = "i".repeat(MAX_MESSAGE_FIELD_BYTES);
        assert!(dispatch(signed_text(&contact, &ids, &longest, &ids, Some(&ids)), &store).ok);
        let frame = response_frame(
            &store,
            "event.wait",
            serde_json::json!({"type": "message.received", "timeout_ms": 0}),
        );
        assert!(
            frame.len() <= idfon_protocol::MAX_FRAME_BYTES,
            "the longest message is readable"
        );
        let response: Response = serde_json::from_slice(&frame).unwrap();
        assert_eq!(result_of(&response)["events"][0]["data"]["text"], longest.as_str());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `operation.wait` with `timeout_ms` polls until the operation is
    /// terminal; without it, it answers at once.
    #[test]
    fn operation_wait_honors_timeout_ms() {
        let dir = temp_dir("operation-wait");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let identity = store.lock().unwrap().identities[0].id.clone();
        store.lock().unwrap().operations.push(idfon_protocol::Operation {
            identity: identity.clone(),
            operation_id: "op_wait".into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Queued,
            target: None,
            request_fingerprint: None,
            created_at: now(),
            updated_at: now(),
            idempotency_key: None,
            message_id: None,
            outbound: None,
            delivery: None,
            durable: true,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let wait = |params: serde_json::Value| -> serde_json::Value {
            let frame = runtime
                .block_on(handle_request(
                    Request {
                        version: PROTOCOL_VERSION,
                        id: "w".into(),
                        method: "operation.wait".into(),
                        params,
                    },
                    &store,
                    None,
                ))
                .unwrap();
            let response: Response = serde_json::from_slice(&frame).unwrap();
            let ResponseBody::Success { result, .. } = response.body else {
                panic!("operation.wait failed");
            };
            result["operation"]["status"].clone()
        };
        let started = std::time::Instant::now();
        assert_eq!(wait(serde_json::json!({"operation_id": "op_wait"})), "queued");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        let worker = Arc::clone(&store);
        let deliver = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let mut state = worker.lock().unwrap();
            state.operations.get_mut(0).unwrap().status = idfon_protocol::OperationStatus::Delivered;
        });
        let status = wait(serde_json::json!({"operation_id": "op_wait", "timeout_ms": 10_000}));
        deliver.join().unwrap();
        assert_eq!(status, "delivered");
    }

    /// Canonical names, legacy aliases, the `peer` param and a `null`
    /// identity all reach the same handlers.
    #[test]
    fn canonical_and_legacy_method_names_are_equivalent() {
        use idfon_protocol::rpc;
        let dir = temp_dir("canonical-names");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let call = |request: Request| -> Response {
            let frame = runtime.block_on(handle_request(request, &store, None)).unwrap();
            serde_json::from_slice(&frame).unwrap()
        };
        let add = call(Request::call(
            "a",
            &rpc::PeerAdd {
                peer: Some("bob".into()),
                id: Some("bob".into()),
                name: Some("Bob".into()),
                endpoint_id: Some("ep-bob".into()),
                ..Default::default()
            },
        ));
        assert!(add.ok, "{add:?}");
        for method in ["peers", "peer.list"] {
            let response = call(Request {
                version: PROTOCOL_VERSION,
                id: "l".into(),
                method: method.into(),
                params: serde_json::json!({"identity": null}),
            });
            let ResponseBody::Success { operation, result } = &response.body else {
                panic!("{method}: {response:?}");
            };
            assert_eq!(operation, "peer.list");
            assert_eq!(result["peers"][0]["name"], "Bob", "{method}");
        }
        let show = call(Request {
            version: PROTOCOL_VERSION,
            id: "s".into(),
            method: "peer.show".into(),
            params: serde_json::json!({"peer": "Bob"}),
        });
        assert!(show.ok, "{show:?}");
    }

    fn test_peer(id: &str, identity: &str, name: &str) -> idfon_protocol::Peer {
        idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: id.into(),
            identity: identity.into(),
            name: name.into(),
            endpoint_id: None,
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: vec![],
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        }
    }

    /// Rule 2: a group acts as one identity, so a member who knows the
    /// other card is refused by name; a new group follows the identity every
    /// member knows.
    #[test]
    fn groups_refuse_members_that_know_a_different_you() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("room-mixed-identity");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer("ann-id", "anonymous", "Ann"));
            state.peers.push(test_peer("bob-id", "default", "Bob"));
            state.peers.push(test_peer("cara-id", "anonymous", "Cara"));
            state.peers.push(test_peer("cara-id", "default", "Cara"));
        }
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let rpc = |method: &str, params: serde_json::Value| -> Response {
            let mut request = Request {
                version: PROTOCOL_VERSION,
                id: method.into(),
                method: method.into(),
                params,
            };
            let _ = route_identity(&mut request, &store.lock().unwrap());
            dispatch_with_transport(request, &store, Some(&transport))
        };
        let error = |response: Response| match response.body {
            ResponseBody::Failure { error, .. } => error.message,
            ResponseBody::Success { .. } => panic!("expected a refusal"),
        };

        let mixed = rpc(
            "room.create",
            serde_json::json!({"name": "Mixed", "kind": "group", "members": ["Ann", "Bob"]}),
        );
        assert!(error(mixed).contains("Ann knows a different you"));
        let picked = rpc(
            "room.create",
            serde_json::json!({"identity": "anonymous", "name": "Mixed", "kind": "group", "members": ["Ann", "Bob"]}),
        );
        assert!(error(picked).contains("Bob knows a different you"));

        let anonymous = rpc(
            "room.create",
            serde_json::json!({"id": "r_anon", "kind": "group", "members": ["Ann", "Cara"]}),
        );
        assert_eq!(
            result_of(&anonymous)["room"]["identity"],
            "anonymous",
            "the identity both know"
        );
        let named = rpc(
            "room.create",
            serde_json::json!({"id": "r_named", "kind": "group", "members": ["Bob", "Cara"]}),
        );
        assert_eq!(result_of(&named)["room"]["identity"], "default");

        let grown = rpc(
            "room.update",
            serde_json::json!({"room": "r_named", "members": ["Bob", "Cara", "Ann"]}),
        );
        assert!(error(grown).contains("Ann knows a different you"));
        let state = store.lock().unwrap();
        let room = state.rooms.iter().find(|room| room.id == "r_named").unwrap();
        assert_eq!(
            room.members,
            vec!["bob-id".to_string(), "cara-id".to_string()],
            "unchanged"
        );
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fresh_store_has_the_named_and_the_anonymous_identity() {
        let dir = temp_dir("identity-pair");
        let store = Store::load(&dir).unwrap();
        assert_eq!(store.identities.len(), 2, "no Work/Personal/Private presets");
        let (named, anonymous) = (&store.identities[0], &store.identities[1]);
        assert_eq!(named.id, "default");
        assert!(named.active && !named.anonymous);
        assert_eq!(anonymous.id, "anonymous");
        assert!(anonymous.anonymous && !anonymous.active && !anonymous.handed_out);
        let key = anonymous.public_key.clone().unwrap();
        assert_ne!(Some(&key), named.public_key.as_ref(), "its own key");
        assert_eq!(anonymous.name, format!("Anonymous ({})", &key[..6]));
        assert!(dir.join("identity-anonymous.key").is_file());
        // The JSON keeps the flags out for the named identity.
        let listed = serde_json::to_value(&store.identities).unwrap();
        assert!(listed[0].get("anonymous").is_none());
        assert_eq!(listed[1]["anonymous"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_identities_collapse_into_tags() {
        let dir = temp_dir("collapse");
        let mut store = Store::load(&dir).unwrap();
        // An old store: the D4 presets, each with contacts.
        store.single_identity_v1 = false;
        store.identities[0].name = "Personal".into();
        for name in ["Work", "Private"] {
            store.identities.push(Identity {
                device_set: None,
                devices_announced: None,
                id: name.into(),
                name: name.into(),
                endpoint_id: None,
                public_key: None,
                active: false,
                share: None,
                anonymous: false,
                handed_out: false,
            });
        }
        store.peers.push(test_peer("alice", "default", "Alice"));
        store.peers.push(test_peer("alice", "Work", "Alice")); // the same contact, twice
        store.peers.push(test_peer("bob", "Work", "Bob"));
        store.peers.push(test_peer("bob2", "Private", "Bob")); // a name clash
        store.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: "Work".into(),
            subject: "bob".into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 0,
            revoked_at: None,
            ticket_id: None,
        });
        store.save(&dir).unwrap();

        let store = Store::load(&dir).unwrap();
        assert_eq!(store.identities.len(), 2, "the pair stays");
        assert_eq!(store.identities[1].id, "anonymous");
        assert!(store.peers.iter().all(|peer| peer.identity == "default"));
        let alice: Vec<_> = store.peers.iter().filter(|peer| peer.id == "alice").collect();
        assert_eq!(alice.len(), 1, "merged");
        assert_eq!(alice[0].tags, vec!["Work".to_string()]);
        let bob = store.peers.iter().find(|peer| peer.id == "bob").unwrap();
        assert_eq!(bob.tags, vec!["Work".to_string()]);
        let bob2 = store.peers.iter().find(|peer| peer.id == "bob2").unwrap();
        assert_eq!(bob2.name, "Bob (Private)");
        assert_eq!(bob2.tags, vec!["Private".to_string()]);
        assert!(store.grants.iter().all(|grant| grant.identity == "default"));
        assert!(store.tag_rules.iter().any(|rule| rule.name == "Work"));
        assert!(store.tag_rules.iter().any(|rule| rule.name == "Private"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creating_or_deleting_an_identity_is_refused() {
        let dir = temp_dir("identity-refused");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let call = |method: &str| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "c".into(),
                    method: method.into(),
                    params: serde_json::json!({"name": "travel"}),
                },
                &store,
            )
        };
        assert!(!call("identity.create").ok);
        assert!(!call("identity.delete").ok);
        assert_eq!(store.lock().unwrap().identities.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tags_decide_what_contacts_see() {
        let dir = temp_dir("tags");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            for (id, name) in [("a", "Ann"), ("b", "Ben"), ("c", "Cy")] {
                state.peers.push(test_peer(id, "default", name));
            }
        }
        let call = |method: &str, params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "t".into(),
                    method: method.into(),
                    params,
                },
                &store,
            )
        };
        let result = |response: Response| match response.body {
            ResponseBody::Success { result, .. } => result,
            ResponseBody::Failure { error, .. } => panic!("{error:?}"),
        };
        let audience = |aspect: &str| -> Vec<String> {
            let value = result(call("visibility.audience", serde_json::json!({"aspect": aspect})));
            serde_json::from_value(value["peers"].clone()).unwrap()
        };
        assert!(call("peer.update", serde_json::json!({"ref": "a", "add_tag": "Work"})).ok);
        assert!(
            call(
                "peer.update",
                serde_json::json!({"ref": "b", "tags": ["work", "Family"]})
            )
            .ok
        );
        // "Online" is off until you turn it on.
        assert!(call("visibility.set", serde_json::json!({"presence": true})).ok);
        // Work hides presence: Ann and Ben (any tag hiding it) can't see it.
        assert!(call("tag.set", serde_json::json!({"name": "Work", "hide_presence": true})).ok);
        assert_eq!(audience("presence"), vec!["c"]);
        assert_eq!(audience("photo"), vec!["a", "b", "c"]);
        // A contact's own override wins over its tags.
        assert!(
            call(
                "peer.update",
                serde_json::json!({"ref": "b", "visibility": {"presence": true}})
            )
            .ok
        );
        assert_eq!(audience("presence"), vec!["b", "c"]);
        // Your default, turned off, hides from everyone else.
        assert!(call("visibility.set", serde_json::json!({"presence": false})).ok);
        assert_eq!(audience("presence"), vec!["b"]);
        let tags = result(call("tag.list", serde_json::json!({})));
        let work = tags["tags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tag| tag["name"] == "Work")
            .unwrap();
        assert_eq!(work["count"], 2);
        assert_eq!(work["hide_presence"], true);
        assert!(call("tag.rename", serde_json::json!({"name": "Work", "to": "Office"})).ok);
        assert!(
            store
                .lock()
                .unwrap()
                .peers
                .iter()
                .find(|peer| peer.id == "a")
                .unwrap()
                .tags
                == vec!["Office".to_string()]
        );
        assert!(call("tag.delete", serde_json::json!({"name": "Office"})).ok);
        assert!(store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| !peer.tags.iter().any(|tag| tag == "Office")));
        assert!(
            call(
                "peer.update",
                serde_json::json!({"ref": "b", "remove_tag": "family", "visibility": null})
            )
            .ok
        );
        let state = store.lock().unwrap();
        let ben = state.peers.iter().find(|peer| peer.id == "b").unwrap();
        assert!(ben.tags.is_empty() && ben.visibility.is_none());
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Nobody sees "Online" until you turn it on; your photo is shown until
    /// you turn it off. A choice already in a store, either way, stays.
    #[test]
    fn online_is_hidden_until_you_turn_it_on() {
        let dir = temp_dir("online-default");
        let open = || {
            let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
            let mut state = store.lock().unwrap();
            if state.peers.is_empty() {
                state.peers.push(test_peer("a", "default", "Ann"));
                state.peers.push(test_peer("b", "default", "Ben"));
            }
            drop(state);
            store
        };
        let sees = |store: &Arc<Mutex<Store>>, aspect: &str| {
            result_of(&dispatch(
                rpc("visibility.audience", serde_json::json!({"aspect": aspect})),
                store,
            ))["peers"]
                .clone()
        };
        let defaults = |store: &Arc<Mutex<Store>>| {
            result_of(&dispatch(rpc("visibility.get", serde_json::json!({})), store))["visibility"].clone()
        };
        let set = |store: &Arc<Mutex<Store>>, method: &str, params: serde_json::Value| {
            assert!(dispatch(rpc(method, params), store).ok);
        };

        let store = open();
        assert_eq!(defaults(&store), serde_json::json!({"presence": false, "photo": true}));
        assert_eq!(sees(&store, "presence"), serde_json::json!([]));
        assert_eq!(sees(&store, "photo"), serde_json::json!(["a", "b"]));
        // One contact can still be let in.
        set(
            &store,
            "peer.update",
            serde_json::json!({"ref": "b", "visibility": {"presence": true}}),
        );
        assert_eq!(sees(&store, "presence"), serde_json::json!(["b"]));
        // Changing the photo doesn't choose "Online" too.
        set(&store, "visibility.set", serde_json::json!({"photo": false}));
        assert_eq!(store.lock().unwrap().visibility.presence, None);

        // An explicit choice survives a restart, on or off.
        for choice in [true, false] {
            set(&store, "visibility.set", serde_json::json!({"presence": choice}));
            let reopened = open();
            assert_eq!(defaults(&reopened)["presence"], choice);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identity_rename_moves_the_display_name_only() {
        let dir = temp_dir("identity-rename");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let rename = |identity: &str, name: &str| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "rename".into(),
                    method: "identity.rename".into(),
                    params: serde_json::json!({"identity": identity, "name": name}),
                },
                &store,
            )
        };
        assert!(rename("default", "Home").ok);
        assert_eq!(store.lock().unwrap().identities[0].name, "Home");
        assert_eq!(store.lock().unwrap().identities[0].id, "default");
    }

    #[test]
    fn peer_update_toggles_contact_flags() {
        let dir = temp_dir("peer-flags");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: "p1".into(),
                identity: "default".into(),
                name: "Alice".into(),
                endpoint_id: None,
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: vec![],
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
        }
        let update = |params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "update".into(),
                    method: "peer.update".into(),
                    params,
                },
                &store,
            )
        };
        // §19 model deltas: Favorites pin (D7) + instant-call flag (§5.1).
        assert!(update(serde_json::json!({"ref": "p1", "pinned": true, "instant_call": true})).ok);
        {
            let state = store.lock().unwrap();
            let peer = state.peers.iter().find(|peer| peer.id == "p1").unwrap();
            assert!(peer.pinned && peer.instant_call);
        }
        assert!(update(serde_json::json!({"ref": "p1", "pinned": false})).ok);
        assert!(!store.lock().unwrap().peers[0].pinned);
    }

    #[test]
    fn room_create_carries_project_metadata() {
        let dir = temp_dir("room-metadata");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let create = |id: &str, params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: "room.create".into(),
                    params,
                },
                &store,
            )
        };
        // P6: type + icon + repo ride the room model.
        assert!(
            create(
                "meta",
                serde_json::json!({
                    "id": "r_meta", "name": "idfon", "kind": "project",
                    "icon": "🚀", "repo": "github.com/donpark/idfon",
                })
            )
            .ok
        );
        // Legacy continuity: an untyped room is a project (the room list was
        // always the project list).
        assert!(create("plain", serde_json::json!({"id": "r_plain"})).ok);
        let state = store.lock().unwrap();
        let meta = state.rooms.iter().find(|room| room.id == "r_meta").unwrap();
        assert_eq!(meta.kind, "project");
        assert_eq!(meta.icon.as_deref(), Some("🚀"));
        assert_eq!(meta.repo.as_deref(), Some("github.com/donpark/idfon"));
        let plain = state.rooms.iter().find(|room| room.id == "r_plain").unwrap();
        assert_eq!(plain.kind, "project");
    }

    #[test]
    fn publish_content_path_follows_the_name_directory() {
        assert_eq!(content_path(None, "ab"), "/files/sha256/ab");
        assert_eq!(
            content_path(Some("phonon-31m/bundle.json"), "ab"),
            "/files/phonon-31m/sha256/ab"
        );
        assert_eq!(content_path(Some("bundle.json"), "ab"), "/files/sha256/ab");
    }

    #[test]
    fn edge_url_composes_the_public_url() {
        assert_eq!(
            edge_url(Some("https://idfon.net".into()), "abc", "fs/x").unwrap(),
            "https://idfon.net/abc/fs/x"
        );
        assert_eq!(
            edge_url(Some("https://idfon.net/".into()), " abc ", "/fs/x").unwrap(),
            "https://idfon.net/abc/fs/x"
        );
        assert!(edge_url(None, "abc", "/x").is_err());
        assert!(edge_url(Some("https://idfon.net".into()), "", "/x").is_err());
    }

    #[test]
    fn edge_url_uses_z32_host_form_for_endpoint_ids() {
        let key = idfon_core::IdentityKey::generate();
        let id: iroh::EndpointId = key.peer_id().parse().unwrap();
        let z = idfon_core::endpoint_ref(&id);
        assert_eq!(z.len(), 52);
        assert_eq!(
            edge_url(Some("https://idfon.net".into()), &id.to_string(), "fs/x").unwrap(),
            format!("https://{z}.idfon.net/fs/x")
        );
        // An IP/port base cannot take a wildcard subdomain: path form.
        assert_eq!(
            edge_url(Some("http://127.0.0.1:8080".into()), &id.to_string(), "fs/x").unwrap(),
            format!("http://127.0.0.1:8080/{}/fs/x", id)
        );
    }

    /// A ticket in some stranger's hands.
    fn ticket_reads(state: &ProviderState, raw: &str, path: &str) -> bool {
        ticket_authorizes(state, raw, path).is_some()
    }

    #[test]
    fn resource_ticket_authorizes_issuer_capability_and_path() {
        let dir = temp_dir("resource-ticket");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let owner_key = idfon_core::IdentityKey::generate();
        let owner = owner_key.peer_id();
        let state = ProviderState {
            store,
            identity: "default".into(),
            peer_id: Some(owner.clone()),
            root: dir,
        };
        let expiry = (now().parse::<u64>().unwrap() + 3600).to_string();
        let read = idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ);

        let scoped = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![read.clone()],
            expires_at: Some(expiry.clone()),
            ticket_id: "t-scoped".into(),
            path_scope: Some("/fs/public".into()),
            ..Default::default()
        }
        .issue(&owner_key)
        .unwrap();
        let raw = scoped.token();
        assert!(ticket_reads(&state, &raw, "/fs/public/x"));
        assert!(!ticket_reads(&state, &raw, "/fs/private/x"));
        state.store.lock().unwrap().revoked_tickets.push("t-scoped".into());
        assert!(!ticket_reads(&state, &raw, "/fs/public/x"), "revoked");

        // A ticket from a peer with no grant is refused...
        let delegate_key = idfon_core::IdentityKey::generate();
        let delegate_id = delegate_key.peer_id();
        let delegated = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![read.clone()],
            expires_at: Some(expiry.clone()),
            ticket_id: "t-delegate".into(),
            ..Default::default()
        }
        .issue(&delegate_key)
        .unwrap();
        let delegated_raw = delegated.token();
        assert!(!ticket_reads(&state, &delegated_raw, "/fs/x"));

        // ...but granting the issuer, a contact, `resource.read` authorizes it,
        // and revoking the grant removes that (the peer, not the forwarding
        // transport, is the authority).
        state
            .store
            .lock()
            .unwrap()
            .grants
            .push(idfon_protocol::CapabilityGrant {
                capability: read.clone(),
                identity: "default".into(),
                subject: delegate_id.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        assert!(
            !ticket_reads(&state, &delegated_raw, "/fs/x"),
            "granted, but not a contact"
        );
        state
            .store
            .lock()
            .unwrap()
            .peers
            .push(test_peer(&delegate_id, "default", "edge"));
        assert!(ticket_reads(&state, &delegated_raw, "/fs/x"));
        for mut grant in state.store.lock().unwrap().grants.iter_mut() {
            if grant.subject == delegate_id {
                grant.revoked_at = Some(now());
            }
        }
        assert!(!ticket_reads(&state, &delegated_raw, "/fs/x"));

        // Missing capability and expiry both fail.
        let wrong = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![idfon_protocol::Capability::new("message.receive")],
            expires_at: Some(expiry),
            ticket_id: "t-wrong".into(),
            ..Default::default()
        }
        .issue(&owner_key)
        .unwrap();
        assert!(!ticket_reads(&state, &wrong.token(), "/fs/x"));

        let expired = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![read],
            expires_at: Some("1".to_owned()),
            ticket_id: "t-expired".into(),
            ..Default::default()
        }
        .issue(&owner_key)
        .unwrap();
        assert!(!ticket_reads(&state, &expired.token(), "/fs/x"));
    }

    /// Security review 2026-11-26 H4: `/fs` never looked at who a ticket was
    /// for, so it outlived what its holder was allowed. (Its first fix took
    /// it from the holder's own device only, which closed every page opened
    /// through an edge.)
    #[test]
    fn a_ticket_works_through_an_edge_until_its_holder_is_revoked() {
        let dir = temp_dir("resource-ticket-holder");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let owner = idfon_core::IdentityKey::generate();
        let alice = idfon_core::IdentityKey::generate().peer_id();
        let state = ProviderState {
            store: Arc::clone(&store),
            identity: "default".into(),
            peer_id: Some(owner.peer_id()),
            root: dir.clone(),
        };
        let ticket = |subject: Option<&str>, conversation: Option<&str>| {
            idfon_core::TicketSpec {
                subject: subject.map(str::to_owned),
                conversation: conversation.map(str::to_owned),
                capabilities: vec![idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ)],
                ticket_id: "t".into(),
                ..Default::default()
            }
            .issue(&owner)
            .unwrap()
            .token()
        };
        // From the edge's endpoint, which is no contact here.
        let reads = |raw: &str| authorize_resource_read(&state, "the-edge", "/fs/x", Some(raw)).is_ok();
        let hers = ticket(Some(&alice), None);
        assert!(reads(&hers));
        assert!(reads(&ticket(None, None)));
        assert!(!reads(&ticket(Some(&alice), Some("room-1"))), "for a conversation");

        let mut revoked = test_grant(&alice, CAPABILITY_RESOURCE_READ);
        revoked.revoked_at = Some("1".into());
        store.lock().unwrap().grants.push(revoked);
        assert!(!reads(&hers), "she may no longer read");
        assert!(reads(&ticket(None, None)), "someone else's");
        store
            .lock()
            .unwrap()
            .grants
            .push(test_grant(&alice, CAPABILITY_RESOURCE_READ));
        assert!(reads(&hers), "allowed again");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security review 2026-11-26 L5: a link in the shared folder led out of
    /// the folder a ticket was limited to.
    #[test]
    fn a_link_does_not_lead_out_of_a_tickets_folder() {
        let dir = temp_dir("resource-scope");
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        for folder in ["public/deep", "private"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        std::fs::write(dir.join("private/x"), "x").unwrap();
        std::fs::write(dir.join("public/deep/y"), "y").unwrap();
        std::os::unix::fs::symlink(dir.join("private"), dir.join("public/out")).unwrap();
        let within =
            |scope: &str, path: &str| within_scope(&dir, scope, &std::fs::canonicalize(dir.join(path)).unwrap());
        assert!(within("/fs/public", "public/deep/y"));
        assert!(within("/fs/public/", "public/deep/y"));
        assert!(within("/fs/public/deep/y", "public/deep/y"), "one file");
        assert!(within("/", "private/x") && within("/fs", "private/x"), "everything");
        assert!(!within("/fs/public", "public/out/x"));
        assert!(!within("/fs/gone", "private/x"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security review 2026-11-26 M6: the saved upload token went to
    /// whatever `url` the caller named.
    #[test]
    fn the_saved_upload_token_is_for_the_configured_edge() {
        assert!(same_origin("https://idfon.net", "https://idfon.net/sub/"));
        assert!(same_origin("https://idfon.net", "https://IDFON.net:443"));
        assert!(!same_origin("https://idfon.net", "https://idfon.net.example.com"));
        assert!(!same_origin(
            "https://idfon.net",
            "https://example.com/https://idfon.net"
        ));
        assert!(!same_origin("https://idfon.net", "https://idfon.net@example.com"));
        assert!(!same_origin("https://idfon.net", "http://idfon.net"));
        assert!(!same_origin("https://idfon.net", "https://idfon.net:8443"));
        assert!(!same_origin("", ""));
        for allowed in [
            "https://example.com",
            "http://127.0.0.1:8080",
            "http://localhost:1",
            "http://[::1]:1",
        ] {
            assert!(upload_url_allowed(allowed).is_ok(), "{allowed}");
        }
        for refused in [
            "http://example.com",
            "http://localhost.example.com",
            "ftp://127.0.0.1",
            "idfon.net",
        ] {
            assert!(upload_url_allowed(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn tickets_issued_together_have_their_own_ids() {
        let ids: HashSet<String> = (0..64).map(|_| new_ticket_id()).collect();
        assert_eq!(ids.len(), 64);
    }

    /// Direct on loopback: tests never use a public relay. The relay
    /// selection is per process; every test that binds an endpoint sets it.
    fn no_relay() {
        idfon_core::relay::set_parameter_override(idfon_core::relay::RelayConfig::disabled());
    }

    /// A folder no other test, and no other run of the suite at the same time,
    /// uses: two stores loading in one folder fail with `NotFound` (issue
    /// #120). An earlier process with the same id may have left one behind, so
    /// it is cleared. Kept short: some tests bind a socket in it, and macOS
    /// allows a socket path 103 bytes, about half of them its temp folder.
    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "idfond-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// `message.send` stamps the caller-pushed `context` onto the outbound
    /// envelope, and leaves it unset when the caller did not supply one.
    #[tokio::test]
    async fn message_send_stamps_context_on_the_envelope() {
        no_relay();
        let dir = temp_dir("send-context");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::new("fake", None, None).await.unwrap());
        let key = idfon_core::IdentityKey::generate();
        let peer_id = key.peer_id();
        {
            let mut state = store.lock().unwrap();
            state.identities.push(Identity {
                device_set: None,
                devices_announced: None,
                id: "default".into(),
                name: "default".into(),
                endpoint_id: None,
                public_key: None,
                active: false,
                share: None,
                anonymous: false,
                handed_out: false,
            });
            let data_dir = state.data_dir.clone();
            state.ensure_identity_keys(&data_dir).unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: peer_id.clone(),
                identity: "default".into(),
                name: "Alice".into(),
                endpoint_id: Some("ep".into()),
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: vec![],
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: peer_id.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let send = |key: &str, to: &str, context: Option<&str>| {
            let mut params = serde_json::json!({
                "identity": "default",
                "to": to,
                "text": "hi",
                "idempotency_key": key,
            });
            if let Some(context) = context {
                params["context"] = serde_json::Value::from(context);
            }
            let request = Request {
                version: PROTOCOL_VERSION,
                id: "test".into(),
                method: "message.send".into(),
                params,
            };
            send_message(&request, &store, Some(&transport))
        };
        assert!(send("k1", &peer_id, Some("Client STT=Apple Built-in")).ok);
        {
            let state = store.lock().unwrap();
            let envelope = state.operations.last().unwrap().outbound.as_ref().unwrap();
            assert_eq!(envelope.context.as_deref(), Some("Client STT=Apple Built-in"));
        }
        assert!(send("k2", &peer_id, None).ok);
        let state = store.lock().unwrap();
        assert!(state
            .operations
            .last()
            .unwrap()
            .outbound
            .as_ref()
            .unwrap()
            .context
            .is_none());
    }

    async fn http_get_with_credential(
        addr: std::net::SocketAddr,
        path: &str,
        credential: &str,
        cookie: bool,
        host_port: u16,
    ) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let auth = if cookie {
            format!("Cookie: idfon_gateway={credential}\r\n")
        } else {
            format!("Authorization: Bearer {credential}\r\n")
        };
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost:{host_port}\r\n{auth}Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    async fn http_get(addr: std::net::SocketAddr, path: &str, token: &str) -> (u16, String) {
        http_get_with_credential(addr, path, token, false, addr.port()).await
    }

    /// End-to-end: the daemon's embedded gateway resolves an `idfon://` account
    /// handle through the peer store and fetches the peer's resource over H3.
    #[tokio::test]
    async fn gateway_resolves_account_handle_and_fetches_over_h3() {
        no_relay();
        let dir = temp_dir("gateway-h3");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::new("iroh", Some([21; 32]), None).await.unwrap());

        // The peer: a real folder provider served over H3.
        let root = temp_dir("gateway-h3-root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hello.txt"), "hello from peer").unwrap();
        let server = Arc::new(IrohTransport::builder().secret_key([22; 32]).bind().await.unwrap());
        let _ = tokio::time::timeout(Duration::from_secs(5), idfon_core::relay::dialable(server.endpoint())).await;
        let router = idfon_mcp::fs::router(&root, "acct-1").unwrap();
        let _h3 = idfon_h3::serve_router(&server, router);
        let accept_transport = Arc::clone(&server);
        let accept = tokio::spawn(async move {
            let _ = accept_transport
                .serve(|_| async {
                    Err::<idfon_protocol::MessageAck, idfon_core::transport::TransportError>(
                        idfon_core::transport::TransportError::Failed("message path unused".into()),
                    )
                })
                .await;
        });

        // A known contact whose account handle is what the URL will carry.
        let account_id = "acct-1";
        {
            let mut state = store.lock().unwrap();
            let mut peer = idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: Some(now_secs()),
                id: account_id.into(),
                identity: "default".into(),
                name: "Alice".into(),
                endpoint_id: Some(server.endpoint().id().to_string()),
                endpoint_addr: Some(serde_json::to_string(&server.endpoint().addr()).unwrap()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            };
            ensure_account_alias(&mut peer);
            state.peers.push(peer);
        }

        let request = Request {
            version: PROTOCOL_VERSION,
            id: "gateway-start".into(),
            method: "gateway.start".into(),
            params: serde_json::json!({"identity": "default"}),
        };
        let response = gateway_start(&request, &store, Some(&transport), "default").await;
        let (addr, token) = match response.body {
            ResponseBody::Success { result, .. } => (
                result["addr"].as_str().unwrap().parse().unwrap(),
                result["token"].as_str().unwrap().to_owned(),
            ),
            ResponseBody::Failure { error, .. } => {
                panic!("gateway.start failed: {}", error.message)
            }
        };

        let handle = idfon_core::account_alias(account_id);
        let (status, body) = http_get(addr, &format!("/{handle}/fs/hello.txt"), &token).await;
        assert_eq!(status, 200);
        assert_eq!(body, "hello from peer");

        // Unknown refs never reach the peer.
        let (status, _) = http_get(addr, "/0000/fs/hello.txt", &token).await;
        assert_eq!(status, 404);

        // The bearer token remains available only to the trusted native client.
        let (status, _) = http_get(addr, &format!("/{handle}/fs/hello.txt"), "wrong").await;
        assert_eq!(status, 401);

        // Web pages receive a signed credential scoped to one peer and the
        // containing directory, not the identity-wide gateway token.
        let scoped_request = Request {
            version: PROTOCOL_VERSION,
            id: "gateway-scoped".into(),
            method: "gateway.start".into(),
            params: serde_json::json!({
                "identity": "default",
                "account": handle.clone(),
                "path": "/fs/hello.txt",
            }),
        };
        let scoped_response = gateway_start(&scoped_request, &store, Some(&transport), "default").await;
        let scoped = match scoped_response.body {
            ResponseBody::Success { result, .. } => result["token"].as_str().unwrap().to_owned(),
            ResponseBody::Failure { error, .. } => panic!("scoped gateway.start failed: {}", error.message),
        };
        let (status, body) =
            http_get_with_credential(addr, &format!("/{handle}/fs/hello.txt"), &scoped, true, addr.port()).await;
        assert_eq!((status, body.as_str()), (200, "hello from peer"));
        let (status, _) =
            http_get_with_credential(addr, "/another-peer/fs/hello.txt", &scoped, true, addr.port()).await;
        assert_eq!(status, 403, "a leaked page credential cannot read another peer");
        let (status, _) = http_get_with_credential(
            addr,
            &format!("/{handle}/private/secret.txt"),
            &scoped,
            true,
            addr.port(),
        )
        .await;
        assert_eq!(status, 403, "a page credential cannot escape its directory");
        let (status, _) = http_get_with_credential(
            addr,
            &format!("/{handle}/fs/hello.txt"),
            &scoped,
            true,
            addr.port().wrapping_add(1),
        )
        .await;
        assert_eq!(status, 403, "alternate Host port is rejected");

        // The identity-wide secret is never accepted from a page URL/cookie.
        let (status, _) =
            http_get_with_credential(addr, &format!("/{handle}/fs/hello.txt"), &token, true, addr.port()).await;
        assert_eq!(status, 401);

        store.lock().unwrap().run.gateways.remove("default");
        accept.abort();
        drop(_h3);
        server.endpoint().close().await;
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The daemon's H3 provider serves media resources only to a caller whose
    /// endpoint maps to a peer holding the `resource.read` grant.
    #[tokio::test]
    async fn provider_serves_a_live_shared_root_to_a_granted_peer() {
        no_relay();
        let dir = temp_dir("provider-grant");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::new("iroh", Some([31; 32]), None).await.unwrap());
        let caller = IrohTransport::builder().secret_key([32; 32]).bind().await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), idfon_core::relay::dialable(caller.endpoint())).await;

        // The user's live shared directory, served in place (no copy, no record).
        let shared = dir.join("shared");
        std::fs::create_dir_all(shared.join("session_1/chart")).unwrap();
        std::fs::write(shared.join("notes.txt"), "secret bytes").unwrap();
        std::fs::write(shared.join("session_1/chart/artifact.html"), "<h1>hi</h1>").unwrap();

        {
            let mut state = store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: "caller".into(),
                identity: "default".into(),
                name: "Caller".into(),
                endpoint_id: Some(caller.endpoint().id().to_string()),
                endpoint_addr: Some(serde_json::to_string(&caller.endpoint().addr()).unwrap()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::new("resource.read"),
                identity: "default".into(),
                subject: "caller".into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }

        // The provider router registers a side channel; dispatching needs the
        // transport's accept loop running.
        let serving = transport.current_transport("default").expect("default transport bound");
        let server_addr = serving.endpoint().addr();
        let accept_transport = Arc::clone(&serving);
        let accept = tokio::spawn(async move {
            let _ = accept_transport
                .serve(|_| async {
                    Err::<idfon_protocol::MessageAck, idfon_core::transport::TransportError>(
                        idfon_core::transport::TransportError::Failed("unused".into()),
                    )
                })
                .await;
        });

        let request = Request {
            version: PROTOCOL_VERSION,
            id: "provider-start".into(),
            method: "provider.start".into(),
            params: serde_json::json!({"identity": "default", "root": shared.display().to_string()}),
        };
        assert!(provider_start(&request, &store, Some(&transport), "default").await.ok);

        let client = idfon_h3::H3Client::new(&caller).unwrap();
        client.add_address(&server_addr);

        let response = client.get(&server_addr, "/fs/notes.txt").send().await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.headers.get("content-type").unwrap(), "text/plain");
        assert_eq!(response.bytes().await.unwrap(), &b"secret bytes"[..]);

        let response = client
            .get(&server_addr, "/fs/session_1/chart/artifact.html")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.headers.get("content-type").unwrap(), "text/html");

        // Served in place: a delete shows up on the next request...
        std::fs::remove_file(shared.join("notes.txt")).unwrap();
        let response = client.get(&server_addr, "/fs/notes.txt").send().await.unwrap();
        assert_eq!(response.status, 404);

        // ...and so does a rename (old path gone, new path live).
        std::fs::rename(
            shared.join("session_1/chart/artifact.html"),
            shared.join("session_1/chart/renamed.html"),
        )
        .unwrap();
        let response = client
            .get(&server_addr, "/fs/session_1/chart/artifact.html")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status, 404);
        let response = client
            .get(&server_addr, "/fs/session_1/chart/renamed.html")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status, 200);

        // Revoking the grant closes the provider without a restart.
        store.lock().unwrap().grants.clear();
        let response = client
            .get(&server_addr, "/fs/session_1/chart/renamed.html")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status, 403);

        store.lock().unwrap().run.providers.remove("default");
        accept.abort();
        caller.endpoint().close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The full remote-view path: a producer writes a path-named artifact
    /// through the real `media.resource.put` (what the agent bridge does), and a
    /// granted peer fetches it through the loopback gateway by account handle —
    /// no registration step anywhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn peer_fetches_a_shared_file_through_the_gateway() {
        no_relay();
        let producer_dir = temp_dir("artifact-producer");
        let producer_store = Arc::new(Mutex::new(Store::load(&producer_dir).unwrap()));
        let producer_transport = Arc::new(TransportMode::new("iroh", Some([41; 32]), None).await.unwrap());
        let consumer_transport = IrohTransport::builder().secret_key([42; 32]).bind().await.unwrap();
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            idfon_core::relay::dialable(consumer_transport.endpoint()),
        )
        .await;

        producer_transport.ensure_identity("e2e", [43; 32]).unwrap();
        let producer = producer_transport
            .current_transport("e2e")
            .expect("producer transport bound");
        let producer_addr = producer.endpoint().addr();
        {
            let mut state = producer_store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: "consumer".into(),
                identity: "e2e".into(),
                name: "Consumer".into(),
                endpoint_id: Some(consumer_transport.endpoint().id().to_string()),
                endpoint_addr: Some(serde_json::to_string(&consumer_transport.endpoint().addr()).unwrap()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::new("resource.read"),
                identity: "e2e".into(),
                subject: "consumer".into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }

        let accept_transport = Arc::clone(&producer);
        let accept = tokio::spawn(async move {
            let _ = accept_transport
                .serve(|_| async {
                    Err::<idfon_protocol::MessageAck, idfon_core::transport::TransportError>(
                        idfon_core::transport::TransportError::Failed("unused".into()),
                    )
                })
                .await;
        });
        // The user (or producer) saves a file into the user-visible shared dir;
        // the daemon serves it in place.
        let shared = producer_dir.join("shared");
        std::fs::create_dir_all(shared.join("session_1/chart")).unwrap();
        std::fs::write(shared.join("session_1/chart/result.html"), "<h1>chart</h1>").unwrap();

        let start = Request {
            version: PROTOCOL_VERSION,
            id: "provider-start".into(),
            method: "provider.start".into(),
            params: serde_json::json!({"identity": "e2e", "root": shared.display().to_string()}),
        };
        assert!(
            provider_start(&start, &producer_store, Some(&producer_transport), "e2e")
                .await
                .ok
        );

        // The consumer resolves the producer's account handle to its endpoint,
        // then fetches through the local gateway over H3.
        let consumer_dir = temp_dir("artifact-consumer");
        let consumer_store = Arc::new(Mutex::new(Store::load(&consumer_dir).unwrap()));
        let account_id = "producer-acct";
        {
            let mut state = consumer_store.lock().unwrap();
            let mut peer = idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: Some(now_secs()),
                id: account_id.into(),
                identity: "default".into(),
                name: "Producer".into(),
                endpoint_id: Some(producer.endpoint().id().to_string()),
                endpoint_addr: Some(serde_json::to_string(&producer_addr).unwrap()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            };
            ensure_account_alias(&mut peer);
            state.peers.push(peer);
        }
        let backend = IrohBackend::new(
            &consumer_transport,
            PeerStoreResolver {
                store: Arc::clone(&consumer_store),
                identity: "default".into(),
            },
        )
        .unwrap();
        let handle = idfon_gateway::serve(
            GatewayConfig {
                auth: Some(std::sync::Arc::new(StaticToken::new("tok"))),
                ..GatewayConfig::default()
            },
            backend,
            TokenOnly,
        )
        .await
        .unwrap();

        let account = idfon_core::account_alias(account_id);
        let (status, body) = http_get(
            handle.local_addr(),
            &format!("/{account}/fs/session_1/chart/result.html"),
            "tok",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body, "<h1>chart</h1>");

        producer_store.lock().unwrap().run.providers.remove("e2e");
        accept.abort();
        drop(handle);
        consumer_transport.endpoint().close().await;
        std::fs::remove_dir_all(producer_dir).unwrap();
        std::fs::remove_dir_all(consumer_dir).unwrap();
    }

    #[test]
    fn staging_file_rejects_traversal() {
        let root = PathBuf::from("/tmp/idfon-resource-root");
        assert_eq!(
            staging_file(&root, "default", "session/a.txt"),
            Some(root.join("staging/default/session/a.txt"))
        );
        assert!(staging_file(&root, "default", "../secret").is_none());
        assert!(staging_file(&root, "../default", "a.txt").is_none());
    }

    /// Event numbers keep rising after retention drops the oldest, and
    /// start from the clock: a store that lost its last save never numbers a
    /// new event at or below one an app already read.
    #[test]
    fn event_cursor_keeps_advancing_after_retention_fills() {
        let event = |number: u64| idfon_protocol::Event {
            event_id: format!("event-{number}"),
            cursor: format!("cur_{number:020}"),
            r#type: "test".into(),
            timestamp: "0".into(),
            identity: "default".into(),
            data: serde_json::json!({}),
        };
        let clock = || {
            u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_micros(),
            )
            .unwrap()
        };
        let before = clock();
        let mut events: Records<_> = (1..=EVENT_RETENTION as u64).map(event).collect();
        let first = next_event_number(&events);
        assert!(
            first >= before,
            "from the clock, not 1001: a lost save can't reuse a number"
        );
        events.push(event(first));
        events.remove_range(..1);
        assert_eq!(events.len(), EVENT_RETENTION);
        assert!(next_event_number(&events) > first);
        // A clock set back: still one past the newest.
        let ahead = clock() + 3_600_000_000;
        events.push(event(ahead));
        assert_eq!(next_event_number(&events), ahead + 1);
    }

    #[test]
    fn capability_ticket_issue_and_revoke_persist() {
        let dir = temp_dir("capability-ticket");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let subject = idfon_core::IdentityKey::generate().peer_id();
        let issue = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "issue".into(),
                method: "capability.ticket".into(),
                params: serde_json::json!({"identity":"default", "subject": subject, "capabilities":["message.receive"], "ticket_id":"ticket-1", "expires_at":"2099-01-01T00:00:00Z"}),
            },
            &store,
        );
        assert!(issue.ok);
        let ticket = match issue.body {
            ResponseBody::Success { result, .. } => result["ticket"].clone(),
            ResponseBody::Failure { .. } => panic!("ticket issuance failed"),
        };
        let ticket: idfon_core::CapabilityTicket = serde_json::from_value(ticket).unwrap();
        assert_eq!(ticket.subject(), Some(subject.clone()));
        assert_eq!(ticket.ticket_id(), "ticket-1");
        let revoke = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "revoke".into(),
                method: "capability.ticket.revoke".into(),
                params: serde_json::json!({"identity":"default", "ticket_id":"ticket-1"}),
            },
            &store,
        );
        assert!(revoke.ok);
        assert!(Store::load(&dir)
            .unwrap()
            .revoked_tickets
            .iter()
            .any(|id| id == "ticket-1"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn authenticated_message_is_accepted_and_tampering_rejected() {
        let dir = temp_dir("auth");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let key = idfon_core::IdentityKey::generate();
        let message = idfon_core::sign_message(
            &key,
            "endpoint-a",
            "msg-1",
            idfon_protocol::MessageContent::Text { text: "hello".into() },
            "retry-1",
            None,
        )
        .unwrap();
        let peer_id = key.peer_id();
        let mut state = store.lock().unwrap();
        state.peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: peer_id.clone(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("endpoint-a".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: "default".into(),
            subject: peer_id.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        drop(state);
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "test".into(),
            method: "message.receive".into(),
            params: serde_json::to_value(&message).unwrap(),
        };
        assert!(dispatch(request.clone(), &store).ok);
        assert!(store.lock().unwrap().grants.iter().any(|grant| {
            grant.identity == "default"
                && grant.subject == peer_id
                && grant.capability == idfon_protocol::Capability::MessageSend
        }));
        // The event names the sender's key, which apps use to refer to it.
        assert!(store
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|event| { event.r#type == "message.received" && event.data["idempotency_key"] == "retry-1" }));

        let mut tampered = message;
        tampered.content = idfon_protocol::MessageContent::Text { text: "changed".into() };
        let response = dispatch(
            Request {
                params: serde_json::to_value(tampered).unwrap(),
                ..request
            },
            &store,
        );
        assert!(matches!(
            response.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::Unauthorized,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A signed `message.receive` for the contact-request tests.
    fn signed_text(
        key: &idfon_core::IdentityKey,
        message_id: &str,
        text: &str,
        idempotency_key: &str,
        conversation: Option<&str>,
    ) -> Request {
        let message = idfon_core::sign_message(
            key,
            endpoint_of(key).to_string(),
            message_id,
            idfon_protocol::MessageContent::Text { text: text.into() },
            idempotency_key,
            conversation.map(str::to_owned),
        )
        .unwrap();
        let mut params = serde_json::to_value(&message).unwrap();
        params["identity"] = "default".into();
        Request {
            version: PROTOCOL_VERSION,
            id: message_id.into(),
            method: "message.receive".into(),
            params,
        }
    }

    /// The test sender's endpoint id (derived from its key: a single-key
    /// node, such as an agent holder, whose key is its endpoint).
    fn endpoint_of(key: &idfon_core::IdentityKey) -> iroh::EndpointId {
        iroh::SecretKey::from_bytes(&key.to_bytes()).public()
    }

    /// `key`'s signed device set naming `endpoints` (a `d1.` token).
    fn device_set(key: &idfon_core::IdentityKey, endpoints: &[String]) -> String {
        idfon_core::devices::DeviceSet::sign(key, idfon_core::devices::next_version(None), endpoints)
            .unwrap()
            .encode()
    }

    /// A message `key` signed as sent from `endpoint`, as the transport
    /// hands it over from a connection with `remote`, bringing `set`.
    fn from_device(
        key: &idfon_core::IdentityKey,
        endpoint: &str,
        remote: &str,
        set: Option<&str>,
        message_id: &str,
    ) -> Request {
        let mut message = idfon_core::sign_message(
            key,
            endpoint,
            message_id,
            idfon_protocol::MessageContent::Text { text: "hi".into() },
            message_id,
            None,
        )
        .unwrap();
        message.device_set = set.map(str::to_owned);
        let mut params = serde_json::to_value(&message).unwrap();
        params["identity"] = "default".into();
        params[REMOTE_ID_PARAM] = remote.into();
        Request {
            version: PROTOCOL_VERSION,
            id: message_id.into(),
            method: "message.receive".into(),
            params,
        }
    }

    fn chat_grant(store: &Arc<Mutex<Store>>, subject: &str) {
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: "default".into(),
            subject: subject.into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
    }

    /// Security invariant (AGENTS.md "A contact's endpoints come only from
    /// its signed device set"): a direct message counts only from an
    /// endpoint its signer's newest set names; a newer set moves the
    /// contact; an older one, a replay from another endpoint, a forged set
    /// and the bare account key (once a set is known) are refused.
    #[test]
    fn a_contact_speaks_only_from_the_devices_its_key_signed() {
        let dir = temp_dir("device-set-receive");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let ana = idfon_core::IdentityKey::generate();
        let mallory = idfon_core::IdentityKey::generate();
        let endpoint = || idfon_core::IdentityKey::generate().peer_id();
        let (phone, new_phone, mallory_endpoint) = (endpoint(), endpoint(), endpoint());
        let sign = |key: &idfon_core::IdentityKey, version: u64, endpoints: &[String]| {
            idfon_core::devices::DeviceSet::sign(key, version, endpoints)
                .unwrap()
                .encode()
        };
        let first = sign(&ana, 100, std::slice::from_ref(&phone));
        let added = rpc_call(
            &store,
            "peer.add",
            serde_json::json!({"id": ana.peer_id(), "name": "Ana", "endpoint_id": phone, "device_set": first}),
        );
        assert!(added.ok, "{added:?}");
        chat_grant(&store, &ana.peer_id());
        let receive = |request: Request| dispatch(request, &store);

        let delivered = receive(from_device(&ana, &phone, &phone, Some(&first), "m1"));
        assert!(delivered.ok, "{delivered:?}");
        let received = events_of(&store, "message.received");
        assert_eq!(
            received.last().unwrap()["endpoint_id"],
            phone.as_str(),
            "the event names her device"
        );

        for (name, request) in [
            (
                "replayed from another endpoint",
                from_device(&ana, &phone, &mallory_endpoint, Some(&first), "m2"),
            ),
            (
                "an endpoint she never signed",
                from_device(&ana, &mallory_endpoint, &mallory_endpoint, None, "m3"),
            ),
            (
                "her bare account key, once a set is known",
                from_device(&ana, &ana.peer_id(), &ana.peer_id(), None, "m4"),
            ),
            (
                "a set Mallory signed",
                from_device(
                    &ana,
                    &mallory_endpoint,
                    &mallory_endpoint,
                    Some(&sign(&mallory, 200, std::slice::from_ref(&mallory_endpoint))),
                    "m5",
                ),
            ),
        ] {
            assert!(!receive(request).ok, "{name}: refused");
        }

        // Her new phone, with a newer set: delivered, and Ana moves there.
        let second = sign(&ana, 101, std::slice::from_ref(&new_phone));
        assert!(receive(from_device(&ana, &new_phone, &new_phone, Some(&second), "m6")).ok);
        let record = store
            .lock()
            .unwrap()
            .peers
            .iter()
            .find(|peer| peer.id == ana.peer_id())
            .cloned()
            .unwrap();
        assert_eq!(record.endpoint_id.as_deref(), Some(new_phone.as_str()));
        assert!(!record.knows_endpoint(&phone));
        // The old phone, with its older set: cut off.
        assert!(!receive(from_device(&ana, &phone, &phone, Some(&first), "m7")).ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// After a move (a new endpoint key: Transfer to New iPhone leaves the
    /// old one behind), the daemon tells every contact that keeps sets,
    /// once, whether or not they may see the person's presence. The contact
    /// takes the new device in and shows nothing: no event, no chat row, no
    /// contact request. Agent holders (single-key) are never sent it.
    #[test]
    fn a_moved_device_is_announced_and_taken_in_silently() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let settle = || runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(600)));
        let own = |store: &Arc<Mutex<Store>>| {
            let state = store.lock().unwrap();
            let identity = state
                .identities
                .iter()
                .find(|identity| identity.id == DEFAULT_IDENTITY)
                .unwrap();
            (
                identity.public_key.clone().unwrap(),
                identity
                    .endpoint_id
                    .clone()
                    .unwrap_or_else(|| state.endpoint_key(DEFAULT_IDENTITY).unwrap().peer_id()),
                identity.device_set.clone().unwrap(),
                identity.devices_announced,
            )
        };
        let (dir, ben_dir) = (temp_dir("moved-me"), temp_dir("moved-ben"));
        let ben_store = Arc::new(Mutex::new(Store::load(&ben_dir).unwrap()));
        let (ben, ben_phone, ben_set, _) = own(&ben_store);
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (me, old_phone, old_set, told) = own(&store);
        assert_eq!(
            told,
            idfon_core::devices::DeviceSet::decode(&me, &old_set)
                .ok()
                .map(|set| set.version()),
            "a first set has no one to tell"
        );
        // Ben keeps sets; I hide my presence from him. Then an agent holder.
        let added = rpc_call(
            &store,
            "peer.add",
            serde_json::json!({"id": ben, "name": "Ben", "endpoint_id": ben_phone, "device_set": ben_set}),
        );
        assert!(added.ok, "{added:?}");
        let hidden = rpc_call(
            &store,
            "peer.update",
            serde_json::json!({"ref": ben, "visibility": {"presence": false}}),
        );
        assert!(hidden.ok, "{hidden:?}");
        let holder = idfon_core::IdentityKey::generate().peer_id();
        assert!(rpc_call(&store, "peer.add", serde_json::json!({"id": holder, "name": "Helper"})).ok);
        for subject in [&ben, &holder] {
            store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: DEFAULT_IDENTITY.into(),
                subject: subject.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        store.lock().unwrap().save_or_warn();
        // Ben has my card, from my old phone.
        let mine = rpc_call(
            &ben_store,
            "peer.add",
            serde_json::json!({"id": me, "name": "Me", "endpoint_id": old_phone, "device_set": old_set}),
        );
        assert!(mine.ok, "{mine:?}");
        chat_grant(&ben_store, &me);

        // The move: my profile without its endpoint key.
        drop(store);
        std::fs::remove_file(dir.join("endpoint-default.key")).unwrap();
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (_, new_phone, new_set, _) = own(&store);
        assert_ne!(new_phone, old_phone);
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        announce_devices(&store, &transport);
        settle();
        let sent = fake.take_sent_to();
        assert_eq!(sent.len(), 1, "Ben only, not the holder: {sent:?}");
        let (_, envelope) = &sent[0];
        let idfon_protocol::MessageContent::Text { text } = &envelope.content;
        assert_eq!(text, devices::ANNOUNCEMENT);
        assert_eq!(envelope.device_set.as_deref(), Some(new_set.as_str()));
        // Told once: a restart sends nothing more.
        announce_devices(&store, &transport);
        settle();
        assert!(fake.take_sent_to().is_empty(), "announced once");

        // Ben's daemon takes it from my new phone: I move, nothing shows.
        let mut params = serde_json::to_value(envelope).unwrap();
        params["identity"] = DEFAULT_IDENTITY.into();
        params[REMOTE_ID_PARAM] = new_phone.clone().into();
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "announce".into(),
            method: "message.receive".into(),
            params,
        };
        let received = dispatch(request, &ben_store);
        assert!(received.ok, "{received:?}");
        {
            let state = ben_store.lock().unwrap();
            let record = state.peers.iter().find(|peer| peer.id == me).unwrap();
            assert_eq!(record.endpoint_id.as_deref(), Some(new_phone.as_str()), "I moved");
            assert!(!record.knows_endpoint(&old_phone));
            assert!(state.received.is_empty(), "no chat row");
            assert!(state.contact_requests.is_empty(), "no contact request");
        }
        assert!(events_of(&ben_store, "message.received").is_empty(), "no event");

        // From a stranger, it is no contact request either.
        let stranger = idfon_core::IdentityKey::generate();
        let from_stranger = |text: &str, id: &str| {
            let message = idfon_core::sign_message(
                &stranger,
                stranger.peer_id(),
                id,
                idfon_protocol::MessageContent::Text { text: text.into() },
                id,
                None,
            )
            .unwrap();
            let mut params = serde_json::to_value(&message).unwrap();
            params["identity"] = DEFAULT_IDENTITY.into();
            params[REMOTE_ID_PARAM] = stranger.peer_id().into();
            Request {
                version: PROTOCOL_VERSION,
                id: id.into(),
                method: "message.receive".into(),
                params,
            }
        };
        assert!(dispatch(from_stranger(devices::ANNOUNCEMENT, "s1"), &ben_store).ok);
        assert!(ben_store.lock().unwrap().contact_requests.is_empty());
        // Once blocked, refused as their messages are: the same answer.
        ben_store.lock().unwrap().blocked_senders.push(BlockedSender {
            identity: DEFAULT_IDENTITY.into(),
            peer_id: stranger.peer_id(),
            blocked_at: "0".into(),
        });
        let announcement = dispatch(from_stranger(devices::ANNOUNCEMENT, "s2"), &ben_store);
        let message = dispatch(from_stranger("hi", "s3"), &ben_store);
        assert!(!announcement.ok, "{announcement:?}");
        assert_eq!(
            serde_json::to_value(&announcement.body).unwrap()["error"],
            serde_json::to_value(&message.body).unwrap()["error"],
            "a blocked sender's announcement is refused like their messages"
        );
        assert!(ben_store.lock().unwrap().contact_requests.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(ben_dir).unwrap();
    }

    /// `message.send` as the apps call it, through the given transport.
    fn send_text(
        store: &Arc<Mutex<Store>>,
        transport: &Arc<TransportMode>,
        to: &str,
        text: &str,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut params = serde_json::json!({"to": to, "text": text, "idempotency_key": text});
        for (key, value) in extra.as_object().unwrap() {
            params[key] = value.clone();
        }
        let request = Request {
            version: PROTOCOL_VERSION,
            id: text.into(),
            method: "message.send".into(),
            params,
        };
        match send_message(&request, store, Some(transport)).body {
            ResponseBody::Success { result, .. } => result,
            ResponseBody::Failure { error, .. } => panic!("message.send failed: {}", error.message),
        }
    }

    fn operation_status(store: &Arc<Mutex<Store>>, operation_id: &str) -> idfon_protocol::OperationStatus {
        let state = store.lock().unwrap();
        state
            .operations
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .map(|operation| operation.status.clone())
            .unwrap()
    }

    /// A chat message that waited in the outbox across a move (Transfer to
    /// New iPhone: a new endpoint key, a new signed set) leaves the new
    /// phone with the new set and endpoint, so the contact takes it. Frozen
    /// as it was queued, it carried the old set, and the contact refused it
    /// for good: the message was lost. The receiver's check is unchanged.
    #[test]
    fn a_message_queued_before_a_move_leaves_with_the_new_devices() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let settle = || runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(600)));
        // What `run` does after binding: the identity names its endpoint.
        let bind = |store: &Arc<Mutex<Store>>| {
            let mut state = store.lock().unwrap();
            let endpoint = state.endpoint_key(DEFAULT_IDENTITY).unwrap().peer_id();
            let identity = state
                .identities
                .iter_mut()
                .find(|identity| identity.id == DEFAULT_IDENTITY)
                .unwrap();
            identity.endpoint_id = Some(endpoint.clone());
            (
                identity.public_key.clone().unwrap(),
                endpoint,
                identity.device_set.clone().unwrap(),
            )
        };
        let (dir, ben_dir) = (temp_dir("queued-move-me"), temp_dir("queued-move-ben"));
        let ben_store = Arc::new(Mutex::new(Store::load(&ben_dir).unwrap()));
        let (ben, ben_phone, ben_set) = bind(&ben_store);
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (me, old_phone, old_set) = bind(&store);
        let added = rpc_call(
            &store,
            "peer.add",
            serde_json::json!({"id": ben, "name": "Ben", "endpoint_id": ben_phone, "device_set": ben_set}),
        );
        assert!(added.ok, "{added:?}");
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: DEFAULT_IDENTITY.into(),
            subject: ben.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        let mine = rpc_call(
            &ben_store,
            "peer.add",
            serde_json::json!({"id": me, "name": "Me", "endpoint_id": old_phone, "device_set": old_set}),
        );
        assert!(mine.ok, "{mine:?}");
        chat_grant(&ben_store, &me);

        // Ben is out of reach: the message waits in the outbox.
        let fake = FakeTransport::default();
        fake.set_mode(idfon_core::transport::FakeMode::Fail);
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        let sent = send_text(
            &store,
            &transport,
            &ben,
            "see you at six",
            serde_json::json!({"durable": true, "retries": 0}),
        );
        let operation_id = sent["operation_id"].as_str().unwrap().to_owned();
        settle();
        assert_eq!(
            operation_status(&store, &operation_id),
            idfon_protocol::OperationStatus::Queued
        );
        let frozen = {
            let state = store.lock().unwrap();
            let operation = state
                .operations
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap();
            operation.outbound.clone().unwrap()
        };

        // The move: my profile on a new phone, without its endpoint key.
        drop(store);
        std::fs::remove_file(dir.join("endpoint-default.key")).unwrap();
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (_, new_phone, new_set) = bind(&store);
        assert_ne!(new_phone, old_phone);
        let receive = |envelope: &idfon_protocol::MessageEnvelope, id: &str| {
            let mut params = serde_json::to_value(envelope).unwrap();
            params["identity"] = DEFAULT_IDENTITY.into();
            params[REMOTE_ID_PARAM] = new_phone.clone().into();
            let request = Request {
                version: PROTOCOL_VERSION,
                id: id.into(),
                method: "message.receive".into(),
                params,
            };
            dispatch(request, &ben_store)
        };
        // What used to leave the new phone: refused, for good.
        let refused = receive(&frozen, "frozen");
        let ResponseBody::Failure { error, .. } = &refused.body else {
            panic!("the frozen envelope was taken: {refused:?}")
        };
        assert!(!error.retryable, "{error:?}");

        // Startup on the new phone, Ben back in reach.
        fake.set_mode(idfon_core::transport::FakeMode::Deliver);
        resume_pending_operations(Arc::clone(&store), Arc::clone(&transport));
        settle();
        let sent = fake.take_sent_to();
        let texts: Vec<&str> = sent
            .iter()
            .map(|(_, envelope)| match &envelope.content {
                idfon_protocol::MessageContent::Text { text } => text.as_str(),
            })
            .collect();
        assert_eq!(
            texts.iter().filter(|text| **text == "see you at six").count(),
            1,
            "{texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|text| **text == devices::ANNOUNCEMENT).count(),
            1,
            "the announcement is this start's own send, not resumed too: {texts:?}"
        );
        let (_, resent) = sent
            .iter()
            .find(|(_, envelope)| envelope.message_id == frozen.message_id)
            .unwrap();
        assert_eq!(resent.device_set.as_deref(), Some(new_set.as_str()));
        assert_eq!(resent.sender.endpoint_id, new_phone);
        assert_eq!(resent.idempotency_key, frozen.idempotency_key);
        assert_eq!(
            operation_status(&store, &operation_id),
            idfon_protocol::OperationStatus::Delivered
        );
        // Ben's daemon takes it from the new phone.
        let received = receive(resent, "resent");
        assert!(received.ok, "{received:?}");
        assert_eq!(events_of(&ben_store, "message.received").len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(ben_dir).unwrap();
    }

    /// A message the outbox delivers lets the contact's doorbell ring again
    /// at the next wait, as a first send's delivery does: only the send
    /// worker cleared the spacing, so a contact reached through the outbox
    /// stayed spaced out for ten minutes.
    #[test]
    fn a_delivery_from_the_outbox_lets_the_doorbell_ring_again() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let settle = || runtime.block_on(tokio::time::sleep(Duration::from_millis(600)));
        let dir = temp_dir("outbox-doorbell");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let ana = idfon_core::IdentityKey::generate().peer_id();
        let mut peer = test_peer(&ana, DEFAULT_IDENTITY, "Ana");
        peer.endpoint_id = Some(ana.clone());
        peer.endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(ana.parse().unwrap())).unwrap());
        store.lock().unwrap().peers.push(peer);
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: DEFAULT_IDENTITY.into(),
            subject: ana.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        let fake = FakeTransport::default();
        fake.set_mode(idfon_core::transport::FakeMode::Fail);
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        let sent = send_text(
            &store,
            &transport,
            &ana,
            "are you there",
            serde_json::json!({"durable": true, "retries": 0}),
        );
        let operation_id = sent["operation_id"].as_str().unwrap().to_owned();
        settle();
        // Unreachable: their doorbell rang.
        doorbell::mark_rung(DEFAULT_IDENTITY, &ana);
        assert!(doorbell::spaced(DEFAULT_IDENTITY, &ana));
        fake.set_mode(idfon_core::transport::FakeMode::Deliver);
        assert_eq!(resume_queued(&store, &transport, Some(&ana), None, false, 2), 1);
        settle();
        assert_eq!(
            operation_status(&store, &operation_id),
            idfon_protocol::OperationStatus::Delivered
        );
        assert!(
            !doorbell::spaced(DEFAULT_IDENTITY, &ana),
            "the next wait may ring again"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A call signal to a contact with two devices reaches the second while
    /// the first never answers (a sleeping Mac listed first): the devices
    /// were dialed in turn under one deadline, so the first used it all up
    /// and the phone never rang.
    #[test]
    fn a_call_signal_reaches_the_phone_while_the_mac_sleeps() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("send-two-devices");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let address = |id: &str| serde_json::to_string(&EndpointAddr::new(id.parse().unwrap())).unwrap();
        let ana = idfon_core::IdentityKey::generate().peer_id();
        let mac = idfon_core::IdentityKey::generate().peer_id();
        let phone = idfon_core::IdentityKey::generate().peer_id();
        let mut peer = test_peer(&ana, DEFAULT_IDENTITY, "Ana");
        peer.endpoint_id = Some(mac.clone());
        peer.endpoint_addr = Some(address(&mac));
        peer.devices = vec![idfon_protocol::PeerDevice {
            endpoint_id: phone.clone(),
            endpoint_addr: Some(address(&phone)),
            endpoint_addr_at: None,
            label: None,
            device_class: None,
            capabilities: Vec::new(),
        }];
        store.lock().unwrap().peers.push(peer);
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: DEFAULT_IDENTITY.into(),
            subject: ana.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        let fake = FakeTransport::default();
        fake.set_mode_for(&mac, idfon_core::transport::FakeMode::Stall);
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        let sent = send_text(
            &store,
            &transport,
            &ana,
            "IDFON-LIVE/1 start",
            serde_json::json!({"retries": 2, "deadline_ms": 3000, "delivery": {"mode": "all"}}),
        );
        let operation_id = sent["operation_id"].as_str().unwrap().to_owned();
        let started = std::time::Instant::now();
        let mut reached = Vec::new();
        while reached.is_empty() && started.elapsed() < Duration::from_secs(1) {
            runtime.block_on(tokio::time::sleep(Duration::from_millis(20)));
            reached = fake.take_sent_to();
        }
        assert_eq!(
            reached.iter().map(|(device, _)| device.as_str()).collect::<Vec<_>>(),
            [phone.as_str()],
            "the phone has it well before the deadline"
        );
        // `all` waits out the Mac until the deadline; the phone's ack counts.
        loop {
            let status = operation_status(&store, &operation_id);
            if !matches!(
                status,
                idfon_protocol::OperationStatus::Queued | idfon_protocol::OperationStatus::Transmitting
            ) {
                assert_eq!(status, idfon_protocol::OperationStatus::Delivered);
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "still {status:?}");
            runtime.block_on(tokio::time::sleep(Duration::from_millis(50)));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A send that is not durable (a call signal) ends `expired` at its
    /// deadline: no attempt starts past it, and one that hangs is cut off
    /// there. Its retries used to run for minutes, so a call's start could
    /// land long after the caller hung up.
    #[test]
    fn a_call_signal_stops_trying_at_its_deadline() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("send-deadline");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let ana = idfon_core::IdentityKey::generate().peer_id();
        let mut peer = test_peer(&ana, DEFAULT_IDENTITY, "Ana");
        peer.endpoint_id = Some(ana.clone());
        peer.endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(ana.parse().unwrap())).unwrap());
        store.lock().unwrap().peers.push(peer);
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: DEFAULT_IDENTITY.into(),
            subject: ana.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        let wait_for_end = |operation_id: &str| {
            let started = std::time::Instant::now();
            loop {
                let status = operation_status(&store, operation_id);
                if !matches!(
                    status,
                    idfon_protocol::OperationStatus::Queued | idfon_protocol::OperationStatus::Transmitting
                ) {
                    return (status, started.elapsed());
                }
                assert!(started.elapsed() < Duration::from_secs(20), "still {status:?}");
                runtime.block_on(tokio::time::sleep(Duration::from_millis(20)));
            }
        };

        // Unreachable: the retries' pauses (0.5 s, 1 s, 2 s, 4 s) stop at the
        // deadline rather than running out after 7.5 s.
        fake.set_mode(idfon_core::transport::FakeMode::Fail);
        let sent = send_text(
            &store,
            &transport,
            &ana,
            "IDFON-LIVE/1 start",
            serde_json::json!({"retries": 4, "deadline_ms": 1200}),
        );
        let (status, took) = wait_for_end(sent["operation_id"].as_str().unwrap());
        assert_eq!(status, idfon_protocol::OperationStatus::Expired);
        assert!(took < Duration::from_secs(2), "took {took:?}");
        assert_eq!(fake.attempts(), 2, "no attempt starts past the deadline");

        // A dial that hangs is cut off at the deadline.
        fake.set_mode(idfon_core::transport::FakeMode::Stall);
        let sent = send_text(
            &store,
            &transport,
            &ana,
            "IDFON-LIVE/1 stop",
            serde_json::json!({"retries": 4, "deadline_ms": 300}),
        );
        let (status, took) = wait_for_end(sent["operation_id"].as_str().unwrap());
        assert_eq!(status, idfon_protocol::OperationStatus::Expired);
        assert!(took < Duration::from_secs(2), "took {took:?}");
        assert_eq!(fake.attempts(), 3);

        // Durable sends have no deadline: undelivered, they wait in the outbox.
        fake.set_mode(idfon_core::transport::FakeMode::Fail);
        let sent = send_text(
            &store,
            &transport,
            &ana,
            "chat",
            serde_json::json!({"retries": 0, "durable": true, "deadline_ms": 0}),
        );
        runtime.block_on(tokio::time::sleep(Duration::from_millis(600)));
        assert_eq!(
            operation_status(&store, sent["operation_id"].as_str().unwrap()),
            idfon_protocol::OperationStatus::Queued
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Security invariant: a card (or a `peer.add`) naming an endpoint its
    /// account didn't sign is refused, so no one can point Ana's messages
    /// at Mallory's endpoint. A card's set comes back out with it.
    #[test]
    fn a_card_naming_an_endpoint_its_account_did_not_sign_is_refused() {
        let dir = temp_dir("device-set-card");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let ana = idfon_core::IdentityKey::generate();
        let mallory = idfon_core::IdentityKey::generate();
        let phone = idfon_core::IdentityKey::generate().peer_id();
        let mallory_endpoint = idfon_core::IdentityKey::generate().peer_id();
        let card = |endpoint: &str, set: Option<String>| {
            let address = EndpointAddr::new(endpoint.parse().unwrap());
            serde_json::to_value(idfon_protocol::ContactTicket {
                version: 1,
                account_id: ana.peer_id(),
                endpoint_id: endpoint.into(),
                endpoint_addr: serde_json::to_string(&address).unwrap(),
                label: Some("Ana".into()),
                device_class: None,
                capabilities: Vec::new(),
                share: None,
                device_set: set,
            })
            .unwrap()
        };
        let ana_set = device_set(&ana, std::slice::from_ref(&phone));
        let mallory_set = device_set(&mallory, std::slice::from_ref(&mallory_endpoint));
        for (name, ticket) in [
            (
                "Ana's set, Mallory's endpoint",
                card(&mallory_endpoint, Some(ana_set.clone())),
            ),
            ("a set Mallory signed", card(&mallory_endpoint, Some(mallory_set))),
            ("no set", card(&mallory_endpoint, None)),
            ("her endpoint, no set", card(&phone, None)),
        ] {
            let response = rpc_call(&store, "peer.add", serde_json::json!({"contact_ticket": ticket}));
            assert!(!response.ok, "{name}: refused");
        }
        assert!(store.lock().unwrap().peers.is_empty());
        let added = rpc_call(
            &store,
            "peer.add",
            serde_json::json!({"contact_ticket": card(&phone, Some(ana_set.clone()))}),
        );
        assert!(added.ok, "{added:?}");
        assert_eq!(result_of(&added)["peer"]["device_set"], ana_set.as_str());
        // Edits keep to her signed devices.
        let moved = rpc_call(
            &store,
            "peer.update",
            serde_json::json!({"ref": "Ana", "endpoint_id": mallory_endpoint}),
        );
        assert!(!moved.ok, "an edit can't point her at Mallory");
        let renamed = rpc_call(
            &store,
            "peer.update",
            serde_json::json!({"ref": "Ana", "name": "Ana B"}),
        );
        assert!(renamed.ok, "{renamed:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `peer.add`'s params for a card: `account`'s, on `endpoint`, dialed at
    /// `address`'s endpoint, with its device set.
    fn card(name: &str, account: &str, endpoint: &str, address: &str, set: Option<&str>) -> serde_json::Value {
        let address = EndpointAddr::new(address.parse().unwrap());
        serde_json::json!({"contact_ticket": idfon_protocol::ContactTicket {
            version: 1,
            account_id: account.into(),
            endpoint_id: endpoint.into(),
            endpoint_addr: serde_json::to_string(&address).unwrap(),
            label: Some(name.into()),
            device_class: None,
            capabilities: Vec::new(),
            share: None,
            device_set: set.map(str::to_owned),
        }})
    }

    /// A device set is its signer's claim: a contact whose set names another
    /// contact's account id as one of her devices must not take what is meant
    /// for that contact. The other one here is an agent, whose account id is
    /// its own endpoint id (the ordinary single-key contact), so nothing but
    /// the lookup order tells the two apart.
    #[test]
    fn a_contact_cannot_claim_another_contacts_id_as_her_endpoint() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("claimed-id");
        let agent = idfon_core::IdentityKey::generate().peer_id();
        let mallory = idfon_core::IdentityKey::generate();
        let hers = idfon_core::IdentityKey::generate().peer_id();
        let set = device_set(&mallory, &[hers.clone(), agent.clone()]);
        // Mallory first: she was the first match.
        don.rpc(
            "peer.add",
            card("Mallory", &mallory.peer_id(), &hers, &hers, Some(&set)),
        );
        don.rpc("peer.add", card("Agent", &agent, &agent, &agent, None));
        assert!(don.peer(&mallory.peer_id()).knows_endpoint(&agent), "she does claim it");
        for id in [&mallory.peer_id(), &agent] {
            don.store.lock().unwrap().grants.push(test_grant(id, "message.send"));
        }

        don.rpc(
            "message.send",
            serde_json::json!({"to": agent, "text": "the door code", "idempotency_key": "k1"}),
        );
        let sent = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                don.fake.take_sent_to().into_iter().next()
            })
            .expect("sent");
        assert_eq!(sent.0, agent, "dialed the agent, not Mallory");
        let to: Vec<String> = don
            .store
            .lock()
            .unwrap()
            .operations
            .iter()
            .filter_map(|operation| operation.target.clone())
            .collect();
        assert_eq!(to, std::slice::from_ref(&agent));

        assert_eq!(
            don.rpc("peer.show", serde_json::json!({"ref": agent}))["peer"]["id"],
            agent.as_str()
        );
        let room = don.rpc("room.create", serde_json::json!({"name": "Two", "members": [agent]}));
        assert_eq!(room["room"]["members"], serde_json::json!([agent]));
        don.rpc(
            "access.grant",
            serde_json::json!({"peer": agent, "capability": "message.receive"}),
        );
        assert_eq!(don.store.lock().unwrap().grants.last().unwrap().subject, agent);
        don.rpc("peer.update", serde_json::json!({"ref": agent, "pinned": true}));
        assert!(don.peer(&agent).pinned);
        assert!(!don.peer(&mallory.peer_id()).pinned);
        don.rpc("peer.remove", serde_json::json!({"ref": agent}));
        assert!(
            don.store
                .lock()
                .unwrap()
                .peers
                .iter()
                .any(|peer| peer.id == mallory.peer_id()),
            "only the one named is removed"
        );
    }

    /// The second line: an endpoint that is another contact's identity key (it
    /// has signed a device set, so it never runs an endpoint) or one of yours
    /// is left out of the record that claims it, whichever of the two was
    /// added first and however the claim arrives. The rest of the set stands.
    #[test]
    fn a_device_set_naming_another_identitys_key_does_not_use_it() {
        let ben = idfon_core::IdentityKey::generate();
        let phone = idfon_core::IdentityKey::generate().peer_id();
        let bens = card(
            "Ben",
            &ben.peer_id(),
            &phone,
            &phone,
            Some(&device_set(&ben, std::slice::from_ref(&phone))),
        );
        let hers = idfon_core::IdentityKey::generate().peer_id();
        for mallory_first in [true, false] {
            let don = IntroNode::new("claimed-key");
            let mallory = idfon_core::IdentityKey::generate();
            let set = device_set(&mallory, &[ben.peer_id(), hers.clone(), don.peer_id.clone()]);
            let add = |card: &serde_json::Value| don.rpc("peer.add", card.clone());
            // Her card's own endpoint is the claimed one.
            let mallorys = card(
                "Mallory",
                &mallory.peer_id(),
                &ben.peer_id(),
                &ben.peer_id(),
                Some(&set),
            );
            if mallory_first {
                add(&mallorys);
                add(&bens);
            } else {
                add(&bens);
                add(&mallorys);
            }
            let record = don.peer(&mallory.peer_id());
            assert_eq!(
                record.endpoint_id.as_deref(),
                Some(hers.as_str()),
                "her own device is what is left"
            );
            assert!(record.devices.is_empty(), "{:?}", record.devices);
            assert_eq!(
                record.device_set.as_deref(),
                Some(set.as_str()),
                "the set still turns older ones away"
            );
            assert_eq!(don.peer(&ben.peer_id()).endpoint_id.as_deref(), Some(phone.as_str()));

            // And from a message bringing a newer set.
            let newer = idfon_core::devices::DeviceSet::sign(
                &mallory,
                idfon_core::devices::next_version(None) + 1,
                &[hers.clone(), ben.peer_id()],
            )
            .unwrap()
            .encode();
            don.store
                .lock()
                .unwrap()
                .grants
                .push(test_grant(&mallory.peer_id(), "message.receive"));
            let received = dispatch(from_device(&mallory, &hers, &hers, Some(&newer), "m1"), &don.store);
            assert!(received.ok, "{received:?}");
            let record = don.peer(&mallory.peer_id());
            assert_eq!(record.device_set.as_deref(), Some(newer.as_str()));
            assert!(!record.knows_endpoint(&ben.peer_id()));
        }
    }

    /// A contact whose account id is its endpoint id (an agent, the edge; the
    /// key signs and runs the endpoint) keeps it, also when another contact's
    /// set names it: only a key that has signed a set is known to run none.
    #[test]
    fn a_contact_whose_id_is_its_endpoint_keeps_it() {
        let don = IntroNode::new("single-key");
        let agent = idfon_core::IdentityKey::generate().peer_id();
        let mallory = idfon_core::IdentityKey::generate();
        let set = device_set(&mallory, std::slice::from_ref(&agent));
        don.rpc("peer.add", card("Agent", &agent, &agent, &agent, None));
        don.rpc(
            "peer.add",
            card("Mallory", &mallory.peer_id(), &agent, &agent, Some(&set)),
        );
        let record = don.peer(&agent);
        assert_eq!(record.endpoint_id.as_deref(), Some(agent.as_str()));
        assert_eq!(
            don.rpc("peer.show", serde_json::json!({"ref": agent}))["peer"]["id"],
            agent.as_str()
        );
    }

    /// A card's address is what gets dialed, and nothing signs it. One that is
    /// another endpoint's is refused when a contact is added or edited, and a
    /// stored one (from before the check) is not dialed or passed on.
    #[test]
    fn a_card_with_another_endpoints_address_is_refused() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("card-address");
        let ana = idfon_core::IdentityKey::generate();
        let phone = idfon_core::IdentityKey::generate().peer_id();
        let mallory = idfon_core::IdentityKey::generate().peer_id();
        let set = device_set(&ana, std::slice::from_ref(&phone));
        let forged = card("Ana", &ana.peer_id(), &phone, &mallory, Some(&set));
        assert!(don.error("peer.add", forged).contains("new card"));
        assert!(don.store.lock().unwrap().peers.is_empty());
        don.rpc("peer.add", card("Ana", &ana.peer_id(), &phone, &phone, Some(&set)));
        let address = serde_json::to_string(&EndpointAddr::new(mallory.parse().unwrap())).unwrap();
        don.error(
            "peer.update",
            serde_json::json!({"ref": ana.peer_id(), "endpoint_addr": address}),
        );

        // Her other device, named without its address: not the old one's.
        let tablet = idfon_core::IdentityKey::generate().peer_id();
        let version = idfon_core::devices::next_version(None) + 1;
        let both = idfon_core::devices::DeviceSet::sign(&ana, version, &[phone.clone(), tablet.clone()])
            .unwrap()
            .encode();
        for endpoint in [&tablet, &phone] {
            don.rpc(
                "peer.update",
                serde_json::json!({"ref": ana.peer_id(), "endpoint_id": endpoint, "device_set": both}),
            );
            let record = don.peer(&ana.peer_id());
            assert_eq!(record.endpoint_id.as_ref(), Some(endpoint));
            assert!(record.endpoint_addr.unwrap().contains(endpoint.as_str()));
        }

        don.store.lock().unwrap().peers[0].endpoint_addr = Some(address);
        let record = don.peer(&ana.peer_id());
        let card = peer_card(&record).unwrap();
        assert!(!card.endpoint_addr.contains(&mallory), "not passed on");
        don.store
            .lock()
            .unwrap()
            .grants
            .push(test_grant(&ana.peer_id(), "message.send"));
        don.rpc(
            "message.send",
            serde_json::json!({"to": ana.peer_id(), "text": "hi", "idempotency_key": "k1"}),
        );
        let sent = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                don.fake.take_sent_to().into_iter().next()
            })
            .expect("sent");
        assert_eq!(sent.0, phone, "the endpoint Ana signed for");
    }

    /// Someone's card that points at this device was taken for one of your
    /// own identities' and "paired" back, which replaced the record of your own
    /// linked devices. Refused, and in words. Your own card with a device your
    /// account never signed for would make it one of yours: refused too. Your
    /// own card, added here, changes nothing.
    #[test]
    fn a_card_pointing_at_this_device_is_refused_and_keeps_your_devices() {
        let don = IntroNode::new("own-endpoint-card");
        let laptop = idfon_core::IdentityKey::generate().peer_id();
        let key = don.store.lock().unwrap().identity_key("default").unwrap();
        let both = device_set(&key, &[laptop.clone(), don.endpoint.clone()]);
        don.rpc("peer.add", card("Me", &don.peer_id, &laptop, &laptop, Some(&both)));
        let linked = |step: &str| assert!(don.peer(&don.peer_id).knows_endpoint(&laptop), "{step}");
        linked("the laptop's card, signed by the account");

        let mallory = idfon_core::IdentityKey::generate();
        for (name, account, set) in [
            (
                "signed by her",
                mallory.peer_id(),
                Some(device_set(&mallory, std::slice::from_ref(&don.endpoint))),
            ),
            ("an id that is no key", "someone".to_owned(), None),
        ] {
            let error = don.error(
                "peer.add",
                card("Mallory", &account, &don.endpoint, &don.endpoint, set.as_deref()),
            );
            assert!(error.contains("your own device"), "{name}: {error}");
            linked(name);
        }

        let hers = idfon_core::IdentityKey::generate().peer_id();
        let error = don.error("peer.add", card("Me", &don.peer_id, &hers, &hers, None));
        assert!(error.contains("never signed"), "{error}");
        linked("a card with your id on her device");
        assert!(!don.peer(&don.peer_id).knows_endpoint(&hers));

        let mine = don.store.lock().unwrap().identities[0].device_set.clone();
        don.rpc(
            "peer.add",
            card("Me", &don.peer_id, &don.endpoint, &don.endpoint, mine.as_deref()),
        );
        linked("your own card");
    }

    /// Two contacts may name one endpoint, and the grant may be the second's:
    /// the one without it, stored first, must not decide.
    #[test]
    fn a_grant_counts_for_any_contact_the_endpoint_belongs_to() {
        let don = IntroNode::new("shared-endpoint");
        let shared = idfon_core::IdentityKey::generate().peer_id();
        let first = idfon_core::IdentityKey::generate();
        let second = idfon_core::IdentityKey::generate();
        for (name, key) in [("First", &first), ("Second", &second)] {
            let set = device_set(key, std::slice::from_ref(&shared));
            don.rpc("peer.add", card(name, &key.peer_id(), &shared, &shared, Some(&set)));
        }
        let provider = ProviderState {
            store: Arc::clone(&don.store),
            identity: DEFAULT_IDENTITY.into(),
            peer_id: Some(don.peer_id.clone()),
            root: don.dir.clone(),
        };
        let reads = || authorize_resource_read(&provider, &shared, "/fs/x", None).is_ok();
        let relays = || mcp::inbound_allowed(&don.store, DEFAULT_IDENTITY, &shared);
        assert!(!reads() && !relays(), "no grant, no access");
        for capability in [CAPABILITY_RESOURCE_READ, "mcp.transport"] {
            don.store
                .lock()
                .unwrap()
                .grants
                .push(test_grant(&second.peer_id(), capability));
        }
        assert!(reads(), "resource.read");
        assert!(relays(), "mcp.transport");
    }

    fn rpc_call(store: &Arc<Mutex<Store>>, method: &str, params: serde_json::Value) -> Response {
        dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: method.into(),
                method: method.into(),
                params,
            },
            store,
        )
    }

    fn result_of(response: &Response) -> serde_json::Value {
        match &response.body {
            ResponseBody::Success { result, .. } => result.clone(),
            ResponseBody::Failure { error, .. } => panic!("unexpected failure: {error:?}"),
        }
    }

    /// A standing grant to `subject` under the default identity.
    fn test_grant(subject: &str, capability: &str) -> idfon_protocol::CapabilityGrant {
        idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::new(capability),
            identity: DEFAULT_IDENTITY.into(),
            subject: subject.into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        }
    }

    fn events_of(store: &Arc<Mutex<Store>>, event_type: &str) -> Vec<serde_json::Value> {
        store
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|event| event.r#type == event_type)
            .map(|event| event.data.clone())
            .collect()
    }

    #[test]
    fn unknown_sender_text_becomes_a_contact_request() {
        let dir = temp_dir("request-held");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender = idfon_core::IdentityKey::generate();
        let address = serde_json::to_string(&EndpointAddr::new(endpoint_of(&sender))).unwrap();
        let mut first = signed_text(&sender, "msg-1", "hi, it's me", "k1", None);
        first.params[REMOTE_ADDR_PARAM] = address.clone().into();
        let response = dispatch(first, &store);
        assert!(response.ok, "held, not refused: the sender's outbox marks it delivered");
        assert_eq!(result_of(&response)["status"], "held");
        // An address for some other endpoint is ignored (room gossip passes
        // raw JSON, so the param can't be trusted on its own).
        let mut second = signed_text(&sender, "msg-2", "are you there?", "k2", None);
        let other = idfon_core::IdentityKey::generate();
        second.params[REMOTE_ADDR_PARAM] = serde_json::to_string(&EndpointAddr::new(endpoint_of(&other)))
            .unwrap()
            .into();
        assert!(dispatch(second, &store).ok);
        // A resend of the same key is a duplicate, not a third message.
        assert_eq!(
            result_of(&dispatch(
                signed_text(&sender, "msg-1b", "hi, it's me", "k1", None),
                &store
            ))["status"],
            "duplicate"
        );

        let requests = result_of(&rpc_call(&store, "request.list", serde_json::json!({})))["requests"].clone();
        assert_eq!(requests.as_array().unwrap().len(), 1, "one request per sender");
        let held = &requests[0];
        assert_eq!(held["peer_id"], sender.peer_id());
        assert_eq!(held["endpoint_id"], endpoint_of(&sender).to_string());
        assert_eq!(held["endpoint_addr"], address);
        assert_eq!(held["messages"].as_array().unwrap().len(), 2);
        assert_eq!(held["messages"][1]["text"], "are you there?");
        assert_eq!(held["messages"][1]["idempotency_key"], "k2");

        let events = events_of(&store, "contact.request");
        assert_eq!(events.len(), 2, "one event per held message");
        assert_eq!(events[0]["request_id"], held["request_id"]);
        assert_eq!(events[0]["text"], "hi, it's me");
        assert_eq!(events[0]["idempotency_key"], "k1");
        assert!(events_of(&store, "message.received").is_empty());
        assert!(store.lock().unwrap().peers.is_empty(), "nothing is auto-accepted");

        // Persisted with the rest of the state.
        drop(store);
        let reloaded = Store::load(&dir).unwrap();
        assert_eq!(reloaded.contact_requests.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accepting_a_request_delivers_it_and_later_messages_pass() {
        let dir = temp_dir("request-accept");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender = idfon_core::IdentityKey::generate();
        assert!(dispatch(signed_text(&sender, "msg-1", "hello", "k1", None), &store).ok);
        let request_id = events_of(&store, "contact.request")[0]["request_id"].clone();

        let response = rpc_call(
            &store,
            "request.accept",
            serde_json::json!({"request_id": request_id, "name": "Sam"}),
        );
        let peer = result_of(&response)["peer"].clone();
        assert_eq!(peer["id"], sender.peer_id());
        assert_eq!(peer["name"], "Sam");
        assert_eq!(peer["endpoint_id"], endpoint_of(&sender).to_string());
        // No address from a connection: dialed by id (discovery).
        let address: EndpointAddr = serde_json::from_str(peer["endpoint_addr"].as_str().unwrap()).unwrap();
        assert_eq!(address.id, endpoint_of(&sender));

        let received = events_of(&store, "message.received");
        assert_eq!(received.len(), 1);
        assert_eq!(received[0]["text"], "hello");
        assert_eq!(received[0]["idempotency_key"], "k1");
        assert_eq!(received[0]["peer_id"], sender.peer_id());
        assert!(
            result_of(&rpc_call(&store, "request.list", serde_json::json!({})))["requests"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        for capability in [
            idfon_protocol::Capability::MessageSend,
            idfon_protocol::Capability::MessageReceive,
        ] {
            assert!(has_grant(
                &store.lock().unwrap(),
                "default",
                &sender.peer_id(),
                &capability
            ));
        }

        // Later messages pass directly, and a resend of the held one is a duplicate.
        let later = dispatch(signed_text(&sender, "msg-2", "thanks", "k2", None), &store);
        assert_eq!(result_of(&later)["status"], "delivered");
        assert_eq!(events_of(&store, "message.received").len(), 2);
        assert_eq!(
            result_of(&dispatch(signed_text(&sender, "msg-1", "hello", "k1", None), &store))["status"],
            "duplicate"
        );
        assert!(events_of(&store, "contact.request").len() == 1);

        // Accepted beside a grant that ran out: a contact all the same.
        let guest = idfon_core::IdentityKey::generate();
        let mut lapsed = test_grant(&guest.peer_id(), "message.send");
        lapsed.expires_at = Some("1".into());
        store.lock().unwrap().grants.push(lapsed);
        assert!(dispatch(signed_text(&guest, "msg-g", "hello", "kg", None), &store).ok);
        let request_id = events_of(&store, "contact.request")[1]["request_id"].clone();
        rpc_call(
            &store,
            "request.accept",
            serde_json::json!({"request_id": request_id, "name": "Guest"}),
        );
        assert!(has_grant(
            &store.lock().unwrap(),
            "default",
            &guest.peer_id(),
            &idfon_protocol::Capability::MessageSend
        ));

        // Unnamed accepts get a short id.
        let other = idfon_core::IdentityKey::generate();
        assert!(dispatch(signed_text(&other, "msg-3", "hey", "k3", None), &store).ok);
        let request_id = events_of(&store, "contact.request")[2]["request_id"].clone();
        let peer = result_of(&rpc_call(
            &store,
            "request.accept",
            serde_json::json!({"request_id": request_id}),
        ))["peer"]
            .clone();
        assert!(other.peer_id().starts_with(peer["name"].as_str().unwrap()));
        assert!(peer["name"].as_str().unwrap().len() < other.peer_id().len());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accepting_with_a_conversation_admits_only_that_conversation() {
        let dir = temp_dir("request-scoped");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let joiner = idfon_core::IdentityKey::generate();
        assert!(dispatch(signed_text(&joiner, "msg-1", "joining", "k1", Some("room-1")), &store).ok);
        assert!(dispatch(signed_text(&joiner, "msg-2", "and a DM", "k2", None), &store).ok);
        let request_id = events_of(&store, "contact.request")[0]["request_id"].clone();
        assert_eq!(events_of(&store, "contact.request")[0]["conversation"], "room-1");

        assert!(
            rpc_call(
                &store,
                "request.accept",
                serde_json::json!({"request_id": request_id, "conversation": "room-1"}),
            )
            .ok
        );
        let received = events_of(&store, "message.received");
        assert_eq!(received.len(), 1, "only the room message is delivered");
        assert_eq!(received[0]["conversation"], "room-1");
        {
            let state = store.lock().unwrap();
            let receive = idfon_protocol::Capability::MessageReceive;
            assert!(has_grant_for_conversation(
                &state,
                "default",
                &joiner.peer_id(),
                &receive,
                Some("room-1")
            ));
            assert!(!has_grant_for_conversation(
                &state,
                "default",
                &joiner.peer_id(),
                &receive,
                None
            ));
            assert!(!has_grant_for_conversation(
                &state,
                "default",
                &joiner.peer_id(),
                &receive,
                Some("room-2")
            ));
        }
        assert!(
            dispatch(
                signed_text(&joiner, "msg-3", "in the room", "k3", Some("room-1")),
                &store
            )
            .ok
        );
        let outside = dispatch(signed_text(&joiner, "msg-4", "elsewhere", "k4", None), &store);
        assert!(matches!(
            outside.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::CapabilityDenied,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn declining_with_block_refuses_later_messages() {
        let dir = temp_dir("request-block");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender = idfon_core::IdentityKey::generate();
        assert!(dispatch(signed_text(&sender, "msg-1", "buy now", "k1", None), &store).ok);
        let request_id = events_of(&store, "contact.request")[0]["request_id"].clone();
        let declined = rpc_call(
            &store,
            "request.decline",
            serde_json::json!({"request_id": request_id, "block": true}),
        );
        assert_eq!(result_of(&declined)["blocked"], true);

        let refused = dispatch(signed_text(&sender, "msg-2", "buy now!!", "k2", None), &store);
        assert!(matches!(
            refused.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::Unauthorized,
                    ..
                },
                ..
            }
        ));
        assert!(store.lock().unwrap().contact_requests.is_empty());
        assert_eq!(
            events_of(&store, "contact.request").len(),
            1,
            "no request for a blocked sender"
        );
        // Blocks persist.
        assert_eq!(Store::load(&dir).unwrap().blocked_senders.len(), 1);

        let unblocked = rpc_call(
            &store,
            "request.unblock",
            serde_json::json!({"peer_id": sender.peer_id()}),
        );
        assert_eq!(result_of(&unblocked)["unblocked"], true);
        assert!(dispatch(signed_text(&sender, "msg-3", "sorry", "k3", None), &store).ok);
        assert_eq!(store.lock().unwrap().contact_requests.len(), 1);

        // A plain decline drops the request without blocking.
        let request_id = store.lock().unwrap().contact_requests[0].request_id.clone();
        assert!(rpc_call(&store, "request.decline", serde_json::json!({"request_id": request_id})).ok);
        assert!(store.lock().unwrap().blocked_senders.is_empty());
        assert!(dispatch(signed_text(&sender, "msg-4", "again", "k4", None), &store).ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn files_and_envelopes_from_unknown_senders_are_refused() {
        let dir = temp_dir("request-file");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender = idfon_core::IdentityKey::generate();
        for (index, text) in [
            "IDFON-FILE/1\nname=photo.png\nticket=t",
            "IDFON-TYPING/1\nstate=on",
            "IDFON-UI-ACTION/1\ncard=c\naction=a",
        ]
        .into_iter()
        .enumerate()
        {
            let response = dispatch(
                signed_text(&sender, &format!("msg-{index}"), text, &format!("k{index}"), None),
                &store,
            );
            assert!(
                matches!(
                    response.body,
                    ResponseBody::Failure {
                        error: ApiError {
                            code: ErrorCode::Unauthorized,
                            ..
                        },
                        ..
                    }
                ),
                "{text}"
            );
        }
        assert!(store.lock().unwrap().contact_requests.is_empty());
        assert!(!has_envelope("IDFON is great"));
        assert!(!has_envelope("IDFON-FILE/one"));
        assert!(has_envelope("hi\nIDFON-FILE/1\nticket=x"));
        assert!(has_envelope("hi\r\n IDFON-CARD/1 \r\n"));
        assert!(has_envelope("hi IDFON-FILE/1\nticket=x"));
        assert!(!has_envelope("we use IDFON-FILE/1 for files"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The name, mentions and link preview that come after a first message's
    /// text are held with it: refusing them turned away everyone who wrote
    /// from your card. They excuse nothing else: not themselves as the whole
    /// message, and not another envelope after them.
    #[test]
    fn a_first_message_is_held_with_its_name_mentions_and_link_preview() {
        let name = "IDFON-FROM/1\nname=TWF5YQ==";
        let mention = "IDFON-MENTION/1\npayload=W10=";
        let link = "IDFON-LINK/1\nurl=https://example.com/a\ntitle=QQ==";
        let file = "IDFON-FILE/1\nname=photo.png\nticket=t";
        let held = |text: &str| {
            let dir = temp_dir("request-trailers");
            let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
            let sender = idfon_core::IdentityKey::generate();
            let ok = dispatch(signed_text(&sender, "msg", text, "key", None), &store).ok;
            let texts: Vec<String> =
                store
                    .lock()
                    .unwrap()
                    .contact_requests
                    .iter()
                    .fold(Vec::new(), |mut all, request| {
                        all.extend(request.messages.iter().map(|message| message.text.clone()));
                        all
                    });
            std::fs::remove_dir_all(dir).unwrap();
            assert_eq!(
                texts,
                if ok { vec![text.to_owned()] } else { Vec::new() },
                "held whole or not at all"
            );
            ok
        };
        for trailer in [name, mention, link] {
            assert!(held(&format!("hi\n{trailer}")), "{trailer}");
            assert!(!held(trailer), "nothing but {trailer}");
            assert!(!held(&format!("hi {trailer}")), "on the first line: {trailer}");
            assert!(!held(&format!("hi\n{trailer}\n{file}")), "a file after {trailer}");
        }
        assert!(
            held(&format!("hi\n{mention}\n{link}\n{name}")),
            "as the iPhone app writes them"
        );
        assert!(
            !held(&format!("hi\n{}", name.replace("FROM/1", "FROM/2"))),
            "only the ones known here"
        );
    }

    #[test]
    fn contact_request_bounds_hold() {
        let dir = temp_dir("request-caps");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender = idfon_core::IdentityKey::generate();
        let too_long = "x".repeat(MAX_REQUEST_TEXT_BYTES + 1);
        assert!(!dispatch(signed_text(&sender, "msg-long", &too_long, "k-long", None), &store).ok);
        let at_limit = "x".repeat(MAX_REQUEST_TEXT_BYTES);
        assert!(dispatch(signed_text(&sender, "msg-limit", &at_limit, "k-limit", None), &store).ok);
        for index in 1..MAX_REQUEST_MESSAGES {
            assert!(
                dispatch(
                    signed_text(&sender, &format!("msg-{index}"), "more", &format!("k{index}"), None),
                    &store
                )
                .ok
            );
        }
        let over = dispatch(signed_text(&sender, "msg-over", "one more", "k-over", None), &store);
        assert!(!over.ok, "at most {MAX_REQUEST_MESSAGES} messages per sender");
        assert_eq!(
            store.lock().unwrap().contact_requests[0].messages.len(),
            MAX_REQUEST_MESSAGES
        );

        // More senders than the cap: the oldest request is dropped.
        let first_id = store.lock().unwrap().contact_requests[0].request_id.clone();
        for index in 0..MAX_REQUEST_SENDERS {
            let other = idfon_core::IdentityKey::generate();
            assert!(dispatch(signed_text(&other, &format!("m-{index}"), "hi", "k", None), &store).ok);
        }
        let state = store.lock().unwrap();
        assert_eq!(state.contact_requests.len(), MAX_REQUEST_SENDERS);
        assert!(!state.contact_requests.iter().any(|held| held.request_id == first_id));
        drop(state);
        // Newest first.
        let requests = result_of(&rpc_call(&store, "request.list", serde_json::json!({})))["requests"].clone();
        assert_eq!(
            requests[0]["messages"][0]["message_id"],
            format!("m-{}", MAX_REQUEST_SENDERS - 1)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A message's ids go into operations, events and the log as they are:
    /// one past the bound is refused before any of that, whoever sent it.
    #[test]
    fn oversized_message_ids_are_refused_for_everyone() {
        let dir = temp_dir("field-caps");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let contact = idfon_core::IdentityKey::generate();
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer(&contact.peer_id(), "default", "Alice"));
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageReceive,
                identity: "default".into(),
                subject: contact.peer_id(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let stranger = idfon_core::IdentityKey::generate();
        let long = "x".repeat(MAX_MESSAGE_FIELD_BYTES + 1);
        let events_before = store.lock().unwrap().events.len();
        for sender in [&contact, &stranger] {
            for request in [
                signed_text(sender, &long, "hi", "k-id", None),
                signed_text(sender, "msg-key", "hi", &long, None),
                signed_text(sender, "msg-conversation", "hi", "k-conversation", Some(&long)),
            ] {
                let response = dispatch(request, &store);
                assert!(matches!(
                    response.body,
                    ResponseBody::Failure {
                        error: ApiError {
                            code: ErrorCode::InvalidRequest,
                            retryable: false,
                            ..
                        },
                        ..
                    }
                ));
            }
            // Unsigned fields are logged for anyone: bounded too.
            let mut traced = signed_text(sender, "msg-trace", "hi", "k-trace", None);
            traced.params["trace"] = long.clone().into();
            assert!(!dispatch(traced, &store).ok);
        }
        {
            let state = store.lock().unwrap();
            assert_eq!(state.events.len(), events_before, "nothing was recorded");
            assert!(state.contact_requests.is_empty(), "nothing was held");
            assert!(state.operations.is_empty());
        }
        // At the bound a message is delivered and held as before.
        let at_limit = "x".repeat(MAX_MESSAGE_FIELD_BYTES);
        assert!(dispatch(signed_text(&contact, "msg-ok", "hi", &at_limit, None), &store).ok);
        assert!(dispatch(signed_text(&stranger, "msg-ok", "hi", &at_limit, None), &store).ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stranger's text is capped, and so is everything sent around it: the
    /// unsigned fields rode along uncapped.
    #[test]
    fn a_strangers_whole_message_is_capped() {
        let dir = temp_dir("request-envelope-cap");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let stranger = idfon_core::IdentityKey::generate();
        let mut padded = signed_text(&stranger, "msg-padded", "hi", "k-padded", None);
        padded.params["context"] = "x".repeat(MAX_REQUEST_ENVELOPE_BYTES).into();
        assert!(!dispatch(padded, &store).ok);
        assert!(store.lock().unwrap().contact_requests.is_empty());

        // An address too long to be a dial address is not kept.
        for (padding, kept) in [(16, true), (MAX_REQUEST_ADDR_BYTES, false)] {
            let sender = idfon_core::IdentityKey::generate();
            let mut request = signed_text(&sender, "msg-addr", "hi", "k-addr", None);
            let mut addr = serde_json::to_value(EndpointAddr::new(endpoint_of(&sender))).unwrap();
            addr["padding"] = "x".repeat(padding).into();
            request.params[REMOTE_ADDR_PARAM] = addr.to_string().into();
            assert!(dispatch(request, &store).ok);
            let state = store.lock().unwrap();
            let held = state.contact_requests.last().unwrap();
            assert_eq!(held.endpoint_addr.is_some(), kept, "padding {padding}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn verified_ticket_bootstraps_grants_without_stored_grants() {
        let dir = temp_dir("ticket-bootstrap");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender_key = idfon_core::IdentityKey::generate();
        let receiver_key = store.lock().unwrap().identity_key("default").unwrap();
        let sender_id = sender_key.peer_id();
        // Cross-daemon pairing: peer exists, but no grants at all.
        store.lock().unwrap().peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: sender_id.clone(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("endpoint-a".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        let ticket = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![
                idfon_protocol::Capability::MessageReceive,
                idfon_protocol::Capability::LiveAudioSubscribe,
            ],
            expires_at: None,
            ticket_id: "tk-bootstrap".into(),
            ..Default::default()
        }
        .issue(&receiver_key)
        .unwrap();
        let message = idfon_core::sign_message_with_ticket(
            &sender_key,
            "endpoint-a",
            "msg-boot",
            idfon_protocol::MessageContent::Text { text: "hello".into() },
            "key-boot",
            None,
            Some(ticket),
        )
        .unwrap();
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "boot".into(),
                method: "message.receive".into(),
                params: serde_json::to_value(&message).unwrap(),
            },
            &store,
        );
        assert!(response.ok, "verified ticket must authorize first delivery");
        let state = store.lock().unwrap();
        for capability in [
            idfon_protocol::Capability::MessageReceive,
            idfon_protocol::Capability::LiveAudioSubscribe,
        ] {
            assert!(
                state.grants.iter().any(|grant| {
                    grant.identity == "default" && grant.subject == sender_id && grant.capability == capability
                }),
                "missing derived grant {capability:?}"
            );
        }
        assert!(
            state.grants.iter().any(|grant| {
                grant.identity == "default"
                    && grant.subject == sender_id
                    && grant.capability == idfon_protocol::Capability::MessageSend
            }),
            "reciprocal reply grant missing"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn endpoint_keyed_record_passes_for_the_signed_identity() {
        let dir = temp_dir("split-identity");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender_key = idfon_core::IdentityKey::generate();
        let receiver_key = store.lock().unwrap().identity_key("default").unwrap();
        let sender_id = sender_key.peer_id();
        let endpoint = idfon_core::IdentityKey::generate().peer_id();
        // Pairing by endpoint ref keys the record on the endpoint id (#56):
        // it can never match `sender.peer_id`, only the sender's endpoint,
        // and only one its signed device set names.
        let mut record = test_peer(&endpoint, "default", "MacApp");
        record.endpoint_id = Some(endpoint.clone());
        store.lock().unwrap().peers.push(record);
        let ticket = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![idfon_protocol::Capability::MessageReceive],
            expires_at: None,
            ticket_id: "tk-split".into(),
            ..Default::default()
        }
        .issue(&receiver_key)
        .unwrap();
        let mut message = idfon_core::sign_message_with_ticket(
            &sender_key,
            endpoint.as_str(),
            "msg-split",
            idfon_protocol::MessageContent::Text { text: "hello".into() },
            "key-split",
            None,
            Some(ticket),
        )
        .unwrap();
        message.device_set = Some(device_set(&sender_key, std::slice::from_ref(&endpoint)));
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "split".into(),
                method: "message.receive".into(),
                params: serde_json::to_value(&message).unwrap(),
            },
            &store,
        );
        assert!(
            response.ok,
            "endpoint-keyed record must accept the signature-verified identity"
        );
        // Attribution stays on the signer, never on the matched record.
        assert!(store.lock().unwrap().grants.iter().any(|grant| {
            grant.identity == "default"
                && grant.subject == sender_id
                && grant.capability == idfon_protocol::Capability::MessageSend
        }));
        assert!(store.lock().unwrap().contact_requests.is_empty());

        // A stranger claiming the same endpoint, with no set of theirs naming
        // it, is not MacApp: their message waits as a contact request.
        let stranger_key = idfon_core::IdentityKey::generate();
        let stranger = idfon_core::sign_message(
            &stranger_key,
            endpoint.as_str(),
            "msg-spoof",
            idfon_protocol::MessageContent::Text { text: "spoof".into() },
            "key-spoof",
            None,
        )
        .unwrap();
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "spoof".into(),
                method: "message.receive".into(),
                params: serde_json::to_value(stranger).unwrap(),
            },
            &store,
        );
        assert!(response.ok, "held as a request");
        let state = store.lock().unwrap();
        assert!(
            state
                .contact_requests
                .iter()
                .any(|held| held.peer_id == stranger_key.peer_id()),
            "an unvouched signer must not pass on the endpoint claim"
        );
        assert!(!state.grants.iter().any(|grant| grant.subject == stranger_key.peer_id()));
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signer_match_survives_endpoint_drift() {
        // A lost endpoint key silently falls back to the identity key, so the
        // sender's endpoint claim stops matching the record's known endpoint
        // (the fourth #56 bite: the wake-on-call E2E invite died at the gate
        // as "unknown peer" despite an exact signer match). The signature is
        // the authentication; the endpoint claim must not veto it.
        let dir = temp_dir("endpoint-drift");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender_key = idfon_core::IdentityKey::generate();
        let receiver_key = store.lock().unwrap().identity_key("default").unwrap();
        let sender_id = sender_key.peer_id();
        store.lock().unwrap().peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: sender_id.clone(),
            identity: "default".into(),
            name: "MacApp".into(),
            endpoint_id: Some("endpoint-a".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        let ticket = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![idfon_protocol::Capability::MessageReceive],
            expires_at: None,
            ticket_id: "tk-drift".into(),
            ..Default::default()
        }
        .issue(&receiver_key)
        .unwrap();
        let message = idfon_core::sign_message_with_ticket(
            &sender_key,
            "endpoint-b", // drifted claim: not the record's endpoint
            "msg-drift",
            idfon_protocol::MessageContent::Text { text: "hello".into() },
            "key-drift",
            None,
            Some(ticket),
        )
        .unwrap();
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "drift".into(),
                method: "message.receive".into(),
                params: serde_json::to_value(message).unwrap(),
            },
            &store,
        );
        assert!(
            response.ok,
            "an exact signer match must not be vetoed by a drifted endpoint claim"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capability_ticket_scope_expiry_and_issuer_are_enforced() {
        let dir = temp_dir("capability-policy");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let sender_key = idfon_core::IdentityKey::generate();
        let receiver_key = store.lock().unwrap().identity_key("default").unwrap();
        let sender_id = sender_key.peer_id();
        let mut state = store.lock().unwrap();
        state.peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: sender_id.clone(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("endpoint-a".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: "default".into(),
            subject: sender_id.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        drop(state);
        let rejected = |ticket: idfon_core::CapabilityTicket, message_id: &str| {
            let message = idfon_core::sign_message_with_ticket(
                &sender_key,
                "endpoint-a",
                message_id,
                idfon_protocol::MessageContent::Text { text: "hello".into() },
                message_id,
                None,
                Some(ticket),
            )
            .unwrap();
            let response = dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: message_id.into(),
                    method: "message.receive".into(),
                    params: serde_json::to_value(message).unwrap(),
                },
                &store,
            );
            assert!(matches!(
                response.body,
                ResponseBody::Failure {
                    error: ApiError {
                        code: ErrorCode::CapabilityDenied,
                        ..
                    },
                    ..
                }
            ));
        };
        let other_id = idfon_core::IdentityKey::generate().peer_id();
        rejected(
            idfon_core::TicketSpec {
                subject: Some(other_id),
                capabilities: vec![idfon_protocol::Capability::MessageReceive],
                expires_at: None,
                ticket_id: "ticket-subject".into(),
                ..Default::default()
            }
            .issue(&receiver_key)
            .unwrap(),
            "message-subject",
        );
        rejected(
            idfon_core::TicketSpec {
                subject: Some(sender_id.clone()),
                capabilities: vec![idfon_protocol::Capability::MessageReceive],
                expires_at: Some("2000-01-01T00:00:00Z".into()),
                ticket_id: "ticket-expired".into(),
                ..Default::default()
            }
            .issue(&receiver_key)
            .unwrap(),
            "message-expired",
        );
        rejected(
            idfon_core::TicketSpec {
                subject: Some(sender_id),
                capabilities: vec![idfon_protocol::Capability::MessageReceive],
                expires_at: None,
                ticket_id: "ticket-issuer".into(),
                ..Default::default()
            }
            .issue(&sender_key)
            .unwrap(),
            "message-issuer",
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A contact who holds tickets this daemon issued: the key it signs with
    /// and the issuing identity's.
    struct TicketHolder {
        dir: PathBuf,
        store: Arc<Mutex<Store>>,
        issuer: idfon_core::IdentityKey,
        key: idfon_core::IdentityKey,
        id: String,
    }

    impl TicketHolder {
        fn new(name: &str) -> Self {
            let dir = temp_dir(name);
            let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
            let issuer = store.lock().unwrap().identity_key("default").unwrap();
            let key = idfon_core::IdentityKey::generate();
            let id = key.peer_id();
            store.lock().unwrap().peers.push(test_peer(&id, "default", "Alice"));
            Self {
                dir,
                store,
                issuer,
                key,
                id,
            }
        }

        /// A ticket for the holder that ends `seconds` from now (or never).
        fn ticket(&self, ticket_id: &str, capabilities: &[&str], seconds: Option<i64>) -> idfon_core::TicketSpec {
            idfon_core::TicketSpec {
                subject: Some(self.id.clone()),
                capabilities: capabilities
                    .iter()
                    .map(|name| idfon_protocol::Capability::new(*name))
                    .collect(),
                expires_at: seconds.map(|seconds| now_secs().checked_add_signed(seconds).unwrap().to_string()),
                ticket_id: ticket_id.into(),
                ..Default::default()
            }
        }

        /// A message from the holder, carrying `ticket` if any.
        fn sends(&self, message_id: &str, conversation: Option<&str>, ticket: Option<idfon_core::TicketSpec>) -> bool {
            let message = idfon_core::sign_message_with_ticket(
                &self.key,
                self.id.as_str(),
                message_id,
                idfon_protocol::MessageContent::Text { text: "hello".into() },
                message_id,
                conversation.map(str::to_owned),
                ticket.map(|ticket| ticket.issue(&self.issuer).unwrap()),
            )
            .unwrap();
            let params = serde_json::to_value(message).unwrap();
            rpc_call(&self.store, "message.receive", params).ok
        }

        /// The holder's grants of `capability`.
        fn grants(&self, capability: &str) -> Vec<idfon_protocol::CapabilityGrant> {
            let state = self.store.lock().unwrap();
            state
                .grants
                .iter()
                .filter(|grant| grant.subject == self.id && grant.capability.as_str() == capability)
                .cloned()
                .collect()
        }

        fn allowed(&self, capability: &str) -> bool {
            let state = self.store.lock().unwrap();
            has_grant(
                &state,
                "default",
                &self.id,
                &idfon_protocol::Capability::new(capability.to_owned()),
            )
        }

        /// Moves the end of the grants tickets made into the past.
        fn let_tickets_expire(&self) {
            for mut grant in self.store.lock().unwrap().grants.iter_mut() {
                if grant.ticket_id.is_some() {
                    grant.expires_at = Some((now_secs() - 1).to_string());
                }
            }
        }
    }

    /// Security review 2026-11-26 H4: presenting an expiring ticket once
    /// made permanent grants, so its holder kept the access by leaving the
    /// ticket out of later messages.
    #[test]
    fn a_grant_from_a_ticket_ends_with_the_ticket() {
        let alice = TicketHolder::new("ticket-ends");
        let both = ["message.receive", "live.audio.subscribe"];
        let ticket = alice.ticket("tk-hour", &both, Some(3600));
        let expiry = ticket.expires_at.clone();
        assert!(alice.sends("m1", None, Some(ticket)));
        for capability in both {
            let grants = alice.grants(capability);
            assert_eq!(grants.len(), 1, "{capability}");
            assert_eq!(grants[0].expires_at, expiry, "{capability} ends with the ticket");
            assert_eq!(grants[0].ticket_id.as_deref(), Some("tk-hour"));
        }
        assert!(
            alice.sends("m2", None, None),
            "while it lasts, the grant stands in for the ticket"
        );

        // It survives a restart as it is, end included.
        let reloaded = Store::load(&alice.dir).unwrap();
        let kept = reloaded.grants.iter().filter(|grant| grant.ticket_id.is_some());
        assert_eq!(kept.filter(|grant| grant.expires_at == expiry).count(), 2);

        alice.let_tickets_expire();
        assert!(!alice.sends("m3", None, None), "no ticket, and its grant has ended");
        assert!(!alice.allowed("live.audio.subscribe"));

        // A new ticket lets them back in, for as long as it lasts.
        let renewed = alice.ticket("tk-next", &both, Some(7200));
        let expiry = renewed.expires_at.clone();
        assert!(alice.sends("m4", None, Some(renewed)));
        let grants = alice.grants("live.audio.subscribe");
        assert_eq!(grants.len(), 1, "renewed in place");
        assert_eq!(grants[0].expires_at, expiry);
        assert_eq!(grants[0].ticket_id.as_deref(), Some("tk-next"));
        std::fs::remove_dir_all(&alice.dir).unwrap();
    }

    /// Which ticket a grant follows: the longest-lasting one for its
    /// conversation. Never a wider conversation, never past a grant made or
    /// revoked here, and one grant however many conversations are named.
    #[test]
    fn a_ticket_extends_only_the_grant_a_ticket_made() {
        let alice = TicketHolder::new("ticket-extends");
        let live = "live.audio.subscribe";
        let ticket = |id: &str, seconds| Some(alice.ticket(id, &["message.receive", live], seconds));
        let from = || {
            let grants = alice.grants(live);
            assert_eq!(grants.len(), 1);
            (grants[0].ticket_id.clone(), grants[0].conversation.clone())
        };
        assert!(alice.sends("m1", Some("room-1"), ticket("tk-1", Some(3600))));
        assert!(alice.sends("m2", Some("room-1"), ticket("tk-2", Some(60))));
        assert_eq!(from().0.as_deref(), Some("tk-1"), "a shorter ticket doesn't cut it");
        assert!(alice.sends("m3", Some("room-2"), ticket("tk-3", Some(7200))));
        assert!(alice.sends("m4", None, ticket("tk-4", Some(7200))));
        assert_eq!(from(), (Some("tk-1".into()), Some("room-1".into())));
        assert!(alice.sends("m5", Some("room-1"), ticket("tk-5", None)));
        assert_eq!(from(), (Some("tk-5".into()), Some("room-1".into())));
        assert_eq!(
            alice.grants(live)[0].expires_at,
            None,
            "a ticket with no end grants with no end"
        );

        // `access.revoke` ends it for good: a ticket doesn't bring it back.
        let who = serde_json::json!({"identity": "default", "subject": alice.id, "capability": live});
        assert!(rpc_call(&alice.store, "access.revoke", who.clone()).ok);
        assert!(alice.sends("m6", Some("room-1"), ticket("tk-6", Some(7200))));
        assert!(!alice.allowed(live));

        // A grant made here is not a ticket's to change.
        assert!(rpc_call(&alice.store, "access.grant", who).ok);
        assert!(alice.sends("m7", None, ticket("tk-7", Some(60))));
        let here: Vec<_> = alice.grants(live).into_iter().filter(in_force).collect();
        assert_eq!(here.len(), 1);
        assert_eq!((&here[0].ticket_id, &here[0].expires_at), (&None, &None));
        std::fs::remove_dir_all(&alice.dir).unwrap();
    }

    /// A phone being moved to another takes nothing in once its data is
    /// copied: a message it acknowledged then was erased with it, gone on
    /// both sides. The refusal leaves the message in the sender's outbox.
    #[test]
    fn while_held_nothing_that_arrives_is_taken() {
        let alice = TicketHolder::new("inbound-hold");
        let hold = |hold: bool| {
            let response = rpc_call(&alice.store, "inbound.hold", serde_json::json!({"hold": hold}));
            assert_eq!(result_of(&response)["held"], hold);
        };
        assert!(!rpc_call(&alice.store, "inbound.hold", serde_json::json!({})).ok);
        let ticket = || Some(alice.ticket("tk", &["message.receive"], None));
        assert!(alice.sends("m1", None, ticket()));

        hold(true);
        hold(true);
        let before = serde_json::to_value(&*alice.store.lock().unwrap()).unwrap();
        let events = alice.store.lock().unwrap().events.len();
        let message = idfon_core::sign_message_with_ticket(
            &alice.key,
            alice.id.as_str(),
            "m2",
            idfon_protocol::MessageContent::Text { text: "hello".into() },
            "m2",
            None,
            ticket().map(|ticket| ticket.issue(&alice.issuer).unwrap()),
        )
        .unwrap();
        let params = serde_json::to_value(&message).unwrap();
        let ResponseBody::Failure { error, .. } = rpc_call(&alice.store, "message.receive", params.clone()).body else {
            panic!("taken while held");
        };
        assert!(error.retryable);
        let refusal = Err(io::Error::other(idfon_core::transport::TransportError::Rejected(error)));
        assert_eq!(
            final_send_status(&refusal, true),
            idfon_protocol::OperationStatus::Queued,
            "the sender keeps it"
        );
        // A stranger's request, and one of our own devices' changes.
        let stranger = idfon_core::IdentityKey::generate();
        let hello = signed_text(&stranger, "r1", "hi, it's me", "r1", None);
        assert!(!dispatch(hello.clone(), &alice.store).ok);
        let batch = idfon_core::sign_state_sync(
            &alice.issuer,
            alice.issuer.peer_id(),
            "batch-1".into(),
            vec![sync_event("grant-1", "cur_1", &alice.id)],
        );
        let error = merge_state_events(&alice.store, "default", &batch).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        {
            let state = alice.store.lock().unwrap();
            assert_eq!(serde_json::to_value(&*state).unwrap(), before, "nothing changed");
            assert_eq!(state.events.len(), events);
        }
        // The rest of the daemon goes on, and another data dir isn't held.
        assert!(rpc_call(&alice.store, "peer.list", serde_json::json!({})).ok);
        let bob = TicketHolder::new("inbound-hold-other");
        assert!(bob.sends("m1", None, Some(bob.ticket("tk", &["message.receive"], None))));
        // A daemon that starts again in the same process is still held.
        let again = Arc::new(Mutex::new(Store::load(&alice.dir).unwrap()));
        assert!(!rpc_call(&again, "message.receive", params.clone()).ok);

        hold(false);
        hold(false);
        assert!(rpc_call(&alice.store, "message.receive", params).ok);
        assert!(dispatch(hello, &alice.store).ok);
        assert_eq!(alice.store.lock().unwrap().contact_requests.len(), 1);
        for dir in [&alice.dir, &bob.dir] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Security review 2026-11-26 H4: revoking a ticket refused the ticket
    /// but left what it had granted.
    #[test]
    fn revoking_a_ticket_takes_back_what_it_granted() {
        let alice = TicketHolder::new("ticket-revoke");
        let both = ["message.receive", "live.audio.subscribe"];
        assert!(alice.sends("m1", None, Some(alice.ticket("tk-open", &both, None))));
        assert!(alice.allowed("live.audio.subscribe"));

        let revoke = |ticket_id: &str| {
            let params = serde_json::json!({"identity": "default", "ticket_id": ticket_id});
            assert!(rpc_call(&alice.store, "access.ticket.revoke", params).ok);
        };
        revoke("tk-other");
        assert!(alice.allowed("live.audio.subscribe"), "another ticket's");
        revoke("tk-open");
        assert!(!alice.allowed("live.audio.subscribe"));
        assert!(!alice.sends("m2", None, None), "its message.receive went too");
        assert!(!alice.sends("m3", None, Some(alice.ticket("tk-open", &both, None))));
        let reloaded = Store::load(&alice.dir).unwrap();
        assert!(reloaded.grants.iter().all(|grant| grant.ticket_id.is_none()));

        // Taking the permission itself back ends every ticket they hold,
        // until it is granted again.
        let who = serde_json::json!({"identity": "default", "subject": alice.id, "capability": "message.receive"});
        assert!(alice.sends("m3a", None, Some(alice.ticket("tk-a", &both, None))));
        assert!(rpc_call(&alice.store, "access.revoke", who.clone()).ok);
        assert!(!alice.sends("m3b", None, Some(alice.ticket("tk-a", &both, None))));
        assert!(!alice.sends("m3c", None, Some(alice.ticket("tk-b", &both, Some(3600)))));
        assert!(rpc_call(&alice.store, "access.grant", who).ok);
        assert!(alice.sends("m3d", None, None));
        alice
            .store
            .lock()
            .unwrap()
            .grants
            .retain(|grant| grant.subject != alice.id);

        // Only that ticket: one issued to them later works.
        assert!(alice.sends("m4", None, Some(alice.ticket("tk-new", &both, Some(3600)))));
        assert!(alice.allowed("live.audio.subscribe"));
        std::fs::remove_dir_all(&alice.dir).unwrap();
    }

    /// Security review 2026-11-26 H4: a ticket to read one folder became a
    /// grant with no path, and a `resource.read` grant lets its holder sign
    /// tickets for any (`ticket_authorizes`).
    #[test]
    fn a_ticket_for_one_path_makes_no_resource_grant() {
        let alice = TicketHolder::new("ticket-path");
        let mut scoped = alice.ticket("tk-path", &["message.receive", CAPABILITY_RESOURCE_READ], Some(3600));
        scoped.path_scope = Some("/fs/public".into());
        let raw = scoped.clone().issue(&alice.issuer).unwrap().token();
        assert!(alice.sends("m1", None, Some(scoped)));
        assert!(alice.allowed("message.receive"));
        assert!(alice.grants(CAPABILITY_RESOURCE_READ).is_empty());

        let provider = ProviderState {
            store: Arc::clone(&alice.store),
            identity: "default".into(),
            peer_id: Some(alice.issuer.peer_id()),
            root: alice.dir.clone(),
        };
        let minted = idfon_core::TicketSpec::new("tk-minted")
            .grant(idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ))
            .issue(&alice.key)
            .unwrap();
        assert!(!ticket_reads(&provider, &minted.token(), "/fs/private/x"));
        let alice_reads = |path: &str| ticket_authorizes(&provider, &raw, path).is_some();
        assert!(alice_reads("/fs/public/x"), "the ticket itself still reads its folder");
        assert!(!alice_reads("/fs/private/x"));
        std::fs::remove_dir_all(&alice.dir).unwrap();
    }

    /// Security review 2026-11-26 H2: a signature names its sender, not its
    /// recipient, and room gossip has no sender's connection to check. A
    /// member could pass on what a contact sent them 1:1 (or in another
    /// room), and it arrived as that contact's message or call.
    #[test]
    fn room_gossip_takes_only_messages_signed_for_the_room() {
        let alice = TicketHolder::new("gossip-room");
        chat_grant(&alice.store, &alice.id);
        let gossip = |text: &str, id: &str, conversation: Option<&str>, claim: Option<&str>| {
            let message = idfon_core::sign_message(
                &alice.key,
                alice.id.as_str(),
                id,
                idfon_protocol::MessageContent::Text { text: text.into() },
                id,
                conversation.map(str::to_owned),
            )
            .unwrap();
            let mut published = serde_json::to_value(message).unwrap();
            if let Some(claim) = claim {
                published["conversation"] = claim.into();
            }
            let content = serde_json::to_vec(&published).unwrap();
            gossip_receive_request(&content, "default", "room-1")
                .map(|request| receive_message(&request, &alice.store).ok)
        };
        assert_eq!(gossip("to the room", "g1", Some("room-1"), None), Some(true));
        // An old `leave` of hers, published again by any member, took her out
        // of the call the room is in now.
        let control = idfon_protocol::room_call::RoomCallControl::bare(
            idfon_protocol::room_call::RoomCallAction::Leave,
            "room-1",
            "call-1",
            1,
        );
        assert!(is_time_bound(&control.encode()));
        assert_eq!(gossip(&control.encode(), "g1b", Some("room-1"), None), None);
        assert_eq!(gossip("just to Mallory", "g2", None, None), None);
        assert_eq!(gossip("IDFON-LIVE/1\naction=start", "g3", None, None), None);
        assert_eq!(gossip("to another room", "g4", Some("room-2"), None), None);
        // Relabelled by whoever published it: the signature covers it.
        assert_eq!(gossip("just to Mallory", "g5", None, Some("room-1")), Some(false));
        assert_eq!(
            gossip("to another room", "g6", Some("room-2"), Some("room-1")),
            Some(false)
        );

        let state = alice.store.lock().unwrap();
        let received: Vec<_> = state
            .events
            .iter()
            .filter(|event| event.r#type == "message.received")
            .map(|event| event.data["message_id"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(received, ["g1"]);
        drop(state);
        std::fs::remove_dir_all(&alice.dir).unwrap();
    }

    #[test]
    fn duplicate_message_is_idempotent_and_conflicting_retry_is_rejected() {
        let dir = temp_dir("idempotency");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let key = idfon_core::IdentityKey::generate();
        let peer_id = key.peer_id();
        let mut state = store.lock().unwrap();
        state.peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: peer_id.clone(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("ep".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: vec![],
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: "default".into(),
            subject: peer_id.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        drop(state);
        let signed = |text: &str, conversation: Option<&str>| {
            idfon_core::sign_message_with_ticket(
                &key,
                "ep",
                "msg-1",
                idfon_protocol::MessageContent::Text { text: text.into() },
                "key-1",
                conversation.map(str::to_owned),
                None,
            )
            .unwrap()
        };
        let request = |message| Request {
            version: PROTOCOL_VERSION,
            id: "test".into(),
            method: "message.receive".into(),
            params: serde_json::to_value(message).unwrap(),
        };
        assert!(dispatch(request(signed("hello", Some("chat-ab"))), &store).ok);
        let duplicate = dispatch(request(signed("hello", Some("chat-ab"))), &store);
        assert!(duplicate.ok);
        let other_conversation = dispatch(request(signed("different chat", Some("chat-cd"))), &store);
        assert!(other_conversation.ok);
        let conflict = dispatch(request(signed("changed", Some("chat-ab"))), &store);
        assert!(matches!(
            conflict.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::IdempotencyKeyConflict,
                    ..
                },
                ..
            }
        ));
        // The same sender also knows your anonymous card: a message there
        // with the same key is its own, not a repeat of the first.
        {
            let mut state = store.lock().unwrap();
            let mut other = state.peers[0].clone();
            other.identity = "anonymous".into();
            state.peers.push(other);
            let mut grant = state.grants[0].clone();
            grant.identity = "anonymous".into();
            state.grants.push(grant);
        }
        let mut to_anonymous = request(signed("hello", Some("chat-ab")));
        to_anonymous.params["identity"] = "anonymous".into();
        let delivered = dispatch(to_anonymous, &store);
        assert_eq!(result_of(&delivered)["status"], "delivered", "{delivered:?}");
        let reloaded = Store::load(&dir).unwrap();
        assert_eq!(reloaded.received.len(), 3);
        assert_eq!(reloaded.events.len(), 3);
        assert_eq!(reloaded.operations.len(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queued_outbound_operation_round_trips_for_restart() {
        let dir = temp_dir("outbound-operation");
        let mut state = Store::load(&dir).unwrap();
        let key = idfon_core::IdentityKey::generate();
        let envelope = idfon_core::sign_message(
            &key,
            "endpoint-a",
            "msg-restart",
            idfon_protocol::MessageContent::Text { text: "queued".into() },
            "retry-restart",
            Some("chat-ab".into()),
        )
        .unwrap();
        state.operations.push(idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: "op-restart".into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Queued,
            target: Some("alice-account".into()),
            request_fingerprint: Some("fingerprint".into()),
            created_at: now(),
            updated_at: now(),
            idempotency_key: Some("retry-restart".into()),
            message_id: Some("msg-restart".into()),
            outbound: Some(envelope),
            delivery: Some(idfon_protocol::DeliveryPolicy {
                mode: idfon_protocol::DeliveryMode::All,
                device_class: Some("mobile".into()),
                ..Default::default()
            }),
            durable: false,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        });
        state.save(&dir).unwrap();
        let restored = Store::load(&dir).unwrap();
        let operation = &restored.operations[0];
        assert_eq!(operation.status, idfon_protocol::OperationStatus::Queued);
        assert_eq!(operation.outbound.as_ref().unwrap().message_id, "msg-restart");
        assert_eq!(
            operation.outbound.as_ref().unwrap().conversation.as_deref(),
            Some("chat-ab")
        );
        assert_eq!(
            operation.delivery.as_ref().unwrap().mode,
            idfon_protocol::DeliveryMode::All
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conversation_scoped_grants_do_not_cross_conversations() {
        let dir = temp_dir("conversation-grants");
        let store = Store::load(&dir).unwrap();
        let grant = idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageReceive,
            identity: "default".into(),
            subject: "alice-account".into(),
            conversation: Some("chat-ab".into()),
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        };
        let mut state = store;
        state.grants.push(grant);
        assert!(has_grant_for_conversation(
            &state,
            "default",
            "alice-account",
            &idfon_protocol::Capability::MessageReceive,
            Some("chat-ab"),
        ));
        assert!(!has_grant_for_conversation(
            &state,
            "default",
            "alice-account",
            &idfon_protocol::Capability::MessageReceive,
            Some("chat-cd"),
        ));
        assert!(!has_grant_for_conversation(
            &state,
            "default",
            "alice-account",
            &idfon_protocol::Capability::MessageReceive,
            None,
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_mutations_persist() {
        let dir = temp_dir("management");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let add = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "add".into(),
                method: "peer.add".into(),
                params: serde_json::json!({"id": "peer-1", "name": "Alice", "aliases": ["alice@work"], "tags": ["Work"]}),
            },
            &store,
        );
        assert!(add.ok, "{add:?}");
        let state = Store::load(&dir).unwrap();
        assert_eq!(state.identities.len(), 2, "the named and the anonymous identity");
        assert_eq!(state.peers[0].identity, "default");
        assert!(state.peers[0].aliases.iter().any(|alias| alias == "alice@work"));
        assert!(state.peers[0].aliases.contains(&idfon_core::account_alias("peer-1")));
        assert_eq!(state.peers[0].tags, vec!["Work".to_string()]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `peer.status` says how we reach the peer (`path`); without a bound
    /// iroh transport (the fake one here) that is "unknown", never a guess.
    /// `peer.show` stays the plain record.
    #[test]
    fn peer_status_reports_the_path_and_unknown_without_a_transport() {
        let dir = temp_dir("peer-path");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let call = |id: &str, method: &str, params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: method.into(),
                    params,
                },
                &store,
            )
        };
        let add = call("add", "peer.add", serde_json::json!({"id": "peer-1", "name": "Alice"}));
        assert!(add.ok, "{add:?}");
        let status = call("status", "peer.status", serde_json::json!({"ref": "peer-1"}));
        let ResponseBody::Success { result, .. } = &status.body else {
            panic!("{status:?}")
        };
        assert_eq!(result["path"], "unknown");
        let show = call("show", "peer.show", serde_json::json!({"ref": "peer-1"}));
        let ResponseBody::Success { result, .. } = &show.body else {
            panic!("{show:?}")
        };
        assert!(result.get("path").is_none(), "{result}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What `subject` holds under the default identity, by capability.
    fn grants_of(store: &Arc<Mutex<Store>>, subject: &str) -> Vec<String> {
        store
            .lock()
            .unwrap()
            .grants
            .iter()
            .filter(|grant| grant.identity == DEFAULT_IDENTITY && grant.subject == subject)
            .map(|grant| grant.capability.as_str().to_owned())
            .collect()
    }

    /// Deleting a contact ends what it was granted, and only that. Adding it
    /// again starts from nothing.
    #[test]
    fn removing_a_contact_ends_its_grants() {
        let dir = temp_dir("peer-remove-grants");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let alice_key = idfon_core::IdentityKey::generate();
        let alice = alice_key.peer_id();
        let bob = idfon_core::IdentityKey::generate().peer_id();
        for (id, name) in [(&alice, "Alice"), (&bob, "Bob")] {
            result_of(&rpc_call(
                &store,
                "peer.add",
                serde_json::json!({"id": id, "name": name}),
            ));
            for capability in ["message.receive", CAPABILITY_RESOURCE_READ] {
                result_of(&rpc_call(
                    &store,
                    "access.grant",
                    serde_json::json!({"subject": id, "capability": capability}),
                ));
            }
        }
        let provider = ProviderState {
            store: store.clone(),
            identity: DEFAULT_IDENTITY.into(),
            peer_id: Some(idfon_core::IdentityKey::generate().peer_id()),
            root: dir.clone(),
        };
        let ticket = idfon_core::TicketSpec {
            subject: None,
            capabilities: vec![idfon_protocol::Capability::new(CAPABILITY_RESOURCE_READ)],
            expires_at: Some((now_secs() + 3600).to_string()),
            ticket_id: "t-alice".into(),
            ..Default::default()
        }
        .issue(&alice_key)
        .unwrap()
        .token();
        assert!(ticket_reads(&provider, &ticket, "/fs/x"));

        result_of(&rpc_call(&store, "peer.remove", serde_json::json!({"ref": "Alice"})));
        assert!(grants_of(&store, &alice).is_empty(), "{:?}", grants_of(&store, &alice));
        assert_eq!(grants_of(&store, &bob).len(), 2, "another contact keeps its own");
        assert!(!ticket_reads(&provider, &ticket, "/fs/x"));

        result_of(&rpc_call(
            &store,
            "peer.add",
            serde_json::json!({"id": alice, "name": "Alice"}),
        ));
        assert!(!ticket_reads(&provider, &ticket, "/fs/x"), "added again");
        drop(provider);
        drop(store);
        let saved = Store::load(&dir).unwrap();
        assert!(!saved.grants.iter().any(|grant| grant.subject == alice), "saved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// One `ref` can name several contacts (a shared alias): each one
    /// removed loses its grants and is announced.
    #[test]
    fn removing_several_contacts_ends_the_grants_of_each() {
        let dir = temp_dir("peer-remove-alias");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            for id in ["ann", "ben"] {
                let mut peer = test_peer(id, DEFAULT_IDENTITY, id);
                peer.aliases = vec!["work".into()];
                state.peers.push(peer);
            }
        }
        for id in ["ann", "ben"] {
            result_of(&rpc_call(
                &store,
                "access.grant",
                serde_json::json!({"subject": id, "capability": "message.send"}),
            ));
        }
        result_of(&rpc_call(&store, "peer.remove", serde_json::json!({"ref": "work"})));
        assert!(store.lock().unwrap().peers.is_empty());
        assert!(grants_of(&store, "ann").is_empty());
        assert!(grants_of(&store, "ben").is_empty());
        assert_eq!(events_of(&store, "peer.removed").len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A contact deleted on one device loses its grants on the others too.
    #[test]
    fn a_synced_removal_ends_the_contacts_grants() {
        let dir = temp_dir("peer-remove-sync");
        let mut state = Store::load(&dir).unwrap();
        let alice = test_peer("alice", DEFAULT_IDENTITY, "Alice");
        state.peers.push(alice.clone());
        state.peers.push(test_peer("bob", DEFAULT_IDENTITY, "Bob"));
        for subject in ["alice", "bob"] {
            state.grants.push(test_grant(subject, CAPABILITY_RESOURCE_READ));
        }
        let event = idfon_protocol::Event {
            event_id: "other-device-1".into(),
            cursor: "cur_1".into(),
            r#type: "peer.removed".into(),
            timestamp: now(),
            identity: DEFAULT_IDENTITY.into(),
            data: serde_json::json!({"peer": alice}),
        };
        assert_eq!(merge_synced_events(&mut state, DEFAULT_IDENTITY, &[event]).unwrap(), 1);
        let left: Vec<&str> = state.grants.iter().map(|grant| grant.subject.as_str()).collect();
        assert_eq!(left, ["bob"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Contacts deleted by a build from before `drop_grants` left grants
    /// behind: migration 5 drops them. A key granted ahead of being added
    /// (never a contact, or granted again since) and a contact added again
    /// keep theirs.
    #[test]
    fn grants_left_by_deleted_contacts_go_with_the_migration() {
        let dir = temp_dir("migrate-grants");
        let mut state = Store::load(&dir).unwrap();
        let removed = |state: &mut Store, id: &str| {
            let peer = test_peer(id, DEFAULT_IDENTITY, id);
            record_state_event(
                state,
                DEFAULT_IDENTITY,
                "peer.removed",
                serde_json::json!({"peer": peer}),
            );
        };
        for subject in ["deleted", "ahead", "granted-since", "added-again"] {
            state.grants.push(test_grant(subject, CAPABILITY_RESOURCE_READ));
        }
        for id in ["deleted", "granted-since", "added-again"] {
            removed(&mut state, id);
        }
        state
            .peers
            .push(test_peer("added-again", DEFAULT_IDENTITY, "added-again"));
        let again = test_grant("granted-since", "message.send");
        record_state_event(
            &mut state,
            DEFAULT_IDENTITY,
            "grant.created",
            serde_json::json!({"grant": again}),
        );
        state.schema_version = 4;
        state.save(&dir).unwrap();
        drop(state);
        let state = Store::load(&dir).unwrap();
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        let left: Vec<&str> = state.grants.iter().map(|grant| grant.subject.as_str()).collect();
        assert_eq!(left, ["ahead", "granted-since", "added-again"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `types` matches any listed type, so one wait sees messages and
    /// contact changes (the apps refresh every contact list on the latter).
    #[test]
    fn event_types_match_any_listed_type() {
        let dir = temp_dir("event-types");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let add = rpc_call(&store, "peer.add", serde_json::json!({"id": "peer-1", "name": "Alice"}));
        assert!(add.ok, "{add:?}");
        let remove = rpc_call(&store, "peer.remove", serde_json::json!({"ref": "peer-1"}));
        assert!(remove.ok, "{remove:?}");
        let types = |list: serde_json::Value| -> Vec<String> {
            let response = rpc_call(&store, "event.list", serde_json::json!({"types": list}));
            result_of(&response)["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["type"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            types(serde_json::json!([
                "message.received",
                "peer.created",
                "peer.removed",
                "peer.updated"
            ])),
            ["peer.created", "peer.removed"]
        );
        assert_eq!(types(serde_json::json!(["peer.removed"])), ["peer.removed"]);
        assert!(types(serde_json::json!(["message.received"])).is_empty());
        let waited = rpc_call(
            &store,
            "event.wait",
            serde_json::json!({"types": ["peer.removed"], "timeout_ms": 0}),
        );
        assert_eq!(result_of(&waited)["events"][0]["type"], "peer.removed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contact_exchange_round_trips_through_vcard() {
        let dir = temp_dir("contact-exchange");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let send = |id: &str, method: &str, params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: method.into(),
                    params,
                },
                &store,
            )
        };
        assert!(
            send(
                "add",
                "peer.add",
                serde_json::json!({"id": "bob", "name": "Bob", "endpoint_id": "ep1", "endpoint_addr": "{\"node_id\":\"bob\"}"}),
            )
            .ok
        );
        // A saved peer exports as a card (deep link + X property).
        let exported = send("exp", "contact.export", serde_json::json!({"ref": "Bob"}));
        let ResponseBody::Success { result, .. } = exported.body else {
            panic!("export failed")
        };
        let vcard = result["vcard"].as_str().unwrap().to_string();
        assert!(result["link"].as_str().unwrap().starts_with("idfon://add/"));
        assert!(vcard.contains("URL:idfon://add/"));
        assert!(vcard.contains("X-IDFON-TICKET"));
        // The card imports back with its label as the name (peer.add falls
        // back to the ContactTicket label) — no name param passed.
        assert!(send("rm", "peer.remove", serde_json::json!({"ref": "bob"})).ok);
        let imported = send("imp", "contact.import", serde_json::json!({"text": vcard}));
        let ResponseBody::Success { result, .. } = imported.body else {
            panic!("import failed")
        };
        assert_eq!(result["peers"][0]["name"], "Bob");
        assert_eq!(result["peers"][0]["endpoint_id"], "ep1");
        // Re-import is an idempotent upsert.
        assert!(send("imp2", "contact.import", serde_json::json!({"text": vcard})).ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contact_export_own_card_round_trips_through_vcard() {
        let dir = temp_dir("contact-export-own");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        // Bind the default identity (endpoint id + public key) and give the
        // fake transport a ticket for it — the wiring `contact.export` needs.
        let bound_name;
        {
            let mut state = store.lock().unwrap();
            let identity = state
                .identities
                .iter_mut()
                .find(|identity| identity.id == "default")
                .unwrap();
            identity.endpoint_id = Some("ep-me".into());
            identity.public_key = Some("pk-me".into());
            bound_name = identity.name.clone();
        }
        let fake = FakeTransport::default();
        fake.set_endpoint_ticket("default", br#"{"node_id":"me"}"#.to_vec());
        let transport = Arc::new(TransportMode::Fake(fake));
        let send = |id: &str, method: &str, params: serde_json::Value| {
            dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: method.into(),
                    params,
                },
                &store,
                Some(&transport),
            )
        };
        // An unbound/unbound-referenced identity fails closed.
        assert!(!send("exp-missing", "contact.export", serde_json::json!({"identity": "nope"})).ok);
        // The identity's own card exports (default identity, and by name).
        let exported = send("exp", "contact.export", serde_json::json!({}));
        let ResponseBody::Success { result, .. } = exported.body else {
            panic!("own-card export failed")
        };
        let vcard = result["vcard"].as_str().unwrap().to_string();
        assert!(vcard.contains("URL:idfon://add/"));
        assert!(result["link"].as_str().unwrap().starts_with("idfon://add/"));
        assert!(
            send(
                "exp-named",
                "contact.export",
                serde_json::json!({"identity": bound_name})
            )
            .ok
        );
        // ... and imports back as a peer under the sharer's name.
        let imported = send("imp", "contact.import", serde_json::json!({"text": vcard}));
        let ResponseBody::Success { result, .. } = imported.body else {
            panic!("import failed")
        };
        assert_eq!(result["peers"][0]["id"], "pk-me");
        assert_eq!(result["peers"][0]["endpoint_id"], "ep-me");
        assert_eq!(result["peers"][0]["name"], bound_name.as_str());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contact_import_rejects_foreign_vcards() {
        let dir = temp_dir("contact-import-foreign");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let imported = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "imp".into(),
                method: "contact.import".into(),
                params: serde_json::json!({"text": "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:No Ticket\r\nEND:VCARD\r\n"}),
            },
            &store,
        );
        assert!(!imported.ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_carries_its_derived_account_handle() {
        let dir = temp_dir("account-handle");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let add = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "add".into(),
                method: "peer.add".into(),
                params: serde_json::json!({"id": "peer-1", "name": "Alice"}),
            },
            &store,
        );
        assert!(add.ok);
        let handle = idfon_core::account_alias("peer-1");
        let state = store.lock().unwrap();
        let peer = state.peers.iter().find(|peer| peer.id == "peer-1").unwrap();
        assert!(peer.aliases.contains(&handle));
        // The handle resolves like any other ref, without being carried.
        assert_eq!(resolve_peer_id(&state, "default", &handle), "peer-1");
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_backfills_the_derived_account_handle() {
        let dir = temp_dir("account-handle-backfill");
        {
            let mut state = Store::load(&dir).unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: "peer-1".into(),
                identity: "default".into(),
                name: "Alice".into(),
                endpoint_id: None,
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            let data_dir = state.data_dir.clone();
            state.save(&data_dir).unwrap();
        }
        let state = Store::load(&dir).unwrap();
        let peer = state.peers.iter().find(|peer| peer.id == "peer-1").unwrap();
        assert!(peer.aliases.contains(&idfon_core::account_alias("peer-1")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_device_operations_are_incremental_and_persistent() {
        let dir = temp_dir("peer-devices");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let add = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "peer".into(),
                method: "peer.add".into(),
                params: serde_json::json!({
                    "id": "alice-account",
                    "name": "Alice",
                    "identity": "default",
                    "endpoint_id": "alice-mac",
                    "endpoint_addr": "{\"id\":\"alice-mac\"}"
                }),
            },
            &store,
        );
        assert!(add.ok);

        let device = |id: &str, address: &str| Request {
            version: PROTOCOL_VERSION,
            id: id.into(),
            method: "peer.device.add".into(),
            params: serde_json::json!({
                "ref": "alice-account",
                "endpoint_id": id,
                "endpoint_addr": address,
                "label": "Alice phone",
                "device_class": "mobile",
                "capabilities": ["chat", "callkit"]
            }),
        };
        assert!(dispatch(device("alice-iphone", "{\"id\":\"alice-iphone\"}"), &store).ok);
        let duplicate = dispatch(device("alice-iphone", "{}"), &store);
        assert!(!duplicate.ok);

        let update = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "update".into(),
                method: "peer.device.update".into(),
                params: serde_json::json!({
                    "ref": "alice-account",
                    "endpoint_id": "alice-iphone",
                    "endpoint_addr": "{\"id\":\"alice-iphone\",\"relay\":true}",
                    "label": "Alice iPhone",
                    "device_class": "mobile",
                    "capabilities": ["chat", "callkit", "push"]
                }),
            },
            &store,
        );
        assert!(update.ok);
        {
            let state = store.lock().unwrap();
            let peer = &state.peers[0];
            assert_eq!(peer.devices.len(), 1);
            assert_eq!(peer.devices[0].label.as_deref(), Some("Alice iPhone"));
            assert_eq!(peer.devices[0].capabilities, ["chat", "callkit", "push"]);
        }

        let remove = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "remove".into(),
                method: "peer.device.remove".into(),
                params: serde_json::json!({
                    "ref": "alice-account",
                    "endpoint_id": "alice-iphone"
                }),
            },
            &store,
        );
        assert!(remove.ok);
        assert!(store.lock().unwrap().peers[0].devices.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_ring_score_defaults_persists_updates_and_rejects_invalid() {
        let dir = temp_dir("ring-score");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let send = |id: &str, method: &str, params: serde_json::Value| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: method.into(),
                    params,
                },
                &store,
            )
        };
        let stored = |id: &str| {
            Store::load(&dir)
                .unwrap()
                .peers
                .iter()
                .find(|peer| peer.id == id)
                .unwrap()
                .ring_score
        };

        // absent -> unset (the shell's per-kind default)
        assert!(
            send(
                "add-1",
                "peer.add",
                serde_json::json!({"id": "peer-1", "name": "Alice"})
            )
            .ok
        );
        assert_eq!(stored("peer-1"), None);

        // explicit score is persisted and surfaced by `peers`
        let added = send(
            "add-2",
            "peer.add",
            serde_json::json!({"id": "peer-2", "name": "Bob", "ring_score": 90}),
        );
        assert!(added.ok);
        let ResponseBody::Success { result, .. } = &added.body else {
            panic!("peer.add failed")
        };
        assert_eq!(result["peer"]["ring_score"], serde_json::json!(90));
        assert!(
            result["peer"].get("call_mode").is_none(),
            "the legacy field is never written"
        );
        assert_eq!(stored("peer-2"), Some(90));

        // update changes it; an update without it leaves it alone
        assert!(
            send(
                "upd-1",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "ring_score": 20})
            )
            .ok
        );
        assert_eq!(stored("peer-2"), Some(20));
        assert!(
            send(
                "upd-2",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "name": "Bobby"})
            )
            .ok
        );
        assert_eq!(stored("peer-2"), Some(20));

        // "auto" clears it back to the per-kind default
        assert!(
            send(
                "upd-auto",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "ring_score": "auto"})
            )
            .ok
        );
        assert_eq!(stored("peer-2"), None);

        // the legacy call_mode param still works, mapped to a score
        assert!(
            send(
                "upd-legacy",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "call_mode": "call_kit"})
            )
            .ok
        );
        assert_eq!(stored("peer-2"), Some(idfon_protocol::ring::DEFAULT_PERSON));

        // invalid values are rejected, not defaulted
        for response in [
            send(
                "bad-1",
                "peer.add",
                serde_json::json!({"id": "peer-3", "name": "Carol", "ring_score": 101}),
            ),
            send(
                "bad-2",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "ring_score": "loud"}),
            ),
            send(
                "bad-3",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "ring_score": -1}),
            ),
            send(
                "bad-4",
                "peer.update",
                serde_json::json!({"ref": "peer-2", "call_mode": "telephone"}),
            ),
        ] {
            assert!(matches!(
                response.body,
                ResponseBody::Failure {
                    error: ApiError {
                        code: ErrorCode::InvalidRequest,
                        ..
                    },
                    ..
                }
            ));
        }
    }

    #[test]
    fn legacy_call_modes_fold_into_ring_scores_once() {
        // A store written after #217 (implicit `bar` already cleared).
        let store = legacy_store_with_call_modes("ring-score-migrate", true);
        let score = |id: &str| store.peers.iter().find(|p| p.id == id).unwrap().ring_score;
        assert_eq!(score("p-bar"), Some(idfon_protocol::ring::DEFAULT_AGENT));
        assert_eq!(score("p-kit"), Some(idfon_protocol::ring::DEFAULT_PERSON));
        assert_eq!(score("p-none"), None);
        assert!(
            store.peers.iter().all(|p| p.call_mode.is_none()),
            "legacy field dropped"
        );
        assert_eq!(store.schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn pre_217_implicit_bar_becomes_unset_not_the_agent_score() {
        // Every pre-#217 peer carried an implicit `bar`: it was never a choice.
        let store = legacy_store_with_call_modes("ring-score-pre217", false);
        let score = |id: &str| store.peers.iter().find(|p| p.id == id).unwrap().ring_score;
        assert_eq!(score("p-bar"), None);
        assert_eq!(score("p-kit"), Some(idfon_protocol::ring::DEFAULT_PERSON));
    }

    fn legacy_store_with_call_modes(name: &str, auto_v1: bool) -> Store {
        use idfon_protocol::IncomingCallMode;
        let dir = temp_dir(name);
        {
            let mut store = Store::load(&dir).unwrap();
            for (id, mode) in [
                ("p-bar", Some(IncomingCallMode::Bar)),
                ("p-kit", Some(IncomingCallMode::CallKit)),
                ("p-none", None),
            ] {
                store.peers.push(idfon_protocol::Peer {
                    device_set: None,
                    doorbell_key: None,
                    doorbell_key_issued_at: None,
                    endpoint_addr_at: None,
                    id: id.into(),
                    identity: "default".into(),
                    name: id.into(),
                    endpoint_id: None,
                    endpoint_addr: None,
                    devices: Vec::new(),
                    aliases: Vec::new(),
                    ring_score: None,
                    call_mode: mode,
                    pinned: false,
                    instant_call: false,
                    tags: Vec::new(),
                    visibility: None,
                    introduced_by: None,
                    share: None,
                });
            }
            store.save(&dir).unwrap();
        }
        // `call_mode` is never serialized, so write the legacy JSON by hand:
        // a store from before scores, with implicit `bar` already cleared.
        let snapshot = {
            let store = Store::load(&dir).unwrap();
            let mut json = serde_json::to_value(&store).unwrap();
            for peer in json["peers"].as_array_mut().unwrap() {
                match peer["id"].as_str().unwrap() {
                    "p-bar" => peer["call_mode"] = "bar".into(),
                    "p-kit" => peer["call_mode"] = "call_kit".into(),
                    _ => {}
                }
            }
            json["schema_version"] = 0.into();
            json["ring_score_v1"] = false.into();
            json["call_mode_auto_v1"] = auto_v1.into();
            json.to_string()
        };
        Store::db(&dir)
            .unwrap()
            .execute("UPDATE state SET json = ?1 WHERE id = 1", rusqlite::params![snapshot])
            .unwrap();
        Store::load(&dir).unwrap()
    }

    #[test]
    fn sending_to_own_identity_is_rejected() {
        let dir = temp_dir("self-send");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let self_id = {
            let mut state = store.lock().unwrap();
            state.identities[0].endpoint_id = Some("self-endpoint".into());
            let identity = state.identities[0].clone();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: identity.public_key.clone().unwrap(),
                identity: identity.id,
                name: "Self".into(),
                endpoint_id: Some("self-endpoint".into()),
                endpoint_addr: Some("{}".into()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            identity.public_key.unwrap()
        };
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "self-send".into(),
                method: "message.send".into(),
                params: serde_json::json!({"identity": "default", "to": self_id, "text": "hello", "idempotency_key": "self-send"}),
            },
            &store,
        );
        assert!(matches!(
            response.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::InvalidRequest,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_audio_session_requires_subscribe_grant() {
        let dir = temp_dir("live-grant");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap())) as Arc<Mutex<Store>>;
        let start = |store: &Arc<Mutex<Store>>, id: &str| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: "media.session.start".into(),
                    params: serde_json::json!({"identity": "default", "peer": "peer-1", "kind": "live_audio"}),
                },
                store,
            )
        };
        // A MessageSend grant alone no longer implies live-audio permission.
        {
            let mut state = store.lock().unwrap();
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: "peer-1".into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let denied = start(&store, "denied");
        assert!(matches!(
            denied.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::CapabilityDenied,
                    ..
                },
                ..
            }
        ));
        // Pairing-time LiveAudioSubscribe grant unlocks the session.
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::LiveAudioSubscribe,
            identity: "default".into(),
            subject: "peer-1".into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        assert!(start(&store, "allowed").ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn operation_cancel_marks_queued_work_cancelled() {
        let dir = temp_dir("cancel");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        store.lock().unwrap().operations.push(idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: "op_cancel".into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Queued,
            target: None,
            request_fingerprint: None,
            created_at: now(),
            updated_at: now(),
            idempotency_key: Some("key".into()),
            message_id: Some("msg".into()),
            outbound: None,
            delivery: None,
            durable: false,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        });
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "test".into(),
                method: "operation.cancel".into(),
                params: serde_json::json!({"operation_id": "op_cancel"}),
            },
            &store,
        );
        assert!(response.ok);
        assert_eq!(
            store.lock().unwrap().operations[0].status,
            idfon_protocol::OperationStatus::Cancelled
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn event_queries_filter_and_reject_old_cursors() {
        let dir = temp_dir("events");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.events = vec![idfon_protocol::Event {
                event_id: "evt-2".into(),
                cursor: "cur_00000000000000000002".into(),
                r#type: "message.received".into(),
                timestamp: now(),
                identity: "default".into(),
                data: serde_json::json!({"peer_id": "alice"}),
            }]
            .into();
        }
        let filtered = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "test".into(),
                method: "events".into(),
                params: serde_json::json!({"after": "cur_00000000000000000002", "type": "message.received", "peer": "alice"}),
            },
            &store,
        );
        assert!(filtered.ok);
        let old = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "test".into(),
                method: "events".into(),
                params: serde_json::json!({"after": "cur_00000000000000000001"}),
            },
            &store,
        );
        assert!(matches!(
            old.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::CursorTooOld,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A page says how far it read, past events of other types too, so a
    /// follower of a rare type doesn't fall behind the retained history.
    #[test]
    fn a_filtered_page_says_how_far_it_read() {
        let dir = temp_dir("events-read-to");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let event = |number: u64, kind: &str| idfon_protocol::Event {
            event_id: format!("evt-{number}"),
            cursor: format!("cur_{number:020}"),
            r#type: kind.into(),
            timestamp: now(),
            identity: "default".into(),
            data: serde_json::json!({}),
        };
        let read = |params: serde_json::Value| match dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "read".into(),
                method: "event.list".into(),
                params,
            },
            &store,
        )
        .body
        {
            ResponseBody::Success { result, .. } => result,
            other => panic!("{other:?}"),
        };
        store.lock().unwrap().events = Vec::new().into();
        assert!(read(serde_json::json!({})).get("cursor").is_none(), "nothing read yet");
        store.lock().unwrap().events = vec![
            event(1, "message.received"),
            event(2, "peer.updated"),
            event(3, "peer.updated"),
        ]
        .into();
        let page = read(serde_json::json!({"type": "message.received"}));
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["cursor"], "cur_00000000000000000003");
        let page = read(serde_json::json!({"type": "message.received", "after": page["cursor"]}));
        assert!(page["events"].as_array().unwrap().is_empty());
        assert_eq!(page["cursor"], "cur_00000000000000000003");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A cursor newer than every event here came from another store (the
    /// app's saved cursor survives an iCloud restore; the daemon's store,
    /// kept out of backups, starts over at 1). Taken as "after", it hid
    /// every new event until the store passed it. It is refused as
    /// `cursor_too_old` with "cursor" in the message, which the apps'
    /// message loops reset on, and reading without one starts over.
    #[test]
    fn a_cursor_from_another_store_is_refused_so_the_reader_starts_over() {
        let dir = temp_dir("events-other-store");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let event = |number: u64| idfon_protocol::Event {
            event_id: format!("evt-{number}"),
            cursor: format!("cur_{number:020}"),
            r#type: "message.received".into(),
            timestamp: now(),
            identity: "default".into(),
            data: serde_json::json!({"peer_id": "alice"}),
        };
        let read = |method: &str, after: Option<&str>| {
            let mut params = serde_json::json!({"type": "message.received", "timeout_ms": 0});
            if let Some(after) = after {
                params["after"] = after.into();
            }
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "read".into(),
                    method: method.into(),
                    params,
                },
                &store,
            )
        };
        let refused = |response: &Response| match &response.body {
            ResponseBody::Failure { error, .. } => {
                error.code == ErrorCode::CursorTooOld && error.message.contains("cursor")
            }
            ResponseBody::Success { .. } => false,
        };
        // A store that has no events yet knows no cursor at all.
        store.lock().unwrap().events = Vec::new().into();
        let saved = "cur_00000000000000012345";
        for method in ["event.list", "event.wait"] {
            assert!(refused(&read(method, Some(saved))), "{method}");
        }
        store.lock().unwrap().events = vec![event(1), event(2)].into();
        for method in ["event.list", "event.wait"] {
            let response = read(method, Some(saved));
            assert!(refused(&response), "{method}: {response:?}");
        }
        // Its own newest cursor is fine: nothing after it yet.
        let current = read("event.list", Some("cur_00000000000000000002"));
        let ResponseBody::Success { result, .. } = &current.body else {
            panic!("{current:?}")
        };
        assert_eq!(result["events"].as_array().unwrap().len(), 0);
        // The reader starts over without a cursor and sees the events.
        let ResponseBody::Success { result, .. } = &read("event.wait", None).body else {
            panic!("reading without a cursor failed")
        };
        assert_eq!(result["events"][0]["cursor"], "cur_00000000000000000001");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A grant's expiry is a time: epoch seconds or RFC 3339, refused when
    /// it is neither, stored as seconds, compared as a number. Compared as
    /// strings, an RFC 3339 or millisecond expiry never passed; one already
    /// stored that way now passes when it should, and one that doesn't read
    /// as a time has passed.
    #[test]
    fn grant_expiry_is_read_as_a_time() {
        let dir = temp_dir("grant-expiry");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let send = idfon_protocol::Capability::MessageSend;
        let grant = |subject: &str, expires_at: serde_json::Value| {
            rpc_call(
                &store,
                "access.grant",
                serde_json::json!({"subject": subject, "capability": "message.send", "expires_at": expires_at}),
            )
        };
        let allowed = |subject: &str| has_grant(&store.lock().unwrap(), DEFAULT_IDENTITY, subject, &send);
        let later = now_secs() + 3600;
        assert!(grant("past-rfc", "2020-01-01T00:00:00Z".into()).ok);
        assert!(!allowed("past-rfc"), "an RFC 3339 expiry passes");
        assert!(grant("future-rfc", "2999-01-01T00:00:00Z".into()).ok);
        assert!(allowed("future-rfc"));
        assert!(grant("number", later.into()).ok, "a JSON number is seconds");
        assert!(allowed("number"));
        let stored = store
            .lock()
            .unwrap()
            .grants
            .iter()
            .find(|grant| grant.subject == "future-rfc")
            .and_then(|grant| grant.expires_at.clone());
        assert_eq!(stored.as_deref(), Some("32472144000"), "stored as epoch seconds");
        assert!(
            grant("millis", (later * 1000).into()).ok,
            "a large number is milliseconds"
        );
        assert!(allowed("millis"));
        assert!(grant("past-millis", "1600000000000".into()).ok);
        assert!(!allowed("past-millis"));
        for bad in ["soon", "253402300800000", ""] {
            let refused = grant("bad", bad.into());
            assert!(!refused.ok, "{bad:?} is no expiry");
        }
        let refused = rpc_call(
            &store,
            "access.grant",
            serde_json::json!({"subject": "bad", "capability": "message.send", "active_at": "tomorrow"}),
        );
        assert!(!refused.ok, "active_at is a time too");
        assert!(!store.lock().unwrap().grants.iter().any(|grant| grant.subject == "bad"));
        // A grant that starts later doesn't count yet (active_at was never
        // checked); one that started does.
        let starts = |subject: &str, active_at: u64| {
            rpc_call(
                &store,
                "access.grant",
                serde_json::json!({"subject": subject, "capability": "message.send", "active_at": active_at}),
            )
            .ok
        };
        assert!(starts("later", later));
        assert!(!allowed("later"), "not started");
        assert!(starts("started", now_secs() - 60));
        assert!(allowed("started"));
        // As older builds stored them: a passed RFC 3339 time, milliseconds.
        for (subject, expires_at) in [("old-rfc", "2020-01-01T00:00:00Z"), ("old-ms", "1600000000000")] {
            store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
                capability: send.clone(),
                identity: DEFAULT_IDENTITY.into(),
                subject: subject.into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: Some(expires_at.into()),
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
            assert!(!allowed(subject), "{subject} has passed");
        }
        // A reload rewrites what older builds stored as epoch seconds,
        // without changing what any grant means.
        let mut state = store.lock().unwrap();
        state.grants.push(idfon_protocol::CapabilityGrant {
            capability: send.clone(),
            identity: DEFAULT_IDENTITY.into(),
            subject: "old-garbage".into(),
            conversation: None,
            active_at: "whenever".into(),
            expires_at: Some("soon".into()),
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        state.save(&dir).unwrap();
        drop(state);
        let reloaded = Store::load(&dir).unwrap();
        let times = |subject: &str| {
            reloaded
                .grants
                .iter()
                .find(|grant| grant.subject == subject)
                .map(|grant| (grant.active_at.clone(), grant.expires_at.clone().unwrap_or_default()))
                .unwrap()
        };
        assert_eq!(times("old-rfc"), ("0".into(), "1577836800".into()));
        assert_eq!(times("old-ms"), ("0".into(), "1600000000".into()));
        assert_eq!(times("old-garbage"), ("253402300799".into(), "0".into()));
        assert_eq!(times("future-rfc").1, "32472144000");
        for subject in ["old-rfc", "old-ms", "old-garbage"] {
            assert!(!has_grant(&reloaded, DEFAULT_IDENTITY, subject, &send), "{subject}");
        }
        assert!(has_grant(&reloaded, DEFAULT_IDENTITY, "future-rfc", &send));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The apps start a media session per call and never stop it: each row
    /// stayed `active`, piled up, and every save wrote them all again. A
    /// store keeps the newest few, and none from an earlier process.
    #[test]
    fn media_session_rows_stay_few_and_do_not_outlive_their_process() {
        let dir = temp_dir("media-sessions");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let ana = idfon_core::IdentityKey::generate().peer_id();
        store
            .lock()
            .unwrap()
            .peers
            .push(test_peer(&ana, DEFAULT_IDENTITY, "Ana"));
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::LiveAudioSubscribe,
            identity: DEFAULT_IDENTITY.into(),
            subject: ana.clone(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });
        let mut ids = std::collections::HashSet::new();
        for _ in 0..MAX_SESSIONS + 8 {
            let started = rpc_call(
                &store,
                "session.start",
                serde_json::json!({"peer": ana, "kind": "live_audio"}),
            );
            let ResponseBody::Success { result, .. } = &started.body else {
                panic!("{started:?}")
            };
            assert!(
                ids.insert(result["session"]["session_id"].as_str().unwrap().to_owned()),
                "ids are not reused"
            );
        }
        assert_eq!(store.lock().unwrap().sessions.len(), MAX_SESSIONS);
        drop(store);
        let store = Store::load(&dir).unwrap();
        assert!(store.sessions.is_empty(), "rows of an earlier process are dropped");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A request may wait a long time (`live.answer` for a call): everything
    /// else on the daemon goes on meanwhile. One worker, so a request that
    /// holds it holds everything.
    #[test]
    fn a_request_that_waits_leaves_the_daemon_running() {
        no_relay();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = temp_dir("waiting-request");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (response, ticks) = runtime.block_on(async {
            let manager = idfon_core::transport::TransportManager::bind(None, None).await.unwrap();
            let caller = manager.current("default").unwrap().endpoint().id().to_string();
            let transport = Arc::new(TransportMode::Iroh(Arc::new(manager)));
            let ticks = Arc::new(AtomicUsize::new(0));
            let counting = Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    counting.fetch_add(1, Ordering::Relaxed);
                }
            });
            let request = Request {
                version: PROTOCOL_VERSION,
                id: "answer".into(),
                method: "live.answer".into(),
                params: serde_json::json!({"from": caller, "wait": 1}),
            };
            // As the socket serves it: on a worker of the daemon's runtime.
            let frame = tokio::spawn(async move { handle_request(request, &store, Some(&transport)).await })
                .await
                .unwrap()
                .unwrap();
            ticker.abort();
            let response: Response = serde_json::from_slice(&frame).unwrap();
            (response, ticks.load(Ordering::Relaxed))
        });
        assert!(
            matches!(&response.body, ResponseBody::Failure { error, .. } if error.message.contains("no incoming call")),
            "it waited for a call: {response:?}"
        );
        assert!(
            ticks > 20,
            "the daemon stood still while the request waited: {ticks} ticks in 1 s"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `event.wait` answers a refused cursor at once: it waited out its
    /// whole timeout first, and the app's reset waited with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn event_wait_answers_a_refused_cursor_at_once() {
        let dir = temp_dir("events-wait-refused");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "wait".into(),
            method: "event.wait".into(),
            params: serde_json::json!({"after": "cur_00000000000000099999", "timeout_ms": 20_000}),
        };
        let started = std::time::Instant::now();
        let frame = handle_request(request, &store, None).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        let response: Response = serde_json::from_slice(&frame).unwrap();
        assert!(!response.ok, "{response:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every `event.wait` that asked for an event gets it as soon as it is
    /// added, not at the next slow look; one that asked for another type goes
    /// on to its timeout. Waiting holds no lock: the events get in.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_added_event_wakes_everyone_who_waits_for_it() {
        let dir = temp_dir("events-wait-wakes");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let wait = |kind: &str, timeout_ms: u64| {
            let request = Request {
                version: PROTOCOL_VERSION,
                id: "wait".into(),
                method: "event.wait".into(),
                params: serde_json::json!({"types": [kind], "timeout_ms": timeout_ms}),
            };
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let frame = handle_request(request, &store, None).await.unwrap();
                let response: Response = serde_json::from_slice(&frame).unwrap();
                (result_of(&response)["events"].clone(), std::time::Instant::now())
            })
        };
        let waiters = [wait("wanted", 20_000), wait("wanted", 20_000)];
        // One that goes away while it waits takes nothing with it.
        wait("wanted", 20_000).abort();
        let other = wait("another", 600);
        // They look once, find nothing, and wait.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let added = std::time::Instant::now();
        record_state_event(
            &mut store.lock().unwrap(),
            DEFAULT_IDENTITY,
            "wanted",
            serde_json::json!({}),
        );
        for waiter in waiters {
            let (events, answered) = waiter.await.unwrap();
            assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
            assert_eq!(events[0]["type"], "wanted");
            let took = answered.duration_since(added);
            assert!(took < EVENT_RECHECK / 4, "woke {took:?} after the event");
        }
        let (events, answered) = other.await.unwrap();
        assert_eq!(events, serde_json::json!([]));
        assert!(answered.duration_since(added) > Duration::from_millis(300));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An event added after the look and before the wait still ends the wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_event_added_between_the_look_and_the_wait_is_not_missed() {
        let dir = temp_dir("events-wait-between");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let started = tokio::time::Instant::now();
        let mut looks = 0;
        let found = at_each_event(&store, started + Duration::from_secs(20), || {
            let mut state = store.lock().unwrap();
            let found = !state.events.is_empty();
            looks += 1;
            if looks == 1 {
                record_state_event(&mut state, DEFAULT_IDENTITY, "wanted", serde_json::json!({}));
            }
            (found, found)
        })
        .await;
        assert!(found);
        assert_eq!(looks, 2);
        assert!(started.elapsed() < EVENT_RECHECK / 4, "took {:?}", started.elapsed());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An event that came in without the signal is found by the slow look.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_event_without_its_signal_is_found_by_the_slow_look() {
        let dir = temp_dir("events-wait-recheck");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let started = tokio::time::Instant::now();
        let mut looks = 0;
        let found = at_each_event(&store, started + Duration::from_secs(20), || {
            looks += 1;
            (looks == 2, looks == 2)
        })
        .await;
        assert!(found);
        let took = started.elapsed();
        assert!(took >= EVENT_RECHECK && took < EVENT_RECHECK * 2, "took {took:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn events_merge_applies_peer_snapshot_and_deduplicates() {
        let dir = temp_dir("events-merge");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let peer = idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: "alice".into(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("alice-phone".into()),
            endpoint_addr: Some("{\"id\":\"alice-phone\"}".into()),
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        };
        let event = idfon_protocol::Event {
            event_id: "peer-event-1".into(),
            cursor: "remote-1".into(),
            r#type: "peer.created".into(),
            timestamp: "1".into(),
            identity: "default".into(),
            data: serde_json::json!({"peer": peer}),
        };
        let key = idfon_core::IdentityKey::generate();
        store.lock().unwrap().identities.push(Identity {
            device_set: None,
            devices_announced: None,
            id: "default".into(),
            name: "default".into(),
            endpoint_id: None,
            public_key: Some(key.peer_id()),
            active: true,
            share: None,
            anonymous: false,
            handed_out: false,
        });
        let envelope = idfon_core::sign_state_sync(&key, key.peer_id(), "batch-1".into(), vec![event]);
        let request = || Request {
            version: PROTOCOL_VERSION,
            id: "merge".into(),
            method: "events.merge".into(),
            params: serde_json::json!({"envelope": envelope}),
        };
        assert!(dispatch(request(), &store).ok);
        assert!(dispatch(request(), &store).ok);
        assert_eq!(store.lock().unwrap().peers.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn sync_event(event_id: &str, cursor: &str, grantee: &str) -> idfon_protocol::Event {
        idfon_protocol::Event {
            event_id: event_id.into(),
            cursor: cursor.into(),
            r#type: "grant.created".into(),
            timestamp: "1".into(),
            identity: "default".into(),
            data: serde_json::json!({"grant": {
                "identity": "default",
                "subject": grantee,
                "capability": "mcp.transport",
                "conversation": null,
                "active_at": "1",
                "expires_at": null,
                "revision": 1,
                "revoked_at": null,
            }}),
        }
    }

    /// Security review 2026-11-26 C1: a contact can sign a batch with their
    /// own key; only a local identity's account may sync state.
    #[test]
    fn events_merge_refuses_a_batch_from_another_account() {
        let dir = temp_dir("events-merge-foreign");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let contact = idfon_core::IdentityKey::generate();
        let envelope = idfon_core::sign_state_sync(
            &contact,
            contact.peer_id(),
            "batch-1".into(),
            vec![sync_event("grant-1", "cur_1", &contact.peer_id())],
        );
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "merge".into(),
                method: "events.merge".into(),
                params: serde_json::json!({"envelope": envelope}),
            },
            &store,
        );
        assert!(!response.ok);
        let state = store.lock().unwrap();
        assert!(state.grants.iter().all(|grant| grant.subject != contact.peer_id()));
        assert!(state.events.iter().all(|event| event.event_id != "grant-1"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A sync connection that never sends its batch is closed, not kept:
    /// anyone can connect on `idfon/sync/1`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_sync_connection_is_closed() {
        no_relay();
        let dir = temp_dir("sync-silent");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
        let (tx, mut rx) = mpsc::channel::<Connection>(4);
        let _guard = receiver.add_side_channel(SYNC_ALPN, tx);
        let serving = Arc::clone(&receiver);
        let accept = tokio::spawn(async move {
            let _ = serving
                .serve(|_| async { Err(idfon_core::transport::TransportError::Failed("unused".into())) })
                .await;
        });
        let sync = tokio::spawn(async move {
            while let Some(connection) = rx.recv().await {
                serve_sync(connection, &store, "default", Duration::from_millis(300)).await;
            }
        });

        let stranger = IrohTransport::builder().bind().await.unwrap();
        let connection = stranger
            .endpoint()
            .connect(receiver.endpoint().addr(), SYNC_ALPN)
            .await
            .unwrap();
        let (mut send, _recv) = connection.open_bi().await.unwrap();
        send.write_all(b"{").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("a sync connection that stalls is closed");

        accept.abort();
        sync.abort();
        stranger.endpoint().close().await;
        receiver.endpoint().close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sync_admits_only_own_enrolled_devices() {
        let dir = temp_dir("sync-admission");
        let mut state = Store::load(&dir).unwrap();
        let own = idfon_core::IdentityKey::generate().peer_id();
        state.identities.push(Identity {
            device_set: None,
            devices_announced: None,
            id: "default".into(),
            name: "default".into(),
            endpoint_id: None,
            public_key: Some(own.clone()),
            active: true,
            share: None,
            anonymous: false,
            handed_out: false,
        });
        let peer = |id: &str, endpoint: &str| idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: id.into(),
            identity: "default".into(),
            name: id.into(),
            endpoint_id: Some(endpoint.into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        };
        state.peers.push(peer(&own, "my-laptop"));
        state.peers.push(peer("carol", "carol-phone"));
        assert!(sync_sender_allowed(&state, "default", &own, "my-laptop"));
        assert!(!sync_sender_allowed(&state, "default", "carol", "carol-phone"));
        assert!(!sync_sender_allowed(&state, "default", &own, "carol-phone"));
        assert!(!sync_sender_allowed(&state, "other", &own, "my-laptop"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// State sync carries one identity: another identity's events, events
    /// whose payload names another identity, and new identities stay out
    /// (each device has its own anonymous identity), and `event.sync` goes
    /// to your own devices only.
    #[test]
    fn synced_events_stay_with_their_identity() {
        let dir = temp_dir("sync-scope");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let mut other = sync_event("grant-a", "cur_1", "laptop");
        other.identity = "anonymous".into();
        let mut inner = sync_event("grant-b", "cur_2", "laptop");
        inner.data["grant"]["identity"] = "anonymous".into();
        let mut created = sync_event("identity-c", "cur_3", "laptop");
        created.r#type = "identity.created".into();
        created.data = serde_json::json!({"identity": {"id": "extra", "name": "Extra"}});
        let own = sync_event("grant-d", "cur_4", "laptop");
        {
            let mut state = store.lock().unwrap();
            let merged = merge_synced_events(&mut state, "default", &[other, inner, created, own])
                .unwrap_or_else(|_| panic!("merge failed"));
            assert_eq!(merged, 1);
            assert!(state.grants.iter().all(|grant| grant.identity == "default"));
            assert_eq!(state.identities.len(), 2, "no identity comes across");
            state.peers.push(test_peer("carol-id", "default", "Carol"));
        }
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let refused = dispatch_with_transport(
            rpc("event.sync", serde_json::json!({"to": "Carol"})),
            &store,
            Some(&transport),
        );
        assert!(
            matches!(&refused.body, ResponseBody::Failure { error, .. } if error.message.contains("own devices")),
            "{refused:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// One event that does not sync (any received message) stopped the batch
    /// at it, half applied and answered as a failure, every time. Those stay
    /// on their device now, sent or received. A contact's record comes across
    /// without taking them back to the devices they had when it was written,
    /// and a revoked grant does not come across at all.
    #[test]
    fn a_sync_carries_what_can_be_applied_and_nothing_older() {
        let dirs = [temp_dir("sync-from"), temp_dir("sync-to")];
        let [mut phone, mut laptop] = [Store::load(&dirs[0]).unwrap(), Store::load(&dirs[1]).unwrap()];
        let ana = idfon_core::IdentityKey::generate();
        let endpoint = || iroh::SecretKey::generate().public().to_string();
        let (old, new) = (endpoint(), endpoint());
        let with_set = |version: u64, device: &str| {
            let set = idfon_core::devices::DeviceSet::sign(&ana, version, &[device.to_owned()]).unwrap();
            let mut peer = test_peer(&ana.peer_id(), DEFAULT_IDENTITY, "Ana");
            devices::apply(&mut peer, &set, None);
            peer
        };
        let record = |state: &mut Store, kind: &str, data: serde_json::Value| {
            record_state_event(state, DEFAULT_IDENTITY, kind, data);
        };
        record(&mut phone, "message.received", serde_json::json!({"text": "hi"}));
        record(
            &mut phone,
            "peer.created",
            serde_json::json!({"peer": with_set(100, &old)}),
        );
        for (capability, revoked) in [("message.send", false), ("screen.read", true)] {
            let mut grant = test_grant(&ana.peer_id(), capability);
            record(&mut phone, "grant.created", serde_json::json!({"grant": grant}));
            grant.revoked_at = revoked.then(now);
            phone.grants.push(grant);
        }
        laptop.peers.push(with_set(101, &new));

        let sent = events_to_sync(&phone, DEFAULT_IDENTITY);
        let kinds: Vec<&str> = sent.iter().map(|event| event.r#type.as_str()).collect();
        assert_eq!(kinds, ["peer.created", "grant.created"]);
        // A device with an older build sends all it has.
        let all: Vec<_> = phone.events.iter().cloned().collect();
        let merged = merge_synced_events(&mut laptop, DEFAULT_IDENTITY, &all).expect("nothing stops the batch");
        assert_eq!(merged, 3);
        let kept = laptop.peers.iter().find(|peer| peer.id == ana.peer_id()).unwrap();
        assert_eq!(kept.endpoint_id.as_ref(), Some(&new), "her newer devices");
        for dir in dirs {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn merged_events_take_local_cursors() {
        let dir = temp_dir("sync-cursors");
        let mut state = Store::load(&dir).unwrap();
        record_state_event(&mut state, "default", "identity.renamed", serde_json::json!({}));
        let merged = merge_synced_events(
            &mut state,
            "default",
            &[sync_event("grant-1", "cur_18446744073709551615", "laptop")],
        )
        .unwrap_or_else(|_| panic!("merge failed"));
        assert_eq!(merged, 1);
        record_state_event(&mut state, "default", "identity.renamed", serde_json::json!({}));
        let cursors: Vec<&str> = state.events.iter().map(|event| event.cursor.as_str()).collect();
        let n = cursors.len();
        let last = &cursors[n - 3..];
        assert!(
            last.windows(2).all(|pair| pair[0] < pair[1]) && last[2] < "cur_18446744073709551615",
            "local cursors, rising, not the laptop's: {last:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `events` must answer in cursor order (oldest first): `wait` truncates
    /// to one event and the shells advance their cursor per delivered event,
    /// so a newest-first page stranded every older event in the same burst
    /// (#51 E2E: a ring invite lost behind a newer message — "it's not
    /// ringing"; and a hangup stop lost behind its own invite).
    #[test]
    fn events_page_is_oldest_first_so_wait_truncation_cannot_strand() {
        let dir = temp_dir("events-order");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            for index in 0..3 {
                state.events.push(idfon_protocol::Event {
                    event_id: format!("evt-{index}"),
                    cursor: format!("cur_{index:020}"),
                    r#type: "message.received".into(),
                    timestamp: now(),
                    identity: "default".into(),
                    data: serde_json::json!({
                        "text": format!("m{index}"),
                        "peer_id": "p",
                        "message_id": format!("m{index}")
                    }),
                });
            }
        }
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "order".into(),
            method: "events".into(),
            params: serde_json::json!({}),
        };
        let response = events(&request, &store);
        let ResponseBody::Success { result, .. } = response.body else {
            panic!("events failed");
        };
        let cursors: Vec<String> = result["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["cursor"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            cursors,
            vec![
                format!("cur_{:020}", 0),
                format!("cur_{:020}", 1),
                format!("cur_{:020}", 2)
            ]
        );
        // The `wait` long-poll truncates to one: it must keep the oldest
        // pending event, never the newest.
        let response = wait_event(&request, &store);
        let ResponseBody::Success { result, .. } = response.body else {
            panic!("wait failed");
        };
        let list = result["events"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["cursor"].as_str().unwrap(), format!("cur_{:020}", 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn media_resource_put_publishes_a_ticket() {
        no_relay();
        let dir = temp_dir("resource");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let put = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "put".into(),
                method: "media.resource.put".into(),
                params: serde_json::json!({"resource_id": "res-1", "bytes": [1, 2, 3]}),
            },
            &store,
        );
        match put.body {
            ResponseBody::Success { result, .. } => {
                assert_eq!(result["size_bytes"], 3);
                assert!(result["blob_ticket"]
                    .as_str()
                    .is_some_and(|ticket| ticket.starts_with("blob")));
            }
            _ => panic!("resource put failed"),
        }
        // The ticket is the only way to the bytes; a bare resource_id is refused.
        let fetch = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "fetch".into(),
                method: "media.resource.fetch".into(),
                params: serde_json::json!({"resource_id": "res-1"}),
            },
            &store,
        );
        assert!(matches!(
            fetch.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::InvalidRequest,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `blob.forget` drops what the daemon kept of a deleted message's file,
    /// except a blob that a message still on its way names.
    #[test]
    fn blob_forget_keeps_what_an_unsent_message_names() {
        no_relay();
        let dir = temp_dir("blob-forget");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let call = |method: &str, params: serde_json::Value| result_of(&rpc_call(&store, method, params));
        let tickets: Vec<String> = (1u8..=2)
            .map(|byte| {
                let put = serde_json::json!({"resource_id": format!("r-{byte}"), "bytes": vec![byte; 64]});
                call("blob.put", put)["blob_ticket"].as_str().unwrap().to_owned()
            })
            .collect();
        let get = |ticket: &str| serde_json::json!({"resource_id": "r", "blob_ticket": ticket});
        let state = |ticket: &str| call("blob.progress", serde_json::json!({"blob_ticket": ticket}))["state"].clone();
        for ticket in &tickets {
            call("blob.get", get(ticket));
            assert_eq!(state(ticket), "cached");
        }
        // The second is in a send that waits for its receiver.
        let signer = idfon_core::IdentityKey::generate();
        let mut waiting = stored_send("w", "k-w", "bob", idfon_protocol::OperationStatus::Queued);
        waiting.outbound = Some(
            idfon_core::sign_message(
                &signer,
                "endpoint-a",
                "w",
                idfon_protocol::MessageContent::Text {
                    text: format!("IDFON-FILE/1\nname=a.bin\nticket={}\n", tickets[1]),
                },
                "k-w",
                None,
            )
            .unwrap(),
        );
        store.lock().unwrap().operations.push(waiting);

        let forget = serde_json::json!({"blob_tickets": tickets, "sent": true});
        let answer = call("blob.forget", forget.clone());
        assert_eq!((&answer["forgotten"], &answer["kept"]), (&1.into(), &1.into()));
        assert_eq!(state(&tickets[0]), "idle");
        assert_eq!(state(&tickets[1]), "cached");
        // Sent and gone: the file can go too, and asking again is fine.
        for mut operation in store.lock().unwrap().operations.iter_mut() {
            operation.status = idfon_protocol::OperationStatus::Delivered;
        }
        assert_eq!(call("blob.forget", forget)["forgotten"], 2);
        assert_eq!(state(&tickets[1]), "idle");

        for params in [
            serde_json::json!({}),
            serde_json::json!({"blob_tickets": [1]}),
            serde_json::json!({"blob_tickets": [tickets[0], "blobnonsense"]}),
        ] {
            assert!(!rpc_call(&store, "blob.forget", params).ok);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chunked_put_finishes_with_a_ticket() {
        no_relay();
        let dir = temp_dir("chunked");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        for chunk in [[1u8, 2, 3], [4, 5, 6]] {
            let append = dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "append".into(),
                    method: "media.resource.put".into(),
                    params: serde_json::json!({"resource_id": "res-c", "bytes": chunk, "append": true}),
                },
                &store,
            );
            assert!(append.ok, "append failed: {append:?}");
        }
        let finish = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "finish".into(),
                method: "media.resource.put".into(),
                params: serde_json::json!({"resource_id": "res-c", "finish": true}),
            },
            &store,
        );
        assert!(finish.ok, "finish failed: {finish:?}");
        // The finish step published a blob for the concatenated resource.
        match &finish.body {
            ResponseBody::Success { result, .. } => {
                assert_eq!(result["size_bytes"], 6);
                assert_eq!(
                    result["content_hash"],
                    blake3::hash(&[1u8, 2, 3, 4, 5, 6]).to_hex().to_string()
                );
                assert!(result["blob_ticket"]
                    .as_str()
                    .is_some_and(|ticket| ticket.starts_with("blob")));
            }
            _ => panic!("finish did not succeed"),
        }
        // The staging accumulator is transient: consumed by the finish above.
        assert!(!dir.join("staging/default/res-c").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Base64 both ways (a third of the JSON-array size, which the apps
    /// decoded byte by byte), ranged chunk reads, and `blob.progress` once
    /// the blob is cached.
    #[test]
    fn base64_chunks_round_trip_and_progress_reports_the_cached_blob() {
        no_relay();
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let dir = temp_dir("b64");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let call = |id: &str, method: &str, params: serde_json::Value| {
            let response = dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: method.into(),
                    params,
                },
                &store,
            );
            match response.body {
                ResponseBody::Success { result, .. } => result,
                other => panic!("{method} failed: {other:?}"),
            }
        };
        let payload: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        for (index, chunk) in payload.chunks(400).enumerate() {
            let put = call(
                "put",
                "blob.put",
                serde_json::json!({
                    "resource_id": "res-b64",
                    "bytes_b64": STANDARD.encode(chunk),
                    "append": index > 0,
                    "more": index == 0,
                }),
            );
            // The first piece of a file was published, and kept, as a file
            // of its own.
            assert!(put.get("blob_ticket").is_none(), "{put}");
        }
        let finished = call(
            "finish",
            "blob.put",
            serde_json::json!({"resource_id": "res-b64", "finish": true}),
        );
        assert_eq!(finished["size_bytes"], 1000);
        let ticket = finished["blob_ticket"].as_str().unwrap().to_owned();

        let progress = call("progress", "blob.progress", serde_json::json!({"blob_ticket": ticket}));
        assert_eq!(progress["state"], "idle", "nothing fetched yet: {progress}");

        let mut fetched = Vec::new();
        while fetched.len() < payload.len() {
            let result = call(
                "get",
                "blob.get",
                serde_json::json!({
                    "resource_id": "get-b64",
                    "blob_ticket": ticket,
                    "offset": fetched.len(),
                    "length": 300,
                    "encoding": "base64",
                }),
            );
            assert_eq!(result["total_size"], 1000);
            assert!(result.get("bytes").is_none(), "base64 replaces the array");
            let chunk = STANDARD.decode(result["bytes_b64"].as_str().unwrap()).unwrap();
            assert!(!chunk.is_empty() && chunk.len() <= 300);
            fetched.extend(chunk);
        }
        assert_eq!(fetched, payload);

        // The default stays the array (the CLI reads it).
        let plain = call(
            "get",
            "blob.get",
            serde_json::json!({
                "resource_id": "get-plain", "blob_ticket": ticket, "offset": 990, "length": 300,
            }),
        );
        let tail: Vec<u8> = serde_json::from_value(plain["bytes"].clone()).unwrap();
        assert_eq!(tail, payload[990..]);

        let progress = call("progress", "blob.progress", serde_json::json!({"blob_ticket": ticket}));
        assert_eq!(progress["state"], "cached");
        assert_eq!(progress["total_size"], 1000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `run` registers itself in the one [`LIVE`] slot: tests that start it
    /// take turns.
    static RUN_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// iOS calls `idfon_daemon_run` again in the same process when it
    /// returns. What the first run started was process-wide (a group-call
    /// ticker marked started, side channels, room topics, providers and
    /// gateways on closed endpoints, the media service), so the second run
    /// came back without a group-call clock and skipped every room join and
    /// provider start. Each run now keeps its own with its store, and they
    /// stop when it ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_run_in_one_process_comes_back_fully_wired() {
        let _turn = RUN_TEST.lock().await;
        no_relay();
        let dir = temp_dir("run-again");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        // A room each run joins at start.
        {
            let mut state = Store::load(&dir).unwrap();
            state.rooms.push(
                serde_json::from_value(
                    serde_json::json!({"id": "room-r", "identity": DEFAULT_IDENTITY, "members": []}),
                )
                .unwrap(),
            );
            state.save(&dir).unwrap();
        }
        let room_key = format!("{DEFAULT_IDENTITY}:room-r");
        let live = || LIVE.read().unwrap().clone().map(|live| (live.store, live.transport));
        let wired = |store: &Arc<Mutex<Store>>| {
            let state = store.lock().unwrap();
            state.run.active
                && state.run.ticker.as_ref().is_some_and(|ticker| !ticker.is_finished())
                && !state.run.sync_guards.is_empty()
                && state
                    .run
                    .gossip
                    .get(&room_key)
                    .is_some_and(|topic| !topic.task.is_finished())
        };
        let mut stores = Vec::new();
        for _ in 0..2 {
            let daemon = tokio::spawn(run(DaemonConfig {
                socket: dir.join("idfond.sock"),
                data_dir: dir.clone(),
                transport: Some("iroh".into()),
                idle_exit: Some(Duration::from_millis(3000)),
            }));
            let started = std::time::Instant::now();
            let (store, transport) = loop {
                if let Some((store, transport)) = live().filter(|(store, _)| wired(store)) {
                    break (store, transport.expect("iroh transport"));
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "run {} never came up wired",
                    stores.len() + 1
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            // A gateway and a file provider start on this run's endpoint;
            // with process-wide maps the second run found the first's.
            let request = |method: &str, params: serde_json::Value| Request {
                version: PROTOCOL_VERSION,
                id: method.into(),
                method: method.into(),
                params,
            };
            let gateway = request("gateway.start", serde_json::json!({"identity": DEFAULT_IDENTITY}));
            assert!(
                gateway_start(&gateway, &store, Some(&transport), DEFAULT_IDENTITY)
                    .await
                    .ok
            );
            let provider = request(
                "provider.start",
                serde_json::json!({"identity": DEFAULT_IDENTITY, "root": shared.display().to_string()}),
            );
            assert!(
                provider_start(&provider, &store, Some(&transport), DEFAULT_IDENTITY)
                    .await
                    .ok
            );
            {
                let state = store.lock().unwrap();
                assert!(state.run.gateways.contains_key(DEFAULT_IDENTITY), "gateway on this run");
                assert!(
                    state.run.providers.contains_key(DEFAULT_IDENTITY),
                    "provider on this run"
                );
            }
            drop(transport);
            let ended = tokio::time::timeout(Duration::from_secs(20), daemon)
                .await
                .unwrap()
                .unwrap();
            assert!(ended.is_ok(), "{ended:?}");
            // What it started stopped with it.
            let state = store.lock().unwrap();
            assert!(!state.run.active);
            assert!(state.run.ticker.is_none() && state.run.sync_guards.is_empty());
            assert!(state.run.gossip.is_empty() && state.run.gateways.is_empty() && state.run.providers.is_empty());
            drop(state);
            stores.push(store);
        }
        assert!(!Arc::ptr_eq(&stores[0], &stores[1]), "each run has its own store");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An identity whose endpoint failed at launch stayed off until its owner
    /// used it: whoever held its card could not reach them. It is tried again
    /// until it runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_identity_that_did_not_start_is_tried_again() {
        no_relay();
        let dir = temp_dir("start-again");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let manager = Arc::new(idfon_core::transport::TransportManager::bind(None, None).await.unwrap());
        let transport = Arc::new(TransportMode::Iroh(Arc::clone(&manager)));
        // Its key cannot be read yet.
        let key_file = dir.join(format!("endpoint-{ANONYMOUS_IDENTITY}.key"));
        let key = std::fs::read(&key_file).unwrap();
        std::fs::write(&key_file, "").unwrap();
        start_identities(
            &store,
            &transport,
            vec![ANONYMOUS_IDENTITY.into()],
            Duration::from_millis(50),
        )
        .await;
        assert!(manager.current(ANONYMOUS_IDENTITY).is_none());
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(&key_file, key).unwrap();
        assert!(
            eventually(Duration::from_secs(10), || manager
                .current(ANONYMOUS_IDENTITY)
                .is_some())
            .await
        );
        let done = || {
            let state = store.lock().unwrap();
            state
                .run
                .identity_retries
                .as_ref()
                .is_some_and(AbortOnDrop::is_finished)
        };
        assert!(eventually(Duration::from_secs(10), done).await, "then it is left alone");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Polls `done` every 20 ms for up to `limit`.
    async fn eventually(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < limit {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        done()
    }

    /// A room topic whose reader ended stayed registered: sends went to a
    /// dead topic and every join skipped the room until a restart. The
    /// reader that ends drops its own entry and the room is joined again,
    /// while the run lasts; after it, the entry is only dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_room_whose_topic_ended_is_joined_again() {
        no_relay();
        let dir = temp_dir("gossip-rejoin");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::new("iroh", Some([51; 32]), None).await.unwrap());
        let room: idfon_protocol::Room =
            serde_json::from_value(serde_json::json!({"id": "room-x", "identity": DEFAULT_IDENTITY, "members": []}))
                .unwrap();
        store.lock().unwrap().rooms.push(room);
        store.lock().unwrap().run.active = true;
        let TransportMode::Iroh(manager) = transport.as_ref() else {
            unreachable!()
        };
        let iroh = manager.current(DEFAULT_IDENTITY).unwrap();
        let (sender, _receiver) = iroh
            .enable_gossip()
            .subscribe(room_topic("room-x"), Vec::new())
            .await
            .unwrap()
            .split();
        let key = format!("{DEFAULT_IDENTITY}:room-x");
        // A topic that ends at once, as a closed endpoint's does.
        let ended = || futures_util::stream::empty::<Result<GossipEvent, ()>>();
        let first = install_gossip_topic(
            DEFAULT_IDENTITY.into(),
            "room-x".into(),
            sender.clone(),
            ended(),
            Arc::clone(&store),
            Arc::clone(&transport),
        );
        let rejoined = eventually(Duration::from_secs(10), || {
            let state = store.lock().unwrap();
            state
                .run
                .gossip
                .get(&key)
                .is_some_and(|topic| topic.join != first && !topic.task.is_finished())
        })
        .await;
        assert!(rejoined, "the room is joined again");

        // The run is over: an ended topic is dropped, and nothing joins.
        store.lock().unwrap().run.active = false;
        install_gossip_topic(
            DEFAULT_IDENTITY.into(),
            "room-x".into(),
            sender,
            ended(),
            Arc::clone(&store),
            Arc::clone(&transport),
        );
        assert!(
            eventually(Duration::from_secs(2), || !store
                .lock()
                .unwrap()
                .run
                .gossip
                .contains_key(&key))
            .await
        );
        tokio::time::sleep(GOSSIP_REJOIN_PAUSE * 4).await;
        assert!(
            !store.lock().unwrap().run.gossip.contains_key(&key),
            "no join after the run"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A room join that found no endpoint (or whose subscribe failed) was
    /// not tried again: the room stayed off gossip until a restart. It is
    /// tried again, each wait longer, until it joins.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_room_join_that_failed_is_tried_again() {
        no_relay();
        let dir = temp_dir("gossip-retry");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::new("iroh", Some([52; 32]), None).await.unwrap());
        let room: idfon_protocol::Room =
            serde_json::from_value(serde_json::json!({"id": "room-y", "identity": "later", "members": []})).unwrap();
        store.lock().unwrap().rooms.push(room);
        store.lock().unwrap().run.active = true;
        let key = "later:room-y";
        // No endpoint for "later" yet: the join fails.
        join_gossip_room(
            "later".into(),
            "room-y".into(),
            Vec::new(),
            Arc::clone(&store),
            Arc::clone(&transport),
        )
        .await;
        assert!(!store.lock().unwrap().run.gossip.contains_key(key));
        // Its endpoint comes up a few retries later.
        tokio::time::sleep(GOSSIP_REJOIN_PAUSE * 4).await;
        transport.ensure_identity("later", [53; 32]).unwrap();
        let joined = eventually(Duration::from_secs(10), || {
            let state = store.lock().unwrap();
            state.run.gossip.get(key).is_some_and(|topic| !topic.task.is_finished())
        })
        .await;
        assert!(joined, "joined once it could be");
        store.lock().unwrap().run = RunScoped::default();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A live broadcast belongs to the daemon run that published it: an
    /// audio file that does not loop drops from `live.list` (its endpoint
    /// stopped) once it has played, one that loops stays until `live.stop`,
    /// and the run's end stops whatever is left. They were a process static
    /// that only `live.stop` cleared.
    #[test]
    fn live_broadcasts_end_with_their_file_or_their_run() {
        no_relay();
        let dir = temp_dir("live-publishers");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        // 0.3 s of a 440 Hz tone: 48 kHz mono 16-bit WAV.
        let wav = dir.join("short.wav");
        let samples: Vec<i16> = (0..14_400)
            .map(|i| ((i as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16)
            .collect();
        let data_len = (samples.len() * 2) as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        // PCM, mono, 48 kHz, 96 000 bytes a second, 2-byte frames of 16 bits.
        for field in [1u16, 1] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        for field in [48_000u32, 96_000] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        for field in [2u16, 16] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&wav, bytes).unwrap();

        let publish = |name: &str, looping: bool| {
            let params = serde_json::json!({"file": wav, "name": name, "loop": looping, "relay": false});
            let response = dispatch(rpc("live.publish", params), &store);
            assert!(response.ok, "publish {name}: {response:?}");
        };
        let listed = || -> Vec<String> {
            let ids = result_of(&dispatch(rpc("live.list", serde_json::json!({})), &store))["ids"].clone();
            serde_json::from_value(ids).unwrap()
        };
        let stop = |id: &str| dispatch(rpc("live.stop", serde_json::json!({"id": id})), &store).ok;
        publish("looped", true);
        publish("short", false);
        assert_eq!(listed(), ["live-looped", "live-short"]);
        let waited = std::time::Instant::now();
        while listed().len() > 1 {
            assert!(waited.elapsed() < Duration::from_secs(15), "the short file never ended");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(listed(), ["live-looped"], "the file played to its end");
        assert!(!stop("live-short"), "nothing left to stop");

        publish("stopped", true);
        assert!(stop("live-stopped"));
        assert_eq!(listed(), ["live-looped"]);

        // The run ends (`LiveGuard`): what it published stops with it.
        let ended = std::mem::take(&mut store.lock().unwrap().run);
        assert_eq!(ended.live.len(), 1);
        drop(ended);
        assert!(listed().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An `accept` that failed for lack of descriptors ended the daemon, and
    /// the calls it carried. It is tried again; a listener that is gone still
    /// ends it, so whoever runs the daemon starts a new one.
    #[tokio::test]
    async fn running_out_of_descriptors_does_not_end_the_daemon() {
        let mut answers = vec![
            Ok("a client"),
            Err(libc::ECONNABORTED),
            Err(libc::ENFILE),
            Err(libc::EMFILE),
        ];
        let next = next_client(|| std::future::ready(answers.pop().unwrap().map_err(io::Error::from_raw_os_error)));
        assert_eq!(next.await.unwrap(), "a client");
        let gone = || std::future::ready(Err::<(), _>(io::Error::from_raw_os_error(libc::EBADF)));
        assert_eq!(next_client(gone).await.unwrap_err().raw_os_error(), Some(libc::EBADF));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_exit_shuts_down_daemon_with_no_clients() {
        let _turn = RUN_TEST.lock().await;
        let dir = temp_dir("idle-exit");
        let socket = dir.join("idfond.sock");
        let handle = tokio::spawn(run(DaemonConfig {
            socket: socket.clone(),
            data_dir: dir.clone(),
            transport: Some("fake".into()),
            idle_exit: Some(Duration::from_millis(300)),
        }));
        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_ok(), "daemon run failed: {result:?}");
        assert!(!socket.exists(), "socket not cleaned up on idle exit");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn daemon_status_says_which_build_runs_and_who_started_it() {
        let dir = temp_dir("status-build");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        build_info::record_start();
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "status".into(),
                method: "daemon.status".into(),
                params: serde_json::json!({}),
            },
            &store,
        );
        let ResponseBody::Success { result, .. } = response.body else {
            panic!("daemon.status failed");
        };
        assert_eq!(result["daemon"], "idfond");
        assert!(result["host"].as_str().is_some_and(|host| !host.is_empty()), "{result}");
        assert_eq!(result["autostarted"], false);
        assert!(result["clients"].is_u64());
        assert_eq!(result["build"]["stale"], false);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The edge dials the ref in a URL as an endpoint: an account key is
    /// never one, so `web.url` and the gateway's edge leg name the device.
    #[test]
    fn edge_urls_name_a_device_never_an_account() {
        let dir = temp_dir("device-ref");
        let mut state = Store::load(&dir).unwrap();
        let account = state.identity_key(DEFAULT_IDENTITY).unwrap().peer_id();
        let endpoint = state.endpoint_key(DEFAULT_IDENTITY).unwrap().peer_id();
        state
            .identities
            .iter_mut()
            .find(|identity| identity.id == DEFAULT_IDENTITY)
            .unwrap()
            .endpoint_id = Some(endpoint.clone());
        assert_eq!(device_ref(&state, None, &account), endpoint);
        assert_eq!(device_ref(&state, None, &idfon_core::account_alias(&account)), endpoint);
        let ana_account = idfon_core::IdentityKey::generate().peer_id();
        let ana_phone = idfon_core::IdentityKey::generate().peer_id();
        let mut ana = test_peer(&ana_account, DEFAULT_IDENTITY, "Ana");
        ana.endpoint_id = Some(ana_phone.clone());
        state.peers.push(ana);
        assert_eq!(device_ref(&state, Some(DEFAULT_IDENTITY), &ana_account), ana_phone);
        assert_eq!(device_ref(&state, Some(DEFAULT_IDENTITY), "Ana"), ana_phone);
        assert_eq!(
            device_ref(&state, Some(ANONYMOUS_IDENTITY), "Ana"),
            "Ana",
            "another identity's contact is not looked up"
        );
        let stranger = idfon_core::IdentityKey::generate().peer_id();
        assert_eq!(device_ref(&state, None, &stranger), stranger);
    }

    #[test]
    fn every_identity_runs_its_own_endpoint_key_and_signs_it() {
        let dir = temp_dir("endpoint-key");
        let read = |state: &Store, id: &str| {
            let identity = state.identities.iter().find(|identity| identity.id == id).unwrap();
            let account = state.identity_key(id).unwrap().peer_id();
            let endpoint = state.endpoint_key(id).unwrap().peer_id();
            assert_ne!(account, endpoint, "the identity key never runs an endpoint");
            let set =
                idfon_core::devices::DeviceSet::decode(&account, identity.device_set.as_deref().unwrap()).unwrap();
            assert_eq!(set.endpoints(), std::slice::from_ref(&endpoint));
            (endpoint, set.version())
        };
        let state = Store::load(&dir).unwrap();
        let (endpoint, version) = read(&state, DEFAULT_IDENTITY);
        read(&state, ANONYMOUS_IDENTITY);
        drop(state);
        // Loading again signs nothing new.
        assert_eq!(
            read(&Store::load(&dir).unwrap(), DEFAULT_IDENTITY),
            (endpoint.clone(), version)
        );
        // A profile without its endpoint key (Transfer to New iPhone leaves
        // it behind): a new key, in a newer set.
        std::fs::remove_file(dir.join("endpoint-default.key")).unwrap();
        let (moved, newer) = read(&Store::load(&dir).unwrap(), DEFAULT_IDENTITY);
        assert_ne!(moved, endpoint);
        assert!(newer > version);
        // The identity key in the endpoint file (the old fallback) is replaced.
        let identity_secret = std::fs::read_to_string(dir.join("identity-default.key")).unwrap();
        std::fs::write(dir.join("endpoint-default.key"), identity_secret).unwrap();
        let (replaced, latest) = read(&Store::load(&dir).unwrap(), DEFAULT_IDENTITY);
        assert_ne!(replaced, moved);
        assert!(latest > newer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn data_lock_prevents_two_daemons_from_sharing_state() {
        let dir = temp_dir("lock");
        let first = DataLock::acquire(&dir).unwrap();
        let error = DataLock::acquire(&dir).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        drop(first);
        let second = DataLock::acquire(&dir).unwrap();
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn data_lock_ignores_a_stale_lock_file() {
        let dir = temp_dir("lock-stale");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.lock"), "999999999\n").unwrap();
        let lock = DataLock::acquire(&dir).unwrap();
        drop(lock);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn record_operation(id: &str) -> idfon_protocol::Operation {
        idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: id.into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Queued,
            target: None,
            request_fingerprint: None,
            created_at: now(),
            updated_at: now(),
            idempotency_key: None,
            message_id: None,
            outbound: None,
            delivery: None,
            durable: true,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        }
    }

    fn record_grant(subject: &str) -> idfon_protocol::CapabilityGrant {
        idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: "default".into(),
            subject: subject.into(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        }
    }

    /// The record collections as a value, to compare a store with its
    /// reload.
    fn record_view(store: &Store) -> serde_json::Value {
        serde_json::json!({
            "operations": store.operations,
            "events": store.events,
            "grants": store.grants,
        })
    }

    /// Rows `save` writes or deletes (records, the state row and the meta
    /// row).
    fn rows_written(store: &Store, dir: &Path) -> u64 {
        let before = ROWS_WRITTEN.with(std::cell::Cell::get);
        store.save(dir).unwrap();
        ROWS_WRITTEN.with(std::cell::Cell::get) - before
    }

    /// A save writes the records that changed, not the store: an append is
    /// one row, a status change one, the event log's trim-and-append two,
    /// plus the meta row's generation.
    #[test]
    fn saves_write_only_the_records_that_changed() {
        let dir = temp_dir("record-rows");
        let mut store = Store::load(&dir).unwrap();
        for n in 0..300 {
            store.operations.push(record_operation(&format!("op_{n}")));
            store.grants.push(record_grant(&format!("peer_{n}")));
            record_state_event(&mut store, "default", "test.event", serde_json::json!({"n": n}));
        }
        store.save(&dir).unwrap();
        assert_eq!(rows_written(&store, &dir), 1, "nothing changed: the meta row");

        store.operations.push(record_operation("op_new"));
        assert_eq!(rows_written(&store, &dir), 2);

        let mut operation = store
            .operations
            .iter_mut()
            .find(|operation| operation.operation_id == "op_7")
            .unwrap();
        operation.status = idfon_protocol::OperationStatus::Delivered;
        record_state_event(&mut store, "default", "operation.state_changed", serde_json::json!({}));
        // the status change, the event it records, the meta row
        assert_eq!(rows_written(&store, &dir), 3);

        let before = store.events.len();
        for n in 0..EVENT_RETENTION {
            record_state_event(&mut store, "default", "test.fill", serde_json::json!({"n": n}));
        }
        store.save(&dir).unwrap();
        assert_eq!(store.events.len(), EVENT_RETENTION);
        assert!(before < EVENT_RETENTION);
        record_state_event(&mut store, "default", "test.more", serde_json::json!({}));
        assert_eq!(
            rows_written(&store, &dir),
            3,
            "the oldest event deleted, the new one written"
        );

        let reloaded = Store::load(&dir).unwrap();
        assert_eq!(record_view(&reloaded), record_view(&store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whatever happens to the collections between saves, the reload has
    /// them as they were, in order; the next save after a reload diffs
    /// against what was read.
    #[test]
    fn record_rows_load_back_in_order() {
        let dir = temp_dir("record-order");
        let mut store = Store::load(&dir).unwrap();
        for n in 0..40 {
            store.operations.push(record_operation(&format!("op_{n}")));
        }
        store.save(&dir).unwrap();
        store
            .operations
            .retain(|operation| !operation.operation_id.ends_with('3'));
        store.operations.insert(5, record_operation("op_inserted"));
        store.operations.remove_range(..2);
        store.operations.get_mut(10).unwrap().status = idfon_protocol::OperationStatus::Failed;
        store.grants.push(record_grant("someone"));
        store.save(&dir).unwrap();
        let mut reloaded = Store::load(&dir).unwrap();
        assert_eq!(record_view(&reloaded), record_view(&store));

        reloaded.operations.push(record_operation("op_after_reload"));
        assert_eq!(rows_written(&reloaded, &dir), 2, "a diff against the rows it read");
        assert_eq!(record_view(&Store::load(&dir).unwrap()), record_view(&reloaded));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A store from before record rows kept its collections in the `state`
    /// row's JSON: it loads from there, and its first save moves them to
    /// rows.
    #[test]
    fn a_store_from_before_record_rows_moves_to_them() {
        let dir = temp_dir("record-migrate");
        let mut store = Store::load(&dir).unwrap();
        store.operations.push(record_operation("op_old"));
        store.grants.push(record_grant("old_peer"));
        record_state_event(&mut store, "default", "test.old", serde_json::json!({}));
        let mut old = serde_json::to_value(&store).unwrap();
        old["operations"] = serde_json::to_value(&store.operations).unwrap();
        old["events"] = serde_json::to_value(&store.events).unwrap();
        old["grants"] = serde_json::to_value(&store.grants).unwrap();
        let view = record_view(&store);
        drop(store);
        let connection = Store::db(&dir).unwrap();
        connection
            .execute_batch("DELETE FROM records; DELETE FROM meta; DELETE FROM state;")
            .unwrap();
        connection
            .execute(
                "INSERT INTO state (id, json) VALUES (1, ?1)",
                rusqlite::params![old.to_string()],
            )
            .unwrap();
        drop(connection);

        let loaded = Store::load(&dir).unwrap();
        assert_eq!(record_view(&loaded), view);
        loaded.save(&dir).unwrap();
        let connection = Store::db(&dir).unwrap();
        let rows: i64 = connection
            .query_row("SELECT count(*) FROM records", [], |row| row.get(0))
            .unwrap();
        let state: String = connection
            .query_row("SELECT json FROM state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 3);
        assert!(!state.contains("op_old"), "the state row no longer carries the records");
        assert_eq!(record_view(&Store::load(&dir).unwrap()), view);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A build from before record rows, run on a database a newer build
    /// moved to them, saves its records in the `state` row again: the next
    /// newer load takes those, not the rows it left behind.
    #[test]
    fn records_an_older_build_saved_win_over_stale_rows() {
        let dir = temp_dir("record-older-build");
        let mut store = Store::load(&dir).unwrap();
        store.operations.push(record_operation("op_before"));
        store.save(&dir).unwrap();
        // What the older build loads (no records in the JSON) and then saves.
        store.operations.push(record_operation("op_older_build"));
        let mut older = serde_json::to_value(&store).unwrap();
        older["operations"] = serde_json::to_value(&store.operations).unwrap();
        let view = record_view(&store);
        drop(store);
        Store::db(&dir)
            .unwrap()
            .execute(
                "UPDATE state SET json = ?1 WHERE id = 1",
                rusqlite::params![older.to_string()],
            )
            .unwrap();
        let loaded = Store::load(&dir).unwrap();
        assert_eq!(record_view(&loaded), view);
        loaded.save(&dir).unwrap();
        assert_eq!(record_view(&Store::load(&dir).unwrap()), view);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two stores on one data dir (tests, a reload beside a live store): a
    /// save whose base another save replaced writes everything rather than a
    /// diff against rows that are gone; the last save is what loads.
    #[test]
    fn a_save_never_diffs_against_another_stores_rows() {
        let dir = temp_dir("record-two-stores");
        let mut first = Store::load(&dir).unwrap();
        first.operations.push(record_operation("op_shared"));
        first.save(&dir).unwrap();
        let mut second = Store::load(&dir).unwrap();
        second.operations.push(record_operation("op_second"));
        second.operations.push(record_operation("op_second_too"));
        second.save(&dir).unwrap();
        first.operations.push(record_operation("op_first"));
        first.operations.get_mut(0).unwrap().status = idfon_protocol::OperationStatus::Failed;
        first.save(&dir).unwrap();
        assert_eq!(record_view(&Store::load(&dir).unwrap()), record_view(&first));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A save that failed leaves its base as the database still is, so the
    /// next save writes what the failed one did not.
    #[test]
    fn the_save_after_a_failed_one_writes_what_it_missed() {
        let dir = temp_dir("record-failed");
        let mut store = Store::load(&dir).unwrap();
        store.operations.push(record_operation("op_1"));
        store.save(&dir).unwrap();
        refuse_writes(&dir);
        store.operations.push(record_operation("op_2"));
        store.operations.get_mut(0).unwrap().status = idfon_protocol::OperationStatus::Delivered;
        assert!(store.save(&dir).is_err());
        allow_writes(&dir);
        store.save(&dir).unwrap();
        assert_eq!(record_view(&Store::load(&dir).unwrap()), record_view(&store));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Saves write the database only (no `state.json` export on every
    /// save), and the next load finds what they wrote.
    #[test]
    fn saves_write_only_the_database() {
        let dir = temp_dir("sqlite-snapshot");
        let mut store = Store::load(&dir).unwrap();
        store.peers.push(test_peer("alice", "default", "Alice"));
        store.save(&dir).unwrap();
        store.save(&dir).unwrap();
        assert!(dir.join("state.db").is_file());
        assert!(!dir.join("state.json").exists());
        let restored = Store::load(&dir).unwrap();
        assert_eq!(restored.identities.len(), 2); // named + anonymous
        assert_eq!(restored.identities[0].id, "default");
        assert_eq!(restored.peers.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An older build's `state.json` export goes stale once saves stop
    /// writing it: loading from the database removes it.
    #[test]
    fn loading_removes_an_old_json_export() {
        let dir = temp_dir("old-export");
        let store = Store::load(&dir).unwrap();
        store.save(&dir).unwrap();
        std::fs::write(dir.join("state.json"), serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        Store::load(&dir).unwrap();
        assert!(!dir.join("state.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The kept connection follows the file: a database removed or replaced
    /// between saves gets the next save, not the old file's open handle.
    #[test]
    fn a_replaced_database_gets_the_next_save() {
        let dir = temp_dir("replaced-db");
        let mut store = Store::load(&dir).unwrap();
        store.save(&dir).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.join(format!("state.db{suffix}")));
        }
        store.peers.push(test_peer("alice", "default", "Alice"));
        store.save(&dir).unwrap();
        assert_eq!(Store::load(&dir).unwrap().peers.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_load_creates_default_identity_and_persists_it() {
        let dir = temp_dir("identity");
        let store = Store::load(&dir).unwrap();
        assert_eq!(store.identities.len(), 2); // named + anonymous
        assert_eq!(store.identities[0].id, "default");
        assert!(store.identities[0].public_key.is_some());
        assert!(dir.join("state.db").is_file());
        assert!(dir.join("identity-default.key").is_file());

        let reloaded = Store::load(&dir).unwrap();
        assert_eq!(reloaded.identities, store.identities);
        assert!(reloaded.peers.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_resolution_matches_name_alias_and_endpoint() {
        let dir = temp_dir("resolve");
        let mut store = Store::load(&dir).unwrap();
        store.peers.push(idfon_protocol::Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: "peer-1".into(),
            identity: "default".into(),
            name: "Alice".into(),
            endpoint_id: Some("ep-1".into()),
            endpoint_addr: None,
            devices: Vec::new(),
            aliases: vec!["alice@work".into()],
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        });
        store.save(&dir).unwrap();
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));

        for reference in ["peer-1", "Alice", "alice@work", "ep-1"] {
            let response = dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: "test".into(),
                    method: "peer.resolve".into(),
                    params: serde_json::json!({"ref": reference}),
                },
                &store,
            );
            assert!(response.ok, "resolution failed for {reference}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_resolution_reports_ambiguity() {
        let dir = temp_dir("ambiguous");
        let mut store = Store::load(&dir).unwrap();
        for id in ["peer-1", "peer-2"] {
            store.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: id.into(),
                identity: "default".into(),
                name: "same".into(),
                endpoint_id: None,
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
        }
        store.save(&dir).unwrap();
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let response = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "test".into(),
                method: "peer.resolve".into(),
                params: serde_json::json!({"ref": "same"}),
            },
            &store,
        );
        assert!(!response.ok);
        assert!(matches!(
            response.body,
            ResponseBody::Failure {
                error: ApiError {
                    code: ErrorCode::AmbiguousPeer,
                    ..
                },
                ..
            }
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `live.answer --from` names a contact, not one endpoint: every endpoint
    /// of the contact it resolves to may call, a shared name is refused, and a
    /// bare endpoint id that is no contact still names that one caller.
    /// Security review H10: a save allows direct paths to the identity's
    /// contacts (every device) and own enrolled devices, and nobody else.
    #[cfg(feature = "relay-gate")]
    #[tokio::test]
    async fn saving_allows_direct_paths_to_contacts_only() {
        let endpoint = |byte: u8| iroh::SecretKey::from_bytes(&[byte; 32]).public();
        let (phone, mac, own_ipad, stranger) = (endpoint(1), endpoint(2), endpoint(3), endpoint(4));
        let dir = temp_dir("direct-gates");
        let mut store = Store::load(&dir).unwrap();
        let mut bob = test_peer("bob-account", "default", "bob");
        bob.endpoint_id = Some(phone.to_string());
        bob.devices.push(idfon_protocol::PeerDevice {
            endpoint_id: mac.to_string(),
            endpoint_addr: None,
            endpoint_addr_at: None,
            label: None,
            device_class: None,
            capabilities: Vec::new(),
        });
        let mut own = test_peer("my-account", "default", "my iPad");
        own.endpoint_id = Some(own_ipad.to_string());
        store.peers.extend([bob, own]);

        let manager = Arc::new(
            idfon_core::transport::TransportManager::bind_gated(None, None)
                .await
                .unwrap(),
        );
        let gate = manager.direct_gate("default").unwrap();
        store.direct_gates = Some(DirectGates(Arc::clone(&manager)));
        assert!(!gate.is_allowed(&phone), "allowed before the save");
        store.save(&dir).unwrap();
        for allowed in [phone, mac, own_ipad] {
            assert!(gate.is_allowed(&allowed));
        }
        assert!(!gate.is_allowed(&stranger));

        // Removing a contact revokes it at the next save.
        store.peers.retain(|peer| peer.id != "bob-account");
        store.save(&dir).unwrap();
        assert!(!gate.is_allowed(&phone) && !gate.is_allowed(&mac));
        assert!(gate.is_allowed(&own_ipad));
    }

    /// The relay lets in only endpoints it was told of. A person a swap adds
    /// and a contact's new device both come in a message, not an RPC of ours,
    /// and were off the relay until the enrollment's next tick, hours later.
    #[tokio::test(flavor = "multi_thread")]
    async fn people_and_devices_that_come_in_a_message_wake_the_enrollment() {
        no_relay();
        let don = IntroNode::new("wake-enrollment");
        let manager = Arc::new(idfon_core::transport::TransportManager::bind(None, None).await.unwrap());
        don.store.lock().unwrap().known_remotes = Some(KnownRemoteLists(Arc::clone(&manager)));
        let endpoint = || iroh::SecretKey::generate().public().to_string();
        let jane = idfon_core::IdentityKey::generate();
        let (phone, ipad) = (endpoint(), endpoint());
        let sign = |version: u64, endpoints: &[String]| {
            idfon_core::devices::DeviceSet::sign(&jane, version, endpoints)
                .unwrap()
                .encode()
        };
        let first = sign(100, std::slice::from_ref(&phone));

        let shown = don.rpc("contact.export", serde_json::json!({"swap": true}));
        let link = idfon_protocol::vcf::add_link_from_str(shown["link"].as_str().unwrap()).unwrap();
        let mut greeting = from_device(&jane, &phone, &phone, Some(&first), "m1");
        greeting.params["swap"] = link.swap.into();
        greeting.params[REMOTE_ADDR_PARAM] =
            serde_json::to_string(&EndpointAddr::new(phone.parse::<iroh::EndpointId>().unwrap()))
                .unwrap()
                .into();
        relay_auth::take_poke();
        assert!(dispatch(greeting, &don.store).ok);
        assert_eq!(don.peer(&jane.peer_id()).endpoint_id.as_ref(), Some(&phone));
        assert!(relay_auth::take_poke(), "a swap added her");

        let second = sign(101, &[phone.clone(), ipad.clone()]);
        assert!(dispatch(from_device(&jane, &phone, &phone, Some(&second), "m2"), &don.store).ok);
        assert!(don.peer(&jane.peer_id()).knows_endpoint(&ipad));
        assert!(relay_auth::take_poke(), "her iPad is new");
    }

    /// A save puts the identity's contacts (every device) and own devices,
    /// and nobody else, in its known lane: their messages can't be held up
    /// behind strangers' streams.
    #[tokio::test]
    async fn saving_fills_the_known_lane_with_contacts_only() {
        no_relay();
        let endpoint = |byte: u8| iroh::SecretKey::from_bytes(&[byte; 32]).public();
        let (phone, mac, own_ipad, stranger) = (endpoint(1), endpoint(2), endpoint(3), endpoint(4));
        let dir = temp_dir("known-lane");
        let mut store = Store::load(&dir).unwrap();
        let mut bob = test_peer("bob-account", "default", "bob");
        bob.endpoint_id = Some(phone.to_string());
        bob.devices.push(idfon_protocol::PeerDevice {
            endpoint_id: mac.to_string(),
            endpoint_addr: None,
            endpoint_addr_at: None,
            label: None,
            device_class: None,
            capabilities: Vec::new(),
        });
        let mut own = test_peer("my-account", "default", "my iPad");
        own.endpoint_id = Some(own_ipad.to_string());
        store.peers.extend([bob, own]);

        let manager = Arc::new(idfon_core::transport::TransportManager::bind(None, None).await.unwrap());
        let known = manager.known_remotes("default");
        store.known_remotes = Some(KnownRemoteLists(Arc::clone(&manager)));
        store.save(&dir).unwrap();
        for contact in [phone, mac, own_ipad] {
            assert!(known.contains(&contact));
        }
        assert!(!known.contains(&stranger));
        // The bound endpoint reads the same list.
        assert!(manager.current("default").unwrap().known_remotes().contains(&phone));

        store.peers.retain(|peer| peer.id != "bob-account");
        store.save(&dir).unwrap();
        assert!(!known.contains(&phone) && !known.contains(&mac));
        assert!(known.contains(&own_ipad));
        // Only a change wakes the relay enrollment, not every save.
        assert!(!known.set([own_ipad]) && known.set([own_ipad, phone]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn answer_callers_resolve_from_to_the_contacts_endpoints() {
        let endpoint = |byte: u8| iroh::SecretKey::from_bytes(&[byte; 32]).public().to_string();
        let (phone, mac, other, stranger) = (endpoint(1), endpoint(2), endpoint(3), endpoint(4));
        let dir = temp_dir("answer-callers");
        let mut store = Store::load(&dir).unwrap();
        let mut bob = test_peer("bob-account", "default", "bob");
        bob.endpoint_id = Some(phone.clone());
        bob.aliases = vec!["robert".into()];
        bob.devices.push(idfon_protocol::PeerDevice {
            endpoint_id: mac.clone(),
            endpoint_addr: None,
            endpoint_addr_at: None,
            label: None,
            device_class: None,
            capabilities: Vec::new(),
        });
        let mut carol = test_peer("carol-account", "default", "carol");
        carol.endpoint_id = Some(other.clone());
        carol.aliases = vec!["robert".into()];
        let endpointless = test_peer("dave-account", "default", "dave");
        store.peers.extend([bob, carol, endpointless]);

        let mut bobs = vec![phone.clone(), mac.clone()];
        bobs.sort();
        for reference in ["bob", "bob-account", phone.as_str(), mac.as_str()] {
            let callers = answer_callers(&store, "default", Some(reference)).unwrap();
            assert_eq!(callers, bobs, "from {reference}");
        }
        let mut everyone = vec![phone.clone(), mac.clone(), other.clone()];
        everyone.sort();
        assert_eq!(answer_callers(&store, "default", None).unwrap(), everyone);
        assert_eq!(
            answer_callers(&store, "default", Some(&stranger)).unwrap(),
            vec![stranger.clone()]
        );
        assert_eq!(
            answer_callers(&store, "default", Some("robert")).unwrap_err().0,
            ErrorCode::AmbiguousPeer
        );
        assert_eq!(
            answer_callers(&store, "default", Some("nobody")).unwrap_err().0,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            answer_callers(&store, "default", Some("dave")).unwrap_err().0,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            answer_callers(&store, "other-identity", Some("bob")).unwrap_err().0,
            ErrorCode::InvalidRequest,
            "another identity's contacts are not searched"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn room_lifecycle_persists_and_retries_dedupe_per_member() {
        let dir = temp_dir("room-lifecycle");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: "peer-b".into(),
                identity: "default".into(),
                name: "Bob".into(),
                endpoint_id: Some("endpoint-b".into()),
                endpoint_addr: Some("{}".into()),
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: "peer-b".into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let create = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "create".into(),
                method: "room.create".into(),
                params: serde_json::json!({"id":"r_test","name":"design","members":["Bob"]}),
            },
            &store,
        );
        let result = |response: Response| match response.body {
            ResponseBody::Success { result, .. } => result,
            ResponseBody::Failure { error, .. } => panic!("request failed: {}", error.message),
        };
        assert!(create.ok);
        assert_eq!(result(create)["room"]["members"][0], "peer-b");

        let reloaded = Store::load(&dir).unwrap();
        assert_eq!(reloaded.rooms[0].id, "r_test");
        assert_eq!(reloaded.rooms[0].members, ["peer-b"]);

        let send = |id: &str| {
            dispatch(
                Request {
                    version: PROTOCOL_VERSION,
                    id: id.into(),
                    method: "room.send".into(),
                    params: serde_json::json!({"room":"design","text":"hello","idempotency_key":"room-key"}),
                },
                &store,
            )
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (first, second) = runtime.block_on(async { (send("send-1"), send("send-2")) });
        assert!(first.ok && second.ok);
        assert_eq!(result(first)["operation_ids"], result(second)["operation_ids"]);
        drop(runtime);

        let leave = dispatch(
            Request {
                version: PROTOCOL_VERSION,
                id: "leave".into(),
                method: "room.leave".into(),
                params: serde_json::json!({"room":"design"}),
            },
            &store,
        );
        assert_eq!(result(leave)["removed"], true);
        assert!(Store::load(&dir).unwrap().rooms.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A durable group message is an outbox item per member: an unreachable
    /// member's send waits (Queued) instead of failing, `deliveries` names it
    /// so the app can ring that member's doorbell, and resuming the room
    /// delivers it once the member is reachable, exactly once.
    #[test]
    fn durable_room_sends_wait_per_member_until_reachable() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("room-outbox");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        // Bob: a real endpoint id, but no address yet, so every dial fails.
        let bob_dir = temp_dir("room-outbox-bob");
        let (bob, bob_endpoint) = {
            let bob_store = Store::load(&bob_dir).unwrap();
            let endpoint_key = bob_store.endpoint_key("default").unwrap();
            let endpoint = iroh::SecretKey::from_bytes(&endpoint_key.to_bytes()).public();
            (bob_store.identity_key("default").unwrap().peer_id(), endpoint)
        };
        {
            let mut state = store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: bob.clone(),
                identity: "default".into(),
                name: "bob".into(),
                endpoint_id: None,
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: bob.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let rpc = |method: &str, params: serde_json::Value| -> serde_json::Value {
            let response = dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &store,
                Some(&transport),
            );
            match response.body {
                ResponseBody::Success { result, .. } => result,
                ResponseBody::Failure { error, .. } => panic!("{method} failed: {}", error.message),
            }
        };
        let status = |operation_id: &str| -> idfon_protocol::OperationStatus {
            let state = store.lock().unwrap();
            state
                .operations
                .iter()
                .find(|op| op.operation_id == operation_id)
                .unwrap()
                .status
                .clone()
        };
        rpc(
            "room.create",
            serde_json::json!({"id": "r_crew", "name": "crew", "members": ["bob"]}),
        );

        let sent = rpc(
            "room.send",
            serde_json::json!({
            "room": "r_crew", "text": "climbing at 7?", "idempotency_key": "k-room", "durable": true, "retries": 0}),
        );
        let plain = rpc(
            "room.send",
            serde_json::json!({
            "room": "r_crew", "text": "ping", "idempotency_key": "k-room-plain", "retries": 0}),
        );
        assert_eq!(
            sent["deliveries"][0]["peer"],
            bob.as_str(),
            "each member's operation is named"
        );
        let waiting_id = sent["deliveries"][0]["operation_id"].as_str().unwrap().to_owned();
        assert_eq!(sent["operation_ids"][0], waiting_id.as_str());
        let plain_id = plain["operation_ids"][0].as_str().unwrap().to_owned();
        wait_for_attempts(&runtime, &store, &waiting_id, 1);
        wait_for_attempts(&runtime, &store, &plain_id, 1);
        assert_eq!(
            status(&waiting_id),
            idfon_protocol::OperationStatus::Queued,
            "durable: not sent yet"
        );
        assert_eq!(
            status(&plain_id),
            idfon_protocol::OperationStatus::Failed,
            "plain: fails as before"
        );

        // Bob becomes reachable; resuming the room (by name) delivers it once.
        {
            let mut state = store.lock().unwrap();
            state.peers[0].endpoint_id = Some(bob_endpoint.to_string());
            state.peers[0].endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(bob_endpoint)).unwrap());
        }
        assert_eq!(
            rpc("operation.resume", serde_json::json!({"target": "crew"})),
            serde_json::json!({"resumed": 1})
        );
        assert_eq!(
            rpc("operation.resume", serde_json::json!({"target": "r_crew"})),
            serde_json::json!({"resumed": 0}),
            "claimed once"
        );
        wait_for_attempts(&runtime, &store, &waiting_id, 2);
        assert_eq!(status(&waiting_id), idfon_protocol::OperationStatus::Delivered);
        let delivered = fake.messages();
        assert_eq!(delivered.len(), 1);
        assert!(
            matches!(&delivered[0].content, idfon_protocol::MessageContent::Text { text } if text == "climbing at 7?")
        );
        assert_eq!(delivered[0].conversation.as_deref(), Some("r_crew"));
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(bob_dir).ok();
    }

    /// The outbox: a durable send to an unreachable peer is "not sent yet"
    /// (Queued), not Failed; `operation.resume` delivers it once the peer is
    /// reachable, exactly once. A plain send still fails as before.
    #[test]
    fn durable_sends_wait_in_the_outbox_until_the_peer_is_reachable() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("outbox");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        // Bob: a real endpoint id, but no address yet — every dial fails.
        let bob_dir = temp_dir("outbox-bob");
        let (bob, bob_endpoint) = {
            let bob_store = Store::load(&bob_dir).unwrap();
            let endpoint_key = bob_store.endpoint_key("default").unwrap();
            let endpoint = iroh::SecretKey::from_bytes(&endpoint_key.to_bytes()).public();
            (bob_store.identity_key("default").unwrap().peer_id(), endpoint)
        };
        {
            let mut state = store.lock().unwrap();
            state.peers.push(idfon_protocol::Peer {
                device_set: None,
                doorbell_key: None,
                doorbell_key_issued_at: None,
                endpoint_addr_at: None,
                id: bob.clone(),
                identity: "default".into(),
                name: "bob".into(),
                endpoint_id: None,
                endpoint_addr: None,
                devices: Vec::new(),
                aliases: Vec::new(),
                ring_score: None,
                call_mode: None,
                pinned: false,
                instant_call: false,
                tags: Vec::new(),
                visibility: None,
                introduced_by: None,
                share: None,
            });
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: bob.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let rpc = |method: &str, params: serde_json::Value| -> serde_json::Value {
            let response = dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &store,
                Some(&transport),
            );
            match response.body {
                ResponseBody::Success { result, .. } => result,
                ResponseBody::Failure { error, .. } => panic!("{method} failed: {}", error.message),
            }
        };
        let status = |operation_id: &str| -> idfon_protocol::OperationStatus {
            let state = store.lock().unwrap();
            state
                .operations
                .iter()
                .find(|op| op.operation_id == operation_id)
                .unwrap()
                .status
                .clone()
        };

        let waiting = rpc(
            "message.send",
            serde_json::json!({
            "to": bob, "text": "see you at 6", "idempotency_key": "k-durable", "durable": true, "retries": 0}),
        );
        let plain = rpc(
            "message.send",
            serde_json::json!({
            "to": bob, "text": "ping", "idempotency_key": "k-plain", "retries": 0}),
        );
        let waiting_id = waiting["operation_id"].as_str().unwrap().to_owned();
        let plain_id = plain["operation_id"].as_str().unwrap().to_owned();
        wait_for_attempts(&runtime, &store, &waiting_id, 1);
        wait_for_attempts(&runtime, &store, &plain_id, 1);
        assert_eq!(
            status(&waiting_id),
            idfon_protocol::OperationStatus::Queued,
            "durable: not sent yet"
        );
        assert_eq!(
            status(&plain_id),
            idfon_protocol::OperationStatus::Failed,
            "plain: fails as before"
        );
        assert!(fake.messages().is_empty());
        // Put off after the failed round: 5 s, then doubling.
        let put_off = |operation_id: &str| {
            let state = store.lock().unwrap();
            let operation = state
                .operations
                .iter()
                .find(|op| op.operation_id == operation_id)
                .unwrap()
                .clone();
            (
                operation.attempts,
                operation.next_attempt_at.map(|at| at.saturating_sub(now_secs())),
            )
        };
        assert!(
            matches!(put_off(&waiting_id), (1, Some(4..=5))),
            "{:?}",
            put_off(&waiting_id)
        );
        // A resume without a target leaves a queue that is put off alone.
        assert_eq!(rpc("operation.resume", serde_json::json!({}))["resumed"], 0);
        // Still unreachable: a resume aimed at bob tries at once and puts it
        // back in the outbox, put off longer.
        assert_eq!(
            rpc("operation.resume", serde_json::json!({"target": "bob"}))["resumed"],
            1
        );
        wait_for_attempts(&runtime, &store, &waiting_id, 2);
        assert_eq!(status(&waiting_id), idfon_protocol::OperationStatus::Queued);
        assert!(
            matches!(put_off(&waiting_id), (2, Some(9..=10))),
            "{:?}",
            put_off(&waiting_id)
        );

        // Bob becomes reachable, and the put-off has run out; two
        // overlapping triggers deliver it once.
        {
            let mut state = store.lock().unwrap();
            state.peers[0].endpoint_id = Some(bob_endpoint.to_string());
            state.peers[0].endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(bob_endpoint)).unwrap());
            for mut operation in state.operations.iter_mut() {
                if operation.next_attempt_at.is_some() {
                    operation.next_attempt_at = Some(now_secs() - 1);
                }
            }
        }
        assert_eq!(
            rpc("operation.resume", serde_json::json!({})),
            serde_json::json!({"resumed": 1})
        );
        assert_eq!(
            rpc("operation.resume", serde_json::json!({})),
            serde_json::json!({"resumed": 0}),
            "claimed once"
        );
        wait_for_attempts(&runtime, &store, &waiting_id, 3);
        assert_eq!(status(&waiting_id), idfon_protocol::OperationStatus::Delivered);
        assert_eq!(
            status(&plain_id),
            idfon_protocol::OperationStatus::Failed,
            "a failed plain send is not resumed"
        );
        let sent = fake.messages();
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].content, idfon_protocol::MessageContent::Text { text } if text == "see you at 6"));
        // The status changes are events the app can follow, with the message id.
        let state = store.lock().unwrap();
        assert!(state
            .events
            .iter()
            .any(|event| event.r#type == "operation.state_changed"
                && event.data["operation_id"] == waiting_id.as_str()
                && event.data["status"] == "delivered"
                && event.data["message_id"].is_string()));
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(bob_dir).unwrap();
    }

    /// A store written before received records took `op_in_` ids can hold
    /// one with a queued send's id, ahead of it: `operation.get` showed the
    /// send delivered and `operation.cancel` missed it. Both find the send.
    #[test]
    fn operation_lookups_find_the_send_before_an_old_received_record() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("operation-lookup");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let bob_dir = temp_dir("operation-lookup-bob");
        let bob = Store::load(&bob_dir)
            .unwrap()
            .identity_key("default")
            .unwrap()
            .peer_id();
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer(&bob, "default", "bob"));
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: bob.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let send = dispatch_with_transport(
            rpc(
                "message.send",
                serde_json::json!({"to": bob, "text": "queued", "idempotency_key": "k", "durable": true, "retries": 0}),
            ),
            &store,
            Some(&transport),
        );
        let operation_id = result_of(&send)["operation_id"].as_str().unwrap().to_owned();
        // Its first attempt finds no address and leaves it queued.
        runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(600)));
        {
            let mut state = store.lock().unwrap();
            let mut received = state
                .operations
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap()
                .clone();
            received.outbound = None;
            received.status = idfon_protocol::OperationStatus::Delivered;
            state.operations.insert(0, received);
        }

        let got = dispatch(
            rpc("operation.get", serde_json::json!({"operation_id": operation_id})),
            &store,
        );
        assert_ne!(result_of(&got)["operation"]["status"], "delivered");
        let cancel = dispatch(
            rpc("operation.cancel", serde_json::json!({"operation_id": operation_id})),
            &store,
        );
        assert_eq!(result_of(&cancel)["status"], "cancelled");
        let state = store.lock().unwrap();
        let send = state
            .operations
            .iter()
            .find(|operation| operation.outbound.is_some())
            .unwrap();
        assert_eq!(send.status, idfon_protocol::OperationStatus::Cancelled);
        drop(state);

        // WARNING: Regression Zone. An attempt in flight when the cancel
        // came ends by queueing the message again; the cancel stands (a
        // later resume sent what the user deleted). Check: this test.
        let mut state = store.lock().unwrap();
        set_operation_status(
            &mut state,
            &operation_id,
            "default",
            idfon_protocol::OperationStatus::Queued,
        );
        let send = state
            .operations
            .iter()
            .find(|operation| operation.outbound.is_some())
            .unwrap();
        assert_eq!(send.status, idfon_protocol::OperationStatus::Cancelled);
        drop(state);
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(bob_dir).ok();
    }

    /// Every store numbers its sends from `msg_1`, so a received message
    /// can carry the id of one of our own. Its record took the same
    /// operation id and, coming first, hid the queued send from every
    /// resume: the message was never sent.
    #[test]
    fn a_received_message_never_shadows_a_queued_send() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("outbox-collision");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        // Bob: another fresh store, so his ids start at `msg_1` too.
        let bob_dir = temp_dir("outbox-collision-bob");
        let mut bob_store = Store::load(&bob_dir).unwrap();
        let bob_key = bob_store.identity_key("default").unwrap();
        let bob = bob_key.peer_id();
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer(&bob, "default", "bob"));
            for capability in [
                idfon_protocol::Capability::MessageSend,
                idfon_protocol::Capability::MessageReceive,
            ] {
                state.grants.push(idfon_protocol::CapabilityGrant {
                    capability,
                    identity: "default".into(),
                    subject: bob.clone(),
                    conversation: None,
                    active_at: "0".into(),
                    expires_at: None,
                    revision: 1,
                    revoked_at: None,
                    ticket_id: None,
                });
            }
        }
        // Bob's first message went to someone else; we get his second.
        assert_eq!(bob_store.next_message_id(), "msg_1");
        let theirs = bob_store.next_message_id();
        let received = dispatch(signed_text(&bob_key, &theirs, "hello", "k-bob", None), &store);
        let received_operation = result_of(&received)["operation_id"].as_str().unwrap().to_owned();

        // Our first send takes the same message id, and waits: no address.
        let send = dispatch_with_transport(
            rpc(
                "message.send",
                serde_json::json!({"to": bob, "text": "hello back", "idempotency_key": "k-ours", "durable": true, "retries": 0}),
            ),
            &store,
            Some(&transport),
        );
        let sent = result_of(&send).clone();
        assert_eq!(sent["message_id"], theirs.as_str(), "the ids collide");
        let operation_id = sent["operation_id"].as_str().unwrap().to_owned();
        assert_ne!(operation_id, received_operation, "but the operations do not");
        wait_for_attempts(&runtime, &store, &operation_id, 1);
        assert!(fake.messages().is_empty(), "queued: bob has no address yet");

        // Bob becomes reachable: the queued send goes out.
        {
            let endpoint = endpoint_of(&bob_key);
            let mut state = store.lock().unwrap();
            state.peers[0].endpoint_id = Some(endpoint.to_string());
            state.peers[0].endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap());
        }
        assert_eq!(resume_queued(&store, &transport, Some(&bob), None, false, 1), 1);
        wait_for_attempts(&runtime, &store, &operation_id, 2);
        let delivered = fake.messages();
        assert_eq!(delivered.len(), 1, "the queued send was sent");
        assert!(matches!(&delivered[0].content, idfon_protocol::MessageContent::Text { text } if text == "hello back"));
        let state = store.lock().unwrap();
        let ours = state
            .operations
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .unwrap();
        assert_eq!(ours.status, idfon_protocol::OperationStatus::Delivered);
        drop(state);

        // A store from before `op_in_`: the received record holds our send's
        // id and comes first. The send is still the one resumed.
        wait_until(&runtime, "the round ends", || {
            store.lock().unwrap().run.outbox_rounds.is_empty()
        });
        {
            let mut state = store.lock().unwrap();
            let mut old = state.operations[0].clone();
            assert!(old.outbound.is_none(), "the received record");
            old.operation_id = "op_msg_9".into();
            let mut queued = ours_like(&state, &operation_id);
            queued.operation_id = "op_msg_9".into();
            queued.status = idfon_protocol::OperationStatus::Queued;
            state.operations = vec![old, queued].into();
        }
        assert_eq!(resume_queued(&store, &transport, None, None, false, 1), 1);
        wait_for_attempts(&runtime, &store, "op_msg_9", 1);
        assert_eq!(fake.messages().len(), 2, "sent despite the older record");
        let state = store.lock().unwrap();
        assert_eq!(state.operations[0].status, idfon_protocol::OperationStatus::Delivered);
        assert_eq!(state.operations[1].status, idfon_protocol::OperationStatus::Delivered);
        drop(state);
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(bob_dir).ok();
    }

    fn ours_like(state: &Store, operation_id: &str) -> idfon_protocol::Operation {
        state
            .operations
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .unwrap()
            .clone()
    }

    /// How many send attempts on `operation_id` have ended. Each one leaves
    /// `Transmitting` with an `operation.state_changed` event; a new send's
    /// first `Queued` has none, so a durable send back in the outbox is told
    /// apart from one not tried yet.
    fn ended_attempts(store: &Arc<Mutex<Store>>, operation_id: &str) -> usize {
        let state = store.lock().unwrap();
        state
            .events
            .iter()
            .filter(|event| {
                event.r#type == "operation.state_changed"
                    && event.data["operation_id"] == operation_id
                    && event.data["status"] != "transmitting"
            })
            .count()
    }

    /// Waits until `attempts` send attempts on `operation_id` have ended,
    /// then the caller checks how they ended. A fixed sleep was too short
    /// under the parallel suite.
    fn wait_for_attempts(
        runtime: &tokio::runtime::Runtime,
        store: &Arc<Mutex<Store>>,
        operation_id: &str,
        attempts: usize,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ended_attempts(store, operation_id) < attempts {
            assert!(
                std::time::Instant::now() < deadline,
                "{operation_id}: {attempts} send attempt(s) did not end in 10 s"
            );
            runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(20)));
        }
    }

    /// Polls `done` until it holds, for at most 10 s.
    fn wait_until(runtime: &tokio::runtime::Runtime, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}: not within 10 s");
            runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(20)));
        }
    }

    /// A store, a fake transport and a contact `bob` we may message.
    fn outbox_fixture(name: &str) -> (PathBuf, Arc<Mutex<Store>>, FakeTransport, Arc<TransportMode>, String) {
        let dir = temp_dir(name);
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        let bob_key = idfon_core::IdentityKey::generate();
        let bob = bob_key.peer_id();
        {
            let mut state = store.lock().unwrap();
            let mut peer = test_peer(&bob, DEFAULT_IDENTITY, "bob");
            let endpoint = endpoint_of(&bob_key);
            peer.endpoint_id = Some(endpoint.to_string());
            peer.endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap());
            state.peers.push(peer);
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: DEFAULT_IDENTITY.into(),
                subject: bob.clone(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        (dir, store, fake, transport, bob)
    }

    /// An outbox item for `target` as an older build may have left it.
    fn stored_send(
        id: &str,
        key: &str,
        target: &str,
        status: idfon_protocol::OperationStatus,
    ) -> idfon_protocol::Operation {
        let signer = idfon_core::IdentityKey::generate();
        let envelope = idfon_core::sign_message(
            &signer,
            "endpoint-a",
            id,
            idfon_protocol::MessageContent::Text { text: id.into() },
            key,
            None,
        )
        .unwrap();
        idfon_protocol::Operation {
            identity: DEFAULT_IDENTITY.into(),
            operation_id: id.into(),
            method: "message.send".into(),
            status,
            target: Some(target.into()),
            request_fingerprint: None,
            created_at: now(),
            updated_at: now(),
            idempotency_key: Some(key.into()),
            message_id: Some(id.into()),
            outbound: Some(envelope),
            delivery: None,
            durable: true,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        }
    }

    fn operation_named(store: &Arc<Mutex<Store>>, id: &str) -> idfon_protocol::Operation {
        store
            .lock()
            .unwrap()
            .operations
            .iter()
            .find(|operation| operation.operation_id == id)
            .unwrap()
            .clone()
    }

    /// A peer's outbox goes one item at a time, in queue order. While the
    /// peer is unreachable only the head is tried (each new send makes the
    /// queue due and tries the head again; the items behind it wait), and
    /// once the peer is reachable the items leave in the order they were
    /// queued: a later control never lands before an earlier one.
    #[test]
    fn a_peers_outbox_goes_in_order_one_at_a_time() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (dir, store, fake, transport, bob) = outbox_fixture("outbox-order");
        fake.set_mode(idfon_core::transport::FakeMode::Fail);
        let mut ids = Vec::new();
        for (index, text) in ["one", "two", "three"].into_iter().enumerate() {
            let sent = dispatch_with_transport(
                rpc(
                    "message.send",
                    serde_json::json!({"to": bob, "text": text, "idempotency_key": format!("k-{text}"), "durable": true, "retries": 0}),
                ),
                &store,
                Some(&transport),
            );
            ids.push(result_of(&sent)["operation_id"].as_str().unwrap().to_owned());
            wait_until(&runtime, "the round ends", || {
                fake.attempts() == index + 1 && store.lock().unwrap().run.outbox_rounds.is_empty()
            });
        }
        assert_eq!(fake.attempts(), 3, "the head each time, never the items behind it");
        assert_eq!(operation_named(&store, &ids[0]).attempts, 3);
        for id in &ids[1..] {
            let operation = operation_named(&store, id);
            assert_eq!(
                (operation.status, operation.attempts),
                (idfon_protocol::OperationStatus::Queued, 0)
            );
        }
        fake.set_mode(idfon_core::transport::FakeMode::Deliver);
        assert_eq!(resume_queued(&store, &transport, Some(&bob), None, false, 1), 3);
        wait_until(&runtime, "all delivered", || {
            ids.iter()
                .all(|id| operation_named(&store, id).status == idfon_protocol::OperationStatus::Delivered)
        });
        let texts: Vec<String> = fake
            .messages()
            .into_iter()
            .map(|message| {
                let idfon_protocol::MessageContent::Text { text } = message.content;
                text
            })
            .collect();
        assert_eq!(texts, ["one", "two", "three"]);
        let head = operation_named(&store, &ids[0]);
        assert_eq!(
            (head.attempts, head.next_attempt_at),
            (0, None),
            "delivered: no round counts"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A durable send undelivered past the outbox's age limit ends failed
    /// (`too_old`) instead of being tried for ever, and the next one goes.
    #[test]
    fn an_outbox_item_past_the_age_limit_ends_failed() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (dir, store, fake, transport, bob) = outbox_fixture("outbox-age");
        {
            let mut state = store.lock().unwrap();
            let mut old = stored_send("old", "k-old", &bob, idfon_protocol::OperationStatus::Queued);
            old.created_at = (now_secs() - OUTBOX_MAX_AGE_SECS - 60).to_string();
            state.operations.push(old);
            let mut unreadable = stored_send(
                "unreadable",
                "k-unreadable",
                &bob,
                idfon_protocol::OperationStatus::Queued,
            );
            unreadable.created_at = "yesterday".into();
            state.operations.push(unreadable);
            state.operations.push(stored_send(
                "fresh",
                "k-fresh",
                &bob,
                idfon_protocol::OperationStatus::Queued,
            ));
        }
        assert_eq!(resume_queued(&store, &transport, Some(&bob), None, false, 1), 3);
        wait_until(&runtime, "the fresh one delivered", || {
            operation_named(&store, "fresh").status == idfon_protocol::OperationStatus::Delivered
        });
        for id in ["old", "unreadable"] {
            let operation = operation_named(&store, id);
            assert_eq!(operation.status, idfon_protocol::OperationStatus::Failed);
            assert_eq!(operation.failure.as_deref(), Some("too_old"));
        }
        assert_eq!(fake.messages().len(), 1, "only the fresh one left");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Durable sends an older build failed (no `failure`) are healed at
    /// start and on resume: one the user sent again since (the apps resend a
    /// failed bubble as `<message key>:<uuid>`) is cancelled as superseded,
    /// one made within two days goes back to its queue and is delivered, an
    /// older one is marked `too_old` (the user may have deleted it: older
    /// builds never told the daemon). A failure with a reason stays.
    #[test]
    fn failed_sends_an_older_build_left_are_healed() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (dir, store, fake, transport, bob) = outbox_fixture("outbox-heal");
        let failed = idfon_protocol::OperationStatus::Failed;
        {
            let mut state = store.lock().unwrap();
            state
                .operations
                .push(stored_send("lost", "ios-a", &bob, failed.clone()));
            state
                .operations
                .push(stored_send("retried", "ios-b", &bob, failed.clone()));
            let mut old = stored_send("old", "ios-c", &bob, failed.clone());
            old.created_at = (now_secs() - HEAL_REQUEUE_MAX_AGE_SECS - 60).to_string();
            state.operations.push(old);
            let mut refused = stored_send("refused", "ios-d", &bob, failed.clone());
            refused.failure = Some("refused".into());
            state.operations.push(refused);
            // The user tapped "try again" on the second: a new send of it.
            state.operations.push(stored_send(
                "retry",
                "ios-b:6F9619FF-8B86-D011-B42D-00C04FC964FF",
                &bob,
                idfon_protocol::OperationStatus::Delivered,
            ));
        }
        let resumed = dispatch_with_transport(
            rpc("operation.resume", serde_json::json!({"target": bob})),
            &store,
            Some(&transport),
        );
        assert_eq!(result_of(&resumed)["resumed"], 1, "the lost one goes back to its queue");
        wait_until(&runtime, "the lost one delivered", || {
            operation_named(&store, "lost").status == idfon_protocol::OperationStatus::Delivered
        });
        assert_eq!(
            operation_named(&store, "retried").status,
            idfon_protocol::OperationStatus::Cancelled,
            "superseded by the user's own retry"
        );
        let old = operation_named(&store, "old");
        assert_eq!((old.status, old.failure.as_deref()), (failed.clone(), Some("too_old")));
        assert_eq!(operation_named(&store, "refused").status, failed);
        assert_eq!(fake.messages().len(), 1);
        // Healed once: nothing left to heal.
        let before = fake.messages().len();
        heal_failed_sends(&store);
        assert_eq!(resume_queued(&store, &transport, Some(&bob), None, false, 1), 0);
        assert_eq!(fake.messages().len(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The waits double from 5 s and stay at five minutes, however long the
    /// peer is away: someone back online without a word (a Mac that woke,
    /// presence off) gets what waited within that.
    #[test]
    fn an_outbox_item_is_tried_at_least_every_five_minutes() {
        let waits: Vec<u64> = (1..=9).map(outbox_retry_after).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        assert_eq!(outbox_retry_after(u32::MAX), 300);
    }

    /// A next try further ahead than the longest backoff came from a clock
    /// since set back (or a build that waited up to an hour): it is due now,
    /// not after the jump.
    #[test]
    fn a_next_try_past_the_longest_backoff_is_due() {
        let now = now_secs();
        let mut item = stored_send("a", "ios-a", "bob", idfon_protocol::OperationStatus::Queued);
        assert!(!outbox_item_waits(&item, now), "never tried");
        item.next_attempt_at = Some(now + 60);
        assert!(outbox_item_waits(&item, now));
        item.next_attempt_at = Some(now + OUTBOX_MAX_RETRY_SECS);
        assert!(outbox_item_waits(&item, now), "the longest backoff");
        item.next_attempt_at = Some(now + OUTBOX_MAX_RETRY_SECS + 1);
        assert!(!outbox_item_waits(&item, now), "the clock went back");
        item.next_attempt_at = Some(now - 1);
        assert!(!outbox_item_waits(&item, now));
    }

    /// A round that ends abnormally (a panic, or its task dropped mid-send)
    /// puts the item it claimed back at the head of its queue, so later
    /// items don't overtake it; another queue's claim stays.
    #[test]
    fn a_round_dropped_mid_send_puts_its_item_back() {
        let dir = temp_dir("outbox-drop");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transmitting = idfon_protocol::OperationStatus::Transmitting;
        {
            let mut state = store.lock().unwrap();
            state
                .operations
                .push(stored_send("claimed", "ios-a", "bob", transmitting.clone()));
            state
                .operations
                .push(stored_send("other", "ios-b", "carol", transmitting.clone()));
            state.run.outbox_rounds.insert((DEFAULT_IDENTITY.into(), "bob".into()));
        }
        drop(OutboxRound {
            store: Arc::clone(&store),
            queue: Some((DEFAULT_IDENTITY.into(), "bob".into())),
        });
        assert_eq!(
            operation_named(&store, "claimed").status,
            idfon_protocol::OperationStatus::Queued
        );
        assert_eq!(operation_named(&store, "other").status, transmitting);
        assert!(store.lock().unwrap().run.outbox_rounds.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A queued send leaves with the peer's newest good capability ticket:
    /// one a later send carried (the app passes the current ticket with
    /// every send) replaces the queued one, and one that expired in the
    /// outbox is dropped (the receiver refuses an expired ticket even when
    /// its grant would let the message in). Signed again either way.
    #[test]
    fn a_queued_send_leaves_with_a_current_capability_ticket() {
        let dir = temp_dir("outbox-ticket");
        let store = Store::load(&dir).unwrap();
        let ours = store.identity_key(DEFAULT_IDENTITY).unwrap();
        let bob_key = idfon_core::IdentityKey::generate();
        let bob = bob_key.peer_id();
        let ticket = |id: &str, expires: &str| {
            idfon_core::TicketSpec::new(id)
                .subject(ours.peer_id())
                .grant(idfon_protocol::Capability::MessageReceive)
                .expires_at(expires)
                .issue(&bob_key)
                .unwrap()
        };
        let send = |id: &str, ticket: Option<idfon_core::CapabilityTicket>, status| {
            let envelope = idfon_core::sign_message_with_ticket(
                &ours,
                "endpoint-a",
                id,
                idfon_protocol::MessageContent::Text { text: id.into() },
                id,
                None,
                ticket,
            )
            .unwrap();
            idfon_protocol::Operation {
                outbound: Some(envelope),
                ..stored_send(id, id, &bob, status)
            }
        };
        let mut state = store;
        let expired = ticket("t-old", "2001-01-01T00:00:00Z");
        let queued = send("queued", Some(expired), idfon_protocol::OperationStatus::Queued);
        state.operations.push(queued.clone());
        let refreshed = refresh_outbound(&state, &queued).expect("the expired ticket goes");
        assert_eq!(refreshed.capability_ticket, None);
        idfon_core::verify_message(&refreshed).expect("signed again");
        let fresh = ticket("t-new", "2999-01-01T00:00:00Z");
        state.operations.push(send(
            "later",
            Some(fresh.clone()),
            idfon_protocol::OperationStatus::Delivered,
        ));
        let refreshed = refresh_outbound(&state, &queued).expect("the newer ticket comes in");
        assert_eq!(refreshed.capability_ticket, Some(fresh.token()));
        idfon_core::verify_message(&refreshed).expect("signed again");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A contact's direct (IP) addresses are dialed and shared for a week
    /// after we learned them, and not at all when that time is unknown
    /// (stored by an older build); the relay and the id always stay. A
    /// message straight from one of their stored devices learns its address
    /// again; one from an endpoint we don't store, or naming another
    /// endpoint, changes nothing.
    #[test]
    fn stale_direct_addresses_are_not_dialed_and_fresh_ones_are_learned() {
        const RELAY: &str = "https://relay.example.test/";
        let key = idfon_core::IdentityKey::generate();
        let endpoint = endpoint_of(&key);
        let address = |ip: &str| {
            serde_json::to_string(
                &EndpointAddr::new(endpoint)
                    .with_relay_url(RELAY.parse().unwrap())
                    .with_ip_addr(ip.parse().unwrap()),
            )
            .unwrap()
        };
        let has_ip = |address: &str| {
            serde_json::from_str::<EndpointAddr>(address)
                .unwrap()
                .addrs
                .iter()
                .any(|addr| addr.is_ip())
        };
        let has_relay = |address: &str| {
            serde_json::from_str::<EndpointAddr>(address)
                .unwrap()
                .addrs
                .iter()
                .any(|addr| addr.is_relay())
        };
        let now = now_secs();
        let old = address("203.0.113.7:4433");
        assert!(has_ip(&fresh_address(&old, Some(now - 3600), now)), "an hour old");
        for at in [None, Some(now - DIRECT_ADDRESS_KEEP_SECS - 1)] {
            let dialed = fresh_address(&old, at, now);
            assert!(!has_ip(&dialed) && has_relay(&dialed), "{at:?}");
        }
        assert_eq!(fresh_address("not an address", None, now), "not an address");

        let dir = temp_dir("direct-addresses");
        let mut state = Store::load(&dir).unwrap();
        let mut peer = test_peer(&key.peer_id(), DEFAULT_IDENTITY, "ana");
        peer.endpoint_id = Some(endpoint.to_string());
        peer.endpoint_addr = Some(old.clone());
        state.peers.push(peer);
        let dialed = |state: &Store| dialable(&state.peers[0]).dial_targets()[0].1.clone();
        assert!(!has_ip(&dialed(&state)), "stored before addresses were dated");
        assert!(
            !has_ip(&peer_card(&state.peers[0]).unwrap().endpoint_addr),
            "nor shared"
        );
        let fresh = address("198.51.100.9:4433");
        assert!(learn_address(&mut state, &key.peer_id(), &endpoint.to_string(), &fresh));
        assert_eq!(state.peers[0].endpoint_addr.as_deref(), Some(fresh.as_str()));
        assert!(has_ip(&dialed(&state)));
        assert!(
            !learn_address(&mut state, &key.peer_id(), &endpoint.to_string(), &fresh),
            "just learned"
        );
        let stranger = endpoint_of(&idfon_core::IdentityKey::generate()).to_string();
        assert!(
            !learn_address(&mut state, &key.peer_id(), &stranger, &fresh),
            "names another endpoint"
        );
        let theirs = serde_json::to_string(&EndpointAddr::new(stranger.parse().unwrap())).unwrap();
        assert!(
            !learn_address(&mut state, &key.peer_id(), &stranger, &theirs),
            "not a stored device"
        );
        assert_eq!(state.peers[0].endpoint_addr.as_deref(), Some(fresh.as_str()));
        state.peers[0].endpoint_addr_at = Some(now - DIRECT_ADDRESS_KEEP_SECS - 1);
        assert!(!has_ip(&dialed(&state)), "a week later");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A store from before numbered migrations runs them once: its received
    /// records under a send's `op_` id are renamed `op_in_`, it ends at the
    /// newest version, and the old markers are no longer written.
    #[test]
    fn an_old_store_migrates_once_to_the_newest_version() {
        let dir = temp_dir("migrate");
        let mut state = Store::load(&dir).unwrap();
        assert_eq!(state.schema_version, SCHEMA_VERSION, "fresh");
        let bob = idfon_core::IdentityKey::generate().peer_id();
        let mut received = stored_send("op_msg_1", "theirs", &bob, idfon_protocol::OperationStatus::Delivered);
        received.outbound = None;
        received.method = "message.receive".into();
        state.operations.push(received);
        state.operations.push(stored_send(
            "op_msg_1",
            "ours",
            &bob,
            idfon_protocol::OperationStatus::Queued,
        ));
        state.schema_version = 0;
        state.save(&dir).unwrap();
        drop(state);
        let state = Store::load(&dir).unwrap();
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        let ids: Vec<(String, bool)> = state
            .operations
            .iter()
            .map(|operation| (operation.operation_id.clone(), operation.outbound.is_some()))
            .collect();
        assert!(ids.contains(&("op_in_msg_1".into(), false)), "{ids:?}");
        assert!(ids.contains(&("op_msg_1".into(), true)), "{ids:?}");
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("ring_score_v1").is_none() && json.get("presets_v1").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Addresses stored before they were dated get the migration's time,
    /// so a contact stored earlier keeps dialing direct for a week.
    #[test]
    fn addresses_stored_before_dates_keep_a_week_from_the_migration() {
        let dir = temp_dir("migrate-addr");
        let key = idfon_core::IdentityKey::generate();
        let endpoint = endpoint_of(&key);
        let has_ip = |addr: &str| {
            serde_json::from_str::<EndpointAddr>(addr)
                .unwrap()
                .addrs
                .iter()
                .any(|a| a.is_ip())
        };
        let old = serde_json::to_string(
            &EndpointAddr::new(endpoint)
                .with_relay_url("https://relay.example.test/".parse().unwrap())
                .with_ip_addr("198.51.100.7:4433".parse().unwrap()),
        )
        .unwrap();
        let mut state = Store::load(&dir).unwrap();
        let mut peer = test_peer(&key.peer_id(), DEFAULT_IDENTITY, "ana");
        peer.endpoint_id = Some(endpoint.to_string());
        peer.endpoint_addr = Some(old);
        state.peers.push(peer);
        state.schema_version = 3;
        state.save(&dir).unwrap();
        drop(state);
        let state = Store::load(&dir).unwrap();
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        assert!(state.peers[0].endpoint_addr_at.is_some(), "dated by the migration");
        assert!(
            has_ip(&dialable(&state.peers[0]).dial_targets()[0].1),
            "still dialed direct"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `operation.find` maps a send's idempotency key back to its operation
    /// (the apps' failed bubbles from older builds kept only the key): this
    /// daemon's own sends only, narrowed by `to`, ambiguous across peers.
    #[test]
    fn operation_find_maps_a_key_to_its_send() {
        let (dir, store, _, _, bob) = outbox_fixture("operation-find");
        let carol = idfon_core::IdentityKey::generate().peer_id();
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer(&carol, DEFAULT_IDENTITY, "carol"));
            state.operations.push(stored_send(
                "to-bob",
                "ios-1",
                &bob,
                idfon_protocol::OperationStatus::Failed,
            ));
            state.operations.push(stored_send(
                "to-carol",
                "ios-1",
                &carol,
                idfon_protocol::OperationStatus::Queued,
            ));
            let mut received = stored_send("received", "ios-2", &bob, idfon_protocol::OperationStatus::Delivered);
            received.outbound = None;
            state.operations.push(received);
        }
        let find = |params: serde_json::Value| dispatch(rpc("operation.find", params), &store);
        let found = find(serde_json::json!({"idempotency_key": "ios-1", "to": "bob"}));
        let found = result_of(&found);
        assert_eq!(found["operation_id"], "to-bob");
        assert_eq!(found["status"], "failed");
        assert_eq!(found["operation"]["operation_id"], "to-bob");
        let by_peer_param = find(serde_json::json!({"idempotency_key": "ios-1", "peer": carol}));
        assert_eq!(result_of(&by_peer_param)["operation_id"], "to-carol");
        let ambiguous = find(serde_json::json!({"idempotency_key": "ios-1"}));
        assert!(
            matches!(&ambiguous.body, ResponseBody::Failure { error, .. } if error.code == ErrorCode::AmbiguousPeer)
        );
        for missing in [
            serde_json::json!({"idempotency_key": "ios-2"}),
            serde_json::json!({"idempotency_key": "ios-1", "to": "nobody"}),
            serde_json::json!({}),
        ] {
            assert!(!find(missing.clone()).ok, "{missing}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A bare message key stands for the whole message (an older build's
    /// bubble kept only `mac-<id>`, and Try Again sent `mac-<id>:<uuid>`,
    /// cancelling the first send): the newest of its sends wins. A key with
    /// a `:` matches only itself.
    #[test]
    fn operation_find_follows_a_message_key_to_its_retries() {
        let (dir, store, _, _, bob) = outbox_fixture("operation-find-retries");
        let status = idfon_protocol::OperationStatus::Queued;
        {
            let mut state = store.lock().unwrap();
            state
                .operations
                .push(stored_send("first-retry", "mac-1:aaaa", &bob, status.clone()));
            state
                .operations
                .push(stored_send("second-retry", "mac-1:bbbb", &bob, status.clone()));
            state
                .operations
                .push(stored_send("other", "mac-10:cccc", &bob, status.clone()));
            state
                .operations
                .push(stored_send("exact", "mac-2", &bob, status.clone()));
            state
                .operations
                .push(stored_send("exact-retry", "mac-2:dddd", &bob, status.clone()));
        }
        let find = |key: &str| {
            let response = dispatch(
                rpc("operation.find", serde_json::json!({"idempotency_key": key, "to": bob})),
                &store,
            );
            response
                .ok
                .then(|| result_of(&response)["operation_id"].as_str().unwrap().to_owned())
        };
        assert_eq!(find("mac-1").as_deref(), Some("second-retry"), "the newest retry");
        assert_eq!(
            find("mac-2").as_deref(),
            Some("exact-retry"),
            "the retry, not the first send it cancelled"
        );
        assert_eq!(find("mac-1:aaaa").as_deref(), Some("first-retry"));
        assert_eq!(find("mac-1:zzzz"), None, "a key with a `:` matches only exactly");
        assert_eq!(find("mac"), None, "a message key matches whole, not as a prefix");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A message from the peer (or a resume aimed at them) makes their
    /// queue due at once, however long it was put off.
    #[test]
    fn a_message_from_the_peer_makes_their_queue_due() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (dir, store, fake, transport, bob) = outbox_fixture("outbox-due");
        {
            let mut state = store.lock().unwrap();
            let mut waiting = stored_send("waiting", "k-waiting", &bob, idfon_protocol::OperationStatus::Queued);
            waiting.attempts = 9;
            waiting.next_attempt_at = Some(now_secs() + OUTBOX_MAX_RETRY_SECS);
            state.operations.push(waiting);
        }
        assert_eq!(resume_queued(&store, &transport, None, None, false, 1), 0, "put off");
        assert_eq!(
            resume_queued(&store, &transport, Some(&bob), Some(DEFAULT_IDENTITY), false, 1),
            1
        );
        wait_until(&runtime, "delivered", || {
            operation_named(&store, "waiting").status == idfon_protocol::OperationStatus::Delivered
        });
        assert_eq!(fake.messages().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A queued send that is cancelled (deleted before it was sent) is never
    /// resumed.
    #[test]
    fn cancelled_outbox_items_are_not_resumed() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("outbox-cancel");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let key = idfon_core::IdentityKey::generate();
        let envelope = idfon_core::sign_message(
            &key,
            "endpoint-a",
            "msg-1",
            idfon_protocol::MessageContent::Text { text: "draft".into() },
            "k-1",
            None,
        )
        .unwrap();
        store.lock().unwrap().operations.push(idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: "op-1".into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Cancelled,
            target: Some("bob".into()),
            request_fingerprint: None,
            created_at: now(),
            updated_at: now(),
            idempotency_key: Some("k-1".into()),
            message_id: Some("msg-1".into()),
            outbound: Some(envelope),
            delivery: None,
            durable: true,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        });
        assert_eq!(resume_queued(&store, &transport, None, None, true, 1), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Startup: a time-bound send (call signal) a previous process left
    /// mid-send is failed, never replayed into a later call; a durable one
    /// (chat message) is resumed.
    #[test]
    fn startup_fails_time_bound_sends_and_resumes_durable_ones() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("outbox-startup");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let key = idfon_core::IdentityKey::generate();
        for (id, durable) in [("signal", false), ("chat", true)] {
            let envelope = idfon_core::sign_message(
                &key,
                "endpoint-a",
                id,
                idfon_protocol::MessageContent::Text { text: id.into() },
                id,
                None,
            )
            .unwrap();
            store.lock().unwrap().operations.push(idfon_protocol::Operation {
                identity: "default".into(),
                operation_id: id.into(),
                method: "message.send".into(),
                status: idfon_protocol::OperationStatus::Transmitting,
                target: Some("bob".into()),
                request_fingerprint: None,
                created_at: now(),
                updated_at: now(),
                idempotency_key: Some(id.into()),
                message_id: Some(id.into()),
                outbound: Some(envelope),
                delivery: None,
                durable,
                attempts: 0,
                next_attempt_at: None,
                failure: None,
            });
        }
        assert_eq!(
            resume_queued(&store, &transport, None, None, true, 1),
            1,
            "only the chat message is resumed"
        );
        let state = store.lock().unwrap();
        let status = |id: &str| {
            state
                .operations
                .iter()
                .find(|op| op.operation_id == id)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(status("signal"), idfon_protocol::OperationStatus::Failed);
        drop(state);
        // The resumed send may still be saving into it.
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A send the receiver refused for good ends Failed even when durable:
    /// the outbox would resend what is refused again. A retryable refusal or
    /// an unreachable peer keeps it in the outbox.
    #[test]
    fn refused_sends_leave_the_outbox() {
        let rejected = |retryable| -> io::Result<idfon_protocol::MessageAck> {
            Err(io::Error::other(idfon_core::transport::TransportError::Rejected(
                idfon_protocol::ApiError {
                    code: ErrorCode::CapabilityDenied,
                    message: "sender lacks message.receive capability".into(),
                    retryable,
                    retry_after_ms: None,
                    next: Vec::new(),
                },
            )))
        };
        let unreachable: io::Result<idfon_protocol::MessageAck> = Err(io::Error::other(
            idfon_core::transport::TransportError::Timeout(std::time::Duration::from_secs(10)),
        ));
        assert_eq!(
            final_send_status(&rejected(false), true),
            idfon_protocol::OperationStatus::Failed
        );
        assert_eq!(
            final_send_status(&rejected(true), true),
            idfon_protocol::OperationStatus::Queued
        );
        assert_eq!(
            final_send_status(&unreachable, true),
            idfon_protocol::OperationStatus::Queued
        );
        assert_eq!(
            final_send_status(&unreachable, false),
            idfon_protocol::OperationStatus::Failed
        );
        assert!(refused(rejected(false).as_ref().unwrap_err()));
        assert!(!refused(unreachable.as_ref().unwrap_err()));
        // Too long to send at all: it went back to the head of the queue and
        // held up the chat for as long as the outbox keeps a message.
        let too_long = io::Error::other(idfon_core::transport::TransportError::MessageTooLarge);
        assert!(refused(&too_long));
        assert_eq!(
            final_send_status(&Err(too_long), true),
            idfon_protocol::OperationStatus::Failed
        );
    }

    #[test]
    fn a_message_too_long_to_receive_is_not_sent() {
        let dir = temp_dir("send-too-long");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer("bob", "default", "Bob"));
            state.grants.push(test_grant("bob", "message.send"));
        }
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let send = |text: String, key: &str| {
            let params = serde_json::json!({"to": "bob", "text": text, "idempotency_key": key, "durable": true});
            send_message(&rpc("message.send", params), &store, Some(&transport))
        };
        let refused = send("x".repeat(idfon_protocol::MAX_FRAME_BYTES), "k1");
        assert!(
            matches!(&refused.body, ResponseBody::Failure { error, .. } if error.message.contains("too long")),
            "{refused:?}"
        );
        assert!(store.lock().unwrap().operations.is_empty(), "nothing waits");
        let sent = send("x".repeat(100_000), "k2");
        assert!(sent.ok, "{sent:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// In a group of six or more, a chat message went out as one broadcast:
    /// a member whose phone slept never got it, and the sender's app, told
    /// of no member's delivery, showed "Not delivered".
    #[test]
    fn chat_messages_and_call_controls_go_to_each_member() {
        let send = |params: serde_json::Value| {
            let text = params["text"].as_str().unwrap().to_owned();
            may_broadcast(&rpc("room.send", params), &text)
        };
        assert!(!send(serde_json::json!({"room": "r", "text": "hi", "durable": true})));
        assert!(send(serde_json::json!({"room": "r", "text": "hi"})));
        let control = idfon_protocol::room_call::RoomCallControl::bare(
            idfon_protocol::room_call::RoomCallAction::Leave,
            "r",
            "call-1",
            1,
        );
        assert!(!send(serde_json::json!({"room": "r", "text": control.encode()})));
    }

    /// Adding a contact's new card is not starting over with them.
    #[test]
    fn adding_a_contact_again_keeps_what_you_set_for_them() {
        let dir = temp_dir("re-add");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let id = idfon_core::IdentityKey::generate().peer_id();
        let mut ann = test_peer(&id, "default", "Ann");
        ann.endpoint_id = Some(id.clone());
        ann.pinned = true;
        ann.instant_call = true;
        ann.ring_score = Some(20);
        ann.tags = vec!["family".into()];
        ann.aliases = vec!["annie".into()];
        ann.doorbell_key = Some("key".into());
        ann.visibility = Some(serde_json::from_value(serde_json::json!({})).unwrap());
        store.lock().unwrap().peers.push(ann.clone());
        let again = |extra: serde_json::Value| {
            let mut params = serde_json::json!({"id": id, "name": "Ann B", "endpoint_id": id});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let answer = rpc_call(&store, "peer.add", params);
            assert!(answer.ok, "{answer:?}");
            store
                .lock()
                .unwrap()
                .peers
                .iter()
                .find(|peer| peer.id == id)
                .unwrap()
                .clone()
        };
        let kept = again(serde_json::json!({}));
        assert_eq!(kept.name, "Ann B");
        assert!(kept.pinned && kept.instant_call);
        assert_eq!((kept.ring_score, &kept.tags), (Some(20), &ann.tags));
        assert!(kept.aliases.contains(&"annie".to_owned()));
        assert_eq!((kept.doorbell_key, kept.visibility), (ann.doorbell_key, ann.visibility));
        let set = again(serde_json::json!({"pinned": false, "ring_score": 50, "tags": ["work"]}));
        assert!(!set.pinned);
        assert_eq!((set.ring_score, set.tags), (Some(50), vec!["work".to_owned()]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// §5.4: a screen capture leaves only for a peer holding `screen.read`
    /// (ungranted capability envelopes are refused by the daemon itself).
    #[test]
    fn screen_captures_need_the_screen_read_grant() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("screen-grant");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            let mut bob = test_peer("bob", "default", "Bob");
            bob.endpoint_id = Some("bob-endpoint".into());
            state.peers.push(bob);
            state.grants.push(idfon_protocol::CapabilityGrant {
                capability: idfon_protocol::Capability::MessageSend,
                identity: "default".into(),
                subject: "bob".into(),
                conversation: None,
                active_at: "0".into(),
                expires_at: None,
                revision: 1,
                revoked_at: None,
                ticket_id: None,
            });
        }
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let rpc = |method: &str, params: serde_json::Value| -> Response {
            dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &store,
                Some(&transport),
            )
        };
        let capture = "IDFON-FILE/1\nname=screenshot.png\nticket=t\nscreen=1";
        let send = |text: &str, key: &str| {
            rpc(
                "message.send",
                serde_json::json!({"to": "bob", "text": text, "idempotency_key": key, "retries": 0}),
            )
        };
        let denied = send(capture, "k1");
        assert!(!denied.ok, "no screen.read grant: refused");
        assert!(format!("{denied:?}").contains("screen.read"));
        assert!(
            send("IDFON-FILE/1\nname=photo.png\nticket=t", "k2").ok,
            "an ordinary file needs no screen grant"
        );
        assert!(
            rpc(
                "access.grant",
                serde_json::json!({"identity": "default", "subject": "bob", "capability": "screen.read"})
            )
            .ok
        );
        assert!(send(capture, "k3").ok, "granted: it goes");
        // The send's delivery task may still be saving into `dir`.
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `room.update` replaces the given fields; members resolve like
    /// `room.create`; an unknown room is an error.
    #[test]
    fn room_update_changes_name_and_members() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let dir = temp_dir("room-update");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let transport = Arc::new(TransportMode::Fake(FakeTransport::default()));
        let rpc = |method: &str, params: serde_json::Value| -> Response {
            dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &store,
                Some(&transport),
            )
        };
        let created = rpc(
            "room.create",
            serde_json::json!({"id": "r_test", "name": "Weekend", "kind": "group", "members": ["alice"]}),
        );
        assert!(created.ok, "{created:?}");
        let updated = rpc(
            "room.update",
            serde_json::json!({"room": "r_test", "name": "Weekend plans", "members": ["alice", "bob"], "repo": "github.com/x/y"}),
        );
        let ResponseBody::Success { result, .. } = updated.body else {
            panic!("update failed")
        };
        assert_eq!(result["room"]["name"], "Weekend plans");
        assert_eq!(result["room"]["members"], serde_json::json!(["alice", "bob"]));
        assert_eq!(result["room"]["repo"], "github.com/x/y");
        assert_eq!(result["room"]["kind"], "group", "untouched fields stay");
        let state = store.lock().unwrap();
        assert_eq!(state.rooms[0].members, vec!["alice".to_string(), "bob".to_string()]);
        assert!(state.events.iter().any(|event| event.r#type == "room.updated"));
        drop(state);
        assert!(!rpc("room.update", serde_json::json!({"room": "r_missing", "name": "x"})).ok);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// G1: group-call signaling across daemons. Each store's sends are routed
    /// to the target store as `message.receive`, and the receiver's replies
    /// drain from its outbox, as the live transport would send them.
    #[test]
    fn room_call_signaling_across_daemons() {
        // Sends deliver on spawned tasks.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        struct Node {
            store: Arc<Mutex<Store>>,
            fake: FakeTransport,
            transport: Arc<TransportMode>,
            peer_id: String,
            endpoint: String,
            dir: PathBuf,
        }
        let node = |name: &str| {
            let dir = temp_dir(name);
            let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
            let (peer_id, endpoint) = {
                let state = store.lock().unwrap();
                let peer_id = state.identity_key("default").unwrap().peer_id();
                let endpoint_key = state.endpoint_key("default").unwrap();
                let endpoint = iroh::SecretKey::from_bytes(&endpoint_key.to_bytes()).public();
                (peer_id, endpoint.to_string())
            };
            let fake = FakeTransport::default();
            let transport = Arc::new(TransportMode::Fake(fake.clone()));
            Node {
                store,
                fake,
                transport,
                peer_id,
                endpoint,
                dir,
            }
        };
        let nodes: Vec<Node> = ["call-a", "call-b", "call-c", "call-d"]
            .iter()
            .map(|n| node(n))
            .collect();
        // Everyone knows everyone; a, b and c share room r_call; d is outside it.
        for me in &nodes {
            let mut state = me.store.lock().unwrap();
            for other in nodes.iter().filter(|o| o.peer_id != me.peer_id) {
                let endpoint: iroh::EndpointId = other.endpoint.parse().unwrap();
                state.peers.push(idfon_protocol::Peer {
                    device_set: None,
                    doorbell_key: None,
                    doorbell_key_issued_at: None,
                    endpoint_addr_at: None,
                    id: other.peer_id.clone(),
                    identity: "default".into(),
                    name: other.peer_id[..8].to_string(),
                    endpoint_id: Some(other.endpoint.clone()),
                    endpoint_addr: Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()),
                    devices: Vec::new(),
                    aliases: Vec::new(),
                    ring_score: None,
                    call_mode: None,
                    pinned: false,
                    instant_call: false,
                    tags: Vec::new(),
                    visibility: None,
                    introduced_by: None,
                    share: None,
                });
                for capability in [
                    idfon_protocol::Capability::MessageSend,
                    idfon_protocol::Capability::MessageReceive,
                ] {
                    state.grants.push(idfon_protocol::CapabilityGrant {
                        capability,
                        identity: "default".into(),
                        subject: other.peer_id.clone(),
                        conversation: None,
                        active_at: "0".into(),
                        expires_at: None,
                        revision: 1,
                        revoked_at: None,
                        ticket_id: None,
                    });
                }
            }
        }
        let rpc = |node: &Node, method: &str, params: serde_json::Value| -> serde_json::Value {
            let response = dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &node.store,
                Some(&node.transport),
            );
            match response.body {
                ResponseBody::Success { result, .. } => result,
                ResponseBody::Failure { error, .. } => panic!("{method} failed: {}", error.message),
            }
        };
        let room_members = |me: usize, members: &[usize]| {
            let ids: Vec<String> = members
                .iter()
                .filter(|m| **m != me)
                .map(|m| nodes[*m].peer_id.clone())
                .collect();
            rpc(
                &nodes[me],
                "room.create",
                serde_json::json!({"id": "r_call", "members": ids}),
            );
        };
        for me in 0..3 {
            room_members(me, &[0, 1, 2]);
        }
        // d's own view of "r_call" includes a, but a's room does not include d.
        room_members(3, &[0, 3]);
        // Deliver every pending send until the network is quiet.
        let route = || {
            let mut quiet = 0;
            for _round in 0..200 {
                std::thread::sleep(std::time::Duration::from_millis(25));
                let mut moved = false;
                for from in &nodes {
                    for (target, envelope) in from.fake.take_sent_to() {
                        let to = nodes
                            .iter()
                            .find(|n| n.endpoint == target)
                            .expect("routed to a known node");
                        moved = true;
                        if is_time_bound_envelope(&envelope) {
                            assert!(
                                envelope.trace.is_none() && envelope.telemetry.is_none(),
                                "a room call control carries no trace: {envelope:?}"
                            );
                        }
                        let mut params = serde_json::to_value(&envelope).unwrap();
                        params["identity"] = "default".into();
                        let response = dispatch_with_transport(
                            Request {
                                version: PROTOCOL_VERSION,
                                id: "rx".into(),
                                method: "message.receive".into(),
                                params,
                            },
                            &to.store,
                            Some(&to.transport),
                        );
                        assert!(response.ok, "receive failed: {response:?}");
                        room_calls::flush(&to.store, &to.transport);
                    }
                }
                quiet = if moved { 0 } else { quiet + 1 };
                if quiet >= 8 {
                    return;
                }
            }
            panic!("signaling did not settle");
        };
        let status =
            |me: usize| rpc(&nodes[me], "room.call.status", serde_json::json!({"room": "r_call"}))["call"].clone();
        let members_of = |me: usize| -> Vec<String> {
            let mut peers: Vec<String> = status(me)["members"]
                .as_array()
                .map(|m| m.iter().map(|m| m["peer"].as_str().unwrap().to_string()).collect())
                .unwrap_or_default();
            peers.sort();
            peers
        };
        let ids = |list: &[usize]| -> Vec<String> {
            let mut v: Vec<String> = list.iter().map(|i| nodes[*i].peer_id.clone()).collect();
            v.sort();
            v
        };
        let join = |me: usize| {
            rpc(
                &nodes[me],
                "room.call.join",
                serde_json::json!({
                    "room": "r_call", "ticket": format!("ilv1:{me}"), "addr": "{}", "audio_codec": "liquid"
                }),
            )
        };

        // Signaling is time-bound: it leaves no operations, messages or
        // delivery events on any node (each refresh used to be stored).
        route();
        let footprint = |me: usize| {
            let state = nodes[me].store.lock().unwrap();
            let events = state
                .events
                .iter()
                .filter(|event| event.r#type == "message.received" || event.r#type == "operation.state_changed")
                .count();
            (state.operations.len(), state.received.len(), events)
        };
        let before: Vec<_> = (0..4).map(footprint).collect();

        assert_eq!(join(0)["started"], true, "a starts the call");
        route();
        assert_eq!(join(1)["started"], false, "b joins a's call");
        route();
        join(2);
        route();
        let call_id = status(0)["call_id"].clone();
        assert!(call_id.is_string());
        for me in 0..3 {
            assert_eq!(status(me)["call_id"], call_id, "node {me} in one session");
            assert_eq!(status(me)["people"], 3, "node {me}");
            let others: Vec<usize> = (0..3).filter(|o| *o != me).collect();
            assert_eq!(members_of(me), ids(&others), "node {me} hears the other two");
        }
        // Diagnostics, in the status only: what a heard from each member.
        let liveness = rpc(&nodes[0], "room.call.status", serde_json::json!({"room": "r_call"}))["liveness"].clone();
        let heard = liveness["heard"].as_array().expect("heard per member");
        assert_eq!(heard.len(), 2, "{liveness}");
        assert!(
            heard
                .iter()
                .all(|member| member["controls"].as_u64() >= Some(1) && member["last_ago_ms"].is_u64()),
            "{liveness}"
        );
        // The app learns the roster from events.
        let events = rpc(&nodes[2], "events", serde_json::json!({"type": "room.call.updated"}));
        assert!(!events["events"].as_array().unwrap().is_empty());

        // d is not a member of a's room: its join is ignored.
        join(3);
        route();
        assert_eq!(status(0)["people"], 3, "a ignores a join from outside its room");
        assert!(!members_of(0).contains(&nodes[3].peer_id));

        // b's media link to c stays down: b drops c and probes it. c is
        // alive, answers the probe, and is back.
        let probing = |me: usize| {
            rpc(&nodes[me], "room.call.status", serde_json::json!({"room": "r_call"}))["liveness"]["probing"].clone()
        };
        let lost = rpc(
            &nodes[1],
            "room.call.peer_lost",
            serde_json::json!({"room": "r_call", "peer": nodes[2].peer_id}),
        );
        assert_eq!(lost["call"]["people"], 2, "b dropped c: {lost}");
        assert_eq!(probing(1), serde_json::json!([nodes[2].peer_id]));
        route();
        assert_eq!(members_of(1), ids(&[0, 2]), "c answered b's probe");
        assert_eq!(probing(1), serde_json::json!([]));
        assert_eq!(members_of(2), ids(&[0, 1]), "c never lost b");

        // b leaves; a and c drop it.
        rpc(&nodes[1], "room.call.leave", serde_json::json!({"room": "r_call"}));
        route();
        assert_eq!(members_of(0), ids(&[2]));
        assert_eq!(members_of(2), ids(&[0]));
        // a and c leave: auto-close ends the session for everyone.
        rpc(&nodes[0], "room.call.leave", serde_json::json!({"room": "r_call"}));
        route();
        rpc(&nodes[2], "room.call.leave", serde_json::json!({"room": "r_call"}));
        route();
        for me in 0..3 {
            assert!(status(me)["call_id"].is_null(), "node {me}: session closed");
        }
        let after: Vec<_> = (0..4).map(footprint).collect();
        assert_eq!(after, before, "group-call signaling left records behind");
        for node in nodes {
            let _ = std::fs::remove_dir_all(node.dir);
        }
    }

    /// Time-bound sends take message numbers but leave no operation, so ids
    /// come from a counter that never falls below the operation count.
    #[test]
    fn message_ids_never_repeat() {
        let dir = temp_dir("message-ids");
        let mut state = Store::load(&dir).unwrap();
        state.operations.push(idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: "op_msg_1".into(),
            method: "message.send".into(),
            status: idfon_protocol::OperationStatus::Delivered,
            target: None,
            request_fingerprint: None,
            created_at: "0".into(),
            updated_at: "0".into(),
            idempotency_key: None,
            message_id: Some("msg_1".into()),
            outbound: None,
            delivery: None,
            durable: false,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        });
        // A store saved before the counter existed: continue past its operations.
        assert_eq!(state.next_message_id(), "msg_2");
        assert_eq!(state.next_message_id(), "msg_3");
        state.operations.clear();
        assert_eq!(state.next_message_id(), "msg_4");
        state.save(&dir).unwrap();
        let mut reloaded = Store::load(&dir).unwrap();
        assert_eq!(reloaded.next_message_id(), "msg_5");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The history cap keeps the newest finished operations and duplicate
    /// keys, never anything younger than the floor, and never the outbox.
    #[test]
    fn history_keeps_the_newest_and_the_outbox() {
        use idfon_protocol::OperationStatus::{Delivered, Queued};
        let dir = temp_dir("history-cap");
        let mut state = Store::load(&dir).unwrap();
        let old = now_secs() - 60;
        let operation = |n: usize, status, at: u64| idfon_protocol::Operation {
            identity: "default".into(),
            operation_id: format!("op_{n}"),
            method: "message.send".into(),
            status,
            target: None,
            request_fingerprint: None,
            created_at: at.to_string(),
            updated_at: at.to_string(),
            idempotency_key: None,
            message_id: None,
            outbound: None,
            delivery: None,
            durable: true,
            attempts: 0,
            next_attempt_at: None,
            failure: None,
        };
        let key = |n: usize, at: u64| ReceivedKey {
            at,
            ..ReceivedKey::new("default", "p", &format!("k{n}"), None, "m", "hi")
        };
        state.operations.push(operation(0, Queued, old));
        for n in 1..=HISTORY_KEEP + 10 {
            state.operations.push(operation(n, Delivered, old));
            state.received.push(key(n, old));
        }
        state.trim_history();
        assert_eq!(state.operations[0].operation_id, "op_0", "a pending send stays");
        assert_eq!(state.operations.len(), HISTORY_KEEP + 1);
        assert_eq!(state.operations[1].operation_id, "op_11", "the oldest finished went");
        assert_eq!(state.received.len(), HISTORY_KEEP);
        assert_eq!(state.received[0].idempotency_key, "k11");

        // Over the cap but all young: nothing goes yet.
        state.operations.clear();
        state.received.clear();
        let fresh = now_secs();
        for n in 0..HISTORY_KEEP + 5 {
            state.operations.push(operation(n, Delivered, fresh));
            state.received.push(key(n, fresh));
        }
        state.trim_history();
        assert_eq!(state.operations.len(), HISTORY_KEEP + 5);
        assert_eq!(state.received.len(), HISTORY_KEEP + 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Security review H10 (`relay-gate`): cards carry the relay URL only.
    /// Our own card keeps our IPs only when asked (`direct`, for Nearby), and
    /// a contact's card (export, introduction) never passes on their IPs.
    #[cfg(feature = "relay-gate")]
    #[test]
    fn cards_carry_the_relay_url_only() {
        let relay: iroh::RelayUrl = "https://relay.example.test".parse().unwrap();
        let full = |endpoint: &str| {
            let id: iroh::EndpointId = endpoint.parse().unwrap();
            EndpointAddr::new(id)
                .with_relay_url(relay.clone())
                .with_ip_addr("203.0.113.7:4433".parse().unwrap())
                .with_ip_addr("192.168.1.20:4433".parse().unwrap())
        };
        let relay_only = |addr: &str| {
            let addr: EndpointAddr = serde_json::from_str(addr).unwrap();
            assert_eq!(addr.relay_urls().collect::<Vec<_>>(), [&relay], "relay URL kept");
            let ips = addr.ip_addrs().count();
            ips == 0
        };
        let alice = IntroNode::new("cards-alice");
        let bob = IntroNode::new("cards-bob");
        alice
            .fake
            .set_endpoint_ticket("default", serde_json::to_vec(&full(&alice.endpoint)).unwrap());
        alice.know(&bob, "bob");
        alice.store.lock().unwrap().peers[0].endpoint_addr = Some(serde_json::to_string(&full(&bob.endpoint)).unwrap());

        let ticket = alice.rpc("contact.ticket", serde_json::json!({}));
        assert!(
            relay_only(ticket["endpoint_addr"].as_str().unwrap()),
            "own card leaked IPs"
        );
        let direct = alice.rpc("contact.ticket", serde_json::json!({"direct": true}));
        assert!(
            !relay_only(direct["endpoint_addr"].as_str().unwrap()),
            "direct card lost our IPs"
        );

        let card = |result: serde_json::Value| {
            idfon_protocol::vcf::add_link_from_str(result["link"].as_str().unwrap())
                .unwrap()
                .contact
        };
        let own = card(alice.rpc("contact.export", serde_json::json!({})));
        assert!(relay_only(&own.endpoint_addr), "exported own card leaked IPs");
        let theirs = card(alice.rpc("contact.export", serde_json::json!({"ref": "bob", "direct": true})));
        assert!(
            relay_only(&theirs.endpoint_addr),
            "exported contact card leaked their IPs"
        );
        let intro = card(alice.rpc("contact.introduce", serde_json::json!({"ref": "bob"})));
        assert!(relay_only(&intro.endpoint_addr), "introduction leaked their IPs");
    }

    /// One daemon for the introduction tests: its own store, identity key
    /// and fake transport (sends are routed by hand between stores).
    struct IntroNode {
        store: Arc<Mutex<Store>>,
        fake: FakeTransport,
        transport: Arc<TransportMode>,
        peer_id: String,
        endpoint: String,
        dir: PathBuf,
    }

    impl IntroNode {
        fn new(name: &str) -> Self {
            let dir = temp_dir(name);
            let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
            let fake = FakeTransport::default();
            let (peer_id, endpoint) = {
                let mut state = store.lock().unwrap();
                let peer_id = state.identity_key("default").unwrap().peer_id();
                let endpoint_key = state.endpoint_key("default").unwrap();
                let endpoint = iroh::SecretKey::from_bytes(&endpoint_key.to_bytes()).public();
                state.identities[0].endpoint_id = Some(endpoint.to_string());
                state.identities[0].name = name.into();
                fake.set_endpoint_ticket("default", serde_json::to_vec(&EndpointAddr::new(endpoint)).unwrap());
                (peer_id, endpoint.to_string())
            };
            let transport = Arc::new(TransportMode::Fake(fake.clone()));
            Self {
                store,
                fake,
                transport,
                peer_id,
                endpoint,
                dir,
            }
        }

        fn call(&self, method: &str, params: serde_json::Value) -> Response {
            dispatch_with_transport(
                Request {
                    version: PROTOCOL_VERSION,
                    id: method.into(),
                    method: method.into(),
                    params,
                },
                &self.store,
                Some(&self.transport),
            )
        }

        fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
            match self.call(method, params).body {
                ResponseBody::Success { result, .. } => result,
                ResponseBody::Failure { error, .. } => panic!("{method} failed: {}", error.message),
            }
        }

        fn error(&self, method: &str, params: serde_json::Value) -> String {
            match self.call(method, params).body {
                ResponseBody::Success { result, .. } => panic!("{method} succeeded: {result}"),
                ResponseBody::Failure { error, .. } => error.message,
            }
        }

        /// A contact record for `other`, dialable (so its card exports).
        fn know(&self, other: &IntroNode, name: &str) {
            let endpoint: iroh::EndpointId = other.endpoint.parse().unwrap();
            let mut peer = test_peer(&other.peer_id, "default", name);
            peer.endpoint_id = Some(other.endpoint.clone());
            peer.endpoint_addr = Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap());
            // As their card brings it: the set their key signed.
            peer.device_set = other.store.lock().unwrap().identities[0].device_set.clone();
            self.store.lock().unwrap().peers.push(peer);
        }

        fn peer(&self, id: &str) -> idfon_protocol::Peer {
            self.store
                .lock()
                .unwrap()
                .peers
                .iter()
                .find(|peer| peer.id == id)
                .cloned()
                .unwrap()
        }
    }

    impl Drop for IntroNode {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `contact.introduce`, `contact.inspect`, `peer.add { intro }`,
    /// `peer.update { share }` and `identity.update { share }` (docs/protocol.md
    /// "Introductions").
    #[test]
    fn introduction_rpcs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("intro-don");
        let bob = IntroNode::new("intro-bob");
        let stella = IntroNode::new("intro-stella");
        let carol = IntroNode::new("intro-carol");
        don.know(&bob, "Bob");
        don.know(&stella, "Stella");
        bob.know(&don, "Don");

        // Only your own contacts, with a sane note and target.
        assert!(don
            .error("contact.introduce", serde_json::json!({"ref": "Nobody"}))
            .contains("only your own contacts"));
        assert!(don
            .error(
                "contact.introduce",
                serde_json::json!({"ref": "Stella", "note": "x".repeat(281)})
            )
            .contains("280"));
        assert!(don
            .error(
                "contact.introduce",
                serde_json::json!({"ref": "Stella", "to": "Nobody"})
            )
            .contains("not a contact"));
        assert!(don
            .error(
                "contact.introduce",
                serde_json::json!({"ref": "Stella", "to": "Stella"})
            )
            .contains("themselves"));

        // Stella asked people not to share her card (her IDFON-SHARE/1, recorded by the app).
        assert!(don
            .error("peer.update", serde_json::json!({"ref": "Stella", "share": "maybe"}))
            .contains("share must be"));
        assert_eq!(
            don.rpc("peer.update", serde_json::json!({"ref": "Stella", "share": "ask"}))["peer"]["share"],
            "ask"
        );

        let shared = don.rpc(
            "contact.introduce",
            serde_json::json!({
            "ref": "Stella", "to": "Bob", "note": "Stella does our taxes", "mutual": true}),
        );
        assert_eq!(shared["share"], "ask", "the subject's preference");
        let intro = &shared["intro"];
        assert_eq!(intro["v"], 1);
        assert_eq!(intro["introducer"], don.peer_id.as_str());
        assert_eq!(intro["introducer_name"], "intro-don");
        assert_eq!(intro["subject"], stella.peer_id.as_str());
        assert_eq!(intro["recipient"], bob.peer_id.as_str());
        assert_eq!(intro["mutual"], true);
        assert_eq!(intro["note"], "Stella does our taxes");
        // The link is the add envelope { contact, intro }, base64url.
        let link = shared["link"].as_str().unwrap();
        assert!(link.starts_with("idfon://add/"));
        let envelope = serde_json::to_value(idfon_protocol::vcf::add_link_from_str(link).unwrap()).unwrap();
        assert_eq!(&envelope["intro"], intro);
        assert_eq!(envelope["contact"]["account_id"], stella.peer_id.as_str());
        assert_eq!(envelope["contact"]["label"], "Stella");
        assert_eq!(envelope["contact"]["share"], "ask");
        assert!(envelope["contact"].get("capabilities").is_none(), "no access travels");
        // The vCard carries the card and the same link.
        let vcard = shared["vcard"].as_str().unwrap().replace("\r\n ", "");
        assert!(vcard.contains(&format!("URL:{link}")));
        assert!(vcard.contains("X-IDFON-TICKET:"));

        // Inspect, as Bob (the recipient): valid and addressed to him.
        let seen = bob.rpc("contact.inspect", serde_json::json!({"link": link}));
        assert_eq!(
            seen["contact"],
            serde_json::json!({"peer_id": stella.peer_id, "name": "Stella", "share": "ask"})
        );
        assert_eq!(seen["intro"]["valid"], true);
        assert_eq!(seen["intro"]["addressed_to_me"], true);
        assert_eq!(seen["intro"]["introducer_is_contact"], true);
        assert_eq!(seen["intro"]["introducer_name"], "intro-don");
        assert_eq!(seen["intro"]["note"], "Stella does our taxes");
        assert_eq!(seen["intro"]["mutual"], true);
        // The universal-link form reads the same.
        let universal = link.replace("idfon://add/", "https://idfon.net/go/add/");
        assert_eq!(bob.rpc("contact.inspect", serde_json::json!({"link": universal})), seen);
        // As Carol (a forwarded link): not hers, not valid, Don unknown.
        let forwarded = carol.rpc("contact.inspect", serde_json::json!({"link": link}));
        assert_eq!(forwarded["intro"]["valid"], false);
        assert_eq!(forwarded["intro"]["addressed_to_me"], false);
        assert_eq!(forwarded["intro"]["introducer_is_contact"], false);
        // Unbound (share sheet): valid for anyone, addressed to no one.
        let open = don.rpc("contact.introduce", serde_json::json!({"ref": "Stella"}));
        assert!(open["intro"]["recipient"].is_null());
        assert!(open["intro"].get("mutual").is_none() && open["intro"].get("note").is_none());
        let open_seen = carol.rpc("contact.inspect", serde_json::json!({"link": open["link"]}));
        assert_eq!(open_seen["intro"]["valid"], true);
        assert_eq!(open_seen["intro"]["addressed_to_me"], false);
        // Tampered: the note changed after signing.
        let mut tampered = envelope.clone();
        tampered["intro"]["note"] = "Stella does our books".into();
        let tampered_link = idfon_protocol::vcf::add_link(&serde_json::from_value(tampered).unwrap());
        assert_eq!(
            bob.rpc("contact.inspect", serde_json::json!({"link": tampered_link}))["intro"]["valid"],
            false
        );
        // A plain card link has no intro; garbage is refused.
        let plain = don.rpc("contact.export", serde_json::json!({"ref": "Stella"}));
        assert!(bob
            .rpc("contact.inspect", serde_json::json!({"link": plain["link"]}))
            .get("intro")
            .is_none());
        assert!(bob
            .error("contact.inspect", serde_json::json!({"link": "idfon://add/!!"}))
            .contains("invalid"));

        // peer.add with the intro: Bob records who introduced Stella and keeps
        // the token to attach; the card's preference comes along.
        let card = &envelope["contact"];
        let added = bob.rpc("peer.add", serde_json::json!({"contact_ticket": card, "intro": intro}))["peer"].clone();
        assert_eq!(added["share"], "ask");
        assert_eq!(
            added["introduced_by"],
            serde_json::json!({
            "peer_id": don.peer_id, "name": "intro-don", "issued": intro["issued"],
            "note": "Stella does our taxes", "mutual": true})
        );
        assert!(introductions::pending_token(&bob.store.lock().unwrap(), "default", &stella.peer_id).is_some());
        // Re-adding without an intro keeps it.
        let readded = bob.rpc("peer.add", serde_json::json!({"contact_ticket": card}))["peer"].clone();
        assert_eq!(readded["introduced_by"]["peer_id"], don.peer_id.as_str());
        // Carol adds from the forwarded link: added, but the intro is ignored.
        let carols = carol.rpc(
            "peer.add",
            serde_json::json!({"contact_ticket": card, "intro": serde_json::to_string(intro).unwrap()}),
        )["peer"]
            .clone();
        assert_eq!(carols["id"], stella.peer_id.as_str());
        assert!(carols.get("introduced_by").is_none());
        assert!(carol.store.lock().unwrap().pending_introductions.is_empty());
        // peer.update share=ok clears it.
        assert!(
            bob.rpc("peer.update", serde_json::json!({"ref": "Stella", "share": "ok"}))["peer"]
                .get("share")
                .is_none()
        );

        // identity.update { share }: your own card carries it.
        assert!(don
            .error("identity.update", serde_json::json!({}))
            .contains("share is required"));
        assert!(don
            .error("identity.update", serde_json::json!({"share": "never"}))
            .contains("share must be"));
        assert_eq!(
            don.rpc("identity.update", serde_json::json!({"share": "ask"})),
            serde_json::json!({"identity": "default", "share": "ask"})
        );
        assert_eq!(
            don.rpc("identity.list", serde_json::json!({}))["identities"][0]["share"],
            "ask"
        );
        let own = don.rpc("contact.export", serde_json::json!({}));
        let own_card = idfon_protocol::vcf::contact_ticket_from_link(own["link"].as_str().unwrap()).unwrap();
        assert_eq!(own_card.share.as_deref(), Some("ask"));
        assert_eq!(
            don.rpc("identity.update", serde_json::json!({"share": "ok"}))["share"],
            "ok"
        );
        let own = don.rpc("contact.export", serde_json::json!({}));
        assert_eq!(
            idfon_protocol::vcf::contact_ticket_from_link(own["link"].as_str().unwrap())
                .unwrap()
                .share,
            None
        );
        // Persisted.
        assert!(Store::load(&don.dir).unwrap().identities[0].share.is_none());
        don.rpc("identity.update", serde_json::json!({"share": "ask"}));
        assert_eq!(
            Store::load(&don.dir).unwrap().identities[0].share.as_deref(),
            Some("ask")
        );
    }

    /// A introduces C to B; B adds C with the intro and writes; C's held
    /// request shows the introduction from A (a contact of C's). The token
    /// rides B's messages to C until C's first message reaches B.
    #[test]
    fn an_introduction_rides_the_first_messages_to_the_person_introduced() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let a = IntroNode::new("intro-a");
        let b = IntroNode::new("intro-b");
        let c = IntroNode::new("intro-c");
        let d = IntroNode::new("intro-d");
        a.know(&b, "Bob");
        a.know(&c, "Carol");
        c.know(&a, "Ann");
        // Deliver `count` sends, as `message.receive` on the target's store.
        // Waits up to 5 s: under load the sends leave some time apart.
        let deliver = |from: &IntroNode, nodes: &[&IntroNode], count: usize| -> Vec<(String, Response)> {
            let mut delivered = Vec::new();
            for _ in 0..200 {
                if delivered.len() >= count {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
                let sent = from.fake.take_sent_to();
                for (target, envelope) in sent {
                    let to = nodes.iter().find(|node| node.endpoint == target).expect("a known node");
                    // An ordinary message still carries its trace id (room
                    // call controls don't: the call signaling test).
                    assert!(
                        envelope.trace.is_some() && envelope.telemetry.is_some(),
                        "a chat message is traced"
                    );
                    let mut params = serde_json::to_value(&envelope).unwrap();
                    params["identity"] = "default".into();
                    let introduction = envelope.introduction.clone().unwrap_or_default();
                    delivered.push((introduction, to.call("message.receive", params)));
                }
            }
            delivered
        };

        let shared = a.rpc(
            "contact.introduce",
            serde_json::json!({"ref": "Carol", "to": "Bob", "note": "she fixes bikes"}),
        );
        // B adds C from the link's vCard (contact.import reads the intro from
        // its URL), grants chat like the app does, and writes.
        let imported = b.rpc("contact.import", serde_json::json!({"text": shared["vcard"]}))["peers"][0].clone();
        assert_eq!(imported["id"], c.peer_id.as_str());
        assert_eq!(imported["introduced_by"]["peer_id"], a.peer_id.as_str());
        b.rpc(
            "access.grant",
            serde_json::json!({"identity": "default", "subject": c.peer_id, "capability": "message.send"}),
        );
        b.rpc("message.send", serde_json::json!({"to": c.peer_id, "text": "hi, Ann said to write", "idempotency_key": "k1", "retries": 0}));
        b.rpc(
            "message.send",
            serde_json::json!({"to": c.peer_id, "text": "about the bike", "idempotency_key": "k2", "retries": 0}),
        );
        let delivered = deliver(&b, &[&c], 2);
        assert_eq!(delivered.len(), 2);
        for (introduction, response) in &delivered {
            assert_eq!(
                introduction,
                &shared["intro"].to_string(),
                "the token rides every first message"
            );
            assert!(response.ok, "{response:?}");
        }

        // C sees a held request, introduced by A, who is C's contact.
        let requests = c.rpc("request.list", serde_json::json!({}))["requests"].clone();
        assert_eq!(requests.as_array().unwrap().len(), 1);
        let request = &requests[0];
        assert_eq!(request["peer_id"], b.peer_id.as_str());
        assert_eq!(request["messages"].as_array().unwrap().len(), 2);
        assert_eq!(
            request["introduction"],
            serde_json::json!({
            "introducer": a.peer_id, "introducer_name": "intro-a", "introducer_is_contact": true,
            "addressed": true, "note": "she fixes bikes", "issued": shared["intro"]["issued"], "mutual": false})
        );
        let events = c.rpc("event.list", serde_json::json!({"type": "contact.request"}))["events"].clone();
        assert!(events
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["data"]["introduction"]["introducer"] == a.peer_id.as_str()));
        // Nothing was accepted or granted.
        assert!(c.store.lock().unwrap().peers.iter().all(|peer| peer.id != b.peer_id));
        // C forgetting A: the request still shows the introduction, unvouched.
        c.store.lock().unwrap().peers.retain(|peer| peer.id != a.peer_id);
        assert_eq!(
            c.rpc("request.list", serde_json::json!({}))["requests"][0]["introduction"]["introducer_is_contact"],
            false
        );
        c.know(&a, "Ann");

        // D replays A's token (bound to B) on its own message: dropped.
        d.know(&c, "Carol");
        d.rpc(
            "access.grant",
            serde_json::json!({"identity": "default", "subject": c.peer_id, "capability": "message.send"}),
        );
        d.store
            .lock()
            .unwrap()
            .pending_introductions
            .push(introductions::PendingIntroduction {
                identity: "default".into(),
                peer_id: c.peer_id.clone(),
                token: shared["intro"].to_string(),
            });
        d.rpc(
            "message.send",
            serde_json::json!({"to": c.peer_id, "text": "me too", "idempotency_key": "k1", "retries": 0}),
        );
        let replayed = deliver(&d, &[&c], 1);
        assert!(replayed[0].1.ok, "the message is still held");
        let requests = c.rpc("request.list", serde_json::json!({}))["requests"].clone();
        let from_d = requests
            .as_array()
            .unwrap()
            .iter()
            .find(|request| request["peer_id"] == d.peer_id.as_str())
            .unwrap();
        assert!(
            from_d.get("introduction").is_none(),
            "a token not bound to the sender is dropped"
        );

        // C accepts B (a person's decision) and replies; the new contact keeps
        // who introduced them.
        let request_id = request["request_id"].as_str().unwrap();
        let accepted = c.rpc(
            "request.accept",
            serde_json::json!({"request_id": request_id, "name": "Bob"}),
        )["peer"]
            .clone();
        assert_eq!(accepted["introduced_by"]["peer_id"], a.peer_id.as_str());
        c.rpc(
            "message.send",
            serde_json::json!({"to": b.peer_id, "text": "hi Bob", "idempotency_key": "r1", "retries": 0}),
        );
        let replies = deliver(&c, &[&b], 1);
        assert!(replies[0].1.ok, "{:?}", replies[0].1);
        assert!(replies[0].0.is_empty(), "C was added without an introduction");
        // B heard from C: no more token, and that is persisted.
        assert!(introductions::pending_token(&b.store.lock().unwrap(), "default", &c.peer_id).is_none());
        assert!(Store::load(&b.dir).unwrap().pending_introductions.is_empty());
        b.rpc(
            "message.send",
            serde_json::json!({"to": c.peer_id, "text": "great", "idempotency_key": "k3", "retries": 0}),
        );
        let later = deliver(&b, &[&c], 1);
        assert!(later[0].0.is_empty(), "no introduction after hearing back");
        assert!(later[0].1.ok);
        assert_eq!(
            b.peer(&c.peer_id).introduced_by.unwrap().peer_id,
            a.peer_id,
            "the record stays"
        );
    }

    /// The text the app sends first: a greeting, then its name
    /// (`IDFON-FROM/1`).
    fn greeting(name: &str) -> String {
        use base64::Engine as _;
        format!(
            "Hi, it's {name}. I added you from your link.\nIDFON-FROM/1\nname={}",
            base64::engine::general_purpose::STANDARD.encode(name)
        )
    }

    /// Don shows his QR code; Jane adds him from it and writes. Don's daemon
    /// adds Jane back (named as her message names her) and her message
    /// arrives in a chat, not as a request. The token works once: Eve, who
    /// got a copy of the code, only reaches Don's requests. It works only on
    /// the identity that minted it, only over the sender's own connection,
    /// and never for someone Don blocked.
    #[test]
    fn a_swap_token_adds_the_person_who_brings_it_back_once() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("swap-don");
        let jane = IntroNode::new("swap-jane");
        let eve = IntroNode::new("swap-eve");
        let mallory = IntroNode::new("swap-mallory");
        // Deliver one send from `from` to Don as `identity`, with the
        // connection's address only when `over_own_connection` (what the
        // transport adds when the QUIC remote is the claimed endpoint).
        let deliver = |from: &IntroNode, identity: &str, over_own_connection: bool| -> (Option<String>, Response) {
            for _ in 0..200 {
                std::thread::sleep(std::time::Duration::from_millis(25));
                if let Some((_, envelope)) = from.fake.take_sent_to().into_iter().next() {
                    let mut params = serde_json::to_value(&envelope).unwrap();
                    params["identity"] = identity.into();
                    if over_own_connection {
                        assert_eq!(envelope.sender.endpoint_id, from.endpoint);
                        let endpoint: iroh::EndpointId = from.endpoint.parse().unwrap();
                        params[REMOTE_ADDR_PARAM] = serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap().into();
                    }
                    return (envelope.swap.clone(), don.call("message.receive", params));
                }
            }
            panic!("nothing sent");
        };
        // `who` adds Don from `link` (the app passes the card and the token)
        // and writes first.
        let add_and_greet = |who: &IntroNode, name: &str, link: &str, key: &str| {
            let link = idfon_protocol::vcf::add_link_from_str(link).unwrap();
            let added = who.rpc(
                "peer.add",
                serde_json::json!({"contact_ticket": link.contact, "name": "Don", "swap": link.swap}),
            );
            assert_eq!(added["swap"], true, "the caller is told to write first");
            who.rpc(
                "access.grant",
                serde_json::json!({"identity": "default", "subject": don.peer_id, "capability": "message.send"}),
            );
            who.rpc(
                "message.send",
                serde_json::json!({"to": don.peer_id, "text": greeting(name), "idempotency_key": key, "retries": 0}),
            );
        };
        let shown = don.rpc("contact.export", serde_json::json!({"swap": true}));
        let qr = shown["link"].as_str().unwrap().to_owned();
        let token = idfon_protocol::vcf::add_link_from_str(&qr)
            .unwrap()
            .swap
            .expect("the code carries a token");
        assert!(shown["expires"].as_u64().unwrap() <= introductions::epoch_now() + swaps::QR_TTL_SECS);
        assert!(Store::load(&don.dir).unwrap().swap_tokens.len() == 1, "persisted");
        assert!(don
            .error("contact.export", serde_json::json!({"ref": "nobody", "swap": true}))
            .contains("your own card"));

        // Relayed some other way (no connection address): held, token kept.
        add_and_greet(&mallory, "Mallory", &qr, "m1");
        let (carried, response) = deliver(&mallory, "default", false);
        assert_eq!(carried.as_deref(), Some(token.as_str()));
        assert!(response.ok, "{response:?}");
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != mallory.peer_id));
        assert_eq!(don.store.lock().unwrap().swap_tokens.len(), 1, "not used up");

        // On the other identity's endpoint: held, token kept.
        add_and_greet(&eve, "Eve", &qr, "e1");
        let (_, response) = deliver(&eve, "anonymous", true);
        assert!(response.ok);
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != eve.peer_id));
        assert_eq!(don.store.lock().unwrap().swap_tokens.len(), 1);

        // A sender Don blocked stays blocked.
        let held = don.rpc("request.list", serde_json::json!({}))["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|request| request["peer_id"] == mallory.peer_id.as_str())
            .unwrap()["request_id"]
            .clone();
        don.rpc(
            "request.decline",
            serde_json::json!({"request_id": held, "block": true}),
        );
        mallory.rpc(
            "message.send",
            serde_json::json!({"to": don.peer_id, "text": "again", "idempotency_key": "m2", "retries": 0}),
        );
        let (_, response) = deliver(&mallory, "default", true);
        assert!(!response.ok, "refused as before");
        assert_eq!(don.store.lock().unwrap().swap_tokens.len(), 1);

        // Jane brings it back over her own connection: added back, once.
        add_and_greet(&jane, "Jane", &qr, "j1");
        let (carried, response) = deliver(&jane, "default", true);
        assert_eq!(
            carried.as_deref(),
            Some(token.as_str()),
            "the token rides her first message"
        );
        assert!(response.ok, "{response:?}");
        let added = don.peer(&jane.peer_id);
        assert_eq!(added.name, "Jane", "named as her message names her");
        assert_eq!(added.identity, "default");
        assert!(don.store.lock().unwrap().swap_tokens.is_empty(), "used up");
        assert!(
            Store::load(&don.dir).unwrap().swap_tokens.is_empty(),
            "and that is saved"
        );
        let swapped = don.rpc("event.list", serde_json::json!({"type": "contact.swapped"}))["events"].clone();
        assert_eq!(swapped[0]["data"]["peer"]["id"], jane.peer_id.as_str());
        assert_eq!(swapped[0]["data"]["via"], "qr");
        let received = don.rpc("event.list", serde_json::json!({"type": "message.received"}))["events"].clone();
        assert!(
            received
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["data"]["peer_id"] == jane.peer_id.as_str()),
            "her message arrives in a chat"
        );
        assert!(
            don.rpc("request.list", serde_json::json!({}))["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|request| request["peer_id"] != jane.peer_id.as_str()),
            "not as a request"
        );

        // Don replies: Jane stops attaching the token.
        don.rpc(
            "message.send",
            serde_json::json!({"to": jane.peer_id, "text": "hi Jane", "idempotency_key": "d1", "retries": 0}),
        );
        let reply = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(25));
                don.fake.take_sent_to().into_iter().next()
            })
            .expect("Don's reply");
        let mut params = serde_json::to_value(&reply.1).unwrap();
        params["identity"] = "default".into();
        assert!(jane.call("message.receive", params).ok);
        assert!(Store::load(&jane.dir).unwrap().pending_swaps.is_empty());
        jane.rpc(
            "message.send",
            serde_json::json!({"to": don.peer_id, "text": "great", "idempotency_key": "j2", "retries": 0}),
        );
        let (carried, response) = deliver(&jane, "default", true);
        assert_eq!(carried, None, "no token after hearing back");
        assert!(response.ok);

        // Eve, with a copy of the used code: held as a request, not added.
        eve.rpc(
            "message.send",
            serde_json::json!({"to": don.peer_id, "text": greeting("Eve"), "idempotency_key": "e2", "retries": 0}),
        );
        let (carried, response) = deliver(&eve, "default", true);
        assert_eq!(carried.as_deref(), Some(token.as_str()));
        assert!(response.ok, "held");
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != eve.peer_id));
        assert!(don.rpc("request.list", serde_json::json!({}))["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["peer_id"] == eve.peer_id.as_str()));
    }

    /// A token adds no one from a copy of a message: not when the connection
    /// address names another endpoint, not over room gossip (which drops
    /// the param). Over Jane's own connection it adds her, and what she
    /// wrote before (held in Requests) arrives in her chat. A message from
    /// someone who is a contact by then arrives as theirs, and a token a
    /// contact brings back is used up without adding anyone.
    #[test]
    fn a_swap_needs_the_senders_own_connection_and_settles_what_waited() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let don = IntroNode::new("settle-don");
        let jane = IntroNode::new("settle-jane");
        let kim = IntroNode::new("settle-kim");
        let address_of = |node: &IntroNode| {
            let endpoint: iroh::EndpointId = node.endpoint.parse().unwrap();
            serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()
        };
        // Jane's next send as `message.receive` params for Don, with
        // `address` as the connection's.
        let next_from_jane = |address: Option<String>| -> (idfon_protocol::MessageEnvelope, serde_json::Value) {
            for _ in 0..200 {
                std::thread::sleep(std::time::Duration::from_millis(25));
                if let Some((_, envelope)) = jane.fake.take_sent_to().into_iter().next() {
                    let mut params = serde_json::to_value(&envelope).unwrap();
                    params["identity"] = "default".into();
                    if let Some(address) = address {
                        params[REMOTE_ADDR_PARAM] = address.into();
                    }
                    return (envelope, params);
                }
            }
            panic!("nothing sent");
        };
        let send_in = |conversation: Option<&str>, text: &str, key: &str| {
            jane.rpc(
                "message.send",
                serde_json::json!({"to": don.peer_id, "text": text, "idempotency_key": key, "retries": 0, "conversation": conversation}),
            );
        };
        let send = |text: &str, key: &str| send_in(None, text, key);
        let tokens = || don.store.lock().unwrap().swap_tokens.len();

        // Jane had Don's plain card and wrote first: held.
        let card = don.rpc("contact.export", serde_json::json!({}))["link"]
            .as_str()
            .unwrap()
            .to_owned();
        let card = idfon_protocol::vcf::add_link_from_str(&card).unwrap();
        jane.rpc(
            "peer.add",
            serde_json::json!({"contact_ticket": card.contact, "name": "Don"}),
        );
        jane.rpc(
            "access.grant",
            serde_json::json!({"identity": "default", "subject": don.peer_id, "capability": "message.send"}),
        );
        send("hello, it's Jane", "j0");
        let (_, params) = next_from_jane(Some(address_of(&jane)));
        assert!(don.call("message.receive", params).ok);
        assert_eq!(
            don.rpc("request.list", serde_json::json!({}))["requests"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Then she scans his code.
        let qr = don.rpc("contact.export", serde_json::json!({"swap": true}))["link"]
            .as_str()
            .unwrap()
            .to_owned();
        let token = idfon_protocol::vcf::add_link_from_str(&qr).unwrap().swap.unwrap();
        swaps::set_pending(
            &mut jane.store.lock().unwrap(),
            "default",
            &don.peer_id,
            &token,
            introductions::epoch_now(),
        );

        // A connection address for another endpoint: held, token kept.
        send(&greeting("Jane"), "j1");
        let (_, params) = next_from_jane(Some(address_of(&kim)));
        assert!(don.call("message.receive", params).ok);
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != jane.peer_id));
        assert_eq!(tokens(), 1);

        // Room gossip with the param added by whoever published it: dropped.
        send_in(Some("room-1"), &greeting("Jane"), "j2");
        let (_, params) = next_from_jane(Some(address_of(&jane)));
        let request = gossip_receive_request(&serde_json::to_vec(&params).unwrap(), "default", "room-1").unwrap();
        assert!(request.params.get(REMOTE_ADDR_PARAM).is_none());
        assert!(receive_message(&request, &don.store).ok);
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != jane.peer_id));
        assert_eq!(tokens(), 1);

        // Or as the `_bytes` form other params may take: not the transport's.
        send_in(Some("room-1"), &greeting("Jane"), "j2b");
        let (_, mut params) = next_from_jane(None);
        let spelled: Vec<u32> = address_of(&jane).chars().map(u32::from).collect();
        params[format!("{REMOTE_ADDR_PARAM}_bytes")] = serde_json::json!(spelled);
        assert!(don.call("message.receive", params.clone()).ok);
        assert!(don
            .store
            .lock()
            .unwrap()
            .peers
            .iter()
            .all(|peer| peer.id != jane.peer_id));
        assert_eq!(tokens(), 1);
        let request = gossip_receive_request(&serde_json::to_vec(&params).unwrap(), "default", "room-1").unwrap();
        assert!(request.params.get(format!("{REMOTE_ADDR_PARAM}_bytes")).is_none());

        // Over her own connection: added, and what waited is in her chat.
        send(&greeting("Jane"), "j3");
        let (_, params) = next_from_jane(Some(address_of(&jane)));
        assert!(don.call("message.receive", params).ok);
        assert_eq!(don.peer(&jane.peer_id).name, "Jane");
        assert_eq!(tokens(), 0);
        assert!(
            don.rpc("request.list", serde_json::json!({}))["requests"]
                .as_array()
                .unwrap()
                .is_empty(),
            "her request is settled"
        );
        let texts: Vec<String> = don.rpc("event.list", serde_json::json!({"type": "message.received"}))["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["data"]["peer_id"] == jane.peer_id.as_str())
            .map(|event| event["data"]["text"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert!(texts.iter().any(|text| text == "hello, it's Jane"), "{texts:?}");

        // A message that saw her as a stranger, checked after she was
        // added (parallel streams): received as hers, nothing taken.
        swaps::set_pending(
            &mut jane.store.lock().unwrap(),
            "default",
            &don.peer_id,
            &"f".repeat(32),
            introductions::epoch_now(),
        );
        send("and another", "j4");
        let (envelope, params) = next_from_jane(Some(address_of(&jane)));
        assert!(admit_by_swap(
            &rpc("message.receive", params),
            &don.store,
            "default",
            &envelope
        ));

        // A contact who adds his card again from a new code: used up, no
        // second contact.
        let again = don.rpc("contact.export", serde_json::json!({"swap": true}))["link"]
            .as_str()
            .unwrap()
            .to_owned();
        let again = idfon_protocol::vcf::add_link_from_str(&again).unwrap().swap.unwrap();
        assert_eq!(tokens(), 1);
        swaps::set_pending(
            &mut jane.store.lock().unwrap(),
            "default",
            &don.peer_id,
            &again,
            introductions::epoch_now(),
        );
        let peers = don.store.lock().unwrap().peers.len();
        send("me again", "j5");
        let (_, params) = next_from_jane(Some(address_of(&jane)));
        assert!(don.call("message.receive", params).ok);
        assert_eq!(tokens(), 0, "spent");
        assert_eq!(don.store.lock().unwrap().peers.len(), peers);
    }

    fn rpc(method: &str, params: serde_json::Value) -> Request {
        Request {
            version: PROTOCOL_VERSION,
            id: method.into(),
            method: method.into(),
            params,
        }
    }

    /// What can tie a card to an identity: its account id (public key), the
    /// account handle derived from it, its endpoint id, and its name.
    fn identifiers(identity: &Identity) -> Vec<String> {
        let key = identity.public_key.clone().unwrap();
        vec![
            idfon_core::account_alias(&key),
            key,
            identity.endpoint_id.clone().unwrap(),
            identity.name.clone(),
        ]
    }

    /// Linkability and the anonymous endpoint's lazy start: a fresh store has
    /// both identities with the anonymous endpoint down; exporting its card
    /// starts it and marks it handed out, which survives a reload and makes it
    /// start with the daemon. Each identity's card (`contact.export`, its
    /// vCard and link, and `contact.ticket`) carries nothing of the other.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_anonymous_card_starts_its_endpoint_and_names_nothing_else() {
        no_relay();
        let dir = temp_dir("anonymous-card");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let key = store.lock().unwrap().endpoint_key("default").unwrap();
        let transport = Arc::new(
            TransportMode::new("iroh", Some(key.secret_bytes()), None)
                .await
                .unwrap(),
        );
        let TransportMode::Iroh(manager) = transport.as_ref() else {
            unreachable!("an iroh transport")
        };
        {
            let mut state = store.lock().unwrap();
            state.identities[0].endpoint_id = manager.endpoint_id("default");
            assert!(state.identity_in_use("default"));
            assert!(!state.identity_in_use("anonymous"), "nobody holds the anonymous card");
            assert!(state.find_identity("anonymous").unwrap().endpoint_id.is_none());
        }
        assert!(
            manager.current("anonymous").is_none(),
            "not bound before its card goes out"
        );

        // Every form the card leaves in, as one text, and the card itself.
        let export = |identity: &str| -> (String, idfon_protocol::ContactTicket) {
            let exported = result_of(&dispatch_with_transport(
                rpc("contact.export", serde_json::json!({"identity": identity})),
                &store,
                Some(&transport),
            ));
            let ticket = result_of(&dispatch_with_transport(
                rpc("contact.ticket", serde_json::json!({"identity": identity})),
                &store,
                Some(&transport),
            ));
            let card = idfon_protocol::vcf::add_link_from_str(exported["link"].as_str().unwrap())
                .unwrap()
                .contact;
            let vcard = idfon_protocol::vcf::vcard_add_links(exported["vcard"].as_str().unwrap()).unwrap();
            assert_eq!(vcard.len(), 1);
            let text = [
                exported.to_string(),
                ticket.to_string(),
                serde_json::to_string(&card).unwrap(),
                serde_json::to_string(&vcard[0].contact).unwrap(),
            ]
            .join("\n");
            (text, card)
        };
        let (anonymous_text, anonymous_card) = export("anonymous");
        assert!(manager.current("anonymous").is_some(), "its card went out: bound");
        let (named, anonymous) = {
            let state = store.lock().unwrap();
            let anonymous = state.find_identity("anonymous").unwrap().clone();
            assert!(anonymous.handed_out);
            assert_eq!(anonymous.endpoint_id, manager.endpoint_id("anonymous"));
            (state.find_identity("default").unwrap().clone(), anonymous)
        };
        assert_eq!(Some(&anonymous_card.account_id), anonymous.public_key.as_ref());
        assert_eq!(Some(&anonymous_card.endpoint_id), anonymous.endpoint_id.as_ref());
        assert_eq!(anonymous_card.label.as_deref(), Some(anonymous.name.as_str()));
        let (named_text, named_card) = export("default");
        assert_eq!(Some(&named_card.account_id), named.public_key.as_ref());
        for value in identifiers(&named) {
            assert!(!anonymous_text.contains(&value), "the anonymous card names {value}");
        }
        for value in identifiers(&anonymous) {
            assert!(!named_text.contains(&value), "the named card names {value}");
        }

        let reloaded = Store::load(&dir).unwrap();
        assert!(reloaded.find_identity("anonymous").unwrap().handed_out, "persists");
        assert!(reloaded.identity_in_use("anonymous"), "starts with the daemon now");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Linkability: a message to a contact bound to the anonymous identity
    /// leaves from the anonymous endpoint (the QUIC remote the contact sees)
    /// and is signed by the anonymous key. Adding that contact starts the
    /// anonymous endpoint.
    #[tokio::test(flavor = "multi_thread")]
    async fn messages_to_an_anonymous_contact_leave_as_the_anonymous_identity() {
        no_relay();
        let dir = temp_dir("anonymous-send");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let key = store.lock().unwrap().endpoint_key("default").unwrap();
        let transport = Arc::new(
            TransportMode::new("iroh", Some(key.secret_bytes()), None)
                .await
                .unwrap(),
        );
        let TransportMode::Iroh(manager) = transport.as_ref() else {
            unreachable!("an iroh transport")
        };
        {
            let mut state = store.lock().unwrap();
            state.identities[0].endpoint_id = manager.endpoint_id("default");
            // As at startup: saves allow direct paths to contacts.
            #[cfg(feature = "relay-gate")]
            {
                state.direct_gates = Some(DirectGates(Arc::clone(manager)));
            }
        }

        // Stella's phone: records each message and who connected to send it.
        let phone = Arc::new(IrohTransport::builder().secret_key([61; 32]).bind().await.unwrap());
        let _ = tokio::time::timeout(Duration::from_secs(5), idfon_core::relay::dialable(phone.endpoint())).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let serving = Arc::clone(&phone);
        let accept = tokio::spawn(async move {
            let _ = serving
                .serve_with_remote_addr(move |message, remote| {
                    let tx = tx.clone();
                    async move {
                        let ack = idfon_protocol::MessageAck {
                            message_id: message.message_id.clone(),
                            status: idfon_protocol::AckStatus::Accepted,
                        };
                        let _ = tx.send((message, remote.id));
                        Ok(ack)
                    }
                })
                .await;
        });

        let stella = idfon_core::IdentityKey::generate();
        let added = dispatch_with_transport(
            rpc(
                "peer.add",
                serde_json::json!({
                    "identity": "anonymous",
                    "id": stella.peer_id(),
                    "name": "Stella",
                    "endpoint_id": phone.endpoint().id().to_string(),
                    "endpoint_addr": serde_json::to_string(&phone.endpoint().addr()).unwrap(),
                    "device_set": device_set(&stella, &[phone.endpoint().id().to_string()]),
                }),
            ),
            &store,
            Some(&transport),
        );
        assert_eq!(result_of(&added)["peer"]["identity"], "anonymous");
        assert!(
            manager.current("anonymous").is_some(),
            "her contact started the endpoint"
        );
        store.lock().unwrap().grants.push(idfon_protocol::CapabilityGrant {
            capability: idfon_protocol::Capability::MessageSend,
            identity: "anonymous".into(),
            subject: stella.peer_id(),
            conversation: None,
            active_at: "0".into(),
            expires_at: None,
            revision: 1,
            revoked_at: None,
            ticket_id: None,
        });

        // No `identity`: the contact's decides.
        let sent = dispatch_with_transport(
            rpc(
                "message.send",
                serde_json::json!({"to": "Stella", "text": "hi", "idempotency_key": "k1"}),
            ),
            &store,
            Some(&transport),
        );
        assert!(sent.ok, "{sent:?}");
        let (envelope, remote) = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("delivered")
            .expect("one message");
        idfon_core::verify_message(&envelope).unwrap();
        let state = store.lock().unwrap();
        let anonymous = state.find_identity("anonymous").unwrap();
        let named = state.find_identity("default").unwrap();
        assert_eq!(
            Some(&envelope.sender.peer_id),
            anonymous.public_key.as_ref(),
            "signed anonymously"
        );
        assert_eq!(Some(&envelope.sender.endpoint_id), anonymous.endpoint_id.as_ref());
        assert_eq!(
            Some(remote.to_string()),
            anonymous.endpoint_id.clone(),
            "from the anonymous endpoint"
        );
        assert_ne!(Some(remote.to_string()), named.endpoint_id.clone());
        assert_ne!(Some(&envelope.sender.peer_id), named.public_key.as_ref());
        assert!(state.operations.iter().any(
            |operation| operation.identity == "anonymous" && operation.target.as_deref() == Some(&stella.peer_id())
        ));
        drop(state);
        accept.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Identity follows the contact: a request aimed at a contact, a room or
    /// a held request acts as that one's identity unless `identity` names
    /// another; a reference both identities know is refused until the
    /// caller picks one. Lists answer for every identity, each item naming
    /// its own.
    /// Rule 3: a reference naming the card (`bo-id@anonymous`) reaches the
    /// contact of that card, for someone who holds both of yours.
    #[test]
    fn contact_refs_may_name_the_card() {
        let dir = temp_dir("qualified-refs");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer("ann-id", "default", "Ann"));
            state.peers.push(test_peer("bo-id", "default", "Bo"));
            state.peers.push(test_peer("bo-id", "anonymous", "Bo"));
            state.peers.push(test_peer("cy-id", "default", "cy@anonymous"));
        }
        let prepared = |method: &str, params: serde_json::Value| -> (Result<(), Refused>, serde_json::Value) {
            let mut request = rpc(method, params);
            let result = prepare_request(&mut request, &store);
            (result, request.params)
        };
        let (ok, params) = prepared("message.send", serde_json::json!({"to": "bo-id@anonymous"}));
        assert_eq!(ok, Ok(()));
        assert_eq!(params["to"], "bo-id");
        assert_eq!(params["identity"], "anonymous");
        let (_, params) = prepared("message.send", serde_json::json!({"to": "Bo@default"}));
        assert_eq!(
            (params["to"].as_str(), params["identity"].as_str()),
            (Some("Bo"), Some("default"))
        );
        // Any contact param, and each member.
        for (method, key) in [
            ("live.dial", "peer"),
            ("live.answer", "from"),
            ("access.grant", "subject"),
            ("peer.update", "ref"),
            ("blob.put", "peer"),
            ("request.unblock", "peer_id"),
        ] {
            let (ok, params) = prepared(method, serde_json::json!({key: "bo-id@anonymous"}));
            assert_eq!(ok, Ok(()), "{method}");
            assert_eq!(params[key], "bo-id", "{method}");
            assert_eq!(params["identity"], "anonymous", "{method}");
        }
        let (ok, params) = prepared("room.create", serde_json::json!({"members": ["bo-id@anonymous", "x"]}));
        assert_eq!(ok, Ok(()));
        assert_eq!(params["members"], serde_json::json!(["bo-id", "x"]));
        assert_eq!(params["identity"], "anonymous");
        // The card acts only from the target: the contact introduced into a
        // chat doesn't pick which you introduces them.
        let (_, params) = prepared(
            "contact.introduce",
            serde_json::json!({"to": "Ann", "ref": "bo-id@anonymous"}),
        );
        assert_eq!(params["ref"], "bo-id");
        assert_eq!(params["identity"], "default");
        // Not a card: an unknown suffix, or a name that holds `@`.
        let (_, params) = prepared("message.send", serde_json::json!({"to": "bo-id@work"}));
        assert_eq!(params["to"], "bo-id@work");
        let (_, params) = prepared("message.send", serde_json::json!({"to": "cy@anonymous"}));
        assert_eq!(
            (params["to"].as_str(), params["identity"].as_str()),
            (Some("cy@anonymous"), Some("default"))
        );
        // Cards that disagree are refused, and the request is left as it was.
        let (refused, params) = prepared(
            "room.create",
            serde_json::json!({"members": ["bo-id@anonymous", "Ann@default"]}),
        );
        assert_eq!(refused, Err(Refused::MixedCards));
        assert_eq!(params["members"][0], "bo-id@anonymous");
        let (refused, _) = prepared(
            "message.send",
            serde_json::json!({"to": "bo-id@anonymous", "identity": "default"}),
        );
        assert_eq!(refused, Err(Refused::MixedCards));
        let refused = dispatch(
            rpc(
                "message.send",
                serde_json::json!({"to": "bo-id@anonymous", "identity": "default", "text": "hi", "idempotency_key": "k"}),
            ),
            &store,
        );
        assert!(
            matches!(&refused.body, ResponseBody::Failure { error, .. } if error.code == ErrorCode::InvalidRequest),
            "{refused:?}"
        );
        // Prepared twice (serve, then dispatch): the same result.
        let mut twice = rpc("message.send", serde_json::json!({"to": "bo-id@anonymous"}));
        prepare_request(&mut twice, &store).unwrap();
        prepare_request(&mut twice, &store).unwrap();
        assert_eq!(
            (twice.params["to"].as_str(), twice.params["identity"].as_str()),
            (Some("bo-id"), Some("anonymous"))
        );
    }

    #[test]
    fn requests_act_as_the_contacts_identity() {
        let dir = temp_dir("routing");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer("ann-id", "default", "Ann"));
            state.peers.push(test_peer("stella-id", "anonymous", "Stella"));
            state.peers.push(test_peer("bo-id", "default", "Bo"));
            state.peers.push(test_peer("bo-id", "anonymous", "Bo"));
            state.rooms.push(
                serde_json::from_value(
                    serde_json::json!({"id": "r1", "identity": "anonymous", "members": ["stella-id"]}),
                )
                .unwrap(),
            );
            push_event(
                &mut state,
                "default",
                "evt_a".into(),
                "message.received",
                serde_json::json!({"peer_id": "ann-id"}),
            );
            push_event(
                &mut state,
                "anonymous",
                "evt_s".into(),
                "message.received",
                serde_json::json!({"peer_id": "stella-id"}),
            );
        }
        let routed = |method: &str, params: serde_json::Value| -> Option<String> {
            let mut request = rpc(method, params);
            let _ = prepare_request(&mut request, &store);
            request
                .params
                .get("identity")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let anonymous = Some("anonymous".to_owned());
        assert_eq!(routed("message.send", serde_json::json!({"to": "Stella"})), anonymous);
        assert_eq!(routed("live.dial", serde_json::json!({"peer": "stella-id"})), anonymous);
        assert_eq!(routed("live.answer", serde_json::json!({"from": "Stella"})), anonymous);
        assert_eq!(
            routed("access.grant", serde_json::json!({"subject": "stella-id"})),
            anonymous
        );
        assert_eq!(
            routed("access.ticket", serde_json::json!({"subject": "stella-id"})),
            anonymous
        );
        assert_eq!(
            routed("peer.doorbell", serde_json::json!({"peer": "Stella"})),
            anonymous
        );
        assert_eq!(routed("peer.update", serde_json::json!({"ref": "Stella"})), anonymous);
        assert_eq!(routed("blob.put", serde_json::json!({"peer": "Stella"})), anonymous);
        assert_eq!(routed("room.send", serde_json::json!({"room": "r1"})), anonymous);
        assert_eq!(
            routed("room.create", serde_json::json!({"members": ["Stella"]})),
            anonymous
        );
        assert_eq!(
            routed("message.send", serde_json::json!({"to": "Ann"})),
            Some("default".into())
        );
        let mut to_bo = rpc("message.send", serde_json::json!({"to": "Bo"}));
        assert_eq!(
            prepare_request(&mut to_bo, &store),
            Err(Refused::Ambiguous),
            "known to both"
        );
        let refused = dispatch(
            rpc(
                "message.send",
                serde_json::json!({"to": "Bo", "text": "hi", "idempotency_key": "k"}),
            ),
            &store,
        );
        assert!(
            matches!(&refused.body, ResponseBody::Failure { error, .. } if error.code == ErrorCode::AmbiguousPeer),
            "{refused:?}"
        );
        assert_eq!(
            routed("message.send", serde_json::json!({"to": "Bo", "identity": "anonymous"})),
            anonymous,
            "picked"
        );
        let mut both_know = rpc("room.create", serde_json::json!({"members": ["Bo"]}));
        assert_eq!(prepare_request(&mut both_know, &store), Err(Refused::Ambiguous));
        assert_eq!(
            routed("room.create", serde_json::json!({"members": ["Ann", "Stella"]})),
            None,
            "no identity both know: room.create refuses the mix"
        );
        assert_eq!(
            routed(
                "message.send",
                serde_json::json!({"to": "Stella", "identity": "default"})
            ),
            Some("default".into()),
            "an explicit identity wins"
        );
        for method in ["peer.list", "event.list", "room.list", "request.list", "daemon.status"] {
            assert_eq!(
                routed(method, serde_json::json!({"peer": "stella-id"})),
                None,
                "{method}"
            );
        }

        let call = |method: &str, params: serde_json::Value| result_of(&dispatch(rpc(method, params), &store));
        let ids = |list: &serde_json::Value, key: &str| -> Vec<String> {
            list[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| {
                    format!(
                        "{}:{}",
                        item["identity"].as_str().unwrap(),
                        item["id"].as_str().or(item["event_id"].as_str()).unwrap()
                    )
                })
                .collect()
        };
        let peers = ids(&call("peer.list", serde_json::json!({})), "peers");
        assert!(
            peers.contains(&"default:ann-id".into()) && peers.contains(&"anonymous:stella-id".into()),
            "{peers:?}"
        );
        let mine = ids(
            &call("peer.list", serde_json::json!({"identity": "anonymous"})),
            "peers",
        );
        assert_eq!(mine, ["anonymous:stella-id", "anonymous:bo-id"]);
        let events = ids(&call("event.list", serde_json::json!({})), "events");
        assert_eq!(events, ["default:evt_a", "anonymous:evt_s"]);
        let events = ids(
            &call("event.list", serde_json::json!({"identity": "anonymous"})),
            "events",
        );
        assert_eq!(events, ["anonymous:evt_s"]);
        assert_eq!(
            ids(&call("room.list", serde_json::json!({})), "rooms"),
            ["anonymous:r1"]
        );
        assert_eq!(
            call("daemon.status", serde_json::json!({}))["identity"]["id"],
            "default"
        );
        let listed = call("identity.list", serde_json::json!({}));
        assert_eq!(listed["identities"][1]["anonymous"], true);
        let anonymous_key = listed["identities"][1]["public_key"].as_str().unwrap();
        assert_eq!(
            listed["identities"][1]["handle"],
            idfon_core::account_alias(anonymous_key),
            "each card's link handle"
        );

        // A grant to her lands on her identity.
        call(
            "access.grant",
            serde_json::json!({"subject": "stella-id", "capability": "message.send"}),
        );
        assert!(store
            .lock()
            .unwrap()
            .grants
            .iter()
            .any(|grant| grant.identity == "anonymous" && grant.subject == "stella-id"));
        // Re-adding her card keeps her binding; a new contact binds to `default`.
        let readded = call("peer.add", serde_json::json!({"id": "stella-id", "name": "Stella"}));
        assert_eq!(readded["peer"]["identity"], "anonymous");
        let new = call("peer.add", serde_json::json!({"id": "cy-id", "name": "Cy"}));
        assert_eq!(new["peer"]["identity"], "default");
        assert!(!store
            .lock()
            .unwrap()
            .peers
            .iter()
            .any(|peer| peer.id == "stella-id" && peer.identity == "default"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Inbound authorization is per identity: a contact of the named identity
    /// who reaches the anonymous identity is a stranger there (their text is
    /// held as a contact request, their file refused), and a contact of the
    /// anonymous identity is a stranger to the named one. Answering a call
    /// looks only at the answering identity's contacts.
    #[test]
    fn a_contact_of_one_identity_is_a_stranger_to_the_other() {
        let endpoint = |byte: u8| iroh::SecretKey::from_bytes(&[byte; 32]).public().to_string();
        let dir = temp_dir("inbound-per-identity");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let (ann, stella) = (idfon_core::IdentityKey::generate(), idfon_core::IdentityKey::generate());
        let (ann_endpoint, stella_endpoint) = (endpoint(71), endpoint(72));
        {
            let mut state = store.lock().unwrap();
            for (key, identity, name, endpoint) in [
                (&ann, "default", "Ann", &ann_endpoint),
                (&stella, "anonymous", "Stella", &stella_endpoint),
            ] {
                let mut peer = test_peer(&key.peer_id(), identity, name);
                peer.endpoint_id = Some(endpoint.clone());
                state.peers.push(peer);
                state.grants.push(idfon_protocol::CapabilityGrant {
                    capability: idfon_protocol::Capability::MessageReceive,
                    identity: identity.into(),
                    subject: key.peer_id(),
                    conversation: None,
                    active_at: "0".into(),
                    expires_at: None,
                    revision: 1,
                    revoked_at: None,
                    ticket_id: None,
                });
            }
        }
        let receive = |from: &idfon_core::IdentityKey, to: &str, id: &str, text: &str| {
            let envelope = idfon_core::sign_message(
                from,
                "endpoint-x",
                id,
                idfon_protocol::MessageContent::Text { text: text.into() },
                id,
                None,
            )
            .unwrap();
            let mut params = serde_json::to_value(envelope).unwrap();
            params["identity"] = to.into();
            dispatch(rpc("message.receive", params), &store)
        };
        assert_eq!(result_of(&receive(&ann, "default", "m1", "hi"))["status"], "delivered");
        assert_eq!(
            result_of(&receive(&stella, "anonymous", "m2", "hi"))["status"],
            "delivered"
        );
        assert_eq!(result_of(&receive(&ann, "anonymous", "m3", "hi"))["status"], "held");
        assert_eq!(result_of(&receive(&stella, "default", "m4", "hi"))["status"], "held");
        assert!(
            !receive(&ann, "anonymous", "m5", "IDFON-FILE/1\nname=a.txt").ok,
            "a stranger's file is refused"
        );
        let state = store.lock().unwrap();
        let held: Vec<(&str, &str)> = state
            .contact_requests
            .iter()
            .map(|held| (held.identity.as_str(), held.peer_id.as_str()))
            .collect();
        assert!(held.contains(&("anonymous", ann.peer_id().as_str())), "{held:?}");
        assert!(held.contains(&("default", stella.peer_id().as_str())), "{held:?}");
        let received: Vec<(&str, &str)> = state
            .events
            .iter()
            .filter(|event| event.r#type == "message.received")
            .map(|event| (event.identity.as_str(), event.data["peer_id"].as_str().unwrap()))
            .collect();
        assert_eq!(
            received,
            [
                ("default", ann.peer_id().as_str()),
                ("anonymous", stella.peer_id().as_str())
            ]
        );
        assert_eq!(answer_callers(&state, "anonymous", None).unwrap(), [stella_endpoint]);
        assert_eq!(answer_callers(&state, "default", None).unwrap(), [ann_endpoint]);
        assert_eq!(
            answer_callers(&state, "anonymous", Some("Ann")).unwrap_err().0,
            ErrorCode::InvalidRequest
        );
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Security review H10, per identity: each identity's endpoint allows
    /// direct paths to its own contacts only, the anonymous one's included
    /// before it binds.
    #[cfg(feature = "relay-gate")]
    #[tokio::test]
    async fn direct_paths_are_per_identity() {
        let endpoint = |byte: u8| iroh::SecretKey::from_bytes(&[byte; 32]).public();
        let (ann, stella) = (endpoint(81), endpoint(82));
        let dir = temp_dir("direct-gates-per-identity");
        let mut store = Store::load(&dir).unwrap();
        let mut ann_peer = test_peer("ann-account", "default", "Ann");
        ann_peer.endpoint_id = Some(ann.to_string());
        let mut stella_peer = test_peer("stella-account", "anonymous", "Stella");
        stella_peer.endpoint_id = Some(stella.to_string());
        store.peers.extend([ann_peer, stella_peer]);
        let manager = Arc::new(
            idfon_core::transport::TransportManager::bind_gated(None, None)
                .await
                .unwrap(),
        );
        store.direct_gates = Some(DirectGates(Arc::clone(&manager)));
        store.save(&dir).unwrap();
        let (named, anonymous) = (
            manager.direct_gate("default").unwrap(),
            manager.direct_gate("anonymous").unwrap(),
        );
        assert!(named.is_allowed(&ann) && !named.is_allowed(&stella));
        assert!(anonymous.is_allowed(&stella) && !anonymous.is_allowed(&ann));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Linkability: the apps send your photo and presence only to
    /// `visibility.audience`, which never lists a contact of the anonymous
    /// identity, whatever the settings or their own override say.
    #[test]
    fn the_anonymous_identitys_contacts_see_no_photo_or_presence() {
        let dir = temp_dir("audience");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        {
            let mut state = store.lock().unwrap();
            state.peers.push(test_peer("ann-id", "default", "Ann"));
            let mut stella = test_peer("stella-id", "anonymous", "Stella");
            stella.visibility = Some(idfon_protocol::Visibility {
                presence: Some(true),
                photo: Some(true),
            });
            state.peers.push(stella);
        }
        assert!(
            dispatch(
                rpc("visibility.set", serde_json::json!({"presence": true, "photo": true})),
                &store
            )
            .ok
        );
        for aspect in ["photo", "presence"] {
            let audience = result_of(&dispatch(
                rpc("visibility.audience", serde_json::json!({"aspect": aspect})),
                &store,
            ));
            assert_eq!(audience["peers"], serde_json::json!(["ann-id"]), "{aspect}");
        }
        assert!(
            !dispatch(
                rpc("visibility.audience", serde_json::json!({"aspect": "name"})),
                &store
            )
            .ok
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Linkability: `access.ticket` for the anonymous identity (named, or
    /// routed by a subject bound to it) is minted under the anonymous key,
    /// and fails rather than falling back to another identity's key.
    #[test]
    fn access_tickets_mint_under_the_identitys_own_key_or_fail() {
        let dir = temp_dir("ticket-identity");
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        store
            .lock()
            .unwrap()
            .peers
            .push(test_peer(&"5".repeat(64), "anonymous", "Stella"));
        let (named, anonymous) = {
            let state = store.lock().unwrap();
            (
                state.find_identity("default").unwrap().public_key.clone().unwrap(),
                state.find_identity("anonymous").unwrap().public_key.clone().unwrap(),
            )
        };
        let issuer = |params: serde_json::Value| -> Result<String, String> {
            match dispatch(rpc("access.ticket", params), &store).body {
                ResponseBody::Success { result, .. } => {
                    Ok(idfon_core::CapabilityTicket::decode(result["ticket"].as_str().unwrap())
                        .unwrap()
                        .issuer())
                }
                ResponseBody::Failure { error, .. } => Err(error.message),
            }
        };
        assert_eq!(
            issuer(serde_json::json!({"identity": "anonymous"})),
            Ok(anonymous.clone())
        );
        assert_eq!(
            issuer(serde_json::json!({"subject": "5".repeat(64)})),
            Ok(anonymous.clone())
        );
        assert_eq!(issuer(serde_json::json!({})), Ok(named.clone()));
        assert!(
            issuer(serde_json::json!({"identity": "work"})).is_err(),
            "no such identity"
        );
        std::fs::remove_file(dir.join("identity-anonymous.key")).unwrap();
        let missing = issuer(serde_json::json!({"identity": "anonymous"}));
        assert!(missing.is_err(), "no fallback to the named key: {missing:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
