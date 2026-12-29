#!/usr/bin/env python3
"""The Python side of scripts/home-guard.sh: importing it stops the script (exit 78) before anything
is created when this account's development data is in another folder and ~/.vmmate does not lead there.

  homeguard.py              the check alone
  homeguard.py --selftest   both sides in throwaway homes, and every script that creates folders
                            under ~/.vmmate uses one of them"""
import os
import re
import subprocess
import sys
import tempfile

MARK = "engines/wine-arm64x-wow-ref1"


def problem(user_home):
    """Why nothing may be created under <user_home>/.vmmate, or None."""
    h = os.path.join(user_home, ".vmmate")
    if os.path.islink(h) and not os.path.isdir(h):
        return f"~/.vmmate is a link to {os.readlink(h)}, which is not there. Nothing was created."
    try:
        names = sorted(n for n in os.listdir(user_home) if n.startswith("."))
    except OSError:
        return None
    for n in names:
        d = os.path.join(user_home, n)
        if not (os.path.isdir(os.path.join(d, "bases")) and os.path.isdir(os.path.join(d, MARK))):
            continue
        if os.path.exists(h) and os.path.samefile(d, h):
            continue
        what = ("~/.vmmate is a separate folder: look at it by hand before you replace it."
                if os.path.exists(h) else f"Make both names one folder first: ln -s {n} ~/.vmmate")
        return (f"this account's VMMate development data is in {d}, and ~/.vmmate does not lead there. "
                f"Nothing was created.\n{what}")
    return None


def check():
    why = problem(os.path.expanduser("~"))
    if why:
        print("stop: " + why, file=sys.stderr)
        sys.exit(78)


# Scripts that name ~/.vmmate and create folders, but none under the real one.
NOT_THERE = {
    "scripts/home-guard.sh": "the check itself",
    "scripts/homeguard.py": "the check itself",
    "engine/pe-shims/build.sh": "reads the toolchain; writes to the folder it is given",
    "scripts/bench-validity.py": "reads run logs; its self-test uses a temporary folder",
    "scripts/build-module.py": "reads engines; writes to the build folder",
    "scripts/bulk-prune.py": "creates folders on the bulk volume and in its self-test's home",
    "scripts/comreg-probe.py": "reads a base; works in a temporary folder",
    "scripts/d3d_evidence.py": "reads run logs; its self-test uses a temporary folder",
    "scripts/gen-text-tables.py": "reads Wine sources; writes to the repository",
    "scripts/gpudump.py": "a path in its self-test",
    "scripts/guestio.py": "writes only into a given environment",
    "scripts/pkg-scratch.py": "names the folder in a list of refused places",
    "scripts/pregate-stamp.py": "names this gate; its self-test uses a temporary folder",
    "scripts/testconsent.py": "writes only into a private test home; never into a person's ~/.vmmate",
    "tests/godot/moviemaker/build.sh": "reads the toolchain; works in a temporary folder",
}
CREATES = re.compile(r"\bmkdir\b|makedirs|\.mkdir\(|install -d|copytree|worktree add")
USES = re.compile(r"home-guard\.sh|\bhomeguard\b")
SELFTEST = re.compile(r"(^|/)(test[-_][^/]*|[^/]*-selftest)\.(sh|py)$")


def unguarded(root):
    """Scripts under scripts/, engine/ and tests/ that name the home folder, create folders and reach no guard."""
    text = {}
    for top in ("scripts", "engine", "tests"):
        for d, dirs, files in os.walk(os.path.join(root, top)):
            dirs[:] = [x for x in dirs if x != "__pycache__"]
            for f in files:
                if f.endswith((".sh", ".py")):
                    p = os.path.join(d, f)
                    with open(p, encoding="utf-8", errors="replace") as fh:
                        text[os.path.relpath(p, root)] = "\n".join(
                            x for x in fh.read().splitlines() if not x.lstrip().startswith("#"))
    good = {p for p, t in text.items() if USES.search(t)}
    while True:
        mods = "|".join(re.escape(os.path.basename(p)[:-3]) for p in good if p.endswith(".py"))
        libs = "|".join(re.escape(os.path.basename(p)) for p in good if p.endswith(".sh"))
        reach = re.compile(rf"^\s*(import|from)\s[^\n#]*\b({mods})\b|^\s*(\.|source)\s[^\n]*\b({libs})", re.M)
        more = {p for p, t in text.items() if p not in good and reach.search(t)}
        if not more:
            break
        good |= more
    home = re.compile(r"[\"'/{}]\.vmmate(?![\w.-])")
    return sorted(p for p, t in text.items() if p not in good and p not in NOT_THERE and not SELFTEST.search(p)
                  and home.search(t) and CREATES.search(t))


def selftest():
    here = os.path.dirname(os.path.realpath(__file__))
    root = os.path.dirname(here)
    bad = 0

    def case(name, make, want):
        nonlocal bad
        with tempfile.TemporaryDirectory(prefix="homeguard-") as t:
            home = os.path.join(t, "a home")
            os.mkdir(home)
            make(home)
            before = sorted(os.listdir(home))
            env = {"HOME": home, "PATH": "/usr/bin:/bin"}
            got = [subprocess.run(c, env=env, capture_output=True, text=True)
                   for c in ([sys.executable, "-I", os.path.join(here, "homeguard.py")],
                             ["bash", "-c", '. "$1"; echo went-on', "_", os.path.join(here, "home-guard.sh")],
                             [os.path.join(here, "with-lock.sh"), "homeguard-test", "true"])]
            made = sorted(set(os.listdir(home)) - set(before))
            ok = all(r.returncode == want for r in got) and (want == 0 or not made)
            if want:
                ok = ok and all("stop: " in r.stderr for r in got) and "went-on" not in got[1].stdout
            print(f"{'ok  ' if ok else 'FAIL'} {name}")
            if not ok:
                bad += 1
                print("     ", [(r.returncode, r.stderr[-200:]) for r in got], made)

    def data(home, name):
        os.makedirs(os.path.join(home, name, "bases"))
        os.makedirs(os.path.join(home, name, MARK))

    case("a new Mac goes on", lambda h: None, 0)
    case("a real ~/.vmmate goes on", lambda h: data(h, ".vmmate"), 0)
    case("data elsewhere without a link stops", lambda h: data(h, ".older"), 78)
    case("data elsewhere beside an empty ~/.vmmate stops",
         lambda h: (data(h, ".older"), os.mkdir(os.path.join(h, ".vmmate"))), 78)
    case("a link to the data goes on",
         lambda h: (data(h, ".older"), os.symlink(".older", os.path.join(h, ".vmmate"))), 0)
    case("the data in ~/.vmmate with a link from another name goes on",
         lambda h: (data(h, ".vmmate"), os.symlink(".vmmate", os.path.join(h, ".older"))), 0)
    case("a link to nothing stops", lambda h: os.symlink(".gone", os.path.join(h, ".vmmate")), 78)
    left = unguarded(root)
    print(f"{'FAIL' if left else 'ok  '} every script that creates folders under ~/.vmmate uses the guard")
    for p in left:
        print("      " + p)
    return 1 if bad or left else 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    if sys.argv[1:]:
        sys.exit("usage: homeguard.py [--selftest]")
check()
