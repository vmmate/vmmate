#!/usr/bin/env python3 -I
"""Fail a `cargo test` log in which a test binary started but never printed its summary.

A test binary that ends its own process (a thread calling exit(0) mid-run, 2026-10-18: the egress
proxy test's watchdog) exits 0 without libtest's "test result:" line, and cargo goes on to the next
binary and exits 0: the gate passed with part of the suite never run. check.sh runs this on the
output of every `cargo test` gate (not `--no-run`): each "Running <binary>" / "Doc-tests <crate>"
header must be followed by a "test result:" line before the next header or the end.

A test that runs its own binary adds a `running`/`test result:` pair inside its parent's section; one
whose child is meant to stop before its summary would need an exception here (none does today).
`cargo test -v` prints test headers as "Running `target/...`", which this parser does not read: such a
log fails as unreadable (vacuous) rather than passing unchecked.

usage: test-summaries.py <log>   exit 0: every binary summarized; 1: some did not (listed); 2: usage
"""
import re
import sys

# cargo's headers only: `Running unittests src/lib.rs (target/...)`, `Running tests/x.rs (...)`,
# `Doc-tests crate` (not a test's own output, nor `-v`'s "Running `rustc ...`")
HEADER = re.compile(r"^\s+(Running) ((?:unittests |tests/|benches/|examples/)?[^`\s]\S*.*\(.*\))\s*$"
                    r"|^\s+(Doc-tests) (\S+)\s*$")
# not anchored: a child process may leave a partial line the summary lands on
RESULT = re.compile(r"test result: (ok|FAILED)\. \d+ passed")
RUNNING = re.compile(r"^running \d+ tests?$")


def unsummarized(lines):
    """The headers of test binaries that printed no summary. Within a header, every
    `running N tests` needs its `test result:` (a test that re-runs its own binary adds a pair)."""
    missing, header, runs, results = [], None, 0, 0

    def close():
        if header is not None and (results == 0 or results < runs):
            missing.append(header)

    for line in lines:
        line = line.rstrip("\n")
        m = HEADER.match(line)
        if m:
            close()
            header = f"{m.group(1) or m.group(3)} {m.group(2) or m.group(4)}"
            runs = results = 0
        elif RUNNING.match(line.strip()):
            runs += 1
        elif RESULT.search(line):
            results += 1
    close()
    return missing


def vacuous(lines):
    """Test output with no cargo header at all (`-q`, or headers this parser cannot see)."""
    return any(RUNNING.match(l.strip()) for l in lines) and not any(HEADER.match(l.rstrip("\n")) for l in lines)


def main():
    if len(sys.argv) != 2:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    with open(sys.argv[1], errors="replace") as f:
        lines = f.readlines()
    if vacuous(lines):
        print("test output without cargo's 'Running' headers (-q?): the summaries cannot be checked")
        return 1
    missing = unsummarized(lines)
    for h in missing:
        print(f"no 'test result:' summary after: {h} (the test binary ended early; part of the suite did not run)")
    return 1 if missing else 0


def _selftest():
    ok = ["   Compiling x", "     Running unittests src/lib.rs (target/debug/deps/a-1)", "", "running 2 tests",
          "..", "test result: ok. 2 passed; 0 failed", "     Running tests/b.rs (target/debug/deps/b-2)",
          "running 0 tests", "test result: ok. 0 passed", "   Doc-tests a", "running 1 test", ".",
          "test result: ok. 1 passed"]
    assert unsummarized(ok) == [], unsummarized(ok)
    cut = ok[:5] + ok[6:]  # the first binary's summary missing, the next one runs
    assert unsummarized(cut) == ["Running unittests src/lib.rs (target/debug/deps/a-1)"], unsummarized(cut)
    assert unsummarized(ok[:-1]) == ["Doc-tests a"]
    assert unsummarized([]) == []
    # a child process's partial line, then the summary on the same line
    glued = ok[:5] + ["child output without newline" + "test result: ok. 2 passed; 0 failed"] + ok[6:]
    assert unsummarized(glued) == [], unsummarized(glued)
    # a test's own line starting with "Running" is no header; cargo -v's rustc lines neither
    noise = ok[:4] + ["Running the helper", "     Running `rustc --crate-name x`"] + ok[4:]
    assert unsummarized(noise) == [], unsummarized(noise)
    # a test that re-runs its binary (its pair inside), then the parent ends early
    reexec = ok[:5] + ["running 1 test", ".", "test result: ok. 1 passed"] + ok[6:]
    assert unsummarized(reexec) == ["Running unittests src/lib.rs (target/debug/deps/a-1)"], unsummarized(reexec)
    # -q: no headers at all
    assert vacuous(["running 3 tests", "...", "test result: ok. 3 passed"])
    assert not vacuous(ok)


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        _selftest()
        print("ok")
        sys.exit(0)
    sys.exit(main())
