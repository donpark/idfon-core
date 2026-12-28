//! Groups as the daemon holds them (`groups.rs`, docs/protocol.md "Groups").

use idfon_core::group::{Card, GroupState};

use super::*;

/// A daemon with a transport, in a runtime (a group change sends).
pub(super) struct Box {
    pub(super) _runtime: tokio::runtime::Runtime,
    pub(super) dir: PathBuf,
    pub(super) store: Arc<Mutex<Store>>,
    pub(super) fake: FakeTransport,
    pub(super) transport: Arc<TransportMode>,
}

impl Box {
    pub(super) fn new(name: &str) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = temp_dir(name);
        let store = Arc::new(Mutex::new(Store::load(&dir).unwrap()));
        let fake = FakeTransport::default();
        let transport = Arc::new(TransportMode::Fake(fake.clone()));
        room_calls::set_live_transport(&store, Arc::clone(&transport));
        store.lock().unwrap().run.group_sends.no_wait = true;
        Self {
            _runtime: runtime,
            dir,
            store,
            fake,
            transport,
        }
    }

    pub(super) fn call(&self, method: &str, params: serde_json::Value) -> Response {
        let _entered = self._runtime.enter();
        let request = Request {
            version: PROTOCOL_VERSION,
            id: method.into(),
            method: method.into(),
            params,
        };
        dispatch_with_transport(request, &self.store, Some(&self.transport))
    }

    pub(super) fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let response = self.call(method, params);
        assert!(response.ok, "{method}: {response:?}");
        result_of(&response)
    }

    /// A contact: a peer we may write to and take messages from.
    pub(super) fn contact(&self, name: &str) -> idfon_core::IdentityKey {
        let key = idfon_core::IdentityKey::generate();
        self.befriend(&key, name);
        key
    }

    fn befriend(&self, key: &idfon_core::IdentityKey, name: &str) {
        let endpoint = endpoint_of(key);
        self.rpc(
            "peer.add",
            serde_json::json!({"id": key.peer_id(), "name": name, "endpoint_id": endpoint.to_string(),
                "endpoint_addr": serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()}),
        );
        for capability in ["message.send", "message.receive"] {
            self.rpc(
                "access.grant",
                serde_json::json!({"subject": key.peer_id(), "capability": capability}),
            );
        }
    }

    fn key(&self) -> idfon_core::IdentityKey {
        self.store.lock().unwrap().identity_key("default").unwrap()
    }

    pub(super) fn group(&self, members: &[&idfon_core::IdentityKey]) -> String {
        let room = random_room_id();
        let members: Vec<String> = members.iter().map(|key| key.peer_id()).collect();
        self.rpc(
            "room.create",
            serde_json::json!({"id": room, "name": "Crew", "kind": "group", "members": members}),
        );
        room
    }

    pub(super) fn held(&self, room: &str) -> GroupState {
        groups::held(&self.store.lock().unwrap(), "default", room)
            .cloned()
            .expect("the group is held")
    }

    pub(super) fn me(&self) -> String {
        groups::me(&self.store.lock().unwrap(), "default")
    }

    /// `text` from `from` in `room`, with their copy's digest when given.
    pub(super) fn hears(
        &self,
        from: &idfon_core::IdentityKey,
        text: &str,
        room: Option<&str>,
        digest: Option<String>,
    ) -> Response {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = format!("m{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let mut request = signed_text(from, &id, text, &id, room);
        if let Some(digest) = digest {
            request.params["group_digest"] = digest.into();
        }
        let _entered = self._runtime.enter();
        dispatch_with_transport(request, &self.store, Some(&self.transport))
    }

    pub(super) fn takes(&self, from: &idfon_core::IdentityKey, state: &GroupState) -> Response {
        self.hears(from, &state.encode().unwrap(), Some(&state.id), None)
    }

    /// The group states sent or waiting to be sent to `peer`, once those
    /// that can go have gone (a sent one is no longer in the store).
    fn states_to(&self, peer: &str) -> Vec<idfon_protocol::MessageEnvelope> {
        let mut waiting = Vec::new();
        for _ in 0..100 {
            waiting = self
                .store
                .lock()
                .unwrap()
                .operations
                .iter()
                .filter(|operation| operation.target.as_deref() == Some(peer))
                .filter_map(|operation| operation.outbound.clone())
                .filter(is_state)
                .collect();
            if waiting.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let state = self.store.lock().unwrap();
        let to_them = |envelope: &idfon_protocol::MessageEnvelope| {
            state.operations.iter().any(|operation| {
                operation.target.as_deref() == Some(peer)
                    && operation.message_id.as_deref() == Some(envelope.message_id.as_str())
            })
        };
        let mut all = self.fake.messages();
        all.retain(|envelope| is_state(envelope) && to_them(envelope));
        waiting.retain(|envelope| all.iter().all(|sent| sent.message_id != envelope.message_id));
        all.extend(waiting);
        all
    }

    /// A message for `to`, who is offline: the head of their queue is what is
    /// tried, so whatever comes after stays queued.
    fn keep_trying(&self, to: &idfon_core::IdentityKey) {
        let to = to.peer_id();
        self.rpc(
            "message.send",
            serde_json::json!({"to": to, "text": "hello", "idempotency_key": to, "durable": true}),
        );
    }

    fn peer(&self, id: &str) -> Option<serde_json::Value> {
        self.rpc("peer.list", serde_json::json!({}))["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["id"] == id && peer["identity"] == "default")
            .cloned()
    }

    fn grants(&self, peer: &str) -> Vec<(String, Option<String>)> {
        let state = self.store.lock().unwrap();
        state
            .grants
            .iter()
            .filter(|grant| grant.identity == "default" && grant.subject == peer && in_force(grant))
            .map(|grant| (grant.capability.as_str().to_owned(), grant.conversation.clone()))
            .collect()
    }

    pub(super) fn reload(&mut self) {
        let fresh = Store::load(&self.dir).unwrap();
        self.store = Arc::new(Mutex::new(fresh));
        room_calls::set_live_transport(&self.store, Arc::clone(&self.transport));
    }
}

impl Drop for Box {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A state as its JSON (on the wire it is base64).
fn plain(state: &GroupState) -> String {
    serde_json::to_string(state).unwrap()
}

/// What a sent envelope says, its state opened.
fn sent_plain(envelope: &idfon_protocol::MessageEnvelope) -> String {
    let idfon_protocol::MessageContent::Text { text } = &envelope.content;
    let mut bare = envelope.clone();
    bare.content = idfon_protocol::MessageContent::Text { text: String::new() };
    format!(
        "{} {}",
        serde_json::to_string(&bare).unwrap(),
        plain(&GroupState::decode(text).unwrap())
    )
}

fn is_state(envelope: &idfon_protocol::MessageEnvelope) -> bool {
    matches!(&envelope.content, idfon_protocol::MessageContent::Text { text } if GroupState::is_state(text))
}

fn retryable(response: &Response, code: ErrorCode) -> bool {
    matches!(&response.body, ResponseBody::Failure { error, .. } if error.code == code && error.retryable)
}

/// Someone added seconds ago writes before this device has heard: "try
/// again". Once a member's state names them
/// their messages are taken; once it takes them out, refused for good.
#[test]
fn someone_just_added_is_asked_to_try_again_and_one_taken_out_is_refused_for_good() {
    let ann = Box::new("group-just-added");
    let (bob, dee) = (ann.contact("Bob"), ann.contact("Dee"));
    let room = ann.group(&[&bob]);
    let early = ann.hears(&dee, "hello", Some(&room), None);
    assert!(retryable(&early, ErrorCode::Unauthorized), "{early:?}");

    let mut at_bob = ann.held(&room);
    at_bob.put_in(&bob.peer_id(), &dee.peer_id(), Card::default()).unwrap();
    assert_eq!(result_of(&ann.takes(&bob, &at_bob))["status"], "delivered");
    let now = ann.hears(&dee, "hello", Some(&room), None);
    assert_eq!(result_of(&now)["status"], "delivered");
    assert_eq!(events_of(&ann.store, "message.received").len(), 1);

    at_bob.take_out(&bob.peer_id(), &dee.peer_id());
    ann.takes(&bob, &at_bob);
    let late = ann.hears(&dee, "still here?", Some(&room), None);
    assert!(refused_with(&late, ErrorCode::CapabilityDenied), "{late:?}");
    assert_eq!(events_of(&ann.store, "message.received").len(), 1);
    // The removal reads "Bob removed Dee" by the names this device has.
    let updated = events_of(&ann.store, "room.updated");
    let last = updated.last().unwrap();
    assert_eq!(last["changes"][0]["kind"], "removed");
    assert_eq!(last["names"][bob.peer_id()], "Bob");
    assert_eq!(last["names"][dee.peer_id()], "Dee");
    assert_eq!(last["me"], ann.me());
}

/// A save cut short between a member's fact turning out and their rights
/// ending heals at the next start: the room, the grants and what waits to
/// be sent are what the facts say.
#[test]
fn after_a_restart_the_facts_the_grants_and_the_sends_agree() {
    let mut ann = Box::new("group-restart");
    let (bob, cy) = (ann.contact("Bob"), ann.contact("Cy"));
    let room = ann.group(&[&bob, &cy]);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Fail);
    ann.rpc(
        "room.send",
        serde_json::json!({"room": room, "text": "waiting", "idempotency_key": "w1", "durable": true}),
    );
    {
        // Only the fact is saved: the rest of the removal never ran.
        let mut state = ann.store.lock().unwrap();
        let me = groups::me(&state, "default");
        for mut record in state.groups.iter_mut() {
            record.state.take_out(&me, &bob.peer_id());
        }
        state.save(&state.data_dir).unwrap();
    }
    ann.reload();
    let state = ann.store.lock().unwrap();
    assert_eq!(state.rooms[0].members, [cy.peer_id()]);
    for capability in [
        idfon_protocol::Capability::MessageSend,
        idfon_protocol::Capability::MessageReceive,
    ] {
        assert!(
            !has_grant_for_conversation(&state, "default", &bob.peer_id(), &capability, Some(&room))
                || has_grant(&state, "default", &bob.peer_id(), &capability)
        );
        assert!(has_grant_for_conversation(
            &state,
            "default",
            &cy.peer_id(),
            &capability,
            Some(&room)
        ));
    }
    assert!(
        !state.grants.iter().any(|grant| grant.subject == bob.peer_id()
            && grant.conversation.as_deref() == Some(room.as_str())
            && in_force(grant)),
        "no grant for the group is left to who is out"
    );
    let waiting = |peer: &str| {
        state.operations.iter().any(|operation| {
            operation.target.as_deref() == Some(peer)
                && operation.status == idfon_protocol::OperationStatus::Queued
                && operation
                    .outbound
                    .as_ref()
                    .is_some_and(|envelope| matches!(&envelope.content, idfon_protocol::MessageContent::Text { text } if text == "waiting"))
        })
    };
    assert!(
        !waiting(&bob.peer_id()),
        "nothing of the chat still waits for who is out"
    );
    assert!(waiting(&cy.peer_id()), "a member's still does");
}

/// What this device's owner calls someone never goes into a group's state:
/// not at `room.create`, `room.add`, or when an old room is seeded. And a
/// state never renames a contact.
#[test]
fn a_private_nickname_never_enters_a_group_state() {
    let ann = Box::new("group-nicknames");
    ann.store.lock().unwrap().identities[0].name = "Ann".into();
    let (bob, cy) = (ann.contact("Bob landlord"), ann.contact("Cy plumber"));
    let room = ann.group(&[&bob]);
    ann.rpc("room.add", serde_json::json!({"room": room, "members": [cy.peer_id()]}));
    let seeded = random_room_id();
    {
        let mut state = ann.store.lock().unwrap();
        state.rooms.push(idfon_protocol::Room {
            id: seeded.clone(),
            identity: "default".into(),
            name: Some("Old".into()),
            members: vec![bob.peer_id(), cy.peer_id()],
            kind: "group".into(),
            icon: None,
            repo: None,
            policies: Default::default(),
            photo: None,
            me: None,
        });
        groups::startup(&mut state);
    }
    for id in [&room, &seeded] {
        let text = plain(&ann.held(id));
        assert!(!text.contains("landlord") && !text.contains("plumber"), "{text}");
        assert!(text.contains(&bob.peer_id()) && text.contains(&cy.peer_id()));
    }
    assert!(
        plain(&ann.held(&room)).contains("\"Ann\""),
        "its own name is its to give"
    );
    for envelope in ann.states_to(&bob.peer_id()) {
        let sent = sent_plain(&envelope);
        assert!(!sent.contains("landlord") && !sent.contains("plumber"));
    }
    // Bob's copy says what Cy calls himself: Ann's contact keeps her name.
    let mut at_bob = ann.held(&room);
    let said = Card {
        name: Some("Cyrus".into()),
        ..Card::default()
    };
    assert!(at_bob.restate_card(&cy.peer_id(), said));
    ann.takes(&bob, &at_bob);
    assert_eq!(
        ann.held(&room).people[&cy.peer_id()].card.name.as_deref(),
        Some("Cyrus")
    );
    assert_eq!(ann.peer(&cy.peer_id()).unwrap()["name"], "Cy plumber");
}

/// A ticket given with `room.add` goes on the envelope to the peer who
/// issued it, and nowhere else.
#[test]
fn a_ticket_goes_only_on_the_envelope_to_its_issuer() {
    let ann = Box::new("group-tickets");
    let (bob, agent) = (ann.contact("Bob"), ann.contact("Agent"));
    let room = ann.group(&[&bob]);
    // As the agent issued it to this identity.
    let ours = ann.store.lock().unwrap().identity_key("default").unwrap();
    let secret = idfon_core::TicketSpec::new("t-agent")
        .subject(ours.peer_id())
        .grant(idfon_protocol::Capability::MessageReceive)
        .expires_at("2999-01-01T00:00:00Z")
        .issue(&agent)
        .unwrap()
        .token();
    let secret = secret.as_str();
    let mut tickets = serde_json::Map::new();
    tickets.insert(agent.peer_id(), secret.into());
    ann.rpc(
        "room.add",
        serde_json::json!({"room": room, "members": [agent.peer_id()], "tickets": tickets}),
    );
    let to_agent = ann.states_to(&agent.peer_id());
    assert!(!to_agent.is_empty());
    for envelope in &to_agent {
        assert_eq!(envelope.capability_ticket.as_deref(), Some(secret));
    }
    for envelope in ann.states_to(&bob.peer_id()) {
        assert!(!sent_plain(&envelope).contains(secret));
    }
    assert!(!plain(&ann.held(&room)).contains(secret));
    let state = ann.store.lock().unwrap();
    for event in state.events.iter() {
        assert!(
            !serde_json::to_string(&event).unwrap().contains(secret),
            "{}",
            event.r#type
        );
    }
}

/// Two devices that can never agree (one refuses a fact stamped past its
/// ceiling) answer each other once, then go quiet, whatever keeps coming.
/// And a device that holds nothing is sent the state.
#[test]
fn copies_that_cannot_agree_go_quiet() {
    let ann = Box::new("group-quiet");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let before = ann.states_to(&bob.peer_id()).len();

    let empty = GroupState {
        id: room.clone(),
        ..GroupState::default()
    };
    ann.takes(&bob, &empty);
    assert_eq!(
        ann.states_to(&bob.peer_id()).len(),
        before + 1,
        "one that holds nothing is sent it"
    );

    let mut at_bob = ann.held(&room);
    at_bob.name.stamp.n = u64::MAX - 1;
    at_bob.name.stamp.by = bob.peer_id();
    at_bob.name.v = Some("From the far future".into());
    for _ in 0..5 {
        assert_eq!(result_of(&ann.takes(&bob, &at_bob))["status"], "delivered");
    }
    assert_eq!(
        ann.held(&room).name.v.as_deref(),
        Some("Crew"),
        "the fact past the ceiling is not taken"
    );
    assert_eq!(ann.states_to(&bob.peer_id()).len(), before + 2, "answered once");
    for _ in 0..5 {
        ann.hears(&bob, "hi", Some(&room), Some(at_bob.digest()));
    }
    assert_eq!(
        ann.states_to(&bob.peer_id()).len(),
        before + 2,
        "and not again for the same two copies"
    );
    // The answer may have been lost: a phone sleeps right after it writes.
    // An hour on, the next message brings one more, and one only.
    ann.store.lock().unwrap().run.group_sends.age(Duration::from_secs(3601));
    for _ in 0..5 {
        ann.hears(&bob, "hi", Some(&room), Some(at_bob.digest()));
    }
    assert_eq!(ann.states_to(&bob.peer_id()).len(), before + 3);
    // Someone not in the group gets no answer at all.
    let eve = ann.contact("Eve");
    ann.takes(&eve, &empty);
    assert!(ann.states_to(&eve.peer_id()).is_empty());
}

/// Every link to a group names its id: a contact who writes "into" it is
/// told to try again (they may have just been added) and learns nothing.
#[test]
fn knowing_a_groups_id_shows_nobody_who_is_in_it() {
    let ann = Box::new("group-outsider");
    let (bob, eve) = (ann.contact("Bob"), ann.contact("Eve"));
    let room = ann.group(&[&bob]);
    let answer = ann.hears(&eve, "hi", Some(&room), Some("0".into()));
    assert!(retryable(&answer, ErrorCode::Unauthorized), "{answer:?}");
    assert!(ann.states_to(&eve.peer_id()).is_empty());
}

/// Someone taken out who never heard goes on writing: they are told, with
/// their own fact and nothing else of the group.
#[test]
fn whoever_is_out_and_still_writes_is_told_so() {
    let ann = Box::new("group-told-out");
    let (bob, cy) = (ann.contact("Bob"), ann.contact("Cy"));
    let room = ann.group(&[&bob, &cy]);
    let theirs = ann.held(&room);
    ann.rpc(
        "room.remove",
        serde_json::json!({"room": room, "member": bob.peer_id()}),
    );
    let before = ann.states_to(&bob.peer_id()).len();
    let answer = ann.hears(&bob, "still here?", Some(&room), Some(theirs.digest()));
    assert!(refused_with(&answer, ErrorCode::CapabilityDenied));
    let told = ann.states_to(&bob.peer_id());
    assert_eq!(told.len(), before + 1);
    let idfon_protocol::MessageContent::Text { text } = &told.last().unwrap().content;
    let told = GroupState::decode(text).unwrap();
    assert!(told.is_out(&bob.peer_id()));
    assert_eq!(told.people.len(), 1, "his own fact only");
    // His device takes it from her, and lets the group go.
    let mut at_bob = theirs;
    at_bob.merge(&told, u64::MAX);
    assert!(at_bob.is_out(&bob.peer_id()) && at_bob.is_in(&cy.peer_id()));
}

/// A group this device is out of comes back only with a member's newer
/// state: not by the end of a change of its own that ran meanwhile, nor by
/// what another device of the same person still says.
#[test]
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response, as in groups::change"
)]
fn a_group_that_is_gone_is_not_made_again_from_an_old_copy() {
    let ann = Box::new("group-ghost");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let old = ann.store.lock().unwrap().rooms[0].clone();
    let request = Request {
        version: PROTOCOL_VERSION,
        id: "c1".into(),
        method: "room.update".into(),
        params: serde_json::json!({"room": room}),
    };
    let _entered = ann._runtime.enter();
    // Bob's removal of her is taken in while her rename is on its way.
    let mut taken = ann.held(&room);
    taken.take_out(&bob.peer_id(), &ann.me());
    let done = groups::change(
        &request,
        &ann.store,
        Some(&ann.transport),
        |state, identity, me, group| {
            for mut record in state.groups.iter_mut() {
                record.state = taken.clone();
            }
            assert!(groups::reconcile(state, identity, &group.id).left);
            Ok(group.set_name(me, Some("Too late".into())).unwrap())
        },
    );
    assert!(done.is_err());
    let mut state = ann.store.lock().unwrap();
    assert!(state.rooms.is_empty() && groups::held(&state, "default", &room).is_none());

    record_state_event(&mut state, "default", "room.created", serde_json::json!({"room": old}));
    let event = state.events.iter().next_back().unwrap().clone();
    apply_state_event(&mut state, &event).unwrap();
    assert!(state.rooms.is_empty() && groups::held(&state, "default", &room).is_none());
}

/// Blocked for every identity, contact or not: no request, no contact.
#[test]
fn a_blocked_stranger_makes_no_request() {
    let ann = Box::new("group-block-stranger");
    let eve = idfon_core::IdentityKey::generate();
    ann.rpc("peer.block", serde_json::json!({"peer_id": eve.peer_id()}));
    // A stranger's text is taken, a file isn't: hers get the same answers,
    // or they tell her of the block.
    let dan = idfon_core::IdentityKey::generate();
    for text in ["hello", "IDFON-FILE/1\nticket=x"] {
        let (blocked, other) = (ann.hears(&eve, text, None, None), ann.hears(&dan, text, None, None));
        assert_eq!(blocked.ok, other.ok, "{text}: {blocked:?}");
    }
    let theirs = |from| {
        (1..25)
            .map(|n| ann.hears(from, &format!("text {n}"), None, None).ok)
            .collect::<Vec<_>>()
    };
    let answers = theirs(&dan);
    assert_eq!((answers[0], answers[23]), (true, false), "a stranger's request is full");
    assert_eq!(theirs(&eve), answers);
    let requests = ann.rpc("request.list", serde_json::json!({}))["requests"].clone();
    assert_eq!(requests.as_array().unwrap().len(), 1);
    assert_eq!(requests[0]["peer_id"], dan.peer_id());
}

/// The daemon makes peers of a group's members by itself. That is not the
/// owner adding someone, and ends no block of theirs.
#[test]
fn a_blocked_person_added_to_a_group_stays_blocked() {
    let ann = Box::new("group-block-added");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let eve = idfon_core::IdentityKey::generate();
    ann.store.lock().unwrap().blocked_senders.push(BlockedSender {
        identity: "default".into(),
        peer_id: eve.peer_id(),
        blocked_at: "0".into(),
        name: None,
        dropped: 0,
    });
    let mut theirs = ann.held(&room);
    let endpoint = endpoint_of(&eve);
    let card = Card {
        endpoint_id: Some(endpoint.to_string()),
        endpoint_addr: Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()),
        ..Card::default()
    };
    theirs.put_in(&bob.peer_id(), &eve.peer_id(), card).unwrap();
    ann.takes(&bob, &theirs);
    let known = ann.peer(&eve.peer_id()).expect("a member is a peer");
    assert_eq!(known["blocked"], true);
}

/// Your other device learns who is known from groups only and whom you
/// removed; it is not told to forget someone this one let go, who may be a
/// contact there.
#[test]
fn what_your_other_device_hears_of_people_known_from_groups() {
    let ann = Box::new("group-sync");
    let (bob, eve) = (ann.contact("Bob"), idfon_core::IdentityKey::generate());
    let room = ann.group(&[&bob]);
    let add = |to: &Box, key: &idfon_core::IdentityKey, group_only: bool| {
        to.rpc(
            "peer.add",
            serde_json::json!({"id": key.peer_id(), "name": key.peer_id(), "group_only": group_only,
                "endpoint_id": endpoint_of(key).to_string()}),
        )
    };
    add(&ann, &eve, true);
    let last = |peer: &idfon_core::IdentityKey| {
        events_to_sync(&ann.store.lock().unwrap(), "default")
            .into_iter()
            .rfind(|event| event.data["peer"]["id"] == peer.peer_id())
            .unwrap()
    };
    let hears = |device: &Box, event: &idfon_protocol::Event| {
        apply_state_event(&mut device.store.lock().unwrap(), event).unwrap();
    };
    // Known from a group: so there too, unless a contact there.
    let (phone, tablet) = (Box::new("group-sync-phone"), Box::new("group-sync-tablet"));
    hears(&phone, &last(&eve));
    assert_eq!(phone.peer(&eve.peer_id()).unwrap()["group_only"], true);
    add(&tablet, &eve, false);
    hears(&tablet, &last(&eve));
    assert!(tablet.peer(&eve.peer_id()).unwrap().get("group_only").is_none());

    // Removed as a contact here, still in a group: gone from the contacts
    // there, with the rights a contact has.
    add(&phone, &bob, false);
    phone.rpc(
        "access.grant",
        serde_json::json!({"subject": bob.peer_id(), "capability": "message.receive"}),
    );
    ann.rpc("peer.remove", serde_json::json!({"ref": bob.peer_id()}));
    hears(&phone, &last(&bob));
    assert!(phone.peer(&bob.peer_id()).is_none(), "no group there holds him");
    assert!(phone.grants(&bob.peer_id()).is_empty());

    // Let go with the group: nothing says so to the other device.
    ann.rpc("room.leave", serde_json::json!({"room": room}));
    let mut state = ann.store.lock().unwrap();
    state.operations.retain(|_| false);
    groups::sweep(&mut state, "default");
    assert!(state.peers.iter().all(|peer| peer.id != bob.peer_id()));
    assert_eq!(state.events.iter().next_back().unwrap().r#type, "peer.removed");
    assert!(events_to_sync(&state, "default")
        .iter()
        .all(|event| event.r#type != "peer.removed"));
}

/// The owner's own `access.revoke` of everything outlives being marked: the
/// group gives no right back.
#[test]
fn marking_does_not_undo_a_revoke() {
    let ann = Box::new("group-revoked");
    let bob = ann.contact("Bob");
    ann.group(&[&bob]);
    ann.rpc(
        "access.revoke",
        serde_json::json!({"subject": bob.peer_id(), "capability": "message.receive"}),
    );
    ann.rpc("peer.mark_group_only", serde_json::json!({"peer_ids": [bob.peer_id()]}));
    let state = ann.store.lock().unwrap();
    let receives = state.grants.iter().any(|grant| {
        grant.subject == bob.peer_id()
            && grant.capability == idfon_protocol::Capability::MessageReceive
            && grant.revoked_at.is_none()
    });
    assert!(!receives);
}

/// The same for someone known from the group only, whose one grant is for that
/// group: its next change gave it back.
#[test]
fn a_group_change_does_not_undo_a_revoke_of_someone_known_from_it() {
    let ann = Box::new("group-revoked-stranger");
    let (bob, eve) = (ann.contact("Bob"), idfon_core::IdentityKey::generate());
    let room = ann.group(&[&bob]);
    let endpoint = endpoint_of(&eve);
    ann.rpc(
        "peer.add",
        serde_json::json!({"id": eve.peer_id(), "name": "Eve", "group_only": true,
            "endpoint_id": endpoint.to_string(),
            "endpoint_addr": serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()}),
    );
    ann.rpc(
        "room.add",
        serde_json::json!({"room": room, "members": [eve.peer_id()]}),
    );
    let may_write = || {
        has_grant_for_conversation(
            &ann.store.lock().unwrap(),
            "default",
            &eve.peer_id(),
            &idfon_protocol::Capability::MessageReceive,
            Some(&room),
        )
    };
    assert!(may_write());
    let right = serde_json::json!({"subject": eve.peer_id(), "capability": "message.receive"});
    ann.rpc("access.revoke", right.clone());
    assert!(!may_write());
    ann.rpc("room.update", serde_json::json!({"room": room, "name": "Next"}));
    assert!(!may_write(), "the group's next change gave it back");
    let response = ann.hears(&eve, "hello all", Some(&room), None);
    assert!(!response.ok, "{response:?}");
    // Given back by the owner, it counts again.
    ann.rpc("access.grant", right);
    assert!(may_write());
}

/// A state is kept to be sent, not as history: with a photo, every change
/// went into the store once more per member. A message stays.
#[test]
fn a_state_that_was_sent_is_not_kept() {
    let ann = Box::new("group-light");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    ann.rpc("room.update", serde_json::json!({"room": room, "name": "Next"}));
    ann.rpc(
        "message.send",
        serde_json::json!({"to": bob.peer_id(), "text": "hi", "idempotency_key": "hi", "durable": true}),
    );
    let sent = ann.states_to(&bob.peer_id()).len();
    assert!(sent > 0);
    let state = ann.store.lock().unwrap();
    let kept: Vec<_> = state
        .operations
        .iter()
        .filter_map(|operation| operation.outbound.clone())
        .collect();
    assert_eq!(kept.len(), 1, "the message");
    assert!(!is_state(&kept[0]));
}

/// What a later build says of a group outlasts a restart of this one, and
/// goes on to whoever this one adds.
#[test]
fn what_a_later_build_says_goes_on_to_whoever_is_added() {
    let mut ann = Box::new("group-later");
    let (bob, cat) = (ann.contact("Bob"), ann.contact("Cat"));
    let room = ann.group(&[&bob]);
    let mut theirs = ann.held(&room);
    let welcome = idfon_core::group::Fact {
        stamp: idfon_core::group::Stamp {
            n: theirs.max_count() + 1,
            by: bob.peer_id(),
        },
        v: "Hi".to_owned(),
    };
    theirs.more.insert("welcome".into(), welcome.clone());
    ann.takes(&bob, &theirs);
    ann.reload();
    ann.rpc(
        "room.add",
        serde_json::json!({"room": room, "members": [cat.peer_id()]}),
    );
    let told = ann.states_to(&cat.peer_id()).pop().unwrap();
    let idfon_protocol::MessageContent::Text { text } = &told.content;
    assert_eq!(GroupState::decode(text).unwrap().more["welcome"], welcome);
}

/// One contact can't use up every group this device can hold.
#[test]
fn one_person_adds_you_to_a_bounded_number_of_groups() {
    let ann = Box::new("group-many");
    let bob = ann.contact("Bob");
    let me = ann.me();
    for index in 0..=groups::MAX_GROUPS_BY_ONE {
        let mut theirs = GroupState {
            id: format!("r_{index:032x}"),
            ..GroupState::default()
        };
        theirs.put_in(&bob.peer_id(), &bob.peer_id(), Card::default()).unwrap();
        theirs.put_in(&bob.peer_id(), &me, Card::default()).unwrap();
        ann.takes(&bob, &theirs);
    }
    assert_eq!(ann.store.lock().unwrap().groups.len(), groups::MAX_GROUPS_BY_ONE);
}

/// Not named in the state is not taken out of it: a wrong own id would end
/// every group on the device at once.
#[test]
fn only_a_fact_that_says_out_ends_a_group() {
    let ann = Box::new("group-unnamed");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let (me, mut state) = (ann.me(), ann.store.lock().unwrap());
    for mut record in state.groups.iter_mut() {
        record.state.people.remove(&me);
    }
    assert!(!groups::reconcile(&mut state, "default", &room).left);
    assert!(state.rooms.iter().any(|held| held.id == room), "still here");
}

/// The policies of a group's calls are its members', whoever sets them, and
/// a call that runs follows a change at once. One this build doesn't know
/// is not set for the others.
#[test]
fn a_groups_calls_follow_the_policies_its_members_share() {
    let ann = Box::new("group-policies");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let call = |method: &str| {
        let answer = ann.rpc(method, serde_json::json!({"room": room, "ticket": "ilv1:ann"}));
        answer["call"]["call_id"].clone()
    };
    let set = |close: &str| {
        let policies = serde_json::json!({"room": room, "policies": {"close": close}});
        ann.rpc("room.update", policies)["room"]["policies"].clone()
    };
    let told = || {
        let state = ann.states_to(&bob.peer_id()).pop().unwrap();
        let idfon_protocol::MessageContent::Text { text } = state.content;
        GroupState::decode(&text).unwrap().policies()
    };
    assert_eq!(set("never"), serde_json::json!({"close": "never"}));
    assert_eq!(told(), [("close".into(), "never".into())].into());
    let open = call("room.call.join");
    call("room.call.leave");
    assert_eq!(call("room.call.status"), open, "open and empty");
    assert!(set("").is_null());
    assert!(told().is_empty());
    assert!(call("room.call.status").is_null(), "over");

    for unknown in [
        serde_json::json!({"later": "x"}),
        serde_json::json!({"close": "at-noon"}),
    ] {
        let update = serde_json::json!({"room": room, "policies": unknown});
        assert!(!ann.call("room.update", update).ok);
    }
}

/// One list, whichever way someone got on it.
#[test]
fn either_unblock_ends_every_block() {
    let ann = Box::new("group-unblock");
    let bob = ann.contact("Bob").peer_id();
    for method in ["peer.unblock", "request.unblock"] {
        ann.rpc("peer.block", serde_json::json!({"peer_id": bob}));
        assert_eq!(ann.rpc(method, serde_json::json!({"peer_id": bob}))["unblocked"], true);
        assert_eq!(
            ann.rpc("peer.blocked", serde_json::json!({}))["blocked"],
            serde_json::json!([])
        );
    }
}

/// Adding someone you blocked makes them a contact like any other: heard,
/// written to, and off the list. A group's member stays blocked.
#[test]
fn adding_someone_ends_their_block() {
    let ann = Box::new("group-add-blocked");
    let bob = ann.contact("Bob");
    let add = |group_only: bool| {
        ann.rpc(
            "peer.add",
            serde_json::json!({"id": bob.peer_id(), "name": "Bob", "group_only": group_only,
                "endpoint_id": endpoint_of(&bob).to_string()}),
        )
    };
    ann.rpc("peer.remove", serde_json::json!({"ref": bob.peer_id()}));
    ann.rpc("peer.block", serde_json::json!({"peer_id": bob.peer_id()}));
    add(true);
    assert_eq!(ann.peer(&bob.peer_id()).unwrap()["blocked"], true);
    add(false);
    assert_eq!(
        ann.rpc("peer.blocked", serde_json::json!({}))["blocked"],
        serde_json::json!([])
    );
    assert!(
        !events_of(&ann.store, "peer.unblocked").is_empty(),
        "the app hears of it"
    );
}

/// For someone offline only the newest state of a group waits, and one too
/// large to send fails the change before anything is saved.
#[test]
fn only_the_newest_state_waits_and_one_too_large_changes_nothing() {
    let ann = Box::new("group-newest");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Fail);
    ann.keep_trying(&bob);
    for name in ["One", "Two", "Three"] {
        ann.rpc("room.update", serde_json::json!({"room": room, "name": name}));
    }
    let queued = {
        let state = ann.store.lock().unwrap();
        state
            .operations
            .iter()
            .filter(|operation| operation.status == idfon_protocol::OperationStatus::Queued)
            .filter_map(|operation| operation.outbound.clone())
            .filter_map(|envelope| {
                let idfon_protocol::MessageContent::Text { text } = envelope.content;
                GroupState::decode(&text)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(queued.len(), 1, "one state waits");
    assert_eq!(queued[0].name.v.as_deref(), Some("Three"));

    let digest = ann.held(&room).digest();
    let huge = "A".repeat(idfon_core::group::MAX_PHOTO_BYTES + 1);
    let refused = ann.call("room.photo.set", serde_json::json!({"room": room, "photo": huge}));
    assert!(refused_with(&refused, ErrorCode::InvalidRequest), "{refused:?}");
    assert_eq!(ann.held(&room).digest(), digest);
}

/// `group_only`: asked for with `peer.add`, ended by a plain `peer.add`;
/// removing a contact who is in one of your groups leaves them known from
/// that group, with its grants alone.
#[test]
fn known_from_a_group_only_and_back() {
    let ann = Box::new("group-only-flag");
    let link = idfon_core::IdentityKey::generate();
    let add = |key: &idfon_core::IdentityKey, name: &str, group_only: bool| {
        ann.rpc(
            "peer.add",
            serde_json::json!({"id": key.peer_id(), "name": name, "group_only": group_only,
                "endpoint_id": endpoint_of(key).to_string()}),
        )
    };
    add(&link, "Inviter", true);
    assert_eq!(ann.peer(&link.peer_id()).unwrap()["group_only"], true);
    add(&link, "Inviter", false);
    assert!(
        ann.peer(&link.peer_id()).unwrap().get("group_only").is_none(),
        "a plain add: a contact"
    );
    add(&link, "Inviter", true);
    assert!(
        ann.peer(&link.peer_id()).unwrap().get("group_only").is_none(),
        "nothing changes for a contact"
    );

    let (bob, cy) = (ann.contact("Bob"), ann.contact("Cy"));
    let room = ann.group(&[&bob]);
    ann.rpc("peer.remove", serde_json::json!({"ref": bob.peer_id()}));
    assert_eq!(ann.peer(&bob.peer_id()).unwrap()["group_only"], true);
    let grants = ann.grants(&bob.peer_id());
    assert_eq!(grants.len(), 2, "{grants:?}");
    assert!(grants
        .iter()
        .all(|(_, conversation)| conversation.as_deref() == Some(room.as_str())));
    let updated = events_of(&ann.store, "peer.updated");
    assert_eq!(updated.last().unwrap()["peer"]["group_only"], true);
    // In the group he is still written to and heard.
    assert_eq!(
        result_of(&ann.hears(&bob, "hi", Some(&room), None))["status"],
        "delivered"
    );
    // Taken out of his last group, his record goes too.
    ann.rpc(
        "room.remove",
        serde_json::json!({"room": room, "member": bob.peer_id()}),
    );
    // (Once the state that tells him has left; seen at the next change.)
    for attempt in 0..200 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        ann.rpc(
            "room.update",
            serde_json::json!({"room": room, "name": format!("Crew {attempt}")}),
        );
        if ann.peer(&bob.peer_id()).is_none() {
            break;
        }
    }
    assert!(ann.peer(&bob.peer_id()).is_none());
    // In no group, a contact is removed as before.
    ann.rpc("peer.remove", serde_json::json!({"ref": cy.peer_id()}));
    assert!(ann.peer(&cy.peer_id()).is_none());
}

/// `peer.mark_group_only`, at the update: every listed peer of that
/// identity is marked, in a group or not, loses the unscoped grants, is
/// still there after a restart, and is a contact again with `peer.add`.
/// One identity's record of a person is not another's.
#[test]
fn marking_at_the_update_hides_and_never_deletes() {
    let mut ann = Box::new("group-mark");
    let (old, bob) = (ann.contact("Old member"), ann.contact("Bob"));
    // Bob is also known on the anonymous card, in a group there.
    let room = random_room_id();
    ann.rpc(
        "peer.add",
        serde_json::json!({"id": bob.peer_id(), "name": "Bob", "identity": "anonymous",
            "endpoint_id": endpoint_of(&bob).to_string()}),
    );
    ann.rpc(
        "room.create",
        serde_json::json!({"id": room, "identity": "anonymous", "kind": "group", "members": [bob.peer_id()]}),
    );
    let there = format!("{}@anonymous", bob.peer_id());
    let marked = ann.rpc(
        "peer.mark_group_only",
        serde_json::json!({"peer_ids": [old.peer_id(), there, "nobody"]}),
    )["marked"]
        .clone();
    assert_eq!(marked, serde_json::json!([old.peer_id(), there]));
    assert_eq!(ann.peer(&old.peer_id()).unwrap()["group_only"], true);
    assert!(ann.grants(&old.peer_id()).is_empty(), "no contact rights");
    assert!(
        ann.peer(&bob.peer_id()).unwrap().get("group_only").is_none(),
        "the contact is untouched"
    );
    assert_eq!(ann.grants(&bob.peer_id()).len(), 2);
    ann.rpc(
        "room.remove",
        serde_json::json!({"room": room, "identity": "anonymous", "member": bob.peer_id()}),
    );
    assert!(
        ann.peer(&bob.peer_id()).is_some(),
        "the contact stays when the other card's group lets him go"
    );
    assert_eq!(ann.grants(&bob.peer_id()).len(), 2);

    ann.reload();
    assert_eq!(
        ann.peer(&old.peer_id()).unwrap()["group_only"],
        true,
        "still there, still hidden"
    );
    ann.rpc(
        "peer.add",
        serde_json::json!({"id": old.peer_id(), "name": "Old member", "endpoint_id": endpoint_of(&old).to_string()}),
    );
    assert!(ann.peer(&old.peer_id()).unwrap().get("group_only").is_none());
}

/// Leaving tells the others although the room is gone here at once, and
/// says which sends do.
#[test]
fn leaving_returns_the_sends_that_tell_the_others() {
    let ann = Box::new("group-leave");
    let (bob, cy) = (ann.contact("Bob"), ann.contact("Cy"));
    let room = ann.group(&[&bob, &cy]);
    let left = ann.rpc("room.leave", serde_json::json!({"room": room}));
    assert_eq!(left["removed"], true);
    let ids: Vec<String> = serde_json::from_value(left["operation_ids"].clone()).unwrap();
    assert_eq!(ids.len(), 2);
    let told: Vec<_> = [&bob, &cy].map(|member| ann.states_to(&member.peer_id())).concat();
    let state = ann.store.lock().unwrap();
    assert!(state.rooms.is_empty() && state.groups.is_empty());
    let me = groups::me(&state, "default");
    for id in &ids {
        let operation = state
            .operations
            .iter()
            .find(|operation| operation.operation_id == *id)
            .unwrap();
        let envelope = told
            .iter()
            .find(|envelope| Some(&envelope.message_id) == operation.message_id.as_ref());
        let idfon_protocol::MessageContent::Text { text } = &envelope.unwrap().content;
        assert!(GroupState::decode(text).unwrap().is_out(&me));
    }
    drop(state);
    let event = events_of(&ann.store, "room.left").pop().unwrap();
    assert_eq!(
        (event["reason"].as_str(), event["me"].as_str()),
        (Some("left"), Some(me.as_str()))
    );
    // What still comes in the group is refused, and they hear again why.
    let late = ann.hears(&bob, "anyone?", Some(&room), None);
    assert!(refused_with(&late, ErrorCode::CapabilityDenied), "{late:?}");
}

/// `room.expect`: the join request (a 1:1 message) may go out to the
/// inviter, their state brings the group, nothing else of theirs comes in,
/// and the permission ends with the expectation.
#[test]
fn expecting_a_group_lets_the_request_out_and_only_the_state_in() {
    let ann = Box::new("group-expect");
    let inviter = idfon_core::IdentityKey::generate();
    let endpoint = endpoint_of(&inviter);
    ann.rpc(
        "peer.add",
        serde_json::json!({"id": inviter.peer_id(), "name": "Inviter", "group_only": true,
            "endpoint_id": endpoint.to_string(),
            "endpoint_addr": serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()}),
    );
    let ask = |key: &str| {
        ann.call(
            "message.send",
            serde_json::json!({"to": inviter.peer_id(), "text": "IDFON-JOIN/1", "idempotency_key": key}),
        )
    };
    assert!(!ask("j0").ok, "no right to write to them yet");
    let room = random_room_id();
    ann.rpc(
        "room.expect",
        serde_json::json!({"room": room, "from": inviter.peer_id()}),
    );
    assert!(ask("j1").ok);
    let theirs = ann.hears(&inviter, "hello", None, None);
    assert_ne!(
        theirs.ok.then(|| result_of(&theirs)["status"].clone()),
        Some("delivered".into()),
        "their 1:1 messages are a stranger's still"
    );

    let me = ann.me();
    let mut group = GroupState {
        id: room.clone(),
        ..GroupState::default()
    };
    group
        .put_in(&inviter.peer_id(), &inviter.peer_id(), Card::default())
        .unwrap();
    group.put_in(&inviter.peer_id(), &me, Card::default()).unwrap();
    assert_eq!(result_of(&ann.takes(&inviter, &group))["status"], "delivered");
    assert!(ann.held(&room).is_in(&me));
    let created = events_of(&ann.store, "room.created").pop().unwrap();
    assert_eq!(created["changes"][0]["kind"], "added");
    assert_eq!(created["names"][inviter.peer_id()], "Inviter");
    assert!(!ask("j2").ok, "used: the permission is gone");
    assert!(ann.store.lock().unwrap().expected_groups.is_empty());

    // One that runs out ends the same way.
    let other = random_room_id();
    ann.rpc(
        "room.expect",
        serde_json::json!({"room": other, "from": inviter.peer_id()}),
    );
    assert!(ask("j3").ok);
    {
        let mut state = ann.store.lock().unwrap();
        state.expected_groups.clear();
        let stale: groups::ExpectedGroup = serde_json::from_value(
            serde_json::json!({"identity": "default", "room": other, "from": inviter.peer_id(), "until": 1}),
        )
        .unwrap();
        state.expected_groups.push(stale);
        groups::expire_expected(&mut state);
    }
    assert!(!ask("j4").ok);
    // A state nobody asked for, from someone who is no contact: not taken.
    let mut unasked = group.clone();
    unasked.id = random_room_id();
    ann.takes(&inviter, &unasked);
    assert!(groups::held(&ann.store.lock().unwrap(), "default", &unasked.id).is_none());
}

/// The block list holds for contacts: what they write is taken and
/// dropped, nothing 1:1 goes to them, and it takes an account id only.
#[test]
fn a_blocked_contact_is_not_heard_and_not_written_to() {
    let ann = Box::new("group-block");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    assert!(
        !ann.call("peer.block", serde_json::json!({"peer_id": "Bob"})).ok,
        "a name is not an account id"
    );
    ann.rpc(
        "peer.block",
        serde_json::json!({"peer_id": bob.peer_id(), "name": "Bob"}),
    );
    assert_eq!(ann.peer(&bob.peer_id()).unwrap()["blocked"], true);
    assert_eq!(
        ann.rpc("peer.blocked", serde_json::json!({}))["blocked"][0]["name"],
        "Bob"
    );
    for conversation in [None, Some(room.as_str())] {
        let response = ann.hears(&bob, "hello", conversation, None);
        assert_eq!(result_of(&response)["status"], "delivered", "they can't tell");
    }
    assert!(events_of(&ann.store, "message.received").is_empty());
    let out = ann.call(
        "message.send",
        serde_json::json!({"to": bob.peer_id(), "text": "hi", "idempotency_key": "b1"}),
    );
    assert!(refused_with(&out, ErrorCode::CapabilityDenied));
    assert!(!events_of(&ann.store, "peer.blocked").is_empty());
    ann.rpc("peer.unblock", serde_json::json!({"peer_id": bob.peer_id()}));
    assert_eq!(result_of(&ann.hears(&bob, "hello", None, None))["status"], "delivered");
    assert_eq!(events_of(&ann.store, "message.received").len(), 1);
}

/// A merge with hundreds of changes makes several events, none past the
/// cap, and what syncs to this identity's other devices carries no names.
#[test]
fn a_large_merge_makes_bounded_events_and_names_stay_on_the_device() {
    let ann = Box::new("group-events");
    let bob = ann.contact("Bob landlord");
    let room = ann.group(&[&bob]);
    let mut at_bob = ann.held(&room);
    for index in 0..200 {
        at_bob
            .put_in(&bob.peer_id(), &format!("member-{index:03}"), Card::default())
            .unwrap();
    }
    ann.takes(&bob, &at_bob);
    let updated = events_of(&ann.store, "room.updated");
    let sizes: Vec<usize> = updated
        .iter()
        .map(|event| event["changes"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes.iter().sum::<usize>(), 200);
    assert!(sizes.iter().all(|size| *size <= 64), "{sizes:?}");
    assert!(updated
        .iter()
        .all(|event| event["names"][bob.peer_id()] == "Bob landlord"));
    let state = ann.store.lock().unwrap();
    let synced: Vec<_> = events_to_sync(&state, "default")
        .into_iter()
        .filter(|event| event.r#type == "room.created")
        .collect();
    assert_eq!(synced.len(), 1);
    assert!(synced[0].data.get("names").is_none());
}

/// An open room is no group: no state, no members' gate, and its events
/// say `me` too.
#[test]
fn an_open_room_gets_no_membership_gate() {
    let ann = Box::new("group-open-room");
    let (bob, dee) = (ann.contact("Bob"), ann.contact("Dee"));
    ann.rpc(
        "room.create",
        serde_json::json!({"id": "crew", "name": "Crew", "members": [bob.peer_id()]}),
    );
    assert!(ann.store.lock().unwrap().groups.is_empty());
    let outside = ann.hears(&dee, "hello", Some("crew"), None);
    assert_eq!(result_of(&outside)["status"], "delivered", "as before");
    assert_eq!(events_of(&ann.store, "room.created")[0]["me"], ann.me());
    ann.rpc("room.update", serde_json::json!({"room": "crew", "members": []}));
    assert_eq!(events_of(&ann.store, "room.updated")[0]["me"], ann.me());
    ann.rpc("room.leave", serde_json::json!({"room": "crew"}));
    assert_eq!(events_of(&ann.store, "room.left")[0]["me"], ann.me());
}

/// Two people in Ann's group who don't know each other meet through its
/// state: each gets the other's card, as someone known from the group
/// only, and they can write to each other in it.
#[test]
fn members_who_are_not_contacts_meet_through_the_groups_state() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let (ann, bob, cy) = (
        IntroNode::new("group-ann"),
        IntroNode::new("group-bob"),
        IntroNode::new("group-cy"),
    );
    let nodes = [&ann, &bob, &cy];
    for node in nodes {
        room_calls::set_live_transport(&node.store, Arc::clone(&node.transport));
    }
    for (one, other, name) in [
        (&ann, &bob, "Bob"),
        (&ann, &cy, "Cy"),
        (&bob, &ann, "Ann"),
        (&cy, &ann, "Ann"),
    ] {
        one.know(other, name);
        for capability in ["message.send", "message.receive"] {
            one.rpc(
                "access.grant",
                serde_json::json!({"subject": other.peer_id, "capability": capability}),
            );
        }
    }
    // Everything sent goes where it is addressed, until nothing is, or waits
    // to be (on a busy computer a send takes longer than any silence).
    let waits = |node: &IntroNode| {
        let state = node.store.lock().unwrap();
        groups::sends_wait(&state)
            || state
                .operations
                .iter()
                .any(|operation| groups::pending(&operation.status))
    };
    let carry = || {
        let mut quiet = 0;
        let started = std::time::Instant::now();
        while quiet < 15 {
            let mut moved = started.elapsed() < Duration::from_secs(30) && nodes.into_iter().any(waits);
            for from in nodes {
                for (target, envelope) in from.fake.take_sent_to() {
                    let Some(to) = nodes.iter().find(|node| node.endpoint == target) else {
                        continue;
                    };
                    let mut params = serde_json::to_value(&envelope).unwrap();
                    params["identity"] = "default".into();
                    params[REMOTE_ID_PARAM] = from.endpoint.clone().into();
                    let _ = to.call("message.receive", params);
                    moved = true;
                }
            }
            quiet = if moved { 0 } else { quiet + 1 };
            runtime.block_on(tokio::time::sleep(std::time::Duration::from_millis(20)));
        }
    };
    let room = random_room_id();
    ann.rpc(
        "room.create",
        serde_json::json!({"id": room, "name": "Crew", "kind": "group", "members": [bob.peer_id, cy.peer_id]}),
    );
    carry();
    let digest = |node: &IntroNode| {
        groups::held(&node.store.lock().unwrap(), "default", &room)
            .expect("holds the group")
            .digest()
    };
    assert_eq!(digest(&ann), digest(&bob));
    assert_eq!(digest(&ann), digest(&cy));
    for (node, met) in [(&bob, &cy), (&cy, &bob)] {
        let state = node.store.lock().unwrap();
        assert!(
            groups::is_group_only(&state, "default", &met.peer_id),
            "known from the group only"
        );
        let record = state.peers.iter().find(|peer| peer.id == met.peer_id).unwrap();
        let theirs = met.store.lock().unwrap().identities[0].name.clone();
        assert_eq!(record.name, theirs, "by the name they gave themselves");
        assert_eq!(record.endpoint_id.as_deref(), Some(met.endpoint.as_str()));
    }
    bob.rpc(
        "room.send",
        serde_json::json!({"room": room, "text": "hello", "idempotency_key": "k", "durable": true}),
    );
    carry();
    assert_eq!(
        events_of(&cy.store, "message.received").len(),
        1,
        "Cy hears Bob in the group"
    );

    // Ann takes Bob out: his device lets go, Cy's forgets him.
    ann.rpc("room.remove", serde_json::json!({"room": room, "member": bob.peer_id}));
    carry();
    assert!(bob.store.lock().unwrap().rooms.is_empty());
    let left = events_of(&bob.store, "room.left").pop().unwrap();
    assert_eq!(
        (left["reason"].as_str(), left["by"].as_str()),
        (Some("removed"), Some(ann.peer_id.as_str()))
    );
    assert_eq!(left["names"][&ann.peer_id], "Ann");
    assert_eq!(digest(&ann), digest(&cy));
    assert!(!cy.store.lock().unwrap().peers.iter().any(|peer| peer.id == bob.peer_id));
}

/// States kept for members who are offline are bounded, a group at a time: a
/// contact that made groups of unreachable people had this device keep a copy
/// for each of them, tens of megabytes a group. Past the bound nobody loses
/// what only this device can bring them: someone just added gets enough of
/// the group to be in it, what waited already still waits, and who is out is
/// told.
#[test]
fn states_waiting_for_people_who_are_offline_are_bounded() {
    let ann = Box::new("group-waiting");
    let (cys, bob) = (Box::new("group-waiting-cy"), ann.contact("Bob"));
    let cy = cys.key();
    ann.befriend(&cy, "Cy");
    cys.befriend(&ann.key(), "Ann");
    let (first, second) = (ann.group(&[&bob]), ann.group(&[&bob]));
    assert_eq!(ann.states_to(&bob.peer_id()).len(), 2);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Fail);
    ann.keep_trying(&bob);
    ann.keep_trying(&cy);
    // The states of `room` that wait for `to`.
    let waiting = |room: &str, to: &idfon_core::IdentityKey| -> Vec<GroupState> {
        let state = ann.store.lock().unwrap();
        let to = to.peer_id();
        let states = state.operations.iter().filter(|operation| {
            operation.durable
                && operation.status == idfon_protocol::OperationStatus::Queued
                && operation.target.as_deref() == Some(to.as_str())
        });
        states
            .filter_map(|operation| operation.outbound.as_ref())
            .filter(|outbound| is_state(outbound) && outbound.conversation.as_deref() == Some(room))
            .map(|outbound| {
                let idfon_protocol::MessageContent::Text { text } = &outbound.content;
                GroupState::decode(text).expect("a state")
            })
            .collect()
    };
    // Their names (None: one that says none).
    let waits = |room: &str, to: &idfon_core::IdentityKey| -> Vec<Option<String>> {
        waiting(room, to).into_iter().map(|state| state.name.v).collect()
    };
    let named = |name: &str| vec![Some(name.to_owned())];
    let rename = |room: &str, name: &str| {
        ann.rpc("room.update", serde_json::json!({"room": room, "name": name}));
    };
    rename(&first, "Rowing");
    assert_eq!(waits(&first, &bob), named("Rowing"));
    // `count` states of the largest size wait for others in `room`.
    let fill = |room: &str, count: usize| {
        let mut state = ann.store.lock().unwrap();
        let states = |operation: &&idfon_protocol::Operation| operation.outbound.as_ref().is_some_and(is_state);
        let mut waiting = state.operations.iter().find(states).expect("one waits").clone();
        waiting.target = Some("someone".into());
        let outbound = waiting.outbound.as_mut().expect("it waits");
        outbound.conversation = Some(room.to_owned());
        let payload = "x".repeat(idfon_core::group::MAX_TEXT_BYTES - 32);
        let text = format!("{}\npayload={payload}", idfon_core::group::HEADER);
        outbound.content = idfon_protocol::MessageContent::Text { text };
        for _ in 0..count {
            waiting.operation_id = format!("op_other_{}", state.operations.len());
            state.operations.push(waiting.clone());
        }
    };

    // One group's people take only its own share.
    fill(&first, 8);
    rename(&first, "Sculling");
    assert_eq!(
        waits(&first, &bob),
        named("Rowing"),
        "no room for the newer; the older stays"
    );
    rename(&second, "Sailing");
    assert_eq!(waits(&second, &bob), named("Sailing"));

    // Nor do all of them together take what a change must bring.
    fill(&random_room_id(), 64);
    rename(&second, "Surfing");
    assert_eq!(waits(&second, &bob), named("Sailing"));
    for room in [&first, &second] {
        // Asked for again and again, they are no more to keep.
        for _ in 0..4 {
            ann.rpc("room.add", serde_json::json!({"room": room, "members": [cy.peer_id()]}));
        }
        assert_eq!(waits(room, &cy).len(), 2);
    }
    let invite = waiting(&first, &cy).remove(0);
    assert_eq!(invite.name.v.as_deref(), Some("Sculling"));
    assert!(!invite.people.contains_key(&bob.peer_id()), "a small one");
    // Someone taken out is told, and so is a leaving.
    ann.rpc(
        "room.remove",
        serde_json::json!({"room": second, "member": bob.peer_id()}),
    );
    assert_eq!(waits(&second, &bob), [Some("Sailing".to_owned()), None]);
    assert!(waiting(&second, &bob).remove(1).is_out(&bob.peer_id()));
    ann.rpc("room.leave", serde_json::json!({"room": second}));
    assert_eq!(waits(&second, &cy), [Some("Surfing".to_owned()), None]);
    assert!(waiting(&second, &cy).remove(1).is_out(&ann.me()));

    // Cy is back: in the group, and the rest follows from their answer.
    ann.fake.set_mode(idfon_core::transport::FakeMode::Deliver);
    let text_of = |envelope: &idfon_protocol::MessageEnvelope| {
        let idfon_protocol::MessageContent::Text { text } = &envelope.content;
        text.clone()
    };
    cys.takes(&ann.key(), &invite);
    for answer in cys.states_to(&ann.me()) {
        ann.hears(&cy, &text_of(&answer), Some(&first), None);
    }
    for state in ann.states_to(&cy.peer_id()) {
        cys.hears(&ann.key(), &text_of(&state), state.conversation.as_deref(), None);
    }
    assert_eq!(cys.held(&first), ann.held(&first));
    assert!(cys.held(&first).is_in(&bob.peer_id()));
}

/// The people one identity knows from groups alone are bounded: each is a
/// peer and its grants, looked through with every message.
#[test]
fn people_known_from_groups_only_are_bounded() {
    let ann = Box::new("group-crowd");
    let bob = ann.contact("Bob");
    {
        let mut state = ann.store.lock().unwrap();
        state.group_peers = (1..groups::MAX_GROUP_PEERS)
            .map(|index| ("default".to_owned(), format!("{index:064x}")))
            .collect();
    }
    let room = ann.group(&[&bob]);
    let mut state = ann.held(&room);
    let newcomers = [[21; 32], [22; 32]].map(idfon_core::IdentityKey::from_bytes);
    for key in &newcomers {
        let endpoint = endpoint_of(key);
        let card = Card {
            endpoint_id: Some(endpoint.to_string()),
            endpoint_addr: Some(serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap()),
            ..Card::default()
        };
        state.put_in(&bob.peer_id(), &key.peer_id(), card).unwrap();
    }
    ann.takes(&bob, &state);
    let known = newcomers
        .iter()
        .filter(|key| ann.peer(&key.peer_id()).is_some())
        .count();
    assert_eq!(known, 1, "room for one more");
    assert_eq!(ann.held(&room).members().count(), 4, "all of them are in the group");
}

/// "Started a call", opened after the call: this side slept through its end,
/// or never heard of it, so its members are asked. One still listed who
/// doesn't answer isn't in it either.
#[test]
fn whether_a_call_still_runs_is_asked_of_its_members() {
    let ann = Box::new("call-check");
    let (bob, cy) = (ann.contact("Bob"), ann.contact("Cy"));
    let room = ann.group(&[&bob, &cy]);
    for member in [&bob, &cy] {
        ann.states_to(&member.peer_id());
    }
    let seq = std::cell::Cell::new(0);
    let says = |who: &idfon_core::IdentityKey, action: &str, asked: Option<u64>| {
        seq.set(seq.get() + 1);
        let mut control = format!(
            "IDFON-LIVE/1\naction={action}\nroom={room}\ncall_id=c1\ninc=1\nseq={}\nticket=t",
            seq.get()
        );
        if let Some(asked) = asked {
            control += &format!("\nasked={asked}");
        }
        assert!(ann.hears(who, &control, Some(&room), None).ok);
    };
    let ask = || {
        let (store, transport) = (Arc::clone(&ann.store), Arc::clone(&ann.transport));
        let request = Request {
            version: PROTOCOL_VERSION,
            id: "check".into(),
            method: "room.call.check".into(),
            params: serde_json::json!({"room": room}),
        };
        ann._runtime
            .spawn(async move { handle_request(request, &store, Some(&transport)).await.unwrap() })
    };
    let running = |answer: tokio::task::JoinHandle<Vec<u8>>| {
        let response: Response = serde_json::from_slice(&ann._runtime.block_on(answer).unwrap()).unwrap();
        assert!(response.ok, "{response:?}");
        result_of(&response)["running"].clone()
    };
    // What the check answers when `then` happens once both were asked, given
    // the question's number.
    let check = |then: &dyn Fn(Option<u64>)| {
        ann.fake.take_sent_to();
        let answer = ask();
        std::thread::sleep(Duration::from_millis(200));
        let sent = ann.fake.take_sent_to().into_iter().map(|(_, envelope)| envelope);
        let asked: Vec<u64> = sent
            .filter_map(|envelope| {
                let idfon_protocol::MessageContent::Text { text } = &envelope.content;
                let control = idfon_protocol::room_call::RoomCallControl::decode(text)?;
                (control.action == idfon_protocol::room_call::RoomCallAction::Ask).then_some(control.seq)
            })
            .collect();
        assert_eq!(asked.len(), 2, "both are asked");
        then(Some(asked[0]));
        running(answer)
    };
    let members = || {
        let call = ann.rpc("room.call.status", serde_json::json!({"room": room}))["call"].clone();
        call["members"].as_array().map_or(0, Vec::len)
    };

    // Never heard of it.
    assert_eq!(check(&|_| {}), serde_json::Value::Null, "nobody answers");
    assert_eq!(
        room_calls::owed_count(&ann.store.lock().unwrap()),
        0,
        "a question is not owed"
    );
    assert_eq!(
        check(&|it| says(&bob, "leave", it)),
        false,
        "Bob isn't in it, Cy doesn't answer"
    );
    let runs = check(&|it| {
        says(&bob, "leave", it);
        says(&cy, "join", it);
    });
    assert_eq!((runs, members()), (true.into(), 1), "Cy is");

    // Cy left while this side slept: what they said before comes first.
    let runs = check(&|it| {
        says(&cy, "join", None);
        std::thread::sleep(Duration::from_millis(100));
        says(&cy, "leave", it);
        says(&bob, "leave", it);
    });
    assert_eq!((runs, members()), (false.into(), 0), "an old join is no answer");

    // Cy's idfon is gone: still listed, until the question goes unanswered.
    says(&cy, "join", None);
    assert_eq!(members(), 1);
    assert_eq!((check(&|_| {}), members()), (serde_json::Value::Null, 0));
    says(&cy, "join", None);
    assert_eq!(members(), 1, "back once heard");

    let open = serde_json::json!({"room": room, "policies": {"close": "never"}});
    ann.rpc("room.update", open);
    assert_eq!(running(ask()), true, "one that stays open is never over");
}

/// A call begun while a member's phone sleeps: the controls to them fail,
/// and the "started a call" message, which waits for them, woke it. It
/// opened the group and saw no call, because the join was not sent again
/// before the next announcement. What they missed goes again as soon as they
/// are heard from: that you are in the call, or that you left it.
#[test]
fn a_member_who_missed_a_call_control_gets_it_once_heard_from() {
    let ann = Box::new("call-asleep");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    ann.states_to(&bob.peer_id());
    ann.fake.take_sent_to();
    let controls = || -> Vec<String> {
        let sent = ann.fake.take_sent_to().into_iter().map(|(_, envelope)| envelope);
        sent.filter(is_time_bound_envelope)
            .map(|envelope| {
                let idfon_protocol::MessageContent::Text { text } = envelope.content;
                text.lines()
                    .find_map(|line| line.strip_prefix("action="))
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    // Bob's phone tells us it is awake, as its app does when a push wakes it.
    let hear = || {
        let _entered = ann._runtime.enter();
        let until = room_calls::last_owed(&ann.store);
        room_calls::heard(&ann.store, &ann.transport, "default", &bob.peer_id(), until);
    };
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..500 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{what}");
    };
    let owed = || room_calls::owed_count(&ann.store.lock().unwrap());

    // Asleep: a dial that goes nowhere holds its try open.
    ann.fake.set_mode(idfon_core::transport::FakeMode::Stall);
    let tries = ann.fake.attempts();
    ann.rpc("room.call.join", serde_json::json!({"room": room, "ticket": "t"}));
    wait("the join is tried", &|| ann.fake.attempts() > tries);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Deliver);
    hear();
    wait("the join arrives", &|| owed() == 0);
    assert_eq!(controls(), ["join"]);
    hear();
    std::thread::sleep(Duration::from_millis(100));
    assert!(controls().is_empty(), "once");
    // Later they may have started anew, and a restart forgets the call.
    room_calls::arrived_earlier(&mut ann.store.lock().unwrap(), 31_000);
    hear();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(controls(), ["join"]);

    // Asleep again: they would go on seeing a call that is over.
    ann.fake.set_mode(idfon_core::transport::FakeMode::Stall);
    let tries = ann.fake.attempts();
    ann.rpc("room.call.leave", serde_json::json!({"room": room}));
    wait("the leave is tried", &|| ann.fake.attempts() > tries);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Deliver);
    // Blocked, they are told nothing.
    ann.rpc("peer.block", serde_json::json!({"peer_id": bob.peer_id()}));
    hear();
    std::thread::sleep(Duration::from_millis(100));
    assert!(controls().is_empty(), "nothing to someone blocked");
    ann.store.lock().unwrap().blocked_senders.clear();
    hear();
    wait("the leave arrives", &|| owed() == 0);
    assert_eq!(controls(), ["leave"]);
}
