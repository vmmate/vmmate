#!/usr/bin/env python3 -I
"""launchers: the store-tier regression line (game launchers and storefronts on vmmate).

Launchers need their own tests: Chromium/CEF UIs that
show black or white windows, installers that deadlock, clients that break after their own updates. This
harness installs every launcher of tests/compat/launchers.json in a fresh environment and checks that its
window shows and renders, with evidence when it does not.

Per launcher and variant, one unit:
  fresh environment (APFS clone of win64-ref1-full, or the launcher's base: Steam's is the private,
  signed-in steam-founder with egress "steam", Valve hosts only); every other environment is offline
  (policy for agent environments)
  -> fetch the vendor's installer (sha256-pinned; a mismatch means the vendor shipped a new build:
     not_run / client_changed) and run it silently (installer under Wine's Direct3D, no GPU lock)
  -> launch headless (winemagic frames, no Mac window, no TCC) with the variant's Direct3D 11
     (default vmmate's), under the gpu-tests lock (the CEF GPU process renders through Metal)
  -> wait for the launcher's window (title regex), settle, screenshot it twice through the
     controller (frames: what the app drew), classify each PNG: rendered | black | white | blank
  -> collect: the windows seen, the run log tail, C:\\vmmate\\d3d.log, the launcher's own logs
     (tests/compat/launchers.json "logs", files written during the unit, with Chromium GPU-process
     lines picked out), crash records (the controller's crash reports; macOS reports of our host
     processes), environment processes (GPU process present or not)
Verdicts: renders (signin: the sign-in window itself) | blank_black | blank_white | blank | no_window |
install_failed | needs_network (an offline environment cannot get further: a web bootstrapper, an
offline error) | not_run (download, environment, client_changed) | harness_error.

Usage:
  launchers.py run [--only steam,epic] [--variants nogpu,gpu] [--fresh]
        Results: docs/compat/launchers/<date>-<engine>.json (rewritten after every unit; a rerun the
        same day on the same engine continues, units already done are skipped, unless --fresh).
        Raw evidence (screenshots, logs): <home>/launchers/<date>-<engine>/<unit>/.
        Exit 0 when every unit ran, 75 when it paused (gpu-tests busy past LK_MAX_WAIT, LK_DEADLINE
        reached: queue-runner.py runs it again later and it resumes), 1 on a harness error.
  launchers.py report   latest results -> the table in docs/compat/launchers.md (GENERATED markers)
  launchers.py selftest classifier and PNG decoder checks (no environment, no lock)
Environment: VMM (the controller binary; default this checkout's target/release/vmmate, else the main
checkout's), VMMATE_WINE_APP (engine), LK_MAX_WAIT / LK_DEADLINE (lock-lib.sh's rules),
LAUNCHERS_NETWORK=vendor (each non-Steam launcher reaches its vendor's hosts only, results '-net'; decided 2026-11-04).
"""
import fcntl
import shutil
import glob
import importlib.util
import json
import os
import re
import struct
import sys
import tempfile
import time
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)


def _load_cv1():
    spec = importlib.util.spec_from_file_location("compat_v1", os.path.join(HERE, "compat-v1.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


cv1 = _load_cv1()
compat, unitrun = cv1.compat, cv1.unitrun

SUITE = os.path.join(ROOT, "tests/compat/launchers.json")
OUTDIR = os.path.join(ROOT, "docs/compat/launchers")
DOC = os.path.join(ROOT, "docs/compat/launchers.md")
WORK = os.path.join(cv1.HOME, "launchers")
DEFAULT_BASE = os.environ.get("LAUNCHERS_BASE", "win64-ref1-full")
PAUSED = 75
# Chromium/CEF/ANGLE lines worth lifting out of a launcher's logs (black/white window causes)
GPU_LINE = re.compile(r"gpu[ _-]?process|GPU process|EGL_|eglInitialize|ANGLE|SwapChain|D3D11|DXGI|dcomp|"
                      r"DirectComposition|SwiftShader|disable-gpu|skia_output|SharedImage|context lost|"
                      r"Exiting GPU|GPU access is not allowed|crash|fatal|FATAL", re.I)


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


def vmm_path():
    if os.environ.get("VMM"):
        return os.environ["VMM"]
    own = os.path.join(ROOT, "target/release/vmmate")
    if os.path.isfile(own):
        return own
    main = os.path.expanduser("~/Projects/vmmate/target/release/vmmate")
    return main if os.path.isfile(main) else own


# ---------- PNG decode and window classification ----------

def png_rgb(data):
    """(w, h, rgb bytes) of an 8-bit RGB/RGBA PNG (all five filters, no interlace); None otherwise."""
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        return None
    pos, idat, w = 8, [], None
    while pos + 8 <= len(data):
        n, typ = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        if typ == b"IHDR":
            w, h, depth, ctype, _, _, inter = struct.unpack(">IIBBBBB", body[:13])
            if depth != 8 or ctype not in (2, 6) or inter != 0 or w == 0 or h == 0 or w * h > 64 << 20:
                return None
            bpp = 3 if ctype == 2 else 4
        elif typ == b"IDAT":
            idat.append(body)
        elif typ == b"IEND":
            break
        pos += 12 + n
    if w is None:
        return None
    try:
        raw = zlib.decompress(b"".join(idat))
    except zlib.error:
        return None
    stride = w * bpp
    if len(raw) < h * (stride + 1):
        return None
    out = bytearray(h * stride)
    prev = bytearray(stride)
    for y in range(h):
        f = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        if f == 1:
            for i in range(bpp, stride):
                line[i] = (line[i] + line[i - bpp]) & 255
        elif f == 2:
            line = bytearray((a + b) & 255 for a, b in zip(line, prev))
        elif f == 3:
            for i in range(stride):
                left = line[i - bpp] if i >= bpp else 0
                line[i] = (line[i] + ((left + prev[i]) >> 1)) & 255
        elif f == 4:
            for i in range(stride):
                a = line[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        elif f != 0:
            return None
        out[y * stride:(y + 1) * stride] = line
        prev = line
    if bpp == 4:
        rgb = bytearray(w * h * 3)
        rgb[0::3], rgb[1::3], rgb[2::3] = out[0::4], out[1::4], out[2::4]
        out = rgb
    return w, h, bytes(out)


def classify(w, h, rgb):
    """What a window's pixels say. Sampled on a grid (~16k points): the share of the dominant colour
    (4 bits per channel, so dithering and a soft gradient still count as one), mean luminance, the number
    of distinct colours, and the share of horizontal neighbour changes (the controller's `detail`). A
    dark launcher UI (Epic's #121212 with text) is many colours and edges, not black: only a surface that
    is nearly one colour is blank."""
    n = w * h
    step = max(1, n // 16384)
    counts, lum, total = {}, 0, 0
    for i in range(0, n, step):
        r, g, b = rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]
        k = (r >> 4, g >> 4, b >> 4)
        counts[k] = counts.get(k, 0) + 1
        lum += (299 * r + 587 * g + 114 * b) // 1000
        total += 1
    edges = tot_e = 0
    for y in range(0, h, max(1, h // 64)):
        row = rgb[y * w * 3:(y + 1) * w * 3]
        for x in range(0, w - 1, max(1, w // 256)):
            tot_e += 1
            if row[x * 3:x * 3 + 3] != row[x * 3 + 3:x * 3 + 6]:
                edges += 1
    dom = max(counts.values()) / total if total else 1.0
    mean = lum / total if total else 0
    det = edges / tot_e if tot_e else 0.0
    if dom >= 0.985 or (dom >= 0.95 and det < 0.002):
        kind = "black" if mean < 40 else "white" if mean > 215 else "blank"
    else:
        kind = "rendered"
    # a drawn frame around an empty middle: the client's chrome renders but its web view does not (Steam's
    # store page black with CEF GPU compositing). Only for main-window sizes; splashes may be plain inside.
    cdom = None
    if kind == "rendered" and w >= 600 and h >= 400:
        cc, ct, cl = {}, 0, 0
        for y in range(h // 4, 3 * h // 4, max(1, h // 64)):
            for x in range(w // 5, 4 * w // 5, max(1, w // 128)):
                i = (y * w + x) * 3
                k = (rgb[i] >> 4, rgb[i + 1] >> 4, rgb[i + 2] >> 4)
                cc[k] = cc.get(k, 0) + 1
                cl += (299 * rgb[i] + 587 * rgb[i + 1] + 114 * rgb[i + 2]) // 1000
                ct += 1
        cdom = max(cc.values()) / ct if ct else 0
        if cdom >= 0.995:
            cm = cl / ct
            kind = "content_black" if cm < 40 else "content_white" if cm > 215 else "content_blank"
    out = {"kind": kind, "dominant": round(dom, 4), "mean_lum": round(mean, 1), "colours": len(counts),
           "edges": round(det, 4), "size": [w, h]}
    if cdom is not None:
        out["centre_dominant"] = round(cdom, 4)
    return out


def classify_png(path):
    try:
        d = png_rgb(open(path, "rb").read())
    except OSError:
        return {"kind": "unreadable"}
    if not d:
        return {"kind": "unreadable"}
    return classify(*d)


# ---------- suite and results ----------

def suite():
    return json.load(open(SUITE))["launchers"]


def engine_label():
    app = os.environ.get("VMMATE_WINE_APP") or os.path.join(cv1.data_root(), "engines/wine-arm64x-wow-ref1/Wine.app")
    return os.path.basename(os.path.dirname(os.path.realpath(app))) or "engine"


def env_tag():
    """Controller switches that change what is measured, as a results-file suffix (a run with them never mixes
    into the default run's results): vmmate's composition off (VMMATE_DCOMP=0, or VMMATE_FLIPS=0 / an unknown arm value
    without VMMATE_DCOMP=1; on by default, the controller's rule in crates/vmmate/src/dcomp.rs)."""
    return ("" if dcomp_on() else "-nodcomp") + ("-net" if online() else "")


def dcomp_on():
    """Whether the controller installs vmmate's dcomp.dll (as e2e.py dcomp_on: VMMATE_DCOMP, 0 or 1;
    otherwise the flip arm VMMATE_FLIPS: unset, empty, 1 or next on)."""
    v = (os.environ.get("VMMATE_DCOMP") or "").strip()
    if v in ("0", "1"):
        return v == "1"
    arm = os.environ.get("VMMATE_FLIPS")
    return arm is None or arm.strip() in ("", "1", "next")


VENDOR_EGRESS = ("epic", "rockstar", "ea", "battlenet", "gog", "ubisoft")


def online():
    """LAUNCHERS_NETWORK=vendor: each non-Steam launcher gets an environment with its vendor's allowlist
    (controller egress mode named like the launcher's id: the vendor's own hosts over HTTP(S) only, every
    connection and refusal logged in the environment's egress.jsonl), so web bootstrappers install, launchers
    update and reach their sign-in screen. Decided 2026-11-04 (vendor hosts only; never sign in, no
    account, no purchases); off by default. In a launcher window the harness never types: online_flow presses
    only the installer and consent buttons its steps name (each licence page logged in docs/compat/licences.md)
    and drives native installer wizards (the GOG licence page), then waits and screenshots."""
    return os.environ.get("LAUNCHERS_NETWORK") == "vendor"


def results_path(date):
    return os.path.join(OUTDIR, f"{date}-{engine_label()}{env_tag()}.json")


# ---------- redaction (results files are committed: no account data in them) ----------

# Steam's own account identifiers and generic credentials. A launcher's logs carry them (CEF's crash_reporting
# prints "UserID with value: <SteamID64>"; Steam's logs print steamid=, [U:1:N] and userdata\<accountid>\).
_REDACT = [
    (re.compile(r"7656119\d{10}"), "<steamid64>"),  # no digit guards: %22<id>%22 and \u0022<id> stay covered
    (re.compile(r"(steam_?id|user_?id|account_?id)([\W_]{1,6}\"?)\d{3,}", re.I), r"\1\2<id>"),  # "accountid": "N"
    (re.compile(r"\[[UIGAMT]:[0-5]:\d+(?::\d+)?\]"), "<steam-account>"),
    (re.compile(r"%5B[UIGAMT]%3A[0-5]%3A\d+(?:%3A\d+)?%5D", re.I), "<steam-account>"),  # URL-encoded [U:1:N]
    (re.compile(r"\bSTEAM_[0-5]:[01]:\d+\b"), "<steam-account>"),
    (re.compile(r"(userdata[\\/]+)\d+", re.I), r"\1<accountid>"),
    # bounded parts (RFC 5321 lengths): no unbounded backtracking on long lines
    (re.compile(r"[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9-]{1,63}(?:\.[A-Za-z0-9-]{1,63}){0,8}\.[A-Za-z]{2,24}"), "<email>"),
    (re.compile(r"\beyJ[\w-]{8,}\.[\w-]{8,}\.[\w-]{8,}"), "<jwt>"),
    (re.compile(r"((?:set-)?cookie|authorization|x-[\w-]*token)(\s*[:=]\s*).*", re.I), r"\1\2<redacted>"),
    (re.compile(r"\b(bearer|basic)\s+[\w.~+/=-]{8,}", re.I), r"\1 <redacted>"),
    (re.compile(r"((?:access|refresh|auth|session|steamLogin\w*|webapi|login|sentry)?_?"
                r"(?:token|secret|password|passwd|pwd|ticket|sessionid|cookie|api_?key|auth_?key|login_?key)s?)"
                r"([\"']?\s*[:=]\s*[\"']?)[^\s\"'&;,]{4,}", re.I), r"\1\2<redacted>"),
]
# account / persona names seen in this run's environments (Steam's loginusers.vdf, config.vdf Accounts) and
# LAUNCHERS_REDACT (comma list); never printed
SECRETS = set()


def note_accounts(drive_c):
    """Collect the account and persona names a Steam environment holds, so redact() removes them from results."""
    steam = os.path.join(drive_c, "Program Files (x86)", "Steam")
    for rel, pat in (("config/loginusers.vdf", r'"(?:AccountName|PersonaName)"\s+"([^"]+)"'),
                     ("config/config.vdf", r'"Accounts"\s*\{\s*"([^"]+)"')):
        p = os.path.join(steam, rel)
        if not inside(drive_c, p):
            continue
        try:
            with open(p, encoding="utf-8", errors="replace") as f:
                text = f.read(1 << 20)
        except OSError:
            continue
        for m in re.finditer(pat, text):
            if len(m.group(1).strip()) >= 3:
                SECRETS.add(m.group(1).strip())


def name_forms(n):
    """n as logs and URLs carry it: as is, percent-encoded (spaces %20 or +), and with spaces as '+'."""
    from urllib.parse import quote, quote_plus
    return {n, quote(n, safe=""), quote_plus(n, safe=""), n.replace(" ", "+"), n.replace(" ", "%20")}


def redact(x, names=None):
    """x (results record, list or string) with every account identifier, email, token and known account or persona
    name replaced; applied to the whole record before it is written."""
    names = SECRETS if names is None else names
    if isinstance(x, dict):
        # keys too: app_logs keys are drive_c-relative paths (Steam/userdata/<accountid>/..., a persona name)
        return {redact(k, names): redact(v, names) for k, v in x.items()}
    if isinstance(x, list):
        return [redact(v, names) for v in x]
    if not isinstance(x, str):
        return x
    for rx, rep in _REDACT:
        x = rx.sub(rep, x)
    for n in sorted({f for n in names for f in name_forms(n)}, key=len, reverse=True):
        x = re.sub(re.escape(n), "<account>", x, flags=re.I)
    return x


for _n in os.environ.get("LAUNCHERS_REDACT", "").split(","):
    if len(_n.strip()) >= 3:
        SECRETS.add(_n.strip())


def write_results(path, meta, res):
    """Write res under an exclusive lock, merged with the file: two runs share it (the apps lock has 2 slots), so
    a unit another run wrote since this one loaded the file is kept when its "updated" is newer (res is updated in
    place with those)."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".lock", "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        try:
            with open(path) as f:
                disk = json.load(f).get("results", {})
        except (OSError, ValueError):
            disk = {}
        for k, v in disk.items():
            if k not in res or str(v.get("updated") or "") > str(res[k].get("updated") or ""):
                res[k] = v
        tmp = f"{path}.{os.getpid()}.tmp"
        with open(tmp, "w") as f:
            json.dump({"meta": redact(meta), "results": redact(res)}, f, indent=1, sort_keys=True)
            f.write("\n")
        os.replace(tmp, path)


def fetch(L):
    """The vendor's installer in the scripts' download cache, under its own file name."""
    name = L.get("file") or os.path.basename(L["url"].split("?")[0])
    d = compat.vmshare.script_cache("dl", L["sha256"])
    path = os.path.join(d, name)
    if os.path.isfile(path) and compat.sha256_file(path) == L["sha256"]:
        return path
    os.makedirs(d, exist_ok=True)
    tmp = path + ".part"
    import subprocess
    subprocess.run(["curl", "-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-time", "1800",
                    "-o", tmp, L["url"]], check=True)
    got = compat.sha256_file(tmp)
    if got != L["sha256"]:
        os.remove(tmp)
        raise ClientChanged(got)
    os.replace(tmp, path)
    return path


class ClientChanged(Exception):
    """The vendor's URL serves a different build than the pin."""


class Paused(Exception):
    """No gpu-tests turn within LK_MAX_WAIT, or LK_DEADLINE: stop, resume later."""


# ---------- evidence ----------

def inside(root, p):
    """p resolves (every symlink followed) to a place under root: host-side reads and writes in an environment
    never leave it (a Windows program can plant symlinks; a user folder linked to the Mac home would mean a
    privacy prompt)."""
    r = os.path.realpath(root)
    return os.path.commonpath([r, os.path.realpath(p)]) == r


def tail_lines(path, n=40, cap=6000, root=None):
    if root is not None and not inside(root, path):
        return []
    try:
        # O_NOFOLLOW + a regular-file check on the open descriptor: a link or FIFO planted after the caller's
        # checks is never followed or blocked on
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            import stat
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                os.close(fd)
                return []
        except OSError:
            os.close(fd)
            return []
        with os.fdopen(fd, "rb") as f:
            f.seek(0, 2)
            size = f.tell()
            f.seek(max(0, size - 256 * 1024))
            text = f.read().decode("utf-8", "replace")
    except OSError:
        return []
    return [x[-300:] for x in text.splitlines()[-n:]][-n:] if text else []


def copy_out(drive_c, pats, outdir):
    """A variant's `copy_out` globs (relative to drive_c): files copied whole to the unit's files/ folder, for
    later reading (such as the controller's full crash reports). Evidence
    folder only, never docs; 512 MB per file."""
    got = []
    for pat in pats:
        for p in sorted(glob.glob(os.path.join(drive_c, pat)))[:20]:
            if os.path.islink(p) or not os.path.isfile(p) or not inside(drive_c, p) or os.path.getsize(p) > 512 << 20:
                continue
            dst = os.path.join(outdir, "files", os.path.relpath(p, drive_c).replace("/", "__"))
            try:
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                shutil.copyfile(p, dst)
                got.append(os.path.basename(dst))
            except OSError:
                pass
    return got


def app_logs(drive_c, L, since, outdir):
    """The launcher's own logs written during the unit: the tail of each and its GPU-related lines; the
    files are copied to the unit's evidence folder (never into docs: they may hold an account name)."""
    found, cand = {}, []
    for pat in L.get("logs", []):
        for d in glob.glob(os.path.join(drive_c, pat)):
            if os.path.islink(d) or not inside(drive_c, d):
                continue
            for root, dirs, files in os.walk(d, followlinks=False):
                if not inside(drive_c, root):
                    dirs[:] = []
                    continue
                dirs[:] = [x for x in dirs if not os.path.islink(os.path.join(root, x))]
                for f in files:
                    p = os.path.join(root, f)
                    try:
                        st = os.lstat(p)
                    except OSError:
                        continue
                    if (os.path.isfile(p) and not os.path.islink(p) and st.st_mtime >= since - 5 and st.st_size <= 64 << 20
                            and inside(drive_c, p)):
                        cand.append((st.st_mtime, p, st.st_size))
    # newest first: a launcher that restarts itself leaves dozens of rotated logs, the last ones tell how it ended
    for _, p, size in sorted(cand, reverse=True)[:40]:
        lines = tail_lines(p, 400)
        rel = os.path.relpath(p, drive_c)
        found[rel] = {"bytes": size, "gpu_lines": [x for x in lines if GPU_LINE.search(x)][-12:]}
        try:
            dst = os.path.join(outdir, "logs", rel.replace("/", "__"))
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            with open(dst, "w") as o:
                o.write("\n".join(lines) + "\n")
        except OSError:
            pass
    return found


def processes(env_dir):
    """The environment's Windows processes (host processes whose working directory is inside it), by image
    name, with Chromium's process type (`--type=gpu-process`): whether a launcher's GPU process is alive."""
    import subprocess
    pids = compat.procs_with_cwd_under(os.path.realpath(env_dir))
    if not pids:
        return []
    out = subprocess.run(["ps", "-o", "command=", "-p", ",".join(map(str, pids))], capture_output=True,
                         text=True).stdout
    names = []
    for line in out.splitlines():
        line = line.strip()
        if not line or not re.match(r"[A-Za-z]:\\", line):
            continue  # wineserver, the preloader: not a Windows program
        exe = re.split(r"\.exe\b", line, maxsplit=1, flags=re.I)[0].replace("\\", "/").rsplit("/", 1)[-1] + ".exe"
        t = m.group(1) if (m := re.search(r"--type=([a-z-]+)", line)) else None
        names.append(exe + (f" [{t}]" if t else ""))
    return sorted(names)[:80]


# ---------- one unit ----------

def window_shots(s, eid, L, settle, udir, r):
    """Settle, then two screenshots 10 s apart of the launcher's largest matching window (else the largest
    visible one); r gets both classifications and the final kind."""
    time.sleep(settle)
    shots = []
    for i in range(2):
        # a launcher may swap its windows (Epic replaces its window within the 10 s): look again for up to
        # refind_s before calling the window gone
        deadline = time.monotonic() + L.get("refind_s", 15)
        while True:
            wins = [x for x in cv1.windows(s, eid) if x.get("visible", True)]
            cand = [x for x in wins if matches(L, x)] or wins
            if cand or time.monotonic() >= deadline:
                break
            time.sleep(1)
        if not cand:
            shots.append({"kind": "gone"})
        else:
            w = max(cand, key=cv1.area)
            path = os.path.join(udir, f"shot{i}.png")
            sh = cv1.shot(s, eid, w["hwnd"], path)
            c = classify_png(path) if sh else {"kind": "no_capture"}
            shots.append({"title": w.get("title"), "class": w.get("class"), **c,
                          **({"controller_detail": sh.get("detail"), "source": sh.get("source"),
                              "path": sh.get("path")} if sh else {})})
        r["windows"] = [x.get("title") or "(" + str(x.get("class")) + ")" for x in wins][:12]
        if i == 0:
            time.sleep(10)
    r["shots"] = shots
    return shots[-1].get("kind")


def egress_summary(path):
    """The allowlist proxy's log of an egress environment, summarised: connections relayed per host and the
    hosts it refused (DNS names and connects), so a vendor list grows only from what its launcher asked for."""
    out = {"relayed": {}, "refused": {}}
    lines = []
    if path:
        try:
            # the controller's own log (<home>/egress/<env>, outside the environment); the last 2 MB
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            with os.fdopen(fd, "rb") as f:
                f.seek(0, 2)
                f.seek(max(0, f.tell() - (2 << 20)))
                lines = f.read().decode("utf-8", "replace").splitlines()
        except OSError:
            pass
    for ln in lines:
        try:
            e = json.loads(ln)
        except ValueError:
            continue
        ev, host = e.get("event"), str(e.get("host") or e.get("resolved_for") or e.get("ip") or "?")[:120]
        if ev in ("dns_refused", "refused", "connect_failed"):
            out["refused"][host] = out["refused"].get(host, 0) + 1
        elif ev == "connection":
            out["relayed"][host] = out["relayed"].get(host, 0) + 1
    return out


def run_unit(s, L, variant, vcfg, udir):
    r = {"id": L["id"], "name": L["name"], "variant": variant, "toolkit": L.get("toolkit"),
         "engine_id": cv1.engine_id()}
    t0, t_wall = time.monotonic(), time.time()
    os.makedirs(udir, exist_ok=True)
    compat.vmshare._done.clear()
    args = {"base": L.get("base", DEFAULT_BASE)}
    if L.get("egress"):
        args["egress"] = L["egress"]
    elif online() and L["id"] in VENDOR_EGRESS:
        args["egress"] = L["id"]
        r["network"] = "vendor:" + L["id"]
    ok, env, _ = s.call("env_create", **args)
    if not ok:
        r.update(verdict="not_run", stage="env", reason=json.dumps(env)[:300])
        return r
    eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
    r["env"] = eid
    note_accounts(drive_c)
    try:
        exe = L.get("exe") if L.get("base") else None
        if not exe:
            try:
                src = fetch(L)
            except ClientChanged as e:
                r.update(verdict="not_run", stage="download", reason=f"client_changed: the vendor now serves sha256 {e}")
                return r
            except Exception as e:  # noqa: BLE001
                r.update(verdict="not_run", stage="download", reason=f"download: {e}"[:300])
                return r
            dest = f"C:\\apps\\{L['id']}\\" + os.path.basename(src)
            ok, ins, _ = s.call("install", env=eid, path=src, dest=dest)
            if not ok:
                r.update(verdict="install_failed", stage="install", reason=json.dumps(ins)[:300])
                return r
            if L.get("launch_installer"):
                exe = dest
            else:
                exe = install(s, L, eid, drive_c, dest, r)
                if not exe:
                    r["log_tail"] = cv1.run_log(s, eid)
                    return r
        r["exe"] = exe
        r["install_s"] = round(time.monotonic() - t0, 1)
        try:
            lock = unitrun.GpuLock().__enter__()
        except unitrun.LockBusy as e:
            raise Paused(str(e)) from e
        try:
            r["lock_wait_s"] = round(time.monotonic() - t0 - r["install_s"], 1)
            launch_and_check(s, L, vcfg, eid, exe, udir, r, t_wall, drive_c)
        finally:
            cv1.stop_env(s, eid)
            lock.__exit__(None, None, None)
    finally:
        cv1.stop_env(s, eid)
        if isinstance(env.get("egress"), dict):
            r["egress"] = egress_summary(env["egress"].get("log"))
        # LAUNCHERS_KEEP_ENV=1: the environment is kept (stopped) for a person's sign-in session and a base
        # snapshot after it; the harness never types into it
        keep = os.environ.get("LAUNCHERS_KEEP_ENV") == "1"
        if keep:
            r["kept_env"] = eid
        for _ in range(0 if keep else 3):
            try:
                ok, d, _ = s.cleanup_call("env_destroy", timeout=180, env=eid)
            except compat.SessionError as e:
                ok, d = False, {"error": str(e)}
            if ok:
                break
            r["cleanup_error"] = json.dumps(d)[:300]
            time.sleep(2)
        mc = compat.mac_crashes_since(t_wall)
        if mc:
            r["mac_crashes"] = mc
        r["total_s"] = round(time.monotonic() - t0, 1)
        r["updated"] = time.strftime("%Y-%m-%dT%H:%M:%S")
        if L.get("network") and not r.get("network") and r.get("verdict") in ("no_window", "blank", "blank_white", "blank_black"):
            r["verdict"], r["network_note"] = "needs_network", L["network"]
    return r


def install(s, L, eid, drive_c, dest, r):
    st = L["setup"]
    if st.get("msi"):
        exe, args = "C:\\windows\\system32\\msiexec.exe", ["/i", dest, "/qn", "/norestart", "/l*v", "C:\\apps\\setup.log"]
    else:
        exe, args = dest, st.get("args", [])
    t = time.monotonic()
    if st.get("drive"):
        # an installer that shows its pages whatever its switches say (Rockstar's ignores /quiet and asks for
        # a language): its buttons are pressed (compat.drive_installer: setup.buttons first, then Next,
        # Install, ...; a licence box only with setup.accept_licence, its text's sha256 recorded) until the
        # launcher's exe is on disk or the deadline passes
        ok, out, _ = s.call("launch", env=eid, exe=exe, args=args, ready_ms=30000, display="headless", d3d11="wine")
        if not ok:
            r.update(verdict="install_failed", stage="setup", reason=json.dumps(out)[:400])
            return None
        deadline = t + st.get("timeout_ms", 900000) / 1000
        pressed = []
        # one drive_installer pass (it remembers the licence boxes it ticked; Rockstar's owner-drawn box reports no
        # state and a second click unticks it); it returns when the installer's windows are gone or the deadline
        pressed += compat.drive_installer(s, eid, st, r, deadline - time.monotonic())
        while (time.monotonic() < deadline and not r.get("setup_stopped")
               and not compat.find_exe(drive_c, L["exe"], L.get("exe_under"))):
            if cv1.live_status(s, eid).get("state") in ("exited", "quiesced"):
                break
            time.sleep(5)  # the bundle's last files after its window closed
        r["setup_pressed"] = pressed[:40]
        time.sleep(st.get("settle_after_s", 5))  # files the installer writes after the exe
    else:
        ok, out, _ = s.call("run", env=eid, exe=exe, args=args, timeout_ms=st.get("timeout_ms", 900000),
                            display="headless", d3d11="wine", wait_children=True)
        if not ok:
            r.update(verdict="install_failed", stage="setup", reason=json.dumps(out)[:400])
            return None
        r["setup_exit"] = out.get("exit_code")
        if out.get("children"):
            r["setup_children"] = out["children"]
    r["setup_s"] = round(time.monotonic() - t, 1)
    cv1.stop_env(s, eid)
    found = compat.find_exe(drive_c, L["exe"], L.get("exe_under"))
    if not found:
        r["setup_log_tail"] = tail_lines(os.path.join(drive_c, "apps", "setup.log"), 30, root=drive_c)
        r.update(verdict="install_failed", stage="locate",
                 reason=f"{L['exe']} not found after setup (exit code {r.get('setup_exit')})")
        return None
    return found


def matches(L, w):
    return (w.get("visible", True) and w.get("title") and re.search(L["window"], w["title"], re.I)
            and (not L.get("window_class") or re.search(L["window_class"], w.get("class") or "")))


def save_trace(s, eid, udir, r):
    """A variant's Wine trace channels (`trace`, e.g. "+seh,+loaddll"): the engine log of the run, whole as the
    controller returns it, in trace.log in the unit directory."""
    ok, lg, _ = s.call("run_log", env=eid, lines=200000)
    v = (lg or {}).get("log_tail") if ok else None
    if isinstance(v, list):
        v = "\n".join(map(str, v))
    with open(os.path.join(udir, "trace.log"), "w") as f:
        f.write(v or "")
    r["trace_log"] = len(v or "")


def wait_window(s, L, eid, exe, args, d3d11, r, prefix="", display="headless", d3d_ec=None, trace=None):
    """Launch, then wait up to ready_s for the launcher's window (title regex and, when given, window class:
    Steam's bootstrapper shows a "Steam" update window before the client's own). The launched program may
    exit and relaunch itself (Steam's update restart, exit code 42; a launcher's elevation or handoff): the
    unit ends early only when no window of the environment shows for relaunch_grace_s after it exited."""
    t0 = time.monotonic()
    face = {} if d3d_ec is None else {"d3d_ec": bool(d3d_ec)}
    if trace:
        face["trace"] = trace
    ok, out, _ = s.call("launch", env=eid, exe=exe, args=args, ready_ms=1500, display=display, d3d11=d3d11, **face)
    if face and ok:
        r[prefix + "d3d_face"] = out.get("d3d_face")
    if not ok:
        err = out.get("error", {})
        r[prefix + "launch_error"] = (err.get("kind", "?") + ": " + err.get("message", ""))[:400]
        return None
    pending = [dict(st, _re=re.compile(st["window"], re.I)) for st in L.get("dismiss", [])]
    seen, gone_since, wins = [], None, []
    while time.monotonic() - t0 < L.get("ready_s", 120):
        wins = [x for x in cv1.windows(s, eid) if x.get("visible", True)]
        for x in wins:
            t = (x.get("title") or "") + " / " + str(x.get("class"))
            if t not in seen:
                seen.append(t)
        for st in list(pending):
            hit = next((x for x in wins if st["_re"].search(x.get("title") or "")), None)
            if hit and cv1.dismiss(s, eid, st, hit):
                r.setdefault(prefix + "dismissed", []).append(hit.get("title"))
                pending.remove(st)
        cand = [x for x in wins if matches(L, x)]
        if cand:
            r[prefix + "window_s"] = round(time.monotonic() - t0, 1)
            r[prefix + "seen"] = seen[:12]
            return max(cand, key=cv1.area)
        st = cv1.live_status(s, eid)
        if st.get("state") in ("exited", "quiesced") and not wins:
            gone_since = gone_since or time.monotonic()
            if time.monotonic() - gone_since > L.get("relaunch_grace_s", 8):
                r[prefix + "exited_early"] = True
                break
        else:
            gone_since = None
        time.sleep(1)
    r[prefix + "seen"] = seen[:12]
    if getattr(s, "windows_error", None):
        # an empty list from a failed `windows` call is not "no window" (Rockstar 2026-11-05: its
        # trace shows "Rockstar Games - Sign In" shown, the harness saw [])
        r[prefix + "windows_error"] = s.windows_error
    r[prefix + "gaps"] = cv1.gaps_of(cv1.live_status(s, eid))
    return None


def pe_machine(drive_c, name):
    """The COFF Machine field of the installed exe `name` under drive_c, None when unreadable."""
    win = compat.find_exe(drive_c, name)
    if not win:
        return None
    try:
        with open(os.path.join(drive_c, *win[3:].split("\\")), "rb") as f:
            head = f.read(4096)
        off = int.from_bytes(head[0x3C:0x40], "little")
        if head[:2] != b"MZ" or head[off:off + 4] != b"PE\0\0":
            return None
        return int.from_bytes(head[off + 4:off + 6], "little")
    except (OSError, ValueError):
        return None


def hang_dump(s, eid, drive_c, udir, r, name, tag="hang"):
    """LAUNCHERS_HANG_DUMP=1: the evidence of a launcher that runs without a window. winedbg's process list,
    then, attached to the first process named `name`, its modules (info share), threads (info thread) and
    every thread's stack (bt all), each from its own winedbg run (a session that fails on one thread ends);
    plus a 5 s macOS sample of its Wine host process (Apple's tool, no debugger prompt). Files hang-*.txt
    in the unit directory, a summary in r["hang_dump"]."""
    import subprocess
    out = {}

    def wdbg(cmds, key):
        # drive_c is the guest's: the directory itself is opened without following a link (the
        # environment directory above it is ours), the file is created relative to that descriptor
        # with O_EXCL|O_NOFOLLOW, never reusing an entry; a link re-planted meanwhile skips the dump
        fname = f"vmm_hang_{key}.txt"
        try:
            dfd = os.open(drive_c, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        except OSError as e:
            out[key + "_error"] = f"drive_c: {e.strerror}"
            return ""
        try:
            try:
                os.unlink(fname, dir_fd=dfd)
            except FileNotFoundError:
                pass
            fd = os.open(fname, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=dfd)
            with os.fdopen(fd, "w") as f:
                f.write(cmds + "\nquit\n")
            ok, o, _ = s.call("run", env=eid, exe="C:\\windows\\system32\\winedbg.exe", args=["--file", "C:\\" + fname],
                              timeout_ms=120000, display="headless", d3d11="wine")
            try:
                os.unlink(fname, dir_fd=dfd)
            except FileNotFoundError:
                pass
        except OSError as e:
            out[key + "_error"] = f"{fname}: {e.strerror}"
            return ""
        finally:
            os.close(dfd)
        text = (o.get("output") or "") if isinstance(o, dict) else str(o)
        with open(os.path.join(udir, f"{tag}-{key}.txt"), "w") as f:
            f.write(text)
        out[key] = len(text)
        return text

    info = wdbg("info process", "process")
    m = re.search(r"([0-9a-f]{8})[ \t]+\d+[ \t]+(?:\\_[ \t]+)*'" + re.escape(name) + "'", info, re.I)
    # winedbg's attach starts its break-in thread at the 64-bit DbgUiRemoteBreakin; in a 32-bit (WoW64)
    # process that thread runs at the address truncated to 32 bits, faults, and its handler kills the
    # process (Battle.net 2026-11-05: Crash.txt at the dump's second), so 32-bit launchers get no attach
    if m and pe_machine(drive_c, name) == 0x14C:
        out["attach_skipped"] = "i386"
    elif m:
        for key, c in (("share", "info share"), ("thread", "info thread"), ("bt", "bt all")):
            wdbg(f"attach 0x{m.group(1)}\n{c}\ndetach", key)
    else:
        out["error"] = f"no process {name!r}"
    # only this environment's processes (cwd inside it), never another environment's or lane's
    own = compat.procs_with_cwd_under(os.path.realpath(os.path.dirname(drive_c)))
    ps = subprocess.run(["ps", "-ww", "-o", "pid=,command=", "-p", ",".join(map(str, own))], capture_output=True,
                        text=True, errors="replace").stdout if own else ""
    pid = next((ln.split()[0] for ln in ps.splitlines() if name.lower() in ln.lower()), None)
    if pid:
        subprocess.run(["/usr/bin/sample", pid, "5", "-file", os.path.join(udir, f"{tag}-sample.txt")],
                       capture_output=True, timeout=90)
        out["sample_pid"] = int(pid)
        if os.environ.get("VMMATE_X86_GUESTDUMP") == "1":
            gd = os.path.join(os.path.dirname(os.path.abspath(__file__)), "guestdump.py")
            with open(os.path.join(udir, f"{tag}-guest.txt"), "w") as f:
                for _ in range(2):  # two dumps a few seconds apart: a spin keeps its RIP, progress moves it
                    g = subprocess.run([sys.executable, "-I", gd, "--prefix", os.path.dirname(drive_c), "--pid", pid, "--wait", "5"],
                                       capture_output=True, text=True, errors="replace", timeout=60)
                    f.write(g.stdout + g.stderr)
                    out["guest"] = out.get("guest", 0) + len(g.stdout)
    r.setdefault("hang_dump", {})[name] = out


def online_flow(s, L, eid, drive_c, udir, r):
    """LAUNCHERS_NETWORK=vendor: follow a launcher from its first window to its sign-in screen. Watches the
    windows for up to online_flow.timeout_s (default 240 s), a screenshot of the largest one every 30 s (flowN.png)
    and the title/class/size of each new window in r["flow_seen"]. Steps ({"window": title regex, "size": [w, h]
    optional, "click": [x, y] in the window, "once" by design}) press installer buttons only (each licence page
    logged in docs/compat/licences.md); no field is ever typed in, so nothing here can sign in. client_exe
    (with client_under, client_args, client_d3d11 default vmmate) is started when it is on disk and no installer
    window is left. Ends at done_window
    (title regex) or the timeout; the unit's two screenshots follow. A step waits until after_s; with retry_s it is
    pressed again every retry_s seconds (at most max_clicks, default 3) while its window still matches."""
    fl = L.get("online_flow") or {}
    t0, timeout = time.monotonic(), fl.get("timeout_s", 240)
    pending = [dict(st, _re=re.compile(st["window"], re.I)) for st in fl.get("steps", [])]
    done = re.compile(fl["done_window"], re.I) if fl.get("done_window") else None
    seen, shots, clicks, next_shot, started = [], [], [], 15.0, False
    while time.monotonic() - t0 < timeout:
        wins = [x for x in cv1.windows(s, eid) if x.get("visible", True)]
        now = time.monotonic() - t0
        for x in wins:
            rc = x.get("rect") or [0, 0, 0, 0]
            t = f"{x.get('title') or ''} / {x.get('class')} / {rc[2] - rc[0]}x{rc[3] - rc[1]}"
            if t not in [y[1] for y in seen]:
                seen.append((round(now), t))
                if x.get("class") == "#32770":  # a dialog's text: what it reports is the evidence
                    _, cs, _ = s.call("controls", env=eid, hwnd=x["hwnd"])
                    r.setdefault("flow_dialogs", []).append(
                        {"title": x.get("title"), "text": [c.get("title") for c in cs.get("controls", []) if c.get("title")][:10]})
        if done and (hit := next((x for x in wins if done.search(x.get("title") or "")), None)):
            r["flow_done"] = hit.get("title")
            break
        for st in list(pending):
            if now < st.get("after_s", 0) or now < st.get("_next", 0):
                continue
            hit = next((x for x in wins if st["_re"].search(x.get("title") or "") and (
                not st.get("size") or [x["rect"][2] - x["rect"][0], x["rect"][3] - x["rect"][1]] == st["size"])), None)
            if not hit:
                continue
            cv1.shot(s, eid, hit["hwnd"], os.path.join(udir, f"step{len(clicks)}.png"))
            if st.get("drive"):
                # a native wizard (Inno Setup, NSIS): compat's installer driver presses its real buttons by
                # caption; a licence page only with accept_licence, its text's sha256 recorded in r
                pressed = compat.drive_installer(s, eid, st["drive"], r, st["drive"].get("timeout_s", 240))
                clicks.append({"t": round(now), "window": hit.get("title"), "pressed": pressed[:40]})
                pending.remove(st)
                break
            rep = s.call("click", env=eid, hwnd=hit["hwnd"], x=st["click"][0], y=st["click"][1], settle_ms=400,
                         hold_ms=120, sync=True, sync_timeout_ms=10000)
            clicks.append({"t": round(now), "window": hit.get("title"), "at": st["click"], "ok": bool(rep[0])})
            st["_n"] = st.get("_n", 0) + 1
            if st.get("retry_s") and st["_n"] < st.get("max_clicks", 3):
                # a page that ignores a click made before it is ready: pressed again while it still shows
                st["_next"] = now + st["retry_s"]
            else:
                pending.remove(st)
            break
        if fl.get("client_exe") and not started and not wins:
            client = compat.find_exe(drive_c, fl["client_exe"], fl.get("client_under"))
            if client:
                ok, out, _ = s.call("launch", env=eid, exe=client, args=fl.get("client_args", []), ready_ms=1500,
                                    display="headless", d3d11=fl.get("client_d3d11", "vmmate"))
                started = ok
                r["flow_client"] = client if ok else json.dumps(out)[:300]
        if wins and now >= next_shot and len(shots) < 40:
            path = os.path.join(udir, f"flow{len(shots)}.png")
            w = max(wins, key=cv1.area)
            sh = cv1.shot(s, eid, w["hwnd"], path)
            if sh:
                shots.append({"t": round(now), "title": w.get("title"), "path": cv1.portable(path),
                              "source": sh.get("source"), "detail": sh.get("detail")})
            next_shot = now + 30
        time.sleep(2)
    r["flow_s"] = round(time.monotonic() - t0, 1)
    r["flow_seen"], r["flow_shots"], r["flow_clicks"] = seen[:40], shots, clicks
    if os.environ.get("LAUNCHERS_HANG_DUMP") == "1" and not r.get("flow_done"):
        first = fl.get("hang_exe") or (os.path.basename(L["exe"]) if L.get("exe") else None)
        names = ([first] if first and not wins else []) + fl.get("dump", [])
        for i, n in enumerate(names):
            hang_dump(s, eid, drive_c, udir, r, n, tag=f"hang{i}" if i else "hang")


def launch_and_check(s, L, vcfg, eid, exe, udir, r, t_wall, drive_c):
    env_dir = os.path.dirname(drive_c)
    d3d11 = vcfg.get("d3d11", "vmmate")
    args = vcfg.get("args", L.get("args", []))
    # display: "headless" (default: winemagic frames, no Mac window); "desktop" (a variant that tells a capture
    # gap from a rendering one: the Mac window's own pixels)
    display = vcfg.get("display", "headless")
    r["d3d11"], r["args"] = d3d11, args
    if display != "headless":
        r["display"] = display
    if L.get("warmup"):
        # a first start that lets the client update itself (Steam's bootstrapper fetches the current client
        # into every fresh clone of its base and restarts), stopped once its window shows; the measured start
        # is the second, as a person's every later start is
        t = time.monotonic()
        w = wait_window(s, L, eid, exe, args, d3d11, r, prefix="warmup_", display=display)
        r["warmup_s"] = round(time.monotonic() - t, 1)
        r["warmup_ok"] = bool(w)
        time.sleep(L.get("warmup_hold_s", 0))
        cv1.stop_env(s, eid)
    game = vcfg.get("game")
    if game:
        # a free game Steam downloads and starts: its appmanifest is written while Steam is stopped (as
        # games-v1.py steam-prep does), so the measured start logs on, downloads it from Valve's hosts and
        # starts it (-applaunch), the way a person's click on Play does
        apps = os.path.join(drive_c, "Program Files (x86)", "Steam", "steamapps")
        if inside(drive_c, os.path.dirname(apps)):
            os.makedirs(apps, exist_ok=True)
        acf = os.path.join(apps, f"appmanifest_{int(game['appid'])}.acf")
        if inside(drive_c, apps) and not os.path.lexists(acf):
            fd = os.open(acf, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o644)
            with os.fdopen(fd, "w") as f:
                f.write(steam_acf(int(game["appid"]), game["installdir"]))
        args = args + ["-applaunch", str(int(game["appid"]))]
        r["args"] = args
    win = wait_window(s, L, eid, exe, args, d3d11, r, display=display, d3d_ec=vcfg.get("d3d_ec"), trace=vcfg.get("trace"))
    if not win:
        r["log_tail"] = cv1.run_log(s, eid)
        if vcfg.get("trace"):
            save_trace(s, eid, udir, r)
        r["procs"] = processes(env_dir)
        r["app_logs"] = app_logs(drive_c, L, t_wall, udir)
        if os.environ.get("LAUNCHERS_HANG_DUMP") == "1":
            # the launcher's exe, else (a bootstrapper launched as its installer) the flow's dump list
            fl = L.get("online_flow") or {}
            first = fl.get("hang_exe") or (os.path.basename(L["exe"]) if L.get("exe") else None)
            for name in [first] if first else fl.get("dump", []):
                hang_dump(s, eid, drive_c, udir, r, name)
        r.update(verdict="no_window", stage="launch",
                 reason=r.get("launch_error") or ("exited early" if r.get("exited_early") else
                                                  f"no window matching {L['window']!r} in {L.get('ready_s', 120)} s (saw {r.get('seen')})"))
        return
    r["first_title"] = win.get("title")
    if online():
        # a variant's online_flow keys override the launcher's (gog:direct adds client_exe)
        online_flow(s, {**L, "online_flow": {**(L.get("online_flow") or {}), **vcfg.get("online_flow", {})}},
                    eid, drive_c, udir, r)
    kind = window_shots(s, eid, L, L.get("settle_s", 20), udir, r)
    r["procs"] = processes(env_dir)
    live = cv1.live_status(s, eid)
    r["gaps"] = cv1.gaps_of(live)
    if live.get("crash"):
        r["crash"] = str(live["crash"])[:1500]
    r["log_tail"] = cv1.run_log(s, eid, lines=80)
    if vcfg.get("trace"):
        save_trace(s, eid, udir, r)
    r["d3d_log"] = tail_lines(os.path.join(drive_c, "vmmate", "d3d.log"), 30, root=drive_c)
    r["app_logs"] = app_logs(drive_c, L, t_wall, udir)
    if vcfg.get("copy_out"):
        r["copied"] = copy_out(drive_c, vcfg["copy_out"], udir)
    titles = " | ".join(r.get("windows", []))
    if kind == "rendered":
        r["verdict"] = "renders"
        # how far it got: its sign-in window, its main (home) window, or a small splash/updater window (an
        # offline environment keeps a launcher that must update or sign in first there: needs_network notes it)
        last = r["shots"][-1]
        w, h = last.get("size") or (0, 0)
        mw, mh = L.get("home_min", [800, 500])
        if L.get("signin_window") and re.search(L["signin_window"], titles, re.I):
            r["reached"] = "signin"
        elif w >= mw and h >= mh:
            r["reached"] = "home"
        elif L.get("small_window") == "signin":
            # a launcher whose sign-in window is its small window (Ubisoft Connect's 714x454 "Log in" page,
            # drawn by its CEF render process offline) and whose home is the large one
            r["reached"] = "signin"
        else:
            r["reached"] = "splash"
            if L.get("online") and not L.get("egress") and not r.get("network"):
                r["network_note"] = L["online"]
    elif kind in ("content_black", "content_white", "content_blank"):
        # the window's frame and toolbars draw, its content (a web view) does not
        r["verdict"] = kind
        r["reason"] = f"{kind}: {r['shots'][-1].get('title')!r} draws its frame around an empty middle"
    elif kind in ("black", "white", "blank"):
        r["verdict"] = {"black": "blank_black", "white": "blank_white"}.get(kind, "blank")
        r["reason"] = f"{kind} window {r['shots'][-1].get('title')!r} after {L.get('settle_s', 20) + 10} s"
    else:
        r.update(verdict="harness_error", stage="screenshot", reason=f"screenshot: {kind}")
    if game and r.get("verdict") == "renders":
        game_stage(s, L, game, eid, drive_c, udir, r)


STEAM_ACF = ('"AppState"\n{\n\t"appid"\t\t"%d"\n\t"Universe"\t\t"1"\n\t"StateFlags"\t\t"1026"\n'
             '\t"installdir"\t\t"%s"\n\t"LastUpdated"\t\t"0"\n\t"UpdateResult"\t\t"0"\n\t"SizeOnDisk"\t\t"0"\n'
             '\t"buildid"\t\t"0"\n\t"BytesToDownload"\t\t"0"\n\t"BytesDownloaded"\t\t"0"\n'
             '\t"AutoUpdateBehavior"\t\t"0"\n\t"AllowOtherDownloadsWhileRunning"\t\t"0"\n'
             '\t"ScheduledAutoUpdate"\t\t"0"\n}\n')


def steam_acf(appid, installdir):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9 ._-]*", installdir):
        raise ValueError(f"installdir {installdir!r}")
    return STEAM_ACF % (appid, installdir)


def acf_flags(path):
    try:
        m = re.search(r'"StateFlags"\s+"(\d+)"', open(path, errors="replace").read())
        return int(m.group(1)) if m else None
    except OSError:
        return None


STEAM_CONSOLE = "Program Files (x86)/Steam/logs/console_log.txt"


def steam_waits_eula(drive_c):
    """Steam's console log's last LaunchApp line says it waits for the EULA answer."""
    lines = [x for x in tail_lines(os.path.join(drive_c, STEAM_CONSOLE), 200, root=drive_c) if "ShowEula" in x
             or "LaunchApp" in x]
    return bool(lines) and "waiting for user response to ShowEula" in lines[-1]


def probes_match(shot, probes):
    """shot = png_rgb() result; probes = [[x, y, [r, g, b], tol], ...]: every probe pixel within tol per channel."""
    if not shot or not probes:
        return False
    w, h, px = shot
    for x, y, rgb, tol in probes:
        if not (0 <= x < w and 0 <= y < h):
            return False
        i = (y * w + x) * 3
        if any(abs(px[i + c] - rgb[c]) > tol for c in range(3)):
            return False
    return True


def eula_state(shot, eula):
    """'accept' (text loaded, Accept button where expected), 'retry' (the load-error view), or None."""
    if not shot or list(shot[:2]) != list(eula.get("size", [1280, 800])):
        return None
    if probes_match(shot, eula.get("accept_probes")):
        return "accept"
    if eula.get("retry") and probes_match(shot, eula.get("retry_probes")):
        return "retry"
    return None


def eula_modal(s, eid, mw, eula, drive_c, udir, g):
    """Answer Steam's in-window EULA modal: Retry while its text failed to load, then Accept, each only on a
    confirmed screen; g gets the shots, the states seen and, when the screen is not the modal, harness_error."""
    states = g.setdefault("eula_states", [])
    for k in range(4):
        path = os.path.join(udir, f"eula{k}.png")
        sh = cv1.shot(s, eid, mw["hwnd"], path)
        g.setdefault("eula_shots", []).append(sh and sh.get("path"))
        try:
            shot = png_rgb(open(path, "rb").read()) if sh else None
        except OSError:
            shot = None
        waits = steam_waits_eula(drive_c)
        st = eula_state(shot, eula) if waits else None
        states.append(st or ("not_waiting" if not waits else "unconfirmed"))
        if st is None:
            if k and not waits and states[-2] == "accept":
                g["eula_accepted"] = True  # Steam no longer waits: the Accept click registered
                return
            g["verdict"] = "harness_error"
            g["reason"] = (f"EULA modal not confirmed ({states[-1]}): no click in the signed-in window; "
                           f"see {os.path.basename(path)}")
            return
        x, y = eula["click"] if st == "accept" else eula["retry"]
        # CEF acts on a click after it saw the pointer arrive: move, settle, press and hold briefly, and wait
        # until the client processed it
        rep = s.call("click", env=eid, hwnd=mw["hwnd"], x=x, y=y, settle_ms=eula.get("settle_ms", 400),
                     hold_ms=eula.get("hold_ms", 120), sync=True, sync_timeout_ms=10000)
        # the helper's reply names the child window the click went to and how (input or messages): Steam's
        # store CefBrowserWindow overlaps the SteamUI one, so a click can land in the wrong browser
        g.setdefault("eula_click_replies", []).append(redact(str(rep))[:400])
        g["eula_clicks"] = g.get("eula_clicks", 0) + 1
        time.sleep(eula.get("after_s", 6))
    g["verdict"] = "harness_error"
    g["reason"] = "EULA modal still shown after Retry/Accept (states " + ",".join(states) + ")"



def game_stage(s, L, game, eid, drive_c, udir, r):
    """After the client's window: wait for the game's download (appmanifest StateFlags 4 = fully installed),
    answer its EULA dialog (the dialog is screenshotted first; game.eula: title regex and the Accept click
    point, the licence logged in licences.md), then wait for the game's own window and classify it. The
    verdict stays the client's; r["game"] has the game's own."""
    acf = os.path.join(drive_c, "Program Files (x86)", "Steam", "steamapps", f"appmanifest_{int(game['appid'])}.acf")
    if not inside(drive_c, acf):
        acf = os.devnull
    g = r["game"] = {"appid": game["appid"], "verdict": "no_window"}
    t0 = time.monotonic()
    win_re = re.compile(game["window"], re.I)
    eula = game.get("eula") or {}
    eula_re = re.compile(eula["window"], re.I) if eula.get("window") else None
    seen = []
    while time.monotonic() - t0 < game.get("ready_s", 600):
        fl = acf_flags(acf)
        if fl == 4 and "installed_s" not in g:
            g["installed_s"] = round(time.monotonic() - t0, 1)
        if fl == 4 and "play_s" not in g and time.monotonic() - t0 - g["installed_s"] > 20 and not g.get("eula_clicks"):
            # Steam acts on -applaunch at its start, before the download finished: the Play click, as a
            # person makes it once the download is done, is a steam://run request to the running client
            s.call("run", env=eid, exe=L["exe"], args=[f"steam://run/{int(game['appid'])}"], timeout_ms=60000,
                   display="headless")
            g["play_s"] = round(time.monotonic() - t0, 1)
        wins = [x for x in cv1.windows(s, eid) if x.get("visible", True)]
        for x in wins:
            t = (x.get("title") or "") + " / " + str(x.get("class"))
            if t not in seen:
                seen.append(t)
        ew = next((x for x in wins if eula_re and eula_re.search(x.get("title") or "")), None)
        if (eula.get("in_window") and not g.get("eula_clicks") and "play_s" in g
                and time.monotonic() - t0 - g["play_s"] > eula.get("wait_s", 30)):
            # Steam shows a game's EULA as a modal inside its main window (console_log: "LaunchApp waiting for
            # user response to ShowEula"). The window is the signed-in client: a click lands only on a screen
            # confirmed to be that modal (Steam's log says so, the client is the expected size, the button
            # pixels match eula.accept / eula.retry probes); anything else stops the unit with a harness
            # error and its screenshot, never a blind click (licences.md row per acceptance)
            mw = next((x for x in wins if re.search(eula["in_window"], x.get("title") or "")
                       and (not L.get("window_class") or re.search(L["window_class"], x.get("class") or ""))), None)
            if mw:
                g["eula_clicks"] = 1
                eula_modal(s, eid, mw, eula, drive_c, udir, g)
                if g.get("verdict") == "harness_error":
                    break
                continue
        if ew and g.get("eula_clicks", 0) < 3:
            p = os.path.join(udir, f"eula{g.get('eula_clicks', 0)}.png")
            sh = cv1.shot(s, eid, ew["hwnd"], p)
            g["eula_shot"] = sh and sh.get("path")
            g["eula_title"] = ew.get("title")
            try:
                shot = png_rgb(open(p, "rb").read()) if sh else None
            except OSError:
                shot = None
            # a dialog of its own (title match): clicked only when its screenshot is the expected size and its
            # Accept button pixels match eula.accept_probes; otherwise no click (the session may be signed in)
            if eula_state(shot, eula) != "accept":
                g["verdict"] = "harness_error"
                g["reason"] = f"EULA window not confirmed (size/probes): no click; see {os.path.basename(p)}"
                break
            x, y = eula["click"]
            s.call("click", env=eid, hwnd=ew["hwnd"], x=x, y=y, settle_ms=eula.get("settle_ms", 400),
                   hold_ms=eula.get("hold_ms", 120), sync=True, sync_timeout_ms=10000)
            g["eula_clicks"] = g.get("eula_clicks", 0) + 1
            time.sleep(5)
            continue
        gw = [x for x in wins if win_re.search(x.get("title") or "") and not (eula_re and eula_re.search(x.get("title") or ""))]
        if gw:
            w = max(gw, key=cv1.area)
            g["window_s"] = round(time.monotonic() - t0, 1)
            time.sleep(game.get("settle_s", 15))
            path = os.path.join(udir, "game.png")
            sh = cv1.shot(s, eid, w["hwnd"], path)
            c = classify_png(path) if sh else {"kind": "no_capture"}
            g.update(title=w.get("title"), shot={**c, **({"source": sh.get("source"), "path": sh.get("path")} if sh else {})})
            g["verdict"] = {"rendered": "renders", "black": "blank_black", "white": "blank_white",
                            "blank": "blank"}.get(c.get("kind"), "harness_error")
            break
        time.sleep(3)
    g["state_flags"] = acf_flags(acf)
    g["seen"] = seen[:16]
    g["gaps"] = cv1.gaps_of(cv1.live_status(s, eid))


# ---------- commands ----------

def desktop_units(sel, variants_opt):
    """The selected units (id:variant) whose variant runs on the desktop display (real Mac windows)."""
    out = []
    for L in sel:
        variants = L.get("variants") or {"default": {}}
        names = variants_opt.split(",") if variants_opt else L.get("default_variants") or list(variants)
        out += [f"{L['id']}:{v}" for v in names if v in variants and variants[v].get("display", "headless") != "headless"]
    return out


def cmd_run(argv):
    import argparse
    # the controller applies apps/compat/writecopy.json by default (=0 is the kill switch);
    # the harness still sets it so a session never depends on the default
    os.environ.setdefault("VMMATE_WRITECOPY_COMPAT", "1")
    ap = argparse.ArgumentParser(prog="launchers.py run")
    ap.add_argument("--only")
    ap.add_argument("--variants")
    ap.add_argument("--fresh", action="store_true")
    ap.add_argument("--redo", action="store_true", help="rerun the selected units even if today's results have them")
    ap.add_argument("--allow-desktop", action="store_true",
                    help="run variants with \"display\": \"desktop\" (real Mac windows); refused without it")
    o = ap.parse_args(argv)
    sel0 = [L for L in suite() if not o.only or L["id"] in o.only.split(",")]
    desk = desktop_units(sel0, o.variants)
    if desk and not o.allow_desktop:
        print("launchers: refusing to open windows on the Mac's screen (variants with \"display\": \"desktop\": "
              + ", ".join(desk) + "); --allow-desktop runs them anyway (a person at the Mac)", file=sys.stderr)
        return 2
    compat.VMM = vmm_path()
    if hasattr(unitrun, "install_handlers"):
        unitrun.install_handlers()
    sel = [L for L in suite() if not o.only or L["id"] in o.only.split(",")]
    for L in suite():
        if L.get("base"):  # the private bases: their names are known before any unit runs
            note_accounts(os.path.join(cv1.data_root(), "bases", L["base"], "drive_c"))
    date = time.strftime("%Y-%m-%d")
    path = results_path(date)
    res = {}
    if os.path.isfile(path) and not o.fresh:
        res = json.load(open(path)).get("results", {})
    meta = {"date": date, "engine": engine_label() + env_tag(), "engine_id": cv1.engine_id(), "controller": compat.VMM,
            "suite": os.path.relpath(SUITE, ROOT)}
    run_id = f"{date}-{engine_label()}{env_tag()}"
    os.makedirs(os.path.join(WORK, run_id), exist_ok=True)
    s = None
    rc = 0
    try:
        for L in sel:
            variants = L.get("variants") or {"default": {}}
            names = o.variants.split(",") if o.variants else L.get("default_variants") or list(variants)
            for v in names:
                if v not in variants:
                    continue
                key = f"{L['id']}:{v}"
                if not o.redo and key in res and res[key].get("verdict") not in ("harness_error", None):
                    continue
                if unitrun.deadline_passed():
                    raise Paused("LK_DEADLINE")
                if s is None or s.broken:
                    if "VMMATE_D3D_DIAG" not in os.environ:
                        os.environ["VMMATE_D3D_DIAG"] = "1"
                    extra_env = (
                        {"VMMATE_AGENT_INTERNET_TEST": "1"}
                        if any(
                            u.get("egress") in VENDOR_EGRESS or (online() and u["id"] in VENDOR_EGRESS)
                            for u in sel
                        )
                        else None
                    )
                    s = cv1.session("vmmate", os.path.join(WORK, run_id, "mcp.err"), extra_env=extra_env)
                log(f"{key}: start")
                udir = os.path.join(WORK, run_id, key.replace(":", "-"))
                try:
                    r = run_unit(s, L, v, variants[v], udir)
                except compat.SessionError as e:
                    r = {"id": L["id"], "variant": v, "verdict": "harness_error", "reason": f"session: {e}"[:300]}
                    s = None
                except (Paused, unitrun.Stopped):
                    raise
                except Exception as e:  # noqa: BLE001  (a suite or harness bug: this unit fails, the rest runs)
                    r = {"id": L["id"], "variant": v, "verdict": "harness_error", "reason": f"{type(e).__name__}: {e}"[:300]}
                res[key] = redact(cv1.portable(r))
                write_results(path, meta, res)
                gv = f" game={r['game'].get('verdict')}" if r.get("game") else ""
                log(f"{key}: {r.get('verdict')}{gv} {r.get('reason', '')}"[:300])
    except Paused as e:
        log(f"paused: {e}")
        rc = PAUSED
    except unitrun.Stopped:
        rc = PAUSED
    finally:
        if s is not None:
            try:
                s.close()
            except Exception:  # noqa: BLE001
                pass
    write_results(path, meta, res)
    print(json.dumps({k: v.get("verdict") for k, v in sorted(res.items())}))
    return rc


def latest():
    files = sorted(glob.glob(os.path.join(OUTDIR, "*.json")))
    return files[-1] if files else None


def cmd_report(_argv):
    f = latest()
    if not f:
        print("no results")
        return 1
    # every results file of the latest date (one per engine): a unit's row comes from the newest run of it
    date = os.path.basename(f)[:10]
    res = {}
    for g in sorted(glob.glob(os.path.join(OUTDIR, date + "-*.json"))):
        d = json.load(open(g))
        tag = " (dcomp)" if (d["meta"].get("engine") or "").endswith("-dcomp") else ""
        for k, r in d["results"].items():
            k += tag  # a switch run is its own row, next to the default run's
            r = dict(r, _engine=d["meta"].get("engine"))
            if k not in res or (r.get("updated") or "") >= (res[k].get("updated") or ""):
                res[k] = r
    rows = ["| Launcher | Variant | Verdict | Window | Screenshot | Engine | Note |", "|---|---|---|---|---|---|---|"]
    for k, r in sorted(res.items()):
        sh = (r.get("shots") or [{}])[-1]
        shot = f"{sh.get('kind')} (dom {sh.get('dominant')}, edges {sh.get('edges')})" if sh.get("kind") else "-"
        gv = f"game {r['game'].get('verdict')}" if r.get("game") else None
        note = " / ".join(x for x in (r.get("reached"), gv, r.get("reason"), r.get("network_note")) if x)
        note = note.replace("|", "/").replace("\n", " ")[:160]
        rows.append(f"| {r.get('name', r.get('id'))} | {r.get('variant')} | {r.get('verdict')} | "
                    f"{(r.get('first_title') or '-').replace('|', '/')} | {shot} | {r['_engine']} | {note} |")
    gen = f"<!-- GENERATED by scripts/launchers.py report from docs/compat/launchers/{date}-*.json -->\n" + "\n".join(rows) + "\n<!-- END GENERATED -->"
    text = open(DOC).read() if os.path.isfile(DOC) else "# Launchers (store tier)\n\n<!-- GENERATED -->\n<!-- END GENERATED -->\n"
    text = re.sub(r"<!-- GENERATED.*?<!-- END GENERATED -->", lambda _: gen, text, flags=re.S)
    open(DOC, "w").write(text)
    print("\n".join(rows))
    return 0


def _png(w, h, px):
    raw = b"".join(b"\x00" + b"".join(bytes(px(x, y)) for x in range(w)) for y in range(h))

    def chunk(t, b):
        return struct.pack(">I", len(b)) + t + b + struct.pack(">I", zlib.crc32(t + b) & 0xffffffff)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + \
        chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


def cmd_selftest(_argv):
    fails = 0

    def check(c, what):
        nonlocal fails
        print(("ok   " if c else "FAIL ") + what)
        fails += 0 if c else 1
    # desktop variants (real Mac windows) are refused without --allow-desktop; the default variants run headless
    check(desktop_units(suite(), None) == [], "default variants are all headless")
    desk = desktop_units(suite(), "gpu-desktop")
    check(desk and all(u.endswith(":gpu-desktop") for u in desk), f"--variants gpu-desktop is a desktop unit ({desk})")
    import contextlib
    import io
    with contextlib.redirect_stderr(io.StringIO()) as e:
        rc = cmd_run(["--variants", "gpu-desktop"])
    check(rc == 2 and "refusing" in e.getvalue(), "run --variants gpu-desktop without --allow-desktop: refused (2)")
    W, H = 320, 200
    black = png_rgb(_png(W, H, lambda x, y: (0, 0, 0)))
    fw, fh = 800, 500
    px = bytearray()
    for y in range(fh):
        for x in range(fw):
            edge = y < 60 or y > fh - 40
            v = ((x * 7 + y * 3) % 200) if edge else 0
            px += bytes((v, (v * 3) % 256, 90 if edge else 0))
    c = classify(fw, fh, bytes(px))
    check(c["kind"] == "content_black", f"chrome around a black middle is content_black ({c['kind']})")
    with tempfile.TemporaryDirectory() as td:
        os.makedirs(os.path.join(td, "c", "logs"))
        os.symlink(os.path.dirname(td), os.path.join(td, "c", "out"))
        check(inside(os.path.join(td, "c"), os.path.join(td, "c", "logs", "x.log"))
              and not inside(os.path.join(td, "c"), os.path.join(td, "c", "out", "x.log"))
              and not inside(os.path.join(td, "c"), os.path.join(td, "c", "..", "x")), "env paths: symlinks and .. stay inside")
    # redaction: synthetic identifiers only
    sid = "7656119" + "8000000001"
    rec = {"app_logs": {"x.log": {"gpu_lines": [
        f"[1:2:1103/1.0:WARNING:crash_reporting.cc(271)] Failed to set crash key: UserID with value: {sid}",
        "steamid=12345678 [U:1:40000001] STEAM_0:1:20000000 C:\\Steam\\userdata\\40000001\\config",
        "mail test.user@example.org Cookie: steamLoginSecure=abc123def; Authorization: Bearer abcdefghijkl",
        "access_token=QWERTYUIOP1234 password: hunter22 eyJhbGciOiJIUzI1.eyJzdWIiOiIxMjM0.c2lnbmF0dXJlXzEy",
        "Welcome back, ZzTestPersona! (zztestlogin) id%22" + sid + "%22 id\\u0022" + sid]}},
        "sha256": "ab" * 32, "verdict": "renders", "count": 3}
    out = json.dumps(redact(rec, {"ZzTestPersona", "zztestlogin"}))
    check(not any(t in out for t in (sid, "12345678", "40000001", "20000000", "test.user@", "abc123def",
                                     "abcdefghijkl", "QWERTYUIOP", "hunter22", "eyJhbG", "ZzTestPersona",
                                     "zztestlogin")),
          "redact: SteamID64, steamid=, [U:1:N], STEAM_, userdata id, email, cookie, bearer, tokens, names")
    check('"' + "ab" * 32 + '"' in out and '"renders"' in out and '"count": 3' in out,
          "redact keeps sha256 values, verdicts and numbers")
    keyed = json.dumps(redact({"app_logs": {"Steam/userdata/40000001/ZzTestPersona/x.log": {"bytes": 1}}},
                              {"ZzTestPersona"}))
    check("40000001" not in keyed and "ZzTestPersona" not in keyed and "<accountid>" in keyed,
          "redact: dict keys (app_logs paths) too")
    check("40000001" not in redact('{"accountid": "40000001", "steam_id" : 12345678}') and "12345678" not in
          redact('{"accountid": "40000001", "steam_id" : 12345678}'), 'redact: "accountid": "N" (quoted JSON)')
    check(redact("u=%5BU%3A1%3A40000001%5D x") == "u=<steam-account> x", "redact: URL-encoded [U:1:N]")
    enc = redact("p=Zz%20Test%20Persona q=Zz+Test+Persona r=Zz Test Persona", {"Zz Test Persona"})
    check("Zz" not in enc and enc.count("<account>") == 3, "redact: percent-encoded and +-joined names")
    t0 = time.monotonic()
    redact("a" * 6000 + "@" + "b." * 2000)
    check(time.monotonic() - t0 < 0.5, "redact: email pattern stays linear on a long hostile line")
    with tempfile.TemporaryDirectory() as td:
        real = os.path.join(td, "real.log")
        with open(real, "w") as f:
            f.write("secret line\n")
        os.symlink(real, os.path.join(td, "link.log"))
        os.mkfifo(os.path.join(td, "fifo.log"))
        check(tail_lines(real) == ["secret line"] and tail_lines(os.path.join(td, "link.log")) == []
              and tail_lines(os.path.join(td, "fifo.log")) == [], "tail_lines: no symlink follow, no FIFO block")
    with tempfile.TemporaryDirectory() as td:
        cfg = os.path.join(td, "c", "Program Files (x86)", "Steam", "config")
        os.makedirs(cfg)
        with open(os.path.join(cfg, "loginusers.vdf"), "w") as f:
            f.write('"users"\n{\n "1"\n {\n  "AccountName"  "zzacct"\n  "PersonaName"  "Zz Persona"\n }\n}\n')
        saved = set(SECRETS)
        note_accounts(os.path.join(td, "c"))
        got = redact("zzacct and zz persona")
        SECRETS.clear()
        SECRETS.update(saved)
        check(got == "<account> and <account>", "note_accounts reads loginusers.vdf names")
    # EULA modal confirmation: the suite's probes on a synthetic modal; anything else is never clicked
    eu = next(L for L in suite() if L["id"] == "steam")["variants"]["game"]["game"]["eula"]
    def modal(x, y):
        for px_, py_, rgb, _ in eu["accept_probes"]:
            if abs(x - px_) <= 2 and abs(y - py_) <= 2:
                return tuple(rgb)
        return (10, 10, 10)
    m = png_rgb(_png(1280, 800, modal))
    check(eula_state(m, eu) == "accept", "EULA: the modal with its Accept button is confirmed")
    check(eula_state(png_rgb(_png(1280, 800, lambda x, y: (10, 10, 10))), eu) is None
          and eula_state(png_rgb(_png(1000, 700, lambda x, y: modal(x, y))), eu) is None,
          "EULA: a black client or another client size is never clicked")
    with tempfile.TemporaryDirectory() as td:
        lg = os.path.join(td, "c", *STEAM_CONSOLE.split("/"))
        os.makedirs(os.path.dirname(lg))
        with open(lg, "w") as f:
            f.write("[x] LaunchApp waiting for user response to ShowEula\n")
        w1 = steam_waits_eula(os.path.join(td, "c"))
        with open(lg, "a") as f:
            f.write("[x] LaunchApp: game process started\n")
        check(w1 and not steam_waits_eula(os.path.join(td, "c")) and not steam_waits_eula(td),
              "EULA: console_log's last LaunchApp line decides")
    check(black is not None and classify(*black)["kind"] == "black", "black surface is black")
    white = png_rgb(_png(W, H, lambda x, y: (255, 255, 255)))
    check(classify(*white)["kind"] == "white", "white surface is white")
    grey = png_rgb(_png(W, H, lambda x, y: (128, 128, 130)))
    check(classify(*grey)["kind"] == "blank", "grey surface is blank")
    # Epic-like dark UI: #121212 with a lighter sidebar, text-like stripes and a blue button
    def dark(x, y):
        if x < 60:
            return (32, 32, 32) if (y // 4) % 5 else (200, 200, 200)
        if 100 < x < 180 and 150 < y < 170:
            return (0, 116, 228)
        if y % 12 < 2 and 70 < x < 300 and (x // 3) % 2:
            return (230, 230, 230)
        return (18, 18, 18)
    check(classify(*png_rgb(_png(W, H, dark)))["kind"] == "rendered", "dark launcher UI is rendered, not black")
    # a black window with a tiny spinner stays black (CEF's black GPU-process window)
    spin = png_rgb(_png(W, H, lambda x, y: (255, 255, 255) if 150 < x < 154 and 95 < y < 99 else (0, 0, 0)))
    check(classify(*spin)["kind"] == "black", "black window with a spinner is black")
    grad = png_rgb(_png(W, H, lambda x, y: (x * 255 // W, y * 255 // H, 90)))
    check(classify(*grad)["kind"] == "rendered", "gradient is rendered")
    # every PNG filter type decodes like filter 0
    def filtered(ftype):
        w, h = 7, 5
        rows = [bytes(((x * 37 + y * 11 + c * 5) & 255) for x in range(w) for c in range(3)) for y in range(h)]
        enc, prev = b"", bytes(w * 3)
        for row in rows:
            out = bytearray()
            for i in range(len(row)):
                a = row[i - 3] if i >= 3 else 0
                b = prev[i]
                c = prev[i - 3] if i >= 3 else 0
                pred = {0: 0, 1: a, 2: b, 3: (a + b) >> 1}.get(ftype)
                if ftype == 4:
                    p = a + b - c
                    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                    pred = a if pa <= pb and pa <= pc else b if pb <= pc else c
                out.append((row[i] - pred) & 255)
            enc += bytes([ftype]) + bytes(out)
            prev = row

        def chunk(t, b):
            return struct.pack(">I", len(b)) + t + b + struct.pack(">I", zlib.crc32(t + b) & 0xffffffff)
        png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + \
            chunk(b"IDAT", zlib.compress(enc)) + chunk(b"IEND", b"")
        return png_rgb(png) == (w, h, b"".join(rows))
    check(all(filtered(f) for f in range(5)), "PNG filters 0-4 decode")
    check(png_rgb(b"not a png") is None, "garbage is not a PNG")
    check(png_rgb(_png(W, H, lambda x, y: (0, 0, 0))[:60]) is None, "truncated PNG refused")
    with tempfile.TemporaryDirectory() as td:
        path = os.path.join(td, "r.json")
        a = {"x:default": {"verdict": "renders", "updated": "2026-11-05T10:00:00"}}
        b = {"x:default": {"verdict": "blank", "updated": "2026-11-05T09:00:00"},
             "y:default": {"verdict": "renders", "updated": "2026-11-05T11:00:00"}}
        write_results(path, {}, a)
        write_results(path, {}, b)
        with open(path) as f:
            got = json.load(f)["results"]
        check(got["x:default"]["verdict"] == "renders" and "y:default" in got,
              "two runs' results merge (newer unit kept, none lost)")
    print("selftest:", "PASS" if not fails else f"{fails} FAILED")
    return 1 if fails else 0


def main(argv):
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 0
    cmd = {"run": cmd_run, "report": cmd_report, "selftest": cmd_selftest}.get(argv[0])
    if not cmd:
        print(__doc__)
        return 2
    return cmd(argv[1:])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
