#!/usr/bin/env python3 -I
"""Per-thread CPU and GPU utilisation probes for scripts/games-v2.py (read-only, no privacy permission).

- threads(pid): {thread id: (name, cpu ns)} through proc_pidinfo PROC_PIDLISTTHREADS / PROC_PIDTHREADINFO
  (same-user processes; names are pthread names, empty when a thread has none).
- gpu(): the GPU's own counters from IORegistry (`ioreg -r -c IOAccelerator`, PerformanceStatistics):
  Device / Renderer / Tiler utilisation % (the driver's busy share of the last interval), SplitSceneCount (tiled
  scenes split because the parameter buffer overflowed: a geometry-bandwidth hint) and TiledSceneBytes.
"""
import ctypes
import ctypes.util
import re
import subprocess

_proc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
_proc.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
PROC_PIDLISTTHREADS = 6
PROC_PIDTHREADINFO = 5


class ThreadInfo(ctypes.Structure):
    _fields_ = [("user_time", ctypes.c_uint64), ("system_time", ctypes.c_uint64), ("cpu_usage", ctypes.c_int32),
                ("policy", ctypes.c_int32), ("run_state", ctypes.c_int32), ("flags", ctypes.c_int32),
                ("sleep_time", ctypes.c_int32), ("curpri", ctypes.c_int32), ("priority", ctypes.c_int32),
                ("maxpriority", ctypes.c_int32), ("name", ctypes.c_char * 64)]


def threads(pid):
    """{thread handle: (name, user+system ns)}; {} when the process is gone or not ours."""
    buf = (ctypes.c_uint64 * 4096)()
    n = _proc.proc_pidinfo(pid, PROC_PIDLISTTHREADS, 0, buf, ctypes.sizeof(buf))
    out = {}
    for h in buf[:max(0, n) // 8]:
        ti = ThreadInfo()
        if _proc.proc_pidinfo(pid, PROC_PIDTHREADINFO, h, ctypes.byref(ti), ctypes.sizeof(ti)) <= 0:
            continue
        out[h] = (ti.name.decode(errors="replace"), ti.user_time + ti.system_time)
    return out


def busiest(a, b, dt_s, k=4):
    """The k busiest threads between two threads() snapshots: [(name, % of one core)], plus the total."""
    rows = []
    for h, (name, ns) in b.items():
        if h in a:
            rows.append((name or "?", round(100 * (ns - a[h][1]) / 1e9 / dt_s, 1)))
    rows.sort(key=lambda r: -r[1])
    return rows[:k], round(sum(r[1] for r in rows), 1)


_GPU_KEYS = {"Device Utilization %": "dev", "Renderer Utilization %": "ren", "Tiler Utilization %": "til",
             "SplitSceneCount": "split", "TiledSceneBytes": "tiled_bytes", "In use system memory": "mem"}
_GPU_RE = re.compile(r'"(' + "|".join(re.escape(k) for k in _GPU_KEYS) + r')"=([0-9]+)')


def gpu():
    r = subprocess.run(["ioreg", "-r", "-c", "IOAccelerator", "-d", "1", "-w0"], capture_output=True, text=True, timeout=10)
    out = {}
    for k, v in _GPU_RE.findall(r.stdout):
        out.setdefault(_GPU_KEYS[k], int(v))
    return out


if __name__ == "__main__":
    import os
    import sys
    import time
    pid = int(sys.argv[1]) if len(sys.argv) > 1 else os.getpid()
    a = threads(pid)
    time.sleep(1)
    print(busiest(a, threads(pid), 1.0), gpu())
