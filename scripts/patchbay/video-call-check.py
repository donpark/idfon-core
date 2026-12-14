#!/usr/bin/env python3
"""Heuristics checks: idfon's media heuristics over the real iroh transport,
in the patchbay lab (scripts/patchbay/video-call.sh check).

    video-call-check.py run OUT --arm NAME=/opt/pb/video_pair[_x] [--arm ...]
                        [--seeds N] [--cells a,b,...|cell]
    video-call-check.py eval OUT [--json OUT.json]

`run` makes one call per cell, seed and arm (OUT/<cell>.<arm>.s<seed>), the
arms interleaved and their order alternating by seed, then evaluates. With
two arms or more the first is the baseline (OUT/arms.json keeps the order):
its own expectations are shown for information and never fail the suite,
since a baseline is often the build being fixed, or one from before the
record it is judged on. A `-wander` or `-fades` cell gives every arm the
same wander or fades on a seed. `--cells cell` runs the recorded 5G phone
links instead (`cell-tmobile-driving` and the rest; side a rides the trace,
from 60 s in on the first seed and 150 s further on each next, up to 6
seeds); their paired video is shown per side.

Each expectation is a contract the heuristics rely on, checked on what the
lab actually did (the uplink's tbf backlog is the real queue), not on what
the heuristic believed. Unit tests and the simulator check the heuristics
alone; these check them against iroh: the viewer's report crossing a real
connection, the encoder following a retune, the queue the report reads
being this stream's own. 2026-12-12: a phone's video stayed under 400 kbps
on cellular because a heuristic took a standing delay for its own queue;
iroh's own tests could not have seen it.

Expectations (per run and side; "sender" is the side whose video it is):

  record          the per-call record has a `video_rate` block whose counts
                  add up to its ticks, about five a second of the call
  viewer-report   the sender read the viewer's report on 80% of its ticks
                  or more (the `rx` track crossed the call's connection)
  retune          the encoder's output follows the rate it was retuned to:
                  over the 2 s after each retune under the viewer's rung's
                  configured rate, sent over target 0.3-1.3 (median of 3 or
                  more)
  drains          on a capped cell, the uplink drained (under 10 ms within
                  3 s) after 75% of the queue drops: the queue floor
                  assumes a drop drains this stream's own queue
  floor-scope     with no wander, climbs only the floor allowed are 15% of
                  climbs or fewer: a link we fill keeps the floor down

Not checked: that a queue drop stood on the tbf. A link the call fills
(cap500, its 40 ms tbf full) holds much of its queue in the sender's QUIC
window, which the tbf backlog doesn't show: drops on the viewer's report
there stood on 10 ms of backlog for 500 ms in 3-4 of 8 (2026-12-12).
  wander-seen     on a wander cell, 20% of the readings or more are 10 ms
                  or more: the wander reaches the viewer's report. The cell
                  gives 40-85% (2026-12-12), short of the phone's 95%.
  climb           the video rate reaches the cell's target: wifi 1500 kbps
                  within 25 s
  climb-wander    lte-wander 1200 kbps within 40 s. A known gap, shown and
                  never failing: calls hold the climb under a delay that
                  stands (main reached it on 2 of 6 sides, 2026-12-12;
                  docs/media-adaptation.md item 24)
  audio           what a side heard starved no more than the cell's budget
                  (clean cells only; capped cells are judged paired)

Paired (two arms): per cell, the second arm's audio starved (summed over
seeds and sides) must not exceed the baseline's by more than 25% and
150 ms, and its median video rate is shown next to the baseline's.

Exits 1 when an expectation fails.
"""
import importlib.util
import json
import statistics
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True  # importing the report would leave __pycache__ in the repo
HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("report", HERE / "video-call-report.py")
report = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(report)

# name: (runner flags, kind). "{seed}" is the run's seed.
CELLS = {
    "wifi": (["--cond", "wifi"], "clean"),
    "cap250": (["--cond", "cap250-rtt60"], "capped"),
    "cap500": (["--cond", "cap500-rtt40"], "capped"),
    "cap1200": (["--cond", "cap1200-rtt60"], "capped"),
    "cap1200-deep": (["--cond", "cap1200-rtt60", "--buffer-ms", "400"], "capped"),
    "lte-wander": (["--cond", "lte-wander", "--wander-seed", "{seed}"], "wander"),
    "cap1200-wander": (["--cond", "cap1200-rtt60-wander", "--wander-seed", "{seed}"], "wander-capped"),
    "wifi-fades": (["--cond", "wifi-fades", "--fade-seed", "{seed}"], "fades"),
}
# Recorded 5G phone links (CellReplay; `video-call.sh cell-setup`): side a
# rides the trace, each seed {start} further into it, and the lab adds no
# loss or jitter of its own (unseeded, it would differ between arms). Not in
# the default run. The shortest trace (tmobile/weak-signal) is 891 s long.
CELL_TRACES = ["tmobile/driving", "tmobile/stationary-good", "tmobile/weak-signal",
               "verizon/walking", "verizon/stationary-good", "verizon/crowded"]
for _trace in CELL_TRACES:
    CELLS["cell-" + _trace.replace("/", "-")] = (
        ["--cond", "wifi", "--jitter-ms", "0", "--loss-pct", "0", "--cell", _trace, "--cell-start", "{start}"],
        "cell")
DEFAULT_CELLS = [c for c, (_, kind) in CELLS.items() if kind != "cell"]
CELL_START_MS = (60_000, 150_000)  # the first seed's start, and each next seed's step
CELL_SEEDS = 6  # seed 7 would start at 960 s, past the shortest trace
CLIMB = {"wifi": ("climb", 1500, 25), "lte-wander": ("climb-wander", 1200, 40)}
# Shown in the table, never failing the suite: what calls are known not to do yet.
KNOWN_GAPS = {"climb-wander"}
AUDIO_BUDGET_MS = {"wifi": 300, "lte-wander": 400}
CAPPED = {"capped", "wander-capped"}
TICKS_PER_S = 5


def rate_lines(run, side):
    """The sender's `video rate` changes: t, bps, reason, signal."""
    out = []
    log = run / f"{side}.log"
    if not log.exists():
        return out
    for line in log.open(errors="replace"):
        if "video rate call=" not in line or " bps=" not in line:
            continue
        f = report.fields(line)
        out.append({"t": report.ts_ms(line), "bps": report.num(f.get("bps")), "reason": f.get("reason"),
                    "signal": f.get("signal"), "sent_kbps": report.num(f.get("sent_kbps"))})
    return out


def rung_at(side, t):
    """The rung the viewer `side` had pinned at `t`, from its rung lines."""
    if not side["rung_start"]:
        return None
    cur = side["rung_start"][1]
    for at, _frm, to, _reason in side["rungs"]:
        if at > t:
            break
        cur = to
    return cur


def retune(rates, viewer):
    """Sent over target after each retune: the sent rate the next `video rate`
    line reports (its average over the 2 s before) over the target set at
    least 2.2 s earlier and held since, while the viewer kept one rung whose
    configured rate is above the target (so the target, not the rung, sets
    what the encoder sends)."""
    ratios = []
    for r0, r1 in zip(rates, rates[1:]):
        if not r0["bps"] or not r1["sent_kbps"] or not (2200 <= r1["t"] - r0["t"] <= 5000):
            continue
        rung = rung_at(viewer, r0["t"])
        if rung is None or rung != rung_at(viewer, r1["t"]):
            continue
        cap = report.CONFIGURED_KBPS.get(rung)
        if cap is None or r0["bps"] / 1000 >= cap:
            continue
        ratios.append(r1["sent_kbps"] / (r0["bps"] / 1000))
    return ratios


def check_side(run, cell, kind, meta, summary, side, baseline=False):
    """{expectation: (ok | None for not applicable, detail)} for `side` as sender."""
    other = "b" if side == "a" else "a"
    sides = {n: report.load_side(run, n) for n in "ab"}
    rec = sides[side]["record"] or {}
    vr = rec.get("video_rate")
    events = [json.loads(l) for l in (run / "events.jsonl").open()] if (run / "events.jsonl").exists() else []
    t0 = next((e["wall_ms"] for e in events if e["event"] == "pair started"), None)
    seconds = meta.get("seconds", 50)
    rate_kbit = (meta.get("condition") or {}).get("rate_kbit")
    q = report.load_queue(run, side, rate_kbit)
    rates = rate_lines(run, side)
    res = {}

    if vr is None:
        # A baseline from before the record: nothing to judge.
        res["record"] = (None if baseline else False, "no video_rate block")
    else:
        counted = sum(vr.get(k, 0) for k in ("climbed", "held_queue", "held_drop", "no_video", "capped",
                                            "dropped_queue", "dropped_loss"))
        ticks = vr.get("ticks", 0)
        ok = counted == ticks and ticks >= 0.8 * (seconds - 10) * TICKS_PER_S
        res["record"] = (ok, f"ticks {ticks}, counted {counted}")
        share = vr.get("viewer_readings", 0) / ticks if ticks else 0
        res["viewer-report"] = (share >= 0.8, f"{share:.0%} of ticks")
        climbs = vr.get("climbed", 0)
        over = vr.get("climbed_over_floor", 0)
        if kind in ("clean", "capped", "fades"):
            res["floor-scope"] = (over <= 0.15 * max(climbs, 1), f"{over} of {climbs} climbs over the floor")
        if kind in ("wander", "wander-capped"):
            bands = vr.get("queue_bands", [0] * 5)
            seen = sum(bands[1:]) / ticks if ticks else 0
            res["wander-seen"] = (seen >= 0.2, f"{seen:.0%} of readings at 10 ms or more")

    ratios = retune(rates, sides[other])
    if len(ratios) >= 3:
        p50 = statistics.median(ratios)
        res["retune"] = (0.3 <= p50 <= 1.3, f"sent/target p50 {p50:.2f} over {len(ratios)}")

    if kind in CAPPED and q:
        drops = [r for r in rates if r["reason"] == "queue" and r["signal"] == "viewer" and r["t"]]
        if len(drops) >= 2:
            drained = sum(1 for r in drops if min((x[1] for x in report.window(q, r["t"], r["t"] + 3000)), default=99) < 10)
            res["drains"] = (drained >= 0.75 * len(drops), f"{drained} of {len(drops)} drained within 3 s")

    if cell in CLIMB and t0:
        name, target, by = CLIMB[cell]
        reached = next((r["t"] for r in rates if r["bps"] and r["bps"] >= target * 1000), None)
        when = (reached - t0) / 1000 if reached else None
        peak = max((r["bps"] for r in rates if r["bps"]), default=0) / 1000
        res[name] = (when is not None and when <= by,
                        f"{target} kbps at {when:.0f} s" if when is not None else f"peak {peak:.0f} kbps")

    if cell in AUDIO_BUDGET_MS:
        # What the other side heard of this side's audio.
        starved = summary["sides"][other]["starved_ms"] or 0
        res["audio"] = (starved <= AUDIO_BUDGET_MS[cell], f"{other} heard {starved} ms starved")
    return res


def parse_name(run):
    cell, arm, seed = run.name.rsplit(".", 2)
    return cell, arm, int(seed.lstrip("s"))


def evaluate(out, json_out=None):
    runs = sorted(p for p in Path(out).iterdir() if p.is_dir() and (p / "meta.json").exists() and p.name.count(".") >= 2)
    if not runs:
        print(f"no runs in {out}")
        return 1
    order = Path(out) / "arms.json"
    arms = json.loads(order.read_text()) if order.exists() else []
    table = {}  # (cell, arm) -> {expectation: [ok, ...]}
    details = {}
    paired = {}  # (cell, arm) -> {"starved": ms, "video": [kbps]}
    for run in runs:
        _, arm, _ = parse_name(run)
        if arm not in arms:
            arms.append(arm)
    base = arms[0] if len(arms) >= 2 else None
    for run in runs:
        cell, arm, seed = parse_name(run)
        kind = CELLS.get(cell, ([], "clean"))[1]
        meta = json.loads((run / "meta.json").read_text())
        try:
            summary = report.summarize(run)
        except Exception as err:  # a hung side leaves partial files
            table.setdefault((cell, arm), {}).setdefault("run", []).append(False)
            details.setdefault((cell, arm), []).append((None, f"{run.name}: unreadable ({err})"))
            continue
        acc = paired.setdefault((cell, arm), {"starved": 0, "video": [], "a": [], "b": []})
        for side in "ab":
            acc["starved"] += summary["sides"][side]["starved_ms"] or 0
            p50 = summary["sides"][side]["video_rate"]["p50"]
            if p50:
                acc["video"].append(p50 / 1000)
                acc[side].append(p50 / 1000)
            for name, (ok, detail) in check_side(run, cell, kind, meta, summary, side, arm == base).items():
                if ok is None:
                    continue
                table.setdefault((cell, arm), {}).setdefault(name, []).append(ok)
                if not ok:
                    tag = "known" if name in KNOWN_GAPS else None
                    details.setdefault((cell, arm), []).append((tag, f"{run.name} {side} {name}: {detail}"))
    failed = False
    names = ["record", "viewer-report", "retune", "drains", "floor-scope", "wander-seen", "climb", "climb-wander",
             "audio"]
    print("| cell | arm | " + " | ".join(names) + " |")
    print("|---|---|" + "---|" * len(names))
    result = {"cells": {}, "paired": {}}
    for (cell, arm), checks in table.items():
        row = []
        for name in names:
            oks = checks.get(name)
            if not oks:
                row.append("")
                continue
            passed = all(oks)
            known = name in KNOWN_GAPS
            failed |= not passed and arm != base and not known
            row.append(f"{'PASS' if passed else 'KNOWN' if known else 'FAIL'} {sum(oks)}/{len(oks)}")
        if checks.get("run"):
            failed |= arm != base
            row.append("UNREADABLE")
        label = f"{arm} (baseline)" if arm == base else arm
        print(f"| {cell} | {label} | " + " | ".join(row) + " |")
        result["cells"][f"{cell}.{arm}"] = {n: checks.get(n) for n in names if checks.get(n)}
    for (cell, arm), lines in details.items():
        for tag, line in lines:
            print(f"  {tag or ('info' if arm == base else 'FAIL')} {line}")
    if base:
        print(f"\nPaired against {base} (audio starved summed over seeds and sides; video rate p50 median):")
        for cell in dict.fromkeys(c for c, _ in paired):
            if (cell, base) not in paired:
                continue
            b = paired[(cell, base)]
            for arm in arms[1:]:
                if (cell, arm) not in paired:
                    continue
                a = paired[(cell, arm)]
                limit = b["starved"] + max(150, 0.25 * b["starved"])
                ok = a["starved"] <= limit
                failed |= not ok
                med = lambda xs: statistics.median(xs) if xs else 0
                vb, va = med(b["video"]), med(a["video"])
                if CELLS.get(cell, ([], ""))[1] == "cell":
                    # Side a rides the trace and b doesn't: one median over both
                    # would sit between them and hide a change on a.
                    video = " | ".join(f"video {s} {med(b[s]):6.0f} -> {med(a[s]):6.0f} kbps" for s in "ab")
                else:
                    video = f"video {vb:6.0f} -> {va:6.0f} kbps"
                print(f"  {cell:15} audio {b['starved']:6.0f} -> {a['starved']:6.0f} ms "
                      f"({'PASS' if ok else 'FAIL'}, limit {limit:.0f}) | {video}")
                result["paired"][f"{cell}.{arm}"] = {
                    "starved": [b["starved"], a["starved"]], "video": [vb, va], "ok": ok,
                    "video_a": [med(b["a"]), med(a["a"])], "video_b": [med(b["b"]), med(a["b"])]}
    if json_out:
        Path(json_out).write_text(json.dumps(result, indent=1))
    return 1 if failed else 0


def run_suite(out, arms, seeds, cells):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "arms.json").write_text(json.dumps([name for name, _ in arms]))
    script = HERE / "video-call.sh"
    for seed in range(1, seeds + 1):
        for cell in cells:
            flags, _ = CELLS[cell]
            order = arms if seed % 2 else list(reversed(arms))
            for name, binary in order:
                run = out / f"{cell}.{name}.s{seed}"
                start = CELL_START_MS[0] + (seed - 1) * CELL_START_MS[1]
                args = [a.replace("{seed}", str(seed)).replace("{start}", str(start)) for a in flags]
                cmd = [str(script), "run", str(run), "--pair", binary, *args]
                print(" ".join(cmd), flush=True)
                proc = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
                if proc.returncode:
                    print(f"  run failed ({proc.returncode}): {proc.stderr.strip()[-300:]}", flush=True)


def main(argv):
    if len(argv) < 2 or argv[0] not in ("run", "eval"):
        print(__doc__)
        return 2
    cmd, out, rest = argv[0], argv[1], argv[2:]
    json_out = rest[rest.index("--json") + 1] if "--json" in rest else None
    if cmd == "run":
        arms = [tuple(rest[i + 1].split("=", 1)) for i, a in enumerate(rest) if a == "--arm"]
        if not arms:
            arms = [("main", "/opt/pb/video_pair")]
        seeds = int(rest[rest.index("--seeds") + 1]) if "--seeds" in rest else 1
        cells = rest[rest.index("--cells") + 1].split(",") if "--cells" in rest else DEFAULT_CELLS
        if cells == ["cell"]:
            cells = [c for c, (_, kind) in CELLS.items() if kind == "cell"]
        unknown = [c for c in cells if c not in CELLS]
        if unknown:
            print(f"unknown cells {unknown}; known: {', '.join(CELLS)}")
            return 2
        if seeds > CELL_SEEDS and any(CELLS[c][1] == "cell" for c in cells):
            print(f"cell cells take at most {CELL_SEEDS} seeds (the traces run out)")
            return 2
        run_suite(out, arms, seeds, cells)
    return evaluate(out, json_out)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
