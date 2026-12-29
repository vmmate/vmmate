#!/usr/bin/env python3 -I
"""What a D3D12 implementation answers (B3 M0 probe, docs/designs/b3-dx12-ue5.md section 6.1):
builds tests/engine/d3d12caps.c with llvm-mingw, runs it in one fresh vmmate environment through
the controller (d3d11 vmmate, d3d12 vmmate by default) and writes the JSON it produced.

  scripts/with-lock.sh gpu-tests scripts/d3d12-caps.py [--out FILE] [--d3d12 vmmate|wine|none]
        [--arch x64|arm64] [--base B] [--controller BIN]
  scripts/d3d12-caps.py diff A.json B.json     fields that differ (adapters, decoded, features, planes)

Env: VMMATE_D3D12_CAPS=current|next|legacy (the caps mode; the controller passes it to the app),
VMMATE_ENGINE / the controller's default engine. GPU: the device creates Metal objects, so run it
under the gpu-tests lock. Prints D3D12-CAPS DONE <file> (exit 1 when no JSON came back).
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import compat  # noqa: E402

ROOT = os.path.dirname(HERE)
SRC = os.path.join(ROOT, "tests", "engine", "d3d12caps.c")
CC = {"x64": "x86_64-w64-mingw32-clang", "arm64": "aarch64-w64-mingw32-clang"}


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def mingw_bin():
    out = subprocess.run([os.path.join(ROOT, "engine", "install-llvm-mingw.sh"), "--verify"],
                         capture_output=True, text=True, check=True).stdout.strip()
    return out


def flat(v, prefix=""):
    """{path: value} of a JSON tree (lists of feature records keyed by their id)."""
    out = {}
    if isinstance(v, dict):
        for k, x in v.items():
            out.update(flat(x, f"{prefix}{k}."))
    elif isinstance(v, list) and v and all(isinstance(x, dict) and "id" in x for x in v):
        for x in v:
            out.update(flat({k: y for k, y in x.items() if k != "id"}, f"{prefix}{x['id']}."))
    else:
        out[prefix.rstrip(".")] = v
    return out


def cmd_diff(a, b):
    fa, fb = flat(json.load(open(a))), flat(json.load(open(b)))
    n = 0
    for k in sorted(set(fa) | set(fb)):
        if fa.get(k) != fb.get(k):
            print(f"{k}: {fa.get(k)!r} -> {fb.get(k)!r}")
            n += 1
    print(f"{n} fields differ")


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "diff":
        return cmd_diff(sys.argv[2], sys.argv[3])
    arch = arg("--arch", "x64")
    mode = arg("--d3d12", "vmmate")
    out = os.path.abspath(arg("--out", f"d3d12caps-{mode}-{os.environ.get('VMMATE_D3D12_CAPS', 'current')}.json"))
    base = arg("--base", os.environ.get("VMMATE_BASE", "win64-ref1-full"))
    ctl = arg("--controller", None)
    if not os.environ.get("VMMATE_LOCK_GPU_TESTS"):
        print("warning: not under scripts/with-lock.sh gpu-tests", file=sys.stderr)
    work = tempfile.mkdtemp(prefix="d3d12-caps-")
    exe = os.path.join(work, "d3d12caps.exe")
    subprocess.run([os.path.join(mingw_bin(), CC[arch]), "-O2", "-o", exe, SRC, "-ld3d12", "-ldxgi", "-ldxguid"],
                   check=True)
    s = compat.Session("openwine", os.path.join(work, "mcp.err"), timeout=600, argv=[ctl, "mcp"] if ctl else None)
    ok, env, _ = s.call("env_create", base=base)
    if not ok:
        sys.exit(f"env_create failed: {env}")
    eid = env["env"]
    got = None
    try:
        drive_c = os.path.join(os.path.realpath(env["dir"]), "drive_c")
        shutil.copy(exe, drive_c)
        res = os.path.join(drive_c, "d3d12caps.json")
        ok, launched, _ = s.call("launch", env=eid, exe="C:\\d3d12caps.exe", args=["C:\\d3d12caps.json"],
                                 display="desktop", d3d11="vmmate", d3d12=mode, ready_ms=5000)
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            try:
                st = os.lstat(res)
                if st.st_size and open(res, errors="replace").read().rstrip().endswith("}"):
                    break
            except OSError:
                pass
            time.sleep(1)
        try:
            fd = os.open(res, os.O_RDONLY | os.O_NOFOLLOW)
            with os.fdopen(fd) as fh:
                got = json.load(fh)
        except (OSError, ValueError) as e:
            print(f"no result: {e}; launch: {json.dumps(launched)[:400]}", file=sys.stderr)
    finally:
        s.cleanup_call("stop", env=eid)
        s.cleanup_call("env_destroy", env=eid)
        s.close()
        shutil.rmtree(work, ignore_errors=True)
    if got is None:
        print("D3D12-CAPS DONE (no result)")
        sys.exit(1)
    got["probe"] = {"d3d12": mode, "arch": arch, "base": base, "t": time.strftime("%F %T")}
    with open(out, "w") as fh:
        json.dump(got, fh, indent=1)
    d = got.get("decoded", {})
    print(f"shader model {d.get('shader_model')}, RB tier {d.get('resource_binding_tier')}, wave {d.get('wave_ops')}, "
          f"int64 {d.get('int64_shader_ops')}, dedicated {(got.get('adapters') or [{}])[0].get('dedicated_video')}")
    print(f"D3D12-CAPS DONE {out}")


if __name__ == "__main__":
    main()
