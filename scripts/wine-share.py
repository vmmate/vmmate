#!/usr/bin/env python3 -I
"""wine-share: how much of a real workload still runs on Wine's code, and on which Wine modules
(the wine-exit scoreboard, docs/designs/wine-exit.md).

  scripts/wine-share.py run [--workloads a,b] [--out DIR] [--seconds N] [--guest-profile] [--vmm PATH]
        [--module DIR[,DIR]]   (partial Rust module sets of scripts/build-module.py, installed in each clone)
        Each workload in a fresh env_create clone of its base, through the controller (`vmmate mcp`):
        launch (headless), then for N seconds (default: the workload's own) every busy process of the
        environment is sampled with macOS `sample` (3 s windows, 1 ms) and its module map taken with
        `vmmap` after each window; CPU per process from libproc over the whole window. With
        --guest-profile the x86 emulator's wall-clock sampler runs too (VMMATE_X86_WALLPROF), so the
        time inside translated code is split by guest module (app vs Wine's i386 DLLs vs ours).
        GPU work: run the whole command under `scripts/with-lock.sh gpu-tests` (daytime, one at a time),
        at most ~10 min per hold (use --workloads batches). Raw data: DIR/<workload>/.
  scripts/wine-share.py report DIR [DIR...] [--json OUT] [--md OUT]
        Attribute every on-CPU sample to an owner and a module:
          wine       Wine's PE DLLs/EXEs (aarch64 and i386), Wine's unix libraries (ntdll.so, win32u.so, ...),
                     wineserver; C patches of ours inside Wine files (vmm_*) count as wine (they go too)
          ours       our Rust and our own modules: vmmate-nt/ntmem/server code inside ntdll.so and wineserver
                     (Rust symbols), vmmate-server, our PE DLLs (D3D, media, coremsg, ...), winemagic,
                     the x86 emulator (xtajit/vmmate_x86/x64), the controller's helpers
          app        the app's own code: its PE files, redistributables under C:\\windows that are not Wine's,
                     and the emulator's translated code (split by guest module with --guest-profile)
          third      third-party libraries we ship (gnutls, freetype, MoltenVK, FFmpeg subset ...)
          apple      macOS frameworks and libSystem (work done on our behalf; the floor)
        A system call is charged to the module that made it; blocked/waiting threads are not CPU.
        Prints the headline (Wine share of CPU, per workload and overall), the Wine module ranking by
        CPU, the module x workload "loaded" matrix (from vmmap: which Wine modules each workload maps)
        and the Wine code bytes mapped vs ours.
  scripts/wine-share.py detail [--funcs MODULE [--pe FILE]] DIR [DIR...]
        Per workload: the owner split and its top modules (to check an attribution); with --funcs, the
        module's hot functions by self samples (Wine's PE builds keep COFF symbols; for one of ours
        give a symbolised build of the same code with --pe, e.g. CARGO_PROFILE_RELEASE_STRIP=none).
  scripts/wine-share.py loc [--src WINE_SRC] [--out JSON]
        Lines of C (and .h/.idl/.y/.l/.m/.S, tests excluded) per Wine module of the engine's source tree
        (default ~/.vmmate/wine-ref/cx/sources/wine, read only), for the replacement estimates.
  scripts/wine-share.py --selftest

The headline the scoreboard tracks: wine_cpu_share = Wine-owned on-CPU samples / all on-CPU samples of
the environment's processes, over the suite (each workload weighted equally), and wine_modules_loaded =
distinct Wine modules mapped per workload (median). Lower is better; 0 is the end state.
"""
import json
import os
import re
import statistics
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

HOME = os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")
ENGINE = os.environ.get("VMMATE_WINE_APP") or os.path.join(HOME, "engines/wine-arm64x-wow-ref1/Wine.app")
WINE_LIB = os.path.join(ENGINE, "Contents/Resources/wine/lib/wine")
DEFAULT_SRC = os.path.join(HOME, "wine-ref/cx/sources/wine")
DEFAULT_VMM = os.path.join(ROOT, "target/release/vmmate")
if not os.path.exists(DEFAULT_VMM):
    DEFAULT_VMM = os.path.expanduser("~/Projects/vmmate/target/release/vmmate")

# ------------------------------------------------------------------ workloads
# base: a base snapshot that has the program installed; src: (manifest, id) to find the exe, or exe: a
# C:\ path; kind: app (start + steady state) or game (renders continuously: GPU) or install (msi: the
# tests/compat/suite-v1.json id of a pinned .msi, run silently with msiexec /qn until it exits; s is not used).
WORKLOADS = [
    {"id": "notepad", "base": "win64-ref1-full", "exe": "C:\\windows\\system32\\notepad.exe", "s": 15},
    {"id": "notepadpp", "base": "bvs-apps", "find": "notepad++.exe", "s": 20},
    {"id": "7zip", "base": "bvs-apps", "find": "7zFM.exe", "s": 15},
    {"id": "putty", "base": "bvs-apps", "find": "putty.exe", "s": 15},
    {"id": "winmerge", "base": "bvs-apps", "find": "WinMergeU.exe", "s": 20},
    {"id": "heidisql", "base": "bvs-apps", "find": "heidisql.exe", "s": 20},
    {"id": "keepassxc", "base": "bvs-apps", "find": "KeePassXC.exe", "s": 20},
    {"id": "mpchc", "base": "bvs-apps", "find": "mpc-hc64.exe", "s": 20},
    {"id": "vlc", "base": "bvs-apps", "find": "vlc.exe", "s": 20},
    {"id": "firefox", "base": "bvs-apps", "find": "firefox.exe", "s": 30},
    {"id": "vscodium", "base": "bvs-apps", "find": "VSCodium.exe", "s": 30},
    {"id": "imageglass", "base": "appv1-imageglass", "find": "ImageGlass.exe", "s": 25},
    {"id": "mmex", "base": "appv1-mmex", "find": "mmex.exe", "s": 20},
    {"id": "paintdotnet", "base": "appv1-paintdotnet", "find": "paintdotnet.exe", "s": 30},
    {"id": "woof", "base": "gv1-games", "game": "woof", "s": 30, "kind": "game"},
    {"id": "woof-vmmate", "base": "gv1-games", "game": "woof", "s": 30, "kind": "game", "launch": {"d3d11": "vmmate"}},
    {"id": "srb2", "base": "gv1-games", "game": "srb2", "s": 30, "kind": "game"},
    {"id": "scpcb", "base": "gv1-games", "game": "scpcb", "s": 30, "kind": "game"},
    {"id": "endlesssky", "base": "gv1-games", "game": "endlesssky", "s": 30, "kind": "game"},
    {"id": "ddnet", "base": "gv1-games", "game": "ddnet", "s": 30, "kind": "game"},
    # Windows Installer (docs/designs/msi-rust.md): not in the default set (an install, not a steady state)
    {"id": "msi-libreoffice", "base": "win64-ref1-full", "msi": "libreoffice", "kind": "install", "opt": True},
    {"id": "msi-inkscape", "base": "win64-ref1-full", "msi": "inkscape", "kind": "install", "opt": True},
    {"id": "msi-nodejs", "base": "win64-ref1-full", "msi": "nodejs", "kind": "install", "opt": True},
]


def suite_msi(aid):
    """The pinned .msi of a tests/compat/suite-v1.json entry, fetched into the scripts cache."""
    import compat  # noqa: PLC0415
    for a in json.load(open(os.path.join(ROOT, "tests/compat/suite-v1.json")))["apps"]:
        if a.get("id") == aid:
            return compat.fetch(a)
    raise SystemExit(f"wine-share: no suite-v1 entry {aid}")

# ------------------------------------------------------------------ ownership
# Our own modules shipped in the engine or installed into an environment by the controller.
OURS_FILES = {"winemagic.drv", "winemagic.so", "vmmate_x64.dll", "vmmate_x64.so",
              "xtajit.dll", "xtajit64.dll", "xtajit.so", "vmmmedia.dll", "vmmmedia.so", "vmmate_ndll_wine.so",
              "libvmmate_d3d_ndll.dylib",
              "libvmmate_display.dylib", "libvmmate_media.dylib", "vmmate-server", "vmmate-gpu-host", "vmmate",
              "vmmate-ntlm-auth", "vmmate_d3d.dll", "vmmate_d3d_arm64.dll", "vmmate_media.dll", "vmmate_capture.dll",
              "vmmate_mcicda.dll", "vmmate_coremessaging.dll", "vmmate_uianimation.dll", "helper.exe",
              "vmmate-helper.exe", "vmmate-svchost.exe", "vmmate-desktop.exe", "vmmate-svchost", "vmmate-desktop"}
# Names that are ours only when the file is not Wine's own build of that name (size check against the engine).
OURS_IF_NOT_WINE = {"d3d11.dll", "dxgi.dll", "d3d9.dll", "d3d12.dll", "d3d8.dll", "ddraw.dll", "winegstreamer.dll",
                    "coremessaging.dll", "uianimation.dll", "mcicda.dll", "mfplat.dll"}
THIRD = ("libgnutls", "libfreetype", "libmoltenvk", "libnettle", "libhogweed", "libgmp", "libidn2", "libintl",
         "libp11-kit", "libpng", "libtasn1", "libunistring", "vmmate-ffmpeg", "libavcodec", "libavutil", "libvulkan")
WINE_UNIX_EXTRA = {"wine", "wineserver", "wine-preloader", "wine64"}
BLOCKING = ("mach_msg", "__psynch", "kevent", "__semwait", "semaphore_wait", "semaphore_timedwait", "__select",
            "__workq_kernreturn", "__ulock_wait", "poll", "__recvmsg", "recvmsg", "__wait4", "__sigsuspend",
            "__pthread_kill", "nanosleep", "__semwait_signal", "__read_nocancel", "pthread_cond_wait",
            "sigwait", "__sigwait", "mach_msg2_trap", "pause", "__ulock_wait2", "__disable_threadsignal",
            "kevent_id", "kevent_qos", "__select_nocancel", "__accept", "read", "__recvfrom", "recvfrom",
            "__pselect", "pselect", "__wait4_nocancel", "waitid", "__workq_open", "thread_suspend",
            "semaphore_wait_trap", "semaphore_timedwait_trap", "swtch_pri", "thread_switch")
WAITERS = {"msync_wait_objs", "mach_message_pump", "main_loop", "server_select", "wait_select_reply", "read_reply_data",
           "wait_reply", "NtDelayExecution", "fsync_wait_objs", "esync_wait_objs", "msync_wait", "msync_wait_multiple",
           "inproc_wait", "CFRunLoopRunSpecific", "__CFRunLoopServiceMachPort", "_pthread_wqthread", "wait_message",
           "os_sync_wait_on_address", "os_sync_wait_on_address_with_timeout", "_dispatch_semaphore_wait_slow",
           "_pthread_mutex_firstfit_lock_wait", "__psynch_mutexwait", "__psynch_cvwait", "wait_for_event",
           "virtual_locked_read", "receive_fd", "wait_suspend", "server_pipe_read"}


def _engine_sizes():
    out = {}
    for arch in ("aarch64-windows", "i386-windows", "x86_64-windows"):
        d = os.path.join(WINE_LIB, arch)
        if os.path.isdir(d):
            for f in os.listdir(d):
                try:
                    out.setdefault(f.lower(), set()).add(os.path.getsize(os.path.join(d, f)))
                except OSError:
                    pass
    return out


_ENGINE_SIZES = None
_SIZE_CACHE = {}


def engine_sizes():
    global _ENGINE_SIZES
    if _ENGINE_SIZES is None:
        _ENGINE_SIZES = _engine_sizes()
    return _ENGINE_SIZES


IMG_MAP = {}  # image-cache layout file (<prefix>/.vmmate-images/<dev>-<ino>-...img) -> the PE file it lays out


def owner_of_file(path):
    """(owner, module) of a mapped image file (a PE file of an environment or the engine, or a Mach-O)."""
    if path.endswith(".img") and "/.vmmate-images/" in path:
        src = IMG_MAP.get(os.path.basename(path))
        if not src:
            return "other", "image-cache layout (unresolved)"
        path = src
    base = os.path.basename(path).lower()
    p = path.replace("\\", "/")
    if base in OURS_FILES or base.startswith(("vmmate", "libvmmate", "vmm")):
        return "ours", base
    if any(base.startswith(t) for t in THIRD):
        return "third", base
    if p.startswith(("/System/", "/usr/lib/", "/Library/Apple/")):
        return "apple", base
    if "/lib/wine/" in p:
        return ("wine", base) if not base.endswith(".dylib") else ("third", base)
    if "/Contents/Resources/wine/bin/" in p or base in WINE_UNIX_EXTRA:
        return "wine", base
    m = re.search(r"/drive_c/windows/(system32|syswow64|sysarm32|winsxs/[^/]+)/(.+)$", p, re.I)
    if m:
        sizes = engine_sizes()
        name = m.group(2).lower()
        if name not in _SIZE_CACHE:
            try:
                _SIZE_CACHE[name] = os.path.getsize(path)
            except OSError:
                _SIZE_CACHE[name] = None
        sz = _SIZE_CACHE[name]
        if name in sizes and (sz is None or sz in sizes[name]):
            return "wine", name
        # a module set's fallback (scripts/build-module.py: Wine's module renamed <m>_wine.dll)
        w = name[:-len("_wine.dll")] + ".dll" if name.endswith("_wine.dll") else None
        if w and w in sizes and (sz is None or sz in sizes[w]):
            return "wine", w
        if name in OURS_IF_NOT_WINE or name in OURS_FILES:
            return "ours", name
        if name in sizes:  # a Wine name whose file differs: an app-installed native copy (redist)
            return "app", "native " + name
        return "app", name
    if "/drive_c/windows/" in p.lower():
        return "app", base
    if "/drive_c/" in p:
        return "app", base
    return "other", base


def owner_of_binary(binary, func):
    """(owner, module) for a named Mach-O frame of `sample` (binary = image name only)."""
    b = binary.lower()
    f = func or ""
    if b in ("ntdll.so", "win32u.so", "wineserver") or b.endswith(".so") and not b.startswith(("vmmate", "xtajit",
                                                                                                  "winemagic", "vmm")):
        # our Rust linked into Wine's binaries (vmmate-nt, -ntmem, -server: v0/legacy mangled paths)
        if re.search(r"vmmate_|9vmmate|12vmmate|13vmmate", f) and not f.startswith("vmm_"):
            return "ours", b + " (rust)"
        return "wine", b
    if b in WINE_UNIX_EXTRA:
        return "wine", b
    if b in OURS_FILES or b.startswith(("vmmate", "libvmmate", "xtajit", "winemagic", "vmm")):
        return "ours", b
    if any(b.startswith(t) for t in THIRD):
        return "third", b
    if b.startswith("libsystem_") or b in ("libdyld.dylib", "dyld", "libc++.1.dylib", "libc++abi.dylib",
                                           "libobjc.a.dylib", "libdispatch.dylib"):
        return "apple", "libSystem"
    if b.startswith(("agx", "metal", "libmtl", "iogpu", "libgpucompiler", "gl", "libgl", "applemetal")):
        return "apple", "Metal/GPU driver"
    return "apple", binary


# ------------------------------------------------------------------ vmmap / sample parsing
_VM = re.compile(r"^(.+?)\s+([0-9a-f]+)-([0-9a-f]+)\s+\[[^\]]*\]\s+(\S+)\s+(\S+)\s*(.*)$")


def vmmap_ranges(path):
    out = []
    if not os.path.isfile(path):
        return out
    for line in open(path, errors="replace"):
        m = _VM.match(line)
        if not m:
            continue
        detail = m.group(6)
        f = detail[detail.find("/"):].strip() if "/" in detail else ""
        out.append((int(m.group(2), 16), int(m.group(3), 16), m.group(1).strip(), f, m.group(4)))
    out.sort()
    return out


def mapped_images(ranges):
    """{file: bytes mapped executable} of PE and Mach-O images in a vmmap (the 'loaded' set)."""
    out = {}
    for s, e, typ, f, prot in ranges:
        if not f:
            continue
        if "x" in prot.split("/")[0] or typ.startswith("__TEXT"):
            out[f] = out.get(f, 0) + (e - s)
    return out


def region(addr, ranges):
    import bisect  # noqa: PLC0415
    i = bisect.bisect_right(ranges, (addr, float("inf"), "", "", "")) - 1
    if i >= 0 and ranges[i][0] <= addr < ranges[i][1]:
        return ranges[i]
    return None


_CG = re.compile(r"^(\s*[+!:| ]*)(\d+)\s+(.*)$")


def parse_frame(text):
    m = re.match(r"^(.*?)\s+\(in (.*?)\)\s*(.*)$", text)
    if not m:
        am = re.search(r"\[(0x[0-9a-f]+)\]", text)
        return text.strip(), None, int(am.group(1), 16) if am else None
    am = re.search(r"\[(0x[0-9a-f]+)\]", m.group(3))
    return m.group(1).strip(), m.group(2), int(am.group(1), 16) if am else None


def classify(chain, ranges):
    """chain root -> leaf of (func, binary, addr): (owner, module) or None for a blocked thread."""
    def frame_owner(fr):
        func, binary, addr = fr
        if binary and binary not in ("<unknown binary>", "???"):
            return owner_of_binary(binary, func)
        if addr is not None:
            r = region(addr, ranges)
            if r and r[3]:
                return owner_of_file(r[3])
            if r and ("JIT" in r[2] or r[2].startswith(("VM_ALLOCATE", "MALLOC", "mapped file"))):
                return "app", "emulated x86 code (JIT)"
            return "app", "emulated x86 code (JIT)"
        return "other", "unknown"

    leaf = chain[-1]
    fn = (leaf[0] or "").split("(")[0].strip()
    lb = (leaf[1] or "")
    if fn in ("start_wqthread", "_pthread_wqthread", "thread_start", "_pthread_start") or fn.startswith("mach_msg"):
        return None  # a parked thread
    # measurement overhead: the emulator profiler's SIGPROF handler and its dladdr symbolization
    if any((f[0] or "").startswith(("_sigtramp", "dyld4::APIs::dladdr")) for f in chain[-8:]):
        return None
    if lb.startswith(("libsystem_", "libdispatch", "libc++", "libdyld")):
        base = fn.lstrip("_")
        if lb.startswith(("libsystem_kernel", "libsystem_pthread")) and (
                fn in BLOCKING or any(base.startswith(b.lstrip("_")) for b in BLOCKING if b != "read")):
            return None
        # a system call or libSystem work (malloc, memcpy, locks): charge the nearest caller outside libSystem
        for fr in reversed(chain[:-1]):
            b = fr[1] or ""
            if b.startswith(("libsystem_", "libdispatch", "libdyld", "dyld", "libc++")):
                continue
            if (fr[0] or "").split("(")[0].strip() in WAITERS:
                return None
            return frame_owner(fr)
        return "apple", "libSystem"
    if fn in WAITERS:
        return None
    return frame_owner(leaf)


def parse_sample(path, ranges):
    """{(owner, module): self samples on CPU} of one `sample` capture (all threads)."""
    out = {}
    in_cg = False
    stack = []

    def flush(depth):
        while stack and stack[-1][0] >= depth:
            d, n, fr, cs = stack.pop()
            own = n - cs
            if own > 0 and fr is not None:
                chain = [x[2] for x in stack if x[2] is not None] + [fr]
                globals()["_LAST_OWN"] = own
                k = classify(chain, ranges)
                if k:
                    out[k] = out.get(k, 0) + own
            if stack:
                stack[-1][3] += n

    for line in open(path, errors="replace"):
        if line.startswith("Call graph:"):
            in_cg = True
            continue
        if not in_cg:
            continue
        if not line.strip() or line.startswith("Total number"):
            flush(0)
            if line.startswith("Total number"):
                break
            continue
        m = _CG.match(line.rstrip("\n"))
        if not m:
            continue
        depth, n, text = len(m.group(1)), int(m.group(2)), m.group(3)
        flush(depth)
        if text.startswith("Thread_"):
            stack.append([depth, n, None, 0])
            continue
        stack.append([depth, n, parse_frame(text), 0])
    flush(0)
    return out


RX_WALL_HDR = re.compile(r"vmmate-x86: wallprof pid (\d+): (\d+) running-thread samples, (\d+) in generated code")
RX_WALL_GUEST = re.compile(r"vmmate-x86: wallprof guest (0x[0-9a-f]+) (\d+)")


def parse_guest_profile(log):
    """{pid: {guest rip: samples}} from the emulator's wall-clock sampler reports (VMMATE_X86_WALLPROF: running
    threads only, samples in generated code attributed to the guest instruction)."""
    per, block = {}, None
    if not os.path.isfile(log):
        return per
    for ln in open(log, errors="replace"):
        m = RX_WALL_HDR.search(ln)
        if m:
            block = per.setdefault(int(m.group(1)), {})
            continue
        m = RX_WALL_GUEST.search(ln)
        if m and block is not None:
            block[int(m.group(1), 16)] = block.get(int(m.group(1), 16), 0) + int(m.group(2))
        elif "wallprof" not in ln:
            block = None if "vmmate-x86:" in ln else block
    return per


# ------------------------------------------------------------------ run
def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


class Sampler(threading.Thread):
    """Samples every busy process of an environment until stopped: `sample` 3 s windows, `vmmap` after each."""

    def __init__(self, env_dir, dest, busy_ms=30):
        super().__init__(daemon=True)
        import hotspots  # noqa: PLC0415
        self.hs, self.env_dir, self.dest, self.busy_ms = hotspots, env_dir, dest, busy_ms
        self.halt = False
        self.n = 0
        self.procs = {}   # pid -> {name, exe, arch, cpu0, cpu1}
        self.running = {}  # pid -> Popen
        self.running_n = {}  # pid -> capture number of its running sample
        self.lock = threading.Lock()

    def snap(self):
        try:
            return self.hs.env_procs(self.env_dir)
        except Exception:  # noqa: BLE001
            return {}

    def run(self):
        last = {}
        initial = set(self.snap())  # processes already running before the launch keep their CPU so far out
        while not self.halt:
            now = self.snap()
            for pid, t in now.items():
                rec = self.procs.setdefault(pid, {"name": t["name"], "exe": t["exe"], "arch": t["arch"],
                                                  "cpu0_ns": t["cpu_ns"] if pid in initial else 0})
                rec["cpu1_ns"] = t["cpu_ns"]
                rec["footprint"] = t.get("phys_footprint")
                prev = last.get(pid)
                busy = prev is None or t["cpu_ns"] - prev >= self.busy_ms * 1e6
                last[pid] = t["cpu_ns"]
                p = self.running.get(pid)
                if busy and (p is None or p.poll() is not None):
                    if p is not None:
                        self.vmmap(pid, self.running_n[pid])
                    self.n += 1
                    f = os.path.join(self.dest, f"sample-{pid}-{self.n}.txt")
                    self.running[pid] = subprocess.Popen(["sample", str(pid), "3", "1", "-mayDie", "-file", f],
                                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    self.running_n[pid] = self.n
            time.sleep(0.2 if self.n < 12 else 1.0)  # catch start-up: poll fast at first
        for pid, p in list(self.running.items()):
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()  # our own child
            self.vmmap(pid, self.running_n[pid])

    def vmmap(self, pid, n):
        f = os.path.join(self.dest, f"vmmap-{pid}-{n}.txt")
        try:
            with open(f, "w") as fh:
                subprocess.run(["vmmap", "-wide", "-interleaved", str(pid)], stdout=fh, stderr=subprocess.DEVNULL,
                               timeout=60)
        except (subprocess.TimeoutExpired, OSError):
            pass


DESKTOP_CLASSES = {"#32769", "Progman", "Shell_TrayWnd", "WorkerW"}
UI_TEXT = "The quick brown fox jumps over the lazy dog 0123456789 "


def drive_ui(s, eid, t0, secs):
    """Keep a GUI app busy the way a person does until `secs` after launch: type into its main window's
    first edit-like control (or the window), press keys, move between controls. Returns counts."""
    n = {"type": 0, "key": 0, "errors": 0}
    win = None
    while time.monotonic() - t0 < secs - 1:
        if win is None:
            ok, w, _ = s.call("windows", env=eid)
            c = [x for x in (w.get("windows", []) if ok else []) if x.get("class") not in DESKTOP_CLASSES
                 and x.get("title") and x.get("visible", True)]
            if not c:
                time.sleep(1)
                continue
            win = max(c, key=lambda x: (x.get("rect") or [0, 0, 0, 0])[2] * (x.get("rect") or [0, 0, 0, 0])[3])
            ok, cs, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
            ed = [x for x in (cs.get("controls", []) if ok else [])
                  if re.search(r"edit|scintilla|richedit|memo", x.get("class") or "", re.I)]
            target = (ed[0] if ed else win)["hwnd"]
        ok, _, _ = s.call("type", env=eid, hwnd=target, text=UI_TEXT, sync=True)
        n["type" if ok else "errors"] += 1
        for k in ("down", "tab", "end"):
            ok, _, _ = s.call("key", env=eid, hwnd=target, key=k)
            n["key" if ok else "errors"] += 1
        if n["errors"] > 6:
            win = None
            n["errors"] = 0
            time.sleep(1)
    return n


def resolve_images(d, env_dir):
    """{layout file name: source PE path} for the image-cache layouts the captures mapped: the layout's name
    starts with the source's dev and inode (crates/vmmate-ntmem/src/image.rs open_layout)."""
    want = {}
    for f in os.listdir(d):
        if f.startswith("vmmap-"):
            for line in open(os.path.join(d, f), errors="replace"):
                m = re.search(r"/\.vmmate-images/(([0-9a-f]+)-([0-9a-f]+)-[0-9a-f-]+\.img)", line)
                if m:
                    want[m.group(1)] = (int(m.group(2), 16), int(m.group(3), 16))
    if not want:
        return {}
    by_ino = {v: k for k, v in want.items()}
    out = {}
    for root in (os.path.join(env_dir, "drive_c"), os.path.dirname(WINE_LIB)):
        for r, _dirs, files in os.walk(root):
            for f in files:
                p = os.path.join(r, f)
                try:
                    st = os.lstat(p)
                except OSError:
                    continue
                k = by_ino.get((st.st_dev, st.st_ino))
                if k:
                    out[k] = p
            if len(out) == len(want):
                return out
    return out


def game_exe(gid):
    g = {x["id"]: x for x in json.load(open(os.path.join(ROOT, "tests/compat/games-v1.json")))["games"]}[gid]
    return "C:\\games\\" + gid + "\\" + g["exe"], g.get("args") or []


def preflight(vmm, environ=None):
    """Refuse an incomplete controller before the first workload: compat.require_controller (HX1's check); exit 3
    with "harness_error: controller incomplete (...)" unless COMPAT_ALLOW_PARTIAL=<class> covers every missing file, which runs and tags every
    workload controller_partial (the check's "missing" list)."""
    import compat  # noqa: PLC0415
    try:
        return compat.require_controller(vmm, environ)
    except compat.ControllerIncomplete as e:
        log(f"harness_error: {e}")
        sys.exit(3)


def write_meta(out, vmm, c):
    """The run meta out/meta.json: the controller and its controller_meta (helpers, sibling sha256[:12])."""
    import compat  # noqa: PLC0415
    with open(os.path.join(out, "meta.json"), "w") as f:
        json.dump({"controller": vmm, "controller_dlls": compat.controller_meta(c)}, f, indent=1, sort_keys=True)


def cmd_run(argv):
    import compat  # noqa: PLC0415
    o = {"--workloads": "", "--out": "", "--seconds": "", "--vmm": DEFAULT_VMM, "--guest-profile": False, "--module": ""}
    i = 0
    while i < len(argv):
        k = argv[i]
        if k == "--guest-profile":
            o[k] = True
        elif k in o:
            o[k] = argv[i + 1]
            i += 1
        else:
            sys.exit(f"unknown option {k}")
        i += 1
    want = o["--workloads"].split(",") if o["--workloads"] else [w["id"] for w in WORKLOADS if not w.get("opt")]
    wl = [w for w in WORKLOADS if w["id"] in want]
    ctl = preflight(o["--vmm"])
    partial = {"controller_partial": ctl["missing"][:8]} if ctl.get("partial") else {}
    out = o["--out"] or os.path.join(HOME, "work/wine-exit/runs", time.strftime("%Y%m%d-%H%M%S"))
    os.makedirs(out, exist_ok=True)
    write_meta(out, o["--vmm"], ctl)
    if o["--guest-profile"]:
        # the emulator's wall-clock sampler: every 2 ms for the first 12 s of each emulated process (start-up and
        # the UI phase), running threads only; it reports while the process still runs
        os.environ["VMMATE_X86_WALLPROF"] = "2000,12000"
        os.environ["VMMATE_X86_WALLPROF_TOP"] = "6000"
    s = compat.Session("openwine", os.path.join(out, "mcp.err"), timeout=600, argv=[o["--vmm"], "mcp"])
    try:
        for w in wl:
            d = os.path.join(out, w["id"])
            os.makedirs(d, exist_ok=True)
            rec = {"id": w["id"], "base": w["base"], "kind": w.get("kind", "app"), "load_before": os.getloadavg()[0],
                   **partial}
            ok, env, _ = s.call("env_create", base=w["base"])
            if not ok:
                rec["error"] = "env_create: " + json.dumps(env)[:300]
                json.dump(rec, open(os.path.join(d, "workload.json"), "w"), indent=1)
                log(w["id"], rec["error"])
                continue
            eid, env_dir = env["env"], env["dir"]
            # which of vmmate's module sets the clone has (on 2026-11-03 a
            # controller whose target/modules was built for a staged engine took the gdi32 set
            # out of every clone, so a 32-bit app ran Wine's i386 gdi32 without anyone noticing)
            rm = (env.get("services") or {}).get("rustmods") or {}
            if isinstance(rm, dict) and rm:
                rec["rustmods"] = {k: {"enabled": bool(v.get("enabled")), "reason": v.get("reason"),
                                       "kept": bool(v.get("kept"))}
                                   for k, v in rm.items() if isinstance(v, dict)}
                for k, v in rec["rustmods"].items():
                    r = v["reason"] or ""
                    if not v["enabled"] and not r.startswith("VMMATE_"):
                        log(w["id"], f"WARNING: module set {k} not in the clone: {r[:200]}")
            try:
                mods = list(filter(None, o["--module"].split(",")))
                if mods:
                    err = install_modules(mods, os.path.realpath(env_dir), o["--vmm"])
                    if err:
                        rec["error"] = err
                        log(w["id"], err)
                        continue
                    rec["modules"] = mods
                if "msi" in w:
                    src = suite_msi(w["msi"])
                    dest = f"C:\\apps\\{w['msi']}\\" + os.path.basename(src)
                    ok, ins, _ = s.call("install", env=eid, path=src, dest=dest)
                    if not ok:
                        rec["error"] = "install: " + json.dumps(ins)[:300]
                        continue
                    exe, args = "C:\\windows\\system32\\msiexec.exe", ["/i", dest, "/qn", "/norestart"]
                elif "exe" in w:
                    exe, args = w["exe"], w.get("args", [])
                elif "game" in w:
                    exe, args = game_exe(w["game"])
                else:
                    exe = compat.find_exe(os.path.join(env_dir, "drive_c"), w["find"], None, prefer=w["id"])
                    args = w.get("args", [])
                rec["exe"] = exe
                if not exe:
                    rec["error"] = "exe not found"
                    continue
                smp = Sampler(env_dir, d)
                smp.start()
                t0 = time.monotonic()
                if w.get("kind") == "install":
                    ok, lo, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=900000, display="headless")
                    rec["launch_ok"], rec["exit_code"] = ok, lo.get("exit_code") if ok else None
                    rec["launch_s"] = rec["install_s"] = round(time.monotonic() - t0, 2)
                    time.sleep(1.0)  # msiexec's server and the services wind down
                    smp.halt = True
                    smp.join(90)
                    rec["wall_s"] = round(time.monotonic() - t0, 1)
                    rec["img_map"] = resolve_images(d, env_dir)
                    rec["procs"] = {str(k): v for k, v in smp.procs.items()}
                    rec["cpu_s"] = round(sum(max(0, v.get("cpu1_ns", 0) - v["cpu0_ns"]) for v in smp.procs.values()) / 1e9, 2)
                    log(f"{w['id']:<16} exit={rec['exit_code']} {rec['install_s']}s cpu={rec['cpu_s']}s samples={smp.n}")
                    continue
                ok, lo, _ = s.call("launch", env=eid, exe=exe, args=args, ready_ms=60000, display="headless",
                                  **w.get("launch", {}))
                rec["launch_ok"] = ok
                rec["launch_s"] = round(time.monotonic() - t0, 2)
                rec["run"] = lo.get("run")
                if not ok:
                    rec["launch_error"] = json.dumps(lo)[:300]
                secs = float(o["--seconds"] or w.get("s", 20))
                if ok and w.get("kind", "app") == "app":
                    rec["ui"] = drive_ui(s, eid, t0, secs)
                while time.monotonic() - t0 < secs:
                    time.sleep(0.5)
                smp.halt = True
                smp.join(90)
                rec["wall_s"] = round(time.monotonic() - t0, 1)
                rec["img_map"] = resolve_images(d, env_dir)
                rec["procs"] = {str(k): v for k, v in smp.procs.items()}
                rec["cpu_s"] = round(sum(max(0, v.get("cpu1_ns", 0) - v["cpu0_ns"]) for v in smp.procs.values()) / 1e9, 2)
                if rec.get("run"):
                    lg = os.path.join(HOME, "runs", rec["run"], "engine.log")
                    if not os.path.isfile(lg):
                        lg = os.path.join(HOME, "runs", rec["run"], "record", "engine.log")
                    if os.path.isfile(lg):
                        # keep only what the report needs (the log can be large)
                        with open(os.path.join(d, "engine-excerpt.log"), "w") as fo:
                            for ln in open(lg, errors="replace"):
                                if "vmmate-x86: wallprof" in ln or ":err:" in ln \
                                        or "Unhandled" in ln:
                                    fo.write(ln)
                log(f"{w['id']:<12} launch_ok={ok} {rec['launch_s']}s cpu={rec['cpu_s']}s samples={smp.n}")
            finally:
                json.dump(rec, open(os.path.join(d, "workload.json"), "w"), indent=1)
                s.cleanup_call("stop", timeout=120, env=eid)
                s.cleanup_call("env_destroy", timeout=180, env=eid)
    finally:
        s.close()
    print(out)


def session_engine(vmm):
    """The Wine.app the controller at `vmm` runs environments on: VMMATE_WINE_APP,
    else the engine bundled in the app holding `vmm`, else the native reference engines in order
    (crates/vmmate/src/engine/openwine.rs default_engine)."""
    if os.environ.get("VMMATE_WINE_APP"):
        return os.environ["VMMATE_WINE_APP"]
    ws = "Contents/Resources/wine/bin/wineserver"
    exe = os.path.realpath(vmm) if vmm else ""
    macos = os.path.dirname(exe)
    if os.path.basename(macos) == "MacOS":
        bundled = os.path.join(os.path.dirname(macos), "SharedSupport/engine")
        if os.path.isfile(os.path.join(bundled, ws)):
            return bundled
    for name in ("wine-arm64x-wow-ref1", "wine-arm64x-wow-dev"):
        app = os.path.join(HOME, "engines", name, "Wine.app")
        if os.path.isfile(os.path.join(app, ws)):
            return app
    return os.path.join(HOME, "engines/wine-arm64x-wow-ref1/Wine.app")


def install_modules(mods, prefix, vmm):
    """Install partial Rust module sets (scripts/build-module.py output) and their DllOverrides
    into `prefix`, after stopping the prefix's wineserver (the engine's own server: a stale server
    keeps the old DLL mapped). Returns an error string, or None."""
    import importlib.util  # noqa: PLC0415
    spec = importlib.util.spec_from_file_location("bm", os.path.join(os.path.dirname(__file__), "build-module.py"))
    bm = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bm)
    ws = os.path.join(session_engine(vmm), "Contents/Resources/wine/bin/wineserver")
    if not os.path.isfile(ws):
        return f"module install: no wineserver at {ws}"
    for flag in ("-k", "-w"):
        r = subprocess.run([ws, flag], env={**os.environ, "WINEPREFIX": prefix}, capture_output=True, text=True,
                           timeout=60)
        # -k with no server running exits 1: not an error
        if r.returncode not in (0, 1):
            return f"module install: wineserver {flag} exit {r.returncode}: {r.stderr.strip()[:300]}"
    for mdir in mods:
        try:
            bm.install(mdir, prefix)
            bm.set_override(prefix, json.load(open(os.path.join(mdir, "manifest.json")))["module"])
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as e:
            return f"module install {mdir}: {e}"
    return None


# ------------------------------------------------------------------ report
def workload_dirs(dirs):
    out = []
    for d in dirs:
        if os.path.isfile(os.path.join(d, "workload.json")):
            out.append(d)
            continue
        for x in sorted(os.listdir(d)):
            if os.path.isfile(os.path.join(d, x, "workload.json")):
                out.append(os.path.join(d, x))
    return out


def analyse(d):
    rec = json.load(open(os.path.join(d, "workload.json")))
    IMG_MAP.clear()
    IMG_MAP.update(rec.get("img_map") or {})
    by = {}            # (owner, module) -> samples
    loaded = {}        # file -> exec bytes (union over processes)
    pid_ranges = {}
    files = sorted(f for f in os.listdir(d) if f.startswith("sample-"))
    for f in files:
        _, pid, n = f[:-4].split("-")
        vm = os.path.join(d, f"vmmap-{pid}-{n}.txt")
        ranges = vmmap_ranges(vm)
        if ranges:
            pid_ranges.setdefault(int(pid), []).append(ranges)
            for k, v in mapped_images(ranges).items():
                loaded[k] = max(loaded.get(k, 0), v)
        for k, v in parse_sample(os.path.join(d, f), ranges).items():
            by[k] = by.get(k, 0) + v
    # split the translated-code bucket by guest module (emulator profile)
    jit = by.pop(("app", "emulated x86 code (JIT)"), 0)
    guest = {}
    ex = os.path.join(d, "engine-excerpt.log")
    prof = parse_guest_profile(ex)
    for pid, block in prof.items():
        for rip, n in block.items():
            mod = None
            for ranges in pid_ranges.get(pid, []):
                r = region(rip, ranges)
                if r and r[3]:
                    # the loader binary's reserved low range holds anonymous guest memory, not loader code
                    mod = (("app", "guest code outside images") if os.path.basename(r[3]) == "wine"
                           and not r[2].startswith("__TEXT") else owner_of_file(r[3]))
                    break
            mod = mod or ("app", "emulated (unmapped guest code)")
            guest[mod] = guest.get(mod, 0) + n
    gt = sum(guest.values())
    if jit:
        if gt:
            for k, v in guest.items():
                k2 = (k[0], k[1] + " [emulated]")
                by[k2] = by.get(k2, 0) + jit * v / gt
        else:
            by[("app", "emulated x86 code (JIT)")] = jit
    total = sum(by.values())
    own = {}
    for (o, _m), v in by.items():
        own[o] = own.get(o, 0) + v
    wine_loaded = {}
    for f, b in loaded.items():
        o, m = owner_of_file(f) if "/" in f else ("other", f)
        if o == "wine":
            wine_loaded[m] = wine_loaded.get(m, 0) + b
    ours_loaded = sum(b for f, b in loaded.items() if owner_of_file(f)[0] == "ours")
    return {"id": rec["id"], "kind": rec.get("kind"), "launch_ok": rec.get("launch_ok"), "cpu_s": rec.get("cpu_s"),
            "samples_on_cpu": round(total), "owners": {k: v / total for k, v in own.items()} if total else {},
            "modules": {f"{o}:{m}": v / total for (o, m), v in by.items()} if total else {},
            "wine_loaded": wine_loaded, "wine_loaded_bytes": sum(wine_loaded.values()), "ours_loaded_bytes": ours_loaded,
            "guest_profile_samples": gt, "rustmods": rec.get("rustmods")}


def cmd_report(argv):
    js = md = None
    dirs = []
    i = 0
    while i < len(argv):
        if argv[i] == "--json":
            js = argv[i + 1]
            i += 2
        elif argv[i] == "--md":
            md = argv[i + 1]
            i += 2
        else:
            dirs.append(argv[i])
            i += 1
    rows = [analyse(d) for d in workload_dirs(dirs)]
    rows = [r for r in rows if r["samples_on_cpu"] > 0]
    lines = []
    p = lines.append
    if not rows:
        print("no samples")
        return
    share = statistics.mean(r["owners"].get("wine", 0) for r in rows)
    p(f"# wine-share: {len(rows)} workloads, Wine share of on-CPU samples (mean over workloads) "
      f"**{100 * share:.1f} %**; median Wine modules mapped "
      f"{statistics.median(len(r['wine_loaded']) for r in rows):.0f}\n")
    p("| workload | kind | CPU s | on-CPU samples | wine | ours | app | third | apple | Wine modules mapped | Wine code mapped MB |")
    p("|---|---|---|---|---|---|---|---|---|---|---|")
    for r in rows:
        o = r["owners"]
        p(f"| {r['id']} | {r['kind']} | {r['cpu_s']} | {r['samples_on_cpu']} | " +
          " | ".join(f"{100 * o.get(k, 0):.1f} %" for k in ("wine", "ours", "app", "third", "apple")) +
          f" | {len(r['wine_loaded'])} | {r['wine_loaded_bytes'] / 1e6:.1f} |")
    off = [f"{r['id']}: {k} ({v.get('reason') or 'off'})" for r in rows
           for k, v in sorted((r.get("rustmods") or {}).items()) if not v.get("enabled")]
    if off:
        p("\nModule sets not in the clone (Wine's module ran instead): " + "; ".join(off)[:2000])
    # Wine module ranking: mean share over workloads, and in how many it is >= 1 %
    agg, used, hot = {}, {}, {}
    for r in rows:
        for k, v in r["modules"].items():
            if k.startswith("wine:"):
                m = k[5:].replace(" [emulated]", " (i386, emulated)")
                agg[m] = agg.get(m, 0) + v / len(rows)
                if v >= 0.01:
                    hot[m] = hot.get(m, 0) + 1
        for m in r["wine_loaded"]:
            used[m] = used.get(m, 0) + 1
    p("\n## Wine modules by CPU (mean share of each workload's on-CPU samples)\n")
    p("| Wine module | mean CPU share | workloads where >= 1 % | workloads mapping it |")
    p("|---|---|---|---|")
    for m, v in sorted(agg.items(), key=lambda kv: -kv[1])[:45]:
        base = m.split(" ")[0]
        p(f"| {m} | {100 * v:.2f} % | {hot.get(m, 0)} | {used.get(base, '-')} |")
    p("\n## Wine modules mapped (loaded) by number of workloads\n")
    p(", ".join(f"{m} {n}" for m, n in sorted(used.items(), key=lambda kv: (-kv[1], kv[0]))))
    p("\n## Top non-Wine modules\n")
    oth = {}
    for r in rows:
        for k, v in r["modules"].items():
            if not k.startswith("wine:"):
                oth[k] = oth.get(k, 0) + v / len(rows)
    p("| module | mean CPU share |")
    p("|---|---|")
    for m, v in sorted(oth.items(), key=lambda kv: -kv[1])[:25]:
        p(f"| {m} | {100 * v:.2f} % |")
    text = "\n".join(lines)
    print(text)
    if md:
        open(md, "w").write(text + "\n")
    if js:
        json.dump({"wine_cpu_share": share, "workloads": rows, "wine_modules_cpu": agg, "wine_modules_used": used},
                  open(js, "w"), indent=1)


NM = os.path.expanduser("~/.vmmate/toolchains/llvm-mingw-20261006/bin/aarch64-w64-mingw32-nm")
_SYMS = {}


def pdb_symbols(pdb):
    """(image base, sorted [(va, name)]) from a PDB's procedure records (S_GPROC32/S_LPROC32) and the section
    table of the DLL beside it (same name): MSVC-style links (the ARM64EC face) keep no COFF symbols."""
    import struct  # noqa: PLC0415
    tools = os.path.dirname(NM)
    dll = pdb[:-4] + ".dll"
    with open(dll, "rb") as f:
        h = f.read(4096)
    pe = struct.unpack_from("<I", h, 0x3c)[0]
    nsec = struct.unpack_from("<H", h, pe + 6)[0]
    opt = struct.unpack_from("<H", h, pe + 20)[0]
    magic = struct.unpack_from("<H", h, pe + 24)[0]
    base = struct.unpack_from("<Q", h, pe + 48)[0] if magic == 0x20b else struct.unpack_from("<I", h, pe + 52)[0]
    sec = [struct.unpack_from("<I", h, pe + 24 + opt + 40 * i + 12)[0] for i in range(nsec)]
    out = subprocess.run([os.path.join(tools, "llvm-pdbutil"), "dump", "--symbols", pdb], capture_output=True,
                         text=True, timeout=120).stdout
    syms, name = [], None
    for ln in out.splitlines():
        m = re.search(r"S_[GL]PROC32\S* \[size = \d+\] `(.*)`", ln)
        if m:
            name = m.group(1)
            continue
        m = re.search(r"addr = (\d{4}):(\d+)", ln)
        if name and m:
            si, off = int(m.group(1)), int(m.group(2))
            if 0 < si <= len(sec):
                syms.append((base + sec[si - 1] + off, name))
            name = None
    syms.sort()
    return base, syms


def pe_symbols(path):
    """(image base, sorted [(va, name)]) of a PE file: Wine's PE builds keep their COFF symbols; a .pdb names
    the symbols of the DLL beside it (pdb_symbols)."""
    if path in _SYMS:
        return _SYMS[path]
    res = (0, [])
    if path.endswith(".pdb"):
        try:
            res = pdb_symbols(path)
        except (OSError, subprocess.SubprocessError, ValueError) as e:
            print(f"pdb symbols {path}: {e}", file=sys.stderr)
        _SYMS[path] = res
        return res
    try:
        import struct  # noqa: PLC0415
        with open(path, "rb") as f:
            h = f.read(4096)
        pe = struct.unpack_from("<I", h, 0x3c)[0]
        magic = struct.unpack_from("<H", h, pe + 24)[0]
        base = struct.unpack_from("<Q", h, pe + 24 + 24)[0] if magic == 0x20b else struct.unpack_from("<I", h, pe + 24 + 28)[0]
        out = subprocess.run([NM, "-C", path], capture_output=True, text=True, timeout=60).stdout
        syms = []
        for ln in out.splitlines():
            parts = ln.split()
            if len(parts) >= 3 and parts[1] in "tT":
                syms.append((int(parts[0], 16), " ".join(parts[2:]).lstrip("#")))
        syms.sort()
        res = (base, syms)
    except (OSError, subprocess.SubprocessError, struct.error, ValueError):
        pass
    _SYMS[path] = res
    return res


_LAST_OWN = 1


def wine_pe_funcs(d, module, pe=None):
    """{function: self samples} of one PE module (Wine's aarch64 one, or ours with `pe`: a symbolised build
    of the file the environment mapped) in a workload's captures."""
    import bisect  # noqa: PLC0415
    out = {}
    for f in sorted(os.listdir(d)):
        if not f.startswith("sample-"):
            continue
        _, pid, n = f[:-4].split("-")
        ranges = vmmap_ranges(os.path.join(d, f"vmmap-{pid}-{n}.txt"))
        if module.endswith(".so") or module in ("wineserver",):
            orig = classify

            def tap_so(chain, rng, _o=orig):
                k = _o(chain, rng)
                if k == ("wine", module):
                    for fr in reversed(chain):
                        if (fr[1] or "").lower() == module:
                            nm = (fr[0] or "?").split("(")[0].strip()
                            out[nm] = out.get(nm, 0) + 1
                            break
                return k
            globals()["classify"] = tap_so
            try:
                parse_sample(os.path.join(d, f), ranges)
            finally:
                globals()["classify"] = orig
            continue
        bases = {}
        for st, _e, _t, fl, _p in ranges:
            if fl and os.path.basename(fl).lower() == module:
                bases[fl] = min(bases.get(fl, st), st)
        if not bases:
            continue
        fl, rbase = next(iter(bases.items()))
        eng = os.path.join(WINE_LIB, "aarch64-windows", module)
        ibase, syms = pe_symbols(pe or (eng if os.path.exists(eng) else fl))
        if not syms:
            continue
        keys = [s[0] for s in syms]
        orig = classify

        def tap(chain, rng, _o=orig):
            k = _o(chain, rng)
            if k and k[1] == module:
                # the deepest frame inside the module
                for fr in reversed(chain):
                    if fr[2] is not None:
                        r = region(fr[2], rng)
                        if r and r[3] and os.path.basename(r[3]).lower() == module:
                            va = fr[2] - rbase + ibase
                            i = bisect.bisect_right(keys, va) - 1
                            nm = syms[i][1] if i >= 0 else "?"
                            out[nm] = out.get(nm, 0) + _LAST_OWN
                            break
            return k
        globals()["classify"] = tap
        try:
            # self samples per function (the deepest frame in the module)
            parse_sample(os.path.join(d, f), ranges)
        finally:
            globals()["classify"] = orig
    return out


def cmd_detail(argv):
    """Per workload: owner split and its top modules (--funcs MOD: hot functions of a Wine PE module)."""
    funcs = pe = None
    if "--funcs" in argv:
        i = argv.index("--funcs")
        funcs = argv[i + 1].lower()
        argv = argv[:i] + argv[i + 2:]
    if "--pe" in argv:
        i = argv.index("--pe")
        pe = argv[i + 1]
        argv = argv[:i] + argv[i + 2:]
    for d in workload_dirs(argv):
        if funcs:
            fs = wine_pe_funcs(d, funcs, pe)
            tot = sum(fs.values()) or 1
            print(f"## {os.path.basename(d)} {funcs}: {tot} self samples")
            for k, v in sorted(fs.items(), key=lambda kv: -kv[1])[:25]:
                print(f"   {v:6} {100 * v / tot:5.1f} %  {k}")
            continue
        r = analyse(d)
        print(f"## {r['id']}: {r['samples_on_cpu']} on-CPU samples, guest-profile samples {r['guest_profile_samples']}, "
              + ", ".join(f"{k} {100 * v:.1f} %" for k, v in sorted(r["owners"].items(), key=lambda kv: -kv[1])))
        for k, v in sorted(r["modules"].items(), key=lambda kv: -kv[1])[:18]:
            print(f"   {k:<60} {100 * v:5.1f} %")


# ------------------------------------------------------------------ loc
SRC_EXT = (".c", ".h", ".idl", ".y", ".l", ".m", ".S", ".rc", ".in")


def count_lines(d, skip_tests=True):
    n = 0
    for root, dirs, files in os.walk(d):
        if skip_tests:
            dirs[:] = [x for x in dirs if x != "tests"]
        for f in files:
            if f.endswith(SRC_EXT[:7]):
                try:
                    with open(os.path.join(root, f), "rb") as fh:
                        n += fh.read().count(b"\n")
                except OSError:
                    pass
    return n


def cmd_loc(argv):
    src, out = DEFAULT_SRC, None
    i = 0
    while i < len(argv):
        if argv[i] == "--src":
            src = argv[i + 1]
        elif argv[i] == "--out":
            out = argv[i + 1]
        i += 2
    res = {}
    for top in ("dlls", "programs"):
        for m in sorted(os.listdir(os.path.join(src, top))):
            d = os.path.join(src, top, m)
            if not os.path.isdir(d):
                continue
            total = count_lines(d)
            unix = count_lines(os.path.join(d, "unix")) if os.path.isdir(os.path.join(d, "unix")) else 0
            tests = count_lines(os.path.join(d, "tests"), skip_tests=False) if os.path.isdir(os.path.join(d, "tests")) else 0
            res[m] = {"top": top, "loc": total, "unix_loc": unix, "test_loc": tests}
    for m in ("server", "loader", "libs"):
        d = os.path.join(src, m)
        if os.path.isdir(d):
            res[m] = {"top": m, "loc": count_lines(d), "unix_loc": count_lines(d), "test_loc": 0}
    total = sum(v["loc"] for v in res.values())
    print(f"{len(res)} modules, {total} lines (tests excluded)")
    for m, v in sorted(res.items(), key=lambda kv: -kv[1]["loc"])[:40]:
        print(f"  {m:<20} {v['loc']:>8}  unix {v['unix_loc']:>7}  tests {v['test_loc']:>7}")
    if out:
        json.dump(res, open(out, "w"), indent=1, sort_keys=True)


# ------------------------------------------------------------------ selftest
def selftest():
    ok = True

    def check(c, what):
        nonlocal ok
        if not c:
            ok = False
            print("FAIL", what)
    check(owner_of_binary("ntdll.so", "NtWaitForMultipleObjects") == ("wine", "ntdll.so"), "wine unix")
    check(owner_of_binary("ntdll.so", "_RNvNtCsVCW2mhn1CK_9vmmate_nt6relief4main")[0] == "ours", "rust in ntdll")
    check(owner_of_binary("ntdll.so", "vmm_idle_leave") == ("wine", "ntdll.so"), "C patch counts as wine")
    check(owner_of_binary("xtajit.so", "x")[0] == "ours", "emulator")
    check(owner_of_binary("libgnutls.30.dylib", "x")[0] == "third", "third")
    check(owner_of_binary("CoreFoundation", "x")[0] == "apple", "apple")
    check(owner_of_file("/Users/x/.vmmate/prefixes/e/drive_c/Program Files/App/app.exe")[0] == "app", "app file")
    check(owner_of_file(WINE_LIB + "/aarch64-windows/user32.dll") == ("wine", "user32.dll"), "engine pe")
    check(owner_of_file(WINE_LIB + "/aarch64-windows/winemagic.drv")[0] == "ours", "winemagic")
    rng = [(0x1000, 0x2000, "mapped file", "/p/drive_c/x/app.exe", "r-x/rwx")]
    chain = [("start", "dyld", 1), ("foo", "libsystem_kernel.dylib", 2)]
    check(classify([("a", None, 0x1500), ("__ulock_wait2", "libsystem_kernel.dylib", 3)], rng) is None, "blocked")
    check(classify([("a", "<unknown binary>", 0x1500), ("write", "libsystem_kernel.dylib", 3)], rng)[0] == "app",
          "syscall charged to caller")
    check(classify(chain, rng) == ("apple", "libSystem"), "syscall from dyld")
    check(selftest_preflight(), "preflight")
    print("selftest", "ok" if ok else "FAILED")
    return 0 if ok else 1


def selftest_preflight():
    """preflight on a fixture controller without its i686 helper: exit 3 with the harness_error line, or with
    COMPAT_ALLOW_PARTIAL=faudio (=1 refused) and only a vmmate_faudio_* file missing the check (partial) and the run
    meta's controller_dlls."""
    import contextlib
    import io
    import tempfile
    import compat  # noqa: PLC0415
    with tempfile.TemporaryDirectory() as d:
        vmm = os.path.join(d, "target", "release", "vmmate")
        os.makedirs(os.path.dirname(vmm))
        open(vmm, "w").write("controller")
        for _, _, _, triple, lst in compat.HELPERS:
            os.makedirs(os.path.join(d, "target", triple, "release"))
            for f in compat.shipped_lists()[lst]:
                if triple != compat.X86 or f != "vmmate-helper.exe":
                    open(os.path.join(d, "target", triple, "release", f), "w").write(f)
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                preflight(vmm, {})
            return False
        except SystemExit as e:
            if e.code != 3 or "harness_error: controller incomplete (i686-pc-windows-gnu helper" not in out.getvalue():
                return False
        for v in ("1", "faudio"):  # =1 is no class; faudio does not cover a missing helper
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    preflight(vmm, {"COMPAT_ALLOW_PARTIAL": v})
                return False
            except SystemExit as e:
                if e.code != 3:
                    return False
        x86 = os.path.join(d, "target", compat.X86, "release")
        open(os.path.join(x86, "vmmate-helper.exe"), "w").write("helper")
        os.remove(os.path.join(x86, "vmmate_faudio_x86.dll"))
        with contextlib.redirect_stderr(io.StringIO()):
            c = preflight(vmm, {"COMPAT_ALLOW_PARTIAL": "faudio"})
        if c.get("missing") != [f"{compat.X86}/vmmate_faudio_x86.dll"]:
            return False
        write_meta(d, vmm, c)
        meta = json.load(open(os.path.join(d, "meta.json")))
        return bool(c.get("partial") and meta["controller"] == vmm and meta["controller_dlls"]["missing"] == c["missing"]
                    and f"{compat.X64}/vmmate_d3d.dll" in meta["controller_dlls"]["dll_sha256_12"])


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[:1] == ["--selftest"]:
        sys.exit(selftest())
    cmd = {"run": cmd_run, "report": cmd_report, "detail": cmd_detail, "loc": cmd_loc}.get(a[0] if a else "")
    if not cmd:
        print(__doc__)
        sys.exit(2)
    cmd(a[1:])
