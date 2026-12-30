# Idfon Daemon JSON IPC Protocol

The contract between the idfond daemon and every frontend (CLI, iOS, Android,
desktop). Reference implementation: `crates/idfon-protocol` (types) and
`crates/idfon-daemon/src/lib.rs` (dispatch). Regression coverage:
`scripts/test-cli.sh`.

Call signaling between peers rides messages and has its own page:
`live-control.md` (1:1, `IDFON-LIVE/1`).

## Transport

Unix domain socket (path ≤ ~104 bytes: device sandbox paths fit without the
longer `/tmp` fallback). Framing: 4-byte big-endian length prefix +
JSON body; one request frame expects one response frame (the daemon may send
multiple response frames for `event.list` with `follow: true` and for `event.wait`
while it holds the request until a match or timeout).

The frames are the contract, not the socket: an embedding target (the iOS
app) calls the same dispatch in-process through `idfon_request`
(`idfon_daemon::request_json`), one request frame in, one response frame out.
`events --follow`'s multi-frame stream and `daemon.shutdown` exist only on
the socket server.

## Envelope

Request:

```json
{ "version": 2, "id": "cli-1", "method": "peer.list", "params": {} }
```

- `version`: `PROTOCOL_VERSION` (currently **2**; bump on any breaking shape
  change; daemons reject mismatched versions). Version 2 replaced the closed
  capability enum with open namespaced strings.
- `id`: client-chosen, echoed in the response.
- `params`: per-method (below). The daemon fills the `identity` param with
  the session identity when it is absent or `null`.

Response:

```json
{ "version": 2, "id": "cli-1", "ok": true, "operation": "daemon.status", "result": { } }
```

Failure: `ok: false` with `error: { code, message, retryable }`. Error codes
include `invalid_request`, `capability_denied`, `cursor_too_old`,
`daemon_unavailable`.

## Method names

Every method is `noun.verb` with a singular noun (`peer.list`, `event.wait`,
`blob.put`). The canonical names and their typed params live in
`crates/idfon-protocol/src/rpc.rs`; clients build requests with
`Request::call(id, &rpc::PeerAdd { .. })` instead of hand-written JSON.
Absent optional params are omitted, never sent as `null`.

Older names are accepted as aliases on any version (`rpc::METHOD_ALIASES`).
The daemon rewrites them before dispatch, and the response's `operation`
field carries the canonical name:

| legacy | canonical |
|---|---|
| `status`, `context` | `daemon.status` |
| `identities`, `identities.compact` | `identity.list`, `identity.list.compact` |
| `peers`, `peers.compact` | `peer.list`, `peer.list.compact` |
| `events`, `events.export`, `events.sync`, `events.merge` | `event.list`, `event.export`, `event.sync`, `event.merge` |
| `wait` | `event.wait` |
| `capability.ticket`, `capability.ticket.revoke` | `access.ticket`, `access.ticket.revoke` |
| `media.resource.put`, `media.resource.fetch` | `blob.put`, `blob.get` |
| `media.live.{publish,dial,answer,stop,subscribe}`, `media.live.publishers` | `live.{publish,dial,answer,stop,subscribe}`, `live.list` |
| `media.session.{start,stop}`, `media.sessions` | `session.{start,stop}`, `session.list` |
| `files.publish` | `file.publish` |

**Peer argument.** Methods that take one peer accept it as `peer`. The
daemon copies `peer` into the key the method has always read (`ref` for
`peer.*` and `web.url`; `to` for `message.send`, `mcp.listen`, `live.dial`;
`subject` for `access.*`; `from` for `live.answer`) when that key is absent.
The typed structs still send the legacy key, so a new client works with an
older daemon. `event.list`/`event.wait` keep `peer` as their own filter.

**Identity.** The daemon fills an absent or `null` `identity` param with the
session identity.

## Methods

### Lifecycle

| method | params | result |
|---|---|---|
| `daemon.status` | — | `{ ready, daemon, protocol_version, identity: {id, name, active, public_key, endpoint_id}, ticket: [bytes], host, autostarted, clients, build: {image, stale} }` (ticket = endpoint addr ticket, JSON byte array; `host` = the executable's file name, `idfond` or the app hosting the daemon; `autostarted` = spawned by the `idfon` CLI (`IDFON_AUTOSTARTED=1`); `clients` = connected sockets, this one included; `build.stale` = the file holding the daemon code (`build.image`) changed on disk since start, so the CLI may restart an autostarted daemon that nobody else is using) |
| `daemon.shutdown` | — | `{ shutdown: true }` |
| `inbound.hold` | `{ hold }` | `{ held }` — while held, whatever arrives from others that would change the state (messages, contact requests, group and contact changes, a sync batch) is refused as `internal`, retryable, so durable sends stay in their senders' outboxes; calls don't ring. Kept in memory only, per data dir: `hold: false` or the end of the process lifts it. For an app that runs the daemon in its own process and copies its data (Transfer to New iPhone): with a daemon of its own, nothing would lift it once the client is gone. Local IPC only |

### Identity

Two identities, the named one (`default`) and the anonymous one; other
selves are tags on contacts (`docs/identity.md`). A request aimed at a
contact acts as the identity that contact is bound to; `identity` overrides.

| method | params | result |
|---|---|---|
| `identity.list` | — | `{ identities: [{id, name, active, public_key, endpoint_id, share?, anonymous?, handed_out?}] }` — `default` (`active: true`), then `anonymous` (`anonymous: true`; `handed_out: true` once its card went out); `share: "ask"` when set (absent = ok) |
| `identity.rename` | `{ name }` | your name (what your named card shows); refused for the anonymous identity |
| `identity.update` | `{ share }` | `{ identity, share }` — your sharing preference, `"ask"` (Ask Contacts Not to Share My Card) or `"ok"`; your card carries it (see "Introductions") |
| `identity.create`, `identity.delete` | — | refused (the pair is fixed) |

### Tags and visibility

See `docs/identity.md`.

| method | params | result |
|---|---|---|
| `tag.list` | — | `{ tags: [{name, hide_presence, hide_photo, count}] }` |
| `tag.set` | `{ name, hide_presence?, hide_photo? }` | `{ tag }` |
| `tag.rename` | `{ name, to }` | `{ renamed: true }` |
| `tag.delete` | `{ name }` | `{ deleted: true }` |
| `visibility.get` | — | `{ visibility: {presence, photo} }` (your defaults; never chosen: `presence` false, `photo` true) |
| `visibility.set` | `{ presence?, photo? }` | `{ visibility }` |
| `visibility.audience` | `{ aspect: "presence" \| "photo" }` | `{ aspect, peers: [id] }` — who may see it |

`peer.add` takes `tags`; `peer.update` takes `tags` (replace), `add_tag`,
`remove_tag`, and `visibility: {presence?, photo?}` (this contact's overrides).

### Peers

`ref` in every method matches peer id, name, alias, or endpoint id, and only
the strongest kind of match counts: the account id (or the handle derived from
it) first, then a name or alias, then an endpoint id. So a reference that is
some contact's id is that contact, whatever other contacts are called or claim
as their endpoints. `peer.remove` takes no endpoint id. A contact
param (`to`, `peer`, `subject`, `from`, `ref`, `peer_id`, `members`) naming a
contact only by one of its endpoint ids is taken as that contact's id.

**Device sets** (docs/multi-device.md §5). A contact's endpoints come only
from a device set its account key signed (`device_set`, a `d1.` token). A
card carries its owner's; `peer.add` and `peer.update` take one as
`device_set`. An `endpoint_id` (or `devices` entry) that no set of the
contact's account names is refused with `invalid_request`, unless it is the
account id itself and no set is known (a single-key node such as the edge
or an agent holder). Ids that are not keys take any endpoint. A card with
your own account id must name a device your account signed for
(`peer.device.add` links one without; `peer.device.update` and
`peer.device.remove` take its `ref` and `endpoint_id`). Also refused with `invalid_request`: an
`endpoint_addr` that is another endpoint's address, and someone else's card
that points at this device. An endpoint in a set that is another contact's
identity key, or one of yours, is not used. A newer set, from a card or a message, replaces the contact's
endpoints. When this device's own set changes, the daemon tells every contact
holding a set with `IDFON-DEVICES/1` (docs/chat-envelopes.md), which the
receiving daemon takes in and never surfaces.

The edge dials the ref in a URL as an endpoint, and an account key is not
one: `web.url` and the gateway's edge leg (`--prefer edge`/`auto`) put a
contact or one of your identities (by id, handle, name or alias) into the
URL as its device's endpoint id; any other ref goes in as given.

`ring_score` (integer `0..=100`) is how urgent/important **this device's**
calls to that peer are: the sender's default, sent with every call (invite
`score=` line, edge ring `score`). It is **optional**: absent means unset, and
the shell applies its default for the contact's kind (people 80, agents and
stations 50). `peer.add` without it leaves it unset; `peer.update` only changes
it when the param is present, and `"auto"` clears it. Anything else is rejected
with `invalid_request`. The legacy `call_mode` param is still accepted
(`call_kit` → 80, `bar` → 50, `auto` → unset); `call_mode` is never written.

The **receiver** decides what a score does, with its own thresholds (default
`call` 70, `notify` 30; `idfon_protocol::ring::Thresholds`):

| score | delivery |
|---|---|
| `>= call` | VoIP push → the system call UI (CallKit owns the call) |
| `>= notify` | alert push → a notification ("Incoming call") that opens the caller's chat |
| below | no push; the call shows in the chat (and in-app if open) |

A device registers its thresholds with the edge beside its push tokens and
applies the same ones to invites that arrive over iroh. Filtering abusive
contacts (e.g. a per-contact cap on the score a contact can reach you with)
belongs on this receiver side and is future work.

Migrations on load: stores from before 2026-11-17 kept an implicit `"bar"` for
every peer, cleared once (`call_mode_auto_v1`); remaining legacy `call_mode`
values fold into `ring_score` once (`ring_score_v1`).

| method | params | result |
|---|---|---|
| `peer.list` | `{ identity? }` | `{ peers: [Peer] }`, every identity's unless `identity` narrows it; Peer = `{id, identity, name, aliases, endpoint_id, endpoint_addr, ring_score?, introduced_by?, share?, ...}` |
| `peer.add` | `{ ref, id, name, endpoint_id, endpoint_addr, aliases, ring_score?, mcp_ticket?, contact_ticket?, intro? }` | `{ peer }` |

`introduced_by` = `{ peer_id, name, issued, note?, mutual }`: who introduced
this contact (from a valid `intro` at `peer.add`, or the introduction on an
accepted contact request). `share`: `"ask"` when the contact asked people not
to share their card (from their card or `IDFON-SHARE/1`); absent = ok.
See "Introductions".

`mcp_ticket` (M3) is an MCP contact ticket; when present it fills any omitted
`id`/`endpoint_id`/`endpoint_addr`/`name` and caches the ticket's
`server/discover` result. See the MCP transport section.
| `peer.update` | same as add, plus `share?` (`"ask"` \| `"ok"`) | `{ peer }` |
| `peer.remove` | `{ ref }` | `{}` — also ends everything the contact was granted (`access.grant`, or a ticket it presented); adding it again starts with no grants |
| `peer.resolve` | `{ ref }` | live channel info |
| `peer.show` / `peer.status` | `{ ref }` | `{ peer }`; `peer.status` adds `path`: `"direct"` (an open IP path to any of the peer's endpoints), `"relay"` (open only through a relay) or `"unknown"` (no recent connection, or no transport yet). A snapshot of iroh's `remote_info` on the requesting identity's endpoint, not a watcher; automatic downloads use it to weigh relay cost |
| `peer.doorbell` | `{ peer, url? }` | `{ rung }` (devices the edge pushed to) or `{ rung: 0, skipped: "recent" }` — rings the contact's message doorbell (docs/chat-envelopes.md `IDFON-DOORBELL/2`): seals our name and account id to their `doorbell_key` and posts it to `<edge>/<peer>/_push/doorbell` with our own `push.doorbell` statement (good for doorbells only). At most once per contact every ten minutes (reset when a message to them is delivered). Fails without their key or an edge (`IDFON_EDGE_URL`, or `url`). The doorbell is signed with our account key; the statement expires in ten minutes |
| `doorbell.seal` | `{ key, identity? }` | `{ sealed }` — a doorbell from this identity, sealed to `key` (base64 of a contact's `IDFON-DOORBELL/2` key) and signed with its account key (docs/chat-envelopes.md), for the apps to post from their own outbox; the account key never leaves the daemon. Local only |

#### Contact exchange (vCards)

`contact.export` wraps a contact ticket in a vCard 3.0 card and
`contact.import` unwraps one (codec: `crates/idfon-protocol/src/vcf.rs`). The
card carries the ticket twice: `X-IDFON-TICKET` (ticket token) and
`URL:idfon://add/<base64url>` — a deep link that survives an AirDrop
round-trip through the Contacts app, which strips unknown X- properties but
keeps standard `URL` fields. `peer.add` also accepts a `contact_ticket`
(ContactTicket JSON or JSON string) and names the peer from its `label` when
`name` is omitted. See [contact-exchange.md](contact-exchange.md). `contact.ticket { identity?,
direct? }` returns the bare ticket, with the same address rule.

| method | params | result |
|---|---|---|
| `contact.export` | `{ ref?, identity?, direct? }` | `{ vcard, link }`; `ref` exports that saved peer, omitted exports an identity's own card (`identity` names the line by id or name, default `default`; the anonymous identity's endpoint starts and it is marked `handed_out`); `link` is the `idfon://add/<base64url>` deep link. `relay-gate` builds put only the relay URL in the card's address: `direct: true` keeps our own IP addresses (Nearby, test tools), and a saved peer's IPs are never included |
| `contact.import` | `{ text, identity? }` | `{ peers: [Peer] }`; upserts each idfon card (aborts on a card that fails validation; idempotent); a card whose `URL` add link carries an `intro` is added with it |

#### Short links

Share Link hands out `https://idfon.net/c/<slug>` instead of the 1 KB add
link (idfon-home `docs/public-links.md`; daemon: `crates/idfon-daemon/src/links.rs`).
The edge serves the add link behind a slug to anyone, so what the daemon
publishes always has the relay URL only, `relay-gate` or not. Each `POST`
carries the identity's own statement (no subject, `link.publish`, ten
minutes); `url` overrides the edge (`IDFON_EDGE_URL`). Local only.

| method | params | result |
|---|---|---|
| `contact.link` | `{ identity?, reset?, url? }` | `{ url, slug, expires }` — publishes or refreshes the identity's own card link (`<edge>/<account>/_links/card`; the card as `contact.export` encodes it). The slug stays until `reset: true` replaces it (the old one stops working); the edge drops it 90 days after the last refresh |
| `contact.link` | `{ identity?, delete: true, url? }` | `{ deleted }` — deletes the own card link (it stops working; the edge forgets it) |
| `contact.link` | `{ link, url? }` | `{ url, slug, expires }` — a new 30-day short link for an introduction link from `contact.introduce`, made as the identity that signed the token (`identity` is not used); only a token one of your identities signed, for the card it rides with, is accepted |
| `contact.link` | `{ identity?, invite: true, url? }` | `{ url, slug, expires }` — an invite: a new 7-day short link to the identity's own card for one person (`<edge>/<account>/_links/invite`), whose add link carries a new swap token ("Swap tokens"). The daemon keeps the slug and deletes the link (`_links/invite/delete`) once the token is used. Doesn't go with `link`, `reset` or `delete`; a link the edge doesn't make keeps no token |
| `contact.resolve` | `{ url }` | `{ link, expires }` — fetches the add link behind `https://idfon.net/c/<slug>` (or the configured edge's origin; no other host, no redirects) and checks it parses; then use `contact.inspect` / `peer.add` as for any add link. A gone link (deleted, replaced, or past 30 days) fails with "This link no longer works. Ask for a new one." |

A card (`ContactTicket`) carries `share: "ask"` when its owner set Ask Before
Sharing My Card; absent = ok. Your own card carries your `identity.update`
preference; a peer's card carries the last preference you recorded for them.

#### Swap tokens

Adding someone from your invite or QR code adds you to them too, without a
message request (idfon-home `docs/contact-sharing-ux.md` 2a; daemon:
`crates/idfon-daemon/src/swaps.rs`).

- **Minted** by the card's owner, local only: `contact.link { invite: true }`
  (Share Link: works 7 days, behind a short link) or `contact.export { swap:
  true }` (the QR code on screen: works 10 minutes; the result adds
  `expires`, and `ref` is refused). A token is 32 hex characters (16 bytes
  from the OS CSPRNG). The daemon keeps only its SHA-256, the identity that
  minted it, how it went out and an invite's slug; at most 64 live tokens per
  identity (a new one drops the oldest).
- **Carried** as `swap` in the add link (`{ "contact": …, "swap": "<token>" }`;
  a malformed one, not 1–64 ASCII letters and digits, is dropped and the card
  still adds). `peer.add { …, swap }` keeps it for that contact and answers
  `{ peer, swap: true }`: the caller writes first (the apps send a greeting
  with `IDFON-FROM/1`). The daemon attaches it as `MessageEnvelope.swap` to
  every message to that contact until a message from them arrives, the
  contact is removed, or 7 days pass. Like `introduction`, `swap` is outside
  the message signature: it is a bearer secret, and whom it adds is the
  signer.
- **Used** when a message from someone who isn't a contact of the receiving
  identity carries a token that identity minted, unused and unexpired, and
  arrived over the sender's own connection (the transport's address for the
  authenticated QUIC remote, which must be the endpoint the message claims;
  room gossip drops it, so a relayed message never swaps): the signer
  becomes a contact of that identity (named as the message's
  `IDFON-FROM/1` names them, with a short id when the name is taken, else
  the short id), with `message.send` and `message.receive`, exactly as
  `request.accept` would; the token is used up; an invite's short link is
  deleted at the edge it was published to, in the background (kept and
  retried at every start until the edge answers, or until the link would
  have expired). The message then arrives as a contact's
  (`message.received`), and so does anything they wrote before, held in
  Requests (that request goes). A `contact.swapped` event says so: `data: {
  peer, via: "link" | "qr" }`.
- **A contact who brings one back** (they had you already) adds nothing; the
  token is used up and an invite's link deleted all the same.
- **Anything else adds nothing**: a used, expired or unknown token, one
  minted by the other identity, a blocked sender, or a message not over the
  sender's own connection. The message is held as a contact request (or
  refused) exactly as it would be without a token.

#### Introductions

Sharing a contact's card with someone else, signed by you (idfon-home
`docs/introductions.md`). **An introduction grants, adds or accepts
nothing**: the card is the bare card `contact.export {ref}` builds (no
capabilities, tickets, admission codes or ring grants), and the token is
context, never a credential.

**The token** (JSON; the daemon signs and checks it, apps never do):

```json
{ "v": 1,
  "introducer": "<peer id>", "introducer_name": "Don",
  "subject": "<introduced peer id>", "recipient": "<peer id>" | null,
  "issued": 1795575000, "mutual": true, "note": "Stella does our taxes",
  "sig": "<hex ed25519>" }
```

- `sig` is the introducer's ed25519 signature (its peer id is the public
  key) over `idfon-intro/1\n` followed by the compact JSON (serde_json: no
  whitespace) of the other fields in exactly this order: `v`, `introducer`,
  `introducer_name`, `subject`, `recipient`, `issued`, then `mutual` only when
  true and `note` only when present and non-empty. `recipient` is always
  written, `null` when unbound. Example of the signed bytes:
  `idfon-intro/1\n{"v":1,"introducer":"<hex>","introducer_name":"Don","subject":"<hex>","recipient":"<hex>","issued":1795579241,"note":"Stella does our taxes"}`.
  Codec: `crates/idfon-protocol/src/intro.rs`; `idfon_core::sign_introduction`
  and `verify_introduction`.
- Invalid: `v` other than 1, `note` over 280 characters (Unicode scalar
  values), `issued` more than 5 minutes in the future, or a signature that
  does not verify. There is no expiry.
- `recipient` binds the token to the person it was given to; `null` is a
  share with no known recipient (share sheet, QR, file).
- Not transitive: one introducer, one subject, at most one recipient. The
  daemon never forwards or chains a token.

**Where it rides.**

1. The add link: `idfon://add/<base64url>` of `{ "contact": <card>, "intro":
   <token> }` (beside `capability`/`auth` in the same envelope,
   `contact-exchange.md`). The vCard `contact.introduce` returns has the card
   in `X-IDFON-TICKET` and this link in `URL`.
2. `MessageEnvelope.introduction`: the token as JSON text, outside the message
   signature like `trace` (it carries its own). After `peer.add` with a valid
   `intro`, the daemon attaches the token to every message it sends that
   contact (each `message.send`, including a room's direct fan-out; not room
   gossip broadcasts) until the first message from that contact arrives. That
   state is persisted (`pending_introductions`). Older receivers ignore the
   field.

**Valid for me.** A token counts when it verifies, its `subject` is the
expected person, and its `recipient` is `null` or the expected other party:

| where | `subject` | `recipient` must be |
|---|---|---|
| `peer.add { intro }`, `contact.inspect` | the card's owner | `null` or this identity |
| a held contact request | this identity | `null` or the sender |

A token that is not valid is ignored silently: `peer.add` still adds the
contact (without `introduced_by`), a held message is still held (without an
introduction).

| method | params | result |
|---|---|---|
| `contact.introduce` | `{ ref, to?, note?, mutual? }` | `{ link, vcard, intro, share }` — `ref`'s card with a token signed by this identity, bound to `to` (a contact ref, or a 64-hex peer id) when given; `intro` is the token object; `share` is the subject's preference (`"ask"` \| `"ok"`). Only your own contacts can be introduced; `ref` = `to` and a note over 280 characters are refused. Sends nothing: a both-ways introduction is two calls with `mutual: true`, and the app sends the cards and any notice. |
| `contact.inspect` | `{ link }` | `{ contact: { peer_id, name, share }, intro?: { valid, introducer, introducer_name, introducer_is_contact, subject, recipient, addressed_to_me, issued, mutual, note } }` — reads an add link (`idfon://add/…` or `https://idfon.net/go/add/…`; a bare card link has no `intro`). `valid` means it would count for `peer.add` here (above); `addressed_to_me` = `recipient` is this identity; `introducer_is_contact` = the introducer is one of your contacts; `note` is `null` when absent. `introducer_name` is the name the introducer gave itself: show your own name for them when they are a contact. |
| `peer.add` | existing, plus `intro?` (the token object, or its JSON text) | `{ peer }` — with `introduced_by` when `intro` is valid; the token is kept to attach (above). Re-adding without `intro` keeps an earlier `introduced_by`. |
| `peer.update` | existing, plus `share?` | records a contact's preference (from their `IDFON-SHARE/1`) |
| `identity.update` | `{ share }` | your own preference; your card carries it |

Examples (ids shortened):

```json
{"method":"contact.introduce","params":{"ref":"Stella","to":"Bob","note":"Stella does our taxes"}}
→ {"link":"idfon://add/<base64url>","vcard":"BEGIN:VCARD…","share":"ask",
   "intro":{"v":1,"introducer":"<don>","introducer_name":"Don","subject":"<stella>","recipient":"<bob>","issued":1795579241,"note":"Stella does our taxes","sig":"<hex>"}}

{"method":"contact.inspect","params":{"link":"idfon://add/<base64url>"}}
→ {"contact":{"peer_id":"<stella>","name":"Stella","share":"ask"},
   "intro":{"valid":true,"introducer":"<don>","introducer_name":"Don","introducer_is_contact":true,"subject":"<stella>","recipient":"<bob>","addressed_to_me":true,"issued":1795579241,"mutual":false,"note":"Stella does our taxes"}}

{"method":"peer.add","params":{"contact_ticket":{…,"share":"ask"},"intro":{…}}}
→ {"peer":{"id":"<stella>",…,"introduced_by":{"peer_id":"<don>","name":"Don","issued":1795579241,"note":"Stella does our taxes","mutual":false},"share":"ask"}}

{"method":"peer.update","params":{"ref":"Stella","share":"ask"}} → {"peer":{…,"share":"ask"}}
{"method":"identity.update","params":{"share":"ask"}} → {"identity":"default","share":"ask"}
```

The sharing preference and the notice to the person introduced are app
envelopes (`IDFON-SHARE/1`, `IDFON-INTRO/1` in `chat-envelopes.md`); the
daemon does not interpret them. The rules for automation (introductions never
add or accept anyone; only introducers who are your contacts and people
count in a receiver's own rules; agents drop notices and preferences) are in
`identity.md`, "Introductions".

### Messaging

| method | params | result |
|---|---|---|
| `message.send` | `{ to, text, idempotency_key, capability_ticket?, retries?, durable?, deadline_ms? }` (`capability_ticket` is the holder's rcan token string) | `{ authenticated, message_id, operation_id, status: "queued" }` — returns immediately; delivery proceeds in the daemon (retries per `retries`), confirm via `operation.wait`. Sender needs a `message.send` grant for the peer (own daemon); the receiver needs `message.receive` for the sender. A successful send auto-establishes the local receive side of the reply path. `durable: true` makes it an outbox item: if every attempt fails it goes back to `queued` ("not sent yet") instead of `failed`, and is retried later (see `operation.resume`). Chat messages set it; time-bound sends (call signaling) must not. A send that is not durable has until `deadline_ms` (default 30000, at most 600000) from the request: past it no attempt starts, one under way is cut off, and the operation ends `expired` (not confirmed in time; see Operations). Its devices are dialed together, each with the whole window; with `delivery.mode` `failover` the first ack wins, so a second device may get it too. A queued send leaves with the sender's device set, swap token and introduction as they are when it is sent, and is signed again when the sending device's endpoint changed (a new phone). |
| `message.receive` | — | receive-side helper used by the transport; not called by shells. A sender who isn't a peer is held as a contact request (see "Contact requests"). |

**Refusals.** A receiver that reads a message and refuses it (bad
signature, a denied or expired capability ticket, no `message.receive`
grant, a reused idempotency key) answers with a rejected acknowledgment,
`{ message_id, status: { rejected: ApiError } }`, instead of closing the
connection. The sender's transport returns it as an error without dialing
again, and the send stops retrying: it ends `failed`, durable or not, since
the same message would be refused again. Only a refusal with
`retryable: true` is retried like an unreachable peer: the receiver could
not save it, has too many contact requests, or it is a group's message that
came before the group (next paragraph). The daemon logs `message send refused by the receiver`
with the code.

**A conversation is never a person.** An app files a message under the
`conversation` it names, so one that names a peer id (`<peer id>`, with or
without `@<card>`) is refused with `invalid_request`: a contact could put words
into the chat with another.

**A group's message before the group.** Room membership is local to each
daemon, so a member's message can reach someone who hasn't had the group's
invite yet, or whose invite didn't name that member yet. A message whose
`conversation` has a group id's shape (`r_` and 32 hex digits), from a sender
this identity doesn't know, or knows but gave no grant for it (a grant
revoked for it or for everything is not "not yet"), is refused with
`retryable: true` (`unauthorized` or `capability_denied`, "not in this group
with the sender yet") and not kept, so it waits in the sender's outbox and
arrives once the invite has. The shape alone decides: the refusal says
nothing about which groups this identity is in. A blocked stranger gets the
same answer, and a group call's controls (time-bound) are refused for good.

**A message from someone being added.** The apps add a contact with
`peer.add` and grant in calls after it. A message from a known sender who
was never given a `message.receive` grant is refused with `retryable: true`
(`capability_denied`), so it waits in the sender's outbox (14 days at most)
and arrives once the grant is there: a `peer.add` with no grant after it
keeps their messages waiting. After `access.revoke` the refusal is for good.

Outbound envelopes may carry `introduction` (an introduction token as JSON
text, unsigned like `trace`): see "Introductions".

The `event.wait`/`event.list` methods below are how received messages surface: a
`message.received` event with `data: { message_id, peer_id, endpoint_id,
conversation, idempotency_key, text }`. `endpoint_id` is the sender's device
when the message proves it (the connection's endpoint, or a room message's
claim that the sender's device set backs), else `null`: what a call's media
admits (`media_live_admit`), never `peer_id`. `message_id` is per recipient (a room send makes one
per member); `idempotency_key` is the sender's key for the message, and a room
send gives every member the same base key with a `:<member>` suffix, so apps
use the part before the first `:` to name a message (see
`docs/chat-envelopes.md`). Signaled
blob transfers ride the same path as text with an `IDFON-DATA/1` envelope
(`ticket=`, `size=` lines). Artifacts and selections use the same mechanism:
an `IDFON-ARTIFACT/1` envelope publishes a durable result and an `IDFON-REF/1`
envelope asks about part of one. A message body may carry reply text followed by
one or more trailing `IDFON-*/1` envelopes; see `docs/idfon-artifacts.md`.

Contact changes surface the same way: `peer.created`, `peer.updated` and
`peer.removed`, each with `data: { peer }`, whichever client made the change.
The apps wait on these together with `message.received` (`types`) and refresh
every list that keeps a copy of the contacts.

### Events

Events are persisted per identity, FIFO, with monotonically increasing
`cur_<20 digits>` cursors, retained up to `EVENT_RETENTION`. Messages surface
as `message.received`; a message held from a sender who isn't a peer surfaces
as `contact.request` (see "Contact requests").

| method | params | result |
|---|---|---|
| `event.list` | `{ follow?, after?, type?, types?, peer?, identity? }` | `{ events: [Event] }`, every identity's unless `identity` narrows it (`types`: any of these types); Event = `{ event_id, cursor, type, timestamp, identity, data }`. `after` earlier than the oldest retained cursor, or later than the newest (a cursor saved from another store, e.g. before an iCloud restore), → `cursor_too_old` error, whose message names the cursor: read again without `after`; empty-string `after` is allowed and means "from the start". `follow: true` streams responses as events arrive, and stops after an error. A page carries at most about 1 MiB of events (a response is one frame) and always at least one: with `after`, the oldest ones after the cursor; without, the newest ones. `more: true` says matching events were left out: read on with `after` = the last event's cursor. `cursor` is how far the page read, events that did not match included: pass it as the next `after`, or a filter that rarely matches falls behind the retained history. An event no frame can carry arrives with `data` = `{ "oversized": true }`. |
| `event.wait` | same as `event.list` + `timeout_ms` (default 30000, max 300000) | blocks server-side, returns the first matching event as soon as it is added, or `{ events: [] }` on timeout (success — not an error) |

### Operations

Async operations (message sends, transfers) are persisted with ids and
terminal statuses `delivered | failed | expired | cancelled`. A durable send
(the outbox) that cannot be delivered yet rests at `queued`, which is not
terminal: `operation.wait` on it runs to its timeout. Every status change is
an `operation.state_changed` event `{ operation_id, status, message_id,
failure }`. A `failed` send says why in `failure`: `refused` (the receiver
refused it for good), `too_old` (a durable send undelivered past the
outbox's age limit), `peer_gone` (the contact was deleted), `unreachable`
(a send that could not wait in the outbox), `update_required` (one that could
not wait, and `needs_update` says whose build is behind).

`expired` (a send that is not durable, past its `deadline_ms`) means "not
confirmed within the deadline", not "not delivered": the deadline can cut
off the wait for the receiver's ack after the message was written, so the
receiver may still have it. Each of the contact's devices is dialed at the
same time and has the whole window. A room message that goes to each member
directly (gossip unavailable) ends `expired` the same way when the deadline
cut an attempt off.

**Outbox retries.** Each identity has one queue per peer, and a queue's
sends go one at a time, in the order they were queued, so a later
message or control never lands before an earlier one. A round of a queue
stops at the first send that does not get through; that send is put off
5 s, doubling with each failed round up to five minutes (`attempts`,
`next_attempt_at` in Unix seconds, on the operation), and the sends
behind it wait. One exception: a send the peer refused only because it isn't
in that group with us yet ("Refusals") is put off with the rest of what is
queued for that group, in order, and the round goes on with the others, so a
group someone never joins doesn't hold up their 1:1 chat. The put-off is
also about how late a message can be once a peer
is back without saying so: a Mac that wakes, or an iPhone opened by
hand, tells only the contacts who may see its presence. A queue goes
again when its head is due (the daemon looks every 5 s while it runs),
at daemon start, and at once, whatever the put-off, when the peer's own
message arrives (proof it is reachable), when a new send to that peer is
queued, or on `operation.resume` aimed at the peer or their room.
`operation.resume` without a target (the apps call it on foreground and
network change) takes only the queues whose head is due, and also drops
the daemon's kept connections and has iroh re-check its paths. A round
claims each send before it goes, so overlapping triggers never send one
message twice. Cancelling a queued send (`operation.cancel`) withdraws
it; nothing left the device.

There is no mailbox, so delivery is best effort: a durable send still
undelivered 14 days after it was queued ends `failed` (`too_old`). A send
the receiver refused for good ends `failed` (`refused`) and the queue goes
on to the next.

Durable sends that a build before 2026-12-20 marked `failed` (they carry no
`failure`) are healed at daemon start and on every `operation.resume`: one
the user sent again since (a newer send to the same peer whose idempotency
key has the same part before the first `:`; the apps resend a failed bubble
as `<message key>:<uuid>`) is `cancelled` as superseded; one younger than
the age limit goes back to its queue (`queued`); an older one gets
`failure: too_old`. A client that kept only a message's key finds its
operation with `operation.find`.
At daemon start, a time-bound send (not `durable`: call signaling) that the
previous process left queued or mid-send ends `failed` instead: replayed
minutes later, a call invite or hang-up acts on whatever call the peer is in
then.

| method | params | result |
|---|---|---|
| `operation.get` | `{ operation_id, timeout_ms? }` | `{ operation: { status, ... } }` |
| `operation.find` | `{ idempotency_key, to?, identity? }` (`to` = peer id, name or alias; `peer` also accepted) | `{ operation_id, status, operation }` — this daemon's own send under that key (the newest), for a client that kept a message's key but not its operation id; a bare message key (no `:`) stands for the whole message, its first send and its retries (`<key>:<uuid>`), the newest winning; a key with a `:` matches only itself; `ambiguous_peer` when sends to several peers use the key and `to` is missing; `invalid_request` "operation not found" when none |
| `operation.wait` | `{ operation_id, timeout_ms? }` | polls server-side until a terminal status or `timeout_ms` passes (capped at 300000), then returns the operation; without `timeout_ms` it answers at once |
| `operation.cancel` | `{ operation_id }` | `{}` |
| `operation.resume` | `{ target? }` (peer id, name or alias; else a room id or name) | `{ resumed }` — retries queued sends now (all peers, `target`'s, or each member's of a room); returns how many it claimed |

### Access (capabilities)

Grants live on the granter's daemon and gate that daemon's own side:
`message.send` = this daemon may send to the subject; `message.receive` =
this daemon may receive from the subject. Subjects are contacts' account ids
(their public keys), never names or endpoint ids: a known contact's endpoint
id given as `subject` is taken as its account id.

| method | params | result |
|---|---|---|
| `access.check` | `{ subject, capability }` | `{ allowed, identity, subject, capability }` |
| `access.grant` | `{ subject, capability, conversation?, expires_at? }` | `{ grant }`. `expires_at` is epoch seconds (a string or a number) or an RFC 3339 time, stored as epoch seconds; anything else is refused. A stored expiry that doesn't read as a time counts as passed (as does one in `policy.set`). |
| `access.revoke` | `{ subject, capability }` | `{ revoked, granted }`: takes back every grant of it, those for one group too, and keeps a mark, so no ticket (used or not) and no change of a group gives it again; only `access.grant`, or accepting them, does. `granted` is whether they had it. Revoking again succeeds. It holds on this device: your other devices keep what they were told |
| `access.list` | `{ subject? }` | `{ grants: [{ identity, subject, name?, capability, conversation?, room_name?, active_at?, expires_at?, ticket_id?, blocked? }], revoked: [{ identity, subject, name?, capability, revoked_at }] }`: the rights that count (or will, from `active_at`), once each, and those taken back. `conversation`: in that room only. `blocked`: they are blocked, so nothing they send arrives whatever is granted. A ticket nobody has used yet is not in it: none are kept |
| `access.ticket` | `{ subject, capabilities: [..], expires_at?, path_scope?, conversation? }` | `{ ticket }` — an `rcan` delegation token (base32), subject-bound; a signature-valid ticket satisfies the receive gate. Presented in a message, it also grants its capabilities to the sender until it expires (the grant names it in `ticket_id`; a later ticket that lasts longer extends it); a `resource.read` with a `path_scope` grants nothing and only works where the ticket itself is presented |
| `access.ticket.revoke` | `{ ticket_id }` | `{ ticket_id, issuer, revoked }` — refuses the ticket from now on and drops the grants it made |

Capabilities are **open namespaced strings**, not a closed enum: the built-ins
are `message.send`, `message.receive`, `voice.message.send`,
`voice.message.receive`, `live.audio.publish`, `live.audio.subscribe`,
`recording.fetch`, `recording.retain`, and `mcp.transport`, but any dotted name
is accepted, so a provider can define its own without a protocol change.

The daemon enforces one of them on what leaves the device: **`screen.read`**. A
picture of your screen travels as an `IDFON-FILE/1` marked `screen=1`, and
`message.send` refuses it (`capability_denied`) unless the recipient holds
`screen.read`. The apps ask first, and grant it briefly for "Allow once" (with
`expires_at`) or standing for "During calls". `screen.point` records that a peer's
pointer may open by itself during a call with them. The apps check that one.

### Groups

A **group** is a room whose id is `r_` and 32 lowercase hex digits (what
`room.create` makes when no `id` is given). Every other room (an open topic
such as `idfon:room:design`) is as before: local members, no shared state, no
membership gate, and none of the group methods below apply to it.

Ids. A person is named by their **account id**: `Peer.id` for someone else,
and for yourself the identity's account id (`contact.ticket`'s `account_id`).
Events carry yours as `me`.

#### Group state on the wire: `IDFON-GROUP/2`

```
IDFON-GROUP/2
payload=<base64 of the JSON below>
```

```json
{"id": "r_…",
 "name":    {"n": 3, "by": "<account id>", "v": "Weekend"},
 "details": {"n": 1, "by": "<account id>", "v": {"kind": "group", "icon": "⛵", "repo": "…"}},
 "photo":   {"n": 0, "by": "", "v": ""},
 "policies": {"close": {"n": 4, "by": "<account id>", "v": "never"}},
 "more":    {"<name>": {"n": 5, "by": "<account id>", "v": "<text>"}},
 "people":  {"<account id>": {"n": 2, "by": "<account id>", "in": true,
             "card": {"n": 1, "name": "Ann", "endpoint_id": "…", "endpoint_addr": "…", "device_set": "d1.…"}}}}
```

- One fact each for the name (`v` null: none), the details (`kind` is
  `group` or `project`; `icon`, `repo` optional), the photo (`v`: a square JPEG
  in base64, at most 64 KiB of text; empty: none), the policies of its calls
  (below; left out until someone sets one), what later builds add (`more`,
  below; left out likewise), and every person who is or was in the group (`in`
  false: taken out, or left when `by` is that person).
- `n`, `by`: the fact's stamp. A change sets `n` to one above the highest `n`
  in the sender's copy. `n` 0 with an empty `by` is a fact nobody stated (a
  room from before group state).
- **Merge**, per fact: the greater wins, comparing `n`; then, for a person,
  out before in; then `by`; then the value's JSON bytes. A fact whose `n` is
  above `(unix seconds + 86 400) × 1024` is not taken.
- Sent as an ordinary signed message with `conversation` = the group id, to
  every person in the sender's copy who is in, plus anyone the change took
  out. Never shown: it makes no `message.received` event. When too many
  already wait for people who are offline, someone added gets a small one
  (the name, themselves, the sender and who added them), which their answer
  completes, and an "out" goes alone (`GroupState::only`).
- Bounds: 512 people in all, in or out (past it nobody new is taken, and
  nobody held is dropped), 512 KiB as text, ids 128 bytes as JSON writes them,
  the name 256, a card 8 KiB, the policies 8 KiB in all, each counted as its
  key and value in JSON and 192 more (`MAX_POLICIES_BYTES`), `more` 32 KiB
  counted the same way (`MAX_MORE_BYTES`). A state past any is not read, so a
  build can't raise one while others with the old bound are in use. A policy or
  a fact of `more` that doesn't fit beside those held is not taken; the empty
  ones left of those taken back count too. Nobody new is taken either, and no
  larger card, once the people take what the largest photo, name, details,
  policies and `more` leave of the 512 KiB (`MAX_PEOPLE_BYTES`): a copy can
  always be sent. That comes first: about 410 people with one device and a
  relay address each, 285 with three devices and direct addresses. At that
  bound the cards of people who are out are dropped to make room.
- `idfon_core::group` (`GroupState`) is the reference: `decode`, `merge`,
  `encode`, `digest`, `brings_back`, `disowned`, `only`. A client without a
  daemon (an agent's holder) uses it directly and follows "Who is believed"
  and "Healing" below.

**Policies.** What the group's calls follow, `key` to `value`
(`idfon_protocol::policy`), a fact each: changing one leaves the others as they
are, and one that is cleared keeps an empty value. Key and value are text. A
build passes on the ones it doesn't know and otherwise ignores them.

| key | values | without it |
|---|---|---|
| `close` | `empty`: a call ends when its last member leaves. `never`: it stays open empty, and a later join re-enters it | `empty` |

A policy that isn't safe to ignore is named by the joins of those who follow
it: `needs=a,b` on `IDFON-LIVE/1` `action=join`. Someone whose join names one
this build doesn't follow is no member of the call here, and is listed in its
`needs_update` as `us`. No policy needs that yet.

**What later builds add.** A build drops the fields it doesn't know, from its
copy and from all it sends. So whatever a group gets from now on is a fact in
`more`, by name, not a new field anywhere in the state: every build keeps,
merges and passes on those. The value is text (JSON, if it has parts), because
builds don't write the same object in the same order, and digests compare
bytes. Every build merges it by the rule above and takes it from any member;
one that is taken back keeps an empty value. There is room for a few dozen
small ones, so a name is used again rather than made for each new thing: nothing
of every member's (at `role/<account id>` that ends near 120 people), and a
large thing as a reference to it. An invite cut short leaves `more` out, like
the photo.

**Who is believed.** A device that holds the group merges a state only from a
sender who is in, in its own copy. A device that does not hold it takes a
state only if it lists the device as in, above the fact the device went out
by (if any), and comes from an unblocked contact (not someone known from
groups only) or from the sender named in `room.expect`.

**Healing.**
- Every message with `conversation` = a group carries `group_digest` on its
  envelope (unsigned, like `trace`): 16 hex digits, the first 8 bytes of
  BLAKE3 over the state's JSON. A receiver whose own digest differs sends its
  state to that sender, at most once a minute per sender and group.
- A device out of the group that gets a state still listing it as in (and
  not newer than the fact it went out by) answers with a state holding only
  that fact (`GroupState::only`).
- A device whose adder is out of the group, told by a member that it is out
  itself, leaves (`GroupState::disowned`).
- A sender refused because they are out is sent a state holding only that
  fact: they write, so they may not have heard. One refused as "not in the
  group yet" (below) is sent nothing, since every link to a group has its id.

#### The gate

For a message whose `conversation` is a group this identity holds:

| sender, in this device's copy | answer |
|---|---|
| in | taken (a blocked sender's is acknowledged and dropped) |
| out | refused for good: `capability_denied`, "not in the group" |
| not named | refused for now: `unauthorized`, retryable ("A group's message before the group"), and they are sent the state |

For a group this identity does not hold: a group state is judged as above;
anything else is refused for now, as before. Group-call controls follow the
same rule and are never retried.

#### Methods

All take `identity?` as the other room methods do. Errors are
`invalid_request` unless said otherwise: "room not found", "not a group", a
member who knows another of your identities (as `room.create` today), a
member who is not a peer.

| method | params | result |
|---|---|---|
| `room.create` | `{ id?, name?, members?: [peer ref], kind?, icon?, repo?, policies? }` | `{ room }`. For a group id: you and `members` are in; the state goes to them. `kind` defaults to `group` for a group id |
| `room.add` | `{ room, members: [peer ref], via_link? }` | `{ room, added: [account id] }`. Each must be a peer of the group's identity. Someone already in is not added again: the state is sent to them once more. `via_link: true` refuses (`capability_denied`, "taken out of the group") someone another member took out; one who left may come back. Past 512 people: `invalid_request`, "the group has had too many people"; more than fit in a message (from about 285, see Bounds): "the group is too large to send" |
| `room.remove` | `{ room, member: peer ref }` | `{ room }`. Not in the group: nothing changes |
| `room.update` | `{ room, name?, icon?, repo?, kind?, policies? }` | `{ room }`. An empty `name`, `icon` or `repo` clears it. `members` is refused for a group (`room.add`, `room.remove`); for other rooms it works as before. `policies`: those to change, an empty value clears one; one this build doesn't know is refused |
| `room.photo.set` | `{ room, photo }` | `{ room }`. `photo`: base64 JPEG, at most 64 KiB of text; `""` removes it |
| `room.photo` | `{ room }` | `{ photo, by }`: the base64 JPEG, `""` when none; who set it |
| `room.send` and `room.call.*` | see `chatrooms.md` | a message to the room; its group call (`join`, `leave`, `status`, `check`, `peer_lost`) |
| `room.leave` | `{ room }` | `{ removed }`. For a group: the others are told first, then it is gone here |
| `room.expect` | `{ room, from: peer ref }` | `{ room, from, until }`. For 7 days this identity takes that group's state from `from` though they are not a contact, and their messages in it (`message.receive`, scoped to it). At most 32 waiting per identity; the oldest goes |
| `room.join` | as before | For a group id: the room when held, else `invalid_request` ("a group is joined by being added") |
| `room.list` | as before | Unchanged shape |
| `peer.block` | `{ peer_id, name? }` | `{ peer_id, blocked: true }`. Any account id, known or not, for every identity. `name` is kept for the list |
| `peer.unblock` | `{ peer_id }` | `{ peer_id, unblocked }`. `request.unblock` is the same call |
| `peer.blocked` | — | `{ blocked: [{ peer_id, name?, blocked_at }] }` |

`Room` (in results, `room.list` and events) gains two fields for a group:
`"photo": "<16 hex>"` (a tag of the photo's bytes; absent when none; fetch
with `room.photo` when it differs from the one cached) and `"me": "<your
account id in it>"`. `members` stays: the peer ids of everyone in, without
you.

`Peer` (`peer.list`) gains `"group_only": true` for someone known from groups
only, and `"blocked": true`.

#### Events

| event | data |
|---|---|
| `room.created` | `{ "room": Room, "me": id, "changes": [Change] }`. You made the group, or were added: then `changes` has `{"kind":"added","member": me,"by": …}` |
| `room.updated` | `{ "room": Room, "me": id, "changes": [Change] }`. Yours and everyone's alike |
| `room.left` | `{ "room": "<id>", "identity": "…", "me": id, "by": id, "reason": "left" \| "removed" }`. The group is gone from this device. `left`: you left (`by` is you), here or on another device of yours, or the daemon left for you (see `disowned`) |
| `peer.blocked`, `peer.unblocked` | `{ "peer_id": "…" }` |

`Change`, one per fact that changed, in this order of kinds:

```json
{"kind": "renamed", "name": "Weekend", "by": "<id>"}        // name null: cleared
{"kind": "details", "by": "<id>"}
{"kind": "photo",   "by": "<id>", "removed": false}
{"kind": "policy",  "key": "close", "by": "<id>"}
{"kind": "added",   "member": "<id>", "by": "<id>"}
{"kind": "removed", "member": "<id>", "by": "<id>"}
{"kind": "left",    "member": "<id>"}
```

`by` is who stated the fact, as the sender's copy says it (not signed: trust
it as much as the member who sent it). An empty `by` is a room from before
group state. For "Ann removed Bob" look both ids up in `peer.list` (members
who are not contacts are there, `group_only`); `me` is "You".

#### What the daemon does by itself

- Reads `IDFON-GROUP/2`, merges it, and keeps the room in step (`Room.name`,
  `kind`, `icon`, `repo`, `policies`, `members`).
- Makes a peer of each member it doesn't know, from their card (`group_only`;
  named by the card, with their short id when a contact has that name), and
  grants them `message.send` and `message.receive` for that group. A member
  whose card has no address is listed in `members` by id and added when a
  later state describes them.
- When someone's fact turns out, in the same save: revokes their grants for
  the group; drops a `group_only` peer who is in no other group; drops them
  from the group's call; cancels what is queued for them in that group.
- When your own fact turns out: leaves the room and its call, keeps the fact
  (the newest 256 groups), and emits `room.left`.
- Sends the state after every change and answers digests. A state's text is
  kept with its send only until that ends.
- Takes at most 128 groups with any one person in them from others' states.
- Block: a blocked peer's messages, 1:1 and in groups, are acknowledged and
  dropped (no event; they can't tell); a blocked stranger gets the answers
  any stranger gets, and makes no request. Their group states still merge and their changes are in `changes`.
  In a group call they are not in the roster the app gets, are not sent your
  join, and their request for your audio is refused.
- Rooms from before: at first load each group room becomes facts at `n` 0
  (its name, details and members, in). Devices that seeded different copies
  agree after one exchange. Photos and the apps' lists of who was taken out
  are not carried: set the photo again; someone taken out before the update
  whom any device still lists is back in.

#### Additions

These add to, and where they differ replace, what is above.

**Cards.** A card has its own order, apart from the in/out fact:
`"card": {"n": 1, "name": …, "endpoint_id": …, "endpoint_addr": …, "device_set": …}`.
`n` is absent (0) for what whoever added the person knew, and counts up each
time the person restates their own card; only they do. Between two cards the
greater `n` wins, then one with an address or devices over one without, then
the bytes. The in/out fact's order is `n`, out before in, `by`: a card never
restamps it, so a refreshed card cannot bring back someone removed.

**Names.** A card's `name` is only ever what the person calls themselves: a
device writes a name into its own card and into nobody else's. `Peer.name`
(what this device's owner calls someone) never enters a state, at
`room.create`, `room.add` or when an old room is seeded. A member shows by
short id until their own device has joined and restated its card, which it
does on joining and with its next change after the update. A state never
renames a contact; a `group_only` peer takes the name its card says.

**Addresses.** A member's new address or devices reach the others on that
member's own messages (the envelope's signed `device_set`, as for contacts),
not through the group's state.

**Tickets.** `room.create` and `room.add` take
`tickets?: { "<account id>": "<token>" }`. The daemon puts each on the
group's states to the peer who issued it, and otherwise the newest good
ticket it has for them. A ticket is never in a state, an event or an error.

**Healing.** Digests are compared on `IDFON-GROUP/2` too: after merging, a
device whose state differs from the one received sends its own. So a device
that holds nothing gets the state by sending one with only the `id`, if it
is in, in the receiver's copy. Per sender and group a device remembers the
last pair of digests (its own, theirs) it answered: the same pair is answered
again only after an hour (the answer may have been lost), any other at most
once a minute.

**Joining.** A device that takes in a group for the first time sends its
state (with its own card) to every member.

**Methods.**

| Method | Params | Result |
| --- | --- | --- |
| `peer.add` | plus `group_only?: true` | makes a `group_only` peer; changes nothing for a contact. Without it, `request.accept` without `conversation`, and a swap make a `group_only` peer a contact |
| `peer.remove` | as before | someone still in a group this identity holds stays as `group_only` with that group's grants only (`peer.updated`); otherwise as before |
| `peer.mark_group_only` | `{ peer_ids: [..] }`, each `<account id>` or `<account id>@<identity>` | `{ marked: [..] }`, as sent: every id that is a peer of that identity, in a group or not. Their grants outside groups this identity holds end. Never deletes; `peer.add` makes a contact again |
| `peer.block`, `peer.unblock` | `peer_id`: an account id (64 hex), never a name | as above; refused otherwise. Both emit `room.call.updated` for each running group call the person is in |
| `room.leave` | `{ room }` | a group: `{ removed, operation_ids: [..] }`, the sends that tell the others |
| `room.expect` | as above | also lets this identity's 1:1 messages out to `from` until the expectation ends (used, expired, pushed out). Nothing more of theirs comes in |
| `message.send` | 1:1 to someone blocked | `capability_denied` |

All `group_only` changes act on one identity's record of the person.

**Events.** `room.created`, `room.updated` and `room.left` always carry `me`
(an open room too) and `"names": { "<account id>": "<Peer.name>" }` for the
ids in `by` and `member` this identity has a record of, read before anyone is
dropped. `names` stays on the device: it is not in what syncs to this
identity's other devices. One event carries at most 64 changes; a larger
merge makes several events. `peer.*` events and `peer.list` carry
`group_only` and `blocked` when true.

**Blocked in a call.** Someone blocked is off the roster of every group call
here at once and their controls are ignored; the app, no longer listening to
them, drops them from its audience, so they stop hearing this side.
Unblocked, they are back at their next refresh.

**Dropped peers.** A `group_only` peer who is in none of this identity's
groups any more is dropped once the state that tells them has left; it is
looked for at each group change and at start. The account's other devices are
not told (`this_device` on the event): there they may be a contact. A contact
the owner removed is removed there too (`contact_removed` on `peer.updated`).

### Contact requests

A verified message from a sender who isn't a peer of the receiving identity, or
is one from groups only (below), is
**held as a contact request** instead of refused, the way "unknown senders"
work in phone messaging. This makes one-way adds work: someone who scanned your
code or got your card adds you and writes; you see a request. It is also how a
group join link reaches the group's owner (`chat-envelopes.md`, "Group links").

- The sender gets an ordinary success acknowledgment (`status: "held"` in the
  `message.receive` result), so their outbox marks the message delivered.
- A group's message (its `conversation` is a group id) is never held: it is
  refused for now ("A group's message before the group").
- **Someone known from groups only** is a stranger outside them: every
  `message.receive` grant this identity gave them names a conversation, and none
  was revoked. Their message with no `conversation` is held like a stranger's,
  or adds them when it brings a swap token back. Accepted, they are named
  `name` (a `peer.created` event says so) and get the ordinary grants beside
  their groups'; declined or blocked, they stay in their groups. After an
  `access.revoke` of `message.receive` their messages are refused
  (`capability_denied`), as from a contact turned away.
- Only **plain text** is held. A message with an `IDFON-*/N` envelope in it (a
  file, call, receipt, card, typing…) is refused as before (`unauthorized`,
  "sender is not a persisted peer"), on whichever line the header ends: the
  apps would open it once you accept. Three envelopes after the text only
  describe it and are held with it, for the app to split off: the sender's
  name `IDFON-FROM/1`, a mention `IDFON-MENTION/1` and a link preview
  `IDFON-LINK/1` (`chat-envelopes.md`). On the first line they are refused
  too, and so is anything else after them.
- One request per sender per receiving identity, persisted with the rest of
  the state. Later messages append to it.
- Bounds: at most 20 messages per sender, 8 KiB of text per message and
  16 KiB for the whole message as JSON (past any, `capability_denied`); a
  message whose `message_id`, `idempotency_key`, `conversation`, sender ids,
  `trace` or `telemetry` is over 512 bytes is refused for every sender
  (`invalid_request`); at most 64 pending senders per identity, 20 of them
  new in the last hour without an introduction. Past either, a new sender is
  refused with `rate_limited` and `retryable: true`, so the message waits in
  their outbox; only a request older than a day makes room, or, for a sender
  a contact introduced, one that nobody introduced.
- A sender blocked with `request.decline { block: true }` is refused with the
  same `unauthorized` error an unknown sender used to get, and makes no
  request. The block lasts until `request.unblock` or `peer.unblock` (one call), or until they are added as
  a peer (`peer.add`, `request.accept`).
- Nothing is accepted automatically, introduced or not, except a sender
  who brings back a swap token this identity minted ("Swap tokens").
- **Introductions.** When a held message carries an introduction token
  (`MessageEnvelope.introduction`) that is valid for this identity — it
  verifies, its `subject` is this identity, and its `recipient` is `null` or
  the sender — the request records `introduction { introducer,
  introducer_name, introducer_is_contact, addressed, note?, issued, mutual }`.
  The first valid token wins; invalid ones are dropped silently.
  `addressed` = the token was bound to the sender (`false` for a share with no
  known recipient). `introducer_is_contact` is refreshed on every
  `request.list`. Accepting the request copies it to the new contact's
  `introduced_by`. See "Introductions".

Each held message emits a `contact.request` event with `data: { request_id,
peer_id, endpoint_id, conversation, text, idempotency_key, introduction? }`
(`introduction` is the request's, when it has one).

| method | params | result |
|---|---|---|
| `request.list` | — | `{ requests: [ContactRequest] }`, newest first. ContactRequest = `{ request_id, identity, peer_id, endpoint_id, endpoint_addr, received_at, messages: [{ message_id, text, conversation, idempotency_key, received_at }], introduction? }`; `endpoint_addr` is the sender's dial address (JSON text) as seen on the connection, or `null` |
| `request.accept` | `{ request_id, name?, conversation? }` | `{ peer }` — adds the sender as a peer (named `name`, else a short prefix of their id; dialed at `endpoint_addr`, else by id through discovery), grants `message.send` and `message.receive` for them (scoped to `conversation` when given, like a group member's grants), then emits each held message the grant covers as an ordinary `message.received` event and removes the request. Someone who is a peer already keeps their record (`name` is ignored), unless they were known from groups only and `conversation` is not given. With `conversation`, held messages outside it are dropped |
| `request.decline` | `{ request_id, block? }` | `{ request_id, peer_id, blocked }` — drops the request; `block: true` also refuses the sender's future messages |
| `request.unblock` | `{ peer_id }` | `{ peer_id, unblocked }` |

### Invocation results

One shared vocabulary for the result of an invoked capability:

```json
{ "type": "text", "text": "..." }
{ "type": "render", "view": { } }
{ "type": "blob_ticket", "blob_ticket": "..." }
{ "type": "stream_ticket", "stream_ticket": "..." }
{ "type": "error", "message": "..." }
```

### MCP transport

User-side relay for the MCP transport binding. The daemon stays generic —
ALPN → configured local command, or peer bi-stream → local Unix socket — and
never parses MCP.

| method | params | result |
|---|---|---|
| `mcp.listen` | `{ to }` | `{ socket, peer, direction: "outbound" }` — opens `<data_dir>/mcp/<hash>.sock`, then splices the first local connection to the peer's `idfon/mcp/1` bi-stream. Requires an `mcp.transport` grant for the peer. |
| `mcp.configure` | `{ command }` | `{ command }` — persists the local MCP server command inbound `idfon/mcp/1` streams are spliced to. Empty/absent disables it; `IDFON_MCP_COMMAND` still overrides per process. |

Inbound `idfon/mcp/1` connections are spliced to the configured command
(`IDFON_MCP_COMMAND`, else the `mcp.configure` value), provided the remote
endpoint has an `mcp.transport` grant. `idfon-mcp connect --uds SOCKET` is the
stdio shim. `peer.show` reports `mcp_transport_granted` for the peer.

**Contact ticket (M3).** `idfon-mcp serve --contact --account-id ID` mints an
`McpContactTicket { transport, peer, discover? }` — the dial address, the peer
(`ID` and the endpoint id), and a cached `server/discover` the bridge probed
from the local server. `--account-id` is required with `--contact` and refused
without it. `idfon peer add --mcp-ticket <json>` adds the peer offline, with
`ID` as its peer id. The cached `discover` is a hint only: refresh it with a
live `server/discover` (respect `ttlMs`/`cacheScope`), and treat `serverInfo`
as unverified display data.

### Media (resources/blobs)

Content-addressed blobs stored daemon-side; the ticket is a bearer
capability valid immediately after `put` completes (no peer setup needed to
fetch).

| method | params | result |
|---|---|---|
| `blob.put` | `{ resource_id, bytes: [..] \| bytes_b64, append, finish, more?, peer? }` | `{ identity, resource_id, size_bytes, content_hash, blob_ticket }` — chunks stage in `data_dir/staging/`, the ticket is the artifact; `bytes_b64` (standard base64) is a third of the array's size. `more: true` on a first chunk says others follow: it is only staged, and the answer has no `blob_ticket` until `finish` (without it the chunk is also kept as a file of its own) |
| `blob.get` | `{ resource_id, blob_ticket, offset?, length?, encoding?, max_bytes?, peer? }` | `{ bytes: [..], total_size }`, or `{ bytes_b64, total_size }` with `encoding: "base64"` — chunked fetch; the ticket is required, and one that can't be read is `invalid_request`, not retryable. The first chunk downloads the whole blob (cached under `blobs-fetched/`); later chunks read their range. A fetch fails after 30 s without progress, not after 30 s in all. With `max_bytes`, a blob that turns out larger stops the transfer (`invalid_request`, not retryable): automatic downloads pass a little more than the envelope's size |
| `blob.progress` | `{ blob_ticket }` | `{ state: "fetching", received }` while a `blob.get` downloads it (`received` counts what a stopped fetch left), `{ state: "cached", total_size }` once it is cached, else `{ state: "idle" }` — for a progress bar while the first chunk blocks |
| `blob.cancel` | `{ blob_ticket }` | `{ cancelled }` — stops the fetch of that blob under way; its `blob.get` answers `cancelled` (not retryable). What came down stays under `blobs-fetched/`, so the next `blob.get` downloads only the rest. `cancelled: false` when none was running |
| `blob.forget` | `{ blob_tickets: [..], sent? }` | `{ forgotten, kept }` — the person deleted these files' messages: the copies `blob.get` keeps under `blobs-fetched/` go. With `sent: true` (a message unsent for everyone) the ones `blob.put` made go too: the endpoint each ticket names stops serving it at once, and the bytes are deleted when the daemon next starts. Kept: a blob named in a send that may still go out, or being fetched right now. Another message that shows the same file (the same content hash, whatever its ticket) is for the caller to check first. Nothing else deletes blobs. Local IPC only |
| `live.publish` | `{ file, loop?, relay?, name? }` | `{ ticket, id }` — broadcast; ticket is a bearer capability |
| `live.dial` | `{ to, file, loop?, seconds?, video? }` | 1:1 session, dialed from the identity's own endpoint (the callee's `live.answer` accepts only endpoint ids it knows); blocks until the callee hangs up; no ticket (session-scoped) |
| `live.answer` | `{ from?, out?, seconds?, wait?, video?, quality? }` | callee side; blocks for a caller. Accepts every contact's endpoints, or with `from` (a contact's id, name, alias or endpoint id) all endpoints of that one contact; an ambiguous `from` is `ambiguous_peer`, and a `from` that is no contact must be an endpoint id |
| `live.subscribe` | — | subscription side |
| `live.list` | — | `{ ids: [..], publishers: [{ id, kind, ticket, file }] }` |
| `live.stop` | `{ id }` | graceful stop |
| `session.list` / `session.start` / `session.stop` | — | session registry |

### Durable files

Pins a file on the edge's always-on store (`docs/durable-files.md`). The
content-addressed URL is the artifact; the free tier is `blob.put`
(a connected-only `BlobTicket`) instead.

| method | params | result |
|---|---|---|
| `file.publish` | `{ path, name?, url?, token?, expires_in?, permanent? }` | `{ url, sha256, size, existed, expires_in, permanent }` — computes SHA-256, skips the upload when the edge already has the object, streams the file, and optionally writes the same bytes under a mutable `name`. User pins default to and are capped at 24h (`expires_in` can shorten); the edge answers `410` after the term. `permanent` requires `IDFON_FILES_OPS_TOKEN` and never expires |

`url` defaults to `IDFON_EDGE_URL`; `token` defaults to `IDFON_FILES_TOKEN`,
then `IDFON_EDGE_TOKEN`. The edge verifies the body against the hash, so the
URL is also the integrity check.

### Pages

| method | params | result |
|---|---|---|
| `markdown.render` | `{ text, base, appearance? }` (`base` = the page's absolute URL; text up to 5 MB; `appearance` = `light` or `dark`) | `{ html, title, description, prev, next }`: sanitized HTML with no raw HTML, scripts or front matter; links and images absolute, links http/https/mailto only, images https only on an https page; with `appearance`, images whose URL ends in the other one's `#gh-light-mode-only` / `#gh-dark-mode-only` are left out; `title` from front matter, else the first `#` heading, else the URL's last path part; `prev`/`next` = front-matter `urlPrev`/`urlNext`, absolute, http/https only, and only on a public host or the page's own, since the apps fetch them ahead (idfon-home `docs/markdown-web.md` §5.4–§5.6, §6) |

## Protocol level

Two people's builds that no longer share a wire format say so instead of
failing in silence. Each build has a **level**, one integer for everything two
people's devices say to each other, and a **least** level it still speaks
(`idfon_protocol::level`). Two builds fit when each one's level is at least the
other's least; otherwise the one below the other's least is behind and has to
update. Missing or unreadable levels fit.

Where a build says it:

- `levels: {"speaks", "least"}` on every message and every ack, outside the
  signature, set as the message is sent.
- `levels=<speaks>-<least>` on every `IDFON-LIVE/1` start
  ([live-control.md](live-control.md)).
- `idfon/hello/1`: whoever connects gets those two numbers as one JSON object
  on one stream, for two builds that share no message protocol.

What a build does with it:

- Calls and messages always go out: a remembered level may be an hour out of
  date. The device that gets one answers.
- A call it can't take doesn't ring. It answers `action=stop reason=update`
  with its own levels.
- Any other message from a build that dropped our level gets a `rejected` ack,
  `update_required` (retryable), and is not taken: its text would show as it
  is, or not at all, and its sender would read "Delivered".
- So does a message that doesn't read, when the levels differ;
  `invalid_request` when they don't.
- A retryable refusal in any words, from a build that doesn't fit, means an
  update: the ack's levels say whose.
- A send that waits for an update has `needs_update` in `operation.get` and
  `operation.state_changed`: `us` or `them`. It stays through tries nobody
  answers and goes with the first that arrives.
- Someone in a group call whose build doesn't fit isn't a member. They are in
  the roster's `needs_update`, `{peer: "us" | "them"}`.
- An error code, ack status or stop reason from a newer build reads as a
  refusal of its kind, never as a broken answer.

**Frozen**, because a build that is out depends on it:

- the hello: the server speaks first, on one unidirectional stream it finishes,
  at most 1024 bytes of JSON, both numbers whole;
- the frame: 4-byte big-endian length and JSON, at most 1 MiB, one on each
  bidirectional stream, finished, its ack on the same stream;
- `message_id` (the ack repeats it), `status` and `levels` in envelopes and
  acks;
- `IDFON-LIVE/1` with `action=` on its second line, `call_id=`, `levels=N-N`
  and `reason=update`; no `room=` in a 1:1 call. A start needs nothing else to
  be answered;
- the bytes a message signature covers.

**Raising it.** `crates/idfon-daemon/tests/protocol_level.rs` fails when the
wire changes, a dependency's protocol name included. Keep the old format
working beside the new one, or raise `LEVEL` (and `LEAST` once the old format
goes) and record the new level's samples. Never send a format above the level
the other side said.

`IDFON_TEST_LEVELS=2-2` makes a debug build claim other levels. `idfond` always
links the release dylib, so for a pair of daemons build that one with
`--config 'profile.release.package.idfon-protocol.debug-assertions=true'`.

## Versioning discipline

1. Adding an optional param or result field: no version bump; shells must
   ignore unknown fields.
2. Removing/renaming a field, changing a type or semantic: bump
   `PROTOCOL_VERSION` and update every frontend.
3. `PROTOCOL_VERSION` is between a client and its own daemon. What another
   person's build sees is the protocol level, above.
4. Every change to this document should come with a `test-cli.sh` (or
   e2e-script) assertion covering the changed surface.
