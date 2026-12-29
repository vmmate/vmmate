#!/usr/bin/env -S python3 -I
"""Every name an engine PE module imports from winegstreamer.dll must be exported by vmmate's
winegstreamer.dll forwarder (engine/media/build-forwarders.sh), per architecture.

vmmate engines are built without GStreamer, so Wine's own winegstreamer.dll does not exist and the
controller installs a forwarder of that name in system32 (x86-64) and syswow64 (i686). Once a file of
that name is there, every Wine module that imports from it loads and binds to it, and a name the
forwarder lacks becomes an "unimplemented function" that aborts the process when called. That is how
the first forwarder (sync reader only) broke FFXIV and any VfW user: ir50_32.dll statically imports
winegstreamer_create_video_decoder.

Usage: check-forwarder-imports.py <engine lib/wine dir> <x86_64 forwarder> <i686 forwarder>
Modules in aarch64-windows (ARM64X, also loaded by x86-64 processes) and x86_64-windows are checked
against the x86-64 forwarder, i386-windows against the i686 one. Static and delay-load imports.
Exit 0 when every import is exported, 1 with the missing names, 2 on a usage or parse error."""
import os
import struct
import sys

DLL = "winegstreamer.dll"


class PE:
    def __init__(self, path):
        self.b = open(path, "rb").read()
        b = self.b
        if b[:2] != b"MZ":
            raise ValueError("not MZ")
        pe = struct.unpack_from("<I", b, 0x3C)[0]
        if b[pe:pe + 4] != b"PE\0\0":
            raise ValueError("not PE")
        nsec = struct.unpack_from("<H", b, pe + 6)[0]
        optsz = struct.unpack_from("<H", b, pe + 20)[0]
        opt = pe + 24
        magic = struct.unpack_from("<H", b, opt)[0]
        self.pe32plus = magic == 0x20B
        dd = opt + (112 if self.pe32plus else 96)
        ndd = struct.unpack_from("<I", b, dd - 4)[0]
        self.dirs = [struct.unpack_from("<II", b, dd + 8 * i) for i in range(min(ndd, 16))]
        self.secs = []
        s = opt + optsz
        for i in range(nsec):
            vsz, va, rsz, raw = struct.unpack_from("<IIII", b, s + 40 * i + 8)
            self.secs.append((va, max(vsz, rsz), rsz, raw))

    def off(self, rva):
        for va, sz, rsz, raw in self.secs:
            if va <= rva < va + sz:
                if rva - va >= rsz:  # the zero-filled virtual tail has no file bytes
                    raise ValueError(f"rva {rva:#x} past the raw data of its section")
                return rva - va + raw
        raise ValueError(f"rva {rva:#x} outside sections")

    def cstr(self, rva):
        o = self.off(rva)
        end = next(raw + rsz for va, _, rsz, raw in self.secs if raw <= o < raw + rsz)
        return self.b[o:self.b.index(b"\0", o, end)].decode("latin-1")  # ValueError: no NUL in the section

    def exports(self):
        rva, size = self.dirs[0] if self.dirs else (0, 0)
        if not rva:
            return set()
        o = self.off(rva)
        n_names = struct.unpack_from("<I", self.b, o + 24)[0]
        names_rva = struct.unpack_from("<I", self.b, o + 32)[0]
        return {self.cstr(struct.unpack_from("<I", self.b, self.off(names_rva) + 4 * i)[0]) for i in range(n_names)}

    def _thunks(self, rva):
        names, w = [], 8 if self.pe32plus else 4
        o = self.off(rva)
        while True:
            v = struct.unpack_from("<Q" if w == 8 else "<I", self.b, o)[0]
            if not v:
                return names
            if v >> (w * 8 - 1):
                names.append(f"#ordinal{v & 0xFFFF}")
            else:
                names.append(self.cstr((v & 0x7FFFFFFF) + 2))  # IMAGE_IMPORT_BY_NAME: hint, then name
            o += w

    def imports_from(self, dll):
        got = []
        rva = self.dirs[1][0] if len(self.dirs) > 1 else 0
        if rva:  # IMAGE_IMPORT_DESCRIPTOR: OriginalFirstThunk, TimeDateStamp, ForwarderChain, Name, FirstThunk
            o = self.off(rva)
            while True:
                oft, _, _, name, ft = struct.unpack_from("<IIIII", self.b, o)
                if not name:
                    break
                if self.cstr(name).lower() == dll:
                    got += self._thunks(oft or ft)
                o += 20
        rva = self.dirs[13][0] if len(self.dirs) > 13 else 0
        if rva:  # delay-load descriptor: Attributes, Name, ModuleHandle, IAT, INT, ...
            o = self.off(rva)
            while True:
                attrs, name, _, _, intr = struct.unpack_from("<IIIII", self.b, o)
                if not name:
                    break
                if not attrs & 1:  # old VA-based descriptor: refuse rather than misread
                    raise ValueError("delay-load descriptor without the RVA attribute")
                if self.cstr(name).lower() == dll:
                    got += self._thunks(intr)
                o += 32
        return got


def main(argv):
    if len(argv) != 4:
        print(__doc__.split("\n\n")[-1].split("\n")[0], file=sys.stderr)
        return 2
    lib, fw64, fw32 = argv[1:]
    try:
        want = {"x86_64": PE(fw64).exports(), "i686": PE(fw32).exports()}
    except (OSError, ValueError, struct.error, IndexError) as e:
        print(f"forwarder not parsed: {e}", file=sys.stderr)
        return 2
    bad, seen, unparsed = [], 0, []
    for sub, arch in (("aarch64-windows", "x86_64"), ("x86_64-windows", "x86_64"), ("i386-windows", "i686")):
        d = os.path.join(lib, sub)
        if not os.path.isdir(d):
            continue
        for f in sorted(os.listdir(d)):
            if not f.lower().endswith((".dll", ".exe", ".drv", ".ax", ".acm", ".ocx", ".sys", ".cpl", ".tlb")):
                continue
            try:
                names = PE(os.path.join(d, f)).imports_from(DLL)
            except (OSError, ValueError, struct.error, IndexError) as e:
                # a module that cannot be read could be the one importing a missing name: fail
                print(f"{sub}/{f}: not parsed ({e})", file=sys.stderr)
                unparsed.append(f"{sub}/{f}")
                continue
            if not names:
                continue
            seen += 1
            miss = sorted(set(names) - want[arch])
            print(f"{sub}/{f}: imports {sorted(set(names))} from {DLL}" + (f"; MISSING in the {arch} forwarder: {miss}" if miss else ""))
            if miss:
                bad.append((sub, f, miss))
    if unparsed:
        print(f"FAIL: {len(unparsed)} module(s) could not be parsed", file=sys.stderr)
        return 2
    if not seen:
        print(f"no module of {lib} imports from {DLL}?", file=sys.stderr)
        return 2
    if bad:
        print(f"FAIL: {len(bad)} module(s) import names the forwarder does not export", file=sys.stderr)
        return 1
    print(f"ok: {seen} importing modules, every name exported (x86_64 {sorted(want['x86_64'])}, i686 {sorted(want['i686'])})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
