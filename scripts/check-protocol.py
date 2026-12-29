#!/usr/bin/env python3
"""check-protocol.py: vmmate-server's WINE_PROTOCOL must equal the SERVER_PROTOCOL_VERSION the engine's patch series
leaves in include/wine/server_protocol.h: the last "+#define SERVER_PROTOCOL_VERSION N" in the arm64 build's apply
order (engine/patch-series.sh, lane patches included when engine/patches-lane has any). A mismatch is silent at run
time (vmmate-server refuses the wineserver and the registry stays in it; kernel-diet 1813, 2026-11-04), so it fails
here. Usage: scripts/check-protocol.py [repo root]"""
import os, re, subprocess, sys

root = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), ".."))
eng = os.path.join(root, "engine")
ld = os.path.join(eng, "patches-lane")
lane = "1" if os.path.isdir(ld) and any(f.endswith(".patch") for f in os.listdir(ld)) else ""
out = subprocess.run(["bash", "-c", '. "$1/patch-series.sh" && vmm_patch_series "$1" "$2"', "-", eng, lane],
                     capture_output=True, text=True)
if out.returncode:
    sys.exit(f"check-protocol: patch series: {out.stderr.strip()}")
define = re.compile(r"^\+#define SERVER_PROTOCOL_VERSION (\d+)\s*$", re.M)
last = None
for line in out.stdout.splitlines():
    if not line.strip():
        continue
    path = line.split(None, 1)[1]
    for m in define.finditer(open(path, errors="replace").read()):
        last = (int(m.group(1)), os.path.relpath(path, root))
if last is None:
    sys.exit("check-protocol: no patch sets SERVER_PROTOCOL_VERSION")
src = open(os.path.join(root, "crates/vmmate-server/src/server/mod.rs")).read()
m = re.search(r"^pub const WINE_PROTOCOL: u32 = (\d+);", src, re.M)
if not m:
    sys.exit("check-protocol: WINE_PROTOCOL not found in crates/vmmate-server/src/server/mod.rs")
if int(m.group(1)) != last[0]:
    sys.exit(f"check-protocol: vmmate-server WINE_PROTOCOL {m.group(1)} but the series ends at "
             f"SERVER_PROTOCOL_VERSION {last[0]} ({last[1]}): bump crates/vmmate-server/src/server/mod.rs")
print(f"protocol {last[0]} ({last[1]}) = WINE_PROTOCOL")
