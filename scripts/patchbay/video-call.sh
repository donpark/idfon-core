#!/bin/bash
# The headless 1:1 video call (crates/iroh-c-ffi/examples/video_pair.rs)
# across patchbay link conditions, with our own iroh-relay inside the lab.
#
#   scripts/patchbay/video-call.sh setup                  # create the VM, install tools
#   scripts/patchbay/video-call.sh build                  # video_pair (openh264), iroh-relay, runner
#   scripts/patchbay/video-call.sh run OUT [runner flags] # one call, e.g. --cond weak-4g --relay-only
#   scripts/patchbay/video-call.sh matrix OUT [RUNS]      # every cell RUNS times (default 2)
#   scripts/patchbay/video-call.sh report OUT...          # summarize runs (video-call-report.py)
#   scripts/patchbay/video-call.sh mixed OLD NEW [SECS]   # release gate: builds OLD and NEW (from
#                                                         # build-arm) call each other, each side
#                                                         # dialing; fails if a side gets no video
#   scripts/patchbay/video-call.sh build-arm NAME [REV]   # video_pair at REV (default: this tree)
#                                                         # as /opt/pb/video_pair_NAME
#   scripts/patchbay/video-call.sh check OUT [--arm NAME=/opt/pb/video_pair_NAME ...]
#                                  [--seeds N] [--cells a,b]  # heuristics checks (video-call-check.py)
#   scripts/patchbay/video-call.sh cell-setup             # CellReplay + its 5G traces in the VM
#                                                         # (for --cell and `check --cells cell`)
#   scripts/patchbay/video-call.sh down                   # stop the VM
#
# Runner flags (video-call/src/main.rs): --cond cap250-rtt60 | cap500-rtt40 | cap1200-rtt60 | lan-rtt16 |
# weak-4g | slow-3g | congested-cellular | wifi | lte; any of these
# with -fades (e.g. wifi-fades: fades in place of netem loss; --fade-seed N
# gives two builds the same fades) or -wander (e.g. lte-wander: an uplink
# delay that stands at 16-26 ms with short dips whatever is sent, as a
# phone's cellular uplink read; --wander-seed N gives two builds the same
# wander); --ping (each side pings the other every
# 20 ms through the lab, into ping-<side>.out); --no-camera (both cameras
# off: an audio-only call); --camera-off FROM:TO (a's camera off from FROM to
# TO seconds in, as a phone's while its user is in another app; 0:TO starts
# it off); --still EVERY:LASTS (a's picture still LASTS of every EVERY
# seconds: its encoder sends little); --gaps EVERY:MS (a's frames stop MS ms
# every EVERY seconds, as a camera flip rebuilds the capture session);
# --outage EVERY:MS (both sides lose every packet for MS ms, EVERY seconds
# after the last time, as in a dead spot; needs --loss-pct 0; not with -fades,
# -wander, --switch-at or --cell);
# --grant MIN:MAX (a's uplink waits MIN-MAX ms for a send slot
# whenever it was idle, as a phone asks its cell for airtime: 18:24 LTE,
# 5:11 5G; adds to --cond); --downlink MBIT:BUFFER_MS (one queue for all b
# receives, as a home router's); --download FROM:TO (b downloads over TCP as
# fast as it goes from FROM to TO seconds in: with --downlink, what another
# transfer on the phone does to the call); --start RUNG:BPS (both sides start from a kept
# earlier call, e.g. low:125000); --cell CARRIER/SCENARIO [--cell-start MS] (side a
# on a recorded 5G phone link, e.g. tmobile/driving, from MS into the trace;
# needs cell-setup; use --cond wifi --jitter-ms 0 --loss-pct 0, so the trace
# is the only impairment);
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
  build-arm)
    # One arm of an A/B: video_pair built from REV (a git worktree under
    # target/, with its own target dir: a shared one once took a branch's
    # older sources as built) or from this tree as it is. The worktree holds
    # the whole repository, so the build runs in this directory's place in
    # it (the prefix is empty where this directory is the repository root).
    name=${1:?usage: video-call.sh build-arm NAME [REV]}
    rev=${2:-}
    src=$root
    if [ -n "$rev" ]; then
      tree=$root/target/pb-arm-$name
      prefix=$(git -C "$root" rev-parse --show-prefix)
      git -C "$root" worktree remove --force "$tree" 2>/dev/null || true
      git -C "$root" worktree add --detach "$tree" "$rev"
      src=$tree/${prefix%/}
      [ -f "$src/Cargo.toml" ] || {
        git -C "$root" worktree remove --force "$tree"
        echo "build-arm: $rev has no Cargo.toml at ${prefix:-its root}" >&2
        exit 1
      }
    fi
    vm ". ~/.cargo/env; set -e; cd '$src'
      CARGO_TARGET_DIR=\$HOME/tgt-arm-$name cargo build --release -p iroh-c-ffi --example video_pair \
        --no-default-features --features openh264
      sudo install -m 755 \$HOME/tgt-arm-$name/release/examples/video_pair /opt/pb/video_pair_$name"
    if [ -n "$rev" ]; then
      git -C "$root" worktree remove --force "$tree"
    fi
    ;;
  check)
    out=${1:-$root/target/patchbay-video/check-$(date +%Y%m%d-%H%M%S)}
    shift || true
    mkdir -p "$out"
    python3 -I "$root/scripts/patchbay/video-call-check.py" run "$(cd "$out" && pwd)" "$@"
    ;;
  mixed)
    # The mixed-version release gate (idfon-home docs/stepwise-upgrades.md
    # rule 6): build the previous release's rev as OLD and this tree as NEW
    # with build-arm first, e.g. `build-arm prev <rev>` and `build-arm next`.
    old=${1:?usage: video-call.sh mixed OLD NEW [SECONDS]}
    new=${2:?usage: video-call.sh mixed OLD NEW [SECONDS]}
    vm "bash '$root/scripts/patchbay/video-call-mixed.sh' '$old' '$new' '${3:-20}'"
    ;;
  cell-setup)
    # CellReplay (NSDI '25; GPL-3.0, so built in the VM and never vendored
    # here) at a pinned commit, and its recorded T-Mobile and Verizon 5G
    # traces in /opt/cellreplay. Two fixes on top: iptables now exits 111
    # when real uid != effective uid, as in the setuid mm-cellular, so its
    # run() child takes real uid 0 first; and a start offset between two
    # trace lines made the first base delay's unsigned subtraction wrap (the
    # shell then held every packet for ~2^31 ms), so that gap is signed and
    # floored at 0. Newer GCC also needs <cstdint> spelled out.
    vm "set -e
      sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q protobuf-compiler libprotobuf-dev \
        autotools-dev dh-autoreconf iptables pkg-config dnsmasq-base debhelper libxcb-present-dev \
        libcairo2-dev libpango1.0-dev libtar-dev unzip >/dev/null
      mkdir -p ~/cellreplay-src && cd ~/cellreplay-src
      [ -d cellreplay ] || git clone -q https://github.com/williamsentosa95/cellreplay.git
      cd cellreplay && git fetch -q origin && git checkout -q -f 2ca662c
      sed -i 's/return ezexec( command );/if ( geteuid() == 0 ) { SystemCall( \"setuid\", setuid( 0 ) ); } return ezexec( command );/' src/util/system_runner.cc
      grep -q 'setuid( 0 )' src/util/system_runner.cc
      sed -i 's/float ratio = (relative_timestamp_ms - delay_pdo_trace\[current_delay_pdo_idx_\].time)/float ratio = std::max<int64_t>(0, relative_timestamp_ms - int64_t(delay_pdo_trace[current_delay_pdo_idx_].time))/' src/frontend/cellular_queue.cc
      grep -q 'std::max<int64_t>(0, relative_timestamp_ms' src/frontend/cellular_queue.cc
      ./autogen.sh >/dev/null 2>&1
      ./configure CXXFLAGS='-O2 -include cstdint' >/dev/null
      make -j\$(nproc) >/dev/null
      sudo make install >/dev/null
      sudo mkdir -p /opt/cellreplay && sudo unzip -q -o traces/cellular-traces.zip -d /opt/cellreplay/
      ls /opt/cellreplay/*"
    ;;
  down)
    colima stop "$profile"
    ;;
  *)
    sed -n '2,25p' "$0"
    exit 2
    ;;
esac
