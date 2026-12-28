//! Group-call signaling on a room's channel.
//!
//! A group call is a live session inside a room, at most one per room, named
//! by `call_id`. Members announce themselves with `IDFON-LIVE/1` controls that
//! carry a `room=` line:
//!
//! ```text
//! IDFON-LIVE/1
//! action=join            (join | leave | full | ask)
//! room=<room id>
//! call_id=<session id>
//! inc=<n>                (the sender's incarnation: new after a restart)
//! seq=<n>                (per sender and incarnation, increasing: stale and
//!                         duplicate controls are dropped)
//! since=<ms>             (when the sender joined: the cap's order)
//! ticket=<broadcast ticket>
//! addr=<base64 of the dial address JSON>
//! audio_codec=liquid
//! reply=1                (a roster reply or refresh, which is answered only by
//!                         members who did not know the sender)
//! asked=<n>              (an answer to a question: the `seq` of that `ask`)
//! needs=a,b              (policies the sender follows that nobody can safely
//!                         ignore; no line: none)
//! ```
//!
//! The rules, each checked by the simulator (`tests/room_call_sim.rs`) under
//! latency, reordering, loss, duplicates, partitions and crashes:
//!
//! - **Join** goes to the room. Every joined member answers the joiner
//!   directly with its own join (`reply=1`), so a late joiner learns the
//!   roster without a roster service. A member already in that joins with new
//!   media announces it the same way and keeps its place (`since`).
//! - **Leave** goes to the room. Losing a member's media transport counts as
//!   one locally, and the lost member is probed: a direct join every
//!   [`PROBE_MS`] that a live member answers, so a loss on our side (a tunnel,
//!   a stuck leg) heals in seconds instead of waiting for a refresh.
//! - **Ask** goes to the room from someone outside the call, who wants to know
//!   whether it still runs. Who is in answers directly with its join, everyone
//!   else with a leave, and `asked` tells that answer from an older control
//!   still on its way. A build that doesn't know it ignores it.
//! - **Order.** Each sender's controls carry an increasing `seq`; a receiver
//!   drops anything not newer than the last it saw from that sender, so a
//!   join delayed behind its own leave cannot resurrect the member. `seq`
//!   compares only within one incarnation (`inc`): a member that restarts,
//!   even with its clock set back, starts a new one and is heard at once.
//! - **Refresh and expiry.** A joined member re-announces its join
//!   [`ANNOUNCE_AFTER_JOIN_MS`] after joining (everyone answers, so a join or
//!   answer lost at the start heals within seconds), then re-sends it every
//!   [`REFRESH_MS`] as a reply; whoever did not know it answers. Members not
//!   heard for [`EXPIRE_MS`] are dropped. Together they heal lost joins and
//!   leaves, partitions, and crashes nobody noticed. The refresh is slow on
//!   purpose (idfon-home #128: at 10 s it was ~80% of a quiet room's data):
//!   while members play each other, a dead phone leaves through its media
//!   transport (above), not through expiry.
//! - **Glare.** Sessions started at once resolve to the lexically smallest
//!   `call_id`; members of the other one re-join under it. One sender moves
//!   the call at most [`MAX_MOVES`] times per [`EXPIRE_MS`]: every move cuts
//!   the sound and has everyone announce again, and a member could name a
//!   smaller id for ever.
//! - **Cap: 12 people, by join time.** Every member orders the call by
//!   (`since`, peer id), the same everywhere, and only the first 12 are in.
//!   One ranked out withdraws and is told why (`full`, also sent as advice).
//! - **Close** is a policy the members share ([`crate::policy`]): the session
//!   ends when the last member leaves, or stays open empty and a later join
//!   re-enters the same `call_id`.
//! - **Needs.** A join that names a policy this build doesn't follow is no
//!   member here, neither heard nor hearing: this build has to update.
//!
//! [`RoomCall`] is the per-room state machine. It does no I/O and reads no
//! clock: the caller passes the time, checks that a control's sender belongs
//! to the room, feeds it in, calls [`RoomCall::tick`] about once a second, and
//! carries out the returned [`Effect`]s.

use std::collections::BTreeMap;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::level::Behind;
use crate::policy::{self, Close};

pub const LIVE_PREFIX: &str = "IDFON-LIVE/1\n";

/// People a call holds at most, including this member.
pub const MAX_CALL_MEMBERS: usize = 12;
/// How often a joined member re-announces itself, once its first minute is over.
pub const REFRESH_MS: u64 = 120_000;
/// How long a member may go unheard before it is dropped: two refreshes and
/// a margin, so one lost refresh drops nobody.
pub const EXPIRE_MS: u64 = 300_000;
/// After joining, a member re-announces at these ages (answered by everyone):
/// a join or an answer lost around the join heals here, not at a refresh.
pub const ANNOUNCE_AFTER_JOIN_MS: [u64; 3] = [10_000, 30_000, 60_000];
/// How often a member lost by its media transport is probed, for
/// [`EXPIRE_MS`] after the loss.
pub const PROBE_MS: u64 = 30_000;
/// Moves to a smaller `call_id` one sender may cause per [`EXPIRE_MS`]. Glare
/// needs one, or a few when sessions that met before meet again; a member past
/// it is left to its own session.
pub const MAX_MOVES: u32 = 3;
/// The longest `call_id` read (ours are about 30 bytes). A member moves to a
/// smaller id than its own and repeats it in every announcement, so one near a
/// frame's size would leave no room for them.
const MAX_CALL_ID_BYTES: usize = 256;
/// The longest `ticket` and `addr` read (ours are under a kilobyte), and the
/// longest `audio_codec` (a word). Every member of a call is in each roster
/// event and in `room.call.status`: one member's megabyte in either was more
/// than one event may be, and nobody saw who was in the call.
const MAX_MEDIA_BYTES: usize = 4 * 1024;
const MAX_CODEC_BYTES: usize = 64;
/// How long a sender's last `seq` is kept after it is gone.
const SEEN_KEEP_MS: u64 = 10 * 60_000;

/// What a room-call control says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomCallAction {
    Join,
    Leave,
    Full,
    Ask,
}

/// One `IDFON-LIVE/1` control with a `room=` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomCallControl {
    pub action: RoomCallAction,
    pub room: String,
    pub call_id: String,
    /// The sender's incarnation (0: none).
    pub inc: u64,
    /// The sender's sequence number within its incarnation (0: none, accepted always).
    pub seq: u64,
    /// When the sender joined, in ms (`join` only).
    pub since: Option<u64>,
    /// The sender's broadcast ticket (`join` only).
    pub ticket: Option<String>,
    /// The sender's dial address JSON (`join` only), decoded from base64.
    pub addr: Option<String>,
    pub audio_codec: Option<String>,
    /// A roster reply or refresh: answered only by members who did not know the sender.
    pub reply: bool,
    /// The `seq` of the question this answers.
    pub asked: Option<u64>,
    /// The policies a member has to follow (`join` only).
    pub needs: Vec<String>,
}

impl RoomCallControl {
    /// A control with only its action, room, session and sequence number.
    pub fn bare(action: RoomCallAction, room: &str, call_id: &str, seq: u64) -> Self {
        Self {
            action,
            room: room.into(),
            call_id: call_id.into(),
            inc: 0,
            seq,
            since: None,
            ticket: None,
            addr: None,
            audio_codec: None,
            reply: false,
            asked: None,
            needs: Vec::new(),
        }
    }

    /// The wire text.
    pub fn encode(&self) -> String {
        let action = match self.action {
            RoomCallAction::Join => "join",
            RoomCallAction::Leave => "leave",
            RoomCallAction::Full => "full",
            RoomCallAction::Ask => "ask",
        };
        let mut text = format!(
            "{LIVE_PREFIX}action={action}\nroom={}\ncall_id={}",
            self.room, self.call_id
        );
        if self.inc != 0 {
            text.push_str(&format!("\ninc={}", self.inc));
        }
        if self.seq != 0 {
            text.push_str(&format!("\nseq={}", self.seq));
        }
        if let Some(since) = self.since {
            text.push_str(&format!("\nsince={since}"));
        }
        if let Some(ticket) = &self.ticket {
            text.push_str(&format!("\nticket={ticket}"));
        }
        if let Some(addr) = self.addr.as_ref().filter(|addr| !addr.is_empty()) {
            let addr = base64::engine::general_purpose::STANDARD.encode(addr);
            text.push_str(&format!("\naddr={addr}"));
        }
        if let Some(codec) = &self.audio_codec {
            text.push_str(&format!("\naudio_codec={codec}"));
        }
        if self.reply {
            text.push_str("\nreply=1");
        }
        if let Some(asked) = self.asked {
            text.push_str(&format!("\nasked={asked}"));
        }
        if !self.needs.is_empty() {
            text.push_str(&format!("\nneeds={}", self.needs.join(",")));
        }
        text
    }

    /// Parse a room-call control. `None` for anything else, including 1:1
    /// `IDFON-LIVE/1` controls (no `room=` line).
    pub fn decode(text: &str) -> Option<Self> {
        let body = text.strip_prefix(LIVE_PREFIX)?;
        let mut fields = BTreeMap::new();
        for line in body.lines() {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim(), value.trim());
            }
        }
        let action = match *fields.get("action")? {
            "join" => RoomCallAction::Join,
            "leave" => RoomCallAction::Leave,
            "full" => RoomCallAction::Full,
            "ask" => RoomCallAction::Ask,
            _ => return None,
        };
        let room = fields.get("room").filter(|room| !room.is_empty())?.to_string();
        let call_id = fields
            .get("call_id")
            .filter(|id| (1..=MAX_CALL_ID_BYTES).contains(&id.len()))?
            .to_string();
        let ticket = fields.get("ticket").filter(|t| !t.is_empty()).map(|t| t.to_string());
        let addr = fields.get("addr").and_then(|addr| {
            let bytes = base64::engine::general_purpose::STANDARD.decode(addr).ok()?;
            String::from_utf8(bytes).ok()
        });
        if action == RoomCallAction::Join && ticket.is_none() {
            return None;
        }
        let audio_codec = fields.get("audio_codec").map(|c| c.to_string());
        let past = |value: &Option<String>, most: usize| value.as_ref().is_some_and(|value| value.len() > most);
        if past(&ticket, MAX_MEDIA_BYTES) || past(&addr, MAX_MEDIA_BYTES) || past(&audio_codec, MAX_CODEC_BYTES) {
            return None;
        }
        Some(Self {
            action,
            room,
            call_id,
            inc: fields.get("inc").and_then(|v| v.parse().ok()).unwrap_or(0),
            seq: fields.get("seq").and_then(|v| v.parse().ok()).unwrap_or(0),
            since: fields.get("since").and_then(|v| v.parse().ok()),
            ticket,
            addr,
            audio_codec,
            reply: fields.get("reply").is_some_and(|r| *r == "1"),
            asked: fields.get("asked").and_then(|v| v.parse().ok()),
            needs: fields
                .get("needs")
                .map(|names| names.split(',').filter(|name| !name.is_empty()))
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect(),
        })
    }
}

/// Whether `text` is a room-call control (cheap check before decoding).
pub fn is_room_call_control(text: &str) -> bool {
    text.starts_with(LIVE_PREFIX) && text.lines().any(|line| line.starts_with("room="))
}

/// A remote member of the call: what subscribing to it needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallMember {
    pub peer: String,
    pub ticket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    /// When it joined, in ms: its place in the cap's order.
    #[serde(default)]
    pub since: u64,
}

/// This member's own media, given when it joins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalJoin {
    pub ticket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
}

/// What the caller must do after feeding the state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Send this text to the whole room.
    SendRoom(String),
    /// Send this text to one peer directly.
    SendDirect { peer: String, text: String },
    /// Start playing this member (this side is in the call).
    Subscribe(CallMember),
    /// Stop playing this member.
    Unsubscribe(String),
    /// The session ended: its last member is gone.
    Ended,
}

/// Why this side is not in the call although it asked to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The call already had 12 people who joined earlier.
    Full,
}

/// The last control seen from a sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    inc: u64,
    seq: u64,
    at_ms: u64,
    /// Controls accepted from this sender (stale ones aren't counted).
    #[serde(default)]
    heard: u64,
    /// The last of this side's questions they answered (its `seq`).
    #[serde(default)]
    answered: u64,
}

/// What this side has heard from one member of the call, for diagnostics:
/// a dropped member's count and last time say whether its refreshes stopped
/// or never came. Not part of the roster, so it changes no event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Heard {
    pub peer: String,
    /// Controls accepted from it: joins, refreshes, replies.
    pub controls: u64,
    /// When the last one arrived, in ms (0: never).
    pub last_ms: u64,
}

/// One room's call session, as this member sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomCall {
    pub room: String,
    /// This member's peer id, as others see it: the cap's tie-break.
    #[serde(default)]
    pub me: String,
    /// The live session, or `None` when no call runs in the room.
    pub call_id: Option<String>,
    /// This member's media while it is in the call.
    pub joined: Option<LocalJoin>,
    /// When this member joined, in ms.
    #[serde(default)]
    pub since: u64,
    /// When this member's current media was first announced, in ms: when it
    /// joined, or joined again with new media. [`ANNOUNCE_AFTER_JOIN_MS`]
    /// counts from here.
    #[serde(default)]
    media_since: u64,
    /// Remote members in the call, by peer id. Tracked even while this side is
    /// not in the call, so the app can show "call in progress (3)".
    pub members: BTreeMap<String, CallMember>,
    /// When it is over: the group's policy.
    #[serde(default)]
    close: Close,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refusal>,
    /// Refused for a full call but still wanting in: joins by itself when a
    /// seat opens (until this side leaves).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<LocalJoin>,
    #[serde(default)]
    seen: BTreeMap<String, Seen>,
    #[serde(default)]
    next_seq: u64,
    /// This instance's incarnation: the clock at its first control (0 until then).
    #[serde(default)]
    inc: u64,
    #[serde(default)]
    last_refresh_ms: u64,
    /// Refreshes this side has sent (re-announcements included).
    #[serde(default)]
    refreshes_sent: u64,
    /// Members dropped because their media transport was lost, still probed:
    /// peer id to (lost at, last probe), in ms.
    #[serde(default)]
    lost: BTreeMap<String, (u64, u64)>,
    /// Moves to a smaller `call_id` by the sender that caused them: when the
    /// first one was, in ms, and how many ([`MAX_MOVES`]).
    // carried-state: scope=room, ends=tick() drops an entry EXPIRE_MS after its first move
    #[serde(default)]
    moves: BTreeMap<String, (u64, u32)>,
    #[serde(default, skip)]
    last_withdrawn: Option<LocalJoin>,
    /// People in the call whose build can't share one with ours
    /// ([`crate::level`]): who has to update, and when they last said they
    /// are in. Not members: nothing of theirs would play.
    // carried-state: scope=room, ends=their leave, a join that fits, or tick() EXPIRE_MS after the last
    #[serde(default, skip)]
    needs_update: BTreeMap<String, (Behind, u64)>,
}

impl RoomCall {
    pub fn new(room: impl Into<String>, me: impl Into<String>, close: Close) -> Self {
        Self {
            room: room.into(),
            me: me.into(),
            call_id: None,
            joined: None,
            since: 0,
            media_since: 0,
            members: BTreeMap::new(),
            close,
            refused: None,
            waiting: None,
            seen: BTreeMap::new(),
            next_seq: 0,
            inc: 0,
            last_refresh_ms: 0,
            refreshes_sent: 0,
            lost: BTreeMap::new(),
            moves: BTreeMap::new(),
            last_withdrawn: None,
            needs_update: BTreeMap::new(),
        }
    }

    /// Nothing left to keep: no session, this side neither in nor waiting,
    /// no member, lost member or recently gone sender (whose last `seq`
    /// still turns away a late duplicate). The daemon drops an idle call;
    /// the next use starts a fresh one.
    pub fn is_idle(&self) -> bool {
        self.call_id.is_none()
            && self.joined.is_none()
            && self.waiting.is_none()
            && self.members.is_empty()
            && self.lost.is_empty()
            && self.seen.is_empty()
            && self.needs_update.is_empty()
    }

    /// A control from someone whose build can't share this call with ours.
    /// The call goes on for everyone else: they are only named.
    pub fn receive_unfit(&mut self, sender: &str, control: &RoomCallControl, behind: Behind, now_ms: u64) {
        if control.room != self.room {
            return;
        }
        match control.action {
            RoomCallAction::Join => {
                self.needs_update.insert(sender.to_owned(), (behind, now_ms));
            }
            RoomCallAction::Leave => {
                self.needs_update.remove(sender);
            }
            RoomCallAction::Full | RoomCallAction::Ask => {}
        }
    }

    /// Who is in the call but can't be heard, or hear us, until one updates.
    pub fn needs_update(&self) -> BTreeMap<&str, Behind> {
        self.needs_update
            .iter()
            .map(|(peer, (behind, _))| (peer.as_str(), *behind))
            .collect()
    }

    /// People in the call, this side included when it is in.
    pub fn people(&self) -> usize {
        self.members.len() + usize::from(self.joined.is_some())
    }

    /// The next sequence number: increasing, and past anything this sender
    /// used before a restart (it starts from the clock).
    fn stamp(&mut self, now_ms: u64) -> u64 {
        if self.inc == 0 {
            // Mixed with the peer id so two members starting in the same ms differ.
            let salt = self
                .me
                .bytes()
                .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
            self.inc = (now_ms ^ salt.rotate_left(17)).max(1);
        }
        self.next_seq = (self.next_seq + 1).max(now_ms.saturating_mul(1_000));
        self.next_seq
    }

    fn join_control(&mut self, reply: bool, now_ms: u64) -> Option<RoomCallControl> {
        let joined = self.joined.clone()?;
        let call_id = self.call_id.clone()?;
        let seq = self.stamp(now_ms);
        Some(RoomCallControl {
            inc: self.inc,
            seq,
            since: Some(self.since),
            ticket: Some(joined.ticket),
            addr: joined.addr,
            audio_codec: joined.audio_codec,
            reply,
            ..RoomCallControl::bare(RoomCallAction::Join, &self.room, &call_id, 0)
        })
    }

    fn control(&mut self, action: RoomCallAction, call_id: &str, now_ms: u64) -> RoomCallControl {
        let seq = self.stamp(now_ms);
        RoomCallControl {
            inc: self.inc,
            ..RoomCallControl::bare(action, &self.room, call_id, seq)
        }
    }

    /// This side joins at `now_ms`, starting a session with `new_call_id` if
    /// none runs. Already in, the same media changes nothing; new media (the
    /// app left and joined while its first join was still under way) replaces
    /// the old in the same call and the same place in line. Ignored, the
    /// others kept the dead ticket and never heard this side.
    pub fn join(&mut self, local: LocalJoin, now_ms: u64, new_call_id: impl FnOnce() -> String) -> Vec<Effect> {
        if let Some(held) = &self.joined {
            if *held == local {
                return Vec::new();
            }
            self.joined = Some(local);
            self.media_since = now_ms;
            self.last_refresh_ms = now_ms;
            let join = self.join_control(false, now_ms);
            return join.map(|join| Effect::SendRoom(join.encode())).into_iter().collect();
        }
        // Everyone known joined earlier: with 12 already in, there is no seat.
        // Wait for one.
        if self.members.len() >= MAX_CALL_MEMBERS {
            self.refused = Some(Refusal::Full);
            self.waiting = Some(local);
            return Vec::new();
        }
        self.refused = None;
        self.waiting = None;
        if self.call_id.is_none() {
            self.call_id = Some(new_call_id());
        }
        self.joined = Some(local);
        self.since = now_ms;
        self.media_since = now_ms;
        self.last_refresh_ms = now_ms;
        let mut effects: Vec<Effect> = self.members.values().cloned().map(Effect::Subscribe).collect();
        if let Some(control) = self.join_control(false, now_ms) {
            effects.push(Effect::SendRoom(control.encode()));
        }
        effects
    }

    /// This side leaves. The session goes on for the others.
    pub fn leave(&mut self, now_ms: u64) -> Vec<Effect> {
        self.waiting = None;
        let mut effects = self.withdraw(now_ms);
        effects.extend(self.end_if_empty());
        effects
    }

    /// Leave without ending the session: the roster stays known. What this
    /// side had joined with is kept in `last_withdrawn` (for waiting).
    fn withdraw(&mut self, now_ms: u64) -> Vec<Effect> {
        let Some(local) = self.joined.take() else {
            return Vec::new();
        };
        self.last_withdrawn = Some(local);
        self.lost.clear();
        let mut effects: Vec<Effect> = self.members.keys().cloned().map(Effect::Unsubscribe).collect();
        if let Some(call_id) = self.call_id.clone() {
            effects.push(Effect::SendRoom(
                self.control(RoomCallAction::Leave, &call_id, now_ms).encode(),
            ));
        }
        effects
    }

    /// This side, outside the call, asks everyone whether they are in it.
    /// Returns the question's number too, for [`has_answered`](Self::has_answered).
    pub fn ask(&mut self, now_ms: u64, new_call_id: impl FnOnce() -> String) -> (u64, Effect) {
        let call_id = self.call_id.clone().unwrap_or_else(new_call_id);
        let ask = self.control(RoomCallAction::Ask, &call_id, now_ms);
        (ask.seq, Effect::SendRoom(ask.encode()))
    }

    /// Whether `peer` has answered that question, or a later one.
    pub fn has_answered(&self, peer: &str, question: u64) -> bool {
        self.seen.get(peer).is_some_and(|seen| seen.answered >= question)
    }

    /// A member's media transport is gone (the app saw its link stay down):
    /// drop it here, and probe it with a direct join at once and every
    /// [`PROBE_MS`]. A member still alive answers and is back; a dead one is
    /// forgotten [`EXPIRE_MS`] after the loss.
    pub fn peer_lost(&mut self, peer: &str, now_ms: u64) -> Vec<Effect> {
        let was_member = self.members.contains_key(peer);
        let mut effects = self.remove(peer);
        if was_member && self.joined.is_some() {
            self.lost.insert(peer.to_string(), (now_ms, now_ms));
            effects.extend(self.probe(peer, now_ms));
        }
        effects.extend(self.end_if_empty());
        effects
    }

    /// A direct join to `peer`, as an announcement: a member that hears it answers.
    fn probe(&mut self, peer: &str, now_ms: u64) -> Option<Effect> {
        let join = self.join_control(false, now_ms)?;
        Some(Effect::SendDirect {
            peer: peer.to_string(),
            text: join.encode(),
        })
    }

    /// What this member's clock asks it to announce now: `Some(false)` for a
    /// re-announcement in its first minute (everyone answers), `Some(true)`
    /// for a steady refresh (answered only by whoever did not know it).
    fn refresh_due(&self, now_ms: u64) -> Option<bool> {
        let age = now_ms.saturating_sub(self.media_since);
        for step in ANNOUNCE_AFTER_JOIN_MS {
            if age < step {
                return None;
            }
            if self.last_refresh_ms < self.media_since.saturating_add(step) {
                return Some(false);
            }
        }
        (now_ms.saturating_sub(self.last_refresh_ms) >= REFRESH_MS).then_some(true)
    }

    /// Whether the call stays open with nobody in it.
    pub fn stays_open(&self) -> bool {
        self.close == Close::Never
    }

    /// The group's policy says when the call is over: an empty one may be now.
    pub fn set_close(&mut self, close: Close) -> Vec<Effect> {
        self.close = close;
        self.end_if_empty()
    }

    /// The room's members changed: drop whoever `stays` refuses, and stop
    /// probing them.
    pub fn keep_only(&mut self, stays: impl Fn(&str) -> bool) -> Vec<Effect> {
        self.lost.retain(|peer, _| stays(peer));
        let gone: Vec<String> = self.members.keys().filter(|peer| !stays(peer)).cloned().collect();
        let mut effects: Vec<Effect> = gone.iter().flat_map(|peer| self.remove(peer)).collect();
        if !gone.is_empty() {
            effects.extend(self.end_if_empty());
        }
        effects
    }

    fn remove(&mut self, peer: &str) -> Vec<Effect> {
        if self.members.remove(peer).is_some() && self.joined.is_some() {
            vec![Effect::Unsubscribe(peer.to_string())]
        } else {
            Vec::new()
        }
    }

    /// Time passes: refresh this member's join, expire members not heard from.
    /// Call about once a second.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Effect> {
        let mut effects = Vec::new();
        for stale in self.expiring(now_ms) {
            effects.extend(self.remove(&stale.peer));
        }
        let members = &self.members;
        self.seen
            .retain(|peer, seen| members.contains_key(peer) || now_ms.saturating_sub(seen.at_ms) < SEEN_KEEP_MS);
        // A seat opened for a refused member still waiting: join now (ranked
        // by this new join time).
        if self.joined.is_none() && self.members.len() < MAX_CALL_MEMBERS {
            if let Some(local) = self.waiting.take() {
                let call_id = self.call_id.clone();
                let me = self.me.clone();
                effects.extend(self.join(local, now_ms, move || {
                    call_id.unwrap_or_else(|| format!("call-{me}-{now_ms}"))
                }));
            }
        }
        if self.joined.is_some() {
            if let Some(reply) = self.refresh_due(now_ms) {
                self.last_refresh_ms = now_ms;
                if let Some(control) = self.join_control(reply, now_ms) {
                    self.refreshes_sent += 1;
                    effects.push(Effect::SendRoom(control.encode()));
                }
            }
        }
        self.moves
            .retain(|_, (first, _)| now_ms.saturating_sub(*first) <= EXPIRE_MS);
        self.needs_update
            .retain(|_, (_, said)| now_ms.saturating_sub(*said) <= EXPIRE_MS);
        // Probe the members lost by media: forget them once probing ran out.
        self.lost
            .retain(|_, (lost_at, _)| now_ms.saturating_sub(*lost_at) <= EXPIRE_MS);
        let due: Vec<String> = self
            .lost
            .iter()
            .filter(|(_, (_, probed))| now_ms.saturating_sub(*probed) >= PROBE_MS)
            .map(|(peer, _)| peer.clone())
            .collect();
        for peer in due {
            if let Some(entry) = self.lost.get_mut(&peer) {
                entry.1 = now_ms;
            }
            effects.extend(self.probe(&peer, now_ms));
        }
        effects.extend(self.end_if_empty());
        effects
    }

    /// Members lost by their media transport and still being probed.
    pub fn lost(&self) -> impl Iterator<Item = &str> {
        self.lost.keys().map(String::as_str)
    }

    /// Members not heard for [`EXPIRE_MS`] at `now_ms`, which [`Self::tick`]
    /// drops then, with what was heard from each.
    pub fn expiring(&self, now_ms: u64) -> Vec<Heard> {
        self.heard()
            .into_iter()
            .filter(|heard| {
                self.seen
                    .get(&heard.peer)
                    .is_none_or(|seen| now_ms.saturating_sub(seen.at_ms) > EXPIRE_MS)
            })
            .collect()
    }

    /// What this side has heard from each member, by peer id.
    pub fn heard(&self) -> Vec<Heard> {
        self.members
            .keys()
            .map(|peer| {
                let seen = self.seen.get(peer);
                Heard {
                    peer: peer.clone(),
                    controls: seen.map_or(0, |seen| seen.heard),
                    last_ms: seen.map_or(0, |seen| seen.at_ms),
                }
            })
            .collect()
    }

    /// Refreshes this side has sent, and when it last sent one, in ms (0:
    /// never).
    pub fn refreshes(&self) -> (u64, u64) {
        (self.refreshes_sent, self.last_refresh_ms)
    }

    /// A control from `sender` at `now_ms`. The caller has already checked
    /// that `sender` belongs to this room; anything for another room, and
    /// anything not newer than the last control from `sender`, is ignored.
    pub fn receive(&mut self, sender: &str, control: &RoomCallControl, now_ms: u64) -> Vec<Effect> {
        if control.room != self.room {
            return Vec::new();
        }
        if control.seq != 0 {
            let stale = self
                .seen
                .get(sender)
                .is_some_and(|seen| seen.inc == control.inc && seen.seq >= control.seq);
            if stale {
                return Vec::new();
            }
        }
        let known = self.seen.get(sender).copied();
        let heard = known.map_or(0, |seen| seen.heard) + 1;
        let (inc, seq) = if control.seq != 0 {
            (control.inc, control.seq)
        } else {
            known.map_or((0, 0), |seen| (seen.inc, seen.seq))
        };
        self.seen.insert(
            sender.to_string(),
            Seen {
                inc,
                seq,
                at_ms: now_ms,
                heard,
                answered: control.asked.unwrap_or(known.map_or(0, |seen| seen.answered)),
            },
        );
        // Heard from: no longer probed (a join re-adds it, a leave ends it).
        self.lost.remove(sender);
        self.needs_update.remove(sender);
        if control.action == RoomCallAction::Join && !policy::follows(&control.needs) {
            // They follow something this build doesn't: not a member, or no
            // longer one.
            self.receive_unfit(sender, control, Behind::Us, now_ms);
            let mut effects = self.remove(sender);
            effects.extend(self.end_if_empty());
            return effects;
        }
        match control.action {
            RoomCallAction::Join => self.receive_join(sender, control, now_ms),
            RoomCallAction::Leave => {
                let mut effects = self.remove(sender);
                effects.extend(self.end_if_empty());
                effects
            }
            RoomCallAction::Full => {
                // Advice: re-rank with what is known; withdraw only if ranked out.
                if self.joined.is_none() || self.call_id.as_deref() != Some(control.call_id.as_str()) {
                    return Vec::new();
                }
                self.enforce_cap(now_ms)
            }
            RoomCallAction::Ask => {
                // The roster stays as it is: a question that comes late can
                // land after the join that followed it.
                let mut answer = self
                    .join_control(true, now_ms)
                    .unwrap_or_else(|| self.control(RoomCallAction::Leave, &control.call_id, now_ms));
                answer.asked = Some(control.seq);
                vec![Effect::SendDirect {
                    peer: sender.to_string(),
                    text: answer.encode(),
                }]
            }
        }
    }

    fn receive_join(&mut self, sender: &str, control: &RoomCallControl, now_ms: u64) -> Vec<Effect> {
        let mut effects = Vec::new();
        let adopt = |call: &mut Self| call.call_id = Some(control.call_id.clone());
        match self.call_id.clone() {
            None => adopt(self),
            // Open and empty here: nobody holds on to it, so theirs is the call.
            Some(_) if self.people() == 0 => adopt(self),
            // The answer to our question, from outside the call: theirs runs.
            // Who we list may be left over from an older one, whose end we missed.
            Some(mine) if self.joined.is_none() && control.asked.is_some() && control.call_id > mine => {
                self.members.clear();
                adopt(self);
            }
            Some(mine) if mine == control.call_id => {}
            Some(mine) if control.call_id < mine => {
                // Glare, and theirs wins: move to it and re-announce, unless
                // this sender keeps moving us. No answer either: it would
                // answer back, and so on.
                let (_, moves) = self.moves.entry(sender.to_string()).or_insert((now_ms, 0));
                if *moves >= MAX_MOVES {
                    return effects;
                }
                *moves += 1;
                if self.joined.is_some() {
                    effects.extend(self.members.keys().cloned().map(Effect::Unsubscribe));
                }
                self.members.clear();
                adopt(self);
                if let Some(join) = self.join_control(false, now_ms) {
                    effects.push(Effect::SendRoom(join.encode()));
                }
            }
            Some(_) => {
                // Glare, and ours wins: tell the joiner, who will move to ours.
                if let Some(join) = self.join_control(true, now_ms) {
                    effects.push(Effect::SendDirect {
                        peer: sender.to_string(),
                        text: join.encode(),
                    });
                }
                return effects;
            }
        }
        let member = CallMember {
            peer: sender.to_string(),
            ticket: control.ticket.clone().unwrap_or_default(),
            addr: control.addr.clone(),
            audio_codec: control.audio_codec.clone(),
            since: control.since.unwrap_or(now_ms),
        };
        let known = self.members.get(sender).cloned();
        let new = known.is_none();
        match known {
            Some(known) if known == member => {}
            Some(_) => {
                // Re-joined with new media: play the new broadcast.
                if self.joined.is_some() {
                    effects.push(Effect::Unsubscribe(sender.to_string()));
                    effects.push(Effect::Subscribe(member.clone()));
                }
                self.members.insert(sender.to_string(), member);
            }
            None => {
                if self.joined.is_some() {
                    effects.push(Effect::Subscribe(member.clone()));
                }
                self.members.insert(sender.to_string(), member);
            }
        }
        let cap = self.enforce_cap(now_ms);
        let still_member = self.members.contains_key(sender);
        effects.extend(cap);
        // Answer an announcement, or anyone who did not know us yet (a refresh
        // from a member we had missed): it learns us back.
        if still_member && (!control.reply || new) {
            if let Some(join) = self.join_control(true, now_ms) {
                effects.push(Effect::SendDirect {
                    peer: sender.to_string(),
                    text: join.encode(),
                });
            }
        }
        effects
    }

    /// Keep only the first 12 people by (join time, peer id). This side
    /// withdraws if ranked out; members ranked out are dropped and told.
    fn enforce_cap(&mut self, now_ms: u64) -> Vec<Effect> {
        let mut order: Vec<(u64, String)> = self
            .members
            .values()
            .map(|member| (member.since, member.peer.clone()))
            .collect();
        if self.joined.is_some() {
            order.push((self.since, self.me.clone()));
        }
        if order.len() <= MAX_CALL_MEMBERS {
            return Vec::new();
        }
        order.sort();
        let mut effects = Vec::new();
        let out: Vec<String> = order[MAX_CALL_MEMBERS..].iter().map(|(_, peer)| peer.clone()).collect();
        for peer in out {
            if peer == self.me {
                effects.extend(self.withdraw(now_ms));
                self.refused = Some(Refusal::Full);
                self.waiting = self.last_withdrawn.take();
                continue;
            }
            effects.extend(self.remove(&peer));
            if self.joined.is_some() {
                if let Some(call_id) = self.call_id.clone() {
                    let full = self.control(RoomCallAction::Full, &call_id, now_ms);
                    effects.push(Effect::SendDirect {
                        peer,
                        text: full.encode(),
                    });
                }
            }
        }
        effects
    }

    fn end_if_empty(&mut self) -> Vec<Effect> {
        if self.close == Close::Empty && self.people() == 0 && self.call_id.is_some() {
            self.call_id = None;
            return vec![Effect::Ended];
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_roundtrip_and_ignore_one_to_one_invites() {
        let control = RoomCallControl {
            action: RoomCallAction::Join,
            room: "r_abc".into(),
            call_id: "c1".into(),
            inc: 7,
            seq: 42,
            since: Some(1_000),
            ticket: Some("ilv1:x".into()),
            addr: Some("{\"id\":\"x\"}".into()),
            audio_codec: Some("liquid".into()),
            reply: true,
            asked: Some(7),
            needs: vec!["sends".into(), "later".into()],
        };
        let text = control.encode();
        assert!(is_room_call_control(&text));
        assert_eq!(RoomCallControl::decode(&text), Some(control));
        let one_to_one = "IDFON-LIVE/1\naction=start\nticket=ilv1:x";
        assert!(!is_room_call_control(one_to_one));
        assert_eq!(RoomCallControl::decode(one_to_one), None);
        // A join without a ticket is malformed.
        assert_eq!(
            RoomCallControl::decode("IDFON-LIVE/1\naction=join\nroom=r\ncall_id=c"),
            None
        );
        // So is one whose session id no announcement would have room for.
        let id = "0".repeat(MAX_CALL_ID_BYTES + 1);
        let long = RoomCallControl::bare(RoomCallAction::Leave, "r", &id, 1).encode();
        assert_eq!(RoomCallControl::decode(&long), None);
        // And one whose media would fill the roster everyone reads.
        let join = |ticket: usize, addr: usize, codec: usize| {
            let mut control = RoomCallControl::bare(RoomCallAction::Join, "r", "c", 1);
            control.ticket = Some("t".repeat(ticket));
            control.addr = Some("a".repeat(addr));
            control.audio_codec = Some("o".repeat(codec));
            RoomCallControl::decode(&control.encode())
        };
        assert!(join(MAX_MEDIA_BYTES, MAX_MEDIA_BYTES, MAX_CODEC_BYTES).is_some());
        assert_eq!(join(MAX_MEDIA_BYTES + 1, 1, 1), None);
        assert_eq!(join(1, MAX_MEDIA_BYTES + 1, 1), None);
        assert_eq!(join(1, 1, MAX_CODEC_BYTES + 1), None);
    }

    fn local(name: &str) -> LocalJoin {
        LocalJoin {
            ticket: format!("ilv1:{name}"),
            addr: None,
            audio_codec: None,
        }
    }

    fn sent(effects: &[Effect]) -> RoomCallControl {
        effects
            .iter()
            .find_map(|effect| match effect {
                Effect::SendRoom(text) => RoomCallControl::decode(text),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no room send in {effects:?}"))
    }

    fn join_of(who: &str, call_id: &str, seq: u64, needs: &[&str]) -> RoomCallControl {
        let mut join = RoomCallControl::bare(RoomCallAction::Join, "r", call_id, seq);
        join.ticket = Some(format!("ilv1:{who}"));
        join.needs = needs.iter().map(|name| (*name).into()).collect();
        join
    }

    /// Someone whose calls follow what this build doesn't know is no member:
    /// not played, not let in, and their call id moves nobody. A member who
    /// begins to is no longer one.
    #[test]
    fn a_join_that_needs_more_than_this_build_knows_is_no_member() {
        let mut call = RoomCall::new("r", "me", Close::Empty);
        call.join(local("me"), 1, || "c5".into());
        assert_eq!(call.receive("bob", &join_of("bob", "c1", 1, &["later"]), 2), []);
        assert_eq!((call.people(), call.call_id.as_deref()), (1, Some("c5")));
        assert_eq!(call.needs_update()["bob"], Behind::Us);
        call.receive("bob", &join_of("bob", "c5", 2, &[]), 3);
        assert_eq!((call.people(), call.needs_update().len()), (2, 0));
        let effects = call.receive("bob", &join_of("bob", "c5", 3, &["later"]), 4);
        assert_eq!(effects, [Effect::Unsubscribe("bob".into())]);
        assert_eq!((call.people(), call.needs_update()["bob"]), (1, Behind::Us));
    }

    /// Open and empty here while someone who lost it (a restart) starts
    /// another: theirs is the call, whichever id is smaller. Ignored, it did
    /// not show here until this side joined.
    #[test]
    fn an_empty_call_gives_way_to_one_with_people() {
        let mut call = RoomCall::new("r", "me", Close::Never);
        call.join(local("me"), 1, || "c1".into());
        call.leave(2);
        assert_eq!(call.call_id.as_deref(), Some("c1"), "open and empty");
        call.receive("bob", &join_of("bob", "c9", 1, &[]), 3);
        assert_eq!((call.people(), call.call_id.as_deref()), (1, Some("c9")));
    }

    #[test]
    fn a_join_delayed_behind_its_leave_is_ignored() {
        let mut b = RoomCall::new("r", "me", Close::Empty);
        let mut a = RoomCall::new("r", "me", Close::Empty);
        let join = sent(&a.join(local("a"), 1_000, || "c1".into()));
        let leave = sent(&a.leave(2_000));
        b.receive("a", &leave, 2_100);
        b.receive("a", &join, 2_200);
        assert!(b.members.is_empty(), "the stale join stays dead");
    }

    /// Joining again with new media reaches the others: the new ticket, in the
    /// same call and the same place in line, announced again as a first join
    /// is. The same media again is nothing.
    #[test]
    fn joining_again_with_new_media_replaces_the_old() {
        let mut a = RoomCall::new("r", "a", Close::Never);
        let mut b = RoomCall::new("r", "b", Close::Never);
        b.join(local("b"), 500, || "c1".into());
        let first = sent(&a.join(local("a1"), 1_000, || "c1".into()));
        b.receive("a", &first, 1_100);
        // Past the announcements of the first join.
        for second in 2..=100 {
            a.tick(second * 1_000);
        }

        let effects = a.join(local("a2"), 100_500, || "c2".into());
        assert_eq!(effects.len(), 1, "one join, to the room: {effects:?}");
        let again = sent(&effects);
        assert_eq!(again.ticket.as_deref(), Some("ilv1:a2"));
        assert_eq!((again.call_id.as_str(), again.since), ("c1", first.since));
        assert_eq!(a.since, 1_000);
        assert_eq!(a.join(local("a2"), 100_600, || "c3".into()), []);

        let heard = b.receive("a", &again, 100_700);
        assert!(heard.contains(&Effect::Unsubscribe("a".into())), "{heard:?}");
        assert_eq!(b.members["a"].ticket, "ilv1:a2");
        assert_eq!(b.members["a"].since, 1_000);
        assert_eq!(a.tick(105_000), [], "not before its time");
        assert_eq!(
            sent(&a.tick(110_500)).ticket.as_deref(),
            Some("ilv1:a2"),
            "announced again, for whoever missed it"
        );
    }

    /// Someone outside the call asks whether it runs: who is in answers with
    /// the join, who isn't with a leave, and the asker is in it for neither.
    #[test]
    fn a_question_is_answered_with_a_join_or_a_leave() {
        let mut asker = RoomCall::new("r", "cy", Close::Empty);
        let (question, Effect::SendRoom(ask)) = asker.ask(100, || "c9".into()) else {
            panic!("asked of the room");
        };
        let ask = RoomCallControl::decode(&ask).unwrap();
        let answer = |call: &mut RoomCall| {
            let effects = call.receive("cy", &ask, 200);
            let Some(Effect::SendDirect { peer, text }) = effects.last() else {
                panic!("an answer to who asked: {effects:?}");
            };
            assert_eq!(peer, "cy");
            RoomCallControl::decode(text).unwrap()
        };

        let mut out = RoomCall::new("r", "bob", Close::Empty);
        let no = answer(&mut out);
        assert_eq!(no.action, RoomCallAction::Leave);
        assert!(!asker.has_answered("bob", question));
        asker.receive("bob", &no, 300);
        assert_eq!((asker.people(), asker.has_answered("bob", question)), (0, true));

        let mut inside = RoomCall::new("r", "dee", Close::Empty);
        let mine = LocalJoin {
            ticket: "t".into(),
            addr: None,
            audio_codec: None,
        };
        inside.join(mine, 150, || "c1".into());
        // Cy joined, and the question, sent before that, comes last.
        inside.receive("cy", &join_of("cy", "c1", 1, &[]), 160);
        let yes = answer(&mut inside);
        assert_eq!((yes.action, yes.reply), (RoomCallAction::Join, true));
        assert_eq!(inside.people(), 2, "a late question takes nobody out");

        // Bob is left over from an older call, whose end the asker missed.
        asker.receive("bob", &join_of("bob", "c0", 1, &[]), 310);
        asker.receive("dee", &yes, 320);
        assert_eq!(asker.members.keys().collect::<Vec<_>>(), ["dee"]);
        assert_eq!(asker.call_id.as_deref(), Some("c1"));
    }

    /// One member naming a smaller and smaller `call_id` cut the call and had
    /// everyone announce again each time. It gets a few moves per five
    /// minutes; another member's glare still counts, and so does its own later.
    #[test]
    fn a_member_cannot_keep_moving_the_call() {
        let mut call = RoomCall::new("r", "me", Close::Never);
        call.join(local("me"), 1_000, || "c9".into());
        let mut seq = 0;
        let mut join = |call: &mut RoomCall, sender: &str, id: &str, now_ms: u64| {
            seq += 1;
            let mut control = RoomCallControl::bare(RoomCallAction::Join, "r", id, seq);
            control.ticket = Some(format!("ilv1:{sender}"));
            call.receive(sender, &control, now_ms)
        };
        for id in ["c8", "c7", "c6"] {
            assert!(!join(&mut call, "mallory", id, 2_000).is_empty());
            assert_eq!(call.call_id.as_deref(), Some(id));
        }
        join(&mut call, "bob", "c6", 2_500);
        let members = call.members.clone();
        assert_eq!(join(&mut call, "mallory", "c5", 3_000), [], "no cut, nothing sent");
        assert_eq!(call.call_id.as_deref(), Some("c6"));
        assert_eq!(call.members, members);

        join(&mut call, "bob", "c4", 4_000);
        assert_eq!(call.call_id.as_deref(), Some("c4"), "Bob's glare is his own");
        call.tick(2_000 + EXPIRE_MS + 1);
        join(&mut call, "mallory", "c3", 2_000 + EXPIRE_MS + 2);
        assert_eq!(
            call.call_id.as_deref(),
            Some("c3"),
            "five minutes on, it is heard again"
        );
    }

    #[test]
    fn the_call_counts_what_it_heard_and_sent() {
        let mut b = RoomCall::new("r", "b", Close::Never);
        let mut a = RoomCall::new("r", "a", Close::Never);
        b.join(local("b"), 0, || "c1".into());
        let join = sent(&a.join(local("a"), 0, || "c1".into()));
        b.receive("a", &join, 10);
        b.receive("a", &join, 20);
        let refresh = sent(&a.tick(REFRESH_MS));
        b.receive("a", &refresh, REFRESH_MS + 10);
        let heard = b.heard();
        assert_eq!(heard.len(), 1);
        assert_eq!(
            (heard[0].controls, heard[0].last_ms),
            (2, REFRESH_MS + 10),
            "the repeated join isn't counted"
        );
        assert_eq!(a.refreshes(), (1, REFRESH_MS));
        b.tick(REFRESH_MS + 20);
        assert_eq!(b.refreshes().0, 1, "b refreshed once too");
        // Silent past the expiry: listed with its count, then dropped.
        let late = REFRESH_MS + 10 + EXPIRE_MS + 1;
        let expiring = b.expiring(late);
        assert_eq!(expiring.len(), 1);
        assert_eq!(expiring[0].controls, 2);
        b.tick(late);
        assert!(b.members.is_empty() && b.expiring(late).is_empty());
    }

    #[test]
    fn a_silent_member_expires_and_a_refresh_brings_it_back() {
        let mut b = RoomCall::new("r", "me", Close::Never);
        let mut a = RoomCall::new("r", "me", Close::Never);
        let join = sent(&a.join(local("a"), 0, || "c1".into()));
        b.receive("a", &join, 10);
        assert_eq!(b.members.len(), 1);
        b.tick(EXPIRE_MS + 100);
        assert!(b.members.is_empty(), "expired");
        let refresh = sent(&a.tick(EXPIRE_MS + 200));
        b.receive("a", &refresh, EXPIRE_MS + 300);
        assert_eq!(b.members.len(), 1, "back on its refresh");
    }

    fn direct(effects: &[Effect], to: &str) -> Option<RoomCallControl> {
        effects.iter().find_map(|effect| match effect {
            Effect::SendDirect { peer, text } if peer == to => RoomCallControl::decode(text),
            _ => None,
        })
    }

    #[test]
    fn the_first_minute_re_announces_then_refreshes_slowly() {
        let mut a = RoomCall::new("r", "a", Close::Never);
        a.join(local("a"), 0, || "c1".into());
        let mut sends = Vec::new();
        for now in (1_000..=420_000).step_by(1_000) {
            for effect in a.tick(now) {
                if let Effect::SendRoom(text) = effect {
                    sends.push((now, RoomCallControl::decode(&text).unwrap().reply));
                }
            }
        }
        assert_eq!(
            sends,
            [
                (10_000, false),
                (30_000, false),
                (60_000, false),
                (180_000, true),
                (300_000, true),
                (420_000, true)
            ],
            "announced (answered by all) in the first minute, then a refresh every {REFRESH_MS} ms"
        );
        assert_eq!(a.refreshes().0, 6);
    }

    #[test]
    fn a_member_lost_by_media_is_probed_and_comes_back() {
        let mut a = RoomCall::new("r", "a", Close::Never);
        let mut b = RoomCall::new("r", "b", Close::Never);
        b.join(local("b"), 0, || "c1".into());
        let join = sent(&a.join(local("a"), 0, || "c1".into()));
        b.receive("a", &join, 10);
        // b's link to a stays down: a is dropped and probed at once.
        let effects = b.peer_lost("a", 1_000);
        assert!(effects.contains(&Effect::Unsubscribe("a".into())));
        assert!(b.members.is_empty());
        let probe = direct(&effects, "a").expect("a probe to a");
        assert!(!probe.reply, "an announcement: a live member answers it");
        assert_eq!(b.lost().collect::<Vec<_>>(), ["a"]);
        // a is alive (the loss was b's): it answers and is back.
        let answer = direct(&a.receive("b", &probe, 1_100), "b").expect("a answers the probe");
        let effects = b.receive("a", &answer, 1_200);
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, Effect::Subscribe(member) if member.peer == "a")));
        assert!(b.members.contains_key("a"));
        assert_eq!(b.lost().count(), 0, "heard from: no longer probed");
    }

    #[test]
    fn a_dead_member_is_probed_until_expiry_then_forgotten() {
        let mut a = RoomCall::new("r", "a", Close::Never);
        let mut b = RoomCall::new("r", "b", Close::Never);
        b.join(local("b"), 0, || "c1".into());
        let join = sent(&a.join(local("a"), 0, || "c1".into()));
        b.receive("a", &join, 10);
        b.peer_lost("a", 1_000);
        let mut probes = 1;
        for now in (2_000..=1_000 + EXPIRE_MS + 60_000).step_by(1_000) {
            probes += usize::from(direct(&b.tick(now), "a").is_some());
        }
        assert_eq!(
            probes as u64,
            EXPIRE_MS / PROBE_MS + 1,
            "one at the loss, then every {PROBE_MS} ms"
        );
        assert_eq!(b.lost().count(), 0, "forgotten after {EXPIRE_MS} ms");
        // A loss reported for someone not on the roster probes nobody.
        assert!(direct(&b.peer_lost("x", 400_000), "x").is_none());
        assert_eq!(b.lost().count(), 0);
    }

    #[test]
    fn the_cap_keeps_the_twelve_earliest() {
        let mut me = RoomCall::new("r", "me", Close::Empty);
        me.join(local("me"), 5_000, || "c1".into());
        for i in 0..12u64 {
            let control = RoomCallControl {
                since: Some(if i < 11 { i } else { 9_000 }),
                ticket: Some(format!("ilv1:{i}")),
                ..RoomCallControl::bare(RoomCallAction::Join, "r", "c1", i + 1)
            };
            me.receive(&format!("p{i:02}"), &control, 6_000);
        }
        // 11 joined before me, one after: I am 12th, p11 is out.
        assert!(me.joined.is_some());
        assert_eq!(me.members.len(), 11);
        assert!(!me.members.contains_key("p11"));
        // An earlier joiner arrives late: now I am 13th and withdraw.
        let early = RoomCallControl {
            since: Some(100),
            ticket: Some("ilv1:early".into()),
            ..RoomCallControl::bare(RoomCallAction::Join, "r", "c1", 1)
        };
        me.receive("early", &early, 6_100);
        assert!(me.joined.is_none());
        assert_eq!(me.refused, Some(Refusal::Full));
    }

    /// A call is idle only with nothing left to keep: a fresh one is; one
    /// this side joined is not, nor, after it left, while the session or a
    /// sender's last `seq` is remembered.
    #[test]
    fn a_call_is_idle_only_with_nothing_to_keep() {
        let mut call = RoomCall::new("room", "me", Close::Empty);
        assert!(call.is_idle());
        call.join(local("me"), 1_000, || "call-1".into());
        assert!(!call.is_idle(), "in the call");
        call.leave(2_000);
        assert!(call.is_idle(), "left alone: the session ended");
        let mut kept = RoomCall::new("room", "me", Close::Never);
        kept.join(local("me"), 1_000, || "call-2".into());
        kept.leave(2_000);
        assert!(!kept.is_idle(), "a room whose session stays");
    }
}
