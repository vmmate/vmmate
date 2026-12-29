#!/usr/bin/env python3 -I
"""Audio render microbench: tests/engine/audiobench.c on Wine's CoreAudio driver
(VMMATE_AUDIO=0) and vmmate's Rust engine (VMMATE_AUDIO=1), x64 and i386, in one fresh environment
of an engine that has the Rust engine installed (scripts/build-audio.sh <Wine.app>).

  scripts/audio-bench.py [--engine NAME|Wine.app] [--base B] [--streams 1,4,16] [--seconds 5]
                         [--rate 44100] [--arch x64,x86] [--runs 1] [--json FILE] [--env K=V,K=V]

Prints one table row per (arch, streams, side), then AUDIO-BENCH DONE, or AUDIO-BENCH FAILED (exit 1)
when a run printed no completion line. Plays a -80 dBFS sine (silent
to the ear) on the default output device; output only, no capture device is opened. --env sets
variables for both sides (e.g. VMMATE_AUDIO_LOWLAT=1, AUDIOBENCH_PERIOD_FRAMES=240).
"""
import json
import resource
import os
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


def main():
    a = sys.argv[1:]
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    eng = opt("--engine", "wine-arm64x-wow-wx7")
    app = eng if eng.endswith(".app") else os.path.expanduser(f"~/.vmmate/engines/{eng}/Wine.app")
    os.environ["VMMATE_WINE_APP"] = app
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    unitrun.no_lan(wine)
    manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    archs = opt("--arch", "x64,x86").split(",")
    streams = [int(x) for x in opt("--streams", "1,4,16").split(",")]
    secs, rate, runs = opt("--seconds", "5"), opt("--rate", "44100"), int(opt("--runs", "1"))
    entries = [kv for kv in opt("--env", "").split(",") if kv]
    if any("=" not in kv for kv in entries):
        sys.exit(f"audio-bench: --env takes K=V entries: {entries}")
    bench_env = dict(kv.split("=", 1) for kv in entries)
    work = tempfile.mkdtemp(prefix="audio-bench-")
    for ar in archs:
        subprocess.run([os.path.join(MINGW, CC[ar]), "-O2", "-o", os.path.join(work, f"audiobench_{ar}.exe"),
                        os.path.join(ROOT, "tests/engine/audiobench.c"), "-lole32", "-luuid"], check=True)
    s = compat.Session("openwine", os.path.join(work, "mcp.err"))
    ok, env, _ = s.call("env_create", base=opt("--base", "win64-ref1"))
    if not ok:
        sys.exit(f"env_create failed: {env}")
    prefix = os.path.realpath(env["dir"])
    drive_c = os.path.join(prefix, "drive_c")
    run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
               "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **manifest.get("env", {})}
    run_env.update(bench_env)
    rows = []
    try:
        for ar in archs:
            shutil.copy(os.path.join(work, f"audiobench_{ar}.exe"), drive_c)
        subprocess.run([wine, "reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t",
                        "REG_DWORD", "/d", "0", "/f"], env=run_env, cwd=drive_c, capture_output=True, timeout=120)
        for ar in archs:
            for n in streams:
                for side, extra in (("wine", {"VMMATE_AUDIO": "0"}), ("rust", {"VMMATE_AUDIO": "1"})):
                    for r in range(runs):
                        ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)
                        p = subprocess.run([wine, f"C:\\audiobench_{ar}.exe", str(n), secs, rate],
                                           env={**run_env, **extra}, cwd=drive_c, capture_output=True, text=True,
                                           errors="replace", timeout=int(secs) + 120)
                        ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
                        host_ms = ((ru1.ru_utime - ru0.ru_utime) + (ru1.ru_stime - ru0.ru_stime)) * 1000
                        # the whole wine process (start-up included): compare sides, not absolutes
                        kv = {"arch": ar, "streams": n, "side": side, "run": r, "host_cpu_ms": round(host_ms, 1),
                              "env": bench_env}
                        for line in p.stdout.splitlines():
                            for tok in line.split():
                                if "=" in tok:
                                    k, v = tok.split("=", 1)
                                    kv[k] = v
                        kv["done"] = "AUDIOBENCH DONE" in p.stdout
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
    cols = ["arch", "streams", "side", "isformatsupported_us", "initialize_ms", "first_event_ms", "event_gap_ms",
            "event_gap_sd_ms", "cpu_pct", "host_cpu_ms", "underruns", "position_steps", "stream_latency_ms"]
    print(" | ".join(cols))
    for r in rows:
        print(" | ".join(str(r.get(c, "-")) for c in cols))
    failed = sum(not r["done"] for r in rows)
    if failed:
        print(f"AUDIO-BENCH FAILED: {failed} of {len(rows)} runs printed no AUDIOBENCH DONE")
        sys.exit(1)
    print("AUDIO-BENCH DONE")


if __name__ == "__main__":
    main()
