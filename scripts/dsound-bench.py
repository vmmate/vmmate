#!/usr/bin/env python3 -I
"""DirectSound mixing microbench: tests/engine/dsbench.c with vmmate's dsound module
(scripts/build-module.py dsound) installed in one fresh environment, sides per arch:
  wine        VMMATE_AUDIO=0: Wine's dsound and driver (the module declines every call)
  wine-ds     VMMATE_AUDIO=1 VMMATE_DSOUND_WINE=*: Wine's dsound on vmmate's driver (isolates the mixer)
  rust        VMMATE_AUDIO=1: vmmate's dsound and driver (i386: the kernel bound natively)
  rust-emu    x86 only, VMMATE_AUDIO=1 VMMATE_X86_NDLL_AUDIO=0: vmmate's kernel translated

  scripts/dsound-bench.py [--engine NAME|Wine.app] [--base B] [--module DIR] [--buffers 1,8]
                          [--seconds 5] [--rate 44100] [--arch x64,x86] [--runs 2] [--json FILE]
                          [--env K=V,K=V]  (every side, e.g. VMMATE_AUDIO_LOWLAT=1)

Needs VMMATE_TEST_RENDER_AUDIO=1 (it plays to the default output: a -80 dBFS sine, inaudible) and
the engine with vmmate's driver (scripts/build-audio.sh). Prints one row per run, then DSOUND-BENCH DONE, or DSOUND-BENCH FAILED (exit 1) when a run printed no
completion line.
"""
import json
import os
import resource
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
MINGW = os.path.expanduser("~/.vmmate/toolchains/llvm-mingw-20261006/bin")
CC = {"x64": "x86_64-w64-mingw32-clang", "x86": "i686-w64-mingw32-clang"}
SIDES = [("wine", {"VMMATE_AUDIO": "0"}),
         ("wine-ds", {"VMMATE_AUDIO": "1", "VMMATE_DSOUND_WINE": "*"}),
         ("rust", {"VMMATE_AUDIO": "1"}),
         ("rust-emu", {"VMMATE_AUDIO": "1", "VMMATE_X86_NDLL_AUDIO": "0"})]


def main():
    a = sys.argv[1:]
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    if os.environ.get("VMMATE_TEST_RENDER_AUDIO") != "1":
        sys.exit("dsound-bench: plays to the default output; set VMMATE_TEST_RENDER_AUDIO=1 (07:00-22:30)")
    eng = opt("--engine", "wine-arm64x-wow-wx7")
    app = eng if eng.endswith(".app") else os.path.expanduser(f"~/.vmmate/engines/{eng}/Wine.app")
    os.environ["VMMATE_WINE_APP"] = app
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    server = wine.replace("bin/wine", "bin/wineserver")
    unitrun.no_lan(wine)
    manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    module = os.path.abspath(opt("--module", os.path.join(ROOT, "target/modules/dsound")))
    archs = opt("--arch", "x64,x86").split(",")
    bufs = [int(x) for x in opt("--buffers", "1,8").split(",")]
    secs, rate, runs = opt("--seconds", "5"), opt("--rate", "44100"), int(opt("--runs", "2"))
    entries = [kv for kv in opt("--env", "").split(",") if kv]
    if any("=" not in kv for kv in entries):
        sys.exit(f"dsound-bench: --env takes K=V entries: {entries}")
    bench_env = dict(kv.split("=", 1) for kv in entries)
    work = tempfile.mkdtemp(prefix="dsound-bench-")
    for ar in archs:
        subprocess.run([os.path.join(MINGW, CC[ar]), "-O2", "-o", os.path.join(work, f"dsbench_{ar}.exe"),
                        os.path.join(ROOT, "tests/engine/dsbench.c"), "-ldsound", "-ldxguid"], check=True)
    s = compat.Session("openwine", os.path.join(work, "mcp.err"))
    ok, env, _ = s.call("env_create", base=opt("--base", "win64-ref1"))
    if not ok:
        sys.exit(f"env_create failed: {env}")
    prefix = os.path.realpath(env["dir"])
    drive_c = os.path.join(prefix, "drive_c")
    run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
               "VMMATE_X86_TC": "0",
               "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **manifest.get("env", {})}
    run_env.update(bench_env)
    rows = []
    try:
        for ar in archs:
            shutil.copy(os.path.join(work, f"dsbench_{ar}.exe"), drive_c)
        # the module as winetest.py installs it: the environment's server stopped first (a running one
        # serves files it opened before from its cache), the override written into user.reg
        import importlib.util  # noqa: PLC0415
        spec = importlib.util.spec_from_file_location("bm", os.path.join(HERE, "build-module.py"))
        bm = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(bm)
        for flag in ("-k", "-w"):
            subprocess.run([server, flag], env={"WINEPREFIX": prefix}, capture_output=True, timeout=60)
        bm.install(module, prefix)
        bm.set_override(prefix, "dsound")
        subprocess.run([wine, "reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t",
                        "REG_DWORD", "/d", "0", "/f"], env=run_env, cwd=drive_c, capture_output=True, timeout=120)
        subprocess.run([server, "-w"], env={"WINEPREFIX": prefix}, timeout=300)
        for ar in archs:
            for n in bufs:
                for side, extra in SIDES:
                    if side == "rust-emu" and ar != "x86":
                        continue
                    for r in range(runs):
                        ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)
                        p = subprocess.run([wine, f"C:\\dsbench_{ar}.exe", str(n), secs, rate],
                                           env={**run_env, **extra}, cwd=drive_c, capture_output=True, text=True,
                                           errors="replace", timeout=int(secs) + 180)
                        subprocess.run([server, "-w"], env={"WINEPREFIX": prefix}, timeout=300)
                        ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
                        host_ms = ((ru1.ru_utime - ru0.ru_utime) + (ru1.ru_stime - ru0.ru_stime)) * 1000
                        kv = {"arch": ar, "buffers": n, "side": side, "run": r, "host_cpu_ms": round(host_ms, 1),
                              "env": bench_env}
                        for line in p.stdout.splitlines():
                            for tok in line.split():
                                if "=" in tok:
                                    k, v = tok.split("=", 1)
                                    kv[k] = v
                        kv["done"] = "DSBENCH DONE" in p.stdout
                        if not kv["done"]:
                            kv["tail"] = (p.stdout + p.stderr)[-600:]
                        rows.append(kv)
                        print(json.dumps(kv), flush=True)
    finally:
        s.cleanup_call("env_destroy", env=env["env"])
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    if opt("--json"):
        json.dump(rows, open(opt("--json"), "w"), indent=1)
    cols = ["arch", "buffers", "side", "create_ms", "cpu_ms", "cpu_pct", "host_cpu_ms", "pos_moves", "of"]
    print(" | ".join(cols))
    for r in rows:
        print(" | ".join(str(r.get(c, "-")) for c in cols))
    failed = sum(not r["done"] for r in rows)
    if failed:
        print(f"DSOUND-BENCH FAILED: {failed} of {len(rows)} runs printed no DSBENCH DONE")
        sys.exit(1)
    print("DSOUND-BENCH DONE")


if __name__ == "__main__":
    main()
