#!/usr/bin/env python3 -I
"""A/B of the Direct3D face x64 apps get on a native arm64 engine (wine-exit.md §9):
the x86-64 build of vmmate_d3d.dll (run translated by the emulator) against the ARM64EC build
(native arm64 code called through the EC boundary). Measurement only.

  scripts/with-lock.sh gpu-tests scripts/d3d-face-ab.py [--runs N] [--size W H] [--draws D]
        [--faces x64,ec] [--x64 DLL] [--ec DLL] [--fixture EXE] [--out results.json]

Per face and run: a fresh environment (VMMATE_BASE, default win64-ref1-full), system32's
vmmate_d3d.dll replaced by the face's build (the ARM64X d3d11/dxgi forwarders' x86-64 view loads
it by that name), the x86-64 fixture's `--d3d11-bench W H D --exit` (300 frames, no vsync) launched
with d3d11 = vmmate; its C:\\vmmate\\d3d-bench.txt (us per bind+draw, ms per Present and frame,
fps, process CPU ms per frame) collected. Prints per-face medians.
Defaults: target/x86_64-pc-windows-gnu/release/vmmate_d3d.dll, target/aarch64-pc-windows-gnullvm/
release/vmmate_d3d_arm64ec.dll (scripts/build-d3d.sh aarch64) and the x86-64 fixture.
Run it under the gpu-tests lock, in the daytime (CLAUDE.md).
"""
import json
import os
import shutil
import statistics
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402

ROOT = compat.ROOT
TGT = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target")


def arg(name, default, n=1):
    if name not in sys.argv:
        return default
    i = sys.argv.index(name)
    return sys.argv[i + 1] if n == 1 else sys.argv[i + 1:i + 1 + n]


INSTALLED = None
DLLS = {}  # face -> the build compared (main)
MACHINES = {0x8664: "x86-64", 0xA641: "ARM64EC", 0xAA64: "ARM64", 0xA64E: "ARM64X", 0x14C: "i386"}


def pe_machine(path):
    with open(path, "rb") as f:
        b = f.read(4096)
    off = int.from_bytes(b[0x3C:0x40], "little")
    m = int.from_bytes(b[off + 4:off + 6], "little") if b[:2] == b"MZ" and off + 6 <= len(b) else 0
    return MACHINES.get(m, hex(m))


def run_face(s, face, dll, fixture, size, draws, base):
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        raise SystemExit(f"env_create failed: {env}")
    eid = env["env"]
    try:
        prefix = os.path.realpath(env["dir"])
        t = os.path.join(prefix, "drive_c/windows/system32/vmmate_d3d.dll")
        if not os.path.isfile(t) or os.path.islink(t):
            raise SystemExit(f"{t}: no vmmate_d3d.dll in the new environment (controller without the D3D set?)")
        global INSTALLED
        if INSTALLED is None:
            # an ARM64EC image's file header says AMD64 (its EC-ness is in the CHPE metadata):
            # name the build by its bytes
            cur = open(t, "rb").read()
            INSTALLED = next((f"{n} ({p})" for n, p in DLLS.items() if open(p, "rb").read() == cur),
                             f"unknown ({pe_machine(t)})")
            print(f"the controller installed a {INSTALLED} vmmate_d3d.dll for x64 processes", flush=True)
        shutil.copyfile(dll, t)
        ok, inst, _ = s.call("install", env=eid, path=fixture, dest="C:\\apps\\fx\\fixture.exe")
        if not ok:
            raise SystemExit(f"install failed: {inst}")
        ok, r, _ = s.call("launch", env=eid, exe=inst["dos_path"],
                          args=["--d3d11-bench", str(size[0]), str(size[1]), str(draws), "--exit"],
                          ready_ms=3000, d3d11="vmmate")
        if not ok:
            raise SystemExit(f"launch failed: {r}")
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            ok, a, _ = s.call("collect_artifacts", env=eid, paths=["C:\\vmmate\\d3d-bench.txt"], wait_ms=5000)
            art = (a.get("artifacts") or [{}])[0] if ok else {}
            if art.get("saved"):
                try:
                    return json.loads(open(art["saved"]).read())
                except ValueError:
                    pass
            ok, a, _ = s.call("collect_artifacts", env=eid, paths=["C:\\vmmate\\d3d.txt"], wait_ms=0)
            art = (a.get("artifacts") or [{}])[0] if ok else {}
            if art.get("saved"):
                txt = open(art["saved"]).read()
                if "error" in txt:
                    raise SystemExit(f"{face}: fixture reported {txt.strip()}")
            time.sleep(1)
        raise SystemExit(f"{face}: no d3d-bench.txt within 180 s")
    finally:
        s.cleanup_call("stop", env=eid)
        s.cleanup_call("env_destroy", env=eid)


def main():
    runs = int(arg("--runs", "3"))
    size = tuple(int(v) for v in arg("--size", ["1280", "720"], 2))
    draws = int(arg("--draws", "2000"))
    faces = arg("--faces", "x64,ec").split(",")
    dlls = {"x64": arg("--x64", os.path.join(TGT, "x86_64-pc-windows-gnu/release/vmmate_d3d.dll")),
            "ec": arg("--ec", os.path.join(TGT, "aarch64-pc-windows-gnullvm/release/vmmate_d3d_arm64ec.dll"))}
    fixture = arg("--fixture", os.path.join(TGT, "x86_64-pc-windows-gnu/release/vmmate-fixture.exe"))
    base = os.environ.get("VMMATE_BASE", "win64-ref1-full")
    for f in faces:
        if not os.path.isfile(dlls[f]):
            raise SystemExit(f"{dlls[f]}: missing ({f} face)")
        DLLS[f] = dlls[f]
    if not os.environ.get("VMMATE_LOCK_GPU_TESTS"):
        print("warning: not under scripts/with-lock.sh gpu-tests", file=sys.stderr)
    work = tempfile.mkdtemp(prefix="d3d-face-ab-")
    s = compat.Session("openwine", os.path.join(work, "mcp.err"), timeout=600)
    res = {f: [] for f in faces}
    try:
        for i in range(runs):
            for f in faces:  # interleaved: drift hits both faces alike
                r = run_face(s, f, dlls[f], fixture, size, draws, base)
                res[f].append(r)
                print(f"run {i + 1} {f:3}: {r['us_per_draw']:.3f} us/draw  {r['frame_ms']:.2f} ms/frame  "
                      f"{r['fps']:.1f} fps  cpu {r['cpu_ms_per_frame']:.2f} ms/frame", flush=True)
    finally:
        s.close()
    summary = {}
    for f in faces:
        summary[f] = {k: statistics.median(r[k] for r in res[f])
                      for k in ("us_per_draw", "present_ms", "frame_ms", "fps", "cpu_ms_per_frame")}
        m = summary[f]
        print(f"median {f:3}: {m['us_per_draw']:.3f} us/draw  {m['frame_ms']:.2f} ms/frame  {m['fps']:.1f} fps  "
              f"cpu {m['cpu_ms_per_frame']:.2f} ms/frame")
    out = arg("--out", None)
    if out:
        json.dump({"size": size, "draws": draws, "base": base, "runs": res, "median": summary,
                   "dlls": dlls}, open(out, "w"), indent=1)
    shutil.rmtree(work, ignore_errors=True)
    print("D3D-FACE-AB DONE")


if __name__ == "__main__":
    main()
