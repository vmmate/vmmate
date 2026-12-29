#!/usr/bin/env python3 -I
"""Generates oracle input lines: usp10 test strings and random cases, with mock GetStringTypeW
values from Python's unicodedata (both sides read the types from the line).

  gen_cases.py WINE_SRC SEED COUNT > cases.txt
"""
import random
import re
import sys
import unicodedata

C1_UPPER, C1_LOWER, C1_DIGIT, C1_SPACE, C1_PUNCT, C1_CNTRL, C1_BLANK, C1_XDIGIT, C1_ALPHA, C1_DEFINED = (
    0x1, 0x2, 0x4, 0x8, 0x10, 0x20, 0x40, 0x80, 0x100, 0x200)
C2 = {"L": 1, "R": 2, "AL": 2, "EN": 3, "ES": 4, "ET": 5, "AN": 6, "CS": 7, "B": 8, "S": 9, "WS": 10, "ON": 11}


def ctype1(u):
    if 0xd800 <= u < 0xe000:
        return C1_DEFINED
    c = chr(u)
    cat = unicodedata.category(c)
    t = 0
    if cat == "Cn":
        return 0
    t |= C1_DEFINED
    if cat == "Lu":
        t |= C1_UPPER | C1_ALPHA
    elif cat == "Ll":
        t |= C1_LOWER | C1_ALPHA
    elif cat[0] == "L" or cat[0] == "M":
        t |= C1_ALPHA
    elif cat == "Nd":
        t |= C1_DIGIT
    elif cat[0] == "N":
        t |= C1_PUNCT
    elif cat == "Zs":
        t |= C1_SPACE | C1_BLANK
    elif cat in ("Zl", "Zp"):
        t |= C1_SPACE
    elif cat == "Cc":
        t |= C1_CNTRL
        if u in (9, 10, 11, 12, 13):
            t |= C1_SPACE
        if u == 9:
            t |= C1_BLANK
    elif cat[0] in "PS":
        t |= C1_PUNCT
    if chr(u) in "0123456789abcdefABCDEF":
        t |= C1_XDIGIT
    return t


def ctype2(u):
    if 0xd800 <= u < 0xe000:
        return 0
    return C2.get(unicodedata.bidirectional(chr(u)), 0)


def hexl(v):
    return ",".join(f"{x:x}" for x in v) if v else "-"


def ctrl_word(merge=0, legacy=0, extra=0):
    return (merge << 24) | (legacy << 23) | extra


def state_word(level=0, override=0, extra=0):
    return (level & 31) | (override << 5) | extra


def iline(s, ctrl, state, mx, tags):
    c = "-" if ctrl is None else f"{ctrl:x}"
    st = "-" if state is None else f"{state:x}"
    return f"I {c} {st} {mx} {tags} {hexl(s)} {hexl([ctype1(u) for u in s])} {hexl([ctype2(u) for u in s])}"


def usp10_strings(src):
    t = open(src + "/dlls/usp10/tests/usp10.c", encoding="utf-8").read()
    body = t[t.index("static void test_ScriptItemize"):t.index("static void test_ScriptItemize") + 60000]
    body = body[:body.index("\n}\n")]
    out = []
    for m in re.finditer(r"static const WCHAR (test\w+)\[\]\s*=\s*\{(.*?)\};", body, re.S):
        vals = []
        for tok in re.findall(r"0x[0-9a-fA-F]+|'\\?.'|\d+", m.group(2)):
            if tok.startswith("'"):
                ch = tok[1:-1]
                vals.append(ord(ch[-1]))
            else:
                vals.append(int(tok, 0))
        while vals and vals[-1] == 0:
            vals.pop()
        out.append((m.group(1), vals))
    return out


POOL = (
    [ord(c) for c in "abcXYZ  0123456789.,-+/%$#:;!?'\"()[]{}<>@\\^_`|~&*="]
    + [0x05d0, 0x05e9, 0x05dc, 0x05b8, 0x0627, 0x0644, 0x064a, 0x064f, 0x0661, 0x0662, 0x06f1, 0x06f2, 0x066b, 0x066c,
       0x0710, 0x0712, 0x0308, 0x0300, 0x0309, 0x0301, 0x0e04, 0x0e48, 0x0926, 0x0947, 0x0964, 0x0965, 0x09ac, 0x0b95,
       0x4e00, 0x3042, 0x30ab, 0xac00, 0x00a0, 0x2212, 0x2044, 0x00b2, 0x2070, 0x200b, 0x200c, 0x200d, 0x200e, 0x200f,
       0x202a, 0x202b, 0x202c, 0x202d, 0x202e, 0x2066, 0x2067, 0x2068, 0x2069, 0x00ad, 0x2029, 0x0085, 0x000a, 0x000d,
       0x0009, 0x0000, 0x001f, 0x000c, 0x202f, 0x20aa, 0x09f2, 0x0e3f, 0xe000, 0xd801, 0xdc19, 0xd835, 0xdc00, 0xdc35,
       0x2329, 0x232a, 0x3008, 0x3009, 0x00bb, 0x00ab, 0x2018, 0x201c, 0x2060, 0x3001, 0x3002, 0x30fc, 0x0f0b, 0x1100,
       0x1161, 0x11a8, 0xff01, 0x0021, 0x00b4, 0x2014, 0x2010, 0x05be, 0x0600, 0x06dd, 0x0378, 0xffff, 0x2013, 0x0e5b])
LTR_POOL = [ord(c) for c in "abcdXYZ  0123456789.,-+/%$#:;!?'\"()[]{}<>@\\^_`|~&*=\t\n"] + [
    0x00e9, 0x0301, 0x0300, 0x4e00, 0x3042, 0x0e04, 0x0926, 0x00a0, 0x00ad, 0x2029, 0x00b2, 0x2070, 0x0000, 0x001f,
    0x0430, 0x03b1, 0x2212, 0x2044, 0x3008, 0x3009, 0xd835, 0xdc00]


def rand_str(r, pool, maxlen):
    n = r.randint(1, maxlen)
    if r.random() < 0.3:  # runs of the same few characters
        sub = r.sample(pool, 4)
        return [r.choice(sub) for _ in range(n)]
    return [r.choice(pool) for _ in range(n)]


def rand_cfg(r):
    if r.random() < 0.15:
        return None, None
    ctrl = ctrl_word(r.random() < 0.4, r.random() < 0.2, r.choice([0, 0, 0, 0x10000, 0x200000, 0x400000, 0x9]))
    lv = r.choice([0, 0, 0, 1, 1, 2, 3, 4, 5, 30, 31])
    state = state_word(lv, int(r.random() < 0.25), r.choice([0, 0, 0, 0x100, 0x800]))
    if r.random() < 0.05:
        return ctrl, None
    if r.random() < 0.05:
        return None, state
    return ctrl, state


def main():
    src, seed, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    ML = int(sys.argv[4]) if len(sys.argv) > 4 else 40
    r = random.Random(seed)
    lines = []
    if seed == 0:
        for name, s in usp10_strings(src):
            for ctrl, state in [(None, None), (0, 0), (0, 1), (ctrl_word(1), 1), (0, state_word(0, 1)),
                                (0, state_word(1, 1)), (ctrl_word(0, 1), 2), (ctrl_word(1), 0)]:
                for tags in (0, 1):
                    lines.append(iline(s, ctrl, state, 15, tags))
            lines.append(f"B {hexl(s)}")
            for flag in (1, 2, 4, 3, 5, 6, 7):
                lines.append(f"C {flag:x} {hexl(s)} {hexl([ctype1(u) for u in s])} {hexl([ctype2(u) for u in s])}")
            for ctrl, state in [(0, 0), (0, 1), (0, state_word(0, 1))]:
                lines.append(f"D {ctrl:x} {state:x} {hexl(s)}")
    for _ in range(count):
        kind = r.random()
        if kind < 0.45:
            pool = LTR_POOL if r.random() < 0.3 else POOL
            s = rand_str(r, pool, ML)
            ctrl, state = rand_cfg(r)
            mx = r.choice([2, 3, 4, 6]) if r.random() < 0.15 else len(s) + 2
            lines.append(iline(s, ctrl, state, mx, int(r.random() < 0.5)))
        elif kind < 0.65:
            s = rand_str(r, POOL, ML)
            ctrl, state = rand_cfg(r)
            lines.append(f"D {ctrl or 0:x} {state or 0:x} {hexl(s)}")
        elif kind < 0.85:
            s = rand_str(r, POOL + LTR_POOL, ML)
            lines.append(f"B {hexl(s)}")
        elif kind < 0.93:
            n = r.randint(1, 24)
            top = r.choice([1, 2, 3, 7, 62])
            lines.append(f"L {hexl([r.randint(0, top) for _ in range(n)])}")
        else:
            s = rand_str(r, POOL, ML)
            lines.append(f"C {r.randint(0, 7):x} {hexl(s)} {hexl([ctype1(u) for u in s])} {hexl([ctype2(u) for u in s])}")
    # deep explicit nesting (overflow paths)
    if seed == 0:
        for k in (60, 64, 130):
            s = [0x202b] * k + [0x05d0, 0x61] + [0x202c] * (k // 2) + [0x2067] * 3 + [0x31, 0x2069]
            lines.append(f"D 0 0 {hexl(s)}")
            lines.append(iline(s, 0, 0, len(s) + 2, 1))
    print("\n".join(lines))


if __name__ == "__main__":
    main()
