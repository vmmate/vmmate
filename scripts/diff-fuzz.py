#!/usr/bin/env python3 -I
"""Differential fuzz harness for rustmods modules before their default flips (generalised from the CRT
fuzzer's model): the same cases go to vmmate's module and to Wine's (the module
set's <m>_wine.dll, or Wine's own code path), each arm in its own process, in one fresh environment.

  scripts/diff-fuzz.py run <target> [--seed N] [--cases N] [--chunk N] [--faces aarch64,arm64ec]
        [--budget 50m] [--state FILE] [--fresh] [--sets DIR] [--vmm PATH] [--base B] [--keep]
        [--max-min N] [--no-lock] [--save DIR]
  scripts/diff-fuzz.py regress <target|all> [--faces ...]   replay tests/engine/difffuzz/regress/<target>.cases
  scripts/diff-fuzz.py list

Arms: `oracle` (the target's oracle environment: the module set's kill switch VMMATE_<M>_WINE=*, so every
export runs Wine's copy, or Wine's own engine path, e.g. VMMATE_GDI=0) and `ours` (the Rust module). A probe
(tests/engine/difffuzz/dfz_<target>.c on dfz.h) prints one hash per case over the case's record: return
values, last error / NTSTATUS / HRESULT, output lengths, which output bytes changed and their hash, handle
identities (numbered per case, never values). Differing cases are replayed verbosely on both arms, classified
(the target's known Windows-vs-Wine rules: where ours matches Windows the difference is
`known`, documented in the rule), minimised (ddmin over the case bytes, every round one process per arm) and
appended to the target's regression file. A crash (no "C" line after a case's "B" line) or a hang is recorded
for that arm and the run continues after the case.

Proof the Rust path ran: VMMATE_MODSTATS on every chunk of both arms: ours must serve calls in Rust, the
oracle none (targets without module counters check a log line, e.g. vmmate-gdi's VMMATE_GDI_LOG).

Queue runner: resumable (state file, default ~/.vmmate/work/diff-fuzz/state/<target>-s<seed>.json; the next
run continues at the saved case), `--budget` ends a run early with exit 75 (paused) as does SIGTERM; exit 0
when every case ran and nothing unclassified differs, 1 otherwise. The last line is
  DIFF-FUZZ SUMMARY target=<t> status=<done|paused|failed> cases=<ran>/<want> execs=<n> agree=<n> ...
after a line naming what the ours arm ran (wic: full, wic2: full + VMMATE_WIC2, wicg: guard-only):
  DIFF-FUZZ OURS target=<t> level=<level> ours_env=<the ours arm's switches> observed=<face>:<level>;...
For a target with a "module_level", observed is the level the module itself wrote on each face (vmmate-wic
writes <VMMATE_MODSTATS dir>/windowscodecs-<face>-<pid>.level, "level=<name>", at load); a finished run fails
when a face's ours arm wrote none or any other level.
The run takes the `apps` lock (scripts/with-lock.sh) per chunk (setup, each chunk with its minimisation,
teardown), so a multi-hour run gives the slot back between chunks; not with --no-lock or when already held.
A probe that dies after its last finished case (e.g. at DLL detach) keeps the case's answer and counts as
exit-crash-<arm>. `--budget` is checked between chunks and inside minimisation, and bounds the lock and
admission waits (LK_DEADLINE): a wait past it pauses the run (exit 75) instead of eating the queue's limit.
Each probe runs under a host-side watchdog: one whose stdout stops growing for STALL_S seconds (180 before its
first line) is SIGKILLed and its case recorded as CRASH-hang (the probe's own per-case watchdog cannot fire when
the process spins in the fault path, e.g. Wine's bcrypt aborting in nettle on the oracle arm, 2026-11-04).
"""
import binascii
import hashlib
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(HERE)
MAIN = os.path.expanduser("~/Projects/vmmate")  # the main checkout's builds (controller, module sets)
PDIR = os.path.join(ROOT, "tests", "engine", "difffuzz")
WORK = os.path.expanduser("~/.vmmate/work/diff-fuzz")
CC = {"aarch64": ("aarch64-w64-mingw32-clang", "a64"), "arm64ec": ("x86_64-w64-mingw32-clang", "x64"),
      "i386": ("i686-w64-mingw32-clang", "x86")}
RUN_TIMEOUT = 600  # one probe process at most (a chunk of up to 400 cases)
STALL_S = 30  # host watchdog: no new probe output for this long ends the probe (DFZ_HOST_STALL overrides)
START_S = 180  # ... and before its first line (a Wine start under load)
PARK_GAP_S = 10  # a watchdog poll (1 s) that took longer than this: the driver was stopped (a park), not the probe slow
SERVER_WAIT_S = 60  # a killed wineserver must be gone, and the driver's own must hold the prefix, within this
SERVER_PERSIST_S = 600  # the driver's wineserver ends this long after its last client (a driver that died leaks nothing)
# vmmate-nt's default-on features with a server side (crates/vmmate-nt config.rs DEFAULT_ON) and their family
# switches. VMMATE_NT_OFF=<name> in the wineserver's environment kills the server side outright, VMMATE_NT_ON
# beside it does not keep it on: so no arm's switches may reach the shared server (RouteServer).
SERVER_FEATURES = {"afdfast": "VMMATE_NT_NET", "msgq": "VMMATE_NT_WAIT", "names": "VMMATE_NT_SECTION",
                   "hitcache": "VMMATE_NT_WM"}


def _env_int(name, default):
    v = os.environ.get(name, "")
    return int(v) if v.isdigit() and int(v) > 0 else default


def host_stall():
    """The host watchdog's bound: DFZ_HOST_STALL (default STALL_S), never below the probe's own per-case
    watchdog (DFZ_CASE_SECS, default 10) + 5 s, so a case the probe ends itself is reported by the probe."""
    return max(_env_int("DFZ_HOST_STALL", STALL_S), _env_int("DFZ_CASE_SECS", 10) + 5)


def watch(p, out_p, stall, start, total, park_gap=PARK_GAP_S, gaps=None):
    """Waits for our probe child `p` (stdout to the file `out_p`). SIGKILLs it when the file has not grown for
    `stall` s (`start` s before any output) or it ran `total` s; returns why, None when it exited by itself.
    Anything raised while waiting (Pause on SIGTERM) kills it too, so no probe outlives the run. Parked time does
    not count: a poll that took more than `park_gap` s means this driver was stopped (the queue runner's park:
    stop SIGSTOPs the job's processes for a quiet window, the probe with it), so the bounds move by that gap
    (attempt 3 of msgq seed 4, 2026-11-13: a replay killed for "no output for 4164 s", the parked time). Each
    such gap is appended to `gaps` (a list), for the callers that must tell a park from a hang."""
    t0 = last = prev = time.monotonic()
    size, why = 0, None
    try:
        while why is None:
            try:
                p.wait(timeout=1)
                return None
            except subprocess.TimeoutExpired:
                pass
            now = time.monotonic()
            if now - prev > park_gap:
                t0, last = t0 + now - prev, last + now - prev
                if gaps is not None:
                    gaps.append(now - prev)
                print(f"  watch: one poll took {now - prev:.0f} s (this driver was stopped): the "
                      f"{'stall' if size else 'start'} and total bounds move by {now - prev:.0f} s", flush=True)
            prev = now
            try:
                s = os.path.getsize(out_p)
            except OSError:
                s = size
            if s != size:
                size, last = s, now
            if now - last > (stall if size else start):
                why = f"no output for {now - last:.0f} s"
            elif now - t0 > total:
                why = f"ran {now - t0:.0f} s"
    finally:
        if p.poll() is None:
            p.kill()  # our own child
            p.wait()
    return why


# ---- targets --------------------------------------------------------------------------------------------
# known: [(name, fn)], fn(oracle_item, ours_item, oracle_items, ours_items, index) -> bool explains one
# differing record item; a mismatch is known when every differing item is explained (`explained`). A rule
# names a difference where vmmate follows Windows (its docstring gives the source) or where the arms may
# legitimately differ (an implementation-defined layout). Everything else is a finding.

def _items(rec):
    return [x for x in rec.split(";") if x]


def _diff_items(a, b):
    """The (oracle, ours) item pairs that differ, in order (a missing item is '')."""
    a, b = _items(a), _items(b)
    n = max(len(a), len(b))
    return [(a[i] if i < len(a) else "", b[i] if i < len(b) else "") for i in range(n)
            if (a[i] if i < len(a) else "") != (b[i] if i < len(b) else "")]


def _sig(oracle, ours):
    """A mismatch's signature (the minimiser keeps it): crash-<arm>, or the first differing item up to its
    '=' with the numbers replaced (`mN caps N N pN`, `getprop hN ObjectLength N`)."""
    if oracle.startswith("CRASH") or ours.startswith("CRASH"):
        return ("crash-oracle" if oracle.startswith("CRASH") else "") + ("crash-ours" if ours.startswith("CRASH") else "")
    d = _diff_items(oracle, ours)
    if not d:
        return ""
    x = d[0][0] or d[0][1]
    return re.sub(r"\b[0-9a-f]*\d[0-9a-f]*\b", "N", re.split(r" = |=|\[", x, maxsplit=1)[0]).strip()


def _no_le(x):
    return re.sub(r" le=\S+", "", x)


def _xi_lasterror(x, y, a, b, j):
    """XInput's contract is its return value; the last error after a call is whatever the implementation's
    internals left (Wine's hid enumeration leaves 0x36b7 on the first call), never an answer."""
    return _no_le(x) == _no_le(y)


_XI_CALL = re.compile(r"(m\d (\w+) [^=]*?) (p\d+) = (\d+) le=\S+$")


def _xi_args_first(x, y, a, b, j):
    """ours answers ERROR_BAD_ARGUMENTS (160) for a NULL out pointer, or XInputGetCapabilities(Ex) flags other
    than 0 and XINPUT_FLAG_GAMEPAD, before it looks at the pad; Wine looks at the pad first and answers
    ERROR_DEVICE_NOT_CONNECTED (1167) / ERROR_EMPTY (4306). vmmate-xinput follows Windows' xinput1_4 here
    (crates/vmmate-xinput/src/xi.rs `capabilities`). A Windows run should confirm the NULL-pointer
    order (open, docs/designs/diff-fuzz.md)."""
    m, n = _XI_CALL.match(x), _XI_CALL.match(y)
    if not m or not n or m.group(1) != n.group(1) or m.group(3) != n.group(3):
        return False
    if n.group(4) != "160" or m.group(4) not in ("1167", "4306"):
        return False
    if "0" in m.group(3)[1:]:
        return True
    f = m.group(1).split()
    flags = f[3] if m.group(2) == "caps" else f[4] if m.group(2) == "capsex" else None
    return flags is not None and int(flags, 16) & ~1 != 0


def _xi_battery_disconnected(x, y, a, b, j):
    """XInputGetBatteryInformation on a pad that is not there: ours writes BATTERY_TYPE_DISCONNECTED /
    BATTERY_LEVEL_EMPTY (zeros) as Windows documents for a disconnected device; Wine leaves the buffer."""
    return x.startswith("batt[2] chg=0{}") and y.startswith("batt[2] chg=2{0-1}") and j > 0 and \
        " = 1167" in a[j - 1] and " = 1167" in b[j - 1]


_WIC_COPY = re.compile(r"(\w+) copy (\d+),(\d+) (\d+)x(\d+) b(\d+) s(\d+) n(\d+) = ([0-9a-f]+)$")
_WIC_JPEG = "container 0 c814ee75"  # GUID_ContainerFormatJpeg's hash in dfz_wic.c


def _wic_after_copy(a, b, j, ok):
    """A px/tail item that follows a copy item the rule `ok` explains."""
    k = j - 1
    while k >= 0 and not _WIC_COPY.match(a[k]):
        k -= 1
    return k >= 0 and ok(a[k], b[k])


def _wic_short(x, y):
    m, n = _WIC_COPY.match(x), _WIC_COPY.match(y)
    if not m or not n or m.groups()[:8] != n.groups()[:8] or n.group(9) != "80070057":
        return False
    w, h, bpp, stride, size = (int(m.group(i)) for i in (4, 5, 6, 7, 8))
    return size < stride * (h - 1) + (w * bpp + 7) // 8


def _wic_short_buffer(x, y, a, b, j):
    """CopyPixels into a buffer smaller than stride * (rows - 1) + one row: ours answers E_INVALIDARG, as
    Windows does (Wine's own tests, dlls/windowscodecs/tests/bmpformat.c and converter.c, expect E_INVALIDARG
    for cbBufferSize one byte short); Wine's converter copies anyway (it checks stride * rows loosely or not
    at all, and may write past the caller's buffer). The px/tail items after it are explained with it."""
    if _WIC_COPY.match(x):
        return _wic_short(x, y)
    return x.split(" ")[1:2] in (["px"], ["tail"]) and _wic_after_copy(a, b, j, _wic_short)


def _wic_conv(x, y):
    m, n = _WIC_COPY.match(x), _WIC_COPY.match(y)
    return bool(m and n and m.groups()[:8] == n.groups()[:8] and m.group(1) == "conv"
                and m.group(9) in ("88982f81", "80004005") and (n.group(9) == "0" or _wic_short(x, y)))


def _wic_wine_converter(x, y, a, b, j):
    """IWICFormatConverter::CopyPixels where Wine's converter fails (WINCODEC_ERR_UNSUPPORTEDOPERATION for
    pairs it lacks, e.g. 16-bit PNG formats to 24bppBGR / 8bppGray / 64bppRGBA, or E_FAIL on a sub-rectangle)
    and ours converts: Windows' converter supports every pair of these formats (MSDN "Native Pixel Formats
    Overview", converter table). Ours' pixels on these pairs are checked by vmmate-wic's own tests, not here."""
    if _WIC_COPY.match(x):
        return _wic_conv(x, y)
    return x.split(" ")[1:2] in (["px"], ["tail"]) and _wic_after_copy(a, b, j, _wic_conv)


def _wic_jpeg_lossy(x, y, a, b, j):
    """JPEG pixels: IDCT and chroma upsampling are implementation-defined (libjpeg in Wine, zune-jpeg or
    AppleJPEG in ours, Microsoft's own codec on Windows: none is bit-exact with another). Accepted when every
    one of the 16 run means (each byte of a copy under 16 bytes) is within 4 levels; a broken decode is far
    outside that."""
    if _WIC_JPEG not in a or " px #" not in x or " px #" not in y or x.split()[0] != y.split()[0]:
        return False
    gx, gy = x.rsplit("g=", 1)[-1].split(","), y.rsplit("g=", 1)[-1].split(",")
    try:
        return len(gx) == len(gy) and all(abs(int(p) - int(q)) <= 4 for p, q in zip(gx, gy))
    except ValueError:
        return False


_WIC_REF = re.compile(r"@ref (\d+) (ijg|turbo) g=([\d,]*)$")


def _djpeg(var, default, banner, flag):
    """A host djpeg whose version banner names `banner` (from the env variable `var` or the defaults), or None."""
    for p in [os.environ.get(var)] if os.environ.get(var) else default:
        if not p or not os.access(p, os.X_OK):
            continue
        try:
            r = subprocess.run([p, flag], stdin=subprocess.DEVNULL, capture_output=True, timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            continue
        if banner in (r.stdout + r.stderr).decode(errors="replace"):
            return p
    return None


_DJPEG = {}


def _wic_djpeg(kind):
    if kind not in _DJPEG:
        _DJPEG[kind] = _djpeg("VMMATE_DFZ_DJPEG_IJG", [os.path.join(os.environ.get(
            "VMMATE_DFZ_TOOLS", os.path.expanduser("~/.cache/vmmate-difffuzz")), "jpeg-9e", "djpeg")],
            "DJPEG, version 9e", "-verbose") if kind == "ijg" else \
            _djpeg("VMMATE_DFZ_DJPEG_TURBO", ["/opt/homebrew/opt/jpeg-turbo/bin/djpeg",
                                              "/usr/local/opt/jpeg-turbo/bin/djpeg", "/usr/bin/djpeg"],
                   "libjpeg-turbo version", "-version")
    return _DJPEG[kind]


def _wic_ref_decode(djpeg, jpeg):
    """(width, channels, pixels) of djpeg's default decode (P5/P6), or None."""
    try:
        r = subprocess.run([djpeg, "-pnm"], input=jpeg, capture_output=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    f = r.stdout.split(maxsplit=4)
    if len(f) < 5 or f[0] not in (b"P5", b"P6") or f[3] != b"255":
        return None
    w, h, ch = int(f[1]), int(f[2]), 3 if f[0] == b"P6" else 1
    return (w, ch, f[4]) if len(f[4]) >= w * h * ch else None


def _wine_gray(r, g, b):
    """Wine's converter from 24bppBGR to 8bppGray (converter.c copypixels_to_8bppGray, Wine 9.0 to 11.0): BT.709
    weights on the stored values, then the sRGB transfer curve (to_sRGB_component), floor(+0.51). Computed in
    double where Wine uses float: a rounding step can differ by 1, which the rules' tolerance of 1 covers."""
    f = (r * 0.2126 + g * 0.7152 + b * 0.0722) / 255.0
    f = 12.92 * f if f <= 0.0031308 else 1.055 * f ** (1 / 2.4) - 0.055
    return int(f * 255.0 + 0.51)


def _wic_ref_means(img, tag, conv, m):
    """dfz_wic.c's run means of a copy (`m`: a _WIC_COPY match; 16 runs, or one per byte under 16 bytes)
    rebuilt from a reference decode, or None where the layout is not modelled: the native frame (24bppBGR or
    8bppGray) and the converter's BGRA, PBGRA (opaque) and BGR targets, 8bppGray from a gray frame, and 8bppGray
    from a colour frame (Wine's converter on both arms: ours serves no 8bppGray target, convert.rs TARGETS;
    `_wine_gray`). Other conversions stay unexplained."""
    w0, ch, px = img
    x, y, w, h, bpp, stride, size = (int(m.group(i)) for i in range(2, 9))
    fmt = (bpp, ch) if tag == "native" else (conv, ch) if tag == "conv" else None
    lay = {(24, 3): "bgr", (8, 1): "g", ("0", 3): "bgra", ("1", 3): "bgra", ("2", 3): "bgr",
           ("0", 1): "gbgra", ("1", 1): "gbgra", ("2", 1): "gbgr", ("3", 1): "g", ("3", 3): "cg"}.get(fmt)
    nb = {"bgr": 3, "g": 1, "bgra": 4, "gbgra": 4, "gbgr": 3, "cg": 1}.get(lay)
    if lay is None or bpp != 8 * nb or size == 0 or stride < w * nb:
        return None
    buf = bytearray([0xcd]) * size
    for r in range(h):
        for c in range(w):
            o = ((y + r) * w0 + x + c) * ch
            v = px[o:o + ch]
            if len(v) < ch:
                return None
            v = [_wine_gray(*v)] if lay == "cg" else [v[2], v[1], v[0]] if ch == 3 else \
                [v[0]] * (1 if lay == "g" else 3)
            for k, e in enumerate(v + [255] if nb == 4 else v):
                q = r * stride + c * nb + k
                if q < size:
                    buf[q] = e
    runs, run = (size, 1) if size < 16 else (16, size // 16)
    return [sum(buf[k * run:(k + 1) * run]) // run for k in range(runs)]


_WIC_ICO = "container 0 b2363baa"  # GUID_ContainerFormatIco's hash in dfz_wic.c


def _wic_ico_pal_past(data):
    """Whether the ICO entry dfz_wic.c's case takes (its first parameter byte & 2 and several entries: the last,
    else the first) is an uncompressed DIB of 8 bits or fewer per pixel with a pixel index at or past the palette
    Wine's BmpFrameDecode_CopyPalette hands out: ClrUsed entries (capped at 2**bits), 2**bits when ClrUsed is 0, a
    core header's always whole. The pixels follow ClrUsed entries (Wine's packed-DIB image_offset). Work is
    bounded by the bytes present."""
    b = data[4:]
    if len(data) < 4 or b[:4] != b"\0\0\1\0" or len(b) < 6:
        return False
    n = int.from_bytes(b[4:6], "little")
    at = 6 + 16 * (n - 1 if data[0] & 2 and n > 1 else 0)
    if not n or len(b) < at + 16:
        return False
    d = b[int.from_bytes(b[at + 12:at + 16], "little"):]
    hs = int.from_bytes(d[:4], "little")
    if len(d) < 40 or hs < 40 or hs > len(d):
        return False
    w = abs(int.from_bytes(d[4:8], "little", signed=True))
    h = abs(int.from_bytes(d[8:12], "little", signed=True)) // 2
    bits, comp, used = (int.from_bytes(d[14:16], "little"), int.from_bytes(d[16:20], "little"),
                        int.from_bytes(d[32:36], "little"))
    if bits not in (1, 2, 4, 8) or comp != 0 or not 0 < used < 1 << bits:
        return False
    stride, start = (w * bits + 31) // 32 * 4, hs + 4 * used
    if not stride or start >= len(d):
        return False
    per = 8 // bits
    for y in range(min(h, (len(d) - start) // stride + 1)):
        row = d[start + y * stride:start + y * stride + (w * bits + 7) // 8]
        k = 0
        for byte in row:
            for s in range(per):
                if k < w and (byte >> (8 - bits * (s + 1))) & ((1 << bits) - 1) >= used:
                    return True
                k += 1
    return False


def _wic_too_big(w, h, bpp):
    """crates/vmmate-wic/src/oflow.rs frame_too_big, modelled apart: the row bit count, the DWORD-aligned row bytes or
    row * height reaches 2**31 (Wine forms them in 32-bit integers and indexes the copy with a signed INT)."""
    bits = w * bpp
    row = (bits + 31) // 32 * 4
    return bits >= 1 << 31 or row >= 1 << 31 or row * h >= 1 << 31


def _wic_dib_too_big(dib, ico):
    """Whether Wine lays out a frame for the DIB at dib[0..] (BmpDecoder_ReadHeaders: a header size it takes and a
    compression it reads: BI_RGB, RLE8, RLE4, BI_BITFIELDS but not Huffman 1D in a BITMAPCOREHEADER2) whose size is
    over the bound: bV5Width as UINT, |bV5Height| (halved in an ICO, whose frame is 32bpp), RLE frames 32bpp."""
    le = lambda at, n: int.from_bytes(dib[at:at + n], "little") if len(dib) >= at + n else None
    size = le(0, 4)
    if size not in (12, 40, 64, 108, 124):
        return False
    if size == 12:
        w, h, bpp, comp = le(4, 2), le(6, 2), le(10, 2), 0
    else:
        w, h, bpp, comp = le(4, 4), le(8, 4), le(14, 2), le(16, 4)
        comp = comp or 0
        if h is not None:
            h = abs(h - (1 << 32) if h >= 1 << 31 else h)
    if None in (w, h, bpp) or comp > 3 or (size == 64 and comp == 3):
        return False
    h = h // 2 if ico else h
    return _wic_too_big(w, h, 32 if comp in (1, 2) else bpp) or (ico and _wic_too_big(w, h, 32))


def _wic_guard_class(b):
    """Whether the guard's rule refuses the file b (a BMP, or an ICO entry's DIB or PNG wherever it lies)."""
    if b[:2] == b"BM":
        return _wic_dib_too_big(b[14:], False)
    if b[:4] != b"\0\0\1\0" or len(b) < 6:
        return False
    for k in range(int.from_bytes(b[4:6], "little")):
        slot = b[6 + 16 * k:22 + 16 * k]
        if len(slot) < 16:
            return False
        img = b[int.from_bytes(slot[12:16], "little"):][:40]
        if img[:4] == b"\x89PNG":
            if len(img) >= 24 and _wic_too_big(int.from_bytes(img[16:20], "big"), int.from_bytes(img[20:24], "big"), 32):
                return True
        elif _wic_dib_too_big(img, True):
            return True
    return False


def _wic_guard_refused(oracle, ours, data):
    """known:wic-guard-size-class. The guard (both levels; docs/designs/wic-guard-only.md) refuses at decoder creation,
    with E_FAIL, a BMP or ICO whose frame Wine would lay out over 2**31 bytes (oflow.rs THE RULE), where Wine
    creates the decoder and faults or fails later, at its GetFrame or CopyPixels (the conservative class refused at
    create). Excused only when ours' record is the oracle's up to the decoder
    and ends at "decoder 80004005", the oracle's record has its own, different decoder item there and shows no
    successful copy of the whole frame, and this module's own model of the rule (from the case bytes data[4:],
    not from ours' code) puts the file in the class."""
    a, b = _items(oracle), _items(ours)
    if not b or b[-1] != "decoder 80004005" or a[:len(b) - 1] != b[:-1] or len(a) < len(b):
        return False
    if not a[len(b) - 1].startswith("decoder ") or a[len(b) - 1] == b[-1]:
        return False
    # Wine decoding the whole frame shows the file is not one it faults or fails on later
    if _has_success_copy(oracle, _WIC_BMP) or _has_success_copy(oracle, _WIC_ICO):
        return False
    return _wic_guard_class(data[4:])


def _wic_rle_unwritten(data):
    """Whether Wine's BmpFrameDecode_ReadRLE8/ReadRLE4 (bmpdecode.c:461-722; chosen by biCompression 1/2 whatever
    the bit count) leaves a pixel of the BMP file data[4:] unwritten: one a delta, end of line or end of bitmap
    skips (the frame is malloc'd, bmpdecode.c:483/607), or one whose index is past the entries it reads into its
    stack palette (ClrUsed when 0 < ClrUsed < 256, or < 16 for RLE4; else 256 / 16). None when the walk fails as
    Wine's does (no frame), or for a frame over 4M pixels (not walked)."""
    b = data[4:]
    if len(b) < 54 or b[:2] != b"BM" or int.from_bytes(b[14:18], "little") < 40:
        return None
    comp = int.from_bytes(b[30:34], "little")
    w, h = int.from_bytes(b[18:22], "little"), abs(int.from_bytes(b[22:26], "little", signed=True))
    used, off = int.from_bytes(b[46:50], "little"), int.from_bytes(b[10:14], "little")
    if comp not in (1, 2) or not w or not h or w * h > 4 << 20:
        return None
    four = comp == 2
    npal = used if 0 < used < (16 if four else 256) else 16 if four else 256
    if 14 + int.from_bytes(b[14:18], "little") + 4 * npal > len(b):
        return None
    seen, past, pos, x, y = bytearray(w * h), False, off, 0, 0

    def rd():
        nonlocal pos
        if pos >= len(b):
            raise EOFError
        pos += 1
        return b[pos - 1]

    def put(i):
        nonlocal x, past
        seen[y * w + x], past, x = 1, past or i >= npal, x + 1

    try:
        while y < h:
            n = rd()
            if n:
                c = rd()
                pair = (c >> 4, c & 15) if four else (c, c)
                k = 0
                while n and x < w:
                    n -= 1
                    put(pair[k])
                    k ^= 1
                continue
            e = rd()
            if e == 0:
                x, y = 0, y + 1
            elif e == 1:
                break
            elif e == 2:
                x += rd()
                y += rd()
            else:
                n, got = e, 0
                while n and x < w:
                    n -= 1
                    c = rd()
                    got += 1
                    if not four:
                        put(c)
                        continue
                    put(c >> 4)
                    if not n or x >= w:
                        break
                    n -= 1
                    put(c & 15)
                if (got if four else e) & 1:
                    rd()
    except EOFError:
        return None
    return past or not all(seen)


def _wic_gif_last_unwritten(data):
    """Whether Wine's ungif leaves the last pixel of the GIF frame dfz_wic.c's case takes (its first parameter byte & 2
    and several images: the last, else the first) unwritten: DGifDecompressLine accepts the EOF code one pixel
    early (ungif.c:643-650: `i++` without writing Line[i]) and DGifSlurp mallocs RasterBits (ungif.c:870), so that
    byte is heap garbage. A mirror of DGifSlurp's walk and of DGifDecompressLine; None when Wine's walk fails (no
    frame), on anything it does not model, or for an image over 4M pixels (not walked)."""
    b, pos = data[4:], 13
    if len(data) < 4 or b[:3] != b"GIF" or len(b) < 13:
        return None
    if b[10] & 0x80:
        pos += 3 << ((b[10] & 7) + 1)
    hits = []
    try:
        while True:
            t = b[pos]
            pos += 1
            if t == 0x3b:
                break
            if t == 0x21:
                pos += 1
                while b[pos]:
                    pos += 1 + b[pos]
                pos += 1
                continue
            if t != 0x2c:
                return None
            w, h, fl = int.from_bytes(b[pos + 4:pos + 6], "little"), int.from_bytes(b[pos + 6:pos + 8], "little"), b[pos + 8]
            pos += 9 + (3 << ((fl & 7) + 1) if fl & 0x80 else 0)
            if not w * h or w * h > 4 << 20:
                return None
            bpp = b[pos]
            pos += 1
            clear, eof = 1 << bpp, (1 << bpp) + 1
            run, bits, max1 = eof + 1, bpp + 1, 1 << (bpp + 1)
            prefix, suffix, stack = [4098] * 4096, [None] * 4096, []
            left, dword, state, last, i, n, hit = 0, 0, 0, 4098, 0, w * h, False
            while i < n:
                if bits > 12:
                    return None
                while state < bits:
                    if not left:
                        left = b[pos]
                        if not left:
                            return None
                        pos += 1
                    dword |= b[pos] << state
                    pos, left, state = pos + 1, left - 1, state + 8
                code, dword, state = dword & ((1 << bits) - 1), dword >> bits, state - bits
                if run < 4097:
                    run += 1
                    if run > max1 and bits < 12:
                        max1, bits = max1 << 1, bits + 1
                if code == eof:
                    if i != n - 1:
                        return None
                    i, hit = i + 1, True
                    continue
                if code == clear:
                    prefix = [4098] * 4096
                    run, bits, max1, last = eof + 1, bpp + 1, 1 << (bpp + 1), 4098
                    continue
                if code < clear:
                    i += 1
                else:
                    if prefix[code] == 4098:
                        if code != run - 2:
                            return None
                        cp = last
                        k, ch = 0, last
                        while ch > clear and k <= 4095:
                            ch, k = prefix[ch], k + 1
                        suffix[run - 2] = ch
                        stack.append(ch)
                    else:
                        cp = code
                    k = 0
                    while k <= 4095 and clear < cp <= 4095:
                        k += 1
                        stack.append(suffix[cp])
                        cp = prefix[cp]
                    if k + 1 >= 4095 or cp > 4095 or None in stack:
                        return None
                    stack.append(cp)
                    while stack and i < n:
                        stack.pop()
                        i += 1
                if last != 4098:
                    prefix[run - 2] = last
                    ch, k = last if code == run - 2 else code, 0
                    while ch > clear and k <= 4095:
                        ch, k = prefix[ch], k + 1
                    suffix[run - 2] = ch
                last = code
            pos += left
            while b[pos]:
                pos += 1 + b[pos]
            pos += 1
            hits.append(hit)
    except IndexError:
        return None
    if not hits:
        return None
    return hits[-1] if data[0] & 2 and len(hits) > 1 else hits[0]


def _wic_garbage_px(x, y, a, b, j):
    """A px item after a copy both arms made the same way and that succeeded (the rules over Wine's garbage)."""
    if " px #" not in x or " px #" not in y or x.split()[0] != y.split()[0]:
        return False
    k = j - 1
    while k >= 0 and not _WIC_COPY.match(a[k]):
        k -= 1
    m = _WIC_COPY.match(a[k]) if k >= 0 else None
    return bool(m and a[k] == b[k] and m.group(1) == x.split()[0] and m.group(9) == "0")


_WIC_GIF = "container 0 871a05c7"  # GUID_ContainerFormatGif's hash in dfz_wic.c


def _wic_gif_lastpixel_uninit(x, y, a, b, j):
    """Pixels of a GIF frame whose EOF code arrives one pixel early (the "@giflast unwritten" item, from the case's
    bytes): Wine's ungif.c:643-650 accepts it with `i++` and never writes the frame's last pixel, and DGifSlurp
    mallocs RasterBits (ungif.c:870), so that pixel is heap garbage. Without VMMATE_WIC2 the GIF decoder is Wine's
    on both arms (com/multi.rs accepts): seed 6 case 1632 (arm64ec) moved with the process's heap history, the
    last pixel the only one that differed. Ours (VMMATE_WIC2=1, codec/gif.rs) writes 0 there; Windows' value is
    untested. Explained only when both copies made the same call and succeeded."""
    return "@giflast unwritten" in a and _WIC_GIF in a and _WIC_GIF in b and _wic_garbage_px(x, y, a, b, j)


def _wic_ico_palette_uninit(x, y, a, b, j):
    """Pixels of an ICO entry that is an indexed DIB with a pixel index at or past its palette's ClrUsed entries
    (the "@icopal past" item, from the case's bytes): Wine reads uninitialised stack for palette indices past
    ClrUsed (converter.c). Its icoformat.c ReadIcoDib converts the entry to 32bppBGRA through WICConvertBitmapSource,
    and copypixels_to_32bppBGRA fills a `WICColor colors[2/4/16/256]` on the stack with the palette's ClrUsed
    colours only, then reads `colors[index]` (Wine 9.0 converter.c:388-419 for 8 bits). Without VMMATE_WIC2 the
    ICO decoder is Wine's on both arms (com/multi.rs accepts), so both arms read stack garbage that depends on the
    process's history: seed 6 case 17925 moved between ours' replays on aarch64 and differed on every replay on
    arm64ec. Ours' own ICO path (VMMATE_WIC2=1) maps such an index to colour 0 (convert.rs, tests/difffuzz_regress.rs
    ico_s6_17925_index_past_palette_is_colour_0); what Windows answers is untested. Explained only when both copies
    made the same call and succeeded."""
    return "@icopal past" in a and _WIC_ICO in a and _WIC_ICO in b and _wic_garbage_px(x, y, a, b, j)


def _wic_evidence(data, a, b):
    """Host-side items from the case's bytes: "@icopal past" for wic-ico-pal-uninit (_wic_ico_pal_past), "@giflast
    unwritten" for wic-gif-lastpixel-uninit (_wic_gif_last_unwritten), "@bmprle unwritten" for wic-bmp-rle-uninit
    (_wic_rle_unwritten). And
    reference decodes for wic-jpeg-ijg-upsampling: for each differing JPEG px item j after a copy
    both arms made identically and successfully, "@ref j ijg g=..." (IJG libjpeg 9e's djpeg, defaults: Wine's
    and CrossOver's windowscodecs decoder) and "@ref j turbo g=..." (libjpeg-turbo's djpeg, defaults: the
    decoder ours follows), as dfz_wic.c's run means of the same copy. Empty when a djpeg is missing (the rule
    then never fires; scripts/ijg-djpeg.sh builds the IJG one)."""
    if data and _WIC_ICO in a and _WIC_ICO in b:
        return ["@icopal past"] if _wic_ico_pal_past(data) else []
    if data and _WIC_GIF in a and _WIC_GIF in b:
        return ["@giflast unwritten"] if _wic_gif_last_unwritten(data) else []
    if data and _WIC_BMP in a and _WIC_BMP in b:
        return ["@bmprle unwritten"] if _wic_rle_unwritten(data) else []
    if _WIC_JPEG not in a or _WIC_JPEG not in b or len(a) != len(b) or not data:
        return []
    jobs = []
    for j, (x, y) in enumerate(zip(a, b)):
        if x == y or " px #" not in x or " px #" not in y:
            continue
        k = j - 1
        while k >= 0 and not _WIC_COPY.match(a[k]):
            k -= 1
        m = _WIC_COPY.match(a[k]) if k >= 0 else None
        if m and a[k] == b[k] and m.group(9) == "0" and m.group(1) == x.split()[0]:
            conv = next((i.split()[1] for i in a[:k] if i.startswith("convinit ")), None)
            jobs.append((j, m.group(1), conv, m))
    tools = {kind: _wic_djpeg(kind) for kind in ("ijg", "turbo")}
    if not jobs or None in tools.values():
        return []
    imgs = {kind: _wic_ref_decode(p, data[4:]) for kind, p in tools.items()}
    ev = []
    for j, tag, conv, m in jobs:
        for kind in ("ijg", "turbo"):
            g = _wic_ref_means(imgs[kind], tag, conv, m) if imgs[kind] else None
            if g is not None:
                ev.append(f"@ref {j} {kind} g=" + ",".join(map(str, g)))
    return ev


def _wic_jpeg_ijg_upsampling(x, y, a, b, j):
    """JPEG pixels beyond wic-jpeg-lossy's 4 levels where both arms are the reference decoder of their libjpeg
    family: Wine's (and CrossOver 26.3's) windowscodecs links IJG libjpeg 9e/9f with default settings, whose
    chroma upsampling (IJG 7+) goes through the scaled IDCT, while ours (zune-jpeg) follows libjpeg-turbo's
    triangle filter; on small copies of 4:2:0 frames the run means differ by up to ~15 (Linux Wine 9.0
    seed-2: 33 of 38 such cases reproduced by IJG djpeg). Accepted only when the driver's host
    evidence shows IJG djpeg within 1 of the oracle in every run and libjpeg-turbo's djpeg within 1 of ours,
    for the same successful copy on both arms. Without the evidence (no djpeg on the host) it stays open.
    A copy under 32 bytes has one sample per run (dfz_wic.c: 16 runs of size // 16 bytes, or one per byte under
    16), where zune-jpeg and libjpeg-turbo are not bit-exact: ours may be 2 off libjpeg-turbo there (block PP2,
    Linux seed-2: 6 of 7 such items at 2, none at 3; on averaged runs 0 or 1). A copy of 32 to 47 bytes averages
    two samples per run, and the floored mean of two samples 2 and 1 off is 2 off (WIC-S92-8820, Mac seed 92 case
    8820: a 5x2 copy of 40 bytes, ours 34 and 12 against libjpeg-turbo's 32 and 11 in run 11, every other run
    within 1; zune-jpeg is within 2 of libjpeg-turbo on every sample of that 37x23 frame, 131 of 2553 at 2), so
    those keep 2 as well, except in runs where IJG and libjpeg-turbo agree (stride padding, alpha, flat areas: no
    upsampling difference there, and a 2 would let one byte be 5 off), which keep 1. The oracle stays within 1 of
    IJG everywhere (every item measured: 0)."""
    if _WIC_JPEG not in a or _WIC_JPEG not in b or " px #" not in x or " px #" not in y:
        return False
    if x.split()[0] != y.split()[0]:
        return False
    ref = {}
    for i in a:
        m = _WIC_REF.match(i)
        if m and int(m.group(1)) == j and i in b:
            ref[m.group(2)] = m.group(3).split(",")
    k = j - 1
    while k >= 0 and not _WIC_COPY.match(a[k]):
        k -= 1
    c = _WIC_COPY.match(a[k]) if k >= 0 else None
    n = int(c.group(8)) if c else 48
    gx, gy = x.rsplit("g=", 1)[-1].split(","), y.rsplit("g=", 1)[-1].split(",")
    try:
        ok = lambda r, g, t: len(r) == len(g) > 0 and all(abs(int(p) - int(q)) <= t for p, q in zip(r, g))
        if "ijg" not in ref or "turbo" not in ref or not ok(ref["ijg"], gx, 1) or \
                not ok(ref["turbo"], gy, 2 if n < 48 else 1):
            return False
        return n < 32 or all(abs(int(t) - int(q)) <= 1 for i, t, q in zip(ref["ijg"], ref["turbo"], gy) if i == t)
    except ValueError:
        return False


_WIC_BMP = "container 0 cdd2197f"  # GUID_ContainerFormatBmp's hash in dfz_wic.c


def _wic_source_err(x, y, eof, size, bmp):
    m, n = _WIC_COPY.match(x), _WIC_COPY.match(y)
    if not m or not n or m.groups()[:8] != n.groups()[:8] or m.group(1) != "conv" or m.group(6) != "24":
        return False
    if m.group(9) != "88982f81":
        return False
    if n.group(9) == "80004005":
        return bmp
    if n.group(9) != "80070057":
        return False
    rx, ry, w, h, bpp, stride, cb = (int(m.group(i)) for i in (2, 3, 4, 5, 6, 7, 8))
    if size and (rx + w > size[0] or ry + h > size[1]):
        return True
    row = (w * bpp + 7) // 8
    return eof and stride >= row and cb >= stride * (h - 1) + row


def _wic_conv_source_error(x, y, a, b, j):
    """IWICFormatConverter::CopyPixels to 24bppBGR from a BMP frame Wine's decoder serves (a file ours does not
    take: cut short, pixels past the end): the engine's Wine converter answers WINCODEC_ERR_UNSUPPORTEDOPERATION
    without reading the source, because its copypixels_to_24bppBGR has no path from 16-bit, indexed or gray
    formats (CrossOver 26.3 and Wine 9.0 dlls/windowscodecs/converter.c; Wine master converts them through
    32bppBGRA, and Windows' converter takes every such pair, MSDN "Native Pixel Formats Overview"). Ours converts,
    so it reads the source and answers the source's own error, the one Wine master answers too: E_FAIL from Wine's
    BMP frame (BmpFrameDecode_ReadUncompressed on short pixel data, or CopyPalette on a short palette) or
    E_INVALIDARG from its stream (a seek past the end) on a call whose rectangle, stride and size are valid. Our
    converter never answers E_FAIL, but it does turn its own failures into E_INVALIDARG (converter.rs
    `map_err(invalid)`), so E_INVALIDARG is explained only when dfz_wic.c's "bmpeof 1" item shows the frame's
    pixels run past the end of the file (a frame ours does not take; Wine's decoder serves it), or when the
    rectangle lies outside the frame both arms report (dfz_wic.c's "size" item): E_INVALIDARG is Windows' answer
    for that, and the one Wine master's 32bppBGRA path gets from its BMP frame's copy_pixels (seed-2 case 353: a
    1bppIndexed BMP of height 0, which ours leaves to Wine, copied at row 0). That rectangle rule holds for
    every container, since Windows' converter and Wine master's both fail a rectangle outside the source: BP4d
    wic seed 74 case 3733 is a GIF whose frame Wine's decoder reports as 0x23, copied at 0,22 1x1 to 24bppBGR from
    8bppIndexed (E_FAIL and the end-of-file rule stay BMP-only). The px/tail items after it are explained with
    it."""
    bmp = _WIC_BMP in a and _WIC_BMP in b
    eof = bmp and "bmpeof 1" in a and "bmpeof 1" in b
    sz = [s for s in a if s.startswith("size 0 ")]
    size = None
    if len(sz) == 1 and sz[0] in b:
        w, _, h = sz[0][7:].partition("x")
        size = (int(w), int(h)) if w.isdigit() and h.isdigit() else None
    if _WIC_COPY.match(x):
        return _wic_source_err(x, y, eof, size, bmp)
    return x.split(" ")[1:2] in (["px"], ["tail"]) and \
        _wic_after_copy(a, b, j, lambda p, q: _wic_source_err(p, q, eof, size, bmp))


def _wic_bmp_rle_uninit(x, y, a, b, j):
    """Pixels of an RLE8/RLE4 BMP (dfz_wic.c's "bmpc 1"/"bmpc 2" item: the file header's compression) that Wine's
    decoder leaves partly unwritten (the "@bmprle unwritten" item, from the case's bytes: _wic_rle_unwritten).
    Wine's BmpFrameDecode_ReadRLE8 and ReadRLE4 malloc the frame (bmpdecode.c:483/607) and never write the pixels
    the stream skips (delta, end of line or end of bitmap before the last row), and an index past the entries they
    read takes their stack palette array's garbage, so those bytes move with the process's history: two oracle
    replays of regress case 5 gave two hashes, and seed 6's cases 983, 3627, 14427, 3964, 9098 and 10003 moved on
    both arms. Without VMMATE_WIC2 both arms decode RLE with Wine's decoder; ours (VMMATE_WIC2=1, codec/bmp.rs Rle)
    writes 0 there (Windows' value untested). An RLE file Wine writes whole is compared. Explained only when both
    copies made the same call and succeeded. It also explains every px
    difference after a format converter on such a source, a bug in our converter included: with garbage input
    the converted pixels cannot be compared; the converter's own tests cover it."""
    if not any(i in ("bmpc 1", "bmpc 2") for i in a) or "@bmprle unwritten" not in a:
        return False
    return _WIC_BMP in a and _WIC_BMP in b and _wic_garbage_px(x, y, a, b, j)


def _bc_hash_block_length(x, y, a, b, j):
    """BCryptGetProperty(BCRYPT_HASH_BLOCK_LENGTH) on a hash provider: Windows has the property (MSDN
    "Cryptography Primitive Property Identifiers"; crates/vmmate-bcrypt imp.rs `generic_property`), Wine
    answers STATUS_NOT_IMPLEMENTED. Ours writes the ULONG under Wine's size rules (STATUS_BUFFER_TOO_SMALL
    below 4 bytes, as for HashDigestLength). The prop item after it is explained with it."""
    if x.startswith("getprop ") and " HashBlockLength " in x:
        return x.split(" = ")[0] == y.split(" = ")[0] and " = c0000002 " in x and \
            (" = 0 got=4" in y or " = c0000023 got=4" in y)
    return x.startswith("prop") and j > 0 and " HashBlockLength " in a[j - 1] and " = c0000002 " in a[j - 1]


_BC_CRYPT = re.compile(r"(?P<op>enc|dec) h(?P<h>\d+) m(?P<mode>\S+) in (?P<n>\d+) iv(?P<ivnull>-null)? (?P<iv>\d+) "
                       r"out(?P<outnull>-null)? (?P<out>\d+) fl (?P<fl>\w+) auth (?P<auth>\d) v(?P<v>\d+) "
                       r"n(?P<nonce>\d+) t(?P<tag>\d+) = (?P<st>\w+) got=(?P<got>\w+)$")


def _bc_crypt_pair(x, y):
    """Both items are the same BCryptEncrypt/Decrypt call (everything before ' = ' alike) with different answers:
    the two matches."""
    if x == y:
        return None
    m, n = _BC_CRYPT.match(x), _BC_CRYPT.match(y)
    if not m or not n or x.split(" = ")[0] != y.split(" = ")[0]:
        return None
    return m, n


def _bc_iv_length(x, y, a, b, j):
    """BCryptEncrypt/Decrypt on a CBC or CFB key (the record names the key's mode) with an IV whose length is not
    the block length (16): ours answers STATUS_INVALID_PARAMETER after writing *pcbResult, as Windows does (MSDN
    BCryptEncrypt: the IV's size is BCRYPT_BLOCK_LENGTH; .NET and SymCrypt reject other IV sizes). Wine copies any
    length into the key's vector and runs the cipher on it (a 15-byte IV reads past its copy, a 32-byte one fails
    in nettle with STATUS_INTERNAL_ERROR), so it may answer success, STATUS_UNSUCCESSFUL (padding check on
    garbage) or STATUS_INTERNAL_ERROR. An auth info on a CBC/CFB call is ignored by both arms (Wine reads it for
    GCM only), so it does not change the cause. The out/iv/tag items after it are explained with it."""
    p = _bc_crypt_pair(x, y)
    if not p:
        return False
    m, n = p
    return m["mode"] in ("CBC", "CFB") and not m["ivnull"] and m["iv"] != "16" and n["st"] == "c000000d" and \
        n["got"] == m["got"]


def _bc_auth_info_version(x, y, a, b, j):
    """AES-GCM with a BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO whose dwInfoVersion is not
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION (1): ours answers STATUS_INVALID_PARAMETER before writing
    anything (MSDN: "The only supported value is BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION"; callers set it
    with BCRYPT_INIT_AUTH_MODE_INFO). Wine never reads dwInfoVersion (or cbSize) and runs the call, so it may
    succeed, fail later (STATUS_INTERNAL_ERROR for a non-12-byte nonce in nettle) or write *pcbResult first.
    The out/iv/tag items after it are explained with it."""
    p = _bc_crypt_pair(x, y)
    if not p:
        return False
    m, n = p
    return m["mode"] == "GCM" and m["auth"] == "1" and m["v"] != "1" and n["st"] == "c000000d" and \
        n["got"] == "cccccccc"


_BC_BUF = re.compile(r"(out|iv|tag)[\[=]")


def _bc_call_of(a, j):
    """The index of the Encrypt/Decrypt item whose out/iv/tag items include item j, or -1."""
    k = j - 1
    while k >= 0 and _BC_BUF.match(a[k]):
        k -= 1
    return k if k >= 0 and _BC_CRYPT.match(a[k]) else -1


def _bc_crypt_buffers(x, y, a, b, j):
    """The out/iv/tag items of an Encrypt/Decrypt call that _bc_iv_length or _bc_auth_info_version explain
    (ours rejected the call, Wine ran it: its output, chained IV and tag differ)."""
    if not _BC_BUF.match(x):
        return False
    k = _bc_call_of(a, j)
    if k < 0 or k >= len(b):
        return False
    if _bc_iv_length(a[k], b[k], a, b, k) or _bc_auth_info_version(a[k], b[k], a, b, k) or \
            _bc_gcm_nonce_length(a[k], b[k], a, b, k):
        return True
    empty = _bc_gcm_empty_nonce(a[k], b[k], a, b, k)
    if not empty and not _bc_gcm_aes192(a[k], b[k], a, b, k):
        return False
    # with an empty nonce ours refused the call (c000000d): its output and tag must be unwritten
    return (not empty and _bc_crypt_pair(a[k], b[k])[0]["nonce"] != "0") or not re.match(r"(out|iv|tag)\[", y) or \
        re.search(r" chg=0\{", y) is not None


def _fnv(data):
    h = 0xcbf29ce484222325
    for c in data:
        h = ((h ^ c) * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
    return h


def _bc_gcm_wipe(x, y, a, b, j):
    """AES-GCM BCryptDecrypt with a wrong tag (STATUS_AUTH_TAG_MISMATCH on both arms): ours wipes the output,
    as Windows does (SymCrypt's GCM decrypt wipes the plaintext buffer on a tag mismatch); Wine leaves the
    unauthenticated plaintext in the caller's buffer. Ours' buffer must be exactly that: cbInput zero bytes and
    the probe's 0xCD fill after them (dfz_buf's FNV over the whole buffer), so a leak is never explained."""
    mo = re.match(r"out\[(\d+)\] chg=\d+\{[^}]*\} #([0-9a-f]{16})$", y)
    k = _bc_call_of(a, j)
    if not x.startswith("out[") or not mo or k < 0 or k >= len(b) or a[k] != b[k]:
        return False
    m = _BC_CRYPT.match(a[k])
    if m["op"] != "dec" or m["mode"] != "GCM" or m["st"] != "c000a002":
        return False
    size, n = int(mo.group(1)), int(m["n"])
    return n <= size and int(mo.group(2), 16) == _fnv(b"\0" * n + b"\xcd" * (size - n))


def _bc_bad_padding_wipe(x, y, a, b, j):
    """BCryptDecrypt with BCRYPT_BLOCK_PADDING whose last block does not unpad (STATUS_UNSUCCESSFUL on both arms):
    ours wipes the decrypted body (cbInput - 16 zero bytes, the probe's 0xCD fill after them) so a failed unpad
    hands out no plaintext; Wine leaves the body. Windows documents no output on failure (MSDN BCryptDecrypt), so
    the bytes are implementation-defined; ours' buffer must be exactly the wipe."""
    mo = re.match(r"out\[(\d+)\] chg=\d+\{[^}]*\} #([0-9a-f]{16})$", y)
    k = _bc_call_of(a, j)
    if not x.startswith("out[") or not mo or k < 0 or k >= len(b) or a[k] != b[k]:
        return False
    m = _BC_CRYPT.match(a[k])
    if m["op"] != "dec" or m["mode"] not in ("ECB", "CBC", "CFB") or m["st"] != "c0000001" or \
            int(m["fl"], 16) != 1:
        return False
    size, n = int(mo.group(1)), int(m["n"]) - 16
    return 0 <= n <= size and int(mo.group(2), 16) == _fnv(b"\0" * n + b"\xcd" * (size - n))


_BC_SYMKEY = re.compile(r"(symkey \d+ alg h\d+ sec (?P<sec>\d+) .*|ensure key (?P<ens>\d+)|"
                        r"import \d+ alg h\d+ (KeyDataBlob|OpaqueKeyBlob|Rfc3565KeyWrapBlob) .*) = 0 h(?P<h>\d+)$")


def _bc_key_strength(x, y, a, b, j):
    """BCryptGetProperty(BCRYPT_KEY_STRENGTH) on an AES key: ours answers the key size in bits (192 for an
    AES-192 key; MSDN "Cryptography Primitive Property Identifiers": "the size, in bits, of the key value");
    Wine answers block_size * 8 (128 for every AES key). Ours' ULONG must be the key's size: 8 x the secret
    length of the symkey/ensure record (for an imported key any AES size, 128/192/256)."""
    mo = re.match(r"prop\[(\d+)\] chg=\d+\{[^}]*\} #([0-9a-f]{16})$", y)
    if not x.startswith("prop[") or not mo or j == 0 or a[j - 1] != b[j - 1]:
        return False
    m = re.match(r"getprop h(\d+) KeyStrength (\d+) = 0 got=4$", a[j - 1])
    if not m:
        return False
    made = [k for k in (_BC_SYMKEY.match(z) for z in a[:j - 1]) if k and k["h"] == m.group(1)]
    if not made:  # only a symmetric key: an asymmetric key's strength is compared
        return False
    sec = made[-1]["sec"] or made[-1]["ens"]
    if sec:
        n = int(sec)
        bits = [min(n, 32) * 8] if n in (16, 24, 32) or n > 32 else []
    else:
        bits = [128, 192, 256]
    size = int(mo.group(1))
    if size < 4:
        return False
    want = {_fnv(v.to_bytes(4, "little") + b"\xcd" * (size - 4)) for v in bits}
    return int(mo.group(2), 16) in want


def _bc_hmac_secret(x, y, a, b, j):
    """BCryptCreateHash or BCryptHash with a secret on a provider opened without BCRYPT_ALG_HANDLE_HMAC_FLAG (or a
    plain pseudo-handle; dfz_bcrypt.c's hmac_alg marks the call "nohmac"): Windows answers
    STATUS_INVALID_PARAMETER. Source: Wine's dlls/bcrypt/tests/bcrypt.c test_BcryptHash, "With a secret but
    without BCRYPT_ALG_HANDLE_HMAC_FLAG", ok(ret == STATUS_INVALID_PARAMETER) on the Windows test bots (added as
    todo_wine in f7ff0845, 2026-08-11; Wine's create_hash, which serves both exports, refuses it since d9a5080d,
    wine-11.16; MSDN BCryptCreateHash and BCryptHash, pbSecret: "If used with a hash algorithm, the algorithm must
    have been promoted to HMAC by using the BCRYPT_ALG_HANDLE_HMAC flag"). The oracle's older Wine hashes and
    ignores the secret (success; STATUS_NOT_IMPLEMENTED on a non-hash provider, whose check comes after the
    secret's in Wine 11.16). Ours must answer STATUS_INVALID_PARAMETER and leave the digest buffer unwritten
    (the probe's 0xCD fill); the digest item after it is explained with it. The probe drops the hash the oracle
    made unnumbered, so no later call diverges."""
    if x.startswith("nohmac "):
        call, st = x.split(" = ")[0], x.rsplit(" = ", 1)[-1]
        return y == call + " = c000000d" and st in ("0", "c0000002")
    mo = re.match(r"digest\[(\d+)\] chg=0\{\} #([0-9a-f]{16})$", y)
    return bool(x.startswith("digest[") and mo and j > 0 and a[j - 1].startswith("nohmac bhash ") and
                j - 1 < len(b) and _bc_hmac_secret(a[j - 1], b[j - 1], a, b, j - 1) and
                int(mo.group(2), 16) == _fnv(b"\xcd" * int(mo.group(1))))


def _bc_hash_finished(before, h):
    """How the records `before`, followed forward, left non-reusable hash h: "" (live, reusable or unknown),
    "finish" (a BCryptFinishHash on it succeeded) or "capi" (a BCryptDeriveKeyCapi on it succeeded). Both are
    sticky: data hashed afterwards does not make the handle usable again. After a CAPI derivation Windows answers
    STATUS_INVALID_HANDLE for every later BCryptHashData, BCryptDeriveKeyCapi (and, ours, BCryptFinishHash) on it
    (Wine's dlls/bcrypt/tests/bcrypt.c test_DeriveKeyCapi: two todo_wine checks, ret == STATUS_INVALID_HANDLE;
    ours: imp.rs HashObj.spent). After a finish no test or document says what Windows answers (MSDN
    BCryptFinishHash: the handle "cannot be reused"): ours restarts from a fresh state, so data hashed after it
    is hashed alone (crate test difffuzz_s3_non_reusable_hash_after_finish), and Wine hashes it into its
    finalised context (diff-fuzz bcrypt seed 3 case 13238; BC3, 2026-11-14: seed 1 cases 4766 and 5198, seed 2
    cases 8071 and 12317, which an older reading, data makes the hash defined again, failed). A duplicate starts
    as a copy of its source's state and reusability (ours: imp.rs duplicate_hash). A hash made with
    BCRYPT_HASH_REUSABLE_FLAG (0x20), or on a provider opened with it (ours: imp.rs create_hash), is reusable."""
    prov, st = {}, {}  # provider handle -> opened reusable; hash handle -> [reusable, state]
    slot0 = False  # algs[0]'s provider (ensure hash): the prelude's (plain or HMAC) or a later open of slot 0
    for z in before:
        if m := re.match(r"open (\d+) \S+ ([0-9a-f]+) = 0 h(\d+)$", z):
            prov[m.group(3)] = bool(int(m.group(2), 16) & 0x20)
            if m.group(1) == "0":
                slot0 = prov[m.group(3)]
        elif m := re.match(r"hash \d+ alg h(\d+) obj \d+ sec \d+ fl ([0-9a-f]+) = 0 h(\d+)$", z):
            st[m.group(3)] = [bool(int(m.group(2), 16) & 0x20) or prov.get(m.group(1), False), ""]
        elif m := re.match(r"ensure hash \d+ = 0 h(\d+)$", z):
            st[m.group(1)] = [slot0, ""]
        elif m := re.match(r"duphash h(\d+) obj \d+ = 0 h(\d+)$", z):
            if m.group(1) in st:
                st[m.group(2)] = list(st[m.group(1)])
            else:
                st.pop(m.group(2), None)
        elif m := re.match(r"(finish|capi) h(\d+) .* = 0$", z):
            if (k := m.group(2)) in st and st[k][1] != "capi":
                st[k][1] = m.group(1)
    return st[h][1] if h in st and not st[h][0] else ""


def _bc_finished_hash(x, y, a, b, j):
    """BCryptDeriveKeyCapi or BCryptFinishHash, with the same status on both arms (success), on a non-reusable
    hash that BCryptFinishHash already finished, with or without data hashed since: MSDN (BCryptFinishHash) says
    such a handle cannot be reused and no test records what Windows answers (see _bc_hash_finished). Ours
    finishes a fresh state (the hash of nothing, or of the data hashed since the finish: the digest a reusable
    hash gives); Wine runs its digest's done() on the already finalised context, or hashes the new data into it.
    A duplicate of such a hash is the same state on both arms (diff-fuzz bcrypt seed 3 case 19530). The
    derived key or digest bytes are left uncompared until a real-Windows oracle settles them; the status is
    compared. A hash a CAPI derivation spent (bcrypt-spent-hash), a reusable hash or a live one is compared. A hash
    marked finished stays finished for the rest of the case, so none of its later digests or keys is compared again:
    accepted until the real-Windows oracle settles them."""
    if not re.match(r"(key|digest)\[", x) or j == 0 or a[j - 1] != b[j - 1]:
        return False
    m = re.match(r"(capi|finish) h(\d+) .* = 0$", a[j - 1])
    return bool(m) and _bc_hash_finished(a[:j - 1], m.group(2)) == "finish"


_BC_SPENT_CALL = re.compile(r"(?:data h(\d+) \d+|finish h(\d+) \d+|capi h(\d+) h\d+ \d+) = 0$")


def _bc_spent_hash(x, y, a, b, j):
    """BCryptHashData, BCryptFinishHash or BCryptDeriveKeyCapi on a non-reusable hash a BCryptDeriveKeyCapi already
    finished: Windows answers STATUS_INVALID_HANDLE (Wine's dlls/bcrypt/tests/bcrypt.c test_DeriveKeyCapi:
    "todo_wine ok(ret == STATUS_INVALID_HANDLE)" after a second derivation and after BCryptHashData(hash, NULL,
    0); Wine answers success; BCryptFinishHash is ours by the same rule, unverified on Windows). Ours answers
    c0000008 and writes nothing, so the digest or key item after it must be unwritten (the probe's 0xCD fill);
    it is explained with the call. BC3, 2026-11-14."""
    m = _BC_SPENT_CALL.match(x)
    if m:
        h = m.group(1) or m.group(2) or m.group(3)
        return y == x[:-len("= 0")] + "= c0000008" and _bc_hash_finished(a[:j], h) == "capi"
    mo = re.match(r"(key|digest)\[(\d+)\] chg=0\{\} #([0-9a-f]{16})$", y)
    return bool(re.match(r"(key|digest)\[", x) and mo and j > 0 and j - 1 < len(b) and
                _BC_SPENT_CALL.match(a[j - 1]) and _bc_spent_hash(a[j - 1], b[j - 1], a, b, j - 1) and
                int(mo.group(3), 16) == _fnv(b"\xcd" * int(mo.group(2))))


_BC_ASYM_BLOBS = ("RSAPUBLICBLOB", "RSAPRIVATEBLOB", "RSAFULLPRIVATEBLOB", "ECCPUBLICBLOB", "ECCPRIVATEBLOB",
                  "DSAPUBLICBLOB", "DSAPRIVATEBLOB", "DHPUBLICBLOB", "DHPRIVATEBLOB", "PUBLICBLOB", "PRIVATEBLOB",
                  "V2CAPIDSAPUBLICBLOB", "V2CAPIDSAPRIVATEBLOB")


def _bc_export_asym(x, y, a, b, j):
    """BCryptExportKey of a symmetric (AES) key as an asymmetric blob (RSAPUBLICBLOB, ECCPUBLICBLOB, ...): ours
    answers STATUS_NOT_SUPPORTED, "the specified BLOB type is not supported by the provider" (MSDN
    BCryptExportKey); Wine hands the symmetric key to its asymmetric export (a union type confusion in
    key_export) and answers STATUS_INVALID_HANDLE by accident."""
    m = re.match(r"export h\d+ (\w+) \d+ = c0000008 got=cccccccc$", x)
    return bool(m) and m.group(1) in _BC_ASYM_BLOBS and y == x.replace(" = c0000008 ", " = c00000bb ")


def _bc_key_secret_len(a, j, h):
    """The secret length of key h as the records before item j made it: symkey (sec), ensure key, or a dupkey of
    such a key; None when unknown (an import, a generated pair)."""
    for z in reversed(a[:j]):
        m = re.match(rf"(?:symkey \d+ alg h\d+ sec (\d+) obj \d+|ensure key (\d+)) = 0 h{h}$", z)
        if m:
            return int(m.group(1) or m.group(2))
        m = re.match(rf"dupkey h(\d+) obj \d+ = 0 h{h}$", z)
        if m:
            return _bc_key_secret_len(a, a.index(z), m.group(1))
    return None


def _bc_gcm_aes192(x, y, a, b, j):
    """AES-GCM BCryptEncrypt/Decrypt (dwInfoVersion 1) on an AES-192 key (24-byte secret): Windows serves it (AES
    key lengths 128-256 step 64 in every chaining mode; SymCrypt's GCM takes any AES key, and so does upstream
    Wine since its SymCrypt port). The oracle's gnutls Wine answers STATUS_NOT_SUPPORTED: get_gnutls_cipher maps
    only 16- and 32-byte GCM keys, so init_cipher_handle fails after *pcbResult is written. Ours runs the call
    (success, or STATUS_AUTH_TAG_MISMATCH for a tag that does not match, as for any key); *pcbResult agrees.
    diff-fuzz bcrypt seed 3 cases 1723, 3269, 3857, 11018, 11775, 13025. With an empty nonce (cbNonce
    0) ours answers STATUS_INVALID_PARAMETER after *pcbResult, as for any AES key: GCM needs an IV of at least
    one bit (NIST SP 800-38D 5.2.1.1; SymCryptGcmValidateParameters refuses cbNonce 0), and the oracle refuses
    the key size before it looks at the nonce (BC3: diff-fuzz bcrypt seed 1 case 11062). The out/iv/tag items
    after it are explained with it."""
    p = _bc_crypt_pair(x, y)
    if not p:
        return False
    m, n = p
    ours_ok = ("0", "c000a002") if m["nonce"] != "0" else ("c000000d",)
    return m["mode"] == "GCM" and m["auth"] == "1" and m["v"] == "1" and m["st"] == "c00000bb" and \
        n["st"] in ours_ok and n["got"] == m["got"] and _bc_key_secret_len(a, j, m["h"]) == 24


def _bc_gcm_empty_nonce(x, y, a, b, j):
    """AES-GCM BCryptEncrypt/Decrypt (dwInfoVersion 1) with an empty nonce (cbNonce 0) on an AES-128 or AES-256 key:
    ours answers STATUS_INVALID_PARAMETER after *pcbResult and writes nothing (GCM needs an IV of at least one
    bit, NIST SP 800-38D 5.2.1.1; SymCrypt, Windows' implementation, refuses cbNonce 0 in
    SymCryptGcmValidateParameters). The oracle's gnutls Wine sets no IV and runs the cipher: success on encrypt,
    STATUS_AUTH_TAG_MISMATCH on decrypt, with output written. No Wine test records Windows' answer: unverified,
    on the real-Windows oracle list. diff-fuzz bcrypt seed 1 case 15084 (BC3 r4). The out/iv/tag
    items after it are explained with it only when ours left them unwritten (bcrypt-crypt-buffers)."""
    p = _bc_crypt_pair(x, y)
    if not p:
        return False
    m, n = p
    return m["mode"] == "GCM" and m["auth"] == "1" and m["v"] == "1" and m["nonce"] == "0" and \
        m["st"] in ("0", "c000a002") and n["st"] == "c000000d" and n["got"] == m["got"]


def _bc_gcm_nonce_length(x, y, a, b, j):
    """AES-GCM BCryptEncrypt/Decrypt (dwInfoVersion 1) with a nonce that is not 12 bytes: the oracle's gnutls
    refuses a non-96-bit GCM IV in gnutls_cipher_init, so Wine answers STATUS_INTERNAL_ERROR after *pcbResult is
    written. Ours derives J0 from GHASH of the nonce (SP 800-38D 7.1), as SymCrypt does (SymCryptGcmValidate-
    Parameters takes any nonce of at least one byte) and upstream Wine with it; it answers success, or
    STATUS_AUTH_TAG_MISMATCH on a wrong tag. diff-fuzz bcrypt seed 3 case 5239. The out/iv/tag items
    after it are explained with it."""
    p = _bc_crypt_pair(x, y)
    if not p:
        return False
    m, n = p
    return m["mode"] == "GCM" and m["auth"] == "1" and m["v"] == "1" and m["nonce"] != "12" and \
        m["st"] == "c00000e5" and n["st"] in ("0", "c000a002") and n["got"] == m["got"]


def _cdiv(a, b):
    """C's int division (truncates toward zero)."""
    q = abs(a) // abs(b)
    return q if (a < 0) == (b < 0) else -q


def _gdi_bounding(x, y, w, h):
    """win32u's get_bounding_rect (ntgdi_private.h): a mirrored edge moves by one."""
    left, top, right, bottom = x, y, x + w, y + h
    if left > right:
        left, right = right + 1, left + 1
    if top > bottom:
        top, bottom = bottom + 1, top + 1
    return [left, top, right, bottom]


def _gdi_isect(a, b):
    r = [max(a[0], b[0]), max(a[1], b[1]), min(a[2], b[2]), min(a[3], b[3])]
    return r if r[0] < r[2] and r[1] < r[3] else None


def _gdi_halftone_gap(dims, d, s, x, y, w, h, sx, sy, sw, sh):
    """How many pixels of win32u's stretched image a HALFTONE StretchBlt from DIB s to DIB d leaves unwritten (0: none).
    win32u (ref10's dlls/win32u): intersect_vis_rectangles maps the source's visible rectangle into the
    destination, widened by one on each side, and moves dst->x/y when a mirrored source does not fit its device
    (bitblt.c:55-104); stretch_bits mallocs an image of dst->visrect's size (bitblt.c:196-212); the HALFTONE branch
    of stretch_bitmapinfo (dibdrv/bitblt.c:1223) skips the visrect clip the other modes do, and halftone_*
    (primitives.c calc_halftone_params, and vmmate-gdi halftone.rs params, bit-exact) writes only
    bounding(dst) & dst->visrect; nulldrv_StretchBlt then puts the whole visrect. The rest is uninitialised heap."""
    (dw, dh), (sdw, sdh) = dims[d], dims[s]
    dv = _gdi_isect(_gdi_bounding(x, y, w, h), [0, 0, dw, dh])
    sv = _gdi_isect(_gdi_bounding(sx, sy, sw, sh), [0, 0, sdw, sdh])
    # dibdrv_StretchBlt drops a source column/row for a one-pixel destination after the visible rectangles
    if not dv or not sv or (sw == w and sh == h) or \
            (sw - (w == 1 and sw > 1), sh - (h == 1 and sh > 1)) == (w, h):
        return 0
    r = [sv[0] - sx - (sw < 0), sv[1] - sy - (sh < 0), sv[2] - sx - (sw < 0), sv[3] - sy - (sh < 0)]
    r = [_cdiv(r[0] * w, sw), _cdiv(r[1] * h, sh), _cdiv(r[2] * w, sw), _cdiv(r[3] * h, sh)]
    r = [min(r[0], r[2]), min(r[1], r[3]), max(r[0], r[2]), max(r[1], r[3])]
    if sw < 0 < w and (sx + sw + 1 < sv[0] or sx > sv[2]):
        x += (w - r[2]) - r[0]
    elif sw > 0 > w and (sx < sv[0] or sx + sw > sv[2]):
        x -= r[2] - (w - r[0])
    if sh < 0 < h and (sy + sh + 1 < sv[1] or sy > sv[3]):
        y += (h - r[3]) - r[1]
    elif sh > 0 > h and (sy < sv[1] or sy + sh > sv[3]):
        y -= r[3] - (h - r[1])
    dv = _gdi_isect([r[0] + x - 1, r[1] + y - 1, r[2] + x + 1, r[3] + y + 1], dv)
    if not dv:
        return 0
    wr = _gdi_isect(_gdi_bounding(x, y, w, h), dv)
    area = lambda q: (q[2] - q[0]) * (q[3] - q[1]) if q else 0
    return area(dv) - area(wr)


_GDI_ROPS = [0xCC0020, 0xEE0086, 0x8800C6, 0x660046, 0x440328, 0x330008, 0x1100A6, 0xC000CA, 0xBB0226,
             0xF00021, 0xFB0A09, 0x5A0049, 0x550009, 0x000042, 0xFF0062, 0xB8074A]


def _gdi_halftone_unwritten(data):
    """{DIB index d: at most how many bytes of DIB d hold unwritten pixels} for the HALFTONE StretchBlts of a case of
    dfz_gdi.c (its op stream, walked as dfz_case reads it) whose stretched image win32u leaves partly unwritten
    (_gdi_halftone_gap), before any clip region, SaveDC or RestoreDC (not modelled: the walk then stops); empty
    when there is none. The bound is the gaps' pixels times the DIB's bytes per pixel (at least one), summed. BP4d gdi seed 76 case 1498: a 6x22
    1bpp source at 9,-1 -6x29 (mirrored, past the source's right edge) onto 17,6 34x37 of a 35x29 DIB: the
    visible rectangle is 17..30, halftone writes 17..29, so column 29 takes malloc'd bytes through SRCERASE."""
    p = [0]

    def u8():
        if p[0] < len(data):
            p[0] += 1
            return data[p[0] - 1]
        return 0

    def pick(n):
        return u8() % n if n else 0

    def color():
        r = u8()
        if r < 32:
            u8()
        else:
            u8(), u8(), u8()

    def coord():
        return pick(64) - 8

    def ext():
        r = u8()
        return 1 + r % 40 if r < 224 else -1 - r % 16

    dims, bpps, gaps = [], [], {}
    for _ in range(2):
        k, w, h = pick(8), 1 + pick(48), 1 + pick(40)
        u8()
        if k == 7:
            pick(3)
        bpp = (1, 4, 8, 16, 16, 24, 32, 32)[k]
        for _ in range(3 << bpp if bpp <= 8 else 0):
            u8()
        u8(), u8()
        dims.append((w, h))
        bpps.append(bpp)
    ops = 0
    while p[0] < len(data) and ops < 24:
        ops += 1
        d = u8() & 1
        x, y, w, h = coord(), coord(), ext(), ext()
        op = pick(22)
        if op == 0:
            pick(7)
        elif op in (1, 2):
            if u8() < 128:
                pick(16)
            else:
                u8()
            coord(), coord()
        elif op in (3, 4):
            mode, sw, sh = 1 + pick(4), ext(), ext()
            rop = 0xCC0020 if u8() < 160 else _GDI_ROPS[pick(16)]
            sx, sy = coord(), coord()
            uses_src = ((rop >> 2) & 0x330000) != (rop & 0x330000)
            n = _gdi_halftone_gap(dims, d, 1 - d, x, y, w, h, sx, sy, sw, sh) if mode == 4 and uses_src else 0
            if n:
                gaps[d] = gaps.get(d, 0) + n * max(1, bpps[d] // 8)
        elif op == 5:
            u8(), u8(), pick(16), pick(16), pick(24), pick(24)
        elif op == 6:
            tri = u8() & 1
            for _ in range(3):
                coord(), coord()
                for _ in range(8):
                    u8()
            if not tri:
                u8()
        elif op == 7:
            k = pick(4)
            if k == 0:
                color()
            elif k == 1:
                pick(7)
                color()
            elif k == 3:
                for _ in range(34):
                    u8()
            pick(8), pick(8)
        elif op == 8:
            pick(7), pick(6)
            if u8() & 1:
                color()
            else:
                color()
                pick(3), pick(3)
        elif op == 9:
            pick(16)
        elif op == 10:
            pick(2)
            color()
            color()
        elif op == 13:
            pick(20), pick(20)
        elif op == 14:
            for _ in range(2 * (2 + pick(7))):
                coord()
            pick(2), u8()
        elif op == 16:
            color()
        elif op == 17:
            u8()
            color()
            k = pick(4)
            if k == 1:
                pick(3), pick(3)
            if k in (2, 3):
                return gaps
        elif op == 18:
            u8()
            pick(8), pick(8)
            for _ in range(64 + 256):
                u8()
            if not u8() & 1:
                u8()
        elif op == 19:
            for _ in range(1 + pick(7)):
                pick(95)
            u8(), u8()
        elif op == 20:
            k = pick(6)
            if k in (0, 1):
                return gaps
            if k == 4:
                pick(7)
    return gaps


def _gdi_evidence(data, a, b):
    """"@htgap bits<d> <bytes>" for each DIB d a HALFTONE StretchBlt of the case leaves partly unwritten, with the
    most bytes of it the gaps can cover (_gdi_halftone_unwritten)."""
    return [f"@htgap bits{d} {n}" for d, n in sorted(_gdi_halftone_unwritten(data).items())] if data else []


def _gdi_halftone_gap_bits(x, y, a, b, j):
    """The end-of-case DIB bits (`bitsN SIZE chg=N #hash`) after a HALFTONE StretchBlt that succeeded and whose
    stretched image win32u leaves partly unwritten ("@htgap bits<d> <bytes>", _gdi_evidence): win32u's
    stretch_bits mallocs the image and nulldrv_StretchBlt puts all of it, so those pixels are heap garbage that moves
    with the process's history, on both arms (BP4d gdi seed 76 case 1498: three oracle replays, three hashes). Both
    arms run that win32u code (the stretch and the put). Ours replaces more than the halftone primitive
    (VMMATE_GDI=1), so the rule is narrow: only the record of a DIB the gap is on ("@htgap bits<d>
    <bytes>"), same size on both arms, and the arms' changed-byte counts no further apart than the gap's bytes. Any
    other DIB, a larger difference, or a pixel ours writes wrongly outside the gap's byte count stays a finding;
    pixels inside it are covered by vmmate-gdi's own oracle tests, not by this rule."""
    m, n = _GDI_BITS.fullmatch(x), _GDI_BITS.fullmatch(y)
    if not m or not n or m.group(1, 2) != n.group(1, 2):
        return False
    cap = next((int(i.split()[2]) for i in a if i.startswith(f"@htgap bits{m.group(1)} ")), None)
    return (cap is not None and abs(int(m.group(3)) - int(n.group(3))) <= cap
            and any(re.fullmatch(r"stretch m4 [0-9a-f]+ 1", i) for i in a))


_GDI_BITS = re.compile(r"bits(\d+) (\d+) chg=(\d+) #[0-9a-f]+")


_PEEK_DEAD = re.compile(r"peek \S+ \S+ deadwin = 0 le=(?:0|1400) ")


def _msgq_peek_dead_filter(x, y, a, b, j):
    """PeekMessage whose filter window is gone ("deadwin": dfz_msgq.c asks IsWindow first) and that took nothing
    (r = 0): only the last error may differ. win32u asks the server, whose get_message fails such a filter with
    ERROR_INVALID_WINDOW_HANDLE, only when the shared queue state says the server has something
    (check_queue_bits, upstream since Wine's shared queue memory); our posts are in the process, so it is asked
    less often, and the oracle's own answer depends on what its server queue holds. Wine 9, which always asks,
    answers 1400 on an empty queue too. Each arm's last error must be 0 or 1400 (ERROR_INVALID_WINDOW_HANDLE);
    everything else in the item is compared. diff-fuzz msgq seed 4 cases 41 and 149 (2026-11-13)."""
    return bool(_PEEK_DEAD.match(x) and _PEEK_DEAD.match(y)) and _no_le(x) == _no_le(y)


TARGETS = {
    "bcrypt": {
        "probe": "dfz_bcrypt.c", "libs": ["bcrypt"], "sets": ["bcrypt"], "stats": ["bcrypt"],
        "oracle": {"VMMATE_BCRYPT_WINE": "*"}, "ours": {}, "faces": ["aarch64", "arm64ec"],
        "pass_env": ["VMMATE_BCRYPT_SERVE"],
        "known": [("bcrypt-hash-block-length", _bc_hash_block_length), ("bcrypt-iv-length", _bc_iv_length),
                  ("bcrypt-auth-info-version", _bc_auth_info_version), ("bcrypt-crypt-buffers", _bc_crypt_buffers),
                  ("bcrypt-gcm-wipe", _bc_gcm_wipe), ("bcrypt-bad-padding-wipe", _bc_bad_padding_wipe),
                  ("bcrypt-key-strength", _bc_key_strength),
                  ("bcrypt-finished-hash", _bc_finished_hash), ("bcrypt-spent-hash", _bc_spent_hash),
                  ("bcrypt-export-asym", _bc_export_asym),
                  ("bcrypt-hmac-secret", _bc_hmac_secret), ("bcrypt-gcm-aes192", _bc_gcm_aes192),
                  ("bcrypt-gcm-nonce-length", _bc_gcm_nonce_length),
                  ("bcrypt-gcm-empty-nonce", _bc_gcm_empty_nonce)],
    },
    "xinput": {
        "probe": "dfz_xinput.c", "libs": [], "sets": ["xinput1_4", "xinput1_3", "xinput9_1_0"],
        "stats": ["xinput1_4", "xinput1_3", "xinput9_1_0"],
        # zero pads on both arms: Wine's module sees no pad in a headless environment, ours none in the table
        "oracle": {"VMMATE_INPUT": "1", "VMMATE_INPUT_FAKE": "0", "VMMATE_XINPUT1_4_WINE": "*",
                   "VMMATE_XINPUT1_3_WINE": "*", "VMMATE_XINPUT9_1_0_WINE": "*"},
        "ours": {"VMMATE_INPUT": "1", "VMMATE_INPUT_FAKE": "0"}, "faces": ["aarch64", "arm64ec", "i386"],
        "known": [("xi-lasterror", _xi_lasterror), ("xi-args-first", _xi_args_first),
                  ("xi-battery-disconnected", _xi_battery_disconnected)],
    },
    "gdi": {
        "probe": "dfz_gdi.c", "libs": ["gdi32", "user32", "msimg32"], "sets": [], "stats": [],
        "oracle": {"VMMATE_GDI": "0", "VMMATE_GDI_DC": "0"},
        "ours": {"VMMATE_GDI": "1", "VMMATE_GDI_DC": "1", "VMMATE_GDI_LOG": "1"},
        "proof_log": r"vmmate-gdi: funcs_\S+: [1-9]\d* of", "faces": ["aarch64", "arm64ec"],
        "known": [("gdi-halftone-unwritten", _gdi_halftone_gap_bits)], "evidence": _gdi_evidence,
        # inputs whose bytes Wine's own code (which both arms run) leaves unwritten: a case whose records all agree
        # while both arms' generation hashes moved is known (settle)
        "wine_unwritten": [("gdi-halftone-unwritten", _gdi_halftone_unwritten)],
    },
    "msgq": {
        # the arms differ only in the client: the wineserver is the driver's (RouteServer, server_env), started with
        # the engine's defaults and never an arm's switches, so its msgq side is on for both (the oracle's
        # VMMATE_NT_OFF=msgq once reached it through the oracle-started server: ref1 r47-r50, no area, no local
        # post). proof_log: ours made at least one local post per face; "msgq.post " is a name of crates/vmmate-nt
        # src/stats.rs.
        # no ours_reaches_wine: user32 is Wine's on both arms, but the arms differ only in ours' own
        # queue (vmmate-nt msgq, process-wide state), so a generation answer of ours that its fresh replays do not
        # repeat is kept open (unstable-history) even when the oracle moved as well; seed 3's six old "unstable"
        # cases are the ones to settle.
        "probe": "dfz_msgq.c", "libs": ["user32"], "sets": [], "stats": [], "server_needs": ["msgq"],
        "oracle": {"VMMATE_NT_OFF": "msgq"},
        "ours": {"VMMATE_NT_MSGQ_STATS": "1"},
        "proof_log": r"msgq pid \d+:.* msgq\.post [1-9]", "faces": ["aarch64", "arm64ec", "i386"],
        "known": [("peek-dead-filter-lasterror", _msgq_peek_dead_filter)],
    },
    "wic": {
        "probe": "dfz_wic.c", "libs": ["ole32", "windowscodecs", "uuid"], "sets": ["windowscodecs"],
        "stats": ["windowscodecs"], "oracle": {"VMMATE_WINDOWSCODECS_WINE": "*"},
        # the module serves a process only when its switch reaches it: with neither VMMATE_WIC=1
        # nor VMMATE_WIC_GUARD=1 every export is Wine's
        "ours": {"VMMATE_WIC": "1"},
        "level": "full (the whole module)", "module_level": "full",
        "faces": ["aarch64", "arm64ec"], "files": "wic", "pass_env": ["VMMATE_WIC_IMAGEIO_MIN"],
        # ours forwards to Wine's windowscodecs (converter, BMP RLE, GIF, ICO): ours can move with Wine's code
        "ours_reaches_wine": True,
        "known": [("wic-short-buffer", _wic_short_buffer), ("wic-wine-converter", _wic_wine_converter),
                  ("wic-jpeg-lossy", _wic_jpeg_lossy), ("wic-conv-source-error", _wic_conv_source_error),
                  ("wic-bmp-rle-uninit", _wic_bmp_rle_uninit), ("wic-jpeg-ijg-upsampling", _wic_jpeg_ijg_upsampling),
                  ("wic-ico-pal-uninit", _wic_ico_palette_uninit),
                  ("wic-gif-lastpixel-uninit", _wic_gif_lastpixel_uninit)],
        "evidence": _wic_evidence,
        # the guard refuses the 2**31 size class at decoder creation (_wic_guard_refused)
        "guard_class": True,
        # input properties alone (no record shows the pixel: only a generation hash moved, seed 6 case 1632): Wine
        # reads memory it never wrote for these inputs, and ours forwards them to Wine without VMMATE_WIC2
        "known_input": [("wic-gif-lastpixel-uninit", _wic_gif_last_unwritten),
                        ("wic-ico-pal-uninit", _wic_ico_pal_past), ("wic-bmp-rle-uninit", _wic_rle_unwritten)],
    },
}
# the VMMATE_WIC2 flip's pass: ours with the VMMATE_WIC2 classes and RLE BMP (GIF, ICO, TIFF, encoders, metadata
# readers, palettes), the wic target's rules. ours decodes those formats with its own deterministic Rust
# here, so it does NOT run Wine's code for them: ours_reaches_wine is False (a both-arms generation move is the
# open class unstable-history, not a passing "unstable"), the garbage-pixel classes are gated off in explained()
# (a pixel difference on an input ours decodes is ours' bug, a finding), and known_input is empty. The remainder
# ours still forwards to Wine with the switch on (reserved-marker JPEGs, RLE layouts other than bottom-up) is not
# claimed here: those layouts are not modelled against Wine, so a Wine bug on them surfaces as an open class to
# investigate rather than being falsely excused.
TARGETS["wic2"] = dict(TARGETS["wic"], ours={"VMMATE_WIC": "1", "VMMATE_WIC2": "1"}, level="full + VMMATE_WIC2",
                       module_level="full+wic2", ours_reaches_wine=False, known_input=[])
# the guard-only level (VMMATE_WIC_GUARD=1, docs/designs/wic-guard-only.md): ours is Wine's decoders behind the header
# guard, so the wic target's rules hold unchanged (ours runs Wine's code); a difference is the guard's refusal or a bug
# in the level. The module writes its level at load into the VMMATE_MODSTATS directory; the summary names it, and a
# run whose ours arm served any other level fails.
TARGETS["wicg"] = dict(TARGETS["wic"], ours={"VMMATE_WIC_GUARD": "1"}, level="guard-only (VMMATE_WIC_GUARD=1)",
                       module_level="guard-only", pass_env=TARGETS["wic"]["pass_env"] + ["VMMATE_WIC_GUARD"])


# ---- engine plumbing ---------------------------------------------------------------------------------------
def load_builder():
    spec = importlib.util.spec_from_file_location("build_module", os.path.join(HERE, "build-module.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def read_stats(d):
    """{module: [rust, fallback]} summed over the .modstats files in d (file names <m>-<face>-<pid>)."""
    tot = {}
    for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        if not f.endswith(".modstats"):
            continue
        m = f.rsplit("-", 2)[0]
        c = tot.setdefault(m, [0, 0])
        for line in open(os.path.join(d, f), errors="replace"):
            p = line.split()
            if not line.startswith("#") and len(p) == 4 and p[1].isdigit() and p[2].isdigit():
                c[0] += int(p[1])
                c[1] += int(p[2])
    return tot


def read_levels(d):
    """The module levels written in d: {name} from every <m>-<face>-<pid>.level file's "level=<name>" line."""
    out = set()
    for f in sorted(os.listdir(d)) if os.path.isdir(d) else []:
        if f.endswith(".level"):
            for line in open(os.path.join(d, f), errors="replace"):
                if line.startswith("level="):
                    out.add(line[len("level="):].strip())
    return out


def level_check(t, levels, faces):
    """(observed text, ok) for a target with a module_level: ok only when, on every face, the ours arm wrote that
    level and no other (levels: {"<arm>/<face>": [names]}, as saved in the state file)."""
    want = t.get("module_level")
    if not want:
        return "n/a", True
    seen = {f: levels.get(f"ours/{f}", []) for f in faces}
    text = ";".join(f"{f}:{'+'.join(v) or 'missing'}" for f, v in seen.items())
    return text, all(v == [want] for v in seen.values())


def make_seeds(kind, work):
    """The seed files a target's probe mutates, made fresh (deterministic generators, nothing committed):
    wic = tests/engine/wic/gen-corpus.py (PNG, BMP, GIF, ICO) and jpeg-corpus.c (JPEG through ImageIO)."""
    out = os.path.join(work, f"seeds-{kind}")
    os.makedirs(out, exist_ok=True)
    if kind == "wic":
        wic = os.path.join(ROOT, "tests", "engine", "wic")
        subprocess.run([sys.executable, "-I", os.path.join(wic, "gen-corpus.py"), out], check=True,
                       stdout=subprocess.DEVNULL)
        tool = os.path.join(work, "jpeg-corpus")
        subprocess.run(["clang", "-O1", "-o", tool, os.path.join(wic, "jpeg-corpus.c"), "-framework",
                        "ApplicationServices", "-framework", "ImageIO"], check=True)
        subprocess.run([tool, out], check=True, stdout=subprocess.DEVNULL)
    return out


def probe_env(t, prefix, engine_env, environ):
    """The probe's environment: a fixed list, the engine's own variables, and the target's "pass_env" names
    from the driver's environment (tuning switches of ours that both arms see, e.g. VMMATE_WIC_IMAGEIO_MIN;
    the oracle stays Wine through its kill switch). Later sources win: the engine manifest's env overrides
    the fixed list, and a pass_env name set in the driver's environment overrides both."""
    return {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1", "VMMATE_DISPLAY": "null",
            "PATH": "/usr/bin:/bin", "HOME": environ["HOME"], **engine_env,
            **{k: environ[k] for k in t.get("pass_env", []) if k in environ}}


def server_env(t, run_env):
    """The shared wineserver's environment: the probes' base environment plus the target's "server" switches, never
    an arm's ("oracle"/"ours"). A wineserver takes the environment of the process that starts it, and both arms talk
    to the same one, so an arm's kill switch there would hold for both."""
    return {**run_env, **t.get("server", {})}


def server_kills(env):
    """The SERVER_FEATURES a wineserver started with `env` runs without: VMMATE_NT=0, the feature's family switch
    set to 0, or VMMATE_NT_OFF naming it (or all)."""
    if env.get("VMMATE_NT", "").strip() == "0":
        return sorted(SERVER_FEATURES)
    off = set(re.split(r"[,\s]+", env.get("VMMATE_NT_OFF", "").strip()))
    return sorted(n for n, fam in SERVER_FEATURES.items()
                  if n in off or "all" in off or env.get(fam, "").strip() == "0")


class RouteServer:
    """The environment's one wineserver, started by the driver itself with server_env, so that neither arm's
    switches reach it. start() kills any server of the prefix and waits until it is gone (`wineserver -w`), so the
    old one cannot hold the prefix while ours starts (ours would exit, and the next probe would start one with its
    own arm's environment); then runs `wineserver -f -p<SERVER_PERSIST_S>` (bounded: if the driver dies, the server
    ends that long after its last client) and waits until a server holds the prefix while ours still runs (ours
    exits at once when another one holds it). Each wait is bounded by wait_s and raises: the run stops rather than
    fuzz on a server it did not start. On a timeout our own recorded child is killed (never a pattern kill).
    ensure() starts it again when it died; close() stops it and only reports a failure."""

    def __init__(self, wineserver, env, wait_s=SERVER_WAIT_S, persist_s=SERVER_PERSIST_S):
        self.bin, self.env, self.wait_s, self.persist_s = wineserver, env, wait_s, persist_s
        self.p = None
        self.restarts = 0

    def _run(self, *args, timeout):
        return subprocess.run([self.bin, *args], env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, timeout=timeout)

    def _reap(self, kill=False):
        """Our own server child gone: waited for (bounded), killed when it outlives that or `kill`."""
        if self.p is None:
            return
        if not kill:
            try:
                self.p.wait(timeout=self.wait_s)
            except subprocess.TimeoutExpired:
                kill = True
        if kill:
            self.p.kill()
            self.p.wait()
        self.p = None

    def stop(self):
        try:
            self._run("-k", timeout=self.wait_s)
            self._run("-w", timeout=self.wait_s)
        except subprocess.TimeoutExpired:
            self._reap(kill=True)
            raise RuntimeError(f"the wineserver of {self.env.get('WINEPREFIX')} did not exit within {self.wait_s} s "
                               "of wineserver -k") from None
        self._reap()

    def start(self):
        self.stop()
        self.p = subprocess.Popen([self.bin, "-f", f"-p{self.persist_s}"], env=self.env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        end = time.monotonic() + self.wait_s
        while time.monotonic() < end:
            if self.p.poll() is not None:
                rc = self.p.returncode
                self._reap()
                raise RuntimeError(f"the driver's wineserver exited at start ({rc}): another server "
                                   f"holds {self.env.get('WINEPREFIX')}")
            try:
                self._run("-w", timeout=1)
            except subprocess.TimeoutExpired:  # a server holds the prefix; ours, if it still runs
                if self.p.poll() is None:
                    return
                continue
            time.sleep(0.1)
        self._reap(kill=True)
        raise RuntimeError(f"the driver's wineserver did not hold {self.env.get('WINEPREFIX')} within {self.wait_s} s")

    def ensure(self):
        if self.p is None or self.p.poll() is not None:
            if self.p is not None:
                self.restarts += 1
                print(f"  wineserver exited ({self.p.returncode}); started again with the target's server "
                      "environment", flush=True)
            self.start()

    def close(self):
        try:
            self.stop()
        except RuntimeError as e:
            print(f"ERROR {e}", flush=True)


class Env:
    """One environment with the target's module sets installed, the probe built per face."""

    def __init__(self, target, faces, opts):
        self.t, self.faces, self.o = TARGETS[target], faces, opts
        self.name = target
        bm = load_builder()
        app = os.environ.get("VMMATE_WINE_APP") or bm.default_engine()
        os.environ["VMMATE_WINE_APP"] = app
        self.wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
        unitrun.no_lan(self.wine)
        manifest = json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
        self.work = tempfile.mkdtemp(prefix=f"diff-fuzz-{target}-")
        mingw = bm.mingw_bin()
        self.exe = {}
        for face in faces:
            cc, suf = CC[face]
            exe = f"dfz_{target}_{suf}.exe"
            subprocess.run([os.path.join(mingw, cc), "-O1", "-o", os.path.join(self.work, exe),
                            os.path.join(PDIR, self.t["probe"]), *["-l" + x for x in self.t["libs"]]], check=True)
            self.exe[face] = exe
        self.s = compat.Session("openwine", os.path.join(self.work, "mcp.err"), argv=[opts["vmm"], "mcp"])
        ok, env, _ = self.s.call("env_create", base=opts["base"])
        if not ok:
            raise SystemExit(f"env_create failed: {env}")
        self.env = env
        self.prefix = os.path.realpath(env["dir"])
        self.drive_c = os.path.join(self.prefix, "drive_c")
        self.run_env = probe_env(self.t, self.prefix, manifest.get("env", {}), os.environ)
        for face in faces:
            shutil.copy(os.path.join(self.work, self.exe[face]), self.drive_c)
        if self.t.get("files"):
            src = make_seeds(self.t["files"], self.work)
            dst = os.path.join(self.drive_c, "dfzseeds")
            os.makedirs(dst, exist_ok=True)
            for f in sorted(os.listdir(src)):
                if os.path.isfile(os.path.join(src, f)) and not os.path.islink(os.path.join(src, f)):
                    shutil.copy(os.path.join(src, f), dst)
        # crash details to the log, never a dialog (CLAUDE.md)
        self.wine_raw(["reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                       "/d", "0", "/f"])
        for m in self.t["sets"]:
            out = os.path.join(opts["sets"], m)
            if not os.path.isfile(os.path.join(out, "manifest.json")):
                raise SystemExit(f"no module set {out} (scripts/build-module.py {m})")
            bm.install(out, self.prefix)
            self.wine_raw(["reg", "add", "HKCU\\Software\\Wine\\DllOverrides", "/v", m, "/d", "native,builtin", "/f"])
        unitrun.no_lan(os.path.join(os.path.dirname(self.wine), "wineserver"))  # as a wine-started server would run
        self.serve(faces[0])

    def serve(self, face):
        """Starts the driver's wineserver (RouteServer with server_env) and runs the probe's selftest on it. Until this
        returns, cmd_run and cmd_regress have no Env to close: on any failure (a refused server environment, a failed
        selftest, a SIGTERM's Pause during the selftest) the server is stopped here before the exception leaves."""
        senv = server_env(self.t, self.run_env)
        killed = [n for n in server_kills(senv) if n in self.t.get("server_needs", [])]
        if killed:
            raise SystemExit(f"the {self.name} server environment kills {', '.join(killed)}: the route proof would "
                             "fail for the harness, not for a fallback")
        self.server = RouteServer(os.path.join(os.path.dirname(self.wine), "wineserver"), senv)
        self.stats = {"oracle": {}, "ours": {}}
        self.proof_log = {}  # (arm, face) -> processes that printed the target's proof line
        self.levels = {}  # (arm, face) -> module levels its processes wrote (read_levels)
        self.exit_crash = []  # (arm, face, detail) of probes that died after their last finished case
        self.last_kill = None  # why watch() killed the last probe, None when it exited by itself
        self.last_parked = []  # the parks (s) watch() saw during the last probe
        self.lost_why = {}  # (arm, case) -> why a replay gave that case no record
        self.inflight = {}  # (arm, face, case) -> the W line of the call a verbose replay crashed in
        try:
            try:
                self.server.start()
            except RuntimeError as e:
                raise SystemExit(f"{self.name}: {e}") from None
            out, _ = self.probe(face, "oracle", ["selftest"], "selftest")
            if "selftest ok" not in out:
                raise SystemExit(f"probe selftest failed: {out[-300:]!r}")
        except BaseException:
            self.server.close()
            raise

    def note_exit_crash(self, arm, face, out, err):
        hang = "TIMEOUT" in out[-20:]
        self.exit_crash.append((arm, face, ("hang " if hang else "") + backtrace(err)))

    def wine_raw(self, args, extra=None, timeout=120):
        return subprocess.run([self.wine, *args], env={**self.run_env, **(extra or {})}, cwd=self.drive_c,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL,
                              timeout=timeout).stdout.decode(errors="replace")

    def probe(self, face, arm, args, tag):
        """Runs the probe on one arm; returns (stdout text, stderr text). Counters are summed per arm."""
        sd = os.path.join(self.drive_c, f"dfzstats-{arm}")
        shutil.rmtree(sd, ignore_errors=True)
        os.makedirs(sd)
        extra = {**self.t[arm], "VMMATE_MODSTATS": f"C:\\dfzstats-{arm}"}
        self.server.ensure()
        out_p, err_p = os.path.join(self.work, f"{tag}.out"), os.path.join(self.work, f"{tag}.err")
        with open(out_p, "w") as fo, open(err_p, "w") as fe:
            p = subprocess.Popen([self.wine, "C:\\" + self.exe[face], *args], env={**self.run_env, **extra},
                                 cwd=self.drive_c, stdout=fo, stderr=fe, stdin=subprocess.DEVNULL)
            self.last_parked = []
            why = self.last_kill = watch(p, out_p, host_stall(), START_S, RUN_TIMEOUT, gaps=self.last_parked)
            if why:
                fo.write("\nTIMEOUT\n")
                print(f"  {self.name} {face} {arm}: probe {tag} killed ({why})", flush=True)
        for m, (r, f) in read_stats(sd).items():
            c = self.stats[arm].setdefault((face, m), [0, 0])
            c[0] += r
            c[1] += f
        self.levels.setdefault((arm, face), set()).update(read_levels(sd))
        err = open(err_p, errors="replace").read()
        if self.t.get("proof_log") and re.search(self.t["proof_log"], err):
            self.proof_log[(arm, face)] = self.proof_log.get((arm, face), 0) + 1
        if self.o.get("save"):
            os.makedirs(self.o["save"], exist_ok=True)
            shutil.copy(out_p, os.path.join(self.o["save"], f"{tag}.out"))
            shutil.copy(err_p, os.path.join(self.o["save"], f"{tag}.err"))
        return open(out_p, errors="replace").read(), err

    def run_cases(self, face, arm, cases, verbose=False, tag="replay"):
        """{index: hash or 'CRASH...'} (and {index: record} with verbose) for [(index, bytes)]; a crash or hang
        on a case records it and the rest runs in a new process."""
        res, recs, todo, k, reran = {}, {}, list(cases), 0, set()
        while todo:
            fn = os.path.join(self.drive_c, f"dfzcases-{arm}.txt")
            with open(fn, "w") as fh:
                for i, b in todo:
                    fh.write(f"{i} {binascii.hexlify(b).decode()}\n")
            out, err = self.probe(face, arm, ["replay", f"C:\\dfzcases-{arm}.txt", *(["v"] if verbose else [])],
                                  f"{tag}-{face}-{arm}-{k}")
            k += 1
            last, ended = parse(out, res, recs)
            if out.rstrip().endswith("done"):
                break
            if last is None:  # died before the first case: setup failure, not a case's crash
                why = f"killed ({self.last_kill})" if self.last_kill else f"no case started: {out.strip()[-160:]!r}"
                for i, _ in todo:
                    res[i] = "CRASH-setup"
                    self.lost_why[(arm, i)] = why
                break
            pos = [i for i, _ in todo].index(last)
            if ended:  # every case it started finished: it died after one (at DLL detach, between cases)
                self.note_exit_crash(arm, face, out, err)
                todo = todo[pos + 1:]
                continue
            if self._parked_hang(face, arm, out, last, reran):
                todo = todo[pos:]
                continue
            res[last] = "CRASH-hang" if "TIMEOUT" in out[-20:] or f"\nH {last}" in out else "CRASH"
            recs[last] = f"{res[last]} after '{parse.last_t}' {backtrace(err)}"
            self.inflight[(arm, face, last)] = parse.last_w
            todo = todo[pos + 1:]
        return res, recs

    def replay(self, face, arm, cases, tag="replay"):
        """run_cases with records, and once more in a new process for the cases that came back without one (the
        batch died or was killed before reaching them): ({i: hash}, {i: record}, {i: why}), `why` for each case
        still without a record (replay-lost). Its record is never stood in for by a hash (msgq seed 4, i386
        chunk 0, 2026-11-13: a gen hash compared with the oracle's record made ten bogus signatures)."""
        self.lost_why = {}
        res, recs = self.run_cases(face, arm, cases, verbose=True, tag=tag)
        again = [(i, b) for i, b in cases if i not in recs]
        if again:
            r2, rec2 = self.run_cases(face, arm, again, verbose=True, tag=tag + "-again")
            res.update(r2)
            recs.update(rec2)
        return res, recs, {i: self.lost_why.get((arm, i), "no record in the probe's output")
                           for i, _ in cases if i not in recs}

    def _parked_hang(self, face, arm, out, last, reran):
        """Whether case `last` ended with the probe's own watchdog ("H last") in a probe watch() saw parked, the first
        time for that case: the watchdog counts wall time, so a park longer than DFZ_CASE_SECS ends whatever case was
        running when the queue runner stopped the job (BP4c msgq seed 74 case 13184, 2026-11-17: ours' generation run
        "CRASH-hang" after a 2394 s park, every replay fine). The caller runs the case again in a new process."""
        if f"\nH {last}" not in out or not getattr(self, "last_parked", None) or last in reran:
            return False
        reran.add(last)
        print(f"  {face} {arm}: case {last}'s watchdog hang came after a park of {sum(self.last_parked):.0f} s:"
              " running it again", flush=True)
        return True

    def run_gen(self, face, arm, seed, start, count, tag):
        res, recs, at, k, reran = {}, {}, start, 0, set()
        while at < start + count:
            out, err = self.probe(face, arm, ["gen", str(seed), str(at), str(start + count - at)], f"{tag}-{arm}-{k}")
            k += 1
            last, ended = parse(out, res, recs)
            if out.rstrip().endswith("done"):
                break
            if last is None:
                raise RuntimeError(f"{face} {arm}: probe failed before its first case: {out[-300:]!r} {err[-300:]!r}")
            if ended:  # died after its last finished case: the case's hash stands, the exit is recorded
                self.note_exit_crash(arm, face, out, err)
                at = last + 1
                continue
            if self._parked_hang(face, arm, out, last, reran):
                at = last
                continue
            res[last] = "CRASH-hang" if "TIMEOUT" in out[-20:] or f"\nH {last}" in out else "CRASH"
            recs[last] = f"{res[last]} {backtrace(err)}"
            at = last + 1
        return res, recs

    def dump_range(self, face, seed, start, count):
        out, _ = self.probe(face, "oracle", ["dump", str(seed), str(start), str(count)], f"dump-{face}-{start}")
        return {int(m.group(1)): binascii.unhexlify(m.group(2)) for m in re.finditer(r"^X (\d+) ([0-9a-f]*)$", out, re.M)}

    def dump(self, face, seed, idx):
        out, _ = self.probe(face, "oracle", ["dump", str(seed), str(idx), "1"], f"dump-{face}-{idx}")
        m = re.search(rf"^X {idx} ([0-9a-f]*)$", out, re.M)
        return binascii.unhexlify(m.group(1)) if m else b""

    def close(self):
        self.server.close()
        if self.o.get("keep"):
            print(f"kept environment {self.env['env']} ({self.prefix})")
        else:
            try:
                self.s.cleanup_call("env_destroy", env=self.env["env"])
            except compat.SessionError:  # the controller died (a SIGTERM to the whole job): a fresh one destroys
                self.s.close()
                self.s = compat.Session("openwine", os.path.join(self.work, "mcp.err"), timeout=60,
                                        argv=[self.o["vmm"], "mcp"])
                self.s.cleanup_call("env_destroy", env=self.env["env"])
        self.s.close()
        shutil.rmtree(self.work, ignore_errors=True)


def parse(out, res, recs):
    """Fills res/recs from a probe's output; returns (index, ended): the last case started (None: no "B"
    line), and whether it finished (its "C" line came). A probe without "done" whose last case ended died
    after it (at exit or between cases): that case's answer stands."""
    last_b, open_b = None, None
    parse.last_t = parse.last_w = ""
    for line in out.splitlines():
        if line.startswith("B "):
            last_b = open_b = int(line[2:])
            parse.last_t = parse.last_w = ""
        elif line.startswith("T "):
            parse.last_t = line[2:]
            parse.last_w = ""
        elif line.startswith("W "):  # a verbose probe's call about to run (dfz_bcrypt.c dfz_w)
            parse.last_w = line[2:]
        elif line.startswith("C "):
            p = line.split()
            res[int(p[1])] = p[2]
            open_b = None
        elif line.startswith("R "):
            p = line.split(" ", 2)
            recs[int(p[1])] = p[2] if len(p) > 2 else ""
    return (open_b, False) if open_b is not None else (last_b, last_b is not None)


def crash_both_wine(w):
    """The proof that a bcrypt case both arms crashed on is Wine's alone, or None. `w` is the in-flight call of
    ours' arm's verbose replay (its last W line after the last T line: "<export> <owner> <owner>", owners read from
    each handle's first ULONG by dfz_bcrypt.c dfz_own). Known only when that call had at least one handle and
    every handle it had was Wine's object (ALG0, HASH, KEY0, SCRT): ours' module creates only VM* objects, so a Wine
    object in ours' arm means ours declined to open it (outside ours' scope, or a provider only Wine has), and every
    export of ours answers None for such a handle (obj::classify gives Foreign), so the call ran Wine's copy. A
    handle of ours, a pseudo-handle (ours serves those in scope), an unknown owner or no W line is never known."""
    p = w.split()
    if len(p) != 3:
        return None
    owners = p[1:]
    if "wine" not in owners or any(o not in ("wine", "null") for o in owners):
        return None
    return f"ours' arm crashed in {p[0]} on Wine's handle(s) ({' '.join(owners)}): forwarded to Wine's copy"


def crash_point(rec):
    """The last record item before a verbose replay's crash ("CRASH after '<item>' ..."), or None."""
    m = re.match(r"CRASH after '(.*?)' ", rec + " ")
    return m.group(1) if m else None


def backtrace(err):
    """The first lines of a crash's backtrace from winedbg's stderr (crash dialogs are off)."""
    keep = [x for x in err.splitlines() if re.match(r"\s*(=>)?\s*\d+ 0x|Unhandled exception|panicked", x)]
    return " | ".join(x.strip() for x in keep[:6])[:600]


# ---- minimisation ------------------------------------------------------------------------------------------
DEADLINE = [None]  # the run's budget end (unix time); minimisation stops there with what it has


def past_deadline():
    return DEADLINE[0] is not None and time.time() > DEADLINE[0]


def still(env, face, target, cands, want):
    """The first candidate whose arms still differ with signature `want` (one process per arm for all);
    None past the run's deadline (the minimisation keeps the smallest case so far)."""
    if past_deadline():
        return None
    items = list(enumerate(cands))
    ro, rec_o = env.run_cases(face, "oracle", items, verbose=True, tag="min")
    ru, rec_u = env.run_cases(face, "ours", items, verbose=True, tag="min")
    for i, c in items:
        a, b = rec_o.get(i), rec_u.get(i)
        if a is None or b is None:  # no record to compare (replay-lost): not a hit
            continue
        if ro.get(i) != ru.get(i) and _sig(a, b) == want and not explained(target, a, b, c):
            return c
    return None


def ddmin(env, face, target, data, want, rounds):
    """Zeller's ddmin over the case bytes (complements first), then single-byte zeroing; each round batches
    every candidate into one process per arm."""
    n = 2
    while len(data) > 1 and rounds > 0 and not past_deadline():
        rounds -= 1
        size = max(1, len(data) // n)
        chunks = [(i, min(i + size, len(data))) for i in range(0, len(data), size)]
        cands = [data[:a] + data[b:] for a, b in chunks] + [data[a:b] for a, b in chunks]
        hit = still(env, face, target, cands, want)
        if hit is not None:
            data = hit
            n = max(n - 1, 2)
        elif size == 1:
            break
        else:
            n = min(len(data), n * 2)
    if rounds > 0 and len(data) <= 256:  # simplify the values that are left
        cands = [data[:i] + b"\0" + data[i + 1:] for i in range(len(data)) if data[i]]
        while cands and rounds > 0 and not past_deadline():
            rounds -= 1
            hit = still(env, face, target, cands, want)
            if hit is None:
                break
            data = hit
            cands = [data[:i] + b"\0" + data[i + 1:] for i in range(len(data)) if data[i]]
    return data


# ---- classification ----------------------------------------------------------------------------------------
def classify(target, oracle, ours, data=None):
    """(class, detail): known:<rule> | bug-ours (crash ours) | bug-wine (crash oracle) | mismatch; a known class's
    detail is the host evidence its rules used (`data`: the case bytes, for a target's evidence hook)"""
    if ours.startswith("CRASH") and not oracle.startswith("CRASH"):
        return "crash-ours", ours[:300]
    if oracle.startswith("CRASH") and not ours.startswith("CRASH"):
        return "crash-oracle", oracle[:300]
    if TARGETS[target].get("guard_class") and data is not None and _wic_guard_refused(oracle, ours, data):
        return "known:wic-guard-size-class", "@guard size class"
    ev = []
    used = explained(target, oracle, ours, data, ev)
    if used:
        return "known:" + "+".join(sorted(used)), " / ".join(ev)
    d = _diff_items(oracle, ours)
    return "mismatch", " / ".join(f"oracle '{a}' ours '{b}'" for a, b in d[:3])[:500]


# the classes that excuse Wine reading memory it never wrote (ours forwards these containers to
# Wine): sound only where both arms run Wine's code, so they are gated on ours_reaches_wine and each
# names the container whose successful copy a settle() known_input match requires.
FORWARD_ONLY = {"wic-ico-pal-uninit", "wic-gif-lastpixel-uninit", "wic-bmp-rle-uninit"}
_KNOWN_INPUT_CONTAINER = {"wic-ico-pal-uninit": _WIC_ICO, "wic-gif-lastpixel-uninit": _WIC_GIF,
                          "wic-bmp-rle-uninit": _WIC_BMP}


def _has_success_copy(rec, container):
    """Whether record `rec` names `container` and shows a successful copy (`= 0`) of the frame itself: after
    its successful GetFrame (`frame 0`), the whole frame (`size 0 WxH`, a copy of 0,0 WxH), so the pixel a
    known_input rule names is in the copy. A known_input match needs proof the matching container decoded, not
    just that the input has the property (an input whose every record is `decoder 80004005` is not excused),
    nor a copy of some other rectangle."""
    items = _items(rec)
    if container not in items or "frame 0" not in items:
        items_after = []
    else:
        items_after = items[items.index("frame 0") + 1:]
    size = next((m for m in (re.match(r"size 0 (\d+)x(\d+)$", i) for i in items_after) if m), None)
    if not size:
        return False
    whole = (0, 0, int(size[1]), int(size[2]))
    for i in items_after:
        m = _WIC_COPY.match(i)
        if m and m[9] == "0" and (int(m[2]), int(m[3]), int(m[4]), int(m[5])) == whole:
            return True
    return False


def explained(target, oracle, ours, data=None, ev=None):
    """The names of the target's known rules that explain every differing item (items compared in order;
    the records must have the same length), or None. A rule is fn(oracle_item, ours_item, oracle_items,
    ours_items, index) -> bool; its docstring is the documentation (where ours follows Windows). With the case
    bytes, a target's "evidence" hook adds host-made items ("@..." items, the same on both arms; the probe never
    writes one) that rules may read; they are appended to `ev`."""
    a, b = [i for i in _items(oracle) if not i.startswith("@")], [i for i in _items(ours) if not i.startswith("@")]
    if len(a) != len(b):
        return None
    hook = TARGETS[target].get("evidence")
    extra = hook(data, a, b) if hook and data is not None and a != b else []
    if ev is not None:
        ev.extend(extra)
    a, b = a + extra, b + extra
    # the garbage-pixel classes excuse a difference only when both arms ran Wine's code (ours
    # forwards the container: ours_reaches_wine). On a target where ours decodes it with its own
    # Rust (wic2), a pixel difference there is ours' bug, a finding, so those classes do not apply.
    forward = TARGETS[target].get("ours_reaches_wine")
    rules = [(n, fn) for n, fn in TARGETS[target]["known"] if forward or n not in FORWARD_ONLY]
    used = set()
    for j, (x, y) in enumerate(zip(a, b)):
        if x == y:
            continue
        for name, fn in rules:
            if fn(x, y, a, b, j):
                used.add(name)
                break
        else:
            return None
    return used or None


def regress_path(target):
    return os.path.join(PDIR, "regress", f"{target}.cases")


def save_regression(target, face, cls, sig, detail, data):
    p = regress_path(target)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    hx = binascii.hexlify(data).decode()
    old = open(p).read() if os.path.exists(p) else ""
    if f" {hx}\n" in old:
        return False
    n = sum(1 for x in old.splitlines() if x and not x.startswith("#"))
    status = "known" if cls.startswith("known:") else "open"
    with open(p, "a") as fh:
        fh.write(f"# {status} {cls} {face} {sig} {time.strftime('%Y-%m-%d')}: {detail[:300]}\n{n} {hx}\n")
    return True


# ---- commands ----------------------------------------------------------------------------------------------
class Pause(Exception):
    pass


def proof_check(t, rust, faces):
    """(summary text, ok): on every face, ours served the target's modules in Rust and the oracle never did
    (a sum over faces would hide a face whose set did not load). Targets without module counters check
    their log line per face instead."""
    parts, ok = [], True
    for face in faces:
        if t["stats"]:
            def tot(arm, col):
                return sum(v[col] for k, v in rust.items() if isinstance(v, list)
                           and k.startswith(f"{arm}/{face}/") and k.split("/")[-1] in t["stats"])
            o, r, w = tot("ours", 0), tot("oracle", 0), tot("oracle", 1)
            parts.append(f"{face}:rust-ours={o},rust-oracle={r},wine-oracle={w}")
        elif t.get("proof_log"):
            o, r = rust.get(f"ours/{face}/log", 0), rust.get(f"oracle/{face}/log", 0)
            parts.append(f"{face}:log-ours={o},log-oracle={r}")
        else:
            return "n/a", True
        ok = ok and o > 0 and r == 0
    return "proof=" + ";".join(parts), ok


def lock_env():
    """The environment for a lock take: the run's budget end bounds the wait (LK_DEADLINE, the earlier of
    the caller's and ours), so a long admission or slot wait pauses the run (75) instead of outliving it."""
    env = dict(os.environ)
    if DEADLINE[0]:
        d, old = int(DEADLINE[0]), env.get("LK_DEADLINE", "")
        if not old.isdigit() or int(old) > d:
            env["LK_DEADLINE"] = str(d)
    return env


class AppsLock:
    """The apps lock for one chunk (with-lock.sh holds it while its child waits on our stdin; closing the pipe,
    or our death, releases it), so a long run gives the slot back between chunks. Exit 75 from the wait
    (LK_MAX_WAIT / LK_DEADLINE) raises Pause. Nothing to take when a parent holds it or with --no-lock."""

    def __init__(self, opts):
        self.skip = opts.get("no_lock") or bool(os.environ.get("VMMATE_LOCK_APPS"))
        self.p = None

    def __enter__(self):
        if self.skip:
            return self
        self.p = subprocess.Popen([os.path.join(HERE, "with-lock.sh"), "apps", sys.executable, "-I", "-c",
                                   "import sys; print('dfz-lock-held', flush=True); sys.stdin.read()"],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=lock_env())
        try:
            for line in self.p.stdout:
                if line.strip() == "dfz-lock-held":
                    return self
                print(line, end="", flush=True)  # with-lock.sh's own messages
        except BaseException:  # SIGTERM (Pause) while waiting: withdraw the ticket (with-lock.sh cleans up)
            self.p.terminate()
            self._drop()
            raise
        rc = self._drop()
        if rc == 75:
            raise Pause()
        raise RuntimeError(f"apps lock: with-lock.sh exited {rc}")

    def _drop(self):
        """Closes our ends of the pipes (EOF releases a held lock) and reaps the child; its exit code."""
        p, self.p = self.p, None
        p.stdin.close()
        try:
            rc = p.wait(timeout=60)
        except subprocess.TimeoutExpired:
            p.kill()  # our own child
            rc = p.wait()
        p.stdout.close()
        return rc

    def __exit__(self, *_):
        if self.p is not None:
            self._drop()
        return False


def cmd_run(target, opts):
    t = TARGETS[target]
    faces = opts["faces"] or t["faces"]
    seed, want = opts["seed"], opts["cases"]
    st_path = opts["state"] or os.path.join(WORK, "state", f"{target}-s{seed}.json")
    os.makedirs(os.path.dirname(st_path), exist_ok=True)
    st = {} if opts["fresh"] or not os.path.exists(st_path) else json.load(open(st_path))
    st.setdefault("cursor", {f: 0 for f in faces})
    for f in faces:
        st["cursor"].setdefault(f, 0)
    for k in ("execs", "agree"):
        st.setdefault(k, 0)
    st.setdefault("classes", {})
    st.setdefault("findings", [])
    st.setdefault("rust", {})
    t0 = time.time()
    deadline = t0 + opts["budget"] if opts["budget"] else None
    DEADLINE[0] = deadline
    def on_term(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)  # a second TERM must not cut the cleanup short
        raise Pause()

    signal.signal(signal.SIGTERM, on_term)

    def save():
        tmp = st_path + ".tmp"
        json.dump(st, open(tmp, "w"), indent=1)
        os.replace(tmp, st_path)

    env = None
    status = "done"
    try:
        with AppsLock(opts):
            env = Env(target, faces, opts)
        investigated = 0
        for face in faces:
            while st["cursor"][face] < want:
                if deadline and time.time() > deadline:
                    raise Pause()
                snap = json.dumps(st)
                try:
                    with AppsLock(opts):
                        investigated = run_chunk(env, t, target, face, seed, want, opts, st, investigated)
                except BaseException:
                    # an unfinished chunk runs again on resume: drop its partial counts (the regression file
                    # dedups its own entries)
                    st.clear()
                    st.update(json.loads(snap))
                    raise
                save()
                print(f"  {target} {face}: cases {st['cursor'][face]}/{want} ({time.time() - t0:.0f} s)", flush=True)
    except Pause:
        status = "paused"
    except Exception as e:  # noqa: BLE001  (a setup failure: reported in the summary, state kept)
        print(f"ERROR {target}: {type(e).__name__}: {e}", flush=True)
        status = "failed"
    finally:
        # from here the run only ends: a (further) SIGTERM must not cut the teardown short, leak the
        # environment and still report done
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if env is not None:
            for arm in ("oracle", "ours"):
                for (face, m), (r, f) in env.stats[arm].items():
                    c = st["rust"].setdefault(f"{arm}/{face}/{m}", [0, 0])
                    c[0] += r
                    c[1] += f
            for (arm, face), n in env.proof_log.items():
                st["rust"][f"{arm}/{face}/log"] = st["rust"].get(f"{arm}/{face}/log", 0) + n
            for (arm, face), names in env.levels.items():
                k = f"{arm}/{face}"
                st.setdefault("levels", {})[k] = sorted(set(st.get("levels", {}).get(k, [])) | names)
            save()
            try:
                env.close()  # destroying our environment needs no slot
            except Exception as e:  # noqa: BLE001  (the summary line still comes; the env leaks, named here)
                print(f"ERROR {target}: environment {env.env['env']} not destroyed: {type(e).__name__}: {e}",
                      flush=True)
    proof, proof_ok = proof_check(t, st["rust"], faces)
    if status == "done" and not proof_ok:
        print(f"FAIL  {target}: the arms did not run the paths they should on every face ({proof})", flush=True)
        status = "failed"
    finish(target, st, st_path, status, seed, faces, want, proof)


def run_chunk(env, t, target, face, seed, want, opts, st, investigated):
    """One chunk of generated cases on both arms: compare, replay, classify, minimise, record findings.
    Advances the face's cursor; returns the updated count of minimised findings."""
    start = st["cursor"][face]
    n = min(opts["chunk"], want - start)
    exits = len(env.exit_crash)
    ro, _ = env.run_gen(face, "oracle", seed, start, n, f"gen-{face}-{start}")
    ru, _ = env.run_gen(face, "ours", seed, start, n, f"gen-{face}-{start}")
    st["execs"] += 2 * n
    both = [i for i in range(start, start + n)
            if str(ro.get(i, "")).startswith("CRASH") and str(ru.get(i, "")).startswith("CRASH")]
    bad = [i for i in range(start, start + n) if ro.get(i) != ru.get(i) and i not in both]
    st["agree"] += n - len(bad) - len(both)
    if both and target != "bcrypt":  # Wine's code crashes on both arms (an export ours forwards): counted
        st["classes"]["crash-both"] = st["classes"].get("crash-both", 0) + len(both)
        if len(st.setdefault("crash_both", [])) < 20:
            data = env.dump(face, seed, both[0])
            _, rec = env.run_cases(face, "oracle", [(both[0], data)], verbose=True)
            st["crash_both"].append({"face": face, "case": both[0], "rec": rec.get(both[0], "")[:300]})
            print(f"  crash-both {face} case {both[0]}: {rec.get(both[0], '')[:300]}", flush=True)
    elif both:  # bcrypt: known only when both arms crash again at the same point, ours' in a call on Wine's handles
        cases = [(i, env.dump(face, seed, i)) for i in both]
        for i in both:
            for arm in ("oracle", "ours"):
                env.inflight.pop((arm, face, i), None)
        res_o, rec_o = env.run_cases(face, "oracle", cases, verbose=True)
        res_u, rec_u = env.run_cases(face, "ours", cases, verbose=True)
        for i in both:
            w = env.inflight.get(("ours", face, i), "")
            again = str(res_o.get(i, "")).startswith("CRASH") and str(res_u.get(i, "")).startswith("CRASH")
            at_o, at_u = crash_point(rec_o.get(i, "")), crash_point(rec_u.get(i, ""))
            proof = crash_both_wine(w) if again and at_o is not None and at_o == at_u else None
            cls = "known:crash-both-wine-handle" if proof else "crash-both"
            st["classes"][cls] = st["classes"].get(cls, 0) + 1
            if proof:
                print(f"  {cls} {face} case {i}: {proof}; both arms crashed after '{at_u}'", flush=True)
            elif len(st.setdefault("crash_both", [])) < 20:
                st["crash_both"].append({"face": face, "case": i, "rec": rec_u.get(i, "")[:300]})
                print(f"  crash-both {face} case {i}: oracle {rec_o.get(i, '')[:200]} | ours {rec_u.get(i, '')[:200]} "
                      f"in-flight '{w}'", flush=True)
    datas, rec_o, rec_u, ho, hu, lost = {}, {}, {}, {}, {}, {}
    settles = [0]
    if bad:
        datas = env.dump_range(face, seed, start, n)
        cases = [(i, datas.get(i, b"")) for i in bad]
        ho, rec_o, lost_o = env.replay(face, "oracle", cases)
        hu, rec_u, lost_u = env.replay(face, "ours", cases)
        lost = {i: lost_detail(lost_o, lost_u, i) for i in bad if i in lost_o or i in lost_u}
    if lost:  # still lost after the re-run: its first lost case, bytes and why are a finding (a crash that keeps
        # hitting ours before its first case stays triageable)
        i = min(lost)
        st["findings"].append({"face": face, "seed": seed, "case": i, "class": "replay-lost", "sig": "replay-lost",
                               "len": len(datas.get(i, b"")), "data": binascii.hexlify(datas.get(i, b"")).decode(),
                               "lost": len(lost), "new": False, "detail": lost[i][:400]})
    for i in bad:
        data = datas.get(i, b"")
        if i in lost:  # the gen hashes differ, but a replay gave no record: nothing to compare, an open class
            st["classes"]["replay-lost"] = st["classes"].get("replay-lost", 0) + 1
            if st["classes"]["replay-lost"] <= 3:
                print(f"  LOST {target} {face} case {i}: replay-lost: {lost[i][:300]}", flush=True)
            continue
        a, b = rec_o[i], rec_u[i]
        cls, detail = classify(target, a, b, data)
        answers, usig = None, None
        if cls == "mismatch":
            u = unstable(i, a, b, ro, ho)
            if u and settles[0] >= SETTLE_CAP:  # past the chunk's cap: never settled, an open class
                cls, detail = "unsettled", f"over the {SETTLE_CAP} settled cases of this chunk; {u[1]}"
                st.setdefault("unsettled", []).append(f"{face}:{i}")
            elif u:
                settles[0] += 1
                cls, detail, answers, usig = settle(env, target, face, i, data, a, b, u[1], detail,
                                                    (ro.get(i), ru.get(i)), (ho.get(i), hu.get(i)))
                answers = {"gen": {"oracle": str(ro.get(i)), "ours": str(ru.get(i))},
                           "replay_hash": {"oracle": str(ho.get(i)), "ours": str(hu.get(i))}, **answers,
                           "data": binascii.hexlify(data).decode()}
        st["classes"][cls] = st["classes"].get(cls, 0) + 1
        if cls == "unsettled":
            if st["classes"][cls] <= 3:
                print(f"  NOTE {target} {face} case {i}: {cls}: {detail}", flush=True)
            continue
        if cls == "unstable":  # nothing to compare: no minimisation, no regression entry; every case is printed
            # and kept with its input and each replay's record, so a person can judge it
            print(f"  NOTE {target} {face} case {i}: {cls}: {detail}", flush=True)
            if answers:
                st.setdefault("unstable_cases", []).append(
                    {"case": f"{face}:{i}", "gen": answers["gen"], "replay_hash": answers["replay_hash"],
                     "oracle": answers["oracle"], "ours": answers["ours"], "data": answers["data"]})
            continue
        sig = usig or _sig(a, b)
        if cls.startswith("known:"):
            if st["classes"][cls] == 1:  # one example per known class goes to the regression file
                save_regression(target, face, cls, sig, detail, data)
            continue
        key = f"{cls} {sig}"
        seen, at = st.setdefault("sigs", []), st.setdefault("sig_finding", {})
        if key in seen:  # this kind of difference is already minimised and saved: its finding lists this case too
            if key in at:
                f = st["findings"][at[key]]
                f.setdefault("cases", []).append(f"{face}:{i}")
                keep_answers(f, face, i, answers)
                print(f"  SAME {target} {face} case {i}: {cls} [{sig}] (stored with {f['face']}:{f['case']})", flush=True)
            continue
        seen.append(key)
        if cls not in ("unstable-ours", "unstable-history", "oracle-unstable", "oracle-moves-ours-differs", "replay-lost") and investigated < opts["max_inv"] and opts["max_min"] > 0:
            investigated += 1
            small = ddmin(env, face, target, data, sig, opts["max_min"])
            _, r2o = env.run_cases(face, "oracle", [(i, small)], verbose=True)
            _, r2u = env.run_cases(face, "ours", [(i, small)], verbose=True)
            a2, b2 = r2o.get(i, ""), r2u.get(i, "")
            if _sig(a2, b2) == sig:
                data, a, b = small, a2, b2
                cls, detail = classify(target, a, b, data)
        new = save_regression(target, face, cls, sig, detail, data)
        at[key] = len(st["findings"])
        st["findings"].append({"face": face, "seed": seed, "case": i, "class": cls, "sig": sig,
                               "len": len(data), "new": new, "detail": detail[:400], "cases": [f"{face}:{i}"]})
        keep_answers(st["findings"][-1], face, i, answers)
        print(f"MISMATCH {target} {face} case {i}: {cls} [{sig}] {len(data)} bytes: {detail[:300]}", flush=True)
    record_exit_crashes(st, env.exit_crash[exits:], target)
    st["cursor"][face] = start + n
    if bad:
        print(f"  {target} {face}: {len(bad)} differing in cases {start}..{start + n - 1}", flush=True)
    return investigated


def lost_detail(lost_o, lost_u, i):
    """Why case `i` has no record on each arm that lost it (Env.replay's third answer)."""
    return "; ".join(f"{arm} {w}" for arm, w in (("oracle", lost_o.get(i)), ("ours", lost_u.get(i))) if w)


def unstable(i, a, b, ro, ho):
    """("unstable", detail) for a mismatch that the case's bytes cannot explain: the verbose replay gives both
    arms the same record (`a`, `b`) although their gen hashes differed, or the oracle's own answer changed
    between its gen run and its replay (`ro`/`ho`: hashes). The same bytes in another process with another
    heap history answered differently: Wine's code read memory it never wrote (its RLE BMP decoder's skipped
    pixels, its GIF/ICO frames and converter, which ours forwards to as well), diff-fuzz wic seed 3 cases
    2973, 4092, 4908, 5078, 11963, 12024. Not ours: the oracle is not a reference for that case. A difference
    only ours' replay shows stays a mismatch. None otherwise. run_chunk then settles a match (settle()): the class
    names ours when ours' answer changes between replays, and a stable disagreement stays a mismatch."""
    if a == b and not a.startswith("CRASH"):
        return "unstable", f"replays agree; gen oracle {ro.get(i)}"
    o = ho.get(i)
    if o is not None and o != ro.get(i):
        return "unstable", f"oracle gen {ro.get(i)} replay {o}"
    return None


SETTLE_REPLAYS = 2
SETTLE_CAP = 40  # candidates settled per chunk (2 x SETTLE_REPLAYS probe runs each); the rest are "unsettled"


def _settle_norm(r):
    """A record as settle() compares it: a crash keeps its kind, last case step and backtrace frames, with the hex
    addresses and +offsets masked (they move with ASLR between processes, so an identical crash would look like a
    changing answer, while two different crashes at one step keep different frames)."""
    if not r.startswith("CRASH"):
        return r
    return re.sub(r"\b0x[0-9a-fA-F]+\b", "0x?", re.sub(r"\+(?:0x[0-9a-fA-F]+|\d+)\b", "+?", r))


def _known_pairs(target, seen, data):
    """known:<rules> when every differing pair of answers (each oracle answer against each ours answer, and ours'
    answers against each other) is explained by the target's known rules (their input properties included), else
    None; None as well when no two answers differ."""
    o, u = list(dict.fromkeys(seen["oracle"])), list(dict.fromkeys(seen["ours"]))
    pairs = [(x, y) for x in o for y in u if x != y] + [(x, y) for k, x in enumerate(u) for y in u[k + 1:]]
    used, ev = set(), []
    for x, y in pairs:
        if x.startswith("CRASH") or y.startswith("CRASH"):
            return None
        names = explained(target, x, y, data, ev)
        if not names:
            return None
        used |= names
    return ("known:" + "+".join(sorted(used)), " / ".join(dict.fromkeys(ev))) if used else None


def settle(env, target, face, i, data, a, b, why, detail, gen, rep):
    """(class, detail, answers, signature or None) of a case unstable() matched, from SETTLE_REPLAYS more replays
    per arm in fresh processes, so the side that moves is named (wic seed 6 case 17925, 2026-11-14: the old rule
    called it Wine's, but ours' answer changed between replays on aarch64, and on arm64ec both arms answered the
    same every replay and still disagreed). gen and rep: the (oracle, ours) hashes of the generation run and of
    the first replay. In order:
    - an extra replay of either arm came back without a record (setup failure, killed) -> "replay-lost" (open);
    - every pair of differing answers is explained by the target's known rules -> that known class (the known
      match comes first: Wine code behind ours' forwarding moves ours as well, e.g. wic's RLE BMP pixels);
    - every record agrees and only ours' generation hash moved, on an input a "known_input" rule of the target
      names (Wine reads memory it never wrote for it: wic seed 6 case 1632's GIF last pixel) -> that known class;
    - ours moved and the oracle did not: ours' records differ between replays, or its generation hash differs
      from its replay hash while the oracle's does not -> "unstable-ours", a finding (never minimised), signed by
      the face and how it moved: "between-replays" with _sig of ours' first two distinct answers, or
      "gen-vs-replay" (one finding per kind of difference; its case ids and kept answers list
      every case);
    - both arms' generation answers differ from their fresh replays, which agree: on a target whose ours arm runs
      Wine's code (ours_reaches_wine in TARGETS: wic) that is "unstable" below; on any other target ours' own code
      depends on its process history -> "unstable-history", an open class that fails the run;
    - the oracle's fresh replays differ from each other while ours' agree, on a target whose ours arm runs its own
      code (no ours_reaches_wine: wic2, msgq, ...) -> "oracle-unstable", open (Wine moving
      there says nothing about ours; _oracle_unstable records which items move and where ours differs);
    - else an arm's answer depends on its process history: "unstable" now means that the batched generation run
      and the fresh-process replays differ (or Wine's fresh replays differ) while ours' fresh replays agree; on
      wic all 13 seed-6 cases were Wine's own code behind our forwarding (uninitialised converter colors,
      RLE8 skipped pixels, the GIF last pixel), stable across fresh processes but not across a batch;
    - else each arm answers the same every time: different answers -> "mismatch" with classify's detail.
    Records are compared without crash backtraces (_settle_norm)."""
    seen, lost = {"oracle": [a], "ours": [b]}, []
    for k in range(SETTLE_REPLAYS):
        for arm in ("oracle", "ours"):
            _, rec = env.run_cases(face, arm, [(i, data)], verbose=True, tag=f"settle-{i}-{k}")
            if i in rec:
                seen[arm].append(rec[i])
            else:
                lost.append(arm)
    norm = {arm: [_settle_norm(r) for r in seen[arm]] for arm in seen}
    n_o, n_u = len(set(norm["oracle"])), len(set(norm["ours"]))
    tail = (f" ({n_o} oracle / {n_u} ours answers in {len(seen['oracle'])}/{len(seen['ours'])} replays;"
            f" generation hashes oracle {gen[0]} ours {gen[1]}, first replay {rep[0]} / {rep[1]})")
    if lost:
        arms = "+".join(sorted(set(lost)))
        return "replay-lost", f"settle replay of {arms} gave no record{tail}; {why}", seen, f"settle {arms}"
    known = _known_pairs(target, seen, data)
    if known:
        return known[0], f"{known[1]}{tail}"[:600], seen, None
    oracle_gen, ours_gen = gen[0] != rep[0], gen[1] != rep[1]
    if n_u > 1:
        u = list(dict.fromkeys(norm["ours"]))
        return ("unstable-ours", f"ours changes between replays{tail}: {' | '.join(dict.fromkeys(seen['ours']))}"[:600],
                seen, f"ours {face} between-replays {_sig(u[0], u[1])}")
    # a case whose records all agree and whose only movement is ours' generation hash, on an input a
    # known_input rule names, is known -- but only where ours forwards the container to Wine
    # (ours_reaches_wine), the record is not a crash, and it shows a successful copy of that
    # container (an input with the property whose every record is "decoder 80004005" is not excused).
    if (ours_gen and n_o == n_u == 1 and norm["oracle"][0] == norm["ours"][0]
            and not b.startswith("CRASH") and TARGETS.get(target, {}).get("ours_reaches_wine")):
        name = next((n for n, fn in TARGETS.get(target, {}).get("known_input", []) if fn(data)), None)
        if name and _has_success_copy(seen["ours"][0], _KNOWN_INPUT_CONTAINER.get(name, "")):
            return (f"known:{name}", f"every record agrees, only the generation hash moved; the input is one Wine's"
                    f" code reads unwritten memory for ({name}){tail}"[:600], seen, None)
    if ours_gen and not oracle_gen and n_o == 1:
        return ("unstable-ours", f"ours changes between its generation run and its replays (the oracle's did not)"
                f"{tail}: {' | '.join(dict.fromkeys(seen['ours']))}"[:600], seen, f"ours {face} gen-vs-replay")
    if n_o > 1 or norm["oracle"][0] == norm["ours"][0]:  # fresh replays agree: only the batch differed
        # every record agrees, the oracle's generation hash moved as well, and the input is one a "wine_unwritten"
        # rule names (Wine's own code, which ours runs too, copies bytes it never wrote: BP4d gdi seed 76 case 1498
        # on arm64ec) -> known
        wu = next((n for n, fn in TARGETS.get(target, {}).get("wine_unwritten", []) if fn(data)), None)
        if wu and oracle_gen and n_o == n_u == 1 and not b.startswith("CRASH"):
            return (f"known:{wu}", f"every record agrees, both arms' generation hashes moved; the input is one Wine's own"
                    f" code leaves partly unwritten ({wu}){tail}"[:600], seen, None)
        if ours_gen and not TARGETS.get(target, {}).get("ours_reaches_wine"):
            return ("unstable-history", f"ours' generation answer differs from its fresh replays and the target's ours"
                    f" arm runs no Wine code that could explain it{tail}; {why}"[:600], seen, f"ours {face} history")
        if n_o > 1 and not TARGETS.get(target, {}).get("ours_reaches_wine"):
            return _oracle_unstable(face, seen, tail, why)
        if n_o > 1:
            steady = _ours_differs_where_oracle_steady(seen)
            if steady:
                return ("oracle-moves-ours-differs", f"ours differs from the oracle at items {steady}, where the oracle's"
                        f" replays agree among themselves{tail}; {why}"[:600], seen,
                        f"ours {face} where oracle steady {_sig(seen['oracle'][0], seen['ours'][0])}")
        return "unstable", f"process-history dependent (generation run vs fresh replays){tail}; {why}", seen, None
    return "mismatch", f"{detail} (stable on both arms{tail}; {why})", seen, None


def _ours_differs_where_oracle_steady(seen):
    """The items (index:name) at which ours' answer differs from the oracle's although every oracle replay gives
    the same item there: Wine wobbling on one item says nothing about ours refusing or
    answering differently on another. Empty when ours agrees on every steady item (ours equal to one of the
    oracle's replays is the simplest such case). Records seen["items"]."""
    norm = {arm: [_items(_settle_norm(r)) for r in seen[arm]] for arm in ("oracle", "ours")}
    n = max(len(r) for r in norm["oracle"] + norm["ours"])
    at = lambda r, j: r[j] if j < len(r) else ""
    o, u = norm["oracle"][0], norm["ours"][0]
    steady = [j for j in range(n) if len({at(r, j) for r in norm["oracle"]}) == 1]
    differs = [j for j in steady if at(u, j) != at(o, j)]
    seen["items"] = {"oracle_moves": [j for j in range(n) if j not in steady], "ours_differs_where_steady": differs}
    return ",".join(_item_label(j, at(o, j) or at(u, j)) for j in differs)


def _item_label(j, item):
    """An item's index and name (up to its '=' or '['), for oracle-unstable's record."""
    name = re.split(r" = |=|\[", item, maxsplit=1)[0].strip()[:40]
    return f"{j}:{name}"


def _oracle_unstable(face, seen, tail, why):
    """settle()'s "oracle-unstable": ours answers the same every replay, the oracle's fresh
    replays differ from each other, and ours' arm runs its own code (no ours_reaches_wine), so Wine's movement
    explains nothing about ours. An open class with a regression entry; seen["items"] records, by item index,
    which items Wine's replays move on and where ours differs from each oracle replay, so a person sees at once
    whether ours differs only where Wine itself moves. No rule excuses it."""
    norm = {arm: [_items(_settle_norm(r)) for r in seen[arm]] for arm in ("oracle", "ours")}
    n = max(len(r) for r in norm["oracle"] + norm["ours"])
    at = lambda r, j: r[j] if j < len(r) else ""
    moves = [j for j in range(n) if len({at(r, j) for r in norm["oracle"]}) > 1]
    u = norm["ours"][0]
    differs = [[j for j in range(n) if at(r, j) != at(u, j)] for r in norm["oracle"]]
    only = all(set(d) <= set(moves) for d in differs)
    label = lambda js: ",".join(_item_label(j, at(norm["oracle"][0], j) or at(u, j)) for j in js) or "none"
    seen["items"] = {"oracle_moves": moves, "ours_differs": differs, "only_where_wine_moves": only}
    other = next((r for r in seen["oracle"] if _settle_norm(r) != _settle_norm(seen["ours"][0])), seen["oracle"][0])
    sig = _sig(other, seen["ours"][0]) or "same"
    detail = (f"Wine's fresh replays differ from each other and ours' do not; ours runs its own code here{tail};"
              f" Wine moves at items {label(moves)}; ours differs from oracle replay "
              + " / ".join(f"{k}: {label(d)}" for k, d in enumerate(differs))
              + f"; ours differs only where Wine moves: {'yes' if only else 'NO'}; {why}")
    return "oracle-unstable", detail[:600], seen, f"oracle {face} unstable {sig}"


KEEP_ANSWERS = 20


def keep_answers(f, face, i, answers):
    """An unstable-ours finding keeps, for up to KEEP_ANSWERS of its cases, each arm's answer per run (generation
    hash, then every replay's record) and the input: the case cannot be replayed to the same answer later."""
    if f["class"] not in ("unstable-ours", "unstable-history", "oracle-unstable", "oracle-moves-ours-differs") or not answers:
        return
    keep = f.setdefault("answers", {})
    if len(keep) < KEEP_ANSWERS:
        keep[f"{face}:{i}"] = {"gen": answers["gen"], "oracle": [r[:400] for r in answers["oracle"]],
                               "ours": [r[:400] for r in answers["ours"]], "data": answers["data"]}
        if "items" in answers:
            keep[f"{face}:{i}"]["items"] = answers["items"]


def record_exit_crashes(st, new, target):
    """Probes that died after their last finished case (e.g. at DLL detach): the cases' answers stand; the
    death is its own class per arm (exit-crash-ours is a finding, exit-crash-oracle Wine's)."""
    for arm, face, detail in new:
        cls = f"exit-crash-{arm}"
        st["classes"][cls] = st["classes"].get(cls, 0) + 1
        if len(st.setdefault("exit_crashes", [])) < 20:
            st["exit_crashes"].append({"arm": arm, "face": face, "detail": detail[:400]})
        print(f"{'MISMATCH' if arm == 'ours' else 'NOTE'} {target} {face}: {cls}: {detail[:300]}", flush=True)


# not failures of ours: known Windows-vs-Wine rules, Wine's code crashing on both arms, Wine crashing where
# ours answers (a Wine bug, saved as `open` for a look), Wine's process dying at exit
NOT_OURS = ("crash-both", "crash-oracle", "exit-crash-oracle", "unstable")


def open_count(classes):
    return sum(v for k, v in classes.items() if not k.startswith("known:") and k not in NOT_OURS)


CASES_SHOWN = 200


def finish(target, st, st_path, status, seed, faces, want, proof):
    if status == "done" and open_count(st["classes"]):
        status = "failed"
    ran = sum(st["cursor"].get(f, 0) for f in faces)
    cls = ",".join(f"{k}:{v}" for k, v in sorted(st["classes"].items())) or "none"
    for f in st["findings"]:  # one finding per signature; every case id of that signature, by face
        ids = f.get("cases") or [f"{f['face']}:{f['case']}"]
        more = f" +{len(ids) - CASES_SHOWN} more in the state file" if len(ids) > CASES_SHOWN else ""
        print(f"DIFF-FUZZ CASES target={target} class={f['class']} sig=[{f.get('sig', '')}] n={len(ids)} "
              f"ids={','.join(ids[:CASES_SHOWN])}{more}", flush=True)
    t = TARGETS[target]
    observed, level_ok = level_check(t, st.get("levels", {}), faces)
    if status == "done" and not level_ok:
        print(f"FAIL  {target}: the ours arm did not run at level {t['module_level']} on every face ({observed})",
              flush=True)
        status = "failed"
    ours = ",".join(f"{k}={v}" for k, v in sorted(t["ours"].items())) or "none"
    print(f"DIFF-FUZZ OURS target={target} level={t.get('level', 'n/a')} ours_env={ours} observed={observed}",
          flush=True)
    print(f"DIFF-FUZZ SUMMARY target={target} status={status} seed={seed} faces={','.join(faces)} "
          f"cases={ran}/{want * len(faces)} execs={st['execs']} agree={st['agree']} classes={cls} {proof} "
          f"state={st_path}", flush=True)
    sys.exit(0 if status == "done" else 75 if status == "paused" else 1)


def regress_class(target, a, b, data):
    """(class, detail) of one replayed case from the oracle's and ours' answers. Two crashes (or hangs) are
    crash-both before any comparison: the bare "CRASH" strings compare equal, and agreement must never mean
    that both arms died (e.g. Wine's 3DES on both arms)."""
    if a.startswith("CRASH") and b.startswith("CRASH"):
        return "known:crash-both", a[:200]  # Wine's code on both arms
    if a == b:
        return "agree", ""
    return classify(target, a, b, data)


def regress_verdict(cls, note):
    """(tag, ok) of one regression replay. An entry whose note starts with "agree" guards a fixed oracle bug
    (BC1: Wine's bcrypt crashed on these cases until its lane patch): it passes only when both arms agree, so a
    crash or any difference is a failure again. Otherwise a crash of Wine's code where ours answers
    (crash-oracle) is an oracle bug, never ours, and an "open" entry is an expected finding."""
    if note.startswith("agree"):
        return ("PASS", True) if cls == "agree" else ("FAIL", False)
    expect_open = note.startswith("open")
    oracle_bug = cls in ("crash-oracle", "exit-crash-oracle")
    ok = cls == "agree" or cls.startswith("known:") or oracle_bug or expect_open
    tag = "PASS" if cls == "agree" else "KNOWN" if cls.startswith("known:") else \
        "ORACLE" if oracle_bug else "OPEN" if expect_open else "FAIL"
    if expect_open and cls == "agree":
        tag = "XPASS"  # fixed: retag the entry
    return tag, ok


def cmd_regress(targets, opts):
    fails, paused = 0, False

    def on_term(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)  # a second TERM must not cut the cleanup short
        raise Pause()

    for target in targets:
        p = regress_path(target)
        if not os.path.exists(p):
            print(f"  {target}: no regression cases")
            continue
        entries, note = [], None
        for line in open(p):
            line = line.rstrip("\n")
            if line.startswith("#"):
                note = line[2:]
            elif line:
                i, hx = line.split(" ", 1)
                entries.append((int(i), binascii.unhexlify(hx), note or ""))
                note = None
        t = TARGETS[target]
        faces = opts["faces"] or t["faces"]
        lock = AppsLock(opts)
        lock.__enter__()  # a regression replay is short: one take for the target
        env = None
        try:
            signal.signal(signal.SIGTERM, on_term)
            env = Env(target, faces, opts)
            for face in faces:
                cases = [(i, b) for i, b, _ in entries]
                _, ro, lost_o = env.replay(face, "oracle", cases, tag="regress")
                _, ru, lost_u = env.replay(face, "ours", cases, tag="regress")
                for i, data, note in entries:
                    if i in lost_o or i in lost_u:
                        fails += 1
                        print(f"LOST  {target} {face} regress {i}: replay-lost {lost_detail(lost_o, lost_u, i)[:200]}",
                              flush=True)
                        continue
                    cls, detail = regress_class(target, ro[i], ru[i], data)
                    tag, ok = regress_verdict(cls, note)
                    fails += not ok
                    print(f"{tag:5} {target} {face} regress {i}: {cls} {detail[:200]}", flush=True)
            for arm, face, detail in env.exit_crash:
                fails += arm == "ours"
                print(f"{'FAIL' if arm == 'ours' else 'NOTE':5} {target} {face} exit-crash-{arm}: {detail[:200]}")
        except Pause:
            print(f"DIFF-FUZZ REGRESS PAUSED at {target} (SIGTERM): {fails} failure(s) so far", flush=True)
            paused = True
        finally:
            # as in cmd_run: a (further) SIGTERM must not cut the teardown short and leak the server or environment
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            if env is not None:
                env.close()
            lock.__exit__()
        if paused:
            sys.exit(75)
    print(f"DIFF-FUZZ REGRESS DONE: {fails} failure(s)")
    sys.exit(1 if fails else 0)


def dur(s):
    m = re.fullmatch(r"(\d+)([smh]?)", s)
    if not m:
        raise SystemExit(f"bad duration {s}")
    return int(m.group(1)) * {"": 1, "s": 1, "m": 60, "h": 3600}[m.group(2)]


def main():
    a = sys.argv[1:]
    if not a or a[0] in ("-h", "--help"):
        sys.exit(__doc__)
    if a[0] == "list":
        for k, v in TARGETS.items():
            print(f"{k:8} probe {v['probe']:14} sets {','.join(v['sets']) or '-':32} oracle "
                  f"{','.join(f'{x}={y}' for x, y in v['oracle'].items())}")
        return
    opt = lambda n, d=None: a[a.index(n) + 1] if n in a else d
    if len(a) < 2 or a[0] not in ("run", "regress") or (a[1] not in TARGETS and a[1] != "all"):
        sys.exit(__doc__)
    opts = {
        "seed": int(opt("--seed", "1")), "cases": int(opt("--cases", "2000")), "chunk": int(opt("--chunk", "400")),
        "faces": opt("--faces", "").split(",") if opt("--faces") else None,
        "budget": dur(opt("--budget", "0")), "state": opt("--state"), "fresh": "--fresh" in a,
        "sets": os.path.expanduser(opt("--sets", os.path.join(MAIN, "target", "modules"))),
        "vmm": os.path.expanduser(opt("--vmm", os.path.join(MAIN, "target", "release", "vmmate"))),
        "base": opt("--base", "win64-ref1"), "keep": "--keep" in a, "save": opt("--save"),
        "max_min": int(opt("--max-min", "12")), "max_inv": int(opt("--max-inv", "8")), "no_lock": "--no-lock" in a,
    }
    if a[0] == "run":
        if a[1] == "all":
            sys.exit("run takes one target")
        cmd_run(a[1], opts)
    else:
        cmd_regress(list(TARGETS) if a[1] == "all" else [a[1]], opts)


if __name__ == "__main__":
    main()
