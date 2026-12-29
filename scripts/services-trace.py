#!/usr/bin/env python3 -I
"""Which service-control, RPC and device calls the compat suite apps make (rust-services
phase 1, docs/designs/rust-services.md).

Run the suite with Wine's service channels, then summarise "call -> apps":
  scripts/compat.py run --trace "+service,+plugplay,+mountmgr,+nsi,rpcss.exe:+ole,rpcss.exe:+rpcss,+pid"
  scripts/services-trace.py docs/compat/latest-<engine>-trace.json

Sources (Wine's own traces, nothing patched): services.exe server functions
(`trace:service:svcctl_*`; those without a TRACE in Wine are seen on the client side,
sechost's `trace:service:<Api>`), drivers the SCM starts (`process_send_start_message`),
rpcss's endpoint mapper (`trace:ole:ept_*`) and running object table (`trace:rpcss:Irot*`),
mountmgr/nsiproxy IOCTLs (`mountmgr_ioctl`, `nsi_ioctl` and nsiproxy's table handlers),
nsi.dll client calls and ntoskrnl's PnP event sender. The run logs are read from
~/.vmmate/runs/<run>/record/engine.log (`trace_runs` of each result).
"""
import collections
import json
import os
import re
import sys

RUNS = os.path.expanduser("~/.vmmate/runs")
# these traces read every line of a run's engine.log: the controllers this script starts keep
# far more of it than the default 64 MiB cap (logcap.rs)
os.environ.setdefault("VMMATE_RUN_LOG_CAP_MB", "4096")


def ctl(dev, fn, method, access):
    return (dev << 16) | (access << 14) | (fn << 2) | method


# include/ddk/mountmgr.h and Wine's private mountmgr IOCTLs (dlls/mountmgr.sys/mountmgr.h).
MOUNTMGR = {ctl(0x6d, fn, 0, access): name for name, fn, access in [
    ("CREATE_POINT", 0, 3), ("DELETE_POINTS", 1, 3), ("QUERY_POINTS", 2, 0),
    ("DELETE_POINTS_DBONLY", 3, 3), ("NEXT_DRIVE_LETTER", 4, 3), ("CHANGE_NOTIFY", 8, 1),
    ("DEFINE_UNIX_DRIVE", 32, 3), ("QUERY_UNIX_DRIVE", 33, 1),
    ("DEFINE_SHELL_FOLDER", 34, 3), ("QUERY_SHELL_FOLDER", 35, 1),
    ("READ_CREDENTIAL", 48, 1), ("WRITE_CREDENTIAL", 49, 2), ("DELETE_CREDENTIAL", 50, 2),
    ("ENUMERATE_CREDENTIALS", 51, 1), ("QUERY_DHCP_REQUEST_PARAMS", 64, 3),
    ("QUERY_SYMBOL_FILE", 80, 1)]}
# Wine's nsiproxy.sys IOCTLs (include/wine/nsi.h).
NSI = {ctl(0x12, 0x400 + fn, 0, 0): name for fn, name in enumerate(
    ["ENUMERATE_ALL", "GET_ALL_PARAMETERS", "GET_PARAMETER", "ICMP_ECHO", "CHANGE_NOTIFICATION"])}
LINE = re.compile(r"^([0-9a-f]+):([0-9a-f]+):(trace|warn|err|fixme):(\w+):(\w+) ?(.*)")
NAMED = ("svcctl_OpenServiceW", "svcctl_CreateServiceW", "svcctl_GetServiceDisplayNameW")


def calls_in(path):
    """Yield (call, detail) for one engine log."""
    for line in open(path, errors="replace"):
        m = LINE.match(line)
        if not m:
            continue
        _pid, _tid, cls, ch, fn, rest = m.groups()
        if ch == "service":
            if fn.startswith("svcctl_"):
                a = re.match(r'\(L"([^"]*)"', rest) if fn in NAMED else None
                yield "svcctl " + fn[7:], a.group(1) if a else None
            elif fn == "process_send_start_message":
                a = re.search(r'L"([^"]*)"', rest)
                yield "SCM starts", a.group(1) if a else "?"
            elif fn[0].isupper() and fn != "QueryServiceConfigW":
                yield "sechost " + fn, None
        elif ch == "mountmgr" and fn == "mountmgr_ioctl":
            a = re.match(r"ioctl ([0-9a-f]+)", rest)
            yield "mountmgr IOCTL", MOUNTMGR.get(int(a.group(1), 16), "0x" + a.group(1)) if a else "?"
        elif ch == "nsi" and fn == "nsi_ioctl":
            a = re.match(r"ioctl ([0-9a-f]+)", rest)
            yield "nsiproxy IOCTL", NSI.get(int(a.group(1), 16), "0x" + a.group(1)) if a else "?"
        elif ch == "nsi" and cls == "trace" and fn.startswith("Nsi"):
            yield "nsi.dll " + fn, None
        elif ch == "nsi" and cls == "trace" and fn not in ("nsi_ioctl", "DriverEntry"):
            yield "nsiproxy table", fn
        elif ch == "rpcss":
            yield "irot " + fn, None
        elif ch == "ole" and fn.startswith("ept_"):
            yield "epm " + fn, None
        elif ch == "plugplay" and fn == "send_devicechange":
            yield "plugplay_send_event (ntoskrnl)", None


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    results = json.load(open(sys.argv[1]))["results"]
    apps = sorted(r["id"] for r in results)
    uses = collections.defaultdict(set)
    for r in results:
        for run in r.get("trace_runs") or []:
            path = os.path.join(RUNS, run or "", "record", "engine.log")
            if run and os.path.isfile(path):
                for call, detail in calls_in(path):
                    uses[(call, detail)].add(r["id"])
    print(f"{len(apps)} apps\n\n| call | apps |\n|---|---|")
    for (call, detail), a in sorted(uses.items(), key=lambda kv: (kv[0][0], kv[0][1] or "")):
        who = "all" if len(a) == len(apps) else f"{len(a)}: " + ", ".join(sorted(a))
        print(f"| {call}{f' `{detail}`' if detail else ''} | {who} |")


if __name__ == "__main__":
    main()
