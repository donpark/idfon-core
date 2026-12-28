//! Every wire text and frame this crate reads, under changed input
//! (crates/idfon-stress): nothing panics, hangs or allocates by the sender's
//! number, and what was read, written again, reads the same.

use idfon_protocol::live_control::LiveControl;
use idfon_protocol::policy::Close;
use idfon_protocol::room_call::{is_room_call_control, LocalJoin, RoomCall, RoomCallAction, RoomCallControl};
use idfon_protocol::*;
use idfon_stress::Rng;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

const TICKET: &str = r#"{"version":1,"account_id":"acct","endpoint_id":"node","endpoint_addr":"{\"id\":\"node\",\"addrs\":[{\"Relay\":\"https://relay.example/\"},{\"Ip\":\"192.0.2.1:4433\"}]}","label":"Ana, Maria; \"é\"\\","device_class":"phone","capabilities":["message.send"],"share":"ask","device_set":"d1.e30.c2ln"}"#;
const INTRODUCTION: &str = r#"{"v":1,"introducer":"a","introducer_name":"Ana","subject":"b","recipient":null,"issued":1700000000,"mutual":true,"note":"hi","sig":"c2ln"}"#;

/// Whether `text` reads as `T`; what it reads as must be the same after a round trip.
fn json<T: DeserializeOwned + Serialize>(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<T>(text) else {
        return false;
    };
    let again = serde_json::to_string(&value).expect("writes");
    same(&serde_json::from_str::<T>(&again).expect("reads its own text"), &value);
    true
}

/// Both write the same JSON, but for the last digit of a fraction: serde_json
/// reads one to the nearest double only with a feature we don't need.
#[track_caller]
fn same(read: &impl Serialize, written: &impl Serialize) {
    fn close(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| close(a, b)),
            (Value::Object(a), Value::Object(b)) => {
                a.len() == b.len() && a.iter().all(|(key, a)| b.get(key).is_some_and(|b| close(a, b)))
            }
            (Value::Number(x), Value::Number(y)) if x.is_f64() && y.is_f64() => {
                let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
                (x - y).abs() <= x.abs() * 1e-12
            }
            _ => a == b,
        }
    }
    let read = serde_json::to_value(read).expect("JSON");
    let written = serde_json::to_value(written).expect("JSON");
    assert!(close(&read, &written), "{read} was written as {written}");
}

#[test]
fn frames() {
    let message = r#"{"message_id":"m1","sender":{"peer_id":"p","endpoint_id":"e","signature":"s"},"content":{"type":"text","text":"hi"},"idempotency_key":"k","capability_ticket":"t","conversation":"r1","trace":"00-1-1-01","telemetry":"none","context":"c","introduction":"{}","swap":"w","device_set":"d1.x.y"}"#;
    let request = r#"{"version":2,"id":"1","method":"message.send","params":{"to":"x","n":[1,2.5,null]}}"#;
    let frame = |text: &str| {
        let mut frame = (text.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(text.as_bytes());
        frame
    };
    let samples = [frame(message), frame(request), frame("[]"), vec![0, 0, 0, 0]];
    decode_frame::<MessageEnvelope>(&samples[0]).expect("a message");
    decode_frame::<Request>(&samples[1]).expect("a request");
    let samples: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    idfon_stress::bytes("frames", &samples, |bytes| {
        let _ = decode_frame::<MessageEnvelope>(bytes);
        let _ = decode_frame::<StateSyncEnvelope>(bytes);
        let _ = serde_json::from_slice::<Request>(bytes);
        // The length is most often what a change breaks: read the rest anyway.
        let mut whole = bytes.to_vec();
        if whole.len() >= 4 && whole.len() - 4 <= MAX_FRAME_BYTES {
            let length = (whole.len() - 4) as u32;
            whole[..4].copy_from_slice(&length.to_be_bytes());
        }
        if let Ok(message) = decode_frame::<MessageEnvelope>(&whole) {
            let again = encode_frame(&message).expect("a message that fits a frame fits it again");
            assert_eq!(decode_frame::<MessageEnvelope>(&again).expect("reads"), message);
        }
        if let Ok(mut request) = decode_frame::<Request>(&whole) {
            rpc::normalize_request(&mut request);
        }
    });
}

#[test]
fn records() {
    let peer = r#"{"id":"p","identity":"default","name":"Ana","endpoint_id":"e","endpoint_addr":"{}","endpoint_addr_at":17,"devices":[{"endpoint_id":"f","capabilities":["x"]}],"aliases":["a"],"ring_score":60,"pinned":true,"instant_call":false,"tags":["Work"],"visibility":{},"introduced_by":null,"share":"ask","doorbell_key":"k","doorbell_key_issued_at":3,"device_set":"d1.x.y"}"#;
    let samples = [
        TICKET,
        INTRODUCTION,
        peer,
        r#"{"account_id":"a","batch_id":"b","events":[{"event_id":"e1","cursor":"1","type":"peer.added","timestamp":"2026-01-01T00:00:00Z","identity":"default","data":{"a":[1]}}],"signature":"s"}"#,
        r#"{"transport":"{}","peer":{"account_id":"a","endpoint_id":"e","name":"Agent"},"discover":{"supportedVersions":["1"],"capabilities":{"tools":{}},"serverInfo":{"name":"x"},"ttlMs":5,"cachedAt":""}}"#,
        r#"{"capability":"message.send","identity":"i","subject":"s","conversation":null,"active_at":"a","expires_at":null,"revision":1,"revoked_at":null,"ticket_id":"t"}"#,
        r#"{"id":"r","identity":"i","name":"Team","members":["a","b"],"kind":"project","icon":"x"}"#,
        r#"{"request_id":"q","identity":"i","peer_id":"p","endpoint_id":"e","endpoint_addr":"{}","received_at":"t","messages":[{"message_id":"m","text":"hi","conversation":null,"idempotency_key":"k","received_at":"t"}],"device_set":"d1.x.y"}"#,
        r#"{"identity":"i","operation_id":"o","method":"message.send","status":"queued","target":"p","created_at":"t","updated_at":"t","durable":true,"attempts":3,"next_attempt_at":17,"failure":"refused"}"#,
    ];
    let read = |text: &str| {
        let peer = serde_json::from_str::<Peer>(text).map(|peer| peer.dial_targets());
        // Every reader sees every case.
        json::<ContactTicket>(text)
            | json::<McpContactTicket>(text)
            | json::<McpDiscover>(text)
            | json::<Introduction>(text)
            | json::<StateSyncEnvelope>(text)
            | json::<CapabilityGrant>(text)
            | json::<Room>(text)
            | json::<ContactRequest>(text)
            | json::<Operation>(text)
            | peer.is_ok()
    };
    assert!(
        samples.iter().all(|sample| read(sample)),
        "each sample reads as something"
    );
    idfon_stress::text("records", &samples, |text| {
        read(text);
    });
}

#[test]
fn introductions() {
    idfon_stress::text("introductions", &[INTRODUCTION], |text| {
        let Ok(token) = Introduction::from_json(text) else {
            return;
        };
        let _ = token.check_shape(1_700_000_000);
        let again = Introduction::from_json(&token.to_json()).expect("reads");
        assert_eq!(again.signing_bytes(), token.signing_bytes());
    });
    idfon_stress::text("share words", &["ask", "ok", ""], |text| {
        let _ = intro::parse_share(text);
        let _ = is_swap_token(text);
    });
}

#[test]
fn live_controls() {
    let file: Value = serde_json::from_str(include_str!("vectors/live-control.json")).expect("vectors");
    let wires: Vec<&str> = file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .map(|vector| vector["wire"].as_str().expect("wire"))
        .collect();
    idfon_stress::text("live controls", &wires, |text| {
        let Some(control) = LiveControl::decode(text) else {
            return;
        };
        // Seconds are written to one decimal: past that rounding, the same.
        let written = LiveControl::decode(&control.encode()).expect("a control reads as one");
        let again = LiveControl::decode(&written.encode()).expect("a control reads as one");
        assert_eq!(again, written);
        let rounded = |seconds: Option<f64>| seconds.map(|s| format!("{s:.1}")).filter(|s| s != "0.0");
        assert_eq!(rounded(written.position), rounded(control.position));
        assert_eq!(rounded(written.duration), rounded(control.duration));
        let without = |mut control: LiveControl| {
            (control.position, control.duration) = (None, None);
            control
        };
        assert_eq!(without(written), without(control));
    });
}

const ROOM_JOIN: &str = "IDFON-LIVE/1\naction=join\nroom=r1\ncall_id=c5\ninc=7\nseq=42\nsince=1000\nticket=ilv1:x\naddr=eyJpZCI6IngifQ==\naudio_codec=liquid\nreply=1\nneeds=later";

#[test]
fn room_call_controls() {
    let samples = [
        ROOM_JOIN,
        "IDFON-LIVE/1\naction=leave\nroom=r1\ncall_id=c5\nseq=43",
        "IDFON-LIVE/1\naction=full\nroom=r1\ncall_id=c5",
    ];
    idfon_stress::text("room call controls", &samples, |text| {
        let Some(mut control) = RoomCallControl::decode(text) else {
            return;
        };
        let _ = is_room_call_control(text);
        // An empty address is written as none.
        control.addr = control.addr.filter(|addr| !addr.is_empty());
        assert_eq!(RoomCallControl::decode(&control.encode()), Some(control));
    });
}

/// A room's call takes any series of controls, whatever their numbers, with
/// this side joining, leaving and ticking between them: it stays within the
/// cap, and its saved state reads back.
#[test]
fn room_call_state() {
    let local = || LocalJoin {
        ticket: "ilv1:me".into(),
        addr: None,
        audio_codec: None,
    };
    let control = |rng: &mut Rng| {
        let actions = [
            RoomCallAction::Join,
            RoomCallAction::Leave,
            RoomCallAction::Full,
            RoomCallAction::Ask,
        ];
        RoomCallControl {
            action: actions[rng.below(4)],
            room: "r1".into(),
            call_id: format!("c{}", rng.below(9)),
            inc: rng.number(),
            seq: rng.number(),
            since: rng.one_in(2).then(|| rng.number()),
            ticket: Some(format!("ilv1:{}", rng.below(3))),
            addr: None,
            audio_codec: None,
            reply: rng.one_in(2),
            asked: rng.one_in(4).then(|| rng.number()),
            needs: rng.one_in(9).then(|| "later".into()).into_iter().collect(),
        }
    };
    idfon_stress::rounds("room call state", |rng| {
        let mut call = RoomCall::new("r1", "me", if rng.one_in(2) { Close::Empty } else { Close::Never });
        let mut now = 1_700_000_000_000u64;
        for _ in 0..40 {
            now += rng.bits() % 100_000;
            match rng.below(12) {
                0 => drop(call.join(local(), now, || "c4".into())),
                1 => drop(call.leave(now)),
                2 => drop(call.tick(now)),
                3 => drop(call.peer_lost(&format!("p{}", rng.below(20)), now)),
                _ => {
                    let sender = format!("p{}", rng.below(20));
                    drop(call.receive(&sender, &control(rng), now));
                }
            }
            assert!(call.people() <= room_call::MAX_CALL_MEMBERS, "{} people", call.people());
        }
        let saved = serde_json::to_string(&call).expect("saves");
        let mut read: RoomCall = serde_json::from_str(&saved).expect("loads");
        drop(read.tick(now + 1_000));
        drop(call.tick(now + 10 * room_call::EXPIRE_MS));
        assert!(call.members.is_empty(), "silent members leave");
    });
}

#[test]
fn links_and_vcards() {
    let ticket: ContactTicket = serde_json::from_str(TICKET).expect("ticket");
    let intro = Introduction::from_json(INTRODUCTION).expect("intro");
    let link = AddLink {
        contact: ticket.clone(),
        intro: Some(intro),
        swap: Some("c3dhcA".into()),
    };
    let samples = [
        vcf::contact_ticket_vcard(&ticket),
        vcf::add_link_vcard(&link),
        format!("{}{}", vcf::add_link_vcard(&link), vcf::contact_ticket_vcard(&ticket)),
    ];
    let samples: Vec<&str> = samples.iter().map(String::as_str).collect();
    idfon_stress::text("vcards", &samples, |text| {
        let Ok(links) = vcf::vcard_add_links(text) else {
            return;
        };
        for link in links {
            let again = vcf::add_link_from_str(&vcf::add_link(&link)).expect("reads");
            assert_eq!(again.contact, link.contact);
        }
    });
    let links = [
        vcf::contact_ticket_link(&ticket),
        vcf::add_link(&link),
        vcf::add_link(&link).replace("idfon://add/", "https://idfon.net/go/add/"),
    ];
    let links: Vec<&str> = links.iter().map(String::as_str).collect();
    idfon_stress::text("add links", &links, |text| {
        let _ = vcf::add_link_from_str(text);
        let _ = vcf::contact_ticket_from_link(text);
    });
    // The JSON inside a link, which base64 hides from the changes above.
    let json = serde_json::to_string(&link).expect("json");
    idfon_stress::text("add link JSON", &[&json, TICKET], |text| {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
        let _ = vcf::add_link_from_str(&format!("idfon://add/{encoded}"));
    });
}

/// A card holds whatever name and fields its ticket has.
#[test]
fn any_ticket_survives_its_card() {
    let ticket: ContactTicket = serde_json::from_str(TICKET).expect("ticket");
    idfon_stress::rounds("ticket to card and back", |rng| {
        let mut ticket = ticket.clone();
        // A card's name has no carriage returns (`escape`).
        let label = idfon_stress::changed(rng, "Ana María, \"Mia\"; \\n x").replace('\r', "");
        ticket.label = Some(label).filter(|label| !label.is_empty());
        ticket.account_id = idfon_stress::changed(rng, "account");
        ticket.endpoint_addr = idfon_stress::changed(rng, "{\"id\":\"n\"}");
        let read = vcf::vcard_contact_tickets(&vcf::contact_ticket_vcard(&ticket)).expect("reads its own card");
        // Without a label the card shows the account id, and reads as named so.
        let shown = ticket.label.clone().unwrap_or(ticket.account_id.replace('\r', ""));
        let expected = ContactTicket {
            label: Some(shown).filter(|name| !name.is_empty()),
            ..ticket
        };
        assert_eq!(read, [expected]);
    });
}

#[test]
fn speech() {
    let samples = [
        "One sec.\nIDFON-SPEAK/1\n{\"text\":\"All \\u00e9 \\ud83d\\ude00 set.\\n\"}",
        "Here you go.\nIDFON-DATA/1\nticket=x\nIDFON-SPEAK/1\n{\"text\":\"a\"}\nIDFON-SPEAK/1\n{\"text\":\"b",
        "just text",
    ];
    idfon_stress::text("speech", &samples, |text| {
        let _ = speech::speak_text(text);
        let _ = speech::speak_text_partial(text);
        assert!(!speech::strip_envelopes(text).lines().any(speech::is_envelope_header));
        assert!(from::attach(text, "hi").lines().count() <= 3);
    });
}

/// One of each envelope.
const ENVELOPES: &[&str] = &[
    "Hello.\nIDFON-SPEAK/1\n{\"text\":\"hi\",\"voice\":\"v\",\"rate\":1.5,\"priority\":\"p\"}",
    "IDFON-ARTIFACT/1\n{\"artifact_id\":\"a\",\"kind\":\"document\",\"mime\":\"text/markdown\",\"title\":\"t\",\"size_bytes\":9,\"blob_ticket\":\"b\",\"created_at\":\"2026-01-01T00:00:00Z\",\"metadata\":{\"w\":1}}",
    "IDFON-POINT/1\n{\"artifact_id\":\"a\",\"selector\":{\"type\":\"region\",\"x\":0.1,\"y\":0.2,\"width\":0.5,\"height\":0.25,\"page\":2},\"note\":\"n\"}\nIDFON-SHOW/1\n{\"artifact_id\":\"b\",\"note\":\"n\"}",
    "IDFON-REF/1\n{\"text\":\"this\",\"refs\":[{\"artifact_id\":\"a\",\"selector\":{\"type\":\"text\",\"start\":1,\"end\":4}}]}",
    "IDFON-RENDER/1\n{\"id\":\"v\",\"title\":\"T\",\"spec\":{\"root\":\"r\",\"elements\":{\"r\":{\"type\":\"Text\",\"props\":{\"text\":\"x\"}}}}}",
    "IDFON-CALL/1\n{\"call_id\":\"c\",\"turn_id\":\"t\",\"role\":\"caller\",\"text\":\"x\",\"final\":true,\"played_s\":1.5}",
    "IDFON-DIAG/1\n{\"device\":\"d\",\"build\":\"b\",\"events\":[{\"ts_ms\":1,\"kind\":\"wake\",\"detail\":{\"a\":1}}]}",
    "IDFON-LIVE/1\naction=stop\ncall_id=c",
];

#[test]
fn envelopes() {
    idfon_stress::text("envelopes", ENVELOPES, |text| {
        if let Ok(artifact) = decode_artifact(text) {
            let _ = artifact.validate();
            let again = encode_artifact(&artifact).expect("writes");
            same(&decode_artifact(&again).expect("reads"), &artifact);
        }
        if let Ok(reference) = decode_reference(text) {
            let _ = reference.validate();
            let again = encode_reference(&reference).expect("writes");
            same(&decode_reference(&again).expect("reads"), &reference);
        }
        if let Some(transcript) = decode_call_transcript(text) {
            let again = encode_call_transcript(&transcript).expect("writes");
            same(&decode_call_transcript(&again).expect("reads"), &transcript);
        }
        let _ = decode_diag(text);
    });
}

#[test]
fn blocks() {
    let kinds: Vec<&str> = ENVELOPES
        .iter()
        .flat_map(|text| parse(text))
        .map(|block| block.body.kind())
        .collect();
    let expected = ["text", "speak", "artifact", "view", "view", "reference", "json_render"];
    assert_eq!(kinds[..7], expected, "each sample reads as its block");
    idfon_stress::text("blocks", ENVELOPES, |text| {
        let blocks = parse(text);
        let written = parse(&encode(&blocks));
        // A reply is rebuilt from its blocks, but for what was not readable, and
        // a header's name inside a line: next to a line end, that is a header.
        let named = |text: &str| {
            ENVELOPE_HEADERS
                .iter()
                .map(|h| text.matches(h.trim_end()).count())
                .sum::<usize>()
        };
        let headers = |text: &str| ENVELOPE_HEADERS.iter().map(|h| text.matches(h).count()).sum::<usize>();
        let readable = blocks.iter().all(|block| block.body.kind() != "unparsed");
        if readable && named(text) == headers(text) {
            assert_eq!(written.len(), blocks.len());
            for (written, block) in written.iter().zip(&blocks) {
                assert_eq!((&written.id, written.body.kind()), (&block.id, block.body.kind()));
            }
        }
    });
}

/// The smallest things these parsers count: a megabyte of each, below.
const PARTS: &[&str] = &[
    "IDFON-DATA/1\n",
    "BEGIN:VCARD\r\nEND:VCARD\r\n",
    " \r\n",
    "a=b\n",
    "\\",
    "é",
];

#[test]
fn a_frame_of_small_blocks() {
    idfon_stress::large("blocks, large", PARTS, |text| drop(parse(text)));
}

#[test]
fn a_frame_of_speech() {
    let parts = ["IDFON-SPEAK/1\n{\"text\":\"a\"}\n", "\\", "é\n"];
    idfon_stress::large("speech, large", &parts, |text| {
        drop(speech::speak_text(text));
        drop(speech::speak_text_partial(&format!(
            "IDFON-SPEAK/1\n{{\"text\":\"{text}"
        )));
    });
}

#[test]
fn a_frame_of_control_lines() {
    idfon_stress::large("controls, large", PARTS, |text| {
        drop(LiveControl::decode(&format!("IDFON-LIVE/1\naction=start\n{text}")));
        drop(RoomCallControl::decode(&format!("{ROOM_JOIN}\n{text}")));
    });
}

#[test]
fn a_frame_of_cards() {
    idfon_stress::large("vcards, large", PARTS, |text| {
        drop(vcf::vcard_add_links(&format!("BEGIN:VCARD\r\nFN:{text}\r\nEND:VCARD")));
    });
}
