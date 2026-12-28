#!/bin/bash
# Runs inside the lab VM (video-call.sh mixed): OLD and NEW video_pair builds
# call each other, each side dialing once, plus NEW with NEW, over loopback
# with our iroh-relay. Prints the frames each side got, and fails if any side
# got under 5 frames a second on average: a version one side can't speak
# shows as 0 frames on the side whose dial the other refused. The longest wait
# is between two pictures, once the video was running.
set -u
old=${1:?usage: video-call-mixed.sh OLD NEW [SECONDS]}
new=${2:?usage: video-call-mixed.sh OLD NEW [SECONDS]}
seconds=${3:-20}
min=$((seconds * 5))
w=$(mktemp -d /tmp/mixed.XXXXXX)
cd "$w"
printf 'relay_urls = ["http://127.0.0.1:3340"]\n' > relay.toml
/opt/pb/iroh-relay --dev --config-path relay.toml > relay.log 2>&1 &
relay=$!
trap 'kill $relay 2>/dev/null; rm -rf "$w"' EXIT
sleep 1
export IDFON_RELAY_URLS=http://127.0.0.1:3340
failed=0
for combo in "$old $new" "$new $old" "$new $new"; do
  set -- $combo
  d=$w/$1-$2
  mkdir -p "$d"
  "/opt/pb/video_pair_$1" --name a --dir "$d" --seconds "$seconds" --loopback > "$d/a.out" 2> "$d/a.log" &
  pa=$!
  "/opt/pb/video_pair_$2" --name b --dir "$d" --seconds "$seconds" --loopback > "$d/b.out" 2> "$d/b.log" &
  pb=$!
  timeout $((seconds + 70)) tail --pid=$pa -f /dev/null
  timeout $((seconds + 70)) tail --pid=$pb -f /dev/null
  kill $pa $pb 2>/dev/null
  for side in a b; do
    read -r frames gap < <(python3 -I -c 'import json,sys
try: got = json.load(open(sys.argv[1])); print(got.get("frames", 0), got.get("max_gap_ms", "?"))
except Exception: print(0, "?")' "$d/$side.out")
    build=$([ $side = a ] && echo "$1" || echo "$2")
    verdict=PASS
    if [ "$frames" -lt "$min" ]; then
      verdict=FAIL
      failed=1
    fi
    echo "$verdict a=$1 (dials) b=$2: side $side ($build) got $frames frames (min $min), longest wait $gap ms"
  done
done
exit $failed
