#!/usr/bin/env python3 -I
"""Display-modes probe (docs/designs/display-modes.md): tests/engine/dispmodes.c run through
the controller (`vmmate mcp`, vmmate D3D9/D3D11, headless display) in fresh environments.

  session 1  VMMATE_SCREEN=2560x1440: `dispmodes.exe main 2560 1440` (virtual modes, CDS, cursor, D3D11 mode
             present at an exact 2x, pillarbox, STRETCH and ASPECT_RATIO_STRETCH swap chains, D3D9 fullscreen and
             restore), then `dispmodes.exe native 2560 1440` (the mode left set at exit was restored)
  session 2  VMMATE_SCREEN=3456x2234, VMMATE_SCREEN_DPI=192: `dispmodes.exe macmodes 3456 2234 192` (the Mac
             aspect modes of engine patch 0255, 59 % included, and 96 DPI in a lower mode); DISPMODES_MAC=0 skips it
  session 3-4 the same screen with VMMATE_PERFMODE=spatial and VMMATE_UPSCALE_SCALE quality / balanced:
             `dispmodes.exe perfmode 3456 2234 67|59` (the session desktop renders at the preset's mode; PM3)

Env: COMPAT_VMM (the controller build; its D3D DLLs are the ones next to it), DISPMODES_ENGINE (engine name,
default wine-arm64x-wow-ref1), DISPMODES_BASE (default win64-ref1-full), DISPMODES_EXE (a prebuilt dispmodes.exe;
else built here with llvm-mingw), DISPMODES_OUT (result JSON). Prints "DISPMODES-DONE pass=N fail=M"; exit 1 on a
failure, 75 when the controller or engine is missing (the queue runner retries).
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MINGW = os.path.expanduser("~/.vmmate/toolchains/llvm-mingw-20261006/bin/x86_64-w64-mingw32-gcc")
ENGINE = os.environ.get("DISPMODES_ENGINE", "wine-arm64x-wow-ref1")
BASE = os.environ.get("DISPMODES_BASE", "win64-ref1-full")
SCREEN_ENV = ("VMMATE_SCREEN", "VMMATE_SCREEN_DPI", "VMMATE_SCREEN_WORK")


def build(out_dir):
    exe = os.environ.get("DISPMODES_EXE")
    if exe:
        return exe
    exe = os.path.join(out_dir, "dispmodes.exe")
    subprocess.run([MINGW, "-O1", "-Wall", "-o", exe, os.path.join(ROOT, "tests/engine/dispmodes.c"), "-ld3d11",
                    "-ld3d9", "-ldxgi", "-ldxguid", "-luser32", "-lgdi32", "-lshcore"], check=True)
    return exe


def session(label, screen, dpi, legs, exe, work, extra=()):
    """One controller with this screen (and the `extra` (name, value) switches); each leg one `run`.
    Returns [(leg, ok, lines)]."""
    keys = SCREEN_ENV + tuple(k for k, _ in extra)
    saved = {k: os.environ.get(k) for k in keys}
    for k in keys:
        os.environ.pop(k, None)
    os.environ["VMMATE_SCREEN"] = screen
    if dpi:
        os.environ["VMMATE_SCREEN_DPI"] = str(dpi)
    for k, v in extra:
        os.environ[k] = v
    saved["VMMATE_WINE_APP"] = os.environ.get("VMMATE_WINE_APP")
    os.environ["VMMATE_WINE_APP"] = os.path.expanduser(f"~/.vmmate/engines/{ENGINE}/Wine.app")
    out = []
    try:
        # the engine kind (openwine) and the build: VMMATE_WINE_APP (an engine name is not a kind)
        s = compat.Session("openwine", os.path.join(work, f"mcp-{label}.err"), timeout=600)
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
    eid = None
    try:
        ok, env, raw = s.call("env_create", base=BASE)
        if not ok:
            return [(label, False, [f"env_create: {json.dumps(raw)[:300]}"])]
        eid = env["env"]
        shutil.copyfile(exe, os.path.join(env["dir"], "drive_c", "dispmodes.exe"))
        for args in legs:
            t = time.monotonic()
            ok, res, raw = s.call("run", env=eid, exe="C:\\dispmodes.exe", args=args, timeout_ms=180000,
                                  display="headless", d3d9="vmmate", d3d11="vmmate")
            text = res.get("output") or ""
            lines = [ln for ln in text.splitlines() if ln.strip()]
            done = any(ln.startswith("DISPMODES-RESULT") for ln in lines)
            good = ok and done and res.get("exit_code") == 0
            if not done:
                lines.append(f"no DISPMODES-RESULT (ok={ok} exit={res.get('exit_code')}); log tail: "
                             + (res.get("log_tail") or json.dumps(raw)[:600])[-1200:])
            print(f"== {label} {' '.join(args)} ({time.monotonic() - t:.1f} s)")
            for ln in lines:
                print("  " + ln)
            sys.stdout.flush()
            out.append((" ".join(args), good, lines))
    finally:
        if eid:
            s.call("env_destroy", env=eid)
        s.close()
    return out


def main():
    if not os.path.isfile(compat.VMM):
        print(f"no controller {compat.VMM}")
        return 75
    if not os.path.isdir(os.path.expanduser(f"~/.vmmate/engines/{ENGINE}")):
        print(f"no engine {ENGINE}")
        return 75
    work = tempfile.mkdtemp(prefix="dispmodes-")
    exe = build(work)
    res = session("s1", "2560x1440", None, [["main", "2560", "1440"], ["native", "2560", "1440"]], exe, work)
    if os.environ.get("DISPMODES_MAC", "1") != "0":
        res += session("s2", "3456x2234", 192, [["macmodes", "3456", "2234", "192"]], exe, work)
        for label, preset, pct in (("s3", "quality", "67"), ("s4", "balanced", "59")):
            res += session(label, "3456x2234", 192, [["perfmode", "3456", "2234", pct]], exe, work,
                           (("VMMATE_PERFMODE", "spatial"), ("VMMATE_UPSCALE_SCALE", preset)))
    npass = sum(1 for _, _, ls in res for ln in ls if ln.startswith("ok "))
    nfail = sum(1 for _, _, ls in res for ln in ls if ln.startswith("FAIL ")) + sum(
        1 for _, good, ls in res if not good and not any(ln.startswith("FAIL ") for ln in ls))
    outp = os.environ.get("DISPMODES_OUT")
    if outp:
        with open(outp, "w") as f:
            json.dump({"engine": ENGINE, "vmm": compat.VMM, "legs": [
                {"leg": leg, "ok": good, "lines": ls} for leg, good, ls in res]}, f, indent=1)
    shutil.rmtree(work, ignore_errors=True)
    print(f"DISPMODES-DONE pass={npass} fail={nfail}")
    return 1 if nfail else 0


if __name__ == "__main__":
    sys.exit(main())
