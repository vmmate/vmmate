#!/usr/bin/env python3 -I
"""scorecard: one card per tested game and runtime, the public games list and its internal twin.

The v1 plan's scorecard (decided 2026-11-05: FPS is not the only metric): each tested game gets one card, and the
public list shows the same card. A card holds, per runtime: a label in plain words (LABELS), Steam's and the game's
own failure stage apart (FAILURE_WORDS), median FPS, the slowest second, and for the first run (a fresh environment)
and the cached run (`series --same-env`: the same environment launched again, caches and compiled shaders kept) the
time to the first frame, hitches per minute and the longest hitch. Hitches are vmmate-only (vmmate's Direct3D counts
them; CrossOver has no such source). CrossOver's card sits beside vmmate's where CrossOver was run.

Slowest second (`fps_slowest_second`, the harness's `low1`): the 1st percentile of the one-per-second FPS readings
over the measured scene, roughly the slowest second of the scene. It is not a percentile of frame times, so no public
text names it after one (v1 plan T6, decision R3; check_words refuses such a file).

Sources (the working tree, as `games-v1.py report` leaves them):
  tests/compat/games-v1.json, games-top.json, games-v2.json   manifests (names, settings, licence, variants)
  docs/compat/games-v1/*.json, games-v1-internal/*.json        games-v1 reports (games-top titles included): per
                                                               title, the newest report holding it wins
  docs/compat/games-v1/grades.json                             manual grades (override the automatic status)
  docs/compat/games-v2/*.json                                  games-v2 results (FPS and failures only)
Publishing: a title is public only when scripts/build-compatdb.py's publishable() clears its manifest entry
(`licence.publish == "yes"`; variants inherit their base title's licence); every other title goes to the internal
list.

Usage:
  scorecard.py              write docs/compat/games-list.json/.md and games-list-internal.json/.md
  scorecard.py --check      exit 1 when the written files differ from what the sources give
  scorecard.py --dry-run    print the cards per label, write nothing
  scorecard.py --selftest   the label table, the card rules and the wording check on fixture records
`games-v1.py list` calls write_lists().
"""
import ast
import importlib.util
import json
import os
import re
import statistics
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
DOCS = os.path.join(ROOT, "docs", "compat")
MANIFESTS = (("games-v1", "tests/compat/games-v1.json"), ("games-top", "tests/compat/games-top.json"),
             ("games-v2", "tests/compat/games-v2.json"))
V1_DIRS = ("docs/compat/games-v1-internal", "docs/compat/games-v1")
V2_DIR = "docs/compat/games-v2"
V2_CMP_DIR = "docs/compat/games-v2-compared"  # the same runs with CrossOver's results; not published
GRADES = "docs/compat/games-v1/grades.json"
SCHEMA = 1
RUNTIMES = ("vmmate", "crossover")

_spec = importlib.util.spec_from_file_location("build_compatdb", os.path.join(HERE, "build-compatdb.py"))
build_compatdb = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(build_compatdb)

# card label key -> the words the public list shows
LABELS = {"runs": "Runs", "runs_with_gaps": "Runs with gaps", "fails": "Doesn't run yet",
          "not_tested": "Not tested", "steam_only": "Not tested: Steam failed before the game started",
          "test_only": "Not tested: the test did not finish",
          "not_known": "Not known"}
# the harness's failure labels (games-v1.py FAILURES, one per record) -> plain words
FAILURE_WORDS = {
    "steam_start": "Steam did not start",
    "steam_logon": "Steam did not sign in",
    "no_game_process": "the game's process never appeared after Steam launched it",
    "game_exited": "the game closed by itself",
    "crash": "the game crashed",
    "memory_guard": "the test stopped the game for using too much memory",
    "overlay_loaded": "Steam's overlay loaded, which the test does not allow",
    "overlay_unproven": "the test could not prove that Steam's overlay was off",
    "start": "the game did not start",
    "error": "the test itself failed",
}
STEAM_FAILURES = ("steam_start", "steam_logon")
# failures that say nothing about the game: Steam's own, the test's own error, and the test's Steam-overlay rule
# (games-v1.py treats an error record as infrastructure); a title that failed only on these is not tested
NOT_TESTED_FAILURES = STEAM_FAILURES + ("overlay_loaded", "overlay_unproven", "error")
# public text never names the slowest second after a frame-time percentile
BANNED = re.compile(r"1\s*(?:%|percent|per\s*cent)[\s-]*low", re.IGNORECASE)
SLOWEST_DEF = ("the 1st percentile of the one-per-second FPS readings over the measured scene (roughly its "
               "slowest second; not a percentile of frame times)")


def load_json(rel):
    with open(os.path.join(ROOT, rel), encoding="utf-8") as f:
        return json.load(f)


def manifests():
    """{id: game} over every manifest (the first manifest naming an id wins); a variant_of entry inherits its base
    entry as games-v1.py manifest() does; suite names the manifest, licences holds the (inherited) licence of every
    manifest that names the id, so publishing needs all of them to say yes."""
    out = {}
    for suite, rel in MANIFESTS:
        if not os.path.isfile(os.path.join(ROOT, rel)):
            continue
        raw = {g["id"]: g for g in load_json(rel)["games"]}
        for gid, g in raw.items():
            if g.get("variant_of") in raw:
                base = dict(raw[g["variant_of"]])
                base.pop("skip", None)
                base.update(g)
                g = base
            if gid in out:
                out[gid]["licences"].append(g.get("licence"))
                continue
            out[gid] = dict(g, suite=suite, licences=[g.get("licence")])
    return out


def public(g):
    """build-compatdb.py publishable() over every manifest record of the title."""
    return build_compatdb.publishable(*({"licence": x} for x in g.get("licences") or [g.get("licence")]))


def num(x):
    return x if isinstance(x, (int, float)) and not isinstance(x, bool) else None


def median(xs):
    xs = [x for x in map(num, xs) if x is not None]
    return round(statistics.median(xs), 1) if xs else None


def longest_hitch(run):
    """The longest frame time (ms) once frames flow: the largest per-second frame_ms_max over the samples that carry
    vmmate's hitch counters, the first such second left out (it spans the load before the first frame). None when
    the run has no hitch counters (CrossOver, or nothing presented through vmmate's Direct3D)."""
    rows = [r["fs"] for r in run.get("samples") or [] if isinstance(r.get("fs"), dict) and r["fs"].get("hitches")]
    ms = [x for x in (num(fs.get("max")) for fs in rows[1:]) if x is not None]
    return round(max(ms), 1) if ms else None


def run_card(runs):
    """The first-run or cached-run part of a card from that kind's records; None when there is none."""
    if not runs:
        return None
    started = [r for r in runs if r.get("start_ok")]
    hs = [r["hitches"] for r in started if isinstance(r.get("hitches"), dict)]
    lh = [x for x in (longest_hitch(r) for r in started) if x is not None]
    return {"runs": len(runs), "first_frame_s": median(r.get("first_present_s") for r in started),
            "hitches_per_min": median(h.get("per_min") for h in hs), "longest_hitch_ms": max(lh) if lh else None}


def clean(runs):
    return [r for r in runs if not r.get("noisy") and not r.get("error")]


def top(counts, keys):
    """The most frequent of keys in counts (a tie goes to the first in keys); None when none occurs."""
    have = [k for k in keys if counts.get(k)]
    return max(have, key=lambda k: (counts[k], -have.index(k))) if have else None


def works(s, g):
    """games-v1.py works() without a grade: a completed run, and frames where the scene has a frame rate."""
    if not s or not s.get("completed"):
        return False
    if g.get("fps_meaningful", True):
        return bool((s.get("fps") or {}).get("median") and s["fps"]["median"] >= 1)
    return True


def game_failures(fails):
    return tuple(k for k in fails if k not in NOT_TESTED_FAILURES)


def classify(s, grade, g):
    """(status line, LABELS key): games-v1.py status_of() plus the failure labels. A grade decides by its first word
    (runs, fails, not known, anything else not tested); a title whose runs failed only in Steam or in the test is not tested."""
    if grade and grade.startswith("not known"):
        return grade, "not_known"
    if grade:
        return grade, "runs" if grade.startswith("runs") else "fails" if grade.startswith("fails") else "not_tested"
    if not s:
        return "not tested", "not_tested"
    if s.get("completed"):
        return ("runs", "runs") if works(s, g) else ("fails (no frames)", "fails")
    fails = s.get("failures") or {}
    game = top(fails, game_failures(fails))
    if game:
        return f"fails ({FAILURE_WORDS.get(game, 'the game did not start')})", "fails"
    if fails:
        if any(k in STEAM_FAILURES for k in fails):
            return "not tested (" + FAILURE_WORDS[top(fails, STEAM_FAILURES)] + ")", "steam_only"
        return "not tested (" + FAILURE_WORDS[top(fails, NOT_TESTED_FAILURES)] + ")", "test_only"
    if s.get("started"):
        return "fails (crashes in play)", "fails"
    return "fails (no window)", "fails"


def card(s, runs, grade, gaps, g, source=None):
    """One runtime's card. s: the title's report summary (None: not tested), runs: its run records."""
    st, key = classify(s, grade, g)
    if key == "runs" and gaps:
        key = "runs_with_gaps"
    fails = (s or {}).get("failures") or {}
    sf = top(fails, STEAM_FAILURES)
    gf = top(fails, game_failures(fails))
    why = re.match(r"fails \((.*)\)$", st)
    first = [r for r in clean(runs) if not r.get("env_launch")]
    cached = [r for r in clean(runs) if r.get("env_launch")]
    fps = (s or {}).get("fps") or {}
    ungated = [r for r in first + cached if r.get("load_gate") == "none"]
    return {
        "label": LABELS[key], "status": st, "gaps": gaps,
        "failures": dict(sorted(fails.items())),
        "steam_failure": FAILURE_WORDS.get(sf) if sf else None,
        "game_failure": FAILURE_WORDS.get(gf) if gf else (why.group(1) if why else None),
        "fps_median": fps.get("median"), "fps_slowest_second": fps.get("low1"),
        "fps_ungated": True if ungated else None,
        "load_median": median(r.get("load_start") for r in ungated) if ungated else None,
        "first_run": run_card(first), "cached_run": run_card(cached),
        "tested": (s or {}).get("stamp"), "engine": (s or {}).get("engine_name"),
        "engine_build": (s or {}).get("engine"), "source": source,
    }


def v1_reports():
    """({runtime: {(gid, restricted): (summary, runs, file, generated)}}, vmmate stability per (gid, restricted)):
    per title the newest report holding it (ordered by its generated time, then name), public and restricted
    reports apart, so the public list only ever names public reports."""
    reps = []
    for d in V1_DIRS:
        p = os.path.join(ROOT, d)
        if not os.path.isdir(p):
            continue
        for f in os.listdir(p):
            if f.endswith(".json") and f != "grades.json":
                j = load_json(os.path.join(d, f))
                if j.get("runtime") in RUNTIMES:
                    reps.append((j.get("generated") or "", f, j))
    reps.sort(key=lambda x: (x[0], x[1]))
    out, stab = {rt: {} for rt in RUNTIMES}, {}
    for gen, name, j in reps:
        runs, rs = j.get("runs") or [], bool(j.get("restricted"))
        for gid, s in (j.get("summary") or {}).items():
            out[j["runtime"]][(gid, rs)] = (s, [r for r in runs if r.get("game") == gid], name, gen)
        if j["runtime"] == "vmmate":
            stab.update({(gid, rs): x for gid, x in (j.get("stability") or {}).items()})
    return out, stab


def v2_results():
    """{runtime: {(gid, restricted): (summary, [], file, made)}} from games-v2 results, the newest per title (by
    made)."""
    out = {rt: {} for rt in RUNTIMES}
    reps = []
    for d in (V2_DIR, V2_CMP_DIR):
        for f in os.listdir(os.path.join(ROOT, d)) if os.path.isdir(os.path.join(ROOT, d)) else ():
            if f.endswith(".json"):
                j = load_json(os.path.join(d, f))
                reps.append((j.get("made") or "", f, j))
    reps.sort(key=lambda x: (x[0], x[1]))
    for made, name, j in reps:
        for key, r in (j.get("results") or {}).items():
            gid, _, rt = key.partition(":")
            if rt not in out:
                continue
            ok = 1 if r.get("runs") and not r.get("fails") and (r.get("fps") or {}).get("median") else 0
            out[rt][(gid, bool(j.get("restricted")))] = ({"completed": ok, "started": ok, "fps": r.get("fps") or {},
                             "stamp": made.replace(" ", "T") or None,
                             "engine_name": j.get("engine") if rt == "vmmate" else "crossover-26.3"}, [], name, made)
    return out


def build(man=None, v1=None, stab=None, v2=None, grades=None):
    """{"public": list, "internal": list}, each {schema, generated, sources, slowest_second, games, totals}."""
    man = manifests() if man is None else man
    if v1 is None:
        v1, stab = v1_reports()
    v2 = v2_results() if v2 is None else v2
    if grades is None:
        grades = load_json(GRADES) if os.path.isfile(os.path.join(ROOT, GRADES)) else {}
    lists = {}
    for internal in (False, True):
        rows, used = [], set()
        for gid, g in man.items():
            if g.get("skip") or public(g) == internal:
                continue
            gr = grades.get(gid) or {}
            row = {"id": gid, "name": g["name"], "suite": g["suite"], "engine": g.get("engine"), "api": g.get("api"),
                   "arch": g.get("arch"), "settings": g.get("settings"), "licence": g.get("licence"),
                   "native_mac": g.get("native_mac"), "variant_of": g.get("variant_of"),
                   "stability": (stab or {}).get((gid, internal))}
            for rt in RUNTIMES:
                if rt == "crossover" and g.get("steam"):
                    row[rt] = {"label": LABELS["not_tested"], "status": "not tested (Steam title: policy)"}
                    continue
                res = (v2 if g["suite"] == "games-v2" else v1).get(rt, {})
                # a title published after its runs (Steam titles) keeps its restricted result cards until a
                # public run exists (its restricted stability record stays out: harness text); a title with a public
                # result never takes a restricted one
                src = res.get((gid, internal))
                held = not src and not internal and res.get((gid, True))
                src = src or held
                # a grade checked by eye after the report's run replaces the whole card: no old numbers beside it
                if src and (gr.get(rt + "_tested") or "") > ((src[0] or {}).get("stamp") or "")[:10]:
                    src = held = None
                    if rt == "vmmate":
                        row["stability"] = None
                if src:
                    used.add((src[3], src[2]))
                s, runs, name = (src[0], src[1], src[2]) if src else (None, [], None)
                row[rt] = card(s, runs, gr.get(rt), gr.get(rt + "_gaps"), g, name)
                row[rt]["tested"] = row[rt]["tested"] or gr.get(rt + "_tested")
                row[rt]["engine"] = row[rt]["engine"] or gr.get(rt + "_engine")
                if held:
                    # the publishing decision covers the status, not the numbers of a restricted run (row 226)
                    row[rt].update(fps_median=None, fps_slowest_second=None, fps_ungated=None, load_median=None,
                                   first_run=None, cached_run=None)
            rows.append(row)
        rows.sort(key=lambda r: (r["variant_of"] or r["id"], r["variant_of"] is not None, r["id"]))
        lists["internal" if internal else "public"] = {
            "schema": SCHEMA, "generated": max((t for t, _ in used), default=None),
            "sources": sorted({n for _, n in used}), "slowest_second": SLOWEST_DEF, "games": rows,
            "totals": totals(rows, man)}
    return lists


def totals(rows, man):
    """games-v1.py headline() counts from the cards: titles tested on both (variants and Steam titles left out)."""
    out = {"titles": 0, "both": 0, "vmmate_only": 0, "crossover_only": 0, "neither": 0}
    ok = (LABELS["runs"], LABELS["runs_with_gaps"])
    for r in rows:
        v, c = r["vmmate"], r["crossover"]
        if r["variant_of"] or man.get(r["id"], {}).get("steam") or not v.get("source") or not c.get("source"):
            continue
        a, b = v["label"] in ok, c["label"] in ok
        out["titles"] += 1
        out["both" if a and b else "vmmate_only" if a else "crossover_only" if b else "neither"] += 1
    return out


def fps_cell(c):
    if not c.get("fps_median"):
        return "-"
    s = c.get("fps_slowest_second")
    return f"{c['fps_median']}" + (f" ({s})" if s is not None else "")


def first_frame_cell(c):
    parts = [f"{k} {c[k + '_run']['first_frame_s']} s" for k in ("first", "cached")
             if (c.get(k + "_run") or {}).get("first_frame_s") is not None]
    return ", ".join(parts) or "-"


def hitch_cell(c):
    parts = []
    for k in ("first", "cached"):
        r = c.get(k + "_run") or {}
        if r.get("hitches_per_min") is None:
            continue
        lh = f", longest {r['longest_hitch_ms']} ms" if r.get("longest_hitch_ms") is not None else ""
        parts.append(f"{k} {r['hitches_per_min']}/min{lh}")
    return "; ".join(parts) or "-"


def status_cell(c):
    why = "; ".join(x for x in (c.get("steam_failure"), c.get("game_failure"), c.get("gaps")) if x)
    return c["label"] + (f" ({why})" if why else "")


def stab_cell(s):
    if not s:
        return "not run"
    if not s.get("start_ok"):
        return "did not start"
    if s.get("crash"):
        return f"crash at {round((s.get('survived_s') or 0) / 60, 1)} min"
    if (s.get("longest_no_frame_s") or 0) >= 30:
        return f"hang: {s['longest_no_frame_s']} s without a frame"
    g10 = s.get("mb_per_10min")
    return "ok" + (f", {g10:+.0f} MB/10 min" if g10 is not None else "")


def markdown(lst, internal):
    ran = next((r["vmmate"] for r in lst["games"] if r["vmmate"].get("source") and r["vmmate"].get("engine")), {})
    eng, build_id = ran.get("engine") or "-", ran.get("engine_build") or "-"
    srcs = ", ".join(f"`{s}`" for s in lst["sources"]) or "none"
    md = [f"# {'Internal games list (restricted titles: not for publishing)' if internal else 'Games on VMMate'}", "",
          f"Generated by `scripts/scorecard.py` (`games-v1.py list`) from the results of "
          f"{(lst['generated'] or '-')[:10]} ({srcs}). VMMate engine `{eng}` (build {build_id}); CrossOver 26.3. "
          "Method and caveats: `docs/compat/games-v1.md`; every field: `docs/compat/README.md`.", "",
          "- **Status:** Runs = a window and frames for the whole scene, no crash; gaps are named. Doesn't run yet "
          "gives the stage. Steam's own failures are kept apart from the game's: a title that failed only in Steam "
          "is not tested.",
          "- **FPS:** the median of one-second readings over the measured scene at the stated settings, the slowest "
          f"second in brackets: {SLOWEST_DEF}. Few runs per runtime: a reading, not an average.",
          "- **First frame:** seconds from launch to the first frame, on the first run (a fresh install) and on the "
          "cached run (launched again with its caches and compiled shaders kept).",
          "- **Hitches:** frames that took more than twice the median frame time and over 25 ms, per minute, and the "
          "longest frame time after the first second of frames; VMMate only (CrossOver has no such counter).",
          "- **Stability:** one 15-minute VMMate session: ok, crash or hang, and memory growth per 10 min.",
          "- **Native Mac:** the title also ships an official native macOS build. It is kept as a compatibility and "
          "FPS reference, not as a reason to use VMMate.", "",
          "| Game | Engine, API, arch | Settings | VMMate | FPS (slowest second) | First frame | Hitches | "
          "CrossOver 26.3 | FPS (slowest second) | 15-min stability (VMMate) | Native Mac version |",
          "|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in lst["games"]:
        v, c = r["vmmate"], r["crossover"]
        name = ("↳ " if r["variant_of"] else "") + r["name"]
        nm = "yes" if (r["native_mac"] or "").startswith("yes") else ("-" if not r["native_mac"] else "no")
        md.append(f"| {name} | {r['engine']}, {r['api']}, {r['arch']} | {r['settings'] or '-'} | {status_cell(v)} "
                  f"| {fps_cell(v)} | {first_frame_cell(v)} | {hitch_cell(v)} | {status_cell(c)} | {fps_cell(c)} "
                  f"| {stab_cell(r['stability']) if not r['variant_of'] else '-'} | {nm} |")
    md += ["", "↳ = another API or architecture of the title above (not counted as a title).", "",
           "Totals (titles tested on both, variants and Steam titles left out): "
           + ", ".join(f"{('VMMate only' if k == 'vmmate_only' else k.replace('_', ' '))} {v}" for k, v in lst["totals"].items())]
    return "\n".join(md) + "\n"


def check_words(name, text):
    m = BANNED.search(text)
    if m:
        raise SystemExit(f"scorecard: {name} says {m.group(0)!r}; the figure is the slowest second (v1 plan R3)")


def own_results(lst):
    """A list with our own results only: what the published list and the compatibility database hold."""
    out = {k: v for k, v in lst.items() if k != "totals"}
    out["games"] = [{k: v for k, v in g.items() if k != "crossover"} for g in lst["games"]]
    out["sources"] = [s for s in lst["sources"] if "crossover" not in s.lower()]
    return out


def render(lists):
    """{file name: text} for both lists; refuses a text that names the slowest second wrongly."""
    out = {}
    for key, base in (("public", "games-list"), ("internal", "games-list-internal")):
        out[base + ".json"] = json.dumps(own_results(lists[key]) if key == "public" else lists[key], indent=1, ensure_ascii=False, allow_nan=False) + "\n"
        out[base + ".md"] = markdown(lists[key], key == "internal")
    for name, text in out.items():
        check_words(name, text)
    return out


def write_lists(docs=DOCS, lists=None):
    files = render(build() if lists is None else lists)
    for name, text in files.items():
        p = os.path.join(docs, name)
        with open(p + ".tmp", "w", encoding="utf-8") as f:
            f.write(text)
        os.replace(p + ".tmp", p)
        print("scorecard: wrote", name)
    return files


def db_card(row):
    """The compat DB's card for a public games-list row (crates/vmmate-compatdb db.rs Card): vmmate's
    card only, the game's failure reworded by build-compatdb.py plain_note() like every DB note.
    None when vmmate never ran the title."""
    v = row.get("vmmate") or {}
    if not v.get("source"):
        return None

    def part(r):
        return {k: r[k] for k in ("runs", "first_frame_s", "hitches_per_min", "longest_hitch_ms")
                if r.get(k) is not None} if r else None

    gf = v.get("game_failure")
    out = {"label": v["label"], "steam_failure": v.get("steam_failure"),
           "game_failure": build_compatdb.plain_note(gf) if gf else None,
           "fps_median": v.get("fps_median"), "fps_slowest_second": v.get("fps_slowest_second"),
           "first_run": part(v.get("first_run")), "cached_run": part(v.get("cached_run")),
           "settings": row.get("settings"), "engine_build": v.get("engine_build")}
    return {k: x for k, x in out.items() if x is not None}


def selftest():
    assert set(NOT_TESTED_FAILURES) <= set(FAILURE_WORDS)
    jargon = re.compile(r"wine|crossover|vmmate|environment|prefix|low1|_", re.IGNORECASE)
    for w in list(LABELS.values()) + list(FAILURE_WORDS.values()):
        assert not jargon.search(w) and not BANNED.search(w), w
    gg = {"fps_meaningful": True}
    assert classify(None, "runs", gg)[1] == "runs" and classify(None, "fails (no window)", gg)[1] == "fails"
    assert classify(None, "not tested (no licence yet)", gg)[1] == "not_tested"
    assert classify(None, None, gg) == ("not tested", "not_tested")
    for fails, key in (({"error": 1}, "test_only"), ({"overlay_loaded": 1, "overlay_unproven": 1}, "test_only"),
                       ({"error": 1, "steam_start": 1}, "steam_only"), ({"error": 1, "no_game_process": 1}, "fails")):
        assert classify({"completed": 0, "failures": fails}, None, gg)[1] == key, fails
    assert top({"crash": 1, "game_exited": 2}, ("crash", "game_exited")) == "game_exited"
    assert top({"crash": 2, "game_exited": 2}, ("crash", "game_exited")) == "crash"

    g = {"id": "t", "name": "T", "suite": "games-v1", "licence": {"publish": "yes"}, "settings": "1080p"}
    fs = {"fps": 60, "max": 16.7, "presents": 9, "hitches": {"frames": 9, "hitches": 0}}

    def run(launch, ffs, per_min, maxes, **kw):
        samples = [{"t": 1}] + [{"t": i + 2, "fs": dict(fs, max=m)} for i, m in enumerate(maxes)]
        r = {"game": "t", "runtime": "vmmate", "start_ok": True, "completed": True, "first_present_s": ffs,
             "hitches": {"per_min": per_min, "hitch_ms": 10.0}, "samples": samples, "load_start": 2.0}
        if launch is not None:
            r["env_launch"] = launch
        r.update(kw)
        return r

    # a Denuvo title on the same-env pass: one cold launch, then two cached launches in the same environment
    runs = [run(0, 9.0, 4.0, [400.0, 80.0, 30.0]), run(1, 3.0, 1.0, [300.0, 20.0]), run(2, 5.0, 2.0, [250.0, 40.0]),
            run(None, 1.0, 9.0, [1.0], noisy=True)]
    s = {"completed": 3, "started": 3, "fps": {"median": 59.5, "low1": 41.2}, "stamp": "2026-11-20T10:00:00",
         "engine_name": "wine-arm64x-wow-gt1", "engine": "abc/def", "failures": {}}
    c = card(s, runs, None, None, g, "r.json")
    assert c["label"] == "Runs" and c["fps_slowest_second"] == 41.2, c
    assert c["first_run"] == {"runs": 1, "first_frame_s": 9.0, "hitches_per_min": 4.0, "longest_hitch_ms": 80.0}, c
    assert c["cached_run"] == {"runs": 2, "first_frame_s": 4.0, "hitches_per_min": 1.5, "longest_hitch_ms": 40.0}, c
    # a record with no hitches block (the older format, or a title that does not present through vmmate's D3D)
    old = [{"game": "t", "start_ok": True, "completed": True, "samples": [{"t": 1, "fs": {"fps": 30, "max": 50}}]}]
    c = card(dict(s, failures=None), old, None, None, g, "r.json")
    assert c["first_run"] == {"runs": 1, "first_frame_s": None, "hitches_per_min": None, "longest_hitch_ms": None}, c
    assert c["cached_run"] is None and c["steam_failure"] is None and c["fps_ungated"] is None, c
    # failures: Steam's apart from the game's; only Steam failed -> not tested
    st = {"completed": 0, "started": 0, "fps": {}, "failures": {"steam_logon": 2}}
    c = card(st, [], None, None, g, "r.json")
    assert c["label"] == LABELS["steam_only"] and c["steam_failure"] == "Steam did not sign in", c
    assert c["game_failure"] is None, c
    st2 = {"completed": 0, "started": 1, "fps": {}, "failures": {"steam_logon": 1, "crash": 1, "memory_guard": 2}}
    c = card(st2, [], None, None, g, "r.json")
    assert c["label"] == "Doesn't run yet" and c["game_failure"] == FAILURE_WORDS["memory_guard"], c
    assert c["steam_failure"] == "Steam did not sign in", c
    # a grade overrides and its reason shows; an ungated pass (GV1_GATE=none) is marked with its load
    c = card(None, [], "fails (no window in 120 s)", None, g)
    assert c["label"] == "Doesn't run yet" and c["game_failure"] == "no window in 120 s" and c["source"] is None, c
    c = card(None, [], "not known (only its menu was seen)", None, g)
    assert c["label"] == "Not known" and c["game_failure"] is None and c["source"] is None, c
    c = card(s, [run(0, 7.0, 0.0, [20.0, 20.0], load_gate="none", load_start=6.5)], None, "no sound", g, "r.json")
    assert c["label"] == "Runs with gaps" and c["fps_ungated"] and c["load_median"] == 6.5, c

    # the lists: publishing, CrossOver's card, Steam titles, the DB card and the wording check
    man = {"t": g, "s": {"id": "s", "name": "S", "suite": "games-top", "steam": {"appid": 1},
                         "licence": {"publish": "internal"}},
           "x": {"id": "x", "name": "X", "suite": "games-v1", "licence": "EULA accepted for local testing"}}
    v1 = {"vmmate": {("t", False): (s, runs, "a.json", "2026-11-20 10:00:00"),
                     ("t", True): (st, [], "restricted.json", "2026-11-22 10:00:00"),
                     ("s", True): (st, [], "b.json", "2026-11-21 10:00:00")},
          "crossover": {("t", False): (dict(s, fps={"median": 50.0, "low1": 30.0}), [], "c.json", "2026-11-19 10:00:00")}}
    lists = build(man, v1, {}, {"vmmate": {}, "crossover": {}}, {})
    pub, inn = lists["public"], lists["internal"]
    assert [r["id"] for r in pub["games"]] == ["t"] and sorted(r["id"] for r in inn["games"]) == ["s", "x"], lists
    assert pub["sources"] == ["a.json", "c.json"] and pub["generated"] == "2026-11-20 10:00:00", pub
    assert pub["totals"] == {"titles": 1, "both": 1, "vmmate_only": 0, "crossover_only": 0, "neither": 0}, pub
    pub2 = build(dict(man, s=dict(man["s"], licence={"publish": "yes"})), v1, {("s", True): {"error": "busy: env 1"}},
                 {"vmmate": {}, "crossover": {}}, {})["public"]
    s2 = next(r for r in pub2["games"] if r["id"] == "s")
    assert s2["vmmate"]["label"] == LABELS["steam_only"] and "b.json" in pub2["sources"] and s2["stability"] is None, pub2
    pub3 = build(dict(man, s=dict(man["s"], licence={"publish": "yes"})), dict(v1, vmmate={**v1["vmmate"],
        ("s", True): (s, runs, "b.json", "2026-11-21 10:00:00")}), {}, {"vmmate": {}, "crossover": {}}, {})["public"]
    s3 = next(r for r in pub3["games"] if r["id"] == "s")["vmmate"]
    assert s3["label"] == "Runs" and s3["fps_median"] is None and s3["first_run"] is None and s3["cached_run"] is None, s3
    assert next(r for r in pub2["games"] if r["id"] == "t")["vmmate"]["source"] == "a.json", pub2
    sr = next(r for r in inn["games"] if r["id"] == "s")
    assert sr["crossover"]["label"] == "Not tested" and "Steam title" in sr["crossover"]["status"], sr
    d = db_card(pub["games"][0])
    assert d["label"] == "Runs" and "crossover" not in d, d
    assert d["first_run"]["longest_hitch_ms"] == 80.0 and d["settings"] == "1080p", d
    assert db_card(next(r for r in inn["games"] if r["id"] == "x")) is None
    # every manifest naming a title must clear it; a median without a slowest second shows alone
    assert public({"licences": [{"publish": "yes"}]}) and not public({"licences": [{"publish": "yes"}, {"publish": "internal"}]})
    assert fps_cell({"fps_median": 60.0, "fps_slowest_second": None}) == "60.0"
    assert db_card({"vmmate": card(None, [], "fails (crash in d3d11.dll:12)", None, g, "a.json")})["game_failure"] \
        == "it crashes at start"
    files = render(lists)
    assert "crossover" not in files["games-list.json"].lower() and '"c.json"' in files["games-list.json"], files["games-list.json"]
    assert own_results(dict(pub, sources=["a.json", "x-crossover-1.json"]))["sources"] == ["a.json"]
    assert not any(BANNED.search(t) for t in files.values())
    assert "slowest second" in files["games-list.md"] and "59.5 (41.2)" in files["games-list.md"]
    assert "first 4.0/min, longest 80.0 ms; cached 1.5/min, longest 40.0 ms" in files["games-list.md"]
    for bad in ("FPS (1 % low)", "1% low", "1 %  Low", "1%-low", "1 percent low", "1 per cent low"):
        try:
            check_words("x.md", bad)
        except SystemExit:
            continue
        raise AssertionError(bad)
    with tempfile.TemporaryDirectory() as td:
        write_lists(td, lists)
        assert sorted(os.listdir(td)) == sorted(files), os.listdir(td)
    print("scorecard: selftest ok")


def dry_run():
    lists = build()
    for key in ("public", "internal"):
        per = {}
        for r in lists[key]["games"]:
            for rt in RUNTIMES:
                per.setdefault((rt, r[rt]["label"]), []).append(r["id"])
        print(f"{key}: {len(lists[key]['games'])} rows, sources {lists[key]['sources']}")
        for (rt, lab), ids in sorted(per.items()):
            print(f"  {rt:<9} {lab:<50} {len(ids):>3}  {', '.join(ids)}")
        print("  totals", lists[key]["totals"])
    render(lists)


def main(argv):
    if "--selftest" in argv:
        selftest()
        return 0
    if "--dry-run" in argv:
        dry_run()
        return 0
    if "--check" in argv:
        stale = []
        for name, text in render(build()).items():
            p = os.path.join(DOCS, name)
            cur = open(p, encoding="utf-8").read() if os.path.isfile(p) else None
            if cur != text:
                stale.append(name)
        if stale:
            print(f"scorecard: stale {', '.join(stale)}; run scripts/scorecard.py", file=sys.stderr)
            return 1
        print("scorecard: up to date")
        return 0
    write_lists()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
