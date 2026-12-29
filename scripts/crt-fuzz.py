#!/usr/bin/env python3 -I
"""CRT differential fuzzer driver: tests/engine/crtfuzz.c on every face, in one fresh
environment with vmmate's ucrtbase.dll and msvcrt.dll installed (scripts/build-module.py).

  scripts/crt-fuzz.py [--faces aarch64,arm64ec,i386] [--seed N] [--iters N] [--runs N]
        [--no-build] [--keep] [--save DIR] [--timeout SECS] [--bench N] [--vmm PATH] [--modstats]

Native faces (aarch64, arm64ec): `crtfuzz.exe diff SEED ITERS`, our DLL against Wine's copy
(`*_wine.dll`) in the same process: return value, output bytes, errno, invalid-parameter-handler
calls. --runs N repeats with seeds SEED..SEED+N-1.
i386 (the emulator binds `_stricmp`/`_strnicmp` natively): `crtfuzz.exe trace` twice, with the
binding on and with VMMATE_X86_NDLL_CRT_FOLD=0; the per-1000-case hashes must agree.
Prints the fuzzer's summary lines and its MISMATCH lines, then CRT-FUZZ DONE: <execs> execs,
<n> mismatch(es) (exit 1 on a mismatch, a crash or a missing summary).
--modstats: each native run with VMMATE_MODSTATS; prints, per DLL and face, the served (rust) and declined
(fallback) calls of the case-insensitive family (a decline is compared against Wine's copy by itself).
"""
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
PROBE = os.path.join(ROOT, "tests", "engine", "crtfuzz.c")
CC = {"aarch64": ("aarch64-w64-mingw32-clang", "crtfuzz_a64.exe"),
      "arm64ec": ("x86_64-w64-mingw32-clang", "crtfuzz_x64.exe"),
      "i386": ("i686-w64-mingw32-clang", "crtfuzz_x86.exe")}
MODULES = ("ucrtbase", "msvcrt")


def load_builder():
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(HERE, "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def bench(n, faces, wine_run, mingw, work, drive_c):
    """`crtprobe.exe bench` n times per face, Wine's DLLs (builtin) and ours (native) alternating,
    each run only at a 1-minute load average under 3 (waits up to 20 minutes, else skips the run).
    Prints the median ns per call of the memory rows."""
    import statistics
    import time
    rows = {}
    for face in faces:
        cc = CC[face][0]
        exe = f"crtprobe_{face}.exe"
        subprocess.run([os.path.join(mingw, cc), "-O1", "-o", os.path.join(drive_c, exe),
                        os.path.join(ROOT, "tests", "engine", "crtprobe.c")], check=True)
        for i in range(n):
            for impl, ov in (("wine", "b"), ("ours", "n,b")):
                t0 = time.time()
                while os.getloadavg()[0] >= 3 and time.time() - t0 < 1200:
                    time.sleep(15)
                load = os.getloadavg()[0]
                if load >= 3:
                    print(f"bench {face} {impl} run {i}: skipped, load {load:.2f}", flush=True)
                    continue
                out = wine_run(["C:\\" + exe, "bench"], {"WINEDLLOVERRIDES": f"ucrtbase,msvcrt={ov}"},
                               tag=f"bench-{face}-{impl}-{i}")
                print(f"bench {face} {impl} run {i}: load {load:.2f}, {out.splitlines()[-1] if out else ''}",
                      flush=True)
                for m in re.finditer(r"^time (\S+) (\S+) ([\d.]+)$", out, re.M):
                    rows.setdefault((face, m.group(1), m.group(2), impl), []).append(float(m.group(3)))
    names = sorted({(f, d, r) for (f, d, r, _) in rows if r.lstrip("_").startswith(("mem", "str", "wcs"))})
    for f, d, r in names:
        w, o = rows.get((f, d, r, "wine"), []), rows.get((f, d, r, "ours"), [])
        if w and o:
            mw, mo = statistics.median(w), statistics.median(o)
            print(f"bench {f:7} {d:12} {r:22} wine {mw:9.1f} ns  ours {mo:9.1f} ns  x{mw / mo:5.2f}  (n={len(o)})",
                  flush=True)


def main():
    a = sys.argv[1:]
    if "-h" in a or "--help" in a:
        sys.exit(__doc__)
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    faces = opt("--faces", "aarch64,arm64ec,i386").split(",")
    seed = int(opt("--seed", "1"))
    iters = int(opt("--iters", "20000"))
    runs = int(opt("--runs", "1"))
    vflag = ["v"] if "--verbose" in a else []
    timeout = int(opt("--timeout", "1500"))
    native = [f for f in faces if f != "i386"]
    bm = load_builder()
    app = os.environ.get("VMMATE_WINE_APP") or bm.default_engine()
    os.environ["VMMATE_WINE_APP"] = app
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    unitrun.no_lan(wine)
    manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    outs = {m: os.path.join(bm.TGT, "modules", m) for m in MODULES}
    if native and "--no-build" not in a:
        for m in MODULES:
            bm.build(m, f"vmmate-{m}", native, outs[m], app)
    mingw = bm.mingw_bin()
    work = tempfile.mkdtemp(prefix="crt-fuzz-")
    for face in faces:
        cc, exe = CC[face]
        subprocess.run([os.path.join(mingw, cc), "-O1", "-o", os.path.join(work, exe), PROBE], check=True)
    # the controller for env_create (--vmm: another checkout's build, e.g. a lane worktree without one)
    vmm = os.path.expanduser(opt("--vmm", compat.VMM))
    s = compat.Session("openwine", os.path.join(work, "mcp.err"), argv=[vmm, "mcp"])
    ok, env, _ = s.call("env_create", base=opt("--base", "win64-ref1"))
    if not ok:
        sys.exit(f"env_create failed: {env}")
    prefix = os.path.realpath(env["dir"])
    drive_c = os.path.join(prefix, "drive_c")
    run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
               "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **manifest.get("env", {})}
    failures = 0
    total_execs = 0
    total_mism = 0
    save = opt("--save")
    if save:
        os.makedirs(save, exist_ok=True)

    def wine_run(args, extra=None, tag="run"):
        log = os.path.join(work, f"{tag}.out")
        with open(log, "w") as fh:
            try:
                subprocess.run([wine, *args], env={**run_env, **(extra or {})}, cwd=drive_c, stdout=fh,
                               stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, timeout=timeout)
            except subprocess.TimeoutExpired:
                fh.write("\nTIMEOUT\n")
        text = open(log, errors="replace").read()
        if save:
            shutil.copy(log, os.path.join(save, f"{tag}.out"))
        return text

    def summary(tag, text):
        nonlocal failures, total_execs, total_mism
        lines = text.splitlines()
        done = bool(lines) and lines[-1].strip() == "done"
        ex = sum(int(m.group(1)) for m in re.finditer(r"^fuzz \S+ \S+ execs (\d+)", text, re.M))
        mi = sum(int(m.group(1)) for m in re.finditer(r"mismatches (\d+)$", text, re.M))
        total_execs += ex
        total_mism += mi
        for line in lines:
            if line.startswith(("fuzz ", "known ", "check ", "HEAPBAD")) or (line.startswith("MISMATCH") and mi):
                print(f"  {tag}: {line}"[:600], flush=True)
        if not done:
            failures += 1
            print(f"FAIL  {tag}: no completion marker (crash or timeout); tail: {text[-400:]!r}", flush=True)
        elif mi:
            failures += 1
            print(f"FAIL  {tag}: {mi} mismatch(es) in {ex} execs", flush=True)
        else:
            print(f"PASS  {tag}: {ex} execs, 0 mismatches", flush=True)

    try:
        for face in faces:
            shutil.copy(os.path.join(work, CC[face][1]), drive_c)
        wine_run(["reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                  "/d", "0", "/f"])
        if "i386" in faces:
            for r in range(runs):
                sd = str(seed + r)
                on = wine_run(["C:\\" + CC["i386"][1], "trace", sd, str(iters), *vflag], tag=f"i386-trace-fold-{sd}")
                off = wine_run(["C:\\" + CC["i386"][1], "trace", sd, str(iters), *vflag],
                               {"VMMATE_X86_NDLL_CRT_FOLD": "0"}, tag=f"i386-trace-nofold-{sd}")
                t_on = [x for x in on.splitlines() if x.startswith(("trace", "fuzz"))]
                t_off = [x for x in off.splitlines() if x.startswith(("trace", "fuzz"))]
                ok = on.rstrip().endswith("done") and off.rstrip().endswith("done") and t_on == t_off
                ex = sum(int(m.group(1)) for m in re.finditer(r"^fuzz \S+ \S+ execs (\d+)", on, re.M))
                total_execs += ex
                if not ok:
                    failures += 1
                    diff = next((f"{x} != {y}" for x, y in zip(t_on, t_off) if x != y), "length/marker")
                    print(f"FAIL  i386 seed {sd}: binding on/off traces differ: {diff}", flush=True)
                else:
                    print(f"PASS  i386 seed {sd}: {ex} execs, binding on/off traces identical", flush=True)
        if native:
            for m in MODULES:
                bm.install(outs[m], prefix)
                wine_run(["reg", "add", "HKCU\\Software\\Wine\\DllOverrides", "/v", m, "/d", "native,builtin", "/f"])
            subprocess.run([os.path.join(os.path.dirname(wine), "wineserver"), "-k"], env=run_env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
            if opt("--bench"):
                bench(int(opt("--bench")), native, wine_run, mingw, work, drive_c)
            for face in native:
                # Wine's wide-integer heap overrun (engine patch 0218): compare those calls only
                # when Wine's copy is fixed; the probe's process may end with a broken heap
                probe = wine_run(["C:\\" + CC[face][1], "heapprobe"], tag=f"{face}-heapprobe")
                fixed = "overrun" not in probe and probe.rstrip().endswith("done")
                print(f"  {face}: Wine's wide-integer heap overrun "
                      f"{'fixed: compared' if fixed else 'present: those calls run on ours only'}", flush=True)
                for r in range(runs):
                    sd = str(seed + r)
                    env_x = {"CRTFUZZ_WINE_WIDE_INT_HEAP": "0" if fixed else "1"}
                    stats = os.path.join(drive_c, "modstats")
                    if "--modstats" in a:
                        shutil.rmtree(stats, ignore_errors=True)
                        os.makedirs(stats)
                        env_x["VMMATE_MODSTATS"] = "C:\\modstats"
                    out = wine_run(["C:\\" + CC[face][1], "diff", sd, str(iters), *vflag], env_x,
                                   tag=f"{face}-diff-{sd}")
                    if "--modstats" in a:
                        for fn in sorted(os.listdir(stats)):
                            for line in open(os.path.join(stats, fn), errors="replace"):
                                f = line.split()
                                if len(f) == 4 and "icmp" in f[0]:
                                    print(f"  {face} seed {sd}: modstats {fn.split('-')[0]} {f[0]} rust {f[1]} "
                                          f"fallback {f[2]}", flush=True)
                    if "wine=(itself)" in out:
                        failures += 1
                        print(f"FAIL  {face}: Wine's copy not loaded (not installed?)", flush=True)
                    summary(f"{face} seed {sd}", out)
    finally:
        if "--keep" in a:
            print(f"kept environment {env['env']} ({prefix})")
        else:
            s.cleanup_call("env_destroy", env=env["env"])
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    print(f"CRT-FUZZ DONE: {total_execs} execs, {total_mism} mismatch(es), {failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
