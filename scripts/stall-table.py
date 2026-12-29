#!/usr/bin/env python3 -I
"""Stall table (BET-STALL, docs/designs/bet-stall.md): one row per title from counters-only takes
(VMMATE_BOUNDARY_STATS=1 engine logs), the frame-path waits in ms per frame, and which wait classes the
hitch-sized single waits (>= 25 ms, bstats version 5) came from.

  stall-table.py [--marker TEXT] <label>=<engine.log> [<label>=<engine.log> ...]
  stall-table.py selftest

Reads the game process boundary-stats.py picks (the presenting one, its GPU host joined). With --marker, only
the seconds after the start-proof line (boundary-stats.py's scene phase). Columns: fps; rb = synchronous
readbacks per frame and fw_rb their wait; xsync = executor syncs (late wake in brackets); mapdyn = dynamic
DISCARD waits; lock = device lock waits; present = the frame-latency wait; pwq = the executor's present-queue
wait; d12q = the D3D12 queue thread waits (qdrain + present_room + settle); ring = full gpucmd ring; pso =
pipeline builds on the executor; srv = wineserver pipe requests. Missing keys (an older engine) read as 0 and
print '-'. Last column: waits >= 25 ms per 1000 frames by class, most first.

A second table (when the logs carry the executor's always-on `cold-compile:` and `startup:` lines, main since
PLA3) gives each title's compile lead time: of the shaders the executor needed (first need of
their library, at the first draw or dispatch that used them), how many were created < 10, < 50, < 100, < 250,
< 1000 or >= 1000 ms before that need, the share with >= 100 ms (what a create-time compile can hide), and the
cache state: libraries served by Metal's cache (libs_fast of libs) and translations from the disk cache. Those
lines carry no pid: the table reads them in the part of the log around the process the first table selected
('(whole log)' when the log has no boundary lines). Their counts are cumulative, so it covers the whole process
and ignores --marker.
"""

import importlib.util
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
_sp = importlib.util.spec_from_file_location("boundary_stats", os.path.join(HERE, "boundary-stats.py"))
bs = importlib.util.module_from_spec(_sp)
_sp.loader.exec_module(bs)

COLS = (
    ("rb", ("rb",), False),
    ("fw_rb", ("fw_rb_us",), True),
    ("xsync", ("exec_sync_us",), True),
    ("mapdyn", ("fw_mapdyn_us",), True),
    ("lock", ("lock_wait_us",), True),
    ("present", ("fw_present_us",), True),
    ("pwq", ("pw_queue_us",), True),
    ("d12q", ("qdrain_us", "pw_d12q_us", "qsettle_us"), True),
    ("ring", ("ring_full_us",), True),
    ("pso", ("pso_build_us",), True),
    ("srv", ("srv_pipe_us",), True),
)


def row(label, s):
    pf = s["per_frame"] or {}
    secs = s["seconds"]
    fps = s["per_s"].get("present", 0)
    cells = [label, "%.1f" % fps]
    for _, keys, ms in COLS:
        if not any(k in pf for k in keys):
            cells.append("-")
            continue
        v = sum(pf.get(k, 0) for k in keys)
        cells.append("%.2f" % (v / 1000) if ms else "%.2f" % v)
    if "exec_sync_late_us" in pf and pf.get("exec_sync_us", 0):
        cells[4] += " (%.2f)" % (pf["exec_sync_late_us"] / 1000)
    long = sorted(((pf.get("wait25_" + c, 0) * 1000, c) for c in bs.LONG_CLASSES), reverse=True)
    long = ["%s %.1f" % (c, n) for n, c in long if n > 0][:4]
    has = any(("wait25_" + c) in pf for c in bs.LONG_CLASSES)
    cells.append(", ".join(long) if long else ("0" if has else "-"))
    return "| " + " | ".join(cells) + " |", secs


def table(items, marker=None):
    head = ["title", "fps"] + [c[0] for c in COLS] + ["waits >= 25 ms per 1000 frames"]
    out = ["| " + " | ".join(head) + " |", "|" + "---|" * len(head)]
    for label, path in items:
        s = bs.summarize([path], marker=marker)
        if s is None:
            out.append("| %s | no boundary lines |" % label)
            continue
        if marker and "phases" in s and s["phases"].get("scene"):
            s = s["phases"]["scene"]
        out.append(row(label, s)[0])
    return "\n".join(out)


LEAD_EDGES = ("<10", "<50", "<100", "<250", "<1000", ">=1000")


def kv(line):
    return dict(w.split("=", 1) for w in line.split() if "=" in w)


BOUNDARY_PID = re.compile(r"boundary: pid=(\d+)")


def own_range(lines, pids):
    """Line indexes [lo, hi) of the selected process's part of the log: from just after the last boundary line of
    another process before its first one, to its last one and on until another process's next boundary line. The
    cold-compile: and startup: lines carry no pid, so this is the closest the log ties them to a process. None:
    the whole log (no boundary lines, e.g. counters off)."""
    if not pids:
        return 0, len(lines)
    marks = [(i, int(m.group(1))) for i, l in enumerate(lines) for m in [BOUNDARY_PID.search(l)] if m]
    own = [i for i, p in marks if p in pids]
    if not own:
        return 0, len(lines)
    lo = max([i + 1 for i, p in marks if p not in pids and i < own[0]], default=0)
    hi = min([i for i, p in marks if p not in pids and i > own[-1]], default=len(lines))
    return lo, hi


def compile_lines(path, pids=None):
    """In the selected process's range (own_range): the cold-compile: line with the most needs (the latest of
    equals), and the last startup: line before it with a whole libs= value, which is that executor's."""
    with open(path, errors="replace") as f:
        lines = f.readlines()
    lo, hi = own_range(lines, pids)
    cold, at = None, None
    for i in range(lo, hi):
        line = lines[i]
        if "cold-compile: v" not in line:
            continue
        d = kv(line[line.index("cold-compile:"):])
        lead = [int(x) for x in d.get("lead", "").split("/") if x.isdigit()]
        if len(lead) != len(LEAD_EDGES):
            continue
        d["lead"] = lead
        if cold is None or sum(lead) >= sum(cold["lead"]):
            cold, at = d, i
    start = None
    if cold is not None:
        for i in range(at - 1, lo - 1, -1):
            if "startup: v" in lines[i]:
                d = kv(lines[i][lines[i].index("startup:"):])
                if d.get("libs", "").isdigit():
                    start = d
                    break
    return cold, start


def compile_row(label, path, pids=None):
    cold, start = compile_lines(path, pids)
    if cold is None:
        return None
    lead = cold["lead"]
    n = sum(lead)
    far = sum(lead[3:])
    cells = [label if pids else label + " (whole log)", str(n), " / ".join(str(v) for v in lead),
             "%.0f %%" % (100.0 * far / n) if n else "-"]
    if start:
        cells.append("%s of %s" % (start.get("libs_fast", "-"), start["libs"]))
        cells.append("%s / %s" % (start.get("xlate_cache_hits", "-"), start.get("xlate_cache_misses", "-")))
    else:
        cells += ["-", "-"]
    return "| " + " | ".join(cells) + " |"


def compile_table(items):
    rows = []
    for label, path in items:
        s = bs.summarize([path])
        pids = {s["pid"], *s.get("hosts", [])} if s else None
        r = compile_row(label, path, pids)
        if r:
            rows.append(r)
    if not rows:
        return ""
    head = ["title", "needs", "lead ms " + " / ".join(LEAD_EDGES), "lead >= 100 ms", "libs_fast", "xlate cache hits / misses"]
    return "\n".join(["| " + " | ".join(head) + " |", "|" + "---|" * len(head)] + rows)


def selftest():
    log = "\n".join([
        "boundary: pid=9 wpid=4 s=1 t=1 present=50 rb=100 fw_rb_us=500000 exec_sync_us=0 fw_present_us=100000 "
        "pw_queue_us=0 qdrain_us=1000 pw_d12q_us=1000 ring_full_us=0 pso_build_us=60000 wait25_compile=2 "
        "wait25_fw_rb=5 exec_sync_late_us=0",
        "boundary: pid=9 wpid=4 s=2 t=2 present=50 rb=100 fw_rb_us=500000 fw_present_us=100000"])
    import tempfile
    with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as f:
        f.write(log)
    try:
        t = table([("demo", f.name)])
    finally:
        os.unlink(f.name)
    lines = t.splitlines()
    assert lines[0].startswith("| title | fps | rb | fw_rb |"), lines[0]
    cells = [c.strip() for c in lines[2].strip("|").split("|")]
    assert cells[:4] == ["demo", "50.0", "2.00", "10.00"], cells
    assert cells[7] == "2.00" and cells[9] == "0.02" and cells[11] == "0.60" and cells[12] == "-", cells
    assert cells[13] == "fw_rb 50.0, compile 20.0", cells
    clog = "\n".join([
        "vmmate-gpu: startup: v1 why=quiet t=9.0 presents=5 libs=40 libs_fast=30 exec_libs=1 xlate_cache_hits=35 "
        "xlate_cache_misses=5 mode=startup",
        "vmmate-gpu: cold-compile: v1 why=quiet libs=40 lead=1/2/3/4/5/5 mode=off",
        "vmmate-gpu: cold-compile: v1 why=tick libs=60 lead=10/2/3/4/5/6 mode=off",
        "vmmate-gpu: cold-compile: v1 why=tick libs=1 lead=1/0/0/0/0/0 mode=off"])
    with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as f:
        f.write(clog)
    try:
        c = compile_table([("demo", f.name)]).splitlines()
    finally:
        os.unlink(f.name)
    cc = [x.strip() for x in c[2].strip("|").split("|")]
    assert cc == ["demo (whole log)", "30", "10 / 2 / 3 / 4 / 5 / 6", "50 %", "30 of 40", "35 / 5"], cc
    assert compile_row("none", os.devnull) is None
    # two processes, several startup lines, a truncated libs= and a malformed lead=: the game's own lines only
    mlog = "\n".join([
        "vmmate-gpu: startup: v1 why=quiet libs=500 libs_fast=500 xlate_cache_hits=1 xlate_cache_misses=0",
        "vmmate-gpu: cold-compile: v1 why=tick libs=500 lead=900/0/0/0/0/0",
        "boundary: pid=5 wpid=0 s=1 t=1 present=0 unix=1",
        "vmmate-gpu: startup: v1 why=quiet libs=8 libs_fast=2 xlate_cache_hits=3 xlate_cache_misses=4",
        "vmmate-gpu: startup: v1 why=drop libs=",
        "boundary: pid=9 wpid=4 s=1 t=1 present=50 rb=1",
        "vmmate-gpu: cold-compile: v1 why=tick libs=8 lead=1/1/1/1/1/x",
        "vmmate-gpu: cold-compile: v1 why=tick libs=8 lead=2/0/0/1/1/4",
        "boundary: pid=9 wpid=4 s=2 t=2 present=50 rb=1",
        "boundary: pid=5 wpid=0 s=2 t=2 present=0 unix=1",
        "vmmate-gpu: cold-compile: v1 why=drop libs=900 lead=0/0/0/0/0/900"])
    with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as f:
        f.write(mlog)
    try:
        m = compile_table([("game", f.name)]).splitlines()
    finally:
        os.unlink(f.name)
    mc = [x.strip() for x in m[2].strip("|").split("|")]
    assert mc == ["game", "8", "2 / 0 / 0 / 1 / 1 / 4", "75 %", "2 of 8", "3 / 4"], mc
    old = row("old", {"per_frame": {"rb": 1}, "per_s": {"present": 10}, "seconds": 1})[0]
    assert old.endswith("| - |") and "| 1.00 |" in old, old
    print("stall-table selftest ok")


def main(argv):
    if argv[:1] == ["selftest"]:
        return selftest()
    marker = None
    if argv[:1] == ["--marker"] and len(argv) > 1:
        marker, argv = argv[1], argv[2:]
    items = [a.split("=", 1) for a in argv if "=" in a]
    if not items:
        print(__doc__)
        return 2
    print(table(items, marker))
    c = compile_table(items)
    if c:
        print()
        print(c)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]) or 0)
