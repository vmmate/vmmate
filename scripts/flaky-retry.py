#!/usr/bin/env python3 -I
"""Quarantine for known load-sensitive tests (check.sh run phase).

usage: flaky-retry.py [--gpu-gate] --gate NAME <log> -- <gate command...>
       flaky-retry.py --blocks <log>
       flaky-retry.py --selftest

check.sh calls this when a `cargo test` gate failed, with the gate's log and command. If every test that
failed is listed in scripts/flaky-tests.txt, each one runs once more, alone (its test binary with
--exact <name> --test-threads=1, the gate's env K=V settings, in its package directory as cargo runs it),
and the gate counts as passed only if every retry passes. Anything else is not retried: a failure of an
unlisted test, a test binary that ended without its summary (a crash), a doctest, a gate whose cargo
stopped at the first failing binary (check.sh passes --no-fail-fast, so every binary ran), or a log
whose failures cannot be read. Nothing is skipped: a quarantined test still runs in its gate, and a
failure that reproduces alone fails the gate.

Every retry prints RETRY lines and appends "<epoch> <gate> <binary> <test> <pass|fail> <panic>" to
$VMMATE_FLAKY_LOG (default ~/.vmmate/logs/flaky-retries.tsv; "" turns it off; <panic>: the first line
of the gate run's panic message, or -), so a listed test that no longer flakes can come off the list, and
one that flakes often gets a root cause.

--blocks <log>: check.sh's FAIL branches print this before a failed gate's tail: each failing test's own
output (libtest's "---- <test> stdout ----" block up to the next block or the final list; with --nocapture,
where there are no blocks, its "thread '<test>' panicked at" lines), at most BLOCK_LINES lines of LINE_MAX
characters each (a longer block keeps its head and its tail, where the panic is), for the first BLOCK_TESTS
failing tests. Always exits 0.

scripts/flaky-tests.txt: one test per line, "<binary> <test path> [cpu]" (the test binary's name before its
hash, e.g. vmmate_input; the test path as libtest prints it); # starts a comment. In a GPU gate
(--gpu-gate: check.sh's gpu_run) only entries marked cpu are retried: the retry runs outside gpu_run's
deadline and liveness probe, and its timeout kills the test.

exit 0: every failure was quarantined and passed alone; 1: a retry failed too; 2: not retried (above).
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
LIST = os.path.join(HERE, "flaky-tests.txt")
HEADER = re.compile(r"^\s+Running (?:unittests |tests/|benches/|examples/)?\S.*\((.+)\)\s*$")
DOCTESTS = re.compile(r"^\s+Doc-tests \S+\s*$")
RESULT = re.compile(r"test result: (ok|FAILED)\. \d+ passed; (\d+) failed")
FAILURE = re.compile(r"^    (\S+)$")
TARGETS_FAILED = re.compile(r"^error: \d+ targets? failed:")
RETRY_TIMEOUT = 600
BLOCK_LINES, BLOCK_HEAD, LINE_MAX, BLOCK_TESTS = 40, 10, 300, 5


def load_list(path=LIST):
    """{(binary, test): cpu-only marker}"""
    out = {}
    with open(path) as f:
        for line in f:
            words = line.split("#", 1)[0].split()
            if len(words) == 2 or (len(words) == 3 and words[2] == "cpu"):
                out[(words[0], words[1])] = len(words) == 3
            elif words:
                raise SystemExit(f"flaky-retry.py: bad line in {path}: {line.strip()}")
    return out


def binary_name(path):
    base = os.path.basename(path)
    return base.rsplit("-", 1)[0] if "-" in base else base


def failures(lines):
    """[(binary path, test)] of every failed test, or a reason string when the log cannot be trusted."""
    found, binary, listing, names, in_block = [], None, False, [], False
    for line in lines:
        line = line.rstrip("\n")
        if line.startswith("test-par: "):
            binary, in_block = None, False  # test-par's trailer repeats the failing binaries' tails
            continue
        if line.startswith("---- ") and line.endswith(" ----"):
            in_block = True  # a failed test's own output until the final list: no cargo header in it
        m = None if in_block else HEADER.match(line)
        if m:
            binary, listing, names = m.group(1).strip(), False, []
            continue
        if DOCTESTS.match(line):
            binary, listing, names = "<doctests>", False, []
            continue
        if binary is None:
            continue
        if line.strip() == "failures:":
            listing, names, in_block = True, [], False  # the last list before the summary is libtest's own
            continue
        r = RESULT.search(line)
        if r:
            failed = int(r.group(2))
            if failed:
                if binary == "<doctests>":
                    return "a doctest failed"
                if not listing or len(names) != failed:
                    return f"cannot read the {failed} failures of {binary}"
                found += [(binary, n) for n in names]
            listing, names = False, []
            continue
        if listing:
            f = FAILURE.match(line)
            if f:
                names.append(f.group(1))
            elif line.strip() and not line.startswith("---- "):
                names = []  # a test's own output inside a ---- block, not the final list
    return found


def test_output(lines, test):
    """The failing test's own output lines: its "---- <test> stdout ----" block (to the next block or the final
    "failures:" list), else (--nocapture: no blocks) the "thread '<test>' panicked at" line and the message lines
    after it, up to a blank line or the next "test " line."""
    lines = [x.rstrip("\n") for x in lines]
    head = f"---- {test} stdout ----"
    for i, line in enumerate(lines):
        if line == head:
            out = [line]
            for x in lines[i + 1:]:
                if (x.startswith("---- ") and x.endswith(" ----")) or x.strip() == "failures:":
                    break
                out.append(x)
            return out
    needle, out = f"thread '{test}' panicked at", []
    for i, line in enumerate(lines):
        if needle in line:
            out.append(line[line.index(needle):])
            for x in lines[i + 1:i + BLOCK_LINES]:
                if not x.strip() or x.startswith("test ") or "' panicked at" in x:
                    break
                out.append(x)
    return out


def panic_line(block):
    """The first line of the panic message in a test's output, or None: the line after "panicked at <file>:", or
    the old one-line form's text after "panicked at "."""
    for i, line in enumerate(block):
        if "' panicked at " in line:
            rest = line.split("' panicked at ", 1)[1]
            if rest.endswith(":") and i + 1 < len(block) and block[i + 1].strip():
                return block[i + 1].strip()
            return rest.strip()
    return None


def clip(line):
    return line if len(line) <= LINE_MAX else line[:LINE_MAX - 3] + "..."


def blocks(log):
    """check.sh's evidence lines for a failed gate log: each failing test's output, capped (BLOCK_LINES lines of
    LINE_MAX characters; a longer one keeps its first BLOCK_HEAD and its last lines)."""
    try:
        with open(log, errors="replace") as f:
            lines = f.readlines()
    except OSError:
        return []
    found = failures(lines)
    if isinstance(found, str) or not found:
        return []
    out = []
    if len(found) > BLOCK_TESTS:
        out.append(f"      | [{len(found) - BLOCK_TESTS} more failing tests not shown: the whole log has them]")
    lines = [x.rstrip("\n") for x in lines]
    for b, t in found[:BLOCK_TESTS]:
        block = test_output(lines, t)
        if not block:
            continue
        if len(block) > BLOCK_LINES:
            tail = BLOCK_LINES - BLOCK_HEAD - 1
            block = block[:BLOCK_HEAD] + [f"[... {len(block) - BLOCK_HEAD - tail} lines of {binary_name(b)} {t} cut ...]"] + block[-tail:]
        out += [f"      | {clip(x)}" for x in block]
    return out


def gate_env(cmd):
    """The env K=V settings at the head of a gate command."""
    env = {}
    if cmd[:1] == ["env"]:
        for a in cmd[1:]:
            if "=" not in a or a.startswith("-"):
                break
            k, v = a.split("=", 1)
            env[k] = v
    return env


def package_dirs():
    """Test binary name -> (its package's directory, package name): cargo runs a test binary there."""
    meta = json.loads(subprocess.run(["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1"],
                                     capture_output=True, text=True, check=True).stdout)
    dirs = {}
    for p in meta["packages"]:
        d = os.path.dirname(p["manifest_path"])
        for t in p["targets"]:
            dirs.setdefault(t["name"].replace("-", "_"), (d, p["name"]))
    return dirs


def note(gate, binary, test, outcome, panic=None):
    log = os.environ.get("VMMATE_FLAKY_LOG", os.path.expanduser("~/.vmmate/logs/flaky-retries.tsv"))
    if not log:
        return
    panic = clip(re.sub(r"[\t\r\n]", " ", panic)) if panic else "-"
    try:
        os.makedirs(os.path.dirname(log), exist_ok=True)
        with open(log, "a") as f:
            f.write(f"{int(time.time())}\t{gate}\t{binary}\t{test}\t{outcome}\t{panic}\n")
    except OSError:
        pass


def retry(gate, log, cmd, listed, dirs=None, gpu=False):
    with open(log, errors="replace") as f:
        lines = f.readlines()
    # cargo names each failing binary; without --no-fail-fast it stops there (no "N targets failed" at the end)
    if any("error: test failed, to rerun pass" in l for l in lines) and not any(TARGETS_FAILED.match(l) for l in lines):
        print(f"RETRY {gate}: not retried (cargo stopped at the first failing binary; the rest never ran)")
        return 2
    found = failures(lines)
    if isinstance(found, str) or not found:
        print(f"RETRY {gate}: not retried ({found or 'no failed test in the log'})")
        return 2
    other = [f"{binary_name(b)} {t}" for b, t in found if (binary_name(b), t) not in listed]
    if other:
        print(f"RETRY {gate}: not retried (not quarantined: {', '.join(other)})")
        return 2
    gpu_tests = [f"{binary_name(b)} {t}" for b, t in found if gpu and not listed[(binary_name(b), t)]]
    if gpu_tests:
        print(f"RETRY {gate}: not retried (a GPU gate, and not marked cpu in flaky-tests.txt: {', '.join(gpu_tests)})")
        return 2
    dirs = package_dirs() if dirs is None else dirs
    env = dict(os.environ, **gate_env(cmd))
    rc = 0
    for b, t in found:
        name = binary_name(b)
        cwd, pkg = dirs.get(name, (os.getcwd(), name))
        print(f"RETRY {gate}: quarantined test {name} {t} failed; running it once more alone (scripts/flaky-tests.txt)")
        try:
            p = subprocess.run([os.path.join(os.getcwd(), b), "--exact", t, "--test-threads=1"], cwd=cwd,
                               capture_output=True, text=True, timeout=RETRY_TIMEOUT,
                               env=dict(env, CARGO_MANIFEST_DIR=cwd, CARGO_PKG_NAME=pkg))
            ok = p.returncode == 0 and "test result: ok. 1 passed" in p.stdout
            out = p.stdout + p.stderr
        except (OSError, subprocess.TimeoutExpired) as e:
            ok, out = False, str(e)
        note(gate, name, t, "pass" if ok else "fail", panic_line(test_output(lines, t)))
        if ok:
            print(f"RETRY {gate}: {name} {t} passed alone: counted as a pass")
        else:
            print(f"RETRY {gate}: {name} {t} FAILED again alone: a real failure")
            print("".join(out.splitlines(keepends=True)[-20:]), end="")
            rc = 1
    return rc


def selftest_gate_evidence(d, big):
    """check.sh's gate_evidence (taken from check.sh as it is) in bash: the blocks before the tail, the copy under
    VMMATE_CHECK_LOGS/<rev>-<pid>/ with the gate name sanitised, a linked log or log root refused, two failures of
    one name kept apart, 30 runs kept."""
    text = open(os.path.join(HERE, "check.sh")).read()
    fn = re.search(r"^gate_evidence\(\) \{\n.*?^\}\n", text, re.M | re.S)
    assert fn, "check.sh has no gate_evidence"
    root, logs = os.path.join(d, "check-logs"), os.path.join(d, "gate-logs")
    os.makedirs(logs)
    with open(os.path.join(logs, "big.log"), "w") as f:
        f.write("\n".join(big) + "\n")
    os.symlink(os.path.join(logs, "big.log"), os.path.join(logs, "link.log"))
    for i in range(31):  # older runs: with the new one, the two oldest are beyond the newest 30
        os.makedirs(os.path.join(root, f"old{i:02d}-1"))
        os.utime(os.path.join(root, f"old{i:02d}-1"), (1000 + i, 1000 + i))
    os.makedirs(os.path.join(root, "keep me"))  # not a run directory name: never removed
    os.makedirs(os.path.join(root, "old00-1 x"))  # a name with a space (and the old00-1 prefix): never split or counted
    script = fn.group(0) + f"""
cd {HERE}/..
export VMMATE_CHECK_LOGS={root}
gate_evidence 'tests (cargo test --workspace; a/../b)' {logs}/big.log
gate_evidence 'tests (cargo test --workspace; a/../b)' {logs}/big.log
gate_evidence linked {logs}/link.log
gate_evidence missing {logs}/missing.log
echo "rd=$(git rev-parse --short HEAD 2>/dev/null || echo norev)-$$"
VMMATE_CHECK_LOGS= gate_evidence off {logs}/big.log
"""
    p = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=120)
    assert p.returncode == 0, p
    out = p.stdout.splitlines()
    rd = os.path.join(root, next(x for x in out if x.startswith("rd=")).split("=", 1)[1])
    name = "tests__cargo_test_--workspace__a_.._b_"
    assert sorted(os.listdir(rd)) == [name + ".2.log", name + ".log"], os.listdir(rd)
    assert open(os.path.join(rd, name + ".log")).read() == "\n".join(big) + "\n"
    assert out.count(f"      whole log: {rd}/{name}.log") == 1 and f"      whole log: {rd}/{name}.2.log" in out, out
    assert sum(1 for x in out if x.startswith("      | ")) == 3 * BLOCK_LINES, out  # big twice and off; never the link
    assert out[0] == "      | ---- a::flaky stdout ----" and out[BLOCK_LINES - 2] == "      | big", out[:BLOCK_LINES]
    assert not any("linked" in x or "missing" in x or "off" in x for x in os.listdir(rd))
    runs = sorted(os.listdir(root))
    assert "old01-1" not in runs and "old02-1" in runs and "keep me" in runs and "old00-1 x" in runs and len(runs) == 32, runs
    # the size cap: the oldest runs go while the kept logs pass VMMATE_CHECK_LOGS_MAX_MB; a failed copy is removed
    root2 = os.path.join(d, "check-logs2")
    for i, (nm, size) in enumerate((("a-1", 2 << 20), ("b-1", 10))):
        os.makedirs(os.path.join(root2, nm))
        with open(os.path.join(root2, nm, "g.log"), "wb") as f:
            f.write(b"x" * size)
        os.utime(os.path.join(root2, nm), (1000 + i, 1000 + i))
    shutil.copy(os.path.join(logs, "big.log"), os.path.join(logs, "unreadable.log"))
    os.chmod(os.path.join(logs, "unreadable.log"), 0)
    p = subprocess.run(["bash", "-c", fn.group(0) + f"cd {HERE}/..\nexport VMMATE_CHECK_LOGS={root2} VMMATE_CHECK_LOGS_MAX_MB=1\n"
                        f"gate_evidence u {logs}/unreadable.log\ngate_evidence k {logs}/big.log\n"],
                       capture_output=True, text=True, timeout=60)
    os.chmod(os.path.join(logs, "unreadable.log"), 0o600)
    kept = sorted(os.listdir(root2))
    assert p.returncode == 0 and "a-1" not in kept and "b-1" in kept and len(kept) == 2, (p, kept)
    new = [x for x in kept if x != "b-1"][0]
    assert os.listdir(os.path.join(root2, new)) == ["k.log"], os.listdir(os.path.join(root2, new))  # u's copy failed
    # a log root that is a link: no copy at all
    os.symlink(rd, os.path.join(d, "root-link"))
    p = subprocess.run(["bash", "-c", fn.group(0) + f"cd {HERE}/..\nVMMATE_CHECK_LOGS={d}/root-link gate_evidence x {logs}/big.log"],
                       capture_output=True, text=True, timeout=60)
    assert p.returncode == 0 and "whole log" not in p.stdout and not any(x.startswith("x") for x in os.listdir(rd)), p


def _selftest():
    d = os.path.realpath(tempfile.mkdtemp(prefix="flaky-retry-selftest."))
    saved = os.environ.get("VMMATE_FLAKY_LOG")
    os.environ["VMMATE_FLAKY_LOG"] = os.path.join(d, "retries.tsv")
    cwd = os.getcwd()
    try:
        # a fake test binary: passes --exact <test> unless <test> is named in $d/bad
        exe = os.path.join(d, "target/debug/deps/demo_crate-0123abcd")
        os.makedirs(os.path.dirname(exe))
        with open(exe, "w") as f:
            f.write("#!/bin/sh\n[ \"$1\" = --exact ] && [ \"$3\" = --test-threads=1 ] || exit 64\n"
                    f"[ \"$(pwd -P)\" = \"{d}\" ] && [ \"$GATE_SETTING\" = 7 ] || exit 65\n"
                    f"grep -qx \"$2\" \"{d}/bad\" && {{ echo 'test result: FAILED. 0 passed; 1 failed'; exit 101; }}\n"
                    "echo \"test $2 ... ok\"; echo 'test result: ok. 1 passed; 0 failed'\n")
        os.chmod(exe, 0o755)
        head = ["   Compiling demo", "     Running unittests src/lib.rs (target/debug/deps/demo_crate-0123abcd)", "",
                "running 3 tests", "test a::flaky ... FAILED", "test a::good ... ok", "test a::other ... ok", "",
                "failures:", "", "---- a::flaky stdout ----", "panicked: failures:", "    not::this", "", "failures:",
                "    a::flaky", "", "test result: FAILED. 2 passed; 1 failed; 0 ignored",
                "error: test failed, to rerun pass `-p demo --lib`",
                "     Running tests/x.rs (target/debug/deps/x-99)", "running 1 test",
                "test result: ok. 1 passed; 0 failed", "error: 1 target failed:", "    `-p demo --lib`"]
        listed = {("demo_crate", "a::flaky"): False}
        dirs = {"demo_crate": (d, "demo")}
        cmd = ["env", "GATE_SETTING=7", "cargo", "test", "--no-fail-fast", "-p", "demo"]
        os.chdir(d)

        def run(lines, lst=listed, bad="", gpu=False):
            with open(os.path.join(d, "bad"), "w") as f:
                f.write(bad)
            with open(os.path.join(d, "log"), "w") as f:
                f.write("\n".join(lines) + "\n")
            return retry("tests", os.path.join(d, "log"), cmd, lst, dirs, gpu)

        assert failures(head) == [("target/debug/deps/demo_crate-0123abcd", "a::flaky")], failures(head)
        assert run(head) == 0  # quarantined, passes alone
        assert run(head, bad="a::flaky\n") == 1  # fails alone too: a real failure
        assert run(head, lst={}) == 2  # not listed: never retried
        assert run(head, gpu=True) == 2  # a GPU gate retries only entries marked cpu
        assert run(head, lst={("demo_crate", "a::flaky"): True}, gpu=True) == 0
        # a cargo header printed by a test inside its ---- block does not re-target the binary
        inner = head[:11] + ["     Running unittests src/lib.rs (target/debug/deps/other-1)"] + head[11:]
        assert failures(inner) == failures(head), failures(inner)
        two = head[:4] + ["test a::flaky ... FAILED", "test a::good ... FAILED"] + head[6:15] + \
            ["    a::flaky", "    a::good", "", "test result: FAILED. 1 passed; 2 failed; 0 ignored"]
        assert run(two) == 2  # one listed and one not
        assert run(two, lst={**listed, ("demo_crate", "a::good"): False}) == 0
        assert run(head[:16] + ["test result: FAILED. 2 passed; 2 failed"]) == 2  # the count does not match
        assert run(head[:10]) == 2  # crashed: no summary
        assert run(head[:18] + ["error: test failed, to rerun pass `-p demo --lib`"]) == 2  # fail-fast cargo
        doc = ["   Doc-tests demo", "running 1 test", "failures:", "    src/lib.rs - f (line 3)",
               "test result: FAILED. 0 passed; 1 failed"]
        assert run(head[:22] + doc + head[22:]) == 2
        assert failures(head + ["test-par: FAILED (exit 101): x (in /w)", "failures:", "    a::flaky",
                                "test result: FAILED. 2 passed; 1 failed"]) == failures(head)
        assert gate_env(["env", "A=1", "B=x=y", "python3", "C=2"]) == {"A": "1", "B": "x=y"}
        assert gate_env(["cargo", "test"]) == {}
        # a retried test's panic: its first message line goes into the retry row (none in head's block: "-")
        pan = head[:11] + ["dB right 19.2 wrong 18.9", "thread 'a::flaky' panicked at src/metalfx_tests.rs:336:5:",
                           "right 19.2 dB <= 20", "note: run with `RUST_BACKTRACE=1`"] + head[13:]
        assert run(pan) == 0
        with open(os.environ["VMMATE_FLAKY_LOG"]) as f:
            rows = [l.split("\t")[2:] for l in f.read().splitlines()]
        assert rows == [["demo_crate", "a::flaky", "pass", "-"], ["demo_crate", "a::flaky", "fail", "-"],
                        ["demo_crate", "a::flaky", "pass", "-"], ["demo_crate", "a::flaky", "pass", "-"],
                        ["demo_crate", "a::good", "pass", "-"], ["demo_crate", "a::flaky", "pass", "right 19.2 dB <= 20"]], rows
        # --blocks: a failing test's eprintln lines and its panic, before check.sh's tail
        log = os.path.join(d, "log")

        def blk(lines):
            with open(log, "w") as f:
                f.write("\n".join(lines) + "\n")
            return [x[8:] for x in blocks(log)]  # without the "      | " prefix
        assert blk(pan) == ["---- a::flaky stdout ----", "dB right 19.2 wrong 18.9",
                            "thread 'a::flaky' panicked at src/metalfx_tests.rs:336:5:", "right 19.2 dB <= 20",
                            "note: run with `RUST_BACKTRACE=1`", ""], blk(pan)
        assert blk(head[:16]) == []  # no summary: failures() cannot read it, nothing printed (the tail still is)
        assert blocks(os.path.join(d, "missing.log")) == []
        # two failing tests: both blocks, in the final list's order
        two_b = head[:4] + ["test a::flaky ... FAILED", "test a::good ... FAILED", "test a::other ... ok", "",
                            "failures:", "", "---- a::flaky stdout ----", "eprintln one", "thread 'a::flaky' panicked at x.rs:1:1:",
                            "first", "", "---- a::good stdout ----", "thread 'a::good' panicked at y.rs:2:2:", "second", "",
                            "failures:", "    a::flaky", "    a::good", "", "test result: FAILED. 1 passed; 2 failed; 0 ignored"]
        got = blk(two_b)
        assert got[:5] == ["---- a::flaky stdout ----", "eprintln one", "thread 'a::flaky' panicked at x.rs:1:1:", "first", ""], got
        assert got[5:] == ["---- a::good stdout ----", "thread 'a::good' panicked at y.rs:2:2:", "second", ""], got
        # more than BLOCK_TESTS failing tests: the first BLOCK_TESTS blocks and how many more
        names = [f"a::t{i}" for i in range(BLOCK_TESTS + 2)]
        many = head[:4] + [f"test {n} ... FAILED" for n in names] + ["", "failures:", ""]
        for n in names:
            many += [f"---- {n} stdout ----", f"thread '{n}' panicked at m.rs:1:1:", n, ""]
        many += ["failures:"] + [f"    {n}" for n in names] + ["", f"test result: FAILED. 0 passed; {len(names)} failed; 0 ignored"]
        got = blk(many)
        assert got[0] == "[2 more failing tests not shown: the whole log has them]" and len(got) == 1 + 4 * BLOCK_TESTS, got
        assert got[-2] == f"a::t{BLOCK_TESTS - 1}", got
        # --nocapture (output interleaved with the test lines, no ---- blocks): the panic lines
        nc = head[:4] + ["test a::flaky ... some output", "thread 'a::flaky' panicked at z.rs:3:3:", "the message",
                         "FAILED", "test a::good ... ok", "test a::other ... ok", "", "failures:", "    a::flaky", "",
                         "test result: FAILED. 2 passed; 1 failed; 0 ignored"]
        assert blk(nc) == ["thread 'a::flaky' panicked at z.rs:3:3:", "the message", "FAILED"], blk(nc)
        il = list(nc)
        il[4:6] = ["test a::flaky ... thread 'a::flaky' panicked at z.rs:3:3:"]  # on the test's own line (Wine)
        assert blk(il) == ["thread 'a::flaky' panicked at z.rs:3:3:", "the message", "FAILED"], blk(il)
        assert panic_line(test_output(il, "a::flaky")) == "the message"
        assert panic_line(["thread 'x' panicked at 'old form', src/a.rs:1:1"]) == "'old form', src/a.rs:1:1"
        # a 10,000-line block: the cap holds (BLOCK_LINES lines, LINE_MAX characters), head and tail (the panic) kept
        big = head[:11] + [f"line {i} " + "x" * 400 for i in range(10000)] + ["thread 'a::flaky' panicked at b.rs:9:9:", "big"] + head[13:]
        got = blk(big)
        assert len(got) == BLOCK_LINES and got[0] == "---- a::flaky stdout ----" and got[-2:] == ["big", ""], got[-3:]
        assert got[BLOCK_HEAD] == f"[... {10004 - BLOCK_LINES + 1} lines of demo_crate a::flaky cut ...]", got[BLOCK_HEAD]
        assert max(len(x) for x in got) == LINE_MAX and got[1].endswith("..."), max(len(x) for x in got)
        with open(log, "w") as f:
            f.write("\n".join(big) + "\n")
        p = subprocess.run([sys.executable, "-I", os.path.abspath(__file__), "--blocks", log], capture_output=True, text=True)
        assert p.returncode == 0 and len(p.stdout.splitlines()) == BLOCK_LINES, p
        assert subprocess.run([sys.executable, "-I", os.path.abspath(__file__), "--blocks", os.path.join(d, "nope")],
                              capture_output=True).returncode == 0
        selftest_gate_evidence(d, big)
        assert load_list()  # the checked-in list parses
        lst = os.path.join(d, "list")
        with open(lst, "w") as f:
            f.write("# c\na b\nc d cpu  # x\n")
        assert load_list(lst) == {("a", "b"): False, ("c", "d"): True}
        with open(lst, "w") as f:
            f.write("a b gpu\n")
        try:
            load_list(lst)
            raise AssertionError("a bad marker parsed")
        except SystemExit:
            pass
    finally:
        os.chdir(cwd)
        shutil.rmtree(d, ignore_errors=True)
        if saved is None:
            os.environ.pop("VMMATE_FLAKY_LOG", None)
        else:
            os.environ["VMMATE_FLAKY_LOG"] = saved
    print("flaky-retry selftest: ok")
    return 0


def main(argv):
    if argv == ["--selftest"]:
        return _selftest()
    if len(argv) == 2 and argv[0] == "--blocks":
        for line in blocks(argv[1]):
            print(line)
        return 0
    gpu = argv[:1] == ["--gpu-gate"]
    argv = argv[1:] if gpu else argv
    if len(argv) < 5 or argv[0] != "--gate" or argv[3] != "--":
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 64
    return retry(argv[1], argv[2], argv[4:], load_list(), gpu=gpu)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
