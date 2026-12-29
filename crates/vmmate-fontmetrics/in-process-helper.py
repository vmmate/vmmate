#!/usr/bin/python3 -I
"""A font metrics helper that answers every file in-process (status 0), for section 9's swap
check of docs/specs/font-metrics-helper.md: build B's index with this helper must give the
no-index dump. Speaks protocol 1 (sections 2 to 4); the controller starts it through
VMMATE_FONT_METRICS_HELPER=<absolute path of this file>."""
import struct
import sys

args = sys.argv[1:]
if args == ["--version"]:
    print("vmmate-fontmetrics 1 0")
    sys.exit(0)
if args != ["--batch", "1"]:
    sys.exit(2)
inp, out = sys.stdin.buffer, sys.stdout.buffer
while True:
    head = inp.read(4)
    if not head:
        sys.exit(0)
    if len(head) != 4:
        sys.exit(3)
    n = struct.unpack("<I", head)[0]
    if not 1 <= n <= 4096 or len(inp.read(n)) != n:
        sys.exit(3)
    out.write(b"MFM1" + struct.pack("<II", 0, 0))
    out.flush()
