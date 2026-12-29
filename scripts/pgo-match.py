#!/usr/bin/env python3 -I
"""How much of a PGO profile still applies to the current code (scripts/pgo.sh match).

LLVM drops the profile of a function whose name or CFG hash changed since the training, without a
word (-no-pgo-warn-mismatch). This compares the profile's (name, hash) pairs with those of freshly
instrumented builds of the same images (raw profiles dumped by loading each dylib once, all counts
zero) and reports per image, and for vmmate_x86 inside xtajit, how many profiled functions still
match and what share of the profile's counts they carry, and how many profiled functions carry value
profiles (indirect-call targets, memcpy sizes): none means the training recorded no value data (LLVM's
continuous mode, %c, records none), so the use build gets no indirect-call promotion.

  scripts/pgo-match.py --profdata <llvm-profdata> --profile <.profdata> --image xtajit=<raw> --image d3d_ndll=<raw> [--min 80]

--min: exit 1 when xtajit's or vmmate_x86's matched share is below it (percent).
"""
import argparse
import re
import subprocess
import sys


def functions(profdata, path, values=False):
    """name -> [CFG hash, block count total, indirect-call sites with data, memcpy sites with data]."""
    extra = ["--ic-targets", "--memop-sizes"] if values else []
    out = subprocess.run([profdata, "show", "--all-functions", "--counts", *extra, path], capture_output=True,
                         text=True, check=True).stdout
    fns, name = {}, None
    for line in out.splitlines():
        m = re.match(r"^  (\S.*):$", line)
        if m:
            name = m.group(1)
            fns[name] = [None, 0, 0, 0]
            continue
        m = re.match(r"^    Indirect Call Site Count: (\d+)$", line) if name is not None else None
        if m:
            fns[name][2] = int(m.group(1))
            continue
        m = re.match(r"^    Number of Memory Intrinsics Calls: (\d+)$", line) if name is not None else None
        if m:
            fns[name][3] = int(m.group(1))
            continue
        if name is None:
            continue
        m = re.match(r"^    Hash: (0x[0-9a-f]+)$", line)
        if m:
            fns[name][0] = m.group(1)
            continue
        m = re.match(r"^    Block counts: \[(.*)\]$", line)
        if m:
            fns[name][1] = sum(int(x) for x in m.group(1).split(",") if x.strip())
    return fns


def is_x86(name):
    return name.startswith("vmmate_x86.") or "10vmmate_x86" in name


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--profdata", required=True)
    ap.add_argument("--profile", required=True)
    ap.add_argument("--image", action="append", required=True, help="name=raw profile of a fresh instrumented build")
    ap.add_argument("--min", type=float)
    a = ap.parse_args()
    prof = functions(a.profdata, a.profile, values=True)
    images = {}
    for spec in a.image:
        n, _, raw = spec.partition("=")
        images[n] = {k: v[0] for k, v in functions(a.profdata, raw).items()}
    rows, vals = {}, {}
    for name, (h, count, ic, mem) in prof.items():
        home = next((n for n, fns in images.items() if name in fns), None)
        if home is None:
            home = "d3d_ndll" if "vmmate_d3d_ndll" in name and "d3d_ndll" in images else next(iter(images))
        state = "gone" if name not in images[home] else ("match" if images[home][name] == h else "hash")
        keys = [home] + (["vmmate_x86"] if home == "xtajit" and is_x86(name) else [])
        for k in keys:
            r = rows.setdefault(k, {"match": [0, 0], "hash": [0, 0], "gone": [0, 0]})
            r[state][0] += 1
            r[state][1] += count
            v = vals.setdefault(k, [0, 0, 0, 0])
            v[0] += ic > 0
            v[1] += ic
            v[2] += mem > 0
            v[3] += mem
    low = False
    for k in sorted(rows):
        r = rows[k]
        n = sum(v[0] for v in r.values())
        total = sum(v[1] for v in r.values()) or 1
        share = 100.0 * r["match"][1] / total
        print(f"PGO-MATCH {k}: {r['match'][0]}/{n} profiled functions match, {share:.1f}% of the profile's counts "
              f"(hash changed {r['hash'][0]} = {100.0 * r['hash'][1] / total:.1f}%, gone {r['gone'][0]} = {100.0 * r['gone'][1] / total:.1f}%)")
        v = vals[k]
        print(f"PGO-VALUES {k}: {v[0]} functions with indirect-call targets ({v[1]} sites), {v[2]} with memcpy "
              f"sizes ({v[3]} sites)" + ("" if v[0] or v[2] else ": no value profiles (no indirect-call promotion)"))
        if a.min is not None and k in ("xtajit", "vmmate_x86") and share < a.min:
            low = True
    if low:
        print(f"PGO-MATCH LOW: under {a.min:.0f}% for xtajit or vmmate_x86: retrain (profiles/pgo/PROVENANCE.md)")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
