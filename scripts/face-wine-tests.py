#!/usr/bin/env python3 -I
"""Wine's conformance tests against vmmate's Rust PE faces on Linux Wine.

  scripts/face-wine-tests.py [--wine-build DIR] [--modules windowscodecs,bcrypt] [--arch x86_64,i386]
        [--units a,b] [--timeout SEC] [--out DIR] [--write]
        [--changed-since REF]   only the families whose crate (or a local dependency) or harness changed
  scripts/face-wine-tests.py --selftest        the output parser, the comparison and the table (no Wine)

For each module (FAMILIES: the face crate and the controller switch that installs it) and arch, every test
unit of Wine's own <module>_test.exe (built by scripts/wine-linux-build.sh, Wine 11.18) runs twice, each
side in its own prefix: "builtin" (WINEDLLOVERRIDES=<module>=b: Wine's module) and "face" (the set from
scripts/build-module.py <module> --linux in system32/syswow64, <module>=n,b: what the switch installs, with
every export the crate does not serve forwarded to Wine's copy). A unit's result is its summed summary lines
(executed, todo, failures, skipped; child processes print their own) and its failing check sites (file:line).
A face-only failure is a site failing with the face and not with the builtin, or a face crash/timeout; a
site failing on both is recorded as shared (Wine's own gap), not chased; more skipped or fewer executed
checks with the face count as face-only too. VMMATE_MODSTATS counts the calls the Rust side served and
forwarded per unit, and a face run that writes no stats file is "not-loaded" (a face-only failure), so a
pass is not vacuous. A family's "extra" modes (windowscodecs: wic2, VMMATE_WIC2=1) run in the face prefix
and are reported, never gating. Family kinds: "cdylib" faces (uianimation, coremessaging:
the crate whole as <module>.dll, Wine's copy beside it) prove their load with +loaddll; the "helper" family
(secur32) runs Wine's builtin on both sides with Samba's ntlm_auth (builtin side) or vmmate-ntlm-auth (face
side) first on PATH, its starts and exit statuses logged by a wrapper. A face site whose only reports are
todo_wine checks that passed ("todo fixed": Windows' behaviour) counts as face-better.

--write merges the results into docs/compat/face-parity.json (per module and arch; other rows kept) and
regenerates docs/compat/face-parity.md from it. Exit 1 when a face-only failure is not listed in the
family's "known" map (with its reason), 2 on a harness error. Linux x86_64 only; Wine's test exes and the
prefix are scratch (--out, default ${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/flip-parity/face-tests), never committed.
"""
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "compat", "face-parity.json")
TABLE = os.path.join(ROOT, "docs", "compat", "face-parity.md")

KNOWN_QUEUE2 = ("Release counts only: IDispatcherQueue2_Release returns 4 (Windows: 2 on the current thread, 3 on "
                "a dedicated one): the queue's message-only window and the per-thread map behind GetForCurrentThread "
                "each hold a reference; the action's counts are one lower than Windows' (see 516/518), and the "
                "handler count is the race of 527. Weak references would change shipped queue lifetimes for "
                "Release return values COM leaves undefined")
KNOWN_ASYNC = ("Windows' controller keeps a reference to its ShutdownQueueAsync action after it completes; ours "
               "does not, so a completion handler that captures the controller cannot form a cycle (the action "
               "keeps its handler for get_Completed)")
KNOWN_RACE = ("a race, about 2 runs in 3 here: the dedicated thread still holds the ShutdownCompleted handler for "
              "the Invoke it is returning from (COM requires the caller's reference) when the woken test thread "
              "releases its own")


def known_reason(known, unit, site, face):
    """The reason a face-only site is accepted, or None. A known entry is a reason, or (reason, messages): then
    every "Test failed" message the face prints at that site must contain one of the messages."""
    k = known.get(f"{unit} {site}")
    if not isinstance(k, tuple):
        return k
    reason, allowed = k
    msgs = face.get("msgs", {}).get(site, [])
    pats = [re.compile(r"(?<!\w)" + re.escape(a) + r"(?!\w)") for a in allowed]
    return reason if all(any(p.search(m) for p in pats) for m in msgs) else None


# test program -> the face it runs against. "face": the module the set replaces (default: the test program's
# own; usp10's tests reach gdi32's Uniscribe exports, which Wine's usp10 forwards to). "shipped": the arches
# whose face the product installs (x86_64 stands for ARM64EC: the same Rust; others are run for Wine-API parity
# of the same Rust and labelled). "features": cargo features of the test build (build-module --linux). "env":
# the environment every face mode runs with (what the switch sets in the app's process). "extra": optional face
# modes with their environment, reported in their own columns; those named in "gating" are parity verdicts
# like the face mode (default-on paths), the others never gate. "flag": a regex for output lines that count as
# a face-only failure of the mode that prints them (a verify switch's mismatch trace). "rust_optional": the
# reason a run whose face serves no call in Rust is still a verdict (a forwarding check of the front).
# "known": face-only failures accepted with a reason ("<unit> <site>" -> reason); every other face-only
# failure fails the run. "exact": gating extra modes the known map does not cover (a mode that fixes a known
# difference: any face-only failure there fails the run).
# why the CRT faces have no i386 row: no i386 set ships, and the i386 build is not a valid face (the exports! macro's
# non-lean exports are extern "system", stdcall on i386, while the CRT is cdecl: the i386 DLL's _stricmp & co. are
# msvcrt.dll's import thunks, i.e. the front again; build-module's check_crt_calls refuses it)
CRT_I386 = ("i386 not run: no i386 CRT set ships (i386 apps reach Wine's i386 CRT through the emulator's ndll binding), "
            "and an i386 build would export msvcrt.dll's own import thunks for its stdcall-declared exports "
            "(_stricmp & co.; build-module refuses it).")
# why dsound8's effects checks differ: the face runs a buffer's DMOs on the voice as mixed and says so in the media
# type; Wine gives the DMO the buffer's own format, and Wine's test DMO accepts only 8-bit PCM
DSOUND_FX = ("the face runs a buffer's effects on the voice as mixed (32-bit float in the device's channels and rate) "
             "and gives the DMOs that stream's type; Wine and Windows give them the buffer's own PCM format. Wine's "
             "test DMO accepts only 8-bit PCM, so SetFX fails and the Discontinuity and processing checks after it "
             "fail with it. Effect DMOs that take float (Microsoft's dsdmo effects do) work. Follow-up: run effects "
             "on the buffer's samples in its format before resampling, as Wine's filter_samples does.")
FAMILIES = {
    # the module serves a process only when its switch reaches it (with neither VMMATE_WIC=1 nor
    # VMMATE_WIC_GUARD=1 every export is Wine's); "guard" is the guard-only level (docs/designs/wic-guard-only.md)
    "windowscodecs": {"crate": "vmmate-wic", "switch": "VMMATE_WIC", "shipped": ("x86_64", "i386"), "features": None,
                      "env": {"VMMATE_WIC": "1"},
                      "extra": {"wic2": {"VMMATE_WIC2": "1"}, "guard": {"VMMATE_WIC": "0", "VMMATE_WIC_GUARD": "1"}},
                      "known": {}},
    # package.sh module_faces: bcrypt ships on aarch64 + ARM64EC only (the i386 face declines to Wine),
    # and its Rust serves only there; serve-x86 makes the x86 builds serve every algorithm but AES (ARMv8-only)
    "bcrypt": {"crate": "vmmate-bcrypt", "switch": "VMMATE_CRYPTO", "shipped": ("x86_64",), "features": "serve-x86",
               "extra": {}, "known": {},
               "note": "serve-x86 serves every algorithm but AES (vmmate-crypto's AES is ARMv8-only: AES calls go "
                       "to Wine's copy here) and runs the portable hash and bignum kernels; ARM64EC's AES and ARMv8 "
                       "paths are covered only by the Mac run."},
    # FP1b: the default-on faces. The CRT sets ship on aarch64 + ARM64EC only (package.sh
    # module_faces; i386 apps reach Wine's i386 CRT natively through the emulator's export binding, ndll/ncrt):
    # i386 runs the same Rust for Wine-API parity on a 32-bit build.
    "msvcrt": {"crate": "vmmate-msvcrt", "switch": "VMMATE_CRT", "shipped": ("x86_64",), "features": None,
               "extra": {}, "known": {}, "skip_arches": {"i386": CRT_I386}, "note": CRT_I386},
    "ucrtbase": {"crate": "vmmate-ucrtbase", "switch": "VMMATE_CRT", "shipped": ("x86_64",), "features": None,
                 "extra": {}, "known": {}, "skip_arches": {"i386": CRT_I386}, "note": CRT_I386},
    # Uniscribe (gdi32's Script* exports, vmmate-text): usp10's tests, with the shaping cache's arms (on is the
    # default; 0 is the kill switch; verify compares every hit with a fresh analysis and traces a mismatch)
    "usp10": {"face": "gdi32", "crate": "vmmate-gdi32", "switch": "VMMATE_TEXT", "shipped": ("x86_64", "i386"),
              "features": None, "known": {},
              "extra": {"cache1": {"VMMATE_TEXT_CACHE": "1"}, "cache0": {"VMMATE_TEXT_CACHE": "0"},
                        "verify": {"VMMATE_TEXT_CACHE": "verify", "VMMATE_TEXT_TRACE": "1"}},
              "gating": ("cache1", "cache0", "verify"), "flag": r"vmmate-text: \w+ cache-mismatch"},
    # gdi32's own tests against the same set: every non-Script export is a forwarder of the generated front
    "gdi32": {"crate": "vmmate-gdi32", "switch": "VMMATE_TEXT", "shipped": ("x86_64", "i386"), "features": None,
              "extra": {}, "known": {},
              "rust_optional": "gdi32's tests call no Script* export: a forwarding check of the front"},
    # the module serves only with VMMATE_AUDIO=1 in its process (rustmods.rs: policy.rs sets it from the
    # switch); Wine's dsound tests skip without a device, so a run needs a PulseAudio server (a null sink)
    "dsound": {"crate": "vmmate-dsound", "switch": "VMMATE_AUDIO", "shipped": ("x86_64", "i386"), "features": None,
               "env": {"VMMATE_AUDIO": "1"}, "needs_audio": True,
               # DF1: effects on the buffer's own format, as Wine's (default off until a flip)
               "extra": {"fx": {"VMMATE_DSOUND_FX": "1"}}, "gating": ("fx",), "exact": ("fx",),
               "known": {f"dsound8 dsound8.c:{line}": DSOUND_FX for line in (1305, 1791, 1792, 1793, 1798, 1800, 1804, 1810)}},
    # map4 FP1c: the other default-on pieces. "kind" (default "modrt": a build-module set):
    # "cdylib" = the crate built whole as <module>.dll with Wine's copy beside it as <module>_wine.dll (what the
    # controller installs: crates/vmmate/src/uianim.rs, coremsg.rs), loaded proof from +loaddll; "helper" = no
    # DLL, Wine's builtin on both sides, the reference side runs Samba's ntlm_auth and the face side
    # vmmate-ntlm-auth, each first on PATH (msv1_0's unixlib.c posix_spawnp("ntlm_auth")). "arches": the arches
    # the family runs on; "units": the units that exercise it.
    "uianimation": {"crate": "vmmate-uianimation", "switch": "VMMATE_UIANIM", "shipped": ("x86_64",), "features": None,
                    "kind": "cdylib", "arches": ("x86_64",), "extra": {}, "known": {},
                    "note": "The x64 build only: package.sh ships no i386 or aarch64 build (aarch64 processes get "
                            "Wine's builtin), and the crate does not link for i686. rust = processes that loaded "
                            "the face (the crate has no per-call counter)."},
    "coremessaging": {"crate": "vmmate-coremsg", "switch": "VMMATE_COREMSG", "shipped": ("x86_64",), "features": None,
                      "kind": "cdylib", "arches": ("x86_64",), "extra": {},
                      # A known site lists the only "Test failed" messages it may show (Wine reports the
                      # helper's checks at its caller's line, 391-397): any other message there is open.
                      "known": {**{f"coremessaging coremessaging.c:{n}": (KNOWN_QUEUE2, (
                          "IDispatcherQueue2_Release ref 4", "IAsyncInfo_Release ref 1", "IAsyncAction_Release ref 0",
                          "ITypedEventHandler_DispatcherQueue_IInspectable_Release ref 1"))
                          for n in (391, 392, 393, 394, 396, 397)},
                          "coremessaging coremessaging.c:475": (KNOWN_QUEUE2, ("got ref 4",)),
                          "coremessaging coremessaging.c:516": (KNOWN_ASYNC, ("got ref 1",)),
                          "coremessaging coremessaging.c:518": (KNOWN_ASYNC, ("got ref 0",)),
                          "coremessaging coremessaging.c:527": (KNOWN_RACE, ("got ref 1",))},
                      "note": "The x64 build only: package.sh ships no i386 or aarch64 build (aarch64 processes "
                              "get Wine's builtin), and the crate does not link for i686. rust = processes that "
                              "loaded the face (the crate has no per-call counter)."},
    "secur32": {"crate": "vmmate-ntlm", "switch": "VMMATE_NTLM", "shipped": ("x86_64", "i386"), "features": None,
                "kind": "helper", "helper": "vmmate-ntlm-auth", "reference": "ntlm_auth", "units": ("ntlm", "negotiate"),
                "extra": {}, "known": {},
                "note": "The NTLM helper, not a DLL: Wine's secur32 and msv1_0 on both sides; \"builtin\" is Samba's "
                        "ntlm_auth (the second reference), \"face\" vmmate-ntlm-auth, each first on PATH, every start "
                        "and exit status logged (a nonzero exit or a start without --helper-protocol= fails). "
                        "Upstream msv1_0, without engine patches 0179/0180 (server NTLM2 keys: Mac only). "
                        "rust = helper processes started."},
}
ARCHES = {"x86_64": ("x86_64-windows", "system32"), "i386": ("i386-windows", "syswow64")}

SUMMARY = re.compile(r"(?:^|:)\s*(\w+): (\d+) tests? executed \((\d+) marked as todo, (?:(\d+) as flaky, )?"
                     r"(\d+) failures?\), (\d+) skipped\.")
FAILED = re.compile(r"(?:^|:)\s*([\w.\-]+\.c):(\d+):(?:\d+:)?\s*(Test failed|Test succeeded inside todo block)")
LOADED = re.compile(r'Loaded L"([^"]+)" at [0-9A-Fa-f]+: (native|builtin)')


def die(msg, code=2):
    print(f"face-wine-tests: {msg}", file=sys.stderr)
    sys.exit(code)


def parse_output(text, unit=None):
    """A unit's output -> {"executed", "todo", "failures", "skipped", "summary": bool, "sites": [file:line]}.
    Summary lines of every process (the unit and its children) are summed; "summary" needs one naming the
    unit itself (a child's summary does not hide a crash of the unit's own process; any name without unit)."""
    r = {"executed": 0, "todo": 0, "failures": 0, "skipped": 0, "summary": False, "sites": [], "todo_only": {},
         "msgs": {}}
    sites, failed, todo, msgs = set(), set(), {}, {}
    for line in text.splitlines():
        line = line.rstrip("\r")
        m = SUMMARY.search(line)
        if m:
            r["summary"] = r["summary"] or unit is None or m.group(1) == unit
            r["executed"] += int(m.group(2))
            r["todo"] += int(m.group(3))
            r["failures"] += int(m.group(5))
            r["skipped"] += int(m.group(6))
            continue
        m = FAILED.search(line)
        if m:
            site = f"{m.group(1)}:{m.group(2)}"
            sites.add(site)
            if m.group(3) == "Test failed":
                failed.add(site)
                msgs.setdefault(site, set()).add(line[m.end():].lstrip(": ").strip()[:200])
            else:
                todo[site] = todo.get(site, 0) + 1
    r["sites"] = sorted(sites)
    r["msgs"] = {s: sorted(v) for s, v in sorted(msgs.items())}
    # sites whose every report is a todo_wine check that passed: Windows' behaviour, which Wine marks todo
    r["todo_only"] = {s: n for s, n in sorted(todo.items()) if s not in failed}
    return r


def status(res):
    if res.get("timeout"):
        return "timeout"
    if not res["summary"]:
        return "crash"
    if res.get("loaded") is False:
        return "not-loaded"
    return "ok" if res["failures"] == 0 else "failures"


def compare(builtin, face):
    """One unit, both modes -> (verdict, face-only sites, shared sites). Verdicts: same (no failing site,
    both ran to their summary), face-only (a site failing with the face only, more failures with the face,
    or the face alone crashed/timed out), face-better (the builtin alone fails a site or crashes), shared
    (both fail the same sites)."""
    bs, fs = set(builtin["sites"]), set(face["sites"])
    fixed = todo_fixed(builtin, face)
    fs -= set(fixed)
    ffail = face["failures"] - sum(face["todo_only"][s] for s in fixed)
    only, shared = sorted(fs - bs), sorted(fs & bs)
    bdead = status(builtin) in ("crash", "timeout")
    fdead = status(face) in ("crash", "timeout", "not-loaded")
    if face.get("flagged"):
        only.append(f"{face['flagged']} flagged lines")
    if fdead and not bdead:
        return "face-only", only or [status(face)], shared
    if only:
        return "face-only", only, shared
    if bdead and fdead and face["executed"] < builtin["executed"]:
        # both died: a face that dies earlier hides the checks it never reached
        return "face-only", [f"{builtin['executed'] - face['executed']} fewer executed ({status(face)})"], shared
    if bdead:
        return ("shared" if fdead else "face-better"), [], shared
    if ffail > builtin["failures"]:
        return "face-only", [f"{ffail - builtin['failures']} unattributed failures"], shared
    # a face that sends checks down their skip path (or ends a loop early) fails nothing and checks less
    if face["skipped"] > builtin["skipped"]:
        return "face-only", [f"{face['skipped'] - builtin['skipped']} more skipped"], shared
    if face["executed"] < builtin["executed"]:
        return "face-only", [f"{builtin['executed'] - face['executed']} fewer executed"], shared
    if bs - fs or fixed:
        return "face-better", [], shared
    if shared or builtin["failures"]:
        return "shared", [], shared
    return "same", [], shared


def todo_fixed(builtin, face):
    """Sites only the face reports, each only as "Test succeeded inside todo block": a todo_wine check (Windows'
    behaviour, which Wine's own module lacks) that the face passes. Counted as face-better, not face-only."""
    return sorted(s for s in face.get("todo_only", {}) if s not in builtin["sites"])


def run(cmd, env, timeout, cwd=None):
    """-> (output, timed out). On a timeout the prefix's wineserver is killed: the loader alone dies with
    the subprocess, and the unit's children would hold the server (and the next wineserver -w)."""
    try:
        p = subprocess.run(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                           timeout=timeout)
        return p.stdout.decode("utf-8", "replace"), False
    except subprocess.TimeoutExpired as e:
        try:
            subprocess.run([env["WINESERVER"], "-k"], env=env, timeout=60)
        except (OSError, subprocess.TimeoutExpired) as k:
            die(f"wineserver -k after a timeout of {cmd[1:]} failed: {k}")
        return (e.stdout or b"").decode("utf-8", "replace"), True


def wine_env(build, prefix, overrides, extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("WINE", "VMMATE_", "DISPLAY", "WAYLAND"))}
    env.update({"WINEPREFIX": prefix, "WINEDEBUG": "-all", "WINEDLLOVERRIDES": overrides,
                "WINESERVER": os.path.join(build, "server", "wineserver")})
    env.update(extra or {})
    return env


def wineserver_wait(build, prefix):
    env = wine_env(build, prefix, "")
    try:
        subprocess.run([env["WINESERVER"], "-w"], env=env, timeout=120)
    except subprocess.TimeoutExpired:
        try:
            subprocess.run([env["WINESERVER"], "-k"], env=env, timeout=60)
        except (OSError, subprocess.TimeoutExpired) as k:
            die(f"wineserver -k in {prefix} failed: {k}")


def make_prefix(build, prefix):
    if os.path.isdir(os.path.join(prefix, "drive_c", "windows", "syswow64")):
        return
    os.makedirs(os.path.dirname(prefix), exist_ok=True)
    out, to = run([os.path.join(build, "wine"), "wineboot", "-i"], wine_env(build, prefix, "mscoree,mshtml="), 600)
    wineserver_wait(build, prefix)
    if to or not os.path.isdir(os.path.join(prefix, "drive_c", "windows", "syswow64")):
        die(f"wineboot failed in {prefix}: {out[-2000:]}")
    # Wine built --without-x has no display driver: the null driver gives the tests windows and DCs
    # (usp10 and gdi32 create a window; without one they assert)
    out, to = run([os.path.join(build, "wine"), "reg", "add", r"HKCU\Software\Wine\Drivers", "/v", "Graphics", "/d",
                   "null", "/f"], wine_env(build, prefix, ""), 120)
    wineserver_wait(build, prefix)
    if to or "successfully" not in out:
        die(f"setting the null display driver failed in {prefix}: {out[-1000:]}")


def parse_list(out):
    """<exe> --list output ("Valid test names:" then one indented name per line) -> unit names."""
    return [ln.strip() for ln in out.splitlines() if re.fullmatch(r"\s+\w+\s*", ln)]


def list_units(build, prefix, exe):
    out, _ = run([os.path.join(build, "wine"), exe, "--list"], wine_env(build, prefix, ""), 120)
    units = parse_list(out)
    if not units:
        die(f"{exe} --list printed no units: {out[-500:]}")
    return units


def modstats(d):
    """VMMATE_MODSTATS files (crates/vmmate-modrt: per export "name rust fallback vdiff") -> (files, rust,
    fallback, {export: [rust, fallback]}). A face process writes one file at its exit, so files == 0 means the
    face never loaded (or the process died before DllMain's detach) and a builtin run must write none."""
    files = rust = fallback = 0
    per = {}
    for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        if not f.endswith(".modstats"):
            continue
        files += 1
        for line in open(os.path.join(d, f), errors="replace"):
            p = line.split()
            if len(p) >= 3 and not line.startswith("#") and p[1].isdigit() and p[2].isdigit():
                rust += int(p[1])
                fallback += int(p[2])
                e = per.setdefault(p[0], [0, 0])
                e[0] += int(p[1])
                e[1] += int(p[2])
    return files, rust, fallback, per


def native_loads(text, module):
    """+loaddll output -> how many processes loaded system32\\<module>.dll as native (debugstr_w doubles the
    backslashes; <module>_wine.dll and the syswow64 copy do not count)."""
    return sum(1 for m in LOADED.finditer(text) if m.group(2) == "native"
               and re.search(r"\\system32\\+" + re.escape(module) + r"\.dll$", m.group(1), re.I))


def helper_log(path):
    """The ntlm_auth wrapper's log (helper_wrapper) -> (protocol starts, [bad]): "start <pid> <argv>" when a helper
    starts and "exit <pid> <rc>" when it ends. Only --helper-protocol= starts count (--version proves nothing);
    any other argv, a nonzero exit (named by its protocol) or a start that never exits is bad."""
    starts, bad, proto = 0, [], {}
    for line in open(path, errors="replace") if os.path.isfile(path) else []:
        word, _, rest = line.rstrip("\n").partition(" ")
        pid, _, rest = rest.partition(" ")
        if word == "start":
            if rest.startswith("--helper-protocol="):
                starts += 1
                proto[pid] = rest.split()[0].partition("=")[2]
            elif rest != "--version":
                bad.append(f"helper argv {rest[:60]}")
                proto[pid] = "argv"
            else:
                proto[pid] = "version"
        elif word == "exit":
            p = proto.pop(pid, "unknown")
            if rest != "0":
                bad.append(f"helper exit {rest} ({p})")
    bad += [f"helper never exited ({p})" for p in proto.values()]
    return starts, bad


def helper_wrapper(d, real, log):
    """d/ntlm_auth: runs the real helper with msv1_0's argv, stdin and stdout untouched, and logs its start and
    exit status (msv1_0 finds it first on PATH: unixlib.c ntlm_fork's posix_spawnp)."""
    os.makedirs(d, exist_ok=True)
    w = os.path.join(d, "ntlm_auth")
    log, real = shlex.quote(os.path.abspath(log)), shlex.quote(os.path.abspath(real))
    with open(w, "w") as f:
        f.write(f"#!/bin/sh\nprintf 'start %s %s\\n' \"$$\" \"$*\" >> {log}\n{real} \"$@\"\nrc=$?\n"
                f"printf 'exit %s %s\\n' \"$$\" \"$rc\" >> {log}\nexit $rc\n")
    os.chmod(w, 0o755)
    return d


def run_unit(build, prefix, exe, module, unit, mode, override, env_extra, timeout, out, arch, kind="modrt",
             flag=None):
    stats = os.path.join(out, "stats", module, arch, unit, mode)
    shutil.rmtree(stats, ignore_errors=True)
    os.makedirs(stats)
    extra = dict(env_extra, VMMATE_MODSTATS="Z:" + stats.replace("/", "\\"))
    hlog = os.path.join(stats, "helper.log")
    if kind == "cdylib":
        extra["WINEDEBUG"] = "-all,+loaddll"
    elif kind == "helper":
        real = extra.pop("HELPER")
        extra["PATH"] = helper_wrapper(os.path.join(stats, "bin"), real, hlog) + os.pathsep + os.environ.get("PATH", "")
        extra["VMMATE_HOSTNAME"] = os.uname().nodename
    env = wine_env(build, prefix, override, extra)
    text, to = run([os.path.join(build, "wine"), exe, unit], env, timeout, cwd=os.path.dirname(exe))
    wineserver_wait(build, prefix)
    log = os.path.join(out, "logs", module, arch, f"{mode}_{unit}.log")
    os.makedirs(os.path.dirname(log), exist_ok=True)
    with open(log, "w") as f:
        f.write(text)
    p = parse_output(text, unit)
    p["timeout"] = to
    if flag and mode != "builtin":
        p["flagged"] = len(re.findall(flag, text))
    if kind == "cdylib":
        files = native_loads(text, module)
        p["rust_calls"], p["fallback_calls"] = files, 0
    elif kind == "helper":
        files, bad = helper_log(hlog)
        p["rust_calls"], p["fallback_calls"] = (files if mode != "builtin" else 0), 0
        p["helper_starts"], p["helper_bad"] = files, bad
        p["sites"] = sorted(set(p["sites"]) | set(bad))
        p["failures"] += len(bad)
    else:
        files, p["rust_calls"], p["fallback_calls"], per = modstats(stats)
        if mode == "face":
            p["exports"] = {k: v for k, v in sorted(per.items()) if v[0] or v[1]}
    if mode == "builtin" and files and kind != "helper":
        die(f"{module} {arch} {unit}: the builtin run loaded the face ({stats})")
    if mode != "builtin":
        p["loaded"] = files > 0
    p["status"] = status(p)
    return p


def cargo(args, out):
    env = dict(os.environ, CARGO_TARGET_DIR=os.path.join(out, "target"))
    r = subprocess.run(["cargo", *args], cwd=ROOT, env=env, capture_output=True, text=True)
    if r.returncode:
        die(f"cargo {' '.join(args)} failed: {r.stderr[-1500:]}")
    return os.path.join(out, "target")


def coff_exports(dll):
    """llvm-readobj --coff-exports (the pinned llvm-mingw) -> (served names, forwarded names)."""
    llvm = subprocess.run([os.path.join(ROOT, "scripts", "wine-linux-build.sh"), "--print-llvm"],
                          capture_output=True, text=True).stdout.strip()
    r = subprocess.run([os.path.join(llvm, "llvm-readobj"), "--coff-exports", dll], capture_output=True, text=True)
    if r.returncode:
        die(f"llvm-readobj {dll}: {r.stderr[-500:]}")
    served, fwd = [], []
    for block in r.stdout.split("Export {")[1:]:
        name = re.search(r"Name: (\S+)", block)
        if name:
            (fwd if "ForwardedTo:" in block else served).append(name.group(1))
    return sorted(served), sorted(fwd)


def build_set(build, module, fam, arches, out, built):
    """The face files per arch (sets/<module>/<system32|syswow64>/) -> (sets dir, manifest {"faces": {arch:
    {"served", "forwarded"}}}). modrt: build-module.py --linux for the family's face module, once per
    (face, crate, features, arches) of this run (built: {key: sets dir}; gdi32 and usp10 share one set);
    cdylib: the crate as <module>.dll and Wine's as <module>_wine.dll (x86_64 only); helper: no files."""
    sets = os.path.join(out, "sets", module)
    kind = fam.get("kind", "modrt")
    if kind == "modrt":
        face = fam.get("face", module)
        key = (face, fam["crate"], fam["features"], tuple(arches))
        sets = built.get(key) or sets
        if key not in built:
            r = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "scripts", "build-module.py"), face,
                                "--crate", fam["crate"], "--linux", build, "--faces", ",".join(arches), "--out", sets,
                                *(["--features", fam["features"]] if fam["features"] else [])],
                               capture_output=True, text=True)
            if r.returncode:
                die(f"build-module {face} --linux failed: {r.stdout[-1500:]}{r.stderr[-1500:]}")
            built[key] = sets
        return sets, json.load(open(os.path.join(sets, "manifest.json")))
    shutil.rmtree(sets, ignore_errors=True)
    faces = {}
    for arch in arches:
        os.makedirs(os.path.join(sets, ARCHES[arch][1]))
        if kind == "helper":
            faces[arch] = {"served": [fam["helper"]], "forwarded": []}
            continue
        if arch != "x86_64":
            die(f"{module}: the cdylib kind builds x86_64 only")
        target = cargo(["rustc", "-q", "--release", "-p", fam["crate"], "--target", "x86_64-pc-windows-gnu",
                        "--crate-type", "cdylib"], out)
        with open(os.path.join(ROOT, "crates", fam["crate"], "Cargo.toml"), "rb") as f:
            lib = tomllib.load(f).get("lib", {}).get("name", fam["crate"].replace("-", "_"))
        dst = os.path.join(sets, "system32")
        shutil.copyfile(os.path.join(target, "x86_64-pc-windows-gnu", "release", f"{lib}.dll"),
                        os.path.join(dst, f"{module}.dll"))
        shutil.copyfile(os.path.join(build, "dlls", module, "x86_64-windows", f"{module}.dll"),
                        os.path.join(dst, f"{module}_wine.dll"))
        served, fwd = coff_exports(os.path.join(dst, f"{module}.dll"))
        faces[arch] = {"served": served, "forwarded": fwd}
    return sets, {"faces": faces}


def run_module(build, module, arches, units_filter, timeout, out, built=None):
    """built: {(face, crate, features, arches): sets dir} of this run (gdi32 and usp10 share one set)."""
    fam = FAMILIES[module]
    kind = fam.get("kind", "modrt")
    face = fam.get("face", module)
    for arch, why in fam.get("skip_arches", {}).items():
        if arch in arches:
            print(f"{module} {arch}: {why}", flush=True)
    arches = [a for a in arches if a in fam.get("arches", ARCHES) and a not in fam.get("skip_arches", {})]
    if not arches:
        return {}
    sets, manifest = build_set(build, module, fam, arches, out, {} if built is None else built)
    # one prefix per side: the face may write registry keys that would leak into the builtin baseline
    prefixes = {side: os.path.join(out, "pfx", f"{module}-{side}") for side in ("builtin", "face")}
    for side, prefix in prefixes.items():
        shutil.rmtree(prefix, ignore_errors=True)  # no face files or registry keys of an earlier run
        make_prefix(build, prefix)
        for arch in arches:
            sub = ARCHES[arch][1]
            for f in os.listdir(os.path.join(sets, sub)):
                dst = os.path.join(prefix, "drive_c", "windows", sub, f)
                if side == "face":
                    shutil.copyfile(os.path.join(sets, sub, f), dst)
                elif os.path.exists(dst) and f.startswith(("vmmate_", f"{face}_wine")):
                    die(f"{dst}: a face file in the builtin prefix")
    modes = [("builtin", f"{face}=b", {}), ("face", f"{face}=n,b", fam.get("env", {}))]
    note = fam.get("note", "")
    if kind == "helper":
        ref = shutil.which(fam["reference"])
        ref = ref and os.path.abspath(ref)
        if not ref:
            die(f"{module}: no {fam['reference']} on PATH (the reference helper: Ubuntu's winbind package)")
        ver = subprocess.run([ref, "--version"], capture_output=True, text=True).stdout.strip()
        note = f"Reference: {ref} ({ver}). {note}"
        ours = os.path.join(cargo(["build", "-q", "--release", "-p", fam["crate"], "--bin", fam["helper"]], out),
                            "release", fam["helper"])
        env = fam.get("env", {})
        modes = [("builtin", "", dict(env, HELPER=ref)), ("face", "", dict(env, HELPER=ours))]
    modes += [(name, f"{face}=n,b", dict(fam.get("env", {}), **env)) for name, env in sorted(fam["extra"].items())]
    rows = {}
    for arch in arches:
        exe = os.path.join(build, "dlls", module, "tests", ARCHES[arch][0], f"{module}_test.exe")
        if not os.path.isfile(exe):
            die(f"{exe} missing (scripts/wine-linux-build.sh builds the tests)")
        units = [u for u in list_units(build, prefixes["builtin"], exe) if (not units_filter or u in units_filter)
                 and u in fam.get("units", (u,))]
        face_info = manifest["faces"][arch]
        row = {"face": face, "crate": fam["crate"], "switch": fam["switch"], "shipped": arch in fam["shipped"],
               "features": fam["features"], "note": note,
               "served_exports": face_info["served"], "forwarded_exports": len(face_info["forwarded"]),
               "units": {}}
        for unit in units:
            res = {}
            for mode, ov, env in modes:
                prefix = prefixes["builtin" if mode == "builtin" else "face"]
                res[mode] = run_unit(build, prefix, exe, module, unit, mode, ov, env, timeout, out, arch, kind,
                                     fam.get("flag"))
            verdict, only, shared = compare(res["builtin"], res["face"])
            u = {"verdict": verdict, "face_only": only, "shared": shared,
                 "todo_fixed": todo_fixed(res["builtin"], res["face"]), **res}
            for mode, _, _ in modes[2:]:
                u[f"{mode}_verdict"], u[f"{mode}_only"], _ = compare(res["builtin"], res[mode])
            row["units"][unit] = u
            gated = [(only, res["face"])] + [(u[f"{m}_only"], res[m]) for m in fam.get("gating", ())
                                             if u[f"{m}_verdict"] == "face-only"]
            exact = any(u[f"{m}_verdict"] == "face-only" for m in fam.get("exact", ()))
            known = not exact and all(known_reason(fam["known"], unit, s, r) for g, r in gated for s in g)
            failing = verdict == "face-only" or len(gated) > 1
            tag = "" if not failing else (" (known)" if known else " (OPEN)")
            b, f = res["builtin"], res["face"]
            extra = "".join(f" {m}: {u[m + '_verdict']}" for m, _, _ in modes[2:])
            print(f"{module} {arch} {unit}: {verdict}{tag} builtin {b['status']} {b['failures']}/{b['executed']} "
                  f"face {f['status']} {f['failures']}/{f['executed']} rust {f['rust_calls']} fwd "
                  f"{f['fallback_calls']}{extra}" + (f" only: {', '.join(only)}" if only else "")
                  + (f" todo fixed: {', '.join(u['todo_fixed'])}" if u["todo_fixed"] else ""), flush=True)
        idle = [n for n, u in row["units"].items() if kind == "helper" and not u["builtin"].get("helper_starts")]
        if idle:
            die(f"{module} {arch}: the reference helper never started in {', '.join(idle)} (a vacuous comparison)")
        rows[arch] = row
    return rows


# changes that can move every face: the harness, the workspace manifest and lock, the toolchain and cargo config
HARNESS = ("scripts/face-wine-tests.py", "scripts/build-module.py", "scripts/wine-linux-build.sh", "Cargo.toml",
           "Cargo.lock", "rust-toolchain.toml", "rust-toolchain", ".cargo/config.toml")


def crate_dirs(packages):
    """cargo metadata's packages -> {crate: (its directory relative to ROOT, [its path dependencies])}."""
    out = {}
    for p in packages:
        d = os.path.relpath(os.path.dirname(p["manifest_path"]), ROOT)
        out[p["name"]] = (d, [x["name"] for x in p.get("dependencies", []) if x.get("path")
                              and x.get("kind") in (None, "normal", "build")])
    return out


def touched(changed, crates, modules=None):
    """The families a change can affect: every one when a harness script changed, else those whose crate or
    one of its local dependencies (transitively, e.g. vmmate-modrt, vmmate-text) has a changed file."""
    modules = list(modules or FAMILIES)
    if any(f in HARNESS for f in changed):
        return modules
    hit = []
    for m in modules:
        seen, todo = set(), [FAMILIES[m]["crate"]]
        while todo:
            c = todo.pop()
            if c in seen or c not in crates:
                continue
            seen.add(c)
            todo += crates[c][1]
        dirs = [crates[c][0] + "/" for c in seen]
        if any(f.startswith(d) for f in changed for d in dirs):
            hit.append(m)
    return hit


def changed_since(base):
    """Files changed since HEAD's merge base with the ref base: commits, the working tree (staged or not)
    and untracked files, so a dirty tree is judged by what it holds."""
    mb = subprocess.run(["git", "merge-base", base, "HEAD"], cwd=ROOT, capture_output=True, text=True)
    if mb.returncode:
        die(f"git merge-base {base} HEAD failed: {mb.stderr.strip()}")
    r = subprocess.run(["git", "diff", "--name-only", mb.stdout.strip()], cwd=ROOT, capture_output=True,
                       text=True, check=True)
    u = subprocess.run(["git", "ls-files", "-o", "--exclude-standard"], cwd=ROOT, capture_output=True, text=True,
                       check=True)
    return sorted({ln for ln in (r.stdout + u.stdout).splitlines() if ln})


def audio_device():
    """A PulseAudio server Wine's winepulse.drv can open (Linux Wine built --with-pulse)."""
    try:
        return subprocess.run(["pactl", "info"], capture_output=True, timeout=10).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def open_failures(data):
    """Face-only failures of the shipped default (the "face" mode) not listed in the family's known map, and a
    module/arch whose face served no call in Rust at all (a vacuous parity: everything went to Wine's copy)."""
    bad = []
    for module, arches in data.items():
        fam = FAMILIES.get(module, {})
        known = fam.get("known", {})
        for arch, row in arches.items():
            if row["units"] and not fam.get("rust_optional") \
                    and not sum(u["face"]["rust_calls"] for u in row["units"].values()):
                bad.append(f"{module} {arch}: no call served in Rust (every call forwarded to Wine's copy)")
            for unit, u in row["units"].items():
                if u["verdict"] == "face-only":
                    bad += [f"{module} {arch} {unit} {s}" for s in u["face_only"]
                            if not known_reason(known, unit, s, u["face"])]
                for m in fam.get("gating", ()):
                    if u.get(f"{m}_verdict") == "face-only":
                        bad += [f"{module} {arch} {unit} {m}: {s}" for s in u[f"{m}_only"]
                                if m in fam.get("exact", ()) or not known_reason(known, unit, s, u.get(m, {}))]
    return bad


def merge(data, results):
    """Merge a run into the stored data: per module and arch, the row's fields are the run's and its units
    are added or replaced one by one (a --units run keeps the other units)."""
    for module, rows in results.items():
        for arch, row in rows.items():
            old = data.setdefault(module, {}).get(arch, {})
            units = dict(old.get("units", {}))
            units.update(row["units"])
            data[module][arch] = dict(row, units=units)
    return data


def shipped(arch, row):
    """The product face this row stands for: x86_64 runs the Rust the ARM64EC face ships, unless the row is a
    test build (cargo features the shipped set does not have, e.g. bcrypt's serve-x86)."""
    if not row.get("shipped", True):
        return "no"
    if row.get("features"):
        return f"test build ({row['features']})"
    return "as ARM64EC" if arch == "x86_64" else "yes"


def export_calls(row, top=12):
    """The face mode's calls per export over the row's units, busiest first: "name rust/fwd, ..." (top N)."""
    per = {}
    for u in row["units"].values():
        for name, (r, f) in u["face"].get("exports", {}).items():
            e = per.setdefault(name, [0, 0])
            e[0] += r
            e[1] += f
    ranked = sorted(per.items(), key=lambda kv: (-(kv[1][0] + kv[1][1]), kv[0]))
    s = ", ".join(f"{n} {r}/{f}" for n, (r, f) in ranked[:top])
    return s + (f" (+{len(ranked) - top} more)" if len(ranked) > top else "")


def cell(r):
    return f"{r['status']} {r['failures']}/{r['executed']}" + (f" s{r['skipped']}" if r["skipped"] else "")


def render(data, wine):
    out = ["# Face parity: Wine's conformance tests against vmmate's Rust faces (Linux Wine)", "",
           "Generated by `scripts/face-wine-tests.py --write` from `face-parity.json`; do not edit by hand.",
           f"Wine {wine} (scripts/wine-linux-build.sh), x86_64 and i386 (new WoW64). Each unit of Wine's",
           "`<module>_test.exe` runs with Wine's builtin (`<module>=b`) and with the face set installed",
           "(`<module>=n,b`, a separate prefix). Cells: status failures/checks executed (sN: N skipped).",
           "rust / fwd: the calls the face served in Rust and forwarded to Wine's copy (VMMATE_MODSTATS; a",
           "face run that writes none is `not-loaded`). Verdicts: same, shared (Wine's builtin fails the",
           "same sites), face-better, face-only (open unless listed with a reason in the script's FAMILIES).",
           "Extra modes (e.g. wic2) are reported; those a family lists as gating (usp10's text-cache arms) are",
           "verdicts like the face mode. A test program may run against another module's face (usp10 -> gdi32).",
           "This is upstream Wine on Linux x86, not the engine: the Mac confirms with scripts/winetest.py on the",
           "reference engine.", "",
           "## Summary", "",
           "| module | crate (switch) | arch | ships | units | same | shared | face-better | face-only (open) "
           "| checks builtin / face | rust / fwd calls |", "|---|---|---|---|---|---|---|---|---|---|---|"]
    for module in sorted(data):
        known = FAMILIES.get(module, {}).get("known", {})
        for arch in sorted(data[module]):
            row = data[module][arch]
            us = list(row["units"].values())
            gating = FAMILIES.get(module, {}).get("gating", ())

            def only_sites(u):
                """The unit's face-only (site, mode result) pairs in the face mode and every gating extra mode."""
                return [(s, u["face"]) for s in u["face_only"]] + [
                    (s, u.get(m, {})) for m in gating if u.get(f"{m}_verdict") == "face-only" for s in u[f"{m}_only"]]
            verdict = {n: ("face-only" if only_sites(u) else u["verdict"]) for n, u in row["units"].items()}
            cnt = {v: sum(1 for x in verdict.values() if x == v) for v in ("same", "shared", "face-better", "face-only")}
            exact = FAMILIES.get(module, {}).get("exact", ())
            opn = sum(1 for n, u in row["units"].items()
                      if any(not known_reason(known, n, s, r) for s, r in only_sites(u))
                      or any(u.get(f"{m}_verdict") == "face-only" for m in exact))
            face = row.get("face", module)
            out.append(f"| {module}" + (f" -> {face}" if face != module else "") + f" | {row['crate']} ({row['switch']}) | {arch} | "
                       f"{shipped(arch, row)} | {len(us)} | {cnt['same']} | "
                       f"{cnt['shared']} | {cnt['face-better']} | {cnt['face-only']} ({opn}) | "
                       f"{sum(u['builtin']['executed'] for u in us)} / {sum(u['face']['executed'] for u in us)} | "
                       f"{sum(u['face']['rust_calls'] for u in us)} / {sum(u['face']['fallback_calls'] for u in us)} |")
    for module in sorted(data):
        known = FAMILIES.get(module, {}).get("known", {})
        out += ["", f"## {module}"]
        for arch in sorted(data[module]):
            row = data[module][arch]
            extras = sorted({k[:-8] for u in row["units"].values() for k in u if k.endswith("_verdict")})
            out += ["", f"### {arch}" + ("" if row.get("shipped", True) else " (face not shipped on this arch)"), "",
                    (f"Test build with features: {row['features']}. " if row.get("features") else "")
                    + (f"{row['note']} " if row.get("note") else "")
                    + f"Rust serves {len(row['served_exports'])} exports "
                    f"({', '.join(row['served_exports'])}); {row['forwarded_exports']} forwarded to Wine's copy.", "",
                    "Calls per export (rust/fwd, face mode, all units): " + (export_calls(row) or "none recorded") + ".",
                    "",
                    "| unit | verdict | builtin | face | rust / fwd | face-only | shared sites |"
                    + "".join(f" {m} |" for m in extras),
                    "|---|---|---|---|---|---|---|" + "---|" * len(extras)]
            for unit in sorted(row["units"]):
                u = row["units"][unit]
                f = u["face"]
                only = "; ".join(s + (f" (known: {r})" if (r := known_reason(known, unit, s, f)) else "")
                                 for s in u["face_only"])
                if u.get("todo_fixed"):
                    only += ("; " if only else "") + "todo fixed: " + ", ".join(u["todo_fixed"])
                sh = ", ".join(u["shared"][:6]) + (f" (+{len(u['shared']) - 6})" if len(u["shared"]) > 6 else "")
                ex = "".join(f" {u[m + '_verdict']} {cell(u[m])} {', '.join(u[m + '_only'])} |"
                             if m in u else " |" for m in extras)
                out.append(f"| {unit} | {u['verdict']} | {cell(u['builtin'])} | {cell(f)} | {f['rust_calls']} / "
                           f"{f['fallback_calls']} | {only} | {sh} |{ex}")
    return "\n".join(out) + "\n"


def selftest():
    text = ("0024:info: some line\r\n"
            "converter.c:123: Test failed: got 0x1\r\n"
            "converter.c:123: Test failed: got 0x2\r\n"
            "0024:converter.c:200:5: Test succeeded inside todo block: x\r\n"
            "0024:converter: 1000 tests executed (12 marked as todo, 0 as flaky, 3 failures), 4 skipped.\r\n"
            "0030:converter: 10 tests executed (0 marked as todo, 1 failure), 0 skipped.\n")
    p = parse_output(text, "converter")
    assert p == {"executed": 1010, "todo": 12, "failures": 4, "skipped": 4, "summary": True,
                 "sites": ["converter.c:123", "converter.c:200"], "todo_only": {"converter.c:200": 1},
                 "msgs": {"converter.c:123": ["got 0x1", "got 0x2"]}}, p
    # only a child's summary: the unit's own process died
    child = parse_output("0030:child: 10 tests executed (0 marked as todo, 0 failures), 0 skipped.\n", "converter")
    assert status(child) == "crash", child
    ok = parse_output("x: 5 tests executed (0 marked as todo, 0 failures), 0 skipped.")
    assert status(ok) == "ok" and status(parse_output("crashed")) == "crash"
    to = dict(parse_output(""), timeout=True)
    assert status(to) == "timeout"
    assert status(dict(ok, loaded=False)) == "not-loaded" and status(dict(ok, loaded=True)) == "ok"
    assert compare(ok, ok) == ("same", [], [])
    assert compare(p, p) == ("shared", [], ["converter.c:123", "converter.c:200"])
    # converter.c:200 only passed a todo_wine check (todo fixed); converter.c:123 failed
    assert compare(ok, p) == ("face-only", ["converter.c:123"], []), compare(ok, p)
    assert todo_fixed(ok, p) == ["converter.c:200"]
    fixed = parse_output("u.c:7: Test succeeded inside todo block: x\nu.c:7: Test succeeded inside todo block: y\n"
                         "u: 9 tests executed (1 marked as todo, 2 failures), 0 skipped.\n", "u")
    base = parse_output("u: 9 tests executed (3 marked as todo, 0 failures), 0 skipped.\n", "u")
    assert fixed["todo_only"] == {"u.c:7": 2} and todo_fixed(base, fixed) == ["u.c:7"]
    assert compare(base, fixed) == ("face-better", [], []), compare(base, fixed)
    # the same site failing a plain check too is not todo-only
    mixed = parse_output("u.c:7: Test succeeded inside todo block: x\nu.c:7: Test failed: y\n"
                         "u: 9 tests executed (1 marked as todo, 2 failures), 0 skipped.\n", "u")
    assert mixed["todo_only"] == {} and compare(base, mixed) == ("face-only", ["u.c:7"], [])
    # a todo pass the builtin shares stays shared
    assert compare(fixed, fixed) == ("shared", [], ["u.c:7"])
    # the face running checks the reference skipped (Samba's server side without winbindd) is not face-only
    more = parse_output("u: 20 tests executed (0 marked as todo, 0 failures), 0 skipped.\n", "u")
    skipped = parse_output("u: 9 tests executed (0 marked as todo, 0 failures), 2 skipped.\n", "u")
    assert compare(skipped, more) == ("same", [], [])
    trace = ('0024:trace:loaddll:build_module Loaded L"C:\\\\windows\\\\system32\\\\uianimation.dll" at '
             '00006FFFFB000000: native\n0024:trace:loaddll:build_module Loaded L"C:\\\\windows\\\\system32\\\\'
             'uianimation_wine.dll" at 00006FFFFA000000: builtin\n0030:trace:loaddll:x Loaded '
             'L"C:\\\\windows\\\\syswow64\\\\uianimation.dll" at 10000000: native\n')
    assert native_loads(trace, "uianimation") == 1, trace
    kn = {"u u.c:7": ("refs", ("ref 4",)), "u u.c:8": "plain"}
    face = {"msgs": {"u.c:7": ["got Release ref 4."]}}
    assert known_reason(kn, "u", "u.c:7", face) == "refs" and known_reason(kn, "u", "u.c:8", face) == "plain"
    assert known_reason(kn, "u", "u.c:7", {"msgs": {"u.c:7": ["got Release ref 4.", "got status 0."]}}) is None
    assert known_reason(kn, "u", "u.c:9", face) is None
    assert known_reason(kn, "u", "u.c:7", {"msgs": {"u.c:7": ["got Release ref 40."]}}) is None
    assert known_reason(kn, "u", "u.c:7", {"msgs": {"u.c:7": ["got Release ref 4"]}}) == "refs"
    assert native_loads(trace.replace(": native", ": builtin"), "uianimation") == 0
    assert compare(p, dict(p, failures=0, sites=[])) == ("face-better", [], [])
    assert compare(ok, parse_output("crashed")) == ("face-only", ["crash"], [])
    assert compare(ok, to) == ("face-only", ["timeout"], [])
    assert compare(ok, dict(ok, loaded=False)) == ("face-only", ["not-loaded"], [])
    assert compare(parse_output("crashed"), ok) == ("face-better", [], [])
    assert compare(parse_output("crashed"), to) == ("shared", [], [])
    # both died, the face earlier: the checks it never reached count
    two = parse_output("x: 2 tests executed (0 marked as todo, 0 failures), 0 skipped.")
    assert compare(dict(two, summary=False), dict(parse_output(""), timeout=True)) == \
        ("face-only", ["2 fewer executed (timeout)"], [])
    assert compare(dict(ok, summary=False), dict(ok, summary=False)) == ("shared", [], [])
    assert compare(ok, dict(ok, flagged=2)) == ("face-only", ["2 flagged lines"], [])
    blind = parse_output("x: 5 tests executed (0 marked as todo, 2 failures), 0 skipped.")
    assert compare(ok, blind) == ("face-only", ["2 unattributed failures"], [])
    skips = parse_output("x: 5 tests executed (0 marked as todo, 0 failures), 3 skipped.")
    assert compare(ok, skips) == ("face-only", ["3 more skipped"], [])
    fewer = parse_output("x: 2 tests executed (0 marked as todo, 0 failures), 0 skipped.")
    assert compare(ok, fewer) == ("face-only", ["3 fewer executed"], [])
    assert compare(fewer, ok) == ("same", [], [])
    assert parse_list("Valid test names:\n    bitmap\n    bmpformat\r\nfixme:x\n") == ["bitmap", "bmpformat"]
    t = tempfile.mkdtemp(prefix="face-wine-tests-selftest-")
    try:
        assert modstats(os.path.join(t, "missing")) == (0, 0, 0, {})
        with open(os.path.join(t, "bcrypt-x64-32.modstats"), "w") as f:
            f.write("# export rust fallback vdiff\nBCryptHash 5 1 0\nBCryptOpenAlgorithmProvider 2 3 0\n")
        with open(os.path.join(t, "bcrypt-x64-40.modstats"), "w") as f:
            f.write("BCryptHash 1 0 0\n")
        open(os.path.join(t, "other.txt"), "w").close()
        assert modstats(t) == (2, 8, 4, {"BCryptHash": [6, 1], "BCryptOpenAlgorithmProvider": [2, 3]}), modstats(t)
        hl = os.path.join(t, "helper.log")
        assert helper_log(hl) == (0, [])
        with open(hl, "w") as f:
            f.write("start 10 --helper-protocol=ntlmssp-client-1 --use-cached-creds\nstart 11 --version\n"
                    "start 12 --helper-protocol=squid-2.5-ntlmssp\nexit 10 0\nexit 12 1\nexit 11 0\n"
                    "start 13 --bogus\nexit 13 0\nstart 14 --helper-protocol=ntlmssp-client-1\n")
        assert helper_log(hl) == (3, ["helper exit 1 (squid-2.5-ntlmssp)", "helper argv --bogus",
                                      "helper never exited (ntlmssp-client-1)"]), helper_log(hl)
        real = os.path.join(t, "real")
        with open(real, "w") as f:
            f.write("#!/bin/sh\nread l\necho \"got $l $*\"\nexit 3\n")
        os.chmod(real, 0o755)
        w = helper_wrapper(os.path.join(t, "bin"), real, os.path.join(t, "w.log"))
        r = subprocess.run([os.path.join(w, "ntlm_auth"), "--helper-protocol=x y"], input="YR\n",
                           capture_output=True, text=True)
        assert r.returncode == 3 and r.stdout == "got YR --helper-protocol=x y\n", r
        assert helper_log(os.path.join(t, "w.log")) == (1, ["helper exit 3 (x)"])
        odd = os.path.join(t, "it's")
        os.makedirs(odd)
        shutil.copy(real, odd)
        w = helper_wrapper(os.path.join(odd, "bin"), os.path.join(odd, "real"), os.path.join(odd, "w.log"))
        r = subprocess.run([os.path.join(w, "ntlm_auth"), "--helper-protocol=q"], input="KK\n",
                           capture_output=True, text=True)
        assert r.returncode == 3 and helper_log(os.path.join(odd, "w.log")) == (1, ["helper exit 3 (q)"]), r
    finally:
        shutil.rmtree(t, ignore_errors=True)
    row = {"crate": "vmmate-bcrypt", "switch": "VMMATE_CRYPTO", "shipped": True, "served_exports": ["A"],
           "forwarded_exports": 3, "units": {
               "bcrypt": {"verdict": "face-only", "face_only": ["bcrypt.c:9"], "shared": [],
                          "builtin": dict(ok, status="ok"),
                          "face": dict(p, status="failures", rust_calls=7, fallback_calls=2)}}}
    data = {"bcrypt": {"x86_64": row}}
    assert open_failures(data) == ["bcrypt x86_64 bcrypt bcrypt.c:9"]
    idle = {"bcrypt": {"x86_64": dict(row, units={"bcrypt": dict(row["units"]["bcrypt"], verdict="same", face_only=[],
                                                                 face=dict(ok, status="ok", rust_calls=0, fallback_calls=9))})}}
    assert open_failures(idle) == ["bcrypt x86_64: no call served in Rust (every call forwarded to Wine's copy)"]
    assert open_failures({"gdi32": idle["bcrypt"]}) == [], "rust_optional: a forwarding check"
    gate = {"usp10": {"x86_64": dict(row, units={"usp10": dict(row["units"]["bcrypt"], verdict="same", face_only=[],
                                                             verify_verdict="face-only", verify_only=["3 flagged lines"],
                                                             cache0_verdict="face-only", cache0_only=["usp10.c:5"])})}}
    assert open_failures(gate) == ["usp10 x86_64 usp10 cache0: usp10.c:5", "usp10 x86_64 usp10 verify: 3 flagged lines"], \
        open_failures(gate)
    assert open_failures({"windowscodecs": {"x86_64": dict(gate["usp10"]["x86_64"], units={"u": dict(
        gate["usp10"]["x86_64"]["units"]["usp10"], wic2_verdict="face-only", wic2_only=["x.c:1"])})}}) == [], \
        "a non-gating extra mode never fails the run"
    # dsound's fx arm is exact: the known map (the mixed-stream effects' sites) covers the face mode only
    fx = {"dsound": {"x86_64": dict(row, units={"dsound8": dict(row["units"]["bcrypt"], verdict="face-only",
                                                               face_only=["dsound8.c:1305"], fx_verdict="face-only",
                                                               fx_only=["dsound8.c:1305"])})}}
    assert open_failures(fx) == ["dsound x86_64 dsound8 fx: dsound8.c:1305"], open_failures(fx)
    fx["dsound"]["x86_64"]["units"]["dsound8"].update(fx_verdict="same", fx_only=[])
    assert open_failures(fx) == [], open_failures(fx)
    crates = crate_dirs([{"name": "vmmate-gdi32", "manifest_path": os.path.join(ROOT, "crates/vmmate-gdi32/Cargo.toml"),
                          "dependencies": [{"name": "vmmate-text", "path": "x", "kind": None},
                                           {"name": "serde", "kind": None}]},
                         {"name": "vmmate-text", "manifest_path": os.path.join(ROOT, "crates/vmmate-text/Cargo.toml"),
                          "dependencies": [{"name": "vmmate-dev", "path": "y", "kind": "dev"}]},
                         {"name": "vmmate-dev", "manifest_path": os.path.join(ROOT, "crates/vmmate-dev/Cargo.toml")}])
    assert crates["vmmate-gdi32"] == ("crates/vmmate-gdi32", ["vmmate-text"]), crates
    assert touched(["crates/vmmate-text/src/usp.rs"], crates, ["usp10", "gdi32", "msvcrt"]) == ["usp10", "gdi32"]
    assert touched(["crates/vmmate-dev/src/lib.rs", "docs/x.md"], crates, ["usp10"]) == [], "dev-dependency only"
    assert touched(["scripts/build-module.py"], crates, ["msvcrt", "usp10"]) == ["msvcrt", "usp10"]
    merged = merge({"bcrypt": {"x86_64": dict(row, units={"old": row["units"]["bcrypt"]})}}, data)
    assert sorted(merged["bcrypt"]["x86_64"]["units"]) == ["bcrypt", "old"], merged
    saved = FAMILIES["bcrypt"]["known"]
    FAMILIES["bcrypt"]["known"] = {"bcrypt bcrypt.c:9": "Windows agrees with the face"}
    try:
        assert open_failures(data) == []
        md = render(data, "11.18")
        assert "| bcrypt | vmmate-bcrypt (VMMATE_CRYPTO) | x86_64 | as ARM64EC | 1 | 0 | 0 | 0 | 1 (0) | 5 / 1010 | 7 / 2 |" in md, md
        assert "bcrypt.c:9 (known: Windows agrees with the face)" in md, md
        feat = render({"bcrypt": {"x86_64": dict(row, features="serve-x86", units={"bcrypt": dict(
            row["units"]["bcrypt"], face=dict(row["units"]["bcrypt"]["face"], exports={"BCryptHash": [5, 1]}))})}},
            "11.18")
        assert "| x86_64 | test build (serve-x86) |" in feat, feat
        g = render(gate, "11.18")
        assert "| usp10 | vmmate-bcrypt (VMMATE_CRYPTO) | x86_64 | as ARM64EC | 1 | 0 | 0 | 0 | 1 (1) |" in g, g
        assert "Calls per export (rust/fwd, face mode, all units): BCryptHash 5/1." in feat, feat
    finally:
        FAMILIES["bcrypt"]["known"] = saved
    print("face-wine-tests selftest: ok")


def main():
    a = sys.argv[1:]
    if a == ["--selftest"]:
        return selftest()

    def opt(name, default=None):
        return a[a.index(name) + 1] if name in a else default

    if not sys.platform.startswith("linux"):
        die("Linux only (the Mac runs scripts/winetest.py against an engine)")
    build = opt("--wine-build") or subprocess.run([os.path.join(ROOT, "scripts", "wine-linux-build.sh"), "--print-dir"],
                                                   capture_output=True, text=True).stdout.strip()
    if not os.path.isfile(os.path.join(build, "wine")):
        die(f"no Wine build at {build} (run scripts/wine-linux-build.sh)")
    build = os.path.abspath(build)
    modules = opt("--modules", ",".join(FAMILIES)).split(",")
    if opt("--changed-since"):
        meta = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"], cwd=ROOT,
                              capture_output=True, text=True)
        if meta.returncode:
            die(f"cargo metadata failed: {meta.stderr[-500:]}")
        modules = touched(changed_since(opt("--changed-since")), crate_dirs(json.loads(meta.stdout)["packages"]),
                          [m for m in modules if m in FAMILIES])
        if not modules:
            print(f"face-wine-tests: PASS (no face crate or harness script changed since {opt('--changed-since')}; "
                  "selftests only)")
            sys.exit(0)
        print(f"face-wine-tests: changed since {opt('--changed-since')}: {','.join(modules)}", flush=True)
    arches = opt("--arch", ",".join(ARCHES)).split(",")
    for m in modules:
        if m not in FAMILIES:
            die(f"unknown module {m} ({', '.join(FAMILIES)})")
    for x in arches:
        if x not in ARCHES:
            die(f"unknown arch {x} ({', '.join(ARCHES)})")
    if any(FAMILIES[m].get("needs_audio") for m in modules) and not audio_device():
        skipped = [m for m in modules if FAMILIES[m].get("needs_audio")]
        print(f"face-wine-tests: SKIP {','.join(skipped)}: not run, no audio device (no PulseAudio server: "
              "pulseaudio --start --exit-idle-time=-1 gives a null sink)")
        modules = [m for m in modules if m not in skipped]
        if not modules:
            print("face-wine-tests: SKIP (nothing ran)")
            sys.exit(0)
    units = set(opt("--units").split(",")) if opt("--units") else None
    _cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    out = os.path.abspath(opt("--out", os.path.join(_cache, "flip-parity/face-tests")))
    os.makedirs(out, exist_ok=True)
    built = {}
    results = {}
    for m in modules:
        results[m] = run_module(build, m, arches, units, int(opt("--timeout", "300")), out, built)
        # a prefix is about 1.6 GB and every run rebuilds it: seven families' pairs filled a 65 GB disk
        for side in ("builtin", "face"):
            shutil.rmtree(os.path.join(out, "pfx", f"{m}-{side}"), ignore_errors=True)
    with open(os.path.join(out, "results.json"), "w") as f:
        json.dump(results, f, indent=1, sort_keys=True)
    if "--write" in a:
        mk = os.path.join(build, "Makefile")
        m = re.search(r"^PACKAGE_VERSION = (\S+)", open(mk).read(), re.M) if os.path.isfile(mk) else None
        data = merge(json.load(open(DATA)) if os.path.isfile(DATA) else {}, results)
        with open(DATA, "w") as f:
            json.dump(data, f, indent=1, sort_keys=True)
            f.write("\n")
        with open(TABLE, "w") as f:
            f.write(render(data, m.group(1) if m else "(unknown version)"))
        print(f"wrote {os.path.relpath(DATA, ROOT)} and {os.path.relpath(TABLE, ROOT)}")
    bad = open_failures(results)
    print(f"face-wine-tests: {'FAIL' if bad else 'PASS'} ({len(bad)} open face-only failures)")
    for b in bad:
        print(f"  OPEN {b}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
