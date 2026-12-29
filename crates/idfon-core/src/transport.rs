use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, RwLock, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, Semaphore},
};

use idfon_protocol::{
    decode_frame, encode_frame,
    level::{Behind, Levels},
    room_call, AckStatus, ApiError, ErrorCode, MessageAck, MessageContent, MessageEnvelope, MAX_FRAME_BYTES,
};
use iroh::{
    endpoint::{ConnectError, ConnectingError, Connection, ConnectionError, RecvStream, SendStream},
    protocol::ProtocolHandler,
    Endpoint, EndpointAddr, EndpointId, SecretKey,
};
use iroh_gossip::{Gossip, GossipTopic, TopicId};
use thiserror::Error;

use crate::strangers::{Reach, Readers, Strangers, STRANGER_STREAMS, STRANGER_WINDOW};

/// Bounded dial-and-exchange: a first handshake can be aborted by a competing
/// multi-path handshake ("authentication failed" compliance error) and the
/// connection then sits dead until iroh's internal dial gives up ~30 s later —
/// observed as intermittent ~30 s message deliveries whose recovery is always
/// a *fresh* connection. So bound a whole attempt (connect + open + write +
/// ack) and retry it fresh (same lesson as the blob-fetch rework: never trust
/// a stalled attempt to recover in time). A healthy exchange is well under a
/// second; relayed worst case a few seconds.
const EXCHANGE_ATTEMPTS: u32 = 3;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a message connection stays open after its last exchange, for the
/// next message to the same remote. Each message used to dial its own: a
/// hybrid post-quantum handshake and iroh's path discovery per message, and in
/// a group call every member messages every other one each 10 s (room-call
/// refresh), which also churned paths enough to leak memory in noq. Longer
/// than the call's first-minute announcements; short, because iroh keeps an
/// open connection alive with a ping every 5 s.
const MESSAGE_IDLE: Duration = Duration::from_secs(30);

/// How long a connection stays open after a room-call control: past the
/// call's steady refresh ([`room_call::REFRESH_MS`]), so a room keeps one
/// connection per member. Dialing fresh for each 2-minute refresh (a hybrid
/// post-quantum handshake plus path discovery) cost a quiet room's daemon
/// ~4 KB/s each way, against ~0.4 KB/s for keeping it open.
const ROOM_CALL_IDLE: Duration = Duration::from_millis(room_call::REFRESH_MS + 30_000);

/// A bound on one exchange over a kept connection. A dead one (the remote
/// restarted, the path went away) falls back to fresh dials, as a hung dial
/// does; a healthy exchange is well under a second.
const KEPT_TIMEOUT: Duration = Duration::from_secs(5);

/// The bound on an exchange over a kept connection whose remote has dialed
/// us anew since (`Kept::suspect`). Dropping the kept connection at once
/// would make every reply in a two-way chat, and every room-call refresh,
/// dial fresh: each side's dial evicted the other's kept connection.
const SUSPECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Message streams served at once on one connection; the rest wait
/// unaccepted. A sender flushing its outbox opens one stream per queued
/// message at once, so past this they queue (they are served in order as
/// earlier ones are answered) rather than fail.
const INBOUND_STREAMS: usize = 8;

/// Message frames being read or handled at once, over all of an endpoint's
/// connections from its known remotes ([`KnownRemotes`]): each can hold
/// [`MAX_FRAME_BYTES`].
const INBOUND_FRAMES: usize = 64;

/// Of those, what one remote may hold over all its connections: as many as
/// one connection serves ([`INBOUND_STREAMS`]). A contact who opened eight
/// connections held every slot, and nobody else's messages or calls came in.
const INBOUND_REMOTE_FRAMES: usize = 8;

/// The same as [`INBOUND_FRAMES`] for people known from groups only
/// ([`Standing::Member`]). Anyone in a group can add members, and keys are
/// free, so a share per remote alone would let one member hold the
/// contacts' lane.
const INBOUND_MEMBER_FRAMES: usize = 32;

/// The same for every other remote, in a lane of its own: one stranger with
/// free keys held all the frame slots with streams that sent a byte, and
/// every contact's message then waited out its timeout behind them.
const INBOUND_STRANGER_FRAMES: usize = 16;

/// How long a stream has to deliver its whole frame, counted from its accept
/// and including any wait for a free frame slot. A healthy sender writes the
/// frame at once.
const INBOUND_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds on inbound message streams. Anyone who knows the endpoint id
/// reaches this path: a message is authorized only after its frame is read,
/// so reading must be bounded without knowing who sends. Without these, a
/// stranger opened streams that each held a task and up to a frame of memory
/// for as long as they liked.
#[derive(Clone)]
struct InboundLimits {
    /// [`INBOUND_STREAMS`].
    streams: usize,
    /// [`INBOUND_FRAMES`], shared by the endpoint's connections from
    /// contacts and own devices.
    frames: Arc<Semaphore>,
    /// [`INBOUND_MEMBER_FRAMES`], shared by those from group members.
    member_frames: Arc<Semaphore>,
    /// Each known remote's own share of them ([`INBOUND_REMOTE_FRAMES`]).
    // carried-state: scope=request, ends=a remote's last message being read drops its share; share_of
    // removes the dead entries when it adds one
    shares: Arc<Mutex<HashMap<EndpointId, Weak<Semaphore>>>>,
    /// [`INBOUND_STRANGER_FRAMES`], shared by every other remote.
    stranger_frames: Arc<Semaphore>,
    /// Who holds those, so that a silent one gives way.
    stranger_readers: Arc<Readers>,
    /// Which lane a remote's frames take.
    known: Arc<KnownRemotes>,
    /// [`INBOUND_FRAME_TIMEOUT`], also the most a stream takes to accept its
    /// answer.
    frame_timeout: Duration,
}

impl InboundLimits {
    /// The slots `remote`'s connections share.
    fn share_of(&self, remote: EndpointId) -> Arc<Semaphore> {
        let mut shares = self.shares.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(theirs) = shares.get(&remote).and_then(Weak::upgrade) {
            return theirs;
        }
        shares.retain(|_, theirs| theirs.strong_count() > 0);
        let theirs = Arc::new(Semaphore::new(INBOUND_REMOTE_FRAMES));
        shares.insert(remote, Arc::downgrade(&theirs));
        theirs
    }
}

impl Default for InboundLimits {
    fn default() -> Self {
        Self {
            streams: INBOUND_STREAMS,
            frames: Arc::new(Semaphore::new(INBOUND_FRAMES)),
            member_frames: Arc::new(Semaphore::new(INBOUND_MEMBER_FRAMES)),
            shares: Arc::default(),
            stranger_frames: Arc::new(Semaphore::new(INBOUND_STRANGER_FRAMES)),
            stranger_readers: Arc::default(),
            known: Arc::default(),
            frame_timeout: INBOUND_FRAME_TIMEOUT,
        }
    }
}

/// How this endpoint's connections behave; `window` bounds what a remote may
/// send before it is read, all streams of a connection together.
///
/// CUBIC, iroh's own default, for call media (it rides this endpoint
/// on iOS), messages and blobs alike. WARNING: Regression Zone. iroh-live
/// sets BBR3 for media, and BBR3 paces to the delivery rate it measures;
/// a call's media sends below the link (app-limited), so that estimate
/// sinks to what the call sends. In the patchbay lab (2026-12-04,
/// docs/media-adaptation.md item 22) BBR3 paced a 200 Mbit Wi-Fi link at
/// 290-700 kbps: keyframes queued 200-550 ms in the sender and the video
/// rate fell to ~640 kbps (CUBIC: 1.56 Mbps). Audio-only calls got extra
/// dropouts after each fade (LTE: 279 ms per side per call). Tests
/// cannot see this. Before changing the controller, run the paired
/// patchbay campaign (wifi, wifi-fades, lte-fades, a deep buffer, slow
/// links, with and without --no-camera) and compare audio first.
fn transport_config(window: Option<u32>) -> iroh::endpoint::QuicTransportConfig {
    let config = iroh::endpoint::QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(noq_proto::congestion::CubicConfig::default()));
    match window {
        Some(window) => config.receive_window(window.into()).build(),
        None => config.build(),
    }
}

/// The remotes an endpoint knows: its identity's contacts and own devices,
/// and the people it knows from groups only, kept current by the daemon. The
/// inbound messages of each are read in a lane of their own
/// ([`INBOUND_FRAMES`]), so strangers, who reach the message path before any
/// message is authorized, cannot hold a contact's up.
#[derive(Debug, Default)]
pub struct KnownRemotes(RwLock<HashMap<EndpointId, Standing>>);

/// What a remote is to an endpoint's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// A contact's device, or one of the owner's own.
    Contact,
    /// Known from groups only: another member added them, not the owner.
    Member,
    Stranger,
}

impl KnownRemotes {
    /// Replaces the list; whether that changed it. An endpoint in both is a
    /// contact's: a member's device list may name any.
    pub fn set(
        &self,
        contacts: impl IntoIterator<Item = EndpointId>,
        members: impl IntoIterator<Item = EndpointId>,
    ) -> bool {
        let members = members.into_iter().map(|remote| (remote, Standing::Member));
        let contacts = contacts.into_iter().map(|remote| (remote, Standing::Contact));
        let remotes: HashMap<EndpointId, Standing> = members.chain(contacts).collect();
        let mut known = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let changed = *known != remotes;
        *known = remotes;
        changed
    }

    pub fn contains(&self, remote: &EndpointId) -> bool {
        self.standing(remote) != Standing::Stranger
    }

    pub fn standing(&self, remote: &EndpointId) -> Standing {
        let known = self.0.read().unwrap_or_else(PoisonError::into_inner);
        known.get(remote).copied().unwrap_or(Standing::Stranger)
    }
}

async fn connect_attempts<T, F, Fut>(attempts: u32, per_try: Duration, mut try_once: F) -> Result<T, TransportError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut error = TransportError::Timeout(per_try);
    for attempt in 0..attempts.max(1) {
        match tokio::time::timeout(per_try, try_once()).await {
            Ok(Ok(value)) => return Ok(value),
            // The receiver answered and refused: a fresh connection would
            // get the same answer.
            Ok(Err(answered @ (TransportError::Rejected(_) | TransportError::UpdateRequired(_)))) => {
                return Err(answered)
            }
            Ok(Err(failure)) => error = failure,
            Err(_) => {
                error = TransportError::Timeout(per_try);
            }
        }
        if attempt + 1 < attempts {
            tracing::warn!(target: "idfon.core", attempt, "dial attempt failed; retrying fresh");
        }
    }
    Err(error)
}

/// Bound on one `idfon/hello/1` exchange, asked or answered.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// The hellos answered at once: anyone may ask, and nobody asks often.
const HELLO_SLOTS: usize = 16;
/// The longest hello read: two numbers, and room for keys to come.
const MAX_HELLO_BYTES: usize = 1024;

/// Answers `idfon/hello/1`: our levels as one JSON object on one stream, and
/// the connection closes. We speak first, so a stranger who connects can make
/// this side read nothing.
async fn answer_hello(connection: Connection, levels: Levels) {
    connection.set_max_concurrent_uni_streams(0u8.into());
    connection.set_max_concurrent_bi_streams(0u8.into());
    let said = tokio::time::timeout(HELLO_TIMEOUT, async {
        let mut send = connection.open_uni().await.ok()?;
        send.write_all(&serde_json::to_vec(&levels).ok()?).await.ok()?;
        send.finish().ok()?;
        // Theirs to close: ours could overtake the answer.
        connection.closed().await;
        Some(())
    })
    .await;
    if said != Ok(Some(())) {
        connection.close(0u8.into(), b"");
    }
}

/// Asks a device which levels it speaks. `None`: no answer, or not a build
/// that says.
async fn ask_hello(endpoint: &Endpoint, target: &EndpointAddr) -> Option<Levels> {
    tokio::time::timeout(HELLO_TIMEOUT, async {
        let connection = endpoint.connect(target.clone(), crate::alpn::HELLO).await.ok()?;
        let hello = async {
            let mut recv = connection.accept_uni().await.ok()?;
            let said = recv.read_to_end(MAX_HELLO_BYTES).await.ok()?;
            serde_json::from_slice(&said).ok()
        }
        .await;
        connection.close(0u8.into(), b"");
        hello
    })
    .await
    .ok()
    .flatten()
}

/// Whether a dial failed because the device answered and speaks none of the
/// protocols offered (TLS's `no_application_protocol` alert, 120).
fn no_common_protocol(error: &ConnectError) -> bool {
    let refused = noq_proto::TransportErrorCode::crypto(120);
    let connection = match error {
        ConnectError::Connection { source, .. } => source,
        ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => source,
        _ => return false,
    };
    match connection {
        ConnectionError::ConnectionClosed(close) => close.error_code == refused,
        ConnectionError::TransportError(error) => error.code == refused,
        _ => false,
    }
}

pub const MESSAGE_ALPN: &[u8] = crate::alpn::MESSAGE;
pub const SYNC_ALPN: &[u8] = crate::alpn::SYNC;

/// A gossip service attached to an existing Iroh message endpoint. Gossip is
/// only a dissemination path; callers still validate the signed envelope and
/// persist it through the normal message receiver.
pub struct GossipService {
    gossip: Gossip,
    _side_channel: SideChannelGuard,
}

impl GossipService {
    pub fn start(transport: &IrohTransport) -> Self {
        let gossip = Gossip::builder().spawn(transport.endpoint().clone());
        let (tx, mut rx) = mpsc::channel::<Connection>(32);
        let handler = gossip.clone();
        tokio::spawn(async move {
            while let Some(connection) = rx.recv().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    if let Err(error) = handler.accept(connection).await {
                        tracing::warn!("gossip connection failed: {error}");
                    }
                });
            }
        });
        let side_channel = transport.add_limited_side_channel(iroh_gossip::ALPN, tx, Reach::Counted);
        Self {
            gossip,
            _side_channel: side_channel,
        }
    }

    pub async fn subscribe(
        &self,
        topic: TopicId,
        bootstrap: Vec<EndpointId>,
    ) -> Result<GossipTopic, iroh_gossip::Error> {
        self.gossip.subscribe(topic, bootstrap).await
    }
}

/// Stable topic mapping so every daemon derives the same gossip topic from a
/// room id without putting transport-specific data on the wire.
pub fn room_topic(room_id: &str) -> TopicId {
    TopicId::from_bytes(*blake3::hash(room_id.as_bytes()).as_bytes())
}

/// Copies `reader` to `writer` verbatim until EOF, then half-closes the writer.
/// Used by the byte-stream side channels (MCP bridge, daemon relay); it does not
/// parse, re-frame, or re-serialize the bytes.
pub async fn pump<R, W>(mut reader: R, mut writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tokio::io::copy(&mut reader, &mut writer).await?;
    writer.shutdown().await
}

/// Who takes the inbound connections of each side-channel ALPN: the newest
/// registration still held, the last of its list.
type SideChannels = HashMap<Vec<u8>, Vec<(mpsc::Sender<Connection>, Reach)>>;

/// Unregisters a side-channel forwarder when dropped (see
/// [`IrohTransport::add_side_channel`]): its own only. An ALPN can be
/// registered again before the older guard drops (a restarted server, a
/// second call), and that drop removed the newer one: inbound connections
/// were then closed for the rest of the run.
pub struct SideChannelGuard {
    alpn: Vec<u8>,
    sender: mpsc::Sender<Connection>,
    // carried-state: scope=launch, ends=SideChannelGuard::drop removes this guard's own sender from the transport's map
    channels: Arc<Mutex<SideChannels>>,
}

impl Drop for SideChannelGuard {
    fn drop(&mut self) {
        let mut channels = self.channels.lock().expect("side channels poisoned");
        let Some(senders) = channels.get_mut(&self.alpn) else {
            return;
        };
        if let Some(own) = senders
            .iter()
            .rposition(|(sender, _)| sender.same_channel(&self.sender))
        {
            senders.remove(own);
        }
        if senders.is_empty() {
            channels.remove(&self.alpn);
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    /// The endpoint was closed (shutdown or rebind); an accept loop ends.
    #[error("endpoint closed")]
    Closed,
    /// Every dial attempt timed out.
    #[error("connect timed out after {0:?}")]
    Timeout(Duration),
    #[error("encoded message is too large")]
    MessageTooLarge,
    /// The receiver read the message and refused it ([`AckStatus::Rejected`]).
    /// Never retried on a fresh connection; resend later only when the
    /// error is `retryable`.
    #[error("rejected by the receiver ({:?}): {}", .0.code, .0.message)]
    Rejected(ApiError),
    /// The two builds don't share a protocol: `Us` or `Them` has to update.
    /// The other device said so, so a later try is worth it only after that.
    #[error("the two builds can't talk until one updates ({0:?})")]
    UpdateRequired(Behind),
    /// Anything else, with the underlying error's text.
    #[error("transport failed: {0}")]
    Failed(String),
}

pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<MessageAck, TransportError>> + Send + 'a>>;

pub trait MessageTransport: Send + Sync {
    fn send<'a>(&'a self, target: &'a EndpointAddr, message: &'a MessageEnvelope) -> SendFuture<'a>;
}

/// The sends a [`FakeTransport`] remembers, newest kept.
const FAKE_SENT_KEEP: usize = 4096;

/// Push `item`, dropping the oldest past [`FAKE_SENT_KEEP`].
fn keep_newest<T>(list: &Mutex<VecDeque<T>>, item: T) {
    let mut list = list.lock().expect("fake transport poisoned");
    if list.len() >= FAKE_SENT_KEEP {
        list.pop_front();
    }
    list.push_back(item);
}

/// What [`FakeTransport`] does with a send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FakeMode {
    /// The remote takes it at once.
    #[default]
    Deliver,
    /// The dial fails at once, as with an unreachable peer.
    Fail,
    /// The dial never finishes, as with a hung connection.
    Stall,
    /// The device answers that one of the two builds has to update.
    UpdateRequired(Behind),
}

/// Deterministic transport used by daemon tests. It models successful remote
/// receipt without requiring sockets, discovery, or media dependencies
/// (unless [`FakeTransport::set_mode`] says otherwise).
#[derive(Clone, Default)]
pub struct FakeTransport {
    /// The newest [`FAKE_SENT_KEEP`] sends: a daemon run on the fake
    /// transport (`IDFON_TRANSPORT=fake`) lives as long as any other.
    // carried-state: scope=test, ends=past FAKE_SENT_KEEP the oldest go;
    // dropped with the FakeTransport (tests and the daemon's "fake" transport)
    sent: Arc<Mutex<VecDeque<MessageEnvelope>>>,
    /// Every send with its target endpoint id, for tests that route between
    /// stores; the newest [`FAKE_SENT_KEEP`].
    // carried-state: scope=test, ends=take_sent_to drains sent_to, past FAKE_SENT_KEEP the oldest go;
    // both drop with the FakeTransport
    sent_to: Arc<Mutex<VecDeque<(String, MessageEnvelope)>>>,
    endpoint_tickets: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
    mode: Arc<Mutex<FakeMode>>,
    /// Modes for single endpoints, over `mode`.
    // carried-state: scope=test, ends=set_mode_for replaces an entry; dropped with the FakeTransport
    modes: Arc<Mutex<std::collections::HashMap<String, FakeMode>>>,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    /// Conversations the remote refuses for now, over the modes.
    // carried-state: scope=test, ends=set_not_yet takes one out; dropped with the FakeTransport
    not_yet: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl FakeTransport {
    /// What the sends from here on do.
    pub fn set_mode(&self, mode: FakeMode) {
        *self.mode.lock().expect("fake transport poisoned") = mode;
    }

    /// What the sends to endpoint `endpoint_id` do from here on, whatever
    /// [`Self::set_mode`] says for the others.
    pub fn set_mode_for(&self, endpoint_id: &str, mode: FakeMode) {
        self.modes
            .lock()
            .expect("fake transport poisoned")
            .insert(endpoint_id.to_owned(), mode);
    }

    /// Whether the remote refuses `conversation`'s messages for now, as one
    /// not in that group yet does (a retryable [`TransportError::Rejected`]).
    pub fn set_not_yet(&self, conversation: &str, refused: bool) {
        let mut not_yet = self.not_yet.lock().expect("fake transport poisoned");
        if refused {
            not_yet.insert(conversation.to_owned());
        } else {
            not_yet.remove(conversation);
        }
    }

    /// How many sends were attempted so far, whatever became of them.
    pub fn attempts(&self) -> usize {
        self.attempts.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn messages(&self) -> Vec<MessageEnvelope> {
        self.sent
            .lock()
            .expect("fake transport poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// Take every send so far, with its target endpoint id.
    pub fn take_sent_to(&self) -> Vec<(String, MessageEnvelope)> {
        std::mem::take(&mut *self.sent_to.lock().expect("fake transport poisoned"))
            .into_iter()
            .collect()
    }

    /// Test double for `endpoint_ticket`: what `endpoint_ticket_for` returns
    /// for this identity.
    pub fn set_endpoint_ticket(&self, identity: &str, ticket: Vec<u8>) {
        self.endpoint_tickets
            .lock()
            .expect("fake transport poisoned")
            .insert(identity.to_string(), ticket);
    }

    pub fn endpoint_ticket(&self, identity: &str) -> Option<Vec<u8>> {
        self.endpoint_tickets
            .lock()
            .expect("fake transport poisoned")
            .get(identity)
            .cloned()
    }
}

impl MessageTransport for FakeTransport {
    fn send<'a>(&'a self, target: &'a EndpointAddr, message: &'a MessageEnvelope) -> SendFuture<'a> {
        Box::pin(async move {
            self.attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let own = self
                .modes
                .lock()
                .expect("fake transport poisoned")
                .get(&target.id.to_string())
                .copied();
            let mode = own.unwrap_or_else(|| *self.mode.lock().expect("fake transport poisoned"));
            match mode {
                FakeMode::Deliver => {}
                FakeMode::Fail => return Err(TransportError::Failed("fake: unreachable".into())),
                FakeMode::Stall => std::future::pending::<()>().await,
                FakeMode::UpdateRequired(behind) => return Err(TransportError::UpdateRequired(behind)),
            }
            if encode_frame(message)
                .map_err(|_| TransportError::MessageTooLarge)?
                .len()
                > MAX_FRAME_BYTES + 4
            {
                return Err(TransportError::MessageTooLarge);
            }
            if message.conversation.as_ref().is_some_and(|conversation| {
                self.not_yet
                    .lock()
                    .expect("fake transport poisoned")
                    .contains(conversation)
            }) {
                return Err(TransportError::Rejected(ApiError {
                    code: idfon_protocol::ErrorCode::Unauthorized,
                    message: "not in this group with the sender yet".into(),
                    retryable: true,
                    retry_after_ms: None,
                    next: Vec::new(),
                }));
            }
            keep_newest(&self.sent, message.clone());
            keep_newest(&self.sent_to, (target.id.to_string(), message.clone()));
            Ok(MessageAck {
                message_id: message.message_id.clone(),
                status: AckStatus::Accepted,
                levels: None,
            })
        })
    }
}

/// Real reliable Iroh stream transport. The remote application protocol is
/// responsible for authentication and its delivery acknowledgment.
pub struct IrohTransport {
    endpoint: Endpoint,
    alpn: Vec<u8>,
    /// Side-channel ALPN forwarders: inbound connections whose ALPN matches
    /// a registered entry are handed to the sender instead of the message
    /// path (e.g. MoQ sessions for 1:1 live calls).
    // carried-state: scope=launch, ends=SideChannelGuard::drop removes an entry;
    // the map drops with this transport (rebind, shutdown)
    side_channels: Arc<Mutex<SideChannels>>,
    gossip: Arc<Mutex<Option<Arc<GossipService>>>>,
    /// Message connections kept for the next send to the same remote, each
    /// closed once idle ([`MESSAGE_IDLE`], [`ROOM_CALL_IDLE`]).
    // carried-state: scope=connection+network, ends=keep()'s idle task removes it when idle or closed;
    // kept_entry() and drop_kept() drop dead ones; network_change() drops them all
    kept: Arc<Mutex<HashMap<EndpointId, Kept>>>,
    /// [`MESSAGE_IDLE`], shorter in tests.
    idle: Duration,
    /// [`ROOM_CALL_IDLE`], shorter in tests.
    room_idle: Duration,
    /// Bounds on inbound message streams, smaller in tests.
    inbound: InboundLimits,
    /// The protocol levels this side names on every message and answer:
    /// [`Levels::ours`], others in tests.
    levels: Levels,
    hello_slots: Arc<Semaphore>,
    /// Limits on remotes the owner doesn't know; `None` on an endpoint that
    /// keeps no [`KnownRemotes`], as a server's.
    strangers: Option<Arc<Strangers>>,
    /// The endpoint has a direct-path gate (`relay-gate`).
    gated: bool,
}

/// A message connection kept open, and when it closes unless another
/// exchange extends it.
struct Kept {
    connection: Connection,
    until: tokio::time::Instant,
    /// The remote dialed us anew since this one's last exchange (it may
    /// have restarted or moved): the next exchange on it gets
    /// [`SUSPECT_TIMEOUT`], not [`KEPT_TIMEOUT`], before a fresh dial.
    suspect: bool,
}

impl IrohTransport {
    /// Binds with `key` (random when `None`) on `port` (ephemeral when
    /// `None`). Public callers use [`IrohTransport::builder`].
    pub(crate) async fn bind_with(key: Option<[u8; 32]>, port: Option<u16>) -> Result<Self, TransportError> {
        Self::bind_configured(key, port, &|builder| builder).await
    }

    /// [`Self::bind_with`], with `configure` applied to the endpoint builder
    /// last (e.g. a [`DirectGate`](crate::direct_gate::DirectGate)).
    async fn bind_configured(
        key: Option<[u8; 32]>,
        port: Option<u16>,
        configure: &(dyn Fn(iroh::endpoint::Builder) -> iroh::endpoint::Builder + Send + Sync),
    ) -> Result<Self, TransportError> {
        match Self::try_bind(key, port, configure).await {
            Ok(transport) => Ok(transport),
            // A pinned port can be taken (another profile, a stale process);
            // fall back to ephemeral rather than fail to start.
            Err(error) if port.is_some() => {
                tracing::warn!(target: "idfon.core", port = ?port, error = %error, "endpoint port unavailable; binding ephemeral");
                Self::try_bind(key, None, configure).await
            }
            Err(error) => Err(error),
        }
    }

    async fn try_bind(
        key: Option<[u8; 32]>,
        port: Option<u16>,
        configure: &(dyn Fn(iroh::endpoint::Builder) -> iroh::endpoint::Builder + Send + Sync),
    ) -> Result<Self, TransportError> {
        // Relay selection: parameter > configuration, no default
        // (docs/relay-config.md). A relay is the fallback when direct UDP is
        // impossible (enterprise NAT); its WebSocket transport uses TCP 443,
        // which such networks allow.
        let relay = crate::relay::resolve();
        let mut builder = crate::relay::apply(
            crate::tls::builder()
                .alpns(vec![MESSAGE_ALPN.to_vec(), crate::alpn::HELLO.to_vec()])
                .transport_config(transport_config(None)),
            &relay,
        )
        .map_err(|error| TransportError::Failed(error.to_string()))?;
        if let Some(key) = key {
            builder = builder.secret_key(SecretKey::from_bytes(&key));
        }
        if let Some(port) = port {
            let addresses: &[std::net::IpAddr] = if crate::relay::on_loopback() {
                &[std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)]
            } else {
                &[Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()]
            };
            builder = builder.clear_ip_transports();
            for address in addresses {
                builder = builder
                    .bind_addr(SocketAddr::new(*address, port))
                    .map_err(|error| TransportError::Failed(error.to_string()))?;
            }
        }
        // Relay-only (enterprise NAT: direct UDP unavailable). Last, so it also
        // drops the pinned-port IP transports above; the endpoint then
        // publishes no IP addrs, forcing peers onto the relay.
        if relay.only {
            builder = builder.clear_ip_transports();
        }
        let endpoint = configure(builder)
            .bind()
            .await
            .map_err(|error| TransportError::Failed(error.to_string()))?;
        Ok(Self {
            endpoint,
            alpn: MESSAGE_ALPN.to_vec(),
            side_channels: Arc::new(Mutex::new(HashMap::new())),
            gossip: Arc::new(Mutex::new(None)),
            kept: Arc::new(Mutex::new(HashMap::new())),
            idle: MESSAGE_IDLE,
            room_idle: ROOM_CALL_IDLE,
            inbound: InboundLimits::default(),
            levels: Levels::ours(),
            hello_slots: Arc::new(Semaphore::new(HELLO_SLOTS)),
            strangers: None,
            gated: false,
        })
    }

    /// Why a dial failed. A device that answered but speaks no message
    /// protocol of ours is asked which levels it speaks.
    async fn dial_failure(&self, target: &EndpointAddr, error: &ConnectError) -> TransportError {
        if no_common_protocol(error) {
            let theirs = ask_hello(&self.endpoint, target).await;
            tracing::warn!(target: "idfon.core", remote = %target.id, ?theirs, "no common message protocol");
            if let Some(behind) = theirs.and_then(|theirs| self.levels.behind_when_unread(theirs)) {
                return TransportError::UpdateRequired(behind);
            }
        }
        TransportError::Failed(error.to_string())
    }

    /// The open connection kept for `remote`, if any.
    #[cfg(test)]
    fn kept(&self, remote: EndpointId) -> Option<Connection> {
        self.kept_entry(remote).map(|(connection, _)| connection)
    }

    /// The open connection kept for `remote`, and whether it is suspect.
    fn kept_entry(&self, remote: EndpointId) -> Option<(Connection, bool)> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        match kept.get(&remote) {
            Some(entry) if entry.connection.close_reason().is_none() => Some((entry.connection.clone(), entry.suspect)),
            Some(_) => {
                kept.remove(&remote);
                None
            }
            None => None,
        }
    }

    /// How long a connection stays open after an exchange of `message`.
    fn idle_after(&self, message: &MessageEnvelope) -> Duration {
        match &message.content {
            MessageContent::Text { text } if room_call::is_room_call_control(text) => self.room_idle.max(self.idle),
            _ => self.idle,
        }
    }

    /// Keep `connection` for the next message to its remote, after an
    /// exchange on it, for at least `idle` more. One per remote: when another
    /// is kept already, this one closes, as every connection did before (no
    /// in-flight exchange on the kept one is cut).
    fn keep(&self, connection: Connection, idle: Duration) {
        let remote = connection.remote_id();
        let until = tokio::time::Instant::now() + idle;
        {
            let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            match kept.get_mut(&remote) {
                Some(entry) if entry.connection.stable_id() == connection.stable_id() => {
                    entry.until = entry.until.max(until);
                    entry.suspect = false;
                    return;
                }
                Some(entry) if entry.connection.close_reason().is_none() => {
                    connection.close(0u8.into(), b"message sent");
                    return;
                }
                _ => {
                    kept.insert(
                        remote,
                        Kept {
                            connection: connection.clone(),
                            until,
                            suspect: false,
                        },
                    );
                }
            }
        }
        // Close it once idle, and forget it once closed. Weak: a dropped
        // transport takes its connections down with its endpoint.
        let kept = Arc::downgrade(&self.kept);
        let id = connection.stable_id();
        tokio::spawn(async move {
            loop {
                // Gone from the map (evicted: `forget_kept`, a newer inbound
                // connection from the remote): it no longer serves sends, and
                // closes at its idle time, so an exchange still on it finishes.
                let (due, evicted) = {
                    let Some(kept) = kept.upgrade() else { return };
                    let kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                    match kept.get(&remote) {
                        Some(entry) if entry.connection.stable_id() == id => (entry.until, false),
                        _ => (tokio::time::Instant::now() + KEPT_TIMEOUT, true),
                    }
                };
                let closed = tokio::select! {
                    _ = tokio::time::sleep_until(due) => false,
                    _ = connection.closed() => true,
                };
                if evicted {
                    connection.close(0u8.into(), b"idle");
                    return;
                }
                let Some(kept) = kept.upgrade() else { return };
                let done = {
                    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                    match kept.get(&remote).filter(|entry| entry.connection.stable_id() == id) {
                        // Evicted while it slept: the next round closes it.
                        None => false,
                        Some(entry) if closed || entry.until <= tokio::time::Instant::now() => {
                            kept.remove(&remote);
                            true
                        }
                        Some(_) => false,
                    }
                };
                if done {
                    connection.close(0u8.into(), b"idle");
                    return;
                }
            }
        });
    }

    /// Forget a kept connection an exchange failed on, and close it.
    fn drop_kept(&self, connection: &Connection) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept
            .get(&connection.remote_id())
            .is_some_and(|entry| entry.connection.stable_id() == connection.stable_id())
        {
            kept.remove(&connection.remote_id());
        }
        connection.close(0u8.into(), b"exchange failed");
    }

    /// Stop using every kept connection: the next send to each remote dials
    /// fresh. Each closes once idle, so an exchange still on it finishes.
    /// For a network change, when a kept connection may hold a path that is
    /// gone (a dead path stalls an exchange up to [`KEPT_TIMEOUT`] first).
    pub fn forget_kept(&self) -> usize {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let count = kept.len();
        kept.clear();
        count
    }

    /// This device's network changed (or may have: the app came back to
    /// the foreground): kept connections are dropped ([`Self::forget_kept`])
    /// and iroh re-checks its paths now instead of at its next probe.
    pub async fn network_change(&self) {
        let forgotten = self.forget_kept();
        tracing::debug!(target: "idfon.core", forgotten, "network change: kept connections dropped");
        self.endpoint.network_change().await;
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The remotes whose inbound messages take the known lane; empty (every
    /// remote a stranger) until the owner fills it.
    pub fn known_remotes(&self) -> Arc<KnownRemotes> {
        Arc::clone(&self.inbound.known)
    }

    pub fn enable_gossip(&self) -> Arc<GossipService> {
        let mut slot = self.gossip.lock().expect("gossip state poisoned");
        if let Some(service) = slot.as_ref() {
            return service.clone();
        }
        let service = Arc::new(GossipService::start(self));
        *slot = Some(service.clone());
        service
    }

    /// Registers a side-channel ALPN: inbound connections speaking `alpn`
    /// are forwarded to `sender`. The ALPN is added to the endpoint's
    /// accepted set immediately; dropping the returned guard unregisters
    /// the forwarder (the ALPN stays accepted — re-register on next use) and
    /// gives the ALPN back to the one registered before it, if still held.
    ///
    /// Strangers get as far on it as anyone, as call media needs. A protocol
    /// anyone may knock on takes [`Self::add_limited_side_channel`].
    pub fn add_side_channel(&self, alpn: &[u8], sender: mpsc::Sender<Connection>) -> SideChannelGuard {
        self.add_limited_side_channel(alpn, sender, Reach::Open)
    }

    /// [`Self::add_side_channel`] on which strangers only get as far as
    /// `reach`, on an endpoint that knows its remotes ([`KnownRemotes`]).
    pub fn add_limited_side_channel(
        &self,
        alpn: &[u8],
        sender: mpsc::Sender<Connection>,
        reach: Reach,
    ) -> SideChannelGuard {
        {
            let mut channels = self.side_channels.lock().expect("side channels poisoned");
            channels.entry(alpn.to_vec()).or_default().push((sender.clone(), reach));
            let mut accepted = vec![MESSAGE_ALPN.to_vec(), crate::alpn::HELLO.to_vec()];
            accepted.extend(channels.keys().cloned());
            self.accept_strangers_on(accepted.clone());
            self.endpoint.set_alpns(accepted);
        }
        SideChannelGuard {
            alpn: alpn.to_vec(),
            sender,
            channels: self.side_channels.clone(),
        }
    }

    /// Limits strangers from here on. Not on a gated endpoint's config: see
    /// [`Strangers`].
    fn limit_strangers(&mut self, strangers: Strangers) {
        self.strangers = Some(Arc::new(strangers));
        self.accept_strangers_on(vec![MESSAGE_ALPN.to_vec(), crate::alpn::HELLO.to_vec()]);
    }

    fn accept_strangers_on(&self, alpns: Vec<Vec<u8>>) {
        if let Some(strangers) = self.strangers.as_ref().filter(|_| !self.gated) {
            strangers.accept(&self.endpoint, alpns, transport_config(Some(STRANGER_WINDOW)));
        }
    }

    pub async fn shutdown(self) {
        self.endpoint.close().await;
    }

    /// Dials `target` on an arbitrary ALPN and opens one bi-stream. The message
    /// path's `send` hardcodes [`MESSAGE_ALPN`]; side-channel consumers (e.g. the
    /// MCP bridge) use this to speak their own ALPN. Byte framing is the
    /// caller's concern.
    pub async fn open_bi_stream(
        &self,
        target: &EndpointAddr,
        alpn: &[u8],
    ) -> Result<(Connection, SendStream, RecvStream), TransportError> {
        let (connection, send, recv) = connect_attempts(EXCHANGE_ATTEMPTS, EXCHANGE_TIMEOUT, || async {
            let connection = self
                .endpoint
                .connect(target.clone(), alpn)
                .await
                .map_err(|error| TransportError::Failed(error.to_string()))?;
            let (send, recv) = connection
                .open_bi()
                .await
                .map_err(|error| TransportError::Failed(error.to_string()))?;
            Ok((connection, send, recv))
        })
        .await?;
        Ok((connection, send, recv))
    }

    /// Accepts authenticated message frames and returns application acknowledgments.
    pub async fn serve<F, Fut>(&self, handler: F) -> Result<(), TransportError>
    where
        F: Fn(MessageEnvelope) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        self.serve_with_peer(move |message, _remote_id| handler(message)).await
    }

    /// Like [`Self::serve`], but also gives the handler the sender's dial
    /// address as this endpoint knows it after the handshake: the
    /// authenticated remote id plus the paths iroh has for it. A receiver
    /// can use it to answer a sender it has no record of (contact requests,
    /// docs/protocol.md).
    pub async fn serve_with_remote_addr<F, Fut>(&self, handler: F) -> Result<(), TransportError>
    where
        F: Fn(MessageEnvelope, EndpointAddr) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        let endpoint = self.endpoint.clone();
        self.serve_with_peer(move |message, remote_id| {
            let endpoint = endpoint.clone();
            let handler = handler.clone();
            async move {
                let address = match endpoint.remote_info(remote_id).await {
                    Some(info) => {
                        EndpointAddr::from_parts(remote_id, info.into_addrs().map(|address| address.into_addr()))
                    }
                    None => EndpointAddr::new(remote_id),
                };
                handler(message, address).await
            }
        })
        .await
    }

    /// Like [`Self::serve`], but also gives the handler Iroh's authenticated
    /// remote endpoint ID. Protocols that carry a signed endpoint ID should
    /// compare it with this value before accepting the message.
    pub async fn serve_with_peer<F, Fut>(&self, handler: F) -> Result<(), TransportError>
    where
        F: Fn(MessageEnvelope, EndpointId) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        loop {
            let incoming = self.endpoint.accept().await.ok_or(TransportError::Closed)?;
            let handler = handler.clone();
            let alpn = self.alpn.clone();
            let side_channels = self.side_channels.clone();
            let inbound = self.inbound.clone();
            let kept = Arc::clone(&self.kept);
            let levels = self.levels;
            let hello_slots = Arc::clone(&self.hello_slots);
            let strangers = self.strangers.clone();
            // The handshake is awaited inside the task: a half-open or
            // abandoned handshake (stray UDP, a competing multi-path dial)
            // must not head-of-line block every later connection for its full
            // ~30 s timeout — that was the intermittent 30 s message stall.
            tokio::spawn(async move {
                let config = strangers.as_ref().and_then(|strangers| strangers.config());
                let accepting = match config {
                    Some(config) => incoming.accept_with(config),
                    None => incoming.accept(),
                };
                let connection = match accepting {
                    Ok(accepting) => accepting.await.map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                let connection = match connection {
                    Ok(connection) => connection,
                    Err(error) => {
                        // Expected noise, per iroh's Incoming::accept docs: the
                        // QUIC socket receives unsolicited datagrams that abort
                        // handshakes. Sends retry, so delivery is unaffected.
                        tracing::debug!(target: "idfon.core", error = %error, "message connection handshake aborted (background UDP noise)");
                        return;
                    }
                };
                let remote_id = connection.remote_id();
                let forwarder = side_channels
                    .lock()
                    .expect("side channels poisoned")
                    .get(connection.alpn())
                    .and_then(|senders| senders.last().cloned());
                if let Some(strangers) = &strangers {
                    let reach = match &forwarder {
                        Some((_, reach)) => *reach,
                        None if connection.alpn() == alpn => Reach::Counted,
                        None => Reach::Small,
                    };
                    strangers.meet(&connection, reach, &inbound.known);
                }
                if connection.alpn() == crate::alpn::HELLO {
                    match hello_slots.try_acquire() {
                        Ok(_slot) => answer_hello(connection, levels).await,
                        Err(_) => connection.close(0u8.into(), b"busy"),
                    }
                    return;
                }
                // Side-channel ALPNs (e.g. live-call MoQ sessions) are handed to
                // whoever registered them; nobody home → close. They never reach
                // the message path below (which owns the connection).
                if let Some((sender, _)) = forwarder {
                    if sender.send(connection).await.is_err() {
                        tracing::warn!("side channel closed, inbound connection dropped");
                    }
                    return;
                }
                if connection.alpn() != alpn {
                    tracing::warn!(target: "idfon.core", "message protocol failed: ALPN mismatch");
                    connection.close(1u8.into(), b"message rejected");
                    return;
                }
                // The remote dialed us anew: it may have restarted or moved,
                // and the connection we kept to it may hold a path that is
                // gone. The next send on it gets a short bound.
                suspect_kept(&kept, remote_id, connection.stable_id());
                // One message per stream, as many streams as the sender opens:
                // a sender keeps its connection for its next message (see
                // `IrohTransport::kept`). Each message is authorized on its own
                // by `handler`, keyed on the connection's authenticated remote.
                //
                // Bounded ([`InboundLimits`]): the remote may be anyone. A
                // slot is taken before the accept, so streams past the limit
                // wait in QUIC instead of each holding a task and a frame.
                // The message path opens no unidirectional streams, and the
                // peer gets no credit for more streams than are served.
                let streams = match strangers {
                    Some(_) if !inbound.known.contains(&remote_id) => inbound.streams.min(STRANGER_STREAMS),
                    _ => inbound.streams,
                };
                connection.set_max_concurrent_uni_streams(0u8.into());
                connection.set_max_concurrent_bi_streams((streams as u32).into());
                let slots = Arc::new(Semaphore::new(streams));
                loop {
                    let Ok(slot) = slots.clone().acquire_owned().await else {
                        return;
                    };
                    let Some((send, recv)) = next_bi_stream(&connection).await else {
                        return;
                    };
                    let handler = handler.clone();
                    let connection = connection.clone();
                    let inbound = inbound.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        if let Err(error) = serve_stream(send, recv, remote_id, handler, &inbound, levels).await {
                            tracing::warn!(target: "idfon.core", error = %error, "message protocol failed");
                            connection.close(1u8.into(), b"message rejected");
                        }
                    });
                }
            });
        }
    }
}

/// The remote's next stream, on a protocol without unidirectional ones:
/// `None` once the connection ends, or at the first of those, which closes
/// it. Setting their number to 0 takes back none of the hundred that the
/// handshake granted, and what came on them stayed in memory, a megabyte
/// each, for as long as the remote kept the connection.
pub async fn next_bi_stream(connection: &Connection) -> Option<(SendStream, RecvStream)> {
    tokio::select! {
        stream = connection.accept_bi() => stream.ok(),
        Ok(_) = connection.accept_uni() => {
            connection.close(1u8.into(), b"no unidirectional streams");
            None
        }
    }
}

/// Mark the connection kept for `remote` suspect, unless it is `current`
/// (the inbound one itself): its next exchange gets [`SUSPECT_TIMEOUT`]
/// before the send dials fresh.
fn suspect_kept(kept: &Mutex<HashMap<EndpointId, Kept>>, remote: EndpointId, current: usize) {
    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = kept
        .get_mut(&remote)
        .filter(|entry| entry.connection.stable_id() != current)
    {
        entry.suspect = true;
    }
}

/// One message on one stream: read it, hand it to `handler`, answer with
/// its acknowledgment.
async fn serve_stream<F, Fut>(
    mut send: SendStream,
    mut recv: RecvStream,
    remote_id: EndpointId,
    handler: F,
    limits: &InboundLimits,
    levels: Levels,
) -> Result<(), TransportError>
where
    F: Fn(MessageEnvelope, EndpointId) -> Fut,
    Fut: Future<Output = Result<MessageAck, TransportError>>,
{
    // The frame slot is held until the message is handled: the decoded
    // message is as large as its frame. Not while the answer goes out: a
    // sender that reads no answer kept its slot for as long as its connection.
    let (frame, frame_slot) = tokio::time::timeout(limits.frame_timeout, async {
        let closed = || TransportError::Failed("the endpoint is closing".into());
        let lane = match limits.known.standing(&remote_id) {
            Standing::Contact => Some(&limits.frames),
            Standing::Member => Some(&limits.member_frames),
            Standing::Stranger => None,
        };
        let (slot, turn) = if let Some(lane) = lane {
            // Their own share first: what waits for that waits in nobody's way.
            let share = limits.share_of(remote_id).acquire_owned().await;
            let share = share.map_err(|_| closed())?;
            let slot = Arc::clone(lane).acquire_owned().await;
            ((slot.map_err(|_| closed())?, Some(share)), None)
        } else {
            let place = limits.stranger_readers.place(&limits.stranger_frames).await;
            let (slot, turn) = place.ok_or_else(closed)?;
            ((slot, None), Some(turn))
        };
        let given_up = async {
            match &turn {
                Some(turn) => turn.is_over().await,
                None => std::future::pending().await,
            }
        };
        let frame = tokio::select! {
            // A frame that is all here is served, cut off or not.
            biased;
            frame = recv.read_to_end(MAX_FRAME_BYTES + 4) => {
                frame.map_err(|error| TransportError::Failed(error.to_string()))?
            }
            () = given_up => return Err(TransportError::Failed("too slow while others waited".into())),
        };
        Ok::<_, TransportError>((frame, slot))
    })
    .await
    .map_err(|_| TransportError::Failed("no whole message in time".into()))??;
    let mut ack = match decode_frame::<MessageEnvelope>(&frame) {
        Ok(message) => {
            drop(frame);
            handler(message, remote_id).await?
        }
        Err(error) => MessageAck::for_unread(&frame, levels)
            .ok_or_else(|| TransportError::Failed(format!("invalid message: {error}")))?,
    };
    ack.levels = Some(levels);
    drop(frame_slot);
    if let AckStatus::Rejected(error) = &ack.status {
        tracing::info!(target: "idfon.core", remote = %remote_id, code = ?error.code, reason = %error.message, "message rejected");
    }
    let ack_frame = encode_frame(&ack).map_err(|_| TransportError::MessageTooLarge)?;
    // The sender gives the credit this write needs, or doesn't.
    tokio::time::timeout(limits.frame_timeout, send.write_all(&ack_frame))
        .await
        .map_err(|_| TransportError::Failed("the answer was not taken in time".into()))?
        .map_err(|error| TransportError::Failed(error.to_string()))?;
    send.finish().map_err(|error| TransportError::Failed(error.to_string()))
}

impl IrohTransport {
    /// The front door: `IrohTransport::builder().secret_key(k).spawn().await?`
    /// binds an endpoint and keeps it accepting, so protocols registered on
    /// it (`idfon_h3::serve_router`, MCP) get
    /// their connections without a hand-run accept loop.
    pub fn builder() -> NodeBuilder {
        NodeBuilder::default()
    }
}

/// Options for binding an endpoint. Nothing here reads the environment.
#[derive(Debug, Default, Clone)]
pub struct NodeBuilder {
    key: Option<[u8; 32]>,
    port: Option<u16>,
}

impl NodeBuilder {
    /// The endpoint's secret key (its identity). Default: a fresh random key.
    pub fn secret_key(mut self, key: [u8; 32]) -> Self {
        self.key = Some(key);
        self
    }

    /// The endpoint's identity (same as `secret_key(identity.secret_bytes())`).
    pub fn identity(self, identity: &crate::IdentityKey) -> Self {
        self.secret_key(identity.secret_bytes())
    }

    /// Pin the UDP port so the address survives restarts (falls back to an
    /// ephemeral port if taken). Default: ephemeral.
    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Pin the port from the `IDFON_ENDPOINT_PORT` setting (env var, else
    /// `endpoint.port` in `~/.idfon/config.toml`), if set. Opt-in: the
    /// builder reads no configuration unless asked.
    pub fn port_from_config(mut self) -> Self {
        if let Some(port) = idfon_config::get("IDFON_ENDPOINT_PORT").and_then(|v| v.trim().parse().ok()) {
            self.port = Some(port);
        }
        self
    }

    /// Bind only. You then run [`IrohTransport::serve`] (or
    /// [`IrohTransport::serve_with_peer`]) yourself.
    pub async fn bind(self) -> Result<IrohTransport, TransportError> {
        IrohTransport::bind_with(self.key, self.port).await
    }

    /// Bind and accept in the background. Message frames are refused; use
    /// [`Self::spawn_with`] to handle them.
    pub async fn spawn(self) -> Result<Node, TransportError> {
        self.spawn_with(|_message, _remote| async {
            Err::<MessageAck, _>(TransportError::Failed("this node accepts no messages".into()))
        })
        .await
    }

    /// Bind and accept in the background, handing message frames to
    /// `handler` (with the authenticated remote endpoint id).
    pub async fn spawn_with<F, Fut>(self, handler: F) -> Result<Node, TransportError>
    where
        F: Fn(MessageEnvelope, EndpointId) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        let transport = Arc::new(self.bind().await?);
        let serving = Arc::clone(&transport);
        let task = tokio::spawn(async move {
            if let Err(error) = serving.serve_with_peer(handler).await {
                tracing::debug!(target: "idfon.core", error = %error, "node accept loop ended");
            }
        });
        Ok(Node { transport, task })
    }
}

/// A bound endpoint with its accept loop running. Derefs to
/// [`IrohTransport`]; [`Node::transport`] gives the `Arc` that protocol
/// crates take. Dropping it stops accepting (the endpoint itself closes
/// when the last `Arc` goes).
pub struct Node {
    transport: Arc<IrohTransport>,
    task: tokio::task::JoinHandle<()>,
}

impl Node {
    pub fn transport(&self) -> &Arc<IrohTransport> {
        &self.transport
    }
}

impl std::ops::Deref for Node {
    type Target = IrohTransport;

    fn deref(&self) -> &IrohTransport {
        &self.transport
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Owns the active endpoint and swaps it only after the replacement is bound.
pub struct TransportManager {
    /// A std lock, never held across an await: every access is a map read
    /// or a swap after the replacement is bound.
    // carried-state: scope=launch, ends=install() replaces an identity's endpoint on rebind; no removal,
    // drops with the manager
    current: RwLock<HashMap<String, Arc<IrohTransport>>>,
    /// Each identity's direct-path gate, kept across rebinds; `None` when the
    /// manager binds ungated endpoints.
    #[cfg(feature = "relay-gate")]
    gates: Option<RwLock<HashMap<String, Arc<crate::direct_gate::DirectGate>>>>,
    /// Each identity's known remotes, kept across rebinds.
    // carried-state: scope=launch+contact, ends=each daemon save resets each list (refresh_known_remotes);
    // no identity's entry is removed
    known: RwLock<HashMap<String, Arc<KnownRemotes>>>,
}

impl TransportManager {
    /// Binds the default identity's endpoint with `key` on `port` (pinned
    /// so paired apps keep its address; `None` = ephemeral). Additional
    /// identities always bind ephemeral, so a pinned port cannot conflict.
    pub async fn bind(key: Option<[u8; 32]>, port: Option<u16>) -> Result<Self, TransportError> {
        Self {
            current: RwLock::default(),
            known: RwLock::default(),
            #[cfg(feature = "relay-gate")]
            gates: None,
        }
        .bind_default(key, port)
        .await
    }

    /// [`Self::bind`], with a [`DirectGate`](crate::direct_gate::DirectGate)
    /// on every identity's endpoint: remotes stay on the relay until
    /// [`Self::direct_gate`]'s allow list names them. Empty at first.
    #[cfg(feature = "relay-gate")]
    pub async fn bind_gated(key: Option<[u8; 32]>, port: Option<u16>) -> Result<Self, TransportError> {
        Self {
            current: RwLock::default(),
            known: RwLock::default(),
            gates: Some(RwLock::default()),
        }
        .bind_default(key, port)
        .await
    }

    async fn bind_default(self, key: Option<[u8; 32]>, port: Option<u16>) -> Result<Self, TransportError> {
        let transport = self.bind_identity("default", key, port).await?;
        self.install("default", Arc::new(transport));
        Ok(self)
    }

    /// Binds `identity`'s endpoint with its gate and its known remotes.
    async fn bind_identity(
        &self,
        identity: &str,
        key: Option<[u8; 32]>,
        port: Option<u16>,
    ) -> Result<IrohTransport, TransportError> {
        let mut transport = IrohTransport::bind_configured(key, port, &self.configure(identity)).await?;
        transport.inbound.known = self.known_remotes(identity);
        #[cfg(feature = "relay-gate")]
        {
            transport.gated = self.gates.is_some();
        }
        transport.limit_strangers(Strangers::new());
        Ok(transport)
    }

    /// The remotes whose inbound messages to `identity` take the known lane
    /// ([`KnownRemotes`]); the owner keeps it current.
    pub fn known_remotes(&self, identity: &str) -> Arc<KnownRemotes> {
        if let Some(known) = self.known.read().unwrap_or_else(PoisonError::into_inner).get(identity) {
            return Arc::clone(known);
        }
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(known.entry(identity.into()).or_default())
    }

    /// The identity's direct-path gate (`None` when ungated).
    #[cfg(feature = "relay-gate")]
    pub fn direct_gate(&self, identity: &str) -> Option<Arc<crate::direct_gate::DirectGate>> {
        let gates = self.gates.as_ref()?;
        if let Some(gate) = gates.read().unwrap_or_else(PoisonError::into_inner).get(identity) {
            return Some(Arc::clone(gate));
        }
        let mut gates = gates.write().unwrap_or_else(PoisonError::into_inner);
        Some(Arc::clone(gates.entry(identity.into()).or_default()))
    }

    /// What to apply to `identity`'s endpoint builder: its gate, if any.
    fn configure(&self, identity: &str) -> impl Fn(iroh::endpoint::Builder) -> iroh::endpoint::Builder + Send + Sync {
        #[cfg(feature = "relay-gate")]
        {
            let gate = self.direct_gate(identity);
            move |builder| match &gate {
                Some(gate) => gate.attach(builder.transport_config(transport_config(Some(STRANGER_WINDOW)))),
                None => builder,
            }
        }
        #[cfg(not(feature = "relay-gate"))]
        {
            let _ = identity;
            |builder| builder
        }
    }

    pub fn endpoint_id(&self, identity: &str) -> Option<String> {
        self.current(identity)
            .map(|transport| transport.endpoint().id().to_string())
    }

    pub fn endpoint_ticket(&self, identity: &str) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.current(identity)?.endpoint().addr()).ok()
    }

    fn transports(&self) -> Vec<Arc<IrohTransport>> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Every identity endpoint's [`IrohTransport::forget_kept`]; how many
    /// connections were dropped.
    pub fn forget_kept(&self) -> usize {
        self.transports().iter().map(|transport| transport.forget_kept()).sum()
    }

    /// Every identity endpoint's [`IrohTransport::network_change`].
    pub async fn network_change(&self) {
        for transport in self.transports() {
            transport.network_change().await;
        }
    }

    pub fn current(&self, identity: &str) -> Option<Arc<IrohTransport>> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(identity)
            .cloned()
    }

    /// Swaps in `transport` for `identity`, returning the one it replaced.
    fn install(&self, identity: &str, transport: Arc<IrohTransport>) -> Option<Arc<IrohTransport>> {
        self.current
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(identity.into(), transport)
    }

    pub async fn add_identity(&self, identity: &str, key: [u8; 32]) -> Result<String, TransportError> {
        // Extra identities stay ephemeral: the pinned port belongs to the
        // default identity only.
        let transport = Arc::new(self.bind_identity(identity, Some(key), None).await?);
        let endpoint_id = transport.endpoint().id().to_string();
        self.install(identity, transport);
        Ok(endpoint_id)
    }

    pub async fn serve<F, Fut>(&self, identity: &str, handler: F) -> Result<(), TransportError>
    where
        F: Fn(MessageEnvelope) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        self.serve_current(identity, move |transport| {
            let handler = handler.clone();
            async move { transport.serve(handler).await }
        })
        .await
    }

    /// [`Self::serve`] with the sender's dial address
    /// ([`IrohTransport::serve_with_remote_addr`]).
    pub async fn serve_with_remote_addr<F, Fut>(&self, identity: &str, handler: F) -> Result<(), TransportError>
    where
        F: Fn(MessageEnvelope, EndpointAddr) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<MessageAck, TransportError>> + Send + 'static,
    {
        self.serve_current(identity, move |transport| {
            let handler = handler.clone();
            async move { transport.serve_with_remote_addr(handler).await }
        })
        .await
    }

    /// Runs `serve` on `identity`'s endpoint, and again on the next one
    /// after a rebind. [`Self::rebind`] installs the new endpoint before it
    /// closes the old one, so an endpoint that closed while still installed
    /// closed for good (daemon or runtime shutdown): that ends with
    /// [`TransportError::Closed`]. Serving it again would spin, since its
    /// `accept` returns at once, and a task that never yields holds up the
    /// runtime's shutdown forever.
    async fn serve_current<S, Fut>(&self, identity: &str, serve: S) -> Result<(), TransportError>
    where
        S: Fn(Arc<IrohTransport>) -> Fut,
        Fut: Future<Output = Result<(), TransportError>>,
    {
        let installed = || {
            self.current(identity)
                .ok_or_else(|| TransportError::Failed("identity transport not found".into()))
        };
        let mut current = installed()?;
        loop {
            match serve(Arc::clone(&current)).await {
                Err(TransportError::Closed) => {
                    let next = installed()?;
                    if Arc::ptr_eq(&next, &current) {
                        return Err(TransportError::Closed);
                    }
                    current = next;
                }
                result => return result,
            }
        }
    }

    pub async fn rebind(&self, identity: &str, key: Option<[u8; 32]>) -> Result<String, TransportError> {
        let replacement = Arc::new(self.bind_identity(identity, key, None).await?);
        let id = replacement.endpoint().id().to_string();
        if let Some(old) = self.install(identity, replacement) {
            old.endpoint().close().await;
        }
        Ok(id)
    }

    pub async fn send(
        &self,
        identity: &str,
        target: &EndpointAddr,
        message: &MessageEnvelope,
    ) -> Result<MessageAck, TransportError> {
        self.current(identity)
            .ok_or_else(|| TransportError::Failed("identity transport not found".into()))?
            .send(target, message)
            .await
    }
}

impl MessageTransport for IrohTransport {
    fn send<'a>(&'a self, target: &'a EndpointAddr, message: &'a MessageEnvelope) -> SendFuture<'a> {
        Box::pin(async move {
            // Here, not where it was written: it may have waited through an
            // update of ours.
            let message = &MessageEnvelope {
                levels: Some(self.levels),
                ..message.clone()
            };
            let frame = encode_frame(message).map_err(|_| TransportError::MessageTooLarge)?;
            let idle = self.idle_after(message);
            if let Some((connection, suspect)) = self.kept_entry(target.id) {
                let started = std::time::Instant::now();
                let bound = if suspect { SUSPECT_TIMEOUT } else { KEPT_TIMEOUT };
                match tokio::time::timeout(bound, exchange(&connection, &frame, message)).await {
                    Ok(result @ (Ok(_) | Err(TransportError::Rejected(_) | TransportError::UpdateRequired(_)))) => {
                        tracing::debug!(
                            target: "idfon.core",
                            message_id = %message.message_id,
                            total_ms = started.elapsed().as_millis() as u64,
                            "message exchange on a kept connection"
                        );
                        self.keep(connection, idle);
                        return result;
                    }
                    failed => {
                        let error = match failed {
                            Ok(Err(error)) => error.to_string(),
                            _ => "timed out".into(),
                        };
                        tracing::debug!(target: "idfon.core", error = %error, "kept connection failed; dialing fresh");
                        self.drop_kept(&connection);
                    }
                }
            }
            // One bounded attempt = connect + open + write + ack read (see
            // [`connect_attempts`] for why a bare attempt is unsafe).
            connect_attempts(EXCHANGE_ATTEMPTS, EXCHANGE_TIMEOUT, || async {
                let started = std::time::Instant::now();
                let connection = match self.endpoint.connect(target.clone(), &self.alpn).await {
                    Ok(connection) => connection,
                    Err(error) => return Err(self.dial_failure(target, &error).await),
                };
                let connect_ms = started.elapsed().as_millis() as u64;
                let result = exchange(&connection, &frame, message).await;
                match &result {
                    // The receiver answered, refused or not: the connection
                    // serves the next message.
                    Ok(_) | Err(TransportError::Rejected(_) | TransportError::UpdateRequired(_)) => {
                        tracing::debug!(
                            target: "idfon.core",
                            message_id = %message.message_id,
                            connect_ms,
                            total_ms = started.elapsed().as_millis() as u64,
                            "message exchange timings"
                        );
                        self.keep(connection, idle);
                    }
                    Err(_) => connection.close(0u8.into(), b"exchange failed"),
                }
                result
            })
            .await
        })
    }
}

/// One message on a new stream of `connection`, and its acknowledgment.
async fn exchange(
    connection: &Connection,
    frame: &[u8],
    message: &MessageEnvelope,
) -> Result<MessageAck, TransportError> {
    let (mut send, mut recv) = connection
        .open_bi()
        .await
        .map_err(|error| TransportError::Failed(error.to_string()))?;
    send.write_all(frame)
        .await
        .map_err(|error| TransportError::Failed(error.to_string()))?;
    send.finish()
        .map_err(|error| TransportError::Failed(error.to_string()))?;
    let ack_frame = recv
        .read_to_end(MAX_FRAME_BYTES)
        .await
        .map_err(|error| TransportError::Failed(error.to_string()))?;
    let ack: MessageAck =
        decode_frame(&ack_frame).map_err(|error| TransportError::Failed(format!("invalid acknowledgment: {error}")))?;
    if ack.message_id != message.message_id {
        return Err(TransportError::Failed("acknowledgment message ID mismatch".into()));
    }
    match ack.status {
        AckStatus::Rejected(error) => {
            // Their word on the levels, from the connection that proves it.
            // Whatever they call it: a later build may have another word.
            let behind = match (message.levels, ack.levels) {
                (Some(ours), Some(theirs)) if error.code == ErrorCode::UpdateRequired => {
                    ours.behind_when_unread(theirs)
                }
                (Some(ours), Some(theirs)) if error.retryable => ours.behind(theirs),
                _ => None,
            };
            Err(behind.map_or(TransportError::Rejected(error), TransportError::UpdateRequired))
        }
        _ => Ok(ack),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idfon_protocol::{MessageContent, PeerAuth};

    #[test]
    fn connect_attempts_gives_up_fast_when_dials_hang() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let started = std::time::Instant::now();
            let result: Result<u8, TransportError> =
                connect_attempts(2, Duration::from_millis(50), std::future::pending).await;
            assert!(result.is_err());
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "a hung dial must not stall for iroh's internal retry"
            );
        });
    }

    #[test]
    fn connect_attempts_retries_after_a_hung_dial() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut calls = 0u32;
            let result: Result<u8, TransportError> = connect_attempts(3, Duration::from_millis(50), || {
                calls += 1;
                async move {
                    if calls == 1 {
                        std::future::pending::<()>().await;
                    }
                    Ok(7)
                }
            })
            .await;
            assert_eq!(result.unwrap(), 7);
        });
    }

    const fn levels(speaks: u32, least: u32) -> Levels {
        Levels { speaks, least }
    }

    async fn bound(key: u8, levels: Levels) -> IrohTransport {
        IrohTransport {
            levels,
            ..IrohTransport::builder().secret_key([key; 32]).bind().await.unwrap()
        }
    }

    /// Two builds that share no message protocol: the dial is refused, and
    /// the hello says which one is out.
    #[test]
    fn builds_without_a_common_protocol_learn_who_is_behind() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            for (ours, theirs, behind) in [
                (levels(1, 1), levels(2, 2), Behind::Us),
                (levels(2, 2), levels(1, 1), Behind::Them),
            ] {
                let far = bound(21, theirs).await;
                // As a build that speaks another message protocol would.
                far.endpoint
                    .set_alpns(vec![crate::alpn::HELLO.to_vec(), b"idfon/message/9".to_vec()]);
                let target = far.endpoint.addr();
                let serving = tokio::spawn(async move {
                    let _ = far
                        .serve(|_| async { Err(TransportError::Failed("no message can come".into())) })
                        .await;
                });
                let near = bound(22, ours).await;
                let started = std::time::Instant::now();
                let answer = near.send(&target, &text_message("m1")).await;
                assert!(
                    matches!(&answer, Err(TransportError::UpdateRequired(who)) if *who == behind),
                    "{answer:?}"
                );
                assert!(started.elapsed() < EXCHANGE_TIMEOUT, "answered, not timed out");
                serving.abort();
            }
        });
    }

    /// A message no build of ours could write: its sender is answered, and
    /// told to update only when that would help. So is one who only says hello.
    #[test]
    fn a_message_that_does_not_read_is_answered() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let far = bound(23, levels(1, 1)).await;
            let far_channel = far.add_side_channel(b"idfon-health/1", mpsc::channel(1).0);
            let target = far.endpoint.addr();
            let serving = tokio::spawn(async move {
                let _ = far
                    .serve(|_| async { Err(TransportError::Failed("nothing here reads".into())) })
                    .await;
            });
            // An app's other protocols leave the hello accepted, and its bytes
            // are what every build after the first reads.
            let _channel = far_channel;
            let near = bound(24, levels(1, 1)).await;
            let hello = near.endpoint.connect(target.clone(), b"idfon/hello/1").await.unwrap();
            let said = hello.accept_uni().await.unwrap().read_to_end(1024).await.unwrap();
            assert_eq!(said, br#"{"speaks":1,"least":1}"#);
            hello.close(0u8.into(), b"");
            let ask = async |levels: serde_json::Value| -> MessageAck {
                let connection = near.endpoint.connect(target.clone(), MESSAGE_ALPN).await.unwrap();
                let (mut send, mut recv) = connection.open_bi().await.unwrap();
                let message =
                    serde_json::json!({"message_id": "m1", "content": {"type": "hologram"}, "levels": levels});
                send.write_all(&encode_frame(&message).unwrap()).await.unwrap();
                send.finish().unwrap();
                decode_frame(&recv.read_to_end(MAX_FRAME_BYTES).await.unwrap()).unwrap()
            };
            for (theirs, code, retryable) in [
                (
                    serde_json::json!({"speaks": 2, "least": 1}),
                    ErrorCode::UpdateRequired,
                    true,
                ),
                (
                    serde_json::json!({"speaks": 1, "least": 1}),
                    ErrorCode::InvalidRequest,
                    false,
                ),
                (serde_json::json!("newest"), ErrorCode::InvalidRequest, false),
            ] {
                let ack = ask(theirs.clone()).await;
                assert_eq!(ack.message_id, "m1");
                assert_eq!(ack.levels, Some(levels(1, 1)));
                let AckStatus::Rejected(error) = ack.status else {
                    panic!("{theirs}: {:?}", ack.status)
                };
                assert_eq!((error.code, error.retryable), (code, retryable), "{theirs}");
            }
            serving.abort();
        });
    }

    /// A later build may refuse in other words: its levels say why.
    #[test]
    fn a_refusal_from_a_build_that_does_not_fit_means_an_update() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let far = bound(25, levels(3, 3)).await;
            let target = far.endpoint.addr();
            let serving = tokio::spawn(async move {
                let _ = far
                    .serve(|_| async {
                        Ok(serde_json::from_value(
                            serde_json::json!({"message_id": "m1", "status": "not_in_this_form"}),
                        )
                        .unwrap())
                    })
                    .await;
            });
            let near = bound(26, levels(1, 1)).await;
            let answer = near.send(&target, &text_message("m1")).await;
            assert!(
                matches!(answer, Err(TransportError::UpdateRequired(Behind::Us))),
                "{answer:?}"
            );
            serving.abort();
        });
    }

    /// Direct on loopback: tests never use a public relay.
    fn no_relay() {
        crate::relay::test_without_relay();
    }

    #[test]
    fn transport_manager_rebinds_to_a_new_endpoint() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let manager = TransportManager::bind(Some([1; 32]), None).await.unwrap();
            let first = manager.endpoint_id("default").unwrap();
            let second = manager.rebind("default", Some([2; 32])).await.unwrap();
            assert_ne!(first, second);
            manager.rebind("default", Some([1; 32])).await.unwrap();
        });
    }

    /// An identity's serve loop moves to the new endpoint after a rebind,
    /// and ends when its endpoint closes without one (shutdown). It used to
    /// serve the closed endpoint again, whose `accept` returns at once: a
    /// task that spun without yielding, so dropping the runtime never
    /// finished (a daemon test hung 25 minutes, 2026-12-20).
    #[test]
    fn identity_serving_follows_a_rebind_and_ends_when_the_endpoint_closes() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let outcome = runtime.block_on(async {
            let manager = Arc::new(TransportManager::bind(None, None).await.unwrap());
            let accept = |message: MessageEnvelope| async move {
                Ok(MessageAck {
                    message_id: message.message_id,
                    status: AckStatus::Accepted,
                    levels: None,
                })
            };
            let served = {
                let manager = Arc::clone(&manager);
                tokio::spawn(async move {
                    manager
                        .serve_with_remote_addr("default", move |message, _| accept(message))
                        .await
                })
            };
            let served_plain = {
                let manager = Arc::clone(&manager);
                tokio::spawn(async move { manager.serve("default", accept).await })
            };
            let sender = IrohTransport::builder().bind().await.unwrap();
            // An answer from the first endpoint: a loop is serving it.
            let first = manager.current("default").unwrap();
            let before = tokio::time::timeout(
                Duration::from_secs(10),
                sender.send(&first.endpoint().addr(), &text_message("before-rebind")),
            )
            .await;
            manager.rebind("default", None).await.unwrap();
            let rebound = manager.current("default").unwrap();
            let after = tokio::time::timeout(
                Duration::from_secs(10),
                sender.send(&rebound.endpoint().addr(), &text_message("after-rebind")),
            )
            .await;
            sender.endpoint().close().await;
            rebound.endpoint().close().await;
            let ended = tokio::time::timeout(Duration::from_secs(5), async {
                (served.await.ok(), served_plain.await.ok())
            })
            .await;
            (before, after, ended)
        });
        // A serve loop that spins never yields: give up on it instead of
        // waiting for it forever, so a regression fails instead of hanging.
        runtime.shutdown_timeout(Duration::from_secs(1));
        let (before, after, ended) = outcome;
        let before = before.expect("the first endpoint answered in time").unwrap();
        assert_eq!(before.status, AckStatus::Accepted);
        let after = after.expect("the rebound endpoint answered in time").unwrap();
        assert_eq!(after.status, AckStatus::Accepted);
        let (served, served_plain) = ended.expect("both serve loops ended once the endpoint closed");
        assert!(matches!(served, Some(Err(TransportError::Closed))), "{served:?}");
        assert!(
            matches!(served_plain, Some(Err(TransportError::Closed))),
            "{served_plain:?}"
        );
    }

    #[test]
    fn iroh_transport_round_trips_a_message_ack() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = IrohTransport::builder().bind().await.unwrap();
            let sender = IrohTransport::builder().bind().await.unwrap();
            let receiver = std::sync::Arc::new(receiver);
            let task_receiver = std::sync::Arc::clone(&receiver);
            let task = tokio::spawn(async move {
                task_receiver
                    .serve(|message| async move {
                        Ok(MessageAck {
                            message_id: message.message_id,
                            status: AckStatus::Accepted,
                            levels: None,
                        })
                    })
                    .await
            });
            let message = MessageEnvelope {
                device_set: None,
                group_digest: None,
                levels: None,
                message_id: "msg-iroh".into(),
                sender: PeerAuth {
                    peer_id: "peer".into(),
                    endpoint_id: "endpoint".into(),
                    signature: "sig".into(),
                },
                content: MessageContent::Text { text: "hello".into() },
                idempotency_key: "key-iroh".into(),
                capability_ticket: None,
                conversation: None,
                trace: None,
                telemetry: None,
                context: None,
                introduction: None,
                swap: None,
            };
            let ack = sender.send(&receiver.endpoint().addr(), &message).await.unwrap();
            assert_eq!(ack.message_id, message.message_id);
            assert_eq!(ack.status, AckStatus::Accepted);
            task.abort();
            let _ = task.await;
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// A refused message reaches the sender as the receiver's reason, after
    /// one exchange: no fresh redial, no "invalid acknowledgment".
    #[test]
    fn iroh_transport_returns_a_rejection_without_redialing() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = std::sync::Arc::new(IrohTransport::builder().bind().await.unwrap());
            let sender = IrohTransport::builder().bind().await.unwrap();
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let task_receiver = std::sync::Arc::clone(&receiver);
            let task_calls = std::sync::Arc::clone(&calls);
            let task = tokio::spawn(async move {
                task_receiver
                    .serve(move |message| {
                        task_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async move {
                            Ok(MessageAck {
                                message_id: message.message_id,
                                status: AckStatus::Rejected(ApiError {
                                    code: idfon_protocol::ErrorCode::CapabilityDenied,
                                    message: "sender lacks message.receive capability".into(),
                                    retryable: false,
                                    retry_after_ms: None,
                                    next: Vec::new(),
                                }),
                                levels: None,
                            })
                        }
                    })
                    .await
            });
            let message = MessageEnvelope {
                device_set: None,
                group_digest: None,
                levels: None,
                message_id: "msg-rejected".into(),
                sender: PeerAuth {
                    peer_id: "peer".into(),
                    endpoint_id: "endpoint".into(),
                    signature: "sig".into(),
                },
                content: MessageContent::Text { text: "hello".into() },
                idempotency_key: "key-rejected".into(),
                capability_ticket: None,
                conversation: None,
                trace: None,
                telemetry: None,
                context: None,
                introduction: None,
                swap: None,
            };
            let error = sender.send(&receiver.endpoint().addr(), &message).await.unwrap_err();
            let TransportError::Rejected(error) = error else {
                panic!("expected a rejection, got {error}");
            };
            assert_eq!(error.code, idfon_protocol::ErrorCode::CapabilityDenied);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            task.abort();
            let _ = task.await;
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    fn text_message(id: &str) -> MessageEnvelope {
        MessageEnvelope {
            device_set: None,
            group_digest: None,
            levels: None,
            message_id: id.into(),
            sender: PeerAuth {
                peer_id: "peer".into(),
                endpoint_id: "endpoint".into(),
                signature: "sig".into(),
            },
            content: MessageContent::Text { text: "hello".into() },
            idempotency_key: format!("key-{id}"),
            capability_ticket: None,
            conversation: None,
            trace: None,
            telemetry: None,
            context: None,
            introduction: None,
            swap: None,
        }
    }

    /// Serve `receiver`, accepting every message.
    fn accept_all(receiver: &Arc<IrohTransport>) -> tokio::task::JoinHandle<Result<(), TransportError>> {
        let receiver = Arc::clone(receiver);
        tokio::spawn(async move {
            receiver
                .serve(|message| async move {
                    Ok(MessageAck {
                        message_id: message.message_id,
                        status: AckStatus::Accepted,
                        levels: None,
                    })
                })
                .await
        })
    }

    /// The next message to the same remote rides the connection the last one
    /// opened, as a new stream the receiver serves: no handshake per message.
    #[test]
    fn iroh_transport_keeps_its_connection_for_the_next_message() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let sender = IrohTransport::builder().bind().await.unwrap();
            let task = accept_all(&receiver);
            let (addr, remote) = (receiver.endpoint().addr(), receiver.endpoint().id());
            sender.send(&addr, &text_message("one")).await.unwrap();
            let first = sender.kept(remote).expect("kept").stable_id();
            for id in ["two", "three"] {
                let ack = sender.send(&addr, &text_message(id)).await.unwrap();
                assert_eq!(ack.message_id, id);
                assert_eq!(sender.kept(remote).expect("kept").stable_id(), first);
            }
            task.abort();
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// A kept connection closes once idle: iroh pings an open one every 5 s.
    #[test]
    fn a_kept_connection_closes_when_idle() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let mut sender = IrohTransport::builder().bind().await.unwrap();
            sender.idle = Duration::from_millis(200);
            let task = accept_all(&receiver);
            let remote = receiver.endpoint().id();
            sender
                .send(&receiver.endpoint().addr(), &text_message("one"))
                .await
                .unwrap();
            let connection = sender.kept(remote).expect("kept");
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(sender.kept(remote).is_none(), "forgotten");
            assert!(connection.close_reason().is_some(), "and closed");
            task.abort();
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// A room-call control keeps its connection past the call's refresh, so
    /// the next refresh rides it instead of a fresh handshake; a chat message
    /// after it does not shorten that.
    #[test]
    fn a_room_call_control_keeps_its_connection_longer() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let mut sender = IrohTransport::builder().bind().await.unwrap();
            sender.idle = Duration::from_millis(200);
            sender.room_idle = Duration::from_millis(1_500);
            let task = accept_all(&receiver);
            let (addr, remote) = (receiver.endpoint().addr(), receiver.endpoint().id());
            let mut control = text_message("control");
            control.content = MessageContent::Text {
                text: format!("{}action=refresh\nroom=r\ncall_id=c", room_call::LIVE_PREFIX),
            };
            sender.send(&addr, &control).await.unwrap();
            sender.send(&addr, &text_message("chat")).await.unwrap();
            let connection = sender.kept(remote).expect("kept");
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(sender.kept(remote).is_some(), "still kept past the plain idle");
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            assert!(sender.kept(remote).is_none(), "forgotten after the room idle");
            assert!(connection.close_reason().is_some(), "and closed");
            task.abort();
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// A kept connection whose remote went away (here it restarted, same
    /// key) gives way to a fresh dial: the message still goes through.
    #[test]
    fn a_dead_kept_connection_falls_back_to_a_fresh_dial() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let key = [7u8; 32];
            let first = Arc::new(IrohTransport::builder().secret_key(key).bind().await.unwrap());
            let sender = IrohTransport::builder().bind().await.unwrap();
            let task = accept_all(&first);
            let remote = first.endpoint().id();
            sender
                .send(&first.endpoint().addr(), &text_message("one"))
                .await
                .unwrap();
            let kept = sender.kept(remote).expect("kept").stable_id();
            task.abort();
            first.endpoint().close().await;

            let second = Arc::new(IrohTransport::builder().secret_key(key).bind().await.unwrap());
            let task = accept_all(&second);
            let ack = tokio::time::timeout(
                Duration::from_secs(20),
                sender.send(&second.endpoint().addr(), &text_message("two")),
            )
            .await
            .expect("no stall")
            .unwrap();
            assert_eq!(ack.message_id, "two");
            assert_ne!(sender.kept(remote).expect("kept").stable_id(), kept);
            task.abort();
            sender.endpoint().close().await;
            second.endpoint().close().await;
        });
    }

    /// A remote that dials us anew (it may have restarted or moved) makes
    /// the connection we keep to it suspect: still used (a reply in a
    /// two-way chat must not dial fresh), but under a short bound, and an
    /// exchange that answers clears the mark.
    #[test]
    fn an_inbound_connection_from_the_remote_makes_the_kept_one_suspect() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let ours = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let theirs = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let our_task = accept_all(&ours);
            let their_task = accept_all(&theirs);
            let (their_addr, their_id) = (theirs.endpoint().addr(), theirs.endpoint().id());
            ours.send(&their_addr, &text_message("one")).await.unwrap();
            let kept = ours.kept(their_id).expect("kept").stable_id();
            theirs
                .send(&ours.endpoint().addr(), &text_message("two"))
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !ours.kept_entry(their_id).expect("kept").1 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the kept connection was not marked"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            ours.send(&their_addr, &text_message("three")).await.unwrap();
            let (connection, suspect) = ours.kept_entry(their_id).expect("kept");
            assert_eq!(connection.stable_id(), kept, "a live kept connection still serves");
            assert!(!suspect, "and its answer cleared the mark");
            our_task.abort();
            their_task.abort();
            ours.endpoint().close().await;
            theirs.endpoint().close().await;
        });
    }

    /// The fake transport keeps only its newest sends.
    #[test]
    fn the_fake_transport_keeps_its_newest_sends() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fake = FakeTransport::default();
        let target = EndpointAddr::new(SecretKey::from_bytes(&[3u8; 32]).public());
        runtime.block_on(async {
            for index in 0..FAKE_SENT_KEEP + 3 {
                fake.send(&target, &text_message(&index.to_string())).await.unwrap();
            }
        });
        let sent = fake.messages();
        assert_eq!(sent.len(), FAKE_SENT_KEEP);
        assert_eq!(sent[0].message_id, "3", "the oldest went");
        assert_eq!(fake.take_sent_to().len(), FAKE_SENT_KEEP);
    }

    /// A network change drops every kept connection: the next send dials
    /// fresh instead of trying a path that may be gone.
    #[test]
    fn a_network_change_forgets_kept_connections() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let sender = IrohTransport::builder().bind().await.unwrap();
            let task = accept_all(&receiver);
            let (addr, remote) = (receiver.endpoint().addr(), receiver.endpoint().id());
            sender.send(&addr, &text_message("one")).await.unwrap();
            let old = sender.kept(remote).expect("kept").stable_id();
            sender.network_change().await;
            assert!(sender.kept(remote).is_none(), "forgotten");
            sender.send(&addr, &text_message("two")).await.unwrap();
            assert_ne!(sender.kept(remote).expect("kept").stable_id(), old);
            task.abort();
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// Serve `receiver` with a handler that takes `hold` per message, and
    /// report the most messages it ever handled at once.
    fn accept_slowly(
        receiver: &Arc<IrohTransport>,
        hold: Duration,
    ) -> (
        tokio::task::JoinHandle<Result<(), TransportError>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let receiver = Arc::clone(receiver);
        let active = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let reported = Arc::clone(&most);
        let task = tokio::spawn(async move {
            receiver
                .serve(move |message| {
                    let (active, most) = (Arc::clone(&active), Arc::clone(&most));
                    async move {
                        most.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        tokio::time::sleep(hold).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(MessageAck {
                            message_id: message.message_id,
                            status: AckStatus::Accepted,
                            levels: None,
                        })
                    }
                })
                .await
        });
        (task, reported)
    }

    /// One connection is served a few streams at a time; a burst past that
    /// (an outbox flush) waits its turn and is still delivered.
    #[test]
    fn a_connection_is_served_a_few_message_streams_at_a_time() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.streams = 2;
            let receiver = Arc::new(receiver);
            let sender = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let (task, most) = accept_slowly(&receiver, Duration::from_millis(100));
            let addr = receiver.endpoint().addr();
            // The first message opens the connection the burst then shares.
            sender.send(&addr, &text_message("first")).await.unwrap();
            let burst: Vec<_> = (0..7)
                .map(|index| {
                    let (sender, addr) = (Arc::clone(&sender), addr.clone());
                    tokio::spawn(async move { sender.send(&addr, &text_message(&format!("burst-{index}"))).await })
                })
                .collect();
            for send in burst {
                send.await.unwrap().expect("every message of the burst is delivered");
            }
            assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 2);
            task.abort();
            sender.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// Frames in flight are bounded over all of an endpoint's connections
    /// (here strangers': no remote is known).
    #[test]
    fn message_frames_in_flight_are_bounded_across_connections() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.stranger_frames = Arc::new(Semaphore::new(2));
            let receiver = Arc::new(receiver);
            let (task, most) = accept_slowly(&receiver, Duration::from_millis(150));
            let addr = receiver.endpoint().addr();
            let mut senders = Vec::new();
            for index in 0..5 {
                let sender = IrohTransport::builder().bind().await.unwrap();
                let addr = addr.clone();
                senders.push(tokio::spawn(async move {
                    let result = sender.send(&addr, &text_message(&format!("from-{index}"))).await;
                    sender.endpoint().close().await;
                    result
                }));
            }
            for send in senders {
                send.await.unwrap().expect("every sender is served in turn");
            }
            assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 2);
            task.abort();
            receiver.endpoint().close().await;
        });
    }

    /// WARNING: Regression Zone. Strangers and known remotes shared one pool
    /// of frame slots, taken before a byte is read: one stranger's streams
    /// that sent a byte held them all, and every contact's message waited
    /// out its timeout behind them. Known remotes now read in their own
    /// lane. Check: this test.
    #[test]
    fn strangers_cannot_hold_up_a_known_remotes_messages() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.stranger_frames = Arc::new(Semaphore::new(1));
            let contact = IrohTransport::builder().bind().await.unwrap();
            receiver.known_remotes().set([contact.endpoint().id()], []);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();

            // A stranger holds the stranger lane with a stream that sends a
            // byte and nothing more.
            let stranger = IrohTransport::builder().bind().await.unwrap();
            let connection = stranger.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
            let (mut held, _recv) = connection.open_bi().await.unwrap();
            held.write_all(&[0]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(receiver.inbound.stranger_frames.available_permits(), 0);

            // Another stranger waits behind it; the contact does not.
            let other = IrohTransport::builder().bind().await.unwrap();
            let message = text_message("stranger");
            let waiting = tokio::time::timeout(Duration::from_millis(500), other.send(&addr, &message));
            assert!(waiting.await.is_err(), "the stranger lane is full");
            tokio::time::timeout(Duration::from_secs(3), contact.send(&addr, &text_message("contact")))
                .await
                .expect("a known remote is served at once")
                .expect("delivered");

            task.abort();
            for endpoint in [
                stranger.endpoint(),
                other.endpoint(),
                contact.endpoint(),
                receiver.endpoint(),
            ] {
                endpoint.close().await;
            }
        });
    }

    /// One contact's silent streams held every slot of the contacts' lane, and
    /// so did a group's members, whom any member can add with free keys.
    #[test]
    fn no_known_remote_holds_up_a_contacts_messages() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            // One more than one remote may hold.
            receiver.inbound.frames = Arc::new(Semaphore::new(INBOUND_REMOTE_FRAMES + 1));
            receiver.inbound.member_frames = Arc::new(Semaphore::new(1));
            let contact = IrohTransport::builder().bind().await.unwrap();
            let silent = IrohTransport::builder().bind().await.unwrap();
            let member = IrohTransport::builder().bind().await.unwrap();
            let contacts = [contact.endpoint().id(), silent.endpoint().id()];
            receiver.known_remotes().set(contacts, [member.endpoint().id()]);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();

            let mut held = Vec::new();
            for remote in [&silent, &silent, &member] {
                let connection = remote.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
                for _ in 0..INBOUND_STREAMS {
                    let (mut stream, recv) = connection.open_bi().await.unwrap();
                    stream.write_all(&[0]).await.unwrap();
                    held.push((stream, recv));
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(receiver.inbound.frames.available_permits(), 1);
            assert_eq!(receiver.inbound.member_frames.available_permits(), 0);
            tokio::time::timeout(Duration::from_secs(3), contact.send(&addr, &text_message("contact")))
                .await
                .expect("served at once")
                .expect("delivered");

            task.abort();
            for endpoint in [
                silent.endpoint(),
                member.endpoint(),
                contact.endpoint(),
                receiver.endpoint(),
            ] {
                endpoint.close().await;
            }
        });
    }

    /// A stream that never delivers its frame does not hold a task and a
    /// slot for ever: the connection is closed.
    #[test]
    fn a_stalled_message_stream_closes_the_connection() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.frame_timeout = Duration::from_millis(300);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let client = IrohTransport::builder().bind().await.unwrap();
            let connection = client
                .endpoint()
                .connect(receiver.endpoint().addr(), MESSAGE_ALPN)
                .await
                .unwrap();
            let (mut send, _recv) = connection.open_bi().await.unwrap();
            // Half a length prefix, and nothing more.
            send.write_all(&[0, 0]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), connection.closed())
                .await
                .expect("the receiver closes a connection whose stream stalls");
            task.abort();
            client.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// How much of 10 MB `connection`'s remote takes without reading any.
    async fn unread_bytes_taken(connection: &Connection) -> usize {
        let mut taken = 0;
        for _ in 0..10 {
            let mut stream = connection.open_uni().await.unwrap();
            let mut left = 1024 * 1024;
            while left > 0 {
                let write = stream.write(&[0; 64 * 1024][..left.min(64 * 1024)]);
                match tokio::time::timeout(Duration::from_millis(500), write).await {
                    Ok(written) => {
                        let written = written.unwrap();
                        taken += written;
                        left -= written;
                    }
                    Err(_) => return taken,
                }
            }
            // Dropping the stream would finish it, not take its bytes back.
        }
        taken
    }

    /// One stranger's connection held 125 MB on a phone, on any protocol that
    /// leaves a stream unread. Now it holds two messages, and a contact's
    /// eight; call media and what we dial ourselves hold what they did.
    #[test]
    fn a_strangers_connection_holds_little_memory() {
        const LIMITED: &[u8] = b"idfon-test/limited";
        const MEDIA: &[u8] = b"idfon-test/media";
        const ALL: usize = 10 * 1024 * 1024;
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let managers = [
                TransportManager::bind(None, None).await.unwrap(),
                #[cfg(feature = "relay-gate")]
                TransportManager::bind_gated(None, None).await.unwrap(),
            ];
            for manager in managers {
                let receiver = manager.current("default").unwrap();
                let (tx, mut held) = mpsc::channel(8);
                let _limited = receiver.add_limited_side_channel(LIMITED, tx.clone(), Reach::Counted);
                let _media = receiver.add_side_channel(MEDIA, tx);
                let task = accept_all(&receiver);
                let addr = receiver.endpoint().addr();

                let contact = IrohTransport::builder().bind().await.unwrap();
                contact.endpoint().set_alpns(vec![LIMITED.to_vec()]);
                manager.known_remotes("default").set([contact.endpoint().id()], []);
                // Without a relay a gated endpoint can dial nobody else.
                #[cfg(feature = "relay-gate")]
                if let Some(gate) = manager.direct_gate("default") {
                    gate.set_allowed([contact.endpoint().id()]);
                }
                let stranger = IrohTransport::builder().bind().await.unwrap();

                let connection = stranger.endpoint().connect(addr.clone(), LIMITED).await.unwrap();
                let taken = unread_bytes_taken(&connection).await;
                assert!(taken <= STRANGER_WINDOW as usize, "a stranger left {taken} bytes");
                let connection = stranger.endpoint().connect(addr.clone(), MEDIA).await.unwrap();
                assert_eq!(unread_bytes_taken(&connection).await, ALL, "call media");
                let connection = contact.endpoint().connect(addr, LIMITED).await.unwrap();
                assert_eq!(
                    unread_bytes_taken(&connection).await,
                    crate::strangers::CONTACT_WINDOW as usize,
                    "a contact"
                );

                let target = contact.endpoint().addr();
                let (dialed, accepted) = tokio::join!(receiver.endpoint().connect(target, LIMITED), async {
                    contact.endpoint().accept().await.unwrap().await.unwrap()
                });
                let _dialed = dialed.unwrap();
                assert_eq!(unread_bytes_taken(&accepted).await, ALL, "one we dialed");

                task.abort();
                held.close();
                for endpoint in [stranger.endpoint(), contact.endpoint(), receiver.endpoint()] {
                    endpoint.close().await;
                }
            }
        });
    }

    /// A contact's connection took 125 MB, and they could open any number. Now
    /// each protocol keeps their newest few, and what a group member or a
    /// request for a file leaves unread is as little as a stranger's.
    #[test]
    fn a_known_remotes_connections_are_bounded_too() {
        const LIMITED: &[u8] = b"idfon-test/limited";
        const FILES: &[u8] = b"idfon-test/files";
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.limit_strangers(Strangers::new());
            let (tx, mut held) = mpsc::channel(32);
            let _limited = receiver.add_limited_side_channel(LIMITED, tx.clone(), Reach::Counted);
            let _files = receiver.add_limited_side_channel(FILES, tx, Reach::Requests);
            let contact = IrohTransport::builder().bind().await.unwrap();
            let member = IrohTransport::builder().bind().await.unwrap();
            let (contact, member) = (contact.endpoint(), member.endpoint());
            receiver.known_remotes().set([contact.id()], [member.id()]);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();

            for (remote, alpn) in [(member, LIMITED), (contact, FILES)] {
                let connection = remote.connect(addr.clone(), alpn).await.unwrap();
                let taken = unread_bytes_taken(&connection).await;
                assert!(taken <= STRANGER_WINDOW as usize, "{taken} bytes");
            }
            // Handshakes are finished side by side: one after the other here.
            let mut connections = Vec::new();
            for _ in 0..9 {
                connections.push(contact.connect(addr.clone(), LIMITED).await.unwrap());
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::timeout(Duration::from_secs(5), connections[0].closed())
                .await
                .expect("the oldest closes");
            assert!(connections[1..].iter().all(|other| other.close_reason().is_none()));

            task.abort();
            held.close();
            for endpoint in [contact, member, receiver.endpoint()] {
                endpoint.close().await;
            }
        });
    }

    /// Strangers could keep any number of connections open. The oldest makes
    /// room for the newest, who may be someone with a new card; a contact's
    /// stays, and so does a stranger's on another protocol (a download).
    #[test]
    fn the_oldest_strangers_connection_makes_room() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.limit_strangers(Strangers::at_most(2));
            let contact = IrohTransport::builder().bind().await.unwrap();
            receiver.known_remotes().set([contact.endpoint().id()], []);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();

            const FILES: &[u8] = b"idfon-test/files";
            let (tx, _downloads) = mpsc::channel(8);
            let _files = receiver.add_limited_side_channel(FILES, tx, Reach::Counted);
            let kept = contact.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
            let stranger = IrohTransport::builder().bind().await.unwrap();
            let download = stranger.endpoint().connect(addr.clone(), FILES).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let oldest = stranger.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
            // Handshakes are finished side by side: let this one come first.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let younger = stranger.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
            let newcomer = IrohTransport::builder().bind().await.unwrap();
            newcomer.send(&addr, &text_message("hi")).await.expect("delivered");
            tokio::time::timeout(Duration::from_secs(5), oldest.closed())
                .await
                .expect("the oldest closes");
            for connection in [&younger, &kept, &download] {
                assert!(connection.close_reason().is_none());
            }

            task.abort();
            for endpoint in [
                contact.endpoint(),
                stranger.endpoint(),
                newcomer.endpoint(),
                receiver.endpoint(),
            ] {
                endpoint.close().await;
            }
        });
    }

    /// Two silent strangers held every place for strangers' messages, and a
    /// newcomer's first message waited ten seconds. Now it takes the place of
    /// the one that has been silent longest, and of nobody else.
    #[test]
    fn a_newcomers_message_takes_a_silent_strangers_place() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.stranger_frames = Arc::new(Semaphore::new(2));
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();
            let stranger = IrohTransport::builder().bind().await.unwrap();
            let mut silent = Vec::new();
            for _ in 0..2 {
                let connection = stranger.endpoint().connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
                let (mut send, recv) = connection.open_bi().await.unwrap();
                send.write_all(&[0]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                silent.push((connection, send, recv));
            }
            // Both have had their second.
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert_eq!(receiver.inbound.stranger_frames.available_permits(), 0);

            let newcomer = IrohTransport::builder().bind().await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), newcomer.send(&addr, &text_message("hi")))
                .await
                .expect("a newcomer does not wait for the silent")
                .expect("delivered");
            tokio::time::timeout(Duration::from_secs(3), silent[0].0.closed())
                .await
                .expect("the oldest gave way");
            assert!(silent[1].0.close_reason().is_none(), "one place was enough");

            task.abort();
            for endpoint in [stranger.endpoint(), newcomer.endpoint(), receiver.endpoint()] {
                endpoint.close().await;
            }
        });
    }

    /// A message connection has no unidirectional streams: one that opens
    /// them, and so leaves megabytes nobody reads, is closed.
    #[test]
    fn a_unidirectional_stream_closes_a_message_connection() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let task = accept_all(&receiver);
            let client = IrohTransport::builder().bind().await.unwrap();
            let addr = receiver.endpoint().addr();
            let connection = client.endpoint().connect(addr, MESSAGE_ALPN).await.unwrap();
            let mut stream = connection.open_uni().await.unwrap();
            stream.write_all(&[0; 1024]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), connection.closed())
                .await
                .expect("closed");
            task.abort();
            client.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    /// A sender that gives no credit for its answer (a stream receive window
    /// of 0) took a frame slot for as long as it stayed connected: 16 such
    /// streams from strangers, or 64 from one contact, stopped every message
    /// of their lane. The slot is free once the message is handled, and the
    /// connection is closed when the answer isn't taken.
    #[test]
    fn a_sender_that_takes_no_answer_holds_no_frame_slot() {
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut receiver = IrohTransport::builder().bind().await.unwrap();
            receiver.inbound.stranger_frames = Arc::new(Semaphore::new(1));
            receiver.inbound.frame_timeout = Duration::from_secs(2);
            let receiver = Arc::new(receiver);
            let task = accept_all(&receiver);
            let addr = receiver.endpoint().addr();
            let deaf = crate::relay::endpoint_builder()
                .unwrap()
                .transport_config(
                    iroh::endpoint::QuicTransportConfig::builder()
                        .stream_receive_window(0u8.into())
                        .build(),
                )
                .bind()
                .await
                .unwrap();
            let connection = deaf.connect(addr.clone(), MESSAGE_ALPN).await.unwrap();
            let (mut send, _recv) = connection.open_bi().await.unwrap();
            send.write_all(&encode_frame(&text_message("deaf")).unwrap())
                .await
                .unwrap();
            send.finish().unwrap();
            // Handled, its answer still waiting for credit.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(connection.close_reason().is_none());
            assert_eq!(receiver.inbound.stranger_frames.available_permits(), 1);

            tokio::time::timeout(Duration::from_secs(5), connection.closed())
                .await
                .expect("closed: the answer is not taken");
            task.abort();
            deaf.close().await;
            receiver.endpoint().close().await;
        });
    }

    /// Dropping an older registration of a side channel leaves the newer one
    /// in place, and dropping the newer gives the ALPN back to the older.
    #[test]
    fn a_side_channel_guard_removes_only_its_own_registration() {
        const SIDE: &[u8] = b"idfon/test-side/1";
        no_relay();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let receiver = Arc::new(IrohTransport::builder().bind().await.unwrap());
            let task = accept_all(&receiver);
            let client = IrohTransport::builder().bind().await.unwrap();
            let addr = receiver.endpoint().addr();
            let (first_tx, mut first) = mpsc::channel(4);
            let (second_tx, mut second) = mpsc::channel(4);
            let (third_tx, mut third) = mpsc::channel(4);
            let first_guard = receiver.add_side_channel(SIDE, first_tx);
            let _second_guard = receiver.add_side_channel(SIDE, second_tx);
            drop(first_guard);
            let _connection = client.endpoint().connect(addr.clone(), SIDE).await.unwrap();
            let arrived = tokio::time::timeout(Duration::from_secs(3), second.recv()).await;
            assert!(matches!(arrived, Ok(Some(_))), "the newer one still takes them");
            assert!(first.try_recv().is_err());

            let third_guard = receiver.add_side_channel(SIDE, third_tx);
            drop(third_guard);
            let _connection = client.endpoint().connect(addr, SIDE).await.unwrap();
            let arrived = tokio::time::timeout(Duration::from_secs(3), second.recv()).await;
            assert!(matches!(arrived, Ok(Some(_))), "and again once the newest is gone");
            assert!(third.try_recv().is_err());
            task.abort();
            client.endpoint().close().await;
            receiver.endpoint().close().await;
        });
    }

    #[test]
    fn fake_transport_records_authenticated_messages() {
        let transport = FakeTransport::default();
        let message = MessageEnvelope {
            device_set: None,
            group_digest: None,
            levels: None,
            message_id: "msg-1".into(),
            sender: PeerAuth {
                peer_id: "peer".into(),
                endpoint_id: "endpoint".into(),
                signature: "sig".into(),
            },
            content: MessageContent::Text { text: "hello".into() },
            idempotency_key: "key-1".into(),
            capability_ticket: None,
            conversation: None,
            trace: None,
            telemetry: None,
            context: None,
            introduction: None,
            swap: None,
        };
        let target = EndpointAddr::from_parts(
            "0000000000000000000000000000000000000000000000000000000000000000"
                .parse()
                .unwrap(),
            vec![],
        );
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(transport.send(&target, &message))
            .unwrap();
        assert_eq!(transport.messages(), vec![message]);
    }
}
