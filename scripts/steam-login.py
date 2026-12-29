#!/usr/bin/env python3
"""One command for interactive Steam sign-in (docs/designs/steam.md, "Login").

    python3 -I scripts/steam-login.py [--base steam-prelogin2] [--env ID] [--snapshot steam-founder]
                                      [--view-only]

It starts a controller (`vmmate mcp`) for the reference engine (vmm5, which has the Steam
patches 0034/0035/0038/0039; VMMATE_WINE_APP overrides it), creates a Steam environment
from the private pre-login base (egress "steam": Valve hosts only, logged), launches the Steam
client headless (winemagic) and presents it (`present`): Steam's own windows appear on the Mac
as real windows, and the user types their account name, password and Steam Guard code into
Steam's own sign-in window, or scans its QR code with the Steam Mobile App. The keystrokes go
from the presenter straight to the environment's input pump; this script and the controller
never see them, and nothing records them.

--view-only: no presenter; a read-only page (a local HTML file reloading the latest frame every
2 s, no socket or port) for the QR code only.

When Steam's main window replaces the sign-in window the script reports it. Ctrl-C (or
`kill <pid>`) stops the environment cleanly (Steam keeps its session inside the environment's
prefix); with --snapshot NAME the signed-in environment is frozen as a private base (never
committed or shared) that later runs clone. The environment itself is kept (env_destroy
removes it).
"""
import argparse
import base64
import json
import os
import signal
import subprocess
import sys
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME = os.environ.get("VMMATE_HOME", os.path.expanduser("~/.vmmate"))
VMM = os.environ.get("VMM", os.path.join(ROOT, "target/release/vmmate"))
ENGINE = os.environ.get("VMMATE_WINE_APP",
                        os.path.join(HOME, "engines/wine-arm64x-wow-ref1/Wine.app"))
STEAM = "C:\\Program Files (x86)\\Steam\\steam.exe"
# CEF without GPU compositing (the GPU path renders black under this engine); CM connections
# over WebSockets only (a UDP CM, denied by the sandbox, costs 8 s and fails the first QR).
STEAM_ARGS = ["-cef-disable-gpu", "-cef-disable-gpu-compositing", "-websocket"]
PAGE = """<!doctype html><meta charset="utf-8"><meta http-equiv="refresh" content="2">
<title>Steam login view</title>
<style>body{margin:0;background:#111;color:#ccc;font:14px -apple-system,sans-serif}
p{padding:8px 12px;margin:0}img{display:block;margin:0 auto}</style>
<p>Read-only view of the Steam environment (reloads every 2 s). Sign in with the QR code:
Steam Mobile App, then approve on the phone.</p>
<img src="screen.png" alt="Steam screen">
"""


class Mcp:
    def __init__(self):
        env = dict(os.environ, VMMATE_WINE_APP=ENGINE)
        self.p = subprocess.Popen([VMM, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True, env=env)
        self.n = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": "steam-login", "version": "2"}})

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method,
                                       "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def call(self, tool, args, ok=True):
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        if r.get("isError") and ok:
            sys.exit(f"{tool}: {json.dumps(r.get('structuredContent'))[:500]}")
        return r

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=120)


def titles(m, env):
    r = m.call("windows", {"env": env}, ok=False)
    return [w.get("title") or "" for w in (r.get("structuredContent") or {}).get("windows", [])]


def _interrupt(*_):
    raise KeyboardInterrupt


def main():
    # Ctrl-C, or `kill <pid>` of this script, stops the environment cleanly.
    signal.signal(signal.SIGINT, _interrupt)
    signal.signal(signal.SIGTERM, _interrupt)
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--base", default="steam-prelogin2")
    ap.add_argument("--env", help="reuse this Steam environment instead of creating one")
    ap.add_argument("--snapshot", help="after sign-in and Ctrl-C, freeze the environment as this private base")
    ap.add_argument("--view-only", action="store_true", help="read-only QR view instead of real windows")
    ap.add_argument("--no-open", action="store_true", help="(--view-only) do not open the page")
    a = ap.parse_args()

    m = Mcp()
    env = a.env
    if not env:
        r = m.call("env_create", {"base": a.base, "egress": "steam"})
        env = r["structuredContent"]["env"]
    print(f"environment {env} (egress log: {HOME}/egress/{env}/egress.jsonl)", flush=True)
    m.call("launch", {"env": env, "exe": STEAM, "args": STEAM_ARGS, "ready_ms": 30000})
    view = os.path.join(HOME, "egress", env, "view")
    if a.view_only:
        os.makedirs(view, exist_ok=True)
        with open(os.path.join(view, "index.html"), "w") as f:
            f.write(PAGE)
    print("waiting for Steam's sign-in window...", flush=True)
    shown, seen_signin, signed_in = False, False, False
    try:
        while True:
            t = titles(m, env)
            if "Sign in to Steam" in t:
                seen_signin = True
            if not shown and seen_signin and not a.view_only:
                r = m.call("present", {"env": env})
                print(f"Steam's sign-in window is on screen (presenter pid "
                      f"{r['structuredContent']['presenter_pid']}). Ctrl-C to stop.", flush=True)
                shown = True
            if a.view_only:
                r = m.call("screenshot", {"env": env, "full": True}, ok=False)
                png = next((c["data"] for c in r.get("content", []) if c.get("type") == "image"), None)
                if png:
                    tmp = os.path.join(view, ".screen.png")
                    with open(tmp, "wb") as f:
                        f.write(base64.b64decode(png))
                    os.replace(tmp, os.path.join(view, "screen.png"))
                    if not shown:
                        if not a.no_open:
                            subprocess.run(["open", os.path.join(view, "index.html")], check=False)
                        print(f"view: {view}/index.html (Ctrl-C to stop)", flush=True)
                        shown = True
            # Signed in: the sign-in window was up and has gone, and a Steam window remains
            # (before sign-in the bootstrapper's update window is also titled "Steam").
            if seen_signin and not signed_in and "Sign in to Steam" not in t \
                    and any(x.startswith("Steam") for x in t):
                signed_in = True
                print("the sign-in window has gone and Steam's main window is up: signed in. Ctrl-C to stop.", flush=True)
            time.sleep(2)
    except KeyboardInterrupt:
        print("\nstopping the environment (Steam keeps its session in the prefix)...", flush=True)
    if a.snapshot and signed_in:
        r = m.call("base_snapshot", {"env": env, "name": a.snapshot})
        print(f"private base {a.snapshot}: {r['structuredContent']}")
    else:
        m.call("stop", {"env": env}, ok=False)
    m.close()
    print(f"kept environment {env}; relaunch with --env {env}")


if __name__ == "__main__":
    main()
