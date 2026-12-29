#!/usr/bin/env python3 -I
"""Playback cost through Media Foundation (docs/designs/mfplat-rust.md §8, M0 and the M3 gate):
runs mfbench.exe (crates/vmmate-media/examples/mfbench.rs) on a clip in a fresh environment of
the given base, through the controller, and prints its line. Run on an otherwise idle host.

  VMMATE_HOME=... VMMATE_WINE_APP=.../Wine.app bench.py --base B --exe mfbench.exe --clip c.mp4 [--seconds 20] [--runs 3]
"""
import argparse
import hashlib
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), "scripts"))
import compat  # noqa: E402


def sha256(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base", required=True)
    ap.add_argument("--exe", required=True)
    ap.add_argument("--clip", required=True)
    ap.add_argument("--seconds", default="20")
    ap.add_argument("--runs", type=int, default=3)
    a = ap.parse_args()
    s = compat.Session("openwine", os.path.join(os.environ.get("TMPDIR", "/tmp"), "media-bench.err"))
    ok, e, raw = s.call("env_create", base=a.base)
    if not ok:
        sys.exit(f"env_create failed: {raw}")
    env = e["env"]
    try:
        for p, dest in ((a.exe, "C:\\bench\\mfbench.exe"), (a.clip, "C:\\bench\\clip.mp4")):
            ok, _, raw = s.call("install", env=env, path=os.path.abspath(p), dest=dest, sha256=sha256(p))
            if not ok:
                sys.exit(f"install {p} failed: {raw}")
        for _ in range(a.runs):
            ok, r, raw = s.call("run", env=env, exe="C:\\bench\\mfbench.exe", args=["C:\\bench\\clip.mp4", a.seconds],
                                timeout_ms=300000)
            out = (r.get("output") or "").strip().splitlines()
            print(next((l for l in out if l.startswith("mfbench")), f"no result: exit {r.get('exit_code')} {out[-3:]}"),
                  flush=True)
    finally:
        s.call("env_destroy", env=env)
        s.close()


if __name__ == "__main__":
    main()
