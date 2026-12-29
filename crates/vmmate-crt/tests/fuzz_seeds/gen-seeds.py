#!/usr/bin/env python3 -I
"""Writes tests/fuzz_seeds/mem/: one seed per (operation, alignment, length class) for the mem fuzz
body (tests/fuzz_bodies/mem.rs), in the encoding its In::range reads: a mode byte 3, then the value
as three little-endian bytes. Run from anywhere; rewrites the directory."""
import os
import shutil

HERE = os.path.dirname(os.path.abspath(__file__))


def val(v):
    return bytes([3, v & 0xff, (v >> 8) & 0xff, (v >> 16) & 0xff])


def main():
    out = os.path.join(HERE, "mem")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    seeds = []
    for op in range(7):
        for off, n in ((0, 0), (1, 17), (7, 65), (13, 300), (63, 4096)):
            if op == 6:
                n = min(n, 2048)
            if op == 2:
                seeds.append(bytes([op]) + val(off) + bytes([1, 0xa5]) + val(n) + bytes([0x3c, 0x91]))
            else:
                seeds.append(bytes([op]) + val(off) + val(n) + bytes([0x3c, 0x91, 0x07, 0xe2]))
    # memset zero fills on the dc zva path (32 KiB and up)
    for off, n in ((0, 32768), (9, 40001), (63, 70000)):
        seeds.append(bytes([2]) + val(off) + bytes([0, 0]) + val(n - 32768))
    for i, s in enumerate(seeds):
        with open(os.path.join(out, "seed-%02d" % i), "wb") as f:
            f.write(s)
    print("%d seeds in %s" % (len(seeds), out))


if __name__ == "__main__":
    main()
