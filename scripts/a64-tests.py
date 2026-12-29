#!/usr/bin/env python3 -I
"""Run the shipped arch's own code paths on Linux: the aarch64 crates' tests under qemu-user (A64).

The Mac ships aarch64 code that x86_64 Linux never compiles: NEON halftone (vmmate-gdi), the CRT's
NEON copy/fill loops and dc zva (vmmate-crt mem.rs), the bignum and SHA/AES kernels (vmmate-crypto,
vmmate-bcrypt), dsmix's mixer, modrt's and svchost's arch switches. linux-pregate.sh runs this in its
win stream: it builds every listed crate's test executables for aarch64-unknown-linux-gnu ('cargo
test --no-run --target ...', linked with aarch64-linux-gnu-gcc), runs each one under
'qemu-aarch64-static -cpu neoverse-v1 -L /usr/aarch64-linux-gnu' (cwd: the crate's directory, as
cargo test does; CPU_EXTRA crates once more under a second model; codegen for apple-m1: RUSTFLAGS) and reads its result from libtest's own summary: the counts from 'test result:' and the failed
names from the final 'failures:' block (a test's output can share a line with the '... FAILED'
lines). A crate fails on any failed test, on an executable that ended without its summary
(crash, hang), on a nonzero exit after an ok summary, or on fewer passed tests than its
minimum (a test that stopped running counts as a regression). Without qemu-aarch64-static the tests
are only built; without the cross linker they are only compiled (cargo check); without the rustup
target nothing runs. The run still passes then, and its last line (RESULT ...) and --plan name what
was skipped. --max-wall caps the runs of the whole invocation (builds excluded); an executable it
cuts short or never starts fails.

The CPU model: Neoverse V1 (Armv8.4: LSE, DIT, SHA-3/SHA-512, AES/PMULL, 64-byte DC ZVA blocks, no
SME), the qemu model closest to M1's feature set. Not -cpu max: qemu 8.2 reports 512-byte DC ZVA
blocks there (DCZID_EL0 = 7), which vmmate-crt's zva_block() declines (16..=256), so its dc zva
memset path never ran under max; M1-M4 report 64 bytes. --cpu picks another model. qemu-user runs
the code, not the machine: vmmate-hostcaps detects features through macOS sysctls, which report none
on Linux, so run-time gated paths (SME2, AFP) stay off here; the memory model is the x86 host's
(stronger than arm64's), so it finds no ordering bugs; timings mean nothing.

--fuzz SECS runs the fuzz bodies' deterministic mutation driver (tests/fuzz32/driver.rs) on aarch64
instead: each ignored fuzz_a64 test of FUZZ, SECS seconds each, inputs saved under
$CARGO_TARGET_DIR/a64-tests/fuzz/, and prints one table row per body.

Usage: python3 -I scripts/a64-tests.py [--crate C ...] [--timeout S] [--jobs N] [--max-wall S] [--plan]
       python3 -I scripts/a64-tests.py --fuzz SECS [--body B ...] [--jobs N]
       python3 -I scripts/a64-tests.py --selftest     (the parser and verdicts on recorded outputs)
Exit: 0 every crate passed (SKIPs allowed), 1 a crate failed, 2 a build failed or usage.
CARGO_TARGET_DIR is honoured (linux-pregate.sh passes its win stream's); logs go to
$CARGO_TARGET_DIR/a64-tests/.
"""
import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = "aarch64-unknown-linux-gnu"
QEMU = "qemu-aarch64-static"
SYSROOT = "/usr/aarch64-linux-gnu"
CPU = "neoverse-v1"
LINKER = "aarch64-linux-gnu-gcc"

# (crate, minimum passed tests). The minimums are the counts measured under qemu-aarch64-static 8.2
# (Ubuntu 24.04, 6 Nov 2026, A64); a crate that gains tests raises its own line. vmmate-text (175 s)
# and vmmate-wic (over 280 s) are left out: too slow under qemu for a gate.
TABLE = [
    ("vmmate-gdi", 31),
    ("vmmate-crt", 23),
    ("vmmate-crypto", 42),
    ("vmmate-bcrypt", 26),
    ("vmmate-dsmix", 12),
    ("vmmate-modrt", 9),
    ("vmmate-hostcaps", 3),
    ("vmmate-svchost", 89),
    ("vmmate-x86-funcdisc", 14),
]
# (crate, CPU model): a second run of a TABLE crate's tests under another model, for code whose path
# depends on what the CPU reports. vmmate-crt under max: its 512-byte DC ZVA blocks take zva_block()'s
# refusal (> 256 bytes, the store-loop memset), V1's 64-byte blocks the dc zva path.
CPU_EXTRA = [("vmmate-crt", "max")]
# The shipped codegen: aarch64-apple-darwin builds for apple-m1, so the tests do too, less the three
# M1 features qemu's Neoverse V1 lacks (SB, SSBS, FRINTTS: HWCAP bits it does not report; LLVM emits
# FRINT32/64 only for those rounding intrinsics and never SB or SSBS from plain code). Without this
# the build is generic armv8-a + neon: no LSE atomics, no SHA/AES codegen.
RUSTFLAGS = "-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts"
# (body, crate, ignored test in tests/fuzz_a64.rs, corpus: the parent of <body>/)
FUZZ = [
    ("halftone", "vmmate-gdi", "fuzz_halftone", "crates/vmmate-gdi/fuzz/seeds"),
    ("blit", "vmmate-gdi", "fuzz_blit", "crates/vmmate-gdi/fuzz/seeds"),
    ("stretch", "vmmate-gdi", "fuzz_stretch", "crates/vmmate-gdi/fuzz/seeds"),
    ("convert", "vmmate-gdi", "fuzz_convert", "crates/vmmate-gdi/fuzz/seeds"),
    ("crypto_verify", "vmmate-crypto", "fuzz_crypto_verify", "crates/vmmate-crypto/tests/fuzz_seeds"),
    ("mem", "vmmate-crt", "fuzz_mem", "crates/vmmate-crt/tests/fuzz_seeds"),
]

SUMMARY = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAIL_NAME = re.compile(r"^    (\S+)$")
# not anchored: libtest prints "test <name> ... " before the test's own output on the same line
FUZZ_LINE = re.compile(r"fuzz32 (\S+) seeds=(\d+) execs=(\d+) iters=(\d+)\.\.(\d+) secs=(\d+) crashes=(\d+) slow=(\d+)")


def parse(text):
    """One test executable's output -> (passed, failed, ignored, failed names), or None when it never
    printed its summary. The names come from the 'failures:' block right before the summary."""
    lines = text.splitlines()
    end = m = None
    for i in range(len(lines) - 1, -1, -1):
        m = SUMMARY.search(lines[i])
        if m:
            end = i
            break
    if end is None:
        return None
    passed, failed, ignored = int(m.group(2)), int(m.group(3)), int(m.group(4))
    names = []
    for i in range(end - 1, -1, -1):
        if lines[i] == "failures:":
            names = [n.group(1) for n in map(FAIL_NAME.match, lines[i + 1:end]) if n]
            break
        if lines[i] and not FAIL_NAME.match(lines[i]):
            break
    return passed, failed, ignored, names


def verdict(minimum, results):
    """A crate's results ([(exe, parse() or None, exit status)], one per executable; the status is the
    exit code, "timeout" or "capped") -> list of problems."""
    problems, passed = [], 0
    for exe, r, status in results:
        name = os.path.basename(exe)
        if status == "timeout":
            problems.append(f"{name} hung (killed at its timeout)")
            continue
        if status == "capped":
            problems.append(f"{name} not run or cut short: the whole run reached --max-wall")
            continue
        if r is None:
            problems.append(f"{name} ended without its test summary (exit {status}: crash or hang)")
            continue
        passed += r[0]
        if r[1]:
            problems.append(f"{r[1]} failed: " + (", ".join(r[3]) or "(names not printed)"))
        elif status != 0:
            # a crash in teardown (heap corruption, a fault in a destructor) comes after the summary
            problems.append(f"{name} exited {status} after an ok summary (crash after the tests?)")
    if not results:
        problems.append("no test executable built")
    elif not problems and passed < minimum:
        problems.append(f"{passed} passed, below its minimum {minimum} (tests stopped running?)")
    return problems


def tools_missing():
    """(why nothing builds, why nothing links, why nothing runs): None where this machine can."""
    try:
        have = subprocess.run(["rustup", "target", "list", "--installed"], stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True).stdout.split()
    except OSError:
        have = []
    no_target = None if TARGET in have else f"rustup target {TARGET} not installed"
    no_link = None if shutil.which(LINKER) and os.path.isdir(SYSROOT) else \
        f"no {LINKER} or {SYSROOT} (apt gcc-aarch64-linux-gnu libc6-dev-arm64-cross)"
    no_run = None if shutil.which(QEMU) else f"no {QEMU} (apt qemu-user-static)"
    return no_target, no_link, no_run


def plan():
    """One line naming what runs, for the gate's own name: 'aarch64 under qemu' or e.g.
    'aarch64 SKIP: no qemu-aarch64-static (apt qemu-user-static)'."""
    why = next(filter(None, tools_missing()), None)
    return f"aarch64 SKIP: {why}" if why else "aarch64 under qemu"


def cargo_env():
    env = dict(os.environ)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", LINKER)
    env.setdefault("CC_aarch64_unknown_linux_gnu", LINKER)
    env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", RUSTFLAGS)
    return env


def build(crates, extra=(), check=False):
    """({crate: [(test executable, crate dir)]}, None), or (None, log tail) when the build fails.
    check: 'cargo check --tests' only (no linker here), which yields no executables."""
    cmd = ["cargo", "check", "--tests"] if check else ["cargo", "test", "--no-run"]
    cmd += ["--target", TARGET, "--message-format=json-render-diagnostics", *extra]
    for c in crates:
        cmd += ["-p", c]
    p = subprocess.run(cmd, cwd=ROOT, env=cargo_env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        return None, "\n".join(p.stderr.splitlines()[-30:])
    dirs = {os.path.join(ROOT, "crates", c): c for c in crates}
    exes = {c: [] for c in crates}
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") != "compiler-artifact" or not m.get("profile", {}).get("test"):
            continue
        d = os.path.dirname(m.get("manifest_path", ""))
        if m.get("executable") and d in dirs:
            exes[dirs[d]].append((m["executable"], d, m.get("target", {}).get("name", "")))
    return exes, None


def run_exe(exe, cwd, args, env, timeout, deadline, cpu=CPU):
    """(output, status) of one aarch64 executable under qemu: status is its exit code, "timeout" (its
    own limit) or "capped" (the whole run's deadline came first)."""
    left = deadline - time.monotonic()
    if left <= 0:
        return "", "capped"
    capped = left < timeout
    try:
        p = subprocess.run([QEMU, "-cpu", cpu, "-L", SYSROOT, exe, *args], env=env, cwd=cwd,
                           stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                           timeout=min(timeout, left))
        return p.stdout.decode("utf-8", "replace"), p.returncode
    except subprocess.TimeoutExpired as e:
        return (e.stdout or b"").decode("utf-8", "replace"), "capped" if capped else "timeout"


def logdir(*sub):
    # absolute: the executables run in their crates' directories (cargo resolves a relative target dir
    # against its cwd, ROOT here)
    d = os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "a64-tests", *sub)
    os.makedirs(d, exist_ok=True)
    return d


def run_tests(a, table):
    crates = [c for c, _ in table]
    no_target, no_link, no_run = tools_missing()
    if no_target:
        print(f"SKIP  a64-tests: {no_target}; nothing built")
        return 0
    t0 = time.monotonic()
    exes, err = build(crates, check=bool(no_link))
    if exes is None:
        print(f"FAIL  a64-tests: the test build failed\n{err}")
        return 2
    tb = time.monotonic() - t0
    if no_link or no_run:
        what = "compiled (cargo check), not linked" if no_link else "built"
        print(f"SKIP  a64-tests: {no_link or no_run}; {len(crates)} crates' tests {what}, not run")
        return 0
    rows = [(c, mins, a.cpu) for c, mins in table]
    rows += [(c, mins, cpu) for c, mins in table for xc, cpu in CPU_EXTRA if xc == c and cpu != a.cpu]
    jobs = [(c, cpu, exe, d) for c, _, cpu in rows for exe, d, _ in exes[c]]
    deadline = time.monotonic() + a.max_wall
    env = dict(os.environ, RUST_BACKTRACE="1")
    with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
        outs = list(pool.map(lambda j: run_exe(j[2], j[3], [], env, a.timeout, deadline, j[1]), jobs))
    logs = logdir()
    rc, total = 0, [0, 0, 0]
    for c, mins, cpu in rows:
        results = []
        extra = "" if cpu == a.cpu else f" (-cpu {cpu})"
        for (jc, jcpu, exe, _), (out, status) in zip(jobs, outs):
            if (jc, jcpu) != (c, cpu):
                continue
            with open(os.path.join(logs, os.path.basename(exe) + ("" if not extra else f".{cpu}") + ".log"), "w") as f:
                f.write(out)
            r = None if isinstance(status, str) else parse(out)
            results.append((exe, r, status))
            if r:
                total = [x + y for x, y in zip(total, r[:3])]
        problems = verdict(mins, results)
        passed = sum(r[0] for _, r, _ in results if r)
        if problems:
            rc = 1
            print(f"FAIL  aarch64 {c}{extra}: " + "; ".join(problems))
        else:
            print(f"ok    aarch64 {c}{extra}: {passed} passed (minimum {mins})")
    print(f"INFO  a64-tests: {total[0]} passed, {total[1]} failed, {total[2]} ignored in {len(crates)} crates, "
          f"{len(rows)} runs "
          f"(build {tb:.0f} s, run {time.monotonic() - t0 - tb:.0f} s; logs in {logs})")
    return rc


def run_fuzz(a):
    bodies = [f for f in FUZZ if not a.body or f[0] in a.body]
    why = next(filter(None, tools_missing()), None)
    if why:
        print(f"SKIP  a64-fuzz: {why}")
        return 0
    crates = sorted({f[1] for f in bodies})
    exes, err = build(crates, extra=["--test", "fuzz_a64"])
    if exes is None:
        print(f"FAIL  a64-fuzz: the build failed\n{err}")
        return 2
    exe_of = {c: next(e for e, _, n in exes[c] if n == "fuzz_a64") for c in crates}
    out = logdir("fuzz")
    jobs = []
    for body, crate, test, corpus in bodies:
        env = dict(os.environ, RUST_BACKTRACE="1", VMMATE_FUZZ32_CORPUS=os.path.join(ROOT, corpus),
                   VMMATE_FUZZ32_OUT=out, VMMATE_FUZZ32_SECS=str(a.fuzz), VMMATE_FUZZ32_SEED=str(a.seed))
        jobs.append((body, exe_of[crate], os.path.join(ROOT, "crates", crate),
                     ["--ignored", "--exact", "--nocapture", "--test-threads=1", test], env))
    deadline = time.monotonic() + a.fuzz * len(jobs) + 3600
    with concurrent.futures.ThreadPoolExecutor(max(1, a.jobs)) as pool:
        outs = list(pool.map(lambda j: run_exe(j[1], j[2], j[3], j[4], a.fuzz + 1800, deadline, a.cpu), jobs))
    rc = 0
    print(f"{'body':14} {'iterations':>10} {'execs':>10} {'seeds':>5} {'secs':>5} {'crashes':>7} {'slow':>4}")
    for (body, *_), (text, status) in zip(jobs, outs):
        with open(os.path.join(out, f"{body}.log"), "w") as f:
            f.write(text)
        m = FUZZ_LINE.search(text)
        if not m:
            rc = 1
            print(f"{body:14} FAIL: exit {status}, no summary line (a hard crash or a timeout: replay with "
                  f"VMMATE_FUZZ32_FROM/ITERS); log {out}/{body}.log")
            continue
        _, seeds, execs, i0, i1, secs, crashes, slow = m.groups()
        bad = status != 0 or crashes != "0"
        rc = max(rc, int(bad))
        print(f"{body:14} {int(i1) - int(i0):>10} {execs:>10} {seeds:>5} {secs:>5} {crashes:>7} {slow:>4}"
              + (f"  FAIL (exit {status}): inputs crash-{body}-<iteration> in {out}" if bad else ""))
    print(f"RESULT a64-fuzz: {'FAIL' if rc else 'PASS'} (seed {a.seed}, {a.fuzz} s per body, -cpu {a.cpu}; inputs in {out})")
    return rc


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--crate", action="append", help="only these crates (from TABLE)")
    ap.add_argument("--timeout", type=int, default=300, help="seconds per test executable")
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 4, help="executables run at once")
    ap.add_argument("--max-wall", type=int, default=600,
                    help="seconds for all runs together (builds excluded); executables still running or not "
                         "started when it passes fail the crate")
    ap.add_argument("--cpu", default=CPU, help=f"qemu CPU model (default {CPU})")
    ap.add_argument("--plan", action="store_true", help="print what runs here, build and run nothing")
    ap.add_argument("--fuzz", type=int, metavar="SECS", help="run the fuzz drivers SECS seconds per body instead")
    ap.add_argument("--body", action="append", help="with --fuzz: only these bodies (from FUZZ)")
    ap.add_argument("--seed", type=int, default=1, help="with --fuzz: the driver's RNG seed")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if a.plan:
        print(plan())
        return 0
    if a.fuzz is not None:
        if a.body and not set(a.body) <= {f[0] for f in FUZZ}:
            print(f"a64-tests: unknown body in {a.body}", file=sys.stderr)
            return 2
        return run_fuzz(a)
    table = [(c, m) for c, m in TABLE if not a.crate or c in a.crate]
    if a.crate and len(table) != len(set(a.crate)):
        print(f"a64-tests: unknown crate in {a.crate}", file=sys.stderr)
        return 2
    rc = run_tests(a, table)
    print(f"RESULT a64-tests: {'FAIL' if rc else 'PASS'} ({plan()}, -cpu {a.cpu})")
    return rc


def selftest():
    ok = """running 3 tests
test a::one ... ok
test a::two ... ignored
test b::three ... ok

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
"""
    assert parse(ok) == (2, 0, 1, []), parse(ok)
    # a test's output shares the FAILED line, so only the final failures: block names it reliably
    bad = """running 4 tests
test halftone::tests::neon ... some output test halftone::tests::other ... ok
FAILED
test halftone::tests::x ... ok

failures:

---- halftone::tests::neon stdout ----
thread 'halftone::tests::neon' panicked at crates/vmmate-gdi/src/halftone.rs:620:9:
assertion failed: fast == reference

failures:
    halftone::tests::neon
    halftone::tests::y

test result: FAILED. 2 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
"""
    assert parse(bad) == (2, 2, 0, ["halftone::tests::neon", "halftone::tests::y"]), parse(bad)
    crash = "running 9 tests\ntest a ... ok\nqemu: uncaught target signal 11 (Segmentation fault) - core dumped\n"
    assert parse(crash) is None and parse("") is None
    assert verdict(2, [("x", parse(ok), 0)]) == []
    assert verdict(3, [("x", parse(ok), 0)]) == ["2 passed, below its minimum 3 (tests stopped running?)"]
    assert verdict(0, [("x", parse(bad), 101)]) == ["2 failed: halftone::tests::neon, halftone::tests::y"]
    assert verdict(0, [("d/x", parse(crash), -11)]) == ["x ended without its test summary (exit -11: crash or hang)"]
    assert verdict(0, []) == ["no test executable built"]
    # an ok summary and then a nonzero exit (a crash in teardown) fails
    assert verdict(2, [("d/x", parse(ok), 134)]) == ["x exited 134 after an ok summary (crash after the tests?)"]
    assert verdict(0, [("d/x", None, "timeout")]) == ["x hung (killed at its timeout)"]
    assert verdict(0, [("d/x", None, "capped")]) == ["x not run or cut short: the whole run reached --max-wall"]
    assert run_exe("x", ".", [], {}, 600, time.monotonic() - 1) == ("", "capped")
    # counts add up over a crate's executables (lib plus tests/*.rs)
    assert verdict(4, [("x", parse(ok), 0), ("y", parse(ok), 0)]) == []
    fz = "running 1 test\ntest fuzz_halftone ... fuzz32 halftone seeds=14 execs=1014 iters=0..1000 secs=60 crashes=0 slow=0\nok\n"
    assert FUZZ_LINE.search(fz).groups() == ("halftone", "14", "1014", "0", "1000", "60", "0", "0")
    names = [c for c, _ in TABLE]
    assert len(names) == len(set(names)), "a crate listed twice"
    assert all(c in names for c, _ in CPU_EXTRA)
    for c in names + [f[1] for f in FUZZ]:
        assert os.path.isfile(os.path.join(ROOT, "crates", c, "Cargo.toml")), c
    for body, crate, test, corpus in FUZZ:
        assert os.path.isdir(os.path.join(ROOT, corpus, body)), (body, corpus)
        with open(os.path.join(ROOT, "crates", crate, "tests", "fuzz_a64.rs")) as f:
            src = f.read()
        assert re.search(rf"\bfn {test}\b|\b{body} {test}\b", src), (crate, test)
    # the plan line names the first missing piece
    p = plan()
    assert p == "aarch64 under qemu" or p.startswith("aarch64 SKIP: "), p
    print("a64-tests selftest: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
