#!/usr/bin/env python3 -I
"""Seeds for ot_shape: the GSUB, GPOS, GDEF and cmap tables of real fonts (each cut to 64 KiB, the
target's u16 lengths) with a text sample per script in the target's input layout.

  seeds.py <out dir> <font files...>
"""
import os
import struct
import sys

# (script id in vmmate-text's script table, sample text)
SAMPLES = [
    (0x01, "office fi ffl AVATAR Wave"),
    (0x06, "\u0628\u0633\u0645 \u0627\u0644\u0644\u0647 \u0644\u0627"),
    (0x08, "\u05e9\u05c1\u05b8\u05dc\u05d5\u05b9\u05dd"),
    (0x09, "\u0710\u0712\u0713\u0715"),
    (0x14, "\u0e2a\u0e27\u0e31\u0e2a\u0e14\u0e35"),
    (0x18, "\u0915\u094d\u0937\u093f \u0930\u094d\u0915"),
    (0x1a, "\u0995\u09cd\u09b7 \u09b0\u09cd\u0995"),
    (0x3a, "\u1100\u1161\u11a8"),
]


def tables(path):
    b = open(path, "rb").read()
    if b[:4] == b"ttcf":
        (off,) = struct.unpack(">I", b[12:16])
    else:
        off = 0
    (n,) = struct.unpack(">H", b[off + 4:off + 6])
    t = {}
    for i in range(n):
        tag, _, o, ln = struct.unpack(">4sIII", b[off + 12 + 16 * i:off + 28 + 16 * i])
        t[tag] = b[o:o + ln]
    return t


def main():
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    k = 0
    for path in sys.argv[2:]:
        try:
            t = tables(path)
        except (OSError, struct.error):
            continue
        parts = [t.get(tag, b"")[:65535] for tag in (b"GSUB", b"GPOS", b"GDEF", b"cmap")]
        if not parts[0] and not parts[1]:
            continue
        for e, text in SAMPLES:
            for flags in (0, 6):
                head = bytes([e, flags]) + b"".join(struct.pack("<H", len(p)) for p in parts)
                body = text.encode("utf-16-le")
                open(os.path.join(out, f"{os.path.basename(path)}-{e:02x}-{flags}"), "wb").write(
                    head + b"".join(parts) + body)
                k += 1
    print(f"{k} seeds")


main()
