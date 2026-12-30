# Multi-device identity

How one person is represented across several idfon devices (iPhone + Mac),
why the current per-device identity model is not that, and the sequence of
changes that gets there.

> Status: design report, 2026-09-16. Supersedes the discussion notes
> `iroh-managing-ids.md`, `iroh-names.md`, and `iroh-multi-endpoints.md`
> (uncommitted scratch, now removed). Those notes are generic Iroh analyses;
> this one is idfon-specific and grounds every claim in the code.
>
> Built since: signed device sets (§5, 2026-12-18) and sync between one
> account's own devices (§6). §2 describes the model **before** them, when an
> identity's key was also its endpoint key. Today they are two keys, and there are
> two identities (`docs/identity.md`).

## 1. Problem and constraints

**Requirement.** The same human uses the iOS app and the macOS app. Contacts
and state should follow the person, not the machine: a message sent to "Alice"
should reach Alice on whichever of her devices is up, and adding a laptop
should not require every peer to add a new contact.

**Constraints, in order of how much they constrain the design:**

1. **The iPhone must work when the Mac is off.** No always-on home node. If the
   Mac daemon happens to be the only place a key lives, that is a
   single-point-of-failure, not an architecture.
2. **The iOS core is in-process and freezes when the app backgrounds.**
   `AppDelegate` → `IdfonRuntime.start()` runs `idfon_daemon_run` on a background
   thread that lives only while the process does (`docs/ios-architecture.md`).
   A frozen phone is **not a listener**. Any design that assumes the phone
   answers a dial in the background is wrong.
3. **Both devices are writers.** Two devices can be online at once, each
   sending and mutating state. No single-writer assumption survives.
4. **Peers are manually added.** idfon has `peer add` / ticket / `-pair`, no
   public directory. Cold discovery is a *future* problem; do not build for it
   now.

## 2. What idfon has today

The current model is **one identity = one Iroh key = one Endpoint**, and
multiple identities run concurrently:

- `Identity { id, name, public_key, endpoint_id, active }`
  (`crates/idfon-protocol/src/lib.rs`).
- `ensure_identity_keys` writes `identity-<id>.key` (0600) under the data dir;
  the key is the transport key. `TransportManager` holds
  `HashMap<identity, Arc<IrohTransport>>` and `add_identity` binds a fresh
  endpoint with that key (`crates/idfon-core/src/transport.rs`).
- Daemon startup binds `default` plus every other identity, then spawns a
  receiver, MCP inbound relay, and gossip rooms **per identity**
  (`crates/idfon-daemon/src/lib.rs`).
- Client IPC is a **Unix socket only** (`crates/idfon-client/src/lib.rs`);
  there is no remote/over-iroh daemon access.
- The daemon owns keys, state, and delivery durability through the sender's
  retrying operation queue, and outlives clients (`docs/daemon.md`).

**Consequence:** iOS and macOS each run their own daemon, with their own
`identity-default.key` and `state.db`. Same name, different keys, unrelated
state. "Alice on Mac" and "Alice on iPhone" are two unrelated peers to everyone,
including Alice. That is *not* multi-device; it is two devices that share an
owner.

Two smaller properties matter for what follows:

- **State is half event-sourced.** `events` have a monotonic per-identity
  cursor; `operations` carry an `operation_id` and an `idempotency_key`.
  But `peers`, `grants`, and `identities` are mutable structs overwritten in
  place, so mutations are not yet representable as a replayable log.
- **Peers are endpoint-shaped.** `Peer { id, identity, name, endpoint_id,
  endpoint_addr, aliases, call_mode }` — dial paths, invites, tickets, and
  live-call setup all resolve to an Endpoint. This is the load-bearing
  assumption that has to change.

## 3. Two axes, often conflated

These are inverse problems and idfon has both; only the second is new:

- **Profiles per device** — work / family / agent contexts on one machine.
  This is the current model, documented in `docs/daemon.md` and
  `docs/communication-model.md`. The old `iroh-multi-endpoints.md` note was
  about this axis (battery cost of N live endpoints on mobile).
- **Identity across devices** — one context spanning several machines. This is
  the axis this report is about.

They compose: eventually "work identity on both Mac and iPhone" is one context
across two devices, and the pair-per-device multiplication is real. But the
building block is the second axis.

## 4. Core model

### Account identity vs device endpoint

Introduce a second, app-layer keypair — the **account** — that is *not* the
transport key:

```text
account keypair (app-layer, signing only; never an Iroh Endpoint)
        │  signs
        ▼
signed device set: { EndpointId_A, EndpointId_B, … }
        │  each device still
        ▼
device transport EndpointId (its own key; never shared/copied)
```

- The **account id** is the stable handle contacts refer to. It outlives any
  device.
- Each device keeps its **own** transport key and endpoint, as today.
- The account key's sole jobs: sign device bindings, sign the device set, and
  (optionally) sign account-level state. It is a signing key, not a network
  identity.

**Why the account key must never be bound to an Iroh `Endpoint`:** the
"duplicate active key" failure mode (relay confusion, Pkarr thrash, split-brain
routing) only applies to keys that run endpoints. Keeping the account key out
of the transport layer makes that whole class of problem inapplicable, and
keeps the authority separate from any revocable device.

**Why not just share the transport key across devices:** the second you have
a Mac and an iPhone online together — which for this user is always — you get
exactly the relay/Pkarr conflict and split-brain QUIC handshakes. Never copy a
transport key. Linking a device **issues a new device key**, always.

**Status (2026-12-18):** implemented, with signed device sets (§5). Every
identity's key only signs; each device runs its own `endpoint-<id>.key`. The
2026-09-16 split covered new identities only and fell back to the identity
key for older ones; the 2026-11-24 "one identity" change then stopped making
endpoint keys at all, so until 2026-12-18 every endpoint ran its identity
key. Account-addressed peers, device metadata, sender delivery policy,
standard contact tickets, and endpoint-aware calls are implemented.

### Account-addressed peers

`Peer` gains an `account_id` and a `devices` list. Dialing a peer means
resolving the account to a live device set and trying those endpoints, not
holding one `endpoint_id`. This is the expensive change: it touches the peer
record, `peer.add`, grants (`CapabilityGrant`/`CapabilityTicket` are keyed by
peer subject), invites, tickets, MCP contact tickets, and every dial path.

Do this first. It is the change that determines whether the account key is a
clean addition or a bolt-on to endpoint-shaped assumptions.

### Grants and fan-out

Grants are issued against a peer (account), not a device, and must hold across
the account's devices. Inbound envelopes need an **account-level id** so that
receipt on two devices, or neither, is recoverable: devices must tolerate
duplicates and the sender must be able to deliver to any one device. idfon's
room fan-out (`docs/chatrooms.md`) is the closest existing machinery.

### Discovery model today

A peer's device set is carried in the standard contact/device ticket and peer
record, distributed over the existing Iroh channel when a device is added or
updated. No DNS, WebFinger, or directory service is required by the prototype.

## 5. Signed device sets (2026-12-18)

The identity key signs the list of endpoints it runs on; contacts dial only
what it signed. Code: `idfon_core::devices` (the token), idfon-daemon
`devices.rs` (keys, own sets, contacts' sets).

**Keys.** `identity-<id>.key` signs messages, cards, tickets and sets, and
never runs an endpoint. `endpoint-<id>.key` is this device's transport key.
Loading the store makes it when missing (a new install, a profile carried by
Transfer to New iPhone, which leaves it behind, an identity from before this
change) and replaces one that holds the identity key. It is never copied.

**The token.** `d1.` then unpadded base64url of `version (u64 BE) ‖ count
(u8) ‖ endpoint ids (32 bytes each) ‖ Ed25519 signature`. The signature
covers `idfon-device-set/1\n ‖ account key ‖ version ‖ count ‖ endpoints`,
so it can't be taken for any other signature by the same key. One to eight
endpoints, no repeats, never the account key. One device: 143 characters.
The account id is not in the token; the reader knows whose it should be
(the card's `account_id`, the message's signer) and verifies against that.

**Versions.** Seconds since the epoch, or one past the previous version when
the clock hasn't passed it. A contact keeps the highest version it has
verified; an older set changes nothing, so an old set can't be replayed. A
restored or transferred identity outranks the old phone without knowing its
number.

**Where sets travel.** The identity record (its own set, this device first,
then devices enrolled on its own account's record); every card
(`ContactTicket.device_set`); every direct message and every room message
but call controls (`MessageEnvelope.device_set`, outside the message
signature like `trace`: it carries its own); the contact record
(`Peer.device_set`, the newest verified); a held contact request.

**Rules.**

1. A contact's endpoints come only from the newest set its account signed.
   A card, `peer.add`, `peer.update` or `peer.device.*` naming an endpoint
   no such set names is refused. A rename never trips this: only edits that
   name endpoints are checked.
2. A contact with no set is a single-key node (the edge, an agent holder, a
   build from before this change): its only endpoint is its account key.
   Once a set from that account has been seen, the account key is never an
   endpoint again, so a copy of an old key can't come back.
3. A direct message is taken only from an endpoint the signer's newest set
   names (the stored one or the one it brings); the transport says which
   endpoint the connection authenticated. Room gossip is relayed by members
   and skips this check; its `sender.endpoint_id` claim counts only when a
   set backs it.
4. A newer verified set moves every record of the account: the primary
   endpoint stays if still named, else the device that brought the set,
   else the set's first. Devices no longer named are dropped.
5. Own accounts (a record of one of this store's identities) and virtual ids
   (an MCP server's `--account-id`, not a key) take endpoints as given from
   `peer.device.*` and `peer.update`: the first is what this device signs, the
   second can't sign a message. A *card* for an own account (`peer.add`) must
   name a device the account signed for, or it would add a stranger's device
   to your set; someone else's card may not name this device.
6. A request naming a contact by one of its endpoint ids acts on the
   contact's account (`endpoint_refs_to_accounts`): grants, tickets and
   sessions are keyed on accounts. An account id always means its own
   contact first (`contacts.rs`), whoever else's set names it.
7. A set is its signer's claim; the endpoints in it haven't agreed. One that
   is another contact's identity key (known because that contact has signed a
   set, and such a key runs no endpoint) or one of this store's is left out of
   the record, while the set itself is kept, so older sets stay refused and
   nobody can cut a contact off by getting a colliding card added. A contact
   without a set is not protected this way, only by rule 6: its id is an
   endpoint, and may honestly be in another record.
8. Nothing signs an endpoint's *address*. One that names another endpoint is
   refused with the card, and never dialed when an older build stored it.

**What it buys.** No device can be cloned by copying files: the endpoint key
stays behind, and a copy of the identity key alone dials nothing. A forged
card (Ana's account, Mallory's endpoint) is refused, and a signed message
can't be replayed from another endpoint. A new phone moves contacts as soon
as it talks to them.

**What it doesn't.** The identity key is still on the device, since it signs
every message, so a thief who can open idfon can sign a newer set. Dropping
a lost phone protects only when the thief can't use the app.

**Announcing a move.** Every message carries the sender's set, so a contact
learns a moved device from its next message, presence pings included. For
contacts that get no presence, the daemon also tells them: at start, an
identity whose set is newer than the one its contacts were told
(`devices_announced`) sends `IDFON-DEVICES/1` to every contact it holds a
set for. It goes in the outbox (`durable`), so a contact offline now hears
it on a later retry, and each set is told once. Messages already waiting in
the outbox leave with the set this device signs when they are sent, not the
one they were queued with (and are signed again for the new endpoint):
frozen, they were refused from the new phone and lost. The receiving daemon takes
the set in and drops the message: no event, no chat row, no contact request,
and no doorbell (the apps ring only for their own sends). A sender you
blocked gets the refusal their messages get. Agent holders and
the edge hold no set, so they aren't sent it, and holders drop it if they
get one. What it tells a contact hidden from your presence: that your
devices changed, and roughly when. Your next message to them would tell
them that anyway. A store from before this counts the set it held as told.

**Migration.** An identity from before this change gets an endpoint key on
first start, so its endpoint id changes. Contacts holding its old card dial
the old id, where nothing listens now. Two upgraded devices can't reach each
other until one has the other's new card, so test contacts exchange cards
again and agents are paired again. Single-key nodes (edge, holders) are
unchanged.

## 6. Sender durability and state sync (implemented)

Durability remains P2P by default. The daemon persists complete outbound
operations, including the signed envelope and delivery policy, in embedded
SQLite using WAL mode. Queued/transmitting operations can resume after daemon
restart and re-resolve current peer endpoints.

State mutations emit events. Devices exchange signed event batches over the
`idfon/sync/1` Iroh protocol. The receiving device verifies the account
signature, requires that account to be the receiving identity's own,
confirms the remote endpoint is enrolled for that account, deduplicates event
IDs, and applies supported snapshots deterministically. Merged events take
local cursors; the sender's are ignored. The local `events.merge` RPC applies
the same own-account rule.

> **Warning: own account only.** Until 2026-11-26 the check was "some stored
> peer with this endpoint", which every contact passes: any contact could sign
> a batch with their own key and grant themselves `mcp.transport` or re-point
> another contact (security review C1). Contacts must never be able to sync
> state. If cross-account sync is ever wanted, it needs its own protocol with
> per-event authorization, not a wider gate here. The tests in
> `AGENTS.md` "Security invariants" guard this.

Only contact, grant and room events travel (`SYNCED_EVENTS`); messages and the
rest stay on their device. A grant revoked since is left out, and a contact
keeps the newest devices they signed.

This is a log-union prototype, not a CRDT. Known gaps: a grant the other device
already holds stays there after it is revoked here (no event says so), and
event IDs count per device, so two devices' events can share one and the second
is taken for a duplicate. Blobs continue to use existing tickets.

## 7. Push wake — deferred optional infrastructure

Push is not durability and is not required for P2P operation. The intended
production boundary is a `PushProvider` with no-op and local test
implementations, followed later by APNs/PushKit. Ordinary notifications would
wake the app to perform P2P sync; PushKit would wake CallKit-enabled calls.
Production work requires APNs credentials, device-token registration, provider
service deployment, token lifecycle handling, and real-device tests.

## 8. Public discovery — deferred

Manual standard contact/device tickets are sufficient for the prototype. Public
handles and directories remain future work. If needed, use authenticated
WebFinger/HTTPS rather than public DNS device graphs.

## 9. Mailbox/store-and-forward — deferred optional transport

A mailbox is intentionally not required. Pure P2P plus durable sender-side
operations is the default. Add an untrusted mailbox only if recipient-side
durability or delivery while the sender is offline becomes a product
requirement.

## 10. Enrollment and revocation

- **Enrollment** is out of band: the new device receives the account public key
  and a one-time bootstrap (QR). It generates its own transport key, proves
  possession, and the account signs `"device EndpointId X belongs to me"`.
- **Revocation** removes X from the signed device set. No account rotation, no
  coordination with the lost device.
- **Account rotation** happens only if the account key itself leaks.
- **Recovery:** an account with no recoverable device is an account lost.
  Either the account key is backed up (e.g. Keychain / recovery phrase) or the
  design accepts loss. Decide explicitly.

## 11. Lazy mobile binding (landed 2026-09-16)

*Superseded 2026-11-24, then 2026-12-09: a store holds the named and the
anonymous identity, and the anonymous one binds on first use
(`docs/identity.md`, `docs/daemon.md`).*

The daemon now honours `IDFON_LAZY_IDENTITIES` (set by the iOS app): startup
binds and wires only `default` and the active identity, and `identity.use`
binds a switched-to identity on demand. Desktop is unchanged (all identities
bound concurrently). Guarded by the
`lazy_startup_binds_default_and_active_only` test.

## 12. Sequencing and status

1. Account/endpoint identity split — **implemented** (signed device sets,
   2026-12-18, §5).
2. Account-addressed peers and device operations — **implemented**.
3. Sender delivery policy — **implemented**.
4. Conversation authorization and deduplication — **implemented**.
5. Standard tickets and client pairing — **implemented**.
6. Calls and MCP endpoint selection — **implemented**.
7. Sender durability with embedded SQLite — **implemented**.
8. Signed event capture, merge, and Iroh sync — **implemented**.
9. Push wake — **deferred optional infrastructure**.
10. Public discovery — **deferred**.
11. Mailbox/store-and-forward — **deferred optional transport**, not a blocker.

## 13. Invariants

- A transport key is single-host and is **never copied**. Linking a device
  issues a new key.
- The account key is never bound to an Iroh `Endpoint`.
- A contact's endpoints come only from the newest device set its account key
  signed (§5).
- Every account needs at least one recoverable device, or its loss is
  accepted.
- iOS is an **intermittent recipient**: anything that must arrive has to
  survive the phone being suspended indefinitely.

## 14. Open questions

- **One account per human, or per context?** Work/family contexts suggest per
  context; a single human handle would then need a layer above.
- **Who runs the mailbox?** Self-hosted, or a small managed service; and does
  it also cache blobs?
- **Cost model** for the untrusted service — storage, retention, and abuse
  handling.
- **Account recovery** UX (backup vs. accepted loss).
- Whether desktop should keep all identities live or also go lazy.

## Appendix — appraisal of the superseded notes

- `iroh-managing-ids.md`: correct key-hierarchy shape (per-device endpoints,
  signed bindings, revocation without master rotation). Overstates "separate
  Node processes" — distinct `Endpoint`s in one process suffice, which idfon
  already does. Hand-waves the two real costs: account addressing and merge
  semantics.
- `iroh-names.md`: right *shape* (signed handle directory) but solves
  cold/public discovery, which idfon does not have. Reusable later as
  WebFinger-with-auth; public DNS TXT is the wrong default for a private app.
- `iroh-multi-endpoints.md`: covers profiles-per-device, not
  identity-across-devices; useful for the lazy mobile binding and push pattern,
  wrong to present push as the durability story (that is the mailbox).
