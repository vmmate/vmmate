#!/usr/bin/env python3 -I
"""Benchmark: vmmate vs CrossOver, repeated, interleaved, on a quiet machine.

For each run (default 5) and each app, both engines go in turn (the order alternates per
run so neither always goes first). Each engine gets a fresh environment from its base
(vmmate: `VMMATE_WINE_APP` engine, base win64-v2-full; CrossOver: comparison only, a
throwaway clone `vmmate-<id>` of the "vmmbase" bottle, never one of the user's own bottles), the app
is installed exactly as the compat suite does, then launched twice:

  cold: first launch in the freshly cloned environment (page cache and Rosetta's AOT
        cache may still be warm from earlier runs: purging them needs root);
  warm: second launch in the same environment after the first was closed and the
        environment fully stopped (wineserver and services gone).

Measured per launch (scripts/compat.py check_gui, `status` usage over every process of
the environment: app, Wine services, wineserver, launcher helpers):
  window_s      launch -> main window exists
  paint_s       launch -> window responsive with a non-blank client area
  cpu_to_window_s  CPU seconds of all environment processes from launch to window
  settle_s      launch -> environment quiet (compat.settle; games never are: capped)
  idle_cpu_pct  CPU % of all environment processes over 10 s once quiet
  footprint_mb  summed phys_footprint at settle (Activity Monitor "Memory")

Reported per (app, engine, phase): median, min, max and spread (max - min) per metric.

Quiet machine: before the bench and before every launch pair the 1-minute load average
and the busiest processes are checked (thresholds below). A busy machine is refused
unless --allow-noisy, which runs anyway and marks the results noisy; every result keeps
the load it ran under.

Usage:
  scripts/bench.py [--runs N] [--apps id,id] [--engines openwine,crossover]
                   [--allow-noisy] [--max-load X] [--label NAME] [--allow-desktop]
  scripts/bench.py check        # only print whether the machine is quiet
  scripts/bench.py selftest     # the desktop refusal (no controller)
The crossover engine (the default pair) opens real Mac windows: it needs --allow-desktop, else exit 2
before anything runs; --engines openwine runs headless.
Engines: openwine, crossover, or openwine@<services> to set env_create's `services`
(e.g. `--engines openwine,openwine@wine`: VMMate's lean services vs Wine's defaults).
Output: docs/compat/bench-<date>.md and .json (raw runs in ~/.vmmate/compat/bench/).
"""
import json
import os
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402

DEFAULT_APPS = ["notepadpp", "7zip", "heidisql", "vlc", "firefox", "cdda"]
# VMMATE_BASE: the open-Wine base (e.g. win64-v2-full-strip for the stripped engine).
BASES = {"openwine": os.environ.get("VMMATE_BASE", "win64-ref1-full"), "crossover": "vmmbase"}


def allowed_crossover_bottle(name):
    """Only this script's own base bottle or throwaway clones, never one of the user's own bottles."""
    return (bool(name) and os.path.basename(name) == name and ".." not in name
            and (name == "vmmbase" or name.startswith("vmmate-")))
METRICS = ["window_s", "paint_s", "cpu_to_window_s", "settle_s", "idle_cpu_pct", "footprint_mb"]
# Processes that mean another agent is building or running Windows apps.
HEAVY_NAMES = ("wine", "wineserver", "wine64", "wine-preloader", "rustc", "cargo", "clang", "ld", "cc1",
               "swift-frontend", "xcodebuild", "oahd-helper", ".exe")
DEFAULT_MAX_LOAD = max(2.0, os.cpu_count() * 0.15)  # 1-min load average
PROC_CPU_PCT = 20.0  # any single process above this is "busy"


def busy_processes(exclude_pids=()):
    """(pid, %cpu, rss MB, command) of processes that make timings noisy."""
    out = subprocess.run(["ps", "-Ao", "pid=,ppid=,pcpu=,rss=,comm="], capture_output=True, text=True).stdout
    me = os.getpid()
    rows = []
    for line in out.splitlines():
        parts = line.split(None, 4)
        if len(parts) < 5:
            continue
        pid, ppid, cpu, rss, comm = int(parts[0]), int(parts[1]), float(parts[2]), int(parts[3]), parts[4]
        if pid == me or ppid == me or pid in exclude_pids:
            continue
        base = os.path.basename(comm).lower()
        heavy = any(base == n or base.startswith(n + " ") or (n == ".exe" and base.endswith(".exe")) for n in HEAVY_NAMES)
        if cpu >= PROC_CPU_PCT or (heavy and cpu >= 2.0):
            rows.append((pid, cpu, round(rss / 1024), comm))
    return sorted(rows, key=lambda r: -r[1])


def foreign_wine():
    """Wine processes not started by this bench (other agents' environments)."""
    out = subprocess.run(["ps", "-Ao", "pid=,comm="], capture_output=True, text=True).stdout
    n = 0
    for line in out.splitlines():
        comm = line.split(None, 1)[-1].lower()
        if comm.endswith(".exe") or os.path.basename(comm).startswith("wine"):
            n += 1
    return n


def load_state(max_load):
    load1, load5, _ = os.getloadavg()
    busy = busy_processes()
    wine = foreign_wine()
    reasons = []
    if load1 > max_load:
        reasons.append(f"load average {load1:.1f} > {max_load:.1f}")
    if busy:
        reasons.append(f"{len(busy)} busy processes")
    if wine:
        reasons.append(f"{wine} Wine processes already running")
    return {"load1": round(load1, 2), "load5": round(load5, 2), "busy": busy[:12], "wine_procs": wine,
            "quiet": not reasons, "reasons": reasons}


def print_state(st):
    print(f"load average 1m {st['load1']} 5m {st['load5']}; Wine processes running: {st['wine_procs']}")
    for pid, cpu, mb, comm in st["busy"]:
        print(f"  busy: pid {pid} {cpu:5.1f}% CPU {mb:6d} MB  {comm[:100]}")
    print("machine is QUIET" if st["quiet"] else "machine is BUSY: " + "; ".join(st["reasons"]))


def launch_twice(phases):
    """A `gui` for compat.run_app: cold launch, full stop, warm launch, same environment."""
    def gui(s, app, eid, exe, r, outdir):
        for phase in ("cold", "warm"):
            if phase == "warm":
                s.call("stop", env=eid)
            pr = {k: r[k] for k in ("id", "name", "category", "toolkit", "display") if k in r}
            d = os.path.join(outdir, phase)
            os.makedirs(d, exist_ok=True)
            compat.check_gui(s, app, eid, exe, pr, d)
            phases[phase] = pr
            if pr.get("verdict") not in ("works", "works_with_gaps"):
                break
        r.update(phases.get("cold", {}))
        return r
    return gui


def summarize(vals):
    vals = [v for v in vals if isinstance(v, (int, float))]
    if not vals:
        return None
    return {"n": len(vals), "median": round(statistics.median(vals), 2), "min": round(min(vals), 2),
            "max": round(max(vals), 2), "spread": round(max(vals) - min(vals), 2)}


def kind(e):
    """Engine spec `openwine@wine` -> engine kind `openwine`."""
    return e.split("@", 1)[0]


def svc(e):
    """Engine spec `openwine@wine` -> env_create `services` ("wine"); None: the default."""
    return e.split("@", 1)[1] if "@" in e else None


def cmd_bench(argv):
    runs, apps, engines, allow_noisy, max_load, label = 5, DEFAULT_APPS, ["openwine", "crossover"], False, DEFAULT_MAX_LOAD, None
    allow_desktop = False
    it = iter(argv)
    for a in it:
        if a == "--allow-desktop":
            allow_desktop = True
        elif a == "--runs":
            runs = int(next(it))
        elif a == "--apps":
            apps = next(it).split(",")
        elif a == "--engines":
            engines = next(it).split(",")
        elif a == "--allow-noisy":
            allow_noisy = True
        elif a == "--max-load":
            max_load = float(next(it))
        elif a == "--label":
            label = next(it)
        else:
            sys.exit(f"unknown argument {a!r}\n{__doc__}")
    for e in engines:
        if kind(e) not in BASES:
            sys.exit(f"unknown engine {e!r} (openwine, crossover)")
        if kind(e) == "crossover" and not allowed_crossover_bottle(BASES[kind(e)]):
            sys.exit(f"refusing to use {BASES[kind(e)]!r} as a CrossOver base bottle")
    why = compat.desktop_refusal([kind(e) for e in engines], allow_desktop, "bench.py")
    if why:
        print(why + "; --engines openwine runs headless", file=sys.stderr)
        sys.exit(2)
    manifest = {a["id"]: a for a in json.load(open(compat.MANIFEST))["apps"]}
    missing = [a for a in apps if a not in manifest]
    if missing:
        sys.exit(f"unknown apps: {missing}")
    gui_apps = [manifest[a] for a in apps if "cli" not in manifest[a]["check"]]

    st = load_state(max_load)
    print_state(st)
    if not st["quiet"] and not allow_noisy:
        sys.exit("refusing to benchmark on a busy machine (wait, or --allow-noisy to run and flag the results)")
    noisy = not st["quiet"]

    stamp = time.strftime("%Y%m%d-%H%M%S")
    outdir = os.path.join(compat.RESULTS, "bench", stamp)
    os.makedirs(outdir, exist_ok=True)
    labels = {e: compat.engine_label(kind(e)) + ("@" + svc(e) if svc(e) else "") for e in engines}
    sessions = {e: compat.Session(kind(e), os.path.join(outdir, f"mcp-{e}.err"), allow_desktop=allow_desktop) for e in engines}
    for e, s in sessions.items():
        ok, out, _ = s.call("selftest")
        if not ok:
            sys.exit(f"{e}: selftest failed: {json.dumps(out)[:300]}")
    print(f"bench: {runs} runs x {len(gui_apps)} apps x {engines} -> {outdir}", flush=True)
    rows = []
    t_bench = time.monotonic()
    for run in range(runs):
        for app in gui_apps:
            order = engines if run % 2 == 0 else list(reversed(engines))
            for e in order:
                before = load_state(max_load)
                noisy = noisy or not before["quiet"]
                phases = {}
                d = os.path.join(outdir, f"{run}-{app['id']}-{e}")
                os.makedirs(d, exist_ok=True)
                try:
                    compat.SERVICES = svc(e)
                    r = compat.run_app(sessions[e], app, BASES[kind(e)], d, gui=launch_twice(phases))
                except Exception as ex:  # noqa: BLE001 - recorded as data
                    r = {"verdict": "harness_error", "reason": repr(ex)[:300]}
                    sessions[e].close()
                    sessions[e] = compat.Session(kind(e), os.path.join(outdir, f"mcp-{e}.err"), allow_desktop=allow_desktop)
                for phase in ("cold", "warm"):
                    pr = phases.get(phase) or {"verdict": r.get("verdict"), "reason": r.get("reason")}
                    row = {"run": run, "app": app["id"], "engine": labels[e], "engine_kind": e, "phase": phase,
                           "load1_before": before["load1"], "quiet_before": before["quiet"],
                           "busy_before": [c for _, _, _, c in before["busy"][:5]],
                           "leaked_procs": r.get("leaked_procs")}
                    row.update({k: pr.get(k) for k in METRICS + ["verdict", "stage", "reason", "footprint_roles_mb",
                                                                 "idle_cpu_roles", "cpu_to_window_roles", "env_procs",
                                                                 "env_procs_roles", "x86_64_procs", "rss_sum_mb", "services_mb"]})
                    rows.append(row)
                    with open(os.path.join(outdir, "runs.jsonl"), "a") as f:
                        f.write(json.dumps(row) + "\n")
                    print(f"  run {run} {app['id']:10s} {labels[e]:24s} {phase}: {row['verdict']} "
                          + " ".join(f"{k}={row[k]}" for k in METRICS if row.get(k) is not None)
                          + f" (load {before['load1']})", flush=True)
    for s in sessions.values():
        s.close()
    after = load_state(max_load)
    noisy = noisy or not after["quiet"]
    write_report(rows, engines, labels, gui_apps, runs, st, after, noisy, stamp, label,
                 round(time.monotonic() - t_bench))


def write_report(rows, engines, labels, apps, runs, before, after, noisy, stamp, label, secs):
    summary = []
    for app in apps:
        for e in engines:
            for phase in ("cold", "warm"):
                rs = [r for r in rows if r["app"] == app["id"] and r["engine_kind"] == e and r["phase"] == phase]
                ok = [r for r in rs if r.get("verdict") in ("works", "works_with_gaps")]
                summary.append({"app": app["id"], "engine": labels[e], "phase": phase, "runs": len(rs), "ok": len(ok),
                                **{m: summarize([r.get(m) for r in ok]) for m in METRICS}})
    loads = [r["load1_before"] for r in rows]
    doc = {"stamp": stamp, "label": label, "noisy": noisy, "runs": runs, "seconds": secs,
           "engines": labels, "apps": [a["id"] for a in apps],
           "load": {"before": before, "after": after,
                    "per_launch_load1": {"min": min(loads, default=None), "median": statistics.median(loads) if loads else None,
                                         "max": max(loads, default=None)}},
           "machine": {"cpus": os.cpu_count(), "model": subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"],
                                                                        capture_output=True, text=True).stdout.strip()},
           "summary": summary, "raw": rows}
    name = f"bench-{stamp[:8]}" + (f"-{label}" if label else "")
    os.makedirs(compat.DOCS, exist_ok=True)
    jpath = os.path.join(compat.DOCS, name + ".json")
    json.dump(doc, open(jpath, "w"), indent=1)

    def cell(sm):
        if not sm:
            return "-"
        return f"{sm['median']} ({sm['min']}-{sm['max']})"

    lines = [f"# Benchmark {stamp}" + (f" ({label})" if label else ""), ""]
    if noisy:
        lines += ["**NOISY: the machine was busy during this benchmark; timings and CPU figures are not a fair"
                  " measurement. Re-run on a quiet machine before drawing conclusions.**", ""]
    lines += [f"Generated by `scripts/bench.py`: {runs} runs per engine, interleaved (engine order alternates per run),"
              f" cold + warm launch per run, {secs} s total. Machine: {doc['machine']['model']}, {os.cpu_count()} CPUs.",
              f"Engines: " + ", ".join(f"`{v}`" for v in labels.values()) + ". CrossOver is a comparison-only reference"
              " (throwaway clones of the `vmmbase` bottle).",
              "",
              f"Load: before {before['load1']} (1 min) with {before['wine_procs']} foreign Wine processes;"
              f" per launch 1-min load min/median/max {doc['load']['per_launch_load1']['min']} /"
              f" {doc['load']['per_launch_load1']['median']} / {doc['load']['per_launch_load1']['max']};"
              f" after {after['load1']}.", ""]
    if before["busy"]:
        lines += ["Busy at start: " + "; ".join(f"{c[:60]} {cpu:.0f}%" for _, cpu, _, c in before["busy"][:8]), ""]
    lines += ["Cells: median (min-max) over successful launches. cold = first launch in a fresh clone; warm = second"
              " launch in the same clone after a full stop. CPU and memory cover every process of the environment"
              " (app, Wine services, wineserver, launcher helpers). memory = summed phys_footprint (Activity Monitor's"
              " Memory); x86_64 processes include Rosetta's runtime and JIT buffers.", "",
              "| App | Engine | phase | ok | window s | paint s | CPU s to window | idle CPU % | memory MB |",
              "|---|---|---|---|---|---|---|---|---|"]
    for sm in summary:
        lines.append(f"| {sm['app']} | {sm['engine']} | {sm['phase']} | {sm['ok']}/{sm['runs']} | {cell(sm['window_s'])} |"
                     f" {cell(sm['paint_s'])} | {cell(sm['cpu_to_window_s'])} | {cell(sm['idle_cpu_pct'])} |"
                     f" {cell(sm['footprint_mb'])} |")
    roles = {}
    for r in rows:
        if r.get("footprint_roles_mb") and r["phase"] == "cold":
            roles.setdefault((r["app"], r["engine"]), []).append(r["footprint_roles_mb"])
    if roles:
        lines += ["", "Memory by role (cold, median MB): app / wine_services / wineserver / helpers", "",
                  "| App | Engine | app | wine_services | wineserver | helpers |", "|---|---|---|---|---|---|"]
        for (a, e), rs in roles.items():
            med = {k: statistics.median([x.get(k, 0) for x in rs]) for k in ("app", "wine_services", "wineserver", "helpers")}
            lines.append(f"| {a} | {e} | {med['app']:.0f} | {med['wine_services']:.0f} | {med['wineserver']:.0f} | {med['helpers']:.0f} |")
    svcs = {}
    for r in rows:
        if r.get("services_mb") and r["phase"] == "cold":
            per = {}
            for prog, mb in r["services_mb"]:
                per.setdefault(prog, []).append(mb)
            svcs.setdefault((r["app"], r["engine"]), []).append(per)
    if svcs:
        lines += ["", "Wine services (cold, median MB per program; xN = processes)", "",
                  "| App | Engine | services |", "|---|---|---|"]
        for (a, e), runs_ in svcs.items():
            progs = sorted({p for per in runs_ for p in per})
            cells = []
            for p in progs:
                tot = statistics.median([sum(per.get(p, [0])) for per in runs_])
                n = max(len(per.get(p, [])) for per in runs_)
                cells.append((tot, f"{p}{f' x{n}' if n > 1 else ''} {tot:.0f}"))
            lines.append(f"| {a} | {e} | {', '.join(c for _, c in sorted(cells, reverse=True))} |")
    fails = [r for r in rows if r.get("verdict") not in ("works", "works_with_gaps")]
    if fails:
        lines += ["", "Failed launches:", ""] + [f"- run {r['run']} {r['app']} {r['engine']} {r['phase']}: {r.get('verdict')}"
                                                   f" {r.get('stage') or ''} {(r.get('reason') or '')[:120]}" for r in fails]
    lines += ["", f"Raw data: `{os.path.basename(jpath)}`.", ""]
    mpath = os.path.join(compat.DOCS, name + ".md")
    open(mpath, "w").write("\n".join(lines))
    print("\n".join(lines))
    print(f"wrote {mpath} and {jpath}")


def selftest():
    """The desktop refusal: the default engines (openwine, crossover) and any crossover run exit 2 before anything
    runs unless --allow-desktop."""
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    for argv in ([], ["--engines", "crossover", "--runs", "1"], ["--engines", "openwine,crossover", "--allow-noisy"]):
        try:
            with contextlib.redirect_stderr(io.StringIO()) as err:
                cmd_bench(argv)
            raise AssertionError(f"bench.py {argv} was not refused")
        except SystemExit as x:
            assert x.code == 2 and "refusing" in err.getvalue(), (argv, x.code, err.getvalue())
    print("bench selftest ok")


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "selftest":
        selftest()
        sys.exit(0)
    if len(sys.argv) > 1 and sys.argv[1] == "check":
        st = load_state(DEFAULT_MAX_LOAD)
        print_state(st)
        sys.exit(0 if st["quiet"] else 1)
    cmd_bench(sys.argv[1:])
