import json, collections, sys
# best.py [tv|phone] [h264|hevc] [--results results-592x1052.jsonl]
args = [a for a in sys.argv[1:] if not a.startswith("--results")]
results = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--results=")), "results.jsonl")
metric = args[0] if len(args) > 0 else "tv"
codec = args[1] if len(args) > 1 else "h264"
rows = [r for r in map(json.loads, open(results)) if r.get("codec", "h264") == codec]
clips = ["desk-a", "phone", "desk-b"]
by = collections.defaultdict(list)
for r in rows:
    by[(r["clip"], r["kbps"])].append(r)
def label(r):
    full = {"desk-a": 30, "desk-b": 30, "phone": 24}[r["clip"]]
    div = round(full / r["fps"])
    return f'{r["h"]}p/{["","full","half","third"][div]}'
print(f"metric={metric} codec={codec}  (best size/fps per cap; then the full-fps scores per size)")
for kbps in sorted({r["kbps"] for r in rows}):
    line = f"{kbps:>5} kbps |"
    for c in clips:
        rs = sorted(by[(c, kbps)], key=lambda r: -r[metric])
        b = rs[0]
        line += f" {c}: {label(b):>12} {b[metric]:5.1f} ({b['actual_kbps']:.0f}k) |"
    print(line)
print()
print("full-fps VMAF by size (desk-a / phone / desk-b):")
sizes = sorted({r["h"] for r in rows})
print("kbps  " + "  ".join(f"{h:>15}p" for h in sizes))
for kbps in sorted({r["kbps"] for r in rows}):
    cells = []
    for h in sizes:
        vals = []
        for c in clips:
            full = {"desk-a": 30, "desk-b": 30, "phone": 24}[c]
            m = [r for r in by[(c, kbps)] if r["h"] == h and abs(r["fps"] - full) < 0.1]
            vals.append(f"{m[0][metric]:.0f}" if m else "-")
        cells.append("/".join(vals))
    print(f"{kbps:>4}  " + "  ".join(f"{c:>16}" for c in cells))
print()
print("fps effect at each size, desk-a (full/half/third):")
for kbps in sorted({r["kbps"] for r in rows}):
    cells = []
    for h in sizes:
        vals = []
        for div in (1, 2, 3):
            m = [r for r in by[("desk-a", kbps)] if r["h"] == h and abs(r["fps"] - 30 / div) < 0.1]
            vals.append(f"{m[0][metric]:.0f}" if m else "-")
        cells.append("/".join(vals))
    print(f"{kbps:>4}  " + "  ".join(f"{c:>12}" for c in cells))
