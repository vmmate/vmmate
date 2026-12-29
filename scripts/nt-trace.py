#!/usr/bin/env python3 -I
"""vmmate-nt's system-call tracer (crates/vmmate-nt trace.rs, docs/designs/vmmate-nt.md): dump a
trace, profile it, or diff two runs of the same program (Rust family on vs VMMATE_NT=0, the native
engine vs vmm7, before vs after a change).

  nt-trace.py dump <file.nttrace> [--tid T] [--limit N]     every call: thread, depth, time, args, result
  nt-trace.py profile <dir or files...> [--top N]           per process: calls and inclusive time per call
  nt-trace.py diff <A dir or file> <B dir or file> [--image NAME] [--context N]
                                                            per process image: call counts that differ, then
                                                            per thread (in start order) the first place where
                                                            the call/result streams diverge
  nt-trace.py yields <dir or files...> [--gap-us G]          per thread: NtYieldExecution and NtDelayExecution
                                                            by timeout, and runs of yields (Sleep(0) included)
                                                            whose gaps stay under G us (default 1000)

Turn the tracer on with VMMATE_NT_TRACE=<dir> (programs run directly with the engine's wine) or by
creating <prefix>/.vmmate-nttrace in an environment before launching. VMMATE_NT_TRACE_MB bounds
each process's file (default 256 MiB, sparse); records past it are dropped and counted.
Diffs compare names and result classes only: handles, pointers and times differ between runs.
"""
import difflib
import os
import sys
from collections import Counter, defaultdict

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ntfiles  # noqa: E402


def name(t, ident):
    return t["names"].get(ident) or f"{ident >> 12}:{ident & 0xfff:03x}"


# NT calls that return a value, not an NTSTATUS
VALUE_RESULTS = {"NtGetCurrentProcessorNumber", "NtGetTickCount"}


def result_class(n, ret):
    """NTSTATUS-shaped results as a class (success/status code); other results (handles, counts,
    pointers from NtUser*/NtGdi* calls) as 'value'."""
    r = ret & 0xffffffff
    if n in VALUE_RESULTS or n.startswith(("NtUser", "NtGdi")) and r not in (0, 1) and r < 0x80000000:
        return "value"
    if r == 0:
        return "ok"
    return f"{r:08x}" if r >= 0x80000000 or r < 0x400 or (r & 0xff000000) == 0x40000000 else "value"


def us(t, ticks):
    n, d = t["timebase"]
    return ticks * n / d / 1000.0


def cmd_dump(argv):
    path, tid, limit = argv[0], None, 10 ** 9
    it = iter(argv[1:])
    for a in it:
        if a == "--tid":
            tid = int(next(it), 0)
        elif a == "--limit":
            limit = int(next(it))
    t = ntfiles.read_trace(path)
    print(f"# pid {t['pid']} image {t['image']} threads {len(t['threads'])} dropped {t['dropped']}")
    shown = 0
    for th, recs in sorted(t["threads"].items(), key=lambda kv: kv[1][0][3] if kv[1] else 0):
        if tid is not None and th != tid:
            continue
        for kind, ident, depth, ticks, x in recs:
            if shown >= limit:
                return 0
            n = name(t, ident)
            at = us(t, ticks - t["t0"])
            pad = "  " * min(depth, 16)
            if kind == "enter":
                print(f"{th:6x} {at:12.1f} {pad}{n}({', '.join(f'{a:x}' for a in x)})")
            else:
                print(f"{th:6x} {at:12.1f} {pad}{n} -> {x:x}")
            shown += 1
    return 0


def profile(t):
    """{name: [calls, inclusive us]} from matched enter/exit records per thread."""
    out = defaultdict(lambda: [0, 0.0])
    for recs in t["threads"].values():
        stack = []
        for kind, ident, depth, ticks, _ in recs:
            if kind == "enter":
                stack.append((ident, ticks))
                out[name(t, ident)][0] += 1
            else:
                while stack:
                    i, t0 = stack.pop()
                    if i == ident:
                        out[name(t, ident)][1] += us(t, ticks - t0)
                        break
    return out


def cmd_profile(argv):
    top, paths = 30, []
    it = iter(argv)
    for a in it:
        if a == "--top":
            top = int(next(it))
        else:
            paths.append(a)
    for f in ntfiles.trace_files(paths):
        t = ntfiles.read_trace(f)
        p = profile(t)
        calls = sum(c for c, _ in p.values())
        print(f"## {t['image'] or '?'} (pid {t['pid']}): {calls:,} calls, {len(t['threads'])} threads, dropped {t['dropped']}")
        print("| system call | calls | inclusive ms | us per call |\n|---|---|---|---|")
        for n, (c, u) in sorted(p.items(), key=lambda kv: -kv[1][1])[:top]:
            print(f"| {n} | {c:,} | {u / 1000:.2f} | {u / c:.2f} |")
        print()
    return 0


def streams(t):
    """Per thread in start order: [(name, result class)] for top-level-or-nested returns, in order."""
    out = []
    for _, recs in sorted(t["threads"].items(), key=lambda kv: kv[1][0][3] if kv[1] else 0):
        out.append([(name(t, i), result_class(name(t, i), x)) for kind, i, _, _, x in recs if kind == "exit"])
    return out


def by_image(paths):
    d = defaultdict(list)
    for f in ntfiles.trace_files(paths):
        t = ntfiles.read_trace(f)
        d[t["image"].lower() or "?"].append(t)
    return d


def cmd_diff(argv):
    paths, image, ctx = [], None, 3
    it = iter(argv)
    for a in it:
        if a == "--image":
            image = next(it).lower()
        elif a == "--context":
            ctx = int(next(it))
        else:
            paths.append(a)
    if len(paths) != 2:
        sys.exit(__doc__)
    A, B = by_image([paths[0]]), by_image([paths[1]])
    differ = 0
    for img in sorted(set(A) | set(B)):
        if image and img != image:
            continue
        ta, tb = A.get(img, []), B.get(img, [])
        if not ta or not tb:
            print(f"## {img}: only in {'A' if ta else 'B'}")
            differ += 1
            continue
        # the first process of that image on each side (start order)
        a, b = ta[0], tb[0]
        ca, cb = Counter(), Counter()
        for s in streams(a):
            ca.update(n for n, _ in s)
        for s in streams(b):
            cb.update(n for n, _ in s)
        changed = sorted((n for n in set(ca) | set(cb) if ca[n] != cb[n]), key=lambda n: -abs(ca[n] - cb[n]))
        print(f"## {img}: A pid {a['pid']} {sum(ca.values()):,} calls, B pid {b['pid']} {sum(cb.values()):,} calls; "
              f"{len(changed)} calls with different counts")
        for n in changed[:25]:
            print(f"   {n}: {ca[n]:,} -> {cb[n]:,}")
        sa, sb = streams(a), streams(b)
        for i in range(max(len(sa), len(sb))):
            x = sa[i] if i < len(sa) else []
            y = sb[i] if i < len(sb) else []
            if x == y:
                continue
            differ += 1
            # the common prefix, then a bounded window after the first divergence (difflib is
            # quadratic on long streams)
            p = 0
            while p < len(x) and p < len(y) and x[p] == y[p]:
                p += 1
            m = difflib.SequenceMatcher(None, x[p:p + 2000], y[p:p + 2000], autojunk=False)
            ops = [o for o in m.get_opcodes() if o[0] != "equal"]
            print(f"   thread #{i}: {len(x):,} vs {len(y):,} returns, identical up to {p:,}; first differences:")
            for tag, i1, i2, j1, j2 in ops[:ctx]:
                fa = ", ".join(f"{n}={r}" for n, r in x[p + i1:p + i2][:6])
                fb = ", ".join(f"{n}={r}" for n, r in y[p + j1:p + j2][:6])
                print(f"     {tag} at {p + i1}/{p + j1}: A [{fa}] B [{fb}]")
            if i >= 7:
                print("   (more threads differ)")
                break
    return 1 if differ else 0


def delay_class(args):
    """NtDelayExecution's timeout class from its enter record (the tracer adds the value as the
    third word): 'alertable', 'zero', 'le1ms', 'le16ms', 'long', 'infinite' or '?'."""
    if args and args[0] & 0xff:
        return "alertable"
    if len(args) < 3:
        return "infinite" if len(args) == 2 and args[1] == 0 else "?"
    v = args[2] - (1 << 64) if args[2] >= 1 << 63 else args[2]
    if v == 0:
        return "zero"
    if v > 0:
        return "long"  # absolute time
    return "le1ms" if -v <= 10_000 else "le16ms" if -v <= 160_000 else "long"


def pct(xs, p):
    return sorted(xs)[min(len(xs) - 1, int(len(xs) * p))] if xs else 0.0


def cmd_yields(argv):
    gap, paths = 1000.0, []
    it = iter(argv)
    for a in it:
        if a == "--gap-us":
            gap = float(next(it))
        else:
            paths.append(a)
    for f in ntfiles.trace_files(paths):
        t = ntfiles.read_trace(f)
        rows = []
        for tid, recs in t["threads"].items():
            if not recs:
                continue
            life = us(t, recs[-1][3] - recs[0][3]) / 1e6 or 1e-9
            counts, runs, run, last_end, open_at = Counter(), [], None, None, None
            for kind, ident, _, ticks, x in recs:
                n = name(t, ident)
                if kind == "enter":
                    y = n == "NtYieldExecution" or (n == "NtDelayExecution" and delay_class(x) == "zero")
                    if n == "NtYieldExecution":
                        counts["yield"] += 1
                    elif n == "NtDelayExecution":
                        counts["delay_" + delay_class(x)] += 1
                    at = us(t, ticks)
                    open_at = at if y else None
                    if y:
                        if run and last_end is not None and at - last_end <= gap:
                            run[1] += 1
                        else:
                            if run:
                                runs.append(run)
                            run = [at, 1, at]
                elif kind == "exit" and open_at is not None:
                    last_end = us(t, ticks)
                    run[2] = last_end
                    open_at = None
            if run:
                runs.append(run)
            if not counts:
                continue
            lens = [(r[2] - r[0]) / 1000.0 for r in runs]
            calls = [r[1] for r in runs]
            rows.append((counts["yield"] + counts["delay_zero"], tid, life, counts, lens, calls))
        print(f"## {t['image'] or '?'} (pid {t['pid']}), runs split at gaps over {gap:.0f} us")
        print("| thread | yields/s | Sleep(0)/s | delay <=1ms /s | <=16ms /s | longer or abs /s | alertable /s | runs | run ms p50/p90/max | calls per run p50/p90 |")
        print("|---|---|---|---|---|---|---|---|---|---|")
        for _, tid, life, c, lens, calls in sorted(rows, key=lambda r: (-r[0], r[1]))[:40]:
            print(f"| {tid:x} | {c['yield'] / life:.0f} | {c['delay_zero'] / life:.0f} | {c['delay_le1ms'] / life:.0f} | "
                  f"{c['delay_le16ms'] / life:.0f} | {(c['delay_long'] + c['delay_infinite']) / life:.0f} | "
                  f"{c['delay_alertable'] / life:.0f} | {len(lens)} | "
                  f"{pct(lens, .5):.3f}/{pct(lens, .9):.3f}/{max(lens, default=0):.3f} | "
                  f"{pct(calls, .5)}/{pct(calls, .9)} |")
        print()
    return 0


def main(argv):
    if not argv:
        sys.exit(__doc__)
    cmd = {"dump": cmd_dump, "profile": cmd_profile, "diff": cmd_diff, "yields": cmd_yields}.get(argv[0])
    if not cmd:
        sys.exit(__doc__)
    return cmd(argv[1:])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
