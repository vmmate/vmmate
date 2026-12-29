#!/usr/bin/env python3 -I
"""Media lane bases (docs/designs/mfplat-rust.md §8): a copy of a base with media classes
registered, for winetest-board.py --base. Runs through the controller (vmmate mcp) under the
engine given by VMMATE_WINE_APP and the home given by VMMATE_HOME (use a private home).

  make-base.py gst   --from win64-ref1 --name win64-ref1-gst
      regsvr32 winegstreamer.dll (64-bit and WoW64) on the GStreamer oracle engine (M0)
  make-base.py media --from win64-ref1 --name win64-ref1-media --dlls target/media
      vmmate_media.dll (x86_64 -> system32, i686 -> syswow64) copied in and registered (M1)
"""
import argparse
import hashlib
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), "scripts"))
import compat  # noqa: E402

SYS32 = "C:\\windows\\system32"
WOW = "C:\\windows\\syswow64"


def sha256(p):
    with open(p, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("kind", choices=["gst", "media"])
    ap.add_argument("--from", dest="base", default="win64-ref1")
    ap.add_argument("--name", required=True)
    ap.add_argument("--dlls", default="target/media")
    a = ap.parse_args()
    s = compat.Session("openwine", os.path.join(os.environ.get("TMPDIR", "/tmp"), f"make-base-{a.name}.err"))
    ok, e, raw = s.call("env_create", base=a.base)
    if not ok:
        sys.exit(f"env_create failed: {raw}")
    env = e["env"]
    print(f"env {env} from {a.base}", flush=True)
    try:
        def run(exe, args):
            ok, r, raw = s.call("run", env=env, exe=exe, args=args, timeout_ms=180000)
            print(f"  {exe} {' '.join(args)} -> exit {r.get('exit_code')}", flush=True)
            if not ok or r.get("exit_code") != 0:
                raise SystemExit(f"{exe} {args} failed: {(r.get('output') or str(raw))[-600:]}")

        # The base's system32/syswow64 hold real copies of the engine's builtin PE files (the
        # loader does not fall back to the engine's lib dir for a module missing there).
        lib = os.path.join(os.environ["VMMATE_WINE_APP"], "Contents/Resources/wine/lib/wine")
        glue = "winegstreamer.dll" if a.kind == "gst" else "vmmmedia.dll"
        for arch, d in (("aarch64-windows", SYS32), ("i386-windows", WOW)):
            p = os.path.join(lib, arch, glue)
            ok, r, raw = s.call("install", env=env, path=p, dest=f"{d}\\{glue}", sha256=sha256(p))
            if not ok:
                raise SystemExit(f"install {p} failed: {raw}")
        # 32-bit first: winegstreamer registers its own module path, from the 32-bit regsvr32 the
        # syswow64 one, into CLSID keys x86-64 processes read too; 64-bit last wins.
        if a.kind == "gst":
            run(f"{WOW}\\regsvr32.exe", ["/s", "winegstreamer.dll"])
            run(f"{SYS32}\\regsvr32.exe", ["/s", "winegstreamer.dll"])
        else:
            for arch, d in (("x86_64", SYS32), ("i686", WOW)):
                p = os.path.abspath(os.path.join(a.dlls, arch, "vmmate_media.dll"))
                ok, r, raw = s.call("install", env=env, path=p, dest=f"{d}\\vmmate_media.dll", sha256=sha256(p))
                if not ok:
                    raise SystemExit(f"install {p} failed: {raw}")
            run(f"{WOW}\\regsvr32.exe", ["/s", f"{WOW}\\vmmate_media.dll"])
            run(f"{SYS32}\\regsvr32.exe", ["/s", f"{SYS32}\\vmmate_media.dll"])
        ok, r, raw = s.call("base_snapshot", env=env, name=a.name)
        if not ok:
            raise SystemExit(f"base_snapshot failed: {raw}")
        print(f"base {a.name}: {r}", flush=True)
    finally:
        s.call("env_destroy", env=env)
        s.close()


if __name__ == "__main__":
    main()
