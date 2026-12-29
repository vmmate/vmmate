#!/usr/bin/env python3 -I
"""Seeds for vmmate-mci's fuzz targets (cue, msf, wav, ogg) in each target's input layout.

  seeds.py <corpus dir> [ogg files...]

cue: probe base u64, probe step u32, u16 sheet length, the sheet, an MCI command script.
msf: a track count, a u32 length per track (top bit: data), the script.
wav: RIFF WAVE files (PCM 8/16 bit, mono/stereo, EXTENSIBLE, extra and odd chunks).
ogg: the Ogg Vorbis files given (tests/data/sine.ogg, ffmpeg output), whole and cut.
"""
import os
import struct
import sys

SHEETS = [
    """FILE "Game (Track 1).bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE "Game (Track 2).bin" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
FILE "Game (Track 3).bin" BINARY
  TRACK 03 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
""",
    """FILE "game.bin" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:02:00
    INDEX 01 12:34:56
  TRACK 03 AUDIO
    INDEX 00 20:00:00
    INDEX 01 20:02:00
    POSTGAP 00:01:00
""",
    """REM GENRE Game
CATALOG 0000000000000
FILE "data.iso" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
FILE "music\\track02.wav" WAVE
  TRACK 02 AUDIO
    FLAGS DCP
    INDEX 01 00:00:00
FILE "track03.wav" WAVE
  TRACK 03 AUDIO
    INDEX 01 00:00:32
FILE "track04.mp3" MP3
  TRACK 04 AUDIO
    INDEX 01 00:00:00
""",
    """file "a.bin" binary
track 1 audio
index 1 0:0:0
track 2 cdg
index 1 1:0:0
""",
]

# op byte, flag byte, two u32 values: set TMSF, play from track 2 to 3, status position,
# seek to end, play, pause, resume, advance, status length of track 1, close
SCRIPT = b"".join(
    struct.pack("<BBII", op, fb, a, b)
    for op, fb, a, b in [
        (6, 0x00, 0, 0),
        (0x86, 0x02, 10, 3),
        (0, 0x0d, 0x0002, 0x0003),
        (5, 0x01, 1, 0),
        (1, 0x40, 0, 0),
        (0, 0x00, 0, 0),
        (3, 0x01, 0, 0),
        (4, 0x01, 0, 0),
        (8, 0x00, 75 * 60, 0),
        (0x0d, 0x11, 0x0001, 1),
        (7, 0x08, 4, 0),
        (9, 0x01, 0, 0),
    ]
)


def wav(rate, ch, bits, frames, ext=False, extra=b"", odd_data=False):
    block = ch * bits // 8
    if ext:
        fmt = struct.pack("<HHIIHHHHI", 0xFFFE, ch, rate, rate * block, block, bits, 22, bits, 3)
        fmt += struct.pack("<H", 1) + b"\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71"
    else:
        fmt = struct.pack("<HHIIHH", 1, ch, rate, rate * block, block, bits)
    data = bytes((i * 7) & 0xff for i in range(frames * block))
    dlen = len(data) + (1 if odd_data else 0)
    body = b"WAVE" + b"fmt " + struct.pack("<I", len(fmt)) + fmt + extra + b"data" + struct.pack("<I", dlen) + data
    return b"RIFF" + struct.pack("<I", len(body)) + body


def main():
    out = sys.argv[1]
    for t in ("cue", "msf", "wav", "ogg"):
        os.makedirs(os.path.join(out, t), exist_ok=True)
    k = 0

    def put(t, name, b):
        nonlocal k
        open(os.path.join(out, t, name), "wb").write(b)
        k += 1

    for i, s in enumerate(SHEETS):
        text = s.encode()
        for base, step in ((2352 * 6000, 2352 * 1500), (44100 * 3, 0), (0, 1), (2**64 - 1, 2**32 - 1)):
            put("cue", f"cue-{i}-{base:x}", struct.pack("<QIH", base, step, len(text)) + text + SCRIPT)
    for lens in ([4500 | 1 << 31, 750, 1500], [1], [75 * 60 * 74], [300] * 99, [2**31 - 1, 5], [150, 0, 150]):
        put("msf", f"msf-{len(lens)}-{lens[0]:x}", bytes([len(lens)]) + b"".join(struct.pack("<I", v) for v in lens) + SCRIPT)
    junk = b"LIST" + struct.pack("<I", 4) + b"INFO"
    for args in ((44100, 2, 16, 100), (22050, 1, 8, 50), (8000, 1, 16, 7), (192000, 2, 16, 3)):
        put("wav", "wav-%d-%d-%d" % args[:3], wav(*args))
        put("wav", "wav-ext-%d-%d-%d" % args[:3], wav(*args, ext=True, extra=junk))
    put("wav", "wav-odd", wav(11025, 2, 8, 9, extra=b"fact" + struct.pack("<I", 3) + b"abc\x00", odd_data=True))
    for p in sys.argv[2:]:
        b = open(p, "rb").read()
        name = os.path.basename(p)
        put("ogg", name, b)
        put("ogg", name + "-head", b[: min(len(b), 8192)])
    print(f"{k} seeds")


main()
