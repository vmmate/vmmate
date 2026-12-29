#!/usr/bin/env python3 -I
"""The engine's carrier set (OPT-LAUNCH, docs/designs/opt-launch-shared-image.md "Wiring"): which native PE modules
of lib/wine/aarch64-windows get a shared-code carrier. engine/arm64/carriers.sh writes carriers only for the modules
engine/arm64/carrier-modules.txt names; every other module keeps the loader's one-copy fill.

The set comes from the engine's own probe programs, never from an app or game list:
  * every probe program scripts/engine-probes.py's build() links: its direct imports are modelled from its link
    line (kernel32 and the UCRT that llvm-mingw links by default, only kernel32 with -nostdlib, plus each -l<dll>
    import library; static libraries such as uuid or dxguid add no import);
  * the session programs every probe environment runs (wineboot.exe and the services it starts, cmd.exe, start.exe);
  * the vmmate-d3d test executor (scripts/d3d-wine-tests.py), seeded with the D3D stack d3d11, dxgi and d3d12.
Each program's module set is the transitive closure of the static imports (data directory 1) and the delay imports
(data directory 13) of the engine's own PE files, api-ms-*/ext-ms-* names resolved through the engine's
apisetschema.dll. A module's load count is the number of programs whose closure contains it. The carrier set is
every module at least half of the probe programs load, the CORE modules below, and the D3D stack with its closure.

Usage: python3 -I scripts/carrier-modules.py <lib/wine> [--table] [--write [FILE]] [--check [FILE]]
  --table   print every module of any closure with its counts and code size
  --write   rewrite the list file (engine/arm64/carrier-modules.txt by default, header included)
  --check   exit 1 when the list file differs from the derivation
"""
import argparse
import ast
import os
import re
import struct
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PROBES = os.path.join(ROOT, "scripts", "engine-probes.py")
LIST = os.path.join(ROOT, "engine", "arm64", "carrier-modules.txt")
SESSION = ["wineboot.exe", "services.exe", "plugplay.exe", "winedevice.exe", "rpcss.exe", "svchost.exe",
           "explorer.exe", "cmd.exe", "start.exe"]
CRT = ["kernel32.dll", "api-ms-win-crt-runtime-l1-1-0.dll", "api-ms-win-crt-stdio-l1-1-0.dll"]
D3D = ["d3d11.dll", "dxgi.dll", "d3d12.dll"]
CORE = ["ntdll.dll", "kernel32.dll", "kernelbase.dll", "user32.dll", "gdi32.dll", "win32u.dll", "ucrtbase.dll",
        "msvcrt.dll", "vcruntime140.dll", "combase.dll", "ole32.dll"]
STATIC_LIBS = {"uuid", "dxguid"}
EXEC = 0x20000000


class Pe:
    def __init__(self, path):
        self.data = d = open(path, "rb").read()
        if d[:2] != b"MZ":
            raise ValueError(f"{path}: not MZ")
        pe = struct.unpack_from("<I", d, 0x3C)[0]
        if d[pe:pe + 4] != b"PE\0\0":
            raise ValueError(f"{path}: not PE")
        nsec, = struct.unpack_from("<H", d, pe + 6)
        optsz, = struct.unpack_from("<H", d, pe + 20)
        opt = pe + 24
        magic, = struct.unpack_from("<H", d, opt)
        dirs = opt + (112 if magic == 0x20B else 96)
        self.dirs = [struct.unpack_from("<II", d, dirs + 8 * i) for i in range(16)]
        self.sections = []
        for i in range(nsec):
            s = opt + optsz + 40 * i
            name = d[s:s + 8].rstrip(b"\0").decode("latin-1")
            vsize, va, rawsize, raw = struct.unpack_from("<IIII", d, s + 8)
            flags, = struct.unpack_from("<I", d, s + 36)
            self.sections.append((name, va, vsize, raw, rawsize, flags))

    def off(self, rva):
        for _, va, vsize, raw, rawsize, _ in self.sections:
            if va <= rva < va + max(vsize, rawsize):
                return raw + rva - va
        raise ValueError(f"rva {rva:#x} outside every section")

    def cstr(self, rva):
        o = self.off(rva)
        return self.data[o:self.data.index(b"\0", o)].decode("latin-1")

    def code_size(self):
        """Bytes of the executable sections (their virtual size), what a carrier repeats."""
        return sum(vsize for _, _, vsize, _, _, flags in self.sections if flags & EXEC)

    def imports(self):
        """(dll name, delayed) for every static and delay import descriptor."""
        out = []
        for index, stride, field in ((1, 20, 3), (13, 32, 1)):
            rva, size = self.dirs[index]
            if not (rva and size):
                continue
            o = self.off(rva)
            while True:
                name = struct.unpack_from("<5I", self.data, o)[field]
                if not name:
                    break
                out.append((self.cstr(name), index == 13))
                o += stride
        return out

    def apisets(self):
        """API_SET_NAMESPACE version 6 in apisetschema.dll's .apiset section: contract -> host dlls."""
        sec = next(s for s in self.sections if s[0] == ".apiset")
        b = self.data[sec[3]:sec[3] + sec[4]]
        version, _, _, count, entries = struct.unpack_from("<5I", b, 0)
        if version != 6:
            raise ValueError(f"apiset schema version {version}")
        out = {}
        for i in range(count):
            _, noff, _, hlen, voff, vcount = struct.unpack_from("<6I", b, entries + 24 * i)
            hosts = []
            for j in range(vcount):
                _, _, _, hoff, hsize = struct.unpack_from("<5I", b, voff + 20 * j)
                hosts.append(b[hoff:hoff + hsize].decode("utf-16-le").lower())
            out[b[noff:noff + hlen].decode("utf-16-le").lower()] = [h for h in hosts if h]
        return out


def probe_programs():
    """(program, direct imports) for every program engine-probes.py's build() links (not its -shared DLLs)."""
    tree = ast.parse(open(PROBES).read())
    build = next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "build")
    progs = []
    for call in (n for n in ast.walk(build) if isinstance(n, ast.Call)):
        f = call.func
        fname = f.id if isinstance(f, ast.Name) else f.attr if isinstance(f, ast.Attribute) else ""
        if fname not in ("cc", "cc_sides", "run"):
            continue
        consts = [n.value for n in ast.walk(call) if isinstance(n, ast.Constant) and isinstance(n.value, str)]
        srcs = [c for c in consts if re.fullmatch(r"[\w.]+\.(c|cpp)", c)]
        if not srcs or "-shared" in consts:
            continue
        name = consts[0] if fname == "cc_sides" else srcs[0].rsplit(".", 1)[0]
        libs = [c[2:] + ".dll" for c in consts if c.startswith("-l") and c[2:] not in STATIC_LIBS]
        direct = ["kernel32.dll"] if "-nostdlib" in consts else CRT
        progs.append((f"{name}@{call.lineno}", sorted(set(direct + libs))))
    return progs


class Engine:
    def __init__(self, lib):
        self.dir = os.path.join(lib, "aarch64-windows")
        self.files = {f.lower(): f for f in os.listdir(self.dir)}
        self.api = Pe(os.path.join(self.dir, self.files["apisetschema.dll"])).apisets()
        self.pe = {}

    def resolve(self, dll):
        dll = dll.lower()
        if dll.startswith(("api-", "ext-")):
            hosts = self.api.get(dll.removesuffix(".dll").rsplit("-", 1)[0], [])
            return [h for h in hosts[-1:] if h in self.files]
        return [dll] if dll in self.files else []

    def load(self, dll):
        if dll not in self.pe:
            self.pe[dll] = Pe(os.path.join(self.dir, self.files[dll]))
        return self.pe[dll]

    def closure(self, roots, delay):
        """(modules, unresolved names) reached from roots through static imports, and delay imports with delay."""
        seen, missing, todo = set(), set(), list(roots)
        while todo:
            name = todo.pop()
            got = self.resolve(name)
            if not got:
                missing.add(name.lower())
            for m in got:
                if m not in seen:
                    seen.add(m)
                    todo += [dll for dll, delayed in self.load(m).imports() if delay or not delayed]
        return seen, missing


def derive(lib):
    """The engine, the probe programs, per-module counts {module: (probes static, probes with delay imports,
    session programs)}, the chosen set and the unresolved import names."""
    eng = Engine(lib)
    progs = probe_programs()
    counts = {}
    missing = set()
    for i, delay in ((0, False), (1, True)):
        for _, direct in progs:
            mods, miss = eng.closure(direct, delay)
            missing |= miss
            for m in mods:
                counts.setdefault(m, [0, 0, 0])[i] += 1
    session = [s for s in SESSION if s in eng.files]
    for s in session:
        mods, miss = eng.closure([s], False)
        missing |= miss
        for m in mods:
            counts.setdefault(m, [0, 0, 0])[2] += 1
    core, miss = eng.closure([m for m in CORE + D3D if m in eng.files], False)
    missing |= miss
    chosen = {m for m, c in counts.items() if 2 * c[0] >= len(progs)} | core
    return eng, len(progs), len(session), counts, chosen, sorted(missing)


def list_text(eng, nprobe, nsession, counts, chosen):
    total = sum(eng.load(m).code_size() for m in chosen)
    lines = [
        "# Carrier modules (OPT-LAUNCH, docs/designs/opt-launch-shared-image.md \"Wiring\"): engine/arm64/carriers.sh",
        "# writes a shared-code carrier only for these lib/wine/aarch64-windows modules; every other module keeps the",
        "# loader's one-copy fill. Generated by scripts/carrier-modules.py <lib/wine> --write from the engine's own",
        f"# probe set ({nprobe} programs scripts/engine-probes.py builds, {nsession} session programs: wineboot and what it",
        "# starts, cmd, start): every module that at least half of the probe programs load through static imports, plus",
        "# the static import closure of the core runtime and of the D3D stack (d3d11, dxgi, d3d12; the d3d-wine-tests",
        "# executor). Never name an app or a game here. One module per line; '#' starts a comment.",
        f"# {len(chosen)} modules, {total / 1e6:.1f} MB of code. Columns: probe programs loading it statically, with delay",
        f"# imports (of {nprobe}), session programs loading it (of {nsession}), code bytes, why it is listed (named in",
        "# scripts/carrier-modules.py's CORE or D3D, loaded by half the probes, or in their static import closure).",
    ]
    for m in sorted(chosen):
        c = counts.get(m, [0, 0, 0])
        why = "named" if m in CORE + D3D else "probes" if 2 * c[0] >= nprobe else "closure"
        lines.append(f"{m:<20} # {c[0]:>3} {c[1]:>3} {c[2]:>2} {eng.load(m).code_size():>9} {why}")
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("lib", help="an engine's lib/wine (read only)")
    ap.add_argument("--table", action="store_true")
    ap.add_argument("--write", nargs="?", const=LIST)
    ap.add_argument("--check", nargs="?", const=LIST)
    a = ap.parse_args()
    eng, nprobe, nsession, counts, chosen, missing = derive(a.lib)
    text = list_text(eng, nprobe, nsession, counts, chosen)
    if a.table:
        print(f"  {'module':<20} static/{nprobe} delay/{nprobe} session/{nsession} code")
        for m in sorted(counts, key=lambda m: ([-c for c in counts[m]], m)):
            c = counts[m]
            print(f"{'*' if m in chosen else ' '} {m:<20} {c[0]:>9} {c[1]:>8} {c[2]:>10} {eng.load(m).code_size():>9}")
        for m in sorted(chosen - counts.keys()):
            print(f"* {m:<20} {0:>9} {0:>8} {0:>10} {eng.load(m).code_size():>9}")
        print(f"unresolved imports: {' '.join(missing) or 'none'}")
    if a.write:
        open(a.write, "w").write(text)
    if a.check and open(a.check).read() != text:
        print(f"{a.check} differs from the derivation (scripts/carrier-modules.py --write)", file=sys.stderr)
        return 1
    if not (a.table or a.write or a.check):
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
