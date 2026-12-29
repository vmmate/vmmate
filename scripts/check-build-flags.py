#!/usr/bin/env python3 -I
"""Build-flag guards for what we ship: fat LTO on every shipped library, LSE atomics on the arm64
Windows faces.

  scripts/check-build-flags.py                       the static rules (manifests, profile, .cargo/config.toml)
  scripts/check-build-flags.py --binaries [--allow N] DIR_OR_FILE...
                                                     the arm64 code of the PE images there (directories: their
                                                     *.dll and *.exe) holds at most N load-exclusive
                                                     instructions per image (default 128 per DLL, 192 per EXE)
                                                     and no LDAPR/LDAPUR, with 64K/16K section/file alignment;
                                                     each path holds at least one current image, and an image
                                                     older than its crate's rlib beside it fails (stale)
  scripts/check-build-flags.py --fresh LIB...        none of these libraries (missing ones skipped, one must
                                                     exist) is older than its crate's rlib beside it: the trace
                                                     of `cargo build -p` on an rlib-only crate (xtajit,
                                                     ndll-wine, capture), which leaves the old library in place
  scripts/check-build-flags.py --cargo-log LOG...    every optimised final artifact (cdylib, staticlib, dylib, bin;
                                                     build scripts excepted) a `cargo -v` log compiles got
                                                     -C lto=fat; fails when the log compiles none (fresh units
                                                     print no command line)
  scripts/check-build-flags.py --no-pgo-dumper LIB... none of these libraries carries the instrumented-build PGO
                                                     dump thread (crates/vmmate-xtajit/src/pgodump.rs, only under
                                                     --cfg vmmate_pgo_gen): its thread name or its export
                                                     vmm_ndll_pgo_dump in a use or off build means a gen build's
                                                     code was shipped
  scripts/check-build-flags.py --self-test

Static rules:
  1. [profile.release] lto = "fat" in the root Cargo.toml.
  2. A crate whose [lib] crate-type names cdylib, staticlib or dylib names nothing else. Cargo runs no LTO
     for a target that also builds an rlib (vmmate-xtajit's ["cdylib", "rlib"] got no
     -C lto at all); such a crate keeps crate-type = ["rlib"] and is built with `cargo rustc --crate-type`.
  3. The rustflags cargo applies to arm64ec-pc-windows-msvc and aarch64-pc-windows-gnullvm (the triple's
     own table and every [target.'cfg(...)'] table that matches it, as cargo joins them) enable lse, name
     no feature outside M1_FEATURES (pinned: the set rustc 1.99 enables for aarch64-apple-darwin, whose
     default CPU is apple-m1) minus HELD_OUT (rcpc, rcpc2: no LDAPR for v1) and set no target-cpu;
     rustc accepts them for that target and does not imply a held-out feature.
  4. A [profile.release.package.*] table that sets debug also sets strip (else cargo drops -C strip).

Binary rule: with LSE, our own code has no load-exclusive loop left. What remains comes from code we do
not compile: std's precompiled rlibs (panic, Once, RwLock, thread spawn) and the mingw-w64/LLVM runtime
objects. On 11 Nov 2026 that was 27-93 per DLL (vmmate_dsound, _gdi32, _msvcrt, _ucrtbase, vmmate_d3d,
vmmate_capture on ARM64EC and aarch64) and 102-132 per EXE (vmmate-helper, -svchost, -desktop on
aarch64); without LSE the same images had 415-7968 and 275-399. The allowances are 128 per DLL and 192 per
EXE. Instructions are decoded in Python (no llvm-objdump needed): an ARM64EC or ARM64X image's CHPE code
map gives its arm64 ranges (its x64 ranges are skipped), an ARM64 image's executable sections are scanned.
"""
import glob
import os
import re
import struct
import subprocess
import sys
import tempfile
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARM64_WINDOWS = ("arm64ec-pc-windows-msvc", "aarch64-pc-windows-gnullvm")
REQUIRED = ("lse",)
# The M1 feature set, pinned: what rustc 1.99 enables for aarch64-apple-darwin (default CPU apple-m1), so a
# later rustc that moves the darwin default does not move the Windows faces.
M1_FEATURES = frozenset((
    "aes crc dit dotprod dpb dpb2 fcma fhm flagm fp16 frintts jsconv lor lse neon paca pacg pan pmuv3 ras rcpc "
    "rcpc2 rdm sb sha2 sha3 ssbs vh").split())
# Held out for v1: RCpc turns Acquire loads into LDAPR, which no longer orders a release store
# before an acquire load of another variable (Dekker-style code that LDAR kept ordered). Only LSE changes for
# v1; LDAPR is a separate later switch with its own A/B. --binaries fails on any LDAPR/LDAPUR.
HELD_OUT = frozenset(("rcpc", "rcpc2"))
NOT_CPU = {"crt-static"}  # a target feature that selects the C runtime, not a CPU feature
LIB_TYPES = {"cdylib", "staticlib", "dylib"}
FILE_ALIGN = 0x4000  # the host page: ntdll mmaps a section only when its RVA and file offset are both multiples
ALLOW_DLL, ALLOW_EXE = 128, 192  # an executable carries more of std (start-up, args, stdio): 102-132 seen
ARM64_MACHINES = {0xAA64: "ARM64", 0xA641: "ARM64EC", 0xA64E: "ARM64X"}
AMD64 = 0x8664  # an ARM64EC image's COFF machine; its CHPE metadata says which ranges are arm64 code


def load_toml(path):
    with open(path, "rb") as f:
        return tomllib.load(f)


def profile_rule(cargo_toml):
    release = load_toml(cargo_toml).get("profile", {}).get("release", {})
    bad = [] if release.get("lto") == "fat" else [f"{cargo_toml}: [profile.release] lto is {release.get('lto')!r}, not \"fat\""]
    for name, over in release.get("package", {}).items():
        if "debug" in over and "strip" in release and "strip" not in over:
            bad.append(f"{cargo_toml}: [profile.release.package.{name}] sets debug without strip: cargo then drops "
                       f"the release profile's -C strip for that crate, so its shipped files keep their symbols")
    return bad


def crate_type_rule(manifests):
    bad = []
    for toml in manifests:
        types = load_toml(toml).get("lib", {}).get("crate-type", [])
        if LIB_TYPES & set(types) and len(types) > 1:
            bad.append(f"{toml}: crate-type = {types}: cargo runs no LTO for a target with several crate types; "
                       f"keep [\"rlib\"] and build the library with `cargo rustc --crate-type`")
    return bad


def parse_cfg(text):
    """A cfg(...) key -> a tree: ("any"|"all"|"not", [..]), ("kv", key, value) or ("name", key)."""
    toks = re.findall(r'"[^"]*"|[A-Za-z_][A-Za-z0-9_]*|[(),=]', text)
    if not (toks[:2] == ["cfg", "("] and toks[-1] == ")"):
        raise ValueError(f"not a cfg() key: {text}")
    toks, pos = toks[2:-1], 0

    def expr():
        nonlocal pos
        t = toks[pos]
        pos += 1
        if t in ("any", "all", "not") and pos < len(toks) and toks[pos] == "(":
            pos += 1
            items = []
            while toks[pos] != ")":
                items.append(expr())
                if toks[pos] == ",":
                    pos += 1
            pos += 1
            return (t, items)
        if pos < len(toks) and toks[pos] == "=":
            pos += 2
            return ("kv", t, toks[pos - 1].strip('"'))
        return ("name", t)

    tree = expr()
    if pos != len(toks):
        raise ValueError(f"unparsed cfg tail: {text}")
    return tree


def eval_cfg(tree, cfgs):
    kind = tree[0]
    if kind == "any":
        return any(eval_cfg(t, cfgs) for t in tree[1])
    if kind == "all":
        return all(eval_cfg(t, cfgs) for t in tree[1])
    if kind == "not":
        return not eval_cfg(tree[1][0], cfgs)
    if kind == "kv":
        return (tree[1], tree[2]) in cfgs
    return (tree[1], None) in cfgs


def print_cfg(target, flags=()):
    """rustc's cfg set for a target and rustflags: {(key, value or None)}."""
    out = subprocess.run(["rustc", "--print", "cfg", "--target", target, *flags], capture_output=True, text=True)
    if out.returncode:
        raise RuntimeError(f"rustc --print cfg --target {target} {' '.join(flags)}: {out.stderr.strip()}")
    cfgs = set()
    for line in out.stdout.splitlines():
        k, _, v = line.partition("=")
        cfgs.add((k, v.strip('"') if v else None))
    return cfgs


def target_rustflags(config, target, cfgs):
    """The rustflags cargo joins for a target: its [target.<triple>] and every matching [target.'cfg()']."""
    flags = []
    for key, table in config.get("target", {}).items():
        if key == target or (key.startswith("cfg(") and eval_cfg(parse_cfg(key), cfgs)):
            flags += table.get("rustflags", [])
    return flags


def codegen_opts(flags, name):
    """Every value of -C <name>=... in a rustflags list (as "-C", "x=y" or "-Cx=y")."""
    vals, i = [], 0
    while i < len(flags):
        f = flags[i]
        opt = flags[i + 1] if f == "-C" and i + 1 < len(flags) else (f[2:] if f.startswith("-C") else "")
        if opt.startswith(name + "="):
            vals.append(opt.split("=", 1)[1])
        i += 2 if f == "-C" else 1
    return vals


def feature_rule(config, cfg_of, baseline=M1_FEATURES - HELD_OUT):
    """config: the parsed .cargo/config.toml; cfg_of(target, flags): rustc's cfg set; baseline: the allowed features."""
    bad = []
    for target in ARM64_WINDOWS:
        flags = target_rustflags(config, target, cfg_of(target, ()))
        cpus = codegen_opts(flags, "target-cpu")
        if cpus:
            bad.append(f"{target}: rustflags set target-cpu={', '.join(cpus)}: use target features (native can be "
                       f"above the M1 baseline; apple-m1's tuning trips LLVM's SEH unwind info)")
        on = set()
        for spec in codegen_opts(flags, "target-feature"):
            for f in filter(None, spec.split(",")):
                if f[0] == "+":
                    on.add(f[1:])
                elif f[0] == "-":
                    on.discard(f[1:])
        above = sorted(on - baseline - NOT_CPU)
        if above:
            bad.append(f"{target}: target features outside the M1 set minus {'/'.join(sorted(HELD_OUT))}: {', '.join(above)}")
        missing = [f for f in REQUIRED if f not in on]
        if missing:
            bad.append(f"{target}: rustflags do not enable {', '.join(missing)} (atomics compile to "
                       f"load-exclusive loops)")
            continue
        got = {v for k, v in cfg_of(target, tuple(flags)) if k == "target_feature"}
        if not set(REQUIRED) <= got:
            bad.append(f"{target}: rustc does not report {', '.join(sorted(set(REQUIRED) - got))} with {flags}")
        if got & HELD_OUT:
            bad.append(f"{target}: rustc enables {', '.join(sorted(got & HELD_OUT))} with {flags} (held out for v1)")
    return bad


def classify(w):
    """One A64 instruction word: "excl" (LDXR, LDAXR, LDXP, LDAXP, any size), "lse" (CAS, CASP, LD<op>,
    ST<op>, SWP), "ldapr" (RCpc: LDAPR, LDAPUR) or None."""
    if (w >> 24) & 0x3F == 0b001000:
        o2, load, o1 = (w >> 23) & 1, (w >> 22) & 1, (w >> 21) & 1
        rs, rt2 = (w >> 16) & 31, (w >> 10) & 31
        if not o2 and not o1 and load and rs == 31 and rt2 == 31:
            return "excl"
        if not o2 and o1 and load and w >> 31 and rs == 31:
            return "excl"
        if o1 and rt2 == 31 and (o2 or not w >> 31):
            return "lse"
        return None
    if (w >> 27) & 7 == 7 and not (w >> 26) & 1 and not (w >> 24) & 3 and (w >> 21) & 1 and not (w >> 10) & 3:
        o3, opc = (w >> 15) & 1, (w >> 12) & 7
        if not o3 or opc == 0:
            return "lse"
        if opc == 4 and (w >> 16) & 31 == 31:
            return "ldapr"
    if w & 0x3F200C00 == 0x19000000 and (w >> 22) & 3:  # LDAPUR*, LDAPURS* (RCpc2; opc 00 is STLUR)
        return "ldapr"
    return None


def scan_pe(path):
    """(machine, {kind: count, "align": (SectionAlignment, FileAlignment)}) over a PE's arm64 code; None when it holds none,
    ValueError (or struct.error) when the file is no PE image. The code is the CHPE code
    map's ARM64 and ARM64EC ranges when the image has one (ARM64EC, ARM64X: their x64 ranges are skipped),
    else every executable section of an ARM64 image."""
    with open(path, "rb") as f:
        d = f.read()
    pe = struct.unpack_from("<I", d, 0x3C)[0] if d[:2] == b"MZ" and len(d) >= 0x40 else 0
    if not pe or d[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a PE image")
    machine, nsec = struct.unpack_from("<HH", d, pe + 4)
    optsz, = struct.unpack_from("<H", d, pe + 20)
    opt = pe + 24
    if machine not in ARM64_MACHINES and machine != AMD64 or struct.unpack_from("<H", d, opt)[0] != 0x20B:
        return None
    secs = []
    for i in range(nsec):
        vsize, va, rsize, roff = struct.unpack_from("<IIII", d, opt + optsz + 40 * i + 8)
        chars, = struct.unpack_from("<I", d, opt + optsz + 40 * i + 36)
        secs.append((va, min(vsize or rsize, rsize), roff, chars))

    def at(rva):
        for va, size, roff, _ in secs:
            if va <= rva < va + size:
                return roff + rva - va, va + size - rva
        return None, 0

    ranges = []
    base, = struct.unpack_from("<Q", d, opt + 24)
    ndirs, = struct.unpack_from("<I", d, opt + 108)
    lc_rva, lc_size = struct.unpack_from("<II", d, opt + 112 + 8 * 10) if ndirs > 10 else (0, 0)
    lc, _ = at(lc_rva) if lc_rva else (None, 0)
    if machine == AMD64 and (lc is None or lc_size < 208):
        raise ValueError("AMD64 image without a full load configuration: ARM64EC and x64 cannot be told apart")
    chpe = struct.unpack_from("<Q", d, lc + 200)[0] if lc is not None and lc_size >= 208 else 0
    if chpe:  # IMAGE_LOAD_CONFIG_DIRECTORY64.CHPEMetadataPointer -> IMAGE_ARM64EC_METADATA
        meta, _ = at(chpe - base)
        if meta is None:
            raise ValueError("CHPE metadata pointer outside the image")
        _, cmap, count = struct.unpack_from("<III", d, meta)
        cm, _ = at(cmap)
        if cm is None:
            raise ValueError("CHPE code map outside the image")
        for j in range(count):
            start, length = struct.unpack_from("<II", d, cm + 8 * j)
            if start & 3 in (0, 1):  # 0 ARM64, 1 ARM64EC, 2 AMD64
                ranges.append((start & ~3, length))
    elif machine in ARM64_MACHINES:
        ranges = [(va, size) for va, size, _, chars in secs if chars & 0x20000000]  # IMAGE_SCN_MEM_EXECUTE
    if not ranges:
        return None
    counts = {"excl": 0, "lse": 0, "ldapr": 0, "align": struct.unpack_from("<II", d, opt + 32)}
    for rva, length in ranges:
        off, avail = at(rva)
        if off is None:
            continue
        n = min(length, avail) // 4
        for (w,) in struct.iter_unpack("<I", d[off:off + 4 * n]):
            k = classify(w)
            if k:
                counts[k] += 1
    return ("ARM64EC" if machine == AMD64 else ARM64_MACHINES[machine]), counts


def stale(path):
    """True when the crate's rlib beside path is newer than path: `cargo build -p` of a crate whose manifest
    crate type is rlib (vmmate-xtajit, -ndll-wine, -capture) rebuilt only the rlib and left an old library."""
    d, name = os.path.split(path)
    stem = os.path.splitext(name)[0]
    rlib = os.path.join(d, ("" if stem.startswith("lib") else "lib") + stem + ".rlib")
    return os.path.exists(rlib) and os.path.getmtime(rlib) > os.path.getmtime(path)


STALE = ("older than its crate's rlib beside it: `cargo build -p` rebuilt only the rlib; build the library with "
         "`cargo rustc --release -p <crate> --target <triple> --crate-type cdylib`")


def fresh(paths):
    """Problems for the libraries named (missing ones are skipped; at least one must exist): stale ones."""
    have = [p for p in paths if os.path.exists(p)]
    bad = [f"{p}: {STALE}" for p in have if stale(p)]
    print(f"{len(have)} librar{'y' if len(have) == 1 else 'ies'} checked for staleness")
    if not have:
        bad.append(f"{', '.join(paths)}: none of these libraries exists")
    return bad


def binaries(paths, allow=None):
    """allow: one allowance for every image; None: ALLOW_DLL for a .dll, ALLOW_EXE for an .exe. Every path
    (a directory or a file) must hold at least one current arm64 image; a stale image fails and is not counted."""
    bad, total = [], 0
    for p in paths:
        files = sorted(glob.glob(os.path.join(p, "*.dll")) + glob.glob(os.path.join(p, "*.exe"))) \
            if os.path.isdir(p) else [p]
        seen = 0
        for f in files:
            try:
                r = scan_pe(f)
            except (OSError, struct.error, IndexError, ValueError) as e:
                bad.append(f"{f}: not a parsable PE image ({e})")
                continue
            if not r:
                continue
            if stale(f):
                bad.append(f"{f}: {STALE}")
                continue
            seen += 1
            bad += image_rule(f, r, allow)
        total += seen
        if not seen:
            bad.append(f"{p}: no current arm64 PE image")
    print(f"{total} arm64 image(s) checked")
    return bad


def image_rule(f, r, allow):
    """Problems of one scanned image (scan_pe's result r), printing its line."""
    machine, c = r
    cap = allow if allow is not None else ALLOW_EXE if f.lower().endswith(".exe") else ALLOW_DLL
    sect, fil = c["align"]
    ok = c["excl"] <= cap and not c["ldapr"] and min(sect, fil) >= FILE_ALIGN
    print(f"{'ok  ' if ok else 'FAIL'}  {f} ({machine}): {c['excl']} load-exclusive, {c['lse']} LSE, "
          f"{c['ldapr']} ldapr, section/file alignment {sect:#x}/{fil:#x}")
    bad = []
    if min(sect, fil) < FILE_ALIGN:
        bad.append(f"{f}: section/file alignment {sect:#x}/{fil:#x}, under the host page {FILE_ALIGN:#x}: ntdll "
                   f"reads its sections into private memory instead of mapping them from the file (link with "
                   f"/align:0x10000 /filealign:0x4000, or --section-alignment,0x10000 --file-alignment,0x4000)")
    if c["excl"] > cap:
        bad.append(f"{f}: {c['excl']} load-exclusive instructions (allowance {cap}): built without the arm64 "
                   f"Windows target features of .cargo/config.toml (a RUSTFLAGS variable replaces them)")
    if c["ldapr"]:
        bad.append(f"{f}: {c['ldapr']} LDAPR/LDAPUR instructions: RCpc is held out for v1 (rcpc/rcpc2 in the "
                   f"rustflags, or a C compiler without +norcpc)")
    return bad


PGO_DUMPER = (b"vmm-pgo-dump", b"vmm_ndll_pgo_dump")


def no_pgo_dumper(paths):
    """Problems for the libraries named (each must exist): one that holds a marker of the gen-only PGO dumper."""
    bad = []
    for p in paths:
        try:
            with open(p, "rb") as f:
                data = f.read()
        except OSError as e:
            bad.append(f"{p}: cannot read ({e})")
            continue
        hit = [m.decode() for m in PGO_DUMPER if m in data]
        print(f"{'FAIL' if hit else 'ok  '}  {p}: {'PGO dumper ' + ', '.join(hit) if hit else 'no PGO dumper'}")
        if hit:
            bad.append(f"{p}: carries the instrumented-build PGO dumper ({', '.join(hit)}): built with "
                       f"--cfg vmmate_pgo_gen (VMMATE_PGO=gen) but used as a use or off build")
    return bad


def cargo_log(paths):
    """Problems in the rustc command lines of `cargo -v` logs: an optimised final artifact without fat LTO."""
    bad, n = [], 0
    for path in paths:
        with open(path, errors="replace") as f:
            cmds = re.findall(r"Running `([^`]*\brustc [^`]*)`", f.read())
        for cmd in cmds:
            name = re.search(r"--crate-name (\S+)", cmd)
            types = set(re.findall(r"--crate-type (\S+)", cmd))
            if (not name or name.group(1).startswith("build_script_") or not types & (LIB_TYPES | {"bin"})
                    or not re.search(r"-C opt-level=[1-3sz]\b", cmd)):
                continue
            n += 1
            if not re.search(r"-C lto(=fat)?(\s|$)", cmd):
                bad.append(f"{path}: {name.group(1)} ({', '.join(sorted(types))}) was compiled without -C lto=fat")
    print(f"{n} optimised final artifact(s) checked")
    if not n:
        bad.append(f"{', '.join(paths)}: no optimised final artifact compiled (touch the crate, rerun cargo with -v)")
    return bad


def static_rules(root):
    bad = profile_rule(os.path.join(root, "Cargo.toml"))
    bad += crate_type_rule(sorted(glob.glob(os.path.join(root, "crates", "*", "Cargo.toml"))))
    try:
        bad += feature_rule(load_toml(os.path.join(root, ".cargo", "config.toml")), print_cfg)
    except (OSError, RuntimeError) as e:
        bad.append(f"rustc: {e}")
    return bad


def pe_image(machine, words, x64_words=None, filealign=0x4000, lc_size=0, chpe_skew=0):
    """A minimal PE32+ with one executable section holding the given instruction words (self-test). An AMD64
    image gets a load configuration (directory size lc_size, default its 256 bytes); with x64_words it is an
    ARM64EC image (CHPE code map: words ARM64EC, x64_words AMD64; chpe_skew moves the metadata pointer)."""
    base, rva = 0x180000000, 0x1000
    code = struct.pack(f"<{len(words)}I", *words)
    opt = bytearray(240)
    struct.pack_into("<H", opt, 0, 0x20B)
    struct.pack_into("<QII", opt, 24, base, 0x10000, filealign)
    struct.pack_into("<I", opt, 108, 16)
    if machine == AMD64:
        x64 = struct.pack(f"<{len(x64_words or [])}I", *(x64_words or []))
        lc_rva = rva + len(code) + len(x64)
        lc = bytearray(256)
        struct.pack_into("<I", lc, 0, len(lc))
        meta = cmap = b""
        if x64_words is not None:
            struct.pack_into("<Q", lc, 200, base + lc_rva + len(lc) + chpe_skew)
            cmap_rva = lc_rva + len(lc) + 12
            meta = struct.pack("<III", 1, cmap_rva, 2)
            cmap = struct.pack("<IIII", rva | 1, len(code), (rva + len(code)) | 2, len(x64))
        struct.pack_into("<II", opt, 112 + 8 * 10, lc_rva, lc_size or len(lc))
        code += x64 + bytes(lc) + meta + cmap
    sec = bytearray(40)
    sec[:5] = b".text"
    struct.pack_into("<IIII", sec, 8, len(code), 0x1000, len(code), 0x200)
    struct.pack_into("<I", sec, 36, 0x60000020)
    hdr = bytearray(0x40)
    hdr[:2] = b"MZ"
    struct.pack_into("<I", hdr, 0x3C, 0x40)
    coff = b"PE\0\0" + struct.pack("<HHIIIHH", machine, 1, 0, 0, 0, len(opt), 0x2022)
    img = bytes(hdr) + coff + bytes(opt) + bytes(sec)
    return img + b"\0" * (0x200 - len(img)) + code


def self_test():
    fails = []

    def check(what, cond):
        if not cond:
            fails.append(what)

    # instruction classes (words assembled by llvm-mingw 20261006's clang, -march=armv8.4-a+lse+rcpc)
    words = {0x885FFC08: "excl", 0xC85F7C08: "excl", 0x085F7C08: "excl", 0x485FFC08: "excl",  # ldaxr ldxr ldxrb ldaxrh
             0xC87F2408: "excl", 0x887FA408: "excl",  # ldxp ldaxp
             0x8809FC08: None, 0x88DFFC08: None, 0x889FFC08: None, 0xF9400408: None,  # stlxr ldar stlr ldr
             0xB8BFC008: "ldapr", 0x99400008: "ldapr", 0x19400008: "ldapr", 0x99800008: "ldapr",  # ldapr ldapur(b) ldapursw
             0xD9408008: "ldapr", 0x99000008: None, 0xB8400008: None,  # ldapur x; stlur ldur
             0x88E8FC09: "lse", 0x08A87C09: "lse", 0x48227C04: "lse",  # casal casb casp
             0xB8E80009: "lse", 0xF8683009: "lse", 0xB8E88009: "lse", 0xB828001F: "lse",  # ldaddal ldsetl swpal stadd
             0xB8284009: "lse"}  # ldsmax
    for w, want in words.items():
        check(f"classify {w:#010x} = {want}", classify(w) == want)

    with tempfile.TemporaryDirectory() as t:
        def write(name, text):
            p = os.path.join(t, name)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as f:
                f.write(text)
            return p

        # binaries: a loop-heavy image fails, the allowance passes, a non-arm64 PE is skipped
        with open(os.path.join(t, "loops.dll"), "wb") as f:
            f.write(pe_image(0xAA64, [0x885FFC08, 0x8809FC08] * 5 + [0xD65F03C0]))
        with open(os.path.join(t, "lse.dll"), "wb") as f:
            f.write(pe_image(0xAA64, [0x88E8FC09, 0xB8E80009, 0x885FFC08, 0xD65F03C0]))
        with open(os.path.join(t, "x64.dll"), "wb") as f:
            f.write(pe_image(0x8664, [0x885FFC08] * 50))
        ecdir = os.path.join(t, "ec")
        os.makedirs(ecdir)
        os.makedirs(os.path.join(t, "empty0"))
        with open(os.path.join(ecdir, "ec.dll"), "wb") as f:
            f.write(pe_image(AMD64, [0x88E8FC09, 0x885FFC08, 0xB8BFC008], [0x885FFC08] * 9))
        check("scan counts", scan_pe(os.path.join(t, "loops.dll"))
              == ("ARM64", {"excl": 5, "lse": 0, "ldapr": 0, "align": (0x10000, 0x4000)}))
        check("x64 skipped", scan_pe(os.path.join(t, "x64.dll")) is None)
        check("ARM64EC: the code map's x64 range skipped",
              scan_pe(os.path.join(ecdir, "ec.dll")) == ("ARM64EC", {"excl": 1, "lse": 1, "ldapr": 1, "align": (0x10000, 0x4000)}))
        check("an LDAPR fails", any("LDAPR" in b for b in binaries([ecdir], None)))
        for name, kw in (("shortlc.dll", {"lc_size": 64}), ("badchpe.dll", {"chpe_skew": 0x100000})):
            p = os.path.join(t, "bad", name)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "wb") as f:
                f.write(pe_image(AMD64, [0xD65F03C0], [0xC3] if name == "badchpe.dll" else None, **kw))
            check(f"{name} fails", any("parsable" in b for b in binaries([p], None)))
        check("an empty directory beside a good one fails", len(binaries([t, os.path.join(t, "empty0")], 5)) == 1)
        check("allowance 4 fails loops.dll only",
              [b.split(":")[0] for b in binaries([t], 4)] == [os.path.join(t, "loops.dll")])
        check("allowance 5 passes", binaries([t], 5) == [])
        small = os.path.join(t, "small", "a512.dll")
        os.makedirs(os.path.dirname(small))
        with open(small, "wb") as f:
            f.write(pe_image(0xAA64, [0xD65F03C0], filealign=0x200))
        check("file alignment 0x200 fails", [b.split(":")[0] for b in binaries([small], None)] == [small])
        empty = os.path.join(t, "empty")
        os.makedirs(empty)
        check("no image fails", len(binaries([empty], None)) == 1)
        junk = os.path.join(t, "junk.dll")
        with open(junk, "wb") as f:
            f.write(b"MZ" + b"\xff" * 62)
        check("unparsable image fails", any("parsable" in b for b in binaries([junk], None)))
        sd = os.path.join(t, "stale")
        os.makedirs(sd)
        dll, rl, dy = (os.path.join(sd, n) for n in ("vmmate_capture.dll", "libvmmate_capture.rlib", "libx.dylib"))
        with open(dll, "wb") as f:
            f.write(pe_image(0xAA64, [0xD65F03C0]))
        for p in (rl, dy, dy[:-6] + ".rlib"):
            open(p, "wb").close()
        os.utime(dll, (1000, 1000))
        os.utime(dy, (3000, 3000))
        os.utime(dy[:-6] + ".rlib", (2000, 2000))
        check("stale image fails, not counted", sorted(b.split(": ", 1)[1][:5] for b in binaries([sd], None))
              == ["no cu", "older"])
        check("fresh: stale dll fails, current dylib passes", [b.split(":")[0] for b in fresh([dll, dy])] == [dll])
        check("fresh: nothing there fails", len(fresh([os.path.join(sd, "none.dylib")])) == 1)

        # manifests and profile
        mixed = write("a/Cargo.toml", '[package]\nname = "a"\n[lib]\ncrate-type = ["cdylib", "rlib"]\n')
        single = write("b/Cargo.toml", '[package]\nname = "b"\n[lib]\ncrate-type = ["cdylib"]\n')
        rlib = write("c/Cargo.toml", '[package]\nname = "c"\n[lib]\ncrate-type = ["rlib"]\n')
        nolib = write("d/Cargo.toml", '[package]\nname = "d"\n')
        stat = write("e/Cargo.toml", '[package]\nname = "e"\n[lib]\ncrate-type = ["rlib", "staticlib"]\n')
        check("crate types",
              [b.split(":")[0] for b in crate_type_rule([mixed, single, rlib, nolib, stat])] == [mixed, stat])
        check("lto fat ok", profile_rule(write("p1.toml", '[profile.release]\nlto = "fat"\n')) == [])
        check("lto thin fails", profile_rule(write("p2.toml", '[profile.release]\nlto = "thin"\n')) != [])
        check("lto missing fails", profile_rule(write("p3.toml", "[workspace]\n")) != [])
        rel = '[profile.release]\nlto = "fat"\nstrip = true\n[profile.release.package.x]\ndebug = "line-tables-only"\n'
        check("package debug without strip fails", profile_rule(write("p4.toml", rel)) != [])
        check("package debug with strip ok", profile_rule(write("p5.toml", rel + "strip = true\n")) == [])

    # cfg() keys
    ec = {("target_arch", "arm64ec"), ("target_os", "windows"), ("windows", None)}
    gn = {("target_arch", "aarch64"), ("target_os", "windows"), ("windows", None)}
    mac = {("target_arch", "aarch64"), ("target_os", "macos"), ("unix", None)}
    key = 'cfg(any(target_arch = "arm64ec", all(target_arch = "aarch64", target_os = "windows")))'
    check("cfg ec", eval_cfg(parse_cfg(key), ec))
    check("cfg gnullvm", eval_cfg(parse_cfg(key), gn))
    check("cfg not mac", not eval_cfg(parse_cfg(key), mac))
    check("cfg not()", eval_cfg(parse_cfg("cfg(not(unix))"), ec) and not eval_cfg(parse_cfg("cfg(unix)"), ec))

    # features, against a fake rustc that reports the +features it is given
    m1 = {"lse", "neon", "crc"}
    check("pinned M1 set: 28 features, held-out ones inside it", len(M1_FEATURES) == 28 and HELD_OUT <= M1_FEATURES)

    def fake_cfg(target, flags):
        base = ec if target.startswith("arm64ec") else gn
        feats = {f[1:] for spec in codegen_opts(list(flags), "target-feature") for f in spec.split(",") if f[:1] == "+"}
        return base | {("target_feature", f) for f in feats}

    good = {"target": {"arm64ec-pc-windows-msvc": {"rustflags": ["-C", "panic=abort"]},
                       "aarch64-pc-windows-gnullvm": {"rustflags": ["-C", "target-feature=+crt-static"]},
                       key: {"rustflags": ["-C", "target-feature=+lse,+crc"]}}}
    check("features ok", feature_rule(good, fake_cfg, m1) == [])
    rcpc = {"target": {key: {"rustflags": ["-C", "target-feature=+lse,+rcpc"]}}}
    check("rcpc held out", any("rcpc" in b for b in feature_rule(rcpc, fake_cfg)))
    check("the real M1 list minus rcpc passes",
          feature_rule({"target": {key: {"rustflags": ["-C", "target-feature=" + ",".join(
              "+" + f for f in sorted(M1_FEATURES - HELD_OUT))]}}}, fake_cfg) == [])
    none = {"target": {"arm64ec-pc-windows-msvc": {"rustflags": ["-C", "panic=abort"]}}}
    check("no features: both targets fail", len(feature_rule(none, fake_cfg, m1)) == 2)
    above = {"target": {key: {"rustflags": ["-Ctarget-feature=+lse,+rcpc,+sve2"]}}}
    check("above M1 fails", any("sve2" in b for b in feature_rule(above, fake_cfg, m1)))
    cpu = {"target": {key: {"rustflags": ["-C", "target-cpu=native", "-C", "target-feature=+lse,+rcpc"]}}}
    check("target-cpu fails", any("target-cpu" in b for b in feature_rule(cpu, fake_cfg, m1)))
    minus = {"target": {key: {"rustflags": ["-C", "target-feature=+lse"]},
                        "arm64ec-pc-windows-msvc": {"rustflags": ["-C", "target-feature=-lse"]}}}
    check("a later -lse wins", any(b.startswith("arm64ec") and "lse" in b for b in feature_rule(minus, fake_cfg, m1)))

    rc = "/r/bin/rustc --crate-name {} --edition=2021 src/lib.rs --crate-type {} -C opt-level={} {}"
    with tempfile.TemporaryDirectory() as t:
        logs = {}
        for k, lines in {
            "good": [rc.format("vmmate_capture", "cdylib", 3, "-C lto=fat -C codegen-units=1"),
                     rc.format("build_script_build", "bin", 0, "-C embed-bitcode=no"),
                     rc.format("serde", "lib", 3, "-C linker-plugin-lto")],
            "mixed": [rc.format("vmmate_xtajit", "cdylib --crate-type rlib", 3, "-C codegen-units=1")],
            "none": [rc.format("serde", "lib", 3, "-C linker-plugin-lto")],
        }.items():
            logs[k] = os.path.join(t, k + ".log")
            with open(logs[k], "w") as f:
                f.writelines(f"     Running `CARGO=/c {line}`\n" for line in lines)
        check("cargo log: fat LTO passes", cargo_log([logs["good"]]) == [])
        check("cargo log: cdylib+rlib without LTO fails", any("vmmate_xtajit" in b for b in cargo_log([logs["mixed"]])))
        check("cargo log: no final artifact fails", len(cargo_log([logs["none"]])) == 1)

        # the gen-only PGO dumper: its thread name fails, a clean library passes, a missing one fails
        dirty = write("dirty.dylib", "\0abc vmm-pgo-dump\0")
        clean = write("clean.dylib", "\0abc vmm-pgo\0")
        check("no-pgo-dumper: the thread name fails", len(no_pgo_dumper([dirty])) == 1)
        check("no-pgo-dumper: a clean library passes", no_pgo_dumper([clean]) == [])
        check("no-pgo-dumper: a missing library fails", len(no_pgo_dumper([os.path.join(t, "none.dylib")])) == 1)

    for f in fails:
        print(f"FAIL  self-test: {f}")
    print("check-build-flags self-test:", "FAIL" if fails else "PASS")
    return 1 if fails else 0


def main(argv):
    if argv[:1] == ["--self-test"]:
        return self_test()
    if argv[:1] == ["--cargo-log"] and argv[1:]:
        bad = cargo_log(argv[1:])
    elif argv[:1] == ["--no-pgo-dumper"] and argv[1:]:
        bad = no_pgo_dumper(argv[1:])
    elif argv[:1] == ["--fresh"] and argv[1:]:
        bad = fresh(argv[1:])
    elif argv[:1] == ["--binaries"]:
        args, allow = argv[1:], None
        if args[:1] == ["--allow"]:
            allow, args = int(args[1]), args[2:]
        if not args:
            print(__doc__, file=sys.stderr)
            return 64
        bad = binaries(args, allow)
    elif not argv:
        bad = static_rules(ROOT)
    else:
        print(__doc__, file=sys.stderr)
        return 64
    for b in bad:
        print(f"FAIL  {b}")
    if not bad:
        print("build flags: ok")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
