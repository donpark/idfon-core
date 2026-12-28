# Idfon Chatrooms

> **Status:** room UI, direct fan-out, and hybrid gossip transport are implemented. Companion to
> `docs/communication-model.md` (group/broadcast modes; thread by peer +
> explicit `conversation_id`). Written 2026-09-15.

## The answer in one line

**A room is a topic id.** No `Room` entity, no membership server, no protocol
version bump: a room reuses the signed `conversation` field already on every
`MessageEnvelope`, plus the `conversation` scope already on `CapabilityGrant`.
A 1:1 chat is the degenerate room (`conversation = None`), so both paths stay
one code path and one set of verbs.

## What already exists (reuse, do not rebuild)

| idfon primitive | room role |
|---|---|
| `MessageEnvelope.conversation: Option<String>` | the room id (topic); inside `auth_bytes`, so signed and tamper-proof |
| `CapabilityGrant.conversation: Option<String>` | per-room grant scope (who may post to *this* room) |
| `message.send` / `message.receive` grants | membership is enforced by grants, not by knowing the topic |
| `capability.ticket` (subject-bound, signed) | how a non-member is admitted to one room |
| `events` / `wait` (cursors) | room timeline per identity |
| peer id (endpoint key) | message author, verified per message |

A bare topic id is a *bearer capability*. idfon's grants are the authorization
layer on top — which is why the topic does not have to stay secret to be safe.

## What a topic id does not give you

Four gaps, named up front so they are not discovered late:

1. **Membership.** A topic has subscribers, not members. You still need a local
   member set: who to deliver to, who to show, whose revocation matters.
2. **Delivery.** `message.send` is strictly one peer (`to`). A room therefore
   has two delivery paths. Small rooms use direct fan-out; larger rooms use
   `iroh-gossip` and broadcast the same signed envelope to the room topic.
3. **Confidentiality.** Messages are signed but **not payload-encrypted**;
   QUIC/TLS protects each hop only. Until the shared-key work lands, privacy is
   an unguessable room id alone.
4. **History.** Pubsub is ephemeral; rooms need retention and late-join backfill.

## Model

### Room identity

The room id is an opaque string in `conversation`. Two kinds:

- **Open room** — a human-readable topic (`idfon:room:design`). Anyone may
  address it; grants still decide whether a given peer is *listened to*.
- **Private room** — 128-bit random id (`r_<32 hex>`). Unguessable, which is
  the entire privacy story in v1 (see Confidentiality).

No registration, no directory. Two peers share a room iff they agree on the same
string — the same property blob tickets have: the address is not the
authorization.

### Membership

Membership is **local state**, never a shared list:

```
Room { id, name?, members: [peer_id], grants: [...] }
```

You add a member by granting it `message.send` **scoped to that conversation**,
or by admitting it with a `capability.ticket` bound to the room. Divergent
member lists are expected: delivery is best-effort to *your* list, and nothing
breaks when two peers disagree about who is present.

### Delivery (hybrid direct fan-out + gossip)

The daemon keeps direct fan-out as the baseline and automatically uses gossip
when a room has at least five members and its topic subscription is available,
for messages that need no member's own delivery. A durable message (every chat
message the apps send) and a group call's controls always go to each member:
over gossip nobody learns who got one, so a member whose phone slept never
got the message and its sender read "Not delivered".

- **Direct path:** one signed envelope per member over `idfon/message/1`, with
  per-recipient operations, acknowledgments, retries, and partial-failure
  visibility.
- **Gossip path:** one signed envelope is broadcast on the room's stable gossip
  topic. Receivers drop a message not signed for that room (its signed
  `conversation`), then pass it through the ordinary `message.receive`
  validation, authorization, persistence, and idempotency path.
- **Fallback:** missing subscriptions and gossip broadcast failures fall back
  to direct delivery using the same signed envelope.
- **Deduplication:** `message_id`, `idempotency_key`, and `conversation` stay
  stable across the gossip and direct paths, so receiving the same message by
  both paths does not create a second history entry.
- **Ordering:** gossip is eventual and neither path promises a cross-recipient
  total order. Each daemon orders its local timeline by its event cursor.

Gossip topics are derived as `BLAKE3(room_id)` and use Iroh's gossip ALPN on
the existing message endpoint. Topics are joined for persisted rooms and
removed when a room is left. Someone taken out of a room, or who leaves it, is
out of its call as well. Direct fan-out remains the safe behavior for
small rooms and when gossip is unavailable.

### Confidentiality — decided: shared room key

**Decision (2026-09-15): one symmetric room key per room.** Chosen over a
per-sender ratchet / MLS as the best cost-benefit at the room sizes idfon
targets.

Shape:

- **Key.** A random 32-byte `K` per room. Content is sealed with an AEAD
  (XChaCha20-Poly1305), one nonce per message.
- **Distribution.** `K` is wrapped to each member's public key (HPKE /
  sealed-box) and delivered as an ordinary peer message. Adding a member =
  wrap `K` to them; removing one = mint `K'` and re-wrap to the rest.
- **Wire.** Ciphertext rides the existing `Text` content as an `IDFON-ROOM/1`
  envelope (`nonce` + `ciphertext`, base64), matching the `IDFON-DATA/1` /
  `IDFON-LIVE/1` precedent — so **no protocol bump**. A `MessageContent`
  variant would be cleaner, but changing the type is a bump by the versioning
  discipline.
- **Signatures are unchanged.** The envelope is signed as today and only
  `content` is opaque (sign-then-encrypt), so `message.receive` still
  authenticates the author independently of the room key.

Accepted trade-offs, taken knowingly:

- **No forward secrecy.** A member who leaves still holds `K` and can read
  everything they recorded. Rotation stops *future* reads, not past ones.
- **No post-compromise healing.** If `K` leaks, traffic under `K` is readable
  until a rotation actually completes.
- **Members can read each other.** The room is a trust boundary, not a set of
  private channels.

Prerequisite (net-new): idfon identities are **Ed25519 signing keys only**
(`idfon-core`). Sealing needs key agreement, so the identity record must gain
an X25519 encryption key (or an Ed25519→X25519 conversion). Nothing above
works until that exists.

Rejected for now: **MLS / per-sender ratchet.** It buys forward secrecy and
consistent membership, but needs a delivery service that imposes total ordering
on the group — which v1 fan-out deliberately does not provide (see *Delivery*).
Not justified at the target room size; revisit if forward secrecy is required.

### History

Per-daemon local store keyed by `(peer, conversation)`. Late joiners get
**nothing** automatically; a member who wants to hand over history mints a blob
ticket (`IDFON-DATA/1`) for the room log and sends it like any attachment.
Retention is a product decision per room, not a protocol one.

## Wire shape

No protocol bump. A room turn is an ordinary envelope:

```json
{ "message_id": "…", "sender": { "peer_id": "…", "signature": "…" },
  "content": { "Text": { "text": "…" } },
  "idempotency_key": "…", "conversation": "r_3f9c…", "capability_ticket": null }
```

Shell surface (v1, additive; unknown fields stay ignorable):

| method | params | result |
|---|---|---|
| `room.create` | `{ id?, name?, members? }` | `{ room }` — generates a random id when omitted |
| `room.join` | `{ room, name?, members? }` | `{ room }` — imports a copied room id into local state |
| `room.list` | — | `{ rooms: [Room] }` |
| `room.send` | `{ room, text, idempotency_key, durable? }` | `{ operation_ids: [...], deliveries: [{ peer, operation_id }], failures }` — direct path returns one per member; gossip (never for `durable` or a call control) returns one room operation. `durable: true` (chat messages; never call controls) makes each member's send an outbox item, as for 1:1: an unreachable member's waits `queued` and goes when they next message us or on `operation.resume` (the room or the member). `deliveries` names each member's operation so the apps can ring the doorbell of a member who stays unreachable |
| `room.update` | `{ room, name?, members?, icon?, repo?, kind? }` | `{ room }` — replaces the given fields (`members` replaces the list); local only, re-joins gossip when members change. Apps announce changes to the other members themselves (the iOS app's `IDFON-GROUP/1` invite) |
| `room.leave` | `{ room }` | `{}` — local only |

`room.send` uses direct N-way `message.send` fan-out for small or unavailable
rooms, and one gossip operation for eligible larger rooms. Text, file, and voice
memo envelopes all use this same path; the daemon keeps the local member list
and transport state, and the wire envelope remains unchanged.

## The Eve agent seam

An agent joins a room the way a human does — it is a peer with a member list.
The channel address already has the right shape:

```
address = peer_id              (1:1,      conversation = None)
address = peer_id:conversation (threaded 1:1)
address = conversation         (room: N senders → one session)
```

Three 1:1-only assumptions in `integrations/eve-idfon/extension/channels/idfon.ts`
must not survive:

1. **`sessionTargets` stores one peer.** A room session needs the member set, so
   a reply fans out to members instead of back to `target.peerId`.
2. **One session per peer id.** A room session is keyed by `conversation`, with
   several `peer_id`s feeding it.
3. **`sessionAuth` from one caller.** Eve sessions carry a single principal
   today, so per-participant identity rides on each message (the signed
   `sender.peer_id` / `auth`) and the room is session *scope*, not a
   session-wide principal.

This keeps the "no agent/human distinction" rule: the agent is a member, rooms
are how members talk, and the agent's ingress ticket remains its own policy.

## Milestones

Each step is independently useful and leaves no dead surface.

1. **R0 — fan-out text (no protocol change).** Complete. `conversation`, room
   membership, grants, and direct `room.send` fan-out are implemented.
2. **R1 — Eve channel rooms.** Complete. Sessions are keyed by `conversation`,
   replies fan out to members, and the signed per-message principal is kept.
3. **R2 — hybrid gossip transport.** Complete. Rooms with at least five members
   use gossip when subscribed, with direct delivery as the fallback.
4. **R3 — room confidentiality (shared key).** Add an X25519 identity key, the
   `IDFON-ROOM/1` sealed-content envelope, and key wrap/rotation on membership
   change. Acceptance: a room where an outsider who learns the topic id still
   cannot read content.

## 1:1 equivalence

A 1:1 chat is a room of two with `conversation = None`: same envelope, same
grants, same `message.send`. Nothing in R0–R3 should add a code path that only
rooms take, or only 1:1 takes.

**Room voice calls — supported (donpark/idfon-legacy#221).** A live call is a session
inside the room (`ios-ui-design.md` §3/§7.1): any member can call the room. The
daemon runs one `RoomCall` state machine per (identity, room)
(`crates/idfon-daemon/src/room_calls.rs`, protocol in
`crates/idfon-protocol/src/room_call.rs`): `IDFON-LIVE/1` controls with `room=`
ride the room's channel, members join and leave with `room.call.join` /
`room.call.leave`, and every roster change is published as `room.call.updated`.
`room.call.join` answers `{ call, started }`: `started` when this join began the
room's call (none was known), so the app tells the room with a durable
`room.send` that a call started (members' phones get it even asleep). Joining
again with a new ticket while in the call replaces the old one for everyone,
in the same place in line; the same ticket again changes nothing.
Room control is event-driven (idfon-home #128): a member announces its join
and leave at once, re-announces 10, 30 and 60 s after joining (everyone
answers, so a join lost at the start heals there), then refreshes every 2 min.
A control is tried for 30 s and never stored, so a member whose phone slept
missed it, and the "started a call" message that woke the phone opened a group
that showed no call. So the daemon keeps the newest control to each member in
memory and sends it again when that member is next heard from, or a queued
message reaches them: a join or leave that never arrived at once, a join that
arrived over 30 s ago too, while they are not in the call (their daemon may
have restarted, and calls are not stored). Info line `room call control sent
again`.
These times run on a clock that nobody sets and that counts sleep. Sessions
started at once settle on the smallest call id; one member can move the call
that way at most 3 times in 5 min.
A connection that carried a room control stays open 2.5 min (other messages:
30 s), so each refresh rides it instead of a fresh handshake.
A member unheard for 5 min is dropped with one info line, `room call member
expired`, which gives its count and last time heard. While members play each
other, a dead phone leaves sooner, through its media: the apps poll
`media_live_take_lost_members` (a member whose link stayed down 20 s) and
report it with `room.call.peer_lost { room, peer }`. That drops the member on
this side only (info line `room call member lost`) and probes it with a direct
join every 30 s for 5 min; a member still alive answers and is back, so a loss
on our side (a tunnel) heals within 30 s of the network returning. While it is
probed the member is in the call's `lost` (peer ids) and not in `members`:
someone who left is in neither, so an app that acts on being alone in a call
can tell the two apart. `room.call.updated` tells of every change of either.
`room.call.check { room }` asks the members whether they are in the call
(`action=ask`, answered with a join or a leave), for an app acting on old news
of one: a "started a call" notification opened after the call, on a phone that
slept through its end. It answers `{ call, running }` once someone says they
are in it or everyone has answered, within 6 s: `true`; `false`, those who
answered are not in it; `null`, nobody answered, and since whoever is in a
call has idfon awake it is over too. An answer names its question (`asked=`):
a phone that wakes first reads what they said before. A listed member who
doesn't answer leaves the roster until heard. A call that stays open
(`close=never`) is never over: `true`, and nobody is asked.
`room.call.status` answers `{ call, liveness }`. `liveness` holds the
refreshes behind the roster: `refreshes_sent`, `last_sent_ago_ms`, per member
`controls` heard and `last_ago_ms`, and `probing` (members lost by media). It
is for diagnostics only, so no event carries it. The refreshes themselves log
at debug and carry no trace id.
Media is the app's: it subscribes to and drops members from that roster and
mixes them (`iroh-c-ffi/src/mixer.rs`); 1:1 calls bypass the mixer. A call holds
at most 12 members, chosen deterministically by (join time, peer id).

**Room video — one remote tile** (idfon-home `docs/group-video-tiles.md`).
The app marks the call a room (`media_call_set_room`) and publishes with
video; the camera starts off. Each member publishes a two-level ladder
(`tile` 360x640 at 150 kbps, `medium` 720x1280 at 700 kbps, encoded only
while someone watches it) and says whether its camera is on in a `camera`
track (`camera.rs`). The app reads every member's video
(`media_live_member_video`: on, off, paused or relayed) and how many tiles
this viewer may show (`media_live_tile_budget`, 0 or 1, from audio running dry
and late video; `tiles.rs`, idfon-adapt `tile_budget.rs`), and watches the
current speaker as a tile (`media_video_watch`, `media_video_unwatch`,
`media_video_watch_lead` for the call record; at most two watches, one kept a
few seconds for a quick return). `media_video_watch_focus` lifts a watch to
the focus level; the app shows no full screen view now, so nothing calls it. A watch plays only over a direct path or a private
relay: over a shared free relay it stops and the member reads `relayed`.
`media_video_camera_wanted` lets the app stop a camera nobody has watched
for 60 s. A watch whose track or session ends starts again on its own (1, 2,
4 … 30 s). The room's send rate belongs to its upload guard (idfon-adapt
`upload_guard.rs`, driven from `video_rate.rs`): when most viewers report
our video late, it withdraws the focus level, lowers the tile rate toward
100 kbps, then holds our video back (the camera track says `paused`), and
recovers in reverse after 10 s clean. Audio is never touched for video. Room
detection is unchanged: a *room* is decided **by
membership** (two or more distinct senders in a `conversation`), not by
`conversation` being set — a threaded 1:1 also sets one. Testing:
`group-call-testing.md` in idfon-home.

## Open questions

- Should `conversation` be bound to the recipient, or is one shared topic id
  enough? (Today it is one shared field.)
- Who may add/remove members — any member, or an admin role? The communication
  model wants roles; v1 has none.
- Does a room need a stable display name, or is the id the name?
- Does `room.send` dedupe by `idempotency_key` per recipient or per room?

## References

- `docs/communication-model.md` — group/broadcast modes, grants, policy.
- `docs/protocol.md` — `message.send`, grants, events, tickets.
- `docs/idfon-eve.md` — the channel address model.
- `crates/idfon-protocol/src/lib.rs` — `MessageEnvelope.conversation`,
  `CapabilityGrant.conversation`.
