#!/usr/bin/env python3 -I
"""CPU benchmark runner (benchmarks lane, docs/compat/benchmarks.md): Cinebench and Geekbench on vmmate.

  scripts/cpu-bench.py <app-id> [--test NAME] [--stats] [--timeout S] [--trace CHANNELS] [--d3d11 wine|vmmate]
                           [--services MODE] [--out DIR]
  scripts/cpu-bench.py tcc <since-epoch> [<until-epoch>]   # privacy requests in that span
  scripts/cpu-bench.py --selftest

Per run: a fresh environment (VMMATE_WINE_APP, base VMMATE_BASE or win64-ref1-full), the app
installed as the compat suite does (tests/compat/apps.json, hash-pinned), then the benchmark's
test (`bench.tests.<NAME>` of the manifest entry: args, the regex of its score lines, its time
bound) launched by a batch file (C:\\bench\\bench.cmd) with its console output redirected into
C:\\bench\\bench.txt. A test may also name a log file the benchmark writes into C:\\bench (`log`,
a plain file name; Cinebench's g_logFile): its scores count too, and its last line is recorded while
the run goes (the phase a timed-out run was in). Cinebench needs it: in "parentconsole" mode it
reopens stdout on CONOUT$, so its scores reach the console and never the redirected file. A test's
`progress` ({path below C:\\ with `*` allowed in a component, regex with the groups done and total})
names a log of the benchmark's own progress (Cinebench: Redshift's "Block n/60" lines in its log under
%APPDATA%): results.json then carries `progress` and `progress_log`, so a run that hits its bound says
how far it got and at what rate.
While it runs, `status` samples the environment's CPU (% of one core, every process) and memory
(summed phys_footprint) every --sample seconds. --stats sets VMMATE_X86_STATS=1 and
VMMATE_X86_HELPER_PROFILE=<out>/x86 (the emulator's per-process dumps, scripts/x86-coverage.py's
format), so the result carries the interpreter-fallback rate per 1M guest instructions.

Environments have no IP network (the sandbox denies every connect), so nothing is uploaded.
After the run, macOS's privacy log is checked: any non-preflight TCC request in the run's span
(a prompt may have been shown), or a request line that cannot be parsed, makes the run report
`privacy_requests` and exit 3. An unhandled exception in the engine log ends the run as `crash`
(winedbg --auto may wait forever). Benchmarks that look CPU-only may still open Metal (Cinebench
and Geekbench create a Vulkan instance on MoltenVK even on the null display driver, 2026-10-20):
every run takes the host GPU lock (unitrun.GpuLock, re-entrant under with-lock.sh gpu-tests) and
runs only after gpu-health.py. Writes results.json into --out/<app>-<test>-<stamp>/.
Exit status: 0 works, 1 the run failed, 2 GPU blocked or unhealthy, 3 privacy requests.
"""
import argparse
import importlib.util
import json
import os
import re
import stat
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402
import guestio  # noqa: E402

BASE = os.environ.get("VMMATE_BASE", "win64-ref1-full")
# The lane's own guest folder (C:\vmmate is the controller's: staged helpers).
GUEST_DIR = "C:\\bench"
OUTFILE = GUEST_DIR + "\\bench.txt"
BATFILE = GUEST_DIR + "\\bench.cmd"
# Characters cmd.exe interprets inside a batch line, even between quotes for some (%).
CMD_META = re.compile(r'[&|<>^%"\r\n]')
STATUS_FAILURES = 3  # consecutive failed `status` calls that end a run
# a test's `log`: a file name in GUEST_DIR (no path, no leading dot)
LOG_NAME = re.compile(r"[A-Za-z0-9_-][A-Za-z0-9_.-]{0,63}")
# the runner's own files: in GUEST_DIR (bench.*, winedbg's dbg.txt) and in the run's output folder,
# where the log is copied under its name
RESERVED = {"bench.txt", "bench.cmd", "dbg.txt", "results.json", "mcp.err", "backtraces.txt", "x86"}


def check_log_name(log):
    """A test's `log`: a plain file name of its own (checked before the environment is made)."""
    if log is not None and (not LOG_NAME.fullmatch(log) or log.lower() in RESERVED or log.endswith(".")):
        raise ValueError(f"bench log {log!r} is not a plain file name of its own")


def load_coverage():
    spec = importlib.util.spec_from_file_location("x86_coverage", os.path.join(HERE, "x86-coverage.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def tcc_requests(since, until=None):
    """Non-preflight TCC authorisation requests logged by tccd between the two epochs: each may
    have shown a privacy prompt. [] when none; ["log show failed: ..."] when the log is unreadable
    (reported, never read as clean)."""
    fmt = "%Y-%m-%d %H:%M:%S"
    argv = ["log", "show", "--style", "compact", "--start", time.strftime(fmt, time.localtime(since)),
            "--predicate", 'process == "tccd" AND eventMessage CONTAINS "AUTHREQ_CTX"']
    if until:
        argv[4:4] = ["--end", time.strftime(fmt, time.localtime(until + 1))]
    try:
        p = subprocess.run(argv, capture_output=True, text=True, timeout=300)
    except (OSError, subprocess.TimeoutExpired) as e:
        return [f"log show failed: {e}"]
    if p.returncode != 0:
        return [f"log show failed: {p.stderr.strip()[:200]}"]
    return parse_tcc(p.stdout)


def parse_tcc(text):
    """Fail closed: a request line whose service/preflight cannot be read is reported too."""
    out = []
    for line in text.splitlines():
        if "AUTHREQ_CTX" not in line:
            continue
        m = re.search(r"service=(\w+), preflight=(\w+)", line)
        if not m:
            out.append(f"unparsed: {line[:200]}")
        elif m.group(2) != "yes":
            out.append(f"{line[:23]} {m.group(1)} preflight={m.group(2)}")
    return out


# ntdll's unhandled-exception line, and its line for a call to a spec stub (exception.c: "wine:
# Call from %p to unimplemented function %s.%s, aborting"; older engines: "wine: Unimplemented
# function"), which also ends in winedbg --auto.
CRASH = re.compile(r"^wine: (?:Unhandled |Call from \S+ to unimplemented function |Unimplemented function ).*$",
                   re.M)


class CrashWatch:
    """The engine's first 'Unhandled exception' or 'unimplemented function' line of a run, read
    incrementally (the log grows large with VMMATE_X86_STATS)."""

    def __init__(self, run):
        self.path = os.path.expanduser(f"~/.vmmate/runs/{run}/record/engine.log") if run else None
        self.pos, self.tail = 0, ""

    def poll(self):
        if not self.path:
            return None
        try:
            # the controller caps engine.log (logcap.rs): a compaction shortens the file, so
            # read on from the latest lines instead of past its end
            size = os.path.getsize(self.path)
            if size < self.pos:
                self.pos, self.tail = max(0, size - (1 << 20)), ""
            with open(self.path, "rb") as f:
                f.seek(self.pos)
                chunk = f.read()
        except OSError:
            return None
        self.pos += len(chunk)
        text = self.tail + chunk.decode("utf-8", "replace")
        m = CRASH.search(text)
        if m:
            return m.group(0)[:300]
        self.tail = text[-512:]  # a line split across two reads
        return None


def parse_scores(text, pattern):
    """Every score line the test's regex matches: [{name, score}] (`name` group optional)."""
    rows = []
    for m in re.finditer(pattern, text, re.M):
        g = m.groupdict()
        try:
            score = float(g["score"].replace(",", ""))
        except (KeyError, ValueError):
            continue
        rows.append({"name": (g.get("name") or "").strip(), "score": score})
    return rows


def last_line(text):
    """The last non-empty line of a log."""
    lines = [x for x in text.splitlines() if x.strip()]
    return lines[-1].strip() if lines else ""


def cmdline(exe, args):
    """cmd.exe line that runs `exe` attached to cmd's console (a GUI-subsystem benchmark prints
    its scores only to a parent console: Cinebench's documented `start /b /wait "parentconsole"`)
    with stdout and stderr redirected into OUTFILE (Cinebench then reopens its stdout on CONOUT$:
    its test's `log` is what carries the scores). Tokens with a space (or empty) are quoted, the
    rest left bare (Cinebench parses its raw command line's key=value pairs itself); characters
    cmd would interpret are refused (ValueError), not escaped."""
    for a in [exe, *args]:
        if CMD_META.search(a):
            raise ValueError(f"cmd metacharacter in {a!r}")

    def q(a):
        return f'"{a}"' if (" " in a or "\t" in a or not a) else a
    return f'start /b /wait "parentconsole" {" ".join(q(a) for a in [exe, *args])} > {OUTFILE} 2>&1'


class GuestDir(guestio.GuestDir):
    """GUEST_DIR (drive_c\\bench) of an environment, created fresh. Guest code runs while the host
    reads and writes there, and could swap any path component for a link at any time: every access
    goes through scripts/guestio.py (env_dir -> drive_c -> bench walked again with O_NOFOLLOW, the
    file opened relative to the last directory fd), so a link anywhere below the environment root
    fails the access instead of being followed."""

    def __init__(self, env_dir):
        super().__init__(env_dir, ("drive_c", "bench"), create=True)


def read_regular(fd, limit, tail):
    """The text of an open regular file with one link (else ''): its last `limit` bytes with `tail`
    (a UTF-16 file keeps its BOM and 2-byte alignment), else its first. Closes `fd`."""
    with os.fdopen(fd, "rb") as f:
        st = os.fstat(f.fileno())
        # (a hard link to a file elsewhere is not the benchmark's output either)
        if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
            return ""
        bom = b""
        if tail and st.st_size > limit:
            # a UTF-16 log keeps its BOM and its 2-byte alignment (also while it is being
            # written: an odd size)
            head = f.read(2)
            if head in (b"\xff\xfe", b"\xfe\xff"):
                bom = head
            f.seek((st.st_size - limit + 1) & ~1)
        raw = f.read(limit)
        if bom and len(raw) % 2:
            raw = raw[:-1]  # half a UTF-16 unit still being written
        raw = bom + raw
    return decode(raw)


# A test's `progress`: a log the benchmark keeps somewhere under C:\ (a path relative to drive_c, `*`
# allowed within a component, e.g. Redshift's own log under %APPDATA%) and the regex of its progress
# lines (groups `done` and `total`). Components: letters, digits, space, `._-*`, no leading dot.
PROGRESS_PART = re.compile(r"[A-Za-z0-9_* -][A-Za-z0-9_.* -]{0,127}")
# one progress read's bounds (read_guest_glob): directory entries read, matches per `*`, opens, seconds
GLOB_SCAN, GLOB_MATCHES, GLOB_OPENS, GLOB_SECONDS = 4096, 8, 64, 1.0


def check_progress(spec):
    """A test's `progress` entry ({path, regex}) or None; ValueError when it is not one."""
    if spec is None:
        return None
    parts = spec.get("path", "").split("/")
    if not 1 <= len(parts) <= 16 or not all(PROGRESS_PART.fullmatch(p) and p.strip() for p in parts):
        raise ValueError(f"progress path {spec.get('path')!r}: components of letters, digits, space, ._-* only")
    rx = re.compile(spec["regex"])
    if not {"done", "total"} <= set(rx.groupindex):
        raise ValueError("progress regex needs the groups done and total")
    return spec


def read_guest_glob(env_dir, pattern, limit=1 << 20, tail=True):
    """The text of the file `pattern` names below env_dir/drive_c ('' when there is none): each
    component is opened relative to its directory with O_NOFOLLOW (a link anywhere fails the read,
    the guest can swap one in at any time), a `*` component tries its matches in name order and the
    first readable file wins, the file must be a regular file with one link (a FIFO is refused without
    blocking). The guest controls these directories, so one read is bounded: at most GLOB_SCAN entries
    read from directories in all, GLOB_MATCHES matches tried per `*` component, GLOB_OPENS opens and
    GLOB_SECONDS of time; past a bound it gives up ('')."""
    import fnmatch
    import itertools
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    parts = ["drive_c"] + pattern.split("/")
    budget = {"scan": GLOB_SCAN, "opens": GLOB_OPENS, "end": time.monotonic() + GLOB_SECONDS}

    def spent():
        return budget["scan"] <= 0 or budget["opens"] <= 0 or time.monotonic() > budget["end"]

    def matches(fd, part):
        # the first GLOB_MATCHES matches (name order) among the entries read within the budget
        found = []
        try:
            with os.scandir(fd) as it:
                for e in itertools.islice(it, max(0, budget["scan"])):
                    budget["scan"] -= 1
                    if fnmatch.fnmatchcase(e.name, part):
                        found.append(e.name)
                    if time.monotonic() > budget["end"]:
                        break
        except OSError:
            return []
        return sorted(found)[:GLOB_MATCHES]

    def walk(fd, i):
        # fd: an open directory (closed by the caller); returns the text, or None to try the next match
        part, last = parts[i], i == len(parts) - 1
        names = matches(fd, part) if "*" in part else [part]
        for name in names:
            if spent():
                return None
            budget["opens"] -= 1
            try:
                nfd = os.open(name, (os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK) if last else flags, dir_fd=fd)
            except OSError:
                continue
            if last:
                text = read_regular(nfd, limit, tail)
                if text:
                    return text
                continue
            try:
                text = walk(nfd, i + 1)
            finally:
                os.close(nfd)
            if text is not None:
                return text
        return None

    try:
        root = os.open(env_dir, os.O_RDONLY | os.O_DIRECTORY)
    except OSError:
        return ""
    try:
        return walk(root, 0) or ""
    finally:
        os.close(root)


def parse_progress(text, regex):
    """The last progress line's {done, total} (ints), or None."""
    last = None
    for m in re.finditer(regex, text):
        try:
            last = {"done": int(m.group("done")), "total": int(m.group("total"))}
        except (TypeError, ValueError):
            continue
    return last


decode = guestio.decode


WINEDBG = "C:\\windows\\system32\\winedbg.exe"


def winedbg(s, eid, d, script):
    """winedbg inside the environment, its commands from a file in GUEST_DIR: (ok, console text)."""
    d.write("dbg.txt", script.replace("\n", "\r\n").encode())
    # (a timeout kills winedbg; killed between attach and detach, it takes the debuggee with it:
    # Wine's winedbg never sets DebugSetProcessKillOnExit(FALSE). The run tool keeps the last 16 KB.)
    ok, res, _ = s.call("run", env=eid, exe=WINEDBG, args=["--file", GUEST_DIR + "\\dbg.txt"], timeout_ms=600000)
    return ok, res.get("output") or res.get("stdout") or json.dumps(res)[:20000]


def guest_backtraces(s, eid, d, exe):
    """Every thread's backtrace of the benchmark's process (a hang's diagnosis: --backtrace-after)."""
    ok, procs = winedbg(s, eid, d, "info process\nquit\n")
    name = exe.rsplit("\\", 1)[-1].lower()
    pids = [m.group(1) for m in re.finditer(r"\b([0-9a-f]{8})\s+\d+\s+[^'\n]*'([^'\n]*)'", procs, re.I)
            if m.group(2).lower().endswith(name)]
    text = f"== info process\n{procs}\n"
    for pid in pids[:2]:
        _, bt = winedbg(s, eid, d, f"attach 0x{pid}\ninfo thread\nbt all\ndetach\nquit\n")
        text += f"== bt all {pid}\n{bt}\n"
    return text


def note_progress(r, env_dir, progress, t):
    """r["progress"] = the benchmark's own progress ({done, total, t}) and a timeline of its changes
    (`progress_log`): a timed-out run then says how far it got and at what rate."""
    p = parse_progress(read_guest_glob(env_dir, progress["path"], 1 << 20), progress["regex"])
    if p and p != {k: r.get("progress", {}).get(k) for k in ("done", "total")}:
        r["progress"] = dict(p, t=t)
        r.setdefault("progress_log", []).append([t, p["done"], p["total"]])


def run_test(s, app, test, eid, exe, r, args, out):
    log = test.get("log")
    progress = check_progress(test.get("progress"))
    d = GuestDir(r["env_dir"])
    line = cmdline(exe, test["args"])
    r["cmdline"] = line
    # A batch file, not `cmd /c <line>`: the launch's argument quoting (\" for embedded quotes)
    # is not cmd's, so the quoted program path would not survive.
    d.write("bench.cmd", ("@echo off\r\n" + line + "\r\n").encode())
    t0 = time.monotonic()
    ok, lr, _ = s.call("launch", env=eid, exe="C:\\windows\\system32\\cmd.exe", args=["/c", BATFILE],
                       ready_ms=5000, display=app.get("display", "headless"),
                       d3d11=args.d3d11 or app.get("d3d11", "wine"), **({"trace": args.trace} if args.trace else {}))
    if not ok:
        r.update(verdict="fails", stage="launch", reason=json.dumps(lr)[:400])
        return r
    r["run"] = lr.get("run")
    watch = CrashWatch(r["run"])
    limit = args.timeout if args.timeout is not None else test.get("timeout_s", 1800)
    samples, failures = [], 0
    while True:
        ok, st, _ = s.call("status", env=eid, interval_ms=int(args.sample * 1000))
        if not ok:
            failures += 1
            r["status_error"] = json.dumps(st)[:300]
            if failures >= STATUS_FAILURES:
                r["stage"] = "status"
                break
            time.sleep(args.sample)
            continue
        failures = 0
        live = (st.get("status") or [{}])[0]
        u = live.get("usage") or {}
        if u.get("interval_cpu_pct") is not None:
            samples.append({"t": round(time.monotonic() - t0, 1), "cpu_pct": u["interval_cpu_pct"],
                            "footprint_mb": round(u.get("footprint_bytes", 0) / 1e6),
                            "procs": u.get("processes")})
        if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
            break
        crash = watch.poll()
        if crash:
            # An unhandled exception hands the process to winedbg --auto, which can wait
            # forever: record the crash and stop the environment instead of waiting it out.
            r["crash"] = crash
            break
        if args.backtrace_after and not r.get("backtraces") and time.monotonic() - t0 > args.backtrace_after:
            r["backtraces"] = os.path.join(out, "backtraces.txt")
            with open(r["backtraces"], "w") as f:
                f.write(guest_backtraces(s, eid, d, exe))
        if log and len(samples) % 12 == 1:
            last = last_line(d.read(log, 64 << 10, tail=True))
            if last and last != r.get("log_last", {}).get("line"):
                r["log_last"] = {"t": round(time.monotonic() - t0, 1), "line": last[:200]}
        if progress and len(samples) % 6 == 1:
            note_progress(r, d.root, progress, round(time.monotonic() - t0, 1))
        if time.monotonic() - t0 > limit:
            r["timed_out"] = True
            break
    r["run_s"] = round(time.monotonic() - t0, 1)
    if progress:
        note_progress(r, d.root, progress, r["run_s"])
    s.call("stop", env=eid)
    r["crash"] = r.get("crash") or watch.poll()
    text = d.read("bench.txt")
    with open(os.path.join(out, "bench.txt"), "w") as f:
        f.write(text)
    if log:
        logged = d.read(log, tail=True)
        with open(os.path.join(out, log), "w") as f:
            f.write(logged)
        if logged:
            r["log_last"] = {"t": r["run_s"], "line": last_line(logged)[:200]}
        # the console's scores when it has them, else the log's (never both: counted once)
        r["scores"] = parse_scores(text, test["score"]) or parse_scores(logged, test["score"])
        text = text + "\n" + logged
    else:
        r["scores"] = parse_scores(text, test["score"])
    r["output_tail"] = text[-1500:]
    busy = [x for x in samples if x["cpu_pct"] >= 50] or samples
    if busy:
        cpus = sorted(x["cpu_pct"] for x in busy)
        r["cpu_pct_median"] = cpus[len(cpus) // 2]
        r["cpu_pct_max"] = cpus[-1]
        r["footprint_mb_max"] = max(x["footprint_mb"] for x in samples)
    r["samples"] = samples
    bad = r.get("timed_out") or r.get("crash") or r.get("stage") == "status"
    r["verdict"] = "works" if r["scores"] and not bad else "fails"
    if r["verdict"] == "fails":
        r.setdefault("stage", "crash" if r.get("crash") else "timeout" if r.get("timed_out") else "output")
    return r


def one_run(app, test_name, args):
    test = app["bench"]["tests"][test_name]
    check_log_name(test.get("log"))
    check_progress(test.get("progress"))
    stamp = time.strftime("%Y%m%d-%H%M%S")
    out = os.path.join(args.out, f"{app['id']}-{test_name}-{stamp}")
    os.makedirs(out, exist_ok=True)
    if args.stats:
        dump = os.path.join(out, "x86")
        os.makedirs(dump, exist_ok=True)
        os.environ.update({"VMMATE_X86_STATS": "1", "VMMATE_X86_HELPER_PROFILE": dump})
    else:
        for k in ("VMMATE_X86_STATS", "VMMATE_X86_HELPER_PROFILE"):
            os.environ.pop(k, None)
    since = time.time()
    res = {"app": app["id"], "test": test_name, "base": BASE, "engine": os.environ.get("VMMATE_WINE_APP"),
           "load_start": os.getloadavg()[0], "started": time.strftime("%Y-%m-%d %H:%M:%S")}
    try:
        s = compat.Session("openwine", os.path.join(out, "mcp.err"))
        try:
            res.update(compat.run_app(s, app, BASE, out,
                                      gui=lambda s, a, eid, exe, r, o: run_test(s, a, test, eid, exe, r, args, out)))
        finally:
            s.close()
        if args.stats:
            forms, _flags, insns, steps, procs = load_coverage().parse_dumps(os.path.join(out, "x86"))
            interp = sum(v["count"] for v in forms.values())
            res["x86"] = {"processes": len(procs), "executed_insns": insns, "interp_total": interp,
                          "interp_steps": steps,
                          "fallbacks_per_m": round((interp + steps) * 1e6 / insns, 3) if insns else None,
                          "top_forms": sorted(((k, v["count"]) for k, v in forms.items()), key=lambda x: -x[1])[:12]}
    except Exception as e:  # noqa: BLE001 - recorded; the privacy check below still runs
        res.update(verdict="fails", stage="runner", reason=f"{type(e).__name__}: {e}"[:400])
    finally:
        res["load_end"] = os.getloadavg()[0]
        res["privacy_requests"] = tcc_requests(since, time.time())
        with open(os.path.join(out, "results.json"), "w") as f:
            json.dump(res, f, indent=1)
    return out, res


def selftest():
    import tempfile
    text = ("Running Single CPU Render Test...\nCB 112.45 (0.00)\nRunning Multiple CPU Render Test...\n"
            "CB 1,032.10 (0.00)\n")
    assert [x["score"] for x in parse_scores(text, r"^CB (?P<score>[0-9.,]+)")] == [112.45, 1032.10]
    gb = "  Single-Core Score             2104\n  Multi-Core Score              8000\n"
    rows = parse_scores(gb, r"^\s*(?P<name>Single-Core|Multi-Core) Score\s+(?P<score>\d+)")
    assert rows == [{"name": "Single-Core", "score": 2104.0}, {"name": "Multi-Core", "score": 8000.0}], rows
    log = ("2026-10-20 16:51:07.268 Df tccd[675:f3bc87] [com.apple.TCC:access] AUTHREQ_CTX: msgID=1, "
           "function=<private>, service=kTCCServiceMicrophone, preflight=yes, query=1\n"
           "2026-10-20 16:52:00.000 Df tccd[675:f3bc87] [com.apple.TCC:access] AUTHREQ_CTX: msgID=2, "
           "function=<private>, service=kTCCServiceMicrophone, preflight=no, query=1\n")
    got = parse_tcc(log)
    assert got == ["2026-10-20 16:52:00.000 kTCCServiceMicrophone preflight=no"], got
    got = parse_tcc("2026-10-20 16:53:00.000 Df tccd[1] AUTHREQ_CTX: msgID=3, svc=kTCCServiceCamera\n")
    assert len(got) == 1 and got[0].startswith("unparsed: "), got
    with tempfile.TemporaryDirectory() as tmp:
        env = os.path.join(tmp, "env")
        os.makedirs(env)
        g = GuestDir(env)
        d = g.path
        # a log's tail and last line (Cinebench's g_logFile)
        g.write("bench.log", ("x" * 100 + "\nBEFORERENDERING 1.000\nCB 2335.82 (0.00)\n\n").encode())
        assert g.read("bench.log", 20, tail=True).endswith("CB 2335.82 (0.00)\n\n")
        for enc in ("utf-16", "utf-16-be"):
            text = "x" * 101 + "\nCB 9.5 (0.00)\n"
            data = text.encode("utf-16") if enc == "utf-16" else b"\xfe\xff" + text.encode("utf-16-be")
            for extra in (b"", b"\x00"):  # an odd size: a log caught mid-write
                g.write("wide.log", data + extra)
                got = g.read("wide.log", 31, tail=True)
                assert "CB 9.5 (0.00)" in got and last_line(got) == "CB 9.5 (0.00)", (enc, extra, got)
        for bad in ("bench.txt", "BENCH.CMD", "dbg.txt", "results.json", "x86", "a.", "../x"):
            try:
                check_log_name(bad)
            except ValueError:
                continue
            raise AssertionError(f"{bad} accepted")
        check_log_name("bench.log")
        check_log_name(None)
        assert last_line(g.read("bench.log")) == "CB 2335.82 (0.00)"
        assert [x["score"] for x in parse_scores(g.read("bench.log"), r"^CB (?P<score>[0-9.,]+)")] == [2335.82]
        assert LOG_NAME.fullmatch("bench.log") and not any(
            LOG_NAME.fullmatch(n) for n in ("../x", "a/b", ".hidden", "a\\b", ""))
        g.write("bench.txt", "CB 1.5\r\n".encode("utf-16"))
        assert g.read("bench.txt").strip() == "CB 1.5"
        outside = os.path.join(tmp, "secret")
        open(outside, "w").write("host file")
        link = os.path.join(d, "bench.txt")
        os.unlink(link)
        os.symlink(outside, link)
        assert g.read("bench.txt") == "", "a link is never followed"
        hard = os.path.join(d, "hard.txt")
        os.link(outside, hard)
        assert g.read("hard.txt") == "", "a hard link is never read"
        os.unlink(hard)
        fifo = os.path.join(d, "fifo.txt")
        os.mkfifo(fifo)
        assert g.read("fifo.txt") == "", "a FIFO is refused without blocking the open"
        os.unlink(fifo)
        g.write("bench.txt", b"x")  # replaces the link, leaves its target alone
        assert open(outside).read() == "host file" and not os.path.islink(link)
        # the folder (or drive_c) swapped for a link after the start: every access refuses it
        other = os.path.join(tmp, "other")
        os.makedirs(other)
        open(os.path.join(other, "bench.txt"), "w").write("CB 99")
        open(os.path.join(other, "dbg.txt"), "w").write("host dbg")
        os.rename(d, d + ".old")
        os.symlink(other, d)
        assert g.read("bench.txt") == "", "a linked guest folder is never read"
        try:
            g.write("dbg.txt", b"attach")
            raise AssertionError("a write through a linked guest folder was accepted")
        except RuntimeError:
            pass
        assert open(os.path.join(other, "dbg.txt")).read() == "host dbg"
        os.unlink(d)
        os.rename(d + ".old", d)
        drive_c = os.path.join(env, "drive_c")
        os.rename(drive_c, drive_c + ".old")
        os.symlink(drive_c + ".old", drive_c)
        assert g.read("bench.txt") == "", "a linked drive_c is never followed"
        try:
            GuestDir(env)
            raise AssertionError("a guest folder linked outside the environment was accepted")
        except RuntimeError:
            pass
        env2 = os.path.join(tmp, "env2")
        os.makedirs(env2)
        target = os.path.join(tmp, "target")
        os.makedirs(target)
        os.symlink(target, os.path.join(env2, "drive_c"))
        try:
            GuestDir(env2)
            raise AssertionError("a linked drive_c was accepted at the start")
        except RuntimeError:
            pass
        assert os.listdir(target) == [], "nothing is created through a link"
        # a test's progress log, found by a pattern below drive_c (Redshift's log under %APPDATA%)
        spec = {"path": "users/*/AppData/Roaming/Maxon/cinebench-arm64_*/Redshift/Log/Log.Latest.0/log.html",
                "regex": r"Block (?P<done>\d+)/(?P<total>\d+) "}
        assert check_progress(spec) is spec and check_progress(None) is None
        for bad in ({"path": "../x", "regex": spec["regex"]}, {"path": "a//b", "regex": spec["regex"]},
                    {"path": "/etc/x", "regex": spec["regex"]}, {"path": "a/.x", "regex": spec["regex"]},
                    {"path": "*/..", "regex": spec["regex"]}, {"path": "a\\b", "regex": spec["regex"]},
                    {"path": "a/*", "regex": r"Block (\d+)"}):
            try:
                check_progress(bad)
            except ValueError:
                continue
            raise AssertionError(f"{bad} accepted")
        env3 = os.path.join(tmp, "env3")
        rs = os.path.join(env3, "drive_c/users/vmmate/AppData/Roaming/Maxon/cinebench-arm64_F35/Redshift/Log/Log.Latest.0")
        os.makedirs(rs)
        # another user's folder sorts first and has no log: the match after it is tried (a real run's users/Public)
        os.makedirs(os.path.join(env3, "drive_c/users/Public/AppData/Roaming/Maxon"))
        assert read_guest_glob(env3, spec["path"]) == ""
        html = ("<p>12:15:15 Rendering blocks... (resolution: 1280x720)</p>\n"
                "<p>12:15:49 Block 1/60 (4,2) rendered by device 0 in 33722ms</p>\n"
                "<p>12:16:16 Block 2/60 (5,2) rendered by device 0 in 27427ms</p>\n")
        open(os.path.join(rs, "log.html"), "w").write(html)
        got = read_guest_glob(env3, spec["path"])
        assert parse_progress(got, spec["regex"]) == {"done": 2, "total": 60}, got
        assert parse_progress("nothing yet", spec["regex"]) is None
        r = {}
        note_progress(r, env3, spec, 30.0)
        note_progress(r, env3, spec, 60.0)  # unchanged: no new timeline entry
        assert r["progress"] == {"done": 2, "total": 60, "t": 30.0} and r["progress_log"] == [[30.0, 2, 60]], r
        # a link in any component (the guest can swap one in) and a FIFO are never followed or opened
        os.rename(os.path.join(rs, "log.html"), os.path.join(tmp, "host.html"))
        os.symlink(os.path.join(tmp, "host.html"), os.path.join(rs, "log.html"))
        assert read_guest_glob(env3, spec["path"]) == "", "a linked file is never read"
        os.unlink(os.path.join(rs, "log.html"))
        os.mkfifo(os.path.join(rs, "log.html"))
        assert read_guest_glob(env3, spec["path"]) == "", "a FIFO is refused without blocking"
        os.unlink(os.path.join(rs, "log.html"))
        maxon = os.path.join(env3, "drive_c/users/vmmate/AppData/Roaming/Maxon")
        os.rename(os.path.join(maxon, "cinebench-arm64_F35"), os.path.join(tmp, "elsewhere"))
        open(os.path.join(tmp, "elsewhere/Redshift/Log/Log.Latest.0/log.html"), "w").write(html)
        os.symlink(os.path.join(tmp, "elsewhere"), os.path.join(maxon, "cinebench-arm64_F35"))
        assert read_guest_glob(env3, spec["path"]) == "", "a linked directory matched by * is never followed"
        os.unlink(os.path.join(maxon, "cinebench-arm64_F35"))
        os.rename(os.path.join(tmp, "elsewhere"), os.path.join(maxon, "cinebench-arm64_F35"))
        assert parse_progress(read_guest_glob(env3, spec["path"]), spec["regex"]) == {"done": 2, "total": 60}
        # a guest folder with more entries than one read may scan: it gives up within its bounds
        users = os.path.join(env3, "drive_c/users")
        for n in range(GLOB_SCAN + 10):
            os.mkdir(os.path.join(users, f"a{n:05d}"))
        t = time.monotonic()
        assert read_guest_glob(env3, spec["path"]) == "", "past the scan bound the read gives up"
        assert time.monotonic() - t < GLOB_SECONDS + 1.0
        # matches past GLOB_MATCHES per `*` are not tried (names sort before "vmmate")
        for n in range(GLOB_SCAN + 10):
            os.rmdir(os.path.join(users, f"a{n:05d}"))
        for n in range(GLOB_MATCHES):
            os.makedirs(os.path.join(users, f"b{n}", "AppData"))
        assert read_guest_glob(env3, spec["path"]) == "", "only the first matches of a * are tried"
        for n in range(GLOB_MATCHES):
            os.rmdir(os.path.join(users, f"b{n}", "AppData"))
            os.rmdir(os.path.join(users, f"b{n}"))
        assert read_guest_glob(env3, spec["path"]) != ""
        run = os.path.join(tmp, "engine.log")
        w = CrashWatch(None)
        w.path = run
        open(run, "w").write("msync: up and running.\nwine: Unhan")
        assert w.poll() is None
        open(run, "a").write("dled illegal instruction at address 0000000140013AD1 (thread 0068), starting debugger...\n")
        assert (w.poll() or "").endswith("starting debugger..."), "a line split across reads"
        stub = os.path.join(tmp, "engine-stub.log")
        w = CrashWatch(None)
        w.path = stub
        open(stub, "w").write("fixme:d3d12:D3D12EnableExperimentalFeatures stub!\n"
                              "trace: unimplemented function names in other lines are not a crash\n")
        assert w.poll() is None
        open(stub, "a").write("wine: Call from 00006FFFFFF0A1B4 to unimplemented function "
                              "d3d12.dll.D3D12GetInterface, aborting\n")
        assert (w.poll() or "").endswith("d3d12.dll.D3D12GetInterface, aborting"), "an unimplemented function"
        open(stub, "a").write("wine: Unimplemented function d3d12.dll.Foo called at address 0x1\n")
        assert (w.poll() or "").startswith("wine: Unimplemented function d3d12.dll.Foo"), "the older form"
    assert CrashWatch(None).poll() is None
    assert decode("CB 2\n".encode("utf-16-le")) == "CB 2\n"
    line = cmdline("C:\\apps\\cb\\Cinebench.exe", ["g_cinebenchCpuXTest=true", "a b"])
    assert line == ('start /b /wait "parentconsole" C:\\apps\\cb\\Cinebench.exe g_cinebenchCpuXTest=true "a b"'
                    f" > {OUTFILE} 2>&1"), line
    for bad in ("a&b", "100%", 'x"y', "a|b", "a^b"):
        try:
            cmdline("C:\\x.exe", [bad])
            raise AssertionError(f"{bad!r} accepted")
        except ValueError:
            pass
    print("cpu-bench selftest ok")
    return 0


def main():
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    if sys.argv[1:2] == ["tcc"]:
        if len(sys.argv) not in (3, 4):
            sys.exit("usage: cpu-bench.py tcc <since-epoch> [<until-epoch>]")
        reqs = tcc_requests(float(sys.argv[2]), float(sys.argv[3]) if len(sys.argv) > 3 else None)
        print("\n".join(reqs) or "no privacy requests")
        return 3 if reqs else 0
    ap = argparse.ArgumentParser()
    ap.add_argument("app")
    ap.add_argument("--test", default=None)
    ap.add_argument("--stats", action="store_true")
    ap.add_argument("--timeout", type=float, default=None, help="seconds; overrides the test's timeout_s")
    ap.add_argument("--sample", type=float, default=5)
    ap.add_argument("--d3d11", choices=("wine", "vmmate"), default=None,
                    help="Direct3D 11 implementation for the run (default: the manifest entry's)")
    ap.add_argument("--backtrace-after", type=float, default=None,
                    help="seconds: then winedbg writes every thread's backtrace of the benchmark (hangs; "
                         "the sampling loop waits meanwhile, the output is the run tool's last 16 KB, and a "
                         "winedbg stopped by its 10 min bound between attach and detach ends the benchmark)")
    ap.add_argument("--services", default=None, help="the environment's services (env_create `services`, e.g. wine)")
    ap.add_argument("--trace", default=None,
                    help="Wine debug channels for the benchmark's run (the controller's launch `trace`, e.g. +seh,+loaddll)")
    ap.add_argument("--out", default=os.path.expanduser("~/.vmmate/compat/cpu-bench"))
    args = ap.parse_args()
    if args.stats:
        # the controller grants no profile directory inside a vmmate home (policy.rs profile_dir_ok):
        # the emulator would write nothing there
        real = os.path.realpath(args.out)
        home = os.path.realpath(os.path.expanduser("~/.vmmate"))
        if real == home or real.startswith(home + os.sep):
            sys.exit("--stats needs --out outside ~/.vmmate (the profile directory is refused there)")
    if args.services:
        compat.SERVICES = args.services
    apps = {a["id"]: a for a in json.load(open(compat.MANIFEST))["apps"]}
    app = apps[args.app]
    test = args.test or next(iter(app["bench"]["tests"]))
    import unitrun
    blocked = unitrun.gpu_blocked()
    if blocked:
        print(f"GPU work blocked: {blocked}")
        return 2
    with unitrun.GpuLock() as lk:
        os.environ.update(lk.env())
        if unitrun.gpu_health_rc() != 0:
            print("gpu-health.py: GPU not healthy, nothing started")
            return 2
        out, r = one_run(app, test, args)
    print(out)
    print(json.dumps({k: r.get(k) for k in ("verdict", "stage", "reason", "scores", "run_s", "cpu_pct_median",
                                            "footprint_mb_max", "x86", "privacy_requests")}, indent=1)[:3000])
    if r.get("privacy_requests"):
        return 3
    return 0 if r.get("verdict") == "works" else 1


if __name__ == "__main__":
    import unitrun
    try:
        sys.exit(main())
    except unitrun.LockBusy:
        print("cpu-bench: gpu-tests lock busy (LK_MAX_WAIT / LK_DEADLINE): nothing ran", file=sys.stderr)
        sys.exit(75)
