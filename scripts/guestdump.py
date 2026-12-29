#!/usr/bin/env python3 -I
"""guestdump: the x86-64 emulator's guest-level thread dump of running environment processes.

  scripts/guestdump.py --prefix <environment dir> [--pid PID ...] [--pgid PGID] [--wait 2]

Every emulated x64 process started with VMMATE_X86_GUESTDUMP=1 in its environment (the controller passes
VMMATE_* through: set it where the controller runs, e.g. `--env VMMATE_X86_GUESTDUMP=1` in the lanes'
closetest) listens for SIGINFO and writes <prefix>/.vmmate-guestdump/<pid>-<n>.txt: per thread its Windows
thread id, whether it emulates, sits in the emulator's own code or in native code, the emulator's suspension
bytes (a request recorded but not served shows as `pending 1`), the guest RIP, a guest stack scan named as
module!export+offset, and the host frames (which Wine wait or server request it blocks in). Threads Wine runs
on the unix side alone are listed with their host frames. crates/vmmate-xtajit/src/guestdump.rs.

SIGINFO's default action is to discard it, so a process without the listener is not disturbed. Only signal
processes of environments you started. With --pgid, every process of that group (the controller's run pgid).
"""
import argparse
import glob
import os
import signal
import subprocess
import sys
import time


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--prefix", required=True, help="the environment directory (WINEPREFIX)")
    ap.add_argument("--pid", type=int, action="append", default=[])
    ap.add_argument("--pgid", type=int)
    ap.add_argument("--wait", type=float, default=2.0, help="seconds to wait for the files")
    a = ap.parse_args()
    pids = list(a.pid)
    if a.pgid:
        out = subprocess.run(["ps", "-g", str(a.pgid), "-o", "pid="], capture_output=True, text=True).stdout
        pids += [int(x) for x in out.split()]
    if not pids:
        sys.exit("guestdump: no process (--pid or --pgid)")
    d = os.path.join(a.prefix, ".vmmate-guestdump")
    before = set(glob.glob(os.path.join(d, "*.txt")))
    for p in pids:
        try:
            os.kill(p, signal.SIGINFO)
        except OSError as e:
            print(f"guestdump: pid {p}: {e}", file=sys.stderr)
    time.sleep(a.wait)
    new = sorted(set(glob.glob(os.path.join(d, "*.txt"))) - before)
    if not new:
        sys.exit("guestdump: no dump written (is VMMATE_X86_GUESTDUMP=1 set for these processes?)")
    for f in new:
        print(f"==== {f}")
        print(open(f, errors="replace").read())


if __name__ == "__main__":
    main()
