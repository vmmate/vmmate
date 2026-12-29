#!/usr/bin/env -S python3 -I
"""signin-gaps: which hosts a launcher's sign-in was refused, from the egress proxy's log (block LS4).

A launcher's in-client sign-in page (Battle.net's "Welcome back", Epic v1's CEF page, Rockstar's Social Club)
fails quietly when the vendor's egress list refuses a CAPTCHA or anti-bot host: the page says "Failed to
initialize CAPTCHA", or the vendor rejects the login (Battle.net UAuth errorCode=1310 on 2026-11-08). This
reads the controller's egress log of one environment (<home>/egress/<env>/egress.jsonl, outside the
environment) after a sign-in and names, apart from everything else, the refused hosts under a sign-in check
provider (CHECK_PROVIDERS in crates/vmmate-urlbroker/src/signin.rs, read as text). It never edits a list: each
host requires a decision (host, count, the vendor), as the egress lists' rule requires.

Usage:
  signin-gaps.py <egress.jsonl> [more logs] [--since <ts_ms>] [--json]
  signin-gaps.py --selftest
Exit 0 always for a report (1 for a usage or selftest failure).
"""
import json
import os
import re
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SIGNIN_RS = os.path.join(ROOT, "crates", "vmmate-urlbroker", "src", "signin.rs")
REFUSED = ("dns_refused", "refused")
MAX_BYTES = 8 << 20


def providers(path=SIGNIN_RS):
    """The CHECK_PROVIDERS list of signin.rs, read as text."""
    with open(path, encoding="utf-8") as f:
        src = f.read()
    m = re.search(r"const CHECK_PROVIDERS: &\[&str\] = &\[(.*?)\];", src, re.S)
    if not m:
        raise SystemExit("signin-gaps: CHECK_PROVIDERS moved in " + path)
    return re.findall(r'"([a-z0-9.-]+)"', m.group(1))


def under(host, domain):
    return host == domain or host.endswith("." + domain)


def read_events(path, since=0):
    """The log's events at or after since (ms); the last MAX_BYTES only, never through a symlink."""
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as f:
        f.seek(0, 2)
        f.seek(max(0, f.tell() - MAX_BYTES))
        lines = f.read().decode("utf-8", "replace").splitlines()
    for ln in lines:
        try:
            e = json.loads(ln)
        except ValueError:
            continue
        if not isinstance(e, dict):
            continue
        try:
            ts = int(e.get("ts_ms") or 0)
        except (TypeError, ValueError, OverflowError):
            continue
        if ts >= since:
            yield e


def gaps(events, provs):
    """Refused hosts: (checks, others), each {host: count}."""
    checks, others = {}, {}
    for e in events:
        if e.get("event") not in REFUSED:
            continue
        host = str(e.get("host") or e.get("ip") or "?").lower().rstrip(".")[:253]
        side = checks if any(under(host, p) for p in provs) else others
        side[host] = side.get(host, 0) + 1
    return checks, others


def report(checks, others):
    out = []
    if checks:
        out.append("Sign-in checks refused (each needs a decision: host, count, vendor):")
        out += [f"  {h}  x{n}" for h, n in sorted(checks.items(), key=lambda x: (-x[1], x[0]))]
    else:
        out.append("No sign-in check host was refused.")
    if others:
        out.append("Other refused hosts:")
        out += [f"  {h}  x{n}" for h, n in sorted(others.items(), key=lambda x: (-x[1], x[0]))]
    return "\n".join(out)


def selftest():
    provs = providers()
    assert "hcaptcha.com" in provs and "datadome.co" in provs, provs
    ev = [
        {"ts_ms": 1, "event": "dns_refused", "host": "api-js.datadome.co"},
        {"ts_ms": 2, "event": "dns_refused", "host": "api-js.datadome.co."},
        {"ts_ms": 3, "event": "refused", "ip": "1.2.3.4", "port": 443, "host": "Client-API.ArkoseLabs.com"},
        {"ts_ms": 4, "event": "dns_refused", "host": "evildatadome.co"},
        {"ts_ms": 5, "event": "connection", "host": "account.battle.net"},
        {"ts_ms": 6, "event": "dns_refused", "host": "sentry.io"},
    ]
    checks, others = gaps(ev, provs)
    assert checks == {"api-js.datadome.co": 2, "client-api.arkoselabs.com": 1}, checks
    assert others == {"evildatadome.co": 1, "sentry.io": 1}, others
    assert gaps([e for e in ev if e["ts_ms"] >= 5], provs) == ({}, {"sentry.io": 1})
    assert "No sign-in check" in report({}, {})
    # a line whose ts_ms is not a number is skipped, never the end of the report
    with tempfile.TemporaryDirectory() as d:
        log = os.path.join(d, "egress.jsonl")
        with open(log, "w") as f:
            for ts in ['"x"', "[1]", '{"a": 1}', "Infinity", "NaN", "true", "7", '"8"', "null"]:
                f.write('{"ts_ms": %s, "event": "dns_refused", "host": "sentry.io"}\n' % ts)
            f.write("not json\n")
        got = [e["ts_ms"] for e in read_events(log, since=1)]
        assert got == [True, 7, "8"], got
    print("signin-gaps selftest OK")


def main(argv):
    if argv[1:] == ["--selftest"]:
        selftest()
        return 0
    paths, since, as_json, it = [], 0, False, iter(argv[1:])
    for a in it:
        if a == "--since":
            since = int(next(it, "0"))
        elif a == "--json":
            as_json = True
        elif a.startswith("-"):
            print(__doc__, file=sys.stderr)
            return 1
        else:
            paths.append(a)
    if not paths:
        print(__doc__, file=sys.stderr)
        return 1
    provs = providers()
    events = [e for p in paths for e in read_events(p, since)]
    checks, others = gaps(events, provs)
    print(json.dumps({"checks": checks, "others": others}, sort_keys=True) if as_json else report(checks, others))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
