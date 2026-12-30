# Relay configuration: selection at runtime, never compiled in

Relay selection — which relays an endpoint uses — is **never hardwired into a
binary**, and there is **no default**: every endpoint bind (message
transport, call media, blobs) resolves it at runtime and **fails** when
nothing sets it (`no relay configured`). Precedence is **parameter >
configuration**, merged *per field* (the highest source that sets a field
wins):

1. **parameter** — per-run input:

   | Surface | Form |
   | --- | --- |
   | `idfond` | `--relay-urls <urls> --relay-only`; the token only from `IDFON_RELAY_TOKEN` or the config file, since `ps` shows arguments to every local user |
   | `idfon` CLI | same flags (global; forwarded to an auto-started daemon) |
   | iOS / mac app | launch args `-relayurls <urls> [-relaytoken <token>] [-relayonly]` — a per-run override, never persisted |
   | C-FFI | `idfon_relay_settings_set(urls, token, only)` — what the apps call for their in-process endpoints |
   | environment | `IDFON_RELAY_URLS` / `IDFON_RELAY_TOKEN` / `IDFON_RELAY_ONLY` — the bottom of the parameter tier (headless processes, scripts, tests). Environment variables are not a sufficient channel for the apps: they want a persisted setting plus a launch-arg override. |

2. **configuration** — the persisted setting:

   - the apps' **Relay** settings (iOS: peer-list screen, mac: menu sheet),
     stored in `UserDefaults` and applied at process start;
   - `[relay]` in `~/.idfon/config.toml` for headless daemons/CLI (see
     `docs/config.md`; the legacy `~/.idfon/relay.conf` is still read for
     keys `config.toml` leaves unset):

     ```toml
     [relay]
     # comma-separated relay URLs, "idfon" for idfon's relays, or "none" for no
     # relay (required)
     urls = "idfon"
     # shared bearer token; leave unset for allowlist / HTTP-callout relays
     token = "…"
     # relay-only: drop IP transports (enterprise NAT / tests)
     only = false
     # path policy (below): file transfers / call media
     bulk = "auto"
     media = "any"
     ```

There is no third tier. n0's public relays are never used: they are for
development and hobby use, and every endpoint starting from iroh's N0 preset
would also publish its address to n0's DNS. idfon's own processes set the
relay where they start: the phone apps' Relay setting defaults to `idfon`; the
Mac app, the edge and the agents' deployments list our relays by URL; tests
set `none` (direct on loopback) or run a local relay.

Field semantics: `urls` is a comma-separated relay URL list, `idfon` (idfon's
relays, whichever they are now: "A relay list that grows" below) or `none` (no
relay: direct paths only). `idfon` may stand in a list beside relays of your
own; it then means the ones known at that start, and `token` goes to yours
only. Unset, empty or unparseable is an error, never a
fallback. A plain-`http://` URL is taken as a loopback dev relay
(`iroh-relay --dev`): no QUIC address discovery is probed for it, since
it has no TLS and the probe would hold homing for its 3 s timeout.

**Our relays only.** Three things keep an endpoint off every relay but the
configured ones (`idfon_core::tls::builder`, `idfon_core::relay::apply`):

- *No n0 preset*: the builder starts empty, so neither n0's relays nor n0's
  DNS (pkarr publishing and lookup) are added.
- *Relay lookup instead of DNS*: `relay::RelayLookup` answers every endpoint
  id with the configured relays. Nothing is published; a peer known only by
  its id (a live ticket) or by a stale address (an old card naming n0's
  relay) is reached through our relay, where it is homed too.
- *Map only* (`relay_map_only`, our iroh fork): iroh otherwise sends through
  whatever relay a peer's address names, connecting to it if needed. With
  it, a relay outside the map is never contacted; a peer homed there is
  reachable directly or not at all.

Test: `tests/relay_selection.rs` (a stale address connects through our
relay; a peer on another relay is never reached through it). `token` applies only with a
custom map (`shared_token` relays; prefer relays that authorize endpoint ids
or call an auth service — those need no client token, and a token baked into a
binary is extractable and cannot be revoked per device, so provision it at
runtime). `only` (relay-only) is sticky across sources and orthogonal to the
map: it drops IP transports so the endpoint publishes no direct addresses.

**Trust anchors.** The relay client verifies the relay's TLS certificate
against Mozilla's roots. A relay with a **private CA** (self-hosted, or the
patchbay lab) needs `IDFON_RELAY_CA_FILE=<pem>` — a PEM bundle trusted
*instead of* the public roots (`idfon_core::relay::ca_override`). It can
also be set as `relay.ca_file` in `config.toml`. Peer connections are unaffected — they authenticate with raw
public keys, not PKI.

**Relay protocol v3 required.** Every endpoint requires relay protocol v3
(`idfon_core::tls::builder`), which binds the client's handshake signature
to the relay URL it dialed. Without it, a relay we connect to can replay the
signature to another relay and take over our slot there. A relay must run
iroh-relay 1.6 or later with `relay_urls` set to the URLs clients dial
(defaults from `tls.hostname`; a manual cert or `--dev` relay needs it set
explicitly). Any other relay is refused, both as our home relay and as a
peer's home relay. `relay.idfon.net` offers v3.

**Path policy** (`bulk`, `media`; idfon-home `docs/stream-affinity.md`).
Which network paths a stream's data may use, applied with iroh's stream
affinity (`idfon_core::affinity`). It resolves with the same precedence:
`--relay-bulk` / `--relay-media`, `IDFON_RELAY_BULK` / `IDFON_RELAY_MEDIA`,
the apps' `-relaybulk` / `-relaymedia` launch args and `RelaySettings`, and
the C-FFI `idfon_relay_policy_set(bulk, media)` (its own call, so it never
clears the relay selection and vice versa).

| Key | Values | Default |
| --- | --- | --- |
| `bulk` | `auto`: direct paths, or a relay other than the shared free ones (ours, n0's) · `direct-only` · `any` | `auto` |
| `media` | `any`: the relay is the call's fallback · `direct-only`: media groups only on direct paths | `any` |

Under `auto`, a peer homed on its own relay (enterprise, paid) serves files
over it; a peer on our free relay never serves file data through it (relay
bandwidth is a cost; the free tier relays small traffic only), and a
transfer with no direct path waits. Blobs of 256 KiB or less are exempt.

Worked examples (per field):

- config file sets `urls` + `token`, run with `idfond --relay-only` → the
  configured relay is kept and forced relay-only.
- config file sets `urls`, `IDFON_RELAY_TOKEN` is exported → file URLs with
  the env token.
- app settings set `urls`, launch passes `-relaytoken X` → settings URLs with
  token `X` for that run only; the next launch uses the settings again.

## Several relays

idfon runs one free relay per region (idfon-home
`docs/relay-capacity-2026-12-12.md`; `affinity::IDFON_RELAYS` names them):
`https://relay.idfon.net:8443` (San Francisco, beside the edge),
`https://icn.relay.idfon.net` (Seoul) and `https://ewr.relay.idfon.net` (New
Jersey), live since 2026-12-12. Every endpoint has them all in its map. There
is no lookup service for which relay a peer is on: an endpoint takes the closest
relay as home (iroh's net report), `RelayLookup` answers every id with every
relay, and iroh sends a dial's first packets through each. The peer's home
relay delivers them (as does any relay the peer is connected to, such as one
it dialed through in the last minute), so the connection meets there and
stays (`tests/multi_relay.rs`). Nothing is published, and a phone that travels
needs no record updated.

What it costs and where it stops:

- **A connection to every relay per cold dial.** The dialer connects to each
  relay it sends through (iroh closes a non-home relay connection after 60 s
  without writes). Fine for a handful of relays; at dozens, publish each
  endpoint's home relay instead (our own iroh-dns-server).
- **Every relay needs IPv6 (an AAAA record).** On a dual-stack network the
  net report picks a home after QUIC address discovery answers from two
  relays over IPv4 and one over IPv6. With IPv4-only relays it waits for an
  HTTPS probe from *every* relay instead: at each start it waits for the
  farthest relay, and for the full 3 s probe timeout while one relay is
  down (measured 2026-12-12).
- **A hung relay delays no dial** (tested): sends to each relay run
  concurrently. In the map it does delay startup on IPv4-only relays (the
  point above).
- **A relay that dies strands its endpoints until their next net report.**
  Nothing in iroh re-homes on relay loss; a net report runs every 20-26 s
  (or on a network change), and moving off a dead relay took 43-44 s
  (measured 2026-12-12). Meanwhile dials by id can't reach those endpoints
  (they can still dial out). After the report they are homed on the next
  closest relay and new dials find them there (tested). Connections open
  through the dead relay don't move either (iroh opens no relay path on an
  existing connection): they close at their idle timeout and the next dial
  reconnects. Still better than one relay, whose outage strands everyone.
  Running a net report when the home relay's connection fails would cut the
  wait (not done: `Endpoint::network_change` would also make every
  connection revalidate its paths).
- **Every endpoint must know every relay.** One whose map lacks a relay can't
  dial peers homed there (they can still dial it). With `urls = "idfon"` it
  learns of new ones by itself (next section); a deployment that lists URLs
  has to be told before peers home on a new one.

## A relay list that grows (`urls = "idfon"`)

A relay added after a build shipped would strand its users from everyone on
that build. So `idfon` means the relays built in (`affinity::IDFON_RELAYS`)
plus the ones looked up (`idfon_core::relay_list`):

- **The record.** `_features.idfon.net`, a TXT record it shares with the HEVC
  switch (`idfon_core::switches`): `hevc=1 relays=icn,ewr`. A region id can
  only mean `https://<region>.relay.idfon.net`, so a forged answer (DNS isn't
  signed) can't name someone else's server: the relay must still show a
  certificate for our name.
- **Five relays in all,** the built-in ones included (`MAX_RELAYS`). iroh asks
  only the first five of a map, in URL order, for the endpoint's public
  address. With 3 running and 3 dead ones ahead of them, an endpoint started
  in 3.0 s, not 0.4 s; with 5 dead ones it learned no public address, so few
  direct paths (2026-12-29). A forged answer could list them. More than five
  relays needs that limit raised in our iroh fork first.
- **When.** The daemon asks at start and hourly, and the apps when they come
  to the front; nothing waits for the answer. After a failure it waits longer
  each time, up to the hour. A process on relays of its own never asks.
- **One live map.** Every endpoint in the process shares one `RelayMap`, and
  `RelayLookup` reads it at each dial, so a looked-up relay works at once for
  endpoints already running; they consider it as a home at their next full
  net report (within 5 minutes). One the record no longer names stays while
  the process runs, unless the map is full: then it makes room for a named
  one, once two answers in a row left it out (a single one could be forged).
- **No answer changes nothing,** and neither does a deleted record, though
  that one switches HEVC off. The last answer is kept in `<data dir>/relays` and never expires. A region the record
  drops is forgotten at the next start; a built-in one never is. Our record
  without `relays=` is an answer that names none, so it clears a saved list.

A new relay is listed, stopped, for days before it runs, so that no phone
homes on it while another doesn't know it. Relays that refuse connections add
about 0.2 s to a start and nothing to a dial, also where UDP is blocked.
Tests: `relay_list.rs` and `switches.rs`; `tests/relay_list.rs`;
`tests/multi_relay.rs` `a_relay_added_while_running_is_used_without_a_restart`,
`a_full_list_of_stopped_relays_slows_nothing`.

## Direct paths for contacts only (`relay-gate`)

Built with the `relay-gate` feature (idfon-core, idfon-daemon, iroh-c-ffi),
the identity endpoints keep everyone except your peers on the relay: a
stranger who connects learns none of your IP addresses from the connection,
and you never send to theirs. Cards still carry them until they drop direct
addresses (idfon-home `docs/ip-exposure.md` plan step 4). Peers are your contacts, room members and your own devices; a
contact goes direct once both of you have the other as a peer.
`endpoint.direct_paths` / `IDFON_DIRECT_PATHS` = `contacts` (default) or
`everyone` (agents, servers, enterprise deployments on a trusted network).
It needs the iroh and noq forks pinned in the workspace `Cargo.toml`
(n0-computer/iroh#3535); without the feature, nothing changes. Background:
idfon-home `docs/ip-exposure.md`.

## Post-quantum key exchange (`tls.key_exchange`)

Every iroh connection (peers, relay HTTPS, relay address discovery) offers
hybrid X25519MLKEM768 first (`idfon_core::tls`). `tls.key_exchange` /
`IDFON_TLS_KEY_EXCHANGE` decides what happens with a peer or relay that has
no ML-KEM (iroh before 1.7, or built with plain `ring`):

- `prefer-hybrid` (default): fall back to X25519.
- `require-hybrid`: refuse it. The dial fails at once (noq 1.7 sends the
  CONNECTION_CLOSE, n0-computer/noq#892).

An unknown value is read as `require-hybrid`. Between two endpoints that both
offer hybrid nothing changes: TLS 1.3 signs the handshake, so an attacker
can't force X25519 either way. So requiring it guards against misconfigured
and old peers, and is policy. TLS to services we don't run (speech and LLM
providers) keeps preferring. The apps have no switch for it yet.

Our relay has the same choice in its own config: `[tls] key_exchange =
"prefer-hybrid" | "require-hybrid"` (iroh fork, `iroh-relay` built with
`tls-aws-lc-rs`; idfon-edge deploys it).

## What each process does

| Process | Configuration | Parameter |
| --- | --- | --- |
| `idfond` | `[relay]` in `~/.idfon/config.toml` | `--relay-…` flags, `IDFON_RELAY_*` |
| `idfon` CLI | (its daemon's) | `--relay-…` flags, forwarded to the daemon it auto-starts |
| mac app | **Relay** settings (UserDefaults) | launch args; the in-process daemon + media endpoints via the FFI setter |
| iOS app | **Relay** settings (UserDefaults) | launch args; the in-process daemon + media endpoints via the FFI setter |
| Android app | **Relay** setting (its preferences) | none; the in-process daemon + media endpoints via the FFI setter |

The resolution itself lives in one place, `idfon_core::relay`
(`crates/idfon-core/src/relay.rs`): `resolve()` (precedence),
`endpoint_builder()` (the empty `tls::builder()` + resolved selection +
relay lookup; an error when no relay is set). Every bind site
uses it — `idfon-core::transport`, `idfon-media` live endpoints, the
`iroh-c-ffi` media/blob endpoints, `idfon-daemon`'s blob provider, the
`eve-idfon` blob endpoints. The FFI `EndpointConfig` enum stays
`Disabled|Default`: `Default` resolves the process's selection at bind time,
so no relay map crosses the C ABI and nothing is compiled in.

## Why the vendored libs matter

The apps link prebuilt Rust artifacts (`libiroh_c_ffi.a` on iOS, `.so` on
Android, `.dylib` on macOS), staged by each app's `build-deps.sh`. A change in `idfon-core` reaches the apps only after
those scripts re-stage the libs — see `docs/build.md`. The relay selection
above is read at runtime, so once the libs are current, changing relay needs
**no rebuild**: settings, a launch arg, a flag, or `~/.idfon/config.toml`.
