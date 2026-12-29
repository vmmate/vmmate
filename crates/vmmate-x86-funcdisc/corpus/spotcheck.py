#!/usr/bin/env python3
"""Spot-check truth files against a linear-sweep disassembly (llvm-objdump -d) of the
stripped binary. usage: python3 -I spotcheck.py <corpus-dir> <name> [name ...]

For every truth row: the rva must be an instruction start; a sized row must end on an
instruction start (or at the end of its section). Prints mismatches and a summary line.
A linear sweep can desync after data in code, so a miss is a lead to inspect, not a verdict.
"""
import glob
import json
import os
import re
import subprocess
import sys


def objdump():
    if os.environ.get("LLVM_OBJDUMP"):
        return os.environ["LLVM_OBJDUMP"]
    cache = os.environ.get("VMMATE_SCRIPT_CACHE") or os.path.expanduser("~/.cache/vmmate-dev")
    work = os.environ.get("FUNCDISC_WORK") or os.path.join(cache, "funcdisc")
    c = sorted(glob.glob(os.path.join(work, "toolchains", "llvm-mingw-*", "bin", "llvm-objdump")))
    return c[-1] if c else "llvm-objdump"


def main():
    corpus, names = sys.argv[1], sys.argv[2:]
    tool = objdump()
    total_bad = 0
    for name in names:
        meta = json.load(open(os.path.join(corpus, name + ".meta.json")))
        base = int(meta["image_base"], 16)
        ends = {int(s["rva"], 16) + s["size"] for s in meta["exec_sections"]}
        out = subprocess.run([tool, "-d", "--no-show-raw-insn", os.path.join(corpus, meta["stripped"])],
                             capture_output=True, text=True, check=True).stdout
        insn = set()
        for m in re.finditer(r"^\s*([0-9a-f]+):\s", out, re.M):
            insn.add(int(m.group(1), 16) - base)
        rows = [l.rstrip("\n").split("\t") for l in open(os.path.join(corpus, name + ".truth.tsv"))][1:]
        bad_start, bad_end, sized = [], [], 0
        for rva_s, size_s, kind, fname in rows:
            rva = int(rva_s, 16)
            if rva not in insn:
                bad_start.append((rva_s, kind, fname))
            if size_s != "-":
                sized += 1
                end = rva + int(size_s)
                if end not in insn and end not in ends:
                    bad_end.append((rva_s, size_s, kind, fname))
        total_bad += len(bad_start)
        print("%s: %d rows, %d not at an instruction start, %d sized rows, %d ends not at an instruction start"
              % (name, len(rows), len(bad_start), sized, len(bad_end)))
        for b in bad_start[:10]:
            print("  start-miss", *b)
        for b in bad_end[:10]:
            print("  end-miss  ", *b)
    return 1 if total_bad else 0


if __name__ == "__main__":
    sys.exit(main())
