//! Group-call signaling in the daemon.
//!
//! One [`RoomCall`] state machine per (identity, room), fed two ways:
//! - room controls (`IDFON-LIVE/1` with `room=`) received on the room's
//!   channel, from senders that belong to the room ([`on_received`]);
//! - this member's own `room.call.join` / `room.call.leave` RPCs.
//!
//! The state machine's sends go out as ordinary room or direct messages with
//! `conversation` = the room id, but time-bound (`is_time_bound` in lib.rs):
//! neither end stores, saves or announces them, since the next refresh
//! replaces each. The newest one a member has not had is kept in memory and
//! sent again when that member is heard from ([`heard`]). Received controls
//! arrive on a path that has no transport (the receiver dispatches over a fake
//! one), so their replies wait in an outbox that drains on the live transport,
//! recorded when the identity comes online. Media is the app's: every change is published as a
//! `room.call.updated` event carrying the roster, and the app subscribes to or
//! drops members from it. A member whose media link stays down is reported
//! back (`room.call.peer_lost`): that is how a dead phone leaves a room whose
//! members play each other, since refreshes come only every 2 min.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use idfon_protocol::level::Levels;
use idfon_protocol::policy::Close;
use idfon_protocol::room_call::{
    is_room_call_control, Effect, LocalJoin, RoomCall, RoomCallAction, RoomCallControl, EXPIRE_MS,
};
use idfon_protocol::{ErrorCode, Request, Response, PROTOCOL_VERSION};

use super::{
    error_response, identity_id_of, record_state_event, request_identity, request_text, room_matches, room_send,
    send_message, success, transport_not_ready, Store, TransportMode,
};

/// A send the state machine asked for: (identity, room id, effect).
type Outbound = (String, String, Effect);

/// The store's group-call state. Runtime only: a restart forgets it, and
/// members re-announce when they re-join.
#[derive(Default)]
pub(super) struct RoomCalls {
    /// Calls by `"{identity}:{room id}"`.
    calls: HashMap<String, RoomCall>,
    /// Sends waiting for a transport.
    outbox: Vec<Outbound>,
    /// The transport the outbox drains on, set when an identity comes online.
    live: Option<Arc<TransportMode>>,
    /// The time every call here runs on.
    clock: CallClock,
    /// The newest control to each member: a leave until it arrives, a join
    /// for as long as this side is in the call.
    // carried-state: scope=room, ends=settle() once a leave arrived, drop_unused() after EXPIRE_MS, heard() once they are out of the room
    owed: HashMap<Owed, OwedControl>,
    /// Numbers the entries of `owed`, in order.
    last_owed: u64,
}

/// Whom a control is owed to: (identity, room id, peer).
type Owed = (String, String, String);

/// A control on its way, or one that did not arrive. Controls are not kept
/// like messages (`is_time_bound`): one sent to a phone that slept was tried
/// a few times and gone, and the phone, awake for the "started a call"
/// message seconds later, showed no call until the next announcement, up to
/// 2 min on. A leave lost that way left it showing a call that was over.
struct OwedControl {
    number: u64,
    text: String,
    /// [`steady_ms`] when it was first sent.
    at: u64,
    /// [`steady_ms`] when it last arrived.
    arrived: Option<u64>,
    /// Sent again since they were heard, and not failed yet.
    again: bool,
}

/// A member outside the call whom our join reached this long ago gets it
/// again when heard from: their idfon may have started anew since, and calls
/// are forgotten in a restart. Their phone then showed no call either.
const REMIND_MS: u64 = 30_000;

impl RoomCalls {
    /// The transport the identities run on, once one is online.
    pub(super) fn live(&self) -> Option<Arc<TransportMode>> {
        self.live.clone()
    }

    /// The state machines' time, in ms (join order, refresh, expiry).
    fn now_ms(&mut self) -> u64 {
        self.clock.read(!self.calls.is_empty(), wall_ms(), steady_ms())
    }
}

/// The calls' clock: starts at the wall clock's time, since members compare
/// their join times, and from there runs on [`steady_ms`]. On the wall clock
/// itself, one set forward by over 5 min (by hand, or a phone finding its
/// network time) dropped every member of a running call at once, and one set
/// back stopped the refreshes until it had caught up, so the others dropped
/// this side.
#[derive(Default)]
struct CallClock {
    /// The wall clock and the steady clock when this began, in ms.
    // carried-state: scope=room, ends=read() starts again from the wall clock once no call is kept
    start: Option<(u64, u64)>,
}

impl CallClock {
    /// The time now, given both clocks. `running`: a call is kept, so the
    /// time must go on from where it was.
    fn read(&mut self, running: bool, wall: u64, steady: u64) -> u64 {
        if !running {
            self.start = None;
        }
        let (began, from) = *self.start.get_or_insert((wall, steady));
        began + steady.saturating_sub(from)
    }
}

impl std::fmt::Debug for RoomCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomCalls")
            .field("calls", &self.calls.len())
            .field("outbox", &self.outbox.len())
            .field("owed", &self.owed.len())
            .finish()
    }
}

/// The transport the outbox drains on. Set when an identity comes online.
pub(super) fn set_live_transport(store: &Arc<Mutex<Store>>, transport: Arc<TransportMode>) {
    store.lock().expect("store mutex poisoned").room_calls.live = Some(transport);
}

fn key(identity: &str, room_id: &str) -> String {
    format!("{identity}:{room_id}")
}

pub(super) fn unique_key(prefix: &str) -> String {
    // carried-state: scope=process, ends=process exit; only makes keys unique, steers nothing
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{nanos:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn new_call_id() -> String {
    unique_key("call")
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// A clock nobody sets, in ms, that goes on while the machine sleeps or iOS
/// has the app suspended: members' silence is counted through both. On macOS
/// and iOS that is `CLOCK_MONOTONIC_RAW`, on Linux and Android
/// `CLOCK_BOOTTIME`. `Instant` is not it: it stops in sleep there.
fn steady_ms() -> u64 {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        #[cfg(target_vendor = "apple")]
        const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;
        #[cfg(not(target_vendor = "apple"))]
        const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid timespec for the call to fill.
        if unsafe { libc::clock_gettime(CLOCK, &mut time) } == 0 {
            return time.tv_sec as u64 * 1_000 + time.tv_nsec as u64 / 1_000_000;
        }
    }
    // carried-state: scope=process, ends=process exit; only a zero to count from
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// This identity's peer id as other members see it (the sender id on its
/// messages): the cap's tie-break.
pub(super) fn self_peer(state: &Store, identity: &str) -> String {
    state
        .identities
        .iter()
        .find(|candidate| candidate.id == identity)
        .and_then(|candidate| candidate.public_key.clone())
        .unwrap_or_else(|| identity.to_string())
}

/// The room's call, created on first use. A policy that changes reaches it
/// through [`room_changed`].
fn call_for<'a>(state: &'a mut Store, identity: &str, room: &idfon_protocol::Room) -> &'a mut RoomCall {
    let me = self_peer(state, identity);
    state
        .room_calls
        .calls
        .entry(key(identity, &room.id))
        .or_insert_with(|| RoomCall::new(room.id.clone(), me, Close::of(&room.policies)))
}

/// The event payload: the roster and this side's place in it.
/// `lost`: members whose media link broke and who may be back
/// ([`RoomCall::peer_lost`]). Someone who left is in neither list.
fn call_json(call: &RoomCall, ended: bool) -> serde_json::Value {
    serde_json::json!({
        "room": call.room,
        "call_id": call.call_id,
        "joined": call.joined.is_some(),
        "people": call.people(),
        "members": call.members.values().collect::<Vec<_>>(),
        "lost": call.lost().collect::<Vec<_>>(),
        "refused": call.refused,
        "waiting": call.waiting.is_some(),
        "needs_update": call.needs_update(),
        "ended": ended,
    })
}

/// Queue the sends, and publish the new state as `room.call.updated` when
/// what the app sees changed (`before`: the call's JSON before the change).
fn apply(state: &mut Store, identity: &str, call: &RoomCall, effects: Vec<Effect>, before: Option<serde_json::Value>) {
    let ended = effects.contains(&Effect::Ended);
    for effect in effects {
        if matches!(effect, Effect::SendRoom(_) | Effect::SendDirect { .. }) {
            state
                .room_calls
                .outbox
                .push((identity.to_string(), call.room.clone(), effect));
        }
    }
    let after = call_json(call, ended);
    if before.as_ref() != Some(&after) {
        record_state_event(state, identity, "room.call.updated", after);
    }
}

/// The room's members or policies changed: whoever is no longer on the list
/// is out of its call here at once. Their own controls are ignored from now
/// on, so they used to stay, heard and hearing, until they expired minutes
/// later. And an empty call the policies kept open may be over.
/// Call [`flush_live`] after, outside the store lock.
pub(super) fn room_changed(state: &mut Store, room: &idfon_protocol::Room) {
    let blocked: Vec<&String> = room
        .members
        .iter()
        .filter(|member| crate::groups::is_blocked(state, &room.identity, member))
        .collect();
    let Some(call) = state.room_calls.calls.get_mut(&key(&room.identity, &room.id)) else {
        return;
    };
    let before = call_json(call, false);
    let mut effects = call.keep_only(|peer| {
        room.members.iter().any(|member| member == peer) && !blocked.iter().any(|member| *member == peer)
    });
    effects.extend(call.set_close(Close::of(&room.policies)));
    let call = call.clone();
    apply(state, &room.identity, &call, effects, Some(before));
}

/// The block list changed: whoever is blocked now is out of every running
/// call's roster here at once (`room.call.updated`), so the app stops
/// playing them and, no longer listening to them, drops them from its
/// audience: they stop hearing this side too. Someone unblocked is back at
/// their next refresh. Call [`flush_live`] after, outside the store lock.
pub(super) fn blocks_changed(state: &mut Store) {
    let rooms: Vec<idfon_protocol::Room> = state
        .rooms
        .iter()
        .filter(|room| state.room_calls.calls.contains_key(&key(&room.identity, &room.id)))
        .cloned()
        .collect();
    for room in rooms {
        room_changed(state, &room);
    }
}

/// This identity leaves the room: it leaves its call too. Returns whether
/// it was in one; then [`flush_live`], while the room is still there.
pub(super) fn leave_room(state: &mut Store, identity: &str, room_id: &str) -> bool {
    let now = state.room_calls.now_ms();
    let Some(call) = state.room_calls.calls.get_mut(&key(identity, room_id)) else {
        return false;
    };
    if call.joined.is_none() && call.waiting.is_none() {
        return false;
    }
    let before = call_json(call, false);
    let effects = call.leave(now);
    let call = call.clone();
    apply(state, identity, &call, effects, Some(before));
    true
}

/// Drops the calls nothing keeps: idle ones ([`RoomCall::is_idle`]), and
/// those of rooms this identity no longer has (left or deleted). They were
/// kept for the life of the process.
fn drop_unused(state: &mut Store) {
    let rooms: std::collections::HashSet<String> =
        state.rooms.iter().map(|room| key(&room.identity, &room.id)).collect();
    state
        .room_calls
        .calls
        .retain(|key, call| !call.is_idle() && rooms.contains(key));
    // Past that, whoever missed our leave has dropped us by themselves; a
    // join is sent again, and so owed anew, well before.
    let now = steady_ms();
    state
        .room_calls
        .owed
        .retain(|_, control| now.saturating_sub(control.at) < EXPIRE_MS);
}

/// A control `text` leaves for `peer`: owed to them until it arrives. The
/// newest one takes the place of any before it. Returns its number; a
/// question is not owed (None): it is about now, and must not take the place
/// of a leave they still miss.
pub(super) fn owe(state: &mut Store, identity: &str, room_id: &str, peer: &str, text: &str) -> Option<u64> {
    if RoomCallControl::decode(text).is_some_and(|control| control.action == RoomCallAction::Ask) {
        return None;
    }
    let calls = &mut state.room_calls;
    let to = (identity.to_owned(), room_id.to_owned(), peer.to_owned());
    if let Some(control) = calls.owed.get(&to).filter(|control| control.text == text) {
        return Some(control.number);
    }
    calls.last_owed += 1;
    let control = OwedControl {
        number: calls.last_owed,
        text: text.to_owned(),
        at: steady_ms(),
        arrived: None,
        again: false,
    };
    calls.owed.insert(to, control);
    Some(calls.last_owed)
}

/// What became of a control that was sent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Sent {
    Arrived,
    /// For good: another try would get the same.
    Refused,
    Failed,
}

/// Control `number` for `peer` was sent. A failed one stays owed; one a newer
/// control replaced says nothing.
pub(super) fn settle(state: &mut Store, identity: &str, room_id: &str, peer: &str, number: u64, sent: Sent) {
    let to = (identity.to_owned(), room_id.to_owned(), peer.to_owned());
    let owed = &mut state.room_calls.owed;
    let Some(control) = owed.get_mut(&to).filter(|control| control.number == number) else {
        return;
    };
    control.again = false;
    let joins = || RoomCallControl::decode(&control.text).is_some_and(|control| control.action == RoomCallAction::Join);
    match sent {
        Sent::Failed => {}
        Sent::Arrived if joins() => control.arrived = Some(steady_ms()),
        Sent::Arrived | Sent::Refused => {
            owed.remove(&to);
        }
    }
}

/// The number of the newest owed control: taken before a received message is
/// handled, so [`heard`] leaves out the answers that message got.
pub(super) fn last_owed(store: &Arc<Mutex<Store>>) -> u64 {
    store.lock().expect("store mutex poisoned").room_calls.last_owed
}

/// How many controls have not arrived.
#[cfg(test)]
pub(super) fn owed_count(state: &Store) -> usize {
    let owed = state.room_calls.owed.values();
    owed.filter(|control| control.arrived.is_none()).count()
}

/// As if every control had arrived `ms` earlier.
#[cfg(test)]
pub(super) fn arrived_earlier(state: &mut Store, ms: u64) {
    for control in state.room_calls.owed.values_mut() {
        control.arrived = control.arrived.map(|at| at.saturating_sub(ms));
    }
}

/// `peer` was just heard from, so they can be reached: send them again what
/// they missed, up to control number `until`, or may have forgotten
/// ([`REMIND_MS`]). Call outside the store lock.
pub(super) fn heard(store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>, identity: &str, peer: &str, until: u64) {
    let again: Vec<Outbound> = {
        let mut state = store.lock().expect("store mutex poisoned");
        let state = &mut *state;
        let now = steady_ms();
        let calls = &state.room_calls.calls;
        let in_call = |room: &str| {
            let call = calls.get(&key(identity, room));
            call.is_some_and(|call| call.members.contains_key(peer))
        };
        let missed: Vec<Owed> = state
            .room_calls
            .owed
            .iter()
            .filter(|((owner, room, to), control)| {
                owner == identity
                    && to == peer
                    && control.number <= until
                    && !control.again
                    && control
                        .arrived
                        .is_none_or(|at| now.saturating_sub(at) >= REMIND_MS && !in_call(room))
            })
            .map(|(to, _)| to.clone())
            .collect();
        // A blocked member's messages are taken without a word, so nothing
        // may answer them here either.
        if missed.is_empty() || crate::groups::is_blocked(state, identity, peer) {
            return;
        }
        let mut again = Vec::new();
        for to in missed {
            let in_room = state
                .rooms
                .iter()
                .any(|room| room.identity == identity && room.id == to.1 && room.members.iter().any(|m| m == peer));
            if !in_room {
                state.room_calls.owed.remove(&to);
                continue;
            }
            if let Some(control) = state.room_calls.owed.get_mut(&to) {
                control.again = true;
                let text = control.text.clone();
                tracing::info!(target: "idfon.daemon", room = %to.1, peer = %peer, age_ms = now.saturating_sub(control.at), missed = control.arrived.is_none(), "room call control sent again");
                again.push((to.0, to.1, Effect::SendDirect { peer: to.2, text }));
            }
        }
        again
    };
    send(store, transport, again);
}

/// Run every call's clock: refreshes and expiry. Called about once a second.
pub(super) fn tick_all(store: &Arc<Mutex<Store>>) {
    let any = {
        let mut state = store.lock().expect("store mutex poisoned");
        let now = state.room_calls.now_ms();
        let keys: Vec<String> = state.room_calls.calls.keys().cloned().collect();
        let mut any = false;
        for key in keys {
            let Some(call) = state.room_calls.calls.get_mut(&key) else {
                continue;
            };
            let before = call_json(call, false);
            for gone in call.expiring(now) {
                tracing::info!(
                    target: "idfon.daemon",
                    room = %call.room,
                    peer = %gone.peer,
                    controls = gone.controls,
                    last_heard_ago_ms = (gone.last_ms > 0).then(|| now.saturating_sub(gone.last_ms)),
                    "room call member expired"
                );
            }
            let effects = call.tick(now);
            // A lost member given up on sends nothing, but the app hears.
            if effects.is_empty() && call_json(call, false) == before {
                continue;
            }
            any |= !effects.is_empty();
            let call = call.clone();
            let identity = key
                .split_once(':')
                .map(|(identity, _)| identity.to_string())
                .unwrap_or_default();
            apply(&mut state, &identity, &call, effects, Some(before));
        }
        drop_unused(&mut state);
        any
    };
    if any {
        flush_live(store);
    }
}

/// A received message, under the store lock. Feeds room controls from room
/// members to the room's call; ignores everything else. Returns whether the
/// message was a room control.
/// `levels`: the sender's, when the control came straight from their device.
pub(super) fn on_received(
    state: &mut Store,
    identity: &str,
    sender: &str,
    conversation: Option<&str>,
    text: &str,
    levels: Option<Levels>,
) -> bool {
    if !is_room_call_control(text) {
        return false;
    }
    let Some(control) = RoomCallControl::decode(text) else {
        return true;
    };
    let Some(room) = state
        .rooms
        .iter()
        .find(|room| room.identity == identity && room.id == control.room)
        .cloned()
    else {
        return true;
    };
    // The control must travel on its own room's channel, from one of its members.
    if conversation != Some(room.id.as_str()) || !room.members.iter().any(|member| member == sender) {
        tracing::warn!(target: "idfon.daemon", room = %room.id, sender = %sender, "room call control from outside the room; ignored");
        return true;
    }
    // Blocked: not in the call here, heard or hearing. Taken without a
    // word, like their messages.
    if crate::groups::is_blocked(state, identity, sender) {
        return true;
    }
    let now = state.room_calls.now_ms();
    let call = call_for(state, identity, &room);
    let before = call_json(call, false);
    let effects = match levels.and_then(|theirs| Levels::ours().behind(theirs)) {
        // A question is answered whatever the build: the answer says which
        // of the two has to update.
        Some(behind) if control.action != RoomCallAction::Ask => {
            call.receive_unfit(sender, &control, behind, now);
            Vec::new()
        }
        _ => call.receive(sender, &control, now),
    };
    let call = call.clone();
    // A refresh that changes nothing is the steady state: debug only.
    let changed = call_json(&call, false) != before;
    info_unless!(!changed, target: "idfon.daemon", room = %room.id, sender = %sender, action = ?control.action, people = call.people(), "room call control");
    apply(state, identity, &call, effects, Some(before));
    true
}

/// Send what the outbox holds on the live transport, if it is up. Call
/// outside the store lock.
pub(super) fn flush_live(store: &Arc<Mutex<Store>>) {
    let transport = store.lock().expect("store mutex poisoned").room_calls.live.clone();
    if let Some(transport) = transport {
        flush(store, &transport);
    }
}

/// Send what the outbox holds on `transport`. Call outside the store lock.
pub(super) fn flush(store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>) {
    let pending: Vec<Outbound> = std::mem::take(&mut store.lock().expect("store mutex poisoned").room_calls.outbox);
    send(store, transport, pending);
}

fn send(store: &Arc<Mutex<Store>>, transport: &Arc<TransportMode>, pending: Vec<Outbound>) {
    for (identity, room_id, effect) in pending {
        let (method, params) = match effect {
            Effect::SendRoom(text) => (
                "room.send",
                serde_json::json!({
                    "identity": identity,
                    "room": room_id,
                    "text": text,
                    "idempotency_key": unique_key("roomcall"),
                }),
            ),
            Effect::SendDirect { peer, text } => (
                "message.send",
                serde_json::json!({
                    "identity": identity,
                    "to": peer,
                    "text": text,
                    "conversation": room_id,
                    "idempotency_key": unique_key("roomcall"),
                }),
            ),
            _ => continue,
        };
        let request = Request {
            version: PROTOCOL_VERSION,
            id: unique_key("roomcall-req"),
            method: method.into(),
            params,
        };
        let response = if method == "room.send" {
            room_send(&request, store, Some(transport))
        } else {
            send_message(&request, store, Some(transport))
        };
        if !response.ok {
            tracing::warn!(target: "idfon.daemon", room = %room_id, method, "room call send failed");
        }
    }
}

/// Resolve the request's room for its identity: (identity id, room).
#[allow(
    clippy::result_large_err,
    reason = "the Err is the RPC Response the handler returns as is"
)]
fn find_room(request: &Request, state: &Store) -> Result<(String, idfon_protocol::Room), Response> {
    let identity_ref = request_identity(request);
    let identity_id = identity_id_of(state, &identity_ref);
    let room_ref = request_text(&request.params, "room").unwrap_or_default();
    state
        .rooms
        .iter()
        .find(|room| room.identity == identity_id && room_matches(room, &room_ref))
        .cloned()
        .map(|room| (identity_id, room))
        .ok_or_else(|| {
            error_response(
                request.id.clone(),
                &request.method,
                ErrorCode::InvalidRequest,
                format!("room not found: {room_ref}"),
                false,
            )
        })
}

/// `room.call.join { room, ticket, addr?, audio_codec? }`: join the room's call
/// (starting one if none runs) with this member's published broadcast. Returns
/// the call; `refused: "full"` when it already holds 12 people.
pub(super) fn join(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let Some(ticket) = request_text(&request.params, "ticket") else {
        return error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            "ticket is required".into(),
            false,
        );
    };
    let local = LocalJoin {
        ticket,
        addr: request_text(&request.params, "addr"),
        audio_codec: request_text(&request.params, "audio_codec"),
    };
    let call = {
        let mut state = store.lock().expect("store mutex poisoned");
        let (identity, room) = match find_room(request, &state) {
            Ok(found) => found,
            Err(response) => return response,
        };
        let now = state.room_calls.now_ms();
        let call = call_for(&mut state, &identity, &room);
        let before = call_json(call, false);
        let had_call = call.call_id.is_some();
        let effects = call.join(local, now, new_call_id);
        let call = call.clone();
        apply(&mut state, &identity, &call, effects, Some(before));
        state.save_or_warn();
        (call, !had_call)
    };
    let (call, started) = call;
    flush(store, transport);
    // `started`: this join began the room's call (no call was known), so the
    // app tells the room ("Sam started a call", a durable room message the
    // members' phones get even asleep; idfon-home docs/ux-ranking.md R6).
    success(
        request,
        serde_json::json!({ "call": call_json(&call, false), "started": started }),
    )
}

/// `room.call.leave { room }`: leave the room's call. The session goes on for
/// the others (or ends, if this was the last member and the room's `close`
/// policy says so).
pub(super) fn leave(request: &Request, store: &Arc<Mutex<Store>>, transport: Option<&Arc<TransportMode>>) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let call = {
        let mut state = store.lock().expect("store mutex poisoned");
        let (identity, room) = match find_room(request, &state) {
            Ok(found) => found,
            Err(response) => return response,
        };
        let now = state.room_calls.now_ms();
        let Some(call) = state.room_calls.calls.get_mut(&key(&identity, &room.id)) else {
            return success(request, serde_json::json!({ "call": null }));
        };
        let before = call_json(call, false);
        let effects = call.leave(now);
        let call = call.clone();
        apply(&mut state, &identity, &call, effects, Some(before));
        state.save_or_warn();
        call
    };
    flush(store, transport);
    success(
        request,
        serde_json::json!({ "call": call_json(&call, call.call_id.is_none()) }),
    )
}

/// `room.call.peer_lost { room, peer }`: the app's media link to a member
/// stayed down (`media_live_take_lost_members`). Counts as that member
/// leaving, here only; the call probes it, and a member still alive answers
/// and is back.
pub(super) fn peer_lost(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let peer = request_text(&request.params, "peer").unwrap_or_default();
    let mut state = store.lock().expect("store mutex poisoned");
    let (identity, room) = match find_room(request, &state) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let now = state.room_calls.now_ms();
    let Some(call) = state.room_calls.calls.get_mut(&key(&identity, &room.id)) else {
        return success(request, serde_json::json!({ "call": null }));
    };
    let before = call_json(call, false);
    let heard = call.heard().into_iter().find(|heard| heard.peer == peer);
    tracing::info!(
        target: "idfon.daemon",
        room = %room.id,
        peer = %peer,
        member = heard.is_some(),
        last_heard_ago_ms = heard.filter(|heard| heard.last_ms > 0).map(|heard| now.saturating_sub(heard.last_ms)),
        "room call member lost (media link down)"
    );
    let effects = call.peer_lost(&peer, now);
    let call = call.clone();
    apply(&mut state, &identity, &call, effects, Some(before));
    drop(state);
    match transport {
        Some(transport) => flush(store, transport),
        None => flush_live(store),
    }
    success(
        request,
        serde_json::json!({ "call": call_json(&call, call.call_id.is_none()) }),
    )
}

/// `room.call.status { room }`: the room's call as this member sees it, or null.
pub(super) fn status(request: &Request, store: &Arc<Mutex<Store>>) -> Response {
    let mut state = store.lock().expect("store mutex poisoned");
    let (identity, room) = match find_room(request, &state) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let now = state.room_calls.now_ms();
    let call = state.room_calls.calls.get(&key(&identity, &room.id));
    let liveness = call.map(|call| liveness_json(call, now));
    let call = call.map(|call| call_json(call, false));
    success(request, serde_json::json!({ "call": call, "liveness": liveness }))
}

/// How long [`check`] waits for the others: someone in a call has their idfon
/// awake, so by then an answer has come over a relay too.
const CHECK_MS: u64 = if cfg!(test) { 600 } else { 6_000 };

/// `room.call.check { room }`: whether the room's call runs, asked of its
/// members, for an app about to act on old news of it: a "started a call"
/// notification can be opened long after the call, on a phone that slept
/// through its end. Answers `{ call, running }`: `true`, someone is in it;
/// `false`, those who answered are not; `null`, nobody answered. A member
/// this side had listed who doesn't answer is off the roster until heard.
///
/// WARNING: Regression Zone. Only answers count, never that a member was just
/// heard: a phone that wakes reads their old join first, and their leave a
/// moment later.
pub(super) async fn check(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let Some(transport) = transport else {
        return transport_not_ready(request);
    };
    let (identity, room, others, question) = {
        let mut state = store.lock().expect("store mutex poisoned");
        let (identity, room) = match find_room(request, &state) {
            Ok(found) => found,
            Err(response) => return response,
        };
        let now = state.room_calls.now_ms();
        let me = self_peer(&state, &identity);
        let others: Vec<String> = room
            .members
            .iter()
            .filter(|member| **member != me && !crate::groups::is_blocked(&state, &identity, member))
            .cloned()
            .collect();
        let call = call_for(&mut state, &identity, &room);
        // This side is in it, or it stays open with nobody in it.
        if call.joined.is_some() || call.stays_open() {
            let call = call_json(call, false);
            return success(request, serde_json::json!({ "call": call, "running": true }));
        }
        let (question, ask) = call.ask(now, new_call_id);
        state.room_calls.outbox.push((identity.clone(), room.id.clone(), ask));
        (identity, room, others, question)
    };
    flush(store, transport);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(CHECK_MS);
    loop {
        let is_late = tokio::time::Instant::now() >= deadline;
        if let Some(answer) = checked(store, &identity, &room, &others, question, is_late) {
            tracing::info!(target: "idfon.daemon", room = %room.id, asked = others.len(), running = %answer["running"], "room call checked");
            return success(request, answer);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// [`check`]'s answer, once someone says they are in the call, all `others`
/// have answered or it `is_late`.
fn checked(
    store: &Arc<Mutex<Store>>,
    identity: &str,
    room: &idfon_protocol::Room,
    others: &[String],
    question: u64,
    is_late: bool,
) -> Option<serde_json::Value> {
    let mut state = store.lock().expect("store mutex poisoned");
    let state = &mut *state;
    let now = state.room_calls.now_ms();
    let Some(call) = state.room_calls.calls.get_mut(&key(identity, &room.id)) else {
        // Nothing kept: nobody has answered.
        return is_late.then(|| serde_json::json!({ "call": null, "running": null }));
    };
    let (answered, silent): (Vec<&String>, Vec<&String>) =
        others.iter().partition(|peer| call.has_answered(peer, question));
    let is_in = call.joined.is_some()
        || !call.needs_update().is_empty()
        || answered.iter().any(|peer| call.members.contains_key(*peer));
    if !is_in && !silent.is_empty() && !is_late {
        return None;
    }
    let running = if is_in {
        Some(true)
    } else {
        (!answered.is_empty()).then_some(false)
    };
    if !is_in {
        let before = call_json(call, false);
        let mut effects = Vec::new();
        for peer in silent {
            effects.extend(call.peer_lost(peer, now));
        }
        let call = call.clone();
        apply(state, identity, &call, effects, Some(before));
    }
    let call = state.room_calls.calls.get(&key(identity, &room.id));
    let call = call.map(|call| call_json(call, false));
    Some(serde_json::json!({ "call": call, "running": running }))
}

/// The refreshes behind the roster, and the members lost by media still
/// being probed, for diagnostics (`room.call.status` only: they change with
/// every refresh, so no event carries them). Ages in ms; `null`: never.
fn liveness_json(call: &RoomCall, now: u64) -> serde_json::Value {
    let ago = |at: u64| (at > 0).then(|| now.saturating_sub(at));
    let (sent, last_sent) = call.refreshes();
    let heard: Vec<serde_json::Value> = call
        .heard()
        .into_iter()
        .map(|heard| {
            serde_json::json!({
                "peer": heard.peer,
                "controls": heard.controls,
                "last_ago_ms": ago(heard.last_ms),
            })
        })
        .collect();
    serde_json::json!({
        "refreshes_sent": sent,
        "last_sent_ago_ms": ago(last_sent),
        "heard": heard,
        "probing": call.lost().collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(id: &str, close: &str) -> idfon_protocol::Room {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "identity": crate::DEFAULT_IDENTITY,
            "members": [],
            "policies": {"close": close},
        }))
        .unwrap()
    }

    /// Someone whose build can't share the call is named, not played, and the
    /// call goes on for the others.
    #[test]
    fn a_member_whose_build_does_not_fit_is_named_not_played() {
        let dir = std::env::temp_dir().join(format!("idfon-room-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = Store::load(&dir).unwrap();
        let identity = state.identities[0].id.clone();
        let identity = identity.as_str();
        let mut group = room("r-1", "never");
        group.members = vec!["bob".into(), "cy".into()];
        group.identity = identity.into();
        state.rooms.push(group);
        let ours = Levels::ours();
        let newer = Levels {
            speaks: ours.speaks + 2,
            least: ours.speaks + 1,
        };
        let mut hear = |member: &str, action, seq, levels| {
            let mut control = RoomCallControl::bare(action, "r-1", "c1", seq);
            control.since = Some(1);
            control.ticket = Some(format!("ticket-{member}"));
            assert!(on_received(
                &mut state,
                identity,
                member,
                Some("r-1"),
                &control.encode(),
                levels
            ));
            let last = state.events.iter().next_back().unwrap().data.clone();
            (last["members"].as_array().unwrap().len(), last["needs_update"].clone())
        };
        use idfon_protocol::room_call::RoomCallAction::{Join, Leave};
        assert_eq!(hear("bob", Join, 1, Some(ours)), (1, serde_json::json!({})));
        assert_eq!(hear("cy", Join, 1, Some(newer)), (1, serde_json::json!({"cy": "us"})));
        assert_eq!(hear("cy", Leave, 2, Some(newer)), (1, serde_json::json!({})));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Setting the clock during a call neither expires its members nor stops
    /// this side's refreshes, and sleep counts: the calls' time follows the
    /// steady clock from the wall time it began at.
    #[test]
    fn setting_the_clock_neither_expires_a_call_nor_stops_its_refreshes() {
        const HOUR: u64 = 3_600_000;
        let mut clock = CallClock::default();
        let (wall, steady) = (1_800_000_000_000, 5_000);
        let start = clock.read(false, wall, steady);
        assert_eq!(start, wall, "join times are wall times, which members compare");
        let mut call = RoomCall::new("r-1", "me", Close::Never);
        let me = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        call.join(me, start, || "call-1".into());
        let mut control = RoomCallControl::bare(RoomCallAction::Join, "r-1", "call-1", 1);
        control.ticket = Some("ticket-bob".into());
        call.receive("bob", &control, start);
        // Past the first minute's announcements.
        for step in 1..=61 {
            call.tick(clock.read(true, wall + step * 1_000, steady + step * 1_000));
        }

        call.tick(clock.read(true, wall + HOUR, steady + 62_000));
        assert_eq!(call.members.len(), 1, "set forward: Bob stays");
        let sent = |call: &RoomCall| call.refreshes().0;
        let before = sent(&call);
        call.tick(clock.read(true, wall - HOUR, steady + 185_000));
        assert_eq!(sent(&call), before + 1, "set back: the refresh still goes out");
        call.tick(clock.read(true, wall, steady + 185_000 + 301_000));
        assert!(call.members.is_empty(), "five minutes asleep are five minutes unheard");

        assert_eq!(
            clock.read(false, wall + HOUR, steady),
            wall + HOUR,
            "the next call starts afresh"
        );
        let (first, second) = (steady_ms(), steady_ms());
        assert!(first > 0 && second >= first);
    }

    /// Someone taken out of a group stayed in its running call until they
    /// expired; and leaving a group left you in its call.
    #[test]
    fn out_of_the_group_is_out_of_its_call() {
        let dir = std::env::temp_dir().join(format!("idfond-room-out-{}", wall_ms()));
        let mut state = Store::load(&dir).unwrap();
        let identity = crate::DEFAULT_IDENTITY;
        let mut group = room("r-1", "empty");
        group.members = vec!["bob".into(), "cy".into()];
        state.rooms.push(group.clone());
        let me = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        call_for(&mut state, identity, &group).join(me, wall_ms(), || "call-1".into());
        let join = |member: &str, seq| {
            let mut control = RoomCallControl::bare(RoomCallAction::Join, "r-1", "call-1", seq);
            control.ticket = Some(format!("ticket-{member}"));
            control.encode()
        };
        let members = |state: &Store| -> Vec<String> {
            state.room_calls.calls[&key(identity, "r-1")]
                .members
                .keys()
                .cloned()
                .collect()
        };
        for member in ["bob", "cy"] {
            assert!(on_received(
                &mut state,
                identity,
                member,
                Some("r-1"),
                &join(member, 1),
                None
            ));
        }
        assert_eq!(members(&state), ["bob", "cy"]);

        let events = state.events.len();
        group.members = vec!["bob".into()];
        state.rooms[0] = group.clone();
        room_changed(&mut state, &group);
        assert_eq!(members(&state), ["bob"]);
        assert_eq!(state.events[events].r#type, "room.call.updated");
        on_received(&mut state, identity, "cy", Some("r-1"), &join("cy", 2), None);
        assert_eq!(members(&state), ["bob"], "and does not get back in");

        state.room_calls.outbox.clear();
        assert!(leave_room(&mut state, identity, "r-1"));
        assert!(state.room_calls.calls[&key(identity, "r-1")].joined.is_none());
        assert_eq!(state.room_calls.outbox.len(), 1, "the others are told");
        assert!(!leave_room(&mut state, identity, "r-1"), "once");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An app that leaves a call once this side is alone in it must tell
    /// someone who left from someone whose link broke: the second is `lost`
    /// until the probes give up, and giving up is told too.
    #[test]
    fn the_app_hears_who_is_lost_and_when_they_are_given_up_on() {
        let dir = std::env::temp_dir().join(format!("idfond-room-lost-{}", wall_ms()));
        let mut state = Store::load(&dir).unwrap();
        let identity = crate::DEFAULT_IDENTITY;
        let mut group = room("r-1", "empty");
        group.members = vec!["bob".into(), "cy".into()];
        state.rooms.push(group.clone());
        let me = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        let now = state.room_calls.now_ms();
        call_for(&mut state, identity, &group).join(me, now, || "call-1".into());
        let control = |action, member: &str, seq| {
            let mut control = RoomCallControl::bare(action, "r-1", "call-1", seq);
            control.ticket = Some(format!("ticket-{member}"));
            control.encode()
        };
        for member in ["bob", "cy"] {
            let join = control(RoomCallAction::Join, member, 1);
            assert!(on_received(&mut state, identity, member, Some("r-1"), &join, None));
        }
        let call = state.room_calls.calls.get_mut(&key(identity, "r-1")).unwrap();
        call.peer_lost("bob", now);
        let leave = control(RoomCallAction::Leave, "cy", 2);
        on_received(&mut state, identity, "cy", Some("r-1"), &leave, None);
        let last = |state: &Store| state.events.iter().next_back().unwrap().data.clone();
        assert_eq!(last(&state)["members"], serde_json::json!([]));
        assert_eq!(
            last(&state)["lost"],
            serde_json::json!(["bob"]),
            "cy left, bob may be back"
        );

        // Lost longer ago than the probes go on.
        let call = state.room_calls.calls.get_mut(&key(identity, "r-1")).unwrap();
        call.receive(
            "bob",
            &RoomCallControl::decode(&control(RoomCallAction::Join, "bob", 2)).unwrap(),
            now,
        );
        call.peer_lost("bob", now.saturating_sub(EXPIRE_MS + 1));
        let events = state.events.len();
        let store = Arc::new(Mutex::new(state));
        tick_all(&store);
        let state = store.lock().unwrap();
        assert_eq!(state.events.len(), events + 1);
        assert_eq!(last(&state)["lost"], serde_json::json!([]));
        assert_eq!(last(&state)["joined"], true);
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// WARNING: Regression Zone. A group call's roster is the room's members
    /// who joined, and nothing asks whether this identity blocked one of
    /// them: the app is handed their broadcast to play and they are handed
    /// this side's. (The apps' own block lists are not asked either.)
    /// Expected to fail until a block is known here and holds in a group's
    /// call (fix/group-membership, DESIGN.md).
    #[test]
    fn a_blocked_member_is_not_in_the_group_call() {
        let dir = std::env::temp_dir().join(format!("idfond-room-blocked-{}", wall_ms()));
        let mut state = Store::load(&dir).unwrap();
        let identity = crate::DEFAULT_IDENTITY;
        let mut group = room("r-1", "empty");
        group.members = vec!["bob".into(), "cy".into()];
        state.rooms.push(group.clone());
        state.blocked_senders.push(crate::BlockedSender {
            identity: identity.into(),
            peer_id: "bob".into(),
            blocked_at: "0".into(),
            name: None,
            dropped: 0,
        });
        let me = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        call_for(&mut state, identity, &group).join(me, wall_ms(), || "call-1".into());
        for member in ["bob", "cy"] {
            let mut control = RoomCallControl::bare(RoomCallAction::Join, "r-1", "call-1", 1);
            control.ticket = Some(format!("ticket-{member}"));
            on_received(&mut state, identity, member, Some("r-1"), &control.encode(), None);
        }
        let call = &state.room_calls.calls[&key(identity, "r-1")];
        let heard: Vec<&String> = call.members.keys().collect();
        assert_eq!(heard, ["cy"], "the app plays only whom this identity has not blocked");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Blocking someone mid-call takes them off the roster at once, with a
    /// `room.call.updated` for the app (which then stops listening to them,
    /// and so drops them from its audience); unblocked, their next refresh
    /// brings them back without rejoining.
    #[test]
    fn a_block_during_a_call_takes_them_off_the_roster_at_once() {
        let dir = std::env::temp_dir().join(format!("idfond-room-block-live-{}", wall_ms()));
        let mut state = Store::load(&dir).unwrap();
        let identity = crate::DEFAULT_IDENTITY;
        let mut group = room("r-1", "empty");
        group.members = vec!["bob".into(), "cy".into()];
        state.rooms.push(group.clone());
        let me = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        call_for(&mut state, identity, &group).join(me, wall_ms(), || "call-1".into());
        let hear = |state: &mut Store, member: &str, at: u64| {
            let mut control = RoomCallControl::bare(RoomCallAction::Join, "r-1", "call-1", at);
            control.ticket = Some(format!("ticket-{member}"));
            on_received(state, identity, member, Some("r-1"), &control.encode(), None);
        };
        hear(&mut state, "bob", 1);
        hear(&mut state, "cy", 1);
        let roster = |state: &Store| -> Vec<String> {
            state.room_calls.calls[&key(identity, "r-1")]
                .members
                .keys()
                .cloned()
                .collect()
        };
        let updates = |state: &Store| {
            state
                .events
                .iter()
                .filter(|event| event.r#type == "room.call.updated")
                .count()
        };
        assert_eq!(roster(&state), ["bob", "cy"]);
        let before = updates(&state);
        state.blocked_senders.push(crate::BlockedSender {
            identity: "*".into(),
            peer_id: "bob".into(),
            blocked_at: "0".into(),
            name: None,
            dropped: 0,
        });
        blocks_changed(&mut state);
        assert_eq!(roster(&state), ["cy"]);
        assert_eq!(updates(&state), before + 1, "the app hears of it");
        hear(&mut state, "bob", 2);
        assert_eq!(roster(&state), ["cy"], "and his controls change nothing");
        state.blocked_senders.clear();
        blocks_changed(&mut state);
        hear(&mut state, "bob", 3);
        assert_eq!(roster(&state), ["bob", "cy"], "unblocked: back at his next control");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Calls nothing keeps are dropped on the clock: an idle one, and any
    /// whose room is gone (left or deleted), even mid-session. A call in
    /// progress stays, and its room setting is read again on every use.
    #[test]
    fn unused_calls_are_dropped_and_settings_read_fresh() {
        let dir = std::env::temp_dir().join(format!("idfond-room-calls-{}", wall_ms()));
        let mut state = Store::load(&dir).unwrap();
        let identity = crate::DEFAULT_IDENTITY;
        let (idle, live, gone) = (
            room("r-idle", "empty"),
            room("r-live", "empty"),
            room("r-gone", "empty"),
        );
        state.rooms.extend([idle.clone(), live.clone(), gone.clone()]);
        call_for(&mut state, identity, &idle);
        let join = || LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        call_for(&mut state, identity, &live).join(join(), wall_ms(), || "call-1".into());
        call_for(&mut state, identity, &gone).join(join(), wall_ms(), || "call-2".into());
        state.rooms.retain(|room| room.id != "r-gone");
        drop_unused(&mut state);
        let mut kept: Vec<&String> = state.room_calls.calls.keys().collect();
        kept.sort();
        assert_eq!(kept, [&key(identity, "r-live")]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
