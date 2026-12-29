#!/usr/bin/env python3 -I
"""COM registration probe for vmmate's front modules.

A front module (scripts/build-module.py's <m>.dll, or vmmate-uianimation's uianimation.dll) hands
what it does not implement to Wine's own copy, <m>_wine.dll. Wine's DllRegisterServer, run inside
that copy, writes its own path as every class's InprocServer32 (widl's %MODULE%), and COM then loads
Wine's copy directly in every later process. This probe checks, per module, in an APFS clone of a
base (never the base itself):

  installed   the set installed (files + DllOverrides <m>=native,builtin), nothing registered since
  regsvr32    `regsvr32 /s <m>.dll` (64-bit, and the syswow64 one for the i386 face)
  wineboot    `wineboot -u` (wine.inf's RegisterDllsSection registers windowscodecs.dll)
  kill        regsvr32 again with VMMATE_<M>_WINE=* (modrt sets: every export to Wine's copy)

and after each, one CoCreateInstance per face (tests/engine/comregprobe.c): PASS when COM loaded the
front (<m>.dll mapped), and system.reg names no <m>_wine.dll.

  scripts/comreg-probe.py [--modules dsound,windowscodecs,uianimation] [--sets DIR] (default target/modules)
        [--uianim FILE] (the x86-64 vmmate_uianimation.dll; default target/x86_64-pc-windows-gnu/release)
        [--base win64-ref1] [--keep] [--phases installed,regsvr32,wineboot,kill]
Prints COMREG lines, PASS/FAIL, and COMREG-PROBE DONE: N failure(s) (exit 1 on a failure).
"""
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
PROBE = os.path.join(ROOT, "tests", "engine", "comregprobe.c")
CC = {"aarch64": ("aarch64-w64-mingw32-clang", "comreg_a64.exe"),
      "arm64ec": ("x86_64-w64-mingw32-clang", "comreg_x64.exe"),
      "i386": ("i686-w64-mingw32-clang", "comreg_x86.exe")}
# one class per module (Wine registers them: dsound_classes.idl, windowscodecs_wincodec.idl,
# uianimation_reg.idl), the faces whose processes load the front
MODULES = {
    "dsound": ("{3901CC3F-84B5-4FA4-BA35-AA8172B8A09B}", ["aarch64", "arm64ec", "i386"]),  # DirectSound8
    "windowscodecs": ("{CACAF262-9370-4615-A13B-9F5539DA4C0A}", ["aarch64", "arm64ec", "i386"]),  # factory
    # x86-64 build only: an aarch64 process skips the image and gets Wine's builtin (uianim.rs)
    "uianimation": ("{4C1FC63A-695C-47E8-A339-1A194BE3D0B8}", ["arm64ec"]),  # UIAnimationManager
}
TIMEOUT = 300


def load_builder():
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(HERE, "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def wine_refs(prefix, module):
    """InprocServer32 (or any) values in system.reg naming <module>_wine.dll."""
    pat = re.compile(re.escape(module) + r"_wine\.dll", re.I)
    text = open(os.path.join(prefix, "system.reg"), encoding="utf-8", errors="replace").read()
    return sum(1 for ln in text.splitlines() if pat.search(ln))


def main():
    a = sys.argv[1:]
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d  # noqa: E731
    if "-h" in a or "--help" in a:
        sys.exit(__doc__)
    bm = load_builder()
    app = os.environ.get("VMMATE_WINE_APP") or bm.default_engine()
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    server = os.path.join(os.path.dirname(wine), "wineserver")
    unitrun.no_lan(wine)
    mods = opt("--modules", ",".join(MODULES)).split(",")
    phases = opt("--phases", "installed,regsvr32,wineboot,kill").split(",")
    sets = os.path.abspath(opt("--sets", os.path.join(bm.TGT, "modules")))
    uianim = opt("--uianim", os.path.join(bm.TGT, "x86_64-pc-windows-gnu", "release", "vmmate_uianimation.dll"))
    base = os.path.expanduser(f"~/.vmmate/bases/{opt('--base', 'win64-ref1')}")
    scratch = os.path.expanduser("~/.vmmate/work/comreg-audit")
    os.makedirs(scratch, exist_ok=True)
    mingw = bm.mingw_bin()
    work = tempfile.mkdtemp(prefix="comreg-", dir=scratch)
    failures = 0

    def check(name, cond, detail=""):
        nonlocal failures
        failures += not cond
        print(f"{'PASS' if cond else 'FAIL'}  {name}{(': ' + detail) if detail and not cond else ''}", flush=True)

    try:
        for face, (cc, exe) in CC.items():
            subprocess.run([os.path.join(mingw, cc), "-O1", "-municode", "-o", os.path.join(work, exe), PROBE,
                            "-lole32", "-luuid", "-lpsapi"], check=True)
        for m in mods:
            clsid, faces = MODULES[m]
            prefix = os.path.join(work, f"pfx-{m}")
            # an APFS clone of the base (clonefile): the base is never written
            subprocess.run(["/bin/cp", "-c", "-R", base, prefix], check=True)
            for ln in os.listdir(os.path.join(prefix, "dosdevices")):
                p = os.path.join(prefix, "dosdevices", ln)
                if os.path.islink(p) and not os.readlink(p).startswith("../drive_c"):
                    os.unlink(p)  # clone hygiene: no link out of the clone
            drive_c = os.path.join(prefix, "drive_c")
            env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_DISPLAY": "null", "PATH": "/usr/bin:/bin",
                   "HOME": os.environ["HOME"], "VMMATE_AUDIO": "1", "VMMATE_WIC": "1", "WINEDLLOVERRIDES": "mscoree,mshtml="}

            def run(args, extra=None):
                r = subprocess.run([wine, *args], env={**env, **(extra or {})}, cwd=drive_c, capture_output=True,
                                   text=True, errors="replace", stdin=subprocess.DEVNULL, timeout=TIMEOUT)
                return r.stdout

            def stop():
                subprocess.run([server, "-k"], env=env, capture_output=True, timeout=60)
                subprocess.run([server, "-w"], env=env, capture_output=True, timeout=60)

            for _, exe in CC.values():
                shutil.copy(os.path.join(work, exe), drive_c)
            run(["reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                 "/d", "0", "/f"])
            stop()
            if m == "uianimation":
                s32 = os.path.join(drive_c, "windows", "system32")
                os.replace(os.path.join(s32, "uianimation.dll"), os.path.join(s32, "uianimation_wine.dll"))
                shutil.copyfile(uianim, os.path.join(s32, "uianimation.dll"))
            else:
                bm.install(os.path.join(sets, m), prefix)
            bm.set_override(prefix, m)
            for ph in phases:
                if ph == "regsvr32" or ph == "kill":
                    extra = {f"VMMATE_{m.upper()}_WINE": "*"} if ph == "kill" else {}
                    if m == "uianimation" and ph == "kill":
                        continue  # no modrt kill switch: its DllRegisterServer is always the fix-up
                    run(["regsvr32", "/s", f"{m}.dll"], extra)
                    # an x64 installer's registration (the x86-64 face's own DllRegisterServer)
                    print("  " + run(["C:\\" + CC["arm64ec"][1], "register", f"{m}.dll"], extra).strip(), flush=True)
                    if "i386" in faces:
                        run(["C:\\windows\\syswow64\\regsvr32.exe", "/s", f"{m}.dll"], extra)
                elif ph == "wineboot":
                    run(["wineboot", "-u"])
                stop()
                refs = wine_refs(prefix, m)
                for face in faces:
                    out = run(["C:\\" + CC[face][1], clsid, m]).strip().splitlines()
                    line = next((x for x in out if x.startswith("comreg ")), "comreg (no output)")
                    print(f"COMREG {m} {ph:9} {face:7} {line[7:]}", flush=True)
                    check(f"{m} {ph} {face}: COM loaded the front {m}.dll", " front=1 " in line, line)
                stop()
                check(f"{m} {ph}: system.reg names no {m}_wine.dll ({refs})", refs == 0)
    finally:
        if "--keep" in a:
            print(f"kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    print(f"COMREG-PROBE DONE: {failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
