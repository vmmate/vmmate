#!/usr/bin/env python3 -I
"""vmmate-ntmem's and vmmate-server's tests on Linux: the NT memory layer, the
spawn reaper, fswatch, netns and the registry mirror, rings and native server, on x86_64 natively and
on aarch64 under qemu-aarch64 user mode.

Both crates are linked into Wine (ntdll.so and the wineserver) on macOS only; Linux is a test host
(crates/vmmate-server/src/host, crates/vmmate-ntmem/src/host): kqueue is an emulation over epoll
(timerfd, pidfd, eventfd, inotify), os_sync is a futex, the Mach msync port is never found, SHA-256
is Rust instead of CommonCrypto. The runner is scripts/nt-linux-tests.py's (imported: its qemu choice,
libtest parser and verdicts): this file only names the crates, the minimums and the skips. Each test
executable runs in its own crate's directory; under qemu QEMU_LD_PREFIX points at the aarch64 sysroot,
so the tests that start themselves or another program again (tz, spawn, the server's off-loop saves)
find their loader through binfmt.

What Linux cannot show (Mac only): kqueue itself (NOTE_CRITICAL timers, EVFILT_VNODE coalescing,
O_EVTONLY), Mach ports and msync, libmalloc zones and phys_footprint, the 4 KiB spawn attribute,
POSIX_SPAWN_CLOEXEC_DEFAULT, Darwin's termios rates (two serial tests are #[ignore]d on Linux in the
source, with the reason), timings. x86's memory model is stronger than arm64's; qemu-user is no
memory-model oracle either.

Usage: python3 -I scripts/ntmem-linux-tests.py [--arch x86_64|aarch64 ...] [--timeout S] [--max-wall S] [--plan]
       python3 -I scripts/ntmem-linux-tests.py --selftest
Exit: 0 passed (or a named SKIP), 1 a test failed, 2 a build failed or usage.
CARGO_TARGET_DIR is honoured; logs go to $CARGO_TARGET_DIR/ntmem-linux/<arch>/.
"""
import argparse
import concurrent.futures
import importlib.util
import json
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
_spec = importlib.util.spec_from_file_location("nt_linux_tests", os.path.join(ROOT, "scripts", "nt-linux-tests.py"))
nt = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(nt)

CRATES = ["vmmate-server", "vmmate-ntmem"]
# passed tests over every executable of both crates, measured 6 Nov 2026 (4-CPU cloud
# machine; qemu 9.2.4): x86_64 171 (ntmem 68, server lib 36, server binary 67), aarch64 167 (SKIPS); a full
# run took 67 s and 906 s
MINIMUM = {"x86_64": 171, "aarch64": 167}
# (arch, executable, test): why it cannot pass there; it runs on the Mac
_VFORK = ("qemu-user runs glibc's posix_spawn clone(CLONE_VM | CLONE_VFORK) as a fork, so an exec failure "
          "(the /nonexistent/loader candidate) is never reported: posix_spawn returns 0 for it (probed: 0 under "
          "qemu 9.2.4, ENOENT natively) and the fallback never runs; runs on x86_64 and the Mac")
SKIPS = {
    ("aarch64", "vmmate_ntmem", t): _VFORK
    for t in ("spawn::tests::nothing_started_when_no_candidate_exists", "spawn::tests::new_session_leads_its_group",
              "spawn::tests::spawns_with_stdio_env_cwd_and_reaps", "spawn::tests::stderr_goes_where_asked")
}
# (executable, test): over 60 s each under qemu (the server binary's whole run: 774 s on a 4-CPU cloud machine,
# 6 Nov 2026); --quick (linux-pregate.sh) skips them on aarch64 only: x86_64 runs them in full
SLOW = {
    ("vmmate_server", "server::fuzz_tests::hive_parser_fuzz_under_an_allocation_cap"),
    ("vmmate_server", "server::offloop_tests::a_kill_during_a_save_leaves_the_old_or_the_new_file_whole"),
    ("vmmate_server", "server::snap_tests::forged_images_never_panic"),
    ("vmmate_server", "server::snap_tests::mutated_hives_build_a_faithful_snapshot_or_none"),
}
# test: why one rerun alone is allowed (not a skip)
RETRY = {}
NT_RETRY, nt.RETRY = nt.RETRY, RETRY  # nt.verdict names a retried test's reason from nt.RETRY


def logdir(arch):
    d = os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "ntmem-linux", arch)
    os.makedirs(d, exist_ok=True)
    return d


def build(arch):
    """[(crate directory, executable name, executable)], or None with the error tail."""
    env = dict(os.environ)
    cmd = ["cargo", "test", "--no-run", "--message-format=json-render-diagnostics"]
    for c in CRATES:
        cmd += ["-p", c]
    if arch == "aarch64":
        env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", nt.LINKER)
        env.setdefault("CC_aarch64_unknown_linux_gnu", nt.LINKER)
        env.setdefault("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS", nt.RUSTFLAGS)
        cmd += ["--target", nt.A64]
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
            exes.append((os.path.dirname(m["manifest_path"]), m["target"]["name"].replace("-", "_"), m["executable"]))
    return exes, None


def skipped(arch, name, quick):
    """The tests of executable `name` that do not run on `arch`."""
    out = [t for a, n, t in SKIPS if (a, n) == (arch, name)]
    if quick and arch == "aarch64":
        out += [t for n, t in SLOW if n == name]
    return out


def run_one(runner, arch, cwd, name, exe, args, timeout, deadline, quick=False):
    left = deadline - time.monotonic()
    if left <= 0:
        return "", "capped"
    skip = [x for t in ([] if args else skipped(arch, name, quick)) for x in ("--skip", t)]
    env = dict(os.environ, RUST_BACKTRACE="1")
    if runner:
        env["QEMU_LD_PREFIX"] = nt.SYSROOT
    argv = [*runner, *([exe] if nt.argv0_eaten(runner) else []), exe, *args, *skip, "--exact"]
    try:
        p = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, timeout=min(timeout, left))
        return p.stdout.decode("utf-8", "replace"), p.returncode
    except subprocess.TimeoutExpired as e:
        return (e.stdout or b"").decode("utf-8", "replace"), "capped" if left < timeout else "timeout"


def run_arch(arch, a, deadline):
    """(exit code, lines to print) for one arch."""
    why = nt.missing(arch)
    if why:
        return 0, [f"SKIP  ntmem-linux {arch}: {why}"]
    t0 = time.monotonic()
    exes, err = build(arch)
    if exes is None:
        return 2, [f"FAIL  ntmem-linux {arch}: the test build failed\n{err}"]
    tb = time.monotonic() - t0
    runner = [] if arch == "x86_64" else [nt.qemu()[0], "-cpu", nt.CPU, "-L", nt.SYSROOT]
    logs, results = logdir(arch), []
    for cwd, name, exe in exes:
        out, status = run_one(runner, arch, cwd, name, exe, [], a.timeout, deadline, a.quick)
        with open(os.path.join(logs, os.path.basename(exe) + ".log"), "w") as f:
            f.write(out)
        r = None if isinstance(status, str) else nt.parse(out)
        retried = {}
        for t in (r[3] if r else []):
            if t in RETRY:
                o2, s2 = run_one(runner, arch, cwd, name, exe, [t], a.timeout, deadline)
                with open(os.path.join(logs, os.path.basename(exe) + ".retry.log"), "a") as f:
                    f.write(o2)
                r2 = None if isinstance(s2, str) else nt.parse(o2)
                retried[t] = bool(r2 and r2[0] == 1 and r2[1] == 0 and s2 == 0)
        results.append((name, r, status, retried))
    names = {name for name, _, _, _ in results}
    quick = sum(1 for n, _ in SLOW if n in names) if a.quick and arch == "aarch64" else 0
    passed, problems, notes = nt.verdict(MINIMUM[arch] - quick, results)
    ignored = sum(r[2] for _, r, _, _ in results if r)
    failed = sum(r[1] - sum(1 for t in r[3] if rt.get(t)) for _, r, _, rt in results if r)
    lines = [f"NOTE  ntmem-linux {arch}: {n}" for n in notes]
    lines.append(f"INFO  ntmem-linux {arch}: {passed} passed, {failed} failed, {ignored} ignored in {len(exes)} executables")
    span = f"{len(exes)} executables, build {tb:.0f} s, run {time.monotonic() - t0 - tb:.0f} s; logs in {logs}"
    nskip = sum(1 for s in SKIPS if s[0] == arch) + quick
    if problems:
        return 1, lines + [f"FAIL  ntmem-linux {arch}: " + "; ".join(problems) + f" ({span})"]
    return 0, lines + [f"PASS  ntmem-linux {arch}: {passed} passed (minimum {MINIMUM[arch] - quick}), {ignored} ignored, "
                       f"{nskip} skipped by name{f' ({quick} slow ones: --quick)' if quick else ''} ({span})"]


def selftest():
    """The shared runner's own selftest, and this file's tables."""
    nt.RETRY = NT_RETRY  # its recorded cases name its own RETRY entry
    try:
        rc = nt.selftest()
    finally:
        nt.RETRY = RETRY
    bad = [k for k in SKIPS if k[0] not in MINIMUM or not SKIPS[k]] + [k for k in RETRY if not RETRY[k]]
    if sorted(skipped("aarch64", "vmmate_server", True)) != sorted(t for n, t in SLOW if n == "vmmate_server") \
            or skipped("x86_64", "vmmate_server", True) or len(skipped("aarch64", "vmmate_ntmem", False)) != 4:
        bad.append("skipped() tables")
    if bad or set(MINIMUM) != {"x86_64", "aarch64"}:
        print(f"FAIL  ntmem-linux selftest: table entries without an arch or a reason: {bad}")
        return 1
    print(f"ok    ntmem-linux selftest ({len(SKIPS)} skips, {len(RETRY)} retries, crates {', '.join(CRATES)})")
    return rc


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--arch", action="append", choices=["x86_64", "aarch64"], help="default: both")
    ap.add_argument("--timeout", type=int, default=1500, help="per executable, seconds (default 1500)")
    ap.add_argument("--max-wall", type=int, default=2700, help="all runs, seconds (default 2700)")
    ap.add_argument("--plan", action="store_true", help="print what would run, and why not")
    ap.add_argument("--quick", action="store_true", help="aarch64: skip the SLOW tests (linux-pregate.sh)")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if os.uname().sysname != "Linux" or os.uname().machine != "x86_64":
        print("SKIP  ntmem-linux: an x86_64 Linux host only (the Mac runs the crates' tests in check.sh)")
        return 0
    arches = a.arch or ["x86_64", "aarch64"]
    if a.plan:
        for arch in arches:
            why = nt.missing(arch)
            print(f"{arch}: " + (f"SKIP ({why})" if why else
                                 f"cargo test {' '.join('-p ' + c for c in CRATES)}"
                                 f"{'' if arch == 'x86_64' else ' --target ' + nt.A64 + ' under ' + nt.qemu()[0]}, "
                                 f"minimum {MINIMUM[arch]}, skips {sum(1 for s in SKIPS if s[0] == arch)}"))
        return 0
    deadline = time.monotonic() + a.max_wall
    t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(len(arches)) as pool:
        outs = list(pool.map(lambda arch: run_arch(arch, a, deadline), arches))
    for _, lines in outs:
        print("\n".join(lines))
    rc = max(r for r, _ in outs)
    print(f"RESULT ntmem-linux: {'PASS' if rc == 0 else 'FAIL'} ({time.monotonic() - t0:.0f} s)")
    return rc


if __name__ == "__main__":
    sys.exit(main())
