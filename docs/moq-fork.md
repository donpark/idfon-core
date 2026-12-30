# The media forks (`donpark/moq`, `donpark/iroh-live`)

Status: **current** (2026-12-29). The media stack comes from two forks pinned by
rev in the root `Cargo.toml`. This doc says why we fork, what each fork carries,
and how to move a pin.

## Pins

The root `Cargo.toml` is the only list of pins: the `[patch]` tables hold the
fork revs, and the comment above them names each fork's branch, the upstream
commit it sits on, and why each change is there. This doc doesn't repeat the
revs, because its copy went stale.

Branches are named for the upstream commit they sit on: `idfon-<moq rev>` in
the moq fork, `idfon-<iroh-live rev>-moq-<moq rev>` in the iroh-live fork.

Crate manifests name the **upstream** git URLs and revs (`moq-dev/moq`,
`n0-computer/iroh-live`); the root `[patch."https://github.com/moq-dev/moq"]`
and `[patch."https://github.com/n0-computer/iroh-live"]` tables redirect every
crate of each family to the fork. Upstream `main` is the only line we track.
iroh and noq are forked too (`[patch.crates-io]`); the same comment covers them.

## What the moq fork carries

1. **libopus 1.6.1 via `opusic-sys`** instead of upstream's `kodecs-opus`, whose
   encoder has no in-band FEC or DRED.
2. **Opt-in loss recovery.** A decoder backend reports its `Recovery`
   (look-ahead, longest burst, default on/off) and rebuilds a lost packet from
   the one after the hole: in-band FEC (LBRR) for the frame right before it,
   DRED for the rest of the burst, then concealment. A consumer that recovers
   (`Options::recover` or the codec default) holds the look-ahead as playout
   delay and keeps a recovered hole on a continuous timeline; only an unfilled
   hole resets.
3. **A working in-band FEC knob** on the encoder (sets the expected loss rate
   too; without it libopus writes no LBRR). Policy: FEC is mono-only, see
   `media-adaptation.md` §B2.4/§D7.
4. **LiquidCodec**: `AudioCodec::Liquid` with an application-registered
   implementation (`moq_audio::external`), 80 ms packets that carry copies of
   earlier frames, and voice encodes that withhold silence. The catalog entry
   says only `liquid`; which model encoded it rides in our track name instead
   (`{index}.liquid.{model}`, iroh-c-ffi `media_liquid_set_model`), and a
   subscriber plays LiquidCodec only from the model it loaded.
5. **Android MediaCodec fixes**: no decoder key in the encoder's format, 12
   pictures queued, each handed over before the next one goes in.
6. **`with_renamed_successors`**: a video whose codec string changes goes on
   under a new catalog name, which builds up to 0.20 need. **Regression Zone.**
7. **Software HE-AAC, AC-3 and AAC encoding off** (the `oxideav` feature).

## What the iroh-live fork carries

Publisher-ordered audio renditions, encoded only while someone reads them, and
the player's rendition choice (switch codecs mid-call); live audio and video
bitrate retune (`iroh-c-ffi/src/abr.rs`); `StreamPaths` (media kept off the
relay when the policy says so); loss counted on the media's own path;
`video.rotation` set by the publisher; a player that follows a track that moves;
and accepting moq-lite-06, so a build before 0.20 can still call.

## Upstreaming

We file upstream issues rather than PRs. Most of this is specific to idfon and
stays in the forks.

## Moving a pin

1. Pick the moq rev: the one the target iroh-live `main` builds on, or later.
2. In the moq clone, rebase our commits onto it on a new `idfon-<rev>` branch,
   run `cargo test -p moq-audio` (it includes the recovery tests), and push.
3. In the iroh-live clone, do the same on a new branch, with its moq moved to
   that rev. Keep the old branches: every rev ever pinned must stay reachable.
4. In idfon-core, update the upstream revs in the crate manifests (grep for
   `moq-dev/moq` and `n0-computer/iroh-live`), the fork revs in the root
   `[patch]` tables, and the comment above them. idfon-sdk pins the same revs.
5. `cargo check --workspace --all-targets`, then the media tests
   (`idfon-media`, `iroh-c-ffi`), then rebuild the apps' vendored libs. The
   `iroh-c-ffi` run must include `only_call_members_can_subscribe_to_the_call`:
   a pin move that changes `Audience`, `LiveLayout`'s policy or path
   resolution can silently reopen the call to every peer (see Rules).

## Rules

- **One source per family.** Every moq crate in the graph must resolve to the
  same fork rev, and every iroh-live crate likewise; a crate left on upstream or
  crates.io splits `moq_net`/`moq_mux` types into incompatible instances. When a
  new crate appears in either family, add it to the `[patch]` table.
- **Move moq and iroh-live together.** The moq rev must be the one the iroh-live
  rev builds against.
- Keep the git pins (reproducible builds); do not track branch heads.
- **Calls publish to their members only.** `LiveLayout::default().config()`
  admits every peer and lets it subscribe to any path, and
  `LiveLayout::publish` uses `Audience::Granted`, so a call published that way
  can be read by anyone who reaches the endpoint (security review 2026-11-26,
  C2). The app call path (`iroh-c-ffi` `media.rs`) publishes with
  `Audience::Peers` over the members it listens to; `idfon-media` uses
  `Audience::peers([peer])`. Keep both, and check `Audience` semantics when the
  iroh-live pin moves.
