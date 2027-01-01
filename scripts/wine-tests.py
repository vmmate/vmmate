#!/usr/bin/env python3 -I
"""Run the guest crates' own tests on their Windows targets under this machine's Wine (WT1).

linux-pregate.sh runs it in its win stream. For each target it builds every listed crate's test
executables ('cargo test --no-run --target <t>'), runs each one under wine in a throwaway prefix
(cwd: the crate's directory, as cargo test does) and reads its result from libtest's own summary:
the counts from 'test result:' and the failed names from the final 'failures:' block (a test's
output can share a line with the '... FAILED' lines). A crate fails on any failed test, on
an executable that ended without its summary (crash, hang), or on fewer passed tests than its
minimum (a test that stopped running counts as a regression). Without a 32-bit Wine side the i686
target is only built and prints a named SKIP; without wine both targets are only built. The run
still passes then, and its last line (RESULT ...) and --plan name what was skipped. A crate in MODULES gets
its DLL built per target (build-module.py's face build, e.g. vmmate_msiref_x86.dll for i686) and the target's
run environment names it by an absolute Z: path (each target's environment is its own). --max-wall caps the
runs of the whole invocation (builds excluded); an executable it cuts short or never starts fails.

Usage: python3 -I scripts/wine-tests.py [--target T ...] [--crate C ...] [--wine W] [--wine32 auto|yes|no]
                                        [--timeout S] [--jobs N] [--max-wall S] [--plan]
       python3 -I scripts/wine-tests.py --selftest     (the parser and verdicts on recorded outputs)
Exit: 0 every crate passed (SKIPs allowed), 1 a crate failed, 2 a build failed or usage.
CARGO_TARGET_DIR is honoured (linux-pregate.sh passes its win stream's); logs go to
$CARGO_TARGET_DIR/wine-tests/<arch>/.
"""
import argparse
import concurrent.futures
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
X64, X86 = "x86_64-pc-windows-gnu", "i686-pc-windows-gnu"

# (crate, {target: minimum passed tests}). The minimums are the counts measured under Wine 9.0
# (Ubuntu 24.04, 6 Nov 2026, WT1); a crate that gains tests raises its own line.
TABLE = [
    ("vmmate-helper", {X64: 25, X86: 25}),
    ("vmmate-capture", {X64: 3, X86: 3}),
    ("vmmate-fixture", {X64: 7, X86: 7}),
    ("vmmate-media", {X64: 150, X86: 150}),
    ("vmmate-wic", {X64: 34, X86: 34}),
    ("vmmate-modrt", {X64: 9, X86: 9}),
    ("vmmate-dsmix", {X64: 12, X86: 12}),
    ("vmmate-xinput", {X64: 11, X86: 11}),
    ("vmmate-padtable", {X64: 9, X86: 9}),
    ("vmmate-comdlg32", {X64: 23, X86: 23}),
    ("vmmate-gpucmd", {X64: 51, X86: 51}),
    ("vmmate-crt", {X64: 21, X86: 21}),
    ("vmmate-bcrypt", {X64: 8, X86: 8}),
    ("vmmate-version", {X64: 4, X86: 4}),
    ("vmmate-playinput", {X64: 10, X86: 10}),
    ("vmmate-offreg", {X64: 13, X86: 13}),
    ("vmmate-sppc", {X64: 19, X86: 19}),
    ("vmmate-appx", {X64: 5, X86: 5}),
    ("vmmate-svchost", {X64: 95, X86: 95}),
    ("vmmate-uianimation", {X64: 25, X86: 25}),
    ("vmmate-gdi32", {X64: 22, X86: 23}),
    ("vmmate-text", {X64: 86, X86: 86}),
    ("vmmate-mci", {X64: 38, X86: 38}),
    ("vmmate-dsound", {X64: 14, X86: 14}),
    ("vmmate-ndrtl", {X64: 7, X86: 7}),
    ("vmmate-marta", {X64: 8, X86: 8}),
    ("vmmate-msiref", {X64: 31, X86: 31}),
    ("vmmate-cosec", {X64: 11, X86: 11}),
    ("vmmate-inputpane", {X64: 9, X86: 9}),
    ("vmmate-speech", {X64: 14, X86: 14}),
    ("vmmate-kbdus", {X64: 5, X86: 5}),
    # face.rs's cfg(all(test, windows)) loader-lock test runs only here (13 Nov 2026, FLK2 coverage audit)
    ("vmmate-cabinet", {X64: 23, X86: 23}),
    # x86_64 only: not shipped i386 (package.sh WIN_X86 and RUST_MODULES), and their i686 builds do
    # not link or compile (coremsg: SetWindowLongPtrW@12; dcomp: a vtable size assert; desktop: a
    # type mismatch)
    ("vmmate-coremsg", {X64: 8}),
    ("vmmate-dcomp", {X64: 8}),
    ("vmmate-desktop", {X64: 16}),
]
# vmmate-gdi32, vmmate-text, vmmate-mci and vmmate-dsound: counts measured 6 Nov 2026 (GT1, with FZ2's
# 9153cbaa). Not listed: vmmate-d3d (its own gate, D3W); the c2rust crates lz32, iccvid and snmpapi
# (not shipped, and their x86_64 test builds fail: unresolved import c2r).

# Modules a crate's tests load by path, built per target: (crate, env var, build-module.py module, {target: face}).
# The variable names the built DLL as an absolute Z: path, so the test's cwd (the crate dir) and Wine's DLL search
# order never decide which file loads; vmmate-msiref's the_glue_signature_and_export_names (MSI1 L5) skips its
# GetProcAddress-by-name half without it. The DLL is build-module.py's implementation of that face
# (vmmate_msiref_x86.dll for i686, the file the i386 msi glue loads by name).
MODULES = [("vmmate-msiref", "VMMATE_MSIREF_TEST_DLL", "vmmate_msiref", {X64: "x86_64", X86: "i386"})]

SUMMARY = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAIL_NAME = re.compile(r"^    (\S+)$")
# A full disk under Wine: Windows' ERROR_DISK_FULL, os error 112 (or the host's ENOSPC, os error 28). A crate whose failures
# say so gets the line in its FAIL line, so linux-pregate.sh can end the run as the machine's failure (FLK2); a test that
# only mentions the StorageFull kind (vmmate-fscopy asserts it) does not.
NOSPACE = re.compile(r".*(No space left on device|os error 28|os error 112|code: 112,).*")


STARTED = re.compile(r"^test (\S+) (\.\.\. |has been running for over)")
RESULT = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)")


def last_started(out):
    """The last test a killed executable's output shows started and never finished: libtest prints 'test x ... ' at the
    start when one thread runs, and 'test x has been running for over 60 seconds' when several do. None if no line says."""
    done = {m.group(1) for m in map(RESULT.match, out.splitlines()) if m}
    names = [m.group(1) for m in map(STARTED.match, out.splitlines()) if m and m.group(1) not in done]
    return names[-1] if names else None


def disk_full(outs):
    """The first line of these outputs that says the disk was full, or None."""
    for out in outs:
        m = NOSPACE.search(out)
        if m:
            return m.group(0).strip()
    return None


def parse(text):
    """One test executable's output -> (passed, failed, ignored, failed names), or None when it never
    printed its summary. The names come from the 'failures:' block right before the summary."""
    lines = text.splitlines()
    end = m = None
    for i in range(len(lines) - 1, -1, -1):
        m = SUMMARY.search(lines[i])
        if m:
            end = i
            break
    if end is None:
        return None
    passed, failed, ignored = int(m.group(2)), int(m.group(3)), int(m.group(4))
    names = []
    for i in range(end - 1, -1, -1):
        if lines[i] == "failures:":
            names = [n.group(1) for n in map(FAIL_NAME.match, lines[i + 1:end]) if n]
            break
        if lines[i] and not FAIL_NAME.match(lines[i]):
            break
    return passed, failed, ignored, names


def verdict(minimum, results):
    """A crate's results ([(exe, parse() or None, exit status)], one per executable; the status is the
    exit code, "timeout" or "capped") -> list of problems."""
    problems, passed = [], 0
    for exe, r, status in results:
        name = os.path.basename(exe)
        if status == "timeout":
            problems.append(f"{name} hung (killed at its timeout)")
            continue
        if status == "capped":
            problems.append(f"{name} not run or cut short: the whole run reached --max-wall")
            continue
        if r is None:
            problems.append(f"{name} ended without its test summary (exit {status}: crash or hang)")
            continue
        passed += r[0]
        if r[1]:
            problems.append(f"{r[1]} failed: " + (", ".join(r[3]) or "(names not printed)"))
        elif status != 0:
            # a crash in teardown (heap corruption, a fault in a destructor) comes after the summary
            problems.append(f"{name} exited {status} after an ok summary (crash after the tests?)")
    if not results:
        problems.append("no test executable built")
    elif not problems and passed < minimum:
        problems.append(f"{passed} passed, below its minimum {minimum} (tests stopped running?)")
    return problems


def build(target, crates):
    """({crate: [(test executable, crate dir)]}, None), or (None, log tail) when the build fails."""
    cmd = ["cargo", "test", "--no-run", "--target", target, "--message-format=json-render-diagnostics"]
    for c in crates:
        cmd += ["-p", c]
    p = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        return None, "\n".join(p.stderr.splitlines()[-30:])
    dirs = {os.path.join(ROOT, "crates", c): c for c in crates}
    exes = {c: [] for c in crates}
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") != "compiler-artifact" or not m.get("profile", {}).get("test"):
            continue
        d = os.path.dirname(m.get("manifest_path", ""))
        if m.get("executable") and d in dirs:
            exes[dirs[d]].append((m["executable"], d))
    return exes, None


def zpath(p):
    """An absolute host path as Wine's Z: drive spells it (make_prefix maps Z: to /)."""
    return "Z:" + os.path.abspath(p).replace("/", "\\")


def build_module_tool():
    """scripts/build-module.py as a module: build_impl links a crate per face the way check.sh ships it (on a Linux
    host the i686 link keeps the crate's _Unwind_Resume stub)."""
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(ROOT, "scripts", "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def build_modules(target, crates, outdir):
    """({env var: absolute Z: path of the built DLL}, None) for the MODULES of these crates on this target, or
    (None, why) when one does not link."""
    env = {}
    for crate, var, module, faces in MODULES:
        if crate not in crates or target not in faces:
            continue
        bm = build_module_tool()
        face = faces[target]
        try:
            built = bm.build_impl(None, crate, face, module)
        except SystemExit as e:
            return None, f"{module} {face}: {e}"
        os.makedirs(outdir, exist_ok=True)
        dll = os.path.join(outdir, bm.impl_name(module, bm.FACES[face][1]) + ".dll")
        shutil.copyfile(built, dll)
        env[var] = zpath(dll)
    return env, None


def wine32_present(wine):
    """Whether this Wine has its 32-bit side: i386 PE DLLs beside it (a WoW64 engine, an upstream
    install) or Debian's wine32 package."""
    top = os.path.dirname(os.path.dirname(os.path.realpath(shutil.which(wine) or wine)))
    roots = [os.path.join(top, "lib", "wine"), os.path.join(top, "lib64", "wine"), "/usr/lib/i386-linux-gnu/wine"]
    return any(os.path.exists(os.path.join(r, "i386-windows", "kernel32.dll")) for r in roots)


def wineserver(wine):
    d = os.path.dirname(shutil.which(wine) or wine)
    s = os.path.join(d, "wineserver")
    return s if os.path.exists(s) else "wineserver"


def make_prefix(wine, env):
    pfx = tempfile.mkdtemp(prefix="wine-tests.")
    env = dict(env, WINEPREFIX=pfx)
    q = {"env": env, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    subprocess.run([wine, "wineboot", "-i"], timeout=300, **q)
    # Z: is the host root (MODULES' paths are Z: paths), whatever wineboot made of dosdevices
    z = os.path.join(pfx, "dosdevices", "z:")
    if os.path.realpath(z) != "/":
        if os.path.lexists(z):
            os.remove(z)
        os.makedirs(os.path.dirname(z), exist_ok=True)
        os.symlink("/", z)
    # no crash dialog, ever (CLAUDE.md): a crashing test leaves its backtrace in its log
    subprocess.run([wine, "reg", "add", r"HKCU\Software\Wine\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                    "/d", "0", "/f"], timeout=120, **q)
    return pfx, env


def run_exe(wine, env, exe, cwd, timeout, deadline):
    """(output, status) of one test executable under Wine: status is its exit code, "timeout" (its own
    limit) or "capped" (the whole run's deadline came first)."""
    left = deadline - time.monotonic()
    if left <= 0:
        return "", "capped"
    capped = left < timeout
    try:
        p = subprocess.run([wine, exe], env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, timeout=min(timeout, left))
        return p.stdout.decode("utf-8", "replace"), p.returncode
    except subprocess.TimeoutExpired as e:
        return (e.stdout or b"").decode("utf-8", "replace"), "capped" if capped else "timeout"


def runs(a):
    """{target: why its runs are skipped (None: they run)} for this machine."""
    if not shutil.which(a.wine):
        return {X64: f"no {a.wine} on PATH", X86: f"no {a.wine} on PATH"}
    no32 = a.wine32 == "no" or (a.wine32 == "auto" and not wine32_present(a.wine))
    return {X64: None, X86: "no wine32" if no32 else None}


def plan(a):
    """One line naming what runs, for the gate's own name: 'x86_64, i686' or e.g. 'x86_64; i686 SKIP: no wine32'."""
    skip = runs(a)
    targets = a.target or [X64, X86]
    ran = [t.split("-")[0] for t in targets if not skip[t]]
    skipped = [f"{t.split('-')[0]} SKIP: {skip[t]}" for t in targets if skip[t]]
    return "; ".join(filter(None, [", ".join(ran)] + skipped))


def target_env(base_env, target, modules):
    """One target's run environment: the shared base plus that target's MODULES paths (an x86_64 DLL never reaches
    an i686 run, nor the other way round)."""
    env = dict(base_env)
    for var in {v for _, v, _, _ in MODULES}:
        env.pop(var, None)
    env.update(modules)
    return env


def run_target(a, target, table, base_env, budget):
    """Builds and runs one target's crates; prints a line per crate. budget[0]: the seconds of run time
    left for the whole invocation (builds do not count: a cold build is not a hang). -> exit status."""
    arch = target.split("-")[0]
    crates = [c for c, m in table if target in m]
    if not crates:
        return 0
    t0 = time.monotonic()
    exes, err = build(target, crates)
    if exes is None:
        print(f"FAIL  wine-tests {arch}: the test build failed\n{err}")
        return 2
    logdir = os.path.join(os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target"), "wine-tests", arch)
    modules, err = build_modules(target, crates, os.path.join(logdir, "modules"))
    if modules is None:
        print(f"FAIL  wine-tests {arch}: a module the tests load did not build: {err}")
        return 2
    tb = time.monotonic() - t0
    why = runs(a)[target]
    if why:
        print(f"SKIP  wine-tests {arch}: {why}; {len(crates)} crates' tests built, not run")
        return 0
    jobs = [(c, exe, d) for c in crates for exe, d in exes[c]]
    deadline = time.monotonic() + budget[0]
    for var, path in sorted(modules.items()):
        print(f"INFO  wine-tests {arch}: {var}={path}")
    pfx, env = make_prefix(a.wine, target_env(base_env, target, modules))
    try:
        with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
            outs = list(pool.map(lambda j: run_exe(a.wine, env, j[1], j[2], a.timeout, deadline), jobs))
        # a prefix that filled its disk (its wineboot, or the tests) leaves crashes that print no Disk full line
        free = shutil.disk_usage(pfx).free
    finally:
        subprocess.run([wineserver(a.wine), "-k"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(pfx, ignore_errors=True)
    budget[0] = max(0.0, deadline - time.monotonic())
    os.makedirs(logdir, exist_ok=True)
    rc, total = 0, [0, 0, 0]
    for c in crates:
        results = []
        for (jc, exe, _), (out, status) in zip(jobs, outs):
            if jc != c:
                continue
            with open(os.path.join(logdir, os.path.basename(exe) + ".log"), "w") as f:
                f.write(out)
            r = None if isinstance(status, str) else parse(out)
            results.append((exe, r, status))
            if r:
                total = [x + y for x, y in zip(total, r[:3])]
        mins = dict(table)[c][target]
        problems = verdict(mins, results)
        passed = sum(r[0] for _, r, _ in results if r)
        if problems:
            rc = 1
            full = disk_full(out for (jc, _, _), (out, _) in zip(jobs, outs) if jc == c)
            if not full and free < 64 << 20:
                full = f"{free >> 20} MB free in the prefix's filesystem after the runs"
            if full:
                problems.append(f"the disk was full: {full}")
            print(f"FAIL  {arch} {c}: " + "; ".join(problems))
            for (jc, exe, _), (out, status) in zip(jobs, outs):
                if jc == c and status == "timeout":
                    print(f"TIMEOUT {arch} {os.path.basename(exe)}: killed at its {a.timeout} s timeout; last test started: "
                          f"{last_started(out) or '(none printed)'}")
        else:
            print(f"ok    {arch} {c}: {passed} passed (minimum {mins})")
    print(f"INFO  wine-tests {arch}: {total[0]} passed, {total[1]} failed, {total[2]} ignored in {len(crates)} "
          f"crates (build {tb:.0f} s, run {time.monotonic() - t0 - tb:.0f} s; logs in {logdir})")
    return rc


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--target", action="append", choices=[X64, X86])
    ap.add_argument("--crate", action="append", help="only these crates (from TABLE)")
    ap.add_argument("--wine", default=os.environ.get("WINE", "wine"))
    ap.add_argument("--wine32", choices=["auto", "yes", "no"], default="auto")
    ap.add_argument("--timeout", type=int, default=600, help="seconds per test executable")
    ap.add_argument("--jobs", type=int, default=4, help="test executables run at once (one prefix)")
    ap.add_argument("--max-wall", type=int, default=1800,
                    help="seconds for all runs together (builds excluded); executables still running or not "
                         "started when it passes fail the crate")
    ap.add_argument("--plan", action="store_true", help="print which arches run here, build and run nothing")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    table = [(c, m) for c, m in TABLE if not a.crate or c in a.crate]
    if a.crate and len(table) != len(set(a.crate)):
        print(f"wine-tests: unknown crate in {a.crate}", file=sys.stderr)
        return 2
    if a.plan:
        print(plan(a))
        return 0
    env = dict(os.environ, WINEDEBUG="-all", WINEDLLOVERRIDES="mscoree,mshtml=")
    env.pop("DISPLAY", None)
    rc, budget = 0, [float(a.max_wall)]
    for target in a.target or [X64, X86]:
        rc = max(rc, run_target(a, target, table, env, budget))
    print(f"RESULT wine-tests: {'FAIL' if rc else 'PASS'} ({plan(a)})")
    return rc


def selftest():
    ok = """running 3 tests
test a::one ... ok
test a::two ... ignored
test b::three ... ok

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
"""
    assert parse(ok) == (2, 0, 1, []), parse(ok)
    # a test's output shares the FAILED line, so only the final failures: block names it reliably
    bad = """running 4 tests
test nsi::tests::get_all ... some output test nsi::tests::other ... ok
FAILED
test nsi::tests::x ... ok

failures:

---- nsi::tests::get_all stdout ----
thread 'nsi::tests::get_all' panicked at crates/vmmate-svchost/src/nsi.rs:661:44:
attempt to add with overflow

failures:
    nsi::tests::get_all
    nsi::tests::y

test result: FAILED. 2 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
"""
    assert parse(bad) == (2, 2, 0, ["nsi::tests::get_all", "nsi::tests::y"]), parse(bad)
    crash = "running 9 tests\ntest a ... ok\nwine: Unhandled page fault on read access to 00000000\n"
    assert parse(crash) is None and parse("") is None
    assert verdict(2, [("x.exe", parse(ok), 0)]) == []
    assert verdict(3, [("x.exe", parse(ok), 0)]) == ["2 passed, below its minimum 3 (tests stopped running?)"]
    assert verdict(0, [("x.exe", parse(bad), 101)]) == ["2 failed: nsi::tests::get_all, nsi::tests::y"]
    assert verdict(0, [("d/x.exe", None, 5)]) == ["x.exe ended without its test summary (exit 5: crash or hang)"]
    assert verdict(0, []) == ["no test executable built"]
    # a full disk under Wine names itself (FLK2: vmmate-sppc's store tests on a full prefix)
    full = "called `Result::unwrap()` on an `Err` value: Os { code: 112, kind: StorageFull, message: \"Disk full.\" }"
    assert disk_full(["test a ... ok", "x\n" + full + "\ny"]) == full and disk_full([ok, bad]) is None
    assert disk_full(["assertion failed\n  left: Other\n right: StorageFull"]) is None
    # a killed executable names the test it was in (serial start lines, or the 60 s notice of a parallel run)
    assert last_started("test a ... ok\ntest b ... ") == "b"
    assert last_started("test a ... ok\ntest c has been running for over 60 seconds\ntest d ... ok\n") == "c"
    assert last_started("test a ... ok\n") is None and last_started("") is None
    # an ok summary and then a nonzero exit (a crash in teardown) fails
    assert verdict(2, [("d/x.exe", parse(ok), 3)]) == ["x.exe exited 3 after an ok summary (crash after the tests?)"]
    assert verdict(2, [("d/x.exe", parse(ok), 0xC0000005)]) != []
    assert verdict(0, [("d/x.exe", None, "timeout")]) == ["x.exe hung (killed at its timeout)"]
    assert verdict(0, [("d/x.exe", None, "capped")]) == [
        "x.exe not run or cut short: the whole run reached --max-wall"]
    assert run_exe("wine", {}, "x.exe", ".", 600, time.monotonic() - 1) == ("", "capped")
    # counts add up over a crate's executables (lib plus tests/*.rs)
    assert verdict(4, [("x.exe", parse(ok), 0), ("y.exe", parse(ok), 0)]) == []
    # the gate's name says what did not run
    ns = argparse.Namespace
    assert plan(ns(wine="/nonexistent/wine", wine32="auto", target=None)) == \
        "x86_64 SKIP: no /nonexistent/wine on PATH; i686 SKIP: no /nonexistent/wine on PATH"
    w = sys.executable
    assert plan(ns(wine=w, wine32="no", target=None)) == "x86_64; i686 SKIP: no wine32"
    assert plan(ns(wine=w, wine32="yes", target=None)) == "x86_64, i686"
    assert plan(ns(wine=w, wine32="no", target=[X64])) == "x86_64"
    # MODULES paths are absolute Z: paths, whatever the cwd
    assert zpath("/a/b/x.dll") == "Z:\\a\\b\\x.dll"
    assert zpath("x.dll") == zpath(os.path.join(os.getcwd(), "x.dll"))
    # each target gets its own MODULES paths and never the other target's, or one left in the caller's env
    base = {"WINEDEBUG": "-all", "VMMATE_MSIREF_TEST_DLL": "stale.dll"}
    e86 = target_env(base, X86, {"VMMATE_MSIREF_TEST_DLL": r"Z:\t\vmmate_msiref_x86.dll"})
    e64 = target_env(base, X64, {})
    assert e86 == {"WINEDEBUG": "-all", "VMMATE_MSIREF_TEST_DLL": r"Z:\t\vmmate_msiref_x86.dll"}, e86
    assert e64 == {"WINEDEBUG": "-all"} and base["VMMATE_MSIREF_TEST_DLL"] == "stale.dll", (e64, base)
    assert all(c in dict(TABLE) and set(f) <= set(dict(TABLE)[c]) for c, _, _, f in MODULES)
    names = [c for c, _ in TABLE]
    assert len(names) == len(set(names)), "a crate listed twice"
    assert all(m and set(m) <= {X64, X86} for _, m in TABLE)
    for c in names:
        assert os.path.isfile(os.path.join(ROOT, "crates", c, "Cargo.toml")), c
    print("wine-tests selftest: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
