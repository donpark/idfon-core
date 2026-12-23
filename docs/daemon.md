# Daemon rationale

Why `idfond` exists as a separate process, what it is responsible for, and —
just as important — what it deliberately does *not* do.

## The one-line model

The daemon owns **the network that exists even when no app is running**, and
the **state that many local agents must share safely**. Everything
interactive and ephemeral lives in the client (GUI, CLI); everything that must
outlive a client or be single-writer lives in the daemon.

## The daemon is packaging, not semantics

The product is a set of feature functions over a local store plus an optional
transport (`crates/idfon-daemon`, the `handle_request` pipeline); `idfond` is
one *packaging* of them — a process serving them over a JSON RPC bridge
(`idfon-client`) — and the iOS app is another, embedding the same functions
and calling them in-process (`idfon_request`). Function names carry no
"daemon"; the packaging is chosen by the target build. The rule covers every
name: "daemon" survives only where it names the daemon itself — `idfond`, the
run/serve packaging in `crates/idfon-daemon`, the `idfon_daemon_run` C entry,
mac's `DaemonClient`/`DaemonRuntime` (real daemon clients) — while the iOS
app's client-side types are `IdfonClient`, `IdfonRuntime`, `IdfonPaths`
(names kept only for legacy reasons were renamed 2026-10-15).

Two properties the code enforces:

- **Store-only functions take no transport** — `peers`, `identities`,
  `room.list`, `events*`, `operation.*`, `message.receive`, `access.*`,
  `media.session.*`, `policy.*`, `identity.*`, … They serve the moment the
  store opens, so no client's display data ever waits for endpoint binding.
- **Transport-dependent functions accept `Option<&…>`** — `message.send`,
  `room.*`, `events.sync`, `contact.ticket`, `mcp.listen`,
  `media.live.answer`, `gateway.*`, `provider.*` fail closed with a *retryable*
  error while the endpoints bind (a send never records an operation that is
  doomed to fail); `peer.add` degrades gracefully (its transport use is
  enrichment only). Startup serves reads first and binds endpoints ASAP,
  concurrent with the first requests.

## What the daemon earns

1. **Reachability that outlives apps.** Closing a window doesn't drop the
   persona offline; invites/messages/blob fetches still land. Idle-exit bounds
   the resource cost (see `IDFON_IDLE_EXIT_SECS`); `--keep-alive` pins it.
2. **Delivery guarantees for in-progress work.** Sends retry through the
   operation queue, event history is retained for later pickup (`recv`), and a
   send survives the initiating app quitting a second later.
3. **Key custody.** Identity keys live in the daemon store; local agents
   authenticate over the local socket and the daemon signs envelopes on their
   behalf. Agents never hold key material.
4. **Single-writer state.** Peers/grants/history/events/blobs with one lock
   domain. Multi-process alternatives are known-bad: two `FsStore`s on one
   `blobs.db` deadlock; two daemons on different data dirs split-brain.
5. **Blob serving while you're away.** Peers fetch content from your node on
   the daemon's listener; a transfer doesn't die because the sending agent
   closed.
6. **One feature surface for every client shape** — CLI (stateless), macOS GUI
   (thin), iOS (embedded, since iOS can't background). The daemon is
   embeddable; that's why iOS works.

## What the daemon deliberately does not do

- **No real-time media path.** Live audio/video capture, publish, subscribe,
  and decode run in the client process with client-owned iroh endpoints
  (`crates/iroh-c-ffi/src/media.rs`); peers connect directly via live
  tickets. The daemon is signaling-only for calls.
- **No UI, no mediation of interactive traffic.** It is signaling + storage +
  liveness, thin by design.

## Starting up: what stops it and what does not

On an iPhone the daemon is the app: if it does not start, nothing works. So
startup stops only when going on would lose or replace something
(`Store::load`, `run` in `crates/idfon-daemon/src/lib.rs`):

- **A save that fails does not stop it.** Loading re-saves what it read and
  what it derives (migrations, endpoint ids); on a full disk those saves are
  logged and skipped. Only a newly made key must be saved.
- **The state lives in `state.db`**, in WAL mode, on one connection kept
  open between saves (`with_state_db`): the `state` row holds the store as
  JSON except operations, events and grants, which are a row each in
  `records`, in order by `seq` (`records.rs`). A save writes only the
  records that changed: it walks the collections against what the last
  save wrote, comparing pointers (records are shared `Arc`s, copied on
  write), and the `meta` row's generation tells it when another save
  replaced that base, so it writes everything instead. Read it with
  `sqlite3 state.db 'SELECT json FROM state' | jq` and
  `sqlite3 state.db "SELECT json FROM records WHERE collection = 'operations' ORDER BY seq"`.
  Stores from before 2026-12-19 kept everything in the `state` row and
  load from it (their first save writes the rows); builds before then
  also wrote a pretty `state.json` on every save, which loading from the
  database removes, and a profile with no database still loads from it.
- **A database that cannot be opened stops it.** `state.db` that exists but
  does not open is an error, never "no state yet": a fresh store, or the
  older JSON export, would be saved over the real state later.
- **One bad send or event does not stop it.** A row of `operations` or
  `events` that no longer decodes is left out, counted in the log by
  collection (never with what it holds), and stays in the database. A
  contact, block or grant that doesn't decode does stop it: leaving one out
  would change what others may do without a word (`read_rows`).
- **A missing key stops it.** When the state records a public key for an
  identity and `identity-<id>.key` is gone, the daemon says so and exits
  instead of making a new key, which would be a new identity under the old
  name. A first launch and Delete All Data record no key, so they make one.
- **Key files are written whole**: a temporary file (0600), synced, renamed.
- **The socket is optional on an iPhone** (`SOCKET_REQUIRED`): the app calls
  in-process, so a socket that cannot be bound is logged and skipped.
  Everywhere else, and in the simulator, it is required.

## Multi-agent model ("why per-identity" — verified 2026-09-08)

Any number of local agents may use idfon at once. The split that makes this
scale:

- **Daemon (listening + in-progress + state):** one listener per identity,
  running concurrently — receiving, blob serving, queued/retrying sends,
  shared stores. These must outlive agents and be singletons.
- **Agents (interactive):** view state, event polling, live media — already
  direct, no daemon mediation needed.

**Two identities (2026-12-09).** A store holds the named identity
(`default`) and the anonymous one; other selves are tags on contacts
(`docs/identity.md`). Startup binds `default`, and `anonymous` only once its
card has been handed out or a contact is bound to it; otherwise
`ensure_identity_live` binds and wires it on first use (its card exported, a
contact added to it). Requests route by contact, not by a session identity.
Historical notes follow (`identity.use` and `IDFON_LAZY_IDENTITIES` are gone).

**The daemon runs one endpoint per identity, concurrently.**
`idfon_core::transport::TransportManager` holds a
`HashMap<identity, endpoint>`; `send(identity, …)` routes through the sending
identity's own endpoint. Desktop startup binds `default` plus every other
identity. On mobile (`IDFON_LAZY_IDENTITIES`, set by the iOS app) startup binds
only `default` and the active identity — idle endpoints die on background
anyway — and `identity.use` binds a not-yet-bound identity on demand, wiring
its receiver, MCP relay, gossip, and rooms at that point. Daemon traces confirm
concurrent delivery for two identities in one daemon.

**Identity key vs endpoint key.** The identity key (`identity-<id>.key`)
only signs: envelopes, cards, grants and the identity's device set. Each
device runs its own endpoint key (`endpoint-<id>.key`), which loading the
store makes when missing and which is never copied (Transfer to New iPhone
leaves it behind). The identity's signed device set names this device's
endpoint, so contacts can check a card or a message against it. See
`docs/multi-device.md` §5.

Client responsibilities under this model:

- A client connection carries a **session identity** (persisted `active`
  identity, overridable per request) used to default identity-scoped requests.
- GUIs that surface invites from the initial events drain must adopt the
  caller into their send target (`withInboundTarget`) and build idempotency
  keys that are unique across app relaunches (`${tickAt}-…`, not just
  history-length) — the daemon deduplicates operations forever and rejects
  reused keys with different content (conflicts are logged since 2026-09-08).

## The trade, stated honestly

If neither "the network exists when my apps don't" nor "many local agents, one
persona, no key/store contention" mattered — a single app, always open,
owning its keys — the daemon could be embedded and the IPC layer deleted. With
CLI + GUI + iOS clients and multiple local agents, those two properties are
the product, and the daemon is the cheapest structure that provides them.
