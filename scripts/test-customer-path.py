#!/usr/bin/env python3 -I
"""test-customer-path.py: scripts/customer-path.py's whole run against a simulated controller and store (no
engine, no lock, no network): a Steam-like client that self-updates, waits for a sign-in, installs a game
through its install dialog, runs it with an overlay, and stops gracefully. The real vmmate-storestate binary
reads the simulated client's files, so the harness and the Rust readers are tested together.

  scripts/test-customer-path.py      ends "customer-path sim: PASS" or "FAIL"
  scripts/test-customer-path.py --selftest   the storestate path follows CARGO_TARGET_DIR (a stub cargo; no build)
Builds vmmate-storestate (debug) with cargo unless VMMATE_STORESTATE_BIN is set.
"""
import importlib.util
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import types
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
STEAM = "Program Files (x86)/Steam"


def load_cp():
    spec = importlib.util.spec_from_file_location("customer_path", os.path.join(HERE, "customer-path.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def png(w, h, rgb):
    raw = b"".join(b"\0" + bytes(rgb) * w for _ in range(h))

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


class Sim:
    """The controller (Session.call) and the store client in one: windows appear and files change as a
    Steam client's would."""

    def __init__(self, root, person=True, game_bad=False):
        self.root, self.envs, self.n = root, {}, 0
        self.windows, self.person = [], person
        self.calls, self.overlay, self.broken, self.game_bad = [], False, False, game_bad

    def dc(self, eid):
        return os.path.join(self.envs[eid], "drive_c")

    def put(self, eid, rel, text):
        p = os.path.join(self.dc(eid), rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w") as f:
            f.write(text)

    def win(self, title, hwnd):
        return {"title": title, "hwnd": hwnd, "visible": True, "class": "x", "rect": [0, 0, 800, 600]}

    def titles(self):
        return [w["title"] for w in self.windows]

    def rpc(self, method, params):
        return {"result": {"tools": [{"name": "env_create"}]}}

    def cleanup_call(self, tool, timeout=60, **a):
        return self.call(tool, **a)

    def close(self):
        pass

    def call(self, tool, **a):
        self.calls.append((tool, {k: v for k, v in a.items() if k != "path"}))
        eid = a.get("env")
        if tool == "env_create":
            self.n += 1
            e = f"e{self.n}"
            self.envs[e] = os.path.join(self.root, e)
            os.makedirs(os.path.join(self.envs[e], "drive_c"))
            return True, {"env": e, "dir": self.envs[e]}, {}
        if tool == "env_destroy":
            shutil.rmtree(self.envs.pop(eid))
            return True, {}, {}
        if tool == "install":
            return True, {}, {}
        if tool == "launch":
            # the first start: the bootstrapper updates the client, then the sign-in window
            self.put(eid, f"{STEAM}/package/steam_client_win32.manifest", '"win32"\n{\n"version" "1762000000"\n}\n')
            self.windows = [self.win("Sign in to Steam", 2)]
            return True, {}, {}
        if tool == "windows":
            waiting = any(os.path.isfile(os.path.join(d, "WAITING-FOR-SIGN-IN.txt"))
                          for d, _, _ in os.walk(os.path.join(os.path.dirname(self.root), "customer-path")))
            if "Sign in to Steam" in self.titles() and self.person and waiting:
                # the person, asked by the harness's note, signs in
                self.put(eid, f"{STEAM}/config/loginusers.vdf",
                         '"users"\n{\n"76561190000000000"\n{\n"AccountName" "personname"\n"MostRecent" "1"\n'
                         f'"Timestamp" "{2 ** 40}"\n}}\n}}\n')
                self.windows = [self.win("Steam", 3)]
            return True, {"windows": list(self.windows)}, {}
        if tool == "run":
            url = a["args"][0]
            if url == "steam://install/480":
                self.windows.append(self.win("Install - Spacewar", 4))
            elif url == "steam://exit":
                self.windows = []
            return True, {}, {}
        if tool == "key":
            if a["hwnd"] == 4 and a["key"] == "Return":
                self.windows = [w for w in self.windows if w["hwnd"] != 4]
                self.put(eid, f"{STEAM}/steamapps/appmanifest_480.acf",
                         '"AppState"\n{\n"appid" "480"\n"name" "Spacewar"\n"StateFlags" "4"\n"buildid" "3538192"\n'
                         '"SizeOnDisk" "4600000"\n}\n')
            if a["key"] == "shift+tab":
                self.overlay = not self.overlay
            return True, {}, {}
        if tool == "screenshot":
            w = next(x for x in self.windows if x["hwnd"] == a["hwnd"])
            rgb = (40, 40, 40) if w["title"] == "Spacewar" and not self.overlay else (120, 160, 200)
            if self.game_bad and w["title"] == "Spacewar":
                rgb = (0, 0, 0)
            import base64
            return True, {"detail": 0.5}, {"content": [{}, {"data": base64.b64encode(png(64, 40, rgb)).decode()}]}
        if tool == "close":
            self.windows = [w for w in self.windows if w["hwnd"] != a["hwnd"]]
            return True, {}, {}
        if tool in ("stop", "click"):
            return True, {}, {}
        raise AssertionError(f"unexpected call {tool}")


def fake_lm(sim, home):
    """launchers.py's surface as customer-path.py uses it, over the simulator."""
    class Paused(Exception):
        pass

    class Stopped(Exception):
        pass

    class LockBusy(Exception):
        pass

    class Lock:
        taken = []

        def __init__(self, name="gpu-tests"):
            self.name = name

        def __enter__(self):
            Lock.taken.append(self.name)
            return self

        def __exit__(self, *a):
            Lock.taken.append("-" + self.name)

    def shot(s, eid, hwnd, path):
        ok, sh, raw = s.call("screenshot", env=eid, hwnd=hwnd)
        import base64
        open(path, "wb").write(base64.b64decode(raw["content"][1]["data"]))
        return {"path": path}

    def png_rgb(data):
        w, h = struct.unpack(">II", data[16:24])
        i = data.index(b"IDAT")
        n = struct.unpack(">I", data[i - 4:i])[0]
        raw = zlib.decompress(data[i + 4:i + 4 + n])
        rows = [raw[r * (w * 3 + 1) + 1:(r + 1) * (w * 3 + 1)] for r in range(h)]
        return w, h, b"".join(rows)

    def classify_png(path):
        w, h, rgb = png_rgb(open(path, "rb").read())
        return {"kind": "black" if max(rgb) < 10 else "rendered"}

    def install(s, L, eid, drive_c, dest, r):
        os.makedirs(os.path.join(drive_c, STEAM), exist_ok=True)
        open(os.path.join(drive_c, STEAM, "steam.exe"), "w").write("MZ")
        open(os.path.join(drive_c, STEAM, "GameOverlayRenderer64.dll"), "w").write("MZ")
        return os.path.join(drive_c, STEAM, "steam.exe")

    def game_stage(s, L, game, eid, drive_c, udir, r):
        assert game["appid"] == 480 and game.get("eula", {}).get("accept_probes"), "launchers.json's EULA probes merged"
        sim.windows.append(sim.win("Spacewar", 5))
        c = classify_png(udir + "/x.png") if shot(s, eid, 5, udir + "/x.png") else {}
        r["game"] = {"verdict": "renders" if c.get("kind") == "rendered" else "blank_black"}

    cv1 = types.SimpleNamespace(
        HOME=home, windows=lambda s, eid: s.call("windows", env=eid)[1]["windows"], shot=shot,
        area=lambda w: 1, stop_env=lambda s, eid: s.call("stop", env=eid), engine_id=lambda: "sim",
        portable=lambda x: x, data_root=lambda: home, session=lambda rt, err, extra_env=None: sim)
    compat = types.SimpleNamespace(VMM="sim", SessionError=RuntimeError,
                                   vmshare=types.SimpleNamespace(script_cache=lambda *a: os.path.join(home, "dl")))
    unitrun = types.SimpleNamespace(GpuLock=Lock, SlotLock=Lock, LockBusy=LockBusy, Stopped=Stopped,
                                    deadline_passed=lambda: False)
    real = importlib.util.spec_from_file_location("launchers_real", os.path.join(HERE, "launchers.py"))
    return types.SimpleNamespace(
        cv1=cv1, compat=compat, unitrun=unitrun, Paused=Paused, DEFAULT_BASE="win64-ref1-full", VENDOR_EGRESS=(),
        engine_label=lambda: "sim", redact=lambda x: json.loads(json.dumps(x).replace("personname", "<account>")),
        note_accounts=lambda dc: None, classify_png=classify_png, png_rgb=png_rgb, install=install,
        suite=lambda: json.load(open(os.path.join(ROOT, "tests/compat/launchers.json")))["launchers"],
        game_stage=game_stage, processes=lambda d: ["steam.exe"] + (["GameOverlayUI.exe"] if sim.overlay else []),
        online_flow=None, vmm_path=lambda: "sim", _spec=real), Lock


def run_case(cp, home, argv, **simkw):
    sim = Sim(os.path.join(home, "envs"), **simkw)
    lm, lock = fake_lm(sim, home)
    cp._load = lambda name, file: lm
    cp.fetch_current = lambda ins, lm_: (os.path.join(home, "SteamSetup.exe"), "ab" * 32)
    cp.OUTDIR = os.path.join(home, "out")
    lock.taken.clear()
    rc = cp.cmd_run(argv)
    cards = [os.path.join(home, "customer-path", d, "scorecard.json") for d in os.listdir(os.path.join(home, "customer-path"))
             if os.path.isdir(os.path.join(home, "customer-path", d))]
    card = json.load(open(max(cards, key=os.path.getmtime)))
    return rc, card, sim, list(lock.taken)


def storestate_bin():
    """Builds vmmate-storestate (debug) and returns its path in cargo's target dir: CARGO_TARGET_DIR when set (a
    relative one from ROOT, where cargo runs), else ROOT/target."""
    subprocess.run(["cargo", "build", "-q", "-p", "vmmate-storestate"], cwd=ROOT, check=True)
    return os.path.join(ROOT, os.environ.get("CARGO_TARGET_DIR") or "target", "debug", "vmmate-storestate")


def selftest():
    """storestate_bin returns where cargo wrote the binary, for an absolute and a relative CARGO_TARGET_DIR: a stub
    cargo on PATH writes where cargo would."""
    d = tempfile.mkdtemp(prefix="cp-sim-selftest-")
    rel = os.path.join("target", "cp-sim-selftest-%d" % os.getpid())
    saved = {k: os.environ.get(k) for k in ("PATH", "CARGO_TARGET_DIR")}
    try:
        os.makedirs(os.path.join(d, "bin"))
        stub = os.path.join(d, "bin", "cargo")
        with open(stub, "w") as f:
            f.write('#!/bin/sh\nt=${CARGO_TARGET_DIR:-target}\n'
                    'mkdir -p "$t/debug" && echo stub > "$t/debug/vmmate-storestate"\n')
        os.chmod(stub, 0o755)
        os.environ["PATH"] = os.path.join(d, "bin") + os.pathsep + (saved["PATH"] or "")
        for t, want in ((os.path.join(d, "abs"), os.path.join(d, "abs", "debug", "vmmate-storestate")),
                        (rel, os.path.join(ROOT, rel, "debug", "vmmate-storestate"))):
            os.environ["CARGO_TARGET_DIR"] = t
            got = storestate_bin()
            assert got == want and os.path.isfile(got), (t, got, want)
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        shutil.rmtree(d, ignore_errors=True)
        shutil.rmtree(os.path.join(ROOT, rel), ignore_errors=True)
    print("customer-path sim selftest: ok")
    return 0


def main():
    fails = []

    def check(cond, what):
        print(("ok   " if cond else "FAIL ") + what)
        if not cond:
            fails.append(what)

    if not os.environ.get("VMMATE_STORESTATE_BIN"):
        os.environ["VMMATE_STORESTATE_BIN"] = storestate_bin()
    cp = load_cp()
    cp.time.sleep = lambda s: None  # simulated time: the client reacts at once
    home = tempfile.mkdtemp(prefix="cp-sim-")
    try:
        os.makedirs(os.path.join(home, "customer-path"))
        open(os.path.join(home, "SteamSetup.exe"), "w").write("x")
        rc, card, sim, locks = run_case(cp, home, ["--store", "steam", "--sitting", "--allow-desktop", "--signin-wait-min", "1"])
        st = {k: v["status"] for k, v in card["steps"].items()}
        check(rc == 0, f"sitting run exits 0 (rc {rc})")
        check([st[str(n)] for n in range(1, 6)] == ["pass"] * 5, f"steps 1-5 pass: {st}")
        check(card["steps"]["3"]["version_after"] == "1762000000", "the self-update's client version recorded")
        check(card["steps"]["4"]["how"] == "founder", "the sign-in waited for the person")
        check(not any(t == "type" for t, _ in sim.calls), "nothing was typed")
        check(card["steps"]["5"]["how"] == "client UI" and card["steps"]["5"]["build"] == 3538192,
              "the game installed through the install dialog")
        check(st["6"] in ("missing_feature", "not_applicable") and card["steps"]["6"]["client"]["verdict"] == "renders",
              f"launch: client Play renders, the Mac paths reported ({st['6']})")
        check(st["7"] == "not_applicable", "no pending update: not applicable")
        check(st["9"] == "pass" and card["steps"]["9"]["changed"] >= 0.05, "overlay: process and picture change")
        check(st["8"] == "not_applicable", "Spacewar keeps no cloud saves")
        check(st["10"] == "pass" and not os.listdir(os.path.join(home, "envs")), "clean-up destroyed the environment")
        check(card["installer"]["sha256"] == "ab" * 32 and card["installer"]["pin"] is None, "installer hash recorded")
        check("personname" not in json.dumps(card), "account name redacted")
        check(locks.count("apps") == 1 and locks.count("gpu-tests") >= 1
              and locks.count("gpu-tests") == locks.count("-gpu-tests"), f"locks taken and released: {locks}")
        check(os.path.isfile(os.path.join(home, "out", f"{card['date']}-steam.json")), "docs scorecard written")
        check(not card["grade"]["customer_ready"], "not customer-ready while the Mac launcher is missing")

        rc, card, sim, _ = run_case(cp, home, ["--store", "steam", "--steps", "1-10"], person=False)
        st = {k: v["status"] for k, v in card["steps"].items()}
        check(st["4"] == "needs_founder" and all(st[str(n)] == "blocked" for n in range(5, 10)), f"unattended: {st}")
        check(st["10"] == "pass", "unattended clean-up passes")

        rc, card, sim, _ = run_case(cp, home, ["--store", "steam", "--steps", "1-3"])
        check("10" not in card["steps"] and not os.listdir(os.path.join(home, "envs")),
              "a partial run still destroys its environments (step 10 not scored)")

        rc, card, sim, _ = run_case(cp, home, ["--store", "steam", "--sitting", "--allow-desktop", "--keep", "--signin-wait-min", "1"],
                                    game_bad=True)
        st = {k: v["status"] for k, v in card["steps"].items()}
        check(st["6"] == "fail" and st["9"] in ("blocked", "fail"), f"a black game fails launch: {st}")
        signed = json.load(open(os.path.join(home, "customer-path", "signed-steam.json")))
        check(card["steps"]["10"]["kept_env"] == signed["env"] and os.listdir(os.path.join(home, "envs")) == [signed["env"]],
              "--keep keeps only the signed-in environment and records it")
    finally:
        shutil.rmtree(home, ignore_errors=True)
    print("customer-path sim:", "FAIL" if fails else "PASS")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(selftest() if sys.argv[1:] == ["--selftest"] else main())
