#!/bin/bash
# The headless 1:1 video call (crates/iroh-c-ffi/examples/video_pair.rs)
# across patchbay link conditions, with our own iroh-relay inside the lab.
#
#   scripts/patchbay/video-call.sh setup                  # create the VM, install tools
#   scripts/patchbay/video-call.sh build                  # video_pair (openh264), iroh-relay, runner
#   scripts/patchbay/video-call.sh run OUT [runner flags] # one call, e.g. --cond weak-4g --relay-only
#   scripts/patchbay/video-call.sh matrix OUT [RUNS]      # every cell RUNS times (default 2)
#   scripts/patchbay/video-call.sh report OUT...          # summarize runs (video-call-report.py)
#   scripts/patchbay/video-call.sh down                   # stop the VM
#
# Runner flags (video-call/src/main.rs): --cond cap500-rtt40 | cap1200-rtt60 | lan-rtt16 |
# weak-4g | slow-3g | congested-cellular | wifi; any of these
# with -fades (e.g. wifi-fades: fades in place of netem loss; --fade-seed N
# gives two builds the same fades); --ping (each side pings the other every
# 20 ms through the lab, into ping-<side>.out); --no-camera (both cameras
# off: an audio-only call);
# --relay-only; --switch-at SECS
# (Wi-Fi to LTE handover on side a); --seconds N (default 50); --buffer-ms MS
# (tbf queue depth; default one round trip); --jitter-ms MS (override; netem's
# per-packet jitter reorders packets); --loss-pct PCT (override the
# condition's netem loss); --nat (home NAT on both sides);
# --content FILE (raw 720x1280 BGRA footage inside this repo, see
# scripts/video-pair.sh); --audio liquid (the LiquidCodec stand-in);
# --relay-cap BYTES_PER_SEC[:BURST] (the relay's per-client limit; ours runs
# 131072:2097152); --tls (the relay serves HTTPS and QUIC address discovery
# with a lab CA; --nat implies it, as NATed sides learn their public address
# only that way); --extra-addrs N (N unroutable addresses per side, as a phone
# offers 12-13 to hole-punch; use 10 to measure call start on thin cells);
# --dual-stack (IPv4 and IPv6 on every router, so each side has two reachable
# addresses, as phones on one home network do); --same-lan (both sides on one
# router); --v6-addrs N (N more routable IPv6 addresses per side, as a phone's
# temporary addresses; needs --dual-stack). relay-bytes.out holds what crossed
# the relay (rx, tx): a direct call's media should not.
#
# Why a colima VM: patchbay needs Linux network namespaces, and the kernel of
# Apple's `container` backend (the one `patchbay vm` picks on macOS) has no
# netem, tbf or htb, so link conditions fail there. Colima's Ubuntu kernel has
# them. The VM is a dedicated profile ($PB_PROFILE, default idfon-pb); it
# mounts this repo read-write, so OUT must be inside it (default under
# target/patchbay-video/). The mount is the checkout that last ran `setup`:
# re-run `setup` from another checkout to move it.
#
# Linux encodes with OpenH264 (software): rate control and keyframe sizes
# differ from VideoToolbox on a phone.
set -euo pipefail

profile=${PB_PROFILE:-idfon-pb}
root=$(cd "$(dirname "$0")/../.." && pwd)
vm() { colima ssh -p "$profile" -- bash -lc "$1"; }

cmd=${1:-}
shift || true
case "$cmd" in
  setup)
    colima start "$profile" --cpus "${PB_CPUS:-12}" --memory "${PB_MEMORY_GB:-16}" --disk 60 \
      --vm-type vz --mount-type virtiofs --mount "$root:w"
    vm 'export DEBIAN_FRONTEND=noninteractive
      sudo -E apt-get update -qq
      sudo -E apt-get install -y -qq iproute2 nftables iptables iputils-ping kmod procps \
        build-essential pkg-config cmake nasm clang libclang-dev libasound2-dev libssl-dev git curl python3
      [ -x ~/.cargo/bin/cargo ] || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
      for m in sch_netem sch_tbf; do sudo modprobe $m; done'
    ;;
  build)
    vm ". ~/.cargo/env; set -e; cd '$root'
      CARGO_TARGET_DIR=\$HOME/tgt cargo build --release -p iroh-c-ffi --example video_pair \
        --no-default-features --features openh264
      (cd scripts/patchbay/video-call && CARGO_TARGET_DIR=\$HOME/tgt-pb cargo build --release)
      [ -x \$HOME/pb/bin/iroh-relay ] || CARGO_TARGET_DIR=\$HOME/tgt-relay \
        cargo install --locked iroh-relay@1.7.0 --features server --root \$HOME/pb
      # Outside the guest user's home: the runner's user namespace maps only
      # root, so it cannot enter that home.
      sudo install -m 755 -D -t /opt/pb \$HOME/tgt/release/examples/video_pair \
        \$HOME/tgt-pb/release/pb-video-call \$HOME/pb/bin/iroh-relay"
    ;;
  run)
    out=${1:?usage: video-call.sh run OUT [runner flags]}
    shift
    mkdir -p "$out"
    out=$(cd "$out" && pwd)
    vm "sudo rm -rf '$out' && sudo /opt/pb/pb-video-call --pair /opt/pb/video_pair --relay /opt/pb/iroh-relay --out '$out' $*"
    python3 -I "$root/scripts/patchbay/video-call-report.py" "$out"
    ;;
  matrix)
    out=${1:-$root/target/patchbay-video/$(date +%Y%m%d-%H%M%S)}
    runs=${2:-2}
    mkdir -p "$out"
    for n in $(seq "$runs"); do
      for cond in cap500-rtt40 cap1200-rtt60 weak-4g slow-3g congested-cellular; do
        "$0" run "$out/$cond-direct-$n" --cond "$cond" > /dev/null
        "$0" run "$out/$cond-relay-$n" --cond "$cond" --relay-only > /dev/null
      done
      # Deep (cellular-style) buffers on the two capped links.
      for cond in cap500-rtt40 cap1200-rtt60; do
        "$0" run "$out/$cond-buf400-direct-$n" --cond "$cond" --buffer-ms 400 > /dev/null
      done
      # Controls without netem jitter (its per-packet jitter reorders packets).
      for cond in weak-4g slow-3g congested-cellular; do
        "$0" run "$out/$cond-nojitter-direct-$n" --cond "$cond" --jitter-ms 0 > /dev/null
      done
      "$0" run "$out/wifi-lte-direct-$n" --cond wifi --switch-at 20 > /dev/null
      echo "round $n done: $out"
    done
    python3 -I "$root/scripts/patchbay/video-call-report.py" "$out" --json "$out/summary.json"
    ;;
  report)
    python3 -I "$root/scripts/patchbay/video-call-report.py" "$@"
    ;;
  down)
    colima stop "$profile"
    ;;
  *)
    sed -n '2,25p' "$0"
    exit 2
    ;;
esac
