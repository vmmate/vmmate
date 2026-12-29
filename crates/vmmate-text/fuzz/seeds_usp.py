#!/usr/bin/env python3 -I
"""Seeds for usp: texts in the scripts vmmate-text shapes (and mixed BiDi runs), each with a few
cMaxItems, flag and glyph-count choices and caret bytes, in the target's input layout.

  seeds_usp.py <out dir>
"""
import os
import struct
import sys

TEXTS = [
    "Hello, world 123",
    "office fi ffl AVATAR\tWave.",
    "\u0628\u0633\u0645 \u0627\u0644\u0644\u0647 123 abc",
    "abc \u05e9\u05dc\u05d5\u05dd def \u0661\u0662\u0663",
    "\u0e2a\u0e27\u0e31\u0e2a\u0e14\u0e35\u0e04\u0e23\u0e31\u0e1a",
    "\u0915\u094d\u0937\u093f \u0930\u094d\u0915 \u0964",
    "\u0995\u09cd\u09b7 \u09b0\u09cd\u0995",
    "\u202eRLO text\u202c \u2067isolate\u2069 \u200d\u200c",
    "\u4e2d\u6587 \u65e5\u672c\u8a9e \uac00\ub098\ub2e4",
    "\ud83d\ude00 \ud800 \udc00 surrogates",
    "a\u0301e\u0300 combining \u0308\u0308",
]


def main():
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    k = 0
    for i, text in enumerate(TEXTS):
        units = text.encode("utf-16-le", "surrogatepass")
        n = len(units) // 2
        for max_items, flags, glyphs in ((64, 0x03, n), (2, 0x07, 1), (3, 0x2b, 2 * n), (255, 0xff, 255), (n + 1, 0x13, n)):
            caret = bytes((j * 37 + i) & 0xff for j in range(64 + 6 * max(glyphs, 1)))
            head = struct.pack("<BBBBH", max_items & 0xff, flags, 1 + i, glyphs & 0xff, n)
            open(os.path.join(out, f"usp-{i:02d}-{max_items}-{flags:02x}"), "wb").write(head + units + caret)
            k += 1
    print(f"{k} seeds")


main()
