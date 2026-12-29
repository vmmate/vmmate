#!/usr/bin/env python3 -I
"""Build the "pro" base: a Windows base with Microsoft's real .NET Framework 4.8 instead of
Wine Mono, .NET Framework 3.5 SP1 (CLR 2.0 SP2) next to it, plus the MFC 4.2 libraries (mfc42.dll / mfc42u.dll) every Windows ships and Wine
does not. Professional tools need both: Mission Planner deadlocks under Wine
Mono and runs on .NET 4.8; Nextion Editor is a .NET 2.0 app that needs CLR 2 (its
AssemblyResolve handler loops on .NET 4's satellite-resource requests); Sunny Explorer is a .NET
Framework app; CLICK imports mfc42u.dll.

Everything is downloaded on this Mac from Microsoft's own URLs, refused unless it matches the
pinned sha256 (the same pins winetricks carries), staged into one environment and run there
inside the sandbox; nothing runs on the host. The installers are run unattended (/q), which
accepts Microsoft's licence terms: allowed for local compat testing under the
2026-10-14 decision, logged in docs/compat/licences.md (licence text hashes taken from the
installers' own licence pages). The installers are never redistributed; the base stays local.

Steps (the procedure is the one winetricks documents for dotnet40 + dotnet48 on Wine):
  1. env_create from --from (default win64-v2-full-strip3).
  2. Uninstall Wine Mono (its MSI products, found in the base's registry) so that the
     .NET installers see no Framework 4.
  3. fusion=builtin and Windows XP for the .NET 4.0 installer, which .NET 4.8 needs first.
  4. mscoree=native, the NDP v4 keys, OnlyUseLatestCLR=1 in BOTH registry views (the 32-bit
     key is Wow6432Node\\Microsoft\\.NETFramework: without it 32-bit .NET 2.0 apps such as
     Nextion Editor stop with "You must enable the .NET Framework"), then Windows 7 for 4.8.
  5. .NET 4.8 (/sfxlang:1027 /q /norestart), then the default Windows version again.
  6. .NET Framework 3.5 SP1 (2.0 SP2 + 3.0 SP2 + 3.5 SP1, dotnetfx35.exe /q) as Windows XP x64
     (Windows 7+ setup refuses: "use the Role Management Tool"). Two things first:
     - Wine's own builtin programs named like .NET Framework files (ngen.exe, regasm.exe,
       ServiceModelReg.exe, ...) are set to native,builtin. Otherwise Wine resolves
       GetFileVersionInfo of .../Framework64/v2.0.50727/ngen.exe to its builtin ngen.exe
       (version 2.0.50727.1433) instead of the file on disk (3053): the 2.0a x64 MSI's
       CA_NgenServiceVersionCheck sees mscorsvc/mscorsvw 3053 vs ngen 1433, fails, and the
       setup ends with "MSI returned error code 1603".
     - WineDbg's crash dialog is off, so a custom action that crashes (WCF's ServiceModelReg
       /r /x /y /v) ends instead of waiting forever on a dialog nobody sees.
     Then OnlyUseLatestCLR is removed again (both views): with CLR 2 present, .NET 2.0-3.5 apps
     run on it, as on Windows.
  7. mfc42.dll + mfc42u.dll from Microsoft's VC6 redistributable (extracted, not installed:
     its installer would replace Wine's msvcrt/oleaut32) into SysWOW64.
  8. Check: csc.exe compiles a two-line program that must print CLR 4.0.30319.42000+, and the
     2.0 csc.exe the same program that must print CLR 2.0.50727.3053+.
  9. ngen executeQueuedItems (v4 and v2, both arches), so the .NET optimization service does not
     compile the installers' queue again in every environment.
 10. base_snapshot --name, env_destroy (always; with --resume, kept on failure for another try).

Usage: VMMATE_WINE_APP=~/.vmmate/engines/wine-arm64x-wow-ref1/Wine.app scripts/base-pro.py \\
         [--from BASE] [--name NEW] [--no-dotnet35] [--resume ENV]
Takes ~45 min under load (the installers and the ngen drain compile the Framework under Rosetta).
"""
import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import guestio  # noqa: E402
import vmshare  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VMM = os.environ.get("VMMATE_BIN") or os.path.join(ROOT, "target/release/vmmate")
HOME = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
CACHE = vmshare.script_cache("dl", data_home=HOME)  # outside the data folder

# Microsoft's URLs; sha256 = winetricks' pins (checked equal on download, 2026-10-14).
DOTNET40 = ("https://download.microsoft.com/download/9/5/A/95A9616B-7A37-4AF6-BC36-D6EA96C8DAAE/dotNetFx40_Full_x86_x64.exe",
            "65e064258f2e418816b304f646ff9e87af101e4c9552ab064bb74d281c38659f")
DOTNET48 = ("https://download.visualstudio.microsoft.com/download/pr/7afca223-55d2-470a-8edc-6a1739ae3252/"
            "abd170b4b0ec15ad0222a809b761a036/ndp48-x86-x64-allos-enu.exe",
            "95889d6de3f2070c07790ad6cf2000d33d9a1bdfc6a381725ab82ab1c314fd53")
# .NET Framework 3.5 SP1 full package (winetricks' pin; checked equal on download, 2026-10-14).
DOTNET35 = ("https://download.microsoft.com/download/2/0/E/20E90413-712F-438C-988E-FDAA79A8AC3D/dotnetfx35.exe",
            "0582515bde321e072f8673e829e175ed2e7a53e803127c50253af76528e66bc1")
VC6 = ("https://download.microsoft.com/download/vc60pro/Update/2/W9XNT4/EN-US/VC6RedistSetup_deu.exe",
       "c2eb91d9c4448d50e46a32fecbcc3b418706d002beab9b5f4981de552098cee7")

# Wine builtin programs/DLLs with the names of .NET Framework 2.0-3.5 files (wine.inf skips
# installing them as fake DLLs for Wine Mono). native,builtin: the real file wins once installed.
NET_NAMED_BUILTINS = ("ngen.exe", "aspnet_regiis.exe", "regasm.exe", "regsvcs.exe",
                      "servicemodelreg.exe", "presentationfontcache.exe", "mscorwks", "diasymreader")

PROBE = """using System;
class P { static void Main() { Console.WriteLine("clr=" + Environment.Version); } }
"""


class Fail(Exception):
    pass


class Session:
    def __init__(self):
        self.p = subprocess.Popen([VMM, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": "base-pro", "version": "1"}})

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise Fail("vmmate mcp exited")
        return json.loads(line)

    def call(self, tool, **args):
        vmshare.share_for(VMM, tool, args)
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        sc = r.get("structuredContent") or {}
        if r["isError"]:
            raise Fail(f"{tool}: {json.dumps(sc)[:400]}")
        return sc

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=120)


def fetch(url, sha):
    """HTTPS-only download into the shared pinned cache (same layout as compat.py)."""
    path = os.path.join(CACHE, sha, os.path.basename(url))
    if os.path.isfile(path) and sha256(path) == sha:
        return path
    os.makedirs(os.path.dirname(path), exist_ok=True)
    subprocess.run(["curl", "-fsSL", "--proto", "=https", "--proto-redir", "=https", "-o", path + ".part", url], check=True)
    if sha256(path + ".part") != sha:
        os.remove(path + ".part")
        raise Fail(f"sha256 mismatch for {url}")
    os.replace(path + ".part", path)
    return path


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def mono_products(env_dir):
    """MSI product codes of Wine Mono in the environment's registry (Uninstall keys)."""
    # (guest-writable: never through a link or FIFO the guest planted there, capped)
    reg = guestio.GuestDir(env_dir).read("system.reg", 512 << 20)
    out = []
    for m in re.finditer(r'\[Software\\\\(?:Wow6432Node\\\\)?Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\'
                         r'(\{[0-9A-F-]{36}\})\][^\[]*?"DisplayName"="Wine Mono', reg):
        if m.group(1) not in out:
            out.append(m.group(1))
    return out


def dl_dir(env_dir):
    """C:\\vmmate\\dl of the environment (guest-writable: scripts/guestio.py, no link followed)."""
    return guestio.GuestDir(env_dir, ("drive_c", "vmmate", "dl"))


def selftest():
    nt, low = "nt", "unix_low_byte"
    assert exit_ok({"exit_code": 3010, "exit_code_source": nt}, (0, 3010))
    assert not exit_ok({"exit_code": 194, "exit_code_source": nt}, (0, 3010)), "194 is not 3010 when the code is full"
    assert exit_ok({"exit_code": 194, "exit_code_source": low}, (0, 3010))
    assert exit_ok({"exit_code": 69, "exit_code_source": low}, (0, 1605))
    assert exit_ok({"exit_code": NGEN_FAILED, "exit_code_source": nt}, (0, NGEN_FAILED))
    assert exit_ok({"exit_code": 255, "exit_code_source": low}, (0, NGEN_FAILED))
    assert not exit_ok({"exit_code": 255, "exit_code_source": nt}, (0, NGEN_FAILED))
    assert not exit_ok({"exit_code": 1, "exit_code_source": low}, (0,))
    assert exit_ok({"exit_code": 0}, (0,)) and low_byte(0x100) == 1
    with tempfile.TemporaryDirectory() as tmp:
        env = os.path.join(tmp, "env")
        dl = os.path.join(env, "drive_c", "vmmate", "dl")
        os.makedirs(os.path.join(dl, "vc6"))
        host = os.path.join(tmp, "host")
        os.makedirs(host)
        open(os.path.join(host, "keep"), "w").write("host")
        os.symlink(host, os.path.join(dl, "vc6x"))
        open(os.path.join(dl, "vc6", "x"), "w").write("x")
        for d in ("vc6", "vc6x"):
            dl_dir(env).remove(d)
        assert os.listdir(dl) == [] and os.listdir(host) == ["keep"], "a linked folder is removed as a link"
        os.symlink(host, os.path.join(dl, "vc6x"))
        open(os.path.join(host, "mfc42.dll"), "w").write("host")
        assert not dl_dir(env).is_file("vc6x/mfc42.dll"), "a linked folder is never entered"
        os.unlink(os.path.join(dl, "vc6x"))
        reg = os.path.join(tmp, "system.reg")
        open(reg, "w").write('[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\'
                             '{11111111-2222-3333-4444-555555555555}]\n"DisplayName"="Wine Mono"\n')
        os.symlink(reg, os.path.join(env, "system.reg"))
        assert mono_products(env) == [], "a linked system.reg is not read"
        os.unlink(os.path.join(env, "system.reg"))
        os.mkfifo(os.path.join(env, "system.reg"))
        assert mono_products(env) == [], "a FIFO is refused without blocking"
        os.unlink(os.path.join(env, "system.reg"))
        os.rename(reg, os.path.join(env, "system.reg"))
        assert mono_products(env) == ["{11111111-2222-3333-4444-555555555555}"], mono_products(env)
        # drive_c/vmmate swapped for a link: the removal of dl never reaches the host folder
        os.makedirs(os.path.join(host, "dl"))
        os.rename(os.path.join(env, "drive_c", "vmmate"), os.path.join(tmp, "old"))
        os.symlink(host, os.path.join(env, "drive_c", "vmmate"))
        guestio.GuestDir(env, ("drive_c", "vmmate")).remove("dl")
        assert os.path.isdir(os.path.join(host, "dl"))
    print("base-pro selftest ok")
    return 0


# ngen's failure exit (-1 as a Windows DWORD exit code)
NGEN_FAILED = 0xFFFFFFFF


def low_byte(code):
    """The Unix status a Wine process with Windows exit code `code` leaves (ntdll
    get_unix_exit_code): its low byte, or 1 when that byte is 0 but the code is not."""
    return 0 if code == 0 else (code & 0xFF) or 1


def exit_ok(r, ok_codes):
    """Whether run result `r` ended with one of `ok_codes` (full Windows codes). The controller
    reports the full code (exit_code_source "nt"); an engine without the exit log gives only the
    low byte ("unix_low_byte"), then compared as such."""
    code = r.get("exit_code")
    if code in ok_codes:
        return True
    return r.get("exit_code_source") == "unix_low_byte" and code in {low_byte(c) for c in ok_codes}


def drain_ngen(run, clr2):
    """Compile the native images the Framework installers only queued. Otherwise the .NET
    Runtime Optimization Service (mscorsvw.exe) starts working through the queue in every
    environment cloned from the base: measured 3-27 % idle CPU in Mission Planner, FORScan and
    Nextion runs on the first win64-v2-pro2; drained, the service no longer runs and the apps
    reach their window faster (Mission Planner 33.7 -> 15.7 s, Nextion 25.8 -> 20.4 s).
    The v4 ngen exits -1 (0xFFFFFFFF; 255 where only the low byte is known) ("Failed to load the
    runtime", 0x80131700) on the queued items that are CLR 2 assemblies (System.Xml.Linq 3.5, ...) after compiling the rest (~12 min per
    arch under Rosetta); the v2 ngens then report "All compilation targets are up to date"."""
    dirs = ["Framework64\\v4.0.30319", "Framework\\v4.0.30319"]
    if clr2:
        dirs += ["Framework64\\v2.0.50727", "Framework\\v2.0.50727"]
    for d in dirs:
        run(f"C:\\windows\\Microsoft.NET\\{d}\\ngen.exe", ["executeQueuedItems", "/nologo"],
            timeout_ms=3600000, ok_codes=(0, NGEN_FAILED) if "v4.0" in d and clr2 else (0,))


def main():
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--from", dest="base", default="win64-ref1-full")
    ap.add_argument("--name", default="win64-v2-pro")
    ap.add_argument("--no-dotnet35", action="store_true", help="skip .NET Framework 3.5 SP1 (CLR 2)")
    ap.add_argument("--resume", metavar="ENV", help="continue an interrupted build in ENV after its .NET installs")
    a = ap.parse_args()
    pins = [("dotnet40", DOTNET40), ("dotnet48", DOTNET48), ("vc6", VC6)]
    if not a.no_dotnet35:
        pins.append(("dotnet35", DOTNET35))
    files = {k: fetch(*v) for k, v in pins}
    s = Session()
    env = None
    done = False
    t0 = time.monotonic()

    def run(exe, args, timeout_ms=120000, ok_codes=(0,)):
        r = s.call("run", env=env, exe=exe, args=args, timeout_ms=timeout_ms)
        if not exit_ok(r, ok_codes):
            raise Fail(f"{exe} {args}: exit {r.get('exit_code')} ({r.get('exit_code_source')}) "
                       f"{(r.get('output') or '')[-300:]}")
        return r

    def reg(op, key, name=None, typ="REG_SZ", data=None):
        args = [op, key] + (["/v", name] if name else []) + (["/t", typ, "/d", str(data)] if data is not None else []) + ["/f"]
        run("C:\\windows\\system32\\reg.exe", args, ok_codes=(0, 1) if op == "delete" else (0,))

    def gone(key, name):
        """Delete a value and confirm from a fresh process that it stays deleted (once, a delete
        made right after the 3.5 setup was seen back in the next session)."""
        for _ in range(3):
            reg("delete", key, name)
            r = s.call("run", env=env, exe="C:\\windows\\system32\\reg.exe", args=["query", key, "/v", name],
                       timeout_ms=120000)
            if r.get("exit_code") == 1:
                return
        raise Fail(f"{key}\\{name} could not be deleted")

    try:
        if a.resume:
            # Continue an interrupted build after its Framework installs (the environment
            # already has .NET 4.0/4.8/3.5 and their registry settings).
            env = a.resume
            if not any(x["env"] == env for x in s.call("env_list")["envs"]):
                raise Fail(f"no environment {env}")
            env_dir = os.path.join(HOME, "prefixes", env)
            print(f"env {env} (resumed)", flush=True)
        else:
            e = s.call("env_create", base=a.base)
            env, env_dir = e["env"], e["dir"]
            print(f"env {env} from {a.base}", flush=True)
            for code in mono_products(env_dir):
                run("C:\\windows\\system32\\msiexec.exe", ["/x", code, "/qn"], timeout_ms=300000, ok_codes=(0, 1605))
                print(f"  removed Wine Mono {code}", flush=True)
            for k, p in files.items():
                s.call("install", env=env, path=p, dest=f"C:\\vmmate\\dl\\{os.path.basename(p)}", sha256=sha256(p))
            reg("add", "HKCU\\Software\\Wine\\DllOverrides", "fusion", data="builtin")
            reg("add", "HKCU\\Software\\Wine", "Version", data="winxp")
            run("C:\\vmmate\\dl\\dotNetFx40_Full_x86_x64.exe", ["/q", "/norestart"], timeout_ms=1800000,
                ok_codes=(0, 3010))
            print(f"  .NET 4.0 ({time.monotonic() - t0:.0f} s)", flush=True)
            reg("add", "HKCU\\Software\\Wine\\DllOverrides", "mscoree", data="native")
            ndp = "HKLM\\Software\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full"
            reg("add", ndp, "Install", "REG_DWORD", 1)
            reg("add", ndp, "Version", data="4.0.30319")
            reg("add", "HKLM\\Software\\Microsoft\\.NETFramework", "OnlyUseLatestCLR", "REG_DWORD", 1)
            reg("add", "HKLM\\Software\\Wow6432Node\\Microsoft\\.NETFramework", "OnlyUseLatestCLR", "REG_DWORD", 1)
            reg("add", "HKCU\\Software\\Wine", "Version", data="win7")
            run("C:\\vmmate\\dl\\ndp48-x86-x64-allos-enu.exe", ["/sfxlang:1027", "/q", "/norestart"], timeout_ms=3600000,
                ok_codes=(0, 3010))
            print(f"  .NET 4.8 ({time.monotonic() - t0:.0f} s)", flush=True)
            reg("delete", "HKCU\\Software\\Wine\\DllOverrides", "fusion")
            if not a.no_dotnet35:
                for n in NET_NAMED_BUILTINS:
                    reg("add", "HKCU\\Software\\Wine\\DllOverrides", n, data="native,builtin")
                reg("add", "HKCU\\Software\\Wine\\WineDbg", "ShowCrashDialog", "REG_DWORD", 0)
                reg("add", "HKCU\\Software\\Wine", "Version", data="winxp64")
                run("C:\\vmmate\\dl\\dotnetfx35.exe", ["/q", "/norestart", "/lang:ENU"], timeout_ms=3600000,
                    ok_codes=(0, 3010))
                print(f"  .NET 3.5 SP1 ({time.monotonic() - t0:.0f} s)", flush=True)
                reg("delete", "HKCU\\Software\\Wine\\WineDbg", "ShowCrashDialog")
                gone("HKLM\\Software\\Microsoft\\.NETFramework", "OnlyUseLatestCLR")
                gone("HKLM\\Software\\Wow6432Node\\Microsoft\\.NETFramework", "OnlyUseLatestCLR")
            reg("delete", "HKCU\\Software\\Wine", "Version")
        # VC6 redistributable: two IExpress layers, extracted only (/T /C /Q never installs).
        # A half-extracted folder from an interrupted run makes IExpress ask to overwrite
        # (no console: it waits forever), so start from empty folders.
        for d in ("vc6", "vc6x"):
            dl_dir(env_dir).remove(d)
        run("C:\\vmmate\\dl\\VC6RedistSetup_deu.exe", ["/T:C:\\vmmate\\dl\\vc6", "/C", "/Q"])
        run("C:\\vmmate\\dl\\vc6\\vcredist.exe", ["/T:C:\\vmmate\\dl\\vc6x", "/C", "/Q"])
        # copied inside the environment (the guest's own cmd): a file of the environment is never
        # a Mac source for an agent's install
        for dll in ("mfc42.dll", "mfc42u.dll"):
            if not dl_dir(env_dir).is_file(f"vc6x/{dll}"):
                raise Fail(f"{dll} missing from the VC6 redistributable")
            run("C:\\windows\\system32\\cmd.exe",
                ["/c", "copy", "/y", f"C:\\vmmate\\dl\\vc6x\\{dll}", f"C:\\windows\\syswow64\\{dll}"])
        print("  mfc42.dll, mfc42u.dll", flush=True)
        with tempfile.TemporaryDirectory() as td:
            open(os.path.join(td, "probe.cs"), "w").write(PROBE)
            s.call("install", env=env, path=td, dest="C:\\vmmate\\dl\\probe")
        fw = "C:\\windows\\Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe"
        run(fw, ["/nologo", "/out:C:\\vmmate\\dl\\probe\\probe.exe", "C:\\vmmate\\dl\\probe\\probe.cs"])
        out = (run("C:\\vmmate\\dl\\probe\\probe.exe", []).get("output") or "").strip()
        m = re.search(r"clr=4\.0\.30319\.(\d+)", out)
        if not m or int(m.group(1)) < 42000:
            raise Fail(f".NET 4.8 check failed: {out!r}")
        print(f"  check: {out}", flush=True)
        if not a.no_dotnet35:
            fw2 = "C:\\windows\\Microsoft.NET\\Framework\\v2.0.50727\\csc.exe"
            run(fw2, ["/nologo", "/out:C:\\vmmate\\dl\\probe\\probe2.exe", "C:\\vmmate\\dl\\probe\\probe.cs"])
            out2 = (run("C:\\vmmate\\dl\\probe\\probe2.exe", []).get("output") or "").strip()
            m2 = re.search(r"clr=2\.0\.50727\.(\d+)", out2)
            if not m2 or int(m2.group(1)) < 3053:
                raise Fail(f".NET 3.5 SP1 (CLR 2) check failed: {out2!r}")
            print(f"  check: {out2}", flush=True)
        drain_ngen(run, not a.no_dotnet35)
        print(f"  ngen queues drained ({time.monotonic() - t0:.0f} s)", flush=True)
        s.call("stop", env=env)
        # installers and probe stay out of the base
        guestio.GuestDir(env_dir, ("drive_c", "vmmate")).remove("dl")
        snap = s.call("base_snapshot", env=env, name=a.name)
        print(f"base {snap.get('base')} ready ({time.monotonic() - t0:.0f} s)")
        done = True
    finally:
        if env and a.resume and not done:
            # A resumed environment holds 30+ minutes of installs: keep it for another --resume.
            print(f"kept environment {env} for --resume (env_destroy it when done)", file=sys.stderr)
        elif env:
            try:
                s.call("env_destroy", env=env)
            except Fail as err:
                print(f"env_destroy: {err}", file=sys.stderr)
        s.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Fail as err:
        sys.exit(f"base-pro: {err}")
