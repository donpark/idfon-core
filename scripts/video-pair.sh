#!/bin/bash
# Two-way 1:1 video over the app FFI (examples/video_pair.rs) on this machine,
# homed on a local `iroh-relay --dev`: no traffic reaches n0's public relays.
#
#   scripts/video-pair.sh [--seconds N] [--cap BYTES_PER_SEC] [--burst BYTES] [--content FILE] [--audio liquid] [--rotate DEG] [--out DIR]
#
# Without --cap the pair talks over loopback (direct). With --cap, both sides
# are relay-only and the relay limits what each side uploads; --burst sets the
# token bucket (default cap/4; a large burst hides the cap from the sender's
# delivery estimate, like a bursty Wi-Fi link). --content FILE sends real
# footage in place of the default gradient, whose keyframes are 4-8x smaller
# than a camera's (docs/media-adaptation.md item 16). FILE is raw 720x1280 BGRA
# at 30 fps; from a Xiph test clip
# (https://media.xiph.org/video/derf/y4m/Johnny_1280x720_60.y4m, 830 MB):
#   ffmpeg -i Johnny_1280x720_60.y4m -vf "transpose=1,fps=30,format=bgra" -f rawvideo johnny.bgra
# --audio liquid sends a stand-in for LiquidCodec (its packet size, 80 ms
# framing and playout floor; not its sound) in place of Opus.
# --rotate DEG: halfway through, a says its camera turned DEG clockwise (a
# phone held sideways); b's frames then arrive turned (`shapes` per side).
# Each side talks in spurts (2.5 s of tone, 1.5 s of silence), so the voice
# encode declares pauses as it does for a person. Prints audio first (voice
# comes first: how often and how long playout ran dry, i.e. dropouts heard;
# arrival gaps over 100 ms outside pauses; how deep audio is buffered before it
# plays), then frames per second in 5 s windows, goodput, the path, and each
# video rung change.
#
# Needs `iroh-relay` 1.6 or later on PATH (`cargo install iroh-relay`; relay
# protocol v3) and port 3340 free.
set -euo pipefail

seconds=30 cap=0 burst= out= content=gradient audio=opus rotate=
while [ $# -gt 0 ]; do
  case $1 in
    --seconds) seconds=$2; shift 2 ;;
    --cap) cap=$2; shift 2 ;;
    --burst) burst=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --content) content=$2; shift 2 ;;
    --audio) audio=$2; shift 2 ;;
    --rotate) rotate=$2; shift 2 ;;
    *) echo "unknown flag $1" >&2; exit 2 ;;
  esac
done
root=$(cd "$(dirname "$0")/.." && pwd)
out=${out:-$(mktemp -d)}
mkdir -p "$out"
rm -f "$out"/a.json "$out"/b.json

cargo build --release -q -p iroh-c-ffi --example video_pair --manifest-path "$root/Cargo.toml"
bin="${CARGO_TARGET_DIR:-$root/target}/release/examples/video_pair"

# relay_urls: relay protocol v3, which every idfon endpoint requires.
printf 'relay_urls = ["http://127.0.0.1:3340"]\n' > "$out/relay.toml"
if [ "$cap" != 0 ]; then
  printf '[limits.client.rx]\nbytes_per_second = %s\nmax_burst_bytes = %s\n' "$cap" "${burst:-$((cap / 4))}" >> "$out/relay.toml"
fi
iroh-relay --dev --config-path "$out/relay.toml" > "$out/relay.log" 2>&1 &
relay=$!
trap 'kill $relay 2>/dev/null || true' EXIT
sleep 1

export IDFON_RELAY_URLS=http://127.0.0.1:3340
path=--loopback
if [ "$cap" != 0 ]; then
  export IDFON_RELAY_ONLY=1
  path=
fi
for name in a b; do
  turn=()
  if [ "$name" = a ] && [ -n "$rotate" ]; then turn=(--rotate "$rotate"); fi
  "$bin" --name $name --dir "$out" --seconds "$seconds" --content "$content" --audio "$audio" ${turn[@]+"${turn[@]}"} $path > "$out/$name.out" 2> "$out/$name.log" &
done
wait %2 %3

python3 - "$out" <<'EOF'
import json, re, sys
out = sys.argv[1]
for name in "ab":
    result = json.load(open(f"{out}/{name}.out"))
    fps = [round(x, 1) for x in result["fps_5s"]]
    record = next((l for l in open(f"{out}/{name}.log") if "per-call record" in l), None)
    audio = json.JSONDecoder().raw_decode(record, record.index("{"))[0]["audio"] if record else {}
    print(f"{name}: audio starved={audio.get('starvations')}x/{audio.get('starved_ms')}ms "
          f"(longest {audio.get('longest_starved_ms')}ms) late_emits={audio.get('late_emits')} "
          f"gaps>100ms={audio.get('stalls_over_100ms')} longest={audio.get('max_gap_ms')}ms "
          f"pauses={audio.get('pauses')} "
          f"depth p50/p90/max={audio.get('playout_p50_ms')}/{audio.get('playout_p90_ms')}/{audio.get('playout_max_ms')}ms")
    print(f"   frames={result['frames']} rendition={result['rendition']} fps_5s={fps} shapes={result.get('shapes')}")
    print("   goodput_kbps_2s", result["goodput_kbps_2s"])
    print("   path_2s", "".join("R" if r else "d" for r in result["relay_2s"] or []), "(R relay, d direct)")
    for line in open(f"{out}/{name}.log"):
        m = re.search(r"T(\d\d:\d\d:\d\d\.\d).*video rung.*from=(\S+) to=(\S+) reason=(\"[^\"]*\"|\S+)", line)
        if m:
            print("   ", m.group(1), m.group(2), "->", m.group(3), m.group(4))
print(f"logs: {out}")
EOF
