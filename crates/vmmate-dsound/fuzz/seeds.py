#!/usr/bin/env python3 -I
"""Seeds for vmmate-dsound's fuzz targets (wfx, logic) in each target's input layout.

  seeds.py <corpus dir>

wfx: two flag bytes, then a WAVEFORMATEX: PCM 8-32 bit, IEEE float 32/64, EXTENSIBLE PCM and
float (cbSize 22), multichannel, and edge formats (24/48 bit, 8 channels, odd cbSize).
logic: a speaker-config choice, device and input channels, flags, volume and pan, amplitudes,
listener and buffer 3D parameters, timing, run-ahead samples and notification offsets.
"""
import os
import random
import struct
import sys

PCM = b"\x01\x00\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71"
FLOAT = b"\x03\x00\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71"


def wfx(tag, ch, rate, bits, cb=0, valid=0, mask=0, sub=b""):
    block = ch * bits // 8
    b = struct.pack("<HHIIHHH", tag, ch, rate, rate * block & 0xffffffff, block & 0xffff, bits, cb)
    if tag == 0xFFFE:
        b += struct.pack("<HI", valid, mask) + sub
    return b + bytes(max(0, 18 + cb - len(b)))


def main():
    out = sys.argv[1]
    for t in ("wfx", "logic"):
        os.makedirs(os.path.join(out, t), exist_ok=True)
    k = 0

    def put(t, name, b):
        nonlocal k
        open(os.path.join(out, t, name), "wb").write(b)
        k += 1

    fmts = [
        wfx(1, 2, 44100, 16), wfx(1, 1, 22050, 8), wfx(1, 2, 48000, 24), wfx(1, 2, 96000, 32),
        wfx(3, 2, 48000, 32), wfx(3, 1, 44100, 64), wfx(0xFFFE, 6, 48000, 16, 22, 16, 0x3f, PCM),
        wfx(0xFFFE, 2, 44100, 32, 22, 32, 3, FLOAT), wfx(0xFFFE, 8, 192000, 24, 22, 20, 0x63f, PCM),
        wfx(0xFFFE, 2, 44100, 16, 40, 16, 3, PCM), wfx(2, 2, 22050, 4, 32), wfx(1, 2, 8000, 48),
    ]
    for i, f in enumerate(fmts):
        for fl in (b"\x00\x00", b"\xe1\x00", b"\x51\x82"):
            put("wfx", f"wfx-{i:02d}-{fl.hex()}", fl + f)
    rnd = random.Random(1)
    for i in range(24):
        b = bytes([i % 4, rnd.randrange(256), i % 8, i % 10]) + struct.pack("<I", [0, 0x40, 0xe0, 0x200][i % 4])
        b += bytes(rnd.randrange(256) for _ in range(600))
        put("logic", f"logic-{i:02d}", b)
    print(f"{k} seeds")


main()
