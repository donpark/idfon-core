# Build map: what to rebuild after a change

idfon-core is one Cargo workspace: all of `crates/*`, including the C-FFI crate
`crates/iroh-c-ffi`. The CLI and the Eve agents (idfon-sdk), the edge
(idfon-edge) and the apps (idfon-ios, idfon-android, idfon-mac) build it from
`../idfon-core`, each through its own entrypoint, and cargo/SwiftPM/Xcode cache
per target dir. So a change only needs the subprojects that actually link it.
**When you change something shared, say which subprojects must be rebuilt.**

The edge and the apps are private. In the private repo all of these are
directories side by side, and `pnpm sdk|ios|android|mac <script>` at its root
runs a directory's script. In a public checkout you have idfon-core and
idfon-sdk.

## The Rust target dir

`target/` holds the whole workspace (`crates/*`, incl. `iroh-c-ffi`), built by
`cargo build`/`cargo test` in idfon-core. idfon-sdk and idfon-edge build into
it too (their `.cargo/config.toml`).

`crates/iroh-c-ffi` produces `libiroh_c_ffi.{dylib,so}` (macOS/Linux/Android)
or `.a` (iOS).

**Hard ordering:** the c-ffi artifact for a target must exist *before*
`idfond` for that target — `crates/idfond/build.rs` links it. Every consumer
script already does this internally, so you rarely call cargo directly.

**No per-script RUSTFLAGS.** The dylib's install name/soname and idfond's
`$ORIGIN` rpath come from `build.rs` (`crates/iroh-c-ffi`, `crates/idfond`),
and `-A unexpected_cfgs` lives in the root `.cargo/config.toml`. A RUSTFLAGS
value set in a script overrides that config and is a different cargo
fingerprint — a full ~550-crate recompile. One exception: idfon-ios's
`build-deps.sh` sets it (byte-identically on all its cargo lines) for the iOS
link args.

## Android

`cargo build --release -p iroh-c-ffi --no-default-features --target
aarch64-linux-android` makes `libiroh_c_ffi.so` (NDK 28 or newer: 16 KB pages
by default). Cargo and the C dependencies (aws-lc, Opus) need the NDK's tools
in the environment: `ANDROID_NDK_HOME`, and for the target
`CC_aarch64_linux_android`, `CXX_aarch64_linux_android`,
`AR_aarch64_linux_android` and `CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER`
(the `aarch64-linux-android<api>-clang` wrappers in
`toolchains/llvm/prebuilt/<host>/bin`). An app starts it with
`idfon_android_init` (`crates/iroh-c-ffi/README.md`).

## Change → rebuild

"The c-FFI libs" are `libiroh_c_ffi` for each consumer: `pnpm iroh build` here
(the host dylib), then `idfond`, and each app's `build-deps.sh`.

| You changed | Rebuild |
| --- | --- |
| `crates/*` library logic | `cargo test -p <crate>`; add the consumer build below only if you need its artifact |
| `crates/idfon-protocol` (wire/persisted types) | `cargo test -p idfon-protocol`; a change to a persisted shape or envelope also needs the c-FFI libs: the state decoder runs inside `libiroh_c_ffi` |
| `crates/idfon-config` | the workspace (core, client, daemon, `idfond`), the CLI and the c-FFI libs, so the apps too |
| `crates/idfon-core` | the workspace. A change to `transport`/`relay` (relay selection, `docs/relay-config.md`) also needs the c-FFI libs, or the apps won't pick it up |
| `crates/idfon-daemon` (feature functions) | `cargo test -p idfon-daemon`, then the c-FFI libs: every app links the feature core through `libiroh_c_ffi`, whether it reaches it over the RPC socket or in-process (`idfon_request`) |
| `crates/idfon-director` (voice-agent harness) | `cargo test -p idfon-director`, then the iOS and mac apps' `build-deps.sh`, which build it with `--features afm` (Apple Foundation Models via `fm-rs`, Apple only; the crate builds without it everywhere) and stage `libidfon_director`. It wraps `yoagent`; the portable contract is idfon-sdk `docs/voice-agent-loop-contract.md` |
| `crates/iroh-c-ffi/src/*` | the c-FFI libs, then every consumer that links them: CLI, mac, iOS, Android. An export change also needs the apps' own C headers changed: nothing generates them |
| `crates/idfond` (daemon) | `pnpm cli build` in idfon-sdk and the mac app (both bundle `idfond`) |
| `swift/*` | the iOS and mac apps, which resolve their packages independently: one succeeding proves nothing about the other |
| idfon-sdk `crates/idfon-cli` | `pnpm cli build` |
| idfon-sdk `integrations/eve-idfon` or `agents/*` | `pnpm eve build` or `pnpm agent build <name>` |
| `crates/idfon-voice`, idfon-sdk `crates/idfon-voice-agent` | `pnpm voice build` (dylib + the `eve-idfon-voice` holder + the `agents/voice` bundle) |
| idfon-sdk `crates/idfon-radio` (station programming) | `cargo test -p idfon-radio`; the holder links it, so `pnpm voice build` ships it |
| docs only | nothing |

Note: `idfond` is a workspace member whose `build.rs` links the release c-FFI
dylib (even for debug builds), so `cargo build --release` /
`cargo test --workspace` implicitly need
`cargo build --release -p iroh-c-ffi` first. Build it first if a bare workspace
command fails with `iroh-c-ffi dylib ... missing`.

## Build-time options

- `IDFON_TTS_PHONON=0` builds the iOS and mac apps without the Phonon 31m TTS
  engine, which is compiled in **by default** (the Xcode project sets
  `PHONON_TTS`). Such a build speaks through Apple's synthesiser only. Details:
  idfon-sdk `docs/voice-side-channel.md` ("TTS (build-time option)").

## Consumer entrypoints

In idfon-core:

| Command | Entry | Produces |
| --- | --- | --- |
| `pnpm build` | `scripts/iroh.sh`, `scripts/idfond.sh` | the host dylib, then `idfond` |
| `pnpm test` | `scripts/test-rust.sh` | the workspace's tests |
| `pnpm clean` | `scripts/cargo-gc.py` | deletes the cargo units no current build uses; `pnpm clean:all` is `cargo clean` |

In idfon-sdk:

| Command | Entry | Produces |
| --- | --- | --- |
| `pnpm build` | `scripts/build.sh` | everything host-side for the daemon and agents: voice stack → `scripts/build-cli.sh` (daemon + CLI + `cli/<platform>/bin/`) → `pnpm eve build` |
| `pnpm clean` | `scripts/build.sh clean` | removes what that made |
| `pnpm voice build` / `pnpm voice clean` | `scripts/voice.sh` | the voice stack alone: iroh dylib + `eve-idfon-voice` (signed) + `agents/voice` bundle |
| `pnpm cli build [TARGET]` | `scripts/build-cli.sh` | dylib + `idfond` + `idfon` → `cli/<platform>/bin/` |
| `pnpm eve build` | `scripts/eve.sh` | eve extension + every installed agent |
| `pnpm agent build <name>` | `scripts/agent.sh` | one agent |

Each app has `build-deps.sh` (the Rust libs, staged where the app links them)
and its own build script; its AGENTS.md says how to test and ship it.

Typical call sites pass `[TARGET]` for cross builds (e.g.
`scripts/build-cli.sh aarch64-apple-darwin`); cross targets need the toolchains
noted in the script headers.

## Build before `pnpm agent restart all`

`pnpm agent restart` stops an agent immediately (the serve script's `EXIT`
trap kills holder + bridge + eve), and the new serve script only starts serving
after its own rebuild of any Rust binary older than `crates/` — minutes when
you just changed code, and `pnpm agent restart all` returns long before
anything answers. Run `pnpm build` first so the guard is a no-op and each agent
is down for ~1–2 s. (`pnpm eve build` is not enough: it builds only the Eve
bundles, never `idfond`/`eve-idfon-voice`.)
