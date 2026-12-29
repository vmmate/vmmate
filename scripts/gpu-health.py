#!/usr/bin/env python3
"""Refuses GPU work while the host's IOKit client termination is wedged.

When a process dies with GPU work the kernel cannot finish, its AGXDeviceUserClient stays
"inactive, busy" and the process stays in state ?E (exiting, unkillable). IOKit tears user
clients down one at a time, so every client of every later process exit queues behind it:
IOSurface/AGX (and unrelated) user clients of dead processes pile up until the
IOSurfaceRoot 1020-client limit breaks new GPU work, and a shutdown waits out the
watchdog (incident 2026-10-15). Only a reboot recovers; any further GPU run makes it
worse.

A live process can wedge the GPU path too (incident 2026-10-17 13:05, a kernel panic): a test
holding the AGX submit lock while exiting made "IOGPU Completion" and every Metal client wait,
WindowServer stopped checking in and the userspace watchdog panicked the kernel after 120 s. No
user client is "inactive, busy" then, so after the client check two liveness probes run, each in a
child (scripts/gpu-liveness.m, compiled once into ~/.vmmate/cache/gpu-liveness): a WindowServer
round trip, then an empty Metal command buffer committed and waited for. A probe that misses its
deadline (3 s) is waited for a grace (20 s, well inside the 120 s watchdog) before the host is
called blocked, so a briefly busy GPU is no false positive. A probe still running after the grace
is never killed (it may be in a GPU wait): its pid is recorded in ~/.vmmate/locks/probe-pending,
and while that process lives every later call answers 2 without starting a probe, so at most one
late probe exists on the host. Probes run one at a time host-wide (~/.vmmate/locks/probe.lock).

The probe only detects a wedge and stops further GPU work (callers refuse to start it, check.sh
sets gpu-blocked); it does not prevent a panic: when a test has already wedged the GPU path, the
watchdog panics the kernel whether or not anyone noticed.

Exit 0: healthy. Exit 2: wedged (prints the oldest stuck clients and their owners, or the probe
that did not answer, or the pending late probe). Exit 3: the probe could not run (the helper did
not build: clang or the Command Line Tools licence; or a probe step failed at once: its step and
return code are printed); not a wedge. A Metal command buffer that completes with an error (step
'metal' return code 4) is exit 2: during a GPU gate it is the wedge's precursor. Exit 64: bad arguments (usage printed).
Usage: gpu-health.py [--max-busy-s N] [--no-probe | --probe-only] [--probe-deadline S] [--probe-grace S] [--cached]
  (default 20 s busy; a normal teardown takes ms; probe deadline 3 s, grace 20 s).
--cached (infra1 2026-11-02; callers that check right after taking gpu-tests, before their GPU work):
answer 0 without probing when a healthy result (exit 0, same arguments) is younger than CACHE_S (60 s)
and was taken in this boot on the same GPU (kern.boottime + the IOGPU accelerator's registry id, ~20 ms
to read); otherwise run the full check and, on exit 0 only, record it. Never cached: 2 and 3, nor any
answer while ~/.vmmate/locks/gpu-blocked or a pending late probe exists. Callers that ask after a unit
failed or timed out (unitrun.block_verdict, gpu_unit_free) never pass --cached: they need a fresh probe.
GPU_HEALTH_CACHE=0 turns the cache off (--cached is then ignored). The cache file is
~/.vmmate/locks/gpu-health.cache (one line: unix time, key).
Also used by scripts/check.sh (gpu_gate, and alongside every GPU gate), e2e.py, d3d-bench.py, the
winetest board and x86-coverage.py before GPU runs.
"""

import fcntl
import hashlib
import os
import re
import subprocess
import sys
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
PROBE_SRC = os.path.join(HERE, "gpu-liveness.m")
PROBE_DIR = os.path.expanduser("~/.vmmate/cache/gpu-liveness")
LOCKS = os.path.expanduser("~/.vmmate/locks")
PENDING = os.path.join(LOCKS, "probe-pending")

CLASSES = ("AGXDeviceUserClient", "IOSurfaceRootUserClient", "IOSurfaceSendRight")


def stuck_clients(max_busy_ms):
    out = subprocess.run(["ioreg", "-l", "-w0"], capture_output=True, text=True, errors="replace").stdout
    found = []
    cur = None
    for line in out.splitlines():
        m = re.search(r"\+-o \S+\s+<class (\w+), id 0x[0-9a-f]+, ([^>]*)>", line)
        if m:
            cur = (m.group(1), m.group(2))
            continue
        m = re.search(r'"IOUserClientCreator" = "pid (\d+), ([^"]*)"', line)
        if not (m and cur):
            continue
        cls, state = cur
        b = re.search(r"inactive, busy \d+ \((\d+) ms\)", state)
        if cls in CLASSES and b and int(b.group(1)) > max_busy_ms:
            found.append((int(b.group(1)), int(m.group(1)), m.group(2), cls))
    return sorted(found, reverse=True)


def probe_helper():
    """The compiled liveness helper (built once per source version), or None."""
    src = open(PROBE_SRC, "rb").read()
    exe = os.path.join(PROBE_DIR, "gpu-liveness-" + hashlib.sha256(src).hexdigest()[:16])
    if os.path.isfile(exe):
        return exe
    os.makedirs(PROBE_DIR, exist_ok=True)
    tmp = exe + f".tmp{os.getpid()}"
    try:
        r = subprocess.run(["clang", "-O2", "-fobjc-arc", "-o", tmp, PROBE_SRC, "-framework", "Foundation",
                            "-framework", "CoreGraphics", "-framework", "Metal"], capture_output=True, text=True)
    except OSError as e:
        sys.stderr.write(f"clang: {e}\n")
        return None
    if r.returncode:
        sys.stderr.write(r.stderr[-2000:])
        try:
            os.unlink(tmp)
        except FileNotFoundError:
            pass
        return None
    os.replace(tmp, exe)
    return exe


def pending_probe():
    """The recorded late probe as (pid, step) while that process still lives, else None (a stale
    record is removed). The process must still be a gpu-liveness helper (pid reuse)."""
    try:
        with open(PENDING) as f:
            rec = f.read().split()
        pid, step = int(rec[0]), rec[1]
    except (OSError, ValueError, IndexError):
        return None
    comm = subprocess.run(["ps", "-o", "comm=", "-p", str(pid)], capture_output=True, text=True).stdout
    if "gpu-liveness" in comm:
        return pid, step
    try:
        os.unlink(PENDING)
    except FileNotFoundError:
        pass
    return None


def probe(exe, step, deadline, grace):
    """0 when `step` finished in time, 2 when it did not answer within deadline + grace (left
    running, recorded as the pending probe), 3 when it failed at once."""
    t0 = time.monotonic()
    p = subprocess.Popen([exe, step], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
    what = "WindowServer" if step == "ws" else "Metal command completion"
    try:
        rc = p.wait(timeout=deadline)
    except subprocess.TimeoutExpired:
        try:
            rc = p.wait(timeout=grace)
            sys.stderr.write(f"gpu-health: probe '{step}' slow: answered after {time.monotonic() - t0:.1f} s "
                             f"(deadline {deadline:g} s)\n")
        except subprocess.TimeoutExpired:
            tmp = f"{PENDING}.tmp{os.getpid()}"
            with open(tmp, "w") as f:
                f.write(f"{p.pid} {step}\n")
            os.replace(tmp, PENDING)
            print(f"GPU BLOCKED: liveness probe '{step}' (pid {p.pid}) did not answer in "
                  f"{time.monotonic() - t0:.0f} s ({what} not responding); left running, not killed "
                  f"(recorded in {PENDING}); run no GPU work, reboot if it persists")
            return 2
    if rc == 0:
        return 0
    if step == "metal" and rc == 4:
        print(f"GPU BLOCKED: liveness probe 'metal' (pid {p.pid}): the empty command buffer completed with an "
              f"error (return code 4, {time.monotonic() - t0:.1f} s): the GPU path is failing; run no GPU work")
        return 2
    print(f"gpu-health: liveness probe step '{step}' failed with return code {rc} after "
          f"{time.monotonic() - t0:.1f} s (it answered: not a wedge)")
    return 3


USAGE = ("usage: gpu-health.py [--max-busy-s N] [--no-probe | --probe-only] "
         "[--probe-deadline S] [--probe-grace S] [--cached]")
CACHE = os.path.join(LOCKS, "gpu-health.cache")
CACHE_S = 60


def parse(args):
    opts = {"--max-busy-s": 20.0, "--probe-deadline": 3.0, "--probe-grace": 20.0}
    flags = set()
    i = 0
    while i < len(args):
        a = args[i]
        if a in ("--no-probe", "--probe-only", "--cached"):
            flags.add(a)
            i += 1
        elif a in opts:
            try:
                v = float(args[i + 1])
            except (IndexError, ValueError):
                raise ValueError(f"{a} needs a number")
            if not v >= 0:
                raise ValueError(f"{a} must be >= 0")
            opts[a] = v
            i += 2
        else:
            raise ValueError(f"unknown argument {a!r}")
    if len(flags - {"--cached"}) > 1:
        raise ValueError("--no-probe and --probe-only exclude each other")
    return opts, flags


def run_probes(deadline, grace):
    os.makedirs(LOCKS, exist_ok=True)
    # one prober at a time host-wide: a caller waits for the current one (bounded by
    # 2 * (deadline + grace)); then it sees that one's pending record if it was late
    with open(os.path.join(LOCKS, "probe.lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        pend = pending_probe()
        if pend:
            print(f"GPU BLOCKED: an earlier liveness probe '{pend[1]}' (pid {pend[0]}) is still not answering "
                  f"({PENDING}); no new probe started; run no GPU work, reboot if it persists")
            return 2
        exe = probe_helper()
        if not exe:
            print("gpu-health: could not build the liveness probe (scripts/gpu-liveness.m: clang or the "
                  "Command Line Tools licence); not a wedge")
            return 3
        # WindowServer first: no Metal work at all when it is already not answering
        rc = probe(exe, "ws", deadline, grace)
        return rc if rc else probe(exe, "metal", deadline, grace)


def cache_key(args):
    """This boot + this GPU + the check's arguments (without --cached), or None when unknown."""
    try:
        boot = subprocess.run(["sysctl", "-n", "kern.boottime"], capture_output=True, text=True, timeout=10).stdout
        m = re.search(r"sec = (\d+)", boot)
        io = subprocess.run(["ioreg", "-r", "-c", "IOGPU", "-d", "1"], capture_output=True, text=True,
                            errors="replace", timeout=10).stdout
        g = re.search(r"<class (\w+), id (0x[0-9a-f]+)", io)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if not (m and g):
        return None
    rest = ",".join(a for a in args if a != "--cached")
    return f"boot={m.group(1)};gpu={g.group(1)}:{g.group(2)};args={rest}"


def cache_usable():
    return (os.environ.get("GPU_HEALTH_CACHE", "1") != "0" and not os.path.exists(os.path.join(LOCKS, "gpu-blocked"))
            and not os.path.exists(PENDING))


def cache_hit(key):
    try:
        st = os.lstat(CACHE)
        if not (st.st_uid == os.getuid() and os.path.isfile(CACHE) and not os.path.islink(CACHE)):
            return False
        t, k = open(CACHE).read(4096).rstrip("\n").split(" ", 1)
        age = time.time() - float(t)
    except (OSError, ValueError):
        return False
    return k == key and 0 <= age < CACHE_S


def cache_store(key):
    try:
        os.makedirs(LOCKS, exist_ok=True)
        tmp = f"{CACHE}.tmp{os.getpid()}"
        with open(tmp, "w") as f:
            f.write(f"{time.time():.3f} {key}\n")
        os.replace(tmp, CACHE)
    except OSError:
        pass


def main():
    try:
        opts, flags = parse(sys.argv[1:])
    except ValueError as e:
        sys.stderr.write(f"gpu-health.py: {e}\n{USAGE}\n")
        return 64
    key = cache_key(sys.argv[1:]) if "--cached" in flags and cache_usable() else None
    if key and cache_hit(key):
        return 0
    rc = check(opts, flags)
    if key and rc == 0 and cache_usable():
        cache_store(key)
    return rc


def check(opts, flags):
    max_s = opts["--max-busy-s"]
    stuck = [] if "--probe-only" in flags else stuck_clients(int(max_s * 1000))
    if not stuck:
        if "--no-probe" in flags:
            return 0
        return run_probes(opts["--probe-deadline"], opts["--probe-grace"])
    print(
        f"GPU BLOCKED: {len(stuck)} GPU user clients stuck in termination > {max_s:g} s "
        "(IOKit teardown wedged; reboot the host, run no GPU work until then):"
    )
    for ms, pid, name, cls in stuck[:5]:
        print(f"  {cls} of pid {pid} ({name}) busy {ms / 1000:.0f} s")
    return 2


if __name__ == "__main__":
    sys.exit(main())
