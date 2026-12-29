#!/usr/bin/env python3
"""Diff two runs of the oracle's heaptest.exe (oracle/README.md): failures per test line, normalised
for pointers and contexts, that one log has and the other lacks, grouped by test function."""
import re, sys
from collections import Counter

FUNCS = None

def funcs(src):
    out = []
    for n, line in enumerate(open(src, encoding="utf-8", errors="replace"), 1):
        m = re.match(r"static (?:void|DWORD WINAPI|LRESULT) +(\w+)\(", line)
        if m:
            out.append((n, m.group(1)))
    return out

def func_of(n):
    name = "?"
    for start, f in FUNCS:
        if start > n:
            break
        name = f
    return name

def fails(path):
    c = Counter()
    for line in open(path, encoding="utf-8", errors="replace"):
        m = re.search(r"heap\.c:(\d+): Test failed: (.*)", line)
        if m:
            msg = re.sub(r"[0-9A-Fa-f]{16}|0x[0-9a-f]+|\b\d+\b", "N", m.group(2).strip())
            c[(int(m.group(1)), msg)] += 1
    return c

if __name__ == "__main__":
    base, new, src = sys.argv[1:4]
    FUNCS = funcs(src)
    b, n = fails(base), fails(new)
    for title, x, y in (("only in " + new, n, b), ("only in " + base, b, n)):
        keys = sorted(k for k in x if k not in y)
        print(f"== {title}: {len(keys)} lines, {sum(x[k] for k in keys)} failures")
        per = Counter(func_of(k[0]) for k in keys)
        for f, cnt in per.most_common():
            print(f"   {f}: {cnt} lines")
        for k in keys:
            print(f"   {func_of(k[0])} :{k[0]} x{x[k]} {k[1]}")
