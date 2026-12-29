#!/usr/bin/env python3 -I
"""msi-bench: Windows Installer (msiexec / msi.dll) install cost, vmmate vs CrossOver (docs/designs/msi-rust.md).

  scripts/msi-bench.py run [--runtimes vmmate,crossover] [--apps libreoffice,inkscape,calibre] [--reps N]
                           [--out DIR] [--max-load L] [--allow-desktop]
        Per app, runtime and repetition, in a fresh environment (vmmate: clone of win64-ref1-full; CrossOver: clone
        of the compat-v1 bottle cxv1-base), through the same `vmmate mcp` controller as compat-v1:
          copy the pinned .msi in (copy_s), then `msiexec /i X.msi /qn /norestart /l*v X.log` (install_s, wall),
          while a sampler polls every process of the environment (cwd in the prefix or its wineserver) every
          0.15 s for user+system CPU (cpu_s: total, cpu_by_proc: per program name; processes that live < 0.15 s
          are missed). After it: the verbose log's per-action seconds (MSI logs whole seconds), the file count
          and bytes the install added under Program Files, the exit code. Runtimes alternate per app (rotating
          order). Silent installs draw nothing: no GPU lock is taken (compat-v1 does the same).
        Results: DIR/results.json (rewritten after every unit), logs DIR/<runtime>-<app>-<rep>.log.
        A runtime vmmate=<engine> is vmmate on ~/.vmmate/engines/<engine> (its controller gets
        VMMATE_WINE_APP), e.g. --runtimes vmmate=wine-arm64x-wow-ref1,vmmate=wine-arm64x-wow-msi2: an engine
        A/B with identical payloads and the same base.
        The CrossOver arm opens real Mac windows (an installer's own UI or error box): it needs --allow-desktop
        (compat-v1.session refuses it otherwise; exit 2 before any unit). --runtimes vmmate runs headless.
  scripts/msi-bench.py report DIR      the table (median per app/runtime) and the slowest actions
  scripts/msi-bench.py --selftest      log parser and aggregation checks (no Wine)
The CPU split by Wine module comes from scripts/wine-share.py run --workloads msi-<app> (vmmate only).
"""
import importlib.util
import json
import os
import re
import statistics
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)


def load_cv1():
    spec = importlib.util.spec_from_file_location("compat_v1", os.path.join(HERE, "compat-v1.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


DEFAULT_APPS = ["libreoffice", "inkscape", "calibre"]

ACT_RE = re.compile(r"^Action (start|ended) (\d{1,2}):(\d\d):(\d\d): ([A-Za-z0-9_.]+)\.(?: Return value (-?\d+)\.)?")


def parse_log(text):
    """Verbose MSI log -> [(action, seconds, return value)] in order, plus totals per phase.
    Seconds are whole-second timestamps (the log's resolution): an action's time is end - start."""
    starts, out = {}, []
    for ln in text.splitlines():
        m = ACT_RE.match(ln.strip())
        if not m:
            continue
        kind, h, mi, s, name, rv = m.groups()
        t = int(h) * 3600 + int(mi) * 60 + int(s)
        if kind == "start":
            starts[name] = t
        elif name in starts:
            d = t - starts.pop(name)
            if d < 0:
                d += 86400
            out.append((name, d, int(rv) if rv is not None else None))
    return out


def read_log(path):
    raw = open(path, "rb").read()
    if raw[:2] in (b"\xff\xfe", b"\xfe\xff") or raw[1:2] == b"\x00":
        return raw.decode("utf-16", errors="replace")
    return raw.decode("utf-8", errors="replace")


def tree_stats(root):
    n = b = 0
    for dp, _, fs in os.walk(root):
        for f in fs:
            try:
                st = os.lstat(os.path.join(dp, f))
            except OSError:
                continue
            n += 1
            b += st.st_size
    return n, b


def pf_stats(drive_c):
    n = b = 0
    for d in ("Program Files", "Program Files (x86)"):
        p = os.path.join(drive_c, d)
        if os.path.isdir(p):
            x, y = tree_stats(p)
            n, b = n + x, b + y
    return n, b


class CpuSampler(threading.Thread):
    def __init__(self, env_dir, period=0.15):
        super().__init__(daemon=True)
        import hotspots  # noqa: PLC0415
        self.hs, self.env_dir, self.period = hotspots, env_dir, period
        self.halt = False
        self.procs = {}  # pid -> {name, cpu0, cpu1}
        self.peak_procs = 0

    def snap(self):
        try:
            return self.hs.env_procs(self.env_dir)
        except Exception:  # noqa: BLE001
            return {}

    def run(self):
        initial = self.snap()
        for pid, t in initial.items():
            self.procs[pid] = {"name": t["name"], "cpu0": t["cpu_ns"], "cpu1": t["cpu_ns"]}
        while not self.halt:
            now = self.snap()
            self.peak_procs = max(self.peak_procs, len(now))
            for pid, t in now.items():
                rec = self.procs.setdefault(pid, {"name": t["name"], "cpu0": 0})
                rec["name"] = t["name"]  # the latest image: a leader or a loader execs into the Windows program
                rec["cpu1"] = max(rec.get("cpu1", 0), t["cpu_ns"])
            time.sleep(self.period)

    def totals(self):
        by = {}
        for r in self.procs.values():
            d = max(0, r.get("cpu1", 0) - r["cpu0"]) / 1e9
            by[r["name"]] = by.get(r["name"], 0) + d
        return round(sum(by.values()), 2), {k: round(v, 2) for k, v in sorted(by.items(), key=lambda x: -x[1]) if v >= 0.05}


def kind(rt):
    """vmmate=<engine> -> vmmate"""
    return rt.split("=", 1)[0]


def open_session(cv1, rt, err, allow_desktop=False):
    if "=" not in rt:
        return cv1.session(rt, err, allow_desktop=allow_desktop)
    eng = rt.split("=", 1)[1]
    app = os.path.join(cv1.HOME, "engines", eng, "Wine.app")
    if kind(rt) != "vmmate" or "/" in eng or not os.path.isdir(app):
        sys.exit(f"runtime {rt}: want vmmate=<engine under ~/.vmmate/engines>")
    old = os.environ.get("VMMATE_WINE_APP")
    os.environ["VMMATE_WINE_APP"] = app
    try:
        s = cv1.session("vmmate", err)
    finally:
        if old is None:
            os.environ.pop("VMMATE_WINE_APP", None)
        else:
            os.environ["VMMATE_WINE_APP"] = old
    s.runtime = rt
    return s


def run_unit(cv1, s, app, rt, rep, out):
    import compat  # noqa: PLC0415
    r = {"app": app["id"], "runtime": rt, "rep": rep, "load_before": round(os.getloadavg()[0], 2)}
    src = compat.fetch(app)
    r["msi_mb"] = round(os.path.getsize(src) / 1e6, 1)
    ok, env, _ = s.call("env_create", base=cv1.BASE[kind(rt)])
    if not ok:
        r["error"] = "env_create: " + json.dumps(env)[:300]
        return r
    cv1.record_bottle(kind(rt), env)
    eid, env_dir = env["env"], env["dir"]
    drive_c = os.path.join(env_dir, "drive_c")
    try:
        n0, b0 = pf_stats(drive_c)
        dest = f"C:\\apps\\{app['id']}\\" + os.path.basename(src)
        logw = f"C:\\apps\\{app['id']}\\msi.log"
        t = time.monotonic()
        ok, ins, _ = s.call("install", env=eid, path=src, dest=dest)
        r["copy_s"] = round(time.monotonic() - t, 2)
        if not ok:
            r["error"] = "install: " + json.dumps(ins)[:300]
            return r
        # boot the environment first (wineserver, services, a prefix update): install_s is msiexec's own cost
        t = time.monotonic()
        ok, res, _ = s.call("run", env=eid, exe="C:\\windows\\system32\\cmd.exe", args=["/c", "exit", "0"],
                            timeout_ms=300000, display="headless")
        r["boot_s"] = round(time.monotonic() - t, 2)
        smp = CpuSampler(env_dir)
        smp.start()
        args = ["/i", dest, "/qn", "/norestart"] + app.get("setup", {}).get("args", []) + ["/l*v", logw]
        t = time.monotonic()
        ok, res, _ = s.call("run", env=eid, exe="C:\\windows\\system32\\msiexec.exe", args=args,
                            timeout_ms=900000, display="headless")
        r["install_s"] = round(time.monotonic() - t, 2)
        # msiexec's server and the services wind down after the client returns: keep sampling briefly
        time.sleep(1.0)
        smp.halt = True
        smp.join(10)
        r["cpu_s"], r["cpu_by_proc"] = smp.totals()
        r["peak_procs"] = smp.peak_procs
        r["exit_code"] = res.get("exit_code") if ok else None
        if not ok:
            r["error"] = "run: " + json.dumps(res)[:300]
        n1, b1 = pf_stats(drive_c)
        r["files_added"], r["mb_added"] = n1 - n0, round((b1 - b0) / 1e6, 1)
        lp = os.path.join(drive_c, "apps", app["id"], "msi.log")
        if os.path.isfile(lp):
            text = read_log(lp)
            name = f"{rt.replace('=', '-')}-{app['id']}-{rep}.log"
            with open(os.path.join(out, name), "w") as f:
                f.write(text)
            acts = parse_log(text)
            ts = [int(h) * 3600 + int(mi) * 60 + int(sec) for h, mi, sec in
                  re.findall(r"^Action (?:start|ended) (\d{1,2}):(\d\d):(\d\d):", text, re.M)]
            r["log_span_s"] = (ts[-1] - ts[0]) % 86400 if ts else None
            r["actions"] = len(acts)
            r["slow_actions"] = sorted(([a, d] for a, d, _ in acts if d >= 1), key=lambda x: -x[1])[:12]
            r["failed_actions"] = [a for a, _, rv in acts if rv not in (None, 1, -1, 0)][:8]
            r["log_err_lines"] = [ln.strip()[:200] for ln in text.splitlines()
                                  if re.search(r"(?i)\berror \d{4}\b|return value 3|custom action .* returned", ln)][:8]
    finally:
        s.cleanup_call("stop", timeout=120, env=eid)
        s.cleanup_call("env_destroy", timeout=300, env=eid)
    return r


def cmd_run(a):
    o = {"--runtimes": "vmmate,crossover", "--apps": ",".join(DEFAULT_APPS), "--reps": "1", "--out": None,
         "--max-load": "8", "--allow-desktop": False}
    i = 0
    while i < len(a):
        if a[i] not in o:
            sys.exit(f"unknown option {a[i]}")
        if a[i] == "--allow-desktop":
            o[a[i]] = True
            i += 1
            continue
        o[a[i]] = a[i + 1]
        i += 2
    cv1 = load_cv1()
    real = [rt for rt in o["--runtimes"].split(",") if kind(rt) in cv1.DESKTOP_RUNTIMES]
    if real and not o["--allow-desktop"]:
        print(f"msi-bench: refusing to open windows on the Mac's screen (the {', '.join(real)} arm has only real Mac"
              " windows); --allow-desktop runs it anyway, --runtimes vmmate runs headless", file=sys.stderr)
        sys.exit(2)
    import compat  # noqa: PLC0415
    if not os.path.exists(compat.VMM):
        compat.VMM = os.path.expanduser("~/Projects/vmmate/target/release/vmmate")  # a worktree without a build
    apps = {x["id"]: x for x in cv1.suite()}
    want = o["--apps"].split(",")
    rts = o["--runtimes"].split(",")
    out = o["--out"] or os.path.join(cv1.HOME, "work/msi-bench", time.strftime("%Y%m%d-%H%M%S"))
    os.makedirs(out, exist_ok=True)
    rj = os.path.join(out, "results.json")
    results = []
    sess = {}
    try:
        for k, aid in enumerate(want):
            app = apps[aid]
            for rep in range(int(o["--reps"])):
                order = rts[(k + rep) % len(rts):] + rts[:(k + rep) % len(rts)]
                for rt in order:
                    while os.getloadavg()[0] > float(o["--max-load"]):
                        time.sleep(15)
                    if rt not in sess:
                        sess[rt] = open_session(cv1, rt, os.path.join(out, f"mcp-{rt.replace('=', '-')}.err"),
                                                o["--allow-desktop"])
                    r = run_unit(cv1, sess[rt], app, rt, rep, out)
                    results.append(r)
                    print(time.strftime("%H:%M:%S"), json.dumps({k2: r.get(k2) for k2 in
                          ("app", "runtime", "rep", "install_s", "cpu_s", "exit_code", "files_added", "error")}), flush=True)
                    json.dump({"date": time.strftime("%Y-%m-%d"), "results": results}, open(rj, "w"), indent=1)
    finally:
        for s in sess.values():
            s.close()
    print("msi-bench done", out)
    report(out)


def med(xs):
    xs = [x for x in xs if x is not None]
    return round(statistics.median(xs), 2) if xs else None


def summarize(results):
    g = {}
    for r in results:
        g.setdefault((r["app"], r["runtime"]), []).append(r)
    rows = []
    for (aid, rt), rs in sorted(g.items()):
        rows.append({"app": aid, "runtime": rt, "n": len(rs), "install_s": med([x.get("install_s") for x in rs]),
                     "cpu_s": med([x.get("cpu_s") for x in rs]), "boot_s": med([x.get("boot_s") for x in rs]),
                     "log_span_s": med([x.get("log_span_s") for x in rs]), "files": med([x.get("files_added") for x in rs]),
                     "mb": med([x.get("mb_added") for x in rs]), "exit": [x.get("exit_code") for x in rs]})
    return rows


def report(out):
    d = json.load(open(os.path.join(out, "results.json")))
    rows = summarize(d["results"])
    print("| app | runtime | n | boot s | install s | log span s | CPU s | files | MB | exit |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for x in rows:
        print(f"| {x['app']} | {x['runtime']} | {x['n']} | {x['boot_s']} | {x['install_s']} | {x['log_span_s']} | {x['cpu_s']} | "
              f"{x['files']} | {x['mb']} | {x['exit']} |")
    for r in d["results"]:
        print(f"{r['runtime']:9} {r['app']:12} rep{r['rep']} top CPU {list((r.get('cpu_by_proc') or {}).items())[:5]}")
        print(f"{'':22} slow actions {r.get('slow_actions')}")


def selftest():
    log = ("Action start 3:27:40: InstallInitialize.\nAction ended 3:27:40: InstallInitialize. Return value 1.\n"
           "Action start 3:27:41: InstallFiles.\nAction ended 3:27:50: InstallFiles. Return value 1.\n"
           "Action start 23:59:59: X.\nAction ended 0:00:02: X. Return value 3.\n")
    acts = parse_log(log)
    assert acts == [("InstallInitialize", 0, 1), ("InstallFiles", 9, 1), ("X", 3, 3)], acts
    rows = summarize([{"app": "a", "runtime": "vmmate", "install_s": 3, "cpu_s": 1},
                      {"app": "a", "runtime": "vmmate", "install_s": 5, "cpu_s": 2}])
    assert rows[0]["install_s"] == 4 and rows[0]["cpu_s"] == 1.5, rows
    # the CrossOver arm (real Mac windows) is refused without --allow-desktop: by the flag check before any unit,
    # and by compat-v1.session itself for any module caller
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    for argv in ([], ["--runtimes", "crossover"], ["--runtimes", "vmmate,winehq", "--reps", "1"]):
        try:
            with contextlib.redirect_stderr(io.StringIO()) as e:
                cmd_run(argv)
            raise AssertionError(f"msi-bench run {argv} was not refused")
        except SystemExit as x:
            assert x.code == 2 and "refusing" in e.getvalue(), (argv, x.code, e.getvalue())
    cv1 = load_cv1()
    for rt in ("crossover", "winehq"):
        try:
            open_session(cv1, rt, os.devnull)
            raise AssertionError(f"a {rt} session was not refused")
        except cv1.DesktopRefused:
            pass
    print("msi-bench selftest ok")


if __name__ == "__main__":
    av = sys.argv[1:]
    if av[:1] == ["--selftest"]:
        selftest()
    elif av[:1] == ["run"]:
        cmd_run(av[1:])
    elif av[:1] == ["report"] and len(av) == 2:
        report(av[1])
    else:
        sys.exit(__doc__)
