# Idfon docs index

**Read this first, then open only the files you need.** Do not bulk-read `docs/`
— most questions touch one or two entries below.

Older docs and dated entries name files that aren't here. `ios/…` and `mac/…`
are the private app repositories. `ports/…`, `docs/voice-decisions.md`,
`docs/voice-tyger*.md` and other files you can't find are in a private archive
of the project's early history, as are issues under `donpark/idfon-legacy`.

Status legend: **current** = describes the code as it is; **as-built** = a plan
kept because it records decisions; **design** = not all implemented.

## Orientation

| Doc | Covers | Read when |
| --- | --- | --- |
| `../AGENTS.md` | repository working rules, the **security invariants** (state sync own-account only, call media members-only, remote handlers check the QUIC remote id; each with its guard test), the regression zones and the checks to run | checking agent workflow rules, or touching sync, call media, or any remote-reachable handler |
| `carried-state.md` | state that outlives what made it (statics, singletons, saved values, memos): scope and end, version, expiry, the authority check, self-healing; the `carried-state:` annotation, `scripts/carried-state.py`, `idfon_core::memo` and IdfonShared `MemoSlot` | adding a static, a singleton field, a saved value or a queue; changing what a saved value means or how it is written; a failure path that could leave a user stuck |
| `communication-model.md` | identities, peers, messages, grants | anything about the core model |
| `daemon.md` | why there is a daemon at all; the daemon as packaging of the feature functions | questioning the process model |
| `protocol.md` | daemon JSON IPC methods/params, contact requests (unknown senders), introductions (the signed token, `contact.introduce`/`contact.inspect`), short links (`contact.link`/`contact.resolve`) | adding/changing an RPC or a client |
| `ink.md` | marks drawn in a 1:1 call (a shared glass; tools, the first fading): the `ink` track in the call broadcast, its value, its bounds against the other side, the C ABI, how the apps fade them | changing how marks travel or are bounded |
| `live-control.md` | the 1:1 call control envelope (`IDFON-LIVE/1`): actions, fields, flows, the call id, the two codecs (Rust `idfon_protocol::live_control`, Swift IdfonShared) and their shared conformance vectors | changing call signaling, or adding a call-control field |
| `build.md` | which subprojects to rebuild after a change; the Rust/FFI target dirs; `pnpm build`/`pnpm voice build` orchestration; build-time options (`IDFON_TTS_PHONON`) | touching a shared crate or the c-ffi crate, unsure what needs rebuilding, building/cleaning everything, or toggling a build-time option |

## Platforms and apps

| Doc | Covers |
| --- | --- |
| `durable-files.md` | Durable file publication independent of sessions/agent lifecycle: the edge's content-addressed store (`/files`, `/models`), `idfon publish`, 24 h user pins / permanent operational pins, the agent tool, BunnyCDN, ops-only takedown with a sticky blocklist and write rate limits; as-built (no paid tier) |
| `mcp-control.md` | MCP control-surface access model: three approval tiers over iroh/capability tickets, the request-time approval block (lock-screen actionable variant), verb-class scoping, audit-over-Diag; initial read-only tool slice |
| `contact-exchange.md` | vCard contact cards: the NameDrop substitute, `idfon://add/` deep links, QR, import/export surfaces, the approval modal (rename/deny, admission-code auth, introductions), the test-contacts page (`scripts/test-contacts-page.mjs`) |

## Networking, addressing, transport

| Doc | Covers |
| --- | --- |
| `idfon-gateway.md` | `idfon://` addressing, loopback gateway, HTTP/3 provider |
| `multi-device.md` | one account across devices; signed device sets: the identity key signs, each device runs its own endpoint key (§5) |
| `relay-config.md` | relay selection at runtime — parameter (flags / app launch args / FFI / `IDFON_RELAY_*`) > configuration (app Relay settings, `~/.idfon/config.toml`), no default (bind fails); our relays only (no n0 relays or DNS); several regional relays with no lookup service (IPv6 required); `idfon`, a relay list that grows without an update; who honors it and why the vendored libs must be re-staged (as-built) | configuring a relay, adding a relay region, changing relay without a binary rebuild, precedence questions |
| `config.md` | where idfon keeps things (home, daemon data, socket, `config.toml`), profiles, every setting and its env var, the `/tmp` data migration, `idfon config path`/`show` (as-built) | finding a file, adding a setting, running a second daemon, or debugging "wrong identity" |
| `chatrooms.md` | rooms, direct fan-out, gossip |
| `identity.md` | the named and the anonymous identity, routing by contact (identity follows the card), the anonymous endpoint's lazy start, tags on contacts and what each lets contacts see (presence, photo), introductions and Ask Contacts Not to Share My Card (the automation rules), the migration |
| `chat-envelopes.md` | typing, read receipts, reactions, edits, presence, profile photos, doorbell keys, knocks, cards, group invites, introduction notices, sharing preferences: the app-to-app envelopes and how they name a message; group links (the plain-text join request) |
| `mcp-transport.md` | idfon as an MCP transport binding (implemented) |

## Media

| Doc | Covers |
| --- | --- |
| `media-adapter-seam.md` | media seams: shell capture push, the in-memory video render callback, bundled playback / shell playback callback |
| `media-adaptation.md` | live-call robustness: VoIP field knowledge (jitter buffers, Opus FEC/DTX/ABR, GCC/SCREAM, Wi-Fi↔cellular handover, burst/gap loss metrics), our MoQ/iroh stack reviewed against it (what `adaptive.rs`/`NetworkSignals`/moq knobs cover vs gaps), dynamic demand-based media configuration, current 60 ms initial / 60–200 ms adaptive playout target, the video rendition ladder and slide-up rung choice, why the photo-first gate was removed (#208), prioritized test/change list |
| `moq-fork.md` | the `donpark/moq` and `donpark/iroh-live` forks: pins, what each carries (libopus 1.6.1, loss recovery, FEC knob, LiquidCodec; audio renditions, bitrate retune), moving a pin, and the one-source-per-family rule | when touching the moq/media transport stack, updating the fork or the iroh-live pin, or debugging split `moq_net` types |

## Artifacts and agents

| Doc | Covers |
| --- | --- |
| `webmcp-bridge.md` | WebMCP bridgehead + MCP as the app↔agent surface: pages over the gateway for bytes, WebMCP as the in-page declaration shim, MCP over `idfon/mcp/1` for tool exposure, `ui.serve`/`ui.tools` grants for authority, trust tiers and IPAE gating, P0–P4 (design) |
| `reply-blocks.md` | what a reply is: the named block set (`Text`/`Speak`/`Artifact`/`View`/`JsonRender`/`Reference`/`Unparsed`) over the `IDFON-*/1` envelopes, ids and replacement, fail-open parsing, render-spec limits, where each piece lives (as-built) |


## Operations

| Doc | Covers |
| --- | --- |
| `troubleshooting.md` | known issues, diagnoses, fixes; agent profile identity vs display name, active speech-route introspection, and idempotent send/retry workflow |
| `observability.md` | unified telemetry: shared subscriber, structured fields, `trace` correlation, opt-in OTLP, the external-agent seam (as-built; open items in §10) |
| `diag.md` | `IDFON-DIAG/1` app diagnostics over iroh: protocol, app reporter, the `monitor` filing agent, query examples (issue #63) |
| `disk-hygiene.md` | the ANE/CoreAI compile leftovers on a Mac that loads the voice models (scratch workdirs, coreai-cache registrations, daemon caches): the mechanism, and the archived `pnpm ane` tools |

The edge and relay-auth docs (`idfon-edge.md`, `edge-deploy-checklist.md`,
`relay-auth.md`, `relay-test-plan.md`) are with the edge server, which is private.
