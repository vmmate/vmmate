#!/usr/bin/env python3
"""Regenerate the reference vectors in this directory with an independent encoder
(CPython's lzma module = liblzma/xz). Run: python3 -I gen_vectors.py <this dir>

Each vector is a raw coder stream (no container). The Rust tests decode them with
vmmate-7z and compare against the plain data (text.bin) or the size + CRC32 printed here.
Deterministic: fixed PRNG seed, fixed encoder settings.
"""
import lzma
import random
import sys
import zlib
import os

out = sys.argv[1]
rng = random.Random(7)


def w(name, data):
    with open(os.path.join(out, name), "wb") as f:
        f.write(data)


def report(name, plain):
    print(f"{name}: size={len(plain)} crc={zlib.crc32(plain):#010x}")


# 1. Small text, LZMA1 (raw; liblzma appends an end-of-payload marker).
words = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "vmmate", "7z"]
text = "".join(f"{i:05d} {rng.choice(words)} {rng.choice(words)} {i * i % 9973}\n" for i in range(400)).encode()
w("text.bin", text)
for name, lc, lp, pb in [("text_lc3lp0pb2.lzma", 3, 0, 2), ("text_lc0lp2pb0.lzma", 0, 2, 0), ("text_lc4lp0pb4.lzma", 4, 0, 4)]:
    filt = [{"id": lzma.FILTER_LZMA1, "dict_size": 1 << 16, "lc": lc, "lp": lp, "pb": pb, "preset": 9}]
    w(name, lzma.compress(text, format=lzma.FORMAT_RAW, filters=filt))
report("text.bin", text)

# 2. LZMA2 > 2 MiB: several LZMA chunks plus incompressible (stored) chunks.
block = bytes(rng.getrandbits(8) for _ in range(1500))
parts = []
for i in range(2400):
    b = bytearray(block)
    b[i % len(b)] ^= 0x5A
    parts.append(bytes(b[: 700 + (i * 37) % 800]))
noise = bytes(rng.getrandbits(8) for _ in range(20000))
big = b"".join(parts[:1200]) + noise + b"".join(parts[1200:])
w("big.lzma2", lzma.compress(big, format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_LZMA2, "dict_size": 1 << 20}]))
report("big.lzma2", big)

# 3. Synthetic x86: CALL/JMP rel32 sprinkled through code-like bytes -> BCJ x86 + LZMA2.
code = bytearray()
while len(code) < 30000:
    r = rng.random()
    if r < 0.15:
        code += bytes([0xE8]) + rng.randrange(-50000, 50000).to_bytes(4, "little", signed=True)
    elif r < 0.2:
        code += bytes([0xE9]) + rng.randrange(-5000, 5000).to_bytes(4, "little", signed=True)
    elif r < 0.25:
        code += bytes([0x0F, 0x84]) + rng.randrange(-500, 500).to_bytes(4, "little", signed=True)
    else:
        code += bytes(rng.choice([[0x55], [0x48, 0x89, 0xE5], [0x90], [0xC3], [0x48, 0x83, 0xEC, 0x20]]))
code = bytes(code)
w("x86.bcj.lzma2", lzma.compress(code, format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_X86}, {"id": lzma.FILTER_LZMA2, "dict_size": 1 << 16}]))
report("x86.bcj.lzma2", code)

# 4. 4-byte-stride samples -> Delta(4) + LZMA2.
samples = b"".join(((i * 3) & 0xFFFF).to_bytes(2, "little") + ((i * 7) & 0xFFFF).to_bytes(2, "little") for i in range(8000))
w("delta4.lzma2", lzma.compress(samples, format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_DELTA, "dist": 4}, {"id": lzma.FILTER_LZMA2, "dict_size": 1 << 16}]))
report("delta4.lzma2", samples)
