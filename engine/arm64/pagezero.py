#!/usr/bin/env python3 -I
"""The stage-2 loader's layout (K7e, docs/designs/k7e-two-stage-loader.md).

ld (ld-prime) ignores -image_base for PIE executables and caps -pagezero_size at 4 GB, so the stage-2
loader (wine-low: every segment 4 GB higher than stage 1, __PAGEZERO 8 GB) is made in two steps:

  pagezero.py layout <stage-1 loader> [shift]   prints the -Wl,-segaddr flags that link the same objects
                                                 with every segment `shift` (default 4 GB) higher
  pagezero.py set <linked loader> <size>        writes __PAGEZERO's vmsize in place (the file must be
                                                 re-signed afterwards)

Both refuse anything but a thin 64-bit arm64 MH_EXECUTE whose __PAGEZERO is at address 0; `set` also
refuses unless every other segment starts at or above the new size.
"""
import struct
import sys

MH_MAGIC_64 = 0xFEEDFACF
CPU_ARM64 = 0x0100000C
MH_EXECUTE = 2
LC_SEGMENT_64 = 0x19


def segments(b):
    """[(name, offset of the command, vmaddr, vmsize)] of a thin arm64 executable, else SystemExit."""
    if len(b) < 32:
        raise SystemExit("not a Mach-O file")
    magic, cpu, _sub, ftype, ncmds, sizeofcmds = struct.unpack_from("<IiiIII", b, 0)
    if magic != MH_MAGIC_64 or cpu & 0xFFFFFFFF != CPU_ARM64 or ftype != MH_EXECUTE:
        raise SystemExit("not a thin 64-bit arm64 executable")
    if 32 + sizeofcmds > len(b):
        raise SystemExit("load commands truncated")
    out, off = [], 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", b, off)
        if size < 8 or off + size > 32 + sizeofcmds:
            raise SystemExit("bad load command")
        if cmd == LC_SEGMENT_64:
            if size < 72:  # sizeof(struct segment_command_64): vmaddr/vmsize are read from (and set) inside it
                raise SystemExit("LC_SEGMENT_64 shorter than a segment_command_64")
            name = bytes(b[off + 8:off + 24]).rstrip(b"\0").decode("ascii", "replace")
            vmaddr, vmsize = struct.unpack_from("<QQ", b, off + 24)
            out.append((name, off, vmaddr, vmsize))
        off += size
    if not out or out[0][0] != "__PAGEZERO" or out[0][2] != 0:
        raise SystemExit("no __PAGEZERO at address 0")
    return out


def main(argv):
    if len(argv) >= 2 and argv[0] == "layout":
        shift = int(argv[2], 0) if len(argv) > 2 else 0x100000000
        segs = segments(open(argv[1], "rb").read())
        print(" ".join(f"-Wl,-segaddr,{n},{a + shift:#x}" for n, _o, a, _s in segs[1:]))
        return 0
    if len(argv) == 3 and argv[0] == "set":
        path, size = argv[1], int(argv[2], 0)
        b = bytearray(open(path, "rb").read())
        segs = segments(b)
        low = min(a for _n, _o, a, s in segs[1:] if s)
        if size % 0x4000 or size < 0x100000000 or low < size:
            raise SystemExit(f"__PAGEZERO {size:#x} would overlap the first segment at {low:#x}")
        struct.pack_into("<Q", b, segs[0][1] + 32, size)
        open(path, "wb").write(b)
        print(f"{path}: __PAGEZERO {size:#x}, first segment {low:#x}")
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
