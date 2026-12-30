#!/usr/bin/env python3 -I
"""Build Windows-style system ICU DLLs (icuuc.dll, icuin.dll, icu.dll) for vmmate bases.

Windows 10 1703+ ships ICU as system DLLs with *unversioned* exports (ucol_open, u_strToUpper,
...). Apps built against the Windows SDK's icu.h (Qt 6, .NET 5+, Chromium-based apps) import
them, and Wine has no ICU at all (compat suite: qBittorrent -> "missing_dll: icuuc.dll").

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


def _pe_export_dir(data):
    """Return (exp_rva, exp_size, rva_to_offset) for a PE image's export directory."""
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    assert data[pe:pe + 4] == b"PE\0\0"
    nsec = struct.unpack_from("<H", data, pe + 6)[0]
    opt_size = struct.unpack_from("<H", data, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    dd = opt + (96 if magic == 0x10B else 112)
    exp_rva, exp_size = struct.unpack_from("<II", data, dd)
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

    return exp_rva, exp_size, off


def _cstr(data, p):
    return data[p:data.index(b"\0", p)].decode()


def pe_exports(data):
    """Exported names of a PE image (bytes)."""
    exp_rva, _, off = _pe_export_dir(data)
    if not exp_rva:
        return []
    e = off(exp_rva)
    n_names = struct.unpack_from("<I", data, e + 24)[0]
    names_off = off(struct.unpack_from("<I", data, e + 32)[0])
    out = []
    for i in range(n_names):
        p = off(struct.unpack_from("<I", data, names_off + 4 * i)[0])
        out.append(_cstr(data, p))
    return out


def forwards(data):
    """{export name: forward string} for forwarded named exports of a PE image (bytes)."""
    exp_rva, exp_size, off = _pe_export_dir(data)
    if not exp_rva or not exp_size:
        return {}
    e = off(exp_rva)
    n_funcs, n_names = struct.unpack_from("<II", data, e + 20)
    funcs_rva, names_rva, ords_rva = struct.unpack_from("<III", data, e + 28)
    if not n_names:
        return {}
    funcs_off = off(funcs_rva)
    names_off = off(names_rva)
    ords_off = off(ords_rva)
    out = {}
    for i in range(n_names):
        ord_idx = struct.unpack_from("<H", data, ords_off + 2 * i)[0]
        if ord_idx >= n_funcs:
            raise ValueError(f"export ordinal index out of range: {ord_idx} >= {n_funcs}")
        func_rva = struct.unpack_from("<I", data, funcs_off + 4 * ord_idx)[0]
        if exp_rva <= func_rva < exp_rva + exp_size:
            name = _cstr(data, off(struct.unpack_from("<I", data, names_off + 4 * i)[0]))
            out[name] = _cstr(data, off(func_rva))
    return out


def build(arch_dir, zf, prefix, cc, ver, entry):
    os.makedirs(arch_dir, exist_ok=True)
    real = {}
    for lib in ("icuuc", "icuin", "icudt"):
        name = f"{prefix}/{lib}{ver}.dll"
        data = zf.read(name)
        with open(os.path.join(arch_dir, f"{lib}{ver}.dll"), "wb") as fh:
            fh.write(data)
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
        with open(stub, "w") as fh:
            fh.write("int __stdcall DllMain(void *h, unsigned long r, void *p) { return 1; }\n")
        for target, libs in (("icuuc", ["icuuc"]), ("icuin", ["icuin"]), ("icu", ["icuuc", "icuin"])):
            d = os.path.join(t, target + ".def")
            with open(d, "w") as f:
                f.write(f"LIBRARY {target}.dll\nEXPORTS\n")
                for lib in libs:
                    for name, to in fwd[lib]:
                        f.write(f"  {name}={to}\n")
            subprocess.run(
                [os.fspath(cc), "-shared", "-nostdlib", "-O2",
                 "-Wl,--no-insert-timestamp", f"-Wl,--entry,{entry}",
                 "-o", target + ".dll", stub, d],
                check=True,
                cwd=arch_dir,  # ld derives the image base from the -o name: no path in it
            )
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
