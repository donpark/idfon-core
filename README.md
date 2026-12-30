# idfon-core

The core of Idfon, a peer-to-peer
communication and data-transfer system built on [iroh](https://www.iroh.computer):
the wire protocol, identity and capability tickets, transport, media, the
daemon (`idfond`), the C ABI the iPhone, Android and macOS apps link
(`iroh-c-ffi`), and the Swift packages the Apple apps use (`swift/`).

> **Status:** version 1.0.0. The `idfon` CLI, built on this, is
> [on npm](https://www.npmjs.com/package/idfon); the iPhone and Android apps are
> coming soon ([idfon.com](https://idfon.com)). The Rust crates aren't on
> crates.io: build them from this repo. Their APIs can still change.

## The idfon repositories

This repo is published from a private repository, one commit at a time. Pull
requests can't be merged here: open an issue instead.

| Repo | What it holds |
| --- | --- |
| [idfon-core](https://github.com/donpark/idfon-core) | protocol, identity, transport, media, the daemon (`idfond`), the C ABI the apps link, and the Swift packages the Apple apps use |
| [idfon-sdk](https://github.com/donpark/idfon-sdk) | the `idfon` CLI, the MCP server, the Eve integration and agents, the voice-agent runner, and the end-to-end tests |

The iPhone, Android and macOS apps and the `idfon.net` edge server are private.

To build, clone the two side by side (for example in `~/dev`). idfon-sdk
builds idfon-core from `../idfon-core`; set `IDFON_CORE` to use another
checkout.

## Privacy

Idfon is peer-to-peer: content moves directly between the parties' devices,
and keys live on the devices. The always-on edge is a **wake channel, not a
content host**. The precise picture, because vague privacy claims are worse
than none:

| Who | What they see |
|---|---|
| The other party(ies) | Messages and media, end-to-end over iroh (QUIC). When two devices connect directly, each learns the other's IP address. |
| A relay (idfon's, or one you configure) | **Ciphertext** it can't read, when two devices can't connect directly. It sees the IP addresses and endpoint ids involved, and when and how much data passes. A device also stays connected to a relay while idfon runs, so others can find it. |
| Someone who isn't your contact | Only what they send you as a **contact request**: plain text, held until you accept (at most 20 messages of 8 KiB each, 64 pending senders; files, calls and other envelopes are refused). Nothing is accepted automatically, and declining can block them. They learn only that their message arrived. |
| The edge (`idfon.net` or self-hosted) | Push device tokens + topics per identity (needed to wake a phone; dropped 90 days after the phone last registered), a random id per device and when it last registered (from which it keeps **daily totals** of how many phones were active: numbers only), each device's ring thresholds and **per-contact ring choices** (which callers ring, notify or stay silent, and who may ring urgently — by caller id), each ring's score (in memory, ~5 min), and — briefly — the **call invite** so a push-woken phone can pull it (in memory, ~5 min, dropped on cancel). The invite carries the call's media ticket; anyone who could read the edge store in those minutes could join that call's media. A **message doorbell** request names the sender and recipient (as a ring does) and carries the sender's name sealed to the recipient; the edge stores nothing of it and cannot open it. A **short link** you share (`idfon.net/c/…`) is public: the edge serves your card behind it (name, public key, endpoint id and relay URL, never an IP address) to anyone who opens it, until you delete or replace it, or 90 days after the app last refreshed it; an invite link works once, for 7 days; a link to someone else's card also carries your signed introduction and lasts 30 days. No message content ever reaches the edge. Self-host the edge if that is a concern for you. |
| Apple (APNs) | **Identifiers only** — `call_uuid`, `caller_id`, `has_video`, plus fixed generic text ("Incoming call" / "Missed call") on notification pushes. A message doorbell carries **only** the fixed text "New message" and an opaque sealed blob — not even the sender's id — which the phone's notification extension opens to show the sender's name. No names, no content; display names resolve on-device. |
| Google (Firebase Cloud Messaging) | The same for Android phones: identifiers and sealed blobs only, never a name or text, and the app shows its own words. Google also gives each installed copy a random installation ID and sees when idfon wakes it. |
| A site you send a link to | With Link Previews on (the phone apps' default; the Privacy settings turn it off), the **sender's** device fetches the page's title and picture when the link is typed, as Messages does: the site sees the sender's IP address, as if they had opened the link. The receivers fetch nothing; the preview travels inside the message (`IDFON-LINK/1`). |
| A site whose Markdown page you open | The apps' Markdown reader (first used for idfon Help, served from `idfon.net/files/help/`) fetches the page and its pictures directly, as a browser does: the site sees your IP address and which page you read. No cookies and no `Referer` are sent, pictures load only from the page's own site, and the page cannot run code. |
| The iOS system call log | Real peer display names, by deliberate decision (donpark/idfon-legacy#48): the call log is the user's own device log. A “hide from call log” preference is the switch if that ever changes. |
| A diagnostics monitor (`IDFON-DIAG/1`) | Event markers only — wake outcomes, push registration results, timings, build stamps. Sent **only** to a monitor peer the user configures; no audio, no message content, no token values. |
| An MCP agent (see `docs/mcp-control.md`) | Reachable only over iroh, to parties the user approves: own devices (standing grants), approved parties (request-time approval block, short-lived scoped tickets), outsiders (one-shot tickets). Diagnostics are read-only first; every request and approval is audited; there is no public HTTP control endpoint. |

Two honest notes: capability **tickets are bearer credentials** — whoever
holds one can exercise its scoped rights until it expires, so treat them
like passwords. And while the iPhone app is suspended and the screen is
locked, nothing runs to be observed — the frozen window is visible only in
what the app reported before and after it.

## Layout

| Path | What |
| --- | --- |
| `crates/` | the Rust workspace; `crates/README.md` says what each crate is for |
| `swift/` | `tyger-swift` (on-device turn-taking), `liquid-swift` (the LiquidCodec speech codec) and `idfon-store` (the message log), used by the Apple apps |
| `scripts/` | daemon, relay-lab and telemetry helpers |
| `docs/` | design and as-built docs; start at [docs/README.md](docs/README.md) |

## Development

```sh
cargo check --workspace --all-targets
cargo test -p idfon-protocol -p idfon-core -p idfon-daemon
```

The end-to-end tests drive the daemon through the `idfon` CLI, so they live in
idfon-sdk (`scripts/test-cli.sh`, `scripts/test-e2e.sh`, …) and build this
repo from `../idfon-core`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
