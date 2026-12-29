#!/usr/bin/env python3
"""tcc-quiet-check.py: prove a launch put no privacy (TCC) prompt, App Management notice or crash dialog on the
person's screen (TP1, 2026-11-10: a microphone prompt, two "prevented from modifying apps" notices and ~12
"Diagnostics Reporter is not open anymore" dialogs came from test runs).

  tcc-quiet-check.py [--settle S] -- <cmd> [args...]   run the command, then check the window it ran in
  tcc-quiet-check.py --since "2026-11-10 09:00:00" [--until "..."]   check a past window (local time)

It reads the unified log (no prompt, no privileges: `log show`) for:
  - tccd AUTHREQ_PROMPTING: a TCC prompt was put up (any service);
  - tccd decision events (Publishing <TCCDEvent: type=Create ...>) for a subject of ours: a prompt was answered
    or an App Management notice posted (kTCCServiceSystemPolicyAppBundles);
  - kernel "System Policy: ... deny" lines (App Management blocked a write or link into an app bundle);
  - ReportCrash recordCrashEvent: a macOS crash report (.ips) was written; ours if the process is ours;
  - launchd spawning "Diagnostics Reporter" (the crash dialog app; it is what leaves "... is not open anymore").
Prints one line per finding and "TCC-QUIET PASS" or "TCC-QUIET FAIL"; exit 0 / 1 (the command's own exit
status is printed, never mixed in). Events of other apps are listed as "other" and do not fail the check.
"""
import argparse
import datetime as dt
import os
import re
import subprocess
import sys
import time

OURS = re.compile(r"(/\.vmmate/|envhost|vmmate|/wine(64)?(-preloader)?\b|wineserver|xtajit)", re.I)
PRED = ('(process == "tccd" AND (eventMessage CONTAINS "AUTHREQ_PROMPTING" OR eventMessage CONTAINS "type=Create"))'
        ' OR (process == "kernel" AND eventMessage CONTAINS "System Policy:")'
        ' OR (process == "ReportCrash" AND eventMessage CONTAINS "recordCrashEvent")'
        ' OR (process == "launchd" AND eventMessage CONTAINS "Diagnostics Reporter")')
FMT = "%Y-%m-%d %H:%M:%S"


def log_lines(since, until):
    r = subprocess.run(["/usr/bin/log", "show", "--style", "compact", "--start", since, "--end", until,
                        "--predicate", PRED], capture_output=True, text=True, timeout=900)
    return [ln for ln in r.stdout.splitlines() if ln[:4].isdigit()]


def classify(line):
    """(kind, ours, text) for one log line, or None."""
    if "AUTHREQ_PROMPTING" in line:
        m = re.search(r"service=(\w+), subject=Sub:\{([^}]*)\}", line)
        svc, subj = (m.group(1), m.group(2)) if m else ("?", line)
        return ("tcc-prompt", bool(OURS.search(subj)), f"{svc} for {subj}")
    if "type=Create" in line:
        m = re.search(r"service=(\w+), identifier_type=\w+, identifier=([^>]*)>", line)
        if not m:
            return None
        kind = "app-management-notice" if m.group(1) == "kTCCServiceSystemPolicyAppBundles" else "tcc-decision"
        return (kind, bool(OURS.search(m.group(2))), f"{m.group(1)} for {m.group(2)}")
    if "System Policy:" in line:
        m = re.search(r"System Policy: (\S+)\((\d+)\) deny\(\d+\) (\S+) (.*)$", line)
        # (App Management guards app bundles against writes and links; data-vault stat denials are not it)
        if not m or ".app/" not in m.group(4) or not re.match(r"file-(link|write|unlink|rename)", m.group(3)):
            return None
        return ("app-management-deny", True, f"{m.group(1)}({m.group(2)}) {m.group(3)} {m.group(4)}")
    if "recordCrashEvent" in line:
        m = re.search(r"log: '([^']*)'", line)
        path = m.group(1) if m else line
        name = os.path.basename(path)
        # ours: wine and our binaries, cargo test binaries (<crate>-<16 hex>), our tools in target/ (groupx)
        ours = bool(re.match(r"(wine|wineserver|vmmate|envhost|xtajit|groupx)", name, re.I)
                    or re.match(r"[a-z0-9_]+-[0-9a-f]{16}-", name))
        return ("crash-report", ours, path)
    if "Diagnostics Reporter" in line and "spawned" in line:
        return ("crash-dialog-app", True, "launchd started Diagnostics Reporter")
    return None


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--since")
    ap.add_argument("--until")
    ap.add_argument("--settle", type=float, default=15.0, help="seconds to wait after the command (ReportCrash lags)")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    a = ap.parse_args(argv)
    cmd = a.cmd[1:] if a.cmd[:1] == ["--"] else a.cmd
    if not cmd and not a.since:
        ap.error("give a command after -- or --since")
    since = a.since or dt.datetime.now().strftime(FMT)
    if cmd:
        rc = subprocess.run(cmd).returncode
        print(f"# command exit status {rc}")
        time.sleep(a.settle)
    until = a.until or (dt.datetime.now() + dt.timedelta(seconds=1)).strftime(FMT)
    fail = 0
    for ln in log_lines(since, until):
        c = classify(ln)
        if not c:
            continue
        kind, ours, text = c
        # a Diagnostics Reporter launch is a dialog whoever crashed; everything else counts when it is ours
        bad = ours or kind == "crash-dialog-app" or kind == "tcc-prompt"
        fail += bad
        print(f"{'FAIL' if bad else 'other'} {ln[:23]} {kind}: {text}")
    print(f"TCC-QUIET {'FAIL' if fail else 'PASS'} window {since} .. {until} findings {fail}")
    return 1 if fail else 0


if __name__ == "__main__":
    sys.exit(main())
