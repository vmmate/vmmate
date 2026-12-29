#!/usr/bin/env python3
"""bench-validity.py: apply the benchmark validity checklist to a finished result.

  bench-validity.py xpanel RUNS.jsonl [...] [--max-load 4] [--min-n 3] [--ab] [--config-proven] [--runs-dir DIR]
                                     [--expect-tso hardware|rcpc|...] [--expect-page 4096|16384]
                                                      xpanel.py / tgap.py runs (xperf, tgap dirs)
  bench-validity.py games RAW.jsonl [...] [--max-load 4] [--min-n 3] [--config-proven] [--runs-dir DIR]
                                                      games-v1 / games-v2 raw records
  bench-validity.py --selftest

Read-only: it never edits a record. Prints one line per cell with VALID or VOID(<reasons>), a ratio line per comparison with
the arms' spread, then ALL VALID or NOT VALID. Exit 0 all valid, 1 not valid, 2 bad input (usage, unreadable file, bad JSON).
A cell is (bench, arm) for xpanel, (game, runtime, config) for games, where config = perfmode, vsync and display, so two
configurations of one title never share a median. The checks:
  V1 positive proof: a scored run has its result (xpanel: verdict ok and a score; games: start_ok and the benchmark result or
     an fps median, no crash, error or stale DLLs); voids are counted.
  V2 one engine: every vm run of an arm has the same emulator sha (xpanel: engine.x64_so_sha256), across all its benches;
     without --ab every vm arm must also share one sha; a vm arm on the ref1 path itself is VOID. Games: one engine per
     cell and per runtime across all titles of the input.
  V3 config proof: a vm run's modes come from its 'vmmate-x86: process config' lines (the record's x86_config, or the lines
     in <runs-dir>/<run_id>/record/engine.log, default ~/.vmmate/runs); each cell is labelled with the modes its lines
     show. A mode the arm claims (--expect-tso/--expect-page, else its env: X86_TSO none, acqrel,
     fence, rcpc or the literal hardware; PAGE_4K, where exactly 1 is 4096 and any other value 16384) must equal every
     line's value. A WoW64 i386 line ('pid N i386 tso X nzcv_carrier ...') proves the TSO only; its page reads "i386". Nothing is
     assumed: the engine's defaults (TSO auto = hardware or RCpc per thread; pages from vmmate-engine.json) depend on
     the engine and its entitlements. A run without a config line is VOID when its arm claims a mode, else labelled
     "mode unknown". --config-proven waives it and every affected cell says "config waived".
  V4 load (fails closed: a missing value is VOID): xpanel needs load_start and the in-run load_median below --max-load;
     a *-mt bench lifts its own load, so there only load_start counts. Games records carry no in-run median: load_start
     must be below --max-load and load_end below 2 x --max-load (the game's own threads lift the end value); a
     load_override record is VOID.
  V5 thermal (games, fails closed): clocks.samples must exist and heavy thermal pressure (level >= 2) must stay at or under
     10 % of them.
  V6 n: at least --min-n clean runs per cell.
  V7 noise: a ratio counts as a difference only when it lies outside both cells' (max-min)/median spread. Ratio lines
     name both cells' mode labels and say MODES DIFFER when two vm cells' labels differ.
"""
import json
import os
import re
import statistics
import sys

REF1_APP = "wine-arm64x-wow-ref1/Wine.app"
CONFIG_LINE = b"vmmate-x86: process config"
TSO_WORDS = ("none", "acqrel", "fence", "rcpc")
CONFIG_RE = re.compile(r"tso (\w+) \(asked .*?\) page size (\d+)")
I386_RE = re.compile(r"i386 tso (\w+) nzcv_carrier")


class BadInput(Exception):
    pass


def load(paths):
    rows = []
    for p in paths:
        try:
            with open(p) as f:
                for n, x in enumerate(f, 1):
                    if x.strip():
                        rows.append(json.loads(x))
        except (OSError, ValueError) as e:
            raise BadInput(f"{p}: {e}") from e
    if not rows:
        raise BadInput("no records in " + ", ".join(paths))
    return rows


def spread(xs):
    m = statistics.median(xs)
    return (max(xs) - min(xs)) / m if len(xs) > 1 and m else 0.0


def config_values(r, runs_dir):
    """[(tso, page), ...] from every process config line of the run (the record's x86_config keys, else its run's
    engine.log); [] when there is none. A WoW64 i386 line carries no page size, so its page is None."""
    lines = [str(k) for k in (r.get("x86_config") or {})]
    rid = r.get("run_id")
    if not lines and rid:
        try:
            with open(os.path.join(runs_dir, str(rid), "record", "engine.log"), "rb") as f:
                lines = [x.decode("utf-8", "replace") for x in f if CONFIG_LINE in x]
        except OSError:
            pass
    vals = []
    for x in lines:
        m = CONFIG_RE.search(x)
        if m:
            vals.append((m.group(1).lower(), int(m.group(2))))
        elif m := I386_RE.search(x):
            vals.append((m.group(1).lower(), None))
    return vals


def claimed(r, expect_tso=None, expect_page=None):
    """(tso, page) the arm claims, None where it claims nothing: --expect-* first, else its env.
    X86_TSO none/acqrel/fence/rcpc are claims; the engine treats every other value (auto, 1, on,
    unset) as a Hardware ask that may still run RCpc per thread, so only the literal word hardware claims Hardware.
    PAGE_4K is 4 KiB only when it is exactly 1."""
    env = r.get("env") or {}
    t = env.get("VMMATE_X86_TSO")
    tso = expect_tso or (t if t in TSO_WORDS else "hardware" if t == "hardware" else None)
    p4k = env.get("VMMATE_PAGE_4K")
    page = int(expect_page) if expect_page else None if p4k is None else 4096 if str(p4k) == "1" else 16384
    return tso, page


def config_check(r, runs_dir, expect):
    """(void reason or None, mode label) from the run's process config lines against what its arm claims."""
    vals = config_values(r, runs_dir)
    want = claimed(r, *expect)
    if not vals:
        if want == (None, None):
            return None, "mode unknown (no process config line)"
        return f"TSO/page unproven (no process config line; arm claims tso {want[0]} page {want[1]})", None
    pages = sorted({v[1] for v in vals if v[1]}) + ["i386"] * any(v[1] is None for v in vals)
    label = f"tso {'|'.join(sorted({v[0] for v in vals}))} page {'|'.join(map(str, pages))}"
    bad = sorted({v for v in vals if (want[0] and v[0] != want[0]) or (want[1] and v[1] and v[1] != want[1])}, key=str)
    return (f"config {bad} != claimed tso {want[0]} page {want[1]}" if bad else None), label


def ratios(med, cells_of, mode):
    out = []
    for group, cells in cells_of.items():
        for a in cells:
            for b in cells:
                if a < b:
                    (ma, sa), (mb, sb) = med[a], med[b]
                    if mb:
                        tol = max(sa, sb)
                        sig = "outside noise" if abs(ma / mb - 1) > tol else "WITHIN NOISE"
                        la, lb = mode.get(a), mode.get(b)
                        modes = f" [modes {la or '-'} / {lb or '-'}" + ("; MODES DIFFER]" if la and lb and la != lb else "]")
                        out.append(f"{group:10} {'/'.join(map(str, a[1:]))} / {'/'.join(map(str, b[1:]))} = {ma / mb:.3f} "
                                   f"(spread +-{tol:.3f}: {sig}){modes}")
    return out


def judge_xpanel(rows, max_load=4.0, min_n=3, ab=False, waive=False, runs_dir=None, expect=(None, None)):
    runs_dir = runs_dir or os.path.expanduser("~/.vmmate/runs")
    cells, out, ok_all, med, mode = {}, [], True, {}, {}
    for r in rows:
        cells.setdefault((r["bench"], r["arm"]), []).append(r)
    arm_shas = {}
    for r in rows:
        if r.get("rt") == "vm" and r.get("verdict") == "ok" and not r.get("warm"):
            e = r.get("engine")
            arm_shas.setdefault(r["arm"], set()).add(e.get("x64_so_sha256") if isinstance(e, dict) else e)
    for (bench, arm), rs in sorted(cells.items()):
        why, notes = [], []
        scored = [r for r in rs if not r.get("warm")]
        good = [r for r in scored if r.get("verdict") == "ok" and r.get("score") is not None]
        if len(scored) > len(good):
            why.append(f"{len(scored) - len(good)} void")
        vm = [r for r in good if r.get("rt") == "vm"]
        if vm and len(arm_shas.get(arm, ())) > 1:
            why.append(f"arm {arm} on several engines {sorted(map(str, arm_shas[arm]))}")
        if any(isinstance(r.get("engine"), dict) and str(r["engine"].get("app", "")).rstrip("/").endswith(REF1_APP) for r in vm):
            why.append("vm arm on the ref1 path itself (swapped in place)")
        if vm:
            if waive:
                notes.append("config waived (--config-proven)")
            else:
                checks = [config_check(r, runs_dir, expect) for r in vm]
                why += sorted({w for w, _ in checks if w})
                notes += sorted({lab for _, lab in checks if lab})
        if vm:
            mode[(bench, arm)] = "; ".join(notes)
        bad_load = []
        for r in good:
            ls, lm = r.get("load_start"), r.get("load_median")
            if ls is None or (not bench.endswith("-mt") and lm is None):
                bad_load.append(r)
            elif ls >= max_load or (not bench.endswith("-mt") and lm >= max_load):
                bad_load.append(r)
        if bad_load:
            why.append(f"{len(bad_load)} run(s) with load >= {max_load} or no in-run load sample")
        xs = [r["score"] for r in good if r not in bad_load]
        if len(xs) < min_n:
            why.append(f"n={len(xs)} < {min_n} clean")
        if xs:
            med[(bench, arm)] = (statistics.median(xs), spread(xs))
        ok_all &= not why
        m = med.get((bench, arm))
        out.append(f"{bench:10} {arm:8} n={len(xs):<2} median {m and m[0]} spread {round(m[1], 3) if m else 0}  "
                   + ("VALID" if not why else "VOID(" + "; ".join(why) + ")") + ("".join(f" [{n}]" for n in notes)))
    all_vm = set().union(*arm_shas.values()) if arm_shas else set()
    if not ab and len(all_vm) > 1:
        out.append(f"VOID: vm arms ran on {len(all_vm)} engines without --ab: {sorted(map(str, all_vm))}")
        ok_all = False
    by_bench = {}
    for k in med:
        by_bench.setdefault(k[0], []).append(k)
    return ok_all, out + ratios(med, by_bench, mode)


def games_config(r):
    return f"{r.get('perfmode') or 'perfmode=off'},vsync={r.get('vsync')},{(r.get('launch_opts') or {}).get('display') or '-'}"


def judge_games(rows, max_load=4.0, min_n=3, waive=False, runs_dir=None, expect=(None, None)):
    runs_dir = runs_dir or os.path.expanduser("~/.vmmate/runs")
    cells, out, ok_all, med, seen, rt_shas = {}, [], True, {}, set(), {}
    for r in rows:
        k = r.get("run_id") or (r.get("tag"), r.get("runtime"))
        if k in seen:
            continue
        seen.add(k)
        cells.setdefault((str(r.get("game")), str(r.get("runtime")), games_config(r)), []).append(r)
    for key, rs in sorted(cells.items()):
        why, notes, good = [], [], []
        for r in rs:
            f = (r.get("bench_result") or {}).get("unigine_fps") or (r.get("fps") or {}).get("median")
            bad = []
            if not (r.get("start_ok") and f) or r.get("crash") or r.get("error") or r.get("stale_dlls"):
                bad.append("no valid result")
            ls, le = r.get("load_start"), r.get("load_end")
            if ls is None or le is None or ls >= max_load or le >= 2 * max_load or r.get("load_override"):
                bad.append("load")
            c = r.get("clocks") or {}
            if not c.get("samples"):
                bad.append("no thermal record")
            elif c.get("thermal_heavy_s", 0) > 0.1 * c["samples"]:
                bad.append("thermal heavy")
            if r.get("runtime") == "vmmate" and not waive:
                w, lab = config_check(r, runs_dir, expect)
                if w:
                    bad.append(w)
                if lab and lab not in notes:
                    notes.append(lab)
            if bad:
                why.append("/".join(bad))
            else:
                good.append(r)
        if waive and any(r.get("runtime") == "vmmate" for r in rs):
            notes.append("config waived (--config-proven)")
        shas = {r.get("engine") for r in good}
        if len(shas) > 1:
            why.append(f"engines mixed {sorted(map(str, shas))}")
        rt_shas.setdefault(key[1], set()).update(shas)
        src = sorted({str(r.get("fps_used")) for r in good})
        xs = [(r.get("bench_result") or {}).get("unigine_fps") or r["fps"]["median"] for r in good]
        if len(xs) < min_n:
            why.append(f"n={len(xs)} < {min_n} clean")
        if xs:
            med[key] = (statistics.median(xs), spread(xs), src, "; ".join(notes) or "-")
        counts = {w: why.count(w) for w in why}
        ok_all &= not why
        m = med.get(key)
        out.append(f"{key[0]:18} {key[1]:9} [{key[2]}] n={len(xs):<2} fps {m and m[0]} src {src} "
                   + ("VALID" if not why else "VOID(" + "; ".join(f"{k} x{v}" for k, v in counts.items()) + ")")
                   + ("".join(f" [{n}]" for n in notes)))
    for rt, shas in sorted(rt_shas.items()):
        if len(shas) > 1:
            out.append(f"VOID: {rt} ran on {len(shas)} engines across titles: {sorted(map(str, shas))}")
            ok_all = False
    for vk in [k for k in med if k[1] == "vmmate"]:
        for ck in [k for k in med if k[1] == "crossover" and k[0] == vk[0]]:
            (a, sa, xa, la), (b, sb, xb, _) = med[vk], med[ck]
            note = "" if xa == xb else f"; DIFFERENT FPS SOURCES {xa} vs {xb}"
            out.append(f"{vk[0]:18} vm[{vk[2]}]/cx[{ck[2]}] = {a / b:.3f} (spread +-{max(sa, sb):.3f}){note} [vm mode {la}]")
    return ok_all, out


def selftest():
    import tempfile
    hw = "tso Hardware (asked Hardware, VMMATE_X86_TSO auto) page size 4096 (VMMATE_PAGE_4K 1) thread_set_x86_64_compat present"
    base = {"rt": "vm", "arch": "x64", "verdict": "ok", "warm": False, "x86_config": {hw: 1}}
    rows = [dict(base, bench="x264-t1", arm="a", score=10 + i, load_start=2, load_median=2, engine={"x64_so_sha256": "s1"})
            for i in range(3)]
    ok, out = judge_xpanel(rows)
    assert ok and "[tso hardware page 4096]" in out[0], out
    ok, out = judge_xpanel([dict(r, engine={"x64_so_sha256": "s1", "app": "/h/.vmmate/engines/" + REF1_APP}) for r in rows])
    assert not ok and "ref1 path" in out[0], out
    ok, out = judge_xpanel(rows[:2] + [dict(rows[2], engine={"x64_so_sha256": "s2"})])
    assert not ok and "several engines" in out[0], out
    mixed = rows + [dict(r, bench="octane", engine={"x64_so_sha256": "s2"}) for r in rows]
    ok, out = judge_xpanel(mixed, ab=True)
    assert not ok and all("several engines" in x for x in out[:2]), out
    ok, out = judge_xpanel(rows[:2] + [dict(rows[2], load_median=9)])
    assert not ok and "load" in out[0], out
    ok, out = judge_xpanel(rows[:2] + [dict(rows[2], load_median=None)])
    assert not ok and "no in-run load" in out[0], out
    ok, out = judge_xpanel([dict(r, load_median=None, bench="7z-mt") for r in rows])
    assert ok, out
    noc = [dict(r, x86_config=None) for r in rows]
    with tempfile.TemporaryDirectory() as d:
        ok, out = judge_xpanel(noc, runs_dir=d)
        assert ok and "mode unknown" in out[0], out
        for t in ("auto", "1", "on", "Rcpc"):
            ok, out = judge_xpanel([dict(r, env={"VMMATE_X86_TSO": t}) for r in noc], runs_dir=d)
            assert ok and "mode unknown" in out[0], (t, out)
        ok, out = judge_xpanel([dict(r, env={"VMMATE_X86_TSO": "hardware"}) for r in noc], runs_dir=d)
        assert not ok and "unproven" in out[0], out
        ok, out = judge_xpanel(noc, runs_dir=d, expect=(None, "4096"))
        assert not ok and "unproven" in out[0], out
        ok, out = judge_xpanel(noc, waive=True, runs_dir=d)
        assert ok and "config waived" in out[0], out
        os.makedirs(os.path.join(d, "r1", "record"))
        with open(os.path.join(d, "r1", "record", "engine.log"), "wb") as f:
            f.write(CONFIG_LINE + b": pid 1 " + hw.encode() + b"\n")
        ok, out = judge_xpanel([dict(r, run_id="r1") for r in noc], runs_dir=d)
        assert ok, out
        ok, out = judge_xpanel([dict(r, run_id="r1", env={"VMMATE_X86_TSO": "rcpc"}) for r in noc], runs_dir=d)
        assert not ok and "!= claimed tso rcpc" in out[0], out
        ok, out = judge_xpanel([dict(r, run_id="r1", env={"VMMATE_PAGE_4K": "0"}) for r in noc], runs_dir=d)
        assert not ok and "page 16384" in out[0], out
        rc = hw.replace("tso Hardware", "tso Rcpc").replace("page size 4096", "page size 16384")
        ok, out = judge_xpanel([dict(r, x86_config={rc: 1}, env={"VMMATE_X86_TSO": "rcpc", "VMMATE_PAGE_4K": "0"}) for r in rows])
        assert ok, out
        ok, out = judge_xpanel([dict(r, x86_config={hw: 1, rc: 1}) for r in rows])
        assert ok and "[tso hardware|rcpc page 4096|16384]" in out[0], out
        ok, out = judge_xpanel([dict(r, x86_config={hw: 1, rc: 1}) for r in rows], expect=("hardware", None))
        assert not ok and "rcpc" in out[0], out
        ok, out = judge_xpanel([dict(r, x86_config={hw: 1}, env={"VMMATE_PAGE_4K": "1"}) for r in rows])
        assert ok, out
        ok, out = judge_xpanel([dict(r, x86_config={hw: 1}, env={"VMMATE_PAGE_4K": "yes"}) for r in rows])
        assert not ok and "page 16384" in out[0], out
        ok, out = judge_xpanel([dict(r, x86_config={rc: 1}) for r in rows], expect=("rcpc", "16384"))
        assert ok, out
        i3 = "vmmate-x86: process config: pid 2 i386 tso Hardware nzcv_carrier off (VMMATE_X86_NZCV_CARRIER unset, FlagM yes)"
        ok, out = judge_xpanel([dict(r, x86_config={i3: 1}) for r in rows], expect=(None, "4096"))
        assert ok and "[tso hardware page i386]" in out[0], out
        ok, out = judge_xpanel([dict(r, x86_config={i3: 1}) for r in rows], expect=("rcpc", None))
        assert not ok and "claimed tso rcpc" in out[0], out
        ok, out = judge_xpanel(rows + [dict(r, arm="b") for r in rows])
        assert ok and "[modes tso hardware page 4096 / tso hardware page 4096]" in out[-1], out
        ok, out = judge_xpanel(rows + [dict(r, arm="b", x86_config={rc: 1}) for r in rows])
        assert ok and "MODES DIFFER" in out[-1], out
        ok, out = judge_xpanel(rows + [dict(r, arm="cx", rt="cx") for r in rows])
        assert ok and "[modes tso hardware page 4096 / -]" in out[-1], out
        g = {"game": "v", "runtime": "vmmate", "start_ok": True, "fps": {"median": 60}, "load_start": 1, "load_end": 1,
             "engine": "e1", "fps_used": "frame_stats", "clocks": {"samples": 100, "thermal_heavy_s": 0}, "run_id": "r1",
             "perfmode": "perfmode=off", "vsync": "off"}
        g["x86_config"] = {hw: 1}
        ok, out = judge_games([dict(g, tag=i, run_id=None) for i in range(3)], runs_dir=d)
        assert ok, out
        ok, out = judge_games([dict(g, tag=i, run_id=None, x86_config={"x": 1}) for i in range(3)], runs_dir=d)
        assert ok and "mode unknown" in out[0], out
        ok, out = judge_games([dict(g, tag=i, run_id=None, x86_config={"x": 1}, env={"VMMATE_PAGE_4K": "0"})
                               for i in range(3)], runs_dir=d)
        assert not ok and "unproven" in out[0], out
        ok, out = judge_games([dict(g, tag=i, run_id=None) for i in range(3)]
                              + [dict(g, tag=9 + i, run_id=None, game="w", engine="e2") for i in range(3)], runs_dir=d)
        assert not ok and any("vmmate ran on 2 engines across titles" in x for x in out), out
        ok, out = judge_games([dict(g, tag=i, run_id=None, clocks={"samples": 100, "thermal_heavy_s": 50}, x86_config={hw: 1})
                               for i in range(3)], runs_dir=d)
        assert not ok and "thermal heavy" in out[0], out
        ok, out = judge_games([dict(g, tag=i, run_id=None, clocks={}, x86_config={hw: 1}) for i in range(3)], runs_dir=d)
        assert not ok and "no thermal record" in out[0], out
        ok, out = judge_games([dict(g, tag=i, run_id=None, load_end=None, x86_config={hw: 1}) for i in range(3)], runs_dir=d)
        assert not ok and "load" in out[0], out
        ok, out = judge_games([dict(g, tag=i, run_id=None, x86_config=None) for i in range(3)], runs_dir=d,
                              expect=("rcpc", None))
        assert not ok and "unproven" in out[0], out
        two = [dict(g, tag=i, run_id=None, x86_config={hw: 1}) for i in range(3)]
        two += [dict(g, tag=10 + i, run_id=None, x86_config={hw: 1}, perfmode="perfmode=spatial scale=67",
                     fps={"median": 120}) for i in range(3)]
        two += [dict(g, tag=20 + i, run_id=None, runtime="crossover", fps={"median": 60}) for i in range(3)]
        ok, out = judge_games(two, runs_dir=d)
        assert ok and sum(1 for x in out if "/cx[" in x) == 2, out
        assert any("vm[perfmode=off" in x and "/cx[perfmode=off" in x and "= 1.000" in x for x in out), out
        assert all("[vm mode tso hardware page 4096]" in x for x in out if "/cx[" in x), out
    try:
        load(["/nonexistent/x.jsonl"])
        raise AssertionError("bad input not raised")
    except BadInput:
        pass
    print("bench-validity selftest ok")


def main(argv):
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 2
    if argv[0] == "--selftest":
        selftest()
        return 0
    mode, rest = argv[0], argv[1:]
    if mode not in ("xpanel", "games"):
        raise BadInput(f"unknown mode {mode!r} (xpanel | games | --selftest)")
    opts = {"--max-load": 4.0, "--min-n": 3.0}
    paths, ab, waive, runs_dir, expect = [], False, False, None, [None, None]
    i = 0
    while i < len(rest):
        a = rest[i]
        if a in opts or a in ("--runs-dir", "--expect-tso", "--expect-page"):
            if i + 1 >= len(rest):
                raise BadInput(f"{a} needs a value")
            if a == "--runs-dir":
                runs_dir = rest[i + 1]
            elif a == "--expect-tso":
                if rest[i + 1] not in TSO_WORDS + ("hardware",):
                    raise BadInput(f"--expect-tso: {rest[i + 1]!r} is not one of {', '.join(TSO_WORDS + ('hardware',))}")
                expect[0] = rest[i + 1]
            elif a == "--expect-page":
                if rest[i + 1] not in ("4096", "16384"):
                    raise BadInput(f"--expect-page: {rest[i + 1]!r} is not 4096 or 16384")
                expect[1] = rest[i + 1]
            else:
                try:
                    opts[a] = float(rest[i + 1])
                except ValueError as e:
                    raise BadInput(f"{a}: {rest[i + 1]!r} is not a number") from e
            i += 2
            continue
        if a == "--ab":
            ab = True
        elif a == "--config-proven":
            waive = True
        elif a.startswith("--"):
            raise BadInput(f"unknown option {a}")
        else:
            paths.append(a)
        i += 1
    if not paths:
        raise BadInput("no input files")
    rows = load(paths)
    try:
        if mode == "xpanel":
            ok, out = judge_xpanel(rows, opts["--max-load"], int(opts["--min-n"]), ab, waive, runs_dir, tuple(expect))
        else:
            ok, out = judge_games(rows, opts["--max-load"], int(opts["--min-n"]), waive, runs_dir, tuple(expect))
    except (KeyError, TypeError) as e:
        raise BadInput(f"record without a field this mode needs ({mode}): {e!r}") from e
    print("\n".join(out))
    print("ALL VALID" if ok else "NOT VALID")
    return 0 if ok else 1


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except BadInput as e:
        print(f"bench-validity: bad input: {e}", file=sys.stderr)
        sys.exit(2)
