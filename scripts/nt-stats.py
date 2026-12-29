#!/usr/bin/env python3 -I
"""vmmate-nt's per-call counters (crates/vmmate-nt stats.rs, docs/designs/vmmate-nt.md), summed and
reported by system call and by kernel family (docs/designs/own-runtime.md section 2, the split of
docs/perf/tools/kernel-census.py).

  nt-stats.py [--by process|total] [--top N] [--json OUT] <dir or .ntstats file> ...

Turn the counters on with VMMATE_NT_STATS=<dir> (+ VMMATE_NT_COUNT=1 to count every call, not only
the ones Rust serves) for programs run directly with the engine's wine, or by creating
<prefix>/.vmmate-ntstats (+ an empty file count-all in it) in an environment before launching:
every process of that environment then writes <pid>-<start>.ntstats there.

Columns: calls (every dispatch; needs count-all), rust (served by Rust), fallback (reached a Rust
entry and went to Wine: unsupported argument shape or VMMATE_NT_FALLBACK), vdiff (verify-mode
differences; must be 0), route (wine / rust / rust/fallback / rust/verify).
"""
import importlib.util
import json
import os
import sys
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import ntfiles  # noqa: E402


def census_module():
    p = os.path.join(os.path.dirname(HERE), "docs", "perf", "tools", "kernel-census.py")
    spec = importlib.util.spec_from_file_location("kernel_census", p)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def load(paths):
    recs = []
    for f in ntfiles.stats_files(paths):
        try:
            recs.append(ntfiles.read_stats(f))
        except (OSError, ValueError) as e:
            print(f"skipped {f}: {e}", file=sys.stderr)
    return recs


def summarise(recs):
    """{name: [calls, rust, fallback, vdiff]} and {name: route} over the records."""
    by, routes = defaultdict(lambda: [0, 0, 0, 0]), {}
    for r in recs:
        for i, c in r["counts"].items():
            n = ntfiles.name_of(r, i)
            for k in range(4):
                by[n][k] += c[k]
        for i, rt in r["routes"].items():
            routes[ntfiles.name_of(r, i)] = ntfiles.ROUTES.get(rt, str(rt))
    return dict(by), routes


def families(by):
    kc = census_module()
    fam = defaultdict(lambda: [0, 0, 0, 0])
    for n, c in by.items():
        f = kc.sys_family(n)
        for k in range(4):
            fam[f][k] += c[k]
    order = {f: i for i, f in enumerate(kc.FAMILY_ORDER)}
    return sorted(fam.items(), key=lambda kv: (-kv[1][0], order.get(kv[0], 99)))


def table(by, routes, top):
    total = sum(c[0] for c in by.values()) or 1
    rows = sorted(by.items(), key=lambda kv: (-kv[1][0], -kv[1][1], kv[0]))[:top]
    out = [f"| system call | calls | share | rust | fallback | vdiff | route |", "|---|---|---|---|---|---|---|"]
    for n, c in rows:
        out.append(f"| {n} | {c[0]:,} | {100 * c[0] / total:.1f} % | {c[1]:,} | {c[2]:,} | {c[3]:,} | {routes.get(n, 'wine')} |")
    return out


def main(argv):
    by_mode, top, js, paths = "total", 40, None, []
    it = iter(argv)
    for a in it:
        if a == "--by":
            by_mode = next(it)
        elif a == "--top":
            top = int(next(it))
        elif a == "--json":
            js = next(it)
        elif a.startswith("-"):
            sys.exit(__doc__)
        else:
            paths.append(a)
    if not paths:
        sys.exit(__doc__)
    recs = load(paths)
    if not recs:
        sys.exit("no .ntstats files")
    groups = defaultdict(list)
    for r in recs:
        groups[f"{r['image'] or '?'} (pid {r['pid']})" if by_mode == "process" else "all processes"].append(r)
    report = {}
    for g, rs in sorted(groups.items()):
        by, routes = summarise(rs)
        counted = any(r["count_all"] for r in rs)
        total = sum(c[0] for c in by.values())
        print(f"## {g}: {len(rs)} process(es), {total:,} calls counted"
              + ("" if counted else " (count-all off: only Rust-served calls are counted)"))
        fam = families(by)
        print("\n| family | calls | share | rust | fallback | vdiff |\n|---|---|---|---|---|---|")
        for f, c in fam:
            print(f"| {f} | {c[0]:,} | {100 * c[0] / (total or 1):.1f} % | {c[1]:,} | {c[2]:,} | {c[3]:,} |")
        print()
        print("\n".join(table(by, routes, top)))
        print()
        report[g] = {"processes": len(rs), "count_all": counted, "sys": {n: c for n, c in by.items()},
                     "routes": routes, "families": {f: c for f, c in fam}}
    if js:
        json.dump(report, open(js, "w"), indent=1)
    vd = sum(c[3] for g in report.values() for c in g["sys"].values())
    if vd:
        print(f"verify differences: {vd}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
