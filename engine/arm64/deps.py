#!/usr/bin/env python3
"""Fetch and offline-prepare pinned arm64 deps (Homebrew bottles + upstream FreeType; Python 3.9+, stdlib only)."""

from __future__ import annotations
import hashlib
import io
import lzma
import os
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ENGINE_DIR = Path(__file__).resolve().parents[1]
GHCR, AUTH, VER_MARK = "https://ghcr.io/v2/homebrew/core", "Authorization: Bearer QQ==", " (compatibility version "
PAGE, MAX_BYTES, NOFOLLOW = 4096, 32 << 20, getattr(os, "O_NOFOLLOW", 0)
PIN_RE, SIG_RE = (
    re.compile(r"^([0-9a-f]{64})  ([^/\s]+)$"),
    re.compile(r"cmd LC_CODE_SIGNATURE\s+cmdsize \d+\s+dataoff (\d+)\s+datasize (\d+)"),
)

FT_NAME, FT_VER, FT_DYLIB = "freetype", "2.15.0", "libfreetype.6.dylib"
FT_SHA = "93cd47eb719c325107f2d3cf087d06299e944c3b48a40b55537302304dea1dd5"
FT_URL = f"https://download.savannah.gnu.org/releases/freetype/{FT_NAME}-{FT_VER}.tar.xz"
FT_OPT_REL = "include/freetype/config/ftoption.h"
FT_SRCS = tuple(
    """
    src/autofit/autofit.c src/base/ftbase.c src/base/ftbbox.c src/base/ftbdf.c
    src/base/ftbitmap.c src/base/ftcid.c src/base/ftfstype.c src/base/ftgasp.c
    src/base/ftglyph.c src/base/ftgxval.c src/base/ftinit.c src/base/ftmm.c
    src/base/ftotval.c src/base/ftpatent.c src/base/ftpfr.c src/base/ftstroke.c
    src/base/ftsynth.c src/base/fttype1.c src/base/ftwinfnt.c src/bdf/bdf.c
    src/bzip2/ftbzip2.c src/cache/ftcache.c src/cff/cff.c src/cid/type1cid.c
    src/gzip/ftgzip.c src/hvf/hvf.c src/lzw/ftlzw.c src/pcf/pcf.c src/pfr/pfr.c
    src/psaux/psaux.c src/pshinter/pshinter.c src/psnames/psnames.c
    src/raster/raster.c src/sdf/sdf.c src/sfnt/sfnt.c src/smooth/smooth.c
    src/svg/svg.c src/truetype/truetype.c src/type1/type1.c src/type42/type42.c
    src/winfonts/winfnt.c src/base/ftsystem.c src/base/ftdebug.c
    """.split()
)

# (formula, version, archive_sha256, dylibs[(leaf, member) or leaf], header_subdir)
BOTTLES = (
    (
        "gettext",
        "1.0",
        "f9ea4eed738746ea4150a4f83e8dd11ca21ca3de5bb113995c25eec409bb5749",
        ("libintl.8.dylib",),
        None,
    ),
    (
        "gmp",
        "6.3.0",
        "78e4f40cba6419cf7e2d81e9c945d1e93744511bd5230bdfac1b69ed894914b4",
        ("libgmp.10.dylib",),
        None,
    ),
    (
        "gnutls",
        "3.8.14",
        "0f91625c5ac8e6d4542de6eb8b484fa78074dc9b23c01afa7471cd08f2d9791f",
        ("libgnutls.30.dylib",),
        "gnutls",
    ),
    (
        "libidn2",
        "2.3.8",
        "6c578e128c82759e211298ae9b004c83844c2626c074f5cf4950402399bdb8f1",
        ("libidn2.0.dylib",),
        None,
    ),
    (
        "libpng",
        "1.6.59",
        "7e04225ac0bc048d2b12c603f678e5fa36459909812f2f1306dbd97af337cdec",
        ("libpng16.16.dylib",),
        "libpng16",
    ),
    (
        "libtasn1",
        "4.21.0",
        "2dceab4bf93738bd4f3efd9063a5cf60ccd96e5b0e5a3ac9fca508e42b5f3336",
        ("libtasn1.6.dylib",),
        None,
    ),
    (
        "libunistring",
        "1.5",
        "5001abe192babcfaf0f97ad322e2e59958d0d991de3da9f2e941b24924b8a2b8",
        ("libunistring.5.dylib",),
        None,
    ),
    (
        "nettle",
        "4.0",
        "01050aa13ce3825fc1b81f1a3c5994a165301b9d5223a9fb9015d122bde5ca3e",
        (("libhogweed.7.dylib", "libhogweed.7.0.dylib"), ("libnettle.9.dylib", "libnettle.9.0.dylib")),
        None,
    ),
    (
        "p11-kit",
        "0.26.6",
        "5d529f086a87a2d2e6dc22b48e43502943cbd900bc2e3350a32b1337078eabb2",
        ("libp11-kit.0.dylib",),
        None,
    ),
)


class DepsError(RuntimeError):
    pass


def check(ok: bool, msg: str) -> None:
    if not ok:
        raise DepsError(msg)


def sha256(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def run(argv: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> str:
    p = subprocess.run(argv, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    check(p.returncode == 0, f"{argv[0]} exited {p.returncode}: {(p.stderr or p.stdout).strip()}")
    return p.stdout


def read_reg(path: Path, limit: int = MAX_BYTES) -> bytes:
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | NOFOLLOW), "rb") as f:
        st = os.fstat(f.fileno())
        check(stat.S_ISREG(st.st_mode) and st.st_size <= limit, f"not a regular file within limit: {path}")
        data = f.read(limit + 1)
    check(len(data) <= limit, f"file exceeds limit: {path}")
    return data


def write_reg(path: Path, data: bytes, replace: bool = False) -> None:
    fd, tmp = (
        tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
        if replace
        else (os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | NOFOLLOW, 0o644), None)
    )
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            os.fchmod(f.fileno(), 0o644)
        if tmp:
            os.replace(tmp, path)
    except BaseException:
        if tmp:
            Path(tmp).unlink(missing_ok=True)
        raise


def load_pins() -> dict[str, str]:
    pins: dict[str, str] = {}
    for name in ("deps-arm64.sha256", "deps-arm64-extra.sha256"):
        for line in read_reg(ENGINE_DIR / name, 1 << 20).decode("utf-8").splitlines():
            if not line or line.startswith("#"):
                continue
            match = PIN_RE.fullmatch(line)
            check(match and match[2] not in pins, f"{name}: bad/duplicate pin: {line!r}")
            pins[match[2]] = match[1]
    want = {s[0] if isinstance(s, tuple) else s for b in BOTTLES for s in b[3]} | {FT_DYLIB}
    check(set(pins) == want, f"pin set mismatch: {sorted(want ^ set(pins))}")
    return pins


def sig_range(path: Path, nbytes: int) -> tuple[int, int]:
    m = SIG_RE.findall(run(["/usr/bin/otool", "-l", str(path)]))
    off, size = (int(m[0][0]), int(m[0][1])) if len(m) == 1 else (-1, -1)
    check(off >= PAGE and size >= 32 and off + size <= nbytes, f"{path.name}: invalid LC_CODE_SIGNATURE")
    return off, size


def read_tar(tf: tarfile.TarFile, m: tarfile.TarInfo) -> bytes:
    fh = tf.extractfile(m)
    data = fh.read() if fh else None
    check(data is not None and len(data) == m.size, f"truncated tar member: {m.name}")
    return data


def pour_dylib(orig: bytes, dest: Path, leaf: str, want: str) -> None:
    # Reproduce Homebrew's single-page ad-hoc pour: rewrite placeholders in page 0, patch page-0 digest in LC_CODE_SIGNATURE.
    check(len(orig) > PAGE, f"{leaf}: dylib too small")
    write_reg(dest, orig)
    orig_sig = sig_range(dest, len(orig))
    lines = run(["/usr/bin/otool", "-L", str(dest)]).splitlines()
    names = [line[1:].rsplit(VER_MARK, 1)[0] for line in lines[1:] if line.startswith("\t") and VER_MARK in line]
    check(
        len(lines) >= 2 and lines[0] == f"{dest}:" and len(names) == len(lines) - 1 and all(names),
        f"{leaf}: bad otool -L",
    )

    def reloc(s):
        return s.replace("@@HOMEBREW_CELLAR@@", "/opt/homebrew/Cellar").replace(
            "@@HOMEBREW_PREFIX@@", "/opt/homebrew"
        )

    cmd = ["/usr/bin/install_name_tool"] + (["-id", reloc(names[0])] if reloc(names[0]) != names[0] else [])
    cmd += [x for lk in dict.fromkeys(names[1:]) if reloc(lk) != lk for x in ("-change", lk, reloc(lk))]
    check(
        len(cmd) > 1 and not any("@@HOMEBREW_" in reloc(n) for n in names),
        f"{leaf}: missing/unsupported placeholder",
    )
    run(cmd + [str(dest)])
    patched = read_reg(dest)
    check(
        len(patched) == len(orig) and patched[:PAGE] != orig[:PAGE] and patched[PAGE:] == orig[PAGE:],
        f"{leaf}: pour must modify only page 0",
    )
    off, size = sig_range(dest, len(patched))
    old_h, new_h = hashlib.sha256(orig[:PAGE]).digest(), hashlib.sha256(patched[:PAGE]).digest()
    pos = patched.find(old_h)
    check(
        (off, size) == orig_sig
        and old_h != new_h
        and pos >= 0
        and patched.find(old_h, pos + 1) == -1
        and off <= pos
        and pos + 32 <= off + size,
        f"{leaf}: invalid/non-unique page-0 digest",
    )
    final = patched[:pos] + new_h + patched[pos + 32 :]
    check(sha256(final) == want, f"{leaf}: post-pour SHA-256 mismatch")
    write_reg(dest, final, replace=True)
    check(sha256(read_reg(dest)) == want, f"{leaf}: on-disk SHA-256 mismatch")
    run(["/usr/bin/codesign", "-v", "--strict", str(dest)])


def safe_tar_name(m: tarfile.TarInfo, label: str) -> str | None:
    if m.isdir() and m.name in (".", "./"):
        return None
    n = m.name[2:] if m.name.startswith("./") else m.name
    n = n[:-1] if m.isdir() and n.endswith("/") else n
    check(
        "\x00" not in m.name
        and "\\" not in m.name
        and not m.name.startswith("/")
        and not any(p in ("", ".", "..") for p in n.split("/")),
        f"{label}: unsafe tar path {m.name!r}",
    )
    return n


def extract_bottle(b: tuple, raw: bytes, inc_dir: Path, lib_dir: Path, pins: dict[str, str]) -> None:
    formula, ver, _sha, specs, hdr = b
    targets = {
        f"{formula}/{ver}/lib/{s[1] if isinstance(s, tuple) else s}": (s[0] if isinstance(s, tuple) else s)
        for s in specs
    }
    hpre, hroot = (f"{formula}/{ver}/include/{hdr}", inc_dir / hdr) if hdr else (None, None)
    if hroot:
        hroot.mkdir(mode=0o755)
    found, seen_hdr = {}, set()
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as tf:
        for m in tf.getmembers():
            n = safe_tar_name(m, formula)
            if not n:
                continue
            if n in targets:
                leaf = targets[n]
                check(leaf not in found and m.isreg() and 0 < m.size <= MAX_BYTES, f"{formula}: bad dylib {n}")
                found[leaf] = read_tar(tf, m)
            elif hpre and hroot and (n == hpre or n.startswith(hpre + "/")):
                rel = n[len(hpre) + 1 :]
                if m.isdir() and rel:
                    (hroot / rel).mkdir(parents=True, mode=0o755, exist_ok=True)
                elif not m.isdir():
                    check(
                        n != hpre and m.isreg() and rel not in seen_hdr and 0 <= m.size <= MAX_BYTES,
                        f"{formula}: refused header {n}",
                    )
                    dst = hroot / rel
                    dst.parent.mkdir(parents=True, mode=0o755, exist_ok=True)
                    write_reg(dst, read_tar(tf, m))
                    seen_hdr.add(rel)
    check(
        set(found) == set(targets.values()) and (not hpre or bool(seen_hdr)),
        f"{formula}: missing dylib or headers",
    )
    for leaf, data in found.items():
        pour_dylib(data, lib_dir / leaf, leaf, pins[leaf])


def build_freetype(raw: bytes, work_parent: Path, inc_dir: Path, lib_dir: Path, want: str) -> None:
    prefix = f"{FT_NAME}-{FT_VER}/"
    roots, allowed = (f"{prefix}src", f"{prefix}include"), (f"{prefix}src/", f"{prefix}include/")
    with tempfile.TemporaryDirectory(prefix=".ft-build.", dir=work_parent) as ft_tmp:
        ft_dir, seen = Path(ft_tmp), set()
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:xz") as tf:
            for m in tf.getmembers():
                n = safe_tar_name(m, FT_NAME)
                if not n:
                    continue
                if n in roots:
                    check(m.isdir(), f"{FT_NAME}: non-dir root {n}")
                    continue
                if not n.startswith(allowed):
                    continue
                rel = n[len(prefix) :]
                if m.isdir():
                    (ft_dir / rel).mkdir(parents=True, mode=0o755, exist_ok=True)
                else:
                    check(m.isreg() and rel not in seen and 0 <= m.size <= MAX_BYTES, f"{FT_NAME}: refused member {n}")
                    dst = ft_dir / rel
                    dst.parent.mkdir(parents=True, mode=0o755, exist_ok=True)
                    write_reg(dst, read_tar(tf, m))
                    seen.add(rel)
        check(
            all(s in seen for s in FT_SRCS) and FT_OPT_REL in seen and "include/ft2build.h" in seen,
            f"{FT_NAME}: missing source or header",
        )
        opt_path = ft_dir / FT_OPT_REL
        ftopt = read_reg(opt_path).decode("utf-8")
        for opt in ("FT_CONFIG_OPTION_SYSTEM_ZLIB", "FT_CONFIG_OPTION_USE_BZIP2", "FT_CONFIG_OPTION_USE_PNG"):
            old = f"/* #define {opt} */"
            check(ftopt.count(old) == 1, f"{FT_NAME}: missing/duplicate {opt} switch")
            ftopt = ftopt.replace(old, f"#define {opt}", 1)
        for off in (
            "FT_CONFIG_OPTION_USE_BROTLI",
            "FT_CONFIG_OPTION_HVF",
            "FT_CONFIG_OPTION_USE_HARFBUZZ",
            "FT_CONFIG_OPTION_USE_HARFBUZZ_DYNAMIC",
        ):
            check(not re.search(rf"^\s*#\s*define\s+{off}\b", ftopt, re.M), f"{FT_NAME}: unexpected enabled {off}")
        write_reg(opt_path, ftopt.encode("utf-8"), replace=True)
        run(
            [
                "/usr/bin/clang",
                "-dynamiclib",
                "-arch",
                "arm64",
                "-mmacosx-version-min=27.0",
                "-O2",
                "-fvisibility=hidden",
                "-DFT2_BUILD_LIBRARY",
                "-Iinclude",
                f"-I{inc_dir / 'libpng16'}",
                *FT_SRCS,
                "-lz",
                "-lbz2",
                str(lib_dir / "libpng16.16.dylib"),
                f"-Wl,-install_name,@rpath/{FT_DYLIB}",
                "-Wl,-current_version,27.7,-compatibility_version,27",
                "-o",
                FT_DYLIB,
            ],
            cwd=ft_dir,
            env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
        )
        built = ft_dir / FT_DYLIB
        actual = sha256(read_reg(built))
        if actual != want:
            sys.stderr.write(
                f"deps.py: note: {FT_DYLIB} is built from the pinned source, but differs from our own build"
                " (another Apple clang or macOS SDK; see engine/deps-arm64-extra.sha256)\n"
            )
        syms = set(run(["/usr/bin/nm", "-gUj", str(built)]).splitlines())
        check(
            {"_FT_Init_FreeType", "_FT_New_Face", "_FT_Load_Glyph", "_FT_Done_FreeType"} <= syms,
            f"{FT_DYLIB}: missing exported symbols",
        )
        os.chmod(built, 0o644)
        run(["/usr/bin/codesign", "-v", "--strict", str(built)])
        os.replace(built, lib_dir / FT_DYLIB)
        os.rename(ft_dir / "include", inc_dir / "freetype2")


def cmd_fetch(cache_arg: str) -> int:
    cache = Path(os.path.abspath(cache_arg))
    check(
        not cache.is_symlink() and (not cache.exists() or cache.is_dir()),
        f"CACHE must be a real directory: {cache}",
    )
    cache.mkdir(parents=True, mode=0o700, exist_ok=True)
    items = [
        (f"{formula}.tar.gz", ver, digest, f"{GHCR}/{formula}/blobs/sha256:{digest}", ("-H", AUTH))
        for formula, ver, digest, _specs, _hdr in BOTTLES
    ] + [(f"{FT_NAME}.tar.xz", FT_VER, FT_SHA, FT_URL, ())]
    for fname, ver, digest, url, hdrs in items:
        dest = cache / fname
        check(not dest.is_symlink(), f"symlink cache entry: {dest}")
        if dest.exists() and sha256(read_reg(dest)) == digest:
            print(f"cached  {dest.name} ({ver})")
            continue
        fd, tmp = tempfile.mkstemp(prefix=f".{dest.name}.", suffix=".part", dir=cache)
        os.close(fd)
        try:
            run(
                [
                    "/usr/bin/curl",
                    "-q",
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "--max-time",
                    "120",
                    *hdrs,
                    "-o",
                    tmp,
                    "--",
                    url,
                ]
            )
            check(sha256(read_reg(Path(tmp))) == digest, f"{dest.name}: downloaded SHA-256 mismatch")
            os.chmod(tmp, 0o644)
            os.replace(tmp, dest)
            print(f"fetched {dest.name} ({ver})")
        except BaseException:
            Path(tmp).unlink(missing_ok=True)
            raise
    return 0


def cmd_prepare(cache_arg: str, out_arg: str) -> int:
    cache, out = Path(os.path.abspath(cache_arg)), Path(os.path.abspath(out_arg))
    check(
        cache.is_dir() and not out.exists() and not out.is_symlink() and out.parent.is_dir(),
        f"invalid CACHE or existing/invalid OUT: {out}",
    )
    pins = load_pins()
    with tempfile.TemporaryDirectory(prefix=".deps-stage.", dir=out.parent) as tmp:
        inc_dir, lib_dir = Path(tmp) / "include", Path(tmp) / "lib"
        inc_dir.mkdir()
        lib_dir.mkdir()
        for bottle in BOTTLES:
            archive = cache / f"{bottle[0]}.tar.gz"
            raw = read_reg(archive)
            check(sha256(raw) == bottle[2], f"{archive}: archive SHA-256 mismatch")
            extract_bottle(bottle, raw, inc_dir, lib_dir, pins)
        ft_archive = cache / f"{FT_NAME}.tar.xz"
        ft_raw = read_reg(ft_archive)
        check(sha256(ft_raw) == FT_SHA, f"{ft_archive}: archive SHA-256 mismatch")
        build_freetype(ft_raw, Path(tmp), inc_dir, lib_dir, pins[FT_DYLIB])
        out.mkdir(mode=0o700)
        os.rename(inc_dir, out / "include")
        os.rename(lib_dir, out / "lib")
    print(f"prepared {len(pins)} dylibs and headers (gnutls, libpng16, freetype2) in {out}")
    return 0


def main(argv: list[str]) -> int:
    if len(argv) == 2 and argv[0] == "fetch":
        return cmd_fetch(argv[1])
    if len(argv) == 3 and argv[0] == "prepare":
        return cmd_prepare(argv[1], argv[2])
    sys.stderr.write("Usage:\n  deps.py fetch CACHE\n  deps.py prepare CACHE OUT\n")
    return 2


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (DepsError, OSError, tarfile.TarError, lzma.LZMAError) as err:
        sys.stderr.write(f"deps.py: error: {err}\n")
        sys.exit(1)
