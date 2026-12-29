#!/usr/bin/env python3 -I
"""Gaming scoreboard: 5 games, vmmate vs CrossOver 26.3, FPS / 1% low frame time / CPU / RAM.

Measurement only (docs/designs/vmmate-product.md, approach 5 and gate G2): no game-only
features. Games are the manifest entries with a `scoreboard` block (tests/compat/apps.json):
Endless Sky, Luanti, SuperTux (OpenGL), Brogue CE (SDL2 renderer -> Direct3D 9) and Woof!
with Freedoom (SDL3 renderer -> Direct3D 11). Every download is pinned to the publisher's
sha256 and runs only in the sandbox (scripts/compat.py does the fetching and installing).

Per run, game and engine: a fresh environment (vmmate: base win64-v2-full-strip2 on
VMMATE_WINE_APP; CrossOver, research reference only: a throwaway clone of the "vmmbase"
bottle, never one of the user's own bottles), the game installed as the compat suite does, launched, main
window, `scene_s` seconds to reach the steady scene (menu or attract mode, no input), then
one measurement window (default 20 s) during which, at the same time:

  frames   vmmate (headless display): the window's winemagic frame file. Its header holds a
           seqlock word that every publish (each GL SwapBuffers / D3D Present that reaches
           the window) moves by 2; a sampler maps the file read-only and polls the word every
           ~0.5 ms, timestamps each new value and hashes every 8th pixel row of the frame.
           CrossOver (and vmmate with --vmmate-display desktop): real macOS windows, so
           ScreenCaptureKit (scripts/sckframes.swift) on that one window: one sample per
           window-server update, with its display time and a hash of every 4th row of its interior. The game
           is brought to the front first (macOS throttles covered windows; --no-activate).
  cpu, ram `status` usage over every process of the environment (app, Wine services,
           wineserver, launcher helpers): CPU % of one core over the window, and the summed
           phys_footprint (Activity Monitor's "Memory") at its end.

Metrics (per measurement): fps = frames whose pixels changed / window length (the primary
FPS: it means the same thing for both methods); updates_fps = all publishes (vmmate) or
window-server updates (CrossOver), changed or not; frame_p99_ms = the 99th percentile of
the intervals between changed frames ("1% low frame time"); low1_fps = 1000 / the mean of
the slowest 1% of intervals; fps_cv = variation of the per-second FPS (a steady scene is
< 0.1).

Runs are interleaved (game by game, engine order alternating per run). CrossOver results
are cached per CrossOver version in docs/compat/scoreboard-crossover-<version>.json and
re-measured only when that version has fewer valid runs than asked (a quiet run never
reuses noisy cached runs) or with --refresh-crossover (cadence: design R3-15).

G2 (gate): on at least 3 of 5 games, including at least one Direct3D title, vmmate beats
CrossOver on FPS or 1% low frame time (by more than TOL; frame time only at an FPS no
lower than CrossOver's) at equal or lower CPU and RAM
(within TOL), medians over >= 3 runs each, on a quiet machine. Noisy or short runs get a
provisional verdict only.

Quiet machine: the 1-minute load, busy processes and foreign Wine processes are checked
(scripts/bench.py thresholds) before the scoreboard and before every measurement. A busy
machine is refused unless --allow-noisy, which runs and labels the results noisy.

Usage:
  scripts/scoreboard.py [--runs N] [--games id,id] [--engines vmmate,crossover]
                        [--window S] [--allow-noisy] [--max-load X] [--label NAME]
                        [--refresh-crossover] [--vmmate-display headless|desktop] [--no-activate]
                        [--allow-desktop]   (needed for the crossover engine, the default, and for
                                             --vmmate-display desktop: real Mac windows)
  scripts/scoreboard.py ... --perfmode off|spatial|temporal|interp   # VMMate's performance mode (default off)
  scripts/scoreboard.py check          # only print whether the machine is quiet
  scripts/scoreboard.py rescore FILE   # re-judge a saved scoreboard JSON, rewrite its report
Output: docs/compat/scoreboard-<date>[-label].md and .json (raw: ~/.vmmate/compat/scoreboard/).

Performance modes (docs/designs/perfmode.md): every vmmate launch gets VMMATE_PERFMODE explicitly ("0" unless
--perfmode asks), every row carries "perfmode" (CrossOver rows are always perfmode=off), and FPS here is frames whose
pixels changed, so in interp it counts generated frames (displayed FPS, not rendered). A vmmate row in a mode is
never judged against CrossOver (G2 is native FPS): the verdict is mode-mismatch, and the report names the mode.
"""
import hashlib
import json
import os
import plistlib
import re
import stat
import statistics
import struct
import subprocess
import sys
import threading
import time
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench  # noqa: E402
import compat  # noqa: E402
import guestio  # noqa: E402
import perfmode  # noqa: E402

ENGINES = {"vmmate": "openwine", "crossover": "crossover"}
TRIM_S = 1.0  # seconds dropped at the start of every measurement window (see frame_stats)
TOL = 0.02  # "beats" means better by more than 2 %; "equal" CPU/RAM means within 2 %
G2_RUNS = 3
METHOD_VERSION = 2  # bump when a metric's definition changes (invalidates the CrossOver cache)
# 2: sckframes hashes the window's interior only; its edge rows changed at every window-server
#    update and counted as frames (CrossOver Brogue 30-60 "FPS" for 20 real)
SCK_SRC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "sckframes.swift")
FRAME_HEADER = 128
ERROR_WINDOW = re.compile(r"\berror\b|program error|wine debugger|has stopped|crash", re.I)
# Failure stages that mean the game does not run on that engine (as opposed to a failed
# measurement, which is never counted for or against an engine).
GAME_FAIL_STAGES = {"launch", "window", "scene", "stability", "error_dialog"}
METRICS = ["fps", "updates_fps", "frame_p99_ms", "low1_fps", "fps_cv", "cpu_pct", "ram_mb"]


def crossover_version():
    app = os.environ.get("VMMATE_CROSSOVER_APP", "/Applications/CrossOver.app")
    try:
        with open(os.path.join(app, "Contents/Info.plist"), "rb") as f:
            return plistlib.load(f).get("CFBundleShortVersionString", "unknown")
    except OSError:
        return "unknown"


# ---------- frame sources ----------

class FrameReader:
    """A frame file read with pread on one descriptor, never mapped: the guest may truncate or
    replace the file at any time, and a mapping read past its end is a SIGBUS for the whole
    script; a short read here is a torn sample."""

    def __init__(self, fd):
        self.fd = fd

    def read(self, off, n):
        b = os.pread(self.fd, n, off)
        return b if len(b) == n else None

    def header(self):
        """(width, height, stride), or None when the file is too short."""
        b = self.read(0, 20)
        if b is None or b[:4] != b"VMMF":
            return None
        return struct.unpack_from("<III", b, 8)

    def seq(self):
        b = self.read(24, 8)
        return None if b is None else struct.unpack("<Q", b)[0]

    def close(self):
        os.close(self.fd)


class FrameFileSampler(threading.Thread):
    """Polls a winemagic frame file's seqlock word; see the module doc."""

    def __init__(self, path, seconds, guest=None):
        """`path`: a host path, or with `guest` (the environment's frames folder, guest-writable) a
        file name there, opened without following links or blocking on a FIFO (scripts/guestio.py)."""
        super().__init__(daemon=True)
        self.path, self.seconds, self.guest = path, seconds, guest
        self.events = []  # (t, changed)
        self.publishes = 0
        self.error = None
        self.t0 = self.t1 = None

    def _ino(self):
        if self.guest is None:
            return os.stat(self.path).st_ino
        st = self.guest.lstat(self.path)
        if st is None:
            raise OSError(f"{self.path}: gone")
        return st.st_ino

    def _map(self):
        if self.guest is None:
            fd = os.open(self.path, os.O_RDONLY)
        else:
            got = self.guest.open_regular(self.path)
            if got is None:
                raise RuntimeError(f"{self.path}: not a regular frame file in the environment")
            fd = got[0]
        r = FrameReader(fd)
        ino = os.fstat(fd).st_ino
        if r.header() is None:
            r.close()
            raise RuntimeError("not a vmmate frame file")
        return r, ino

    def run(self):
        try:
            mm, ino = self._map()
            w, h, stride = mm.header()
            last, last_hash = None, None
            self.t0 = time.perf_counter()
            end, next_check = self.t0 + self.seconds, self.t0 + 1
            while (now := time.perf_counter()) < end:
                seq = mm.seq()
                if seq is not None and seq != last and not seq & 1:
                    crc = 0
                    short = False
                    for y in range(0, h, 8):
                        row = mm.read(FRAME_HEADER + y * stride, w * 4)
                        if row is None:
                            short = True  # truncated meanwhile: a torn sample
                            break
                        crc = zlib.crc32(row, crc)
                    if not short and mm.seq() == seq:  # not torn
                        if last is not None:
                            self.publishes += (seq - last) // 2
                            self.events.append((now, crc != last_hash))
                        last, last_hash = seq, crc
                if now >= next_check:  # the file is replaced when the window is resized
                    next_check = now + 1
                    try:
                        if self._ino() != ino:
                            mm.close()
                            mm, ino = self._map()
                            w, h, stride = mm.header()
                            last = None
                    except OSError:
                        pass
                time.sleep(0.0005)
            self.t1 = time.perf_counter()
            mm.close()
        except Exception as e:  # noqa: BLE001 - recorded as data
            self.error = repr(e)[:300]

    def result(self):
        if self.error:
            return {"frame_error": self.error}
        return {"method": "frame-file", "t0": self.t0, "window_s": round(self.t1 - self.t0, 3), "updates": self.publishes,
                "times": [t for t, _ in self.events], "changed": [c for _, c in self.events]}


def sck_binary():
    """Build scripts/sckframes.swift once per source version into the vmmate cache."""
    src = open(SCK_SRC, "rb").read()
    out = os.path.join(compat.CACHE, "tools", "sckframes-" + hashlib.sha256(src).hexdigest()[:12])
    if not os.path.isfile(out):
        os.makedirs(os.path.dirname(out), exist_ok=True)
        subprocess.run(["swiftc", "-O", SCK_SRC, "-o", out + ".tmp"], check=True, capture_output=True)
        os.replace(out + ".tmp", out)
    return out


class SckSampler:
    """sckframes on the game's macOS window. With `activate` the game is brought to the
    front first (1 s before capture starts): macOS throttles a covered window's app to a
    few frames per second (measured: CrossOver Woof 2-4 updates/s behind other windows,
    60/s in front), and a player's game is in front."""

    def __init__(self, title_re, pids, seconds, activate):
        # Wake the display if it slept (a sleeping display composites nothing; measured:
        # 4000+ idle samples and no frame); scoreboard() keeps it awake from then on.
        subprocess.run(["caffeinate", "-u", "-t", "2"], check=False)
        self.args = [sck_binary(), "--title", title_re, "--seconds", str(seconds)] + (["--activate"] if activate else [])
        self.pid_args = [a for p in pids for a in ("--pid", str(p))]
        self.p = subprocess.Popen(self.args + self.pid_args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.seconds = seconds
        if activate:
            time.sleep(1.2)  # capture starts after the activation pause; align the usage window

    def join(self):
        out, err = self.p.communicate(timeout=self.seconds + 60)
        try:
            d = json.loads(out.strip().splitlines()[-1])
        except (ValueError, IndexError):
            return {"frame_error": f"sckframes: {(out + err)[-300:]}"}
        if d.get("error"):
            return {"frame_error": "sckframes: " + d["error"]}
        fr = d["frames"]
        if len(fr) < 2 and d.get("idle"):
            # Nothing composited: the display was asleep, the screen locked or the window hidden.
            return {"frame_error": f"window server showed no new frame ({d.get('idle')} idle samples):"
                                   " display asleep, screen locked or window hidden"}
        return {"method": "screencapturekit", "t0": d["t0"], "window_s": round(d["t1"] - d["t0"], 3), "updates": max(0, len(fr) - 1),
                "times": [t for t, _ in fr[1:]], "changed": [bool(c) for _, c in fr[1:]],
                "sck_window": d.get("window"), "sck_idle": d.get("idle"), "sck_activated": d.get("activated"),
                "sck_front": d.get("front_fraction"), "sck_front_trace": d.get("front_trace")}


def frame_stats(fr):
    """fps, updates_fps, frame_p99_ms, low1_fps, fps_cv from a sampler's result."""
    if "frame_error" in fr:
        return fr
    # The first second is dropped for both methods: a new ScreenCaptureKit stream delivers a
    # burst of ~60 updates in its first second whatever the window does (seen on a static
    # editor window too), and activation makes the game redraw.
    start = fr["t0"] + TRIM_S
    secs = fr["window_s"] - TRIM_S
    keep = [(t, c) for t, c in zip(fr["times"], fr["changed"]) if t >= start]
    ts = [t for t, c in keep if c]
    out = {"method": fr["method"], "measure_s": round(secs, 3), "updates_fps": round(len(keep) / secs, 2),
           "changed_frames": len(ts), "fps": round(len(ts) / secs, 2), "updates_total": fr["updates"]}
    for k in ("sck_window", "sck_idle", "sck_activated", "sck_front", "sck_front_trace"):
        if k in fr:
            out[k] = fr[k]
    iv = sorted((b - a) * 1000 for a, b in zip(ts, ts[1:]))
    if iv:
        out["frame_mean_ms"] = round(statistics.mean(iv), 2)
        out["frame_p99_ms"] = round(iv[min(len(iv) - 1, int(len(iv) * 0.99))], 2)
        worst = iv[-max(1, len(iv) // 100):]
        out["low1_fps"] = round(1000 / statistics.mean(worst), 2)
        out["frame_max_ms"] = round(iv[-1], 2)
    if ts:
        per = [0] * max(1, int(secs))
        for t in ts:
            i = int(t - start)
            if 0 <= i < len(per):
                per[i] += 1
        m = statistics.mean(per)
        out["fps_per_s"] = per
        out["fps_cv"] = round(statistics.pstdev(per) / m, 3) if m else None
    return out


# ---------- one measurement (a compat.run_app `gui`) ----------

def find_window(s, eid, pat):
    ok, w, _ = s.call("windows", env=eid)
    cand = [x for x in (w.get("windows", []) if ok else []) if x.get("title") and pat.search(x["title"])
            and x.get("visible", True)]
    if not cand:
        return None
    return max(cand, key=lambda x: (x["rect"][2] - x["rect"][0]) * (x["rect"][3] - x["rect"][1]) if x.get("rect") else 0)


def alive(s, eid):
    ok, st, _ = s.call("status", env=eid)
    live = (st.get("status") or [{}])[0]
    return live.get("live_run") is not None and live.get("state") not in ("exited", "quiesced"), live


def frames_dir(eid, env_dir, home=None, environ=None):
    """The environment's frames folder (a GuestDir) by the controller's rule (runtime.rs frames_path, XVF1):
    `<home>/frames/<id>` for an environment on a data root (its record names one) or with VMMATE_FRAMES_HOME=1,
    else `<env dir>/frames`. The id is checked before it is joined to a path."""
    environ = os.environ if environ is None else environ
    if home is None:
        home = environ.get("VMMATE_HOME") or compat.HOME
    switch = environ.get("VMMATE_FRAMES_HOME") == "1"
    if re.fullmatch(r"[0-9a-f]{16}", eid or ""):
        try:
            with open(os.path.join(home, "envs", eid + ".json"), "rb") as f:
                rec = json.loads(f.read(1 << 20))
        except (OSError, ValueError):
            rec = {}
        if switch or (isinstance(rec, dict) and rec.get("data_root")):
            return guestio.GuestDir(os.path.realpath(home), ("frames", eid))
    return guestio.GuestDir(os.path.realpath(env_dir), ("frames",))


def frame_name(fdir, hwnd):
    """The window's frame file in the environment's frames folder (a GuestDir), else its largest
    regular .frame file (links and FIFOs the guest planted are never candidates)."""
    name = f"{hwnd:x}.frame"
    if fdir.is_file(name):
        return name
    sizes = {f: fdir.lstat(f) for f in fdir.listdir() if f.endswith(".frame")}
    frames = [f for f, st in sizes.items() if st is not None and stat.S_ISREG(st.st_mode)]
    return max(frames, key=lambda f: sizes[f].st_size) if frames else name


def selftest():
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        env = os.path.join(tmp, "env")
        os.makedirs(os.path.join(env, "frames"))
        fdir = guestio.GuestDir(env, ("frames",))
        host = os.path.join(tmp, "host")
        open(host, "wb").write(b"VMMF" + b"\0" * 4096)
        os.symlink(host, os.path.join(env, "frames", "1a.frame"))
        os.mkfifo(os.path.join(env, "frames", "2b.frame"))
        open(os.path.join(env, "frames", "3c.frame"), "wb").write(b"VMMF" + b"\0" * 64)
        assert frame_name(fdir, 0x1a) == "3c.frame", "a linked frame file is not picked"
        for bad in ("1a.frame", "2b.frame"):
            try:
                FrameFileSampler(bad, 0.1, fdir)._map()
                raise AssertionError(f"{bad} (a link or a FIFO) was mapped")
            except RuntimeError:
                pass
        mm, _ = FrameFileSampler("3c.frame", 0.1, fdir)._map()
        # truncated under the reader: short reads, never a crash
        os.truncate(os.path.join(env, "frames", "3c.frame"), 10)
        assert mm.seq() is None and mm.header() is None
        mm.close()
        open(os.path.join(env, "frames", "3c.frame"), "wb").write(b"VMMF" + b"\0" * 64)
        os.rename(os.path.join(env, "frames"), os.path.join(env, "frames.old"))
        os.makedirs(os.path.join(tmp, "hostframes"))
        os.rename(host, os.path.join(tmp, "hostframes", "3c.frame"))
        os.symlink(os.path.join(tmp, "hostframes"), os.path.join(env, "frames"))
        try:
            FrameFileSampler("3c.frame", 0.1, fdir)._map()
            raise AssertionError("a frame file in a linked frames folder was mapped")
        except RuntimeError:
            pass
        # where the frames are (XVF1): home-side for a data-root env or with the switch, else the env's own
        home = os.path.join(tmp, "home")
        os.makedirs(os.path.join(home, "envs"))
        dr, internal = "0123456789abcdef", "fedcba9876543210"
        open(os.path.join(home, "envs", dr + ".json"), "w").write('{"id": "%s", "data_root": "x9"}' % dr)
        open(os.path.join(home, "envs", internal + ".json"), "w").write('{"id": "%s"}' % internal)
        rh = os.path.realpath(home)
        assert frames_dir(dr, env, home, {}).path == os.path.join(rh, "frames", dr)
        assert frames_dir(internal, env, home, {}).path == os.path.join(os.path.realpath(env), "frames")
        assert frames_dir(internal, env, home, {"VMMATE_FRAMES_HOME": "1"}).path == os.path.join(rh, "frames", internal)
        assert frames_dir("../../etc", env, home, {"VMMATE_FRAMES_HOME": "1"}).path == os.path.join(os.path.realpath(env), "frames")
    selftest_perfmode()
    # real Mac windows (the crossover engine, VMMate on the desktop display) are refused without --allow-desktop
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    saved = dict(os.environ)
    try:
        for argv in (["--engines", "vmmate", "--vmmate-display", "desktop"], ["--engines", "vmmate,crossover"]):
            try:
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    main(argv)
                raise AssertionError(f"scoreboard {argv} was not refused")
            except SystemExit as x:
                assert x.code == 2 and "refusing" in err.getvalue(), (argv, x.code, err.getvalue())
    finally:
        os.environ.clear()
        os.environ.update(saved)
    print("scoreboard selftest ok")
    return 0


def selftest_perfmode():
    """Labels (scripts/perfmode.py): the row's mode, mode-mismatch against CrossOver, no G2 from a mode."""
    perfmode.selftest()
    sp = "perfmode=spatial scale=67"
    ok = lambda f, pm=perfmode.OFF: {"verdict": "works", "fps": f, "perfmode": pm, "method": "m", "frame_p99_ms": 10,  # noqa: E731
                                     "cpu_pct": 10, "ram_mb": 100}
    g = {"id": "a", "name": "A", "scoreboard": {"api": "D3D9", "scene": "s"}}
    labels = {"vmmate": "vmm", "crossover": "cx"}
    native = summarize([dict(ok(60), game="a", engine="vmmate"), dict(ok(30), game="a", engine="crossover")], [g], labels)[0]
    assert native["vmmate"]["perfmode"] == perfmode.OFF and native["g2"]["win"] is True and "mode_mismatch" not in native["g2"], native
    mode = summarize([dict(ok(90, sp), game="a", engine="vmmate"), dict(ok(30), game="a", engine="crossover")], [g], labels)[0]
    assert mode["vmmate"]["perfmode"] == sp and mode["crossover"]["perfmode"] == perfmode.OFF, mode
    assert mode["g2"]["win"] is False and mode["g2"]["mode_mismatch"] and mode["g2"]["why"].startswith("mode-mismatch"), mode["g2"]
    v = g2_verdict([mode] * 5, False)
    assert v["state"].startswith("MODE-MISMATCH (" + sp) and v["wins"] == [] and v["would_pass"] is False, v
    assert g2_verdict([native] * 5, False)["state"] != "MODE-MISMATCH"
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        old, compat.DOCS = compat.DOCS, d
        try:
            import contextlib
            import io
            with contextlib.redirect_stdout(io.StringIO()) as out:
                write_report({"stamp": "20261108-000000", "label": None, "noisy": False, "runs": 1, "window_s": 20, "seconds": 1,
                              "engines": labels, "machine": "m", "load": {"before": {"load1": 0}, "after": {"load1": 0}, "per_run": []},
                              "summary": [mode], "g2": g2_verdict([mode], False),
                              "raw": [dict(ok(90, sp), game="a", engine="vmmate", run=0), dict(ok(30), game="a", engine="crossover", run=0)]})
            txt = out.getvalue()
        finally:
            compat.DOCS = old
    assert "Performance mode " + sp in txt and "| A [" + sp + "] |" in txt and "| vmmate [" + sp + "] |" in txt, txt
    assert "| crossover |" in txt and "mode-mismatch" in txt, txt


def one_window(s, eid, app, win, env_dir, engine, display, window_s, activate):
    """Frames, CPU and RAM over one measurement window."""
    if engine == "openwine" and display == "headless":
        fdir = frames_dir(eid, env_dir)
        sampler = FrameFileSampler(frame_name(fdir, win["hwnd"]), window_s, fdir)
        sampler.start()
    else:
        _, live = alive(s, eid)
        pids = [p["pid"] for p in ((live.get("usage") or {}).get("top") or []) if p.get("pid")]
        sampler = SckSampler(app["check"]["window"], pids, window_s, activate)
    ok, st, _ = s.call("status", env=eid, interval_ms=int(window_s * 1000))
    live = (st.get("status") or [{}])[0]
    u = live.get("usage") or {}
    if isinstance(sampler, FrameFileSampler):
        sampler.join(window_s + 10)
        fr = sampler.result()
    else:
        fr = sampler.join()
        if "no window matching" in fr.get("frame_error", "") and sampler.pid_args:
            fr["frame_error"] += " (with the environment's pids)"
    r = frame_stats(fr)
    if engine == "openwine":  # the controller's label and rendered / generated / displayed rates, beside the pixel-change FPS
        ok, fsa, _ = s.call("frame_stats", env=eid)
        wins = [w for w in ((fsa.get("windows") or []) if ok else []) if not w.get("stale")]
        pm = perfmode.measured(fsa if ok else None, max(wins, key=lambda w: w.get("presents") or 0) if wins else None)
        if pm:
            r["perfmode_measured"] = pm
    if "interval_cpu_pct" in u:
        r["cpu_pct"] = u["interval_cpu_pct"]
    if "footprint_bytes" in u:
        r["ram_mb"] = round(u["footprint_bytes"] / 1e6)
        r["ram_roles_mb"] = {k: round(v["footprint_bytes"] / 1e6) for k, v in (u.get("roles") or {}).items()}
        r["cpu_roles"] = {k: v.get("interval_cpu_pct") for k, v in (u.get("roles") or {}).items()}
    return r


def measure(engine, window_s, display, activate):
    def gui(s, app, eid, exe, r, outdir):
        sb = app["scoreboard"]
        t0 = time.monotonic()
        ok, out, _ = s.call("launch", env=eid, exe=exe, args=app.get("args", []), ready_ms=1500, display=display,
                            d3d11=os.environ.get("VMMATE_D3D11", app.get("d3d11", "wine")),
                            d3d9=os.environ.get("VMMATE_D3D9", app.get("d3d9", "wine")))
        if not ok:
            err = out.get("error", {})
            r.update(verdict="fails", stage="launch", reason=err.get("kind", "?") + ": " + err.get("message", "")[:300])
            return r
        pat = re.compile(app["check"]["window"], re.I)
        win, running = None, True
        while time.monotonic() < t0 + app.get("ready_s", 30):
            win = find_window(s, eid, pat)
            if win:
                break
            running = alive(s, eid)[0]
            if not running:
                break
            time.sleep(0.25)
        if not win:
            _, lg, _ = s.call("run_log", env=eid, lines=25)
            ok, w, _ = s.call("windows", env=eid)
            seen = [x.get("title") for x in (w.get("windows", []) if ok else []) if x.get("title")][:6]
            r.update(verdict="fails", stage="window", reason=f"no window matching /{pat.pattern}/ in {app.get('ready_s', 30)} s"
                     f" ({'game still running' if running else 'game exited'}; windows seen: {seen})",
                     log_tail=str(lg.get("lines") or lg.get("log") or "")[-1200:] if isinstance(lg, dict) else None)
            return r
        r["window_s"] = round(time.monotonic() - t0, 2)
        # The steady scene: same delay for both engines, no input.
        end = time.monotonic() + sb.get("scene_s", 15)
        while time.monotonic() < end:
            time.sleep(1)
            if not alive(s, eid)[0]:
                r.update(verdict="fails", stage="scene", reason="game exited before the scene")
                return r
        win = find_window(s, eid, pat) or win
        r["window_title"] = win["title"]
        # An error box instead of the game (e.g. "Endless Sky: Error" when its renderer
        # cannot start): the game does not run on this engine; nothing to measure.
        ok, w, _ = s.call("windows", env=eid)
        errs = [x for x in (w.get("windows", []) if ok else []) if ERROR_WINDOW.search(x.get("title") or "")]
        if errs:
            ok, txt, _ = s.call("get_text", env=eid, hwnd=errs[0]["hwnd"])
            text = json.dumps(txt)[:400] if ok else ""
            r.update(verdict="fails", stage="error_dialog", reason=f"{errs[0]['title']!r} {text}")
            return r
        # Frame source, started just before the usage window so both cover the same time.
        # A window-server measurement during which the game lost the front (activation
        # refused by macOS, or another app came forward) is repeated once.
        m = {}
        for attempt in range(2):
            for k in m:
                r.pop(k, None)
            m = one_window(s, eid, app, win, r["env_dir"], engine, display, window_s, activate)
            r.update(m)
            if not (activate and m.get("sck_front") is not None and m["sck_front"] < 0.95):
                break
            r["focus_retries"] = attempt + 1
        still, _ = alive(s, eid)
        ok, shot, raw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=False)
        if ok:
            import base64
            p = os.path.join(outdir, app["id"] + ".png")
            open(p, "wb").write(base64.b64decode(raw["content"][1]["data"]))
            r.update(screenshot=p, client_detail=round(shot.get("detail", 0), 4), shot_source=shot.get("source"))
        s.call("close", env=eid, hwnd=win["hwnd"])
        if not still:
            r.update(verdict="fails", stage="stability", reason="game exited during the measurement")
        elif r.get("fps") is None:
            r.update(verdict="fails", stage="frames", reason=r.get("frame_error", "no frames measured"))
        elif activate and r.get("sck_front") is not None and r["sck_front"] < 0.95:
            # Another app took the front during the window: macOS throttled the game.
            r.update(verdict="fails", stage="focus", reason=f"game in front for only {r['sck_front']:.0%} of the window")
        elif r.get("changed_frames", 0) < 2:
            r.update(verdict="works_with_gaps", reason="scene did not change (no frames to time)")
        else:
            r["verdict"] = "works"
        return r
    return gui


# ---------- CrossOver cache ----------

def cache_path(version):
    return os.path.join(compat.DOCS, f"scoreboard-crossover-{version}.json")


def load_cache(version):
    p = cache_path(version)
    if os.path.isfile(p):
        d = json.load(open(p))
        if d.get("method_version") == METHOD_VERSION:
            return d
    return {"crossover_version": version, "method_version": METHOD_VERSION, "rows": []}


def cached_rows(cache, game, quiet_only):
    return [r for r in cache["rows"] if r["game"] == game and r.get("verdict") in ("works", "works_with_gaps")
            and not (quiet_only and r.get("noisy"))]


# ---------- report ----------

def med(rows, k):
    v = [r[k] for r in rows if isinstance(r.get(k), (int, float))]
    return round(statistics.median(v), 2) if v else None


def summarize(rows, games, labels):
    summary = []
    for g in games:
        ent = {"game": g["id"], "name": g["name"], "api": g["scoreboard"]["api"], "scene": g["scoreboard"]["scene"]}
        for e, lab in labels.items():
            rs = [r for r in rows if r["game"] == g["id"] and r["engine"] == e]
            okr = [r for r in rs if r.get("verdict") in ("works", "works_with_gaps") and r.get("fps") is not None]
            ent[e] = {"label": lab, "perfmode": perfmode.of(rs[0]) if rs else perfmode.OFF, "runs": len(rs), "ok": len(okr), "cached": sum(1 for r in rs if r.get("cached")),
                      "noisy": sum(1 for r in rs if r.get("noisy")), "method": okr[0]["method"] if okr else None,
                      **{k: med(okr, k) for k in METRICS},
                      "fails": [f"{r.get('stage')}: {r.get('reason')}"[:160] for r in rs if r not in okr],
                      "game_fails": sum(1 for r in rs if r not in okr and r.get("stage") in GAME_FAIL_STAGES)}
        m, c = ent.get("vmmate"), ent.get("crossover")
        if m and c:
            ent["g2"] = judge(m, c)
        summary.append(ent)
    return summary


def judge(m, c):
    """Does vmmate beat CrossOver on this game (G2's per-game rule)?"""
    mm = perfmode.compare(m.get("perfmode"), c.get("perfmode"))
    if mm:
        return {"win": False, "why": mm + " (G2 compares native FPS)", "mode_mismatch": True}
    if not m["ok"]:
        return {"win": False, "why": "vmmate has no valid run"}
    if not c["ok"]:
        if c["game_fails"] and c["game_fails"] == c["runs"]:
            return {"win": True, "why": "CrossOver does not run the game (every run failed before the measurement)",
                    "cx_fails": True}
        return {"win": False, "why": "no valid CrossOver measurement (measurement failed, not the game)", "unmeasured": True}
    faster = m["fps"] is not None and c["fps"] is not None and m["fps"] > c["fps"] * (1 + TOL)
    # A lower 1% low frame time counts only at a frame rate no lower than CrossOver's: fewer,
    # evenly spaced frames are not smoother (Brogue's title: 19 FPS vs 30, p99 58 vs 69 ms).
    smoother = (m["frame_p99_ms"] is not None and c["frame_p99_ms"] is not None
                and m["frame_p99_ms"] < c["frame_p99_ms"] * (1 - TOL)
                and m["fps"] is not None and c["fps"] is not None and m["fps"] >= c["fps"] * (1 - TOL))
    cpu_ok = m["cpu_pct"] is not None and c["cpu_pct"] is not None and m["cpu_pct"] <= c["cpu_pct"] * (1 + TOL)
    ram_ok = m["ram_mb"] is not None and c["ram_mb"] is not None and m["ram_mb"] <= c["ram_mb"] * (1 + TOL)
    why = []
    why.append("higher FPS" if faster else "FPS not higher")
    lower_p99 = (m["frame_p99_ms"] is not None and c["frame_p99_ms"] is not None
                 and m["frame_p99_ms"] < c["frame_p99_ms"] * (1 - TOL))
    why.append("lower 1% low frame time" if smoother else
               "lower 1% low frame time but at a lower FPS" if lower_p99 else "1% low frame time not lower")
    why.append("CPU <=" if cpu_ok else "CPU higher")
    why.append("RAM <=" if ram_ok else "RAM higher")
    return {"win": (faster or smoother) and cpu_ok and ram_ok, "faster": faster, "smoother": smoother,
            "cpu_ok": cpu_ok, "ram_ok": ram_ok, "why": ", ".join(why)}


def g2_verdict(summary, noisy):
    judged = [s for s in summary if "g2" in s]
    wins = [s for s in judged if s["g2"]["win"]]
    d3d = [s for s in wins if s["api"].startswith("D3D")]
    enough = all(s["vmmate"]["ok"] >= G2_RUNS and (s["crossover"]["ok"] >= G2_RUNS or s["g2"].get("cx_fails"))
                 for s in judged) and len(judged) >= 5
    passed = len(wins) >= 3 and bool(d3d)
    modes = sorted({s["vmmate"]["perfmode"] for s in judged if not perfmode.is_off(s["vmmate"].get("perfmode"))})
    if modes:  # G2 is native FPS: a performance-mode run is no gate, whatever its numbers
        return {"state": "MODE-MISMATCH (" + ", ".join(modes) + ": not native FPS, not judged against CrossOver)", "would_pass": False,
                "wins": [], "d3d_wins": [], "games": len(judged), "rule": "G2 compares native FPS (perfmode=off on both engines)"}
    if noisy or not enough:
        state = "PROVISIONAL (" + ", ".join(x for x in ("noisy machine" if noisy else "",
                                                        f"fewer than {G2_RUNS} valid runs per game and engine or fewer than 5 games" if not enough else "") if x) + ")"
    else:
        state = "PASS" if passed else "FAIL"
    return {"state": state, "would_pass": passed, "wins": [s["game"] for s in wins], "d3d_wins": [s["game"] for s in d3d],
            "games": len(judged), "rule": "vmmate beats CrossOver on FPS or 1% low frame time (the latter at no lower FPS) at equal or lower CPU and RAM"
            f" on >= 3 of 5 games incl. >= 1 Direct3D title; medians of >= {G2_RUNS} runs each; quiet machine; tolerance {TOL:.0%}"}


def write_report(doc):
    name = f"scoreboard-{doc['stamp'][:8]}" + (f"-{doc['label']}" if doc["label"] else "")
    jpath = os.path.join(compat.DOCS, name + ".json")
    json.dump(doc, open(jpath, "w"), indent=1)
    v = doc["g2"]
    labels = doc["engines"]

    def cell(x, unit=""):
        return "-" if x is None else f"{x}{unit}"

    modes = sorted({s["vmmate"]["perfmode"] for s in doc["summary"] if "vmmate" in s and not perfmode.is_off(s["vmmate"].get("perfmode"))})
    lines = [f"# Gaming scoreboard {doc['stamp']}" + (f" ({doc['label']})" if doc["label"] else "") + "".join(perfmode.tag(x) for x in modes), ""]
    if modes:
        lines += [f"**Performance mode {', '.join(modes)}: VMMate's rows are not native FPS (rendered below the screen's size and "
                  "upscaled; in interp the changed-frames FPS counts generated frames, i.e. displayed FPS). They are never compared "
                  "with CrossOver (perfmode=off).**", ""]
    if doc["noisy"]:
        lines += ["**NOISY: the machine was busy (other agents, builds or Wine environments running); FPS, frame times and"
                  " CPU are not a fair measurement. Re-run on a quiet machine before drawing conclusions.**", ""]
    lines += [f"**G2: {v['state']}.** Wins: {', '.join(v['wins']) or 'none'} ({len(v['wins'])} of {v['games']});"
              f" Direct3D wins: {', '.join(v['d3d_wins']) or 'none'}. Rule: {v['rule']}.", "",
              f"Generated by `scripts/scoreboard.py`: {doc['runs']} run(s) per game and engine, interleaved, {doc['window_s']} s"
              f" measurement window after `scene_s` in the steady scene, {doc['seconds']} s total. Machine: {doc['machine']}.",
              "Engines: " + ", ".join(f"{k} = `{lab}`" for k, lab in labels.items()) + ". CrossOver is a comparison-only"
              " reference (throwaway clones of the `vmmbase` bottle)." + (f" CrossOver rows from the cache: {doc['crossover_cached']}."
                                                                          if doc.get("crossover_cached") else ""),
              f"Load: 1-min {doc['load']['before']['load1']} at start, {doc['load']['after']['load1']} at the end;"
              f" per measurement min/median/max {doc['load']['per_run']}.", "",
              "Cells: vmmate / CrossOver, medians over valid runs. FPS = frames whose pixels changed per second;"
              " updates = all presents (vmmate frame file) or window-server updates (CrossOver); 1% low = 99th percentile"
              " frame time; CPU = % of one core, every process of the environment; RAM = summed phys_footprint."
              " Method: see the notes at the top of `scripts/scoreboard.py`.", "",
              "| Game | API | scene | ok | FPS | updates/s | 1% low ms | 1% low FPS | CPU % | RAM MB | vmmate wins? |",
              "|---|---|---|---|---|---|---|---|---|---|---|"]
    for s in doc["summary"]:
        m, c = s.get("vmmate", {}), s.get("crossover", {})

        def pair(k):
            return f"{cell(m.get(k))} / {cell(c.get(k))}"
        g2 = s.get("g2", {})
        lines.append(f"| {s['name']}{perfmode.tag(m.get('perfmode'))} | {s['api']} | {s['scene']} | {m.get('ok', 0)}/{m.get('runs', 0)} / {c.get('ok', 0)}/{c.get('runs', 0)}"
                     f" | {pair('fps')} | {pair('updates_fps')} | {pair('frame_p99_ms')} | {pair('low1_fps')} | {pair('cpu_pct')}"
                     f" | {pair('ram_mb')} | {('yes' if g2.get('win') else 'no') + ' (' + g2.get('why', '') + ')' if g2 else '-'} |")
    fails = [(s["name"], e, f) for s in doc["summary"] for e in labels if e in s for f in s[e]["fails"]]
    if fails:
        lines += ["", "Failed measurements:", ""] + [f"- {n} on {e}: {f}" for n, e, f in fails]
    lines += ["", "Per measurement:", "", "| run | game | engine | method | FPS | updates/s | 1% low ms | max ms | fps cv | CPU % | RAM MB | load | noisy | cached |",
              "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in doc["raw"]:
        lines.append(f"| {r.get('run')} | {r['game']} | {r['engine']}{perfmode.tag(perfmode.of(r))} | {r.get('method') or r.get('verdict')} | {cell(r.get('fps'))} |"
                     f" {cell(r.get('updates_fps'))} | {cell(r.get('frame_p99_ms'))} | {cell(r.get('frame_max_ms'))} | {cell(r.get('fps_cv'))} |"
                     f" {cell(r.get('cpu_pct'))} | {cell(r.get('ram_mb'))} | {r.get('load1_before')} | {'yes' if r.get('noisy') else ''} |"
                     f" {'yes' if r.get('cached') else ''} |")
    lines += ["", f"Raw data: `{os.path.basename(jpath)}`.", ""]
    mpath = os.path.join(compat.DOCS, name + ".md")
    open(mpath, "w").write("\n".join(lines))
    print("\n".join(lines))
    print(f"wrote {mpath} and {jpath}")


# ---------- main ----------

def main(argv):
    runs, games, engines, window_s, allow_noisy = G2_RUNS, None, ["vmmate", "crossover"], 20, False
    max_load, label, refresh, display, activate = bench.DEFAULT_MAX_LOAD, None, False, "headless", True
    pm_arg = None
    allow_desktop = False
    it = iter(argv)
    for a in it:
        if a == "--allow-desktop":
            allow_desktop = True
        elif a == "--runs":
            runs = int(next(it))
        elif a == "--games":
            games = next(it).split(",")
        elif a == "--engines":
            engines = next(it).split(",")
        elif a == "--window":
            window_s = float(next(it))
        elif a == "--allow-noisy":
            allow_noisy = True
        elif a == "--max-load":
            max_load = float(next(it))
        elif a == "--label":
            label = next(it)
        elif a == "--refresh-crossover":
            refresh = True
        elif a == "--vmmate-display":
            display = next(it)
        elif a == "--no-activate":
            activate = False
        elif a == "--perfmode":
            pm_arg = next(it)
        else:
            sys.exit(f"unknown argument {a!r}\n{__doc__}")
    try:  # every session's controller gets VMMATE_PERFMODE explicitly ("0" unless asked): a title profile's mode never leaks in
        pm = perfmode.requested(pm_arg)
    except ValueError as ex:
        sys.exit(f"scoreboard: --perfmode: {ex}")
    os.environ.update(pm["env"])
    for e in engines:
        if e not in ENGINES:
            sys.exit(f"unknown engine {e!r} (vmmate, crossover)")
        if ENGINES[e] == "crossover" and not bench.allowed_crossover_bottle(bench.BASES["crossover"]):
            sys.exit(f"refusing to use {bench.BASES['crossover']!r} as a CrossOver base bottle")
    why = compat.desktop_refusal([ENGINES[e] for e in engines], allow_desktop, "scoreboard.py")
    if why:
        print(why + "; --engines vmmate runs headless", file=sys.stderr)
        sys.exit(2)
    if display != "headless" and not allow_desktop:
        # VMMate on the desktop display opens real Mac windows too (compat-v1's --display desktop rule)
        print(f"scoreboard.py: refusing to open windows on the Mac's screen (--vmmate-display {display}); "
              "--allow-desktop runs it anyway (a person at the Mac)", file=sys.stderr)
        sys.exit(2)
    manifest = [a for a in json.load(open(compat.MANIFEST))["apps"] if "scoreboard" in a]
    if games:
        unknown = set(games) - {a["id"] for a in manifest}
        if unknown:
            sys.exit(f"not scoreboard games: {sorted(unknown)}")
        manifest = [a for a in manifest if a["id"] in games]

    st = bench.load_state(max_load)
    bench.print_state(st)
    if not st["quiet"] and not allow_noisy:
        sys.exit("refusing to run the scoreboard on a busy machine (wait, or --allow-noisy to run and label the results)")
    noisy = not st["quiet"]

    cx_version = crossover_version()
    labels = {e: (compat.engine_label("openwine") + ("" if display == "headless" else f"@{display}") if e == "vmmate"
                  else f"crossover-{cx_version}") for e in engines}
    cache = load_cache(cx_version)
    # CrossOver runs come from the cache when it has enough valid ones for this kind of run.
    use_cache = {}
    if "crossover" in engines and not refresh:
        for g in manifest:
            rows = cached_rows(cache, g["id"], quiet_only=not noisy)
            if len(rows) >= runs:
                use_cache[g["id"]] = rows[-runs:]

    if "crossover" in engines or display != "headless":
        # Window-server measurements need the display on: no display sleep until we exit.
        subprocess.Popen(["caffeinate", "-d", "-i", "-w", str(os.getpid())])
    stamp = time.strftime("%Y%m%d-%H%M%S")
    outdir = os.path.join(compat.RESULTS, "scoreboard", stamp)
    os.makedirs(outdir, exist_ok=True)
    sessions = {}
    for e in engines:
        sessions[e] = compat.Session(ENGINES[e], os.path.join(outdir, f"mcp-{e}.err"), allow_desktop=allow_desktop)
        ok, out, _ = sessions[e].call("selftest")
        if not ok:
            sys.exit(f"{e}: selftest failed: {json.dumps(out)[:300]}")
    print(f"scoreboard: {runs} run(s) x {[g['id'] for g in manifest]} x {engines} (CrossOver {cx_version};"
          f" cached for {sorted(use_cache) or 'none'}) -> {outdir}", flush=True)
    rows = []
    t_start = time.monotonic()
    for run in range(runs):
        for g in manifest:
            order = engines if run % 2 == 0 else list(reversed(engines))
            for e in order:
                if e == "crossover" and g["id"] in use_cache:
                    continue
                before = bench.load_state(max_load)
                noisy = noisy or not before["quiet"]
                d = os.path.join(outdir, f"{run}-{g['id']}-{e}")
                os.makedirs(d, exist_ok=True)
                try:
                    r = compat.run_app(sessions[e], g, bench.BASES[ENGINES[e]], d,
                                       gui=measure(ENGINES[e], window_s, display, activate))
                except Exception as ex:  # noqa: BLE001 - recorded as data
                    r = {"verdict": "harness_error", "reason": repr(ex)[:300]}
                    sessions[e].close()
                    sessions[e] = compat.Session(ENGINES[e], os.path.join(outdir, f"mcp-{e}.err"), allow_desktop=allow_desktop)
                r.pop("env_dir", None)
                row = {"run": run, "game": g["id"], "engine": e, "label": labels[e], "stamp": stamp,
                       "load1_before": before["load1"], "noisy": not before["quiet"],
                       "busy_before": [c for _, _, _, c in before["busy"][:5]], **r,
                       "perfmode": pm["label"] if e == "vmmate" else perfmode.OFF}
                row.pop("times", None)
                if e == "vmmate":  # what the controller says it ran, against what was asked
                    perfmode.reconcile(row, row.get("perfmode_measured"))
                    if not perfmode.is_off(pm["label"]) and row.get("fps") is not None and not row.get("perfmode_measured"):
                        row["perfmode_unverified"] = True
                rows.append(row)
                with open(os.path.join(outdir, "runs.jsonl"), "a") as f:
                    f.write(json.dumps(row) + "\n")
                print(f"  run {run} {g['id']:10s} {labels[e]:24s} {row.get('verdict')}: "
                      + " ".join(f"{k}={row[k]}" for k in METRICS if row.get(k) is not None)
                      + (f" ({row.get('stage')}: {str(row.get('reason'))[:120]})" if row.get("verdict") != "works" else "")
                      + f" (load {before['load1']})", flush=True)
    for s in sessions.values():
        s.close()
    after = bench.load_state(max_load)
    noisy = noisy or not after["quiet"]
    # Cache: fresh CrossOver rows replace this game's cached ones (latest first kept).
    fresh_cx = [r for r in rows if r["engine"] == "crossover"]
    if fresh_cx:
        for gid in {r["game"] for r in fresh_cx}:
            cache["rows"] = [r for r in cache["rows"] if r["game"] != gid] + [r for r in fresh_cx if r["game"] == gid]
        cache["updated"] = stamp
        json.dump(cache, open(cache_path(cx_version), "w"), indent=1)
    for gid, cached in use_cache.items():
        rows += [dict(r, cached=True) for r in cached]
        noisy = noisy or any(r.get("noisy") for r in cached)
    summary = summarize(rows, manifest, labels)
    loads = [r["load1_before"] for r in rows if not r.get("cached")]
    doc = {"stamp": stamp, "label": label, "noisy": noisy, "runs": runs, "window_s": window_s,
           "seconds": round(time.monotonic() - t_start), "engines": labels, "crossover_version": cx_version,
           "crossover_cached": sorted(use_cache), "method_version": METHOD_VERSION, "vmmate_display": display,
           "activate": activate,
           "machine": subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
           + f", {os.cpu_count()} CPUs",
           "load": {"before": st, "after": after,
                    "per_run": [min(loads, default=None), statistics.median(loads) if loads else None, max(loads, default=None)]},
           "summary": summary, "g2": g2_verdict(summary, noisy), "raw": rows}
    write_report(doc)


def rescore(path):
    """Re-judge a scoreboard JSON (same raw rows, current rules) and rewrite its report."""
    doc = json.load(open(path))
    games = [a for a in json.load(open(compat.MANIFEST))["apps"] if a["id"] in {s["game"] for s in doc["summary"]}]
    doc["summary"] = summarize(doc["raw"], games, doc["engines"])
    doc["g2"] = g2_verdict(doc["summary"], doc["noisy"])
    write_report(doc)


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    if len(sys.argv) > 2 and sys.argv[1] == "rescore":
        rescore(sys.argv[2])
        sys.exit(0)
    if len(sys.argv) > 1 and sys.argv[1] == "check":
        s = bench.load_state(bench.DEFAULT_MAX_LOAD)
        bench.print_state(s)
        sys.exit(0 if s["quiet"] else 1)
    main(sys.argv[1:])
