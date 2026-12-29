#!/usr/bin/env python3
"""Median Mops/s per (heap, workload, threads, column) from bench.exe runs prefixed "<heap> r<n> "."""
import re, statistics, sys
from collections import defaultdict

runs = defaultdict(list)
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    m = re.match(r"(\w+) r\d+ (.+?)\s+threads=(\d+)\s+process heap\s+([\d.]+)\s+shared private heap\s+([\d.]+)\s+heap per thread\s+([\d.]+)", line)
    if m:
        for col, v in zip(("process", "shared", "per-thread"), m.group(4, 5, 6)):
            runs[(m.group(2), int(m.group(3)), col, m.group(1))].append(float(v))
keys = sorted({k[:3] for k in runs})
others = [v for v in ("vmh", "vmp") if any(k[3] == v for k in runs)]
print(f"{'workload':16} {'thr':>3} {'heap':10} {'w11':>7}" + "".join(f" {v:>7} {'ratio':>6}" for v in others))
for w, t, col in keys:
    a = runs.get((w, t, col, "w11"))
    if not a:
        continue
    ma = statistics.median(a)
    row = f"{w:16} {t:>3} {col:10} {ma:7.2f}"
    for v in others:
        b = runs.get((w, t, col, v))
        row += f" {statistics.median(b):7.2f} {statistics.median(b) / ma:5.2f}x" if b else " " * 15
    print(row)
