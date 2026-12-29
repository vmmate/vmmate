"""Point a mingw PE's delay-import data directory (13) at its delay descriptors.

GNU ld links dlltool's delay-load thunks but leaves the directory empty. The descriptors are
32-byte records (attributes 1 = RVA-based, DLL name RVA, module handle RVA, IAT RVA, INT RVA, bound
IAT, unload IAT, timestamp); this finds the first record whose name RVA names a DLL, counts the
records of that shape after it and writes the directory in place.
  set-delay-dir.py <pe>
"""
import struct
import sys

path = sys.argv[1]
b = bytearray(open(path, "rb").read())
pe = struct.unpack_from("<I", b, 0x3C)[0]
nsec = struct.unpack_from("<H", b, pe + 6)[0]
optsz = struct.unpack_from("<H", b, pe + 20)[0]
opt = pe + 24
magic = struct.unpack_from("<H", b, opt)[0]
dirs = opt + (112 if magic == 0x20B else 96)
secs = []
for i in range(nsec):
    s = opt + optsz + 40 * i
    vsz, va, rsz, raw = struct.unpack_from("<IIII", b, s + 8)
    secs.append((va, max(vsz, rsz), raw, rsz))


def off(rva):
    for va, sz, raw, rsz in secs:
        if va <= rva < va + sz and rva - va < rsz:
            return raw + rva - va
    return None


def cstr(rva):
    o = off(rva)
    if o is None:
        return b""
    e = b.find(b"\0", o)
    return bytes(b[o:e])


found = None
for va, sz, raw, rsz in secs:
    for o in range(raw, raw + rsz - 32, 4):
        attrs, name, mod, iat, intt = struct.unpack_from("<IIIII", b, o)
        if attrs == 1 and name and cstr(name).lower().endswith(b".dll") and off(iat) and off(intt) and off(mod):
            found = va + o - raw
            break
    if found:
        break
if found is None:
    sys.exit(f"{path}: no delay descriptor")
n = 1
while True:
    attrs, name = struct.unpack_from("<II", b, off(found) + 32 * n)
    if attrs != 1 or not cstr(name).lower().endswith(b".dll"):
        break
    n += 1
# GNU ld writes no all-zero record after them: walkers that stop at one read on and fail there
struct.pack_into("<II", b, dirs + 13 * 8, found, 32 * n)
open(path, "wb").write(b)
print(f"{path}: delay directory at {found:#x}, {n} DLL(s)")
