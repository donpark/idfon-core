//! Guards the wire between two people's builds (docs/protocol.md "Protocol
//! level"). `tests/wire/level-<n>.json` is what level n offered and sent,
//! recorded once and never edited: a build of that level is on someone's
//! phone and can't be changed.
//!
//! When a test here fails, the wire changed. Keep the old format working next
//! to the new one; or, for a change an older build can't take, raise
//! `idfon_protocol::level::LEVEL` (and `LEAST` once the old format goes) and
//! record the new level: `IDFON_RECORD_LEVEL=1 cargo test -p idfon-daemon
//! --test protocol_level samples`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use idfon_core::devices::DeviceSet;
use idfon_core::{group, CapabilityTicket, IdentityKey, TicketSpec};
use idfon_protocol::level::{LEAST, LEVEL};
use idfon_protocol::live_control::{CallEndReason, LiveAction, LiveControl, LiveMedia};
use idfon_protocol::room_call::{RoomCallAction, RoomCallControl};
use idfon_protocol::{AckStatus, Introduction, MessageAck, MessageContent, MessageEnvelope};
use serde_json::{json, Value};

/// When the samples were made (Unix seconds): sealed ones open only then.
const AT: u64 = 1_798_200_000;

fn path(level: u32) -> PathBuf {
    [env!("CARGO_MANIFEST_DIR"), "tests/wire", &format!("level-{level}.json")]
        .iter()
        .collect()
}

fn recorded(level: u32) -> Value {
    let text = std::fs::read_to_string(path(level))
        .unwrap_or_else(|error| panic!("level {level} has no recorded samples ({error}): record them, see above"));
    serde_json::from_str(&text).expect("json")
}

/// Every protocol a build accepts a connection for from another person's.
fn accepted() -> BTreeSet<String> {
    idfon_core::alpn::ALL
        .iter()
        .chain(idfon_media::live::ACCEPTED_ALPNS)
        .copied()
        .chain([iroh_gossip::ALPN, iroh_blobs::ALPN])
        .map(|alpn| String::from_utf8(alpn.to_vec()).expect("ascii"))
        .collect()
}

fn alpns(level: &Value) -> BTreeSet<String> {
    serde_json::from_value(level["alpns"].clone()).expect("alpns")
}

fn samples() -> Value {
    let key = IdentityKey::from_bytes([7; 32]);
    let endpoint = IdentityKey::from_bytes([8; 32]).peer_id();
    let friend = IdentityKey::from_bytes([9; 32]).peer_id();
    let sender: [u8; 32] = key.verifying_key().to_bytes();
    let sign = |bytes: &[u8]| {
        use ed25519_dalek::Signer as _;
        key.sign(bytes).to_bytes()
    };
    let (secret, public) = idfon_seal::generate().expect("key");

    let mut envelope = idfon_core::sign_message(
        &key,
        endpoint.clone(),
        "msg_1",
        MessageContent::Text {
            text: "see you at six \u{1f44b}".into(),
        },
        "ios-1",
        Some("room_1".into()),
    )
    .expect("signed");
    let devices = DeviceSet::sign(&key, 3, std::slice::from_ref(&endpoint)).expect("signed");
    envelope.device_set = Some(devices.encode());
    envelope.levels = Some(idfon_protocol::level::Levels {
        speaks: LEVEL,
        least: LEAST,
    });

    let mut start = LiveControl::new(LiveAction::Start);
    start.call_id = Some("call-1".into());
    start.media = LiveMedia::VideoCall;
    start.ticket = Some("ilv1:t".into());
    start.audio_codec = Some("opus".into());
    start.levels = envelope.levels.map(|levels| levels.line());
    let mut stop = LiveControl::new(LiveAction::Stop);
    stop.call_id = start.call_id.clone();
    stop.reason = Some(CallEndReason::Update);
    stop.levels = start.levels.clone();
    let mut join = RoomCallControl::bare(RoomCallAction::Join, "room_1", "call-2", 5);
    join.ticket = Some("ilv1:t".into());
    join.since = Some(AT * 1000);

    let me = key.peer_id();
    let own = group::Person {
        stamp: group::Stamp { n: 1, by: me.clone() },
        is_in: true,
        card: group::Card::default(),
    };
    let mut climbers = group::GroupState::only("room_1", &me, own);
    climbers.put_in(&me, &friend, group::Card::default()).expect("added");
    climbers.set_name(&me, Some("Climbers".into())).expect("named");
    let holler = idfon_seal::holler::Holler {
        sender,
        name: "Ana".into(),
        sent_at: AT,
        urgency: idfon_seal::holler::Urgency::Normal,
        holler_id: [1; 16],
        phrase_id: [2; 16],
        phrase_digest: [3; 16],
        text: "Dinner!".into(),
    };
    let ack = |status| MessageAck {
        message_id: "msg_1".into(),
        status,
        levels: envelope.levels,
    };
    json!({
        "message": envelope,
        "ack": ack(AckStatus::Accepted),
        "refusal": MessageAck::for_unread(
            &idfon_protocol::encode_frame(&json!({"message_id": "msg_1", "levels": {"speaks": LEVEL + 1, "least": 1}})).unwrap(),
            envelope.levels.unwrap(),
        ),
        "devices": devices.encode(),
        "call": start.encode(),
        "call refused": stop.encode(),
        "group call": join.encode(),
        "group": climbers.encode().expect("fits"),
        "ticket": TicketSpec::new("t1").subject(friend.clone()).issue(&key).expect("issued").token(),
        "introduction": idfon_core::sign_introduction(&key, "Ana", friend, None, AT, true, None).expect("signed"),
        "sealed to": hex::encode(&secret),
        "doorbell": hex::encode(idfon_seal::doorbell::seal(&public, &sender, "Ana", AT, sign).expect("sealed")),
        "holler": hex::encode(idfon_seal::holler::seal(&public, &holler, sign).expect("sealed")),
    })
}

#[test]
fn level_samples_still_read() {
    if std::env::var_os("IDFON_RECORD_LEVEL").is_some() {
        assert!(!path(LEVEL).exists(), "level {LEVEL} is recorded: raise LEVEL instead");
        let level = json!({"alpns": accepted(), "samples": samples()});
        std::fs::write(path(LEVEL), serde_json::to_string_pretty(&level).unwrap() + "\n").expect("written");
    }
    for level in LEAST..=LEVEL {
        let samples = &recorded(level)["samples"];
        let said = |name: &str| {
            samples[name]
                .as_str()
                .unwrap_or_else(|| panic!("level {level}: {name}"))
        };
        let bytes = |name: &str| hex::decode(said(name)).expect("hex");
        let read = |name: &str| format!("level {level}: a {name} no longer reads");

        let message: MessageEnvelope =
            serde_json::from_value(samples["message"].clone()).unwrap_or_else(|e| panic!("{} {e}", read("message")));
        // Signs what this build would write again: the same bytes, or every
        // message between the two is refused.
        idfon_core::verify_message(&message).unwrap_or_else(|e| panic!("{} {e}", read("message")));
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            samples["message"],
            "level {level}"
        );
        assert_eq!(message.levels.map(|levels| levels.speaks), Some(level));
        for name in ["ack", "refusal"] {
            let ack: MessageAck =
                serde_json::from_value(samples[name].clone()).unwrap_or_else(|e| panic!("{} {e}", read(name)));
            assert_eq!(serde_json::to_value(&ack).unwrap(), samples[name], "level {level}");
        }
        let sender = &message.sender.peer_id;
        DeviceSet::decode(sender, said("devices")).unwrap_or_else(|e| panic!("{} {e}", read("device set")));
        for name in ["call", "call refused"] {
            let control = LiveControl::decode(said(name)).unwrap_or_else(|| panic!("{}", read(name)));
            assert_eq!(control.encode(), said(name), "level {level}");
            assert!(
                control.extra.is_empty(),
                "level {level}: {name} has a line this build no longer knows"
            );
        }
        let join = RoomCallControl::decode(said("group call")).unwrap_or_else(|| panic!("{}", read("group call")));
        assert_eq!(join.encode(), said("group call"), "level {level}");
        let group = group::GroupState::decode(said("group")).unwrap_or_else(|| panic!("{}", read("group")));
        assert_eq!(group.encode().as_deref(), Ok(said("group")), "level {level}");
        let ticket = CapabilityTicket::decode(said("ticket")).unwrap_or_else(|e| panic!("{} {e}", read("ticket")));
        assert_eq!(&ticket.issuer(), sender);
        let introduction: Introduction = serde_json::from_value(samples["introduction"].clone()).expect("introduction");
        idfon_core::verify_introduction(&introduction, AT).unwrap_or_else(|e| panic!("{} {e}", read("introduction")));
        let secret = bytes("sealed to");
        let doorbell = idfon_seal::doorbell::open(&secret, &bytes("doorbell"), AT).expect("doorbell");
        assert_eq!(&doorbell.sender_id(), sender);
        let holler = idfon_seal::holler::open(&secret, &bytes("holler"), AT).expect("holler");
        assert_eq!(&holler.sender_id(), sender);
    }
}

/// Every break idfon had from a dependency was a protocol name that changed
/// with it (moq-lite, three times).
#[test]
fn the_wire_offers_what_this_level_offered() {
    let accepted = accepted();
    assert_eq!(accepted, alpns(&recorded(LEVEL)), "what this build accepts changed");
    for level in LEAST..=LEVEL {
        let gone: Vec<_> = alpns(&recorded(level)).difference(&accepted).cloned().collect();
        assert!(
            gone.is_empty(),
            "level {level} still counts as spoken, but {gone:?} is gone"
        );
    }
}
