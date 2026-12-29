#!/usr/bin/env python3
"""Seeds for the vmmate-gdi fuzz targets: fuzz/seeds/<target>/seed-NN, deterministic.

Every body reads its input as a stream (zeros past the end), so a seed is a selector byte and
pseudo-random bytes. For the drawing bodies the first byte picks the format (0-10 the fixed
layouts, 11 16 bpp bit fields, 12-13 32 bpp bit fields), so seeds 0-13 start one in each;
objtab and objstate start with their table sizes. tests/fuzz_regress.rs runs every seed and fails
on one that reaches no primitive call.

    python3 crates/vmmate-gdi/fuzz/gen-seeds.py
"""
import os
import random

TARGETS = ["fill", "blit", "blend", "glyph", "convert", "stretch", "halftone", "objtab", "objstate"]
here = os.path.dirname(os.path.abspath(__file__))
for t in TARGETS:
    out = os.path.join(here, "seeds", t)
    os.makedirs(out, exist_ok=True)
    for f in os.listdir(out):
        os.remove(os.path.join(out, f))
    rng = random.Random("vmmate-gdi-" + t)
    for k in range(14):
        n = rng.randrange(64, 1024)
        body = bytes(rng.randrange(256) for _ in range(n))
        with open(os.path.join(out, "seed-%02d" % k), "wb") as f:
            f.write(bytes([k]) + body)
