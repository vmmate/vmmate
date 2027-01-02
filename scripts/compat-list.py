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

KIND_ORDER = ("game", "app", "launcher")
KIND_LABELS = {
    "app": "Programs",
    "game": "Games",
    "launcher": "Launchers",
}

LABEL_ORDER = ("Works", "Tested")
VERDICT_LABELS = {
    "works": "Works",
    "works_with_notes": "Tested",
    "doesnt_work_yet": "Tested",
    "unknown": "Tested",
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
MOUSE_LOOK_NOTE = "Not checked on VMMate 1.0: looking around with the mouse. The view may turn the wrong way"
TEST_NOTES = {
    "0ad": "Checked at its main menu and in a 5-minute match between computer players; sound not checked",
    "css": OFFLINE_MAP_NOTE + ". " + MOUSE_LOOK_NOTE,
    "hl2dm": OFFLINE_MAP_NOTE + ". " + MOUSE_LOOK_NOTE,
    "redeclipse": MOUSE_LOOK_NOTE,
    "openttd": "After switching to fullscreen, click once in the picture before you use the keyboard",
    "steam": "Opened signed in, up to its home page. Tested by a script on our development setup, on a hidden screen. On VMMate 1.0, we've tried it only up to its sign-in window",
}
TESTED_TEXTS = {
    "cavestory": ("2026-12-28", "With its settings file set to window mode, it opened with the right picture in our one try; the window's title was unreadable. Open point: at a normal start no window appears, so you can't play it that way."),
    "dods": ("2026-11-30", "Ran offline on a local map. Open points: the team menu's preview panel stays black. Looking around with the mouse isn't checked on VMMate 1.0, and the view may turn the wrong way. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "iji": ("2026-12-28", "Its intro, title screen and menu ran. Open points: in full screen the desktop shows at both sides, and we didn't play a level in this test."),
    "openarena": ("2026-12-28", "Its menu opens, and a match starts. Open point: letters show as blocks, and many walls are black or show the wrong picture."),
    "scpcb": ("2027-01-01", "Reaches its menu and a new game with \"play startup video = false\" in options.ini, in the game's folder, set before you add the folder to VMMate. Open point: with the settings it comes with, it closes with an error before its menu."),
    "spacewar": ("2026-12-27", "Its menu opened, started through Steam. Open point: we haven't played it. The first time, Steam asks you to accept its license."),
    "spelunky": ("2026-12-28", "Its intro, title screen and menu ran. Open points: in full screen the picture stays small in the upper left corner, and we didn't play a level in this test."),
    "uzdoom": ("2027-01-02", "A level starts, and walking with the keys works. In repair: looking around with the mouse. The view keeps turning or turns the wrong way. With the game's own settings, no key turns the view either, so you can't look around. Open point: before the first level, the title and menu are all green, and the menu's text can hardly be seen."),
    "vkquake": ("2027-01-02", "A new game runs, and moving and turning with the keys works. In repair: looking around with the mouse. The view keeps turning or turns the wrong way. The game fills the screen when it starts. If the keys don't react, click once in the picture."),
    "woof": ("2027-01-02", "A new game runs, and walking and turning with the keys works. In repair: looking around with the mouse. The view keeps turning or turns the wrong way. The game fills the screen when it starts. If the keys don't react, click once in the picture."),
    "xonotic": ("2027-01-02", "The first campaign level runs, and walking and turning with the keys works. In repair: looking around with the mouse. The view keeps turning or turns the wrong way. In VMMate's menu, the game is called DarkPlaces, after its engine."),
    "anki": ("2026-12-25", "Its window opened. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "audacity-302": ("2026-12-25", "Its window opened. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "avidemux": ("2026-12-25", "Its window opened. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "blender": ("2026-12-30", "Opens and shows its scene. Open point: a test render wrote no picture within 3 minutes. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "cdda": ("2026-12-25", "Opened up to its main menu. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "cpuz": ("2026-12-30", "Open point: it closes with an error before its window opens, so you can't use it. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "crystaldiskinfo": ("2026-12-30", "Opens. Open point: it says \"Disk Not Found\" and shows no disk. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "dbeaver": ("2026-12-25", "Opens. Tested on our development setup. Open points: at the start it asks to use Internet Explorer, because Microsoft Edge WebView2 is missing. The AI Chat panel shows an error. We haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "dymo": ("2026-12-25", "Starts and asks for a DYMO label printer. Tested on our development setup. Open points: no printer was connected, so we haven't seen its main window. We haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "everything": ("2026-12-29", "Finds files after you add C: under Tools > Options > Indexes > Folders. It searches the Windows drive in VMMate, not your Mac. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "foobar2000": ("2026-12-29", "Plays your own music this way: choose Show Files in Finder for foobar2000 in VMMate's menu, put the file in Music, then in foobar2000 choose Library > Album List, select the song and press Return. Open points: its Open and Add folder windows close when you choose something, and Add location and Preferences close the program."),
    "gcompris": ("2026-12-25", "Opened up to its welcome message. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "geogebra": ("2026-12-26", "Opened and ran for about 4 minutes. Tested on our development setup. Open points: five keys on its on-screen keyboard are empty. We haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "chrome": ("2027-01-01", "Opened a web page. Open points: the picture can flash black for a moment while you resize the window. In an earlier ten-minute test, one of Chrome's page processes closed unexpectedly; the browser stayed open and kept working."),
    "greenshot": ("2026-12-30", "Runs as an icon in the menu bar. Open points: its windows and their text are very small, and we haven't taken a screenshot with it."),
    "handbrake": ("2026-12-30", "Starts and asks for Microsoft's .NET Desktop Runtime. In repair: VMMate doesn't install that runtime, so HandBrake's own window stays closed and you can't use it. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "inkscape": ("2026-12-31", "Opens. In the welcome window, press Return to start a new document. Open point: the New Document button there doesn't react to clicks."),
    "keepassxc": ("2026-12-30", "Opens, and its window shows normally. Open point: a red bar warns that KeePassXC could not hide its window from screenshots. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "lmms": ("2026-12-25", "Opened up to its first settings window. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "luanti": ("2026-12-30", "Opens up to its main menu. Open points: the menu is drawn too low, so most of it can't be seen, and we haven't installed a game in it. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "mmex": ("2026-12-25", "Opened up to its start window. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "mpchc": ("2026-12-30", "Its window opens. Open points: it then reports that its video renderer didn't load, and offers a basic one. We haven't played a film on a newly installed VMMate. Its window and text are very small on Retina displays. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "obs": ("2026-12-30", "Opens after you choose Launch Anyway in its first message. That message says that running it this way is unsupported, and that many features, such as capture, are missing or limited. Open point: we haven't tried recording or streaming."),
    "osu": ("2026-12-25", "Its installer opens. Tested on our development setup. Open points: it needs the internet to download the game, and we haven't tried the game itself. We haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "paintdotnet": ("2026-12-31", "Opens. Open points: it stops responding when you draw with the brush. It then uses more and more memory, which can slow down your Mac. Saving as PNG ends with an error; saving with the file type BMP worked in our tests. Its canvas can be empty at times; the picture came back when its window came to the front."),
    "powershell": ("2026-12-30", "Runs when it's started by command. Open point: with VMMate's Open button no window shows, and VMMate says that PowerShell couldn't open."),
    "procexp": ("2026-12-30", "Lists the running programs. Open point: it shows 0 K of memory for each of them. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "putty": ("2026-12-30", "Opens its settings window. Open points: we haven't made a connection, and its window and text are very small on Retina displays. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "rufus": ("2026-12-30", "Opens. Open point: no USB stick was connected, so we haven't written one. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "sharex": ("2027-01-01", "Opens. Open point: screenshots of the full screen or a region end with an error and no picture is saved, so its main job isn't possible."),
    "signal": ("2026-12-30", "Opened up to its first screen, without internet. Open point: we haven't connected it. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "tmnf": ("2026-12-26", "Its menus ran for about 10 minutes, without internet. Tested on our development setup. Open points: we haven't driven a race. We haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "vscode": ("2026-12-30", "Opens its welcome screen, which offers to sign in or to continue without signing in. Open point: its window stays empty for about 10 seconds first, longer on a busy Mac. Tested by a script on a hidden screen, not opened from VMMate's menu."),
    "vlc-228": ("2026-12-26", "Its window opened. Tested on our development setup. Open point: we haven't tried it on a newly installed VMMate, so it may behave differently there."),
    "vlc": ("2026-12-30", "Opens videos. In repair: in full screen, keys such as Escape do nothing until you click the picture. Open point: after you open a video with Ctrl+O, the window can shrink to a narrow strip."),
    "vscodium": ("2027-01-01", "Typed a line and saved it as a file. Open point: the window can flash black or disappear for a moment while you resize it."),
    "winscp": ("2026-12-30", "Opens from its second start. Open point: the first start after installing shows no window. If VMMate still shows Installing, choose Cancel. Then quit WinSCP and open it again. Tested by a script on a hidden screen, not opened from VMMate's menu."),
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


def tested_text(entry, texts):
    """The text of a "Tested" row: what ran first, then the open point. It belongs to one test date."""
    label = entry.get("id") or entry["name"]
    if entry.get("id") not in texts:
        raise CompatListError("no text in TESTED_TEXTS for %r" % label)
    date, text = texts[entry["id"]]
    if date != entry.get("tested"):
        raise CompatListError("the text for %r is from %s, its result from %s" % (label, date, entry.get("tested")))
    return escape_cell(text)


def row_notes(entry, texts):
    """The notes; a row with a fault that stops it also gets a link to its issues."""
    if VERDICT_LABELS[entry["verdict"]] == "Tested":
        text = tested_text(entry, texts)
        if entry["verdict"] != "doesnt_work_yet":
            return text
        query = urllib.parse.quote_plus('"%s"' % search_name(entry["name"]))
        return "%s [Follow or report](%s%s)" % (text, SEARCH_URL, query)
    text = format_notes(entry.get("notes"))
    how = TEST_NOTES.get(entry.get("id"))
    if how:
        text = how if text == "-" else "%s. %s" % (text.rstrip("."), how)
    return text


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
    counts = {k: {v: 0 for v in LABEL_ORDER} for k in KIND_ORDER}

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
        counts[kind][VERDICT_LABELS[verdict]] += 1

    for kind in KIND_ORDER:
        grouped[kind].sort(
            key=lambda e: (
                LABEL_ORDER.index(VERDICT_LABELS[e["verdict"]]),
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


def render(data, texts=TESTED_TEXTS):
    """Render compatdb JSON data to (markdown_text, counts, anti_cheat_count)."""
    grouped, counts, ac_count, newest = group_and_count(data)
    parts = [
        "# Tested programs and games",
        "Generated by `scripts/compat-list.py`. Don't edit it by hand.",
        (
            "We started each program and looked at its window, unless its row says otherwise. "
            "In many we also opened a test file. For command-line programs we checked the output. Each game was started and watched. Most were started by a test script, not from VMMate's menu. "
            "All of it ran on an Apple silicon Mac."
        ),
        (
            "**Works:** what we checked was right, which doesn't mean that every feature works. "
            "**Tested:** we've run it, and something is still open. That can be a small display detail "
            "or something you need, sometimes the start itself. "
            "Read the row first and try it free for 14 days. "
            "**In repair:** we're working on it, and the current version still has this problem. "
            "**Development setup:** the environment we build and test VMMate in. "
            "It can differ from a newly installed VMMate."
        ),
        (
            "The newest result is from %s. "
            "Results come from the date in each row, and later versions of VMMate "
            "or of the program may behave differently. "
            "Results from before 31 December 2026 are from development versions or test copies of VMMate, made before 1.0 came out. "
            "The copy of this list inside VMMate 1.0.1 and earlier doesn't have the latest corrections, "
            'and it uses four labels, such as "Problem found", instead of two.' % newest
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
            *(str(c[label]) for label in LABEL_ORDER),
            str(total),
        ])
    if summary_rows:
        parts.append(
            render_table(
                ["", *LABEL_ORDER, "Total"],
                ["---", "---:", "---:", "---:"],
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
                    row_notes(e, texts),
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
                    row_notes(e, texts),
                    cell_or_dash(e.get("tested")),
                ])
        else:
            headers = ["Name", "Type", "Result", "Notes", "Tested"]
            for e in items:
                rows.append([
                    cell_or_dash(e["name"]),
                    format_arch(e.get("arch")),
                    VERDICT_LABELS[e["verdict"]],
                    row_notes(e, texts),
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
            "  %s: %d works, %d tested (%d total)" % (KIND_LABELS[kind], c["Works"], c["Tested"], total)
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

    texts = {
        "alpha": ("2026-11-21", "Opens. Open point: has | pipe & <tag>."),
        "beta": (None, "Opened. Open point: needs online check."),
        "g1": ("2026-12-01", "Open point: closes at the start."),
    }
    md, counts, ac_count = render(sample, texts)
    assert ac_count == 3
    assert counts["app"] == {"Works": 1, "Tested": 2}
    assert counts["game"] == {"Works": 1, "Tested": 1}
    assert counts["launcher"] == {"Works": 0, "Tested": 0}

    # Determinism check
    md2, _, _ = render(sample, texts)
    assert md == md2

    # Key headings, intro, anti-cheat attribution, and issue link
    assert md.startswith("# Tested programs and games\n\nGenerated by `scripts/compat-list.py`. Don't edit it by hand.\n")
    assert "2026-12-01" in md
    assert "| Programs | 1 | 2 | 3 |" in md
    assert "| Games | 1 | 1 | 2 |" in md
    # Zero-total kind (Launchers) is omitted from summary and sections
    assert "| Launchers |" not in md
    assert "## Launchers" not in md
    assert "3 such titles" in md
    assert AWACY_NAME in md and AWACY_SITE in md and AWACY_REPO in md and AWACY_LICENCE in md
    assert ISSUES_URL in md

    # Games before programs, "Works" before "Tested", then case-insensitive by name
    assert md.index("## Games") < md.index("## Programs")
    idx_alpha = md.index("Alpha \\| &lt;Edit&gt; Now")
    idx_beta = md.index("| Beta App |")
    idx_zeta = md.index("| zeta Tool |")
    assert idx_zeta < idx_alpha < idx_beta
    idx_arcade = md.index("| arcade classic |")
    idx_quest = md.index("| Quest 3D |")
    assert idx_arcade < idx_quest

    # Escaping & formatting checks
    assert "| Alpha \\| &lt;Edit&gt; Now | editor | 32-bit | Tested | Opens. Open point: has \\| pipe & &lt;tag&gt;. | 2026-11-21 |" in md
    assert "| Beta App | - | - | Tested | Opened. Open point: needs online check. | - |" in md
    assert "| arcade classic | 32-bit | - | Works | Tested offline on a local map. Tested by a script on a hidden screen, not opened from VMMate's menu. Not checked on VMMate 1.0: looking around with the mouse. The view may turn the wrong way | 2026-11-30 |" in md
    assert "| Quest 3D | 64-bit | D3D11 | Tested | Open point: closes at the start. [Follow or report](https://github.com/vmmate/vmmate/issues?q=%22Quest+3D%22) | 2026-12-01 |" in md
    assert "<Edit>" not in md and "<tag>" not in md

    assert [search_name(n) for n in ("Blender 5.2.3 LTS", "0 A.D. Release 28", "Paint.NET 5.1.12 (portable)", "7-Zip 26.04", "Quest 3D", "2048", "UZDoom 5.0.3 + Freedoom: Phase 2 0.13")] == [
        "Blender", "0 A.D.", "Paint.NET", "7-Zip", "Quest 3D", "2048", "UZDoom"]

    # Backslash before pipe does not break GFM table escaping
    assert escape_cell(r"a\|b") == r"a\\\|b"

    # A "Tested" row without a text, or with a text from another test date, must fail
    for bad in ({k: v for k, v in texts.items() if k != "g1"}, {**texts, "g1": ("2026-11-30", "Open point: old.")}):
        try:
            render(sample, bad)
        except CompatListError as exc:
            assert "g1" in str(exc)
        else:
            raise AssertionError("expected CompatListError for a missing or old text")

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
            json.dump({**sample, "entries": [e for e in sample["entries"] if e["verdict"] == "works"]}, f)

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
