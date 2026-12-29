#!/usr/bin/env python3 -I
"""Wine conformance scoreboard (docs/designs/scoreboards.md): the whole Wine test suite (every dll
and program with tests, x86_64 and i386) on one engine and base, recorded per module, so work is
chosen by completeness instead of app symptoms and each own-runtime K-step is checked against an
unchanged suite.

  winetest-board.py run --engine E [--base B] [--arch x86_64,i386] [--jobs N] [--unit-timeout S]
                        [--modules m1,m2] [--off] [--display magic|null] [--d3d wine|vmmate] [--env K=V,..]
                        [--hang-dump] [--tests-dir DIR] [--out DIR] [--label L]
  winetest-board.py summary <board.json> [<previous.json>]   markdown summary (diff when given two)
  winetest-board.py check [--dir DIR]                         the cheap check.sh gate
  winetest-board.py todo <board.json> <logs dir> [--write]    todo successes of an older board, from its logs
  winetest-board.py offline <board.json> <logs dir> [--write] "offline by policy" units of an older board (sidecar)

run      Each module runs in a fresh environment cloned from the base (worker-parallel, --jobs, default 4:
         the shared machine's CPU budget); its units (from the module's testlist.c) run one by one as
         `wine C:\\<module>_test.exe <unit>` with a per-unit timeout (default 180 s; a timed-out unit's
         prefix is stopped with `wineserver -k`, its own prefix only; before that, <unit log>.hang.txt
         gets ps of the unit's process group and the log's last 200 lines; --hang-dump also has every
         emulated process print a thread dump into the log 5 s before the timeout, unitrun.threaddump_env).
         Recorded per module and unit:
         tests run, failures, todo, flaky, skipped, the failing checks (file:line), the todo successes
         ("succeeded inside todo": todo_ok and todo_ok_checks; Wine's summary counts them as failures,
         the board never as failing checks: the engine gives the answer expected of Windows), crashes (no
         summary line: the unit died) and timeouts. --off runs with the own-runtime families off
         (VMMATE_NT=0 VMMATE_NT_OBJ=0 VMMATE_NT_SYNC=0 VMMATE_NT_WAIT=0).
         Units run in the configuration vmmate ships by default: the headless display a `run`
         gets (winemagic: VMMATE_DISPLAY=magic with the environment's frame dir, when the engine
         has winemagic; else Wine's null driver, which has no window-capable OpenGL pixel format,
         so wined3d creates no device) and the default Direct3D (Wine's; --d3d vmmate tests
         VMMate's d3d9/d3d11/dxgi through the overrides `run` sets for them). GPU modules
         (GPU_MODULES) run one at a time under the host GPU lock after gpu-health.py; a GPU unit
         that times out is stopped with its prefix's wineserver -k when its process group is not stuck
         in the kernel (ps state U/D/E, sampled twice) and gpu-health.py passes; otherwise it is left
         running (hung), ~/.vmmate/locks/gpu-blocked is set when it is stuck or the GPU wedged (exit 2),
         and the remaining GPU modules are recorded as not run. The host's audio output is
         probed first (afplay at volume 0); a board made while it was broken records
         host.audio false and is never compared on its audio modules (AUDIO_MODULES).
         Writes docs/compat/winetest/<engine>[-off][-<env switch><value>...]-<date>.json and .md
         (diffed against the newest earlier board of the same engine and mode).
         Interruptions (scripts/unitrun.py): every unit log gets a start record and, when the unit
         ends, a done marker (exit status, summary, outcome). "Interrupted" is the runner's side only:
         no done marker (the runner died), or the runner got SIGTERM/SIGHUP/SIGINT (it then starts no
         new unit). A test process killed by any other signal (the wineserver's SIGKILL of a process
         that does not exit, macOS's code-signing or memory kills) is a crash. While units are
         interrupted no board is written (exit 3). Resume: the same command again, the same day: the
         logs dir (~/.vmmate/cache/winetest-board/<stem>-<run hash>) is keyed by a hash of the whole
         engine tree, its manifest env, the base, the home, the tests (dir and executables) and the
         options, so only the identical run is resumed; units with a done marker are kept. A runner
         pid file in the logs dir refuses a second runner on the same logs while the first lives.
         Start long runs detached so a lead-session restart does not kill them, e.g.
           nohup python3 -I -u scripts/winetest-board.py run --engine E > board.log 2>&1 &
           echo $! > board.pid
check    Validates every board's schema and fails when the newest board of the reference engine
         (docs/compat/winetest/reference.json: engine, mode, baseline file, flake allowance)
         regressed against that baseline: more failing checks in a module than the allowance, new
         crashes/timeouts, or far fewer tests run (a module that no longer creates its device skips
         almost everything without failing: 2026-10-16, d3d9 13,738 -> 15). Files only.

The test programs are Wine's own (LGPL; run as an oracle, never shipped): a Wine test build's
dlls/*/tests and programs/*/tests (--tests-dir, $VMMATE_WINETEST_BUILD, or $VMMATE_WINETESTS). On a native arm64
engine they run through the emulators (x86_64 through vmmate_x64.dll, i386 through WoW64).
"""
import concurrent.futures as cf
import datetime
import glob
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import compat  # noqa: E402
import unitrun  # noqa: E402

SCHEMA = 1
BOARDS = os.path.join(ROOT, "docs", "compat", "winetest")
OFF_ENV = {"VMMATE_NT": "0", "VMMATE_NT_OBJ": "0", "VMMATE_NT_SYNC": "0", "VMMATE_NT_WAIT": "0"}
# ("file.c:line:" then the elapsed time when WINETEST_TIME is set, which the runner does not do)
RX_FAIL = re.compile(r"^(?:[0-9a-f]{4}:)?\S*?(\w[\w.-]*\.c:\d+):(?:[\d.]+)? Test (?:failed|succeeded inside todo block): ")
RX_SUMMARY = re.compile(r"(\d+) tests executed \((\d+) marked as todo, (\d+) as flaky, (\d+) failures?\), (\d+) skipped")
RX_UNIT = re.compile(r'^\s*\{\s*"([^"]+)"\s*,\s*func_\w+\s*\}', re.M)
# Modules whose tests use the GPU (Direct3D, OpenGL, Vulkan, video renderers): serial, under the GPU lock.
GPU_MODULES = unitrun.GPU_MODULES
gpu_blocked, gpu_health_rc, proc_state, kernel_stuck, block, GpuLock = (
    unitrun.gpu_blocked, unitrun.gpu_health_rc, unitrun.proc_state, unitrun.kernel_stuck, unitrun.block,
    unitrun.GpuLock)
# Modules whose tests need the host's audio devices.
AUDIO_MODULES = {"dsound", "mmdevapi", "winmm", "sapi", "windows.media.speech", "dmime", "dmusic", "dmsynth",
                 "quartz", "xaudio2_7", "xaudio2_8", "xaudio2_9", "xactengine3_7", "msacm32", "mciqtz32"}
# Modules whose Wine tests create one of vmmate's media classes (crates/vmmate/src/media.rs CLASSES, the WM sync
# reader forwarder), by the test sources (2026-10-27): mf (transform.c: the H.264/AAC/WMA/WMV/colour
# converter/resampler/video processor MFTs; mf.c: sessions over the MP4 source), mfplat (CLSID_VideoProcessorMFT),
# mfreadwrite (the source reader's decoders), wmvcore (WMCreateSyncReader/WMCreateReader through the
# winegstreamer forwarder), quartz (avisplit.c, waveparser.c, mpegsplit.c, mpegvideo.c: CLSID_AviSplitter,
# CLSID_WAVEParser, CLSID_MPEG1Splitter, CLSID_CMpegVideoCodec). A module whose environment did not get the
# classes (media_off in its record) measured Wine's codecs and is never compared.
MEDIA_MODULES = {"mf", "mfplat", "mfreadwrite", "wmvcore", "quartz"}
MEDIA_OFF_MARKER = "media_off.txt"


def media_off_reason(env):
    """Why an env_create reply's environment has none of vmmate's media classes (None when it has them, or when
    the product would not install them either: a win32 environment). The reply's services.media is media.rs
    install()'s result: {"enabled", "classes", "copied", "wow64", "reason"}; enabled false with no reason is the
    VMMATE_MEDIA=0 switch (or every class in VMMATE_MEDIA_OFF)."""
    media = ((env.get("services") or {}).get("media")) if isinstance(env, dict) else None
    if not isinstance(media, dict) or media.get("enabled") is not False:
        return None
    reason = str(media.get("reason") or "switched off: VMMATE_MEDIA=0 or VMMATE_MEDIA_OFF=all")[:200]
    return None if reason == "not a win64 environment" else reason
# Far fewer tests than the baseline is a regression too: kept fraction, minimum absolute drop.
TESTS_KEPT, TESTS_DROP_MIN = 0.9, 100
LOCKS = os.path.expanduser("~/.vmmate/locks")
# What `run` sets for `d3d9: "vmmate"`, `d3d8`/`ddraw: "vmmate"` and `d3d11: "vmmate"` (runtime.rs D3d9 / D3d11).
VMMATE_D3D_OVERRIDES = "d3d9=n,b;d3d8=n,b;ddraw=n,b;d3d11,dxgi=n,b"
# "Test succeeded inside todo block": a check Wine marks todo_wine (upstream Wine fails it) passed here.
# Wine's summary counts it as a failure; the board counts it apart (todo_ok, todo_ok_checks per unit) and
# never as a failing check: the engine gives the answer the test expects of Windows.
RX_TODO_OK = re.compile(r"^(?:[0-9a-f]{4}:)?\S*?(\w[\w.-]*\.c:\d+):(?:[\d.]+)? Test succeeded inside todo block: ")
# A parent's "N failures in child process" adds the child's failures (todo successes included) to the
# parent's summary, while the child's own summary is in the same log: Wine's failure sum counts them twice.
RX_CHILD = re.compile(r"^(?:[0-9a-f]{4}:)?\S*?\w[\w.-]*\.c:\d+:(?:[\d.]+)? (\d+) failures in child process")
# Engine faults a unit log can show besides the test's own lines (2026-10-27):
# the wineserver's msync map failure (before engine patch 0177 an uninitialised mach_vm_map hint failed
# whole runs of sync-object creates with STATUS_NO_MEMORY) and a child process that could not start its first
# thread. A module's units share one environment and wineserver, so a fault shown in one unit's log can fail
# or hang the units after it (2026-10-26 board: ntoskrnl's 16 checks, reg import, kernel32 console's timeout).
# Recorded per unit (server_faults) and named next to a module's regressions; the gate itself is unchanged.
RX_SERVER_FAULT = re.compile(r"msync: error: (mapping shm page) \d+|wine client error:\d+: "
                             r"(init_first_thread failed with status [0-9a-f]+)")
MODULE_KEYS = ("units", "tests", "failures", "todo", "flaky", "skipped", "crashes", "timeouts", "seconds",
               "failing", "crashed_units", "timed_out_units")
block_verdict = unitrun.block_verdict


def tests_dir_default():
    d = os.environ.get("VMMATE_WINETEST_BUILD") or os.environ.get("VMMATE_WINETESTS")
    if d:
        return d
    sys.exit("no Wine test build found: set VMMATE_WINETEST_BUILD or pass --tests-dir")


def engine_app(e):
    if e.endswith(".app") or "/" in e:
        return os.path.abspath(os.path.expanduser(e))
    return os.path.expanduser(f"~/.vmmate/engines/{e}/Wine.app")


def discover(tests_dir, arch, only=None):
    """[(module, test exe, [units])] for one architecture."""
    out = []
    for kind in ("dlls", "programs"):
        for d in sorted(glob.glob(os.path.join(tests_dir, kind, "*", "tests"))):
            module = os.path.basename(os.path.dirname(d))
            if only and module not in only:
                continue
            exe_dir = os.path.join(d, f"{arch}-windows")
            exes = [e for e in glob.glob(os.path.join(exe_dir, "*_test-stripped.exe"))] or \
                [e for e in glob.glob(os.path.join(exe_dir, "*_test.exe"))]
            tl = os.path.join(d, "testlist.c")
            if not exes or not os.path.isfile(tl):
                continue
            units = RX_UNIT.findall(open(tl, errors="replace").read())
            if units:
                out.append((module, exes[0], units))
    return out


def host_audio_ok():
    """Whether the host can start audio output (afplay at volume 0: CoreAudio without Wine); None: no probe."""
    snd = "/System/Library/Sounds/Tink.aiff"
    if not os.path.isfile(snd) or not shutil.which("afplay"):
        return None
    try:
        return subprocess.run(["afplay", "-v", "0", "-t", "0.05", snd], capture_output=True,
                              timeout=30).returncode == 0
    except subprocess.TimeoutExpired:
        return False


def run_unit(wine, server, run_env, drive_c, prefix, exe, unit, timeout, log_dir, tag, gpu=False):
    log = os.path.join(log_dir, f"{tag}-{unit}.log")
    t0 = time.monotonic()
    unitrun.start(log, unit=unit, prefix=prefix)
    with open(log, "w") as fh:
        # its own session: a Ctrl-C or a test signalling its own process group never reaches the runner,
        # and the runner's stop (unitrun.stopping) is the only "interrupted"
        p = subprocess.Popen([wine, f"C:\\{exe}", unit], env=unitrun.no_mic_env(run_env, tag, unit), cwd=drive_c, stdout=fh,
                             stderr=subprocess.STDOUT, start_new_session=True)
        # a stop signal ends the unit at once (interrupted: no done marker, run on resume), stopped the
        # way a timed-out one is
        rc = unitrun.wait_unit(p, timeout)
        if rc in ("timeout", "stopped"):
            why = f"still running after {timeout} s" if rc == "timeout" else "the runner was told to stop"
            unitrun.capture_hang(log, p.pid, f"{tag} {unit}: {why}", prefix)
            # A GPU unit is stopped like any other (its prefix's wineserver -k) only when its process group
            # is not stuck in the kernel (sampled twice) and gpu-health.py with the probe passes: killing a
            # process stuck in a GPU wait (U or E state) wedges IOKit client teardown. Otherwise it is left
            # running (hung), the module stops, no GPU module starts any more in this run, and GPU work is
            # blocked host-wide when the group is kernel-stuck or gpu-health.py reports a wedge (exit 2;
            # exit 3, the probe could not run, leaves the unit running without blocking the host).
            if gpu and not unitrun.gpu_unit_free(p.pid, prefix):
                return gpu_hung(log, p, tag, unit, prefix, timeout, t0, rc)
            try:
                subprocess.run([server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
                p.wait(timeout=60)
            except subprocess.TimeoutExpired:
                if gpu:  # -k did not end it: left as hung
                    return gpu_hung(log, p, tag, unit, prefix, timeout, t0, rc)
    text = open(log, errors="replace").read()
    summ = [tuple(map(int, m)) for m in RX_SUMMARY.findall(text)]
    fails = sorted({m.group(1) for ln in text.splitlines() if (m := RX_FAIL.match(ln.strip()))
                    and "Test failed" in ln})
    off = unitrun.offline_evidence(tag, unit, text)  # needs the internet and shows the failed access
    return unitrun.done(log, {"rc": rc, "summary": summ, "fails": fails, "s": round(time.monotonic() - t0, 2),
                              **extras_of(text),
                              **({"offline": off, "offline_site": unitrun.last_site(text)} if off else {})})


def extras_of(text):
    """What a unit log says beyond Wine's summaries: its todo successes ("succeeded inside todo" lines
    and their distinct checks), the child-process failures its parents added to their summaries, and
    the engine faults it shows (server_faults, only when there are any: RX_SERVER_FAULT)."""
    hits, child, last, faults = [], 0, None, []
    for ln in text.splitlines():
        ln = ln.strip()
        if (m := RX_SERVER_FAULT.search(ln)) and len(faults) < 5:
            f = m.group(1) or m.group(2)
            if f not in faults:
                faults.append(f)
        if m := RX_TODO_OK.match(ln):
            hits.append(m.group(1))
        elif m := RX_CHILD.match(ln):
            # a repeat only when the child's own summary (the latest one) reported these failures: some
            # tests print the line themselves for children that write no summary (kernel32 loader)
            if last is not None and last == int(m.group(1)):
                child += last
            last = None
        elif m := RX_SUMMARY.search(ln):
            last = int(m.group(4))
    out = {"todo_ok": len(hits), "todo_ok_checks": sorted(set(hits)), "child_failures": child}
    if faults:
        out["server_faults"] = faults
    return out


def gpu_hung(log, p, tag, unit, prefix, timeout, t0, why="timeout"):
    """A GPU unit that timed out (`why` "timeout") or was stopped by the runner ("stopped") and may be
    in a GPU wait: left running, recorded hung (with why); GPU work blocked host-wide when its group is
    stuck in the kernel or gpu-health.py reports a wedge."""
    when = f"after {timeout} s" if why == "timeout" else "after the runner was told to stop"
    verdict = block_verdict(p.pid, prefix)  # repeated samples, or a health wedge
    if verdict:
        block(f"winetest-board: {tag} {unit} (wine pid {p.pid}, prefix {prefix}) still running {when}: "
              f"{verdict}; not killed")
    # a stopped one is interrupted (no done marker: a later run, after a reboot, runs it again);
    # still hung for this run (its environment is left alone, no further GPU module)
    return unitrun.done(log, {"rc": why, "summary": [], "fails": [], "s": round(time.monotonic() - t0, 2),
                              "hung": True, "why": why,
                              "outcome": "interrupted" if why == "stopped" else "hung"})


def add_unit(rec, unit, r):
    """Fold one unit's record (fresh or from its done marker) into its module's record."""
    rec["seconds"] += r["s"]
    kind = r.get("outcome") or unitrun.outcome(r["rc"], r["summary"])
    if kind == "interrupted":
        rec.setdefault("interrupted_units", []).append(unit)
        return
    if kind in ("timeout", "crash") and r.get("offline"):
        # offline by policy (unitrun.EGRESS_EVIDENCE): the unit needs the internet, which the test runs deny,
        # and its log shows the failed access; recorded by name, not a crash or timeout of the engine
        rec.setdefault("offline_units", {})[unit] = {"outcome": kind, "evidence": r["offline"],
                                                     "site": r.get("offline_site")}
    elif kind in ("timeout", "hung"):
        rec["timeouts"] += 1
        rec["timed_out_units"].append(unit)
    elif kind == "crash":
        rec["crashes"] += 1
        rec["crashed_units"].append(unit)
    if r.get("server_faults"):
        rec.setdefault("server_faults", {})[unit] = r["server_faults"]
    for t, todo, flaky, f, sk in r["summary"]:
        rec["tests"] += t
        rec["todo"] += todo
        rec["flaky"] += flaky
        rec["failures"] += f
        rec["skipped"] += sk
    rec.setdefault("unit_tests", {})[unit] = sum(x[0] for x in r["summary"])
    if r["fails"]:
        rec["failing"][unit] = r["fails"][:200]
    # todo successes and child-process failures: part of `failures` only through a summary line, so a
    # unit without one (crash, timeout) keeps its todo lines apart (todo_ok_nosummary)
    rec.setdefault("todo_ok", 0)
    rec.setdefault("todo_ok_checks", {})
    if r["summary"]:
        rec["todo_ok"] += r.get("todo_ok", 0)
        rec["child_failures"] = rec.get("child_failures", 0) + r.get("child_failures", 0)
        if r.get("todo_ok_checks"):
            rec["todo_ok_checks"][unit] = r["todo_ok_checks"][:200]
    elif r.get("todo_ok"):
        rec["todo_ok_nosummary"] = rec.get("todo_ok_nosummary", 0) + r["todo_ok"]


def interrupt_rest(rec, units):
    """The runner was told to stop: the units not run are interrupted (missing, run on resume)."""
    rec.setdefault("interrupted_units", []).extend(units)


# one controller call is bounded (compat.Session raises SessionError: the module becomes a runner error)
MCP_TIMEOUT = int(os.environ.get("VMMATE_WINETEST_MCP_TIMEOUT", "600"))


class Board:
    def __init__(self, a):
        self.a = a
        self.app = engine_app(a["engine"])
        man = json.load(open(os.path.join(self.app, "Contents/Resources/vmmate-engine.json")))
        self.engine = os.path.basename(os.path.dirname(self.app))
        self.arm64 = man.get("arch") == "arm64"
        self.engine_env = dict(man.get("env", {}))
        self.wine = os.path.join(self.app, "Contents/Resources/wine/bin/wine")
        unitrun.no_lan(self.wine)  # never the Mac's local network (no privacy prompt)
        self.server = os.path.join(self.app, "Contents/Resources/wine/bin/wineserver")
        self.lock = threading.Lock()
        self.gpu_serial = threading.Lock()
        self.gpu_stop = None
        self.gpu_env = None  # (env, prefix) shared by this run's GPU modules
        self.done = 0
        res = os.path.join(self.app, "Contents/Resources/wine/lib/wine")
        has_winemagic = any(os.path.isfile(os.path.join(res, d, "winemagic.so"))
                            for d in ("aarch64-unix", "x86_64-unix"))
        # what `run` gives a headless app (runtime.rs Display::apply): winemagic when the engine has it
        self.display = a.get("display") or ("magic" if has_winemagic else "null")

    def display_env(self, prefix):
        if self.display == "magic":
            frames = os.path.join(prefix, "frames")
            os.makedirs(frames, exist_ok=True)
            return {"VMMATE_DISPLAY": "magic", "VMMATE_FRAMES": frames, "VMMATE_BOOT_DESKTOP": "1"}
        return {"VMMATE_DISPLAY": "null"}

    def module(self, arch, module, exe_path, units):
        """One module in a fresh environment; GPU modules one at a time under the host GPU lock."""
        if not GPU_MODULES.match(module):
            return self.module_run(arch, module, exe_path, units, False)
        try:
            return self.gpu_module(arch, module, exe_path, units)
        except (unitrun.Stopped, unitrun.LockBusy) as e:  # LockBusy: LK_MAX_WAIT / LK_DEADLINE reached
            if isinstance(e, unitrun.LockBusy):
                self.gpu_stop = "gpu-tests lock busy"  # later GPU modules would each wait as long again
            # told to stop while waiting for the gpu-tests lock: nothing ran (interrupted, run on resume)
            rec = {k: 0 for k in MODULE_KEYS[:9]}
            rec.update(units=len(units), failing={}, crashed_units=[], timed_out_units=[])
            interrupt_rest(rec, list(units))
            return self.finish(arch, module, rec, " (runner stopping)")

    def gpu_module(self, arch, module, exe_path, units):
        with self.gpu_serial, GpuLock() as lk:
            hrc = 0 if (self.gpu_stop or gpu_blocked()) else gpu_health_rc(cached=True)
            why = self.gpu_stop or gpu_blocked() or (None if hrc == 0 else
                                                     "gpu-health.py: wedged" if hrc == 2 else
                                                     f"gpu-health.py could not check the GPU (exit {hrc})")
            if why:
                self.gpu_stop = why
                rec = {k: 0 for k in MODULE_KEYS[:9]}
                rec.update(units=len(units), failing={}, crashed_units=[], timed_out_units=[],
                           not_run=f"GPU: {why}"[:300])
                print(f"[{time.strftime('%H:%M:%S')}] {arch} {module}: not run ({why})", flush=True)
                return rec
            return self.module_run(arch, module, exe_path, units, True, lk.env())

    def module_run(self, arch, module, exe_path, units, gpu, lock_env=None):
        """Every unit not yet done (a done marker in the logs: a resumed board keeps it) in a fresh
        environment, then the environment is destroyed."""
        rec = {k: 0 for k in MODULE_KEYS[:9]}
        rec.update(units=len(units), failing={}, crashed_units=[], timed_out_units=[])
        log_dir = os.path.join(self.a["logs"], arch, module)
        os.makedirs(log_dir, exist_ok=True)
        os.environ["VMMATE_WINE_APP"] = self.app
        # an earlier runner of this run died with this module's environment up: before anything else,
        # stop what still runs in it (orphaned tests in their own sessions, its wineserver) and destroy
        # it, unless it was left hung on the GPU in this boot (unitrun.reclaim_env)
        envrec = os.path.join(log_dir, "env.json")
        held = [os.path.join(log_dir, f) for f in sorted(os.listdir(log_dir))
                if f == "env.json" or (f.startswith("env-") and f.endswith(".json"))]
        hung_here = False
        if held:
            s0 = compat.Session("openwine", os.path.join(self.a["logs"], f"mcp-{arch}-{module}.err"), timeout=MCP_TIMEOUT,
                               stop=unitrun.stopping)
            try:
                for path in held:
                    state = unitrun.reclaim_env(path, self.server, s0)
                    if state in ("reclaimed", "none"):
                        continue
                    if state != "gpu_kept":
                        print(f"[{time.strftime('%H:%M:%S')}] {arch} {module}: earlier environment "
                              f"{os.path.basename(path)} {state}", flush=True)
                    hung_here |= state == "hung"
                    if path == envrec:  # keep it, out of the way of this run's record
                        try:
                            env_id = re.sub(r"[^0-9A-Za-z_-]", "", str(json.load(open(path)).get("env") or ""))
                            os.replace(path, os.path.join(log_dir, f"env-{env_id or int(time.time())}.json"))
                        except (OSError, ValueError, AttributeError):
                            pass
            finally:
                s0.close()
        if hung_here:
            # a dead runner's GPU process may be stuck in the kernel: no GPU module starts in this run
            self.gpu_stop = self.gpu_stop or f"an earlier run's environment of {arch} {module} is hung in this boot"
        if hung_here and gpu:
            # an environment of this module was left with a GPU unit in flight in this boot: no more GPU
            # work for it until a reboot (the board's GPU rule)
            rec.update(not_run="GPU: an earlier run's environment is still hung in this boot")
            return self.finish(arch, module, rec, " (not run)")
        kept = {u: r for u in units if (r := unitrun.load_done(os.path.join(log_dir, f"{module}-{u}.log")))}
        for u, r in kept.items():  # done markers from before todo successes were counted: from the log
            if "todo_ok" not in r or (f"{module}|{u}" in unitrun.EGRESS_UNITS and "offline" not in r):
                try:
                    text = open(os.path.join(log_dir, f"{module}-{u}.log"), errors="replace").read()
                except OSError:
                    continue
                if "todo_ok" not in r:
                    r.update(extras_of(text))
                if off := unitrun.offline_evidence(module, u, text):
                    r["offline"] = off
                    r["offline_site"] = unitrun.last_site(text)
        if unitrun.stopping() and len(kept) < len(units):
            for u in kept:
                add_unit(rec, u, kept[u])
            interrupt_rest(rec, [u for u in units if u not in kept])
            return self.finish(arch, module, rec, " (runner stopping)")
        if len(kept) == len(units):
            for u in units:
                add_unit(rec, u, kept[u])
            return self.finish(arch, module, rec, " (resumed)")
        # GPU modules share one environment per run (they run one at a time); it is never stopped or
        # destroyed in this boot, so at most GPU_ENV_CAP runs per boot may keep one
        if gpu and self.gpu_env is None and unitrun.gpu_envs_this_boot() >= unitrun.GPU_ENV_CAP:
            self.gpu_stop = self.gpu_stop or (f"{unitrun.GPU_ENV_CAP} GPU environments are kept in this boot; "
                                              f"GPU modules run again after a reboot reclaims them")
            rec.update(not_run=f"GPU: {self.gpu_stop}")
            return self.finish(arch, module, rec, " (not run)")
        s = compat.Session("openwine", os.path.join(self.a["logs"], f"mcp-{arch}-{module}.err"), timeout=MCP_TIMEOUT,
                               stop=unitrun.stopping)
        hung = inflight = False
        if gpu and self.gpu_env is not None:
            env, prefix = self.gpu_env
        else:
            try:
                ok, env, _ = s.call("env_create", base=self.a["base"])
            except compat.SessionError as e:
                # the controller stopped answering, or the runner is stopping: nothing ran
                s.close()
                if unitrun.stopping():
                    interrupt_rest(rec, [u for u in units if u not in kept])
                    return self.finish(arch, module, rec, " (runner stopping)")
                rec.update(not_run=f"controller: {e}"[:300])
                return self.finish(arch, module, rec, " (not run)")
            if not ok:
                # no environment: nothing ran (the engine's units did not crash)
                s.close()
                err = (env.get("error") or {}) if isinstance(env, dict) else {}
                rec.update(not_run=f"env_create failed: {err.get('kind', '')} {err.get('message', '')}".strip()[:300])
                return self.finish(arch, module, rec, " (not run)")
            prefix = os.path.realpath(env["dir"])
            if env.get("services_fallback") and not getattr(self, "_fallback_said", False):
                # board-fix5: a board on Wine's services instead of the product's rust profile measures nsiproxy,
                # not vmmate-svchost (network modules differ); said once per run
                self._fallback_said = True
                print(f"[{time.strftime('%H:%M:%S')}] WARNING services fell back to lean: {env['services_fallback']}", flush=True)
            if gpu:
                self.gpu_env = (env, prefix)
        if module in MEDIA_MODULES:
            # per environment (a GPU module's shared one included): did this module's environment get vmmate's
            # media classes? Recorded in the module's record and in a marker beside its logs, so a resumed
            # module keeps it (finish)
            why = media_off_reason(env)
            off = media_marker_update(log_dir, why, bool(kept))
            if off:
                rec["media_off"] = off
            if why and not getattr(self, "_media_said", False):
                self._media_said = True
                print(f"[{time.strftime('%H:%M:%S')}] WARNING vmmate media classes not installed in {arch} "
                      f"{module}'s environment ({why}): its media modules are recorded media_off", flush=True)
        if gpu:
            envrec = os.path.join(self.a["logs"], "env-gpu.json")
            # a resumed run makes a new GPU environment: the dead runner's one keeps its record (renamed,
            # still counted against the cap and reclaimed after a reboot) instead of being overwritten
            try:
                old = re.sub(r"[^0-9A-Za-z_-]", "", str(json.load(open(envrec)).get("env") or ""))
                if old and old != env["env"]:
                    os.replace(envrec, os.path.join(self.a["logs"], f"env-gpu-{old}.json"))
            except (OSError, ValueError, AttributeError):
                pass
            unitrun.record_env(envrec, env["env"], prefix, gpu=True, server=self.server)
        else:
            unitrun.record_env(envrec, env["env"], prefix, server=self.server)
        drive_c = os.path.join(prefix, "drive_c")
        exe = f"{module}_test_{arch}.exe"
        try:
            shutil.copy(exe_path, os.path.join(drive_c, exe))
            run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1",
                       # this run is outside the sandbox: never load guest-written host code (security review
                       # 2026-10-18, V1); a run may set VMMATE_X86_TC again in its own env
                       "VMMATE_X86_TC": "0",
                       "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **unitrun.product_env(prefix), **self.engine_env,
                       **self.display_env(prefix), **(OFF_ENV if self.a["off"] else {}), **self.a["env"],
                       **(lock_env or {})}  # a GPU unit: the lock token (unitrun.GpuLock.env)
            if self.a["d3d"] == "vmmate":
                cur = run_env.get("WINEDLLOVERRIDES")
                run_env["WINEDLLOVERRIDES"] = f"{cur};{VMMATE_D3D_OVERRIDES}" if cur else VMMATE_D3D_OVERRIDES
            for k, unit in enumerate(units):
                if unit in kept:
                    add_unit(rec, unit, kept[unit])
                    continue
                if unitrun.stopping():
                    interrupt_rest(rec, [u for u in units[k:] if u not in kept])
                    for u in units[k:]:
                        if u in kept:
                            add_unit(rec, u, kept[u])
                    break
                if gpu:  # in flight: a dead runner's GPU env is left alone in this boot
                    unitrun.record_env(envrec, env["env"], prefix, gpu=True, server=self.server)
                    inflight = True
                r = run_unit(self.wine, self.server, run_env, drive_c, prefix, exe, unit, self.a["unit_timeout"],
                             log_dir, module, gpu)
                add_unit(rec, unit, r)
                if gpu and not r.get("hung"):
                    # still gpu: a GPU environment is never stopped in this boot, between units too
                    unitrun.record_env(envrec, env["env"], prefix, gpu=True, server=self.server)
                    inflight = False
                if r.get("hung"):
                    unitrun.record_env(envrec, env["env"], prefix, hung=True, gpu=True, server=self.server)
                    # left running (GPU wait): no further unit, no wineserver -k, no env_destroy
                    hung = True
                    self.gpu_stop = f"{arch} {module} {unit} hung"
                    break
            if not hung and not gpu:
                subprocess.run([self.server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
        finally:
            # A GPU module's environment is never stopped or destroyed in this boot: it stays, recorded
            # gpu with the boot id, until a later run after a reboot reclaims it.
            if gpu and not hung:
                unitrun.record_env(envrec, env["env"], prefix, gpu=True, server=self.server)
            if not hung and not inflight and not gpu:
                try:
                    res = s.cleanup_call("env_destroy", env=env["env"])
                except compat.SessionError:
                    res = (False,)  # record kept: a later run reclaims the environment
                if res[0]:
                    try:
                        os.remove(envrec)
                    except FileNotFoundError:
                        pass
            s.close()
        return self.finish(arch, module, rec, f" ({len(kept)} units resumed)" if kept else "")

    def finish(self, arch, module, rec, note):
        rec["seconds"] = round(rec["seconds"], 1)
        if module in MEDIA_MODULES and "media_off" not in rec:
            # a module resumed from done markers: its environment's media state from the marker run() wrote
            try:
                rec["media_off"] = open(os.path.join(self.a["logs"], arch, module, MEDIA_OFF_MARKER)).read().strip()
            except OSError:
                pass
        intr = rec.get("interrupted_units") or []
        with self.lock:
            self.done += 1
            print(f"[{time.strftime('%H:%M:%S')}] {self.done} {arch} {module}: {rec['tests']} tests, "
                  f"{rec['failures']} failures, {rec['crashes']} crashes, {rec['timeouts']} timeouts"
                  + (f", {len(intr)} interrupted" if intr else "") + f", {rec['seconds']} s{note}", flush=True)
        return rec

    def reclaim_all(self):
        """Leftover environments of dead runners in any board's logs (env.json, env-*.json): reclaimed,
        or, when one is hung on the GPU in this boot, no GPU module starts in this run."""
        recs = unitrun.env_records()
        if not recs:
            return
        os.environ["VMMATE_WINE_APP"] = self.app
        s0 = compat.Session("openwine", os.path.join(self.a["logs"], "mcp-reclaim.err"))
        try:
            for path in recs:
                state = unitrun.reclaim_env(path, self.server, s0)
                if state not in ("reclaimed", "none", "busy", "gpu_kept"):
                    print(f"earlier environment {path}: {state}", flush=True)
                if state == "hung":
                    self.gpu_stop = self.gpu_stop or f"an earlier run's GPU environment is hung in this boot ({path})"
        finally:
            s0.close()

    def run(self):
        self.reclaim_all()
        tests_dir = self.a["tests_dir"]
        work = [(arch, m, e, u) for arch in self.a["archs"] for m, e, u in discover(tests_dir, arch, self.a["modules"])]
        audio = host_audio_ok()
        print(f"{self.engine}: {len(work)} modules x arch, base {self.a['base']}, jobs {self.a['jobs']}, "
              f"mode {'off' if self.a['off'] else 'on'}, display {self.display}, d3d {self.a['d3d']}, "
              f"host audio {'ok' if audio else audio}", flush=True)
        if audio is False:
            print("warning: the host cannot start audio output (afplay fails): audio modules are recorded but "
                  "never compared", flush=True)
        modules = {}
        t0 = time.monotonic()
        with cf.ThreadPoolExecutor(self.a["jobs"]) as ex:
            futs = {ex.submit(self.module, *w): w for w in work}
            for f in cf.as_completed(futs):
                arch, m = futs[f][0], futs[f][1]
                try:
                    modules[f"{m}:{arch}"] = f.result()
                except Exception as e:  # noqa: BLE001
                    modules[f"{m}:{arch}"] = {**{k: 0 for k in MODULE_KEYS[:9]}, "units": len(futs[f][3]),
                                              "crashes": len(futs[f][3]), "failing": {},
                                              "crashed_units": [f"<runner error: {e!r}"[:200] + ">"],
                                              "timed_out_units": []}
        ids = {}
        res = os.path.join(self.app, "Contents/Resources/wine")
        for rel in ("bin/wineserver", "lib/wine/x86_64-unix/ntdll.so", "lib/wine/aarch64-unix/ntdll.so"):
            p = os.path.join(res, rel)
            if os.path.isfile(p):
                ids[rel] = compat.sha256_file(p)[:16]
        head = subprocess.run(["git", "-C", ROOT, "rev-parse", "--short", "HEAD"], capture_output=True,
                              text=True).stdout.strip()
        for rec in modules.values():  # records no unit was folded into (runner errors, GPU modules not run)
            rec.setdefault("todo_ok", 0)
            rec.setdefault("todo_ok_checks", {})
        return {
            "schema": SCHEMA, "engine": self.engine, "engine_ids": ids, "base": self.a["base"],
            "display": self.display, "d3d": self.a["d3d"],
            # the loopback namespace and virtual adapter the units ran with (unitrun.product_env):
            # a board without the namespace measures a different socket stack
            # (the effective values: the run's own env, --env, overrides product_env as in module_run)
            "netns": {**unitrun.product_env(), **self.a["env"]}.get("VMMATE_NETNS"),
            "virtual_adapter": {**unitrun.product_env(), **self.a["env"]}.get("VMMATE_VIRTUAL_ADAPTER", "1"),
            "host": {"audio": audio, "gpu_blocked": gpu_blocked()},
            "controller": {"tree": head, "vmmate": compat.sha256_file(compat.VMM)[:16]},
            "mode": "off" if self.a["off"] else "on", "off_env": OFF_ENV if self.a["off"] else {},
            "archs": self.a["archs"], "date": datetime.date.today().isoformat(),
            "started": time.strftime("%Y-%m-%d %H:%M:%S"), "wall_s": round(time.monotonic() - t0, 1),
            "unit_timeout_s": self.a["unit_timeout"], "jobs": self.a["jobs"], "label": self.a["label"], "extra_env": self.a["env"],
            "tests_dir": tests_dir, "modules": dict(sorted(modules.items())), "totals": totals(modules),
            "todo_ok_counted": True, "offline_classified": True,
        }


# totals a board has only once it counts todo successes (todo_ok_counted)
TODO_KEYS = ("todo_ok", "todo_ok_checks", "todo_ok_nosummary", "child_failures")
# totals a board has only once it classifies "offline by policy" units (offline_classified): crashes and
# timeouts of unitrun.EGRESS_UNITS whose logs show the failed internet access, kept out of crashes/timeouts
OFFLINE_KEYS = ("offline_crashes", "offline_timeouts")


def totals(modules):
    """Board totals. `todo_ok` / `todo_ok_checks` (succeeded-inside-todo lines and distinct checks) are
    part of `failures` (Wine's summary counts them) and never of `failing_checks`; boards made before
    they were counted have neither key in their totals (validate compares the keys a board has)."""
    t = {k: 0 for k in ("modules", "units", "tests", "failures", "todo", "flaky", "skipped", "crashes", "timeouts")}
    t["failing_checks"] = 0
    t["modules_clean"] = 0
    for k in TODO_KEYS + OFFLINE_KEYS:
        t[k] = 0
    for rec in modules.values():
        for o in (rec.get("offline_units") or {}).values():
            t["offline_crashes" if o["outcome"] == "crash" else "offline_timeouts"] += 1
        t["modules"] += 1
        for k in ("units", "tests", "failures", "todo", "flaky", "skipped", "crashes", "timeouts"):
            t[k] += rec[k]
        n = sum(len(v) for v in rec["failing"].values())
        t["failing_checks"] += n
        t["modules_clean"] += not n and not rec["crashes"] and not rec["timeouts"]
        t["todo_ok"] += rec.get("todo_ok", 0)
        t["todo_ok_checks"] += sum(len(v) for v in (rec.get("todo_ok_checks") or {}).values())
        t["todo_ok_nosummary"] += rec.get("todo_ok_nosummary", 0)
        t["child_failures"] += rec.get("child_failures", 0)
    return t


def real_failures(rec_or_totals):
    """Wine's failure sum without the todo successes in it and without the child-process failures a
    parent's summary repeats (the child's own summary is in the log too)."""
    r = rec_or_totals
    return max(0, r["failures"] - r.get("child_failures", 0) - r.get("todo_ok", 0))


def validate(board):
    """Schema errors of one board (empty when valid)."""
    errs = []
    for k in ("schema", "engine", "base", "mode", "archs", "date", "modules", "totals"):
        if k not in board:
            errs.append(f"missing {k}")
    if board.get("schema") != SCHEMA:
        errs.append(f"schema {board.get('schema')} != {SCHEMA}")
    if board.get("mode") not in ("on", "off"):
        errs.append(f"mode {board.get('mode')!r}")
    for name, rec in (board.get("modules") or {}).items():
        if not re.fullmatch(r"[\w.+-]+:(x86_64|i386|aarch64)", name):
            errs.append(f"module key {name!r}")
        for k in MODULE_KEYS:
            if k not in rec:
                errs.append(f"{name}: missing {k}")
        if errs:
            break
    if not errs:
        calc = totals(board["modules"])
        if board.get("todo_ok_counted"):
            # a board that counts todo successes records them per module
            for name, rec in board["modules"].items():
                if "todo_ok" not in rec or "todo_ok_checks" not in rec:
                    errs.append(f"{name}: missing todo_ok")
                    break
        else:
            calc = {k: v for k, v in calc.items() if k not in TODO_KEYS}
        if not board.get("offline_classified"):
            calc = {k: v for k, v in calc.items() if k not in OFFLINE_KEYS}
        if not errs and calc != board["totals"]:
            errs.append("totals do not match the modules")
        for name, rec in board["modules"].items():
            for unit, o in (rec.get("offline_units") or {}).items():
                errs += [f"{name}|{unit}: {e}" for e in offline_errors(name, unit, o)]
                if not board.get("offline_classified"):
                    errs.append(f"{name}|{unit}: offline_units on a board that does not classify them")
                if unit in rec["crashed_units"] or unit in rec["timed_out_units"]:
                    errs.append(f"{name}|{unit}: both offline and a crash or timeout")
    return errs


def offline_errors(name, unit, o):
    """Why an "offline by policy" record of unit `unit` of module `name` ("module:arch") is not one: the unit
    must be in unitrun.EGRESS_UNITS, a crash or timeout, and carry the log line its pattern requires."""
    mod = name.rsplit(":", 1)[0]
    if f"{mod}|{unit}" not in unitrun.EGRESS_UNITS:
        return ["not a unit that needs the internet (unitrun.EGRESS_UNITS)"]
    if not isinstance(o, dict) or o.get("outcome") not in ("crash", "timeout"):
        return [f"outcome {o.get('outcome') if isinstance(o, dict) else o!r}"]
    if unitrun.offline_evidence(mod, unit, str(o.get("evidence") or "")) is None:
        return [f"evidence {str(o.get('evidence'))[:80]!r} does not show the failed internet access"]
    return []


def sidecar_path(path):
    """The "offline by policy" classification of a board written before boards recorded it:
    <stem>.offline.json next to <stem>.json (`winetest-board.py offline`); the board file is never rewritten."""
    return path[:-len(".json")] + ".offline.json"


def sidecar_errors(board, path, side):
    errs = []
    if side.get("board") != os.path.basename(path) or side.get("started") != board.get("started"):
        errs.append(f"{os.path.basename(sidecar_path(path))}: made for {side.get('board')} {side.get('started')}")
    if board.get("offline_classified"):
        errs.append(f"{os.path.basename(sidecar_path(path))}: the board classifies offline units itself")
    for key, o in (side.get("units") or {}).items():
        name, _, unit = key.partition("|")
        rec = board["modules"].get(name)
        if rec is None or unit not in set(rec["crashed_units"]) | set(rec["timed_out_units"]):
            errs.append(f"{key}: not a crashed or timed-out unit of the board")
            continue
        want = "crash" if unit in rec["crashed_units"] else "timeout"
        if isinstance(o, dict) and o.get("outcome") != want:
            errs.append(f"{key}: outcome {o.get('outcome')} but the board has a {want}")
        errs += [f"{key}: {e}" for e in offline_errors(name, unit, o)]
    return errs


def with_offline(board, side):
    """A copy of an older board as if it had classified its offline units (sidecar `side`): those units move
    from crashed_units/timed_out_units to offline_units and the totals are recomputed. In memory only."""
    import copy
    b = copy.deepcopy(board)
    for key, o in (side.get("units") or {}).items():
        name, _, unit = key.partition("|")
        rec = b["modules"][name]
        k, n = ("crashed_units", "crashes") if o["outcome"] == "crash" else ("timed_out_units", "timeouts")
        rec[k].remove(unit)
        rec[n] -= 1
        rec.setdefault("offline_units", {})[unit] = {"outcome": o["outcome"], "evidence": o["evidence"],
                                                     "site": o.get("site")}
    b["offline_classified"] = "sidecar"
    b["totals"] = totals(b["modules"])
    if not board.get("todo_ok_counted"):
        b["totals"] = {k: v for k, v in b["totals"].items() if k not in TODO_KEYS}
    return b


def with_sidecar(board, path):
    """`board` (read from `path`) with its "offline by policy" sidecar applied when it has a valid one; an
    invalid sidecar is reported on stderr and ignored (check fails on it)."""
    if not os.path.isfile(sidecar_path(path)):
        return board
    side = json.load(open(sidecar_path(path)))
    errs = sidecar_errors(board, path, side)
    if errs:
        print(f"warning: {os.path.basename(sidecar_path(path))} ignored: {errs[:3]}", file=sys.stderr)
        return board
    return with_offline(board, side)


def boards(d, engine=None, mode=None, raw=False):
    """[(path, board)] oldest first by (date, started). A board with an "offline by policy" sidecar
    (sidecar_path) comes with it applied (with_offline) unless `raw`."""
    out = []
    for p in glob.glob(os.path.join(d, "*.json")):
        if os.path.basename(p) == "reference.json" or p.endswith(".offline.json"):
            continue
        b = json.load(open(p))
        if not raw:
            b = with_sidecar(b, p)
        if (engine is None or b.get("engine") == engine) and (mode is None or b.get("mode") == mode):
            out.append((p, b))
    return sorted(out, key=lambda x: (x[1].get("date", ""), x[1].get("started", "")))


def config(board):
    """What a board measured besides engine and mode: (display, Direct3D, extra env, namespace, virtual
    adapter). Boards without "display" (the first ones, 2026-10-16) ran on Wine's null driver. Boards without
    "netns"/"virtual_adapter" (every board before the runners recorded them, 2026-10-19 vnet merge, up to and
    including -2026-10-19-4) read as "mixed", the documented default: not an error, and comparable with each
    other, but never with a board that records them. Early ones ran their test processes without the
    namespace while the controller's wineserver had it; later ones ran with unitrun.product_env's
    VMMATE_NETNS=1 and no virtual adapter (reference.json's note says which), which the board itself cannot
    prove, so the first recorded board needs a new baseline of its own configuration."""
    return (board.get("display", "null"), board.get("d3d", "wine"), json.dumps(board.get("extra_env") or {}, sort_keys=True),
            board.get("netns", "mixed"), board.get("virtual_adapter", "mixed"))


def failing_set(rec, skip=()):
    return {f"{u}|{c}" for u, cs in rec["failing"].items() if u not in skip for c in cs}


def media_marker_update(log_dir, why, kept_any):
    """The module's media_off after this run's environment (`why`: media_off_reason, None when it has the classes),
    kept in the marker beside its logs. A module is media_off when any of its recorded units ran without the
    classes: a media-off environment writes the marker; a media-on one removes it only when no unit of an
    earlier run is kept (`kept_any`), since a kept unit may come from the media-off run that wrote it."""
    marker = os.path.join(log_dir, MEDIA_OFF_MARKER)
    try:
        before = open(marker).read().strip()
    except OSError:
        before = None
    if why:
        off = why if not before or before == why else f"{why}; earlier run: {before}"[:300]
        open(marker, "w").write(off + "\n")
        return off
    if before and kept_any:
        return f"units kept from an earlier run: {before}"[:300]
    if before:
        os.remove(marker)
    return None


def crash_sites_of(ref):
    """reference.json offline_crash_sites ({"module[:arch]|unit": [[site, ...], ...], "note": ...}) as
    {key: [set of sites]}: each list is one window of last lines an offline unit's crash moves between."""
    return {k: [set(w) for w in ws] for k, ws in (ref.get("offline_crash_sites") or {}).items() if "|" in k}


def media_off_modules(board):
    """["module:arch (reason)"] of a board's modules whose environments had none of vmmate's media classes."""
    return sorted(f"{n} ({r['media_off']})" for n, r in board["modules"].items() if r.get("media_off"))


def unmeasured(board, name):
    """Why a module of a board says nothing about the engine (None when it does)."""
    rec = board["modules"].get(name) or {}
    if rec.get("not_run"):
        return rec["not_run"]
    if name.split(":")[0] in AUDIO_MODULES and (board.get("host") or {}).get("audio") is False:
        return "host audio broken"
    if rec.get("media_off"):
        return f"vmmate media classes not installed ({rec['media_off']})"
    return None


def compare(new, old, allow_checks=2, allow_frac=0.02, noisy=(), known_hangs=(), noisy_checks=(),
            known_crashes=(), crash_sites=None):
    """Regressions of board `new` against `old`: [(module, what)]. Modules in `noisy` (failing checks
    that change between runs of one engine and mode: timing, host devices) are judged on crashes,
    timeouts and tests run only. `known_hangs` ("module:arch|unit") never count as new timeouts;
    `noisy_checks` ("module:arch|unit|file.c:line", or "module|unit|file.c:line" for both arches) never
    count as new failing checks. `known_crashes` ("module:arch|unit", reference.json `known_crashes`) never
    count as new crashes, and a known crash costs its unit's tests like a known hang: a unit that crashes
    on purpose-built configurations (an owner lane and an end are named in its note)."""
    if config(new) != config(old):
        raise ValueError(f"boards measured different configurations, not comparable: {config(new)} vs {config(old)}")
    reg = []
    for name, rec in new["modules"].items():
        prev = old["modules"].get(name)
        if prev is None or unmeasured(new, name) or unmeasured(old, name):
            continue
        first = len(reg)
        # an interrupted unit (either board) says nothing: missing, never a regression
        skip = set(rec.get("interrupted_units") or ()) | set(prev.get("interrupted_units") or ())
        # under the namespace a unit that needs the internet (unitrun.EGRESS_UNITS) says nothing either:
        # the namespace denies egress by design
        if config(new)[3] == "1":
            mod = name.split(":")[0]
            skip |= {u for u in set(rec.get("unit_tests") or ()) | set(prev.get("unit_tests") or ())
                     | set(rec["crashed_units"]) | set(rec["timed_out_units"])
                     if f"{mod}|{u}" in unitrun.EGRESS_UNITS}
        # a known hang that timed out this time costs its tests: not a drop either. Their units'
        # tests are left out of both sides (per-unit counts; boards without them skip the check).
        hung = {u for u in rec["timed_out_units"] if f"{name}|{u}" in known_hangs}
        hung |= {u for u in rec["crashed_units"] if f"{name}|{u}" in known_crashes}
        out = skip | hung
        pt, nt = prev.get("unit_tests"), rec.get("unit_tests")
        comparable = not out or (pt is not None and nt is not None)
        p_tests = prev["tests"] - sum((pt or {}).get(u, 0) for u in out)
        n_tests = rec["tests"] - sum((nt or {}).get(u, 0) for u in out)
        if comparable and n_tests < TESTS_KEPT * p_tests and p_tests - n_tests >= TESTS_DROP_MIN:
            reg.append((name, f"tests run {p_tests} -> {n_tests}" + (f" (without {sorted(out)})" if out else "")
                        + f" (skipped {prev['skipped']} -> {rec['skipped']})"))
        mod = name.split(":")[0]
        added = {c for c in failing_set(rec, skip) - failing_set(prev, skip)
                 if f"{name}|{c}" not in noisy_checks and f"{mod}|{c}" not in noisy_checks}
        allowance = max(allow_checks, int(allow_frac * max(1, len(failing_set(prev)))))
        if len(added) > allowance and name not in noisy:
            reg.append((name, f"{len(added)} new failing checks (allowance {allowance}): {sorted(added)[:5]}"))
        # a classified board (offline_classified) keeps an internet unit's crash or timeout only when its log
        # does not show the failed access: that one is the engine's, so it counts (only interrupted ones skip)
        cskip = skip if not new.get("offline_classified") else set(rec.get("interrupted_units") or ()) | set(
            prev.get("interrupted_units") or ())
        # an offline unit that now crashes somewhere else, or crashes where it hung (or the reverse), went further
        # than the failed internet access: the engine's, like a new crash or timeout. A hang's site is not compared:
        # where a timed-out unit last printed varies between runs (urlmon protocol: 3463 / 3481). A crash that moved is
        # not compared either when both ends are noisy checks of the unit, or both lie in one of the unit's known
        # crash-site windows (`crash_sites`, reference.json offline_crash_sites: wininet http crashes after 1006 or
        # after 1020, a check that reads past a 0-length buffer and prints or not; 2026-10-27). One
        # noisy end alone excuses nothing: a crash that moved from there to anywhere else is the engine's

        def same_crash(u, a, b):
            def noisy_end(x):
                return f"{name}|{u}|{x}" in noisy_checks or f"{mod}|{u}|{x}" in noisy_checks
            if noisy_end(a) and noisy_end(b):
                return True
            windows = [w for k in (f"{name}|{u}", f"{mod}|{u}") for w in ((crash_sites or {}).get(k) or ())]
            return any(a in w and b in w for w in windows)
        for u, o in (rec.get("offline_units") or {}).items():
            po = (prev.get("offline_units") or {}).get(u)
            if (po and u not in cskip and f"{name}|{u}" not in known_hangs and f"{name}|{u}" not in known_crashes
                    and (o.get("outcome") != po.get("outcome")
                         or (o.get("outcome") == "crash" and o.get("site") and po.get("site")
                             and o["site"] != po["site"]
                             and not same_crash(u, o["site"], po["site"])))):
                reg.append((name, f"offline unit {u} now ends with a {o.get('outcome')} at {o.get('site')} "
                                  f"(was a {po.get('outcome')} at {po.get('site')})"))
        for k in ("crashed_units", "timed_out_units"):
            more = {u for u in set(rec[k]) - set(prev[k]) if f"{name}|{u}" not in known_hangs and u not in cskip
                    and not (k == "crashed_units" and f"{name}|{u}" in known_crashes)}
            # one unit is enough: a unit that newly crashes or hangs in a large module (kernel32,
            # ntdll: millions of tests) costs too few tests to trip the tests-run rule (2026-10-18:
            # ntdll:x86_64 virtual and kernel32:x86_64 debugger slipped through); flaky units go in
            # known_hangs
            if more:
                reg.append((name, f"new {k.replace('_units', '')}: {sorted(more)}"))
        if rec.get("server_faults") and len(reg) > first:
            # the module's wineserver faulted (RX_SERVER_FAULT): named next to its regressions, not excused
            note = "; ".join(f"{u}: {', '.join(f)}" for u, f in sorted(rec["server_faults"].items()))
            reg[first:] = [(n, f"{w} [engine fault in this module's environment: {note}]") for n, w in reg[first:]]
    return reg


def summary_md(new, old=None):
    t = new["totals"]
    lines = [f"# Wine conformance board: {new['engine']} ({new['mode']}), {new['date']}", "",
             f"Base `{new['base']}`, archs {', '.join(new['archs'])}, unit timeout {new['unit_timeout_s']} s, "
             f"{new['jobs']} jobs, wall {new['wall_s'] / 3600:.1f} h. Engine ids: "
             + ", ".join(f"{k} `{v}`" for k, v in new.get("engine_ids", {}).items())
             + (f". Display `{new['display']}`, Direct3D `{new.get('d3d', 'wine')}`, host audio "
                f"{(new.get('host') or {}).get('audio')}, controller tree `{(new.get('controller') or {}).get('tree')}`"
                if "display" in new else ""), "",
             "| | modules | clean | units | tests | failures | of them todo ok | failing checks | todo | skipped | crashes | timeouts |",
             "|---|---|---|---|---|---|---|---|---|---|---|---|"]
    counted = bool(new.get("todo_ok_counted"))

    def row(label, mods):
        tt = totals(mods)
        ok = f"{tt['todo_ok']} ({tt['todo_ok_checks']} unit checks)" if counted else "-"
        lines.append(f"| {label} | {tt['modules']} | {tt['modules_clean']} | {tt['units']} | {tt['tests']} | "
                     f"{tt['failures']} | {ok} | {tt['failing_checks']} | {tt['todo']} | {tt['skipped']} | "
                     f"{tt['crashes']} | {tt['timeouts']} |")
    for arch in new["archs"]:
        row(arch, {k: v for k, v in new["modules"].items() if k.endswith(":" + arch)})
    row("all", new["modules"])
    worst = sorted(new["modules"].items(), key=lambda kv: -(sum(len(v) for v in kv[1]["failing"].values())
                                                            + 10 * (kv[1]["crashes"] + kv[1]["timeouts"])))[:25]
    lines += ["", "## Modules with the most failing checks (crash/timeout counted as 10)", "",
              "| module | failing checks | failures (of them todo ok) | crashes | timeouts | tests |",
              "|---|---|---|---|---|---|"]
    for name, rec in worst:
        ok = f" ({rec.get('todo_ok', 0)})" if counted else ""
        lines.append(f"| {name} | {sum(len(v) for v in rec['failing'].values())} | {rec['failures']}{ok} | "
                     f"{rec['crashes']} | {rec['timeouts']} | {rec['tests']} |")
    if counted:
        oks = sorted(((n, r) for n, r in new["modules"].items() if r.get("todo_ok")), key=lambda kv: -kv[1]["todo_ok"])
        if oks:
            lines += ["", "## Todo successes (\"succeeded inside todo\": counted in failures, not failing checks)", "",
                      "| module | todo ok | of failures | distinct checks |", "|---|---|---|---|"]
            for name, rec in oks[:25]:
                lines.append(f"| {name} | {rec['todo_ok']} | {rec['failures']} | "
                             f"{sum(len(v) for v in rec['todo_ok_checks'].values())} |")
    off = offline_list(new)
    if off:
        lines += ["", f"Offline by policy ({len(off)}: the unit needs the internet, which test runs deny "
                  f"(unitrun.EGRESS_UNITS), and its log shows the failed access; not in crashes/timeouts): "
                  + ", ".join(f"{k} ({o['outcome']})" for k, o in off)]
    elif new.get("offline_classified") is None and old is not None:
        lines += ["", "Offline by policy: not classified on this board (made before boards recorded it; "
                  "`winetest-board.py offline` writes the classification next to it)"]
    sf = sorted((f"{n}|{u}", f) for n, r in new["modules"].items() for u, f in (r.get("server_faults") or {}).items())
    if sf:
        lines += ["", f"Engine faults in unit logs ({len(sf)}: RX_SERVER_FAULT; a module's later units ran on the "
                  f"same wineserver): " + ", ".join(f"{k} ({', '.join(f)})" for k, f in sf)]
    um = sorted((n, w) for n in new["modules"] if (w := unmeasured(new, n)))
    if um:
        lines += ["", f"Not measured on this board ({len(um)}): "
                  + ", ".join(f"{n} ({w})" for n, w in um[:40])]
    if old:
        lines += ["", f"## Against {old['engine']} ({old['mode']}) {old['date']} {old.get('started', '')}", ""]
        ot = old["totals"]
        for k in ("tests", "failures", "failing_checks", "crashes", "timeouts", "modules_clean"):
            lines.append(f"- {k}: {ot[k]} -> {t[k]}")
        if "offline_crashes" in t or "offline_crashes" in ot:
            lines.append(f"- offline by policy (crashes + timeouts, not counted above): "
                         f"{ot.get('offline_crashes', '-')} + {ot.get('offline_timeouts', '-')} -> "
                         f"{t.get('offline_crashes', '-')} + {t.get('offline_timeouts', '-')}")
        if counted and old.get("todo_ok_counted"):
            lines.append(f"- todo_ok: {ot['todo_ok']} -> {t['todo_ok']}")
            lines.append(f"- failures without todo ok and repeated child failures: {real_failures(ot)} -> {real_failures(t)}")
        try:
            reg = compare(new, old)
        except ValueError as e:
            lines += ["", f"Not compared: {e}"]
            return "\n".join(lines) + "\n"
        fixed = []
        for name, rec in new["modules"].items():
            prev = old["modules"].get(name)
            if prev:
                gone = failing_set(prev) - failing_set(rec)
                if gone:
                    fixed.append((name, len(gone)))
        lines += ["", f"Regressions ({len(reg)}):"] + [f"- {n}: {w}" for n, w in reg[:50]]
        lines += ["", f"Modules with fewer failing checks ({len(fixed)}):"] + \
                 [f"- {n}: -{k}" for n, k in sorted(fixed, key=lambda x: -x[1])[:30]]
    return "\n".join(lines) + "\n"


def offline_list(board):
    """[("module:arch|unit", {outcome, evidence})] of a classified board."""
    return sorted((f"{n}|{u}", o) for n, r in board["modules"].items()
                  for u, o in (r.get("offline_units") or {}).items())


def tree_manifest(root, names=None):
    """sha256 over (path, size, mtime) of every file under root (or of the given files)."""
    h = hashlib.sha256()
    files = names if names is not None else sorted(
        os.path.join(d, f) for d, _, fs in os.walk(root) for f in fs)
    for f in files:
        try:
            st = os.stat(f)
        except OSError:
            continue
        h.update(f"{os.path.relpath(f, root)}\0{st.st_size}\0{st.st_mtime_ns}\n".encode())
    return h.hexdigest()


def run_identity(b, a):
    """What makes two board runs the same run (resume only that): the engine tree, its manifest env,
    the base, the home, the test programs and the options."""
    home = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    base_dir = os.path.join(home, "bases", a["base"])
    exes = sorted({e for arch in a["archs"] for _, e, _ in discover(a["tests_dir"], arch, a["modules"])})
    ident = {
        "engine": b.engine, "engine_tree": tree_manifest(os.path.join(b.app, "Contents/Resources/wine")),
        "engine_env": b.engine_env, "base": a["base"], "home": home,
        "base_id": tree_manifest(base_dir, [os.path.join(base_dir, f) for f in
                                            ("system.reg", "user.reg", "userdef.reg", ".update-timestamp")]),
        "tests_dir": a["tests_dir"], "tests": tree_manifest(a["tests_dir"], exes),
        "archs": a["archs"], "modules": sorted(a["modules"] or []), "display": b.display, "d3d": a["d3d"],
        "off": a["off"], "env": a["env"], "unit_timeout": a["unit_timeout"],
    }
    ident["hash"] = hashlib.sha256(json.dumps(ident, sort_keys=True).encode()).hexdigest()[:12]
    return ident


def cmd_run(argv):
    a = {"engine": os.environ.get("VMMATE_WINE_APP"), "base": None, "archs": ["x86_64", "i386"], "jobs": 4,
         "unit_timeout": 180, "modules": None, "off": False, "tests_dir": None, "out": BOARDS, "label": "",
         "display": None, "d3d": "wine", "env": {}}
    it = iter(argv)
    for x in it:
        if x == "--engine":
            a["engine"] = next(it)
        elif x == "--base":
            a["base"] = next(it)
        elif x == "--arch":
            a["archs"] = next(it).split(",")
        elif x == "--jobs":
            a["jobs"] = int(next(it))
        elif x == "--unit-timeout":
            a["unit_timeout"] = int(next(it))
        elif x == "--modules":
            a["modules"] = set(next(it).split(","))
        elif x == "--display" and (v := next(it)) in ("magic", "null"):
            a["display"] = v
        elif x == "--d3d" and (v := next(it)) in ("wine", "vmmate"):
            a["d3d"] = v
        elif x == "--env":
            # extra switches for every unit (triage, e.g. VMMATE_NT_OFF=kobj_local); part of the run's identity
            a["env"].update(kv.split("=", 1) for kv in next(it).split(",") if "=" in kv)
        elif x == "--off":
            a["off"] = True
        elif x == "--hang-dump":
            a["hang_dump"] = True
        elif x == "--tests-dir":
            a["tests_dir"] = next(it)
        elif x == "--out":
            a["out"] = next(it)
        elif x == "--label":
            a["label"] = next(it)
        else:
            sys.exit(__doc__)
    if a.pop("hang_dump", False):
        # the emulator's timed thread dump 5 s before the unit timeout (unitrun.threaddump_env), into the
        # unit log; an extra env switch, so part of the run's identity and recorded as extra_env
        a["env"].update(unitrun.threaddump_env(a["unit_timeout"]))
    if not a["engine"]:
        sys.exit("no engine: --engine or VMMATE_WINE_APP")
    a["tests_dir"] = a["tests_dir"] or tests_dir_default()
    b = Board(a)
    a["base"] = a["base"] or ("win64-ref1" if b.arm64 else "win64-v2-full-strip8")
    stem = (f"{b.engine}{'-off' if a['off'] else ''}{'-d3dvmmate' if a['d3d'] == 'vmmate' else ''}"
            f"{'-nulldisplay' if a['display'] == 'null' else ''}"
            # an --env A/B's B side gets a board of its own (same engine and day); --hang-dump's
            # VMMATE_X86_THREADDUMP is part of the env too. Values sanitised for a file name
            f"{''.join('-' + k.removeprefix('VMMATE_').lower() + re.sub(r'[^0-9A-Za-z_.-]', '', v) for k, v in sorted(a['env'].items()))}"
            f"-{datetime.date.today().isoformat()}")
    os.makedirs(a["out"], exist_ok=True)
    n = 1
    while os.path.exists(os.path.join(a["out"], stem + (f"-{n}" if n > 1 else "") + ".json")):
        n += 1
    stem += f"-{n}" if n > 1 else ""
    run_id = run_identity(b, a)
    a["logs"] = os.path.join(os.path.expanduser("~/.vmmate/cache/winetest-board"), f"{stem}-{run_id['hash']}")
    os.makedirs(a["logs"], exist_ok=True)
    holder = unitrun.runner_lock(os.path.join(a["logs"], "runner.lock"))
    if holder:
        sys.exit(f"another runner (pid {holder}) is using {a['logs']}")
    json.dump(run_id, open(os.path.join(a["logs"], "run.json"), "w"), indent=1, sort_keys=True)
    unitrun.install_handlers()
    board = b.run()
    intr = sorted(f"{k}|{u}" for k, r in board["modules"].items() for u in r.get("interrupted_units") or [])
    if intr:
        print(f"{len(intr)} units were interrupted (this runner was stopped, or died earlier): "
              f"{intr[:10]}; no board written. Run the same command again: units with a done marker in "
              f"{a['logs']} are kept, the rest run again.", flush=True)
        sys.exit(3)
    errs = validate(board)
    if errs:
        sys.exit(f"invalid board: {errs[:5]}")
    prev = [x for x in boards(a["out"], board["engine"], board["mode"]) if config(x[1]) == config(board)]
    path = os.path.join(a["out"], stem + ".json")
    json.dump(board, open(path, "w"), indent=1, sort_keys=True)
    old = prev[-1][1] if prev else None
    open(os.path.join(a["out"], stem + ".md"), "w").write(summary_md(board, old))
    t = board["totals"]
    print(f"wrote {path}: {t['modules']} modules, {t['tests']} tests, {t['failures']} failures, "
          f"{t['failing_checks']} failing checks, {t['crashes']} crashes, {t['timeouts']} timeouts (offline by "
          f"policy, not counted: {t['offline_crashes']} crashes, {t['offline_timeouts']} timeouts); logs {a['logs']}")


def _selftest_counts():
    """A unit the runner stopped and left running (GPU wait) is interrupted (rerun later), not the
    engine's timeout, and leaves no done marker."""
    import tempfile
    rec = {k: 0 for k in MODULE_KEYS[:9]}
    rec.update(failing={}, crashed_units=[], timed_out_units=[])

    class P:
        pid = 2 ** 22  # no such process: neither kernel-stuck nor blocked
    with tempfile.TemporaryDirectory() as d:
        log = os.path.join(d, "m-u1.log")
        unitrun.start(log)
        saved = globals()["block_verdict"]
        globals()["block_verdict"] = lambda pid, prefix=None: None
        try:
            r1 = gpu_hung(log, P, "m", "u1", d, 9, time.monotonic(), "stopped")
            log2 = os.path.join(d, "m-u2.log")
            unitrun.start(log2)
            r2 = gpu_hung(log2, P, "m", "u2", d, 9, time.monotonic(), "timeout")
        finally:
            globals()["block_verdict"] = saved
        assert r1["hung"] and r1["outcome"] == "interrupted" and unitrun.load_done(log) is None, r1
        assert r2["hung"] and r2["outcome"] == "hung" and unitrun.load_done(log2)["outcome"] == "hung", r2
    add_unit(rec, "u1", r1)
    add_unit(rec, "u2", r2)
    assert rec["timeouts"] == 1 and rec["timed_out_units"] == ["u2"], rec
    assert rec["interrupted_units"] == ["u1"], rec


def _selftest_known_crashes():
    """A known crash (reference.json known_crashes) is neither a new crash nor a tests-run drop; the same
    crash without the entry is both, and a known crash does not excuse a new timeout of that unit."""
    def board(tests, crashed=(), timed_out=()):
        rec = {k: 0 for k in MODULE_KEYS[:9]}
        rec.update(failing={}, crashed_units=list(crashed), timed_out_units=list(timed_out), tests=tests,
                   unit_tests={"mf": 0, "transform": tests})
        return {"modules": {"mf:x86_64": rec}}
    old, new = board(2086, ["mf"]), board(0, ["mf", "transform"])
    whats = [w for _, w in compare(new, old)]
    assert len(whats) == 2 and whats[0].startswith("tests run") and "new crashed" in whats[1], whats
    assert compare(new, old, known_crashes={"mf:x86_64|transform"}) == []
    assert compare(new, old, known_crashes={"mf:i386|transform"}) != []
    hung = board(0, ["mf"], ["transform"])
    assert any("new timed_out" in w for _, w in compare(hung, old, known_crashes={"mf:x86_64|transform"}))
    # a module whose wineserver faulted: its regressions stay regressions and name the fault
    new["modules"]["mf:x86_64"]["server_faults"] = {"mf": ["mapping shm page"]}
    whats = [w for _, w in compare(new, old)]
    assert len(whats) == 2 and all(w.endswith("[engine fault in this module's environment: mf: mapping shm page]")
                                   for w in whats), whats
    # a module whose environment ran Wine's media classes (media_off in its record) says nothing, against a
    # baseline without it; other modules of that board still count
    del new["modules"]["mf:x86_64"]["server_faults"]
    new["modules"]["mf:x86_64"]["media_off"] = "no vmmate_media.dll"
    assert "media_off" not in old["modules"]["mf:x86_64"]
    assert compare(new, old) == [], compare(new, old)
    assert unmeasured(new, "mf:x86_64").startswith("vmmate media classes")
    k32 = {k: 0 for k in MODULE_KEYS[:9]}
    k32.update(failing={}, crashed_units=["console"], timed_out_units=[], tests=10, unit_tests={"console": 10})
    new["modules"]["kernel32:x86_64"] = k32
    old["modules"]["kernel32:x86_64"] = dict(k32, crashed_units=[])
    assert [n for n, _ in compare(new, old)] == ["kernel32:x86_64"] and unmeasured(new, "kernel32:x86_64") is None
    assert media_off_modules(new) == ["mf:x86_64 (no vmmate_media.dll)"] and media_off_modules(old) == []
    # the env_create reply's services.media (media.rs install()): only a win64 environment without the classes
    rep = lambda m: {"env": "e", "dir": "/d", "services": {"media": m}}  # noqa: E731
    assert media_off_reason(rep({"enabled": True, "classes": ["h264"], "copied": [], "wow64": True,
                                 "reason": None})) is None
    assert media_off_reason(rep({"enabled": False, "classes": [], "copied": [], "wow64": False, "reason":
                                 "no vmmate_media.dll (engine/media/build.sh) or no vmmmedia.dll in the engine"})
                            ).startswith("no vmmate_media.dll")
    assert media_off_reason(rep({"enabled": False, "reason": "not a win64 environment"})) is None
    assert media_off_reason(rep({"enabled": False, "reason": "no system.reg"})) == "no system.reg"
    assert "VMMATE_MEDIA=0" in media_off_reason(rep({"enabled": False, "classes": [], "copied": [], "reason": None}))
    assert media_off_reason({"env": "e", "dir": "/d", "services": {}}) is None  # an older controller: not said
    assert media_off_reason({"env": "e", "dir": "/d"}) is None and media_off_reason(None) is None


def _selftest_todo():
    """Todo successes are counted apart: in failures and todo_ok, never in failing checks; old boards
    (without todo_ok) still validate, a counting board must carry it per module."""
    text = "\n".join([
        "file.c:10: Test failed: real",
        "0024:file.c:20: Test succeeded inside todo block: got 192.",
        "file.c:20: Test succeeded inside todo block: again",
        "sub/x.c:7: Test succeeded inside todo block: other",
        "file.c:30: Test marked todo: still failing",
        "file.c: 1 tests executed (0 marked as todo, 0 as flaky, 4 failures), 0 skipped."])
    ex = extras_of(text + "\nfile.c:40:1.250 Test succeeded inside todo block: timed\n"
                   "input.c:514: 34 failures in child process\nfile.c:5: Test succeeded inside flaky todo block: f")
    assert ex == {"todo_ok": 4, "todo_ok_checks": ["file.c:20", "file.c:40", "x.c:7"], "child_failures": 0}, ex
    # paired with the child's summary just before it: a repeat; a second line with no summary between: not
    ex = extras_of("0354:input.c: 9 tests executed (0 marked as todo, 0 as flaky, 34 failures), 0 skipped.\n"
                   "input.c:514: 34 failures in child process\nloader.c:3834: 3 failures in child process")
    assert ex["child_failures"] == 34, ex
    # engine faults (msync map failure, a child that could not start): recorded per unit, deduplicated
    ex = extras_of("msync: error: mapping shm page 1 (of 262144) failed with 3: (os/kern) no space available\n"
                   "msync: error: mapping shm page 2 (of 262144) failed with 3\n"
                   "wine client error:0: init_first_thread failed with status c0000017\nimport.c:1144: Test failed: x")
    assert ex["server_faults"] == ["mapping shm page", "init_first_thread failed with status c0000017"], ex
    frec = {k: 0 for k in MODULE_KEYS[:9]}
    frec.update(failing={}, crashed_units=[], timed_out_units=[])
    add_unit(frec, "add", {"rc": 0, "summary": [(5, 0, 0, 0, 0)], "fails": [], "s": 1.0,
                           "server_faults": ["mapping shm page"]})
    add_unit(frec, "import", {"rc": 1, "summary": [(9, 0, 0, 1, 0)], "fails": ["import.c:1144"], "s": 1.0, **ex})
    assert frec["server_faults"] == {"add": ["mapping shm page"], "import": ex["server_faults"]}, frec
    assert RX_FAIL.match("file.c:9:0.500 Test failed: timed").group(1) == "file.c:9"
    rec = {k: 0 for k in MODULE_KEYS[:9]}
    rec.update(failing={}, crashed_units=[], timed_out_units=[])
    add_unit(rec, "u", {"rc": 4, "summary": [(10, 0, 0, 4, 0)], "fails": ["file.c:10"], "s": 1.0,
                        "todo_ok": 3, "todo_ok_checks": ["file.c:20", "x.c:7"], "child_failures": 0})
    add_unit(rec, "v", {"rc": 0, "summary": [(5, 0, 0, 0, 0)], "fails": [], "s": 1.0})  # an old done marker
    # a crashed unit: its todo lines are in no summary, so not in failures
    add_unit(rec, "w", {"rc": "crash", "summary": [], "fails": [], "s": 1.0, "todo_ok": 2,
                        "todo_ok_checks": ["c.c:1"], "child_failures": 0})
    # a parent repeating its child's 3 failures (2 of them todo successes)
    add_unit(rec, "x", {"rc": 6, "summary": [(4, 0, 0, 3, 0), (6, 0, 0, 3, 0)], "fails": ["p.c:1"], "s": 1.0,
                        "todo_ok": 2, "todo_ok_checks": ["p.c:2"], "child_failures": 3})
    assert rec["failures"] == 10 and rec["todo_ok"] == 5 and rec["todo_ok_nosummary"] == 2, rec
    assert rec["todo_ok_checks"] == {"u": ["file.c:20", "x.c:7"], "x": ["p.c:2"]}, rec
    assert real_failures(rec) == 2 and rec["failing"] == {"u": ["file.c:10"], "x": ["p.c:1"]}, rec
    t = totals({"m:x86_64": rec})
    assert (t["failures"], t["failing_checks"], t["todo_ok"], t["todo_ok_checks"]) == (10, 2, 5, 3), t
    board = {"schema": SCHEMA, "engine": "e", "base": "b", "mode": "on", "archs": ["x86_64"], "date": "d",
             "modules": {"m:x86_64": rec}, "totals": t, "todo_ok_counted": True, "offline_classified": True}
    assert not validate(board), validate(board)
    old = dict(board, totals={k: v for k, v in t.items() if k not in TODO_KEYS})
    old.pop("todo_ok_counted")
    assert not validate(old), validate(old)
    bad = dict(board, modules={"m:x86_64": {k: v for k, v in rec.items() if not k.startswith("todo_ok")}})
    assert validate(bad), "a counting board without todo_ok per module must not validate"
    assert "of them todo ok" in summary_md(dict(board, unit_timeout_s=1, jobs=1, wall_s=1))


def cmd_todo(argv):
    """todo <board.json> <logs dir> [--write]: count the todo successes of a board made before they were
    counted, from its unit logs (<logs>/<arch>/<module>/<module>-<unit>.log), and print per module how
    much of Wine's failure count they are. --write stores them in the board (todo_ok_counted:
    "from logs")."""
    path, logs = argv[0], argv[1]
    board = json.load(open(path))
    missing = 0
    for name, rec in board["modules"].items():
        mod, arch = name.rsplit(":", 1)
        rec["todo_ok"], rec["todo_ok_checks"] = 0, {}
        rec.pop("todo_ok_nosummary", None)
        rec.pop("child_failures", None)
        units = sorted(rec.get("unit_tests") or {})
        if len(units) < rec["units"]:  # older boards: no per-unit record, the logs say which ran
            pre = os.path.join(logs, arch, mod, f"{mod}-")
            units = sorted({p[len(pre):-4] for p in glob.glob(glob.escape(pre) + "*.log")})
            missing += max(0, rec["units"] - len(units))
        for unit in units:
            log = os.path.join(logs, arch, mod, f"{mod}-{unit}.log")
            try:
                text = open(log, errors="replace").read()
            except OSError:
                missing += 1
                continue
            ex = extras_of(text)
            r = {"summary": RX_SUMMARY.findall(text), **ex}
            if r["summary"]:
                rec["todo_ok"] += ex["todo_ok"]
                rec["child_failures"] = rec.get("child_failures", 0) + ex["child_failures"]
                if ex["todo_ok_checks"]:
                    rec["todo_ok_checks"][unit] = ex["todo_ok_checks"][:200]
            elif ex["todo_ok"]:
                rec["todo_ok_nosummary"] = rec.get("todo_ok_nosummary", 0) + ex["todo_ok"]
    board["todo_ok_counted"] = "from logs"
    board["totals"] = totals(board["modules"])
    t = board["totals"]
    print(f"{os.path.basename(path)}: failures {t['failures']}, of them todo ok {t['todo_ok']} "
          f"({t['todo_ok_checks']} per-unit checks) and child failures repeated by parents {t['child_failures']}, "
          f"leaving {real_failures(t)}; todo ok in units without a summary (not in failures) "
          f"{t['todo_ok_nosummary']}; failing checks {t['failing_checks']} (never included todo successes); "
          f"unit logs missing: {missing}")
    rows = sorted(((n, r) for n, r in board["modules"].items() if r["todo_ok"] or r.get("child_failures")),
                  key=lambda kv: (-kv[1]["todo_ok"], -kv[1]["failures"]))
    print("| module | failures | todo ok | share | child repeats | real failures | failing checks | todo ok checks |")
    print("|---|---|---|---|---|---|---|---|")
    for n, r in rows:
        share = r["todo_ok"] / r["failures"] if r["failures"] else 0
        print(f"| {n} | {r['failures']} | {r['todo_ok']} | {share:.0%} | {r.get('child_failures', 0)} | "
              f"{real_failures(r)} | {sum(len(v) for v in r['failing'].values())} | "
              f"{sum(len(v) for v in r['todo_ok_checks'].values())} |")
    if "--write" in argv:
        errs = validate(board)
        if errs:
            sys.exit(f"invalid after counting: {errs[:5]}")
        json.dump(board, open(path, "w"), indent=1, sort_keys=True)
        print(f"wrote {path}")
    return 0


def cmd_offline(argv):
    """offline <board.json> <logs dir> [--write]: classify the crashed and timed-out units of a board made before
    boards recorded "offline by policy" from its unit logs (unitrun.EGRESS_EVIDENCE) and, with --write, store the
    classification next to it (sidecar_path); the board file itself is never rewritten."""
    path, logs = argv[0], argv[1]
    board = json.load(open(path))
    if board.get("offline_classified"):
        sys.exit(f"{os.path.basename(path)} classifies its offline units itself")
    units, kept = {}, []
    for name, rec in sorted(board["modules"].items()):
        mod, arch = name.rsplit(":", 1)
        for k, outcome in (("crashed_units", "crash"), ("timed_out_units", "timeout")):
            for unit in rec[k]:
                if f"{mod}|{unit}" not in unitrun.EGRESS_UNITS:
                    continue
                try:
                    text = open(os.path.join(logs, arch, mod, f"{mod}-{unit}.log"), errors="replace").read()
                except OSError:
                    text = ""
                ev = unitrun.offline_evidence(mod, unit, text)
                if ev:
                    units[f"{name}|{unit}"] = {"outcome": outcome, "evidence": ev, "site": unitrun.last_site(text)}
                else:
                    kept.append(f"{name}|{unit} ({outcome})")
    side = {"board": os.path.basename(path), "started": board.get("started"), "units": units,
            "note": "offline by policy: these units need the internet, which test runs deny (unitrun.EGRESS_UNITS, "
                    "NO_LAN_PROFILE), and each log shows the failed access (unitrun.EGRESS_EVIDENCE); they are "
                    "left out of the board's headline crash and timeout counts (winetest-board.py with_offline)"}
    errs = sidecar_errors(board, path, side)
    if errs:
        sys.exit(f"invalid classification: {errs[:5]}")
    view = with_offline(board, side)
    t0, t1 = board["totals"], view["totals"]
    print(f"{os.path.basename(path)}: crashes {t0['crashes']} -> {t1['crashes']}, timeouts {t0['timeouts']} -> "
          f"{t1['timeouts']}; offline by policy {len(units)}: {sorted(units)}")
    if kept:
        print(f"internet units still counted (their logs do not show the failed access): {kept}")
    if "--write" in argv:
        json.dump(side, open(sidecar_path(path), "w"), indent=1, sort_keys=True)
        print(f"wrote {sidecar_path(path)}")
    return 0


def _selftest_offline():
    """An internet unit's crash goes to the offline bucket only with the failed access in its log; a bucketed
    unit that crashes without that line later is a new crash; sidecars apply to older boards in memory."""
    ev = "winhttp.c:324: Test failed: WinHttpSendRequest failed: 12007"
    assert unitrun.offline_evidence("winhttp", "winhttp", "x\n0040:" + ev + "\n") == "0040:" + ev
    assert unitrun.offline_evidence("winhttp", "winhttp", "winhttp.c:324: Test failed: other") is None
    assert unitrun.offline_evidence("kernel32", "file", ev) is None

    def rec_():
        rec = {k: 0 for k in MODULE_KEYS[:9]}
        rec.update(failing={}, crashed_units=[], timed_out_units=[])
        return rec
    a, b = rec_(), rec_()
    add_unit(a, "winhttp", {"rc": 5, "summary": [], "fails": [], "s": 1.0, "offline": ev})
    add_unit(b, "winhttp", {"rc": 5, "summary": [], "fails": [], "s": 1.0})
    assert a["crashes"] == 0 and a["offline_units"] == {"winhttp": {"outcome": "crash", "evidence": ev, "site": None}}, a
    assert b["crashes"] == 1 and b["crashed_units"] == ["winhttp"], b
    cfg = {"netns": "1", "virtual_adapter": "1", "offline_classified": True}
    old = dict(cfg, modules={"winhttp:x86_64": a})
    new = dict(cfg, modules={"winhttp:x86_64": b})
    assert [w for _, w in compare(new, old)] == ["new crashed: ['winhttp']"], compare(new, old)
    assert compare(old, new) == []
    # the same offline unit stopping at another test line is the engine's
    a2 = rec_()
    add_unit(a2, "winhttp", {"rc": 5, "summary": [], "fails": [], "s": 1.0, "offline": ev,
                             "offline_site": "winhttp.c:900"})
    a1 = rec_()
    add_unit(a1, "winhttp", {"rc": 5, "summary": [], "fails": [], "s": 1.0, "offline": ev,
                             "offline_site": "winhttp.c:325"})
    assert [w for _, w in compare(dict(cfg, modules={"winhttp:x86_64": a2}),
                                  dict(cfg, modules={"winhttp:x86_64": a1}))][0].startswith("offline unit winhttp"), a2
    assert compare(dict(cfg, modules={"winhttp:x86_64": a1}), dict(cfg, modules={"winhttp:x86_64": a1})) == []
    # ... one noisy end excuses nothing (a crash that moved from a noisy line to a distant real one is the engine's);
    # both ends noisy, or both in one of the unit's known crash-site windows, is the same crash
    n2, n1 = dict(cfg, modules={"winhttp:x86_64": a2}), dict(cfg, modules={"winhttp:x86_64": a1})
    for nc in ({"winhttp|winhttp|winhttp.c:900"}, {"winhttp:x86_64|winhttp|winhttp.c:325"}):
        assert compare(n2, n1, noisy_checks=nc), nc
        assert compare(n1, n2, noisy_checks=nc), nc
    assert compare(n2, n1, noisy_checks={"winhttp|winhttp|winhttp.c:900", "winhttp:x86_64|winhttp|winhttp.c:325"}) == []
    assert compare(n2, n1, crash_sites={"winhttp|winhttp": [{"winhttp.c:325", "winhttp.c:900"}]}) == []
    assert compare(n2, n1, crash_sites={"winhttp:x86_64|winhttp": [{"winhttp.c:325", "winhttp.c:900"}]}) == []
    assert compare(n2, n1, crash_sites={"winhttp:i386|winhttp": [{"winhttp.c:325", "winhttp.c:900"}]})
    assert compare(n2, n1, crash_sites={"winhttp|winhttp": [{"winhttp.c:325", "winhttp.c:330"}, {"winhttp.c:900"}]})
    ref = {"offline_crash_sites": {"winhttp|winhttp": [["winhttp.c:325", "winhttp.c:900"]], "note": "n"}}
    assert crash_sites_of(ref) == {"winhttp|winhttp": [{"winhttp.c:325", "winhttp.c:900"}]}
    assert compare(n2, n1, crash_sites=crash_sites_of(ref)) == []
    # a hang's last line varies between runs: not compared
    h1, h2 = rec_(), rec_()
    add_unit(h1, "winhttp", {"rc": "timeout", "summary": [], "fails": [], "s": 1.0, "offline": ev,
                             "offline_site": "winhttp.c:325"})
    add_unit(h2, "winhttp", {"rc": "timeout", "summary": [], "fails": [], "s": 1.0, "offline": ev,
                             "offline_site": "winhttp.c:330"})
    assert compare(dict(cfg, modules={"winhttp:x86_64": h2}), dict(cfg, modules={"winhttp:x86_64": h1})) == []
    assert compare(dict(cfg, modules={"winhttp:x86_64": a1}), dict(cfg, modules={"winhttp:x86_64": h1}))
    assert unitrun.last_site("a.c:1: x\n0024:b.c:22: Test failed: y\nnoise\n") == "b.c:22"
    t = totals({"winhttp:x86_64": a})
    assert (t["crashes"], t["offline_crashes"], t["offline_timeouts"]) == (0, 1, 0), t
    assert offline_errors("winhttp:x86_64", "winhttp", {"outcome": "crash", "evidence": "got 5"})
    assert offline_errors("kernel32:x86_64", "file", {"outcome": "crash", "evidence": ev})
    raw = {"started": "s", "modules": {"winhttp:x86_64": b}}
    raw["totals"] = {k: v for k, v in totals(raw["modules"]).items() if k not in OFFLINE_KEYS + TODO_KEYS}
    side = {"board": "x.json", "started": "s", "units": {"winhttp:x86_64|winhttp": {"outcome": "crash", "evidence": ev}}}
    assert sidecar_errors(raw, "/d/x.json", side) == []
    assert sidecar_errors(raw, "/d/y.json", side)
    v = with_offline(raw, side)
    assert v["totals"]["crashes"] == 0 and v["totals"]["offline_crashes"] == 1 and raw["totals"]["crashes"] == 1, v
    assert sidecar_errors(raw, "/d/x.json", dict(side, units={"winhttp:x86_64|winhttp": {"outcome": "timeout",
                                                                                         "evidence": ev}}))


def _selftest_config():
    a = {"schema": SCHEMA, "modules": {}, "netns": "1"}
    b = dict(a, netns="0")
    try:
        compare(a, b)
    except ValueError:
        pass
    else:
        raise AssertionError("compare() must refuse boards with different namespace settings")
    assert config({"modules": {}})[3:] == ("mixed", "mixed")
    # boards without the fields (the -2026-10-19-4 baseline and earlier) compare with each other ...
    legacy = {"schema": SCHEMA, "modules": {}}
    assert compare(legacy, dict(legacy)) == []
    # ... and never with a board that records them
    try:
        compare(dict(legacy, netns="1", virtual_adapter="1"), legacy)
    except ValueError:
        pass
    else:
        raise AssertionError("compare() must refuse a recorded board against an unrecorded one")


def cmd_check(argv):
    _selftest_config()
    _selftest_counts()
    _selftest_todo()
    _selftest_known_crashes()
    _selftest_offline()
    _selftest_check_media()
    _selftest_media_marker()
    return check_dir(argv[argv.index("--dir") + 1] if "--dir" in argv else BOARDS)


def _selftest_check_media():
    """The gate fails, saying why, when the newest reference board ran media modules without vmmate's classes
    (compare() leaves them out, so it would otherwise pass unmeasured); the same board without it passes."""
    import contextlib
    import io
    import tempfile

    def board(started, media_off=None):
        rec = {k: 0 for k in MODULE_KEYS[:9]}
        rec.update(units=1, tests=5, failing={}, crashed_units=[], timed_out_units=[], unit_tests={"mf": 5},
                   todo_ok=0, todo_ok_checks={})
        if media_off:
            rec["media_off"] = media_off
        mods = {"mf:x86_64": rec}
        return {"schema": SCHEMA, "engine": "e", "base": "b", "mode": "on", "archs": ["x86_64"], "date": "2026-10-27",
                "started": started, "modules": mods, "totals": totals(mods), "todo_ok_counted": True,
                "offline_classified": True, "netns": "1", "virtual_adapter": "1"}
    with tempfile.TemporaryDirectory() as d:
        json.dump(board("10:00"), open(os.path.join(d, "e-1.json"), "w"))
        json.dump({"engine": "e", "mode": "on", "baseline": "e-1.json",
                   "offline_by_policy": {"units": sorted(unitrun.EGRESS_UNITS)}},
                  open(os.path.join(d, "reference.json"), "w"))
        json.dump(board("11:00"), open(os.path.join(d, "e-2.json"), "w"))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert check_dir(d) == 0, out.getvalue()
        json.dump(board("12:00", "no vmmate_media.dll"), open(os.path.join(d, "e-3.json"), "w"))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert check_dir(d) == 1, out.getvalue()
        assert "without vmmate's media classes" in out.getvalue() and "mf:x86_64" in out.getvalue(), out.getvalue()
        assert "FAIL the newest" in out.getvalue() and "FAIL the baseline" not in out.getvalue(), out.getvalue()
        # a baseline with media_off modules fails too (its media modules would be skipped against every board),
        # however clean the newest board is
        os.remove(os.path.join(d, "e-3.json"))
        json.dump(board("10:00", "no vmmate_media.dll"), open(os.path.join(d, "e-1.json"), "w"))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert check_dir(d) == 1, out.getvalue()
        assert "FAIL the baseline" in out.getvalue() and "FAIL the newest" not in out.getvalue(), out.getvalue()
        # the baseline is also the newest board: said once
        os.remove(os.path.join(d, "e-2.json"))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert check_dir(d) == 1, out.getvalue()
        assert out.getvalue().count("without vmmate's media classes") == 1, out.getvalue()


def _selftest_media_marker():
    """A module is media_off when any unit it records ran without the classes, across resumes (review 2026-10-27:
    a media-on resume must not clear the media-off run's marker while that run's units are kept)."""
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        assert media_marker_update(d, None, False) is None  # media on, nothing before
        assert media_marker_update(d, "no vmmate_media.dll", False) == "no vmmate_media.dll"  # run 1, off
        # run 2 resumes with the classes, run 1's units kept: still media_off, marker kept
        off = media_marker_update(d, None, True)
        assert off and "no vmmate_media.dll" in off and os.path.exists(os.path.join(d, MEDIA_OFF_MARKER)), off
        # a fully resumed module reads the marker (Board.finish)
        assert open(os.path.join(d, MEDIA_OFF_MARKER)).read().strip() == "no vmmate_media.dll"
        # every unit runs again with the classes (nothing kept): media on, marker gone
        assert media_marker_update(d, None, False) is None and not os.path.exists(os.path.join(d, MEDIA_OFF_MARKER))
        # media on first, units kept, then an off resume: off
        assert media_marker_update(d, "no system.reg", True) == "no system.reg"
        # two different off reasons across runs: both named
        off = media_marker_update(d, "switched off", True)
        assert "switched off" in off and "no system.reg" in off, off


def check_dir(d):
    """The gate over the boards in `d` (cmd_check without the self-tests)."""
    if not os.path.isdir(d):
        print("winetest boards: none yet")
        return 0
    bad = 0
    for p, b in boards(d, raw=True):
        errs = validate(b)
        if not errs and os.path.isfile(sidecar_path(p)):
            errs = sidecar_errors(b, p, json.load(open(sidecar_path(p))))
        if errs:
            print(f"FAIL {os.path.basename(p)}: {errs[:5]}")
            bad += 1
    for p in glob.glob(os.path.join(d, "*.offline.json")):
        if not os.path.isfile(p[:-len(".offline.json")] + ".json"):
            print(f"FAIL {os.path.basename(p)}: no board of that name")
            bad += 1
    if bad:
        print("winetest boards: FAILED")
        return 1
    ref_path = os.path.join(d, "reference.json")
    if os.path.isfile(ref_path):
        ref = json.load(open(ref_path))
        pol = sorted((ref.get("offline_by_policy") or {}).get("units") or ())
        if pol != sorted(unitrun.EGRESS_UNITS):
            bad += 1
            print(f"FAIL reference.json offline_by_policy.units differ from unitrun.EGRESS_UNITS: "
                  f"{sorted(set(pol) ^ set(unitrun.EGRESS_UNITS))}")
        # a crash-site window names its sites one by one (bounded: never a range), at least two, for one unit
        for k, ws in (ref.get("offline_crash_sites") or {}).items():
            if "|" in k and not (isinstance(ws, list) and all(
                    isinstance(w, list) and len(w) >= 2 and all(re.fullmatch(r"[\w.-]+\.c:\d+", str(s)) for s in w)
                    for w in ws)):
                bad += 1
                print(f"FAIL reference.json offline_crash_sites {k}: each window must list 2 or more file.c:line sites")
        same_all = boards(d, ref["engine"], ref.get("mode", "on"))
        base = next((b for p, b in same_all if os.path.basename(p) == ref["baseline"]), None)
        if base is None:
            print(f"FAIL reference.json baseline {ref['baseline']} is not a board of {ref['engine']} "
                  f"({ref.get('mode', 'on')}) in {d}")
            print("winetest boards: FAILED")
            return 1
        same = [b for _, b in same_all]
        newest = [b for b in same if config(b) == config(base)][-1]
        if same and config(same[-1]) != config(base):
            # e.g. the first boards that record the namespace ("netns": "1") against a baseline without it
            print(f"note: the newest {ref['engine']} board measured {config(same[-1])}, the baseline "
                  f"{config(base)}: not gated until reference.json names a baseline of that configuration")
        for which, b in (("newest", newest), ("baseline", base)):
            moff = media_off_modules(b)
            if moff and not (which == "baseline" and b is newest):
                # its media modules measured Wine's codecs: compare() leaves them out (on either side), so the
                # gate would pass without having measured them; reference boards must be made where the media
                # build exists
                bad += 1
                print(f"FAIL the {which} {ref['engine']} board ran {len(moff)} media modules without vmmate's media "
                      f"classes (media_off: {moff[:6]}); build vmmate_media.dll (engine/media/build.sh) in the "
                      f"checkout that runs the board and run them again"
                      + ("; then name a baseline that has them" if which == "baseline" else ""))
        if newest is not base and newest.get("started") != base.get("started"):
            reg = compare(newest, base, ref.get("allow_checks", 2), ref.get("allow_fraction", 0.02),
                          set(ref.get("noisy", ())), set(ref.get("known_hangs", ())),
                          set(ref.get("noisy_checks", ())), set(ref.get("known_crashes", ())),
                          crash_sites_of(ref))
            if reg:
                bad += 1
                print(f"FAIL {ref['engine']} newest board regressed against {ref['baseline']}:")
                for n, w in reg[:20]:
                    print(f"  {n}: {w}")
        bt = base["totals"]
        print(f"baseline {ref['baseline']}: {bt['crashes']} crashes, {bt['timeouts']} timeouts"
              + (f" (offline by policy, not counted: {bt['offline_crashes']} crashes, {bt['offline_timeouts']} timeouts)"
                 if "offline_crashes" in bt else " (offline by policy not classified)"))
    print(f"winetest boards: {len(boards(d))} valid" if not bad else "winetest boards: FAILED")
    return 1 if bad else 0


def main(argv):
    if argv[:1] == ["run"]:
        cmd_run(argv[1:])
        return 0
    if argv[:1] == ["check"]:
        return cmd_check(argv[1:])
    if argv[:1] == ["todo"] and len(argv) >= 3:
        return cmd_todo(argv[1:])
    if argv[:1] == ["offline"] and len(argv) >= 3:
        return cmd_offline(argv[1:])
    if argv[:1] == ["summary"] and len(argv) >= 2:
        def load(p):  # with its "offline by policy" sidecar applied, when it has one
            b = json.load(open(p))
            return with_sidecar(b, p)
        new = load(argv[1])
        old = load(argv[2]) if len(argv) > 2 else None
        sys.stdout.write(summary_md(new, old))
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
