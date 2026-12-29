"""Start records and done markers for test-unit runs (winetest.py, winetest-board.py).

A unit's log `<x>.log` gets `<x>.log.start` before the run and `<x>.log.done` (JSON: exit status,
summary, failing checks, seconds, outcome) after it. "Interrupted" is decided from the runner's
side only:
  - the done marker is missing: the runner itself went away (a lead-session restart, a reboot);
    the unit is run again on resume;
  - the runner received SIGTERM, SIGHUP or SIGINT (install_handlers): units ending after that
    without a summary are interrupted, and the runner starts no new unit.
Any other end of the test process is the engine's: a signal death (the wineserver SIGKILLs a
process that does not exit after its last thread, macOS SIGKILLs on code-signing faults or memory
pressure) is a crash, a unit that printed its summary is never interrupted, and an expired unit
timeout is a timeout.
"""
import json
import os
import re
import signal
import threading
import time
import sys
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

# Wine test modules whose tests use the GPU (Direct3D, OpenGL, Vulkan, video renderers)
GPU_MODULES = re.compile(r"^(d3d|ddraw|dxgi|dxva2|d2d1|dcomp|opengl32|glu32|vulkan|winevulkan|wined3d|evr|mf|"
                         r"quartz|amstream|dxdiag|win32u|gdi32|opencl|winegstreamer)")
# who wrote a record: reclaim only touches environments these runners created
TOOLS = ("winetest-board", "winetest")
LOCKS = os.path.expanduser("~/.vmmate/locks")
ENGINES = os.path.realpath(os.path.expanduser("~/.vmmate/engines"))
# environments winetest.py is using (the board's are under its logs); both runners reclaim both
WINETEST_ENVS = os.path.expanduser("~/.vmmate/cache/winetest-envs")
BOARD_LOGS = os.path.expanduser("~/.vmmate/cache/winetest-board")


# Wine test units that need the internet: under the loopback namespace (product_env) they cannot reach it, by
# design, so a board leaves them out of comparisons and the runners say so. Keyed
# "module|unit" (both arches); the value says what the unit reaches. Measured 2026-10-19 (namespace on vs off,
# lane engine, x86_64): each entry fails, crashes or skips only with the namespace on, at an internet host.
# Not here (bugs, fixed): dplayx (broadcast enumeration), ws2_32:sock's own-name lookup without the namespace.
EGRESS_UNITS = {
    "adsldp|ldap": "ldap.forumsys.com (skips its LDAP checks)",
    "crypt32|cert": "revocation lists on the internet (CRYPT_E_REVOCATION_OFFLINE)",
    "crypt32|chain": "the winehq.org intermediate certificate by its AIA URL (the test then crashes on the short chain)",
    "ieframe|webbrowser": "test.winehq.org",
    "mshtml|events": "test.winehq.org",
    "mshtml|htmldoc": "test.winehq.org",
    "mshtml|script": "test.winehq.org",
    "mshtml|xmlhttprequest": "test.winehq.org",
    "msxml3|httpreq": "test.winehq.org",
    "qmgr|job": "a BITS download from test.winehq.org",
    "secur32|schannel": "test.winehq.org:443 (fewer checks)",
    "urlmon|protocol": "test.winehq.org",
    "urlmon|url": "test.winehq.org",
    "winhttp|notification": "test.winehq.org",
    "winhttp|winhttp": "test.winehq.org, ws.ifelse.io (websocket echo)",
    "wininet|http": "test.winehq.org",
    "wldap32|parse": "ldap.forumsys.com (the test then crashes)",
    # board-fix4 2026-10-21: under NO_LAN_PROFILE (no name lookups) these two crash on the NULL result of a
    # failed internet name lookup (dnsapi query.c:115 DnsQuery_W("winehq.org"), ws2_32 protocol.c:2078
    # GetAddrInfoExW("test.winehq.org") then result->ai_blob); ieframe ie navigates to test.winehq.org
    "dnsapi|query": "winehq.org name lookups (the test then crashes on the NULL record list)",
    "ieframe|ie": "test.winehq.org (navigation error, then waits for the document)",
    "ws2_32|protocol": "test.winehq.org name lookup through GetAddrInfoExW (the test then crashes on the NULL result)",
}

# "Offline by policy" (board-fix4 2026-10-21): a crash or timeout of an EGRESS_UNITS unit is left out of a
# board's headline crash/timeout counts only when its log shows the failed internet access itself: one line
# matching the unit's pattern here (Wine's own failure message for the unreachable host: WinHttp 12007
# ERROR_WINHTTP_NAME_NOT_RESOLVED, wininet 12007, urlmon/mshtml INET_E_DOWNLOAD_FAILURE 0x800c0008, LDAP
# server down, DNS 9002, WSAHOST_NOT_FOUND 11001, ...). Without such a line it stays a crash or timeout. The line
# alone does not prove the unit went no further (the access fails early in every run), so the bucket also keeps
# where the unit stopped (last_site) and a board where it crashes elsewhere, or crashes where it hung, counts that as
# the engine's (winetest-board.py compare). mshtml events/xmlhttprequest, ieframe ie and qmgr job print no
# host-specific line, so their patterns are generic and rely on that site check.
EGRESS_EVIDENCE = {
    "adsldp|ldap": r"ldap\.c:\d+: Tests skipped: server is down",
    "crypt32|cert": r"cert\.c:\d+: Test failed: got 80092013",
    "crypt32|chain": r"chain\.c:\d+: Test failed: (?:simple_)?chain->TrustStatus\.dwErrorStatus = 1000[01]\b",
    "dnsapi|query": r"query\.c:\d+: Test failed: got 9002\b",
    "ieframe|ie": r"ie\.c:\d+: Test failed: unexpected call Invoke_NAVIGATEERROR",
    "ieframe|webbrowser": r"webbrowser\.c:\d+: Test failed: unexpected url .*ERROR\.HTM\?0x800c0008#http://test\.winehq\.org/",
    "mshtml|events": r"events\.c:\d+: Test failed: unexpected call img_onerror",
    "mshtml|htmldoc": r"htmldoc\.c:\d+: Test failed: Incorrect error code: -2146697208",
    "mshtml|script": r"script\.c:\d+: Test failed: .*extern_http_script_rs",
    "mshtml|xmlhttprequest": r"xmlhttprequest\.c:\d+: Test failed: send failed: 80004005",
    "msxml3|httpreq": r"httpreq\.c:\d+: Test failed: Unexpected hr 0x800c0008",
    "qmgr|job": r"job\.c:\d+: Test failed: unexpected state: 4\b",
    "secur32|schannel": r"schannel\.c:\d+: Tests skipped: Can't resolve \"test\.winehq\.org\"",
    "urlmon|protocol": r"protocol\.c:\d+: Test failed: hrResult = 800c0008",
    "urlmon|url": r"url\.c:\d+: Test failed: (?:binding failed|IMoniker_BindToStorage failed): 800c0008",
    "winhttp|notification": r"notification\.c:\d+: Test failed: failed to send request 12007\b",
    "winhttp|winhttp": r"winhttp\.c:\d+: Test failed: WinHttpSendRequest failed: 12007\b",
    "wininet|http": r"http\.c:\d+: Test failed: req_error = 12007\b",
    "wldap32|parse": r"parse\.c:\d+: Tests skipped: test server can't be reached",
    "ws2_32|protocol": r"protocol\.c:\d+: Test failed: overlapped result is 11001\b",
}
assert set(EGRESS_EVIDENCE) == set(EGRESS_UNITS), set(EGRESS_EVIDENCE) ^ set(EGRESS_UNITS)


def offline_evidence(module, unit, text):
    """The log line that shows `module|unit` failed to reach the internet (EGRESS_EVIDENCE), or None."""
    pat = EGRESS_EVIDENCE.get(f"{module}|{unit}")
    if not pat:
        return None
    rx = re.compile(r"^(?:[0-9a-f]{4}:)?\S*?" + pat)
    for ln in text.splitlines():
        if rx.match(ln.strip()):
            return ln.strip()[:200]
    return None


_RX_SITE = re.compile(r"^(?:[0-9a-f]{4}:)?\S*?(\w[\w.-]*\.c:\d+):")


def last_site(text):
    """The last test-source line (`file.c:line`) a unit log printed: where a crashed or hung unit stopped.
    An offline unit keeps it (winetest-board.py offline_units "site"), and a later board where the same unit
    stops elsewhere counts that as a new crash or timeout: the evidence line alone does not prove the unit
    went no further than the failed internet access (security review 2026-10-21)."""
    site = None
    for ln in text.splitlines():
        if m := _RX_SITE.match(ln.strip()):
            site = m.group(1)
    return site


# Units that open an audio capture stream (microphone): Wine's winecoreaudio asks macOS for microphone
# access when a capture stream starts, and a test run must never trigger a TCC prompt (camera, microphone,
# screen, accessibility). These units run with winecoreaudio.drv disabled, so mmdevapi,
# dsound, winmm and the media stacks see no audio device at all ("no device" paths, render included).
# The prompt comes at IAudioClient_Initialize on a capture endpoint (winecoreaudio unix_create_stream asks
# AVCaptureDevice for access while it is undetermined); mmdevapi render initializes a capture client and winmm mci
# records. Enumerating capture devices is not safe either on an engine without the capture gate: coreaudiod asked
# tccd for the Microphone (TCCAccessRequest, prompt_type 1) when a probe only listed input endpoints (measured
# 2026-10-20). Engines with the capture gate (engine patches 0145 and 0149)
# list no capture endpoint and open no input unit unless VMMATE_CAPTURE has "mic", which no test run sets.
# Render is not safe either without the render gate (engine patch 0155): an output unit on a device
# that also has input streams (a virtual meeting device, a USB headset) makes coreaudiod send tccd a real (not
# preflight) Microphone request on the client's behalf; with the render gate such devices are not render endpoints.
# (Every CoreAudio client also brings three preflight requests from coreaudiod at start: those never prompt.)
NO_MIC_UNITS = {("mmdevapi", "capture"), ("mmdevapi", "render"), ("dsound", "capture"), ("dsound", "duplex"),
                ("winmm", "capture"), ("winmm", "mci"), ("qcap", "audiorecord"), ("dpvoice", "voice"),
                ("windows.media.speech", "speech")}


# A Wine program a test runner starts itself (outside the controller, so outside vmmate's sandbox) must never
# reach the Mac's local network: a send to a LAN address, a broadcast or multicast, or Bonjour, makes macOS ask
# "Allow 'wine' to find devices on local networks?" (raised by an unconfined iphlpapi/ws2_32
# test run). Nothing of ours may raise a privacy prompt, so every such program runs under this profile: everything
# allowed except IP traffic other than loopback and the mDNSResponder socket (Bonjour, name lookups). Confined
# environments never reach it anyway (their profile allows no IP at all, and the namespace makes their sockets
# AF_UNIX); tests that need the internet are unitrun.EGRESS_UNITS, left out of comparisons.
# Rule order matters (the last matching rule wins): with the mDNSResponder deny last, loopback connects were
# refused too (EPERM for 127.0.0.1 and ::1: every loopback-socket probe and test timed out; ref-refresh5,
# 2026-10-20), so it comes first and the localhost allow last among the network rules.
NO_LAN_PROFILE = ('(version 1)(allow default)'
                  '(deny network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))'
                  '(deny network-outbound (remote ip))'
                  '(allow network-outbound (remote ip "localhost:*"))'
                  # and no microphone or camera: the engine's capture gate also asks the sandbox
                  # (design 1.4), so a test program that sets VMMATE_CAPTURE still sees none
                  '(deny device-microphone device-camera)')


_NO_LAN_WINES = set()


def no_lan(wine):
    """From now on every subprocess this runner starts with `wine` (its first argument, as a list) runs under
    NO_LAN_PROFILE (sandbox-exec execs the program: same pid, so process-group handling is unchanged). Several
    engines may be registered. A runner that is itself inside a sandbox cannot apply another one: every unit then
    fails at once ("sandbox_apply: Operation not permitted"), never silently unconfined. Names outside /etc/hosts
    do not resolve under it, so units that resolve names differ from baselines recorded without it."""
    import subprocess
    _NO_LAN_WINES.add(str(wine))
    if getattr(subprocess.Popen, "_vmmate_no_lan", False):
        return
    base = subprocess.Popen

    class NoLanPopen(base):
        _vmmate_no_lan = True

        def __init__(self, args, *a, **kw):
            if isinstance(args, (list, tuple)) and args and str(args[0]) in _NO_LAN_WINES:
                args = ["/usr/bin/sandbox-exec", "-p", NO_LAN_PROFILE, *args]
            super().__init__(args, *a, **kw)

    subprocess.Popen = NoLanPopen


def no_mic_env(env, module, unit):
    """`env` for one unit: with winecoreaudio.drv disabled (WINEDLLOVERRIDES) when the unit is in
    NO_MIC_UNITS, so it never reaches CoreAudio's microphone authorization; otherwise `env` itself."""
    if (module, unit) not in NO_MIC_UNITS:
        return env
    # Opt-in for the audio lanes (WX-7), never a default: mmdevapi:render with the driver on, on an engine with
    # the capture and render gates (patches 0145/0149/0155; no capture endpoint, no output unit on a device with
    # input streams), under NO_LAN_PROFILE's (deny device-microphone). Capture units stay disabled.
    if (module, unit) == ("mmdevapi", "render") and os.environ.get("VMMATE_TEST_RENDER_AUDIO") == "1":
        return env
    cur = env.get("WINEDLLOVERRIDES")
    return {**env, "WINEDLLOVERRIDES": f"{cur};winecoreaudio.drv=" if cur else "winecoreaudio.drv="}


def product_env(prefix=None):
    """What every confined process of a vmmate environment gets and a test run started outside the
    controller would miss (crates/vmmate/src/policy.rs child_env): the loopback namespace
    (VMMATE_NETNS=1, unless the runner's own environment says 0, as the controller honours). The
    controller's wineboot starts the environment's wineserver with it, so a test process without it
    would be a namespace-off client on a namespace-on server: its sends name IP addresses on AF_UNIX
    sockets (EADDRNOTAVAIL). Runner overrides (--a/--b, board env) still win."""
    env = {"VMMATE_NETNS": "0" if os.environ.get("VMMATE_NETNS") == "0" else "1"}
    # the virtual network adapter: off only when the runner says so
    if os.environ.get("VMMATE_VIRTUAL_ADAPTER") == "0":
        env["VMMATE_VIRTUAL_ADAPTER"] = "0"
    if prefix:
        env["VMMATE_HOSTNAME"] = env_host_name(prefix)
    return env


def env_host_name(prefix):
    """The environment's machine name (crates/vmmate/src/hostid.rs env_host_name): VMMATE- and six
    characters from the FNV-1a hash of the environment directory's name."""
    h = 0xcbf29ce484222325
    for b in os.path.basename(os.path.normpath(prefix)).encode():
        h = ((h ^ b) * 0x100000001b3) & 0xffffffffffffffff
    alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
    out = "VMMATE-"
    for _ in range(6):
        out += alphabet[h % len(alphabet)]
        h //= len(alphabet)
    return out
# GPU environments are never stopped or destroyed in the boot they ran in; this many may be kept per boot
# (APFS clones: small), beyond it GPU runs are refused instead of anything being killed
GPU_ENV_CAP = 20


def env_records():
    import glob
    return (glob.glob(os.path.join(BOARD_LOGS, "*", "*", "*", "env*.json"))
            + glob.glob(os.path.join(BOARD_LOGS, "*", "env*.json"))
            + glob.glob(os.path.join(WINETEST_ENVS, "*.json")))


def gpu_envs_this_boot():
    """GPU environments kept in this boot (records of both runners)."""
    now, n = boot_id(), 0
    for p in env_records():
        try:
            rec = json.load(open(p))
        except (OSError, ValueError):
            continue
        if isinstance(rec, dict) and rec.get("gpu") and (not rec.get("boot") or not now or rec.get("boot") == now):
            n += 1
    return n


def gpu_blocked():
    """The host-wide GPU stop (check.sh gpu_gate, scripts/gpu-health.py), or None."""
    p = os.path.join(LOCKS, "gpu-blocked")
    return (open(p).read().strip() or "set") if os.path.exists(p) else None


def gpu_health_rc(cached=False):
    """scripts/gpu-health.py's exit status: 0 healthy, 2 wedged (the only one that may block the host),
    3 the probe could not run (helper not built or a step failed at once: health unknown, not a wedge).
    cached=True (a check right after taking gpu-tests, before any GPU work): a healthy answer of the
    last 60 s in this boot on this GPU is reused (gpu-health.py --cached; GPU_HEALTH_CACHE=0 off). A
    check after a unit failed or timed out never passes it."""
    import subprocess
    here = os.path.dirname(os.path.abspath(__file__))
    try:
        return subprocess.run(["python3", "-I", os.path.join(here, "gpu-health.py")] + (["--cached"] if cached else []),
                              capture_output=True,
                              timeout=HEALTH_TIMEOUT).returncode
    except (OSError, subprocess.TimeoutExpired):
        return 3  # could not check


def gpu_healthy():
    return gpu_health_rc() == 0


def ancestors(pid=None):
    """Process ids above `pid` (default: this process) up to launchd, by ppid (empty when ps fails)."""
    import subprocess
    out, cur = [], pid or os.getpid()
    for _ in range(64):
        try:
            ppid = int(subprocess.run(["ps", "-o", "ppid=", "-p", str(cur)], capture_output=True, text=True,
                                      timeout=PS_TIMEOUT).stdout.strip() or 0)
        except (OSError, ValueError, subprocess.TimeoutExpired):
            break
        if ppid <= 1:
            break
        out.append(ppid)
        cur = ppid
    return out


_ancestors_impl = ancestors
GPU_LOCK_VAR = "VMMATE_LOCK_GPU_TESTS"  # scripts/with-lock.sh's token variable for the gpu-tests lock
LOCK_NOPID_S = 30  # a lock without a pid this long: a leftover of an older version of the protocol
LOCK_MUTEX_S = 60  # a takeover mutex without a pid this old was left by a dead taker
LOCK_TICKET_S = 120  # a queue ticket its waiter has not touched this long is skipped (lock-lib.sh LK_TICKET_S)
LOCK_ERR_TRIES = 5  # failed lock creations in a row (not a lock in the way) before GpuLock gives up


def _start(pid):
    """A process's start time as lock-lib.sh's lk_start records it (ps lstart under LC_ALL=C TZ=UTC0,
    spaces squeezed; its text otherwise follows the caller's locale and time zone), '' if ps does not
    answer."""
    import subprocess
    try:
        out = subprocess.run(["/bin/ps", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True,
                             env={"LC_ALL": "C", "TZ": "UTC0", "PATH": "/bin:/usr/bin"},
                             timeout=PS_TIMEOUT).stdout
    except (OSError, subprocess.TimeoutExpired):
        return ""
    return " ".join(out.split())


def _alive(pid, start=None):
    """Whether a lock holder lives, as lock-lib.sh's lk_alive: dead only when it is gone (ESRCH) or its
    pid now belongs to a process started at another time; EPERM or a ps failure counts as alive."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except OSError:
        return True
    if not start:
        return True
    now = _start(pid)
    return not now or now == start


def _age(path):
    try:
        return time.time() - os.stat(path).st_mtime
    except OSError:
        return 0.0


def _read(path, name):
    try:
        return open(os.path.join(path, name)).read().strip()
    except OSError:
        return ""


def lock_create(path, token=None):
    """Atomically a lock dir `path` with this process's pid, start time (and token): filled in
    <path>.new.<pid>, then renamed onto `path` (a rename onto an existing, non-empty lock fails).
    True when created."""
    import shutil
    tmp = f"{path}.new.{os.getpid()}"
    shutil.rmtree(tmp, ignore_errors=True)
    try:
        os.makedirs(tmp)
        open(os.path.join(tmp, "pid"), "w").write(f"{os.getpid()}\n")
        open(os.path.join(tmp, "start"), "w").write(_start(os.getpid()) + "\n")
        if token:
            open(os.path.join(tmp, "token"), "w").write(token + "\n")
    except OSError:
        shutil.rmtree(tmp, ignore_errors=True)
        raise
    import errno
    try:
        os.rename(tmp, path)
        return True
    except OSError as e:
        shutil.rmtree(tmp, ignore_errors=True)
        if e.errno in (errno.ENOTEMPTY, errno.EEXIST) or os.path.exists(path):
            return False  # held (or another taker's lock in place by now)
        raise  # any other failure is an error, not a busy lock (GpuLock retries it LOCK_ERR_TRIES times)


def lock_queue_dir(path):
    """The FIFO queue of a lock's waiters (lock-lib.sh lk_qdir): <locks>/.<name>.queue, created mode 700;
    a symlink there is refused."""
    q = os.path.join(os.path.dirname(path), "." + os.path.basename(path) + ".queue")
    os.makedirs(q, exist_ok=True)
    if os.path.islink(q) or not os.path.isdir(q):
        raise OSError(f"{q} is not a directory")
    try:
        os.chmod(q, 0o700)
    except OSError:
        pass
    return q


def lock_enqueue(q):
    """A ticket at the back of queue `q` (lock-lib.sh lk_enqueue): <unix s>.<ns>.<pid> (with LK_PRIORITY=1,
    "0" + that: at the back of the priority tickets, ahead of every normal one) holding this
    process's pid and start time, written at .tmp.<pid> (O_EXCL, no symlink followed) and renamed in."""
    pid = os.getpid()
    s, ns = divmod(time.time_ns(), 10**9)
    prio = "0" if os.environ.get("LK_PRIORITY") == "1" else ""  # lock-lib.sh: ahead of normal tickets
    tmp, name = os.path.join(q, f".tmp.{pid}"), os.path.join(q, prio + "%010d.%09d.%d" % (s, ns, pid))
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    try:
        with os.fdopen(fd, "w") as f:
            f.write(f"{pid}\n{_start(pid)}\n")
        os.rename(tmp, name)
    except OSError:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    return name


def lock_ahead(q, mine, need_sum=False):
    """Whether a live waiter's ticket is ahead of ours (`mine`: our ticket's name; None: any live ticket),
    as lock-lib.sh lk_ahead: a ticket whose pid is dead (gone, or started at another time), that has no
    pid for LOCK_NOPID_S, or that its waiter has not touched for LOCK_TICKET_S is removed and skipped.
    need_sum=True: instead the number of slots the live tickets ahead need (third line, else 1; lk_ahead's
    LK_AHEAD), for a lock with several slots."""
    import stat
    total = 0
    try:
        entries = os.listdir(q)
    except OSError:
        return 0 if need_sum else False
    for n in entries:  # temporary files of dead waiters
        p = n[5:] if n.startswith(".tmp.") else ""
        if p.isascii() and p.isdigit() and len(p) <= 10 and int(p) < 2**31 and not _alive(int(p)):
            _unlink(os.path.join(q, n))
    names = sorted(n for n in entries if n[:1].isascii() and n[:1].isdigit())
    for n in names:
        if mine and n >= mine:
            break
        t = os.path.join(q, n)
        try:
            if not stat.S_ISREG(os.lstat(t).st_mode):
                continue  # not a ticket (the shell side skips these too)
            with open(t, errors="replace") as f:
                lines = f.read(4096).split("\n")
        except OSError:
            continue  # gone meanwhile
        p, st = lines[0].strip(), (lines[1].strip() if len(lines) > 1 else "")
        if mine and (n.rsplit(".", 1)[-1] == mine.rsplit(".", 1)[-1] or p == mine.rsplit(".", 1)[-1]):
            _unlink(t)  # an older ticket of our own is never ahead of us (lock-lib.sh lk_ahead)
            continue
        if not (p.isascii() and p.isdigit() and len(p) <= 10):
            if _age(t) > LOCK_NOPID_S:
                _unlink(t)
                continue
            if not need_sum:
                return True
            total += 1
            continue
        try:
            alive = _alive(int(p), st)
        except (OverflowError, ValueError):
            alive = True  # as the shell side: then only the LOCK_TICKET_S rule applies
        if not alive or _age(t) > LOCK_TICKET_S:
            _unlink(t)
            continue
        if not need_sum:
            return True
        w = lines[2].strip() if len(lines) > 2 else ""
        total += int(w) if w in tuple("123456789") else 1
    return total if need_sum else False


def _unlink(p):
    try:
        os.unlink(p)
    except OSError:
        pass


def lock_clean_new(path):
    """Remove leftovers whose pid is gone: <path>.new.<pid>, <path>.takeover.new.<pid> and
    <path>.takeover.dead.<pid>."""
    import glob
    import shutil
    e = glob.escape(path)
    for d in glob.glob(e + ".new.*") + glob.glob(e + ".takeover.new.*") + glob.glob(e + ".takeover.dead.*"):
        pid = d.rsplit(".", 1)[1]
        if pid.isdigit() and not _alive(int(pid)):
            shutil.rmtree(d, ignore_errors=True)


def _drop_mutex(mutex):
    """Release a takeover mutex only if it is still ours: aside, check its pid, remove; one that is
    another taker's goes back (if that fails it stays aside until the dead-pid cleanup takes it)."""
    import glob
    import shutil
    aside = f"{mutex}.dead.{os.getpid()}"
    for n in range(5):
        try:
            os.rename(mutex, aside)
            break
        except OSError:
            # an aside dir in the way (another releaser's) can clear in a moment: retry a few times
            if n == 4 or not glob.glob(glob.escape(mutex) + ".dead.*"):
                return
            time.sleep(0.1)
    if _read(aside, "pid") == str(os.getpid()):
        shutil.rmtree(aside, ignore_errors=True)
    else:
        try:
            os.rename(aside, mutex)
        except OSError:
            pass  # left aside: removed by lock_clean_new once this process is gone


def lock_takeover(path, seen, seen_start):
    """Remove lock dir `path` if it is still the dead (holder `seen` started `seen_start`) or pid-less
    (`seen` None) lock, under the mutex <path>.takeover (created like a lock, holding its taker's pid;
    stale when that pid is dead or, without a pid, after LOCK_MUTEX_S), so that two waiters cannot both
    remove it (one would remove the other's fresh lock). True when the mutex was taken (retry at once)."""
    import shutil
    mutex = path + ".takeover"
    if not lock_create(mutex):
        mp = _read(mutex, "pid")
        if (mp.isdigit() and not _alive(int(mp), _read(mutex, "start"))) \
                or (not mp and os.path.isdir(mutex) and _age(mutex) > LOCK_MUTEX_S):
            # aside first, then check it is still the stale one judged (not a new taker's)
            aside = f"{mutex}.dead.{os.getpid()}"
            try:
                os.rename(mutex, aside)
            except OSError:
                return False
            if _read(aside, "pid") == mp:
                shutil.rmtree(aside, ignore_errors=True)
            else:
                try:
                    os.rename(aside, mutex)
                except OSError:
                    pass  # left aside: removed by lock_clean_new once this process is gone
        return False
    try:
        now, now_st = _read(path, "pid"), _read(path, "start")
        now = int(now) if now.isdigit() else None
        if now == seen and now_st == (seen_start or "") and (
                (now is not None and not _alive(now, now_st))
                or (now is None and os.path.isdir(path) and _age(path) > LOCK_NOPID_S)):
            shutil.rmtree(path, ignore_errors=True)
    finally:
        _drop_mutex(mutex)
    return True


class Stopped(Exception):
    """The runner was told to stop (install_handlers) while it waited: it starts nothing more."""


class LockBusy(TimeoutError):
    """GpuLock(max_wait_s=...) waited that long."""


class LockSelfDeadlock(RuntimeError):
    """The lock this runner waits for is held by its own wrapper in a way it cannot re-enter."""


def qr_extension():
    """Seconds a queue-runner job's deadline is extended by (QR2): the time it spent parked or frozen in
    the runner's quiet windows, read from QR_EXTEND_FILE ("<total s> <start of the current park or 0>", written by
    scripts/queue-runner.py), capped at QR_EXTEND_MAX; 0 outside the runner or when the file is unreadable."""
    path, cap = os.environ.get("QR_EXTEND_FILE", ""), os.environ.get("QR_EXTEND_MAX", "")
    if not path or not cap.isdigit():
        return 0
    try:
        w = open(path).read(200).split()
        total, since = int(w[0]), int(w[1])
    except (OSError, ValueError, IndexError):
        return 0
    return min(int(cap), total + (max(0, int(time.time()) - since) if since else 0))


def lk_deadline():
    """LK_DEADLINE (absolute unix time) plus qr_extension(), or None when LK_DEADLINE is unset."""
    dl = os.environ.get("LK_DEADLINE", "")
    return int(dl) + qr_extension() if dl.isdigit() else None


def deadline_passed():
    """True once LK_DEADLINE (absolute unix time, plus a queue-runner extension) is past: a long harness starts no
    further unit."""
    dl = lk_deadline()
    return dl is not None and time.time() >= dl


def lock_wait_limit(name, default_s):
    """Seconds a waiter may still wait (None = forever) from LK_MAX_WAIT (0 = forever; unset/invalid:
    default_s) and LK_DEADLINE (absolute unix time, plus a queue-runner extension), the smaller; lock-lib.sh's
    rule."""
    raw = os.environ.get("LK_MAX_WAIT", "")
    mx = int(raw) if raw.isdigit() else default_s
    lim = float(mx) if mx > 0 else None
    dl = lk_deadline()
    if dl is not None:
        left = max(0.0, dl - time.time())
        lim = left if lim is None else min(lim, left)
    return lim


# ---- queue-runner parking (QR2). A job the runner starts with QR_PARK=1 and QR_PARK_DIR=<its job dir>
# parks at its next outermost lock take (GpuLock, SlotLock, compat-v1 base_lock) while a quiet window marker is
# on, instead of being frozen: it holds no lock and is between two units, so no in-flight timeout runs. The
# runner sees the park through <QR_PARK_DIR>/parked.<pid> (park time, then the pid's start time), which exists
# only while a thread of this process waits in qr_park() AND the process holds none of those locks (qr_held).
# <QR_PARK_DIR>/parkable.<pid> (the pid's start time) says the process takes locks through qr_park at all
# (written on its first qr_park call, not on import: a helper that imports unitrun but takes no lock must not
# look parkable).
_park = {"held": 0, "parked": 0, "on": False, "start": None, "pid": None}
_park_mu = threading.Lock()


def _park_dir():
    return os.environ.get("QR_PARK_DIR") if os.environ.get("QR_PARK") == "1" else None


def _park_file(kind):
    return os.path.join(_park_dir(), f"{kind}.{os.getpid()}")


def _park_sync():
    """(under _park_mu) parked.<pid> exists iff a thread parks and the process holds no lock."""
    if not _park_dir():
        return
    want = _park["parked"] > 0 and _park["held"] == 0
    if want == _park["on"]:
        return
    f = _park_file("parked")
    try:
        if want:
            tmp = f + ".tmp"
            with open(tmp, "w") as fh:
                fh.write(f"{int(time.time())}\n{_park['start']}\n")
            os.replace(tmp, f)
        else:
            os.unlink(f)
    except OSError:
        pass
    _park["on"] = want


def qr_held(delta):
    """A lock of this process was taken (+1) or released (-1): parked.<pid> must not exist while one is held."""
    with _park_mu:
        _park["held"] = max(0, _park["held"] + delta)
        _park_sync()


def qr_park():
    """Before an outermost lock take: while the quiet marker is on (quiet_reason) and this is a QR_PARK=1 job,
    wait (parked, every 2 s) until the marker goes or the runner is told to stop. Returns the seconds parked.
    The wait does not count against the lock's own wait limit (callers park before they start their clock)."""
    if not _park_dir():
        return 0.0
    with _park_mu:
        if _park["pid"] != os.getpid():  # first call in this process (a fork starts over): it can park
            _park.update(pid=os.getpid(), start=_start(os.getpid()) or "", on=False, parked=0, held=0)
            try:
                with open(_park_file("parkable"), "w") as fh:
                    fh.write(f"{_park['start']}\n")
            except OSError:
                pass
    if not quiet_reason():
        return 0.0
    t0 = time.time()
    with _park_mu:
        _park["parked"] += 1
        _park_sync()
    try:
        while quiet_reason() and not stopping():
            time.sleep(2.0)
    finally:
        with _park_mu:
            _park["parked"] -= 1
            _park_sync()
    if stopping():
        raise Stopped("stopped while parked for a quiet window")
    return time.time() - t0


class GpuLock:
    """The host-wide GPU test lock, by scripts/lock-lib.sh's protocol (with-lock.sh gpu-tests, check.sh
    gpu_gate): a directory with the holder's pid, its start time and a random token, created atomically
    (rename); released only while its token is still ours; a dead (gone, or pid reused) or pid-less
    lock is taken over under a takeover mutex.

    Re-entrant: when this process's environment carries the lock's current token (GPU_LOCK_VAR, which
    with-lock.sh and gpu_gate export to what they run) AND the recorded holder is an ancestor of this
    process, the lock is already ours and is neither waited for nor released here (2026-10-17: without
    this, winetest.py under with-lock.sh gpu-tests waited forever on its wrapper's lock). Ancestry alone
    is not trusted: a reused pid of a long-lived shared ancestor (a shell, tmux) must not let unrelated
    runners skip the lock. A failed ancestor walk (ps) means wait; it is retried every `walk_retry`
    waits.
    The token is not put into this process's environment (a runner's other threads start children
    too): env() is what a GPU child that may take the lock itself gets.
    Waiting is first come, first served across GpuLock and lock-lib.sh takers (a ticket in
    <locks>/.gpu-tests.queue, lock_enqueue/lock_ahead); the ticket goes when __enter__ ends either way.
    Limit: if the wrapper that holds the lock is SIGKILLed while the runner works under it, the lock
    directory stays with a dead pid and the runner's current test finishes without a live holder; the
    next taker takes the dead lock over before its own GPU work."""

    def __init__(self, max_wait_s=None, walk_retry=15, sleep_s=2.0):
        # give up (LockBusy) instead of waiting forever; None: LK_MAX_WAIT (default 7200 s, 0 = forever)
        # and LK_DEADLINE, as with-lock.sh (an explicit value wins, still capped by LK_DEADLINE)
        self.max_wait_s = self._explicit = max_wait_s
        self.walk_retry, self.sleep_s = walk_retry, sleep_s

    def _ours(self, holder):
        tok = os.environ.get(GPU_LOCK_VAR)
        cur = _read(self.path, "token")
        if not tok or tok != cur:
            return False
        if self._mine is None or (not self._mine and self._tries % self.walk_retry == 0):
            self._mine = set(ancestors())
            self.walks += 1
        if holder in self._mine:
            self.token = cur
            return True
        return False

    def __enter__(self):
        import secrets
        os.makedirs(LOCKS, exist_ok=True)
        self.path = os.path.join(LOCKS, "gpu-tests")
        self.owned, self.token = False, None
        self._mine, self._tries, self.walks = None, 0, 0
        tok = os.environ.get(GPU_LOCK_VAR)
        reentry = bool(tok and _read(self.path, "token") == tok)
        if not reentry:  # a re-entry (our wrapper holds it) never parks
            qr_park()
        env_lim = lock_wait_limit("gpu-tests", 7200)
        self.max_wait_s = self._explicit if self._explicit is not None else env_lim
        if self._explicit is not None and env_lim is not None and lk_deadline() is not None:
            self.max_wait_s = min(self._explicit, env_lim)
        q = lock_queue_dir(self.path)
        t0 = time.monotonic()
        # QR3: a taker outside the runner's jobs (no QR_PARK) waits out the quiet window before it queues, within
        # the same wait bound (lock-lib.sh lk_admit gpu-tests)
        why0 = None
        while not reentry and (why := quiet_reason()):
            if why0 is None:
                why0 = why
                os.write(2, f"lock: gpu-tests: waiting for admission ({why})\n".encode())
            if self.max_wait_s is not None and time.monotonic() - t0 >= self.max_wait_s:
                waitlog("giveup", "gpu-tests", "-", round(time.monotonic() - t0), "-", why0)
                raise LockBusy(f"{self.path}: {why0} lasted past the wait limit ({self.max_wait_s:.0f} s)")
            time.sleep(min(10.0, max(self.sleep_s, 0.2)))
        if why0 is not None:
            waitlog("admit", "gpu-tests", "-", round(time.monotonic() - t0), "-", why0)
        ticket, errs, warned = None, 0, False
        try:
            while True:
                lock_clean_new(self.path)
                h, hst = _read(self.path, "pid"), _read(self.path, "start")
                holder = int(h) if h.isdigit() else None
                if os.path.isdir(self.path):
                    if holder is None:
                        if _age(self.path) > LOCK_NOPID_S and lock_takeover(self.path, None, ""):
                            continue
                    elif not _alive(holder, hst):
                        if lock_takeover(self.path, holder, hst):
                            continue
                    elif self._ours(holder):
                        return self  # held by our own wrapper
                    elif holder == os.getppid() and not _read(self.path, "token"):
                        # our own parent holds it without a token: a with-lock.sh from before this
                        # protocol (2026-10-17: winetest.py under an old copy in a lane worktree waited for
                        # its own wrapper for 11 hours). Waiting can never succeed; fail at once.
                        raise LockSelfDeadlock(f"{self.path} is held by this runner's own parent (pid {holder}) "
                                               f"without a token: an old scripts/with-lock.sh (rebase the worktree)")
                # our ticket: still there (touched: we still wait), else we queue again at the back
                if ticket:
                    try:
                        os.utime(ticket)
                    except OSError:
                        ticket = None
                mine = os.path.basename(ticket) if ticket else None
                err = False
                ahead = lock_ahead(q, mine)
                if not os.path.isdir(self.path) and not ahead:
                    token = secrets.token_hex(8)
                    try:
                        if lock_create(self.path, token):
                            self.owned, self.token = True, token
                            qr_held(1)
                            return self
                        errs = 0
                    except OSError:
                        # not a lock in the way (lock_create tells those apart): retried, an error only
                        # after LOCK_ERR_TRIES failed tries in a row
                        errs += 1
                        if errs >= LOCK_ERR_TRIES:
                            raise
                        err = True
                if not ticket and not err:
                    try:
                        ticket = lock_enqueue(q)
                        continue
                    except OSError as e:
                        if not warned:
                            import sys
                            print(f"GpuLock: could not queue in {q} ({e}): waiting without a ticket", file=sys.stderr)
                        warned = True
                if stopping():
                    raise Stopped("stopped while waiting for the gpu-tests lock")
                self._tries += 1
                if self.max_wait_s is not None and time.monotonic() - t0 >= self.max_wait_s:
                    raise LockBusy("gpu-tests lock busy")
                # the head of the queue tries every second at least
                nap = min(self.sleep_s, 30.0)  # a waiter touches its ticket well within LOCK_TICKET_S
                time.sleep(nap if err or ahead else min(nap, 1.0))
        finally:
            if ticket:
                try:
                    os.unlink(ticket)
                except OSError:
                    pass

    def env(self):
        """The variable a GPU child of this lock gets (so a lock taker inside it re-enters)."""
        return {GPU_LOCK_VAR: self.token} if self.token else {}

    def __exit__(self, *_):
        import shutil
        if self.owned and _read(self.path, "token") == self.token:
            shutil.rmtree(self.path, ignore_errors=True)
        if self.owned:
            qr_held(-1)
            self.owned = False


def lock_var(name):
    """lock-lib.sh lk_var: the token variable of lock `name` (VMMATE_LOCK_<NAME>)."""
    import re
    return "VMMATE_LOCK_" + re.sub(r"[^A-Z0-9_]", "", name.upper().replace("-", "_"))


def lock_nslots(name):
    """lock-lib.sh lk_nslots: gpu-tests 1; heavy-build and apps 2, light-build 3, others 1; LK_NSLOTS_<NAME>
    (1-9) overrides."""
    if name == "gpu-tests":
        return 1
    v = os.environ.get("LK_NSLOTS_" + lock_var(name)[len("VMMATE_LOCK_"):], "")
    if len(v) == 1 and v in "123456789":
        return int(v)
    return {"heavy-build": 2, "apps": 2, "light-build": 3}.get(name, 1)


SWAP_SAMPLES = os.path.join(LOCKS, ".swap-samples")


def host_pressure():
    """lock-lib.sh lk_pressure: why the host should not start another build or app now, or None
    (memory_pressure free % < LK_ADMIT_FREE 25, swap grown > LK_ADMIT_SWAP_MB 512 within 60 s, 1-minute
    load > LK_ADMIT_LOAD 12). Records a swap sample in <locks>/.swap-samples as the shell side does."""
    import re
    import subprocess

    def num(var, d):
        try:
            return float(os.environ.get(var, d))
        except ValueError:
            return float(d)
    try:
        out = subprocess.run(["memory_pressure", "-Q"], capture_output=True, text=True, timeout=10).stdout
        m = re.search(r"free percentage: *(\d+)%", out)
        if m and int(m.group(1)) < num("LK_ADMIT_FREE", 25):
            return f"memory free {m.group(1)}% < {num('LK_ADMIT_FREE', 25):g}%"
    except (OSError, subprocess.TimeoutExpired):
        pass
    try:
        out = subprocess.run(["sysctl", "-n", "vm.swapusage"], capture_output=True, text=True, timeout=10).stdout
        m = re.search(r"used = *([0-9.]+)M", out)
    except (OSError, subprocess.TimeoutExpired):
        m = None
    if m:
        now, used = int(time.time()), int(float(m.group(1)))
        try:
            os.makedirs(LOCKS, exist_ok=True)
            with open(SWAP_SAMPLES, "a") as f:
                f.write(f"{now} {used}\n")
            lo = used
            with open(SWAP_SAMPLES) as f:
                for ln in f.read().splitlines()[-400:]:
                    w = ln.split()
                    if len(w) == 2 and w[0].isdigit() and w[1].isdigit() and now - 60 <= int(w[0]) <= now:
                        lo = min(lo, int(w[1]))
            if used - lo > num("LK_ADMIT_SWAP_MB", 512):
                return f"swap grew {used - lo} MB in 60 s"
        except OSError:
            pass
    load = os.getloadavg()[0]
    if load > num("LK_ADMIT_LOAD", 12):
        return f"load {load:.2f} > {num('LK_ADMIT_LOAD', 12):g}"
    return None


def quiet_reason():
    """lock-lib.sh lk_quiet: the active night quiet window (<locks>/quiet: "<pid> <end> <reason>", then the pid's
    start time; ignored when its pid is dead or reused, or its end passed; LK_QUIET_IGNORE=1 (the window's own job)
    and the merge train's gate pass: LK_TRAIN=1, which with-lock.sh and check.sh export for the train's gate only;
    never a lane name or LK_PRIORITY), or None."""
    if os.environ.get("LK_QUIET_IGNORE") == "1" or os.environ.get("LK_TRAIN") == "1":
        return None
    try:
        lines = open(os.path.join(LOCKS, "quiet")).read(4096).split("\n")
    except OSError:
        return None
    w, st = lines[0].split(None, 2), (lines[1].strip() if len(lines) > 1 else "")
    p = int(w[0]) if w and w[0].isdigit() else None
    e = int(w[1]) if len(w) > 1 and w[1].isdigit() else None
    if (e is not None and time.time() >= e) or (p is not None and not _alive(p, st or None)):
        return None
    until = time.strftime(" until %H:%M", time.localtime(e)) if e else ""
    return f"quiet window: {(w[2].strip() if len(w) > 2 else '') or 'night FPS window'}{until}"


def waitlog(ev, name, slots, wait, hold, cmd):
    """One line of <locks>/waits.tsv (with-lock.sh's format; LK_NO_WAITLOG=1 off; a failed write is ignored)."""
    if os.environ.get("LK_NO_WAITLOG") == "1":
        return
    now = int(time.time())
    c = " ".join(cmd.split())[:120]
    lane = (os.environ.get("VMMATE_LANE") or "-").replace("\t", "_").replace(" ", "_")
    line = "\t".join(str(x) for x in (now, time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(now)), ev, name, slots,
                                       lane, os.getpid(), wait, hold, c)) + "\n"
    try:
        fd = os.open(os.path.join(LOCKS, "waits.tsv"), os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            os.write(fd, line.encode())
        finally:
            os.close(fd)
    except OSError:
        pass


class SlotLock:
    """One slot of a host lock with several slots (lock-lib.sh's slot rules; infra1 2026-11-02, for the
    "apps" lock of compat-v1's non-GPU units): slot 0 is <locks>/<name>, slot i the directory
    <locks>/<name>.s<i>, each a whole lock as GpuLock's (pid, start, token; atomic create; dead or
    pid-less holders taken over). Waiting is first come, first served in <locks>/.<name>.queue, FIFO by
    slots: a slot is created only while the needs of the live tickets ahead plus ours fit into the free
    slots (lock_ahead need_sum), slot 0 first. Re-entrant like GpuLock (token in VMMATE_LOCK_<NAME> and
    the holder an ancestor). Before an outermost take the host must admit it (no night quiet window,
    quiet_reason; then host_pressure, LK_ADMIT=0 off, LK_PRIORITY=1 skips), within the same wait bound: LK_MAX_WAIT (default 7200 s for apps, 5400 s
    for builds) and LK_DEADLINE, else LockBusy. Takes and releases go to waits.tsv like with-lock.sh's."""

    def __init__(self, name, max_wait_s=None, sleep_s=2.0, cmd="", admit_step_s=10.0):
        self.name, self.var = name, lock_var(name)
        self._explicit, self.sleep_s, self.cmd, self.admit_step_s = max_wait_s, sleep_s, cmd, admit_step_s
        self.path = os.path.join(LOCKS, name)
        self.owned, self.token, self.slot, self.wait_s = False, None, None, 0.0

    def _slot(self, i):
        return self.path if i == 0 else f"{self.path}.s{i}"

    def _reenter(self):
        tok = os.environ.get(self.var)
        if not tok:
            return False
        import glob
        for sd in [self.path] + sorted(glob.glob(glob.escape(self.path) + ".s[1-9]")):
            if _read(sd, "token") != tok:
                continue
            h, hst = _read(sd, "pid"), _read(sd, "start")
            if h.isdigit() and _alive(int(h), hst) and int(h) in set(ancestors()):
                self.token = tok
                return True
        return False

    def __enter__(self):
        import secrets
        os.makedirs(LOCKS, exist_ok=True)
        self.owned, self.token, self.slot = False, None, None
        if self._reenter():
            return self
        qr_park()
        default = 7200 if self.name in ("gpu-tests", "apps") else 5400 if self.name in ("heavy-build", "light-build") else 0
        lim = lock_wait_limit(self.name, default)
        if self._explicit is not None:  # an explicit bound wins over LK_MAX_WAIT, still capped by LK_DEADLINE
            dl = lk_deadline()
            lim = min(self._explicit, max(0.0, dl - time.time())) if dl is not None else self._explicit
        t0 = time.monotonic()
        # admission (lock-lib.sh lk_admit), outside the queue
        why0, adm = None, os.environ.get("LK_ADMIT", "1") != "0" and os.environ.get("LK_PRIORITY") != "1"
        while why := (quiet_reason() or (host_pressure() if adm else None)):
            why0 = why0 or why
            if lim is not None and time.monotonic() - t0 >= lim:
                waitlog("admit", self.name, "-", round(time.monotonic() - t0), "-", f"{why0}: {self.cmd}")
                waitlog("giveup", self.name, "-", round(time.monotonic() - t0), "-", self.cmd)
                raise LockBusy(f"{self.name}: host short of memory or busy ({why0})")
            if stopping():
                raise Stopped(f"stopped while waiting for admission to the {self.name} lock")
            time.sleep(self.admit_step_s)
        if why0:
            waitlog("admit", self.name, "-", round(time.monotonic() - t0), "-", f"{why0}: {self.cmd}")
        n = lock_nslots(self.name)
        q = lock_queue_dir(self.path)
        ticket, errs = None, 0
        try:
            while True:
                took = False
                for i in range(n):
                    sd = self._slot(i)
                    lock_clean_new(sd)
                    if os.path.isdir(sd):
                        h, hst = _read(sd, "pid"), _read(sd, "start")
                        if not h.isdigit():
                            if _age(sd) > LOCK_NOPID_S and lock_takeover(sd, None, ""):
                                took = True
                        elif not _alive(int(h), hst) and lock_takeover(sd, int(h), hst):
                            took = True
                if took:
                    continue
                free = [i for i in range(n) if not os.path.isdir(self._slot(i))]
                if ticket:
                    try:
                        os.utime(ticket)
                    except OSError:
                        ticket = None
                mine = os.path.basename(ticket) if ticket else None
                ahead = lock_ahead(q, mine, need_sum=True)
                err = False
                if ahead + 1 <= len(free):
                    token = secrets.token_hex(8)
                    for i in free:  # slot 0 first
                        try:
                            if lock_create(self._slot(i), token):
                                self.owned, self.token, self.slot = True, token, i
                                qr_held(1)
                                self.wait_s = time.monotonic() - t0
                                self.t_acq = time.monotonic()
                                waitlog("acq", self.name, i, round(self.wait_s), "-", self.cmd)
                                return self
                            errs = 0
                        except OSError:
                            errs += 1
                            if errs >= LOCK_ERR_TRIES:
                                raise
                            err = True
                            break
                if not ticket and not err:
                    try:
                        ticket = lock_enqueue(q)
                        continue
                    except OSError:
                        pass
                if stopping():
                    raise Stopped(f"stopped while waiting for the {self.name} lock")
                if lim is not None and time.monotonic() - t0 >= lim:
                    waitlog("giveup", self.name, "-", round(time.monotonic() - t0), "-", self.cmd)
                    raise LockBusy(f"{self.name} lock busy")
                time.sleep(min(self.sleep_s, 30.0) if err or ahead else min(self.sleep_s, 1.0))
        finally:
            if ticket:
                _unlink(ticket)

    def env(self):
        return {self.var: self.token} if self.token else {}

    def __exit__(self, *_):
        import shutil
        if self.owned and _read(self._slot(self.slot), "token") == self.token:
            shutil.rmtree(self._slot(self.slot), ignore_errors=True)
            waitlog("rel", self.name, self.slot, round(self.wait_s), round(time.monotonic() - self.t_acq), self.cmd)
        if self.owned:
            qr_held(-1)
        self.owned = False


# ps and gpu-health calls are bounded: a runner must never hang on them while it holds the gpu-tests
# lock; an unknown answer counts as stuck (kernel_stuck) or as "could not check" (gpu_health_rc 3)
PS_TIMEOUT = 20
HEALTH_TIMEOUT = 180


def proc_state(pid):
    """ps state of a pid ('' when it is gone, '?' when ps did not answer)."""
    import subprocess
    try:
        return subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True,
                              timeout=PS_TIMEOUT).stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        return "?"


def _ps_rows(env=False):
    """ps rows [pid, ppid, pgid, stat, etime, time, command] of every process (with env=True the
    command is followed by the process's environment: ps -E), or None when ps did not answer."""
    import subprocess
    try:
        r = subprocess.run(["ps", "-A"] + (["-E"] if env else []) + ["-o", "pid=,ppid=,pgid=,stat=,etime=,time=,command="],
                           capture_output=True, text=True, errors="replace", timeout=PS_TIMEOUT)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if r.returncode:
        return None
    rows = []
    for ln in r.stdout.splitlines():
        f = ln.split(None, 6)
        if len(f) >= 6:
            rows.append(f + [""] * (7 - len(f)))
    return rows


def proc_tree(pid, prefix=None):
    """The processes a unit's wineserver -k reaches, as ps rows (None when ps did not answer): the
    test's process group (pgid = the test's pid: start_new_session), every process whose environment
    names the unit's prefix (WINEPREFIX=<prefix>: setsid children, conhost, the wineserver, children
    reparented to launchd), and every descendant of those by ppid. kernel_stuck, group_ps and so the
    hang capture all check this one set."""
    rows = _ps_rows(env=bool(prefix))
    if rows is None:
        return None
    marks = set()
    if prefix:
        marks = {f"WINEPREFIX={prefix}", f"WINEPREFIX={os.path.realpath(prefix)}"}
    keep = {r[0] for r in rows if r[0] == str(pid) or r[2] == str(pid)
            or (marks and not marks.isdisjoint(r[6].split()))}
    grew = True
    while grew:
        grew = False
        for r in rows:
            if r[1] in keep and r[0] not in keep:
                keep.add(r[0])
                grew = True
    return [r for r in rows if r[0] in keep]


def stuck_pids(pid, prefix=None):
    """The pids of the unit's tree (proc_tree) that are in the kernel and unkillable for now:
    uninterruptible wait (U/D) or exiting (E); None when ps did not answer (unknown)."""
    tree = proc_tree(pid, prefix)
    if tree is None:
        return None
    return {r[0] for r in tree if any(c in r[3] for c in "UDE")}


def kernel_stuck(pid, prefix=None):
    """Any process of the unit's tree is stuck (stuck_pids). True also when ps did not answer
    (unknown = stuck)."""
    s = stuck_pids(pid, prefix)
    return s is None or bool(s)


def stuck_twice(pid, prefix=None):
    """kernel_stuck sampled twice, 2 s apart: a tree passing through a short kernel wait is not
    mistaken for a free one (either sample stuck counts as stuck)."""
    if kernel_stuck(pid, prefix):
        return True
    time.sleep(2)
    return kernel_stuck(pid, prefix)


def kernel_stuck_persistent(pid, prefix=None, samples=3, interval=2.0):
    """The unit's tree is stuck in the kernel for real: one and the same process is in U/D/E in
    EVERY one of `samples` samples, `interval` seconds apart (a sample where ps does not answer
    counts as stuck and narrows nothing). Different busy processes of a tree (the test,
    wineserver, conhost) passing through short kernel waits in turn are no verdict, nor is one U
    sample alone: a busy process (a fault loop in a signal handler, 2026-10-18 vulkan-1) showed
    "Us" once. The reverse question, whether a unit may be stopped, stays conservative
    (stuck_twice: either sample stuck counts). Returns the pids stuck in every sample (a true value)
    or a false one."""
    common = None  # None: every process so far (no answer yet narrowed it)
    for k in range(samples):
        s = stuck_pids(pid, prefix)
        if s is not None:
            common = s if common is None else common & s
            if not common:
                return False
        if k + 1 < samples:
            time.sleep(interval)
    return common if common is not None else {"(ps did not answer)"}  # truthy: the stuck pids


def block_verdict(pid, prefix=None, interval=2.0):
    """Why GPU work must be blocked host-wide after a GPU unit was left running, or None: its tree is
    persistently stuck in the kernel (kernel_stuck_persistent), or gpu-health.py reports a wedge
    (exit 2). The reason names which.

    Why 3 stuck samples (4 s) and not 1: the block stops all GPU work on the host until a person
    clears it, so a false one costs hours of lanes, while a true one loses nothing by waiting 4 s
    (a process that is really stuck in the kernel is unkillable and stays in U/D/E across samples,
    which is what kernel_stuck_persistent requires of one and the same process).
    The one-sample rule blocked the host for a busy process (2026-10-18 vulkan-1: a fault loop in
    a signal handler showed "Us" once). A real GPU wedge that the samples miss is still caught by
    the gpu-health.py probe that follows, which does not depend on the unit's state."""
    if stuck := kernel_stuck_persistent(pid, prefix, interval=interval):
        return f"stuck in the kernel (pid {', '.join(sorted(stuck))} in U/D/E in every sample)"
    if gpu_health_rc() == 2:
        return f"gpu-health.py reports a GPU wedge (the unit itself is state {proc_state(pid)})"
    return None


def gpu_unit_free(pid, prefix):
    """A timed-out GPU unit may be stopped (wineserver -k) like any other: its tree is not stuck in
    the kernel (sampled twice), gpu-health.py with the probe passes, and one more sample taken after
    that (multi-second) probe, right before the -k, is still not stuck."""
    return not stuck_twice(pid, prefix) and gpu_health_rc() == 0 and not kernel_stuck(pid, prefix)


def group_ps(pid, prefix=None):
    """ps rows (without environments) of the unit's tree (proc_tree)."""
    tree = proc_tree(pid, prefix)
    if tree is None:
        return ["(ps did not answer)"]
    pids = {r[0] for r in tree}
    rows = _ps_rows() or tree  # the same processes, without their environments
    return ["PID PPID PGID STAT ELAPSED TIME COMMAND"] + [" ".join(r[:6] + [r[6][:300]]).rstrip()
                                                         for r in rows if r[0] in pids]


def log_tail(path, lines=200, max_bytes=256 * 1024):
    """The last `lines` lines of a file, reading at most its last max_bytes."""
    try:
        with open(path, "rb") as f:
            f.seek(0, os.SEEK_END)
            size = f.tell()
            f.seek(max(0, size - max_bytes))
            data = f.read()
    except OSError:
        return []
    return data.decode(errors="replace").splitlines()[-lines:]


def capture_hang(log, pid, why, prefix=None):
    """Diagnostics of a timed-out unit before anything is stopped, next to its log as <log>.hang.txt:
    ps of its tree (proc_tree: process group, prefix's processes, descendants), the last 200 lines of
    the unit log (which also holds the emulator's thread dump when the runner set
    VMMATE_X86_THREADDUMP, see threaddump_env)."""
    try:
        lines = group_ps(pid, prefix)
        with open(log + ".hang.txt", "w") as f:
            f.write(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {why}\n\n--- ps (process group {pid}, prefix "
                    f"{prefix}, descendants)\n")
            f.write("\n".join(lines) + "\n\n--- last 200 lines of the unit log\n")
            f.write("\n".join(log_tail(log)) + "\n")
    except Exception as e:  # noqa: BLE001 (diagnostics never stop the run)
        print(f"unitrun: hang capture for {log} failed: {e}", flush=True)


def threaddump_env(timeout_s):
    """The emulator's timed thread dump (VMMATE_X86_THREADDUMP=<after ms>, vmmate-x86 jit/profile.rs:
    it has no on-demand trigger): every emulated process still running 5 s before the unit timeout
    prints all its threads (state, pc, lr, frame chain) to stderr, i.e. into the unit log. Opt-in
    (it adds a sleeping thread to every emulated process, which thread-counting tests may see)."""
    return {"VMMATE_X86_THREADDUMP": str(max(1, int(timeout_s) - 5) * 1000)}


def block(why):
    """Stop all GPU work on this host until a reboot (check.sh honours it)."""
    os.makedirs(LOCKS, exist_ok=True)
    open(os.path.join(LOCKS, "gpu-blocked"), "w").write(why + "\n")


def error_kind(res):
    """The controller error kind of a compat.Session.call result, or None."""
    try:
        r = res[2] if isinstance(res, tuple) and len(res) > 2 else res
        sc = (r or {}).get("structuredContent") or {}
        if isinstance(sc.get("error"), dict):
            return sc["error"].get("kind")
        for c in (r or {}).get("content") or []:
            e = json.loads(c.get("text") or "{}").get("error")
            if isinstance(e, dict):
                return e.get("kind")
        if isinstance(r.get("error"), dict):
            return r["error"].get("kind")
    except (ValueError, AttributeError, TypeError, KeyError, IndexError):
        pass
    return None

_stop = {"signal": None}


def install_handlers():
    """SIGTERM/SIGHUP/SIGINT to the runner: remember it, let running units end, start no new one.
    An ignored SIGHUP stays ignored: a run started with nohup must survive the session that
    started it (that is why it was detached)."""
    def handler(sig, _frame):
        _stop["signal"] = sig
    for s in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        if signal.getsignal(s) == signal.SIG_IGN:
            continue
        signal.signal(s, handler)


def runner_lock(path):
    """Hold an exclusive flock on `path` for this process's lifetime (pid written in it); None when
    another live runner holds it. The kernel drops the lock when its holder dies."""
    import fcntl
    f = open(path, "a+")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        f.seek(0)
        holder = f.read().strip()
        f.close()
        return holder or "?"
    f.seek(0)
    f.truncate()
    f.write(str(os.getpid()))
    f.flush()
    _stop["lock"] = f
    return None


def stopping():
    """The runner was asked to stop (start no new unit)."""
    return _stop["signal"] is not None


def wait_unit(p, timeout, poll=0.5):
    """Wait for a unit's process: its exit status, "timeout" when `timeout` seconds pass, or "stopped"
    as soon as the runner is told to stop (a stop must end the runner promptly, not after the unit's
    timeout: install_handlers only records the signal, and Popen.wait resumes after it)."""
    import subprocess
    deadline = time.monotonic() + timeout
    while True:
        left = deadline - time.monotonic()
        if left <= 0:
            return "timeout"
        try:
            return p.wait(timeout=min(poll, left))
        except subprocess.TimeoutExpired:
            pass
        if stopping():
            return "stopped"


def finished(rc, summary):
    """The test's own process ended normally: Wine's test.h prints the parent's summary last (after
    its children's) and exits with min(255, failures + todo failures [+ flaky]), that summary's
    failure count. A parent that crashes after its children printed theirs fails this check."""
    if not summary or not isinstance(rc, int) or rc < 0:
        return False
    _, _, flaky, fails, _ = summary[-1]
    return rc in (min(255, fails), min(255, fails + flaky))


def outcome(rc, summary, interrupted=False):
    """'ok' (its own summary and the matching exit code), 'timeout', 'interrupted' (the runner was
    stopped) or 'crash'."""
    if finished(rc, summary):
        return "ok"
    if rc == "timeout":
        return "timeout"
    return "interrupted" if interrupted else "crash"


def start(log, **info):
    """Before a unit runs. The log itself is removed too, so the run writes a fresh inode: a test
    process orphaned by an earlier, killed runner may still hold the old one open."""
    for p in (log, log + ".done", log + ".start"):
        if os.path.exists(p):
            os.remove(p)
    with open(log + ".start", "w") as f:
        json.dump({"started": time.strftime("%Y-%m-%d %H:%M:%S"), "pid": os.getpid(), **info}, f)


def done(log, rec):
    """Write the done marker atomically (rec: rc, summary, fails, s; outcome added). A unit that ends
    without a summary after the runner was told to stop is interrupted: no done marker is written,
    so a resumed run runs it again."""
    rec = {**rec, "outcome": rec.get("outcome") or outcome(rec.get("rc"), rec.get("summary"), stopping())}
    if rec["outcome"] == "interrupted":
        return rec
    tmp = log + ".done.tmp"
    with open(tmp, "w") as f:
        json.dump(rec, f)
    os.replace(tmp, log + ".done")
    return rec


def load_done(log):
    """The finished unit's record, or None (never run, or interrupted: run it again)."""
    try:
        rec = json.load(open(log + ".done"))
    except (OSError, ValueError):
        return None
    return None if rec.get("outcome") == "interrupted" else rec


def boot_id():
    """This boot's identity (kern.bootsessionuuid), '' when unknown (then treated as this boot)."""
    import subprocess
    try:
        return subprocess.run(["/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"], capture_output=True,
                              text=True, timeout=10).stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        return ""


def envs_root():
    """Where the controller keeps environment prefixes (the only prefixes reclaim may stop)."""
    home = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    return os.path.realpath(os.path.join(home, "prefixes"))


def record_env(path, env, prefix, hung=False, gpu=False, server=None, tool="winetest-board"):
    """Note an environment this runner created and is using, so a later run can reclaim it: `gpu` while
    a GPU unit is in flight in it, `hung` when one was left running there; `server` is the engine's
    wineserver."""
    rec = {"env": env, "prefix": prefix, "pid": os.getpid(), "hung": hung, "gpu": gpu, "boot": boot_id(),
           "server": server, "tool": tool}
    with open(path + ".tmp", "w") as f:
        json.dump(rec, f)
    os.replace(path + ".tmp", path)


def prefix_busy(prefix):
    """Whether any live process belongs to a prefix: its environment names it (WINEPREFIX=, ps -E) or
    its command line contains the prefix path. None when ps did not answer (unknown = busy)."""
    rows = _ps_rows(env=True)
    if rows is None:
        return None
    paths = {prefix, os.path.realpath(prefix)}
    marks = {f"WINEPREFIX={p}" for p in paths}
    for r in rows:
        if r[0] == str(os.getpid()):
            continue
        cmd = r[6]
        if not marks.isdisjoint(cmd.split()) or any(p + os.sep in cmd or cmd.endswith(p) for p in paths):
            return True
    return False


def reclaim_env(path, server, session):
    """An environment a dead runner left (record at `path`): stop what still runs in it (orphaned tests
    in their own sessions, its wineserver) and destroy it. Returns
      'none'     no (readable) record;
      'busy'     its runner lives;
      'hung'     a GPU unit was left hung there in this boot (or the boot is unknown): never touched
                 (killing a process stuck in a GPU wait wedges IOKit), and no GPU work in this boot;
      'gpu_kept' a GPU environment of this boot with processes still in its prefix (or unknown): never
                 stopped or destroyed before a reboot; one of a dead runner with no live process in its
                 prefix (prefix_busy False) is reclaimed in the same boot: nothing is stopped then;
      'refused'  not ours to touch: written by another tool, a prefix outside this home's prefixes, or
                 a prefix that is not the recorded environment's own (never -k anything else);
      'kept'     env_destroy failed (record kept for a later try);
      'reclaimed'."""
    import subprocess
    try:
        rec = json.load(open(path))
        pid, env, prefix = rec.get("pid"), rec["env"], rec.get("prefix") or ""
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return "none"
    if pid and pid != os.getpid():
        try:
            os.kill(pid, 0)
            return "busy"
        except ProcessLookupError:
            pass
        except (PermissionError, OverflowError, TypeError):
            return "busy"
    boot, now = rec.get("boot") or "", boot_id()
    if (rec.get("hung") or rec.get("gpu")) and (not boot or not now or boot == now):
        if rec.get("hung"):
            return "hung"
        if not prefix or prefix_busy(prefix) is not False:
            return "gpu_kept"
    if rec.get("tool") not in TOOLS:
        return "refused"
    try:
        root = envs_root()
        real = os.path.realpath(prefix) if prefix else ""
    except (OSError, ValueError):
        return "refused"
    if not real or os.path.dirname(real) != root or os.path.basename(real) != env:
        return "refused"
    # the recorded engine's wineserver only when it is an installed engine's; else the runner's own
    srv = rec.get("server") or ""
    try:
        srv = srv if os.path.realpath(srv).startswith(ENGINES + os.sep) else server
    except (OSError, ValueError):
        srv = server
    if not (rec.get("hung") or rec.get("gpu")):
        try:
            subprocess.run([srv, "-k"], env={"WINEPREFIX": real}, timeout=60)
        except (OSError, subprocess.TimeoutExpired):
            pass
    try:
        # not cut short by a stop (compat.Session.cleanup_call), bounded instead
        res = getattr(session, "cleanup_call", session.call)("env_destroy", env=env)
    except Exception:  # noqa: BLE001 (a dead controller session: keep the record)
        return "kept"
    if isinstance(res, tuple) and not res[0] and error_kind(res) != "not_found":
        return "kept"  # not destroyed (already gone counts as destroyed)
    # remove the record only if it is still the one acted on (a resumed run may have written its own)
    try:
        now = json.load(open(path))
        if now.get("env") == env and now.get("pid") == pid:
            os.remove(path)
    except (OSError, ValueError, AttributeError):
        pass
    return "reclaimed"


def _selftest():
    """check.sh gate: only the runner's own stop makes a unit interrupted."""
    import tempfile
    assert outcome(0, [(1, 0, 0, 0, 0)]) == "ok"
    assert outcome(3, [(9, 0, 0, 3, 0)]) == "ok"
    assert outcome(255, [(900, 0, 0, 300, 0)]) == "ok"
    # children's summaries printed, then the parent died (exit 0xc0000005 -> 5 on Unix)
    assert outcome(5, [(4, 0, 0, 0, 0), (7, 0, 0, 0, 0)]) == "crash"
    assert outcome(-signal.SIGKILL, [(4, 0, 0, 0, 0)]) == "crash"
    assert outcome(5, []) == "crash"
    # the wineserver's or macOS's SIGKILL, a SIGTERM from anyone else: the engine's problem
    for sig in (signal.SIGKILL, signal.SIGTERM, signal.SIGSEGV, signal.SIGHUP):
        assert outcome(-sig, []) == "crash"
    assert outcome("timeout", []) == "timeout"
    assert outcome(-signal.SIGTERM, [], interrupted=True) == "interrupted"
    assert outcome(0, [(1, 0, 0, 0, 0)], interrupted=True) == "ok"  # it finished
    with tempfile.TemporaryDirectory() as d:
        log = os.path.join(d, "m-u.log")
        start(log, unit="u")
        assert load_done(log) is None  # started, never finished: run again
        r = done(log, {"rc": -signal.SIGKILL, "summary": [], "fails": [], "s": 1})
        assert r["outcome"] == "crash" and load_done(log)["outcome"] == "crash"
        _stop["signal"] = signal.SIGTERM  # the runner is told to stop
        start(log, unit="u")
        r = done(log, {"rc": -signal.SIGTERM, "summary": [], "fails": [], "s": 1})
        assert r["outcome"] == "interrupted" and load_done(log) is None  # no marker: run again
        r = done(log, {"rc": 1, "summary": [(3, 0, 0, 1, 0)], "fails": ["a.c:1"], "s": 2})
        assert r["outcome"] == "ok" and load_done(log)["fails"] == ["a.c:1"]
        _stop["signal"] = None
        # wait_unit: exit status, timeout, or "stopped" within a poll of the stop signal
        import subprocess as sp
        q = sp.Popen(["/bin/sh", "-c", "exit 7"])
        assert wait_unit(q, 10) == 7
        q = sp.Popen(["/bin/sleep", "30"])
        try:
            t0 = time.monotonic()
            assert wait_unit(q, 1, poll=0.1) == "timeout" and time.monotonic() - t0 < 3
            _stop["signal"] = signal.SIGTERM
            t0 = time.monotonic()
            assert wait_unit(q, 60, poll=0.1) == "stopped" and time.monotonic() - t0 < 2
            assert outcome("stopped", [], interrupted=True) == "interrupted"
        finally:
            _stop["signal"] = None
            q.kill()
            q.wait()
        # a fresh log inode per run
        open(log, "w").write("old")
        ino = os.stat(log).st_ino
        keep = open(log, "a")  # an orphan still holding the old log
        start(log, unit="u")
        open(log, "w").write("new")
        assert os.stat(log).st_ino != ino
        keep.close()
        # the runner lock: one holder
        lk = os.path.join(d, "runner.lock")
        assert runner_lock(lk) is None
        import subprocess
        import sys
        other = subprocess.run([sys.executable, "-I", "-c",
                                "import sys; sys.path.insert(0, sys.argv[1]); import unitrun; "
                                "print(unitrun.runner_lock(sys.argv[2]))", os.path.dirname(os.path.abspath(__file__)), lk],
                               capture_output=True, text=True).stdout.strip()
        assert other == str(os.getpid()), other
        # the GPU lock (lock-lib.sh's protocol): re-entrant only for our wrapper (token AND ancestor)
        global LOCKS
        saved, LOCKS = LOCKS, os.path.join(d, "locks")
        saved_tok = os.environ.pop(GPU_LOCK_VAR, None)
        gl = os.path.join(LOCKS, "gpu-tests")
        sib = subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(60)"])

        def hold(pid, token):
            import shutil
            shutil.rmtree(gl, ignore_errors=True)
            os.makedirs(gl)
            if pid is not None:
                open(os.path.join(gl, "pid"), "w").write(str(pid))
                open(os.path.join(gl, "start"), "w").write(_start(pid) + "\n")
            open(os.path.join(gl, "token"), "w").write(token + "\n")

        def waits(**kw):
            try:
                with GpuLock(max_wait_s=1.5, sleep_s=0.2, **kw):
                    return False
            except TimeoutError:
                return True
        try:
            anc = ancestors()
            # parent and grandparent holders with the matching token: entered at once, lock kept
            for holder in anc[:2]:
                hold(holder, "t1")
                os.environ[GPU_LOCK_VAR] = "t1"
                with GpuLock(max_wait_s=5) as lk:
                    assert not lk.owned and lk.env() == {GPU_LOCK_VAR: "t1"}
                assert os.path.isdir(gl)
            os.environ[GPU_LOCK_VAR] = "other"  # an ancestor holder, not our token: waits
            assert waits()
            hold(sib.pid, "t1")  # a live non-ancestor holder with our token: waits
            os.environ[GPU_LOCK_VAR] = "t1"
            assert waits()
            # ps failing (no ancestors): waits, and the walk is retried every walk_retry waits
            hold(os.getppid(), "t1")
            globals()["ancestors"] = lambda pid=None: []
            try:
                with GpuLock(max_wait_s=1.5, sleep_s=0.1, walk_retry=3):
                    raise AssertionError("entered without an ancestor walk")
            except TimeoutError:
                pass
            calls = [0]

            def flaky(pid=None):  # one failed walk, then ps answers again: the same taker re-enters
                calls[0] += 1
                return [] if calls[0] == 1 else _ancestors_impl(pid)
            globals()["ancestors"] = flaky
            with GpuLock(max_wait_s=5, sleep_s=0.1, walk_retry=3) as lk:
                assert not lk.owned and lk.walks == 2
            globals()["ancestors"] = _ancestors_impl
            # our own parent holding it without a token (an old with-lock.sh): fails at once, not forever
            hold(os.getppid(), "x")
            os.remove(os.path.join(gl, "token"))
            t0 = time.monotonic()
            try:
                with GpuLock(max_wait_s=30, sleep_s=0.1):
                    raise AssertionError("entered a lock held by the parent without a token")
            except LockSelfDeadlock:
                assert time.monotonic() - t0 < 5
            # a stop while waiting for a busy lock ends the wait at the next try
            hold(sib.pid, "busy")
            _stop["signal"] = signal.SIGTERM
            t0 = time.monotonic()
            try:
                with GpuLock(max_wait_s=30, sleep_s=0.1):
                    raise AssertionError("entered a busy lock")
            except Stopped:
                assert time.monotonic() - t0 < 5
            finally:
                _stop["signal"] = None
            # a fresh lock without a pid yet is waited for; one older than LOCK_NOPID_S is taken over
            hold(None, "t9")
            os.environ.pop(GPU_LOCK_VAR, None)
            assert waits()
            old = time.time() - LOCK_NOPID_S - 5
            os.utime(gl, (old, old))
            with GpuLock(max_wait_s=5) as lk:
                assert lk.owned
        finally:
            sib.kill()
            sib.wait()
            globals()["ancestors"] = _ancestors_impl
        try:
            # a dead holder is taken over; ours: token on the lock object only, lock released after
            hold(sib.pid, "t1")
            with GpuLock(max_wait_s=10) as lk:
                assert lk.owned and open(os.path.join(gl, "pid")).read().strip() == str(os.getpid())
                assert lk.env()[GPU_LOCK_VAR] == open(os.path.join(gl, "token")).read().strip()
                assert GPU_LOCK_VAR not in os.environ
            assert not os.path.exists(gl)
            # the start time does not depend on the waiter's locale or time zone
            env_saved = {k: os.environ.get(k) for k in ("LC_ALL", "TZ", "LANG")}
            try:
                os.environ.update(LC_ALL="de_DE.UTF-8", TZ="Pacific/Auckland", LANG="de_DE.UTF-8")
                time.tzset()
                assert _start(os.getpid()) and _alive(os.getpid(), _start(os.getpid()))
                hold(os.getppid(), "t1")
                os.environ[GPU_LOCK_VAR] = "nottheholders"
                assert waits()  # a live holder in another environment is waited for, not taken over
            finally:
                for k, v in env_saved.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v
                time.tzset()
                os.environ.pop(GPU_LOCK_VAR, None)
            # leftovers of a dead taker's <lock>.new.<pid> are removed
            for left in (f"{gl}.new.{sib.pid}", f"{gl}.takeover.new.{sib.pid}", f"{gl}.takeover.dead.{sib.pid}"):
                os.makedirs(left, exist_ok=True)
            hold(sib.pid, "t1")
            with GpuLock(max_wait_s=10):
                for left in (f"{gl}.new.{sib.pid}", f"{gl}.takeover.new.{sib.pid}", f"{gl}.takeover.dead.{sib.pid}"):
                    assert not os.path.exists(left), left
            # a live pid with another start time (the holder's pid was reused): taken over
            hold(sib.pid, "t1")
            open(os.path.join(gl, "pid"), "w").write(str(os.getppid()))
            open(os.path.join(gl, "start"), "w").write("Thu Jan  1 00:00:00 1970\n")
            with GpuLock(max_wait_s=10) as lk:
                assert lk.owned
                # released only while the token is still ours: a lock someone else now holds stays
                open(os.path.join(gl, "token"), "w").write("someone-else\n")
            assert os.path.isdir(gl)
            import shutil
            shutil.rmtree(gl)
            # dropping a mutex that is another live taker's puts it back, untouched
            import glob
            other = subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(30)"])
            try:
                mtx = gl + ".takeover"
                os.makedirs(mtx)
                open(os.path.join(mtx, "pid"), "w").write(f"{other.pid}\n")
                _drop_mutex(mtx)
                assert _read(mtx, "pid") == str(other.pid) and not glob.glob(mtx + ".dead.*")
                shutil.rmtree(mtx)
            finally:
                other.kill()
                other.wait()
            # concurrent takeover of one dead lock: never two holders at once
            hold(sib.pid, "dead")
            log = os.path.join(d, "holders.log")
            code = ("import os, sys, time; sys.path.insert(0, sys.argv[1]); import unitrun; "
                    "unitrun.LOCKS = sys.argv[2]\n"
                    "with unitrun.GpuLock(max_wait_s=60, sleep_s=0.05):\n"
                    "    open(sys.argv[3], 'a').write('in %d\\n' % os.getpid()); time.sleep(0.3)\n"
                    "    open(sys.argv[3], 'a').write('out %d\\n' % os.getpid())\n")
            ps_ = [subprocess.Popen([sys.executable, "-I", "-c", code, os.path.dirname(os.path.abspath(__file__)),
                                     LOCKS, log]) for _ in range(5)]
            for q in ps_:
                assert q.wait(timeout=90) == 0
            ev = open(log).read().split()
            inside = 0
            for k in range(0, len(ev), 2):
                inside += 1 if ev[k] == "in" else -1
                assert inside in (0, 1), ev
            assert ev.count("in") == 5
        finally:
            LOCKS = saved
            if saved_tok is not None:
                os.environ[GPU_LOCK_VAR] = saved_tok
            else:
                os.environ.pop(GPU_LOCK_VAR, None)
        # leftover environments: a live runner's is busy, a dead runner's is reclaimed, a GPU one is left
        # alone in its boot, a prefix outside the home's prefixes is never stopped
        class S:
            destroyed = []

            def call(self, _tool, env):
                self.destroyed.append(env)
                return (True, {}, {})
        er = os.path.join(d, "env.json")
        os.environ["VMMATE_HOME"] = d
        pre = os.path.join(d, "prefixes", "e1")
        os.makedirs(pre)
        record_env(er, "e1", pre, server="/usr/bin/true")
        assert reclaim_env(er, "/usr/bin/false", S()) == "reclaimed" and S.destroyed == ["e1"]
        pre_e2 = os.path.join(d, "prefixes", "e2")
        os.makedirs(pre_e2)
        record_env(er, "e2", pre_e2, gpu=True)
        # a GPU environment of this boot with a live process in its prefix is kept; idle, it is reclaimed
        # (not /bin/sleep: ps -E shows no environment of platform binaries)
        busy = subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(60)"], env={"WINEPREFIX": pre_e2})
        try:
            assert prefix_busy(pre_e2) is True
            assert reclaim_env(er, "/usr/bin/false", S()) == "gpu_kept" and os.path.exists(er)
        finally:
            busy.kill()
            busy.wait()
        assert prefix_busy(pre_e2) is False
        assert reclaim_env(er, "/usr/bin/false", S()) == "reclaimed" and S.destroyed[-1] == "e2"
        record_env(er, "e2", pre_e2, gpu=True, hung=True)
        assert reclaim_env(er, "/usr/bin/false", S()) == "hung" and os.path.exists(er)
        rec = json.load(open(er))
        rec["boot"] = "another-boot"  # after a reboot the GPU environment is destroyed (no -k)
        json.dump(rec, open(er, "w"))
        assert reclaim_env(er, "/usr/bin/false", S()) == "reclaimed" and S.destroyed[-1] == "e2"
        # a hung marker keeps its outcome
        hlog = os.path.join(d, "h.log")
        start(hlog)
        assert done(hlog, {"rc": "timeout", "summary": [], "fails": [], "s": 1, "outcome": "hung"})["outcome"] == "hung"
        assert load_done(hlog)["outcome"] == "hung"
        pre2 = os.path.join(d, "prefixes", "e5")
        os.makedirs(pre2)
        record_env(er, "e6", pre2, server="/usr/bin/true")  # the prefix is not e6's own
        assert reclaim_env(er, "/usr/bin/true", S()) == "refused"
        record_env(er, "e5", pre2, server="/usr/bin/true", tool="someone-else")
        assert reclaim_env(er, "/usr/bin/true", S()) == "refused"

        class Gone(S):
            def call(self, _tool, env):
                return (False, {}, {"content": [{"type": "text", "text": json.dumps(
                    {"error": {"kind": "not_found", "message": "not found: environment"}})}], "isError": True})
        record_env(er, "e5", pre2, server="/usr/bin/true")
        assert reclaim_env(er, "/usr/bin/true", Gone()) == "reclaimed" and not os.path.exists(er)

        class Fails(S):
            def call(self, _tool, env):
                return (False, {}, {"content": [{"type": "text", "text": json.dumps(
                    {"error": {"kind": "io", "message": "not found in cache"}})}], "isError": True})
        record_env(er, "e5", pre2, server="/usr/bin/true")
        assert reclaim_env(er, "/usr/bin/true", Fails()) == "kept" and os.path.exists(er)
        record_env(er, "e3", "/", server="/usr/bin/true")
        assert reclaim_env(er, "/usr/bin/true", S()) == "refused"
        record_env(er, "e4", "", server="/usr/bin/true")
        assert reclaim_env(er, "/usr/bin/true", S()) == "refused"
        rec = json.load(open(er))
        rec["pid"] = 1  # launchd: alive, not ours
        json.dump(rec, open(er, "w"))
        assert reclaim_env(er, "/usr/bin/false", S()) == "busy"
    # the stuck verdict needs one process stuck in every sample; one transient U is not enough
    global stuck_pids
    saved_sp, saved_health = stuck_pids, globals()["gpu_health_rc"]
    try:
        seq = iter([{"7"}, set(), {"7"}])
        stuck_pids = lambda pid, prefix=None: next(seq)  # noqa: E731
        assert not kernel_stuck_persistent(1, samples=3, interval=0)
        seq = iter([{"7"}, {"8"}, {"9"}])
        assert not kernel_stuck_persistent(1, samples=3, interval=0), "different processes in turn are no verdict"
        seq = iter([{"7", "8"}, None, {"8"}])
        assert kernel_stuck_persistent(1, samples=3, interval=0), "a sample without ps narrows nothing"
        stuck_pids = lambda pid, prefix=None: {"7"}  # noqa: E731
        assert kernel_stuck_persistent(1, samples=3, interval=0) and kernel_stuck(1)
        globals()["gpu_health_rc"] = lambda: 0
        assert block_verdict(os.getpid(), interval=0) and "stuck in the kernel" in block_verdict(os.getpid(), interval=0)
        seq2 = iter([{"7"}, set()])
        stuck_pids = lambda pid, prefix=None: next(seq2, set())  # noqa: E731
        assert block_verdict(os.getpid(), interval=0) is None, "a single U sample with a healthy GPU blocks nothing"
        globals()["gpu_health_rc"] = lambda: 2
        assert "GPU wedge" in block_verdict(os.getpid(), interval=0)
        stuck_pids = lambda pid, prefix=None: None  # noqa: E731
        assert kernel_stuck(1), "no answer from ps counts as stuck"
    finally:
        stuck_pids, globals()["gpu_health_rc"] = saved_sp, saved_health
    print("unitrun: ok")


if __name__ == "__main__":
    _selftest()
