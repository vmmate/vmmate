#!/usr/bin/env python3 -I
"""Boundary counters (VMMATE_BOUNDARY_STATS=1): parse the 'boundary:' lines Wine processes write to
engine.log (format: docs/designs/boundary-counters.md "The line"; one line per second per process, every value
the delta over the last second) and report them per process: sums over a window, per second and per frame.

  boundary-stats.py [--start S] [--end S] [--start-t T] [--end-t T] [--marker TEXT] [--launch-t T] [--scene-t T]
                    [--json OUT] [--protocol server_protocol.h] <engine.log> [<present-<id>.err> ...]
  boundary-stats.py selftest

Flags: 'sync readbacks per frame' (rb/present > 0), 'fence wait outside present pacing > 1 ms per frame'
((fw_us - fw_present_us)/present > 1000), 'executor syncs in draws per frame' (exec_sync_draw/present > 0), 'executor
sync late wake > 0.5 ms per frame' (exec_sync_late_us/present > 500) and 'device lock waits > 0.1 ms per frame'
(lock_wait_us/present > 100). Garbage lines, unknown keys and missing keys (= 0) are tolerated, so lines of
either file version (2: 64 columns, 3: 128, docs/designs/stall-counters.md) read the same.

Version 3 also writes, at the exit of a process with readbacks, its top readback call sites (one line each):
  boundary-site: pid=.. wpid=.. rank=.. n=<count> us=<total wait> kb=<total bytes> site=<API call and resource>
read_sites(lines_or_paths) -> {pid: [{"rank", "n", "us", "kb", "site"}, ...]}; summarize() adds "sites" (the chosen
process's, [] when none) and the command line prints them under the table.

Version 4 (CEN1, docs/designs/boundary-counters.md "Version 4"): 24 more keys (lock_takes_d11, cb, enc, pso_build,
pso_build_us, xlate_inline, xlate_inline_us, wake, wake_us, place_calls, place_us, present_pread_kb, input_events,
input_lat_us, input_pumped, input_send_us, xt_exits, k3_waits, k3_sleeps, k3_sleep_us, jit_lock_waits,
jit_lock_wait_us, disp_lock_waits, disp_lock_wait_us), and after each boundary line with a counting thread
the critical-thread line:
  boundary-top: pid=.. wpid=.. s=.. rb=<tid>@<module>:<n>:<us>,... fw=<tid>@<module>:<n>:<us>,... kick=<tid>@<module>:<n>,...
                x64ec=<tid>@<module>:<n>,...
(up to 3 threads per key, most first, '-' for none; rb and fw rank by time; <module> nt, xt, disp, audio, d3d, present,
vk, helper or a number). read_tops(lines_or_paths, ...) -> {pid: {key: [{"tid", "mod", "n", "us"}, ...]}} sums each
thread over the window; summarize() adds "threads" (the chosen process's). The presenter (vmmate-present) and the
input pump write their own lines (present_pread_kb, input_*): the presenter's go to VMMATE_HOME/tmp/present-<id>.err,
so pass that file too; the pump's are in engine.log under its own pid.

CNT1 (the stall audit's missing counters, docs/designs/cnt1-stall-counters.md; same file version 4, the columns
appended in its free slots): dyn_wait_unsub, dyn_wait_sub (a D3D11 dynamic DISCARD that waited for a region whose last
use was not submitted yet, so the wait flushed mid-frame first, or was; the time stays in fw_mapdyn_us; a D3D9 Lock
DISCARD with every region in flight counts here too, its time in fw_d9lock_us). Flag:
'dynamic DISCARD waits behind unsubmitted work per frame' (dyn_wait_unsub/present > 0). fw_d9lock_us (D3D9 Lock waits:
Buffer9::lock and the dynamic buffer's DISCARD; a part of fw_us, which before CNT1 counted them in fw_other_us) and
q9_wait_us (Query9::get_data's bounded spin wait). Flags: 'D3D9 Lock waits' and 'D3D9 query waits' (> 0.5 ms per frame).

Version 5 (BET-STALL, docs/designs/bet-stall.md): ring_full, ring_full_us (gpucmd ring back-pressure; flag over 0.1 ms
per frame), fw_d12ev_us, qsettle_us (added to the D3D12 queue-wait flag), rb_d12_copy, and wait12_<class> /
wait25_<class>: single waits of at least 12 / 25 ms per wait class (LONG_CLASSES). Flags: 'waits >= 25 ms per 1000
frames' and 'waits >= 12 ms per 1000 frames', classes ranked, so a hitch count can be traced to its stall.
rb_d12_ind, rb_d12_pred, rb_d12_tex: rb_d12 by origin (ExecuteIndirect count and arguments, SetPredication on a buffer
the Execute did not write, the CopyTextureRegion readback fallback); since CNT1 rb_d12 also counts the texture fallback
and a copy into a readback buffer that is not in place (rb_d12 - ind - pred - tex), so it is larger than before.
qdrain_us (the app thread waiting for the D3D12 queue thread to run every queued job) and pw_d12q_us (Present waiting
while the queue thread holds the maximum of queued Presents). Flag: 'D3D12 queue thread waits' (sum > 0.5 ms per frame).

OPT-LAUNCH pipe census (patches-arm64ec 0070, docs/designs/opt-launch-pipe-census.md): ntdll's processes write the top
24 request codes of Wine's pipe transport by wait, cumulative, 5 s after start (at=launch) and at exit (at=exit):
  boundary-req: pid=.. wpid=.. at=<launch|exit> rank=.. req=<Wine request number> n=<count> us=<total wait>
read_reqs(lines_or_paths) -> {pid: {at: [{"rank", "req", "n", "us"}, ...]}}; --protocol <server_protocol.h of the
engine's build tree> names the numbers (request_names), else they print as "req N".
pw_pace_us also counts OpenGL's SwapBuffers pacing to the virtual refresh (gl.rs; D3D9's Present pacing joins it with
the D3D9 rewrite), so a GL title's pw_pace_us is no longer 0.

Phases: every line is labelled "load" or "scene" when the run gives a cut: --marker TEXT (the start-proof line, e.g.
'vmmate democam: on': lines after its first appearance in a file are "scene"), else --scene-t T (unix seconds); lines
before --launch-t are "pre". summarize(..., marker=, launch_t=, scene_t=) adds "phases": {"load": summary, "scene":
summary} of the chosen process over the whole run (not only the window) and "phase_cut": {"by": "marker"|"time", "t":
first scene second, "launch_t"}; records carry "phase".
Semantic change in version 3: fw_exec_us also counts the executor's whole-queue syncs (Executor::sync) and its
waits for one serial (wait_serial), not only CommandBuffer::wait, so it is larger than a version-2 run's; compare
fw_exec_us only between runs of the same version. A process whose modules mix versions writes one
"vmmate-bstats: boundary counters off for ..." line and counts nothing there: never read such a run as zeros.

Importable (scripts/games-v2.py, docs/perf/tools/wallprof-modules.py):
  summarize(lines_or_paths, start_s=None, end_s=None, start_t=None, end_t=None)
    -> {"pid", "wpid", "seconds", "lines", "per_s", "per_frame", "flags"}
  for the busiest app process (one with a Windows pid, wpid != 0; most present, else most total activity; any process
  when none has a wpid), or None when there are no lines. A GPU host's lines (VMMATE_GPU_PROCESS=1) carry app=<app
  pid>: they are joined into that app process's lines of the same t= second (its presents, copies and Metal objects
  then count for the app's frames), and the summary lists the host pids under "hosts". start_s/end_s
  keep the lines whose s= is inside [start_s, end_s]; start_t/end_t the lines whose t= (unix epoch seconds) is.
  Items of lines_or_paths are file paths or raw lines. "seconds" is the window's elapsed time (end - start when
  both are given, else last - first + 1 of the lines' s=; a line is written only in a second with a change, so idle
  seconds have none); per_s = sum(value) / seconds; per_frame = sum(value) / sum(present) over lines with present > 0.
"""
import json
import os
import re
import sys
from collections import defaultdict

PAIR = re.compile(r"(\w+)=(-?\d+)")
HEAD = re.compile(r"boundary: (.*)$")
SITE = re.compile(r"boundary-site: pid=(\d+) wpid=(\d+) rank=(\d+) n=(\d+) us=(\d+) kb=(\d+) site=(.*)$")
REQ = re.compile(r"boundary-req: pid=(\d+) wpid=(\d+) at=(\w+) rank=(\d+) req=(\d+) n=(\d+) us=(\d+)$")
REQ_ENUM = re.compile(r"enum request\s*\{(.*?)\}", re.S)
TOP = re.compile(r"boundary-top: pid=(\d+) wpid=(\d+) s=(\d+) (.*)$")
TOP_TOK = re.compile(r"^(\d+)@(\w+):(\d+)(?::(\d+))?$")
TOP_KEYS = ("rb", "fw", "kick", "x64ec")


def parse_line(line):
    """{"pid", "wpid", "s", "t", "vals": {key: int}} for one boundary line, else None."""
    m = HEAD.search(line)
    if not m:
        return None
    kv = {k: int(v) for k, v in PAIR.findall(m.group(1))}
    if "pid" not in kv:
        return None
    return {"pid": kv.pop("pid"), "wpid": kv.pop("wpid", 0), "app": kv.pop("app", 0), "s": kv.pop("s", None),
            "t": kv.pop("t", None), "vals": kv}


def lines_of(it):
    if "\n" not in it and os.path.isfile(it):
        with open(it, errors="replace") as f:
            return f.read().splitlines()
    return it.splitlines()


def read_records(items, marker=None):
    """The boundary lines of every item; with a marker each record carries "after_marker" (the marker line came
    earlier in its file)."""
    if isinstance(items, str):
        items = [items]
    recs = []
    for it in items:
        seen = False
        for line in lines_of(it):
            if marker and not seen and marker in line:
                seen = True
            r = parse_line(line)
            if r:
                if marker:
                    r["after_marker"] = seen
                recs.append(r)
    return recs


def label_phases(recs, marker=None, launch_t=None, scene_t=None):
    """Sets each record's "phase" (load, scene, pre) and returns the cut {"by", "t", "launch_t"}, None without one."""
    by = "marker" if marker and any(r.get("after_marker") for r in recs) else "time" if scene_t is not None else None
    if by is None:
        return None
    first = None
    for r in recs:
        t = r["t"]
        if launch_t is not None and t is not None and t < launch_t:
            r["phase"] = "pre"
            continue
        scene = r.get("after_marker") if by == "marker" else (t is not None and t >= scene_t)
        r["phase"] = "scene" if scene else "load"
        if scene and t is not None and (first is None or t < first):
            first = t
    return {"by": by, "t": first, "launch_t": launch_t}


def read_tops(items, start_s=None, end_s=None, start_t=None, end_t=None):
    """{pid: {key: [{"tid", "mod", "n", "us"}, ...]}}: each thread's sums over the boundary-top lines in the window
    (s= like by_process; t= of the line's boundary line of the same pid and s=), top 3 per key, most first."""
    if isinstance(items, str):
        items = [items]
    clock = {}
    sums = defaultdict(lambda: defaultdict(dict))
    for it in items:
        for line in lines_of(it):
            r = parse_line(line)
            if r:
                if r["s"] is not None and r["t"] is not None:
                    clock[(r["pid"], r["s"])] = r["t"]
                continue
            m = TOP.search(line)
            if not m:
                continue
            pid, s, rest = int(m.group(1)), int(m.group(3)), m.group(4)
            if (start_s is not None and s < start_s) or (end_s is not None and s > end_s):
                continue
            if start_t is not None or end_t is not None:
                t = clock.get((pid, s))
                if t is None or (start_t is not None and t < start_t) or (end_t is not None and t > end_t):
                    continue
            for kv in rest.split():
                k, _, v = kv.partition("=")
                if k not in TOP_KEYS or v == "-":
                    continue
                for tok in v.split(","):
                    tm = TOP_TOK.match(tok)
                    if not tm:
                        continue
                    key = (tm.group(1), tm.group(2))
                    e = sums[pid][k].setdefault(key, {"tid": int(tm.group(1)), "mod": tm.group(2), "n": 0, "us": 0})
                    e["n"] += int(tm.group(3))
                    e["us"] += int(tm.group(4) or 0)
    out = {}
    for pid, keys in sums.items():
        out[pid] = {k: sorted(v.values(), key=lambda e: (-(e["us"] if k in ("rb", "fw") else e["n"]), -e["n"]))[:3]
                    for k, v in keys.items()}
    return out


def read_sites(items):
    """{pid: [site, ...]} from the exit dump's boundary-site lines, by rank."""
    if isinstance(items, str):
        items = [items]
    out = defaultdict(list)
    for it in items:
        if "\n" not in it and os.path.isfile(it):
            with open(it, errors="replace") as f:
                lines = f.read().splitlines()
        else:
            lines = it.splitlines()
        for l in lines:
            m = SITE.search(l)
            if m:
                pid, _, rank, n, us, kb, site = m.groups()
                out[int(pid)].append({"rank": int(rank), "n": int(n), "us": int(us), "kb": int(kb), "site": site})
    for v in out.values():
        v.sort(key=lambda s: s["rank"])
    return dict(out)


def read_reqs(items):
    """{pid: {at: [req, ...]}} from the pipe census's boundary-req lines (OPT-LAUNCH; at is "launch" or "exit"), by
    rank; each req {"rank", "req", "n", "us"}."""
    if isinstance(items, str):
        items = [items]
    out = defaultdict(lambda: defaultdict(list))
    for it in items:
        for l in lines_of(it):
            m = REQ.search(l)
            if m:
                pid, _, at, rank, req, n, us = m.groups()
                out[int(pid)][at].append({"rank": int(rank), "req": int(req), "n": int(n), "us": int(us)})
    for d in out.values():
        for v in d.values():
            v.sort(key=lambda r: r["rank"])
    return {pid: dict(d) for pid, d in out.items()}


def request_names(text):
    """[name, ...] by request number from server_protocol.h's text (its enum request, REQ_ prefix dropped)."""
    m = REQ_ENUM.search(text)
    if not m:
        return []
    names = [t.strip() for t in re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S).split(",")]
    return [n[4:] for n in names if n.startswith("REQ_") and n != "REQ_NB_REQUESTS"]


# Long-wait classes of version 5 (vmmate-bstats col::LONG_CLASSES): wait12_<class> and wait25_<class> count the
# waits of at least 12 and 25 ms (the hitch threshold) whose time is in that class's columns.
LONG_CLASSES = ("fw_present", "fw_rb", "fw_mem", "fw_other", "lock", "jit", "compile", "xsync", "pw", "pace", "d12q",
                "ring", "srv")


def flags_of(per_frame):
    out = []
    if not per_frame:
        return out
    if per_frame.get("rb", 0) > 0:
        out.append("sync readbacks per frame: %.2f" % per_frame["rb"])
    wait = per_frame.get("fw_us", 0) - per_frame.get("fw_present_us", 0)
    if wait > 1000:
        out.append("fence wait outside present pacing: %.2f ms per frame" % (wait / 1000))
    if per_frame.get("exec_sync_draw", 0) > 0:
        out.append("executor syncs in draws per frame: %.2f" % per_frame["exec_sync_draw"])
    if per_frame.get("exec_sync_late_us", 0) > 500:
        out.append("executor sync late wake: %.2f ms per frame" % (per_frame["exec_sync_late_us"] / 1000))
    if per_frame.get("lock_wait_us", 0) > 100:
        out.append("device lock waits: %.2f ms per frame" % (per_frame["lock_wait_us"] / 1000))
    if per_frame.get("dyn_wait_unsub", 0) > 0:
        out.append("dynamic DISCARD waits behind unsubmitted work per frame: %.2f" % per_frame["dyn_wait_unsub"])
    if per_frame.get("fw_d9lock_us", 0) > 500:
        out.append("D3D9 Lock waits: %.2f ms per frame" % (per_frame["fw_d9lock_us"] / 1000))
    if per_frame.get("q9_wait_us", 0) > 500:
        out.append("D3D9 query waits: %.2f ms per frame" % (per_frame["q9_wait_us"] / 1000))
    qwait = per_frame.get("qdrain_us", 0) + per_frame.get("pw_d12q_us", 0) + per_frame.get("qsettle_us", 0)
    if qwait > 500:
        out.append("D3D12 queue thread waits: %.2f ms per frame" % (qwait / 1000))
    if per_frame.get("ring_full_us", 0) > 100:
        out.append("gpucmd ring full: %.2f ms per frame" % (per_frame["ring_full_us"] / 1000))
    for thr in ("25", "12"):
        long = sorted(((per_frame.get("wait%s_%s" % (thr, c), 0) * 1000, c) for c in LONG_CLASSES), reverse=True)
        long = [(n, c) for n, c in long if n > 0]
        if long:
            out.append("waits >= %s ms per 1000 frames: %s" % (thr, ", ".join("%s %.1f" % (c, n) for n, c in long)))
    return out


def summarize_records(recs, elapsed=None):
    keys = sorted({k for r in recs for k in r["vals"]})
    if elapsed is None:
        ss = [r["s"] for r in recs if r["s"] is not None]
        elapsed = (max(ss) - min(ss) + 1) if ss else len(recs)
    elapsed = max(elapsed, 1)
    per_s = {k: sum(r["vals"].get(k, 0) for r in recs) / elapsed for k in keys}
    framed = [r for r in recs if r["vals"].get("present", 0) > 0]
    frames = sum(r["vals"]["present"] for r in framed)
    per_frame = {k: sum(r["vals"].get(k, 0) for r in framed) / frames for k in keys} if framed else None
    hosts = sorted({h for r in recs for h in r.get("hosts", ())})
    return {"pid": recs[0]["pid"], "wpid": recs[0]["wpid"], "seconds": elapsed, "lines": len(recs), "per_s": per_s,
            "per_frame": per_frame, "flags": flags_of(per_frame), "hosts": hosts}


def join_hosts(app_recs, host_recs):
    """The app's records with each GPU host record added into the app record of the same t= second (a host second
    with no app line becomes a line of its own, its s= taken from the app's clock)."""
    recs = [dict(r, vals=dict(r["vals"]), hosts=list(r.get("hosts", ()))) for r in app_recs]
    by_t = {r["t"]: r for r in recs if r["t"] is not None}
    clock = next((r["t"] - r["s"] for r in recs if r["t"] is not None and r["s"] is not None), None)
    for h in host_recs:
        r = by_t.get(h["t"]) if h["t"] is not None else None
        if r is None:
            s = h["t"] - clock if h["t"] is not None and clock is not None else None
            r = {"pid": app_recs[0]["pid"], "wpid": app_recs[0]["wpid"], "app": 0, "s": s, "t": h["t"], "vals": {},
                 "hosts": []}
            recs.append(r)
            if h["t"] is not None:
                by_t[h["t"]] = r
        for k, v in h["vals"].items():
            r["vals"][k] = r["vals"].get(k, 0) + v
        if h["pid"] not in r["hosts"]:
            r["hosts"].append(h["pid"])
    return recs


def by_process(items, start_s=None, end_s=None, start_t=None, end_t=None):
    """{pid: summary}, in no particular order."""
    groups = defaultdict(list)
    for r in read_records(items):
        if r["s"] is not None and ((start_s is not None and r["s"] < start_s) or (end_s is not None and r["s"] > end_s)):
            continue
        if start_t is not None or end_t is not None:
            if r["t"] is None or (start_t is not None and r["t"] < start_t) or (end_t is not None and r["t"] > end_t):
                continue
        groups[r["pid"]].append(r)
    for pid in [p for p, rs in groups.items() if rs[0]["app"] and rs[0]["app"] in groups]:
        app = groups[pid][0]["app"]
        groups[app] = join_hosts(groups[app], groups.pop(pid))
    elapsed = None
    if start_t is not None and end_t is not None:
        elapsed = end_t - start_t
    elif start_s is not None and end_s is not None:
        elapsed = end_s - start_s
    return {pid: summarize_records(rs, elapsed) for pid, rs in groups.items()}


def phases(lines_or_paths, pid, marker=None, launch_t=None, scene_t=None):
    """({"load": summary, "scene": summary}, cut) of process pid over the whole run, or (None, None) without a cut."""
    recs = read_records(lines_or_paths, marker)
    cut = label_phases(recs, marker, launch_t, scene_t)
    if cut is None:
        return None, None
    hosts = {r["pid"] for r in recs if r["app"] == pid}
    out = {}
    for ph in ("load", "scene"):
        app = [r for r in recs if r["pid"] == pid and r.get("phase") == ph]
        host = [r for r in recs if r["pid"] in hosts and r.get("phase") == ph]
        rs = join_hosts(app, host) if app and host else app or host
        if rs:
            out[ph] = summarize_records(rs)
    return out, cut


def summarize(lines_or_paths, start_s=None, end_s=None, start_t=None, end_t=None, marker=None, launch_t=None,
              scene_t=None):
    procs = by_process(lines_or_paths, start_s, end_s, start_t, end_t)
    if not procs:
        return None
    apps = [p for p in procs.values() if p["wpid"]] or list(procs.values())
    best = max(apps, key=lambda p: (p["per_s"].get("present", 0), sum(p["per_s"].values())))
    out = dict(best, sites=read_sites(lines_or_paths).get(best["pid"], []),
               threads=read_tops(lines_or_paths, start_s, end_s, start_t, end_t).get(best["pid"], {}))
    ph, cut = phases(lines_or_paths, best["pid"], marker, launch_t, scene_t)
    if cut:
        out.update(phases=ph, phase_cut=cut)
    return out


def table(procs):
    keys = sorted({k for p in procs for k in p["per_s"]})
    lines = ["pid wpid lines | " + " ".join(keys)]
    for p in sorted(procs, key=lambda p: -p["lines"]):
        head = "%s %s %d lines %.0f s" % (p["pid"], p["wpid"], p["lines"], p["seconds"])
        lines.append(head + " per s | " + " ".join("%s=%.1f" % (k, p["per_s"].get(k, 0)) for k in keys))
        if p["per_frame"]:
            lines.append(head + " per frame | " + " ".join("%s=%.3f" % (k, p["per_frame"].get(k, 0)) for k in keys))
        lines += ["  FLAG " + f for f in p["flags"]]
    return "\n".join(lines)


def selftest():
    log = "\n".join([
        "wine: noise",
        "boundary: pid=10 wpid=0 s=1 t=1000 unix=5 rb=0 present=0 fw_us=100",
        "boundary: pid=20 wpid=36 s=1 t=1000 unix=100 present=60 rb=60 fw_us=6000 fw_present_us=1200 newkey=7",
        "boundary: pid=20 wpid=36 s=2 t=1001 unix=300 present=30 rb=0 fw_us=1500 fw_present_us=1500",
        "boundary: pid=20 wpid=36 s=5 t=1004 unix=50 present=0",
        "boundary: pid=oops s=x garbage",
        "boundary: unix=3"])
    s = summarize(log)
    assert s["pid"] == 20 and s["wpid"] == 36 and s["seconds"] == 5 and s["lines"] == 3, s
    assert abs(s["per_s"]["unix"] - 90) < 1e-9 and abs(s["per_s"]["newkey"] - 1.4) < 1e-9, s
    pf = s["per_frame"]
    assert abs(pf["unix"] - 400 / 90) < 1e-9 and abs(pf["rb"] - 60 / 90) < 1e-9, pf
    assert abs(pf["fw_us"] - 7500 / 90) < 1e-9
    assert len(s["flags"]) == 1 and s["flags"][0].startswith("sync readbacks"), s["flags"]
    only = summarize(log, start_s=2, end_s=2)
    assert only["lines"] == 1 and only["flags"] == [] and only["per_frame"]["unix"] == 10, only
    win = summarize(log, start_t=1001, end_t=1005)
    assert win["lines"] == 2 and win["seconds"] == 4 and win["per_s"]["unix"] == 87.5, win
    assert summarize(log, start_s=50) is None and summarize(log, start_t=2000) is None and summarize("nothing") is None
    idle = summarize("boundary: pid=1 s=1 unix=9\nboundary: pid=2 s=1 unix=1")
    assert idle["pid"] == 1 and idle["per_frame"] is None
    gpu = "\n".join([
        "boundary: pid=30 wpid=40 s=1 t=2000 rb=20 srv=100",
        "boundary: pid=31 wpid=0 app=30 s=1 t=2000 present=60 present_kb=100 iokit=3",
        "boundary: pid=30 wpid=40 s=2 t=2001 rb=10 srv=50",
        "boundary: pid=31 wpid=0 app=30 s=2 t=2001 present=40",
        "boundary: pid=31 wpid=0 app=30 s=3 t=2002 present=50",
        "boundary: pid=99 wpid=0 s=1 t=2000 present=500"])
    g = summarize(gpu)
    assert g["pid"] == 30 and g["wpid"] == 40 and g["hosts"] == [31], g
    assert g["per_frame"]["rb"] == 30 / 150 and g["per_frame"]["srv"] == 1 and g["per_s"]["present"] == 50, g
    assert g["flags"][0].startswith("sync readbacks"), g["flags"]
    assert set(by_process(gpu)) == {30, 99}, "the host's lines are joined, not a process of their own"
    two = summarize(gpu + "\nboundary: pid=32 wpid=0 app=30 s=1 t=2000 present=1")
    assert two["hosts"] == [31, 32] and two["per_s"]["present"] == 151 / 3, two
    lone = summarize("boundary: pid=31 wpid=0 app=30 s=1 t=1 present=5")
    assert lone["pid"] == 31 and lone["per_s"]["present"] == 5, lone
    wait = summarize("boundary: pid=3 s=1 present=10 fw_us=30000 fw_present_us=5000")
    assert wait["flags"] == ["fence wait outside present pacing: 2.50 ms per frame"], wait["flags"]
    assert wait["sites"] == [], wait
    # version 3 (SC1): the stall columns flag, the exit dump's sites attach to their process
    v3 = "\n".join([
        "boundary: pid=4 wpid=9 s=1 t=1 present=10 exec_sync=140 exec_sync_draw=20 exec_sync_late_us=7000 "
        "lock_waits=3 lock_wait_us=2000 submit=150",
        "boundary-site: pid=4 wpid=9 rank=2 n=3 us=900 kb=0 site=indirect args res 9 @64 20 B",
        "boundary-site: pid=4 wpid=9 rank=1 n=840 us=810000 kb=13 site=Map(READ) buffer res 5 16 B",
        "boundary-site: pid=77 wpid=0 rank=1 n=1 us=1 kb=1 site=other process",
        "boundary-site: pid=x garbage"])
    s3 = summarize(v3)
    assert s3["flags"] == ["executor syncs in draws per frame: 2.00", "executor sync late wake: 0.70 ms per frame",
                           "device lock waits: 0.20 ms per frame"], s3["flags"]
    assert [x["rank"] for x in s3["sites"]] == [1, 2] and s3["sites"][0]["site"] == "Map(READ) buffer res 5 16 B", s3
    assert s3["sites"][0]["n"] == 840 and s3["sites"][1]["us"] == 900, s3["sites"]
    assert set(read_sites(v3)) == {4, 77}
    # version 4 (CEN1): the critical-thread lines, the phase cut by the start-proof marker or a time
    v4 = "\n".join([
        "boundary: pid=5 wpid=8 s=1 t=100 present=0 pso_build=40 pso_build_us=900000 cb=3",
        "boundary-top: pid=5 wpid=8 s=1 rb=- fw=- kick=7@disp:2 x64ec=9@xt:500,3@xt:20",
        "vmmate democam: on",
        "boundary: pid=5 wpid=8 s=2 t=101 present=10 rb=20 rb_us=40000 cb=88 enc=880 lock_takes_d11=9000",
        "boundary-top: pid=5 wpid=8 s=2 rb=11@d3d:18:39000,12@d3d:2:1000 fw=11@d3d:1:5 kick=7@disp:16 x64ec=-",
        "boundary: pid=5 wpid=8 s=3 t=102 present=10 rb=0 cb=90 enc=900",
        "boundary-top: pid=5 wpid=8 s=3 rb=12@d3d:4:30000 fw=- kick=7@disp:9,1@nt:x x64ec=-",
        "boundary-top: pid=6 wpid=0 s=1 rb=1@d3d:1:1"])
    s4 = summarize(v4, marker="vmmate democam: on", launch_t=100)
    th = s4["threads"]
    assert [x["tid"] for x in th["rb"]] == [11, 12] and th["rb"][1] == {"tid": 12, "mod": "d3d", "n": 6, "us": 31000}, th
    assert th["kick"] == [{"tid": 7, "mod": "disp", "n": 27, "us": 0}] and len(th["x64ec"]) == 2, th
    assert s4["phase_cut"] == {"by": "marker", "t": 101, "launch_t": 100}, s4["phase_cut"]
    assert s4["phases"]["load"]["per_s"]["pso_build"] == 40 and s4["phases"]["load"]["per_frame"] is None, s4
    assert s4["phases"]["scene"]["per_frame"]["cb"] == 8.9 and s4["phases"]["scene"]["lines"] == 2, s4
    assert summarize(v4, end_s=1)["threads"]["kick"][0]["n"] == 2
    assert read_tops(v4, start_t=102, end_t=102)[5]["rb"] == [{"tid": 12, "mod": "d3d", "n": 4, "us": 30000}]
    tm = summarize(v4, scene_t=102)
    assert tm["phase_cut"]["by"] == "time" and tm["phases"]["load"]["lines"] == 2, tm["phase_cut"]
    assert "phases" not in summarize(v4) and "phases" not in summarize(v4, marker="never there")
    pre = read_records(v4, "vmmate democam: on")
    label_phases(pre, "vmmate democam: on", launch_t=101)
    assert [r["phase"] for r in pre] == ["pre", "scene", "scene"], pre
    # CNT1: the stall audit's missing counters
    c1 = summarize("boundary: pid=7 wpid=3 s=1 t=1 present=10 dyn_wait_unsub=20 dyn_wait_sub=5 fw_mapdyn_us=9000")
    assert c1["per_frame"]["dyn_wait_unsub"] == 2 and c1["per_frame"]["dyn_wait_sub"] == 0.5, c1
    assert c1["flags"] == ["dynamic DISCARD waits behind unsubmitted work per frame: 2.00"], c1["flags"]
    c2 = summarize("boundary: pid=7 wpid=3 s=1 t=1 present=10 fw_us=60000 fw_d9lock_us=60000 q9_wait_us=7000")
    assert c2["flags"] == ["fence wait outside present pacing: 6.00 ms per frame", "D3D9 Lock waits: 6.00 ms per frame",
                           "D3D9 query waits: 0.70 ms per frame"], c2["flags"]
    c3 = summarize("boundary: pid=7 wpid=3 s=1 t=1 present=10 qdrain_us=2000 pw_d12q_us=8000 rb_d12=9 rb_d12_ind=7")
    assert c3["flags"] == ["D3D12 queue thread waits: 1.00 ms per frame"], c3["flags"]
    assert c3["per_frame"]["rb_d12_ind"] == 0.7, c3
    # version 5 (BET-STALL): long waits by class, the ring-full wait, the gates' settle in the queue waits
    b5 = summarize("boundary: pid=8 wpid=3 s=1 t=1 present=100 wait12_fw_present=9 wait25_fw_present=2 "
                   "wait12_compile=3 wait25_compile=3 ring_full=4 ring_full_us=30000 qsettle_us=60000")
    assert b5["flags"] == ["D3D12 queue thread waits: 0.60 ms per frame", "gpucmd ring full: 0.30 ms per frame",
                           "waits >= 25 ms per 1000 frames: compile 30.0, fw_present 20.0",
                           "waits >= 12 ms per 1000 frames: fw_present 90.0, compile 30.0"], b5["flags"]
    # OPT-LAUNCH: the pipe census by request code, named from the protocol header
    rq = read_reqs("\n".join([
        "boundary-req: pid=4 wpid=9 at=launch rank=2 req=1 n=30 us=900",
        "boundary-req: pid=4 wpid=9 at=launch rank=1 req=2 n=812 us=66700",
        "boundary-req: pid=4 wpid=9 at=exit rank=1 req=2 n=900 us=70000",
        "boundary-req: pid=x garbage"]))
    assert list(rq) == [4] and [r["req"] for r in rq[4]["launch"]] == [2, 1] and rq[4]["exit"][0]["n"] == 900, rq
    names = request_names("enum request\n{\n    REQ_new_process,\n    REQ_get_new_process_info, /* x */\n"
                          "    REQ_new_thread,\n    REQ_NB_REQUESTS\n};\n")
    assert names == ["new_process", "get_new_process_info", "new_thread"], names
    print("boundary-stats selftest ok")


def main(argv):
    if argv[:1] == ["selftest"]:
        return selftest()
    start = end = start_t = end_t = out = marker = launch_t = scene_t = protocol = None
    paths = []
    it = iter(argv)
    for a in it:
        if a == "--start":
            start = float(next(it))
        elif a == "--end":
            end = float(next(it))
        elif a == "--start-t":
            start_t = float(next(it))
        elif a == "--end-t":
            end_t = float(next(it))
        elif a == "--json":
            out = next(it)
        elif a == "--marker":
            marker = next(it)
        elif a == "--launch-t":
            launch_t = float(next(it))
        elif a == "--scene-t":
            scene_t = float(next(it))
        elif a == "--protocol":
            protocol = next(it)
        else:
            paths.append(a)
    if not paths:
        sys.exit(__doc__)
    procs = by_process(paths, start, end, start_t, end_t)
    if not procs:
        sys.exit("no boundary lines")
    print(table(list(procs.values())))
    for pid, keys in sorted(read_tops(paths, start, end, start_t, end_t).items()):
        print("critical threads of %s: " % pid + "  ".join(
            "%s %s" % (k, ",".join("%d@%s:%d%s" % (e["tid"], e["mod"], e["n"], ":%dus" % e["us"] if k in ("rb", "fw")
                                                     else "") for e in keys.get(k, [])) or "-") for k in TOP_KEYS))
    if marker or scene_t is not None:
        recs = read_records(paths, marker)
        cut = label_phases(recs, marker, launch_t, scene_t)
        if cut is None:
            print("phase: no cut (the marker never appeared)")
        else:
            print("phase cut by %s at t=%s" % (cut["by"], cut["t"]))
            for pid in sorted(procs):
                ph, _ = phases(paths, pid, marker, launch_t, scene_t)
                for name, p in sorted((ph or {}).items()):
                    print(table([dict(p, pid="%s %s" % (pid, name))]))
    for pid, sites in sorted(read_sites(paths).items()):
        print("readback call sites of %s (exit dump):" % pid)
        for x in sites:
            print("  %2d. %8d x %10d us %8d KiB  %s" % (x["rank"], x["n"], x["us"], x["kb"], x["site"]))
    names = []
    if protocol:
        with open(protocol, errors="replace") as f:
            names = request_names(f.read())
    for pid, ats in sorted(read_reqs(paths).items()):
        for at, reqs in sorted(ats.items(), key=lambda kv: kv[0] != "launch"):
            print("pipe requests of %s by code (%s dump):" % (pid, at))
            for x in reqs:
                name = names[x["req"]] if x["req"] < len(names) else "req %d" % x["req"]
                print("  %2d. %8d x %10d us  %s" % (x["rank"], x["n"], x["us"], name))
    if out:
        with open(out, "w") as f:
            json.dump(list(procs.values()), f, indent=1, sort_keys=True)


if __name__ == "__main__":
    main(sys.argv[1:])
