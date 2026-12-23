#!/bin/sh
set -eu

# Lint first: formatted (rustfmt.toml), and clippy clean (warnings are errors).
sh ./scripts/fmt.sh --check
sh ./scripts/check-lock.sh
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p idfon-adapt --features sim --all-targets -- -D warnings
# The cloud speech providers, which only idfon-sdk turns on.
cargo clippy -p idfon-voice --features gateway --all-targets -- -D warnings

# The thin idfond binary links the C-FFI dylib (crates/idfond/build.rs),
# so it must exist before the workspace build.
cargo build --release -p iroh-c-ffi

# Workspace crates (protocol, daemon, CLI, media, client).
cargo test --workspace "$@"

# The C-FFI cdylib's own lib tests: IPC client FFI.
cargo test -p iroh-c-ffi --lib "$@"

# The adaptation model simulator (feature-gated, so the workspace run skips it).
cargo test -p idfon-adapt --features sim "$@"

# The cloud speech providers (feature-gated; no network).
cargo test -p idfon-voice --features gateway "$@"
