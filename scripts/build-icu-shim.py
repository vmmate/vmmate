#!/usr/bin/env python3 -I
"""Build Windows-style system ICU DLLs (icuuc.dll, icuin.dll, icu.dll) for vmmate bases.

Windows 10 1703+ ships ICU as system DLLs with *unversioned* exports (ucol_open, u_strToUpper,
...). Apps built against the Windows SDK's icu.h (Qt 6, .NET 5+, Chromium-based apps) import
them, and Wine has no ICU at all (compat suite: qBittorrent -> "missing_dll: icuuc.dll").
CrossOver doesn't ship it either.

This tool reads the export tables of the ICU project's official Windows build (versioned
exports, e.g. ucol_open_78 in icuuc78.dll), and emits pure forwarder DLLs with the Windows
names that forward every unversioned name to the real ICU. No ICU code is rebuilt or patched;
the official binaries (Unicode license) sit next to the forwarders in system32 / syswow64.

Usage: scripts/build-icu-shim.py <icu4c-78.3-Win64-MSVC2022.zip> <icu4c-78.3-Win32-MSVC2022.zip> <out-dir>
Output: <out-dir>/{x64,x86}/{icuuc.dll,icuin.dll,icu.dll,icuuc78.dll,icuin78.dll,icudt78.dll}
"""
import os
import re
import struct
import subprocess
import sys
import tempfile
import zipfile


def pe_exports(data):
    """Exported names of a PE image (bytes)."""
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    assert data[pe:pe + 4] == b"PE\0\0"
    nsec = struct.unpack_from("<H", data, pe + 6)[0]
    opt_size = struct.unpack_from("<H", data, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    dd = opt + (96 if magic == 0x10B else 112)
    exp_rva = struct.unpack_from("<I", data, dd)[0]
    secs = []
    for i in range(nsec):
        s = opt + opt_size + 40 * i
        vsize, va, rsize, raw = struct.unpack_from("<IIII", data, s + 8)
        secs.append((va, max(vsize, rsize), raw))

    def off(rva):
        for va, size, raw in secs:
            if va <= rva < va + size:
                return rva - va + raw
        raise ValueError(hex(rva))

    e = off(exp_rva)
    n_names = struct.unpack_from("<I", data, e + 24)[0]
    names_rva = struct.unpack_from("<I", data, e + 32)[0]
    out = []
    for i in range(n_names):
        p = off(struct.unpack_from("<I", data, off(names_rva) + 4 * i)[0])
        out.append(data[p:data.index(b"\0", p)].decode())
    return out


def build(arch_dir, zf, prefix, cc, ver, entry):
    os.makedirs(arch_dir, exist_ok=True)
    real = {}
    for lib in ("icuuc", "icuin", "icudt"):
        name = f"{prefix}/{lib}{ver}.dll"
        data = zf.read(name)
        open(os.path.join(arch_dir, f"{lib}{ver}.dll"), "wb").write(data)
        if lib != "icudt":
            real[lib] = pe_exports(data)
    suffix = re.compile(rf"^(.*)_{ver}$")
    fwd = {}
    for lib, names in real.items():
        fwd[lib] = []
        for n in names:
            m = suffix.match(n)
            if m:  # only the versioned C API; C++ (mangled) symbols are not part of Windows ICU
                fwd[lib].append((m.group(1), f"{lib}{ver}.{n}"))
    with tempfile.TemporaryDirectory() as t:
        stub = os.path.join(t, "stub.c")
        open(stub, "w").write("int __stdcall DllMain(void *h, unsigned long r, void *p) { return 1; }\n")
        for target, libs in (("icuuc", ["icuuc"]), ("icuin", ["icuin"]), ("icu", ["icuuc", "icuin"])):
            d = os.path.join(t, target + ".def")
            with open(d, "w") as f:
                f.write(f"LIBRARY {target}.dll\nEXPORTS\n")
                for lib in libs:
                    for name, to in fwd[lib]:
                        f.write(f"  {name}={to}\n")
            subprocess.run([cc, "-shared", "-nostdlib", "-O2", f"-Wl,--entry,{entry}", "-o",
                            os.path.join(arch_dir, target + ".dll"), stub, d], check=True)
    return {k: len(v) for k, v in fwd.items()}


def main():
    z64, z32, out = sys.argv[1:4]
    ver = re.search(r"icu4c-(\d+)\.", os.path.basename(z64)).group(1)
    with zipfile.ZipFile(z64) as z:
        print("x64", build(os.path.join(out, "x64"), z, "bin64", "x86_64-w64-mingw32-gcc", ver, "DllMain"))
    with zipfile.ZipFile(z32) as z:
        print("x86", build(os.path.join(out, "x86"), z, "bin", "i686-w64-mingw32-gcc", ver, "_DllMain@12"))


if __name__ == "__main__":
    main()
