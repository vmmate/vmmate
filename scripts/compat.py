#!/usr/bin/env python3 -I
"""Compatibility + performance suite: real Windows apps and games, vmmate vs CrossOver.

For each app in tests/compat/apps.json:
  download (pinned to the publisher's sha256, refused otherwise) -> extract on the Mac
  (zip, safe paths only) -> env_create -> install (kind "7z-sfx": vmmate unpacks the 7-Zip
  SFX itself, hash-pinned, without running it) -> optional setup (installer / msiexec,
  inside the sandbox) -> launch -> wait for the main window -> measure -> screenshot ->
  close -> env_destroy.  CLI apps are run to completion and their output is matched.

Measured per app: static import gaps (`check_imports`, before launch: missing DLLs/symbols,
wrong-arch DLLs, API sets without host, cycles), time from launch to main window, CPU seconds used to get there, idle
CPU % over 10 s once the environment has quiesced (settle_s: launch -> quiet, at most 30 s
after paint) and memory footprint, both over every process of the
environment (app, Wine services, wineserver, launcher: `status` usage), gap reports,
whether the screenshot has real content (not a blank surface), clean close.

Both engines run through the same vmmate sandbox and tools, so numbers are comparable.
CrossOver is for comparison only: it is a reference column, never shipped.

Usage:
  scripts/compat.py run [--engine openwine|crossover] [--allow-desktop] [--base NAME] [--services lean|wine|rust]
                       [--trace CHANNELS] [app-id ...]
  scripts/compat.py report [engine-label]   # latest results -> docs/compat/README.md
  scripts/compat.py selftest                # the controller preflight and stale-DLL check on fixtures
  scripts/compat.py selftest-fetch          # pure offline unit test of fetch()'s X9 mirror fallback
Exit 0 if the run completed (individual app verdicts are data, not failures).
"""
import base64
import hashlib
import json
import os
import re
import secrets
import stat
import subprocess
import sys
import time
import zipfile
import zlib
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import testconsent  # noqa: E402
import vmshare  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# COMPAT_VMM: a staged controller (its <target>/<triple>/release helpers beside it) instead of this checkout's build,
# which is in cargo's target dir: CARGO_TARGET_DIR when set (a relative one from ROOT, where check.sh runs cargo)
VMM = os.environ.get("COMPAT_VMM") or os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "release", "vmmate")
MANIFEST = os.path.join(ROOT, "tests/compat/apps.json")
HOME = os.path.expanduser("~/.vmmate")
CACHE = vmshare.SCRIPT_CACHE  # outside the data folder (agents' installs never read inside it)
RESULTS = os.path.join(HOME, "compat")
DOCS = os.path.join(ROOT, "docs/compat")
# win64-v2-full-strip2: base_refresh of win64-v2-full-strip for vmm5 (stripped PE copies, engine font paths).
# Native engines and bases by default (2026-10-16 native-only directive); Rosetta engines only
# when VMMATE_WINE_APP names one.
DEFAULT_BASE = {"openwine": "win64-ref1-full", "crossover": "vmmbase"}
# Which Wine services environments start (env_create `services`): None = VMMate's
# default (lean); "wine" = Wine's defaults. Set by --services.
SERVICES = None
# Wine debug channels passed to every run/launch (`--trace`, e.g. the service trace of
# docs/designs/rust-services.md phase 1); each result lists its runs (`trace_runs`), whose
# engine.log under ~/.vmmate/runs/<run>/record/ holds the output.
TRACE = None

_MAC_CRASHES = None


def mac_crashes_since(t0, until=None, wait=0.0):
    """macOS crash reports ("quit unexpectedly") of our host processes since `t0` (epoch s):
    copied to ~/.vmmate/crash/mac and summarized (scripts/mac-crashes.py). Matched by process
    name and time only: a unit running in parallel can see another's. [] when none."""
    global _MAC_CRASHES
    try:
        if _MAC_CRASHES is None:
            import importlib.util
            spec = importlib.util.spec_from_file_location(
                "mac_crashes", os.path.join(os.path.dirname(os.path.abspath(__file__)), "mac-crashes.py"))
            _MAC_CRASHES = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(_MAC_CRASHES)
        return _MAC_CRASHES.since(t0, until, wait=wait)
    except Exception as e:  # noqa: BLE001 - diagnostics never fail a result
        return [{"error": f"mac-crashes: {e}"}]


def trace_arg():
    return {"trace": TRACE} if TRACE else {}


def locale_arg(app):
    """An app that fails on a region it does not list runs with a pinned locale (`locale`)."""
    return {"locale": app["locale"]} if app.get("locale") else {}
SEVERE = {"unhandled_exception", "engine_failure", "bad_executable", "missing_dll"}


class SessionError(RuntimeError):
    """The controller session cannot answer: it exited, a call outlived its bound (`timeout`), or the
    caller asked to stop (`stop`)."""


class DesktopRefused(RuntimeError):
    """A session for an engine whose windows are real Mac windows, asked for without allow_desktop."""


# engines whose every window is a real Mac window (no headless display)
DESKTOP_ENGINES = ("crossover", "winehq")


def desktop_refusal(engines, allow, prog):
    """The refusal message (exit 2) for a command line whose engines open real Mac windows, or None."""
    real = [e for e in engines if e in DESKTOP_ENGINES]
    if not real or allow:
        return None
    return (f"{prog}: refusing to open windows on the Mac's screen (the {', '.join(real)} arm has only real Mac"
            " windows); --allow-desktop runs it anyway (a person at the Mac, or a deliberate comparison arm)")


def display_refusal(display, allow, prog):
    """The refusal message (exit 2) for a vmmate run on a display other than headless (real Mac windows: an app's
    own error box lands on the user's screen) without --allow-desktop, or None."""
    if display in (None, "headless") or allow:
        return None
    return (f"{prog}: refusing to open windows on the Mac's screen (--display {display}); --allow-desktop runs it"
            " anyway (a person at the Mac)")


class Session:
    """A `vmmate mcp` controller over stdio. By default a call waits for its answer however long it
    takes (installs, long launches). `timeout` (seconds per call) and `stop` (a callable polled about
    once a second, e.g. unitrun.stopping) bound it: the call raises SessionError instead of blocking
    forever (2026-10-17: a runner blocked with no bound held the host gpu-tests lock for 11 hours).
    A session whose call raised is unusable (an answer may still be in flight): close it."""

    def __init__(self, engine, err_path, timeout=None, stop=None, argv=None, allow_desktop=False, extra_env=None):
        # A CrossOver or WineHQ controller opens real Mac
        # windows, so every caller says so explicitly; refused before any process starts
        if engine in DESKTOP_ENGINES and not allow_desktop:
            raise DesktopRefused(f"refusing a {engine} session: its windows open on the Mac's screen; pass"
                                 " allow_desktop=True (the caller's --allow-desktop) for a deliberate comparison arm")
        env = dict(os.environ, VMMATE_ENGINE=engine)
        if extra_env:
            env.update(extra_env)
        # Measurements (hotspots, x86-coverage, compat) compare cold runs: no warm session unless
        # the caller sets the window itself.
        env.setdefault("VMMATE_WARM_SESSION_S", "0")
        env.setdefault("VMMATE_CALL_FORWARD", "0")  # cold and in-process on purpose
        # the virtual display clock (benchmarks' vsync off): a default flip of the
        # controller's VMMATE_VSYNC (real) never caps a measured run
        env.setdefault("VMMATE_VSYNC", "off")
        with open(err_path, "a") as err:
            self.p = subprocess.Popen(argv or [VMM, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=err, env=env)
        self.vmm, self.env = (argv or [VMM])[0], env
        self.n, self.timeout, self.stop, self.buf, self.broken = 0, timeout, stop, b"", False
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": "compat", "version": "0"}})

    def _readline(self):
        """One line of the controller's stdout, bounded by `timeout` and `stop` (select on the raw
        pipe: a buffered readline cannot be bounded)."""
        import select
        deadline = None if self.timeout is None else time.monotonic() + self.timeout
        fd = self.p.stdout.fileno()
        stop = self.stop
        while b"\n" not in self.buf:
            wait = 1.0 if (self.stop or deadline is not None) else None
            if deadline is not None:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise SessionError(f"vmmate mcp did not answer within {self.timeout} s")
                wait = min(wait, left)
            try:
                ready, _, _ = select.select([fd], [], [], wait)
            except InterruptedError:
                continue
            if not ready:
                # a stop counts only while nothing is coming (an answer already there is read)
                if stop and stop():
                    raise SessionError("stopped while waiting for vmmate mcp")
                continue
            chunk = os.read(fd, 1 << 16)
            if not chunk:
                return b""
            self.buf += chunk
        line, _, self.buf = self.buf.partition(b"\n")
        return line + b"\n"

    def rpc(self, method, params):
        if self.broken:
            raise SessionError("vmmate mcp session is unusable after an earlier failed call")
        self.n += 1
        msg = json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n"
        try:
            self.p.stdin.write(msg.encode())
            self.p.stdin.flush()
            line = self._readline()
        except (SessionError, OSError) as e:
            self.broken = True
            raise SessionError(str(e)) from e
        if not line:
            self.broken = True
            raise SessionError("vmmate mcp exited")
        return json.loads(line)

    def cleanup_call(self, tool, timeout=60, **args):
        """A call made while stopping (env_destroy at the end of a run): not cut short by `stop`,
        bounded by `timeout` instead."""
        saved = (self.stop, self.timeout)
        self.stop, self.timeout = None, timeout if self.timeout is None else min(self.timeout, timeout)
        try:
            return self.call(tool, **args)
        finally:
            self.stop, self.timeout = saved

    # what a call's own bound (`timeout_ms`) may take beyond it: the controller stops the program at its
    # timeout and then stops the environment before it answers
    CALL_SLACK_S = 180

    def call(self, tool, **args):
        vmshare.share_for(self.vmm, tool, args, self.env)
        # A call with its own timeout_ms gets at least that plus the slack: the session's per-call bound
        # never cuts a call that would end by itself (hyg2, 2026-11-02: a 900 s run under a 900 s session
        # bound broke the session first, so env_destroy was never sent and the environment's processes
        # outlived their wineserver).
        saved = self.timeout
        t = args.get("timeout_ms")
        if saved is not None and isinstance(t, (int, float)) and not isinstance(t, bool):
            self.timeout = max(saved, t / 1000 + self.CALL_SLACK_S)
        try:
            r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        finally:
            self.timeout = saved
        return (not r["isError"]), r.get("structuredContent") or {}, r

    def close(self, grace=120):
        """End the controller: stdin closed (its normal exit), then, if it is still running after
        `grace` seconds (a stuck or abandoned call), SIGTERM and SIGKILL. The controller is our own
        child and does no GPU work itself (Wine processes run in their own sessions), so a kill
        cannot wedge the GPU (the hang concerns processes in a GPU wait)."""
        if self.broken:
            grace = min(grace, 5)  # a call was abandoned: do not wait long for its answer
        try:
            self.p.stdin.close()
        except OSError:
            pass
        # SIGTERM: the controller stops its live environments before it exits (hyg2): give it the time
        for sig, wait in ((None, grace), ("term", 45), ("kill", 10)):
            if sig == "term":
                self.p.terminate()
            elif sig == "kill":
                self.p.kill()
            try:
                self.p.wait(timeout=wait)
                break
            except subprocess.TimeoutExpired:
                continue
        try:
            self.p.stdout.close()
        except OSError:
            pass


def set_user_env(prefix, name, value):
    """HKCU\\Environment `name`=`value` in a stopped environment's user.reg (Wine builds every new
    process's environment from it): a per-environment variable without a launch option."""
    with open(os.path.join(prefix, "user.reg"), "a") as f:
        f.write(f'\n[Environment] {int(time.time())}\n"{name}"="{value}"\n')


# ---------- download + extract (host side, never executes anything) ----------

def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


MIRROR_PROBE_TIMEOUT_S = 20
MIRROR_COPY_TIMEOUT_S = 900
_MIRROR_STALLED = []  # a probe or copy timed out once: skip the mirror for the rest of this process (row 704 L2)

_MIRROR_PROBE_CODE = """
import json, os, stat, sys
mdir, name = sys.argv[1], sys.argv[2]
try:
    st = os.lstat(mdir)
except FileNotFoundError:
    print(json.dumps({"why": "absent"}))
    sys.exit(0)
except OSError as e:
    print(json.dumps({"why": f"stat failed: {e}"}))
    sys.exit(0)
if not stat.S_ISDIR(st.st_mode):
    print(json.dumps({"why": "mirror entry is not a directory"}))
    sys.exit(0)
if name and "/" not in name and name not in (".", ".."):
    exact = os.path.join(mdir, name)
    try:
        est = os.lstat(exact)
    except OSError:
        est = None
    if est is not None and stat.S_ISREG(est.st_mode):
        print(json.dumps({"src": exact}))
        sys.exit(0)
try:
    entries = sorted(os.listdir(mdir))
except OSError as e:
    print(json.dumps({"why": f"listdir failed: {e}"}))
    sys.exit(0)
regs, links = [], 0
for e in entries:
    if e.startswith("."):
        continue
    p = os.path.join(mdir, e)
    try:
        est = os.lstat(p)
    except OSError:
        continue
    if stat.S_ISREG(est.st_mode):
        regs.append(p)
    elif stat.S_ISLNK(est.st_mode):
        links += 1
if len(regs) == 1:
    print(json.dumps({"src": regs[0]}))
elif len(regs) > 1:
    print(json.dumps({"why": f"multiple candidates ({len(regs)}) in mirror dir"}))
elif links:
    print(json.dumps({"why": "only symlink(s) in mirror dir (ignored)"}))
else:
    print(json.dumps({"why": "no regular file in mirror dir"}))
"""


DEFAULT_BULK_ROOT = ""


def _dl_mirror():
    """Mirror root for pinned downloads: VMMATE_DL_MIRROR if set (empty or '0' disables),
    else <VMMATE_BULK_ROOT>/downloads/vmmate-scripts-dl when VMMATE_BULK_ROOT is set, else None."""
    v = os.environ.get("VMMATE_DL_MIRROR")
    if v is not None:
        return None if v in ("", "0") else v
    bulk = os.environ.get("VMMATE_BULK_ROOT", DEFAULT_BULK_ROOT).strip()
    return os.path.join(bulk, "downloads", "vmmate-scripts-dl") if bulk else None


def _run_bounded(argv, timeout):
    """Run argv with a wall-clock timeout; on timeout SIGKILL and return without waiting
    (a child wedged in uninterruptible I/O on an unplugged/stuck external disk must not hang us)."""
    p = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        out, err = p.communicate(timeout=timeout)
        return p.returncode, out, err, False
    except subprocess.TimeoutExpired:
        try:
            p.kill()
        except OSError:
            pass
        for pipe in (p.stdout, p.stderr):
            try:
                if pipe:
                    pipe.close()
            except OSError:
                pass
        return None, "", "", True


def _try_mirror(sha, name, tmp):
    """Try copying a pinned download from the X9 mirror into tmp and checking its sha256.
    Returns (True, None) on verified copy, (False, None) when the mirror is disabled,
    or (False, reason) on any miss, mismatch, error or timeout."""
    root = _dl_mirror()
    if not root:
        return False, None
    if _MIRROR_STALLED:
        return False, f"mirror skipped for this run ({_MIRROR_STALLED[0]})"
    if not sha or "/" in sha or sha in (".", ".."):
        return False, "invalid sha256"
    mdir = os.path.join(os.path.abspath(root), sha)
    try:
        rc, out, err, timed_out = _run_bounded(
            [sys.executable, "-I", "-c", _MIRROR_PROBE_CODE, mdir, name], MIRROR_PROBE_TIMEOUT_S)
    except OSError as e:
        return False, f"probe failed: {e}"
    if timed_out:
        _MIRROR_STALLED.append(f"probe timed out after {MIRROR_PROBE_TIMEOUT_S} s")
        return False, _MIRROR_STALLED[-1]
    if rc != 0:
        return False, f"probe exit {rc}: {(err or out).strip()[:200]}"
    try:
        info = json.loads(out)
    except ValueError:
        return False, f"probe bad output: {out.strip()[:200]}"
    src = info.get("src")
    if not src:
        return False, info.get("why") or "not found"
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    except OSError as e:
        return False, f"could not clear temp file: {e}"
    try:
        rc, out, err, timed_out = _run_bounded(["/bin/cp", src, os.path.abspath(tmp)], MIRROR_COPY_TIMEOUT_S)
    except OSError as e:
        return False, f"cp failed: {e}"
    if timed_out:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        _MIRROR_STALLED.append(f"copy timed out after {MIRROR_COPY_TIMEOUT_S} s")
        return False, _MIRROR_STALLED[-1]
    if rc != 0:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        return False, f"cp exit {rc}: {(err or out).strip()[:200]}"
    try:
        st = os.lstat(tmp)
        if not stat.S_ISREG(st.st_mode):
            os.unlink(tmp)
            return False, "copied entry is not a regular file"
        got = sha256_file(tmp)
    except OSError as e:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        return False, f"hash failed: {e}"
    if got != sha:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        return False, f"sha256 mismatch (got {got}, want {sha})"
    return True, None


def _curl_download(url, tmp):
    subprocess.run(["curl", "-fsSL", "--proto", "=https", "--proto-redir", "=https", "-o", tmp, url], check=True)


def fetch(app):
    name = os.path.basename(app["url"].split("?")[0]).replace("%20", " ")
    d = vmshare.script_cache("dl", app["sha256"])
    path = os.path.join(d, name)
    if os.path.isfile(path) and sha256_file(path) == app["sha256"]:
        return path
    os.makedirs(d, exist_ok=True)
    for e in os.scandir(d):
        try:
            if e.name.endswith(".part") and e.is_file(follow_symlinks=False) and time.time() - e.stat(follow_symlinks=False).st_mtime > 86400:
                os.remove(e.path)
        except OSError:
            pass
    tmp = f"{path}.{os.getpid()}-{secrets.token_hex(4)}.part"
    try:
        ok, why = _try_mirror(app["sha256"], name, tmp)
        if ok:
            os.replace(tmp, path)
            print(f"fetch: {name} from the X9 mirror", flush=True)
            return path
        if why:
            print(f"fetch: {name} mirror skipped ({why}); falling back to curl", flush=True)
        _curl_download(app["url"], tmp)
        got = sha256_file(tmp)
        if got != app["sha256"]:
            raise RuntimeError(f"sha256 mismatch for {name}: got {got}, publisher says {app['sha256']}")
        os.replace(tmp, path)
        return path
    except Exception:
        if os.path.isfile(path) and sha256_file(path) == app["sha256"]:
            return path
        raise
    finally:
        try:
            os.remove(tmp)
        except OSError:
            pass


def unpacked(out, tree):
    """Whether `out` holds a finished unpack: its `.ok` marker AND the unpacked `tree` (a
    non-empty folder). A marker whose folder was deleted (disk cleanup) is stale: it is removed
    and the caller unpacks again instead of installing from a missing path."""
    if not os.path.isfile(out + ".ok"):
        return False
    if os.path.isdir(tree) and not os.path.islink(tree):
        with os.scandir(tree) as entries:
            if any(entries):
                return True
    try:
        os.remove(out + ".ok")
    except FileNotFoundError:
        pass  # another run removed it first
    return False


def extract(app, zpath):
    # `unpack_as`: share another manifest entry's unpacked tree (same download, another
    # way to run it), e.g. a benchmark's client launched without its launcher.
    out = vmshare.script_cache("x", app.get("unpack_as", app["id"]) + "-" + app["sha256"][:12])
    if unpacked(out, out):
        return out
    real_out = os.path.realpath(out)
    with zipfile.ZipFile(zpath) as z:
        for m in z.infolist():
            mode = m.external_attr >> 16
            if stat.S_ISLNK(mode):
                continue  # never materialise links from a download
            # Some Windows-made zips separate with '\' (Paint.NET 5.1 portable: Bundled\...,
            # Resources\...): a separator there, not a file-name character.
            name = m.filename.replace("\\", "/")
            target = os.path.realpath(os.path.join(out, name))
            if not (target == real_out or target.startswith(real_out + os.sep)):
                raise RuntimeError(f"unsafe path in zip: {m.filename!r}")
            if name.endswith("/"):
                os.makedirs(target, exist_ok=True)
                continue
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with z.open(m) as src, open(target, "wb") as dst:
                while b := src.read(1 << 20):
                    dst.write(b)
    open(out + ".ok", "w").close()
    return out


def extract_inno(app, exe):
    """Inno Setup installer unpacked on the Mac by innoextract (Homebrew), never run: its
    `app` tree (the files the installer would copy to {app}) is what gets installed. The
    installer is hash-pinned like any download; links and paths outside the output are
    refused afterwards. `unpack_as` shares another entry's tree, as in extract()."""
    out = vmshare.script_cache("x", app.get("unpack_as", app["id"]) + "-" + app["sha256"][:12])
    if unpacked(out, os.path.join(out, "app")):
        return os.path.join(out, "app")
    tool = next((p for p in ("/opt/homebrew/bin/innoextract", "/usr/local/bin/innoextract") if os.path.isfile(p)), None)
    if not tool:
        raise RuntimeError("innoextract not found (brew install innoextract)")
    os.makedirs(out, exist_ok=True)
    subprocess.run([tool, "-s", "-d", out, exe], check=True)
    real_out = os.path.realpath(out)
    for root, dirs, files in os.walk(out):
        for n in dirs + files:
            p = os.path.join(root, n)
            if os.path.islink(p) or not os.path.realpath(p).startswith(real_out + os.sep):
                raise RuntimeError(f"unsafe entry from innoextract: {p}")
    if not os.path.isdir(os.path.join(out, "app")):
        raise RuntimeError("innoextract produced no app/ tree")
    open(out + ".ok", "w").close()
    return os.path.join(out, "app")


# VMMate's `install` copies at most ARTIFACT_CAP (2 GiB) per call (runtime.rs). A bigger
# extracted tree (the FFXIV benchmark: 4.6 GB, no file over 2 GB) goes in per child.
INSTALL_CAP = 2 << 30


def tree_bytes(path):
    if os.path.isfile(path):
        return os.path.getsize(path)
    return sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(path) for f in fs)


def install_tree(s, eid, src, dest):
    """`install` src at dest, splitting a tree over INSTALL_CAP into per-child calls."""
    if os.path.isfile(src) or tree_bytes(src) <= INSTALL_CAP:
        return s.call("install", env=eid, path=src, dest=dest)
    ok, out, raw = True, {}, None
    for name in sorted(os.listdir(src)):
        ok, out, raw = install_tree(s, eid, os.path.join(src, name), dest + "\\" + name)
        if not ok:
            break
    return ok, out, raw


# ---------- measurements ----------

def find_exe(drive_c, name, under=None, prefer=None):
    want = name.lower()
    hits = []
    for root, dirs, files in os.walk(drive_c):
        # Per-user installers (MSI ALLUSERS="", Squirrel, ...) land under users\<name>\AppData.
        if root == drive_c:  # only Windows and our own folder at the top: the Windows user is called vmmate too
            dirs[:] = [d for d in dirs if d.lower() not in ("windows", "vmmate")]
        for f in files:
            if f.lower() == want:
                p = os.path.join(root, f)
                if under and os.path.basename(root).lower() != under.lower():
                    continue
                hits.append(p)
    if not hits:
        return None
    hits.sort(key=lambda p: (0 if prefer and prefer.lower() in p.lower() else 1, len(p)))
    rel = os.path.relpath(hits[0], drive_c)
    return "C:\\" + rel.replace("/", "\\")


def procs_with_cwd_under(path):
    """PIDs of this user's processes whose working directory is inside `path` (leak check)."""
    out = subprocess.run(["lsof", "-a", "-d", "cwd", "-u", str(os.getuid()), "-Fpn"], capture_output=True, text=True).stdout
    pids, pid = [], None
    for line in out.splitlines():
        if line.startswith("p"):
            pid = int(line[1:])
        elif line.startswith("n") and (line[1:] == path or line[1:].startswith(path + "/")):
            pids.append(pid)
    return pids


def group_cpu_s(pgid):
    """CPU seconds (user+sys) of every live process in the process group."""
    out = subprocess.run(["ps", "-A", "-o", "pgid=,time="], capture_output=True, text=True).stdout
    total = 0.0
    for line in out.splitlines():
        parts = line.split()
        if len(parts) != 2 or parts[0] != str(pgid):
            continue
        t = parts[1]
        mins, secs = t.split(":", 1) if ":" in t else ("0", t)
        hrs = 0
        if "-" in mins:
            mins = mins.split("-")[-1]
        total += hrs * 3600 + int(mins) * 60 + float(secs)
    return total


def usage_fields(u):
    """Result fields from `status` usage (every process of the environment, see usage.rs):
    footprint = phys_footprint (Activity Monitor "Memory"), idle CPU over the interval."""
    if not u:
        return {}
    roles = u.get("roles", {})
    out = {
        "footprint_mb": round(u["footprint_bytes"] / 1e6),
        "footprint_roles_mb": {k: round(v["footprint_bytes"] / 1e6) for k, v in roles.items()},
        "env_procs": u.get("processes"),
        "env_procs_roles": {k: v["processes"] for k, v in roles.items()},
        "x86_64_procs": u.get("x86_64_processes"),
        "rss_sum_mb": round(u["resident_bytes"] / 1e6),
    }
    if "services" in u:
        # Per Wine service process (program + arguments), largest first.
        out["services_mb"] = [[sv["program"], round(sv["footprint_bytes"] / 1e6, 1)] for sv in u["services"]]
    if "interval_cpu_pct" in u:
        out["idle_cpu_pct"] = u["interval_cpu_pct"]
        out["idle_cpu_roles"] = {k: v.get("interval_cpu_pct") for k, v in roles.items()}
        # Where the idle CPU goes: the busiest processes (any role) above 0.5 %.
        out["idle_top"] = [[p.get("program") or p.get("role"), p["interval_cpu_pct"]]
                           for p in u.get("top", []) if (p.get("interval_cpu_pct") or 0) >= 0.5][:4]
    return out


# Idle CPU is measured once the environment has quiesced, not at a fixed time after first
# paint: Firefox keeps 1-4 cores busy for 5-10 s after its window paints (content
# and utility processes start, session restore), so a 5 s window 3 s after paint read
# 32 % for an app that idles at ~1-2 %. Settle: 2 s windows until one is quiet (below
# QUIET_PCT, or steady: within 25 % of the previous one and below one core, e.g. a game's
# render loop) or SETTLE_MAX_S passes; then idle CPU over IDLE_MS.
SETTLE_STEP_MS = 2000
SETTLE_MAX_S = 30
QUIET_PCT = 10.0
IDLE_MS = 10000
# How long after launch a blank client area is still waited on for real content (check_gui).
CONTENT_S = 75


def is_alive(s, eid):
    """The environment's app run is still live (not exited or quiesced)."""
    ok, st, _ = s.call("status", env=eid)
    live = (st.get("status") or [{}])[0] if ok else {}
    return live.get("live_run") is not None and live.get("state") not in ("exited", "quiesced")
# A non-game app still above QUIET_PCT after the idle window gets a second window IDLE_LATE_S
# later (idle_late_cpu_pct): Mission Planner's background JIT runs 60-90 % of a core for 1-2
# minutes after its window (longer under load) and "settles" as steady, then idles at ~10 %
# (idle-CPU lane). The late window tells a start-up tail from a steady cost.
IDLE_LATE_S = 30
# Idle-CPU regression gate (`idle_gate`): an app is flagged when its idle CPU (the lower of the
# two windows) exceeds the median of its last IDLE_HISTORY results by more than both
# IDLE_GATE_PCT percent and IDLE_GATE_POINTS points. Loads are kept next to each value: the
# machine is shared, so a flag at a much higher load is reported as such, not suppressed.
IDLE_HISTORY = 5
IDLE_GATE_PCT = 50.0
IDLE_GATE_POINTS = 5.0


def idle_value(r):
    """The idle CPU an app is judged by: its late window when it had one (the start-up tail
    ended), else the settled window."""
    vals = [v for v in (r.get("idle_cpu_pct"), r.get("idle_late_cpu_pct")) if v is not None]
    return min(vals) if vals else None


def idle_gate(prev, r):
    """(history, gate) for result `r` given the app's previous latest entry `prev`: history is the
    last IDLE_HISTORY [idle %, load, stamp] (newest last); gate is None or a dict saying by how
    much the idle CPU grew against the history's median."""
    hist = list((prev or {}).get("idle_history") or [])
    if not hist and prev and idle_value(prev) is not None:
        hist = [[idle_value(prev), prev.get("idle_load"), prev.get("updated")]]
    now = idle_value(r)
    gate = None
    if now is not None and hist:
        base = sorted(h[0] for h in hist)[len(hist) // 2]
        if now > base * (1 + IDLE_GATE_PCT / 100) and now - base > IDLE_GATE_POINTS:
            gate = {"idle_now": now, "idle_median_before": base, "load_now": r.get("idle_load"),
                    "loads_before": [h[1] for h in hist]}
    if now is not None:
        hist = (hist + [[now, r.get("idle_load"), r.get("updated")]])[-IDLE_HISTORY:]
    return hist, gate


def is_quiet(prev, cur):
    if cur < QUIET_PCT:
        return True
    return prev is not None and max(prev, cur) < 100 and abs(cur - prev) <= 0.25 * max(prev, cur)


def settle(s, eid, t0):
    """Wait for the environment to quiesce; result fields (settle_s from launch)."""
    t = time.monotonic()
    prev, windows = None, []
    while True:
        ok, st, _ = s.call("status", env=eid, interval_ms=SETTLE_STEP_MS)
        cur = (((st.get("status") or [{}])[0]).get("usage") or {}).get("interval_cpu_pct") if ok else None
        if cur is None:
            return {"settled": False}
        windows.append(cur)
        if is_quiet(prev, cur):
            return {"settled": True, "settle_s": round(time.monotonic() - t0, 2), "settle_cpu_pct": windows}
        if time.monotonic() - t >= SETTLE_MAX_S:
            return {"settled": False, "settle_s": round(time.monotonic() - t0, 2), "settle_cpu_pct": windows}
        prev = cur


def png_content(png):
    """(width, height, distinct colours in a sample, detail) for VMMate's RGB/filter-0 PNGs.
    detail = share of pixels (every 2nd row) that differ from their right neighbour: text,
    borders and controls produce plenty; an empty surface produces ~none, whatever its
    colour (a dark game menu is mostly black but full of edges)."""
    w, h = int.from_bytes(png[16:20], "big"), int.from_bytes(png[20:24], "big")
    data, i = b"", 8
    while i < len(png):
        n = int.from_bytes(png[i:i + 4], "big")
        if png[i + 4:i + 8] == b"IDAT":
            data += png[i + 8:i + 8 + n]
        i += 12 + n
    raw = zlib.decompress(data)
    row = 1 + 3 * w
    colours = set()
    step = max(1, (w * h) // 4096)
    for k in range(0, w * h, step):
        y, x = divmod(k, w)
        o = y * row + 1 + 3 * x
        colours.add(raw[o:o + 3])
    edges = total = 0
    for y in range(0, h, 2):
        line = raw[y * row + 1:(y + 1) * row]
        px = [line[j:j + 3] for j in range(0, len(line), 3)]
        edges += sum(1 for a, b in zip(px, px[1:]) if a != b)
        total += max(1, len(px) - 1)
    return w, h, len(colours), edges / max(1, total)


# ---------- one app ----------

def guest_profile(drive_c):
    """The environment's Windows user profile: vmmate (bases made since the vmmate engine's profile
    rename) or crossover (older bases, which keep it)."""
    users = os.path.join(drive_c, "users")
    return "crossover" if (os.path.isdir(os.path.join(users, "crossover"))
                           and not os.path.isdir(os.path.join(users, "vmmate"))) else "vmmate"


def guest_path(dest, drive_c):
    """A manifest's guest path with %USERPROFILE% expanded to the environment's profile folder."""
    return dest.replace("%USERPROFILE%", "C:\\users\\" + guest_profile(drive_c))


def run_app(s, app, base, outdir, gui=None):
    """Prepare a fresh environment for `app`, check it, destroy the environment. `gui`
    replaces `check_gui` (the benchmark launches cold and warm in one environment)."""
    r = {"id": app["id"], "name": app["name"], "category": app["category"], "toolkit": app["toolkit"],
         "display": app.get("display", "headless")}
    t_start = time.monotonic()
    try:
        src = fetch(app)
        if app["kind"] == "zip":
            src = extract(app, src)
        elif app["kind"] == "inno":
            src = extract_inno(app, src)
    except Exception as e:  # noqa: BLE001 - recorded as data
        r.update(verdict="not_run", reason=f"download: {e}")
        return r
    # An app may name the base it needs (e.g. "win64-v2-pro": Microsoft's .NET Framework 4.8
    # and MFC 4.2, scripts/base-pro.py); CrossOver runs keep their own bottle base.
    if app.get("base") and not base.startswith("vmm"):
        base = app["base"]
        r["base"] = base
    ok, env, raw = s.call("env_create", base=base, **({"services": SERVICES} if SERVICES else {}))
    if not ok:
        r.update(verdict="not_run", reason=f"env_create: {json.dumps(env)[:300]}")
        return r
    eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
    try:
        if app["kind"] == "7z-sfx":
            # 7-Zip SFX: VMMate unpacks it in Rust (hash-pinned), never runs the stub or its
            # RunProgram (PortableGit's post-install hangs under Rosetta).
            dest = f"C:\\apps\\{app['id']}"
            t = time.monotonic()
            ok, ins, _ = s.call("install", env=eid, path=src, dest=dest, unpack="7z", sha256=app["sha256"])
            r["unpack_s"] = round(time.monotonic() - t, 2)
            if ok:
                r["unpacked_files"] = ins.get("unpacked", {}).get("files")
        else:
            dest = f"C:\\apps\\{app['id']}" + ("" if app["kind"] in ("zip", "inno") else "\\" + os.path.basename(src))
            ok, ins, _ = install_tree(s, eid, src, dest)
        if not ok:
            r.update(verdict="fails", stage="install", reason=json.dumps(ins)[:400])
            return r
        # Extra hash-pinned downloads the app needs next to it (a game's data, e.g. the
        # Freedoom IWAD for a Doom engine): zip, extracted on the Mac, installed as
        # C:\apps\<extra id>.
        for extra in app.get("extras", []):
            try:
                xsrc = extract(extra, fetch(extra))
            except Exception as e:  # noqa: BLE001 - recorded as data
                r.update(verdict="not_run", reason=f"download {extra['id']}: {e}")
                return r
            ok, ins, _ = install_tree(s, eid, xsrc, f"C:\\apps\\{extra['id']}")
            if not ok:
                r.update(verdict="fails", stage="install", reason=f"{extra['id']}: " + json.dumps(ins)[:400])
                return r
        # Repo-tracked test inputs (a probe script, a sample image): copied in as-is.
        for f in app.get("files", []):
            ok, ins, _ = s.call("install", env=eid, path=os.path.join(ROOT, f["src"]), dest=guest_path(f["dest"], drive_c))
            if not ok:
                r.update(verdict="fails", stage="install", reason=f"{f['src']}: " + json.dumps(ins)[:400])
                return r
        # Runtimes the app needs (e.g. "webview2"): VMMate fetches the publisher's offline
        # installer on the Mac against its pin and installs it silently in the environment
        # (installers stay offline). The manifest naming a
        # dependency accepts its pin, also while approval is pending.
        for dep in app.get("deps", []):
            t = time.monotonic()
            ok, out, _ = s.call("install_dependency", env=eid, dependency=dep, allow_pending_pin=True, **locale_arg(app))
            r.setdefault("deps", {})[dep] = {"ok": ok, "s": round(time.monotonic() - t, 1),
                                             **({k: out.get(k) for k in ("sha256", "exit_code", "pin_status", "cached")} if ok else {"error": json.dumps(out)[:400]})}
            if not ok:
                r.update(verdict="fails", stage="dependency", reason=f"{dep}: " + json.dumps(out)[:400])
                return r
        if "setup" in app:
            st = app["setup"]
            if st.get("msi"):
                exe, args = "C:\\windows\\system32\\msiexec.exe", ["/i", dest, "/qn"]
            elif st.get("exe"):
                # An installer inside a zip (CLICK_Setup.exe next to its driver installers).
                exe, args = dest + "\\" + st["exe"], st.get("args", [])
            else:
                exe, args = dest, st.get("args", [])
            t = time.monotonic()
            if st.get("drive"):
                ok, out, _ = s.call("launch", env=eid, exe=exe, args=args, ready_ms=30000, **trace_arg(), **locale_arg(app))
                if ok:
                    r["setup_pressed"] = drive_installer(s, eid, st, r, st.get("timeout_ms", 900000) / 1000)
                    s.call("stop", env=eid)
                    out = {"exit_code": None}
            else:
                ok, out, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=st.get("timeout_ms", 120000), **locale_arg(app),
                                    display=app.get("display", "headless"), **trace_arg())
            if TRACE:
                r.setdefault("trace_runs", []).append(out.get("run"))
            r["setup_s"] = round(time.monotonic() - t, 2)
            if not ok:
                r.update(verdict="fails", stage="setup", reason=json.dumps(out)[:600])
                return r
            r["setup_exit"] = out.get("exit_code")
            if out.get("gaps"):
                r["setup_gaps"] = [g["kind"] + ": " + g["subject"] for g in out["gaps"]][:5]
        exe = find_exe(drive_c, app["exe"], app.get("exe_under"), prefer=app["id"])
        if not exe:
            r.update(verdict="fails", stage="locate", reason=f"{app['exe']} not found after install/setup")
            return r
        r["exe"] = exe
        # VMMATE_COMPAT_SNAPSHOT=<base name>: keep the installed state as a base (app work
        # without repeating a long driven install); env_create from it starts from here.
        snap = os.environ.get("VMMATE_COMPAT_SNAPSHOT")
        if snap:
            s.call("stop", env=eid)
            ok, sn, _ = s.call("base_snapshot", env=eid, name=snap)
            r["snapshot"] = snap if ok else json.dumps(sn)[:300]
        # Static import check (vmmate-pe planner over the environment, nothing runs): what
        # the loader would miss, before the app gets a chance to crash on it.
        ok, ic, _ = s.call("check_imports", env=eid, exe=exe)
        if ok:
            r["import_gaps"] = [g["kind"] + ": " + g["subject"] for g in ic.get("gaps", [])][:8]
            r["import_modules"] = len(ic.get("modules", []))
            r["import_ms"] = round(ic.get("us", 0) / 1000, 1)
            r["imports_loadable"] = ic.get("loadable")
        else:
            r["import_error"] = json.dumps(ic)[:300]
        r["env_dir"] = env["dir"]  # for a `gui` that reads the environment's frame files
        if "cli" in app["check"]:
            return check_cli(s, app, eid, exe, r)
        return (gui or check_gui)(s, app, eid, exe, r, outdir)
    finally:
        s.call("stop", env=eid)
        for attempt in range(3):
            ok, d, _ = s.call("env_destroy", env=eid)
            if ok:
                break
            r["cleanup_error"] = json.dumps(d)[:300]
            time.sleep(2)
            s.call("stop", env=eid)
        time.sleep(0.5)
        leaked = procs_with_cwd_under(os.path.realpath(env["dir"]))
        r["leaked_procs"] = len(leaked)
        if leaked and r.get("verdict") == "works":
            r["verdict"] = "works_with_gaps"
            r["reason"] = f"{len(leaked)} engine processes outlived env_destroy"
        r["total_s"] = round(time.monotonic() - t_start, 1)


def check_cli(s, app, eid, exe, r):
    cli = app["check"]["cli"]
    t = time.monotonic()
    ok, out, _ = s.call("run", env=eid, exe=exe, args=cli["args"], timeout_ms=180000, **trace_arg())
    if TRACE:
        r.setdefault("trace_runs", []).append(out.get("run"))
    r["run_s"] = round(time.monotonic() - t, 2)
    if not ok:
        r.update(verdict="fails", stage="run", reason=json.dumps(out)[:600])
        return r
    # `output` is what the program printed (its console); log_tail the engine's messages.
    text = (out.get("output") or "") + "\n" + str(out.get("log_tail") or "")
    r["exit_code"] = out.get("exit_code")
    r["gaps"] = [g["kind"] + ": " + g["subject"] for g in out.get("gaps", [])][:8]
    m = re.search(cli["expect"], text)
    r["output_match"] = bool(m)
    severe = any(g["kind"] in SEVERE for g in out.get("gaps", []))
    if m and out.get("exit_code") == 0:
        r["verdict"] = "works_with_gaps" if severe else "works"
    else:
        r.update(verdict="fails", stage="output", reason=text[-600:])
    return r


# Installer driving (setup.drive): for installers with no documented silent mode. Presses
# the wizard's own buttons the way a person accepting the defaults would. A licence page is
# accepted only because the app's manifest entry says so (setup.accept_licence:
# free/trial vendor installers, local compat testing, logged in
# docs/compat/licences.md); the licence text's sha256 is recorded in the result so a
# changed licence shows up. Windows matching setup.cancel (e.g. "pick the USB driver
# installer" file dialogs) are cancelled: drivers are never installed.
DRIVE_BUTTONS = ("I Agree", "Accept", "Next", "Install", "Continue", "OK", "Yes", "Finish")
ACCEPT = re.compile(r"^(I )?accept|I agree|accept the (terms|agreement)|I have read", re.I)
DECLINE = re.compile(r"do not accept|don't accept|decline", re.I)


def plain(t):
    return (t or "").replace("&", "").strip()


def drive_installer(s, eid, st, r, deadline_s):
    cancel = re.compile(st["cancel"], re.I) if st.get("cancel") else None
    t0, last, pressed, licences = time.monotonic(), None, [], []
    ticked = set()  # licence boxes clicked once: an owner-drawn box reports no state (checked None), and a
    # second click unticks it (Rockstar's "I accept Rockstar's Terms of Service")
    while time.monotonic() - t0 < deadline_s:
        ok, w, _ = s.call("windows", env=eid)
        wins = [x for x in (w.get("windows", []) if ok else []) if x.get("enabled", True) and x.get("rect")
                and x["rect"][2] - x["rect"][0] > 150]
        if not wins:
            ok, stt, _ = s.call("status", env=eid)
            live = (stt.get("status") or [{}])[0]
            if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
                break
            time.sleep(1)
            continue
        if cancel and (c := next((x for x in wins if cancel.search(x.get("title") or "")), None)):
            _, cs, _ = s.call("controls", env=eid, hwnd=c["hwnd"])
            btn = next((x for x in cs.get("controls", []) if plain(x.get("title")) == "Cancel"), None)
            s.call("click", env=eid, hwnd=btn["hwnd"], sync=True) if btn else s.call("close", env=eid, hwnd=c["hwnd"])
            pressed.append(f"cancel {c['title']}")
            time.sleep(1)
            continue
        win = max(wins, key=lambda x: (x["rect"][2] - x["rect"][0]) * (x["rect"][3] - x["rect"][1]))
        _, cs, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
        ctls = [c for c in cs.get("controls", []) if c.get("visible")]
        texts = tuple(plain(c.get("title")) for c in ctls if c.get("title"))
        if (win["hwnd"], texts) == last:
            time.sleep(1)
            continue
        # the licence box itself (a Button: check box or radio), not its label (a click on Rockstar's Static
        # label toggles the box again)
        boxes = [c for c in ctls if ACCEPT.search(plain(c.get("title"))) and not DECLINE.search(plain(c.get("title")))
                 and "button" in (c.get("class") or "").lower()]
        if boxes:
            if not st.get("accept_licence"):
                r["setup_stopped"] = "licence page (setup.accept_licence not set)"
                return pressed
            big = max((c for c in ctls if re.search(r"RichEdit|Memo|Edit", c.get("class") or "", re.I)),
                      key=lambda c: (c["rect"][2] - c["rect"][0]) * (c["rect"][3] - c["rect"][1]), default=None)
            if big:
                _, gt, _ = s.call("get_text", env=eid, hwnd=big["hwnd"])
                txt = gt.get("text") or ""
                licences.append({"chars": len(txt), "sha256": hashlib.sha256(txt.encode("utf-8")).hexdigest()})
            for c in boxes:
                if c.get("checked") is False or (c.get("checked") is None and c["hwnd"] not in ticked):
                    s.call("click", env=eid, hwnd=c["hwnd"], sync=True)
                    ticked.add(c["hwnd"])
            time.sleep(0.5)
            _, cs, _ = s.call("controls", env=eid, hwnd=win["hwnd"])
            ctls = [c for c in cs.get("controls", []) if c.get("visible")]
        if st.get("untick"):
            # Options that would run more installers (USB drivers): never wanted.
            off = re.compile(st["untick"], re.I)
            for c in ctls:
                if c.get("checked") is True and off.search(plain(c.get("title"))):
                    s.call("click", env=eid, hwnd=c["hwnd"], sync=True)
                    pressed.append(f"untick {plain(c.get('title'))}")
        for name in tuple(st.get("buttons", ())) + DRIVE_BUTTONS:
            btn = next((c for c in ctls if plain(c.get("title")).rstrip(" >").startswith(name)
                        and c.get("enabled", True) and "button" in (c.get("class") or "").lower()), None)
            if btn:
                s.call("click", env=eid, hwnd=btn["hwnd"], sync=True)
                pressed.append(plain(btn.get("title")))
                last = (win["hwnd"], texts)
                break
        time.sleep(1)
    r["setup_licences"] = licences
    return pressed


def has_control(s, eid, hwnd, pat):
    """True if a visible child control of `hwnd` has a caption matching `pat` (& ignored)."""
    ok, cs, _ = s.call("controls", env=eid, hwnd=hwnd)
    return ok and any(c.get("visible") and pat.search((c.get("title") or "").replace("&", ""))
                      for c in cs.get("controls", []))


def press_dismiss(s, eid, step, hit):
    """Press a `dismiss` step's button (by caption, once its controls exist and it is enabled) or click point.
    A disabled button is skipped, as a person cannot press it: Winamp's first-run wizard keeps a disabled "Next"
    before "Finish" on its last page, and pressing it answered the step with nothing done."""
    if "button" not in step:
        x, y = step["click"]
        s.call("click", env=eid, hwnd=hit["hwnd"], x=x, y=y)
        return True
    bpat = re.compile(step["button"], re.I)
    ok, cs, _ = s.call("controls", env=eid, hwnd=hit["hwnd"])
    btn = next((c for c in (cs.get("controls", []) if ok else []) if c.get("visible") and c.get("enabled", True)
                and bpat.search((c.get("title") or "").replace("&", ""))), None)
    if not btn:
        return False
    s.call("click", env=eid, hwnd=btn["hwnd"], sync=True)
    return True


def check_gui(s, app, eid, exe, r, outdir):
    t0 = time.monotonic()
    ok, out, _ = s.call("launch", env=eid, exe=exe, args=app.get("args", []), ready_ms=1500, **locale_arg(app),
                        display=app.get("display", "headless"), d3d11=os.environ.get("VMMATE_D3D11", app.get("d3d11", "wine")), d3d9=os.environ.get("VMMATE_D3D9", app.get("d3d9", "wine")),
                        **trace_arg())
    if TRACE:
        r.setdefault("trace_runs", []).append(out.get("run"))
    if not ok:
        err = out.get("error", {})
        gaps = (err.get("report") or {}).get("gaps", [])
        r.update(verdict="fails", stage="launch", reason=err.get("kind", "?") + ": " + err.get("message", "")[:300],
                 gaps=[g["kind"] + ": " + g["subject"] for g in gaps][:8])
        return r
    pgid = out["pgid"]
    # Optional first-run dialogs (`dismiss`) are pressed inside the same wait as the main
    # window, under the same deadline: a dialog that does not show (TMNF's network check
    # comes and goes) must not use up the app's whole ready_s before the main window is
    # even looked for (that read as "no window ... (saw [])").
    pending = [dict(step, _re=re.compile(step["window"])) for step in app.get("dismiss", [])]
    pat = re.compile(app["check"]["window"], re.I)
    ctl_pat = re.compile(app["check"]["control"], re.I) if app["check"].get("control") else None
    deadline = t0 + app.get("ready_s", 30)
    win, seen, wins, grace = None, [], [], None
    while time.monotonic() < deadline:
        ok, w, _ = s.call("windows", env=eid)
        wins = w.get("windows", []) if ok else []
        seen = [x["title"] for x in wins if x.get("title")]
        pressed = False
        for step in list(pending):
            hit = next((x for x in wins if x.get("visible", True) and step["_re"].search(x.get("title", ""))), None)
            if hit and press_dismiss(s, eid, step, hit):
                r.setdefault("dismissed", []).append(hit["title"])
                pending.remove(step)
                pressed = True
        if pressed:
            time.sleep(0.5)
            continue
        if win:
            # Main window found earlier; still waiting briefly for a dialog that comes after it.
            if not pending or time.monotonic() > grace:
                break
            time.sleep(0.5)
            continue
        cand = [x for x in wins if x.get("title") and pat.search(x["title"]) and x.get("visible", True)]
        if cand and ctl_pat:
            # The main window, not a splash with the same title: it must show a known control.
            cand = [x for x in cand if not x.get("hung") and has_control(s, eid, x["hwnd"], ctl_pat)]
        if cand:
            win = max(cand, key=lambda x: (x["rect"][2] - x["rect"][0]) * (x["rect"][3] - x["rect"][1]) if x.get("rect") else 0)
            window_s = round(time.monotonic() - t0, 2)
            if not pending:
                break
            grace = time.monotonic() + 5
            continue
        ok, st, _ = s.call("status", env=eid)
        live = (st.get("status") or [{}])[0]
        if live.get("live_run") is None or live.get("state") in ("exited", "quiesced"):
            break
        time.sleep(0.25)
    if not win:
        # What the app shows instead (dialog captions name the next step to automate).
        for x in wins[:4]:
            if x.get("title"):
                _, cs, _ = s.call("controls", env=eid, hwnd=x["hwnd"])
                r.setdefault("seen_controls", {})[x["title"]] = [
                    c.get("title") for c in cs.get("controls", []) if c.get("visible") and c.get("title")][:24]
        ok, st, _ = s.call("status", env=eid)
        live = (st.get("status") or [{}])[0]
        _, lg, _ = s.call("run_log", env=eid, lines=25)
        r.update(verdict="fails", stage="window", reason=f"no window matching /{pat.pattern}/ (saw {seen[:6]})",
                 gaps=[g["kind"] + ": " + g["subject"] for g in live.get("gaps", [])][:8],
                 log_tail=(lg.get("lines") or lg.get("log") or "")[-1500:] if isinstance(lg, dict) else None)
        return r
    r["window_s"] = window_s
    r["window_title"] = win["title"]
    # CPU of every process of the environment (app, Wine services, wineserver, launcher)
    # since the launch, from the controller's ledger; the launcher's process group alone
    # read 0 after a hand-off and missed the services (older results used it).
    ok, st, _ = s.call("status", env=eid)
    u = ((st.get("status") or [{}])[0]).get("usage") or {}
    if "cpu_s_since_launch" in u:
        r["cpu_to_window_s"] = round(u["cpu_s_since_launch"], 2)
        r["cpu_to_window_roles"] = {k: v.get("cpu_s_since_launch") for k, v in u["roles"].items()}
    else:
        r["cpu_to_window_s"] = round(group_cpu_s(pgid), 2)
    # First paint: a window can exist long before its UI thread paints it. OBS blocks its
    # Qt thread ~15 s polling ingest lists the sandbox cannot download, and the
    # helper reports such a window `hung`. Wait (within ready_s) for a responsive window
    # with a non-blank client area; paint_s is launch -> that moment.
    while time.monotonic() < deadline:
        ok, w, _ = s.call("windows", env=eid)
        cur = next((x for x in (w.get("windows", []) if ok else []) if x.get("hwnd") == win["hwnd"]), None)
        if cur is None:
            break  # replaced (splash -> main): judged below as before
        if cur.get("hung"):
            r["hung_seen"] = True
        else:
            ok, cs, _ = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=False)
            if ok and cs.get("detail", 0) >= 0.003:
                r["paint_s"] = round(time.monotonic() - t0, 2)
                break
        time.sleep(0.5)
    time.sleep(1)  # splash -> main (settle below waits >= 2 s more)
    r.update(settle(s, eid, t0))
    # Idle CPU and memory once quiet, over every process of the environment.
    ok, st, _ = s.call("status", env=eid, interval_ms=IDLE_MS)
    live = (st.get("status") or [{}])[0]
    r.update(usage_fields(live.get("usage")))
    r["idle_load"] = round(os.getloadavg()[0], 1)
    if (r.get("idle_cpu_pct") or 0) > QUIET_PCT and app.get("category") != "game":
        time.sleep(IDLE_LATE_S)
        ok, st2, _ = s.call("status", env=eid, interval_ms=IDLE_MS)
        late = usage_fields(((st2.get("status") or [{}])[0]).get("usage"))
        if "idle_cpu_pct" in late:
            r["idle_late_cpu_pct"] = late["idle_cpu_pct"]
            r["idle_late_top"] = late.get("idle_top")
    r["rss_mb"] = round((live.get("rss_bytes_in_group") or 0) / 1e6)
    r["procs"] = live.get("processes_in_group")
    gaps = live.get("gaps", [])
    r["gaps"] = [g["kind"] + ": " + g["subject"] for g in gaps][:8]
    alive = live.get("live_run") is not None and live.get("state") not in ("exited", "quiesced")
    # Re-resolve the window: splash screens are replaced by the real main window.
    ok, w, _ = s.call("windows", env=eid)
    cand = [x for x in (w.get("windows", []) if ok else []) if x.get("title") and pat.search(x["title"])]
    if cand:
        win = max(cand, key=lambda x: (x["rect"][2] - x["rect"][0]) * (x["rect"][3] - x["rect"][1]) if x.get("rect") else 0)
    # A launcher that starts the real program and exits (osu!install.exe -> osu!.exe, updaters,
    # stubs) has handed the app on: its own exit is no failure while the app's window lives.
    if not alive and cand:
        alive = True
        r["handed_off"] = True
    ok, shot, raw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=True)
    if ok:
        png = base64.b64decode(raw["content"][1]["data"])
        p = os.path.join(outdir, app["id"] + ".png")
        open(p, "wb").write(png)
        w_, h_, colours, detail = png_content(png)
        # VMMate's own score of the image it returned (falls back to the real macOS
        # window when the in-process capture is blank, e.g. GL/Vulkan content).
        detail = shot.get("detail", detail)
        r.update(screenshot=p, shot_size=f"{w_}x{h_}", shot_colours=colours, shot_detail=round(detail, 4),
                 shot_source=shot.get("source"))
        if shot.get("host_error"):
            r["shot_host_error"] = shot["host_error"][:300]
    else:
        r["shot_error"] = (shot.get("error") or {}).get("message", "")[:200]
    # Blank is judged on the client area only: a title bar and menu bar alone clear the
    # threshold, which scored OBS's empty Qt UI as "works".
    ok, cshot, craw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=False)
    if ok:
        cpng = base64.b64decode(craw["content"][1]["data"])
        r["client_detail"] = round(cshot.get("detail", png_content(cpng)[3]), 4)
        r["client_source"] = cshot.get("source")
    # Content can come long after the first paint: a frame or custom title bar paints first and
    # the document view later (Electron apps build their UI in JavaScript: VSCodium's workbench
    # appeared ~35 s after launch on the native engine). While the client area is still blank,
    # keep looking until real content shows or the content deadline passes (CONTENT_S after
    # launch, at least the app's ready_s); content_s records when it showed.
    content_deadline = t0 + max(CONTENT_S, app.get("ready_s", 30))
    while (r.get("client_detail", 1.0) < 0.003 and time.monotonic() < content_deadline
           and is_alive(s, eid)):
        time.sleep(2)
        ok, cshot, craw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=False)
        if not ok:
            break
        cpng = base64.b64decode(craw["content"][1]["data"])
        r["client_detail"] = round(cshot.get("detail", png_content(cpng)[3]), 4)
        r["client_source"] = cshot.get("source")
        if r["client_detail"] >= 0.003:
            r["content_s"] = round(time.monotonic() - t0, 2)
            ok, shot, raw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=True)
            if ok:
                png = base64.b64decode(raw["content"][1]["data"])
                p = os.path.join(outdir, app["id"] + ".png")
                open(p, "wb").write(png)
                w_, h_, colours, detail = png_content(png)
                r.update(screenshot=p, shot_size=f"{w_}x{h_}", shot_colours=colours,
                         shot_detail=round(shot.get("detail", detail), 4), shot_source=shot.get("source"))
    ok, _, _ = s.call("close", env=eid, hwnd=win["hwnd"])
    closed = False
    for _ in range(20):
        time.sleep(0.5)
        ok, st, _ = s.call("status", env=eid)
        live2 = (st.get("status") or [{}])[0]
        if live2.get("live_run") is None or live2.get("state") in ("exited", "quiesced"):
            closed = True
            break
    r["closed_cleanly"] = closed
    severe = any(g["kind"] in SEVERE for g in gaps)
    # Calibrated on the suite screenshots (2026-10-13): every real UI >= 0.0064 (incl. a dark
    # game menu), every empty surface <= 0.0011.
    blank = r.get("client_detail", r.get("shot_detail", 1.0)) < 0.003
    # Per-app floor on screenshot colours: a window that paints but whose content never
    # rendered (Firefox without its sandbox desktop: 72 colours vs 186).
    min_colours = app["check"].get("min_colours")
    thin = min_colours is not None and r.get("shot_colours", min_colours) < min_colours
    if not alive:
        r.update(verdict="fails", stage="stability", reason="app exited during the settle window")
    elif blank or severe or thin:
        r["verdict"] = "works_with_gaps"
        r["reason"] = ("blank render" if blank else "severe gap reported" if severe
                       else f"content incomplete ({r.get('shot_colours')} colours < {min_colours})")
    else:
        r["verdict"] = "works"
    return r


def engine_label(engine):
    """Results are kept per engine build: wine-cx26.3-vmm3, ..., or crossover."""
    if engine != "openwine":
        return engine
    app = os.environ.get("VMMATE_WINE_APP") or next((p for p in (os.path.expanduser(f"~/.vmmate/engines/{n}/Wine.app") for n in ("wine-arm64x-wow-ref1", "wine-arm64x-wow-dev")) if os.path.isdir(p)), os.path.expanduser("~/.vmmate/engines/wine-arm64x-wow-ref1/Wine.app"))
    try:
        return json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))["name"]
    except (OSError, ValueError, KeyError):
        return "openwine"


# ---------- controller completeness (the A/B preflight) ----------
# A controller copies its Windows helpers' siblings (capture and Direct3D DLLs, media, ...) into every environment it
# makes; without them environments keep their base's old copies (two A/Bs on 5-day-old D3D DLLs) or, without
# a helper, every `windows` call fails. controller_check finds each helper by find_helpers' rules
# (crates/vmmate/src/lib.rs) and checks the siblings scripts/package.sh ships beside it (WIN_X86/WIN_X64/WIN_A64, read
# from package.sh, never a copy); require_controller refuses an incomplete one unless COMPAT_ALLOW_PARTIAL=<class>
# names a class that holds every missing file. The lists come from the package.sh of the controller's own tree
# (package_sh_for): a harness snapshot carries <root>/scripts/package.sh of its SOURCE commit, so a train that adds
# a DLL to main's package.sh never voids a snapshot of an older commit, nor changes a line already running.
PACKAGE_SH = os.path.join(ROOT, "scripts/package.sh")
SNAP_OK = "SNAP-OK"  # a harness snapshot root holds SOURCE, SNAP-OK, scripts/package.sh and target/
# COMPAT_ALLOW_PARTIAL=<class>: the missing files a run accepts (and its records may list in controller_partial)
PARTIAL_CLASSES = {"faudio": (re.compile(r"^[A-Za-z0-9_.-]+/vmmate_faudio_[A-Za-z0-9]+\.dll$"),
                              "only <triple>/vmmate_faudio_*.dll siblings (scripts/package.sh since e5eee8be1a)")}
# (key, override variable, flat name beside the controller, triple, package.sh list)
HELPERS = (("x86", "VMMATE_HELPER_X86", "vmmate-helper-x86.exe", "i686-pc-windows-gnu", "WIN_X86"),
           ("x64", "VMMATE_HELPER_X64", "vmmate-helper-x64.exe", "x86_64-pc-windows-gnu", "WIN_X64"),
           ("a64", "VMMATE_HELPER_ARM64", "vmmate-helper-arm64.exe", "aarch64-pc-windows-gnullvm", "WIN_A64"))
HELPER_BUILT = "vmmate-helper.exe"


class ControllerIncomplete(RuntimeError):
    pass


def shipped_lists(package_sh=None):
    """{"WIN_X86": [file, ...], ...}: what the bundle ships beside each helper (scripts/package.sh)."""
    text = open(package_sh or PACKAGE_SH).read()
    out = {}
    for _, _, _, _, name in HELPERS:
        m = re.search(rf'^{name}="([^"$\x60]*)"\s*$', text, re.M)
        if not m or not m.group(1).split():
            raise ValueError(f"{package_sh or PACKAGE_SH} has no {name} list")
        out[name] = m.group(1).split()
    return out


def find_helper(vmm, override, flat, triple, environ=None):
    """The helper the controller at `vmm` would use (find_helpers): the override variable, else the first file of
    <dir>/<flat>, <real dir>/../Resources/windows/<triple>/vmmate-helper.exe, then the dev builds
    <d>/../<triple>/release/ and <d>/../../<triple>/release/ for the binary's own directory and, when it is a link,
    the directory it resolves to. None: no helper."""
    environ = os.environ if environ is None else environ
    if environ.get(override):
        p = environ[override]  # as given, as the controller takes it (its siblings are beside this path)
        return p if os.path.isfile(p) else None
    exe = os.path.abspath(vmm)
    d, rd = os.path.dirname(exe), os.path.dirname(os.path.realpath(exe))

    def dev(x):
        return [os.path.join(x, "..", triple, "release", HELPER_BUILT), os.path.join(x, "..", "..", triple, "release", HELPER_BUILT)]
    cands = [os.path.join(d, flat), os.path.join(rd, "..", "Resources", "windows", triple, HELPER_BUILT)] + dev(d)
    if rd != d:
        cands += dev(rd)
    return next((os.path.realpath(c) for c in cands if os.path.isfile(c)), None)


def sha12(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()[:12]


def package_sh_for(vmm, environ=None):
    """(path, source) of the package.sh whose lists the controller at vmm is checked against: COMPAT_PACKAGE_SH
    ("override"); for a harness snapshot, a controller whose real (or given) path is <root>/target/release/vmmate
    beside <root>/SNAP-OK, the snapshot's own <root>/scripts/package.sh ("snapshot", written from its SOURCE commit
    when the snapshot is taken), or this tree's with a warning when the snapshot has none ("here-fallback");
    otherwise this tree's ("here")."""
    environ = os.environ if environ is None else environ
    if environ.get("COMPAT_PACKAGE_SH"):
        return environ["COMPAT_PACKAGE_SH"], "override"
    tail = os.sep + os.path.join("target", "release", "vmmate")
    for p in dict.fromkeys((os.path.realpath(vmm), os.path.abspath(vmm))):
        root = p[:-len(tail)] if p.endswith(tail) else None
        if not root or not os.path.isfile(os.path.join(root, SNAP_OK)):
            continue
        own = os.path.join(root, "scripts", "package.sh")
        if os.path.isfile(own):
            return own, "snapshot"
        print(f"WARNING snapshot {root} has no scripts/package.sh: checking its controller against {PACKAGE_SH}"
              " (this tree's lists, which may name files its commit never built)", file=sys.stderr)
        return PACKAGE_SH, "here-fallback"
    return PACKAGE_SH, "here"


def controller_check(vmm=None, environ=None, package_sh=None):
    """What the controller under test brings: {"controller", "package_sh": {"path", "from", "sha256_12"},
    "helpers": {key: path}, "dirs": {triple: dir}, "siblings": {"<triple>/<file>": sha256[:12]},
    "missing": [what, ...]} (an empty "missing": complete). package_sh (a path) skips package_sh_for."""
    vmm = vmm or VMM
    out = {"controller": vmm, "helpers": {}, "dirs": {}, "siblings": {}, "missing": []}
    if not os.path.isfile(vmm):
        out["missing"].append(f"controller {vmm}")
        return out
    pkg, src = (package_sh, "given") if package_sh else package_sh_for(vmm, environ)
    if not os.path.isfile(pkg):
        out["package_sh"] = {"path": pkg, "from": src}
        out["missing"].append(f"package.sh {pkg} ({src})")
        return out
    out["package_sh"] = {"path": pkg, "from": src, "sha256_12": sha12(pkg)}
    lists = shipped_lists(pkg)
    for key, override, flat, triple, lst in HELPERS:
        h = find_helper(vmm, override, flat, triple, environ)
        out["helpers"][key] = h
        if not h:
            out["missing"].append(f"{triple} helper ({flat}, or {triple}/release/{HELPER_BUILT})")
            continue
        d = os.path.dirname(h)
        out["dirs"][triple] = d
        for f in lists[lst]:
            p = h if f == HELPER_BUILT else os.path.join(d, f)
            if os.path.isfile(p):
                out["siblings"][f"{triple}/{f}"] = sha12(p)
            else:
                out["missing"].append(f"{triple}/{f}")
    return out


def partial_class(environ=None):
    """The class COMPAT_ALLOW_PARTIAL names (None when unset or empty); ControllerIncomplete for any other value,
    =1 included: a run names the one class of missing files it accepts."""
    v = (os.environ if environ is None else environ).get("COMPAT_ALLOW_PARTIAL") or None
    if v is not None and v not in PARTIAL_CLASSES:
        known = "; ".join(f"{k}: {h}" for k, (_, h) in PARTIAL_CLASSES.items())
        raise ControllerIncomplete(f"COMPAT_ALLOW_PARTIAL={v!r} is not a class of missing files: name one ({known})")
    return v


def outside_class(missing, cls=None):
    """The entries of a missing list (or of a record's controller_partial) that class cls, or with cls None every
    class, does not allow."""
    if not isinstance(missing, list):
        missing = [missing]
    pats = [PARTIAL_CLASSES[cls][0]] if cls else [p for p, _ in PARTIAL_CLASSES.values()]
    return [m for m in missing if not (isinstance(m, str) and any(p.match(m) for p in pats))]


def partial_refused(rec):
    """The controller_partial entries of a record that no COMPAT_ALLOW_PARTIAL class allows (a run before the class
    switch, =1, admitted anything): a verdict refuses such a record. [] for a complete or an allowed partial one."""
    return outside_class(rec.get("controller_partial")) if rec and rec.get("controller_partial") else []


def require_controller(vmm=None, environ=None, package_sh=None):
    """controller_check, refused (ControllerIncomplete) when something is missing, unless COMPAT_ALLOW_PARTIAL names
    a class that holds every missing file: then it runs, c["partial"] and c["partial_class"] are set, and the check's
    "missing" list goes into the run's records (controller_partial). An unknown class (=1 too) is refused at once."""
    cls = partial_class(environ)
    c = controller_check(vmm, environ, package_sh)
    if c["missing"]:
        what = "; ".join(c["missing"][:6]) + (f"; and {len(c['missing']) - 6} more" if len(c["missing"]) > 6 else "")
        bad = outside_class(c["missing"], cls) if cls else c["missing"]
        if bad:
            why = (f"COMPAT_ALLOW_PARTIAL={cls} allows {PARTIAL_CLASSES[cls][1]}, not {'; '.join(bad[:6])}" if cls else
                   "COMPAT_ALLOW_PARTIAL=<class> runs anyway when a class holds every missing file: "
                   + ", ".join(PARTIAL_CLASSES))
            raise ControllerIncomplete(f"controller incomplete ({what}): build the helpers and their siblings beside "
                                       f"{c['controller']} ({why})")
        c["partial"], c["partial_class"] = True, cls
        print(f"WARNING controller incomplete ({what}); COMPAT_ALLOW_PARTIAL={cls}: running anyway", file=sys.stderr)
    return c


def controller_meta(c):
    """The run meta of a controller_check: the helpers and each sibling's sha256[:12] (and what was missing)."""
    m = {"helpers": c["helpers"], "dll_sha256_12": dict(sorted(c["siblings"].items()))}
    if c.get("package_sh"):
        m["package_sh"] = c["package_sh"]
    if c["missing"]:
        m["missing"] = c["missing"]
    if c.get("partial_class"):
        m["partial_class"] = c["partial_class"]
    return m


# The Direct3D files env_create copies (with the d3d8 and ddraw forwarders where the set has them) into an environment and the siblings each may be (runtime.rs env_create:
# system32 from the x86-64 set, or on a native arm64 engine the ARM64X forwarders of the aarch64 set with the
# ARM64EC or x86-64 vmmate_d3d.dll; syswow64 from the i686 set).
X64, A64, X86 = "x86_64-pc-windows-gnu", "aarch64-pc-windows-gnullvm", "i686-pc-windows-gnu"
ENV_D3D = {
    "system32/vmmate_d3d.dll": ((X64, "vmmate_d3d.dll"), (A64, "vmmate_d3d_arm64ec.dll")),
    "system32/vmmate_d3d_arm64.dll": ((A64, "vmmate_d3d_arm64.dll"),),
    **{f"system32/{f}": ((A64, f), (X64, f)) for f in ("d3d11.dll", "dxgi.dll", "d3d9.dll")},
    **{f"system32/{f}": ((A64, f), (X64, f)) for f in ("d3d8.dll", "ddraw.dll")},
    **{f"syswow64/{f}": ((X86, f),) for f in ("vmmate_d3d.dll", "d3d11.dll", "dxgi.dll", "d3d9.dll", "d3d8.dll", "ddraw.dll")},
}
GUEST_DLL_MAX = 256 << 20


def guest_dll(drive_c, rel):
    """(sha256[:12] of drive_c/windows/<rel>, whether it is ours: a PE naming vmmate_d3d, runtime.rs
    names_vmmate_d3d), read through no link (each directory and the file opened O_NOFOLLOW; the guest owns
    drive_c), a regular file, capped; (None, False) when absent; ("link" | "not a file" | "too big", False) otherwise."""
    parts = ["windows"] + rel.split("/")
    fds = []
    try:
        try:
            fds.append(os.open(drive_c, os.O_RDONLY | os.O_DIRECTORY))
            for p in parts[:-1]:
                fds.append(os.open(p, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fds[-1]))
        except FileNotFoundError:
            return None, False
        except OSError:
            return "link", False
        try:
            st = os.stat(parts[-1], dir_fd=fds[-1], follow_symlinks=False)
        except FileNotFoundError:
            return None, False
        if stat.S_ISLNK(st.st_mode):
            return "link", False
        if not stat.S_ISREG(st.st_mode):
            return "not a file", False
        if st.st_size > GUEST_DLL_MAX:
            return "too big", False
        fds.append(os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fds[-1]))
        if not stat.S_ISREG(os.fstat(fds[-1]).st_mode):
            return "not a file", False
        h, needle, tail, ours, first = hashlib.sha256(), b"vmmate_d3d", b"", False, None
        left = GUEST_DLL_MAX
        while left > 0:
            b = os.read(fds[-1], min(1 << 20, left))
            if not b:
                break
            h.update(b)
            first = b if first is None else first
            ours = ours or needle in (tail + b).lower()
            tail = b[-(len(needle) - 1):]
            left -= len(b)
        return h.hexdigest()[:12], ours and (first or b"").startswith(b"MZ")
    finally:
        for fd in fds:
            os.close(fd)


def stale_dlls(drive_c, check):
    """The environment's Direct3D copies of ours that are none of the controller's siblings (controller_check):
    ["system32/d3d11.dll: 0123456789ab (want aabbccddeeff)", ...]. A forwarder that is not ours (Wine's own d3d11,
    left where env_create copies none: a 32-bit environment's system32) and an absent file are not stale; a link or
    a non-file where a copy goes is."""
    out = []
    for rel, srcs in ENV_D3D.items():
        want = [check["siblings"][f"{t}/{f}"] for t, f in srcs if f"{t}/{f}" in check["siblings"]]
        if not want:
            continue
        have, ours = guest_dll(drive_c, rel)
        if have is None or have in want:
            continue
        if ours or os.path.basename(rel).startswith("vmmate_d3d") or have in ("link", "not a file", "too big"):
            out.append(f"{rel}: {have} (want {' or '.join(want)})")
    return out


def selftest():
    """controller_check on fixture trees (dev layout, a link to the binary, a missing i686 helper or sibling, the
    override variables, COMPAT_ALLOW_PARTIAL) and stale_dlls on a fixture environment (a stale copy, a link)."""
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        pkg = os.path.join(d, "package.sh")
        open(pkg, "w").write('X=1\nWIN_A64="vmmate-helper.exe vmmate_d3d_arm64.dll d3d11.dll"\n'
                             'WIN_X64="vmmate-helper.exe vmmate_d3d.dll d3d11.dll"\n'
                             'WIN_X86="vmmate-helper.exe vmmate_d3d.dll d3d11.dll ddraw.dll"\n')
        assert shipped_lists(pkg)["WIN_A64"] == ["vmmate-helper.exe", "vmmate_d3d_arm64.dll", "d3d11.dll"]
        # the repository's own package.sh has all three lists
        real = shipped_lists()
        assert all("vmmate-helper.exe" in real[k] for k in ("WIN_X86", "WIN_X64", "WIN_A64")), real
        t = os.path.join(d, "target")
        vmm = os.path.join(t, "release", "vmmate")
        os.makedirs(os.path.dirname(vmm))
        open(vmm, "w").write("controller")
        files = {}
        for _, _, _, triple, lst in HELPERS:
            os.makedirs(os.path.join(t, triple, "release"))
            for f in shipped_lists(pkg)[lst]:
                p = os.path.join(t, triple, "release", f)
                open(p, "w").write(f"{triple}/{f}")
                files[f"{triple}/{f}"] = p
        env = {}
        c = controller_check(vmm, env, pkg)
        assert not c["missing"] and len(c["siblings"]) == 10, c
        assert c["helpers"]["x86"] == os.path.realpath(files[f"{X86}/vmmate-helper.exe"]), c
        assert c["siblings"][f"{X64}/d3d11.dll"] == hashlib.sha256(f"{X64}/d3d11.dll".encode()).hexdigest()[:12]
        assert require_controller(vmm, env, pkg)["siblings"] == c["siblings"]
        meta = controller_meta(c)
        assert "missing" not in meta and list(meta["dll_sha256_12"]) == sorted(c["siblings"]), meta
        # a harness copy: a link to the binary in another directory finds the helpers beside the real one
        h = os.path.join(d, "harness", "bin")
        os.makedirs(h)
        os.symlink(vmm, os.path.join(h, "vmmate"))
        assert not controller_check(os.path.join(h, "vmmate"), env, pkg)["missing"]
        # no i686 helper: refused before any unit, COMPAT_ALLOW_PARTIAL=faudio too (it covers only vmmate_faudio_*)
        os.remove(files[f"{X86}/vmmate-helper.exe"])
        c = controller_check(vmm, env, pkg)
        assert c["missing"] == [f"{X86} helper (vmmate-helper-x86.exe, or {X86}/release/vmmate-helper.exe)"], c
        assert c["helpers"]["x86"] is None and not any(k.startswith(X86) for k in c["siblings"]), c
        try:
            require_controller(vmm, env, pkg)
            raise AssertionError("an incomplete controller was accepted")
        except ControllerIncomplete as e:
            assert "controller incomplete (i686-pc-windows-gnu helper" in str(e), e
        try:
            require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": "faudio"}, pkg)
            raise AssertionError("a missing helper passed COMPAT_ALLOW_PARTIAL=faudio")
        except ControllerIncomplete as e:
            assert "COMPAT_ALLOW_PARTIAL=faudio allows only" in str(e) and f"not {X86} helper" in str(e), e
        assert controller_meta(c)["missing"] == c["missing"], c
        # the override variable names the helper (a missing file there is a missing helper)
        alt = os.path.join(d, "alt")
        os.makedirs(alt)
        for f in ("vmmate-helper.exe", "vmmate_d3d.dll", "d3d11.dll", "ddraw.dll"):
            open(os.path.join(alt, f), "w").write("alt " + f)
        assert not controller_check(vmm, {"VMMATE_HELPER_X86": os.path.join(alt, "vmmate-helper.exe")}, pkg)["missing"]
        # an override that is a link: the path as given (the controller finds the siblings beside the link)
        lk = os.path.join(d, "lk")
        os.makedirs(lk)
        os.symlink(os.path.join(alt, "vmmate-helper.exe"), os.path.join(lk, "vmmate-helper.exe"))
        c = controller_check(vmm, {"VMMATE_HELPER_X86": os.path.join(lk, "vmmate-helper.exe")}, pkg)
        assert c["helpers"]["x86"] == os.path.join(lk, "vmmate-helper.exe") and f"{X86}/d3d11.dll" in c["missing"], c
        assert controller_check(vmm, {"VMMATE_HELPER_X86": os.path.join(alt, "nope.exe")}, pkg)["missing"]
        # a missing sibling of a present helper
        os.remove(files[f"{A64}/d3d11.dll"])
        assert f"{A64}/d3d11.dll" in controller_check(vmm, env, pkg)["missing"]
        # no controller at all
        assert controller_check(os.path.join(d, "none"), env, pkg)["missing"] == [f"controller {os.path.join(d, 'none')}"]
        # stale_dlls: the environment's copies against the siblings
        open(files[f"{X86}/vmmate-helper.exe"], "w").write("back")
        open(files[f"{A64}/d3d11.dll"], "w").write(f"{A64}/d3d11.dll")
        c = controller_check(vmm, env, pkg)
        assert not c["missing"] and c["package_sh"] == {"path": pkg, "from": "given", "sha256_12": sha12(pkg)}, c
        # COMPAT_ALLOW_PARTIAL=faudio: a controller that lacks only vmmate_faudio_* siblings runs, tagged with its class
        import contextlib
        import io
        import shutil
        pkf = os.path.join(d, "package-faudio.sh")
        open(pkf, "w").write(open(pkg).read().replace('ddraw.dll"', 'ddraw.dll vmmate_faudio_i386.dll vmmate_faudio_x86.dll"'))
        fa = [f"{X86}/vmmate_faudio_i386.dll", f"{X86}/vmmate_faudio_x86.dll"]
        assert controller_check(vmm, env, pkf)["missing"] == fa
        for v in ("1", "yes", "FAUDIO", "faudio,d3d"):
            for m in (pkg, pkf):  # an unknown class is refused whether or not anything is missing
                try:
                    require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": v}, m)
                    raise AssertionError(f"COMPAT_ALLOW_PARTIAL={v} was accepted")
                except ControllerIncomplete as e:
                    assert f"COMPAT_ALLOW_PARTIAL={v!r} is not a class" in str(e) and "faudio: only" in str(e), e
        with contextlib.redirect_stderr(io.StringIO()) as err:
            p = require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": "faudio"}, pkf)
        assert p["partial"] and p["partial_class"] == "faudio" and p["missing"] == fa, p
        assert controller_meta(p)["partial_class"] == "faudio" and "COMPAT_ALLOW_PARTIAL=faudio: running" in err.getvalue()
        assert "partial" not in require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": "faudio"}, pkg)  # complete: no tag
        assert "partial" not in require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": ""}, pkg)  # empty: unset
        try:
            require_controller(vmm, {}, pkf)
            raise AssertionError("a missing faudio DLL passed without COMPAT_ALLOW_PARTIAL")
        except ControllerIncomplete as e:
            assert "COMPAT_ALLOW_PARTIAL=<class> runs anyway" in str(e), e
        os.remove(files[f"{A64}/d3d11.dll"])  # faudio and something else: refused, naming what the class does not hold
        try:
            require_controller(vmm, {"COMPAT_ALLOW_PARTIAL": "faudio"}, pkf)
            raise AssertionError("a missing d3d11.dll passed COMPAT_ALLOW_PARTIAL=faudio")
        except ControllerIncomplete as e:
            assert f"not {A64}/d3d11.dll" in str(e) and "vmmate_faudio_i386.dll" in str(e).split("):")[0], e
        open(files[f"{A64}/d3d11.dll"], "w").write(f"{A64}/d3d11.dll")
        # a record's controller_partial: only entries of a class pass a verdict (partial_refused)
        assert partial_refused({"controller_partial": fa}) == [] and partial_refused({}) == [] and partial_refused(None) == []
        assert partial_refused({"controller_partial": fa + [f"{X86} helper (x)"]}) == [f"{X86} helper (x)"]
        assert partial_refused({"controller_partial": "x"}) == ["x"] and partial_refused({"controller_partial": [3]}) == [3]
        assert outside_class([f"{A64}/vmmate_faudio_ec.dll", f"{A64}/vmmate_faudio_ec.dll.bak", "a/b/vmmate_faudio_ec.dll",
                              "vmmate_faudio_ec.dll", f"{A64}/d3d11.dll"], "faudio") == \
            [f"{A64}/vmmate_faudio_ec.dll.bak", "a/b/vmmate_faudio_ec.dll", "vmmate_faudio_ec.dll", f"{A64}/d3d11.dll"]
        # package_sh_for: a harness snapshot (<root>/target/release/vmmate beside <root>/SNAP-OK) is checked
        # against its own scripts/package.sh; COMPAT_PACKAGE_SH overrides; a snapshot without one falls back, warned
        sn = os.path.join(os.path.realpath(d), "snap", "s1")
        shutil.copytree(t, os.path.join(sn, "target"), symlinks=True)
        svmm = os.path.join(sn, "target", "release", "vmmate")
        own = os.path.join(sn, "scripts", "package.sh")
        assert package_sh_for(svmm, {}) == (PACKAGE_SH, "here") and package_sh_for(vmm, {}) == (PACKAGE_SH, "here")
        open(os.path.join(sn, SNAP_OK), "w").write("ok")
        with contextlib.redirect_stderr(io.StringIO()) as err:
            assert package_sh_for(svmm, {}) == (PACKAGE_SH, "here-fallback")
            fb = controller_check(svmm, {})
        assert f"WARNING snapshot {sn} has no scripts/package.sh" in err.getvalue(), err.getvalue()
        assert fb["package_sh"]["from"] == "here-fallback" and fb["missing"], fb  # main's lists: more than the fixture built
        os.makedirs(os.path.dirname(own))
        shutil.copy(pkg, own)
        assert package_sh_for(svmm, {}) == (own, "snapshot")
        sc = controller_check(svmm, {})
        assert not sc["missing"] and sc["package_sh"]["from"] == "snapshot" and sc["package_sh"]["path"] == own, sc
        assert len(sc["siblings"]) == 10 and controller_meta(sc)["package_sh"]["sha256_12"] == sha12(pkg)
        lk2 = os.path.join(d, "harness2")  # a link to the snapshot's controller: its real path decides
        os.makedirs(lk2)
        os.symlink(svmm, os.path.join(lk2, "vmmate"))
        assert package_sh_for(os.path.join(lk2, "vmmate"), {}) == (own, "snapshot")
        shutil.copy(pkf, own)  # the snapshot's commit shipped faudio and the snapshot lacks it
        assert controller_check(svmm, {})["missing"] == fa
        with contextlib.redirect_stderr(io.StringIO()):
            assert require_controller(svmm, {"COMPAT_ALLOW_PARTIAL": "faudio"})["partial_class"] == "faudio"
        ov = controller_check(svmm, {"COMPAT_PACKAGE_SH": pkg})
        assert not ov["missing"] and ov["package_sh"]["from"] == "override", ov
        nope = os.path.join(d, "nope.sh")
        ov = controller_check(svmm, {"COMPAT_PACKAGE_SH": nope})
        assert ov["missing"] == [f"package.sh {nope} (override)"] and not ov["siblings"], ov
        try:
            require_controller(svmm, {"COMPAT_PACKAGE_SH": nope, "COMPAT_ALLOW_PARTIAL": "faudio"})
            raise AssertionError("a missing COMPAT_PACKAGE_SH passed")
        except ControllerIncomplete as e:
            assert f"not package.sh {nope} (override)" in str(e), e
        dc = os.path.join(d, "env", "drive_c")
        for sub in ("system32", "syswow64"):
            os.makedirs(os.path.join(dc, "windows", sub))
        open(os.path.join(dc, "windows/system32/vmmate_d3d.dll"), "w").write(f"{X64}/vmmate_d3d.dll")
        open(os.path.join(dc, "windows/system32/d3d11.dll"), "w").write(f"{A64}/d3d11.dll")  # the ARM64X forwarder
        w32 = os.path.join(dc, "windows/syswow64/d3d11.dll")
        open(w32, "wb").write(b"MZ Wine's own d3d11")  # not ours (no copy went there): not stale
        assert stale_dlls(dc, c) == [], stale_dlls(dc, c)
        old = b"MZ" + b"x" * ((1 << 20) - 5) + b"VMMATE_D3D.dll"  # an older forwarder of ours (the name across a read)
        open(w32, "wb").write(old)
        assert guest_dll(dc, "syswow64/d3d11.dll") == (hashlib.sha256(old).hexdigest()[:12], True)
        assert [x.split(":")[0] for x in stale_dlls(dc, c)] == ["syswow64/d3d11.dll"], stale_dlls(dc, c)
        open(w32, "w").write(f"{X86}/d3d11.dll")
        assert stale_dlls(dc, c) == [], stale_dlls(dc, c)
        dd = os.path.join(dc, "windows/syswow64/ddraw.dll")  # the DirectDraw forwarder: an old one of ours is stale too
        open(dd, "wb").write(b"MZ forwards to vmmate_d3d.dll, an older build")
        assert [x.split(":")[0] for x in stale_dlls(dc, c)] == ["syswow64/ddraw.dll"], stale_dlls(dc, c)
        open(dd, "w").write(f"{X86}/ddraw.dll")
        assert stale_dlls(dc, c) == [], stale_dlls(dc, c)
        open(os.path.join(dc, "windows/syswow64/vmmate_d3d.dll"), "w").write("the base's old build")
        st = stale_dlls(dc, c)
        assert len(st) == 1 and st[0].startswith("syswow64/vmmate_d3d.dll: ") and c["siblings"][f"{X86}/vmmate_d3d.dll"] in st[0], st
        # a link in the guest's tree is never followed: reported, not read
        outside = os.path.join(d, "outside.dll")
        open(outside, "w").write(f"{X64}/d3d11.dll")
        os.remove(os.path.join(dc, "windows/system32/d3d11.dll"))
        os.symlink(outside, os.path.join(dc, "windows/system32/d3d11.dll"))
        assert "system32/d3d11.dll: link (want " in " | ".join(stale_dlls(dc, c)), stale_dlls(dc, c)
        wow = os.path.join(dc, "windows", "syswow64")
        for f in os.listdir(wow):
            os.remove(os.path.join(wow, f))
        os.rmdir(wow)
        os.symlink(os.path.join(dc, "windows", "system32"), wow)
        assert guest_dll(dc, "syswow64/vmmate_d3d.dll") == ("link", False)
        os.mkfifo(os.path.join(dc, "windows/system32/dxgi.dll"))
        assert guest_dll(dc, "system32/dxgi.dll") == ("not a file", False)
        assert guest_dll(dc, "system32/d3d9.dll") == (None, False)
    # a CrossOver or WineHQ controller (real Mac windows) is refused before any process starts
    for eng in DESKTOP_ENGINES:
        try:
            Session(eng, os.devnull, argv=["/nonexistent/vmmate-never-started", "mcp"])
            raise AssertionError(f"a {eng} session was not refused")
        except DesktopRefused as e:
            assert "refusing" in str(e), e
    assert desktop_refusal(["openwine"], False, "x") is None and desktop_refusal(["crossover"], True, "x") is None
    assert "refusing" in desktop_refusal(["openwine", "winehq"], False, "x")
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    try:
        with contextlib.redirect_stderr(io.StringIO()) as err:
            cmd_run(["--engine", "crossover", "notepadpp"])
        raise AssertionError("compat.py run --engine crossover was not refused")
    except SystemExit as x:
        assert x.code == 2 and "refusing" in err.getvalue(), (x.code, err.getvalue())

    class Wizard:
        def __init__(self):
            self.clicked = []

        def call(self, tool, **a):
            if tool == "controls":
                return True, {"controls": [{"hwnd": 1, "title": "&Back", "visible": True, "enabled": True},
                                           {"hwnd": 2, "title": "&Next", "visible": True, "enabled": False},
                                           {"hwnd": 3, "title": "Fini&sh", "visible": True, "enabled": True}]}, ""
            self.clicked.append(a.get("hwnd"))
            return True, {}, ""
    wz = Wizard()
    assert press_dismiss(wz, "e", {"button": "^(Next|Finish)"}, {"hwnd": 9}) and wz.clicked == [3], wz.clicked
    assert not press_dismiss(wz, "e", {"button": "^Next"}, {"hwnd": 9}) and wz.clicked == [3], wz.clicked
    testconsent.selftest()
    selftest_fetch()
    print("compat selftest: ok")


def selftest_fetch():
    """Pure offline unit test for fetch()'s X9 mirror fallback (no network, no X9, no controller)."""
    import contextlib
    import io
    import tempfile
    import threading

    class CurlStubError(RuntimeError):
        pass

    saved_env = os.environ.get("VMMATE_DL_MIRROR")
    saved_bulk = os.environ.get("VMMATE_BULK_ROOT")
    saved_cache = vmshare.script_cache
    saved_curl = globals()["_curl_download"]
    curl_calls = []

    def stub_curl(url, tmp):
        curl_calls.append((url, tmp))
        raise CurlStubError(f"curl stubbed: {url}")

    try:
        with tempfile.TemporaryDirectory() as td:
            mirror = os.path.join(td, "mirror")
            cache = os.path.join(td, "cache")
            os.makedirs(mirror)
            os.makedirs(cache)
            vmshare.script_cache = lambda *parts, data_home=None: os.path.join(cache, *parts)
            globals()["_curl_download"] = stub_curl

            # default / disabled mirror env resolution
            os.environ.pop("VMMATE_DL_MIRROR", None)
            os.environ["VMMATE_BULK_ROOT"] = ""
            assert _dl_mirror() is None
            os.environ["VMMATE_BULK_ROOT"] = "/Volumes/External SSD/vmmate"
            assert _dl_mirror() == "/Volumes/External SSD/vmmate/downloads/vmmate-scripts-dl"
            os.environ["VMMATE_DL_MIRROR"] = ""
            assert _dl_mirror() is None
            os.environ["VMMATE_DL_MIRROR"] = "0"
            assert _dl_mirror() is None
            os.environ.pop("VMMATE_BULK_ROOT", None)
            os.environ["VMMATE_DL_MIRROR"] = mirror
            assert _dl_mirror() == mirror

            # 1. exact name hit
            data1 = b"exact-installer-bytes-v1"
            sha1 = hashlib.sha256(data1).hexdigest()
            os.makedirs(os.path.join(mirror, sha1))
            with open(os.path.join(mirror, sha1, "AppSetup.msi"), "wb") as f:
                f.write(data1)
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                p1 = fetch({"url": "https://example.invalid/dl/AppSetup.msi", "sha256": sha1})
            assert p1 == os.path.join(cache, "dl", sha1, "AppSetup.msi"), p1
            assert open(p1, "rb").read() == data1 and not os.path.exists(p1 + ".part")
            assert not curl_calls and "fetch: AppSetup.msi from the X9 mirror" in buf.getvalue(), (curl_calls, buf.getvalue())

            # corrupt cache entry is repaired from the mirror
            with open(p1, "wb") as f:
                f.write(b"corrupt")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                p1b = fetch({"url": "https://example.invalid/dl/AppSetup.msi", "sha256": sha1})
            assert p1b == p1 and open(p1b, "rb").read() == data1 and not curl_calls
            assert "fetch: AppSetup.msi from the X9 mirror" in buf.getvalue(), buf.getvalue()

            # 2. renamed single file hit (e.g. LibreOffice 26.8.1 -> 26.8.1.1; macOS .DS_Store ignored)
            data2 = b"libreoffice-msi-payload"
            sha2 = hashlib.sha256(data2).hexdigest()
            os.makedirs(os.path.join(mirror, sha2))
            with open(os.path.join(mirror, sha2, "LibreOffice_26.8.1_Win_x86-64.msi"), "wb") as f:
                f.write(data2)
            with open(os.path.join(mirror, sha2, ".DS_Store"), "wb") as f:
                f.write(b"finder")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                p2 = fetch({"url": "https://example.invalid/old/LibreOffice_26.8.1.1_Win_x86-64.msi", "sha256": sha2})
            assert p2 == os.path.join(cache, "dl", sha2, "LibreOffice_26.8.1.1_Win_x86-64.msi"), p2
            assert open(p2, "rb").read() == data2 and not os.path.exists(p2 + ".part")
            assert not curl_calls and "fetch: LibreOffice_26.8.1.1_Win_x86-64.msi from the X9 mirror" in buf.getvalue(), buf.getvalue()

            # 3. sha mismatch falls through to curl and cleans up .part
            sha3 = hashlib.sha256(b"expected-installer-bytes").hexdigest()
            os.makedirs(os.path.join(mirror, sha3))
            with open(os.path.join(mirror, sha3, "Bad.msi"), "wb") as f:
                f.write(b"tampered-bytes")
            buf = io.StringIO()
            try:
                with contextlib.redirect_stdout(buf):
                    fetch({"url": "https://example.invalid/Bad.msi", "sha256": sha3})
                raise AssertionError("sha mismatch did not fall through to curl")
            except CurlStubError:
                pass
            assert len(curl_calls) == 1 and "sha256 mismatch" in buf.getvalue(), (curl_calls, buf.getvalue())
            assert not os.path.exists(os.path.join(cache, "dl", sha3, "Bad.msi"))
            assert not os.path.exists(os.path.join(cache, "dl", sha3, "Bad.msi.part"))

            # 4. symlink ignored (both file symlink and dir symlink)
            data4 = b"outside-symlink-target"
            sha4 = hashlib.sha256(data4).hexdigest()
            outside = os.path.join(td, "outside.msi")
            with open(outside, "wb") as f:
                f.write(data4)
            os.makedirs(os.path.join(mirror, sha4))
            os.symlink(outside, os.path.join(mirror, sha4, "Link.msi"))
            buf = io.StringIO()
            try:
                with contextlib.redirect_stdout(buf):
                    fetch({"url": "https://example.invalid/Link.msi", "sha256": sha4})
                raise AssertionError("symlink file was not ignored")
            except CurlStubError:
                pass
            assert len(curl_calls) == 2 and "symlink" in buf.getvalue(), (curl_calls, buf.getvalue())
            assert not os.path.exists(os.path.join(cache, "dl", sha4, "Link.msi"))

            data4b = b"dir-symlink-target"
            sha4b = hashlib.sha256(data4b).hexdigest()
            realdir = os.path.join(td, "realdir")
            os.makedirs(realdir)
            with open(os.path.join(realdir, "DirLink.msi"), "wb") as f:
                f.write(data4b)
            os.symlink(realdir, os.path.join(mirror, sha4b))
            buf = io.StringIO()
            try:
                with contextlib.redirect_stdout(buf):
                    fetch({"url": "https://example.invalid/DirLink.msi", "sha256": sha4b})
                raise AssertionError("symlink dir was not ignored")
            except CurlStubError:
                pass
            assert len(curl_calls) == 3 and "not a directory" in buf.getvalue(), (curl_calls, buf.getvalue())

            # 5. more than one candidate in mirror dir -> ignored, falls through to curl
            data5 = b"ambiguous-payload"
            sha5 = hashlib.sha256(data5).hexdigest()
            os.makedirs(os.path.join(mirror, sha5))
            with open(os.path.join(mirror, sha5, "a.msi"), "wb") as f:
                f.write(data5)
            with open(os.path.join(mirror, sha5, "b.msi"), "wb") as f:
                f.write(data5)
            buf = io.StringIO()
            try:
                with contextlib.redirect_stdout(buf):
                    fetch({"url": "https://example.invalid/c.msi", "sha256": sha5})
                raise AssertionError("multiple candidates did not fall through to curl")
            except CurlStubError:
                pass
            assert len(curl_calls) == 4 and "multiple candidates" in buf.getvalue(), (curl_calls, buf.getvalue())

            # 6. mirror disabled with "0" (and empty string): skips mirror, goes straight to curl
            data6 = b"disabled-mirror-payload"
            sha6 = hashlib.sha256(data6).hexdigest()
            os.makedirs(os.path.join(mirror, sha6))
            with open(os.path.join(mirror, sha6, "Off.msi"), "wb") as f:
                f.write(data6)
            for off_val in ("0", ""):
                os.environ["VMMATE_DL_MIRROR"] = off_val
                buf = io.StringIO()
                try:
                    with contextlib.redirect_stdout(buf):
                        fetch({"url": "https://example.invalid/Off.msi", "sha256": sha6})
                    raise AssertionError(f"VMMATE_DL_MIRROR={off_val!r} did not disable mirror")
                except CurlStubError:
                    pass
                assert buf.getvalue() == "", (off_val, buf.getvalue())
            assert len(curl_calls) == 6, curl_calls

            # 7. two runs fetching the same download at once use their own .part names; both succeed
            os.environ["VMMATE_DL_MIRROR"] = "0"
            data7 = b"concurrent-installer-bytes"
            sha7 = hashlib.sha256(data7).hexdigest()
            both_in_curl = threading.Barrier(2, timeout=10)
            tmps7 = []

            def racing_curl(url, tmp):
                tmps7.append(tmp)
                both_in_curl.wait()
                with open(tmp, "wb") as f:
                    f.write(data7)

            globals()["_curl_download"] = racing_curl
            got7, errs7 = [], []

            def fetch7():
                try:
                    got7.append(fetch({"url": "https://example.invalid/Race.msi", "sha256": sha7}))
                except Exception as e:
                    errs7.append(e)

            ts = [threading.Thread(target=fetch7) for _ in range(2)]
            for t in ts:
                t.start()
            for t in ts:
                t.join(30)
            d7 = os.path.join(cache, "dl", sha7)
            assert not errs7 and got7 == [os.path.join(d7, "Race.msi")] * 2, (errs7, got7)
            assert len(set(tmps7)) == 2 and all(f".{os.getpid()}-" in t for t in tmps7), tmps7
            assert os.listdir(d7) == ["Race.msi"] and open(got7[0], "rb").read() == data7, os.listdir(d7)

            # 8. a failed download whose target another run finished with the pinned sha counts as success
            data8 = b"finished-by-the-other-run"
            sha8 = hashlib.sha256(data8).hexdigest()
            d8 = os.path.join(cache, "dl", sha8)

            def other_run_won(url, tmp):
                with open(os.path.join(d8, "Won.msi"), "wb") as f:
                    f.write(data8)
                raise CurlStubError("curl failed after the other run finished")

            globals()["_curl_download"] = other_run_won
            assert fetch({"url": "https://example.invalid/Won.msi", "sha256": sha8}) == os.path.join(d8, "Won.msi")
            assert os.listdir(d8) == ["Won.msi"], os.listdir(d8)

            # 9. a .part left by a killed run is swept after a day; a fresh one (a live run's) is kept
            data9 = b"sweep-old-parts"
            sha9 = hashlib.sha256(data9).hexdigest()
            d9 = os.path.join(cache, "dl", sha9)
            os.makedirs(d9)
            old9, live9 = os.path.join(d9, "Sw.msi.111-deadbeef.part"), os.path.join(d9, "Sw.msi.222-cafecafe.part")
            for f9 in (old9, live9):
                open(f9, "wb").close()
            os.utime(old9, (time.time() - 2 * 86400,) * 2)

            def ok_curl(url, tmp):
                with open(tmp, "wb") as f:
                    f.write(data9)

            globals()["_curl_download"] = ok_curl
            fetch({"url": "https://example.invalid/Sw.msi", "sha256": sha9})
            assert sorted(os.listdir(d9)) == ["Sw.msi", "Sw.msi.222-cafecafe.part"], os.listdir(d9)
    finally:
        if saved_env is None:
            os.environ.pop("VMMATE_DL_MIRROR", None)
        else:
            os.environ["VMMATE_DL_MIRROR"] = saved_env
        if saved_bulk is None:
            os.environ.pop("VMMATE_BULK_ROOT", None)
        else:
            os.environ["VMMATE_BULK_ROOT"] = saved_bulk
        vmshare.script_cache = saved_cache
        globals()["_curl_download"] = saved_curl
    print("compat selftest-fetch: ok")


def cmd_run(argv):
    global SERVICES, TRACE
    engine = "openwine"
    base = None
    ids = []
    allow_desktop = False
    it = iter(argv)
    for a in it:
        if a == "--allow-desktop":
            allow_desktop = True
        elif a == "--engine":
            engine = next(it)
        elif a == "--base":
            base = next(it)
        elif a == "--services":
            SERVICES = next(it)
        elif a == "--trace":
            TRACE = next(it)
        else:
            ids.append(a)
    why = desktop_refusal([engine], allow_desktop, "compat.py run")
    if why:
        print(why, file=sys.stderr)
        sys.exit(2)
    base = base or DEFAULT_BASE[engine]
    apps = json.load(open(MANIFEST))["apps"]
    if ids:
        apps = [a for a in apps if a["id"] in ids]
    if engine == "openwine":
        home = testconsent.controller_home()
        try:
            wrote = testconsent.ensure(home, [d for a in apps for d in a.get("deps", [])])
        except testconsent.ConsentRefused as e:
            print(e, file=sys.stderr)
            sys.exit(2)
        if wrote:
            print(f"test consent recorded for {', '.join(wrote)} in {home} (docs/compat/licences.md)", flush=True)
    stamp = time.strftime("%Y%m%d-%H%M%S")
    outdir = os.path.join(RESULTS, engine, stamp)
    os.makedirs(outdir, exist_ok=True)
    try:
        ctl = require_controller()
    except ControllerIncomplete as e:
        print(f"harness_error: {e}", file=sys.stderr)
        sys.exit(3)
    s = Session(engine, os.path.join(outdir, "mcp.err"), allow_desktop=allow_desktop)
    ok, st, _ = s.call("selftest")
    if not ok:
        sys.exit(f"selftest failed: {json.dumps(st)[:400]}")
    results = []
    print(f"engine={engine} base={base} -> {outdir}")
    for app in apps:
        print(f"[{app['id']}] {app['name']} ...", flush=True)
        try:
            r = run_app(s, app, base, outdir)
        except Exception as e:  # noqa: BLE001
            r = {"id": app["id"], "name": app["name"], "verdict": "harness_error", "reason": repr(e)[:400]}
            s.close()
            s = Session(engine, os.path.join(outdir, "mcp.err"), allow_desktop=allow_desktop)
        r["engine"] = engine_label(engine)
        r["base"] = base
        if SERVICES:
            r["services"] = SERVICES
        if ctl.get("partial"):
            r["controller_partial"] = ctl["missing"]
        results.append(r)
        with open(os.path.join(outdir, "results.jsonl"), "a") as f:
            f.write(json.dumps(r) + "\n")
        print("   ", r["verdict"], {k: r[k] for k in ("window_s", "paint_s", "content_s", "cpu_to_window_s", "settle_s", "idle_cpu_pct", "idle_top", "footprint_mb", "env_procs", "rss_mb", "shot_colours", "client_detail", "run_s", "stage", "reason") if k in r}, flush=True)
    s.close()
    os.makedirs(DOCS, exist_ok=True)
    keep = ("id", "name", "category", "toolkit", "engine", "verdict", "stage", "reason", "window_s", "cpu_to_window_s",
            "idle_cpu_pct", "rss_mb", "procs", "footprint_mb", "footprint_roles_mb", "env_procs", "env_procs_roles", "x86_64_procs", "rss_sum_mb", "idle_cpu_roles", "idle_top", "settled", "settle_s", "settle_cpu_pct", "cpu_to_window_roles", "shot_size", "shot_colours", "shot_detail", "shot_source", "client_detail", "client_source", "shot_host_error", "closed_cleanly", "gaps", "setup_s", "unpack_s", "unpacked_files",
            "run_s", "exit_code", "output_match", "window_title", "paint_s", "content_s", "hung_seen", "total_s", "leaked_procs", "cleanup_error", "base", "display", "dismissed", "seen_controls",
            "import_gaps", "import_modules", "import_ms", "imports_loadable", "import_error", "services", "services_mb",
            "trace_runs", "setup_exit", "setup_pressed", "setup_licences", "setup_stopped", "deps",
            "idle_load", "idle_late_cpu_pct", "idle_late_top", "idle_history", "idle_gate", "controller_partial", "updated")
    label = engine_label(engine) + (f"-services-{SERVICES}" if SERVICES else "") + ("-trace" if TRACE else "")
    latest = os.path.join(DOCS, f"latest-{label}.json")
    prev = {}
    if os.path.isfile(latest):
        prev = {r["id"]: r for r in json.load(open(latest))["results"]}
    flagged = []
    for r in results:
        r["updated"] = stamp
        hist, gate = idle_gate(prev.get(r["id"]), r)
        if hist:
            r["idle_history"] = hist
        if gate:
            r["idle_gate"] = gate
            flagged.append((r["id"], gate))
        prev[r["id"]] = {k: r[k] for k in keep if k in r}
    for aid, g in flagged:
        print(f"IDLE REGRESSION {aid}: {g['idle_now']} % now vs median {g['idle_median_before']} % "
              f"(load now {g['load_now']}, before {g['loads_before']})")
    json.dump({"engine": label, "base": base, "updated": stamp, "results": sorted(prev.values(), key=lambda r: r["id"])},
              open(latest, "w"), indent=1)
    print(f"wrote {latest}")


COMPAT_V1_SECTION = """
## compat-v1 (general-public suite) and the smoke check

- **Full suite** (78 apps, vmmate vs CrossOver vs WineHQ): `scripts/compat-v1.py`, method and tables in
  `docs/compat/compat-v1.md`, the user-facing list in `docs/compat/compatibility-list.md` (generated; never edited by
  hand).
- **Smoke, for the merge loop** (engine and runtime changes): `scripts/compat-v1.py smoke` runs 10 coverage apps
  (MSI, NSIS, Inno and WiX installs; 32- and 64-bit; .NET Framework, self-contained .NET, VC++ runtimes; Firefox, VLC,
  VSCodium, KeePassXC (Qt), Notepad++ 7.9.5 (old 32-bit), PowerShell, Python) from cached installed bases, headless:
  launch, one real action, close. One line per app; JSON under `~/.vmmate/compat-v1/smoke/`; exit 1 on any grade drop
  against `tests/compat/smoke-baseline.json` (`--update-baseline` after an accepted change). The first run per engine
  build installs the bases (minutes); later runs take a few minutes. Use `VMMATE_WINE_APP=<engine>/Wine.app` for a
  lane engine.
- **Proving a fix:** `scripts/compat-v1.py run --runtime vmmate --apps <ids> --redo <ids>` (headless; a desktop run needs
  `--display desktop --allow-desktop`) on the
  lane's engine, then `scripts/compat-v1.py diff <before.json> <after.json>`; `report` regenerates the tables and the
  compatibility list.
"""


def cmd_report(argv):
    apps = json.load(open(MANIFEST))["apps"]
    mine = argv[0] if argv else None
    if not mine:
        cands = [f for f in os.listdir(DOCS) if f.startswith("latest-wine-")]
        mine = max(cands, key=lambda f: os.path.getmtime(os.path.join(DOCS, f)))[len("latest-"):-len(".json")]
    by = {}
    for col, label in (("openwine", mine), ("crossover", "crossover")):
        p = os.path.join(DOCS, f"latest-{label}.json")
        by[col] = {r["id"]: r for r in json.load(open(p))["results"]} if os.path.isfile(p) else {}
    icon = {"works": "works", "works_with_gaps": "partial", "fails": "FAILS", "not_run": "not run", "harness_error": "harness error"}

    def cell(r, k, fmt="{}"):
        return fmt.format(r[k]) if r and k in r and r[k] is not None else "-"

    def mem(r):
        # Footprint of the whole environment; older results only had the launcher's
        # process-group RSS (marked *).
        if r and r.get("footprint_mb") is not None:
            return str(r["footprint_mb"])
        return cell(r, "rss_mb") + ("*" if r and r.get("rss_mb") is not None else "")

    lines = ["# vmmate compatibility suite", "",
             f"Generated by `scripts/compat.py report` from `latest-{mine}.json` / `latest-crossover.json`.",
             "Same sandbox, same tools, same measurements for both engines. CrossOver is a comparison-only reference column.", "",
             "| App | Kind | vmmate | CrossOver | window s (vmm / cx) | CPU s to window | idle CPU % | memory MB | notes |",
             "|---|---|---|---|---|---|---|---|---|"]
    score = {"openwine": 0, "crossover": 0}
    for a in apps:
        m, c = by["openwine"].get(a["id"]), by["crossover"].get(a["id"])
        for eng, r in (("openwine", m), ("crossover", c)):
            if r and r["verdict"] == "works":
                score[eng] += 1
        timing = "run_s" if "cli" in a["check"] else "window_s"
        note = ""
        if m and m["verdict"] != "works":
            note = (m.get("stage", "") + ": " + (m.get("reason") or "") + " " + "; ".join(m.get("gaps") or []))[:140]
        if m and m.get("import_gaps"):
            note = (note + " imports: " + "; ".join(m["import_gaps"]))[:200]
        if m and m.get("idle_late_cpu_pct") is not None:
            note = (note + f" idle {m['idle_late_cpu_pct']} % {IDLE_LATE_S} s later").strip()
        if m and m.get("idle_gate"):
            g = m["idle_gate"]
            note = (note + f" IDLE REGRESSION: {g['idle_now']} % vs median {g['idle_median_before']} %").strip()
        lines.append(f"| {a['name']} | {a['toolkit']} | {icon.get(m['verdict']) if m else '-'} | {icon.get(c['verdict']) if c else '-'} | "
                     f"{cell(m, timing)} / {cell(c, timing)} | {cell(m, 'cpu_to_window_s')} / {cell(c, 'cpu_to_window_s')} | "
                     f"{cell(m, 'idle_cpu_pct')} / {cell(c, 'idle_cpu_pct')} | {mem(m)} / {mem(c)} | {note.replace('|', '/')} |")
    lines += ["", f"**Fully working: vmmate {score['openwine']} / {len(apps)}, CrossOver {score['crossover']} / {len(apps)}.**", "",
              "CPU, idle CPU and memory cover every process of the environment (app, Wine services, wineserver, launcher helpers;"
              " `status` usage). idle CPU: over 10 s once the environment is quiet (results from 2026-10-14 on; older ones:"
              " 5 s, 3 s after first paint, which caught Firefox's start-up tail); a non-game app still above"
              f" {QUIET_PCT:g} % gets a second window {IDLE_LATE_S} s later (notes), and IDLE REGRESSION marks an idle CPU"
              f" {IDLE_GATE_PCT:g} % and {IDLE_GATE_POINTS:g} points above the median of its last {IDLE_HISTORY} runs. memory = summed phys_footprint (Activity Monitor's Memory; shared pages counted once; x86_64"
              " processes include Rosetta's runtime). `*` = older result: RSS of the launcher's process group only (for CrossOver"
              " that was its perl launcher, 36 MB, not the app). Timings depend on machine load: see docs/compat/bench-*.md. The CrossOver column is history (2026-10-14/15, through the vmmate sandbox); the same-night comparison with every bottle process counted is docs/compat/bench-vs-20261021.md.", ""]
    lines.append(COMPAT_V1_SECTION)
    open(os.path.join(DOCS, "README.md"), "w").write("\n".join(lines))
    print("\n".join(lines))


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "run":
        cmd_run(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "report":
        cmd_report(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "selftest":
        selftest()
    elif len(sys.argv) > 1 and sys.argv[1] == "selftest-fetch":
        selftest_fetch()
    else:
        print(__doc__)
        sys.exit(2)
