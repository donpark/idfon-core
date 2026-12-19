"""Encode each (clip, size, fps, bitrate) with the hardware encoder the apps
use (H.264, or HEVC with --codec hevc), upscale to the 720x1280 reference, and score with VMAF (TV and phone
models). Writes one JSON line per run to results.jsonl; skips runs already there.

Run from a work directory holding ref/<clip>.y4m (720x1280, 10 s):

    python3 sweep.py desk-a,phone,desk-b [--codec hevc]
    python3 best.py [tv|phone] [h264|hevc]

--display WxH scores at another display size: both the encode and the
reference are scaled to it, as a picture shown that big (a group call's
tile, about 592x1052 on a portrait phone). Its results go to
results-WxH.jsonl (best.py --results). --sizes, --kbps and --divs narrow
the grid (e.g. --sizes 360x640,480x854 --kbps 100,150,200 --divs 1).

The 2026-12-02 references came from freely licensed Mixkit clips (videos
4834 and 4833 at 2160p, 39812 at 1080p; assets.mixkit.co/videos/<id>/<id>-<q>.mp4):

    ffmpeg -ss 2 -t 10 -i 4834-2160.mp4 -vf "crop=1215:2160:1312:0,scale=720:1280:flags=lanczos,fps=30" -pix_fmt yuv420p ref/desk-a.y4m
    ffmpeg -ss 2 -t 10 -i 4833-2160.mp4 -vf "crop=1215:2160:1312:0,scale=720:1280:flags=lanczos,fps=30" -pix_fmt yuv420p ref/desk-b.y4m
    ffmpeg -ss 1 -t 10 -i 39812-1080.mp4 -vf "scale=720:1280:flags=lanczos,fps=24" -pix_fmt yuv420p ref/phone.y4m

Needs macOS (VideoToolbox) and an ffmpeg with libvmaf. The encoder flags
match the app's VideoToolbox backend: real-time, no B-frames, 2 s keyframe
interval, the cap as a 1 s rate limit; H.264 High profile with QP floor 25,
HEVC Main profile with QP floor 23."""
import argparse, itertools, json, os, subprocess, tempfile
from concurrent.futures import ThreadPoolExecutor

ROOT = os.getcwd()
CLIPS = {"desk-a": 30, "phone": 24, "desk-b": 30}
SIZES = [(240, 426), (360, 640), (480, 854), (540, 960), (720, 1280)]
DIVS = [1, 2, 3]  # full, half, third of the source frame rate
KBPS = [150, 250, 400, 600, 900, 1300, 2000]
# Per codec: ffmpeg profile and the QP floor moq-video's VideoToolbox backend sets.
CODECS = {"h264": ("high", 25), "hevc": ("main", 23)}

def run(job):
    clip, (w, h), div, kbps, codec, (dw, dh) = job
    profile, qmin = CODECS[codec]
    ref_fps = CLIPS[clip]
    fps = ref_fps / div
    ref = f"{ROOT}/ref/{clip}.y4m"
    with tempfile.TemporaryDirectory(dir=f"{ROOT}/tmp") as tmp:
        out = f"{tmp}/enc.mp4"
        bps = kbps * 1000
        enc = ["ffmpeg", "-v", "error", "-y", "-i", ref,
               "-vf", f"fps={fps},scale={w}:{h}:flags=bilinear",
               "-c:v", f"{codec}_videotoolbox", "-allow_sw", "0", "-realtime", "1",
               "-profile:v", profile, "-bf", "0", "-g", str(round(fps * 2)),
               "-b:v", str(bps), "-maxrate", str(bps), "-bufsize", str(bps), "-qmin", str(qmin),
               "-an", out]
        subprocess.run(enc, check=True)
        size = os.path.getsize(out)
        actual_kbps = size * 8 / 10 / 1000
        log = f"{tmp}/vmaf.json"
        lavfi = (f"[0:v]scale={dw}:{dh}:flags=bicubic,fps={ref_fps},setpts=PTS-STARTPTS[d];"
                 f"[1:v]scale={dw}:{dh}:flags=lanczos,setpts=PTS-STARTPTS[r];"
                 f"[d][r]libvmaf=n_threads=4:log_fmt=json:log_path={log}:"
                 "model=version=vmaf_v0.6.1\\\\:name=tv|version=vmaf_v0.6.1\\\\:name=phone\\\\:enable_transform=true")
        subprocess.run(["ffmpeg", "-v", "error", "-i", out, "-i", ref, "-lavfi", lavfi, "-f", "null", "-"], check=True)
        pooled = json.load(open(log))["pooled_metrics"]
        frames = json.load(open(log))["frames"]
        tv = [f["metrics"]["tv"] for f in frames]
        tv_sorted = sorted(tv)
    return {"codec": codec, "display": f"{dw}x{dh}", "clip": clip, "w": w, "h": h, "fps": fps, "kbps": kbps, "actual_kbps": round(actual_kbps, 1),
            "tv": round(pooled["tv"]["mean"], 2), "phone": round(pooled["phone"]["mean"], 2),
            "tv_p5": round(tv_sorted[len(tv_sorted) // 20], 2)}

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("clips", nargs="?", default="desk-a,phone")
    parser.add_argument("--codec", choices=CODECS, default="h264")
    parser.add_argument("--display", default="720x1280")
    parser.add_argument("--sizes", help="WxH,WxH (default: all of SIZES)")
    parser.add_argument("--kbps", help="caps, comma-separated (default: all of KBPS)")
    parser.add_argument("--divs", help="frame-rate divisors, comma-separated (default: 1,2,3)")
    args = parser.parse_args()
    clips = args.clips.split(",")
    pair = lambda text: tuple(int(n) for n in text.split("x"))
    display = pair(args.display)
    sizes = [pair(s) for s in args.sizes.split(",")] if args.sizes else SIZES
    kbps = [int(k) for k in args.kbps.split(",")] if args.kbps else KBPS
    divs = [int(d) for d in args.divs.split(",")] if args.divs else DIVS
    os.makedirs(f"{ROOT}/tmp", exist_ok=True)
    path = f"{ROOT}/results.jsonl" if display == (720, 1280) else f"{ROOT}/results-{args.display}.jsonl"
    done = set()
    if os.path.exists(path):
        for line in open(path):
            r = json.loads(line)
            done.add((r["clip"], r["w"], r["h"], round(CLIPS[r["clip"]] / r["fps"]), r["kbps"],
                      r.get("codec", "h264")))
    jobs = [j for j in itertools.product(clips, sizes, divs, kbps, [args.codec], [display])
            if (j[0], j[1][0], j[1][1], j[2], j[3], j[4]) not in done]
    print(f"{len(jobs)} runs", flush=True)
    with ThreadPoolExecutor(4) as pool, open(path, "a") as f:
        for i, r in enumerate(pool.map(run, jobs)):
            f.write(json.dumps(r) + "\n"); f.flush()
            if i % 10 == 0:
                print(i, r, flush=True)

if __name__ == "__main__":
    main()
