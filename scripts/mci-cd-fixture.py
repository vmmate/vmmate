#!/usr/bin/env python3 -I
"""A virtual CD for winmm:mcicda (docs/designs/mci-cdaudio.md): writes <out>/Music/ with the layout
vmmate's cdaudio device serves (no Track01: a data track, as on a game disc), for
`scripts/winetest.py --drive-c <out> --tests winmm:mcicda` (the test program runs from C:\\, so
C:\\Music is beside it).

  Track02.wav  6 s, 44,100 Hz stereo 16-bit (Red Book's own format)
  Track03.ogg  1.5 s Ogg Vorbis, 22,050 Hz stereo (crates/vmmate-mci/tests/data/sine.ogg)
  Track04.wav  6 s, 22,050 Hz mono 16-bit (the last track: the test plays it for seconds)

Usage: scripts/mci-cd-fixture.py <out>
"""
import math
import os
import shutil
import struct
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def wav(path, rate, channels, secs, freq):
    n = int(rate * secs)
    frames = bytearray()
    for i in range(n):
        v = int(8000 * math.sin(2 * math.pi * freq * i / rate))
        frames += struct.pack("<h", v) * channels
    block = 2 * channels
    hdr = b"RIFF" + struct.pack("<I", 36 + len(frames)) + b"WAVE"
    hdr += b"fmt " + struct.pack("<IHHIIHH", 16, 1, channels, rate, rate * block, block, 16)
    hdr += b"data" + struct.pack("<I", len(frames))
    with open(path, "wb") as f:
        f.write(hdr + frames)


def main(argv):
    if len(argv) != 1:
        sys.exit(__doc__)
    music = os.path.join(argv[0], "Music")
    os.makedirs(music, exist_ok=True)
    wav(os.path.join(music, "Track02.wav"), 44100, 2, 6, 330)
    shutil.copy(os.path.join(ROOT, "crates/vmmate-mci/tests/data/sine.ogg"), os.path.join(music, "Track03.ogg"))
    wav(os.path.join(music, "Track04.wav"), 22050, 1, 6, 550)
    print(f"wrote {music}: Track02.wav Track03.ogg Track04.wav")


if __name__ == "__main__":
    main(sys.argv[1:])
