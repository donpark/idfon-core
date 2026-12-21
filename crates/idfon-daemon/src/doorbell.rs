//! The message doorbell from the daemon (docs/chat-envelopes.md
//! `IDFON-DOORBELL/2`): a contact's phone that is asleep gets one alert push,
//! "New message", so it wakes and comes online for what waits in our outbox.
//! The push carries only our name and account id, sealed to the contact's
//! doorbell key (hybrid post-quantum, `idfon_seal`), so the edge and Apple see
//! neither, now or after X25519 falls to a quantum computer. It is signed
//! with our account key (`idfon_seal::doorbell`), so the phone knows the
//! doorbell is ours and not another contact's posing as us.
//!
//! The apps ring from their own outbox, with doorbells this daemon seals and
//! signs for them (`doorbell.seal`: Swift never holds the account key). Every
//! other client (the `idfon` CLI, agents) rings through `peer.doorbell`: the
//! daemon keeps each contact's key from their `IDFON-DOORBELL/2` and rings it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use idfon_core::memo::Stamp;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use idfon_protocol::{ErrorCode, Request, Response};

use crate::{error_response, request_identity, request_text, success, Store};

const PREFIX: &str = "IDFON-DOORBELL/2\n";
/// At most one ring per contact this often while messages wait (the apps'
/// spacing; the edge also limits rings per caller).
const SPACING: Duration = Duration::from_secs(10 * 60);
/// How long the statement we show the edge for a ring stays valid: it is a
/// bearer ticket, and `url` may name any server.
const STATEMENT_TTL_SECS: u64 = 10 * 60;
/// The capability of that statement: the edge takes it for `/_push/doorbell`
/// only, and nothing else honors it, so a leaked one rings no call and opens
/// nothing on our daemon (idfon-edge `PUSH_DOORBELL`).
const PUSH_DOORBELL: &str = "push.doorbell";

/// The key in an `IDFON-DOORBELL/2` envelope (base64 of a 1216-byte X-Wing
/// public key), or `None` for any other text or an invalid key.
pub fn key_in(text: &str) -> Option<String> {
    let rest = text.strip_prefix(PREFIX)?;
    let key = rest.lines().find_map(|line| line.strip_prefix("key="))?.trim();
    let bytes = STANDARD.decode(key).ok()?;
    idfon_seal::is_public_key(&bytes).then(|| STANDARD.encode(bytes))
}

/// A stored doorbell key that still seals: the 32-byte X25519 keys of
/// `IDFON-DOORBELL/1` don't, so a contact that sent one has no doorbell until
/// their app sends its new key.
fn usable(key: &str) -> bool {
    STANDARD
        .decode(key)
        .is_ok_and(|bytes| idfon_seal::is_public_key(&bytes))
}

/// When an `IDFON-DOORBELL/2`'s key was issued: its optional
/// `issued_at=<Unix seconds>` line. Apps that send none (all before
/// 2026-12-20) still ring.
pub fn issued_at_in(text: &str) -> Option<u64> {
    let rest = text.strip_prefix(PREFIX)?;
    rest.lines()
        .find_map(|line| line.strip_prefix("issued_at="))?
        .trim()
        .parse()
        .ok()
}

/// Whether a key issued at `incoming` replaces one issued at `stored`:
/// only a newer one. A key without a time never replaces a timed one; with
/// neither timed (apps before 2026-12-20), the last one received wins as it
/// always did. A delivery reordered by the outbox, or a stale copy arriving
/// late, used to overwrite a newer key, and the contact's rings went silent.
fn replaces(stored: Option<u64>, incoming: Option<u64>) -> bool {
    match (stored, incoming) {
        (Some(stored), Some(incoming)) => incoming > stored,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// A received message from `sender`: keep their doorbell key if it is one
/// and newer than the one kept ([`replaces`]). An issue time past now
/// counts as now, so a clock that ran ahead can't hold back the contact's
/// next keys. Returns whether the store changed (the caller saves it).
pub fn on_received(state: &mut Store, identity: &str, sender: &str, text: &str) -> bool {
    let Some(key) = key_in(text) else {
        return false;
    };
    let issued_at = issued_at_in(text).map(|at| at.min(crate::now_secs()));
    let Some(peer) = state
        .peers
        .iter_mut()
        .find(|peer| peer.identity == identity && peer.id == sender)
    else {
        return false;
    };
    if peer.doorbell_key.as_deref() == Some(key.as_str()) && peer.doorbell_key_issued_at == issued_at {
        return false;
    }
    if !replaces(peer.doorbell_key_issued_at, issued_at) {
        if peer.doorbell_key.as_deref() != Some(key.as_str()) {
            tracing::info!(target: "idfon.daemon", identity, peer = %sender, stored = ?peer.doorbell_key_issued_at, received = ?issued_at, "an older doorbell key kept out");
        }
        return false;
    }
    peer.doorbell_key = Some(key);
    peer.doorbell_key_issued_at = issued_at;
    true
}

/// A doorbell from `account` (our account key, which signs it) named `name`,
/// sealed to `recipient` (base64 X-Wing public key), base64
/// (`idfon_seal::doorbell`).
pub fn seal(name: &str, account: &idfon_core::IdentityKey, recipient: &str) -> Result<String, String> {
    use ed25519_dalek::Signer as _;
    let key = STANDARD.decode(recipient).map_err(|_| "doorbell key is not base64")?;
    let sender = account.signing_key().verifying_key().to_bytes();
    let sent_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let sealed = idfon_seal::doorbell::seal(&key, &sender, name, sent_at, |message| {
        account.signing_key().sign(message).to_bytes()
    })
    .map_err(|error| format!("doorbell key: {error}"))?;
    Ok(STANDARD.encode(sealed))
}

/// A holler from `account` named `name`, sealed to `recipient` (base64
/// X-Wing public key), base64 (`idfon_seal::holler`).
pub fn seal_holler(
    name: &str,
    account: &idfon_core::IdentityKey,
    recipient: &str,
    holler: &HollerRequest,
) -> Result<String, String> {
    use ed25519_dalek::Signer as _;
    let key = STANDARD.decode(recipient).map_err(|_| "doorbell key is not base64")?;
    let holler = idfon_seal::holler::Holler {
        sender: account.signing_key().verifying_key().to_bytes(),
        name: name.to_owned(),
        sent_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default(),
        urgency: holler.urgency,
        holler_id: holler.id,
        phrase_id: holler.phrase,
        phrase_digest: holler.digest,
        text: holler.text.clone(),
    };
    let sealed = idfon_seal::holler::seal(&key, &holler, |message| account.signing_key().sign(message).to_bytes())
        .map_err(|error| format!("doorbell key: {error}"))?;
    Ok(STANDARD.encode(sealed))
}

/// What a `doorbell.seal` with `holler` asks the daemon to sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HollerRequest {
    pub urgency: idfon_seal::holler::Urgency,
    pub id: [u8; 16],
    pub phrase: [u8; 16],
    pub digest: [u8; 16],
    pub text: String,
}

/// The holler a `doorbell.seal` asks for: `holler {urgency, id, phrase,
/// digest, text}` (`normal` | `urgent`; two UUIDs; the phrase's digest, 32
/// hex; the phrase's text, one line of at most 60 characters). `Ok(None)`
/// for a plain doorbell; any field missing or malformed is an error.
fn holler_request(params: &serde_json::Value) -> Result<Option<HollerRequest>, String> {
    let holler = match params.get("holler") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::Object(holler)) => holler,
        Some(_) => return Err("holler must be an object {urgency, id, phrase, digest, text}".into()),
    };
    let field = |name: &str| -> Result<&str, String> {
        holler
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("holler.{name} is required (a string)"))
    };
    let urgency =
        idfon_seal::holler::Urgency::parse(field("urgency")?).ok_or("holler.urgency must be normal or urgent")?;
    let id = uuid(field("id")?).ok_or("holler.id must be a UUID")?;
    let phrase = uuid(field("phrase")?).ok_or("holler.phrase must be a UUID")?;
    let digest = field("digest")?;
    let digest = (digest.len() == 32)
        .then(|| hex::decode(digest).ok())
        .flatten()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes.as_slice()).ok())
        .ok_or("holler.digest must be 32 hex characters")?;
    let text = field("text")?;
    if !idfon_seal::holler::is_text(text) {
        return Err("holler.text must be one line of at most 60 characters".into());
    }
    Ok(Some(HollerRequest {
        urgency,
        id,
        phrase,
        digest,
        text: text.to_owned(),
    }))
}

/// A UUID's 16 bytes, from its 36-character form (`8-4-4-4-12` hex digits,
/// either case).
fn uuid(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 || [8, 13, 18, 23].iter().any(|&at| bytes[at] != b'-') {
        return None;
    }
    let digits: String = text.chars().filter(|c| *c != '-').collect();
    if digits.len() != 32 {
        return None;
    }
    <[u8; 16]>::try_from(hex::decode(digits).ok()?.as_slice()).ok()
}

/// `doorbell.seal { key, identity?, holler? }`: a doorbell from this
/// identity, sealed to `key` (base64 X-Wing public key, from the contact's
/// `IDFON-DOORBELL/2`) and signed with its account key. With `holler`
/// (`{urgency, id, phrase, digest, text}`) it is a holler naming that phrase
/// (`seal_holler`); the app sends it as an ordinary doorbell. Answers
/// `{sealed}`.
/// The apps post it from their own outbox (they keep the contact's key and
/// ring grants); the account key never leaves the daemon.
///
/// Local only (the unix socket, or the app's in-process daemon): a peer
/// can't reach it. It signs only our own name for the key given.
pub fn seal_request(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let fail =
        |code: ErrorCode, message: String| error_response(request.id.clone(), &request.method, code, message, false);
    let Some(key) = request_text(&request.params, "key").filter(|key| usable(key)) else {
        return fail(
            ErrorCode::InvalidRequest,
            "key must be a doorbell key (IDFON-DOORBELL/2)".into(),
        );
    };
    let holler = match holler_request(&request.params) {
        Ok(holler) => holler,
        Err(message) => return fail(ErrorCode::InvalidRequest, message),
    };
    let (name, account) = {
        let state = store.lock().expect("store mutex poisoned");
        let Some(identity) = state.find_identity(&request_identity(request)) else {
            return fail(ErrorCode::InvalidRequest, "unknown identity".into());
        };
        match state.identity_key(&identity.id) {
            Ok(account) => (identity.name.clone(), account),
            Err(error) => return fail(ErrorCode::Internal, format!("identity key: {error}")),
        }
    };
    let sealed = match &holler {
        Some(holler) => seal_holler(&name, &account, &key, holler),
        None => seal(&name, &account, &key),
    };
    match sealed {
        Ok(sealed) => success(request, serde_json::json!({"sealed": sealed})),
        Err(message) => fail(ErrorCode::Internal, message),
    }
}

/// When each (identity, peer) doorbell last rang, on both clocks
/// ([`Stamp`]): `Instant` alone stops while a Mac sleeps, so a doorbell an
/// hour of sleep ago still counted as "recent" and the waiting messages
/// never woke the phone.
fn last_rung() -> &'static Mutex<HashMap<(String, String), Stamp>> {
    // carried-state: scope=contact, ends=delivered() removes it on a delivery to that peer;
    // past SPACING (10 min) it stops counting
    static LAST: OnceLock<Mutex<HashMap<(String, String), Stamp>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What a ring needs, read from the store before any await.
struct Ring {
    identity: String,
    peer_id: String,
    key: String,
    name: String,
    account: idfon_core::IdentityKey,
}

/// `peer.doorbell { peer, identity?, url? }`: ring the contact's doorbell, so their
/// sleeping phone wakes and comes online for what waits in our outbox.
/// Answers `{rung}` (devices the edge pushed to; 0 = none registered), or
/// `{rung: 0, skipped: "recent"}` within ten minutes of the last ring. Fails
/// without their key (they never sent one: an older app, or not a phone) or
/// without an edge (`IDFON_EDGE_URL`).
pub async fn ring_request(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let fail =
        |code: ErrorCode, message: String| error_response(request.id.clone(), &request.method, code, message, false);
    let ring = {
        let state = store.lock().expect("store mutex poisoned");
        let Some(identity) = state.find_identity(&request_identity(request)) else {
            return fail(ErrorCode::InvalidRequest, "unknown identity".into());
        };
        let Some(reference) = request_text(&request.params, "peer") else {
            return fail(ErrorCode::InvalidRequest, "peer is required".into());
        };
        let Some(peer) = state
            .peers
            .iter()
            .find(|peer| peer.identity == identity.id && super::peer_matches(peer, &reference))
        else {
            return fail(ErrorCode::InvalidRequest, "peer not found".into());
        };
        let Some(key) = peer.doorbell_key.clone().filter(|key| usable(key)) else {
            return fail(
                ErrorCode::InvalidRequest,
                format!(
                    "{} has no doorbell key: their idfon app sends one once it has you as a contact",
                    peer.name
                ),
            );
        };
        let account = match state.identity_key(&identity.id) {
            Ok(account) => account,
            Err(error) => return fail(ErrorCode::Internal, format!("identity key: {error}")),
        };
        Ring {
            identity: identity.id.clone(),
            peer_id: peer.id.clone(),
            key,
            name: identity.name.clone(),
            account,
        }
    };
    let slot = (ring.identity.clone(), ring.peer_id.clone());
    if last_rung()
        .lock()
        .expect("doorbell mutex")
        .get(&slot)
        .is_some_and(|at| at.elapsed() < SPACING)
    {
        return success(request, serde_json::json!({"rung": 0, "skipped": "recent"}));
    }
    // `url` overrides the edge, as for `file.publish`.
    let base = request_text(&request.params, "url").or_else(|| crate::edge_config().0);
    let url = match crate::edge_url(base, &ring.peer_id, "/_push/doorbell") {
        Ok(url) => url,
        Err(message) => return fail(ErrorCode::InvalidRequest, message),
    };
    let sealed = match seal(&ring.name, &ring.account, &ring.key) {
        Ok(sealed) => sealed,
        Err(message) => return fail(ErrorCode::Internal, message),
    };
    // Our own statement (no subject, push.doorbell), as the apps present
    // when the contact gave them no ring grant; the edge caps these per ref.
    // It is a bearer ticket and `url` can name any server, so it is good for
    // doorbells only and for ten minutes.
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() + STATEMENT_TTL_SECS)
        .unwrap_or_default();
    let statement = crate::capability_ticket_issue(
        &Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "doorbell-statement".into(),
            method: "access.ticket".into(),
            params: serde_json::json!({
                "identity": ring.identity,
                "capabilities": [PUSH_DOORBELL],
                "expires_at": expires_at.to_string(),
            }),
        },
        store,
    );
    let ticket = match &statement.body {
        idfon_protocol::ResponseBody::Success { result, .. } => result["ticket"].as_str().map(str::to_owned),
        _ => None,
    };
    let Some(ticket) = ticket else {
        return fail(
            ErrorCode::Internal,
            "could not issue the statement the edge asks for".into(),
        );
    };
    let caller = idfon_core::CapabilityTicket::decode(&ticket)
        .map(|ticket| ticket.issuer())
        .unwrap_or_else(|_| ring.account.peer_id());
    let payload = serde_json::json!({"caller_id": caller, "sealed": sealed}).to_string();
    let response = reqwest::Client::new()
        .post(&url)
        .header("x-idfon-ticket", &ticket)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload)
        .timeout(Duration::from_secs(15))
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => return fail(ErrorCode::PeerOffline, format!("the edge didn't answer: {error}")),
    };
    let status = response.status();
    let body: serde_json::Value = response
        .bytes()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if !status.is_success() {
        let reason = body["error"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| status.to_string());
        return fail(
            ErrorCode::PeerOffline,
            format!("the edge refused the doorbell: {reason}"),
        );
    }
    let rung = body["rung"].as_u64().unwrap_or(0);
    // Spaced only when it woke a device: with none registered (`rung: 0`),
    // the edge pushed nothing, and the next wait may try again.
    if rung > 0 {
        last_rung().lock().expect("doorbell mutex").insert(slot, Stamp::now());
    }
    tracing::info!(target: "idfon.daemon", peer = %ring.peer_id, rung, "doorbell rang");
    success(request, serde_json::json!({"rung": rung}))
}

/// A delivered message to `peer`, from a send or the outbox: the next wait
/// may ring again (the apps do the same).
pub fn delivered(identity: &str, peer: &str) {
    last_rung()
        .lock()
        .expect("doorbell mutex")
        .remove(&(identity.to_owned(), peer.to_owned()));
}

/// Whether a ring to `peer` now would be skipped as too soon.
#[cfg(test)]
pub(crate) fn spaced(identity: &str, peer: &str) -> bool {
    last_rung()
        .lock()
        .expect("doorbell mutex")
        .get(&(identity.to_owned(), peer.to_owned()))
        .is_some_and(|at| at.elapsed() < SPACING)
}

/// Records a ring to `peer` that woke a device.
#[cfg(test)]
pub(crate) fn mark_rung(identity: &str, peer: &str) {
    last_rung()
        .lock()
        .expect("doorbell mutex")
        .insert((identity.to_owned(), peer.to_owned()), Stamp::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keypair() -> (Vec<u8>, String) {
        let (private, public) = idfon_seal::generate().unwrap();
        (private, STANDARD.encode(public))
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Opens a sealed doorbell as the phone does: (name, sender's peer id).
    fn open(sealed: &str, private_key: &[u8]) -> Option<(String, String)> {
        let opened = idfon_seal::doorbell::open(private_key, &STANDARD.decode(sealed).ok()?, now()).ok()?;
        Some((opened.name.clone(), opened.sender_id()))
    }

    #[test]
    fn seal_opens_with_the_recipient_key_as_our_account() {
        let (private, public) = keypair();
        let account = idfon_core::IdentityKey::generate();
        let sealed = seal("Ann Example", &account, &public).unwrap();
        assert_eq!(open(&sealed, &private), Some(("Ann Example".into(), account.peer_id())));
    }

    #[test]
    fn names_are_cut_to_64_characters() {
        let (private, public) = keypair();
        let sealed = seal(&"x".repeat(100), &idfon_core::IdentityKey::generate(), &public).unwrap();
        assert_eq!(open(&sealed, &private).unwrap().0.len(), 64);
    }

    /// The sealed doorbell fits the edge's cap (`MAX_SEALED`, 2560 base64
    /// chars) with the longest name: 64 characters of 4-byte UTF-8.
    #[test]
    fn the_longest_doorbell_fits_the_edge() {
        let (_, public) = keypair();
        let sealed = seal(&"\u{1F600}".repeat(64), &idfon_core::IdentityKey::generate(), &public).unwrap();
        assert!(sealed.len() <= 2560, "{} base64 chars", sealed.len());
    }

    /// `doorbell.seal` signs as the identity asked for and seals to the key
    /// given; a key that isn't a doorbell key is refused.
    #[test]
    fn seal_request_signs_as_the_identity() {
        let (private, public) = keypair();
        let (dir, store, _) = store_with_phone(None);
        let request = |key: &str| Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "seal".into(),
            method: "doorbell.seal".into(),
            params: serde_json::json!({"key": key, "identity": "default"}),
        };
        let response = seal_request(&request(&public), &store);
        let idfon_protocol::ResponseBody::Success { result, .. } = &response.body else {
            panic!("{response:?}")
        };
        let (name, sender) = open(result["sealed"].as_str().unwrap(), &private).unwrap();
        {
            let state = store.lock().unwrap();
            let me = state
                .identities
                .iter()
                .find(|identity| identity.id == "default")
                .unwrap();
            assert_eq!(
                (name.as_str(), Some(sender.as_str())),
                (me.name.as_str(), me.public_key.as_deref())
            );
        }
        let bad = seal_request(&request(&STANDARD.encode([9u8; 32])), &store);
        assert!(
            matches!(bad.body, idfon_protocol::ResponseBody::Failure { .. }),
            "{bad:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `doorbell.seal` with `holler` seals a holler naming the phrase given,
    /// signed as the identity; a missing or malformed field is refused, never
    /// sealed.
    #[test]
    fn seal_request_seals_a_holler() {
        let (private, public) = keypair();
        let (dir, store, _) = store_with_phone(None);
        let request = |holler: serde_json::Value| Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "seal".into(),
            method: "doorbell.seal".into(),
            params: serde_json::json!({"key": public, "identity": "default", "holler": holler}),
        };
        let holler = serde_json::json!({
            "urgency": "urgent",
            "id": "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0",
            "phrase": "00112233-4455-6677-8899-aabbccddeeff",
            "digest": "0123456789abcdef0123456789ABCDEF",
            "text": "Call me back",
        });
        let response = seal_request(&request(holler.clone()), &store);
        let idfon_protocol::ResponseBody::Success { result, .. } = &response.body else {
            panic!("{response:?}")
        };
        let sealed = STANDARD.decode(result["sealed"].as_str().unwrap()).unwrap();
        let opened = idfon_seal::holler::open(&private, &sealed, now()).unwrap();
        assert_eq!(
            (
                opened.urgency,
                opened.holler_id,
                opened.phrase_id,
                opened.phrase_digest,
                opened.text.as_str()
            ),
            (
                idfon_seal::holler::Urgency::Urgent,
                [0x0F, 0x1E, 0x2D, 0x3C, 0x4B, 0x5A, 0x69, 0x78, 0x87, 0x96, 0xA5, 0xB4, 0xC3, 0xD2, 0xE1, 0xF0],
                [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
                [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF],
                "Call me back"
            )
        );
        {
            let state = store.lock().unwrap();
            let me = state.find_identity("default").unwrap();
            assert_eq!(
                (opened.name.as_str(), Some(opened.sender_id().as_str())),
                (me.name.as_str(), me.public_key.as_deref())
            );
        }
        assert!(
            idfon_seal::doorbell::open(&private, &sealed, now()).is_err(),
            "not a doorbell"
        );
        let changed = |name: &str, value: serde_json::Value| {
            let mut holler = holler.clone();
            match value {
                serde_json::Value::Null => holler.as_object_mut().unwrap().remove(name),
                value => holler.as_object_mut().unwrap().insert(name.into(), value),
            };
            holler
        };
        let refused = [
            changed("urgency", "low".into()),
            changed("urgency", "loud".into()),
            changed("urgency", serde_json::Value::Null),
            changed("id", "0F1E2D3C4B5A69788796A5B4C3D2E1F0".into()),
            changed("id", "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1FZ".into()),
            changed("id", 7.into()),
            changed("phrase", "".into()),
            changed("phrase", "00112233-4455-6677-8899-aabbccddeeff0".into()),
            changed("digest", "0123456789abcdef".into()),
            changed("digest", "0123456789abcdef0123456789abcdeg".into()),
            changed("digest", "é123456789abcdef0123456789abcde".into()),
            changed("text", "Call\nme back".into()),
            changed("text", "x".repeat(61).into()),
            changed("text", serde_json::Value::Null),
            serde_json::json!("urgent"),
            serde_json::json!([]),
        ];
        for holler in refused {
            let response = seal_request(&request(holler.clone()), &store);
            assert!(
                matches!(
                    &response.body,
                    idfon_protocol::ResponseBody::Failure { error, .. } if error.code == ErrorCode::InvalidRequest
                ),
                "{holler}: {response:?}"
            );
        }
        let longest = changed("text", "\u{1F600}".repeat(60).into());
        let response = seal_request(&request(longest), &store);
        assert!(
            matches!(response.body, idfon_protocol::ResponseBody::Success { .. }),
            "{response:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Linkability: a doorbell for a contact of the anonymous identity (the
    /// app passes only their key) is sealed as the anonymous identity:
    /// signed by its key, carrying its "Anonymous (3f9a2c)" name, never the
    /// named identity's.
    #[test]
    fn a_doorbell_to_an_anonymous_contact_rings_as_the_anonymous_identity() {
        let (private, public) = keypair();
        let (dir, store, _) = store_with_phone(None);
        {
            let mut state = store.lock().unwrap();
            let mut stranger: idfon_protocol::Peer = serde_json::from_value(serde_json::json!({
                "id": "2".repeat(64), "identity": "anonymous", "name": "stranger", "endpoint_id": null, "aliases": []
            }))
            .unwrap();
            stranger.doorbell_key = Some(public.clone());
            state.peers.push(stranger);
        }
        let mut request = Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "seal".into(),
            method: "doorbell.seal".into(),
            params: serde_json::json!({"key": public}),
        };
        crate::prepare_request(&mut request, &store).unwrap();
        assert_eq!(request.params["identity"], "anonymous", "routed by the key's contact");
        let response = seal_request(&request, &store);
        let idfon_protocol::ResponseBody::Success { result, .. } = &response.body else {
            panic!("{response:?}")
        };
        let (name, sender) = open(result["sealed"].as_str().unwrap(), &private).unwrap();
        let state = store.lock().unwrap();
        let anonymous = state.find_identity("anonymous").unwrap();
        let named = state.find_identity("default").unwrap();
        assert_eq!(Some(sender.as_str()), anonymous.public_key.as_deref());
        assert_eq!(name, anonymous.name);
        assert_ne!(Some(sender.as_str()), named.public_key.as_deref());
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn key_envelopes_parse_and_bad_keys_do_not() {
        let (_, public) = keypair();
        assert_eq!(key_in(&format!("IDFON-DOORBELL/2\nkey={public}")), Some(public.clone()));
        assert_eq!(key_in("IDFON-DOORBELL/2\nkey=abc"), None);
        assert_eq!(
            key_in(&format!("IDFON-DOORBELL/1\nkey={public}")),
            None,
            "the X25519-only version"
        );
        let x25519 = STANDARD.encode([9u8; 32]);
        assert_eq!(
            key_in(&format!("IDFON-DOORBELL/2\nkey={x25519}")),
            None,
            "a 32-byte key"
        );
        assert_eq!(key_in("hello"), None);
    }

    fn store_with_phone(key: Option<String>) -> (std::path::PathBuf, Arc<Mutex<Store>>, String) {
        // A counter, not the clock: tests run in parallel and the clock ticks
        // in microseconds here.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "idfond-doorbell-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = Store::load(&dir).unwrap();
        let phone = "1".repeat(64);
        let mut peer: idfon_protocol::Peer = serde_json::from_value(serde_json::json!({
            "id": phone, "identity": "default", "name": "phone", "endpoint_id": null, "aliases": []
        }))
        .unwrap();
        peer.doorbell_key = key;
        state.peers.push(peer);
        (dir, Arc::new(Mutex::new(state)), phone)
    }

    #[test]
    fn a_received_key_is_kept_on_the_contact() {
        let (_, public) = keypair();
        let (dir, store, phone) = store_with_phone(None);
        let mut state = store.lock().unwrap();
        assert!(on_received(
            &mut state,
            "default",
            &phone,
            &format!("IDFON-DOORBELL/2\nkey={public}")
        ));
        assert_eq!(state.peers[0].doorbell_key.as_deref(), Some(public.as_str()));
        assert!(
            !on_received(
                &mut state,
                "default",
                &phone,
                &format!("IDFON-DOORBELL/2\nkey={public}")
            ),
            "same key"
        );
        assert!(
            !on_received(
                &mut state,
                "default",
                &"2".repeat(64),
                &format!("IDFON-DOORBELL/2\nkey={public}")
            ),
            "not a contact"
        );
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A key replaces the kept one only when it is newer: a reordered or
    /// late copy of an older key is kept out, a key without a time never
    /// replaces a timed one, untimed keys (older apps) still replace each
    /// other, and a time from the future counts as now.
    #[test]
    fn only_a_newer_doorbell_key_replaces_the_kept_one() {
        let (_, first) = keypair();
        let (_, second) = keypair();
        let (_, third) = keypair();
        let (dir, store, phone) = store_with_phone(None);
        let mut state = store.lock().unwrap();
        let mut receive = |key: &str, issued_at: Option<u64>| {
            let text = match issued_at {
                Some(at) => format!("IDFON-DOORBELL/2\nkey={key}\nissued_at={at}"),
                None => format!("IDFON-DOORBELL/2\nkey={key}"),
            };
            on_received(&mut state, "default", &phone, &text);
            let peer = &state.peers[0];
            (
                peer.doorbell_key.clone().unwrap_or_default(),
                peer.doorbell_key_issued_at,
            )
        };
        // Old apps: no times, the last one wins.
        assert_eq!(receive(&first, None), (first.clone(), None));
        assert_eq!(receive(&second, None), (second.clone(), None));
        // A timed key replaces an untimed one.
        assert_eq!(receive(&first, Some(1_000)), (first.clone(), Some(1_000)));
        // An older timed key, or an untimed one, is kept out.
        assert_eq!(receive(&second, Some(999)), (first.clone(), Some(1_000)));
        assert_eq!(receive(&second, None), (first.clone(), Some(1_000)));
        // A newer one comes in.
        assert_eq!(receive(&third, Some(2_000)), (third.clone(), Some(2_000)));
        // From the future: kept as now, so the next real key still wins.
        let start = now();
        let (key, at) = receive(&first, Some(start + 86_400));
        assert_eq!(key, first);
        assert!(at.is_some_and(|at| at <= now() && at >= start));
        // The contact's next key, issued once the clock has moved on.
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        assert_eq!(receive(&second, Some(now())).0, second);
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Rings a local stand-in for the edge: the route, the statement, and a
    /// sealed name the phone can open; then the ten-minute spacing.
    #[tokio::test]
    async fn rings_the_edge_with_a_sealed_name() {
        let (private, public) = keypair();
        let (dir, store, phone) = store_with_phone(Some(public));
        let seen: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> = Arc::default();
        let recorder = Arc::clone(&seen);
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
                let recorder = Arc::clone(&recorder);
                async move {
                    let ticket = headers
                        .get("x-idfon-ticket")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    recorder.lock().unwrap().push((
                        uri.path().to_owned(),
                        ticket,
                        serde_json::from_str(&body).unwrap_or_default(),
                    ));
                    axum::Json(serde_json::json!({"rung": 1}))
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = |peer: &str| Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "ring".into(),
            method: "peer.doorbell".into(),
            params: serde_json::json!({"peer": peer, "url": base, "identity": "default"}),
        };
        let response = ring_request(&request("phone"), &store).await;
        let idfon_protocol::ResponseBody::Success { result, .. } = &response.body else {
            panic!("ring failed: {response:?}");
        };
        assert_eq!(result["rung"], 1);
        let (path, ticket, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, format!("/{phone}/_push/doorbell"));
        let statement = idfon_core::CapabilityTicket::decode(&ticket).unwrap();
        assert_eq!(body["caller_id"], statement.issuer().as_str());
        let expires = statement.expires_at().expect("the statement expires");
        assert!(
            expires <= now() + STATEMENT_TTL_SECS && expires > now(),
            "in ten minutes, not {expires}"
        );
        assert!(statement.subject().is_none());
        assert_eq!(
            statement.capabilities(),
            [idfon_protocol::Capability::new(PUSH_DOORBELL)],
            "doorbells only"
        );
        let (name, account) = open(body["sealed"].as_str().unwrap(), &private).unwrap();
        {
            let state = store.lock().unwrap();
            let me = state
                .identities
                .iter()
                .find(|identity| identity.id == "default")
                .unwrap();
            assert_eq!(
                (name.as_str(), Some(account.as_str())),
                (me.name.as_str(), me.public_key.as_deref())
            );
        }
        let again = ring_request(&request("phone"), &store).await;
        let idfon_protocol::ResponseBody::Success { result, .. } = &again.body else {
            panic!("{again:?}")
        };
        assert_eq!(result["skipped"], "recent");
        assert_eq!(seen.lock().unwrap().len(), 1, "no second push within ten minutes");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A ring that woke no device (`rung: 0`, nothing registered at the
    /// edge) is not spaced: it used to hold every later ring back for ten
    /// minutes, though nothing had rung.
    #[tokio::test]
    async fn a_ring_that_woke_nothing_may_ring_again() {
        let (_, public) = keypair();
        let (dir, store, _) = store_with_phone(Some(public));
        // Its own id: the spacing is per process, and the other ring test
        // rings the shared one.
        store.lock().unwrap().peers[0].id = "3".repeat(64);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let app = axum::Router::new().fallback(move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(serde_json::json!({"rung": 0}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "ring".into(),
            method: "peer.doorbell".into(),
            params: serde_json::json!({"peer": "phone", "url": base, "identity": "default"}),
        };
        for _ in 0..2 {
            let response = ring_request(&request, &store).await;
            let idfon_protocol::ResponseBody::Success { result, .. } = &response.body else {
                panic!("ring failed: {response:?}");
            };
            assert_eq!(result["rung"], 0);
            assert!(result.get("skipped").is_none(), "{result}");
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both reached the edge"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn without_their_key_there_is_no_doorbell() {
        for key in [None, Some(STANDARD.encode([9u8; 32]))] {
            no_doorbell_with(key).await;
        }
    }

    /// No key, or a stored `IDFON-DOORBELL/1` X25519 key: no doorbell.
    async fn no_doorbell_with(key: Option<String>) {
        let (dir, store, _) = store_with_phone(key);
        let response = ring_request(
            &Request {
                version: idfon_protocol::PROTOCOL_VERSION,
                id: "ring".into(),
                method: "peer.doorbell".into(),
                params: serde_json::json!({"peer": "phone", "url": "http://127.0.0.1:9", "identity": "default"}),
            },
            &store,
        )
        .await;
        let idfon_protocol::ResponseBody::Failure { error, .. } = &response.body else {
            panic!("{response:?}")
        };
        assert!(error.message.contains("no doorbell key"), "{}", error.message);
        let _ = std::fs::remove_dir_all(dir);
    }
}
