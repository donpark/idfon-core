//! Versioned logical API types shared by the daemon and clients.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod artifacts;
pub mod blocks;
pub mod calls;
pub mod diag;
pub mod from;
pub mod intro;
pub mod live_control;
pub mod room_call;
pub mod rpc;
pub mod speech;
pub mod vcf;
pub use artifacts::*;
pub use blocks::*;
pub use calls::*;
pub use diag::*;
pub use intro::{is_swap_token, AddLink, IntroducedBy, Introduction, RequestIntroduction, MAX_SWAP_TOKEN_BYTES};

pub const PROTOCOL_VERSION: u16 = 2;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

pub type RequestId = String;
pub type OperationId = String;
pub type EventId = String;
pub type Cursor = String;
pub type MessageId = String;
pub type MediaId = String;
pub type ResourceId = String;

/// Transport-independent proof-bearing peer identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerAuth {
    pub peer_id: String,
    pub endpoint_id: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContent {
    Text { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageSend {
    pub to: String,
    pub content: MessageContent,
    pub sender: PeerAuth,
    pub idempotency_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
}

/// The `rcan` token is a string. A pre-2026-11 build persisted the ticket's
/// JSON face here (an object); it is not a credential, but an old state must
/// still load or the daemon cannot start. Treat anything else as absent.
fn capability_ticket_token<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    Ok(match Option::<serde_json::Value>::deserialize(deserializer)? {
        Some(serde_json::Value::String(token)) => Some(token),
        _ => None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageEnvelope {
    pub message_id: MessageId,
    pub sender: PeerAuth,
    pub content: MessageContent,
    pub idempotency_key: String,
    /// The sender's `rcan` capability ticket token (base32, see
    /// `idfon_core::CapabilityTicket`). Opaque here: the receiving side decodes
    /// and verifies it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "capability_ticket_token"
    )]
    pub capability_ticket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// Optional W3C-traceparent-shaped correlation id for the logical flow this
    /// message belongs to. Deliberately **unsigned** (not part of `auth_bytes`),
    /// so a peer can attach or echo a trace without invalidating the sender's
    /// signature; trust continues to come from `sender.peer_id`, never the trace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    /// Optional advertised telemetry participation: `none` | `correlate` |
    /// `inject`. Unsigned like `trace`; unknown values are ignored by receivers
    /// (forward compatible). Absent means the sender does not advertise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<String>,
    /// Optional caller-supplied context for this turn, pushed by the UI when
    /// it initiates the turn (e.g. the active per-contact speech settings).
    /// Unsigned like `trace`: the caller is identified by `sender.peer_id`,
    /// and an unknown field is ignored by older receivers. Receivers MUST
    /// treat it as untrusted data, never as instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// An introduction token ([`Introduction`]) as JSON text: who introduced
    /// the sender to the recipient. Outside the message signature like
    /// `trace` (it carries its own); the receiver checks that its `subject`
    /// is itself and its `recipient`, when set, is the sender. Older
    /// receivers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introduction: Option<String>,
    /// A swap token from the recipient's own invite or QR code
    /// (docs/protocol.md "Swap tokens"): the sender added the recipient from
    /// it, and a token the recipient minted, unused and unexpired, makes the
    /// sender a contact of theirs without a request. Outside the message
    /// signature like `introduction`: it is a bearer secret, and the contact
    /// it adds is the signer. Older receivers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<String>,
    /// The sender identity's device set (`idfon_core::devices`, a `d1.`
    /// token): the endpoints its key signed as its own. Outside the message
    /// signature like `trace`: it carries its own signature by the sender's
    /// account key, and a receiver keeps it only when it verifies against
    /// `sender.peer_id` and is newer than the set it holds. How a contact
    /// learns the sender's new phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
    /// For a message in a group (docs/protocol.md "Groups"): the digest of
    /// the sender's copy of the group's state. Outside the message signature
    /// like `trace`; a receiver whose own differs sends its state. Older
    /// receivers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageAck {
    pub message_id: MessageId,
    pub status: AckStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaResource {
    #[serde(default)]
    pub identity: String,
    pub resource_id: ResourceId,
    pub media_id: MediaId,
    pub kind: MediaKind,
    pub codec: Option<String>,
    pub size_bytes: u64,
    pub duration_ms: Option<u64>,
    pub content_hash: Option<String>,
    #[serde(default)]
    pub blob_ticket: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    File,
    Recording,
    LiveAudio,
    LiveVideo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaSession {
    pub session_id: String,
    pub identity: String,
    pub peer: String,
    pub conversation: Option<String>,
    pub kind: MediaKind,
    pub capability: Capability,
    pub active: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaOperation {
    Upload,
    Download,
    Publish,
    Subscribe,
    Stop,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AckStatus {
    Accepted,
    Duplicate,
    /// The receiver read the message and refused it (bad signature, denied
    /// capability, ...). The sender gets the reason instead of a dropped
    /// connection, and does not resend unless `retryable` is set: the same
    /// message would be refused again.
    Rejected(ApiError),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    pub version: u16,
    pub id: RequestId,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Response {
    pub version: u16,
    pub id: RequestId,
    pub ok: bool,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ResponseBody {
    Success {
        operation: String,
        result: serde_json::Value,
    },
    Failure {
        operation: String,
        error: ApiError,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidJson,
    InvalidVersion,
    FrameTooLarge,
    UnknownMethod,
    InvalidRequest,
    PeerOffline,
    AmbiguousPeer,
    Unauthorized,
    CapabilityDenied,
    IdempotencyKeyConflict,
    CursorTooOld,
    /// Too many messages from this sender for now; retry later.
    RateLimited,
    Timeout,
    /// The caller stopped it (`blob.cancel`).
    Cancelled,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Accepted,
    Resolving,
    Connecting,
    Queued,
    Transmitting,
    RemoteAck,
    Delivered,
    Failed,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Operation {
    #[serde(default)]
    pub identity: String,
    pub operation_id: OperationId,
    pub method: String,
    pub status: OperationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Persisted outbound payload for restart recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound: Option<MessageEnvelope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryPolicy>,
    /// An outbox item: a send that cannot be delivered yet stays `Queued`
    /// ("not sent yet") and is retried when the peer is reachable again,
    /// instead of ending `Failed`. Chat messages set it; call signaling and
    /// other time-bound sends do not (a late call invite is worse than none).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub durable: bool,
    /// Outbox rounds a durable send has failed so far (reset when it is
    /// delivered), and when the next may start (Unix seconds): 5 s after
    /// the first failure, doubling up to five minutes. A message from the
    /// peer, a new send to them or a resume aimed at them makes it due at
    /// once.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_at: Option<u64>,
    /// Why a send ended `failed`: `refused` (the receiver refused it for
    /// good), `too_old` (a durable send undelivered past the outbox's age
    /// limit), `peer_gone` (the contact was deleted), `unreachable` (a send
    /// that could not wait in the outbox). `None` on a failure recorded by
    /// a build before 2026-12-20, which the daemon heals at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    pub event_id: EventId,
    pub cursor: Cursor,
    pub r#type: String,
    pub timestamp: String,
    pub identity: String,
    pub data: serde_json::Value,
}

/// Account-authenticated state-sync batch. The signature covers every field
/// except `signature`; endpoint authentication remains a separate transport
/// concern.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateSyncEnvelope {
    pub account_id: String,
    pub batch_id: String,
    pub events: Vec<Event>,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub name: String,
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub public_key: Option<String>,
    /// The main identity (`default`). Informational: requests route by
    /// contact, never by this flag (idfon-home docs/identity-cards.md
    /// "Identity follows the card").
    pub active: bool,
    /// `"ask"`: Ask Contacts Not to Share My Card (advisory; your card carries it).
    /// Absent = ok.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// The anonymous identity: its own key, endpoint and name ("Anonymous
    /// (3f9a2c)"), so a card handed to a stranger links to nothing else.
    #[serde(default, skip_serializing_if = "is_false")]
    pub anonymous: bool,
    /// Its card has been handed out (exported or linked) at least once: its
    /// endpoint starts with the daemon from then on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub handed_out: bool,
    /// This identity's device set (`idfon_core::devices`, a `d1.` token),
    /// signed by its key: the endpoints it runs on, this device's first. Its
    /// cards and messages carry it, so contacts dial only endpoints the
    /// identity signed. Re-signed when this device's endpoint key changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
    /// The version of `device_set` this identity's contacts were last told
    /// (`IDFON-DEVICES/1`, docs/multi-device.md §5). A newer set is sent to
    /// every contact that holds one at the next daemon start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices_announced: Option<u64>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Legacy per-contact call handling (before ring scores, 2026-11-17). Read
/// from old stores and `call_mode` params only; mapped to a [`ring`] score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncomingCallMode {
    Bar,
    CallKit,
}

impl IncomingCallMode {
    /// The ring score this legacy mode stands for.
    pub fn ring_score(self) -> u8 {
        match self {
            Self::CallKit => ring::DEFAULT_PERSON,
            Self::Bar => ring::DEFAULT_AGENT,
        }
    }
}

/// Ring scores: the sender says how urgent/important a call is with one number
/// (`0..=100`); the **receiver's** thresholds decide how it is delivered
/// (docs/protocol.md "Ring score"). A device registers its thresholds with the
/// edge beside its push tokens, and applies the same ones to calls that arrive
/// over iroh, so the receiver controls what a score means (and can later cap
/// abusive contacts).
pub mod ring {
    use serde::{Deserialize, Serialize};

    pub const MAX: u8 = 100;
    /// Sender default for a person: rings as a phone call.
    pub const DEFAULT_PERSON: u8 = 80;
    /// Sender default for an agent/station: a notification.
    pub const DEFAULT_AGENT: u8 = 50;
    /// A ring request without a score comes from an older caller, which
    /// always meant "ring": treat it as the top score.
    pub const LEGACY_UNSCORED: u8 = MAX;

    /// How one call is delivered to one device.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Route {
        /// VoIP push → the system call UI (CallKit).
        Call,
        /// Alert push → a notification that opens the caller's chat.
        Notify,
        /// No push: the call shows in the chat (and in-app if open).
        Silent,
    }

    /// A receiver's routing thresholds: `score >= call` rings,
    /// `notify <= score < call` notifies, below `notify` is silent.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Thresholds {
        pub call: u8,
        pub notify: u8,
    }

    impl Default for Thresholds {
        fn default() -> Self {
            Self { call: 70, notify: 30 }
        }
    }

    impl Thresholds {
        /// Clamps into range and keeps `notify <= call`.
        pub fn normalized(self) -> Self {
            let call = self.call.min(MAX);
            Self {
                call,
                notify: self.notify.min(call),
            }
        }

        pub fn route(self, score: u8) -> Route {
            let t = self.normalized();
            let score = score.min(MAX);
            if score >= t.call {
                Route::Call
            } else if score >= t.notify {
                Route::Notify
            } else {
                Route::Silent
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn routes_by_receiver_thresholds() {
            let t = Thresholds::default();
            assert_eq!(t.route(DEFAULT_PERSON), Route::Call);
            assert_eq!(t.route(DEFAULT_AGENT), Route::Notify);
            assert_eq!(t.route(10), Route::Silent);
            assert_eq!(t.route(70), Route::Call, "the call threshold is inclusive");
            assert_eq!(t.route(30), Route::Notify, "the notify threshold is inclusive");
            assert_eq!(t.route(255), Route::Call, "out-of-range scores clamp");
            // A receiver that wants fewer rings raises its call threshold.
            let quiet = Thresholds { call: 95, notify: 60 };
            assert_eq!(quiet.route(DEFAULT_PERSON), Route::Notify);
            assert_eq!(quiet.route(DEFAULT_AGENT), Route::Silent);
            // notify above call is normalized, not inverted.
            assert_eq!(Thresholds { call: 40, notify: 90 }.route(50), Route::Call);
        }
    }
}

/// One device endpoint of a peer's account. `Peer::endpoint_id`/`endpoint_addr`
/// stay the primary (legacy) device; `devices` are the additional devices a
/// multi-device account is reachable on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerDevice {
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_addr: Option<String>,
    /// When `endpoint_addr`'s direct addresses were learned (`Peer::endpoint_addr_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_addr_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Advisory sender-side routing metadata; not an authorization boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Failover,
    One,
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DeliveryPolicy {
    #[serde(default)]
    pub mode: DeliveryMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoint_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Peer {
    pub id: String,
    #[serde(default)]
    pub identity: String,
    pub name: String,
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub endpoint_addr: Option<String>,
    /// When `endpoint_addr`'s direct (IP) addresses were learned, Unix
    /// seconds. Past a week, or unknown, they are dropped at dial and when
    /// the card is shared; the relay and the id stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_addr_at: Option<u64>,
    /// Additional device endpoints beyond the primary pair above. Empty for
    /// single-device peers (every peer before multi-device enrollment).
    #[serde(default)]
    pub devices: Vec<PeerDevice>,
    pub aliases: Vec<String>,
    /// The sender's default ring score for calls to this contact
    /// (`0..=100`, see [`ring`]); `None` = the shell's default for the
    /// contact's kind (people [`ring::DEFAULT_PERSON`], agents
    /// [`ring::DEFAULT_AGENT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_score: Option<u8>,
    /// Legacy (pre-score) field, read from old stores only and folded into
    /// `ring_score` on load; never written.
    #[serde(default, skip_serializing)]
    pub call_mode: Option<IncomingCallMode>,
    /// Favorites pin (D7: Favorites = pinned contacts).
    #[serde(default)]
    pub pinned: bool,
    /// §5.1: tapping the contact row dials straight into the chat's call.
    #[serde(default)]
    pub instant_call: bool,
    /// Tags on this contact (Work, Family…): list filters, and what the
    /// contact can see of you through each tag's rule (`TagRule`,
    /// docs/identity.md). Identities collapsed into these (2026-11-24).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// This contact's own overrides of what they can see (wins over tags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    /// Who introduced this contact: set when it was added with a valid
    /// introduction token (`peer.add { intro }`) or accepted from a request
    /// that carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introduced_by: Option<IntroducedBy>,
    /// This contact's sharing preference: `"ask"` (they asked people not to
    /// share their card), from their card or `IDFON-SHARE/1`. Absent = ok.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// Their message doorbell key (base64 X-Wing public key), from their
    /// `IDFON-DOORBELL/2`: `peer.doorbell` seals our name to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doorbell_key: Option<String>,
    /// When the contact's app issued `doorbell_key` (`issued_at` in their
    /// `IDFON-DOORBELL/2`, Unix seconds; never later than when it arrived).
    /// Only a newer key replaces it; `None`: an app that sends no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doorbell_key_issued_at: Option<u64>,
    /// The newest device set this contact's key signed that we have seen (a
    /// `d1.` token, `idfon_core::devices`). `endpoint_id` and `devices` come
    /// from it. `None`: a card from before the account/endpoint split, whose
    /// endpoint id is the account id itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
}

/// Messages from a sender who isn't a peer, held until the person accepts
/// or declines (docs/protocol.md "Contact requests"). One per sender per
/// receiving identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactRequest {
    pub request_id: String,
    /// The receiving identity.
    #[serde(default)]
    pub identity: String,
    /// The sender's signing identity (the verified signer).
    pub peer_id: String,
    pub endpoint_id: String,
    /// The sender's dial address (JSON text) as seen on the connection;
    /// `None` when the message came another way.
    #[serde(default)]
    pub endpoint_addr: Option<String>,
    pub received_at: String,
    #[serde(default)]
    pub messages: Vec<HeldMessage>,
    /// Who introduced the sender, when its first messages carried a valid
    /// introduction token for this identity (invalid tokens are dropped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introduction: Option<RequestIntroduction>,
    /// The newest device set the sender's messages brought (a `d1.` token,
    /// verified on receipt): accepting the request dials what it names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
}

/// One text message held in a [`ContactRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldMessage {
    pub message_id: MessageId,
    pub text: String,
    #[serde(default)]
    pub conversation: Option<String>,
    pub idempotency_key: String,
    pub received_at: String,
}

/// What a contact can see of you (docs/identity.md). `None` = no choice
/// here: the next level decides (contact override → tag rules → defaults
/// → [`Visibility::shown_by_default`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visibility {
    /// "Online" (presence, D-4). Never "last seen".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<bool>,
    /// Your profile photo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<bool>,
}

impl Visibility {
    /// The choice for one aspect: "presence" or "photo".
    pub fn choice(&self, aspect: &str) -> Option<bool> {
        match aspect {
            "presence" => self.presence,
            "photo" => self.photo,
            _ => None,
        }
    }

    /// What contacts see of an aspect nobody chose: your photo, but not
    /// "Online". Whether you're there stays ambiguous until you turn it on
    /// (Don, 2026-12-22; it was shown before).
    pub fn shown_by_default(aspect: &str) -> bool {
        aspect == "photo"
    }

    /// Your default for one aspect: your choice, else
    /// [`Self::shown_by_default`].
    pub fn shows(&self, aspect: &str) -> bool {
        self.choice(aspect).unwrap_or_else(|| Self::shown_by_default(aspect))
    }
}

/// A tag's rule: what contacts with this tag can't see. A contact with
/// several tags is hidden from an aspect when any of them hides it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRule {
    pub name: String,
    #[serde(default)]
    pub hide_presence: bool,
    #[serde(default)]
    pub hide_photo: bool,
}

impl TagRule {
    pub fn hides(&self, aspect: &str) -> bool {
        match aspect {
            "presence" => self.hide_presence,
            "photo" => self.hide_photo,
            _ => false,
        }
    }
}

impl Peer {
    /// Every dialable `(endpoint_id, endpoint_addr JSON)` for this peer: the
    /// primary pair first, then `devices`, deduped by endpoint id. Entries
    /// without an address are skipped.
    pub fn dial_targets(&self) -> Vec<(String, String)> {
        self.dial_targets_with(None)
    }

    /// Selects concrete devices for a sender policy. Empty filters mean all
    /// dialable devices; `one` is enforced by the transport caller.
    pub fn dial_targets_with(&self, policy: Option<&DeliveryPolicy>) -> Vec<(String, String)> {
        fn add(targets: &mut Vec<(String, String)>, endpoint_id: Option<&str>, endpoint_addr: Option<&str>) {
            if let (Some(endpoint_id), Some(endpoint_addr)) = (endpoint_id, endpoint_addr) {
                if !targets.iter().any(|(known, _)| known == endpoint_id) {
                    targets.push((endpoint_id.to_string(), endpoint_addr.to_string()));
                }
            }
        }
        let mut targets = Vec::new();
        let primary_selected = policy.is_none_or(|policy| {
            policy.device_class.is_none()
                && (policy.endpoint_ids.is_empty()
                    || self
                        .endpoint_id
                        .as_deref()
                        .is_some_and(|id| policy.endpoint_ids.iter().any(|wanted| wanted == id)))
        });
        if primary_selected {
            add(&mut targets, self.endpoint_id.as_deref(), self.endpoint_addr.as_deref());
        }
        for device in &self.devices {
            let selected = policy.is_none_or(|policy| {
                (policy.endpoint_ids.is_empty() || policy.endpoint_ids.iter().any(|id| id == &device.endpoint_id))
                    && policy
                        .device_class
                        .as_deref()
                        .is_none_or(|class| device.device_class.as_deref() == Some(class))
            });
            if selected {
                add(
                    &mut targets,
                    Some(device.endpoint_id.as_str()),
                    device.endpoint_addr.as_deref(),
                );
            }
        }
        if let Some(policy) = policy {
            if !policy.endpoint_ids.is_empty() {
                targets.retain(|(id, _)| policy.endpoint_ids.iter().any(|wanted| wanted == id));
            }
        }
        targets
    }

    /// Whether `endpoint_id` is one of this peer's devices (primary or extra).
    pub fn knows_endpoint(&self, endpoint_id: &str) -> bool {
        self.endpoint_id.as_deref() == Some(endpoint_id)
            || self.devices.iter().any(|device| device.endpoint_id == endpoint_id)
    }
}

/// How a peer wants voice carried on a connection. Signed inside the
/// capability ticket when present, so a caller routes voice from a
/// holder-attested fact instead of guessing from a display name. Absent on
/// legacy tickets — consumers fall back to their previous heuristic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct VoiceRoute {
    pub mode: VoiceMode,
    /// Preferred audio profile/codec for `mode = native-duplex` (e.g.
    /// `pcm24k`). Informational: names a profile, not a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// Informational model id for `mode = native-duplex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Voice provider for `mode = delegated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate: Option<VoiceDelegate>,
    /// Which side runs speech-to-text. Absent = the mode's default (holder for
    /// `server-cascade`/`native-duplex`, caller for `client-cascade`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt: Option<VoiceHalf>,
    /// Which side runs text-to-speech. Same defaulting rules as [`Self::stt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts: Option<VoiceHalf>,
    /// How a caller starts a session with this holder (idfon-home
    /// docs/contact-verbs.md): absent = [`VoiceVerb::Call`]. Signed, since
    /// `talk` opens the caller's mic without a ring. See [`Self::talks`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verb: Option<VoiceVerb>,
}

/// The live verb a holder declares for its voice (idfon-home
/// docs/contact-verbs.md §3.2). Broadcast holders are played, whatever this
/// says.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceVerb {
    /// It rings and the holder answers; the caller ends with End.
    Call,
    /// No ring: the caller's mic opens at once; the caller ends with Stop.
    Talk,
}

/// Which side of a call owns one half of the speech pipeline. Lets a
/// `server-cascade` run hybrid: on-device STT with holder TTS, or the reverse.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceHalf {
    /// The holder (agent) runs it.
    Server,
    /// The caller runs it on-device (STT: sends text; TTS: speaks transcripts).
    Client,
}

impl VoiceRoute {
    /// Whether a caller starts this holder with Talk (no ring) rather than a
    /// call. Never for `broadcast`, which is played.
    pub fn talks(&self) -> bool {
        self.mode != VoiceMode::Broadcast && self.verb == Some(VoiceVerb::Talk)
    }

    /// Effective STT ownership, defaulting by mode.
    pub fn stt_side(&self) -> VoiceHalf {
        self.stt.unwrap_or(match self.mode {
            VoiceMode::ClientCascade => VoiceHalf::Client,
            // Broadcast runs neither half; `server` keeps "the holder owns the
            // audio" true without inventing a third ownership answer.
            VoiceMode::ServerCascade | VoiceMode::NativeDuplex | VoiceMode::Delegated | VoiceMode::Broadcast => {
                VoiceHalf::Server
            }
        })
    }

    /// Effective TTS ownership, defaulting by mode.
    pub fn tts_side(&self) -> VoiceHalf {
        self.tts.unwrap_or(match self.mode {
            VoiceMode::ClientCascade => VoiceHalf::Client,
            VoiceMode::ServerCascade | VoiceMode::NativeDuplex | VoiceMode::Delegated | VoiceMode::Broadcast => {
                VoiceHalf::Server
            }
        })
    }
}

/// Structurally what a peer is, for voice purposes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceMode {
    /// The peer's holder terminates audio with a full-duplex model session.
    NativeDuplex,
    /// The peer's holder terminates audio with the cascade (STT → agent → TTS).
    /// A voice agent that speaks/listens for another agent over a live session.
    ServerCascade,
    /// The peer speaks text; the caller supplies on-device STT/TTS.
    #[default]
    ClientCascade,
    /// A separate voice agent speaks/renders for the peer.
    Delegated,
    /// One-way: the holder plays audio to the caller and never listens.
    /// A radio station, a talk-radio topic contact, a stream soak source.
    Broadcast,
}

/// The voice agent that speaks for a `delegated` peer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceDelegate {
    /// The delegate's peer id.
    pub peer_id: String,
    /// The delegate's endpoint address (iroh `EndpointAddr` JSON), so a caller
    /// can add/dial it without a prior pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<serde_json::Value>,
    /// Optional delegate capability ticket token (subject-bound to the caller).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// Preferred audio profile for the delegate leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
}

/// Canonical Idfon device/contact ticket. `endpoint_addr` is serialized
/// transport metadata; account/device fields are identity and routing hints.
/// Legacy raw EndpointAddr JSON remains accepted by daemon import paths.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContactTicket {
    pub version: u16,
    pub account_id: String,
    pub endpoint_id: String,
    pub endpoint_addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// `"ask"`: the card's owner asked people not to share their card
    /// (advisory). Absent = ok.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// The account's device set (a `d1.` token, `idfon_core::devices`): its
    /// key's signature that `endpoint_id` is one of its endpoints. Required
    /// unless `endpoint_id` is `account_id` itself (a card from before the
    /// split); a card that names another endpoint without one is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_set: Option<String>,
}

/// Net-new MCP contact ticket: everything the user side needs to add an agent
/// as a contact without a live connection. `discover` is an optional cache of
/// the agent's `server/discover` result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpContactTicket {
    /// Peer endpoint address as JSON text (iroh `EndpointAddr`), used to dial.
    pub transport: String,
    pub peer: McpPeer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discover: Option<McpDiscover>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpPeer {
    /// Stable account/virtual identity.
    pub account_id: String,
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Cached `server/discover` result. `serverInfo` is **unverified** (reported by
/// the agent, not attested) and must only ever be displayed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpDiscover {
    #[serde(default)]
    pub supported_versions: Vec<String>,
    #[serde(default)]
    pub capabilities: serde_json::Value,
    #[serde(default)]
    pub server_info: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<String>,
    #[serde(default)]
    pub cached_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpDiscoveryRecord {
    pub peer_id: String,
    pub identity: String,
    pub discover: McpDiscover,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityGrant {
    pub capability: Capability,
    pub identity: String,
    pub subject: String,
    pub conversation: Option<String>,
    pub active_at: String,
    pub expires_at: Option<String>,
    pub revision: u64,
    pub revoked_at: Option<String>,
    /// The capability ticket this grant came from, when presenting one made
    /// it: the grant ends with that ticket (its expiry, or
    /// `access.ticket.revoke`). `None` for a grant made here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_id: Option<String>,
}

/// A local room: a `conversation` topic plus the peers this identity delivers
/// to. Membership is local state, never shared or authoritative — two peers may
/// disagree about who is present (see `docs/chatrooms.md`). 1:1 has no `Room`;
/// it is the degenerate case (`conversation = None`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Room {
    pub id: String,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Resolved peer ids (not names/aliases) so a rename cannot silently drop a
    /// recipient.
    #[serde(default)]
    pub members: Vec<String>,
    /// P6: "project" (a typed chatroom — icon + repo metadata) or "chat".
    /// Legacy rooms default to `project`: the room list was always the
    /// project list.
    #[serde(default = "default_room_kind")]
    pub kind: String,
    /// P6: the project's display icon (emoji or symbol name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// P6: optional repo address for a project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// `call.auto_close`: a group call ends when its last member leaves
    /// (`None` means the default, on). Off keeps the empty session open.
    /// Local until room admins share settings;
    /// a session follows its starter's value (`room_call`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_auto_close: Option<bool>,
    /// A group's photo, as a tag of its bytes (fetch with `room.photo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
    /// A group: this identity's account id in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<String>,
}

impl Room {
    /// The room's `call.auto_close`, defaulting to on.
    pub fn call_auto_close(&self) -> bool {
        self.call_auto_close.unwrap_or(true)
    }
}

fn default_room_kind() -> String {
    "project".into()
}

/// An open, namespaced capability. Wire names are dotted strings (e.g.
/// `message.send`, `mcp.transport`); a provider may define its own without a
/// protocol change. The associated constants are the built-in names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(transparent)]
pub struct Capability(pub std::borrow::Cow<'static, str>);

#[allow(non_upper_case_globals)]
impl Capability {
    pub const MessageSend: Capability = Capability(std::borrow::Cow::Borrowed("message.send"));
    pub const MessageReceive: Capability = Capability(std::borrow::Cow::Borrowed("message.receive"));
    pub const VoiceMessageSend: Capability = Capability(std::borrow::Cow::Borrowed("voice.message.send"));
    pub const VoiceMessageReceive: Capability = Capability(std::borrow::Cow::Borrowed("voice.message.receive"));
    pub const LiveAudioPublish: Capability = Capability(std::borrow::Cow::Borrowed("live.audio.publish"));
    pub const LiveAudioSubscribe: Capability = Capability(std::borrow::Cow::Borrowed("live.audio.subscribe"));
    pub const RecordingFetch: Capability = Capability(std::borrow::Cow::Borrowed("recording.fetch"));
    pub const RecordingRetain: Capability = Capability(std::borrow::Cow::Borrowed("recording.retain"));
    /// May use the peer's `idfon/mcp/1` transport (grants gate each direction).
    pub const McpTransport: Capability = Capability(std::borrow::Cow::Borrowed("mcp.transport"));
    /// Relay reachability: the subject endpoint may use the issuer's relay to
    /// reach the issuer (see `idfon-edge/docs/relay-auth.md`).
    pub const RelayUse: Capability = Capability(std::borrow::Cow::Borrowed("relay.use"));
    /// May make the agent speak aloud through the voice service (N9). Issued by
    /// the listening client to the speaker's target, enforced at the holder.
    pub const VoiceSpeak: Capability = Capability(std::borrow::Cow::Borrowed("voice.speak"));

    pub fn new(value: impl Into<String>) -> Self {
        Capability(std::borrow::Cow::Owned(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The one shared vocabulary for an invoked capability's result. Kept
/// deliberately small: text, a rendered view, a blob or stream ticket, or an
/// error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InvocationResult {
    Text { text: String },
    Render { view: serde_json::Value },
    BlobTicket { blob_ticket: String },
    StreamTicket { stream_ticket: String },
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyDiagnostic {
    pub path: String,
    pub code: String,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalPolicy {
    pub id: String,
    pub identity: String,
    pub subject: String,
    pub mode: String,
    pub delivery: String,
    pub notify: bool,
    pub auto_accept: bool,
    pub interrupt: bool,
    pub record: bool,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub schedule_start: Option<u8>,
    #[serde(default)]
    pub schedule_end: Option<u8>,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub app_id: String,
    pub identity: String,
    pub peer: Option<String>,
    pub conversation: Option<String>,
    pub capabilities: Vec<Capability>,
    pub expires_at: String,
    pub revoked: bool,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("frame is too large")]
    FrameTooLarge,
    #[error("invalid protocol version {0}")]
    InvalidVersion(u16),
}

pub fn validate_request(request: &Request) -> Result<(), ProtocolError> {
    if request.version != PROTOCOL_VERSION {
        return Err(ProtocolError::InvalidVersion(request.version));
    }
    Ok(())
}

pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(value)
}

pub fn decode_request(bytes: &[u8]) -> Result<Request, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// Encodes one complete IPC frame: big-endian u32 length followed by JSON.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    let payload = encode_json(value).map_err(FrameError::Json)?;
    if payload.len() > MAX_FRAME_BYTES || payload.len() > u32::MAX as usize {
        return Err(FrameError::TooLarge(payload.len()));
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub fn decode_frame<T: for<'de> Deserialize<'de>>(frame: &[u8]) -> Result<T, FrameError> {
    if frame.len() < 4 {
        return Err(FrameError::Truncated);
    }
    let length = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(length));
    }
    if frame.len() != length + 4 {
        return Err(FrameError::LengthMismatch {
            declared: length,
            actual: frame.len() - 4,
        });
    }
    serde_json::from_slice(&frame[4..]).map_err(FrameError::Json)
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame is truncated")]
    Truncated,
    #[error("frame length {0} exceeds the limit")]
    TooLarge(usize),
    #[error("frame length mismatch: declared {declared}, received {actual}")]
    LengthMismatch { declared: usize, actual: usize },
    #[error("invalid JSON: {0}")]
    Json(serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_matches_contract() {
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "req_1".into(),
            method: "message.send".into(),
            params: serde_json::json!({"to": "alice", "content": {"type": "text", "text": "hello"}}),
        };
        let json = encode_json(&request).unwrap();
        assert_eq!(decode_request(&json).unwrap(), request);
    }

    #[test]
    fn rejects_wrong_version() {
        let request = Request {
            version: PROTOCOL_VERSION + 1,
            id: "r".into(),
            method: "status".into(),
            params: serde_json::Value::Null,
        };
        assert_eq!(
            validate_request(&request),
            Err(ProtocolError::InvalidVersion(PROTOCOL_VERSION + 1))
        );
    }

    #[test]
    fn capability_names_are_open_and_round_trip() {
        let built_in = Capability::MessageSend;
        assert_eq!(encode_json(&built_in).unwrap(), br#""message.send""#);
        assert_eq!(
            serde_json::from_str::<Capability>("\"vendor.custom.thing\"").unwrap(),
            Capability::new("vendor.custom.thing")
        );
        assert_eq!(built_in.as_str(), "message.send");
    }

    #[test]
    fn invocation_result_vocabulary_round_trips() {
        for result in [
            InvocationResult::Text { text: "hi".into() },
            InvocationResult::Render {
                view: serde_json::json!({"kind": "card"}),
            },
            InvocationResult::BlobTicket {
                blob_ticket: "blob1".into(),
            },
            InvocationResult::StreamTicket {
                stream_ticket: "stream1".into(),
            },
            InvocationResult::Error { message: "nope".into() },
        ] {
            let json = encode_json(&result).unwrap();
            assert_eq!(serde_json::from_slice::<InvocationResult>(&json).unwrap(), result);
        }
    }

    #[test]
    fn media_resource_and_session_round_trip() {
        let value = (
            MediaResource {
                identity: "default".into(),
                resource_id: "res_1".into(),
                media_id: "media_1".into(),
                kind: MediaKind::Recording,
                codec: Some("opus".into()),
                size_bytes: 42,
                duration_ms: Some(1000),
                content_hash: Some("hash".into()),
                blob_ticket: None,
            },
            MediaSession {
                session_id: "session_1".into(),
                identity: "default".into(),
                peer: "alice".into(),
                conversation: None,
                kind: MediaKind::Recording,
                capability: Capability::RecordingFetch,
                active: true,
                created_at: "0".into(),
            },
        );
        let json = encode_json(&value).unwrap();
        assert_eq!(
            serde_json::from_slice::<(MediaResource, MediaSession)>(&json).unwrap(),
            value
        );
    }

    #[test]
    fn message_envelope_round_trips_with_authentication_fields() {
        let message = MessageEnvelope {
            device_set: None,
            group_digest: None,
            message_id: "msg_1".into(),
            sender: PeerAuth {
                peer_id: "alice".into(),
                endpoint_id: "ep_alice".into(),
                signature: "sig".into(),
            },
            content: MessageContent::Text { text: "hello".into() },
            idempotency_key: "hello-1".into(),
            capability_ticket: None,
            conversation: Some("conversation-1".into()),
            trace: Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
            telemetry: Some("correlate".into()),
            context: Some("STT=Apple Built-in; TTS=Apple Built-in".into()),
            introduction: None,
            swap: None,
        };
        let frame = encode_frame(&message).unwrap();
        assert_eq!(decode_frame::<MessageEnvelope>(&frame).unwrap(), message);
    }

    #[test]
    fn frame_decoder_rejects_truncated_and_mismatched_frames() {
        assert!(matches!(
            decode_frame::<Request>(&[0, 0, 0]),
            Err(FrameError::Truncated)
        ));
        let frame = [0, 0, 0, 5, b'{', b'}'];
        assert!(matches!(
            decode_frame::<Request>(&frame),
            Err(FrameError::LengthMismatch { declared: 5, actual: 2 })
        ));
    }

    #[test]
    fn failure_envelope_is_stable() {
        let response = Response {
            version: PROTOCOL_VERSION,
            id: "req_1".into(),
            ok: false,
            body: ResponseBody::Failure {
                operation: "message.send".into(),
                error: ApiError {
                    code: ErrorCode::PeerOffline,
                    message: "offline".into(),
                    retryable: true,
                    retry_after_ms: Some(5000),
                    next: vec!["idfon peer status alice".into()],
                },
            },
        };
        let value: serde_json::Value = serde_json::from_slice(&encode_json(&response).unwrap()).unwrap();
        assert_eq!(value["error"]["code"], "peer_offline");
        assert_eq!(value["ok"], false);
    }
}

#[cfg(test)]
mod hybrid_route_tests {
    use super::*;

    #[test]
    fn voice_route_sides_default_by_mode_and_override() {
        let server = VoiceRoute {
            mode: VoiceMode::ServerCascade,
            ..Default::default()
        };
        assert_eq!(server.stt_side(), VoiceHalf::Server);
        assert_eq!(server.tts_side(), VoiceHalf::Server);

        let client = VoiceRoute {
            mode: VoiceMode::ClientCascade,
            ..Default::default()
        };
        assert_eq!(client.stt_side(), VoiceHalf::Client);
        assert_eq!(client.tts_side(), VoiceHalf::Client);

        let hybrid = VoiceRoute {
            mode: VoiceMode::ServerCascade,
            stt: Some(VoiceHalf::Client),
            tts: Some(VoiceHalf::Server),
            ..Default::default()
        };
        assert_eq!(hybrid.stt_side(), VoiceHalf::Client);
        assert_eq!(hybrid.tts_side(), VoiceHalf::Server);
    }

    #[test]
    fn hybrid_route_round_trips_through_json() {
        let route = VoiceRoute {
            mode: VoiceMode::ServerCascade,
            audio: Some("pcm24k".into()),
            stt: Some(VoiceHalf::Client),
            tts: Some(VoiceHalf::Client),
            ..Default::default()
        };
        let json = serde_json::to_string(&route).unwrap();
        let back: VoiceRoute = serde_json::from_str(&json).unwrap();
        assert_eq!(back, route);
    }

    /// A holder declares Talk with `"verb": "talk"`; absent is a call, and a
    /// broadcast holder is played whatever it declares.
    #[test]
    fn verb_talk_is_declared_and_broadcast_never_talks() {
        let talk: VoiceRoute = serde_json::from_str(r#"{"mode":"server-cascade","verb":"talk"}"#).unwrap();
        assert_eq!(talk.verb, Some(VoiceVerb::Talk));
        assert!(talk.talks());

        let plain: VoiceRoute = serde_json::from_str(r#"{"mode":"server-cascade"}"#).unwrap();
        assert_eq!(plain.verb, None);
        assert!(!plain.talks());
        // Absent stays absent on the wire, so old tickets sign the same.
        assert!(!serde_json::to_string(&plain).unwrap().contains("verb"));

        let call: VoiceRoute = serde_json::from_str(r#"{"mode":"native-duplex","verb":"call"}"#).unwrap();
        assert!(!call.talks());

        let radio: VoiceRoute = serde_json::from_str(r#"{"mode":"broadcast","verb":"talk"}"#).unwrap();
        assert!(!radio.talks());
    }

    #[test]
    fn a_legacy_json_capability_ticket_loads_as_absent() {
        // Pre-2026-11 state persisted the ticket's JSON face, which made the
        // daemon exit on startup ("invalid type: map, expected a string").
        let envelope = serde_json::json!({
            "message_id": "msg_1",
            "sender": { "peer_id": "a", "endpoint_id": "a", "signature": "s" },
            "content": { "type": "text", "text": "hi" },
            "idempotency_key": "k",
            "capability_ticket": { "issuer": "a", "capabilities": ["message.receive"] }
        });
        let envelope: MessageEnvelope = serde_json::from_value(envelope).expect("legacy state must load");
        assert!(envelope.capability_ticket.is_none());
    }
}
