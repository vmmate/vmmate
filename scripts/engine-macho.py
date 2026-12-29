#!/usr/bin/env python3 -I
"""List every Mach-O file in an engine tree (regular files only; symlinks are not followed).

Usage: scripts/engine-macho.py <dir>
Prints one line per Mach-O: "<kind>\t<path relative to dir>", sorted by path, where kind is
  exe  MH_EXECUTE (loaders, wineserver, build tools)
  lib  MH_DYLIB / MH_BUNDLE / anything else loadable (dylibs, Wine's unix .so modules)
Used by scripts/sign-engine.sh (libraries are signed before executables) and
scripts/engine-notices.sh (every Mach-O must be covered by the notices table).
"""
import os
import struct
import sys

THIN = {b"\xcf\xfa\xed\xfe": "<", b"\xce\xfa\xed\xfe": "<", b"\xfe\xed\xfa\xcf": ">", b"\xfe\xed\xfa\xce": ">"}
FAT = (b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf")
MH_EXECUTE = 2


def filetype(path):
    """Mach-O filetype of `path` (first slice of a universal file), or None."""
    with open(path, "rb") as f:
        head = f.read(8)
        if len(head) < 8:
            return None
        if head[:4] in THIN:
            hdr = head + f.read(8)
            return struct.unpack(THIN[head[:4]] + "I", hdr[12:16])[0] if len(hdr) >= 16 else None
        if head[:4] in FAT:
            nfat = struct.unpack(">I", head[4:8])[0]
            # Java class files share 0xcafebabe; a real universal binary has a few slices.
            if not 0 < nfat < 16:
                return None
            entry = f.read(20 if head[:4] == FAT[0] else 32)
            off = struct.unpack(">I", entry[8:12])[0] if head[:4] == FAT[0] else struct.unpack(">Q", entry[8:16])[0]
            f.seek(off)
            slice_head = f.read(16)
            if len(slice_head) < 16 or slice_head[:4] not in THIN:
                return None
            return struct.unpack(THIN[slice_head[:4]] + "I", slice_head[12:16])[0]
    return None


def main():
    if len(sys.argv) != 2 or not os.path.isdir(sys.argv[1]):
        sys.exit(__doc__)
    root = sys.argv[1]
    out = []
    for d, dirs, files in os.walk(root):
        dirs.sort()
        for n in files:
            p = os.path.join(d, n)
            if os.path.islink(p) or not os.path.isfile(p):
                continue
            t = filetype(p)
            if t is not None:
                out.append(("exe" if t == MH_EXECUTE else "lib", os.path.relpath(p, root)))
    for kind, rel in sorted(out, key=lambda x: x[1]):
        print(f"{kind}\t{rel}")


if __name__ == "__main__":
    main()
