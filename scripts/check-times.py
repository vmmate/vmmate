#!/usr/bin/env python3
"""Summarise check.sh per-gate timings (speed-infra 2026-11-03).

check.sh appends one row per gate to ~/.vmmate/logs/check-times.tsv (VMMATE_CHECK_TIMES):
  epoch  iso  run-id  phase  gate  seconds  rc  outcome  branch@commit  worktree

  scripts/check-times.py                 the newest run: phase totals, slowest 25 gates
  scripts/check-times.py --run ID        one run (run id from --list)
  scripts/check-times.py --list          one line per run (start, rev, wall, outcome)
  scripts/check-times.py --top N         how many gates to show
  scripts/check-times.py --file F        another TSV
  scripts/check-times.py --selftest
"""
import os
import sys
import tempfile

DEFAULT = os.path.expanduser("~/.vmmate/logs/check-times.tsv")


def load(path):
    runs = {}
    order = []
    try:
        fh = open(path, encoding="utf-8", errors="replace")
    except OSError:
        return runs, order
    with fh:
        for line in fh:
            f = line.rstrip("\n").split("\t")
            if len(f) < 8:
                continue
            try:
                secs = int(f[5])
            except ValueError:
                continue
            rid = f[2]
            if rid not in runs:
                runs[rid] = []
                order.append(rid)
            runs[rid].append({"iso": f[1], "phase": f[3], "gate": f[4], "secs": secs,
                              "rc": f[6], "out": f[7], "rev": f[8] if len(f) > 8 else "-"})
    return runs, order


def summary(rows, top):
    lines = []
    tot = {r["gate"]: r for r in rows if r["phase"] == "total"}
    rev = rows[0]["rev"] if rows else "-"
    lines.append(f"run started {rows[0]['iso'] if rows else '-'}  {rev}")
    for k in ("check.sh", "static phase", "build phase", "run phase"):
        if k in tot:
            lines.append(f"  {k:<14} {tot[k]['secs']:>6} s  {tot[k]['out']}")
    per = {}
    for r in rows:
        if r["phase"] != "total":
            per[r["phase"]] = per.get(r["phase"], 0) + r["secs"]
    lines.append("  gate seconds by phase: " + ", ".join(f"{p} {s} s" for p, s in sorted(per.items())))
    gates = sorted((r for r in rows if r["phase"] != "total"), key=lambda r: -r["secs"])
    lines.append(f"  slowest {min(top, len(gates))} gates:")
    for r in gates[:top]:
        lines.append(f"  {r['secs']:>6} s  {r['phase']:<6} {r['out']:<4} {r['gate']}")
    fails = [r["gate"] for r in rows if r["out"] == "FAIL" and r["phase"] != "total"]
    if fails:
        lines.append("  FAIL: " + "; ".join(fails))
    return "\n".join(lines)


def listing(runs, order):
    out = []
    for rid in order:
        rows = runs[rid]
        tot = {r["gate"]: r for r in rows if r["phase"] == "total"}
        wall = tot.get("check.sh", {}).get("secs", "-")
        res = tot.get("check.sh", {}).get("out", "unfinished")
        out.append(f"{rid:<22} {rows[0]['iso']}  {rows[0]['rev']:<40} wall {wall} s  {res}  ({len(rows)} rows)")
    return "\n".join(out)


def selftest():
    with tempfile.TemporaryDirectory() as d:
        p = os.path.join(d, "t.tsv")
        with open(p, "w") as fh:
            for row in (["1", "t1", "9.1", "build", "clippy host", "40", "0", "PASS", "b@1", "/w"],
                        ["2", "t2", "9.1", "run", "tests", "300", "0", "PASS", "b@1", "/w"],
                        ["3", "t3", "9.1", "run", "fmt", "2", "1", "FAIL", "b@1", "/w"],
                        ["4", "t4", "9.1", "total", "check.sh", "350", "1", "FAIL", "b@1", "/w"],
                        ["bad"], ["5", "t5", "8.2", "run", "x", "nan", "0", "PASS"]):
                fh.write("\t".join(row) + "\n")
        runs, order = load(p)
        assert order == ["9.1"], order
        s = summary(runs["9.1"], 1)
        assert "300 s" in s and "check.sh" in s and "FAIL: fmt" in s and "clippy" not in s, s
        assert "unfinished" not in listing(runs, order)
    print("check-times selftest: ok")
    return 0


def main(argv):
    path, run, top, lst = os.environ.get("VMMATE_CHECK_TIMES") or DEFAULT, None, 25, False
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--selftest":
            return selftest()
        if a == "--list":
            lst = True
        elif a in ("--run", "--top", "--file") and i + 1 < len(argv):
            v = argv[i + 1]
            i += 1
            if a == "--run":
                run = v
            elif a == "--top":
                top = int(v)
            else:
                path = v
        else:
            print(__doc__, file=sys.stderr)
            return 64
        i += 1
    runs, order = load(path)
    if not order:
        print(f"no rows in {path}")
        return 1
    if lst:
        print(listing(runs, order))
        return 0
    rid = run or order[-1]
    if rid not in runs:
        print(f"no run {rid} in {path}")
        return 1
    print(summary(runs[rid], top))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
