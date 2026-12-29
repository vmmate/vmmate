#!/usr/bin/env python3 -I
"""Run a `cargo test` command with its test binaries running side by side (check.sh's test gates).

usage: test-par.py [--jobs N] [--serial NAME] [--one-thread NAME] [--times FILE] [--order FILE] [--history DIR]
                   [--history-file FILE]
                   [--timeout S] cargo test <args...>
       test-par.py --selftest

`cargo test` runs one test binary at a time (each binary runs its own tests in threads); a gate of many
binaries then waits on the slowest few in turn. Here cargo itself still builds and launches every binary,
with exactly the environment and working directory it always gives them, but through
scripts/test-par-runner.sh as the host target's runner, which starts each workspace test binary in the
background (at most --jobs at a time, default $TEST_PAR_JOBS or half the CPUs: each binary also runs
its tests in threads, on a host other lanes share) and lets cargo go on to the next one; doctests run in cargo as before, beside the binaries. Every binary runs every time: nothing
is cached or skipped, and a failing binary no longer stops the binaries after it from running.

The log is cargo's own, with each binary's whole output put back right after its `Running ...` header
(where the runner left a marker), so scripts/test-summaries.py checks it as before. Exit 0 only if cargo
exited 0 and every binary exited 0 with its output present; on failure the failing binaries' output
tails are printed last (check.sh shows the gate's last lines).

Binaries that must not overlap with any other (--serial NAME, the binary's name before its hash, e.g.
`destroy_live` or `vmmate` for the controller's unit tests; also $TEST_PAR_SERIAL) run alone.
--one-thread NAME (repeatable; also $TEST_PAR_ONE_THREAD): that binary runs beside the others but
its own tests one at a time (`--test-threads=1` appended to its arguments), for a binary whose tests
race each other under load.
--times FILE writes "<seconds> <cwd> <binary>" per binary (slowest first).
--order FILE (a --times file of an earlier run): binaries start longest first by that file's seconds (keyed by
working directory and binary name without its hash) instead of in cargo's order; binaries not in the file start
after the known ones, in cargo's order. cargo is no longer held while all slots are busy (the runner queues the
binary and returns), so a slow binary cargo reaches late no longer ends the gate alone. Only the start order
changes: the log keeps cargo's order and every binary still runs. --history DIR: --order and --times on
DIR/<key>.times ("<seconds>\t<cwd>\t<binary path>"), key = sha1 of the working directory and the cargo command; the file is merged (a binary not run
this time keeps its old entry) and replaced atomically. VMMATE_TEST_PAR_ORDER=0 turns ordering off (cargo order,
as before) while still writing the history. --history-file FILE: the same on one named file (lanegate keeps one per
crate for every lane's worktree). A binary whose working directory is not in the file is ordered by the longest
entry of the same binary name (another worktree of the same crate).
--timeout S (the gate's budget, default 1800; $VMMATE_TEST_PAR_TIMEOUT overrides it): seconds from the
first binary's start until every binary and cargo have ended. Past it the binaries still running are
named, stopped (their process groups, then SIGKILL after a grace) and the gate fails; so does a binary
whose monitor died without recording its exit status.
Each binary runs in its own process group (its children are stopped with it) with SIGINT not
ignored. If the gate is stopped (SIGTERM/SIGINT/SIGHUP), cargo and every binary still running are
stopped; if this script dies outright (SIGKILL), each binary's watchdog sees the pipe from this
script close and stops the binary's group.
"""
import hashlib
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
RUNNER = os.path.join(HERE, "test-par-runner.sh")
MARK = re.compile(r"^@@test-par slot (\d+)@@$")


def host_triple():
    out = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True).stdout
    return next(l.split(": ", 1)[1].strip() for l in out.splitlines() if l.startswith("host: "))


def slots(d):
    return sorted((int(n.split(".")[1]) for n in os.listdir(d) if n.startswith("slot.")))


def read(p, default=""):
    try:
        with open(p, errors="replace") as f:
            return f.read()
    except OSError:
        return default


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except OSError:
        return True


def running(d):
    """Slots started and without an exit status: [(slot, pid or None)]."""
    out = []
    for n in slots(d):
        if os.path.exists(f"{d}/slot.{n}/start") and not os.path.exists(f"{d}/slot.{n}/rc"):
            pid = read(f"{d}/slot.{n}/pid").strip()
            out.append((n, int(pid) if pid.isdigit() else None))
    return out


def name_of(d, n):
    b = bin_of(d, n)
    return os.path.basename(b).rsplit("-", 1)[0] if b else f"slot {n}"


def key_of(cwd, binary):
    """(working directory, binary name without its hash): the --order/--history key of a binary (its path, which
    may have spaces: an X9 target)."""
    return os.path.realpath(cwd), os.path.basename(binary.strip()).rsplit("-", 1)[0]


def bin_of(d, n):
    """A slot's binary path (the runner's 'bin'; else the first word of its command)."""
    return read(f"{d}/slot.{n}/bin").strip() or (read(f"{d}/slot.{n}/cmd").split() or [""])[0]


def load_times(p):
    """A --times or history file as {(cwd, name): (seconds, cwd, cmd)}; a missing or unreadable file is empty.
    History lines are tab-separated (a working directory on the X9 has spaces); --times lines are space-separated."""
    out = {}
    for line in read(p).splitlines():
        tab = "\t" in line
        f = line.split("\t", 2) if tab else line.split(" ", 2)
        if len(f) == 3:
            try:
                out[key_of(f[1], f[2] if tab else (f[2].split() or [""])[0])] = (float(f[0]), f[1], f[2])
            except ValueError:
                pass
    return out


def update_history(p, rows, by_name):
    """Merge this run's (seconds, cwd, binary path) rows into history file `p` under an flock on p.lock and
    replace it atomically. by_name (--history-file, shared by every worktree of a crate): one entry per binary
    name, so the file stays bounded. A history that cannot be written only prints a note: the gate's verdict
    never depends on it."""
    try:
        import fcntl
        with open(f"{p}.lock", "a") as lk:
            fcntl.flock(lk, fcntl.LOCK_EX)
            merged = load_times(p)
            if by_name:
                merged = {("*", k[1]): v for k, v in merged.items()}
            merged.update({(("*", key_of(cwd, b)[1]) if by_name else key_of(cwd, b)): (t, cwd, b) for t, cwd, b in rows})
            tmp = f"{p}.tmp.{os.getpid()}"
            try:
                with open(tmp, "w") as f:
                    f.writelines(f"{t:.2f}\t{cwd}\t{b}\n" for t, cwd, b in sorted(merged.values(), reverse=True))
                os.replace(tmp, p)
            finally:
                if os.path.exists(tmp):
                    os.unlink(tmp)
    except OSError as ex:
        print(f"test-par: history {p} not updated: {ex}")


def schedule(d, jobs, prio):
    """Ordered mode: start queued slots (write 'go', then wake the slot's monitor through its fifo), longest known
    first, while fewer than `jobs` are active."""
    if os.path.exists(f"{d}/exclusive"):
        return
    ns = slots(d)
    ex = lambda n, f: os.path.exists(f"{d}/slot.{n}/{f}")
    active = sum(1 for n in ns if (ex(n, "go") or ex(n, "start")) and not ex(n, "rc"))
    queued = [n for n in ns if ex(n, "queued") and not ex(n, "go") and not ex(n, "rc")]
    if active >= jobs or not queued:
        return
    def p(n):
        k = key_of(read(f"{d}/slot.{n}/cwd").strip(), bin_of(d, n))
        return prio.get(k, prio.get(("*", k[1]), (-1.0,)))[0]
    queued.sort(key=lambda n: (-p(n), n))
    for n in queued[:jobs - active]:
        open(f"{d}/slot.{n}/go", "w").close()
        try:
            fd = os.open(f"{d}/slot.{n}/gofifo", os.O_WRONLY | os.O_NONBLOCK)
            try:
                os.write(fd, b"go\n")
            finally:
                os.close(fd)
        except OSError:
            pass  # (no reader: the monitor rechecks 'go' within 1 s, or it is gone and the slot is lost)


def stop_all(d, cargo, grace=5.0):
    """SIGTERM cargo's process group and every running binary's, SIGKILL what is left after `grace`."""
    groups = []
    if cargo and cargo.poll() is None:
        groups.append(cargo.pid)  # its own session: cargo, a waiting runner, doctests (each monitor and binary has its own group)
    groups += [pid for _, pid in running(d) if pid]
    # queued monitors that have not started their binary (their own process groups): they would otherwise
    # wait for the directory to go
    for n in slots(d):
        s = f"{d}/slot.{n}"
        mp = read(f"{s}/mpid").strip()
        if os.path.exists(f"{s}/queued") and not os.path.exists(f"{s}/start") and mp.isdigit():
            groups.append(int(mp))
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for g in groups:
            try:
                os.killpg(g, sig)
            except OSError:
                pass
        end = time.monotonic() + grace
        while sig == signal.SIGTERM and time.monotonic() < end and any(alive(g) for g in groups):
            if cargo:
                cargo.poll()  # reap cargo (our child) so it no longer counts as alive
            time.sleep(0.05)
        if not any(alive(g) for g in groups):
            break
    # A slot released just before the scan above can fork its binary (its own group) after it;
    # its monitor ignores TERM until the pid file and watchdog exist, so a re-scan finds and stops it
    late = [pid for _, pid in running(d) if pid and pid not in groups]
    for sig in (signal.SIGTERM, signal.SIGKILL) if late else ():
        for g in late:
            try:
                os.killpg(g, sig)
            except OSError:
                pass
        end = time.monotonic() + grace
        while sig == signal.SIGTERM and time.monotonic() < end and any(alive(g) for g in late):
            time.sleep(0.05)
    if cargo and cargo.poll() is None:
        cargo.wait()


def main(argv):
    jobs = int(os.environ.get("TEST_PAR_JOBS") or max(1, (os.cpu_count() or 8) // 2))
    serial = (os.environ.get("TEST_PAR_SERIAL") or "").split()
    one = (os.environ.get("TEST_PAR_ONE_THREAD") or "").split()
    times = None
    order = None
    history = None
    hist_file = None
    timeout = 1800.0
    while argv and argv[0].startswith("--"):
        a = argv.pop(0)
        if a == "--selftest":
            return selftest()
        if a == "--timeout":
            timeout = float(argv.pop(0))
        elif a == "--jobs":
            jobs = int(argv.pop(0))
        elif a == "--serial":
            serial.append(argv.pop(0))
        elif a == "--one-thread":
            one.append(argv.pop(0))
        elif a == "--times":
            times = argv.pop(0)
        elif a == "--order":
            order = argv.pop(0)
        elif a == "--history":
            history = argv.pop(0)
        elif a == "--history-file":
            hist_file = argv.pop(0)
        else:
            print(f"test-par.py: unknown option {a}", file=sys.stderr)
            return 2
    if os.environ.get("VMMATE_TEST_PAR_TIMEOUT"):
        timeout = float(os.environ["VMMATE_TEST_PAR_TIMEOUT"])
    if len(argv) < 2 or os.path.basename(argv[0]) != "cargo" or "test" not in argv[1:3] or "--no-run" in argv:
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 2
    hist = None
    if history and hist_file:
        print("test-par.py: --history and --history-file exclude each other", file=sys.stderr)
        return 2
    if history == "auto":
        history = os.environ.get("TEST_PAR_HISTORY") or os.path.expanduser("~/.vmmate/cache/test-par")
    if history:
        os.makedirs(history, exist_ok=True)
        k = hashlib.sha1((os.getcwd() + "\0" + "\0".join(argv)).encode()).hexdigest()[:16]
        hist = os.path.join(history, f"{k}.times")
        order = order or hist
    if hist_file:
        os.makedirs(os.path.dirname(os.path.abspath(hist_file)), exist_ok=True)
        hist = hist_file
        order = order or hist
    if os.environ.get("VMMATE_TEST_PAR_ORDER") == "0":
        order = None
    prio = load_times(order) if order else {}
    for (_, nm), v in list(prio.items()):
        if v[0] > prio.get(("*", nm), (-1.0,))[0]:
            prio[("*", nm)] = v
    d = tempfile.mkdtemp(prefix="test-par.")
    env = dict(os.environ)
    var = "CARGO_TARGET_" + re.sub(r"[-.]", "_", host_triple()).upper() + "_RUNNER"
    if env.get(var):
        print(f"test-par.py: {var} is already set ({env[var]})", file=sys.stderr)
        return 2
    # the watchdog pipe: this process holds the only write end (not inherited), every runner and
    # monitor the read end; it reads EOF when this process is gone, however it ended
    watch_r, watch_w = os.pipe()
    # cargo splits a runner variable at whitespace: a checkout path with a space (the X9 volume)
    # gets the runner through a link in the temporary directory
    runner = RUNNER
    if any(c.isspace() for c in RUNNER):
        runner = os.path.join(d, "test-par-runner.sh")
        os.symlink(RUNNER, runner)
    env.update({var: runner, "TEST_PAR_DIR": d, "TEST_PAR_JOBS": str(max(1, jobs)),
                "TEST_PAR_SERIAL": " ".join(serial), "TEST_PAR_ONE_THREAD": " ".join(one),
                "TEST_PAR_WATCH_FD": str(watch_r)})
    env.update({"TEST_PAR_ORDER": "1" if order else "0", "TEST_PAR_PID": str(os.getpid())})
    cargo = None

    def on_signal(sig, _frame):
        sys.exit(128 + sig)  # the finally below stops cargo and the binaries

    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, on_signal)
    t0 = time.monotonic()
    try:
        with open(f"{d}/cargo.log", "wb") as log:
            cargo = subprocess.Popen(argv, env=env, stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                                     start_new_session=True, pass_fds=(watch_r,))
        os.close(watch_r)
        # cargo and every started binary end (a slot cargo never got to start has no 'start'),
        # within the deadline counted from the first binary's start
        first, lost, timed_out = None, {}, False
        nslots, settled = -1, time.monotonic()
        while True:
            crc = cargo.poll()
            now = time.monotonic()
            # ordered: let cargo queue its burst of binaries first (no new slot for 1 s, or cargo done), so the
            # first starts are the longest known and not just cargo's first binaries
            ns = len(slots(d))
            if ns != nslots:
                nslots, settled = ns, now
            if order and (crc is not None or now - settled >= 1.0):
                schedule(d, max(1, jobs), prio)
            # queued slots not started: their monitor gone means they never will (no rc: the gate fails).
            # (scanned before `running`: a slot that starts in between is then counted in `running`)
            pend = []
            for n in slots(d):
                s = f"{d}/slot.{n}"
                if os.path.exists(f"{s}/queued") and not os.path.exists(f"{s}/start") and not os.path.exists(f"{s}/rc"):
                    mp = read(f"{s}/mpid").strip()
                    if mp.isdigit() and not alive(int(mp)):
                        lost.setdefault(n, now)
                        if now - lost[n] > 3 and not os.path.exists(f"{s}/start"):
                            print(f"test-par: {name_of(d, n)} never started (its monitor died)")
                            with open(f"{s}/rc", "w") as f:
                                f.write("lost\n")
                            continue
                    pend.append(n)
            run = running(d)
            if crc is not None and not run and not pend:
                break
            # the deadline counts from the first start, or from cargo's end when slots wait that never started
            if first is None and (any(os.path.exists(f"{d}/slot.{n}/start") for n in slots(d))
                                  or (crc is not None and pend)):
                first = now
            for n, pid in run:
                # a monitor gone without an exit status (its binary gone too) never writes one
                if pid and not alive(pid) and not os.path.exists(f"{d}/slot.{n}/rc"):
                    lost.setdefault(n, now)
                    if now - lost[n] > 3 and not os.path.exists(f"{d}/slot.{n}/rc"):
                        print(f"test-par: {name_of(d, n)} ended without an exit status (its monitor died)")
                        with open(f"{d}/slot.{n}/rc", "w") as f:
                            f.write("lost\n")
            if first is not None and now - first > timeout:
                names = ", ".join([name_of(d, n) for n, _ in run] + [name_of(d, n) + " (queued)" for n in pend]) or "none"
                print(f"test-par: TIMEOUT: past {timeout:.0f}s (--timeout / VMMATE_TEST_PAR_TIMEOUT) "
                      f"still running: {names}{'' if crc is not None else ' (and cargo)'}; stopping them")
                sys.stdout.flush()
                stop_all(d, cargo)
                timed_out = True
                crc = cargo.returncode
                break
            time.sleep(0.1)
        wall = time.monotonic() - t0
        failed, seen, rows, hrows, tops = [], set(), [], [], []
        for line in read(f"{d}/cargo.log").splitlines(keepends=True):
            m = MARK.match(line.strip())
            if not m:
                sys.stdout.write(line)
                continue
            n = int(m.group(1))
            seen.add(n)
            s = f"{d}/slot.{n}"
            sys.stdout.write(read(f"{s}/out"))
            rc = read(f"{s}/rc").strip()
            if rc != "0":
                failed.append((n, rc or "none"))
        for n in slots(d):
            s = f"{d}/slot.{n}"
            if n not in seen:  # cargo stopped before printing the marker: a gate failure
                failed.append((n, read(f"{s}/rc").strip() or "not run"))
            if os.path.exists(f"{s}/start") and os.path.exists(f"{s}/end"):
                t = max(0.0, os.stat(f"{s}/end").st_mtime - os.stat(f"{s}/start").st_mtime)
                rows.append((t, read(f"{s}/cwd").strip(), read(f"{s}/cmd").strip()))
                tops.append((t, n))
                if read(f"{s}/rc").strip() == "0":  # (a failed or stopped binary's time says little)
                    hrows.append((t, read(f"{s}/cwd").strip(), bin_of(d, n)))
        rows.sort(reverse=True)
        sys.stdout.flush()
        if times:
            with open(times, "w") as f:
                f.writelines(f"{t:.2f} {cwd} {cmd}\n" for t, cwd, cmd in rows)
        if hist and hrows:
            update_history(hist, hrows, by_name=bool(hist_file))
        top = ", ".join(f"{name_of(d, n)} {t:.0f}s" for t, n in sorted(tops, reverse=True)[:5])
        print(f"test-par: {len(rows)} binaries, {jobs} at a time, wall {wall:.0f}s{', longest first' if order else ''}; "
              f"slowest: {top}")
        for n, rc in failed:
            s = f"{d}/slot.{n}"
            print(f"\ntest-par: FAILED (exit {rc}): {read(f'{s}/cmd').strip()} (in {read(f'{s}/cwd').strip()})")
            print("".join(read(f"{s}/out").splitlines(keepends=True)[-40:]), end="")
        if crc != 0:
            print(f"\ntest-par: cargo exited {crc}")
        if timed_out:
            print(f"\ntest-par: FAILED: the gate ran past its {timeout:.0f}s budget")
        return 0 if crc == 0 and not failed and not timed_out else 1
    finally:
        stop_all(d, cargo)
        os.close(watch_w)
        shutil.rmtree(d, ignore_errors=True)


FAKE_CARGO = r"""#!/bin/bash
# a stand-in for `cargo test`: runs each binary named in $FAKE_BINS through the target runner,
# which it splits at whitespace as cargo does (unquoted)
runner=$(env | sed -n 's/^CARGO_TARGET_[A-Z0-9_]*_RUNNER=//p' | head -1)
for b in $FAKE_BINS; do
  echo "     Running $b"
  $runner "$b" || exit 101
done
"""
FAKE_BINS = {
    # passes; its tests see SIGINT and SIGHUP not ignored and their own process group
    "ok": "exec python3 -I -c 'import os,signal,sys\n"
          "bad=[s.name for s in (signal.SIGINT,signal.SIGHUP) if signal.getsignal(s)==signal.SIG_IGN]\n"
          "bad+=[\"pgid\"] if os.getpgrp()!=os.getpid() else []\n"
          "print(\"test result: ok\" if not bad else \"ignored/shared: %s\" % bad); sys.exit(1 if bad else 0)'",
    "fails": "echo 'test result: FAILED'; exit 3",
    # record their start order (the ordering tests)
    "first": "echo first >>\"$FAKE_DIR/order\"; sleep 0.3; echo 'test result: ok'",
    "second": "echo second >>\"$FAKE_DIR/order\"; sleep 0.3; echo 'test result: ok'",
    "third": "echo third >>\"$FAKE_DIR/order\"; sleep 0.3; echo 'test result: ok'",
    # hangs, with a child of its own (stopped with it: the same process group)
    "hangs": "sleep 1000 & echo $! >\"$FAKE_DIR/hangs.child\"; echo $$ >\"$FAKE_DIR/hangs.pid\"; wait",
}


def selftest():
    def bins(d, names):
        out = []
        for nm in names:
            p = f"{d}/target/debug/deps/{nm}-0123abcd"
            with open(p, "w") as f:
                f.write(f"#!/bin/bash\nexec 2>&1\n{FAKE_BINS[nm]}\n")
            os.chmod(p, 0o755)
            out.append(p)
        return " ".join(out)

    def gone(path, within=10.0):
        pid = int(read(path).strip() or 0)
        end = time.monotonic() + within
        while pid and alive(pid) and time.monotonic() < end:
            time.sleep(0.05)
        return pid and not alive(pid)

    def wait_file(path, within=10.0):
        end = time.monotonic() + within
        while not os.path.exists(path) and time.monotonic() < end:
            time.sleep(0.05)
        return os.path.exists(path)

    errs = []
    with tempfile.TemporaryDirectory(prefix="test-par-selftest.") as d:
        os.makedirs(f"{d}/bin")
        os.makedirs(f"{d}/target/debug/deps")
        with open(f"{d}/bin/cargo", "w") as f:
            f.write(FAKE_CARGO)
        os.chmod(f"{d}/bin/cargo", 0o755)
        me = [sys.executable, "-I", os.path.abspath(__file__)]
        env = dict(os.environ, FAKE_DIR=d)
        for k in ("VMMATE_TEST_PAR_TIMEOUT", "VMMATE_TEST_PAR_ORDER", "TEST_PAR_ORDER", "TEST_PAR_PID"):
            env.pop(k, None)

        def gate(names, *opts, **kw):
            e = dict(env, FAKE_BINS=bins(d, names))
            return subprocess.run(me + list(opts) + [f"{d}/bin/cargo", "test"], env=e, capture_output=True,
                                  text=True, **kw)

        # 1. a passing and a failing binary: the gate fails, the passing one's output is in the log
        r = gate(["ok", "fails"], "--timeout", "30")
        if r.returncode != 1 or "test result: ok" not in r.stdout or "FAILED (exit 3)" not in r.stdout:
            errs.append(f"ok+fails: rc {r.returncode}\n{r.stdout}{r.stderr}")
        r = gate(["ok"], "--timeout", "30")
        if r.returncode != 0:
            errs.append(f"ok alone: rc {r.returncode}\n{r.stdout}{r.stderr}")
        # 1b. --order: longest known first (third, then second), unknown (first) last; the log keeps cargo's order
        def order_of():
            o = read(f"{d}/order").split()
            if os.path.exists(f"{d}/order"):
                os.unlink(f"{d}/order")
            return o
        with open(f"{d}/hist.times", "w") as f:
            f.write(f"5.00\t{os.getcwd()}\t{d}/target/debug/deps/third-0123abcd\n"
                    f"2.00\t{os.getcwd()}\t{d}/target/debug/deps/second-9999eeee\n")
        r = gate(["first", "second", "third"], "--jobs", "1", "--order", f"{d}/hist.times", "--timeout", "30")
        o = order_of()
        if r.returncode != 0 or o != ["third", "second", "first"] or "longest first" not in r.stdout:
            errs.append(f"order: rc {r.returncode} start order {o}\n{r.stdout}{r.stderr}")
        heads = [l.split()[-1].split("/")[-1] for l in r.stdout.splitlines() if "Running" in l]
        if heads != ["first-0123abcd", "second-0123abcd", "third-0123abcd"]:
            errs.append(f"order: log headers {heads}")
        # without --order: cargo's order
        r = gate(["first", "second", "third"], "--jobs", "1", "--timeout", "30")
        if order_of() != ["first", "second", "third"]:
            errs.append("no order: not cargo's order")
        # a serial binary under --order still runs alone, after everything queued before it
        e = dict(env, FAKE_BINS=bins(d, ["first", "second", "third"]), TEST_PAR_SERIAL="second")
        r = subprocess.run(me + ["--jobs", "2", "--order", f"{d}/hist.times", "--timeout", "30", f"{d}/bin/cargo", "test"],
                           env=e, capture_output=True, text=True, timeout=60)
        o = order_of()
        if r.returncode != 0 or o[:2] != ["first", "second"] or len(o) != 3:
            errs.append(f"order+serial: rc {r.returncode} start order {o}\n{r.stdout}{r.stderr}")
        # 1c. --history: written after a run, merged on the next (a binary not run keeps its entry), then ordering
        h = f"{d}/hist"
        r = gate(["first", "second"], "--jobs", "1", "--history", h, "--timeout", "30")
        r2 = gate(["third"], "--jobs", "1", "--history", h, "--timeout", "30")
        hf = [f for f in os.listdir(h) if f.endswith(".times")] if os.path.isdir(h) else []
        names = sorted(l.split("\t")[2].split("/")[-1].rsplit("-", 1)[0] for f in hf for l in read(f"{h}/{f}").splitlines())
        if r.returncode or r2.returncode or len(hf) != 1 or names != ["first", "second", "third"]:
            errs.append(f"history: rc {r.returncode}/{r2.returncode} files {hf} names {names}\n{r.stdout}{r2.stdout}")
        order_of() if os.path.exists(f"{d}/order") else None
        # --history-file from another worktree (another cwd): ordered by binary name
        with open(f"{d}/hf.times", "w") as f:
            f.write(f"9.00\t/elsewhere/crate\t/elsewhere/target/debug/deps/third-77777777\n")
        r = gate(["first", "third"], "--jobs", "1", "--history-file", f"{d}/hf.times", "--timeout", "30")
        o = order_of()
        hl = read(f"{d}/hf.times")
        # (one entry per binary name, this run's third replaces the other worktree's)
        if (r.returncode != 0 or o != ["third", "first"] or "/elsewhere/" in hl or "first-0123abcd" not in hl
                or "third-0123abcd" not in hl or len(hl.splitlines()) != 2):
            errs.append(f"history-file: rc {r.returncode} order {o}\n{hl}{r.stdout}{r.stderr}")
        # VMMATE_TEST_PAR_ORDER=0: cargo's order even with a history that says otherwise
        e = dict(env, FAKE_BINS=bins(d, ["third", "first"]), VMMATE_TEST_PAR_ORDER="0")
        subprocess.run(me + ["--jobs", "1", "--order", f"{d}/hist.times", "--timeout", "30", f"{d}/bin/cargo", "test"],
                       env=e, capture_output=True, text=True, timeout=60)
        if order_of() != ["third", "first"]:
            errs.append("VMMATE_TEST_PAR_ORDER=0: not cargo's order")
        # 1d. --order with a hanging queued binary: the deadline names it (queued or running) and stops it
        for f in ("hangs.pid", "hangs.child"):
            if os.path.exists(f"{d}/{f}"):
                os.unlink(f"{d}/{f}")
        e = dict(env, FAKE_BINS=bins(d, ["hangs", "ok"]), VMMATE_TEST_PAR_TIMEOUT="2")
        r = subprocess.run(me + ["--jobs", "1", "--order", f"{d}/hist.times", f"{d}/bin/cargo", "test"], env=e,
                           capture_output=True, text=True, timeout=60)
        if r.returncode != 1 or "TIMEOUT" not in r.stdout or not gone(f"{d}/hangs.pid", 3):
            errs.append(f"order+hang: rc {r.returncode}\n{r.stdout}{r.stderr}")
        for f in ("hangs.pid", "hangs.child"):
            if os.path.exists(f"{d}/{f}"):
                os.unlink(f"{d}/{f}")
        # 2. a hanging binary: past the deadline it is named, stopped with its child, the gate fails
        t = time.monotonic()
        e = dict(env, FAKE_BINS=bins(d, ["ok", "hangs"]), VMMATE_TEST_PAR_TIMEOUT="2")
        r = subprocess.run(me + ["--timeout", "600", f"{d}/bin/cargo", "test"], env=e, capture_output=True,
                           text=True, timeout=60)
        took = time.monotonic() - t
        if r.returncode != 1 or not re.search(r"^test-par: TIMEOUT: .*still running: hangs;", r.stdout, re.M):
            errs.append(f"hang: rc {r.returncode} after {took:.1f}s\n{r.stdout}{r.stderr}")
        if took > 20:
            errs.append(f"hang: the gate took {took:.1f}s with a 2s budget")
        if not gone(f"{d}/hangs.pid", 1) or not gone(f"{d}/hangs.child", 1):
            errs.append("hang: the binary or its child still runs after the gate")
        # 3. this script killed outright (SIGKILL): the watchdog stops the binary and its child
        for f in ("hangs.pid", "hangs.child"):
            os.unlink(f"{d}/{f}")
        e = dict(env, FAKE_BINS=bins(d, ["hangs"]))
        p = subprocess.Popen(me + ["--timeout", "600", f"{d}/bin/cargo", "test"], env=e,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if not wait_file(f"{d}/hangs.child"):
            errs.append("watchdog: the hanging binary never started")
        p.kill()  # our own child
        p.wait()
        if not gone(f"{d}/hangs.pid") or not gone(f"{d}/hangs.child"):
            errs.append("watchdog: the binary or its child outlived a SIGKILLed test-par.py")
            for f in ("hangs.child", "hangs.pid"):  # (our own test processes)
                try:
                    os.kill(int(read(f"{d}/{f}").strip()), signal.SIGKILL)
                except (OSError, ValueError):
                    pass
        # 4. a checkout path with a space (the X9 volume, 880 row 375 N1): a copy of this script
        # and its runner there; the fake cargo splits the runner variable at whitespace as cargo
        # does, so the binary runs only through the link in the temporary directory
        sp = f"{d}/tp space/scripts"
        os.makedirs(sp)
        for f in ("test-par.py", "test-par-runner.sh", "homeguard.py"):
            shutil.copy2(os.path.join(HERE, f), sp)
        e = dict(env, FAKE_BINS=bins(d, ["ok"]))
        r = subprocess.run([sys.executable, "-I", f"{sp}/test-par.py", "--timeout", "30", f"{d}/bin/cargo", "test"],
                           env=e, capture_output=True, text=True, timeout=60)
        if r.returncode != 0 or "test result: ok" not in r.stdout:
            errs.append(f"spaced path: rc {r.returncode}\n{r.stdout}{r.stderr}")
    for e in errs:
        print(f"test-par selftest: FAIL {e}")
    print("test-par selftest: " + ("FAILED" if errs else "ok (pass/fail, order + history + serial, deadline + group stop, "
                                    "watchdog, signals, spaced path)"))
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
