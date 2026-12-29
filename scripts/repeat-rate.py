#!/usr/bin/env python3 -I
"""repeat-rate: success rate and time over N runs of one command (docs/release/rc1-bench-plan.md: the agent recipe is
judged over 10 runs, not 1). Runs the command N times one after another, each in its own fresh process with a time
limit, and prints one RATE line: ok runs / N with the Wilson 95 % interval, and the median and p90 wall time of the ok
runs. A run is ok when it exits 0 and, with --ok-regex, its output matches. Python 3.9, standard library only.

  repeat-rate.py --n 10 --out DIR [--label L] [--timeout 1800] [--ok-regex RX] [--gap 20] -- CMD [ARG ...]
  repeat-rate.py report DIR          the RATE line again from DIR/runs.jsonl (resumable: a rerun skips done runs)
  repeat-rate.py --selftest
Output: DIR/run-NN.log (stdout and stderr), DIR/runs.jsonl (one line per run), the RATE line on stdout.
"""
import json
import math
import os
import re
import signal
import statistics
import subprocess
import sys
import time


def wilson(k, n, z=1.96):
    """(lo, hi) of the Wilson score interval for k successes in n trials."""
    if not n:
        return (0.0, 1.0)
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def p90(xs):
    s = sorted(xs)
    return s[min(len(s) - 1, math.ceil(0.9 * len(s)) - 1)] if s else None


def rate_line(runs, label=""):
    k, n = sum(1 for r in runs if r["ok"]), len(runs)
    lo, hi = wilson(k, n)
    t = [r["seconds"] for r in runs if r["ok"]]
    why = {}
    for r in runs:
        if not r["ok"]:
            why[r["why"]] = why.get(r["why"], 0) + 1
    return ("RATE %s: %d/%d ok (%.0f %%, Wilson 95 %% %.0f-%.0f %%), time of ok runs median %s s p90 %s s%s" % (
        label, k, n, 100.0 * k / n if n else 0, lo * 100, hi * 100,
        round(statistics.median(t), 1) if t else "-", round(p90(t), 1) if t else "-",
        ("; failures: " + ", ".join("%s x%d" % kv for kv in sorted(why.items()))) if why else ""))


def read_runs(d):
    p = os.path.join(d, "runs.jsonl")
    return [json.loads(x) for x in open(p) if x.strip()] if os.path.isfile(p) else []


def run_one(cmd, f, timeout):
    """Exit code of cmd, run in its own session (process group); on the time limit, or if we are interrupted, the
    whole group is stopped (SIGTERM, then SIGKILL after 10 s), so no child of a timed-out run lives on."""
    p = subprocess.Popen(cmd, stdout=f, stderr=subprocess.STDOUT, start_new_session=True)
    try:
        return p.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        return "timeout"
    finally:
        for sig, grace in ((signal.SIGTERM, 10), (signal.SIGKILL, 5)):
            try:
                os.killpg(p.pid, sig)
            except (ProcessLookupError, PermissionError):
                break
            try:
                p.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                pass
            time.sleep(0.2)


def run(n, out, cmd, label, timeout, ok_rx, gap):
    os.makedirs(out, exist_ok=True)
    done = read_runs(out)
    with open(os.path.join(out, "runs.jsonl"), "a") as jl:
        for i in range(len(done) + 1, n + 1):
            log = os.path.join(out, "run-%02d.log" % i)
            t0 = time.monotonic()
            with open(log, "w") as f:
                rc = run_one(cmd, f, timeout)
            secs = round(time.monotonic() - t0, 1)
            text = open(log, errors="replace").read()
            if rc == 75:  # paused (lock, quiet window): not a result; the next call resumes here
                print("repeat-rate: run %d paused (exit 75)" % i, file=sys.stderr)
                return 75
            ok = rc == 0 and (ok_rx is None or re.search(ok_rx, text) is not None)
            why = "" if ok else ("exit %s" % rc if rc != 0 else "no match for --ok-regex")
            r = {"run": i, "rc": rc, "ok": ok, "why": why, "seconds": secs, "stamp": time.strftime("%F %T")}
            jl.write(json.dumps(r) + "\n")
            jl.flush()
            done.append(r)
            print("repeat-rate: run %d/%d %s in %s s" % (i, n, "ok" if ok else why, secs), file=sys.stderr, flush=True)
            if i < n:
                time.sleep(gap)
    print(rate_line(done, label))
    return 0


def selftest():
    lo, hi = wilson(10, 10)
    assert round(lo, 3) == 0.722 and hi == 1.0, (lo, hi)
    lo, hi = wilson(7, 10)
    assert 0.39 < lo < 0.40 and 0.89 < hi < 0.90, (lo, hi)
    runs = [{"ok": True, "seconds": s, "why": ""} for s in (10, 20, 30, 40, 50, 60, 70, 80, 90)] + \
           [{"ok": False, "seconds": 5, "why": "exit 1"}]
    line = rate_line(runs, "t")
    assert line.startswith("RATE t: 9/10 ok (90 %") and "median 50 s p90 90 s" in line and "exit 1 x1" in line, line
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        rc = run(3, d, [sys.executable, "-c", "import sys; print('VERDICT ok'); sys.exit(0)"], "s", 30, "VERDICT ok", 0)
        assert rc == 0 and len(read_runs(d)) == 3 and all(r["ok"] for r in read_runs(d))
        assert run(4, d, [sys.executable, "-c", "import sys; sys.exit(1)"], "s", 30, None, 0) == 0
        assert [r["ok"] for r in read_runs(d)] == [True, True, True, False]
    with tempfile.TemporaryDirectory() as d:
        pf = os.path.join(d, "child.pid")
        sh = "sleep 60 & echo $! > '%s'; wait" % pf
        assert run(1, os.path.join(d, "o"), ["/bin/sh", "-c", sh], "s", 1, None, 0) == 0
        r = read_runs(os.path.join(d, "o"))[0]
        assert r["rc"] == "timeout" and not r["ok"] and r["seconds"] < 20, r
        child = int(open(pf).read())
        for _ in range(50):
            try:
                os.kill(child, 0)
            except ProcessLookupError:
                break
            time.sleep(0.1)
        else:
            raise AssertionError("child %d of a timed-out run still alive" % child)
    print("repeat-rate selftest ok")
    return 0


def main(argv):
    if argv[:1] == ["--selftest"]:
        return selftest()
    if argv[:1] == ["report"] and len(argv) == 2:
        print(rate_line(read_runs(argv[1]), os.path.basename(argv[1].rstrip("/"))))
        return 0
    if "--" not in argv:
        print(__doc__)
        return 2
    i = argv.index("--")
    opts, cmd = argv[:i], argv[i + 1:]
    o = {"--n": "10", "--out": None, "--label": "", "--timeout": "1800", "--ok-regex": None, "--gap": "20"}
    while opts:
        if opts[0] not in o or len(opts) < 2:
            print(__doc__)
            return 2
        o[opts[0]], opts = opts[1], opts[2:]
    if not o["--out"] or not cmd:
        print(__doc__)
        return 2
    return run(int(o["--n"]), o["--out"], cmd, o["--label"], float(o["--timeout"]), o["--ok-regex"], float(o["--gap"]))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
