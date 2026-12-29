#!/usr/bin/env python3 -I
"""D3D12 smoke tier (docs/designs/d3d12.md section 10): the DirectX-Graphics-Samples HelloWorld
set run through the controller, each checked against a golden image.

Each sample is the spike lane's build (DirectX-Graphics-Samples e5975f9b, MIT, llvm-mingw;
build-all.sh in the samples dir) with its instrumentation: fps.log beside the exe (one line
per second), `novsync` for uncapped Presents, and capture.bmp, the back buffer read back
through a D3D12 copy at frame 90. capture.bmp is compared with docs/compat/golden/d3d12/
<Sample>.png (the reference picture: frame 90 of the same exe, imported with
--import-goldens).

Shaders: the spike's DXIL .cso files (`--cso dxil`, the default; phase 1b: vmmate-dxil on the
replay), or tests/d3d12/cso/<Sample>/*.cso, the samples' shaders.hlsl compiled to SM5.0 DXBC
(`--cso dxbc`, tests/d3d12/hlslc.c; phase 1a). `--d3d12 wine` (vkd3d) always takes DXIL.

Usage:
  d3d12-smoke.py [--d3d12 vmmate|wine|none] [--d3d11 vmmate|wine] [--novsync] [--seconds N]
                 [--display headless|desktop [--allow-desktop]]
                 [--samples DIR] [--arch x86_64|aarch64] [--json OUT] [Sample ...]
  d3d12-smoke.py --import-goldens DIR      BMP captures (<arch>-<Sample>-capture.bmp) -> PNGs
  d3d12-smoke.py --selftest
  d3d12-smoke.py --routing [Sample ...]   the d3d12/d3d11 routing matrix (default: HelloTriangle)

GPU runs: take `scripts/with-lock.sh gpu-tests` around the whole invocation (one hold).
"""
import argparse
import json
import os
import re
import shutil
import struct
import sys
import time
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

GOLDEN = os.path.join(ROOT, "docs/compat/golden/d3d12")
CSO = os.path.join(ROOT, "tests/d3d12/cso")
SAMPLES_DIR = os.path.expanduser("~/Library/Caches/vmmate-scripts/d3d12-spike")
STAGE = os.path.expanduser("~/Library/Caches/vmmate-scripts/d3d12-smoke")
SAMPLES = ["HelloTriangle", "HelloTexture", "HelloConstBuffers", "HelloBundles"]
# per-channel tolerance and share of pixels allowed beyond it (rasterization and
# filtering differ in the last bit and along edges between implementations)
TOL = 8
MAX_BAD = 0.005


def read_bmp(path):
    """(w, h, rows of RGB bytes) of a 32-bit BMP (top-down or bottom-up), as capture.bmp."""
    b = open(path, "rb").read()
    off = struct.unpack_from("<I", b, 10)[0]
    w, h = struct.unpack_from("<ii", b, 18)
    bpp = struct.unpack_from("<H", b, 28)[0]
    if bpp != 32:
        raise ValueError(f"{path}: {bpp} bpp")
    rows = []
    for y in range(abs(h)):
        line = b[off + y * w * 4: off + (y + 1) * w * 4]
        rgb = bytearray()
        for x in range(w):
            bl, g, r = line[4 * x], line[4 * x + 1], line[4 * x + 2]
            rgb += bytes((r, g, bl))
        rows.append(bytes(rgb))
    if h > 0:
        rows.reverse()
    return w, abs(h), rows


def write_png(path, w, h, rows):
    raw = b"".join(b"\0" + r for r in rows)

    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")
    open(path, "wb").write(png)


def read_png(path):
    """(w, h, rows of RGB bytes) of an 8-bit RGB PNG with filter 0 rows (write_png's)."""
    png = open(path, "rb").read()
    w, h = struct.unpack(">II", png[16:24])
    data, i = b"", 8
    while i < len(png):
        n = struct.unpack(">I", png[i:i + 4])[0]
        if png[i + 4:i + 8] == b"IDAT":
            data += png[i + 8:i + 8 + n]
        i += 12 + n
    raw = zlib.decompress(data)
    stride = 1 + 3 * w
    return w, h, [raw[y * stride + 1:(y + 1) * stride] for y in range(h)]


def compare(a, b):
    """Share of pixels whose channels differ by more than TOL (1.0 for a size mismatch)."""
    (wa, ha, ra), (wb, hb, rb) = a, b
    if (wa, ha) != (wb, hb):
        return 1.0
    bad = 0
    for la, lb in zip(ra, rb):
        if la == lb:
            continue
        for x in range(0, len(la), 3):
            if max(abs(la[x + k] - lb[x + k]) for k in range(3)) > TOL:
                bad += 1
    return bad / max(1, wa * ha)


def import_goldens(src):
    os.makedirs(GOLDEN, exist_ok=True)
    for f in sorted(os.listdir(src)):
        m = re.match(r"(?:x86_64|aarch64)-(\w+)-capture\.bmp$", f)
        if m:
            w, h, rows = read_bmp(os.path.join(src, f))
            out = os.path.join(GOLDEN, f"{m.group(1)}.png")
            write_png(out, w, h, rows)
            print(out, w, h)


def log_text(lg):
    """The engine log tail of a `run_log` result (a string or a list of lines)."""
    t = lg.get("log_tail", "") if isinstance(lg, dict) else ""
    return "\n".join(t) if isinstance(t, list) else str(t)


def run(args):
    import compat
    compat.VMM = os.path.expanduser(args.controller)
    engine = os.path.expanduser(args.engine)
    # the controller takes its engine from VMMATE_WINE_APP (VMMATE_ENGINE only picks the kind)
    if os.path.isdir(os.path.join(engine, "Wine.app")) and "VMMATE_WINE_APP" not in os.environ:
        os.environ["VMMATE_WINE_APP"] = os.path.join(engine, "Wine.app")
    tag = f"d3d12-smoke-{int(time.time())}"
    logdir = os.path.join(os.path.expanduser("~/.vmmate/cache"), tag)
    os.makedirs(logdir, exist_ok=True)
    # d3d12-smoke copies drive_c/vmmate/d3d.log out of each sample environment
    if "VMMATE_D3D_DIAG" not in os.environ:
        os.environ["VMMATE_D3D_DIAG"] = "1"
    s = compat.Session(engine, os.path.join(logdir, "controller.err"), timeout=600)
    results = []
    try:
        for smp in args.sample or SAMPLES:
            r = {"sample": smp, "d3d12": args.d3d12, "d3d11": args.d3d11, "novsync": args.novsync}
            exe = os.path.join(args.samples, "out", args.arch, smp, f"D3D12{smp}.exe")
            dxbc = args.d3d12 == "vmmate" and args.cso == "dxbc"
            cso = os.path.join(CSO, smp) if dxbc else os.path.join(args.samples, "cso", smp)
            r["cso"] = "dxbc" if dxbc else "dxil"
            if not os.path.isfile(exe) or not os.path.isdir(cso):
                r["error"] = f"missing {exe} or {cso}"
                results.append(r)
                print(json.dumps(r), flush=True)
                continue
            # outside ~/.vmmate: `install` shares only folders vmmate does not own
            stage = os.path.join(STAGE, tag, smp)
            os.makedirs(stage, exist_ok=True)
            shutil.copy(exe, stage)
            for f in os.listdir(cso):
                shutil.copy(os.path.join(cso, f), stage)
            ok, env, _ = s.call("env_create", base=args.base)
            if not ok:
                r["error"] = f"env_create: {env}"
                results.append(r)
                continue
            eid, drive_c = env["env"], os.path.join(env["dir"], "drive_c")
            try:
                ok, out, _ = compat.install_tree(s, eid, stage, f"C:\\d3d12\\{smp}")
                if not ok:
                    r["error"] = f"install: {out}"
                    continue
                launch = {"env": eid, "exe": f"C:\\d3d12\\{smp}\\D3D12{smp}.exe", "ready_ms": 15000,
                          "display": args.display, "d3d11": args.d3d11, "d3d12": args.d3d12}
                if args.d3d12 == "default":
                    del launch["d3d12"]
                if args.novsync:
                    launch["args"] = ["novsync"]
                ok, out, _ = s.call("launch", **launch)
                r["launch_ok"] = ok
                s32 = os.path.join(drive_c, "windows", "system32")
                r["d3d12_files"] = sorted(f for f in os.listdir(s32) if f.lower().startswith("d3d12"))
                if not ok:
                    r["error"] = json.dumps(out)[:600]
                    open(os.path.join(logdir, f"{smp}-launch.json"), "w").write(json.dumps(out, indent=1))
                    d3dlog = os.path.join(drive_c, "vmmate", "d3d.log")
                    if os.path.isfile(d3dlog):
                        shutil.copy(d3dlog, os.path.join(logdir, f"{smp}-d3d.log"))
                    continue
                time.sleep(args.seconds)
                ok, lg, _ = s.call("run_log", env=eid, lines=3000)
                text = log_text(lg) if ok else ""
                open(os.path.join(logdir, f"{smp}.log"), "w").write(text)
                d3dlog = os.path.join(drive_c, "vmmate", "d3d.log")
                if os.path.isfile(d3dlog):
                    shutil.copy(d3dlog, os.path.join(logdir, f"{smp}-d3d.log"))
                appdir = os.path.join(drive_c, "d3d12", smp)
                try:
                    fl = open(os.path.join(appdir, "fps.log")).read()
                    fps = [float(x) for x in re.findall(r"fps=([0-9.]+)", fl)]
                    tail = sorted(fps[2:] or fps)
                    r["fps_median"] = tail[len(tail) // 2] if tail else None
                    r["fps_last"] = fps[-5:]
                except OSError:
                    r["fps_median"] = None
                cap = os.path.join(appdir, "capture.bmp")
                gold = os.path.join(GOLDEN, f"{smp}.png")
                if os.path.isfile(cap):
                    w, h, rows = read_bmp(cap)
                    png = os.path.join(logdir, f"{smp}-capture.png")
                    write_png(png, w, h, rows)
                    r["capture"] = png
                    if os.path.isfile(gold):
                        bad = compare((w, h, rows), read_png(gold))
                        r["golden_bad"] = round(bad, 5)
                        r["golden_ok"] = bad <= MAX_BAD
                    else:
                        r["golden_ok"] = None
                else:
                    r["capture"] = None
                    r["golden_ok"] = False
                r["pass"] = bool(r.get("golden_ok")) and bool(r.get("fps_median"))
            finally:
                s.call("stop", env=eid)
                # the executor logs its errors when the app's device detaches (at the stop)
                ok, lg, _ = s.call("run_log", env=eid, lines=3000)
                if ok:
                    open(os.path.join(logdir, f"{smp}-stopped.log"), "w").write(log_text(lg))
                s.call("env_destroy", env=eid)
                results.append(r)
                print(json.dumps(r), flush=True)
    finally:
        s.close()
    shutil.rmtree(os.path.join(STAGE, tag), ignore_errors=True)
    out = args.json or os.path.join(logdir, "results.json")
    json.dump(results, open(out, "w"), indent=1)
    print("results", out)
    print("SMOKE", "PASS" if results and all(r.get("pass") for r in results) else "FAIL")
    return 0 if results and all(r.get("pass") for r in results) else 1


def selftest():
    import tempfile
    d = tempfile.mkdtemp()
    w, h = 4, 3
    rows = [bytes(sum(([x * 10, y * 20, 30] for x in range(w)), [])) for y in range(h)]
    # a bottom-up BMP round trip
    bmp = os.path.join(d, "x86_64-T-capture.bmp")
    px = b"".join(bytes(sum(([30, y * 20, x * 10, 255] for x in range(w)), [])) for y in reversed(range(h)))
    hdr = struct.pack("<2sIHHI", b"BM", 54 + len(px), 0, 0, 54)
    ih = struct.pack("<IiiHHIIiiII", 40, w, h, 1, 32, 0, len(px), 0, 0, 0, 0)
    open(bmp, "wb").write(hdr + ih + px)
    assert read_bmp(bmp) == (w, h, rows), read_bmp(bmp)
    p = os.path.join(d, "t.png")
    write_png(p, w, h, rows)
    assert read_png(p) == (w, h, rows)
    assert compare((w, h, rows), (w, h, rows)) == 0
    off = [bytearray(r) for r in rows]
    off[0][0] += 9
    assert compare((w, h, rows), (w, h, [bytes(r) for r in off])) == 1 / (w * h)
    assert compare((w, h, rows), (w + 1, h, rows)) == 1.0
    shutil.rmtree(d)
    # --display desktop (real Mac windows) is refused without --allow-desktop, before anything runs
    import contextlib  # noqa: PLC0415
    import io  # noqa: PLC0415
    with contextlib.redirect_stderr(io.StringIO()) as err:
        rc = main(["--display", "desktop"])
    assert rc == 2 and "refusing" in err.getvalue(), (rc, err.getvalue())
    print("selftest ok")
    return 0


# The routing matrix (--routing): (d3d12, d3d11) -> whether the sample renders, and whether our
# d3d12.dll is installed (d3d12_wine.dll beside it). The default (none) keeps Wine's Direct3D 12
# exactly: with d3d11 wine vkd3d renders; with d3d11 vmmate D3D12 is unavailable (the app's
# D3D12CreateDevice fails, as engines that fall back to D3D11 need).
ROUTING = [
    (("none", "wine"), True, False),
    (("none", "vmmate"), False, False),
    (("wine", "vmmate"), True, False),
    (("vmmate", "vmmate"), True, True),
    # d3d12 unnamed: vmmate's own next to d3d11 vmmate, Wine's next to Wine's D3D11
    (("default", "vmmate"), True, True),
    (("default", "wine"), True, False),
]


def routing(a):
    import tempfile
    ok_all = True
    for (d12, d11), renders, ours in ROUTING:
        b = argparse.Namespace(**vars(a))
        b.d3d12, b.d3d11 = d12, d11
        b.sample = b.sample or ["HelloTriangle"]
        fd, out = tempfile.mkstemp(suffix=".json")
        os.close(fd)
        b.json = out
        run(b)
        for r in json.load(open(out)):
            files = r.get("d3d12_files", [])
            got_ours = "d3d12_wine.dll" in [f.lower() for f in files]
            ok = bool(r.get("pass")) == renders and got_ours == ours
            if not renders:
                ok = ok and r.get("launch_ok") is False
            print(f"ROUTING d3d12={d12} d3d11={d11} {r['sample']}: renders={bool(r.get('pass'))} "
                  f"(want {renders}) ours_installed={got_ours} (want {ours}) -> {'ok' if ok else 'FAIL'}",
                  flush=True)
            ok_all &= ok
        os.remove(out)
    print("ROUTING", "PASS" if ok_all else "FAIL")
    return 0 if ok_all else 1


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("sample", nargs="*")
    ap.add_argument("--d3d12", default="vmmate", choices=["vmmate", "wine", "none", "default"],
                    help="default: d3d12 not named (the controller's default)")
    ap.add_argument("--d3d11", default="vmmate", choices=["vmmate", "wine"])
    ap.add_argument("--display", default="headless", choices=["headless", "desktop"])
    ap.add_argument("--allow-desktop", action="store_true", help="--display desktop opens real Mac windows: needed for it")
    ap.add_argument("--novsync", action="store_true")
    ap.add_argument("--cso", default="dxil", choices=["dxil", "dxbc"], help="shaders for --d3d12 vmmate")
    ap.add_argument("--seconds", type=float, default=8)
    ap.add_argument("--arch", default="x86_64")
    ap.add_argument("--samples", default=SAMPLES_DIR)
    ap.add_argument("--engine", default="~/.vmmate/engines/wine-arm64x-wow-ref1")
    ap.add_argument("--base", default="win64-ref1-full")
    ap.add_argument("--controller", default=os.path.join(ROOT, "target/release/vmmate"))
    ap.add_argument("--json")
    ap.add_argument("--import-goldens")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--routing", action="store_true", help="the d3d12/d3d11 routing matrix (ROUTING)")
    a = ap.parse_args(argv)
    if a.display != "headless" and not a.allow_desktop:
        print(f"d3d12-smoke.py: refusing to open windows on the Mac's screen (--display {a.display}); --allow-desktop"
              " runs it anyway (a person at the Mac)", file=sys.stderr)
        return 2
    if a.routing:
        return routing(a)
    if a.selftest:
        return selftest()
    if a.import_goldens:
        import_goldens(a.import_goldens)
        return 0
    return run(a)


if __name__ == "__main__":
    sys.exit(main())
