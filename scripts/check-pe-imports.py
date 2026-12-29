#!/usr/bin/env python3 -I
"""Fail on import address table slots that no import descriptor covers.

  scripts/check-pe-imports.py [--self-test] FILE_OR_DIR...

GNU ld (x86_64-pc-windows-gnu) can lay out raw-dylib imports (windows-link's `link!`, kind = "raw-dylib")
with no import descriptor of their own when two crates import the same DLL that way: the slots land in the
IAT but the loader never binds them, so they keep their hint/name RVA and the first call jumps to that
small number (WX-0b's x86-64 vmmate_d3d: GetErrorInfo, called by windows-result on every failed HRESULT,
crashed at 0x2e68ec). This scans every PE given (directories: their *.dll and *.exe) and lists such slots.
"""
import os
import struct
import sys


def orphans(path):
    """[(slot RVA, import name)] for IAT slots outside every descriptor's thunk run; None if not a PE."""
    d = open(path, "rb").read()
    if d[:2] != b"MZ":
        return None
    pe = struct.unpack_from("<I", d, 0x3C)[0]
    if d[pe:pe + 4] != b"PE\0\0":
        return None
    nsec, = struct.unpack_from("<H", d, pe + 6)
    optsz, = struct.unpack_from("<H", d, pe + 20)
    opt = pe + 24
    magic, = struct.unpack_from("<H", d, opt)
    w = 8 if magic == 0x20B else 4
    fmt = "<Q" if w == 8 else "<I"
    ordflag = 1 << (63 if w == 8 else 31)
    dirs = opt + (112 if w == 8 else 96)
    secs = [struct.unpack_from("<IIII", d, opt + optsz + 40 * i + 8) for i in range(nsec)]

    def off(rva):
        for vs, va, rs, ro in secs:
            if va <= rva < va + max(vs, rs) and rva - va < rs:
                return rva - va + ro
        return None

    def ptr(rva):
        o = off(rva)
        return struct.unpack_from(fmt, d, o)[0] if o is not None and o + w <= len(d) else 0

    irva, _ = struct.unpack_from("<II", d, dirs + 8)
    iat, iatsz = struct.unpack_from("<II", d, dirs + 12 * 8)
    if not iat or not iatsz:
        return []
    covered = set()
    o = off(irva) if irva else None
    while o is not None and o + 20 <= len(d):
        _, _, _, name, first = struct.unpack_from("<IIIII", d, o)
        if not first and not name:
            break
        p = first
        while True:
            covered.add(p)
            if ptr(p) == 0:
                break
            p += w
        o += 20
    out = []
    for p in range(iat, iat + iatsz - w + 1, w):
        v = ptr(p)
        if p in covered or v == 0:
            continue
        name = "?"
        if not v & ordflag:
            no = off(v & 0x7FFFFFFF)
            if no is not None:
                name = d[no + 2:no + 66].split(b"\0")[0].decode("latin1") or "?"
        else:
            name = f"#{v & 0xFFFF}"
        out.append((p, name))
    return out


def self_test():
    """A PE32+ with one descriptor (one slot) and an uncovered slot after its terminator."""
    img = bytearray(0x400)
    img[0:2] = b"MZ"
    struct.pack_into("<I", img, 0x3C, 0x40)
    img[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", img, 0x46, 1)          # sections
    struct.pack_into("<H", img, 0x54, 240)        # optional header size
    opt = 0x58
    struct.pack_into("<H", img, opt, 0x20B)
    dirs = opt + 112
    struct.pack_into("<II", img, dirs + 8, 0x1000, 40)      # import directory
    struct.pack_into("<II", img, dirs + 96, 0x1100, 32)     # IAT: 4 slots
    sec = opt + 240
    struct.pack_into("<IIII", img, sec + 8, 0x200, 0x1000, 0x200, 0x200)
    base = 0x200 - 0x1000
    struct.pack_into("<IIIII", img, 0x1000 + base, 0x1080, 0, 0, 0x1180, 0x1100)
    struct.pack_into("<Q", img, 0x1100 + base, 0x1190)      # covered: name A
    struct.pack_into("<Q", img, 0x1110 + base, 0x11A0)      # orphan: name B (after the terminator)
    img[0x1192 + base:0x1194 + base] = b"A\0"
    img[0x11A2 + base:0x11A4 + base] = b"B\0"
    import tempfile
    with tempfile.NamedTemporaryFile(suffix=".dll", delete=False) as f:
        f.write(img)
    try:
        got = orphans(f.name)
    finally:
        os.unlink(f.name)
    if got != [(0x1110, "B")]:
        print(f"self-test FAIL: {got}")
        return 1
    print("check-pe-imports self-test OK")
    return 0


def main(argv):
    if "--self-test" in argv:
        return self_test()
    files = []
    for a in argv:
        if os.path.isdir(a):
            files += sorted(os.path.join(a, n) for n in os.listdir(a) if n.lower().endswith((".dll", ".exe")))
        elif os.path.isfile(a):
            files.append(a)
    bad = 0
    for f in files:
        r = orphans(f)
        if r:
            bad += 1
            print(f"{f}: {len(r)} IAT slot(s) without an import descriptor (never bound by the loader): "
                  + ", ".join(f"{p:#x} {n}" for p, n in r[:8]))
    print(f"check-pe-imports: {len(files)} PE file(s), {bad} with unbound imports")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
