//! What a stranger can hand this crate to verify, under changed input
//! (crates/idfon-stress): tokens, device sets, signed messages, times, ids
//! and paths. Nothing panics or hangs, and nothing changed verifies.

use std::path::Component;

use idfon_core::devices::DeviceSet;
use idfon_core::*;
use idfon_protocol::{Capability, Event, Introduction, MessageContent, MessageEnvelope, StateSyncEnvelope};

#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

fn key(byte: u8) -> IdentityKey {
    IdentityKey::from_bytes([byte; 32])
}

#[test]
fn device_sets() {
    let (owner, one, two) = (key(1), key(2).peer_id(), key(3).peer_id());
    let sets = [
        DeviceSet::sign(&owner, 7, std::slice::from_ref(&one)).expect("signs"),
        DeviceSet::sign(&owner, u64::MAX, &[one, two]).expect("signs"),
    ];
    let tokens = [sets[0].encode(), sets[1].encode()];
    idfon_stress::text("device sets", &[&tokens[0], &tokens[1]], |token| {
        if let Ok(set) = DeviceSet::decode(&owner.peer_id(), token) {
            assert!(sets.contains(&set), "only what the owner signed");
            assert_eq!(set.encode(), token, "one encoding per set");
        }
        assert!(DeviceSet::decode(token, &tokens[0]).is_err());
    });
}

#[test]
fn capability_tickets() {
    let ticket = TicketSpec::new("t-1")
        .subject(key(2).peer_id())
        .conversation("r1")
        .path_scope("/fs/public")
        .grant(Capability::new("resource.read"))
        .expires_at("2030-01-01T00:00:00Z")
        .issue(&key(1))
        .expect("issues");
    let open = TicketSpec::new("t-2").issue(&key(1)).expect("issues");
    let relay = issue_relay_grant(&key(1), key(2).peer_id(), "https://relay.example/", None, "g").expect("issues");
    let (token, open_token) = (ticket.token(), open.token());
    idfon_stress::text("capability tickets", &[&token, &open_token, &relay], |text| {
        if let Ok(read) = CapabilityTicket::decode(text) {
            assert!(read == ticket || read == open, "only what the issuer signed");
        }
        if let Ok(grant) = verify_relay_grant(text) {
            assert_eq!(grant.ticket_id, "g");
        }
    });
}

/// The bytes inside a token, which its base32 hides from changes to the text.
#[test]
fn capability_ticket_bytes() {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let ticket = TicketSpec::new("t-1")
        .subject(key(2).peer_id())
        .issue(&key(1))
        .expect("issues");
    let (mut bytes, mut held, mut bits) = (Vec::new(), 0u32, 0);
    for symbol in ticket.token().bytes() {
        let digit = ALPHABET.iter().position(|c| *c == symbol.to_ascii_lowercase());
        held = held << 5 | digit.expect("a token is base32") as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    let encode = |bytes: &[u8]| {
        let (mut out, mut held, mut bits) = (String::new(), 0u32, 0);
        for byte in bytes {
            held = held << 8 | u32::from(*byte);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(char::from(ALPHABET[(held >> bits) as usize & 31]));
            }
            held &= (1 << bits) - 1;
        }
        if bits > 0 {
            out.push(char::from(ALPHABET[(held << (5 - bits)) as usize & 31]));
        }
        out
    };
    assert!(
        CapabilityTicket::decode(&encode(&bytes)).is_ok(),
        "this test reads and writes base32"
    );
    idfon_stress::bytes("capability ticket bytes", &[&bytes], |changed| {
        if let Ok(read) = CapabilityTicket::decode(&encode(changed)) {
            assert_eq!(read, ticket);
        }
        let _ = verify_relay_grant(&encode(changed));
    });
}

#[test]
fn signed_messages() {
    let owner = key(1);
    let text = "hi \u{1F44B}".to_owned();
    let content = MessageContent::Text { text };
    let message = sign_message(&owner, key(2).peer_id(), "m1", content, "k1", Some("r1".into())).expect("signs");
    let event = Event {
        event_id: "e1".into(),
        cursor: "1".into(),
        r#type: "peer.added".into(),
        timestamp: "2026-01-01T00:00:00Z".into(),
        identity: "default".into(),
        data: serde_json::json!({"name": "Ana", "at": 17, "deep": [[["x"]]]}),
    };
    let sync = sign_state_sync(&owner, owner.peer_id(), "b1".into(), vec![event]);
    let intro = sign_introduction(&owner, "Ana", key(2).peer_id(), None, 1_700_000_000, true, None).expect("signs");
    let samples = [
        serde_json::to_string(&message).expect("JSON"),
        serde_json::to_string(&sync).expect("JSON"),
        intro.to_json(),
    ];
    idfon_stress::text("signed messages", &[&samples[0], &samples[1], &samples[2]], |text| {
        if let Ok(read) = serde_json::from_str::<MessageEnvelope>(text) {
            if verify_message(&read).is_ok() {
                assert_eq!(
                    (&read.content, &read.message_id),
                    (&message.content, &message.message_id)
                );
            }
        }
        if let Ok(read) = serde_json::from_str::<StateSyncEnvelope>(text) {
            if verify_state_sync(&read).is_ok() {
                assert_eq!(read.events, sync.events);
            }
        }
        if let Ok(read) = serde_json::from_str::<Introduction>(text) {
            if verify_introduction(&read, 1_700_000_000).is_ok() {
                assert_eq!(read.subject, intro.subject);
            }
        }
    });
}

#[test]
fn times_ids_and_paths() {
    let samples = [
        "2030-01-01T00:00:00Z",
        "1970-01-01T00:00:00.5+23:59",
        "1700000000",
        "1700000000000",
        &key(1).peer_id(),
        "public/a/b.txt",
        "/fs/public/",
    ];
    idfon_stress::text("times, ids and paths", &samples, |text| {
        if let Some(seconds) = expiry_epoch(text) {
            assert!(seconds <= 253_402_300_799 + 86_400, "past any date");
            assert!(!expiry_passed(text, seconds.saturating_sub(1)) || seconds == 0);
        }
        let _ = parse_endpoint_ref(text);
        let _ = IdentityKey::decode(text);
        if let Some(path) = path::safe_relative_path(text) {
            assert!(path.components().all(|part| matches!(part, Component::Normal(_))));
        }
        let _ = path::mime_for(std::path::Path::new(text));
        assert!(!path_in_scope("/fs/publicx", text) || text.trim_end_matches('/').len() < 4 || text.contains('x'));
    });
}
