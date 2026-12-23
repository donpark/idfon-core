//! What a contact, a stranger or an older build can hand the daemon, under
//! changed input (crates/idfon-stress). Nothing panics or hangs, and the store
//! it leaves behind always loads: one that does not is a phone that no longer
//! rings.

use idfon_stress::{changed, Rng};

use super::*;

/// The contact's device.
fn device() -> String {
    iroh::SecretKey::from_bytes(&[17; 32]).public().to_string()
}

/// A store on disk with one contact who may message us, a room with them, and
/// their key.
fn with_a_contact(name: &str) -> (PathBuf, Arc<Mutex<Store>>, idfon_core::IdentityKey) {
    let dir = temp_dir(name);
    let contact = idfon_core::IdentityKey::from_bytes([7; 32]);
    let mut state = Store::load(&dir).unwrap();
    let mut peer = test_peer(&contact.peer_id(), "default", "Alice");
    peer.endpoint_id = Some(device());
    state.peers.push(peer);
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
    let room = serde_json::json!({
        "id": "r1", "identity": "default", "name": "Team", "members": [contact.peer_id()],
    });
    state.rooms.push(serde_json::from_value(room).unwrap());
    state.save(&dir).unwrap();
    (dir, Arc::new(Mutex::new(state)), contact)
}

/// The next start reads the store and finds what it holds now.
fn loads_again(dir: &Path, store: &Arc<Mutex<Store>>) {
    let state = store.lock().unwrap();
    state.save(dir).unwrap();
    let again = Store::load(dir).expect("the next start reads the store");
    let ids = |state: &Store| state.peers.iter().map(|peer| peer.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&again), ids(&state));
    assert_eq!(again.events.len(), state.events.len());
    assert_eq!(again.operations.len(), state.operations.len());
}

fn request(method: &str, params: serde_json::Value) -> Request {
    Request {
        version: PROTOCOL_VERSION,
        id: "r".into(),
        method: method.into(),
        params,
    }
}

/// One of `from`, changed three times in four.
fn some(rng: &mut Rng, from: &[&str]) -> String {
    let text = rng.pick(from).to_owned();
    if rng.one_in(4) {
        text
    } else {
        changed(rng, &text)
    }
}

#[test]
fn messages() {
    let (dir, store, contact) = with_a_contact("stress-messages");
    let stranger = idfon_core::IdentityKey::from_bytes([8; 32]);
    let endpoint = device();
    let set = device_set(&contact, std::slice::from_ref(&endpoint));
    let (_, doorbell_key) = idfon_seal::generate().unwrap();
    let doorbell = {
        use base64::Engine as _;
        let key = base64::engine::general_purpose::STANDARD.encode(doorbell_key);
        format!("IDFON-DOORBELL/2\nkey={key}\nissued_at=1766000000\n")
    };
    let texts = [
        "hello",
        "hi\nIDFON-FROM/1\nname=QW5h\n",
        "IDFON-DEVICES/1\n",
        &doorbell,
        "IDFON-LIVE/1\naction=join\nroom=r1\ncall_id=c1\nsession=1\nseq=2\nticket=t\n",
        "IDFON-LIVE/1\naction=start\ncall_id=c1\nticket=t\naudio_codec=opus\n",
    ];
    let address = format!(r#"{{"id":"{endpoint}","addrs":[{{"Ip":"192.0.2.7:4433"}}]}}"#);
    // As they are, once: on a busy computer the rounds end before a contact's
    // and a stranger's message have both got through.
    for (who, id) in [(&contact, "plain-1"), (&stranger, "plain-2")] {
        assert!(dispatch(signed_text(who, id, "hello", id, None), &store).ok);
    }
    let round = std::cell::Cell::new(0u64);
    idfon_stress::rounds("received messages", |rng| {
        let sender = if rng.one_in(4) { &stranger } else { &contact };
        let id = format!("m{}", round.replace(round.get() + 1));
        let conversation = rng.one_in(3).then(|| some(rng, &["r1"]));
        let mut message = signed_text(
            sender,
            &id,
            &some(rng, &texts),
            &some(rng, &[&id]),
            conversation.as_deref(),
        );
        for (param, value) in [
            ("device_set", set.as_str()),
            ("swap", "abcdefgh"),
            ("capability_ticket", "ticket"),
            ("trace", "t"),
            (REMOTE_ID_PARAM, endpoint.as_str()),
            (REMOTE_ADDR_PARAM, address.as_str()),
        ] {
            if rng.one_in(3) {
                message.params[param] = some(rng, &[value]).into();
            }
        }
        dispatch(message, &store);
    });
    {
        let state = store.lock().unwrap();
        assert!(!state.events.is_empty() && !state.contact_requests.is_empty());
    }
    // After all that, their next call is heard.
    let join = "IDFON-LIVE/1\naction=join\nroom=r1\ncall_id=0\ninc=99\nsession=1\nseq=2\nticket=t\n";
    dispatch(signed_text(&contact, "last", join, "last", Some("r1")), &store);
    let status = dispatch(request("room.call.status", serde_json::json!({"room": "r1"})), &store);
    let call = serde_json::to_value(&status).unwrap()["result"]["call"].clone();
    assert!(call["call_id"].is_string(), "{status:?}");
    loads_again(&dir, &store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An agent's card, saying `capabilities` (JSON) of itself.
fn agent_card(name: &str, capabilities: &str) -> String {
    let agent = idfon_core::IdentityKey::from_bytes([9; 32]);
    format!(
        r#"{{"transport":"{{}}","peer":{{"account_id":"{}","endpoint_id":"{}","name":"{name}"}},"discover":{{"supportedVersions":["1"],"capabilities":{capabilities},"serverInfo":{{"name":"x"}}}}}}"#,
        agent.peer_id(),
        endpoint_of(&agent)
    )
}

/// Security invariant: a card can't leave a store the next start doesn't read,
/// nor a contact list too large to send.
#[test]
fn a_card_is_kept_within_bounds() {
    let (dir, store, _) = with_a_contact("deep-card");
    let add = |card: String| dispatch(request("peer.add", serde_json::json!({"mcp_ticket": card})), &store);
    let known = |store: &Arc<Mutex<Store>>| store.lock().unwrap().mcp_discovery.len();

    assert!(add(agent_card("Bot", r#"{"tools":{}}"#)).ok);
    assert_eq!(known(&store), 1);
    store.lock().unwrap().mcp_discovery.clear();
    for capabilities in [
        format!("{}{}", "[".repeat(125), "]".repeat(125)),
        format!("\"{}\"", "x".repeat(MAX_DISCOVER_BYTES)),
    ] {
        assert!(add(agent_card("Bot", &capabilities)).ok, "still a contact");
        assert_eq!(known(&store), 0, "without its description");
        loads_again(&dir, &store);
    }
    assert!(!add(agent_card(&"x".repeat(MAX_PEER_BYTES), "{}")).ok);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Cards, as a person adds them.
#[test]
fn cards() {
    let (dir, store, contact) = with_a_contact("stress-cards");
    let set = device_set(&contact, &[device()]);
    let card = format!(
        r#"{{"endpoint_addr":"{{}}","account_id":"{}","endpoint_id":"{}","label":"Al","device_set":"{set}"}}"#,
        contact.peer_id(),
        device()
    );
    let agent = agent_card("Bot", r#"{"tools":{"a":[1]}}"#);
    idfon_stress::rounds("cards added", |rng| {
        let mut params = serde_json::json!({});
        if rng.one_in(2) {
            params["contact_ticket"] = some(rng, &[&card]).into();
        } else {
            params["mcp_ticket"] = some(rng, &[&agent]).into();
        }
        dispatch(request("peer.add", params), &store);
        assert!(compact_peers(&store, None).len() > 2);
        Store::load(&dir).expect("the next start reads the store");
    });
    loads_again(&dir, &store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A room's topic, where any member publishes any bytes.
#[test]
fn room_gossip() {
    let (dir, store, contact) = with_a_contact("stress-gossip");
    let sample = signed_text(&contact, "m1", "hi", "k1", Some("r1")).params.to_string();
    idfon_stress::text("room gossip", &[&sample], |text| {
        if let Some(request) = gossip_receive_request(text.as_bytes(), "default", "r1") {
            assert!(transport_remote_id(&request.params).is_none());
            if text != sample {
                dispatch(request, &store);
            }
        }
    });
    loads_again(&dir, &store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// What our own other devices sync to us.
#[test]
fn synced_events() {
    let (dir, store, _) = with_a_contact("stress-sync");
    let key = Store::load(&dir).unwrap().identity_key("default").unwrap();
    let peer = serde_json::to_value(&store.lock().unwrap().peers[0]).unwrap();
    let samples = [
        ("peer.created", serde_json::json!({"peer": peer}).to_string()),
        ("peer.removed", serde_json::json!({"peer": peer}).to_string()),
        (
            "room.created",
            r#"{"room":{"id":"r1","identity":"default","name":"Team","members":["a"]}}"#.to_owned(),
        ),
    ];
    let count = std::cell::Cell::new(0u64);
    idfon_stress::rounds("synced events", |rng| {
        let (kind, sample) = &samples[rng.below(samples.len())];
        let Ok(data) = serde_json::from_str(&some(rng, &[sample])) else {
            return;
        };
        let number = count.replace(count.get() + 1);
        let event = idfon_protocol::Event {
            event_id: some(rng, &[&format!("e{number}")]),
            cursor: some(rng, &["cur_00000000000000000009"]),
            r#type: (*kind).into(),
            timestamp: some(rng, &["1766000000"]),
            identity: "default".into(),
            data,
        };
        let envelope = idfon_core::sign_state_sync(&key, key.peer_id(), format!("b{number}"), vec![event]);
        dispatch(
            request("events.merge", serde_json::json!({ "envelope": envelope })),
            &store,
        );
    });
    loads_again(&dir, &store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The store an older build left: it loads, or says why not.
#[test]
fn stored_state() {
    let (dir, store, contact) = with_a_contact("stress-stored");
    dispatch(signed_text(&contact, "m1", "hi", "k1", None), &store);
    let mut state = serde_json::to_value(&*store.lock().unwrap()).unwrap();
    state["schema_version"] = 0.into();
    let sample = state.to_string();
    idfon_stress::text("stored state", &[&sample], |text| {
        if let Ok(mut state) = serde_json::from_str::<Store>(text) {
            state.data_dir = dir.clone();
            state.migrate(&dir);
        }
    });
    std::fs::remove_dir_all(dir).unwrap();
}

/// The small readers of a message's text, and of what names an address.
#[test]
fn texts() {
    let (dir, store, _) = with_a_contact("stress-texts");
    let endpoint = device();
    let address = format!(r#"{{"id":"{endpoint}","addrs":[{{"Ip":"192.0.2.7:4433"}}]}}"#);
    let samples = [
        "hi\nIDFON-FROM/1\nname=QW5h\n",
        "IDFON-FILE/1\nticket=blobabcd\nname=a.jpg\n",
        "IDFON-DOORBELL/2\nkey=AAAA\nissued_at=17\n",
        "https://idfon.net/c/abcdefgh2345",
        &address,
    ];
    let state = std::cell::RefCell::new(store.lock().unwrap());
    idfon_stress::text("message texts", &samples, |text| {
        has_envelope(text);
        is_time_bound(text);
        text_exceeds_an_event(text);
        devices::is_announcement(text);
        doorbell::key_in(text);
        doorbell::issued_at_in(text);
        let name = swaps::claimed_name(text);
        assert!(name.is_none_or(|name| (1..=60).contains(&name.chars().count())));
        ticket_from_another_identity(&state.borrow(), "default", text);
        learn_address(&mut state.borrow_mut(), &device(), &device(), text);
        let _ = edge_url(Some("https://idfon.example".into()), text, text);
        wildcard_host(text);
    });
    for part in ["IDFON-FROM/1\nname=\n", "IDFON-", "\n", "ticket=blob"] {
        idfon_stress::large("message texts", &[part], |text| {
            has_envelope(text);
            swaps::claimed_name(text);
            ticket_from_another_identity(&state.borrow(), "default", text);
        });
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Tickets and links, as a message or a person brings them.
#[test]
fn tickets_and_links() {
    let address = format!(
        r#"{{"id":"{}","addrs":[{{"Relay":"https://relay.example/"}},{{"Ip":"192.0.2.7:4433"}}]}}"#,
        device()
    );
    let addr: iroh::EndpointAddr = serde_json::from_str(&address).unwrap();
    let hash = iroh_blobs::Hash::new(b"a file");
    let ticket = iroh_blobs::ticket::BlobTicket::new(addr, hash, iroh_blobs::BlobFormat::Raw).to_string();
    let root = temp_dir("stress-tickets");
    assert!(blob::fetch_progress(&ticket, &root).is_ok());
    idfon_stress::text("blob tickets", &[&ticket], |text| {
        let _ = blob::fetch_progress(text, &root);
        let _ = blob::cancel_fetch(text);
    });
    std::fs::remove_dir_all(&root).ok();
    links::stress(&address);
}
