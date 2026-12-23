//! Groups as the daemon holds them (`groups.rs`, docs/protocol.md "Groups").

use idfon_core::group::{Card, GroupState};

use super::*;

/// A daemon with a transport, in a runtime (a group change sends).
struct Box {
    _runtime: tokio::runtime::Runtime,
    dir: PathBuf,
    store: Arc<Mutex<Store>>,
    fake: FakeTransport,
    transport: Arc<TransportMode>,
}

impl Box {
    fn new(name: &str) -> Self {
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

    fn call(&self, method: &str, params: serde_json::Value) -> Response {
        let _entered = self._runtime.enter();
        let request = Request {
            version: PROTOCOL_VERSION,
            id: method.into(),
            method: method.into(),
            params,
        };
        dispatch_with_transport(request, &self.store, Some(&self.transport))
    }

    fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let response = self.call(method, params);
        assert!(response.ok, "{method}: {response:?}");
        result_of(&response)
    }

    /// A contact: a peer we may write to and take messages from.
    fn contact(&self, name: &str) -> idfon_core::IdentityKey {
        let key = idfon_core::IdentityKey::generate();
        let endpoint = endpoint_of(&key);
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
        key
    }

    fn group(&self, members: &[&idfon_core::IdentityKey]) -> String {
        let room = random_room_id();
        let members: Vec<String> = members.iter().map(|key| key.peer_id()).collect();
        self.rpc(
            "room.create",
            serde_json::json!({"id": room, "name": "Crew", "kind": "group", "members": members}),
        );
        room
    }

    fn held(&self, room: &str) -> GroupState {
        groups::held(&self.store.lock().unwrap(), "default", room)
            .cloned()
            .expect("the group is held")
    }

    fn me(&self) -> String {
        groups::me(&self.store.lock().unwrap(), "default")
    }

    /// `text` from `from` in `room`, with their copy's digest when given.
    fn hears(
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

    fn takes(&self, from: &idfon_core::IdentityKey, state: &GroupState) -> Response {
        self.hears(from, &state.encode().unwrap(), Some(&state.id), None)
    }

    /// The group states sent or waiting to be sent to `peer`.
    fn states_to(&self, peer: &str) -> Vec<idfon_protocol::MessageEnvelope> {
        let state = self.store.lock().unwrap();
        state
            .operations
            .iter()
            .filter(|operation| operation.target.as_deref() == Some(peer))
            .filter_map(|operation| operation.outbound.clone())
            .filter(|envelope| matches!(&envelope.content, idfon_protocol::MessageContent::Text { text } if GroupState::is_state(text)))
            .collect()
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

    fn reload(&mut self) {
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

fn retryable(response: &Response, code: ErrorCode) -> bool {
    matches!(&response.body, ResponseBody::Failure { error, .. } if error.code == code && error.retryable)
}

/// Someone added seconds ago writes before this device has heard: "try
/// again", and they are sent this copy. Once a member's state names them
/// their messages are taken; once it takes them out, refused for good.
#[test]
fn someone_just_added_is_asked_to_try_again_and_one_taken_out_is_refused_for_good() {
    let ann = Box::new("group-just-added");
    let (bob, dee) = (ann.contact("Bob"), ann.contact("Dee"));
    let room = ann.group(&[&bob]);
    let early = ann.hears(&dee, "hello", Some(&room), None);
    assert!(retryable(&early, ErrorCode::Unauthorized), "{early:?}");
    assert_eq!(ann.states_to(&dee.peer_id()).len(), 1, "and gets this copy");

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
            call_auto_close: None,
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
    // A stranger to the group gets no answer at all.
    let eve = ann.contact("Eve");
    ann.takes(&eve, &empty);
    assert_eq!(
        ann.states_to(&eve.peer_id()).len(),
        1,
        "only the copy sent with \"try again\""
    );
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

/// A setting of this device alone is not sent to anyone, and the event it
/// makes has the new value.
#[test]
fn a_local_setting_is_nobody_elses_news() {
    let ann = Box::new("group-local-setting");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    let before = ann.states_to(&bob.peer_id()).len();
    ann.rpc(
        "room.update",
        serde_json::json!({"room": room, "call_auto_close": false}),
    );
    assert_eq!(ann.states_to(&bob.peer_id()).len(), before);
    let state = ann.store.lock().unwrap();
    let event = state
        .events
        .iter()
        .rfind(|event| event.r#type == "room.updated")
        .unwrap();
    assert_eq!(event.data["room"]["call_auto_close"], false);
    assert_eq!(event.data["changes"], serde_json::json!([]));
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

/// For someone offline only the newest state of a group waits, and one too
/// large to send fails the change before anything is saved.
#[test]
fn only_the_newest_state_waits_and_one_too_large_changes_nothing() {
    let ann = Box::new("group-newest");
    let bob = ann.contact("Bob");
    let room = ann.group(&[&bob]);
    ann.fake.set_mode(idfon_core::transport::FakeMode::Fail);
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
    let state = ann.store.lock().unwrap();
    assert!(state.rooms.is_empty() && state.groups.is_empty());
    let me = groups::me(&state, "default");
    for id in &ids {
        let operation = state
            .operations
            .iter()
            .find(|operation| operation.operation_id == *id)
            .unwrap();
        let idfon_protocol::MessageContent::Text { text } = &operation.outbound.as_ref().unwrap().content;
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
    // Everything sent goes where it is addressed, until nothing is.
    let carry = || {
        let mut quiet = 0;
        while quiet < 15 {
            let mut moved = false;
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
