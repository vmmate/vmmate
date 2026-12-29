#!/usr/bin/env python3 -I
"""gpu-pass-times: per-frame GPU time per pass and per shader from an engine log written with
VMMATE_GPU_PASS_TIMES=1 (docs/designs/gpu-pass-times.md).

The executor prints, once a second, "passtime: sec=..." (totals for that second), then the top passes
("passtime: pass rank=...") and shaders ("passtime: shader rank=..."). This joins the seconds of a run:
pass and shader times summed over the run (a pass or shader outside a second's top N adds nothing that
second, so totals are lower bounds), divided by the run's frames when the frame rate is known
(--fps, or the "vmmate-gpu tbdr ... (N/s)" lines VMMATE_GPU_STATS writes into the same log).

  scripts/gpu-pass-times.py LOG [--skip 5] [--fps 60] [--top 15] [--json]
  scripts/gpu-pass-times.py --selftest

The coverage line is the M-PT1 bar: busy (the union of the sampled passes' GPU spans) against the command
buffers' own GPU time. busy above cb by more than 2 % means the tick calibration is wrong; busy far
below cb means encoders got no slots (dropped=) or work ran outside encoders; empty= counts encoders
with no GPU work (they write no timestamp; not an error).
"""

import argparse
import json
import math
import re
import sys

# Control characters and ANSI escape sequences: the app shares the engine log's stderr, so a line can be
# forged or carry terminal codes; nothing from the log is printed unchecked.
ESCAPES = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[@-_]|[\x00-\x08\x0b-\x1f\x7f-\x9f]")
# What each printed value may look like; anything else prints as "?".
SHAPES = {
    "key": re.compile(r"[0-9a-f]{16}"),
    "hash": re.compile(r"[0-9a-f]{16}"),
    "kind": re.compile(r"[RCB]"),
    "stage": re.compile(r"ps|cs"),
    "size": re.compile(r"\d{1,6}x\d{1,6}"),
    "fmt": re.compile(r"\d{1,4}"),
    "atts": re.compile(r"\d{1,3}"),
    "shaders": re.compile(r"-|[0-9a-f]{16}(,[0-9a-f]{16}){0,7}"),
}
TBDR = re.compile(r"vmmate-gpu tbdr [0-9.]+s: (\d+) frames \(([0-9.]+)/s\)")


def fields(line):
    out = {}
    for tok in line.split():
        if "=" in tok:
            k, _, v = tok.partition("=")
            shape = SHAPES.get(k)
            out[k] = v if shape is None or shape.fullmatch(v) else "?"
    return out


def num(v, default=0.0):
    try:
        f = float(v)
    except (TypeError, ValueError):
        return default
    return f if math.isfinite(f) else default


def parse(lines, skip=0):
    """Seconds of passtime results (the first skip seconds dropped: compiles and loading) and the
    frame rates the tbdr lines report after those seconds (the same window)."""
    seconds, fps = [], []
    cur = None
    for raw in lines:
        raw = ESCAPES.sub("", raw)
        if raw.startswith("passtime: "):
            line = raw
            if line.startswith("passtime: sec="):
                cur = {"head": fields(line), "passes": [], "shaders": []}
                seconds.append(cur)
            elif line.startswith("passtime: pass ") and cur is not None:
                cur["passes"].append(fields(line))
            elif line.startswith("passtime: shader ") and cur is not None:
                cur["shaders"].append(fields(line))
            continue
        m = TBDR.search(raw)
        if m and len(seconds) > skip:
            fps.append(num(m.group(2)))
    return seconds[skip:], fps


def summarize(seconds, fps=None, top=15):
    secs = sum(num(s["head"].get("sec")) for s in seconds)
    tot = {k: sum(num(s["head"].get(k)) for s in seconds) for k in ("cb_ms", "busy_ms", "span_ms")}
    counts = {k: sum(int(num(s["head"].get(k))) for s in seconds) for k in ("cbs", "passes", "empty", "dropped")}
    frames = fps * secs if fps else None
    passes, shaders = {}, {}
    for s in seconds:
        for p in s["passes"]:
            key = p.get("key", "?")
            e = passes.setdefault(key, {"key": key, "kind": p.get("kind"), "size": p.get("size"), "fmt": p.get("fmt"),
                                        "atts": p.get("atts"), "shaders": p.get("shaders"), "n": 0, "ms": 0.0,
                                        "vs_ms": 0.0, "fs_ms": 0.0, "work_ms": 0.0, "seconds": 0,
                                        "other": p.get("other") == "1"})
            e["n"] += int(num(p.get("n")))
            for k in ("ms", "vs_ms", "fs_ms"):
                e[k] += num(p.get(k))
            # the pass's own work (ST-1): vertex + fragment stage time of a render pass, the span of
            # compute and blit; ms is the wall span, which also holds time spent waiting on other passes
            # (logs from before work_ms existed get the same value from vs_ms and fs_ms)
            work = num(p.get("vs_ms")) + num(p.get("fs_ms")) if p.get("kind") == "R" else num(p.get("ms"))
            e["work_ms"] += num(p.get("work_ms")) if "work_ms" in p else work
            e["seconds"] += 1
        for h in s["shaders"]:
            key = h.get("hash", "?")
            e = shaders.setdefault(key, {"hash": key, "stage": h.get("stage"), "ms": 0.0, "passes": 0, "shared": False,
                                         "seconds": 0})
            e["ms"] += num(h.get("ms"))
            e["passes"] += int(num(h.get("passes")))
            e["shared"] |= h.get("shared") == "1"
            e["seconds"] += 1
    per = (lambda ms: ms / frames) if frames else (lambda ms: ms / secs if secs else 0.0)
    unit = "ms/frame" if frames else "ms/s"
    rank = lambda d, k: sorted(d.values(), key=lambda e: (-e[k], e.get("key", e.get("hash"))))[:top]
    for e in list(passes.values()) + list(shaders.values()):
        timed = e.get("work_ms", e["ms"])
        e["per"] = per(timed)
        e["span_per"] = per(e["ms"])
        e["share"] = timed / tot["busy_ms"] if tot["busy_ms"] else 0.0
    coverage = tot["busy_ms"] / tot["cb_ms"] if tot["cb_ms"] else 0.0
    return {
        "seconds": secs, "fps": fps, "frames": frames, "unit": unit, "totals": tot, "counts": counts,
        "coverage": coverage, "cb_per": per(tot["cb_ms"]), "busy_per": per(tot["busy_ms"]),
        "passes": rank(passes, "work_ms"), "shaders": rank(shaders, "ms"),
    }


def render(r):
    out = []
    c = r["counts"]
    out.append(f"{r['seconds']:.0f} s, {c['cbs']} command buffers, {c['passes']} sampled passes, "
               f"{c['empty']} empty, {c['dropped']} dropped" + (f", {r['fps']:.1f} FPS" if r["fps"] else ""))
    out.append(f"GPU: cb {r['cb_per']:.3f} {r['unit']}, busy {r['busy_per']:.3f} {r['unit']}, "
               f"coverage {100 * r['coverage']:.1f} % (M-PT1 bar: 90-102 %)")
    if c["cbs"] == 0:
        out.append("no passtime lines: was VMMATE_GPU_PASS_TIMES=1 set, and did the GPU run?")
    elif c["passes"] == 0:
        out.append("NO SAMPLES: the counters wrote nothing (the M-PT1 kill signal)")
    out.append("")
    out.append(f"passes rank by their own work (vs + fs; compute and blit: span); span includes waits on other passes")
    out.append(f"{'#':>2} {'kind':4} {'size':>10} {'fmt':>4} {'atts':>4} {r['unit']:>9} {'vs':>8} {'fs':>8} {'span':>8} {'share':>6}  shaders")
    for i, p in enumerate(r["passes"], 1):
        vs = p["vs_ms"] / p["ms"] * p["span_per"] if p["ms"] else 0.0
        fs = p["fs_ms"] / p["ms"] * p["span_per"] if p["ms"] else 0.0
        out.append(f"{i:>2} {p['kind'] or '?':4} {p['size'] or '-':>10} {p['fmt'] or '-':>4} {p['atts'] or '-':>4} "
                   f"{p['per']:9.3f} {vs:8.3f} {fs:8.3f} {p['span_per']:8.3f} {100 * p['share']:5.1f}%  "
                   f"{'other passes' if p['other'] else p['shaders']}")
    out.append("")
    out.append(f"{'#':>2} {'stage':5} {'hash':16} {r['unit']:>9} {'share':>6} {'passes':>7}  note")
    for i, s in enumerate(r["shaders"], 1):
        out.append(f"{i:>2} {s['stage'] or '?':5} {s['hash']:16} {s['per']:9.3f} {100 * s['share']:5.1f}% {s['passes']:7}  "
                   f"{'shared pass (split evenly)' if s['shared'] else ''}")
    out.append("")
    out.append("MSL of a shader: <hash>.metal of a VMMATE_GPU_DUMP_MSL=1 run (DXIL); DXBC: VMMATE_D3D_DUMP's <kind>-<hash>.dxbc")
    return "\n".join(out)


FAKE = """\
noise before
passtime: on (2048 samples per command buffer, pool 64)
passtime: sec=1.00 cbs=60 cb_ms=900.000 busy_ms=880.000 span_ms=950.000 passes=480 empty=0 dropped=0 ns_per_tick=1.0000
passtime: sec=1.00 cbs=120 cb_ms=600.000 busy_ms=590.000 span_ms=640.000 passes=960 empty=2 dropped=1 ns_per_tick=1.0000
passtime: pass rank=1 kind=R key=00000000000000aa n=120 ms=400.000 vs_ms=20.000 fs_ms=390.000 size=1920x1080 fmt=115 atts=3 shaders=0000000000000001
passtime: pass rank=2 kind=C key=00000000000000bb n=120 ms=100.000 vs_ms=0.000 fs_ms=0.000 size=0x0 fmt=0 atts=0 shaders=0000000000000002
passtime: shader rank=1 stage=ps hash=0000000000000001 ms=390.000 passes=120 shared=0
passtime: shader rank=2 stage=cs hash=0000000000000002 ms=100.000 passes=120 shared=1
vmmate-gpu tbdr 2.0s: 240 frames (120.0/s); per frame: passes 8.0 (merged 0.0), encoders 8.0 (clear-only 0.0)
passtime: sec=1.00 cbs=120 cb_ms=600.000 busy_ms=590.000 span_ms=640.000 passes=960 empty=0 dropped=0 ns_per_tick=1.0000
passtime: pass rank=1 kind=R key=00000000000000aa n=120 ms=410.000 vs_ms=20.000 fs_ms=400.000 size=1920x1080 fmt=115 atts=3 shaders=0000000000000001
passtime: shader rank=1 stage=ps hash=0000000000000001 ms=400.000 passes=120 shared=0
"""


def selftest():
    seconds, fps = parse(FAKE.splitlines(), skip=1)
    assert len(seconds) == 2 and fps == [120.0], (len(seconds), fps)
    r = summarize(seconds, fps=fps[0], top=5)
    assert r["frames"] == 240.0 and r["unit"] == "ms/frame"
    assert abs(r["totals"]["cb_ms"] - 1200.0) < 1e-9 and abs(r["coverage"] - 1180.0 / 1200.0) < 1e-12
    assert r["counts"] == {"cbs": 240, "passes": 1920, "empty": 2, "dropped": 1}, r["counts"]
    p = r["passes"]
    assert [x["key"] for x in p] == ["00000000000000aa", "00000000000000bb"]
    assert p[0]["n"] == 240 and abs(p[0]["ms"] - 810.0) < 1e-9 and abs(p[0]["per"] - 830.0 / 240) < 1e-12
    assert abs(p[0]["span_per"] - 810.0 / 240) < 1e-12 and abs(p[1]["work_ms"] - 100.0) < 1e-9
    # ST-1: a long span of waiting ranks below a shorter pass with more stage work
    waits = ["passtime: sec=1 cbs=1 cb_ms=10 busy_ms=10 span_ms=10 passes=2 empty=0 dropped=0",
             "passtime: pass rank=1 kind=R key=00000000000000c1 n=1 ms=8.000 vs_ms=0.500 fs_ms=0.500 work_ms=1.000 gap_ms=7.000",
             "passtime: pass rank=2 kind=R key=00000000000000c2 n=1 ms=5.000 vs_ms=1.000 fs_ms=4.000 work_ms=5.000 gap_ms=0.000"]
    assert [x["key"] for x in summarize(parse(waits)[0])["passes"]] == ["00000000000000c2", "00000000000000c1"]
    s = r["shaders"]
    assert [x["hash"] for x in s] == ["0000000000000001", "0000000000000002"] and s[1]["shared"] and s[1]["stage"] == "cs"
    text = render(r)
    assert "coverage 98.3 %" in text and "shared pass" in text and "ms/frame" in text, text
    # no frame rate: per second; no samples: the kill line
    r2 = summarize(parse(["passtime: sec=1.00 cbs=5 cb_ms=10.000 busy_ms=0.000 span_ms=0.000 passes=0 empty=9 dropped=0"])[0])
    assert r2["unit"] == "ms/s" and "NO SAMPLES" in render(r2)
    # an empty log
    r3 = summarize([])
    assert r3["coverage"] == 0.0 and r3["passes"] == [] and "no passtime lines" in render(r3)
    # a frame rate reported during the skipped seconds is not used
    early = ["vmmate-gpu tbdr 2.0s: 2 frames (1.0/s); per frame", FAKE.splitlines()[2]]
    assert parse(early + FAKE.splitlines()[3:], skip=1)[1] == [120.0]
    assert parse(early, skip=1)[1] == []
    # nan and inf counts read as 0
    assert summarize(parse(["passtime: sec=1 cbs=nan passes=inf empty=-inf"])[0])["counts"]["cbs"] == 0
    # escape codes are stripped, a prefix elsewhere in a line does not count, odd values print as "?"
    odd = parse(["\x1b[31mpasstime: sec=1 cbs=1 cb_ms=1 busy_ms=1 span_ms=1 passes=1 empty=0 dropped=0",
                 "passtime: pass rank=1 kind=R key=\x1b]0;evil\x07zz n=1 ms=1 size=1x1 shaders=\x1b[2J",
                 "app says passtime: sec=9 cbs=999"])[0]
    assert len(odd) == 1 and odd[0]["head"]["cbs"] == "1", odd
    assert odd[0]["passes"][0]["key"] == "?" and odd[0]["passes"][0]["shaders"] == "?", odd[0]["passes"]
    assert "\x1b" not in render(summarize(odd))
    # garbage values do not raise
    r4 = summarize(parse(["passtime: sec=x cbs=? cb_ms= busy_ms=1e400", "passtime: pass rank=1 ms=nan key=k"])[0])
    render(r4)
    print("gpu-pass-times selftest: ok")
    return 0


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("log", nargs="?")
    ap.add_argument("--skip", type=int, default=0, help="seconds dropped at the start (compiles, loading)")
    ap.add_argument("--fps", type=float, help="frame rate of the run (default: the log's tbdr lines, else per second)")
    ap.add_argument("--top", type=int, default=15)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args(argv)
    if a.selftest:
        return selftest()
    if not a.log:
        ap.error("a log file, or --selftest")
    with open(a.log, encoding="utf-8", errors="replace") as f:
        seconds, fps = parse(f, a.skip)
    rate = a.fps or (sum(fps) / len(fps) if fps else None)
    r = summarize(seconds, fps=rate, top=a.top)
    print(json.dumps(r, indent=1) if a.json else render(r))
    return 0 if r["counts"]["passes"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
