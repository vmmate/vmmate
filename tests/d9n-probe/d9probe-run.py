#!/usr/bin/env python3
"""D9N W4 probe runner: d9probe.exe (i686, llvm-mingw) beside a lane snapshot's i686 vmmate_d3d.dll
(i686-pc-windows-gnu) on a lane engine whose libvmmate_d3d_ndll.dylib carries the native D3D9 family, in a
scratch clone of win64-ref1-full outside the controller (no LAN, null display, ShowCrashDialog=0), as
tests/w64face-probe/native-run.py does for D3D11. It opens the GPU executor: run it under
scripts/with-lock.sh gpu-tests and scripts/nocrash.sh.
Usage: d9probe-run.py <engine name> <vmmate_d3d.dll> <dir holding d9probe.exe> [K=V ...]"""
import json, os, shutil, subprocess, sys
H = os.path.expanduser("~")
sys.path.insert(0, os.path.join(H, "Projects", "vmmate", "scripts"))
import unitrun  # noqa: E402
eng, dll, d = sys.argv[1], sys.argv[2], os.path.abspath(sys.argv[3])
if eng.endswith("-ref1") or not eng.startswith("wine-arm64x-wow-lane-"):
    sys.exit("d9probe-run: a lane engine only (never ref1)")
extra = dict(a.split("=", 1) for a in sys.argv[4:])
APP = H + "/.vmmate/engines/" + eng + "/Wine.app"
WINE = APP + "/Contents/Resources/wine/bin/wine"
pfx = os.path.join(d, "wp")
if os.path.exists(pfx):
    shutil.rmtree(pfx)
subprocess.run(["cp", "-c", "-R", H + "/.vmmate/bases/win64-ref1-full", pfx], check=True)
c = os.path.join(pfx, "drive_c", "d9nprobe")
os.makedirs(c, exist_ok=True)
shutil.copy(os.path.join(d, "d9probe.exe"), c)
shutil.copy(dll, c)
unitrun.no_lan(WINE)
man = json.load(open(APP + "/Contents/Resources/vmmate-engine.json"))
env = {"WINEPREFIX": pfx, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
       "PATH": "/usr/bin:/bin", "HOME": H, "WINEDLLOVERRIDES": "mscoree,mshtml=d",
       **unitrun.product_env(pfx), **man.get("env", {}),
       "VMMATE_D3D9_NATIVE": "1", "VMMATE_X86_NDLL_STATS": "1", **extra}
rc = 1
try:
    subprocess.run([WINE, "reg", "add", r"HKCU\Software\Wine\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                    "/d", "0", "/f"], env=env, timeout=300, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    log = os.path.join(d, "stderr.log")
    with open(log, "w") as f:
        try:
            r = subprocess.run([WINE, r"C:\d9nprobe\d9probe.exe"], env=env, stdout=subprocess.PIPE, stderr=f,
                               timeout=300, text=True)
            out, rc = r.stdout, r.returncode
        except subprocess.TimeoutExpired:
            out, rc = "", 124
    print(out, end="")
    with open(log) as f:
        for ln in f:
            if "Direct3D 9" in ln or "ndll" in ln.lower():
                print("stderr:", ln.rstrip()[:300])
    print("RUN rc", rc, "stderr", log)
finally:
    subprocess.run([WINE.replace("bin/wine", "bin/wineserver"), "-k"], env=env, timeout=60)
    shutil.rmtree(pfx, ignore_errors=True)
sys.exit(rc)
