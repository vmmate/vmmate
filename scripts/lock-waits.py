#!/usr/bin/env python3
"""Host-lock wait report from ~/.vmmate/locks/waits.tsv (written by scripts/with-lock.sh).

  lock-waits.py summary [--since 24h] [--top 5]   per lock: takes, give-ups, total/median/p90/max wait,
                                                  total hold, top waiters (lane by total wait)
  lock-waits.py top [--since 2h] [-n 5]           the N longest single waits (acq and giveup lines)

Columns of waits.tsv (tab-separated, no header): unix time, local time, event (acq/rel/giveup/admit), lock,
slots, lane, pid, wait s, hold s ("-" before rel), command head. HOME decides the file. An "admit" line
(lock-lib.sh lk_admit, infra1 2026-11-02) is a take that first waited for the host to have memory and
CPU: its wait column is that admission time, its command column starts with the reason. The acq or
giveup line that follows includes the admission time in its wait; summary also shows it separately.
"""
import argparse
import os
import re
import sys
import time


def log_path():
    return os.path.join(os.path.expanduser("~"), ".vmmate", "locks", "waits.tsv")


def parse_since(s):
    m = re.fullmatch(r"(\d+)([smhd]?)", s.strip())
    if not m:
        raise SystemExit(f"lock-waits: bad --since '{s}' (e.g. 90m, 24h, 7d)")
    return int(m.group(1)) * {"": 1, "s": 1, "m": 60, "h": 3600, "d": 86400}[m.group(2)]


def num(s):
    try:
        return float(s)
    except ValueError:
        return None


def load(since_s):
    cut = time.time() - since_s
    rows = []
    try:
        f = open(log_path(), errors="replace")
    except OSError:
        return rows
    with f:
        for line in f:
            p = line.rstrip("\n").split("\t")
            if len(p) < 10 or num(p[0]) is None or float(p[0]) < cut:
                continue
            rows.append({"t": float(p[0]), "when": p[1], "ev": p[2], "lock": p[3], "slots": p[4],
                         "lane": p[5], "pid": p[6], "wait": num(p[7]), "hold": num(p[8]), "cmd": p[9]})
    return rows


def pct(xs, q):
    if not xs:
        return 0
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * (len(xs) - 1) + 0.5))]


def fmt(s):
    s = int(s)
    if s >= 3600:
        return f"{s // 3600}h{s % 3600 // 60:02d}m"
    if s >= 60:
        return f"{s // 60}m{s % 60:02d}s"
    return f"{s}s"


def summary(a):
    rows = load(parse_since(a.since))
    if not rows:
        print(f"no lock takes in the last {a.since} ({log_path()})")
        return 0
    for lock in sorted({r["lock"] for r in rows}):
        rs = [r for r in rows if r["lock"] == lock]
        waits = [r["wait"] for r in rs if r["ev"] in ("acq", "giveup") and r["wait"] is not None]
        acq = sum(1 for r in rs if r["ev"] == "acq")
        gu = sum(1 for r in rs if r["ev"] == "giveup")
        hold = sum(r["hold"] for r in rs if r["ev"] == "rel" and r["hold"] is not None)
        adm = [r["wait"] for r in rs if r["ev"] == "admit" and r["wait"] is not None]
        by = {}
        for r in rs:
            if r["ev"] in ("acq", "giveup") and r["wait"] is not None:
                by[r["lane"]] = by.get(r["lane"], 0) + r["wait"]
        top = sorted(by.items(), key=lambda kv: -kv[1])[:a.top]
        print(f"{lock:<14} takes {acq:<4} giveups {gu:<3} wait total {fmt(sum(waits)):<7} median {fmt(pct(waits, .5)):<7} "
              f"p90 {fmt(pct(waits, .9)):<7} max {fmt(max(waits) if waits else 0):<7} held {fmt(hold)}"
              + (f" admission waits {len(adm)} total {fmt(sum(adm))}" if adm else ""))
        if top and top[0][1] > 0:
            print("  top waiters: " + ", ".join(f"{lane} {fmt(w)}" for lane, w in top if w > 0))
    return 0


def top(a):
    rows = [r for r in load(parse_since(a.since)) if r["ev"] in ("acq", "giveup") and r["wait"] is not None]
    rows.sort(key=lambda r: -r["wait"])
    if not rows or rows[0]["wait"] <= 0:
        print(f"no lock waits in the last {a.since}")
        return 0
    for r in rows[:a.n]:
        if r["wait"] <= 0:
            break
        print(f"{r['when']}  {r['lock']:<12} {fmt(r['wait']):>7} {r['ev']:<6} {r['lane']:<16} pid {r['pid']:<7} {r['cmd'][:60]}")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = ap.add_subparsers(dest="cmd", required=True)
    s = sp.add_parser("summary")
    s.add_argument("--since", default="24h")
    s.add_argument("--top", type=int, default=5)
    s.set_defaults(f=summary)
    t = sp.add_parser("top")
    t.add_argument("--since", default="2h")
    t.add_argument("-n", type=int, default=5)
    t.set_defaults(f=top)
    a = ap.parse_args()
    return a.f(a)


if __name__ == "__main__":
    sys.exit(main())
