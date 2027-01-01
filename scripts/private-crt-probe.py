#!/usr/bin/env python3 -I
"""Our ARM64EC modules in an x64 program that brings its own C runtime (tests/engine/privatecrt.c).

  scripts/private-crt-probe.py [--base B] [--keep]     in one fresh environment (VMMATE_WINE_APP: the engine)
  scripts/private-crt-probe.py --selftest

The program's manifest redirects ucrtbase.dll to runtime\\ucrtbase.dll, a small x64 DLL of our own whose
memset, memmove and memcpy are x64 code and whose other exports forward to the environment's
ucrtbase_wine.dll. ntdll then binds our modules' C runtime imports to it. Runs, each in its own process:
  load    every vmmate_*_ec.dll of system32
  text    Uniscribe and typing into an edit control (vmmate_gdi32_ec.dll)
  hash    SHA-256 (vmmate_bcrypt_ec.dll)
  image   a WIC bitmap (vmmate_windowscodecs_ec.dll)
PASS: the run ends with "privatecrt OK"; text must also have called the private memory functions from our
module (calls > 0), which proves the path was taken. Before the runs it lists the imports without an exit
thunk (scripts/arm64ec-bridges.py missing): none may be left. On an engine built before that script the
list is not empty and text crashes: the control. Prints PRIVATE-CRT DONE (exit 1 on a failure), or
PRIVATE-CRT VOID (exit 4) when the environment has no module set or the program got another runtime.
"""
import glob
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

ROOT = os.path.dirname(HERE)
SOURCE = os.path.join(ROOT, "tests", "engine", "privatecrt.c")
OWN = ("memset", "memmove", "memcpy")  # privatecrt.c defines these
TIMEOUT = 180
RUNTIME_MANIFEST = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="runtime" version="1.0.0.0" processorArchitecture="amd64"/>
  <file name="ucrtbase.dll"/>
</assembly>
"""
PROGRAM_MANIFEST = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="runtime" version="1.0.0.0" processorArchitecture="amd64"/>
  </dependentAssembly></dependency>
</assembly>
"""


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(HERE, name + ".py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def exports(img):
    """The names a PE image exports (img: arm64ec-bridges.Image)."""
    at = img.dirs[0][0]
    if not at:
        return []
    n, names = img.u32(at + 24), img.u32(at + 32)
    return [img.text(img.u32(names + 4 * i)) for i in range(n)]


def definition(names):
    """The private runtime's .def: its own functions, everything else forwarded to Wine's copy."""
    rows = [f"  {n}" for n in (*OWN, "privatecrt_watch")]
    rows += [f'  "{n}" = "ucrtbase_wine.{n}"' for n in sorted(set(names) - set(OWN))]
    return "LIBRARY ucrtbase.dll\nEXPORTS\n" + "\n".join(rows) + "\n"


def verdict(mode, code, out):
    """(state, detail) of one run: PASS, FAIL or VOID."""
    lines = out.strip().splitlines()
    last = lines[-1].strip() if lines else "(no output)"
    if " VOID " in last:
        return "VOID", last
    m = re.fullmatch(rf"privatecrt OK {mode} calls=(\d+)", last)
    if code or not m:
        return "FAIL", f"exit {code}: {last}"
    if mode == "text" and not int(m.group(1)):
        return "FAIL", "the module under test never called the private C runtime"
    return "PASS", last


def selftest():
    d = definition(["memset", "printf", "??_7x@@6B@"])
    assert '"printf" = "ucrtbase_wine.printf"' in d and "ucrtbase_wine.memset" not in d, d
    assert d.count("memset") == 1, d
    assert verdict("text", 0, "privatecrt OK text calls=7\r\n")[0] == "PASS"
    assert verdict("text", 0, "privatecrt OK text calls=0\r\n")[0] == "FAIL"
    assert verdict("hash", 0, "privatecrt OK hash calls=0\r\n")[0] == "PASS"
    assert verdict("hash", 0, "privatecrt OK text calls=3\r\n")[0] == "FAIL", "another mode's line"
    assert verdict("load", 3, "load a.dll\nprivatecrt CRASH c0000005 at a.dll+0")[0] == "FAIL"
    assert verdict("load", 0, "")[0] == "FAIL"
    assert verdict("load", 4, "privatecrt VOID the program ...")[0] == "VOID"
    print("private-crt-probe selftest: ok")


def main():
    a = sys.argv[1:]
    if a == ["--selftest"]:
        return selftest()
    if "-h" in a or "--help" in a:
        sys.exit(__doc__)
    import compat
    import unitrun
    base = a[a.index("--base") + 1] if "--base" in a else "win64-ref1"
    bm, bridges = load("build-module"), load("arm64ec-bridges")
    app = os.environ.setdefault("VMMATE_WINE_APP", os.environ.get("VMMATE_WINE_APP") or bm.default_engine())
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    unitrun.no_lan(wine)
    mingw = bm.mingw_bin()
    cc = os.path.join(mingw, "x86_64-w64-mingw32-clang")
    work = tempfile.mkdtemp(prefix="private-crt-")
    s = compat.Session("openwine", os.path.join(work, "mcp.err"))
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        s.close()
        shutil.rmtree(work, ignore_errors=True)
        sys.exit(f"env_create failed: {env}")
    failures, void = 0, []

    def check(name, state, detail=""):
        nonlocal failures
        failures += state == "FAIL"
        if state == "VOID":
            void.append(f"{name}: {detail}")
        print(f"{state}  {name}{(': ' + detail) if detail else ''}", flush=True)

    try:
        prefix = os.path.realpath(env["dir"])
        drive_c = os.path.join(prefix, "drive_c")
        s32 = os.path.join(drive_c, "windows", "system32")
        mods = sorted(glob.glob(os.path.join(s32, "vmmate_*_ec.dll")))
        wine_crt = os.path.join(s32, "ucrtbase_wine.dll")
        if not mods or not os.path.exists(wine_crt):
            print("PRIVATE-CRT VOID: the environment has no module set (vmmate_*_ec.dll, ucrtbase_wine.dll)")
            return 4
        left = [f"{os.path.basename(p)} {n}" for p in mods for _, n in bridges.read_missing(p)]
        check(f"exit thunks of {len(mods)} modules", "FAIL" if left else "PASS", ", ".join(left))

        home = os.path.join(drive_c, "privatecrt")
        runtime = os.path.join(home, "runtime")
        os.makedirs(runtime)
        with open(wine_crt, "rb") as f:
            names = exports(bridges.Image(f.read()))
        paths = {n: os.path.join(work, n) for n in ("rt.def", "app.manifest", "app.rc", "app.res")}
        with open(paths["rt.def"], "w") as f:
            f.write(definition(names))
        with open(paths["app.manifest"], "w") as f:
            f.write(PROGRAM_MANIFEST)
        with open(paths["app.rc"], "w") as f:
            f.write('1 24 "app.manifest"\n')
        with open(os.path.join(runtime, "runtime.manifest"), "w") as f:
            f.write(RUNTIME_MANIFEST)
        subprocess.run([cc, "-O1", "-ffreestanding", "-fno-builtin", "-DPRIVATE_RUNTIME", "-shared", "-nostdlib",
                        "-Wl,--entry=DllMain", "-o", os.path.join(runtime, "ucrtbase.dll"), SOURCE, paths["rt.def"]],
                       check=True)
        subprocess.run([os.path.join(mingw, "x86_64-w64-mingw32-windres"), "-O", "coff", "app.rc", "app.res"],
                       cwd=work, check=True)
        subprocess.run([cc, "-O1", "-fno-builtin", "-o", os.path.join(home, "privatecrt.exe"), SOURCE,
                        paths["app.res"], "-lusp10", "-lgdi32", "-luser32", "-lbcrypt", "-lole32"], check=True)

        run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
                   "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"]}
        subprocess.run([wine, "reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t",
                        "REG_DWORD", "/d", "0", "/f"], env=run_env, cwd=home, stdin=subprocess.DEVNULL,
                       capture_output=True, timeout=TIMEOUT)
        for mode, args in (("load", [os.path.basename(p) for p in mods]), ("text", []), ("hash", []), ("image", [])):
            try:
                r = subprocess.run([wine, "C:\\privatecrt\\privatecrt.exe", mode, *args], env=run_env, cwd=home,
                                   stdin=subprocess.DEVNULL, capture_output=True, text=True, errors="replace",
                                   timeout=TIMEOUT)
                check(mode, *verdict(mode, r.returncode, r.stdout))
            except subprocess.TimeoutExpired:
                check(mode, "FAIL", f"no end after {TIMEOUT} s")
    finally:
        if "--keep" in a:
            print(f"kept environment {env['env']} ({env['dir']})")
        else:
            s.cleanup_call("env_destroy", env=env["env"])
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    if void:
        print(f"PRIVATE-CRT VOID: {'; '.join(void)}")
        return 4
    print(f"PRIVATE-CRT DONE: {failures} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
