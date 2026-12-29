#!/usr/bin/env python3 -I
"""PE census for trimming the packaged engine (docs/designs/packaging.md "Size").

  scripts/pe-census.py imports <engine lib/wine> <out.json> <app dir|file>...
      Which engine PE modules the given apps can reach: the static and delay-load import closure
      of every PE file under the app dirs, plus the engine's own boot set (programs Wine starts
      by itself) and every module wine.inf names, resolved through the engine's aarch64-windows
      and i386-windows modules (and their imports, transitively). Writes the reached and the
      unreached modules per arch with sizes.
  scripts/pe-census.py functions <module-regex> <out.json> <app dir|file>...
      Which functions of the matching modules (e.g. 'xinput.*|dinput8?') each app PE file uses: its
      static and delay-load imports by name or ordinal, and the dynamic-load evidence (the module
      names as strings in the file, ASCII or UTF-16, and with PE_CENSUS_ENGINE_LIB=<engine lib/wine>
      the modules' export names found as strings: LoadLibrary + GetProcAddress users such as SDL).
      Writes per file and the totals per function.
  scripts/pe-census.py padding <dir> [file-alignment]
      Bytes the PE files under <dir> would shrink by with a smaller file alignment (default
      0x4000: the smallest that still lets 16K-page hosts map sections from the file).

Static analysis only: modules loaded by name at run time (LoadLibrary, COM servers, plugins)
are found only through wine.inf, the boot set and the explicit keep list in the manifest that
scripts/package.sh applies (VMM_PKG_TRIM); dynamic loads must be confirmed by running the apps.
"""
import json
import os
import re
import struct
import sys

BOOT = ["ntdll", "kernel32", "kernelbase", "wow64", "wow64win", "wow64cpu", "win32u", "user32", "gdi32",
        "wineboot.exe", "services.exe", "winedevice.exe", "plugplay.exe", "explorer.exe", "rpcss.exe",
        "svchost.exe", "start.exe", "conhost.exe", "cmd.exe", "rundll32.exe", "msiexec.exe", "regsvr32.exe",
        "reg.exe", "winemenubuilder.exe", "tabtip.exe", "winemagic.drv", "winemac.drv", "vmmate_x64",
        "vmmate_x86", "xtajit", "xtajit64", "ucrtbase", "msvcrt", "uxtheme", "comctl32", "imm32", "dwmapi",
        "setupapi", "advapi32", "ole32", "oleaut32", "rpcrt4", "combase", "sechost", "shell32", "shlwapi",
        "mscoree", "mshtml", "iertutil", "winevulkan", "vulkan-1", "opengl32", "d3d9", "d3d11", "dxgi",
        "wined3d", "dbghelp", "crypt32", "bcrypt", "ws2_32", "nsi", "iphlpapi", "secur32", "dnsapi"]


def norm(name):
    n = name.lower()
    return n if "." in n else n + ".dll"


def read_pe(path):
    """(machine, [(name, raw_size, raw_offset, vsize)], imports) or None."""
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError:
        return None
    if data[:2] != b"MZ" or len(data) < 0x40:
        return None
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe:pe + 4] != b"PE\0\0":
        return None
    machine, nsec = struct.unpack_from("<HH", data, pe + 4)
    opt_size = struct.unpack_from("<H", data, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    dd = opt + (112 if magic == 0x20B else 96)
    ndd = struct.unpack_from("<I", data, dd - 4)[0]
    dirs = [struct.unpack_from("<II", data, dd + 8 * i) for i in range(min(ndd, 16))]
    secs = []
    sh = opt + opt_size
    for i in range(nsec):
        name, vsize, va, rsize, roff = struct.unpack_from("<8sIIII", data, sh + 40 * i)
        secs.append((name.rstrip(b"\0").decode(errors="replace"), va, vsize, rsize, roff))

    def off(rva):
        for _, va, vs, rs, ro in secs:
            if va <= rva < va + max(vs, rs):
                return ro + rva - va
        return None

    def cstr(rva):
        o = off(rva)
        if o is None:
            return None
        e = data.find(b"\0", o)
        return data[o:e].decode(errors="replace")

    imports = set()
    for idx, step, name_at in ((1, 20, 12), (13, 32, 4)):  # import, delay-import directories
        if idx >= len(dirs) or not dirs[idx][0]:
            continue
        o = off(dirs[idx][0])
        while o is not None and o + step <= len(data):
            name_rva = struct.unpack_from("<I", data, o + name_at)[0]
            if not name_rva:
                break
            n = cstr(name_rva)
            if n:
                imports.add(norm(n))
            o += step
    falign = struct.unpack_from("<I", data, opt + 36)[0]
    return machine, secs, imports, falign


def import_functions(path, mod_re):
    """{module: set(function name or '#ordinal')} for the imported modules matching mod_re."""
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError:
        return {}
    if data[:2] != b"MZ" or len(data) < 0x40:
        return {}
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if pe + 24 > len(data) or data[pe:pe + 4] != b"PE\0\0":
        return {}
    nsec = struct.unpack_from("<H", data, pe + 6)[0]
    opt_size = struct.unpack_from("<H", data, pe + 20)[0]
    opt = pe + 24
    pe64 = struct.unpack_from("<H", data, opt)[0] == 0x20B
    dd = opt + (112 if pe64 else 96)
    ndd = struct.unpack_from("<I", data, dd - 4)[0]
    dirs = [struct.unpack_from("<II", data, dd + 8 * i) for i in range(min(ndd, 16))]
    secs = [struct.unpack_from("<8sIIII", data, opt + opt_size + 40 * i) for i in range(nsec)]

    def off(rva):
        for _, vs, va, rs, ro in secs:
            if va <= rva < va + max(vs, rs):
                return ro + rva - va
        return None

    def cstr(rva):
        o = off(rva)
        if o is None:
            return None
        return data[o:data.find(b"\0", o)].decode(errors="replace")

    out = {}
    tsize, flag = (8, 1 << 63) if pe64 else (4, 1 << 31)
    # (directory, descriptor size, name offset, name-table offset): import (OriginalFirstThunk,
    # FirstThunk when 0), delay import (ImportNameTable)
    for idx, step, name_at, thunk_at in ((1, 20, 12, 0), (13, 32, 4, 16)):
        if idx >= len(dirs) or not dirs[idx][0]:
            continue
        o = off(dirs[idx][0])
        while o is not None and o + step <= len(data):
            name_rva = struct.unpack_from("<I", data, o + name_at)[0]
            if not name_rva:
                break
            mod = norm(cstr(name_rva) or "")
            thunks = struct.unpack_from("<I", data, o + thunk_at)[0]
            if not thunks and idx == 1:
                thunks = struct.unpack_from("<I", data, o + 16)[0]
            if re.fullmatch(mod_re, mod.rsplit(".", 1)[0], re.I) and thunks:
                t = off(thunks)
                funcs = out.setdefault(mod, set())
                while t is not None and t + tsize <= len(data):
                    v = struct.unpack_from("<Q" if pe64 else "<I", data, t)[0]
                    if not v:
                        break
                    if v & flag:
                        funcs.add(f"#{v & 0xFFFF}")
                    else:
                        n = cstr((v & 0x7FFFFFFF) + 2)
                        if n:
                            funcs.add(n)
                    t += tsize
            o += step
    return out


def cmd_functions(mod_re, out, apps, lib=None):
    """Per app PE file: imported functions of the matching modules, and dynamic-load strings."""
    names = set()
    if lib:  # export names of the matching engine modules, for the string scan
        for m in engine_modules(lib).values():
            for f, p in m.items():
                if re.fullmatch(mod_re, f.rsplit(".", 1)[0], re.I):
                    blob = open(p, "rb").read()
                    names |= set(re.findall(rb"\0((?:XInput|DirectInput|joy|Joy|HidD_|HidP_)[A-Za-z0-9_]+)(?=\0)", blob))
    mod_pat = re.compile(rb"(?:" + mod_re.encode() + rb")\.dll", re.I)
    result, totals = {"modules": mod_re, "files": {}}, {}
    for a in apps:
        top = os.path.basename(a.rstrip("/"))
        walk = [(os.path.dirname(a), [], [os.path.basename(a)])] if os.path.isfile(a) else os.walk(a)
        for d, _, files in walk:
            for f in files:
                p = os.path.join(d, f)
                if read_pe(p) is None:
                    continue
                imp = import_functions(p, mod_re)
                data = open(p, "rb").read()
                wide = data.replace(b"\0", b"")  # UTF-16 names (ASCII range) as bytes
                dyn_mods = sorted({m.group(0).decode().lower() for blob in (data, wide) for m in mod_pat.finditer(blob)})
                dyn_funcs = sorted({n.decode() for n in names if n in data}) if dyn_mods else []
                if not imp and not dyn_mods:
                    continue
                rel = os.path.relpath(p, a) if os.path.isdir(a) else f
                result["files"][f"{top}/{rel}"] = {"imports": {k: sorted(v) for k, v in imp.items()},
                                                   "strings_modules": dyn_mods, "strings_functions": dyn_funcs}
                for k, v in imp.items():
                    for fn in v:
                        totals.setdefault(f"{k}!{fn}", set()).add(top)
                for k in dyn_mods:
                    totals.setdefault(f"(loads) {k}", set()).add(top)
                for fn in dyn_funcs:
                    totals.setdefault(f"(dynamic)!{fn}", set()).add(top)
    result["totals"] = {k: sorted(v) for k, v in sorted(totals.items())}
    json.dump(result, open(out, "w"), indent=1)
    for k, v in result["totals"].items():
        print(f"{k}: {len(v)} ({', '.join(v)})")
    print(f"{len(result['files'])} files; wrote {out}")


def engine_modules(lib):
    mods = {}
    for arch in ("aarch64-windows", "i386-windows"):
        d = os.path.join(lib, arch)
        for f in os.listdir(d):
            p = os.path.join(d, f)
            if os.path.isfile(p) and not f.endswith(".a"):
                mods.setdefault(arch, {})[f.lower()] = p
    return mods


def cmd_imports(lib, out, apps):
    mods = engine_modules(lib)
    wine_inf = os.path.join(os.path.dirname(os.path.dirname(lib)), "share", "wine", "wine.inf")
    inf_names = set()
    if os.path.exists(wine_inf):
        for m in re.finditer(r"([A-Za-z0-9_.+-]+\.(?:dll|exe|drv|sys|ocx|cpl|acm|ax|tlb|msstyles))", open(wine_inf, errors="replace").read(), re.I):
            inf_names.add(m.group(1).lower())
    seeds = set(norm(b) for b in BOOT) | inf_names
    app_files = 0
    for a in apps:
        walk = [(a, [], [os.path.basename(a)])] if os.path.isfile(a) else os.walk(a)
        for d, _, files in walk:
            for f in files:
                p = os.path.join(d, f) if os.path.isdir(a) else a
                r = read_pe(p)
                if r:
                    app_files += 1
                    seeds |= r[2]
    result = {"apps": apps, "app_pe_files": app_files, "arch": {}}
    for arch, m in mods.items():
        reached = set()
        todo = [s for s in seeds if s in m]
        while todo:
            n = todo.pop()
            if n in reached:
                continue
            reached.add(n)
            r = read_pe(m[n])
            if r:
                todo += [i for i in r[2] if i in m and i not in reached]
        size = lambda names: sum(os.path.getsize(m[n]) for n in names)
        unreached = sorted(set(m) - reached)
        result["arch"][arch] = {
            "modules": len(m), "reached": len(reached), "reached_bytes": size(reached),
            "unreached_bytes": size(unreached),
            "unreached": [[n, os.path.getsize(m[n])] for n in sorted(unreached, key=lambda n: -os.path.getsize(m[n]))],
        }
        print(f"{arch}: {len(m)} modules, reached {len(reached)} ({size(reached) / 1e6:.0f} MB), "
              f"unreached {len(unreached)} ({size(unreached) / 1e6:.0f} MB)")
    json.dump(result, open(out, "w"), indent=1)
    print(f"{app_files} app PE files; wrote {out}")


def cmd_padding(d, align):
    total = saved = n = 0
    for dp, _, files in os.walk(d):
        for f in files:
            p = os.path.join(dp, f)
            r = read_pe(p)
            if not r:
                continue
            _, secs, _, falign = r
            if falign <= align:
                continue
            n += 1
            size = os.path.getsize(p)
            total += size
            # Headers + each section's raw data rounded to the new alignment (data is unchanged).
            first = min((ro for *_, ro in secs if ro), default=size)
            new = (first + align - 1) // align * align if first else 0
            for _, va, vs, rs, ro in secs:
                if rs:
                    used = min(rs, vs) if vs else rs
                    new += (used + align - 1) // align * align
            new += max(0, size - max((ro + rs for *_, rs, ro in secs), default=size))  # overlay (certificates, debug)
            saved += max(0, size - new)
    print(f"{n} files with file alignment > {align:#x}: {total / 1e6:.0f} MB, ~{saved / 1e6:.0f} MB smaller at {align:#x}")


def main():
    if len(sys.argv) >= 4 and sys.argv[1] == "imports":
        cmd_imports(sys.argv[2], sys.argv[3], sys.argv[4:])
    elif len(sys.argv) >= 5 and sys.argv[1] == "functions":
        cmd_functions(sys.argv[2], sys.argv[3], sys.argv[4:], os.environ.get("PE_CENSUS_ENGINE_LIB"))
    elif len(sys.argv) in (3, 4) and sys.argv[1] == "padding":
        cmd_padding(sys.argv[2], int(sys.argv[3], 0) if len(sys.argv) == 4 else 0x4000)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
