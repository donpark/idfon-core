#!/bin/sh
set -eu

# Lint first: carried state annotated (docs/carried-state.md), formatted
# (rustfmt.toml), and clippy clean (warnings are errors).
python3 ./scripts/carried-state.py crates swift
sh ./scripts/fmt.sh --check
sh ./scripts/check-lock.sh
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p idfon-adapt --features sim --all-targets -- -D warnings
# The cloud speech providers, which only idfon-sdk turns on.
cargo clippy -p idfon-voice --features gateway --all-targets -- -D warnings

# The thin idfond binary links the C-FFI dylib (crates/idfond/build.rs),
# so it must exist before the workspace build.
cargo build --release -p iroh-c-ffi

# Every workspace crate, the C-FFI (iroh-c-ffi) included: its media tests run
# one at a time in real time, about four minutes.
cargo test --workspace "$@"

# The adaptation model simulator (feature-gated, so the workspace run skips it).
cargo test -p idfon-adapt --features sim "$@"

# The cloud speech providers (feature-gated; no network).
cargo test -p idfon-voice --features gateway "$@"
