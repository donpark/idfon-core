//! Groups: a room whose members all hold the same state
//! (docs/protocol.md "Groups", `idfon_core::group`).
//!
//! The daemon owns a group: it reads and sends `IDFON-GROUP/2`, merges,
//! keeps the room, the members' peer records and their grants in step with
//! the state, and asks the state who may write in the group. The apps ask
//! for changes (`room.add`, `room.remove`, …) and read events.

use idfon_core::group::{self, Card, Change, Details, Fact, GroupState, Person};
use idfon_protocol::policy;

use super::*;

/// Groups one daemon holds, over all identities; a state for one more is
/// not taken.
const MAX_GROUPS: usize = 1024;
/// Of those, the ones with any one person in them that a state may bring.
pub(super) const MAX_GROUPS_BY_ONE: usize = 128;
/// Groups remembered as left, the newest.
const MAX_LEFT: usize = 256;
/// Joins waited for per identity (`room.expect`), and for how long.
const MAX_EXPECTED: usize = 32;
const EXPECT_SECS: u64 = 7 * 24 * 3600;
/// A state sent to heal (an answer to a digest, to someone not in the group
/// yet, to a state that still lists this device): one per peer and group in
/// this long.
const HEAL_EVERY: Duration = Duration::from_secs(60);
/// The same two copies are answered again only after this long. Not never:
/// the answer may not have arrived (a phone sleeps right after it writes),
/// and nothing else would bring the two together.
const HEAL_SAME_EVERY: Duration = Duration::from_secs(3600);
/// Members made peers from one state's cards in one go.
const MAX_ADDS: usize = 64;
/// People one identity knows from its groups only. Cards name whoever their
/// sender likes, and each person is a peer and two grants, looked through
/// with every message; past it nobody more is made a peer.
pub(super) const MAX_GROUP_PEERS: usize = 4096;
/// What the states of one group may take while they wait for people who are
/// offline, and those of all groups together. A group's people are whoever
/// its members say, so one group can't spend the others' share. Past either,
/// news is tried once and not kept, and an older state that waits stays: the
/// digests on the next message between the two bring the rest. What only
/// this device can bring waits whatever is there ([`Wait::Always`]), short.
const MAX_WAITING_GROUP_BYTES: usize = 4 * 1024 * 1024;
const MAX_WAITING_STATE_BYTES: usize = 32 * 1024 * 1024;
/// What a waiting state takes besides its text, about.
const WAITING_OVERHEAD: usize = 2 * 1024;
/// Tickets kept for states (`room.add`'s `tickets`).
const MAX_TICKETS: usize = 2048;
/// Changes one event carries; a merge with more makes several events.
const MAX_EVENT_CHANGES: usize = 64;
const MAX_BLOCKED: usize = 4096;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct GroupRecord {
    pub(super) identity: String,
    pub(super) state: GroupState,
    /// `state.digest()`, kept: it goes on every message in the group.
    #[serde(default)]
    pub(super) digest: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct LeftGroup {
    identity: String,
    room: String,
    fact: Person,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ExpectedGroup {
    identity: String,
    room: String,
    from: String,
    until: u64,
}

/// A state waiting to be sent ([`flush`]).
#[derive(Debug, Clone)]
struct Outgoing {
    identity: String,
    room: String,
    to: String,
    /// Shared: a state goes to every member.
    text: Arc<str>,
    /// What goes instead when there is no room for `text` to wait: that
    /// they are out, or this device, and nothing else; or enough of the
    /// group to be in it.
    short: Option<Arc<str>>,
    wait: Wait,
}

/// Whether a state waits for someone who is offline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// A healing state: tried once, and asked for again by the digests.
    No,
    /// News for someone who holds the group: while there is room
    /// ([`MAX_WAITING_GROUP_BYTES`]).
    IfRoom,
    /// A change made here that nobody else may bring them: they were added
    /// (no copy, so no digest that asks for one) or taken out, or this
    /// device left.
    Always,
}

/// What this run remembers of sends: nothing remote grows it past
/// [`Sends::MAX`].
#[derive(Debug, Default)]
pub(super) struct Sends {
    queue: Vec<Outgoing>,
    /// identity|room|peer: when a healing state last went, and the digests
    /// (ours, theirs) it answered. The same pair waits [`HEAL_SAME_EVERY`]:
    /// two devices that can't agree go quiet, and only a chat message
    /// between them starts it again.
    // carried-state: scope=launch, ends=cleared whole past MAX entries; dropped with the run
    healed: HashMap<String, (std::time::Instant, String, String)>,
    /// Tests: no once-a-minute wait between healing states.
    #[cfg(test)]
    pub(super) no_wait: bool,
}

impl Sends {
    const MAX: usize = 4096;

    /// As if every healing state went `by` earlier.
    #[cfg(test)]
    pub(super) fn age(&mut self, by: Duration) {
        for (at, ..) in self.healed.values_mut() {
            *at = at.checked_sub(by).expect("the clock has run that long");
        }
    }
}

pub(super) fn is_group_id(id: &str) -> bool {
    names_a_group(Some(id))
}

fn ceiling() -> u64 {
    group::ceiling(now_secs())
}

pub(super) fn held<'a>(state: &'a Store, identity: &str, room: &str) -> Option<&'a GroupState> {
    state
        .groups
        .iter()
        .find(|record| record.identity == identity && record.state.id == room)
        .map(|record| &record.state)
}

/// The digest that goes on a message in `conversation`, if it is a group
/// this identity holds.
pub(super) fn digest_for(state: &Store, identity: &str, conversation: Option<&str>) -> Option<String> {
    let room = conversation.filter(|room| is_group_id(room))?;
    state
        .groups
        .iter()
        .find(|record| record.identity == identity && record.state.id == room)
        .map(|record| record.digest.clone())
}

/// Whether this identity left (or was taken out of) the group here.
pub(super) fn has_left(state: &Store, identity: &str, room: &str) -> bool {
    state
        .left_groups
        .iter()
        .any(|left| left.identity == identity && left.room == room)
}

fn put(state: &mut Store, identity: &str, group: GroupState) {
    let digest = group.digest();
    for mut record in state.groups.iter_mut() {
        if record.identity == identity && record.state.id == group.id {
            if record.state != group {
                record.state = group;
                record.digest = digest;
            }
            return;
        }
    }
    state.groups.push(GroupRecord {
        identity: identity.into(),
        state: group,
        digest,
    });
}

/// This identity's account id: how a group names it.
pub(super) fn me(state: &Store, identity: &str) -> String {
    room_calls::self_peer(state, identity)
}

pub(super) fn is_group_only(state: &Store, identity: &str, peer: &str) -> bool {
    state.group_peers.iter().any(|(of, id)| of == identity && id == peer)
}

/// Sets or clears it for that one identity's record of the peer.
pub(super) fn set_group_only(state: &mut Store, identity: &str, peer: &str, group_only: bool) {
    state.group_peers.retain(|(of, id)| !(of == identity && id == peer));
    if group_only {
        state.group_peers.push((identity.into(), peer.into()));
    }
}

/// Whether `peer` is in a group this identity holds.
pub(super) fn in_a_group(state: &Store, identity: &str, peer: &str) -> bool {
    state
        .groups
        .iter()
        .any(|record| record.identity == identity && record.state.is_in(peer))
}

/// Blocked by `identity`, or by every identity (`peer.block`).
pub(super) fn is_blocked(state: &Store, identity: &str, peer: &str) -> bool {
    state
        .blocked_senders
        .iter()
        .any(|blocked| blocked.is_of(identity, peer))
}

/// How to reach a peer, for a group's state. Never a name: `Peer.name` is
/// what this device's owner calls them, and only they say what they are
/// called (their own device restates its card).
fn card_of(state: &Store, identity: &str, peer: &str) -> Card {
    state
        .peers
        .iter()
        .find(|item| item.identity == identity && item.id == peer)
        .map(|peer| Card {
            n: 0,
            name: None,
            endpoint_id: peer.endpoint_id.clone(),
            endpoint_addr: peer.endpoint_addr.clone(),
            device_set: peer.device_set.clone(),
        })
        .unwrap_or_default()
}

/// This identity's own card. Without a transport the address is unknown.
fn my_card(state: &Store, transport: Option<&Arc<TransportMode>>, identity: &str) -> Card {
    let ticket = contact_ticket_value(state, transport, identity, false);
    let own = state.identities.iter().find(|item| item.id == identity);
    Card {
        n: 0,
        name: own.map(|own| own.name.clone()).filter(|name| !name.is_empty()),
        endpoint_id: ticket.as_ref().map(|ticket| ticket.endpoint_id.clone()),
        endpoint_addr: ticket.map(|ticket| ticket.endpoint_addr),
        device_set: own.and_then(|own| own.device_set.clone()),
    }
}

/// Says this identity's card again in `group` when it never did, or its
/// name, device or devices changed (the address alone is not worth a send
/// to everyone).
fn restate_me(state: &Store, transport: Option<&Arc<TransportMode>>, identity: &str, group: &mut GroupState) -> bool {
    let me = me(state, identity);
    let Some(said) = group.people.get(&me).map(|person| person.card.clone()) else {
        return false;
    };
    let mut card = my_card(state, transport, identity);
    if card.endpoint_id.is_none() {
        card.endpoint_id.clone_from(&said.endpoint_id);
        card.endpoint_addr.clone_from(&said.endpoint_addr);
    }
    let same = said.name == card.name && said.endpoint_id == card.endpoint_id && said.device_set == card.device_set;
    if same && (said.n > 0 || (card.name.is_none() && card.endpoint_id.is_none())) {
        return false;
    }
    group.restate_card(&me, card)
}

/// A group room from before group state gets one: facts at count 0, which
/// any real change passes, and which agree with another device's after one
/// exchange. No names: see [`card_of`].
pub(super) fn ensure(state: &mut Store, identity: &str, room: &str) {
    if !is_group_id(room) || held(state, identity, room).is_some() || state.groups.len() >= MAX_GROUPS {
        return;
    }
    let Some(found) = state
        .rooms
        .iter()
        .find(|item| item.identity == identity && item.id == room)
        .cloned()
    else {
        return;
    };
    let me = me(state, identity);
    let mut members: Vec<(String, Card)> = found
        .members
        .iter()
        .map(|member| (member.clone(), card_of(state, identity, member)))
        .collect();
    members.push((me, Card::default()));
    let details = Details {
        kind: found.kind.clone(),
        icon: found.icon.clone(),
        repo: found.repo.clone(),
    };
    put(
        state,
        identity,
        GroupState::seeded(room, found.name.clone(), details, members),
    );
}

fn seed_all(state: &mut Store) {
    let rooms: Vec<(String, String)> = state
        .rooms
        .iter()
        .filter(|room| is_group_id(&room.id))
        .map(|room| (room.identity.clone(), room.id.clone()))
        .collect();
    for (identity, room) in &rooms {
        ensure(state, identity, room);
    }
}

/// At load: every group room has a state, and the rooms and grants are as
/// the states say (a save cut short between two of them heals here).
pub(super) fn startup(state: &mut Store) {
    seed_all(state);
    let groups: Vec<(String, String)> = state
        .groups
        .iter()
        .map(|record| (record.identity.clone(), record.state.id.clone()))
        .collect();
    for (identity, room) in groups {
        reconcile(state, &identity, &room);
    }
}

fn photo_tag(photo: &str) -> Option<String> {
    (!photo.is_empty()).then(|| hex::encode(&blake3::hash(photo.as_bytes()).as_bytes()[..8]))
}

/// What [`reconcile`] found.
#[derive(Debug, Default)]
pub(super) struct Reconciled {
    /// This identity is out of the group: it is gone from here.
    pub(super) left: bool,
    pub(super) members_changed: bool,
    /// Members with an address and no peer record yet ([`add_missing`]).
    missing: Vec<(String, Card)>,
}

const MESSAGING: [idfon_protocol::Capability; 2] = [
    idfon_protocol::Capability::MessageSend,
    idfon_protocol::Capability::MessageReceive,
];

/// Whether a group state is still to be sent to someone.
pub(super) fn sends_wait(state: &Store) -> bool {
    !state.run.group_sends.queue.is_empty()
}

pub(super) fn pending(status: &idfon_protocol::OperationStatus) -> bool {
    !matches!(
        status,
        idfon_protocol::OperationStatus::Delivered
            | idfon_protocol::OperationStatus::Failed
            | idfon_protocol::OperationStatus::Expired
            | idfon_protocol::OperationStatus::Cancelled
    )
}

fn is_state_envelope(envelope: &idfon_protocol::MessageEnvelope) -> bool {
    matches!(&envelope.content, idfon_protocol::MessageContent::Text { text } if GroupState::is_state(text))
}

/// A group's state, once its send has ended, is kept by the group alone:
/// with the send too, every change of a group stored its photo once more per
/// member.
pub(super) fn drop_sent_state(operation: &mut idfon_protocol::Operation) {
    if operation.outbound.as_ref().is_some_and(is_state_envelope) {
        operation.outbound = None;
    }
}

/// Cancels what waits in `room_id` for anyone `gone` says is out, a state
/// apart (theirs tells them so).
fn cancel_sends(state: &mut Store, identity: &str, room_id: &str, gone: impl Fn(&str) -> bool) {
    let stamp = now();
    for mut operation in state.operations.iter_mut() {
        let stale = operation.identity == identity
            && pending(&operation.status)
            && operation.target.as_deref().is_some_and(&gone)
            && operation.outbound.as_ref().is_some_and(|outbound| {
                outbound.conversation.as_deref() == Some(room_id) && !is_state_envelope(outbound)
            });
        if stale {
            operation.status = idfon_protocol::OperationStatus::Cancelled;
            operation.updated_at.clone_from(&stamp);
        }
    }
}

/// Makes the room, the grants and the group's call what the state says.
/// Under the store lock, with the change itself: a member's fact turning
/// out and the end of their rights are one save.
pub(super) fn reconcile(state: &mut Store, identity: &str, room_id: &str) -> Reconciled {
    let Some(group) = held(state, identity, room_id).cloned() else {
        return Reconciled::default();
    };
    let me = me(state, identity);
    if !group.is_in(&me) {
        // Only a fact that says so ends a group. Not being named is no such
        // fact: a wrong own id would drop every group at once, for good.
        if !group.is_out(&me) {
            tracing::warn!(target: "idfon.daemon", room = %room_id, "this identity is not named in the group's state; left as it is");
            return Reconciled::default();
        }
        let fact = group.people.get(&me).cloned();
        leave_here(state, identity, room_id, &me, fact);
        return Reconciled {
            left: true,
            ..Reconciled::default()
        };
    }
    let members: Vec<String> = group.members().filter(|id| **id != me).cloned().collect();
    let details = &group.details.v;
    let kind = if details.kind.is_empty() {
        "group".to_owned()
    } else {
        details.kind.clone()
    };
    let photo = photo_tag(&group.photo.v);
    let mut members_changed = false;
    let mut policies_changed = false;
    let policies = group.policies();
    match state
        .rooms
        .iter_mut()
        .find(|room| room.identity == identity && room.id == room_id)
    {
        Some(room) => {
            members_changed = room.members != members;
            policies_changed = room.policies != policies;
            room.name.clone_from(&group.name.v);
            room.kind = kind;
            room.icon.clone_from(&details.icon);
            room.repo.clone_from(&details.repo);
            room.members.clone_from(&members);
            room.policies = policies;
            room.photo = photo;
            room.me = Some(me.clone());
        }
        None => state.rooms.push(idfon_protocol::Room {
            id: room_id.into(),
            identity: identity.into(),
            name: group.name.v.clone(),
            members: members.clone(),
            kind,
            icon: details.icon.clone(),
            repo: details.repo.clone(),
            policies,
            photo,
            me: Some(me.clone()),
        }),
    }
    // Rights follow the state. Whoever is not in keeps no grant for the
    // group: marked revoked, not dropped, so a later send to them makes no
    // new one (`send_message`).
    let stamp = now();
    for mut grant in state.grants.iter_mut() {
        let scoped = grant.identity == identity && grant.conversation.as_deref() == Some(room_id);
        if scoped && MESSAGING.contains(&grant.capability) && grant.revoked_at.is_none() && !group.is_in(&grant.subject)
        {
            grant.revoked_at = Some(stamp.clone());
        }
    }
    let mut missing = Vec::new();
    let known_here = state.group_peers.iter().filter(|(of, _)| of == identity).count();
    let most = MAX_ADDS.min(MAX_GROUP_PEERS.saturating_sub(known_here));
    for member in &members {
        let known = state
            .peers
            .iter()
            .any(|peer| peer.identity == identity && peer.id == *member);
        if !known {
            let card = group
                .people
                .get(member)
                .map(|person| person.card.clone())
                .unwrap_or_default();
            if card.endpoint_id.is_some() && card.endpoint_addr.is_some() && missing.len() < most {
                missing.push((member.clone(), card));
            }
            continue;
        }
        for capability in MESSAGING {
            if has_grant_for_conversation(state, identity, member, &capability, Some(room_id)) {
                continue;
            }
            // Never over the owner's own `access.revoke` of everything.
            let owner_revoked = state.grants.iter().any(|grant| {
                grant.identity == identity
                    && grant.subject == *member
                    && grant.capability == capability
                    && grant.conversation.is_none()
                    && grant.revoked_at.is_some()
            });
            if owner_revoked {
                continue;
            }
            let was = state.grants.iter_mut().find(|grant| {
                grant.identity == identity
                    && grant.subject == *member
                    && grant.capability == capability
                    && grant.conversation.as_deref() == Some(room_id)
            });
            match was {
                Some(mut grant) => grant.revoked_at = None,
                None => state.grants.push(idfon_protocol::CapabilityGrant {
                    capability,
                    identity: identity.into(),
                    subject: member.clone(),
                    conversation: Some(room_id.into()),
                    active_at: "0".into(),
                    expires_at: None,
                    revision: 1,
                    revoked_at: None,
                    ticket_id: None,
                }),
            }
        }
    }
    cancel_sends(state, identity, room_id, |target| !group.is_in(target));
    if members_changed || policies_changed {
        if let Some(room) = state
            .rooms
            .iter()
            .find(|room| room.identity == identity && room.id == room_id)
            .cloned()
        {
            room_calls::room_changed(state, &room);
        }
    }
    sweep(state, identity);
    Reconciled {
        left: false,
        members_changed,
        missing,
    }
}

/// This identity is out of `room_id`: the room, its call, the state and
/// every grant for it go; the fact it went out by stays.
fn leave_here(state: &mut Store, identity: &str, room_id: &str, me: &str, fact: Option<Person>) {
    room_calls::leave_room(state, identity, room_id);
    state
        .rooms
        .retain(|room| !(room.identity == identity && room.id == room_id));
    state
        .groups
        .retain(|record| !(record.identity == identity && record.state.id == room_id));
    let stamp = now();
    for mut grant in state.grants.iter_mut() {
        if grant.identity == identity && grant.conversation.as_deref() == Some(room_id) && grant.revoked_at.is_none() {
            grant.revoked_at = Some(stamp.clone());
        }
    }
    cancel_sends(state, identity, room_id, |_| true);
    end_expectation(state, identity, room_id);
    state
        .left_groups
        .retain(|left| !(left.identity == identity && left.room == room_id));
    let by = fact
        .as_ref()
        .map_or_else(|| me.to_owned(), |fact| fact.stamp.by.clone());
    if let Some(fact) = fact {
        state.left_groups.push(LeftGroup {
            identity: identity.into(),
            room: room_id.into(),
            fact,
        });
        if state.left_groups.len() > MAX_LEFT {
            let excess = state.left_groups.len() - MAX_LEFT;
            state.left_groups.drain(..excess);
        }
    }
    let key = format!("{identity}:{room_id}");
    // Dropped: its reader stops.
    drop(state.run.gossip.remove(&key));
    let reason = if by == me { "left" } else { "removed" };
    let names = names_of(state, identity, me, [by.as_str()]);
    record_state_event(
        state,
        identity,
        "room.left",
        serde_json::json!({
            "room": room_id, "identity": identity, "me": me, "by": by, "reason": reason, "names": names,
        }),
    );
    sweep(state, identity);
}

/// Drops this identity's record of anyone known from groups only whom a
/// group let in and then let go (a revoked grant for a group, none in
/// force), who is in none of its groups any more, once nothing waits to be
/// sent to them. Someone only marked (`peer.mark_group_only`) or added by
/// link has no such grant and stays.
pub(super) fn sweep(state: &mut Store, identity: &str) {
    // One pass over each collection, not one per person: a group may name
    // hundreds, and this runs with every state.
    let mut in_effect: HashSet<&str> = HashSet::new();
    let mut ended: HashSet<&str> = HashSet::new();
    for grant in state.grants.iter().filter(|grant| grant.identity == identity) {
        if in_force(grant) {
            in_effect.insert(&grant.subject);
        } else if grant.revoked_at.is_some() && grant.conversation.is_some() {
            ended.insert(&grant.subject);
        }
    }
    let waiting: HashSet<&str> = state
        .operations
        .iter()
        .filter(|operation| operation.identity == identity && pending(&operation.status))
        .filter_map(|operation| operation.target.as_deref())
        .collect();
    let let_go: Vec<String> = state
        .group_peers
        .iter()
        .filter(|(of, peer)| of == identity && ended.contains(peer.as_str()) && !in_effect.contains(peer.as_str()))
        .filter(|(_, peer)| !waiting.contains(peer.as_str()) && !in_a_group(state, identity, peer))
        .filter(|(_, peer)| {
            !state
                .expected_groups
                .iter()
                .any(|expected| expected.identity == identity && expected.from == *peer)
        })
        .map(|(_, peer)| peer.clone())
        .collect();
    for peer in &let_go {
        set_group_only(state, identity, peer, false);
        let Some(index) = state
            .peers
            .iter()
            .position(|item| item.identity == identity && item.id == *peer)
        else {
            continue;
        };
        let removed = state.peers.remove(index);
        drop_grants(state, identity, peer);
        state
            .group_tickets
            .retain(|(of, id, _)| !(of == identity && id == peer));
        // The other devices of this account let go by themselves, and there
        // this may be a contact.
        let event = serde_json::json!({"peer": removed, "this_device": true});
        record_state_event(state, identity, "peer.removed", event);
    }
}

fn end_expectation(state: &mut Store, identity: &str, room: &str) {
    let ended: Vec<ExpectedGroup> = state
        .expected_groups
        .iter()
        .filter(|expected| expected.identity == identity && expected.room == room)
        .cloned()
        .collect();
    state
        .expected_groups
        .retain(|expected| !(expected.identity == identity && expected.room == room));
    for expected in ended {
        end_expected_grants(state, &expected);
    }
}

/// Marks the grant `room.expect` made, so only that one ends with it.
const EXPECT_GRANT: &str = "room.expect";

/// What `room.expect` gave ends with it: the 1:1 send grant it made (one
/// they have for another reason stays), and the group's grants unless the
/// group came (then they are a member's).
fn end_expected_grants(state: &mut Store, expected: &ExpectedGroup) {
    let still = state
        .expected_groups
        .iter()
        .any(|other| other.identity == expected.identity && other.from == expected.from);
    if !still {
        state.grants.retain(|grant| {
            !(grant.identity == expected.identity
                && grant.subject == expected.from
                && grant.ticket_id.as_deref() == Some(EXPECT_GRANT))
        });
    }
    if held(state, &expected.identity, &expected.room).is_none() {
        let stamp = now();
        for mut grant in state.grants.iter_mut() {
            if grant.identity == expected.identity
                && grant.subject == expected.from
                && grant.conversation.as_deref() == Some(expected.room.as_str())
                && grant.revoked_at.is_none()
            {
                grant.revoked_at = Some(stamp.clone());
            }
        }
    }
}

pub(super) fn expire_expected(state: &mut Store) {
    let now = now_secs();
    let ended: Vec<ExpectedGroup> = state
        .expected_groups
        .iter()
        .filter(|expected| expected.until <= now)
        .cloned()
        .collect();
    if ended.is_empty() {
        return;
    }
    state.expected_groups.retain(|expected| expected.until > now);
    for expected in ended {
        end_expected_grants(state, &expected);
    }
}

fn expects(state: &Store, identity: &str, room: &str, from: &str) -> bool {
    let now = now_secs();
    state.expected_groups.iter().any(|expected| {
        expected.identity == identity && expected.room == room && expected.from == from && expected.until > now
    })
}

/// What this identity's owner calls each of `ids` it has a record of,
/// except itself: for local events only. Never into a group's state or
/// anything else that leaves the device.
fn names_of<'a>(
    state: &Store,
    identity: &str,
    me: &str,
    ids: impl IntoIterator<Item = &'a str>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut names = serde_json::Map::new();
    for id in ids {
        if id == me || names.contains_key(id) {
            continue;
        }
        if let Some(peer) = state
            .peers
            .iter()
            .find(|peer| peer.identity == identity && peer.id == id)
        {
            names.insert(id.into(), peer.name.clone().into());
        }
    }
    names
}

/// The names for `changes`' events ([`names_of`]): read before a save that
/// may drop someone they name.
fn change_names(state: &Store, identity: &str, changes: &[Change]) -> serde_json::Map<String, serde_json::Value> {
    let me = me(state, identity);
    let ids = changes.iter().flat_map(|change| match change {
        Change::Added { member, by } | Change::Removed { member, by } => vec![member.as_str(), by.as_str()],
        Change::Left { member } => vec![member.as_str()],
        Change::Renamed { by, .. } | Change::Details { by } | Change::Photo { by, .. } | Change::Policy { by, .. } => {
            vec![by.as_str()]
        }
    });
    names_of(state, identity, &me, ids)
}

/// One event per [`MAX_EVENT_CHANGES`] changes (at least one event).
fn emit(
    state: &mut Store,
    identity: &str,
    event: &str,
    room_id: &str,
    changes: &[Change],
    names: &serde_json::Map<String, serde_json::Value>,
) {
    let Some(room) = state
        .rooms
        .iter()
        .find(|room| room.identity == identity && room.id == room_id)
        .cloned()
    else {
        return;
    };
    let me = me(state, identity);
    let mut chunks: Vec<&[Change]> = changes.chunks(MAX_EVENT_CHANGES).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    for chunk in chunks {
        let named: serde_json::Map<String, serde_json::Value> = serde_json::to_value(chunk)
            .ok()
            .map(|value| value.to_string())
            .map(|text| {
                names
                    .iter()
                    .filter(|(id, _)| text.contains(id.as_str()))
                    .map(|(id, name)| (id.clone(), name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        record_state_event(
            state,
            identity,
            event,
            serde_json::json!({"room": room, "me": me, "changes": chunk, "names": named}),
        );
    }
}

// MARK: - Sending

/// Queues `text` for `to`, to go at the next [`flush`].
fn queue(state: &mut Store, identity: &str, room: &str, to: &str, text: &Arc<str>, wait: Wait) {
    queue_or_short(state, identity, room, to, text, None, wait);
}

/// [`queue`], with what goes when `text` has no room to wait.
fn queue_or_short(
    state: &mut Store,
    identity: &str,
    room: &str,
    to: &str,
    text: &Arc<str>,
    short: Option<Arc<str>>,
    wait: Wait,
) {
    let sends = &mut state.run.group_sends;
    if sends.queue.len() >= Sends::MAX {
        return;
    }
    sends.queue.push(Outgoing {
        identity: identity.into(),
        room: room.into(),
        to: to.into(),
        text: Arc::clone(text),
        short,
        wait,
    });
}

/// Queues a healing state for `to`, unless one went in the last minute, or
/// in the last hour for the same pair of digests (`ours`, `theirs`).
fn queue_heal(state: &mut Store, identity: &str, room: &str, to: &str, text: &Arc<str>, ours: &str, theirs: &str) {
    let key = format!("{identity}|{room}|{to}");
    let sends = &mut state.run.group_sends;
    #[cfg(test)]
    let wait = if sends.no_wait { Duration::ZERO } else { HEAL_EVERY };
    #[cfg(not(test))]
    let wait = HEAL_EVERY;
    if let Some((at, last_ours, last_theirs)) = sends.healed.get(&key) {
        let same = last_ours == ours && last_theirs == theirs;
        if at.elapsed() < wait || (same && at.elapsed() < HEAL_SAME_EVERY) {
            return;
        }
    }
    if sends.healed.len() >= Sends::MAX {
        sends.healed.clear();
    }
    sends
        .healed
        .insert(key, (std::time::Instant::now(), ours.into(), theirs.into()));
    queue(state, identity, room, to, text, Wait::No);
}

/// Enough of `group` for `member` to be in it: its name, them, this device
/// and who added them. They answer with their own card, which brings them
/// the rest; whoever asks by the group's link is added, so what waits for
/// each must be small.
fn invite_text(group: &GroupState, me: &str, member: &str) -> Option<Arc<str>> {
    let by = &group.people.get(member)?.stamp.by;
    let mut invite = GroupState {
        photo: Fact::default(),
        more: group::Facts::new(),
        ..group.clone()
    };
    invite.people.retain(|id, _| id == me || id == member || id == by);
    Some(invite.encode().ok()?.into())
}

/// The one fact `group` has of `member`, as text.
fn only_text(group: &GroupState, member: &str) -> Option<Arc<str>> {
    let fact = group.people.get(member)?.clone();
    Some(GroupState::only(&group.id, member, fact).encode().ok()?.into())
}

/// Sends `group` to `to` to bring the two copies together, within the
/// limits of [`queue_heal`].
fn heal(state: &mut Store, identity: &str, room: &str, to: &str, group: &GroupState, theirs: Option<&str>) {
    if let Ok(text) = group.encode() {
        let ours = group.digest();
        queue_heal(
            state,
            identity,
            room,
            to,
            &text.into(),
            &ours,
            theirs.unwrap_or_default(),
        );
    }
}

/// Sends what is queued, on `transport` or the one the identities run on.
/// Outside the store lock. Returns the operations of the durable sends.
pub(super) fn flush(store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Vec<String> {
    let live = store.lock().expect("store mutex poisoned").room_calls.live();
    let Some(transport) = transport.cloned().or(live) else {
        return Vec::new();
    };
    let pending = std::mem::take(&mut store.lock().expect("store mutex poisoned").run.group_sends.queue);
    let mut operations = Vec::new();
    for outgoing in pending {
        let (text, durable, ticket) = {
            let mut state = store.lock().expect("store mutex poisoned");
            let (text, durable) = settle_waiting(&mut state, &outgoing);
            let ticket = state
                .group_tickets
                .iter()
                .find(|(identity, peer, _)| *identity == outgoing.identity && *peer == outgoing.to)
                .map(|(_, _, ticket)| ticket.clone());
            (text, durable, ticket)
        };
        let mut params = serde_json::json!({
            "identity": outgoing.identity,
            "to": outgoing.to,
            "text": &*text,
            "conversation": outgoing.room,
            "durable": durable,
            "idempotency_key": room_calls::unique_key("group"),
        });
        if let Some(ticket) = ticket {
            params["capability_ticket"] = ticket.into();
        }
        let request = Request {
            version: PROTOCOL_VERSION,
            id: room_calls::unique_key("group-req"),
            method: "message.send".into(),
            params,
        };
        let response = send_message(&request, store, Some(&transport));
        match &response.body {
            ResponseBody::Success { result, .. } if durable => {
                operations.extend(result["operation_id"].as_str().map(str::to_owned));
            }
            ResponseBody::Success { .. } => {}
            ResponseBody::Failure { error, .. } => {
                tracing::info!(target: "idfon.daemon", room = %outgoing.room, code = ?error.code, "group state not sent to a member");
            }
        }
    }
    operations
}

/// What goes to `outgoing.to` now, and whether it waits when they are
/// offline. Only the newest state of a group waits: it ends the one that
/// did. One without room to wait ends none.
fn settle_waiting(state: &mut Store, outgoing: &Outgoing) -> (Arc<str>, bool) {
    if outgoing.wait == Wait::No {
        return (Arc::clone(&outgoing.text), false);
    }
    let older = |operation: &idfon_protocol::Operation, room: Option<&str>| {
        operation.identity == outgoing.identity
            && operation.target.as_deref() == Some(outgoing.to.as_str())
            && operation.status == idfon_protocol::OperationStatus::Queued
            && room == Some(outgoing.room.as_str())
    };
    let (mut of_group, mut of_all) = (0, 0);
    for operation in &state.operations {
        let Some(outbound) = operation
            .outbound
            .as_ref()
            .filter(|outbound| is_state_envelope(outbound))
        else {
            continue;
        };
        let room = outbound.conversation.as_deref();
        if older(operation, room) {
            continue;
        }
        let idfon_protocol::MessageContent::Text { text } = &outbound.content;
        of_all += text.len() + WAITING_OVERHEAD;
        if operation.identity == outgoing.identity && room == Some(outgoing.room.as_str()) {
            of_group += text.len() + WAITING_OVERHEAD;
        }
    }
    let has_room = |text: &str| {
        let takes = text.len() + WAITING_OVERHEAD;
        of_group + takes <= MAX_WAITING_GROUP_BYTES && of_all + takes <= MAX_WAITING_STATE_BYTES
    };
    let short = outgoing.short.as_ref().filter(|_| !has_room(&outgoing.text));
    let text = short.unwrap_or(&outgoing.text);
    if outgoing.wait != Wait::Always && !has_room(text) {
        return (Arc::clone(text), false);
    }
    // A short one leaves the first in place: that one may say more.
    let mut stays = usize::from(short.is_some());
    let stamp = now();
    for mut operation in state.operations.iter_mut() {
        let Some(outbound) = operation
            .outbound
            .as_ref()
            .filter(|outbound| is_state_envelope(outbound))
        else {
            continue;
        };
        if !older(&operation, outbound.conversation.as_deref()) {
            continue;
        }
        if stays > 0 {
            stays -= 1;
            continue;
        }
        operation.status = idfon_protocol::OperationStatus::Cancelled;
        operation.updated_at.clone_from(&stamp);
        drop_sent_state(&mut operation);
    }
    (Arc::clone(text), true)
}

/// Makes peers of the members [`reconcile`] found without one, from their
/// cards, then gives them the group's grants. Outside the store lock.
fn add_missing(
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    identity: &str,
    room: &str,
    missing: Vec<(String, Card)>,
) {
    if missing.is_empty() {
        return;
    }
    let live = store.lock().expect("store mutex poisoned").room_calls.live();
    let transport = transport.cloned().or(live);
    let mut added = false;
    for (id, card) in missing {
        let short = {
            let state = store.lock().expect("store mutex poisoned");
            short_peer_name(&state, identity, &id)
        };
        // Named by their card; with their short id when a contact has that
        // name (the daemon refuses a name twice).
        let mut names: Vec<String> = card
            .name
            .iter()
            .flat_map(|name| {
                [
                    name.clone(),
                    format!("{name} ({})", id.chars().take(6).collect::<String>()),
                ]
            })
            .collect();
        names.push(short);
        for name in names {
            let request = Request {
                version: PROTOCOL_VERSION,
                id: room_calls::unique_key("group-peer"),
                method: "peer.add".into(),
                params: serde_json::json!({
                    "id": id, "name": name, "identity": identity, "group_only": true,
                    "endpoint_id": card.endpoint_id, "endpoint_addr": card.endpoint_addr,
                    "device_set": card.device_set,
                }),
            };
            if peer_add(&request, store, transport.as_ref()).ok {
                added = true;
                break;
            }
        }
    }
    if added {
        let mut state = store.lock().expect("store mutex poisoned");
        reconcile(&mut state, identity, room);
        state.save_or_warn();
    }
}

/// A member known from groups only said their name (their card's `n` is
/// above 0): their record takes it. A contact is never renamed by a state.
fn take_names(state: &mut Store, identity: &str, room: &str) {
    let Some(group) = held(state, identity, room) else {
        return;
    };
    let said: Vec<(String, String)> = group
        .people
        .iter()
        .filter(|(id, person)| person.is_in && person.card.n > 0 && is_group_only(state, identity, id))
        .filter_map(|(id, person)| Some((id.clone(), person.card.name.clone()?)))
        .collect();
    for (id, name) in said {
        let taken = state
            .peers
            .iter()
            .any(|peer| peer.identity == identity && peer.id != id && peer.name == name);
        if taken || name.is_empty() {
            continue;
        }
        let renamed = state
            .peers
            .iter_mut()
            .find(|peer| peer.identity == identity && peer.id == id && peer.name != name)
            .map(|peer| {
                peer.name = name;
                peer.clone()
            });
        if let Some(peer) = renamed {
            record_state_event(state, identity, "peer.updated", serde_json::json!({"peer": peer}));
        }
    }
}

// MARK: - Changes made here

fn refuse(request: &Request, code: ErrorCode, message: &str) -> Response {
    error_response(request.id.clone(), &request.method, code, message.into(), false)
}

fn refused(request: &Request, error: &group::Refused) -> Response {
    refuse(request, ErrorCode::InvalidRequest, &error.to_string())
}

/// The request's group: (identity id, room id), or the refusal.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn find(request: &Request, state: &mut Store) -> Result<(String, String), Response> {
    let room_ref = request_text(&request.params, "room").unwrap_or_default();
    let identity = identity_id_of(state, &request_identity(request));
    let Some(room) = state
        .rooms
        .iter()
        .find(|room| room.identity == identity && room_matches(room, &room_ref))
        .map(|room| room.id.clone())
    else {
        return Err(refuse(
            request,
            ErrorCode::InvalidRequest,
            &format!("room not found: {room_ref}"),
        ));
    };
    if !is_group_id(&room) {
        return Err(refuse(request, ErrorCode::InvalidRequest, "not a group"));
    }
    ensure(state, &identity, &room);
    Ok((identity, room))
}

/// Whether the request names a group this identity holds.
pub(super) fn names_held(request: &Request, store: &Arc<Mutex<Store>>) -> bool {
    let mut state = store.lock().expect("store mutex poisoned");
    find(request, &mut state).is_ok()
}

/// What a change made: (identity, room, changes, the sends that tell the
/// others).
type Changed = (String, String, Vec<Change>, Vec<String>);

/// One change to a group made here. `apply` changes a copy; the state that
/// results must encode, or nothing is saved. Whoever the change takes out
/// (everyone, when this identity leaves) is sent the state first, while
/// this identity may still write to them; everyone else after it is saved.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn change(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    apply: impl FnOnce(&mut Store, &str, &str, &mut GroupState) -> Result<Vec<Change>, Response>,
) -> Result<Changed, Response> {
    let (identity, room, group, changes, text) = {
        let mut state = store.lock().expect("store mutex poisoned");
        let (identity, room) = find(request, &mut state)?;
        let me = me(&state, &identity);
        let mut group = held(&state, &identity, &room).cloned().unwrap_or_default();
        restate_me(&state, transport, &identity, &mut group);
        let changes = apply(&mut state, &identity, &me, &mut group)?;
        let text: Arc<str> = group.encode().map_err(|error| refused(request, &error))?.into();
        let leaving = changes
            .iter()
            .any(|change| matches!(change, Change::Left { member } if *member == me));
        let first: Vec<String> = if leaving {
            held(&state, &identity, &room)
                .into_iter()
                .flat_map(GroupState::members)
                .filter(|id| **id != me)
                .cloned()
                .collect()
        } else {
            changes
                .iter()
                .filter_map(|change| match change {
                    Change::Removed { member, .. } => Some(member.clone()),
                    _ => None,
                })
                .collect()
        };
        for to in &first {
            let short = only_text(&group, if leaving { &me } else { to });
            queue_or_short(&mut state, &identity, &room, to, &text, short, Wait::Always);
        }
        (identity, room, group, changes, text)
    };
    let mut operations = flush(store, transport);
    let found = {
        let mut state = store.lock().expect("store mutex poisoned");
        let me = me(&state, &identity);
        // Merged, not written over: a state taken in meanwhile stays. One
        // that took this identity out ended the group here; made again from
        // the copy above, it was a group nobody else has this identity in.
        let Some(mut now) = held(&state, &identity, &room).cloned() else {
            return Err(refuse(request, ErrorCode::InvalidRequest, "room not found"));
        };
        now.merge(&group, ceiling());
        // What it already said is nobody's news.
        let is_news = held(&state, &identity, &room) != Some(&now);
        let members: Vec<String> = now.members().filter(|id| is_news && **id != me).cloned().collect();
        let names = change_names(&state, &identity, &changes);
        put(&mut state, &identity, now);
        let found = reconcile(&mut state, &identity, &room);
        if !found.left {
            emit(&mut state, &identity, "room.updated", &room, &changes, &names);
            for to in &members {
                let added = changes
                    .iter()
                    .any(|change| matches!(change, Change::Added { member, .. } if member == to));
                if added {
                    let short = invite_text(&group, &me, to);
                    queue_or_short(&mut state, &identity, &room, to, &text, short, Wait::Always);
                } else {
                    queue(&mut state, &identity, &room, to, &text, Wait::IfRoom);
                }
            }
        }
        if let Err(error) = state.save(&state.data_dir) {
            return Err(not_saved(request, &error));
        }
        found
    };
    operations.extend(flush(store, transport));
    if found.members_changed {
        rejoin_gossip(store, transport, &identity, &room);
    }
    room_calls::flush_live(store);
    add_missing(store, transport, &identity, &room, found.missing);
    Ok((identity, room, changes, operations))
}

fn rejoin_gossip(store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>, identity: &str, room: &str) {
    let key = format!("{identity}:{room}");
    let (left, members) = {
        let mut state = store.lock().expect("store mutex poisoned");
        let members = state
            .rooms
            .iter()
            .find(|item| item.identity == identity && item.id == room)
            .map(|item| item.members.clone());
        (state.run.gossip.remove(&key), members)
    };
    // Dropped: its reader stops.
    drop(left);
    if let (Some(transport), Some(members), Ok(handle)) = (transport, members, tokio::runtime::Handle::try_current()) {
        let (identity, room) = (identity.to_owned(), room.to_owned());
        let (store, transport) = (Arc::clone(store), Arc::clone(transport));
        handle.spawn(async move {
            join_gossip_room(identity, room, members, store, transport).await;
        });
    }
}

fn room_json(store: &Arc<Mutex<Store>>, identity: &str, room: &str) -> serde_json::Value {
    let state = store.lock().expect("store mutex poisoned");
    state
        .rooms
        .iter()
        .find(|item| item.identity == identity && item.id == room)
        .map(|room| serde_json::json!(room))
        .unwrap_or_default()
}

fn answer(request: &Request, store: &Arc<Mutex<Store>>, done: Result<Changed, Response>) -> Response {
    match done {
        Ok((identity, room, _, _)) => success(request, serde_json::json!({"room": room_json(store, &identity, &room)})),
        Err(response) => response,
    }
}

/// Keeps the tickets `room.create` and `room.add` were given, by the peer
/// who issued each: they go on the envelope of a state to that peer and
/// nowhere else (not into the state, an event, a log or an error).
fn keep_tickets(state: &mut Store, identity: &str, params: &serde_json::Value) {
    let Some(tickets) = params.get("tickets").and_then(serde_json::Value::as_object) else {
        return;
    };
    for (peer, ticket) in tickets.iter().take(group::MAX_PEOPLE) {
        let Some(ticket) = ticket.as_str().filter(|ticket| ticket.len() <= 8 * 1024) else {
            continue;
        };
        let peer =
            contacts::find(&state.peers, Some(identity), peer).map_or_else(|| peer.clone(), |peer| peer.id.clone());
        if peer.len() > 128 {
            continue;
        }
        state
            .group_tickets
            .retain(|(of, id, _)| !(of == identity && *id == peer));
        state.group_tickets.push((identity.into(), peer, ticket.into()));
    }
    if state.group_tickets.len() > MAX_TICKETS {
        let excess = state.group_tickets.len() - MAX_TICKETS;
        state.group_tickets.drain(..excess);
    }
}

/// `room.create` for a group id: the room is made with its state. The
/// caller saves, emits `room.created` and calls [`flush`].
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn created(
    request: &Request,
    state: &mut Store,
    transport: Option<&Arc<TransportMode>>,
    room: &idfon_protocol::Room,
) -> Result<(), Response> {
    let identity = room.identity.clone();
    let me = me(state, &identity);
    if state.groups.len() >= MAX_GROUPS {
        return Err(refuse(request, ErrorCode::InvalidRequest, "too many groups"));
    }
    let mut group = GroupState {
        id: room.id.clone(),
        ..GroupState::default()
    };
    let mut build = || -> Result<String, group::Refused> {
        group.put_in(&me, &me, my_card(state, transport, &identity))?;
        for member in &room.members {
            group.put_in(&me, member, card_of(state, &identity, member))?;
        }
        group.set_name(&me, room.name.clone())?;
        group.set_details(
            &me,
            Details {
                kind: room.kind.clone(),
                icon: room.icon.clone(),
                repo: room.repo.clone(),
            },
        )?;
        group.set_policies(&me, &room.policies)?;
        group.encode()
    };
    let text = build().map_err(|error| refused(request, &error))?.into();
    let short: Vec<_> = room
        .members
        .iter()
        .map(|member| invite_text(&group, &me, member))
        .collect();
    keep_tickets(state, &identity, &request.params);
    state.rooms.push(room.clone());
    put(state, &identity, group);
    reconcile(state, &identity, &room.id);
    for (member, short) in room.members.iter().zip(short) {
        queue_or_short(state, &identity, &room.id, member, &text, short, Wait::Always);
    }
    Ok(())
}

fn member_refs(request: &Request) -> Vec<String> {
    request
        .params
        .get("members")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// `room.add { room, members, via_link?, tickets? }`
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn add(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let refs = member_refs(request);
    let via_link = request.params.get("via_link").and_then(serde_json::Value::as_bool) == Some(true);
    let mut again = Vec::new();
    let done = change(request, store, transport, |state, identity, me, group| {
        if let Some(response) = refuse_mixed_identities(request, state, identity, &refs) {
            return Err(response);
        }
        let mut changes = Vec::new();
        for reference in &refs {
            let Some(peer) = contacts::find(&state.peers, Some(identity), reference).map(|peer| peer.id.clone()) else {
                return Err(refuse(request, ErrorCode::InvalidRequest, "a member is not a peer"));
            };
            if group.is_in(&peer) {
                again.push(peer);
                continue;
            }
            let taken_out = group
                .people
                .get(&peer)
                .is_some_and(|was| !was.is_in && was.stamp.by != peer);
            if via_link && taken_out {
                return Err(refuse(request, ErrorCode::CapabilityDenied, "taken out of the group"));
            }
            let card = card_of(state, identity, &peer);
            changes.extend(
                group
                    .put_in(me, &peer, card)
                    .map_err(|error| refused(request, &error))?,
            );
        }
        keep_tickets(state, identity, &request.params);
        Ok(changes)
    });
    match done {
        Ok((identity, room, changes, _)) => {
            // Someone already in asked again (their copy is gone): the group
            // goes to them once more.
            if changes.is_empty() && !again.is_empty() {
                let mut state = store.lock().expect("store mutex poisoned");
                let me = me(&state, &identity);
                let group = held(&state, &identity, &room).cloned();
                if let Some((group, text)) = group.and_then(|group| group.encode().ok().map(|text| (group, text))) {
                    let text = text.into();
                    for to in &again {
                        let short = invite_text(&group, &me, to);
                        queue_or_short(&mut state, &identity, &room, to, &text, short, Wait::Always);
                    }
                }
                drop(state);
                flush(store, transport);
            }
            let added: Vec<&String> = changes
                .iter()
                .filter_map(|change| match change {
                    Change::Added { member, .. } => Some(member),
                    _ => None,
                })
                .collect();
            success(
                request,
                serde_json::json!({"room": room_json(store, &identity, &room), "added": added}),
            )
        }
        Err(response) => response,
    }
}

/// `room.remove { room, member }`
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn remove(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let reference = request_text(&request.params, "member").unwrap_or_default();
    let done = change(request, store, transport, |state, identity, me, group| {
        let member = contacts::find(&state.peers, Some(identity), &reference)
            .map_or_else(|| reference.clone(), |peer| peer.id.clone());
        if member == me {
            return Err(refuse(request, ErrorCode::InvalidRequest, "leave with room.leave"));
        }
        Ok(group.take_out(me, &member))
    });
    answer(request, store, done)
}

/// The policies the request changes; an empty value clears one.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn policies_of(request: &Request) -> Result<policy::Shared, Response> {
    let changed: policy::Shared = match request.params.get("policies") {
        None | Some(serde_json::Value::Null) => return Ok(policy::Shared::new()),
        Some(changed) => serde_json::from_value(changed.clone())
            .map_err(|_| refuse(request, ErrorCode::InvalidRequest, "policies are text, key to value"))?,
    };
    match changed.iter().find(|(key, value)| !policy::is_known(key, value)) {
        None => Ok(changed),
        Some((key, value)) => Err(refuse(
            request,
            ErrorCode::InvalidRequest,
            &format!("no such policy: {key}={value}"),
        )),
    }
}

/// `room.update` for a group: the name, the details and the policies are
/// shared facts.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn update(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    if request.params.get("members").is_some_and(|members| !members.is_null()) {
        return refuse(
            request,
            ErrorCode::InvalidRequest,
            "a group's members change with room.add and room.remove",
        );
    }
    let text = |key: &str| request_text(&request.params, key);
    let policies = match policies_of(request) {
        Ok(policies) => policies,
        Err(response) => return response,
    };
    let done = change(request, store, transport, |_, _, me, group| {
        let mut changes = Vec::new();
        if let Some(name) = text("name") {
            let name = (!name.is_empty()).then_some(name);
            changes.extend(group.set_name(me, name).map_err(|error| refused(request, &error))?);
        }
        let mut details = group.details.v.clone();
        if let Some(icon) = text("icon") {
            details.icon = (!icon.is_empty()).then_some(icon);
        }
        if let Some(repo) = text("repo") {
            details.repo = (!repo.is_empty()).then_some(repo);
        }
        if let Some(kind) = text("kind").filter(|kind| !kind.is_empty()) {
            details.kind = kind;
        }
        changes.extend(
            group
                .set_details(me, details)
                .map_err(|error| refused(request, &error))?,
        );
        changes.extend(
            group
                .set_policies(me, &policies)
                .map_err(|error| refused(request, &error))?,
        );
        Ok(changes)
    });
    answer(request, store, done)
}

/// `room.photo.set { room, photo }`
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn photo_set(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let Some(photo) = request_text(&request.params, "photo") else {
        return refuse(request, ErrorCode::InvalidRequest, "photo is required");
    };
    let done = change(request, store, transport, |_, _, me, group| {
        group.set_photo(me, photo).map_err(|error| refused(request, &error))
    });
    answer(request, store, done)
}

/// `room.photo { room }`
pub(super) fn photo(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let mut state = store.lock().expect("store mutex poisoned");
    match find(request, &mut state) {
        Ok((identity, room)) => {
            let photo = held(&state, &identity, &room)
                .map(|group| group.photo.clone())
                .unwrap_or_default();
            success(request, serde_json::json!({"photo": photo.v, "by": photo.stamp.by}))
        }
        Err(response) => response,
    }
}

/// `room.leave` for a group: the others are told, then it is gone here.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
pub(super) fn leave(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let done = change(request, store, transport, |_, _, me, group| Ok(group.take_out(me, me)));
    match done {
        Ok((.., operations)) => success(
            request,
            serde_json::json!({"removed": true, "operation_ids": operations}),
        ),
        Err(response) => response,
    }
}

/// `room.expect { room, from }`
pub(super) fn expect(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let (Some(room), Some(from)) = (
        request_text(&request.params, "room").filter(|room| is_group_id(room)),
        request_text(&request.params, "from"),
    ) else {
        return refuse(
            request,
            ErrorCode::InvalidRequest,
            "room (a group id) and from are required",
        );
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let identity = identity_id_of(&state, &request_identity(request));
    let Some(from) = contacts::find(&state.peers, Some(&identity), &from).map(|peer| peer.id.clone()) else {
        return refuse(request, ErrorCode::InvalidRequest, "from is not a peer");
    };
    expire_expected(&mut state);
    end_expectation(&mut state, &identity, &room);
    let grant = |capability, conversation: Option<&str>, ticket_id: Option<&str>| idfon_protocol::CapabilityGrant {
        capability,
        identity: identity.clone(),
        subject: from.clone(),
        conversation: conversation.map(str::to_owned),
        active_at: "0".into(),
        expires_at: None,
        revision: 1,
        revoked_at: None,
        ticket_id: ticket_id.map(str::to_owned),
    };
    // The join request is a 1:1 message to them: it may go while this waits.
    if !has_grant(&state, &identity, &from, &idfon_protocol::Capability::MessageSend) {
        let send = grant(idfon_protocol::Capability::MessageSend, None, Some(EXPECT_GRANT));
        state.grants.push(send);
    }
    for capability in MESSAGING {
        if !has_grant_for_conversation(&state, &identity, &from, &capability, Some(&room)) {
            state.grants.retain(|held| {
                !(held.identity == identity
                    && held.subject == from
                    && held.capability == capability
                    && held.conversation.as_deref() == Some(room.as_str()))
            });
            let scoped = grant(capability, Some(&room), None);
            state.grants.push(scoped);
        }
    }
    let until = now_secs() + EXPECT_SECS;
    state.expected_groups.push(ExpectedGroup {
        identity: identity.clone(),
        room: room.clone(),
        from: from.clone(),
        until,
    });
    while state
        .expected_groups
        .iter()
        .filter(|expected| expected.identity == identity)
        .count()
        > MAX_EXPECTED
    {
        let Some(index) = state
            .expected_groups
            .iter()
            .position(|expected| expected.identity == identity)
        else {
            break;
        };
        let pushed_out = state.expected_groups.remove(index);
        end_expected_grants(&mut state, &pushed_out);
    }
    if let Err(error) = state.save(&state.data_dir) {
        return not_saved(request, &error);
    }
    success(request, serde_json::json!({"room": room, "from": from, "until": until}))
}

// MARK: - Block

/// An account id (64 hex), as `peer.block` takes: never a name, which
/// could mean two people, and someone blocked need not be a peer.
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn account_id(request: &Request) -> Result<String, Response> {
    request_text(&request.params, "peer_id")
        .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|id| id.to_ascii_lowercase())
        .ok_or_else(|| refuse(request, ErrorCode::InvalidRequest, "peer_id must be an account id"))
}

/// `peer.block { peer_id, name? }`: one list for every identity.
pub(super) fn block(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let peer = match account_id(request) {
        Ok(peer) => peer,
        Err(response) => return response,
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let name = request_text(&request.params, "name").map(|name| name.chars().take(128).collect());
    if state.blocked_senders.len() >= MAX_BLOCKED {
        return refuse(request, ErrorCode::InvalidRequest, "too many blocked");
    }
    state
        .blocked_senders
        .retain(|blocked| !(blocked.identity == "*" && blocked.peer_id == peer));
    state.blocked_senders.push(BlockedSender {
        identity: "*".into(),
        peer_id: peer.clone(),
        blocked_at: now(),
        name,
        dropped: 0,
    });
    block_changed(&mut state, &peer, "peer.blocked");
    if let Err(error) = state.save(&state.data_dir) {
        return not_saved(request, &error);
    }
    drop(state);
    room_calls::flush_live(store);
    success(request, serde_json::json!({"peer_id": peer, "blocked": true}))
}

/// `peer.unblock { peer_id }`, and `request.unblock`: every block of them,
/// from a message request or not.
pub(super) fn unblock(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let Some(peer) = request_text(&request.params, "peer_id") else {
        return refuse(request, ErrorCode::InvalidRequest, "peer_id is required");
    };
    let mut state = store.lock().expect("store mutex poisoned");
    let unblocked = lift_blocks(&mut state, &peer);
    if unblocked {
        if let Err(error) = state.save(&state.data_dir) {
            return not_saved(request, &error);
        }
    }
    drop(state);
    room_calls::flush_live(store);
    success(request, serde_json::json!({"peer_id": peer, "unblocked": unblocked}))
}

/// Ends every block of `peer`, whichever identity it was made for; false when
/// there was none. The caller saves, and flushes the live rooms.
pub(super) fn lift_blocks(state: &mut Store, peer: &str) -> bool {
    let before = state.blocked_senders.len();
    state.blocked_senders.retain(|blocked| blocked.peer_id != peer);
    let lifted = state.blocked_senders.len() != before;
    if lifted {
        block_changed(state, peer, "peer.unblocked");
    }
    lifted
}

fn block_changed(state: &mut Store, peer: &str, event: &str) {
    let identities: Vec<String> = state.identities.iter().map(|identity| identity.id.clone()).collect();
    for identity in identities {
        record_state_event(state, &identity, event, serde_json::json!({"peer_id": peer}));
    }
    room_calls::blocks_changed(state);
}

/// `peer.blocked`
pub(super) fn blocked(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let state = store.lock().expect("store mutex poisoned");
    let list: Vec<serde_json::Value> = state
        .blocked_senders
        .iter()
        .map(|blocked| serde_json::json!({"peer_id": blocked.peer_id, "name": blocked.name, "blocked_at": blocked.blocked_at}))
        .collect();
    success(request, serde_json::json!({"blocked": list}))
}

/// `peer.mark_group_only { peer_ids }`: for the update, once. Each id may
/// name the identity (`<account id>@<identity>`; bare: the default one).
/// Every one that is a peer of that identity is marked, in a group or not:
/// marked, never deleted (`peer.add` makes them a contact again).
pub(super) fn mark_group_only(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let ids: Vec<String> = request
        .params
        .get("peer_ids")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .take(4096)
        .map(str::to_owned)
        .collect();
    let mut state = store.lock().expect("store mutex poisoned");
    let default = identity_id_of(&state, &request_identity(request));
    seed_all(&mut state);
    let mut marked = Vec::new();
    for sent in ids {
        let (peer, identity) = match sent.rsplit_once('@') {
            Some((peer, identity)) if state.identities.iter().any(|item| item.id == identity) => {
                (peer.to_owned(), identity.to_owned())
            }
            _ => (sent.clone(), default.clone()),
        };
        let known = state
            .peers
            .iter()
            .any(|item| item.identity == identity && item.id == peer);
        if known {
            make_group_only(&mut state, &identity, &peer, false);
            marked.push(sent);
        }
    }
    if let Err(error) = state.save(&state.data_dir) {
        return not_saved(request, &error);
    }
    success(request, serde_json::json!({"marked": marked}))
}

/// Makes that identity's record of a peer known from groups only: every
/// grant but those for a group it holds with them goes; those stay (or are
/// made). What the owner revoked stays revoked ([`reconcile`] looks for it).
/// `removed`: the owner removed the contact, so the account's other devices
/// do the same.
pub(super) fn make_group_only(state: &mut Store, identity: &str, peer: &str, removed: bool) {
    let rooms: Vec<String> = state
        .groups
        .iter()
        .filter(|record| record.identity == identity && record.state.is_in(peer))
        .map(|record| record.state.id.clone())
        .collect();
    state.grants.retain(|grant| {
        let theirs = grant.identity == identity && grant.subject == peer;
        !theirs
            || match &grant.conversation {
                Some(room) => rooms.contains(room),
                None => grant.revoked_at.is_some(),
            }
    });
    let was = is_group_only(state, identity, peer);
    set_group_only(state, identity, peer, true);
    for room in rooms {
        reconcile(state, identity, &room);
    }
    if !was {
        if let Some(found) = peer_json(state, identity, peer) {
            let mut event = serde_json::json!({"peer": found});
            if removed {
                event["contact_removed"] = true.into();
            }
            record_state_event(state, identity, "peer.updated", event);
        }
    }
}

/// A peer as `peer.list` gives it: with `group_only` and `blocked`.
pub(super) fn peer_view(state: &Store, peer: &idfon_protocol::Peer) -> serde_json::Value {
    let mut item = serde_json::to_value(peer).unwrap_or_default();
    if is_group_only(state, &peer.identity, &peer.id) {
        item["group_only"] = true.into();
    }
    if is_blocked(state, &peer.identity, &peer.id) {
        item["blocked"] = true.into();
    }
    item
}

fn peer_json(state: &Store, identity: &str, peer: &str) -> Option<serde_json::Value> {
    state
        .peers
        .iter()
        .find(|item| item.identity == identity && item.id == peer)
        .map(|peer| peer_view(state, peer))
}

// MARK: - Receiving

fn delivered(request: &Request, envelope: &idfon_protocol::MessageEnvelope) -> Response {
    success(
        request,
        serde_json::json!({"message_id": envelope.message_id, "status": "delivered"}),
    )
}

/// A verified message, before the grants are asked. `Some`: answered here
/// (a group state, a message the group's members don't allow, a blocked
/// contact's, one that names a person as its conversation). `None`: goes on as
/// any message.
pub(super) fn received(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
    text: &str,
) -> Option<Response> {
    let room = envelope.conversation.as_deref().filter(|room| is_group_id(room));
    let (response, missing) = {
        let mut state = store.lock().expect("store mutex poisoned");
        let response = judge(request, &mut state, identity, envelope, text);
        let missing = match (room, &response) {
            (Some(room), Some(_)) => reconcile(&mut state, identity, room).missing,
            _ => Vec::new(),
        };
        (response, missing)
    };
    if let Some(room) = room.filter(|_| !missing.is_empty()) {
        add_missing(store, None, identity, room, missing);
    }
    if sends_wait(&store.lock().expect("store mutex poisoned")) {
        flush(store, None);
    }
    if response.is_some() {
        room_calls::flush_live(store);
    }
    response
}

fn judge(
    request: &Request,
    state: &mut Store,
    identity: &str,
    envelope: &idfon_protocol::MessageEnvelope,
    text: &str,
) -> Option<Response> {
    let sender = envelope.sender.peer_id.as_str();
    let known = state
        .peers
        .iter()
        .any(|peer| peer.identity == identity && peer.id == sender);
    let blocked = is_blocked(state, identity, sender);
    let Some(room) = envelope.conversation.as_deref().filter(|room| is_group_id(room)) else {
        // A blocked contact can't tell: taken, and dropped. (A blocked
        // stranger's is too, further on: `hold_contact_request`.)
        let contact =
            known && !is_group_only(state, identity, sender) && !known_from_groups_only(state, identity, sender);
        if blocked && contact {
            return Some(delivered(request, envelope));
        }
        // An app files a message under the conversation it names: another
        // contact's id there (`<peer id>`, `<peer id>@<card>`) would put it
        // in the chat with them.
        let named = envelope.conversation.as_deref()?;
        let person = named.split('@').next().is_some_and(crate::introductions::is_peer_id);
        return person.then(|| {
            error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                "a conversation is a group or a room, not a person".into(),
                false,
            )
        });
    };
    ensure(state, identity, room);
    let me = me(state, identity);
    let is_state = GroupState::is_state(text);
    let Some(mut group) = held(state, identity, room).cloned() else {
        let left = state
            .left_groups
            .iter()
            .find(|left| left.identity == identity && left.room == room)
            .map(|left| left.fact.clone());
        if !is_state {
            // Out of the group: nothing in it is taken, and whoever still
            // writes here hears that this identity is out.
            let left = left?;
            if known {
                let only = GroupState::only(room, &me, left);
                heal(state, identity, room, sender, &only, envelope.group_digest.as_deref());
            }
            return Some(refuse(request, ErrorCode::CapabilityDenied, "not in the group"));
        }
        let Some(theirs) = GroupState::decode(text).filter(|theirs| theirs.id == room) else {
            return Some(refuse(request, ErrorCode::InvalidRequest, "not a group state"));
        };
        expire_expected(state);
        let contact = known
            && !is_group_only(state, identity, sender)
            && has_grant(state, identity, sender, &idfon_protocol::Capability::MessageReceive);
        let believed = !blocked && theirs.is_in(sender) && (contact || expects(state, identity, room, sender));
        let with_them = state
            .groups
            .iter()
            .filter(|record| record.state.people.contains_key(sender))
            .count();
        let has_room = state.groups.len() < MAX_GROUPS && with_them < MAX_GROUPS_BY_ONE;
        if believed && has_room && GroupState::brings_back(&theirs, &me, left.as_ref()) {
            let mut group = GroupState {
                id: room.into(),
                ..GroupState::default()
            };
            group.merge(&theirs, ceiling());
            if group.is_in(&me) {
                let by = group
                    .people
                    .get(&me)
                    .map(|fact| fact.stamp.by.clone())
                    .unwrap_or_default();
                restate_me(state, None, identity, &mut group);
                let said = (group.digest() != theirs.digest())
                    .then(|| group.encode().ok())
                    .flatten();
                put(state, identity, group);
                state
                    .left_groups
                    .retain(|left| !(left.identity == identity && left.room == room));
                reconcile(state, identity, room);
                end_expectation(state, identity, room);
                let added = [Change::Added { member: me.clone(), by }];
                let names = change_names(state, identity, &added);
                emit(state, identity, "room.created", room, &added, &names);
                // What this device says of itself (its card: only it knows
                // its name) goes to every member, as any change does.
                if let Some(text) = said {
                    let text = text.into();
                    let members: Vec<String> = held(state, identity, room)
                        .into_iter()
                        .flat_map(GroupState::members)
                        .filter(|id| **id != me)
                        .cloned()
                        .collect();
                    for to in &members {
                        queue(state, identity, room, to, &text, Wait::IfRoom);
                    }
                }
                state.save_or_warn();
            }
        } else if let (Some(left), true, true) = (left, theirs.is_in(&me), known) {
            let only = GroupState::only(room, &me, left);
            heal(state, identity, room, sender, &only, Some(&theirs.digest()));
        }
        return Some(delivered(request, envelope));
    };
    if let Some(fact) = group.people.get(sender).filter(|_| group.is_out(sender)) {
        // They write, so they may not have heard: told that, and nothing
        // else of the group they are out of.
        if known && !is_time_bound(text) {
            let only = GroupState::only(room, sender, fact.clone());
            heal(state, identity, room, sender, &only, envelope.group_digest.as_deref());
        }
        return Some(refuse(request, ErrorCode::CapabilityDenied, "not in the group"));
    }
    if !group.is_in(sender) {
        // Not named here: just added, and the member who did it has yet to
        // say so here. Try again. No copy for them meanwhile: anyone who has
        // a link to the group knows its id.
        return Some(refuse_until_in_group(
            request,
            identity,
            envelope,
            ErrorCode::Unauthorized,
        ));
    }
    if !is_state {
        let ours = digest_for(state, identity, Some(room));
        if envelope.group_digest.is_some() && envelope.group_digest != ours && !is_time_bound(text) {
            heal(state, identity, room, sender, &group, envelope.group_digest.as_deref());
        }
        return (blocked && known).then(|| delivered(request, envelope));
    }
    let Some(theirs) = GroupState::decode(text).filter(|theirs| theirs.id == room) else {
        return Some(refuse(request, ErrorCode::InvalidRequest, "not a group state"));
    };
    let before = group.clone();
    let mut changes = group.merge(&theirs, ceiling());
    if group.disowned(&me, &theirs) {
        changes.extend(group.take_out(&me, &me));
        // Said to everyone who believes this device, before it lets go.
        // While there is room: a member brought this about, and one who
        // missed it is told when they next write (the gate above).
        if let Ok(text) = group.encode() {
            let (text, short) = (text.into(), only_text(&group, &me));
            for to in before.members().filter(|id| **id != me) {
                queue_or_short(state, identity, room, to, &text, short.clone(), Wait::IfRoom);
            }
        }
    } else if group.digest() != theirs.digest() {
        // This copy has what theirs lacks (or theirs holds nothing).
        heal(state, identity, room, sender, &group, Some(&theirs.digest()));
    }
    if group != before {
        let names = change_names(state, identity, &changes);
        put(state, identity, group);
        let found = reconcile(state, identity, room);
        if !found.left {
            take_names(state, identity, room);
            emit(state, identity, "room.updated", room, &changes, &names);
        }
        state.save_or_warn();
    }
    Some(delivered(request, envelope))
}
