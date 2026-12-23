#!/usr/bin/env python3
"""Summarise pb-video-call runs (scripts/patchbay/video-call.sh).

    video-call-report.py RUN_DIR [RUN_DIR ...] [--json OUT.json] [--markdown]

Per run and side: audio starvations from the per-call record, the video rungs
the viewer used, the sender's `video rate` retunes, the sender's QUIC samples
(target "scratch": smoothed RTT, min RTT, path RTT, BBR bandwidth estimate),
and the real bottleneck queue from the uplink's tbf backlog (queue-*.out).

For every starvation (the receiver's playout ran dry at `wall_ms`) it lines up
the sender's samples: the real queue on both uplinks (forward: the sender's;
reverse: the receiver's, which delays the ACKs), and when `srtt - min` and
`path_rtt - min` first reached 30 ms (the video-rate OVERUSE threshold).
"""
import json
import re
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

TS = re.compile(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+)Z")
FIELD = re.compile(r"(\w+)=(\"[^\"]*\"|\S+)")
OVERUSE_MS = 30.0
WARMUP_MS = 5_000


def ts_ms(line):
    m = TS.match(line)
    if not m:
        return None
    text = m.group(1)
    whole, frac = text.split(".")
    dt = datetime.strptime(whole, "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)
    return int(dt.timestamp() * 1000) + int((frac + "000")[:3])


def fields(line):
    out = {}
    for k, v in FIELD.findall(line):
        out[k] = v.strip('"')
    return out


def num(v):
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def pct(values, p):
    if not values:
        return None
    values = sorted(values)
    k = min(len(values) - 1, max(0, round(p / 100 * (len(values) - 1))))
    return values[k]


def load_side(run, name):
    log = run / f"{name}.log"
    side = {"samples": [], "starved": [], "rate": [], "rungs": [], "record": None, "rung_start": None}
    if not log.exists():
        return side
    for line in log.open(errors="replace"):
        if "per-call record" in line:
            # The log line goes on after the record (` call=1`).
            side["record"], _ = json.JSONDecoder().raw_decode(line[line.index("{"):])
            continue
        t = ts_ms(line)
        if "scratch sample" in line:
            f = fields(line)
            side["samples"].append({
                "t": t, "srtt": num(f.get("srtt_ms")), "min": num(f.get("min_ms")),
                "prtt": num(f.get("path_rtt_ms")), "bw": num(f.get("bw_kbps")),
                "cwnd": num(f.get("cwnd")), "relay": f.get("relay"),
                "lost": num(f.get("path_lost")), "lost_pkts": num(f.get("path_lost_pkts")),
                "sent": f.get("sent", ""), "enc": f.get("enc", ""),
            })
        elif "scratch starved" in line:
            f = fields(line)
            side["starved"].append({"wall": int(f["wall_ms"]), "quiet": int(f["quiet_ms"])})
        elif "video rate" in line and "bps=" in line:
            f = fields(line)
            side["rate"].append({"t": t, "bps": num(f.get("bps")), "reason": f.get("reason"),
                                 "queue_ms": num(f.get("queue_ms")), "sent_kbps": num(f.get("sent_kbps"))})
        elif "video rung start" in line:
            f = fields(line)
            side["rung_start"] = (t, f.get("rung"), f.get("reason"))
        elif "video rung" in line:
            f = fields(line)
            side["rungs"].append((t, f.get("from"), f.get("to"), f.get("reason")))
    out = run / f"{name}.out"
    side["result"] = json.loads(out.read_text()) if out.exists() and out.stat().st_size else {}
    return side


def load_queue(run, name, default_rate_kbit):
    """[(t, queue_ms, tbf_drops, netem_drops)] from the uplink's qdisc stats."""
    path = run / f"queue-{name}.out"
    rows = []
    if not path.exists():
        return rows
    for line in path.open(errors="replace"):
        if line.startswith("tcp "):
            continue
        parts = line.split(" ", 1)
        if len(parts) != 2:
            continue
        try:
            t = int(parts[0])
            qdiscs = json.loads(parts[1])
        except (ValueError, json.JSONDecodeError):
            continue
        tbf = next((q for q in qdiscs if q.get("kind") == "tbf"), None)
        netem = next((q for q in qdiscs if q.get("kind") == "netem"), None)
        if tbf is None:
            continue
        rate = default_rate_kbit
        opts = tbf.get("options", {})
        if isinstance(opts.get("rate"), (int, float)) and opts["rate"] > 0:
            rate = opts["rate"] * 8 / 1000  # tc -j reports bytes/s
        backlog = tbf.get("backlog", 0)
        q_ms = backlog * 8 / rate if rate else 0.0
        rows.append((t, q_ms, tbf.get("drops", 0), netem.get("drops", 0) if netem else 0, tbf.get("packets", 0)))
    return rows


def combine(q, tcp):
    """q rows with the latest TCP Send-Q (ms) added to each queue reading."""
    if not tcp:
        return q
    out, j, last = [], 0, 0.0
    for r in q:
        while j < len(tcp) and tcp[j][0] <= r[0]:
            last = tcp[j][1]
            j += 1
        out.append((r[0], r[1] + last) + tuple(r[2:]))
    return out


def load_tcp(run, name, default_rate_kbit):
    """[(t, send_q_ms)]: this side's TCP Send-Q to the relay, as ms of uplink."""
    path = run / f"queue-{name}.out"
    rows = []
    if not path.exists() or not default_rate_kbit:
        return rows
    for line in path.open(errors="replace"):
        if line.startswith("tcp "):
            parts = line.split()
            if len(parts) == 3 and parts[1].isdigit() and parts[2].isdigit():
                rows.append((int(parts[1]), int(parts[2]) * 8 / default_rate_kbit))
    return rows


def at(rows, t, key=lambda r: r[0]):
    """The last row at or before t."""
    best = None
    for r in rows:
        if key(r) <= t:
            best = r
        else:
            break
    return best


def window(rows, lo, hi, key=lambda r: r[0]):
    return [r for r in rows if lo <= key(r) <= hi]


def excess(s, field):
    if s is None or s.get(field) is None or s.get("min") is None:
        return None
    return s[field] - s["min"]


def first_cross(samples, lo, hi, field, threshold):
    for s in samples:
        if lo <= s["t"] <= hi:
            e = excess(s, field)
            if e is not None and e >= threshold:
                return s["t"]
    return None


def starvation_rows(receiver, sender, q_fwd, q_rev, t_start, tcp_fwd=()):
    rows = []
    tcp_fwd = list(tcp_fwd)
    for ev in receiver["starved"]:
        w = ev["wall"]
        s_at = at(sender["samples"], w, key=lambda s: s["t"])
        fwd = window(q_fwd, w - 1000, w)
        rev = window(q_rev, w - 1000, w)
        f_at, r_at = at(q_fwd, w), at(q_rev, w)
        # The episode: when the forward queue last rose through 30 ms in the
        # 3 s before the dry-out; srtt is checked from there on.
        t_q30 = None
        prev = None
        for r in window(q_fwd, w - 3000, w):
            if r[1] >= OVERUSE_MS and (prev is None or prev < OVERUSE_MS):
                t_q30 = r[0]
            prev = r[1]
        anchor = t_q30 if t_q30 is not None else w - 500
        t_s30 = first_cross(sender["samples"], anchor, w + 3000, "srtt", OVERUSE_MS)
        t_p30 = first_cross(sender["samples"], anchor, w + 3000, "prtt", OVERUSE_MS)
        after = window(sender["samples"], w, w + 1000, key=lambda s: s["t"])
        win15 = window(q_fwd, w - 1500, w)
        tbf = (win15[-1][2] - win15[0][2]) if len(win15) > 1 else 0
        netem = (win15[-1][3] - win15[0][3]) if len(win15) > 1 else 0
        r1 = lambda v: round(v, 1) if v is not None else None
        tcp_at = at(tcp_fwd, w) if tcp_fwd else None
        rows.append({
            "tcp_fwd_ms_at": r1(tcp_at[1]) if tcp_at else None,
            "tcp_fwd_ms_max1s": r1(max((r[1] for r in window(tcp_fwd, w - 1000, w)), default=0)) if tcp_fwd else None,
            "t_s": round((w - t_start) / 1000, 1) if t_start else None,
            "quiet_ms": ev["quiet"],
            "q_fwd_ms_at": r1(f_at[1]) if f_at else None,
            "q_fwd_ms_max1s": r1(max((r[1] for r in fwd), default=0)),
            "q_rev_ms_at": r1(r_at[1]) if r_at else None,
            "q_rev_ms_max1s": r1(max((r[1] for r in rev), default=0)),
            "srtt_minus_min_at": r1(excess(s_at, "srtt")),
            "prtt_minus_min_at": r1(excess(s_at, "prtt")),
            "srtt_minus_min_max_next1s": r1(max((excess(s, "srtt") or 0 for s in after), default=None)),
            "q30_before_dry_ms": (w - t_q30) if t_q30 else None,
            "srtt30_after_dry_ms": (t_s30 - w) if t_s30 else None,
            "prtt30_after_dry_ms": (t_p30 - w) if t_p30 else None,
            "srtt30_after_q30_ms": (t_s30 - t_q30) if (t_s30 and t_q30) else None,
            # tbf drops: the buffer overflowed. netem's counter holds its
            # configured loss and, inconsistently, some of the child's drops.
            "tbf_drops_1500ms": tbf,
            "netem_drops_1500ms": netem,
        })
    return rows


def xcorr_lag(q_fwd, q_rev, samples, field, t_lo):
    """The shift (ms, 0..1500) of srtt-min behind the real queue (forward +
    reverse uplink) that best correlates them, and that correlation."""
    if len(q_fwd) < 20 or len(samples) < 20:
        return None, None
    grid = list(range(t_lo, min(q_fwd[-1][0], samples[-1]["t"]) - 1600, 50))
    if len(grid) < 20:
        return None, None
    def series_q(t):
        f, r = at(q_fwd, t), at(q_rev, t)
        return (f[1] if f else 0) + (r[1] if r else 0)
    qs = [series_q(t) for t in grid]
    best = (None, None)
    for lag in range(0, 1501, 50):
        xs = []
        for t in grid:
            s = at(samples, t + lag, key=lambda s: s["t"])
            xs.append(excess(s, field) or 0)
        if statistics.pstdev(qs) == 0 or statistics.pstdev(xs) == 0:
            continue
        c = statistics.correlation(qs, xs)
        if best[1] is None or c > best[1]:
            best = (lag, round(c, 2))
    return best


def queue_episodes(q_fwd, q_rev, sender):
    """Each rise of the forward queue through 30 ms (after 10 ms or less):
    its peak, and how long srtt-min and path_rtt-min took to reach 30 ms."""
    eps = []
    armed = True
    i = 0
    while i < len(q_fwd):
        t, q = q_fwd[i][0], q_fwd[i][1]
        if armed and q >= OVERUSE_MS:
            j = i
            while j < len(q_fwd) and q_fwd[j][1] > 10:
                j += 1
            end = q_fwd[min(j, len(q_fwd) - 1)][0]
            peak = max(r[1] for r in q_fwd[i:j + 1])
            ts = first_cross(sender["samples"], t, t + 3000, "srtt", OVERUSE_MS)
            tp = first_cross(sender["samples"], t, t + 3000, "prtt", OVERUSE_MS)
            eps.append({"peak_ms": round(peak, 1), "dur_ms": end - t,
                        "srtt_lag_ms": (ts - t) if ts else None, "prtt_lag_ms": (tp - t) if tp else None})
            armed = False
            i = j
            continue
        if q <= 10:
            armed = True
        i += 1
    return eps


def rung_share(side, end_t):
    """Seconds each rung was pinned, from `video rung start` and `video rung` lines."""
    share = {}
    if not side["rung_start"]:
        return share
    t0, cur, _ = side["rung_start"]
    for t, _frm, to, _reason in side["rungs"]:
        share[cur] = share.get(cur, 0) + (t - t0) / 1000
        t0, cur = t, to
    if end_t and end_t > t0:
        share[cur] = share.get(cur, 0) + (end_t - t0) / 1000
    return {k: round(v, 1) for k, v in share.items()}


CONFIGURED_KBPS = {"low": 200, "medium": 700, "high": 2000}


def enc_keyframes(side):
    """Per rung: keyframe sizes (each distinct last-keyframe value the
    encoder reported) and the encoder's measured output kbps."""
    kfs, br, last = {}, {}, {}
    for s in side["samples"]:
        for part in filter(None, s["enc"].split(",")):
            name, _, rest = part.partition("=")
            kbps, _, kfb = rest.partition("/")
            if kfb.isdigit() and int(kfb) > 0 and last.get(name) != int(kfb):
                kfs.setdefault(name, []).append(int(kfb))
                last[name] = int(kfb)
            if kbps.isdigit():
                br.setdefault(name, []).append(int(kbps))
    names = set(kfs) | set(br)
    return {n: {"keyframes_seen": len(kfs.get(n, [])),
                "keyframe_median_bytes": int(statistics.median(kfs[n])) if kfs.get(n) else None,
                "keyframe_max_bytes": max(kfs[n]) if kfs.get(n) else None,
                "enc_kbps_median": statistics.median(br[n]) if br.get(n) else None}
            for n in names}


def encoding_rung(side, t):
    s = at(side["samples"], t, key=lambda s: s["t"])
    if not s:
        return None
    names = [p.partition("=")[0] for p in filter(None, s["enc"].split(","))]
    return names[0] if len(names) == 1 else None


def retune_tracking(side):
    """How the encoder's output follows the rate it was retuned to: for each
    `video rate` line, the sent rate the next line reports (1.5-4 s later)
    over the rate applied to the encoding rung (the target, capped at the
    rung's configured rate). Only pairs whose target is below that cap, i.e.
    real retunes."""
    ratios = []
    rate = side["rate"]
    for r0, r1 in zip(rate, rate[1:]):
        if r0["bps"] is None or r1["sent_kbps"] is None or not (1500 <= r1["t"] - r0["t"] <= 4000):
            continue
        rung = encoding_rung(side, r1["t"])
        cap = CONFIGURED_KBPS.get(rung)
        if cap is None or r0["bps"] / 1000 >= cap:
            continue
        ratios.append(r1["sent_kbps"] / (r0["bps"] / 1000))
    return {"n": len(ratios), "sent_over_target_p50": round(statistics.median(ratios), 2) if ratios else None,
            "min": round(min(ratios), 2) if ratios else None, "max": round(max(ratios), 2) if ratios else None}


def sent_rates(side):
    """Per rung: total bytes and keyframes sent, and the average kbps on the
    wire over the time that rung was the one encoding (its name in `enc`)."""
    prev, acc = {}, {}
    prev_t = None
    for s in side["samples"]:
        encoding = {p.partition("=")[0] for p in filter(None, s["enc"].split(","))}
        for part in filter(None, s["sent"].split(",")):
            name, _, rest = part.partition("=")
            b, _, k = rest.partition("/")
            if not b.isdigit():
                continue
            b, k = int(b), int(k or 0)
            if name in prev and name in encoding and prev_t is not None:
                a = acc.setdefault(name, [0, 0])
                a[0] += b - prev[name][0]
                a[1] += s["t"] - prev_t
            prev[name] = (b, k)
        prev_t = s["t"]
    out = {}
    for name, (b, k) in prev.items():
        nbytes, ms = acc.get(name, (0, 0))
        out[name] = {"bytes": b, "keyframes": k, "encoding_s": round(ms / 1000, 1),
                     "kbps_while_encoding": round(nbytes * 8 / ms, 1) if ms > 0 else None}
    return out


def summarize(run):
    run = Path(run)
    meta = json.loads((run / "meta.json").read_text())
    rate = (meta.get("condition") or {}).get("rate_kbit")
    events = [json.loads(l) for l in (run / "events.jsonl").open()] if (run / "events.jsonl").exists() else []
    t_start = next((e["wall_ms"] for e in events if e["event"] == "pair started"), None)
    t_end = next((e["wall_ms"] for e in events if e["event"] == "pair done"), None)
    sides = {n: load_side(run, n) for n in "ab"}
    tbf_only = {n: load_queue(run, n, rate) for n in "ab"}
    tcps = {n: load_tcp(run, n, rate) for n in "ab"}
    # A relayed call also queues in its TCP connection to the relay, above
    # the tbf: a side's queue is tbf backlog + TCP Send-Q, both as ms of link.
    queues = {n: combine(tbf_only[n], tcps[n]) for n in "ab"}
    summary = {"run": run.name, "cond": meta["cond"], "relay_only": meta["relay_only"],
               "switch_at_s": meta.get("switch_at_s"), "rate_kbit": rate,
               "rtt_ms": 2 * (meta.get("condition") or {}).get("one_way_ms", 0),
               "buffer_ms": (meta.get("condition") or {}).get("buffer_ms"), "sides": {}}
    for name in "ab":
        other = "b" if name == "a" else "a"
        me, them = sides[name], sides[other]
        rec = (me["record"] or {}).get("audio", {})
        samples = [s for s in me["samples"] if t_start is None or s["t"] >= t_start + WARMUP_MS]
        bws = [s["bw"] for s in samples if s["bw"] is not None]
        sx = [excess(s, "srtt") for s in samples if excess(s, "srtt") is not None]
        px = [excess(s, "prtt") for s in samples if excess(s, "prtt") is not None]
        q = [r[1] for r in queues[name] if t_start is None or r[0] >= t_start + WARMUP_MS]
        rates = [r["bps"] for r in me["rate"] if r["bps"]]
        sent_k = [r["sent_kbps"] for r in me["rate"] if r["sent_kbps"]]
        relay_frac = None
        flags = [s["relay"] for s in samples if s["relay"] in ("true", "false")]
        if flags:
            relay_frac = round(flags.count("true") / len(flags), 2)
        tcp = [r[1] for r in tcps[name] if t_start is None or r[0] >= t_start + WARMUP_MS]
        summary["sides"][name] = {
            # what this side HEARD/SAW (receiver of the other side's media)
            "audio_starvations": rec.get("starvations"), "starved_ms": rec.get("starved_ms"),
            "longest_starved_ms": rec.get("longest_starved_ms"), "max_gap_ms": rec.get("max_gap_ms"),
            "playout_p50_ms": rec.get("playout_p50_ms"), "stalls_over_100ms": rec.get("stalls_over_100ms"),
            "frames": me["result"].get("frames"), "rendition": me["result"].get("rendition"),
            "fps_5s": [round(x, 1) for x in me["result"].get("fps_5s", [])],
            "rung_share_s": rung_share(me, t_end),
            "rung_changes": [((t - t_start) / 1000 if t_start else None, f, to, r) for t, f, to, r in me["rungs"]],
            # what this side SENT
            "send_relay_fraction": relay_frac,
            "bw_kbps": {"p10": pct(bws, 10), "p50": pct(bws, 50), "p90": pct(bws, 90), "max": max(bws, default=None), "n": len(bws)},
            "bw_over_rate_p50": round(pct(bws, 50) / rate, 1) if (bws and rate) else None,
            "srtt_minus_min_ms": {"p50": pct(sx, 50), "p90": pct(sx, 90), "max": max(sx, default=None)},
            "prtt_minus_min_ms": {"p50": pct(px, 50), "p90": pct(px, 90), "max": max(px, default=None)},
            "min_rtt_ms": pct([s["min"] for s in samples if s["min"] is not None], 50),
            "uplink_queue_ms": {"p50": pct(q, 50), "p90": pct(q, 90), "max": max(q, default=None)},
            "relay_tcp_sendq_ms": {"p50": pct(tcp, 50), "p90": pct(tcp, 90), "max": max(tcp, default=None)} if tcp else None,
            "uplink_packets": queues[name][-1][4] if queues[name] else None,
            "quic_lost_pkts": next((s["lost_pkts"] for s in reversed(me["samples"]) if s["lost_pkts"] is not None), None),
            "uplink_tbf_drops": (queues[name][-1][2] - queues[name][0][2]) if len(queues[name]) > 1 else None,
            "uplink_netem_drops": (queues[name][-1][3] - queues[name][0][3]) if len(queues[name]) > 1 else None,
            "video_rate": {"retunes": len(me["rate"]), "min": min(rates, default=None), "p50": pct(rates, 50),
                           "max": max(rates, default=None), "last": rates[-1] if rates else None,
                           "sent_kbps_p50": pct(sent_k, 50),
                           "reasons": sorted({r["reason"] for r in me["rate"] if r["reason"]})},
            "enc": enc_keyframes(me), "sent": sent_rates(me), "retune_tracking": retune_tracking(me),
            # starvations this side heard, against the OTHER side's sender samples
            "starvations": starvation_rows(me, them, queues[other], queues[name], t_start, tcps[other]),
            # this side's uplink queue episodes vs its srtt
            "sender_queue_episodes": queue_episodes(queues[name], queues[other], me),
            "srtt_lag_xcorr": xcorr_lag(queues[name], queues[other], me["samples"], "srtt", (t_start or 0) + WARMUP_MS),
            "prtt_lag_xcorr": xcorr_lag(queues[name], queues[other], me["samples"], "prtt", (t_start or 0) + WARMUP_MS),
        }
    return summary


def cell_of(s):
    name = s["run"]
    return name.rsplit("-", 1)[0] if name.rsplit("-", 1)[-1].isdigit() else name


def med(values):
    values = [v for v in values if v is not None]
    return round(statistics.median(values), 1) if values else None


def markdown(summaries):
    """Aggregate tables per cell (run dir name without its trailing -N)."""
    cells = {}
    for s in summaries:
        cells.setdefault(cell_of(s), []).append(s)
    out = []
    out.append("### Audio and video per run (side = what that side heard and saw)\n")
    out.append("| cell | run | side | starvations | starved ms | longest ms | gaps > 100 ms | playout p50 ms | rung seconds (low/medium/high) | fps p50 |")
    out.append("|---|---|---|---|---|---|---|---|---|---|")
    for cell, runs in cells.items():
        for s in runs:
            for n, d in s["sides"].items():
                rs = d["rung_share_s"]
                share = "/".join(str(rs.get(k, 0)) for k in ("low", "medium", "high"))
                out.append(f"| {cell} | {s['run'].rsplit('-', 1)[-1]} | {n} | {d['audio_starvations']} | {d['starved_ms']} | "
                           f"{d['longest_starved_ms']} | {d['stalls_over_100ms']} | {d['playout_p50_ms']} | {share} | {med(d['fps_5s'][1:])} |")
    out.append("\n### BBR bandwidth estimate vs link rate (sending side, after 5 s)\n")
    out.append("| cell | link kbps | bw p50 kbps (a, b per run) | bw p90 kbps | p50 / link |")
    out.append("|---|---|---|---|---|")
    for cell, runs in cells.items():
        p50 = [d["bw_kbps"]["p50"] for s in runs for d in s["sides"].values()]
        p90 = [d["bw_kbps"]["p90"] for s in runs for d in s["sides"].values()]
        rate = runs[0]["rate_kbit"]
        ratio = [round(v / rate, 2) for v in p50 if v and rate]
        out.append(f"| {cell} | {rate} | {', '.join(str(int(v)) if v else '-' for v in p50)} | "
                   f"{', '.join(str(int(v)) if v else '-' for v in p90)} | {', '.join(map(str, ratio))} |")
    out.append("\n### Starvations vs the real queue and the RTT signals (all runs and sides of the cell)\n")
    out.append("Queue-driven: the sender's uplink queue (tbf backlog, or for relayed calls also its TCP Send-Q to the relay, "
               "as ms of link) reached 30 ms in the second before playout ran dry. The columns after that count only those. "
               "Real queue = forward + reverse queue (each tbf + TCP Send-Q) at the dry-out.\n")
    out.append("| cell | starvations | queue-driven | real queue at dry p50 ms | srtt-min at dry p50 ms | path_rtt-min at dry p50 ms | "
               "srtt reached 30 ms, ms after dry p50 (n) | path_rtt reached 30 ms, ms after dry p50 (n) | srtt never reached 30 within 3 s |")
    out.append("|---|---|---|---|---|---|---|---|---|")
    for cell, runs in cells.items():
        st = [x for s in runs for d in s["sides"].values() for x in d["starvations"]]
        q = [x for x in st if (x["q_fwd_ms_max1s"] or 0) >= OVERUSE_MS]
        if not q:
            out.append(f"| {cell} | {len(st)} | 0 | | | | | | |")
            continue
        real = [(x["q_fwd_ms_at"] or 0) + (x["q_rev_ms_at"] or 0) for x in q]
        sa = [x["srtt30_after_dry_ms"] for x in q if x["srtt30_after_dry_ms"] is not None]
        pa = [x["prtt30_after_dry_ms"] for x in q if x["prtt30_after_dry_ms"] is not None]
        out.append(f"| {cell} | {len(st)} | {len(q)} | {med(real)} | {med([x['srtt_minus_min_at'] for x in q])} | "
                   f"{med([x['prtt_minus_min_at'] for x in q])} | {med(sa)} ({len(sa)}) | {med(pa)} ({len(pa)}) | "
                   f"{sum(1 for x in q if x['srtt30_after_dry_ms'] is None)} |")
    out.append("\n### srtt lag behind the real queue (sending side)\n")
    out.append("Episode: the sender's queue (tbf + relay TCP Send-Q) rises through 30 ms. Lag: from that moment until the signal "
               "minus min RTT reaches 30 ms. xcorr: the shift of the signal behind (forward + reverse queue) that correlates best.\n")
    out.append("| cell | queue episodes (>= 30 ms) | peak p50 ms | duration p50 ms | srtt lag p50 ms | path_rtt lag p50 ms | no srtt crossing in 3 s | "
               "xcorr lag srtt / path_rtt ms (corr) | relay TCP Send-Q max ms |")
    out.append("|---|---|---|---|---|---|---|---|---|")
    for cell, runs in cells.items():
        eps = [e for s in runs for d in s["sides"].values() for e in d["sender_queue_episodes"]]
        xs = [d["srtt_lag_xcorr"] for s in runs for d in s["sides"].values() if d["srtt_lag_xcorr"] and d["srtt_lag_xcorr"][0] is not None]
        xp = [d["prtt_lag_xcorr"] for s in runs for d in s["sides"].values() if d["prtt_lag_xcorr"] and d["prtt_lag_xcorr"][0] is not None]
        xc = ", ".join(f"{a[0]}/{b[0]} ({a[1]}/{b[1]})" for a, b in zip(xs, xp))
        tq = [d["relay_tcp_sendq_ms"]["max"] for s in runs for d in s["sides"].values() if d.get("relay_tcp_sendq_ms")]
        out.append(f"| {cell} | {len(eps)} | {med([e['peak_ms'] for e in eps])} | {med([e['dur_ms'] for e in eps])} | "
                   f"{med([e['srtt_lag_ms'] for e in eps])} | "
                   f"{med([e['prtt_lag_ms'] for e in eps])} | {sum(1 for e in eps if e['srtt_lag_ms'] is None)} | {xc} | "
                   f"{', '.join(str(round(v)) for v in tq if v is not None)} |")
    out.append("\n### Loss: what the uplink dropped vs what QUIC declared lost (whole run, sending side)\n")
    out.append("| cell | run | side | uplink packets | netem drops | tbf drops | QUIC lost packets |")
    out.append("|---|---|---|---|---|---|---|")
    for cell, runs in cells.items():
        for s in runs:
            for n, d in s["sides"].items():
                out.append(f"| {cell} | {s['run'].rsplit('-', 1)[-1]} | {n} | {d['uplink_packets']} | {d['uplink_netem_drops']} | "
                           f"{d['uplink_tbf_drops']} | {d['quic_lost_pkts']} |")
    out.append("\n### OpenH264 per rung (sending side; configured low 200, medium 700, high 2000 kbps)\n")
    out.append("Per rung: encoder output kbps p50 (EncodeStats.bitrate, last second) / keyframe bytes median, max (n distinct) / "
               "track kbps while that rung was the one encoding (seconds encoding). Retune: sent kbps after each retune below the rung's cap "
               "over the retuned target, p50 [min-max] (n).\n")
    out.append("| cell | run | side | low | medium | high | retune: sent / target | video rate target p50 kbps (over retune lines, not time) | sent_kbps p50 (same lines) |")
    out.append("|---|---|---|---|---|---|---|---|---|")
    for cell, runs in cells.items():
        for s in runs:
            for n, d in s["sides"].items():
                cols = []
                for rung in ("low", "medium", "high"):
                    e = d["enc"].get(rung, {})
                    sent = d["sent"].get(rung, {})
                    if not e and not sent.get("bytes"):
                        cols.append("")
                        continue
                    cols.append(f"{e.get('enc_kbps_median')} / {e.get('keyframe_median_bytes')}, {e.get('keyframe_max_bytes')} "
                                f"({e.get('keyframes_seen')}) / {sent.get('kbps_while_encoding')} ({sent.get('encoding_s')} s)")
                rt = d["retune_tracking"]
                vr = d["video_rate"]
                out.append(f"| {cell} | {s['run'].rsplit('-', 1)[-1]} | {n} | {' | '.join(cols)} | "
                           f"{rt['sent_over_target_p50']} [{rt['min']}-{rt['max']}] ({rt['n']}) | "
                           f"{round(vr['p50'] / 1000) if vr['p50'] else None} | {vr['sent_kbps_p50']} |")
    return "\n".join(out)


def main():
    argv = sys.argv[1:]
    out_json = None
    as_markdown = "--markdown" in argv
    if as_markdown:
        argv.remove("--markdown")
    if "--json" in argv:
        i = argv.index("--json")
        out_json = argv[i + 1]
        del argv[i:i + 2]
    runs = []
    for arg in argv:
        p = Path(arg)
        if (p / "meta.json").exists():
            runs.append(p)
        else:
            runs.extend(sorted(d for d in p.iterdir() if (d / "meta.json").exists()))
    summaries = [summarize(r) for r in runs]
    if as_markdown:
        print(markdown(summaries))
        if out_json:
            Path(out_json).write_text(json.dumps(summaries, indent=1))
        return
    for s in summaries:
        print(f"== {s['run']} cond={s['cond']} relay_only={s['relay_only']} rate={s['rate_kbit']}k rtt={s['rtt_ms']}ms buffer={s['buffer_ms']}ms")
        for n, d in s["sides"].items():
            print(f"  {n} heard: starved={d['audio_starvations']}x/{d['starved_ms']}ms longest={d['longest_starved_ms']}ms "
                  f"frames={d['frames']} rungs={d['rung_share_s']}")
            print(f"  {n} sent: relay={d['send_relay_fraction']} bw_kbps p50={d['bw_kbps']['p50']} p90={d['bw_kbps']['p90']} "
                  f"(x{d['bw_over_rate_p50']} of rate) srtt-min p50/p90/max={d['srtt_minus_min_ms']['p50']}/"
                  f"{d['srtt_minus_min_ms']['p90']}/{d['srtt_minus_min_ms']['max']} queue p50/p90/max="
                  f"{d['uplink_queue_ms']['p50']}/{d['uplink_queue_ms']['p90']}/{d['uplink_queue_ms']['max']} "
                  f"tbf_drops={d['uplink_tbf_drops']} netem_drops={d['uplink_netem_drops']} xcorr srtt={d['srtt_lag_xcorr']} prtt={d['prtt_lag_xcorr']} rate p50={d['video_rate']['p50']} sent_kbps={d['video_rate']['sent_kbps_p50']}")
            for st in d["starvations"]:
                print("     starve", st)
    if out_json:
        Path(out_json).write_text(json.dumps(summaries, indent=1))


if __name__ == "__main__":
    main()
