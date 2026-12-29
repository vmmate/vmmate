#!/usr/bin/env python3 -I
"""train-defaults.py: the merge train's default-change check (12 Nov).

Before a branch merges into a train, list every changed line in git diff <base>...<head> that sets or describes
a default: a DEFAULT_ON-style constant, a switch read whose unset value changes (== "1" against != "0"), an empty
configuration test, "default on/off" text, a d3d.json entry or a defaults table. The train stops on any hit in
code unless that branch is named as a flip, and the train record lists the hits per branch.

Usage: scripts/train-defaults.py [--base origin/main] <head>...   (exit 0 always; it reports, the lead decides)
The pattern is deliberately wide: it found TOK1's == Some(b"1") to != Some(b"0") flip, which a DEFAULT_ON-only
pattern missed. Lines under docs/, *.md and STATE-* files are printed separately as prose.
"""
import re
import subprocess
import sys

PAT = re.compile(
    r'DEFAULT_ON|default_on|DEFAULT_ENABLED|unwrap_or\((true|false)\)|"default"\s*:|const DEFAULT'
    r'|[!=]= *(Some|Ok)\(b?"[01]"\)|[!=]= *"[01]"|default[ -](on|off|enabled|disabled)|on by default|off by default'
    r'|\(&\[\]\)|Some\(b?"[^"]*"\) *=>|None *=> *(true|false|Some)|_ *=> *(return )?\w+::(On|Off|All|None)\b',
    re.I,
)


def table(path):
    return path.endswith("d3d.json") or "defaults" in path


def prose(path):
    return path.startswith("docs/") or path.endswith(".md") or "/STATE-" in path or path.startswith("STATE-")


def main(argv):
    base = "origin/main"
    if argv[:1] == ["--base"]:
        base, argv = argv[1], argv[2:]
    if not argv:
        print(__doc__.strip().splitlines()[-4])
        return 2
    for head in argv:
        diff = subprocess.run(["git", "diff", "-U0", "%s...%s" % (base, head)], capture_output=True, text=True,
                              errors="replace")
        if diff.returncode:
            print("== %s: git diff failed: %s" % (head, diff.stderr.strip()))
            continue
        code, text, path = [], [], None
        for line in diff.stdout.splitlines():
            if line.startswith("+++ "):
                path = line[6:].strip()
                continue
            if line[:1] not in "+-" or line.startswith(("+++", "---")) or not path:
                continue
            if PAT.search(line) or table(path):
                (text if prose(path) else code).append("  %s: %s" % (path, line[:160]))
        print("== %s: %d code line(s), %d prose line(s)" % (head, len(code), len(text)))
        if code or text:
            print("\n".join(code + ["  (prose)"] + text if text else code))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
