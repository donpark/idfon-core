# Identity: two cards, and tags

**Decided 2026-11-24, amended 2026-12-09.** The daemon has two identities, a
fixed pair:

- **`default`, the named identity:** your name, your contacts so far.
- **`anonymous`:** its own account key, endpoint key, device set, doorbell
  key and name,
  "Anonymous (3f9a2c)" (the first six characters of its key). It is the card
  you hand a stranger (Nearby, QR code, Share Link), and nothing on it or on
  the wire links it to the named identity (idfon-home
  `docs/identity-cards.md`, "Nearby and the anonymous card").

What used to be further identities (Work / Personal / Private, D4/D20) are
**tags on contacts**. A tag doesn't make a separate you. It decides what the
contacts who carry it can see of you.

## Identity follows the contact

A contact is bound to one identity (`Peer.identity`), the one whose card they
hold. Everything aimed at them acts as that identity: messages, calls,
files, doorbells, grants and tickets go out from its endpoint, signed by its
key. Requests don't name an identity:

- **Aimed at a contact, room or contact request:** the daemon fills in the
  identity that one is bound to (`route_identity`): `message.send`,
  `live.dial`, `live.answer`, `peer.update`/`remove`/`device.*`,
  `access.*` (`subject`), `peer.doorbell`, `session.start`, `blob.put` and
  `blob.get` (optional `peer`; else the contact whose endpoint the ticket
  names), `room.*` (the room's), `room.create` (the identity every member
  knows), `request.accept`/`decline`, `request.unblock`,
  `contact.introduce` (`to`, else `ref`), and
  `doorbell.seal` (the contact whose key it is).
- **A reference both identities know is refused** (`AmbiguousPeer`, "pass
  identity"): the same person can be a contact of both, and acting as
  either could answer one card's thread as the other. Pass `identity`, or
  name the card in the reference.
- **A reference may name the card: `<ref>@<identity>`** (`bob@anonymous`),
  in any contact param (`to`, `peer`, `subject`, `from`, `ref`, `peer_id`)
  and in each of `members` (`qualified_refs`). The daemon strips the card,
  and a request without `identity` acts as the card its target names; a
  contact being introduced only picks which record of them is meant. A
  suffix that is no identity of yours, or a reference that already names a
  contact as written, is left alone. Cards that disagree with each other or
  with `identity` are refused (`InvalidRequest`). The iPhone app keys each
  card's thread with such a person this way.
- **Anything else** acts as `default`.
- **Lists answer for every identity** unless `identity` narrows them:
  `peer.list`, `event.list`/`event.wait`, `room.list`, `request.list`,
  `session.list`. Each item names its `identity`.
- **`identity` still overrides** (the CLI's `--identity`).
- **`peer.add`** binds the new contact to `identity` when given (the card you
  handed them); without it, a contact you already have keeps their binding,
  and a new one binds to `default`. Adding a contact of the anonymous
  identity starts its endpoint; if it can't start, the add fails (the
  contact stays stored; retry the add). Adding one of your own cards under
  the other identity is refused.
- **A group is one identity** (`room.create`/`room.update`): every member
  must know it. A member only the other identity knows is refused by name
  ("Ann knows a different you; leave them out or make a separate group").

**The anonymous endpoint starts on first use.** At startup only `default`
binds, and `anonymous` too once its card has been handed out
(`Identity.handed_out`) or a contact is bound to it. Handing its card out
(`contact.export`, `contact.ticket` or `contact.link` with `identity:
"anonymous"`) starts the endpoint, wires it like a startup identity
(receiver, gossip, rooms, sync, blobs, direct-path gate, relay admission) and
sets `handed_out`, which persists.

**Inbound is judged per identity.** A message, call or connection that
arrives on one identity's endpoint is checked against that identity's
contacts and grants only. A contact of the named identity who reaches the
anonymous endpoint is a stranger there, and the other way round.

**What the anonymous identity's contacts never get:** your photo and
presence (`visibility.audience` leaves them out whatever the settings), and
anything signed by the named key (`access.ticket` for `anonymous` mints
under the anonymous key or fails).

**What one endpoint never gives out of the other's:**

- **Blobs.** One store backs both endpoints, but each serves only the blobs
  put for it (a `served-<endpoint>-<hash>` tag); any other hash is refused
  the same way, held or not. `blob.put` mints the ticket on the identity's
  endpoint, so pass `peer` (or `identity`) on every chunk; `message.send`
  refuses a file whose ticket names the other identity's endpoint.
- **The health probe:** only the named identity's call plane answers it, and
  only to the peers of the call health follows.
- **Queued sends:** a message on one endpoint resends only that identity's
  queue to the sender.
- **State sync** carries one identity's events, to your own devices only;
  events about the other identity, or a new identity, never merge.
- **Relay admission** labels endpoints by kind (`self`, `contact`,
  `contact device`), never by name.
- **Duplicates** are tracked per identity: the same sender writing to both
  cards with one key is two messages.

**Calls on iOS** ride the in-process daemon's endpoint of the identity the
call runs as: the app calls `media_call_set_identity(call, identity)` right
after `media_call_open`, with the contact's or room's `identity` (`default`
until set). The first plane taken for the call (publish, subscribe or a
ringing preconnect) fixes it; a later set returns 2.

## Tags

A contact has zero or more tags (`Peer.tags`): Work, Family, anything. The
apps show them as chips on the person screen and as list filters.

- `peer.add { …, tags? }` sets them on a new contact.
- `peer.update { ref, tags? | add_tag? | remove_tag? }` changes them: `tags`
  replaces the set; the other two change one. Tags compare case-insensitively.
- `tag.list` → `{ tags: [{ name, hide_presence, hide_photo, count }] }`: every
  tag in use or with a rule. `count` is the number of contacts carrying it.
- `tag.set { name, hide_presence?, hide_photo? }` creates a tag or changes its
  rule. `tag.rename { name, to }` and `tag.delete { name }` apply to the rule and
  to every contact.

## What a contact can see

Two aspects so far: **presence** ("Online", never "last seen"; D-4) and your
**profile photo**. For one contact and one aspect, the first rule that applies
wins:

1. The contact's own override: `peer.update { ref, visibility: { presence?,
   photo? } }`. A `null` field clears that override; `visibility: null` clears
   them all.
2. Any of the contact's tags hides it (`hide_presence` / `hide_photo`).
3. Your default: `visibility.set { presence?, photo? }`. `visibility.get` reads
   it. Until you choose, your photo is shown and "Online" is not (Don,
   2026-12-22: whether you're there stays ambiguous). A choice made before
   that change stays; a store that never chose now reads as hidden.

`visibility.audience { aspect }` → `{ peers: [id] }` lists who may see an
aspect. The apps send presence and the photo only to that list, leaving out
blocked contacts. They are app-to-app envelopes, so the sending app is where
the rule is enforced.

## Adding someone one way

Adding a contact from their card or code works without them adding you back.
Your first message reaches them as a **contact request** (held, not shown as a
chat), and they accept or decline it. Accepting adds you as their contact and
delivers what you wrote. See protocol.md, "Contact requests".

## Introductions

You can share a contact's card with someone else as an introduction: the bare
card plus a token signed by you, naming who introduced whom to whom
(`contact.introduce`; the token, where it rides and how it is checked are in
protocol.md, "Introductions"; the notices in chat-envelopes.md). The person
introduced sees "introduced by Don" on your recipient's contact request.

- **Ask Contacts Not to Share My Card** is `identity.update { share: "ask" }`. Your
  card carries it and `IDFON-SHARE/1` tells your contacts. It is advisory: a
  sharer's app reminds them first, and nothing can enforce it.
- **An introduction grants, adds or accepts nothing.** `peer.add` and
  `request.accept` stay a person's decision; a held request with an
  introduction is still only a request.
- **Not transitive.** A token names one introducer, one subject and at most
  one recipient, and is never forwarded or chained. Passing a card on is a new
  introduction, by someone who has the contact.
- **Only people you know count.** Wherever a receiver's own rules use
  introductions (ring rules, request sorting, a future auto-accept), only
  introducers who are your contacts and people (not agents, not unknown ids)
  count, and you can mute an introducer. The daemon reports
  `introducer_is_contact`; the person/agent check and muting are the app's.
- **Bounded and quiet.** Requests stay bounded (64 senders, 20 messages). At
  most 20 notices a day from one introducer are shown; more collapse into one
  line. Agents drop notices and preferences, so two agents cannot loop on
  them.

## Identity methods

- `identity.list` → `{ identities: [{ id, name, endpoint_id, public_key,
  device_set, devices_announced, active, share?, anonymous?, handed_out?,
  handle }] }`:
  `default` first (`active: true`), then `anonymous` (`anonymous: true`,
  `handed_out` once its card went out; both flags are left out when false).
  `public_key` is the account key, which signs and is the id contacts
  store; `endpoint_id` is this device's endpoint key, a different key
  (`null` until the identity's endpoint has run once); `device_set` is the
  account's signed list of its endpoints (`docs/multi-device.md` §5), and
  `devices_announced` the version of it contacts were last told.
- `identity.rename { name }` changes your name, which your named card shows;
  the anonymous identity's name can't change. `identity.update { share }` sets
  Ask Contacts Not to Share My Card (`"ask"` | `"ok"`).
- `identity.create` and `identity.delete` are refused: the pair is fixed.
  `identity.use` is gone (requests route by contact).
- `daemon.status` reports `default` as `identity`.

## A copy that outlives the app

A phone deletes an app's files with the app, and with them every contact. The
phone's own secret store (the iPhone's Keychain) can stay, so an app may keep a
copy of the profile there and offer it after a reinstall (`kept.rs`, C ABI
`idfon_profile_keep` and `idfon_profile_restore`):

- **In:** both identity keys, the identities, contacts, tags, groups, grants
  and blocks. **Out:** messages and their history, contact requests, sessions,
  MCP records, `screen.*` grants (asked again), group photos (a member's copy
  brings them back) and the endpoint keys. Every field of `Store` is on one of the two lists; a test
  fails on a new one until it is.
- **A restored profile is the account on a new device:** it makes its own
  endpoint keys, signs a newer device set, and contacts follow it
  (`multi-device.md` §5). The device it was copied from is out.
- **Restoring never replaces a profile,** and is whole or not at all: keys
  first, the database last. A copy whose keys don't match its identities is
  refused.
- **A copy from a newer format** is refused too. An app must not write over it
  while it has no profile of its own: it asks for an update
  (`idfon_profile_format`). Raise the format only when older builds would
  misread the copy.
- **Message numbers** go on from the clock, past any sent after the copy was
  made.
- The copy holds private identity keys. It is handed over in process only: no
  request returns it, and none ever may.

## Migration

On load, any identity other than the pair collapses into `default`, and a
store without the anonymous identity gets one:

- **Contacts:** each non-default identity's contacts move to `default`, tagged
  with that identity's name. A contact under both is merged. A name clash gets
  the tag as a suffix ("Bob (Private)").
- **Everything else:** its grants, rooms, events, operations,
  sessions and MCP records move to `default`, and each old identity becomes a
  tag rule with nothing hidden.
- **Keys:** the old identity's key files stay on disk but no longer bind. A
  contact who knew you only through that identity reaches an endpoint that's
  gone, and must add you again. Stores no longer get the Work / Personal /
  Private presets.
