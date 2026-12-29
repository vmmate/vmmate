#!/usr/bin/env python3 -I
"""Product-neutral host measurements for scripts/bench-vs.py: which processes belong to a Wine
prefix / CrossOver bottle / vmmate environment, their summed phys_footprint and CPU time, and
whether one of them shows an on-screen window.

Everything here is read-only and asks macOS for nothing that needs a privacy permission:
- windows: CGWindowListCopyWindowInfo(on-screen only), reading ONLY kCGWindowOwnerPID,
  kCGWindowLayer and kCGWindowBounds (never kCGWindowName or any capture API, which need Screen
  Recording). The same call vmmate's desktop launch uses (docs/designs/arm64-wine.md 12.3).
- memory/CPU: proc_pid_rusage(RUSAGE_INFO_V2) of this user's processes (ri_phys_footprint is
  Activity Monitor's "Memory"; user+system time in Mach ticks, converted to ns).
- membership: the process's environment (sysctl KERN_PROCARGS2, same-user processes only) names
  WINEPREFIX=<prefix>, or its working directory (proc_pidinfo PROC_PIDVNODEPATHINFO) is inside the
  prefix or the prefix's wineserver directory (/private/tmp/.wine-<uid>/server-<dev>-<ino>), or it
  descends from a launcher pid the caller started.
"""
import ctypes
import ctypes.util
import os
import struct

_libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
_proc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
_cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
_cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")


class _Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


_tb = _Timebase()
_libc.mach_timebase_info(ctypes.byref(_tb))
_libc.mach_absolute_time.restype = ctypes.c_uint64
TICK_NS = _tb.numer / _tb.denom


class RusageV2(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(n, ctypes.c_uint64) for n in (
        "user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups", "pageins", "wired_size",
        "resident_size", "phys_footprint", "proc_start_abstime", "proc_exit_abstime",
        "child_user_time", "child_system_time", "child_pkg_idle_wkups", "child_interrupt_wkups",
        "child_pageins", "child_elapsed_abstime", "diskio_bytesread", "diskio_byteswritten")]


_proc.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
_proc.proc_listallpids.argtypes = [ctypes.c_void_p, ctypes.c_int]
_proc.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
_proc.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]


def all_pids():
    n = _proc.proc_listallpids(None, 0)
    buf = (ctypes.c_int * (n + 256))()
    n = _proc.proc_listallpids(buf, ctypes.sizeof(buf))
    return [p for p in buf[:n] if p > 0]


def rusage(pid):
    """(footprint bytes, cpu ns, start abstime) or None."""
    r = RusageV2()
    if _proc.proc_pid_rusage(pid, 2, ctypes.byref(r)) != 0:
        return None
    return r.phys_footprint, int((r.user_time + r.system_time) * TICK_NS), r.proc_start_abstime


PROC_PIDTBSDINFO = 3
PROC_PIDVNODEPATHINFO = 9


def bsdinfo(pid):
    """(ppid, uid, pgid, comm) from PROC_PIDTBSDINFO, or None."""
    buf = ctypes.create_string_buffer(160)
    if _proc.proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, buf, 160) <= 0:
        return None
    raw = buf.raw
    # struct proc_bsdinfo: flags, status, xstatus, pid, ppid, uid, gid, ruid, rgid, svuid, svgid,
    # rfu_1 (u32 at 44), then comm[16] at 48, name[32], nfiles (96), pgid (100), ...
    ppid, uid = struct.unpack_from("<II", raw, 16)
    comm = raw[48:64].split(b"\0", 1)[0].decode(errors="replace")
    name = raw[64:96].split(b"\0", 1)[0].decode(errors="replace")
    pgid = struct.unpack_from("<I", raw, 100)[0]
    return ppid, uid, pgid, name or comm


def cwd(pid):
    buf = ctypes.create_string_buffer(2352)
    if _proc.proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, buf, 2352) <= 0:
        return None
    return buf.raw[152:152 + 1024].split(b"\0", 1)[0].decode(errors="replace")


def exe_path(pid):
    buf = ctypes.create_string_buffer(4096)
    n = _proc.proc_pidpath(pid, buf, 4096)
    return buf.raw[:n].decode(errors="replace") if n > 0 else None


_libc.sysctl.argtypes = [ctypes.POINTER(ctypes.c_int), ctypes.c_uint, ctypes.c_void_p,
                         ctypes.POINTER(ctypes.c_size_t), ctypes.c_void_p, ctypes.c_size_t]


def procargs(pid):
    """(argv list, env dict) via KERN_PROCARGS2, or None (other users' processes, races)."""
    mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2
    size = ctypes.c_size_t(1 << 18)
    buf = ctypes.create_string_buffer(size.value)
    if _libc.sysctl(mib, 3, buf, ctypes.byref(size), None, 0) != 0:
        return None
    raw = buf.raw[:size.value]
    if len(raw) < 4:
        return None
    argc = struct.unpack_from("<i", raw, 0)[0]
    rest = raw[4:]
    # exec path, then NUL padding, then argv[argc], then env
    end = rest.find(b"\0")
    i = end
    while i < len(rest) and rest[i] == 0:
        i += 1
    parts = rest[i:].split(b"\0")
    argv = [p.decode(errors="replace") for p in parts[:argc]]
    env = {}
    for p in parts[argc:]:
        if not p:
            break
        k, _, v = p.decode(errors="replace").partition("=")
        env[k] = v
    return argv, env


def server_dir(prefix):
    st = os.stat(prefix)
    return f"/private/tmp/.wine-{os.getuid()}/server-{st.st_dev:x}-{st.st_ino:x}"


class Membership:
    """Which of this user's processes belong to one environment. Facts about a pid are cached by
    (pid, start time) so a sample costs one rusage per process plus the new processes' lookups."""

    def __init__(self, prefixes, roots=(), exclude=()):
        self.prefixes = [os.path.realpath(p) for p in prefixes]
        self.serverdirs = []
        for p in self.prefixes:
            try:
                self.serverdirs.append(server_dir(p))
            except OSError:
                pass
        self.roots = set(roots)
        self.exclude = set(exclude) | {os.getpid()}
        self.cache = {}  # (pid, start) -> (member, name)
        self.uid = os.getuid()

    def _inside(self, path):
        if not path:
            return False
        rp = path if path.startswith("/private/") else ("/private" + path if path.startswith("/tmp/") else path)
        for base in self.prefixes + self.serverdirs:
            for cand in (path, rp):
                if cand == base or cand.startswith(base + "/"):
                    return True
        return False

    def _facts(self, pid, ppid_of):
        info = bsdinfo(pid)
        if not info:
            return False, None
        ppid, uid, _pgid, name = info
        if uid != self.uid or pid in self.exclude:
            return False, name
        # descendants of the launcher pids
        seen, p = 0, pid
        while p > 1 and seen < 64:
            if p in self.roots:
                return True, name
            p = ppid_of(p)
            seen += 1
        if self._inside(cwd(pid)):
            return True, name
        pa = procargs(pid)
        if pa:
            wp = pa[1].get("WINEPREFIX")
            if wp and self._inside(os.path.realpath(wp)):
                return True, name
        return False, name

    def sample(self):
        """{pid: (footprint, cpu_ns, name)} of the environment's live processes."""
        ppids = {}

        def ppid_of(p):
            if p not in ppids:
                i = bsdinfo(p)
                ppids[p] = i[0] if i else 0
            return ppids[p]

        out = {}
        now = _libc.mach_absolute_time()
        for pid in all_pids():
            ru = rusage(pid)
            if not ru:
                continue
            key = (pid, ru[2])
            if key in self.cache:
                member, name = self.cache[key]
            else:
                member, name = self._facts(pid, ppid_of)
                # a process younger than 2 s may still be between fork and exec/chdir: decide again
                if member or (now - ru[2]) * TICK_NS > 2e9:
                    self.cache[key] = (member, name)
            if member:
                out[pid] = (ru[0], ru[1], name)
        return out


# ---------- windows (owner pid, layer, bounds only) ----------

_cf.CFArrayGetCount.restype = ctypes.c_long
_cf.CFArrayGetCount.argtypes = [ctypes.c_void_p]
_cf.CFArrayGetValueAtIndex.restype = ctypes.c_void_p
_cf.CFArrayGetValueAtIndex.argtypes = [ctypes.c_void_p, ctypes.c_long]
_cf.CFDictionaryGetValue.restype = ctypes.c_void_p
_cf.CFDictionaryGetValue.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
_cf.CFNumberGetValue.restype = ctypes.c_bool
_cf.CFNumberGetValue.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p]
_cf.CFRelease.argtypes = [ctypes.c_void_p]
_cg.CGWindowListCopyWindowInfo.restype = ctypes.c_void_p
_cg.CGWindowListCopyWindowInfo.argtypes = [ctypes.c_uint32, ctypes.c_uint32]


class _CGRect(ctypes.Structure):
    _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double), ("w", ctypes.c_double), ("h", ctypes.c_double)]


_cg.CGRectMakeWithDictionaryRepresentation.restype = ctypes.c_bool
_cg.CGRectMakeWithDictionaryRepresentation.argtypes = [ctypes.c_void_p, ctypes.POINTER(_CGRect)]
K_OWNER = ctypes.c_void_p.in_dll(_cg, "kCGWindowOwnerPID")
K_LAYER = ctypes.c_void_p.in_dll(_cg, "kCGWindowLayer")
K_BOUNDS = ctypes.c_void_p.in_dll(_cg, "kCGWindowBounds")
K_NUMBER = ctypes.c_void_p.in_dll(_cg, "kCGWindowNumber")
ON_SCREEN_ONLY = 1
EXCLUDE_DESKTOP = 16
CF_SINT32 = 3


def windows():
    """[(owner pid, layer, w, h)] of on-screen windows, front to back. No names: no permission needed."""
    return [(p, l, w, h) for p, l, _x, _y, w, h in windows_geo()]


def windows_geo():
    """[(owner pid, layer, x, y, w, h)] of on-screen windows, front to back (window server order)."""
    return [(p, l, x, y, w, h) for p, l, x, y, w, h, _n in windows_full()]


def window_ids(pids, min_side=48):
    """[(window number, pid, w, h)] of the normal-layer on-screen windows owned by `pids`, largest first
    (for `screencapture -l`, which the caller runs only after CGPreflightScreenCaptureAccess)."""
    out = [(n, p, w, h) for p, l, _x, _y, w, h, n in windows_full() if p in pids and l == 0 and w >= min_side and h >= min_side]
    return sorted(out, key=lambda r: -(r[2] * r[3]))


def windows_full():
    """[(owner pid, layer, x, y, w, h, window number)] of on-screen windows, front to back."""
    arr = _cg.CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP, 0)
    if not arr:
        return []
    out = []
    try:
        for i in range(_cf.CFArrayGetCount(arr)):
            d = _cf.CFArrayGetValueAtIndex(arr, i)
            vals = []
            for k in (K_OWNER, K_LAYER, K_NUMBER):
                n = _cf.CFDictionaryGetValue(d, k)
                v = ctypes.c_int32(0)
                if n:
                    _cf.CFNumberGetValue(n, CF_SINT32, ctypes.byref(v))
                vals.append(v.value)
            r = _CGRect()
            b = _cf.CFDictionaryGetValue(d, K_BOUNDS)
            if b:
                _cg.CGRectMakeWithDictionaryRepresentation(b, ctypes.byref(r))
            out.append((vals[0], vals[1], r.x, r.y, r.w, r.h, vals[2]))
    finally:
        _cf.CFRelease(arr)
    return out


def env_window(pids, min_side=48):
    """The first normal-layer on-screen window owned by one of `pids`, as (pid, w, h), or None."""
    for pid, layer, w, h in windows():
        if pid in pids and layer == 0 and w >= min_side and h >= min_side:
            return pid, w, h
    return None


# ---------- keeping the benchmark window visible (NSRunningApplication hide/unhide) ----------
# A window fully covered by another app's window is occluded and macOS throttles its presents, so
# a windowed run must not sit behind e.g. a full-screen Terminal. NSRunningApplication's hide and
# unhide need no permission and raise no prompt; they hide an app's windows (nothing is stopped).

_objc = ctypes.CDLL("/usr/lib/libobjc.dylib")
ctypes.CDLL("/System/Library/Frameworks/AppKit.framework/AppKit")
_objc.objc_getClass.restype = ctypes.c_void_p
_objc.objc_getClass.argtypes = [ctypes.c_char_p]
_objc.sel_registerName.restype = ctypes.c_void_p
_objc.sel_registerName.argtypes = [ctypes.c_char_p]
_send_pid = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_int)(("objc_msgSend", _objc))
_send_bool = ctypes.CFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)(("objc_msgSend", _objc))


def _running_app(pid):
    cls = _objc.objc_getClass(b"NSRunningApplication")
    return _send_pid(cls, _objc.sel_registerName(b"runningApplicationWithProcessIdentifier:"), pid)


def covering_pids(env_pids):
    """Pids of the apps with a normal-layer window in front of, and overlapping, the frontmost
    normal window of `env_pids` (empty when it is uncovered or has no window)."""
    ahead, target = [], None
    for pid, layer, x, y, w, h in windows_geo():
        if layer != 0:
            continue
        if pid in env_pids:
            target = (x, y, w, h)
            break
        ahead.append((pid, x, y, w, h))
    if not target:
        return set()
    tx, ty, tw, th = target
    return {pid for pid, x, y, w, h in ahead
            if x < tx + tw and tx < x + w and y < ty + th and ty < y + h and pid not in env_pids}


class Hider:
    """Hides the apps that cover a measured window (NSRunningApplication hide; no permission, no
    prompt) and unhides exactly those afterwards. Decided 2026-10-21 (hiding covering windows during
    runs is allowed), windowed runs only. The pids are kept in `state` (JSON) while hidden, so a run killed
    even with SIGKILL is repaired by the next Hider (recover())."""

    def __init__(self, state):
        self.state, self.hidden = state, []
        self.recover()

    def _save(self):
        import json
        tmp = self.state + ".tmp"
        with open(tmp, "w") as f:
            json.dump(self.hidden, f)
        os.replace(tmp, self.state)

    def recover(self):
        import json
        try:
            left = json.load(open(self.state))
        except (OSError, ValueError):
            return
        unhide_apps(left)
        os.unlink(self.state)

    def cover_check(self, env_pids):
        """Hide whatever covers the env's window now; returns the newly hidden pids."""
        new = []
        for pid in sorted(covering_pids(env_pids)):
            if pid in self.hidden or pid == os.getpid():
                continue
            app = _running_app(pid)
            if not app:
                continue
            # recorded before the hide, so a run stopped right after it still restores the app
            self.hidden.append(pid)
            self._save()
            if _send_bool(app, _objc.sel_registerName(b"hide")):
                new.append(pid)
        return new

    def restore(self):
        unhide_apps(self.hidden)
        self.hidden = []
        try:
            os.unlink(self.state)
        except OSError:
            pass


def unhide_apps(pids):
    for pid in pids:
        app = _running_app(pid)
        if app:
            _send_bool(app, _objc.sel_registerName(b"unhide"))


def front_cover(pids):
    """How many other apps' normal windows are in front of the first window of `pids` (z order)."""
    n = 0
    for pid, layer, w, h in windows():
        if layer != 0:
            continue
        if pid in pids:
            return n
        n += 1
    return None


if __name__ == "__main__":
    import json
    ws = windows()
    print(json.dumps({"tick_ns": TICK_NS, "windows": len(ws), "sample": ws[:3], "self": rusage(os.getpid()),
                      "self_args": (procargs(os.getpid()) or [[]])[0][:3], "cwd": cwd(os.getpid()),
                      "bsd": bsdinfo(os.getpid())}))
