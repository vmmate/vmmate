#!/usr/bin/env python3 -I
"""Per-process memory floor of a Wine environment, stage by stage.

Runs tests/engine/floor.c in a fresh vmmate environment through the controller (same launch
path as the compat suite) and, at each stage of the probe, measures every process of the
environment from macOS: phys_footprint (`status` usage), `vmmap --summary` (regions by
dirty + swapped size, which is what phys_footprint counts) and the loaded macOS images.

  stage 0  idle console process (kernel32 + UCRT)
  stage 1  user32 + gdi32 loaded
  stage 2  first display query (display driver + display configuration)
  stage 3  first window shown and painted

Usage: VMMATE_WINE_APP=<Wine.app> scripts/mem-floor.py [--base NAME] [--runs N] [--out DIR] [--vmmap] [--hold STAGE]
       scripts/mem-floor.py notepad --engines <A Wine.app>,<B Wine.app> [--runs N] [--base NAME]
         (interleaved A/B of Wine's notepad: environment footprint once quiet, per process)
--hold keeps the environment at STAGE until DIR/release exists.
Prints medians per stage and process; raw vmmap output goes to DIR (default: a temp dir).
The environment is always destroyed. Never attaches a debugger (vmmap reads the task's
region list only).
"""
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402
import guestio  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(ROOT, "tests", "engine", "floor.c")
CC = "x86_64-w64-mingw32-gcc"
STAGES = 4
HOLD = None


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def vmmap_summary(pid):
    """(footprint MB, [(region type, dirty+swapped MB)]) from `vmmap --summary`."""
    out = subprocess.run(["vmmap", "--summary", str(pid)], capture_output=True, text=True).stdout
    fp = None
    m = re.search(r"Physical footprint:\s+([\d.]+)([KMG])", out)
    if m:
        fp = float(m.group(1)) * {"K": 1 / 1024, "M": 1, "G": 1024}[m.group(2)]
    regions = []
    # REGION TYPE  VIRTUAL  RESIDENT  DIRTY  SWAPPED  VOLATILE  NONVOL  EMPTY  COUNT
    for line in out.splitlines():
        cols = re.split(r"\s{2,}", line.strip())
        if len(cols) >= 9 and re.match(r"^[\d.]+[KMG]$", cols[3] or "") and cols[0] not in ("TOTAL", "REGION TYPE"):
            def mb(s):
                return float(s[:-1]) * {"K": 1 / 1024, "M": 1, "G": 1024}[s[-1]] if re.match(r"^[\d.]+[KMG]$", s) else 0.0
            regions.append((cols[0], round(mb(cols[3]) + mb(cols[4]), 2)))
    regions.sort(key=lambda r: -r[1])
    return fp, regions, out


def env_procs(s, eid):
    ok, st, _ = s.call("status", env=eid)
    u = ((st.get("status") or [{}])[0]).get("usage") or {}
    return [(p["pid"], p.get("program") or p["role"], p["role"], p["footprint_bytes"] / 1e6, p.get("cpu_s", 0.0))
            for p in u.get("top", [])]


def wait_file(path, timeout=60, guest=None):
    """`path` exists (a host path, or with `guest` a name in that GuestDir, seen without following links)."""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if (guest.lstat(path) is not None) if guest else os.path.exists(path):
            return True
        time.sleep(0.1)
    return False


def fonts_of(sync, outdir, run):
    """fonts.txt (and faces.txt copied into the results) of the guest's sync folder: regular files
    only, capped (scripts/guestio.py)."""
    fonts = sync.read("fonts.txt", 1 << 20)
    if not fonts:
        return None
    sync.copy_out("faces.txt", os.path.join(outdir, f"run{run}-faces.txt"), 16 << 20)
    return fonts.strip()


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        drive_c = os.path.join(tmp, "drive_c")
        os.makedirs(os.path.join(drive_c, "floor"))
        sync = guestio.GuestDir(drive_c, ("floor",))
        host = os.path.join(tmp, "host")
        os.makedirs(host)
        secret = os.path.join(host, "zshrc")
        open(secret, "w").write("host")
        os.symlink(secret, os.path.join(sync.path, "go0"))
        sync.write("go0", b"")
        assert open(secret).read() == "host", "a linked go file is replaced, not written through"
        os.symlink(secret, os.path.join(sync.path, "fonts.txt"))
        assert fonts_of(sync, tmp, 0) is None
        os.unlink(os.path.join(sync.path, "fonts.txt"))
        os.mkfifo(os.path.join(sync.path, "fonts.txt"))
        assert fonts_of(sync, tmp, 0) is None, "a FIFO is refused without blocking"
        os.unlink(os.path.join(sync.path, "fonts.txt"))
        sync.write("fonts.txt", "12 fonts\n")
        os.symlink(secret, os.path.join(sync.path, "faces.txt"))
        assert fonts_of(sync, tmp, 0) == "12 fonts" and not os.path.exists(os.path.join(tmp, "run0-faces.txt"))
        assert wait_file("fonts.txt", 1, sync) and not wait_file("at9", 0.2, sync)
        # the folder swapped for a link: writes fail, nothing is read through it
        os.rename(sync.path, sync.path + ".old")
        os.symlink(host, sync.path)
        try:
            sync.write("go1", b"")
            raise AssertionError("a write through a linked folder was accepted")
        except RuntimeError:
            pass
        assert os.listdir(host) == ["zshrc"] and not wait_file("zshrc", 0.2, sync)
    print("mem-floor selftest ok")
    return 0


def one_run(s, base, exe_host, outdir, run, want_vmmap):
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        sys.exit(f"env_create: {env}")
    eid, drive_c = env["env"], os.path.join(os.path.realpath(env["dir"]), "drive_c")
    stages = []
    try:
        ok, ins, _ = s.call("install", env=eid, path=exe_host, dest="C:\\floor\\floor.exe")
        if not ok:
            sys.exit(f"install: {ins}")
        # the guest's C:\\floor: no link or FIFO it plants is followed (scripts/guestio.py)
        sync = guestio.GuestDir(drive_c, ("floor",))
        sync.write("go0", b"")
        ok, out, _ = s.call("launch", env=eid, exe="C:\\floor\\floor.exe", args=["C:\\floor", "fonts"], ready_ms=500,
                            display="headless", d3d11="wine")
        if not ok:
            sys.exit(f"launch: {out}")
        for n in range(STAGES):
            if n:
                sync.write(f"go{n}", b"")
            if not wait_file(f"at{n}", guest=sync):
                sys.exit(f"stage {n} not reached")
            time.sleep(2.0)  # let lazily started helpers settle
            procs = env_procs(s, eid)
            row = {"stage": n, "procs": []}
            for pid, prog, role, fp, cpu in procs:
                p = {"pid": pid, "program": prog, "role": role, "footprint_mb": round(fp, 2), "cpu_s": cpu}
                if want_vmmap:
                    vfp, regions, raw = vmmap_summary(pid)
                    p["vmmap_footprint_mb"] = vfp
                    p["top_regions"] = regions[:12]
                    tag = re.sub(r"[^A-Za-z0-9]+", "_", prog)[:40]
                    with open(os.path.join(outdir, f"run{run}-stage{n}-{pid}-{tag}.vmmap"), "w") as f:
                        f.write(raw)
                row["procs"].append(p)
            fonts = fonts_of(sync, outdir, run) if n == 2 else None
            if fonts is not None:
                row["fonts"] = fonts
            stages.append(row)
            if HOLD == n:
                # Keep the environment at this stage for manual inspection (heap, vmmap, lsof).
                print(f"holding at stage {n}: " + ", ".join(f"{p['pid']} {p['program']}" for p in row["procs"]), flush=True)
                wait_file(os.path.join(outdir, "release"), timeout=3600)
        sync.write(f"go{STAGES}", b"")
        time.sleep(0.5)
    finally:
        s.call("stop", env=eid)
        for _ in range(3):
            ok, _, _ = s.call("env_destroy", env=eid)
            if ok:
                break
            time.sleep(2)
            s.call("stop", env=eid)
    return stages


def key(p):
    prog = p["program"]
    if "floor.exe" in prog:
        return "probe (floor.exe)"
    return prog


def notepad_once(app, base, outdir):
    """Wine's notepad in a fresh environment of engine `app`: usage once the window is up and
    the environment is quiet (same settle as the compat suite)."""
    os.environ["VMMATE_WINE_APP"] = app
    s = compat.Session("openwine", os.path.join(outdir, "mcp.err"))
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        sys.exit(f"env_create: {env}")
    eid = env["env"]
    try:
        t0 = time.monotonic()
        ok, out, _ = s.call("launch", env=eid, exe="C:\\windows\\notepad.exe", args=[], ready_ms=500,
                            display="headless", d3d11="wine")
        if not ok:
            sys.exit(f"launch: {out}")
        win_s = None
        while time.monotonic() - t0 < 30:
            ok, w, _ = s.call("windows", env=eid)
            if any("Notepad" in (x.get("title") or "") for x in (w.get("windows", []) if ok else [])):
                win_s = round(time.monotonic() - t0, 2)
                break
            time.sleep(0.25)
        ok, st, _ = s.call("status", env=eid)
        u = ((st.get("status") or [{}])[0]).get("usage") or {}
        cpu_to_window = u.get("cpu_s_since_launch")
        compat.settle(s, eid, t0)
        ok, st, _ = s.call("status", env=eid)
        u = ((st.get("status") or [{}])[0]).get("usage") or {}
        return {"window_s": win_s, "cpu_to_window_s": cpu_to_window,
                "footprint_mb": u.get("footprint_bytes", 0) / 1e6,
                "roles_mb": {k: v["footprint_bytes"] / 1e6 for k, v in u.get("roles", {}).items()},
                "procs": [(p.get("program") or p["role"], p["footprint_bytes"] / 1e6) for p in u.get("top", [])]}
    finally:
        s.call("stop", env=eid)
        for _ in range(3):
            ok, _, _ = s.call("env_destroy", env=eid)
            if ok:
                break
            time.sleep(2)
            s.call("stop", env=eid)
        s.close()


def notepad_ab():
    """`notepad --engines A.app,B.app`: interleaved A/B of Wine's notepad, medians."""
    apps = arg("--engines", "").split(",")
    base = arg("--base", "win64-ref1-full")
    runs = int(arg("--runs", "4"))
    outdir = arg("--out", None) or tempfile.mkdtemp(prefix="vmmate-floor-np-")
    os.makedirs(outdir, exist_ok=True)
    res = {a: [] for a in apps}
    for r in range(runs):
        for a in (apps if r % 2 == 0 else apps[::-1]):
            res[a].append(notepad_once(a, base, outdir))
    json.dump(res, open(os.path.join(outdir, "notepad.json"), "w"), indent=1)
    med = statistics.median
    for a in apps:
        rs = res[a]
        name = a.rstrip("/").split("/")[-2] if a.endswith("Wine.app") else a
        print(f"{name}: environment {med([x['footprint_mb'] for x in rs]):.1f} MB "
              f"({', '.join(f'{x['footprint_mb']:.1f}' for x in rs)}), CPU-s to window "
              f"{med([x['cpu_to_window_s'] or 0 for x in rs]):.2f}, window {med([x['window_s'] or 99 for x in rs]):.2f} s")
        per = {}
        for x in rs:
            for prog, mb in x["procs"]:
                per.setdefault("notepad" if "notepad" in prog else prog, []).append(mb)
        for k, v in sorted(per.items(), key=lambda kv: -med(kv[1])):
            print(f"   {med(v):6.1f} MB  {k}  ({', '.join(f'{y:.1f}' for y in v)})")
    print(f"raw: {outdir}")


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "notepad":
        return notepad_ab()
    if not os.environ.get("VMMATE_WINE_APP"):
        sys.exit("set VMMATE_WINE_APP to the engine's Wine.app")
    global HOLD
    HOLD = int(arg("--hold", "-1"))
    base = arg("--base", "win64-ref1-full")
    runs = int(arg("--runs", "3"))
    outdir = arg("--out", None) or tempfile.mkdtemp(prefix="vmmate-floor-")
    os.makedirs(outdir, exist_ok=True)
    exe = os.path.join(outdir, "floor.exe")
    subprocess.run([CC, "-O1", "-o", exe, SRC], check=True)
    s = compat.Session("openwine", os.path.join(outdir, "mcp.err"))
    allruns = []
    try:
        for r in range(runs):
            allruns.append(one_run(s, base, exe, outdir, r, "--vmmap" in sys.argv))
    finally:
        s.close()
    json.dump(allruns, open(os.path.join(outdir, "floor.json"), "w"), indent=1)
    # Medians per stage and process.
    names = ["idle console", "user32+gdi32", "first display query", "first window"]
    for n in range(STAGES):
        per, cpu = {}, {}
        for run in allruns:
            for p in run[n]["procs"]:
                per.setdefault(key(p), []).append(p["footprint_mb"])
                cpu.setdefault(key(p), []).append(p["cpu_s"])
        tot = [sum(p["footprint_mb"] for p in run[n]["procs"]) for run in allruns]
        print(f"stage {n} ({names[n]}): environment {statistics.median(tot):.1f} MB"
              + "".join(f"  [{f}]" for f in sorted({run[n].get("fonts") for run in allruns} - {None})))
        for k, v in sorted(per.items(), key=lambda kv: -statistics.median(kv[1])):
            print(f"   {statistics.median(v):6.1f} MB  {statistics.median(cpu[k]):5.2f} CPU-s  {k}  ({', '.join(f'{x:.1f}' for x in v)})")
    print(f"raw: {outdir}")


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    main()
