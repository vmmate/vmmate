#!/usr/bin/env python3 -I
"""Copy, read and triage macOS crash reports ("... quit unexpectedly") of our processes.

ReportCrash writes one `.ips` per crashed process to ~/Library/Logs/DiagnosticReports (older ones
move to its Retired/ subfolder). That folder is readable without a privacy prompt; nothing here
reads any other part of ~/Library, and the host's reports are only ever copied, never moved or
deleted. An `.ips` is two JSON documents: a one-line header (`name`, `bug_type`, `incident_id`,
`timestamp`) and the body (`procName`, `pid`, `captureTime`, `exception`, `threads`,
`usedImages`, ...). bug_type 309 is a crash; other types (hangs, diagnostics) are ignored.

Ours: wine, wine64, wineserver, wine(64)-preloader, vmmate*, envhost*, xtajit*, the
status-bar app, the gpu host, our bundle ids (*vmmate*), and the repo's Rust test
binaries (`<test>-<16 hex>` where <test> is a tests/, examples/, benches/, src/bin/ target or a
crate's lib name) plus `gtimeout` (the harnesses' timeout wrapper).

  collect [--since T] [--until T] [--pid N]... [--json] [--src DIR] [--dest DIR]
      copy new reports of ours into <dest>/<YYYY-MM-DD>/<name>-<incident>.ips (dedupe by incident
      id; default dest ~/.vmmate/crash/mac) and print one summary per report in the window
      (copied now or before; `new` says which).
  list [--since T] [--until T] [--pid N]... [--json]      summaries of the collected store
  symbolicate <incident|path> [--all-threads] [--json]   resolve frames in our binaries
  triage [--since T] [--markdown]                         group by signature with counts
  --selftest                                              parser unit tests (check.sh)

T: epoch seconds, ISO time ("2026-10-30T09:40", "2026-10-30 09:40:22 +0100") or relative ("90m",
"6h", "2d"). The harnesses pass their run's start (`--since <epoch>`): ReportCrash writes a report
some seconds after the crash, so `collect --wait 10` polls up to 10 s for late reports.
"""
import datetime as dt
import glob
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HOME = os.path.expanduser("~")
REPORTS = os.path.join(HOME, "Library", "Logs", "DiagnosticReports")
SYS_REPORTS = "/Library/Logs/DiagnosticReports"
STORE = os.path.join(HOME, ".vmmate", "crash", "mac")
RUNS = os.path.join(HOME, ".vmmate", "runs")
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPORT_CAP = 16 * 1024 * 1024
HASHED = re.compile(r"^(?P<base>.+)-(?P<hash>[0-9a-f]{16})$")
OUR_EXACT = {"wine", "wine64", "wineserver", "wine-preloader", "wine64-preloader", "gtimeout",
             "statusbar", "ctxfuzz", "jitdump"}
OUR_PREFIX = ("vmmate", "envhost", "xtajit")
OUR_BUNDLE = re.compile(r"vmmate", re.I)
# frames that say "it aborted" but not where: skipped when building a signature
NOISE = re.compile(r"^(__pthread_kill|pthread_kill|abort|__abort|raise|__assert_rtn|_os_crash.*|"
                   r"__abort_with_payload|abort_with_payload.*|__rust_start_panic|rust_panic|"
                   r"__rustc::rust_panic|panic_abort::.*|std::sys::.*abort.*|std::process::abort|"
                   r"core::panicking::.*|std::panicking::.*|std::rt::lang_start.*|"
                   r"__rust_begin_short_backtrace|_?start|thread_start|_pthread_start)$")


# ---------------------------------------------------------------------------------------------
# time

def parse_time(s):
    """Epoch seconds from epoch / ISO / relative (`90m`, `6h`, `2d`, `30s`)."""
    if s is None:
        return None
    s = str(s).strip()
    m = re.fullmatch(r"(\d+(?:\.\d+)?)([smhd])", s)
    if m:
        mult = {"s": 1, "m": 60, "h": 3600, "d": 86400}[m.group(2)]
        return time.time() - float(m.group(1)) * mult
    if re.fullmatch(r"\d+(\.\d+)?", s):
        v = float(s)
        return v / 1000.0 if v > 1e12 else v  # milliseconds accepted too
    return ips_time(s)


def ips_time(s):
    """`2026-10-27 10:00:35.1132 +0100` (ips) or ISO; naive times are local."""
    if not s:
        return None
    t = s.strip().replace("T", " ")
    m = re.fullmatch(r"(\d{4}-\d\d-\d\d \d\d:\d\d(?::\d\d)?)(\.\d+)?\s*([+-]\d\d:?\d\d|Z)?", t)
    if not m:
        return None
    base = m.group(1)
    fmt = "%Y-%m-%d %H:%M:%S" if base.count(":") == 2 else "%Y-%m-%d %H:%M"
    d = dt.datetime.strptime(base, fmt)
    frac = float(m.group(2)) if m.group(2) else 0.0
    tz = m.group(3)
    if tz:
        if tz == "Z":
            off = 0
        else:
            tz = tz.replace(":", "")
            off = (int(tz[1:3]) * 60 + int(tz[3:5])) * (1 if tz[0] == "+" else -1)
        d = d.replace(tzinfo=dt.timezone(dt.timedelta(minutes=off)))
        return d.timestamp() + frac
    return time.mktime(d.timetuple()) + frac


# ---------------------------------------------------------------------------------------------
# parsing

def parse_ips(text):
    """(header, body) of an .ips: a one-line JSON header, then the JSON body. Raises ValueError."""
    nl = text.find("\n")
    if nl < 0:
        raise ValueError("no header line")
    header = json.loads(text[:nl])
    rest = text[nl + 1:].strip()
    body = json.loads(rest) if rest.startswith("{") else {}
    if not isinstance(header, dict) or not isinstance(body, dict):
        raise ValueError("not JSON objects")
    return header, body


def repo_targets(repo=REPO):
    """Names of the repo's Rust targets (test binaries are `<name>-<16 hex>`)."""
    names = set()
    for pat in ("crates/*/tests/*.rs", "crates/*/tests/*/main.rs", "crates/*/examples/*.rs",
                "crates/*/benches/*.rs", "crates/*/src/bin/*.rs"):
        for p in glob.glob(os.path.join(repo, pat)):
            stem = os.path.splitext(os.path.basename(p))[0]
            names.add(os.path.basename(os.path.dirname(p)) if stem == "main" else stem)
    for p in glob.glob(os.path.join(repo, "crates/*/Cargo.toml")):
        names.add(os.path.basename(os.path.dirname(p)).replace("-", "_"))
        try:
            for m in re.finditer(r'^name\s*=\s*"([^"]+)"', open(p).read(), re.M):
                names.add(m.group(1).replace("-", "_"))
        except OSError:
            pass
    return names


def base_name(name):
    m = HASHED.match(name or "")
    return (m.group("base"), True) if m else (name or "", False)


def is_ours(header, body, targets):
    name = body.get("procName") or header.get("name") or header.get("app_name") or ""
    base, hashed = base_name(name)
    bundle = header.get("bundleID") or (body.get("bundleInfo") or {}).get("CFBundleIdentifier") or ""
    if base in OUR_EXACT or base.lower().startswith(OUR_PREFIX):
        return True
    if bundle and OUR_BUNDLE.search(bundle):
        return True
    # generic target names (bench, archive, device, ...): the hashed test-binary name, or a
    # binary that lives in a repo/worktree target/ directory
    if base in targets and (hashed or in_target_dir(body.get("procPath") or "")):
        return True
    return False


def in_target_dir(path):
    main = os.path.join(HOME, "Projects", "vmmate")
    roots = [os.path.join(REPO, "target"), os.path.join(main, "target")]
    if os.environ.get("CARGO_TARGET_DIR"):
        roots.append(os.environ["CARGO_TARGET_DIR"])
    if any(path.startswith(r + os.sep) for r in roots):
        return True
    wt = os.path.join(main, ".claude", "worktrees") + os.sep
    return path.startswith(wt) and "/target/" in path


def frame_text(fr, images, source=True):
    img = images[fr["imageIndex"]] if isinstance(fr.get("imageIndex"), int) and \
        0 <= fr["imageIndex"] < len(images) else {}
    iname = img.get("name") or (img.get("path") or "").rsplit("/", 1)[-1]
    if not iname:  # JIT code, a wild or null pc: no image at all
        return f"<no image>@{hex(img.get('base', 0) + fr.get('imageOffset', 0))}" if img else \
            f"<no image>+{hex(fr.get('imageOffset', 0))}"
    sym = frame_symbol(fr)
    if sym:
        s = sym
        if source and fr.get("sourceFile"):
            s += f" ({fr['sourceFile']}:{fr.get('sourceLine', '?')})"
        return f"{s} [{iname}]"
    return f"{iname}+{hex(fr.get('imageOffset', 0))}"


_DEMANGLED = {}


def demangle_all(symbols):
    """Rust (v0 `_R`, legacy `_ZN`) and C++ names demangled in one llvm-cxxfilt call, cached;
    `::h<16 hex>` hashes dropped. Without the tool the names stay mangled."""
    todo = sorted({x for x in symbols if x and x.startswith(("_R", "_ZN", "__ZN", "_Z")) and x not in _DEMANGLED})
    if todo:
        out = []
        for tool in (["xcrun", "llvm-cxxfilt"], ["/opt/homebrew/opt/llvm/bin/llvm-cxxfilt"], ["c++filt"]):
            try:
                res = subprocess.run(tool, input="\n".join(todo) + "\n", capture_output=True,
                                     text=True, timeout=60)
            except (OSError, subprocess.TimeoutExpired):
                continue
            out = res.stdout.splitlines()
            if res.returncode == 0 and len(out) == len(todo):
                break
            out = []
        for m, d in zip(todo, out or todo):
            _DEMANGLED[m] = re.sub(r"::h[0-9a-f]{16}$", "", d.strip())
    return _DEMANGLED


def frame_symbol(fr):
    sym = fr.get("symbolicated") or fr.get("symbol")
    return _DEMANGLED.get(sym, sym) if sym else sym


def demangle_body(body):
    syms = [f.get("symbolicated") or f.get("symbol") for f in crash_frames(body)]
    demangle_all(syms)


def faulting_thread(body):
    threads = body.get("threads") or []
    ft = body.get("faultingThread")
    if isinstance(ft, int) and 0 <= ft < len(threads):
        return ft, threads[ft]
    for i, t in enumerate(threads):
        if t.get("triggered"):
            return i, t
    return None, {}


def crash_frames(body):
    """The frames to blame: lastExceptionBacktrace when present (an abort's origin), else the
    faulting thread's."""
    leb = body.get("lastExceptionBacktrace")
    if leb:
        return leb
    return faulting_thread(body)[1].get("frames") or []


def signature_frames(body, n=3):
    images = body.get("usedImages") or []
    out = []
    for fr in crash_frames(body):
        sym = frame_symbol(fr)
        if sym and NOISE.match(sym):
            continue
        t = frame_text(fr, images, source=False)
        if t.startswith("<no image>"):
            t = "<no image>"  # one signature for every wild pc (JIT, null, smashed lr)
            if out and out[-1] == t:
                continue
        out.append(t)
        if len(out) == n:
            break
    return out


def our_images(body):
    """(name, uuid, base) of the images that are not the OS's (no shared-cache/system path)."""
    out = []
    for img in body.get("usedImages") or []:
        path = img.get("path") or ""
        if not img.get("uuid") or path.startswith(("/System/", "/usr/lib/", "/usr/libexec/")):
            continue
        if img.get("source") in ("S", "A") or not path or img["uuid"].strip("0-") == "":
            continue  # shared cache, absolute (no file) or unknown
        out.append({"name": img.get("name") or path.rsplit("/", 1)[-1], "uuid": img["uuid"],
                    "base": img.get("base"), "path": path, "arch": img.get("arch", "arm64")})
    return out


def summarize(header, body, path=None):
    """One record per report (dict) with the fields `line()` prints."""
    demangle_body(body)
    exc = body.get("exception") or {}
    term = body.get("termination") or {}
    ti, th = faulting_thread(body)
    name = body.get("procName") or header.get("name") or "?"
    asi = []
    for lib, msgs in (body.get("asi") or {}).items():
        for m in msgs if isinstance(msgs, list) else [msgs]:
            asi.append(f"{lib}: {m}")
    ts = ips_time(body.get("captureTime") or header.get("timestamp"))
    images = body.get("usedImages") or []
    top = [frame_text(f, images) for f in crash_frames(body)[:6]]
    rec = {
        "incident": body.get("incident") or header.get("incident_id"),
        "process": name,
        "base": base_name(name)[0],
        "pid": body.get("pid"),
        "parent": body.get("parentProc"),
        "parent_pid": body.get("parentPid"),
        "time": body.get("captureTime") or header.get("timestamp"),
        "epoch": ts,
        "launch": body.get("procLaunch"),
        "exception": exc.get("type"),
        "signal": exc.get("signal"),
        "subtype": exc.get("subtype"),
        "codes": exc.get("codes"),
        "termination": term.get("indicator") or (
            f"{term.get('namespace')} {term.get('code')}" if term else None),
        "asi": asi,
        "thread": ti,
        "thread_name": th.get("name") or th.get("queue"),
        "frames": top,
        "signature": [base_name(name)[0]] + signature_frames(body),
        "images": [{"name": i["name"], "uuid": i["uuid"]} for i in our_images(body)][:12],
        "translated": body.get("translated"),
        "path": path,
    }
    return rec


def line(rec):
    when = rec["time"] or "?"
    exc = "/".join(x for x in (rec["exception"], rec["signal"]) if x) or "?"
    sub = f" {rec['subtype']}" if rec.get("subtype") else ""
    thr = f"thread {rec['thread']}" + (f" \"{rec['thread_name']}\"" if rec.get("thread_name") else "")
    asi = f" | {rec['asi'][0][:120]}" if rec.get("asi") else ""
    frames = " < ".join((rec.get("signature") or [None])[1:4] or rec["frames"][:3]) or "-"
    uuids = ", ".join(f"{i['name']}={i['uuid']}" for i in rec["images"][:3])
    new = " NEW" if rec.get("new") else ""
    return (f"{when} {rec['process']}[{rec['pid']}] {exc}{sub} {thr}{asi} | {frames}"
            f" | {uuids} | {rec['incident']}{new}")


# ---------------------------------------------------------------------------------------------
# collect / list

def source_files(src):
    out = []
    for d in (src, os.path.join(src, "Retired")):
        try:
            names = os.listdir(d)
        except OSError:
            continue
        for n in names:
            if n.endswith(".ips"):
                out.append(os.path.join(d, n))
    return out


def read_report(path):
    try:
        st = os.stat(path, follow_symlinks=False)
    except OSError:
        return None
    if not os.path.isfile(path) or os.path.islink(path) or st.st_size > REPORT_CAP:
        return None
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return None


def in_window(rec, since, until, pids):
    t = rec.get("epoch")
    if since is not None and (t is None or t < since - 2):
        return False
    if until is not None and (t is None or t > until + 2):
        return False
    if pids and rec.get("pid") not in pids and rec.get("parent_pid") not in pids:
        return False
    return True


def index_path(dest):
    return os.path.join(dest, "index.jsonl")


def load_index(dest):
    recs = {}
    try:
        with open(index_path(dest)) as f:
            for ln in f:
                try:
                    r = json.loads(ln)
                    recs[r["incident"]] = r
                except (ValueError, KeyError):
                    pass
    except OSError:
        pass
    return recs


def collect(src, dest, since=None, until=None, pids=(), targets=None):
    """Copy new crash reports (bug_type 309) of ours from `src` (a directory or a list of them)
    into `dest`; return the summaries in the window, oldest first."""
    targets = repo_targets() if targets is None else targets
    index = load_index(dest)
    have = set(index)
    out = []
    os.makedirs(dest, exist_ok=True)
    added = []
    files = []
    for d in ([src] if isinstance(src, str) else src):
        files += source_files(d)
    for p in sorted(files):
        bn = os.path.basename(p)
        if since is not None:
            try:
                if os.stat(p).st_mtime < since - 5:
                    continue
            except OSError:
                continue
        text = read_report(p)
        if text is None:
            continue
        try:
            header, body = parse_ips(text)
        except ValueError:
            continue
        if str(header.get("bug_type")) != "309" or not is_ours(header, body, targets):
            continue
        rec = summarize(header, body)
        inc = rec["incident"] or hashlib.sha256(text.encode()).hexdigest()[:32]
        rec["incident"] = inc
        if inc in have:
            r = index[inc]
            r["new"] = False
        else:
            day = (rec["time"] or "unknown")[:10]
            ddir = os.path.join(dest, day)
            os.makedirs(ddir, exist_ok=True)
            target = os.path.join(ddir, f"{re.sub(r'[^A-Za-z0-9._-]', '_', rec['process'])[:60]}-{inc}.ips")
            shutil.copyfile(p, target)
            os.chmod(target, 0o600)
            rec["path"] = target
            rec["source"] = bn + (" (Retired)" if os.path.basename(os.path.dirname(p)) == "Retired" else "")
            index[inc] = rec
            have.add(inc)
            added.append(rec)
            r = dict(rec)
            r["new"] = True
        if in_window(r, since, until, pids):
            out.append(r)
    if added:
        with open(index_path(dest), "a") as f:
            for r in added:
                f.write(json.dumps(r, sort_keys=True) + "\n")
    out.sort(key=lambda r: r.get("epoch") or 0)
    return out


def list_store(dest, since=None, until=None, pids=()):
    recs = [r for r in load_index(dest).values() if in_window(r, since, until, pids)]
    recs.sort(key=lambda r: r.get("epoch") or 0)
    return recs


def compact(r, dest=STORE):
    """The part of a summary that may be committed in a result file: no pid, no incident id, no
    absolute path (the report is named relative to the store), everything through redact()."""
    path = r.get("path")
    if path:
        path = os.path.relpath(path, dest) if path.startswith(dest.rstrip(os.sep) + os.sep) else \
            os.path.basename(path)
    uuids = ", ".join(f"{i['name']}={i['uuid']}" for i in (r.get("images") or [])[:3])
    out = {"process": r["process"], "time": r.get("time"),
           "exception": "/".join(x for x in (r.get("exception"), r.get("signal")) if x),
           "thread": r.get("thread_name"), "asi": (r.get("asi") or [None])[0],
           "top": (r.get("signature") or [])[1:4], "uuids": uuids, "report": path}
    return json.loads(redact(json.dumps(out)))


def test_injected(path):
    """A cargo test binary (<target>/<profile>/deps/<name>-<16 hex>): its faults are the tests' own
    (fault-injecting tests run under nocrash.sh), not crashes of the run a harness checks."""
    d, n = os.path.split(path or "")
    return os.path.basename(d) == "deps" and bool(HASHED.match(n))


def host_crash_dirs():
    """vmmate's own crash handler's report folders (hostcrash.rs): <data folder>/logs/host-crashes.
    Under `scripts/nocrash.sh` (check.sh, detach.sh, queue-runner jobs) a crash leaves no .ips,
    only a report here, so every crash check reads these too."""
    homes = [os.environ.get("VMMATE_HOME"), os.path.join(HOME, ".vmmate")]
    out, seen = [], set()
    for h in homes:
        if not h:
            continue
        d = os.path.join(h, "logs", "host-crashes")
        r = os.path.realpath(d)
        if r not in seen and os.path.isdir(d):
            seen.add(r)
            out.append(d)
    return out


def parse_host_report(text):
    """A hostcrash.rs report: {pid, path, exception, signal, top}, or None when it is not one."""
    if not text.startswith("vmmate host crash report"):
        return None
    m = re.search(r"^Process: ([0-9a-f]+) (.*)$", text, re.M)
    e = re.search(r"^Host exception: (\w+).*?signal (\d+) (\w+)", text, re.M)
    c = re.search(r"^Crashed thread:\n(.*?)(?:\n\n|\Z)", text, re.S | re.M)
    top = [re.sub(r"^\s*\d+\s+0x[0-9a-f]+\s+", "", ln).strip()
           for ln in (c.group(1).splitlines()[1:4] if c else [])]
    return {"pid": int(m.group(1), 16) if m else None, "path": m.group(2).strip() if m else None,
            "exception": e.group(1) if e else None, "signal": e.group(3) if e else None, "top": top}


def host_reports(since=None, until=None, pids=(), dirs=None):
    """Summaries of the handler's reports whose file time lies in [since, until], oldest first."""
    out = []
    for d in (host_crash_dirs() if dirs is None else dirs):
        try:
            names = [n for n in os.listdir(d) if n.endswith("-host.txt")]
        except OSError:
            continue
        for n in names:
            p = os.path.join(d, n)
            try:
                st = os.lstat(p)
                if not os.path.isfile(p) or os.path.islink(p):
                    continue
                if since is not None and st.st_mtime < since - 2:
                    continue
                if until is not None and st.st_mtime > until + 2:
                    continue
                with open(p, errors="replace") as f:
                    rec = parse_host_report(f.read(64 * 1024))
            except OSError:
                continue
            if rec is None or (pids and rec["pid"] not in pids):
                continue
            rec.update(process=os.path.basename(rec["path"] or "?"), epoch=st.st_mtime, report=p,
                       test_injected=test_injected(rec["path"]),
                       time=dt.datetime.fromtimestamp(st.st_mtime).isoformat(timespec="seconds"),
                       source="vmmate host crash handler")
            out.append(rec)
    out.sort(key=lambda r: r["epoch"])
    return out


def since(t0, until=None, pids=(), wait=0.0, src=None, dest=STORE, limit=20, host_dirs=None):
    """For harnesses (compat.mac_crashes_since): collect, then the compact summaries of our
    processes' crash reports in [t0, until] (epoch seconds), newest last: ReportCrash's .ips and
    the reports vmmate's own crash handler wrote instead (`host_reports`). `wait`: poll up to
    that many seconds when none is there yet (ReportCrash writes a few seconds after the crash).
    Never raises: a harness's result must not fail on this."""
    try:
        src = src or [REPORTS, SYS_REPORTS]
        deadline = time.time() + wait
        while True:
            recs = collect(src, dest, t0, until, set(pids))
            hosts = [h for h in host_reports(t0, until, set(pids), host_dirs) if not h["test_injected"]]
            if recs or hosts or time.time() >= deadline:
                break
            time.sleep(1)
        out = [compact(r, dest) for r in recs]
        out += [{"process": h["process"], "time": h["time"],
                 "exception": "/".join(x for x in (h["exception"], h["signal"]) if x),
                 "top": h["top"], "report": os.path.basename(h["report"]), "source": h["source"]}
                for h in hosts]
        out.sort(key=lambda r: r.get("time") or "")
        return out[-limit:]
    except Exception as e:  # noqa: BLE001 - diagnostics only
        return [{"error": f"mac-crashes: {e}"}]


# ---------------------------------------------------------------------------------------------
# symbolicate

def uuid_of(path):
    """{arch: UUID} of a Mach-O (dwarfdump --uuid)."""
    try:
        out = subprocess.run(["dwarfdump", "--uuid", path], capture_output=True, text=True,
                             timeout=30).stdout
    except (OSError, subprocess.TimeoutExpired):
        return {}
    res = {}
    for m in re.finditer(r"UUID: ([0-9A-F-]{36}) \((\w+)\)", out):
        res[m.group(2)] = m.group(1).lower()
    return res


def search_roots():
    roots = [os.path.join(HOME, ".vmmate", "engines"), os.path.join(HOME, ".vmmate", "libexec"),
             os.path.join(HOME, ".vmmate", "dist")]
    main = os.path.join(HOME, "Projects", "vmmate")
    tdirs = [os.path.join(main, "target"), os.path.join(REPO, "target")]
    tdirs += glob.glob(os.path.join(main, ".claude", "worktrees", "*", "target"))
    if os.environ.get("CARGO_TARGET_DIR"):
        tdirs.append(os.environ["CARGO_TARGET_DIR"])
    return roots, sorted(set(tdirs))


def candidates(name, roots, tdirs):
    """Files named `name` in the engines (walked) and cargo target dirs (deps/, top, examples/)."""
    out = []
    for r in roots:
        for dp, dns, fns in os.walk(r):
            dns[:] = [d for d in dns if d not in ("drive_c", "dosdevices", "share", "include")]
            if name in fns:
                out.append(os.path.join(dp, name))
    for t in tdirs:
        for sub in ("debug", "release", "aarch64-apple-darwin/debug", "aarch64-apple-darwin/release"):
            for d in ("", "deps", "examples"):
                p = os.path.join(t, sub, d, name)
                if os.path.isfile(p):
                    out.append(p)
    return out


class UuidCache:
    def __init__(self, dest):
        self.path = os.path.join(dest, "uuids.json")
        try:
            self.data = json.load(open(self.path))
        except (OSError, ValueError):
            self.data = {}

    def lookup(self, img, roots, tdirs):
        u = img["uuid"].lower()
        hit = self.data.get("by_uuid", {}).get(u)
        if hit and os.path.exists(hit):
            return hit
        seen = self.data.setdefault("seen", {})
        for c in candidates(img["name"], roots, tdirs):
            try:
                key = f"{c}:{int(os.stat(c).st_mtime)}"
            except OSError:
                continue
            uu = seen.get(key)
            if uu is None:
                uu = uuid_of(c)
                seen[key] = uu
            for v in uu.values():
                self.data.setdefault("by_uuid", {})[v] = c
            if u in uu.values():
                return c
        return None

    def save(self):
        try:
            os.makedirs(os.path.dirname(self.path), exist_ok=True)
            with open(self.path, "w") as f:
                json.dump(self.data, f)
        except OSError:
            pass


def atos(binary, load, addrs, arch="arm64"):
    try:
        out = subprocess.run(["atos", "-o", binary, "-arch", arch, "-l", hex(load)] +
                             [hex(a) for a in addrs], capture_output=True, text=True,
                             timeout=120).stdout.splitlines()
    except (OSError, subprocess.TimeoutExpired):
        return {}
    return {a: o.strip() for a, o in zip(addrs, out) if o.strip() and not o.strip().startswith("0x")}


def symbolicate(body, dest, all_threads=False):
    """Resolve frames whose image is ours (atos with the image's load address); fills
    `symbolicated` on each frame. Returns {image name: binary path or None}."""
    images = body.get("usedImages") or []
    ours = {i: img for i, img in enumerate(images)
            if img.get("uuid") and img.get("source") != "S"
            and not (img.get("path") or "").startswith(("/System/", "/usr/lib/"))}
    threads = body.get("threads") or []
    groups = [t.get("frames") or [] for t in threads] if all_threads else [crash_frames(body)]
    wanted = {}
    for frames in groups:
        for fr in frames:
            ii = fr.get("imageIndex")
            if ii in ours:
                wanted.setdefault(ii, []).append(fr)
    cache = UuidCache(dest)
    roots, tdirs = search_roots()
    found = {}
    for ii, frs in wanted.items():
        img = ours[ii]
        nm = img.get("name") or (img.get("path") or "").rsplit("/", 1)[-1]
        if not nm:
            continue
        b = cache.lookup({"name": nm, "uuid": img["uuid"]}, roots, tdirs)
        found[nm] = b
        if not b:
            continue
        base = img.get("base", 0)
        addrs = sorted({base + fr.get("imageOffset", 0) for fr in frs})
        res = atos(b, base, addrs, img.get("arch", "arm64"))
        for fr in frs:
            s = res.get(base + fr.get("imageOffset", 0))
            if s:
                fr["symbolicated"] = re.sub(r" \(in [^)]*\)", "", s)
    cache.save()
    return found


def load_report(arg, dest):
    if os.path.isfile(arg):
        p = arg
    else:
        r = load_index(dest).get(arg) or load_index(dest).get(arg.upper())
        if not r:
            sys.exit(f"mac-crashes: no collected report {arg}")
        p = r["path"]
    text = read_report(p)
    if text is None:
        sys.exit(f"mac-crashes: cannot read {p}")
    h, b = parse_ips(text)
    return p, h, b


# ---------------------------------------------------------------------------------------------
# triage

def triage(dest, since=None, symbolize=True):
    recs = list_store(dest, since=since)
    groups = {}
    for r in recs:
        sig = r.get("signature") or [r["base"]]
        if symbolize and r.get("path") and any("+0x" in s for s in sig[1:]):
            try:
                _, h, b = load_report(r["path"], dest)
                symbolicate(b, dest)
                sig = [r["base"]] + signature_frames(b)
            except SystemExit:
                pass
        frames = tuple(re.sub(r"\+0x[0-9a-f]+$", "+?", re.sub(r"-[0-9a-f]{16}\b", "", f)) for f in sig[1:])
        test = r.get("process") != r["base"] and r.get("thread_name") and \
            not r["thread_name"].startswith(("com.apple.", "main"))
        if test:  # a Rust test binary: its crashing thread is named after the test
            frames = (f"test {r['thread_name']}",) + frames[:1]
        key = (r["base"], r.get("exception"), r.get("signal"), frames)
        g = groups.setdefault(key, {"count": 0, "first": None, "last": None, "asi": None,
                                    "example": r["incident"], "processes": set()})
        g["count"] += 1
        g["processes"].add(r["process"])
        t = r.get("time")
        if t and (g["first"] is None or (r.get("epoch") or 0) < g["_fe"]):
            g["first"], g["_fe"] = t, r.get("epoch") or 0
        if t and (g["last"] is None or (r.get("epoch") or 0) > g["_le"]):
            g["last"], g["_le"] = t, r.get("epoch") or 0
        if r.get("asi") and not g["asi"]:
            g["asi"] = r["asi"][0]
    out = []
    for (base, exc, sig_, frames), g in sorted(groups.items(), key=lambda kv: -kv[1]["count"]):
        out.append({"process": base, "exception": exc, "signal": sig_, "frames": list(frames),
                    "count": g["count"], "first": g["first"], "last": g["last"], "asi": g["asi"],
                    "example": g["example"], "binaries": len(g["processes"])})
    return out


# ---------------------------------------------------------------------------------------------
# health: every system signal about our processes in one table

OUR_NAME = re.compile(r"\b(wine(64)?(-preloader)?|wineserver|vmmate[\w.-]*|envhost[\w.-]*|"
                      r"xtajit[\w.-]*)\b")
USER_PATH = re.compile(r"/Users/[^/\s]+")


def redact(text):
    """Paths below a home folder lose the user name (as ReportCrash's reports do)."""
    return USER_PATH.sub("/Users/USER", text or "")


def name_is_ours(name, targets):
    base, hashed = base_name(name or "")
    return base in OUR_EXACT - {"gtimeout"} or base.lower().startswith(OUR_PREFIX) or \
        (hashed and base in targets)


def diag_header(text, limit=200):
    """`Key: value` lines of a text report's header (first `limit` lines; first value wins)."""
    h = {}
    for ln in text.splitlines()[:limit]:
        m = re.match(r"^([A-Z][\w /()-]{1,40}):\s+(.*)$", ln)
        if m and m.group(1) not in h:
            h[m.group(1)] = m.group(2).strip()
    return h


def parse_diag(text):
    """A resource report (.diag / .spin / .hang text): one record, or for the daily per-process
    reports (no `Command:`) the `Powerstats for:` blocks with their sample counts."""
    h = diag_header(text)
    rec = {"event": h.get("Event"), "time": h.get("Date/Time"), "end": h.get("End time"),
           "incident": h.get("Incident Identifier"), "command": h.get("Command"),
           "pid": h.get("PID"), "action": h.get("Action taken"),
           "detail": h.get("Writes") or h.get("CPU") or h.get("Wakeups") or h.get("Duration"),
           "signature": h.get("Signature"), "procs": {}}
    if rec["command"] is None:
        step_mb = 0.0
        m = re.search(r"^Steps:.*?([\d.]+) MB/step", text, re.M)
        if m:
            step_mb = float(m.group(1))
        rec["step_mb"] = step_mb
        cur = None
        for ln in text.splitlines():
            if ln.startswith("Powerstats for:"):
                cur = ln.split(":", 1)[1].strip()
            elif cur and ln.startswith("Num samples:"):
                try:
                    n = int(ln.split(":", 1)[1].split()[0])
                except (ValueError, IndexError):
                    n = 0
                rec["procs"][cur] = rec["procs"].get(cur, 0) + n
                cur = None
    return rec


def report_files(dirs, exts):
    out = []
    for d in dirs:
        for sub in (d, os.path.join(d, "Retired")):
            try:
                for n in os.listdir(sub):
                    if n.endswith(exts):
                        out.append(os.path.join(sub, n))
            except OSError:
                pass
    return out


def newer(path, since):
    try:
        return since is None or os.stat(path).st_mtime >= since - 5
    except OSError:
        return False


def copy_once(src, dest, day, name):
    tgt = os.path.join(dest, day, re.sub(r"[^A-Za-z0-9._-]", "_", name)[:120])
    if not os.path.exists(tgt):
        os.makedirs(os.path.dirname(tgt), exist_ok=True)
        shutil.copyfile(src, tgt)
        os.chmod(tgt, 0o600)
    return tgt


def health_reports(dirs, since, targets, dest=None):
    """Rows from the report folders: resource overuse, daily disk writes, jetsam, panics,
    ExcUserFault and GPU restart reports that concern our processes (ours are copied to dest)."""
    rows = []
    for p in report_files(dirs, (".diag", ".spin", ".hang")):
        if not newer(p, since):
            continue
        text = read_report(p)
        if text is None:
            continue
        r = parse_diag(text)
        if r["command"]:
            if not name_is_ours(r["command"], targets):
                continue
            ev = (r["event"] or "resource").lower()
            cat = "hang/spin" if ("hang" in ev or "spin" in ev or p.endswith((".spin", ".hang"))) \
                else "cpu" if "cpu" in ev else "disk-writes" if "disk" in ev else \
                "wakeups" if "wake" in ev else "resource"
            rows.append({"category": cat, "process": r["command"], "count": 1,
                         "detail": redact(f"{r['detail'] or ''} (action: {r['action'] or '-'})"),
                         "first": r["time"], "last": r["end"] or r["time"],
                         "report": os.path.basename(p)})
            if dest and r["incident"]:
                copy_once(p, dest, (r["time"] or "unknown")[:10],
                          f"{r['command'][:60]}-{r['incident']}.diag")
        elif r["procs"]:
            agg = {}
            for name, n in r["procs"].items():
                b, hashed = base_name(name)
                key = f"{b}-H" if hashed and name_is_ours(name, targets) else name
                agg[key] = agg.get(key, 0) + n
            ranked = sorted(agg.items(), key=lambda kv: -kv[1])
            for rank, (name, n) in enumerate(ranked, 1):
                if name_is_ours(name, targets) or (name.endswith("-H") and name_is_ours(name[:-2] + "-0000000000000000", targets)):
                    rows.append({"category": "daily-" + (r["event"] or "report").replace(" ", "-"),
                                 "process": name, "count": n,
                                 "detail": f"~{n * r.get('step_mb', 0) / 1024:.1f} GB ({n} samples x "
                                           f"{r.get('step_mb', 0)} MB/step, microstackshot estimate), rank {rank} of {len(ranked)}",
                                 "first": r["time"], "last": r["end"] or r["time"],
                                 "report": os.path.basename(p)})
    for p in report_files(dirs, (".ips", ".panic")):
        bn = os.path.basename(p)
        kind = "panic" if bn.endswith(".panic") or bn.lower().startswith(("kernel", "panic")) else \
            "jetsam" if bn.startswith("JetsamEvent") else \
            "exc-user-fault" if bn.startswith("ExcUserFault") else \
            "gpu-restart" if re.search(r"gpu.?(restart|reset|hang|timeout)", bn, re.I) else None
        if kind is None or not newer(p, since):
            continue
        text = read_report(p)
        if text is None:
            continue
        try:
            header, body = parse_ips(text)
        except ValueError:
            header, body = {}, {}
        when = body.get("captureTime") or body.get("date") or header.get("timestamp")
        if kind == "jetsam":
            for pr in body.get("processes") or []:
                if name_is_ours(pr.get("name"), targets) and pr.get("reason"):
                    rows.append({"category": "memory-kill", "process": pr["name"], "count": 1,
                                 "detail": f"jetsam {pr['reason']}, {pr.get('rpages', 0) * 16 // 1024} MB resident",
                                 "first": when, "last": when, "report": bn})
            if name_is_ours(body.get("largestProcess"), targets):
                rows.append({"category": "memory-pressure", "process": body["largestProcess"],
                             "count": 1, "detail": "largest process at a jetsam event",
                             "first": when, "last": when, "report": bn})
        elif kind == "panic":
            ps = body.get("panicString") or text
            first = ps.strip().splitlines()[0][:160] if ps.strip() else "?"
            m = re.search(r"Panicked task [^:]*: pid (\d+): (\S+)", ps)
            proc = m.group(2) if m else "kernel"
            rows.append({"category": "panic", "process": proc, "count": 1,
                         "detail": redact(first) + (" [names ours]" if OUR_NAME.search(ps) else ""),
                         "first": when, "last": when, "report": bn})
            if dest:
                copy_once(p, dest, (when or "unknown")[:10], bn)
        else:
            name = body.get("procName") or header.get("name") or bn.split("-")[0]
            if kind == "exc-user-fault" and not name_is_ours(re.sub(r"^ExcUserFault_", "", name), targets):
                continue
            exc = body.get("exception") or {}
            rows.append({"category": kind, "process": name, "count": 1,
                         "detail": redact(f"{exc.get('type', '')} {exc.get('subtype', '')}".strip() or
                                          text.splitlines()[0][:160]),
                         "first": when, "last": when, "report": bn})
    return rows


LOG_PREDICATE = (
    '((process BEGINSWITH "wine" OR process BEGINSWITH "vmmate"'
    ' OR process BEGINSWITH "envhost" OR process BEGINSWITH "xtajit")'
    ' AND (messageType == error OR messageType == fault))'
    ' OR (process == "kernel" AND (eventMessage CONTAINS[c] "gpu restart"'
    ' OR eventMessage CONTAINS[c] "gpu hang" OR eventMessage CONTAINS[c] "GPU timeout"'
    ' OR (eventMessage CONTAINS "AGX" AND eventMessage CONTAINS[c] "timeout")'
    ' OR (eventMessage CONTAINS "IOGPU" AND eventMessage CONTAINS[c] "restart")'
    ' OR (eventMessage CONTAINS "memorystatus" AND (eventMessage CONTAINS "wine"'
    ' OR eventMessage CONTAINS "vmmate"))'
    ' OR (eventMessage BEGINSWITH "Sandbox:" AND (eventMessage CONTAINS "/.vmmate/"'
    ' OR eventMessage CONTAINS "Sandbox: wine" OR eventMessage CONTAINS "Sandbox: vmmate"))))'
    ' OR (process == "tccd" AND (eventMessage CONTAINS "/.vmmate/" OR eventMessage CONTAINS "Wine.app"'
    ' OR eventMessage CONTAINS "vmmate"))')
NORM = [(re.compile(r"\b\d+ duplicate reports? for "), ""),
        (re.compile(r"0x[0-9a-fA-F]+"), "0x_"), (re.compile(r"\(\d+\)"), "(_)"),
        (re.compile(r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}"), "UUID"),
        (re.compile(r"-[0-9a-f]{16}\b"), "-H"), (re.compile(r"\b\d{3,}\b"), "N")]


def classify_log(ev):
    """(category, process, normalized message) of a unified-log ndjson event."""
    proc = (ev.get("processImagePath") or "").rsplit("/", 1)[-1]
    msg = ev.get("eventMessage") or ""
    low = msg.lower()
    if proc == "kernel":
        if "sandbox:" in low:
            m = re.match(r"(?:\d+ duplicate reports? for )?Sandbox: ([^(]+)\(", msg)
            who = m.group(1).strip() if m else "?"
            cat = "sandbox-deny-ours" if OUR_NAME.match(who) else "sandbox-deny-on-our-files"
            proc = who
        elif "memorystatus" in low:
            cat = "memory-kill-log"
        else:
            cat = "gpu-restart/timeout"
    elif proc == "tccd":
        # Only a request tccd evaluates with preflight=no can show a privacy prompt; subject and
        # attribution lines, preflights and client-side TCC errors are information.
        cat = "tcc-prompt-risk" if re.search(r"\bpreflight=no\b", msg) else "tcc-info"
    else:
        sub = ev.get("subsystem") or ""
        cat = "tcc-info" if sub == "com.apple.TCC" else "log-fault" if ev.get("messageType") == "Fault" \
            else "log-error"
    norm = redact(msg)
    for rx, rep in NORM:
        norm = rx.sub(rep, norm)
    if cat.startswith("sandbox-"):  # group by process, operation and folder, not each file
        m = re.search(r"(deny\(_\) [\w-]+) (/[^\s]*)", norm)
        if m:
            parts = m.group(2).split("/")
            folder = "/".join(parts[:5]) + ("/..." if len(parts) > 5 else "")
            norm = f"Sandbox: {re.sub(r'-[0-9a-f]{16}$', '-H', proc)} {m.group(1)} {folder}"
        elif "sysctl" in norm:
            norm = re.sub(r"^.*?(deny\(_\) .*)$", rf"Sandbox: {proc} \1", norm)
    return cat, re.sub(r"-[0-9a-f]{16}$", "-H", proc), norm[:140]


def unified_log(since, cap_s=3600, timeout=240, max_lines=3_000_000, runner=None):
    """Counted, normalized unified-log events about our processes over the last
    min(now - since, cap_s) seconds. `log show` is slow (~20 s per busy hour): bounded by time
    and lines; never returns the raw log."""
    span = time.time() - since if since else cap_s
    secs = max(60, int(min(span, cap_s)))
    cmd = ["log", "show", "--style", "ndjson", "--last", f"{secs}s", "--predicate", LOG_PREDICATE]
    groups = {}
    meta = {"window_s": secs, "lines": 0, "cut": None}
    proc = None
    if runner is not None:
        lines = runner(cmd)
    else:
        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        except OSError as e:
            meta["cut"] = f"log show failed: {e}"
            return [], meta
        lines = proc.stdout
    deadline = time.time() + timeout
    try:
        for ln in lines:
            meta["lines"] += 1
            if meta["lines"] > max_lines or time.time() > deadline:
                meta["cut"] = "line cap" if meta["lines"] > max_lines else "time cap"
                break
            if not ln.startswith("{"):
                continue
            try:
                ev = json.loads(ln)
            except ValueError:
                continue
            c = classify_log(ev)
            g = groups.setdefault(c, {"count": 0, "first": ev.get("timestamp"), "last": None})
            g["count"] += 1
            g["last"] = ev.get("timestamp")
    finally:
        if proc is not None:
            if proc.poll() is None:
                proc.kill()  # our own child, by handle
            proc.wait()
    rows = [{"category": k[0], "process": k[1], "count": g["count"], "detail": k[2],
             "first": g["first"], "last": g["last"], "report": "unified log"}
            for k, g in groups.items()]
    rows.sort(key=lambda r: (r["category"], -r["count"]))
    return rows, meta


def own_logs(since, runs=RUNS, limit_runs=5000):
    """Rows from the controller's run records since `since`: Windows crash reports (crash.rs,
    winedbg's output) grouped by program, exception and top frames, and engine-log crash lines."""
    rows = {}
    try:
        names = os.listdir(runs)
    except OSError:
        return []
    lo = int((since or 0) * 1000)
    picked = sorted(n for n in names
                    if re.match(r"^\d{13}-", n) and int(n[:13]) >= lo - 3_600_000)
    for n in picked[-limit_runs:]:
        rec = os.path.join(runs, n, "record")
        try:
            files = os.listdir(rec)
        except OSError:
            continue
        for f in files:
            p = os.path.join(rec, f)
            if f.startswith("crash-") and f.endswith(".txt") and newer(p, since):
                try:
                    with open(p, errors="replace") as fh:
                        head = fh.read(64 * 1024)
                except OSError:
                    continue
                prog = re.search(r"^Process: \S+ (.*)$", head, re.M)
                exc = re.search(r"^Unhandled exception: (.*?)(?: \(0x[0-9a-f]+\))?\.?$", head, re.M)
                bt = re.findall(r"^=?>?\s*\d+ 0x[0-9a-f]+ in (\S+) \(\+0x[0-9a-f]+\)", head, re.M)[:3]
                key = ("windows-crash", (prog.group(1).rsplit("\\", 1)[-1].strip() if prog else "?"),
                       (exc.group(1) if exc else "?") + (" | " + " < ".join(bt) if bt else ""))
                r = rows.setdefault(key, {"count": 0, "report": p})
                r["count"] += 1
        p = os.path.join(rec, "engine.log")
        if newer(p, since):
            try:
                with open(p, "rb") as fh:
                    fh.seek(0, 2)
                    fh.seek(max(0, fh.tell() - 256 * 1024))
                    tail = fh.read().decode(errors="replace")
            except OSError:
                continue
            for m in re.finditer(r"^(wine: Unhandled (?:page fault|exception|illegal instruction)[^\n]*|"
                                 r"wine client error[^\n]*|[^\n]{0,80}[Aa]ssertion [^\n]{0,80} failed[^\n]{0,60})$",
                                 tail, re.M):
                msg = re.sub(r"0x[0-9a-f]+", "0x_", m.group(1))[:140]
                r = rows.setdefault(("engine-log", "wine", redact(msg)), {"count": 0, "report": p})
                r["count"] += 1
    return [{"category": k[0], "process": k[1], "count": v["count"], "detail": k[2],
             "first": None, "last": None, "report": redact(v["report"])}
            for k, v in sorted(rows.items(), key=lambda kv: -kv[1]["count"])]


def crash_rows(recs):
    groups = {}
    for r in recs:
        key = (r["base"], "/".join(x for x in (r.get("exception"), r.get("signal")) if x),
               " < ".join((r.get("signature") or [])[1:4]))
        g = groups.setdefault(key, {"count": 0, "first": r.get("time"), "last": None,
                                    "incident": r["incident"]})
        g["count"] += 1
        g["last"] = r.get("time")
    return [{"category": "crash", "process": k[0], "count": g["count"],
             "detail": f"{k[1]} | {k[2] or '-'}", "first": g["first"], "last": g["last"],
             "report": g["incident"]} for k, g in sorted(groups.items(), key=lambda kv: -kv[1]["count"])]


def health(since, dirs, dest, with_log=True, log_cap_s=3600, targets=None, runs=RUNS):
    targets = repo_targets() if targets is None else targets
    recs = collect(dirs, dest, since, None, (), targets)
    rows = crash_rows(recs)
    rows += health_reports(dirs, since, targets, dest)
    rows += own_logs(since, runs)
    meta = {"since": since, "crash_reports": len(recs)}
    if with_log:
        lrows, lmeta = unified_log(since, log_cap_s)
        rows += lrows
        meta["unified_log"] = lmeta
    return rows, meta


HEALTH_ORDER = ["panic", "gpu-restart", "gpu-restart/timeout", "memory-kill", "memory-kill-log",
                "memory-pressure", "crash", "exc-user-fault", "windows-crash", "engine-log",
                "hang/spin", "cpu", "disk-writes", "wakeups", "resource", "tcc-prompt-risk", "tcc-info",
                "sandbox-deny-ours", "sandbox-deny-on-our-files", "log-fault", "log-error"]


def print_health(rows, meta, top=8):
    s = meta.get("since")
    head = f"# vmmate health since {dt.datetime.fromtimestamp(s).isoformat(timespec='minutes') if s else 'ever'}"
    ul = meta.get("unified_log")
    if ul:
        head += f" (unified log: last {ul['window_s']} s, {ul['lines']} events" + \
            (f", cut: {ul['cut']}" if ul.get("cut") else "") + ")"
    print(head)
    print("| category | process | count | detail | first | last |")
    print("|---|---|---|---|---|---|")
    by = {}
    for r in rows:
        by.setdefault(r["category"], []).append(r)
    for c in HEALTH_ORDER + sorted(c for c in by if c not in HEALTH_ORDER):
        rs = sorted(by.get(c, []), key=lambda r: -r["count"])
        for r in rs[:top]:
            det = (r["detail"] or "").replace("|", "/")
            print(f"| {c} | {r['process']} | {r['count']} | {det} | {(r['first'] or '')[:19]} | {(r['last'] or '')[:19]} |")
        if len(rs) > top:
            print(f"| {c} | (more) | {sum(r['count'] for r in rs[top:])} | {len(rs) - top} more groups | | |")
    if not rows:
        print("| - | - | 0 | nothing about our processes | | |")


# ---------------------------------------------------------------------------------------------
# self-test

def selftest():
    here = os.path.join(REPO, "scripts", "testdata", "mac-crash-wine.ips")
    text = open(here).read()
    h, b = parse_ips(text)
    assert h["bug_type"] == "309" and h["name"] == "wine", h
    targets = {"mutation"}
    assert is_ours(h, b, targets)
    assert is_ours({"name": "mutation-e2f5c839f1ffcbc9"}, {"procName": "mutation-e2f5c839f1ffcbc9"}, targets)
    assert not is_ours({"name": "recentsd"}, {"procName": "recentsd"}, targets)
    assert not is_ours({"name": "mutation"}, {"procName": "mutation", "procPath": "/usr/bin/mutation"}, targets)
    assert is_ours({"name": "x", "bundleID": "com.oleg.vmmate.xarch"}, {}, targets)
    r = summarize(h, b)
    assert r["process"] == "wine" and r["pid"] == 81826, r
    assert r["exception"] == "EXC_BREAKPOINT" and r["signal"] == "SIGKILL", r
    assert r["thread"] == 1 and r["thread_name"] == "wine_sechost_service", r
    assert r["frames"][0].startswith("_os_unfair_lock_recursive_abort [libsystem_platform.dylib]"), r["frames"]
    assert r["frames"][2] == "get_mapping_info (virtual.c:3953) [ntdll.so]", r["frames"]
    assert r["frames"][3] == "ntdll.so+0x62f4c", r["frames"]
    assert r["signature"] == ["wine", "_os_unfair_lock_recursive_abort [libsystem_platform.dylib]",
                              "small_malloc_should_clear [libsystem_malloc.dylib]",
                              "get_mapping_info [ntdll.so]"], r["signature"]
    assert r["asi"] == ["libsystem_platform.dylib: BUG IN CLIENT OF LIBPLATFORM: Trying to recursively lock an os_unfair_lock"]
    assert [i["name"] for i in r["images"]] == ["wine", "ntdll.so"], r["images"]
    assert abs(r["epoch"] - 1793091635.1132) < 0.01, r["epoch"]
    assert "USER" in b["procPath"] and not re.search(r"/users/(?!user/)", text.replace("\\/", "/"), re.I)
    ln = line(r)
    assert "wine[81826] EXC_BREAKPOINT/SIGKILL" in ln and "0488B64D" in ln, ln
    # an abort: lastExceptionBacktrace is blamed, noise frames skipped
    b2 = json.loads(json.dumps(b))
    b2["lastExceptionBacktrace"] = [{"imageIndex": 2, "symbol": "__pthread_kill", "imageOffset": 1},
                                    {"imageIndex": 2, "symbol": "abort", "imageOffset": 2},
                                    {"imageIndex": 1, "imageOffset": 0x100}]
    assert signature_frames(b2) == ["ntdll.so+0x100"], signature_frames(b2)
    # malformed
    for bad in ("", "{}", "not json\n{}", "[1]\n{}", "{\"a\":1}\n{broken"):
        try:
            parse_ips(bad)
        except ValueError:
            continue
        raise AssertionError(f"parsed {bad!r}")
    assert parse_ips("{\"bug_type\":\"211\"}\n")[1] == {}
    # times
    assert parse_time("1793091635") == 1793091635
    assert parse_time("1793091635000") == 1793091635
    assert abs(parse_time("2026-10-27 10:00:35 +0100") - 1793091635) < 1
    assert abs(parse_time("2026-10-27T09:00:35Z") - 1793091635) < 1
    assert time.time() - parse_time("2h") - 7200 < 5
    # collect into a scratch store: copies once, dedupes, filters, never touches the source
    import tempfile
    with tempfile.TemporaryDirectory() as td:
        src = os.path.join(td, "src")
        os.makedirs(os.path.join(src, "Retired"))
        shutil.copy(here, os.path.join(src, "Retired", "wine-2026-10-27-100035.ips"))
        other = text.replace('"wine"', '"recentsd"').replace("com.oleg.vmmate.xarch", "com.apple.x") \
            .replace("0488B64D", "1111B64D")
        open(os.path.join(src, "recentsd-2026-10-27-100035.ips"), "w").write(other)
        open(os.path.join(src, "junk-2026-10-27-100035.ips"), "w").write("garbage")
        dest = os.path.join(td, "store")
        got = collect(src, dest, targets=targets)
        assert [g["process"] for g in got] == ["wine"] and got[0]["new"], got
        assert os.path.isfile(got[0]["path"]) and "/2026-10-27/" in got[0]["path"]
        again = collect(src, dest, targets=targets)
        assert len(again) == 1 and not again[0]["new"], again
        assert len(load_index(dest)) == 1
        assert os.path.isfile(os.path.join(src, "Retired", "wine-2026-10-27-100035.ips"))
        assert collect(src, dest, since=1793091635 + 3600, targets=targets) == []
        assert len(list_store(dest, pids={81826})) == 1 and list_store(dest, pids={1}) == []
        tri = triage(dest, symbolize=False)
        assert tri[0]["count"] == 1 and tri[0]["process"] == "wine", tri
    # resource reports: a per-process one and the daily per-process summary
    one = ("Date/Time:        2026-10-28 09:52:08.405 +0100\nEnd time:         2026-10-28 09:58:49.829 +0100\n"
           "Incident Identifier: 4C17DC2A-4E04-4945-AB4F-A302103F7C57\n\nCommand:          wine\n"
           "PID:              22708\n\nEvent:            disk writes\nAction taken:     none\n"
           "Writes:           2147.79 MB of file backed memory dirtied over 401 seconds\n")
    d = parse_diag(one)
    assert d["command"] == "wine" and d["event"] == "disk writes" and d["detail"].startswith("2147.79 MB"), d
    daily = ("Date/Time:        2026-10-29 00:00:50.000 +0100\nEvent:            disk writes\n"
             "Steps:            1000 (2 samples lost, 10.49 MB/step)\n\nPowerstats for:   wine\nUUID: 1\n"
             "Num samples:      30\n\nPowerstats for:   mds\nNum samples:      50\n\n"
             "Powerstats for:   wine\nNum samples:      40\n\nPowerstats for:   mutation-e2f5c839f1ffcbc9\n"
             "Num samples:      5\n\nPowerstats for:   mutation-0123456789abcdef\nNum samples:      6\n")
    d = parse_diag(daily)
    assert d["command"] is None and d["step_mb"] == 10.49 and d["procs"]["wine"] == 70, d
    # a JetsamEvent naming one of ours, a panic, in a scratch report folder
    with tempfile.TemporaryDirectory() as td:
        open(os.path.join(td, "wine_2026-10-28-095851_Mac.diag"), "w").write(one)
        open(os.path.join(td, "disk writes_2026-10-30-000401_Mac.diag"), "w").write(daily)
        open(os.path.join(td, "spindump_2026-10-30-092642_Mac.cpu_resource.diag"), "w").write(
            one.replace("wine", "spindump"))
        jet = {"date": "2026-10-30 04:06:07.00 +0100", "largestProcess": "clangd",
               "processes": [{"name": "wineserver", "reason": "per-process-limit", "rpages": 6400},
                             {"name": "wine", "rpages": 10}, {"name": "mds", "reason": "vm-pageshortage"}]}
        open(os.path.join(td, "JetsamEvent-2026-10-30-040607.ips"), "w").write(
            '{"bug_type":"298"}\n' + json.dumps(jet))
        open(os.path.join(td, "Kernel-2026-10-17-101010.panic"), "w").write(
            '{"bug_type":"210"}\n' + json.dumps({"panicString": "panic(cpu 1): GPU wedge\nPanicked task 0x1: pid 9: wine\n"}))
        rows = health_reports([td], None, targets)
        cats = sorted((r["category"], r["process"], r["count"]) for r in rows)
        assert cats == [("daily-disk-writes", "mutation-H", 11), ("daily-disk-writes", "wine", 70),
                        ("disk-writes", "wine", 1), ("memory-kill", "wineserver", 1),
                        ("panic", "wine", 1)], cats
        assert [r for r in rows if r["category"] == "panic"][0]["detail"].endswith("[names ours]")
        assert "rank 1 of 3" in [r for r in rows if r["process"] == "wine" and r["category"].startswith("daily")][0]["detail"]
        # own run records: a Windows crash report and an engine log line
        runs = os.path.join(td, "runs")
        rec = os.path.join(runs, "1793091635000-abcdef", "record")
        os.makedirs(rec)
        open(os.path.join(rec, "crash-x.txt"), "w").write(
            "vmmate crash report\nProcess: 0020 C:\\apps\\fx\\fixture.exe\nRun: -\n"
            "Unhandled exception: page fault on write access to 0x0000000000000008 in 64-bit code (0x0000000140001000).\n"
            "Backtrace:\n=>0 0x0000000140001000 in fixture (+0x1000) (0x000000000021fb10)\n"
            "  1 0x00006ffff30848dc in ntdll (+0x48dc) (0x000000000021fb20)\n")
        open(os.path.join(rec, "engine.log"), "w").write(
            "x\nwine: Unhandled page fault on write access to 0x0000000000000008 at address 0x140001000 (thread 0024), starting debugger...\n")
        own = own_logs(1793091635, runs)
        assert [(r["category"], r["process"]) for r in own] == [("windows-crash", "fixture.exe"), ("engine-log", "wine")], own
        assert own[0]["detail"] == "page fault on write access to 0x0000000000000008 in 64-bit code | fixture < ntdll", own[0]
        assert own_logs(1793091635 + 7200, runs) == []
    # unified log lines are classified, normalized and redacted; the raw log never surfaces
    evs = [
        {"processImagePath": "/kernel", "eventMessage": "Sandbox: wine(812) deny(1) file-read-data /Users/someone/Library/Fonts/a.ttf"},
        {"processImagePath": "/kernel", "eventMessage": "3 duplicate reports for Sandbox: wine(9) deny(1) file-read-data /Users/someone/Library/Fonts/b.ttf"},
        {"processImagePath": "/kernel", "eventMessage": "Sandbox: ecosystemd(67354) deny(1) file-read-data /Users/someone/.vmmate/libexec/envhost-39143654d9618270"},
        {"processImagePath": "/usr/libexec/tccd", "eventMessage": "AUTHREQ_SUBJECT: msgID=1.2, subject=/Users/someone/.vmmate/libexec/envhost-39143654d9618270,"},
        {"processImagePath": "/usr/libexec/tccd", "eventMessage": "AUTHREQ_CTX: msgID=401.7, function=TCCAccessRequest, service=kTCCServiceListenEvent, preflight=no, client=/Users/someone/.vmmate/x/wine"},
        {"processImagePath": "/usr/libexec/tccd", "eventMessage": "AUTHREQ_CTX: msgID=401.8, function=TCCAccessPreflight, service=kTCCServiceListenEvent, preflight=yes, client=/Users/someone/.vmmate/x/wine"},
        {"processImagePath": "/x/wine", "messageType": "Fault", "subsystem": "com.apple.defaults", "eventMessage": "Couldn't read values in 0x1234"},
        {"processImagePath": "/x/wine", "messageType": "Error", "subsystem": "com.apple.TCC", "eventMessage": "TCCAccessRequest_block_invoke: Connection invalid"},
        {"processImagePath": "/kernel", "eventMessage": "AGX: GPU restart (timeout)"},
    ]
    lrows, meta = unified_log(time.time() - 600, runner=lambda cmd: [json.dumps(e) for e in evs] + ["garbage"])
    got = sorted((r["category"], r["process"], r["count"], r["detail"]) for r in lrows)
    assert ("sandbox-deny-ours", "wine", 2, "Sandbox: wine deny(_) file-read-data /Users/USER/Library/Fonts/...") in got, got
    assert ("sandbox-deny-on-our-files", "ecosystemd", 1, "Sandbox: ecosystemd deny(_) file-read-data /Users/USER/.vmmate/libexec/...") in got, got
    assert ("tcc-prompt-risk", "tccd", 1, "AUTHREQ_CTX: msgID=N.7, function=TCCAccessRequest, service=kTCCServiceListenEvent, preflight=no, client=/Users/USER/.vmmate/x/wine") in got, got
    assert ("tcc-info", "tccd", 1, "AUTHREQ_CTX: msgID=N.8, function=TCCAccessPreflight, service=kTCCServiceListenEvent, preflight=yes, client=/Users/USER/.vmmate/x/wine") in got, got
    assert ("tcc-info", "tccd", 1, "AUTHREQ_SUBJECT: msgID=1.2, subject=/Users/USER/.vmmate/libexec/envhost-H,") in got, got
    assert ("tcc-info", "wine", 1, "TCCAccessRequest_block_invoke: Connection invalid") in got, got
    assert ("gpu-restart/timeout", "kernel", 1, "AGX: GPU restart (timeout)") in got, got
    assert ("log-fault", "wine", 1, "Couldn't read values in 0x_") in got, got
    assert meta["lines"] == 10 and 590 < meta["window_s"] <= 601, meta
    assert not any("someone" in r["detail"] for r in lrows)
    # since(): what harnesses commit into result JSON carries no home path, pid or incident id
    import tempfile
    with tempfile.TemporaryDirectory() as td:
        src, dest = os.path.join(td, "src"), os.path.join(td, "store")
        os.makedirs(src)
        shutil.copyfile(here, os.path.join(src, "wine-2026-10-27-100035.ips"))
        # generic target names need the hashed name or a target/ path
        assert is_ours({"name": "bench"}, {"procName": "bench", "procPath": os.path.join(REPO, "target", "debug", "bench")}, {"bench"})
        assert not is_ours({"name": "bench"}, {"procName": "bench", "procPath": "/Users/x/Downloads/bench"}, {"bench"})
        assert is_ours({"name": "bench-0123456789abcdef"}, {"procName": "bench-0123456789abcdef"}, {"bench"})
        res = since(1793091635 - 100, 1793091635 + 100, src=[src], dest=dest)
        blob = json.dumps(res)
        assert res and res[0]["process"] == "wine" and "error" not in res[0], res
        assert "/Users/" not in blob and '"pid"' not in blob and '"incident"' not in blob, blob
        assert not os.path.isabs(res[0]["report"]), res
        # a crash the handler kept from ReportCrash (nocrash.sh): no .ips, a report of ours
        hd = os.path.join(td, "host-crashes")
        os.makedirs(hd)
        empty = os.path.join(td, "empty")
        os.makedirs(empty)
        t = time.time()
        assert since(t - 10, src=[empty], dest=dest, host_dirs=[hd]) == []
        with open(os.path.join(hd, "20261111-120000-1a2b-0-host.txt"), "w") as f:
            f.write("vmmate host crash report\nProcess: 1a2b /eng/bin/wine\n"
                    "Host exception: EXC_CRASH (type 10), signal 6 SIGABRT, original exception 0\n"
                    "Executable: /eng/bin/wine\n\nCrashed thread:\n  pc 0x1 lr 0x2\n"
                    "    0 0x0000000194761650 libsystem_kernel.dylib + 0x9650\n"
                    "    1 0x00000001025e841c ntdll.so + 0x41c\n\nImages:\n")
        res = since(t - 10, src=[empty], dest=dest, host_dirs=[hd])
        assert len(res) == 1 and res[0]["process"] == "wine" and res[0]["exception"] == "EXC_CRASH/SIGABRT", res
        assert res[0]["top"] == ["libsystem_kernel.dylib + 0x9650", "ntdll.so + 0x41c"], res
        assert host_reports(t - 10, pids={0x1a2b}, dirs=[hd]) and not host_reports(t - 10, pids={7}, dirs=[hd])
        assert not host_reports(t + 60, dirs=[hd])
        # a fault-injecting cargo test's own crash is test-injected: kept by host_reports, left out of since()
        with open(os.path.join(hd, "20261111-120001-1a2c-0-host.txt"), "w") as f:
            f.write("vmmate host crash report\nProcess: 1a2c /x/targets/l/debug/deps/vmmate_x86-0123456789abcdef\n"
                    "Host exception: EXC_BAD_ACCESS (type 1), signal 11 SIGSEGV\n\nCrashed thread:\n  pc 0x1\n\n")
        assert [h["test_injected"] for h in host_reports(t - 10, dirs=[hd])] == [False, True]
        assert len(since(t - 10, src=[empty], dest=dest, host_dirs=[hd])) == 1
        assert not test_injected("/x/target/debug/vmmate") and not test_injected("/x/deps/wine")
    print("mac-crashes selftest: ok")


# ---------------------------------------------------------------------------------------------

def main(argv):
    import argparse
    if argv[:1] == ["--selftest"]:
        selftest()
        return 0
    ap = argparse.ArgumentParser(prog="mac-crashes.py", description=__doc__.split("\n")[0])
    ap.add_argument("cmd", choices=["collect", "list", "symbolicate", "triage", "health"])
    ap.add_argument("report", nargs="?")
    ap.add_argument("--since")
    ap.add_argument("--until")
    ap.add_argument("--pid", type=int, action="append", default=[])
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--markdown", action="store_true")
    ap.add_argument("--src", action="append", default=None,
                    help="report folders (default: ~/Library/Logs/DiagnosticReports and /Library/...)")
    ap.add_argument("--dest", default=STORE)
    ap.add_argument("--wait", type=float, default=0.0,
                    help="collect: poll up to N s for reports ReportCrash has not written yet")
    ap.add_argument("--all-threads", action="store_true")
    ap.add_argument("--no-log", action="store_true", help="health: skip the unified log")
    ap.add_argument("--log-cap", default="1h", help="health: most unified log read (default 1h)")
    ap.add_argument("--symbolicate", action="store_true", help="collect/list: resolve frames")
    a = ap.parse_args(argv)
    since, until = parse_time(a.since), parse_time(a.until)
    a.src = a.src or [REPORTS, SYS_REPORTS]
    pids = set(a.pid)
    if a.cmd in ("collect", "list"):
        if a.cmd == "collect":
            recs = collect(a.src, a.dest, since, until, pids)
            deadline = time.time() + a.wait
            while a.wait and time.time() < deadline and not recs:
                time.sleep(1)
                recs = collect(a.src, a.dest, since, until, pids)
        else:
            recs = list_store(a.dest, since, until, pids)
        if a.symbolicate:
            for r in recs:
                try:
                    _, h, b = load_report(r["path"], a.dest)
                    symbolicate(b, a.dest)
                    s = summarize(h, b, r["path"])
                    r["frames"], r["signature"] = s["frames"], s["signature"]
                except SystemExit:
                    pass
        if a.json:
            print(json.dumps(recs, indent=1, sort_keys=True))
        else:
            for r in recs:
                print(line(r))
        return 0
    if a.cmd == "symbolicate":
        if not a.report:
            sys.exit("mac-crashes: symbolicate <incident|path>")
        p, h, b = load_report(a.report, a.dest)
        found = symbolicate(b, a.dest, a.all_threads)
        if a.json:
            print(json.dumps({"summary": summarize(h, b, p), "binaries": found}, indent=1))
            return 0
        print(line(summarize(h, b, p)))
        for nm, path in found.items():
            print(f"  binary {nm}: {path or 'not found (no matching UUID)'}")
        images = b.get("usedImages") or []
        threads = b.get("threads") or []
        show = range(len(threads)) if a.all_threads else [faulting_thread(b)[0]]
        if b.get("lastExceptionBacktrace"):
            print("last exception backtrace:")
            for i, fr in enumerate(b["lastExceptionBacktrace"][:40]):
                print(f"  {i:2} {frame_text(fr, images)}")
        for ti in show:
            if ti is None:
                continue
            t = threads[ti]
            print(f"thread {ti}{' (crashed)' if t.get('triggered') else ''} {t.get('name') or t.get('queue') or ''}")
            for i, fr in enumerate((t.get("frames") or [])[:40]):
                print(f"  {i:2} {frame_text(fr, images)}")
        return 0
    if a.cmd == "health":
        cap = time.time() - parse_time(a.log_cap)
        rows, meta = health(since, a.src, a.dest, not a.no_log, cap)
        if a.json:
            print(json.dumps({"meta": meta, "rows": rows}, indent=1))
        else:
            print_health(rows, meta)
        return 0
    if a.cmd == "triage":
        rows = triage(a.dest, since)
        if a.json:
            print(json.dumps(rows, indent=1))
        else:
            print("| # | process | exception | top frames | count | first | last |")
            print("|---|---|---|---|---|---|---|")
            for i, g in enumerate(rows, 1):
                fr = " < ".join(g["frames"]) or "-"
                exc = "/".join(x for x in (g["exception"], g["signal"]) if x)
                print(f"| {i} | {g['process']} | {exc} | {fr} | {g['count']} | {(g['first'] or '')[:16]} | {(g['last'] or '')[:16]} |")
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
