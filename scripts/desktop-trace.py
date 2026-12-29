#!/usr/bin/env python3 -I
"""What the compat suite apps need from Wine's `explorer.exe /desktop` (rust-services
phase 4, docs/designs/rust-services.md): "explorer function -> apps".

Run the suite with Wine's own channels (nothing patched), then summarise:
  scripts/compat.py run --trace "+pid,explorer.exe:+explorer,+systray,+appbar,+winstation,+explorerframe,explorer.exe:+shell,+clipboard,+ddeml"
  scripts/desktop-trace.py docs/compat/latest-<engine>-trace.json

Sources: explorer's desktop window procedure and display-settings restorer (`got msg`),
its clipboard manager thread, ShellWindows / class factory traces, its ShellDDE server
(ddeml callbacks other than name-service registration), the apps' side of the tray
(shell32 `Shell_NotifyIconW`), app bars (`SHAppBarMessage`), ITaskbarList
(explorerframe), the clipboard API (win32u), and win32u's "starting explorer for desktop"
(one explorer process per desktop). The run logs are read from
~/.vmmate/runs/<run>/record/engine.log (`trace_runs` of each result).
"""
import collections
import json
import os
import re
import sys

RUNS = os.path.expanduser("~/.vmmate/runs")
# these traces read every line of a run's engine.log: the controllers this script starts keep
# far more of it than the default 64 MiB cap (logcap.rs)
os.environ.setdefault("VMMATE_RUN_LOG_CAP_MB", "4096")
LINE = re.compile(r"^([0-9a-f]+):([0-9a-f]+):(trace|warn|err|fixme):(\w+):(\w+) ?(.*)")
MSG = {0x0000: "WM_NULL", 0x0001: "WM_CREATE", 0x0002: "WM_DESTROY", 0x0005: "WM_SIZE",
       0x0006: "WM_ACTIVATE", 0x0007: "WM_SETFOCUS", 0x0008: "WM_KILLFOCUS", 0x000f: "WM_PAINT",
       0x0010: "WM_CLOSE", 0x0014: "WM_ERASEBKGND", 0x001a: "WM_SETTINGCHANGE",
       0x001c: "WM_ACTIVATEAPP", 0x0020: "WM_SETCURSOR", 0x0024: "WM_GETMINMAXINFO",
       0x0046: "WM_WINDOWPOSCHANGING", 0x0047: "WM_WINDOWPOSCHANGED", 0x004a: "WM_COPYDATA",
       0x007e: "WM_DISPLAYCHANGE", 0x0080: "WM_SETICON", 0x0081: "WM_NCCREATE",
       0x0083: "WM_NCCALCSIZE", 0x0084: "WM_NCHITTEST", 0x0086: "WM_NCACTIVATE",
       0x0112: "WM_SYSCOMMAND", 0x0200: "WM_MOUSEMOVE", 0x0201: "WM_LBUTTONDOWN",
       0x0202: "WM_LBUTTONUP", 0x0203: "WM_LBUTTONDBLCLK", 0x0210: "WM_PARENTNOTIFY",
       0x0218: "WM_POWERBROADCAST", 0x0219: "WM_DEVICECHANGE", 0x030f: "WM_QUERYNEWPALETTE",
       0x0400: "WM_USER", 0x0401: "WM_USER+1"}
DDE_TYPES = {0x80a2: "XTYP_REGISTER", 0x80b2: "XTYP_UNREGISTER", 0x1062: "XTYP_CONNECT",
             0x8072: "XTYP_CONNECT_CONFIRM", 0x4050: "XTYP_EXECUTE", 0x20b0: "XTYP_REQUEST",
             0x8082: "XTYP_WILDCONNECT", 0x80c2: "XTYP_DISCONNECT", 0x2082: "XTYP_ADVSTART"}
NIM = {0: "NIM_ADD", 1: "NIM_MODIFY", 2: "NIM_DELETE", 3: "NIM_SETFOCUS", 4: "NIM_SETVERSION"}
ABM = {0: "ABM_NEW", 1: "ABM_REMOVE", 2: "ABM_QUERYPOS", 3: "ABM_SETPOS", 4: "ABM_GETSTATE",
       5: "ABM_GETTASKBARPOS", 6: "ABM_ACTIVATE", 7: "ABM_GETAUTOHIDEBAR",
       8: "ABM_SETAUTOHIDEBAR", 9: "ABM_WINDOWPOSCHANGED", 10: "ABM_SETSTATE"}
# Desktop-window messages that are part of the window's own life, not a request.
OWN = {"WM_NCCREATE", "WM_NCCALCSIZE", "WM_CREATE", "WM_SIZE", "WM_SETICON",
       "WM_WINDOWPOSCHANGING", "WM_WINDOWPOSCHANGED", "WM_GETMINMAXINFO", "WM_ERASEBKGND"}


def calls_in(path):
    """Yield (call, detail) for one engine log."""
    explorers = set()
    for line in open(path, errors="replace"):
        m = LINE.match(line)
        if not m:
            continue
        pid, _tid, cls, ch, fn, rest = m.groups()
        if ch == "explorer":
            explorers.add(pid)
            if fn in ("desktop_wnd_proc", "display_settings_restorer_wndproc"):
                a = re.match(r"got msg ([0-9a-f]+)", rest)
                if a:
                    name = MSG.get(int(a.group(1), 16), "0x" + a.group(1))
                    where = "desktop window" if fn == "desktop_wnd_proc" else "display-settings restorer"
                    yield f"{where} {'(own life) ' if name in OWN else ''}message", name
            elif fn == "clipboard_thread":
                yield "explorer clipboard manager", rest.strip()
            elif fn == "manage_desktop" and rest.startswith("starting"):
                yield "explorer /desktop runs a command line", None
            elif not fn.startswith(("manage_desktop", "load_graphics_driver", "initialize_display")):
                yield "explorer " + fn, None
        elif ch == "winstation" and fn == "get_desktop_window" and "starting explorer" in rest:
            a = re.search(r'L"([^"]*)"', rest)
            yield "win32u starts explorer /desktop for", a.group(1).replace("\\\\", "\\") if a else "?"
        elif ch == "systray" and fn == "Shell_NotifyIconW":
            a = re.search(r"dwMessage = (\d+)", rest)
            yield "Shell_NotifyIcon", NIM.get(int(a.group(1)), a.group(1)) if a else "?"
        elif ch == "appbar" and fn == "SHAppBarMessage":
            a = re.search(r"msg=(\d+)", rest)
            if a:
                yield "SHAppBarMessage", ABM.get(int(a.group(1)), a.group(1))
        elif ch == "explorerframe":
            yield "explorerframe " + fn, None
        elif ch == "ddeml":
            if fn == "WDML_InvokeCallback" and pid in explorers:
                a = re.search(r"invoking CB\[[0-9A-Fa-f]+\] \(([0-9a-f]+) ", rest)
                if a and int(a.group(1), 16) not in (0x80a2, 0x80b2):
                    t = int(a.group(1), 16)
                    yield "explorer ShellDDE callback", DDE_TYPES.get(t, hex(t))
            elif fn in ("DdeConnect", "DdeConnectList", "DdeClientTransaction") and pid not in explorers:
                yield "app DDE client " + fn, None
        elif ch == "clipboard" and cls == "trace" and pid not in explorers:
            if fn not in ("RegisterClipboardFormatW", "RegisterClipboardFormatA"):
                yield "app clipboard " + fn, None


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    results = json.load(open(sys.argv[1]))["results"]
    apps = sorted(r["id"] for r in results)
    uses = collections.defaultdict(set)
    for r in results:
        for run in r.get("trace_runs") or []:
            path = os.path.join(RUNS, run or "", "record", "engine.log")
            if run and os.path.isfile(path):
                for call, detail in calls_in(path):
                    uses[(call, detail)].add(r["id"])
    print(f"{len(apps)} apps\n\n| call | apps |\n|---|---|")
    for (call, detail), a in sorted(uses.items(), key=lambda kv: (kv[0][0], kv[0][1] or "")):
        who = "all" if len(a) == len(apps) else f"{len(a)}: " + ", ".join(sorted(a))
        print(f"| {call}{f' `{detail}`' if detail else ''} | {who} |")


if __name__ == "__main__":
    main()
