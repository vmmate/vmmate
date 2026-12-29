#!/usr/bin/env python3 -I
"""Count ARMv8 crypto instructions in the arm64 code of Mach-O files.

  scripts/macho_insn.py [--json] FILE...
  scripts/macho_insn.py --self-test [--clang PATH]

For each Mach-O (thin arm64, or the arm64 slice of a universal file) it decodes every 32-bit word of
__TEXT,__text and counts the FEAT_AES (AESE/AESD/AESMC/AESIMC), FEAT_SHA1 (SHA1C/P/M/H/SU0/SU1),
FEAT_SHA256 (SHA256H/H2/SU0/SU1), FEAT_SHA512 (SHA512H/H2/SU0/SU1) and FEAT_PMULL (PMULL/PMULL2 with
the 1Q arrangement; the 8-bit polynomial multiply is plain Advanced SIMD) encodings. It also reports
LC_BUILD_VERSION's platform, minos and sdk and whether LC_DYLD_CHAINED_FIXUPS is present, which the
merge-train gate asserts beside the counts. It counts encodings, not disassembly text: the Apple
syntax of otool and llvm-objdump prints "aese.16b" and "pmull.1q", so a grep for "aese " finds none
in libraries full of them (as a naive grep counted zero in Homebrew's GnuTLS and nettle).

Importable: scan(path) returns a dict with the keys in FIELDS; classify(word) gives one word's class.

--self-test checks the decoder against KNOWN, words the pinned llvm-mingw clang assembled from
SELF_TEST_ASM; given a clang (--clang or VMM_CLANG) it also assembles SELF_TEST_ASM into a Mach-O
object (--target=arm64-apple-macos11, no SDK needed), scans it, and checks every word's class against
the llvm-objdump beside that clang (else the first llvm-objdump or objdump on PATH).
"""
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile

CPU_TYPE_ARM64 = 0x0100000C
LC_SEGMENT_64 = 0x19
LC_VERSION_MIN_MACOSX = 0x24
LC_BUILD_VERSION = 0x32
LC_DYLD_CHAINED_FIXUPS = 0x80000034
PLATFORMS = {1: "macos", 2: "ios", 3: "tvos", 4: "watchos", 6: "maccatalyst", 7: "iossimulator", 11: "visionos"}
CLASSES = ("aes", "sha1", "sha256", "sha512", "pmull")
FIELDS = CLASSES + ("text_words", "platform", "minos", "sdk", "chained_fixups")


def classify(w):
    """The crypto class of one A64 instruction word ("aes", "sha1", "sha256", "sha512", "pmull") or None."""
    # AESE/AESD/AESMC/AESIMC: 0100 1110 0010 1000 01xx 10 Rn Rd
    if w & 0xFFFFCC00 == 0x4E284800:
        return "aes"
    # SHA three-register: 0101 1110 000 Rm 0 opc 00 Rn Rd; opc 0-3 SHA1C/P/M/SU0, 4-6 SHA256H/H2/SU1
    if w & 0xFFE08C00 == 0x5E000000:
        op = (w >> 12) & 7
        return "sha1" if op <= 3 else "sha256" if op <= 6 else None
    # SHA two-register: 0101 1110 0010 1000 000 opc 10 Rn Rd; opc 0-1 SHA1H/SU1, 2 SHA256SU0
    if w & 0xFFFFCC00 == 0x5E280800:
        op = (w >> 12) & 3
        return "sha1" if op <= 1 else "sha256" if op == 2 else None
    # SHA512H/H2/SU1: 1100 1110 011 Rm 1000 opc Rn Rd, opc 0-2 (3 is RAX1, FEAT_SHA3)
    if w & 0xFFE0F000 == 0xCE608000 and (w >> 10) & 3 != 3:
        return "sha512"
    # SHA512SU0: 1100 1110 1100 0000 1000 00 Rn Rd
    if w & 0xFFFFFC00 == 0xCEC08000:
        return "sha512"
    # PMULL/PMULL2 with size 11 (1Q from 1D/2D): 0Q00 1110 111 Rm 1110 00 Rn Rd
    if w & 0xBFE0FC00 == 0x0EE0E000:
        return "pmull"
    return None


def _version(v):
    return f"{v >> 16}.{(v >> 8) & 0xFF}" + (f".{v & 0xFF}" if v & 0xFF else "")


def _arm64_slice(d):
    """Offset of the arm64 Mach-O header in d; ValueError if there is none."""
    magic = d[:4]
    if magic == b"\xcf\xfa\xed\xfe":
        if struct.unpack_from("<I", d, 4)[0] != CPU_TYPE_ARM64:
            raise ValueError("not an arm64 Mach-O")
        return 0
    if magic in (b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf"):
        is64 = magic == b"\xca\xfe\xba\xbf"
        for i in range(struct.unpack_from(">I", d, 4)[0]):
            e = 8 + i * (32 if is64 else 20)
            if struct.unpack_from(">I", d, e)[0] == CPU_TYPE_ARM64:
                return struct.unpack_from(">Q", d, e + 8)[0] if is64 else struct.unpack_from(">I", d, e + 8)[0]
        raise ValueError("universal file without an arm64 slice")
    raise ValueError("not a 64-bit little-endian Mach-O")


def _parse(path):
    """(platform/minos/sdk/chained_fixups dict, [(address, word)] of __TEXT,__text)."""
    with open(path, "rb") as f:
        d = f.read()
    base = _arm64_slice(d)
    ncmds, sizeofcmds = struct.unpack_from("<II", d, base + 16)
    info = {"platform": None, "minos": None, "sdk": None, "chained_fixups": False}
    words = []
    p = base + 32
    end = p + sizeofcmds
    for _ in range(ncmds):
        if p + 8 > end:
            raise ValueError("load commands overrun sizeofcmds")
        cmd, size = struct.unpack_from("<II", d, p)
        if size < 8 or p + size > end:
            raise ValueError(f"bad load command size {size}")
        if cmd == LC_SEGMENT_64:
            for s in range(struct.unpack_from("<I", d, p + 64)[0]):
                sp = p + 72 + s * 80
                if sp + 80 > p + size:
                    raise ValueError("section headers overrun their segment command")
                addr, ssize, off = struct.unpack_from("<QQI", d, sp + 32)
                if d[sp:sp + 16].rstrip(b"\0") == b"__text" and d[sp + 16:sp + 32].rstrip(b"\0") == b"__TEXT":
                    start = base + off
                    if start + ssize > len(d):
                        raise ValueError("__text runs past the end of the file")
                    words += zip(range(addr, addr + ssize - ssize % 4, 4),
                                 struct.unpack_from(f"<{ssize // 4}I", d, start))
        elif cmd == LC_BUILD_VERSION:
            plat, minos, sdk = struct.unpack_from("<III", d, p + 8)
            info.update(platform=PLATFORMS.get(plat, str(plat)), minos=_version(minos), sdk=_version(sdk))
        elif cmd == LC_VERSION_MIN_MACOSX and info["minos"] is None:
            minos, sdk = struct.unpack_from("<II", d, p + 8)
            info.update(platform="macos", minos=_version(minos), sdk=_version(sdk))
        elif cmd == LC_DYLD_CHAINED_FIXUPS:
            info["chained_fixups"] = True
        p += size
    return info, words


def scan(path):
    """Per-class counts, text_words, platform, minos, sdk and chained_fixups of the Mach-O at path."""
    info, words = _parse(path)
    counts = dict.fromkeys(CLASSES, 0)
    for _, w in words:
        c = classify(w)
        if c:
            counts[c] += 1
    return {**counts, "text_words": len(words), **info}


# llvm-mingw 20261006 clang 23.1.3 (--target=arm64-apple-macos11 -mcpu=apple-m1) on SELF_TEST_ASM, in
# order, with the class of llvm-objdump's disassembly (None: not a crypto instruction).
KNOWN = [
    (0x4E284820, "aes"), (0x4E285820, "aes"), (0x4E286820, "aes"), (0x4E287820, "aes"),
    (0x5E020020, "sha1"), (0x5E021020, "sha1"), (0x5E022020, "sha1"), (0x5E023020, "sha1"),
    (0x5E280820, "sha1"), (0x5E281820, "sha1"),
    (0x5E024020, "sha256"), (0x5E025020, "sha256"), (0x5E282820, "sha256"), (0x5E026020, "sha256"),
    (0xCE628020, "sha512"), (0xCE628420, "sha512"), (0xCEC08020, "sha512"), (0xCE628820, "sha512"),
    (0x0EE2E020, "pmull"), (0x4EE2E020, "pmull"), (0x0E22E020, None), (0x4E22E020, None),
    (0x6E221C20, None), (0x6E021020, None), (0xCE020C20, None), (0xCE628C20, None),
    (0x4C40A000, None), (0x8B020020, None), (0x4EA11C20, None), (0xD65F03C0, None),
]
SELF_TEST_ASM = """\t.text
\t.globl _f
_f:
\taese v0.16b, v1.16b
\taesd v0.16b, v1.16b
\taesmc v0.16b, v1.16b
\taesimc v0.16b, v1.16b
\tsha1c q0, s1, v2.4s
\tsha1p q0, s1, v2.4s
\tsha1m q0, s1, v2.4s
\tsha1su0 v0.4s, v1.4s, v2.4s
\tsha1h s0, s1
\tsha1su1 v0.4s, v1.4s
\tsha256h q0, q1, v2.4s
\tsha256h2 q0, q1, v2.4s
\tsha256su0 v0.4s, v1.4s
\tsha256su1 v0.4s, v1.4s, v2.4s
\tsha512h q0, q1, v2.2d
\tsha512h2 q0, q1, v2.2d
\tsha512su0 v0.2d, v1.2d
\tsha512su1 v0.2d, v1.2d, v2.2d
\tpmull v0.1q, v1.1d, v2.1d
\tpmull2 v0.1q, v1.2d, v2.2d
\tpmull v0.8h, v1.8b, v2.8b
\tpmull2 v0.8h, v1.16b, v2.16b
\teor v0.16b, v1.16b, v2.16b
\text v0.16b, v1.16b, v2.16b, #2
\teor3 v0.16b, v1.16b, v2.16b, v3.16b
\trax1 v0.2d, v1.2d, v2.2d
\tld1 {v0.16b, v1.16b}, [x0]
\tadd x0, x1, x2
\tmov v0.16b, v1.16b
\tret
"""


def _objdump_class(insn):
    """Class of one disassembled instruction ("aese.16b\tv0, v1" or "aese\tv0.16b, v1.16b"), or None."""
    mnem = insn.split()[0].split(".")[0].lower()
    if mnem in ("aese", "aesd", "aesmc", "aesimc"):
        return "aes"
    for c in ("sha1", "sha256", "sha512"):
        if mnem.startswith(c):
            return c
    if mnem in ("pmull", "pmull2") and "1q" in insn:
        return "pmull"
    return None


def self_test(clang):
    fails = [f"{w:#010x}: decoder {classify(w)}, want {c}" for w, c in KNOWN if classify(w) != c]
    if not clang:
        print(f"macho_insn self-test: {len(KNOWN)} known words (no clang: object check skipped), {len(fails)} failures")
        return fails
    objdump = shutil.which("llvm-objdump", path=os.path.dirname(clang)) or shutil.which("llvm-objdump") \
        or shutil.which("objdump")
    with tempfile.TemporaryDirectory() as t:
        src, obj = os.path.join(t, "t.s"), os.path.join(t, "t.o")
        with open(src, "w") as f:
            f.write(SELF_TEST_ASM)
        subprocess.run([clang, "--target=arm64-apple-macos11", "-mcpu=apple-m1", "-c", src, "-o", obj], check=True)
        words = _parse(obj)[1]
        if [w for _, w in words] != [w for w, _ in KNOWN]:
            fails.append("the assembled object's words differ from KNOWN")
        r = scan(obj)
        for c in CLASSES:
            want = sum(1 for _, k in KNOWN if k == c)
            if r[c] != want:
                fails.append(f"assembled object: {c}={r[c]}, want {want}")
        dis = subprocess.run([objdump, "-d", "--no-show-raw-insn", obj], check=True, capture_output=True,
                             text=True).stdout
        by_addr = dict(words)
        checked = 0
        for line in dis.splitlines():
            head, _, insn = line.partition(":")
            try:
                addr = int(head.strip(), 16)
            except ValueError:
                continue
            if addr not in by_addr or not insn.strip():
                continue
            checked += 1
            if classify(by_addr[addr]) != _objdump_class(insn):
                fails.append(f"{addr:#x} {by_addr[addr]:#010x}: decoder {classify(by_addr[addr])}, objdump {insn.strip()!r}")
        if checked != len(words):
            fails.append(f"{os.path.basename(objdump)} listed {checked} of {len(words)} words")
    print(f"macho_insn self-test: {len(KNOWN)} known words, {len(words)} assembled words checked against "
          f"{objdump}, {len(fails)} failures")
    return fails


def main(argv):
    if argv[:1] == ["--self-test"]:
        clang = argv[2] if argv[1:2] == ["--clang"] and len(argv) > 2 else os.environ.get("VMM_CLANG")
        fails = self_test(clang)
        for f in fails:
            print("FAIL", f)
        return 1 if fails else 0
    as_json = argv[:1] == ["--json"]
    paths = argv[1:] if as_json else argv
    if not paths or any(p.startswith("-") for p in paths):
        print(__doc__, file=sys.stderr)
        return 2
    out, status = {}, 0
    for p in paths:
        try:
            out[p] = scan(p)
        except (OSError, ValueError, struct.error) as e:
            print(f"{p}: {e}", file=sys.stderr)
            status = 1
    if as_json:
        print(json.dumps(out, indent=1, sort_keys=True))
    else:
        for p, r in out.items():
            print(p, " ".join(f"{k}={r[k]}" for k in FIELDS))
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
