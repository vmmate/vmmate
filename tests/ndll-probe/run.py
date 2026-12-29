#!/usr/bin/env python3
"""W4 engine probe runner: probe.exe and w4probe.dll (i686) with the slot-1 test provider dylib, on a native
WoW64 engine, in a scratch clone of win64-ref1-full outside the controller (no LAN, null display,
ShowCrashDialog=0), the way winetest.py runs. Pieces built by build.sh into <dir>; run under
scripts/nocrash.sh. Usage: run.py <engine name> <dir>  (prints probe.exe's output; exit = its status)"""
import json, os, shutil, subprocess, sys
H = os.path.expanduser("~")
sys.path.insert(0, os.path.join(H, "Projects", "vmmate", "scripts"))
import unitrun  # noqa: E402
eng, d = sys.argv[1], os.path.abspath(sys.argv[2])
APP = H + "/.vmmate/engines/" + eng + "/Wine.app"
WINE = APP + "/Contents/Resources/wine/bin/wine"
pfx = os.path.join(d, "wp")
if os.path.exists(pfx):
    shutil.rmtree(pfx)
subprocess.run(["cp", "-c", "-R", H + "/.vmmate/bases/win64-ref1-full", pfx], check=True)
c = os.path.join(pfx, "drive_c", "ndllprobe")
os.makedirs(c, exist_ok=True)
for f in ("probe.exe", "w4probe.dll"):
    shutil.copy(os.path.join(d, f), c)
unitrun.no_lan(WINE)
man = json.load(open(APP + "/Contents/Resources/vmmate-engine.json"))
env = {"WINEPREFIX": pfx, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
       "PATH": "/usr/bin:/bin", "HOME": H, "WINEDLLOVERRIDES": "mscoree,mshtml=d",
       **unitrun.product_env(pfx), **man.get("env", {}),
       "VMMATE_D3D_WOW64_NATIVE": "1", "VMMATE_X86_NDLL_D3D_LIB": os.path.join(d, "libw4probe_provider.dylib"),
       "VMMATE_X86_NDLL_LIST": "1", "VMMATE_X86_NDLL_STATS": "1", "VMMATE_X86_NDLL_TRACE": "1"}
rc = 1
try:
    subprocess.run([WINE, "reg", "add", r"HKCU\Software\Wine\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                    "/d", "0", "/f"], env=env, timeout=300, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    log = os.path.join(d, "stderr.log")
    with open(log, "w") as f:
        try:
            r = subprocess.run([WINE, r"C:\ndllprobe\probe.exe"], env=env, stdout=subprocess.PIPE, stderr=f,
                               timeout=300, text=True)
            out, rc = r.stdout, r.returncode
        except subprocess.TimeoutExpired:
            out, rc = "", 124
    print(out, end="")
    print("RUN rc", rc, "stderr", log)
finally:
    subprocess.run([WINE.replace("bin/wine", "bin/wineserver"), "-k"], env=env, timeout=60)
    shutil.rmtree(pfx, ignore_errors=True)
sys.exit(rc)
