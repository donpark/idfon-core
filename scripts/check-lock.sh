#!/bin/sh
# WARNING: Regression Zone. Crates that export unmangled assembly symbols must
# resolve to one version in a lockfile: with two, both copies link and the link
# fails with duplicate symbols, on x86_64 only (the AVX2 paths), so no Apple
# silicon build sees it. 2026-12-11: kodecs-h265 0.2.6+ wants kodecs-h264 0.4
# while moq-video and kodecs-vaapi want 0.3, and the demo agent's Linux build
# failed (kodecs_h264_h16_avx2). kodecs-h265 was held at 0.2.5 until moq moved to
# kodecs-h264 0.4, which moq main did (2026-12-15). After a dependency bump, also
# run an x86_64 Linux build (the demo's `cargo zigbuild` in idfon-edge
# scripts/demo.sh).
#
#   scripts/check-lock.sh [Cargo.lock]
set -eu
lock=${1:-Cargo.lock}
dups=$(sed -n 's/^name = "\(kodecs-[a-z0-9-]*\)"$/\1/p' "$lock" | sort | uniq -d)
if [ -n "$dups" ]; then
  echo "check-lock: more than one version of: $dups ($lock)" >&2
  echo "  two copies of their assembly fail x86_64 links; see this script's header" >&2
  exit 1
fi
