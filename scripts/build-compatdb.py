#!/usr/bin/env python3
"""build-compatdb: the offline "Will it run?" database (docs/designs/will-it-run.md) from our own results.

Sources (committed results only: every file is read from git's index, i.e. what is committed or
staged for the commit being made (a merge train's `merge --no-commit`), never unstaged edits or
untracked reports; nothing from the network, nothing from CrossOver or WineHQ):
  docs/compat/compat-v1.json        the 78-app compat-v1 report (vmmate column: verdict, stage, reason, gaps)
  tests/compat/suite-v1.json        suite entries (installer kind, arch, `from` -> apps.json)
  tests/compat/apps.json            pinned installers: url (its file name), sha256, exe
  docs/compat/publish-apps.json     the apps whose verdicts may ship (opt-in decided 2026-11-03: all 78)
  docs/compat/games-list.json       the public games list (status and scorecard per game, licence.publish), written
                                    by scripts/scorecard.py: a game entry's `card` is scorecard.db_card() of its row
  tests/compat/games-v1.json        game sources (url, sha256, installer kind) and exe (games-top.json and
                                    games-v2.json for the titles they hold)
  docs/compat/games-v2/*.json       the newest games-v2 results (vmmate runs without fails)
  tests/compat/games-v2.json        games-v2 manifest (names, api, licence.publish, sources, exe)
  apps/compat/*.json                per-app runtime overrides (become notes on the matching entry);
                                    d3d12.json / d3d-ec.json entries also become title profiles
  apps/compat/profiles/*.json       per-title and engine-family profiles (docs/designs/no-bottles.md §3.2)
  docs/compat/awacy/games-min.json  AreWeAntiCheatYet snapshot (MIT, licenses/areweanticheatyet): titles
                                    whose anti-cheat blocks them on a Mac -> `anti_cheat_titles` (labels only)

Only titles whose licence clears publishing are shipped (`licence.publish == "yes"`; apps: listed in
docs/compat/publish-apps.json or marked on the report, suite or pin entry, and no entry saying otherwise;
the DB is part of the app).
Notes are user-facing: harness and engine internals (source lines, API names, other runtimes' names)
are reworded into plain words. `version` (monotonic, YYYYMMDDnn: the newest result's date and REVISION, unless
`--version N`) orders this DB against signed DB updates (docs/designs/will-it-run.md).
Output: crates/vmmate-compatdb/data/compatdb.json (deterministic: same inputs, same bytes).

Usage:
  build-compatdb.py              write the DB
  build-compatdb.py --check      exit 1 when the committed DB differs from what the sources give
  build-compatdb.py --version N  write it with version N (a DB update newer than the shipped one)
  build-compatdb.py --launchers  write docs/compat/launcher-results.json from the raw launcher runs
  build-compatdb.py --selftest   only the publish / anti-cheat rule tests (every run does them first)
"""
import importlib.util
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "crates", "vmmate-compatdb", "data", "compatdb.json")
LAUNCHERS = os.path.join(ROOT, "docs", "compat", "launcher-results.json")
FORMAT = 2
# The last two digits of the DB version (YYYYMMDDnn): raise it when the list changes but its newest date does not.
REVISION = 1
PROFILES = os.path.join(ROOT, "apps", "compat", "profiles")
# The first app build (CFBundleVersion, YYYYMMDDHHMM) whose controller has the per-profile reader (lane
# compatdb-minbuild: Profile accepts min_app_build and keys). The lead sets it once that build exists.
FIRST_READER_BUILD = 0
# The v1.0 app's CFBundleVersion. The lead sets it at the 21 Nov 2026 freeze; until then 0, so every key
# v1.0 reads gates nothing. Once nonzero it must be at least FIRST_READER_BUILD (key_registry_selftest
# asserts it): Profile denies unknown fields, so a controller older than the reader drops every profile
# that carries min_app_build, and baseline keys must never make the builder write it for such a build.
V1_BASELINE_BUILD = 0
# The key registry: every profile key the controller reads (crates/vmmate-compatdb/src/profile.rs, field
# by field; key_registry_selftest keeps the two in step) -> the first app build whose controller reads it.
# None: no released build reads it yet, and a profile using it is refused. A profile gets
# min_app_build = the newest build among its keys, legacy keys a host-profile merge brings in included:
# a DB update's profile above the running app's build is skipped by that app (and its built-in profile
# answers), so a key added after v1.0 never makes an older controller drop a profile it cannot read.
# Add a new key here with the build that first reads it; never lower an entry.
KEY_SINCE = {k: V1_BASELINE_BUILD for k in (
    "id", "entry", "inherits", "match", "engines", "launcher", "graphics", "args", "dll", "mod_loaders",
    "runtimes", "switches", "why", "evidence", "expires",
    "match.exe", "match.product", "match.company", "match.version", "match.steam_appid", "match.gog_id",
    "match.epic", "match.dir_has", "match.sha256", "match.engine_family",
    "graphics.d3d11", "graphics.d3d12", "graphics.d3d9", "graphics.d3d8", "graphics.ddraw", "graphics.d3d_ec",
    "graphics.upscale", "graphics.upscale_scale", "graphics.present_filter",
    "args.append", "dll.name", "dll.mode")}
# A8_UNORM as R8: set it to the first build that reads it (V1_BASELINE_BUILD once that
# reader is in the v1.0 freeze build). Older controllers deny the key and would skip the whole profile
# carrying it.
KEY_SINCE["graphics.d3d_a8"] = None
# Performance mode (lane perfmode, docs/designs/perfmode.md): same rule, no released reader yet.
KEY_SINCE["graphics.perfmode"] = None
# The value registry: (key path, value) -> the first app build whose controller reads that value, for
# every value of profile.rs's 11 enums (value_registry_selftest keeps the two in step, variant by
# variant). A controller that meets an enum value it does not know drops the whole profile (serde), so
# a value is gated like a key: a profile's min_app_build is the newest build over its keys and its
# values, and a value missing here or marked None is refused. `switches` holds the switch texts
# Switch::parse knows; "kind:*" stands for a switch with a free argument (locale, cpu_count, fps_cap).
# A switch is refused when unknown but never raises min_app_build: profile.rs keeps switches as strings
# and resolve.rs drops an unknown one alone, so an older app still applies the rest of the profile.
# Add a new value here with the build that first reads it; never lower an entry.
RENDERER_VALUES = ("auto", "vmmate", "wine")
VALUE_SINCE = {(k, v): V1_BASELINE_BUILD for k, vs in (
    ("graphics.d3d11", RENDERER_VALUES), ("graphics.d3d9", RENDERER_VALUES), ("graphics.d3d8", RENDERER_VALUES),
    ("graphics.ddraw", RENDERER_VALUES),
    ("graphics.d3d12", ("auto", "vmmate", "wine", "none")),
    ("graphics.upscale", ("off", "spatial", "temporal")),
    ("graphics.d3d_a8", ("r8",)),
    ("graphics.perfmode", ("off", "spatial", "temporal", "interp")),
    ("graphics.present_filter", ("auto", "nearest", "linear", "bicubic")),
    ("dll.mode", ("native,builtin", "builtin,native", "native", "builtin", "disabled")),
    ("switches", ("windows_version:winxp", "windows_version:win7", "windows_version:win10", "locale:*",
                  "cpu_count:*", "large_address_aware", "hud", "fps_cap:*", "sync:default", "sync:server",
                  "vk_features:blender", "vk_features:geometry", "dwm:off",
                  "desktop_scale:point", "desktop_scale:pixel", "placement:work")),
) for v in vs}
# Game Mode (docs/designs/gm1-game-mode.md): Switch::parse reads it, the controller reports it
# without applying it; no released reader yet, so a shipped profile carrying it is refused.
VALUE_SINCE[("switches", "gamemode")] = None
# Full IEEE shader math (runtime.rs apply_math_safe): VMMATE_MATH_SAFE=1 for the launch; no
# released reader yet, so a shipped profile carrying it is refused until the lead sets that build.
VALUE_SINCE[("switches", "math_safe")] = None
# A title's DPI on a pixel-size Retina screen (runtime.rs retina_pixel_dpi):
# screen_dpi:pixels / screen_dpi:scaled; no released reader yet.
VALUE_SINCE[("switches", "screen_dpi:pixels")] = None
VALUE_SINCE[("switches", "screen_dpi:scaled")] = None
# vk_layer:off (bypass the vmmate-vkdrv interposer for this title, runtime.rs apply_vk_features_under); no released reader yet.
VALUE_SINCE[("switches", "vk_layer:off")] = None
# profile.rs's Profile.keys bounds (MAX_SWITCHES entries of at most MAX_KEY bytes): a profile whose
# builder keys exceed them fails the reader's check
MAX_BUILDER_KEYS, MAX_BUILDER_KEY = 16, 64
# written by this builder, never by hand
BUILDER_KEYS = ("min_app_build", "keys")
# the top-level fields a hand-written profile may hold
PROFILE_KEYS = {k for k in KEY_SINCE if "." not in k}

# compat-v1 verdict -> DB verdict (scripts/compat-v1.py STATUS is the user-facing list's wording)
VERDICT = {"works": "works", "works_with_gaps": "works_with_notes", "fails": "doesnt_work_yet",
           "needs_network": "unknown", "not_known": "unknown"}
# compat-v1 failure stage -> plain words (as scripts/compat-v1.py plain_gap)
STAGE = {"install": "the app does not install", "setup": "its installer fails", "locate": "the installer leaves no program",
         "launch": "the app does not start", "window": "no main window appears", "action": "it crashes while used",
         "stability": "it quits right after starting", "run": "the program does not run", "output": "the program gives wrong output",
         "dependency": "a runtime it needs does not install", "error_box": "it shows an error message instead of its window"}
GAP = {"action": "one tested action did not complete", "render": "a window stays blank", "close": "it does not quit cleanly when closed",
       "engine": "engine errors were logged", "warm": "a second start failed", "leak": "background processes stay after quitting",
       "close_dialog": "an error message comes up when it quits", "error_dialog": "an error message comes up while it runs",
       "network_notice": "a message about the network comes up (the environment is offline)",
       "render_blank": "renders come out blank"}
INSTALLER_STAGES = ("install", "setup", "locate")
# exe names that never identify a title alone: read from the controller's own list
PREDICT_RS = os.path.join(ROOT, "crates", "vmmate-compatdb", "src", "predict.rs")


def rel(p):
    return os.path.relpath(p, ROOT)


def git(*args):
    return subprocess.run(["git", "-C", ROOT, *args], check=True, capture_output=True).stdout


def load(p):
    """A committed (or staged) JSON file; never the working tree's copy."""
    return json.loads(git("show", ":" + rel(p)).decode("utf-8"))


def tracked(pattern_dir, suffix=".json"):
    """Committed/staged files directly in a directory (sorted), as absolute paths."""
    names = git("ls-files", "-z", "--", rel(pattern_dir) + "/").decode("utf-8").split("\0")
    out = [os.path.join(ROOT, n) for n in names
           if n.endswith(suffix) and os.path.dirname(n) == rel(pattern_dir)]
    return sorted(out)


# notes are shown to people: internal details (source lines, API names, runtimes, window sizes,
# fault kinds) never reach them; such a note becomes one of these plain sentences
INTERNAL = re.compile(r"\.(cpp|c|h|cc|rs|dll|exe):\d+|\bwine\b|crossover|winehq|\bglsl\b|null-pointer|"
                      r"0x[0-9a-f]+|\b\d+x\d+\b|backend|assertion", re.IGNORECASE)
# API names: GetNumaNodeProcessorMask, CreateWindowExW (case matters here)
API_NAME = re.compile(r"\b[A-Z][a-z]+(?:[A-Z][a-z0-9]*){2,}\b")
PLAIN = [("assertion", "it stops at start with an error message"), ("no window", "no window appears"),
         ("renders nothing", "its window stays blank"), ("blank", "its window stays blank"),
         ("no frames", "it shows no picture"), ("crash", "it crashes at start"), ("hang", "it stops responding")]


def plain_note(s, fallback="it does not run yet"):
    if not INTERNAL.search(s) and not API_NAME.search(s):
        return s
    low = s.lower()
    for key, words in PLAIN:
        if key in low:
            return words
    return fallback


def store_reasons(m):
    """A Steam game (its manifest names a Steam app id or store): the verdict UI adds Steam's refund window."""
    return ["steam"] if m.get("steam_appid") or m.get("steam") or (m.get("store") or "").lower() == "steam" else []


def publishable(*records):
    """Opt-in: some record (report, suite or pin entry) says `licence.publish == "yes"`, and none says
    otherwise. A missing licence, or one written as free text, keeps the app out of the shipped DB."""
    said = []
    for r in records:
        lic = r.get("licence") if isinstance(r, dict) else None
        if isinstance(lic, dict) and "publish" in lic:
            said.append(lic["publish"])
    return bool(said) and all(p == "yes" for p in said)


def day(s):
    return (s or "")[:10] or None


def url_file(u):
    return u.rsplit("/", 1)[-1].split("?", 1)[0].lower() if u else None


def exe_name(e):
    return e.strip().replace("/", "\\").rsplit("\\", 1)[-1].strip().lower() if e else None


def gap_notes(reason):
    """compat-v1 `reason` of a works_with_gaps result -> plain notes (the harness's wording is internal)."""
    out = []
    r = reason or ""
    if "does not exit within" in r:
        out.append(GAP["close"])
    if "stays blank" in r:
        out.append(GAP["render"])
    if "real action failed" in r and "stays blank" not in r:
        out.append(GAP["action"])
    if "second launch" in r:
        out.append(GAP["warm"])
    if "error message is up beside" in r:
        out.append(GAP["error_dialog"])
    if "message about the network is up" in r:
        out.append(GAP["network_notice"])
    if "renders come out blank" in r:
        out.append(GAP["render_blank"])
    return out


def compat_entries(sources):
    rep_p = os.path.join(ROOT, "docs", "compat", "compat-v1.json")
    rep = load(rep_p)
    sources.append(rel(rep_p))
    suite_p = os.path.join(ROOT, "tests", "compat", "suite-v1.json")
    apps_p = os.path.join(ROOT, "tests", "compat", "apps.json")
    sources += [rel(suite_p), rel(apps_p)]
    suite = {}
    for s in load(suite_p)["apps"]:
        suite[s.get("id") or s.get("from")] = s
    pinned = {a["id"]: a for a in load(apps_p)["apps"]}
    # the opt-in list (decided 2026-11-03: all 78 tested apps)
    pub_p = os.path.join(ROOT, "docs", "compat", "publish-apps.json")
    sources.append(rel(pub_p))
    pub = load(pub_p)
    opted = set(pub["apps"]) if pub.get("publish") == "yes" else set()
    entries, kinds = [], {}
    for a in rep["apps"]:
        v = a.get("vmmate")
        if not v or v.get("verdict") not in VERDICT:
            continue
        s = suite.get(a["id"], {})
        optin = {"licence": {"publish": "yes"}} if a["id"] in opted else {}
        if not publishable(optin, a, s, pinned.get(s.get("from") or a["id"], {})):
            continue
        pin = dict(pinned.get(s.get("from") or a["id"], {}))
        pin.update({k: s[k] for k in ("url", "sha256", "exe") if k in s})
        verdict = VERDICT[v["verdict"]]
        notes, reasons = [], []
        if v["verdict"] == "fails":
            st = v.get("stage")
            notes.append(STAGE.get(st, "it does not run yet"))
            reasons.append("installer_fails" if st in INSTALLER_STAGES else "fails")
        elif v["verdict"] == "works_with_gaps":
            notes += gap_notes(v.get("reason")) or ["it runs with gaps"]
            reasons.append("gaps")
        elif v["verdict"] == "needs_network":
            notes.append("it needs the internet to start; VMMate tested it offline")
            reasons.append("needs_network")
        if "note" in v:  # a verdict checked by eye brings its own sentence
            notes = [v["note"].rstrip(".")] if v["note"] else []
        kind = a.get("installer")
        # a program that was never started says nothing about its installer either
        if kind and not (v["verdict"] == "not_known" and (v.get("checked") or "").startswith("installer only")):
            k = kinds.setdefault(kind.split(" ")[0], {"tested": 0, "installed": 0})
            k["tested"] += 1
            if not (v["verdict"] == "fails" and v.get("stage") in INSTALLER_STAGES):
                k["installed"] += 1
        entries.append({
            "id": a["id"], "name": a["name"], "kind": "app", "category": a.get("category"),
            "verdict": verdict, "notes": notes, "reasons": reasons,
            "tested": day(v.get("updated")) or day(rep.get("generated")), "engine": v.get("engine"),
            "arch": a.get("arch"), "api": None, "installer": kind,
            "exe": [x for x in [exe_name(pin.get("exe"))] if x],
            "files": [x for x in [url_file(pin.get("url"))] if x],
            "sha256": [x.lower() for x in [pin.get("sha256")] if x],
        })
    return entries, kinds


def game_entries(sources):
    spec = importlib.util.spec_from_file_location("scorecard", os.path.join(ROOT, "scripts", "scorecard.py"))
    scorecard = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scorecard)
    out = []
    gl_p = os.path.join(ROOT, "docs", "compat", "games-list.json")
    man = {}
    for name in ("games-v1.json", "games-top.json", "games-v2.json"):
        m_p = os.path.join(ROOT, "tests", "compat", name)
        sources.append(rel(m_p))
        for g in load(m_p)["games"]:
            man.setdefault(g["id"], g)
    sources.append(rel(gl_p))
    for g in load(gl_p)["games"]:
        if (g.get("licence") or {}).get("publish") != "yes" or g.get("variant_of"):
            continue
        st = (g.get("vmmate") or {}).get("status") or ""
        m = man.get(g["id"], {})
        gaps = (g.get("vmmate") or {}).get("gaps")
        if st == "runs" and gaps:
            verdict, notes, reasons = "works_with_notes", [plain_note(gaps, "it runs with gaps")], ["gaps"]
        elif st == "runs":
            verdict, notes, reasons = "works", [], []
        elif st.startswith("fails"):
            verdict, reasons = "doesnt_work_yet", ["fails"]
            why = re.match(r"fails \((.*)\)$", st)
            notes = [plain_note(why.group(1)) if why else "it does not run yet"]
            if why and re.search(r"anti-?cheat", why.group(1), re.IGNORECASE):
                reasons.append("anti_cheat")
        elif st.startswith("not known"):
            verdict, reasons = "unknown", []
            why = re.match(r"not known \((.*)\)$", st)
            notes = [plain_note(why.group(1))] if why else []
        else:
            continue
        srcs = m.get("sources") or []
        reasons = reasons + store_reasons(m)
        card = scorecard.db_card(g)
        out.append({
            "id": g["id"], "name": g["name"], "kind": "game", "category": "game",
            "verdict": verdict, "notes": notes, "reasons": reasons,
            "tested": day(g["vmmate"].get("tested")), "engine": g["vmmate"].get("engine"),
            "arch": g.get("arch"), "api": g.get("api"), "installer": (srcs[0].get("kind") if srcs else None),
            "exe": [x for x in [exe_name(m.get("exe"))] if x],
            "files": sorted({x for x in (url_file(s.get("url")) for s in srcs) if x}),
            "sha256": sorted({s["sha256"].lower() for s in srcs if s.get("sha256")}),
            **({"card": card} if card else {}),
        })
    runs = tracked(os.path.join(ROOT, "docs", "compat", "games-v2"))
    if not runs:
        return out
    r_p = runs[-1]
    m2_p = os.path.join(ROOT, "tests", "compat", "games-v2.json")
    sources += [rel(r_p), rel(m2_p)]
    res = load(r_p).get("results", {})
    man2 = {g["id"]: g for g in load(m2_p)["games"]}
    have = {e["id"] for e in out}
    for key, r in sorted(res.items()):
        gid, _, rt = key.partition(":")
        m = man2.get(gid, {})
        if rt != "vmmate" or gid in have or (m.get("licence") or {}).get("publish") != "yes":
            continue
        ok = not r.get("fails") and (r.get("fps") or {}).get("median")
        srcs = m.get("sources") or []
        out.append({
            "id": gid, "name": m.get("name", gid), "kind": "game", "category": "game",
            "verdict": "works" if ok else "doesnt_work_yet",
            "notes": [] if ok else ["it does not run yet"],
            "reasons": ([] if ok else ["fails"]) + store_reasons(m),
            "tested": day(load(r_p).get("made")), "engine": load(r_p).get("engine") if isinstance(load(r_p).get("engine"), str) else None,
            "arch": m.get("arch"), "api": m.get("api"), "installer": (srcs[0].get("kind") if srcs else None),
            "exe": [x for x in [exe_name(m.get("exe"))] if x],
            "files": sorted({x for x in (url_file(s.get("url")) for s in srcs) if x}),
            "sha256": sorted({s["sha256"].lower() for s in srcs if s.get("sha256")}),
        })
        have.add(gid)
    return out



# launchers.py verdicts -> what the person reads (renders is the pass)
LAUNCHER_NOTES = {"no_window": "no window appears", "blank_black": "its window stays black",
                  "content_black": "part of its window stays black", "blank_white": "its window stays blank",
                  "install_failed": "its installer fails"}


def launcher_entry(l, runs):
    """One launcher of tests/compat/launchers.json -> its DB entry, or None when no run measured it. runs:
    [(results meta, result)] from every results file; per default variant the newest result (`updated`) counts,
    and a run that measured nothing (harness_error, not_run*) is skipped."""
    want = set(l.get("default_variants") or [])
    newest = {}
    for meta, r in runs:
        v = r.get("verdict") or ""
        if r.get("id") != l["id"] or (want and r.get("variant") not in want) or v == "harness_error" or v.startswith("not_run"):
            continue
        old = newest.get(r.get("variant"))
        if old is None or (r.get("updated") or "") > (old[1].get("updated") or ""):
            newest[r.get("variant")] = (meta, r)
    if not newest:
        return None
    fails = sorted({LAUNCHER_NOTES.get(r["verdict"], "it does not run yet") for _, r in newest.values() if r["verdict"] != "renders"})
    some = any(r["verdict"] == "renders" for _, r in newest.values())
    if not fails:
        verdict, notes, reasons = "works", [], []
    elif some:
        verdict, notes, reasons = "works_with_notes", [n + " in one of the setups we tried" for n in fails], ["gaps"]
    else:
        verdict, notes, reasons = "doesnt_work_yet", fails, ["fails"]
    if verdict != "doesnt_work_yet" and not l.get("base"):
        # only Steam's runs start from a signed-in base; the others stop at their sign-in page
        verdict, notes, reasons = "works_with_notes", notes + ["tested up to its sign-in page"], sorted(set(reasons) | {"gaps"})
    meta, last = max(newest.values(), key=lambda mr: mr[1].get("updated") or "")
    return {
        "id": l["id"], "name": re.sub(r"\s*\([^)]*\)", "", l["name"]).strip(), "kind": "launcher", "category": "launcher",
        "verdict": verdict, "notes": notes, "reasons": reasons,
        "tested": day(last.get("updated") or meta.get("date")), "engine": meta.get("engine"),
        "arch": None, "api": None, "installer": l.get("kind"),
        "exe": [x for x in [exe_name(l.get("exe"))] if x],
        "files": [x for x in [exe_name(l.get("file")) or url_file(l.get("url"))] if x],
        "sha256": [l["sha256"].lower()] if l.get("sha256") else [],
    }


def launcher_passes():
    """What the raw runs (docs/compat/launchers/*.json, scripts/launchers.py) say per launcher and variant: the
    verdict and its time, without the stores' own log lines. None where the raw runs are not kept."""
    raw = tracked(os.path.join(ROOT, "docs", "compat", "launchers"))
    if not raw:
        return None
    passes = []
    for p in raw:
        d = load(p)
        res = d.get("results") or {}
        rows = [{k: r.get(k) for k in ("id", "variant", "verdict", "updated")}
                for r in (res.values() if isinstance(res, dict) else res) if isinstance(r, dict)]
        meta = d.get("meta") or {}
        passes.append({"date": meta.get("date"), "engine": meta.get("engine"),
                       "results": sorted(rows, key=lambda r: (r["id"], r["variant"] or ""))})
    return {"format": 1, "passes": passes}


def launcher_entries(sources):
    """Store launchers (tests/compat/launchers.json, results in LAUNCHERS) whose licence clears
    publishing: the same opt-in rule as apps and games."""
    m_p = os.path.join(ROOT, "tests", "compat", "launchers.json")
    sources += [rel(m_p), rel(LAUNCHERS)]
    want = launcher_passes()
    if want is not None and load(LAUNCHERS) != want:
        raise SystemExit(f"build-compatdb: {rel(LAUNCHERS)} is stale; run scripts/build-compatdb.py --launchers")
    runs = [(p, r) for p in load(LAUNCHERS)["passes"] for r in p["results"]]
    out = []
    for l in load(m_p)["launchers"]:
        e = launcher_entry(l, runs) if publishable(l) else None
        if e:
            out.append(e)
    return out


def launcher_selftest():
    l = {"id": "s", "name": "Steam client (test account, signed in)", "exe": "C:\\Steam\\steam.exe",
         "default_variants": ["a", "b"], "base": "signed-in"}
    def run(v, verdict, upd, lid="s"):
        return ({"engine": "e1", "date": upd[:10]}, {"id": lid, "variant": v, "verdict": verdict, "updated": upd})
    assert launcher_entry(l, []) is None
    assert launcher_entry(l, [run("a", "harness_error", "2026-11-04T01"), run("c", "renders", "2026-11-04T02"),
                              run("a", "renders", "2026-11-04T03", "x")]) is None
    e = launcher_entry(l, [run("a", "renders", "2026-11-04T01"), run("b", "content_black", "2026-11-03T01"),
                           run("b", "renders", "2026-11-04T02"), run("b", "harness_error", "2026-11-05T01")])
    assert (e["name"], e["kind"], e["verdict"], e["exe"], e["tested"]) == ("Steam client", "launcher", "works", ["steam.exe"], "2026-11-04"), e
    e = launcher_entry(l, [run("a", "renders", "2026-11-04T01"), run("b", "content_black", "2026-11-04T02")])
    assert e["verdict"] == "works_with_notes" and e["notes"] == ["part of its window stays black in one of the setups we tried"], e
    e = launcher_entry(dict(l, default_variants=None), [run("z", "no_window", "2026-11-04T01"), run("y", "odd", "2026-11-04T02")])
    assert e["verdict"] == "doesnt_work_yet" and e["notes"] == ["it does not run yet", "no window appears"], e
    e = launcher_entry({"id": "s", "name": "Epic 1.0", "file": "Epic.MSI", "url": "https://x/get?os=win"}, [run("d", "renders", "2026-11-04T01")])
    assert (e["verdict"], e["notes"], e["reasons"], e["files"]) == ("works_with_notes", ["tested up to its sign-in page"], ["gaps"], ["epic.msi"]), e
    assert all(not INTERNAL.search(n) and not API_NAME.search(n) for n in LAUNCHER_NOTES.values())
    assert not publishable({"id": "s"}) and publishable({"licence": {"publish": "yes"}})
    assert store_reasons({"steam": {"appid": 240}}) == ["steam"] and store_reasons({}) == []

# The per-exe lists the controller once compiled in (include_str!), as (file, entry key, profile
# graphics key, check). Each entry becomes graphics of a title profile matched by exe name.
LEGACY_KEYS = (
    ("d3d12.json", "d3d12", "d3d12", lambda v: v in ("none", "wine"), "none or wine"),
    ("d3d-ec.json", "d3d_ec", "d3d_ec", lambda v: isinstance(v, bool), "true or false"),
    # d3d.json lists only fallbacks: "wine" (the controller read any other value as the default,
    # so it is skipped, not refused: `want` None)
    ("d3d.json", "d3d11", "d3d11", lambda v: v == "wine", None),
    ("d3d.json", "d3d9", "d3d9", lambda v: v == "wine", None),
    # A8_UNORM stored as R8 for the title (VMMATE_D3D_A8_R8; vmmate-compatdb profile.rs D3dA8)
    ("d3d.json", "d3d_a8", "d3d_a8", lambda v: v == "r8", "r8"),
    ("upscale.json", "upscale", "upscale", lambda v: v in ("off", "spatial", "temporal"), "off, spatial or temporal"),
    ("upscale.json", "scale", "upscale_scale",
     lambda v: isinstance(v, int) and not isinstance(v, bool) and 50 <= v <= 99, "a percentage of 50-99"),
    ("upscale.json", "filter", "present_filter",
     lambda v: isinstance(v, str) and v.strip().lower() in ("auto", "nearest", "linear", "bicubic"),
     "auto, nearest, linear or bicubic"),
)


def legacy_graphics(name, a):
    """The graphics of one entry of apps/compat/<name> (raises on a value the controller refuses)."""
    g = {}
    for file, key, field, ok, want in LEGACY_KEYS:
        if file != name or a.get(key) is None:
            continue
        val = a[key]
        if not ok(val) and want is None:
            continue
        if not ok(val):
            raise SystemExit(f"{name}: {a.get('exe')}: {key} must be {want}")
        g[field] = val.strip().lower() if field == "present_filter" else val
    # vmmate's d3d8/ddraw layers run on vmmate's Direct3D 9: a d3d9 fallback keeps Wine's layers
    # too (the controller's layer_default_with did so for d3d.json entries)
    if g.get("d3d9") == "wine":
        g.update(d3d8="wine", ddraw="wine")
    if "upscale_scale" in g and "upscale" not in g:
        raise SystemExit(f"{name}: {a.get('exe')}: scale needs upscale")
    return g


def legacy_list(name):
    p = os.path.join(ROOT, "apps", "compat", name)
    return load(p) if os.path.exists(p) else None


def generic_stems(src=None):
    """predict.rs GENERIC_STEMS (`src`: its text, tests): the exe names the controller never
    matches by name alone, so it skips an exe-only profile naming one (profile.rs check)."""
    if src is None:
        with open(PREDICT_RS, encoding="utf-8") as f:
            src = f.read()
    m = re.search(r"const GENERIC_STEMS: &\[&str\] = &\[(.*?)\];", src, re.S)
    stems = re.findall(r'"([a-z0-9_.-]+)"', m.group(1)) if m else []
    if not stems:
        raise SystemExit(f"build-compatdb: cannot read GENERIC_STEMS from {rel(PREDICT_RS)}")
    return frozenset(stems)


def legacy_profiles(sources, read=legacy_list, stems=None):
    """apps/compat/{d3d12,d3d-ec,d3d,upscale}.json entries as title profiles (their include_str!
    paths in the controller are gone; docs/designs/no-bottles.md §3.10). `read(name)`: a list's
    JSON, or None when it does not exist. An entry with a generic exe name (game.exe) is refused
    here, naming it: as an exe-only profile the controller would skip it."""
    stems = generic_stems() if stems is None else stems
    out = []
    for name in dict.fromkeys(f for f, *_ in LEGACY_KEYS):
        doc = read(name)
        if doc is None:
            continue
        for a in doc.get("apps", []):
            exe = exe_name(a.get("exe"))
            g = legacy_graphics(name, a)
            if not exe or not g:
                continue
            if exe.split(".", 1)[0] in stems:
                raise SystemExit(f"apps/compat/{name}: {a.get('exe')}: {exe} is a generic exe name, which never "
                                 "identifies a title by itself; write a profile in apps/compat/profiles/ that "
                                 "adds product, a store id or sha256")
            stem = re.sub(r"[^a-z0-9]+", "-", exe.rsplit(".", 1)[0]).strip("-") or "app"
            out.append({"id": f"title:{stem}", "match": {"exe": [exe]}, "graphics": g,
                        "why": str(a.get("why") or a.get("title") or f"listed in apps/compat/{name}")[:400],
                        "evidence": f"apps/compat/{name}"})
    return out


def check_profile(pr, today):
    pid = pr.get("id")
    if not isinstance(pid, str) or not re.fullmatch(r"(title|engine):[a-z0-9._:-]{1,90}", pid):
        raise SystemExit(f"profile id {pid!r}: title:<slug> or engine:<family>")
    extra = set(pr) - PROFILE_KEYS
    if extra:
        raise SystemExit(f"profile {pid}: unknown fields {sorted(extra)}")
    if not pr.get("why") or not pr.get("evidence"):
        raise SystemExit(f"profile {pid}: `why` and `evidence` are required")
    if pr.get("expires") and pr["expires"] < today:
        print(f"build-compatdb: warning: profile {pid} is past its review date {pr['expires']}", file=sys.stderr)


def match_exes(pr):
    return {str(e).strip().lower() for e in (pr.get("match") or {}).get("exe", [])}


def profiles(sources, own=None, read=legacy_list, since=None, values=None):
    """apps/compat/profiles/*.json (one profile per file, reviewed like code) + the legacy lists.
    Refuses a profile without why/evidence, with an unknown field, or with a duplicate id; warns
    about one past its `expires` review date. A legacy entry's graphics are folded into every
    title profile whose match.exe names its exe (the profile's own values win), and it stays an
    exe-only profile of its own unless one of those is exe-only too: the resolver applies the
    strongest match only, so a stronger hand-written profile would otherwise drop the fallback
    for its build. Two title profiles with the same match keys tie, and
    neither applies (resolve.rs), so they are refused. Each profile then gets its min_app_build from `since` (default
    KEY_SINCE) and `values` (default VALUE_SINCE). `own`: the profile files' JSON (tests)."""
    today = __import__("datetime").date.today().isoformat()
    if own is None:
        own = []
        for p in tracked(PROFILES):
            sources.append(rel(p))
            own.append(load(p))
    seen = {}
    merged = []
    for pr in own:
        check_profile(pr, today)
        if pr["id"] in seen:
            raise SystemExit(f"duplicate profile id {pr['id']}")
        seen[pr["id"]] = pr
        merged.append(pr)
    hand = list(merged)
    for lp in legacy_profiles(sources, read):
        exe = lp["match"]["exe"][0]
        hosts = [p for p in hand if p["id"].startswith("title:") and exe in match_exes(p)]
        for h in hosts:
            g = dict(lp["graphics"])
            g.update(h.get("graphics") or {})
            h["graphics"] = g
        if any(set(h.get("match") or {}) == {"exe"} for h in hosts):
            continue
        prev = seen.get(lp["id"])
        if prev is not None and any(prev is h for h in hosts):
            # a hand-written profile of this exe with a stronger key holds the legacy id: it took
            # the fallback above; the exe-only one for the other builds gets its own id
            lp = dict(lp, id=lp["id"] + "-legacy")
            prev = seen.get(lp["id"])
        if prev is None:
            check_profile(lp, today)
            seen[lp["id"]] = lp
            merged.append(lp)
            continue
        if prev in hand or prev.get("match") != lp["match"]:
            raise SystemExit(f"profile {lp['id']}: the legacy entry for {exe} maps to an id another profile has")
        g = dict(lp["graphics"])
        g.update(prev.get("graphics") or {})
        prev["graphics"] = g
    by_match = {}
    exe_only = {}
    for pr in merged:
        if not pr["id"].startswith("title:"):
            continue
        m = dict(pr.get("match") or {})
        if "exe" in m:
            m["exe"] = sorted(match_exes(pr))
        key = json.dumps(m, sort_keys=True)
        if key in by_match:
            raise SystemExit(f"profiles {by_match[key]} and {pr['id']} have the same match keys (a tie: neither applies)")
        by_match[key] = pr["id"]
        if set(m) == {"exe"}:
            for e in m["exe"]:
                if e in exe_only:
                    raise SystemExit(f"profiles {exe_only[e]} and {pr['id']} both match {e} by exe name alone (a tie: neither applies)")
                exe_only[e] = pr["id"]
    apply_builds(merged, since, values)
    merged.sort(key=lambda p: p["id"])
    return merged


def apply_builds(profs, since=None, values=None):
    """Every profile's min_app_build and keys (set_min_app_build), then a child takes its parent's build,
    to a fixed point (so the result does not depend on the profiles' order): resolve.rs reads a title
    profile with the profile it inherits, and an app that skips the parent would read the child with the
    built-in profile of that id instead. Refuses duplicate ids, and a parent that is not a profile of this
    DB or inherits itself (parse_all keeps depth 1 only). compatdb-sign.sh runs this on a DB's profiles."""
    for pr in profs:
        set_min_app_build(pr, since, values)
    by_id = {}
    for p in profs:
        if p["id"] in by_id:
            raise SystemExit(f"duplicate profile id {p['id']}")
        by_id[p["id"]] = p
    for p in profs:
        i = p.get("inherits")
        if i is not None and (i not in by_id or by_id[i].get("inherits") is not None):
            raise SystemExit(f"profile {p['id']}: inherits {i!r}: not a profile of this DB that inherits nothing "
                             "(every reader drops it)")
    changed = True
    while changed:
        changed = False
        for pr in profs:
            parent = by_id.get(pr.get("inherits"))
            if parent and parent.get("min_app_build", 0) > pr.get("min_app_build", 0):
                pr["min_app_build"] = parent["min_app_build"]
                pr["keys"] = sorted(set(pr.get("keys", [])) | set(parent["keys"]))
                changed = True
    for pr in profs:
        ks = pr.get("keys", [])
        if len(ks) > MAX_BUILDER_KEYS or any(len(k.encode("utf-8")) > MAX_BUILDER_KEY for k in ks):
            raise SystemExit(f"profile {pr['id']}: keys {ks} exceed the reader's bounds ({MAX_BUILDER_KEYS} keys of "
                             f"at most {MAX_BUILDER_KEY} bytes, profile.rs): split the profile")


def profile_keys(pr):
    """Every key path a profile uses: top-level fields, and match.*, graphics.*, args.* and dll.*."""
    out = set()
    for k, v in pr.items():
        out.add(k)
        if k in ("match", "graphics", "args") and isinstance(v, dict):
            out.update(f"{k}.{s}" for s in v)
        elif k == "dll" and isinstance(v, list):
            out.update(f"dll.{s}" for d in v if isinstance(d, dict) for s in d)
    return out


def profile_values(pr, values):
    """Every (key path, value) of the profile's enum-typed keys (the key paths `values` names)."""
    paths = {k for k, _ in values}
    g, dll, sw = pr.get("graphics"), pr.get("dll"), pr.get("switches")
    out = [(f"graphics.{k}", v) for k, v in (g.items() if isinstance(g, dict) else ())
           if f"graphics.{k}" in paths and not (v is None and f"graphics.{k}" in OPTION_FIELDS)]
    out += [("dll.mode", d["mode"]) for d in (dll if isinstance(dll, list) else ()) if isinstance(d, dict) and "mode" in d]
    out += [("switches", s) for s in (sw if isinstance(sw, list) else ())]
    return out


# a switch's free argument, checked as Switch::parse checks it (a switch the reader refuses is ignored,
# so the builder refuses it instead of shipping a dead setting)
SWITCH_ARGS = {
    "locale": lambda a: re.fullmatch(r"[A-Za-z][A-Za-z0-9-]{1,34}", a) is not None,
    "cpu_count": lambda a: re.fullmatch(r"\+?[0-9]+", a) is not None and 1 <= int(a) <= 64,
    "fps_cap": lambda a: re.fullmatch(r"\+?[0-9]+", a) is not None and 1 <= int(a) <= 1000,
}


def value_entry(path, v, values):
    """The VALUE_SINCE entry for one value (a switch with a free argument: its "kind:*"), or None."""
    if not isinstance(v, str):
        return None
    if (path, v) in values and not v.endswith(":*"):
        return (path, v)
    kind, sep, arg = v.partition(":")
    if path == "switches" and sep and (path, kind + ":*") in values and SWITCH_ARGS.get(kind, lambda a: False)(arg):
        return (path, kind + ":*")
    return None


# each profile field's JSON shape (profile.rs): a field of another shape fails every reader's parse
FIELD_SHAPES = {"match": dict, "graphics": dict, "args": dict, "dll": list, "runtimes": list, "switches": list,
                "id": str, "entry": str, "inherits": str, "engines": str, "why": str, "evidence": str, "expires": str,
                "launcher": bool, "mod_loaders": bool}
# the profile.rs top-level and graphics fields typed Option<_>, where serde reads null as unset
# (value_registry_selftest checks this list and FIELD_SHAPES against profile.rs)
OPTION_FIELDS = {"entry", "inherits", "engines", "launcher", "graphics", "args", "mod_loaders", "why", "evidence",
                 "expires", "graphics.d3d_ec", "graphics.upscale", "graphics.upscale_scale", "graphics.present_filter",
                 "graphics.d3d_a8", "graphics.perfmode"}


def check_shapes(pr):
    """Refuses a profile field whose JSON type is not profile.rs's (null only for an Option field), and a
    dll rule without a string name and a mode."""
    for k, t in FIELD_SHAPES.items():
        if k in pr and not isinstance(pr[k], t) and not (pr[k] is None and k in OPTION_FIELDS):
            raise SystemExit(f"profile {pr.get('id')!r}: {k} must be a JSON {t.__name__}")
    if not all(isinstance(d, dict) and isinstance(d.get("name"), str) and "mode" in d for d in pr.get("dll") or []):
        raise SystemExit(f"profile {pr.get('id')!r}: dll must be a list of objects with a name and a mode")
    if not all(isinstance(s, str) for s in (pr.get("switches") or []) + (pr.get("runtimes") or [])):
        raise SystemExit(f"profile {pr.get('id')!r}: switches and runtimes must be lists of strings")


def set_min_app_build(pr, since=None, values=None):
    """min_app_build = the newest registry build among the profile's keys and enum values, written
    (with those keys, a value as "path=value") only when above the v1.0 baseline; refuses a key or a
    value the registry lacks or marks None."""
    since = KEY_SINCE if since is None else since
    values = VALUE_SINCE if values is None else values
    check_shapes(pr)
    keys = profile_keys(pr)
    unknown = sorted(k for k in keys if k not in since)
    if unknown:
        raise SystemExit(f"profile {pr['id']}: {', '.join(unknown)} not in build-compatdb.py KEY_SINCE "
                         "(add each key with the first app build that reads it)")
    unread = sorted(k for k in keys if since[k] is None)
    if unread:
        raise SystemExit(f"profile {pr['id']}: {', '.join(unread)}: no released app build reads it yet "
                         "(KEY_SINCE None); an older controller would skip the whole profile")
    builds = {k: since[k] for k in keys}
    unknown, unread = [], []
    for path, v in profile_values(pr, values):
        e = value_entry(path, v, values)
        if e is None:
            unknown.append(f"{path} {v!r}")
        elif values[e] is None:
            unread.append(f"{path} {v!r}")
        elif path != "switches":
            builds[f"{path}={v}"] = values[e]
    if unknown:
        raise SystemExit(f"profile {pr['id']}: {', '.join(sorted(unknown))}: not a value in build-compatdb.py VALUE_SINCE "
                         "(a value profile.rs does not know, or add it with the first app build that reads it)")
    if unread:
        raise SystemExit(f"profile {pr['id']}: {', '.join(sorted(unread))}: no released app build reads this value yet "
                         "(VALUE_SINCE None); an older controller would skip the whole profile")
    need = max(builds.values())
    if need > V1_BASELINE_BUILD:
        pr["min_app_build"] = need
        pr["keys"] = sorted(k for k, b in builds.items() if b > V1_BASELINE_BUILD)


def overrides(sources):
    out = []
    for p in tracked(os.path.join(ROOT, "apps", "compat")):
        sources.append(rel(p))
        for a in load(p).get("apps", []):
            exe = exe_name(a.get("exe"))
            why = a.get("why") or a.get("note") or a.get("title")
            if exe and why:
                out.append({"exe": exe, "note": plain_note(str(why)[:200], "VMMate runs it with settings made for it")})
    return out


# AWACY status -> ours. Supported means the publisher enabled Linux/Proton only (a Linux .so module a
# Mac cannot load), so on vmmate it is blocked like Denied and Broken; Running/Planned stay untested.
AC_BLOCKED = {"Denied": "denied", "Broken": "broken", "Supported": "linux_only"}
# Not a reason to block: server-side checks (VAC, FairFight) run under Wine, and optional
# multiplayer-only clients (PunkBuster, third-party competitive platforms) leave single-player and
# ordinary servers playable (Crysis, F.E.A.R.). A title whose only anti-cheat is one of these is dropped.
AC_HARMLESS = {"VAC", "Valve Anti-Cheat", "FairFight", "PunkBuster", "Punkbuster", "ESL Wire",
               "FACEIT", "ESEA", "Esportal"}


def blocked_title(g):
    """One AWACY record -> our label entry, or None when nothing in it blocks the game on a Mac."""
    acs = [a for a in g.get("anticheats") or [] if a not in AC_HARMLESS]
    st = AC_BLOCKED.get(g.get("status"))
    if not st or not acs or not g.get("name"):
        return None
    t = {"name": g["name"], "anti_cheat": sorted(set(acs))[:8], "status": st}
    if g.get("steam") and str(g["steam"]).isdigit():
        t["steam"] = str(g["steam"])
    return t


def selftest():
    """The rules that decide what the shipped DB says (every run does them first). The rule tests run on
    fixture registries, never on the live KEY_SINCE/VALUE_SINCE builds, so setting real builds (the
    freeze: V1_BASELINE_BUILD, FIRST_READER_BUILD, graphics.d3d_a8) never breaks a build; the live
    registry gets only its own checks (its builds, and the same keys and values as profile.rs)."""
    assert gap_notes("an error message is up beside the main window: Foo; a message about the network is up "
                     "(the environment is offline): Foo") == [GAP["error_dialog"], GAP["network_notice"]]
    nxt = 202612011200
    a8 = "graphics.d3d_a8"
    with_registry({k: 0 for k in KEY_SINCE} | {a8: None}, {k: 0 for k in VALUE_SINCE}, 0, 0, rules_selftest)
    # registries the lead writes at and after the freeze: d3d_a8 read from the first reader build (the
    # baseline still 0), and every key at the v1.0 baseline
    for keys, base, first in (({k: 0 for k in KEY_SINCE} | {a8: nxt}, 0, nxt), ({k: nxt for k in KEY_SINCE}, nxt, nxt),
                              ({k: nxt for k in KEY_SINCE} | {a8: nxt + 1}, nxt, nxt - 1)):
        with_registry(keys, {k: base for k in VALUE_SINCE}, base, first, a8_registered_selftest)
    registry_builds_ok(registry_builds(KEY_SINCE, VALUE_SINCE), V1_BASELINE_BUILD, FIRST_READER_BUILD)
    rust = rust_profile_keys()
    assert rust == set(KEY_SINCE) | set(BUILDER_KEYS), f"KEY_SINCE and profile.rs differ: {sorted(rust ^ (set(KEY_SINCE) | set(BUILDER_KEYS)))}"
    value_registry_matches(VALUE_SINCE, rust_enum_values())


def with_registry(keys, values, baseline, first_reader, test):
    """Runs test() with these registry globals in place of the live ones (restored after, also on failure)."""
    global KEY_SINCE, VALUE_SINCE, V1_BASELINE_BUILD, FIRST_READER_BUILD
    live = KEY_SINCE, VALUE_SINCE, V1_BASELINE_BUILD, FIRST_READER_BUILD
    KEY_SINCE, VALUE_SINCE, V1_BASELINE_BUILD, FIRST_READER_BUILD = keys, values, baseline, first_reader
    try:
        test()
    finally:
        KEY_SINCE, VALUE_SINCE, V1_BASELINE_BUILD, FIRST_READER_BUILD = live


def a8_registered_selftest():
    """Once graphics.d3d_a8 has a build: the registry passes its build rules, every d3d_a8 case builds,
    and a profile carrying the key needs its build only when that is above the v1.0 baseline."""
    registry_builds_ok(registry_builds(KEY_SINCE, VALUE_SINCE), V1_BASELINE_BUILD, FIRST_READER_BUILD)
    b = KEY_SINCE["graphics.d3d_a8"]
    lists_read = lambda lists: lambda name: {"apps": lists[name]} if name in lists else None
    for own_, lists in A8_CASES + (([], {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),):
        got = profiles([], json.loads(json.dumps(own_)), lists_read(lists))
        assert any("d3d_a8" in (p.get("graphics") or {}) for p in got), got
        for p in got:
            if "d3d_a8" in (p.get("graphics") or {}) and b > V1_BASELINE_BUILD:
                assert p["min_app_build"] == b and "graphics.d3d_a8" in p["keys"], p
            elif max([KEY_SINCE[k] for k in profile_keys(p)]) <= V1_BASELINE_BUILD:
                assert "min_app_build" not in p and "keys" not in p, p


def rules_selftest():
    """The rule tests (on the fixture registry selftest installs)."""
    # apps are opt-in: only an explicit publish == "yes", and no record saying otherwise
    assert not publishable({}, {}, {})
    assert not publishable({"licence": "EULA accepted for local testing"}, {}, {})
    assert not publishable({"licence": {"publish": "no"}}, {}, {})
    assert publishable({}, {"licence": {"publish": "yes"}}, {})
    assert not publishable({"licence": {"publish": "yes"}}, {}, {"licence": {"publish": "internal"}})
    # optional multiplayer-only and server-side anti-cheats do not block (Crysis, F.E.A.R.)
    assert blocked_title({"name": "Crysis", "status": "Broken", "anticheats": ["PunkBuster"]}) is None
    assert blocked_title({"name": "X", "status": "Broken", "anticheats": ["FairFight", "VAC"]}) is None
    t = blocked_title({"name": "Y", "status": "Denied", "anticheats": ["PunkBuster", "BattlEye"], "steam": "1"})
    assert t == {"name": "Y", "anti_cheat": ["BattlEye"], "status": "denied", "steam": "1"}, t
    assert blocked_title({"name": "Z", "status": "Running", "anticheats": ["BattlEye"]}) is None
    launcher_selftest()
    legacy_selftest()


# profiles that carry graphics.d3d_a8: alone, merged into a host profile, or next to another legacy key
# of the same exe (own profiles, legacy lists)
A8_CASES = (
        ([{"id": "title:a8", "match": {"exe": ["a8.exe"]}, "graphics": {"d3d11": "wine"}, "why": "w", "evidence": "e"}],
         {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),
        ([{"id": "title:a8-gold", "match": {"exe": ["a8.exe"], "product": "A8"}, "dll": [{"name": "dinput8", "mode": "native,builtin"}],
           "why": "w", "evidence": "e"}],
         {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),
        ([], {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8", "d3d11": "wine"}]}),
        ([], {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}], "upscale.json": [{"exe": "a8.exe", "upscale": "spatial"}]}),
        ([], {"d3d12.json": [{"exe": "a8.exe", "d3d12": "none"}], "d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),
        ([{"id": "title:own", "match": {"exe": ["own.exe"]}, "graphics": {"d3d_a8": "r8"}, "args": {"append": ["-dx11"]},
           "why": "w", "evidence": "e"}], {}))


def legacy_selftest():
    """The per-exe lists' migration to title profiles (main's d3d.json and
    upscale.json keys joined d3d12.json / d3d-ec.json)."""
    lists = {
        "d3d.json": [{"exe": "C:\\Games\\Old.EXE", "d3d11": "wine", "d3d9": "wine", "why": "black screen"},
                     {"exe": "v.exe", "d3d11": "vmmate"}, {"exe": "n.exe", "d3d9": "wine"},
                     {"exe": "a8.exe", "d3d_a8": "r8"}],
        "upscale.json": [{"exe": "old.exe", "upscale": "temporal", "scale": 59},
                         {"exe": "pixel.exe", "filter": " Nearest "}, {"exe": "s.exe", "upscale": "spatial"}],
        "d3d12.json": [{"exe": "old.exe", "d3d12": "none"}],
        "d3d-ec.json": [],
    }
    def read(name):
        return {"apps": lists[name]} if name in lists else None
    got = {(p["id"], p["evidence"]): p["graphics"] for p in legacy_profiles([], read)}
    assert got == {
        ("title:old", "apps/compat/d3d12.json"): {"d3d12": "none"},
        ("title:old", "apps/compat/d3d.json"): {"d3d11": "wine", "d3d9": "wine", "d3d8": "wine", "ddraw": "wine"},
        ("title:n", "apps/compat/d3d.json"): {"d3d9": "wine", "d3d8": "wine", "ddraw": "wine"},
        ("title:a8", "apps/compat/d3d.json"): {"d3d_a8": "r8"},
        ("title:old", "apps/compat/upscale.json"): {"upscale": "temporal", "upscale_scale": 59},
        ("title:pixel", "apps/compat/upscale.json"): {"present_filter": "nearest"},
        ("title:s", "apps/compat/upscale.json"): {"upscale": "spatial"},
    }, got
    assert all(p["match"] == {"exe": ["old.exe"]} for p in legacy_profiles([], read) if p["id"] == "title:old")
    # values the controller refused are build errors now (they used to drop the entry silently)
    for name, a in (("upscale.json", {"exe": "b.exe", "upscale": "dlss"}),
                    ("upscale.json", {"exe": "c.exe", "upscale": "spatial", "scale": 120}),
                    ("upscale.json", {"exe": "c.exe", "scale": 60}),
                    ("upscale.json", {"exe": "l.exe", "filter": "lanczos"}),
                    ("d3d12.json", {"exe": "x.exe", "d3d12": "vkd3d"}),
                    ("d3d.json", {"exe": "y.exe", "d3d_a8": "a8"}),
                    ("d3d.json", {"exe": "y.exe", "d3d_a8": True})):
        try:
            legacy_graphics(name, a)
        except SystemExit:
            continue
        raise AssertionError(f"{name} {a} was accepted")
    # M3: a legacy fallback reaches a stronger hand-written profile of its exe too, and stays
    # exe-only for the other builds; an exe-only hand-written profile takes it alone
    def lists_read(lists):
        return lambda name: {"apps": lists[name]} if name in lists else None
    own = [{"id": "title:old-gold", "match": {"exe": ["Old.exe"], "product": "Old Gold"}, "graphics": {"d3d12": "wine"},
            "why": "w", "evidence": "e"},
           {"id": "title:other", "match": {"exe": ["other.exe"]}, "why": "w", "evidence": "e"}]
    got = {p["id"]: p for p in profiles([], own, lists_read({
        "d3d.json": [{"exe": "old.exe", "d3d11": "wine"}, {"exe": "other.exe", "d3d9": "wine"}],
        "d3d12.json": [{"exe": "old.exe", "d3d12": "none"}]}))}
    assert set(got) == {"title:old", "title:old-gold", "title:other"}, set(got)
    assert got["title:old-gold"]["graphics"] == {"d3d11": "wine", "d3d12": "wine"}, got["title:old-gold"]
    assert got["title:old"]["graphics"] == {"d3d11": "wine", "d3d12": "none"}, got["title:old"]
    assert got["title:other"]["graphics"] == {"d3d9": "wine", "d3d8": "wine", "ddraw": "wine"}
    # ties are refused: the same match keys, or one exe matched by exe name alone twice
    for bad in ([{"id": "title:a", "match": {"exe": ["x.exe"], "product": "X"}, "why": "w", "evidence": "e"},
                 {"id": "title:b", "match": {"product": "X", "exe": ["X.EXE"]}, "why": "w", "evidence": "e"}],
                [{"id": "title:a", "match": {"exe": ["x.exe", "y.exe"]}, "why": "w", "evidence": "e"},
                 {"id": "title:b", "match": {"exe": ["y.exe"]}, "why": "w", "evidence": "e"}]):
        try:
            profiles([], bad, lists_read({}))
        except SystemExit:
            continue
        raise AssertionError(f"tie accepted: {bad}")
    # A hand-written profile holding the legacy id, naming that exe and adding a stronger
    # key, takes the fallback; the exe-only fallback for the other builds stays under its own id
    got = {p["id"]: p for p in profiles([], [{"id": "title:old", "match": {"exe": ["old.exe"], "product": "Old"},
                                              "graphics": {"d3d12": "wine"}, "why": "w", "evidence": "e"}],
                                        lists_read({"d3d.json": [{"exe": "old.exe", "d3d11": "wine"}],
                                                    "d3d12.json": [{"exe": "old.exe", "d3d12": "none"}]}))}
    assert set(got) == {"title:old", "title:old-legacy"}, set(got)
    assert got["title:old"]["graphics"] == {"d3d11": "wine", "d3d12": "wine"}, got["title:old"]
    assert got["title:old-legacy"]["match"] == {"exe": ["old.exe"]}, got["title:old-legacy"]
    assert got["title:old-legacy"]["graphics"] == {"d3d11": "wine", "d3d12": "none"}, got["title:old-legacy"]
    # A generic exe name in a legacy list fails here, naming the list and the entry; the
    # names come from the controller's own list (regex-read: this checks the read still works)
    stems = generic_stems()
    assert {"game", "launcher", "setup"} <= stems, sorted(stems)
    assert generic_stems('const GENERIC_STEMS: &[&str] = &[\n    "a",\n    "b",\n];') == {"a", "b"}
    try:
        legacy_profiles([], lists_read({"d3d.json": [{"exe": "C:\\x\\Game.exe", "d3d11": "wine"}]}))
    except SystemExit as e:
        assert "apps/compat/d3d.json" in str(e) and "game.exe" in str(e), e
    else:
        raise AssertionError("generic legacy exe accepted")
    # a legacy entry whose id a hand-written profile of another exe holds is refused
    try:
        profiles([], [{"id": "title:old", "match": {"exe": ["new.exe"]}, "why": "w", "evidence": "e"}],
                 lists_read({"d3d.json": [{"exe": "old.exe", "d3d11": "wine"}]}))
    except SystemExit:
        pass
    else:
        raise AssertionError("legacy id collision accepted")
    # graphics.d3d_a8 while no released build reads it (KEY_SINCE None): refused
    # alone, merged into a host profile, or next to another legacy key of the same exe
    a8_cases = A8_CASES
    for own_, lists in a8_cases + (([], {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),):
        try:
            profiles([], json.loads(json.dumps(own_)), lists_read(lists))
        except SystemExit:
            continue
        raise AssertionError(f"d3d_a8 accepted while no build reads it: {own_} {lists}")
    key_registry_selftest(a8_cases, lists_read)


def key_registry_selftest(a8_cases, lists_read):
    """min_app_build from KEY_SINCE: the max over a profile's keys, legacy keys merged into a host
    profile included; unknown keys and hand-set builder keys refused; the registry matches profile.rs."""
    nxt, later = 202612011200, 202701011200
    since = dict(KEY_SINCE, **{"graphics.d3d_a8": nxt})
    # once a build reads d3d_a8, each of the cases above builds, and every profile carrying the key
    # (the host profile it was merged into too) needs that build; the others need nothing
    for own_, lists in a8_cases + (([], {"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}),):
        got = profiles([], json.loads(json.dumps(own_)), lists_read(lists), since)
        for p in got:
            if "d3d_a8" in (p.get("graphics") or {}):
                assert p["min_app_build"] == nxt and p["keys"] == ["graphics.d3d_a8"], p
            else:
                assert "min_app_build" not in p and "keys" not in p, p
        assert any("min_app_build" in p for p in got), got
    host = {p["id"]: p for p in profiles([], [{"id": "title:a8", "match": {"exe": ["a8.exe"]}, "graphics": {"d3d11": "wine"},
                                                 "dll": [{"name": "dinput8", "mode": "native,builtin"}], "why": "w", "evidence": "e"}],
                                             lists_read({"d3d.json": [{"exe": "a8.exe", "d3d_a8": "r8"}]}), since)}
    assert set(host) == {"title:a8"}, host
    assert host["title:a8"]["graphics"] == {"d3d11": "wine", "d3d_a8": "r8"}, host
    assert host["title:a8"]["min_app_build"] == nxt, host
    # the max over keys, sub-keys included; keys at the baseline are not listed
    since2 = dict(since, **{"dll.mode": later})
    pr = {"id": "title:m", "match": {"exe": ["m.exe"]}, "graphics": {"d3d_a8": "r8", "d3d11": "wine"},
          "dll": [{"name": "d3d9", "mode": "builtin"}], "why": "w", "evidence": "e"}
    set_min_app_build(pr, since2)
    assert pr["min_app_build"] == later and pr["keys"] == ["dll.mode", "graphics.d3d_a8"], pr
    plain = {"id": "title:p", "match": {"exe": ["p.exe"]}, "graphics": {"d3d11": "wine"}, "why": "w", "evidence": "e"}
    set_min_app_build(plain, since2)
    assert "min_app_build" not in plain, plain
    # a child of a gated parent needs the parent's build too
    fam = {p["id"]: p for p in profiles([], [
        {"id": "title:base", "match": {"exe": ["b.exe"]}, "graphics": {"d3d_a8": "r8"}, "why": "w", "evidence": "e"},
        {"id": "title:kid", "inherits": "title:base", "match": {"exe": ["k.exe"]}, "why": "w", "evidence": "e"}],
        lists_read({}), since)}
    assert fam["title:kid"]["min_app_build"] == nxt and fam["title:kid"]["keys"] == ["graphics.d3d_a8"], fam
    # a key the registry lacks, and a hand-set builder key, are refused
    for bad in ({"id": "title:u", "match": {"exe": ["u.exe"]}, "graphics": {"d3d_zz": "on"}, "why": "w", "evidence": "e"},
                {"id": "title:u", "match": {"exe": ["u.exe"], "itch": ["x"]}, "why": "w", "evidence": "e"},
                {"id": "title:u", "match": {"exe": ["u.exe"]}, "min_app_build": 1, "why": "w", "evidence": "e"},
                {"id": "title:u", "match": {"exe": ["u.exe"]}, "keys": [], "why": "w", "evidence": "e"}):
        try:
            profiles([], [bad], lists_read({}), since)
        except SystemExit:
            continue
        raise AssertionError(f"accepted: {bad}")
    # the registry names exactly the fields profile.rs deserialises (renames applied), builder keys aside
    rust = rust_profile_keys()
    reg = set(KEY_SINCE) | set(BUILDER_KEYS)
    assert rust == reg, f"KEY_SINCE and profile.rs differ: only in profile.rs {sorted(rust - reg)}, only in KEY_SINCE {sorted(reg - rust)}"
    registry_builds_ok(registry_builds(KEY_SINCE, VALUE_SINCE), V1_BASELINE_BUILD, FIRST_READER_BUILD)
    # the build rules on registries the lead may write: each bad one is refused
    a8 = "graphics.d3d_a8"
    for since_, base, first in ((dict(KEY_SINCE, **{a8: nxt}), 0, 0),
                                (dict(KEY_SINCE, **{a8: nxt}), 0, nxt + 1),
                                ({k: 0 if v is not None else v for k, v in KEY_SINCE.items()} | {a8: 5}, 10, 1),
                                (KEY_SINCE, nxt, 0),
                                (KEY_SINCE, nxt, nxt + 1)):
        try:
            registry_builds_ok(since_, base, first)
        except AssertionError:
            continue
        raise AssertionError(f"registry accepted: baseline {base}, first reader {first}, {a8} {since_[a8]}")
    for since_, base, first in ((KEY_SINCE, 0, 0), (dict(KEY_SINCE, **{a8: nxt}), 0, nxt),
                                ({k: nxt for k in KEY_SINCE}, nxt, nxt - 1)):
        registry_builds_ok(since_, base, first)
    value_registry_selftest(lists_read)


def registry_builds(since, values):
    """KEY_SINCE and VALUE_SINCE as one table of builds (a value as "path=value"), for registry_builds_ok."""
    return dict(since, **{f"{k}={v}": b for (k, v), b in values.items()})


def value_registry_selftest(lists_read):
    """min_app_build over values (VALUE_SINCE): a value read from a later build raises the profile's
    build, an unknown or unread value is refused, and the table holds exactly profile.rs's enum values."""
    nxt, later = 202612011200, 202701011200
    vals = VALUE_SINCE | {("graphics.d3d12", "metal"): nxt, ("switches", "teleport:on"): later, ("dll.mode", "hybrid"): nxt}
    def build(pr, values=vals, since=KEY_SINCE):
        pr = dict(pr, id="title:v", match={"exe": ["v.exe"]}, why="w", evidence="e")
        set_min_app_build(pr, since, values)
        return pr.get("min_app_build"), pr.get("keys")
    assert build({"graphics": {"d3d12": "metal"}}) == (nxt, ["graphics.d3d12=metal"])
    assert build({"graphics": {"d3d12": "wine", "d3d11": "vmmate"}}) == (None, None)
    # a switch read from a later build never gates (resolve.rs drops an unknown switch alone)
    assert build({"graphics": {"d3d12": "metal"}, "switches": ["teleport:on", "hud"]}) == (nxt, ["graphics.d3d12=metal"])
    assert build({"switches": ["teleport:on"]}) == (None, None)
    assert build({"graphics": {"upscale": None, "present_filter": None, "d3d11": "wine"}}) == (None, None)
    assert build({"graphics": {"upscale": None}, "dll": [], "switches": [], "inherits": None}) == (None, None)
    assert build({"dll": [{"name": "d3d9", "mode": "builtin"}, {"name": "dinput8", "mode": "hybrid"}]}) == \
        (nxt, ["dll.mode=hybrid"])
    assert build({"switches": ["locale:ja-JP", "cpu_count:4", "cpu_count:+4", "cpu_count:64", "fps_cap:1000", "fps_cap:+60",
                               "windows_version:win7"]}) == (None, None)
    # a value newer than its key: the newest of the two
    assert build({"graphics": {"d3d12": "metal"}}, since=dict(KEY_SINCE, **{"graphics.d3d12": later})) == \
        (later, ["graphics.d3d12", "graphics.d3d12=metal"])
    # a child of a value-gated parent needs the parent's build, whatever order the profiles come in
    fam = [{"id": "title:k", "inherits": "title:b", "match": {"exe": ["k.exe"]}, "graphics": {"upscale": "off"},
            "why": "w", "evidence": "e"},
           {"id": "title:b", "match": {"exe": ["b.exe"]}, "graphics": {"d3d12": "metal"}, "why": "w", "evidence": "e"}]
    for order in (fam, fam[::-1]):
        got = {p["id"]: (p.get("min_app_build"), p.get("keys")) for p in profiles([], json.loads(json.dumps(order)),
                                                                                 lists_read({}), None, vals)}
        assert got == {"title:b": (nxt, ["graphics.d3d12=metal"]), "title:k": (nxt, ["graphics.d3d12=metal"])}, got
    # a chain (g -> k -> b) and an unknown parent are refused: parse_all keeps depth 1 only
    for bad in (fam + [{"id": "title:g", "inherits": "title:k", "match": {"exe": ["g.exe"]}, "why": "w", "evidence": "e"}],
                [{"id": "title:o", "inherits": "title:none", "match": {"exe": ["o.exe"]}, "why": "w", "evidence": "e"}]):
        try:
            profiles([], json.loads(json.dumps(bad)), lists_read({}), None, vals)
        except SystemExit:
            continue
        raise AssertionError(f"inherits accepted: {bad}")
    # unknown values (serde's names are exact) and values no build reads yet are refused
    for g in ({"graphics": {"d3d12": "vkd3d"}}, {"graphics": {"d3d11": "metal"}}, {"graphics": {"d3d12": True}},
              {"graphics": {"present_filter": "Nearest"}}, {"graphics": {"upscale": "dlss"}},
              {"dll": [{"name": "x", "mode": "native, builtin"}]}, {"switches": ["teleport:on"]},
              {"switches": ["hud:on"]}, {"switches": ["windows_version:win11"]}, {"switches": [3]},
              {"switches": ["cpu_count:0"]}, {"switches": ["cpu_count:65"]}, {"switches": ["fps_cap:5000"]},
              {"switches": ["fps_cap:+"]}, {"switches": ["cpu_count:-4"]}, {"switches": ["locale:"]}, {"switches": ["locale:*"]}, {"switches": ["hud:*"]},
              {"switches": ["locale:j"]}, {"switches": {"teleport:on": 1}}, {"switches": "hud"},
              {"graphics": ["d3d12"]}, {"dll": {"name": "d3d9", "mode": "hybrid"}}, {"dll": ["d3d9"]},
              {"launcher": "yes"}, {"runtimes": [1]}, {"dll": None}, {"switches": None}, {"runtimes": None},
              {"graphics": {"d3d12": None}}, {"graphics": {"d3d11": None}}, {"dll": [{"name": "d3d9"}]},
              {"dll": [{"mode": "builtin"}]}):
        try:
            build(g, VALUE_SINCE)
        except SystemExit:
            continue
        raise AssertionError(f"unknown value accepted: {g}")
    try:
        build({"graphics": {"d3d12": "metal"}}, vals | {("graphics.d3d12", "metal"): None})
    except SystemExit:
        pass
    else:
        raise AssertionError("a value no build reads (None) was accepted")
    # too many gated keys for the reader's Profile.keys bounds: refused, not shipped to fail its check
    many = VALUE_SINCE | {("dll.mode", f"m{i}"): nxt for i in range(MAX_BUILDER_KEYS + 1)}
    try:
        profiles([], [{"id": "title:many", "match": {"exe": ["m.exe"]},
                       "dll": [{"name": f"d{i}", "mode": f"m{i}"} for i in range(MAX_BUILDER_KEYS + 1)],
                       "why": "w", "evidence": "e"}], lists_read({}), None, many)
    except SystemExit:
        pass
    else:
        raise AssertionError("keys above the reader's bounds accepted")
    # OPTION_FIELDS and FIELD_SHAPES name profile.rs's fields: the Option ones, and every top-level one
    fields = rust_profile_fields()
    opt = {k for k, t in fields.items() if t.startswith("Option<") and ("." not in k or k.startswith("graphics."))
           and k not in BUILDER_KEYS}
    assert OPTION_FIELDS == opt, f"OPTION_FIELDS and profile.rs differ: {sorted(OPTION_FIELDS ^ opt)}"
    top = {k for k in fields if "." not in k} - set(BUILDER_KEYS)
    assert set(FIELD_SHAPES) == top, f"FIELD_SHAPES and profile.rs differ: {sorted(set(FIELD_SHAPES) ^ top)}"
    # the table is profile.rs's enums, value by value: equal, and dropping or adding any one entry fails
    rust = rust_enum_values()
    value_registry_matches(VALUE_SINCE, rust)
    for e in VALUE_SINCE:
        try:
            value_registry_matches({k: b for k, b in VALUE_SINCE.items() if k != e}, rust)
        except AssertionError:
            continue
        raise AssertionError(f"VALUE_SINCE without {e} passed")
    try:
        value_registry_matches(VALUE_SINCE | {("graphics.d3d12", "metal"): nxt}, rust)
    except AssertionError:
        pass
    else:
        raise AssertionError("a VALUE_SINCE value profile.rs lacks passed")
    # the build rules cover values too: a value build above 0 needs FIRST_READER_BUILD
    try:
        registry_builds_ok(registry_builds(KEY_SINCE, vals), 0, 0)
    except AssertionError:
        pass
    else:
        raise AssertionError("a value build without FIRST_READER_BUILD passed")


def value_registry_matches(values, rust):
    """VALUE_SINCE's (key path, value) pairs are exactly profile.rs's (raises AssertionError)."""
    reg = set(values)
    free = {v.split(":", 1)[0] for k, v in values if k == "switches" and v.endswith(":*")}
    assert free <= set(SWITCH_ARGS), f"switches {sorted(free - set(SWITCH_ARGS))}: no SWITCH_ARGS check (as Switch::parse)"
    assert reg == rust, f"VALUE_SINCE and profile.rs differ: only in profile.rs {sorted(rust - reg)}, only in VALUE_SINCE {sorted(reg - rust)}"


def registry_builds_ok(since, baseline, first_reader):
    """The registry's builds against V1_BASELINE_BUILD and FIRST_READER_BUILD (raises AssertionError)."""
    assert all(v is None or (isinstance(v, int) and not isinstance(v, bool) and v >= baseline) for v in since.values()), \
        "a KEY_SINCE build below V1_BASELINE_BUILD"
    assert baseline == 0 or 0 < first_reader <= baseline, \
        f"V1_BASELINE_BUILD {baseline} needs FIRST_READER_BUILD set and at most it ({first_reader})"
    assert first_reader > 0 or not any(v for v in since.values()), \
        "a KEY_SINCE build above 0 needs FIRST_READER_BUILD set (the first build with the per-profile reader)"
    assert all(v is None or v == 0 or v >= first_reader for v in since.values()), \
        "a KEY_SINCE build older than the first build with the per-profile reader"


# profile.rs struct -> its key prefix in KEY_SINCE
RUST_STRUCTS = {"Profile": "", "Match": "match.", "Graphics": "graphics.", "Args": "args.", "DllRule": "dll."}


def profile_rs():
    return open(os.path.join(ROOT, "crates", "vmmate-compatdb", "src", "profile.rs"), encoding="utf-8").read()


def rust_profile_keys():
    """The serde field names of the profile structs in crates/vmmate-compatdb/src/profile.rs."""
    return set(rust_profile_fields())


def rust_profile_fields():
    """Each profile struct field's key path (serde name, renames applied) -> its Rust type."""
    src = profile_rs()
    out = {}
    for name, prefix in RUST_STRUCTS.items():
        m = re.search(r"pub struct " + name + r" \{\n(.*?)\n\}", src, re.S)
        assert m, f"profile.rs: no struct {name}"
        rename = None
        for line in m.group(1).splitlines():
            s = line.strip()
            if s.startswith("//") or not s:
                continue
            if s.startswith("#["):
                assert "skip" not in s and "alias" not in s and "flatten" not in s, f"profile.rs {name}: {s} (teach rust_profile_keys)"
                r = re.search(r'rename = "([a-z0-9_]+)"', s)
                rename = r.group(1) if r else rename
                continue
            f = re.fullmatch(r"pub ([a-z0-9_]+): (.*),", s)
            assert f, f"profile.rs {name}: a field line rust_profile_keys cannot read: {s}"
            out[prefix + (rename or f.group(1))] = f.group(2)
            rename = None
    return out


# the enums profile.rs has (review: §0 counts 10, VKF1 added VkFeatures); a new one needs a line in rust_enum_values
RUST_ENUMS = ("Renderer", "D3d12Choice", "Upscale", "PerfMode", "D3dA8", "PresentFilter", "DllMode", "WinVersion", "SyncMode",
              "VkFeatures", "ScreenDpi", "DesktopScale", "Switch")


def rust_enum_variants(src, name):
    """The serde names of a unit-variant enum's variants (rename_all = "snake_case" or per-variant renames)."""
    m = re.search(r"((?:#\[[^\n]*\]\n)*)pub enum " + name + r" \{\n(.*?)\n\}", src, re.S)
    assert m, f"profile.rs: no enum {name}"
    attrs = m.group(1)
    assert "untagged" not in attrs and "alias" not in m.group(2), f"profile.rs {name}: teach rust_enum_variants"
    snake = 'rename_all = "snake_case"' in attrs
    out, rename = [], None
    for line in m.group(2).splitlines():
        s = line.strip()
        if not s or s.startswith("//") or s == "#[default]":
            continue
        if s.startswith("#["):
            r = re.fullmatch(r'#\[serde\(rename = "([^"]+)"\)\]', s)
            assert r, f"profile.rs {name}: {s} (teach rust_enum_variants)"
            rename = r.group(1)
            continue
        v = re.fullmatch(r"([A-Z][A-Za-z0-9]*),", s)
        assert v, f"profile.rs {name}: a variant line rust_enum_variants cannot read: {s}"
        assert rename or snake, f"profile.rs {name}: {s} has no serde name"
        out.append(rename or re.sub(r"(?<!^)([A-Z])", r"_\1", v.group(1)).lower())
        rename = None
    return out


def rust_enum_values():
    """Every (key path, value) profile.rs reads as an enum: struct fields typed by one of its enums,
    and the switch texts Switch::parse accepts ("kind:*" for a free argument)."""
    src = profile_rs()
    found = set(re.findall(r"^pub enum ([A-Za-z0-9]+)", src, re.M))
    assert found == set(RUST_ENUMS), f"profile.rs enums {sorted(found)} (teach rust_enum_values: {sorted(found ^ set(RUST_ENUMS))})"
    out, used = set(), set()
    for path, ty in rust_profile_fields().items():
        inner = re.fullmatch(r"(?:Option|Vec)<(.*)>", ty)
        inner = inner.group(1) if inner else ty
        if inner in RUST_ENUMS:
            out.update((path, v) for v in rust_enum_variants(src, inner))
            used.add(inner)
    body = re.search(r"pub fn parse\(s: &str\) -> Option<Switch> \{\n(.*?)\n    \}\n", src, re.S)
    assert body, "profile.rs: no Switch::parse"
    texts = set()
    for kind, arg in re.findall(r'^\s*\("([a-z0-9_]+)", (None|Some\([^)]*\))\)', body.group(1), re.M):
        lit = re.fullmatch(r'Some\("([^"]+)"\)', arg)
        texts.add(kind if arg == "None" else f"{kind}:{lit.group(1)}" if lit else f"{kind}:*")
    assert texts, "profile.rs: Switch::parse has no arm rust_enum_values can read"
    # the switch kinds Switch::kind names, and the enums behind windows_version and sync, all appear
    kinds = set(re.findall(r'Switch::[A-Za-z]+(?:\(_\))? => "([a-z0-9_]+)"', src))
    assert kinds == {t.split(":", 1)[0] for t in texts}, f"Switch::kind {sorted(kinds)} and Switch::parse differ"
    for enum, kind in (("WinVersion", "windows_version"), ("SyncMode", "sync"), ("VkFeatures", "vk_features"),
                       ("ScreenDpi", "screen_dpi"), ("DesktopScale", "desktop_scale")):
        want = {f"{kind}:{v}" for v in rust_enum_variants(src, enum)}
        assert want == {t for t in texts if t.startswith(kind + ":")}, f"profile.rs {enum} and Switch::parse differ"
        used.add(enum)
    out.update(("switches", t) for t in texts)
    used.add("Switch")
    assert used == set(RUST_ENUMS), f"profile.rs enums no key reads: {sorted(set(RUST_ENUMS) - used)}"
    return out


def anti_cheat_titles(sources):
    p = os.path.join(ROOT, "docs", "compat", "awacy", "games-min.json")
    sources.append(rel(p))
    out, seen = [], set()
    for g in load(p)["games"]:
        t = blocked_title(g)
        if t is None or t["name"].lower() in seen:
            continue
        seen.add(t["name"].lower())
        out.append(t)
    out.sort(key=lambda t: t["name"].lower())
    return out


def build(version=None):
    sources = []
    entries, kinds = compat_entries(sources)
    by_id = {e["id"]: e for e in entries}
    for g in game_entries(sources):
        e = by_id.get(g["id"])
        if e is None:
            entries.append(g)
            continue
        # tested by both suites (an app suite game): one entry; the app run's verdict stands, the game's card joins it
        e["api"] = e["api"] or g["api"]
        if g.get("card") and e.get("category") == "game":
            e["card"] = g["card"]
        for k in ("exe", "files", "sha256"):
            e[k] = sorted(set(e[k]) | set(g[k]))
    entries += launcher_entries(sources)
    ovr = overrides(sources)
    for o in ovr:
        for e in entries:
            if o["exe"] in e["exe"] and o["note"] not in e["notes"]:
                e["notes"].append(o["note"])
    entries.sort(key=lambda e: (e["kind"], e["id"]))
    seen = set()
    for e in entries:
        if e["id"] in seen:
            raise SystemExit(f"duplicate entry id {e['id']}")
        seen.add(e["id"])
    dates = sorted(e["tested"] for e in entries if e["tested"])
    newest = dates[-1] if dates else None
    if version is None:
        version = int(newest.replace("-", "")) * 100 + REVISION if newest else 0
    ac = anti_cheat_titles(sources)
    profs = profiles(sources)
    db = {"format": FORMAT, "profiles": profs, "version": version, "generated_from": sorted(set(sources)), "newest_result": newest,
          "anti_cheat_titles": ac,
          "installer_kinds": dict(sorted(kinds.items())), "overrides": ovr, "entries": entries}
    return json.dumps(db, indent=1, sort_keys=True, ensure_ascii=False, allow_nan=False) + "\n"



# The known-issue table (crates/vmmate-compatdb/data/known-issues.json, known.rs):
# a row's suggested profile setting must be one the registry above says a released controller reads
# (KEY_SINCE / VALUE_SINCE not None), so the table never suggests a key or value no build applies.
KNOWN = os.path.join(ROOT, "crates", "vmmate-compatdb", "data", "known-issues.json")
KNOWN_FORMAT = 1
# keys whose value is free (bool or number) rather than one of VALUE_SINCE's enum values
KNOWN_FREE = {"graphics.d3d_ec": lambda v: v in ("true", "false"),
              "graphics.upscale_scale": lambda v: re.fullmatch(r"[0-9]{1,3}", v) is not None and 50 <= int(v) <= 99}
# known.rs invalid(): the pattern rules (kinds, normalised module names, rva, breadth)
KNOWN_KINDS = {"windows", "host", "dotnet", "java", "delphi"}
KNOWN_EXTS = (".dll", ".exe", ".sys", ".drv", ".ocx", ".so", ".dylib", ".bpl")
KNOWN_FIELDS = ("kind", "exception", "detail", "module", "frame", "program")


def known_pattern_problem(m):
    """Why a row's match is refused (known.rs invalid()), or None."""
    if not isinstance(m, dict) or set(m) - set(KNOWN_FIELDS) - {"rva"}:
        return "match: an object of kind, exception, detail, module, rva, frame, program"
    for k in KNOWN_FIELDS:
        v = m.get(k)
        if v is not None and (not isinstance(v, str) or not 1 <= len(v) <= 128 or any(ord(c) < 32 or ord(c) == 127 for c in v)):
            return f"match.{k}: 1-128 characters"
    if m.get("kind") is not None and m["kind"] not in KNOWN_KINDS:
        return f"match.kind: unknown kind {m['kind']!r}"
    mod = m.get("module")
    if mod is not None and (re.fullmatch(r"[a-z0-9_.-]{1,64}", mod) is None or mod == "unknown"
                            or set(mod) == {"_"} or any(mod.endswith(e) and len(mod) > len(e) for e in KNOWN_EXTS)):
        return f"match.module: {mod!r} is not a normalised module name"
    if "rva" in m:
        r = m["rva"]
        if mod is None:
            return "match.rva needs match.module"
        def num(b):
            if isinstance(b, int) and not isinstance(b, bool) and b >= 0:
                return b
            if isinstance(b, str) and re.fullmatch(r"0x[0-9a-fA-F]{1,16}", b):
                return int(b, 16)
            return None
        if not isinstance(r, list) or len(r) != 2 or None in (num(r[0]), num(r[1])) or num(r[0]) > num(r[1]):
            return "match.rva: [lo, hi] with lo <= hi, numbers or 0x strings"
    stub = m.get("exception") == "stub" and m.get("detail") is not None
    if not (mod is not None or m.get("frame") is not None or stub or (m.get("program") is not None and m.get("exception") is not None)):
        return "match: needs a module, a frame, a stub's function, or a program with an exception"
    if m.get("program") is not None and not m["program"].rstrip("*"):
        return "match.program: a name or a prefix with '*'"
    return None


def check_known_rows(table):
    """The problems of a known-issue table (a list of strings; empty when it is fine)."""
    bad = []
    if not isinstance(table, dict) or table.get("format") != KNOWN_FORMAT:
        return [f"format must be {KNOWN_FORMAT}"]
    seen = set()
    for n, row in enumerate(table.get("issues", [])):
        rid = row.get("id") if isinstance(row, dict) else None
        if rid is None:
            bad.append(f"row {n}: no id")
            continue
        if rid in seen:
            bad.append(f"{rid}: duplicate id")
        seen.add(rid)
        why = known_pattern_problem(row.get("match"))
        if why:
            bad.append(f"{rid}: {why}")
        sug = row.get("profile")
        if sug is None:
            continue
        if not isinstance(sug, dict) or not isinstance(sug.get("key"), str) or not isinstance(sug.get("value"), str):
            bad.append(f"{rid}: profile is {{key, value}} with string fields")
            continue
        key, value = sug["key"], sug["value"]
        if key != "switches" and (not key.startswith("graphics.") or KEY_SINCE.get(key) is None):
            bad.append(f"{rid}: profile key {key!r} has no released reader (KEY_SINCE)")
        elif key in KNOWN_FREE:
            if not KNOWN_FREE[key](value):
                bad.append(f"{rid}: {key}={value!r} is outside what profile.rs reads")
        else:
            entry = value_entry(key, value, VALUE_SINCE)
            if entry is None or VALUE_SINCE.get(entry) is None:
                bad.append(f"{rid}: {key}={value!r} is not in VALUE_SINCE (or has no build)")
    return bad


def check_known():
    with open(KNOWN, encoding="utf-8") as f:
        bad = check_known_rows(json.load(f))
    if bad:
        raise SystemExit("build-compatdb: " + rel(KNOWN) + ": " + "; ".join(bad))


def known_selftest():
    row = lambda rid, key, value: {"id": rid, "match": {"module": "m"}, "note": "n", "profile": {"key": key, "value": value}}
    assert check_known_rows({"format": 1, "issues": [row("u", "graphics.upscale_scale", "067")]}) == []
    ok = {"format": 1, "issues": [row("a", "graphics.d3d11", "wine"), row("b", "switches", "cpu_count:4"),
                                  row("c", "graphics.d3d_ec", "true"), row("e", "graphics.upscale_scale", "67"), {"id": "d", "match": {"module": "m"}, "note": "n"}]}
    assert check_known_rows(ok) == [], check_known_rows(ok)
    for bad in (row("x", "graphics.d3d11", "vulkan"), row("x", "graphics.d3d_a8", "r8"), row("x", "args.append", "-x"),
                row("x", "switches", "nope"), row("x", "graphics.d3d_ec", "yes"), row("x", "switches", "cpu_count:*"),
                row("x", "switches", "cpu_count:999"), row("x", "graphics.upscale_scale", "20"),
                {"id": "x", "match": {"module": "m"}, "note": "n", "profile": "graphics.d3d11=wine"}):
        assert len(check_known_rows({"format": 1, "issues": [bad]})) == 1, bad
    assert check_known_rows({"format": 2, "issues": []}) != []
    two = {"id": "a", "match": {"module": "m"}, "note": "n"}
    assert len(check_known_rows({"format": 1, "issues": [two, dict(two)]})) == 1
    for m in ({"program": "x.exe"}, {"exception": "access_violation"}, {"kind": "windows"}, {"module": "LibCef.DLL"},
              {"module": "libcef.dll"}, {"rva": [1, 2]}, {"module": "a", "rva": [3, 2]}, {"module": "a", "rva": ["12", "0x"]},
              {"kind": "linux", "module": "a"}, {"module": "a", "future": 1}, {"program": "*", "exception": "x"}):
        assert len(check_known_rows({"format": 1, "issues": [{"id": "x", "match": m, "note": "n"}]})) == 1, m
    for m in ({"exception": "stub", "detail": "a.dll.f"}, {"exception": "delphi", "program": "treesize*"},
              {"module": "libcef", "rva": ["0x123450", "0x123450"]}, {"frame": "app+0x1"}):
        assert check_known_rows({"format": 1, "issues": [{"id": "x", "match": m, "note": "n"}]}) == [], m


def main(argv):
    version = None
    if "--version" in argv:
        i = argv.index("--version")
        if i + 1 >= len(argv) or not argv[i + 1].isdigit():
            raise SystemExit("build-compatdb: --version needs a decimal number")
        version = int(argv[i + 1])
    selftest()
    known_selftest()
    check_known()
    if "--selftest" in argv:
        print("build-compatdb: selftest ok")
        return 0
    if "--launchers" in argv:
        passes = launcher_passes()
        if passes is None:
            raise SystemExit("build-compatdb: no raw launcher runs in docs/compat/launchers")
        with open(LAUNCHERS, "w", encoding="utf-8") as f:
            f.write(json.dumps(passes, indent=1, ensure_ascii=False) + "\n")
        print(f"build-compatdb: wrote {rel(LAUNCHERS)}")
        return 0
    text = build(version)
    if "--check" in argv:
        try:
            with open(OUT, encoding="utf-8") as f:
                cur = f.read()
        except OSError:
            cur = None
        if cur != text:
            print(f"build-compatdb: {rel(OUT)} is stale; run scripts/build-compatdb.py", file=sys.stderr)
            return 1
        print("build-compatdb: up to date")
        return 0
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    tmp = OUT + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(text)
    os.replace(tmp, OUT)
    n = json.loads(text)
    print(f"build-compatdb: {len(n['entries'])} entries -> {rel(OUT)} ({len(text)} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
