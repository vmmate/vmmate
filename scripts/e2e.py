#!/usr/bin/env python3 -I
"""L3/L5 acceptance scenarios on the open-Wine engine, stdlib only.

Scenarios:
  fixture      Mac-built test app (eng review D6): install -> launch -> drive -> assert.
  recipe-sample  Acceptance test through a recipe on Sample Settings (`vmmate-fixture.exe`
               installed as `sample-settings.exe`): `vmmate recipe run <sample-set.toml>` sets
               brightness 213 -> 214 on a synthetic `.vmset`; asserted independently: original
               sha256 unchanged, output bytes match an independently built `.vmset`, read back
               in a fresh environment, Rule 1/Rule 2/GUI verdicts and labelled dependents,
               run.json without the owner tag.
  recipe-sample-known-bad  Truncated and corrupt `.vmset` copies are refused by the recipe with
               nothing written next to the file.
  reaper       D5/D14: kill -9 the controller mid-run; the next start reaps the run.
  recipe-sample-session  A multi-change session through the recipe (design 3C): 215, then 0
               (unticks "Use schedule", a declared dependent) into one session file; read back
               independently in a fresh environment.
  serial       a pty as COM3: enumeration (incl. WMI, 64- and 32-bit), I/O, detach.
  d3d11        VMMate's own Direct3D 11 (crates/vmmate-d3d): device + swap chain created
               through vmmate_d3d.dll, clear presented into the window's winemagic frame,
               exact colour on screen (headless).
  d3d11-draw   M2: a triangle drawn through VMMate's Direct3D 11 and executed on Metal by
               winemagic's GPU executor; exact colours inside and around it (headless).
  d3d9-draw    VMMate's own Direct3D 9 (docs/designs/d3d9-metal.md) on the Metal executor:
               a pre-transformed fan, a point-sampled texture through the fixed function,
               vs_2_0/ps_2_0 shaders and an indexed draw, one per quadrant; exact colours.
  d3d9-draw-nonx  d3d9-draw with the 32-bit fixture's NX_COMPAT flag cleared (old games: Wine
               maps every view executable; the frame must still reach the screen).
  ddraw-draw   DirectDraw 7 + Direct3D 7 on vmmate's Direct3D 9 (`ddraw: "vmmate"`, 32-bit fixture):
               a D3D7 quad, a texture surface, a colour fill and a colour-keyed BltFast on a 3D
               back buffer Blt to a clipped windowed primary; exact colours per quadrant.
  d3d11-compute  Compute shaders and UAVs: a checkerboard written by a compute shader and a
               triangle whose vertex buffer a compute shader wrote, exact colours on screen;
               a DispatchIndirect + UAV clear read back word-exact; dispatch cost in-app.
  d2d-effects  Direct2D effect graphs (docs/designs/d2d-effects.md): a built-in chain (flood,
               Gaussian blur, colour matrix, composite) and an app effect with its own pixel
               shader, drawn offscreen and read back against vmmate-d2dfx's CPU reference.
               With VMMATE_D2D=fx (the default since pdn1) every pixel within 3/255; without it Wine's
               d2d1 draws nothing (fixture exit 2), reported as the A side.
  d2d-geom    Direct2D geometry booleans (CombineWithGeometry, Outline, Widen) through vmmate-d2dgeom: with
               VMMATE_D2D=ours|fx (default fx) every area and figure count matches; VMMATE_D2D=0, E_NOTIMPL (exit 2), the A side.
  wic-info    WIC component info Paint.NET's image load needs: IWICPixelFormatInfo::GetColorContext gives an
               EXIF sRGB colour context for BGRA/PBGRA/RGB24/Gray8/RGBA64 (engine lane patch
               windowscodecs-pixel-format-color-context; stock Wine: E_NOTIMPL, exit 2, which fails).
  dcomp       Windows.UI.Composition as Paint.NET 5 uses it (fixture --dcomp): CompositorController, composition
               swap chains shown through a DesktopWindowTarget's sprite visual; needs dcomp on (default)
               (else Wine's stub, exit 2, the A side).
  d2d-rt      Direct2D's factory render targets with Wine's d3d11 in the process (no d3d11 named):
               a WIC bitmap target, a device context of its ID2D1Device and a DC render target,
               each cleared and filled, pixels read back in-app. With VMMATE_D2D=ours (or fx,
               forwarded; engine patch d2d1-factory-device-on-vmmate-d3d11) d2d1's device is vmmate's Direct3D 11: exact colours
               required; without it wined3d has no device on Apple Silicon (fixture exit 2), the A side.
  xproc       Cross-process drawing (Chromium/Electron's GPU process): a child process
               blits into the fixture's window through GetDC; both halves must be on screen
               with exact colours after the owner repaints its frame (headless, winemagic).
  busy         A window whose UI thread blocks right after showing it (OBS's start-up
               network polls): `windows` must report it hung while its client is
               unpainted, then not hung with the exact colour once the thread paints.
  tray         Notification area: the fixture adds an icon (Shell_NotifyIcon, version 4);
               it must be drawn in a visible Shell_TrayWnd, a click must reach the owner as
               WM_LBUTTONDOWN/UP + NIN_SELECT, and the tray must hide once the icon is gone.
  installer    D5: the fixture's licence-free stand-in installer, hash-pinned, runs with
               display "desktop": its dialog must be an on-screen macOS window; Yes installs.
  loopback     G2/G3: the environment's private loopback (TCP/UDP on 127.0.0.1/::1 between its own
               processes, 64- and 32-bit), its own host name without DNS; a second environment and
               the host's loopback services stay unreachable; the profile still allows no IP.
  fixture-desktop  the fixture with display "desktop" (winemac) on the product's
               default services (rust-desktop): launch stays up, the app answers, an on-screen
               macOS window (gpu-tests).
  d3d11-desktop  the d3d11-draw triangle in a visible desktop (winemac) window: Presents
               reach the macOS window (GDI path); pixels of the real window checked.
  gl-desktop   the fixture's legacy, core and fixed-function GL modes in a desktop
               (winemac) window: the window's default framebuffer exists and reads back the
               drawn colours (the sandbox must let the GL drawable's IOKit client open; gpu-tests).
  vk-desktop   gfx-v2: the fixture's --vk swapchain (cleared red) on display "desktop" through the
               presenter, FIFO and IMMEDIATE: the window's frame and the presenter's Mac window show
               red, not black (Vulkan presents reach winemagic's frame; gpu-tests). gfx-v3: also
               RGB10A2, BGR10A2 and RGBA16F swapchains (cleared orange; FIFO), converted to the
               frame's 8-bit pixels; gfx-v3b: RGBA16F of the sRGB colour space as stored, of
               VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT sRGB-encoded. VK_DESKTOP_MODES limits
               the runs (e.g. "fifo,immediate-rgba16f-linear").
  gl-presented gfx-v2: the fixture's GL modes (legacy, core, MSAA, single-buffered) on display
               "desktop" through the presenter: the frame and the presenter's Mac window show the
               drawn colour (gpu-tests).
  popups       200 owned popups created/resized/destroyed; the last one shows only its
               own colour after three resizes (private popup surfaces, no stale pixels).
  clipboard    Device grants (design 1.5): the Mac clipboard only with the grant (Mac to Windows by default,
               both ways with "both"), copy and paste inside the environment always; revoke ends it. Replaces the
               Mac clipboard's text while it runs (restored at the end).
  controllers  Device grants (design 1.5): DirectInput/winmm/XInput list no controller without the grant; with it
               they answer and no built-in HID device is asked for (services rust-gamepads).
  fg-input     Foreground input (games-steam.md finding 2): the fixture's --fg-input window, behind a
               decoy that holds the foreground, acts on input only while foreground; `key` and `click`
               activate it and its WM_KEYDOWN, raw input, DirectInput (foreground and background devices)
               and GetAsyncKeyState all see them; `focus: false` changes nothing.
  launch-adopt  A launch right after an MCP env_reset adopts the pre-booted session (session.mode
               "adopted"); a trace (key) or a run that used the session means the cold path; a run
               joins the adopted app; stop leaves no process, session log or marker.
  A launcher (the fixture named steam.exe) launched while an idle warm
               session exists writes its game's AppDefaults at once (launcher_children "written").
  server-log   the wineserver's start line reaches the engine log of a cold run, the
               first run of a pre-booted session (once: not the next warm run's), a cold and an
               adopted launch; nothing in the server directory's wineserver.log; the program's
               stderr stays its own (needs an engine with VMMATE_KEEP_STDERR).
  read-text    agent-ux-findings.md gap 3: `read_text` reads the fixture's windowless painted text
               (DrawTextW, TextOutA, a back buffer) in each fixture build (arm64, x64, x86).
  run-stderr   gaps 6 and 7: `run` returns the program's own stderr apart from its output and Wine's
               messages (cold, warm, next to a live app; needs an engine with VMMATE_STDERR_FD) and
               `stdin` answers a prompt.
  log-cap      With VMMATE_RUN_LOG_CAP_MB=4: a heavily traced run's engine.log stays under the cap
               (start, marker, latest lines; valid text) and SteamIDs/JWTs are masked in it and in stderr.
  agent-recipe  docs/agents/recipe-v1.md through MCP, call for call: env_create, the pinned Inkscape MSI
               installed (msiexec /qn), a seeded drawing exported to PNG by Inkscape's CLI (run), the PNG
               collected and checked by scripts/recipe-check-inkscape.py (never by the app); recipe-trace.json
               (calls, timings, run_log on a failure) and verdict.json in the output folder.
  gl           OpenGL presentation: the fixture's legacy and 3.2 core-profile windows
               must reach the screen with the exact colours drawn, and `screenshot` must see
               them (falls back to the real macOS window; needs Screen Recording permission).


Build on the Mac -> install into a fresh environment -> launch -> drive like an agent
(set_text, click) -> assert (get_text) -> screenshot -> collect artifact -> stop.
Talks to one long-lived `vmmate mcp` session, exactly like Claude Code does.

Needs a base made by the same engine (default win64-ref1-full): `vmmate call base_create '{"name":"win64-ref1-full"}'`.
Usage: VMMATE_WINE_APP=<Wine.app> scripts/e2e.py [fixture|recipe-sample] [base]
Exit 0 only if every assertion passed. The environment is always destroyed.
"""
import base64
from contextlib import contextmanager
import hashlib
import json
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import vmshare  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# VMMATE_BIN: another controller build, e.g. the packaged vmmate.app/Contents/MacOS/vmmate
# (scripts/package.sh simulate).
# `call` runs in-process here: no resident controller is left behind (call-forwarding.md)
os.environ.setdefault("VMMATE_CALL_FORWARD", "0")
# e2e checks drive_c/vmmate/d3d.log (vmmate_d3d_ran)
if "VMMATE_D3D_DIAG" not in os.environ:
    os.environ["VMMATE_D3D_DIAG"] = "1"
# its frame_stats checks read native FPS: no title profile's performance mode (docs/designs/perfmode.md)
os.environ["VMMATE_PERFMODE"] = "0"
VMM = os.environ.get("VMMATE_BIN") or os.path.join(ROOT, "target/release/vmmate")


# Native engines by default (2026-10-16 native-only directive): VMMATE_WINE_APP, else the native
# reference engine (ref1, else the dev WoW64 engine); Rosetta engines only when named explicitly.
if not os.environ.get("VMMATE_WINE_APP"):
    os.environ["VMMATE_WINE_APP"] = next(
        (p for p in (os.path.expanduser(f"~/.vmmate/engines/{n}/Wine.app")
                     for n in ("wine-arm64x-wow-ref1", "wine-arm64x-wow-dev")) if os.path.isdir(p)),
        os.path.expanduser("~/.vmmate/engines/wine-arm64x-wow-ref1/Wine.app"))


def _engine_arch():
    """The engine's manifest "arch" (VMMATE_WINE_APP): "arm64" for a native arm64 engine
    (docs/designs/arm64-wine.md), whose fixture is the aarch64-windows build and which has no
    32-bit side yet (scenarios skip their 32-bit halves)."""
    app = os.environ.get("VMMATE_WINE_APP")
    try:
        with open(os.path.join(app, "Contents/Resources/vmmate-engine.json")) as f:
            return json.load(f).get("arch", "x86_64")
    except (OSError, TypeError, ValueError):
        return "x86_64"


ARCH = _engine_arch()
FIX = os.environ.get("VMMATE_FIXTURE") or os.path.join(
    ROOT, "target", "aarch64-pc-windows-gnullvm" if ARCH == "arm64" else "x86_64-pc-windows-gnu",
    "release/vmmate-fixture.exe")
# the x64 build, for x64-process checks on a native arm64 engine (crash reports' x64 view)
FIX64 = os.environ.get("VMMATE_FIXTURE64") or os.path.join(
    ROOT, "target", "x86_64-pc-windows-gnu", "release/vmmate-fixture.exe")
SCENARIO = sys.argv[1] if len(sys.argv) > 1 else "fixture"
# url-broker-oauth (U3): the broker's test profile exists only in a debug controller (or one built
# with --features vmmate-urlbroker/test-profile, named by VMMATE_BIN), under both switches, set
# here before any controller starts.
URL_BROKER_TEST_PORT = int(os.environ.get("VMMATE_URL_BROKER_TEST_PORT") or 47820)
if SCENARIO == "url-broker-oauth":
    if not os.environ.get("VMMATE_BIN"):
        VMM = os.path.join(ROOT, "target/debug/vmmate")
    os.environ.update({"VMMATE_URL_BROKER": "1", "VMMATE_URL_BROKER_TEST": "1",
                       "VMMATE_URL_BROKER_TEST_PORT": str(URL_BROKER_TEST_PORT)})
BASE = sys.argv[2] if len(sys.argv) > 2 else "win64-ref1-full"
# Run records live in the controller's home (VMMATE_HOME).
RUNS = os.path.join(os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate"), "runs")
OUT = tempfile.mkdtemp(prefix="vmmate-e2e-fixture.")
# d3d9-draw-desktop reads back what the presenter's layer shows: the presenter's test-hooks build
# (check.sh "build present test-hooks") with VMMATE_PRESENT_DUMP, set before the controller starts.
PRESENT_HOOKS = os.path.join(ROOT, "target/hooks/release/vmmate-present")
if SCENARIO == "d3d9-draw-desktop":
    os.environ.setdefault("VMMATE_PRESENT", PRESENT_HOOKS)
    os.environ["VMMATE_PRESENT_DUMP"] = os.path.join(OUT, "present-dump")


class Fail(Exception):
    pass


class Session:
    def __init__(self):
        self.p = subprocess.Popen([VMM, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=open(os.path.join(OUT, "mcp.err"), "w"), text=True)
        self.n = 0
        self.log = open(os.path.join(OUT, "mcp.jsonl"), "w")
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": "e2e", "version": "0"}})

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        self.log.write(line)
        return json.loads(line)

    def call(self, tool, args, allow_error=False):
        vmshare.share_for(VMM, tool, args)
        t = time.monotonic()
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        ms = (time.monotonic() - t) * 1000
        print(f"  {tool:<18} {ms:7.0f} ms  {'ERROR' if r['isError'] else 'ok'}")
        if r["isError"] and not allow_error:
            raise Fail(f"{tool}: {json.dumps(r['structuredContent'])[:600]}")
        return r

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=60)


def cli(tool, args):
    out = subprocess.run([VMM, "call", tool, json.dumps(args)], capture_output=True, text=True)
    return json.loads(out.stdout or "{}")


def scenario_fixture(s, E):
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, ready_ms=4000))
    wins = s.call("windows", E())["structuredContent"]["windows"]
    main_w = next((w for w in wins if w["title"] == "vmmate fixture"), None)
    if not main_w:
        raise Fail(f"fixture window not found in {wins}")
    ctl = {c["ctrl_id"]: c["hwnd"] for c in s.call("controls", E(hwnd=main_w["hwnd"]))["structuredContent"]["controls"]}
    text = f"hello from claude code {random.randint(1000, 9999)}"
    s.call("set_text", E(hwnd=ctl[101], text=text))
    # sync: returns once the app has handled the click, so the label is read without a sleep.
    clicked = s.call("click", E(hwnd=ctl[102], x=10, y=10, sync=True))["structuredContent"]
    if not (clicked.get("sync") or {}).get("idle"):
        raise Fail(f"click sync did not report idle: {clicked}")
    got = s.call("get_text", E(hwnd=ctl[103]))["structuredContent"]["text"]
    if got != f"echo: {text}":
        raise Fail(f"label is {got!r}, expected {'echo: ' + text!r}")
    print(f"  ASSERT ok: label == 'echo: {text}'")
    # A key chord: the app must see the modifiers held while it processes the key (its loop
    # logs GetKeyState) and TranslateMessage must make Ctrl+Shift+E the control char 0x05.
    s.call("key", E(hwnd=main_w["hwnd"], key="ctrl+shift+e"))
    keys = s.call("collect_artifacts", E(paths=["C:\\vmmate\\keys.log"]))["structuredContent"]["artifacts"][0].get("text") or ""
    if "down vk=0x45 ctrl=1 alt=0 shift=1" not in keys or "char 0x05" not in keys:
        raise Fail(f"ctrl+shift+e not seen with its modifiers: {keys!r}")
    print("  ASSERT ok: ctrl+shift+e arrived with ctrl and shift held (char 0x05)")
    shot = s.call("screenshot", E(hwnd=main_w["hwnd"]), allow_error=True)
    if not shot["isError"]:
        png = base64.b64decode(shot["content"][1]["data"])
        path = os.path.join(OUT, "fixture.png")
        open(path, "wb").write(png)
        sc = shot["structuredContent"]
        print(f"  screenshot {sc['width']}x{sc['height']} -> {path}")
    else:
        print(f"  screenshot unavailable: {shot['structuredContent']['error']['message']}")
    # `run` next to the live GUI: it joins the environment (reads what the app wrote) and the
    # app keeps running; a thread suspension (wineserver -> thread signal) works in it.
    r = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", "type C:\\vmmate\\fixture.log"]))["structuredContent"]
    if not r.get("joined") or text not in r["output"]:
        raise Fail(f"run next to the app: joined={r.get('joined')} output={r['output']!r}")
    # VMMATE_E2E_NO_SUSPEND=1 skips this step (known gap: the i686 fixture's --suspend hangs under
    # VMMate's i386 emulator on the native arm64 engine, unhardened dev engine included).
    if os.environ.get("VMMATE_E2E_NO_SUSPEND") == "1":
        print("  SKIP SuspendThread/GetThreadContext (VMMATE_E2E_NO_SUSPEND=1)")
    else:
        r = s.call("run", E(exe=exe, args=["--suspend"], timeout_ms=20000))["structuredContent"]
        if r["exit_code"] != 0:
            raise Fail(f"SuspendThread/GetThreadContext in a joined run: exit {r['exit_code']}")
    if s.call("get_text", E(hwnd=ctl[103]))["structuredContent"]["text"] != f"echo: {text}":
        raise Fail("the app did not survive the runs next to it")
    print("  ASSERT ok: runs joined the live app's environment; it kept running")
    art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\fixture.log"]))["structuredContent"]["artifacts"][0]
    if text not in open(art["saved"]).read():
        raise Fail("fixture.log does not contain the typed text")
    print("  ASSERT ok: fixture.log contains the text")
    st = s.call("status", E())["structuredContent"]["status"][0]
    print(f"  status: state={st.get('state')} procs={st.get('processes_in_group')} rss={st.get('rss_bytes_in_group')} gaps={st.get('gaps')}")
    stop = s.call("stop", E())["structuredContent"]
    if not stop.get("quiesced"):
        raise Fail(f"not quiesced after stop: {stop}")


def find(s, E, title=None, cls=None):
    for w in s.call("windows", E())["structuredContent"]["windows"]:
        if (title is None or title in w["title"]) and (cls is None or w["class"] == cls):
            return w
    return None


def wait_for(s, E, title=None, cls=None, gone=False, tries=20):
    for _ in range(tries):
        w = find(s, E, title, cls)
        if bool(w) != gone:
            return w
        time.sleep(0.5)
    raise Fail(f"window title={title!r} cls={cls!r} {'still open' if gone else 'never appeared'}")


def controls(s, E, hwnd):
    return s.call("controls", E(hwnd=hwnd))["structuredContent"]["controls"]


def press(s, E, dialog, label):
    btn = next((c for c in controls(s, E, dialog["hwnd"]) if c["title"] == label), None)
    if not btn:
        raise Fail(f"no {label!r} button in {dialog['title']!r}")
    s.call("click", E(hwnd=btn["hwnd"], x=5, y=5))


def file_dialog(s, E, path):
    dlg = wait_for(s, E, cls="#32770")
    cl = controls(s, E, dlg["hwnd"])
    edit = next(c for c in cl if c["class"] == "Edit" and c["ctrl_id"] == 1152)
    ok = next(c for c in cl if c["class"] == "Button" and c["ctrl_id"] == 1)  # Open / Save
    s.call("set_text", E(hwnd=edit["hwnd"], text=path))
    s.call("click", E(hwnd=ok["hwnd"], x=5, y=5))
    wait_for(s, E, cls="#32770", gone=True)


def wait_field(s, E, hwnd, label, tries=20):
    """Poll find() until the labelled field exists (pages load asynchronously)."""
    for _ in range(tries):
        m = s.call("find", E(hwnd=hwnd, label=label))["structuredContent"]["matches"]
        if m:
            return m[0]["field"]["hwnd"]
        time.sleep(0.5)
    raise Fail(f"no field labelled {label!r} appeared")


SAMPLE_SETTINGS_EXE = "C:\\Program Files\\Sample Settings\\sample-settings.exe"
SAMPLE_RECIPE_FIXTURE = os.path.join(ROOT, "crates/vmmate/tests/fixtures/recipe/sample-set.toml")
SAMPLE_OWNER = "XX0000TEST0"
SAMPLE_SCHEMA = b"brightness:u16;schedule:u16,u16;contrast:u16"


def _fnv1a32(data):
    """Independent FNV-1a 32-bit checksum for `.vmset` sections."""
    h = 0x811C9DC5
    for b in data:
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h


def _vmset_section(name, payload):
    hdr = name.encode("ascii").ljust(8, b"\x00") + struct.pack("<I", len(payload))
    body = hdr + payload
    return body + struct.pack("<I", _fnv1a32(body))


def _build_vmset(brightness=213, schedule_start=600, schedule_end=1800, contrast=50,
                 save_time=0x1122334455667788, model=7, owner=SAMPLE_OWNER):
    """Build a `.vmset` file independently of the Rust code."""
    ver = b"1.0"
    owner_b = owner.encode("ascii")
    hdr = (struct.pack("<H", len(ver)) + ver + struct.pack("<I", model)
           + struct.pack("<H", len(owner_b)) + owner_b)
    vals = (struct.pack("<QHHHH", save_time, brightness, schedule_start, schedule_end, contrast)
            + bytes(range(1, 49)))
    return (b"VMMSET\x00\x01"
            + _vmset_section("HEADER", hdr)
            + _vmset_section("SCHEMA", SAMPLE_SCHEMA)
            + _vmset_section("VALUES", vals))


def _vmset_read(data):
    """Independently parse a `.vmset` file and return (brightness, sched_start, sched_end, owner)."""
    if len(data) < 8 or data[:8] != b"VMMSET\x00\x01":
        raise Fail("invalid .vmset magic")
    off = 8
    owner = None
    values = None
    while off < len(data):
        if off + 12 > len(data):
            raise Fail("truncated .vmset section header")
        name = data[off:off + 8].rstrip(b"\x00").decode("ascii")
        plen = struct.unpack_from("<I", data, off + 8)[0]
        pend = off + 12 + plen
        if pend + 4 > len(data):
            raise Fail(f"truncated .vmset section {name}")
        want_csum = struct.unpack_from("<I", data, pend)[0]
        if _fnv1a32(data[off:pend]) != want_csum:
            raise Fail(f"checksum mismatch in .vmset section {name}")
        payload = data[off + 12:pend]
        if name == "HEADER":
            vlen = struct.unpack_from("<H", payload, 0)[0]
            olen = struct.unpack_from("<H", payload, 2 + vlen + 4)[0]
            owner = payload[2 + vlen + 6:2 + vlen + 6 + olen].decode("ascii")
        elif name == "VALUES":
            _, brightness, sched_start, sched_end, _ = struct.unpack_from("<QHHHH", payload, 0)
            values = (brightness, sched_start, sched_end)
        off = pend + 4
    if values is None or owner is None:
        raise Fail(".vmset missing HEADER or VALUES")
    return (*values, owner)


@contextmanager
def _sample_recipe_env(s):
    """Snapshot a temporary base with Sample Settings installed and write a matching recipe TOML in OUT."""
    base_name = f"e2e-setup-{os.getpid()}-{random.randint(1000, 9999)}"
    if os.path.exists(os.path.join(_bases_root(), base_name)):
        raise Fail(f"base {base_name} already exists")
    setup_env = s.call("env_create", {"base": BASE})["structuredContent"]["env"]
    try:
        try:
            s.call("install", {"env": setup_env, "path": FIX, "dest": SAMPLE_SETTINGS_EXE})
            s.call("base_snapshot", {"env": setup_env, "name": base_name})
        finally:
            s.call("env_destroy", {"env": setup_env})
        rec_dir = os.path.join(_bases_root(), ".recipe")
        os.makedirs(rec_dir, exist_ok=True)
        rec_path = os.path.join(rec_dir, f"{base_name}.json")
        rec_tmp = os.path.join(rec_dir, f".{base_name}.json.tmp-{os.getpid()}")
        try:
            with open(rec_tmp, "w", encoding="utf-8") as f:
                json.dump({"recipe": "sample-settings"}, f)
            os.replace(rec_tmp, rec_path)
        except Exception:
            if os.path.exists(rec_tmp):
                os.unlink(rec_tmp)
            raise
        created = cli("env_create", {"base": base_name})
        check_env = created.get("env")
        if not check_env:
            raise Fail(f"recipe base {base_name} env_create failed: {created}")
        try:
            mode = (created.get("network") or {}).get("mode")
            if mode != "off":
                raise Fail(f"recipe base {base_name} env_create network mode={mode!r}, expected 'off': {created}")
            listed = cli("env_list", {})
            row = next((e for e in listed.get("envs") or [] if e.get("env") == check_env), None)
            if not row or row.get("network") != "off":
                raise Fail(f"recipe base {base_name} env_list row={row!r}, expected network 'off'")
            print(f"  ASSERT ok: recipe base {base_name} env {check_env} is offline by default for the person")
        finally:
            cli("env_destroy", {"env": check_env})
        exe_sha = sha_file(FIX)
        schema_sha = hashlib.sha256(_vmset_section("SCHEMA", SAMPLE_SCHEMA)).hexdigest()
        text = open(SAMPLE_RECIPE_FIXTURE, encoding="utf-8").read()
        text, n_base = re.subn(r'(?m)^base\s*=.*$', f'base = "{base_name}"', text, count=1)
        text, n_sha = re.subn(r'(?m)^exe_sha256\s*=.*$', f'exe_sha256 = "{exe_sha}"', text, count=1)
        text = re.sub(r'(?m)^schema_sha256\s*=\s*"0{64}"$', f'schema_sha256 = "{schema_sha}"', text)
        text = re.sub(r'(?m)^installer\s*=.*\n?', '', text)
        if n_base != 1 or n_sha != 1:
            raise Fail(f"could not patch sample-set.toml (base={n_base}, sha={n_sha})")
        recipe_path = os.path.join(OUT, "sample-set.toml")
        open(recipe_path, "w", encoding="utf-8").write(text)
        yield base_name, recipe_path
    finally:
        _drop_base(base_name)


def sha_file(path):
    return hashlib.sha256(open(path, "rb").read()).hexdigest()


def user_copy(data, name="sample.vmset"):
    """A user folder holding one `.vmset` file."""
    d = tempfile.mkdtemp(prefix="user.", dir=OUT)
    path = os.path.join(d, name)
    open(path, "wb").write(data)
    os.chmod(path, 0o644)
    return path


def recipe_run(recipe_path, path, value, session=None):
    """`vmmate recipe run <recipe_path>` (the CLI the menu-bar app and agents share)."""
    args = [VMM, "recipe", "run", recipe_path, "--file", path, "--field", "brightness",
            "--value", str(value), "--json"] + (["--session", session] if session else [])
    t = time.monotonic()
    out = subprocess.run(args, capture_output=True, text=True)
    r = json.loads(out.stdout or "{}")
    print(f"  recipe run {value}: {r.get('verdict')} {r.get('kind') or ''} in {time.monotonic() - t:.1f}s "
          f"(S2 {(r.get('s2_ms') or 0) / 1000:.1f}s, run {r.get('run_id')})")
    for line in r.get("display", []):
        print(f"    {line['role']}: {line['text']}")
    if (r.get("gap") or {}).get("step"):
        print(f"    gap: {json.dumps(r['gap'])[:400]}")
    return r


def read_back(s, E, data, labels):
    """Open bytes in a fresh environment with Sample Settings and read fields."""
    s.call("install", E(path=FIX, dest=SAMPLE_SETTINGS_EXE))
    s.call("install", E(path=user_copy(data, "check.vmset"), dest="C:\\vmmate\\work\\check.vmset"))
    s.call("launch", E(exe=SAMPLE_SETTINGS_EXE, ready_ms=15000))
    welcome = wait_for(s, E, cls="VMMateSampleMessage", tries=40)
    press(s, E, welcome, "OK")
    wait_for(s, E, cls="VMMateSampleMessage", gone=True)
    main = wait_for(s, E, cls="VMMateSampleSettings", tries=40)
    s.call("menu", E(hwnd=main["hwnd"], path="File > Open", sync=False))
    file_dialog(s, E, "C:\\vmmate\\work\\check.vmset")
    notice = wait_for(s, E, cls="VMMateSampleMessage", tries=40)
    press(s, E, notice, "OK")
    wait_for(s, E, cls="VMMateSampleMessage", gone=True)
    out = {}
    for label in labels:
        h = wait_field(s, E, main["hwnd"], label)
        m = s.call("find", E(hwnd=main["hwnd"], label=label))["structuredContent"]["matches"][0]
        out[label] = m["field"].get("checked", s.call("get_text", E(hwnd=h))["structuredContent"]["text"])
    s.call("stop", E())
    return out


def assert_run_json(r, owner):
    path = os.path.join(RUNS, f"{r['run_id']}/run.json")
    text = open(path).read()
    rec = json.loads(text)
    if owner in text or owner in json.dumps(r):
        raise Fail("the owner tag is in run.json or the result")
    for k in ("engine", "recipe", "macos", "timings_ms", "steps", "checks"):
        if not rec.get(k):
            raise Fail(f"run.json has no {k}")
    if not (rec["recipe"].get("sha256") and (rec.get("app") or {}).get("exe_sha256")):
        raise Fail("run.json is missing recipe or app hashes")
    print(f"  ASSERT ok: run.json ({len(text)} bytes) has versions, hashes, timings and verdicts; no owner tag")


def scenario_recipe_sample(s, E):
    """Acceptance test through a recipe on Sample Settings, checked independently."""
    with _sample_recipe_env(s) as (_, recipe_path):
        data = _build_vmset(brightness=213)
        expected = _build_vmset(brightness=214)
        path = user_copy(data)
        r = recipe_run(recipe_path, path, 214)
        if not r.get("verified"):
            raise Fail(f"recipe did not verify: {r.get('kind')}: {r.get('message')}")
        checks = r["checks"]
        for c in ("fingerprint", "rule1", "rule2", "gui", "original_recheck"):
            if checks.get(c) != "pass":
                raise Fail(f"check {c} is {checks.get(c)}")
        print(f"  ASSERT ok: verdicts {checks}")
        labels = [d.get("label") for d in r["dependents"]]
        if "also changed by Sample Settings: VALUES checksum" not in labels:
            raise Fail(f"dependents not labelled: {labels}")
        print(f"  ASSERT ok: dependents labelled {labels}")
        if r["display"][0]["text"] != "Brightness: 213 → 214 %":
            raise Fail(f"headline {r['display'][0]}")
        near = sorted(os.listdir(os.path.dirname(path)))
        out = r["output"]["path"]
        if near != sorted(["sample.vmset", os.path.basename(out)]) or sha_file(out) != r["output"]["sha256"]:
            raise Fail(f"files next to the copy: {near}")
        out_bytes = open(out, "rb").read()
        if out_bytes != expected:
            raise Fail("output bytes do not match independent Python-built expectation")
        brightness, _, _, owner = _vmset_read(out_bytes)
        if brightness != 214:
            raise Fail(f"output bytes hold {brightness}")
        print("  ASSERT ok: output bytes equal independent expectation and hold 214")
        got = read_back(s, E, out_bytes, ["Brightness"])
        if got["Brightness"] != "214":
            raise Fail(f"fresh environment reads {got}")
        print("  ASSERT ok: a fresh environment reads Brightness 214")
        assert_run_json(r, owner)
        if sha_file(path) != hashlib.sha256(data).hexdigest():
            raise Fail("ORIGINAL .vmset CHANGED")
        print("  ASSERT ok: original .vmset unchanged")


def scenario_recipe_sample_known_bad(s, E):
    """D8: a truncated or corrupt `.vmset` is refused, nothing written next to it."""
    with _sample_recipe_env(s) as (_, recipe_path):
        data = _build_vmset(brightness=213)
        corrupt = bytearray(data)
        corrupt[-10] ^= 0x55
        for name, bad in (("truncated", data[: len(data) // 3]), ("corrupt", bytes(corrupt))):
            path = user_copy(bad)
            r = recipe_run(recipe_path, path, 214)
            if r.get("verified") or r.get("kind") != "parse_error":
                raise Fail(f"{name}: {r.get('kind')}")
            if r["display"][0]["text"] != "This isn't a valid settings file":
                raise Fail(f"{name}: headline {r['display'][0]}")
            if os.listdir(os.path.dirname(path)) != ["sample.vmset"] or open(path, "rb").read() != bad:
                raise Fail(f"{name}: something was written next to the file")
            rec = json.load(open(os.path.join(RUNS, f"{r['run_id']}/run.json")))
            if rec["verdict"] != "failed":
                raise Fail(f"{name}: run.json verdict {rec['verdict']}")
            print(f"  ASSERT ok: {name} .vmset refused (parse_error), nothing written next to it")


def scenario_reaper(s, E):
    """Crash recovery (eng review D5/D14): kill -9 the controller while an app runs; the
    next controller start must mark the run abandoned and leave no engine process."""
    s.call("install", E(path=FIX, dest="C:\\vmmate\\fixture.exe"))
    r = s.call("launch", E(exe="C:\\vmmate\\fixture.exe", ready_ms=3000))["structuredContent"]
    run_id, pgid = r["run"], r["pgid"]
    print(f"  launched run {run_id} pgid {pgid}")
    os.kill(s.p.pid, 9)  # controller dies without cleanup
    s.p.wait()
    time.sleep(1)
    alive = subprocess.run(["/bin/ps", "-o", "pid=", "-g", str(pgid)], capture_output=True, text=True).stdout.split()
    print(f"  after kill -9: {len(alive)} process(es) left in the run's group")
    status = cli("env_list", {})  # a fresh controller process: Runtime::open reaps first
    rec = json.load(open(os.path.join(RUNS, f"{run_id}/record/run.json")))
    print(f"  run state after restart: {rec['state']} events: {[e['kind'] for e in rec['events']]}")
    time.sleep(1)
    left = subprocess.run(["/bin/ps", "-o", "pid=", "-g", str(pgid)], capture_output=True, text=True).stdout.split()
    if rec["state"] != "abandoned":
        raise Fail(f"run not marked abandoned: {rec['state']}")
    if left:
        raise Fail(f"{len(left)} engine process(es) survived the reaper: {left}")
    print("  ASSERT ok: run abandoned, no engine process left")
    s.p = subprocess.Popen([VMM, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    s.n = 0
    s.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}})


def scenario_recipe_sample_session(s, E):
    """A multi-change session through the recipe (design 3C): two changes, one file."""
    with _sample_recipe_env(s) as (_, recipe_path):
        data = _build_vmset(brightness=213)
        expected = _build_vmset(brightness=0, schedule_start=0, schedule_end=0)
        path = user_copy(data)
        first = recipe_run(recipe_path, path, 215)
        if not first.get("verified"):
            raise Fail(f"first change: {first.get('kind')}: {first.get('message')}")
        second = recipe_run(recipe_path, path, 0, first["session"]["id"])
        if not second.get("verified"):
            raise Fail(f"second change: {second.get('kind')}: {second.get('message')}")
        near = sorted(os.listdir(os.path.dirname(path)))
        if len(near) != 2 or second["output"]["path"] != first["output"]["path"] or not second["output"]["replaced"]:
            raise Fail(f"expected one session file, found {near}")
        texts = [d["text"] for d in second["display"]]
        want = ["2 settings changed", "Brightness: 213 → 215 %", "Brightness: 215 → 0 %",
                "Also changed by Sample Settings: Use schedule on → off (expected)",
                "Only this setting changed (plus 1 expected adjustment by Sample Settings)"]
        if [t for t in want if t not in texts]:
            raise Fail(f"session result lines: {texts}")
        print("  ASSERT ok: one session file, both changes listed, Use schedule labelled as expected")
        out = open(second["output"]["path"], "rb").read()
        if out != expected:
            raise Fail("session file bytes do not match independent expectation")
        brightness, sched_start, sched_end, owner = _vmset_read(out)
        if (brightness, sched_start, sched_end) != (0, 0, 0):
            raise Fail(f"session file bytes hold {(brightness, sched_start, sched_end)}")
        got = read_back(s, E, out, ["Brightness", "Use schedule"])
        if got != {"Brightness": "0", "Use schedule": False}:
            raise Fail(f"fresh environment reads {got}")
        print("  ASSERT ok: a fresh environment reads Brightness 0, Use schedule off")
        assert_run_json(second, owner)
        if sha_file(path) != hashlib.sha256(data).hexdigest():
            raise Fail("ORIGINAL .vmset CHANGED")
        print("  ASSERT ok: original .vmset unchanged")


def png_rgb(png):
    """(w, h, pixel(x, y) -> (r, g, b)) for VMMate's RGB/filter-0 PNGs."""
    import zlib
    w, h = int.from_bytes(png[16:20], "big"), int.from_bytes(png[20:24], "big")
    data, i = b"", 8
    while i < len(png):
        n = int.from_bytes(png[i:i + 4], "big")
        if png[i + 4:i + 8] == b"IDAT":
            data += png[i + 8:i + 8 + n]
        i += 12 + n
    raw = zlib.decompress(data)

    def px(x, y):
        o = y * (1 + 3 * w) + 1 + 3 * x
        return tuple(raw[o:o + 3])
    return w, h, px


def png_rgb_any(png):
    """png_rgb for any 8-bit RGB or RGBA PNG with any row filters (screencapture's)."""
    import zlib
    w, h = int.from_bytes(png[16:20], "big"), int.from_bytes(png[20:24], "big")
    depth, ctype = png[24], png[25]
    if depth != 8 or ctype not in (2, 6):
        raise Fail(f"unsupported PNG (depth {depth}, colour type {ctype})")
    bpp = 3 if ctype == 2 else 4
    data, i = b"", 8
    while i < len(png):
        n = int.from_bytes(png[i:i + 4], "big")
        if png[i + 4:i + 8] == b"IDAT":
            data += png[i + 8:i + 8 + n]
        i += 12 + n
    raw, stride = zlib.decompress(data), w * bpp
    out, prev = bytearray(), bytearray(stride)
    for y in range(h):
        f, row = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = row[x - bpp] if x >= bpp else 0
            b, c = prev[x], (prev[x - bpp] if x >= bpp else 0)
            if f == 1:
                row[x] = (row[x] + a) & 255
            elif f == 2:
                row[x] = (row[x] + b) & 255
            elif f == 3:
                row[x] = (row[x] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                row[x] = (row[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        out += row
        prev = row

    def px(x, y):
        o = y * stride + x * bpp
        return tuple(out[o:o + 3])
    return w, h, px


def scenario_gl(s, E):
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    # --gl-compat: a 3.2 compatibility-profile context (winemagic: 4.1 core + the Rust
    # compatibility layer) drawing a cyan quad from client memory with GLSL 1.20.
    # --gl-ff: a legacy context (also 4.1 core + the layer) drawing with fixed function:
    # matrices, a GL_LUMINANCE texture modulated yellow, an alpha-tested quad that must
    # vanish, a 9-pixel-wide blue line. Legacy contexts must also answer glGetStringi for
    # every GL_NUM_EXTENSIONS index (Luanti's crash on Apple's 2.1 context).
    for mode, centre in (("--gl", (0, 255, 0)), ("--gl-core", (255, 0, 255)), ("--gl-compat", (0, 255, 255)),
                         ("--gl-ff", (255, 255, 0))):
        s.call("launch", E(exe=exe, args=[mode], ready_ms=3000))
        time.sleep(2)
        art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\gl.txt"], wait_ms=5000))["structuredContent"]["artifacts"][0]
        rep = json.loads(open(art["saved"]).read())
        if not rep.get("context") or rep.get("gl_error"):
            raise Fail(f"{mode}: no GL context: {rep}")
        print(f"  {mode}: GL {rep['version']} on {rep['renderer']}, profile mask {rep.get('profile_mask')}, readback centre {rep['center_rgba'][:3]}")
        if mode == "--gl-compat" and (rep.get("profile_mask") != 2 or not rep.get("shader_ok")
                                      or tuple(rep["center_rgba"][:3]) != centre):
            raise Fail(f"{mode}: not a working compatibility profile: {rep}")
        if mode in ("--gl", "--gl-ff") and not rep.get("stringi_ok"):
            raise Fail(f"{mode}: glGetStringi fails for an index GL_NUM_EXTENSIONS promises: {rep}")
        if mode == "--gl-ff" and (not rep["version"].startswith("4.1") or tuple(rep["center_rgba"][:3]) != centre
                                  or tuple(rep["line_rgba"][:3]) != (0, 0, 255)):
            raise Fail(f"{mode}: fixed function on 4.1 core drew wrong pixels: {rep}")
        if mode == "--gl-ff":
            print(f"  ASSERT ok: {mode} readback centre {rep['center_rgba'][:3]}, wide line {rep['line_rgba'][:3]}, "
                  f"glGetStringi ok for {rep['num_extensions']} extensions")
        shot = s.call("screenshot", E(), allow_error=True)
        if shot["isError"]:
            raise Fail(f"{mode}: screenshot failed: {shot['structuredContent']}")
        info = shot["structuredContent"]
        w, h, px = png_rgb(base64.b64decode(shot["content"][1]["data"]))
        got = px(w // 2, h // 2 + (14 if info["source"] == "host_window" else 0))
        open(os.path.join(OUT, f"gl{mode}.png"), "wb").write(base64.b64decode(shot["content"][1]["data"]))
        if max(abs(a - b) for a, b in zip(got, centre)) > 24:
            raise Fail(f"{mode}: screen centre is {got}, drew {centre} (source {info['source']})")
        print(f"  ASSERT ok: {mode} on screen {got} via {info['source']}")
        if mode == "--gl":
            # GL presents feed frame_stats like Direct3D's (the fixture swaps every ~16 ms)
            fs = s.call("frame_stats", E())["structuredContent"]
            wins = [x for x in fs.get("windows", []) if x.get("presents", 0) > 0 and not x.get("stale")]
            if not wins or not any(x.get("fps", 0) > 5 for x in wins):
                raise Fail(f"{mode}: GL presents report no frame_stats: {fs}")
            print(f"  ASSERT ok: {mode} frame_stats {wins[0]['fps']:.1f} fps, {wins[0]['presents']} presents")
        s.call("stop", E())
    # A fullscreen GL game in a smaller display mode (Penny Arcade asks for 960x540): the
    # present must cover the whole window, scaled, not a 640x480 corner of it;
    # the screenshot is in client units (640x480), with the scale in its result.
    s.call("launch", E(exe=exe, args=["--gl-fullscreen", "640", "480"], ready_ms=3000))
    time.sleep(2)
    art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\gl-mode.txt"], wait_ms=5000))["structuredContent"]["artifacts"][0]
    rep = json.loads(open(art["saved"]).read())
    if not rep.get("ok"):
        raise Fail(f"--gl-fullscreen: ChangeDisplaySettings failed: {rep}")
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"--gl-fullscreen: screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "gl-fullscreen.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if info["source"] != "frame" or (w, h) != (640, 480):
        raise Fail(f"--gl-fullscreen: screenshot {w}x{h} via {info['source']}, want 640x480 client units from the frame: {info}")
    for name, (x, y), want in (("centre", (w // 2, h // 2), (0, 255, 0)), ("top-left", (3, 3), (255, 0, 255)),
                               ("bottom-right", (w - 4, h - 4), (255, 0, 255)), ("top-right", (w - 4, 3), (255, 0, 255))):
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > 24:
            raise Fail(f"--gl-fullscreen: {name} ({x},{y}) is {got}, want {want} ({info})")
    print(f"  ASSERT ok: --gl-fullscreen 640x480 covers the window (scale {info.get('scale')}, "
          f"screen {info.get('screen_width')}x{info.get('screen_height')})")
    s.call("stop", E())
    # The frame-rate HUD over GL presents (frame-metrics.md): white digits in the top-left box of
    # a frame whose clear colour is magenta.
    s.call("launch", E(exe=exe, args=["--gl"], ready_ms=3000, hud=True))
    time.sleep(2)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"--gl hud: screenshot failed: {shot['structuredContent']}")
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "gl-hud.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    white = sum(1 for y in range(4, 22) for x in range(4, 200) if x < w and y < h and min(px(x, y)) > 200)
    if white < 20:
        raise Fail(f"--gl hud: no HUD text in the top-left box ({white} white pixels)")
    print(f"  ASSERT ok: --gl HUD drawn ({white} white pixels in the box)")
    s.call("stop", E())


def scenario_xproc(s, E):
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--xproc"], ready_ms=2000))
    art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\xproc.txt"], wait_ms=8000))["structuredContent"]["artifacts"][0]
    rep = json.loads(open(art["saved"]).read())
    if rep.get("child_exit") != 0:
        raise Fail(f"drawing child failed: {rep}")
    time.sleep(0.5)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "xproc.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    for name, (x, y), want in (("top", (w // 2, h // 4), (0, 160, 160)), ("bottom", (w // 2, 3 * h // 4), (160, 0, 160))):
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > 8:
            raise Fail(f"{name} half is {got}, the other process drew {want} (source {info['source']})")
        print(f"  ASSERT ok: {name} half {got} drawn by another process, kept after the owner repainted its frame")
    s.call("stop", E())


def d2d_route():
    """The controller's Direct2D route (crates/vmmate/src/runtime.rs d2d_effective): "0" (the kill switch) None;
    "1" or "fx" "fx"; "ours" "ours"; unset, empty or any other value the default, "fx" unless the flip
    arm VMMATE_FLIPS is 0 (or an unknown value)."""
    v = (os.environ.get("VMMATE_D2D") or "").strip()
    if v == "0":
        return None
    if v in ("1", "fx", "ours"):
        return "fx" if v == "1" else v
    arm = os.environ.get("VMMATE_FLIPS")
    return "fx" if arm is None or arm.strip() in ("", "1", "next") else None


def scenario_d2d_effects(s, E):
    """Direct2D effects through vmmate-d2dfx (the fixture's d2dfx.rs scene, offscreen,
    readback compared in-app)."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    # D2DFX_BENCH=N: the fixture also times N frames per chain (bench_* fields of its line)
    bench = ["--bench", os.environ["D2DFX_BENCH"]] if os.environ.get("D2DFX_BENCH", "").isdigit() else []
    r = s.call("run", E(exe=exe, args=["--d2d-effects"] + bench, timeout_ms=60000, d3d11="vmmate"), allow_error=True)
    rep = r["structuredContent"]
    out = str(rep.get("output") or "")
    line = next((l for l in out.splitlines() if l.startswith("d2dfx: ")), "")
    code = rep.get("exit_code")
    on = d2d_route() == "fx"
    print(f"  d2d-effects (VMMATE_D2D={'fx' if on else 'off'}): exit {code} {line[7:]}")
    if on and code != 0:
        raise Fail(f"effects not drawn as expected: exit {code}: {line or out[-600:]}")
    if not on and code not in (0, 2):
        raise Fail(f"fixture failed without vmmate-d2dfx: exit {code}: {line or out[-600:]}")
    print("  ASSERT ok: d2d-effects " + ("pixels match the reference" if on else "A side (Wine's d2d1) ran"))


def scenario_d2d_rt(s, E):
    """Direct2D factory render targets on Wine's d3d11 process (the fixture's d2drt.rs), d2d1's own
    device routed to vmmate's Direct3D 11 by VMMATE_D2D=ours|fx (engine patch d2d1-factory-device-on-vmmate-d3d11)."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\rt\\fixture.exe"))["structuredContent"]["dos_path"]
    r = s.call("run", E(exe=exe, args=["--d2d-rt"], timeout_ms=60000), allow_error=True)
    rep = r["structuredContent"]
    out = str(rep.get("output") or "")
    line = next((l for l in out.splitlines() if l.startswith("d2drt: ")), "")
    code = rep.get("exit_code")
    on = d2d_route() is not None
    print(f"  d2d-rt (VMMATE_D2D={d2d_route() or 'off'}): exit {code} {line[7:]}")
    if on and code != 0:
        raise Fail(f"render targets not drawn on vmmate's Direct3D 11: exit {code}: {line or out[-600:]}")
    if not on and code not in (0, 2):
        raise Fail(f"fixture failed on Wine's d3d11: exit {code}: {line or out[-600:]}")
    print("  ASSERT ok: d2d-rt " + ("every target drew exact colours" if on else "A side (wined3d) ran"))


def scenario_d2d_geom(s, E):
    """Direct2D geometry booleans (the fixture's d2dgeom.rs): CombineWithGeometry (union, intersect, xor,
    exclude, a transformed operand, ellipse minus square) and Outline under both fill modes, through
    vmmate-d2dgeom in vmmate_d3d.dll (engine patch d2d1-geometry-booleans-through-vmmate-d2dgeom). With
    VMMATE_D2D=ours|fx (or vmmate's d3d11 in the process) every area and figure count must match; without
    it Wine's d2d1 answers E_NOTIMPL (fixture exit 2), the A side."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\geom\\fixture.exe"))["structuredContent"]["dos_path"]
    r = s.call("run", E(exe=exe, args=["--d2d-geom"], timeout_ms=60000), allow_error=True)
    rep = r["structuredContent"]
    out = str(rep.get("output") or "")
    line = next((l for l in out.splitlines() if l.startswith("d2dgeom: ")), "")
    code = rep.get("exit_code")
    on = d2d_route() is not None
    print(f"  d2d-geom (VMMATE_D2D={d2d_route() or 'off'}): exit {code} {line[9:]}")
    if on and code != 0:
        raise Fail(f"geometry booleans wrong or missing: exit {code}: {line or out[-600:]}")
    if not on and code not in (0, 2):
        raise Fail(f"geometry booleans wrong: exit {code}: {line or out[-600:]}")
    print("  ASSERT ok: d2d-geom " + ("every area and figure count matched" if on else "A side ran"))


def scenario_wic_info(s, E):
    """WIC pixel-format colour contexts (the fixture's wicinfo.rs): Paint.NET 5 opens every PNG/JPEG through
    ImagingFactoryExtensions.TryCreateDefaultColorContext -> IWICPixelFormatInfo::GetColorContext; Wine's
    stub (E_NOTIMPL) made it fail with "There was an error while opening the file". Each format must give an
    EXIF colour context with colour space 1 (sRGB)."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\wicinfo\\fixture.exe"))["structuredContent"]["dos_path"]
    r = s.call("run", E(exe=exe, args=["--wic-info"], timeout_ms=60000), allow_error=True)
    rep = r["structuredContent"]
    out = str(rep.get("output") or "")
    line = next((l for l in out.splitlines() if l.startswith("wicinfo: ")), "")
    code = rep.get("exit_code")
    print(f"  wic-info: exit {code} {line[9:]}")
    if code != 0:
        raise Fail(f"pixel format colour contexts wrong or missing: exit {code}: {line or out[-600:]}")
    print("  ASSERT ok: wic-info every format has an EXIF sRGB colour context")


def dcomp_on():
    """Whether the controller installs vmmate's dcomp.dll (crates/vmmate/src/dcomp.rs): default on,
    off with VMMATE_DCOMP=0 or the flip arm VMMATE_FLIPS=0 (an unknown arm value is off too),
    on with VMMATE_DCOMP=1 whatever the arm."""
    v = os.environ.get("VMMATE_DCOMP") or ""
    if v.strip() in ("0", "1"):
        return v.strip() == "1"
    arm = os.environ.get("VMMATE_FLIPS")
    return arm is None or arm.strip() in ("", "1", "next")


def dcomp_fixture():
    """The fixture build the composition scenarios run: x64, Paint.NET 5's architecture and the only one vmmate's
    dcomp.dll serves (crates/vmmate/src/dcomp.rs installs the x86-64 build). On a native arm64 engine the default
    fixture is aarch64: its class activation loads the x86-64 DllPath and fails with 0x800700c1 (ERROR_BAD_EXE_FORMAT;
    BET-PDN, BP3 e2e, 17 Nov)."""
    if ARCH != "arm64":
        return FIX
    if not os.path.isfile(FIX64):
        raise Fail(f"no x64 fixture at {FIX64} (VMMATE_FIXTURE64): composition serves x64 processes only")
    return FIX64


def scenario_dcomp(s, E):
    """Windows.UI.Composition (crates/vmmate-dcomp, engine lane patch dxgi-composition-swapchain): the fixture's
    --dcomp drives Paint.NET 5's path (CompositorController, a composition swap chain presented before it is
    attached, surface brush on a sprite visual of a DesktopWindowTarget, Commit, a brush swap to a second
    chain) plus hostile checks (second target on one window, a visual inside itself, NaN size). With
    dcomp on (the default since pdn1: the controller installs dcomp.dll) every check must pass; with VMMATE_DCOMP=0 Wine's stub answers
    CLASS_E_CLASSNOTAVAILABLE / E_NOTIMPL (fixture exit 2), the A side."""
    exe = s.call("install", E(path=dcomp_fixture(), dest="C:\\apps\\dcomp\\fixture.exe"))["structuredContent"]["dos_path"]
    r = s.call("run", E(exe=exe, args=["--dcomp"], timeout_ms=90000), allow_error=True)
    rep = r["structuredContent"]
    out = str(rep.get("output") or "")
    lines = [ln[7:] for ln in out.splitlines() if ln.startswith("dcomp: ")]
    code = rep.get("exit_code")
    on = dcomp_on()
    print(f"  dcomp (VMMATE_DCOMP={os.environ.get('VMMATE_DCOMP') or 'unset'}): exit {code} {' | '.join(lines)[:400]}")
    if on and code != 0:
        raise Fail(f"composition wrong or missing: exit {code}: {lines or out[-600:]}")
    if not on and code not in (0, 2):
        raise Fail(f"composition wrong: exit {code}: {lines or out[-600:]}")
    print("  ASSERT ok: dcomp " + ("every composition check passed" if on else "A side ran"))


def scenario_dcomp_vmmate(s, E):
    """Composition swap chains on vmmate's Direct3D (crates/vmmate-d3d/src/com/composition.rs, paintnet-canvas
    lane): the fixture's --dcomp with d3d11 "vmmate", so CreateSwapChainForComposition is vmmate-d3d's (it was
    E_NOTIMPL there: Paint.NET 5's canvas and every Direct2D control stayed black). Presents go into the window's
    frame, which GDI does not read (DCOMP_PIXELS=0): the frame is checked by screenshots while each committed
    state is held (DCOMP_HOLD_MS): the 400x240 green chain shows its top-left 200x120 at (40, 30) (a pooled chain
    larger than the visual: copied to the visible size), nothing green outside; after the brush swap the 300x200
    red chain shows there. The fixture's tree checks (another compositor's visuals, cross-thread inserts, a
    100,000-deep release) run in the same process and must pass (exit 0)."""
    if not dcomp_on():
        raise Fail("needs vmmate's dcomp.dll (default on; unset VMMATE_DCOMP=0 / VMMATE_FLIPS=0)")
    exe = s.call("install", E(path=dcomp_fixture(), dest="C:\\apps\\dcomp\\fixture.exe"))["structuredContent"]["dos_path"]
    # (0, 0): Paint.NET's case (GPU copy of the pooled chain's visible box); (40, 30): an offset visual (GDI)
    for ox, oy in ((0, 0), (40, 30)):
        dcomp_vmmate_once(s, E, exe, ox, oy)


def dcomp_vmmate_once(s, E, exe, ox, oy):
    """One --dcomp run of scenario_dcomp_vmmate with the visual at (ox, oy)."""
    args = ["--dcomp", "DCOMP_PIXELS=0", "DCOMP_HOLD_MS=6000", f"DCOMP_OFFSET={ox},{oy}"]
    s.call("launch", E(exe=exe, args=args, ready_ms=20000, d3d11="vmmate"))
    win = s.call("wait_window", E(title="dcomp fixture", timeout_ms=20000))["structuredContent"]
    hwnd = (win.get("window") or win).get("hwnd")

    def shot(name):
        r = s.call("screenshot", E(hwnd=hwnd), allow_error=True)
        if r["isError"]:
            st = (s.call("status", E())["structuredContent"].get("status") or [{}])[0]
            tail = str(s.call("run_log", E(lines=60))["structuredContent"].get("log_tail", ""))[-3000:]
            raise Fail(f"screenshot failed: {r['structuredContent']}; state {st.get('state')} exit "
                       f"{st.get('exit_code')}; log: {tail}")
        png = base64.b64decode(r["content"][1]["data"])
        open(os.path.join(OUT, f"dcomp-vmmate-{ox}-{name}.png"), "wb").write(png)
        return png_rgb(png)[2], r["structuredContent"]

    # poll the frame: the first commit (green) must show, then the brush swap (red)
    seen, deadline, n = [], time.monotonic() + 30, 0
    while time.monotonic() < deadline and (not seen or seen[-1][0] != "red"):
        px, info = shot(f"{n}")
        n += 1
        got = px(ox + 100, oy + 60)
        state = {(0, 255, 0): "green", (255, 0, 0): "red"}.get(got, str(got))
        if state in ("green", "red") and (not seen or seen[-1][0] != state):
            seen.append((state, px(ox + 199, oy + 119), px(ox + 201, oy + 121), px(300, 190), info.get("source")))
            print(f"  ({ox},{oy}) {state}: last pixel {seen[-1][1]}, past it {seen[-1][2]}, outside {seen[-1][3]} "
                  f"(source {info.get('source')})")
        time.sleep(0.25)
    if [x[0] for x in seen] != ["green", "red"]:
        raise Fail(f"frames showed {seen}, want the green chain then the red one")
    for state, last, past, outside, _ in seen:
        want = (0, 255, 0) if state == "green" else (255, 0, 0)
        if last != want or past == want or outside != (255, 255, 255):
            raise Fail(f"{state} chain misplaced: last pixel {last}, past it {past}, outside {outside} (want white)")
    print(f"  ASSERT ok: dcomp on vmmate's Direct3D, visual at ({ox},{oy}): the green chain's visible part, then the red chain, in the frame")
    deadline = time.monotonic() + 60
    st = {}
    while time.monotonic() < deadline:
        st = (s.call("status", E())["structuredContent"].get("status") or [{}])[0]
        if st.get("state") not in ("running", "background"):
            break
        time.sleep(1)
    lg = s.call("run_log", E(lines=400))["structuredContent"]
    lines = [ln for ln in str(lg.get("log_tail", "")).splitlines() if "dcomp: " in ln]
    print("  " + " | ".join(ln.split("dcomp: ", 1)[1] for ln in lines)[:600])
    if st.get("exit_code") != 0:
        raise Fail(f"fixture exit {st.get('exit_code')} (state {st.get('state')}): {lines[-4:]}")
    print("  ASSERT ok: dcomp tree checks passed (exit 0)")


def scenario_crash(s, E):
    """Crash reports (crates/vmmate/src/crash.rs, engine lane patch winedbg-crash-reports): an agent's run
    of a program that faults ends at once (no modal dialog) and its result, status and run_log carry the
    backtrace; a person's launch (crash_dialog true, as the status-bar app's) gets the controller's crash
    notice and no dialog (crashnotice.rs, default on), its report saved under C:\\ProgramData\\vmmate\\crashes;
    with VMMATE_CRASH_NOTICE=0 it shows winedbg's dialog in vmmate's wording and still saves the report."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    t0 = time.monotonic()
    r = s.call("run", E(exe=exe, args=["--crash"], timeout_ms=60000), allow_error=True)
    took = time.monotonic() - t0
    if r["isError"]:
        raise Fail(f"run of a crashing program did not end by itself (a modal dialog?): {r['structuredContent']}")
    c = r["structuredContent"].get("crash") or {}
    head = c.get("head") or ""
    for want in ("Unhandled exception: page fault", "Register dump:", "Stack dump:", "Backtrace:", "Modules:"):
        if want not in head + (open(c["path"]).read() if c.get("path") else ""):
            raise Fail(f"crash report lacks {want!r}: {c}")
    if c.get("program") != "fixture.exe" or len(head.splitlines()) > 40:
        raise Fail(f"crash report: program {c.get('program')!r}, {len(head.splitlines())} head lines")
    wins = s.call("windows", E())["structuredContent"]["windows"]
    if any(w["title"] in ("Program Error", "Program Error Details", "Wine Debugger") for w in wins):
        raise Fail(f"a crash dialog is open after an agent's run: {wins}")
    print(f"  ASSERT ok: the agent's run ended in {took:.1f}s with the backtrace in `crash` ({c['path']}), no dialog")
    lg = s.call("run_log", E(lines=10))["structuredContent"]
    if (lg.get("crash") or {}).get("path") != c["path"]:
        raise Fail(f"run_log does not carry the crash: {lg.get('crash')}")
    print("  ASSERT ok: run_log carries the same crash report")
    # a process without the variable (a COM server rpcss starts, a session's process outside any launch):
    # no dialog either, and a new report (the previous run's is not this run's)
    r = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe",
                        args=["/c", f"set VMMATE_CRASH_DIALOG=&& {exe} --crash"], timeout_ms=60000), allow_error=True)
    c2 = r["structuredContent"].get("crash") or {} if not r["isError"] else {}
    if r["isError"] or not c2.get("path") or c2["path"] == c["path"] or len(c2.get("reports") or []) != 1:
        raise Fail(f"a crash with VMMATE_CRASH_DIALOG unset: {r['structuredContent']}")
    wins = s.call("windows", E())["structuredContent"]["windows"]
    if any(w["title"] in ("Program Error", "Program Error Details", "Wine Debugger") for w in wins):
        raise Fail(f"a crash dialog is open after a crash with the variable unset: {wins}")
    print("  ASSERT ok: unset VMMATE_CRASH_DIALOG: no dialog, only the new report is the run's")
    # a run cannot ask for the dialog: it waits for its program, which the dialog would hold
    r = s.call("run", E(exe=exe, args=["--crash"], timeout_ms=60000, crash_dialog=True), allow_error=True)
    if not r["isError"]:
        raise Fail(f"a run with crash_dialog true was not refused: {r['structuredContent']}")
    print("  ASSERT ok: run refuses crash_dialog (launch only)")
    # a crash in a run joined to a live launch is the run's, by process tree (the report's `Run:` line),
    # whatever the program's name: here a child of the run with the launched app's own name
    s.call("launch", E(exe=exe, ready_ms=5000))
    r = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", f"{exe} --crash"], timeout_ms=60000),
               allow_error=True)
    out = r["structuredContent"]
    c3 = (out.get("crash") or {}) if not r["isError"] else {}
    text3 = open(c3["path"]).read() if c3.get("path") else ""
    if r["isError"] or not out.get("joined") or f"Run: {out.get('run')}" not in text3 or c3.get("program") != "fixture.exe":
        raise Fail(f"a joined run's child's crash is not the run's: {json.dumps(out)[:600]}")
    st = s.call("status", E())["structuredContent"]["status"][0]
    if st.get("crash"):
        raise Fail(f"the launch's status carries the joined run's crash: {st.get('crash')}")
    s.call("stop", E())
    print("  ASSERT ok: a joined run's child's crash is the run's (Run: line), not the launch's")
    if ARCH == "arm64" and os.path.isfile(FIX64):
        # an x64 process (ARM64EC under the x86 emulator): the report shows its x64 registers and code
        exe64 = s.call("install", E(path=FIX64, dest="C:\\apps\\fx64\\fixture64.exe"))["structuredContent"]["dos_path"]
        r = s.call("run", E(exe=exe64, args=["--crash"], timeout_ms=60000), allow_error=True)
        c4 = (r["structuredContent"].get("crash") or {}) if not r["isError"] else {}
        text4 = open(c4["path"]).read() if c4.get("path") else ""
        if "x64 view" not in text4 or " rip:" not in text4 or " rax:" not in text4:
            raise Fail(f"an x64 process's crash report has no x64 view: {(c4.get('head') or r['structuredContent'])!s:.800}")
        print("  ASSERT ok: an x64 process's report shows its x64 registers (x64 view)")
        # a fault in a hybrid (ARM64X) system DLL of an x64 process is ARM64EC code: no x64 view, even
        # though ARM64X relocations make the DLL's header say AMD64
        r = s.call("run", E(exe=exe64, args=["--crash-in-system-dll"], timeout_ms=60000), allow_error=True)
        c5 = (r["structuredContent"].get("crash") or {}) if not r["isError"] else {}
        text5 = open(c5["path"]).read() if c5.get("path") else ""
        bt5 = text5.split("Backtrace:", 1)[-1].splitlines()[1:2]
        if not text5 or "x64 view" in text5 or not bt5 or "ntdll" not in bt5[0]:
            raise Fail(f"a fault in ntdll of an x64 process: no report, an x64 view, or not in ntdll: "
                       f"{(text5[:1500] or r['structuredContent'])!s:.1500}")
        print("  ASSERT ok: a fault in a hybrid system DLL of an x64 process has no x64 view")
        # a fault in x64 code outside any module (a JIT's): the ARM64EC code bitmap says x64
        r = s.call("run", E(exe=exe64, args=["--crash-in-jit"], timeout_ms=60000), allow_error=True)
        c6 = (r["structuredContent"].get("crash") or {}) if not r["isError"] else {}
        text6 = open(c6["path"]).read() if c6.get("path") else ""
        if "x64 view" not in text6 or "mov dword ptr" not in text6:
            raise Fail(f"a fault in x64 JIT code: no x64 view or x64 disassembly: "
                       f"{(text6[:1500] or r['structuredContent'])!s:.1500}")
        print("  ASSERT ok: a fault in x64 code outside any module (JIT) shows the x64 view")
    if os.environ.get("VMMATE_CRASH_NOTICE") != "0":
        crash_notice_launches(s, E, exe)
        return
    # a person's launch: the dialog, in vmmate's words (no CodeWeavers link), and the report all the same
    s.call("launch", E(exe=exe, args=["--crash"], ready_ms=3000, crash_dialog=True), allow_error=True)
    dlg = wait_for(s, E, title="Program Error")
    texts = " ".join(x.get("title") or "" for x in controls(s, E, dlg["hwnd"]))
    if "codeweavers" in texts.lower() or "vmmate" not in texts:
        raise Fail(f"crash dialog wording: {texts!r}")
    print("  ASSERT ok: a person's launch shows the crash dialog in vmmate's wording")
    s.call("close", E(hwnd=dlg["hwnd"]))
    for _ in range(40):
        lg = s.call("run_log", E(lines=10))["structuredContent"]
        if "Backtrace:" in ((lg.get("crash") or {}).get("head") or ""):
            break
        time.sleep(0.5)
    else:
        raise Fail(f"no crash report after the dialog closed: {lg.get('crash')}")
    # a launched app's crash is in status too (its live record)
    st = s.call("status", E())["structuredContent"]["status"][0]
    if (st.get("crash") or {}).get("path") != lg["crash"]["path"]:
        raise Fail(f"status does not carry the launched app's crash: {st.get('crash')}")
    print("  ASSERT ok: the report was saved after the dialog; status and run_log carry it")
    s.call("stop", E())


def crash_notice_launches(s, E, exe):
    """A person's launch with the crash notice on (crashnotice.rs, docs/designs/crash-notice.md): no
    winedbg dialog ever; a fault before ready ends the launch with the report (app_exited_early, which
    the menu-bar app shows), one under a live window becomes the launch's notice in status; each leaves
    its report in the guest's C:\\ProgramData\\vmmate\\crashes."""
    guest = os.path.join(ENV_CREATED["dir"], "drive_c", "ProgramData", "vmmate", "crashes")

    def reports():
        return set(os.listdir(guest)) if os.path.isdir(guest) else set()

    def guest_report(before, what):
        for _ in range(20):
            new = sorted(reports() - before)
            for n in new:
                with open(os.path.join(guest, n), errors="replace") as f:
                    t = f.read()
                if "fixture.exe" in t and "Backtrace:" in t:
                    return n
            time.sleep(0.5)
        raise Fail(f"{what}: no new report naming fixture.exe in {guest} (new: {sorted(reports() - before)})")

    def notice(run, what):
        for _ in range(60):
            st = s.call("status", E())["structuredContent"]["status"][0]
            n = st.get("crash_notice") or {}
            if n.get("run") == run:
                if n.get("program") != "fixture.exe" or not n.get("details"):
                    raise Fail(f"{what}: crash notice {n}")
                return n
            time.sleep(0.5)
        raise Fail(f"{what}: no crash notice for launch {run}: {json.dumps(st)[:800]}")

    def no_dialog(what):
        wins = s.call("windows", E())["structuredContent"]["windows"]
        if any(w["title"] in ("Program Error", "Program Error Details", "Wine Debugger") for w in wins):
            raise Fail(f"a crash dialog is open after {what} with the crash notice on: {wins}")

    # a fault at the program's start: the launch ends with the report (app_exited_early) when the
    # program is gone before ready, else (winedbg's console window made it ready) the launch's notice
    before = reports()
    r = s.call("launch", E(exe=exe, args=["--crash"], ready_ms=3000, crash_dialog=True), allow_error=True)
    out = r["structuredContent"]
    if r["isError"]:
        err = out.get("error") or {}
        head = ((err.get("report") or {}).get("crash") or {}).get("head") or ""
        if err.get("kind") != "app_exited_early" or "Backtrace:" not in head:
            raise Fail(f"a person's launch that faults at its start: {json.dumps(out)[:800]}")
        how = "ends with the report (app_exited_early)"
    else:
        n = notice(out.get("run"), "a launch that faulted at its start and was ready")
        how = f"was ready ({[w.get('title') for w in out.get('windows') or []]}), then its notice ({n.get('why')})"
        s.call("stop", E())
    name = guest_report(before, "a launch that faulted at its start")
    time.sleep(2)
    no_dialog("a launch that faulted at its start")
    print(f"  ASSERT ok: a person's launch that faults at its start {how}, "
          f"no dialog, report {name} in C:\\ProgramData\\vmmate\\crashes")
    # a fault under a live window: the launch's one notice in status, no dialog
    before = reports()
    r = s.call("launch", E(exe=exe, args=["--crash-after", "3000"], ready_ms=5000, crash_dialog=True),
               allow_error=True)
    out = r["structuredContent"]
    cn = out.get("crash_notice") or {}
    if r["isError"] or cn.get("armed") is not True or cn.get("boxes_off") is not True:
        raise Fail(f"a person's launch with the crash notice on is not armed with the boxes off: {json.dumps(out)[:800]}")
    n = notice(out.get("run"), "a fault under a live window")
    name = guest_report(before, "a fault under a live window")
    time.sleep(2)
    no_dialog("a fault under a live window")
    print(f"  ASSERT ok: a fault under a live window is the launch's notice in status ({n.get('why')}), "
          f"no dialog, report {name} in C:\\ProgramData\\vmmate\\crashes")
    s.call("stop", E())


def scenario_busy(s, E):
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    block_s = 12.0  # Windows (and Wine) call a thread hung after 5 s without reading messages
    t0 = time.monotonic()
    s.call("launch", E(exe=exe, args=["--busy", str(int(block_s * 1000))], ready_ms=1000))
    want = (30, 144, 60)

    def window():
        wins = s.call("windows", E())["structuredContent"]["windows"]
        return next((x for x in wins if x["title"] == "vmmate busy"), None)

    def centre(w):
        t = time.monotonic()
        shot = s.call("screenshot", E(hwnd=w["hwnd"]), allow_error=True)
        if shot["isError"]:
            raise Fail(f"screenshot failed: {shot['structuredContent']}")
        sw, sh, px = png_rgb(base64.b64decode(shot["content"][1]["data"]))
        return px(sw // 2, sh // 2), shot["structuredContent"], time.monotonic() - t

    w = None
    while time.monotonic() - t0 < block_s - 2:
        w = window()
        if w and w.get("hung"):
            break
        time.sleep(0.5)
    if not (w and w.get("hung")):
        raise Fail(f"window never reported hung while its thread was blocked (last: {w})")
    c, info, took = centre(w)
    if c == want or not info.get("blank"):
        raise Fail(f"client {c} ({info}) while the thread was blocked: expected an unpainted, blank frame")
    if took > 3:
        raise Fail(f"screenshot of a hung window took {took:.1f} s (should fail fast to the frame)")
    print(f"  ASSERT ok: hung at {time.monotonic() - t0:.1f}s, screenshot in {took:.1f}s = blank frame, centre {c}")
    while time.monotonic() - t0 < block_s + 10:
        w = window()
        if w and not w.get("hung"):
            c, info, _ = centre(w)
        if w and not w.get("hung") and c == want:
            print(f"  ASSERT ok: responsive again and painted {c} at {time.monotonic() - t0:.1f}s")
            s.call("stop", E())
            return
        time.sleep(0.5)
    raise Fail(f"after the block: window {w}, client centre {c}, want {want} and not hung")


def scenario_fg_input(s, E):
    """Foreground input (games-steam.md finding 2): `key`/`click` make their window the
    foreground window and send the environment's keyboard and mouse, so a window that acts on
    input only while foreground sees it through window messages, raw input, DirectInput 8
    (foreground and background devices) and GetAsyncKeyState; `focus: false` changes nothing.
    Two runs of the fixture: raw input, then DirectInput (Wine's DirectInput 8 takes the
    process's raw input registration)."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    path = "C:\\vmmate\\fginput.log"

    def log():
        art = s.call("collect_artifacts", E(paths=[path], wait_ms=8000))["structuredContent"]["artifacts"][0]
        return open(art["saved"]).read().splitlines()

    def until(pred, what, secs=6.0):
        deadline = time.monotonic() + secs
        while True:
            lines = log()
            if pred(lines):
                return lines
            if time.monotonic() > deadline:
                raise Fail(f"{what}; log:\n" + "\n".join(lines[-60:]))
            time.sleep(0.3)

    def has_all(want, n):
        return lambda l: all(w in l[n:] for w in want)

    for mode in ("raw", "dinput"):
        print(f"  -- {mode}")
        s.call("launch", E(exe=exe, args=["--fg-input"] + (["dinput"] if mode == "dinput" else []), ready_ms=4000))
        lines = until(lambda l: any(x.startswith("ready ") for x in l) and "decoy foreground=1" in l,
                      "the window or its decoy did not come up")
        ready = next(x for x in lines if x.startswith("ready "))
        if ("raw=1" if mode == "raw" else "dinput=4") not in ready:
            raise Fail(f"{mode} set-up failed: {ready}")
        wins = s.call("windows", E())["structuredContent"]["windows"]
        main_w = next((w for w in wins if w["title"] == "vmmate fginput"), None)
        decoy = next((w for w in wins if w["title"] == "vmmate fginput decoy"), None)
        if not (main_w and decoy):
            raise Fail(f"windows missing: {[w['title'] for w in wins]}")
        print(f"  ASSERT ok: {ready}; the decoy holds the foreground")

        # 1. focus false: the key is only posted; the window is not foreground and ignores it.
        n = len(log())
        r = s.call("key", E(hwnd=main_w["hwnd"], key="q", focus=False, sync=True))["structuredContent"]
        if "focus" in r or r.get("delivery"):
            raise Fail(f"focus false reported a focus change: {r}")
        time.sleep(0.5)
        new = log()[n:]
        if "ignored wm_keydown vk=0x51 ctrl=0 shift=0" not in new:
            raise Fail(f"posted key not seen as ignored: {new}")
        leaked = [x for x in new if x.startswith("accept") or "raw_" in x or "di_" in x or "async" in x
                  or x.startswith("activate")]
        if leaked:
            raise Fail(f"focus false activated the window or reached other input paths: {leaked}")
        print("  ASSERT ok: focus false: posted WM_KEYDOWN only, the window stayed in the background (ignored it)")

        # 2. key (default focus): activation in Windows' order, then every input path sees the key.
        n = len(log())
        r = s.call("key", E(hwnd=main_w["hwnd"], key="b", sync=True))["structuredContent"]
        if r.get("delivery") != "input" or not r.get("focus", {}).get("foreground"):
            raise Fail(f"key was not foreground input: {r}")
        want = ["accept wm_keydown vk=0x42 ctrl=0 shift=0", "accept async vk=0x42"]
        want += ["accept raw_key vk=0x42"] if mode == "raw" else ["accept di_kbd_fg dik=0x30", "accept di_kbd_bg dik=0x30"]
        new = until(has_all(want, n), f"key b: not all of {want}")[n:]
        order = [new.index(x) for x in ("activateapp 1", "activate 1", "setfocus", want[0])]
        if order != sorted(order):
            raise Fail(f"activation order: {new}")
        print(f"  ASSERT ok: key b ({r['focus']['ms']} ms to activate): WM_ACTIVATEAPP, WM_ACTIVATE, WM_SETFOCUS, "
              f"then {', '.join(w.split()[1] for w in want)} while foreground")

        # 3. a chord: modifiers held for every reader.
        n = len(log())
        s.call("key", E(hwnd=main_w["hwnd"], key="ctrl+shift+e"))
        want = ["accept wm_keydown vk=0x45 ctrl=1 shift=1", "accept async vk=0x11", "accept async vk=0x10"]
        want += ["accept raw_key vk=0x45"] if mode == "raw" else ["accept di_kbd_fg dik=0x12"]
        until(has_all(want, n), f"ctrl+shift+e: not all of {want}")
        print("  ASSERT ok: ctrl+shift+e: GetKeyState and GetAsyncKeyState see ctrl and shift held")

        # 4. click (default focus): hardware mouse; the window already is foreground.
        n = len(log())
        r = s.call("click", E(hwnd=main_w["hwnd"], x=60, y=60, sync=True))["structuredContent"]
        if r.get("delivery") != "input" or not r["focus"].get("already"):
            raise Fail(f"click was not foreground input on the active window: {r}")
        want = ["accept wm_lbuttondown", "accept async vk=0x01"]
        want += ["accept raw_mouse down"] if mode == "raw" else ["accept di_mouse_fg b0", "accept di_mouse_bg b0"]
        until(has_all(want, n), f"click: not all of {want}")
        print(f"  ASSERT ok: click: {', '.join(w.split(' ', 1)[1] for w in want)}")

        # 5. input for the decoy moves the foreground there: the window deactivates; only a
        #    background DirectInput device (and the desktop's async key state) still sees keys.
        n = len(log())
        r = s.call("key", E(hwnd=decoy["hwnd"], key="d", hold_ms=120, sync=True))["structuredContent"]
        if r.get("delivery") != "input":
            raise Fail(f"key to the decoy was not foreground input: {r}")
        if mode == "dinput":
            new = until(lambda l: "ignored di_kbd_bg dik=0x20" in l[n:], "background DirectInput missed d")[n:]
        else:
            new = until(lambda l: "ignored async vk=0x44" in l[n:], "async key state missed d")[n:]
        for x in ("activateapp 0", "decoy activateapp 1"):
            if x not in new:
                raise Fail(f"no {x!r} when the decoy took the foreground: {new}")
        fg_only = [x for x in new if ("0x44" in x and "async" not in x) or ("dik=0x20" in x and "di_kbd_bg" not in x)]
        # Known Wine gap: its DirectInput unacquires DISCL_FOREGROUND devices
        # only when another window of the same thread activates (a WH_CBT hook), and hands raw
        # input the background device registered as RIDEV_INPUTSINK to every acquired device; so
        # the foreground device still reads keys once another process holds the foreground.
        gap = [x for x in fg_only if x.startswith("ignored di_kbd_fg ")]
        if gap:
            print(f"  KNOWN GAP (Wine dinput, not delivery): {gap}")
        fg_only = [x for x in fg_only if x not in gap]
        if fg_only:
            raise Fail(f"foreground-only readers saw a key sent to another window: {fg_only}")
        print("  ASSERT ok: key to another window: WM_ACTIVATEAPP 0 here; foreground-only readers did not see it"
              + (", the background DirectInput device did" if mode == "dinput" else ""))
        s.call("stop", E())


def scenario_tray(s, E):
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--tray"], ready_ms=2000))
    log = lambda wait: open(s.call("collect_artifacts", E(paths=["C:\\vmmate\\tray.txt"], wait_ms=wait))
                            ["structuredContent"]["artifacts"][0]["saved"]).read()
    first = log(8000)
    if "add true version true" not in first:
        raise Fail(f"Shell_NotifyIcon add/set-version failed: {first!r}")
    print("  ASSERT ok: Shell_NotifyIcon NIM_ADD + NIM_SETVERSION(4) succeeded")
    tray = None
    for _ in range(20):
        wins = s.call("windows", E())["structuredContent"]["windows"]
        tray = next((w for w in wins if w.get("class") == "Shell_TrayWnd" and w.get("visible", True)), None)
        if tray:
            break
        time.sleep(0.5)
    if not tray:
        raise Fail(f"no visible notification area (Shell_TrayWnd) after NIM_ADD: {wins}")
    shot = s.call("screenshot", E(hwnd=tray["hwnd"]), allow_error=True)
    if shot["isError"]:
        raise Fail(f"tray screenshot failed: {shot['structuredContent']}")
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "tray.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    red = [(x, y) for y in range(h) for x in range(min(w, 40)) if px(x, y) == (255, 0, 0)]
    if not red:
        raise Fail(f"the red icon is not drawn in the tray ({w}x{h}, source {shot['structuredContent'].get('source')})")
    x0, y0 = red[len(red) // 2]
    print(f"  ASSERT ok: red icon drawn in the tray at ({x0},{y0}) of {w}x{h}")
    s.call("click", E(hwnd=tray["hwnd"], x=x0, y=y0))
    got = ""
    for _ in range(10):
        got = log(2000)
        if "delete true" in got:
            break
        time.sleep(0.5)
    for want in ("event 0x201 id 7", "event 0x202 id 7", "event 0x400 id 7", "delete true"):
        if want not in got:
            raise Fail(f"owner did not get {want!r} after a click on its icon: {got!r}")
    print("  ASSERT ok: click -> WM_LBUTTONDOWN/UP + NIN_SELECT (version 4) reached the owner; it deleted its icon")
    for _ in range(20):
        wins = s.call("windows", E())["structuredContent"]["windows"]
        if not any(w.get("class") == "Shell_TrayWnd" and w.get("visible", True) for w in wins):
            print("  ASSERT ok: notification area hidden again with no icons")
            s.call("stop", E())
            return
        time.sleep(0.5)
    raise Fail("notification area still visible after its last icon was deleted")


def scenario_installer(s, E):
    """Eng review D5: a first-run installer runs visibly (display "desktop", the Rust boot
    step) from a hash-pinned copy. The fixture's licence-free stand-in (--installer) must
    show its dialog as a real on-screen macOS window; Yes installs, the files appear."""
    sha = hashlib.sha256(open(FIX, "rb").read()).hexdigest()
    exe = "C:\\vmmate\\setup\\fixture-setup.exe"
    bad = s.call("install", E(path=FIX, dest=exe, sha256="0" * 64), allow_error=True)
    if not bad["isError"] or bad["structuredContent"]["error"]["kind"] != "policy_violation":
        raise Fail(f"a wrong pin was not refused: {bad['structuredContent']}")
    s.call("install", E(path=FIX, dest=exe, sha256=sha))
    print(f"  ASSERT ok: wrong pin refused; staged with sha256 {sha[:12]}")
    s.call("launch", E(exe=exe, args=["--installer"], display="desktop", ready_ms=2000))
    dlg = wait_for(s, E, title="vmmate fixture setup", cls="#32770", tries=40)
    host = []
    for _ in range(20):
        host = s.call("windows", E(host=True))["structuredContent"]["host_windows"]
        mac = [w for w in host if w["onscreen"] and w["width"] >= 100 and w["height"] >= 60
               and w["title"] in ("", "vmmate fixture setup")]
        if mac:
            break
        time.sleep(0.5)
    else:
        raise Fail(f"no on-screen macOS window for the installer dialog: {host}")
    print(f"  ASSERT ok: installer visible as macOS window {mac[0]['id']} "
          f"{mac[0]['width']:.0f}x{mac[0]['height']:.0f} title {mac[0]['title']!r}")
    shot = s.call("screenshot", E(hwnd=dlg["hwnd"], full=True))
    open(os.path.join(OUT, "installer.png"), "wb").write(base64.b64decode(shot["content"][1]["data"]))
    press(s, E, dlg, "&Yes")
    wait_for(s, E, title="vmmate fixture setup", gone=True)
    arts = s.call("collect_artifacts", E(paths=["C:\\Program Files\\vmmate fixture\\app.txt",
                                                "C:\\users\\Public\\vmmate fixture tools\\Done.txt"],
                                         wait_ms=5000))["structuredContent"]
    if arts.get("missing"):
        raise Fail(f"installed files missing: {arts['missing']}")
    print("  ASSERT ok: Yes installed the program file and the shared tools folder")
    s.call("stop", E())


def vmmate_d3d_ran(s, E):
    """vmmate_d3d.dll served the app: it appended to C:\\vmmate\\d3d.log (VMMATE_D3D_LOG, which
    the controller sets for d3d11/d3d9="vmmate" launches). The adapter name no longer says so: since
    quickfix-ident (5ada6b8da) DXGI, D3D9 and DirectDraw report win32u's GPU identity ("Apple M2")."""
    art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\d3d.log"], wait_ms=3000), allow_error=True)
    if art["isError"]:
        return False
    saved = [a.get("saved") for a in art["structuredContent"].get("artifacts", [])]
    return any(p and os.path.getsize(p) > 0 for p in saved)


def collect_json(s, E, path, wait_ms):
    """A JSON report the app writes: collected again while it is still empty or partly
    written (collect_artifacts returns as soon as the file exists; a loaded machine
    showed an empty d3d.txt)."""
    deadline = time.monotonic() + wait_ms / 1000 + 5
    while True:
        art = s.call("collect_artifacts", E(paths=[path], wait_ms=wait_ms))["structuredContent"]["artifacts"][0]
        try:
            return json.loads(open(art["saved"]).read())
        except ValueError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.3)


def scenario_d3d11(s, E):
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--d3d11"], ready_ms=3000, d3d11="vmmate"))
    rep = collect_json(s, E, "C:\\vmmate\\d3d.txt", 8000)
    if "error" in rep or not vmmate_d3d_ran(s, E):
        raise Fail(f"not VMMate's Direct3D: {rep}")
    print(f"  device: {rep['adapter']} feature level {rep['feature_level']}")
    time.sleep(1)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "d3d11.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    got = px(w // 2, h // 2)
    if max(abs(a - b) for a, b in zip(got, (255, 128, 0))) > 24:
        raise Fail(f"screen centre is {got}, cleared (255, 128, 0) (source {info['source']})")
    print(f"  ASSERT ok: Direct3D 11 clear on screen {got} via {info['source']}")
    s.call("stop", E())


def scenario_d3d11_draw(s, E):
    """M2 step 6e: the fixture's triangle (vertex buffer, input layout, DXBC VS/PS, constant
    buffers; crates/vmmate-fixture/src/d3d_scene.rs) recorded by vmmate-d3d, executed on
    Metal by winemagic's GPU executor and presented into the window's frame."""
    inside, clear = (153, 51, 51), (0, 0, 255)
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--d3d11-draw"], ready_ms=3000, d3d11="vmmate"))
    rep = collect_json(s, E, "C:\\vmmate\\d3d.txt", 8000)
    if "error" in rep or not vmmate_d3d_ran(s, E):
        raise Fail(f"not VMMate's Direct3D: {rep}")
    # GPU completion: an event query polled until TRUE and EnqueueSetEvent, after
    # the first frame was recorded; both must complete (from the executor, not at
    # submission) within the fixture's 5 s limit.
    fence = collect_json(s, E, "C:\\vmmate\\d3d-fence.txt", 12000)
    if not (fence.get("event_query") and fence.get("enqueue_set_event")):
        raise Fail(f"GPU completion never reported: {fence}")
    print(f"  ASSERT ok: event query done after {fence['polls']} polls / {fence['query_us']} us; EnqueueSetEvent set")
    # Later frames go through Present1 with a dirty rect: copied as a region only.
    for _ in range(10):
        log = json.dumps(s.call("run_log", E(lines=400))["structuredContent"])
        if "presents copy only their dirty region" in log:
            break
        time.sleep(0.3)
    else:
        raise Fail("Present1 dirty rects never reached the frame as a region copy")
    print("  ASSERT ok: Present1 dirty rects copied as regions")
    time.sleep(1)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "d3d11-draw.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if info["source"] == "host_window":
        raise Fail("screenshot fell back to the macOS window: the frame stayed blank")
    # client pixel (x, y) <-> NDC (2x/w - 1, 1 - 2y/h); triangle (-0.5,-0.5) (0.5,-0.5) (0,0.5)
    checks = [("triangle centre", (w // 2, h // 2), inside),
              ("inside near bottom-left vertex", (w * 3 // 10, h * 29 // 40), inside),
              ("top-left corner", (2, 2), clear), ("top-right corner", (w - 3, 2), clear),
              ("bottom-left corner", (2, h - 3), clear), ("bottom-right corner", (w - 3, h - 3), clear),
              ("right of the apex", (w * 7 // 10, h // 4), clear)]
    for name, (x, y), want in checks:
        got = px(x, y)
        if got != want:
            raise Fail(f"{name} ({x},{y}) is {got}, want {want} (source {info['source']}, {w}x{h})")
        print(f"  ASSERT ok: {name} ({x},{y}) = {got}")
    s.call("stop", E())


def scenario_d3d9_draw(s, E, fix=None, display=None, keep=False):
    """The fixture's --d3d9-draw scene (crates/vmmate-fixture/src/d3d9_draw.rs) through
    VMMate's Direct3D 9: Direct3DCreate9 from the prefix's d3d9.dll forwarder, recorded by
    vmmate_d3d.dll, executed on Metal, presented into the frame. Quadrants: red fan (top
    left), 2x2 texture green/yellow/magenta/white (top right), shader orange (bottom left),
    indexed cyan (bottom right), blue clear nowhere."""
    exe = s.call("install", E(path=fix or FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--d3d9-draw"], ready_ms=3000, d3d9="vmmate",
                       **({"display": display} if display else {})))
    rep = collect_json(s, E, "C:\\vmmate\\d3d9.txt", 8000)
    if "error" in rep or not vmmate_d3d_ran(s, E):
        raise Fail(f"not VMMate's Direct3D 9: {rep}")
    print(f"  device: {rep['adapter']} back buffer {rep['width']}x{rep['height']}")
    time.sleep(1.5)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "d3d9-draw.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if info["source"] == "host_window":
        raise Fail("screenshot fell back to the macOS window: the frame stayed blank")
    red, green, yellow, magenta, white = (255, 0, 0), (0, 255, 0), (255, 255, 0), (255, 0, 255), (255, 255, 255)
    orange, cyan = (255, 128, 0), (0, 255, 255)
    hw, hh = w // 2, h // 2
    checks = [("fan centre", (w // 4, h // 4), red),
              ("fan's last pixel", (hw - 1, hh - 1), red), ("fan's first pixel", (0, 0), red),
              ("texel (0,0)", (hw + hw // 4, hh // 4), green), ("texel (1,0)", (w - 1 - hw // 4, hh // 4), yellow),
              ("texel (0,1)", (hw + hw // 4, hh - 1 - hh // 4), magenta), ("texel (1,1)", (w - 1 - hw // 4, hh - 1 - hh // 4), white),
              ("texture's first pixel", (hw, 0), green), ("texture's last pixel", (w - 1, hh - 1), white),
              ("shader quad", (w // 4, h * 3 // 4), orange), ("indexed quad", (w * 3 // 4, h * 3 // 4), cyan)]
    if "scale" in info:
        # a Retina frame scaled to client units: pixels on a quadrant's edge are blends
        checks = [c for c in checks if "pixel (" not in c[0] and "first pixel" not in c[0] and "last pixel" not in c[0]]
    for name, (x, y), want in checks:
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > 1:
            raise Fail(f"{name} ({x},{y}) is {got}, want {want} (source {info['source']}, {w}x{h})")
        print(f"  ASSERT ok: {name} ({x},{y}) = {got}")
    if not keep:
        s.call("stop", E())


def scenario_d3d9_draw_desktop(s, E):
    """d3d9-draw in display "desktop" (winemagic plus the presenter): the window's frame (the
    screenshot) and what the presenter's Mac window shows, read back from the IOSurface its layer
    composites (the presenter's VMMATE_PRESENT_DUMP test hook, test-hooks build in
    target/hooks; no screen capture, no permission), both hold the four quadrants."""
    dump = os.path.join(OUT, "present-dump")
    shutil.rmtree(dump, ignore_errors=True)
    os.makedirs(dump)
    scenario_d3d9_draw(s, E, display="desktop", keep=True)
    win = wait_for(s, E, title="vmmate d3d9 draw", tries=20)
    path = os.path.join(dump, f"{win['hwnd']:x}.bgra")
    for _ in range(40):
        if os.path.isfile(path):
            break
        time.sleep(0.25)
    else:
        raise Fail(f"the presenter dumped nothing for hwnd {win['hwnd']:#x} (VMMATE_PRESENT={PRESENT_HOOKS}): "
                   f"{sorted(os.listdir(dump))}")
    time.sleep(1.0)  # a later dump: the newest presents
    raw = open(path, "rb").read()
    w, h, row = struct.unpack_from("<III", raw, 0)
    px = lambda x, y: tuple(raw[12 + y * row + x * 4 + i] for i in (2, 1, 0))  # BGRA -> RGB
    print(f"  presenter surface {w}x{h} (row {row} bytes)")
    hw, hh = w // 2, h // 2
    checks = [("fan centre", (w // 4, h // 4), (255, 0, 0)), ("texel (1,1)", (w - 1 - hw // 4, hh - 1 - hh // 4), (255, 255, 255)),
              ("shader quad", (w // 4, h * 3 // 4), (255, 128, 0)), ("indexed quad", (w * 3 // 4, h * 3 // 4), (0, 255, 255))]
    for name, (x, y), want in checks:
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > 1:
            raise Fail(f"presenter surface: {name} ({x},{y}) is {got}, want {want} ({w}x{h})")
        print(f"  ASSERT ok: presenter surface {name} ({x},{y}) = {got}")
    s.call("stop", E())


def scenario_d3d9_draw_nonx(s, E):
    """d3d9-draw with the 32-bit fixture's IMAGE_DLLCHARACTERISTICS_NX_COMPAT cleared, like
    most pre-2010 32-bit games (TrackMania Nations Forever): Wine then maps every view of
    the process executable, and a frame file mapped that way could not be made resident by
    Metal, so every GPU present failed and the window stayed white."""
    img = bytearray(open(FIX32, "rb").read())
    pe = struct.unpack_from("<I", img, 0x3C)[0]
    off = pe + 24 + 70  # OptionalHeader.DllCharacteristics
    struct.pack_into("<H", img, off, struct.unpack_from("<H", img, off)[0] & ~0x100)
    path = os.path.join(OUT, "fixture-nonx.exe")
    open(path, "wb").write(img)
    print(f"  32-bit fixture without NX_COMPAT: DllCharacteristics {struct.unpack_from('<H', img, off)[0]:#06x}")
    scenario_d3d9_draw(s, E, fix=path)


def scenario_ddraw_draw(s, E):
    """The 32-bit fixture's --ddraw-draw scene (crates/vmmate-fixture/src/ddraw_draw.rs)
    through vmmate's DirectDraw 7 + Direct3D 7 (`ddraw: "vmmate"`, crates/vmmate-d3d/src/d3d9/
    ddraw.rs) on its Direct3D 9: a Blitz3D-shaped frame (windowed primary + clipper, 3D
    offscreen back buffer with a Z buffer, Blt to the primary). Quadrants: D3D7 red quad (top
    left), 2x2 texture surface green/yellow/magenta/white (top right), DDBLT_COLORFILL orange
    (bottom left), colour-keyed BltFast: cyan left half, blue clear through the key (bottom
    right)."""
    exe = s.call("install", E(path=FIX32, dest="C:\\apps\\fx\\fixture32.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--ddraw-draw"], ready_ms=3000, ddraw="vmmate"))
    try:
        rep = collect_json(s, E, "C:\\vmmate\\ddraw.txt", 8000)
    except KeyError:
        # no report: the fixture crashed or hung; its last started step names where
        art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\ddraw-step.txt"]))["structuredContent"]["artifacts"][0]
        raise Fail(f"no DirectDraw report; last step started: {art.get('text')!r}")
    if "error" in rep or not rep.get("ok"):
        raise Fail(f"DirectDraw setup failed: {rep}")
    time.sleep(1.5)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "ddraw-draw.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if info["source"] == "host_window":
        raise Fail("screenshot fell back to the macOS window: the frame stayed blank")
    red, green, yellow, magenta, white = (255, 0, 0), (0, 255, 0), (255, 255, 0), (255, 0, 255), (255, 255, 255)
    orange, cyan, blue = (255, 128, 0), (0, 255, 255), (0, 0, 255)
    hw, hh = w // 2, h // 2
    checks = [("D3D7 quad", (w // 4, h // 4), red),
              ("texel (0,0)", (hw + hw // 4, hh // 4), green), ("texel (1,0)", (w - 1 - hw // 4, hh // 4), yellow),
              ("texel (0,1)", (hw + hw // 4, hh - 1 - hh // 4), magenta), ("texel (1,1)", (w - 1 - hw // 4, hh - 1 - hh // 4), white),
              ("colour fill", (w // 4, h * 3 // 4), orange),
              ("keyed blit, opaque half", (hw + hw // 4, h * 3 // 4), cyan),
              ("keyed blit, keyed half", (w - 1 - hw // 4, h * 3 // 4), blue)]
    for name, (x, y), want in checks:
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > 1:
            raise Fail(f"{name} ({x},{y}) is {got}, want {want} (source {info['source']}, {w}x{h})")
        print(f"  ASSERT ok: {name} ({x},{y}) = {got}")
    s.call("stop", E())


def scenario_d3d11_compute(s, E):
    """Compute shaders and UAVs (protocol 1.3): the fixture's d3d_compute.rs scene.
    Each frame a compute shader fills a UAV texture with a 16-pixel checkerboard that is
    copied into the back buffer, a second writes the triangle's vertex buffer, and the
    d3d_scene triangle is drawn from it; once at start a DispatchIndirect sum + UAV clear
    is read back through Map(READ) word by word, and 2000 dispatches are timed in-app."""
    inside = (153, 51, 51)
    a, b = (0, 204, 102), (153, 0, 204)
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--d3d11-compute"], ready_ms=3000, d3d11="vmmate"))
    rep = collect_json(s, E, "C:\\vmmate\\d3d.txt", 8000)
    if "error" in rep or not vmmate_d3d_ran(s, E):
        raise Fail(f"not VMMate's Direct3D: {rep}")
    rep = collect_json(s, E, "C:\\vmmate\\d3d-compute.txt", 15000)
    if not rep.get("sum_ok"):
        raise Fail(f"compute readback not exact: {rep}")
    print(f"  ASSERT ok: DispatchIndirect + UAV clear read back exactly ({rep['dispatches']} dispatches timed: "
          f"{rep['record_us_per_dispatch']} us recording, {rep['total_us_per_dispatch']} us through the GPU per dispatch)")
    time.sleep(1)
    shot = s.call("screenshot", E(), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "d3d11-compute.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if info["source"] == "host_window":
        raise Fail("screenshot fell back to the macOS window: the frame stayed blank")
    fill = lambda x, y: a if ((x // 16) ^ (y // 16)) & 1 else b
    checks = [("triangle centre", (w // 2, h // 2), inside),
              ("inside near bottom-left vertex", (w * 3 // 10, h * 29 // 40), inside)]
    checks += [(f"checkerboard ({x},{y})", (x, y), fill(x, y))
               for x, y in [(2, 2), (18, 2), (2, 18), (18, 18), (w - 3, 2), (2, h - 3), (w - 3, h - 3), (w * 7 // 10, h // 4)]]
    for name, (x, y), want in checks:
        got = px(x, y)
        if got != want:
            raise Fail(f"{name} ({x},{y}) is {got}, want {want} (source {info['source']}, {w}x{h})")
        print(f"  ASSERT ok: {name} = {got}")
    s.call("stop", E())


# --- serial ----------------------------------------------------------
# A pty pair is the fake device: the slave node is attached to the environment as COMn, the
# master stays here and answers the fixture's line protocol (serial.rs in the fixture) with
# what this side of the device sees (termios speed/parity/stop bits, exact bytes). A second
# pty, never attached, must stay unreachable. Nothing touches a real device node.
# Enumeration includes WMI three ways (the fixture's wmi.rs: IWbemLocator, SWbemLocator, the
# winmgmts: moniker a 32-bit Delphi app uses; Win32_PnPEntity, Win32_SerialPort, MSSerial_PortName,
# engine patch 0031), also from the 32-bit build.
# Usage: VMMATE_WINE_APP=<Wine.app> scripts/e2e.py serial [base]
SERIAL_WMI_STEPS = ("wmi-pnpentity", "wmi-scripting-pnpentity", "wmi-moniker-pnpentity", "wmi-serialport",
                    "wmi-scripting-serialport", "wmi-msserial-portname")
FIX32 = os.environ.get("VMMATE_FIXTURE32") or (
    None if ARCH == "arm64" else os.path.join(ROOT, "target/i686-pc-windows-gnu/release/vmmate-fixture.exe"))
def _serial_host(master, slave, stop, seen):
    import select
    import termios

    def desc():
        a = termios.tcgetattr(slave)
        cflag, speed = a[2], a[5]
        flags = ["cs8"] if cflag & termios.CSIZE == termios.CS8 else []
        flags += [n for n, b in (("parenb", termios.PARENB), ("parodd", termios.PARODD), ("cstopb", termios.CSTOPB)) if cflag & b]
        return f"{speed} " + " ".join(flags)

    buf = b""

    def more(t=0.2):
        nonlocal buf
        r, _, _ = select.select([master], [], [], t)
        if r:
            chunk = os.read(master, 4096)
            seen["rx"] += len(chunk)
            buf += chunk

    while not stop.is_set():
        try:
            more()
        except OSError:
            break
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            if line.startswith(b"HELLO "):
                d = desc()
                seen["termios"].append(d)
                os.write(master, f"ACK {d}\n".encode())
            elif line == b"DATA 256":
                t0 = time.monotonic()
                while len(buf) < 256 and time.monotonic() - t0 < 10:
                    more(0.5)
                data, buf = buf[:256], buf[256:]
                seen["data_exact"] = data == bytes(range(256))
                os.write(master, bytes(range(255, -1, -1)))
                os.write(master, f"ACK DATA 256 {'exact' if seen['data_exact'] else 'mismatch'}\n".encode())
            elif line == b"BYE":
                seen["bye"] = True


def scenario_serial(s, E):
    import pty
    import threading
    import tty
    master, slave = pty.openpty()
    tty.setraw(slave)
    dev = os.ttyname(slave)
    m2, s2 = pty.openpty()
    other = os.ttyname(s2)
    os.set_blocking(m2, False)
    try:
        lst = s.call("serial_list", E())["structuredContent"]
        if lst.get("ports") or any(d["attached"] for d in lst["devices"]):
            raise Fail(f"a new environment must have no serial devices: {lst}")
        print(f"  host devices (listed, not opened): {[d['path'] for d in lst['devices']]}")
        att = s.call("serial_attach", E(device=dev))["structuredContent"]
        com = att["com"]
        if com != "COM3" or att["applied"]["links"] != [f"com3 -> {dev}"]:
            raise Fail(f"attach: {att}")
        print(f"  ASSERT ok: {dev} attached as {com} (first automatic number)")
        prof = subprocess.run([VMM, "profile", E()["env"]], capture_output=True, text=True).stdout
        dev_lines = [l.strip() for l in prof.splitlines() if "/dev/" in l]
        if f'(literal "{dev}")' not in dev_lines or any(other in l for l in dev_lines) or '(subpath "/dev")' in prof:
            raise Fail(f"profile /dev rules: {dev_lines}")
        print(f"  ASSERT ok: the profile names {dev} (read/write/ioctl) and no other new /dev node")
        exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
        stop, seen = threading.Event(), {"rx": 0, "termios": [], "data_exact": None, "bye": False}
        th = threading.Thread(target=_serial_host, args=(master, slave, stop, seen), daemon=True)
        th.start()
        denied = "\\\\?\\unix" + other.replace("/", "\\")
        r = s.call("run", E(exe=exe, args=["--serial", com, "C:\\vmmate\\serial.txt", denied], timeout_ms=90000))["structuredContent"]
        time.sleep(0.3)
        stop.set()
        th.join(5)
        art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\serial.txt"]))["structuredContent"]["artifacts"][0]
        report = open(art["saved"]).read() if art.get("saved") else ""
        for line in report.splitlines():
            print(f"    guest: {line}")
        print(f"  host saw termios {seen['termios']}, {seen['rx']} bytes, data exact={seen['data_exact']}, bye={seen['bye']}")
        if r["exit_code"] != 0 or "FAIL" in report or not report:
            raise Fail(f"serial client: exit {r['exit_code']}, serial.txt {report!r}")
        if seen["termios"] != ["250000 cs8", "19200 cs8 parenb parodd cstopb"] or not seen["data_exact"] or not seen["bye"]:
            raise Fail(f"host side: {seen}")
        try:
            leaked = os.read(m2, 64)
        except BlockingIOError:
            leaked = b""
        if leaked:
            raise Fail(f"the unattached pty received {leaked!r}")
        wmi = [l for l in report.splitlines() if l.split(" ")[1:2] and l.split(" ")[1] in SERIAL_WMI_STEPS]
        if len(wmi) != len(SERIAL_WMI_STEPS) or any(not l.startswith("ok ") for l in wmi):
            raise Fail(f"WMI enumeration: {wmi}")
        print("  ASSERT ok: enumeration (incl. WMI three ways), DCB (250000 and 19200 8O2) seen by the device, modem lines, exact bytes both ways, read timeout, unattached node refused")
        exe32 = s.call("install", E(path=FIX32, dest="C:\\vmmate\\fixture32.exe"))["structuredContent"]["dos_path"]
        r = s.call("run", E(exe=exe32, args=["--serial-enum", com, "C:\\vmmate\\serial32.txt"], timeout_ms=60000))["structuredContent"]
        art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\serial32.txt"]))["structuredContent"]["artifacts"][0]
        report32 = open(art["saved"]).read() if art.get("saved") else ""
        for line in report32.splitlines():
            print(f"    guest32: {line}")
        steps32 = {l.split(" ")[1] for l in report32.splitlines() if l.startswith("ok ")}
        if r["exit_code"] != 0 or "FAIL" in report32 or not set(SERIAL_WMI_STEPS) <= steps32:
            raise Fail(f"32-bit enumeration: exit {r['exit_code']}, {report32!r}")
        print(f"  ASSERT ok: the 32-bit (WoW64) build finds {com} the same ways, WMI included")
        det = s.call("serial_detach", E(device=com))["structuredContent"]
        if det["detached"] != com or det["applied"]["links"]:
            raise Fail(f"detach: {det}")
        r = s.call("run", E(exe=exe, args=["--serial", com, "C:\\vmmate\\serial2.txt"], timeout_ms=60000))["structuredContent"]
        art = s.call("collect_artifacts", E(paths=["C:\\vmmate\\serial2.txt"]))["structuredContent"]["artifacts"][0]
        after = open(art["saved"]).read() if art.get("saved") else ""
        gone = [l for l in after.splitlines() if l.split(" ")[1:2] in (["serialcomm"], ["setupapi-ports"], ["open"])]
        gone_wmi = [l for l in after.splitlines() if l.split(" ")[1:2] and l.split(" ")[1] in SERIAL_WMI_STEPS]
        if r["exit_code"] == 0 or not gone or any(l.startswith("ok ") for l in gone + gone_wmi) or len(gone_wmi) != len(SERIAL_WMI_STEPS):
            raise Fail(f"after detach the port is still there: {after!r}")
        lst = s.call("serial_list", E())["structuredContent"]
        if lst["ports"] != [] and (lst["ports"][0]["attached"] or lst["ports"][0]["com"] != com):
            raise Fail(f"after detach: {lst['ports']}")
        print(f"  ASSERT ok: after serial_detach {com} is gone from SERIALCOMM/SetupAPI/WMI and cannot be opened; its number stays reserved")
    finally:
        for fd in (master, slave, m2, s2):
            os.close(fd)


def scenario_loopback(s, E):
    """G2/G3 (engine patches 0034/0035): an environment's own processes reach each other over
    127.0.0.1 / ::1 (TCP and UDP, 64- and 32-bit), its own host name resolves without DNS, and
    nothing leaves it: a second environment cannot reach its ports, the host's loopback
    services stay unreachable, and the sandbox profile still allows no IP at all."""
    import socket
    import threading
    prof = subprocess.run([VMM, "profile", E()["env"]], capture_output=True, text=True).stdout
    if "remote ip" in prof or "local ip" in prof or "(remote unix-socket (subpath" not in prof:
        raise Fail("the profile must allow Unix sockets in the server dir only, never IP")
    print("  ASSERT ok: the sandbox profile allows no IP socket (Unix sockets in the server dir only)")
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
    runs = [("64", exe)]
    if FIX32:
        runs.append(("32", s.call("install", E(path=FIX32, dest="C:\\vmmate\\fixture32.exe"))["structuredContent"]["dos_path"]))
    else:
        print("  (no 32-bit side on this engine: the 32-bit half is skipped)")
    for bits, x in runs:
        out = f"C:\\vmmate\\loopback{bits}.txt"
        r = s.call("run", E(exe=x, args=["--loopback", out], timeout_ms=120000))["structuredContent"]
        art = s.call("collect_artifacts", E(paths=[out]))["structuredContent"]["artifacts"][0]
        report = open(art["saved"]).read() if art.get("saved") else ""
        for line in report.splitlines():
            print(f"    guest{bits}: {line}")
        if r["exit_code"] != 0 or "FAIL" in report or report.count("ok ") < 8:
            raise Fail(f"{bits}-bit loopback: exit {r['exit_code']}, {report!r}")
        print(f"  ASSERT ok ({bits}-bit): TCP across processes, 0.0.0.0:30100 via 127.0.0.1, ::1, UDP with the sender read back, outside unreachable, own host name -> an own address (loopback or the virtual adapter's 192.0.2.2), a 0.0.0.0 server reached through it")
    # A host service on 127.0.0.1 must stay out of reach (the namespace is not the host's).
    host = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    host.bind(("127.0.0.1", 0))
    host.listen(1)
    host.settimeout(0.5)
    hport = host.getsockname()[1]
    hit = []
    stop = threading.Event()

    def watch():
        while not stop.is_set():
            try:
                c, _ = host.accept()
                hit.append(1)
                c.close()
            except OSError:
                pass
    th = threading.Thread(target=watch, daemon=True)
    th.start()
    try:
        r = s.call("run", E(exe=exe, args=["--loopback-connect", str(hport)], timeout_ms=60000))["structuredContent"]
    finally:
        stop.set()
        th.join(3)
        host.close()
    if r["exit_code"] != 3 or hit:
        raise Fail(f"host 127.0.0.1:{hport}: guest exit {r['exit_code']} {r.get('output')!r}, host saw {len(hit)} connections")
    print(f"  ASSERT ok: the host's 127.0.0.1:{hport} listener is unreachable from the environment ({r['output'].strip()})")
    # Two environments never see each other's ports.
    s.call("launch", E(exe=exe, args=["--loopback-serve", "30100", "45000"], ready_ms=500), allow_error=True)
    r = None
    for _ in range(20):
        r = s.call("run", E(exe=exe, args=["--loopback-connect", "30100"], timeout_ms=30000))["structuredContent"]
        if r["exit_code"] == 0:
            break
        time.sleep(0.5)
    if r["exit_code"] != 0:
        raise Fail(f"same environment, 127.0.0.1:30100 while served: {r.get('output')!r}")
    print("  ASSERT ok: a launched server on 127.0.0.1:30100 is reached by another process of its environment")
    other = cli("env_create", {"base": BASE})
    if "env" not in other:
        raise Fail(f"second env_create: {other}")
    oid = other["env"]
    try:
        E2 = lambda **kw: {"env": oid, **kw}
        x2 = s.call("install", E2(path=FIX))["structuredContent"]["dos_path"]
        r2 = s.call("run", E2(exe=x2, args=["--loopback-connect", "30100"], timeout_ms=60000))["structuredContent"]
        if r2["exit_code"] != 3:
            raise Fail(f"a second environment reached the first's 127.0.0.1:30100: {r2.get('output')!r}")
        print(f"  ASSERT ok: a second environment cannot reach it ({r2['output'].strip()})")
    finally:
        cli("env_destroy", {"env": oid})
    s.call("stop", E())


def gpu_blocked():
    """Whether GPU work must not start (wedged IOKit teardown, scripts/gpu-health.py, or
    the lead's ~/.vmmate/locks/gpu-blocked); VMMATE_IGNORE_GPU_HEALTH=1 overrides."""
    if os.environ.get("VMMATE_IGNORE_GPU_HEALTH") == "1":
        return False
    if os.path.exists(os.path.expanduser("~/.vmmate/locks/gpu-blocked")):
        print("GPU work blocked: ~/.vmmate/locks/gpu-blocked")
        return True
    here = os.path.dirname(os.path.abspath(__file__))
    return subprocess.run([sys.executable, "-I", os.path.join(here, "gpu-health.py")]).returncode != 0


def scenario_popups(s, E):
    """Popup churn (fixture --popups: 200 owned WS_POPUPs created, resized and
    destroyed, red and green, like an editor's autocomplete list); the last popup, cyan,
    resized three times (a new surface each), must show only cyan: no pixel of an earlier
    surface or of the red/green ones (popups draw into private memory copied at flush)."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--popups", "200"], ready_ms=2000))
    rep = collect_json(s, E, "C:\\vmmate\\popups.txt", 30000)
    print(f"  popups: {rep['popups']} at {rep['ms_per_popup']} ms each (create, show, resize, destroy)")
    final = None
    for _ in range(20):
        wins = s.call("windows", E())["structuredContent"]["windows"]
        final = next((w for w in wins if w["title"] == "vmmate popup final"), None)
        if final:
            break
        time.sleep(0.3)
    if not final:
        raise Fail("final popup not found")
    time.sleep(0.5)
    shot = s.call("screenshot", E(hwnd=final["hwnd"]), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "popups.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    if (w, h) != (258, 138):
        raise Fail(f"final popup client is {w}x{h}, want 258x138 (its last size inside the border)")
    bad = [(x, y, px(x, y)) for y in range(0, h, 3) for x in range(0, w, 3) if px(x, y) != (0, 255, 255)]
    if bad:
        raise Fail(f"{len(bad)} non-cyan pixels in the final popup, first {bad[:5]}")
    print(f"  ASSERT ok: final popup {w}x{h} client is all cyan (no stale pixels)")
    s.call("stop", E())


def scenario_d3d11_desktop(s, E):
    """The fixture's --d3d11-draw triangle through VMMate's Direct3D 11 in a visible
    desktop (display "desktop": winemac.drv, a real macOS window), where winemagic's frames
    are not what is shown: Presents are read back and drawn into the window with GDI. The
    macOS window's pixels must show the triangle colour and the clear (capture of the real
    window: needs the screen unlocked and Screen Recording permission)."""
    inside, clear = (153, 51, 51), (0, 0, 255)
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, args=["--d3d11-draw"], ready_ms=3000, d3d11="vmmate", display="desktop"))
    rep = collect_json(s, E, "C:\\vmmate\\d3d.txt", 8000)
    if "error" in rep or not vmmate_d3d_ran(s, E):
        raise Fail(f"not VMMate's Direct3D: {rep}")
    win = wait_for(s, E, title="vmmate d3d11 draw", tries=40)
    time.sleep(2)
    shot = s.call("screenshot", E(hwnd=win["hwnd"]), allow_error=True)
    if shot["isError"]:
        raise Fail(f"screenshot failed: {shot['structuredContent']}")
    info = shot["structuredContent"]
    png = base64.b64decode(shot["content"][1]["data"])
    open(os.path.join(OUT, "d3d11-desktop.png"), "wb").write(png)
    w, h, px = png_rgb(png)
    print(f"  screenshot {w}x{h} from {info['source']}")
    # The capture of the real macOS window includes its title bar (top ~32 px) and goes
    # through the display's colour space (a few levels off).
    tol = 16
    checks = [("triangle centre", (w // 2, h // 2 + 8), inside), ("left edge", (6, h // 2), clear),
              ("bottom-left corner", (6, h - 6), clear), ("bottom-right corner", (w - 6, h - 6), clear),
              ("right of the apex", (w * 7 // 10, h // 3), clear)]
    for name, (x, y), want in checks:
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > tol:
            raise Fail(f"{name} ({x},{y}) is {got}, want {want} (source {info['source']}, {w}x{h})")
        print(f"  ASSERT ok: {name} ({x},{y}) = {got} in the visible desktop window")
    s.call("stop", E())


def scenario_gl_desktop(s, E):
    """OpenGL in a Mac window (display "desktop", winemac). Until the sandbox allowed
    IOGPUGLDrawableUserClient, every such context had an undefined default framebuffer: swaps ran,
    nothing was drawn. The fixture reads its own pixels back (glReadPixels into gl.txt), so no
    screen capture is needed."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    # F-new-gfx1: desktop GL is winemagic's driver (winemac hands it over), so a 3.2
    # compatibility-profile context exists there too (Luanti's request; winemac's CGL had none)
    # and SwapBuffers reaches the Mac window through a Metal layer: the real window's pixels
    # are checked for --gl-compat (capture of the window, as d3d11-desktop does).
    # gfx-v1 review: --gl-msaa asks wglChoosePixelFormatARB for 4 samples (winemac's CGL had such
    # formats; winemagic now too) and its triangle's edge must come out antialiased.
    for mode, centre in (("--gl", (0, 255, 0)), ("--gl-core", (255, 0, 255)), ("--gl-compat", (0, 255, 255)),
                         ("--gl-ff", (255, 255, 0)), ("--gl-msaa", (0, 255, 0)), ("--gl-single", (0, 255, 0))):
        s.call("launch", E(exe=exe, args=[mode], ready_ms=3000, display="desktop"))
        time.sleep(3)
        rep = collect_json(s, E, "C:\\vmmate\\gl.txt", 8000)
        if not rep.get("context") or rep.get("gl_error") or tuple(rep.get("center_rgba", [])[:3]) != centre:
            raise Fail(f"{mode} on desktop: the window's framebuffer did not take the drawing: {rep}")
        if mode == "--gl-compat" and (rep.get("profile_mask") != 2 or not rep.get("shader_ok")):
            raise Fail(f"{mode} on desktop: not a working compatibility profile: {rep}")
        if mode == "--gl-msaa" and (not rep.get("pixel_format") or rep.get("samples", 0) < 2
                                    or not rep.get("edge_partial")):
            raise Fail(f"{mode} on desktop: no multisampled pixel format or no antialiased edge: {rep}")
        print(f"  ASSERT ok: {mode} on desktop: GL {rep['version']}, readback centre {rep['center_rgba'][:3]}")
        # --gl-single: a single-buffered drawable flushed twice within one refresh, then idle: the
        # Mac window must show the second flush (the coalesced last frame is presented later)
        if mode in ("--gl-compat", "--gl-single"):
            win = next((w for w in s.call("windows", E())["structuredContent"]["windows"] if w.get("visible", True)
                        and w.get("title", "").startswith("vmmate gl")), None)
            shot = s.call("screenshot", E(**({"hwnd": win["hwnd"]} if win else {})), allow_error=True)
            if shot["isError"]:
                raise Fail(f"{mode} on desktop: screenshot failed: {shot['structuredContent']}")
            png = base64.b64decode(shot["content"][1]["data"])
            open(os.path.join(OUT, f"gl-desktop{mode[4:]}.png"), "wb").write(png)
            w, h, px = png_rgb(png)
            got = px(w // 2, h // 2 + 8)  # the real window: title bar on top, display colour space
            if max(abs(a - b) for a, b in zip(got, centre)) > 16:
                raise Fail(f"{mode} on desktop: the Mac window's centre is {got}, drew {centre} "
                           f"(source {shot['structuredContent'].get('source')}, {w}x{h})")
            print(f"  ASSERT ok: {mode} on desktop: the Mac window shows {got}")
        s.call("stop", E())


def _mac_windows():
    """On-screen Mac windows as (window id, owner pid, (x, y, w, h)) through CoreGraphics
    (window list metadata only: no permission needed)."""
    import ctypes
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
    vp = ctypes.c_void_p
    cg.CGWindowListCopyWindowInfo.restype = vp
    cg.CGWindowListCopyWindowInfo.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
    cf.CFArrayGetCount.restype = ctypes.c_long
    cf.CFArrayGetCount.argtypes = [vp]
    cf.CFArrayGetValueAtIndex.restype = vp
    cf.CFArrayGetValueAtIndex.argtypes = [vp, ctypes.c_long]
    cf.CFDictionaryGetValue.restype = vp
    cf.CFDictionaryGetValue.argtypes = [vp, vp]
    cf.CFStringCreateWithCString.restype = vp
    cf.CFStringCreateWithCString.argtypes = [vp, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFNumberGetValue.restype = ctypes.c_bool
    cf.CFNumberGetValue.argtypes = [vp, ctypes.c_int, vp]
    cf.CFRelease.argtypes = [vp]
    cg.CGRectMakeWithDictionaryRepresentation.restype = ctypes.c_bool
    cg.CGRectMakeWithDictionaryRepresentation.argtypes = [vp, ctypes.POINTER(ctypes.c_double * 4)]
    key = lambda s: cf.CFStringCreateWithCString(None, s.encode(), 0x08000100)
    k_num, k_pid, k_bounds, k_layer = key("kCGWindowNumber"), key("kCGWindowOwnerPID"), key("kCGWindowBounds"), key("kCGWindowLayer")

    def num(d, k):
        v = ctypes.c_int64(0)
        p = cf.CFDictionaryGetValue(d, k)
        return v.value if p and cf.CFNumberGetValue(p, 4, ctypes.byref(v)) else None
    out = []
    arr = cg.CGWindowListCopyWindowInfo(1 | 16, 0)  # on screen only, excluding desktop elements
    try:
        for i in range(cf.CFArrayGetCount(arr) if arr else 0):
            d = cf.CFArrayGetValueAtIndex(arr, i)
            r = (ctypes.c_double * 4)()
            b = cf.CFDictionaryGetValue(d, k_bounds)
            if num(d, k_layer) != 0 or not b or not cg.CGRectMakeWithDictionaryRepresentation(b, ctypes.byref(r)):
                continue
            out.append((num(d, k_num), num(d, k_pid), tuple(r)))
    finally:
        if arr:
            cf.CFRelease(arr)
        for k in (k_num, k_pid, k_bounds, k_layer):
            cf.CFRelease(k)
    return out


def _screen_locked():
    """Whether the console session's screen is locked (CGSSessionScreenIsLocked): screencapture -l
    then fails for every window ("could not create image from window") and a full capture is black."""
    import ctypes
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
    vp = ctypes.c_void_p
    cg.CGSessionCopyCurrentDictionary.restype = vp
    cf.CFStringCreateWithCString.restype = vp
    cf.CFStringCreateWithCString.argtypes = [vp, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFDictionaryGetValue.restype = vp
    cf.CFDictionaryGetValue.argtypes = [vp, vp]
    cf.CFBooleanGetValue.restype = ctypes.c_bool
    cf.CFBooleanGetValue.argtypes = [vp]
    cf.CFRelease.argtypes = [vp]
    d = cg.CGSessionCopyCurrentDictionary()
    if not d:
        return False
    k = cf.CFStringCreateWithCString(None, b"CGSSessionScreenIsLocked", 0x08000100)
    try:
        v = cf.CFDictionaryGetValue(d, k)
        return bool(v) and cf.CFBooleanGetValue(v)
    finally:
        cf.CFRelease(k)
        cf.CFRelease(d)


def presenter_capture(pid, name):
    """PNG of the largest on-screen Mac window of presenter process `pid`, or None when this
    process may not capture the screen (checked by preflight: never a permission prompt)."""
    import ctypes
    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
    cg.CGPreflightScreenCaptureAccess.restype = ctypes.c_bool
    if not cg.CGPreflightScreenCaptureAccess():
        print("  (no screen capture permission: the presenter's Mac window is not checked)")
        return None
    if _screen_locked():
        print("  (the Mac screen is locked: WindowServer gives no window image, so the presenter's Mac window is not checked)")
        return None
    wins = []
    for _ in range(20):
        wins = [w for w in _mac_windows() if w[1] == pid and w[2][2] >= 100 and w[2][3] >= 100]
        if wins:
            break
        time.sleep(0.25)
    if not wins:
        raise Fail(f"the presenter (pid {pid}) has no on-screen Mac window")
    wid = max(wins, key=lambda w: w[2][2] * w[2][3])[0]
    path = os.path.join(OUT, name)
    subprocess.run(["/usr/sbin/screencapture", "-x", "-o", "-l", str(wid), path], check=True, timeout=20)
    return open(path, "rb").read()


def _presented(r, what):
    """The launch result `r` must be a presented one; returns the presenter's pid."""
    p = r.get("presenter") or {}
    if r.get("display") != "desktop (presenter)" or not p.get("presenter_pid"):
        raise Fail(f"{what}: not presented (display {r.get('display')!r}, presenter {p}); "
                   "is VMMATE_DESKTOP_DISPLAY=winemac set or vmmate-present missing?")
    return p["presenter_pid"]


def _check_colour(png, want, what, tol=16, title_bar=False):
    """The centre and the four inner corners of `png` must be `want` (the window's client,
    or a Mac window with its title bar on top)."""
    w, h, px = png_rgb_any(png)
    top, m = (h // 8, 32) if title_bar else (6, 8)  # a Mac window: title bar, rounded corners
    for name, (x, y) in (("centre", (w // 2, h // 2 + (8 if title_bar else 0))), ("top-left", (m, top + m)),
                         ("top-right", (w - m, top + m)), ("bottom-left", (m, h - m)), ("bottom-right", (w - m, h - m))):
        got = px(x, y)
        if max(abs(a - b) for a, b in zip(got, want)) > tol:
            raise Fail(f"{what}: {name} ({x},{y}) is {got}, want {want} ({w}x{h})")
    return w, h


def scenario_vk_desktop(s, E):
    """gfx-v2: Vulkan on display "desktop" through the presenter. win32u presented Vulkan
    windows of a winemagic display into a headless surface nobody showed (every Vulkan game was
    black on the presented desktop): presents now go into the window's winemagic frame through a
    frame feed. The fixture clears its swapchain images to red; the window's frame (screenshot
    source "frame") and the presenter's real Mac window must show red, FIFO and IMMEDIATE."""
    red = (255, 0, 0)
    # gfx-v3: wide swapchain formats, cleared to (1.0, 0.5, 0.0): unorm -> 128 green; half float
    # of VK_COLOR_SPACE_SRGB_NONLINEAR_KHR is sRGB-encoded already -> 128 green; of
    # VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT linear light -> sRGB 188 green (gfx-v3b)
    wide = {"rgb10a2": (64, (255, 128, 0)), "bgr10a2": (58, (255, 128, 0)), "rgba16f": (97, (255, 128, 0)),
            "rgba16f-linear": (97, (255, 188, 0))}
    runs = ["fifo", "immediate", "fifo-rgb10a2", "fifo-bgr10a2", "fifo-rgba16f", "immediate-rgba16f-linear",
            "fifo-rgba16f-linear"]
    if os.environ.get("VK_DESKTOP_MODES"):
        runs = [m for m in os.environ["VK_DESKTOP_MODES"].split(",") if m]
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    for tag in runs:
        mode, _, fmt = tag.partition("-")
        want_fmt, colour = wide[fmt] if fmt else (None, red)
        args = ["--vk", mode] + ([fmt] if fmt else [])
        r = s.call("launch", E(exe=exe, args=args, ready_ms=3000, display="desktop"))["structuredContent"]
        mode_name = mode
        mode = tag  # names the report, the PNGs and the messages
        pid = _presented(r, f"--vk {mode}")
        rep = collect_json(s, E, f"C:\\vmmate\\vk-{mode}.txt", 15000)
        if "error" in rep or rep.get("frames", 0) < 10:
            raise Fail(f"--vk {mode}: the fixture's swapchain did not run: {rep}")
        want_mode = 2 if mode_name == "fifo" else 0
        if rep.get("present_mode") != want_mode:
            raise Fail(f"--vk {mode}: present mode {rep.get('present_mode')}, want {want_mode}: {rep}")
        if want_fmt is not None and rep.get("format") != want_fmt:
            raise Fail(f"--vk {mode}: format {rep.get('format')}, want {want_fmt}: {rep}")
        want_cs = 1000104002 if fmt.endswith("-linear") else 0
        if rep.get("color_space") != want_cs:
            raise Fail(f"--vk {mode}: colour space {rep.get('color_space')}, want {want_cs}: {rep}")
        fps = rep["frames"] / max(rep.get("seconds", 1), 0.01)
        print(f"  --vk {mode}: {rep['device']}, format {rep['format']}, {rep['images']} images, ~{fps:.0f} presents/s")
        win = wait_for(s, E, title="vmmate vk", tries=40)
        time.sleep(1.5)
        shot = s.call("screenshot", E(hwnd=win["hwnd"]), allow_error=True)
        if shot["isError"]:
            raise Fail(f"--vk {mode}: screenshot failed: {shot['structuredContent']}")
        png = base64.b64decode(shot["content"][1]["data"])
        open(os.path.join(OUT, f"vk-desktop-{mode}-frame.png"), "wb").write(png)
        src = shot["structuredContent"].get("source")
        if src != "frame":
            raise Fail(f"--vk {mode}: screenshot source {src!r}, want the window's frame")
        w, h = _check_colour(png, colour, f"--vk {mode} frame")
        print(f"  ASSERT ok: --vk {mode}: the window's frame ({w}x{h}) is {colour}")
        mac = presenter_capture(pid, f"vk-desktop-{mode}-mac.png")
        if mac is not None:
            # the Mac window is colour-managed: a mid channel moves more than a full one
            w, h = _check_colour(mac, colour, f"--vk {mode} presenter window", tol=40 if fmt else 24, title_bar=True)
            print(f"  ASSERT ok: --vk {mode}: the presenter's Mac window ({w}x{h}) shows {colour}")
        s.call("stop", E())


def scenario_gl_presented(s, E):
    """gfx-v2: OpenGL on display "desktop" through the presenter (winemagic's GL driver, frames):
    the fixture's legacy, core, MSAA and single-buffered modes; the fixture's own readback, the
    window's frame and the presenter's real Mac window must show the drawn centre colour."""
    exe = s.call("install", E(path=FIX, dest="C:\\apps\\fx\\fixture.exe"))["structuredContent"]["dos_path"]
    for mode, centre in (("--gl", (0, 255, 0)), ("--gl-core", (255, 0, 255)), ("--gl-msaa", (0, 255, 0)),
                         ("--gl-single", (0, 255, 0))):
        r = s.call("launch", E(exe=exe, args=[mode], ready_ms=3000, display="desktop"))["structuredContent"]
        pid = _presented(r, mode)
        time.sleep(3)
        rep = collect_json(s, E, "C:\\vmmate\\gl.txt", 8000)
        if not rep.get("context") or rep.get("gl_error") or tuple(rep.get("center_rgba", [])[:3]) != centre:
            raise Fail(f"{mode} presented: the framebuffer did not take the drawing: {rep}")
        if mode == "--gl-msaa" and (rep.get("samples", 0) < 2 or not rep.get("edge_partial")):
            raise Fail(f"{mode} presented: no multisampled format or no antialiased edge: {rep}")
        win = next((w for w in s.call("windows", E())["structuredContent"]["windows"] if w.get("visible", True)
                    and w.get("title", "").startswith("vmmate gl")), None)
        if not win:
            raise Fail(f"{mode} presented: no window")
        shot = s.call("screenshot", E(hwnd=win["hwnd"]), allow_error=True)
        if shot["isError"]:
            raise Fail(f"{mode} presented: screenshot failed: {shot['structuredContent']}")
        png = base64.b64decode(shot["content"][1]["data"])
        open(os.path.join(OUT, f"gl-presented{mode[4:]}-frame.png"), "wb").write(png)
        w, h, px = png_rgb(png)
        got = px(w // 2, h // 2)
        if shot["structuredContent"].get("source") != "frame" or max(abs(a - b) for a, b in zip(got, centre)) > 16:
            raise Fail(f"{mode} presented: the frame's centre is {got} (source "
                       f"{shot['structuredContent'].get('source')}), drew {centre}")
        mac = presenter_capture(pid, f"gl-presented{mode[4:]}-mac.png")
        if mac is not None:
            mw, mh, mpx = png_rgb_any(mac)
            got = mpx(mw // 2, mh // 2 + mh // 16)
            if max(abs(a - b) for a, b in zip(got, centre)) > 24:
                raise Fail(f"{mode} presented: the presenter's Mac window centre is {got}, drew {centre} ({mw}x{mh})")
        print(f"  ASSERT ok: {mode} presented: readback, frame{' and the Mac window' if mac else ''} show {centre}")
        s.call("stop", E())


def drop_mapped_fixture(ids, home):
    """Take the fixture's grants out of the store directly (under the store's lock), when share_revoke could not."""
    import fcntl
    store = os.path.join(home, "mapped-grants.json")
    with open(os.path.join(home, "sources.lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        if not os.path.exists(store):
            return
        data = json.load(open(store))
        data["grants"] = [g for g in data.get("grants", []) if g.get("id") not in ids]
        tmp = store + ".e2e-tmp"
        json.dump(data, open(tmp, "w"), indent=2)
        os.replace(tmp, store)
    print(f"  e2e: removed fixture grants {ids} from the store directly", file=sys.stderr)


def scenario_mapped(s, E):
    """Mac file grants stage 2 (docs/designs/mac-file-grants.md 2.3/2.4): a scratch folder of this run (dummy
    content, never the person's files) mapped as D: into this throwaway environment. TEST FIXTURE: the grant is
    written into the store directly (only the person grants one in the product: `vmmate share add` at a terminal).
    Read-only D: is readable, not writable; share_revoke ends the session and D: is gone; read-write E: takes a
    write, refuses planted code, and an executable it got is quarantined when the session stops."""
    import fcntl
    env = E()["env"]
    ro, rw = tempfile.mkdtemp(prefix="share-ro.", dir=OUT), tempfile.mkdtemp(prefix="share-rw.", dir=OUT)
    open(os.path.join(ro, "hello.txt"), "w").write("hello from the Mac\n")
    mount = subprocess.run(["/bin/df", ro], capture_output=True, text=True).stdout.splitlines()[-1].split()[-1]
    info = subprocess.run(["/usr/sbin/diskutil", "info", "-plist", mount], capture_output=True).stdout
    import plistlib
    vol = plistlib.loads(info)["VolumeUUID"].replace("-", "").lower()
    home = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    store = os.path.join(home, "mapped-grants.json")
    ids = []
    with open(os.path.join(home, "sources.lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        data = json.load(open(store)) if os.path.exists(store) else {"grants": [], "tainted": []}
        for path, w, m in ((ro, False, "D:"), (rw, True, "E:")):
            gid = "map-" + os.urandom(8).hex()
            ids.append(gid)
            real = os.path.realpath(path)
            data["grants"].append({"id": gid, "env": env, "path": real, "volume": vol, "file_id": os.stat(real).st_ino,
                                   "is_dir": True, "rw": w, "mount": m, "added_ms": int(time.time() * 1000),
                                   "via": "e2e test fixture"})
        data.setdefault("tainted", []).append(env)
        tmp = store + ".e2e-tmp"
        json.dump(data, open(tmp, "w"), indent=2)
        os.replace(tmp, store)

    def run(cmd):
        r = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", cmd], timeout_ms=60000),
                   allow_error=True).get("structuredContent") or {}
        return r.get("exit_code"), " ".join((r.get("output") or "").split())

    try:
        mapped_checks(s, E, run, ro, rw, ids)
    finally:
        # never leave a test grant in the store, whatever failed (each revoke on its own; with the
        # server gone, the fixture takes its own entries out of the store as it put them in)
        for gid in list(ids):
            try:
                s.call("share_revoke", {"id": gid}, allow_error=True)
                ids.remove(gid)
            except Exception:
                pass
        if ids:
            drop_mapped_fixture(ids, os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate"))


def mapped_checks(s, E, run, ro, rw, ids):
    rc, out = run("type D:\\hello.txt")
    if rc != 0 or "hello from the Mac" not in out:
        raise Fail(f"read through D: failed: {rc} {out}")
    print("  ASSERT ok: D: (read-only grant) is readable")
    # batch u review: the grants' denies of the vmmate homes come after the metadata allows of the folders on the
    # way to the environment; paths under C: (and Z:, where the environment has one) must still resolve
    rc, out = run("dir C:\\windows\\win.ini >nul && cd /d C:\\users\\..\\windows\\system32 && cd && "
                  "for %I in (C:\\users\\..\\windows\\.) do @echo full=%~fI && "
                  "if exist Z:\\ (dir Z:\\ >nul && echo z=ok) else (echo z=none)")
    if rc != 0 or "C:\\windows\\system32" not in out or "full=C:\\windows" not in out or "z=" not in out:
        raise Fail(f"paths under C:/Z: do not resolve with grants held: {rc} {out}")
    print(f"  ASSERT ok: C: (and Z:) paths resolve with grants held ({out[-60:]})")
    run("echo x> D:\\new.txt")
    if os.path.exists(os.path.join(ro, "new.txt")):
        raise Fail("a write reached the read-only grant")
    print("  ASSERT ok: D: refuses writes")
    rc, out = run("echo x> E:\\ok.txt && echo wrote")
    if not os.path.exists(os.path.join(rw, "ok.txt")):
        raise Fail(f"read-write E: refused a write: {rc} {out}")
    run("echo x> E:\\evil.command")
    if os.path.exists(os.path.join(rw, "evil.command")):
        raise Fail("planted code (.command) was created in the read-write grant")
    run("copy C:\\windows\\system32\\cmd.exe E:\\tool.exe")
    print("  ASSERT ok: E: takes a write and refuses planted code")
    s.call("stop", E())
    tool = os.path.join(rw, "tool.exe")
    if not (os.path.exists(tool) and os.stat(tool).st_mode & 0o111):
        raise Fail("the copied exe is missing or not executable: the quarantine check proves nothing")
    q = subprocess.run(["/usr/bin/xattr", "-p", "com.apple.quarantine", tool], capture_output=True, text=True)
    if q.returncode != 0:
        raise Fail("an executable created in the read-write grant was not quarantined")
    print("  ASSERT ok: the executable it created is quarantined")
    r = s.call("base_snapshot", E(name=f"e2e-tainted-{os.getpid()}"), allow_error=True)
    if not (r.get("structuredContent") or {}).get("error"):
        raise Fail("a base was made of an environment a folder was shared with, without the person")
    print("  ASSERT ok: no base of a tainted environment without the person")
    for gid in list(ids):
        s.call("share_revoke", {"id": gid})
        ids.remove(gid)
    rc, out = run("type D:\\hello.txt")
    if rc == 0 and "hello from the Mac" in out:
        raise Fail("D: still readable after the revoke")
    print("  ASSERT ok: after share_revoke the folder is gone")


def _write_store(store, data):
    """Replace a grant store as the controller does: a private (0600) file, fsynced, renamed into place."""
    tmp = store + ".e2e-tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(data, f, indent=2)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, store)


def _device_grant(env, kind, direction=None):
    """TEST FIXTURE: write a device grant into the store directly, under the store's lock (only the person grants one in
    the product: `vmmate share device add` at a terminal). Returns its id."""
    import fcntl
    home = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    store = os.path.join(home, "device-grants.json")
    gid = "dev-" + os.urandom(8).hex()
    with open(os.path.join(home, "sources.lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        data = json.load(open(store)) if os.path.exists(store) else {"devices": []}
        data["devices"] = [d for d in data["devices"] if not (d.get("env") == env and d.get("kind") == kind)]
        g = {"id": gid, "env": env, "kind": kind, "added_ms": int(time.time() * 1000), "via": "e2e test fixture"}
        if direction:
            g["direction"] = direction
        data["devices"].append(g)
        _write_store(store, data)
    return gid


def _drop_device_grants(env):
    """Take every device grant of this test's environment out of the store (the fixture's own)."""
    import fcntl
    home = os.environ.get("VMMATE_HOME") or os.path.expanduser("~/.vmmate")
    store = os.path.join(home, "device-grants.json")
    with open(os.path.join(home, "sources.lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        if not os.path.exists(store):
            return
        data = json.load(open(store))
        data["devices"] = [d for d in data.get("devices", []) if d.get("env") != env]
        _write_store(store, data)


def _pb(text=None):
    """The Mac clipboard's plain text (pbpaste), or set it (pbcopy)."""
    if text is None:
        return subprocess.run(["/usr/bin/pbpaste"], capture_output=True, text=True).stdout
    subprocess.run(["/usr/bin/pbcopy"], input=text, text=True, check=True)


def scenario_clipboard(s, E):
    """Device grants (docs/designs/mac-file-grants.md 1.5): the Mac clipboard reaches an environment's apps (display
    desktop, winemac) only with the clipboard grant, Mac to Windows only by default and both ways with "both"; without
    it copy and paste between the environment's own apps still works. NOTE: this replaces the Mac clipboard with test
    text while it runs and puts the plain text it held back at the end (anything else on it is lost)."""
    env = E()["env"]
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
    saved = _pb()
    tag = f"{os.getpid()}-{random.randint(1000, 9999)}"

    def get():
        r = s.call("run", E(exe=exe, args=["--clip-get"], display="desktop", timeout_ms=60000))["structuredContent"]
        line = next((l for l in (r.get("output") or "").splitlines() if l.startswith("clip: ")), "clip: ?")
        return line[len("clip: "):].strip()

    def put(text):
        r = s.call("run", E(exe=exe, args=["--clip-set", text], display="desktop", timeout_ms=60000))["structuredContent"]
        if "set ok" not in (r.get("output") or ""):
            raise Fail(f"--clip-set {text}: {r.get('output')!r}")

    def mac_sees(text, want):
        # the Mac reads a Windows copy through winemac's promise; give the clipboard manager a moment
        for _ in range(10):
            if (_pb() == text) == want:
                return True
            time.sleep(0.5)
        return False

    def phase(label, mac_in, win_out):
        # the fixture's window keeps the session (wineserver, desktop, clipboard manager) up: the runs join it
        s.call("launch", E(exe=exe, display="desktop", ready_ms=4000))
        mac = f"mac-{label}-{tag}"
        _pb(mac)
        # winemac re-reads the Mac pasteboard at most every 2 s (CLIPBOARD_UPDATE_DELAY): wait past it
        time.sleep(2.5)
        got = get()
        if (got == mac) != mac_in:
            raise Fail(f"{label}: Windows read {got!r} after the Mac copied {mac!r} (expected {'it' if mac_in else 'not it'})")
        win = f"win-{label}-{tag}"
        put(win)
        if get() != win:
            raise Fail(f"{label}: copy and paste inside the environment lost {win!r}")
        if not mac_sees(win, win_out):
            # never the Mac clipboard's own text in the log (the person may have copied something meanwhile)
            now = _pb()
            seen = "the Windows copy" if now == win else ("a test string" if tag in now else f"other text ({len(now)} chars)")
            raise Fail(f"{label}: the Mac clipboard holds {seen} after Windows copied {win!r} (expected {'it' if win_out else 'not it'})")
        print(f"  ASSERT ok: {label}: Mac->Windows {'yes' if mac_in else 'no'}, Windows->Mac {'yes' if win_out else 'no'}, "
              "inside the environment yes")

    try:
        phase("nogrant", False, False)
        _device_grant(env, "clipboard", "both")
        s.call("stop", E())
        phase("both", True, True)
        gid = _device_grant(env, "clipboard")  # the default direction: Mac to Windows only
        s.call("stop", E())
        phase("in", True, False)
        r = s.call("share_revoke", {"id": gid})["structuredContent"]
        print(f"  share_revoke: {r}")
        phase("revoked", False, False)
    finally:
        _drop_device_grants(env)
        _pb(saved)


def scenario_controllers(s, E):
    """Device grants (docs/designs/mac-file-grants.md 1.5): game controllers through DirectInput, winmm and XInput
    (services rust-gamepads: Wine's HID bus). Without the grant all three list none and the HID bus never asks IOKit;
    with it they list the attached controllers (none on a Mac without one) and the built-in HID devices are never
    asked for (no sandbox denial of IOHIDLibUserClient in the log)."""
    env = E()["env"]
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]

    def pads():
        r = s.call("run", E(exe=exe, args=["--pads"], timeout_ms=60000))["structuredContent"]
        got = dict(l.split(" ", 1) for l in (r.get("output") or "").splitlines() if " " in l)
        if r.get("exit_code") != 0 or not all(k in got for k in ("dinput", "winmm", "xinput")):
            raise Fail(f"--pads: exit {r.get('exit_code')} {r.get('output')!r}")
        return got

    start = time.strftime("%Y-%m-%d %H:%M:%S")
    try:
        got = pads()
        if got != {"dinput": "0", "winmm": "0", "xinput": "0"}:
            raise Fail(f"without the grant controllers are listed: {got}")
        print(f"  ASSERT ok: without the grant: {got}")
        _device_grant(env, "controllers")
        s.call("stop", E())
        got = pads()
        print(f"  ASSERT ok: with the grant the APIs answer: {got} (controllers attached to this Mac)")
    finally:
        _drop_device_grants(env)
    log = subprocess.run(["/usr/bin/log", "show", "--start", start, "--predicate", 'sender == "Sandbox"', "--style",
                          "compact"], capture_output=True, text=True).stdout
    # (the self-test's own HID probes, vmmate-probe, are denied on purpose)
    hid = [l for l in log.splitlines() if "IOHIDLibUserClient" in l and "deny" in l and "vmmate-probe" not in l]
    if hid:
        raise Fail(f"HID user clients were asked for and denied ({len(hid)}): {hid[:2]}")
    print("  ASSERT ok: no HID user client was denied (nothing asked for the built-in devices)")


def _fixture_builds():
    """The fixture builds there are, by the arch the engine runs them as: on the native WoW64
    engine arm64 (native), x64 (ARM64EC process, x86-64 emulator) and x86 (WoW64)."""
    builds = [("arm64" if ARCH == "arm64" else "x64", FIX)]
    if ARCH == "arm64":
        builds.append(("x64", os.path.join(ROOT, "target/x86_64-pc-windows-gnu/release/vmmate-fixture.exe")))
    builds.append(("x86", os.environ.get("VMMATE_FIXTURE32")
                   or os.path.join(ROOT, "target/i686-pc-windows-gnu/release/vmmate-fixture.exe")))
    return [(a, p) for a, p in builds if p and os.path.isfile(p)]


def scenario_read_text(s, E):
    """agent-ux-findings.md gap 3: text an app paints without a window (Delphi TLabel,
    message-form bodies) is read through `read_text`, for each fixture build (native arm64,
    x86-64 in an ARM64EC process, 32-bit WoW64): the fixture's --painted window draws a
    DrawTextW line with a prefix '&', a TextOutA line and a line through a back buffer."""
    builds = _fixture_builds()
    if not builds:
        raise Fail("no fixture build")
    for arch, path in builds:
        exe = s.call("install", E(path=path, name=f"fixture-{arch}.exe"))["structuredContent"]["dos_path"]
        s.call("launch", E(exe=exe, args=["--painted"], ready_ms=4000))
        w = s.call("wait_window", E(title="vmmate fixture", timeout_ms=10000))["structuredContent"]["window"]
        # the controls listing has no such text: it has no window
        ctl = s.call("controls", E(hwnd=w["hwnd"]))["structuredContent"]["controls"]
        if any("remote file" in (c.get("title") or "") for c in ctl):
            raise Fail("painted text unexpectedly a control")
        r = s.call("read_text", E(hwnd=w["hwnd"]))["structuredContent"]
        texts = {t["text"]: t for t in r["texts"]}
        want = "A remote file is open: changes go to the device"
        if want not in texts:
            raise Fail(f"{arch}: {want!r} not read (prefix '&' removed): {r}")
        if "Passwords might be required" not in texts:
            raise Fail(f"{arch}: TextOutA line not read: {r}")
        x0, y0, x1, y1 = texts["Passwords might be required"]["rect"]
        if not (8 <= x0 <= 12 and 88 <= y0 <= 92 and x1 > x0 + 40 and y1 > y0 + 6):
            raise Fail(f"{arch}: TextOutA rect {texts['Passwords might be required']['rect']} is not at (10, 90)")
        b = texts.get("buffered note")
        if not b or not b.get("offscreen"):
            raise Fail(f"{arch}: back-buffer text not read or not marked offscreen: {b}")
        only = s.call("read_text", E(hwnd=w["hwnd"], contains="PASSWORDS"))["structuredContent"]
        if [t["text"] for t in only["texts"]] != ["Passwords might be required"]:
            raise Fail(f"{arch}: contains filter: {only}")
        # the app is unharmed and still answers (the recorders are gone again)
        again = s.call("read_text", E(hwnd=w["hwnd"]))["structuredContent"]
        if want not in [t["text"] for t in again["texts"]]:
            raise Fail(f"{arch}: second read_text differs: {again}")
        bad = s.call("read_text", E(hwnd=w["hwnd"], contains=""), allow_error=True)
        if not bad["isError"] or bad["structuredContent"]["error"]["kind"] != "invalid_argument":
            raise Fail(f"{arch}: empty contains accepted: {bad['structuredContent']}")
        print(f"  ASSERT ok ({arch}): {r['count']} painted texts read, rects in client coordinates, "
              f"back buffer flagged, filter works")
        s.call("stop", E())


def scenario_run_stderr(s, E):
    """agent-ux-findings.md gaps 6 and 7: a program's stderr comes back on its own (not
    Wine's messages, not the console), cold, warm and next to a live app; stdin answers a
    prompt."""
    cmd = "C:\\windows\\system32\\cmd.exe"
    script = "echo to-out & echo to-err 1>&2 & dir C:\\no_such_dir_ux2 & exit /b 7"
    for label, extra in (("cold", {"fresh_session": True}), ("warm", {})):
        r = s.call("run", E(exe=cmd, args=["/c", script], trace="+process", **extra))["structuredContent"]
        if r["exit_code"] != 7:
            raise Fail(f"{label}: exit {r['exit_code']}")
        if r.get("stderr_source") != "program":
            raise Fail(f"{label}: stderr_source {r.get('stderr_source')!r} (lane engine with VMMATE_STDERR_FD?)")
        err, out = r["stderr"], r["output"]
        if "to-err" not in err or "File not found" not in err or "to-out" in err:
            raise Fail(f"{label}: stderr {err!r}")
        if "trace:" in err or ":err:" in err:
            raise Fail(f"{label}: Wine's messages in stderr: {err[:300]!r}")
        if "to-err" in out or "to-out" not in out:
            raise Fail(f"{label}: output {out!r}")
        mode = r["session"].get("mode")
        # the warm leg must really be a session (a failed session boot falls back to cold)
        if label == "warm" and mode not in ("start", "warm"):
            raise Fail(f"warm leg ran {mode!r}: {r['session']}")
        print(f"  ASSERT ok ({label}, session {mode}): stderr {err.strip()!r} apart from output and the +process trace")
    # delayed expansion (/v:on, !ANSWER!): %ANSWER% would be expanded before set /p runs
    r = s.call("run", E(exe=cmd, args=["/v:on", "/c", "set /p ANSWER=Continue? & echo got [!ANSWER!] 1>&2"],
                        stdin="yes\n"))["structuredContent"]
    if "got [yes]" not in r["stderr"]:
        raise Fail(f"stdin answer not seen: {r['stderr']!r} / {r['output']!r}")
    print("  ASSERT ok: stdin answered set /p; the answer came back on stderr")
    # a printed line longer than the console's 200 columns stays one line, and a token in it
    # (wrapped by the console host) is masked
    jwt = "eyAidHlwIjogIkpXVCIsICJhbGciOiAiRWREU0EiIH0." + "eyJ" + "a" * 400 + ".c2lnbmF0dXJlLXZhbHVl"
    r = s.call("run", E(exe=cmd, args=["/c", f"echo token={jwt} tail"]))["structuredContent"]
    if "token=<jwt> tail" not in r["output"] or "eyJ" in r["output"]:
        raise Fail(f"long console line not joined or token not masked: {r['output'][:300]!r}")
    # a prompt without a line end ending in token bytes is in the output when the run ends
    r = s.call("run", E(exe=cmd, args=["/c", "set /p X=Name:"], timeout_ms=4000),
               allow_error=True)["structuredContent"]
    out = (r.get("error", {}).get("report") or r).get("output", "")
    if "Name:" not in out:
        raise Fail(f"the prompt is missing from output: {out!r}")
    print("  ASSERT ok: a 450-character console line is one line with its token masked; a held prompt is in the output")
    fix = _fixture_builds()[0][1]
    exe = s.call("install", E(path=fix))["structuredContent"]["dos_path"]
    s.call("launch", E(exe=exe, ready_ms=4000))
    r = s.call("run", E(exe=cmd, args=["/c", "echo joined-err 1>&2"]))["structuredContent"]
    if not r.get("joined") or r["stderr"].strip() != "joined-err" or r.get("stderr_source") != "program":
        raise Fail(f"joined run: joined={r.get('joined')} stderr={r['stderr']!r}")
    print("  ASSERT ok: a run next to the live app gets its own stderr too")
    s.call("stop", E())


def scenario_log_cap(s, E):
    """A run's engine.log is capped (the start, a marker, the latest lines) and masked
    (SteamIDs, JWTs) before it is written (logcap.rs). Run with VMMATE_RUN_LOG_CAP_MB=4: a
    `+file,+reg` trace of `dir /s` writes far more than that."""
    cap = int(os.environ.get("VMMATE_RUN_LOG_CAP_MB", "64")) << 20
    if cap > 16 << 20:
        raise Fail("run with VMMATE_RUN_LOG_CAP_MB=4 (or another small cap)")
    cmd = "C:\\windows\\system32\\cmd.exe"
    sid = "76561198012345678"
    jwt = "eyAidHlwIjogIkpXVCIsICJhbGciOiAiRWREU0EiIH0.eyJzdWIiOiI3NjU2MTE5ODAxMjM0NTY3OCJ9.c2lnbmF0dXJlLXZhbHVl"
    r = s.call("run", E(exe=cmd, args=["/c", f"start /wait cmd /c echo {sid} {jwt} & dir /s /b C:\\windows > nul & echo {sid} 1>&2"],
                        trace="+process,+file,+reg", timeout_ms=600000))["structuredContent"]
    log = os.path.join(RUNS, r["run"], "record", "engine.log")
    size = os.path.getsize(log)
    data = open(log, "rb").read()
    if size > cap + 4096:
        raise Fail(f"engine.log {size} bytes over the {cap} cap")
    if b"engine log over its" not in data:
        raise Fail(f"no truncation marker in a {size}-byte log (did the trace write less than the cap?)")
    if sid.encode() in data or jwt.encode() in data or jwt[:40].encode() in data:
        raise Fail("SteamID or JWT written unmasked to engine.log")
    if b"<steamid>" not in data:
        raise Fail("the +process trace of the child's command line is not in the log (masked)")
    data.decode("utf-8")  # every cut at a line end: still valid text
    if sid in r["stderr"] or "<steamid>" not in r["stderr"]:
        raise Fail(f"program stderr not masked: {r['stderr']!r}")
    tail = s.call("run_log", E(lines=5))["structuredContent"]["log_tail"]
    print(f"  ASSERT ok: engine.log {size} bytes <= cap {cap} with marker, ids and tokens masked, "
          f"valid UTF-8; run_log tail: {tail.splitlines()[-1][:80] if tail else ''!r}")


ENV_CREATED = {}  # main's env_create result (services profile of the product defaults)


def assert_default_desktop_profile():
    """The desktop scenarios test the product's defaults: env_create without `services` gives
    rust-desktop (vmmate-desktop as explorer.exe) wherever the desktop build is present."""
    svc = json.dumps(ENV_CREATED.get("services"))
    if os.environ.get("VMMATE_SERVICES") or os.environ.get("VMMATE_DESKTOP") == "wine":
        print(f"  NOTE services overridden by the caller: {svc}")
    elif "vmmate-desktop" not in svc:
        raise Fail(f"env_create defaults did not install vmmate-desktop (services {svc}): build "
                   "vmmate-desktop first, this scenario guards the rust-desktop default")
    else:
        print(f"  ASSERT ok: product default services {svc}")


def scenario_fixture_desktop(s, E):
    """A GUI app with display "desktop" (winemac, real macOS windows) on the
    product's default services (rust-desktop). vmmate-desktop's hand-off to Wine's explorer made
    every such launch exit 1 ("The explorer process failed to start.") while headless runs passed."""
    assert_default_desktop_profile()
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
    r = s.call("launch", E(exe=exe, display="desktop", ready_ms=4000), allow_error=True)
    if r["isError"]:
        err = r["structuredContent"]["error"]
        raise Fail(f"desktop launch failed: {err.get('kind')} {err.get('message')} | "
                   f"{((err.get('report') or {}).get('log_tail') or '')[-300:]}")
    main_w = wait_for(s, E, title="vmmate fixture", tries=40)
    ctl = {c["ctrl_id"]: c["hwnd"] for c in controls(s, E, main_w["hwnd"])}
    text = f"desktop {random.randint(1000, 9999)}"
    s.call("set_text", E(hwnd=ctl[101], text=text))
    s.call("click", E(hwnd=ctl[102], x=10, y=10, sync=True))
    got = s.call("get_text", E(hwnd=ctl[103]))["structuredContent"]["text"]
    if got != f"echo: {text}":
        raise Fail(f"label is {got!r}, expected {'echo: ' + text!r}")
    print(f"  ASSERT ok: the desktop app answers (label == 'echo: {text}')")
    for _ in range(20):
        host = s.call("windows", E(host=True))["structuredContent"]["host_windows"]
        mac = [w for w in host if w["onscreen"] and w["width"] >= 100 and w["height"] >= 60]
        if mac:
            break
        time.sleep(0.5)
    else:
        raise Fail(f"no on-screen macOS window for the fixture: {host}")
    print(f"  ASSERT ok: on-screen macOS window {mac[0]['width']:.0f}x{mac[0]['height']:.0f}")
    stop = s.call("stop", E())["structuredContent"]
    if not stop.get("quiesced"):
        raise Fail(f"not quiesced after stop: {stop}")


def _bases_root():
    """The controller's home as vmmate_brand::default_home resolves it: VMMATE_HOME, else ~/.vmmate."""
    home = os.environ.get("VMMATE_HOME") or "~/.vmmate"
    return os.path.join(os.path.expanduser(home), "bases")


def _drop_base(name):
    """Remove a base this scenario made (never a shared one: the name is ours and unique)."""
    if not name.startswith("e2e-setup-"):
        raise Fail(f"refusing to remove base {name!r}")
    import shutil
    root = _bases_root()
    shutil.rmtree(os.path.join(root, name), ignore_errors=True)
    for rec in (".identity", ".recipe"):  # its identity and recipe records (fix-r14)
        d = os.path.join(root, rec)
        if os.path.isdir(d):
            for f in os.listdir(d):
                if f == name + ".json":
                    os.remove(os.path.join(d, f))


def scenario_launch_adopt(s, E):
    """launch-adopt (controller-warm-session.md increment 4): a `launch` right after an MCP
    env_reset (or env_create) joins the pre-booted session instead of booting again
    (session.mode "adopted"); anything its key or the run join's checks do not match takes
    the cold path (mode "cold" with the reason in `ended`). The adopted app is a normal live
    launch: a run joins it, stop ends every process, no session log or marker is left."""
    home = os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")
    eid = E()["env"]

    def fresh():
        # the reset's pre-boot runs behind its reply; the install (one file) keeps the session
        s.call("env_reset", E())
        return s.call("install", E(path=FIX))["structuredContent"]["dos_path"]

    def launch(exe, **kw):
        r = s.call("launch", E(exe=exe, ready_ms=10000, **kw))["structuredContent"]
        s.call("wait_window", E(title="vmmate fixture", timeout_ms=10000))
        return r

    def stopped():
        st = s.call("stop", E())["structuredContent"]
        if not st.get("quiesced"):
            raise Fail(f"not quiesced after stop: {st}")
        left = [f for f in os.listdir(RUNS) if f.startswith(f"session-{eid}-")]
        if left or os.path.exists(os.path.join(home, "envs", f"{eid}.warm")):
            raise Fail(f"session log or marker left after stop: {left}")

    # no pre-boot (the environment was made by the CLI): today's path, nothing ended
    exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
    r = launch(exe)
    if r.get("session") != {"mode": "cold"}:
        raise Fail(f"no session to adopt, yet {r.get('session')}")
    stopped()
    print("  ASSERT ok: without a pre-booted session the launch is cold")
    # adopted
    exe = fresh()
    r = launch(exe)
    sess = r.get("session") or {}
    if sess.get("mode") != "adopted" or not sess.get("id"):
        raise Fail(f"the pre-booted session was not adopted: {sess} timings {r.get('timings_ms')}")
    if r.get("window_ms") is None:
        raise Fail(f"no first window seen: {json.dumps(r)[:400]}")
    j = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", "echo adopted"]))["structuredContent"]
    if j.get("joined") != r["run"] or "adopted" not in j["output"]:
        raise Fail(f"a run next to the adopted app did not join it: {json.dumps(j)[:400]}")
    stopped()
    print(f"  ASSERT ok: adopted session {sess['id']} (window {r['window_ms']} ms); a run joined; stop left nothing")
    # a launch whose key differs (a trace): cold, the session ended for "key"
    exe = fresh()
    r = launch(exe, trace="+seh")
    if (r.get("session") or {}) != {"mode": "cold", "ended": "key"}:
        raise Fail(f"a traced launch adopted or ended otherwise: {r.get('session')}")
    stopped()
    print("  ASSERT ok: a launch with another key (trace) runs cold")
    # a session a run has used is not adopted
    exe = fresh()
    w = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", "echo used"]))["structuredContent"]
    if (w.get("session") or {}).get("mode") != "warm":
        raise Fail(f"the run did not join the pre-booted session: {w.get('session')}")
    r = launch(exe)
    # (the run's own end checks may have ended the session already: then nothing is left to end)
    want = {"mode": "cold"} if w["session"].get("ended") else {"mode": "cold", "ended": "used"}
    if (r.get("session") or {}) != want:
        raise Fail(f"a used session was adopted: {r.get('session')} (the run's {w['session']})")
    stopped()
    print("  ASSERT ok: a session a run used is not adopted (cold, ended used)")


def scenario_launcher_first(s, E):
    """A launcher's games get their AppDefaults DLL choices on a launch that finds an
    idle warm session (after a run; also the first launch after env_create's pre-boot). The
    write used to be deferred to the session's end and lost when the launch went cold."""
    tmp = tempfile.mkdtemp(prefix="e2e-launcher-")
    try:
        game_dir = os.path.join(tmp, "Steam", "steamapps", "common", "G")
        os.makedirs(game_dir)
        shutil.copy(FIX, os.path.join(tmp, "Steam", "steam.exe"))
        shutil.copy(FIX, os.path.join(game_dir, "game2.exe"))
        s.call("install", E(path=os.path.join(tmp, "Steam"), dest="C:\\Steam"))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    # as the person (e2e.py made the environment with the CLI): an agent sets profile overrides
    # only in environments it created
    ps = cli("profile_set", E(exe="game2.exe", overrides={"dll": [{"name": "dinput8", "mode": "native,builtin"}]}))
    if not ps.get("saved"):
        raise Fail(f"profile_set as the person failed: {ps}")
    w = s.call("run", E(exe="C:\\windows\\system32\\cmd.exe", args=["/c", "echo warm"]))["structuredContent"]
    if (w.get("session") or {}).get("ended"):
        raise Fail(f"the run left no idle warm session to test with: {w.get('session')}")
    r = s.call("launch", E(exe="C:\\Steam\\steam.exe", ready_ms=10000))["structuredContent"]
    c = r.get("launcher_children") or {}
    if c.get("appdefaults") != "written" or c.get("games") != 1:
        raise Fail(f"the launcher's game did not get its AppDefaults at this launch: {c} (session {r.get('session')})")
    st = s.call("stop", E())["structuredContent"]
    if not st.get("quiesced"):
        raise Fail(f"not quiesced after stop: {st}")
    print("  ASSERT ok: AppDefaults written at the launch that ended the idle warm session (not deferred)")


def scenario_server_log(s, E):
    """The wineserver's output (and vmmate-server's, and Wine's detached
    processes') reaches the run's engine log in every path: a cold run, a run that joins the
    pre-booted session (the boot's lines are the first run's), a later warm run (only its own
    lines: no repeat), a cold launch and a launch that adopts the pre-booted session (folded). The
    marker is the server's unconditional start line "msync: up and running."; nothing goes to
    wineserver.log in the server directory (patch 0086's file for a Mac shell's pipe), and the
    program's own stderr never gets the server's lines."""
    banner = b"msync: up and running."
    app = os.environ.get("VMMATE_WINE_APP", "")
    with open(os.path.join(app, "Contents/Resources/wine/bin/wineserver"), "rb") as f:
        if b"VMMATE_KEEP_STDERR" not in f.read():
            raise Fail("engine without VMMATE_KEEP_STDERR (runlogs lane patch): build or install it first")
    st = os.stat(ENV_CREATED["dir"])
    srv_log = f"/private/tmp/.wine-{os.getuid()}/server-{st.st_dev:x}-{st.st_ino:x}/wineserver.log"

    def log_of(run):
        with open(os.path.join(RUNS, run, "record", "engine.log"), "rb") as f:
            return f.read()

    def server_lines_once(what, run):
        n = log_of(run).count(banner)
        if n != 1:
            raise Fail(f"{what}: {n} server start lines in run {run}'s engine.log (want 1)")

    cmd = "C:\\windows\\system32\\cmd.exe"
    script = "echo to-out & echo to-err 1>&2"
    r = s.call("run", E(exe=cmd, args=["/c", script], fresh_session=True))["structuredContent"]
    server_lines_once("cold run", r["run"])
    if "msync" in r["stderr"] or r["stderr"].strip() != "to-err":
        raise Fail(f"cold run: the program's stderr {r['stderr']!r}")
    print("  ASSERT ok: a cold run's engine.log has the server's start line; the program's stderr is its own")
    s.call("env_reset", E())
    w1 = s.call("run", E(exe=cmd, args=["/c", script]))["structuredContent"]
    if (w1.get("session") or {}).get("mode") != "warm" or w1["session"].get("run_index", 0) != 0:
        raise Fail(f"the first run did not join the pre-booted session: {w1.get('session')}")
    server_lines_once("first run of a pre-booted session", w1["run"])
    w2 = s.call("run", E(exe=cmd, args=["/c", script]))["structuredContent"]
    if (w2.get("session") or {}).get("mode") != "warm" or w2["session"].get("run_index") != 1:
        raise Fail(f"the second run did not join the session as its run 1: {w2.get('session')}")
    if banner in log_of(w2["run"]):
        raise Fail(f"a later warm run repeats the boot's lines: {w2['run']}")
    print(f"  ASSERT ok: the pre-booted session's boot lines are the first run's only ({w2['session']})")
    for label in ("cold", "adopted"):
        s.call("env_reset", E())
        if label == "cold":
            # a fresh-session run ends the pre-boot's session and stops the environment: the
            # launch starts the server itself
            s.call("run", E(exe=cmd, args=["/c", "exit"], fresh_session=True))
        exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
        r = s.call("launch", E(exe=exe, ready_ms=10000))["structuredContent"]
        s.call("wait_window", E(title="vmmate fixture", timeout_ms=10000))
        mode = (r.get("session") or {}).get("mode")
        if mode != label:
            raise Fail(f"{label} launch: session {r.get('session')}")
        s.call("stop", E())
        server_lines_once(f"{label} launch", r["run"])
        print(f"  ASSERT ok: a {label} launch's engine.log has the server's start line")
    try:
        with open(srv_log, "rb") as f:
            if banner in f.read():
                raise Fail(f"a server of this environment wrote its start line to {srv_log}, not to a run "
                           "log: a helper or another path started the server without VMMATE_KEEP_STDERR")
    except FileNotFoundError:
        pass
    print("  ASSERT ok: nothing went to the server directory's wineserver.log")


AGENT_RECIPE_DIR = "C:\\recipe"
AGENT_RECIPE_EXPORT = ["--export-type=png", "--export-area-page", "--export-dpi=96", "--export-background-opacity=0",
                       "--export-png-color-mode=RGBA_8"]


def _recipe_checker():
    import importlib.util
    spec = importlib.util.spec_from_file_location(
        "recipe_check_inkscape", os.path.join(os.path.dirname(os.path.abspath(__file__)), "recipe-check-inkscape.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def main_agent_recipe():
    """docs/agents/recipe-v1.md, exactly its MCP call sequence on one session: env_create from BASE,
    install + msiexec of the pinned Inkscape MSI, install of a seeded drawing, run inkscape's CLI export,
    collect_artifacts, the independent checker, stop, env_destroy (run_log on a failure). This script plays
    the person for the one step that is theirs (sharing the folders install reads, as every scenario
    does through vmshare). Writes recipe-trace.json and verdict.json into the output folder."""
    import compat  # the pinned download into the scripts' cache (compat.fetch), shared with compat-v1
    suite = json.load(open(os.path.join(ROOT, "tests/compat/suite-v1.json")))
    app = next(a for a in (suite if isinstance(suite, list) else suite["apps"]) if a.get("id") == "inkscape")
    chk = _recipe_checker()
    seed = random.randint(1, 2 ** 31)
    work = vmshare.script_cache("agent-recipe", f"{os.getpid()}-{seed}")
    os.makedirs(work, exist_ok=True)
    svg = os.path.join(work, "drawing.svg")
    with open(svg, "w") as f:
        f.write(chk.svg_text(seed))
    trace = {"recipe": "docs/agents/recipe-v1.md inkscape-svg-to-png", "seed": seed, "base": BASE,
             "engine": os.environ.get("VMMATE_WINE_APP"), "app": app["name"], "calls": [], "timings_s": {}}
    s, eid, t0, t_wall = Session(), None, time.monotonic(), time.time()

    def call(tool, allow_error=False, **args):
        t = time.monotonic()
        r = s.call(tool, args, allow_error=True)
        sc = r.get("structuredContent") or {}
        rec = {"tool": tool, "ms": round((time.monotonic() - t) * 1000), "ok": not r["isError"]}
        if r["isError"]:
            rec["kind"] = (sc.get("error") or {}).get("kind")
            rec["message"] = str((sc.get("error") or {}).get("message", ""))[:300]
        trace["calls"].append(rec)
        if r["isError"] and not allow_error:
            raise Fail(f"{tool}: {json.dumps(sc)[:600]}")
        return r["isError"], sc

    def run_ok(what, sc, ok_codes=(0,)):
        trace.setdefault("runs", {})[what] = {k: sc.get(k) for k in ("exit_code", "exit_code_source", "wall_ms", "session")}
        trace["runs"][what]["stderr_tail"] = (sc.get("stderr") or "")[-800:]
        if sc.get("exit_code") not in ok_codes:
            raise Fail(f"{what} exit code {sc.get('exit_code')} (stderr {(sc.get('stderr') or '')[-300:]!r})")

    try:
        _, env = call("env_create", base=BASE)
        eid = env["env"]
        trace["env"] = eid
        if env.get("base_stale"):
            raise Fail(f"base {BASE} is stale for this engine: {env['base_stale']} (recipe step 1: base_refresh)")
        print(f"scenario=agent-recipe env={eid} base={BASE} seed={seed}")
        msi = compat.fetch(app)
        t = time.monotonic()
        call("install", env=eid, path=msi, dest=AGENT_RECIPE_DIR + "\\inkscape.msi", sha256=app["sha256"])
        _, r = call("run", env=eid, exe="C:\\windows\\system32\\msiexec.exe",
                    args=["/i", AGENT_RECIPE_DIR + "\\inkscape.msi", "/qn", "/norestart", "ALLUSERS=1",
                          "/l*v", AGENT_RECIPE_DIR + "\\msi.log"], timeout_ms=900000)
        run_ok("msiexec", r, (0, 3010))
        trace["timings_s"]["install"] = round(time.monotonic() - t, 1)
        call("install", env=eid, path=svg, dest=AGENT_RECIPE_DIR + "\\drawing.svg")
        t = time.monotonic()
        args = AGENT_RECIPE_EXPORT + [f"--export-filename={AGENT_RECIPE_DIR}\\drawing.png", AGENT_RECIPE_DIR + "\\drawing.svg"]
        err, r = call("run", allow_error=True, env=eid, exe="C:\\Program Files\\Inkscape\\bin\\inkscape.com",
                      args=args, timeout_ms=300000)
        if err and trace["calls"][-1].get("kind") in ("not_found", "app_exited_early", "invalid_argument"):
            print("  inkscape.com refused or failed: retrying with inkscape.exe (recipe failure answer F5)")
            _, r = call("run", env=eid, exe="C:\\Program Files\\Inkscape\\bin\\inkscape.exe", args=args, timeout_ms=300000)
        elif err:
            raise Fail(f"inkscape export: {trace['calls'][-1]}")
        run_ok("export", r)
        trace["timings_s"]["export"] = round(time.monotonic() - t, 1)
        _, arts = call("collect_artifacts", env=eid, paths=[AGENT_RECIPE_DIR + "\\drawing.png"], wait_ms=5000)
        if arts.get("missing"):
            raise Fail(f"drawing.png not written: {arts['artifacts']}")
        art = arts["artifacts"][0]
        trace["artifact"] = {k: art.get(k) for k in ("saved", "bytes", "sha256")}
        trace["timings_s"]["base_to_artifact"] = round(time.monotonic() - t0, 1)
        verdict = chk.check(svg, art["saved"])
        with open(os.path.join(OUT, "verdict.json"), "w") as f:
            json.dump(verdict, f, indent=1)
        trace["verdict"] = {"ok": verdict["ok"], "checks": verdict["checks"], "failures": verdict["failures"]}
        if not verdict["ok"]:
            raise Fail(f"checker: {verdict['failures'][:3]}")
        print(f"  ASSERT ok: checker verdict ok ({verdict['checks']} pixels, png sha256 {art['sha256'][:12]})")
        call("stop", env=eid)
        print(f"  RECIPE TIME base->artifact {trace['timings_s']['base_to_artifact']} s "
              f"(install {trace['timings_s']['install']} s, export {trace['timings_s']['export']} s)")
        print(f"E2E AGENT-RECIPE PASS in {time.monotonic() - t0:.1f}s (output {OUT})")
        return 0
    except (Fail, OSError, RuntimeError, subprocess.CalledProcessError) as e:
        if eid:
            err, log = call("run_log", allow_error=True, env=eid, lines=80)
            trace["run_log"] = log if not err else None
        trace["fail"] = str(e)
        print(f"E2E AGENT-RECIPE FAIL: {e} (output {OUT})")
        return 1
    finally:
        with open(os.path.join(OUT, "recipe-trace.json"), "w") as f:
            json.dump(trace, f, indent=1)
        if eid:
            call("env_destroy", allow_error=True, env=eid)
        s.close()
        shutil.rmtree(work, ignore_errors=True)
        mac_crashes_report(t_wall)


def scenario_url_broker_oauth(s, E):
    """URL broker block U3 (docs/designs/url-broker.md section 13): an app's loopback OAuth sign-in,
    5 of 5, without the desktop screen. The controller (a debug build: the test profile exists
    nowhere else) runs with VMMATE_URL_BROKER=1 and VMMATE_URL_BROKER_TEST=1; scripts/fake-oauth.py
    serves the Mac's 127.0.0.1:<port>; vmmate-fixture --oauth listens on a guest loopback port and
    opens the sign-in page through ShellExecute (the lane winebrowser patch hands it to the broker).
    The broker's recording opener plays the browser: the page, its redirect, the relayed callback.
    Needs an engine with engine/patches-lane winebrowser (VMM_LANE_PATCHES=1)."""
    eid = E()["env"]
    home = os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")
    broker = os.path.join(home, "urlbroker", eid)
    issued_log = os.path.join(OUT, "fake-oauth.jsonl")
    srv = subprocess.Popen(
        [sys.executable, "-I", os.path.join(ROOT, "scripts/fake-oauth.py"), "--port", str(URL_BROKER_TEST_PORT),
         "--log", issued_log, "--max-seconds", "900"],
        stdout=subprocess.PIPE, stderr=open(os.path.join(OUT, "fake-oauth.err"), "w"), text=True)
    try:
        if "serving" not in (srv.stdout.readline() or ""):
            raise Fail(f"fake-oauth.py did not start on 127.0.0.1:{URL_BROKER_TEST_PORT} (see {OUT}/fake-oauth.err)")
        exe = s.call("install", E(path=FIX))["structuredContent"]["dos_path"]
        times = []
        for i in range(1, 6):
            out = f"C:\\vmmate\\oauth{i}.json"
            r = s.call("run", E(exe=exe, args=["--oauth", str(URL_BROKER_TEST_PORT), out], timeout_ms=30000))["structuredContent"]
            art = s.call("collect_artifacts", E(paths=[out]))["structuredContent"]["artifacts"][0]
            rep = json.loads(open(art["saved"]).read()) if art.get("saved") else {}
            issued = [json.loads(line)["code"] for line in open(issued_log)] if os.path.exists(issued_log) else []
            if r["exit_code"] != 0 or not rep.get("ok") or rep.get("code") not in issued:
                raise Fail(f"round {i}: exit {r['exit_code']}, report {rep}, codes issued {len(issued)}")
            times.append(rep["ms"])
            print(f"  ASSERT ok: round {i}: the app got the code the fake server issued, link to callback {rep['ms']} ms")
        opener = open(os.path.join(broker, "test-opener.jsonl")).read().splitlines()
        events = [json.loads(line).get("event") for line in opener]
        answered = open(os.path.join(broker, "broker.jsonl")).read().count('"outcome":"answered"')
        if events.count("open") != 5 or events.count("callback") != 5 or set(events) - {"open", "callback"}:
            raise Fail(f"recording opener events {events}")
        if answered != 5:
            raise Fail(f"{answered} relays answered, not 5")
        print("  ASSERT ok: 5 opens, 5 relayed callbacks answered, no prompt, notice or refusal; nothing reached LaunchServices")
        print(f"  MEASURE link-to-callback ms: {times} (max {max(times)}; target < 1000)")
        if max(times) >= 1000:
            raise Fail(f"link to callback {max(times)} ms, target < 1000")
    finally:
        srv.terminate()
        srv.wait(timeout=10)


def main():
    scenarios = {"tray": scenario_tray, "installer": scenario_installer, "busy": scenario_busy, "crash": scenario_crash, "xproc": scenario_xproc, "d3d11": scenario_d3d11, "d3d11-draw": scenario_d3d11_draw, "d3d9-draw": scenario_d3d9_draw, "d3d11-compute": scenario_d3d11_compute, "gl": scenario_gl, "fixture": scenario_fixture, "recipe-sample": scenario_recipe_sample, "recipe-sample-known-bad": scenario_recipe_sample_known_bad, "reaper": scenario_reaper, "recipe-sample-session": scenario_recipe_sample_session}
    scenarios["serial"] = scenario_serial  # self-contained block above
    scenarios["d3d9-draw-nonx"] = scenario_d3d9_draw_nonx  # 32-bit non-NX D3D9 draw
    scenarios["d3d9-draw-desktop"] = scenario_d3d9_draw_desktop  # d3d9-v2: desktop D3D frames
    scenarios["ddraw-draw"] = scenario_ddraw_draw  # ddraw-v1: DirectDraw 7 + D3D7 on vmmate's D3D9
    scenarios["loopback"] = scenario_loopback  # G2/G3, patches 0034/0035
    scenarios["popups"] = scenario_popups  # owned popup surface churn
    scenarios["d3d11-desktop"] = scenario_d3d11_desktop  # D3D11 draw in desktop window
    scenarios["gl-desktop"] = scenario_gl_desktop  # OpenGL draw in desktop window
    scenarios["vk-desktop"] = scenario_vk_desktop  # gfx-v2
    scenarios["gl-presented"] = scenario_gl_presented  # gfx-v2
    scenarios["mapped"] = scenario_mapped  # Mac file grants stage 2
    scenarios["clipboard"] = scenario_clipboard  # device grants (design 1.5)
    scenarios["controllers"] = scenario_controllers  # device grants (design 1.5)
    scenarios["fg-input"] = scenario_fg_input  # games-steam.md finding 2
    scenarios["read-text"] = scenario_read_text  # agent-ux-findings.md gap 3
    scenarios["run-stderr"] = scenario_run_stderr  # agent-ux-findings.md gaps 6, 7
    scenarios["log-cap"] = scenario_log_cap  # run logs capped and masked (logcap.rs)
    scenarios["fixture-desktop"] = scenario_fixture_desktop  # desktop window with default services
    scenarios["launch-adopt"] = scenario_launch_adopt  # launch-adopt (warm session increment 4)
    scenarios["launcher-first"] = scenario_launcher_first  # AppDefaults not deferred
    scenarios["server-log"] = scenario_server_log  # wineserver output in engine log
    scenarios["d2d-effects"] = scenario_d2d_effects  # d2d-v1 (docs/designs/d2d-effects.md)
    scenarios["d2d-rt"] = scenario_d2d_rt  # d2d1 lane: factory device on vmmate D3D11
    scenarios["dcomp"] = scenario_dcomp  # paintnet-composition lane: Windows.UI.Composition (default on, VMMATE_DCOMP=0 the A side)
    scenarios["dcomp-vmmate"] = scenario_dcomp_vmmate  # paintnet-canvas lane: composition chains on vmmate D3D
    scenarios["wic-info"] = scenario_wic_info  # d2d3 lane: WIC pixel-format colour contexts (Paint.NET open)
    scenarios["d2d-geom"] = scenario_d2d_geom  # d2d2 lane: geometry booleans through vmmate-d2dgeom
    scenarios["url-broker-oauth"] = scenario_url_broker_oauth  # U3: fake-OAuth loopback round trip x5
    if SCENARIO not in scenarios and SCENARIO != "agent-recipe":
        print(f"unknown scenario {SCENARIO!r}; choose {sorted(scenarios)}")
        return 2
    if not os.access(VMM, os.X_OK):
        print("build first: scripts/check.sh")
        return 2
    if SCENARIO.startswith(("d3d", "gl", "vk")) and gpu_blocked():
        return 2
    if SCENARIO == "agent-recipe":
        return main_agent_recipe()  # docs/agents/recipe-v1.md: its own session, env_create included
    # VMMATE_SERVICES=wine: Wine's default services instead of VMMate's lean set.
    svc = os.environ.get("VMMATE_SERVICES")
    if SCENARIO == "controllers" and not svc:
        svc = "rust-gamepads"  # Wine's HID bus (the default rust services have none)
    create = {"base": BASE, **({"services": svc} if svc else {})}
    env = cli("env_create", create)
    if "env" not in env:
        print(f"FAIL env_create: {env}")
        return 1
    eid = env["env"]
    ENV_CREATED.update(env)
    print(f"scenario={SCENARIO} env={eid} clone={env['timings_ms']['clone']:.1f}ms")
    t0, t_wall = time.monotonic(), time.time()
    s = Session()
    try:
        scenarios[SCENARIO](s, lambda **kw: {"env": eid, **kw})
        print(f"E2E {SCENARIO.upper()} PASS in {time.monotonic() - t0:.1f}s (output {OUT})")
        return 0
    except Fail as e:
        print(f"E2E {SCENARIO.upper()} FAIL: {e} (output {OUT})")
        return 1
    finally:
        s.close()
        cli("env_destroy", {"env": eid})
        mac_crashes_report(t_wall)


def mac_crashes_report(t_wall):
    """macOS crash reports of our host processes during the scenario (scripts/mac-crashes.py),
    one line each; the scenario that expects a Windows crash (crash) leaves none of these."""
    try:
        import importlib.util
        spec = importlib.util.spec_from_file_location(
            "mac_crashes", os.path.join(os.path.dirname(os.path.abspath(__file__)), "mac-crashes.py"))
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        recs = m.since(t_wall, wait=3)
    except Exception as e:  # noqa: BLE001 - diagnostics only
        recs = [{"error": str(e)}]
    for r in recs:
        if "error" in r:
            print(f"  mac crash reports: {r['error']}")
            continue
        # (records differ by source: an .ips one has no pid/path, rc12 QA KeyError)
        print(f"  MAC CRASH {r.get('process')}[{r.get('pid', '?')}] {r.get('exception')} "
              f"thread {r.get('thread')}: {' < '.join(r.get('top') or [])} "
              f"({r.get('path') or r.get('report')})")
    if not recs:
        print("  mac crash reports: none")


if __name__ == "__main__":
    sys.exit(main())
