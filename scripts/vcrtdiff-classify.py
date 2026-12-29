#!/usr/bin/env python3
"""vcrtdiff-classify.py WINE_LOG FACE_LOG [X64_WINE_LOG]: the differing lines of two tests/engine/vcrtdiff.c runs
(Wine's builtin module, then vmmate's face), by known class
(docs/designs/crt-complete.md section 7.2). Exit 1 when any line is in no known class.

Known classes, each a documented difference from Linux Wine 9.0:
  17 significant digits: the face prints Windows' digits (Wine prints every
    exact digit); every number agrees to a relative 1e-16, the rest of the text is equal (padding
    aside), errno is equal, and each return value is its own text's length (%g trims zeros, so
    the lengths may differ); a truncated call (-1) must be truncated on both sides, compared
    within the buffer size.
  Wine 9 _gmtime64_s range: Wine 11 (the reference engine) accepts -43200..MAX+46800 in
    msvcr100..120 (dlls/msvcrt/time.c), Wine 9 0..MAX; the face follows Wine 11.
  Wine i386 x87 math (i686 runs, given X64_WINE_LOG: Wine's x86_64 run of the same battery): Wine's
    i386 copy computes on x87, the face gives x86_64 Wine's answer, line for line (the class lane
    B3's oracle has: wine_oracle_math.rs).
"""
import re
import sys
from decimal import Decimal

MAX_TIME64 = 0x7_9340_6FFF  # _MAX__TIME64_T, 3001-01-01 07:59:59
NUM = re.compile(r"[-+]?\d+\.?\d*(?:[eE][-+]?\d+)?")


def lines(path):
    return open(path, encoding="latin-1").read().replace("\r", "").split("\n")


def printf_line(line):
    m = re.match(r'^(\S+) (\d+) (w?)"(.*)" -> (-?\d+) (-?\d+) ([0-9a-f]*)$', line)
    if not m:
        return None
    name, n, wide, fmt, ret, err, hx = m.groups()
    b = bytes.fromhex(hx)
    s = b.decode("utf-16-le", "replace") if wide else b.decode("latin-1")
    return name, fmt, ret, err, s.split("\x00")[0], int(n), bool(wide)


def shown(p):
    """The text a call reports (its return value's length) and the bytes after it, or None when
    the return value does not match the buffer. The log dumps n + 1 units (at most 201 narrow,
    121 wide), so a longer text is cut by the dump, not by the call."""
    ret, s = int(p[2]), p[4]
    if ret <= len(s):
        return s[:ret], s[ret:]
    if len(s) == min(p[5] + 1, 121 if p[6] else 201):
        return s, ""
    return None


def close(a, b):
    ta, tb = NUM.findall(a), NUM.findall(b)
    if len(ta) != len(tb) or NUM.sub("#", a).replace(" ", "") != NUM.sub("#", b).replace(" ", ""):
        return False
    for x, y in zip(ta, tb):
        if x != y and (Decimal(x) == 0 or abs(Decimal(x) - Decimal(y)) / abs(Decimal(x)) > Decimal("1e-16")):
            return False
    return True


def classify(a, b, x64):
    pa, pb = printf_line(a), printf_line(b)
    if pa and pb and pa[:2] == pb[:2] and pa[3] == pb[3]:
        if pa[2] == pb[2] == "-1":
            n = pa[5]
            if len(pa[4][:n]) == len(pb[4][:n]) and close(pa[4][:n], pb[4][:n]):
                return "17 significant digits (native parity)"
        elif "-1" not in (pa[2], pb[2]):
            sa, sb = shown(pa), shown(pb)
            if sa and sb and sa[1] == sb[1] and close(sa[0], sb[0]):
                return "17 significant digits (native parity)"
    ga = re.match(r"^_gmtime64_s (-?\d+) -> 22 22 ", a)
    gb = re.match(r"^_gmtime64_s (-?\d+) -> 0 12345 ", b)
    if ga and gb and ga.group(1) == gb.group(1):
        t = int(ga.group(1))
        if -43200 <= t < 0 or MAX_TIME64 < t <= MAX_TIME64 + 46800:
            return "Wine 9 _gmtime64_s range (Wine 11's served)"
    if x64 is not None and b == x64 and re.match(r"^(exp2|log2|cbrt|trunc|round)f? ", a):
        return "Wine i386 x87 math (the face gives Wine x86_64's answer)"
    return None


def main():
    w, o = lines(sys.argv[1]), lines(sys.argv[2])
    x = lines(sys.argv[3]) if len(sys.argv) > 3 else None
    if len(w) != len(o) or (x is not None and len(x) != len(w)):
        print(f"line counts differ: {len(w)} vs {len(o)}{'' if x is None else f' vs {len(x)}'}")
        return 1
    known, other = {}, []
    for i, (a, b) in enumerate(zip(w, o)):
        if a == b:
            continue
        k = classify(a, b, None if x is None else x[i])
        if k:
            known[k] = known.get(k, 0) + 1
        else:
            other.append((a, b))
    for k, v in sorted(known.items()):
        print(f"{v} {k}")
    print(f"{len(other)} unexplained")
    for a, b in other[:20]:
        print(f"  wine: {a[:200]}\n  face: {b[:200]}")
    return 1 if other else 0


sys.exit(main())
