#!/usr/bin/env python3 -I
"""customer-path: a store used the way a customer uses it, on the shipping controller, scored per store
(plan launchers-customer-use.md §5; design docs/designs/customer-path.md).

launchers.py checks that a launcher's window renders from a pinned installer in a prepared base. This harness
walks the customer's ten steps instead, in a fresh environment, through the client's own UI:

   1 product      a fresh environment from the product's default base (no test base, no private base)
   2 store        the store client from the vendor's *current* installer (unpinned, decided 2026-11-09); its sha256
                  is recorded and compared with launchers.json's pin (a new hash = client_changed, not a failure).
                  Through the product's store_add tool when the controller has one (LS1), else the harness recipe
   3 self-update  first start: the client updates itself and restarts; its window must render
   4 sign-in      the person signs in in the client's own window. The harness WAITS (--sitting) and never types,
                  reads or stores a credential. Without --sitting the step is needs_founder, unless --signed-env
                  names an environment kept from a sitting (then steps 3-10 run there)
   5 game         a free title installed through the client's UI: the store's own install link opens the client's
                  install dialog, the dialog's button is pressed only on a screenshot that matches its calibrated
                  probes (or with its default-button key after a screenshot), the download is timed from the
                  client's own files (vmmate-storestate)
   6 launch       from the client's Play (Steam: a steam://run request to the running client, what its Play button
                  sends); then from the Mac launcher in ~/Applications/vmmate and from Mac Steam's library
                  (shortcuts.vdf, --mac-steam only: it opens the person's Mac Steam)
   7 update       the client's version after a restart, and the game's pending update applied through the client
   8 cloud        the store stops gracefully (its exit URL) so the sync finishes; the client's cloud state is
                  recorded; --cloud-verify repeats steps 1-5 in a second fresh environment and compares
   9 overlay      the overlay key in the running game: the overlay process and the picture change
  10 clean-up     every environment destroyed (unless kept for later runs), and no account file in the evidence

Step status: pass | fail | blocked (an earlier step it needs did not pass) | needs_founder | missing_feature (the
product has no such path yet; the block that adds it is named) | not_applicable (the title has nothing to test) |
needs_calibration (a UI step whose screen is not confirmed: its screenshot is kept, nothing is clicked) | not_run |
harness_error. The scorecard (JSON and Markdown) is written after every step. Steps run in the order
1-7, 9 (the game must still run), 8 (it stops the client), 10.

Usage:
  customer-path.py run --store steam [--sitting] [--signed-env ID|auto] [--keep] [--steps 1-10]
                        [--display headless|desktop] [--signin-wait-min 45] [--mac-steam] [--cloud-verify]
                        [--allow-desktop]   (needed for --display desktop and --sitting: real Mac windows)
        Evidence: <home>/customer-path/<date>-<store>[-n]/ (screenshots, logs; internal disk only).
        Scorecard: there and in docs/compat/customer-path/<date>-<store>.json (redacted).
        Exit 0 when the run finished (whatever the scores), 75 paused (gpu-tests or apps busy past LK_MAX_WAIT,
        LK_DEADLINE: queue-runner.py runs it again later), 1 harness error.
  customer-path.py report         the latest scorecard per store as Markdown tables
  customer-path.py queue-wrapper  writes ~/.vmmate/work/customer-path/run.sh, the queue runner's entry point
                                  (python3 runs only allowlisted repo scripts; work scripts are allowed)
  customer-path.py selftest       scoring, probes, config and redaction checks (no controller, no lock)
Locks: the installer runs under one slot of the apps lock (no GPU: Wine's Direct3D), every client session under
gpu-tests (CEF renders through Metal), held while the client runs (with --sitting also across the sign-in wait).
Needs: target/release/vmmate-storestate (built on first use through scripts/with-lock.sh light-build), or
VMMATE_STORESTATE_BIN.
"""
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
CONFIG = os.path.join(ROOT, "tests/compat/customer-path.json")
OUTDIR = os.path.join(ROOT, "docs/compat/customer-path")
PAUSED = 75

STEPS = {1: "product", 2: "store", 3: "self-update", 4: "sign-in", 5: "game", 6: "launch", 7: "update",
         8: "cloud", 9: "overlay", 10: "clean-up"}
# what each step needs to have passed first (blocked otherwise)
NEEDS = {2: [1], 3: [2], 4: [3], 5: [4], 6: [5], 7: [5], 8: [6], 9: [6], 10: []}
OK = ("pass", "not_applicable")
STATUSES = ("pass", "fail", "blocked", "needs_founder", "missing_feature", "not_applicable", "needs_calibration",
            "not_run", "harness_error")
# files that hold account data: never copied into the evidence (step 10 checks)
ACCOUNT_FILES = re.compile(r"(^|/)(loginusers\.vdf|config\.vdf|ssfn\w*|Battle\.net\.config|GameUserSettings\.ini|"
                           r"local\.vdf|registry\.vdf)$", re.I)


def log(*a):
    print(time.strftime("%H:%M:%S"), "customer-path:", *a, flush=True)


# ---------- pure logic (selftest) ----------

def parse_steps(spec):
    """'1-4,6' -> [1, 2, 3, 4, 6]; refuses numbers outside 1..10."""
    out = set()
    for part in str(spec).split(","):
        part = part.strip()
        if not part:
            continue
        a, _, b = part.partition("-")
        lo, hi = int(a), int(b or a)
        if not (1 <= lo <= hi <= 10):
            raise ValueError(f"step range {part!r} outside 1-10")
        out.update(range(lo, hi + 1))
    return sorted(out)


def blocked_by(card, n):
    """The first step n needs that has not passed (or None). Step 6 counts as passed for the steps after it when
    the game ran from the client (its Mac paths are scored in step 6 alone)."""
    for d in NEEDS.get(n, []):
        s = card["steps"].get(str(d), {})
        if s.get("status") not in OK and not (d == 6 and (s.get("client") or {}).get("verdict") == "renders"):
            return d
    return None


def grade(card):
    """customer_ready: every step passed or has nothing to test; else the counts per status."""
    st = [card["steps"].get(str(n), {}).get("status", "not_run") for n in STEPS]
    counts = {s: st.count(s) for s in STATUSES if st.count(s)}
    return {"customer_ready": all(s in OK for s in st), "passed": sum(s in OK for s in st), "of": len(STEPS),
            "counts": counts}


def probes_match(px, size, want_size, probes):
    """px(x, y) -> (r, g, b). True when the screenshot is want_size (±2 px, None = any) and every probe
    [x, y, [r, g, b], tol] matches; probes given as fractions (0 < x < 1) scale with the size. No probes: False
    (never a blind press)."""
    if not probes:
        return False
    w, h = size
    if want_size and (abs(w - want_size[0]) > 2 or abs(h - want_size[1]) > 2):
        return False
    for x, y, rgb, tol in probes:
        xi, yi = click_point((x, y), size)
        if not (0 <= xi < w and 0 <= yi < h):
            return False
        if any(abs(a - b) > tol for a, b in zip(px(xi, yi), rgb)):
            return False
    return True


def click_point(pt, size):
    x, y = pt
    w, h = size
    return (int(x * w) if 0 < x < 1 else int(x), int(y * h) if 0 < y < 1 else int(y))


def installer_verdict(sha, pin):
    """Unpinned installer (decided 2026-11-09): the hash is recorded; a pin that differs only says the vendor
    shipped a new client."""
    if not pin:
        return {"sha256": sha, "pin": None, "client_changed": None}
    return {"sha256": sha, "pin": pin, "client_changed": sha != pin}


def account_files(paths):
    return [p for p in paths if ACCOUNT_FILES.search(p.replace("\\", "/"))]


def check_config(cfg):
    """Problems in tests/compat/customer-path.json (one line each)."""
    errs = []
    ids = set()
    for st in cfg.get("stores", []):
        sid = st.get("id")
        if not sid or sid in ids:
            errs.append(f"store id missing or repeated: {sid!r}")
        ids.add(sid)
        for k in ("name", "exe", "windows", "installer"):
            if k not in st:
                errs.append(f"{sid}: no {k}")
        if "main" not in (st.get("windows") or {}):
            errs.append(f"{sid}: windows.main missing")
        ins = st.get("installer") or {}
        if not str(ins.get("url", "")).startswith("https://"):
            errs.append(f"{sid}: installer url must be https")
        n = installer_name(ins)
        if not n or "/" in n or n.startswith("."):
            errs.append(f"{sid}: installer file name missing or not a plain name")
        for w, rx in (st.get("windows") or {}).items():
            try:
                re.compile(rx)
            except re.error as e:
                errs.append(f"{sid}: windows.{w}: {e}")
        g = st.get("game")
        if g:
            for k in ("id", "name", "window", "install"):
                if k not in g:
                    errs.append(f"{sid}: game.{k} missing")
            acts = (g.get("install") or {}).get("actions", []) + (g.get("play") or {}).get("actions", [])
            if sid != "steam" and not (g.get("play") or {}).get("actions"):
                errs.append(f"{sid}: game.play.actions missing")
            for a in acts:
                if not set(a) & {"open_url", "wait_window", "press"}:
                    errs.append(f"{sid}: unknown action {a}")
                p = a.get("press")
                if p is not None and not (p.get("calibrate") or p.get("key") or (p.get("probes") and p.get("click"))):
                    errs.append(f"{sid}: a press needs probes and a click point, a key, or calibrate (never a blind click)")
    return errs


def markdown(card):
    g = card.get("grade") or grade(card)
    lines = [f"## {card['store']}: {card['date']} ({card.get('engine', '?')}, {card.get('mode', '?')})", "",
             f"Customer-ready: **{'yes' if g['customer_ready'] else 'no'}** ({g['passed']}/{g['of']} steps); "
             f"installer sha256 {(card.get('installer') or {}).get('sha256', '-')}", "",
             "| # | Step | Status | Time (s) | Note |", "|---|---|---|---|---|"]
    for n, name in STEPS.items():
        s = card["steps"].get(str(n), {})
        note = str(s.get("reason", "")).replace("|", "/").replace("\n", " ")[:160]
        lines.append(f"| {n} | {name} | {s.get('status', 'not_run')} | {s.get('s', '')} | {note} |")
    return "\n".join(lines) + "\n"


# per-run evidence that can name the account (window titles of a signed-in client, flow notes): kept in the
# evidence directory, left out of the committed docs copy
PRIVATE_KEYS = ("seen", "window", "title", "flow", "flow_seen", "setup")


def public(x):
    if isinstance(x, dict):
        return {k: public(v) for k, v in x.items() if k not in PRIVATE_KEYS}
    if isinstance(x, list):
        return [public(v) for v in x]
    return x


def installer_name(ins):
    return ins.get("file") or os.path.basename(str(ins.get("url", "")).split("?")[0])


def wrapper_text(repo):
    return ("#!/bin/bash\n# customer-path queue entry (written by scripts/customer-path.py queue-wrapper): the queue runner\n"
            "# allows work scripts; this one runs the checkout's harness with the line's arguments.\n"
            f"exec python3 -I {repo}/scripts/customer-path.py run \"$@\"\n")


def picture_change(a, b):
    """Fraction of sampled pixels that differ by more than 24 in a channel (None without two same-size images)."""
    if not a or not b or a[:2] != b[:2]:
        return None
    w, h, x = a
    y = b[2]
    n = d = 0
    for i in range(0, w * h, max(1, (w * h) // 20000)):
        n += 1
        o = i * 3
        if max(abs(x[o] - y[o]), abs(x[o + 1] - y[o + 1]), abs(x[o + 2] - y[o + 2])) > 24:
            d += 1
    return round(d / n, 3) if n else None


def ntpath_base(p):
    return p.replace("/", "\\").rsplit("\\", 1)[-1]


# ---------- the run ----------

def _load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


class Run:
    def __init__(self, o, st, lm):
        self.o, self.st, self.lm = o, st, lm
        self.cv1, self.compat, self.unitrun = lm.cv1, lm.compat, lm.unitrun
        self.s = None
        self.t_wall = int(time.time())
        date = time.strftime("%Y-%m-%d")
        base = os.path.join(self.cv1.HOME, "customer-path", f"{date}-{st['id']}")
        self.dir, n = base, 1
        while os.path.exists(self.dir):
            n += 1
            self.dir = f"{base}-{n}"
        os.makedirs(self.dir, mode=0o700)
        self.card = {"store": st["id"], "date": date, "engine": lm.engine_label(), "engine_id": self.cv1.engine_id(),
                     "controller": self.compat.VMM, "mode": "sitting" if o.sitting else "unattended",
                     "display": o.display, "started": self.t_wall, "steps": {}}
        self.envs = []          # every environment this run made (step 10 destroys them)
        self.eid = self.drive_c = None
        self.client_up = False
        self.gpu = None
        self.game_hwnd = None
        self.state0 = None
        self.write_out = True

    # -- plumbing --
    def save(self):
        self.card["grade"] = grade(self.card)
        if not self.write_out:
            return
        red = self.lm.redact(self.cv1.portable(self.card))
        with open(os.path.join(self.dir, "scorecard.json"), "w") as f:
            json.dump(red, f, indent=1, sort_keys=True)
        with open(os.path.join(self.dir, "scorecard.md"), "w") as f:
            f.write(markdown(red))
        os.makedirs(OUTDIR, exist_ok=True)
        out = os.path.join(OUTDIR, os.path.basename(self.dir) + ".json")
        tmp = f"{out}.{os.getpid()}.tmp"
        with open(tmp, "w") as f:
            json.dump(public(red), f, indent=1, sort_keys=True)
            f.write("\n")
        os.replace(tmp, out)

    def step(self, n, status, t0=None, **kw):
        assert status in STATUSES, status
        rec = {"name": STEPS[n], "status": status, **kw}
        if t0 is not None:
            rec["s"] = round(time.monotonic() - t0, 1)
        self.card["steps"][str(n)] = rec
        self.save()
        log(f"step {n} {STEPS[n]}: {status} {kw.get('reason', '')}"[:300])
        return status

    def storestate(self, store=None, root=None):
        args = [storestate_bin(), store or self.st["id"], root or self.drive_c]
        if not store:
            args += ["--since", str(self.t_wall)]
        r = subprocess.run(args, capture_output=True, text=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"vmmate-storestate: {r.stderr.strip()[:200]}")
        return json.loads(r.stdout)

    def windows(self):
        return [w for w in self.cv1.windows(self.s, self.eid) if w.get("visible", True)]

    def find(self, rx):
        r = re.compile(rx, re.I)
        ws = [w for w in self.windows() if r.search(w.get("title") or "")]
        return max(ws, key=self.cv1.area) if ws else None

    def wait_for(self, rx, timeout_s, gone=False):
        t = time.monotonic()
        while time.monotonic() - t < timeout_s:
            w = self.find(rx)
            if (w is None) == gone:
                return w or True
            if self.unitrun.deadline_passed():
                raise self.lm.Paused("LK_DEADLINE")
            time.sleep(3)
        return None

    def shot(self, w, name):
        """(classification, (width, height, rgb) or None) of a window's screenshot, kept as <name>.png."""
        p = os.path.join(self.dir, name + ".png")
        sh = self.cv1.shot(self.s, self.eid, w["hwnd"], p)
        if not sh:
            return None, None
        c = self.lm.classify_png(p)
        try:
            img = self.lm.png_rgb(open(p, "rb").read())
        except (OSError, ValueError, TypeError):
            img = None
        return c, img

    def new_env(self):
        args = {"base": self.st.get("base", self.lm.DEFAULT_BASE)}
        if self.st.get("egress"):
            args["egress"] = self.st["egress"]
        ok, env, _ = self.s.call("env_create", **args)
        if not ok:
            raise RuntimeError("env_create: " + json.dumps(env)[:300])
        self.envs.append(env["env"])
        # a record a later run can reap from if this one dies before its clean-up
        with open(os.path.join(self.dir, "envs.json"), "w") as f:
            json.dump(self.envs, f)
        return env["env"], os.path.join(env["dir"], "drive_c")

    def gpu_take(self):
        if self.gpu is None:
            try:
                self.gpu = self.unitrun.GpuLock().__enter__()
            except self.unitrun.LockBusy as e:
                raise self.lm.Paused(str(e)) from e

    def gpu_drop(self):
        if self.gpu is not None:
            self.gpu.__exit__(None, None, None)
            self.gpu = None

    def client_start(self):
        self.gpu_take()
        ok, out, _ = self.s.call("launch", env=self.eid, exe=self.st["exe"], args=self.st.get("args", []),
                                 ready_ms=30000, display=self.o.display, d3d11=self.st.get("d3d11", "wine"))
        self.client_up = ok
        return ok, out

    def client_url(self, url):
        """A store link handed to the running client (what a link click in a browser does)."""
        ok, out, _ = self.s.call("run", env=self.eid, exe=self.st["exe"], args=[url], timeout_ms=60000,
                                 display=self.o.display)
        return ok, out

    def client_stop(self):
        """Gracefully (the store's exit URL, so its cloud sync ends), then the environment stops."""
        try:
            if self.client_up and self.st.get("exit_url"):
                self.client_url(self.st["exit_url"])
                self.wait_for(self.st["windows"]["main"], 120, gone=True)
                time.sleep(10)
            self.cv1.stop_env(self.s, self.eid)
        finally:
            self.client_up = False
            self.gpu_drop()

    # -- steps --
    def s1_product(self):
        t = time.monotonic()
        self.eid, self.drive_c = self.new_env()
        return self.step(1, "pass", t, env_base=self.st.get("base", self.lm.DEFAULT_BASE), egress=self.st.get("egress"))

    def s2_store(self):
        t = time.monotonic()
        try:
            tools = [x.get("name") for x in self.s.rpc("tools/list", {}).get("result", {}).get("tools", [])]
        except (ValueError, KeyError, AttributeError):
            tools = []
        if "store_add" in tools:
            ok, out, _ = self.s.call("store_add", env=self.eid, store=self.st["id"])
            if not ok:
                return self.step(2, "fail", t, path="product", reason=json.dumps(out)[:300])
            self.card["installer"] = {k: out.get(k) for k in ("sha256", "pin", "client_changed", "url") if k in out}
            self.state0 = self.storestate()
            return self.step(2, "pass", t, path="product", client_before=self.state0.get("client"))
        ins = self.st["installer"]
        try:
            path, sha = fetch_current(ins, self.lm)
        except (OSError, subprocess.SubprocessError) as e:
            return self.step(2, "fail", t, path="harness", reason=f"download: {e}"[:300])
        self.card["installer"] = installer_verdict(sha, ins.get("pin_sha256") or launchers_pin(self.lm, self.st))
        dest = "C:\\apps\\" + self.st["id"] + "\\" + os.path.basename(path)
        ok, out, _ = self.s.call("install", env=self.eid, path=path, dest=dest)
        if not ok:
            return self.step(2, "fail", t, path="harness", reason="install: " + json.dumps(out)[:300])
        if ins.get("bootstrapper"):
            return self.s2_bootstrapper(t, dest)
        L = {"setup": ins.get("setup", {}), "exe": ntpath_base(self.st["exe"]), "exe_under": ins.get("exe_under")}
        r = {}
        try:
            apps = self.unitrun.SlotLock("apps").__enter__()
        except self.unitrun.LockBusy as e:
            raise self.lm.Paused(str(e)) from e
        try:
            exe = self.lm.install(self.s, L, self.eid, self.drive_c, dest, r)
        finally:
            apps.__exit__(None, None, None)
        if not exe:
            return self.step(2, "fail", t, path="harness", reason=r.get("reason", "installer failed"), setup=r)
        self.state0 = self.storestate()
        return self.step(2, "pass", t, path="harness", missing="product store_add (LS1): harness recipe used",
                         client_before=self.state0.get("client"))

    def s2_bootstrapper(self, t, dest):
        """A web bootstrapper (Battle.net, GOG, EA): it is the installer and downloads the current client, so it runs
        like the client (gpu-tests). launchers.py's online flow presses its installer pages (launchers.json's
        size-confirmed steps; never a field typed) and starts the client once it is on disk."""
        L = next((x for x in self.lm.suite() if x["id"] == self.st.get("launchers_id", self.st["id"])), {})
        W = self.st["windows"]
        flow = {**(L.get("online_flow") or {}), "timeout_s": self.st["installer"].get("flow_timeout_s", 900),
                "done_window": "|".join(f"(?:{W[k]})" for k in ("main", "signin") if W.get(k)),
                "client_exe": ntpath_base(self.st["exe"]), "client_d3d11": self.st.get("d3d11", "vmmate")}
        self.gpu_take()
        ok, out, _ = self.s.call("launch", env=self.eid, exe=dest, args=[], ready_ms=30000, display=self.o.display,
                                 d3d11=self.st.get("d3d11", "vmmate"))
        if not ok:
            return self.step(2, "fail", t, path="harness", reason="bootstrapper launch: " + json.dumps(out)[:300])
        r = {}
        self.lm.online_flow(self.s, {**L, "online_flow": flow}, self.eid, self.drive_c, self.dir, r)
        self.state0 = self.storestate()
        self.client_up = bool(self.windows())
        flow_rec = {k: r.get(k) for k in ("flow_done", "flow_s", "flow_clicks", "flow_client") if r.get(k)}
        if not self.state0["client"].get("installed"):
            return self.step(2, "fail", t, path="harness", reason="the bootstrapper did not install the client",
                             flow=flow_rec, seen=r.get("flow_seen", [])[:16])
        return self.step(2, "pass", t, path="harness", missing="product store_add (LS1): harness recipe used",
                         client_before=self.state0.get("client"), flow=flow_rec)

    def s3_self_update(self):
        t = time.monotonic()
        W = self.st["windows"]
        if not self.client_up:
            ok, out = self.client_start()
            if not ok:
                return self.step(3, "fail", t, reason="launch: " + json.dumps(out)[:300])
        seen = set()
        deadline = time.monotonic() + self.st.get("first_run_s", 900)
        ready = None
        while time.monotonic() < deadline:
            for w in self.windows():
                seen.add(w.get("title") or "")
            ready = self.find(W["main"]) or self.find(W.get("signin", "$^"))
            if ready and not self.find(W.get("update", "$^")):
                break
            ready = None
            if self.unitrun.deadline_passed():
                raise self.lm.Paused("LK_DEADLINE")
            time.sleep(5)
        if not ready:
            return self.step(3, "fail", t, reason="no client window after the self-update", seen=sorted(seen)[:20])
        time.sleep(self.st.get("settle_s", 20))
        c, _ = self.shot(ready, "s3-client")
        after = self.storestate()
        before = (self.state0 or {}).get("client", {})
        kind = (c or {}).get("kind")
        upd = {"version_before": before.get("version"), "version_after": after["client"].get("version"),
               "update_window_seen": any(re.search(W.get("update", "$^"), x, re.I) for x in seen)}
        if kind != "rendered":
            return self.step(3, "fail", t, reason=f"client window {kind}", shot=c, **upd)
        return self.step(3, "pass", t, window=ready.get("title"), shot=c, **upd)

    def signed_in(self):
        W = self.st["windows"]
        main, signin = self.find(W["main"]), self.find(W.get("signin", "$^"))
        if not main or signin:
            return False
        if self.st.get("signin_file"):
            return self.storestate().get("signin", {}).get("state") == "remembered"
        return True

    def s4_signin(self):
        t = time.monotonic()
        if self.signed_in():
            self.lm.note_accounts(self.drive_c)
            return self.step(4, "pass", t, how="remembered")
        if not self.o.sitting:
            return self.step(4, "needs_founder", t, reason="sign-in needs an interactive sitting (--sitting), or "
                             "--signed-env from one")
        w = self.find(self.st["windows"].get("signin", "$^"))
        if w:
            self.shot(w, "s4-signin")
        note = os.path.join(self.dir, "WAITING-FOR-SIGN-IN.txt")
        with open(note, "w") as f:
            f.write(f"Sign in to {self.st['name']} in its own window ({self.o.display} display), environment "
                    f"{self.eid}.\n{self.st.get('signin_how', '')}\nThe harness never types or reads credentials. "
                    f"It waits up to {self.o.signin_wait_min} minutes.\n")
        log(f"WAITING for sign-in: sign in to {self.st['name']} (environment {self.eid}); see {note}")
        deadline = time.monotonic() + self.o.signin_wait_min * 60
        while time.monotonic() < deadline:
            if self.signed_in():
                os.remove(note)
                self.lm.note_accounts(self.drive_c)
                return self.step(4, "pass", t, how="founder")
            if self.unitrun.deadline_passed():
                raise self.lm.Paused("LK_DEADLINE")
            time.sleep(10)
        return self.step(4, "needs_founder", t, reason=f"no sign-in within {self.o.signin_wait_min} min")

    def game_state(self, g):
        for x in self.storestate().get("games", []):
            if str(x.get("id")) == str(g["id"]):
                return x
        return None

    def run_actions(self, tag, actions):
        """A UI sequence (install, play): store links handed to the client, waits for its windows, confirmed
        presses. None when it went through, else (status, reason, extra)."""
        for i, a in enumerate(actions):
            if "open_url" in a:
                ok, out = self.client_url(a["open_url"])
                if not ok:
                    return "fail", f"{a['open_url']}: " + json.dumps(out)[:200], {}
            elif "wait_window" in a:
                if not self.wait_for(a["wait_window"], a.get("timeout_s", 60)):
                    m = self.find(self.st["windows"]["main"])
                    if m:
                        self.shot(m, f"{tag}-action{i}-main")
                    return "needs_calibration", f"no window /{a['wait_window']}/", {
                        "seen": [w.get("title") for w in self.windows()][:16]}
            elif "press" in a:
                bad = self.press(f"{tag}-action{i}", a["press"])
                if bad:
                    return bad[0], bad[1], {}
            time.sleep(a.get("after_s", 3))
        return None

    def press(self, name, p):
        """One confirmed press: a screenshot first (<name>.png); a click only when the screenshot matches the
        calibrated probes, a key (a dialog's default button) only after a screenshot; an uncalibrated press
        (calibrate: true) only keeps the screenshot for its probes. A (status, reason) or None."""
        w = self.find(p["window"])
        if not w:
            return "needs_calibration", f"no window /{p['window']}/ to press in"
        _, img = self.shot(w, name)
        if not img:
            return "harness_error", "no screenshot: nothing pressed"
        if p.get("calibrate"):
            return "needs_calibration", (f"{name}.png kept for this press's probes ({p.get('what', 'button')}); "
                                         "nothing pressed")
        if p.get("probes"):
            W_, H_, rgb = img
            if not probes_match(lambda x, y: rgb[(y * W_ + x) * 3:(y * W_ + x) * 3 + 3], (W_, H_), p.get("size"),
                                p["probes"]):
                return "needs_calibration", f"{name}.png does not match its probes: nothing pressed"
            x, y = click_point(p["click"], (W_, H_))
            self.s.call("click", env=self.eid, hwnd=w["hwnd"], x=x, y=y, settle_ms=400, hold_ms=120, sync=True,
                        sync_timeout_ms=10000)
        else:
            self.s.call("key", env=self.eid, hwnd=w["hwnd"], key=p["key"], hold_ms=100)
        return None

    def s5_game(self):
        t = time.monotonic()
        g = self.st.get("game")
        if not g:
            return self.step(5, "needs_calibration", t, reason=self.st.get("game_note", "no free title configured"))
        gs = self.game_state(g)
        if gs and gs.get("installed"):
            return self.step(5, "pass", t, how="already installed")
        bad = self.run_actions("s5", g["install"].get("actions", []))
        if bad:
            return self.step(5, bad[0], t, reason=bad[1], **bad[2])
        deadline = time.monotonic() + g.get("install_s", 1800)
        last = None
        while time.monotonic() < deadline:
            last = self.game_state(g)
            if last and last.get("installed") and not last.get("update_pending"):
                return self.step(5, "pass", t, how="client UI", bytes=last.get("size_on_disk"),
                                 build=last.get("buildid") or last.get("version"))
            if self.unitrun.deadline_passed():
                raise self.lm.Paused("LK_DEADLINE")
            time.sleep(10)
        return self.step(5, "fail", t, reason="the download did not finish" if last else
                         "the client did not start the install", state=last)

    def s6_launch(self):
        t = time.monotonic()
        g = self.st["game"]
        r = {}
        if self.st["id"] == "steam":
            # launchers.py's game stage: the Play request (steam://run to the running client), the game's EULA
            # modal answered only on a probe-confirmed screen (launchers.json's calibrated probes), the window
            self.lm.game_stage(self.s, {"exe": self.st["exe"]}, steam_game(self.lm, g), self.eid, self.drive_c,
                               self.dir, r)
            v = r.get("game", {}).get("verdict")
        else:
            bad = self.run_actions("s6", (g.get("play") or {}).get("actions", []))
            if bad:
                return self.step(6, bad[0], t, reason=f"Play: {bad[1]}", **bad[2])
            w = self.wait_for(g["window"], g.get("ready_s", 300))
            if isinstance(w, dict):
                time.sleep(g.get("settle_s", 15))
            c, _ = self.shot(w, "s6-game") if isinstance(w, dict) else (None, None)
            v = "renders" if (c or {}).get("kind") == "rendered" else ("no_window" if not w else (c or {}).get("kind"))
            r["game"] = {"verdict": v, "shot": c}
        w = self.find(g["window"])
        self.game_hwnd = w["hwnd"] if w else None
        client = "pass" if v == "renders" else "fail"
        mac = self.mac_launcher(g)
        macsteam = self.mac_steam(g)
        if client != "pass":
            status = "fail"
        else:
            status = next((s for s, _ in (mac, macsteam) if s not in OK), "pass")
        return self.step(6, status, t, client=r.get("game"), mac_launcher={"status": mac[0], "reason": mac[1]},
                         mac_steam={"status": macsteam[0], "reason": macsteam[1]},
                         reason="" if status == "pass" else f"client {client}; Mac launcher {mac[0]}; Mac Steam {macsteam[0]}")

    def mac_launcher(self, g):
        dirs = [os.path.expanduser(f"~/Applications/{n}") for n in ("VMMate", "vmmate")]
        hits = [x for d in dirs for x in (os.listdir(d) if os.path.isdir(d) else [])
                if x.lower().startswith(g["name"].lower()) and x.endswith(".app")]
        if not hits:
            return "missing_feature", "no ~/Applications/VMMate launcher for store-installed games yet (plan block 2)"
        return "not_run", (f"{hits[0]} exists; opening it starts the product's own environment, not this test's "
                           "(needs block 2's launcher-to-environment mapping)")

    def mac_steam(self, g):
        root = os.path.expanduser("~/Library/Application Support/Steam")
        if not os.path.isdir(root):
            return "not_applicable", "no Mac Steam on this Mac"
        ours = [x for x in self.storestate("mac-steam", root).get("vmmate", [])
                if x.get("name", "").lower() == g["name"].lower()]
        if not ours:
            return "missing_feature", "no 'Add to Mac Steam' entry for the game (plan block 2)"
        if not self.o.mac_steam:
            return "not_run", f"entry present ({ours[0]['rungameid']}); --mac-steam opens the person's Mac Steam"
        subprocess.run(["open", f"steam://rungameid/{ours[0]['rungameid']}"], timeout=30, check=False)
        w = self.wait_for(g["window"], g.get("ready_s", 300))
        return ("pass", "started from Mac Steam") if w else ("fail", "no game window after steam://rungameid")

    def s7_update(self):
        t = time.monotonic()
        g = self.st["game"]
        now = self.storestate()
        gs = self.game_state(g)
        rec = {"client_version": now["client"].get("version"),
               "client_version_at_first_run": self.card["steps"].get("3", {}).get("version_after")}
        if not gs or not gs.get("update_pending"):
            return self.step(7, "not_applicable", t, reason=f"no update pending for {g['name']} "
                             f"(build {gs and (gs.get('buildid') or gs.get('version'))})", **rec)
        if self.st["id"] == "steam":
            self.client_url(f"steam://run/{g['id']}")
        deadline = time.monotonic() + g.get("install_s", 1800)
        while time.monotonic() < deadline:
            cur = self.game_state(g)
            if cur and cur.get("installed") and not cur.get("update_pending"):
                return self.step(7, "pass", t, build_before=gs.get("buildid"), build_after=cur.get("buildid"), **rec)
            if self.unitrun.deadline_passed():
                raise self.lm.Paused("LK_DEADLINE")
            time.sleep(10)
        return self.step(7, "fail", t, reason="the update did not finish", **rec)

    def s9_overlay(self):
        t = time.monotonic()
        g = self.st["game"]
        if not g.get("overlay_key"):
            return self.step(9, "not_applicable", t, reason=f"{self.st['id']} has no in-game overlay to test")
        w = self.find(g["window"])
        if not w:
            return self.step(9, "blocked", t, reason="the game is not running")
        _, i0 = self.shot(w, "s9-before")
        self.s.call("key", env=self.eid, hwnd=w["hwnd"], key=g["overlay_key"], hold_ms=200)
        time.sleep(5)
        _, i1 = self.shot(w, "s9-after")
        procs = self.lm.processes(os.path.dirname(self.drive_c))
        ui = any(p.lower().startswith(g.get("overlay_process", "gameoverlayui").lower()) for p in procs)
        changed = picture_change(i0, i1)
        self.s.call("key", env=self.eid, hwnd=w["hwnd"], key=g["overlay_key"], hold_ms=200)
        ok = ui and changed is not None and changed >= 0.05
        return self.step(9, "pass" if ok else "fail", t, overlay_process=ui, changed=changed,
                         files=self.storestate().get("overlay"),
                         reason="" if ok else "no overlay process or no visible change")

    def s8_cloud(self):
        t = time.monotonic()
        g = self.st["game"]
        if self.game_hwnd:
            self.s.call("close", env=self.eid, hwnd=self.game_hwnd)
            self.wait_for(g["window"], 60, gone=True)
        self.client_stop()
        cloud = [c for c in self.storestate().get("cloud", []) if str(c.get("app")) == str(g["id"])]
        if not g.get("cloud"):
            return self.step(8, "not_applicable", t, reason=f"{g['name']} keeps no cloud saves", cloud=cloud)
        if not cloud:
            return self.step(8, "fail", t, reason="no cloud state for the game after a graceful stop")
        if not self.o.cloud_verify:
            return self.step(8, "not_run", t, reason="graceful stop done; --cloud-verify checks the save in a second "
                             "fresh environment (a second sign-in)", cloud=cloud)
        first = (self.eid, self.drive_c)
        sub = Run.__new__(Run)
        sub.__dict__.update(self.__dict__)
        sub.card = {"steps": {}, "store": self.st["id"], "date": self.card["date"]}
        sub.write_out = False
        sub.dir = os.path.join(self.dir, "cloud-env")
        os.makedirs(sub.dir, exist_ok=True)
        try:
            for fn in (sub.s1_product, sub.s2_store, sub.s3_self_update, sub.s4_signin, sub.s5_game):
                if fn() not in OK:
                    return self.step(8, "fail", t, reason=f"second environment: {sub.card['steps']}"[:300], cloud=cloud)
            other = [c for c in sub.storestate().get("cloud", []) if str(c.get("app")) == str(g["id"])]
        finally:
            sub.client_stop()
            self.eid, self.drive_c = first
        same = bool(other) and other[0].get("change_number") == cloud[0].get("change_number")
        return self.step(8, "pass" if same else "fail", t, cloud=cloud, second=other,
                         reason="" if same else "the second environment does not see the same cloud change")

    def s10_cleanup(self, keep, score=True):
        """Always runs (also after a pause or an error); scored as step 10 only when it was asked for."""
        t = time.monotonic()
        errs, kept = [], None
        for e in list(self.envs):
            if keep and e == self.eid:
                kept = e
                continue
            ok, d, _ = self.s.cleanup_call("env_destroy", timeout=180, env=e)
            if not ok:
                errs.append(f"{e}: {json.dumps(d)[:120]}")
        found = []
        for root, _, files in os.walk(self.dir):
            found += account_files([os.path.relpath(os.path.join(root, f), self.dir) for f in files])
        on_bulk = self.dir.startswith("/Volumes/") or os.path.realpath(self.cv1.data_root()).startswith("/Volumes/")
        if kept:
            write_signed(self.cv1, self.st["id"], kept)
        why = [x for x in (", ".join(errs), found and "account files in the evidence",
                           on_bulk and "evidence or environments on a removable volume") if x]
        with open(os.path.join(self.dir, "envs.json"), "w") as f:
            json.dump(([kept] if kept else []) + [e.split(":")[0] for e in errs], f)
        if not score:
            return None
        return self.step(10, "fail" if why else "pass", t, kept_env=kept, destroy_errors=errs, account_files=found,
                         on_bulk_volume=on_bulk, reason="; ".join(why))


def steam_game(lm, g):
    """Our game entry over launchers.json's Steam game (its calibrated EULA probes), with appid set."""
    base = {}
    for L in lm.suite():
        if L["id"] == "steam":
            for v in (L.get("variants") or {}).values():
                if (v.get("game") or {}).get("appid") == int(g["id"]):
                    base = dict(v["game"])
    return {**base, **{k: v for k, v in g.items() if k not in ("install",)}, "appid": int(g["id"])}


def launchers_pin(lm, st):
    for L in lm.suite():
        if L["id"] == st.get("launchers_id", st["id"]) and L.get("sha256"):
            return L["sha256"]
    return None


def fetch_current(ins, lm):
    """The vendor's current installer (unpinned, decided 2026-11-09) into the scripts' cache, under its own hash."""
    d = lm.compat.vmshare.script_cache("dl", "customer-path")
    os.makedirs(d, exist_ok=True)
    name = installer_name(ins)
    tmp = os.path.join(d, f".{name}.{os.getpid()}.part")
    try:
        subprocess.run(["curl", "-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-time", "1800",
                        "-o", tmp, ins["url"]], check=True, timeout=1900)
        h = hashlib.sha256()
        with open(tmp, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
    except BaseException:
        if os.path.exists(tmp):
            os.remove(tmp)
        raise
    sha = h.hexdigest()
    sd = os.path.join(d, sha)
    os.makedirs(sd, exist_ok=True)
    path = os.path.join(sd, name)
    os.replace(tmp, path)
    return path, sha


def storestate_bin():
    exe = os.environ.get("VMMATE_STORESTATE_BIN") or os.path.join(ROOT, "target/release/vmmate-storestate")
    if not os.path.isfile(exe):
        subprocess.run([os.path.join(HERE, "with-lock.sh"), "light-build", "cargo", "build", "-q", "--release", "-p",
                        "vmmate-storestate"], cwd=ROOT, check=True, timeout=1800)
    return exe


def signed_path(cv1, store):
    return os.path.join(cv1.HOME, "customer-path", f"signed-{store}.json")


def write_signed(cv1, store, eid):
    with open(signed_path(cv1, store), "w") as f:
        json.dump({"env": eid, "store": store, "kept": int(time.time())}, f)


def cmd_run(argv):
    import argparse
    ap = argparse.ArgumentParser(prog="customer-path.py run")
    ap.add_argument("--store", required=True)
    ap.add_argument("--steps", default="1-10")
    ap.add_argument("--sitting", action="store_true", help="a person is there to sign in (display desktop)")
    ap.add_argument("--signed-env", help="an environment kept from a sitting, or 'auto': steps 3-10 run there")
    ap.add_argument("--keep", action="store_true", help="keep the signed-in environment for later unattended runs")
    ap.add_argument("--display", choices=("headless", "desktop"))
    ap.add_argument("--allow-desktop", action="store_true",
                    help="needed for --display desktop and --sitting (real Mac windows)")
    ap.add_argument("--signin-wait-min", type=int, default=45)
    ap.add_argument("--mac-steam", action="store_true")
    ap.add_argument("--cloud-verify", action="store_true")
    o = ap.parse_args(argv)
    o.display = o.display or ("desktop" if o.sitting else "headless")
    if o.display != "headless" and not o.allow_desktop:
        print(f"customer-path.py run: refusing to open windows on the Mac's screen (--display {o.display}"
              + (", from --sitting" if o.sitting else "") + "); --allow-desktop runs it anyway (a person at the Mac)",
              file=sys.stderr)
        return 2
    cfg = json.load(open(CONFIG))
    errs = check_config(cfg)
    if errs:
        print("\n".join(errs), file=sys.stderr)
        return 1
    st = next((x for x in cfg["stores"] if x["id"] == o.store), None)
    if not st:
        print(f"unknown store {o.store}; one of {[x['id'] for x in cfg['stores']]}", file=sys.stderr)
        return 1
    steps = parse_steps(o.steps)
    lm = _load("launchers", "launchers.py")
    os.environ.setdefault("VMMATE_WRITECOPY_COMPAT", "1")
    lm.compat.VMM = lm.vmm_path()
    if hasattr(lm.unitrun, "install_handlers"):
        lm.unitrun.install_handlers()
    try:
        storestate_bin()
    except subprocess.CalledProcessError as e:
        log(f"vmmate-storestate build: exit {e.returncode}")
        return PAUSED if e.returncode == PAUSED else 1
    run = Run(o, st, lm)
    rc = 0
    order = [(1, run.s1_product), (2, run.s2_store), (3, run.s3_self_update), (4, run.s4_signin), (5, run.s5_game),
             (6, run.s6_launch), (7, run.s7_update), (9, run.s9_overlay), (8, run.s8_cloud)]
    try:
        extra_env = (
            {"VMMATE_AGENT_INTERNET_TEST": "1"}
            if st.get("egress") in lm.VENDOR_EGRESS
            else None
        )
        run.s = lm.cv1.session("vmmate", os.path.join(run.dir, "mcp.err"), extra_env=extra_env)
        if o.signed_env:
            eid = o.signed_env
            if eid == "auto":
                eid = json.load(open(signed_path(lm.cv1, st["id"])))["env"]
            ok, envs, _ = run.s.call("env_list")
            e = next((x for x in (envs.get("envs") or []) if x.get("env") == eid), None) if ok else None
            if not e:
                raise RuntimeError(f"signed environment {eid} not found")
            run.eid, run.drive_c = eid, os.path.join(e["dir"], "drive_c")
            lm.note_accounts(run.drive_c)
            for n in (1, 2):
                run.step(n, "not_applicable", reason=f"--signed-env {eid} (made by a sitting)")
        for n, fn in order:
            if n not in steps or str(n) in run.card["steps"]:
                continue
            b = blocked_by(run.card, n)
            if b is not None:
                run.step(n, "blocked", reason=f"step {b} {STEPS[b]} did not pass")
                continue
            try:
                fn()
            except (lm.Paused, lm.unitrun.Stopped, lm.compat.SessionError):
                raise
            except Exception as e:  # noqa: BLE001  (this step fails, the rest is scored)
                run.step(n, "harness_error", reason=f"{type(e).__name__}: {e}"[:300])
    except (lm.Paused, lm.unitrun.Stopped) as e:
        log(f"paused: {e}")
        rc = PAUSED
    except Exception as e:  # noqa: BLE001
        log(f"harness error: {type(e).__name__}: {e}")
        run.card["error"] = f"{type(e).__name__}: {e}"[:300]
        rc = 1
    finally:
        try:
            if run.s is not None and run.s.broken:
                # a broken session cannot destroy anything: a fresh one does the clean-up
                try:
                    run.s.close()
                except Exception:  # noqa: BLE001
                    pass
                run.s = lm.cv1.session("vmmate", os.path.join(run.dir, "mcp-cleanup.err"))
            if run.s is not None:
                if run.eid:
                    run.cv1.stop_env(run.s, run.eid)
                signed = run.card["steps"].get("4", {}).get("status") == "pass"
                run.s10_cleanup(bool(o.signed_env) or (o.keep and signed), score=10 in steps)
        except Exception as e:  # noqa: BLE001  (the environments stay listed in envs.json)
            log(f"clean-up: {type(e).__name__}: {e}")
            run.card["cleanup_error"] = f"{type(e).__name__}: {e}"[:300]
        finally:
            run.gpu_drop()
            if run.s is not None:
                try:
                    run.s.close()
                except Exception:  # noqa: BLE001
                    pass
            run.save()
    print(json.dumps({"store": st["id"], "dir": run.dir, **grade(run.card)}))
    return rc


def cmd_report(_argv):
    import glob
    latest = {}
    for p in sorted(glob.glob(os.path.join(OUTDIR, "*.json"))):
        c = json.load(open(p))
        latest[c["store"]] = c
    print("\n".join(markdown(c) for _, c in sorted(latest.items())) or "no scorecards yet")
    return 0


def cmd_queue_wrapper(_argv):
    d = os.path.expanduser("~/.vmmate/work/customer-path")
    os.makedirs(d, exist_ok=True)
    p = os.path.join(d, "run.sh")
    with open(p, "w") as f:
        f.write(wrapper_text(ROOT))
    os.chmod(p, 0o755)
    print(p)
    return 0


def cmd_selftest(_argv):
    fails = []

    def check(cond, what):
        print(("ok   " if cond else "FAIL ") + what)
        if not cond:
            fails.append(what)

    check(parse_steps("1-4,6") == [1, 2, 3, 4, 6] and parse_steps("10") == [10], "step ranges")
    for bad in ("0", "3-11", "5-2"):
        try:
            parse_steps(bad)
            check(False, f"step range {bad} refused")
        except ValueError:
            check(True, f"step range {bad} refused")
    card = {"steps": {"1": {"status": "pass"}, "2": {"status": "pass"}, "3": {"status": "fail"}}}
    check(blocked_by(card, 4) == 3 and blocked_by(card, 3) is None and blocked_by(card, 7) == 5, "blocked_by")
    card["steps"]["6"] = {"status": "missing_feature", "client": {"verdict": "renders"}}
    check(blocked_by(card, 9) is None, "a missing Mac launcher does not block the overlay")
    card["steps"]["6"]["client"]["verdict"] = "blank_black"
    check(blocked_by(card, 9) == 6, "a game that did not render blocks the overlay")
    full = {"steps": {str(n): {"status": "pass"} for n in STEPS}}
    full["steps"]["7"] = {"status": "not_applicable"}
    check(grade(full)["customer_ready"] and grade(full)["passed"] == 10, "N/A counts as passed")
    full["steps"]["6"] = {"status": "missing_feature"}
    g = grade(full)
    check(not g["customer_ready"] and g["counts"].get("missing_feature") == 1, "a missing feature is not ready")
    check(not grade({"steps": {}})["customer_ready"], "an empty run is not ready")
    px = {(10, 10): (71, 191, 255)}

    def get(x, y):
        return px.get((x, y), (255, 255, 255))
    pr = [[10, 10, [70, 190, 255], 4]]
    check(probes_match(get, (100, 50), [100, 50], pr), "probe match")
    check(not probes_match(get, (100, 50), [200, 50], pr), "wrong size: no press")
    check(not probes_match(get, (100, 50), None, [[10, 10, [0, 0, 0], 4]]), "wrong colour: no press")
    check(not probes_match(get, (100, 50), None, []), "no probes: never a blind press")
    check(not probes_match(get, (100, 50), None, [[500, 10, [0, 0, 0], 4]]), "probe outside the image")
    check(probes_match(get, (100, 50), None, [[0.1, 0.2, [70, 190, 255], 4]]), "fractional probe")
    check(click_point([0.5, 0.5], (200, 100)) == (100, 50) and click_point([30, 40], (200, 100)) == (30, 40), "click point")
    check(installer_verdict("a", None)["client_changed"] is None and installer_verdict("a", "b")["client_changed"]
          and not installer_verdict("a", "a")["client_changed"], "installer verdict")
    check(account_files(["s3.png", "x/config/loginusers.vdf", "ssfn123", "a\\Battle.net.config", "log.txt"])
          == ["x/config/loginusers.vdf", "ssfn123", "a\\Battle.net.config"], "account files found")
    cfg = json.load(open(CONFIG))
    errs = check_config(cfg)
    check(not errs, "tests/compat/customer-path.json is valid" + (f": {errs}" if errs else ""))
    check({s["id"] for s in cfg["stores"]} >= {"steam", "battlenet", "epic", "gog", "ea"}, "five stores configured")
    blind = {"stores": [{"id": "x", "name": "X", "exe": "a", "windows": {"main": "("}, "installer": {"url": "http://x"},
                         "game": {"id": 1, "name": "n", "window": "w",
                                  "install": {"actions": [{"press": {"window": "w", "probes": [[1, 1, [0, 0, 0], 1]]}}]}}}]}
    e = check_config(blind)
    check(any("https" in x for x in e) and any("blind" in x for x in e) and any("windows.main" in x for x in e),
          "config refuses http, blind presses, bad regexes")
    md = markdown({"store": "steam", "date": "d", "steps": {"1": {"status": "pass", "reason": "a|b"}}})
    check("| 1 | product | pass |" in md and "a/b" in md and "| 10 | clean-up | not_run |" in md, "markdown scorecard")
    w = wrapper_text("/repo")
    check(w.startswith("#!/bin/bash") and "python3 -I /repo/scripts/customer-path.py run \"$@\"" in w
          and not re.search(r"[;&|`<>]", w.split("\n", 3)[-1]), "queue wrapper")
    a = (2, 1, bytes([0, 0, 0, 0, 0, 0]))
    b = (2, 1, bytes([0, 0, 0, 200, 200, 200]))
    check(picture_change(a, b) == 0.5 and picture_change(a, a) == 0.0 and picture_change(a, None) is None,
          "picture change")
    check(ntpath_base("C:\\Program Files (x86)\\Steam\\steam.exe") == "steam.exe", "exe name")
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    for argv in (["--store", "steam", "--sitting"], ["--store", "steam", "--display", "desktop"]):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            rc = cmd_run(argv)
        check(rc == 2 and "refusing" in err.getvalue(), f"run {' '.join(argv)} without --allow-desktop: refused (2)")
    pc = public({"steps": {"3": {"window": "Steam - persona", "status": "pass", "seen": ["x"], "shot": {"kind": "r"}}}})
    check(pc == {"steps": {"3": {"status": "pass", "shot": {"kind": "r"}}}}, "window titles stay out of the docs copy")
    check(any("plain name" in x for x in check_config({"stores": [{"id": "y", "name": "Y", "exe": "a",
                                                                    "windows": {"main": "a"},
                                                                    "installer": {"url": "https://x/"}}]})),
          "an installer URL without a file name is refused")
    print("selftest:", "FAIL" if fails else "PASS")
    return 1 if fails else 0


def main(argv):
    cmds = {"run": cmd_run, "report": cmd_report, "queue-wrapper": cmd_queue_wrapper, "selftest": cmd_selftest}
    if not argv or argv[0] not in cmds:
        print(__doc__)
        return 2
    return cmds[argv[0]](argv[1:])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
