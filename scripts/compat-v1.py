#!/usr/bin/env python3 -I
"""compat-v1: the general-public compatibility suite, run the same way on vmmate, CrossOver and WineHQ,
rerunnable (measure -> fix -> measure again). docs/compat/compat-v1.md explains the method and holds the
latest tables; docs/compat/compatibility-list.md is the user-facing list generated from the results.

Suite: tests/compat/suite-v1.json. An entry is a scripts/compat.py manifest entry (download pinned to its
sha256, install, setup, exe, check.window, dismiss ...) or `"from": "<tests/compat/apps.json id>"` plus
overrides, with:
  category   public category (browser, office, media, graphics, dev, utility, archiver, communication,
             finance, education, game, ...)
  installer  msi | nsis | inno | installshield | wix-burn | squirrel | own | zip | exe | 7z-sfx
  arch       x64 | x86
  action     the "real action": steps run on the main window after it shows (see ACTIONS below)
  args       launch arguments (e.g. a sample file to open: C:\\compat\\sample.txt)
  gpu        false: the app never renders through the GPU (console programs; plain GDI toolkits such as
             Win32, MFC, VCL, LCL, Scintilla, wxWidgets, WinForms without Direct2D/D3D/OpenGL). Default
             (absent): it may, so it runs under gpu-tests. See GPU discipline below.
Every environment gets the sample files of tests/compat/files/v1 at C:\\compat\\ (scripts/compat-v1-samples.py).

Per app and runtime, in a fresh environment (vmmate: an APFS clone of the base; CrossOver: a clone of a
fresh bottle, of the CrossOver VMMATE_CX_ARM names (crossover runs need scripts/cxarm.py and a controller that reads VMMATE_CROSSOVER_BOTTLES); WineHQ: a clone of a fresh wineboot prefix), all through the same `vmmate mcp` controller
and its tools (windows, controls, menus, keys, screenshots, usage):
  install (download, unpack/copy, silent setup)  -> stage install / setup / locate
  cold launch -> main window (window_s), first paint -> stage launch / window
  the action steps (open a file, render, save, play)  -> stage action
  screenshot, settle, idle CPU over 10 s and memory (every process of the environment)
  the first launch is held >= HOLD_S (60 s) and closed with WM_CLOSE (as a person closes it), so an
  engine's caches (the x86 translation cache writes at checkpoints and at a clean exit) are written
  -> close (clean exit within CLOSE_S, else a gap)
  warm launch (after a full stop of the environment) -> main window (warm_window_s), close
Verdict: works | works_with_gaps (gaps named) | fails (stage named) | not_run (download/env problem, a stale
download pin included) | needs_network (a network app whose gaps are all network notices, grade()). A suite
entry's alive_until_s (Signal: 150) keeps the run watched after the idle reading until that many seconds after launch,
polling every 2 s; the run ending AND the main window gone on two polls in a row is stability with late_exit_s (the main
process exited or crashed: never regraded needs_network), two failed windows calls in a row are a harness_error, and the
polls where one check failed are kept in alive_wait_misses. An idle CPU
above IDLE_SPIN_PCT (50 %) is an idle_spin gap.
A render action with an "image" key also waits for that file (the
app's suite args make it render one) and judges its content: luma spread under RENDER_SD_MIN or fewer colours than
RENDER_COLOURS_MIN is a render_blank gap, "renders come out blank" (Blender on Vulkan through MoltenVK, VKF1). A setup runs setup.timeout_ms when the entry sets it, else 900 s.
A run whose main window is the app's own error box ("Blender - Unsupported Graphics Card Configuration") fails at
stage error_box, with the box's title, text and the rule in r["error_box"]; the rule (scripts/errorbox.py) uses the
window evidence each run records (main_window at launch; hold_main and hold_windows at the end of the hold, the
suspicious ones probed for controls, buttons and text) and the suite entry's optional "expect" (allow, title_not,
min_size). A box over a main window that painted and whose action passed is a gap (error_dialog), as is a box at the
second launch (warm); on vmmate's offline environments a box other than the main window whose message is about the
network alone gives needs_network (a failing one) or a network_notice gap. The headline counts the working apps with
an error dialog apart, and the ones with only a network notice apart from those. scripts/compat-v1-regrade-errbox.py replays the rule over stored results, read-only; `regrade` writes its error_box failures into them.
Kill switch: COMPAT_V1_ERRORBOX=0 (evidence still recorded; the run meta says "errorbox": "off").
Crash reports (PDN1): the logs of CRASH_LOG_DIRS / CRASH_LOG_DESKTOP (Paint.NET's pdncrash*.log) are copied into the run's
folder before env_destroy and their heads kept in the result (crash_logs); dcomp_set says whether the environment got
vmmate's dcomp.dll.
Display: panels run headless. A run that would open windows on the Mac's screen (--display desktop, a suite entry
pinned to "display": "desktop", or a CrossOver/WineHQ arm, which have only Mac windows) is refused unless
--allow-desktop names it as deliberate (run, smoke and stability).

Usage:
  compat-v1.py run --runtime vmmate|crossover|winehq|all [--apps a,b] [--fresh] [--max-load 6]
                   [--display headless|desktop] [--allow-desktop]
        all = the three runtimes interleaved per app (rotating order). Resumable: a rerun the same day
        continues a matching run (apps already done are skipped) unless --fresh. Vmmate requires matching
        controller, engine, harness and catalog hashes; use --fresh or a new --date for changed inputs.
        Results: docs/compat/compat-v1/<date>-<runtime>-<engine>.json (rewritten after every app);
        screenshots and raw records: <home>/compat-v1/<run id>/ (home: VMMATE_HOME, else ~/.vmmate).
        --resume (speed-infra 2026-11-03): without --date, continue the newest results file of the same runtime
        and engine from the last RESUME_DAYS (7) days that still lacks one of the selected apps (a run that hit
        its time limit or crossed midnight keeps its finished apps) instead of starting today's file; with no
        such file it behaves as without --resume. Each finished app is a checkpoint (results file rewritten).
        --panel N: only the apps of the fixed stratified panel tests/compat/panel-v1-N.json (per-block A/Bs;
        the full 78 stay for default flips and releases). --apps then narrows the panel.
  compat-v1.py panel [--size 25] [--from R1.json,R2.json] [--write] [--check]
        build the stratified panel: every category gets a seat, the rest go to categories by size (largest
        remainder), and inside a category apps alternate across past verdict classes (works / gaps / fails,
        from the first --from file with a definite verdict for that app; default: the newest full vmmate
        files), ties broken by a fixed hash, so the panel is reproducible. Apps whose past verdict is
        needs_network are left out (no A/B signal). --write saves tests/compat/panel-v1-N.json (commit it:
        the panel is fixed until rewritten on purpose); --check fails when the committed file names an app
        that is no longer in the suite.
  compat-v1.py stability --runtime R [--cycles 10] [--idle-s 600] [--apps ...] [--from RESULTS.json]
                         [--display headless|desktop] [--allow-desktop]   (headless by default since 2026-11-12)
        For every app that works (works or works_with_gaps) in the runtime's latest results: N
        launch/close cycles (crash / hang per cycle) and one idle session sampling memory and CPU.
        Results: docs/compat/compat-v1/<date>-<runtime>-<engine>-stability.json.
  compat-v1.py report        latest results -> docs/compat/compat-v1.json, the tables in
                             docs/compat/compat-v1.md (between the GENERATED markers) and
                             docs/compat/compatibility-list.{md,json}
  compat-v1.py diff [--strict-exit] A B
                             per-app regressions/improvements and headline ratios, results file A -> B. Exit 0
                             in every case by default (callers read 3 as SWITCH LOST); --strict-exit: 0 clean,
                             4 on a regression, 5 when apps went untested (not_run, harness_error, absent) and
                             none regressed (no clean result). 1 stays Python's crash or usage error
  compat-v1.py smoke [--runtime vmmate] [--apps ...] [--update-baseline]
        merge-loop check (< 6 min headless): 10 coverage apps from cached installed bases, launch + action + close;
        one line per app, JSON under <home>/compat-v1/smoke/; exit 1 on a grade drop against
        tests/compat/smoke-baseline.json, 3 when apps went untested without a drop
  compat-v1.py errbox-arms [--runtime vmmate,crossover] [--allow-desktop]
        the same 32-bit message box (wscript.exe MsgBox) on each arm in a fresh environment, probed as a run
        probes a suspicious window: title, class, buttons, text, controls_ok, text_ok and the error-box rule's
        verdict side by side, SAME or DIFF per field (exit 0 when the arms agree; CrossOver/WineHQ arms need
        --allow-desktop: their box is a real Mac window for a few seconds)
  compat-v1.py setup-bases   make the CrossOver bottle and WineHQ prefix bases (fresh, compat-v1 only)
  compat-v1.py clean-bases   delete them and the vmmate-* clones this harness made of them (never other bottles)
GPU discipline: every app's launch and check run under the gpu-tests lock (scripts/unitrun.GpuLock) in holds
of at most ~10 min, released between apps; each hold starts only at 1-minute load < --max-load. The install
(setup, prerequisites, dependencies) never holds gpu-tests: it runs under one slot of the "apps" lock, since a
silent installer can sit idle for minutes (Chrome's MSI held gpu-tests for 14 min on 2026-11-12).
Except (infra1 2026-11-02): a unit that cannot touch the GPU, i.e. a vmmate unit on the headless display
(frames are memory files, no Metal or IOSurface client) of an app whose suite entry says "gpu": false
or whose check is a console program, takes one slot of the "apps" lock instead (unitrun.SlotLock, 2
slots, LK_NSLOTS_APPS overrides; host admission first, see scripts/lock-lib.sh), so two such units of
different runs go at once and none waits behind GPU work. VMMATE_APPS_LOCK=0: every windowed unit
under gpu-tests and console programs and installs under no lock. `run` only; stability and
smoke keep gpu-tests.
"""
import base64
import contextlib
import fcntl
import hashlib
import json
import math
import os
import random
import re
import shutil
import stat
import struct
import subprocess
import sys
import threading
import time
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import d3d_evidence  # noqa: E402
import errorbox  # noqa: E402
import guestio  # noqa: E402
import perfmode  # noqa: E402
import testconsent  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
SUITE = os.path.join(ROOT, "tests/compat/suite-v1.json")
APPS = os.path.join(ROOT, "tests/compat/apps.json")
SAMPLES = os.path.join(ROOT, "tests/compat/files/v1")
DOCS = os.path.join(ROOT, "docs/compat")
OUTDIR = os.path.join(DOCS, "compat-v1")
INTERNAL_MD = os.path.join(DOCS, "compat-v1-internal.md")  # its d3d-evidence table (report)
# installer exit codes that mean "installed, reboot requested" (ERROR_SUCCESS_REBOOT_REQUIRED,
# ERROR_SUCCESS_RESTART_REQUIRED); the controller reports the full Windows code (ntexit.rs)
REBOOT_OK = (3010, 1641)


def _resolve_link(p):
    return os.path.realpath(p) if os.path.islink(p) else p


def data_root():
    """~/.vmmate (vmmate_brand::data_root)."""
    p = os.path.join(os.path.expanduser("~"), ".vmmate")
    return _resolve_link(p) if os.path.exists(p) else p


def vmmate_home():
    """The runtime home as the controller resolves it (vmmate_brand::default_home, used by winehq.rs from_env):
    VMMATE_HOME when non-empty, else data_root()."""
    v = os.environ.get("VMMATE_HOME")
    return _resolve_link(v) if v else data_root()


HOME = vmmate_home()
USER_HOME = os.path.expanduser("~")
WORK = os.path.join(HOME, "compat-v1")
RUNTIMES = ("vmmate", "crossover", "winehq")
ENGINE = {"vmmate": "openwine", "crossover": "crossover", "winehq": "winehq"}
# COMPAT_V1_BASE: another vmmate base for an A/B arm (no-bottles: win64-ref1-full-vcrun, the VC++ layer of the default
# base built by `vmmate setup vcrun`); its suite base is made from it as from the default
BASE = {"vmmate": os.environ.get("COMPAT_V1_BASE") or "win64-ref1-full", "crossover": "cxv1-base", "winehq": "base"}
try:
    import cxarm  # noqa: E402
except ModuleNotFoundError as e:
    if e.name != "cxarm":
        raise
    cxarm = CXARM = CX_APP = CX = CX_BOTTLES = None
else:
    CXARM = cxarm.select()  # VMMATE_CX_ARM: which CrossOver the crossover runtime is (cxarm.py)
    CX_APP = CXARM.app
    CX = CXARM.cx
    CX_BOTTLES = CXARM.bottles
# the same defaults and overrides as crates/vmmate/src/engine/winehq.rs (WineHq::from_env)
WINEHQ_APP = os.environ.get("VMMATE_WINEHQ_APP") or os.path.join(HOME, "work/compat-v1/winehq/Wine Devel.app")
WINEHQ_PREFIXES = os.environ.get("VMMATE_WINEHQ_PREFIXES") or os.path.join(HOME, "work/compat-v1/winehq-prefixes")
# wine-devel 11.18 (Gcenx macOS build, GitHub release asset digest; docs/compat/licences.md): setup-bases checks it
WINEHQ_TARBALL = {"url": "https://github.com/Gcenx/macOS_Wine_builds/releases/download/11.18/wine-devel-11.18-osx64.tar.xz",
                  "sha256": "aa0ea4c82e636ae7bca2076387cb0a5affa26509ad13f119ecd0d62bd7ba6f82"}
PROTECTED_BOTTLES = {"vmmbase", "bvs-base"}
CX_BASE_DESCRIPTION = "vmmate compat-v1 comparison (fresh; delete after)"  # copied into every clone of the base
CX_CREATED = os.path.join(WORK, "crossover-bottles.txt")  # clones this harness created (for clean-bases)
# VMMATE_CV1_WINDOW_RETRY=1 (after MP-R96's gnucash/obs flakes): a GUI app whose window stage saw no
# window at all (the list stayed empty, no crash, no early exit, the windows tool answered) while load1 was above the run's
# --max-load is stopped and launched once more; the record carries window_retry 1, the load and the first try's evidence,
# and the diff summary lists retried apps apart. Off by default. RUN_MAX_LOAD is the run's --max-load.
RUN_MAX_LOAD = None
QUICK = False  # smoke mode: launch + action + close only (no settle/idle measurement, no hold, no warm launch)
HOLD_S = 60  # the first launch lives at least this long before its clean close (translation-cache checkpoint)
CLOSE_S = 20  # a clean exit after WM_CLOSE within this many seconds
SETUP_TIMEOUT_MS = 900000  # a silent setup's limit when its suite entry sets no setup.timeout_ms
# A render action's image file (its "image" key) is blank when its luma spread or its colour count is under these
# floors (the VKF1 Mac pass r3 blanks: sd 0.5, 4 colours; Blender's factory cube: sd > 20, thousands)
RENDER_SD_MIN = 4.0
RENDER_COLOURS_MIN = 16
IMAGE_MAX_SIDE = 8192
IMAGE_MAX_PIXELS = 1 << 24
IMAGE_MAX_IDAT = 80 << 20  # 4 bytes a pixel at IMAGE_MAX_PIXELS plus filter bytes, inflated, and zlib's worst case
IMAGE_MAX_FILE = IMAGE_MAX_IDAT + (8 << 20)
IDLE_SPIN_PCT = 50.0  # idle CPU above this (a minute after launch) is an idle_spin gap: a spinning app never "works"
GUEST_SAMPLES = "C:\\compat"
MAX_HOLD_S = 600
# the error-box rule (errorbox.py) grades runs; COMPAT_V1_ERRORBOX=0 is its kill switch (evidence still recorded,
# no error_box verdict or error_dialog gap; the run meta says "errorbox": "off")
ERRORBOX = os.environ.get("COMPAT_V1_ERRORBOX", "1") != "0"


def portable(x):
    """A record with no absolute home paths: a path under WORK becomes relative to it, any other home path
    starts with ~ (results files are committed)."""
    if isinstance(x, dict):
        return {k: portable(v) for k, v in x.items()}
    if isinstance(x, list):
        return [portable(v) for v in x]
    if isinstance(x, str):
        for w in {WORK, os.path.realpath(WORK)}:
            if x.startswith(w + "/"):
                return x[len(w) + 1:]
        for h in {USER_HOME, os.path.realpath(USER_HOME)}:
            x = x.replace(h + "/", "~/")
    return x


def record_bottle(runtime, env):
    """Remember a CrossOver bottle this harness created (vmmate-<env id>), for clean-bases."""
    if runtime != "crossover" or not isinstance(env, dict) or not env.get("env"):
        return
    try:
        os.makedirs(os.path.dirname(CX_CREATED), exist_ok=True)
        with open(CX_CREATED, "a") as f:
            f.write(f"vmmate-{env['env']}\n")
    except OSError as e:
        log("could not record bottle", env.get("env"), e)


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


# ---------- suite ----------

def suite():
    base = {a["id"]: a for a in json.load(open(APPS))["apps"]}
    out = []
    for e in json.load(open(SUITE))["apps"]:
        a = dict(base[e["from"]]) if e.get("from") else {}
        if e.get("from"):
            a["check"] = dict(a.get("check", {}))
        for k, v in e.items():
            if k == "check":
                a.setdefault("check", {}).update(v)
            elif k != "from":
                a[k] = v
        out.append(a)
    # A launch argument naming a sample must name a committed one: a missing file makes the app open
    # nothing and the action fail as an app gap (sample.zip was gitignored until 2026-11-01).
    for a in out:
        for x in a.get("args", []):
            if isinstance(x, str) and x.lower().startswith(GUEST_SAMPLES.lower() + "\\"):
                name = x[len(GUEST_SAMPLES) + 1:]
                if "\\" in name or "/" in name or not os.path.isfile(os.path.join(SAMPLES, name)):
                    raise SystemExit(f"compat-v1: {a.get('id')}: sample {x} is not in {SAMPLES}")
    return out


# ---------- runtimes ----------

NO_CXARM_MSG = "compat-v1: the crossover runtime needs scripts/cxarm.py, which this copy does not have"


def require_cxarm():
    if CXARM is None:
        raise SystemExit(NO_CXARM_MSG)
    return CXARM


def all_runtimes():
    return [rt for rt in RUNTIMES if rt != "crossover" or CXARM is not None]


def engine_label(runtime):
    if runtime == "vmmate":
        return compat.engine_label("openwine")
    if runtime == "crossover":
        return require_cxarm().label()
    return "winehq-" + winehq_version()


def winehq_version():
    try:
        import plistlib
        return plistlib.load(open(WINEHQ_APP + "/Contents/Info.plist", "rb")).get("CFBundleShortVersionString", "?")
    except OSError:
        return "?"


# runtime -> the environment run_one made and has not destroyed yet (hyg2, 2026-11-02: a call that outlived the
# session's bound broke the session, env_destroy could not be sent, and the environment's processes lived on)
UNDESTROYED = {}


def destroy_abandoned(rt, st, allow_desktop=False):
    """After a broken session: a fresh controller destroys the environment the failed unit left (its processes
    and its prefix), and becomes the runtime's session."""
    eid = UNDESTROYED.pop(rt, None)
    if not eid:
        return
    try:
        st["s"] = session(rt, os.path.join(st["outdir"], "mcp.err"), allow_desktop=allow_desktop)
        ok, d, _ = st["s"].cleanup_call("env_destroy", timeout=180, env=eid)
        log("    env_destroy of the abandoned environment", eid, "ok" if ok else json.dumps(d)[:200])
    except Exception as e:  # noqa: BLE001
        log("    env_destroy of the abandoned environment", eid, "failed:", repr(e)[:200])
        try:
            st["s"].close()
        except Exception:  # noqa: BLE001
            pass
        st["s"] = None


# a session for a runtime whose windows are real Mac windows, asked for without allow_desktop (compat.Session's own)
DesktopRefused = compat.DesktopRefused
# runtimes whose every window is a real Mac window (no headless display): CrossOver and WineHQ
DESKTOP_RUNTIMES = compat.DESKTOP_ENGINES


def session(runtime, err, allow_desktop=False, extra_env=None):
    """A controller session for runtime. A CrossOver or WineHQ session opens real Mac windows, so it is refused
    (DesktopRefused) unless the caller passes allow_desktop=True (its own --allow-desktop): every module caller
    (msi-bench, launchers) gets the refusal, not only compat-v1's command line (decided 2026-11-12)."""
    if runtime.split("=", 1)[0] in DESKTOP_RUNTIMES and not allow_desktop:
        raise DesktopRefused(f"compat-v1: refusing a {runtime} session: its windows open on the Mac's screen; pass"
                             " allow_desktop=True (the caller's --allow-desktop) for a deliberate comparison arm")
    if runtime.split("=", 1)[0] == "crossover":
        arm = require_cxarm()
    os.environ["VMMATE_WINEHQ_APP"] = WINEHQ_APP
    os.environ["VMMATE_WINEHQ_PREFIXES"] = WINEHQ_PREFIXES
    # compat-v1 reads C:\vmmate\d3d.log and keys got_d3d_face on VMMATE_D3D_LOG in out["forwarded"]
    if "VMMATE_D3D_DIAG" not in os.environ:
        os.environ["VMMATE_D3D_DIAG"] = "1"
    if runtime.split("=", 1)[0] == "crossover":
        cx_controller_ready()
        os.environ.update(arm.controller_env())
    s = compat.Session(ENGINE[runtime], err, timeout=900, allow_desktop=allow_desktop, extra_env=extra_env)
    s.runtime = runtime
    return s


def cx_controller_ready(vmm=None):
    """An isolated CrossOver arm (its own bottle dir) needs a controller that reads
    VMMATE_CROSSOVER_BOTTLES; an older one would clone the base in the user's own Bottles dir."""
    arm = require_cxarm()
    if not arm.isolated:
        return
    arm.prepare()
    vmm = vmm or compat.VMM
    try:
        import mmap
        with open(vmm, "rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m:
            ok = m.find(b"VMMATE_CROSSOVER_BOTTLES") >= 0
    except (OSError, ValueError):
        ok = False
    if not ok:
        raise SystemExit(f"compat-v1: {arm.name} needs a controller that reads VMMATE_CROSSOVER_BOTTLES; {vmm} does not")


def load1():
    return os.getloadavg()[0]


MIN_FREE_GIB = float(os.environ.get("COMPAT_V1_MIN_FREE_GIB", "10"))  # decided 2026-11-02: no 30 GiB floor; safety stop at 10 GiB (swap/APFS headroom), lead auto-cleans below 40


def free_gib():
    st = os.statvfs(os.path.expanduser("~"))
    return st.f_bavail * st.f_frsize / 2**30


def guard_disk():
    # exit 75 = paused (CLAUDE.md, queue-runner.py): a disk stop is not a finished run. With
    # exit 1 the input A/B of 2026-11-02 went through all 78 apps in 30 s, every unit stopped
    # here, and was recorded as done with 1 real pair (lane flips).
    if free_gib() < MIN_FREE_GIB:
        print(f"only {free_gib():.1f} GiB free (< {MIN_FREE_GIB}): stopping; the run resumes where it stopped",
              file=sys.stderr)
        sys.exit(75)


def extract_dir(app):
    """The scripts cache's unpacked tree of a zip/inno app (compat.extract*), or None."""
    if app.get("kind") not in ("zip", "inno"):
        return None
    return compat.vmshare.script_cache("x", app.get("unpack_as", app["id"]) + "-" + app["sha256"][:12])


def wait_load(max_load, max_wait_s=3600):
    """(load, waived): waived when the wait gave up after max_wait_s and the caller runs at that load anyway (the
    units of that hold carry load_waived, BENCH-TRUST)."""
    t = time.monotonic()
    while load1() >= max_load and time.monotonic() - t < max_wait_s:
        if unitrun.stopping():
            sys.exit("stopped while waiting for the load to drop (resumable)")
        time.sleep(5)
    load = round(load1(), 2)
    if load >= max_load:
        log(f"load wait gave up after {max_wait_s} s at load {load} (max {max_load}): this hold's units carry load_waived")
    return load, load >= max_load


# ---------- action steps ----------
# Each step is a dict with "do"; a failed step stops the action and names itself in the gap.
#   wait_title  re, timeout      a window of the environment whose title matches (main window re-resolved)
#   key         key              a key / chord to the main window (focus)
#   menu        path             a menu command on the main window
#   type        text[, class]    text into the main window's largest control of that class (default: the window)
#   save_as     path[, timeout]  in the Save dialog that is up: file name field := path, then Save/Enter
#   file        path[, contains, timeout]  the file exists in the environment (and contains the text)
#   text        contains[, timeout]        the main window shows the text (window/controls/painted text)
#   render      [min_detail]     the main window's client area has real content (screenshot detail)
#   alive       s                the app is still running after s seconds
#   cpu         min_pct[, ms]    the environment uses at least min_pct % CPU over ms (playback, rendering)
#   sleep       s
#   button      window, button   press a button (caption regex) in a window (title regex)

DESKTOP_CLASSES = {"Shell_TrayWnd", "Progman", "WorkerW"}  # the environment's desktop/taskbar, not the app's


def windows(s, eid, strict=False):
    """The environment's top-level windows (not its desktop's). A failed `windows` call lists none and
    is kept in `s.windows_error` (2026-10-29: an environment without a helper failed every call, and
    GUI apps that showed their windows were graded `no window ... (saw [])`)."""
    ok, w, _ = s.call("windows", env=eid)
    if not ok:
        e = w.get("error") or {}
        s.windows_error = (e.get("kind", "?") + ": " + e.get("message", ""))[:300]
        return []
    if strict and (not isinstance(w.get("windows"), list) or not all(isinstance(x, dict) for x in w["windows"])):
        s.windows_error = "invalid windows reply"
        return []
    s.windows_error = None
    return [x for x in w.get("windows", []) if x.get("class") not in DESKTOP_CLASSES]


def find_win(s, eid, pat):
    c = [x for x in windows(s, eid) if x.get("title") and re.search(pat, x["title"], re.I) and x.get("visible", True)]
    return max(c, key=lambda x: area(x)) if c else None


def area(x):
    r = x.get("rect") or [0, 0, 0, 0]
    return (r[2] - r[0]) * (r[3] - r[1])


def all_text(s, eid, hwnd):
    parts = []
    ok, cs, _ = s.call("controls", env=eid, hwnd=hwnd)
    for c in (cs.get("controls", []) if ok else []):
        parts.append(c.get("title") or "")
        if re.search(r"edit|scintilla|richedit|memo", c.get("class") or "", re.I):
            ok2, gt, _ = s.call("get_text", env=eid, hwnd=c["hwnd"])
            if ok2:
                parts.append(gt.get("text") or "")
    ok, rt, _ = s.call("read_text", env=eid, hwnd=hwnd)
    if ok:
        parts += [t.get("text") or "" for t in rt.get("texts", [])]
    return "\n".join(parts)


def save_dialog(s, eid, path, timeout):
    t = time.monotonic()
    while time.monotonic() - t < timeout:
        dlg = next((x for x in windows(s, eid) if x.get("class") == "#32770" or re.search(r"save", x.get("title") or "", re.I)), None)
        if dlg:
            ok, cs, _ = s.call("controls", env=eid, hwnd=dlg["hwnd"])
            ctls = [c for c in (cs.get("controls", []) if ok else []) if c.get("visible")]
            edit = next((c for c in ctls if (c.get("class") or "").lower() == "edit"), None)
            if edit:
                s.call("set_text", env=eid, hwnd=edit["hwnd"], text=path, sync=True)
                btn = next((c for c in ctls if re.match(r"^&?save$", c.get("title") or "", re.I)), None)
                if btn:
                    s.call("click", env=eid, hwnd=btn["hwnd"], sync=True)
                else:
                    s.call("key", env=eid, hwnd=edit["hwnd"], key="enter")
                time.sleep(1.5)
                # an overwrite / format question: accept it
                for x in windows(s, eid):
                    if x.get("class") == "#32770" and x["hwnd"] != dlg["hwnd"]:
                        press(s, eid, x, r"^(yes|ok|keep|use)")
                return True, None
        time.sleep(0.5)
    return False, "no Save dialog with a file-name field"


def exit_question(s, eid, win):
    """Does this dialog ask whether to exit ("Exit DBeaver", TrackMania's "Are you sure you want to
    quit?"), rather than whether to save? Its title and static texts; a text that mentions saving
    makes it a save question whatever the title ("Exit" titling "Save changes before exiting?")."""
    ok, cs, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
    text = " ".join((c.get("title") or "") for c in (cs.get("controls", []) if ok else [])
                    if (c.get("class") or "").lower() == "static")
    if re.search(r"\bsave\b", text, re.I):
        return False
    return bool(re.search(r"^(confirm )?(exit|quit)\b", win.get("title") or "", re.I)
                or re.search(r"\b(sure|really|want)\b.{0,40}\b(quit|exit)\b", text, re.I))


# a dialog title that looks like an error or a crash report (close_app's `dialogs`: windows other than
# the app's main window that the app definition does not expect)
ERROR_TITLE = re.compile(r"\b(error|exception|crash(ed)?|fatal)\b|has stopped|not responding", re.I)


def press(s, eid, win, pat):
    ok, cs, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
    btn = next((c for c in (cs.get("controls", []) if ok else []) if c.get("visible")
                and re.search(pat, (c.get("title") or "").replace("&", ""), re.I)), None)
    if btn:
        s.call("click", env=eid, hwnd=btn["hwnd"], sync=True)
        return True
    return False


def image_stats(png):
    """Luma spread and colour count of an 8-bit non-interlaced PNG (grey, grey+alpha, RGB, RGBA; every filter), on a
    sample of about 4096 pixels: {"size", "mean_luma", "sd_luma", "colours", "blank"}. None if it is not such a PNG,
    is larger than IMAGE_MAX_SIDE a side or IMAGE_MAX_PIXELS, carries more than IMAGE_MAX_IDAT of image data, or is
    cut short (still being written). The file is the app's: rows are inflated a few at a time and only the previous
    and the current row are kept."""
    if png[:8] != b"\x89PNG\r\n\x1a\n" or len(png) < 33:
        return None
    w, h, depth, ctype, interlace = struct.unpack(">IIBB2xB", png[16:29])
    ch = {0: 1, 2: 3, 4: 2, 6: 4}.get(ctype)
    if depth != 8 or ch is None or interlace or not (0 < w <= IMAGE_MAX_SIDE and 0 < h <= IMAGE_MAX_SIDE
                                                      and w * h <= IMAGE_MAX_PIXELS):
        return None
    stride, step = w * ch, max(1, (w * h) // 4096)
    z, buf, prev, y, idat, i = zlib.decompressobj(), bytearray(), bytearray(stride), 0, 0, 8
    lum, colours = [], set()
    while i + 8 <= len(png) and y < h:
        n = int.from_bytes(png[i:i + 4], "big")
        if png[i + 4:i + 8] == b"IDAT":
            idat += n
            if idat > IMAGE_MAX_IDAT:
                return None
            tail = png[i + 8:i + 8 + n]
            while y < h:
                try:
                    out = z.decompress(tail, (stride + 1) * 16)
                except zlib.error:
                    return None
                tail, buf = z.unconsumed_tail, buf + out
                if not tail and not out:
                    break
                while len(buf) > stride and y < h:
                    f, line = buf[0], buf[1:stride + 1]
                    del buf[:stride + 1]
                    if f > 4:
                        return None
                    for x in range(stride) if f else ():
                        a = line[x - ch] if x >= ch else 0
                        b, c = prev[x], prev[x - ch] if x >= ch else 0
                        if f == 1:
                            line[x] = (line[x] + a) & 255
                        elif f == 2:
                            line[x] = (line[x] + b) & 255
                        elif f == 3:
                            line[x] = (line[x] + (a + b) // 2) & 255
                        else:
                            pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                            line[x] = (line[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
                    for k in range(-(-y * w // step) * step, (y + 1) * w, step):
                        px = line[(k - y * w) * ch:(k - y * w + 1) * ch]
                        rgb = (px[0], px[0], px[0]) if ch < 3 else tuple(px[:3])
                        lum.append((rgb[0] * 299 + rgb[1] * 587 + rgb[2] * 114) / 1000)
                        colours.add(rgb)
                    prev, y = line, y + 1
        i += 12 + n
    if y < h or not lum:
        return None
    mean = sum(lum) / len(lum)
    sd = (sum((v - mean) ** 2 for v in lum) / len(lum)) ** 0.5
    return {"size": [w, h], "mean_luma": round(mean, 1), "sd_luma": round(sd, 1), "colours": len(colours),
            "blank": sd < RENDER_SD_MIN or len(colours) < RENDER_COLOURS_MIN}


def unverifiable(sh):
    """A capture that cannot show the content: the in-process render was blank (GPU-drawn) and the fallback, the real
    macOS window, came back empty or uniform, which is what macOS returns without the Screen Recording permission the
    harness never asks for (no TCC prompts). Judged neither working nor blank."""
    return sh.get("source") == "host_window" and (bool(sh.get("host_error")) or sh.get("detail", 0) == 0)


_KRITA_DOC_RE = re.compile(r"^sample\.png\s.*krita$", re.I)
_MPC_BRAND_RE = re.compile(r"MPC-HC|Media Player Classic", re.I)
_MP4_RE = re.compile(r"^sample\.mp4(?:\s+[-–]\s+(?:MPC-HC|Media Player Classic).*)?$", re.I)


def _ready_call(s, end, tool, **kwargs):
    if getattr(s, "broken", False):
        raise compat.SessionError("readiness session already broken")
    rem = end - time.monotonic()
    if rem < (0.25 if tool == "screenshot" else 0.1):
        return False, {}, {"_skip": "budget"}
    prev = s.timeout
    s.timeout = rem if prev is None else min(prev, rem)
    try:
        res = s.call(tool, **kwargs)
    finally:
        s.timeout = prev
    return res if tool == "launch" or time.monotonic() < end else (False, {}, {"_skip": "late"})


def _ready_detail(sh, minimum=0.003):
    if not isinstance(sh, dict) or sh.get("blank") is True or unverifiable(sh):
        return False
    d = sh.get("detail")
    return type(d) in (int, float) and math.isfinite(d) and d >= minimum


def _ready_pick(app, wins, binding, require_sample):
    if binding.get("blocked"):
        return None
    krita = app["id"] == "krita"
    cls = "Qt5157QWindowIcon" if krita else "MediaPlayerClassicW"
    vis = [w for w in wins if isinstance(w, dict) and w.get("visible") is True]
    rel = [w for w in vis if w.get("class") == cls and type(w.get("parent")) is int and w["parent"] == 0
           and isinstance(w.get("title"), str)]
    if krita:
        rel = [w for w in rel if w["title"] == "Krita" or _KRITA_DOC_RE.fullmatch(w["title"])]
    if not rel:
        if any(w.get("class") == "#32770" for w in vis):
            binding["blocked"] = "unresolved blocking dialog; no input sent"
        return None
    if any(type(w.get(k)) is not int or w[k] <= 0 for w in rel for k in ("hwnd", "pid")):
        binding["blocked"] = "unresolved window identity"
        return None
    if any(w.get("class") == "#32770" or w.get("parent") in {m["hwnd"] for m in rel} for w in vis):
        binding["blocked"] = "unresolved blocking dialog; no input sent"
        return None
    pids = {w["pid"] for w in rel}
    if len(pids) != 1 or ("pid" in binding and binding["pid"] not in pids):
        binding["blocked"] = "ambiguous or changed guest pid"
        return None
    if "pid" not in binding:
        if not krita and not any(_MPC_BRAND_RE.search(w["title"]) for w in rel):
            return None
        binding["pid"] = rel[0]["pid"]
    if krita:
        rel = [w for w in rel if _KRITA_DOC_RE.fullmatch(w["title"])]
    if len(rel) > 1:
        binding["blocked"] = "ambiguous document or player"
        return None
    if not rel or rel[0].get("enabled") is not True or rel[0].get("hung") is not False:
        return None
    w = rel[0]
    if not krita and not _MP4_RE.fullmatch(w["title"]) and (require_sample or not _MPC_BRAND_RE.search(w["title"])):
        return None
    return w


def _ready_error(r, binding, stage):
    if not binding.get("windows_error"):
        return False
    r.update(verdict="harness_error", stage=stage, windows_error=binding["windows_error"],
             reason=binding["windows_error"])
    return True


def _pick_live(s, eid, app, binding, end, sample):
    if binding.get("blocked"):
        return None
    ok, out, meta = _ready_call(s, end, "windows", env=eid)
    if not ok and isinstance(meta, dict) and meta.get("_skip"):
        return None
    wins = out.get("windows") if isinstance(out, dict) else None
    if ok and isinstance(wins, list) and all(isinstance(w, dict) for w in wins):
        return _ready_pick(app, wins, binding, sample)
    binding["windows_error"] = binding["blocked"] = "windows query failed"
    return None


def _ready_wait(s, eid, app, binding, end, sample, pat=None):
    while not binding.get("blocked") and time.monotonic() < end:
        w = _pick_live(s, eid, app, binding, end, sample)
        if w is not None and (pat is None or pat.search(w["title"])) and time.monotonic() < end:
            return w
        rem = end - time.monotonic()
        if binding.get("blocked") or rem <= 0:
            break
        time.sleep(min(0.25, rem))
    return None


def _ready_action(s, eid, app, win, r, outdir):
    binding = app["_binding"]
    if binding.get("blocked") or not binding.get("pid") or binding["pid"] != win.get("pid"):
        return False, binding.get("blocked") or "unbound window"
    title_re, got = None, None
    for st in app["action"]:
        op = st["do"]
        if op == "wait_title":
            title_re = re.compile(st["re"], re.I)
            w = _ready_wait(s, eid, app, binding, time.monotonic() + st.get("timeout", 20), True, title_re)
            if w is None:
                return False, binding.get("blocked") or f"wait_title timeout: {st['re']}"
        elif op == "alive":
            time.sleep(st["s"])
            if not compat.is_alive(s, eid):
                return False, "process not alive"
        elif op == "render" and title_re and not st.get("image"):
            end = time.monotonic() + st.get("timeout", 20)
            while not binding.get("blocked") and time.monotonic() < end:
                before = _ready_wait(s, eid, app, binding, end, True, title_re)
                if not before:
                    break
                h = before["hwnd"]
                ok, sh, _ = _ready_call(s, end, "screenshot", env=eid, hwnd=h, full=False)
                det = sh.get("detail") if ok else None
                if ok and _ready_detail(sh, st.get("min_detail", 0.003)):
                    path = os.path.join(outdir, f"{app['id']}-{s.runtime}-action.png")
                    saved = shot(s, eid, h, path, deadline=end)
                    after = _pick_live(s, eid, app, binding, end, True)
                    if (after and after["hwnd"] == h and title_re.search(after["title"])
                            and saved and time.monotonic() < end):
                        got = dict(after)
                        r["shot_action"] = saved
                        r["client_detail"] = round(det, 4)
                        break
                rem = end - time.monotonic()
                if binding.get("blocked") or rem <= 0:
                    break
                time.sleep(min(0.25, rem))
            if not got:
                return False, binding.get("blocked") or "no verified sample across render capture"
        else:
            return False, f"unsupported action: {op}"
        time.sleep(st.get("after_s", 0.3))
    if not got:
        return False, "missing sample render"
    win.clear()
    win.update(got)
    return True, None


def run_action(s, eid, app, win, r, outdir):
    """The app's action steps; returns (ok, failed step description)."""
    if "_binding" in app:
        return _ready_action(s, eid, app, win, r, outdir)
    pat = app["check"]["window"]
    for i, st in enumerate(app.get("action", [])):
        do, label = st["do"], f"step {i + 1} ({st['do']})"
        tmo = st.get("timeout", 20)
        if not compat.is_alive(s, eid) and not find_win(s, eid, pat):
            return False, f"{label}: the app exited"
        cur = find_win(s, eid, pat) or win
        if do == "wait_title":
            t = time.monotonic()
            while time.monotonic() - t < tmo and not find_win(s, eid, st["re"]):
                time.sleep(0.5)
            if not find_win(s, eid, st["re"]):
                return False, f"{label}: no window titled /{st['re']}/ (saw {[x.get('title') for x in windows(s, eid)][:5]})"
        elif do == "key":
            ok, out, _ = s.call("key", env=eid, hwnd=cur["hwnd"], key=st["key"], sync=True)
            if not ok:
                return False, f"{label}: key {st['key']}: {json.dumps(out)[:200]}"
        elif do == "menu":
            ok, out, _ = s.call("menu", env=eid, hwnd=cur["hwnd"], path=st["path"])
            if not ok:
                return False, f"{label}: menu {st['path']}: {json.dumps(out)[:200]}"
        elif do == "type":
            target = cur
            if st.get("class"):
                ok, cs, _ = s.call("controls", env=eid, hwnd=cur["hwnd"])
                cands = [c for c in (cs.get("controls", []) if ok else []) if c.get("visible")
                         and re.search(st["class"], c.get("class") or "", re.I)]
                if not cands:
                    return False, f"{label}: no control of class /{st['class']}/"
                target = max(cands, key=area)
            ok, out, _ = s.call("type", env=eid, hwnd=target["hwnd"], text=st["text"], sync=True)
            if not ok:
                return False, f"{label}: type: {json.dumps(out)[:200]}"
        elif do == "save_as":
            ok, why = save_dialog(s, eid, st["path"], tmo)
            if not ok:
                return False, f"{label}: {why}"
        elif do == "file":
            t, f, txt = time.monotonic(), {}, ""
            while True:
                ok, out, _ = s.call("collect_artifacts", env=eid, paths=[st["path"]], wait_ms=2000)
                f = (out.get("artifacts") or out.get("files") or [{}])[0] if ok else {}
                if ok and not f.get("error") and not out.get("missing"):
                    txt = f.get("text")
                    if not txt and f.get("saved") and os.path.isfile(f["saved"]):
                        txt = open(f["saved"], "rb").read(1 << 20).decode("utf-8", "replace")
                    if not st.get("contains") or st["contains"] in (txt or ""):
                        break
                if time.monotonic() - t > tmo:
                    if not ok or f.get("error") or out.get("missing"):
                        return False, f"{label}: {st['path']} was not written"
                    return False, f"{label}: {st['path']} lacks {st['contains']!r} (has {(txt or '')[:60]!r})"
                time.sleep(1)
            r.setdefault("action_files", []).append({"path": st["path"], "bytes": f.get("bytes"), "sha256": f.get("sha256")})
        elif do == "text":
            t, seen = time.monotonic(), ""
            while time.monotonic() - t < tmo:
                seen = all_text(s, eid, cur["hwnd"]) + "\n" + "\n".join(x.get("title") or "" for x in windows(s, eid))
                if st["contains"].lower() in seen.lower():
                    break
                time.sleep(1)
            else:
                return False, f"{label}: {st['contains']!r} not shown"
        elif do == "render":
            t, detail = time.monotonic(), 0
            while time.monotonic() - t < tmo:
                ok, sh, _ = s.call("screenshot", env=eid, hwnd=cur["hwnd"], full=False)
                detail = sh.get("detail", 0) if ok else 0
                if detail >= st.get("min_detail", 0.003):
                    break
                if ok and unverifiable(sh):
                    r["render_unverified"] = True  # GPU content in a real Mac window: no capture without Screen Recording
                    break
                time.sleep(1)
            else:
                return False, f"{label}: client area stays blank (detail {detail})"
            if st.get("image"):
                # the image the app rendered to a file (its suite args make it write one): judged by its content.
                # Only a file written since this launch counts (a reused environment may hold an old render), and
                # one that does not decode yet may still be being written, so it is read again until the wait ends.
                t, since, stats, seen = time.monotonic(), r.get("launched_ms", 0) - 2000, None, None
                while time.monotonic() - t < st.get("image_timeout", 180):
                    ok, out, _ = s.call("collect_artifacts", env=eid, paths=[st["image"]], wait_ms=2000)
                    f = (out.get("artifacts") or out.get("files") or [{}])[0] if ok else {}
                    if (ok and not f.get("error") and not out.get("missing") and (f.get("modified_ms") or 0) >= since
                            and f.get("saved") and os.path.isfile(f["saved"])):
                        seen = f
                        if f.get("bytes", 0) <= IMAGE_MAX_FILE:
                            stats = image_stats(open(f["saved"], "rb").read(IMAGE_MAX_FILE))
                        if stats:
                            break
                    time.sleep(2)
                if not seen:
                    return False, f"{label}: {st['image']} was not written"
                if not stats:
                    return False, f"{label}: {st['image']} is not an 8-bit PNG within the size limits"
                r["render_image"] = dict(stats, path=st["image"])
        elif do == "alive":
            time.sleep(st["s"])
            if not compat.is_alive(s, eid):
                return False, f"{label}: the app exited within {st['s']} s"
        elif do == "cpu":
            ok, stt, _ = s.call("status", env=eid, interval_ms=st.get("ms", 3000))
            pct = (((stt.get("status") or [{}])[0]).get("usage") or {}).get("interval_cpu_pct") if ok else None
            r["action_cpu_pct"] = pct
            if pct is None or pct < st["min_pct"]:
                return False, f"{label}: {pct} % CPU, expected >= {st['min_pct']} % (not playing/rendering)"
        elif do == "set_field":
            ok, f, _ = s.call("find", env=eid, hwnd=cur["hwnd"], label=st["label"])
            fh = (f.get("field") or f).get("hwnd") if ok else None
            if not fh:
                return False, f"{label}: no field labelled {st['label']!r}"
            s.call("set_text", env=eid, hwnd=fh, text=st["text"], sync=True)
        elif do == "set_nth":
            # the index-th visible control of a class, in reading order (top, then left)
            ok, cs, _ = s.call("controls", env=eid, hwnd=cur["hwnd"])
            cands = sorted((c for c in (cs.get("controls", []) if ok else []) if c.get("visible")
                            and re.search(st["class"], c.get("class") or "", re.I)), key=lambda c: ((c.get("rect") or [0, 0])[1], (c.get("rect") or [0, 0])[0]))
            if len(cands) <= st["index"]:
                return False, f"{label}: fewer than {st['index'] + 1} controls of class /{st['class']}/"
            s.call("set_text", env=eid, hwnd=cands[st["index"]]["hwnd"], text=st["text"], sync=True)
        elif do == "sleep":
            time.sleep(st["s"])
        elif do == "button":
            t = time.monotonic()
            while time.monotonic() - t < tmo:
                w = find_win(s, eid, st["window"])
                if w and press(s, eid, w, st["button"]):
                    break
                time.sleep(0.5)
            else:
                return False, f"{label}: no button /{st['button']}/ in /{st['window']}/"
        else:
            return False, f"{label}: unknown step"
        time.sleep(st.get("after_s", 0.3))
    return True, None


# ---------- one app ----------

def run_log(s, eid, lines=60, r=None):
    """The engine log's tail (and the program's own output) of the environment's latest run (its crash report into r)."""
    try:
        ok, lg, _ = s.call("run_log", env=eid, lines=lines)
    except compat.SessionError:
        return None
    if not ok:
        return None
    note_crash(r, "", lg)
    parts = []
    for k in ("log_tail", "output", "stderr"):
        v = lg.get(k)
        if isinstance(v, list):
            v = "\n".join(map(str, v))
        if v:
            parts.append(str(v))
    return "\n".join(parts)[-3000:] or None


def shot(s, eid, hwnd, path, deadline=None):
    if deadline is not None:
        ok, sh, raw = _ready_call(s, deadline, "screenshot", env=eid, hwnd=hwnd, full=True)
    else:
        ok, sh, raw = s.call("screenshot", env=eid, hwnd=hwnd, full=True)
    if deadline is not None and ok and not _ready_detail(sh, 0):
        return None
    if not ok:
        return None
    try:
        png = base64.b64decode(raw["content"][1]["data"])
        open(path, "wb").write(png)
        return {"path": portable(path), "detail": round(sh.get("detail", 0), 4), "source": sh.get("source"),
                **({"host_error": sh["host_error"][:200]} if sh.get("host_error") else {})}
    except (KeyError, IndexError, ValueError, OSError):
        return None


def gaps_of(st):
    gs = st.get("gaps") if isinstance(st, dict) else None
    return [clean_text(f"{g.get('kind')}: {g.get('subject')}", GAP_MAX) for g in (gs if isinstance(gs, list) else [])
            if isinstance(g, dict)][:10]


# ---------- crash reports (crates/vmmate/src/crash.rs) ----------
# The controller copies each crash's winedbg report into the run's record and returns the first as `crash`
# ({path, program, reports, head: its first 40 lines}) in launch (its error's report), run, status and run_log results.
# A unit keeps it as `crash` (and `warm_crash`) with `crash_sig`: the exception, its code and the faulting module
# from the head, which the report's signature table groups by. The head is guest-written text: capped, control
# characters replaced, never interpreted beyond the two lines read; a path is kept only when it names a report in a
# run record.
GAP_MAX = 240
CRASH_LINES, CRASH_LINE_MAX, CRASH_HEAD_MAX = 40, 300, 8000
CTRL_CHARS = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u200b-\u200f\u2028-\u202e\u2066-\u2069\ufeff]")
CRASH_NAME = re.compile(r"crash-[A-Za-z0-9._-]{1,110}")
EXC_LINE = re.compile(r"^Unhandled exception: (.{1,200}?)(?: in ([\w -]{1,24}?) code \((0x[0-9a-fA-F]{1,16})\))?\.?$")
FRAME = re.compile(r"^\s*(?:=>)?\s*\d{1,4} 0x[0-9a-fA-F]{1,16}\b")
FRAME_MODULE = re.compile(r" in ([A-Za-z0-9_.$~+-]{1,64}) \(")
# winedbg's words for an exception (programs/winedbg/tgt_active.c), else it prints the code as 0x%08lx
EXC_CODES = (("page fault", "0xc0000005"), ("stack overflow", "0xc00000fd"), ("illegal instruction", "0xc000001d"),
             ("privileged instruction", "0xc0000096"), ("divide by zero", "0xc0000094"), ("overflow", "0xc0000095"),
             ("array bounds", "0xc000008c"), ("alignment", "0x80000002"), ("breakpoint", "0x80000003"),
             ("single step", "0x80000004"), ("unimplemented function", "0x80000100"), ("assertion failed", "0x80000101"),
             ("c++ exception", "0xe06d7363"), ("wait failed", "0xc0000194"), ("denormal float operand", "0xc000008d"),
             ("inexact float result", "0xc000008f"), ("invalid float operation", "0xc0000090"),
             ("floating point overflow", "0xc0000091"), ("floating point stack check", "0xc0000092"),
             ("floating point underflow", "0xc0000093"))


def clean_text(x, n):
    """Guest-derived text for a record: control and direction characters replaced, at most n characters."""
    return CTRL_CHARS.sub("?", str(x)[:n * 2])[:n]


def crash_of(out):
    """The `crash` of a launch, run, status or run_log result, or of its error's report (an early exit)."""
    if not isinstance(out, dict):
        return None
    err = out.get("error") if isinstance(out.get("error"), dict) else {}
    for holder in (out, out.get("report"), err.get("report")):
        if isinstance(holder, dict) and isinstance(holder.get("crash"), dict):
            return holder["crash"]
    return None


def crash_record(c):
    """What a unit keeps of a controller `crash`: {path (a record's crash-*.txt only), program, reports, head}."""
    if not isinstance(c, dict) or not isinstance(c.get("head"), str):
        return None
    lines = [clean_text(x.rstrip("\r"), CRASH_LINE_MAX) for x in c["head"][:CRASH_LINES * CRASH_LINE_MAX * 4].split("\n")]
    out = {"head": "\n".join(lines[:CRASH_LINES])[:CRASH_HEAD_MAX].rstrip("\n")}
    p = c.get("path")
    if (isinstance(p, str) and len(p) <= 1024 and os.path.isabs(p) and clean_text(p, 1024) == p
            and ".." not in p.split("/") and CRASH_NAME.fullmatch(os.path.basename(p))
            and os.path.basename(os.path.dirname(p)) == "record"):
        out["path"] = p
    if isinstance(c.get("program"), str):
        out["program"] = clean_text(c["program"], 200)
    if isinstance(c.get("reports"), list):
        out["reports"] = len(c["reports"])
    return out


def crash_sig(head):
    """{exception, code, bits, module} from a crash head: winedbg's "Unhandled exception: ..." line and the module of
    the first backtrace frame; None without an exception line."""
    lines = (head or "").split("\n")
    m = next((EXC_LINE.match(x.strip()) for x in lines if x.strip().startswith("Unhandled exception: ")), None)
    if not m:
        return None
    exc = m.group(1).strip()
    low = exc.lower()
    code = exc if re.fullmatch(r"0x[0-9a-fA-F]{1,8}", exc) else next((c for w, c in EXC_CODES if low.startswith(w)), None)
    sig = {"exception": exc[:120], "code": code.lower() if code else None, "bits": m.group(2)}
    after = lines[next((i for i, x in enumerate(lines) if x.strip().startswith("Backtrace:")), 0):]
    frame = next((x for x in after if FRAME.match(x) and x.lstrip().startswith("=>")), None) or \
        next((x for x in after if FRAME.match(x)), None)
    mods = FRAME_MODULE.findall(frame or "")
    sig["module"] = mods[-1] if mods else None
    return sig


def note_crash(r, prefix, out):
    """Keep the first crash report a call returned in r (prefix "" or "warm_"), with its signature."""
    if r is None or (prefix + "crash") in r:
        return
    c = crash_record(crash_of(out))
    if not c:
        return
    r[prefix + "crash"] = c
    sig = crash_sig(c["head"])
    if sig:
        r[prefix + "crash_sig"] = sig


def sig_text(sig):
    return f"crash in {sig.get('module') or '?'} {sig.get('code') or sig.get('exception') or '?'}"


def live_status(s, eid, interval_ms=None, r=None, prefix=""):
    ok, st, _ = s.call("status", env=eid, **({"interval_ms": interval_ms} if interval_ms else {}))
    live = (st.get("status") or [{}])[0] if ok else {}
    note_crash(r, prefix, live)
    return live


# ---------- switches of an A/B arm ----------
# A switch passes the controller before it reaches the engine (scripts/switch-plumbing.py): the run meta
# records the arm's switches, each launch and run result names what the controller put into the engine's
# environment ("forwarded", runtime.rs forwarded_switches), and a unit whose requested switch did not arrive
# with the value the controller should forward (expected_value) is marked switch_lost and left out of A/B
# tallies (headline, diff).
SWITCH_NAME = re.compile(r"VMMATE_[A-Z0-9_]+")
SWITCH_VALUE = re.compile(r"[a-z0-9,=_]{0,32}")
SECRET_SUFFIXES = ("_KEY", "_PASSWORD", "_AUTH", "_CRED")
SECRET_WORDS = ("SECRET", "TOKEN")
REQUESTED = {}  # this run's switches that reach the engine through the controller: {name: value} (cmd_run)
SKIP, ABSENT_OK = "skip", "absent-ok"
# How the controller rewrites a switch on its way into the engine, by suffix:
#   PROCESS_SWITCHES (rustmods.rs, policy.rs child_env): always set, 1 or 0; a value other than 1/0 means
#     the flip default, which this script does not know (no compare)
#   NETNS (child_env): 0 stays 0, anything else becomes 1; VIRTUAL_ADAPTER: only 0 is forwarded; D2D: 1 becomes fx
#   the controller's own values (D3D12 from the face, the hostname, capture devices, the presenter's screen,
#     vmmate-d3d's log): whatever was asked, the controller decides (no compare)
REWRITES = {
    **{sw: lambda v: v.strip() if v.strip() in ("0", "1") else SKIP for sw in ("AUDIO", "INPUT", "GDI", "GDI_DC")},
    "NETNS": lambda v: "0" if v == "0" else "1",
    "DOTNET_WXOFF": lambda v: "0" if v == "0" else "1",
    "VIRTUAL_ADAPTER": lambda v: "0" if v == "0" else ABSENT_OK,
    # D2D (runtime.rs d2d_effective): 0 stays 0, 1 becomes fx, ours/fx themselves, anything else the default
    "D2D": lambda v: {"0": "0", "1": "fx", "fx": "fx", "ours": "ours"}.get(v.strip(), SKIP),
    # VSYNC (runtime.rs): off and observe arrive as themselves; real is the default under platform-defaults
    # (vsync_forward sends nothing), and main forwards 0 and virtual not at all (the engine's off either way)
    "VSYNC": lambda v: {"off": "off", "observe": "observe"}.get(v.strip(), ABSENT_OK),
    **{sw: lambda v: SKIP for sw in ("D3D12", "HOSTNAME", "CAPTURE", "DEVICES", "SCREEN", "SCREEN_DPI", "SCREEN_WORK",
                                     "PRESENTED", "D3D_LOG")},
}


def suffix_of(name):
    return name.split("_", 1)[1]


def is_secret(name):
    return name.endswith(SECRET_SUFFIXES) or any(w in name for w in SECRET_WORDS)


def switches_of(environ):
    """{name: value} of the VMMATE_* variables in environ; a value outside [a-z0-9,=_] or over
    32 bytes, and any value of a secret's name (*_KEY, *_PASSWORD, *_AUTH, *_CRED, *SECRET*, *TOKEN*), is
    recorded as "*"."""
    return {k: (v if SWITCH_VALUE.fullmatch(v) and not is_secret(k) else "*") for k, v in sorted(environ.items())
            if SWITCH_NAME.fullmatch(k)}


def engine_switches():
    """Names an engine-side crate reads and the controller is meant to forward (scripts/switch-plumbing.py
    over this checkout: forwarded, known misses and misses; not the allow file's deliberate ones nor names
    the engine sets itself), or None."""
    try:
        import importlib.util
        spec = importlib.util.spec_from_file_location("switch_plumbing", os.path.join(HERE, "switch-plumbing.py"))
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        allow = os.path.join(ROOT, mod.ALLOW)
        tree = mod.Tree()
        res = mod.check(tree, open(allow).read() if os.path.exists(allow) else "")
        whys = {}
        for n, ws in mod.controller_forwards(tree)["all_sources"].items():
            whys.setdefault(suffix_of(n), []).extend(ws)
        D3D_FACE.update(k for k, ws in whys.items() if all(w.startswith("runtime.rs forward_d3d_profile") for w in ws))
        return set(res["forwarded"]) | set(res["known_miss"]) | set(res["missing"])
    except Exception as e:
        log(f"switch-plumbing unavailable ({type(e).__name__}: {e}): no switch_lost marks this run")
        return None


CHECKED = {"PERFMODE", "DOTNET_WXOFF"}  # always checked, whatever switch-plumbing lists: a lost mode/switch makes the unit unscored
# suffixes the controller forwards only with a Direct3D face (runtime.rs forward_d3d_profile, called from the D3D9/11/12
# overrides of a launch) and by no other path (not D2D, which forward_d2d_route forwards too): every Direct3D override
# path also sets VMMATE_D3D_LOG (recorded in out["forwarded"]), so a console unit's
# `run` requires them only when got_d3d_face(out) sees D3D_LOG (falling back to gpu_imports when "forwarded" is absent;
# engine_switches fills this set)
D3D_FACE = set()


def requested_switches(switches, engine):
    """{name: value} of the switches of this arm that must reach the engine."""
    if not engine:
        return {}
    read = {suffix_of(n) for n in engine} | CHECKED
    return {n: switches[n] for n in sorted(switches) if suffix_of(n) in read}


def expected_value(name, value):
    """The value the controller should forward for a requested switch (REWRITES), SKIP or ABSENT_OK."""
    rule = REWRITES.get(suffix_of(name))
    return rule(value) if rule else value


def switch_lost(requested, out):
    """The requested switches the controller did not forward with the expected value ("*" on either side:
    no value compare), or None when the result has no "forwarded" (a controller older than the record)."""
    fw = out.get("forwarded") if isinstance(out, dict) else None
    if not isinstance(fw, dict):
        return None
    have = {suffix_of(n): v for n, v in fw.items() if isinstance(n, str) and SWITCH_NAME.fullmatch(n)}
    lost = []
    for n, v in sorted(requested.items()):
        got = have.get(suffix_of(n))
        if suffix_of(n) == "PERFMODE":  # off may go unforwarded (a controller without modes is native); a mode must arrive as itself
            try:
                want = perfmode.parse_mode(v) if v != "*" else None
                seen = perfmode.parse_mode(got) if got not in (None, "*") else got
            except ValueError:
                lost.append(n)
                continue
            if not ((seen is None and want == "off") or seen == "*" or (want is None and seen is not None) or (seen is not None and seen == want)):
                lost.append(n)
            continue
        exp = expected_value(n, v)
        if exp == ABSENT_OK:
            continue
        if got is None or (exp != SKIP and "*" not in (exp, got) and got != exp):
            lost.append(n)
    return lost


def got_d3d_face(out, fallback=False):
    """Whether a run/launch got a Direct3D override: compat-v1 asks for per-launch D3D diagnostics
    through VMMATE_D3D_DIAG=1 (session()), so every Direct3D override path sets VMMATE_D3D_LOG
    (recorded in out["forwarded"]). A run with VMMATE_D3D_DIAG=0
    has no D3D_LOG marker, so its D3D face cannot be proven. When "forwarded" is absent (an older
    controller), returns fallback."""
    fw = out.get("forwarded") if isinstance(out, dict) else None
    if not isinstance(fw, dict):
        return bool(fallback)
    return any(isinstance(n, str) and SWITCH_NAME.fullmatch(n) and suffix_of(n) == "D3D_LOG" for n in fw)


D3D_FACE_DLLS = re.compile(r"(?i)\b(d3d9|d3d11|d3d12|dxgi)\.dll\b")


def imports_d3d_directly(gpu_imports):
    """Whether gpu_imports ("<module>: <dll>" lines) name d3d9, d3d11, d3d12 or dxgi itself (not only d3dcompiler):
    such a launch should get a Direct3D override, so one without D3D_LOG is flagged d3d_face_missing (row 704 L1)."""
    return any(D3D_FACE_DLLS.search(str(g).split(":", 1)[-1]) for g in (gpu_imports or []))


def note_forwarded(s, r, out, d3d_face=True):
    if s.runtime != "vmmate":
        return
    fw = out.get("forwarded") if isinstance(out, dict) else None
    if isinstance(fw, dict):
        wx = fw.get("DOTNET_EnableWriteXorExecute")
        val = "absent" if wx is None else str(wx)
        r["dotnet_wx"] = sorted(set(r.get("dotnet_wx", [])) | {val})
    if not REQUESTED:
        return
    lost = switch_lost(REQUESTED if d3d_face else {n: v for n, v in REQUESTED.items() if suffix_of(n) not in D3D_FACE}, out)
    if lost is None:
        r["forwarded_unknown"] = True
    elif lost:
        r["switch_lost"] = sorted(set(r.get("switch_lost", [])) | set(lost))


def scored(r):
    """A result that counts in A/B tallies: every switch its arm asked for reached the engine (no switch_lost), and
    its environment had this controller's Direct3D DLLs (no stale_dlls), and its controller lacked nothing outside a
    COMPAT_ALLOW_PARTIAL class (compat.partial_refused: a run under =1 admitted any missing file)."""
    return bool(r) and not r.get("switch_lost") and not r.get("stale_dlls") and not compat.partial_refused(r)


def launch_to_window(s, app, eid, exe, r, prefix, display):
    """Launch; wait for the main window (dismissing first-run dialogs). Returns (win, t0) or (None, t0)
    with r's verdict/stage set."""
    t0 = time.monotonic()
    r[prefix + "launched_ms"] = int(time.time() * 1000)
    gfx = {k: os.environ.get("VMMATE_" + k.upper(), app[k]) for k in ("d3d11", "d3d9") if app.get(k)} if s.runtime == "vmmate" else {}
    call = s.call
    if "_binding" in app:
        deadline = t0 + app.get("ready_s", 45)
        call = lambda tool, **kw: _ready_call(s, deadline, tool, **kw)
    ok, out, _ = call("launch", env=eid, exe=exe, args=app.get("args", []), ready_ms=1500,
                        display=app.get("display", display), **gfx, **compat.locale_arg(app))
    if not ok:
        err = out.get("error", {})
        r[prefix + "launch_error"] = (err.get("kind", "?") + ": " + err.get("message", ""))[:400]
        r[prefix + "gaps"] = gaps_of(err.get("report") or {})
        note_crash(r, prefix, out)
        return None, t0
    note_crash(r, prefix, out)
    r[prefix + "run_id"] = out.get("run")  # its engine log: d3d_record
    note_forwarded(s, r, out)
    if "_binding" in app:
        binding = app["_binding"] = {}
        wins = out.get("windows")
        if isinstance(wins, list) and all(isinstance(w, dict) for w in wins):
            _ready_pick(app, wins, binding, False)
        else:
            binding["windows_error"] = binding["blocked"] = "launch windows unavailable"
        if app["id"] == "mpchc" and not binding.get("pid"):
            binding.setdefault("blocked", "unresolved: launch returned no uniquely branded player")
        win = _ready_wait(s, eid, app, binding, deadline, bool(prefix))
        if win is None:
            r[prefix + "readiness"] = binding.get("blocked", "no unique responsive window within readiness budget")
            if binding.get("windows_error"):
                r[prefix + "windows_error"] = binding["windows_error"]
            return None, t0
        r[prefix + "window_s"] = round(time.monotonic() - t0, 2)
        r[prefix + "main_window"] = window_evidence(win)
        return win, t0
    pending = [dict(st, _re=re.compile(st["window"], re.I)) for st in app.get("dismiss", [])]
    pat = re.compile(app["check"]["window"], re.I)
    ctl = re.compile(app["check"]["control"], re.I) if app["check"].get("control") else None
    deadline = t0 + app.get("ready_s", 45)
    win, wins = None, []
    answered = set()  # a dialog is answered once: the next step waits for the next window
    failed = 0
    while time.monotonic() < deadline:
        wins = windows(s, eid)
        failed = failed + 1 if s.windows_error else 0
        if failed >= 8:  # the controller cannot list windows (8 failed calls in a row): stop waiting
            break
        pressed = False
        # one dismiss step per poll, in order of the list: dialogs that follow each other under the
        # same title (Anki's language list, then its Yes/No) get their own answers; a step with
        # "same_window" also answers a window already answered (a wizard's next page keeps its hwnd:
        # Winamp's first-run setup)
        for st in list(pending):
            hit = next((x for x in wins if x.get("visible", True) and (x["hwnd"] not in answered or st.get("same_window"))
                        and st["_re"].search(x.get("title", ""))), None)
            if hit and dismiss(s, eid, st, hit):
                r.setdefault("dismissed", []).append(hit["title"])
                answered.add(hit["hwnd"])
                pending.remove(st)
                pressed = True
                break
        if pressed:
            time.sleep(0.5)
            continue
        cand = [x for x in wins if x.get("title") and pat.search(x["title"]) and x.get("visible", True)]
        if cand and ctl:
            cand = [x for x in cand if not x.get("hung") and compat.has_control(s, eid, x["hwnd"], ctl)]
        if cand:
            win = max(cand, key=area)
            r[prefix + "window_s"] = round(time.monotonic() - t0, 2)
            r[prefix + "main_window"] = window_evidence(win)  # the error-box rule's launch evidence (errorbox.py)
            break
        live = live_status(s, eid, r=r, prefix=prefix)
        if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
            # a launcher may hand off: give the real app a moment
            time.sleep(1)
            if not any(pat.search(x.get("title") or "") for x in windows(s, eid)):
                r[prefix + "exited_early"] = True
                break
        time.sleep(0.25)
    if not win:
        r[prefix + "seen"] = [x.get("title") for x in wins if x.get("title")][:8]
        # what the windows it did see say (an error box instead of the main window: Anki's "Error")
        texts = {}
        for x in [x for x in wins if x.get("visible", True) and x.get("title")][:2]:
            t = " | ".join(p.strip() for p in all_text(s, eid, x["hwnd"]).splitlines() if p.strip())
            if t:
                texts[x["title"]] = t[:400]
        if texts:
            r[prefix + "seen_text"] = texts
        # the controller could not list windows (it gave up after 8 failures in a row); an app that
        # exited early is graded on that, whatever a windows call said after it was gone
        if failed >= 8 and not r.get(prefix + "exited_early") and getattr(s, "windows_error", None):
            r[prefix + "windows_error"] = s.windows_error
        live = live_status(s, eid, r=r, prefix=prefix)
        r[prefix + "gaps"] = gaps_of(live)
    return win, t0


def window_evidence(x):
    """A window of the controller's list as error-box evidence (errorbox.summary), its title cleaned."""
    return dict(errorbox.summary(x), title=clean_text(x.get("title") or "", GAP_MAX))


def probe_window(s, eid, ev):
    """Add a suspicious window's children ({class, visible}), visible button captions (any toolkit's button class:
    errorbox.is_button) and visible text to its evidence: controls and read_text, 2 controller calls. controls_ok and
    text_ok say whether each answered (evidence can differ per arm: a 32-bit app's text on the native arm64 engine is
    read through the 64-bit helper); a failed controls call is probe_error, which never makes a window a box."""
    ok, cs, _ = s.call("controls", env=eid, hwnd=ev["hwnd"])
    ctl = [c for c in (cs.get("controls", []) if ok and isinstance(cs.get("controls"), list) else []) if isinstance(c, dict)]
    ev["controls_ok"] = bool(ok)
    texts = []
    if ok:
        ev["controls"] = [dict({"class": clean_text(c.get("class") or "", 60), "visible": c.get("visible", True) is not False},
                               **({"checked": c["checked"] is True} if "checked" in c else {})) for c in ctl][:30]
        vis = [c for c in ctl if c.get("visible", True) is not False]
        # a check box or radio button (the helper's checked field: "Do not show again") is not an answer of the box
        ev["buttons"] = [clean_text((c.get("title") or "").replace("&", ""), 40) for c in vis
                         if errorbox.is_button(c.get("class")) and "checked" not in c][:8]
        texts = [c.get("title") for c in vis if re.search(r"static|syslink|label", c.get("class") or "", re.I)
                 and isinstance(c.get("title"), str) and c.get("title")]
    else:
        e = cs.get("error") if isinstance(cs, dict) else None
        ev["probe_error"] = clean_text("controls: " + ((e.get("kind", "?") + ": " + e.get("message", "")) if isinstance(e, dict) else "failed"), 200)
    ok, rt, _ = s.call("read_text", env=eid, hwnd=ev["hwnd"])
    ev["text_ok"] = bool(ok)
    if ok and isinstance(rt.get("texts"), list):
        texts += [t.get("text") for t in rt["texts"] if isinstance(t, dict) and isinstance(t.get("text"), str) and t.get("text")]
    if texts:
        ev["text"] = clean_text(" | ".join(dict.fromkeys(t.strip() for t in texts if t.strip())), errorbox.TEXT_MAX)


def note_hold(s, eid, app, r, main, wins):
    """The end of the hold as error-box evidence (errorbox.grade): the main window (hold_main) and up to 8 top-level
    windows in z-order (hold_windows, topmost first); at most 2 suspicious ones probed (errorbox.suspicious), so a
    normal app costs no extra call."""
    ev = [e for e in (window_evidence(x) for x in wins) if errorbox.counted(e)][:8]
    m = next((e for e in ev if e["hwnd"] == main.get("hwnd")), None) or window_evidence(main)
    probed = 0
    for e in [m] + [e for e in ev if e["hwnd"] != m["hwnd"]]:
        if probed < 2 and errorbox.suspicious(app, e):
            probe_window(s, eid, e)
            probed += 1
    r["hold_main"] = m
    r["hold_windows"] = ev


def dismiss(s, eid, step, hit):
    """A first-run dialog step: a button by caption, a click point, or a key (toolkits without child
    windows: Qt, GTK, Electron)."""
    if "key" in step:
        s.call("key", env=eid, hwnd=hit["hwnd"], key=step["key"])
        return True
    if step.get("close"):
        # its title bar's close box, as a person closes a welcome window (WM_CLOSE)
        s.call("close", env=eid, hwnd=hit["hwnd"], sync=True, sync_timeout_ms=3000)
        return True
    return compat.press_dismiss(s, eid, step, hit)


def close_app(s, eid, app, win, dialogs=None, shot_path=None, answers=None):
    """WM_CLOSE the main window, answer 'save changes?' with No / Don't save, wait for the exit.
    dialogs: a list that gets the title of every other window answered or closed on the way (an error
    or crash dialog that came up at exit is visible in the result, not answered away unseen); windows
    the app definition expects (its `dismiss` and `close_answer` steps) and its own main-window titles
    are not listed. shot_path: where a screenshot of the window still up after CLOSE_S goes (the result
    names it as `shot`), so a question drawn inside the window shows in the record. answers: a list that gets
    the second (from the close) of every main-window `close_answer`, so an app that needs a repeated answer shows."""
    if "_binding" in app:
        start = time.monotonic()
        end = start + CLOSE_S
        target = _pick_live(s, eid, app, app["_binding"], end, True)
        if target is None or (target["pid"], target["hwnd"]) != (win["pid"], win["hwnd"]):
            return False, "bound document no longer available"
        rem = end - time.monotonic()
        if s.timeout is not None:
            rem = min(rem, s.timeout)
        sync_ms = min(5000, int((rem - 0.25) * 1000))
        if sync_ms <= 0:
            return False, "close budget exhausted"
        ok, _, _ = _ready_call(s, end, "close", env=eid, hwnd=target["hwnd"], sync=True, sync_timeout_ms=sync_ms)
        while ok and time.monotonic() < end:
            ok, out, _ = _ready_call(s, end, "status", env=eid)
            live = (out.get("status") or [{}])[0] if ok else {}
            if live.get("state") in ("exited", "quiesced") or ("live_run" in live and live["live_run"] is None):
                return True, round(time.monotonic() - start, 2)
            left = end - time.monotonic()
            if ok and left > 0:
                time.sleep(min(0.5, left))
        return False, "close unconfirmed; dialog input disabled"
    pat = app["check"]["window"]
    w0 = win.get("hwnd")
    noted = set()

    def note(x):
        t = x.get("title") or ""
        if re.search(pat, t, re.I) and not ERROR_TITLE.search(re.sub(pat, "", t, flags=re.I)):
            # a main window of the app ("ErrorLog", "Crash Bandicoot"), not a dialog; an error word
            # outside the app's name still counts ("ShareX - Crash report", "HandBrake Error")
            return
        if dialogs is not None and x.get("hwnd") not in noted:
            noted.add(x.get("hwnd"))
            dialogs.append(x.get("title") or x.get("class") or "")
    # A first-run window still up over the main window (a welcome or "getting started" window that
    # came after the main window, so the launch wait never answered it): answered as at launch
    # (`dismiss`), as a person does before closing the app. A modal one makes the main window ignore
    # WM_CLOSE (rc6 QA close hangs, docs/compat/close-hangs-rc6-20261028.md).
    for st in app.get("dismiss", []):
        hit = next((x for x in windows(s, eid) if x.get("visible", True) and x.get("hwnd") != w0
                    and re.search(st["window"], x.get("title") or "", re.I)), None)
        if hit and dismiss(s, eid, st, hit):
            time.sleep(0.5)
    s.call("close", env=eid, hwnd=win["hwnd"], sync=True, sync_timeout_ms=5000)
    t = time.monotonic()
    # the app's answer to a question it draws inside its own window (`close_answer` with "main":
    # Tux Paint's "Do you really want to quit?" is drawn by SDL in the main window: a click on its "Yes")
    mains = [st for st in app.get("close_answer", []) if st.get("main")]

    def answer_main():
        if answers is not None:
            answers.append(round(time.monotonic() - t, 1))
        for st in mains:
            if "click" in st:
                x, y = st["click"]
                s.call("click", env=eid, hwnd=win["hwnd"], x=x, y=y, sync=True)
            for k in st.get("keys", []):
                s.call("key", env=eid, hwnd=win["hwnd"], key=k, sync=True)
    if mains:
        time.sleep(max(st.get("after_s", 1.5) for st in mains))
        answer_main()
    # under load the question can be drawn after the first answer: answered again while the main window is up
    retries = [6.0, 12.0] if mains else []
    closed_once, answered = set(), set()
    while time.monotonic() - t < CLOSE_S:
        live = live_status(s, eid)
        if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
            return True, round(time.monotonic() - t, 2)
        # the app's processes are gone and nothing shows, though the run is not over: CrossOver's launcher
        # (and a wineserver's linger) outlive the app; that is the app's clean exit all the same
        app_procs = (live.get("usage") or {}).get("roles", {}).get("app", {}).get("processes")
        if app_procs == 0 and not windows(s, eid):
            return True, round(time.monotonic() - t, 2)
        for x in windows(s, eid):
            if w0 is not None and x.get("hwnd") == w0 or x.get("hwnd") in answered:
                continue
            # the app's own answer to a dialog its close brings up (`close_answer`: keys for a toolkit
            # without child windows, e.g. Audacity 4's QML "Unsaved changes": Tab, Right = Don't save, Space)
            st = next((a for a in app.get("close_answer", []) if not a.get("main")
                       and re.search(a["window"], x.get("title") or "", re.I)), None)
            if st:
                answered.add(x.get("hwnd"))
                for k in st.get("keys", []):
                    s.call("key", env=eid, hwnd=x["hwnd"], key=k, sync=True)
                    time.sleep(0.3)
                if st.get("button"):
                    press(s, eid, x, st["button"])
                break
            # "Exit <app>?" / "Confirm exit": the question is whether to exit, so yes; elsewhere
            # (save changes?) no / don't save
            pat_btn = (r"^(yes|exit|quit|ok)$" if exit_question(s, eid, x)
                       else r"^(no|don'?t save|do not save|discard|close|exit|quit|yes, exit|ok)$")
            if press(s, eid, x, pat_btn):
                note(x)
                break
            if time.monotonic() - t > 3:
                note(x)
                # a dialog of a toolkit without child windows (Qt, GTK, Electron): Escape answers it
                s.call("key", env=eid, hwnd=x["hwnd"], key="escape")
                if x.get("hwnd") not in closed_once and x.get("visible", True) and time.monotonic() - t > 4:
                    # still up: its close box once (GTK dialogs take no Escape sent to their window;
                    # HomeBank's "Welcome", BleachBit's "Font check")
                    closed_once.add(x.get("hwnd"))
                    s.call("close", env=eid, hwnd=x["hwnd"])
        w = find_win(s, eid, pat)
        if w and retries and time.monotonic() - t > retries[0]:
            retries.pop(0)
            answer_main()
        if w and time.monotonic() - t > CLOSE_S / 2:
            s.call("close", env=eid, hwnd=w["hwnd"])
        time.sleep(0.5)
    live = live_status(s, eid)
    wins = windows(s, eid)
    out = {"windows_left": [x.get("title") or x.get("class") for x in wins][:6], "state": live.get("state"),
           "procs": (live.get("usage") or {}).get("roles", {}).get("app", {}).get("processes"), "load1": round(load1(), 2)}
    up = find_win(s, eid, pat) or next((x for x in wins if x.get("visible", True)), None)
    if shot_path and up:
        out["shot"] = shot(s, eid, up["hwnd"], shot_path)
    return False, out


def stop_env(s, eid):
    try:
        s.cleanup_call("stop", timeout=120, env=eid)
    except compat.SessionError:
        pass


def setup_wait(st):
    """The run call's wait_children for a silent setup whose suite entry sets setup.wait_children: "install", the
    controller's install rule: the setup's own hand-over copies and msiexec are waited for, not the services
    and programs a finished install leaves running (DYMO Label's PnP service and printing host, Bonjour)."""
    return {"wait_children": "install"} if st.get("wait_children") else {}


def setup_timeout_ms(st):
    """How long the silent setup may run: the suite entry's setup.timeout_ms when it sets one (600000 for DYMO: its
    install ends after about 265 s on ref1 r58, most of it the MSI's DYMO.DLS.Printing.Host.exe /x step), else SETUP_TIMEOUT_MS."""
    return st.get("timeout_ms") or SETUP_TIMEOUT_MS


SETUP_EVIDENCE_LEAD_S = 20  # how long before a setup's timeout_ms its windows and log are recorded
SETUP_EVIDENCE_SESSION = None  # the evidence session's opener (session); the selftest fakes it
SETUP_EVIDENCE_CALL_S = 30  # bound on each call of the evidence session


def setup_timeout_evidence(runtime, eid, drive_c, out, wait_s, done, open_session=None):
    """At a setup's timeout_ms the controller stops every process of the run (the run ends Quiesced: no process left)
    and the environment goes with the result, so a hung installer left nothing to read (TreeSize 4.8.1, 15 Nov: its
    children sat in madExcept dialogs). Unless the setup ends first (done), wait_s after it started a second session
    (a reader: the controller lets it read windows while the first holds the env) records the env's windows
    (errorbox.summary plus pid), the processes that own them (a second controller has no list of windowless
    processes) and the tail of the installer's own log
    (C:\\compat\\setup.log) into the list out; the first session is busy in its run call. The caller copies it into
    the result only after this thread ended, so a hung read never races the result's writes; each call is bounded to
    SETUP_EVIDENCE_CALL_S."""
    if done.wait(max(wait_s, 1)):
        return
    ev = {"at_s": round(wait_s)}
    try:
        s2 = (open_session or session)(runtime, os.path.join(WORK, f"setup-evidence-{eid}.err"))
        s2.timeout = SETUP_EVIDENCE_CALL_S
    except Exception as e:  # noqa: BLE001
        out.append(dict(ev, error=str(e)[:200]))
        return
    try:
        ok, w, _ = s2.call("windows", env=eid)
        if ok:
            wins = [dict(errorbox.summary(x), pid=x.get("pid")) for x in (w.get("windows") or []) if isinstance(x, dict)]
            ev["windows"] = wins[:40]
            pids = {}
            for x in wins:
                pids[x["pid"]] = pids.get(x["pid"], 0) + 1
            ev["processes"] = [{"pid": p, "windows": n} for p, n in pids.items()]
        else:
            ev["error"] = json.dumps(w)[:300]
    except Exception as e:  # noqa: BLE001
        ev["error"] = str(e)[:200]
    finally:
        with contextlib.suppress(Exception):
            s2.close(grace=10)
    ev["setup_log"] = setup_log_raw(drive_c)
    out.append(ev)


def setup_log_raw(drive_c, cap=4000):
    """The last cap characters of the installer's own log (C:\\compat\\setup.log), control characters replaced, or None."""
    p = os.path.join(drive_c, "compat", "setup.log")
    try:
        with open(p, "rb") as f:
            bom = f.read(2)
            wide = bom in (b"\xff\xfe", b"\xfe\xff")
            size = f.seek(0, os.SEEK_END)
            start = max(size - 16 * cap, 2 if wide else 0)
            f.seek(start & ~1 if wide else start)
            raw = f.read()
    except OSError:
        return None
    txt = raw.decode("utf-16-le" if bom == b"\xff\xfe" else "utf-16-be", "replace") if wide else raw.decode("utf-8", "replace")
    return CTRL_CHARS.sub("?", txt[-cap:])


def install_app(s, app, runtime, eid, drive_c, r):
    """Download, install, set up, locate. Returns the exe (C:\\ path) or None with r set."""
    try:
        src = compat.fetch(app)
        if app["kind"] == "zip":
            src = compat.extract(app, src)
        elif app["kind"] == "inno":
            src = compat.extract_inno(app, src)
    except Exception as e:  # noqa: BLE001
        r.update(verdict="not_run", stage="download", reason=f"download: {e}"[:400])
        return None
    ok, ins, _ = s.call("install", env=eid, path=SAMPLES, dest=GUEST_SAMPLES)
    if not ok:
        r.update(verdict="not_run", stage="samples", reason=json.dumps(ins)[:300])
        return None
    t = time.monotonic()
    if app["kind"] == "7z-sfx":
        dest = f"C:\\apps\\{app['id']}"
        ok, ins, _ = s.call("install", env=eid, path=src, dest=dest, unpack="7z", sha256=app["sha256"])
    else:
        dest = f"C:\\apps\\{app['id']}" + ("" if app["kind"] in ("zip", "inno") else "\\" + os.path.basename(src))
        ok, ins, _ = compat.install_tree(s, eid, src, dest)
    if not ok:
        r.update(verdict="fails", stage="install", reason=json.dumps(ins)[:400])
        return None
    for extra in app.get("extras", []):
        ok, ins, _ = compat.install_tree(s, eid, compat.extract(extra, compat.fetch(extra)), f"C:\\apps\\{extra['id']}")
        if not ok:
            r.update(verdict="fails", stage="install", reason=f"{extra['id']}: " + json.dumps(ins)[:300])
            return None
    for f in app.get("files", []):
        ok, ins, _ = s.call("install", env=eid, path=os.path.join(ROOT, f["src"]), dest=compat.guest_path(f["dest"], drive_c))
        if not ok:
            r.update(verdict="fails", stage="install", reason=f"{f['src']}: " + json.dumps(ins)[:300])
            return None
    for dep in app.get("deps", []):
        if runtime != "vmmate":
            r.setdefault("notes", []).append(f"dependency {dep} installed only on vmmate (install_dependency)")
            continue
        ok, out, _ = s.call("install_dependency", env=eid, dependency=dep, allow_pending_pin=True)
        if not ok:
            r.update(verdict="fails", stage="dependency", reason=f"{dep}: " + json.dumps(out)[:300])
            return None
    for pre in app.get("pre", []):
        # another pinned installer the app needs first (a runtime: .NET Desktop, VC++), run silently
        try:
            psrc = compat.fetch(pre)
        except Exception as e:  # noqa: BLE001
            r.update(verdict="not_run", stage="download", reason=f"{pre['id']}: {e}"[:300])
            return None
        pdest = f"C:\\apps\\{pre['id']}\\" + os.path.basename(psrc)
        ok, ins, _ = s.call("install", env=eid, path=psrc, dest=pdest)
        exe, args = (("C:\\windows\\system32\\msiexec.exe", ["/i", pdest, "/qn", "/norestart"]) if pre.get("msi")
                     else (pdest, pre.get("args", [])))
        ok, out, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=pre.get("timeout_ms", 600000))
        r.setdefault("pre", {})[pre["id"]] = {"ok": ok, "exit_code": out.get("exit_code") if ok else None}
        if not ok:
            r.update(verdict="fails", stage="setup", reason=f"{pre['id']}: " + json.dumps(out)[:400])
            return None
    if "setup" in app:
        st = app["setup"]
        if st.get("msi"):
            exe, args = "C:\\windows\\system32\\msiexec.exe", ["/i", dest, "/qn", "/norestart"] + st.get("args", [])
        elif st.get("exe"):
            exe, args = dest + "\\" + st["exe"], st.get("args", [])
        else:
            exe, args = dest, st.get("args", [])
        # the installer's own log, for the evidence when it fails (MSI verbose log, Inno /LOG)
        setup_log = "C:\\compat\\setup.log"
        if st.get("msi"):
            args = args + ["/l*v", setup_log]
        elif app.get("installer") == "inno":
            args = args + [f"/LOG={setup_log}"]
        if st.get("drive"):
            ok, out, _ = s.call("launch", env=eid, exe=exe, args=args, ready_ms=30000)
            if ok:
                r["setup_pressed"] = compat.drive_installer(s, eid, st, r, setup_timeout_ms(st) / 1000)
                stop_env(s, eid)
                out = {"exit_code": None}
        else:
            # wait_children: an installer that hands over to a copy of itself and exits (InstallShield's
            # self-extractor) keeps the environment until that copy ends
            done, evidence = threading.Event(), []
            wait_s = setup_timeout_ms(st) / 1000 - SETUP_EVIDENCE_LEAD_S
            watch = threading.Thread(target=setup_timeout_evidence, daemon=True,
                                     args=(runtime, eid, drive_c, evidence, wait_s, done, SETUP_EVIDENCE_SESSION))
            if runtime.split("=", 1)[0] not in DESKTOP_RUNTIMES and wait_s >= SETUP_EVIDENCE_LEAD_S:
                watch.start()
            try:
                ok, out, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=setup_timeout_ms(st), display="headless",
                                    **setup_wait(st))
                if not ok and setup_wait(st) and "wait_children" in json.dumps(out):
                    # an older controller takes only a boolean: it refuses "install" before anything
                    # runs, and its true waits for every process the setup left (an older A/B arm)
                    r["setup_wait_children"] = True
                    ok, out, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=setup_timeout_ms(st),
                                        display="headless", wait_children=True)
            finally:
                done.set()
                if watch.is_alive():
                    watch.join(timeout=2 * SETUP_EVIDENCE_CALL_S + 20)
                if evidence and not watch.is_alive():
                    r["setup_timeout_evidence"] = evidence[0]
            if out.get("children"):
                r["setup_children"] = out["children"]
            if ok and out.get("children") == "left_at_timeout":
                # the hand-over copy was still installing when timeout_ms ran out: not a finished install
                r.update(verdict="fails", stage="setup", reason=f"installer's children still running at timeout_ms ({setup_timeout_ms(st)} ms)")
                return None
        r["setup_s"] = round(time.monotonic() - t, 1)
        if not ok:
            r["setup_log_tail"] = setup_log_tail(drive_c)
            r.update(verdict="fails", stage="setup", reason=json.dumps(out)[:600])
            return None
        r["setup_exit"] = out.get("exit_code")
        if out.get("exit_code_source"):
            r["setup_exit_source"] = out["exit_code_source"]  # "nt": full Windows code; "unix_low_byte": 8 bits
        # 3010 ERROR_SUCCESS_REBOOT_REQUIRED, 1641 ERROR_SUCCESS_RESTART_REQUIRED: installed, reboot asked
        if out.get("exit_code") in REBOOT_OK:
            r["setup_reboot_requested"] = True
        ok_codes = st.get("ok_exit", [0, None, *REBOOT_OK])
        if out.get("exit_code") not in ok_codes and not st.get("ignore_exit"):
            r["setup_note"] = f"installer exit code {out.get('exit_code')}"
        stop_env(s, eid)  # an installer's leftovers (a launched app, msiexec server) end here
    exe = compat.find_exe(drive_c, app["exe"], app.get("exe_under"), prefer=app.get("prefer", app["id"]))
    if not exe and "setup" in app:
        r["setup_log_tail"] = setup_log_tail(drive_c)
        r.update(verdict="fails", stage="locate" if "setup" not in app else "setup",
                 reason=f"{app['exe']} not found after install" + (f" (installer exit code {r.get('setup_exit')})" if "setup" in app else ""))
        return None
    r["exe"] = exe
    r["install_s"] = round(time.monotonic() - t, 1)
    return exe


# A DLL an app looks for at run time and does without (an optional plugin: Pidgin's perl520.dll, calibre's Qt6Pdf.dll,
# LMMS's VST bridge) shows as missing_dll in the engine log, as it would on Windows without that plugin: not a gap.
# Static import gaps (check_imports) and crashes still count.
OPTIONAL_PROBES = {"missing_dll"}


def regrade(r):
    """Apply the current grading rules to a stored result (cmd_regrade): drop 'engine' gaps that are only
    optional-DLL probes. Returns True if the result changed."""
    gl = r.get("gap_list") or []
    keep = []
    for g in gl:
        if g["kind"] == "engine":
            sev = [x for x in (r.get("gaps") or []) if x.split(":")[0] in compat.SEVERE - OPTIONAL_PROBES]
            if not sev:
                continue
        keep.append(g)
    if len(keep) == len(gl):
        return False
    r["gap_list"] = keep
    r["regraded"] = "optional-DLL probes are not gaps (2026-10-29)"
    if r.get("verdict") == "works_with_gaps" and not keep:
        r["verdict"] = "works"
        r.pop("reason", None)
    elif keep and r.get("stage") != "error_box":  # an error box's reason names the box, not the gaps
        r["reason"] = "; ".join(g["what"] for g in keep)[:600]
    return True


def regrade_error_box(app, r, runtime):
    """The error-box rule on a stored result that passed: a run graded works or works_with_gaps whose main
    window was the app's own error box fails at stage error_box, as a live run of check_gui grades it now (records
    from before the rule, 2026-11-12: Blender's "Unsupported Graphics Card Configuration" was graded works).
    Returns True if the result changed."""
    if not ERRORBOX or app is None or r.get("verdict") not in ("works", "works_with_gaps"):
        return False
    eb, _, _ = errorbox.grade(app, r, offline=runtime == "vmmate")
    if not eb:
        return False
    fail_error_box(r, eb)
    r["regraded"] = "; ".join(filter(None, (r.get("regraded"), "its main window is the app's own error box (2026-11-13)")))
    return True


def cmd_regrade(argv):
    """Re-apply the grading rules to results files (all runtimes; recorded per result as `regraded`)."""
    apps = {a["id"]: a for a in suite()}
    for f in sorted(os.listdir(OUTDIR)):
        if not f.endswith(".json") or f.endswith("-stability.json"):
            continue
        p = os.path.join(OUTDIR, f)
        d = json.load(open(p))
        n = sum(regrade(r) | regrade_error_box(apps.get(r.get("id")), r, d.get("runtime")) for r in d["results"])
        clean = portable(d)
        if n or clean != d:
            json.dump(clean, open(p, "w"), indent=1)
        print(f, n, "regraded")


def setup_log_tail(drive_c):
    """The last error-looking lines of the installer's own log (C:\\compat\\setup.log), UTF-16 (MSI) or UTF-8 (Inno)."""
    p = os.path.join(drive_c, "compat", "setup.log")
    try:
        raw = open(p, "rb").read()
    except OSError:
        return None
    txt = raw.decode("utf-16", "replace") if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else raw.decode("utf-8", "replace")
    lines = [l.strip() for l in txt.splitlines() if l.strip()]
    bad = [l for l in lines if re.search(r"error|fail|abort|not supported|cannot|return value 3|exit code", l, re.I)]
    return "\n".join((bad or lines)[-8:])[-1500:]


def check_cli(s, app, eid, exe, r):
    cli = app["check"]["cli"]
    for prefix in ("",) if QUICK else ("", "warm_"):
        t = time.monotonic()
        ok, out, _ = s.call("run", env=eid, exe=exe, args=cli["args"], timeout_ms=cli.get("timeout_ms", 180000))
        r[prefix + "run_s"] = round(time.monotonic() - t, 2)
        note_crash(r, prefix, out)
        if not ok:
            if not prefix:
                r.update(verdict="fails", stage="run", reason=json.dumps(out)[:600])
                r["gaps"] = gaps_of(((out.get("error") or {}) if isinstance(out.get("error"), dict) else {}).get("report") or {})
            return r
        face = got_d3d_face(out, bool(r.get("gpu_imports")))
        note_forwarded(s, r, out, d3d_face=face)
        if not face and isinstance(out.get("forwarded"), dict) and imports_d3d_directly(r.get("gpu_imports")):
            r["d3d_face_missing"] = True
        text = (out.get("output") or "") + "\n" + str(out.get("stderr") or "")
        if not prefix:
            r["exit_code"] = out.get("exit_code")
            r["gaps"] = gaps_of(out)
            r["output_tail"] = text[-400:]
            if re.search(cli["expect"], text) and out.get("exit_code") == 0:
                r["verdict"] = "works"
            else:
                r.update(verdict="fails", stage="output", reason=text[-500:])
                return r
        stop_env(s, eid)
    return r


def check_gui(s, app, eid, exe, r, outdir, runtime, display):
    win, t0 = launch_to_window(s, app, eid, exe, r, "", display)
    if not win and r.get("readiness"):
        problem = r.get("windows_error")
        r.update(verdict="harness_error" if problem else "fails", stage="window", reason=r["readiness"])
        return r
    if (not win and os.environ.get("VMMATE_CV1_WINDOW_RETRY") == "1" and RUN_MAX_LOAD is not None and not r.get("seen")
            and not any(r.get(k) for k in ("launch_error", "exited_early", "crash", "windows_error"))):
        load = load1()
        if load > RUN_MAX_LOAD:
            log(f"window stage saw no window at load {load} (max {RUN_MAX_LOAD}): stopping and launching once more")
            first = {k: r.pop(k) for k in ("launched_ms", "run_id", "seen", "seen_text", "gaps") if k in r}
            r.update(window_retry=1, window_retry_load=round(load, 2), window_retry_first=first)
            stop_env(s, eid)
            win, t0 = launch_to_window(s, app, eid, exe, r, "", display)
    if not win:
        stage = "launch" if (r.get("launch_error") or r.get("exited_early")) else "window"
        reason = r.get("launch_error") or ("exited before a window" if r.get("exited_early")
                                           else f"no window matching /{app['check']['window']}/ (saw {r.get('seen')})")
        r["log_tail"] = run_log(s, eid, r=r)
        if r.get("windows_error") and not r.get("launch_error"):
            # the controller could not list windows: no verdict on the app
            r.update(verdict="harness_error", stage=stage, reason=f"windows tool failed: {r['windows_error']}"[:500])
            return r
        r.update(verdict="fails", stage=stage, reason=reason[:500])
        return r
    r["window_title"] = win.get("title")
    # first paint
    if "_binding" in app:
        end = t0 + app.get("ready_s", 45) + 30
        binding = app["_binding"]
        while time.monotonic() < end:
            win = _ready_wait(s, eid, app, binding, end, False)
            if not win:
                break
            ok, sh, _ = _ready_call(s, end, "screenshot", env=eid, hwnd=win["hwnd"], full=False)
            if ok and _ready_detail(sh):
                r["paint_s"] = round(time.monotonic() - t0, 2)
                break
            left = end - time.monotonic()
            if left > 0:
                time.sleep(min(0.5, left))
        if _ready_error(r, binding, "window"):
            return r
        if not win or binding.get("blocked") or time.monotonic() >= end:
            r.update(verdict="fails", stage="window", reason=binding.get("blocked", "first paint unavailable"))
            return r
        path = os.path.join(outdir, f"{app['id']}-{runtime}-window.png")
        r["shot_window"] = shot(s, eid, win["hwnd"], path, deadline=end)
    else:
        while time.monotonic() - t0 < app.get("ready_s", 45) + 30:
            ok, sh, _ = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=False)
            if ok and sh.get("detail", 0) >= 0.003:
                r["paint_s"] = round(time.monotonic() - t0, 2)
                break
            if not compat.is_alive(s, eid) and not find_win(s, eid, app["check"]["window"]):
                break
            time.sleep(0.5)
        r["shot_window"] = shot(s, eid, win["hwnd"], os.path.join(outdir, f"{app['id']}-{runtime}-window.png"))
    # the real action
    t = time.monotonic()
    ok, why = run_action(s, eid, app, win, r, outdir)
    r["action_s"] = round(time.monotonic() - t, 2)
    r["action_ok"] = ok if app.get("action") else None
    if why:
        r["action_failed"] = why
    if "_binding" in app:
        if _ready_error(r, app["_binding"], "action"):
            return r
        alive = compat.is_alive(s, eid)
    else:
        w2 = find_win(s, eid, app["check"]["window"])
        alive = compat.is_alive(s, eid) or w2 is not None
        if w2:
            r["shot_action"] = shot(s, eid, w2["hwnd"], os.path.join(outdir, f"{app['id']}-{runtime}-action.png"))
            ok, sh, _ = s.call("screenshot", env=eid, hwnd=w2["hwnd"], full=False)
            r["client_detail"] = round(sh.get("detail", 0), 4) if ok else None
            if ok and unverifiable(sh):
                r["render_unverified"] = True
                r["client_detail"] = None
    # settle, idle CPU and memory
    late = None
    if alive and QUICK:
        r["gaps"] = gaps_of(live_status(s, eid, r=r))
    elif alive:
        left = HOLD_S - (time.monotonic() - t0)
        if left > 0:
            time.sleep(left)  # idle is measured from 60 s after launch (start-up tails over)
        r["idle_after_s"] = round(time.monotonic() - t0, 1)
        live = live_status(s, eid, compat.IDLE_MS, r=r)
        r.update(compat.usage_fields(live.get("usage")))
        r["idle_load"] = round(load1(), 1)
        r["gaps"] = gaps_of(live)
        alive = compat.is_alive(s, eid) or (
            "_binding" not in app and find_win(s, eid, app["check"]["window"]) is not None)
        until = app.get("alive_until_s")
        if alive and until:
            # alive as at launch and after the idle reading: the run is live OR the main window shows (a hand-off to a
            # child process keeps the window; a window hidden, sent to the tray or retitled keeps the run). A miss is
            # both gone; two misses in a row (2 s apart) end the wait, so one bad sample never grades the app. A failed
            # windows call is no sample: two in a row are a harness_error, as at launch.
            misses, werr, polls = [], 0, []
            while time.monotonic() - t0 < until:
                time.sleep(min(2.0, max(0.0, until - (time.monotonic() - t0))))
                run = compat.is_alive(s, eid)
                w = find_win(s, eid, app["check"]["window"])
                at = round(time.monotonic() - t0, 1)
                if s.windows_error:
                    werr += 1
                    if werr >= 2:
                        break
                    continue
                werr = 0
                if not run or w is None:
                    polls.append({"at_s": at, "run_live": run, "window": w is not None})
                misses = misses + [at] if not run and w is None else []
                if len(misses) >= 2:
                    alive = False
                    break
            r["alive_until_s"] = until
            if polls:
                r["alive_wait_misses"] = polls[-8:]  # polls where the run check, the window check or both failed
            if werr >= 2:
                r["log_tail"] = run_log(s, eid, r=r)
                r.update(verdict="harness_error", stage="stability",
                         reason=f"windows tool failed twice in a row during the alive_until_s wait: {s.windows_error}"[:500])
                return r
            if not alive:
                r["late_exit_s"] = misses[0]
                late = (f"the app's run ended and its main window was gone {misses[0]} s after launch (run check and window "
                        f"check both failed on two polls 2 s apart), after its idle reading and before {until} s")
    if not alive:
        r["log_tail"] = run_log(s, eid, r=r)
        r["gaps"] = gaps_of(live_status(s, eid, r=r))
        r.update(verdict="fails", stage="stability" if late or not app.get("action") else "action",
                 reason=late or (("the app exited during the action: " + (why or "")) if why else "the app exited after its window showed"))
        return r
    # hold, then close cleanly
    left = (0 if QUICK else HOLD_S) - (time.monotonic() - t0)
    if left > 0:
        time.sleep(left)
    hold = windows(s, eid, strict=True) if "_binding" in app else windows(s, eid)
    if "_binding" in app:
        binding = app["_binding"]
        if s.windows_error:
            binding["windows_error"] = s.windows_error
        if _ready_error(r, binding, "stability"):
            return r
        w3 = _ready_pick(app, hold, binding, True)
        if not w3 or w3["hwnd"] != win["hwnd"]:
            if not r["action_ok"]:
                r.update(verdict="fails", stage="action", reason=r["action_failed"])
            else:
                r.update(verdict="fails", stage="stability", reason=binding.get("blocked", "bound sample lost at hold"))
            return r
    else:
        mains = [x for x in hold if x.get("title") and x.get("visible", True) and re.search(app["check"]["window"], x["title"], re.I)]
        w3 = max(mains, key=area) if mains else win
    note_hold(s, eid, app, r, w3, [x for x in hold if x.get("visible", True)])
    close_dialogs = []
    r["close_load1"] = round(load1(), 2)
    close_answers = []
    closed, close_s = close_app(s, eid, app, w3, close_dialogs, os.path.join(outdir, f"{app['id']}-{runtime}-close-left.png"),
                                close_answers)
    if "_binding" in app and _ready_error(r, app["_binding"], "close"):
        return r
    if close_answers:
        r["close_answers"] = close_answers  # the last one is the answer the app exited on
    if not closed and app.get("close") == "keeps_running":
        closed = True  # by design: a resident script / tray app keeps running when its window closes (as on Windows)
        r["close_note"] = "keeps running after its window closes (by design)"
    elif not closed and isinstance(close_s, dict) and not close_s.get("windows_left"):
        # running on with no window at all: treated as a tray app (coordinator 2026-10-28); kept as a note for the fix list
        closed = True
        r["close_note"] = f"process keeps running without windows {CLOSE_S} s after its window closed (tray or lingering exit)"
        r["close_linger"] = close_s
    r["closed_cleanly"] = closed
    r["close_s" if closed else "close_left"] = close_s
    stop_env(s, eid)
    # warm launch
    wwin, wt0 = (True, None) if QUICK else launch_to_window(s, app, eid, exe, r, "warm_", display)
    if wwin and not QUICK:
        ok, sh, _ = s.call("screenshot", env=eid, hwnd=wwin["hwnd"], full=False)
        if isinstance(r.get("warm_main_window"), dict) and errorbox.suspicious(app, r["warm_main_window"]):
            probe_window(s, eid, r["warm_main_window"])  # a box at the second launch (errorbox.grade_warm)
        if "_binding" in app:
            if not close_app(s, eid, app, wwin, close_dialogs)[0]:
                r["warm_readiness"] = "warm close was not verified"
        else:
            close_app(s, eid, app, wwin, close_dialogs)
    if "_binding" in app and _ready_error(r, app["_binding"], "warm"):
        return r
    stop_env(s, eid)
    # verdict
    gaps = []
    # always written (an empty list too): a result without the field predates the check (cmd_diff)
    r["close_dialogs"] = close_dialogs
    if close_dialogs:
        errs = [d for d in close_dialogs if ERROR_TITLE.search(d)]
        if errs:
            gaps.append(("close_dialog", "an error dialog came up at exit: " + "; ".join(errs[:3])))
    if app.get("action") and not r.get("action_ok"):
        gaps.append(("action", "the real action failed: " + (why or "?")))
    blank = (r.get("client_detail") is not None and r["client_detail"] < 0.003)
    if blank:
        gaps.append(("render", "the window's content stays blank"))
    ri = r.get("render_image")
    if isinstance(ri, dict) and ri.get("blank"):
        gaps.append(("render_blank", f"renders come out blank (luma sd {ri.get('sd_luma')}, {ri.get('colours')} colours)"))
    if not closed:
        gaps.append(("close", f"does not exit within {CLOSE_S} s of closing its window"))
    severe = [g for g in r.get("gaps", []) if g.split(":")[0] in compat.SEVERE - OPTIONAL_PROBES]
    if severe:
        gaps.append(("engine", "engine reports " + "; ".join(severe[:3])))
    if not wwin:
        gaps.append(("warm", "second launch shows no main window"))
    elif "_binding" in app and r.get("warm_readiness"):
        gaps.append(("warm", r["warm_readiness"]))
    offline = runtime == "vmmate"  # vmmate environments are offline by default; CrossOver and WineHQ are online
    eb, eg, en = errorbox.grade(app, r, offline=offline) if ERRORBOX else (None, None, None)
    wb = errorbox.grade_warm(app, r) if ERRORBOX and not QUICK else None
    if wb and wb.get("crash") and not eb:  # the second launch crashed: never a working app
        eb, wb = wb, None
    if eg:
        gaps.append(("error_dialog", "an error message is up beside the main window: " + eg["title"]
                     + (": " + eg["text"][:160] if eg.get("text") else "")))
    if wb:
        r["warm_error_box"] = wb
        gaps.append(("warm", "second launch shows an error box: " + wb["title"] + (": " + wb["text"][:160] if wb.get("text") else "")))
    if en:
        # a box about the network alone on the offline environment: the sandbox, not the app, but listed
        r["network_notice"] = en
        gaps.append(("network_notice", "a message about the network is up (the environment is offline): " + en["title"]
                     + (": " + en["text"][:160] if en.get("text") else "")))
    if eb:
        r["gap_list"] = [{"kind": k, "what": w} for k, w in gaps]
        return fail_error_box(r, eb)
    return grade(app, r, gaps)


def fail_error_box(r, eb):
    """Grade run r as failing at stage error_box: the app's own error box instead of its window (Blender's
    "Unsupported Graphics Card Configuration")."""
    r["error_box"] = eb
    if eb.get("crash"):
        # a crash report window (madExcept, "Paint.NET Crash", winedbg's "Program Error"): the app crashed
        r.update(verdict="fails", stage="crash_window",
                 reason=(f"a crash report window instead of a working window: class {eb.get('class') or '?'} title "
                         f"{eb['title']!r} ({eb['rule']})" + (" | " + eb["text"] if eb.get("text") else ""))[:600])
        return r
    r.update(verdict="fails", stage="error_box",
             reason=("the app shows an error box instead of its window: " + eb["title"]
                     + (" | " + eb["text"] if eb.get("text") else ""))[:600])
    if eb.get("network"):
        # the box names the network on an offline environment: needs_network whatever the app's network flag
        r["verdict"], r["network_note"] = "needs_network", f"its error box names the network ({eb['network']!r}); vmmate environments are offline"
    return r


def idle_spin(app, r):
    """The idle_spin gap's text when the app's idle CPU is above IDLE_SPIN_PCT (games excepted: they render at idle),
    naming the busiest process of the idle window; else None."""
    pct = r.get("idle_cpu_pct")
    if pct is None or pct <= IDLE_SPIN_PCT or (app.get("category") or r.get("category")) == "game":
        return None
    top = next((t for t in r.get("idle_top") or [] if isinstance(t, list) and len(t) == 2), None)
    return f"idle CPU {pct} % a minute after launch" + (f" (top: {top[0]} {top[1]} %)" if top else "")


NETWORK_FAILED_GAPS = {"action", "render", "warm", "engine", "close"}  # a network app with one of these is needs_network


def gap_verdict(app, kinds):
    """The verdict of a run that reached its main window from its gap kinds: works without one, works_with_gaps with
    any. A network app (offline environment) is needs_network when every gap is a network_notice, or when one is a
    failure the offline environment may cause (NETWORK_FAILED_GAPS: a failed action, a blank window, a failed warm
    launch, an engine gap, an unclean close), so a blank or broken network app never counts as working; a crash or
    error dialog or an idle spin beside notices alone stays visible as works_with_gaps."""
    if not kinds:
        return "works"
    if app.get("network") and (all(k == "network_notice" for k in kinds) or NETWORK_FAILED_GAPS & set(kinds)):
        return "needs_network"
    return "works_with_gaps"


def grade(app, r, gaps):
    """The verdict of a run that reached its main window, from its gaps [(kind, what)] (gap_verdict); an error
    dialog at exit or beside the window is a works_with_gaps gap, counted apart in the headline. An idle CPU above
    IDLE_SPIN_PCT adds an idle_spin gap."""
    spin = idle_spin(app, r)
    if spin:
        gaps = gaps + [("idle_spin", spin)]
    r["gap_list"] = [{"kind": k, "what": w} for k, w in gaps]
    r.pop("network_note", None)
    r.pop("reason", None)
    r["verdict"] = gap_verdict(app, [k for k, _ in gaps])
    if r["verdict"] == "needs_network":
        r["network_note"] = app["network"]
    if gaps:
        r["reason"] = "; ".join(w for _, w in gaps)[:600]
    return r


def engine_programs():
    """The engine's builtin 64-bit programs, the ones system32 gets copies of (lib/wine/aarch64-windows on the
    native arm64 engines, x86_64-windows on the Rosetta ones)."""
    app = os.environ.get("VMMATE_WINE_APP") or os.path.join(data_root(), "engines/wine-arm64x-wow-ref1/Wine.app")
    for d in ("aarch64-windows", "x86_64-windows"):
        try:
            return sorted(n for n in os.listdir(os.path.join(app, "Contents/Resources/wine/lib/wine", d))
                          if n.lower().endswith(".exe"))
        except OSError:
            continue
    return []


def missing_programs(base, progs):
    """The programs of `progs` a base's system32 lacks. Wine's prefix update copies every builtin module into the
    prefix, but it runs only when the engine's wine.inf changes, and base_refresh renews only the copies a base
    already has (pecopies): a patch that adds a program without touching wine.inf (0202 bcdboot.exe, which Rufus
    reads the version of at start) never reaches a base made before it."""
    # anywhere a prefix update puts programs (system32, windows, wbem, the .NET and PowerShell dirs,
    # Program Files for wordpad/wmplayer): a walk of ~20k names, well under a second
    have = set()
    for top in ("drive_c/windows", "drive_c/Program Files"):
        for _, _, files in os.walk(os.path.join(HOME, "bases", base, top)):
            have.update(f.lower() for f in files if f.lower().endswith(".exe"))
    if not have:
        return list(progs)
    return [n for n in progs if n.lower() not in have]


# ---------- suite bases (cv1base-*, cv1smoke-*) ----------
# A suite base is made once and shared by concurrent runs: each is made under its own file lock, and it counts
# only once its completion marker exists (written after base_snapshot), so a run never takes a half-made base.
# A base whose key no longer matches (another program set, another wine.inf) is pruned when it has not been used
# for PRUNE_AFTER_S and no run holds its lock (review app-v7 L4/L5).
BASES_META = os.path.join(WORK, "bases")
PRUNE_AFTER_S = 24 * 3600


def base_marker(name):
    return os.path.join(BASES_META, name + ".done")


@contextlib.contextmanager
def base_lock(name, block=True):
    """Holds the base's lock (yields True), or yields False when block is False and another run holds it.
    A queue-runner job (QR_PARK=1) parks before the take while a quiet window is on (unitrun.qr_park), and the
    held lock keeps it from counting as parked (unitrun.qr_held)."""
    os.makedirs(BASES_META, exist_ok=True)
    with open(os.path.join(BASES_META, name + ".lock"), "a") as f:
        if block:
            unitrun.qr_park()
        try:
            fcntl.flock(f, fcntl.LOCK_EX | (0 if block else fcntl.LOCK_NB))
        except BlockingIOError:
            yield False
            return
        unitrun.qr_held(1)
        try:
            yield True
        finally:
            fcntl.flock(f, fcntl.LOCK_UN)
            unitrun.qr_held(-1)


def base_ready(name):
    """The base exists and was finished (its marker); a use refreshes the marker's time (pruning age)."""
    if not (os.path.isdir(os.path.join(HOME, "bases", name)) and os.path.exists(base_marker(name))):
        return False
    try:
        os.utime(base_marker(name))
    except OSError:
        pass
    return True


def base_begin(name):
    """Under the base's lock, before making it: a directory without a marker is a run's leftover."""
    if os.path.isdir(os.path.join(HOME, "bases", name)) and not os.path.exists(base_marker(name)):
        log(f"   removing unfinished base {name}")
        shutil.rmtree(os.path.join(HOME, "bases", name), ignore_errors=True)


def base_done(name):
    os.makedirs(BASES_META, exist_ok=True)
    with open(base_marker(name), "w") as f:
        f.write(time.strftime("%Y-%m-%dT%H:%M:%S") + "\n")


def prune_bases(prefix, keep):
    """Removes the bases named prefix* other than `keep` that no run used for PRUNE_AFTER_S and no run holds."""
    try:
        names = os.listdir(os.path.join(HOME, "bases"))
    except OSError:
        return
    now = time.time()
    for n in sorted(names):
        if not n.startswith(prefix) or n == keep:
            continue
        m = base_marker(n)
        try:
            used = os.path.getmtime(m if os.path.exists(m) else os.path.join(HOME, "bases", n))
        except OSError:
            continue
        if now - used < PRUNE_AFTER_S:
            continue
        with base_lock(n, block=False) as held:
            if not held:
                continue
            log(f"   pruning stale suite base {n}")
            # the completion marker goes first: a half-removed base is never taken for a ready
            # one. The .lock file stays: unlinking it would let a later run lock a new inode
            # while another still holds the old one.
            try:
                os.unlink(m)
            except OSError:
                pass
            shutil.rmtree(os.path.join(HOME, "bases", n), ignore_errors=True)


def vmmate_base(s):
    """BASE['vmmate'] when it has every program of this engine, else a suite base made from it once per engine
    program set: an environment of it, `wineboot -u` (a full prefix update), base_snapshot. Keeps the shared base
    untouched (the ref lane rebuilds those at a swap)."""
    base = BASE["vmmate"]
    progs = engine_programs()
    miss = missing_programs(base, progs)
    if not miss:
        return base
    key = hashlib.sha256("\n".join(progs).encode()).hexdigest()[:8]
    prefix = f"cv1base-{engine_label('vmmate')}"[:52] + "-"
    name = prefix + key
    prune_bases(prefix, name)
    if base_ready(name) and not missing_programs(name, progs):
        return name
    with base_lock(name):
        if base_ready(name) and not missing_programs(name, progs):
            return name
        base_begin(name)
        return make_vmmate_base(s, base, name, progs, miss)


def make_vmmate_base(s, base, name, progs, miss):
    log(f"base {base} lacks {len(miss)} engine program(s) ({', '.join(miss[:4])}): making {name} with wineboot -u")
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        log("   env_create failed, using", base, json.dumps(env)[:200])
        return base
    record_bottle("vmmate", env)
    eid = env["env"]
    try:
        ok, out, _ = s.call("run", env=eid, exe="C:\\windows\\system32\\wineboot.exe", args=["-u"],
                            timeout_ms=600000, display="headless")
        if not ok or out.get("exit_code") not in (0, None):
            log("   wineboot -u failed, using", base, json.dumps(out)[:200])
            return base
        stop_env(s, eid)
        ok, out, _ = s.call("base_snapshot", env=eid, name=name)
        if not ok:
            log("   base_snapshot failed, using", base, json.dumps(out)[:200])
            return base
        base_done(name)
    finally:
        stop_env(s, eid)
        s.cleanup_call("env_destroy", timeout=180, env=eid)
    left = missing_programs(name, progs)
    if left:
        log(f"   {name} still lacks {', '.join(left[:4])}")
    return name


TEXT_TRACE_MAX = 4 << 20  # bytes of a guest-written exhaustion trace read back (lines are short; 0 is expected)


def text_trace(drive_c, outdir, r):
    """VMMATE_TEXT A/B: whether the environment got vmmate's gdi32 set (Uniscribe in Rust), and with
    VMMATE_TEXT_TRACE=C:\\<file> the exhaustion trace lines its processes wrote (copied out before env_destroy)."""
    r["text_set"] = os.path.isfile(os.path.join(drive_c, "windows/system32/vmmate_gdi32_arm64.dll"))
    if r.get("engine_id") and engine_id() != r["engine_id"]:
        r["engine_swapped"] = True  # the engine was replaced while this app ran: the run is invalid
    t = os.environ.get("VMMATE_TEXT_TRACE") or ""
    if not re.match(r"^[Cc]:\\", t):
        return
    parts = [x for x in t[3:].split("\\") if x and x not in (".", "..")]
    if not parts:
        return
    p = os.path.join(drive_c, *parts)
    # the guest owns drive_c (stopped by now): a symlink there (the file or a directory on the way) or a FIFO must
    # not make us read a Mac file or block, so no symlink is followed (O_NOFOLLOW + fstat, the lstat without a race)
    # and the read is capped
    fd = None
    if os.path.realpath(os.path.dirname(p)) == os.path.join(os.path.realpath(drive_c), *parts[:-1]):
        try:
            fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except OSError:
            pass
    data = b""
    if fd is not None:
        with os.fdopen(fd, "rb") as f:
            if stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                data = f.read(TEXT_TRACE_MAX)
    lines = data.decode(errors="replace").splitlines()
    r["text_trace_lines"] = len(lines)
    if lines:
        r["text_trace_head"] = lines[:5]
        if len(data) == TEXT_TRACE_MAX:
            r["text_trace_truncated"] = True
        with open(os.path.join(outdir, f"{r['id']}-text-trace.log"), "wb") as f:
            f.write(data)


# Crash reports an app writes into its environment, copied into the run's folder before env_destroy, their heads kept
# in the result (PDN1, 23 Paint.NET takes lost their pdncrash logs with the environment): every .log in these
# folders of drive_c, and the Desktop files of every user whose name starts with one of the prefixes.
CRASH_LOG_DIRS = ("apps/paintdotnet/Paint.NET App Files/CrashLogs",)
CRASH_LOG_DESKTOP = ("pdncrash",)
CRASH_LOG_MAX = 8  # files per environment
CRASH_LOG_CAP = 1 << 20  # bytes copied per file
CRASH_LOG_HEAD = 4096  # bytes of each kept in the result
CRASH_LOG_LIST = 4096  # entries of each guest folder listing looked at


def crash_logs(drive_c, outdir, r):
    """r["crash_logs"]: the crash reports of CRASH_LOG_DIRS / CRASH_LOG_DESKTOP in the stopped environment (path, bytes,
    the copy's file name in outdir, the decoded head), r["dcomp_set"]: whether it got vmmate's dcomp.dll. Read through
    guestio (no link followed anywhere under the environment, regular singly linked files only, capped)."""
    drive_c = os.path.abspath(drive_c)
    g = guestio.GuestDir(os.path.dirname(drive_c), (os.path.basename(drive_c),))
    r["dcomp_set"] = g.is_file("windows/system32/dcomp_wine.dll")
    # a guest folder may hold any number of entries: at most CRASH_LOG_LIST of each listing are looked at
    names = [f"{d}/{n}" for d in CRASH_LOG_DIRS for n in g.listdir(d)[:CRASH_LOG_LIST] if n.lower().endswith(".log")]
    names += [f"users/{u}/Desktop/{n}" for u in g.listdir("users")[:CRASH_LOG_LIST]
              for n in g.listdir(f"users/{u}/Desktop")[:CRASH_LOG_LIST]
              if n.lower().startswith(CRASH_LOG_DESKTOP) and n.lower().endswith(".log")]
    if not names:
        return
    logs = []
    for name in names[:CRASH_LOG_MAX]:
        try:
            raw = g.read_bytes(name, CRASH_LOG_CAP)
            if raw is None:
                continue
            # the copy's name: the guest's file name cut to safe characters and 64 of them (ENAMETOOLONG)
            leaf = re.sub(r"[^A-Za-z0-9._-]", "_", os.path.basename(name))[:64]
            file = f"{r['id']}-crash-{len(logs)}-{leaf}"
            with open(os.path.join(outdir, file), "wb") as f:
                f.write(raw)
            head = re.sub(r"[^\t\n\r\x20-\x7e\u00a0-\uffff]", "?", guestio.decode(raw[:CRASH_LOG_HEAD]))
            logs.append({"path": "C:\\" + name.replace("/", "\\"), "bytes": len(raw), "file": file, "head": head})
        except (OSError, RuntimeError, ValueError) as e:
            r.setdefault("crash_logs_errors", []).append(f"{name[-120:]}: {e!r}"[:300])
    if logs:
        r["crash_logs"] = logs
    if len(names) > CRASH_LOG_MAX:
        r["crash_logs_more"] = len(names) - CRASH_LOG_MAX


def selftest_crash_logs():
    import tempfile
    with tempfile.TemporaryDirectory() as t:
        drive_c, out = os.path.join(t, "env", "drive_c"), os.path.join(t, "out")
        logs = os.path.join(drive_c, "apps/paintdotnet/Paint.NET App Files/CrashLogs")
        desk = os.path.join(drive_c, "users/u/Desktop")
        for d in (logs, desk, out, os.path.join(drive_c, "windows/system32")):
            os.makedirs(d)
        with open(os.path.join(logs, "pdncrash.1.log"), "w") as f:
            f.write("Exception details:\nSystem.TypeInitializationException\n")
        with open(os.path.join(desk, "pdncrash.2.log"), "wb") as f:
            f.write(b"x" * (CRASH_LOG_HEAD + 10))
        secret = os.path.join(t, "secret.txt")
        with open(secret, "w") as f:
            f.write("host file")
        os.symlink(secret, os.path.join(logs, "pdncrash.3.log"))
        os.symlink(t, os.path.join(drive_c, "users/link"))
        long = "pdncrash." + "x" * 240 + ".log"
        with open(os.path.join(desk, long), "wb") as f:
            f.write(b"ctl\x1b[2Jend")
        r = {"id": "paintdotnet"}
        crash_logs(drive_c, out, r)
        got = {c["path"]: c for c in r["crash_logs"]}
        lpath = "C:\\users\\u\\Desktop\\" + long
        assert got[lpath]["head"] == "ctl?[2Jend" and len(got[lpath]["file"]) < 100, got[lpath]
        assert "crash_logs_errors" not in r, r
        os.remove(os.path.join(out, got.pop(lpath)["file"]))
        os.remove(os.path.join(desk, long))
        assert sorted(got) == ["C:\\apps\\paintdotnet\\Paint.NET App Files\\CrashLogs\\pdncrash.1.log",
                               "C:\\users\\u\\Desktop\\pdncrash.2.log"], got
        assert "TypeInitializationException" in got[min(got)]["head"], got
        assert len(got[max(got)]["head"]) == CRASH_LOG_HEAD and got[max(got)]["bytes"] == CRASH_LOG_HEAD + 10, got
        assert sorted(os.listdir(out)) == ["paintdotnet-crash-0-pdncrash.1.log", "paintdotnet-crash-1-pdncrash.2.log"]
        assert r["dcomp_set"] is False
        open(os.path.join(drive_c, "windows/system32/dcomp_wine.dll"), "w").close()
        r = {"id": "x"}
        os.remove(os.path.join(logs, "pdncrash.1.log"))
        os.remove(os.path.join(desk, "pdncrash.2.log"))
        crash_logs(drive_c, out, r)
        assert r == {"id": "x", "dcomp_set": True}, r


MODSTATS_MAX_FILES = 512  # modstats files read back per environment (one per process and module face)
MODSTATS_MAX = 64 << 10  # bytes per file (a line per export used)


def crt_stats(drive_c, r):
    """VMMATE_CRT A/B: whether the environment got vmmate's C runtime sets (ucrtbase + msvcrt,
    aarch64/ARM64EC faces), and with VMMATE_MODSTATS=C:\\<dir> the counters the modules' processes wrote at exit
    (crates/vmmate-modrt): per module and face, calls served in Rust (non-lean exports only), declined to Wine
    (fallback) and verify differences, plus the exports that declined most."""
    sysdir = os.path.join(drive_c, "windows/system32")
    r["crt_set"] = all(os.path.isfile(os.path.join(sysdir, f"vmmate_{m}_arm64.dll")) for m in ("ucrtbase", "msvcrt"))
    t = os.environ.get("VMMATE_MODSTATS") or ""
    if not re.match(r"^[Cc]:\\", t):
        return
    parts = [x for x in t[3:].split("\\") if x and x not in (".", "..")]
    if not parts:
        return
    d = os.path.join(drive_c, *parts)
    # the guest owns drive_c (stopped by now): no symlink is followed on the way or at a file, reads are capped
    if os.path.realpath(d) != os.path.join(os.path.realpath(drive_c), *parts):
        return
    try:
        dfd = os.open(d, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError:
        return
    mods, fb, files = {}, {}, 0
    try:
        for name in sorted(os.listdir(dfd))[:MODSTATS_MAX_FILES]:
            if not name.endswith(".modstats"):
                continue
            try:
                fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dfd)
            except OSError:
                continue
            with os.fdopen(fd, "rb") as f:
                if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                    continue
                text = f.read(MODSTATS_MAX).decode(errors="replace")
            files += 1
            m = re.match(r"# vmmate-modstats module (\S+) face (\S+)", text)
            key = f"{m.group(1)}/{m.group(2)}" if m else "?"
            tot = mods.setdefault(key, [0, 0, 0, 0])
            tot[3] += 1
            for line in text.splitlines()[1:]:
                w = line.split()
                if len(w) != 4 or not all(x.isdigit() for x in w[1:]):
                    continue
                for i in range(3):
                    tot[i] += int(w[i + 1])
                if int(w[2]):
                    k = f"{key.split('/')[0]}!{w[0]}"
                    fb[k] = fb.get(k, 0) + int(w[2])
    finally:
        os.close(dfd)
    r["modstats_files"] = files
    r["modstats"] = {k: {"rust": v[0], "fallback": v[1], "vdiff": v[2], "procs": v[3]} for k, v in sorted(mods.items())}
    if fb:
        r["modstats_fallback_top"] = dict(sorted(fb.items(), key=lambda kv: -kv[1])[:8])


def d3d_record(r, drive_c):
    """d3d_evidence (scripts/d3d_evidence.py) of a vmmate unit, always (VMMATE_D3D_EVIDENCE=0: off): nyi methods,
    shader refusal classes, traced failures and the first Unhandled line from the guest's d3d.log (bounded, never
    through a symlink) and the engine logs of the unit's launches (else the log tail the controller returned)."""
    if not d3d_evidence.enabled():
        return
    try:
        logs = [p for p in (d3d_evidence.engine_log_path(r.get(k)) for k in ("run_id", "warm_run_id")) if p]
        r["d3d_evidence"] = d3d_evidence.collect(drive_c, engine_log=logs,
                                                 engine_text="" if logs else (r.get("log_tail") or ""))[0]
    except Exception as e:  # noqa: BLE001 - recorded; never keeps env_destroy from running
        r["d3d_evidence_error"] = repr(e)[:300]


def write_d3d(apps, by, files):
    """The d3d-evidence table of the latest vmmate results (desktop and headless) into compat-v1-internal.md, from
    their uncommitted sidecars (write_results); a unit without one counts as a run without evidence."""
    rows = []
    for key in ("vmmate", "vmmate-headless"):
        side = {}
        if key in files:
            try:
                side = json.load(open(d3d_sidecar(files[key][0])))
            except (OSError, ValueError):
                pass
        rows += [(a["id"], key, [(side.get(a["id"]) or {}).get("d3d_evidence")]) for a in apps if a["id"] in by.get(key, {})]
    d3d_evidence.splice(INTERNAL_MD, "compat-v1.py", d3d_evidence.table(rows, "compat-v1.py report (latest results)"))
    log("wrote", INTERNAL_MD, "(d3d evidence)")


def engine_id():
    """The vmmate engine's identity as installed now (its manifest's inode and mtime: an engine swap replaces the
    directory, a reinstall rewrites the manifest), so a run that straddles a swap can be told apart."""
    app = os.environ.get("VMMATE_WINE_APP") or os.path.join(data_root(), "engines/wine-arm64x-wow-ref1/Wine.app")
    try:
        st = os.stat(os.path.join(app, "Contents/Resources/vmmate-engine.json"))
    except OSError:
        return None
    return f"{st.st_ino}:{st.st_mtime_ns}"


# the binaries that make a vmmate engine's x86 behaviour (Contents/Resources/...): their sha256 names the engine
ENGINE_KEY_FILES = {"ntdll.so": "wine/lib/wine/aarch64-unix/ntdll.so", "wineserver": "wine/bin/wineserver",
                    "xtajit.so": "wine/lib/wine/aarch64-unix/xtajit.so",
                    "vmmate_x64.so": "wine/lib/wine/aarch64-unix/vmmate_x64.so",
                    "wine": "wine/bin/wine", "vmmate-engine.json": "vmmate-engine.json"}


def _sha256_file(path):
    try:
        if os.path.isfile(path):
            with open(path, "rb") as f:
                digest = hashlib.sha256()
                for block in iter(lambda: f.read(1024 * 1024), b""):
                    digest.update(block)
                return digest.hexdigest()
    except OSError:
        pass
    return "-"


def _resolve_vmmate_engine():
    """OpenWine::from_env: explicit, bundled, ref1, then dev."""
    app = os.environ.get("VMMATE_WINE_APP")
    if app is not None:
        if not app:
            print("compat-v1: empty Wine app override", file=sys.stderr)
            sys.exit(2)
        return os.path.realpath(app)
    candidates = (os.path.join(os.path.dirname(compat.VMM), "../SharedSupport/engine"),
                  os.path.join(data_root(), "engines/wine-arm64x-wow-ref1/Wine.app"),
                  os.path.join(data_root(), "engines/wine-arm64x-wow-dev/Wine.app"))
    for candidate in candidates:
        if os.path.isfile(os.path.join(candidate, "Contents/Resources/wine/bin/wineserver")):
            return os.path.realpath(candidate)
    return os.path.realpath(candidates[1])


def _pin_vmmate_env():
    vmm = compat.VMM if os.path.dirname(compat.VMM) else shutil.which(compat.VMM)
    if not vmm:
        print("compat-v1: controller not found on PATH", file=sys.stderr)
        sys.exit(2)
    compat.VMM = os.path.realpath(vmm)
    for _, key, _, _, _ in compat.HELPERS:
        if os.environ.get(key) == "":
            print(f"compat-v1: empty {key} override", file=sys.stderr)
            sys.exit(2)
    app = _resolve_vmmate_engine()
    os.environ["VMMATE_WINE_APP"] = app


def _run_engine_label(ident):
    app = os.environ["VMMATE_WINE_APP"]
    try:
        with open(os.path.join(app, "Contents/Resources/vmmate-engine.json"), "rb") as f:
            data = f.read()
        if hashlib.sha256(data).hexdigest() != ident["engine_sha256"]["vmmate-engine.json"]:
            raise ValueError("engine changed")
        name = json.loads(data)["name"]
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.+-]*", name):
            raise ValueError("invalid engine name")
    except (OSError, ValueError, KeyError, TypeError) as e:
        print(f"compat-v1: invalid engine manifest: {e}", file=sys.stderr)
        sys.exit(2)
    return name


def engine_identity(app=None):
    """The vmmate engine's real path and key binary hashes, '-' for missing files."""
    app = app or _resolve_vmmate_engine()
    sha = {k: _sha256_file(os.path.join(app, "Contents/Resources", rel)) for k, rel in ENGINE_KEY_FILES.items()}
    return {"engine_path": portable(os.path.realpath(app)), "engine_sha256": sha}


def _run_identity():
    ident = engine_identity()
    ident["controller_path"] = portable(os.path.realpath(compat.VMM))
    paths = {"controller_sha256": compat.VMM, "harness_sha256": __file__, "compat_sha256": compat.__file__,
             "suite_sha256": SUITE, "catalog_sha256": APPS}
    ident.update({key: _sha256_file(path) for key, path in paths.items()})
    missing = [k for k, v in ident["engine_sha256"].items() if v == "-"] + [k for k in paths if ident[k] == "-"]
    if missing:
        print(f"compat-v1: missing or unreadable run inputs: {', '.join(missing)}", file=sys.stderr)
        sys.exit(2)
    preflight(ident)
    return ident


def engine_mismatch(old, cur):
    """Compare all available run pins, including the exact harness that issued the grades."""
    if "engine_sha256" not in old:
        return None
    o, c = old.get("engine_sha256") or {}, cur["engine_sha256"]
    if not isinstance(o, dict):
        return "invalid engine_sha256"
    diff = [f"{k} {str(o.get(k))[:12]} -> {str(c.get(k))[:12]}" for k in sorted(set(o) | set(c)) if o.get(k) != c.get(k)]
    diff.extend(k for k in cur if k != "engine_sha256" and old.get(k) != cur[k])
    return "; ".join(diff) or None


def _check_run_identity(meta, swapped=False):
    why = "engine swapped" if swapped else engine_mismatch(meta, _run_identity())
    if why:
        print(f"compat-v1: inputs changed during run ({why}); refusing checkpoint", file=sys.stderr)
        sys.exit(2)


GPU_SEEN = set()  # apps that opened a Metal client under the apps lock in this run: gpu-tests from then on
# a PE that imports one of these may draw through the GPU (Direct3D, Direct2D, DirectWrite, OpenGL, Vulkan)
GPU_DLLS = re.compile(r"^(d3d\w*|d2d1|dwrite|opengl32|glu32|dxgi|ddraw|dcomp|vulkan-1|wined3d)\.dll$")


def unit_lock(app, runtime, display):
    """The host lock a unit's launch part takes: "gpu" (gpu-tests), "apps" (one slot of the apps lock) or
    None (no lock: console programs with VMMATE_APPS_LOCK=0, as before the apps lock)."""
    cli = "cli" in app.get("check", {})
    if os.environ.get("VMMATE_APPS_LOCK", "1") == "0":
        return None if cli else "gpu"
    if runtime == "vmmate" and display == "headless" and (cli or app.get("gpu") is False) and app["id"] not in GPU_SEEN:
        return "apps"
    return None if cli else "gpu"


_PE_CENSUS = None


def gpu_imports(drive_c, exe, max_files=400):
    """The installed program's PE files (the exe's folder and two levels below, .exe/.dll) whose static or
    delay-load imports name a GPU API (GPU_DLLS), as "relpath: dll" (at most 12); scripts/pe-census.py's
    reader. A unit under the apps lock whose program imports one runs under gpu-tests instead."""
    global _PE_CENSUS
    if _PE_CENSUS is None:
        import importlib.util
        spec = importlib.util.spec_from_file_location("pe_census", os.path.join(HERE, "pe-census.py"))
        _PE_CENSUS = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(_PE_CENSUS)
    top = os.path.dirname(os.path.join(drive_c, exe[3:].replace("\\", "/")))
    hits, n = [], 0
    for root, dirs, files in os.walk(top):
        if os.path.relpath(root, top).count(os.sep) >= 2:
            dirs[:] = []
        for f in files:
            if not f.lower().endswith((".exe", ".dll")):
                continue
            p = os.path.join(root, f)
            n += 1
            if n > max_files or os.path.islink(p) or os.path.getsize(p) > 256 << 20:
                continue
            pe = _PE_CENSUS.read_pe(p)
            for dll in sorted(pe[2] if pe else ()):
                if GPU_DLLS.match(dll):
                    hits.append(f"{os.path.relpath(p, top)}: {dll}")
    return hits[:12]


class GpuWatch:
    """Samples, every `every` s while an apps-lock unit runs, whether a process of the environment (cwd under its
    folder, and their descendants) holds a Metal device client (AGXDeviceUserClient, ioreg: the class
    gpu-health.py's check reads). stop() returns ["pid name", ...] seen (empty: none)."""

    def __init__(self, env_dir, every=10.0):
        import threading
        self.dir, self.every, self.seen = os.path.realpath(env_dir), every, {}
        self.ev = threading.Event()
        self.t = threading.Thread(target=self._run, daemon=True)
        self.t.start()

    def sample(self):
        try:
            out = subprocess.run(["ioreg", "-r", "-c", "AGXDeviceUserClient", "-w0", "-l"], capture_output=True,
                                 text=True, errors="replace", timeout=20).stdout
        except (OSError, subprocess.TimeoutExpired):
            return
        creators = {int(m.group(1)): m.group(2) for m in re.finditer(r'"IOUserClientCreator" = "pid (\d+), ([^"]*)"', out)}
        if not creators:
            return
        mine = set(compat.procs_with_cwd_under(self.dir))
        try:
            rows = subprocess.run(["ps", "-A", "-o", "pid=,ppid="], capture_output=True, text=True, timeout=20).stdout.split("\n")
            kids = [tuple(int(x) for x in ln.split()) for ln in rows if len(ln.split()) == 2]
        except (OSError, subprocess.TimeoutExpired, ValueError):
            kids = []
        grew = True
        while grew:
            grew = False
            for pid, ppid in kids:
                if ppid in mine and pid not in mine:
                    mine.add(pid)
                    grew = True
        for pid in mine & set(creators):
            self.seen[pid] = creators[pid]

    def _run(self):
        while not self.ev.wait(self.every):
            self.sample()

    def stop(self):
        self.sample()
        self.ev.set()
        self.t.join(timeout=30)
        return [f"{p} {n}" for p, n in sorted(self.seen.items())]


def run_one(s, app, runtime, base, outdir, display, lock=None):
    r = {"id": app["id"], "name": app["name"], "category": app.get("category"), "installer": app.get("installer"),
         "arch": app.get("arch"), "toolkit": app.get("toolkit"), "runtime": runtime}
    tag_partial(r)
    if runtime == "vmmate":
        r["engine_id"] = engine_id()
    t_start, t_wall = time.monotonic(), time.time()
    # re-share the Mac paths this app installs: another compat-v1 process (a probe, a second runtime) revokes
    # the sources it added when it exits, and vmshare remembers a path as shared for the whole process
    compat.vmshare._done.clear()
    ok, env, _ = s.call("env_create", base=base)
    if ok:
        record_bottle(runtime, env)
    if not ok:
        r.update(verdict="not_run", stage="env", reason=json.dumps(env)[:300])
        return r
    eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
    UNDESTROYED[runtime] = eid  # until its env_destroy answered: a broken session's caller destroys it (hyg2)
    if runtime == "vmmate" and CONTROLLER:
        stale = compat.stale_dlls(drive_c, CONTROLLER)
        if stale:  # the environment kept Direct3D DLLs that are not this controller's: out of the headline (scored)
            r["stale_dlls"] = stale[:8]
    kind = unit_lock(app, runtime, display)
    r["lock"] = kind or "none"
    try:
        if lock and os.environ.get("VMMATE_APPS_LOCK", "1") == "0":
            lock.release()
        elif lock:  # a silent installer can sit idle for minutes (Chrome's MSI, 14 min): one apps slot, never gpu-tests
            lock.ensure("apps")
        exe = install_app(s, app, runtime, eid, drive_c, r)
        if not exe:
            if r.get("stage") in ("setup", "locate"):
                r["log_tail"] = run_log(s, eid, r=r)
            return r
        ok, ic, _ = s.call("check_imports", env=eid, exe=exe)
        if ok:
            r["import_gaps"] = [g["kind"] + ": " + g["subject"] for g in ic.get("gaps", [])][:10]
        stop_env(s, eid)  # nothing of the silent install runs on while the GPU part waits for its turn
        # every console unit too: its check keeps the Direct3D-profile switches checked when the program imports Direct3D
        gi = gpu_imports(drive_c, exe) if kind == "apps" or "cli" in app["check"] else None
        if gi:
            r["gpu_imports"] = gi
            if kind == "apps":  # "gpu": false in the suite, but the program can reach the GPU: gpu-tests for this unit
                kind, r["lock"] = "gpu", "gpu"
                log(f"   {app['id']}: GPU imports ({gi[0]}{', ...' if len(gi) > 1 else ''}): under gpu-tests")
        if lock and kind:  # a console program draws nothing: no GPU turn needed (apps slot unless VMMATE_APPS_LOCK=0)
            lock.ensure(kind)  # launches show windows and draw: under gpu-tests (or an apps slot) from here
        elif lock:
            lock.release()
        r["load_start"] = round(load1(), 2)
        if lock and lock.held and lock.load_waived:  # started in a hold whose load wait gave up
            r["load_waived"] = True
        watch = GpuWatch(env["dir"]) if kind == "apps" else None
        try:
            if "cli" in app["check"]:
                return check_cli(s, app, eid, exe, r)
            if (runtime == "vmmate" and display == "headless" and app.get("display", display) == "headless"
                    and app.get("action") and app.get("id") in ("mpchc", "krita")):
                app = dict(app, _binding={})
            try:
                return check_gui(s, app, eid, exe, r, outdir, runtime, display)
            except compat.SessionError as e:
                if "_binding" in app:
                    e._compat_row = r
                raise
        finally:
            seen = watch.stop() if watch else None
            if seen:  # GPU work under the apps lock: the unit does not count; run_units runs it again under gpu-tests
                GPU_SEEN.add(app["id"])
                r["gpu_use"] = seen
                r.update(verdict="harness_error", stage="gpu-guard", reason=f"gpu use under apps lock: {', '.join(seen)}"[:300])
    finally:
        if "_binding" not in app or not s.broken:
            stop_env(s, eid)
        if runtime == "vmmate":
            try:
                text_trace(drive_c, outdir, r)
            except Exception as e:  # never keeps env_destroy from running
                r["text_trace_error"] = repr(e)[:300]
            try:
                crt_stats(drive_c, r)
            except Exception as e:  # likewise
                r["crt_stats_error"] = repr(e)[:300]
            try:
                crash_logs(drive_c, outdir, r)
            except Exception as e:  # likewise
                r["crash_logs_error"] = repr(e)[:300]
            d3d_record(r, drive_c)
        for _ in range(3):
            if "_binding" in app and s.broken:
                if isinstance(sys.exc_info()[1], compat.SessionError):
                    break
                err = compat.SessionError("transport failed during readiness cleanup")
                err._compat_row = dict(r)
                raise err
            try:
                ok, d, _ = s.cleanup_call("env_destroy", timeout=180, env=eid)
            except compat.SessionError as e:
                ok, d = False, {"error": str(e)}
            if ok:
                UNDESTROYED.pop(runtime, None)
                break
            if "_binding" in app and s.broken:
                err = compat.SessionError(str(d.get("error", "readiness cleanup failed")))
                err._compat_row = dict(r)
                raise err
            r["cleanup_error"] = json.dumps(d)[:300]
            time.sleep(2)
            stop_env(s, eid)
            if "_binding" in app and s.broken:
                err = compat.SessionError("transport failed while retrying readiness cleanup")
                err._compat_row = dict(r)
                raise err
        time.sleep(0.5)
        leaked = compat.procs_with_cwd_under(os.path.realpath(env["dir"]))
        r["leaked_procs"] = len(leaked)
        if leaked and r.get("verdict") == "works":
            r["verdict"] = "works_with_gaps"
            r.setdefault("gap_list", []).append({"kind": "leak", "what": f"{len(leaked)} engine processes outlive the environment"})
            r["reason"] = r["gap_list"][-1]["what"]
        r["total_s"] = round(time.monotonic() - t_start, 1)
        r["updated"] = time.strftime("%Y-%m-%dT%H:%M:%S")
        # host-side crashes (macOS reports of wine/wineserver/...) in this unit's window
        mc = compat.mac_crashes_since(t_wall)
        if mc:
            r["mac_crashes"] = mc
        if (app.get("network") and r.get("verdict") == "fails" and r.get("stage") in ("action", "stability", "error_box")
                and not r.get("late_exit_s")):
            # vmmate environments are offline by default (agent default): a step that needs the internet is flagged;
            # a late exit (alive_until_s: the run ended and the main window was gone on two polls in a row, after the
            # app's checks and idle reading) is the main process exiting or crashing, a stability failure, never needs_network
            r["verdict"], r["network_note"] = "needs_network", app["network"]


# ---------- controller preflight ----------

CONTROLLER = None  # compat.require_controller of this run (run, smoke, stability): stale_dlls compares with it


def tag_partial(r):
    """Mark a unit run on an incomplete controller (COMPAT_ALLOW_PARTIAL=<class>): the mark is the unit's own, so it
    survives a resume (whose run meta is rebuilt) and reaches smoke results and their baseline."""
    if CONTROLLER and CONTROLLER.get("partial"):
        r["controller_partial"] = CONTROLLER["missing"][:8]
    return r


def redo(r):
    """A unit a resumed run runs again: no verdict, a harness error, stale DLLs, or an incomplete controller."""
    return (not r or r.get("verdict") in ("harness_error", "not_run") or bool(r.get("stale_dlls"))
            or bool(r.get("controller_partial")) or bool(r.get("engine_swapped")))


def preflight(meta=None):
    """Refuse an incomplete controller before any unit (compat.require_controller; COMPAT_ALLOW_PARTIAL=<class> runs and
    records it); its helpers and each sibling's sha256[:12] go into the run meta."""
    global CONTROLLER
    try:
        CONTROLLER = compat.require_controller()
    except compat.ControllerIncomplete as e:
        log(f"harness_error: {e}")
        sys.exit(3)
    if meta is not None:
        meta["controller_dlls"] = portable(compat.controller_meta(CONTROLLER))
    return CONTROLLER


# ---------- results files ----------

def results_path(date, runtime, label, kind=""):
    return os.path.join(OUTDIR, f"{date}-{runtime}-{label}{kind}.json")


D3D_KEYS = ("d3d_evidence", "d3d_evidence_error")


def d3d_sidecar(path):
    """WORK/d3d-evidence/<results file name>: the d3d evidence of a results file, kept off docs/."""
    return os.path.join(WORK, "d3d-evidence", os.path.basename(path))


def write_results(path, meta, results):
    """The committed per-run results file. D3D evidence stays off it (benchmark EULAs, R14): it goes to an
    uncommitted sidecar of the same name under WORK/d3d-evidence (d3d_sidecar), which report reads for
    compat-v1-internal.md."""
    os.makedirs(OUTDIR, exist_ok=True)
    tmp = path + ".tmp"
    rows = [{k: v for k, v in r.items() if k not in D3D_KEYS} for r in sorted(results.values(), key=lambda r: r["id"])]
    side = {r["id"]: {k: r[k] for k in D3D_KEYS if k in r} for r in results.values() if any(k in r for k in D3D_KEYS)}
    if side:
        sp = d3d_sidecar(path)
        os.makedirs(os.path.dirname(sp), exist_ok=True)
        json.dump(portable(side), open(sp + ".tmp", "w"), indent=1)
        os.replace(sp + ".tmp", sp)
    json.dump(portable({**meta, "results": rows}), open(tmp, "w"), indent=1)
    os.replace(tmp, path)


def latest(runtime, kind="", display=None):
    """The newest (by modification time) results file of a runtime; for vmmate `display` picks the
    desktop (headline, like for like with CrossOver/WineHQ) or headless (agent path) pass."""
    if not os.path.isdir(OUTDIR):
        return None
    c = [os.path.join(OUTDIR, f) for f in os.listdir(OUTDIR) if f.endswith(".json") and f"-{runtime}-" in f
         and not f.startswith("smoke") and (f.endswith(kind + ".json") if kind else not re.search(r"-(stability|timing)\.json$", f))]
    if display and runtime == "vmmate":
        c = [p for p in c if (json.load(open(p)).get("display") or "").startswith(display)]
    # a --panel run (a per-block A/B arm, 25 of 78 apps) never stands for the runtime's latest full results
    c = [p for p in c if not panel_run(p) and not perfmode_run(p)]
    return max(c, key=os.path.getmtime) if c else None


def parse(argv, spec):
    out, it = dict(spec), iter(argv)
    for a in it:
        if a not in spec:
            sys.exit(f"unknown option {a}")
        out[a] = True if spec[a] is False else next(it)
    return out


RESUME_DAYS = 7
PANEL_DIR = os.path.join(ROOT, "tests/compat")
VCLASS = {"works": "works", "works_with_gaps": "gaps", "fails": "fails"}


def perfmode_run(path):
    """A results file of a performance-mode arm (meta perfmode other than off): never the runtime's latest results."""
    try:
        return not perfmode.is_off(json.load(open(path)).get("perfmode"))
    except (OSError, ValueError, AttributeError):
        return False


def panel_run(path):
    try:
        return bool(json.load(open(path)).get("panel"))
    except (OSError, ValueError, AttributeError):
        return False


def panel_path(size):
    return os.path.join(PANEL_DIR, f"panel-v1-{int(size)}.json")


def build_panel(apps, verdicts, size):
    """Deterministic stratified panel: a seat per category, the rest by category size (largest remainder);
    inside a category apps alternate across verdict classes (largest class first), ties by sha1(id)."""
    pool = [a for a in apps if verdicts.get(a["id"]) != "needs_network"]
    cats = {}
    for a in pool:
        cats.setdefault(a.get("category") or "other", []).append(a)
    size = max(0, min(int(size), len(pool)))
    names = sorted(cats)
    quota = {c: 0 for c in names}
    if size >= len(names):
        quota = {c: 1 for c in names}
        rest = size - len(names)
        tot = sum(len(cats[c]) - 1 for c in names)
        share = {c: (rest * (len(cats[c]) - 1) / tot if tot else 0.0) for c in names}
        for c in names:
            quota[c] += int(share[c])
        left = size - sum(quota.values())
        for c in sorted(names, key=lambda c: (-(share[c] - int(share[c])), -len(cats[c]), c)):
            if left <= 0:
                break
            if quota[c] < len(cats[c]):
                quota[c] += 1
                left -= 1
    else:  # fewer seats than categories: the largest categories
        for c in sorted(names, key=lambda c: (-len(cats[c]), c))[:size]:
            quota[c] = 1
    gclass = {}
    for a in pool:
        k = VCLASS.get(verdicts.get(a["id"]), "unknown")
        gclass[k] = gclass.get(k, 0) + 1
    corder = sorted(gclass, key=lambda k: (-gclass[k], k))
    hkey = lambda a: hashlib.sha1(("panel-v1:" + a["id"]).encode()).hexdigest()  # noqa: E731
    picked = []
    for c in names:
        by = {}
        for a in sorted(cats[c], key=hkey):
            by.setdefault(VCLASS.get(verdicts.get(a["id"]), "unknown"), []).append(a)
        seq = []
        while any(by.values()):
            for k in corder:
                if by.get(k):
                    seq.append(by[k].pop(0))
        picked += seq[:quota[c]]
    return sorted(a["id"] for a in picked)


def panel_verdicts(files):
    out = {}
    for f in files:
        try:
            rs = json.load(open(f))["results"]
        except (OSError, ValueError, KeyError):
            continue
        for r in rs:
            v = r.get("verdict")
            if r.get("id") and r["id"] not in out and v not in ("harness_error", "not_run", None):
                out[r["id"]] = v
    return out


def default_panel_sources():
    """The newest vmmate results files that cover the whole suite (headless first, then desktop)."""
    n = len(suite())
    full = []
    if os.path.isdir(OUTDIR):
        for f in os.listdir(OUTDIR):
            if f.endswith(".json") and "-vmmate-" in f and not re.search(r"-(stability|timing)\.json$", f):
                p = os.path.join(OUTDIR, f)
                try:
                    d = json.load(open(p))
                except (OSError, ValueError):
                    continue
                if len(d.get("results", [])) >= n:
                    full.append((not (d.get("display") or "").startswith("headless"), -os.path.getmtime(p), p))
    return [p for _, _, p in sorted(full)]


def load_panel(size):
    p = panel_path(size)
    try:
        d = json.load(open(p))
    except (OSError, ValueError) as e:
        sys.exit(f"compat-v1: no panel file {p} ({e}); make it with `compat-v1.py panel --size {size} --write`")
    known = {a["id"] for a in suite()}
    gone = [i for i in d["apps"] if i not in known]
    if gone:
        sys.exit(f"compat-v1: panel {p} names apps no longer in the suite: {', '.join(gone)} (rewrite it)")
    return d["apps"]


def cmd_panel(argv):
    o = parse(argv, {"--size": "25", "--from": "", "--write": False, "--check": False})
    size = int(o["--size"])
    if o["--check"]:
        ids = load_panel(size)
        print(f"panel {panel_path(size)}: {len(ids)} apps, all in the suite")
        return
    files = [f for f in o["--from"].split(",") if f] or default_panel_sources()
    if not files:
        sys.exit("compat-v1 panel: no full vmmate results file to take past verdicts from (--from)")
    apps = suite()
    verdicts = panel_verdicts(files)
    ids = build_panel(apps, verdicts, size)
    by = {a["id"]: a for a in apps}
    cat, vc, gpu = {}, {}, {True: 0, False: 0}
    for i in ids:
        c = by[i].get("category") or "other"
        cat[c] = cat.get(c, 0) + 1
        k = VCLASS.get(verdicts.get(i), "unknown")
        vc[k] = vc.get(k, 0) + 1
        gpu[by[i].get("gpu", True) is not False] += 1
    print(f"panel {size}: {len(ids)} apps from {', '.join(os.path.basename(f) for f in files)}")
    print("  categories:", ", ".join(f"{k} {v}" for k, v in sorted(cat.items())))
    print("  past verdicts:", ", ".join(f"{k} {v}" for k, v in sorted(vc.items())), "| gpu", gpu[True], "no-gpu", gpu[False])
    print("  apps:", " ".join(ids))
    if o["--write"]:
        d = {"size": size, "apps": ids, "sources": [os.path.relpath(f, ROOT) for f in files],
             "suite_sha256": hashlib.sha256(open(SUITE, "rb").read()).hexdigest(),
             "generated": time.strftime("%Y-%m-%dT%H:%M:%S"), "method": "compat-v1.py panel (build_panel)",
             "categories": cat, "past_verdicts": vc}
        tmp = panel_path(size) + ".tmp"
        with open(tmp, "w") as f:
            json.dump(d, f, indent=1)
            f.write("\n")
        os.replace(tmp, panel_path(size))
        print("wrote", panel_path(size))


def resume_date(rt, label, kind, want_ids, today):
    """--resume: the date tag of the newest results file of runtime+label from the last RESUME_DAYS days that
    still lacks (or has only a harness_error/not_run for) one of want_ids; else today."""
    if not os.path.isdir(OUTDIR):
        return today
    lo = time.strftime("%Y-%m-%d", time.localtime(time.time() - RESUME_DAYS * 86400))
    suffix = f"-{rt}-{label}{kind}.json"
    best = None
    for f in os.listdir(OUTDIR):
        m = re.match(r"(\d{4}-\d{2}-\d{2})" + re.escape(suffix) + "$", f)
        if not m or m.group(1) < lo or m.group(1) > today:
            continue
        try:
            done = {r["id"] for r in json.load(open(os.path.join(OUTDIR, f)))["results"]
                    if r.get("verdict") not in ("harness_error", "not_run")}
        except (OSError, ValueError, KeyError):
            continue
        if set(want_ids) - done and (best is None or m.group(1) > best):
            best = m.group(1)
    return best or today


def resume_results(path, ident):
    """Never carry grades across a change of vmmate run inputs, including implicit same-day resumes."""
    with open(path) as f:
        old = json.load(f)
    rows = old["results"]
    why = engine_mismatch(old, ident) if ident else None
    if ident and rows and "engine_sha256" not in old:
        why = "unverified engine"
    if rows and "switches_requested" in ident:
        recorded = old.get("switches")
        if not isinstance(recorded, dict) or any(recorded.get(k) != v for k, v in REQUESTED.items()):
            why = "requested switch values"
    if ident.get("engine") and any(r.get("engine") != ident["engine"] or r.get("runtime") != "vmmate" for r in rows):
        why = "inconsistent result row"
    if why:
        print(f"compat-v1: refusing to resume {path}: identity mismatch ({why}); use --fresh or a new --date",
              file=sys.stderr)
        sys.exit(2)
    return {r["id"]: r for r in rows}


def selftest_bookkeeping():
    """BENCH-TRUST: the engine identity and the resume refusal, untested apps apart from regressions (diff), and the
    load wait that gave up (load_waived)."""
    import io
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        app = os.path.join(d, "Wine.app")
        for name, rel in ENGINE_KEY_FILES.items():
            os.makedirs(os.path.dirname(os.path.join(app, "Contents/Resources", rel)), exist_ok=True)
            open(os.path.join(app, "Contents/Resources", rel), "w").write(name)
        cur = engine_identity(app)
        assert cur["engine_path"] == portable(os.path.realpath(app)), cur
        assert cur["engine_sha256"]["xtajit.so"] == hashlib.sha256(b"xtajit.so").hexdigest(), cur
        assert engine_mismatch({"engine": "x"}, cur) is None and engine_mismatch(dict(cur), cur) is None
        open(os.path.join(app, "Contents/Resources", ENGINE_KEY_FILES["xtajit.so"]), "w").write("rebuilt")
        os.remove(os.path.join(app, "Contents/Resources", ENGINE_KEY_FILES["wineserver"]))
        new = engine_identity(app)
        assert new["engine_sha256"]["wineserver"] == "-", new
        why = engine_mismatch(cur, new)
        assert why and "xtajit.so" in why and "wineserver" in why and "ntdll.so" not in why and "path" not in why, why
        assert "path" in engine_mismatch(dict(cur, engine_path="~/other/Wine.app"), cur)
        p = os.path.join(d, "r.json")
        json.dump({**cur, "results": [{"id": "a", "verdict": "works"}]}, open(p, "w"))
        assert resume_results(p, cur) == {"a": {"id": "a", "verdict": "works"}}
        assert resume_results(p, {}) == {"a": {"id": "a", "verdict": "works"}}  # CrossOver: no engine record
        try:
            resume_results(p, new)
            raise AssertionError("resumed into another engine's results")
        except SystemExit as e:
            assert e.code == 2, e.code
        json.dump({"engine": "old", "results": []}, open(p, "w"))
        assert resume_results(p, new) == {}  # predates the record: unverified, logged
        # diff: a download failure, a sha256 mismatch or an absent result is untested, never a regression
        fa, fb = os.path.join(d, "a.json"), os.path.join(d, "b.json")
        json.dump({"engine": "a", "results": [{"id": "p", "verdict": "works"}, {"id": "q", "verdict": "works"},
                                              {"id": "r", "verdict": "works"}, {"id": "s", "verdict": "fails"},
                                              {"id": "t", "verdict": "not_run"}]}, open(fa, "w"))
        json.dump({"engine": "b", "results": [
            {"id": "p", "verdict": "not_run", "stage": "download", "reason": "download: curl exit 56"},
            {"id": "q", "verdict": "not_run", "stage": "download", "reason": "sha256 mismatch"},
            {"id": "r", "verdict": "fails", "stage": "setup", "load_waived": True}, {"id": "s", "verdict": "works"},
            {"id": "t", "verdict": "works"}]}, open(fb, "w"))
        buf, old = io.StringIO(), sys.stdout
        sys.stdout = buf
        try:
            rc = cmd_diff([fa, fb])
        finally:
            sys.stdout = old
        txt = buf.getvalue()
        assert rc == 0 and "improved 1, regressed 1 + 3 untested (" in txt and ", same verdict 0" in txt, (rc, txt)
        assert "(untested, not compared) p: works -> not_run (download: download: curl exit 56)" in txt, txt
        assert "  - r: works -> fails" in txt and "t: not_run -> works" in txt, txt
        assert "B: started after the load wait gave up (load_waived): r" in txt, txt
        # Untested apps never read as a clean "regressed 0" (both modes); the exit stays 0 by
        # default (callers read 3 as SWITCH LOST), --strict-exit gives 0 clean, 4 regressed, 5 untested only
        def diff_rc(a_res, b_res, *flags):
            json.dump({"engine": "a", "results": a_res}, open(fa, "w"))
            json.dump({"engine": "b", "results": b_res}, open(fb, "w"))
            x = subprocess.run([sys.executable, "-I", os.path.abspath(__file__), "diff", *flags, fa, fb],
                               capture_output=True, text=True, timeout=60)
            return x.returncode, x.stdout + x.stderr
        va = [{"id": i, "verdict": "works"} for i in "pqr"] + [{"id": "s", "verdict": "fails"}]
        cases = {"clean": ([{"id": i, "verdict": "works"} for i in "pqrs"], "improved 1, regressed 0, same verdict 3"),
                 "regressed": ([{"id": "p", "verdict": "fails"}] + va[1:], "improved 0, regressed 1, same verdict 3"),
                 "untested": ([{"id": "p", "verdict": "works"}, {"id": "q", "verdict": "harness_error"}, {"id": "r", "verdict": "works"},
                               {"id": "s", "verdict": "fails"}], "regressed 0 + 1 untested (")}
        for flags, want in (((), {"clean": 0, "regressed": 0, "untested": 0}),
                            (("--strict-exit",), {"clean": 0, "regressed": 4, "untested": 5})):
            for name, (vb, line) in cases.items():
                rc, out = diff_rc(va, vb, *flags)
                assert rc == want[name] and line in out and (name != "untested" or "regressed 0," not in out), \
                    (flags, name, rc, out)
    # the load wait that gives up says so, and the hold it starts carries it to its units
    saved = globals()["load1"], globals()["wait_load"]
    try:
        globals()["load1"] = lambda: 9.0
        assert wait_load(6.0, max_wait_s=0) == (9.0, True) and wait_load(10.0, max_wait_s=0) == (9.0, False)
        globals()["wait_load"] = lambda max_load: saved[1](max_load, max_wait_s=0)
        h = Hold(6.0)
        h.acquire = lambda kind="gpu": setattr(h, "held", True)
        h.ensure("gpu")
        assert h.held and h.load_waived
        h.held, h.max_load = False, 10.0
        h.ensure("gpu")
        assert not h.load_waived
    finally:
        globals()["load1"], globals()["wait_load"] = saved


def selftest_readiness():
    def window(c, t, p=10, h=1, enabled=True, hung=False, parent=0):
        return {"class": c, "title": t, "pid": p, "hwnd": h, "visible": True,
                "enabled": enabled, "hung": hung, "parent": parent}

    kr, mp, b = {"id": "krita"}, {"id": "mpchc"}, {}
    splash = window("Qt5157QWindowIcon", "Krita", hung=True)
    assert _ready_pick(kr, [splash], b, False) is None and b == {"pid": 10}
    doc = window("Qt5157QWindowIcon", "sample.png - Krita", h=2)
    assert _ready_pick(kr, [dict(splash, hung=False), doc], b, True) == doc
    assert _ready_pick(kr, [dict(doc, pid=99)], b, True) is None and "changed" in b["blocked"]
    assert _ready_pick(kr, [doc], b, True) is None
    player = window("MediaPlayerClassicW", "MPC-HC", 20, 10)
    modal = window("#32770", "MPC-HC", 20, 11, parent=10)
    b = {}
    assert _ready_pick(mp, [dict(player, enabled=False), modal], b, False) is None
    assert "blocking dialog" in b["blocked"] and _ready_pick(mp, [player], b, False) is None
    b = {}
    play = dict(player, title="sample.mp4")
    assert _ready_pick(mp, [play], b, True) is None and b == {}
    assert _ready_pick(mp, [player], b, True) is None and b == {"pid": 20}
    assert _ready_pick(mp, [play], b, True) == play
    assert _ready_pick(mp, [player], b, True) is None
    assert _ready_pick(mp, [dict(play, title="mysample.mp4")], b, True) is None
    assert _ready_pick(mp, [play, dict(play, hwnd=12)], b, True) is None and "ambiguous" in b["blocked"]
    b = {}
    assert _ready_pick(kr, [doc, dict(doc, hwnd=3)], b, True) is None and "ambiguous" in b["blocked"]


def selftest_ready_transport():
    class FakeSession:
        def __init__(self):
            self.timeout, self.broken, self.calls = 5.0, False, []

        def call(self, tool, **kw):
            self.calls.append((tool, self.timeout))
            if self.timeout < 0.015:
                self.broken = True
                raise compat.SessionError("transport timeout")
            return True, {"windows": []}, {}

    fs, b = FakeSession(), {}
    assert _pick_live(fs, "e", {"_binding": b}, b, time.monotonic() + 0.01, False) is None
    assert not fs.calls and not fs.broken and fs.timeout == 5.0 and not b
    assert not _ready_call(fs, time.monotonic() + 0.01, "screenshot")[0] and not fs.calls
    for t, span in ((5.0, 2.0), (0.2, 5.0), (None, 2.0)):
        fs.timeout = t
        assert _ready_call(fs, time.monotonic() + span, "windows", env="e")[0]
        assert fs.timeout == t and fs.calls[-1][1] <= min(t or span, span)
    fs.timeout = 0.01
    try:
        _ready_call(fs, time.monotonic() + 1.0, "windows", env="e")
        raise AssertionError("genuine transport timeout swallowed")
    except compat.SessionError:
        assert fs.broken and fs.timeout == 0.01
    n = len(fs.calls)
    try:
        _pick_live(fs, "e", {"_binding": b}, b, time.monotonic() + 1.0, False)
        raise AssertionError("broken session reused")
    except compat.SessionError:
        assert len(fs.calls) == n
    assert not _ready_detail({"blank": True, "detail": 2 / 499}) and _ready_detail({"blank": False, "detail": 2 / 499})


def cmd_selftest(argv):
    """The self-test; its made-up bottles are never noted in the data folder."""
    global CX_CREATED
    import tempfile
    with tempfile.TemporaryDirectory() as t:
        CX_CREATED = os.path.join(t, "crossover-bottles.txt")
        run_selftest(argv)


def run_selftest(argv):
    """panel + resume rules on synthetic data (no environments, no controller)."""
    import tempfile
    global OUTDIR
    cats = ["a"] * 10 + ["b"] * 6 + ["c"] * 3 + ["d"]
    apps = [{"id": f"x{n:02d}", "category": c} for n, c in enumerate(cats)]
    verd = {a["id"]: ("works", "works_with_gaps", "fails")[n % 3] for n, a in enumerate(apps)}
    verd["x05"] = "needs_network"
    p1, p2 = build_panel(apps, verd, 8), build_panel(list(reversed(apps)), verd, 8)
    assert p1 == p2 and len(p1) == 8 and "x05" not in p1, (p1, p2)
    got = {c: sum(1 for i in p1 for a in apps if a["id"] == i and a["category"] == c) for c in "abcd"}
    assert all(got[c] >= 1 for c in "abcd") and got["a"] >= got["b"] >= got["c"], got
    inb = [i for i in p1 if i in {a["id"] for a in apps if a["category"] == "a"}]
    assert len({verd[i] for i in inb}) >= 2, inb  # verdict classes alternate inside a category
    assert len(build_panel(apps, verd, 100)) == 19 and len(build_panel(apps, verd, 2)) == 2
    old_out = OUTDIR
    with tempfile.TemporaryDirectory() as d:
        OUTDIR = d
        today = time.strftime("%Y-%m-%d")
        yday = time.strftime("%Y-%m-%d", time.localtime(time.time() - 86400))
        old = time.strftime("%Y-%m-%d", time.localtime(time.time() - 30 * 86400))
        def put(date, ids, v="works"):
            json.dump({"results": [{"id": i, "verdict": v} for i in ids]}, open(results_path(date, "vmmate", "e1"), "w"))
        put(old, ["x00"])
        put(yday, ["x00", "x01"])
        assert resume_date("vmmate", "e1", "", ["x00", "x01", "x02"], today) == yday
        assert resume_date("vmmate", "e1", "", ["x00", "x01"], today) == today  # yesterday's is complete
        assert resume_date("vmmate", "e2", "", ["x00"], today) == today
        put(yday, ["x00", "x01"], "harness_error")
        assert resume_date("vmmate", "e1", "", ["x00"], today) == yday  # harness errors are redone
        json.dump({"panel": 25, "results": []}, open(results_path(today, "vmmate", "e3"), "w"))
        assert panel_run(results_path(today, "vmmate", "e3")) and not panel_run(results_path(yday, "vmmate", "e1"))
        assert latest("vmmate") != results_path(today, "vmmate", "e3")
    OUTDIR = old_out
    selftest_d3d()
    # switches of an A/B arm: recorded, checked against the controller's forwarded list, lost units not scored
    sw = switches_of({"VMMATE_D3D_A8_R8": "1", "VMMATE_X86_TC_DIR": "/Users/x", "VMMATE_GPU_PASSES": "hoist,merge",
                      "VMMATE_FLIPS": "next", "PATH": "/bin", "VMMATE_D3D_CALLS": "9" * 33, "VMMATE_GDI": "0",
                      "VMMATE_X86_TC_KEY": "abc", "VMMATE_PROXY_PASSWORD": "a", "VMMATE_PROXY_AUTH": "b", "VMMATE_STORE_CRED": "c",
                      "VMMATE_FEED_SECRET": "d", "VMMATE_FEED_TOKEN": "e"})
    assert sw == {"VMMATE_D3D_A8_R8": "1", "VMMATE_X86_TC_DIR": "*", "VMMATE_GPU_PASSES": "hoist,merge", "VMMATE_FLIPS": "next",
                  "VMMATE_D3D_CALLS": "*", "VMMATE_GDI": "0", "VMMATE_X86_TC_KEY": "*",
                  "VMMATE_PROXY_PASSWORD": "*", "VMMATE_PROXY_AUTH": "*", "VMMATE_STORE_CRED": "*", "VMMATE_FEED_SECRET": "*",
                  "VMMATE_FEED_TOKEN": "*"}, sw
    req = requested_switches(sw, {"VMMATE_D3D_A8_R8", "VMMATE_GPU_PASSES", "VMMATE_GDI"})
    assert req == {"VMMATE_D3D_A8_R8": "1", "VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}, req  # FLIPS: the controller's
    assert requested_switches(sw, None) == {}
    assert switch_lost(req, {"forwarded": {"VMMATE_D3D_A8_R8": "1", "VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}}) == []
    assert switch_lost(req, {"forwarded": {"VMMATE_GDI": "0"}}) == ["VMMATE_D3D_A8_R8", "VMMATE_GPU_PASSES"]
    # a value the controller changed is lost too (hoist,merge asked, hoist forwarded; GDI=0 asked, 1 forwarded)
    assert switch_lost(req, {"forwarded": {"VMMATE_D3D_A8_R8": "1", "VMMATE_GDI": "1", "VMMATE_GPU_PASSES": "hoist"}}) == \
        ["VMMATE_GDI", "VMMATE_GPU_PASSES"]
    assert switch_lost(req, {"forwarded": {"VMMATE_D3D_A8_R8": "*", "VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}}) == []
    assert switch_lost({"VMMATE_HOSTNAME": "*"}, {"forwarded": {"VMMATE_HOSTNAME": "*"}}) == []
    assert switch_lost(req, {"run": "x"}) is None
    # VMMATE_PERFMODE is always checked: off may go unforwarded, a mode must arrive as itself, a leak is lost
    pm = requested_switches({"VMMATE_PERFMODE": "spatial", "VMMATE_GDI": "0"}, {"VMMATE_GDI"})
    assert pm == {"VMMATE_PERFMODE": "spatial", "VMMATE_GDI": "0"}, pm
    assert switch_lost(pm, {"forwarded": {"VMMATE_PERFMODE": "spatial", "VMMATE_GDI": "0"}}) == []
    assert switch_lost(pm, {"forwarded": {"VMMATE_GDI": "0"}}) == ["VMMATE_PERFMODE"]
    assert switch_lost(pm, {"forwarded": {"VMMATE_PERFMODE": "interp", "VMMATE_GDI": "0"}}) == ["VMMATE_PERFMODE"]
    off = {"VMMATE_PERFMODE": "0"}
    assert switch_lost(off, {"forwarded": {}}) == [] and switch_lost(off, {"forwarded": {"VMMATE_PERFMODE": "off"}}) == []
    assert switch_lost(off, {"forwarded": {"VMMATE_PERFMODE": "spatial"}}) == ["VMMATE_PERFMODE"]
    assert switch_lost({"VMMATE_PERFMODE": "*"}, {"forwarded": {"VMMATE_PERFMODE": "spatial"}}) == []
    assert switch_lost({"VMMATE_PERFMODE": "*"}, {"forwarded": {}}) == ["VMMATE_PERFMODE"]
    assert requested_switches(off, {"VMMATE_GDI"}) == off
    with tempfile.TemporaryDirectory() as d:  # a performance-mode results file is never the runtime's latest
        old_out2, OUTDIR = OUTDIR, d
        try:
            json.dump({"results": [], "perfmode": "perfmode=spatial scale=67"}, open(results_path("2026-11-08", "vmmate", "e1-pm-spatial-s67"), "w"))
            assert latest("vmmate") is None and perfmode_run(results_path("2026-11-08", "vmmate", "e1-pm-spatial-s67"))
            json.dump({"results": [], "perfmode": "perfmode=off"}, open(results_path("2026-11-07", "vmmate", "e1"), "w"))
            assert latest("vmmate") == results_path("2026-11-07", "vmmate", "e1")
        finally:
            OUTDIR = old_out2
    perfmode.selftest()
    # the controller's rewrites (REWRITES): process switches 1/0 else the flip default, NETNS, VIRTUAL_ADAPTER, its own values
    for name, asked, want in (("VMMATE_GDI", "0", "0"), ("VMMATE_AUDIO", "1", "1"), ("VMMATE_GDI_DC", "verify", SKIP),
                              ("VMMATE_INPUT", " 1", "1"), ("VMMATE_NETNS", "0", "0"), ("VMMATE_NETNS", "2", "1"),
                              ("VMMATE_VIRTUAL_ADAPTER", "0", "0"), ("VMMATE_VIRTUAL_ADAPTER", "1", ABSENT_OK),
                              ("VMMATE_D3D12", "wine", SKIP), ("VMMATE_HOSTNAME", "x", SKIP), ("VMMATE_SCREEN", "x", SKIP),
                              ("VMMATE_GPU_STATS", "1", "1"), ("VMMATE_GPU_PASSES", "hoist", "hoist"),
                              ("VMMATE_VSYNC", "off", "off"), ("VMMATE_VSYNC", "observe", "observe"),
                              ("VMMATE_VSYNC", "real", ABSENT_OK), ("VMMATE_VSYNC", "0", ABSENT_OK),
                              ("VMMATE_VSYNC", "virtual", ABSENT_OK)):
        assert expected_value(name, asked) == want, (name, asked, expected_value(name, asked))
    assert switch_lost({"VMMATE_GDI_DC": "verify", "VMMATE_NETNS": "2", "VMMATE_VIRTUAL_ADAPTER": "1", "VMMATE_D3D12": "wine"},
                       {"forwarded": {"VMMATE_GDI_DC": "1", "VMMATE_NETNS": "1", "VMMATE_D3D12": "vmmate"}}) == []
    assert switch_lost({"VMMATE_NETNS": "0"}, {"forwarded": {"VMMATE_NETNS": "1"}}) == ["VMMATE_NETNS"]
    # PDN1: a VMMATE_D2D=0 arm is scored (the controller forwards its 0); 1 arrives as fx
    assert switch_lost({"VMMATE_D2D": "0"}, {"forwarded": {"VMMATE_D2D": "0"}}) == []
    assert switch_lost({"VMMATE_D2D": "1"}, {"forwarded": {"VMMATE_D2D": "fx"}}) == []
    assert switch_lost({"VMMATE_D2D": "0"}, {"forwarded": {"VMMATE_D2D": "fx"}}) == ["VMMATE_D2D"]
    assert switch_lost({"VMMATE_D2D": "0"}, {"forwarded": {}}) == ["VMMATE_D2D"]
    # DOTNET_WXOFF is always checked (CHECKED) and normalized to 0/1 (REWRITES)
    assert requested_switches({"VMMATE_DOTNET_WXOFF": "0", "VMMATE_GDI": "0"}, {"VMMATE_GDI"}) == {
        "VMMATE_DOTNET_WXOFF": "0", "VMMATE_GDI": "0"}
    assert expected_value("VMMATE_DOTNET_WXOFF", "0") == "0"
    assert expected_value("VMMATE_DOTNET_WXOFF", "1") == "1"
    assert expected_value("VMMATE_DOTNET_WXOFF", "yes") == "1"
    assert switch_lost({"VMMATE_DOTNET_WXOFF": "0"}, {"forwarded": {"VMMATE_DOTNET_WXOFF": "0"}}) == []
    assert switch_lost({"VMMATE_DOTNET_WXOFF": "1"}, {"forwarded": {"VMMATE_DOTNET_WXOFF": "1", "DOTNET_EnableWriteXorExecute": "0"}}) == []
    assert switch_lost({"VMMATE_DOTNET_WXOFF": "0"}, {"forwarded": {"VMMATE_DOTNET_WXOFF": "1"}}) == ["VMMATE_DOTNET_WXOFF"]
    assert switch_lost({"VMMATE_DOTNET_WXOFF": "1"}, {"forwarded": {}}) == ["VMMATE_DOTNET_WXOFF"]
    class S:
        runtime = "vmmate"
    class W:
        runtime = "wine"
    # dotnet_wx evidence is recorded for vmmate whenever "forwarded" is a dict, even with REQUESTED empty
    assert not REQUESTED
    r_wx = {}
    note_forwarded(S, r_wx, {"forwarded": {"DOTNET_EnableWriteXorExecute": "0"}})
    note_forwarded(S, r_wx, {"forwarded": {"DOTNET_EnableWriteXorExecute": "0"}})
    assert r_wx == {"dotnet_wx": ["0"]}, r_wx
    note_forwarded(S, r_wx, {"forwarded": {"VMMATE_GDI": "0"}})
    assert r_wx == {"dotnet_wx": ["0", "absent"]}, r_wx
    r_wx_absent = {}
    note_forwarded(S, r_wx_absent, {"forwarded": {}})
    assert r_wx_absent == {"dotnet_wx": ["absent"]}, r_wx_absent
    r_wx_nofw = {}
    note_forwarded(S, r_wx_nofw, {})
    assert r_wx_nofw == {}, r_wx_nofw
    r_wx_wine = {}
    note_forwarded(W, r_wx_wine, {"forwarded": {"DOTNET_EnableWriteXorExecute": "0"}})
    assert r_wx_wine == {}, r_wx_wine
    REQUESTED.update(req)
    r = {}
    note_forwarded(S, r, {"forwarded": {"VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}})
    note_forwarded(S, r, {})
    assert r == {"dotnet_wx": ["absent"], "switch_lost": ["VMMATE_D3D_A8_R8"], "forwarded_unknown": True}, r
    # a console unit's run has no Direct3D face unless the controller forwarded D3D_LOG: D3D_FACE switches
    # (forward_d3d_profile: D3D_A8_R8, VSYNC, ...) are absent-ok when D3D_LOG is absent, even if gpu_imports is set
    # (PowerShell's wpfgfx imports d3dcompiler but a console `run` of pwsh.exe gets no Direct3D override)
    assert got_d3d_face({"forwarded": {"VMMATE_GDI": "0"}}, True) is False
    assert got_d3d_face({"forwarded": {"VMMATE_D3D_LOG": "*"}}, False) is True
    assert got_d3d_face({}, True) is True and got_d3d_face({}, False) is False
    D3D_FACE.update(("D3D_A8_R8", "VSYNC"))
    REQUESTED["VMMATE_VSYNC"] = "off"
    r = {}
    note_forwarded(S, r, {"forwarded": {"VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}}, d3d_face=False)
    assert r == {"dotnet_wx": ["absent"]}, r
    note_forwarded(S, r, {"forwarded": {"VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}})
    assert r == {"dotnet_wx": ["absent"], "switch_lost": ["VMMATE_D3D_A8_R8", "VMMATE_VSYNC"]}, r

    class C(S):
        def __init__(self, fw):
            self.fw = fw

        def call(self, tool, **kw):
            out = {"output": "ok", "exit_code": 0}
            if self.fw is not None:
                out["forwarded"] = self.fw
            return True, out, None

        def cleanup_call(self, tool, **kw):
            return True, {}, None
    capp = {"check": {"cli": {"args": [], "expect": "ok"}}}
    base_fw = {"VMMATE_GDI": "0", "VMMATE_GPU_PASSES": "hoist,merge"}
    # forwarded without D3D_LOG + VSYNC=off requested -> no switch_lost for VSYNC (even with gpu_imports)
    r = check_cli(C(base_fw), capp, "e", "C:\\x.exe", {})
    assert r.get("verdict") == "works" and "switch_lost" not in r, r
    r = check_cli(C(base_fw), capp, "e", "C:\\x.exe", {"gpu_imports": ["wpfgfx_cor3.dll: d3dcompiler_47.dll"]})
    assert r.get("verdict") == "works" and "switch_lost" not in r, r
    # forwarded with VMMATE_D3D_LOG "*" and no VSYNC -> VSYNC lost
    r = check_cli(C({**base_fw, "VMMATE_D3D_LOG": "*", "VMMATE_D3D_A8_R8": "1"}), capp, "e", "C:\\x.exe", {})
    assert r.get("verdict") == "works" and r.get("switch_lost") == ["VMMATE_VSYNC"], r
    # forwarded with D3D_LOG and VSYNC=off -> not lost
    r_ok = check_cli(C({**base_fw, "VMMATE_D3D_LOG": "*", "VMMATE_D3D_A8_R8": "1", "VMMATE_VSYNC": "off"}), capp, "e", "C:\\x.exe", {})
    assert r_ok.get("verdict") == "works" and "switch_lost" not in r_ok, r_ok
    # forwarded missing -> forwarded_unknown (old controller fallback)
    r_miss = check_cli(C(base_fw), capp, "e", "C:\\x.exe", {"gpu_imports": ["x.exe: d3d11.dll"]})
    assert r_miss.get("d3d_face_missing") is True and "switch_lost" not in r_miss, r_miss
    r_wpf = check_cli(C(base_fw), capp, "e", "C:\\x.exe", {"gpu_imports": ["wpfgfx_cor3.dll: d3dcompiler_47_cor3.dll"]})
    assert "d3d_face_missing" not in r_wpf, r_wpf
    r_unk = check_cli(C(None), capp, "e", "C:\\x.exe", {"gpu_imports": ["x.exe: d3d11.dll"]})
    assert r_unk.get("verdict") == "works" and r_unk.get("forwarded_unknown") is True and "switch_lost" not in r_unk, r_unk
    D3D_FACE.discard("D3D_A8_R8")
    D3D_FACE.discard("VSYNC")
    REQUESTED.clear()
    assert not scored(r) and scored({"verdict": "works"}) and not scored(None)
    # headline: lost units out of the verdict counts and the denominator, unverified ones counted
    ids = [a["id"] for a in suite()]
    h = headline({"vmmate": {ids[0]: {"verdict": "works"}, ids[1]: {"verdict": "works", "switch_lost": ["VMMATE_X"]},
                             ids[2]: {"verdict": "works", "forwarded_unknown": True}}})["runtimes"]["vmmate"]
    assert h["works"] == 2 and h["switch_lost"] == 1 and h["forwarded_unknown"] == 1, h
    assert h["working_pct"] == round(100 * 2 / (len(ids) - 1), 1), h
    # working apps with an error dialog (a gap since H1) are counted apart; a warm box counts, other gaps do not
    h = headline({"vmmate": {ids[0]: {"verdict": "works_with_gaps", "gap_list": [{"kind": "error_dialog", "what": "x"}]},
                             ids[1]: {"verdict": "works_with_gaps", "gap_list": [{"kind": "warm", "what": "w"}], "warm_error_box": {"title": "W"}},
                             ids[2]: {"verdict": "works_with_gaps", "gap_list": [{"kind": "close", "what": "c"}]},
                             ids[3]: {"verdict": "works_with_gaps", "gap_list": [{"kind": "network_notice", "what": "n"}]}}})
    c = h["runtimes"]["vmmate"]
    assert c["working"] == 4 and c["error_dialog"] == 2 and c["network_notice"] == 1, c
    saved_docs = DOCS
    with tempfile.TemporaryDirectory() as d:
        globals()["DOCS"] = d
        try:
            write_md([], {"vmmate": {}}, {"vmmate": ("f.json", "e", "d")}, h, {}, "")
            md = open(os.path.join(d, "compat-v1.md")).read()
        finally:
            globals()["DOCS"] = saved_docs
    assert f"**4 ({c['working_pct']} %)**, of which with an error dialog: 2 (network notices not counted: 1) |" in md, md[:1500]
    import io
    with tempfile.TemporaryDirectory() as d:
        fa, fb = os.path.join(d, "a.json"), os.path.join(d, "b.json")
        json.dump({"engine": "a", "results": [{"id": "p", "verdict": "works"}, {"id": "q", "verdict": "works"}]}, open(fa, "w"))
        json.dump({"engine": "b", "results": [{"id": "p", "verdict": "fails", "switch_lost": ["VMMATE_D3D_A8_R8"]},
                                              {"id": "q", "verdict": "fails", "forwarded_unknown": True}]}, open(fb, "w"))
        buf, old = io.StringIO(), sys.stdout
        sys.stdout = buf
        try:
            cmd_diff([fa, fb])
        finally:
            sys.stdout = old
        txt = buf.getvalue()
        assert "regressed 1, same verdict 0, 1 not compared (switch lost); switches unverified" in txt, txt
        assert "A 0, B 1" in txt and "VMMATE_D3D_A8_R8) p" in txt, txt
        gap = {"verdict": "works_with_gaps", "gap_list": [{"kind": "close_dialog", "what": "Save changes?"}]}
        json.dump({"engine": "a", "results": [{"id": "p", "verdict": "works"}, {"id": "r", "verdict": "works"}]}, open(fa, "w"))
        json.dump({"engine": "b", "results": [{"id": "p", "verdict": "fails", "switch_lost": ["VMMATE_X"]},
                                              dict(gap, id="r", close_dialogs=["Save changes?"])]}, open(fb, "w"))
        sys.stdout = buf = io.StringIO()
        try:
            cmd_diff([fa, fb])
        finally:
            sys.stdout = old
        txt = buf.getvalue()
        assert "same verdict 1, 1 not compared (switch lost)" in txt and "predates the check) r: Save changes?" in txt, txt
    selftest_ready_transport()
    selftest_readiness()
    selftest_evidence()
    selftest_errorbox()
    selftest_crash_logs()
    selftest_render_image()
    selftest_grade()
    selftest_install_app()
    selftest_setup_evidence()
    selftest_desktop_callers()
    selftest_cx_arm()
    selftest_bookkeeping()
    testconsent.selftest()
    compat.selftest()
    print("compat-v1 selftest: ok")


def selftest_cx_arm():
    """An isolated CrossOver arm refuses a controller without VMMATE_CROSSOVER_BOTTLES; the default arm never checks.
    Without cxarm.py, crossover entry points refuse, clean-bases' listing copes with None, and `all` leaves crossover out."""
    import tempfile
    global cxarm, CXARM, CX_APP, CX, CX_BOTTLES
    keep = (cxarm, CXARM, CX_APP, CX, CX_BOTTLES)

    def check_missing():
        for fn in (
            lambda: engine_label("crossover"),
            lambda: cx_controller_ready(),
            lambda: session("crossover", os.devnull, allow_desktop=True),
            lambda: cmd_setup_bases(["--runtime", "crossover"]),
            lambda: cmd_run(["--runtime", "crossover"]),
            lambda: cmd_errbox_arms(["--runtime", "vmmate,crossover"]),
        ):
            try:
                fn()
                raise AssertionError("missing cxarm was not refused")
            except SystemExit as e:
                assert str(e) == NO_CXARM_MSG, e
        try:
            session("crossover", os.devnull)
            raise AssertionError("crossover without allow_desktop was not refused")
        except DesktopRefused:
            pass
        assert cx_bottle_names() == []
        assert not ours(BASE["crossover"]) and not ours("vmmate-selftest")
        assert all_runtimes() == ["vmmate", "winehq"] and "crossover" in RUNTIMES

    try:
        if cxarm is not None:
            assert all_runtimes() == list(RUNTIMES)
            with tempfile.TemporaryDirectory() as t:
                old, new = os.path.join(t, "old"), os.path.join(t, "new")
                open(old, "wb").write(b"\0" * 64 + b"VMMATE_CROSSOVER_APP" + b"\0" * 64)
                open(new, "wb").write(b"\0" * 64 + b"VMMATE_CROSSOVER_BOTTLES" + b"\0" * 64)
                CXARM = cxarm.Arm("t", {"app": os.path.join(t, "No.app"), "root": t, "winearch": "arm64", "build": None})
                cx_controller_ready(new)
                try:
                    cx_controller_ready(old)
                    raise AssertionError("an old controller passed")
                except SystemExit as e:
                    assert "VMMATE_CROSSOVER_BOTTLES" in str(e), e
                CXARM = cxarm.Arm("d", cxarm.ARMS["crossover-26.3"])
                cx_controller_ready(old)
                assert engine_label("crossover").startswith("crossover")
            cxarm = CXARM = CX_APP = CX = CX_BOTTLES = None
        check_missing()
    finally:
        cxarm, CXARM, CX_APP, CX, CX_BOTTLES = keep


# errbox-arms: does each arm record the same evidence for the same 32-bit box? On the native arm64 engine
# a 32-bit app's window text is read through the 64-bit helper, while CrossOver and WineHQ have an x86 helper.
ARMS_TITLE = "ErrboxProbe"
ARMS_VBS = f'MsgBox "{ARMS_TITLE} failed to start: OpenGL 4.3 or higher is required.", 16, "{ARMS_TITLE}"\r\n'
ARMS_APP = {"id": "errbox-arms", "check": {"window": "^" + ARMS_TITLE + "$"}}
ARMS_KEYS = ("title", "class", "buttons", "text", "controls_ok", "text_ok", "rule", "phrase")


def errbox_arm(s, rt, wait_s=60):
    """One arm: a fresh environment of the arm's base, a 32-bit MsgBox (wscript.exe from syswow64 running a one-line
    VBScript written into drive_c), its window probed as compat-v1 probes a suspicious window, the rule's verdict on
    it; the environment destroyed. {title, class, buttons, text, controls_ok, text_ok, rule, phrase} or {error}."""
    ok, env, _ = s.call("env_create", base=BASE[rt])
    if not ok:
        return {"error": "env_create: " + json.dumps(env)[:200]}
    record_bottle(rt, env)
    eid = env["env"]
    try:
        with open(os.path.join(env["dir"], "drive_c", "errbox-arms.vbs"), "w", newline="") as f:
            f.write(ARMS_VBS)
        ok, o, _ = s.call("launch", env=eid, exe="C:\\windows\\syswow64\\wscript.exe", args=["C:\\errbox-arms.vbs"],
                          ready_ms=1500, display="headless")
        if not ok:
            return {"error": "launch: " + json.dumps(o)[:300]}
        t, win = time.monotonic(), None
        while not win and time.monotonic() - t < wait_s:
            win = find_win(s, eid, ARMS_APP["check"]["window"])
            if not win:
                time.sleep(0.5)
        if not win:
            return {"error": f"no {ARMS_TITLE} window in {wait_s} s (saw {[x.get('title') for x in windows(s, eid)][:5]})"}
        ev = window_evidence(win)
        probe_window(s, eid, ev)
        eb, _, _ = errorbox.grade(ARMS_APP, {"hold_main": ev, "paint_s": 0.0})
        return {**{k: ev.get(k) for k in ARMS_KEYS[:6]}, "rule": (eb or {}).get("rule"), "phrase": (eb or {}).get("phrase")}
    finally:
        stop_env(s, eid)
        try:
            s.cleanup_call("env_destroy", timeout=180, env=eid)
        except compat.SessionError:
            pass


def cmd_errbox_arms(argv):
    """errbox-arms [--runtime vmmate,crossover] [--allow-desktop]: the same 32-bit box on each arm, its recorded
    evidence side by side, and SAME or DIFF per field. Exit 0 when every arm answered and agrees, else 1."""
    default_rt = "vmmate,crossover" if CXARM is not None else "vmmate,winehq"
    o = parse(argv, {"--runtime": default_rt, "--allow-desktop": False})
    rts = [x for x in o["--runtime"].split(",") if x]
    if not rts or any(rt not in RUNTIMES for rt in rts):
        print(f"compat-v1 errbox-arms: --runtime takes {','.join(RUNTIMES)}", file=sys.stderr)
        sys.exit(2)
    if "crossover" in rts:
        require_cxarm()
    guard_desktop([], rts, "headless", o["--allow-desktop"])
    preflight()
    os.makedirs(WORK, exist_ok=True)
    got = {}
    with unitrun.SlotLock("apps", cmd="compat-v1.py errbox-arms"):  # no GPU: a message box
        for rt in rts:
            s = None
            try:
                s = session(rt, os.path.join(WORK, f"errbox-arms-{rt}.err"), allow_desktop=o["--allow-desktop"])
                if rt == "vmmate":
                    BASE["vmmate"] = vmmate_base(s)
                got[rt] = errbox_arm(s, rt)
            except Exception as e:  # noqa: BLE001 - the other arms still run
                got[rt] = {"error": repr(e)[:300]}
            finally:
                if s:
                    s.close()
    print(errbox_arms_report(got))
    sys.exit(0 if errbox_arms_agree(got) else 1)


def errbox_arms_agree(got):
    return all("error" not in g for g in got.values()) and all(
        len({json.dumps(g.get(k), sort_keys=True) for g in got.values()}) == 1 for k in ARMS_KEYS)


def errbox_arms_report(got):
    lines = [f"{rt}: " + (f"ERROR {g['error']}" if "error" in g else json.dumps(g, sort_keys=True)) for rt, g in got.items()]
    ok = {rt: g for rt, g in got.items() if "error" not in g}
    for k in ARMS_KEYS:
        vals = {json.dumps(g.get(k), sort_keys=True) for g in ok.values()}
        lines.append(f"  {k}: {'SAME' if len(vals) <= 1 else 'DIFF ' + ' | '.join(f'{rt}={json.dumps(g.get(k))[:120]}' for rt, g in ok.items())}")
    lines.append("errbox-arms: " + ("the arms record the same evidence" if errbox_arms_agree(got) else "the arms differ or an arm failed"))
    return "\n".join(lines)


def selftest_errorbox():
    """The error-box rule (errorbox.py) on its recorded fixtures; check_gui end to end on a fake controller (Blender's
    box as its only window: fails at stage error_box with the box's text; its real window: works with no extra call);
    the desktop guard; the read-only re-grade tool over a temporary results tree."""
    import io
    import subprocess
    import tempfile
    global QUICK, ERRORBOX
    n = errorbox.selftest(os.path.join(ROOT, "tests/compat/fixtures/errorbox/cases.json"))
    assert n >= 15, n
    box = {"hwnd": 65568, "pid": 32, "title": "Blender - Unsupported Graphics Card Configuration", "class": "#32770",
           "rect": [700, 400, 1158, 591], "visible": True, "enabled": True, "hung": False, "parent": 0}
    real = dict(box, hwnd=70000, title="Blender", **{"class": "GHOST_WindowClass"}, rect=[0, 0, 1920, 1080])
    text = "A graphics card and driver with support for OpenGL 4.3 or higher is required."

    class S:
        runtime = "vmmate"
        windows_error = None

        def __init__(self, wins, detail=0.09, controls=None, texts=None, controls_fail=False):
            self.wins, self.closed, self.calls, self.detail = wins, False, [], detail
            self.controls = controls if controls is not None else [{"class": "Static", "title": text, "visible": True},
                                                                    {"class": "Button", "title": "&OK", "visible": True}]
            self.texts, self.controls_fail = texts if texts is not None else [text], controls_fail

        def call(self, tool, **a):
            self.calls.append(tool)
            if tool == "windows":
                return True, {"windows": [] if self.closed else self.wins}, {}
            if tool == "status":
                return True, {"status": [{"live_run": None if self.closed else "r1", "state": "exited" if self.closed else "running"}]}, {}
            if tool == "screenshot":
                return True, {"detail": self.detail, "source": "frame"}, {}
            if tool == "controls":
                if self.controls_fail:
                    return False, {"error": {"kind": "timeout", "message": "helper did not answer"}}, {}
                return True, {"controls": self.controls}, {}
            if tool == "read_text":
                return True, {"texts": [{"text": t} for t in self.texts]}, {}
            if tool == "close":
                self.closed = True
            return True, {"run": "r1"}, {}

        def cleanup_call(self, tool, timeout=None, **a):
            return True, {}, {}
    app = {"id": "blender", "name": "Blender", "check": {"window": "Blender"}, "action": []}
    saved = QUICK
    QUICK = True

    def gui(s, a=app, rt="vmmate"):
        return check_gui(s, a, "e1", "C:\\blender.exe", {"id": a["id"]}, d, rt, "headless")
    try:
        with tempfile.TemporaryDirectory() as d:
            s = S([box])
            r = gui(s)
            assert r["verdict"] == "fails" and r["stage"] == "error_box" and r["closed_cleanly"] and r["close_dialogs"] == [], r
            eb = r["error_box"]
            assert eb["title"] == box["title"] and eb["rule"] == "message_box" and eb["buttons"] == ["OK"], eb
            assert eb["phrase"].lower() == "unsupported" and "OpenGL 4.3" in eb["text"] and "OpenGL 4.3" in r["reason"], eb
            assert r["main_window"]["class"] == "#32770" and r["main_window"]["size"] == [458, 191], r["main_window"]
            assert r["hold_main"]["controls_ok"] and r["hold_main"]["text_ok"], r["hold_main"]
            assert plain_gap(r) == "it shows an error message instead of its window", plain_gap(r)
            s = S([real])
            r = gui(s)
            assert r["verdict"] == "works" and "error_box" not in r and r["hold_main"]["size"] == [1920, 1080], r
            # VMMATE_CV1_WINDOW_RETRY: an empty window list at load above --max-load relaunches once
            global RUN_MAX_LOAD

            class Late(S):
                def call(self, tool, **a):
                    if tool == "launch":
                        self.launches = getattr(self, "launches", 0) + 1
                    if tool == "windows" and getattr(self, "launches", 0) < 2:
                        return True, {"windows": []}, {}
                    return S.call(self, tool, **a)
            quick_app = dict(app, ready_s=0.6)
            saved_load, saved_max, saved_env = load1, RUN_MAX_LOAD, os.environ.get("VMMATE_CV1_WINDOW_RETRY")
            try:
                RUN_MAX_LOAD = 6.0
                os.environ["VMMATE_CV1_WINDOW_RETRY"] = "1"
                globals()["load1"] = lambda: 8.5
                s = Late([real])
                r = gui(s, quick_app)
                assert r["verdict"] == "works" and r["window_retry"] == 1 and r["window_retry_load"] == 8.5, r
                assert r["window_retry_first"]["seen"] == [] and s.calls.count("launch") == 2, (r, s.calls)
                globals()["load1"] = lambda: 3.0
                r = gui(Late([real]), quick_app)
                assert r["verdict"] == "fails" and r["stage"] == "window" and "window_retry" not in r, r
                os.environ["VMMATE_CV1_WINDOW_RETRY"] = "0"
                globals()["load1"] = lambda: 8.5
                r = gui(Late([real]), quick_app)
                assert r["verdict"] == "fails" and "window_retry" not in r, r
                os.environ["VMMATE_CV1_WINDOW_RETRY"] = "1"
                r = gui(S([dict(real, title="Other")]), quick_app)
                assert r["verdict"] == "fails" and r["seen"] == ["Other"] and "window_retry" not in r, r
            finally:
                globals()["load1"], RUN_MAX_LOAD = saved_load, saved_max
                if saved_env is None:
                    os.environ.pop("VMMATE_CV1_WINDOW_RETRY", None)
                else:
                    os.environ["VMMATE_CV1_WINDOW_RETRY"] = saved_env
            assert "controls" not in s.calls and "read_text" not in s.calls, s.calls  # a normal app: no extra call
            # H1: the box modal over the real window that painted (no action): a gap, the app went on
            s = S([dict(box, parent=70000), dict(real, enabled=False)])
            r = gui(s)
            assert r["verdict"] == "works_with_gaps" and [g["kind"] for g in r["gap_list"]] == ["error_dialog"], r
            # ... over a main window whose action failed: the app is blocked
            s = S([dict(box, parent=70000), dict(real, enabled=False)])
            r = gui(s, dict(app, action=[{"do": "wait_title", "re": "^never$", "timeout": 0.1}]))
            assert r["verdict"] == "fails" and r["error_box"]["rule"] == "modal message_box", r.get("error_box")
            # V1: the network rule never applies to the main window: a main window that is a network box, or a
            # Direct3D box that says "update your graphics driver", fails on every arm
            def said(t):
                return dict(controls=[{"class": "Static", "title": t, "visible": True},
                                      {"class": "Button", "title": "OK", "visible": True}], texts=[t])
            net = "Could not connect to the license server."
            for t in (net, "Unable to initialize Direct3D 11. Please update your graphics driver."):
                for rt in ("vmmate", "crossover"):
                    r = gui(S([dict(box, title="Blender")], **said(t)), rt=rt)
                    assert r["verdict"] == "fails" and r["stage"] == "error_box" and not r["error_box"].get("network"), (rt, r)
            # a modal network box over a main window whose action failed: needs_network offline, fails online
            fail_act = dict(app, action=[{"do": "wait_title", "re": "^never$", "timeout": 0.1}])
            r = gui(S([dict(box, title="Blender", parent=70000), dict(real, enabled=False)], **said(net)), fail_act)
            assert r["verdict"] == "needs_network" and r["stage"] == "error_box" and r["error_box"]["network"] == "connect to the license server", r
            assert "connect to the license server" in r["network_note"], r
            r = gui(S([dict(box, title="Blender", parent=70000), dict(real, enabled=False)], **said(net)), fail_act, rt="crossover")
            assert r["verdict"] == "fails" and r["stage"] == "error_box" and not r["error_box"].get("network"), r
            # ... the same box naming another failure too: fails offline as well
            both = "Could not connect to the license server. Unable to initialize Direct3D 11."
            r = gui(S([dict(box, title="Blender", parent=70000), dict(real, enabled=False)], **said(both)), fail_act)
            assert r["verdict"] == "fails" and not r["error_box"].get("network"), r
            # V2: over a working main window, offline: a network_notice gap (listed); online: an error_dialog gap
            r = gui(S([dict(box, title="Blender", parent=70000), dict(real, enabled=False)], **said(net)))
            assert r["verdict"] == "works_with_gaps" and [g["kind"] for g in r["gap_list"]] == ["network_notice"], r
            assert r["network_notice"]["network"] == "connect to the license server" and "network comes up" in plain_gap(r), plain_gap(r)
            r = gui(S([dict(box, title="Blender", parent=70000), dict(real, enabled=False)], **said(net)), rt="crossover")
            assert r["verdict"] == "works_with_gaps" and [g["kind"] for g in r["gap_list"]] == ["error_dialog"], r
            # V3: a "Do not show again" check box (the helper's checked field) is not an answer: still a box
            s = S([dict(box, title="Blender")], controls=[{"class": "Static", "title": "Failed to load plugin foo_fx.dll.", "visible": True},
                                                          {"class": "Button", "title": "&Do not show again", "visible": True, "checked": False},
                                                          {"class": "Button", "title": "OK", "visible": True}],
                  texts=["Failed to load plugin foo_fx.dll."])
            r = gui(s)
            assert r["verdict"] == "fails" and r["error_box"]["buttons"] == ["OK"] and r["error_box"]["phrase"] == "Failed to", r.get("error_box")
            assert {"class": "Button", "visible": True, "checked": False} in r["hold_main"]["controls"], r["hold_main"]
            # H2: a WinForms exception box (WindowsForms10 buttons, a hidden details Edit) is probed as a box
            wf = "WindowsForms10.%s.app.0.141b42a_r9_ad1"
            exc = "Unhandled exception has occurred in your application. If you click Continue, the application will ignore this error."
            ctl = [{"class": wf % "BUTTON", "title": t, "visible": True} for t in ("&Details", "&Continue", "&Quit")] + \
                  [{"class": wf % "STATIC", "title": exc, "visible": True}, {"class": wf % "EDIT", "title": "System.NullReferenceException", "visible": False}]
            ig = {"id": "ig", "name": "ImageGlass", "check": {"window": "ImageGlass"}, "action": []}
            s = S([dict(box, title="ImageGlass", rect=[0, 0, 560, 320], **{"class": wf % "Window.8"})], controls=ctl, texts=[])
            r = gui(s, ig)
            assert r["verdict"] == "fails" and r["error_box"]["buttons"] == ["Details", "Continue", "Quit"], r.get("error_box")
            assert {"class": wf % "EDIT", "visible": False} in r["hold_main"]["controls"], r["hold_main"]
            # M1: a failed controls call never makes a failure (a 700x420 main window whose text says "failed to")
            foo = {"id": "foo", "name": "Foo", "check": {"window": "^Foo"}, "action": []}
            s = S([dict(box, title="Foo", rect=[0, 0, 700, 420], **{"class": "FooMain"})], controls_fail=True,
                  texts=["Backup failed to reach drive E:"])
            r = gui(s, foo)
            assert r["verdict"] == "works" and r["hold_main"]["probe_error"].startswith("controls: timeout"), r
            # L8: a hung window is not probed
            s = S([dict(box, hung=True)])
            r = gui(s)
            assert "controls" not in s.calls and "read_text" not in s.calls and r["hold_main"]["hung"], s.calls
            # the kill switch: evidence kept, no error_box verdict
            saved_eb, ERRORBOX = ERRORBOX, False
            try:
                s = S([box])
                r = gui(s)
                assert r["verdict"] == "works" and "error_box" not in r and r["hold_main"]["text"], r
            finally:
                ERRORBOX = saved_eb
            # M4: errbox-arms on fake arms (the evidence side by side; DIFF when the text differs)
            os.makedirs(os.path.join(d, "drive_c"), exist_ok=True)

            class A(S):
                def call(self, tool, **a):
                    if tool == "env_create":
                        return True, {"env": "e9", "dir": d}, {}
                    return super().call(tool, **a)
            mb = dict(box, title=ARMS_TITLE)
            saved_base = dict(BASE)
            try:
                g1, g2 = errbox_arm(A([mb]), "vmmate"), errbox_arm(A([mb]), "crossover")
                assert open(os.path.join(d, "drive_c", "errbox-arms.vbs"), newline="").read() == ARMS_VBS
                assert g1 == g2 and g1["rule"] == "message_box" and g1["buttons"] == ["OK"], (g1, g2)
                assert errbox_arms_agree({"vmmate": g1, "crossover": g2}) and "text: SAME" in errbox_arms_report({"vmmate": g1, "crossover": g2})
                g3 = errbox_arm(A([mb], controls=[{"class": "Button", "title": "OK", "visible": True}], texts=[]), "crossover")
                rep = errbox_arms_report({"vmmate": g1, "crossover": g3})
                assert not errbox_arms_agree({"vmmate": g1, "crossover": g3}) and "text: DIFF" in rep and "rule: DIFF" in rep, rep
                assert not errbox_arms_agree({"vmmate": g1, "winehq": {"error": "x"}})
                assert "no ErrboxProbe window" in errbox_arm(A([]), "vmmate", wait_s=0.5).get("error", "x")
            finally:
                BASE.clear()
                BASE.update(saved_base)
    finally:
        QUICK = saved
    # display: panels headless; desktop units only with --allow-desktop
    apps = [{"id": "a"}, {"id": "b", "display": "desktop"}]
    assert desktop_reasons(apps[:1], ["vmmate"], "headless") == []
    assert desktop_reasons(apps, ["vmmate"], "headless") == ['suite entries pinned to "display": "desktop": b']
    assert desktop_reasons(apps[:1], ["vmmate"], "desktop") == ["--display desktop"]
    assert desktop_reasons(apps[:1], ["vmmate", "crossover", "winehq"], "headless") == ["the crossover, winehq arms only have real Mac windows"]
    for args in ((apps, ["vmmate"], "headless", False), (apps[:1], ["crossover"], "headless", False),
                 (apps[:1], ["vmmate"], "desktop", False), (apps[:1], ["vmmate"], "x", True)):
        try:
            with contextlib.redirect_stderr(io.StringIO()):
                guard_desktop(*args)
            raise AssertionError(f"not refused: {args}")
        except SystemExit as e:
            assert e.code == 2, e.code  # the documented exit code
    assert guard_desktop(apps[:1], ["vmmate"], "headless", False) is False and guard_desktop(apps, ["vmmate"], "headless", True) is True
    # a module caller (msi-bench, launchers) asking for a CrossOver/WineHQ session without allow_desktop is refused
    # at the source, before any controller starts
    import importlib.util  # noqa: PLC0415
    spec = importlib.util.spec_from_file_location("compat_v1_caller", os.path.abspath(__file__))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    for rt in ("crossover", "winehq", "crossover=x"):
        try:
            mod.session(rt, os.devnull)
            raise AssertionError(f"a {rt} session was not refused")
        except mod.DesktopRefused as e:
            assert "refusing" in str(e), e
    assert not [a["id"] for a in suite() if a.get("display")], "suite-v1.json pins a display: panels run headless"
    # Paint.NET is up only once sample.png is open: a close while the document still loads crashes it in shutdown
    # (ObjectDisposedException in Document.set_Dirty, all 6 crashes of BET-PDN's BP6 on 16 Nov)
    pdn = next(a for a in suite() if a["id"] == "paintdotnet")
    assert re.search(pdn["check"]["window"], "sample.png - Paint.NET 5.1.12", re.I), pdn["check"]
    assert not re.search(pdn["check"]["window"], "Paint.NET 5.1.12", re.I), pdn["check"]
    # the re-grade tool: reads results and screenshot headers, writes and launches nothing
    with tempfile.TemporaryDirectory() as d:
        res, work = os.path.join(d, "results"), os.path.join(d, "work")
        os.makedirs(res)
        os.makedirs(os.path.join(work, "run1"))
        png = b"\x89PNG\r\n\x1a\n" + b"\x00\x00\x00\x0dIHDR" + (458).to_bytes(4, "big") + (191).to_bytes(4, "big") + b"\x08\x02\x00\x00\x00"
        open(os.path.join(work, "run1", "blender-vmmate-window.png"), "wb").write(png)
        rows = [{"id": "blender", "verdict": "works", "window_title": box["title"], "closed_cleanly": True, "close_dialogs": [],
                 "shot_window": {"path": "run1/blender-vmmate-window.png"}},
                {"id": "notepadpp", "verdict": "works", "window_title": "C:\\compat\\sample.txt - Notepad++"},
                {"id": "pinta", "verdict": "fails", "stage": "window"}]
        json.dump({"runtime": "crossover", "results": rows}, open(os.path.join(res, "2026-11-01-crossover-cx.json"), "w"))
        open(os.path.join(res, "results.jsonl"), "w").write(json.dumps(dict(rows[0], runtime="winehq")) + "\nnot json\n")

        def tree():
            return sorted((os.path.relpath(os.path.join(dp, f), d), os.stat(os.path.join(dp, f)).st_size,
                           os.stat(os.path.join(dp, f)).st_mtime_ns) for dp, _, fs in os.walk(d) for f in fs)
        before = tree()
        tool = [sys.executable, "-I", os.path.join(HERE, "compat-v1-regrade-errbox.py")]
        p = subprocess.run(tool + [res, "--work", work], capture_output=True, text=True, timeout=60)
        assert p.returncode == 0, p.stderr
        assert "blender [crossover]" in p.stdout and "blender [winehq]" in p.stdout and "works -> fails" in p.stdout, p.stdout
        assert "size 458x191 from window_title + screenshot size" in p.stdout and "notepadpp" not in p.stdout, p.stdout
        p = subprocess.run(tool + [res, "--work", work, "--json"], capture_output=True, text=True, timeout=60)
        js = [json.loads(x) for x in p.stdout.splitlines()]
        assert len(js) == 2 and {x["runtime"] for x in js} == {"crossover", "winehq"}, js
        assert all(x["new"] == "fails" and x["evidence"]["rule"] == "expect.title_not" for x in js), js
        assert tree() == before, "the re-grade tool changed files"
        assert subprocess.run(tool + ["--bogus"], capture_output=True, timeout=60).returncode == 2
        # hostile input: wrong field types, a symlinked results file, a FIFO, a screenshot path
        # outside --work; a needs_network run stays needs_network; no bytecode next to a copy of the tool
        bad = [{"id": "blender", "verdict": "works", "hold_main": {"size": "458x191", "title": 5, "controls": "x"}},
               {"id": ["x"], "verdict": "works"}, {"id": "blender", "verdict": "works", "window_title": ["a"]},
               {"id": "blender", "verdict": "works", "window_title": box["title"], "shot_window": {"path": "/etc/passwd"},
                "shot_action": {"path": "../../x.png"}, "hold_windows": "y", "warm_main_window": 7},
               {"id": "blender", "verdict": "needs_network", "window_title": box["title"]}, "junk", None]
        json.dump({"runtime": "vmmate", "results": bad}, open(os.path.join(res, "2026-11-02-vmmate-bad.json"), "w"))
        os.symlink(os.path.join(res, "2026-11-01-crossover-cx.json"), os.path.join(res, "2026-11-03-link.json"))
        os.mkfifo(os.path.join(res, "2026-11-04-fifo.json"))
        tdir = os.path.join(d, "toolcopy", "scripts")
        os.makedirs(tdir)
        for f in ("errorbox.py", "compat-v1-regrade-errbox.py"):
            shutil.copy(os.path.join(HERE, f), tdir)
        p = subprocess.run([sys.executable, "-I", os.path.join(tdir, "compat-v1-regrade-errbox.py"), res, "--work", work,
                            "--suite", os.path.join(ROOT, "tests/compat/suite-v1.json"), "--json"],
                           capture_output=True, text=True, timeout=60)
        assert p.returncode == 0, p.stderr
        js = [json.loads(x) for x in p.stdout.splitlines()]
        assert "2026-11-03-link.json" not in p.stdout and "not a regular file" in p.stderr and "fifo" in p.stderr, p.stderr
        assert not os.path.exists(os.path.join(tdir, "__pycache__")), os.listdir(tdir)
        vm = [x for x in js if x["file"].endswith("vmmate-bad.json")]
        assert [x["old"] for x in vm] == ["works"] and vm[0]["new"] == "fails" and vm[0]["evidence"]["size"] is None, vm
        assert all(x["evidence"]["screenshot"] in (None, "/etc/passwd") for x in vm), vm  # named, never opened
    # M3: diff against a file that predates the error-box check: an error_box failure is not compared
    with tempfile.TemporaryDirectory() as d:
        fa, fb = os.path.join(d, "a.json"), os.path.join(d, "b.json")
        # the older file's passing records are re-graded on their window titles: a new error box against a clean
        # title is a regression (s), against a title that is itself an error box the same failure (u); only a record
        # with no window evidence is not compared (p). error_dialog gaps are always compared (q, t); a network_notice
        # is not compared (n against works: same; v against another gap: not compared)
        json.dump({"engine": "a", "results": [{"id": "p", "verdict": "works", "close_dialogs": []},
                                              {"id": "q", "verdict": "works", "close_dialogs": [], "window_title": "Q"},
                                              {"id": "t", "verdict": "works_with_gaps", "gap_list": [{"kind": "render", "what": "w"}],
                                               "close_dialogs": [], "window_title": "T"},
                                              {"id": "n", "verdict": "works", "close_dialogs": [], "window_title": "N"},
                                              {"id": "s", "verdict": "works", "close_dialogs": [], "window_title": "S"},
                                              {"id": "u", "verdict": "works", "close_dialogs": [], "window_title": "U - Unsupported Graphics Card"},
                                              {"id": "v", "verdict": "works_with_gaps", "gap_list": [{"kind": "warm", "what": "w"}],
                                               "close_dialogs": [], "window_title": "V"}]},
                  open(fa, "w"))
        box = {"verdict": "fails", "stage": "error_box", "close_dialogs": []}
        json.dump({"engine": "b", "errorbox": "on", "results": [
            dict(box, id="p", error_box={"title": "P - Unsupported"}),
            {"id": "q", "verdict": "works_with_gaps", "gap_list": [{"kind": "error_dialog", "what": "x"}], "close_dialogs": [],
             "reason": "an error message is up beside the main window: Q"},
            {"id": "t", "verdict": "works_with_gaps", "gap_list": [{"kind": "error_dialog", "what": "y"}], "close_dialogs": []},
            {"id": "n", "verdict": "works_with_gaps", "gap_list": [{"kind": "network_notice", "what": "offline box"}], "close_dialogs": []},
            dict(box, id="s", error_box={"title": "S"}, reason="the app shows an error box instead of its window: S | GL refused"),
            dict(box, id="u", error_box={"title": "U - Unsupported Graphics Card"}),
            {"id": "v", "verdict": "works_with_gaps", "gap_list": [{"kind": "network_notice", "what": "z"}], "close_dialogs": []}]},
            open(fb, "w"))
        old, sys.stdout = sys.stdout, io.StringIO()
        try:
            cmd_diff([fa, fb])
            txt = sys.stdout.getvalue()
        finally:
            sys.stdout = old
        assert ("improved 0, regressed 2, same verdict 3, 1 not compared (error box: the other side predates the check and"
                " holds no window evidence), 1 not compared (gaps: one side's only gaps are of a check the other predates)") in txt, txt
        assert "- q: works -> works_with_gaps" in txt and "an error message is up beside the main window: Q" in txt, txt
        assert "- s: works -> fails (error_box: the app shows an error box instead of its window: S | GL refused)" in txt, txt
        assert "(re-graded, the older side predates the check) u: works -> fails" in txt and "- u" not in txt, txt
        assert "+ t" not in txt and "- t" not in txt and "- n" not in txt and "gap, not compared: the other side predates the check) n: offline" in txt, txt
        assert "(gaps, not compared: the other run has gaps of its own" in txt and ") v: works_with_gaps -> works_with_gaps" in txt, txt
        assert "error-box check: A absent (predates it), B on" in txt and "holds no window evidence) p: works -> fails" in txt, txt
    # The stored 28 Oct Blender record (works, its window the error box) fails at stage error_box when regraded;
    # a record with its real window and a record that already fails are left alone, and a second pass changes nothing
    blender = next(a for a in suite() if a["id"] == "blender")
    stored = {"id": "blender", "verdict": "works", "window_title": "Blender - Unsupported Graphics Card Configuration",
              "paint_s": 2.88, "action_ok": True, "closed_cleanly": True, "gap_list": []}
    assert regrade_error_box(blender, stored, "vmmate") and stored["verdict"] == "fails", stored
    assert stored["stage"] == "error_box" and stored["error_box"]["title"].endswith("Unsupported Graphics Card Configuration")
    assert stored["reason"].startswith("the app shows an error box instead of its window") and stored["regraded"].endswith("(2026-11-13)")
    assert plain_gap(stored) == "it shows an error message instead of its window", plain_gap(stored)
    assert not regrade_error_box(blender, stored, "vmmate"), stored
    real = {"id": "blender", "verdict": "works", "window_title": "Blender", "paint_s": 2.0, "action_ok": True, "gap_list": []}
    assert not regrade_error_box(blender, real, "vmmate") and real["verdict"] == "works", real
    assert not regrade_error_box(None, dict(stored, verdict="works"), "vmmate")


def selftest_render_image():
    """image_stats on PNGs made here (every filter type, RGB and RGBA) and the render_blank gap's plain words: a flat
    image (the VKF1 Mac pass r3 renders) is blank, a gradient with a shape is not; a file cut short, one over the size
    limits or one claiming more image data than IMAGE_MAX_IDAT is no answer."""
    def png(w, h, px, ch, filt):
        rows, prev = b"", bytes(w * ch)
        for y in range(h):
            line = bytes(c for x in range(w) for c in px(x, y)[:ch])
            enc = bytearray(line)
            for i in range(len(line)):
                a = line[i - ch] if i >= ch else 0
                b, c = prev[i], prev[i - ch] if i >= ch else 0
                p = {0: 0, 1: a, 2: b, 3: (a + b) // 2,
                     4: a if abs(b - c) <= abs(a - c) and abs(b - c) <= abs(a + b - 2 * c) else b if abs(a - c) <= abs(a + b - 2 * c) else c}[filt]
                enc[i] = (line[i] - p) & 255
            rows += bytes([filt]) + bytes(enc)
            prev = line

        def chunk(t, d):
            return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
        ctype = {3: 2, 4: 6}[ch]
        return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, ctype, 0, 0, 0))
                + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))

    def scene(x, y):
        inside = 20 <= x < 44 and 16 <= y < 40
        return (200, 120 + x, 40, 255) if inside else (x * 3, y * 3, 90, 255)
    for filt in range(5):
        for ch in (3, 4):
            flat = image_stats(png(64, 48, lambda x, y: (58, 58, 58, 255), ch, filt))
            assert flat["blank"] and flat["colours"] == 1 and flat["sd_luma"] == 0 and flat["mean_luma"] == 58, (filt, ch, flat)
            full = image_stats(png(64, 48, scene, ch, filt))
            assert not full["blank"] and full["colours"] > RENDER_COLOURS_MIN and full["sd_luma"] > RENDER_SD_MIN, (filt, ch, full)
            assert full["size"] == [64, 48]
    assert image_stats(b"not a png") is None
    good = png(64, 48, scene, 4, 4)
    assert image_stats(good[:len(good) // 2]) is None, "cut short (still being written)"
    for w, h in ((IMAGE_MAX_SIDE + 1, 1), (1, IMAGE_MAX_SIDE + 1), (4097, 4097), (0, 48)):
        assert image_stats(good[:16] + struct.pack(">II", w, h) + good[24:]) is None, (w, h)
    big = png(1, 1, lambda x, y: (1, 2, 3, 255), 3, 0)
    huge = big[:33] + struct.pack(">I", IMAGE_MAX_IDAT + 1) + b"IDAT"
    assert image_stats(huge) is None, "image data over IMAGE_MAX_IDAT"
    r = {"verdict": "works_with_gaps", "gap_list": [{"kind": "render_blank", "what": "renders come out blank (luma sd 0.5, 4 colours)"}]}
    assert plain_gap(r) == "renders come out blank", plain_gap(r)


def selftest_grade():
    """grade() on its recorded fixtures (tests/compat/fixtures/grade/cases.json): a crash or error dialog on a network
    app is never needs_network, a network_notice alone still is, an idle CPU above IDLE_SPIN_PCT is an idle_spin gap
    naming the busiest process (telegram's 12 Nov record and an arm-b-like copy of it no longer pass as works)."""
    cases = json.load(open(os.path.join(ROOT, "tests/compat/fixtures/grade/cases.json")))["cases"]
    for c in cases:
        r = json.loads(json.dumps(c["record"]))
        gaps = [(g["kind"], g["what"]) for g in r.get("gap_list") or [] if g["kind"] != "idle_spin"]
        grade(c["app"], r, gaps)
        e = c["expect"]
        assert r["verdict"] == e["verdict"], (c["name"], r["verdict"], r["gap_list"])
        assert [g["kind"] for g in r["gap_list"]] == e["gaps"], (c["name"], r["gap_list"])
        assert r.get("network_note") == e["network_note"], (c["name"], r.get("network_note"))
        assert bool(r.get("reason")) == bool(e["gaps"]), (c["name"], r.get("reason"))
        if e.get("spin_names"):
            spin = next(g["what"] for g in r["gap_list"] if g["kind"] == "idle_spin")
            assert e["spin_names"] in spin and e["spin_names"] in r["reason"], (c["name"], spin)
            if r["verdict"] == "works_with_gaps":
                assert plain_gap(r).endswith("it keeps a CPU core busy while idle"), plain_gap(r)
    assert len(cases) >= 18, len(cases)
    # diff applies the same rules to the older file: an old needs_network whose gaps now grade works_with_gaps, and an
    # old works whose idle CPU is now an idle_spin, compare as the same verdict, never as "better"
    import io
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        fa, fb = os.path.join(d, "a.json"), os.path.join(d, "b.json")
        cd = [{"kind": "close_dialog", "what": "an error dialog came up at exit: Program Error"}]
        json.dump({"engine": "a", "errorbox": "on", "results": [
            {"id": "signal", "verdict": "needs_network", "gap_list": cd, "close_dialogs": ["Program Error"], "idle_cpu_pct": 2.0},
            {"id": "telegram", "verdict": "works", "gap_list": [], "close_dialogs": [], "idle_cpu_pct": 101.8,
             "idle_top": [["telegram.exe", 101.1]]}]}, open(fa, "w"))
        json.dump({"engine": "b", "errorbox": "on", "results": [
            {"id": "signal", "verdict": "works_with_gaps", "gap_list": cd, "close_dialogs": ["Program Error"], "idle_cpu_pct": 2.0},
            {"id": "telegram", "verdict": "works_with_gaps", "close_dialogs": [], "idle_cpu_pct": 101.8, "idle_top": [["telegram.exe", 101.1]],
             "gap_list": [{"kind": "idle_spin", "what": "idle CPU 101.8 % a minute after launch (top: telegram.exe 101.1 %)"}]}]},
            open(fb, "w"))
        old, sys.stdout = sys.stdout, io.StringIO()
        try:
            cmd_diff([fa, fb])
            txt = sys.stdout.getvalue()
        finally:
            sys.stdout = old
        assert "improved 0, regressed 0, same verdict 2" in txt, txt
        assert "signal: needs_network -> works_with_gaps (gaps close_dialog)" in txt, txt
        assert "telegram: works -> works_with_gaps (gaps idle_spin; idle_spin: idle CPU 101.8 %" in txt, txt


def selftest_setup_evidence():
    """A setup still running wait_s after it started gets its windows (with pids), their processes and the tail of
    C:\\compat\\setup.log (UTF-16 here) recorded from a second session, which is closed; a setup that ends first
    records nothing and opens no session; a session that cannot open leaves the error, never an exception."""
    import tempfile

    class S2:
        closed, timeout = 0, None

        def call(self, tool, **a):
            assert tool == "windows" and a["env"] == "e1", (tool, a)
            return True, {"windows": [
                {"hwnd": 7, "pid": 300, "title": "Treesizefree", "class": "madExceptWndClass",
                 "rect": [0, 0, 490, 151]},
                {"hwnd": 8, "pid": 300, "title": "", "class": "Button", "parent": 7},
                {"hwnd": 9, "pid": 301, "title": "Setup", "class": "TApplication"}]}, {}

        def close(self, grace=120):
            S2.closed += 1
            S2.timeout = self.timeout
    opened = []

    def opener(rt, err, allow_desktop=False):
        opened.append(rt)
        return S2()
    with tempfile.TemporaryDirectory() as d:
        os.makedirs(os.path.join(d, "compat"))
        with open(os.path.join(d, "compat", "setup.log"), "wb") as f:
            f.write(("x" * 70001 + "\nInstalling TreeSize\nError 5: access denied\n").encode("utf-16"))
        out, done = [], threading.Event()
        setup_timeout_evidence("vmmate", "e1", d, out, 0, done, opener)
        ev = out[0]
        assert opened == ["vmmate"] and S2.closed == 1, (opened, S2.closed)
        assert [w["class"] for w in ev["windows"]] == ["madExceptWndClass", "Button", "TApplication"], ev
        assert ev["windows"][0]["pid"] == 300 and ev["windows"][0]["title"] == "Treesizefree", ev
        assert ev["processes"] == [{"pid": 300, "windows": 2}, {"pid": 301, "windows": 1}], ev
        assert ev["setup_log"].endswith("Error 5: access denied\n") and len(ev["setup_log"]) == 4000, ev["setup_log"][-60:]
        out, done = [], threading.Event()
        done.set()
        setup_timeout_evidence("vmmate", "e1", d, out, 5, done, opener)
        assert out == [] and opened == ["vmmate"], out

        def broken(rt, err, allow_desktop=False):
            raise compat.SessionError("controller did not start")
        out = []
        setup_timeout_evidence("vmmate", "e1", d, out, 0, threading.Event(), broken)
        assert out[0]["error"] == "controller did not start", out
        with open(os.path.join(d, "compat", "setup.log"), "wb") as f:
            f.write(b"x" * 100000 + b"\x1b[31mlast line\n")
        assert setup_log_raw(d).endswith("?[31mlast line\n") and len(setup_log_raw(d)) == 4000
        os.remove(os.path.join(d, "compat", "setup.log"))
        assert setup_log_raw(d) is None
    assert SETUP_EVIDENCE_LEAD_S < min(300000, SETUP_TIMEOUT_MS) / 1000 and S2.timeout == SETUP_EVIDENCE_CALL_S


def selftest_install_app():
    """install_app end to end on a fake controller, the download and the guest tree faked: a suite entry's
    setup.timeout_ms wins below 900 s (DYMO's 600000: a 600 s wait); an entry without one waits SETUP_TIMEOUT_MS
    (900 s); a download whose sha256 no longer matches its pin (procexp's unversioned URL) is not_run, never fails."""
    import tempfile

    class S:
        def __init__(self):
            self.runs = []

        def call(self, tool, **a):
            if tool == "run":
                self.runs.append(a["timeout_ms"])
                return True, {"exit_code": 0}, {}
            return True, {}, {}

        def cleanup_call(self, tool, timeout=None, **a):
            return True, {}, {}
    dymo = next(a for a in suite() if a["id"] == "dymo")
    assert dymo["setup"]["timeout_ms"] == 600000, dymo["setup"]
    saved = compat.fetch
    try:
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "setup.exe")
            open(src, "wb").close()
            compat.fetch = lambda app: src
            for st, want in ((dymo["setup"], 600000), ({"args": ["/S"]}, 900000), ({"args": ["/S"], "timeout_ms": 1500000}, 1500000)):
                s, r = S(), {}
                app = {"id": "t", "kind": "file", "exe": "T.exe", "setup": st}
                assert install_app(s, app, "vmmate", "e1", d, r) is None and r["stage"] == "setup", r
                assert s.runs == [want], (st, s.runs)
            assert want / 1000 == 1500 and setup_timeout_ms(dymo["setup"]) / 1000 == 600 and setup_timeout_ms({}) / 1000 == 900

            # DYMO's setup asks for the install rule; a controller that takes only a boolean refuses "install"
            # before anything runs, and the setup runs again with true
            class Old(S):
                def __init__(self):
                    super().__init__()
                    self.waits = []

                def call(self, tool, **a):
                    if tool == "run":
                        self.waits.append(a.get("wait_children"))
                        if not isinstance(a.get("wait_children"), bool):
                            return False, {"error": "`wait_children` must be a boolean, got \"install\""}, {}
                    return super().call(tool, **a)
            for s, want in ((S(), None), (Old(), ["install", True])):
                r = {}
                app = {"id": "t", "kind": "file", "exe": "T.exe", "setup": dymo["setup"]}
                install_app(s, app, "vmmate", "e1", d, r)
                assert (getattr(s, "waits", None) or None) == want and r.get("setup_wait_children") == (want and True), (want, r)
            assert setup_wait(dymo["setup"]) == {"wait_children": "install"} and setup_wait({"args": []}) == {}

            def stale(app):
                raise RuntimeError(f"sha256 mismatch for {app['id']}: got 0, publisher says {app['sha256']}")
            compat.fetch = stale
            procexp = next(a for a in suite() if a["id"] == "procexp")
            s, r = S(), {}
            assert install_app(s, procexp, "vmmate", "e1", d, r) is None, r
            assert r["verdict"] == "not_run" and r["stage"] == "download" and "sha256 mismatch" in r["reason"], r
    finally:
        compat.fetch = saved


def selftest_desktop_callers():
    """Every script that starts a CrossOver/WineHQ controller, or vmmate on the desktop display, refuses without its
    --allow-desktop (exit 2 before anything runs), and compat.Session refuses a module caller that does not pass
    allow_desktop: bench.py, scoreboard.py, hotspots.py, msi-bench.py, compat.py run, d3d12-smoke.py,
    customer-path.py, perf-cliff.py, excel-gate.py, steam-overlay-test.py (loaded as modules; nothing starts)."""
    import importlib.util  # noqa: PLC0415
    import io  # noqa: PLC0415
    here = os.path.dirname(os.path.abspath(__file__))

    def load(name):
        spec = importlib.util.spec_from_file_location(name.replace("-", "_") + "_desktop_test", os.path.join(here, name + ".py"))
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        return m
    saved_env = dict(os.environ)
    try:
        for name, fn, argv in (("bench", "cmd_bench", []), ("scoreboard", "main", []),
                               ("scoreboard", "main", ["--engines", "vmmate", "--vmmate-display", "desktop"]),
                               ("hotspots", "cmd_run", ["--engines", "crossover", "--runs", "1"]),
                               ("msi-bench", "cmd_run", []), ("compat", "cmd_run", ["--engine", "winehq"]),
                               ("d3d12-smoke", "main", ["--display", "desktop"]),
                               ("customer-path", "cmd_run", ["--store", "steam", "--sitting"]),
                               ("excel-gate", "cmd_gate", ["--display", "desktop"])):
            try:
                m = load(name)
            except OSError:
                # hotspots loads libproc at import (Mac only): here its source must take the same refusal, and its
                # own --selftest (a Mac gate) runs it
                assert name == "hotspots" and "compat.desktop_refusal(engines, allow_desktop" in open(
                    os.path.join(here, name + ".py"), encoding="utf-8").read(), name
                continue
            err = io.StringIO()
            try:
                with contextlib.redirect_stderr(err):
                    rc = getattr(m, fn)(list(argv))
            except SystemExit as x:
                rc = x.code
            assert rc == 2 and "refusing" in err.getvalue(), (name, argv, rc, err.getvalue())
        for eng in ("crossover", "winehq"):
            try:
                compat.Session(eng, os.devnull, argv=["/nonexistent/vmmate-never-started", "mcp"])
                raise AssertionError(f"compat.Session({eng}) was not refused")
            except compat.DesktopRefused:
                pass
    finally:
        os.environ.clear()
        os.environ.update(saved_env)


def selftest_d3d():
    """d3d_record from a guest d3d.log and the launches' engine logs (a hostile run id never names a path), the
    log tail when no launch ran, the kill switch, and the internal table with an old record without the field."""
    import tempfile
    global INTERNAL_MD, OUTDIR, WORK
    with tempfile.TemporaryDirectory() as d:
        dc = os.path.join(d, "drive_c")
        os.makedirs(os.path.join(dc, "vmmate"))
        open(os.path.join(dc, "vmmate", "d3d.log"), "w").write("   12 not yet implemented ID2D1Factory::Nyi\n")
        r = {"run_id": "../../../etc", "log_tail": "vmmate-gpu: refusal n=1 ps: x\n"}
        d3d_record(r, dc)
        ev = r["d3d_evidence"]
        assert ev["nyi"] == ["ID2D1Factory::Nyi"] and ev["refusals"] == {"ps: x": 1}, ev  # the bad id: tail used
        assert "engine_log" not in ev["sources"], ev
        r = {"run_id": "no-such-run-d3d-evidence-selftest"}
        d3d_record(r, dc)
        assert r["d3d_evidence"]["sources"]["engine_log"] == ["absent"], r
        os.environ["VMMATE_D3D_EVIDENCE"] = "0"
        try:
            r = {}
            d3d_record(r, dc)
            assert r == {}, r
        finally:
            os.environ.pop("VMMATE_D3D_EVIDENCE")
        saved = INTERNAL_MD, OUTDIR, WORK
        INTERNAL_MD, OUTDIR, WORK = os.path.join(d, "compat-v1-internal.md"), os.path.join(d, "docs"), os.path.join(d, "work")
        try:
            # the committed results file never carries the evidence; its uncommitted sidecar does
            rp = os.path.join(OUTDIR, "r-vmmate.json")
            write_results(rp, {"runtime": "vmmate"}, {"a": {"id": "a", "verdict": "works", "d3d_evidence": ev},
                                                     "b": {"id": "b", "verdict": "works", "d3d_evidence_error": "x"},
                                                     "c": {"id": "c", "verdict": "works"}})
            committed = open(rp).read()
            assert "d3d_evidence" not in committed and "ID2D1Factory" not in committed and '"a"' in committed, committed
            assert sorted(json.load(open(d3d_sidecar(rp)))) == ["a", "b"]
            open(INTERNAL_MD, "w").write("# compat-v1: internal notes\n\nkept\n")
            apps = [{"id": "a"}, {"id": "b"}, {"id": "c"}]
            by = {r["id"]: r for r in json.load(open(rp))["results"]}
            write_d3d(apps, {"vmmate": by, "crossover": {"c": {"id": "c"}}}, {"vmmate": (rp, None, None)})
            md = open(INTERNAL_MD).read()
            assert "kept" in md and "| a | vmmate | 1 (1) | ID2D1Factory::Nyi |" in md and "| b | vmmate | 1 (0) |" in md, md
            assert "| c | vmmate | 1 (0) |" in md and "crossover" not in md, md
        finally:
            INTERNAL_MD, OUTDIR, WORK = saved


def selftest_evidence():
    """Crash reports in units (launch error, run, status; first kept; warm prefix), crash_sig from winedbg's lines,
    caps on a hostile head, the signature table's crash grouping (old records unchanged), stale_dlls out of the
    headline and the diff."""
    rep = ("vmmate crash report\r\nProcess: 0120 C:\\apps\\fx\\fixture.exe\r\nRun: r1\r\n"
           "Unhandled exception: page fault on write access to 0x00000000 in 64-bit code (0x0000000140001234).\r\n"
           "Register dump:\r\n rip:0000000140001234\r\nStack dump:\r\n0x000000000011fe50:  0000000000000000\r\n"
           "Backtrace:\r\n=>0 0x0000000140001234 in fixture (+0x1234) (0x000000000011fe50)\r\n"
           "  1 0x00006fffffc31234 in kernel32 (+0x11234) (0x000000000011fea0)\r\n")
    rec = "/Users/x/.vmmate/envs/e1/runs/r1/record/crash-20261106-0120-fixture.exe.txt"
    crash = {"path": rec, "program": "fixture.exe", "reports": [rec], "head": rep}

    class S:
        runtime = "vmmate"
        windows_error = None

        def __init__(self, answers):
            self.answers = answers

        def call(self, tool, **a):
            return self.answers[tool]
    app = {"id": "fx", "name": "Fixture", "check": {"window": "Fixture", "cli": {"args": [], "expect": "ok"}}}
    early = {"error": {"kind": "app_exited_early", "message": "exit 3", "report": {
        "gaps": [{"kind": "unhandled_exception", "subject": "c0000005 \x1b[31m"}], "crash": crash}}}
    r = {}
    win, _ = launch_to_window(S({"launch": (False, early, {})}), app, "e1", "C:\\fx.exe", r, "", "headless")
    assert win is None and r["crash"]["path"] == rec and r["crash"]["program"] == "fixture.exe" and r["crash"]["reports"] == 1, r
    assert r["crash_sig"] == {"exception": "page fault on write access to 0x00000000", "code": "0xc0000005",
                              "bits": "64-bit", "module": "fixture"}, r["crash_sig"]
    assert "\r" not in r["crash"]["head"] and r["crash"]["head"].count("\n") == 10, r["crash"]["head"]
    assert r["gaps"] == ["unhandled_exception: c0000005 ?[31m"], r["gaps"]
    # a run (CLI) that crashed: the error's report; the warm run's own crash under warm_
    r = {"id": "fx"}
    check_cli(S({"run": (False, early, {})}), app, "e1", "C:\\fx.exe", r)
    assert r["verdict"] == "fails" and r["crash_sig"]["module"] == "fixture" and r["gaps"], r
    note_crash(r, "", {"crash": dict(crash, program="other.exe")})
    assert r["crash"]["program"] == "fixture.exe", r  # the first report stays
    note_crash(r, "warm_", {"status": "x", "crash": crash})
    note_crash(r, "", {"error": "a string, not a dict"})
    assert r["warm_crash_sig"]["code"] == "0xc0000005", r
    # winedbg's other forms: a bare code, a WoW64 program, a frame in a DLL; no exception line: no signature
    h2 = ("Unhandled exception: 0xC0000409 in 32-bit code (0x7b012345).\nBacktrace:\n"
          "=>0 0x7b012345 RaiseException+0x55(code=0xc0000409) [Z:\\wine\\except.c:123] in kernelbase (0x0031f8e8)\n")
    assert crash_sig(h2) == {"exception": "0xC0000409", "code": "0xc0000409", "bits": "32-bit", "module": "kernelbase"}, crash_sig(h2)
    assert crash_sig("Unhandled exception: unimplemented function msvcp140.dll.?foo@@YAXXZ called in 64-bit code (0x7b0).\n")["code"] == "0x80000100"
    assert crash_sig("Unhandled exception: stack overflow in 64-bit code (0x1).")["module"] is None
    assert crash_sig("vmmate crash report\nProcess: 1 x.exe") is None
    r = {}
    note_crash(r, "", {"crash": {"head": "vmmate crash report\nProcess: 1 x.exe", "path": rec}})
    assert "crash" in r and "crash_sig" not in r, r
    # a hostile head: control and direction characters, a 1 MB line, 10000 lines; paths outside a run record
    evil = "Unhandled exception: page fault\x00\x1b]0;pwn\x07\u202e in 64-bit code (0x1).\n" + "A" * (1 << 20) + "\n" + "x\n" * 10000
    for bad in ("/etc/passwd", "/x/record/../../etc/crash-a.txt", "/x/notrecord/crash-a.txt", "/x/record/crash-a\n.txt",
                "/x/record/crash-" + "a" * 200, 7, "/x/record/crash-a.txt\n", "record/crash-a.txt",
                "/x\x1b[2J/record/crash-a.txt", "/x\u202e/record/crash-a.txt"):
        r = {}
        note_crash(r, "", {"crash": {"head": evil, "path": bad, "program": "p\x1b" + "q" * 500, "reports": "many"}})
        c = r["crash"]
        assert "path" not in c and "reports" not in c and len(c["program"]) == 200 and "\x1b" not in c["program"], c
        assert len(c["head"]) <= CRASH_HEAD_MAX and c["head"].count("\n") < CRASH_LINES, len(c["head"])
        assert all(len(x) <= CRASH_LINE_MAX for x in c["head"].split("\n")), c["head"][:100]
        assert not CTRL_CHARS.search(c["head"]) and r["crash_sig"]["bits"] == "64-bit", r.get("crash_sig")
        assert r["crash_sig"]["exception"] == "page fault??]0;pwn??", r["crash_sig"]
    note_crash(r, "", {"crash": {"head": 5}})
    # the signature table: crash_sig ahead of the log tail; a record without it is graded as before
    old = {"verdict": "fails", "stage": "action", "reason": "the app exited after its window showed",
           "log_tail": "err:module:import_dll Library MSVCP140.dll not found"}
    assert signature(old) == "action: missing DLL MSVCP140.dll", signature(old)
    new = dict(old, crash=crash_record(crash), crash_sig=crash_sig(rep))
    assert signature(new) == "action: crash in fixture 0xc0000005", signature(new)
    assert "Unhandled exception: page fault" in evidence(new) and "=>0 0x0000000140001234 in fixture" in evidence(new), evidence(new)
    assert evidence(old) == evidence({k: v for k, v in old.items()}) and "crash (" not in evidence(old)
    assert signature(dict(old, verdict="works_with_gaps", stage=None, warm_crash_sig={"code": None, "exception": "x|y"})) == \
        "gap: crash in ? x|y"
    # COMPAT_ALLOW_PARTIAL=<class>: every unit carries controller_partial (run_one's record, smoke's), and a resume
    # reruns it; =1, an unknown class or a missing file outside the class stops before any unit
    global CONTROLLER
    import io
    import tempfile
    swi = ("COMPAT_ALLOW_PARTIAL", "COMPAT_PACKAGE_SH")
    saved_c, saved_vmm, saved_env = CONTROLLER, compat.VMM, {k: os.environ.get(k) for k in swi}
    with tempfile.TemporaryDirectory() as d:
        compat.VMM = os.path.join(d, "target", "release", "vmmate")
        os.makedirs(os.path.dirname(compat.VMM))
        open(compat.VMM, "w").write("a controller with no helpers beside it")
        try:
            for k in swi:
                os.environ.pop(k, None)
            for v in (None, "1", "faudio", "bogus"):
                if v:
                    os.environ["COMPAT_ALLOW_PARTIAL"] = v
                try:
                    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                        preflight({})
                    raise AssertionError(f"an incomplete controller passed preflight (COMPAT_ALLOW_PARTIAL={v})")
                except SystemExit as e:
                    assert e.code == 3, e.code
            # the helpers are there and only vmmate_faudio_* siblings are missing (a package.sh that lists them)
            pk = os.path.join(d, "package.sh")
            open(pk, "w").write('WIN_X86="vmmate-helper.exe vmmate_faudio_x86.dll"\nWIN_X64="vmmate-helper.exe"\n'
                                'WIN_A64="vmmate-helper.exe vmmate_faudio_ec.dll vmmate_faudio_arm64.dll"\n')
            for _, _, _, triple, _ in compat.HELPERS:
                os.makedirs(os.path.join(d, "target", triple, "release"))
                open(os.path.join(d, "target", triple, "release", "vmmate-helper.exe"), "w").write(triple)
            os.environ["COMPAT_PACKAGE_SH"], os.environ["COMPAT_ALLOW_PARTIAL"] = pk, "faudio"
            meta = {}
            with contextlib.redirect_stderr(io.StringIO()):
                preflight(meta)
            assert meta["controller_dlls"]["missing"] and CONTROLLER["partial"], meta
            assert meta["controller_dlls"]["partial_class"] == "faudio" and meta["controller_dlls"]["package_sh"]["from"] == "override", meta
            ru = run_one(S({"env_create": (False, {"error": "no env"}, {})}), app, "vmmate", "b", d, "headless")
            assert ru["verdict"] == "not_run" and ru["controller_partial"] == CONTROLLER["missing"][:8], ru
            assert len(ru["controller_partial"]) == 3 and all("/vmmate_faudio_" in x for x in ru["controller_partial"]), ru
            assert scored(ru) and not scored(dict(ru, controller_partial=ru["controller_partial"] + [f"{compat.X86}/d3d11.dll"]))
            assert redo(ru) and redo(dict(ru, verdict="works")) and not redo({"verdict": "works"}) and redo(None)
            assert redo({"verdict": "fails", "stale_dlls": ["x"]})
            CONTROLLER = compat.controller_check(os.path.join(d, "none"))
            CONTROLLER["missing"] = []
            assert "controller_partial" not in tag_partial({}) and "controller_partial" not in run_one(
                S({"env_create": (False, {}, {})}), app, "vmmate", "b", d, "headless")
        finally:
            CONTROLLER, compat.VMM = saved_c, saved_vmm
            for k, v in saved_env.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
    # stale_dlls: out of the headline's counts and denominator, and out of a diff
    ids = [a["id"] for a in suite()]
    by = {"vmmate": {ids[0]: {"verdict": "works"}, ids[1]: {"verdict": "fails", "stale_dlls": ["system32/d3d11.dll: x"]}}}
    c = headline(by)["runtimes"]["vmmate"]
    assert c["works"] == 1 and c["fails"] == 0 and c["stale_dlls"] == 1 and c["working_pct"] == round(100 / (len(ids) - 1), 1), c
    assert "stale_dlls" not in headline({"vmmate": {ids[0]: {"verdict": "works"}}})["runtimes"]["vmmate"]
    assert scored({"verdict": "fails"}) and not scored(by["vmmate"][ids[1]]) and not scored(None)
    # controller_partial outside every class (a run under =1): out of the headline like stale_dlls; faudio-only counts
    fau = ["aarch64-pc-windows-gnullvm/vmmate_faudio_ec.dll"]
    by = {"vmmate": {ids[0]: {"verdict": "works", "controller_partial": fau},
                     ids[1]: {"verdict": "works", "controller_partial": fau + ["i686-pc-windows-gnu/d3d11.dll"]}}}
    c = headline(by)["runtimes"]["vmmate"]
    assert c["works"] == 1 and c["controller_partial_refused"] == 1 and c["working_pct"] == round(100 / (len(ids) - 1), 1), c
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        fa, fb = os.path.join(d, "a.json"), os.path.join(d, "b.json")
        json.dump({"engine": "a", "results": [{"id": "p", "verdict": "works"}, {"id": "q", "verdict": "works"}]}, open(fa, "w"))
        json.dump({"engine": "b", "results": [{"id": "p", "verdict": "fails", "stale_dlls": ["x"]},
                                              {"id": "q", "verdict": "fails"}]}, open(fb, "w"))
        buf, saved = io.StringIO(), sys.stdout
        sys.stdout = buf
        try:
            cmd_diff([fa, fb])
        finally:
            sys.stdout = saved
        txt = buf.getvalue()
        assert "regressed 1," in txt and "q: works -> fails" in txt and "p: works" not in txt, txt
        assert "not compared (stale_dlls" in txt and txt.rstrip().endswith(": p"), txt
        # a record whose controller_partial lists a file outside the faudio class is refused, a faudio-only one compared
        json.dump({"engine": "b", "results": [{"id": "p", "verdict": "fails", "controller_partial": fau + ["x86_64-pc-windows-gnu helper (x)"]},
                                              {"id": "q", "verdict": "fails", "controller_partial": fau}]}, open(fb, "w"))
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = cmd_diff(["--strict-exit", fa, fb])
        txt = buf.getvalue()
        assert rc == 4 and "regressed 1," in txt and "q: works -> fails" in txt and "p: works" not in txt, txt
        assert "refused: x86_64-pc-windows-gnu helper (x)) p" in txt and "stale_dlls" not in txt, txt
        json.dump({"engine": "b", "results": [{"id": "p", "verdict": "works", "controller_partial": ["anything"]},
                                              {"id": "q", "verdict": "works"}]}, open(fb, "w"))
        with contextlib.redirect_stdout(io.StringIO()):
            assert cmd_diff(["--strict-exit", fa, fb]) == 5 and cmd_diff([fa, fb]) == 0


def desktop_reasons(apps, rts, display):
    """Why a run would open windows on the Mac's screen: a desktop vmmate run, a suite entry pinned to the desktop
    display (vmmate), or a CrossOver/WineHQ arm (they have only real Mac windows)."""
    why = []
    if "vmmate" in rts and display == "desktop":
        why.append("--display desktop")
    pins = [a["id"] for a in apps if a.get("display") == "desktop"]
    if "vmmate" in rts and display != "desktop" and pins:
        why.append("suite entries pinned to \"display\": \"desktop\": " + ", ".join(pins))
    other = [rt for rt in rts if rt != "vmmate"]
    if other:
        why.append(f"the {', '.join(other)} arm{'s' if len(other) > 1 else ''} only {'have' if len(other) > 1 else 'has'} real Mac windows")
    return why


def guard_desktop(apps, rts, display, allow):
    """Panels run headless (decided 2026-11-12 after Blender's error dialog opened on screen during an unattended run):
    a run that would open Mac windows is refused before any unit unless --allow-desktop names it as deliberate (a
    person at the Mac, or the like-for-like CrossOver/WineHQ comparison arm)."""
    if display not in ("headless", "desktop"):
        print(f"compat-v1: --display {display}: headless or desktop", file=sys.stderr)
        sys.exit(2)
    why = desktop_reasons(apps, rts, display)
    if why and not allow:
        print("compat-v1: refusing to open windows on the Mac's screen (" + "; ".join(why) + "). Panels run headless;"
              " --allow-desktop runs it anyway (a person at the Mac, or a deliberate CrossOver/WineHQ comparison arm)",
              file=sys.stderr)
        sys.exit(2)
    if why:
        log("--allow-desktop: this run opens windows on the Mac's screen:", "; ".join(why))
    return bool(why)


def guard_consent(apps, rts):
    """Ensure Microsoft runtime consent in HOME for vmmate runs before any session or output folder is made."""
    if "vmmate" not in rts:
        return
    try:
        wrote = testconsent.ensure(HOME, [d for a in apps for d in a.get("deps", [])])
    except testconsent.ConsentRefused as e:
        print(e, file=sys.stderr)
        sys.exit(2)
    if wrote:
        log(f"test consent recorded for {', '.join(wrote)} in {HOME} (docs/compat/licences.md)")


def cmd_run(argv):
    o = parse(argv, {"--runtime": "vmmate", "--apps": "", "--fresh": False, "--max-load": "6", "--display": "headless",
                     "--date": "", "--prune": False, "--redo": "", "--timing": False, "--resume": False, "--panel": "",
                     "--allow-desktop": False})
    if o["--runtime"] == "all":
        rts = all_runtimes()
        if "crossover" not in rts:
            log("crossover left out: scripts/cxarm.py is not in this copy")
    else:
        rts = o["--runtime"].split(",")
        if "crossover" in rts:
            require_cxarm()
    apps = suite()
    if o["--panel"]:
        pids = set(load_panel(int(o["--panel"])))
        apps = [a for a in apps if a["id"] in pids]
    if o["--apps"]:
        want = o["--apps"].split(",")
        apps = [a for a in apps if a["id"] in want]
    desktop = guard_desktop(apps, rts, o["--display"], o["--allow-desktop"])
    guard_consent(apps, rts)
    if o["--timing"]:
        # a timing pass (quiet machine, e.g. 23:00-07:00): the same install, cold launch, idle/memory, 60 s
        # hold, clean close and warm launch, without the action steps; verdicts stay with the grading pass
        apps = [dict(a, action=[]) for a in apps]
    date = o["--date"] or time.strftime("%Y-%m-%d")
    max_load = float(o["--max-load"])
    global RUN_MAX_LOAD
    RUN_MAX_LOAD = max_load
    try:  # every launch sets VMMATE_PERFMODE explicitly: "0" unless this run's environment asks for a mode
        pm = perfmode.requested(os.environ.get(perfmode.ENV_MODE))
    except ValueError as e:
        sys.exit(f"compat-v1: {perfmode.ENV_MODE}: {e}")
    os.environ.update(pm["env"])
    os.environ.setdefault("VMMATE_VSYNC", "off")  # pinned per arm, as compat.Session does; recorded in the meta
    if "VMMATE_ENGINE" in os.environ and any(os.environ["VMMATE_ENGINE"] != ENGINE[rt] for rt in rts):
        print("compat-v1: VMMATE_ENGINE conflicts with --runtime", file=sys.stderr)
        sys.exit(2)
    if "vmmate" in rts:
        _pin_vmmate_env()
    switches = switches_of(os.environ)
    REQUESTED.clear()
    REQUESTED.update(requested_switches(switches, engine_switches() if switches else None))
    if REQUESTED:
        log(f"switches the engine must get (a unit without one in the controller's forwarded list is switch_lost): {' '.join(REQUESTED)}")
    state = {}
    for rt in rts:
        ident = _run_identity() if rt == "vmmate" else {}
        label = _run_engine_label(ident) if rt == "vmmate" else engine_label(rt)
        if rt == "vmmate" and not perfmode.is_off(pm["label"]):  # its own results files: never resumed into, or read as, a native run
            label += "-" + pm["label"].replace("perfmode=", "pm-").replace(" scale=", "-s")
        d = date
        if o["--resume"] and not o["--date"] and not o["--fresh"]:
            d = resume_date(rt, label, "-timing" if o["--timing"] else "", [a["id"] for a in apps], date)
            log(f"--resume: {rt} continues {results_path(d, rt, label, '-timing' if o['--timing'] else '')}")
        path = results_path(d, rt, label, "-timing" if o["--timing"] else "")
        meta = {"runtime": rt, "engine": label, "base": BASE[rt], "date": d, "display": o["--display"] if rt == "vmmate" else "desktop (macOS windows)",
                "perfmode": pm["label"] if rt == "vmmate" else perfmode.OFF,
                "vsync": os.environ["VMMATE_VSYNC"] if rt == "vmmate" else "app",
                "suite": "tests/compat/suite-v1.json", "suite_sha256": hashlib.sha256(open(SUITE, "rb").read()).hexdigest(),
                "controller": "scripts/compat-v1.py through `vmmate mcp`", "hold_s": HOLD_S, "timing": bool(o["--timing"]),
                "max_load": max_load, "vmmate_text": os.environ.get("VMMATE_TEXT") or "default",
                "vmmate_crt": os.environ.get("VMMATE_CRT") or "default",
                # the shared flip arm (rustmods.rs Rollout; lane flips): which defaults this arm ran
                "vmmate_flips": os.environ.get("VMMATE_FLIPS") or "default",
                # the text caches' switch (default on, 0 = the kill switch)
                "vmmate_text_cache": os.environ.get("VMMATE_TEXT_CACHE") or "default",
                # every VMMATE_* switch of this arm, and those the engine reads (switch_lost is checked for them)
                "switches": switches, "switches_requested": sorted(REQUESTED), **ident}
        meta["errorbox"] = "on" if ERRORBOX else "off"
        if desktop:
            meta["allow_desktop"] = True
        if o["--panel"]:
            meta["panel"] = int(o["--panel"])
        if rt == "vmmate":
            ident.update({k: meta[k] for k in ("engine", "runtime", "display", "errorbox", "switches_requested",
                                                "perfmode", "vsync", "timing", "hold_s", "vmmate_text", "vmmate_crt",
                                                "vmmate_flips", "vmmate_text_cache")})
        else:
            preflight(meta)
        prev = {}
        if os.path.isfile(path) and not o["--fresh"]:
            prev = resume_results(path, ident)
            for i in o["--redo"].split(","):
                prev.pop(i, None)  # rerun these (a harness fix, or a fix lane proving a fix)
        run_id = f"{d}-{rt}-{label}"
        outdir = os.path.join(WORK, run_id)
        os.makedirs(outdir, exist_ok=True)
        state[rt] = {"label": label, "path": path, "results": prev, "outdir": outdir, "meta": meta, "s": None}
    if "vmmate" in state:  # a base with every program of this engine (bcdboot.exe for Rufus)
        st = state["vmmate"]
        _check_run_identity(st["meta"])
        st["s"] = session("vmmate", os.path.join(st["outdir"], "mcp.err"))
        BASE["vmmate"] = st["meta"]["base"] = vmmate_base(st["s"])
    unitrun.install_handlers()
    lock = Hold(max_load)
    try:
        run_units(apps, rts, state, o, lock, max_load)
    finally:
        lock.release()
        for st in state.values():
            if st["s"]:
                st["s"].close()
            log("wrote", st["path"])


class Hold:
    """The gpu-tests lock (kind "gpu") or one slot of the apps lock (kind "apps", unit_lock), kept across several
    units (app x runtime) up to HOLD_BUDGET_S, then released so other lanes get their turn (holds of at most
    ~10 min: the budget plus one unit). One lock at a time: a unit of the other kind releases it first."""

    def __init__(self, max_load=25.0):
        self.lk, self.held, self.t, self.max_load = None, False, 0.0, max_load
        self.err, self.kind, self.load_waived = None, None, False

    def acquire(self, kind="gpu"):
        self._take(kind)
        if self.err:
            e, self.err = self.err, None
            raise e

    def _take(self, kind="gpu"):
        name = "gpu-tests" if kind == "gpu" else "apps"
        try:
            t0 = time.monotonic()
            lk = unitrun.GpuLock() if kind == "gpu" else unitrun.SlotLock("apps", cmd="compat-v1.py run")
            lk.__enter__()
            self.lk, self.held, self.t, self.kind = lk, True, time.monotonic(), kind
            log(f"  {name} taken after {round(self.t - t0)} s in the queue")
            if kind == "gpu" and unitrun.gpu_health_rc(cached=True) == 2:
                self.release()
                self.err = SystemExit("gpu-health reports a wedged GPU: stopping")
        except BaseException as e:  # noqa: BLE001 - re-raised by the caller (ensure)
            self.err = e

    def ensure(self, kind="gpu"):
        """Held (the lock of this kind), and young enough for one more windowed check (at most ~5 min) within a
        10 min hold."""
        if self.held and (self.kind != kind or time.monotonic() - self.t > HOLD_BUDGET_S):
            self.release()
        if not self.held:
            self.load_waived = wait_load(self.max_load)[1]
            self.acquire(kind)

    def release(self):
        if self.held:
            self.lk.__exit__(None, None, None)
            self.held = False
            log(f"  {'gpu-tests' if self.kind == 'gpu' else 'apps'} released after a {round(time.monotonic() - self.t)} s hold")


HOLD_BUDGET_S = 420  # a new unit starts only in a hold younger than this; a check takes 1-3 min: holds stay <= ~10 min


def run_units(apps, rts, state, o, lock, max_load):
    for i, app in enumerate(apps):
        order = rts[i % len(rts):] + rts[:i % len(rts)]
        todo = [rt for rt in order if redo(state[rt]["results"].get(app["id"]))]
        if not todo:
            continue
        if unitrun.stopping():
            log("stop requested; ending before", app["id"])
            break
        xd = extract_dir(app)
        x_new = xd is not None and not os.path.exists(xd)
        for rt in todo:
            st = state[rt]
            guard_disk()
            if unitrun.stopping():
                break
            if lock.held and time.monotonic() - lock.t > HOLD_BUDGET_S:
                lock.release()  # the next unit's install takes an apps slot anyway
            load = round(load1(), 2)
            log(f"[{app['id']}] {rt} (load {load})")
            if st["s"] is None:
                if rt == "vmmate":
                    _check_run_identity(st["meta"])
                st["s"] = session(rt, os.path.join(st["outdir"], "mcp.err"), allow_desktop=o["--allow-desktop"])
            try:
                r = run_one(st["s"], app, rt, BASE[rt], st["outdir"], o["--display"], lock)
                if r.get("gpu_use"):  # opened a Metal client under the apps lock: once more, under gpu-tests
                    log(f"    {app['id']}: GPU use under the apps lock ({r['gpu_use'][0]}): rerun under gpu-tests")
                    with open(os.path.join(st["outdir"], "results.jsonl"), "a") as f:
                        f.write(json.dumps(r) + "\n")
                    r = run_one(st["s"], app, rt, BASE[rt], st["outdir"], o["--display"], lock)
            except Exception as e:  # noqa: BLE001
                saved = getattr(e, "_compat_row", None) if isinstance(e, compat.SessionError) else None
                if isinstance(saved, dict):
                    r = {**saved, "verdict": "harness_error", "reason": repr(e)[:400]}
                else:
                    r = {"id": app["id"], "name": app["name"], "runtime": rt, "verdict": "harness_error", "reason": repr(e)[:400]}
                try:
                    st["s"].close()
                except Exception:  # noqa: BLE001
                    pass
                st["s"] = None
                destroy_abandoned(rt, st, o["--allow-desktop"])
            if rt == "vmmate":
                _check_run_identity(st["meta"], r.get("engine_swapped"))
            r.setdefault("load_start", load)
            r["engine"] = st["label"]
            st["results"][app["id"]] = r
            with open(os.path.join(st["outdir"], "results.jsonl"), "a") as f:
                f.write(json.dumps(r) + "\n")
            write_results(st["path"], st["meta"], st["results"])
            log("   ", r["verdict"], {k: r.get(k) for k in ("stage", "window_s", "warm_window_s", "run_s", "idle_cpu_pct", "footprint_mb", "reason") if r.get(k) is not None})
        if x_new and o["--prune"]:
            # an unpacked tree this run made: regenerable from the pinned download, removed to keep disk free
            shutil.rmtree(xd, ignore_errors=True)
            try:
                os.remove(xd + ".ok")
            except OSError:
                pass


# ---------- stability ----------

def cycle(s, app, eid, exe, display, hold=3):
    """One launch/close cycle: ok | crash | hang, with what happened."""
    r = {}
    win, t0 = launch_to_window(s, app, eid, exe, r, "", display)
    if not win:
        ex = r.get("exited_early") or (r.get("launch_error") and "app_exited_early" in r["launch_error"])
        stop_env(s, eid)
        return {"result": "crash" if ex else "hang", "what": (r.get("launch_error") or ("exited before its window" if ex else f"no window in {app.get('ready_s', 45)} s"))[:200],
                "gaps": r.get("gaps"), **({"crash_sig": r["crash_sig"]} if r.get("crash_sig") else {})}
    time.sleep(hold)
    w = next((x for x in windows(s, eid) if x["hwnd"] == win["hwnd"]), None)
    if not compat.is_alive(s, eid) and not find_win(s, eid, app["check"]["window"]):
        stop_env(s, eid)
        return {"result": "crash", "what": "exited while idle after its window", "window_s": r.get("window_s")}
    if w and w.get("hung"):
        time.sleep(5)
        w = next((x for x in windows(s, eid) if x["hwnd"] == win["hwnd"]), None)
        if w and w.get("hung"):
            stop_env(s, eid)
            return {"result": "hang", "what": "main window not responding", "window_s": r.get("window_s")}
    closed, cs = close_app(s, eid, app, w or win)
    stop_env(s, eid)
    if not closed:
        return {"result": "hang", "what": f"no exit within {CLOSE_S} s of closing", "window_s": r.get("window_s")}
    return {"result": "ok", "window_s": r.get("window_s"), "close_s": cs}


def idle_group(s, members, display, secs, step=30):
    """One idle session of `secs` for several installed apps at once, each in its own environment: launch all,
    then every `step` s sample each environment's memory (phys_footprint) and CPU % over 5 s; close all.
    members: [(app, eid, exe)]. Returns {app id: result}."""
    live, out = [], {}
    t0 = time.monotonic()  # the session (and its hold) counts from the first launch
    for app, eid, exe in members:
        r = {}
        win, _ = launch_to_window(s, app, eid, exe, r, "", display)
        if not win:
            stop_env(s, eid)
            out[app["id"]] = {"result": "no window", "what": r.get("launch_error") or r.get("seen")}
        else:
            live.append([app, eid, win, [], False])
    while live and time.monotonic() - t0 < secs:
        time.sleep(max(1, step - 5 * len(live)))
        for m in live:
            app, eid, win, samples, crashed = m
            if crashed:
                continue
            st = live_status(s, eid, 5000)
            u = st.get("usage") or {}
            if not compat.is_alive(s, eid) and not find_win(s, eid, app["check"]["window"]):
                m[4] = True
                continue
            samples.append([round(time.monotonic() - t0), round(u.get("footprint_bytes", 0) / 1e6, 1), u.get("interval_cpu_pct")])
    for app, eid, win, samples, crashed in live:
        closed = False
        if not crashed:
            closed, _ = close_app(s, eid, app, find_win(s, eid, app["check"]["window"]) or win)
        stop_env(s, eid)
        after = [x for x in samples if x[0] >= 60]
        o = {"result": "crash" if crashed else "ok", "samples": samples, "closed_cleanly": closed, "secs": secs,
             "group": [m[0]["id"] for m in live]}
        if len(after) >= 2:
            o["mem_start_mb"], o["mem_end_mb"] = after[0][1], after[-1][1]
            o["mem_growth_mb"] = round(after[-1][1] - after[0][1], 1)
            o["mem_growth_pct"] = round(100 * (after[-1][1] - after[0][1]) / max(1, after[0][1]), 1)
            cpu = [x[2] for x in after if x[2] is not None]
            o["idle_cpu_mean_pct"] = round(sum(cpu) / len(cpu), 2) if cpu else None
            o["idle_cpu_max_pct"] = max(cpu) if cpu else None
        out[app["id"]] = o
    return out


def cmd_stability(argv):
    o = parse(argv, {"--runtime": "vmmate", "--apps": "", "--cycles": "10", "--idle-s": "600", "--from": "",
                     "--max-load": "25", "--display": "headless", "--date": "", "--group": "5", "--allow-desktop": False})
    rt = o["--runtime"]
    if rt == "crossover":
        require_cxarm()
    src = o["--from"] or latest(rt, display=o["--display"])
    if not src:
        sys.exit(f"no results for {rt} yet")
    res = {r["id"]: r for r in json.load(open(src))["results"]}
    apps = [a for a in suite() if res.get(a["id"], {}).get("verdict") in ("works", "works_with_gaps") and "cli" not in a["check"]]
    if o["--apps"]:
        apps = [a for a in apps if a["id"] in o["--apps"].split(",")]
    guard_desktop(apps, [rt], o["--display"], o["--allow-desktop"])
    guard_consent(apps, [rt])
    if "--display" not in argv:
        log("stability: headless (the default since 2026-11-12; --display desktop --allow-desktop for real Mac windows)")
    cycles, idle_s, group = int(o["--cycles"]), int(o["--idle-s"]), int(o["--group"])
    label = engine_label(rt)
    date = o["--date"] or time.strftime("%Y-%m-%d")
    path = results_path(date, rt, label, "-stability")
    done = {r["id"]: r for r in json.load(open(path))["results"]} if os.path.isfile(path) else {}
    meta = {"runtime": rt, "engine": label, "date": date, "from": os.path.relpath(src, ROOT), "cycles": cycles, "idle_s": idle_s,
            "idle_group": group, "display": o["--display"] if rt == "vmmate" else "desktop (macOS windows)",
            "method": "N launch/close cycles in one installed environment; then one idle session per app, `idle_group` apps at a time"}
    outdir = os.path.join(WORK, f"{date}-{rt}-{label}-stability")
    os.makedirs(outdir, exist_ok=True)
    todo = [a for a in apps if not (len((done.get(a["id"]) or {}).get("cycles", [])) >= cycles
                                    and (idle_s == 0 or (done.get(a["id"]) or {}).get("idle")))]
    if todo:
        preflight(meta)
    s = None
    if rt == "vmmate":
        s = session(rt, os.path.join(outdir, "mcp.err"), allow_desktop=o["--allow-desktop"])
        BASE["vmmate"] = meta["base"] = vmmate_base(s)
    unitrun.install_handlers()
    lock = Hold(float(o["--max-load"]))
    try:
        for g in range(0, len(todo), group):
            members = []
            for app in todo[g:g + group]:
                if unitrun.stopping():
                    break
                guard_disk()
                if lock.held and time.monotonic() - lock.t > HOLD_BUDGET_S:
                    lock.release()
                s = s or session(rt, os.path.join(outdir, "mcp.err"), allow_desktop=o["--allow-desktop"])
                prev = done.get(app["id"], {})
                r = {"id": app["id"], "name": app["name"], "runtime": rt, "engine": label,
                     "cycles": prev.get("cycles", [])[:cycles], "load_start": round(load1(), 2)}
                log(f"[{app['id']}] stability {rt} (load {r['load_start']})")
                compat.vmshare._done.clear()
                ok, env, _ = s.call("env_create", base=BASE[rt])
                if ok:
                    record_bottle(rt, env)
                if not ok:
                    r["error"] = "env_create: " + json.dumps(env)[:200]
                    done[app["id"]] = r
                    continue
                eid = env["env"]
                if app.get("setup") or app.get("pre") or app.get("deps"):
                    lock.release()
                exe = install_app(s, app, rt, eid, os.path.join(env["dir"], "drive_c"), r)
                if not exe:
                    r["error"] = r.get("reason")
                    stop_env(s, eid)
                    s.cleanup_call("env_destroy", timeout=180, env=eid)
                    done[app["id"]] = r
                    write_results(path, meta, done)
                    continue
                stop_env(s, eid)
                while len(r["cycles"]) < cycles and not unitrun.stopping():
                    lock.ensure()
                    c = cycle(s, app, eid, exe, o["--display"])
                    c["load"] = round(load1(), 2)
                    r["cycles"].append(c)
                    log("    cycle", len(r["cycles"]), c["result"], c.get("window_s"), c.get("what", ""))
                rs = [c["result"] for c in r["cycles"]]
                r["crashes"], r["hangs"], r["ok_cycles"] = rs.count("crash"), rs.count("hang"), rs.count("ok")
                if prev.get("idle"):
                    r["idle"] = prev["idle"]
                done[app["id"]] = r
                write_results(path, meta, done)
                if idle_s and not r.get("idle") and not unitrun.stopping():
                    members.append((app, eid, exe))
                else:
                    s.cleanup_call("env_destroy", timeout=180, env=eid)
            if members:
                # the group's idle session in a hold of its own (idle_s plus the launches and closes)
                lock.release()
                wait_load(float(o["--max-load"]))
                lock.acquire()
                log("    idle session:", [m[0]["id"] for m in members])
                try:
                    res_idle = idle_group(s, members, o["--display"], idle_s)
                finally:
                    for app, eid, exe in members:
                        stop_env(s, eid)
                        s.cleanup_call("env_destroy", timeout=180, env=eid)
                    lock.release()
                for aid, iv in res_idle.items():
                    done[aid]["idle"] = iv
                    log("    idle", aid, {k: iv.get(k) for k in ("result", "mem_growth_mb", "idle_cpu_mean_pct")})
                write_results(path, meta, done)
            if unitrun.stopping():
                break
    finally:
        lock.release()
        if s:
            s.close()
    log("wrote", path)



# ---------- smoke ----------
# A fast real-software check for the merge loop (engine and runtime changes): about 10 apps chosen for coverage
# (installer kinds, 32/64-bit, .NET Framework, self-contained .NET, VC++ runtimes, a browser, a media player,
# Electron, Qt, an old 32-bit app, CLI runtimes), each installed once into a cached base (base_snapshot, keyed by
# the engine's wine.inf so a new engine build gets fresh ones) and forked per run: a run is launch + action +
# close only, headless. Exit 1 on any grade drop against tests/compat/smoke-baseline.json.
SMOKE_APPS = ["firefox", "vlc", "vscodium", "powershell", "keepass", "notepad3", "7zip-920", "python",
              "npp-795-x86", "keepassxc"]
SMOKE_BASELINE = os.path.join(ROOT, "tests/compat/smoke-baseline.json")
RANK = {"works": 3, "works_with_gaps": 2, "fails": 1, "not_run": 0, "harness_error": 0}
# no verdict about the app (download failure, sha256 mismatch, env or harness trouble, or no result): untested, never
# a regression or an improvement (smoke, diff; BENCH-TRUST: MP107's "7 worse" held 5 download failures)
UNTESTED = (None, "not_run", "harness_error")


def engine_key():
    app = os.environ.get("VMMATE_WINE_APP") or os.path.join(data_root(), "engines/wine-arm64x-wow-ref1/Wine.app")
    try:
        inf = open(os.path.join(app, "Contents/Resources/wine/share/wine/wine.inf"), "rb").read()
        # (and its programs: a patch that adds one leaves wine.inf as it was, see missing_programs)
        return hashlib.sha256(inf + "\n".join(engine_programs()).encode()).hexdigest()[:8]
    except OSError:
        return "noinf"


def samples_key():
    """Digest of the sample files: a smoke base carries C:\\compat from when it was made, so a new or changed
    sample must make a new base (sample.zip was missing from every base made before 2026-11-01)."""
    h = hashlib.sha256()
    for n in sorted(os.listdir(SAMPLES)):
        q = os.path.join(SAMPLES, n)
        if os.path.isfile(q) and not os.path.islink(q):
            h.update(n.encode() + b"\0" + open(q, "rb").read())
    return h.hexdigest()[:6]


def smoke_base(s, app, rt):
    """The cached base with `app` installed (made once per engine key and sample set), or None with the reason."""
    prefix = f"cv1smoke-{app['id']}-{app['sha256'][:8]}-"
    name = prefix + engine_key() + "-s" + samples_key()
    prune_bases(prefix, name)
    if base_ready(name):
        return name, None
    with base_lock(name):
        if base_ready(name):
            return name, None
        base_begin(name)
        return make_smoke_base(s, app, rt, name)


def make_smoke_base(s, app, rt, name):
    compat.vmshare._done.clear()
    ok, env, _ = s.call("env_create", base=BASE[rt])
    if ok:
        record_bottle(rt, env)
    if not ok:
        return None, "env_create: " + json.dumps(env)[:200]
    eid = env["env"]
    r = {}
    try:
        exe = install_app(s, app, rt, eid, os.path.join(env["dir"], "drive_c"), r)
        if not exe:
            return None, f"install: {r.get('stage')}: {r.get('reason')}"
        stop_env(s, eid)
        ok, out, _ = s.call("base_snapshot", env=eid, name=name)
        if not ok:
            return None, "base_snapshot: " + json.dumps(out)[:200]
        base_done(name)
        return name, None
    finally:
        stop_env(s, eid)
        s.cleanup_call("env_destroy", timeout=180, env=eid)


def cmd_smoke(argv):
    global QUICK
    o = parse(argv, {"--runtime": "vmmate", "--apps": "", "--display": "headless", "--update-baseline": False,
                     "--allow-desktop": False})
    QUICK = True
    rt = o["--runtime"]
    if rt == "crossover":
        require_cxarm()
    want = o["--apps"].split(",") if o["--apps"] else SMOKE_APPS
    apps = [a for a in suite() if a["id"] in want]
    guard_desktop(apps, [rt], o["--display"], o["--allow-desktop"])
    guard_consent(apps, [rt])
    stamp = time.strftime("%Y%m%d-%H%M%S")
    outdir = os.path.join(WORK, "smoke", f"{stamp}-{rt}")
    os.makedirs(outdir, exist_ok=True)
    base_line = {k: v for k, v in (json.load(open(SMOKE_BASELINE)) if os.path.isfile(SMOKE_BASELINE) else {}).items()
                 if not k.startswith("_")}
    t_all = time.monotonic()
    results, drops, untested = [], [], []
    preflight()
    s = session(rt, os.path.join(outdir, "mcp.err"), allow_desktop=o["--allow-desktop"])
    try:
        if rt == "vmmate":
            BASE["vmmate"] = vmmate_base(s)
        # bases first (once per engine build; slow the first time), outside the lock: silent installs only
        bases = {a["id"]: smoke_base(s, a, rt) for a in apps}
        t_wait = time.monotonic()
        with unitrun.GpuLock():
            lock_wait_s = round(time.monotonic() - t_wait, 1)
            t_run = time.monotonic()
            for app in apps:
                t = time.monotonic()
                name, why = bases[app["id"]]
                r = tag_partial({"id": app["id"], "name": app["name"], "runtime": rt})
                if not name:
                    r.update(verdict="not_run", stage="base", reason=why)
                else:
                    ok, env, _ = s.call("env_create", base=name)
                    if ok:
                        record_bottle(rt, env)
                    if not ok:
                        r.update(verdict="not_run", stage="env", reason=json.dumps(env)[:200])
                    else:
                        eid = env["env"]
                        try:
                            exe = compat.find_exe(os.path.join(env["dir"], "drive_c"), app["exe"], app.get("exe_under"),
                                                  prefer=app.get("prefer", app["id"]))
                            if not exe:
                                r.update(verdict="fails", stage="locate", reason=f"{app['exe']} not in the smoke base")
                            elif "cli" in app["check"]:
                                check_cli(s, app, eid, exe, r)
                            else:
                                check_gui(s, app, eid, exe, r, outdir, rt, o["--display"])
                        except compat.SessionError as e:
                            r.update(verdict="harness_error", reason=str(e)[:200])
                        finally:
                            stop_env(s, eid)
                            s.cleanup_call("env_destroy", timeout=180, env=eid)
                r["s"] = round(time.monotonic() - t, 1)
                b = base_line.get(app["id"])
                r["baseline"] = b
                drop = r["verdict"] not in UNTESTED and b is not None and RANK.get(r["verdict"], 0) < RANK.get(b, 0)
                if drop:
                    drops.append(app["id"])
                if r["verdict"] in UNTESTED:
                    untested.append(app["id"])
                results.append(r)
                print(f"{app['id']:<14} {r['verdict']:<16} {r['s']:>6.1f}s  baseline={b or '-':<16}"
                      f"{' DROP' if drop else ' UNTESTED' if r['verdict'] in UNTESTED else ''}"
                      f"  {(r.get('stage') or '')} {(r.get('reason') or '')[:110]}", flush=True)
            run_s = round(time.monotonic() - t_run, 1)
    finally:
        s.close()
    out = {"runtime": rt, "engine": engine_label(rt), "engine_key": engine_key(), "stamp": stamp,
           "wall_s": round(time.monotonic() - t_all, 1), "lock_wait_s": locals().get("lock_wait_s"),
           "run_s": locals().get("run_s"), "drops": drops, "untested": untested, "results": results,
           **({"controller_partial": CONTROLLER["missing"]} if CONTROLLER and CONTROLLER.get("partial") else {})}
    path = os.path.join(outdir, "smoke.json")
    json.dump(portable(out), open(path, "w"), indent=1)
    print(f"smoke: {sum(r['verdict'] == 'works' for r in results)}/{len(results)} works, {len(drops)} grade drops, "
          f"{len(untested)} untested, "
          f"{out['run_s']} s of runs ({out['wall_s']} s wall, {out['lock_wait_s']} s waiting for gpu-tests) -> {path}")
    if o["--update-baseline"]:
        # a unit on an incomplete controller keeps its old baseline grade; the baseline names it
        part = sorted(r["id"] for r in results if r.get("controller_partial"))
        bl = {r["id"]: base_line.get(r["id"]) if r.get("controller_partial") or r["verdict"] in UNTESTED else r["verdict"]
              for r in results}
        bl = {k: v for k, v in bl.items() if v is not None}
        if part:
            bl["_controller_partial"] = {"apps": part, "missing": CONTROLLER["missing"][:8]}
            print("controller incomplete: kept the old baseline of", ", ".join(part))
        json.dump(bl, open(SMOKE_BASELINE, "w"), indent=1)
        print("baseline updated:", SMOKE_BASELINE)
        return
    if drops:
        sys.exit(1)
    if untested:  # no drop, but not a pass either: these apps were not tested
        print(f"smoke: untested (not a regression, not a pass): {', '.join(untested)}", file=sys.stderr)
        sys.exit(3)


# ---------- bases ----------

def verify_winehq():
    """Before a wineboot: the pinned wine-devel 11.18 tarball (fetched into the pinned download cache when it is
    gone) must match its sha256; a missing app is unpacked from that verified tarball."""
    tar = compat.fetch(WINEHQ_TARBALL)  # verifies the pin (raises on a mismatch)
    log("winehq tarball verified", WINEHQ_TARBALL["sha256"])
    if not os.path.isdir(WINEHQ_APP):
        os.makedirs(os.path.dirname(WINEHQ_APP), exist_ok=True)
        subprocess.run(["tar", "-xJf", tar, "-C", os.path.dirname(WINEHQ_APP), os.path.basename(WINEHQ_APP)], check=True)


def cmd_setup_bases(argv):
    o = parse(argv, {"--runtime": "crossover,winehq" if CXARM is not None else "winehq"})
    rts = o["--runtime"].split(",")
    if "crossover" in rts:
        require_cxarm()
    for rt in rts:
        if rt == "crossover":
            arm = require_cxarm()
            p = os.path.join(CX_BOTTLES, BASE[rt])
            if not os.path.isdir(p):
                r = subprocess.run(arm.create_cmd(BASE[rt], CX_BASE_DESCRIPTION), env=arm.env(os.environ),
                                   capture_output=True, text=True)
                log("cxbottle", r.returncode, r.stdout[-300:], r.stderr[-300:])
                subprocess.run([arm.wineserver, "-w"], env=arm.env(dict(os.environ, WINEPREFIX=p)), timeout=600)
            log("crossover base", p, os.path.isfile(os.path.join(p, "cxbottle.conf")))
        elif rt == "winehq":
            p = os.path.join(WINEHQ_PREFIXES, BASE[rt])
            wine = WINEHQ_APP + "/Contents/Resources/wine/bin"
            # wineboot installs the build's bundled Wine Mono and Gecko (share/wine), as for any WineHQ user
            env = dict(os.environ, WINEPREFIX=p, WINEDEBUG="-all")
            if not os.path.isfile(os.path.join(p, "system.reg")):
                verify_winehq()
                os.makedirs(WINEHQ_PREFIXES, exist_ok=True)
                r = subprocess.run([wine + "/wineboot", "-i"], env=env, capture_output=True, text=True, timeout=900)
                log("wineboot", r.returncode, r.stderr[-300:])
            subprocess.run([wine + "/wineserver", "-w"], env=env, timeout=600)
            log("winehq base", p, os.path.isfile(os.path.join(p, "system.reg")))


def ours(name):
    """A CrossOver bottle this harness created: its base, or a vmmate-<env id> clone recorded at env_create
    (CX_CREATED) or carrying the base's description (clones made before the record existed). Other lanes'
    vmmate-* bottles and the user's own bottles are left alone."""
    if not CX_BOTTLES:
        return False
    if not name or os.path.basename(name) != name or ".." in name:
        return False
    if name == BASE["crossover"] and name.startswith("cxv1-"):
        return True
    if not name.startswith("vmmate-"):
        return False
    try:
        if name in open(CX_CREATED).read().split():
            return True
    except OSError:
        pass
    if not CX_BOTTLES:
        return False
    try:
        conf = open(os.path.join(CX_BOTTLES, name, "cxbottle.conf"), errors="replace").read()
    except OSError:
        return False
    return f'"Description" = "{CX_BASE_DESCRIPTION}"' in conf


def cx_bottle_names():
    return os.listdir(CX_BOTTLES) if CX_BOTTLES and os.path.isdir(CX_BOTTLES) else []


def cmd_clean_bases(argv):
    for name in cx_bottle_names():
        if name in PROTECTED_BOTTLES:
            continue
        if ours(name):
            arm = require_cxarm()
            p = os.path.join(CX_BOTTLES, name)
            subprocess.run([arm.wineserver, "-k"], env=arm.env(dict(os.environ, WINEPREFIX=p)), capture_output=True,
                           timeout=60)
            shutil.rmtree(p)
            log("removed bottle", name)
    if os.path.isdir(WINEHQ_PREFIXES):
        for name in os.listdir(WINEHQ_PREFIXES):
            p = os.path.join(WINEHQ_PREFIXES, name)
            subprocess.run([WINEHQ_APP + "/Contents/Resources/wine/bin/wineserver", "-k"], env=dict(os.environ, WINEPREFIX=p),
                           capture_output=True, timeout=60)
        shutil.rmtree(WINEHQ_PREFIXES)
        log("removed", WINEHQ_PREFIXES)


# ---------- statistics ----------

def gmean(xs):
    return math.exp(sum(math.log(x) for x in xs) / len(xs))


def boot_ci(xs, n=10000, seed=1):
    """95 % percentile bootstrap CI of the geometric mean."""
    rnd = random.Random(seed)
    logs = [math.log(x) for x in xs]
    ms = sorted(sum(rnd.choice(logs) for _ in logs) / len(logs) for _ in range(n))
    return math.exp(ms[int(0.025 * n)]), math.exp(ms[int(0.975 * n) - 1])


def ratio_stats(pairs):
    """pairs: [(app, vmmate value, other value)] -> geometric mean of vmmate/other with CI, N, range."""
    rs = [(a, v / o) for a, v, o in pairs if v and o and v > 0 and o > 0]
    if not rs:
        return None
    xs = [x for _, x in rs]
    out = {"n": len(xs), "gmean": round(gmean(xs), 3), "min": round(min(xs), 3), "max": round(max(xs), 3),
           "min_app": min(rs, key=lambda t: t[1])[0], "max_app": max(rs, key=lambda t: t[1])[0]}
    if len(xs) >= 3:
        lo, hi = boot_ci(xs)
        out["ci95"] = [round(lo, 3), round(hi, 3)]
    return out


def works(r):
    return bool(r) and r.get("verdict") in ("works", "works_with_gaps")


def timing_by():
    """runtime -> {id: result} from the newest timing pass of each runtime (vmmate: desktop)."""
    out = {}
    for rt in RUNTIMES:
        p = latest(rt, "-timing", display="desktop")
        if p:
            out[rt] = {r["id"]: r for r in json.load(open(p))["results"]}
    return out


def headline(by, tby=None):
    """by: runtime -> {id: result}. Every app of the suite counts (not_run included in the denominator); a unit with
    stale_dlls ran on DLLs that were not its controller's, one with switch_lost never got its switches, one whose
    controller_partial lists a file outside every COMPAT_ALLOW_PARTIAL class ran on an incomplete controller: all
    out of the counts and the denominator."""
    ids = [a["id"] for a in suite()]
    h = {"apps": len(ids), "runtimes": {}}
    for rt, res in by.items():
        unscored = [i for i in ids if res.get(i) and not scored(res[i])]  # switch lost or stale DLLs: tested nothing, out of the counts and the denominator
        c = {k: sum(1 for i in ids if (res.get(i) or {}).get("verdict") == k and scored(res.get(i)))
             for k in ("works", "works_with_gaps", "fails", "not_run", "harness_error", "needs_network")}
        c["switch_lost"] = sum(1 for i in ids if (res.get(i) or {}).get("switch_lost"))
        # scored, but their switches unverified: the controller reported no "forwarded"
        c["forwarded_unknown"] = sum(1 for i in ids if (res.get(i) or {}).get("forwarded_unknown"))
        c["missing"] = sum(1 for i in ids if i not in res)
        stale = sum(1 for i in ids if (res.get(i) or {}).get("stale_dlls"))
        if stale:
            c["stale_dlls"] = stale
        refused = sum(1 for i in ids if compat.partial_refused(res.get(i)))
        if refused:
            c["controller_partial_refused"] = refused
        c["working"] = c["works"] + c["works_with_gaps"]
        # working, but an error box came up after its window painted and its action passed (errorbox H1): apart
        c["error_dialog"] = sum(1 for i in ids if (res.get(i) or {}).get("verdict") == "works_with_gaps" and scored(res.get(i))
                                and (res[i].get("warm_error_box") or any(isinstance(g, dict) and g.get("kind") == "error_dialog"
                                                                         for g in res[i].get("gap_list") or [])))
        # an offline network notice (the sandbox, not the app) is not an error dialog: counted on its own
        c["network_notice"] = sum(1 for i in ids if (res.get(i) or {}).get("verdict") == "works_with_gaps" and scored(res.get(i))
                                  and any(isinstance(g, dict) and g.get("kind") == "network_notice" for g in res[i].get("gap_list") or []))
        scoreable = max(1, len(ids) - len(unscored))
        c["working_pct"] = round(100 * c["working"] / scoreable, 1)
        c["works_pct"] = round(100 * c["works"] / scoreable, 1)
        h["runtimes"][rt] = c
    vm = {i: r for i, r in by.get("vmmate", {}).items() if scored(r)}
    for other in ("crossover", "winehq"):
        if other not in by or not vm:
            continue
        ot = by[other]
        tested = [i for i in ids if (vm.get(i) or {}).get("verdict") not in (None, "not_run", "harness_error")
                  and (ot.get(i) or {}).get("verdict") not in (None, "not_run", "harness_error")
                  and scored(vm.get(i)) and scored(ot.get(i))]
        h[f"tested_both_{other}"] = len(tested)
        h[f"only_vmmate_vs_{other}"] = [i for i in tested if works(vm.get(i)) and not works(ot.get(i))]
        h[f"only_{other}"] = [i for i in tested if works(ot.get(i)) and not works(vm.get(i))]
        both = [i for i in ids if works(vm.get(i)) and works(ot.get(i)) and scored(vm.get(i)) and scored(ot.get(i))]
        h[f"both_{other}"] = len(both)
        rat = {}
        tvm, tot = (tby or {}).get("vmmate"), (tby or {}).get(other)
        src_vm, src_ot = (tvm, tot) if tvm and tot else (vm, ot)
        h[f"ratios_vs_{other}_source"] = "timing pass" if tvm and tot else "grading pass (each result's load is in its `load_start`)"
        for key, field in (("cold_start", "window_s"), ("warm_start", "warm_window_s"), ("idle_cpu", "idle_cpu_pct"), ("memory", "footprint_mb"),
                           ("cli_run", "run_s")):
            pairs = []
            for i in both:
                v, o = (src_vm.get(i) or {}).get(field), (src_ot.get(i) or {}).get(field)
                if field == "idle_cpu_pct" and v is not None and o is not None:
                    v, o = max(v, 0.1), max(o, 0.1)  # floor at the measurement's resolution (0.1 % of a core)
                pairs.append((i, v, o))
            rat[key] = ratio_stats(pairs)
        h[f"ratios_vs_{other}"] = rat
    return h


# ---------- report ----------

STATUS = {"works": "Works", "works_with_gaps": "Works with gaps", "fails": "Doesn't work yet", "not_run": "Not tested",
          "needs_network": "Needs internet (tested offline)",
          "harness_error": "Not tested"}


def plain_gap(r):
    if not r:
        return ""
    if r.get("verdict") == "works_with_gaps":
        parts = []
        for g in r.get("gap_list", []):
            k = g["kind"]
            parts.append({"action": "the tested action (" + g["what"].split(": ", 1)[-1][:80] + ") did not complete",
                          "render": "the window stays blank", "close": "it does not quit cleanly when closed",
                          "render_blank": "renders come out blank",
                          "engine": "engine errors were logged", "warm": "a second start failed",
                          "leak": "background processes stay after quitting",
                          "close_dialog": "an error message comes up when it quits",
                          "error_dialog": "an error message comes up while it runs",
                          "network_notice": "a message about the network comes up (the environment is offline)",
                          "idle_spin": "it keeps a CPU core busy while idle"}.get(k, g["what"]))
        return "; ".join(parts)
    if r.get("verdict") == "fails":
        st = r.get("stage")
        return {"install": "the app does not install", "setup": "its installer fails", "locate": "the installer leaves no program",
                "launch": "the app does not start", "window": "no main window appears", "action": "it crashes while used",
                "stability": "it quits right after starting", "run": "the program does not run", "output": "the program gives wrong output",
                "dependency": "a runtime it needs does not install",
                "error_box": "it shows an error message instead of its window",
                "crash_window": "it crashes: a crash report window is up"}.get(st, st or "")
    return ""


def load_by():
    by, files = {}, {}
    for rt in RUNTIMES:
        p = latest(rt, display="desktop")
        if p:
            d = portable(json.load(open(p)))
            by[rt] = {r["id"]: r for r in d["results"]}
            files[rt] = (os.path.relpath(p, ROOT), d.get("engine"), d.get("date"))
    p = latest("vmmate", display="headless")
    if p:
        d = portable(json.load(open(p)))
        by["vmmate-headless"] = {r["id"]: r for r in d["results"]}
        files["vmmate-headless"] = (os.path.relpath(p, ROOT), d.get("engine"), d.get("date"))
    stab = {}
    for rt in RUNTIMES:
        p = latest(rt, "-stability")
        if p:
            d = portable(json.load(open(p)))
            stab[rt] = ({r["id"]: r for r in d["results"]}, os.path.relpath(p, ROOT), d)
    return by, files, stab


def stab_summary(res):
    rs = [r for r in res.values() if r.get("cycles")]
    cyc = sum(len(r["cycles"]) for r in rs)
    crash = sum(r.get("crashes", 0) for r in rs)
    hang = sum(r.get("hangs", 0) for r in rs)
    idle = [r["idle"] for r in rs if r.get("idle") and r["idle"].get("mem_growth_mb") is not None]
    out = {"apps": len(rs), "cycles": cyc, "crashes": crash, "hangs": hang,
           "crash_rate_pct": round(100 * crash / cyc, 2) if cyc else None, "hang_rate_pct": round(100 * hang / cyc, 2) if cyc else None,
           "apps_with_crash": sorted(r["id"] for r in rs if r.get("crashes")), "apps_with_hang": sorted(r["id"] for r in rs if r.get("hangs")),
           "idle_sessions": len(idle)}
    if idle:
        g = sorted(x["mem_growth_mb"] for x in idle)
        c = sorted(x["idle_cpu_mean_pct"] for x in idle if x.get("idle_cpu_mean_pct") is not None)
        out.update(mem_growth_mb_median=g[len(g) // 2], mem_growth_mb_max=g[-1],
                   idle_cpu_median_pct=c[len(c) // 2] if c else None, idle_cpu_max_pct=c[-1] if c else None,
                   idle_crashes=sum(1 for r in rs if (r.get("idle") or {}).get("result") == "crash"))
    return out


def fmt_ratio(x, invert=False):
    if not x:
        return "-"
    ci = f", 95 % CI {x['ci95'][0]}-{x['ci95'][1]}" if x.get("ci95") else ""
    return f"{x['gmean']}x{ci} (N={x['n']}, range {x['min']}-{x['max']})"


def own_report(rep):
    """The report with VMMate's results only."""
    own = [rt for rt in rep["sources"] if rt.startswith("vmmate")]
    others = [rt for rt in RUNTIMES if rt != "vmmate"]
    out = dict(rep, apps=[{k: v for k, v in a.items() if k not in others} for a in rep["apps"]])
    for k in ("sources", "stability_sources", "stability"):
        out[k] = {rt: v for rt, v in rep[k].items() if rt in own}
    out["headline"] = {"apps": rep["headline"]["apps"],
                       "runtimes": {rt: v for rt, v in rep["headline"]["runtimes"].items() if rt in own}}
    return out


def cmd_report(argv):
    apps = suite()
    by, files, stab = load_by()
    tby = timing_by()
    h = headline(by, tby)
    stab_s = {rt: stab_summary(v[0]) for rt, v in stab.items()}
    out = {"generated": time.strftime("%Y-%m-%dT%H:%M:%S"), "sources": {rt: f[0] for rt, f in files.items()},
           "stability_sources": {rt: v[1] for rt, v in stab.items()}, "headline": h, "stability": stab_s, "apps": []}
    for a in apps:
        row = {"id": a["id"], "name": a["name"], "category": a.get("category"), "installer": a.get("installer"), "arch": a.get("arch"),
               "toolkit": a.get("toolkit")}
        for rt in RUNTIMES:
            r = by.get(rt, {}).get(a["id"])
            if r:
                row[rt] = {k: r.get(k) for k in ("verdict", "stage", "reason", "window_s", "warm_window_s", "run_s", "paint_s", "idle_cpu_pct",
                                                  "footprint_mb", "closed_cleanly", "action_ok", "action_failed", "gaps", "import_gaps",
                                                  "engine", "updated", "load_start", "crash_sig", "warm_crash_sig",
                                                  "stale_dlls") if r.get(k) is not None}
            if rt in stab and a["id"] in stab[rt][0]:
                sr = stab[rt][0][a["id"]]
                row.setdefault(rt, {})["stability"] = {"cycles": len(sr.get("cycles", [])), "crashes": sr.get("crashes"), "hangs": sr.get("hangs"),
                                                        **{k: (sr.get("idle") or {}).get(k) for k in ("mem_growth_mb", "mem_growth_pct", "idle_cpu_mean_pct", "result")}}
        out["apps"].append(row)
    # compat-v1.json is published and feeds the compatibility database: our own results only
    for name, rep in (("compat-v1.json", own_report(out)), ("compat-v1-internal.json", out)):
        with open(os.path.join(DOCS, name), "w") as f:
            json.dump(portable(rep), f, indent=1)
    write_md(apps, by, files, h, stab, stab_s)
    write_list(apps, by, files)
    write_d3d(apps, by, files)
    print(json.dumps(h, indent=1)[:3000])


SIG_PATTERNS = [
    (r"err:module:import_dll (?:Library|Loading library) (\S+)", "missing DLL {0}"),
    (r"err:module:\S+ (?:No implementation for|Unimplemented function) (\S+)", "unimplemented {0}"),
    (r"(?:missing_dll|missing_delay_dll): (\S+)", "missing DLL {0}"),
    (r"unhandled_exception: (?:code )?(0x[0-9a-fA-F]+)", "unhandled exception {0}"),
    (r"Unhandled exception: (.{0,60})", "unhandled exception {0}"),
    (r"err:seh:\S+ (.{0,60})", "exception {0}"),
    (r"(?:Unhandled page fault|page fault on (?:read|write|execute) access)", "page fault"),
    (r"wine: could not load (.{0,60})", "could not load {0}"),
    (r"(?i)opengl|wgl|glx|EGL", "OpenGL"),
    (r"(?i)d3d1[12]|dxgi|d3dcompiler|direct2d|d2d1", "Direct3D/Direct2D"),
    (r"(?i)mscoree|clr|\.NET|coreclr|hostfxr", ".NET runtime"),
]


def signature(r):
    """A short root-cause guess for a result that is not `works`: the controller's crash report first (crash_sig:
    the faulting module and exception code), else from its stage, gaps and log tail."""
    if not r or r.get("verdict") == "works":
        return None
    sig = r.get("crash_sig") or r.get("warm_crash_sig")
    if isinstance(sig, dict):
        return f"{r.get('stage') or 'gap'}: " + clean_text(sig_text(sig), 120)
    text = "\n".join([r.get("reason") or "", r.get("launch_error") or "", " ".join(r.get("gaps") or []),
                      " ".join(r.get("warm_gaps") or []), r.get("log_tail") or "", r.get("action_failed") or ""])
    for pat, fmt in SIG_PATTERNS:
        m = re.search(pat, text)
        if m:
            return f"{r.get('stage') or 'gap'}: " + fmt.format(*(g.strip() for g in m.groups()))
    if r.get("verdict") == "works_with_gaps":
        return "gap: " + ",".join(sorted({g["kind"] for g in r.get("gap_list", [])}))
    return f"{r.get('stage')}: " + re.sub(r"[0-9]+(\.[0-9]+)?", "N", (r.get("reason") or "")[:70])


def evidence(r):
    c = r.get("crash") or r.get("warm_crash")
    if isinstance(c, dict) and isinstance(c.get("head"), str):
        hl = c["head"].split("\n")
        exc = next((x for x in hl if x.startswith("Unhandled exception: ")), "")
        fr = next((x.strip() for x in hl if FRAME.match(x)), "")
        return clean_text(f"{(r.get('reason') or '')[:160]} | crash ({c.get('program') or '?'}): {exc} / {fr}", 500)
    lines = [l for l in (r.get("log_tail") or "").splitlines() if re.search(r"err:|Unhandled|exception|fault|could not|not found", l)]
    return (r.get("reason") or "")[:200] + ((" | log: " + " / ".join(lines[-3:])[:400]) if lines else "")


def cell(r):
    if not r:
        return "-"
    v = {"works": "works", "works_with_gaps": "gaps", "fails": "FAILS", "not_run": "not run", "harness_error": "harness",
         "needs_network": "needs net"}.get(r["verdict"], r["verdict"])
    if r["verdict"] == "fails":
        v += f" ({r.get('stage')})"
    return v


def num(r, k, fmt="{:g}"):
    return fmt.format(r[k]) if r and r.get(k) is not None else "-"


def rt_label(rt):
    return {"vmmate": "VMMate", "vmmate-headless": "VMMate headless"}.get(rt, rt)


def write_md(apps, by, files, h, stab, stab_s):
    L = ["<!-- GENERATED by scripts/compat-v1.py report: do not edit between these markers -->", ""]
    L.append("Sources: " + "; ".join(f"{rt_label(rt)} `{f[0]}` ({f[1]}, {f[2]})" for rt, f in files.items()) + ".")
    L += ["", "### Headline", "", f"Suite: {h['apps']} apps; every app counts (an app not run on a runtime counts as not working there).", "",
          "| Runtime | Works | Works with gaps | Working (both) | Fails | Needs network (offline run) | Not run |", "|---|---|---|---|---|---|---|"]
    for rt, c in h["runtimes"].items():
        lost = f" ({c['switch_lost']} switch lost, not counted)" if c.get("switch_lost") else ""
        L.append(f"| {rt_label(rt)} ({files[rt][1]}) | {c['works']} ({c['works_pct']} %) | {c['works_with_gaps']} | **{c['working']} ({c['working_pct']} %)**{lost}, of which with an error dialog: {c.get('error_dialog', 0)} (network notices not counted: {c.get('network_notice', 0)}) | {c['fails']} | {c['needs_network']} | {c['not_run'] + c['missing'] + c['harness_error']} |")
    for other in ("crossover", "winehq"):
        if f"only_{other}" not in h:
            continue
        L += ["", f"**VMMate vs {other}** (over the {h[f'tested_both_{other}']} apps run on both). Working on VMMate only: {len(h[f'only_vmmate_vs_{other}'])} "
              f"({', '.join(h[f'only_vmmate_vs_{other}']) or '-'}). Working on {other} only: {len(h[f'only_{other}'])} "
              f"({', '.join(h[f'only_{other}']) or '-'}). Working on both: {h[f'both_{other}']}.", "",
              f"Ratios VMMate / {other} over the apps working on both, from the {h.get(f'ratios_vs_{other}_source')} "
              "(geometric mean, 95 % bootstrap CI, N, range; below 1 = VMMate lower):", "",
              "| Measure | VMMate / " + other + " |", "|---|---|"]
        for k, name in (("cold_start", "Cold start (launch to main window)"), ("warm_start", "Warm start (second launch)"),
                        ("idle_cpu", "Idle CPU (10 s, whole environment)"), ("memory", "Memory (phys_footprint, whole environment)"),
                        ("cli_run", "CLI run time")):
            L.append(f"| {name} | {fmt_ratio(h[f'ratios_vs_{other}'].get(k))} |")
    if stab_s:
        L += ["", "### Stability", "", "| Runtime | Apps | Cycles | Crashes (rate) | Hangs (rate) | Idle sessions | Memory growth median / max (MB) | Idle CPU median / max (%) |",
              "|---|---|---|---|---|---|---|---|"]
        for rt, x in stab_s.items():
            L.append(f"| {rt_label(rt)} | {x['apps']} | {x['cycles']} | {x['crashes']} ({x['crash_rate_pct']} %) | {x['hangs']} ({x['hang_rate_pct']} %) | "
                     f"{x['idle_sessions']} | {x.get('mem_growth_mb_median', '-')} / {x.get('mem_growth_mb_max', '-')} | "
                     f"{x.get('idle_cpu_median_pct', '-')} / {x.get('idle_cpu_max_pct', '-')} |")
            if x["apps_with_crash"] or x["apps_with_hang"]:
                L.append(f"|  | crashes: {', '.join(x['apps_with_crash']) or '-'}; hangs: {', '.join(x['apps_with_hang']) or '-'} |||||||")
    L += ["", "### Per app", "", "| App | Category | Installer | VMMate | CrossOver | WineHQ | VMMate headless | cold s (vm / cx / wq) | warm s (vm / cx / wq) | idle CPU % (vm / cx) | memory MB (vm / cx) | VMMate gap or failure |",
          "|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for a in apps:
        vm, cx, wq = (by.get(rt, {}).get(a["id"]) for rt in RUNTIMES)
        t = "run_s" if "cli" in a["check"] else "window_s"
        wt = "warm_run_s" if "cli" in a["check"] else "warm_window_s"
        note = (vm or {}).get("reason") or ""
        L.append(f"| {a['name']} | {a.get('category', '')} | {a.get('installer', '')} | {cell(vm)} | {cell(cx)} | {cell(wq)} | {cell(by.get('vmmate-headless', {}).get(a['id']))} | "
                 f"{num(vm, t)} / {num(cx, t)} / {num(wq, t)} | {num(vm, wt)} / {num(cx, wt)} / {num(wq, wt)} | "
                 f"{num(vm, 'idle_cpu_pct')} / {num(cx, 'idle_cpu_pct')} | {num(vm, 'footprint_mb')} / {num(cx, 'footprint_mb')} | {note[:160].replace('|', '/')} |")
    vm = by.get("vmmate", {})
    groups = {}
    for a in apps:
        sg = signature(vm.get(a["id"]))
        if sg:
            groups.setdefault(sg, []).append(a["id"])
    if groups:
        L += ["", "### VMMate failure and gap signatures (automatic grouping; the ranked fix list below names root causes)", "",
              "| Signature | Apps | Evidence (first app) |", "|---|---|---|"]
        for sg, ids in sorted(groups.items(), key=lambda kv: -len(kv[1])):
            L.append(f"| {sg.replace('|', '/')} | {len(ids)}: {', '.join(ids)} | {evidence(vm[ids[0]]).replace('|', '/')[:500]} |")
    if "vmmate" in stab:
        L += ["", "### VMMate stability per app", "", "| App | cycles ok / crash / hang | idle 10 min: memory start -> end MB (growth) | idle CPU mean / max % |", "|---|---|---|---|"]
        for a in apps:
            sr = stab["vmmate"][0].get(a["id"])
            if not sr:
                continue
            i = sr.get("idle") or {}
            L.append(f"| {a['name']} | {sr.get('ok_cycles')} / {sr.get('crashes')} / {sr.get('hangs')} | {i.get('mem_start_mb', '-')} -> {i.get('mem_end_mb', '-')} ({i.get('mem_growth_mb', '-')}) | {i.get('idle_cpu_mean_pct', '-')} / {i.get('idle_cpu_max_pct', '-')} |")
    L += ["", "<!-- END GENERATED -->"]
    p = os.path.join(DOCS, "compat-v1.md")
    text = open(p).read() if os.path.isfile(p) else "# compat-v1\n\n<!-- GENERATED -->\n<!-- END GENERATED -->\n"
    a0 = text.find("<!-- GENERATED")
    b0 = text.find("<!-- END GENERATED -->")
    text = text[:a0] + "\n".join(L) + text[b0 + len("<!-- END GENERATED -->"):]
    open(p, "w").write(portable(text))


def write_list(apps, by, files):
    rows = []
    for a in apps:
        vm = by.get("vmmate", {}).get(a["id"])
        row = {"id": a["id"], "name": a["name"], "category": a.get("category"),
               "status": STATUS.get((vm or {}).get("verdict"), "Not tested"), "note": plain_gap(vm),
               "tested": ((vm or {}).get("updated") or "")[:10], "engine": (vm or {}).get("engine"),
               "source": files.get("vmmate", ("",))[0],
               "crossover": STATUS.get((by.get("crossover", {}).get(a["id"]) or {}).get("verdict"), "Not tested"),
               "winehq": STATUS.get((by.get("winehq", {}).get(a["id"]) or {}).get("verdict"), "Not tested")}
        rows.append(row)
    rows.sort(key=lambda r: (r["category"] or "", r["name"].lower()))
    json.dump({"generated_from": {rt: f[0] for rt, f in files.items()}, "apps": rows},
              open(os.path.join(DOCS, "compatibility-list.json"), "w"), indent=1)
    L = ["# VMMate compatibility list", "",
         "Generated by `scripts/compat-v1.py report` from the latest test results; nothing here is edited by hand.",
         "Each app was installed from its publisher's own download in a fresh environment, started, used for one real task "
         "(open a file, render, save or play) and closed, on VMMate and, for comparison, on CrossOver and on WineHQ's Wine.",
         "Results: " + "; ".join(f"{rt_label(rt)}: `{f[0]}`" for rt, f in files.items()) + ".", "",
         "| App | Category | VMMate | Notes | Tested | Engine | CrossOver | WineHQ |", "|---|---|---|---|---|---|---|---|"]
    for r in rows:
        L.append(f"| {r['name']} | {r['category']} | {r['status']} | {r['note']} | {r['tested']} | {r['engine'] or '-'} | {r['crossover']} | {r['winehq']} |")
    open(os.path.join(DOCS, "compatibility-list.md"), "w").write(portable("\n".join(L) + "\n"))


def cmd_diff(argv):
    strict = "--strict-exit" in argv
    argv = [a for a in argv if a != "--strict-exit"]
    if len(argv) != 2:
        sys.exit("usage: compat-v1.py diff [--strict-exit] A.json B.json")
    A, B = (json.load(open(p)) for p in argv)
    a, b = ({r["id"]: r for r in d["results"]} for d in (A, B))
    rank = {"works": 3, "works_with_gaps": 2, "fails": 1, "not_run": 0, "harness_error": 0}
    better, worse, same, newcheck, untested = [], [], 0, [], []
    # a results file from before the close_dialogs check: none of its results has the field (runs since
    # write it on every result that reached the close, an empty list too)
    old_a, old_b = (not any("close_dialogs" in r for r in m.values()) for m in (a, b))
    # the error-box check (errorbox.py): a file whose meta lacks "errorbox": "on" predates it or ran with
    # COMPAT_V1_ERRORBOX=0. Its passing records are re-graded with the same rule on the window evidence they hold
    # (the main window's title, as compat-v1-regrade-errbox.py does), so a new error box or error_dialog gap is
    # compared normally; only a record with no window evidence at all is "not compared" against an error_box failure
    eb_a, eb_b = (d.get("errorbox") == "on" for d in (A, B))
    ebskip, gapskip, regraded = [], [], []
    apps = {x["id"]: x for x in suite()}

    def effective(r, file_eb):
        """(verdict, re-gradable) of r: a passing record of a file without the error-box check whose main window
        grades as an error box is a failure; re-gradable False when such a record holds no window evidence."""
        v = r.get("verdict")
        app = apps.get(r.get("id")) or {"id": r.get("id")}
        if v in ("works", "works_with_gaps", "needs_network") and not r.get("error_box") and (
                v == "works" or r.get("gap_list")):
            spin = idle_spin(app, r)
            kinds = [g.get("kind") for g in r.get("gap_list") or [] if g.get("kind") != "idle_spin"] + (["idle_spin"] if spin else [])
            nv = gap_verdict(app, kinds)
            if nv != v:
                regraded.append(f"{r.get('id')}: {v} -> {nv} (gaps {', '.join(kinds)}" + (f"; idle_spin: {spin})" if spin else ")"))
                v = nv
        if file_eb or v not in ("works", "works_with_gaps"):
            return v, True
        if errorbox.grade(app, r)[0]:
            regraded.append(f"{r.get('id')}: {v} -> fails (its window title {str(r.get('window_title'))[:80]!r} is an error box)")
            return "fails", True
        return v, errorbox.main_evidence(r) is not None

    def only_new_gaps(r, v, other_v, other_old, other_eb):
        """r is works_with_gaps only by gaps the other file cannot have: a close_dialog gap against a file from
        before the close_dialogs check (absent is not a regression), a network_notice gap (the offline sandbox)
        against a file without the error-box check. An error_dialog gap is always compared."""
        gl = r.get("gap_list") or []
        skip = ({"close_dialog"} if other_old else set()) | ({"network_notice"} if not other_eb else set())
        return (v == "works_with_gaps" and bool(other_v) and bool(skip) and bool(gl)
                and all(g.get("kind") in skip for g in gl))

    lost = {i: sorted(set((a.get(i) or {}).get("switch_lost") or []) | set((b.get(i) or {}).get("switch_lost") or []))
            for i in set(a) | set(b) if (a.get(i) or {}).get("switch_lost") or (b.get(i) or {}).get("switch_lost")}
    a = {i: r for i, r in a.items() if i not in lost}
    b = {i: r for i, r in b.items() if i not in lost}
    stale = sorted(i for i in set(a) | set(b) if (i in a and not scored(a[i])) or (i in b and not scored(b[i])))
    refused = {i: sorted(set(compat.partial_refused(a.get(i))) | set(compat.partial_refused(b.get(i))), key=str)
               for i in stale if compat.partial_refused(a.get(i)) or compat.partial_refused(b.get(i))}
    for i in sorted(set(a) | set(b)):
        if i in stale:
            continue
        ra, rb = a.get(i) or {}, b.get(i) or {}
        (va, ka), (vb, kb) = (effective(ra, eb_a) if ra else (None, True)), (effective(rb, eb_b) if rb else (None, True))
        if va in UNTESTED or vb in UNTESTED:
            u = rb if vb in UNTESTED else ra
            untested.append(f"{i}: {va or 'absent'} -> {vb or 'absent'}"
                            + (f" ({u.get('stage')}: {(u.get('reason') or '')[:120]})" if u.get("stage") or u.get("reason") else ""))
            continue
        if (rb.get("stage") == "error_box" and ra and not ka) or (ra.get("stage") == "error_box" and rb and not kb):
            ebskip.append(f"{i}: {ra.get('verdict')} -> {rb.get('verdict')} ({((rb if rb.get('stage') == 'error_box' else ra).get('error_box') or {}).get('title', '')[:100]})")
            continue
        na, nb = only_new_gaps(ra, va, vb, old_b, eb_b), only_new_gaps(rb, vb, va, old_a, eb_a)
        for r, n in ((ra, na), (rb, nb)):
            if n:
                newcheck.append(f"{i}: {'; '.join(g.get('what', '') for g in r.get('gap_list') or [])[:160]}")
        if (na and vb == "works_with_gaps") or (nb and va == "works_with_gaps"):
            # the other run has gaps of its own: works_with_gaps -> works would be no improvement, only a check
            # the other side lacks
            gapskip.append(f"{i}: {ra.get('verdict')} -> {rb.get('verdict')}")
            continue
        va, vb = "works" if na else va, "works" if nb else vb
        if rank.get(vb, 0) > rank.get(va, 0):
            better.append(f"{i}: {va} -> {vb}")
        elif rank.get(vb, 0) < rank.get(va, 0):
            worse.append(f"{i}: {va} -> {vb} ({(b.get(i) or {}).get('stage')}: {((b.get(i) or {}).get('reason') or '')[:120]})")
        else:
            same += 1
    print(f"{argv[0]} ({A.get('engine')}) -> {argv[1]} ({B.get('engine')})")
    unknown = [sum(1 for r in d["results"] if r.get("forwarded_unknown")) for d in (A, B)]
    print(f"improved {len(better)}, regressed {len(worse)}"
          + (f" + {len(untested)} untested (not_run, harness_error or absent on a side: not compared, so no clean result)"
             if untested else "") + f", same verdict {same}"
          + (f", {len(lost)} not compared (switch lost)" if lost else "")
          + (f", {len(ebskip)} not compared (error box: the other side predates the check and holds no window evidence)" if ebskip else "")
          + (f", {len(gapskip)} not compared (gaps: one side's only gaps are of a check the other predates)" if gapskip else "")
          + (f"; switches unverified (no forwarded from the controller): A {unknown[0]}, B {unknown[1]}" if any(unknown) else ""))
    for i, names in sorted(lost.items()):
        print(f"  (switch lost, not compared: the engine never got {' '.join(names)})", i)
    for x in better:
        print("  +", x)
    for x in worse:
        print("  -", x)
    for x in untested:
        print("  (untested, not compared)", x)
    for side, m in (("A", a), ("B", b)):
        waived = sorted(i for i, r in m.items() if r.get("load_waived"))
        if waived:
            print(f"  {side}: started after the load wait gave up (load_waived): {', '.join(waived)}")
        retried = sorted(i for i, r in m.items() if r.get("window_retry"))
        if retried:
            print(f"  {side}: window stage retried under load (window_retry, VMMATE_CV1_WINDOW_RETRY): {', '.join(retried)}")
    for x in newcheck:
        print("  (close_dialog/network_notice gap, not compared: the other side predates the check)", x)
    if eb_a != eb_b:
        print(f"  error-box check: A {A.get('errorbox') or 'absent (predates it)'}, B {B.get('errorbox') or 'absent (predates it)'}:"
              " the older side's passing records are re-graded on their window titles; network_notice gaps are not compared")
    for x in regraded:
        print("  (re-graded, the older side predates the check)", x)
    for x in ebskip:
        print("  (error_box, not compared: the other side predates the check and holds no window evidence)", x)
    for x in gapskip:
        print("  (gaps, not compared: the other run has gaps of its own and this side only gaps of a check it predates)", x)
    if [i for i in stale if i not in refused]:
        print(f"  not compared (stale_dlls: an environment kept Direct3D DLLs that were not its controller's): "
              f"{', '.join(i for i in stale if i not in refused)}")
    for i, what in sorted(refused.items()):
        print(f"  (controller partial outside every COMPAT_ALLOW_PARTIAL class ({', '.join(compat.PARTIAL_CLASSES)}), "
              f"refused: {'; '.join(map(str, what[:4]))}{'; ...' if len(what) > 4 else ''})", i)
    for k in ("window_s", "warm_window_s", "idle_cpu_pct", "footprint_mb", "run_s"):
        pairs = [(i, b[i][k], a[i][k]) for i in a if i in b and i not in stale and works(a[i]) and works(b[i]) and a[i].get(k) and b[i].get(k)]
        st = ratio_stats(pairs)
        if st:
            print(f"  {k}: B/A {fmt_ratio(st)}")
            moved = sorted(((v / o), i) for i, v, o in pairs)
            print("     most improved:", ", ".join(f"{i} {x:.2f}x" for x, i in moved[:3]), "| most regressed:", ", ".join(f"{i} {x:.2f}x" for x, i in moved[-3:]))
    # exit 0 by default (compat-ab.sh, compat-eng*.sh, x86arm.sh and bigpass.sh expect it and read 3
    # as SWITCH LOST); --strict-exit: 4 on a regression, 5 when apps went untested (or a record was refused for its
    # controller_partial) without one, 0 clean
    if not strict:
        return 0
    return 4 if worse else 5 if untested or refused else 0


if __name__ == "__main__":
    cmds = {"run": cmd_run, "stability": cmd_stability, "report": cmd_report, "diff": cmd_diff, "smoke": cmd_smoke, "regrade": cmd_regrade,
            "panel": cmd_panel, "selftest": cmd_selftest, "--selftest": cmd_selftest, "setup-bases": cmd_setup_bases, "clean-bases": cmd_clean_bases,
            "errbox-arms": cmd_errbox_arms}
    if len(sys.argv) < 2 or sys.argv[1] not in cmds:
        print(__doc__)
        sys.exit(2)
    try:
        rc = cmds[sys.argv[1]](sys.argv[2:])
        if sys.argv[1] == "diff":
            sys.exit(rc)
    except unitrun.LockBusy as e:  # LK_MAX_WAIT / LK_DEADLINE (default 2 h): no stale queued jobs
        print(f"compat-v1: gave up waiting for the gpu-tests lock ({e}); nothing more ran", file=sys.stderr)
        sys.exit(75)
