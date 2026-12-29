#!/usr/bin/env python3 -I -B
"""compat-v1-regrade-errbox: which stored compat-v1 runs does the error-box rule (scripts/errorbox.py) grade
differently? Read-only: it opens results files, raw unit records and screenshot headers for reading and nothing
else; it launches nothing (no controller, no engine, no app) and writes no file (bytecode writing is off; run it with
python3 -I -B all the same). Output goes to stdout.

Usage:
  python3 -I -B compat-v1-regrade-errbox.py [PATH ...] [--work DIR] [--suite FILE] [--json] [--all]
    PATH   results files (docs/compat/compat-v1/*.json), raw unit records (<home>/compat-v1/<run>/results.jsonl)
           or directories holding them (walked without following symlinks); default docs/compat/compat-v1. Only
           regular files are opened: a symlink, FIFO or device is skipped with a note on stderr
    --work the directory screenshot paths in records are relative to (default <home>/compat-v1, home as compat-v1:
           VMMATE_HOME, else ~/.vmmate). A screenshot's PNG header gives the window's
           size when the record predates the window evidence (2026-11-12); only a relative path inside --work that
           names a regular file (no symlink, no "..") is read, never an absolute or ~ path from a record
    --suite the suite whose check.window, dismiss and expect apply (default tests/compat/suite-v1.json)
    --json one JSON object per changed run instead of the table
    --all  also list runs that already fail, when the rule would name an error box for them (evidence only)

Per app and runtime it prints each run whose grade changes, with the evidence: works / works_with_gaps -> fails at
stage error_box; -> needs_network when a modal box (never the main window) is about the network alone on vmmate
(offline environments) or the app has a network flag (a needs_network run stays needs_network); works ->
works_with_gaps for an error_dialog gap, a box at the second launch, or a network_notice gap (vmmate). A record whose fields have the wrong types is graded without them; one that still cannot be
read is listed as skipped. Then a count per results file. Exit 0; 2 on bad usage.
"""
import json
import os
import stat
import sys

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import errorbox  # noqa: E402  (stdlib only: json, re, struct, sys)

ROOT = os.path.dirname(HERE)
PASSING = ("works", "works_with_gaps", "needs_network")


def regular(path):
    """A regular file that is not a symlink (lstat: nothing is followed or opened)."""
    try:
        return stat.S_ISREG(os.lstat(path).st_mode)
    except OSError:
        return False


def home():
    if os.environ.get("VMMATE_HOME"):
        return os.path.realpath(os.environ["VMMATE_HOME"])
    p = os.path.join(os.path.expanduser("~"), ".vmmate")
    return os.path.realpath(p) if os.path.exists(p) else p


def load_suite(path):
    """{id: entry} as compat-v1's suite(): apps.json entries under "from", overridden by the suite's keys."""
    apps_p = os.path.join(os.path.dirname(path), "apps.json")
    base = {}
    if regular(apps_p):
        with open(apps_p, encoding="utf-8") as f:
            base = {a["id"]: a for a in json.load(f)["apps"]}
    with open(path, encoding="utf-8") as f:
        entries = json.load(f)["apps"]
    out = {}
    for e in entries:
        a = dict(base.get(e.get("from"), {})) if e.get("from") else {}
        a["check"] = dict(a.get("check", {}))
        for k, v in e.items():
            if k == "check":
                a["check"].update(v)
            elif k != "from":
                a[k] = v
        out[a["id"]] = a
    return out


def files_of(paths):
    for p in paths:
        if os.path.isdir(p) and not os.path.islink(p):
            for dp, dns, fns in os.walk(p):  # followlinks=False: a linked directory is not entered
                dns.sort()
                for fn in sorted(fns):
                    if (fn.endswith(".json") and not fn.endswith(("-stability.json", ".tmp"))) or fn == "results.jsonl":
                        f = os.path.join(dp, fn)
                        if regular(f):
                            yield f
                        else:
                            print(f"# skipped (not a regular file): {f}", file=sys.stderr)
        elif regular(p):
            yield p
        else:
            print(f"# skipped (no such regular file): {p}", file=sys.stderr)


def records(path):
    """(label, runtime, record) of a results file or a raw results.jsonl; nothing for other JSON."""
    try:
        with open(path, encoding="utf-8") as f:
            if path.endswith(".jsonl"):
                rows = []
                for n, line in enumerate(f, 1):
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        rows.append(json.loads(line))
                    except ValueError:
                        print(f"# {path}:{n}: not JSON, skipped", file=sys.stderr)
                meta = {}
            else:
                d = json.load(f)
                if not isinstance(d, dict) or not isinstance(d.get("results"), list):
                    return
                rows, meta = d["results"], d
    except (OSError, ValueError, UnicodeDecodeError, RecursionError) as e:
        print(f"# {path}: unreadable ({type(e).__name__}), skipped", file=sys.stderr)
        return
    label = os.path.relpath(path, ROOT) if path.startswith(ROOT + os.sep) else path
    rt_meta = meta.get("runtime") if isinstance(meta.get("runtime"), str) else None
    for r in rows:
        if isinstance(r, dict) and isinstance(r.get("id"), str) and isinstance(r.get("verdict"), str):
            yield label, (r.get("runtime") if isinstance(r.get("runtime"), str) else None) or rt_meta or "?", r
        elif r is not None:
            print(f"# {path}: a record without a string id and verdict, skipped", file=sys.stderr)


def shot_size(r, work):
    """The window's size from the PNG header of its screenshot (shot_action, else shot_window), with its path: only a
    relative path inside work naming a regular file."""
    for k in ("shot_action", "shot_window"):
        sh = r.get(k)
        p = sh.get("path") if isinstance(sh, dict) else None
        if not isinstance(p, str) or not p or os.path.isabs(p) or p.startswith("~") or ".." in p.replace("\\", "/").split("/"):
            continue
        full = os.path.join(work, p)
        if not regular(full):
            continue
        sz = errorbox.png_size(full)
        if sz:
            return sz, p
    return None, None


def regrade(app, r, work, rt):
    """(new verdict, kind, evidence) when the rule grades r differently, else None."""
    sz, shot = (None, None) if (isinstance(r.get("hold_main"), dict) or isinstance(r.get("main_window"), dict)) \
        else shot_size(r, work)
    offline = rt == "vmmate"
    eb, gap, notice = errorbox.grade(app, r, sz, offline)
    wb = errorbox.grade_warm(app, r)
    v = r["verdict"]
    sw = r.get("shot_window")
    ev = {"closed_cleanly": r.get("closed_cleanly"), "close_dialogs": r.get("close_dialogs"),
          "screenshot": shot or (sw.get("path") if isinstance(sw, dict) else None)}
    if eb:
        if v == "needs_network" or eb.get("network") or app.get("network"):
            new = "needs_network" if v in PASSING else v
        else:
            new = "fails" if v in PASSING else v
        return new, "error_box", dict(eb, **ev)
    if (gap or wb or notice) and v == "works":
        kind = "error_dialog" if gap else "warm_error_box" if wb else "network_notice"
        return "works_with_gaps", kind, dict(gap or wb or notice, **ev)
    return None


def main(argv):
    args, opts = [], {"--work": None, "--suite": os.path.join(ROOT, "tests/compat/suite-v1.json")}
    flags = set()
    it = iter(argv)
    for a in it:
        if a in opts:
            try:
                opts[a] = next(it)
            except StopIteration:
                print(f"{a} needs a value", file=sys.stderr)
                return 2
        elif a in ("--json", "--all"):
            flags.add(a)
        elif a in ("-h", "--help"):
            print(__doc__)
            return 0
        elif a.startswith("--"):
            print(__doc__, file=sys.stderr)
            return 2
        else:
            args.append(a)
    work = opts["--work"] or os.path.join(home(), "compat-v1")
    suite = load_suite(opts["--suite"])
    changed, per_file, seen, skipped = [], {}, 0, 0
    for path in files_of(args or [os.path.join(ROOT, "docs/compat/compat-v1")]):
        for label, rt, r in records(path):
            seen += 1
            app = suite.get(r["id"]) or {"id": r["id"], "check": {}}
            try:
                got = regrade(app, r, work, rt)
            except Exception as e:  # noqa: BLE001 - one bad record never ends the walk
                skipped += 1
                print(f"# {label}: {r['id'][:80]!r} skipped ({type(e).__name__})", file=sys.stderr)
                continue
            if not got or (r["verdict"] not in PASSING and "--all" not in flags):
                continue
            new, kind, ev = got
            if new == r["verdict"] and "--all" not in flags:
                continue
            row = {"app": r["id"], "runtime": rt, "file": label, "old": r["verdict"], "new": new, "kind": kind,
                   "in_suite": r["id"] in suite, "evidence": ev}
            changed.append(row)
            if new != r["verdict"]:
                per_file[label] = per_file.get(label, 0) + 1
    if "--json" in flags:
        for row in changed:
            print(json.dumps(row, sort_keys=True, default=str))
        return 0
    print(f"# {seen} run records read; {len(changed)} graded differently; {skipped} skipped"
          " (read-only: nothing was written or launched)")
    for (app, rt) in sorted({(c["app"], c["runtime"]) for c in changed}):
        print(f"\n{app} [{rt}]" + ("" if next(c for c in changed if c["app"] == app)["in_suite"] else " (not in the suite)"))
        for c in [c for c in changed if c["app"] == app and c["runtime"] == rt]:
            e = c["evidence"]
            size = f"{e['size'][0]}x{e['size'][1]}" if e.get("size") else "?"
            print(f"  {c['file']}: {c['old']} -> {c['new']} ({c['kind']}: rule {e.get('rule')}, phrase {e.get('phrase')!r}"
                  f"{', network ' + repr(e['network']) if e.get('network') else ''})")
            print(f"    title {e.get('title')!r} class {e.get('class') or '?'} size {size} from {e.get('evidence') or '?'}")
            if e.get("text"):
                print(f"    text {e['text'][:200]!r} buttons {e.get('buttons')}")
            print(f"    closed_cleanly {e.get('closed_cleanly')} close_dialogs {e.get('close_dialogs')} screenshot {e.get('screenshot')}")
    if per_file:
        print("\n# grade changes per file:")
        for f, n in sorted(per_file.items()):
            print(f"  {n:3d}  {f}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
