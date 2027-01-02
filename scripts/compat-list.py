#!/usr/bin/env python3
"""compat-list: generate the public compatibility page (docs/compatibility.md) from compatdb.json.

Reads crates/vmmate-compatdb/data/compatdb.json (entries, anti_cheat_titles, newest_result) and
writes a deterministic, plain-English Markdown page for readers deciding whether to try VMMate.
No engine names, file hashes, speed numbers, or comparisons with other products are included.

Usage:
  python3 -I scripts/compat-list.py             write docs/compatibility.md and print summary counts
  python3 -I scripts/compat-list.py --check     exit 1 when docs/compatibility.md is missing or stale
  python3 -I scripts/compat-list.py --selftest  run built-in self-tests with made-up entries
"""
import argparse
import io
import json
import os
import re
import sys
import tempfile
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_INPUT = os.path.join(ROOT, "crates", "vmmate-compatdb", "data", "compatdb.json")
DEFAULT_OUTPUT = os.path.join(ROOT, "docs", "compatibility.md")

KIND_ORDER = ("app", "game", "launcher")
KIND_LABELS = {
    "app": "Programs",
    "game": "Games",
    "launcher": "Launchers",
}

VERDICT_ORDER = ("works", "works_with_notes", "doesnt_work_yet", "unknown")
VERDICT_LABELS = {
    "works": "Works",
    "works_with_notes": "Works with a problem",
    "doesnt_work_yet": "Problem found",
    "unknown": "Not known",
}

ARCH_LABELS = {
    "x86": "32-bit",
    "x64": "64-bit",
}

AWACY_NAME = "AreWeAntiCheatYet"
AWACY_SITE = "https://areweanticheatyet.com"
AWACY_REPO = "https://github.com/AreWeAntiCheatYet/AreWeAntiCheatYet"
AWACY_LICENCE = "MIT License"
ISSUES_URL = "https://github.com/vmmate/vmmate/issues/new/choose"
OFFLINE_MAP_NOTE = "Tested offline on a local map. Tested by a script on a hidden screen, not opened from VMMate's menu"
MOUSE_LOOK_NOTE = "Looking around with the mouse hasn't been checked on VMMate 1.0 and may not work properly"
TEST_NOTES = {
    "0ad": "Checked at its main menu and in a 5-minute match between computer players; sound not checked",
    "css": OFFLINE_MAP_NOTE + ". " + MOUSE_LOOK_NOTE,
    "dods": OFFLINE_MAP_NOTE + ". " + MOUSE_LOOK_NOTE,
    "hl2dm": OFFLINE_MAP_NOTE + ". " + MOUSE_LOOK_NOTE,
    "redeclipse": MOUSE_LOOK_NOTE,
    "woof": MOUSE_LOOK_NOTE,
    "xonotic": MOUSE_LOOK_NOTE,
    "openttd": "After switching to fullscreen, click once in the picture before you use the keyboard",
    "vkquake": "Fills the screen when it starts. If the keys don't work, click once in the picture",
}
REPORT_URL = "https://github.com/vmmate/vmmate/issues/new?template=problem.yml"
SEARCH_URL = "https://github.com/vmmate/vmmate/issues?q="


class CompatListError(Exception):
    """Raised when compatdb.json contains unexpected or malformed data."""


def rel(path):
    return os.path.relpath(path, ROOT)


def escape_inline(value):
    """Treat data as plain text outside tables: flatten newlines and escape angle brackets."""
    text = re.sub(r"[\r\n]+", " ", str(value)).strip()
    return text.replace("<", "&lt;").replace(">", "&gt;")


def escape_cell(value):
    """Treat data as plain text inside a Markdown table cell."""
    text = escape_inline(value)
    return re.sub(r"(\\*)\|", lambda m: m.group(1) * 2 + r"\|", text)


def cell_or_dash(value):
    if value is None:
        return "-"
    cleaned = escape_cell(value)
    return cleaned if cleaned else "-"


def format_arch(arch):
    if arch is None or str(arch).strip() == "":
        return "-"
    if arch in ARCH_LABELS:
        return ARCH_LABELS[arch]
    return cell_or_dash(arch)


def format_notes(notes):
    if notes is None:
        return "-"
    if not isinstance(notes, list) or not all(isinstance(n, str) for n in notes):
        raise CompatListError("entry notes must be a list of strings")
    parts = [re.sub(r"[\r\n]+", " ", n).strip() for n in notes]
    parts = [p for p in parts if p]
    if not parts:
        return "-"
    joined = "; ".join(parts)
    joined = joined[0].upper() + joined[1:]
    return escape_cell(joined)


def search_name(name):
    """The program's name without its version, for a search in the issues."""
    text = re.sub(r"\s*\([^)]*\)\s*$", "", " ".join(str(name).split()).split(" + ")[0])
    return re.sub(r"(?:\s+(?:v?\d+(?:\.\w+)*|LTS|Release))+$", "", text) or text


def row_notes(entry):
    """The notes; a failed entry also gets a link to its issues, where it can be followed or reported."""
    text = format_notes(entry.get("notes"))
    how = TEST_NOTES.get(entry.get("id"))
    if how:
        text = how if text == "-" else "%s. %s" % (text.rstrip("."), how)
    if entry["verdict"] != "doesnt_work_yet":
        return text
    link = "[Follow or report](%s%s)" % (SEARCH_URL, urllib.parse.quote_plus('"%s"' % search_name(entry["name"])))
    return link if text == "-" else "%s. %s" % (text.rstrip("."), link)


def count_anti_cheat(titles):
    if not isinstance(titles, list):
        raise CompatListError("anti_cheat_titles must be a list")
    count = 0
    for item in titles:
        if isinstance(item, dict) and isinstance(item.get("name"), str) and item["name"].strip():
            count += 1
        elif isinstance(item, str) and item.strip():
            count += 1
    return count


def group_and_count(data):
    """Validate compatdb data and return (grouped_entries, counts, anti_cheat_count, newest_result)."""
    if not isinstance(data, dict):
        raise CompatListError("compatdb root must be a JSON object")
    entries = data.get("entries")
    if not isinstance(entries, list):
        raise CompatListError("entries must be a list")

    grouped = {k: [] for k in KIND_ORDER}
    counts = {k: {v: 0 for v in VERDICT_ORDER} for k in KIND_ORDER}

    for idx, entry in enumerate(entries):
        if not isinstance(entry, dict):
            raise CompatListError("entries[%d] must be an object" % idx)
        label = entry.get("id") or entry.get("name") or ("#%d" % idx)
        kind = entry.get("kind")
        if kind not in KIND_LABELS:
            raise CompatListError("unknown kind %r for entry %r" % (kind, label))
        verdict = entry.get("verdict")
        if verdict not in VERDICT_LABELS:
            raise CompatListError("unknown verdict %r for entry %r" % (verdict, label))
        name = entry.get("name")
        if not isinstance(name, str) or not name.strip():
            raise CompatListError("missing name for entry %r" % label)
        grouped[kind].append(entry)
        counts[kind][verdict] += 1

    for kind in KIND_ORDER:
        grouped[kind].sort(
            key=lambda e: (
                str(e["name"]).casefold(),
                str(e["name"]),
                str(e.get("id") or ""),
            )
        )

    ac_count = count_anti_cheat(data.get("anti_cheat_titles", []))
    raw_newest = data.get("newest_result")
    newest = escape_inline(raw_newest) if isinstance(raw_newest, str) and raw_newest.strip() else "-"
    return grouped, counts, ac_count, newest


def render_table(headers, alignments, rows):
    lines = [
        "| " + " | ".join(headers) + " |",
        "| " + " | ".join(alignments) + " |",
    ]
    for row in rows:
        lines.append("| " + " | ".join(row) + " |")
    return "\n".join(lines)


def render(data):
    """Render compatdb JSON data to (markdown_text, counts, anti_cheat_count)."""
    grouped, counts, ac_count, newest = group_and_count(data)
    parts = [
        "# Tested programs and games",
        "Generated by `scripts/compat-list.py`. Don't edit it by hand.",
        (
            "We started each program and looked at its window, unless its row says otherwise. "
            "In many we also opened a test file. For command-line programs we checked the output. Each game was started and watched. Most were started by a test script, not from VMMate's menu. "
            "All of it ran on an Apple silicon Mac. "
            '"Works" means what we checked was right, not that every feature works. '
            '"Works with a problem" means it ran, but something went wrong. '
            '"Problem found" means it failed. '
            "The newest result is from %s. "
            "Results come from the date in each row, and later versions of VMMate "
            "or of the program may behave differently. "
            "The copy of this list inside VMMate 1.0.1 and earlier doesn't have the latest corrections." % newest
        ),
        "**Something not working?** [Report it](%s), and we look into it." % REPORT_URL,
    ]

    summary_rows = []
    for kind in KIND_ORDER:
        c = counts[kind]
        total = sum(c.values())
        if total == 0:
            continue
        summary_rows.append([
            KIND_LABELS[kind],
            str(c["works"]),
            str(c["works_with_notes"]),
            str(c["doesnt_work_yet"]),
            str(c["unknown"]),
            str(total),
        ])
    if summary_rows:
        parts.append(
            render_table(
                ["", *VERDICT_LABELS.values(), "Total"],
                ["---", "---:", "---:", "---:", "---:", "---:"],
                summary_rows,
            )
        )

    for kind in KIND_ORDER:
        items = grouped[kind]
        if not items:
            continue
        heading = "## " + KIND_LABELS[kind]
        rows = []
        if kind == "app":
            headers = ["Name", "Category", "Type", "Result", "Notes", "Tested"]
            for e in items:
                rows.append([
                    cell_or_dash(e["name"]),
                    cell_or_dash(e.get("category")),
                    format_arch(e.get("arch")),
                    VERDICT_LABELS[e["verdict"]],
                    row_notes(e),
                    cell_or_dash(e.get("tested")),
                ])
        elif kind == "game":
            headers = ["Name", "Type", "Graphics", "Result", "Notes", "Tested"]
            for e in items:
                rows.append([
                    cell_or_dash(e["name"]),
                    format_arch(e.get("arch")),
                    cell_or_dash(e.get("api")),
                    VERDICT_LABELS[e["verdict"]],
                    row_notes(e),
                    cell_or_dash(e.get("tested")),
                ])
        else:
            headers = ["Name", "Type", "Result", "Notes", "Tested"]
            for e in items:
                rows.append([
                    cell_or_dash(e["name"]),
                    format_arch(e.get("arch")),
                    VERDICT_LABELS[e["verdict"]],
                    row_notes(e),
                    cell_or_dash(e.get("tested")),
                ])
        table = render_table(headers, ["---"] * len(headers), rows)
        parts.append(heading + "\n\n" + table)

    parts.append(
        "## Online games with anti-cheat\n\n"
        "Online games with anti-cheat are not supported. "
        "The app lists %d such titles using data from the community project "
        "[%s](%s) ([source](%s)), published under the %s."
        % (ac_count, AWACY_NAME, AWACY_SITE, AWACY_REPO, AWACY_LICENCE)
    )

    parts.append(
        "## Tell us what you found\n\n"
        "Tried a program or game not listed here, or saw a different result? "
        "[Tell us on GitHub](%s)." % ISSUES_URL
    )

    return "\n\n".join(parts) + "\n", counts, ac_count


def format_summary(counts, ac_count, out_rel):
    total_entries = sum(sum(c.values()) for c in counts.values())
    lines = [
        "compat-list: wrote %s (%d entries, %d anti-cheat titles)" % (out_rel, total_entries, ac_count)
    ]
    for kind in KIND_ORDER:
        c = counts[kind]
        total = sum(c.values())
        if total == 0:
            continue
        lines.append(
            "  %s: %d works, %d works with a problem, %d problem found, %d not known (%d total)"
            % (
                KIND_LABELS[kind],
                c["works"],
                c["works_with_notes"],
                c["doesnt_work_yet"],
                c["unknown"],
                total,
            )
        )
    return "\n".join(lines)


def run_generate(in_path, out_path, check=False, stdout=None, stderr=None):
    stdout = sys.stdout if stdout is None else stdout
    stderr = sys.stderr if stderr is None else stderr
    try:
        with open(in_path, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, json.JSONDecodeError) as exc:
        print("compat-list: cannot read %s: %s" % (in_path, exc), file=stderr)
        return 1

    try:
        text, counts, ac_count = render(data)
    except CompatListError as exc:
        print("compat-list: %s" % exc, file=stderr)
        return 1

    out_rel = rel(out_path) if os.path.abspath(out_path).startswith(ROOT + os.sep) else out_path
    if check:
        if not os.path.exists(out_path):
            print(
                "compat-list: %s is missing; run python3 -I scripts/compat-list.py" % out_rel,
                file=stderr,
            )
            return 1
        try:
            with open(out_path, encoding="utf-8") as f:
                cur = f.read()
        except OSError as exc:
            print("compat-list: cannot read %s: %s" % (out_rel, exc), file=stderr)
            return 1
        if cur != text:
            print(
                "compat-list: %s is stale; run python3 -I scripts/compat-list.py" % out_rel,
                file=stderr,
            )
            return 1
        print("compat-list: up to date", file=stdout)
        return 0

    os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
    tmp = out_path + ".tmp"
    with open(tmp, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)
    os.replace(tmp, out_path)
    print(format_summary(counts, ac_count, out_rel), file=stdout)
    return 0


def selftest():
    """Run built-in cases with made-up entries."""
    sample = {
        "newest_result": "2026-12-01",
        "anti_cheat_titles": [{"name": "Game A"}, {"name": "Game B"}, {"name": "Game C"}],
        "entries": [
            {
                "id": "zeta",
                "name": "zeta Tool",
                "kind": "app",
                "category": "utility",
                "arch": "x64",
                "api": None,
                "verdict": "works",
                "notes": [],
                "tested": "2026-11-20",
            },
            {
                "id": "alpha",
                "name": "Alpha | <Edit>\nNow",
                "kind": "app",
                "category": "editor",
                "arch": "x86",
                "api": None,
                "verdict": "works_with_notes",
                "notes": ["first line\nsecond line", "has | pipe & <tag> and DirectX"],
                "tested": "2026-11-21",
            },
            {
                "id": "beta",
                "name": "Beta App",
                "kind": "app",
                "category": None,
                "arch": None,
                "api": None,
                "verdict": "unknown",
                "notes": ["needs online check"],
                "tested": None,
            },
            {
                "id": "g1",
                "name": "Quest 3D",
                "kind": "game",
                "category": "game",
                "arch": "x64",
                "api": "D3D11",
                "verdict": "doesnt_work_yet",
                "notes": ["crashes on start"],
                "tested": "2026-12-01",
            },
            {
                "id": "css",
                "name": "arcade classic",
                "kind": "game",
                "category": "game",
                "arch": "x86",
                "api": None,
                "verdict": "works",
                "notes": [],
                "tested": "2026-11-30",
            },
        ],
    }

    md, counts, ac_count = render(sample)
    assert ac_count == 3
    assert counts["app"] == {"works": 1, "works_with_notes": 1, "doesnt_work_yet": 0, "unknown": 1}
    assert counts["game"] == {"works": 1, "works_with_notes": 0, "doesnt_work_yet": 1, "unknown": 0}
    assert counts["launcher"] == {"works": 0, "works_with_notes": 0, "doesnt_work_yet": 0, "unknown": 0}

    # Determinism check
    md2, _, _ = render(sample)
    assert md == md2

    # Key headings, intro, anti-cheat attribution, and issue link
    assert md.startswith("# Tested programs and games\n\nGenerated by `scripts/compat-list.py`. Don't edit it by hand.\n")
    assert "2026-12-01" in md
    assert "| Programs | 1 | 1 | 0 | 1 | 3 |" in md
    assert "| Games | 1 | 0 | 1 | 0 | 2 |" in md
    # Zero-total kind (Launchers) is omitted from summary and sections
    assert "| Launchers |" not in md
    assert "## Launchers" not in md
    assert "3 such titles" in md
    assert AWACY_NAME in md and AWACY_SITE in md and AWACY_REPO in md and AWACY_LICENCE in md
    assert ISSUES_URL in md

    # Case-insensitive sorting: Alpha before Beta before zeta; arcade classic before Quest 3D
    idx_alpha = md.index("Alpha \\| &lt;Edit&gt; Now")
    idx_beta = md.index("| Beta App |")
    idx_zeta = md.index("| zeta Tool |")
    assert idx_alpha < idx_beta < idx_zeta
    idx_arcade = md.index("| arcade classic |")
    idx_quest = md.index("| Quest 3D |")
    assert idx_arcade < idx_quest

    # Escaping & formatting checks
    assert "| Alpha \\| &lt;Edit&gt; Now | editor | 32-bit | Works with a problem | First line second line; has \\| pipe & &lt;tag&gt; and DirectX | 2026-11-21 |" in md
    assert "| Beta App | - | - | Not known | Needs online check | - |" in md
    assert "| arcade classic | 32-bit | - | Works | Tested offline on a local map. Tested by a script on a hidden screen, not opened from VMMate's menu. Looking around with the mouse hasn't been checked on VMMate 1.0 and may not work properly | 2026-11-30 |" in md
    assert "| Quest 3D | 64-bit | D3D11 | Problem found | Crashes on start. [Follow or report](https://github.com/vmmate/vmmate/issues?q=%22Quest+3D%22) | 2026-12-01 |" in md
    assert "<Edit>" not in md and "<tag>" not in md

    assert [search_name(n) for n in ("Blender 5.2.3 LTS", "0 A.D. Release 28", "Paint.NET 5.1.12 (portable)", "7-Zip 26.04", "Quest 3D", "2048", "UZDoom 5.0.3 + Freedoom: Phase 2 0.13")] == [
        "Blender", "0 A.D.", "Paint.NET", "7-Zip", "Quest 3D", "2048", "UZDoom"]

    # Backslash before pipe does not break GFM table escaping
    assert escape_cell(r"a\|b") == r"a\\\|b"

    # Unknown verdict must fail
    bad_verdict = {
        "newest_result": "2026-12-01",
        "anti_cheat_titles": [],
        "entries": [{"id": "x", "name": "X", "kind": "app", "verdict": "maybe", "notes": []}],
    }
    try:
        render(bad_verdict)
    except CompatListError as exc:
        assert "verdict" in str(exc)
    else:
        raise AssertionError("expected CompatListError for unknown verdict")

    # Unknown kind must fail
    bad_kind = {
        "newest_result": "2026-12-01",
        "anti_cheat_titles": [],
        "entries": [{"id": "x", "name": "X", "kind": "driver", "verdict": "works", "notes": []}],
    }
    try:
        render(bad_kind)
    except CompatListError as exc:
        assert "kind" in str(exc)
    else:
        raise AssertionError("expected CompatListError for unknown kind")

    # End-to-end write + --check (missing, up-to-date, stale, and invalid input)
    with tempfile.TemporaryDirectory() as tmpdir:
        in_p = os.path.join(tmpdir, "compatdb.json")
        out_p = os.path.join(tmpdir, "compatibility.md")
        with open(in_p, "w", encoding="utf-8") as f:
            json.dump(sample, f)

        # Missing file -> --check exits 1 with one line telling how to regenerate
        err = io.StringIO()
        rc = run_generate(in_p, out_p, check=True, stdout=io.StringIO(), stderr=err)
        assert rc == 1
        err_lines = err.getvalue().strip().splitlines()
        assert len(err_lines) == 1 and "scripts/compat-list.py" in err_lines[0], err_lines

        # Generate -> exits 0 and prints summary counts
        out = io.StringIO()
        rc = run_generate(in_p, out_p, check=False, stdout=out, stderr=io.StringIO())
        assert rc == 0
        assert "Programs:" in out.getvalue() and "Games:" in out.getvalue()

        # Fresh file -> --check exits 0
        rc = run_generate(in_p, out_p, check=True, stdout=io.StringIO(), stderr=io.StringIO())
        assert rc == 0

        # Stale file -> --check exits 1 with one line telling how to regenerate
        with open(out_p, "a", encoding="utf-8") as f:
            f.write("stale\n")
        err = io.StringIO()
        rc = run_generate(in_p, out_p, check=True, stdout=io.StringIO(), stderr=err)
        assert rc == 1
        err_lines = err.getvalue().strip().splitlines()
        assert len(err_lines) == 1 and "scripts/compat-list.py" in err_lines[0], err_lines

        # Invalid verdict through CLI helper -> exits 1
        with open(in_p, "w", encoding="utf-8") as f:
            json.dump(bad_verdict, f)
        rc = run_generate(in_p, out_p, check=False, stdout=io.StringIO(), stderr=io.StringIO())
        assert rc == 1


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Generate docs/compatibility.md from crates/vmmate-compatdb/data/compatdb.json."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--check",
        action="store_true",
        help="Compare against docs/compatibility.md and exit 1 if missing or stale.",
    )
    mode.add_argument(
        "--selftest",
        action="store_true",
        help="Run built-in self-tests using made-up entries.",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.selftest:
        selftest()
        print("compat-list: selftest ok")
        return 0
    return run_generate(DEFAULT_INPUT, DEFAULT_OUTPUT, check=args.check)


if __name__ == "__main__":
    sys.exit(main())
