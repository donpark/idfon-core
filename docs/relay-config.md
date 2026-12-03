# Relay configuration: selection at runtime, never compiled in

Relay selection — which relays an endpoint uses — is **never hardwired into a
binary**. Every endpoint bind (message transport, call media, blobs) resolves
it at runtime. Precedence is **parameter > configuration > default**, merged
*per field* (the highest source that sets a field wins):

1. **parameter** — per-run input:

   | Surface | Form |
   | --- | --- |
   | `idfond` | `--relay-urls <urls> --relay-token <token> --relay-only` |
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
     # comma-separated https://… relay URLs (overrides the N0 set)
     urls = "https://relay.example:8443"
     # shared bearer token; leave unset for allowlist / HTTP-callout relays
     token = "…"
     # relay-only: drop IP transports (enterprise NAT / tests)
     only = false
     # path policy (below): file transfers / call media
     bulk = "auto"
     media = "any"
     ```

3. **default** — the N0 public relay set (the iroh preset). Out of the box
   nothing is configured and every peer runs on N0.

Field semantics: `urls` is a comma-separated `https://…` list; an empty or
unparseable list falls back to the default map. `token` applies only with a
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
(`idfon_core::tls::n0_builder`), which binds the client's handshake signature
to the relay URL it dialed. Without it, a relay we connect to can replay the
signature to another relay and take over our slot there. A relay must run
iroh-relay 1.6 or later with `relay_urls` set to the URLs clients dial
(defaults from `tls.hostname`; a manual cert or `--dev` relay needs it set
explicitly). Any other relay is refused, both as our home relay and as a
peer's home relay. The n0 relays and `relay.idfon.net` offer v3.

**Path policy** (`bulk`, `media`; idfon-home `docs/stream-affinity.md`).
Which network paths a stream's data may use, applied with iroh's stream
affinity (`idfon_core::affinity`). It resolves with the same precedence:
`--relay-bulk` / `--relay-media`, `IDFON_RELAY_BULK` / `IDFON_RELAY_MEDIA`,
the apps' `-relaybulk` / `-relaymedia` launch args and `RelaySettings`, and
the C-FFI `idfon_relay_policy_set(bulk, media)` (its own call, so it never
clears the relay selection and vice versa).

| Key | Values | Default |
| --- | --- | --- |
| `bulk` | `auto`: direct paths, or a relay other than n0's public ones · `direct-only` · `any` | `auto` |
| `media` | `any`: the relay is the call's fallback · `direct-only`: media groups only on direct paths | `any` |

Under `auto`, a peer homed on its own relay (enterprise, paid) serves files
over it; a peer on the n0 default never serves file data through n0, and a
transfer with no direct path waits. Blobs of 256 KiB or less are exempt.

Worked examples (per field):

- config file sets `urls` + `token`, run with `idfond --relay-only` → the
  configured relay is kept and forced relay-only.
- config file sets `urls`, `IDFON_RELAY_TOKEN` is exported → file URLs with
  the env token.
- app settings set `urls`, launch passes `-relaytoken X` → settings URLs with
  token `X` for that run only; the next launch uses the settings again.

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

## What each process does

| Process | Configuration | Parameter |
| --- | --- | --- |
| `idfond` | `[relay]` in `~/.idfon/config.toml` | `--relay-…` flags, `IDFON_RELAY_*` |
| `idfon` CLI | (its daemon's) | `--relay-…` flags, forwarded to the daemon it auto-starts |
| mac app | **Relay** settings (UserDefaults) | launch args; the in-process daemon + media endpoints via the FFI setter |
| iOS app | **Relay** settings (UserDefaults) | launch args; the in-process daemon + media endpoints via the FFI setter |

The resolution itself lives in one place, `idfon_core::relay`
(`crates/idfon-core/src/relay.rs`): `resolve()` (precedence),
`endpoint_builder()` (the N0 preset + resolved selection). Every bind site
uses it — `idfon-core::transport`, `idfon-media` live endpoints, the
`iroh-c-ffi` media/blob endpoints, `idfon-daemon`'s blob provider, the
`eve-idfon` blob endpoints. The FFI `EndpointConfig` enum stays
`Disabled|Default`: `Default` resolves the process's selection at bind time,
so no relay map crosses the C ABI and nothing is compiled in.

## Why the vendored libs matter

The apps link prebuilt Rust artifacts (`ios/Vendor/…/libiroh_c_ffi.a`,
`mac/Vendor/libiroh_c_ffi.dylib`, staged by `ios/build-deps.sh` /
`mac/build-deps.sh`). A change in `idfon-core` reaches the apps only after
those scripts re-stage the libs — see `docs/build.md`. The relay selection
above is read at runtime, so once the libs are current, changing relay needs
**no rebuild**: settings, a launch arg, a flag, or `~/.idfon/config.toml`.
