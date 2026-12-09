#!/bin/sh
# Format every Rust file in the repo with rustfmt.toml: `pnpm fmt`.
# `--check` reports instead of rewriting (pnpm lint and pnpm test run it).
set -eu
cd "$(dirname "$0")/.."
cargo fmt "$@"
# Not workspace members: the Linux-only patchbay crate and the standalone probe.
cargo fmt --manifest-path scripts/patchbay/video-call/Cargo.toml "$@"
rustfmt --edition 2021 "$@" scripts/patchbay/punch.rs
