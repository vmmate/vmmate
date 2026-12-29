#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Engine probe A/B for dnsapi (SEH1): dnsrace.c's exes in one fresh environment, arms off
and VMMATE_DNSAPI=1, through `vmmate call` in-process (VMMATE_CALL_FORWARD=0, so each
arm's switch reaches the run).
Usage: python3 -I dnsrace-ab.py <dir with dnsrace-a64.exe and dnsrace-x64.exe> [rounds]
Run it under scripts/with-lock.sh apps (and scripts/nocrash.sh). COMPAT_VMM names
the controller (default: target/release/vmmate of this checkout).
The off arm sets VMMATE_DNSAPI=0 (the kill switch; on ref1, where only =1 is on, the same as unset).
Expect off: exit 0x80000101 + "invalid frame" every run; VMMATE_DNSAPI=1: exit 0. The last lines are one
"DNSRACE <arm> aborts=<n>/<runs>" per arm."""
import json
import os
import subprocess
import sys

W = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else "."
VMM = os.environ.get("COMPAT_VMM") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../target/release/vmmate")
RUNS = int(sys.argv[2]) if len(sys.argv) > 2 else 3
ARMS = [("off", {"VMMATE_DNSAPI": "0"}), ("VMMATE_DNSAPI=1", {"VMMATE_DNSAPI": "1", "VMMATE_DNSAPI_STATS": "1"})]
EXES = ("dnsrace-a64.exe", "dnsrace-x64.exe")


def call(tool, args, extra=None, timeout=600):
    env = dict(os.environ, VMMATE_CALL_FORWARD="0", **(extra or {}))
    try:
        r = subprocess.run([VMM, "call", tool, json.dumps(args)], capture_output=True, text=True, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        return {"error": f"{tool}: no answer within {timeout} s"}
    try:
        return json.loads(r.stdout)
    except ValueError:
        return {"raw": r.stdout[-1500:], "err": r.stderr[-1500:]}


env = call("env_create", {"base": "win64-ref1-full"}).get("env")
print("env", env, flush=True)
aborts = {name: 0 for name, _ in ARMS}
runs = {name: 0 for name, _ in ARMS}
try:
    if not env:
        sys.exit(1)
    for exe in EXES:
        call("install", {"env": env, "path": os.path.join(W, exe)})
    for k in range(RUNS):
        for name, extra in ARMS:
            for exe in EXES:
                r = call("run", {"env": env, "exe": "C:\\vmmate\\install\\" + exe, "args": ["300"], "timeout_ms": 180000}, extra, 300)
                lg = json.dumps(call("run_log", {"env": env}, extra))
                ec = r.get("exit_code")
                hit = ec == 0x80000101 or "not in stack limits" in lg
                runs[name] += 1
                aborts[name] += hit
                print(k, name, exe, "exit", hex(ec) if isinstance(ec, int) else ec,
                      "invalid_frame" if "invalid frame" in lg else "-", (r.get("stdout") or "").strip()[-90:], flush=True)
finally:
    if env:
        print("destroy", json.dumps(call("env_destroy", {"env": env}))[:120], flush=True)
for name, _ in ARMS:
    print(f"DNSRACE {name} aborts={aborts[name]}/{runs[name]}", flush=True)
