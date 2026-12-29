#!/usr/bin/env python3 -I
"""vmmate-nt's tests on Linux: the crate's own NT kernel (K3 sync objects and waits,
handles, sections, files, sockets) on x86_64 natively and on aarch64 under qemu-aarch64 user mode.

The crate is linked into Wine's ntdll.so on macOS only; Linux is a test host (crates/vmmate-nt/src/host):
futex for os_sync's wait-on-address, an eventfd for the kqueue timer, epoll for the server watch,
CLOCK_MONOTONIC for Mach time, and Mach task calls that fail (every cross-process call takes the
request path). It builds the crate's test executables ('cargo test --no-run', for aarch64 linked with
aarch64-linux-gnu-gcc and built for apple-m1 like scripts/a64-tests.py), runs each one in the crate's
directory and reads libtest's own summary: a failed test, an executable that ended without its summary,
a nonzero exit after an ok summary, or fewer passed tests than MINIMUM fail the run. A failed test named
in RETRY runs once more alone, and passes the run when that rerun passes (named in the output).

Written to be adopted: scripts/a64-tests.py can take the aarch64 half as one TABLE
row ("vmmate-nt", MINIMUM["aarch64"]) with this file's QEMU_MIN, SKIPS and RETRY; linux-pregate.sh can
drop vmmate-nt from MACOS_ONLY (its mac stream then runs the x86_64 half) or call this script.

Why these settings:
- qemu 9.0 or newer (QEMU_MIN): the apple-m1 codegen loads with LDAPUR (RCPC2), and qemu 8.2.2 (Ubuntu
  24.04) reads 'ldapur' with a negative offset wrongly. The crate's suite passed under 8.2.2 on
  6 Nov 2026, but its atomics are its subject: a pass there proves nothing. The installed qemu-aarch64
  is preferred when it is 9.x (Setup v6 ships 9.2.4); --fetch-qemu is only for machines without it: it
  copies qemu 9.2.2's static qemu-aarch64 out of the tonistiigi/binfmt:qemu-v9.2.2 image (docker),
  sha256-pinned.
- -cpu neoverse-v1,sve=off: the qemu model closest to M1; no Apple chip has non-streaming SVE.
- The binfmt builds of qemu (tonistiigi/binfmt, meant for the P flag) take the argument after the
  program as its argv[0], so a direct run passes the program twice there (probed once: argv0_eaten).
- Tests that check Darwin's own semantics (its socket options, urgent-data marks, cmsg labels) are
  #[ignore]d on Linux in the source, with the reason; SKIPS holds what fails only under qemu.

What Linux cannot show (Mac only): os_sync and kqueue themselves, Mach task ports (xproc), libmalloc's
relief, the commpage QPC, Darwin's socket layer, timings. The x86 host's memory model is stronger than
arm64's, so qemu finds no ordering bugs.

Usage: python3 -I scripts/nt-linux-tests.py [--arch x86_64|aarch64 ...] [--timeout S] [--max-wall S] [--plan]
       python3 -I scripts/nt-linux-tests.py --fetch-qemu     (optional: only without an installed qemu 9+)
       python3 -I scripts/nt-linux-tests.py --selftest      (the parser and verdicts on recorded outputs)
Exit: 0 passed (or a named SKIP), 1 a test failed, 2 a build failed or usage.
CARGO_TARGET_DIR is honoured; logs go to $CARGO_TARGET_DIR/nt-linux/<arch>/.
"""
import argparse
import concurrent.futures
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATE = "vmmate-nt"
A64 = "aarch64-unknown-linux-gnu"
SYSROOT = "/usr/aarch64-linux-gnu"
LINKER = "aarch64-linux-gnu-gcc"
CPU = "neoverse-v1,sve=off"
QEMU_MIN = (9, 0)
QEMU_IMAGE = "tonistiigi/binfmt:qemu-v9.2.2"
QEMU_SHA256 = "bf1eea0a96b6da1976b5ccb45d8762112aebec16268db5500f22b2927f043d9b"
QEMU_CACHE = os.path.join(os.path.expanduser("~"), ".cache", "vmmate", "qemu-9.2.2", "qemu-aarch64")
RUSTFLAGS = "-Ctarget-cpu=apple-m1 -Ctarget-feature=-sb,-ssbs,-frintts"
# passed tests over every executable (lib + tests/), measured 6 Nov 2026 (4-CPU cloud
# machine; qemu 9.2.2): x86_64 493 + 1, aarch64 491 + 1 (SKIPS)
MINIMUM = {"x86_64": 494, "aarch64": 492}
# (arch, executable, test): why it cannot pass there; it runs on the Mac
SKIPS = {
    ("aarch64", "vmmate_nt", "net::route::tests::host_route_socket_opens"):
        "Darwin's PF_ROUTE is netlink protocol 2 on Linux, which qemu-user does not translate (ROUTE, UEVENT, AUDIT only)",
    ("aarch64", "vmmate_nt", "msgq::tests::a_timer_fires_as_a_posted_message_and_re_arms"):
        "its 1 ms timer expires before qemu has translated the next call (6 of 6 alone); runs on x86_64 and the Mac",
}
# test: why one rerun alone is allowed (a timing test that a loaded host can lose; not a skip)
RETRY = {
    "sync::tests::port_feed_promotion_sleeps_through_a_slow_fetch":
        "its remover must start its 300 ms fetch within 50 ms; on a loaded 4-CPU host it lost 1 run in 5",
}

SUMMARY = re.compile(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAIL_NAME = re.compile(r"^    (\S+)$")


def parse(text):
    """An executable's output -> (passed, failed, ignored, failed names), None without a summary."""
    lines = text.splitlines()
    for end in range(len(lines) - 1, -1, -1):
        m = SUMMARY.search(lines[end])
        if m:
            break
    else:
        return None
    names = []
    for i in range(end - 1, -1, -1):
        if lines[i] == "failures:":
            names = [n.group(1) for n in map(FAIL_NAME.match, lines[i + 1:end]) if n]
            break
        if lines[i] and not FAIL_NAME.match(lines[i]):
            break
    return int(m.group(2)), int(m.group(3)), int(m.group(4)), names


def verdict(minimum, results):
    """[(exe name, parse() or None, status, {retried test: passed})] -> (passed, problems, notes)."""
    problems, notes, passed = [], [], 0
    for name, r, status, retried in results:
        if status in ("timeout", "capped"):
            problems.append(f"{name} {'hung (killed at its timeout)' if status == 'timeout' else 'cut short by --max-wall'}")
            continue
        if r is None:
            problems.append(f"{name} ended without its test summary (exit {status}: crash or hang)")
            continue
        passed += r[0]
        bad = [t for t in r[3] if not retried.get(t)]
        for t in r[3]:
            if retried.get(t):
                passed += 1
                notes.append(f"{t} failed once and passed alone (RETRY: {RETRY[t]})")
        if r[1] and (bad or not r[3]):
            problems.append(f"{len(bad) or r[1]} failed: " + (", ".join(bad) or "(names not printed)"))
        elif not r[1] and status != 0:
            problems.append(f"{name} exited {status} after an ok summary (crash after the tests?)")
    if not results:
        problems.append("no test executable built")
    elif not problems and passed < minimum:
        problems.append(f"{passed} passed, fewer than the minimum {minimum} (a test stopped running?)")
    return passed, problems, notes


def qemu_version(q):
    """(major, minor) of qemu binary `q`, or None."""
    try:
        out = subprocess.run([q, "--version"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True).stdout
    except OSError:
        return None
    m = re.search(r"version (\d+)\.(\d+)", out)
    return (int(m.group(1)), int(m.group(2))) if m else None


def qemu():
    """(qemu path, None) or (None, why it cannot run). QEMU_AARCH64 when set; else the first new
    enough of the installed qemu-aarch64 (Setup v6 ships 9.2.4), qemu-aarch64-static and the
    --fetch-qemu copy."""
    if os.environ.get("QEMU_AARCH64"):
        cands = [os.environ["QEMU_AARCH64"]]
    else:
        cands = [shutil.which("qemu-aarch64"), shutil.which("qemu-aarch64-static"),
                 QEMU_CACHE if os.access(QEMU_CACHE, os.X_OK) else None]
        cands = [c for c in cands if c]
    if not cands:
        return None, "no qemu-aarch64 (install qemu 9+, --fetch-qemu, or QEMU_AARCH64=<qemu 9+>)"
    seen = []
    for q in cands:
        v = qemu_version(q)
        if v and v >= QEMU_MIN:
            return q, None
        seen.append(f"{q} is {'%d.%d' % v if v else 'unknown version'}")
    return None, "; ".join(seen) + f"; needs {QEMU_MIN[0]}.{QEMU_MIN[1]}+ (8.2 misreads LDAPUR with a negative offset; --fetch-qemu)"


def fetch_qemu():
    """Copies qemu-aarch64 out of QEMU_IMAGE into QEMU_CACHE and checks its sha256."""
    if not shutil.which("docker"):
        print("FAIL  --fetch-qemu: no docker")
        return 2
    os.makedirs(os.path.dirname(QEMU_CACHE), exist_ok=True)
    part = QEMU_CACHE + ".part"
    try:
        subprocess.run(["docker", "pull", "-q", QEMU_IMAGE], check=True, stdout=subprocess.DEVNULL)
        cid = subprocess.run(["docker", "create", QEMU_IMAGE, "/bin/true"], check=True,
                             stdout=subprocess.PIPE, text=True).stdout.strip()
        try:
            subprocess.run(["docker", "cp", f"{cid}:/usr/bin/qemu-aarch64", part], check=True)
        finally:
            subprocess.run(["docker", "rm", cid], stdout=subprocess.DEVNULL)
    except subprocess.CalledProcessError as e:
        print(f"FAIL  --fetch-qemu: {e}")
        return 2
    with open(part, "rb") as f:
        got = hashlib.sha256(f.read()).hexdigest()
    if got != QEMU_SHA256:
        os.unlink(part)
        print(f"FAIL  --fetch-qemu: sha256 {got}, expected {QEMU_SHA256}")
        return 2
    os.chmod(part, 0o755)
    os.replace(part, QEMU_CACHE)
    print(f"ok    qemu 9.2.2 at {QEMU_CACHE}")
    return 0


def missing(arch):
    if arch == "x86_64":
        return None
    if not shutil.which(LINKER) or not os.path.isdir(SYSROOT):
        return f"no {LINKER} or {SYSROOT} (apt gcc-aarch64-linux-gnu libc6-dev-arm64-cross)"
    have = subprocess.run(["rustup", "target", "list", "--installed"], stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True).stdout.split()
    if A64 not in have:
        return f"rustup target {A64} not installed"
    return qemu()[1]


def logdir(arch):
    d = os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "nt-linux", arch)
    os.makedirs(d, exist_ok=True)
    return d


def build(arch):
    """[(test name, executable)], or None with the error tail."""
    env = dict(os.environ)
    cmd = ["cargo", "test", "--no-run", "-p", CRATE, "--message-format=json-render-diagnostics"]
    if arch == "aarch64":
        env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", LINKER)
        env.setdefault("CC_aarch64_unknown_linux_gnu", LINKER)
        env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", RUSTFLAGS)
        cmd += ["--target", A64]
    p = subprocess.run(cmd, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode:
        return None, "\n".join(p.stderr.splitlines()[-30:])
    exes = []
    for ln in p.stdout.splitlines():
        try:
            m = json.loads(ln)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
            exes.append((m["target"]["name"].replace("-", "_"), m["executable"]))
    return exes, None


ARGV0 = {}


def argv0_eaten(runner):
    """Whether this qemu takes the argument after the program as its argv[0]: the binfmt builds
    (tonistiigi/binfmt, registered with the P flag) do, Ubuntu's qemu-user-static does not. Probed once
    with a program that prints its arguments (true: the program must be given twice)."""
    if not runner:
        return False
    q = runner[0]
    if q not in ARGV0:
        d = logdir("aarch64")
        src, exe = os.path.join(d, "argv.c"), os.path.join(d, "argv")
        with open(src, "w") as f:
            f.write('#include <stdio.h>\nint main(int c, char **v) { printf("%d\\n", c); return 0; }\n')
        subprocess.run([LINKER, "-o", exe, src], check=True)
        out = subprocess.run([*runner, exe, "x"], stdout=subprocess.PIPE, text=True).stdout.strip()
        ARGV0[q] = out == "1"
    return ARGV0[q]


def run_one(runner, arch, name, exe, args, timeout, deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        return "", "capped"
    skip = []
    for a, n, t in SKIPS:
        if (a, n) == (arch, name):
            skip += ["--skip", t]
    env = dict(os.environ, RUST_BACKTRACE="1")
    try:
        p = subprocess.run([*runner, *([exe] if argv0_eaten(runner) else []), exe, *args, *skip, "--exact"], cwd=os.path.join(ROOT, "crates", CRATE), env=env,
                           stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                           timeout=min(timeout, left))
        return p.stdout.decode("utf-8", "replace"), p.returncode
    except subprocess.TimeoutExpired as e:
        return (e.stdout or b"").decode("utf-8", "replace"), "capped" if left < timeout else "timeout"


def run_arch(arch, a, deadline):
    """(exit code, lines to print) for one arch."""
    why = missing(arch)
    if why:
        return 0, [f"SKIP  nt-linux {arch}: {why}"]
    t0 = time.monotonic()
    exes, err = build(arch)
    if exes is None:
        return 2, [f"FAIL  nt-linux {arch}: the test build failed\n{err}"]
    tb = time.monotonic() - t0
    runner = [] if arch == "x86_64" else [qemu()[0], "-cpu", CPU, "-L", SYSROOT]
    logs, results = logdir(arch), []
    for name, exe in exes:
        out, status = run_one(runner, arch, name, exe, [], a.timeout, deadline)
        with open(os.path.join(logs, os.path.basename(exe) + ".log"), "w") as f:
            f.write(out)
        r = None if isinstance(status, str) else parse(out)
        retried = {}
        for t in (r[3] if r else []):
            if t in RETRY:
                o2, s2 = run_one(runner, arch, name, exe, [t], a.timeout, deadline)
                with open(os.path.join(logs, os.path.basename(exe) + ".retry.log"), "a") as f:
                    f.write(o2)
                r2 = None if isinstance(s2, str) else parse(o2)
                retried[t] = bool(r2 and r2[0] == 1 and r2[1] == 0 and s2 == 0)
        results.append((name, r, status, retried))
    passed, problems, notes = verdict(MINIMUM[arch], results)
    ignored = sum(r[2] for _, r, _, _ in results if r)
    lines = [f"NOTE  nt-linux {arch}: {n}" for n in notes]
    span = f"{len(exes)} executables, build {tb:.0f} s, run {time.monotonic() - t0 - tb:.0f} s; logs in {logs}"
    skipped = sum(1 for s in SKIPS if s[0] == arch)
    if problems:
        return 1, lines + [f"FAIL  nt-linux {arch}: " + "; ".join(problems) + f" ({span})"]
    return 0, lines + [f"PASS  nt-linux {arch}: {passed} passed (minimum {MINIMUM[arch]}), {ignored} ignored, "
                       f"{skipped} skipped by name ({span})"]


def selftest():
    ok = "test a ... ok\n\ntest result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n"
    bad = ("failures:\n    x::y\n    sync::tests::port_feed_promotion_sleeps_through_a_slow_fetch\n\n"
           "test result: FAILED. 5 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n")
    t = "sync::tests::port_feed_promotion_sleeps_through_a_slow_fetch"
    checks = [
        (parse(ok), (3, 0, 1, [])),
        (parse(bad), (5, 2, 0, ["x::y", t])),
        (parse("thread panicked\n"), None),
        (verdict(3, [("e", parse(ok), 0, {})])[1], []),
        (verdict(4, [("e", parse(ok), 0, {})])[1][0][:9], "3 passed,"),
        (verdict(1, [("e", parse(ok), 139, {})])[1][0][-11:], "the tests?)"),
        (verdict(1, [("e", parse(bad), 101, {t: True})])[1], ["1 failed: x::y"]),
        (verdict(1, [("e", (5, 1, 0, [t]), 101, {t: True})])[:2], (6, [])),
        (verdict(1, [("e", (5, 1, 0, [t]), 101, {t: False})])[1], [f"1 failed: {t}"]),
        (verdict(1, [("e", None, "timeout", {})])[1], ["e hung (killed at its timeout)"]),
    ]
    fails = [i for i, (got, want) in enumerate(checks) if got != want]
    for i in fails:
        print(f"selftest case {i}: got {checks[i][0]!r}, want {checks[i][1]!r}")
    print("FAIL  nt-linux selftest" if fails else f"ok    nt-linux selftest ({len(checks)} cases)")
    return 1 if fails else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--arch", action="append", choices=["x86_64", "aarch64"], help="default: both")
    ap.add_argument("--timeout", type=int, default=900, help="per executable, seconds (default 900)")
    ap.add_argument("--max-wall", type=int, default=2400, help="all runs, seconds (default 2400)")
    ap.add_argument("--plan", action="store_true", help="print what would run, and why not")
    ap.add_argument("--fetch-qemu", action="store_true", help=f"copy qemu 9.2.2 from {QEMU_IMAGE}")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if a.fetch_qemu:
        return fetch_qemu()
    if os.uname().sysname != "Linux" or os.uname().machine != "x86_64":
        print("SKIP  nt-linux: an x86_64 Linux host only (the Mac runs the crate's tests in check.sh)")
        return 0
    arches = a.arch or ["x86_64", "aarch64"]
    if a.plan:
        for arch in arches:
            why = missing(arch)
            print(f"{arch}: " + (f"SKIP ({why})" if why else
                                 f"cargo test -p {CRATE}{'' if arch == 'x86_64' else ' --target ' + A64 + ' under ' + qemu()[0]}, "
                                 f"minimum {MINIMUM[arch]}, skips {sum(1 for s in SKIPS if s[0] == arch)}"))
        return 0
    deadline = time.monotonic() + a.max_wall
    t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(len(arches)) as pool:
        outs = list(pool.map(lambda arch: run_arch(arch, a, deadline), arches))
    for _, lines in outs:
        print("\n".join(lines))
    rc = max(r for r, _ in outs)
    print(f"RESULT nt-linux: {'PASS' if rc == 0 else 'FAIL'} ({time.monotonic() - t0:.0f} s)")
    return rc


if __name__ == "__main__":
    sys.exit(main())
