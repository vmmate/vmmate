#!/usr/bin/env python3 -I
"""Extract every DXBC container embedded as a DWORD array in C test sources (Wine's
dlls/*/tests/*.c) into <out>/<source-stem>_<n>_<array>.dxbc (n: the array's order in the file) (block B19, docs/designs/d3dcompiler-rust.md).

  extract-dxbc.py <out-dir> <file.c>...

An array is taken when its first word is 0x43425844 ("DXBC") and its size field (word 6) fits in
the array; the bytes are the first size-field bytes. Prints one line per file written.
"""
import os
import re
import struct
import sys

ARRAY = re.compile(r"(?:static\s+)?(?:const\s+)?(?:DWORD|uint32_t|unsigned int)\s+(\w+)\s*\[\]\s*=\s*\{(.*?)\};", re.S)


def main():
    out, files = sys.argv[1], sys.argv[2:]
    os.makedirs(out, exist_ok=True)
    for path in files:
        src = open(path, encoding="latin-1").read()
        stem = os.path.splitext(os.path.basename(path))[0]
        for n, (name, body) in enumerate(ARRAY.findall(src)):
            words = [int(w, 16) for w in re.findall(r"0x([0-9a-fA-F]{1,8})\b", re.sub(r"/\*.*?\*/", "", body, flags=re.S))]
            if len(words) < 8 or words[0] != 0x43425844:
                continue
            data = b"".join(struct.pack("<I", w) for w in words)
            size = words[6]
            if size > len(data):
                continue
            dest = os.path.join(out, f"{stem}_{n:03d}_{name}.dxbc")
            with open(dest, "wb") as f:
                f.write(data[:size])
            print(dest)


if __name__ == "__main__":
    main()
