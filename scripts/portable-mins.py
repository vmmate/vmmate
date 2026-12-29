#!/usr/bin/env python3 -I
"""The per-crate floor of linux-pregate.sh's "tests portable crates" run.

A crate whose tests vanish from that run (moved into MACOS_ONLY, put behind a cfg, a test binary no longer built)
would otherwise show only as a SKIP line or a lower INFO  tests total, and the pregate would still pass. This reads
the run's log, credits each libtest summary to its package (the "Running ... (target/.../deps/<binary>-<hash>)"
header through cargo's --no-run artifact list, "Doc-tests <lib>" through the lib target's name) and checks every
package against its minimum in linux-pregate.sh's PORTABLE_MIN table. A package the run tested that has no minimum
fails too, so a new crate gets its floor when it lands.

usage: portable-mins.py --log <cargo test log> --map <cargo test --no-run --message-format=json output>
                        [--skip <crate>=<why> ...] <crate>=<minimum> ...
       portable-mins.py --selftest
exit 0: every package at or above its minimum; 1: not (one FAIL line each); 2: usage or unreadable input
"""
import json
import os
import re
import sys

HEADER = re.compile(r"^\s+Running (?:unittests |tests/|benches/|examples/)?\S.*\((\S+)\)\s*$|^\s+Doc-tests (\S+)\s*$")
RESULT = re.compile(r"test result: (?:ok|FAILED)\. (\d+) passed")


def package_of(pkg_id):
    """cargo's package id -> package name: 'path+file:///a/b#name@1.0', 'path+file:///a/name#1.0' or the older
    'name 1.0 (path+file:///a/name)'."""
    if "#" in pkg_id:
        path, frag = pkg_id.split("#", 1)
        return frag.split("@", 1)[0] if "@" in frag else path.rstrip("/").rsplit("/", 1)[-1]
    return pkg_id.split(" ", 1)[0]


def artifact_map(lines):
    """--no-run's JSON lines -> ({test binary file stem: package}, {lib target name: package})."""
    exes, libs = {}, {}
    for line in lines:
        try:
            m = json.loads(line)
        except ValueError:
            continue
        if m.get("reason") != "compiler-artifact":
            continue
        pkg = package_of(m.get("package_id", ""))
        if m.get("executable") and m.get("profile", {}).get("test"):
            exes[os.path.splitext(os.path.basename(m["executable"]))[0]] = pkg
        if any(k.endswith("lib") or k == "proc-macro" for k in m.get("target", {}).get("kind", [])):
            libs[m["target"]["name"].replace("-", "_")] = pkg
    return exes, libs


def counts(lines, exes, libs):
    """The log's passed tests per package (each binary's last summary: a test that re-runs its own binary prints
    its child's summary first) and the headers no package was found for."""
    per, unknown, cur, last = {}, [], None, None

    def close():
        if cur is not None and last is not None:
            per[cur] = per.get(cur, 0) + last

    for line in lines:
        m = HEADER.match(line.rstrip("\n"))
        if m:
            close()
            last = None
            if m.group(1):
                cur = exes.get(os.path.splitext(os.path.basename(m.group(1)))[0])
            else:
                cur = libs.get(m.group(2).replace("-", "_"))
            if cur is None:
                unknown.append(line.strip())
            continue
        r = RESULT.search(line)
        if r:
            last = int(r.group(1))
    close()
    return per, unknown


def check(per, unknown, mins, skips):
    """FAIL lines: a package under its minimum (0 when it did not run, with its MACOS_ONLY reason if any), a package
    that ran without a minimum, a header the artifact list does not name."""
    out = []
    for c in sorted(mins):
        n = per.get(c, 0)
        if n < mins[c]:
            why = f" (in MACOS_ONLY: {skips[c]})" if c in skips else (" (no test binary of it ran)" if c not in per else "")
            out.append(f"FAIL  {c}: {n} tests passed, minimum {mins[c]}{why}")
    for c in sorted(set(per) - set(mins)):
        out.append(f"FAIL  {c}: {per[c]} tests passed and no minimum: add [{c}]=N to PORTABLE_MIN in scripts/linux-pregate.sh")
    for h in unknown:
        out.append(f"FAIL  no package for test binary header: {h}")
    return out


def pairs(args, flag):
    d = {}
    for a in args:
        k, sep, v = a.partition("=")
        if not sep or not k:
            raise ValueError(f"{flag}: expected <crate>=<value>, got {a!r}")
        d[k] = v
    return d


def selftest():
    art = [json.dumps({"reason": "compiler-artifact", "package_id": "path+file:///w/crates/aa#0.1.0",
                       "target": {"kind": ["lib"], "name": "aa"}, "profile": {"test": True},
                       "executable": "/w/target/debug/deps/aa-11"}),
           json.dumps({"reason": "compiler-artifact", "package_id": "path+file:///w/crates/bb-x#bb@0.1.0",
                       "target": {"kind": ["test"], "name": "it"}, "profile": {"test": True},
                       "executable": "/w/target/debug/deps/it-22"}),
           json.dumps({"reason": "compiler-artifact", "package_id": "path+file:///w/crates/bb-x#bb@0.1.0",
                       "target": {"kind": ["cdylib", "rlib"], "name": "bb"}, "profile": {"test": False},
                       "executable": None}),
           "not json"]
    exes, libs = artifact_map(art)
    assert exes == {"aa-11": "aa", "it-22": "bb"} and libs == {"aa": "aa", "bb": "bb"}, (exes, libs)
    assert package_of("cc 0.1.0 (path+file:///w/cc)") == "cc"
    log = ["     Running unittests src/lib.rs (target/debug/deps/aa-11)", "running 3 tests",
           "running 1 test", "test result: ok. 1 passed; 0 failed", "test result: ok. 3 passed; 0 failed",
           "     Running tests/it.rs (target/debug/deps/it-22)", "test result: FAILED. 4 passed; 1 failed",
           "   Doc-tests bb", "test result: ok. 2 passed; 0 failed", "   Doc-tests aa", "running 0 tests",
           "test result: ok. 0 passed; 0 failed"]
    per, unknown = counts(log, exes, libs)
    assert per == {"aa": 3, "bb": 6} and unknown == [], (per, unknown)
    assert check(per, unknown, {"aa": 3, "bb": 6}, {}) == []
    assert check(per, unknown, {"aa": 3, "bb": 7}, {}) == ["FAIL  bb: 6 tests passed, minimum 7"]
    # moved into MACOS_ONLY: it no longer runs, its minimum still stands
    assert check({"bb": 6}, [], {"aa": 3, "bb": 6}, {"aa": "links Apple frameworks"}) == [
        "FAIL  aa: 0 tests passed, minimum 3 (in MACOS_ONLY: links Apple frameworks)"]
    assert check({"bb": 6}, [], {"aa": 3, "bb": 6}, {}) == ["FAIL  aa: 0 tests passed, minimum 3 (no test binary of it ran)"]
    assert check(per, unknown, {"aa": 3}, {})[0].startswith("FAIL  bb: 6 tests passed and no minimum")
    per, unknown = counts(["     Running tests/z.rs (target/debug/deps/z-9)", "test result: ok. 1 passed"], exes, libs)
    assert unknown == ["Running tests/z.rs (target/debug/deps/z-9)"], unknown
    assert pairs(["a=1", "b-c=2"], "min") == {"a": "1", "b-c": "2"}
    print("portable-mins selftest: ok")
    return 0


def main(argv):
    if argv == ["--selftest"]:
        return selftest()
    log = amap = None
    skips, rest, i = [], [], 0
    while i < len(argv):
        if argv[i] in ("--log", "--map", "--skip") and i + 1 < len(argv):
            if argv[i] == "--log":
                log = argv[i + 1]
            elif argv[i] == "--map":
                amap = argv[i + 1]
            else:
                skips.append(argv[i + 1])
            i += 2
        else:
            rest.append(argv[i])
            i += 1
    try:
        if not log or not amap or not rest:
            raise ValueError("--log, --map and at least one <crate>=<minimum> are needed")
        mins = {k: int(v) for k, v in pairs(rest, "minimum").items()}
        sk = pairs(skips, "--skip")
        with open(log, errors="replace") as f:
            lines = f.readlines()
        with open(amap, errors="replace") as f:
            exes, libs = artifact_map(f)
    except (OSError, ValueError) as e:
        print(f"portable-mins.py: {e}", file=sys.stderr)
        print(__doc__.strip().split("usage: ")[1].split("\nexit")[0], file=sys.stderr)
        return 2
    if not exes:
        print("FAIL  the --no-run artifact list names no test binary: nothing to check against")
        return 1
    per, unknown = counts(lines, exes, libs)
    out = check(per, unknown, mins, sk)
    for line in out:
        print(line)
    print(f"INFO  portable test minimums: {len(per)} packages ran, {len(mins)} minimums, {len(out)} failing")
    return 1 if out else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
