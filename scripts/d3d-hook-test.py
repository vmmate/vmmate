#!/usr/bin/env python3 -I
"""What an x64 overlay does to vmmate's Direct3D, per face.

  scripts/with-lock.sh gpu-tests scripts/d3d-hook-test.py [--faces x64,ec[,ecold]] [--apis d3d11,d3d9]
        [--full] [--off] [--hookcall DLL] [--x64 DLL] [--ec DLL] [--ecold DLL] [--fixture EXE] [--controller BIN] [--out results.json]

Per face and API: a fresh environment (VMMATE_BASE, default win64-ref1-full), system32's
vmmate_d3d.dll replaced by the face's build (the ARM64X forwarders' x86-64 view loads it by that
name), and the x86-64 fixture's `--hook-test` run with that API routed to vmmate: it detours the
exports and COM methods overlays hook (14-byte absolute jumps, trampolines
for x64 fast-forward sequences) and calls them (crates/vmmate-fixture/src/hooktest.rs).
`ecold` is an ARM64EC build without the hookable entry points, run with `naive`
(the jump written over arm64 code, as an overlay that cannot tell would): it shows the crash
the hookable entry points prevent. Prints one line per run: PASS/FAIL, hooks, exit, crash.

`--full` runs every check of `--hook-test methods` and `--hook-test loader` instead (hooktest/full.rs):
each method hooked and called from x64 and from native code, the owning modules, and hooks installed while
a DLL loads. `--off` runs the same with VMMATE_D3D_HOTPATCH=0, expecting no address to change. They need
hookcall.dll (scripts/build-hookcall.sh) and a dxgi.dll of this tree's build in the environment: the
forwarders of target/aarch64-pc-windows-gnullvm/release are copied over the environment's.

Defaults: target/x86_64-pc-windows-gnu/release/vmmate_d3d.dll, target/aarch64-pc-windows-gnullvm/
release/vmmate_d3d_arm64ec.dll and the x86-64 fixture of this tree; the controller of this tree
(`--controller` another, e.g. main's, whose helper sets the environment gets). gpu-tests lock.
"""
import hashlib
import json
import os
import shutil
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402

TGT = os.environ.get("CARGO_TARGET_DIR") or os.path.join(compat.ROOT, "target")


HOTPATCH_OFF = False
OFF = False
HOOKCALL = None
FULL = ["methods d3d11", "methods d3d9", "methods d3d12"] + [
    f"loader {d}{o}" for d in ("dxgi", "d3d9", "d3d11", "d3d12") for o in ("", " exw", " creates", " threads")]
FACE_NAME = {"ec": "arm64ec", "x64": "x86-64", "ecold": "arm64ec"}


def sha(path):
    try:
        return hashlib.sha256(open(path, "rb").read()).hexdigest()
    except OSError:
        return None


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def put(prefix, name, src):
    t = os.path.join(prefix, "drive_c/windows/system32", name)
    if not os.path.realpath(t).startswith(prefix + "/"):
        raise SystemExit(f"{t}: resolves outside the environment")
    if os.path.lexists(t):
        os.unlink(t)  # never write through whatever the name points at
    shutil.copyfile(src, t)


def run_one(s, face, dll, api, fixture, base):
    full = " " in api
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        raise SystemExit(f"env_create failed: {env}")
    eid = env["env"]
    try:
        prefix = os.path.realpath(env["dir"])
        t = os.path.join(prefix, "drive_c/windows/system32/vmmate_d3d.dll")
        if not os.path.realpath(t).startswith(prefix + "/"):
            raise SystemExit(f"{t}: resolves outside the environment")
        if not os.path.isfile(t) or os.path.islink(t):
            raise SystemExit(f"{t}: no vmmate_d3d.dll in the new environment (or a symlink)")
        os.unlink(t)  # never write through whatever the name points at
        shutil.copyfile(dll, t)
        if face == "ecold" and HOTPATCH_OFF:
            # the old ARM64EC face: today's EC build with its vtable hot-patching off
            compat.set_user_env(prefix, "VMMATE_D3D_HOTPATCH", "0")
        if full:
            for f in ("dxgi.dll", "d3d9.dll", "d3d11.dll", "d3d12.dll"):
                put(prefix, f, os.path.join(TGT, "aarch64-pc-windows-gnullvm/release", f))
            if OFF:
                compat.set_user_env(prefix, "VMMATE_D3D_HOTPATCH", "0")
            ok, inst, _ = s.call("install", env=eid, path=HOOKCALL, dest="C:\\apps\\fx\\hookcall.dll")
            if not ok:
                raise SystemExit(f"install of hookcall.dll failed: {inst}")
        ok, inst, _ = s.call("install", env=eid, path=fixture, dest="C:\\apps\\fx\\fixture.exe")
        if not ok:
            raise SystemExit(f"install failed: {inst}")
        args = ["--hook-test"] + (["d3d9"] if api == "d3d9" else []) + (["naive"] if face == "ecold" else [])
        route = {"d3d11": "vmmate"} if api == "d3d11" else {"d3d9": "vmmate"}
        if full:
            args = ["--hook-test"] + api.split()
            route = {"d3d9": "vmmate", "d3d11": "vmmate", "d3d12": "vmmate"}
        t0 = time.monotonic()
        # d3d_ec: the face this arm tests (the controller's Auto would pick its default); with
        # VMMATE_D3D_FACE_KEEP=1 (set in main) the controller keeps the copied build in place
        ok, r, _ = s.call("run", env=eid, exe=inst["dos_path"], args=args, timeout_ms=90000,
                          d3d_ec=(face != "x64"), **route)
        wall = time.monotonic() - t0
        res = {"face": face, "api": api, "wall_s": round(wall, 1), "ok": ok,
               "exit_code": r.get("exit_code") if ok else None,
               "crash": (r.get("crash") or {}) if ok else {"error": r},
               "d3d_face": r.get("d3d_face"), "d3d_face_note": r.get("d3d_face_note")}
        # the build that ran: still the copied one, of the face the controller reported
        res["face_ok"] = sha(t) == sha(dll) and res["d3d_face"] in (FACE_NAME[face], "another build")
        ok2, a, _ = s.call("collect_artifacts", env=eid, paths=["C:\\vmmate\\hook-test.txt"], wait_ms=2000)
        art = (a.get("artifacts") or [{}])[0] if ok2 else {}
        res["report"] = open(art["saved"]).read() if art.get("saved") else None
        ok3, a3, _ = s.call("collect_artifacts", env=eid, paths=["C:\\vmmate\\hook-test.log"], wait_ms=0)
        art3 = (a3.get("artifacts") or [{}])[0] if ok3 else {}
        res["log"] = open(art3["saved"]).read() if art3.get("saved") else None
        return res
    finally:
        s.cleanup_call("stop", env=eid)
        s.cleanup_call("env_destroy", env=eid)


def main():
    faces = arg("--faces", "x64,ec").split(",")
    global OFF, HOOKCALL
    OFF = "--off" in sys.argv
    apis = arg("--apis", ",".join(FULL) if OFF or "--full" in sys.argv else "d3d11,d3d9").split(",")
    HOOKCALL = arg("--hookcall", os.path.join(TGT, "arm64ec-pc-windows-msvc/release/hookcall.dll"))
    if any(" " in a for a in apis) and not os.path.isfile(HOOKCALL):
        raise SystemExit(f"{HOOKCALL}: missing (scripts/build-hookcall.sh)")
    dlls = {"x64": arg("--x64", os.path.join(TGT, "x86_64-pc-windows-gnu/release/vmmate_d3d.dll")),
            "ec": arg("--ec", os.path.join(TGT, "aarch64-pc-windows-gnullvm/release/vmmate_d3d_arm64ec.dll")),
            "ecold": arg("--ecold", "")}
    global HOTPATCH_OFF
    if not dlls["ecold"]:
        # no pre-WX-0b build given: the EC build with VMMATE_D3D_HOTPATCH=0 (the same code paths)
        dlls["ecold"], HOTPATCH_OFF = dlls["ec"], True
    fixture = arg("--fixture", os.path.join(TGT, "x86_64-pc-windows-gnu/release/vmmate-fixture.exe"))
    ctl = arg("--controller", None)
    base = os.environ.get("VMMATE_BASE", "win64-ref1-full")
    for f in faces:
        if not os.path.isfile(dlls[f]):
            raise SystemExit(f"{dlls[f]!r}: missing ({f} face)")
    if not os.environ.get("VMMATE_LOCK_GPU_TESTS"):
        print("warning: not under scripts/with-lock.sh gpu-tests", file=sys.stderr)
    os.environ["VMMATE_D3D_FACE_KEEP"] = "1"  # the copied build stays (test-only switch of the controller)
    work = tempfile.mkdtemp(prefix="d3d-hook-test-")
    s = compat.Session("openwine", os.path.join(work, "mcp.err"), timeout=600,
                       argv=[ctl, "mcp"] if ctl else None)
    out = []
    try:
        for api in apis:
            for f in faces:
                r = run_one(s, f, dlls[f], api, fixture, base)
                out.append(r)
                rep = r["report"] or ""
                verdict = "PASS" if "RESULT PASS" in rep and r["face_ok"] else "FAIL"
                hooks = [ln.split(" target=")[0][5:] + ":" + ln.split("kind=")[1].split()[0] + ":" + ln.split("hits=")[1]
                         for ln in rep.splitlines() if ln.startswith("hook ")]
                crash = r["crash"].get("summary") or r["crash"].get("exception") or ("" if not r["crash"] else "crash")
                print(f"{api:5} {f:5} {verdict}  face={r['d3d_face']} face_ok={r['face_ok']} exit={r['exit_code']} crash={crash!s:.80}  {r['wall_s']} s", flush=True)
                if " " in api:
                    print("\n".join(f"      {ln}" for ln in rep.splitlines() if ln.startswith("FAIL")), flush=True)
                for h in hooks:
                    print(f"      {h}", flush=True)
    finally:
        s.close()
    o = arg("--out", None)
    if o:
        json.dump({"base": base, "dlls": dlls, "runs": out}, open(o, "w"), indent=1)
    shutil.rmtree(work, ignore_errors=True)
    print("D3D-HOOK-TEST DONE")


if __name__ == "__main__":
    main()
