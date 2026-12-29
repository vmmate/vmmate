#!/usr/bin/env python3 -I
"""Chromium font-fallback A/B for vmmate's Windows font set:
VSCodium (Electron/Chromium, DirectWrite font fallback) opens a file whose name and text are CJK and
emoji, once per DirectWrite view of winfonts.rs: `additive` (the default: the Mac's fonts stay in the
HKLM Fonts keys beside the set, at their C:\\windows\\Fonts\\host links since wpf-fonts3) and `windows-only` (VMMATE_DWRITE_FONTS=windows-only: the Mac's values
removed), and `baseline` (no Windows font set). A screenshot of each window shows whether the glyphs or tofu boxes are drawn.

  scripts/with-lock.sh apps scripts/chromium-fonts-ab.py [--base win64-ref1-full] [--views baseline,additive,windows-only]
                                                          [--out DIR]

Headless display, `--disable-gpu` (software rendering: no Metal client, so the apps lock). VSCodium
1.135 comes from the scripts' pinned download cache (tests/compat/apps.json). Each environment is
destroyed at the end. Prints per view: HKLM Fonts value counts, the window title and the screenshot."""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402

ROOT = os.path.dirname(HERE)
NAME = "中文 日本語 한국어 😀🎉"
TEXT = "COMPATV1 中文字体 日本語のテキスト 한국어 텍스트 😀🎉👍❤️\n"


def app():
    return next(a for a in json.load(open(os.path.join(ROOT, "tests/compat/apps.json")))["apps"]
                if a["id"] == "vscodium")


def unpacked(a):
    """VSCodium unpacked once into the scripts' cache (from the sha256-pinned download)."""
    tree = compat.vmshare.script_cache("x", "vscodium-" + a["sha256"][:12])
    if os.path.isfile(tree + ".ok"):
        return tree
    src = compat.fetch(a)
    tmp = tree + ".tmp"
    shutil.rmtree(tmp, ignore_errors=True)
    with zipfile.ZipFile(src) as z:
        for m in z.infolist():
            if m.filename.startswith("/") or ".." in m.filename.split("/"):
                sys.exit(f"unsafe zip member {m.filename!r}")
        z.extractall(tmp)
    shutil.rmtree(tree, ignore_errors=True)
    os.rename(tmp, tree)
    open(tree + ".ok", "w").close()
    return tree


def hklm(prefix):
    """(\\??\\unix values, bare-name values, host-link values, all) of HKLM ...\\Windows NT\\CurrentVersion\\Fonts."""
    text = open(os.path.join(prefix, "system.reg"), errors="replace").read()
    m = re.search(r"^\[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts\][^\n]*\n(.*?)(?:\n\n|\Z)",
                  text, re.S | re.M)
    vals = [l for l in (m.group(1).splitlines() if m else []) if l.startswith('"') and not l.startswith('"@')]
    unix = sum(1 for l in vals if '"="\\\\??\\\\unix' in l)
    host = sum(1 for l in vals if '"="C:\\\\windows\\\\Fonts\\\\host\\\\' in l)
    bare = sum(1 for l in vals if re.search(r'"="[^\\"]+"$', l))
    return unix, bare, host, len(vals)


# the caller's font store override (VMMATE_FONTS), kept for the non-baseline views
STORE_VARS = ("VMMATE_FONTS",)
CALLER_STORE = {k: os.environ[k] for k in STORE_VARS if k in os.environ}


def side(view, tree, base, out):
    # `baseline`: no font set at all (winfonts.rs skips). Point
    # VMMATE_FONTS nowhere (a caller's override must not win).
    os.environ["VMMATE_DWRITE_FONTS"] = "additive" if view == "baseline" else view
    for k in STORE_VARS:
        os.environ.pop(k, None)
    if view == "baseline":
        for k in STORE_VARS:
            os.environ[k] = "/nonexistent-vmmate-fonts"
    else:
        os.environ.update(CALLER_STORE)
    s = compat.Session("openwine", os.path.join(out, f"controller-{view}.err"), timeout=900)
    eid = None
    try:
        ok, env, raw = s.call("env_create", base=base)
        if not ok:
            sys.exit(f"{view}: env_create failed: {raw}")
        eid, prefix = env["env"], env["dir"]
        wf = (env.get("services") or {}).get("win_fonts", env.get("win_fonts"))
        if view == "baseline" and not (isinstance(wf, dict) and "skipped" in wf):
            sys.exit(f"baseline: the font step ran (win_fonts {json.dumps(wf)[:300]}): not a baseline")
        unix, bare, host, total = hklm(prefix)
        print(f"[{view}] win_fonts: {json.dumps(wf)[:300]}")
        print(f"[{view}] HKLM Fonts: {unix} \\??\\unix, {host} host-link, {bare} bare-name, {total} values")
        drive_c = os.path.join(prefix, "drive_c")
        subprocess.run(["cp", "-cR", tree, os.path.join(drive_c, "vscodium")], check=True)
        os.makedirs(os.path.join(drive_c, "compat"), exist_ok=True)
        with open(os.path.join(drive_c, "compat", NAME + ".txt"), "w", encoding="utf-8") as f:
            f.write(TEXT)
        ok, r, raw = s.call("launch", env=eid, exe="C:\\vscodium\\VSCodium.exe", ready_ms=1500, display="headless",
                            args=["--disable-gpu", "--skip-welcome", f"C:\\compat\\{NAME}.txt"])
        if not ok:
            print(f"[{view}] launch failed: {str(raw)[:600]}")
            return None
        win, deadline = None, time.monotonic() + 120
        while time.monotonic() < deadline:
            ok, w, _ = s.call("windows", env=eid)
            win = next((x for x in (w.get("windows", []) if ok else []) if x.get("visible", True)
                        and re.search("VSCodium", x.get("title", ""))), None)
            if win:
                break
            time.sleep(2)
        if not win:
            print(f"[{view}] no VSCodium window")
            return None
        time.sleep(20)  # the editor and its tab draw after the window
        ok, sh, raw = s.call("screenshot", env=eid, hwnd=win["hwnd"], full=True)
        path = os.path.join(out, f"vscodium-{view}.png")
        if ok:
            import base64
            open(path, "wb").write(base64.b64decode(raw["content"][1]["data"]))
        print(f"[{view}] window title: {win.get('title')!r}; screenshot {path if ok else 'failed'}")
        return path if ok else None
    finally:
        if eid:
            s.cleanup_call("stop", timeout=120, env=eid)
            s.cleanup_call("env_destroy", timeout=180, env=eid)
        s.close()


def main():
    args = sys.argv[1:]
    base = args[args.index("--base") + 1] if "--base" in args else "win64-ref1-full"
    views = (args[args.index("--views") + 1] if "--views" in args else "baseline,additive,windows-only").split(",")
    out = args[args.index("--out") + 1] if "--out" in args else tempfile.mkdtemp(prefix="chromium-fonts-")
    os.makedirs(out, exist_ok=True)
    tree = unpacked(app())
    shots = {v: side(v, tree, base, out) for v in views}
    print("shots: " + json.dumps(shots))
    sys.exit(0 if all(shots.values()) else 1)


if __name__ == "__main__":
    main()
