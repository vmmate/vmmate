#!/usr/bin/env python3 -I
"""What an overlay hooker sees of vmmate's Direct3D forwarder DLLs, per face:
tests/engine/d3dexports.c (GetProcAddress, owning module, PE forwarder or not, first
bytes = hookable prologue, then the creation entries called through the returned pointers).

  scripts/with-lock.sh gpu-tests scripts/d3d-export-probe.py [--faces ec,x64,i386,arm64]
        [--set DIR] [--i686 DIR] [--x64 DLL] [--ec DLL] [--controller BIN] [--base B]

--set: the aarch64 release dir with the ARM64X forwarders (d3d9/dxgi/d3d11/d3d8/ddraw/d3d12.dll) and
vmmate_d3d_arm64.dll; --ec its vmmate_d3d_arm64ec.dll (default), --x64 the x86-64 vmmate_d3d.dll;
--i686: the i686 release dir (vmmate_d3d.dll, d3d9/d3d8/ddraw.dll). Defaults: this tree's target
(CARGO_TARGET_DIR). One fresh environment (VMMATE_BASE, default win64-ref1-full) from the
controller, the set copied into system32/syswow64 (system32's vmmate_d3d.dll = the face's build),
the probe run by the engine's wine with the six DLLs native. x64 faces and i386 must print RESULT
PASS (every entry hookable inside its own DLL, every call works); arm64 (the native view, forwarders
by design) must load and call. Prints PASS/FAIL per face and D3D-EXPORT-PROBE DONE (exit 1 on a FAIL).
GPU: the calls create Metal-backed objects, so run it under the gpu-tests lock.
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402

ROOT = os.path.dirname(HERE)
PROBE = os.path.join(ROOT, "tests", "engine", "d3dexports.c")
TGT = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target")
CC = {"x64": "x86_64-w64-mingw32-clang", "ec": "x86_64-w64-mingw32-clang", "i386": "i686-w64-mingw32-clang",
      "arm64": "aarch64-w64-mingw32-clang"}
DLLS64 = ["d3d9", "dxgi", "d3d11", "d3d8", "ddraw", "d3d12"]
DLLS32 = ["d3d9", "d3d8", "ddraw"]


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def load_builder():
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(HERE, "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def put(src, dst):
    """copy src to dst, never writing through whatever dst names (a link)"""
    if os.path.lexists(dst):
        os.unlink(dst)
    shutil.copyfile(src, dst)


def main():
    faces = arg("--faces", "ec,x64,i386,arm64").split(",")
    a64 = arg("--set", os.path.join(TGT, "aarch64-pc-windows-gnullvm/release"))
    i686 = arg("--i686", os.path.join(TGT, "i686-pc-windows-gnu/release"))
    builds = {"ec": arg("--ec", os.path.join(a64, "vmmate_d3d_arm64ec.dll")),
              "x64": arg("--x64", os.path.join(TGT, "x86_64-pc-windows-gnu/release/vmmate_d3d.dll"))}
    ctl = arg("--controller", None)
    base = arg("--base", os.environ.get("VMMATE_BASE", "win64-ref1-full"))
    if not os.environ.get("VMMATE_LOCK_GPU_TESTS"):
        print("warning: not under scripts/with-lock.sh gpu-tests", file=sys.stderr)
    bm = load_builder()
    app = os.environ.get("VMMATE_WINE_APP") or bm.default_engine()
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    mingw = bm.mingw_bin()
    work = tempfile.mkdtemp(prefix="d3d-export-probe-")
    exe = {}
    for f in faces:
        exe[f] = f"d3dexports_{f}.exe"
        subprocess.run([os.path.join(mingw, CC[f]), "-O1", "-o", os.path.join(work, exe[f]), PROBE], check=True)
    s = compat.Session("openwine", os.path.join(work, "mcp.err"), timeout=600, argv=[ctl, "mcp"] if ctl else None)
    failures = 0
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        sys.exit(f"env_create failed: {env}")
    eid = env["env"]
    try:
        prefix = os.path.realpath(env["dir"])
        drive_c = os.path.join(prefix, "drive_c")
        s32, wow = os.path.join(drive_c, "windows/system32"), os.path.join(drive_c, "windows/syswow64")
        for d in DLLS64:
            put(os.path.join(a64, d + ".dll"), os.path.join(s32, d + ".dll"))
        put(os.path.join(a64, "vmmate_d3d_arm64.dll"), os.path.join(s32, "vmmate_d3d_arm64.dll"))
        if "i386" in faces:
            for d in DLLS32 + ["vmmate_d3d"]:
                put(os.path.join(i686, d + ".dll"), os.path.join(wow, d + ".dll"))
        for f in faces:
            shutil.copy(os.path.join(work, exe[f]), drive_c)
        run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
                   "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **manifest.get("env", {}),
                   "WINEDLLOVERRIDES": ",".join(DLLS64) + "=n"}

        def wine_run(args, timeout=180):
            log = os.path.join(work, "run.out")
            with open(log, "w") as fh:
                subprocess.run([wine, *args], env=run_env, cwd=drive_c, stdout=fh, stderr=subprocess.STDOUT,
                               stdin=subprocess.DEVNULL, timeout=timeout)
            return open(log, errors="replace").read()

        # crash details to the log, never a dialog (CLAUDE.md)
        wine_run(["reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                  "/d", "0", "/f"])
        for f in faces:
            if f in builds:
                put(builds[f], os.path.join(s32, "vmmate_d3d.dll"))
            out = wine_run(["C:\\" + exe[f]])
            lines = [ln for ln in out.splitlines() if "!" in ln or ln.startswith(("call ", "RESULT", "d3d"))]
            for ln in lines:
                print(f"  {f:5} {ln[:160]}")
            calls_ok = sum(ln.startswith("call ") and ln.endswith(" ok") for ln in lines) == 4
            passed = "RESULT PASS" in out if f != "arm64" else calls_ok
            failures += not passed
            print(f"{'PASS' if passed else 'FAIL'}  {f}" + ("" if passed else f": {out[-400:]!r}"), flush=True)
    finally:
        s.cleanup_call("stop", env=eid)
        s.cleanup_call("env_destroy", env=eid)
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    print("D3D-EXPORT-PROBE DONE")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
