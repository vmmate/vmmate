#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later
"""Exit thunks for the C runtime calls the compiler makes on its own (ARM64EC images).

  scripts/arm64ec-bridges.py link CLANG -- LLD-LINK ARGS...   link, add what is missing, link again
  scripts/arm64ec-bridges.py missing DLL...                   list imports without one (exit 1 if any)
  scripts/arm64ec-bridges.py --selftest

An ARM64EC image calls every import through a check: an ARM64EC target is called directly, an x64
target through the import's exit thunk, which the compiler writes for each call with a prototype.
LLVM turns copies, fills and some maths into calls of memset, memmove, cos ... after that step, so
those imports have no exit thunk and lld fills in the image base instead. Nothing notices while the
C runtime is ARM64EC. A program that brings its own x64 ucrtbase.dll makes the module jump to its
own first byte (c0000005 on the first such call).

link looks at the finished image. For each import without an exit thunk it compiles one function
that calls the import by its C prototype, which makes the compiler write the thunk, and links again
with that object. An import missing from PROTOTYPES fails the build by name. An image without the
gap is linked once and stays as it was.
"""
import os
import re
import struct
import subprocess
import sys
import tempfile

P, Z = "void *", "__SIZE_TYPE__"
# The functions LLVM calls on its own: name -> (result, parameters). C standard prototypes.
PROTOTYPES = {
    "memcpy": (P, (P, P, Z)),
    "memmove": (P, (P, P, Z)),
    "memset": (P, (P, "int", Z)),
    "memcmp": ("int", (P, P, Z)),
    "memchr": (P, (P, "int", Z)),
    "strlen": (Z, (P,)),
    "wcslen": (Z, (P,)),
    "__CxxFrameHandler3": ("int", (P, P, P, P)),
    "ldexp": ("double", ("double", "int")),
    "ldexpf": ("float", ("float", "int")),
    "frexp": ("double", ("double", P)),
    "frexpf": ("float", ("float", P)),
}
for _n in ("sin cos tan asin acos atan sinh cosh tanh exp exp2 log log2 log10 sqrt cbrt "
           "floor ceil trunc rint nearbyint round roundeven").split():
    PROTOTYPES[_n] = ("double", ("double",))
    PROTOTYPES[_n + "f"] = ("float", ("float",))
for _n in "pow fmod atan2 fmin fmax copysign".split():
    PROTOTYPES[_n] = ("double", ("double", "double"))
    PROTOTYPES[_n + "f"] = ("float", ("float", "float"))
PROTOTYPES["fma"] = ("double", ("double",) * 3)
PROTOTYPES["fmaf"] = ("float", ("float",) * 3)


def die(msg):
    sys.exit(f"arm64ec-bridges: {msg}")


class Image:
    """The parts of a PE32+ file the check reads, by RVA."""

    def __init__(self, data):
        self.d = data
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        if data[:2] != b"MZ" or data[pe:pe + 4] != b"PE\0\0":
            raise ValueError("not a PE file")
        n, opt = struct.unpack_from("<H", data, pe + 6)[0], struct.unpack_from("<H", data, pe + 20)[0]
        if struct.unpack_from("<H", data, pe + 24)[0] != 0x20B:
            raise ValueError("not a 64-bit PE file")
        self.base = struct.unpack_from("<Q", data, pe + 48)[0]
        dirs = struct.unpack_from("<I", data, pe + 24 + 108)[0]
        self.dirs = [struct.unpack_from("<II", data, pe + 24 + 112 + 8 * i) for i in range(min(dirs, 16))]
        self.dirs += [(0, 0)] * (16 - len(self.dirs))
        self.sections = [struct.unpack_from("<8xIIII", data, pe + 24 + opt + 40 * i) for i in range(n)]

    def at(self, rva):
        for _, va, size, raw in self.sections:
            if va <= rva < va + size:
                return raw + rva - va
        raise ValueError(f"RVA {rva:#x} is in no section")

    def u32(self, rva):
        return struct.unpack_from("<I", self.d, self.at(rva))[0]

    def u64(self, rva):
        return struct.unpack_from("<Q", self.d, self.at(rva))[0]

    def text(self, rva):
        o = self.at(rva)
        return self.d[o:self.d.index(b"\0", o)].decode("ascii")

    def imports(self):
        """(dll, name, slot offset in the import address table)."""
        at, iat0 = self.dirs[1][0], self.dirs[12][0]
        while at and self.u32(at + 12):
            names, iat, dll, k = self.u32(at) or self.u32(at + 16), self.u32(at + 16), self.text(self.u32(at + 12)), 0
            while v := self.u64(names + 8 * k):
                yield dll, f"#{v & 0xFFFF}" if v >> 63 else self.text((v & 0x7FFFFFFF) + 2), iat - iat0 + 8 * k
                k += 1
            at += 20

    def auxiliary_iat(self):
        """The auxiliary import address table (the check thunks' addresses); 0: not an ARM64EC image."""
        lc = self.dirs[10][0]
        if not lc or self.u32(lc) < 208:
            return 0
        chpe = self.u64(lc + 200)  # IMAGE_LOAD_CONFIG_DIRECTORY64.CHPEMetadataPointer
        return self.u32(chpe - self.base + 44) if chpe else 0


def exit_thunk(img, thunk):
    """The RVA a check thunk puts into x10 (adrp + add); None: another shape."""
    page = None
    for at in range(thunk, thunk + 32, 4):
        w = img.u32(at)
        if w & 0x9F00001F == 0x9000000A:  # adrp x10
            i = ((w >> 5) & 0x7FFFF) << 2 | (w >> 29) & 3
            page = (at & ~0xFFF) + ((i - (1 << 21) if i >> 20 else i) << 12)
        elif w & 0xFFC003FF == 0x9100014A and page is not None:  # add x10, x10, #n
            return page + ((w >> 10) & 0xFFF)
        elif w & 0xFFFFFC1F == 0xD61F0000 or w & 0xFC000000 == 0x14000000:  # br, b
            break
    return None


def missing(data):
    """[(dll, name)] of the imports whose exit thunk is the image base."""
    img = Image(data)
    aux = img.auxiliary_iat()
    if not aux:
        return []
    out, seen, read = [], 0, 0
    for dll, name, slot in img.imports():
        va = img.u64(aux + slot)
        if va <= img.base:
            continue
        seen += 1
        t = exit_thunk(img, va - img.base)
        if t is None:
            continue
        read += 1
        if t == 0:
            out.append((dll, name))
    if seen and not read:
        raise ValueError("the import check thunks have a shape this script does not know")
    return out


def source(names):
    """C that calls each of names by its prototype."""
    out = []
    for n in names:
        ret, args = PROTOTYPES[n]
        out.append(f"{ret} {n}({', '.join(args)});")
        params = ", ".join(f"{t} a{i}" for i, t in enumerate(args))
        out.append(f"{ret} vmm_bridge_{n}({params}) {{ return {n}({', '.join(f'a{i}' for i in range(len(args)))}); }}")
    return "\n".join(out) + "\n"


def output_path(args):
    """The /OUT: of a link command, response files included."""
    out = None
    for a in args:
        if a.startswith("@") and os.path.isfile(a[1:]):
            raw = open(a[1:], "rb").read()
            t = raw.decode("utf-16" if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf-8")
            for q, w in re.findall(r'"((?:[^"\\]|\\.)*)"|(\S+)', t):
                s = q.replace('\\"', '"') or w
                if s[:5].lower() in ("/out:", "-out:"):
                    out = s[5:]
        elif a[:5].lower() in ("/out:", "-out:"):
            out = a[5:].strip('"')
    return out


def read_missing(path):
    try:
        with open(path, "rb") as f:
            return missing(f.read())
    except (OSError, ValueError, struct.error, UnicodeDecodeError) as e:
        die(f"{path}: {e}")


def link(clang, cmd):
    r = subprocess.run(cmd).returncode
    if r:
        return r
    out = output_path(cmd[1:])
    if not out:
        die("the link command names no output file")
    gap = read_missing(out)
    if not gap:
        return 0
    names = sorted({n for _, n in gap})
    unknown = [n for n in names if n not in PROTOTYPES]
    if unknown:
        die(f"{out}: no exit thunk and no prototype for {', '.join(unknown)} (PROTOTYPES in {os.path.basename(__file__)})")
    with tempfile.TemporaryDirectory(prefix="arm64ec-bridges-") as t:
        c, o = os.path.join(t, "bridges.c"), os.path.join(t, "bridges.o")
        with open(c, "w") as f:
            f.write(source(names))
        r = subprocess.run([clang, "-O2", "-fno-builtin", "-c", "-o", o, c]).returncode
        r = r or subprocess.run([*cmd, o]).returncode
    if r:
        return r
    left = read_missing(out)
    if left:
        die(f"{out}: still no exit thunk for {', '.join(f'{d}!{n}' for d, n in left)}")
    return 0


def fixture(thunks, chpe=True):
    """A one-section ARM64EC image importing thunks' names from a.dll, each with its exit thunk RVA."""
    base, va, names = 0x180000000, 0x1000, list(thunks)
    s = bytearray(0x1000)
    put = lambda rva, fmt, *v: struct.pack_into(fmt, s, rva - va, *v)
    lc, meta, ilt, iat, aux, code, strs = 0x1000, 0x1100, 0x1200, 0x1300, 0x1400, 0x1800, 0x1500
    put(lc, "<I", 0x140)
    put(lc + 200, "<Q", base + meta if chpe else 0)
    put(meta + 44, "<I", aux)
    put(0x1180, "<5I", ilt, 0, 0, 0x11F0, iat)
    put(0x11F0, "<6s", b"a.dll\0")
    for k, n in enumerate(names):
        put(strs, "<H", 0)
        put(strs + 2, f"<{len(n) + 1}s", n.encode())
        put(ilt + 8 * k, "<Q", strs)
        t = code + 32 * k
        put(aux + 8 * k, "<Q", base + t)
        page = (thunks[n] >> 12) - (t + 8 >> 12) & 0x1FFFFF
        put(t, "<5I", 0xD000000B, 0xF940016B, 0x9000000A | (page & 3) << 29 | page >> 2 << 5,
            0x9100014A | (thunks[n] & 0xFFF) << 10, 0xD61F0160)
        strs += len(n) + 4 & ~1
    h = bytearray(0x400)
    h[:2] = b"MZ"
    struct.pack_into("<I", h, 0x3C, 0x80)
    h[0x80:0x84] = b"PE\0\0"
    struct.pack_into("<HH12xH", h, 0x84, 0x8664, 1, 240)
    struct.pack_into("<H", h, 0x98, 0x20B)
    struct.pack_into("<Q", h, 0xB0, base)
    struct.pack_into("<I", h, 0x98 + 108, 16)
    for i, v in ((1, (0x1180, 40)), (10, (lc, 0x140)), (12, (iat, 8 * len(names) + 8))):
        struct.pack_into("<II", h, 0x98 + 112 + 8 * i, *v)
    struct.pack_into("<8sIIII", h, 0x98 + 240, b".text", 0x1000, va, 0x1000, 0x400)
    return bytes(h + s)


def selftest():
    good = {"malloc": 0x1A00, "memset": 0x1A40}
    assert missing(fixture(good)) == []
    assert missing(fixture({**good, "memset": 0, "memmove": 0})) == [("a.dll", "memset"), ("a.dll", "memmove")]
    assert missing(fixture({"memset": 0}, chpe=False)) == [], "an x64 image has no thunks to check"
    broken = bytearray(fixture({"memset": 0}))
    broken[0x400 + 0x808:0x400 + 0x80C] = b"\x1f\x20\x03\xd5"  # nop in place of adrp x10
    try:
        missing(bytes(broken))
        raise AssertionError("an unknown thunk shape must not pass as clean")
    except ValueError:
        pass
    c = source(["memset", "log10f"])
    assert "void * vmm_bridge_memset(void * a0, int a1, __SIZE_TYPE__ a2) { return memset(a0, a1, a2); }" in c, c
    assert "float log10f(float);" in c, c
    for n in "memset memmove memcpy cos sin exp2 log log2 log10f __CxxFrameHandler3".split():
        assert n in PROTOTYPES, n
    assert output_path(["/dll", "/OUT:/a b/x.dll"]) == "/a b/x.dll"
    with tempfile.TemporaryDirectory(prefix="arm64ec-bridges-") as t:
        rsp = os.path.join(t, "args")
        with open(rsp, "wb") as f:
            f.write('/dll\n"/OUT:/a b/y.dll"\n'.encode("utf-16"))
        assert output_path(["@" + rsp]) == "/a b/y.dll"
        # link end to end with stand-ins: the first link leaves the gap, the second (with the object) closes it
        out, log = os.path.join(t, "z.dll"), os.path.join(t, "log")
        for name, left in (("gap", {"memset": 0}), ("done", good), ("odd", {"nosuch": 0})):
            with open(os.path.join(t, name), "wb") as f:
                f.write(fixture(left))
        lld = os.path.join(t, "lld")
        with open(lld, "w") as f:
            f.write('#!/bin/sh\necho link >> "$LOG"\nout=; obj=\nfor a in "$@"; do case $a in /out:*) out=${a#/out:} ;; '
                    '*bridges.o) obj=$a ;; esac; done\nif [ -n "$obj" ]; then cp "$AFTER" "$out"; else cp "$FIRST" "$out"; fi\n')
        clang = os.path.join(t, "clang")
        with open(clang, "w") as f:
            f.write('#!/bin/sh\nwhile [ $# -gt 0 ]; do [ "$1" = -o ] && : > "$2"; shift; done\n')
        os.chmod(lld, 0o755)
        os.chmod(clang, 0o755)

        def run(first, after):
            os.environ.update(LOG=log, FIRST=os.path.join(t, first), AFTER=os.path.join(t, after))
            open(log, "w").close()
            try:
                r = link(clang, [lld, f"/out:{out}"])
            except SystemExit as e:
                r = str(e)
            return r, open(log).read().count("link")
        assert run("done", "done") == (0, 1), "no gap: one link"
        assert run("gap", "done") == (0, 2), "a gap: linked again"
        r, n = run("gap", "gap")
        assert "still no exit thunk for a.dll!memset" in str(r) and n == 2, r
        r, n = run("odd", "done")
        assert "no prototype for nosuch" in str(r) and n == 1, r
    print("arm64ec-bridges selftest: ok")


def main(a):
    if a == ["--selftest"]:
        return selftest()
    if len(a) > 3 and a[0] == "link" and a[2] == "--":
        return link(a[1], a[3:])
    if len(a) > 1 and a[0] == "missing":
        bad = 0
        for p in a[1:]:
            for d, n in read_missing(p):
                print(f"{p}: {d}!{n} has no exit thunk")
                bad = 1
        return bad
    die(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
