#!/usr/bin/env python3 -I
"""Hotspot census: where CPU time, wall time and memory go, vmmate vs CrossOver (docs/perf/hotspots.md).

  scripts/hotspots.py run [--engines vmm5,census,crossover] [--workloads w1,w2] [--runs N] [--sample] [--tag T]
                         [--allow-desktop]   (needed for the crossover engine: real Mac windows)
  scripts/hotspots.py report <data-dir> [...]       # aggregate tables (markdown on stdout)
  scripts/hotspots.py sample-report <data-dir>      # attribute `sample` captures to components

Engines (`--engines`):
  vmm7         reference engine ~/.vmmate/engines/wine-cx26.3-vmm7 (timings; vmm6 = previous reference)
  census       wine-cx26.3-vmm5-census: vmm5 + a census-instrumented ntdll.so and wineserver (attribution);
               private research build, never shipped (docs/perf/tools/census-instrument.patch)
  census-arm   the census engine with a native arm64 wineserver (docs/perf/tools/build-arm64-server.sh)
  crossover    CrossOver 26.3, comparison only: throwaway clones of the `vmmbase` bottle (never one of the user's own bottles)
  Any other name is taken as ~/.vmmate/engines/<name>/Wine.app.

Workloads (`--workloads`, default all): GUI start cold + warm, steady idle and interactive UI for
  notepad (builtin), fixture (vmmate-fixture.exe), notepadpp, winmerge (start only), firefox, vscodium; CLI: pwsh (.NET),
  pwsh-files (.NET + directory walk), git-status (repo of ~1500 files), git-add (add -A of that repo, a fresh one
  per execution: 1,500 new objects), 7z-extract (2000 files; -quiet: no console
  output; -list: one console line per file and no timed progress, a fixed console load);
  games (vmmate only, frames from the frame file): woof (D3D11), supertux and brogue (SDL2 -> D3D9 -> wined3d).

Measured per phase (start = launch -> settled, idle = 10 s once settled, ui = the scripted input):
  window_s, cpu_to_window_s (controller `status`), and for every process of the environment from
  libproc (no root): CPU user/sys, faults, pageins, COW faults, Mach messages, Mach and Unix syscalls,
  context switches, instructions, cycles, phys_footprint; on census engines also the in-process census
  (every NT/win32u syscall: count and wall time, user-mode callbacks, wineserver round trips by
  request type; wineserver: handler time by request type and client, kevent wait vs busy, msync pump).
  `--sample` adds macOS `sample` captures (8 s, 1 ms) of the busiest processes and the wineserver
  during idle/ui/game windows (no lldb, no spindump, no root).
Raw data: docs/perf/data/<tag>/<engine>/<workload>/run<N>/ (phase JSON, census TSVs, samples).
Every phase records the 1-minute load average (other agents run in parallel; runs are interleaved).
"""
import ctypes
import ctypes.util
import json
import os
import re
import statistics
import subprocess
import sys
import threading
import time
import zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import compat  # noqa: E402
import guestio  # noqa: E402

HOME = os.path.expanduser("~/.vmmate")
DATA = os.path.join(ROOT, "docs/perf/data")
FIX = os.path.join(ROOT, "target/x86_64-pc-windows-gnu/release/vmmate-fixture.exe")
BASE = {"openwine": os.environ.get("VMMATE_BASE", "win64-ref1-full"), "crossover": "vmmbase"}
# Per-engine steady bases (base_refresh twice on that engine path, so the 0020 font snapshot and the
# 0023 time zone record are valid there; an engine at another path invalidates them).
ENGINE_BASE = {"census": "hs-census2", "census-arm": "hs-census-arm2"}
# more as "engine=base,engine=base" (A/B copies of an engine at other paths)
ENGINE_BASE.update(dict(p.split("=", 1) for p in os.environ.get("VMMATE_ENGINE_BASES", "").split(",") if "=" in p))
ENGINES = {
    "ref1": "wine-arm64x-wow-ref1",
    "dev": "wine-arm64x-wow-dev",
    "vmm5": "wine-cx26.3-vmm5",
    "vmm6": "wine-cx26.3-vmm6",
    "vmm7": "wine-cx26.3-vmm7",
    "census": "wine-cx26.3-vmm5-census",
    "census-arm": "wine-cx26.3-vmm5-census-arm",
}
CENSUS_ENGINES = {"census", "census-arm"}
# more census-instrumented engines (lane copies), as "name,name"
CENSUS_ENGINES.update(e for e in os.environ.get("VMMATE_CENSUS_ENGINES", "").split(",") if e)
IDLE_S = 10
SAMPLE_S = 8
CENSUS_CPU = False

# ---------------------------------------------------------------- libproc (no root needed for own processes)

_lp = ctypes.CDLL("/usr/lib/libproc.dylib")
_libc = ctypes.CDLL(ctypes.util.find_library("c"))


class TaskInfo(ctypes.Structure):
    _fields_ = [(n, ctypes.c_uint64) for n in ("virtual_size", "resident_size", "total_user", "total_system",
                                                "threads_user", "threads_system")] + \
               [(n, ctypes.c_int32) for n in ("policy", "faults", "pageins", "cow_faults", "messages_sent",
                                               "messages_received", "syscalls_mach", "syscalls_unix", "csw",
                                               "threadnum", "numrunning", "priority")]


class RusageV4(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(n, ctypes.c_uint64) for n in (
        "user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups", "pageins", "wired_size", "resident_size",
        "phys_footprint", "proc_start_abstime", "proc_exit_abstime", "child_user_time", "child_system_time",
        "child_pkg_idle_wkups", "child_interrupt_wkups", "child_pageins", "child_elapsed_abstime",
        "diskio_bytesread", "diskio_byteswritten", "qos_default", "qos_maintenance", "qos_background",
        "qos_utility", "qos_legacy", "qos_user_initiated", "qos_user_interactive", "billed_system_time",
        "serviced_system_time", "logical_writes", "lifetime_max_phys_footprint", "instructions", "cycles",
        "billed_energy", "serviced_energy", "interval_max_phys_footprint", "runnable_time")]


class _Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


_tb = _Timebase()
_libc.mach_timebase_info(ctypes.byref(_tb))


def abs_ns(t):
    return t * _tb.numer // _tb.denom


def user_pids():
    n = _lp.proc_listpids(4, os.getuid(), None, 0)  # PROC_UID_ONLY
    buf = (ctypes.c_int * (n // 4 + 64))()
    n = _lp.proc_listpids(4, os.getuid(), buf, ctypes.sizeof(buf))
    return [p for p in buf[: n // 4] if p > 0]


def pid_cwd(pid):
    buf = ctypes.create_string_buffer(2352)  # struct proc_vnodepathinfo
    if _lp.proc_pidinfo(pid, 9, 0, buf, 2352) <= 0:
        return None
    return buf.raw[152:152 + 1024].split(b"\0", 1)[0].decode(errors="replace")


def pid_path(pid):
    buf = ctypes.create_string_buffer(4096)
    return buf.value.decode(errors="replace") if _lp.proc_pidpath(pid, buf, 4096) > 0 else None


def pid_args(pid):
    """argv via sysctl KERN_PROCARGS2."""
    mib = (ctypes.c_int * 3)(1, 49, pid)
    size = ctypes.c_size_t(65536)
    buf = ctypes.create_string_buffer(65536)
    if _libc.sysctl(mib, 3, buf, ctypes.byref(size), None, 0) != 0:
        return []
    raw = buf.raw[: size.value]
    argc = int.from_bytes(raw[:4], "little")
    rest = raw[4:]
    path_end = rest.find(b"\0")
    if path_end < 0:
        return []
    pos = path_end
    while pos < len(rest) and rest[pos] == 0:  # the exec path's NUL padding
        pos += 1
    # argc strings, empty ones included (a pre-started loader's are padded with empty ones,
    # engine patch 0045), then the environment
    parts = rest[pos:].split(b"\0")[:argc]
    return [p.decode(errors="replace") for p in parts if p]


def pid_task(pid):
    ti = TaskInfo()
    if _lp.proc_pidinfo(pid, 4, 0, ctypes.byref(ti), ctypes.sizeof(ti)) != ctypes.sizeof(ti):
        return None
    ru = RusageV4()
    ok = _lp.proc_pid_rusage(pid, 4, ctypes.byref(ru)) == 0
    d = {k: getattr(ti, k) for k, _ in TaskInfo._fields_ if k not in ("policy", "priority", "numrunning")}
    d["cpu_ns"] = abs_ns(ti.total_user + ti.total_system)
    d["user_ns"], d["sys_ns"] = abs_ns(ti.total_user), abs_ns(ti.total_system)
    if ok:
        for k in ("instructions", "cycles", "phys_footprint", "pkg_idle_wkups", "interrupt_wkups",
                  "diskio_bytesread", "diskio_byteswritten", "runnable_time", "billed_energy"):
            d[k] = getattr(ru, k)
        d["runnable_ns"] = abs_ns(ru.runnable_time)
    return d


def env_procs(env_dir):
    """pid -> facts for every process of an environment: cwd inside the prefix, or the prefix's
    wineserver (its cwd is <tmp>/.wine-<uid>/server-<dev>-<ino> of the prefix)."""
    real = os.path.realpath(env_dir)
    st = os.stat(real)
    sdir = f"server-{st.st_dev:x}-{st.st_ino:x}"
    me = os.getpid()
    out = {}
    for pid in user_pids():
        if pid == me:
            continue
        cwd = pid_cwd(pid)
        if not cwd:
            continue
        if not (cwd == real or cwd.startswith(real + "/") or os.path.basename(cwd) == sdir):
            continue
        path = pid_path(pid) or "?"
        args = pid_args(pid)
        t = pid_task(pid)
        if t is None:
            continue
        name = os.path.basename(path)
        if name not in ("wineserver",) and args:
            a0 = args[0].replace("\\", "/")
            name = os.path.basename(a0) or name
        t.update(pid=pid, exe=path, name=name, arch=arch_of(path))
        out[pid] = t
    return out


_arch_cache = {}


def arch_of(path):
    if path not in _arch_cache:
        try:
            r = subprocess.run(["lipo", "-archs", path], capture_output=True, text=True, timeout=5).stdout.strip()
        except Exception:  # noqa: BLE001
            r = "?"
        _arch_cache[path] = r
    return _arch_cache[path]


COUNTERS = ("cpu_ns", "user_ns", "sys_ns", "faults", "pageins", "cow_faults", "messages_sent", "messages_received",
            "syscalls_mach", "syscalls_unix", "csw", "instructions", "cycles", "pkg_idle_wkups", "interrupt_wkups",
            "runnable_ns", "diskio_bytesread", "diskio_byteswritten")


def delta(a, b):
    """Per-process counter deltas from snapshot a to b (processes born in between count from 0)."""
    out = {}
    for pid, q in b.items():
        p = a.get(pid)
        if p and p.get("exe") != q.get("exe"):
            p = None
        d = {k: q.get(k, 0) - (p.get(k, 0) if p else 0) for k in COUNTERS}
        d.update(name=q["name"], arch=q["arch"], phys_footprint=q.get("phys_footprint"), threads=q.get("threadnum"))
        out[str(pid)] = d
    gone = [str(pid) for pid in a if pid not in b]
    return {"procs": out, "exited": gone}


def load():
    return round(os.getloadavg()[0], 2)


# ---------------------------------------------------------------- census files

# The environment's census/, .vmmate-reqlog/ and .vmmate-regfast-stats are written by guest
# processes: every access goes through scripts/guestio.py (no link or FIFO followed, reads capped).
GUEST_FILE_CAP = 64 << 20


def census_copy(env_dir, dest):
    census = guestio.GuestDir(env_dir, ("census",))
    names = [f for f in guestio.GuestDir(env_dir).listdir("census") if f.endswith(".tsv")]
    if not names:
        return 0
    os.makedirs(dest, exist_ok=True)
    return sum(1 for f in names if census.copy_out(f, os.path.join(dest, f), GUEST_FILE_CAP))


def regfast_totals(env_dir, dest):
    """Patch 0040 counters of every process of a phase (one `regfast-stats` line per process at
    its exit): registry reads the mirror served and registry requests sent to the server."""
    raw = guestio.GuestDir(env_dir).read_bytes(".vmmate-regfast-stats", GUEST_FILE_CAP)
    if not raw:
        return None
    text = raw.decode(errors="replace")
    with open(dest, "wb") as f:
        f.write(raw)
    tot = {"procs": 0, "served": 0, "missed": 0}
    for ln in text.splitlines():
        m = re.search(r"served=([\d,]+) missed=([\d,]+) sent (.*)", ln)
        if not m:
            continue
        tot["procs"] += 1
        tot["served"] += sum(map(int, m.group(1).split(",")))
        tot["missed"] += sum(map(int, m.group(2).split(",")))
        # reg-v1 (docs/designs/registry.md): opens and closes answered in the process, misses, adoptions
        lo = re.search(r" local=(\d+),(\d+) missed_local=(\d+),(\d+) adopted=(\d+)", ln)
        if lo:
            for k, v in zip(("local_opens", "local_closes", "local_open_missed", "local_close_missed",
                             "local_adopted"), lo.groups()):
                tot[k] = tot.get(k, 0) + int(v)
        sent, _, native = m.group(3).split(" local=")[0].partition(" native=")
        for k, v in re.findall(r"(\w+)=(\d+)", sent):
            tot["sent_" + k] = tot.get("sent_" + k, 0) + int(v)
        if native:
            # patch 0041: requests the native vmmate-server served over the rings
            n = re.match(r"(\d+) ring=(\d+),(\d+),(\d+),(\d+)(.*)", native)
            if n:
                for k, v in zip(("native", "ring_calls", "ring_parts", "ring_spun", "ring_slept"), n.groups()[:5]):
                    tot[k] = tot.get(k, 0) + int(v)
                for k, v in re.findall(r"(\w+)=(\d+)", n.group(6)):
                    tot["native_" + k] = tot.get("native_" + k, 0) + int(v)
    tot["sent_registry"] = sum(v for k, v in tot.items() if k.startswith("sent_") and k != "sent_registry")
    return tot


def census_clear(env_dir):
    census = guestio.GuestDir(env_dir, ("census",))
    for f in guestio.GuestDir(env_dir).listdir("census"):
        if f.endswith(".tsv") or f.endswith(".tmp"):
            census.remove(f)


def parse_census_dir(d):
    """{'clients': {pid: {...}}, 'servers': {pid: {...}}} from one census snapshot."""
    out = {"clients": {}, "servers": {}}
    for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        if not f.endswith(".tsv"):
            continue
        rec = {"sys": {}, "user": {}, "req": {}}
        for line in open(os.path.join(d, f), errors="replace"):
            p = line.rstrip("\n").split("\t")
            k = p[0]
            if k == "proc":
                rec.update(pid=int(p[1]), ppid=int(p[2]), name=p[3])
            elif k == "server":
                rec.update(pid=int(p[1]), final=int(p[2]), name="wineserver")
            elif k == "clock":
                rec["clock"] = [int(x) for x in p[1:]]
            elif k == "rusage":
                rec["rusage"] = [int(x) for x in p[1:]]
            elif k == "events":
                rec["events"] = [int(x) for x in p[1:]]
            elif k == "vm":
                rec["vm"] = [int(x) for x in p[1:]]
            elif k == "final":
                rec["final"] = int(p[1])
            elif k == "sys":
                rec["sys"][p[3]] = [int(x) for x in p[4:9]]
            elif k == "user":
                rec["user"][p[2]] = [int(x) for x in p[3:8]]
            elif k == "req" and f.startswith("c-"):
                rec["req"][p[1]] = [int(p[2]), int(p[3])]
            elif k == "req":
                rec["req"][p[2]] = [int(p[3]), int(p[4]), int(p[5])]
            elif k == "loop":
                rec["loop"] = [int(x) for x in p[1:]]
            elif k == "msync":
                rec.setdefault("msync", {})[p[1]] = [int(p[2]), int(p[3])]
            elif k == "pid":
                rec.setdefault("pids", {})[p[1]] = [int(p[2]), int(p[3])]
        if "pid" not in rec:
            continue
        (out["servers"] if f.startswith("s-") else out["clients"])[str(rec["pid"])] = rec
    return out


def census_delta(a, b):
    """Subtract cumulative census tables (snapshot a -> b, same processes)."""
    def sub_tab(x, y):
        out = {}
        for k, v in y.items():
            w = x.get(k)
            d = [vi - (w[i] if w else 0) for i, vi in enumerate(v)]
            if any(d[:1]):
                out[k] = d
        return out
    out = {"clients": {}, "servers": {}}
    for kind in ("clients", "servers"):
        for pid, rb in b[kind].items():
            ra = a[kind].get(pid, {})
            r = {k: rb[k] for k in ("pid", "name", "ppid") if k in rb}
            for tab in ("sys", "user", "req", "msync", "pids"):
                if tab in rb:
                    r[tab] = sub_tab(ra.get(tab, {}), rb[tab])
            for vec in ("rusage", "events", "loop"):
                if vec in rb:
                    va = ra.get(vec)
                    r[vec] = [x - (va[i] if va else 0) for i, x in enumerate(rb[vec])]
            if "vm" in rb:
                r["vm"] = rb["vm"]
            out[kind][pid] = r
    return out


# ---------------------------------------------------------------- sample captures

def start_samples(pids, dest, secs=SAMPLE_S):
    """macOS `sample` (1 ms) of each pid in the background; returns the Popen list."""
    os.makedirs(dest, exist_ok=True)
    procs = []
    for pid, name in pids:
        out = os.path.join(dest, f"sample-{pid}-{re.sub(r'[^A-Za-z0-9_.+-]', '_', name)[:40]}.txt")
        vm = os.path.join(dest, f"vmmap-{pid}.txt")
        # module ranges first (PE images are file mappings): attributes unknown frames to DLLs
        with open(vm, "w") as f:
            subprocess.run(["vmmap", "-wide", "-interleaved", str(pid)], stdout=f, stderr=subprocess.DEVNULL, timeout=60)
        procs.append(subprocess.Popen(["sample", str(pid), str(secs), "1", "-mayDie", "-file", out],
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
    return procs


class StartSampler(threading.Thread):
    """Attach `sample` to the first process of the environment whose name matches, as soon as it
    appears (polled every 5 ms; attach takes ~0.1-0.3 s, so the first moments are missed), for a
    start-up profile; vmmap is taken after the sample (module layout is fixed by then)."""

    def __init__(self, env_dir, pattern, dest, secs=4):
        super().__init__(daemon=True)
        self.env_dir, self.rx, self.dest, self.secs = env_dir, re.compile(pattern, re.I), dest, secs
        self.found = None
        self._stop = threading.Event()

    def run(self):
        os.makedirs(self.dest, exist_ok=True)
        t0 = time.monotonic()
        while not self._stop.is_set() and time.monotonic() - t0 < 60:
            try:
                procs = env_procs(self.env_dir)
            except Exception:  # noqa: BLE001
                procs = {}
            hit = [(p, v) for p, v in procs.items() if self.rx.search(v["name"])]
            if hit:
                pid, v = hit[0]
                self.found = (pid, round(time.monotonic() - t0, 3))
                out = os.path.join(self.dest, f"sample-{pid}-{re.sub(r'[^A-Za-z0-9_.+-]', '_', v['name'])[:40]}.txt")
                subprocess.run(["sample", str(pid), str(self.secs), "1", "-mayDie", "-file", out],
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                with open(os.path.join(self.dest, f"vmmap-{pid}.txt"), "w") as f:
                    subprocess.run(["vmmap", "-wide", "-interleaved", str(pid)], stdout=f, stderr=subprocess.DEVNULL,
                                   timeout=60)
                return
            time.sleep(0.005)

    def stop(self):
        self._stop.set()


def pick_sample_pids(snap0, snap1, n=2):
    d = delta(snap0, snap1)["procs"]
    busy = sorted(d.items(), key=lambda kv: -kv[1]["cpu_ns"])
    pids = [(int(p), v["name"]) for p, v in busy if v["name"] != "wineserver"][:n]
    pids += [(int(p), "wineserver") for p, v in d.items() if v["name"] == "wineserver"]
    return pids


# ---------------------------------------------------------------- one GUI measurement

GUI = {
    "notepad": {"id": "notepad", "exe": "C:\\windows\\system32\\notepad.exe", "window": "Notepad", "ui": "edit"},
    "fixture": {"id": "fixture", "local": FIX, "window": "vmmate fixture", "ui": None},
    "notepadpp": {"id": "notepadpp", "manifest": True, "window": "Notepad\\+\\+", "ui": "scintilla"},
    "winmerge": {"id": "winmerge", "manifest": True, "window": "WinMerge", "ui": None},
    "firefox": {"id": "firefox", "manifest": True, "window": "Firefox|Mozilla", "ui": None},
    "vscodium": {"id": "vscodium", "manifest": True, "window": "VSCodium|Welcome", "ui": None},
}
GAMES = {"woof", "supertux", "brogue"}
CLI = {"pwsh", "pwsh-files", "git-status", "git-add", "7z-extract", "7z-extract-quiet", "7z-extract-list", "primbench"}

UI_TEXT = "The quick brown fox jumps over the lazy dog 0123456789.\n"


def snap(env_dir):
    return {"t": time.monotonic(), "load": load(), "procs": env_procs(env_dir)}


# the windows tool's last error (a run that never lists windows reports why, not just "no window")
WINDOWS_ERROR = {}


def wait_window(s, eid, pat, t0, timeout):
    WINDOWS_ERROR.pop(eid, None)
    while time.monotonic() - t0 < timeout:
        ok, w, _ = s.call("windows", env=eid)
        if not ok:
            WINDOWS_ERROR[eid] = json.dumps(w)[:300]
            # K5.7: a controller without its Windows helper (one built in a worktree) never lists any
            # window; K5.5/K5.6's Firefox/VSCodium runs timed out on this as "no window"
            if (w.get("error") or {}).get("kind") == "helper_failed":
                return None
        cand = [x for x in (w.get("windows", []) if ok else []) if x.get("title") and pat.search(x["title"])
                and x.get("visible", True)]
        if cand:
            return max(cand, key=lambda x: (x["rect"][2] - x["rect"][0]) * (x["rect"][3] - x["rect"][1]) if x.get("rect") else 0)
        time.sleep(0.05)
    return None


def ui_target(s, eid, win, kind):
    if kind is None:
        return None
    ok, c, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
    ctls = c.get("controls", []) if ok else []
    want = {"edit": "edit", "scintilla": "scintilla"}[kind]
    hit = [x for x in ctls if want in (x.get("class") or "").lower()]
    return hit[0]["hwnd"] if hit else win["hwnd"]


def reqlog_mark(env_dir, what):
    """Append a marker line to every request log (patch 0050) of the environment."""
    reqlog = guestio.GuestDir(env_dir, (REQLOG,))
    for f in guestio.GuestDir(env_dir).listdir(REQLOG):
        reqlog.append(f, f"---- {what}\n")


REQLOG = ".vmmate-reqlog"
NTSTATS = ".vmmate-ntstats"


def reqlog_collect(env_dir, dest):
    """The request logs copied into `dest` (regular files only, capped) and removed."""
    g = guestio.GuestDir(env_dir)
    if g.is_dir(REQLOG):
        g.copy_tree_out(REQLOG, dest, limit=4 << 30)
        g.remove(REQLOG)


def selftest():
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        env = os.path.join(tmp, "env")
        os.makedirs(os.path.join(env, "census"))
        host = os.path.join(tmp, "host")
        os.makedirs(host)
        secret = os.path.join(host, "secret.tsv")
        open(secret, "w").write("host")
        open(os.path.join(env, "census", "1.tsv"), "w").write("a\tb\n")
        os.symlink(secret, os.path.join(env, "census", "2.tsv"))
        os.mkfifo(os.path.join(env, "census", "3.tsv"))
        out = os.path.join(tmp, "out")
        assert census_copy(env, out) == 1 and os.listdir(out) == ["1.tsv"], "links and FIFOs are not copied"
        census_clear(env)
        assert os.listdir(os.path.join(env, "census")) == [] and open(secret).read() == "host"
        # a symlinked census folder: nothing read or removed through it
        os.rmdir(os.path.join(env, "census"))
        os.symlink(host, os.path.join(env, "census"))
        assert census_copy(env, os.path.join(tmp, "out2")) == 0
        census_clear(env)
        assert os.listdir(host) == ["secret.tsv"]
        os.symlink(secret, os.path.join(env, ".vmmate-regfast-stats"))
        assert regfast_totals(env, os.path.join(tmp, "rf")) is None
        os.unlink(os.path.join(env, ".vmmate-regfast-stats"))
        os.mkfifo(os.path.join(env, ".vmmate-regfast-stats"))
        assert regfast_totals(env, os.path.join(tmp, "rf")) is None, "a FIFO is refused without blocking"
        os.unlink(os.path.join(env, ".vmmate-regfast-stats"))
        guestio.GuestDir(env).write(".vmmate-regfast-stats", "regfast-stats: served=1,2 missed=3 sent a=4\n")
        tot = regfast_totals(env, os.path.join(tmp, "rf"))
        assert tot["served"] == 3 and tot["missed"] == 3 and tot["sent_a"] == 4, tot
        # request logs: a linked log is neither appended to nor copied, a linked folder is removed as a link
        rl = os.path.join(env, REQLOG)
        os.makedirs(rl)
        open(os.path.join(rl, "1.log"), "w").write("req\n")
        os.symlink(secret, os.path.join(rl, "2.log"))
        reqlog_mark(env, "UI-START")
        assert open(os.path.join(rl, "1.log")).read() == "req\n---- UI-START\n" and open(secret).read() == "host"
        reqlog_collect(env, os.path.join(tmp, "rq"))
        assert os.listdir(os.path.join(tmp, "rq")) == ["1.log"] and not os.path.lexists(rl)
        os.symlink(host, rl)
        reqlog_mark(env, "UI-TYPED")
        reqlog_collect(env, os.path.join(tmp, "rq2"))
        assert os.listdir(host) == ["secret.tsv"] and open(secret).read() == "host"
    # the crossover engine (real Mac windows) is refused without --allow-desktop, before anything runs
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    try:
        with contextlib.redirect_stderr(io.StringIO()) as err:
            cmd_run(["--engines", "ref1,crossover", "--runs", "1"])
        raise AssertionError("hotspots run --engines ref1,crossover was not refused")
    except SystemExit as x:
        assert x.code == 2 and "refusing" in err.getvalue(), (x.code, err.getvalue())
    print("hotspots selftest ok")
    return 0


def gui_session(s, eng, app, eid, exe, env_dir, out, sample):
    """cold launch -> settle -> idle -> ui -> close/stop; warm launch -> settle -> close/stop."""
    res = {}
    pat = re.compile(app["window"], re.I)
    is_census = eng in CENSUS_ENGINES
    for phase in ("cold", "warm"):
        pd = os.path.join(out, phase)
        os.makedirs(pd, exist_ok=True)
        r = {"load_before": load()}
        # engines with patch 0040 append each process's registry counters here at exit
        guestio.GuestDir(env_dir).write(".vmmate-regfast-stats", b"")
        # VMMATE_HS_REQLOG=1: engines with patch 0050 log every wineserver request per process
        # (<prefix>/.vmmate-reqlog/<pid>.log); "---- UI-START"/"---- UI-TYPED" lines mark the typing phase
        # (a log write per request: wall and CPU times of such runs are not comparable)
        if os.environ.get("VMMATE_HS_REQLOG"):
            guestio.GuestDir(env_dir, (REQLOG,), create=True)
        # VMMATE_HS_NTSTATS=1: vmmate-nt's per-call counters (patch 0059, scripts/nt-stats.py), every call
        # counted; each process writes <pid>-<start>.ntstats at exit, collected into <phase>/ntstats
        if os.environ.get("VMMATE_HS_NTSTATS"):
            guestio.GuestDir(env_dir, (NTSTATS,), create=True).write("count-all", b"")
        base = snap(env_dir)
        ss = None
        if sample and phase == "cold":
            stem = re.escape(exe.replace("\\", "/").split("/")[-1])
            ss = StartSampler(env_dir, "^" + stem + "$", os.path.join(pd, "samples-start"))
            ss.start()
        t0 = time.monotonic()
        ok, lo, _ = s.call("launch", env=eid, exe=exe, args=app.get("args", []), ready_ms=1500, display="headless",
                           d3d11=app.get("d3d11", "wine"))
        r["launch_ok"] = ok
        r["launch_timings_ms"] = lo.get("timings_ms")
        r["launch_window_ms"] = lo.get("window_ms")
        if not ok:
            r["error"] = json.dumps(lo)[:400]
            res[phase] = r
            break
        win = wait_window(s, eid, pat, t0, app.get("ready_s", 60))
        if not win:
            r["error"] = "no window" + (f" (windows tool: {WINDOWS_ERROR[eid]})" if eid in WINDOWS_ERROR else "")
            res[phase] = r
            break
        r["window_s"] = round(time.monotonic() - t0, 3)
        ok, st, _ = s.call("status", env=eid)
        u = ((st.get("status") or [{}])[0]).get("usage") or {}
        r["cpu_to_window_s"] = u.get("cpu_s_since_launch")
        r["cpu_to_window_roles"] = {k: v.get("cpu_s_since_launch") for k, v in (u.get("roles") or {}).items()}
        tail = None
        if sample and phase == "cold":
            # the start-up tail after the first window (where Electron/Firefox spend most CPU)
            a = env_procs(env_dir)
            time.sleep(0.5)
            tail = start_samples(pick_sample_pids(a, env_procs(env_dir), n=3), os.path.join(pd, "samples-tail"))
        r.update(compat.settle(s, eid, t0))
        for p in tail or []:
            p.wait(timeout=60)
        if ss:
            ss.join(30)
            r["start_sample_attach_s"] = ss.found[1] if ss.found else None
        time.sleep(1.6)  # census dumps lag <= 1.5 s
        s_settle = snap(env_dir)
        reqlog_mark(env_dir, "SETTLED")
        r["start"] = delta(base["procs"], s_settle["procs"])
        r["start"]["wall_s"] = round(s_settle["t"] - t0, 3)
        if is_census:
            census_copy(env_dir, os.path.join(pd, "census-settle"))
        if phase == "cold":
            # steady idle
            sm = None
            if sample:
                sm = start_samples(pick_sample_pids(base["procs"], s_settle["procs"]), os.path.join(pd, "samples-idle"))
            ok, st, _ = s.call("status", env=eid, interval_ms=IDLE_S * 1000)
            u = ((st.get("status") or [{}])[0]).get("usage") or {}
            r["idle_cpu_pct"] = u.get("interval_cpu_pct")
            r["idle_footprint_mb"] = round(u.get("footprint_bytes", 0) / 1e6)
            r["idle_footprint_roles_mb"] = {k: round(v["footprint_bytes"] / 1e6) for k, v in (u.get("roles") or {}).items()}
            time.sleep(1.6)
            s_idle = snap(env_dir)
            reqlog_mark(env_dir, "IDLE-END")
            r["idle"] = delta(s_settle["procs"], s_idle["procs"])
            r["idle"]["wall_s"] = round(s_idle["t"] - s_settle["t"], 3)
            r["idle"]["load"] = s_idle["load"]
            if is_census:
                census_copy(env_dir, os.path.join(pd, "census-idle"))
            for p in sm or []:
                p.wait(timeout=60)
            # interactive UI: type with sync (the app processed it), then menu commands
            tgt = ui_target(s, eid, win, app.get("ui"))
            if tgt:
                s_ui0 = snap(env_dir)
                sm = None
                if sample:
                    sm = start_samples([(int(p), v["name"]) for p, v in s_ui0["procs"].items()
                                        if v["name"] != "wineserver" and re.search(app["id"].replace("pp", ""), v["name"], re.I)][:1]
                                       + [(int(p), "wineserver") for p, v in s_ui0["procs"].items() if v["name"] == "wineserver"],
                                       os.path.join(pd, "samples-ui"))
                # (input `sync` never reports idle on builtin Notepad: each call waits its full
                # timeout, so completion is detected by reading the text back instead)
                # One `type` call (the helper posts WM_CHAR/Enter for every character), then the
                # text is read back every 50 ms until complete: each read is a cross-process
                # WM_GETTEXT, so polls are few and counted (ui_polls).
                text = UI_TEXT * 12
                want = len(text) + text.count("\n") - 12  # Enter -> CRLF in an edit control
                t1 = time.monotonic()
                reqlog_mark(env_dir, "UI-START")
                s.call("type", env=eid, hwnd=tgt, text=text)
                polls = 0
                for _ in range(600):
                    time.sleep(0.05)
                    polls += 1
                    ok, gt, _ = s.call("get_text", env=eid, hwnd=tgt)
                    if ok and len(gt.get("text") or "") >= want:
                        break
                r["ui_wall_s"] = round(time.monotonic() - t1, 3)
                reqlog_mark(env_dir, "UI-TYPED")
                r["ui_chars"] = len(text)
                r["ui_polls"] = polls
                time.sleep(1.6)
                s_ui = snap(env_dir)
                r["ui"] = delta(s_ui0["procs"], s_ui["procs"])
                r["ui"]["wall_s"] = round(s_ui["t"] - s_ui0["t"], 3)
                r["ui"]["load"] = s_ui["load"]
                if is_census:
                    census_copy(env_dir, os.path.join(pd, "census-ui"))
                for p in sm or []:
                    p.wait(timeout=60)
                if tgt and app["id"] in ("notepad", "notepadpp"):
                    # leave no unsaved text: a save prompt would block the close
                    s.call("set_text", env=eid, hwnd=tgt, text="")
        # close and stop
        s.call("close", env=eid, hwnd=win["hwnd"])
        for _ in range(40):
            ok, st, _ = s.call("status", env=eid)
            live = (st.get("status") or [{}])[0]
            if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
                break
            time.sleep(0.25)
        t2 = time.monotonic()
        s.call("stop", env=eid)
        r["stop_s"] = round(time.monotonic() - t2, 3)
        if is_census:
            census_copy(env_dir, os.path.join(pd, "census-final"))
            census_clear(env_dir)
        reqlog_collect(env_dir, os.path.join(pd, "reqlog"))
        if guestio.GuestDir(env_dir).is_dir(NTSTATS):
            guestio.GuestDir(env_dir).copy_tree_out(NTSTATS, os.path.join(pd, "ntstats"), limit=1 << 30)
            guestio.GuestDir(env_dir).remove(NTSTATS)
        rf = regfast_totals(env_dir, os.path.join(pd, "regfast-stats.txt"))
        if rf:
            r["regfast"] = rf
        r["load_after"] = load()
        res[phase] = r
        json.dump(r, open(os.path.join(pd, "phase.json"), "w"), indent=1)
    return res


def game_session(s, eng, app, eid, exe, env_dir, out, sample):
    import scoreboard  # noqa: PLC0415 - frame-file sampler
    pd = os.path.join(out, "game")
    os.makedirs(pd, exist_ok=True)
    pat = re.compile(app["check"]["window"], re.I)
    r = {"load_before": load()}
    if os.environ.get("VMMATE_HS_REQLOG"):  # as gui_session; "---- GAME-START"/"---- GAME-END" mark the frame window
        guestio.GuestDir(env_dir, (REQLOG,), create=True)
    t0 = time.monotonic()
    ok, lo, _ = s.call("launch", env=eid, exe=exe, args=app.get("args", []), ready_ms=1500, display="headless",
                       d3d11=os.environ.get("VMMATE_D3D11", app.get("d3d11", "wine")))
    win = wait_window(s, eid, pat, t0, app.get("ready_s", 60)) if ok else None
    if not win:
        r["error"] = "no window" if ok else json.dumps(lo)[:300]
        return {"game": r}
    r["window_s"] = round(time.monotonic() - t0, 3)
    time.sleep(max(4.0, app.get("scoreboard", {}).get("scene_s", 8) / 2))
    is_census = eng in CENSUS_ENGINES
    s0 = snap(env_dir)
    if is_census:
        census_copy(env_dir, os.path.join(pd, "census-0"))
    sm = start_samples(pick_sample_pids(s0["procs"], snap(env_dir)["procs"], n=1) or [], os.path.join(pd, "samples")) if sample else None
    reqlog_mark(env_dir, "GAME-START")
    fr = scoreboard.one_window(s, eid, app, win, env_dir, "openwine", "headless", IDLE_S, False)
    reqlog_mark(env_dir, "GAME-END")
    time.sleep(1.6)
    s1 = snap(env_dir)
    if is_census:
        census_copy(env_dir, os.path.join(pd, "census-1"))
    for p in sm or []:
        p.wait(timeout=60)
    r["frames"] = {k: fr.get(k) for k in ("fps", "updates_fps", "frame_p99_ms", "low1_fps", "cpu_pct", "ram_mb",
                                           "cpu_roles", "ram_roles_mb", "frame_error")}
    r["window"] = delta(s0["procs"], s1["procs"])
    r["window"]["wall_s"] = round(s1["t"] - s0["t"], 3)
    r["window"]["load"] = s1["load"]
    s.call("close", env=eid, hwnd=win["hwnd"])
    s.call("stop", env=eid)
    reqlog_collect(env_dir, os.path.join(pd, "reqlog"))
    json.dump(r, open(os.path.join(pd, "phase.json"), "w"), indent=1)
    return {"game": r}


# ---------------------------------------------------------------- CLI workloads

def make_tree_zip(path, n=2000):
    if os.path.isfile(path):
        return path
    with zipfile.ZipFile(path + ".part", "w", zipfile.ZIP_DEFLATED) as z:
        for i in range(n):
            z.writestr(f"tree/d{i % 40:02d}/sub{i % 7}/file{i:04d}.txt", (f"line {i} " * (20 + i % 50)) + "\n")
    os.replace(path + ".part", path)
    return path


def make_repo_files(dest, n=1500):
    for i in range(n):
        d = os.path.join(dest, f"src{i % 30:02d}", f"m{i % 9}")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, f"f{i:04d}.c"), "w") as f:
            f.write(f"int f{i}(void) {{ return {i}; }}\n" * (5 + i % 20))


def cli_session(s, eng, wl, eid, env_dir, out, runs=3, sample=False):
    """CLI workload: install, then `runs` executions (the first is cold) with per-run census."""
    res = {"runs": []}
    drive_c = os.path.join(env_dir, "drive_c")
    is_census = eng in CENSUS_ENGINES
    apps = {a["id"]: a for a in json.load(open(compat.MANIFEST))["apps"]}

    def install_manifest(aid):
        app = apps[aid]
        src = compat.fetch(app)
        if app["kind"] == "zip":
            src = compat.extract(app, src)
        if app["kind"] == "7z-sfx":
            ok, ins, _ = s.call("install", env=eid, path=src, dest=f"C:\\apps\\{aid}", unpack="7z", sha256=app["sha256"])
        else:
            dest = f"C:\\apps\\{aid}" + ("" if app["kind"] == "zip" else "\\" + os.path.basename(src))
            ok, ins, _ = s.call("install", env=eid, path=src, dest=dest)
            if ok and "setup" in app:
                ok, ins, _ = s.call("run", env=eid, exe=dest, args=app["setup"].get("args", []), timeout_ms=120000)
        if not ok:
            raise RuntimeError(f"install {aid}: {json.dumps(ins)[:300]}")
        return compat.find_exe(drive_c, app["exe"], app.get("exe_under"), prefer=aid)

    prep = []
    if wl in ("pwsh", "pwsh-files"):
        exe = install_manifest("powershell")
        cmd = ["-NoProfile", "-NonInteractive", "-Command",
               "Write-Output (6*7)" if wl == "pwsh" else
               "(Get-ChildItem -Recurse -File C:\\windows\\system32 -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Count"]
        runs_argv = [(exe, cmd)] * runs
    elif wl == "git-status":
        exe = install_manifest("git")
        make_repo_files(os.path.join(drive_c, "repo"))
        git = ["-C", "C:\\repo", "-c", "user.email=census@vmmate", "-c", "user.name=census", "-c", "core.autocrlf=false"]
        prep = [(exe, git + ["init", "-q"]), (exe, git + ["add", "-A"]), (exe, git + ["commit", "-q", "-m", "init"])]
        runs_argv = [(exe, git + ["status", "--porcelain"])] * runs
    elif wl == "git-add":  # K4.6: 1,500 new objects per execution (temporary file, rename, 256 directories)
        exe = install_manifest("git")
        prep, runs_argv = [], []
        for i in range(runs):
            make_repo_files(os.path.join(drive_c, f"repo{i}"))
            g = ["-C", f"C:\\repo{i}", "-c", "user.email=census@vmmate", "-c", "user.name=census",
                 "-c", "core.autocrlf=false"]
            prep.append((exe, g + ["init", "-q"]))
            runs_argv.append((exe, g + ["add", "-A"]))
    elif wl in ("7z-extract", "7z-extract-quiet", "7z-extract-list"):
        fm = install_manifest("7zip")
        exe = fm[: fm.lower().rfind("7zfm.exe")] + "7z.exe"
        z = make_tree_zip(compat.vmshare.script_cache("census-tree-2000.zip"))
        ok, ins, _ = s.call("install", env=eid, path=z, dest="C:\\tree.zip")
        quiet = ["-bso0", "-bsp0"] if wl.endswith("quiet") else []  # no per-file console output
        if wl.endswith("list"):  # one console line per file and no timed progress: a fixed console load
            quiet = ["-bb1", "-bsp0"]
        runs_argv = [(exe, ["x", "-y"] + quiet + [f"-oC:\\out{i}", "C:\\tree.zip"]) for i in range(runs)]
    elif wl == "primbench":
        src = os.path.join(ROOT, "docs/perf/tools/primbench.c")
        exe_host = compat.vmshare.script_cache("primbench.exe")
        if not os.path.isfile(exe_host) or os.path.getmtime(exe_host) < os.path.getmtime(src):
            subprocess.run(["x86_64-w64-mingw32-gcc", "-O2", "-o", exe_host, src, "-lntdll", "-lgdi32", "-luser32",
                            "-ladvapi32"], check=True)
        ok, ins, _ = s.call("install", env=eid, path=exe_host, dest="C:\\primbench.exe")
        exe = "C:\\primbench.exe"
        runs_argv = [(exe, ["1"])] * runs
    else:
        raise ValueError(wl)
    for e, a in prep:
        ok, o, _ = s.call("run", env=eid, exe=e, args=a, timeout_ms=180000)
        if not ok or o.get("exit_code") not in (0, None):
            res["prep_error"] = json.dumps(o)[:400]
    s.call("stop", env=eid)
    census_clear(env_dir)
    for i, (e, a) in enumerate(runs_argv):
        rd = os.path.join(out, f"exec{i}")
        os.makedirs(rd, exist_ok=True)
        r = {"load_before": load(), "argv": [e] + a}
        if os.environ.get("VMMATE_HS_REQLOG"):  # as gui_session, one log set per execution
            guestio.GuestDir(env_dir, (REQLOG,), create=True)
        watcher = ProcWatcher(env_dir)
        ss = None
        if sample and i in (0, 1):
            ss = StartSampler(env_dir, "^" + re.escape(e.replace("\\", "/").split("/")[-1]) + "$", os.path.join(rd, "samples-start"), secs=6)
            ss2 = StartSampler(env_dir, "^wineserver$", os.path.join(rd, "samples-start"), secs=6)
            ss2.start()
            ss.start()
        watcher.start()
        t0 = time.monotonic()
        ok, o, _ = s.call("run", env=eid, exe=e, args=a, timeout_ms=300000)
        r["wall_s"] = round(time.monotonic() - t0, 3)
        watcher.stop()
        if ss:
            ss.join(20)
            ss2.join(20)
        r["ok"] = ok
        r["exit_code"] = o.get("exit_code")
        r["output_tail"] = (o.get("output") or "")[-300:]
        if wl == "primbench":
            r["prims"] = {p[0]: float(p[1]) for p in (ln.rsplit(None, 2) for ln in (o.get("output") or "").splitlines()) if len(p) == 3 and p[2].isdigit()}
        r["timings_ms"] = o.get("timings_ms")
        r["procs"] = watcher.last  # last-seen counters of every process (exited ones included)
        s.call("stop", env=eid)
        reqlog_collect(env_dir, os.path.join(rd, "reqlog"))
        if is_census:
            census_copy(env_dir, os.path.join(rd, "census-final"))
            census_clear(env_dir)
        r["load_after"] = load()
        json.dump(r, open(os.path.join(rd, "phase.json"), "w"), indent=1)
        res["runs"].append(r)
    return res


class ProcWatcher(threading.Thread):
    """Polls the environment's processes every 50 ms and keeps each one's last counters, so
    short-lived processes of a CLI run are counted too (to within 50 ms)."""

    def __init__(self, env_dir):
        super().__init__(daemon=True)
        self.env_dir, self.last, self._stop = env_dir, {}, threading.Event()

    def run(self):
        while not self._stop.is_set():
            try:
                for pid, v in env_procs(self.env_dir).items():
                    self.last[str(pid)] = {k: v.get(k) for k in COUNTERS + ("name", "arch", "phys_footprint", "threadnum")}
            except Exception:  # noqa: BLE001
                pass
            self._stop.wait(0.05)

    def stop(self):
        self._stop.set()
        self.join(5)


# ---------------------------------------------------------------- driver

def session_for(eng, err, allow_desktop=False):
    if eng == "crossover":
        return compat.Session("crossover", err, allow_desktop=allow_desktop)
    app = os.path.join(HOME, "engines", ENGINES.get(eng, eng), "Wine.app")
    if not os.path.isdir(app):
        sys.exit(f"engine {eng}: {app} missing")
    os.environ["VMMATE_WINE_APP"] = app
    return compat.Session("openwine", err)


def one(s, eng, wl, out, sample):
    """One workload run in a fresh environment; returns the result dict."""
    engine_kind = "crossover" if eng == "crossover" else "openwine"
    ok, env, _ = s.call("env_create", base=ENGINE_BASE.get(eng, BASE[engine_kind]))
    if not ok:
        return {"error": f"env_create: {json.dumps(env)[:300]}"}
    eid, env_dir = env["env"], env["dir"]
    res = {"engine": eng, "workload": wl, "env": eid, "load_start": load(), "started": time.strftime("%H:%M:%S")}
    try:
        if eng in CENSUS_ENGINES:
            os.makedirs(os.path.join(env_dir, "census"), exist_ok=True)
            if CENSUS_CPU:  # thread CPU per syscall (one clock_gettime trap per entry and exit)
                open(os.path.join(env_dir, "census", "cpu"), "w").close()
        if wl in GUI:
            app = dict(GUI[wl])
            if app.get("manifest"):
                man = {a["id"]: a for a in json.load(open(compat.MANIFEST))["apps"]}[wl]
                app.update({k: man[k] for k in ("ready_s", "args") if k in man})
                src = compat.fetch(man)
                if man["kind"] == "zip":
                    src = compat.extract(man, src)
                dest = f"C:\\apps\\{wl}" + ("" if man["kind"] == "zip" else "\\" + os.path.basename(src))
                ok, ins, _ = s.call("install", env=eid, path=src, dest=dest)
                if ok and "setup" in man:
                    ok, ins, _ = s.call("run", env=eid, exe=dest, args=man["setup"].get("args", []),
                                        timeout_ms=man["setup"].get("timeout_ms", 120000))
                    s.call("stop", env=eid)
                exe = compat.find_exe(os.path.join(env_dir, "drive_c"), man["exe"], man.get("exe_under"), prefer=wl)
            elif app.get("local"):
                ok, ins, _ = s.call("install", env=eid, path=app["local"])
                exe = ins.get("dos_path")
            else:
                exe = app["exe"]
            census_clear(env_dir)
            res.update(gui_session(s, eng, app, eid, exe, env_dir, out, sample))
        elif wl in GAMES:
            man = {a["id"]: a for a in json.load(open(compat.MANIFEST))["apps"]}[wl]
            src = compat.extract(man, compat.fetch(man))
            s.call("install", env=eid, path=src, dest=f"C:\\apps\\{wl}")
            for extra in man.get("extras", []):
                s.call("install", env=eid, path=compat.extract(extra, compat.fetch(extra)), dest=f"C:\\apps\\{extra['id']}")
            exe = compat.find_exe(os.path.join(env_dir, "drive_c"), man["exe"], man.get("exe_under"), prefer=wl)
            census_clear(env_dir)
            res.update(game_session(s, eng, man, eid, exe, env_dir, out, sample))
        elif wl in CLI:
            res.update(cli_session(s, eng, wl, eid, env_dir, out, sample=sample))
        else:
            res["error"] = f"unknown workload {wl}"
    except Exception as e:  # noqa: BLE001 - recorded as data
        res["error"] = repr(e)[:400]
    finally:
        s.call("stop", env=eid)
        for _ in range(3):
            ok, _, _ = s.call("env_destroy", env=eid)
            if ok:
                break
            time.sleep(2)
        res["destroyed"] = ok
    res["load_end"] = load()
    json.dump(res, open(os.path.join(out, "result.json"), "w"), indent=1)
    return res


def cmd_run(argv):
    engines = ["ref1"]
    workloads = list(GUI) + sorted(CLI) + sorted(GAMES)
    runs, sample, tag = 3, False, time.strftime("%Y%m%d-%H%M%S")
    allow_desktop = False
    it = iter(argv)
    for a in it:
        if a == "--allow-desktop":
            allow_desktop = True
        elif a == "--engines":
            engines = next(it).split(",")
        elif a == "--workloads":
            workloads = next(it).split(",")
        elif a == "--runs":
            runs = int(next(it))
        elif a == "--sample":
            sample = True
        elif a == "--census-cpu":
            global CENSUS_CPU
            CENSUS_CPU = True
        elif a == "--tag":
            tag = next(it)
        else:
            sys.exit(__doc__)
    why = compat.desktop_refusal(engines, allow_desktop, "hotspots.py run")
    if why:
        print(why, file=sys.stderr)
        sys.exit(2)
    root = os.path.join(DATA, tag)
    os.makedirs(root, exist_ok=True)
    ident = {}
    for e in engines:
        if e == "crossover":
            continue
        w = os.path.join(HOME, "engines", ENGINES.get(e, e), "Wine.app/Contents/Resources/wine")
        unix = "aarch64-unix" if os.path.isdir(os.path.join(w, "lib/wine/aarch64-unix")) else "x86_64-unix"
        ident[e] = {f: compat.sha256_file(os.path.join(w, f))[:16] for f in
                    (f"lib/wine/{unix}/ntdll.so", f"lib/wine/{unix}/win32u.so", "bin/wineserver")}
        ident[e]["base"] = ENGINE_BASE.get(e, BASE["openwine"])
    json.dump({"engines": ident, "argv": argv, "started": time.strftime("%Y-%m-%d %H:%M:%S"),
               "load": os.getloadavg()}, open(os.path.join(root, f"meta-{time.strftime('%H%M%S')}.json"), "w"), indent=1)
    sessions = {e: session_for(e, os.path.join(root, f"mcp-{e}.err"), allow_desktop) for e in engines}
    log = open(os.path.join(root, "runs.jsonl"), "a")
    for i in range(runs):
        for wl in workloads:
            order = engines if i % 2 == 0 else list(reversed(engines))  # interleave
            for eng in order:
                if eng == "crossover" and (wl in GAMES or wl == "git-status"):
                    continue  # games: scoreboard numbers (needs the game in front); git: fails on CrossOver
                out = os.path.join(root, eng, wl, f"run{i}")
                os.makedirs(out, exist_ok=True)
                if eng != "crossover":
                    os.environ["VMMATE_WINE_APP"] = os.path.join(HOME, "engines", ENGINES.get(eng, eng), "Wine.app")
                print(f"[{time.strftime('%H:%M:%S')}] run{i} {wl} {eng} load={load()}", flush=True)
                try:
                    r = one(sessions[eng], eng, wl, out, sample)
                except Exception as e:  # noqa: BLE001
                    r = {"engine": eng, "workload": wl, "error": repr(e)[:300]}
                    try:
                        sessions[eng].close()
                    except Exception:  # noqa: BLE001
                        pass
                    sessions[eng] = session_for(eng, os.path.join(root, f"mcp-{eng}.err"), allow_desktop)
                summary = {k: r.get(k) for k in ("engine", "workload", "error", "load_start", "load_end")}
                for ph in ("cold", "warm"):
                    if ph in r:
                        summary[ph] = {k: r[ph].get(k) for k in ("window_s", "cpu_to_window_s", "settle_s", "idle_cpu_pct",
                                                                  "ui_wall_s", "error")}
                if "runs" in r:
                    summary["walls"] = [x.get("wall_s") for x in r["runs"]]
                if "game" in r:
                    summary["frames"] = r["game"].get("frames")
                summary["run"] = i
                log.write(json.dumps(summary) + "\n")
                log.flush()
                print("   ", json.dumps(summary)[:400], flush=True)
    for s in sessions.values():
        s.close()


# ---------------------------------------------------------------- report helpers (used by docs/perf/hotspots.md)

def med(xs):
    xs = [x for x in xs if x is not None]
    return round(statistics.median(xs), 3) if xs else None


def sum_procs(procs, key, pred=lambda v: True):
    return sum((v.get(key) or 0) for v in procs.values() if pred(v))


def census_rollup(cdir):
    """Totals over every client and server of one census snapshot directory."""
    c = parse_census_dir(cdir)
    sys_tot, user_tot, req_cli, req_srv = {}, {}, {}, {}
    for rec in c["clients"].values():
        for k, v in rec["sys"].items():
            t = sys_tot.setdefault(k, [0] * 5)
            for i in range(5):
                t[i] += v[i]
        for k, v in rec["user"].items():
            t = user_tot.setdefault(k, [0] * 5)
            for i in range(5):
                t[i] += v[i]
        for k, v in rec["req"].items():
            t = req_cli.setdefault(k, [0, 0])
            t[0] += v[0]
            t[1] += v[1]
    srv = {}
    for rec in c["servers"].values():
        for k, v in rec["req"].items():
            t = req_srv.setdefault(k, [0, 0, 0])
            t[0] += v[0]
            t[1] += v[1]
            t[2] = max(t[2], v[2])
        srv = rec
    return {"sys": sys_tot, "user": user_tot, "req_client": req_cli, "req_server": req_srv, "server": srv,
            "clients": {p: {"name": r.get("name"), "rusage": r.get("rusage"), "events": r.get("events"), "vm": r.get("vm")}
                        for p, r in c["clients"].items()}}


def cmd_report(argv):
    """Medians per engine/workload/phase of the headline numbers (markdown)."""
    for d in argv:
        rows = {}
        for line in open(os.path.join(d, "runs.jsonl")):
            r = json.loads(line)
            for ph in ("cold", "warm"):
                if ph in r and r[ph]:
                    for k, v in r[ph].items():
                        rows.setdefault((r["workload"], r["engine"], ph, k), []).append(v)
            if r.get("walls"):
                for i, w in enumerate(r["walls"]):
                    rows.setdefault((r["workload"], r["engine"], "exec0" if i == 0 else "exec1+", "wall_s"), []).append(w)
            if r.get("frames"):
                for k in ("fps", "cpu_pct", "ram_mb", "frame_p99_ms"):
                    rows.setdefault((r["workload"], r["engine"], "game", k), []).append(r["frames"].get(k))
        print("| workload | engine | phase | metric | median | n | values |\n|---|---|---|---|---|---|---|")
        for (wl, eng, ph, k), vs in sorted(rows.items()):
            nums = [v for v in vs if isinstance(v, (int, float))]
            if nums:
                print(f"| {wl} | {eng} | {ph} | {k} | {med(nums)} | {len(nums)} | {', '.join(str(v) for v in nums)} |")


try:
    from cxarm import LAUNCHER_EXE  # a comparison engine's launcher, which waits next to the app
except ModuleNotFoundError:
    LAUNCHER_EXE = None

SERVICE_NAMES = {"services.exe", "explorer.exe", "svchost.exe", "winedevice.exe", "plugplay.exe", "rpcss.exe",
                 "conhost.exe", "wineboot.exe", "vmmate-svchost.exe", "start.exe", "cmd.exe"}


def role(name):
    n = name.lower()
    if n == "wineserver":
        return "wineserver"
    if n.startswith("envhost") or n.startswith("vmmate"):
        return "controller"
    if n == "helper.exe":
        return "agent helper"
    if n in SERVICE_NAMES:
        return "services+desktop"
    if n == LAUNCHER_EXE:
        return "launcher"
    return "app"


def roll_procs(procs):
    out = {}
    for v in procs.values():
        r = role(v.get("name") or "?")
        o = out.setdefault(r, {k: 0 for k in COUNTERS + ("n",)})
        o["n"] += 1
        for k in COUNTERS:
            o[k] += v.get(k) or 0
    tot = {k: sum(o[k] for rr, o in out.items() if rr not in ("controller", "agent helper")) for k in COUNTERS + ("n",)}
    out["TOTAL (excl. helper/controller)"] = tot
    return out


def cmd_proc_report(argv):
    """Per workload/engine/phase medians of CPU and kernel counters by role (libproc deltas)."""
    d = argv[0]
    rows = {}
    for root, _, files in os.walk(d):
        if "result.json" not in files:
            continue
        r = json.load(open(os.path.join(root, "result.json")))
        eng, wl = r.get("engine"), r.get("workload")
        for ph in ("cold", "warm"):
            for sub in ("start", "idle", "ui"):
                x = (r.get(ph) or {}).get(sub)
                if x:
                    rows.setdefault((wl, eng, f"{ph}-{sub}"), []).append((roll_procs(x["procs"]), x.get("wall_s")))
        for i, ex in enumerate(r.get("runs") or []):
            if ex.get("procs"):
                rows.setdefault((wl, eng, "exec0" if i == 0 else "exec1+"), []).append((roll_procs(ex["procs"]), ex.get("wall_s")))
        if r.get("game", {}).get("window"):
            x = r["game"]["window"]
            rows.setdefault((wl, eng, "game"), []).append((roll_procs(x["procs"]), x.get("wall_s")))
    print("| workload | engine | phase | n | wall s | role | CPU ms | user ms | sys ms | unix syscalls | mach traps | mach msgs | ctx sw | faults | instr M | cycles M |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    for (wl, eng, ph), lst in sorted(rows.items()):
        roles = sorted({k for rr, _ in lst for k in rr}, key=lambda k: (k.startswith("TOTAL"), k))
        wall = med([w for _, w in lst])
        for rl in roles:
            def m(k):
                return statistics.median([rr.get(rl, {}).get(k, 0) for rr, _ in lst])
            print(f"| {wl} | {eng} | {ph} | {len(lst)} | {wall} | {rl} | {m('cpu_ns')/1e6:.0f} | {m('user_ns')/1e6:.0f} | "
                  f"{m('sys_ns')/1e6:.0f} | {m('syscalls_unix'):.0f} | {m('syscalls_mach'):.0f} | {m('messages_sent'):.0f} | "
                  f"{m('csw'):.0f} | {m('faults'):.0f} | {m('instructions')/1e6:.0f} | {m('cycles')/1e6:.0f} |")


# ---------------------------------------------------------------- component rollups of the census

SYS_COMPONENTS = [
    ("registry", r"^Nt(Open|Create|Delete|Enumerate|Query|Set|Flush|Notify|Load|Save|Rename|Unload|Compact)\w*Key|ValueKey$|^NtQueryMultipleValueKey"),
    ("file I/O + path lookup", r"^Nt(Create|Open|Read|Write|Delete)File|^Nt(Query|Set)(Information|Volume|Attributes|FullAttributes|Directory|Ea|Quota)\w*File|^NtQueryDirectoryFile|^NtFlushBuffersFile|^NtLockFile|^NtUnlockFile|^NtCancelIoFile|^NtDeviceIoControlFile|^NtFsControlFile|^NtCreateNamedPipeFile|^NtCreateMailslotFile|^NtQueryAttributesFile|^NtQueryFullAttributesFile"),
    ("memory + image mapping (loader)", r"^Nt\w*(VirtualMemory|Section|ViewOfSection|ViewOfSectionEx)$|^NtFlushInstructionCache|^NtAreMappedFilesTheSame|^NtGetWriteWatch|^NtResetWriteWatch|^NtMapViewOfSection|^NtUnmapViewOfSection"),
    ("waits (blocking)", r"^NtWaitFor|^NtDelayExecution|^NtRemoveIoCompletion|^NtSignalAndWait|^NtUserGetMessage$|^NtUserMsgWaitForMultipleObjectsEx$|^NtUserWaitMessage$|^NtWaitForAlertByThreadId"),
    ("sync objects", r"^Nt\w*(Event|Mutant|Semaphore|Timer|KeyedEvent|IoCompletion)\w*$|^NtAlertThreadByThreadId|^NtYieldExecution"),
    ("process/thread + handles", r"^NtClose$|^NtDuplicateObject|^NtQueryObject|^NtMakeTemporaryObject|^Nt\w*(Process|Thread|Job|Token|Debug)\w*$|^NtCreateUserProcess|^NtQueueApcThread|^NtTestAlert|^NtContinue|^NtRaiseException|^NtCallbackReturn|^NtGetContextThread|^NtSetContextThread"),
    ("time/perf counters", r"^NtQueryPerformanceCounter|^NtQuerySystemTime|^NtGetTickCount|^NtQueryTimerResolution|^NtSetTimerResolution"),
    ("message queue", r"^NtUser(PeekMessage|GetMessage|MessageCall|PostMessage|PostThreadMessage|DispatchMessage|TranslateMessage|SetTimer|KillTimer|SetSystemTimer|KillSystemTimer|GetQueueStatus|CallMsgFilter|GetInputState|SetWinEventHook|UnhookWinEvent|SetWindowsHookEx|UnhookWindowsHookEx|CallNextHookEx|MsgWaitForMultipleObjectsEx|WaitForInputIdle|GetKeyState|GetAsyncKeyState|GetKeyboardState|SendInput|GetCursorPos|GetLastInputInfo|AttachThreadInput)"),
    ("GDI + text/fonts", r"^NtGdi|^NtUser(GetDC|GetDCEx|ReleaseDC|GetWindowDC|BeginPaint|EndPaint|SelectPalette|RealizePalette|DrawText|DrawCaptionTemp|GetIconInfo|DestroyCursor|CreateCursorIconHandle|SetCursorIconData|DrawIconEx|GetCursorFrameInfo)"),
    ("window manager", r"^NtUser"),
]
REQ_COMPONENTS = [
    ("message queue", r"^(get_key_state|set_key_state|get_message|send_message)$"),
    ("registry", r"^(create_key|open_key|delete_key|flush_key|enum_key|set_key_value|get_key_value|enum_key_value|delete_key_value|load_registry|unload_registry|save_registry|set_registry_notification|rename_key)$|_key$|registry"),
    ("file I/O + path lookup", r"^(create_file|open_file_object|get_handle_fd|get_handle_unix_name|get_directory_cache_entry|read_directory_changes|read_change|flush|lock_file|unlock_file|get_volume_info|set_fd_\w+|get_file_info|recv_socket|send_socket|ioctl|read|write|cancel_async|register_async|get_async_result|create_named_pipe|create_mailslot)$"),
    ("memory + image mapping (loader)", r"mapping|_view|image|map_|unmap"),
    ("message queue", r"^(get_message|send_message|post_quit_message|send_hardware_message|reply_message|get_message_reply|set_queue_mask|get_queue_status|set_win_timer|kill_win_timer|is_window_hung|get_key_state|set_key_state|attach_thread_input|get_thread_input|get_last_input_time|set_cursor|get_cursor_history|start_hook_chain|finish_hook_chain|get_hook_info|set_hook|remove_hook|set_active_window|set_focus_window|set_foreground_window|set_capture_window|update_rawinput_devices|get_rawinput_buffer|accept_hardware_message|set_queue_fd|get_queue_shared|create_input_shared)"),
    ("window manager", r"window|_class|class_|visible_region|surface|desktop|winstation|atom|property|clipboard|update_region|children|_parents|caret|monitor|display"),
    ("process/thread + handles", r"process|thread|handle|_token|token_|job|debug|_apc|apc_|suspend|resume"),
    ("sync objects", r"select|event|mutex|semaphore|keyed|completion|timer|inproc|sync|msync|_fsync|esync"),
]


def component_of(name, table):
    for comp, rx in table:
        if re.search(rx, name):
            return comp
    return "other"


def census_components(cdir, req_names=None):
    """Per component: syscall count, exclusive wall (non-wait), client round trips + wall,
    server handler time; plus per process name. From one census snapshot directory."""
    roll = census_rollup(cdir)
    names = req_names or {}
    for p, r in parse_census_dir(cdir)["servers"].items():
        pass
    srv = parse_census_dir(cdir)["servers"]
    for rec in srv.values():
        for f in [cdir + "/" + x for x in os.listdir(cdir) if x.startswith("s-")]:
            for line in open(f, errors="replace"):
                p = line.split("\t")
                if p[0] == "req":
                    names[p[1]] = p[2]
    out = {}
    for k, v in roll["sys"].items():
        c = component_of(k, SYS_COMPONENTS)
        o = out.setdefault(c, {"sys_n": 0, "sys_excl_ms": 0.0, "sys_cpu_excl_ms": 0.0, "req_n": 0, "req_wall_ms": 0.0,
                               "srv_n": 0, "srv_ms": 0.0})
        o["sys_n"] += v[0]
        o["sys_excl_ms"] += v[2] / 1e6
        o["sys_cpu_excl_ms"] += v[4] / 1e6
    for rid, v in roll["req_client"].items():
        c = component_of(names.get(rid, "?"), REQ_COMPONENTS)
        o = out.setdefault(c, {"sys_n": 0, "sys_excl_ms": 0.0, "sys_cpu_excl_ms": 0.0, "req_n": 0, "req_wall_ms": 0.0,
                               "srv_n": 0, "srv_ms": 0.0})
        o["req_n"] += v[0]
        o["req_wall_ms"] += v[1] / 1e6
    for nm, v in roll["req_server"].items():
        c = component_of(nm, REQ_COMPONENTS)
        o = out.setdefault(c, {"sys_n": 0, "sys_excl_ms": 0.0, "sys_cpu_excl_ms": 0.0, "req_n": 0, "req_wall_ms": 0.0,
                               "srv_n": 0, "srv_ms": 0.0})
        o["srv_n"] += v[0]
        o["srv_ms"] += v[1] / 1e6
    return out, roll, names


def cmd_census_report(argv):
    """Medians over runs, per workload/engine/phase: component table + top syscalls/requests."""
    d = argv[0]
    top_n = int(argv[1]) if len(argv) > 1 else 12
    groups = {}
    for root, dirs, files in os.walk(d):
        for dd in dirs:
            if dd.startswith("census-") and dd != "census-0":
                full = os.path.join(root, dd)
                rel = os.path.relpath(full, d).split(os.sep)
                # <engine>/<workload>/run<i>/<phase or execN>/census-<x>
                if len(rel) < 5:
                    continue
                eng, wl, _run, ph, snapname = rel[0], rel[1], rel[2], rel[3], rel[4]
                if ph.startswith("exec"):
                    ph = "exec0" if ph == "exec0" else "exec1+"
                groups.setdefault((wl, eng, ph, snapname), []).append(full)
    prev_of = {"census-idle": "census-settle", "census-ui": "census-idle", "census-1": "census-0"}
    for (wl, eng, ph, snapname), dirs in sorted(groups.items()):
        rows = []
        for full in dirs:
            comps, roll, names = census_components(full)
            prev = prev_of.get(snapname)
            if prev:
                pfull = os.path.join(os.path.dirname(full), prev)
                if not os.path.isdir(pfull):
                    continue
                c0, _, _ = census_components(pfull, dict(names))
                for k, v in comps.items():
                    b = c0.get(k, {})
                    for kk in v:
                        v[kk] -= b.get(kk, 0)
            rows.append(comps)
        if not rows:
            continue
        print(f"\n### {wl} / {eng} / {ph} / {snapname} ({len(rows)} runs, medians)")
        print("| component | NT syscalls | excl wall ms | server round trips | round-trip wall ms | server handler ms |")
        print("|---|---|---|---|---|---|")
        comps = sorted({k for r in rows for k in r}, key=lambda k: -statistics.median([r.get(k, {}).get("sys_excl_ms", 0) + r.get(k, {}).get("req_wall_ms", 0) for r in rows]))
        for k in comps:
            def m(f):
                return statistics.median([r.get(k, {}).get(f, 0) for r in rows])
            print(f"| {k} | {m('sys_n'):.0f} | {m('sys_excl_ms'):.1f} | {m('req_n'):.0f} | {m('req_wall_ms'):.1f} | {m('srv_ms'):.1f} |")


# ---------------------------------------------------------------- sample attribution

def vmmap_ranges(path):
    """[(start, end, region type, file)] from `vmmap -wide -interleaved` (PE images are mapped files)."""
    out = []
    rx = re.compile(r"^(.+?)\s+([0-9a-f]+)-([0-9a-f]+)\s+\[[^\]]*\]\s+(\S+)\s+(\S+)\s*(.*)$")
    for line in open(path, errors="replace") if os.path.isfile(path) else []:
        m = rx.match(line)
        if not m:
            continue
        detail = m.group(6)
        f = detail[detail.find("/"):].strip() if "/" in detail else ""
        out.append((int(m.group(2), 16), int(m.group(3), 16), m.group(1).strip(), f))
    out.sort()
    return out


def addr_region(addr, ranges):
    import bisect  # noqa: PLC0415
    i = bisect.bisect_right(ranges, (addr, float("inf"), "", "")) - 1
    if i >= 0 and ranges[i][0] <= addr < ranges[i][1]:
        return ranges[i]
    return None


# Blocking calls: a sample whose deepest named frame is one of these is a thread waiting, not CPU.
BLOCKING = ("mach_msg", "__psynch", "kevent", "__semwait", "semaphore_wait", "semaphore_timedwait", "__select",
            "__workq_kernreturn", "__ulock_wait", "poll", "__recvmsg", "recvmsg", "__wait4", "__sigsuspend",
            "_pthread_cond_wait", "__pthread_kill", "nanosleep", "__semwait_signal", "read", "__read_nocancel",
            "pthread_cond_wait", "_dispatch_semaphore_wait", "sigwait", "__sigwait", "mach_msg2_trap", "pause")
WAIT_WRAPPERS = {"msync_wait_objs", "mach_message_pump", "main_loop", "virtual_locked_read", "read_reply_data",
                 "wait_reply", "server_select", "wait_select_reply", "NtDelayExecution", "kevent", "select",
                 "pthread_cond_wait", "_pthread_cond_wait", "poll", "nanosleep", "usleep", "sigwait", "read",
                 "recvmsg", "receive_fd", "wait_suspend", "mach_msg", "mach_msg2_internal", "mach_msg_overwrite",
                 "semaphore_wait", "semaphore_timedwait", "__psynch_cvwait", "_dispatch_semaphore_wait_slow",
                 "fsync_wait_objs", "esync_wait_objs", "do_wait", "NtWaitForMultipleObjects", "msync_wait",
                 "_dispatch_event_loop_wait_for_ownership", "CFRunLoopRunSpecific", "__CFRunLoopServiceMachPort",
                 "pthread_join", "waitpid", "__semwait_signal", "nanosleep$NOCANCEL", "msync_wait_multiple",
                 "vmm_delay_us", "_pthread_wqthread", "os_sync_wait_on_address", "os_sync_wait_on_address_with_timeout",
                 "_pthread_mutex_firstfit_lock_wait", "__psynch_mutexwait", "esync_wait_multiple", "wait_for_event"}
SERVER_WAIT = {"read_reply_data", "wait_reply", "wait_select_reply"}
SO_COMPONENT = {"ntdll.so": "ntdll.so (unix side)", "win32u.so": "win32u.so (window manager/GDI)",
                "winemagic.so": "winemagic.so (display/GPU bridge)", "wineserver": "wineserver",
                "opengl32.so": "opengl32.so", "ws2_32.so": "ws2_32.so", "bcrypt.so": "bcrypt.so"}


def classify_chain(chain, ranges):
    """chain = [(func, binary, addr)] root -> leaf of one sample's stack: (component, detail)."""
    leaf = chain[-1]
    named = [f for f in chain if f[1] and f[1] not in ("<unknown binary>", "???", "Rosetta Runtime Routines")]
    # the leaf executes PE code (Rosetta-JIT-translated) when its address is in a mapped PE image
    if leaf[2] is not None and leaf[1] in ("<unknown binary>", "???"):
        reg = addr_region(leaf[2], ranges)
        if reg and reg[3].lower().endswith((".dll", ".exe", ".drv", ".sys", ".ocx", ".acm", ".cpl")):
            return "PE:" + os.path.basename(reg[3]).lower(), ""
    if not named:
        return "unattributed (JIT/no symbols)", ""
    func, binary, _ = named[-1]
    fn = func.split("(")[0].strip()
    # Under Rosetta a system call's trap stub is an unnamed frame in the shared region; the
    # deepest named frame tells whether it was a wait (thread parked) or work.
    if leaf[1] in ("<unknown binary>", "???") and (leaf[2] or 0) >= 0x7ff800000000:
        if fn in WAIT_WRAPPERS:
            return ("waiting on wineserver reply" if fn in SERVER_WAIT else "blocked"), fn
    elif fn in WAIT_WRAPPERS and leaf is named[-1]:
        pass
    if binary.startswith("libsystem_kernel") or binary.startswith("libsystem_pthread") or binary.startswith("libdispatch"):
        base = fn.lstrip("_")
        if any(fn.startswith(b) or base.startswith(b.lstrip("_")) for b in BLOCKING):
            return "blocked", fn
        # a syscall: charge it to the caller's component, keep the syscall as detail
        caller = [f for f in named[:-1] if not f[1].startswith(("libsystem_", "libdispatch", "libdyld", "dyld"))]
        if caller:
            return comp_of(caller[-1][1]) + " -> kernel", fn
        return "kernel (syscall)", fn
    return comp_of(binary), fn


def comp_of(binary):
    if binary in SO_COMPONENT:
        return SO_COMPONENT[binary]
    if binary.endswith(".so"):
        return binary
    if binary.startswith("libsystem_") or binary in ("libdyld.dylib", "dyld", "libc++.1.dylib", "libc++abi.dylib",
                                                       "libobjc.A.dylib"):
        return "libSystem/dyld"
    if binary in ("AGXMetalG14G", "AGXMetal13_3", "Metal", "MetalTools", "IOGPU", "libGPUCompiler.dylib",
                  "GLEngine", "libGL.dylib", "AppleMetalOpenGLRenderer", "libGLImage.dylib", "OpenGL",
                  "libGLProgrammability.dylib") or binary.startswith(("AGX", "Metal", "libMTL", "GL", "libGL")):
        return "Apple GPU/GL/Metal driver"
    if binary in ("CoreFoundation", "Foundation", "CoreText", "CoreGraphics", "ImageIO", "QuartzCore",
                  "CoreAudio", "AudioToolbox", "IOKit", "CoreServices", "Security", "libsqlite3.dylib"):
        return "macOS framework: " + binary
    if "freetype" in binary or "png" in binary or "gnutls" in binary or binary.endswith(".dylib"):
        return "bundled dylib: " + binary
    return binary


_CG = re.compile(r"^(\s*[+!:| ]*)(\d+)\s+(.*)$")


def parse_frame(text):
    m = re.match(r"^(.*?)\s+\(in (.*?)\)\s*(.*)$", text)
    if not m:
        return text.strip(), None, None
    am = re.search(r"\[(0x[0-9a-f]+)\]", m.group(3))
    return m.group(1).strip(), m.group(2), int(am.group(1), 16) if am else None


def parse_sample(path, ranges):
    """Self samples from the call graph, attributed per (component, detail); the Rosetta exception
    server thread (always parked) is skipped. Returns ({component: n}, {component: {detail: n}}, total)."""
    comp, detail, total = {}, {}, 0
    in_cg = False
    stack = []  # [(depth, count, frame, child_sum)]
    skip_thread = False

    def flush_until(depth):
        nonlocal total
        while stack and stack[-1][0] >= depth:
            d, n, fr, cs = stack.pop()
            self_n = n - cs
            if self_n > 0 and fr is not None and not skip_thread:
                chain = [x[2] for x in stack if x[2] is not None] + [fr]
                c, det = classify_chain(chain, ranges)
                comp[c] = comp.get(c, 0) + self_n
                if det:
                    detail.setdefault(c, {})
                    detail[c][det] = detail[c].get(det, 0) + self_n
                total += self_n
            if stack:
                stack[-1][3] += n

    for line in open(path, errors="replace"):
        if line.startswith("Call graph:"):
            in_cg = True
            continue
        if not in_cg:
            continue
        if not line.strip() or line.startswith("Total number"):
            flush_until(0)
            if line.startswith("Total number"):
                break
            continue
        m = _CG.match(line.rstrip("\n"))
        if not m:
            continue
        depth, n, text = len(m.group(1)), int(m.group(2)), m.group(3)
        flush_until(depth)
        if depth <= 4 and text.startswith("Thread_"):
            skip_thread = "rosetta.exceptionserver" in text
            stack.append([depth, n, None, 0])
            continue
        stack.append([depth, n, parse_frame(text), 0])
    flush_until(0)
    return comp, detail, total


def cmd_sample_report(argv):
    for d in argv:
        for root, _, files in os.walk(d):
            for f in sorted(files):
                if not f.startswith("sample-"):
                    continue
                pid = f.split("-")[1]
                ranges = vmmap_ranges(os.path.join(root, f"vmmap-{pid}.txt"))
                comp, detail, total = parse_sample(os.path.join(root, f), ranges)
                busy = {k: v for k, v in comp.items() if k not in ("blocked", "waiting on wineserver reply")}
                if comp.get("waiting on wineserver reply"):
                    print(f"   (waiting on wineserver replies: {comp['waiting on wineserver reply']} samples)")
                bt = sum(busy.values())
                print(f"## {os.path.relpath(os.path.join(root, f), d)}: {total} samples (1 ms, all threads), "
                      f"{bt} on CPU")
                for k, v in sorted(busy.items(), key=lambda kv: -kv[1])[:16]:
                    top = sorted(detail.get(k, {}).items(), key=lambda kv: -kv[1])[:4]
                    print(f"  {k:46} {v:7}  {100 * v / max(1, bt):5.1f}%   " + ", ".join(f"{a} {b}" for a, b in top))


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    if len(sys.argv) > 1 and sys.argv[1] == "run":
        cmd_run(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "report":
        cmd_report(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "proc-report":
        cmd_proc_report(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "census-report":
        cmd_census_report(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "sample-report":
        cmd_sample_report(sys.argv[2:])
    else:
        print(__doc__)
        sys.exit(2)
