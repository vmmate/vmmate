#!/usr/bin/env python3 -I
"""framepace: what a player feels from a run's frame times (docs/release/rc1-bench-plan.md): frame-time p50, p95, p99,
the 1 % low (1000 / p99 frame time, PresentMon's convention), and frames over 50 ms and over 100 ms (hitches a player
sees), from the per-second frame summaries our harness records. Python 3.9, standard library only.

Sources, closest to the display first:
  onglass    macOS 27's always-on Metal layer statistics (/usr/bin/metalperftrace collect + overview
             --json-include-timeline): "Frame-On-Glass Interval Stats" per layer and timeline interval (count, mean,
             min, max): the time between frames on the glass, for any CAMetalLayer, so vmmate on the desktop display
             and other programs alike. Headless vmmate has no layer, so no on-glass numbers.
  presenter  vmmate's frame_stats (vmmate-display perf.rs): per window, every second, the mean, p99 and max
             present interval of the last second, presents since the first, and (vmmate's Direct3D) a cumulative
             frame-time histogram with bounds hist_ms_le [9, 18, 25, 35, 50, 100, 250] ms.
  seconds    records from before this script (games-v1 kept only one FPS value per second): a frame-weighted
             distribution of per-second mean intervals. Its p99 misses every spike shorter than a second, so it is
             marked approximate (~) and never compared with the other two.

No source logs single frames. So the distribution is rebuilt per interval: n frames whose mean, max and (presenter)
p99 are known become one frame at the max, ceil(n/100) - 1 frames at the p99 and the rest at the mean that keeps the
interval's total. Where a histogram covers the segment, each percentile is clamped into the bucket that holds its rank,
and the frames over 50 and 100 ms are counted exactly (bucket bounds); otherwise they are estimated (marked ~).

  framepace.py show FILE [FILE ...]   pacing of each games-v1/v2 record (raw .jsonl rows, probe output with a RECORD
                                      line, flip arm .json): the stored block when the run had one, else rebuilt
  framepace.py onglass TRACE.json [--pid P ...] [--start EPOCH --end EPOCH]   pacing of an overview timeline
  framepace.py --selftest
"""
import json
import math
import os
import sys
from datetime import datetime

HIST_LE = (9, 18, 25, 35, 50, 100, 250)
HITCH_MS = (50, 100)


def wq(pts, q):
    """Weighted nearest-rank quantile of [(value, weight)]; None when empty."""
    pts = sorted(p for p in pts if p[1] > 0)
    tot = sum(w for _, w in pts)
    if not tot:
        return None
    rank, acc = max(1, math.ceil(q * tot)), 0
    for v, w in pts:
        acc += w
        if acc >= rank:
            return v
    return pts[-1][0]


def rebuild(intervals):
    """[(frame_ms, frames)] from [{"n", "mean", "p99"?, "max"?, "min"?}] (see the module doc)."""
    out = []
    for iv in intervals:
        n, mean = int(round(iv.get("n") or 0)), iv.get("mean")
        if n <= 0 or not mean or mean <= 0:
            continue
        mx, p99 = iv.get("max"), iv.get("p99")
        if n == 1:
            out.append((mx if mx else mean, 1))
            continue
        tot, used = n * mean, 0
        if mx and mx > mean:
            out.append((mx, 1))
            tot, used = tot - mx, 1
        k = max(1, math.ceil(n / 100))
        if p99 and p99 > mean and k > 1 and used:
            out.append((p99, k - 1))
            tot, used = tot - p99 * (k - 1), used + k - 1
        rest = n - used
        m = tot / rest
        lo = iv.get("min") or 0.0
        m = min(max(m, lo, 0.0), mean)
        out.append((m, rest))
    return out


def bucket_of(hist, le, q):
    """(lower, upper) ms of the bucket holding rank ceil(q * N) of a histogram (counts per bucket, le bounds)."""
    tot = sum(hist)
    if not tot:
        return None
    rank, acc = max(1, math.ceil(q * tot)), 0
    for i, c in enumerate(hist):
        acc += c
        if acc >= rank:
            return (le[i - 1] if i else 0.0, le[i] if i < len(le) else math.inf)
    return None


def pacing(intervals, source, hist=None, le=HIST_LE, seconds=None):
    """The pacing block of a run segment. hist: frame counts per bucket over the same segment (or None)."""
    pts = rebuild(intervals)
    frames = sum(w for _, w in pts)
    if not frames:
        return None
    secs = seconds if seconds else sum(v * w for v, w in pts) / 1000.0
    out = {"source": source, "frames": frames, "seconds": round(secs, 1),
           "fps_avg": round(frames / secs, 2) if secs else None, "method": "seconds" if source == "seconds" else "rebuilt"}
    exact = bool(hist) and abs(sum(hist) - frames) <= max(2, frames * 0.02)
    for name, q in (("p50_ms", 0.50), ("p95_ms", 0.95), ("p99_ms", 0.99)):
        v = wq(pts, q)
        if exact:
            b = bucket_of(hist, le, q)
            if b:
                v = min(max(v, b[0]), b[1] if b[1] != math.inf else v)
        out[name] = round(v, 2)
    out["low1_fps"] = round(1000.0 / out["p99_ms"], 1) if out["p99_ms"] else None
    for t in HITCH_MS:
        if exact:
            out["over%d" % t] = sum(c for i, c in enumerate(hist) if i and le[i - 1] >= t)
        else:
            out["over%d" % t] = sum(w for v, w in pts if v > t)
        out["over%d_per_min" % t] = round(out["over%d" % t] * 60 / secs, 2) if secs else None
    out["hitches_exact"] = exact
    return out


def line(p):
    """One short text for verdict lines; "pacing n/a" without a block."""
    if not p:
        return "pacing n/a"
    ap = "~" if p.get("method") == "seconds" else ""
    ge = "" if p.get("hitches_exact") else "~"
    return ("frame ms p50 %s%s p95 %s%s p99 %s%s, 1%% low %s%s FPS, >50 ms %s%s (%s/min), >100 ms %s%s [%s]" % (
        ap, p.get("p50_ms"), ap, p.get("p95_ms"), ap, p.get("p99_ms"), ap, p.get("low1_fps"), ge, p.get("over50"),
        p.get("over50_per_min"), ge, p.get("over100"), p.get("source")))


# ---------------------------------------------------------------- presenter (vmmate frame_stats rows)

def in_window(t0, t1, t_from=None, t_to=None):
    """An interval [t0, t1] belongs to the window (t_from, t_to] when its midpoint does: an interval that straddles
    an edge counts once, on the side holding most of it."""
    m = (t0 + t1) / 2.0
    return (t_from is None or m > t_from) and (t_to is None or m <= t_to)


def fs_intervals(rows, t_from=None, t_to=None):
    """Intervals from games-v1 rows ({"t", "fs": {fps, p99, max, presents, hitches}}) or compact rows
    [t, presents, fps, p99, max]: n = presents since the previous row, mean = 1000 / fps of the last second."""
    out, prev, prev_t = [], None, None
    for r in rows:
        if isinstance(r, (list, tuple)):
            t, presents, fps, p99, mx = (list(r) + [None] * 5)[:5]
        else:
            fs = r.get("fs") if isinstance(r.get("fs"), dict) else None
            if not fs:
                continue
            t, presents, fps, p99, mx = r.get("t"), fs.get("presents"), fs.get("fps"), fs.get("p99"), fs.get("max")
        if presents is None:
            continue
        if prev is not None and in_window(prev_t, t, t_from, t_to):
            n = presents - prev
            if n > 0 and fps:
                out.append({"t": t, "n": n, "mean": 1000.0 / fps, "p99": p99, "max": mx})
        prev, prev_t = presents, t
    return out


def hist_delta(rows, t_from=None, t_to=None):
    """(counts, le) of the cumulative frame_stats histogram over the same row pairs fs_intervals keeps, or (None, le)."""
    hs = [(r.get("t"), r["fs"]["hitches"]) for r in rows if isinstance(r, dict) and isinstance(r.get("fs"), dict)
          and isinstance(r["fs"].get("hitches"), dict) and r["fs"]["hitches"].get("hist")]
    pairs = [(a, b) for (ta, a), (tb, b) in zip(hs, hs[1:]) if in_window(ta, tb, t_from, t_to)]
    if not pairs:
        return None, HIST_LE
    a, b = pairs[0][0], pairs[-1][1]
    le = tuple(b.get("hist_ms_le") or HIST_LE)
    hb = list(b["hist"])
    ha = list(a["hist"]) if len(a.get("hist") or []) == len(hb) else [0] * len(hb)
    return [max(0, x - y) for x, y in zip(hb, ha)], le


def presenter(rows, t_from=None, t_to=None):
    iv = fs_intervals(rows, t_from, t_to)
    if not iv:
        return None
    h, le = hist_delta(rows, t_from, t_to)
    return pacing(iv, "presenter", h, le)


def compact_rows(rows):
    """games-v1 rows -> [t, presents, fps, p99, max] (the record keeps these; about 30 bytes a second)."""
    out = []
    for r in rows:
        fs = r.get("fs") if isinstance(r.get("fs"), dict) else None
        if fs and fs.get("presents") is not None:
            out.append([r.get("t"), fs.get("presents"), fs.get("fps"), fs.get("p99"), fs.get("max")])
    return out


def per_minute(rows, clock_rows=None, t_wall0=None, warmup_s=0, minute=60):
    """Sustained runs: per minute of the segment, presenter FPS (frames / seconds), p99 frame ms, frames over 50 ms and
    the highest thermal pressure (ioreport-freq rows, wall clock t; t_wall0 = the wall time of row t 0)."""
    iv = fs_intervals(rows)
    out = []
    if not iv:
        return out
    end = max(x["t"] for x in iv)
    m = 0
    while warmup_s + m * minute < end:
        a, b = warmup_s + m * minute, warmup_s + (m + 1) * minute
        sub = [x for x in iv if a < x["t"] <= b]
        p = pacing(sub, "presenter") if sub else None
        tp = None
        if clock_rows and t_wall0 is not None:
            th = [c.get("thermal_pressure") for c in clock_rows
                  if c.get("thermal_pressure") is not None and t_wall0 + a <= c.get("t", 0) <= t_wall0 + b]
            tp = max(th) if th else None
        out.append({"minute": m + 1, "fps": p and p["fps_avg"], "p99_ms": p and p["p99_ms"],
                    "over50": p and p["over50"], "thermal_max": tp})
        m += 1
    return out


def minute_line(mins):
    return " | ".join("m%d %s FPS p99 %s th%s" % (x["minute"], x["fps"], x["p99_ms"], x["thermal_max"]) for x in mins)


# ---------------------------------------------------------------- on-glass (metalperftrace)

# the runtimes' own processes: Wine and CrossOver (wine, wineloader, wine64-preloader, wineserver, CrossOver) and
# the vmmate controller and presenter (vmmate)
RUNTIME_PROC = ("wine", "CrossOver", "vmmate")
SKIP_PROC = ("WindowServer", "Capy", "Finder", "Dock", "loginwindow", "Terminal", "Code", "Safari", "Google Chrome")


def _epoch(s):
    try:
        return datetime.strptime(s.replace("Z", "+0000"), "%Y-%m-%dT%H:%M:%S.%f%z").timestamp()
    except (ValueError, AttributeError):
        return None


def onglass(overview, pids=None, start=None, end=None, procs=None):
    """Pacing of the busiest layer (most on-glass frames inside [start, end] epoch s, by interval midpoint) of an
    overview list (with --json-include-timeline), among pids, else among processes whose name starts with one of procs,
    else every process but the Mac's own apps. The block names the process, pid, layer size and the timeline's
    interval length."""
    best_ = None
    for s in overview if isinstance(overview, list) else []:
        name = str(s.get("Process", ""))
        if pids and s.get("PID") not in pids:
            continue
        if not pids and procs and not name.startswith(tuple(procs)):
            continue
        if not pids and not procs and name.startswith(SKIP_PROC):
            continue
        for L in s.get("Layers") or []:
            iv = []
            for e in L.get("Stats Timeline") or []:
                t0, t1 = _epoch(e.get("Start Date")), _epoch(e.get("End Date"))
                if t0 is None or t1 is None or not in_window(t0, t1, start, end):
                    continue
                g = e.get("Frame-On-Glass Interval Stats") or {}
                if g.get("Count"):
                    iv.append({"t": t0, "dur": (t1 - t0), "n": g["Count"], "mean": g.get("Average (ms)"),
                               "max": g.get("Max (ms)"), "min": g.get("Min (ms)")})
            n = sum(x["n"] for x in iv)
            if n and (best_ is None or n > best_[0]):
                cfg = (L.get("Configuration Timeline") or [{}])[-1]
                best_ = (n, iv, s, cfg)
    if not best_:
        return None
    n, iv, s, cfg = best_
    secs = sum(x["dur"] for x in iv)
    p = pacing(iv, "onglass", seconds=secs or None)
    if p:
        p.update(process=s.get("Process"), pid=s.get("PID"), layer=[cfg.get("Width (pixels)"), cfg.get("Height (pixels)")],
                 first_t=round(min(x["t"] for x in iv), 3),
                 interval_s=round(secs / len(iv), 3), intervals=len(iv), single_frame_intervals=all(x["n"] == 1 for x in iv))
    return p


# ---------------------------------------------------------------- records

def record_of(path):
    """Records in a file: raw .jsonl rows, or the RECORD line (else every one-line JSON object) of probe output."""
    text = open(path, errors="replace").read()
    recs = [json.loads(ln[7:]) for ln in text.splitlines() if ln.startswith("RECORD ")]
    if recs:
        return recs
    out = []
    for ln in text.splitlines():
        ln = ln.strip()
        if ln.startswith("{") and ln.endswith("}"):
            try:
                out.append(json.loads(ln))
            except ValueError:
                pass
    return out


def from_record(rec):
    """{"presenter", "onglass", "seconds"}: the stored blocks of a new record, else rebuilt from what an old one kept."""
    out = {}
    if rec.get("pacing"):
        out["presenter"] = rec["pacing"]
    elif rec.get("frame_rows"):
        out["presenter"] = presenter(rec["frame_rows"], t_from=rec.get("warmup_s") or 0)
    if rec.get("pacing_onglass"):
        out["onglass"] = rec["pacing_onglass"]
    if not out:
        fps = [x for x in rec.get("fps_samples") or [] if x]
        if fps:
            out["seconds"] = pacing([{"n": f, "mean": 1000.0 / f} for f in fps], "seconds", seconds=len(fps))
    return {k: v for k, v in out.items() if v}


def best(blocks):
    """The block a verdict uses: on-glass, else presenter, else seconds."""
    for k in ("onglass", "presenter", "seconds"):
        if blocks.get(k):
            return blocks[k]
    return None


def cmd_show(paths):
    for p in paths:
        for i, rec in enumerate(record_of(p)):
            b = from_record(rec)
            la = rec.get("launch") if isinstance(rec.get("launch"), dict) else {}
            tag = "%s %s %s" % (rec.get("game", "?"), rec.get("runtime", "?"), la.get("cache", ""))
            print("%s#%d %s: FPS median %s; first present %s s; %s" % (
                os.path.basename(p), i, tag.strip(), (rec.get("fps") or {}).get("median"), rec.get("first_present_s"),
                "; ".join(line(v) for v in b.values()) or "pacing n/a"))
    return 0


# ---------------------------------------------------------------- selftest

def selftest():
    # steady 60 FPS for 10 s: every percentile 16.67, no hitch
    iv = [{"n": 60, "mean": 1000 / 60, "p99": 1000 / 60, "max": 1000 / 60}] * 10
    p = pacing(iv, "presenter")
    assert p["frames"] == 600 and abs(p["p50_ms"] - 16.67) < 0.01 and abs(p["p99_ms"] - 16.67) < 0.01, p
    assert p["over50"] == 0 and p["low1_fps"] == 60.0, p
    # one 120 ms hitch per second at 60 FPS: the max frame per second lands above p99 (10 of 600 frames = 1.7 %)
    iv = [{"n": 60, "mean": 1000 / 60, "p99": 120, "max": 120}] * 10
    p = pacing(iv, "presenter")
    assert p["p99_ms"] == 120 and p["over100"] == 10 and p["over50"] == 10 and p["p50_ms"] < 16.67, p
    assert not p["hitches_exact"], p
    # the same seconds with a histogram over the segment: hitch counts come from it, exactly
    p = pacing(iv, "presenter", [0, 590, 0, 0, 0, 0, 10, 0])
    assert p["hitches_exact"] and p["over50"] == 10 and p["over100"] == 10, p
    assert 9 <= p["p50_ms"] <= 18, p  # clamped into the bucket that holds the median
    # a histogram whose p99 falls in (35, 50] pulls a low rebuilt p99 up to 35
    p = pacing([{"n": 100, "mean": 20.0, "max": 21.0}], "presenter", [0, 0, 98, 0, 2, 0, 0, 0])
    assert p["p99_ms"] == 35, p
    # seconds-only records: marked approximate in the line
    p = pacing([{"n": f, "mean": 1000.0 / f} for f in (30, 60, 60, 60)], "seconds", seconds=4)
    assert p["method"] == "seconds" and line(p).startswith("frame ms p50 ~"), line(p)
    # games-v1 rows: presents deltas, the segment window and the histogram delta
    rows = []
    for t in range(0, 21):
        h = {"hist": [0, 60 * t, 0, 0, 0, 0, t // 10, 0], "hist_ms_le": list(HIST_LE)}
        rows.append({"t": float(t), "fs": {"fps": 60.0, "p99": 17.0, "max": 120.0 if t % 10 == 0 else 17.0,
                                           "presents": 60 * t, "hitches": h}})
    p = presenter(rows, t_from=5)
    assert p["frames"] == 15 * 60 and p["over100"] == 2 and p["hitches_exact"], p  # the hitches at t 10 and 20
    assert fs_intervals(compact_rows(rows), 5) == fs_intervals(rows, 5)
    mins = per_minute([{"t": float(t), "fs": {"fps": 50.0, "p99": 25.0, "max": 30.0, "presents": 50 * t}}
                       for t in range(0, 181)], [{"t": 1000.0 + t, "thermal_pressure": 0 if t < 120 else 2}
                                                 for t in range(0, 181)], 1000.0)
    assert [m["minute"] for m in mins] == [1, 2, 3] and [m["thermal_max"] for m in mins] == [0, 2, 2], mins
    # on-glass: the busiest layer of the given pid, inside the window
    ov = [{"Process": "WindowServer", "PID": 1, "Layers": []},
          {"Process": "wine64-preloader", "PID": 7, "Layers": [{
              "Configuration Timeline": [{"Width (pixels)": 1920, "Height (pixels)": 1080}],
              "Stats Timeline": [{"Start Date": "2026-11-16T15:00:%02d.000Z" % s,
                                  "End Date": "2026-11-16T15:00:%02d.000Z" % (s + 1),
                                  "Frame-On-Glass Interval Stats": {"Count": 30, "Average (ms)": 33.3,
                                                                    "Max (ms)": 60.0 if s == 3 else 34.0,
                                                                    "Min (ms)": 30.0}} for s in range(10)]}]}]
    p = onglass(ov, pids={7})
    assert p and p["frames"] == 300 and p["over50"] == 1 and p["layer"] == [1920, 1080], p
    assert p["process"] == "wine64-preloader" and p["seconds"] == 10.0, p
    t5 = _epoch("2026-11-16T15:00:05.000Z")
    assert onglass(ov, start=t5)["frames"] == 150  # [4,5] only touches the window: out
    assert onglass(ov, start=t5 - 0.6, end=t5 + 1.6)["frames"] == 90  # [4,5] [5,6] [6,7] in by midpoint, [7,8] out
    assert onglass(ov, procs=RUNTIME_PROC)["pid"] == 7 and onglass(ov, procs=("vmmate",)) is None
    ov2 = [{"Process": "Google Chrome Helper", "PID": 9, "Layers": ov[1]["Layers"]}]
    assert onglass(ov2, pids={7}) is None and onglass(ov2, procs=RUNTIME_PROC) is None
    rows = [{"t": float(t), "fs": {"presents": 60 * t, "fps": 60.0, "p99": 17.0, "max": 17.0,
                                   "hitches": {"hist": [0, 60 * t] + [0] * (len(HIST_LE) - 2)}}} for t in range(11)]
    p = presenter(rows, t_from=4.4, t_to=8.4)  # rows end at 5..8: [4,5] [5,6] [6,7] [7,8] by midpoint
    assert p["frames"] == 240 and p["hitches_exact"], p
    assert not pacing([{"n": 100, "mean": 16.7}], "presenter", [0, 60] + [0] * (len(HIST_LE) - 2))["hitches_exact"]
    assert from_record({"fps_samples": [60, 60]})["seconds"]["frames"] == 120
    print("framepace selftest ok")
    return 0


def main(argv):
    if argv[:1] == ["--selftest"]:
        return selftest()
    if argv[:1] == ["show"] and argv[1:]:
        return cmd_show(argv[1:])
    if argv[:1] == ["onglass"] and argv[1:]:
        ov = json.load(open(argv[1]))
        pids, start, end, rest = set(), None, None, argv[2:]
        while len(rest) >= 2:
            k, v, rest = rest[0], rest[1], rest[2:]
            if k == "--pid":
                pids.add(int(v))
            elif k == "--start":
                start = float(v)
            elif k == "--end":
                end = float(v)
        p = onglass(ov, pids or None, start, end)
        print(json.dumps(p))
        print(line(p))
        return 0 if p else 1
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
