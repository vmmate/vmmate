#!/usr/bin/env python3 -I
"""Emulator coverage scoreboard (docs/designs/scoreboards.md): which x86 instruction forms VMMate's
emulator still runs through its interpreter (and which helpers it calls) across a fixed corpus on
a native arm64 engine. Target: zero interpreter fallbacks across the corpus.

  x86-coverage.py run --engine E --base B --full-base F [--heaven-base H]
                      [--workloads w1,w2] [--out DIR] [--plain]
  x86-coverage.py summary <coverage.json>

Corpus (each through the controller, so the emulator's switches reach every process: the sandbox
passes VMMATE_X86_*; docs/designs/x86-emulator.md 6.10):
  fixture-x64, fixture-i686   e2e fixture scenario with the x86-64 / i686 fixture (base B)
  7z-extract, git-status      hotspots CLI census workloads (base F)
  pwsh                        hotspots pwsh workload (PowerShell 7, .NET; base F)
  notepadpp                   hotspots Notepad++ start + typing (base F)
  sqlite                      SQLite's x64 sqlite3.exe running work.sql (lane B's corpus)
  heaven                      Unigine Heaven D3D11, 30 s (32-bit; base H with Heaven installed; GPU
                              rules: gpu-health.py, the host lock)

Each workload gets its own dump directory (~/.vmmate/cache/x86-coverage/<stamp>/<workload>) as
VMMATE_X86_HELPER_PROFILE; the controller makes it writable inside the sandbox (policy.rs). Every
emulated process writes `<pid>-<x64|x86>.json` there (lane B's export, version 1: executed_insns,
interp_steps, interp {"Op/size[ rep]": {count, mem}}, flag_helpers; rewritten atomically at
thread/process exit and every 10 s, so killed processes count too). Fallbacks per 1M guest
instructions = (interp_total + interp_steps) / executed_insns x 1e6; flag helpers are reported
separately. An emulator without the export only prints its top 12 forms per process on stderr
(each run's engine.log): the board then marks itself `partial` and leaves the rate empty.

--plain: the corpus without the emulator's coverage instrumentation (no dumps, no instruction
counts; the board's numbers stay empty): the persistent translated-code cache's gate runs it with
VMMATE_X86_TC (x86-emulator.md 10.10), which is off in instrumented modes.

Writes docs/perf/x86-coverage/<date>.json and .md: ranked interpreted forms with counts, helper
calls, per-workload totals.
"""
import datetime
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import compat  # noqa: E402

# the coverage counters are read from every line of a run's engine.log: the controllers this
# script starts keep far more of it than the default 64 MiB cap (logcap.rs)
os.environ.setdefault("VMMATE_RUN_LOG_CAP_MB", "4096")

OUT = os.path.join(ROOT, "docs", "perf", "x86-coverage")
VMM = os.path.join(ROOT, "target", "release", "vmmate")
RX_HELPER = re.compile(r"vmmate-x86: helper (.+?): (\d+)\s*$")
RX_PROC = re.compile(r"vmmate-x86: (?:process|thread)[: ].*")
SQLITE = os.path.expanduser("~/.vmmate/cache/sqlite")
WORKLOADS = ["fixture-x64", "fixture-i686", "7z-extract", "git-status", "pwsh", "notepadpp",
             "sqlite", "heaven"]


def home():
    return os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")


def run_dirs():
    """The controller's run record directories (one per launch/run)."""
    return set(glob.glob(os.path.join(home(), "runs", "*")))


def run_logs(dirs):
    """engine.log files of these run directories."""
    out = []
    for d in dirs:
        out += glob.glob(os.path.join(d, "record", "engine.log")) + glob.glob(os.path.join(d, "engine.log"))
    return sorted(set(out))


def parse_logs(paths):
    forms, procs = {}, 0
    for p in paths:
        seen = False
        for ln in open(p, errors="replace"):
            m = RX_HELPER.search(ln)
            if m:
                forms[m.group(1)] = forms.get(m.group(1), 0) + int(m.group(2))
                seen = True
            elif "vmmate-x86: process" in ln:
                seen = True
        procs += seen
    return forms, procs


def parse_dumps(d):
    """Lane B's per-process exports (<pid>-<x64|x86>.json, schema version 1) in directory d."""
    forms, flags, procs = {}, {}, []
    insns = steps = 0
    counted = True
    for p in sorted(glob.glob(os.path.join(d, "*.json"))):
        try:
            j = json.load(open(p))
        except ValueError:
            continue
        if j.get("version") != 1:
            continue
        emu = j.get("emulator")
        procs.append({"pid": j.get("pid"), "emulator": emu, "image": j.get("image"), "final": j.get("final"),
                      "executed_insns": j.get("executed_insns"), "interp_total": j.get("interp_total"),
                      "interp_steps": j.get("interp_steps")})
        for k, v in (j.get("interp") or {}).items():
            e = forms.setdefault(f"{emu}:{k}", {"count": 0, "mem": 0})
            e["count"] += int(v.get("count", 0)) if isinstance(v, dict) else int(v)
            e["mem"] += int(v.get("mem", 0)) if isinstance(v, dict) else 0
        for k, v in (j.get("flag_helpers") or {}).items():
            flags[f"{emu}:{k}"] = flags.get(f"{emu}:{k}", 0) + int(v)
        steps += int(j.get("interp_steps") or 0)
        if j.get("executed_insns") is None:
            counted = False
        else:
            insns += int(j["executed_insns"])
    return forms, flags, (insns if counted and procs else None), steps, procs


def sh(argv, env=None, timeout=1800, cwd=ROOT):
    t0 = time.monotonic()
    try:
        p = subprocess.run(argv, cwd=cwd, env={**os.environ, **(env or {})}, capture_output=True, text=True,
                           timeout=timeout)
        rc, out = p.returncode, (p.stdout + p.stderr)[-3000:]
    except subprocess.TimeoutExpired:
        rc, out = "timeout", ""
    return {"rc": rc, "s": round(time.monotonic() - t0, 1), "tail": out[-600:]}


def gpu_locked(fn):
    """Run fn() under the host GPU lock (unitrun.GpuLock: scripts/lock-lib.sh's protocol, re-entrant
    under with-lock.sh gpu-tests) after gpu-health.py (check.sh's rule). fn's GPU children get the
    lock token (VMMATE_LOCK_GPU_TESTS) so a lock taker inside them re-enters."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import unitrun
    if unitrun.gpu_blocked():
        return {"rc": "gpu-blocked"}
    with unitrun.GpuLock() as lk:
        saved = os.environ.get(unitrun.GPU_LOCK_VAR)
        os.environ.update(lk.env())
        try:
            if subprocess.run(["python3", "-I", os.path.join(ROOT, "scripts", "gpu-health.py")]).returncode:
                return {"rc": "gpu-health failed"}
            return fn()
        finally:
            if saved is None:
                os.environ.pop(unitrun.GPU_LOCK_VAR, None)
            else:
                os.environ[unitrun.GPU_LOCK_VAR] = saved


class Corpus:
    def __init__(self, a):
        self.a = a
        os.environ["VMMATE_WINE_APP"] = a["app"]

    def fixture(self, arch):
        exe = os.path.join(ROOT, "target", "x86_64-pc-windows-gnu" if arch == "x64" else "i686-pc-windows-gnu",
                           "release", "vmmate-fixture.exe")
        return sh(["python3", "-I", "scripts/e2e.py", "fixture", self.a["base"]], {"VMMATE_FIXTURE": exe}, 600)

    def hotspots(self, wl):
        tag = f"x86cov-{int(time.time())}"
        r = sh(["python3", "-I", "scripts/hotspots.py", "run", "--engines", self.a["engine"], "--workloads", wl,
                "--runs", "1", "--tag", tag],
               {"VMMATE_ENGINE_BASES": f"{self.a['engine']}={self.a['full_base']}"}, 3600)
        shutil.rmtree(os.path.join(ROOT, "docs", "perf", "data", tag), ignore_errors=True)
        return r

    def sqlite(self):
        s = compat.Session("openwine", os.devnull)
        ok, env, _ = s.call("env_create", base=self.a["base"])
        try:
            exe = os.path.join(SQLITE, "x", "sqlite3.exe")
            s.call("install", env=env["env"], path=exe, dest="C:\\sqlite\\sqlite3.exe")
            s.call("install", env=env["env"], path=os.path.join(SQLITE, "work.sql"), dest="C:\\sqlite\\work.sql")
            t0 = time.monotonic()
            ok, r, _ = s.call("run", env=env["env"], exe="C:\\sqlite\\sqlite3.exe",
                              args=[":memory:", ".read C:\\\\sqlite\\\\work.sql"], timeout_ms=900000)
            return {"rc": r.get("exit_code"), "s": round(time.monotonic() - t0, 1), "tail": str(r)[-300:]}
        finally:
            s.call("env_destroy", env=env["env"])
            s.close()

    def heaven(self):
        if not self.a.get("heaven_base"):
            return {"rc": "skipped: no --heaven-base"}

        def go():
            s = compat.Session("openwine", os.devnull)
            ok, env, _ = s.call("env_create", base=self.a["heaven_base"])
            try:
                app = {x["id"]: x for x in json.load(open(compat.MANIFEST))["apps"]}["heaven-d3d11"]
                exe = "C:\\Program Files (x86)\\Unigine\\Heaven Benchmark 4.0\\bin\\Heaven.exe"
                t0 = time.monotonic()
                ok, la, _ = s.call("launch", env=env["env"], exe=exe, args=app["args"], ready_ms=60000,
                                   d3d11="vmmate")
                time.sleep(30)
                s.call("stop", env=env["env"])
                return {"rc": 0 if ok else str(la)[:200], "s": round(time.monotonic() - t0, 1)}
            finally:
                s.call("env_destroy", env=env["env"])
                s.close()
        return gpu_locked(go)

    def one(self, wl):
        if wl == "fixture-x64":
            return self.fixture("x64")
        if wl == "fixture-i686":
            return self.fixture("i686")
        if wl in ("7z-extract", "git-status", "pwsh", "notepadpp"):
            return self.hotspots(wl)
        return getattr(self, wl)()


def summary_md(b):
    lines = [f"# x86 emulator coverage: {b['engine']}, {b['date']}", "",
             f"Corpus: {', '.join(b['workloads'])}. Processes reporting: {b['processes']}. "
             + ("Partial: some processes reported only their top 12 interpreted forms (an emulator without "
                "the export), so counts are lower bounds and the per-1M rate is unknown."
                if b["partial"] else f"Fallbacks per 1M guest instructions: {b['fallbacks_per_m']} "
                f"({b['interp_total']} interpreted + {b['interp_steps']} run-loop steps over "
                f"{b['guest_instructions']} executed)."), "",
             f"Interpreter fallbacks (listed forms): {b['interp_total']}; flag-helper evaluations: {b['flag_total']}.",
             "", "| rank | form | count |", "|---|---|---|"]
    for i, (k, n) in enumerate(b["interp_ranked"][:60], 1):
        lines.append(f"| {i} | `{k}` | {n} |")
    lines += ["", "## Flag helpers", "", "| helper | count |", "|---|---|"]
    for k, n in b["flag_ranked"][:20]:
        lines.append(f"| `{k}` | {n} |")
    lines += ["", "## Per workload", "",
              "| workload | rc | s | processes | interpreted | per 1M | flag helpers | top forms |",
              "|---|---|---|---|---|---|---|---|"]
    for wl, w in b["per_workload"].items():
        top = ", ".join(f"{k} {n}" for k, n in w["interp_ranked"][:3])
        lines.append(f"| {wl} | {w['rc']} | {w.get('s', '')} | {w['processes']} | {w['interp_total']} | "
                     f"{w.get('fallbacks_per_m')} | {w['flag_total']} | {top} |")
    return "\n".join(lines) + "\n"


def split(forms):
    interp = {k: v for k, v in forms.items()
              if not (k.startswith("cond ") or k.startswith("save_cf") or k.startswith("materialize"))}
    flags = {k: v for k, v in forms.items() if k not in interp}
    return interp, flags


def ranked(d):
    return sorted(d.items(), key=lambda kv: -kv[1])


def cmd_run(argv):
    a = {"engine": None, "base": None, "full_base": None, "heaven_base": None,
         "workloads": WORKLOADS, "out": OUT, "plain": False}
    it = iter(argv)
    for x in it:
        if x == "--plain":
            a["plain"] = True
            continue
        key = {"--engine": "engine", "--base": "base", "--full-base": "full_base",
               "--heaven-base": "heaven_base", "--out": "out", "--workloads": "workloads"}.get(x)
        if not key:
            sys.exit(__doc__)
        a[key] = next(it).split(",") if key == "workloads" else next(it)
    if not (a["engine"] and a["base"]):
        sys.exit(__doc__)
    a["full_base"] = a["full_base"] or a["base"]
    a["app"] = os.path.expanduser(f"~/.vmmate/engines/{a['engine']}/Wine.app")
    root = os.path.expanduser(f"~/.vmmate/cache/x86-coverage/{time.strftime('%Y%m%d-%H%M%S')}")
    c = Corpus(a)
    per, g_forms, g_flags, procs = {}, {}, {}, 0
    g_insns, g_steps, counted, partial = 0, 0, True, False
    started = time.strftime("%Y-%m-%d %H:%M:%S")
    for wl in a["workloads"]:
        dump = os.path.join(root, wl)
        os.makedirs(dump, exist_ok=True)
        # lane B's export: a directory value turns on the per-process dumps and instruction counts;
        # the controller lets the sandboxed processes write there (policy.rs emulator_profile_dir)
        os.environ.update({"VMMATE_X86_STATS": "1", "VMMATE_X86_HELPER_PROFILE": dump})
        if a["plain"]:
            os.environ.pop("VMMATE_X86_HELPER_PROFILE")
        before = run_dirs()
        print(f"[{time.strftime('%H:%M:%S')}] {wl} ...", flush=True)
        r = c.one(wl)
        forms, flags, insns, steps, plist = parse_dumps(dump)
        if plist:
            n = len(plist)
            interp = {k: v["count"] for k, v in forms.items()}
        else:  # an emulator without the export: stderr's top 12 per process
            partial = True
            lf, n = parse_logs(run_logs(run_dirs() - before))
            interp, flags = split(lf)
            forms = {}
            insns = None
        for k, v in interp.items():
            g_forms[k] = g_forms.get(k, 0) + v
        for k, v in flags.items():
            g_flags[k] = g_flags.get(k, 0) + v
        procs += n
        g_steps += steps
        if insns is None:
            counted = False
        else:
            g_insns += insns
        fb = sum(interp.values()) + steps
        per[wl] = {"rc": r.get("rc"), "s": r.get("s"), "processes": n, "interp_total": sum(interp.values()),
                   "interp_steps": steps, "executed_insns": insns,
                   "fallbacks_per_m": round(fb * 1e6 / insns, 3) if insns else None,
                   "flag_total": sum(flags.values()), "interp_ranked": ranked(interp)[:40],
                   "flag_ranked": ranked(flags)[:20],
                   "mem_forms": {k: v["mem"] for k, v in forms.items() if v["mem"]},
                   "tail": r.get("tail", "")[-300:]}
        print(f"    rc {r.get('rc')} {r.get('s')} s, {n} emulated processes, {fb} fallbacks"
              + (f", {per[wl]['fallbacks_per_m']} per 1M" if insns else ""), flush=True)
    total = sum(g_forms.values())
    board = {"schema": 1, "engine": a["engine"], "date": datetime.date.today().isoformat(), "started": started,
             "workloads": a["workloads"], "bases": {k: a[k] for k in ("base", "full_base", "heaven_base")},
             "partial": partial, "processes": procs, "guest_instructions": g_insns if counted else None,
             "interp_steps": g_steps,
             "fallbacks_per_m": round((total + g_steps) * 1e6 / g_insns, 3) if counted and g_insns else None,
             "interp_total": total, "flag_total": sum(g_flags.values()), "dumps": root,
             "interp_ranked": ranked(g_forms), "flag_ranked": ranked(g_flags), "per_workload": per}
    os.makedirs(a["out"], exist_ok=True)
    stem = os.path.join(a["out"], board["date"])
    n = 1
    while os.path.exists(stem + (f"-{n}" if n > 1 else "") + ".json"):
        n += 1
    stem += f"-{n}" if n > 1 else ""
    json.dump(board, open(stem + ".json", "w"), indent=1)
    open(stem + ".md", "w").write(summary_md(board))
    print(f"wrote {stem}.json: {total} interpreted executions in {len(g_forms)} forms, {procs} processes"
          + (" (partial)" if partial else ""))


def main(argv):
    if argv[:1] == ["run"]:
        cmd_run(argv[1:])
        return 0
    if argv[:1] == ["summary"] and len(argv) == 2:
        sys.stdout.write(summary_md(json.load(open(argv[1]))))
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    import unitrun
    try:
        sys.exit(main(sys.argv[1:]))
    except unitrun.LockBusy:
        print("x86-coverage: gpu-tests lock busy (LK_MAX_WAIT / LK_DEADLINE): nothing ran", file=sys.stderr)
        sys.exit(75)
