#!/usr/bin/env python3 -I
"""Disk-write attribution for our processes (host-hygiene lane).

  scripts/diskwrites.py watch [--secs N] [--interval S] [--match RE] [--json OUT]
  scripts/diskwrites.py dirty --dir SERVER_DIR [--secs N] [--interval S]
  scripts/diskwrites.py --selftest

Samples every process of this user whose executable or command line matches --match (default:
Wine.app, wineserver, vmmate, vmmate) with proc_pid_rusage (no root): `logical_writes` (what
macOS's "disk writes" report counts: file-backed memory dirtied, write() included) and
`diskio_byteswritten`. A process that exits keeps its last sampled value (sample often: the
default interval is 0.25 s). Prints per-executable totals, the top processes with their command
line, and the files each heavy writer had open for writing (lsof, taken while it was writing).
"""
import argparse
import ctypes
import ctypes.util
import json
import os
import re
import subprocess
import sys
import time

_lp = ctypes.CDLL(ctypes.util.find_library("proc"), use_errno=True)


class RusageV4(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(n, ctypes.c_uint64) for n in (
        "user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups", "pageins", "wired_size", "resident_size",
        "phys_footprint", "proc_start_abstime", "proc_exit_abstime", "child_user_time", "child_system_time",
        "child_pkg_idle_wkups", "child_interrupt_wkups", "child_pageins", "child_elapsed_abstime",
        "diskio_bytesread", "diskio_byteswritten", "qos_default", "qos_maintenance", "qos_background",
        "qos_utility", "qos_legacy", "qos_user_initiated", "qos_user_interactive", "billed_system_time",
        "serviced_system_time", "logical_writes", "lifetime_max_phys_footprint", "instructions", "cycles",
        "billed_energy", "serviced_energy", "interval_max_phys_footprint", "runnable_time")]


DEFAULT_MATCH = r"Wine\.app|wineserver|vmmate"


def pids():
    n = _lp.proc_listallpids(None, 0)
    buf = (ctypes.c_int * (n + 64))()
    n = _lp.proc_listallpids(buf, ctypes.sizeof(buf))
    return [buf[i] for i in range(n) if buf[i] > 0]


def pid_path(pid):
    b = ctypes.create_string_buffer(4096)
    return b.value.decode(errors="replace") if _lp.proc_pidpath(pid, b, 4096) > 0 else None


def pid_cwd(pid):
    buf = ctypes.create_string_buffer(2352)  # struct proc_vnodepathinfo
    if _lp.proc_pidinfo(pid, 9, 0, buf, 2352) <= 0:
        return None
    return buf.raw[152:152 + 1024].split(b"\0", 1)[0].decode(errors="replace")


def prefix_matcher(prefix):
    """Processes of one Wine prefix: cwd inside it, or its wineserver (cwd <tmp>/.wine-<uid>/server-<dev>-<ino>)."""
    real = os.path.realpath(prefix)
    st = os.stat(real)
    sdir = f"server-{st.st_dev:x}-{st.st_ino:x}"

    def ok(pid):
        cwd = pid_cwd(pid)
        return bool(cwd) and (cwd == real or cwd.startswith(real + "/") or os.path.basename(cwd) == sdir)
    return ok


def pid_args(pid):
    try:
        return subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True,
                              timeout=5).stdout.strip()
    except Exception:  # noqa: BLE001
        return ""


def rusage(pid):
    ru = RusageV4()
    if _lp.proc_pid_rusage(pid, 4, ctypes.byref(ru)) != 0:
        return None
    return ru.proc_start_abstime, ru.logical_writes, ru.diskio_byteswritten


def open_for_write(pid):
    """Regular files the process has open for writing, and mapped files (lsof, no root)."""
    try:
        out = subprocess.run(["lsof", "-n", "-P", "-p", str(pid), "-F", "fan"], capture_output=True, text=True,
                             timeout=10).stdout
    except Exception:  # noqa: BLE001
        return []
    res, fd, mode = set(), None, None
    for line in out.splitlines():
        t, v = line[:1], line[1:]
        if t == "f":
            fd, mode = v, None
        elif t == "a":
            mode = v
        elif t == "n" and v.startswith("/"):
            if (mode and ("w" in mode or "u" in mode)) or fd in ("mem", "txt") and not v.endswith((".so", ".dylib")):
                res.add(f"{fd}:{mode or ''} {v}")
    return sorted(res)


def watch(secs, interval, match, top=12, prefix=None):
    rx = re.compile(match)
    in_prefix = prefix_matcher(prefix) if prefix else None
    seen = {}  # (pid, start) -> dict
    skip = set()
    t_end = time.monotonic() + secs
    base = {}
    me = os.getpid()
    while time.monotonic() < t_end:
        for pid in pids():
            if pid == me or pid in skip:
                continue
            r = rusage(pid)
            if r is None:
                continue
            key = (pid, r[0])
            e = seen.get(key)
            if e is None:
                path = pid_path(pid) or ""
                if in_prefix:
                    if not in_prefix(pid):
                        continue
                    args = pid_args(pid)
                elif not rx.search(path):
                    args = pid_args(pid)
                    if not rx.search(args):
                        continue
                else:
                    args = pid_args(pid)
                e = seen[key] = {"pid": pid, "exe": os.path.basename(path), "args": args[:300], "files": [],
                                 "lw0": r[1], "dw0": r[2], "first": True}
                # a process alive at the start counts from now; one born later from 0
                if base.get("done"):
                    e["lw0"] = e["dw0"] = 0
            e["lw"], e["dw"] = r[1], r[2]
            grew = e["lw"] - e["lw0"]
            if grew > (64 << 20) and not e["files"]:
                e["files"] = open_for_write(pid)
        base["done"] = True
        time.sleep(interval)
    rows = []
    for e in seen.values():
        e["logical"] = e.get("lw", 0) - e["lw0"]
        e["disk"] = e.get("dw", 0) - e["dw0"]
        rows.append(e)
    rows.sort(key=lambda e: -e["logical"])
    by_exe = {}
    for e in rows:
        a = by_exe.setdefault(e["exe"], [0, 0, 0])
        a[0] += e["logical"]
        a[1] += e["disk"]
        a[2] += 1
    tot_l = sum(e["logical"] for e in rows)
    tot_d = sum(e["disk"] for e in rows)
    print(f"window {secs:.0f} s, {len(rows)} processes: logical writes {tot_l / 1e6:.1f} MB "
          f"({tot_l / secs / 1e6:.2f} MB/s, {tot_l / secs * 86400 / 1e9:.1f} GB/day), "
          f"disk bytes {tot_d / 1e6:.1f} MB")
    for exe, (l, d, n) in sorted(by_exe.items(), key=lambda kv: -kv[1][0]):
        print(f"  {exe:30s} n={n:4d} logical {l / 1e6:10.1f} MB  disk {d / 1e6:10.1f} MB")
    print("top processes:")
    for e in rows[:top]:
        print(f"  {e['pid']:6d} {e['logical'] / 1e6:9.1f} MB  {e['args'][:160]}")
        for f in e["files"][:12]:
            print(f"           {f}")
    return {"secs": secs, "logical": tot_l, "disk": tot_d, "by_exe": by_exe,
            "procs": [{k: v for k, v in e.items() if k not in ("first",)} for e in rows]}


def dirty(server_dir, secs, interval):
    """Per file of a Wine server directory (vmmate-*, tmpmap-*): pages that went from clean to
    dirty (mincore MINCORE_MODIFIED[_OTHER]) between samples, a lower bound of what the pager
    writes back for it (a page dirtied again before it was cleaned counts once)."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int64]
    libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p]
    pg = os.sysconf("SC_PAGE_SIZE")
    maps = {}
    for n in sorted(os.listdir(server_dir)):
        p = os.path.join(server_dir, n)
        try:
            if not os.path.isfile(p) or os.path.getsize(p) == 0:
                continue
            size = os.path.getsize(p)
            fd = os.open(p, os.O_RDONLY)
        except OSError:
            continue
        a = libc.mmap(None, size, 1, 1, fd, 0)  # PROT_READ, MAP_SHARED
        os.close(fd)
        if a in (None, ctypes.c_void_p(-1).value):
            continue
        maps[n] = {"addr": a, "size": size, "prev": None, "new": 0, "now": 0}
    t_end = time.monotonic() + secs
    while time.monotonic() < t_end:
        for e in maps.values():
            vec = ctypes.create_string_buffer((e["size"] + pg - 1) // pg)
            if libc.mincore(e["addr"], e["size"], vec) != 0:
                continue
            cur = bytes(b & 0x14 for b in vec.raw)
            if e["prev"] is not None:
                e["new"] += sum(1 for x, y in zip(e["prev"], cur) if not x and y)
            e["prev"], e["now"] = cur, sum(1 for y in cur if y)
        time.sleep(interval)
    print(f"server dir {server_dir}, {secs:.0f} s, page {pg}:")
    for n, e in sorted(maps.items(), key=lambda kv: -kv[1]["new"]):
        print(f"  {n:28s} size {e['size'] / 1e6:8.1f} MB  clean->dirty {e['new'] * pg / 1e6:8.1f} MB  "
              f"dirty now {e['now'] * pg / 1e6:6.1f} MB")


def selftest():
    me = os.getpid()
    r0 = rusage(me)
    assert r0 is not None, "proc_pid_rusage failed"
    import tempfile
    with tempfile.NamedTemporaryFile() as f:
        f.write(b"x" * (4 << 20))
        f.flush()
        os.fsync(f.fileno())
    r1 = rusage(me)
    assert r1[1] - r0[1] >= (4 << 20), (r0, r1)
    assert me in pids()
    print("diskwrites selftest ok")


def main(argv):
    if argv[:1] == ["--selftest"]:
        selftest()
        return 0
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["watch", "dirty"])
    ap.add_argument("--dir")
    ap.add_argument("--secs", type=float, default=60)
    ap.add_argument("--interval", type=float, default=0.25)
    ap.add_argument("--match", default=DEFAULT_MATCH)
    ap.add_argument("--prefix", help="only the processes of this Wine prefix (and its wineserver)")
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    if a.cmd == "dirty":
        dirty(a.dir, a.secs, a.interval if a.interval != 0.25 else 1.0)
        return 0
    res = watch(a.secs, a.interval, a.match, prefix=a.prefix)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(res, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
