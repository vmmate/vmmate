#!/usr/bin/env python3 -I
"""Wine's own conformance tests (dlls/<dll>/tests, LGPL; run as an oracle, never shipped) on vmmate
engines, x86_64 and i386, with two sides per engine, failing checks diffed (docs/designs/vmmate-nt.md
"Oracle"; own-runtime K1). The default sides are the engine as it is (A) and VMMATE_NT=0 (B: every
system call on Wine's code), so a vmmate-nt family must leave Wine's known failures unchanged.

  winetest.py [--engine E[,E2]] [--base B[,B2]] [--tests ntdll:time,kernel32:time,...] [--arch x86_64,i386]
              [--a K=V,K=V] [--b K=V,K=V] [--tests-dir DIR] [--out DIR] [--json FILE] [--drive-c DIR]
              [--module DIR]

  E           an engine name under ~/.vmmate/engines or a Wine.app path (default: $VMMATE_WINE_APP);
              with two engines the A sides of both are compared as well (e.g. native vs vmm7)
  B           the base of each engine's environment (default win64-v2-full-strip8 / w7 for arm64 engines)
  --tests-dir a Wine build tree with dlls/<dll>/tests/<arch>-windows/<dll>_test.exe (default:
              $VMMATE_WINETEST_BUILD / $VMMATE_WINETESTS, else the legacy research build if present);
              the same x86_64/i386 test programs run on every engine (on the native
              engine through its emulators)
  --module    a scripts/build-module.py output set (target/modules/<m>) installed into every environment
              with DllOverrides <m>=native,builtin; compare Rust vs Wine with --b VMMATE_<M>_WINE=*
  --drive-c   a folder whose files are copied into C:\\ of each environment before its first test (a
              fixture the tests read, e.g. scripts/mci-cd-fixture.py's virtual CD for winmm:mcicda)

Each test program is copied into C:\\ of a fresh environment and run as `wine C:\\<dll>_test_<arch>.exe
<test>` (never a Unix path). A check is keyed by its "file.c:line" (messages carry run-dependent values);
when the two sides disagree, both run again and checks that changed between runs of one side are
reported as timing-dependent and left out. Exit 1 when a side difference repeats.
A side is compared only when its test process ended with its own summary (unitrun.outcome "ok"): a side
that crashed has no failing checks and would otherwise equal a clean side (e.g. kernel32:locale A
exited 5 with no summary and printed PASS). A crash (no summary, an exit status that does not match the
last summary, a test process killed by a signal) is FAIL with the reason printed; a timeout is INTR
("run again", exit 3 unless something failed), except a timeout on one side only: that side runs once
more and a second timeout is FAIL ("one-side hang"). `winetest.py --selftest` checks this with fake test
programs (check.sh gate "winetest verdicts").

Every run's log gets a start record and a done marker (scripts/unitrun.py). When this runner gets
SIGTERM/SIGHUP/SIGINT (e.g. a session restart), the test it was running is stopped and INTERRUPTED
(no done marker: not a crash, not compared) and no further test starts; exit 3 so it is run again.
A test process killed by any other signal (the wineserver's SIGKILL, macOS's kills) is a crash.
GPU tests (unitrun.GPU_MODULES) run one at a time under the host GPU lock, in an environment of their own
that is never destroyed in this boot (a later run after a reboot reclaims it; at most unitrun.GPU_ENV_CAP
are kept per boot). A test that times out gets <log>.hang.txt (ps of its process group, the log's last 200
lines; VMMATE_WINETEST_HANG_DUMP=1 adds the emulator's thread dump 5 s before the timeout,
VMMATE_WINETEST_TIMEOUT, default 1800 s). A timed-out GPU test is stopped like any other when its process
group is not stuck in the kernel (sampled twice) and gpu-health.py passes; otherwise it is left running
with a done marker "hung" and the run stops: exit 4 (GPU work is also blocked host-wide when its process
group is stuck in the kernel or gpu-health.py reports a wedge).
Bounded end to end: besides the test timeout, every controller call (VMMATE_WINETEST_MCP_TIMEOUT,
default 600 s) and the wait for the gpu-tests lock (VMMATE_WINETEST_LOCK_WAIT, default 3600 s: then
exit 3) are bounded, and a stop signal ends every wait within about a second: the running unit is
stopped as a timed-out one would be (a GPU unit only when its tree is free, see above) and the run
exits 3, or 4 if a GPU unit had to be left running. A lock held by this runner's own parent without a
token (an old with-lock.sh) fails at once instead of waiting for itself (2026-10-17: 11 hours).
Exit status: 0 sides equal, 1 a side difference repeated, 3 interrupted (run again), 4 stopped on a GPU
test, 5 harness error (the controller failed or stopped answering, or the lock self-deadlock).
Start long runs detached
(nohup ... > log 2>&1 &, pid recorded) so a lead-session restart does not cut them.
"""
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from collections import Counter

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import compat  # noqa: E402
import unitrun  # noqa: E402

ENVS = unitrun.WINETEST_ENVS  # environments in use (unitrun.record_env)
DRIVE_C = None  # --drive-c: copied into each environment's C:\
MODULES = []  # --module: scripts/build-module.py output sets installed into each environment
MODESET_LINE, MODESET_KEY = '"EmulateModeset"="Y"', "[Software\\\\Wine\\\\X11 Driver]"


def strip_emulate_modeset(prefix):
    """Remove the controller's exact line "EmulateModeset"="Y" under [Software\\Wine\\X11 Driver] from a
    stopped environment's user.reg. The controller writes it into every environment
    (crates/vmmate/src/dispmodes.rs) for winemac desktops; with the null display this runner uses,
    win32u's null driver passes the registry's current mode to add_modes as the physical one, so after a
    real change to 640x480 the list keeps 640x480 only and 800x600 is refused (-2). Without it the null
    driver lists its six fixed modes whatever the current mode is. user.reg must be a regular file
    directly in the prefix (O_NOFOLLOW); the new text goes to a temp file beside it, then os.replace.
    Returns the number of lines removed."""
    import stat  # noqa: PLC0415
    import tempfile  # noqa: PLC0415
    p = os.path.join(os.path.realpath(prefix), "user.reg")
    fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "r", encoding="utf-8", errors="surrogateescape", newline="") as f:
        st = os.fstat(f.fileno())
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"{p} is not a regular file")
        lines = f.read().split("\n")
    out, sect = [], None
    for ln in lines:
        if ln.startswith("["):
            sect = ln.split("]", 1)[0] + "]"
        if not (sect == MODESET_KEY and ln.rstrip("\r") == MODESET_LINE):
            out.append(ln)
    n = len(lines) - len(out)
    if n:
        t = tempfile.NamedTemporaryFile("w", dir=os.path.dirname(p), prefix=".user.reg.", delete=False,
                                        encoding="utf-8", errors="surrogateescape", newline="")
        try:
            t.write("\n".join(out))
            t.flush()
            os.fsync(t.fileno())
            t.close()
            os.chmod(t.name, stat.S_IMODE(st.st_mode))
            os.replace(t.name, p)
        except BaseException:
            os.unlink(t.name)
            raise
    return n
# bounds of everything a run waits for besides the test itself (VMMATE_WINETEST_TIMEOUT): one
# controller call, the wait for the host gpu-tests lock
MCP_TIMEOUT = int(os.environ.get("VMMATE_WINETEST_MCP_TIMEOUT", "600"))
LOCK_WAIT = int(os.environ.get("VMMATE_WINETEST_LOCK_WAIT", "3600"))
DEFAULT_TESTS = ["ntdll:time", "kernel32:time", "kernel32:sync", "ntdll:sync"]
RX_FAIL = re.compile(r"^(\S+?\.c:\d+): Test failed: (.*)$")
RX_SUMMARY = re.compile(r"(\d+) tests executed \((\d+) marked as todo, (\d+) as flaky, (\d+) failures?\), (\d+) skipped")


def main_tree_tests():
    """Default Wine test build: $VMMATE_WINETEST_BUILD ($VMMATE_WINETESTS), else legacy checkout path."""
    d = os.environ.get("VMMATE_WINETEST_BUILD") or os.environ.get("VMMATE_WINETESTS")
    if d:
        return d
    sys.exit("no Wine test build found: set VMMATE_WINETEST_BUILD or pass --tests-dir")


def engine_app(e):
    if e.endswith(".app") or "/" in e:
        return os.path.abspath(os.path.expanduser(e))
    return os.path.expanduser(f"~/.vmmate/engines/{e}/Wine.app")


def kv(s):
    return dict(x.split("=", 1) for x in s.split(",") if "=" in x) if s else {}


def parse(out):
    fails = Counter()
    sample = {}
    for ln in out.splitlines():
        m = RX_FAIL.match(ln.strip())
        if m:
            fails[m.group(1)] += 1
            sample.setdefault(m.group(1), m.group(2)[:160])
    summ = [tuple(map(int, m)) for m in RX_SUMMARY.findall(out)]
    return fails, sample, summ


class GpuHung(Exception):
    """A GPU test is (possibly) stuck in the kernel: this run stops (no further test), GPU work is
    blocked until a reboot (~/.vmmate/locks/gpu-blocked)."""


class Env:
    """One environment of a run: the normal one, or the GPU one (GPU tests only; never stopped or
    destroyed in this boot: recorded gpu, reclaimed after a reboot)."""

    def __init__(self, eng, gpu):
        ok, env, _ = eng.s.call("env_create", base=eng.base)
        if not ok:
            sys.exit(f"{eng.name}: env_create failed: {env}")
        self.env, self.gpu = env, gpu
        self.prefix = os.path.realpath(env["dir"])
        self.rec = os.path.join(ENVS, f"{os.getpid()}-{env['env']}.json")
        unitrun.record_env(self.rec, env["env"], self.prefix, gpu=gpu, server=eng.server, tool="winetest")
        self.drive_c = os.path.join(self.prefix, "drive_c")
        if DRIVE_C:
            # a fresh environment's C:\; the fixture's own links are copied as links, not followed
            shutil.copytree(DRIVE_C, self.drive_c, symlinks=True, dirs_exist_ok=True)
        self.run_env = {"WINEPREFIX": self.prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1",
                        # this run is outside the sandbox: never load guest-written host code (security review
                        # 2026-10-18, V1); a run may set VMMATE_X86_TC again in its own env
                        "VMMATE_X86_TC": "0",
                        "VMMATE_DISPLAY": "null", "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"],
                        **unitrun.product_env(self.prefix), **eng.engine_env}
        if os.environ.get("WINETEST_MODESET") != "keep":
            # the null display's full mode list (strip_emulate_modeset); the server is stopped first so
            # its registry save cannot write the line back
            for flag in ("-k", "-w"):
                subprocess.run([eng.server, flag], env=self.run_env, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, timeout=60)
            print(f"winetest: EmulateModeset lines removed from {env['env']}'s user.reg: "
                  f"{strip_emulate_modeset(self.prefix)}", flush=True)
        for mdir in MODULES:
            # a partial Rust module: its files and DllOverrides <m>=native,builtin
            # (sides A/B then differ by VMMATE_<M>_WINE=* on one side). The environment's server is
            # stopped first: a running one serves files it opened before from its cache, so the first
            # runs after a file swap loaded Wine's module (2026-10-30); user.reg is written while no
            # server runs, so it is not overwritten.
            import importlib.util  # noqa: PLC0415
            spec = importlib.util.spec_from_file_location("bm", os.path.join(ROOT, "scripts", "build-module.py"))
            bm = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(bm)
            ws = os.path.join(eng.app, "Contents/Resources/wine/bin/wineserver")
            for flag in ("-k", "-w"):
                subprocess.run([ws, flag], env=self.run_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                               timeout=60)
            bm.install(mdir, self.prefix)
            bm.set_override(self.prefix, json.load(open(os.path.join(mdir, "manifest.json")))["module"])


class Engine:
    def __init__(self, name, base, out):
        self.app = engine_app(name)
        self.name = os.path.basename(os.path.dirname(self.app)) if self.app.endswith("Wine.app") else name
        man = json.load(open(os.path.join(self.app, "Contents/Resources/vmmate-engine.json")))
        self.arm64 = man.get("arch") == "arm64"
        self.base = base or ("win64-ref1-full" if self.arm64 else "win64-v2-full-strip8")
        self.wine = os.path.join(self.app, "Contents/Resources/wine/bin/wine")
        unitrun.no_lan(self.wine)  # never the Mac's local network (no privacy prompt)
        self.server = self.wine.replace("bin/wine", "bin/wineserver")
        self.engine_env = dict(man.get("env", {}))
        self.out = out
        os.environ["VMMATE_WINE_APP"] = self.app
        # every controller call is bounded and ends on a stop signal (an unbounded call is how a runner
        # held the gpu-tests lock for 11 hours, 2026-10-17)
        self.s = compat.Session("openwine", os.path.join(out, f"mcp-{self.name}.err"),
                                timeout=MCP_TIMEOUT, stop=unitrun.stopping)
        # environments earlier runs left: normal ones are stopped and destroyed, GPU ones only after a
        # reboot (unitrun.reclaim_env)
        os.makedirs(ENVS, exist_ok=True)
        self.hung_gpu = False
        import glob
        for rec in unitrun.env_records():
            self.hung_gpu |= unitrun.reclaim_env(rec, self.server, self.s) == "hung"
        self.envs = {}

    def env_for(self, gpu):
        if gpu not in self.envs:
            if gpu:
                kept = unitrun.gpu_envs_this_boot()
                if kept >= unitrun.GPU_ENV_CAP:
                    raise GpuHung(f"{kept} GPU environments are kept in this boot (cap {unitrun.GPU_ENV_CAP}): "
                                  f"no GPU test runs until a reboot reclaims them")
            self.envs[gpu] = Env(self, gpu)
        return self.envs[gpu]

    def run(self, tests_dir, dll, test, arch, side, extra, k):
        gpu = bool(unitrun.GPU_MODULES.match(dll))
        if not gpu:
            return self.run_test(tests_dir, dll, test, arch, side, extra, k, False)
        # GPU tests one at a time host-wide, under the GPU lock (as the board and check.sh)
        try:
            with unitrun.GpuLock(max_wait_s=LOCK_WAIT) as lk:
                hrc = 0 if (self.hung_gpu or unitrun.gpu_blocked()) else unitrun.gpu_health_rc(cached=True)
                if self.hung_gpu or unitrun.gpu_blocked() or hrc:
                    raise GpuHung(f"{dll}:{test}: GPU work is blocked on this host (~/.vmmate/locks/gpu-blocked, "
                                  f"gpu-health.py exit {hrc}, or a stuck GPU test of this run)")
                return self.run_test(tests_dir, dll, test, arch, side, {**lk.env(), **extra}, k, True)
        except unitrun.LockBusy:
            raise unitrun.Stopped(f"{dll}:{test}: the gpu-tests lock stayed busy for {LOCK_WAIT} s")

    def run_test(self, tests_dir, dll, test, arch, side, extra, k, gpu):
        e = self.env_for(gpu)
        exe = f"{dll}_test_{arch}.exe"
        dst = os.path.join(e.drive_c, exe)
        if not os.path.exists(dst):
            shutil.copy(os.path.join(tests_dir, "dlls", dll, "tests", f"{arch}-windows", f"{dll}_test.exe"), dst)
        log = os.path.join(self.out, f"{self.name}-{dll}-{test}-{arch}-{side}-{k}.log")
        t0 = time.time()
        unitrun.start(log, test=f"{dll}:{test}", arch=arch, side=side)
        hung = False
        with open(log, "w") as fh:
            timeout = int(os.environ.get("VMMATE_WINETEST_TIMEOUT", "1800"))
            dump = unitrun.threaddump_env(timeout) if os.environ.get("VMMATE_WINETEST_HANG_DUMP") else {}
            p = subprocess.Popen([self.wine, f"C:\\{exe}", test], env=unitrun.no_mic_env({**e.run_env, **dump, **extra}, dll, test), cwd=e.drive_c,
                                 start_new_session=True, stdout=fh, stderr=subprocess.STDOUT)
            rc = unitrun.wait_unit(p, timeout)
            if rc in ("timeout", "stopped"):
                # a stop signal ends the unit now (interrupted: no done marker, run again), stopped the
                # same way as a timed-out one
                why = "still running after the timeout" if rc == "timeout" else "this runner was told to stop"
                unitrun.capture_hang(log, p.pid, f"{dll}:{test} {arch} {side}: {why}", e.prefix)
                # a GPU test is stopped like any other only when its process group is not stuck in the
                # kernel (sampled twice) and gpu-health.py with the probe passes; otherwise it is left
                # running (killing a process in a GPU wait wedges IOKit client teardown)
                if gpu and not unitrun.gpu_unit_free(p.pid, e.prefix):
                    hung = True
                else:
                    # the test's processes go with the environment's wineserver (e.g. after it crashed)
                    try:
                        subprocess.run([self.server, "-k"], env={"WINEPREFIX": e.prefix}, timeout=60)
                        p.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        hung = gpu  # -k did not end a GPU test: left as hung
        if not gpu:
            try:
                subprocess.run([self.server, "-w"], env={"WINEPREFIX": e.prefix}, timeout=300)
            except subprocess.TimeoutExpired:
                pass
        fails, sample, summ = parse(open(log, errors="replace").read())
        rec = {"rc": rc, "summary": summ, "fails": sorted(fails), "s": round(time.time() - t0, 1)}
        if hung:
            why = unitrun.block_verdict(p.pid, e.prefix)  # repeated samples, or a health wedge
            stuck = why is not None
            unitrun.record_env(e.rec, e.env["env"], e.prefix, hung=True, gpu=True, server=self.server, tool="winetest")
            unitrun.done(log, {**rec, "outcome": "hung"})
            if stuck:
                unitrun.block(f"winetest.py: {dll}:{test} {arch} (wine pid {p.pid}, prefix {e.prefix}): {why}; "
                              f"not killed")
            raise GpuHung(f"{dll}:{test} {arch}: a GPU test did not finish; this run stops, its environment "
                          f"is left until a reboot" + (" and GPU work is blocked" if stuck else ""))
        d = unitrun.done(log, rec)
        return {"rc": rc, "fails": fails, "sample": sample, "summary": summ, "s": d["s"], "outcome": d["outcome"]}

    def close(self):
        """The normal environment is stopped and destroyed; the GPU one stays (recorded gpu) until a
        reboot lets a later run reclaim it."""
        try:
            e = self.envs.get(False)
            if e:
                try:
                    subprocess.run([self.server, "-k"], env={"WINEPREFIX": e.prefix}, timeout=60)
                except subprocess.TimeoutExpired:
                    pass
                try:
                    ok, _, _ = self.s.cleanup_call("env_destroy", env=e.env["env"])
                except compat.SessionError:
                    ok = False  # record kept: a later run reclaims it
                if ok and os.path.exists(e.rec):
                    os.remove(e.rec)
        finally:
            self.s.close()


def broken(r):
    """Why a side's run cannot be compared, or None when its test process ended with its own summary."""
    o, rc, s = r["outcome"], r["rc"], r["summary"]
    if o == "ok":
        return None
    if o == "interrupted":
        return "interrupted (this runner was stopped)"
    if o == "timeout":
        return f"timed out ({'after a child summary' if s else 'no summary'})"
    if isinstance(rc, int) and rc < 0:
        try:
            name = signal.Signals(-rc).name
        except ValueError:
            name = f"signal {-rc}"
        return f"crashed: killed by {name} ({'after a child summary' if s else 'no summary'})"
    if not s:
        return f"crashed: exit {rc} with no summary line"
    return f"crashed: exit {rc} does not match its last summary ({s[-1][3]} failures; the test process died after a child summary)"


def unusable(dll, test, arch, runs):
    """None when every run of a unit has its own summary; otherwise prints the unit's FAIL (a crash) or
    INTR (interrupted or timed out: run again) line with each side's reason and returns "fail" or "intr"."""
    why = [(k, broken(r)) for k, r in runs if broken(r)]
    if not why:
        return None
    crash = any(w.startswith("crashed") for _, w in why)
    a, b = runs[0][1], runs[1][1]
    print(f"{'FAIL' if crash else 'INTR'}  {dll}:{test} {arch}: A {fmt(a)} | B {fmt(b)}; not compared: "
          + "; ".join(f"{k} {w}" for k, w in why) + ("" if crash else "; run again"), flush=True)
    return "fail" if crash else "intr"


def compare_unit(eng, tests_dir, dll, test, arch, side_a, side_b, report):
    """Run one unit on both sides (and again when they differ): "pass", "fail" or "intr"."""
    t = f"{dll}:{test}"
    ra = eng.run(tests_dir, dll, test, arch, "a", side_a, 1)
    if unitrun.stopping():
        return "intr"
    rb = eng.run(tests_dir, dll, test, arch, "b", side_b, 1)
    # one side timed out, the other finished: that side runs once more; a second timeout is a one-side hang
    # (FAIL), not INTR on every run
    hang = [s for s, r in (("a", ra), ("b", rb)) if r["outcome"] == "timeout"]
    if len(hang) == 1 and not any((broken(r) or "").startswith("crashed") for r in (ra, rb)) \
            and not unitrun.stopping():
        s = hang[0]
        again = eng.run(tests_dir, dll, test, arch, s, side_a if s == "a" else side_b, 3)
        if again["outcome"] == "timeout":
            other = rb if s == "a" else ra
            print(f"FAIL  {dll}:{test} {arch}: A {fmt(ra)} | B {fmt(rb)}; not compared: one-side hang: "
                  f"{s.upper()} timed out twice, {'B' if s == 'a' else 'A'} finished ({fmt(other)})", flush=True)
            report.setdefault(eng.name, {})[f"{t} {arch}"] = {
                "a": {"rc": ra["rc"], "summary": ra["summary"], "outcome": ra["outcome"]},
                "b": {"rc": rb["rc"], "summary": rb["summary"], "outcome": rb["outcome"]},
                "same": False, "verdict": "fail", "one_side_hang": s}
            return "fail"
        if s == "a":
            ra = again
        else:
            rb = again

    def rec(why):
        report.setdefault(eng.name, {})[f"{t} {arch}"] = {
            "a": {"rc": ra["rc"], "summary": ra["summary"], "fails": sorted(ra["fails"]), "outcome": ra["outcome"]},
            "b": {"rc": rb["rc"], "summary": rb["summary"], "fails": sorted(rb["fails"]), "outcome": rb["outcome"]},
            **why}

    if v := unusable(dll, test, arch, [("A", ra), ("B", rb)]):
        rec({"same": False, "verdict": v})
        return v
    fa, fb = set(ra["fails"]), set(rb["fails"])
    flaky = set()
    if fa != fb:
        ra2 = eng.run(tests_dir, dll, test, arch, "a", side_a, 2)
        rb2 = eng.run(tests_dir, dll, test, arch, "b", side_b, 2)
        if v := unusable(dll, test, arch, [("A rerun", ra2), ("B rerun", rb2)]):
            rec({"same": False, "verdict": v})
            return v
        flaky = (fa ^ set(ra2["fails"])) | (fb ^ set(rb2["fails"]))
    da, db = fa - flaky, fb - flaky
    same = da == db
    print(f"{'PASS' if same else 'FAIL'}  {dll}:{test} {arch}: A {fmt(ra)} | B {fmt(rb)}; "
          f"{len(da)} / {len(db)} failing checks" + (f", {len(flaky)} timing-dependent" if flaky else "")
          + (f" [needs the internet, which the namespace denies: {unitrun.EGRESS_UNITS[f'{dll}|{test}']}]"
             if f"{dll}|{test}" in unitrun.EGRESS_UNITS else ""),
          flush=True)
    for key in sorted(da ^ db)[:20]:
        side = "A" if key in da else "B"
        msg = (ra if side == "A" else rb)["sample"].get(key, "")
        print(f"      only {side}: {key}: {msg}")
    rec({"timing_dependent": sorted(flaky), "same": same, "verdict": "pass" if same else "fail"})
    return "pass" if same else "fail"


def fmt(r):
    if r.get("outcome") == "interrupted":
        return f"INTERRUPTED (exit {r['rc']}: this runner was stopped; run again), {r['s']} s"
    s = r["summary"][-1] if r["summary"] else None
    tail = f"{s[0]} checks, {s[3]} failures, {s[4]} skipped" if s else "no summary"
    return f"exit {r['rc']}, {tail}, {r['s']} s"


def main(argv):
    engines, bases, tests, archs = [os.environ.get("VMMATE_WINE_APP") or next((p for p in (os.path.expanduser(f"~/.vmmate/engines/{n}/Wine.app") for n in ("wine-arm64x-wow-ref1", "wine-arm64x-wow-dev")) if os.path.isdir(p)), os.path.expanduser("~/.vmmate/engines/wine-arm64x-wow-ref1/Wine.app"))], [], DEFAULT_TESTS, ["x86_64", "i386"]
    side_a, side_b, tests_dir, js = {}, {"VMMATE_NT": "0"}, None, None
    out = os.path.join(os.environ.get("TMPDIR", "/tmp"), f"winetest-{os.getpid()}")
    it = iter(argv)
    for a in it:
        if a == "--engine":
            engines = next(it).split(",")
        elif a == "--base":
            bases = next(it).split(",")
        elif a == "--tests":
            tests = next(it).split(",")
        elif a == "--arch":
            archs = next(it).split(",")
        elif a == "--a":
            side_a = kv(next(it))
        elif a == "--b":
            side_b = kv(next(it))
        elif a == "--tests-dir":
            tests_dir = next(it)
        elif a == "--out":
            out = next(it)
        elif a == "--json":
            js = next(it)
        elif a == "--drive-c":
            global DRIVE_C
            DRIVE_C = os.path.abspath(next(it))
        elif a == "--module":
            MODULES.append(os.path.abspath(next(it)))
        else:
            sys.exit(__doc__)
    if not engines or not engines[0]:
        sys.exit("no engine: --engine or VMMATE_WINE_APP")
    tests_dir = tests_dir or main_tree_tests()
    unitrun.install_handlers()
    os.makedirs(out, exist_ok=True)
    report, problems, interrupted, gpu_hung, harness_error = {}, 0, 0, False, False
    side_names = ("A " + (",".join(f"{k}={v}" for k, v in side_a.items()) or "default"),
                  "B " + (",".join(f"{k}={v}" for k, v in side_b.items()) or "default"))
    for ei, name in enumerate(engines):
        try:
            eng = Engine(name, bases[ei] if ei < len(bases) else None, out)
        except compat.SessionError as e:
            print(f"{'INTR ' if unitrun.stopping() else 'ERROR'} {name}: {e}", flush=True)
            interrupted += unitrun.stopping()
            harness_error = not unitrun.stopping()
            break
        print(f"# {eng.name} (base {eng.base}): {side_names[0]} | {side_names[1]}", flush=True)
        try:
            for t in tests:
                dll, test = t.split(":")
                for arch in archs:
                    if unitrun.stopping():
                        interrupted += 1
                        continue
                    v = compare_unit(eng, tests_dir, dll, test, arch, side_a, side_b, report)
                    problems += v == "fail"
                    interrupted += v == "intr"
        except GpuHung as e:
            # the invariant: once a GPU unit may be stuck, nothing more runs and nothing is killed
            print(f"STOP  {e}", flush=True)
            gpu_hung = True
        except unitrun.Stopped as e:
            print(f"INTR  {e}", flush=True)
            interrupted += 1
        except (compat.SessionError, unitrun.LockSelfDeadlock) as e:
            if unitrun.stopping():
                print(f"INTR  {e}", flush=True)
                interrupted += 1
            else:
                print(f"ERROR {e}", flush=True)
                harness_error = True
        finally:
            eng.close()  # leaves an in-flight GPU environment alone
        if gpu_hung or interrupted and unitrun.stopping() or harness_error:
            break
    if len(report) == 2:
        (n1, r1), (n2, r2) = report.items()
        print(f"# {n1} vs {n2} (side A, failing checks)")
        for key in sorted(set(r1) & set(r2)):
            f1, f2 = set(r1[key]["a"]["fails"]), set(r2[key]["a"]["fails"])
            print(f"  {key}: {len(f1)} / {len(f2)} failing, {len(f1 - f2)} only on {n1}, {len(f2 - f1)} only on {n2}")
            for k in sorted(f1 ^ f2)[:15]:
                print(f"      only {n1 if k in f1 else n2}: {k}")
    if js:
        json.dump(report, open(js, "w"), indent=1)
    if interrupted:
        print(f"{interrupted} test(s) interrupted: run again", flush=True)
    return 4 if gpu_hung else 5 if harness_error else 1 if problems else 3 if interrupted else 0


def _selftest():
    """check.sh gate "winetest verdicts": fake test programs through Engine.run_test and compare_unit; a
    crashed or timed-out side is never PASS."""
    import contextlib
    import io
    import tempfile
    with tempfile.TemporaryDirectory(prefix="winetest-selftest-") as d:
        prefix = os.path.join(d, "prefix")
        drive_c = os.path.join(prefix, "drive_c")
        os.makedirs(drive_c)
        os.makedirs(os.path.join(d, "tests", "dlls", "fake", "tests", "x86_64-windows"))
        open(os.path.join(d, "tests", "dlls", "fake", "tests", "x86_64-windows", "fake_test.exe"), "w").write("")
        summ = "0024:{u}: 5 tests executed (0 marked as todo, 0 as flaky, {n} failure{s}), 0 skipped"
        wine, server = os.path.join(d, "wine"), os.path.join(d, "wineserver")
        # $1 C:\fake_test_x86_64.exe, $2 the unit; side B runs with VMMATE_NT=0
        open(wine, "w").write(f"""#!/bin/sh
echo $$ > "$WINEPREFIX/pid"
case "$2" in
  pass) echo "t.c:1: Test failed: known"; echo "{summ.format(u='pass', n=1, s='')}"; exit 1 ;;
  crash) echo "wine: Unhandled page fault on read access"; exit 5 ;;
  crasha) [ "$VMMATE_NT" = 0 ] && {{ echo "{summ.format(u='crasha', n=0, s='s')}"; exit 0; }}; exit 5 ;;
  childcrash) echo "{summ.format(u='childcrash', n=0, s='s')}"; exit 5 ;;
  killed) kill -KILL $$ ;;
  hang) exec /bin/sleep 120 ;;
  hanga) [ "$VMMATE_NT" = 0 ] && {{ echo "{summ.format(u='hanga', n=0, s='s')}"; exit 0; }}; exec /bin/sleep 120 ;;
esac
exit 99
""")
        open(server, "w").write('#!/bin/sh\n[ "$1" = -k ] && [ -f "$WINEPREFIX/pid" ] && kill "$(cat "$WINEPREFIX/pid")"\nexit 0\n')
        os.chmod(wine, 0o755)
        os.chmod(server, 0o755)
        eng = Engine.__new__(Engine)
        eng.name, eng.wine, eng.server, eng.out = "selftest", wine, server, d
        env = Env.__new__(Env)
        env.gpu, env.prefix, env.drive_c = False, prefix, drive_c
        env.run_env = {"WINEPREFIX": prefix, "PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", d)}
        eng.envs = {False: env}
        old = os.environ.get("VMMATE_WINETEST_TIMEOUT")
        os.environ["VMMATE_WINETEST_TIMEOUT"] = "2"
        try:
            for unit, want, words in (("pass", "pass", "1 / 1 failing checks"),
                                      ("crash", "fail", "A crashed: exit 5 with no summary line; B crashed"),
                                      ("crasha", "fail", "A crashed: exit 5 with no summary line"),
                                      ("childcrash", "fail", "does not match its last summary"),
                                      ("killed", "fail", "killed by SIGKILL"),
                                      ("hang", "intr", "A timed out (no summary)"),
                                      ("hanga", "fail", "one-side hang: A timed out twice, B finished")):
                out, report = io.StringIO(), {}
                with contextlib.redirect_stdout(out):
                    got = compare_unit(eng, os.path.join(d, "tests"), "fake", unit, "x86_64", {}, {"VMMATE_NT": "0"},
                                       report)
                line = out.getvalue()
                assert got == want and words in line, (unit, got, line)
                assert line.startswith({"pass": "PASS", "fail": "FAIL", "intr": "INTR"}[want]), (unit, line)
                assert report["selftest"][f"fake:{unit} x86_64"]["verdict"] == want, report
        finally:
            if old is None:
                os.environ.pop("VMMATE_WINETEST_TIMEOUT")
            else:
                os.environ["VMMATE_WINETEST_TIMEOUT"] = old
    print("winetest selftest: OK (pass, crash, one-side crash, parent crash after a child summary, SIGKILL, timeout, one-side hang)")
    return 0


if __name__ == "__main__":
    sys.exit(_selftest() if sys.argv[1:] == ["--selftest"] else main(sys.argv[1:]))
