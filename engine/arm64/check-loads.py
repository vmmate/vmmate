#!/usr/bin/env python3
"""Whole-engine Mach-O load-path and minos auditor for Wine.app."""

import os
import re
import struct
import sys
import tempfile

FLOOR_FILE = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "macos-floor.sh")
THIN_MAGICS = {
    b"\xfe\xed\xfa\xce": (">", False),
    b"\xce\xfa\xed\xfe": ("<", False),
    b"\xfe\xed\xfa\xcf": (">", True),
    b"\xcf\xfa\xed\xfe": ("<", True),
}
FAT_MAGICS = {
    b"\xca\xfe\xba\xbe": (">", False),
    b"\xbe\xba\xfe\xca": ("<", False),
    b"\xca\xfe\xba\xbf": (">", True),
    b"\xbf\xba\xfe\xca": ("<", True),
}
MH_EXECUTE, MH_DYLIB, PLATFORM_MACOS = 2, 6, 1
CPU_ARCH_ABI64, CPU_TYPE_ARM64, CPU_SUBTYPE_LIB64 = 0x01000000, 0x0100000C, 0x80000000
LC_ID_DYLIB, LC_LOAD_DYLINKER, LC_ID_DYLINKER = 0x0D, 0x0E, 0x0F
LC_RPATH, LC_VERSION_MIN_MACOSX, LC_DYLD_ENVIRONMENT, LC_BUILD_VERSION = 0x1C, 0x24, 0x27, 0x32
LC_NON_MACOS_MIN = frozenset((0x25, 0x2F, 0x30))
STR_CMDS = {
    LC_RPATH: (12, "LC_RPATH"),
    LC_LOAD_DYLINKER: (12, "LC_LOAD_DYLINKER"),
    LC_ID_DYLINKER: (12, "LC_ID_DYLINKER"),
    LC_ID_DYLIB: (24, "LC_ID_DYLIB"),
    0x0C: (24, "LC_LOAD_DYLIB"),
    0x18: (24, "LC_LOAD_WEAK_DYLIB"),
    0x1F: (24, "LC_REEXPORT_DYLIB"),
    0x20: (24, "LC_LAZY_LOAD_DYLIB"),
    0x23: (24, "LC_LOAD_UPWARD_DYLIB"),
}


def read_floor(path=FLOOR_FILE):
    with open(path, "r", encoding="utf-8") as fh:
        m = re.search(r'^MACOS_FLOOR=["\']?(\d+\.\d+(?:\.\d+)?)["\']?\s*(?:#.*)?$', fh.read(), re.M)
    if not m:
        raise ValueError(f"MACOS_FLOOR not found in {path}")
    p = [int(x) for x in m.group(1).split(".")]
    return (p[0], p[1], p[2] if len(p) > 2 else 0)


def fmt_ver(v):
    return f"{v[0]}.{v[1]}" + (f".{v[2]}" if v[2] else "")


def is_under(path, root):
    return path == root or path.startswith(root.rstrip(os.sep) + os.sep)


def is_sys_path(path):
    return (
        path.startswith(("/usr/lib/", "/System/Library/"))
        and not path.endswith("/")
        and "//" not in path
        and all(s not in ("", ".", "..") for s in path.split("/")[1:])
    )


def rpath_subpath(path):
    if not path.startswith("@rpath/") or path.endswith("/") or "//" in path:
        return None
    sub = path[7:]
    return sub if sub and all(s not in ("", ".", "..") for s in sub.split("/")) else None


def resolve_in_tree(base_dir, rel, root):
    cur = base_dir
    if not is_under(cur, root):
        return None
    for seg in rel.split("/"):
        if not seg or seg == ".":
            continue
        if seg == "..":
            if cur == root:
                return None
            cur = os.path.dirname(cur)
        else:
            cur = os.path.join(cur, seg)
        if os.path.islink(cur):
            if not os.path.exists(cur):
                return None
            cur = os.path.realpath(cur)
            if not is_under(cur, root):
                return None
    real = os.path.realpath(cur)
    return real if is_under(real, root) else None


def resolve_at(path, fdir, ebases, root, allow_dir):
    if path.startswith("@loader_path"):
        rest, bases = path[12:], (fdir,)
    elif path.startswith("@executable_path"):
        rest, bases = path[16:], ebases
    else:
        return None
    if not bases or "//" in rest or (rest and not rest.startswith("/")):
        return None
    if not allow_dir and (not rest or rest == "/" or rest.endswith("/") or rest.split("/")[-1] in ("", ".", "..")):
        return None
    out = [resolve_in_tree(b, rest.strip("/"), root) for b in bases]
    return None if any(x is None for x in out) else out


def read_lc_str(body, endian, min_off):
    if len(body) < min_off:
        return None
    (off,) = struct.unpack_from(endian + "I", body, 8)
    nul = body.find(b"\x00", off) if min_off <= off < len(body) else -1
    if nul <= off:
        return None
    try:
        return body[off:nul].decode("utf-8")
    except UnicodeDecodeError:
        return None


def arch_key(cputype, cpusubtype, is64, endian):
    sub = cpusubtype if cputype == CPU_TYPE_ARM64 else (cpusubtype & ~CPU_SUBTYPE_LIB64)
    return (cputype, sub, is64, endian)


def is_compat_dylib(path, arch, by_real):
    return any(sl[1] == MH_DYLIB and sl[4] == arch for sl in by_real.get(path, ()))


def parse_thin(data, endian, is64, label, floor, errors):
    hdr_size, align = (32, 8) if is64 else (28, 4)
    if len(data) < hdr_size:
        errors.append(f"{label}: truncated Mach-O header")
        return None
    _, cputype, cpusubtype, ftype, ncmds, sizeofcmds, _ = struct.unpack_from(endian + "IIIIIII", data, 0)
    if bool(cputype & CPU_ARCH_ABI64) != is64:
        errors.append(f"{label}: cputype {cputype:#x} mismatches {'64' if is64 else '32'}-bit header")
        return None
    cmds_end = hdr_size + sizeofcmds
    if cmds_end > len(data):
        errors.append(f"{label}: truncated load commands")
        return None
    pos, rpaths, ids, dylinkers, loads, minos = hdr_size, [], [], [], [], []
    for _ in range(ncmds):
        if pos + 8 > cmds_end:
            errors.append(f"{label}: truncated load command")
            return None
        cmd, cmdsize = struct.unpack_from(endian + "II", data, pos)
        if cmdsize < 8 or cmdsize % align != 0 or pos + cmdsize > cmds_end:
            errors.append(f"{label}: malformed load command 0x{cmd:x} (size {cmdsize})")
            return None
        body, pos, base = data[pos : pos + cmdsize], pos + cmdsize, cmd & 0x7FFFFFFF
        if base == LC_DYLD_ENVIRONMENT:
            errors.append(f"{label}: forbidden LC_DYLD_ENVIRONMENT")
        elif base in (0x6, 0x7, 0x9, 0x10, 0x17, 0x35):
            errors.append(f"{label}: unsupported path-bearing load command 0x{cmd:x}")
        elif base == LC_BUILD_VERSION:
            if cmdsize < 24:
                errors.append(f"{label}: truncated LC_BUILD_VERSION")
                return None
            plat, ver, _, ntools = struct.unpack_from(endian + "IIII", body, 8)
            if 24 + ntools * 8 > cmdsize:
                errors.append(f"{label}: truncated LC_BUILD_VERSION tools")
                return None
            if plat != PLATFORM_MACOS:
                errors.append(f"{label}: non-macOS platform {plat}")
            else:
                minos.append((ver >> 16, (ver >> 8) & 0xFF, ver & 0xFF))
        elif base == LC_VERSION_MIN_MACOSX:
            if cmdsize < 16:
                errors.append(f"{label}: truncated LC_VERSION_MIN_MACOSX")
                return None
            (ver,) = struct.unpack_from(endian + "I", body, 8)
            minos.append((ver >> 16, (ver >> 8) & 0xFF, ver & 0xFF))
        elif base in LC_NON_MACOS_MIN:
            errors.append(f"{label}: non-macOS version_min 0x{cmd:x}")
        elif base in STR_CMDS:
            min_off, cname = STR_CMDS[base]
            s = read_lc_str(body, endian, min_off)
            if s is None:
                errors.append(f"{label}: malformed {cname}")
            elif base == LC_RPATH:
                rpaths.append(s)
            elif base in (LC_LOAD_DYLINKER, LC_ID_DYLINKER):
                dylinkers.append(s)
            elif base == LC_ID_DYLIB:
                ids.append(s)
            else:
                loads.append((cname, s))
    if pos != cmds_end:
        errors.append(f"{label}: load command count/size mismatch")
    if not minos:
        errors.append(f"{label}: missing macOS minos")
    errors.extend(
        f"{label}: macOS minos {fmt_ver(mv)} > floor {fmt_ver(floor)}"
        for mv in minos
        if mv == (0, 0, 0) or mv > floor
    )
    return (label, ftype, cputype, cpusubtype, arch_key(cputype, cpusubtype, is64, endian), rpaths, ids, dylinkers, loads)


def parse_macho(data, label, floor, errors):
    magic = data[:4]
    if magic in THIN_MAGICS:
        s = parse_thin(data, *THIN_MAGICS[magic], label, floor, errors)
        return [s] if s else []
    if magic not in FAT_MAGICS:
        return []
    endian, fat64 = FAT_MAGICS[magic]
    if len(data) < 8:
        errors.append(f"{label}: truncated FAT header")
        return []
    (nfat,) = struct.unpack_from(endian + "I", data, 4)
    esize = 32 if fat64 else 20
    hdr_end = 8 + nfat * esize
    if nfat == 0 or hdr_end > len(data):
        errors.append(f"{label}: malformed/truncated FAT header (nfat={nfat})")
        return []
    slices, seen_arches = [], set()
    for i in range(nfat):
        fields = struct.unpack_from(endian + ("IIQQII" if fat64 else "IIIII"), data, 8 + i * esize)
        fat_ct, fat_cs, offset, size, falign = fields[:5]
        slabel = f"{label}[slice {i}]"
        if offset < hdr_end or size == 0 or offset + size > len(data) or falign >= 32 or (offset & ((1 << falign) - 1)):
            errors.append(f"{slabel}: malformed/truncated FAT slice")
            continue
        sdata = data[offset : offset + size]
        if sdata[:4] not in THIN_MAGICS:
            errors.append(f"{slabel}: non-Mach-O slice magic {sdata[:4].hex()}")
            continue
        s = parse_thin(sdata, *THIN_MAGICS[sdata[:4]], slabel, floor, errors)
        if not s:
            continue
        if (fat_ct, fat_cs) != (s[2], s[3]):
            errors.append(f"{slabel}: FAT arch ({fat_ct:#x},{fat_cs:#x}) != slice ({s[2]:#x},{s[3]:#x})")
            continue
        if s[4] in seen_arches:
            errors.append(f"{slabel}: duplicate FAT architecture")
        seen_arches.add(s[4])
        slices.append(s)
    return slices


def check_engine(engine_dir, floor):
    if os.path.islink(engine_dir) or not os.path.isdir(engine_dir):
        return [f"engine directory not found: {engine_dir}"], 0, 0
    root, errors, parsed, by_real, exec_dirs, macho_files = os.path.realpath(engine_dir), [], [], {}, {}, 0
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False, onerror=lambda e: errors.append(str(e))):
        dirnames.sort()
        for is_dir, names in ((True, dirnames), (False, sorted(filenames))):
            for name in names:
                full = os.path.join(dirpath, name)
                rel = os.path.relpath(full, root)
                if os.path.islink(full):
                    if not os.path.exists(full):
                        errors.append(f"{rel}: broken symlink")
                    elif not is_under(os.path.realpath(full), root):
                        errors.append(f"{rel}: escaping symlink")
                    continue
                if is_dir:
                    continue
                if not os.path.isfile(full):
                    errors.append(f"{rel}: not a regular file")
                    continue
                try:
                    with open(full, "rb") as fh:
                        head = fh.read(4)
                        if head not in THIN_MAGICS and head not in FAT_MAGICS:
                            continue
                        data = head + fh.read()
                except OSError as exc:
                    errors.append(f"{rel}: {exc}")
                    continue
                macho_files += 1
                real = os.path.realpath(full)
                fdir = os.path.dirname(real)
                slices = parse_macho(data, rel, floor, errors)
                if slices:
                    by_real[real] = slices
                for sl in slices:
                    parsed.append((fdir, sl))
                    if sl[1] == MH_EXECUTE:
                        exec_dirs.setdefault(sl[4], set()).add(fdir)
    if macho_files == 0 and not errors:
        errors.append("no Mach-O files found")
    for fdir, (label, ftype, _, _, arch, rpaths, ids, dylinkers, loads) in parsed:
        ebases = [fdir] if ftype == MH_EXECUTE else sorted(exec_dirs.get(arch, ()))
        uses_exec = any(rp.startswith("@executable_path") for rp in rpaths)
        rpath_contexts = [[] for _ in ebases] if uses_exec and ebases else [[]]
        for rp in rpaths:
            res = resolve_at(rp, fdir, ebases, root, True)
            if res is None:
                errors.append(f"{label}: unsafe LC_RPATH {rp!r}")
                continue
            for i, dirs in enumerate(rpath_contexts):
                dirs.append(res[i] if len(res) > 1 else res[0])
        errors.extend(f"{label}: disallowed dylinker {dl!r}" for dl in dylinkers if dl != "/usr/lib/dyld")
        for idp in ids:
            ok = (
                (rpath_subpath(idp) is not None)
                if idp.startswith("@rpath")
                else (resolve_at(idp, fdir, ebases, root, False) is not None)
            )
            if not ok:
                errors.append(f"{label}: unsafe LC_ID_DYLIB {idp!r}")
        for kind, lp in loads:
            if is_sys_path(lp):
                continue
            if lp.startswith(("@loader_path", "@executable_path")):
                res = resolve_at(lp, fdir, ebases, root, False)
                if res is None or not all(is_compat_dylib(p, arch, by_real) for p in res):
                    errors.append(f"{label}: bad/missing {kind} {lp!r}")
            elif lp.startswith("@rpath"):
                sub = rpath_subpath(lp)
                if sub is None:
                    errors.append(f"{label}: unsafe {kind} {lp!r}")
                    continue
                for ctx_dirs in rpath_contexts:
                    matched = False
                    for rdir in ctx_dirs:
                        cand = resolve_in_tree(rdir, sub, root)
                        if cand is None:
                            errors.append(f"{label}: escaping {kind} {lp!r}")
                            break
                        if is_compat_dylib(cand, arch, by_real):
                            matched = True
                            break
                        elif os.path.exists(cand):
                            errors.append(f"{label}: incompatible {kind} target {cand!r}")
                            break
                    if not matched:
                        errors.append(f"{label}: unresolved {kind} {lp!r}")
                        break
            else:
                errors.append(f"{label}: disallowed {kind} {lp!r}")
    return errors, macho_files, len(parsed)


def run_selftest(floor):
    def pad(b, a):
        return b + b"\x00" * ((a - len(b) % a) % a)

    def lc_str(c, s, e="<", a=8):
        body = pad(b"\0" * 12 + s.encode() + b"\0", a)
        return struct.pack(e + "III", c, len(body), 12) + body[12:]

    def lc_lib(c, s, e="<", a=8):
        body = pad(b"\0" * 24 + s.encode() + b"\0", a)
        return struct.pack(e + "III", c, len(body), 24) + body[12:]

    def lc_bv(v, p=1, e="<"):
        return struct.pack(e + "IIIIII", LC_BUILD_VERSION, 24, p, (v[0] << 16) | (v[1] << 8) | v[2], 0, 0)

    def macho(cs, ft=MH_DYLIB, e="<", b64=True, ct=None, csb=0):
        if ct is None:
            ct = CPU_TYPE_ARM64 if b64 else 0x12
        return (
            struct.pack(e + "IIIIIIII", 0xFEEDFACF, ct, csb, ft, len(cs), sum(map(len, cs)), 0, 0)
            if b64
            else struct.pack(e + "IIIIIII", 0xFEEDFACE, ct, csb, ft, len(cs), sum(map(len, cs)), 0)
        ) + b"".join(cs)

    def fat(sls, f64=False, e=">", arches=None):
        off, out = (
            8 + len(sls) * (32 if f64 else 20),
            [struct.pack(e + "II", 0xCAFEBABF if f64 else 0xCAFEBABE, len(sls))],
        )
        for i, s in enumerate(sls):
            if arches is not None:
                ct, csb = arches[i]
            else:
                se = THIN_MAGICS[s[:4]][0]
                _, ct, csb = struct.unpack_from(se + "III", s, 0)
            out.append(
                struct.pack(
                    e + ("IIQQII" if f64 else "IIIII"),
                    *((ct, csb, off, len(s), 0, 0) if f64 else (ct, csb, off, len(s), 0)),
                )
            )
            off += len(s)
        return b"".join(out + list(sls))

    def wr(p, b):
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as fh:
            fh.write(b)

    def mk_tree(base):
        minv = min(floor, (14, 0, 0))[0] << 16
        wr(
            os.path.join(base, "bin/wine"),
            fat(
                [
                    macho(
                        [
                            lc_bv(floor),
                            lc_str(LC_LOAD_DYLINKER, "/usr/lib/dyld"),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/../lib"),
                            lc_lib(0x0C, "/usr/lib/libSystem.B.dylib"),
                            lc_lib(0x0C, "@rpath/liba.dylib"),
                        ],
                        ft=MH_EXECUTE,
                    ),
                    macho(
                        [
                            lc_bv(floor, e=">"),
                            lc_str(LC_LOAD_DYLINKER, "/usr/lib/dyld", e=">", a=4),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/../lib", e=">", a=4),
                            lc_lib(0x0C, "/usr/lib/libSystem.B.dylib", e=">", a=4),
                            lc_lib(0x0C, "@rpath/liba.dylib", e=">", a=4),
                        ],
                        ft=MH_EXECUTE,
                        e=">",
                        b64=False,
                    ),
                ]
            ),
        )
        wr(
            os.path.join(base, "lib/liba.dylib"),
            fat(
                [
                    macho(
                        [
                            struct.pack("<IIII", LC_VERSION_MIN_MACOSX, 16, minv, 0),
                            lc_lib(LC_ID_DYLIB, "@rpath/liba.dylib"),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/"),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/.."),
                            lc_lib(0x0C, "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation"),
                        ]
                    ),
                    macho(
                        [
                            struct.pack(">IIII", LC_VERSION_MIN_MACOSX, 16, minv, 0),
                            lc_lib(LC_ID_DYLIB, "@rpath/liba.dylib", e=">", a=4),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/", e=">", a=4),
                            lc_str(LC_RPATH | 0x80000000, "@loader_path/..", e=">", a=4),
                            lc_lib(
                                0x0C,
                                "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
                                e=">",
                                a=4,
                            ),
                        ],
                        e=">",
                        b64=False,
                    ),
                ]
            ),
        )
        wr(
            os.path.join(base, "lib/sub/mod.dat"),
            macho(
                [
                    lc_bv(floor, e=">"),
                    lc_lib(LC_ID_DYLIB, "@rpath/virtual_id.so", e=">", a=4),
                    lc_lib(0x0C, "@loader_path/../liba.dylib", e=">", a=4),
                    lc_lib(0x80000018, "@executable_path/../lib/liba.dylib", e=">", a=4),
                ],
                e=">",
                b64=False,
            ),
        )
        os.symlink("liba.dylib", os.path.join(base, "lib/liba-link.dylib"))

    with tempfile.TemporaryDirectory() as tmp:
        good = os.path.join(tmp, "ok")
        mk_tree(good)
        errs, nf, _ = check_engine(good, floor)
        assert not errs and nf == 3, f"expected clean tree, got {errs}"
        standalone = os.path.join(tmp, "ok_standalone")
        wr(os.path.join(standalone, "lib/dep.dylib"), macho([lc_bv(floor)]))
        os.symlink("dep.dylib", os.path.join(standalone, "lib/dep-link.dylib"))
        wr(
            os.path.join(standalone, "lib/mod.dylib"),
            macho([lc_bv(floor), lc_str(LC_RPATH | 0x80000000, "@loader_path/"), lc_lib(0x0C, "@rpath/dep-link.dylib")]),
        )
        errs, _, _ = check_engine(standalone, floor)
        assert not errs, f"expected clean standalone tree, got {errs}"
        cases = [
            (
                "unrelated_rpath",
                1,
                lambda d: wr(
                    os.path.join(d, "bin/standalone"),
                    macho([lc_bv(floor), lc_lib(0x0C, "@rpath/liba.dylib")], ft=MH_EXECUTE),
                ),
            ),
            (
                "mod_unrelated_exec_rpath",
                1,
                lambda d: (
                    wr(os.path.join(d, "extra/dep.dylib"), macho([lc_bv(floor)])),
                    wr(
                        os.path.join(d, "bin/only_exec"),
                        macho([lc_bv(floor), lc_str(LC_RPATH | 0x80000000, "@loader_path/../extra")], ft=MH_EXECUTE),
                    ),
                    wr(os.path.join(d, "other/mod.dylib"), macho([lc_bv(floor), lc_lib(0x0C, "@rpath/dep.dylib")])),
                ),
            ),
            (
                "exec_path_partial",
                1,
                lambda d: (
                    wr(os.path.join(d, "tools/deep/helper"), macho([lc_bv(floor)], ft=MH_EXECUTE)),
                    wr(
                        os.path.join(d, "lib/sub/ep.dylib"),
                        macho([lc_bv(floor), lc_lib(0x0C, "@executable_path/../lib/liba.dylib")]),
                    ),
                ),
            ),
            (
                "exec_rpath_pool",
                1,
                lambda d: (
                    wr(os.path.join(d, "tools/deep/helper"), macho([lc_bv(floor)], ft=MH_EXECUTE)),
                    wr(
                        os.path.join(d, "lib/sub/eprp.dylib"),
                        macho(
                            [
                                lc_bv(floor),
                                lc_str(LC_RPATH | 0x80000000, "@executable_path/../lib"),
                                lc_lib(0x0C, "@rpath/liba.dylib"),
                            ]
                        ),
                    ),
                ),
            ),
            (
                "exec_path_unknown",
                1,
                lambda d: (
                    wr(os.path.join(d, "lib/x86.dylib"), macho([lc_bv(floor)], ct=0x01000007, csb=3)),
                    wr(
                        os.path.join(d, "lib/x86_use.dylib"),
                        macho([lc_bv(floor), lc_lib(0x0C, "@executable_path/../lib/x86.dylib")], ct=0x01000007, csb=3),
                    ),
                ),
            ),
            (
                "text_and_exec_target",
                3,
                lambda d: (
                    wr(os.path.join(d, "lib/fake.dylib"), b"placeholder text\n"),
                    wr(
                        os.path.join(d, "lib/use_bad.dylib"),
                        macho(
                            [
                                lc_bv(floor),
                                lc_str(LC_RPATH | 0x80000000, "@loader_path/"),
                                lc_lib(0x0C, "@loader_path/fake.dylib"),
                                lc_lib(0x0C, "@rpath/fake.dylib"),
                                lc_lib(0x0C, "@loader_path/../bin/wine"),
                            ]
                        ),
                    ),
                ),
            ),
            (
                "cross_arch_target",
                3,
                lambda d: (
                    wr(os.path.join(d, "lib/x86.dylib"), macho([lc_bv(floor)], ct=0x01000007, csb=3)),
                    wr(os.path.join(d, "lib/arm64e.dylib"), macho([lc_bv(floor)], csb=0x80000002)),
                    wr(os.path.join(d, "lib/ppc.dylib"), macho([lc_bv(floor, e=">")], e=">", b64=False)),
                    wr(
                        os.path.join(d, "lib/cross.dylib"),
                        macho(
                            [
                                lc_bv(floor),
                                lc_str(LC_RPATH | 0x80000000, "@loader_path/"),
                                lc_lib(0x0C, "@loader_path/x86.dylib"),
                                lc_lib(0x0C, "@rpath/arm64e.dylib"),
                                lc_lib(0x0C, "@loader_path/ppc.dylib"),
                            ]
                        ),
                    ),
                ),
            ),
            (
                "fat_mismatch",
                3,
                lambda d: (
                    wr(
                        os.path.join(d, "lib/fat_ct.dylib"),
                        fat([macho([lc_bv(floor)], ct=0x01000007, csb=3)], arches=[(CPU_TYPE_ARM64, 0)]),
                    ),
                    wr(
                        os.path.join(d, "lib/fat_cs.dylib"),
                        fat([macho([lc_bv(floor)])], f64=True, arches=[(CPU_TYPE_ARM64, 0x80000002)]),
                    ),
                    wr(
                        os.path.join(d, "lib/use_fat_bad.dylib"),
                        macho([lc_bv(floor), lc_lib(0x0C, "@loader_path/fat_ct.dylib")]),
                    ),
                ),
            ),
            (
                "bad_id",
                1,
                lambda d: wr(
                    os.path.join(d, "winedmo.so.wine"),
                    macho([lc_bv(floor), lc_lib(LC_ID_DYLIB, "/Users/build/target/lib.dylib")]),
                ),
            ),
            (
                "bad_rpath",
                1,
                lambda d: wr(
                    os.path.join(d, "helper"), macho([lc_bv(floor), lc_str(0x8000001C, "/usr/local/lib")])
                ),
            ),
            ("bad_platform", 1, lambda d: wr(os.path.join(d, "ios"), macho([lc_bv(floor, p=2)]))),
            (
                "bad_path",
                5,
                lambda d: wr(
                    os.path.join(d, "lib/bad.dylib"),
                    macho(
                        [
                            lc_bv(floor),
                            lc_lib(0x0C, "/opt/homebrew/lib/x.dylib"),
                            lc_lib(0x0C, "/usr/lib/../x"),
                            lc_lib(0x8000001F, "@loader_path/missing.dylib"),
                            lc_lib(0x0C, "@rpath/absent.dylib"),
                            lc_str(LC_DYLD_ENVIRONMENT, "X=1"),
                        ]
                    ),
                ),
            ),
            (
                "bad_minos",
                2,
                lambda d: (
                    wr(os.path.join(d, "lib/hi.dylib"), macho([lc_bv((floor[0], floor[1] + 1, 0))])),
                    wr(os.path.join(d, "lib/no.dylib"), macho([])),
                ),
            ),
            (
                "fat_duplicate",
                1,
                lambda d: wr(os.path.join(d, "lib/duplicate"), fat([macho([lc_bv(floor)])] * 2)),
            ),
            (
                "fat_slice1",
                1,
                lambda d: wr(
                    os.path.join(d, "lib/u.bin"),
                    fat([macho([lc_bv(floor)], ct=0x01000007), macho([lc_bv(floor), lc_lib(0x0C, "/opt/homebrew/lib/z.dylib")])]),
                ),
            ),
            (
                "fat64_slice1",
                1,
                lambda d: wr(
                    os.path.join(d, "lib/u64.bin"),
                    fat([macho([lc_bv(floor)], ct=0x01000007), macho([lc_bv((floor[0] + 1, 0, 0))])], f64=True),
                ),
            ),
            ("truncated", 1, lambda d: wr(os.path.join(d, "lib/trunc.bin"), b"\xcf\xfa\xed\xfe\x00\x00")),
            ("sym_broken", 1, lambda d: os.symlink("nope", os.path.join(d, "lib/dangling"))),
            ("sym_escape", 1, lambda d: os.symlink(tmp, os.path.join(d, "lib/escape"))),
        ]
        for name, want, mutate in cases:
            d = os.path.join(tmp, name)
            mk_tree(d)
            mutate(d)
            errs, _, _ = check_engine(d, floor)
            assert len(errs) >= want, f"selftest {name}: got {errs}"
            if name in ("fat_slice1", "fat64_slice1"):
                assert any("slice 1" in e for e in errs), f"{name} missed slice 1: {errs}"
    print(f"check-loads.py selftest: OK (floor {fmt_ver(floor)})")


def main(argv):
    if len(argv) != 2 or argv[1] in ("-h", "--help"):
        sys.stderr.write("usage: check-loads.py <Wine.app> | --selftest\n")
        return 2
    floor = read_floor()
    if argv[1] == "--selftest":
        run_selftest(floor)
        return 0
    errors, macho_files, slices = check_engine(argv[1], floor)
    if errors:
        sys.stderr.writelines(f"BAD: {e}\n" for e in errors)
        sys.stderr.write(
            f"check-loads.py: FAILED ({len(errors)} error(s) in {macho_files} Mach-O files, {slices} slices)\n"
        )
        return 1
    print(f"check-loads.py: OK ({macho_files} Mach-O files, {slices} slices; floor {fmt_ver(floor)})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
