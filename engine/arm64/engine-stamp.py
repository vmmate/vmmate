#!/usr/bin/env python3 -I
"""Record and verify release identity stamps for native arm64 VMMate engines.

Each engine writer records the files it installs into
<Wine.app>/Contents/Resources/vmmate-engine-stamp.json together with its source commit,
working-tree cleanliness, build flags, cargo input closure, patch series digest, linked
static libraries, and pinned third-party inputs. scripts/package.sh runs `check` before
staging so a lane engine, a stale component, a swapped binary, or a missing canary cannot
slip into a release bundle.

Subcommands:
  record <Wine.app> --component NAME --root REPO [options] [FILES...]
  check <Wine.app> --root REPO --freeze SHA --mode release|dev [--canary FILE] [--wow64]
  series-digest (--engine-dir DIR | --patched DIR)
  hash FILE
  dir-hash DIR
  configure-deps-check --work WORKDIR --build BUILDDIR
  --self-test
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
from typing import Any, Dict, List, Optional, Sequence, Set, Tuple

STAMP_SCHEMA = 1
STAMP_FILENAME = "vmmate-engine-stamp.json"
ENGINE_JSON_FILENAME = "vmmate-engine.json"

# Mach-O magic numbers and load-command constants parsed directly with struct so signing
# changes do not perturb content hashes and unsigned binaries hash raw without codesign.
MH_MAGIC_64 = 0xFEEDFACF
MH_MAGIC_32 = 0xFEEDFACE
MH_CIGAM_32 = 0xCEFAEDFE
MH_CIGAM_64 = 0xCFFAEDFE
FAT_MAGIC = 0xCAFEBABE
LC_SEGMENT_64 = 0x19
LC_CODE_SIGNATURE = 0x1D
MAX_MACHO_READ_BYTES = 512 * 1024 * 1024
MAX_FAT_ARCH = 64
MAX_FAT_ALIGN = 30
VALID_SLICE_MAGICS = (MH_MAGIC_32, MH_CIGAM_32, MH_MAGIC_64, MH_CIGAM_64)

# Paths always included in a component's input_paths so engine scripts, PGO profiles, and
# Cargo workspace configuration changes trigger a freshness check.
BASE_INPUT_PATHS = (
    "engine",
    "profiles/pgo",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".cargo",
    "third_party",
)

# Case-insensitive lane/temp marker names refused unconditionally in both release and dev.
MARKER_EXACT_NAMES = frozenset(
    {
        "note-lane.txt",
        "vmmate-lane-engine.txt",
        "snap-ok",
        "gstreamer-oracle",
    }
)
MARKER_SUFFIX = ".moved-to-x9.txt"

ALLOWED_ENGINE_ROOT_ENTRIES = frozenset({"Wine.app", ".DS_Store"})
ALLOWED_WINE_APP_ENTRIES = frozenset({"Contents", ".DS_Store"})
ALLOWED_CONTENTS_ENTRIES = frozenset({"Resources", ".DS_Store"})
ALLOWED_RESOURCES_ENTRIES = frozenset(
    {
        "wine",
        "vmmate-engine.json",
        "BUILD",
        "vmmate-engine-stamp.json",
        "NOTICES",
        ".DS_Store",
    }
)

KNOWN_COMPONENTS = frozenset(
    {
        "wine-install",
        "wine-install-sign",
        "deps",
        "carriers",
        "xtajit-x64",
        "xtajit-wow",
        "winemagic",
        "media",
        "ffmpeg",
        "ffmpeg-glue",
        "audio",
        "loader",
        "pgo-gen",
    }
)
DISALLOWED_COMPONENTS = frozenset({"pgo-gen"})
ENGINE_JSON_WRITERS = frozenset({"wine-install", "carriers"})
MAX_SYMLINK_HOPS = 40

FFMPEG_LEAVES = (
    "libavcodec.61.dylib",
    "libavformat.61.dylib",
    "libavutil.59.dylib",
    "libswresample.5.dylib",
)
FFMPEG_PIN_REL = "engine/media/ffmpeg/build.sh"
FFMPEG_RECIPE_FILES = (
    "engine/macos-floor.sh",
    "engine/media/ffmpeg/build.sh",
    "engine/media/ffmpeg/decoder-gate.sh",
    "engine/media/ffmpeg/decoder_gate.c",
    "engine/media/ffmpeg/ffmpeg-release-key.asc",
    "engine/media/ffmpeg/licence-gate.sh",
)
FFMPEG_RECEIPT_SCHEMA = 2
FFMPEG_SHA256_RE = re.compile(r"^SHA256=([0-9a-f]{64})(?:\s|#|$)")
FFMPEG_VERSION_RE = re.compile(r"^VERSION=([^\s:]+)$", re.M)
FFMPEG_PIN_SHA_RE = re.compile(r"^SHA256=([0-9a-f]{64})$", re.M)
FFMPEG_FLAGS_RE = re.compile(r"^FLAGS=\(([^)]*)\)", re.M | re.S)
MACOS_FLOOR_RE = re.compile(r"^MACOS_FLOOR=([^\s#]+)$", re.M)
BUILD_NUM_RE = re.compile(r"^[0-9]+$")
MAX_MAKEFILE_BYTES = 128 * 1024 * 1024
TEB_TSD_BYTES_RE = re.compile(rb"(?:^|\s)-D\s*WINE_ARM64_TEB_TSD(?:=|\s|$)")
FROZEN_PE_MARCH = "armv8.4-a+norcpc"
CH1_HASH_RE = re.compile(r"^ch1:[0-9a-f]{64}$")

FORBIDDEN_NONEMPTY_FLAGS = (
    "VMM_LANE_PATCHES",
    "VMM_TEB_TSD",
    "VMM_OWN_CRYPTO",
    "VMM_UNVERIFIED_BUILD",
    "VMMATE_CUSTOM_PGO",
    "VMM_DROP_NATIVE",
    "VMM_ENV_OVERRIDES",
)

LOADER_PRUNE_EXACT = frozenset(
    {
        "bin/wine",
        "lib/wine/aarch64-unix/wine",
        "lib/wine/aarch64-unix/wine-low",
        "lib/wine/aarch64-unix/wine-game",
        "lib/wine/aarch64-unix/wine-low-game",
    }
)
LOADER_PRUNE_PREFIXES = (
    "lib/wine/aarch64-unix/wine.app/",
    "lib/wine/aarch64-unix/wine-low.app/",
    "lib/wine/aarch64-unix/wine-game.app/",
    "lib/wine/aarch64-unix/wine-low-game.app/",
)

# Critical Wine make outputs bound by content_hash from make -> install -> wine-install evidence.
# Tuple: (product_key, build_rel, installed_rel_or_None, wow64_only)
WINE_PRODUCT_SPECS: Tuple[Tuple[str, str, Optional[str], bool], ...] = (
    ("ntdll.so", "dlls/ntdll/ntdll.so", "lib/wine/aarch64-unix/ntdll.so", False),
    ("ntdll.dll-aarch64", "dlls/ntdll/aarch64-windows/ntdll.dll", "lib/wine/aarch64-windows/ntdll.dll", False),
    ("ntdll.dll-i386", "dlls/ntdll/i386-windows/ntdll.dll", "lib/wine/i386-windows/ntdll.dll", True),
    ("winevulkan.so", "dlls/winevulkan/winevulkan.so", "lib/wine/aarch64-unix/winevulkan.so", False),
    ("winevulkan.dll-aarch64", "dlls/winevulkan/aarch64-windows/winevulkan.dll", "lib/wine/aarch64-windows/winevulkan.dll", False),
    ("winevulkan.dll-i386", "dlls/winevulkan/i386-windows/winevulkan.dll", "lib/wine/i386-windows/winevulkan.dll", True),
    ("wineserver", "server/wineserver", "bin/wineserver", False),
    ("loader-wine", "loader/wine", "lib/wine/aarch64-unix/wine", False),
    ("loader-wine-low", "loader/wine-low", None, False),
    ("dnsapi.so", "dlls/dnsapi/dnsapi.so", "lib/wine/aarch64-unix/dnsapi_wine.so", False),
    ("dnsapi.dll-aarch64", "dlls/dnsapi/aarch64-windows/dnsapi.dll", "lib/wine/aarch64-windows/dnsapi.dll", False),
    ("dnsapi.dll-i386", "dlls/dnsapi/i386-windows/dnsapi.dll", "lib/wine/i386-windows/dnsapi.dll", True),
    ("winecoreaudio.so", "dlls/winecoreaudio.drv/winecoreaudio.so", "lib/wine/aarch64-unix/winecoreaudio.so", False),
    ("winecoreaudio.drv-aarch64", "dlls/winecoreaudio.drv/aarch64-windows/winecoreaudio.drv", "lib/wine/aarch64-windows/winecoreaudio.drv", False),
    ("winecoreaudio.drv-i386", "dlls/winecoreaudio.drv/i386-windows/winecoreaudio.drv", "lib/wine/i386-windows/winecoreaudio.drv", True),
    ("winedmo.so", "dlls/winedmo/winedmo.so", "lib/wine/aarch64-unix/winedmo.so", False),
    ("winedmo.dll-aarch64", "dlls/winedmo/aarch64-windows/winedmo.dll", "lib/wine/aarch64-windows/winedmo.dll", False),
    ("winedmo.dll-i386", "dlls/winedmo/i386-windows/winedmo.dll", "lib/wine/i386-windows/winedmo.dll", True),
)
WINE_PRODUCT_KEYS = frozenset(k for k, _, _, _ in WINE_PRODUCT_SPECS)

RUST_ENV_SET_EMPTY_EXACT = frozenset(
    {
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    }
)
RUST_ENV_OVERRIDE_EXACT = frozenset(
    {
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_OUT_DIR",
        "CARGO_BUILD_ARTIFACT_DIR",
        "RUSTUP_TOOLCHAIN",
    }
)
MAKE_ENV_OVERRIDE_EXACT = frozenset(
    {
        "MAKEFLAGS",
        "GNUMAKEFLAGS",
        "MFLAGS",
    }
)
C_ENV_OVERRIDE_EXACT = frozenset(
    {
        "CC",
        "CXX",
        "CFLAGS",
        "CXXFLAGS",
        "CPPFLAGS",
        "LDFLAGS",
        "EXTRACFLAGS",
        "aarch64_CC",
        "arm64ec_CC",
        "i386_CC",
        "x86_64_CC",
        "aarch64_CFLAGS",
        "arm64ec_CFLAGS",
        "i386_CFLAGS",
        "x86_64_CFLAGS",
        "aarch64_LDFLAGS",
        "arm64ec_LDFLAGS",
        "i386_LDFLAGS",
        "x86_64_LDFLAGS",
    }
)
C_MAKE_ENV_OVERRIDE_EXACT = C_ENV_OVERRIDE_EXACT | MAKE_ENV_OVERRIDE_EXACT

LOADED_SET: Dict[str, Tuple[str, ...]] = {
    "lib/wine/aarch64-windows/vmmate_x64.dll": ("xtajit-x64",),
    "lib/wine/aarch64-unix/vmmate_x64.so": ("xtajit-x64",),
    "lib/wine/aarch64-windows/xtajit64.dll": ("wine-install",),
    "lib/wine/aarch64-windows/xtajit.dll": ("xtajit-wow",),
    "lib/wine/aarch64-unix/xtajit.so": ("xtajit-wow",),
    "lib/wine/aarch64-unix/vmmate_ndll_wine.so": ("xtajit-wow",),
    "lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib": ("xtajit-wow",),
    "lib/wine/aarch64-unix/libvmmate_display.dylib": ("winemagic",),
    "lib/wine/aarch64-unix/vmmate-gpu-host": ("winemagic",),
    "lib/wine/aarch64-unix/winemagic.so": ("winemagic",),
    "lib/wine/aarch64-windows/winemagic.drv": ("winemagic",),
    "lib/wine/aarch64-unix/ntdll.so": ("wine-install",),
    "lib/wine/aarch64-unix/dnsapi.so": ("wine-install",),
    "lib/wine/aarch64-windows/ntdll.dll": ("wine-install",),
    "bin/wineserver": ("wine-install",),
    "bin/vmmate-server": ("wine-install",),
}

LOADED_SET_WOW64: Dict[str, Tuple[str, ...]] = {
    "lib/wine/i386-windows/ntdll.dll": ("wine-install",),
    "lib/wine/i386-windows/winemagic.drv": ("winemagic",),
}

REQUIRED_NTMEM_LINKED = (
    "lib/wine/aarch64-unix/ntdll.so",
    "bin/wineserver",
)

REQUIRED_NTDLL_LINKED_AARCH64 = (
    "libvmmate_rtlsync-aarch64.a",
    "libvmmate_rtlsync-arm64ec.a",
    "libvmmate_heap-aarch64.a",
    "libvmmate_heap-arm64ec.a",
)

REQUIRED_NTDLL_LINKED_I386 = (
    "libvmmate_rtlsync-i386.a",
    "libvmmate_heap-i386.a",
)

INF_SECTION_RE = re.compile(r"^\s*\[([^\]]+)\]\s*(?:;.*)?$")
WOW64_INF_KEY_RE = re.compile(
    r'^\s*HKLM\s*,\s*"?Software\\Microsoft\\Wow64\\(amd64|x86)"?\s*,\s*(?:"")?\s*,',
    re.IGNORECASE,
)
WOW64_INF_RE = re.compile(
    r'^\s*HKLM\s*,\s*"?Software\\Microsoft\\Wow64\\(amd64|x86)"?\s*,\s*(?:"")?\s*,\s*[^,]*,\s*(?:"([^"]+)"|([^\s,;]+))\s*(?:;.*)?$',
    re.IGNORECASE,
)
EXPECTED_WOW64_INF: Dict[str, Tuple[str, str]] = {
    "amd64": ("vmmate_x64.dll", "xtajit-x64"),
    "x86": ("xtajit.dll", "xtajit-wow"),
}
HEX_COMMIT_RE = re.compile(r"^[0-9a-fA-F]{4,64}$")
SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")

MAX_REPORTED_PER_KIND = 20
MAX_REPORTED_DIFF_PATHS = 10


def _open_nofollow_ro(path: str) -> int:
    """Open a regular file read-only without following symlinks on the final component."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError("not a regular file: {}".format(path))
        return fd
    except Exception:
        os.close(fd)
        raise


def _sha256_fd(fd: int) -> str:
    """Stream-hash an open file descriptor from its current offset."""
    h = hashlib.sha256()
    while True:
        chunk = os.read(fd, 1024 * 1024)
        if not chunk:
            break
        h.update(chunk)
    return h.hexdigest()


def _read_bytes_nofollow(path: str) -> bytes:
    """Read a regular file's bytes without following symlinks on the final component."""
    fd = _open_nofollow_ro(path)
    try:
        fh = os.fdopen(fd, "rb")
    except Exception:
        os.close(fd)
        raise
    with fh:
        return fh.read()


def _read_text_nofollow(
    path: str, errors: str = "strict", max_bytes: Optional[int] = None
) -> str:
    """Read a regular file as UTF-8 text without following symlinks on the final component."""
    fd = _open_nofollow_ro(path)
    if max_bytes is not None:
        try:
            if os.fstat(fd).st_size > max_bytes:
                raise ValueError("file exceeds {} bytes: {}".format(max_bytes, path))
            chunks: List[bytes] = []
            total = 0
            while True:
                chunk = os.read(fd, 65536)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise ValueError("file exceeds {} bytes: {}".format(max_bytes, path))
                chunks.append(chunk)
            return b"".join(chunks).decode("utf-8", errors=errors)
        finally:
            os.close(fd)
    try:
        fh = os.fdopen(fd, "r", encoding="utf-8", errors=errors)
    except Exception:
        os.close(fd)
        raise
    with fh:
        return fh.read()


def sha256_raw_file(path: str) -> str:
    """Return the raw sha256 hex digest of a regular file without following symlinks."""
    fd = _open_nofollow_ro(path)
    try:
        return _sha256_fd(fd)
    finally:
        os.close(fd)


def _hash_macho_thin_bytes(buf: bytes) -> str:
    """Hash a thin 64-bit LE Mach-O after stripping LC_CODE_SIGNATURE and __LINKEDIT sizes.

    Unsigned binaries and any malformed or out-of-bounds header fall back to sha256 of the
    raw bytes so untrusted inputs can never trigger unbounded loops or out-of-range slices.
    """
    n = len(buf)
    if n < 32:
        return hashlib.sha256(buf).hexdigest()
    magic, _cputype, _cpusubtype, _filetype, ncmds, sizeofcmds, _flags, _reserved = (
        struct.unpack_from("<IIIIIIII", buf, 0)
    )
    if magic != MH_MAGIC_64:
        return hashlib.sha256(buf).hexdigest()
    if sizeofcmds > n - 32 or ncmds * 8 > sizeofcmds:
        return hashlib.sha256(buf).hexdigest()

    cmds_end = 32 + sizeofcmds
    off = 32
    codesig_off: Optional[int] = None
    codesig_dataoff: Optional[int] = None
    linkedit_offsets: List[int] = []

    for _ in range(ncmds):
        if off + 8 > cmds_end:
            return hashlib.sha256(buf).hexdigest()
        cmd, cmdsize = struct.unpack_from("<II", buf, off)
        if cmdsize < 8 or off + cmdsize > cmds_end:
            return hashlib.sha256(buf).hexdigest()

        if cmd == LC_SEGMENT_64:
            if cmdsize < 72:
                return hashlib.sha256(buf).hexdigest()
            segname = buf[off + 8 : off + 24].split(b"\x00", 1)[0]
            if segname == b"__LINKEDIT":
                linkedit_offsets.append(off)
        elif cmd == LC_CODE_SIGNATURE:
            if cmdsize != 16 or codesig_off is not None:
                return hashlib.sha256(buf).hexdigest()
            dataoff, datasize = struct.unpack_from("<II", buf, off + 8)
            if dataoff < cmds_end or dataoff > n or dataoff + datasize > n:
                return hashlib.sha256(buf).hexdigest()
            codesig_off = off
            codesig_dataoff = dataoff

        off += cmdsize

    if codesig_off is None or codesig_dataoff is None:
        return hashlib.sha256(buf).hexdigest()

    data = bytearray(buf[:codesig_dataoff])
    # Zero the 16-byte LC_CODE_SIGNATURE load command so signature-size changes do not shift
    # the digest.
    data[codesig_off : codesig_off + 16] = b"\x00" * 16
    # Zero vmsize (+32) and filesize (+48) in each __LINKEDIT LC_SEGMENT_64 command because
    # codesign updates both when appending or replacing a signature.
    for le_off in linkedit_offsets:
        data[le_off + 32 : le_off + 40] = b"\x00" * 8
        data[le_off + 48 : le_off + 56] = b"\x00" * 8
    return hashlib.sha256(data).hexdigest()


def _hash_macho_fat_bytes(buf: bytes) -> str:
    """Hash a big-endian Fat Mach-O over normalized arch slices, or raw bytes on parse error."""
    n = len(buf)
    if n < 8:
        return hashlib.sha256(buf).hexdigest()
    magic, nfat_arch = struct.unpack_from(">II", buf, 0)
    if magic != FAT_MAGIC or nfat_arch == 0 or nfat_arch > MAX_FAT_ARCH:
        return hashlib.sha256(buf).hexdigest()
    header_end = 8 + nfat_arch * 20
    if header_end > n:
        return hashlib.sha256(buf).hexdigest()

    parts: List[bytes] = []
    for i in range(nfat_arch):
        cputype, _cpusubtype, slice_off, slice_size, align = struct.unpack_from(
            ">IIIII", buf, 8 + i * 20
        )
        if (
            align > MAX_FAT_ALIGN
            or slice_off < header_end
            or slice_size < 4
            or slice_off + slice_size > n
        ):
            return hashlib.sha256(buf).hexdigest()
        slice_bytes = buf[slice_off : slice_off + slice_size]
        slice_magic = struct.unpack_from("<I", slice_bytes, 0)[0]
        if slice_magic not in VALID_SLICE_MAGICS:
            return hashlib.sha256(buf).hexdigest()
        slice_digest = _hash_macho_thin_bytes(slice_bytes)
        parts.append("{}:{}\n".format(cputype, slice_digest).encode("ascii"))

    return hashlib.sha256(b"".join(parts)).hexdigest()


def content_hash(path: str) -> str:
    """Return 'ch1:<hex>' for a regular file or 'link:<target>' for a symlink.

    Never follows symlinks on the target path.
    """
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        return "link:{}".format(os.readlink(path))
    if not stat.S_ISREG(st.st_mode):
        raise ValueError("not a regular file or symlink: {}".format(path))

    fd = _open_nofollow_ro(path)
    try:
        fst = os.fstat(fd)
        head = os.read(fd, 4)
        is_thin64 = head == b"\xcf\xfa\xed\xfe"
        is_fat = head == b"\xca\xfe\xba\xbe"
        if (is_thin64 or is_fat) and fst.st_size <= MAX_MACHO_READ_BYTES:
            chunks = [head]
            while True:
                chunk = os.read(fd, 1024 * 1024)
                if not chunk:
                    break
                chunks.append(chunk)
            buf = b"".join(chunks)
            if is_thin64:
                digest = _hash_macho_thin_bytes(buf)
            else:
                digest = _hash_macho_fat_bytes(buf)
            return "ch1:{}".format(digest)

        h = hashlib.sha256()
        h.update(head)
        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
        return "ch1:{}".format(h.hexdigest())
    finally:
        os.close(fd)


def _validate_rel_posix(rel: str) -> str:
    """Validate a clean POSIX relative path with no '..' or leading/trailing slashes."""
    if not rel or "\x00" in rel:
        raise ValueError("empty or NUL path: {!r}".format(rel))
    if rel.startswith("/") or rel.endswith("/"):
        raise ValueError("path must be relative without leading/trailing slash: {!r}".format(rel))
    parts = rel.split("/")
    for part in parts:
        if part in ("", ".", ".."):
            raise ValueError("invalid path segment in {!r}".format(rel))
    return rel


def _ensure_no_intermediate_symlinks(base_dir: str, rel: str) -> None:
    """Ensure no parent directory between base_dir and base_dir/rel is a symlink."""
    parts = rel.split("/")
    cur = base_dir
    for part in parts[:-1]:
        cur = os.path.join(cur, part)
        st = os.lstat(cur)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise ValueError("intermediate path is not a real directory: {}".format(cur))


def _resolve_under_wine(path_arg: str, wine_dir: str) -> str:
    """Resolve a relative or absolute file argument to a POSIX path under wine_dir."""
    if not path_arg or "\x00" in path_arg:
        raise ValueError("invalid file path: {!r}".format(path_arg))
    wine_abs = os.path.abspath(wine_dir)
    wine_real = os.path.realpath(wine_dir)

    if os.path.isabs(path_arg):
        cand_abs = os.path.abspath(path_arg)
        if cand_abs == wine_abs or cand_abs.startswith(wine_abs + os.sep):
            rel = os.path.relpath(cand_abs, wine_abs)
        elif cand_abs == wine_real or cand_abs.startswith(wine_real + os.sep):
            rel = os.path.relpath(cand_abs, wine_real)
        else:
            raise ValueError("path is outside Contents/Resources/wine: {}".format(path_arg))
    else:
        cand_abs = os.path.abspath(os.path.join(wine_abs, path_arg))
        if cand_abs != wine_abs and not cand_abs.startswith(wine_abs + os.sep):
            raise ValueError("path escapes Contents/Resources/wine: {}".format(path_arg))
        rel = os.path.relpath(cand_abs, wine_abs)

    if rel == ".":
        return "."
    rel_posix = rel.replace(os.sep, "/")
    _validate_rel_posix(rel_posix)
    _ensure_no_intermediate_symlinks(wine_abs, rel_posix)
    return rel_posix


def _walk_entries_nofollow(root_dir: str, rel_prefix: str = "") -> List[str]:
    """Return sorted POSIX relative paths of every regular file and symlink under root_dir."""
    found: List[str] = []
    start_dir = os.path.join(root_dir, rel_prefix) if rel_prefix else root_dir
    for dirpath, dirnames, filenames in os.walk(start_dir, followlinks=False):
        dirnames.sort()
        filenames.sort()
        # Directory symlinks appear in dirnames when followlinks=False; record them without
        # descending so symlinked directories are covered and never traversed.
        real_dirs: List[str] = []
        for d in dirnames:
            full = os.path.join(dirpath, d)
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                rel = os.path.relpath(full, root_dir).replace(os.sep, "/")
                found.append(rel)
            elif stat.S_ISDIR(st.st_mode):
                real_dirs.append(d)
        dirnames[:] = real_dirs

        for f in filenames:
            full = os.path.join(dirpath, f)
            st = os.lstat(full)
            if stat.S_ISREG(st.st_mode) or stat.S_ISLNK(st.st_mode):
                rel = os.path.relpath(full, root_dir).replace(os.sep, "/")
                found.append(rel)
    found.sort()
    return found


def series_digest_patched(patched_dir: str) -> Tuple[str, List[str]]:
    """Compute the series digest and lane_patches list from a <work>/patched directory."""
    st = os.lstat(patched_dir)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise ValueError("patched dir is not a real directory: {}".format(patched_dir))

    lines: List[str] = []
    lane_patches: List[str] = []
    for name in sorted(os.listdir(patched_dir)):
        full = os.path.join(patched_dir, name)
        est = os.lstat(full)
        if stat.S_ISLNK(est.st_mode):
            raise ValueError("symlink inside patched dir: {}".format(full))
        if not stat.S_ISREG(est.st_mode):
            continue
        if name.startswith("lane-"):
            lane_patches.append(name)
            continue
        content = _read_text_nofollow(full).strip()
        lines.append("{} {}\n".format(name, content))

    lines.sort()
    lane_patches.sort()
    digest = hashlib.sha256("".join(lines).encode("utf-8")).hexdigest()
    return digest, lane_patches


def series_digest_engine_dir(engine_dir: str) -> str:
    """Compute the expected arm64 patch series digest from a source engine/ directory."""
    ps_path = os.path.join(engine_dir, "patch-series.sh")
    if not os.path.isdir(engine_dir) or not os.path.isfile(ps_path):
        raise ValueError("missing patch-series.sh in engine dir: {}".format(engine_dir))

    r_series = subprocess.run(
        ["bash", "-c", '. "$1/patch-series.sh"; vmm_patch_series "$1" ""', "_", engine_dir],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_series.returncode != 0:
        err = (r_series.stderr or r_series.stdout).strip()
        raise RuntimeError("vmm_patch_series failed: {}".format(err))

    r_kinds = subprocess.run(
        ["bash", "-c", '. "$1/patch-series.sh"; vmm_series_kinds arm64', "_", engine_dir],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_kinds.returncode != 0:
        err = (r_kinds.stderr or r_kinds.stdout).strip()
        raise RuntimeError("vmm_series_kinds failed: {}".format(err))

    kinds = set(r_kinds.stdout.split())
    lines: List[str] = []
    for raw_line in r_series.stdout.splitlines():
        raw_line = raw_line.strip()
        if not raw_line:
            continue
        parts = raw_line.split(None, 1)
        if len(parts) != 2:
            raise RuntimeError("unexpected vmm_patch_series line: {!r}".format(raw_line))
        kind, patch_path = parts
        if kind not in kinds:
            continue
        base = os.path.basename(patch_path)
        if kind == "main" and base.startswith("0001-"):
            continue
        stamp_name = "rosetta-{}".format(base) if kind == "main" else "{}-{}".format(kind, base)
        patch_sha = sha256_raw_file(patch_path)
        lines.append("{} {}\n".format(stamp_name, patch_sha))

    lines.sort()
    return hashlib.sha256("".join(lines).encode("utf-8")).hexdigest()


def _git_repo_state(repo_root: str) -> Tuple[str, bool]:
    """Return (commit_sha_or_none, clean_bool) for repo_root."""
    r_top = subprocess.run(
        ["git", "-C", repo_root, "rev-parse", "--show-toplevel"],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_top.returncode != 0:
        return "none", False
    if os.path.realpath(r_top.stdout.strip()) != os.path.realpath(repo_root):
        return "none", False

    r_head = subprocess.run(
        ["git", "-C", repo_root, "rev-parse", "--verify", "HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_head.returncode != 0:
        return "none", False
    commit = r_head.stdout.strip()
    if not HEX_COMMIT_RE.match(commit):
        return "none", False

    r_status = subprocess.run(
        ["git", "-C", repo_root, "status", "--porcelain", "--untracked-files=normal"],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_status.returncode != 0:
        return commit, False
    return commit, (r_status.stdout.strip() == "")


def _cargo_crate_input_paths(repo_root: str, crates: Sequence[str]) -> List[str]:
    """Resolve local workspace dependency directories for crates via offline cargo metadata.

    Falls back conservatively to ['crates'] with a stderr warning if cargo is unavailable or
    metadata resolution fails.
    """
    if not crates:
        return []

    repo_abs = os.path.abspath(repo_root)
    manifest = os.path.join(repo_abs, "Cargo.toml")
    cargo_bin = shutil.which("cargo")
    if cargo_bin is None:
        candidate = os.path.expanduser("~/.cargo/bin/cargo")
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            cargo_bin = candidate
    if cargo_bin is None:
        print(
            "engine-stamp: warning: cargo not found; falling back to input_paths=['crates', 'third_party']",
            file=sys.stderr,
        )
        return ["crates", "third_party"]

    try:
        proc = subprocess.run(
            [
                os.path.abspath(cargo_bin),
                "metadata",
                "--offline",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
                manifest,
            ],
            cwd=repo_abs,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as exc:
        print(
            "engine-stamp: warning: cargo metadata failed ({}); falling back to input_paths=['crates', 'third_party']".format(
                exc
            ),
            file=sys.stderr,
        )
        return ["crates", "third_party"]

    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip().splitlines()
        summary = err[0] if err else "exit {}".format(proc.returncode)
        print(
            "engine-stamp: warning: cargo metadata failed ({}); falling back to input_paths=['crates', 'third_party']".format(
                summary
            ),
            file=sys.stderr,
        )
        return ["crates", "third_party"]

    try:
        meta = json.loads(proc.stdout)
    except ValueError as exc:
        print(
            "engine-stamp: warning: cargo metadata JSON invalid ({}); falling back to input_paths=['crates', 'third_party']".format(
                exc
            ),
            file=sys.stderr,
        )
        return ["crates", "third_party"]

    packages = meta.get("packages") or []
    resolve = meta.get("resolve") or {}
    nodes = resolve.get("nodes") or []

    pkgs_by_id: Dict[str, Dict[str, Any]] = {}
    for pkg in packages:
        pid = pkg.get("id")
        if isinstance(pid, str):
            pkgs_by_id[pid] = pkg

    deps_by_id: Dict[str, List[str]] = {}
    for node in nodes:
        nid = node.get("id")
        if isinstance(nid, str):
            deps_by_id[nid] = [d for d in (node.get("dependencies") or []) if isinstance(d, str)]

    queue: List[str] = []
    missing_crates: List[str] = []
    for name in crates:
        matches = [
            pid
            for pid, pkg in pkgs_by_id.items()
            if pkg.get("name") == name and pkg.get("source") is None
        ]
        if not matches:
            matches = [pid for pid, pkg in pkgs_by_id.items() if pkg.get("name") == name]
        if not matches:
            missing_crates.append(name)
        else:
            queue.extend(matches)

    if missing_crates:
        print(
            "engine-stamp: warning: crate(s) not found in cargo metadata ({}); falling back to input_paths=['crates', 'third_party']".format(
                ", ".join(missing_crates)
            ),
            file=sys.stderr,
        )
        return ["crates", "third_party"]

    repo_real = os.path.realpath(repo_root)
    visited: Set[str] = set()
    rel_dirs: Set[str] = set()
    idx = 0
    while idx < len(queue):
        pid = queue[idx]
        idx += 1
        if pid in visited:
            continue
        visited.add(pid)
        pkg = pkgs_by_id.get(pid)
        if pkg is not None and pkg.get("source") is None:
            mpath = pkg.get("manifest_path")
            if isinstance(mpath, str) and mpath:
                mdir = os.path.dirname(os.path.realpath(mpath))
                if mdir.startswith(repo_real + os.sep):
                    rel_dirs.add(os.path.relpath(mdir, repo_real).replace(os.sep, "/"))
        for dep_id in deps_by_id.get(pid, ()):
            if dep_id not in visited:
                queue.append(dep_id)

    return sorted(rel_dirs)


def _normalize_repo_path(path_arg: str, repo_root: str) -> str:
    """Normalize a --path argument to a clean POSIX path relative to repo_root."""
    if not path_arg or "\x00" in path_arg:
        raise ValueError("invalid --path value: {!r}".format(path_arg))
    repo_abs = os.path.abspath(repo_root)
    repo_real = os.path.realpath(repo_root)
    if os.path.isabs(path_arg):
        cand = os.path.abspath(path_arg)
        if cand.startswith(repo_abs + os.sep):
            rel = os.path.relpath(cand, repo_abs)
        elif cand.startswith(repo_real + os.sep):
            rel = os.path.relpath(cand, repo_real)
        else:
            raise ValueError("--path is outside repo root: {}".format(path_arg))
    else:
        cand = os.path.abspath(os.path.join(repo_abs, path_arg))
        if not cand.startswith(repo_abs + os.sep):
            raise ValueError("--path escapes repo root: {}".format(path_arg))
        rel = os.path.relpath(cand, repo_abs)
    rel_posix = rel.replace(os.sep, "/")
    return _validate_rel_posix(rel_posix)


def _atomic_write_json(path: str, payload: Dict[str, Any], mode: int = 0o644) -> None:
    """Atomically write sorted, indent-1 JSON to path without following a symlink target."""
    if os.path.lexists(path):
        st = os.lstat(path)
        if stat.S_ISLNK(st.st_mode):
            raise ValueError("refusing to overwrite symlink: {}".format(path))
    parent = os.path.dirname(os.path.abspath(path))
    os.makedirs(parent, exist_ok=True)
    data = json.dumps(payload, sort_keys=True, indent=1) + "\n"
    fd, tmp_path = tempfile.mkstemp(prefix=".vmmate-engine-stamp.", suffix=".tmp", dir=parent)
    try:
        try:
            fh = os.fdopen(fd, "w", encoding="utf-8")
        except Exception:
            os.close(fd)
            raise
        with fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_path, mode)
        os.replace(tmp_path, path)
    except Exception:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise


def _read_json_nofollow(path: str, max_bytes: Optional[int] = None) -> Any:
    """Read and parse a JSON regular file without following symlinks."""
    return json.loads(_read_text_nofollow(path, max_bytes=max_bytes))


def _parse_kv_unique(items: Sequence[str], opt_name: str) -> Dict[str, str]:
    out: Dict[str, str] = {}
    for item in items:
        if "=" not in item:
            raise ValueError("{} must have K=V form: {!r}".format(opt_name, item))
        k, v = item.split("=", 1)
        if not k or k in out:
            raise ValueError("{} key empty or duplicate: {!r}".format(opt_name, k))
        out[k] = v
    return out


def _is_rust_env_override_key(k: str) -> bool:
    return (
        k in RUST_ENV_OVERRIDE_EXACT
        or k.startswith("CARGO_PROFILE_")
        or k.startswith("CARGO_UNSTABLE_")
        or (
            k.startswith("CARGO_TARGET_")
            and (k.endswith("_RUSTFLAGS") or k.endswith("_LINKER") or k.endswith("_AR"))
        )
    )


def _is_rustflags_set_even_empty(k: str) -> bool:
    return k in RUST_ENV_SET_EMPTY_EXACT or (
        k.startswith("CARGO_TARGET_") and k.endswith("_RUSTFLAGS")
    )


def _detect_rust_env_overrides() -> List[str]:
    found: List[str] = []
    for k, v in os.environ.items():
        if _is_rustflags_set_even_empty(k):
            found.append(k)
        elif v and _is_rust_env_override_key(k):
            found.append(k)
    return sorted(found)


def _detect_c_make_env_overrides() -> List[str]:
    return sorted(k for k in C_MAKE_ENV_OVERRIDE_EXACT if os.environ.get(k))


def _detect_build_env_overrides() -> List[str]:
    return sorted(set(_detect_rust_env_overrides()) | set(_detect_c_make_env_overrides()))


def _merge_env_overrides(flags: Dict[str, str], env_ov: Sequence[str]) -> None:
    if not env_ov:
        return
    existing = [x for x in flags.get("VMM_ENV_OVERRIDES", "").split(",") if x]
    flags["VMM_ENV_OVERRIDES"] = ",".join(sorted(set(existing) | set(env_ov)))


def _detect_ffmpeg_env_overrides() -> List[str]:
    return _detect_c_make_env_overrides()


def _canonical_engine_json_base_hash(raw_bytes: bytes) -> Optional[str]:
    try:
        obj = json.loads(raw_bytes.decode("utf-8"))
    except Exception:
        return None
    if not isinstance(obj, dict):
        return None
    base = {k: v for k, v in obj.items() if k != "carriers"}
    canon = json.dumps(base, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return hashlib.sha256(canon).hexdigest()


def _prune_allowed(component: str, rel: str) -> bool:
    if component == "carriers":
        return rel.startswith("lib/wine/aarch64-carriers/")
    if component == "loader":
        return rel in LOADER_PRUNE_EXACT or rel.startswith(LOADER_PRUNE_PREFIXES)
    return False


def _effective_march(cflags: str) -> Optional[str]:
    val: Optional[str] = None
    for tok in cflags.split():
        if tok.startswith("-march="):
            val = tok.split("=", 1)[1]
    return val


def _hash_dir_tree(dir_path: str) -> str:
    st = os.lstat(dir_path)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise ValueError("not a real directory: {}".format(dir_path))
    lines: List[str] = []
    for dirpath, dirnames, filenames in os.walk(dir_path, followlinks=False):
        dirnames.sort()
        filenames.sort()
        real_dirs: List[str] = []
        for d in dirnames:
            full = os.path.join(dirpath, d)
            dst = os.lstat(full)
            if stat.S_ISLNK(dst.st_mode) or not stat.S_ISDIR(dst.st_mode):
                raise ValueError("symlink or non-directory in tree: {}".format(full))
            real_dirs.append(d)
        dirnames[:] = real_dirs
        for f in filenames:
            full = os.path.join(dirpath, f)
            fst = os.lstat(full)
            if stat.S_ISLNK(fst.st_mode) or not stat.S_ISREG(fst.st_mode):
                raise ValueError("symlink or non-regular file in tree: {}".format(full))
            rel = os.path.relpath(full, dir_path).replace(os.sep, "/")
            _validate_rel_posix(rel)
            lines.append("F {} {}\n".format(rel, sha256_raw_file(full)))
    if not lines:
        raise ValueError("empty directory tree: {}".format(dir_path))
    lines.sort()
    return hashlib.sha256("".join(lines).encode("utf-8")).hexdigest()


def _ffmpeg_flags_digest(flags: Sequence[str], macos_floor: str) -> str:
    body = "macos_floor={}\n{}".format(macos_floor, "".join("{}\n".format(f) for f in flags))
    return hashlib.sha256(body.encode("utf-8")).hexdigest()


def _ffmpeg_recipe_info(repo_root: str) -> Tuple[str, str, List[str], str, str, str]:
    build_sh = os.path.join(repo_root, "engine", "media", "ffmpeg", "build.sh")
    btxt = _read_text_nofollow(build_sh, max_bytes=262144)
    vers = FFMPEG_VERSION_RE.findall(btxt)
    shas = FFMPEG_PIN_SHA_RE.findall(btxt)
    flag_blocks = FFMPEG_FLAGS_RE.findall(btxt)
    if len(vers) != 1 or len(shas) != 1 or len(flag_blocks) != 1:
        raise ValueError("bad FFmpeg build.sh pins or FLAGS")
    want_ver = vers[0]
    want_sha = shas[0]
    want_flags = flag_blocks[0].split()
    if not want_flags:
        raise ValueError("empty FFmpeg FLAGS")

    floor_txt = _read_text_nofollow(os.path.join(repo_root, "engine", "macos-floor.sh"), max_bytes=65536)
    floors = MACOS_FLOOR_RE.findall(floor_txt)
    if len(floors) != 1:
        raise ValueError("bad engine/macos-floor.sh")
    want_floor = floors[0]

    recipe_lines: List[str] = []
    for rel in sorted(FFMPEG_RECIPE_FILES):
        recipe_lines.append("{} {}\n".format(rel, sha256_raw_file(os.path.join(repo_root, rel))))
    recipe_sha = hashlib.sha256("".join(recipe_lines).encode("utf-8")).hexdigest()
    flags_sha = _ffmpeg_flags_digest(want_flags, want_floor)
    return want_ver, want_sha, want_flags, want_floor, recipe_sha, flags_sha


def write_build_receipt(
    receipt_path: str,
    repo_root: str,
    meta_raw: Sequence[str] = (),
    flags_raw: Sequence[str] = (),
    hashes_raw: Sequence[str] = (),
    content_hashes_raw: Sequence[str] = (),
    work_dir: Optional[str] = None,
) -> Dict[str, Any]:
    commit, clean = _git_repo_state(repo_root)
    meta = _parse_kv_unique(meta_raw, "--meta")
    if work_dir is not None:
        try:
            series_sha, _ = series_digest_patched(os.path.join(work_dir, "patched"))
        except Exception:
            series_sha = "none"
        meta["series_sha256"] = series_sha
    flags = _parse_kv_unique(flags_raw, "--flag")
    _merge_env_overrides(flags, _detect_build_env_overrides())
    hash_paths = _parse_kv_unique(hashes_raw, "--hash")
    hashes = {k: sha256_raw_file(p) for k, p in sorted(hash_paths.items())}
    chash_paths = _parse_kv_unique(content_hashes_raw, "--content-hash")
    content_hashes = {k: content_hash(p) for k, p in sorted(chash_paths.items())}
    payload: Dict[str, Any] = {
        "schema": STAMP_SCHEMA,
        "commit": commit,
        "clean": clean,
        "meta": meta,
        "flags": flags,
        "hashes": hashes,
    }
    if content_hashes:
        payload["content_hashes"] = content_hashes
    _atomic_write_json(receipt_path, payload, mode=0o600)
    return payload


def _load_build_receipt(path: str) -> Tuple[Optional[Dict[str, Any]], str]:
    if not os.path.lexists(path):
        return None, "missing"
    try:
        data = _read_json_nofollow(path, max_bytes=65536)
    except Exception:
        return None, "invalid"
    allowed_keys = {"schema", "commit", "clean", "meta", "flags", "hashes", "content_hashes"}
    req_keys = {"schema", "commit", "clean", "meta", "flags", "hashes"}
    if (
        not isinstance(data, dict)
        or not req_keys.issubset(set(data.keys()))
        or not set(data.keys()).issubset(allowed_keys)
        or data.get("schema") != STAMP_SCHEMA
    ):
        return None, "invalid"
    commit = data.get("commit")
    if not isinstance(commit, str) or (commit != "none" and not HEX_COMMIT_RE.match(commit)):
        return None, "invalid"
    if not isinstance(data.get("clean"), bool):
        return None, "invalid"
    for field in ("meta", "flags", "hashes"):
        mapping = data.get(field)
        if not isinstance(mapping, dict):
            return None, "invalid"
        for k, v in mapping.items():
            if not isinstance(k, str) or not k or not isinstance(v, str):
                return None, "invalid"
            if field == "hashes" and not SHA256_HEX_RE.match(v):
                return None, "invalid"
    if "content_hashes" in data:
        ch_map = data.get("content_hashes")
        if not isinstance(ch_map, dict):
            return None, "invalid"
        for k, v in ch_map.items():
            if not isinstance(k, str) or not k or not isinstance(v, str) or not CH1_HASH_RE.match(v):
                return None, "invalid"
    return data, "ok"


DEPS_MAKEFILE_VARS = frozenset(
    {
        "GNUTLS_CFLAGS",
        "GNUTLS_LIBS",
        "FREETYPE_CFLAGS",
        "FREETYPE_LIBS",
    }
)
MAKEFILE_TRACKED_VARS = (
    frozenset(
        {
            "CC",
            "CFLAGS",
            "LDFLAGS",
            "CPPFLAGS",
            "aarch64_CC",
            "aarch64_CFLAGS",
            "arm64ec_CC",
            "arm64ec_CFLAGS",
            "i386_CC",
            "i386_CFLAGS",
        }
    )
    | DEPS_MAKEFILE_VARS
)


def _scan_makefile(path: str, max_bytes: int = MAX_MAKEFILE_BYTES) -> Tuple[str, Set[str], str, Dict[str, str]]:
    fd = _open_nofollow_ro(path)
    try:
        if os.fstat(fd).st_size > max_bytes:
            raise ValueError("Makefile exceeds size limit")
        h = hashlib.sha256()
        pe_archs: Set[str] = set()
        teb_tsd = ""
        mf_vars: Dict[str, str] = {}
        total = 0
        carry = b""

        def process_line(raw: bytes) -> None:
            nonlocal teb_tsd
            if raw.lstrip().startswith(b"#"):
                return
            if raw.startswith(b"PE_ARCHS =") or raw.startswith(b"PE_ARCHS="):
                pe_archs.update(raw.split(b"=", 1)[1].decode("utf-8", errors="replace").split())
            elif b"=" in raw and not raw[:1].isspace():
                k_raw, v_raw = raw.split(b"=", 1)
                k = k_raw.strip().decode("utf-8", errors="replace")
                if k in MAKEFILE_TRACKED_VARS:
                    val = v_raw.decode("utf-8", errors="replace").strip()
                    if k in DEPS_MAKEFILE_VARS and k in mf_vars:
                        mf_vars[k] = "\x00duplicate"
                    else:
                        mf_vars[k] = val
                else:
                    k_base = k.rstrip(":+?!").strip()
                    if k_base in DEPS_MAKEFILE_VARS:
                        mf_vars[k_base] = "\x00override"
            if not teb_tsd and b"WINE_ARM64_TEB_TSD" in raw and TEB_TSD_BYTES_RE.search(raw):
                teb_tsd = "1"

        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise ValueError("Makefile exceeds size limit")
            h.update(chunk)
            lines = (carry + chunk).split(b"\n")
            carry = lines.pop()
            for raw in lines:
                process_line(raw)
        if carry:
            process_line(carry)
        return h.hexdigest(), pe_archs, teb_tsd, mf_vars
    finally:
        os.close(fd)


def _configured_deps_error(work_dir: str, mf_vars: Dict[str, str], expected: Optional[str]) -> Optional[str]:
    if not expected:
        return "configure-deps-digest-missing"
    if not SHA256_HEX_RE.fullmatch(expected):
        return "configure-deps-digest-invalid"
    if not DEPS_MAKEFILE_VARS.issubset(mf_vars):
        return "configure-deps-flags-missing"
    match = re.fullmatch(r"-I(/\S+)/include", mf_vars["GNUTLS_CFLAGS"])
    if not match:
        return "configure-deps-flags-mismatch"
    prepared = match[1]
    if (mf_vars["FREETYPE_CFLAGS"] != f"-I{prepared}/include/freetype2"
            or mf_vars["GNUTLS_LIBS"] != f"-L{prepared}/lib -lgnutls"
            or mf_vars["FREETYPE_LIBS"] != f"-L{prepared}/lib -lfreetype"):
        return "configure-deps-flags-mismatch"
    parent, leaf = os.path.split(prepared)
    base, name = os.path.split(parent)
    if (leaf != "prepared" or not re.fullmatch(r"arm64-deps\.[\w-]+", name)
            or os.path.normpath(prepared) != prepared or "\x00" in prepared
            or os.path.realpath(base) != os.path.realpath(work_dir)):
        return "configure-deps-root-invalid"
    try:
        if not stat.S_ISDIR(os.lstat(parent).st_mode):
            return "configure-deps-root-invalid"
        if _hash_dir_tree(prepared) != expected:
            return "configure-deps-mismatch"
    except (OSError, ValueError):
        return "configure-deps-unreadable"
    return None


def verify_configure_deps(work_dir: str, build_dir: str) -> None:
    receipt, status = _load_build_receipt(os.path.join(build_dir, ".vmmate-configure-receipt"))
    if receipt is None:
        raise ValueError("configure-receipt-" + status)
    digest, _, _, mf_vars = _scan_makefile(os.path.join(build_dir, "Makefile"))
    if digest != receipt["hashes"].get("makefile"):
        raise ValueError("configure-makefile-mismatch")
    config_h = sha256_raw_file(os.path.join(build_dir, "include", "config.h"))
    if config_h != receipt["hashes"].get("config_h"):
        raise ValueError("configure-config-h-mismatch")
    reason = _configured_deps_error(work_dir, mf_vars, receipt["meta"].get("deps_sha256"))
    if reason:
        raise ValueError(reason)


def _engine_unchanged_since(repo_root: str, old_commit: str, new_commit: str) -> bool:
    if old_commit == "none" or new_commit == "none":
        return False
    if old_commit == new_commit:
        return True
    r_anc = subprocess.run(
        ["git", "-C", repo_root, "merge-base", "--is-ancestor", old_commit, new_commit],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_anc.returncode != 0:
        return False
    r_diff = subprocess.run(
        ["git", "-C", repo_root, "diff", "--quiet", old_commit, new_commit, "--", "engine"],
        capture_output=True,
        text=True,
        check=False,
    )
    return r_diff.returncode == 0


def check_build_receipts(
    repo_root: str,
    work_dir: str,
    src_dir: str,
    build_dir: str,
    prefix_dir: str,
    target_dir: str,
    dest_populated: str,
    env_wow64: str,
    env_arm64ec: str,
    env_teb_tsd: str,
    env_lane_patches: str,
    env_winemac: str,
    env_pe_march: str,
    env_drop_native: str = "",
) -> List[str]:
    reasons: List[str] = []

    def add_reason(r: str) -> None:
        if r not in reasons:
            reasons.append(r)

    if dest_populated != "0":
        add_reason("dest-populated")

    head_commit, head_clean = _git_repo_state(repo_root)
    if head_commit == "none":
        add_reason("nongit")
    elif not head_clean:
        add_reason("install-dirty")

    if _detect_build_env_overrides():
        add_reason("install-env-overrides")

    pe_archs: Set[str] = set()
    makefile_teb_tsd = ""
    makefile_sha: Optional[str] = None
    mf_vars: Dict[str, str] = {}
    config_h_sha: Optional[str] = None
    try:
        makefile_sha, pe_archs, makefile_teb_tsd, mf_vars = _scan_makefile(os.path.join(build_dir, "Makefile"))
    except Exception:
        add_reason("makefile-unreadable")

    try:
        config_h_sha = sha256_raw_file(os.path.join(build_dir, "include", "config.h"))
    except Exception:
        add_reason("config-h-unreadable")

    eff_wow64 = "1" if "i386" in pe_archs else ""
    eff_arm64ec = "1" if "arm64ec" in pe_archs else ""
    eff_winemac = (
        "1" if os.path.lexists(os.path.join(prefix_dir, "lib", "wine", "aarch64-unix", "winemac.so")) else ""
    )
    eff_teb_tsd = "1" if (env_teb_tsd == "1" or makefile_teb_tsd == "1") else ""

    if env_wow64 == "1" and eff_wow64 != "1":
        add_reason("flag-mismatch-wow64")
    if env_arm64ec == "1" and eff_arm64ec != "1":
        add_reason("flag-mismatch-arm64ec")
    if env_winemac == "1" and eff_winemac != "1":
        add_reason("flag-mismatch-winemac")
    if env_teb_tsd == "1" and makefile_teb_tsd != "1":
        add_reason("flag-mismatch-teb-tsd")

    if makefile_sha is not None:
        if "CC" in mf_vars and mf_vars["CC"] != "/usr/bin/clang":
            add_reason("makefile-cc-override")
        if mf_vars.get("LDFLAGS", ""):
            add_reason("makefile-ldflags-override")
        if mf_vars.get("CPPFLAGS", ""):
            add_reason("makefile-cppflags-override")
        if "aarch64" in pe_archs:
            a64_cf = mf_vars.get("aarch64_CFLAGS")
            if a64_cf is None or _effective_march(a64_cf) != FROZEN_PE_MARCH:
                add_reason("makefile-aarch64-march")
            elif any(t.startswith(("-mcpu=", "-mtune=")) for t in a64_cf.split()):
                add_reason("makefile-aarch64-tuning")
        if "arm64ec" in pe_archs:
            ec_cf = mf_vars.get("arm64ec_CFLAGS")
            if ec_cf is None or _effective_march(ec_cf) != FROZEN_PE_MARCH:
                add_reason("makefile-arm64ec-march")
            elif any(t.startswith(("-mcpu=", "-mtune=")) for t in ec_cf.split()):
                add_reason("makefile-arm64ec-tuning")

    rust_rcpt, rust_st = _load_build_receipt(os.path.join(build_dir, ".vmmate-rust-receipt"))
    cfg_rcpt, cfg_st = _load_build_receipt(os.path.join(build_dir, ".vmmate-configure-receipt"))
    make_rcpt, make_st = _load_build_receipt(os.path.join(build_dir, ".vmmate-make-receipt"))

    drop_native = env_drop_native == "1"
    if rust_rcpt is not None and rust_rcpt["flags"].get("VMM_DROP_NATIVE", "") != "":
        drop_native = True
    if cfg_rcpt is not None and cfg_rcpt["flags"].get("VMM_DROP_NATIVE", "") != "":
        drop_native = True
    if drop_native:
        add_reason("drop-native")

    if rust_rcpt is not None and rust_rcpt["flags"].get("VMM_TEB_TSD", "") != "":
        eff_teb_tsd = "1"
    if cfg_rcpt is not None and cfg_rcpt["flags"].get("VMM_TEB_TSD", "") != "":
        eff_teb_tsd = "1"

    eff_pe_march = env_pe_march
    if cfg_rcpt is not None and "VMM_PE_MARCH" in cfg_rcpt["flags"]:
        eff_pe_march = cfg_rcpt["flags"]["VMM_PE_MARCH"]
    if env_pe_march != FROZEN_PE_MARCH or eff_pe_march != FROZEN_PE_MARCH:
        add_reason("pe-march-non-default")

    has_rtlsync = os.path.isfile(os.path.join(src_dir, "dlls", "ntdll", "vmmate_rtlsync.c"))
    has_heap = os.path.isfile(os.path.join(src_dir, "dlls", "ntdll", "vmmate_heap.c"))
    has_vkrec = os.path.isfile(os.path.join(src_dir, "dlls", "winevulkan", "vmmate_vkrec.h"))
    opt_candidates = (
        ("rtlsync-aarch64", os.path.join(build_dir, "dlls", "ntdll", "libvmmate_rtlsync-aarch64.a"), has_rtlsync),
        (
            "rtlsync-arm64ec",
            os.path.join(build_dir, "dlls", "ntdll", "libvmmate_rtlsync-arm64ec.a"),
            has_rtlsync and eff_arm64ec == "1",
        ),
        (
            "rtlsync-i386",
            os.path.join(build_dir, "dlls", "ntdll", "libvmmate_rtlsync-i386.a"),
            has_rtlsync and eff_wow64 == "1",
        ),
        ("heap-aarch64", os.path.join(build_dir, "dlls", "ntdll", "libvmmate_heap-aarch64.a"), has_heap),
        (
            "heap-arm64ec",
            os.path.join(build_dir, "dlls", "ntdll", "libvmmate_heap-arm64ec.a"),
            has_heap and eff_arm64ec == "1",
        ),
        (
            "heap-i386",
            os.path.join(build_dir, "dlls", "ntdll", "libvmmate_heap-i386.a"),
            has_heap and eff_wow64 == "1",
        ),
        ("vkrec-unix", os.path.join(build_dir, "dlls", "winevulkan", "libvmmate_vkrec-unix.a"), has_vkrec),
        (
            "vkrec-arm64ec",
            os.path.join(build_dir, "dlls", "winevulkan", "libvmmate_vkrec-arm64ec.a"),
            has_vkrec and eff_arm64ec == "1",
        ),
    )
    opt_expected = {name: path for name, path, wanted in opt_candidates if wanted or os.path.lexists(path)}

    def check_hashes(rcpt_hashes: Dict[str, str], expected_map: Dict[str, str], tag: str) -> None:
        for name, path in sorted(expected_map.items()):
            want = rcpt_hashes.get(name)
            if want is None:
                add_reason("{}-missing-{}".format(tag, name))
                continue
            try:
                got = sha256_raw_file(path)
            except Exception:
                add_reason("{}-unreadable-{}".format(tag, name))
                continue
            if got != want:
                add_reason("{}-mismatch-{}".format(tag, name))

    rust_required = {
        "ntmem_ntdll": os.path.join(build_dir, "dlls", "ntdll", "libvmmate_ntmem.a"),
        "ntmem_server": os.path.join(build_dir, "server", "libvmmate_ntmem.a"),
        "vmmate-server": os.path.join(prefix_dir, "bin", "vmmate-server"),
        "vmmate-carrier": os.path.join(target_dir, "aarch64-apple-darwin", "release", "vmmate-carrier"),
        "libvmmate_gdi.dylib": os.path.join(prefix_dir, "lib", "wine", "aarch64-unix", "libvmmate_gdi.dylib"),
        "libvmmate_dnsapi.dylib": os.path.join(prefix_dir, "lib", "wine", "aarch64-unix", "dnsapi.so"),
    }
    if not drop_native:
        rust_required["vmmate-ntlm-auth"] = os.path.join(prefix_dir, "bin", "vmmate-ntlm-auth")
        rust_required["libvmmate_vkdrv.dylib"] = os.path.join(
            prefix_dir, "lib", "wine", "aarch64-unix", "libvmmate_vkdrv.dylib"
        )

    if rust_st != "ok" or rust_rcpt is None:
        add_reason("rust-receipt-" + rust_st)
    else:
        if rust_rcpt["clean"] is not True:
            add_reason("rust-receipt-dirty")
        if rust_rcpt["commit"] == "none" or (head_commit != "none" and rust_rcpt["commit"] != head_commit):
            add_reason("rust-commit-mismatch")
        rf = rust_rcpt["flags"]
        if rf.get("VMM_WOW64", "") != eff_wow64:
            add_reason("rust-flag-wow64")
        if rf.get("VMM_ARM64EC", "") != eff_arm64ec:
            add_reason("rust-flag-arm64ec")
        if rf.get("VMM_TEB_TSD", "") != eff_teb_tsd:
            add_reason("rust-flag-teb-tsd")
        if rf.get("VMM_LANE_PATCHES", "") != "":
            add_reason("rust-flag-lane-patches")
        if rf.get("VMM_ENV_OVERRIDES", "") != "":
            add_reason("rust-env-overrides")
        rh = rust_rcpt["hashes"]
        expected_rust = dict(rust_required)
        expected_rust.update(opt_expected)
        if set(rh.keys()) - set(expected_rust.keys()):
            add_reason("rust-extra-hashes")
        check_hashes(rh, expected_rust, "rust-hash")
        if rh.get("ntmem_ntdll") != rh.get("ntmem_server"):
            add_reason("rust-ntmem-copy-mismatch")

    if cfg_st != "ok" or cfg_rcpt is None:
        add_reason("configure-receipt-" + cfg_st)
    else:
        if cfg_rcpt["clean"] is not True:
            add_reason("configure-receipt-dirty")
        if cfg_rcpt["commit"] == "none" or (
            head_commit != "none" and not _engine_unchanged_since(repo_root, cfg_rcpt["commit"], head_commit)
        ):
            add_reason("configure-commit-drift")
        cf = cfg_rcpt["flags"]
        if cf.get("VMM_WOW64", "") != eff_wow64:
            add_reason("configure-flag-wow64")
        if cf.get("VMM_ARM64EC", "") != eff_arm64ec:
            add_reason("configure-flag-arm64ec")
        if cf.get("VMM_TEB_TSD", "") != eff_teb_tsd:
            add_reason("configure-flag-teb-tsd")
        if cf.get("VMM_WINEMAC", "") != eff_winemac:
            add_reason("configure-flag-winemac")
        if cf.get("VMM_PE_MARCH", "") != env_pe_march:
            add_reason("configure-flag-pe-march")
        if cf.get("VMM_ENV_OVERRIDES", "") != "":
            add_reason("configure-env-overrides")
        ch = cfg_rcpt["hashes"]
        if set(ch.keys()) - {"makefile", "config_h"}:
            add_reason("configure-extra-hashes")
        if makefile_sha is None or ch.get("makefile") != makefile_sha:
            add_reason("configure-makefile-mismatch")
        if config_h_sha is None or ch.get("config_h") != config_h_sha:
            add_reason("configure-config-h-mismatch")
        deps_err = _configured_deps_error(work_dir, mf_vars, cfg_rcpt["meta"].get("deps_sha256"))
        if deps_err:
            add_reason(deps_err)

    if make_st != "ok" or make_rcpt is None:
        add_reason("make-receipt-" + make_st)
    else:
        if make_rcpt["meta"].get("mode") != "full":
            add_reason("make-partial")
        if make_rcpt["clean"] is not True:
            add_reason("make-receipt-dirty")
        if make_rcpt["flags"].get("VMM_ENV_OVERRIDES", "") != "":
            add_reason("make-env-overrides")
        if make_rcpt["commit"] == "none" or (
            head_commit != "none" and not _engine_unchanged_since(repo_root, make_rcpt["commit"], head_commit)
        ):
            add_reason("make-commit-drift")
        cur_series: Optional[str] = None
        try:
            cur_series, _ = series_digest_patched(os.path.join(work_dir, "patched"))
        except Exception:
            cur_series = None
        if cur_series is None or make_rcpt["meta"].get("series_sha256") != cur_series:
            add_reason("make-series-mismatch")
        mh = make_rcpt["hashes"]
        if makefile_sha is None or mh.get("makefile") != makefile_sha:
            add_reason("make-makefile-mismatch")
        if config_h_sha is None or mh.get("config_h") != config_h_sha:
            add_reason("make-config-h-mismatch")
        make_staticlibs = {
            "ntmem_ntdll": rust_required["ntmem_ntdll"],
            "ntmem_server": rust_required["ntmem_server"],
        }
        make_staticlibs.update(opt_expected)
        if set(mh.keys()) - ({"makefile", "config_h"} | set(make_staticlibs.keys())):
            add_reason("make-extra-hashes")
        check_hashes(mh, make_staticlibs, "make-hash")
        if mh.get("ntmem_ntdll") != mh.get("ntmem_server"):
            add_reason("make-ntmem-copy-mismatch")

        mch = make_rcpt.get("content_hashes")
        if not isinstance(mch, dict):
            add_reason("make-products-missing")
        else:
            expected_products: Dict[str, Tuple[str, Optional[str]]] = {}
            for prod_key, build_rel, inst_rel, wow_only in WINE_PRODUCT_SPECS:
                if wow_only and eff_wow64 != "1":
                    continue
                expected_products[prod_key] = (
                    os.path.join(build_dir, build_rel),
                    os.path.join(prefix_dir, inst_rel) if inst_rel is not None else None,
                )
            if set(mch.keys()) - set(expected_products.keys()):
                add_reason("make-extra-products")
            for prod_key, (b_path, i_path) in sorted(expected_products.items()):
                want = mch.get(prod_key)
                if want is None:
                    add_reason("make-product-missing-" + prod_key)
                    continue
                try:
                    got_b = content_hash(b_path)
                except Exception:
                    add_reason("make-product-unreadable-" + prod_key)
                    got_b = None
                if got_b is not None and got_b != want:
                    add_reason("make-product-mismatch-" + prod_key)
                if i_path is not None:
                    try:
                        got_i = content_hash(i_path)
                    except Exception:
                        add_reason("install-product-unreadable-" + prod_key)
                        got_i = None
                    if got_i is not None and got_i != want:
                        add_reason("install-product-mismatch-" + prod_key)

    out = [
        "VMM_WOW64=" + eff_wow64,
        "VMM_ARM64EC=" + eff_arm64ec,
        "VMM_TEB_TSD=" + eff_teb_tsd,
        "VMM_LANE_PATCHES=" + ("1" if env_lane_patches == "1" else ""),
        "VMM_WINEMAC=" + eff_winemac,
        "VMM_PE_MARCH=" + eff_pe_march,
    ]
    if drop_native:
        out.append("VMM_DROP_NATIVE=1")
    if reasons:
        out.append("VMM_UNVERIFIED_BUILD=" + ",".join(reasons))
    return out


def write_ffmpeg_receipt(
    receipt_path: str,
    repo_root: str,
    ffmpeg_dir: str,
    version: str,
    tarball_sha256: str,
    macos_floor: str,
    flags: Sequence[str],
) -> Dict[str, Any]:
    commit, clean = _git_repo_state(repo_root)
    _wver, _wsha, _wflags, _wfloor, recipe_sha, _wfsha = _ffmpeg_recipe_info(repo_root)
    include_sha = _hash_dir_tree(os.path.join(ffmpeg_dir, "include"))
    dylibs = {lib: sha256_raw_file(os.path.join(ffmpeg_dir, lib)) for lib in FFMPEG_LEAVES}
    flag_list = [str(f) for f in flags]
    if not flag_list:
        raise ValueError("missing --ff-flag")
    payload: Dict[str, Any] = {
        "schema": FFMPEG_RECEIPT_SCHEMA,
        "version": version,
        "tarball_sha256": tarball_sha256,
        "commit": commit,
        "clean": clean,
        "recipe_sha256": recipe_sha,
        "macos_floor": macos_floor,
        "flags": flag_list,
        "flags_sha256": _ffmpeg_flags_digest(flag_list, macos_floor),
        "env_overrides": _detect_ffmpeg_env_overrides(),
        "include_sha256": include_sha,
        "dylibs": dylibs,
    }
    _atomic_write_json(receipt_path, payload, mode=0o600)
    return payload


def ffmpeg_third_party_args(
    repo_root: str,
    ffmpeg_dir: str,
    installed_dir: str,
    expected_macos_floor: Optional[str] = None,
    expected_include_sha256: Optional[str] = None,
) -> List[str]:
    installed_hashes = {
        lib: sha256_raw_file(os.path.join(installed_dir, lib)) for lib in FFMPEG_LEAVES
    }
    try:
        want_ver, want_sha, want_flags, want_floor, want_recipe_sha, want_flags_sha = _ffmpeg_recipe_info(
            repo_root
        )
        if expected_macos_floor is not None and expected_macos_floor != want_floor:
            raise ValueError("macos_floor mismatch")

        rcpt = _read_json_nofollow(os.path.join(ffmpeg_dir, ".vmmate-ffmpeg-receipt"), max_bytes=65536)
        expected_keys = {
            "schema",
            "version",
            "tarball_sha256",
            "commit",
            "clean",
            "recipe_sha256",
            "macos_floor",
            "flags",
            "flags_sha256",
            "env_overrides",
            "include_sha256",
            "dylibs",
        }
        if not isinstance(rcpt, dict) or set(rcpt.keys()) != expected_keys:
            raise ValueError("bad receipt keys")
        if rcpt.get("schema") != FFMPEG_RECEIPT_SCHEMA:
            raise ValueError("bad receipt schema")
        if rcpt.get("version") != want_ver or rcpt.get("tarball_sha256") != want_sha:
            raise ValueError("pin mismatch")
        if rcpt.get("clean") is not True:
            raise ValueError("dirty FFmpeg build")
        r_commit = rcpt.get("commit")
        if not isinstance(r_commit, str) or r_commit == "none" or not HEX_COMMIT_RE.match(r_commit):
            raise ValueError("missing builder commit")
        cur_commit, _cur_clean = _git_repo_state(repo_root)
        if cur_commit == "none":
            raise ValueError("not in git repo")
        r_cat = subprocess.run(
            ["git", "-C", repo_root, "cat-file", "-e", "{}^{{commit}}".format(r_commit)],
            capture_output=True,
            text=True,
            check=False,
        )
        if r_cat.returncode != 0:
            raise ValueError("builder commit not in repo")
        r_anc = subprocess.run(
            ["git", "-C", repo_root, "merge-base", "--is-ancestor", r_commit, cur_commit],
            capture_output=True,
            text=True,
            check=False,
        )
        if r_anc.returncode != 0:
            raise ValueError("builder commit not ancestor")
        r_diff = subprocess.run(
            [
                "git",
                "-C",
                repo_root,
                "diff",
                "--quiet",
                r_commit,
                cur_commit,
                "--",
                "engine/media/ffmpeg",
                "engine/macos-floor.sh",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if r_diff.returncode != 0:
            raise ValueError("FFmpeg recipe changed since builder commit")
        if rcpt.get("recipe_sha256") != want_recipe_sha:
            raise ValueError("recipe digest mismatch")
        if rcpt.get("macos_floor") != want_floor:
            raise ValueError("receipt macos_floor mismatch")
        if rcpt.get("flags") != want_flags or rcpt.get("flags_sha256") != want_flags_sha:
            raise ValueError("flags mismatch")
        if rcpt.get("env_overrides") != []:
            raise ValueError("FFmpeg build had compiler env overrides")
        r_inc = rcpt.get("include_sha256")
        if not isinstance(r_inc, str) or not SHA256_HEX_RE.match(r_inc):
            raise ValueError("bad include_sha256")
        actual_inc = _hash_dir_tree(os.path.join(ffmpeg_dir, "include"))
        if actual_inc != r_inc:
            raise ValueError("include tree mismatch")
        if expected_include_sha256 is not None and expected_include_sha256 != r_inc:
            raise ValueError("pre-compile include tree mismatch")

        r_libs = rcpt.get("dylibs")
        if not isinstance(r_libs, dict) or set(r_libs.keys()) != set(FFMPEG_LEAVES):
            raise ValueError("lib set mismatch")
        for lib in FFMPEG_LEAVES:
            want_lib_sha = r_libs.get(lib)
            if not isinstance(want_lib_sha, str) or not SHA256_HEX_RE.match(want_lib_sha):
                raise ValueError("bad lib sha")
            if installed_hashes[lib] != want_lib_sha:
                raise ValueError("installed hash mismatch")
            if sha256_raw_file(os.path.join(ffmpeg_dir, lib)) != want_lib_sha:
                raise ValueError("source hash mismatch")
        return ["{}={}:{}:{}".format(lib, FFMPEG_PIN_REL, want_sha, want_ver) for lib in FFMPEG_LEAVES]
    except Exception:
        return ["{}=none:{}:unknown".format(lib, installed_hashes[lib]) for lib in FFMPEG_LEAVES]


def _check_bundle_dirs_nofollow(wine_app: str) -> Tuple[str, str, str, str]:
    """Validate Wine.app, Contents, Resources, and wine directories without following links."""
    app_abs = os.path.abspath(wine_app)
    engine_dir = os.path.dirname(app_abs)
    label = os.path.basename(engine_dir)
    contents_dir = os.path.join(app_abs, "Contents")
    res_dir = os.path.join(contents_dir, "Resources")
    wine_dir = os.path.join(res_dir, "wine")

    for d in (app_abs, contents_dir, res_dir, wine_dir):
        if not os.path.lexists(d):
            raise ValueError("missing engine directory: {}".format(d))
        st = os.lstat(d)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise ValueError("expected a real directory, not symlink/file: {}".format(d))

    return engine_dir, label, res_dir, wine_dir


def record_component(
    wine_app: str,
    component: str,
    repo_root: str,
    pgo: str = "none",
    flags_raw: Sequence[str] = (),
    crates: Sequence[str] = (),
    extra_paths: Sequence[str] = (),
    work_dir: Optional[str] = None,
    linked_raw: Sequence[str] = (),
    third_party_raw: Sequence[str] = (),
    products_raw: Sequence[str] = (),
    include_all: bool = False,
    remove_missing: bool = False,
    files: Sequence[str] = (),
) -> Dict[str, Any]:
    """Record one engine component's metadata and file hashes into the engine stamp."""
    if not component or "/" in component:
        raise ValueError("invalid component name: {!r}".format(component))
    if component not in KNOWN_COMPONENTS:
        raise ValueError("unknown component name: {!r}".format(component))
    if pgo not in ("use", "gen", "none"):
        raise ValueError("invalid --pgo value: {!r}".format(pgo))
    if products_raw and component != "wine-install":
        raise ValueError("--product is only allowed for wine-install")

    _engine_dir, label, res_dir, wine_dir = _check_bundle_dirs_nofollow(wine_app)
    stamp_path = os.path.join(res_dir, STAMP_FILENAME)

    flags: Dict[str, str] = {}
    for item in flags_raw:
        if "=" not in item:
            raise ValueError("--flag must have K=V form: {!r}".format(item))
        k, v = item.split("=", 1)
        if not k:
            raise ValueError("--flag key must be non-empty: {!r}".format(item))
        flags[k] = v
    _merge_env_overrides(flags, _detect_build_env_overrides())

    linked: Dict[str, Dict[str, str]] = {}
    for item in linked_raw:
        if "=" not in item:
            raise ValueError("--linked must have REL=LIBFILE form: {!r}".format(item))
        rel_raw, libfile = item.split("=", 1)
        rel = _resolve_under_wine(rel_raw, wine_dir)
        if rel == ".":
            raise ValueError("--linked REL cannot be '.': {!r}".format(item))
        lib_sha = sha256_raw_file(libfile)
        lib_name = os.path.basename(libfile)
        linked.setdefault(rel, {})[lib_name] = lib_sha

    third_party: Dict[str, Dict[str, str]] = {}
    for item in third_party_raw:
        if "=" not in item:
            raise ValueError("--third-party must have LEAF=PIN:SHA256PRE:VERSION form: {!r}".format(item))
        leaf, rest = item.split("=", 1)
        parts = rest.split(":", 2)
        if not leaf or len(parts) != 3:
            raise ValueError("--third-party must have LEAF=PIN:SHA256PRE:VERSION form: {!r}".format(item))
        pin, sha256_pre, version = parts
        third_party[leaf] = {
            "pin": pin,
            "sha256_pre": sha256_pre,
            "version": version,
        }

    products: Dict[str, str] = {}
    for prod_key, prod_path in sorted(_parse_kv_unique(products_raw, "--product").items()):
        if prod_key not in WINE_PRODUCT_KEYS:
            raise ValueError("unknown --product key: {!r}".format(prod_key))
        ph = content_hash(prod_path)
        if not CH1_HASH_RE.match(ph):
            raise ValueError("--product {} must point to a regular file: {}".format(prod_key, prod_path))
        products[prod_key] = ph

    # Collect target files relative to Contents/Resources/wine without following symlinks.
    rel_set: Set[str] = set()
    if include_all:
        rel_set.update(_walk_entries_nofollow(wine_dir))

    for farg in files:
        rel = _resolve_under_wine(farg, wine_dir)
        if rel == ".":
            rel_set.update(_walk_entries_nofollow(wine_dir))
            continue
        full = os.path.join(wine_dir, rel)
        if not os.path.lexists(full):
            raise ValueError("recorded file does not exist: {}".format(full))
        st = os.lstat(full)
        if stat.S_ISDIR(st.st_mode) and not stat.S_ISLNK(st.st_mode):
            rel_set.update(_walk_entries_nofollow(wine_dir, rel))
        elif stat.S_ISREG(st.st_mode) or stat.S_ISLNK(st.st_mode):
            rel_set.add(rel)
        else:
            raise ValueError("not a regular file, symlink, or directory: {}".format(full))

    recorded_files: Dict[str, str] = {}
    for rel in sorted(rel_set):
        recorded_files[rel] = content_hash(os.path.join(wine_dir, rel))

    if component == "wine-install":
        for prod_key, _b_rel, inst_rel, _wow_only in WINE_PRODUCT_SPECS:
            if inst_rel is not None and inst_rel in recorded_files:
                rh = recorded_files[inst_rel]
                if CH1_HASH_RE.match(rh):
                    if prod_key in products and products[prod_key] != rh:
                        raise ValueError(
                            "--product {} hash differs from installed {}".format(prod_key, inst_rel)
                        )
                    products.setdefault(prod_key, rh)

    resigned_files: Optional[Dict[str, str]] = None
    if component == "wine-install-sign":
        if include_all or set(recorded_files.keys()) != {"bin/wineserver"}:
            raise ValueError("wine-install-sign may only record bin/wineserver")
        resigned_files = dict(recorded_files)
        recorded_files = {}

    commit, clean = _git_repo_state(repo_root)
    crate_list = sorted(set(crates))
    input_path_set: Set[str] = set(BASE_INPUT_PATHS)
    for p in extra_paths:
        input_path_set.add(_normalize_repo_path(p, repo_root))
    input_path_set.update(_cargo_crate_input_paths(repo_root, crate_list))

    comp_entry: Dict[str, Any] = {
        "commit": commit,
        "clean": clean,
        "pgo": pgo,
        "flags": flags,
        "crates": crate_list,
        "input_paths": sorted(input_path_set),
        "linked": linked,
        "third_party": third_party,
        "files": recorded_files,
    }
    if component == "wine-install":
        comp_entry["products"] = products
        eng_json_path_wi = os.path.join(res_dir, ENGINE_JSON_FILENAME)
        if os.path.lexists(eng_json_path_wi):
            try:
                base_sha = _canonical_engine_json_base_hash(_read_bytes_nofollow(eng_json_path_wi))
                if base_sha is not None:
                    comp_entry["engine_json_base_sha256"] = base_sha
            except Exception:
                pass
    if resigned_files is not None:
        comp_entry["resigned_files"] = resigned_files
    if work_dir is not None:
        series_sha, lane_patches = series_digest_patched(os.path.join(work_dir, "patched"))
        comp_entry["series_sha256"] = series_sha
        comp_entry["lane_patches"] = lane_patches

    if os.path.lexists(stamp_path):
        stamp = _read_json_nofollow(stamp_path)
        if not isinstance(stamp, dict) or stamp.get("schema") != STAMP_SCHEMA:
            raise ValueError("existing stamp has invalid schema: {}".format(stamp_path))
        components = stamp.get("components")
        if not isinstance(components, dict):
            raise ValueError("existing stamp has invalid components map: {}".format(stamp_path))
    else:
        stamp = {"schema": STAMP_SCHEMA, "label": label, "components": {}}
        components = stamp["components"]

    if component == "wine-install-sign":
        wi_comp = components.get("wine-install")
        wi_files = wi_comp.get("files") if isinstance(wi_comp, dict) else None
        wi_ws_hash = wi_files.get("bin/wineserver") if isinstance(wi_files, dict) else None
        if not isinstance(wi_ws_hash, str) or wi_ws_hash != resigned_files["bin/wineserver"]:
            print(
                "engine-stamp: warning: wine-install-sign bin/wineserver hash does not match wine-install",
                file=sys.stderr,
            )
    else:
        for other_name, other_comp in components.items():
            if other_name == component or not isinstance(other_comp, dict):
                continue
            other_files = other_comp.get("files")
            if isinstance(other_files, dict):
                for rel in recorded_files:
                    other_files.pop(rel, None)
        if "bin/wineserver" in recorded_files:
            components.pop("wine-install-sign", None)

    if component in ("loader", "audio", "media"):
        wi_comp = components.get("wine-install")
        wi_prods = wi_comp.get("products") if isinstance(wi_comp, dict) else None
        if isinstance(wi_prods, dict):
            check_pairs: Tuple[Tuple[str, str], ...] = ()
            if component == "loader":
                check_pairs = (
                    ("lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine", "loader-wine"),
                    ("lib/wine/aarch64-unix/wine-game.app/Contents/MacOS/wine", "loader-wine"),
                    ("lib/wine/aarch64-unix/wine-low.app/Contents/MacOS/wine", "loader-wine-low"),
                    ("lib/wine/aarch64-unix/wine-low-game.app/Contents/MacOS/wine", "loader-wine-low"),
                )
            elif component == "audio":
                check_pairs = (("lib/wine/aarch64-unix/winecoreaudio_wine.so", "winecoreaudio.so"),)
            elif component == "media":
                check_pairs = (("lib/wine/aarch64-unix/winedmo.so.wine", "winedmo.so"),)
            for rel_p, pkey in check_pairs:
                if rel_p in recorded_files and wi_prods.get(pkey) != recorded_files[rel_p]:
                    print(
                        "engine-stamp: warning: {} {} hash does not match wine-install {}".format(
                            component, rel_p, pkey
                        ),
                        file=sys.stderr,
                    )

    components[component] = comp_entry

    if component == "ffmpeg-glue":
        ff_comp = components.get("ffmpeg")
        ff_rels = {"lib/wine/aarch64-unix/vmmate-ffmpeg/{}".format(leaf) for leaf in FFMPEG_LEAVES}
        all_four_pinned = (
            comp_entry["clean"] is True
            and comp_entry["commit"] != "none"
            and ff_rels.issubset(set(recorded_files.keys()))
            and all(
                isinstance(third_party.get(leaf), dict)
                and third_party[leaf].get("pin") == FFMPEG_PIN_REL
                for leaf in FFMPEG_LEAVES
            )
        )
        if (
            all_four_pinned
            and isinstance(ff_comp, dict)
            and isinstance(ff_comp.get("files"), dict)
            and len(ff_comp["files"]) == 0
            and not ff_comp.get("resigned_files")
        ):
            components.pop("ffmpeg", None)

    if remove_missing:
        for comp_data in components.values():
            if not isinstance(comp_data, dict):
                continue
            cfiles = comp_data.get("files")
            if not isinstance(cfiles, dict):
                continue
            for rel in list(cfiles.keys()):
                if not _prune_allowed(component, rel):
                    continue
                try:
                    _validate_rel_posix(rel)
                    full = os.path.join(wine_dir, rel)
                    exists = os.path.lexists(full)
                except ValueError:
                    continue
                if not exists:
                    cfiles.pop(rel, None)

    if component in ENGINE_JSON_WRITERS:
        eng_json_path = os.path.join(res_dir, ENGINE_JSON_FILENAME)
        if os.path.lexists(eng_json_path):
            raw_ej = _read_bytes_nofollow(eng_json_path)
            stamp["engine_json_sha256"] = hashlib.sha256(raw_ej).hexdigest()
            if component == "carriers":
                wi_comp = components.get("wine-install")
                wi_base = wi_comp.get("engine_json_base_sha256") if isinstance(wi_comp, dict) else None
                cur_base = _canonical_engine_json_base_hash(raw_ej)
                if not isinstance(wi_base, str) or cur_base is None or cur_base != wi_base:
                    print(
                        "engine-stamp: warning: {} base content changed since wine-install".format(
                            ENGINE_JSON_FILENAME
                        ),
                        file=sys.stderr,
                    )
        else:
            stamp.pop("engine_json_sha256", None)

    stamp["schema"] = STAMP_SCHEMA
    stamp["label"] = label
    _atomic_write_json(stamp_path, stamp)
    return stamp


def _check_wine_symlink(wine_dir: str, start_rel: str) -> Optional[str]:
    start_parts = start_rel.split("/")
    resolved: List[str] = []
    pending: List[str] = list(start_parts)
    seen_states: Set[Tuple[str, Tuple[str, ...]]] = set()
    hops = 0
    while pending:
        seg = pending.pop(0)
        if seg == "" or seg == ".":
            continue
        if seg == "..":
            if not resolved:
                return "escapes wine/"
            resolved.pop()
            continue
        cand_parts = resolved + [seg]
        cand_rel = "/".join(cand_parts)
        cand_full = os.path.join(wine_dir, *cand_parts)
        if os.path.lexists(cand_full):
            st = os.lstat(cand_full)
            if stat.S_ISLNK(st.st_mode):
                state = (cand_rel, tuple(pending))
                if state in seen_states:
                    return "cycle under wine/"
                seen_states.add(state)
                hops += 1
                if hops > MAX_SYMLINK_HOPS:
                    return "cycle under wine/"
                target = os.readlink(cand_full)
                if not target or "\x00" in target or target.startswith("/"):
                    return "escapes wine/"
                target_parts = [p for p in target.split("/") if p]
                pending = target_parts + pending
                continue
        resolved.append(seg)
    if len(resolved) <= len(start_parts) and start_parts[: len(resolved)] == resolved:
        return "cycle under wine/"
    return None


def _load_expected_third_party_pins(
    repo_root: str,
) -> Tuple[Dict[str, Tuple[str, str]], Optional[Tuple[str, str]], Dict[str, Tuple[str, str]], List[str]]:
    fixed_deps_pins: Dict[str, Tuple[str, str]] = {}
    vulkan_pin: Optional[Tuple[str, str]] = None
    ffmpeg_pins: Dict[str, Tuple[str, str]] = {}
    errors: List[str] = []
    engine_dir = os.path.join(repo_root, "engine")

    if not os.path.isdir(engine_dir) or os.path.islink(engine_dir):
        errors.append("third_party: missing engine directory in {}".format(repo_root))
        return fixed_deps_pins, vulkan_pin, ffmpeg_pins, errors

    required_arm64_files = ("deps-arm64.sha256", "deps-arm64-extra.sha256")
    present_arm64 = sorted(
        name
        for name in os.listdir(engine_dir)
        if name.startswith("deps-arm64") and name.endswith(".sha256")
    )
    for req in required_arm64_files:
        if req not in present_arm64:
            errors.append("third_party: missing required engine/{} pin file".format(req))
    for fname in present_arm64:
        fpath = os.path.join(engine_dir, fname)
        try:
            text = _read_text_nofollow(fpath)
        except Exception as exc:
            errors.append("third_party: cannot read engine/{}: {}".format(fname, exc))
            continue
        file_entries = 0
        for lineno, raw_line in enumerate(text.splitlines(), 1):
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) != 2 or not SHA256_HEX_RE.match(parts[0]):
                errors.append("third_party: invalid pin line engine/{}:{}".format(fname, lineno))
                continue
            sha, leaf = parts
            if "/" in leaf or "\\" in leaf or ".." in leaf:
                errors.append("third_party: invalid leaf {!r} in engine/{}:{}".format(leaf, fname, lineno))
                continue
            if leaf in fixed_deps_pins:
                errors.append("third_party: duplicate pin for {} in engine/{}".format(leaf, fname))
                continue
            fixed_deps_pins[leaf] = (fname, sha)
            file_entries += 1
        if fname in required_arm64_files and file_entries == 0:
            errors.append("third_party: empty required pin file engine/{}".format(fname))

    deps_sha_path = os.path.join(engine_dir, "deps.sha256")
    try:
        deps_text = _read_text_nofollow(deps_sha_path)
    except Exception as exc:
        errors.append("third_party: cannot read engine/deps.sha256: {}".format(exc))
    else:
        mvk_shas: List[str] = []
        for lineno, raw_line in enumerate(deps_text.splitlines(), 1):
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) == 2 and parts[1] == "libMoltenVK.dylib":
                if not SHA256_HEX_RE.match(parts[0]):
                    errors.append("third_party: invalid libMoltenVK.dylib sha in engine/deps.sha256:{}".format(lineno))
                else:
                    mvk_shas.append(parts[0])
        if len(mvk_shas) != 1:
            errors.append("third_party: expected 1 libMoltenVK.dylib pin in engine/deps.sha256, found {}".format(len(mvk_shas)))
        else:
            vulkan_pin = ("deps.sha256", mvk_shas[0])

    ffmpeg_script_path = os.path.join(repo_root, "engine", "media", "ffmpeg", "build.sh")
    try:
        ff_text = _read_text_nofollow(ffmpeg_script_path)
    except Exception as exc:
        errors.append("third_party: cannot read {}: {}".format(FFMPEG_PIN_REL, exc))
    else:
        ff_shas: List[str] = []
        for raw_line in ff_text.splitlines():
            m = FFMPEG_SHA256_RE.match(raw_line.strip())
            if m:
                ff_shas.append(m.group(1))
        if len(ff_shas) != 1:
            errors.append("third_party: expected 1 SHA256 pin in {}, found {}".format(FFMPEG_PIN_REL, len(ff_shas)))
        else:
            for leaf in FFMPEG_LEAVES:
                ffmpeg_pins[leaf] = (FFMPEG_PIN_REL, ff_shas[0])

    return fixed_deps_pins, vulkan_pin, ffmpeg_pins, errors


def _find_linked_sha(
    components: Dict[str, Any],
    owners: Dict[str, List[Tuple[str, str]]],
    rel: str,
    lib_name: str,
) -> Optional[str]:
    candidate_comps: List[Any] = []
    for cname, _ in owners.get(rel, ()):
        comp_obj = components.get(cname)
        if comp_obj is not None and comp_obj not in candidate_comps:
            candidate_comps.append(comp_obj)
    for comp_obj in candidate_comps:
        if not isinstance(comp_obj, dict):
            continue
        clinked = comp_obj.get("linked")
        if not isinstance(clinked, dict):
            continue
        rel_libs = clinked.get(rel)
        if not isinstance(rel_libs, dict):
            continue
        sha = rel_libs.get(lib_name)
        if isinstance(sha, str) and SHA256_HEX_RE.match(sha):
            return sha
    return None


def _is_valid_input_pathspec(p: Any) -> bool:
    """Return True if p is a safe repo-relative pathspec for git diff."""
    if not isinstance(p, str) or not p or "\x00" in p:
        return False
    if p.startswith("-") or p.startswith("/") or p.endswith("/"):
        return False
    for seg in p.split("/"):
        if seg in ("", ".", ".."):
            return False
    return True


def check_engine(
    wine_app: str,
    repo_root: str,
    freeze_sha: str,
    mode: str,
    canary_file: Optional[str] = None,
    wow64: bool = False,
) -> int:
    """Run all engine identity checks and print BAD/WARN diagnostics plus the final verdict."""
    bad_count = 0

    def bad(msg: str) -> None:
        nonlocal bad_count
        bad_count += 1
        print("BAD {}".format(msg))

    def warn(msg: str) -> None:
        print("WARN {}".format(msg))

    def problem(msg: str) -> None:
        if mode == "release":
            bad(msg)
        else:
            warn(msg)

    app_abs = os.path.abspath(wine_app)
    engine_dir = os.path.dirname(app_abs)
    engine_name = os.path.basename(engine_dir)
    contents_dir = os.path.join(app_abs, "Contents")
    res_dir = os.path.join(contents_dir, "Resources")
    wine_dir = os.path.join(res_dir, "wine")

    if not os.path.lexists(engine_dir) or not os.path.isdir(engine_dir):
        bad("engine directory does not exist: {}".format(engine_dir))
        print("engine-stamp: REFUSED ({} problems)".format(bad_count))
        return 1

    # 1. Markers (always BAD in both release and dev modes).
    if "-lane-" in engine_name.lower():
        bad("marker: engine directory name contains '-lane-': {}".format(engine_name))

    for dirpath, dirnames, filenames in os.walk(engine_dir, followlinks=False):
        dirnames.sort()
        filenames.sort()
        real_dirs: List[str] = []
        for entry in dirnames:
            full = os.path.join(dirpath, entry)
            low = entry.lower()
            if low in MARKER_EXACT_NAMES or low.endswith(MARKER_SUFFIX):
                rel = os.path.relpath(full, engine_dir).replace(os.sep, "/")
                bad("marker: forbidden lane/temp entry: {}".format(rel))
            st = os.lstat(full)
            if stat.S_ISDIR(st.st_mode) and not stat.S_ISLNK(st.st_mode):
                real_dirs.append(entry)
        dirnames[:] = real_dirs

        for entry in filenames:
            low = entry.lower()
            if low in MARKER_EXACT_NAMES or low.endswith(MARKER_SUFFIX):
                rel = os.path.relpath(os.path.join(dirpath, entry), engine_dir).replace(os.sep, "/")
                bad("marker: forbidden lane/temp entry: {}".format(rel))

    # 2. Unknown entries and symlinks at engine root and Contents/Resources.
    for entry in sorted(os.listdir(engine_dir)):
        st = os.lstat(os.path.join(engine_dir, entry))
        if stat.S_ISLNK(st.st_mode):
            problem("symlink at engine root: {}".format(entry))
        if entry not in ALLOWED_ENGINE_ROOT_ENTRIES:
            problem("unknown entry at engine root: {}".format(entry))

    res_ok = True
    for d, label_dir, allowed in (
        (app_abs, "Wine.app", ALLOWED_WINE_APP_ENTRIES),
        (contents_dir, "Wine.app/Contents", ALLOWED_CONTENTS_ENTRIES),
        (res_dir, "Contents/Resources", ALLOWED_RESOURCES_ENTRIES),
    ):
        if not os.path.lexists(d):
            problem("missing engine bundle directory: {}".format(d))
            res_ok = False
            break
        st = os.lstat(d)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            problem("bundle directory is a symlink or non-directory: {}".format(d))
            res_ok = False
            break
        for entry in sorted(os.listdir(d)):
            est = os.lstat(os.path.join(d, entry))
            if stat.S_ISLNK(est.st_mode):
                problem("symlink in {}: {}".format(label_dir, entry))
            if entry not in allowed:
                problem("unknown entry in {}: {}".format(label_dir, entry))

    wine_ok = False
    if res_ok and os.path.lexists(wine_dir):
        wst = os.lstat(wine_dir)
        if stat.S_ISDIR(wst.st_mode) and not stat.S_ISLNK(wst.st_mode):
            wine_ok = True
        else:
            problem("Contents/Resources/wine is not a real directory")
    elif res_ok:
        problem("missing Contents/Resources/wine")

    # 3. Stamp presence, schema 1, and label agreement with engine dir and vmmate-engine.json.
    eng_json_path = os.path.join(res_dir, ENGINE_JSON_FILENAME)
    actual_eng_json_sha: Optional[str] = None
    actual_eng_json_base_sha: Optional[str] = None
    eng_json_obj: Optional[Dict[str, Any]] = None
    if res_ok:
        if not os.path.lexists(eng_json_path):
            problem("missing {}".format(ENGINE_JSON_FILENAME))
        else:
            try:
                eng_json_bytes = _read_bytes_nofollow(eng_json_path)
                actual_eng_json_sha = hashlib.sha256(eng_json_bytes).hexdigest()
                eng_json = json.loads(eng_json_bytes.decode("utf-8"))
                if not isinstance(eng_json, dict):
                    problem("{} is not a JSON object".format(ENGINE_JSON_FILENAME))
                else:
                    eng_json_obj = eng_json
                    actual_eng_json_base_sha = _canonical_engine_json_base_hash(eng_json_bytes)
                    eng_json_name = eng_json.get("name")
                    if eng_json_name != engine_name:
                        problem(
                            "label mismatch: {} name {!r} != engine dir {!r}".format(
                                ENGINE_JSON_FILENAME, eng_json_name, engine_name
                            )
                        )
                    if "carriers" in eng_json:
                        cmeta = eng_json.get("carriers")
                        if (
                            not isinstance(cmeta, dict)
                            or set(cmeta.keys()) != {"dir", "count"}
                            or cmeta.get("dir") != "lib/wine/aarch64-carriers"
                            or not isinstance(cmeta.get("count"), int)
                            or isinstance(cmeta.get("count"), bool)
                            or cmeta.get("count", -1) < 0
                        ):
                            problem("{} has invalid carriers field".format(ENGINE_JSON_FILENAME))
            except Exception as exc:
                problem("cannot read {}: {}".format(ENGINE_JSON_FILENAME, exc))

    stamp: Optional[Dict[str, Any]] = None
    stamp_path = os.path.join(res_dir, STAMP_FILENAME)
    if res_ok:
        if not os.path.lexists(stamp_path):
            problem("missing engine stamp: {}".format(STAMP_FILENAME))
        else:
            try:
                loaded = _read_json_nofollow(stamp_path)
                if not isinstance(loaded, dict):
                    problem("{} is not a JSON object".format(STAMP_FILENAME))
                else:
                    stamp = loaded
            except Exception as exc:
                problem("cannot read {}: {}".format(STAMP_FILENAME, exc))

    components: Optional[Dict[str, Any]] = None
    if stamp is not None:
        if stamp.get("schema") != STAMP_SCHEMA:
            problem("unsupported stamp schema: {!r}".format(stamp.get("schema")))
        if stamp.get("label") != engine_name:
            problem(
                "label mismatch: stamp label {!r} != engine dir {!r}".format(
                    stamp.get("label"), engine_name
                )
            )
        stamped_eng_sha = stamp.get("engine_json_sha256")
        if stamped_eng_sha is None:
            problem("stamp missing engine_json_sha256 for {}".format(ENGINE_JSON_FILENAME))
        elif not isinstance(stamped_eng_sha, str) or not SHA256_HEX_RE.match(stamped_eng_sha):
            problem("stamp has invalid engine_json_sha256: {!r}".format(stamped_eng_sha))
        elif actual_eng_json_sha is not None and actual_eng_json_sha != stamped_eng_sha:
            problem(
                "{} digest mismatch (stamp {} != actual {})".format(
                    ENGINE_JSON_FILENAME, stamped_eng_sha, actual_eng_json_sha
                )
            )
        raw_components = stamp.get("components")
        if not isinstance(raw_components, dict):
            problem("stamp components field is not an object")
        else:
            components = raw_components

    # Verify freeze commit once so component checks and canary checks share a validated SHA.
    freeze_valid = False
    if not HEX_COMMIT_RE.match(freeze_sha):
        problem("invalid --freeze commit sha: {!r}".format(freeze_sha))
    else:
        r_freeze = subprocess.run(
            ["git", "-C", repo_root, "cat-file", "-e", "{}^{{commit}}".format(freeze_sha)],
            capture_output=True,
            text=True,
            check=False,
        )
        if r_freeze.returncode != 0:
            problem("freeze commit {!r} not found in repo {}".format(freeze_sha, repo_root))
        else:
            freeze_valid = True

    if res_ok:
        build_path = os.path.join(res_dir, "BUILD")
        repo_build_path = os.path.join(repo_root, "engine", "BUILD")
        got_build: Optional[str] = None
        if not os.path.lexists(build_path):
            problem("missing BUILD")
        else:
            try:
                cand = _read_text_nofollow(build_path, max_bytes=1024).strip()
                if not BUILD_NUM_RE.match(cand):
                    problem("invalid BUILD: {!r}".format(cand))
                else:
                    got_build = cand
            except Exception as exc:
                problem("cannot read BUILD: {}".format(exc))
        repo_build: Optional[str] = None
        if not os.path.lexists(repo_build_path):
            problem("BUILD: missing repo engine/BUILD")
        else:
            try:
                cand = _read_text_nofollow(repo_build_path, max_bytes=1024).strip()
                if not BUILD_NUM_RE.match(cand):
                    problem("BUILD: invalid repo engine/BUILD: {!r}".format(cand))
                else:
                    repo_build = cand
            except Exception as exc:
                problem("BUILD: cannot read repo engine/BUILD: {}".format(exc))
        freeze_build: Optional[str] = None
        if freeze_valid:
            r_fb = subprocess.run(
                ["git", "-C", repo_root, "show", "{}:engine/BUILD".format(freeze_sha)],
                capture_output=True,
                text=True,
                check=False,
            )
            if r_fb.returncode != 0:
                problem("BUILD: missing engine/BUILD at freeze {}".format(freeze_sha[:12]))
            else:
                cand = r_fb.stdout.strip()
                if not BUILD_NUM_RE.match(cand):
                    problem("BUILD: invalid engine/BUILD at freeze {}: {!r}".format(freeze_sha[:12], cand))
                else:
                    freeze_build = cand
        if got_build is not None:
            if repo_build is not None and got_build != repo_build:
                problem("BUILD mismatch: engine {!r} != repo engine/BUILD {!r}".format(got_build, repo_build))
            elif freeze_build is not None and got_build != freeze_build:
                problem(
                    "BUILD mismatch: engine {!r} != freeze {} engine/BUILD {!r}".format(
                        got_build, freeze_sha[:12], freeze_build
                    )
                )

    # 4. Coverage: every regular file/symlink under wine/ is owned by exactly one component
    # and its content hash matches; every recorded file exists.
    actual_paths: Set[str] = set()
    if wine_ok:
        actual_paths = set(_walk_entries_nofollow(wine_dir))
        bad_symlinks: List[Tuple[str, str]] = []
        for rel in sorted(actual_paths):
            full = os.path.join(wine_dir, rel)
            if stat.S_ISLNK(os.lstat(full).st_mode):
                err = _check_wine_symlink(wine_dir, rel)
                if err is not None:
                    bad_symlinks.append((rel, err))
        for rel, err in bad_symlinks[:MAX_REPORTED_PER_KIND]:
            problem("symlink {}: {}".format(err, rel))
        if len(bad_symlinks) > MAX_REPORTED_PER_KIND:
            problem(
                "symlink: ... and {} more invalid symlinks (total {})".format(
                    len(bad_symlinks) - MAX_REPORTED_PER_KIND, len(bad_symlinks)
                )
            )

    owners: Dict[str, List[Tuple[str, str]]] = {}
    if components is not None and wine_ok:
        invalid_recorded: List[Tuple[str, str]] = []
        for comp_name in sorted(components.keys()):
            comp = components[comp_name]
            if not isinstance(comp, dict):
                problem("component {!r}: entry is not an object".format(comp_name))
                continue
            cfiles = comp.get("files")
            if not isinstance(cfiles, dict):
                problem("component {!r}: files field is not an object".format(comp_name))
                continue
            for rel, rec_hash in sorted(cfiles.items()):
                try:
                    _validate_rel_posix(rel)
                except ValueError:
                    invalid_recorded.append((comp_name, str(rel)))
                    continue
                if not isinstance(rec_hash, str):
                    invalid_recorded.append((comp_name, rel))
                    continue
                owners.setdefault(rel, []).append((comp_name, rec_hash))

        for comp_name, rel in invalid_recorded[:MAX_REPORTED_PER_KIND]:
            problem("coverage: invalid recorded path ({}): {!r}".format(comp_name, rel))
        if len(invalid_recorded) > MAX_REPORTED_PER_KIND:
            problem(
                "coverage: ... and {} more invalid recorded paths (total {})".format(
                    len(invalid_recorded) - MAX_REPORTED_PER_KIND, len(invalid_recorded)
                )
            )

        unrecorded = sorted(actual_paths - set(owners.keys()))
        missing = sorted(set(owners.keys()) - actual_paths)
        duplicates = sorted(rel for rel, lst in owners.items() if len(lst) > 1)
        mismatched: List[Tuple[str, str, str, str]] = []

        for rel in sorted(actual_paths & set(owners.keys())):
            try:
                actual_hash = content_hash(os.path.join(wine_dir, rel))
            except Exception as exc:
                actual_hash = "<error: {}>".format(exc)
            for comp_name, rec_hash in owners[rel]:
                if actual_hash != rec_hash:
                    mismatched.append((comp_name, rel, rec_hash, actual_hash))

        for rel in unrecorded[:MAX_REPORTED_PER_KIND]:
            problem("coverage: unrecorded file: {}".format(rel))
        if len(unrecorded) > MAX_REPORTED_PER_KIND:
            problem(
                "coverage: ... and {} more unrecorded files (total {})".format(
                    len(unrecorded) - MAX_REPORTED_PER_KIND, len(unrecorded)
                )
            )

        for rel in missing[:MAX_REPORTED_PER_KIND]:
            cnames = ", ".join(c for c, _ in owners[rel])
            problem("coverage: missing recorded file ({}): {}".format(cnames, rel))
        if len(missing) > MAX_REPORTED_PER_KIND:
            problem(
                "coverage: ... and {} more missing recorded files (total {})".format(
                    len(missing) - MAX_REPORTED_PER_KIND, len(missing)
                )
            )

        for rel in duplicates[:MAX_REPORTED_PER_KIND]:
            cnames = ", ".join(c for c, _ in owners[rel])
            problem("coverage: duplicate ownership ({}): {}".format(cnames, rel))
        if len(duplicates) > MAX_REPORTED_PER_KIND:
            problem(
                "coverage: ... and {} more duplicate files (total {})".format(
                    len(duplicates) - MAX_REPORTED_PER_KIND, len(duplicates)
                )
            )

        for comp_name, rel, rec_hash, actual_hash in mismatched[:MAX_REPORTED_PER_KIND]:
            problem(
                "coverage: content hash mismatch ({}): {} (recorded {}, actual {})".format(
                    comp_name, rel, rec_hash, actual_hash
                )
            )
        if len(mismatched) > MAX_REPORTED_PER_KIND:
            problem(
                "coverage: ... and {} more mismatched files (total {})".format(
                    len(mismatched) - MAX_REPORTED_PER_KIND, len(mismatched)
                )
            )

    # 5. Component commit, ancestry, input_paths diff, cleanliness, PGO, and flags.
    if components is not None:
        mandatory_input_paths: Set[str] = set(BASE_INPUT_PATHS) | {"scripts", "crates", "third_party"}
        if os.path.lexists(os.path.join(repo_root, "vendor")):
            mandatory_input_paths.add("vendor")
        elif freeze_valid:
            r_vendor = subprocess.run(
                ["git", "-C", repo_root, "cat-file", "-e", "{}:vendor".format(freeze_sha)],
                capture_output=True,
                text=True,
                check=False,
            )
            if r_vendor.returncode == 0:
                mandatory_input_paths.add("vendor")

        for comp_name in sorted(components.keys()):
            if comp_name not in KNOWN_COMPONENTS:
                problem("component {}: unknown component".format(comp_name))
            elif comp_name in DISALLOWED_COMPONENTS:
                problem("component {}: disallowed component".format(comp_name))

            comp = components[comp_name]
            if not isinstance(comp, dict):
                continue

            commit = comp.get("commit")
            if not isinstance(commit, str) or commit == "none" or not HEX_COMMIT_RE.match(commit):
                problem("component {}: invalid or missing commit {!r}".format(comp_name, commit))
            else:
                r_cat = subprocess.run(
                    ["git", "-C", repo_root, "cat-file", "-e", "{}^{{commit}}".format(commit)],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if r_cat.returncode != 0:
                    problem("component {}: commit {} not found in repo".format(comp_name, commit))
                elif freeze_valid:
                    r_anc = subprocess.run(
                        ["git", "-C", repo_root, "merge-base", "--is-ancestor", commit, freeze_sha],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if r_anc.returncode != 0:
                        problem(
                            "component {}: commit {} is not an ancestor of freeze {}".format(
                                comp_name, commit, freeze_sha
                            )
                        )
                    else:
                        input_paths = comp.get("input_paths")
                        if (
                            not isinstance(input_paths, list)
                            or not input_paths
                            or not all(_is_valid_input_pathspec(p) for p in input_paths)
                        ):
                            problem("component {}: missing or invalid input_paths".format(comp_name))
                            checked_paths = sorted(mandatory_input_paths)
                        else:
                            checked_paths = sorted(set(input_paths) | mandatory_input_paths)
                        r_diff = subprocess.run(
                            ["git", "-C", repo_root, "diff", "--quiet", commit, freeze_sha, "--"]
                            + checked_paths,
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        if r_diff.returncode != 0:
                            r_names = subprocess.run(
                                [
                                    "git",
                                    "-C",
                                    repo_root,
                                    "diff",
                                    "--name-only",
                                    commit,
                                    freeze_sha,
                                    "--",
                                ]
                                + checked_paths,
                                capture_output=True,
                                text=True,
                                check=False,
                            )
                            changed = [
                                line.strip()
                                for line in r_names.stdout.splitlines()
                                if line.strip()
                            ]
                            shown = ", ".join(changed[:MAX_REPORTED_DIFF_PATHS])
                            extra = (
                                " (+{} more)".format(len(changed) - MAX_REPORTED_DIFF_PATHS)
                                if len(changed) > MAX_REPORTED_DIFF_PATHS
                                else ""
                            )
                            problem(
                                "component {}: input_paths changed between {} and {}: {}{}".format(
                                    comp_name, commit[:12], freeze_sha[:12], shown or "<diff error>", extra
                                )
                            )

            if comp.get("clean") is not True:
                problem("component {}: dirty source tree (clean={!r})".format(comp_name, comp.get("clean")))

            pgo_val = comp.get("pgo")
            if pgo_val == "gen":
                problem("component {}: instrumented PGO build (pgo=gen)".format(comp_name))
            elif pgo_val not in ("use", "none"):
                problem("component {}: invalid pgo value {!r}".format(comp_name, pgo_val))

            cflags = comp.get("flags")
            if cflags is None:
                cflags = {}
            if not isinstance(cflags, dict):
                problem("component {}: flags field is not an object".format(comp_name))
            else:
                for key in FORBIDDEN_NONEMPTY_FLAGS:
                    val = cflags.get(key)
                    if val is not None and str(val) != "":
                        problem("component {}: forbidden build flag {}={!r}".format(comp_name, key, val))
                if str(cflags.get("VMMATE_PGO", "") or "") == "gen":
                    problem("component {}: forbidden build flag VMMATE_PGO=gen".format(comp_name))
                if pgo_val == "use" and str(cflags.get("PGO_RUSTC_CHECK", "") or "") != "1":
                    problem(
                        "component {}: pgo=use missing required PGO_RUSTC_CHECK=1".format(comp_name)
                    )

    # 6. wine-install component, lane_patches empty, series_sha256 == expected,
    # manifest base identity, PE_MARCH, and winemagic arch.
    if components is not None:
        wi = components.get("wine-install")
        if not isinstance(wi, dict):
            problem("missing required component: wine-install")
        else:
            lp = wi.get("lane_patches")
            if not isinstance(lp, list):
                problem("wine-install: missing or invalid lane_patches")
            elif lp:
                problem(
                    "wine-install: built with lane patches: {}".format(
                        ", ".join(str(x) for x in lp)
                    )
                )

            got_series = wi.get("series_sha256")
            if not isinstance(got_series, str) or not SHA256_HEX_RE.match(got_series):
                problem("wine-install: missing or invalid series_sha256 {!r}".format(got_series))
            else:
                try:
                    expected_series = series_digest_engine_dir(os.path.join(repo_root, "engine"))
                except Exception as exc:
                    problem("wine-install: failed to compute expected series digest: {}".format(exc))
                else:
                    if got_series != expected_series:
                        problem(
                            "wine-install: series_sha256 mismatch (stamp {} != expected {})".format(
                                got_series, expected_series
                            )
                        )

            wi_flags = wi.get("flags") if isinstance(wi.get("flags"), dict) else {}
            got_march = str(wi_flags.get("VMM_PE_MARCH", "") or "")
            if got_march != FROZEN_PE_MARCH:
                problem(
                    "wine-install: VMM_PE_MARCH={!r} != frozen default {!r}".format(
                        got_march, FROZEN_PE_MARCH
                    )
                )

            wi_ej_base = wi.get("engine_json_base_sha256")
            if not isinstance(wi_ej_base, str) or not SHA256_HEX_RE.match(wi_ej_base):
                problem("wine-install: missing or invalid engine_json_base_sha256")
            elif actual_eng_json_base_sha is not None and actual_eng_json_base_sha != wi_ej_base:
                problem(
                    "{} base content mismatch vs wine-install ({} != {})".format(
                        ENGINE_JSON_FILENAME, actual_eng_json_base_sha, wi_ej_base
                    )
                )

        wi_flags_eff = wi.get("flags") if isinstance(wi, dict) and isinstance(wi.get("flags"), dict) else {}
        is_wow_or_arm64ec = (
            wow64
            or str(wi_flags_eff.get("VMM_WOW64", "") or "") == "1"
            or str(wi_flags_eff.get("VMM_ARM64EC", "") or "") == "1"
            or (
                wine_ok
                and (
                    os.path.lexists(os.path.join(wine_dir, "lib/wine/i386-windows/ntdll.dll"))
                    or os.path.lexists(os.path.join(wine_dir, "lib/wine/i386-windows/winemagic.drv"))
                )
            )
            or (
                isinstance(eng_json_obj, dict)
                and isinstance(eng_json_obj.get("pe_archs"), list)
                and any(a in ("i386", "arm64ec") for a in eng_json_obj["pe_archs"])
            )
        )
        wm_comp = components.get("winemagic")
        if isinstance(wm_comp, dict) and is_wow_or_arm64ec:
            wm_flags = wm_comp.get("flags") if isinstance(wm_comp.get("flags"), dict) else {}
            wm_arch = str(wm_flags.get("WINEMAGIC_ARCH", "") or "")
            if wm_arch != "arm64x":
                problem(
                    "component winemagic: WINEMAGIC_ARCH={!r} != required 'arm64x' for WoW/ARM64EC".format(
                        wm_arch
                    )
                )

        ws_sign = components.get("wine-install-sign")
        if ws_sign is not None:
            if not isinstance(ws_sign, dict):
                problem("wine-install-sign: entry is not an object")
            else:
                ws_files = ws_sign.get("files")
                if not isinstance(ws_files, dict) or ws_files:
                    problem("wine-install-sign: must not own files")
                resigned = ws_sign.get("resigned_files")
                if (
                    not isinstance(resigned, dict)
                    or set(resigned.keys()) != {"bin/wineserver"}
                    or not isinstance(resigned.get("bin/wineserver"), str)
                ):
                    problem("wine-install-sign: missing or invalid resigned_files for bin/wineserver")
                else:
                    wi_files = wi.get("files") if isinstance(wi, dict) else None
                    wi_ws_hash = wi_files.get("bin/wineserver") if isinstance(wi_files, dict) else None
                    if not isinstance(wi_ws_hash, str):
                        problem("wine-install-sign: existing wine-install hash for bin/wineserver is absent")
                    elif resigned["bin/wineserver"] != wi_ws_hash:
                        problem(
                            "wine-install-sign: bin/wineserver hash {} != wine-install hash {}".format(
                                resigned["bin/wineserver"], wi_ws_hash
                            )
                        )

    # 7. Identity of the loaded set, libvmmate_ntmem.a linked records,
    # and share/wine/wine.inf Wow64 defaults.
    if components is not None and wine_ok:
        required_map: Dict[str, Tuple[str, ...]] = dict(LOADED_SET)
        for rel, allowed_owners in LOADED_SET_WOW64.items():
            full = os.path.join(wine_dir, rel)
            if wow64 or os.path.lexists(full):
                required_map[rel] = allowed_owners

        for rel, allowed_owners in sorted(required_map.items()):
            full = os.path.join(wine_dir, rel)
            if not os.path.lexists(full):
                problem("loaded set: missing required file: {}".format(rel))
                continue
            try:
                _ensure_no_intermediate_symlinks(wine_dir, rel)
                lst = os.lstat(full)
            except (OSError, ValueError) as exc:
                problem("loaded set: {} invalid path: {}".format(rel, exc))
                continue
            if stat.S_ISLNK(lst.st_mode) or not stat.S_ISREG(lst.st_mode):
                problem("loaded set: {} is not a regular file".format(rel))
                continue
            rel_owners = [c for c, _ in owners.get(rel, ())]
            if len(rel_owners) != 1 or rel_owners[0] not in allowed_owners:
                problem(
                    "loaded set: {} owned by {!r}, expected {}".format(
                        rel, rel_owners, " or ".join(allowed_owners)
                    )
                )

        ntmem_shas: Dict[str, str] = {}
        for rel in REQUIRED_NTMEM_LINKED:
            sha = _find_linked_sha(components, owners, rel, "libvmmate_ntmem.a")
            if sha is None:
                problem("loaded set: {} missing linked record for libvmmate_ntmem.a".format(rel))
            else:
                ntmem_shas[rel] = sha
        if len(ntmem_shas) == len(REQUIRED_NTMEM_LINKED):
            if len(set(ntmem_shas.values())) != 1:
                problem(
                    "loaded set: libvmmate_ntmem.a digest mismatch between {} ({}) and {} ({})".format(
                        REQUIRED_NTMEM_LINKED[0],
                        ntmem_shas[REQUIRED_NTMEM_LINKED[0]],
                        REQUIRED_NTMEM_LINKED[1],
                        ntmem_shas[REQUIRED_NTMEM_LINKED[1]],
                    )
                )

        a64_ntdll_rel = "lib/wine/aarch64-windows/ntdll.dll"
        for lib_name in REQUIRED_NTDLL_LINKED_AARCH64:
            if _find_linked_sha(components, owners, a64_ntdll_rel, lib_name) is None:
                problem("loaded set: {} missing linked record for {}".format(a64_ntdll_rel, lib_name))

        i386_ntdll_rel = "lib/wine/i386-windows/ntdll.dll"
        if wow64 or os.path.lexists(os.path.join(wine_dir, i386_ntdll_rel)):
            for lib_name in REQUIRED_NTDLL_LINKED_I386:
                if _find_linked_sha(components, owners, i386_ntdll_rel, lib_name) is None:
                    problem("loaded set: {} missing linked record for {}".format(i386_ntdll_rel, lib_name))

        # Enforce immutable wine-install linked product content hashes across direct products,
        # loader & game variants, and saved Wine audio/winedmo fallbacks.
        wi_comp_prod = components.get("wine-install")
        if isinstance(wi_comp_prod, dict):
            wi_products = wi_comp_prod.get("products")
            if not isinstance(wi_products, dict):
                problem("wine-install: missing or invalid products evidence")
            else:
                for pk, pv in sorted(wi_products.items()):
                    if pk not in WINE_PRODUCT_KEYS or not isinstance(pv, str) or not CH1_HASH_RE.match(pv):
                        problem("wine-install: invalid product entry {!r}={!r}".format(pk, pv))

                def check_product_file(rel: str, prod_key: str, allowed_owners: Tuple[str, ...]) -> None:
                    want_h = wi_products.get(prod_key)
                    if not isinstance(want_h, str) or not CH1_HASH_RE.match(want_h):
                        problem("product: wine-install missing product hash for {}".format(prod_key))
                        return
                    full_p = os.path.join(wine_dir, rel)
                    if not os.path.lexists(full_p):
                        problem("product: missing required file {} (expected {})".format(rel, prod_key))
                        return
                    try:
                        _ensure_no_intermediate_symlinks(wine_dir, rel)
                        pst = os.lstat(full_p)
                    except (OSError, ValueError) as exc:
                        problem("product: {} invalid path: {}".format(rel, exc))
                        return
                    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISREG(pst.st_mode):
                        problem("product: {} is not a regular file".format(rel))
                        return
                    rel_owners = [c for c, _ in owners.get(rel, ())]
                    if len(rel_owners) != 1 or rel_owners[0] not in allowed_owners:
                        problem(
                            "product: {} owned by {!r}, expected {}".format(
                                rel, rel_owners, " or ".join(allowed_owners)
                            )
                        )
                    try:
                        got_h = content_hash(full_p)
                    except Exception as exc:
                        problem("product: cannot hash {}: {}".format(rel, exc))
                        return
                    if got_h != want_h:
                        problem(
                            "product: {} content hash {} != wine-install {} ({})".format(
                                rel, got_h, prod_key, want_h
                            )
                        )

                for prod_key, _b_rel, inst_rel, wow_only in WINE_PRODUCT_SPECS:
                    if prod_key in ("loader-wine", "loader-wine-low", "winecoreaudio.so", "winedmo.so"):
                        continue
                    if inst_rel is None:
                        continue
                    if not wow_only or wow64 or os.path.lexists(os.path.join(wine_dir, inst_rel)):
                        check_product_file(inst_rel, prod_key, ("wine-install",))

                dns_wine = wi_products.get("dnsapi.so")
                if dns_wine and ("wine-install", dns_wine) in owners.get("lib/wine/aarch64-unix/dnsapi.so", ()):
                    problem("product: Rust DNS driver is identical to the Wine fallback")

                if not isinstance(wi_products.get("loader-wine"), str) or not CH1_HASH_RE.match(
                    str(wi_products.get("loader-wine"))
                ):
                    problem("product: wine-install missing product hash for loader-wine")
                if not isinstance(wi_products.get("loader-wine-low"), str) or not CH1_HASH_RE.match(
                    str(wi_products.get("loader-wine-low"))
                ):
                    problem("product: wine-install missing product hash for loader-wine-low")

                def check_loader_symlink(rel: str, expected_target: str) -> None:
                    full_l = os.path.join(wine_dir, rel)
                    if not os.path.lexists(full_l):
                        problem("product: missing required loader symlink: {}".format(rel))
                        return
                    try:
                        _ensure_no_intermediate_symlinks(wine_dir, rel)
                        lst = os.lstat(full_l)
                    except (OSError, ValueError) as exc:
                        problem("product: {} invalid path: {}".format(rel, exc))
                        return
                    if not stat.S_ISLNK(lst.st_mode):
                        problem("product: {} must be a symlink to {!r}".format(rel, expected_target))
                    else:
                        got_target = os.readlink(full_l)
                        if got_target != expected_target:
                            problem(
                                "product: {} symlink target is {!r}, expected {!r}".format(
                                    rel, got_target, expected_target
                                )
                            )
                    rel_owners = [c for c, _ in owners.get(rel, ())]
                    if len(rel_owners) != 1 or rel_owners[0] != "loader":
                        problem("product: {} owned by {!r}, expected loader".format(rel, rel_owners))

                loader_comp = components.get("loader")
                loader_app_rel = "lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine"
                loader_game_rel = "lib/wine/aarch64-unix/wine-game.app/Contents/MacOS/wine"
                loader_low_app_rel = "lib/wine/aarch64-unix/wine-low.app/Contents/MacOS/wine"
                loader_low_game_rel = "lib/wine/aarch64-unix/wine-low-game.app/Contents/MacOS/wine"
                loader_bare_rel = "lib/wine/aarch64-unix/wine"
                loader_low_bare_rel = "lib/wine/aarch64-unix/wine-low"
                loader_game_link_rel = "lib/wine/aarch64-unix/wine-game"
                loader_low_game_link_rel = "lib/wine/aarch64-unix/wine-low-game"
                loader_bin_rel = "bin/wine"
                loader_bundled = (
                    loader_comp is not None
                    or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine.app"))
                    or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-game.app"))
                    or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-low.app"))
                    or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-low-game.app"))
                    or os.path.lexists(os.path.join(wine_dir, loader_game_link_rel))
                    or os.path.lexists(os.path.join(wine_dir, loader_low_game_link_rel))
                )
                if loader_bundled:
                    check_product_file(loader_app_rel, "loader-wine", ("loader",))
                    check_loader_symlink(loader_bare_rel, "wine.app/Contents/MacOS/wine")
                    check_loader_symlink(loader_bin_rel, "../lib/wine/aarch64-unix/wine")
                    loader_flags = (
                        loader_comp.get("flags")
                        if isinstance(loader_comp, dict) and isinstance(loader_comp.get("flags"), dict)
                        else {}
                    )
                    game_enabled = str(loader_flags.get("VMM_LOADER_GAME", "") or "") == "1"
                    if (
                        game_enabled
                        or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-game.app"))
                        or os.path.lexists(os.path.join(wine_dir, loader_game_link_rel))
                    ):
                        check_product_file(loader_game_rel, "loader-wine", ("loader",))
                        check_loader_symlink(loader_game_link_rel, "wine-game.app/Contents/MacOS/wine")
                    has_low_app = os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-low.app"))
                    if has_low_app:
                        check_product_file(loader_low_app_rel, "loader-wine-low", ("loader",))
                    if (
                        (game_enabled and has_low_app)
                        or os.path.lexists(os.path.join(wine_dir, "lib/wine/aarch64-unix/wine-low-game.app"))
                        or os.path.lexists(os.path.join(wine_dir, loader_low_game_link_rel))
                    ):
                        check_product_file(loader_low_game_rel, "loader-wine-low", ("loader",))
                        check_loader_symlink(loader_low_game_link_rel, "wine-low-game.app/Contents/MacOS/wine")
                    if os.path.lexists(os.path.join(wine_dir, loader_low_bare_rel)):
                        if has_low_app:
                            problem("product: stale bare {} alongside wine-low.app".format(loader_low_bare_rel))
                        else:
                            check_product_file(loader_low_bare_rel, "loader-wine-low", ("wine-install", "loader"))
                else:
                    check_product_file(loader_bare_rel, "loader-wine", ("wine-install",))
                    if os.path.lexists(os.path.join(wine_dir, loader_low_bare_rel)):
                        check_product_file(loader_low_bare_rel, "loader-wine-low", ("wine-install",))

                audio_fallback_rel = "lib/wine/aarch64-unix/winecoreaudio_wine.so"
                audio_rel = "lib/wine/aarch64-unix/winecoreaudio.so"
                if ("audio" in components) or os.path.lexists(os.path.join(wine_dir, audio_fallback_rel)):
                    check_product_file(audio_fallback_rel, "winecoreaudio.so", ("audio",))
                else:
                    check_product_file(audio_rel, "winecoreaudio.so", ("wine-install",))

                winedmo_fallback_rel = "lib/wine/aarch64-unix/winedmo.so.wine"
                winedmo_rel = "lib/wine/aarch64-unix/winedmo.so"
                if ("media" in components) or os.path.lexists(os.path.join(wine_dir, winedmo_fallback_rel)):
                    check_product_file(winedmo_fallback_rel, "winedmo.so", ("media",))
                else:
                    check_product_file(winedmo_rel, "winedmo.so", ("wine-install",))

        wine_inf_rel = "share/wine/wine.inf"
        wine_inf_path = os.path.join(wine_dir, wine_inf_rel)
        if not os.path.lexists(wine_inf_path):
            problem("wine.inf: missing share/wine/wine.inf")
        else:
            try:
                _ensure_no_intermediate_symlinks(wine_dir, wine_inf_rel)
                ist = os.lstat(wine_inf_path)
            except (OSError, ValueError) as exc:
                problem("wine.inf: share/wine/wine.inf invalid path: {}".format(exc))
                ist = None
            if ist is not None and (stat.S_ISLNK(ist.st_mode) or not stat.S_ISREG(ist.st_mode)):
                problem("wine.inf: share/wine/wine.inf is not a regular file")
            elif ist is not None:
                inf_lines = _read_text_nofollow(wine_inf_path, errors="replace").splitlines()
                in_arm64_sec = False
                saw_arm64_sec = False
                found_inf: Dict[str, List[str]] = {"amd64": [], "x86": []}
                for line in inf_lines:
                    stripped = line.strip()
                    if not stripped or stripped.startswith(";"):
                        continue
                    msec = INF_SECTION_RE.match(stripped)
                    if msec:
                        sec_name = msec.group(1).strip().lower()
                        in_arm64_sec = sec_name == "currentversionwow64.ntarm64"
                        if in_arm64_sec:
                            saw_arm64_sec = True
                        continue
                    if not in_arm64_sec:
                        continue
                    mkey = WOW64_INF_KEY_RE.match(stripped)
                    if not mkey:
                        continue
                    m = WOW64_INF_RE.match(stripped)
                    if not m:
                        problem(
                            "wine.inf: malformed Wow64\\{} entry in [CurrentVersionWow64.ntarm64]".format(
                                mkey.group(1).lower()
                            )
                        )
                        continue
                    arch = m.group(1).lower()
                    dll = (m.group(2) or m.group(3) or "").strip()
                    found_inf[arch].append(dll)

                if not saw_arm64_sec:
                    problem("wine.inf: missing [CurrentVersionWow64.ntarm64] section")
                else:
                    for arch, (want_dll, want_owner) in sorted(EXPECTED_WOW64_INF.items()):
                        vals = found_inf[arch]
                        if not vals:
                            problem(
                                "wine.inf: missing Wow64\\{} entry in [CurrentVersionWow64.ntarm64]".format(
                                    arch
                                )
                            )
                            continue
                        if len(vals) > 1:
                            problem(
                                "wine.inf: duplicate Wow64\\{} entries in [CurrentVersionWow64.ntarm64]: {!r}".format(
                                    arch, vals
                                )
                            )
                            continue
                        dll = vals[0]
                        if not dll or "/" in dll or "\\" in dll or ".." in dll:
                            problem("wine.inf: invalid Wow64\\{} default {!r}".format(arch, dll))
                            continue
                        if dll.lower() != want_dll.lower():
                            problem(
                                "wine.inf: Wow64\\{} default {!r} in [CurrentVersionWow64.ntarm64] != expected {!r}".format(
                                    arch, dll, want_dll
                                )
                            )
                            continue
                        dll_rel = "lib/wine/aarch64-windows/{}".format(want_dll)
                        dll_full = os.path.join(wine_dir, dll_rel)
                        if not os.path.lexists(dll_full):
                            problem(
                                "wine.inf: Wow64\\{} default {!r} does not exist at {}".format(
                                    arch, dll, dll_rel
                                )
                            )
                            continue
                        dst = os.lstat(dll_full)
                        if stat.S_ISLNK(dst.st_mode) or not stat.S_ISREG(dst.st_mode):
                            problem(
                                "wine.inf: Wow64\\{} default {!r} ({}) is not a regular file".format(
                                    arch, dll, dll_rel
                                )
                            )
                            continue
                        dll_owners = [c for c, _ in owners.get(dll_rel, ())]
                        if len(dll_owners) != 1 or dll_owners[0] != want_owner:
                            problem(
                                "wine.inf: Wow64\\{} default {!r} ({}) is outside loaded set owner {}".format(
                                    arch, dll, dll_rel, want_owner
                                )
                            )

    if components is not None:
        fixed_deps_pins, vulkan_pin, expected_ffmpeg_pins, pin_errors = _load_expected_third_party_pins(repo_root)
        for perr in pin_errors:
            problem(perr)
        expected_deps_pins: Dict[str, Tuple[str, str]] = dict(fixed_deps_pins)
        if vulkan_pin is not None:
            expected_deps_pins["libMoltenVK.dylib"] = vulkan_pin

        for comp_name in sorted(components.keys()):
            comp = components[comp_name]
            if not isinstance(comp, dict):
                continue
            tp = comp.get("third_party")
            if tp is None:
                continue
            if not isinstance(tp, dict):
                problem("component {}: third_party field is not an object".format(comp_name))
                continue
            for leaf in sorted(tp.keys()):
                info = tp[leaf]
                if not isinstance(info, dict):
                    problem("component {}: invalid third_party entry for {}".format(comp_name, leaf))
                    continue
                pin = info.get("pin")
                sha256_pre = info.get("sha256_pre")
                if not isinstance(pin, str) or not pin or pin == "none":
                    problem(
                        "component {}: unpinned third_party {} (pin={!r})".format(
                            comp_name, leaf, pin
                        )
                    )
                    continue
                if leaf in expected_deps_pins:
                    exp_pin, exp_sha = expected_deps_pins[leaf]
                    if comp_name != "deps":
                        problem(
                            "component {}: third_party {} must be owned by deps".format(
                                comp_name, leaf
                            )
                        )
                    if pin not in (exp_pin, "engine/{}".format(exp_pin)):
                        problem(
                            "component {}: third_party {} pin {!r} != expected {!r}".format(
                                comp_name, leaf, pin, exp_pin
                            )
                        )
                    if not isinstance(sha256_pre, str) or not SHA256_HEX_RE.match(sha256_pre) or sha256_pre != exp_sha:
                        problem(
                            "component {}: third_party {} sha256_pre {!r} != expected {}".format(
                                comp_name, leaf, sha256_pre, exp_sha
                            )
                        )
                elif leaf in expected_ffmpeg_pins:
                    exp_pin, exp_sha = expected_ffmpeg_pins[leaf]
                    if comp_name not in ("ffmpeg", "ffmpeg-glue"):
                        problem(
                            "component {}: third_party {} must be owned by ffmpeg or ffmpeg-glue".format(
                                comp_name, leaf
                            )
                        )
                    if pin != exp_pin:
                        problem(
                            "component {}: third_party {} pin {!r} != expected {!r}".format(
                                comp_name, leaf, pin, exp_pin
                            )
                        )
                    if not isinstance(sha256_pre, str) or not SHA256_HEX_RE.match(sha256_pre) or sha256_pre != exp_sha:
                        problem(
                            "component {}: third_party {} sha256_pre {!r} != expected {}".format(
                                comp_name, leaf, sha256_pre, exp_sha
                            )
                        )
                else:
                    problem(
                        "component {}: third_party {} has no pin entry in repo pin files".format(
                            comp_name, leaf
                        )
                    )

        if wine_ok:
            deps_comp = components.get("deps")
            deps_tp = (
                deps_comp.get("third_party")
                if isinstance(deps_comp, dict) and isinstance(deps_comp.get("third_party"), dict)
                else {}
            )
            deps_flags = (
                deps_comp.get("flags")
                if isinstance(deps_comp, dict) and isinstance(deps_comp.get("flags"), dict)
                else {}
            )

            for rel in sorted(actual_paths):
                leaf = os.path.basename(rel)
                if leaf in expected_deps_pins:
                    exp_rel = "lib/wine/aarch64-unix/{}".format(leaf)
                    if rel != exp_rel:
                        problem(
                            "third_party: pinned leaf {} at unexpected path {} (expected {})".format(
                                leaf, rel, exp_rel
                            )
                        )
                    full = os.path.join(wine_dir, rel)
                    st = os.lstat(full)
                    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                        problem("third_party: installed pinned leaf {} is not a regular file".format(rel))
                    rel_owners = [c for c, _ in owners.get(rel, ())]
                    if len(rel_owners) != 1 or rel_owners[0] != "deps":
                        problem(
                            "third_party: {} owned by {!r}, expected deps".format(rel, rel_owners)
                        )
                    if leaf not in deps_tp:
                        problem(
                            "third_party: installed pinned leaf {} missing deps third_party entry".format(
                                rel
                            )
                        )
                elif leaf in expected_ffmpeg_pins:
                    exp_rel = "lib/wine/aarch64-unix/vmmate-ffmpeg/{}".format(leaf)
                    if rel != exp_rel:
                        problem(
                            "third_party: pinned leaf {} at unexpected path {} (expected {})".format(
                                leaf, rel, exp_rel
                            )
                        )
                    full = os.path.join(wine_dir, rel)
                    st = os.lstat(full)
                    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                        problem("third_party: installed pinned leaf {} is not a regular file".format(rel))
                    rel_owners = [c for c, _ in owners.get(rel, ())]
                    if len(rel_owners) != 1 or rel_owners[0] not in ("ffmpeg", "ffmpeg-glue"):
                        problem(
                            "third_party: {} owned by {!r}, expected ffmpeg or ffmpeg-glue".format(
                                rel, rel_owners
                            )
                        )
                    else:
                        owner_comp = components.get(rel_owners[0])
                        owner_tp = (
                            owner_comp.get("third_party")
                            if isinstance(owner_comp, dict) and isinstance(owner_comp.get("third_party"), dict)
                            else {}
                        )
                        if leaf not in owner_tp:
                            problem(
                                "third_party: installed pinned leaf {} missing {} third_party entry".format(
                                    rel, rel_owners[0]
                                )
                            )

            # Fixed runtime dependency closure from deps-arm64.sha256 and deps-arm64-extra.sha256.
            for leaf in sorted(fixed_deps_pins.keys()):
                exp_rel = "lib/wine/aarch64-unix/{}".format(leaf)
                full = os.path.join(wine_dir, exp_rel)
                if not os.path.lexists(full):
                    problem("third_party: missing required runtime dependency: {}".format(exp_rel))
                    continue
                try:
                    _ensure_no_intermediate_symlinks(wine_dir, exp_rel)
                except (OSError, ValueError) as exc:
                    problem("third_party: {} invalid path: {}".format(exp_rel, exc))

            # Conditional Vulkan closure (in full if enabled or any member present).
            mvk_rel = "lib/wine/aarch64-unix/libMoltenVK.dylib"
            vulkan_active = (
                str(deps_flags.get("VMM_VULKAN", "") or "") != ""
                or mvk_rel in actual_paths
                or mvk_rel in owners
                or "libMoltenVK.dylib" in deps_tp
                or any(os.path.basename(r) == "libMoltenVK.dylib" for r in actual_paths)
            )
            if vulkan_active:
                mvk_full = os.path.join(wine_dir, mvk_rel)
                if not os.path.lexists(mvk_full):
                    problem("third_party: Vulkan enabled/referenced but missing {}".format(mvk_rel))
                else:
                    try:
                        _ensure_no_intermediate_symlinks(wine_dir, mvk_rel)
                    except (OSError, ValueError) as exc:
                        problem("third_party: {} invalid path: {}".format(mvk_rel, exc))

            # Conditional FFmpeg closure (in full if enabled or any member present).
            ff_prefix = "lib/wine/aarch64-unix/vmmate-ffmpeg/"
            ff_glue_rel = ff_prefix + "winedmo_ffmpeg.so"
            ff_active = (
                ("ffmpeg" in components)
                or ("ffmpeg-glue" in components)
                or any(r.startswith(ff_prefix) for r in actual_paths)
                or any(r.startswith(ff_prefix) for r in owners)
                or any(
                    isinstance(c, dict)
                    and isinstance(c.get("third_party"), dict)
                    and any(k in expected_ffmpeg_pins for k in c["third_party"])
                    for c in components.values()
                )
            )
            if ff_active:
                ff_glue_active = (
                    ("ffmpeg-glue" in components)
                    or (ff_glue_rel in actual_paths)
                    or (ff_glue_rel in owners)
                )
                if ff_glue_active:
                    glue_full = os.path.join(wine_dir, ff_glue_rel)
                    if not os.path.lexists(glue_full):
                        problem("third_party: FFmpeg glue active but missing {}".format(ff_glue_rel))
                    else:
                        try:
                            _ensure_no_intermediate_symlinks(wine_dir, ff_glue_rel)
                            gst = os.lstat(glue_full)
                        except (OSError, ValueError) as exc:
                            problem("third_party: {} invalid path: {}".format(ff_glue_rel, exc))
                            gst = None
                        if gst is not None and (stat.S_ISLNK(gst.st_mode) or not stat.S_ISREG(gst.st_mode)):
                            problem("third_party: {} is not a regular file".format(ff_glue_rel))
                        g_owners = [c for c, _ in owners.get(ff_glue_rel, ())]
                        if len(g_owners) != 1 or g_owners[0] != "ffmpeg-glue":
                            problem(
                                "third_party: {} owned by {!r}, expected ffmpeg-glue".format(
                                    ff_glue_rel, g_owners
                                )
                            )
                for leaf in FFMPEG_LEAVES:
                    exp_rel = ff_prefix + leaf
                    full = os.path.join(wine_dir, exp_rel)
                    if not os.path.lexists(full):
                        problem("third_party: missing required FFmpeg closure member: {}".format(exp_rel))
                        continue
                    try:
                        _ensure_no_intermediate_symlinks(wine_dir, exp_rel)
                    except (OSError, ValueError) as exc:
                        problem("third_party: {} invalid path: {}".format(exp_rel, exc))
                    if ff_glue_active:
                        rel_owners = [c for c, _ in owners.get(exp_rel, ())]
                        if len(rel_owners) != 1 or rel_owners[0] != "ffmpeg-glue":
                            problem(
                                "third_party: {} owned by {!r}, expected ffmpeg-glue".format(
                                    exp_rel, rel_owners
                                )
                            )

    # 9. Content canaries: runs even when the stamp is missing so both signals are reported.
    if canary_file is not None and wine_ok:
        if not os.path.lexists(canary_file):
            problem("canary file missing: {}".format(canary_file))
        else:
            try:
                canary_lines = _read_text_nofollow(canary_file).splitlines()
            except Exception as exc:
                problem("cannot read canary file {}: {}".format(canary_file, exc))
                canary_lines = []

            source_cache: Dict[str, Optional[bytes]] = {}
            for lineno, raw_line in enumerate(canary_lines, 1):
                line = raw_line.rstrip("\r\n")
                if not line.strip() or line.lstrip().startswith("#"):
                    continue
                parts = line.split("\t")
                if len(parts) != 3:
                    problem("canary:{}: expected 3 tab-separated fields".format(lineno))
                    continue
                rel, literal, src_file = parts
                if not literal or not _is_valid_input_pathspec(src_file):
                    problem("canary:{}: invalid literal or source path".format(lineno))
                    continue
                try:
                    _validate_rel_posix(rel)
                except ValueError:
                    problem("canary:{}: invalid engine path {!r}".format(lineno, rel))
                    continue

                if not freeze_valid:
                    warn("stale canary: cannot verify {} without valid freeze commit".format(literal))
                    continue

                if src_file not in source_cache:
                    r_show = subprocess.run(
                        ["git", "-C", repo_root, "show", "{}:{}".format(freeze_sha, src_file)],
                        capture_output=True,
                        check=False,
                    )
                    source_cache[src_file] = r_show.stdout if r_show.returncode == 0 else None

                src_bytes = source_cache[src_file]
                lit_bytes = literal.encode("utf-8")
                if src_bytes is None or lit_bytes not in src_bytes:
                    warn(
                        "stale canary: literal {!r} not in {}:{} (skipping {})".format(
                            literal, freeze_sha[:12], src_file, rel
                        )
                    )
                    continue

                target_path = os.path.join(wine_dir, rel)
                if not os.path.lexists(target_path):
                    problem("canary: missing engine file {} for literal {!r}".format(rel, literal))
                    continue
                try:
                    _ensure_no_intermediate_symlinks(wine_dir, rel)
                    bin_bytes = _read_bytes_nofollow(target_path)
                except Exception as exc:
                    problem("canary: cannot read {}: {}".format(rel, exc))
                    continue

                if lit_bytes not in bin_bytes:
                    problem("canary: literal {!r} missing from {}".format(literal, rel))

    if bad_count == 0:
        print("engine-stamp: OK")
        return 0
    print("engine-stamp: REFUSED ({} problems)".format(bad_count))
    return 1


def _make_synthetic_macho64(
    payload: bytes,
    sig_bytes: Optional[bytes],
    vmsize: int = 0x4000,
    extra_filesize: int = 0,
) -> bytes:
    """Build a minimal thin 64-bit LE Mach-O with __LINKEDIT and optional LC_CODE_SIGNATURE."""
    segname = b"__LINKEDIT".ljust(16, b"\x00")
    if sig_bytes is None:
        ncmds = 1
        sizeofcmds = 72
        filesize = 32 + sizeofcmds + len(payload) + extra_filesize
        hdr = struct.pack("<IIIIIIII", MH_MAGIC_64, 0x0100000C, 0, 2, ncmds, sizeofcmds, 0, 0)
        seg = struct.pack(
            "<II16sQQQQIIII",
            LC_SEGMENT_64,
            72,
            segname,
            0x4000,
            vmsize,
            0,
            filesize,
            1,
            1,
            0,
            0,
        )
        return hdr + seg + payload

    ncmds = 2
    sizeofcmds = 72 + 16
    dataoff = 32 + sizeofcmds + len(payload)
    filesize = dataoff + len(sig_bytes) + extra_filesize
    hdr = struct.pack("<IIIIIIII", MH_MAGIC_64, 0x0100000C, 0, 2, ncmds, sizeofcmds, 0, 0)
    seg = struct.pack(
        "<II16sQQQQIIII",
        LC_SEGMENT_64,
        72,
        segname,
        0x4000,
        vmsize,
        0,
        filesize,
        1,
        1,
        0,
        0,
    )
    cs = struct.pack("<IIII", LC_CODE_SIGNATURE, 16, dataoff, len(sig_bytes))
    return hdr + seg + cs + payload + sig_bytes


def _make_synthetic_fat(slices: Sequence[Tuple[int, bytes]]) -> bytes:
    """Build a minimal big-endian Fat Mach-O wrapping the given (cputype, slice_bytes) pairs."""
    n = len(slices)
    header_end = 8 + n * 20
    # Align each slice to 16 bytes past the fat header.
    off = (header_end + 15) & ~15
    arch_entries: List[bytes] = []
    body = bytearray(b"\x00" * (off - header_end))
    for cputype, data in slices:
        arch_entries.append(struct.pack(">IIIII", cputype, 0, off, len(data), 4))
        body.extend(data)
        off += len(data)
        pad = (-off) & 15
        if pad:
            body.extend(b"\x00" * pad)
            off += pad
    return struct.pack(">II", FAT_MAGIC, n) + b"".join(arch_entries) + bytes(body)


def run_self_test() -> int:
    """Run fixture-based self-tests covering P1-P3, P7, P8, N1-N13, N17, N21-N27, N29, N30."""
    script_path = os.path.abspath(sys.argv[0])
    real_patch_series = os.path.join(
        os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "patch-series.sh"
    )
    if not os.path.isfile(real_patch_series):
        print("engine-stamp self-test: FAIL setup: missing {}".format(real_patch_series), file=sys.stderr)
        return 1

    tmp = os.path.realpath(tempfile.mkdtemp(prefix="engine-stamp-selftest-"))
    cases_passed = 0
    test_env = {
        k: v
        for k, v in os.environ.items()
        if k
        not in (
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
        )
        and not _is_rust_env_override_key(k)
        and k not in C_MAKE_ENV_OVERRIDE_EXACT
    }
    test_env["GIT_CEILING_DIRECTORIES"] = tmp
    test_env["GIT_CONFIG_NOSYSTEM"] = "1"
    test_env["GIT_CONFIG_GLOBAL"] = "/dev/null"

    def run_cli(*args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, "-I", script_path] + list(args),
            capture_output=True,
            text=True,
            check=False,
            env=test_env,
        )

    def run_cli_env(extra_env: Dict[str, str], *args: str) -> subprocess.CompletedProcess:
        env2 = dict(test_env)
        env2.update(extra_env)
        return subprocess.run(
            [sys.executable, "-I", script_path] + list(args),
            capture_output=True,
            text=True,
            check=False,
            env=env2,
        )

    def run_git(repo: str, *args: str) -> str:
        repo_real = os.path.realpath(repo)
        if not (repo_real == tmp or repo_real.startswith(tmp + os.sep)):
            raise AssertionError("git repo outside tmp: {}".format(repo_real))
        proc = subprocess.run(
            ["git", "-C", repo] + list(args),
            capture_output=True,
            text=True,
            check=False,
            env=test_env,
        )
        if proc.returncode != 0:
            raise AssertionError("git {} failed: {}".format(" ".join(args), proc.stderr))
        return proc.stdout.strip()

    def write_bytes(path: str, data: bytes) -> None:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as fh:
            fh.write(data)

    def write_text(path: str, text: str) -> None:
        write_bytes(path, text.encode("utf-8"))

    def check_case(name: str, cond: bool, detail: str = "") -> None:
        nonlocal cases_passed
        if not cond:
            raise AssertionError("{}: {}".format(name, detail))
        cases_passed += 1

    def clone_engine(src_eng: str, slot: str, eng_name: Optional[str] = None) -> str:
        name = eng_name if eng_name is not None else os.path.basename(src_eng)
        dst_eng = os.path.join(tmp, "cases", slot, name)
        os.makedirs(os.path.dirname(dst_eng), exist_ok=True)
        shutil.copytree(src_eng, dst_eng, symlinks=True)
        return dst_eng

    def load_stamp(eng_dir: str) -> Dict[str, Any]:
        return _read_json_nofollow(
            os.path.join(eng_dir, "Wine.app", "Contents", "Resources", STAMP_FILENAME)
        )

    def save_stamp(eng_dir: str, data: Dict[str, Any]) -> None:
        _atomic_write_json(
            os.path.join(eng_dir, "Wine.app", "Contents", "Resources", STAMP_FILENAME), data
        )

    try:
        # Build fixture git repository with real engine/patch-series.sh and tiny patches.
        repo = os.path.join(tmp, "repo")
        os.makedirs(repo)
        run_git(repo, "init", "-q")
        run_git(repo, "config", "user.email", "selftest@example.com")
        run_git(repo, "config", "user.name", "Self Test")
        run_git(repo, "config", "commit.gpgsign", "false")

        os.makedirs(os.path.join(repo, "engine", "patches"), exist_ok=True)
        os.makedirs(os.path.join(repo, "engine", "patches-arm64"), exist_ok=True)
        shutil.copy2(real_patch_series, os.path.join(repo, "engine", "patch-series.sh"))
        p0001 = os.path.join(repo, "engine", "patches", "0001-a.patch")
        p0002 = os.path.join(repo, "engine", "patches", "0002-b.patch")
        pa0001 = os.path.join(repo, "engine", "patches-arm64", "0001-x.patch")
        write_text(p0001, "diff --git a/a b/a\n")
        write_text(p0002, "diff --git a/b b/b\n")
        write_text(pa0001, "diff --git a/x b/x\n")
        ft_sha = "71f51b426c5a2dcb7cd70d7ed51cdfe8f84d80d807eb88995151066a81a79789"
        png_sha = "90d0355e32b2a6bda0d9556b7f93b7c0cadc99815944ba83145c901b4787ae73"
        gnutls_sha = "08af71a7c369b9033ea0d1ab75285765a7e6a5babb9e76a174f8ff849335bdcc"
        mvk_sha = "aac02fea75b00aa23fca5af9c19fc0d4b2e0f12dc0f78b3bee57b7b67fa5b61b"
        ffmpeg_sha = "d1406dea139dba8b99409d78222272fe25fe30cc5dad7e11c70874f45e4ed17f"
        write_text(
            os.path.join(repo, "engine", "deps-arm64.sha256"),
            "{}  libgnutls.30.dylib\n".format(gnutls_sha),
        )
        write_text(
            os.path.join(repo, "engine", "deps-arm64-extra.sha256"),
            "{}  libfreetype.6.dylib\n{}  libpng16.16.dylib\n".format(ft_sha, png_sha),
        )
        write_text(
            os.path.join(repo, "engine", "deps.sha256"),
            "{}  libMoltenVK.dylib\n".format(mvk_sha),
        )
        write_text(os.path.join(repo, "engine", "BUILD"), "1\n")
        write_text(
            os.path.join(repo, "engine", "macos-floor.sh"),
            'MACOS_FLOOR=27.0\nexport MACOSX_DEPLOYMENT_TARGET="$MACOS_FLOOR"\n',
        )
        ff_test_flags = ["--enable-shared", "--disable-static", "--arch=aarch64", "--install-name-dir=@loader_path"]
        write_text(
            os.path.join(repo, "engine", "media", "ffmpeg", "build.sh"),
            "#!/usr/bin/env bash\nVERSION=7.1.6\nSHA256={}\nFLAGS=({})\n".format(
                ffmpeg_sha, " ".join(ff_test_flags)
            ),
        )
        write_text(
            os.path.join(repo, "engine", "media", "ffmpeg", "licence-gate.sh"),
            "#!/usr/bin/env bash\nexit 0\n",
        )
        write_text(
            os.path.join(repo, "engine", "media", "ffmpeg", "decoder-gate.sh"),
            "#!/usr/bin/env bash\nexit 0\n",
        )
        write_text(
            os.path.join(repo, "engine", "media", "ffmpeg", "decoder_gate.c"),
            "int main(void) { return 0; }\n",
        )
        write_text(
            os.path.join(repo, "engine", "media", "ffmpeg", "ffmpeg-release-key.asc"),
            "FAKE-KEY\n",
        )
        write_text(os.path.join(repo, "scripts", "placeholder.sh"), "#!/usr/bin/env bash\n")
        write_text(
            os.path.join(repo, "crates", "foo", "lib.rs"),
            'pub const K: &str = "VMMATE_TEST_CANARY";\n',
        )
        write_text(
            os.path.join(repo, "third_party", "lewton-0.10.2", "src", "lib.rs"),
            "pub fn dec() -> u32 { 1 }\n",
        )
        write_text(os.path.join(repo, "docs", "x.md"), "# docs v1\n")
        write_text(os.path.join(repo, "Cargo.toml"), "[workspace]\nmembers = []\n")
        write_text(os.path.join(repo, "Cargo.lock"), "# lock\n")
        write_text(os.path.join(repo, "rust-toolchain.toml"), '[toolchain]\nchannel = "stable"\n')
        write_text(os.path.join(repo, ".cargo", "config.toml"), "[build]\n")
        write_text(os.path.join(repo, "profiles", "pgo", "README.txt"), "pgo\n")
        run_git(repo, "add", ".")
        run_git(repo, "commit", "-q", "-m", "base")
        commit_base = run_git(repo, "rev-parse", "HEAD")
        main_branch = run_git(repo, "rev-parse", "--abbrev-ref", "HEAD")

        # Create an unmerged side branch commit for N6 (non-ancestor).
        run_git(repo, "checkout", "-q", "-b", "side")
        write_text(os.path.join(repo, "docs", "side.md"), "side\n")
        run_git(repo, "add", "docs/side.md")
        run_git(repo, "commit", "-q", "-m", "side")
        commit_side = run_git(repo, "rev-parse", "HEAD")

        # Create a branch with a third_party-only change for M6.
        run_git(repo, "checkout", "-q", "-b", "tp-change", commit_base)
        write_text(
            os.path.join(repo, "third_party", "lewton-0.10.2", "src", "lib.rs"),
            "pub fn dec() -> u32 { 2 }\n",
        )
        run_git(repo, "add", "third_party/lewton-0.10.2/src/lib.rs")
        run_git(repo, "commit", "-q", "-m", "third_party change")
        commit_tp = run_git(repo, "rev-parse", "HEAD")

        # Return to main branch: commit_docs changes only docs/x.md (P2), commit_crate changes
        # crates/foo/lib.rs (N7).
        run_git(repo, "checkout", "-q", main_branch)
        write_text(os.path.join(repo, "docs", "x.md"), "# docs v2\n")
        run_git(repo, "add", "docs/x.md")
        run_git(repo, "commit", "-q", "-m", "docs only")
        commit_docs = run_git(repo, "rev-parse", "HEAD")

        write_text(
            os.path.join(repo, "crates", "foo", "lib.rs"),
            'pub const K: &str = "VMMATE_TEST_CANARY";\npub const V: u32 = 2;\n',
        )
        run_git(repo, "add", "crates/foo/lib.rs")
        run_git(repo, "commit", "-q", "-m", "crate change")
        commit_crate = run_git(repo, "rev-parse", "HEAD")

        # Checkout commit_base so `record` stamps commit_base cleanly.
        run_git(repo, "checkout", "-q", commit_base)

        # Build work/patched matching repo/engine and a fake static library for --linked.
        work = os.path.join(tmp, "work")
        os.makedirs(os.path.join(work, "patched"), exist_ok=True)
        write_text(os.path.join(work, "patched", "rosetta-0002-b.patch"), sha256_raw_file(p0002) + "\n")
        write_text(os.path.join(work, "patched", "arm64-0001-x.patch"), sha256_raw_file(pa0001) + "\n")
        ntmem_a = os.path.join(work, "libvmmate_ntmem.a")
        write_bytes(ntmem_a, b"!<arch>\nfake-ntmem-staticlib")
        rtlsync_a64 = os.path.join(work, "libvmmate_rtlsync-aarch64.a")
        rtlsync_ec = os.path.join(work, "libvmmate_rtlsync-arm64ec.a")
        rtlsync_i386 = os.path.join(work, "libvmmate_rtlsync-i386.a")
        heap_a64 = os.path.join(work, "libvmmate_heap-aarch64.a")
        heap_ec = os.path.join(work, "libvmmate_heap-arm64ec.a")
        heap_i386 = os.path.join(work, "libvmmate_heap-i386.a")
        write_bytes(rtlsync_a64, b"!<arch>\nrtlsync-aarch64")
        write_bytes(rtlsync_ec, b"!<arch>\nrtlsync-arm64ec")
        write_bytes(rtlsync_i386, b"!<arch>\nrtlsync-i386")
        write_bytes(heap_a64, b"!<arch>\nheap-aarch64")
        write_bytes(heap_ec, b"!<arch>\nheap-arm64ec")
        write_bytes(heap_i386, b"!<arch>\nheap-i386")
        wine_install_linked_args = [
            "--linked", "lib/wine/aarch64-unix/ntdll.so=" + ntmem_a,
            "--linked", "bin/wineserver=" + ntmem_a,
            "--linked", "lib/wine/aarch64-windows/ntdll.dll=" + rtlsync_a64,
            "--linked", "lib/wine/aarch64-windows/ntdll.dll=" + rtlsync_ec,
            "--linked", "lib/wine/i386-windows/ntdll.dll=" + rtlsync_i386,
            "--linked", "lib/wine/aarch64-windows/ntdll.dll=" + heap_a64,
            "--linked", "lib/wine/aarch64-windows/ntdll.dll=" + heap_ec,
            "--linked", "lib/wine/i386-windows/ntdll.dll=" + heap_i386,
        ]

        # Build the master valid stamped engine (no --crate flags so cargo is never invoked).
        master_name = "wine-arm64x-wow-test"
        master_eng = os.path.join(tmp, master_name)
        master_app = os.path.join(master_eng, "Wine.app")
        master_res = os.path.join(master_app, "Contents", "Resources")
        master_wine = os.path.join(master_res, "wine")
        os.makedirs(master_wine, exist_ok=True)
        write_text(
            os.path.join(master_res, ENGINE_JSON_FILENAME),
            json.dumps({"name": master_name, "arch": "arm64"}) + "\n",
        )
        write_text(os.path.join(master_res, "BUILD"), "1\n")

        # Use synthetic signed Mach-Os (one straddling 16 KiB) for unix binaries.
        payload_16k = b"VMMATE_TEST_CANARY" + (b"\x90" * 16500)
        xtajit_macho = _make_synthetic_macho64(payload_16k, b"\xAA" * 64, vmsize=0x8000)
        x64_macho = _make_synthetic_macho64(b"X64_BODY_VMMATE_TEST_CANARY_END", b"\xBB" * 48)
        plain_macho = _make_synthetic_macho64(b"PLAIN_MACHO_BODY", b"\xCC" * 32)
        wine_loader_macho = _make_synthetic_macho64(b"WINE_LOADER_BODY", b"\xCF" * 32)
        wine_low_macho = _make_synthetic_macho64(b"WINE_LOW_BODY", b"\xEE" * 32)
        wine_audio_macho = _make_synthetic_macho64(b"WINE_AUDIO_BODY", b"\xCA" * 32)
        wine_dmo_macho = _make_synthetic_macho64(b"WINE_DMO_BODY", b"\xCD" * 32)
        wine_low_bin = os.path.join(work, "wine-low")
        write_bytes(wine_low_bin, wine_low_macho)

        write_bytes(os.path.join(master_wine, "bin/wineserver"), plain_macho)
        write_bytes(os.path.join(master_wine, "bin/vmmate-server"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/ntdll.so"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/ntdll.dll"), b"MZntdll64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/ntdll.dll"), b"MZntdll32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/wine"), wine_loader_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/winevulkan.so"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/dnsapi.so"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/dnsapi_wine.so"), _make_synthetic_macho64(b"WINE_DNS", b"\xAA" * 32))
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/dnsapi.dll"), b"MZdns64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/dnsapi.dll"), b"MZdns32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/winevulkan.dll"), b"MZvk64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/winevulkan.dll"), b"MZvk32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/winecoreaudio.so"), wine_audio_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/winecoreaudio.drv"), b"MZca64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/winecoreaudio.drv"), b"MZca32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/winedmo.so"), wine_dmo_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/winedmo.dll"), b"MZdmo64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/winedmo.dll"), b"MZdmo32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/xtajit64.dll"), b"MZstub")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/vmmate_x64.dll"), b"MZx64")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/vmmate_x64.so"), x64_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/xtajit.dll"), b"MZxtajit")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/xtajit.so"), xtajit_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/vmmate_ndll_wine.so"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/libvmmate_display.dylib"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/vmmate-gpu-host"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/winemagic.so"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-windows/winemagic.drv"), b"MZwm64")
        write_bytes(os.path.join(master_wine, "lib/wine/i386-windows/winemagic.drv"), b"MZwm32")
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/libfreetype.6.dylib"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/libpng16.16.dylib"), plain_macho)
        write_bytes(os.path.join(master_wine, "lib/wine/aarch64-unix/libgnutls.30.dylib"), plain_macho)
        write_text(
            os.path.join(master_wine, "share/wine/wine.inf"),
            '[CurrentVersionWow64.ntamd64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"wow64cpu.dll"\n\n'
            '[CurrentVersionWow64.ntarm64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\amd64,,2,"vmmate_x64.dll"\n'
            'HKLM,Software\\Microsoft\\Wow64\\arm,,2,"wowarmhw.dll"\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"xtajit.dll"\n',
        )

        deps_base_tp = [
            "--third-party", "libfreetype.6.dylib=deps-arm64-extra.sha256:{}:2.15.0".format(ft_sha),
            "--third-party", "libpng16.16.dylib=deps-arm64-extra.sha256:{}:1.6.59".format(png_sha),
            "--third-party", "libgnutls.30.dylib=deps-arm64.sha256:{}:3.8.14".format(gnutls_sha),
        ]
        deps_base_files = [
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
            "lib/wine/aarch64-unix/libpng16.16.dylib",
            "lib/wine/aarch64-unix/libgnutls.30.dylib",
        ]

        # Record all components via the CLI.
        r = run_cli(
            "record", master_app,
            "--component", "wine-install",
            "--root", repo,
            "--all",
            "--work", work,
            "--path", "crates/foo",
            *wine_install_linked_args,
            "--product", "loader-wine-low=" + wine_low_bin,
            "--flag", "VMM_WOW64=1",
            "--flag", "VMM_ARM64EC=1",
            "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_PE_MARCH=" + FROZEN_PE_MARCH,
        )
        check_case("setup-record-wine-install", r.returncode == 0, r.stderr + r.stdout)

        r = run_cli(
            "record", master_app,
            "--component", "xtajit-x64",
            "--root", repo,
            "--pgo", "use",
            "--flag", "PGO_RUSTC_CHECK=1",
            "--path", "crates/foo",
            "lib/wine/aarch64-windows/vmmate_x64.dll",
            "lib/wine/aarch64-unix/vmmate_x64.so",
        )
        check_case("setup-record-xtajit-x64", r.returncode == 0, r.stderr + r.stdout)

        r = run_cli(
            "record", master_app,
            "--component", "xtajit-wow",
            "--root", repo,
            "--pgo", "use",
            "--flag", "PGO_RUSTC_CHECK=1",
            "--path", "crates/foo",
            "lib/wine/aarch64-windows/xtajit.dll",
            "lib/wine/aarch64-unix/xtajit.so",
            "lib/wine/aarch64-unix/vmmate_ndll_wine.so",
            "lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib",
        )
        check_case("setup-record-xtajit-wow", r.returncode == 0, r.stderr + r.stdout)

        r = run_cli(
            "record", master_app,
            "--component", "winemagic",
            "--root", repo,
            "--flag", "WINEMAGIC_ARCH=arm64x",
            "--path", "crates/foo",
            "lib/wine/aarch64-unix/libvmmate_display.dylib",
            "lib/wine/aarch64-unix/vmmate-gpu-host",
            "lib/wine/aarch64-unix/winemagic.so",
            "lib/wine/aarch64-windows/winemagic.drv",
            "lib/wine/i386-windows/winemagic.drv",
        )
        check_case("setup-record-winemagic", r.returncode == 0, r.stderr + r.stdout)

        r = run_cli(
            "record", master_app,
            "--component", "deps",
            "--root", repo,
            "--path", "crates/foo",
            *deps_base_tp,
            *deps_base_files,
        )
        check_case("setup-record-deps", r.returncode == 0, r.stderr + r.stdout)

        # Canary TSV for P8 / N23.
        canary_tsv = os.path.join(tmp, "canary.tsv")
        write_text(
            canary_tsv,
            "# fixture canary\n"
            "lib/wine/aarch64-unix/xtajit.so\tVMMATE_TEST_CANARY\tcrates/foo/lib.rs\n"
            "lib/wine/aarch64-unix/vmmate_x64.so\tVMMATE_TEST_CANARY\tcrates/foo/lib.rs\n",
        )

        # Verify series-digest CLI matches between --engine-dir and --patched.
        r_sd1 = run_cli("series-digest", "--engine-dir", os.path.join(repo, "engine"))
        r_sd2 = run_cli("series-digest", "--patched", os.path.join(work, "patched"))
        check_case(
            "P1-series-digest",
            r_sd1.returncode == 0 and r_sd2.returncode == 0 and r_sd1.stdout.strip() == r_sd2.stdout.strip(),
            "sd1={} sd2={}".format(r_sd1.stdout.strip(), r_sd2.stdout.strip()),
        )

        # P1: Stamped engine at C == FREEZE, clean, digest match -> release pass.
        r = run_cli(
            "check", master_app, "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64"
        )
        check_case("P1", r.returncode == 0 and "engine-stamp: OK" in r.stdout, r.stdout + r.stderr)

        e_ws = clone_engine(master_eng, "p1-wineserver-sign")
        resigned_ws = _make_synthetic_macho64(b"PLAIN_MACHO_BODY", b"\xDD" * 64, vmsize=0x8000)
        write_bytes(os.path.join(e_ws, "Wine.app/Contents/Resources/wine/bin/wineserver"), resigned_ws)
        r_rec = run_cli(
            "record", os.path.join(e_ws, "Wine.app"),
            "--component", "wine-install-sign",
            "--root", repo,
            "--path", "crates/foo",
            "bin/wineserver",
        )
        st_ws = load_stamp(e_ws)
        check_case(
            "P1-sign-record",
            r_rec.returncode == 0
            and "bin/wineserver" in st_ws["components"]["wine-install"]["files"]
            and st_ws["components"]["wine-install-sign"]["files"] == {}
            and st_ws["components"]["wine-install-sign"]["resigned_files"]["bin/wineserver"]
            == st_ws["components"]["wine-install"]["files"]["bin/wineserver"],
            r_rec.stderr + r_rec.stdout,
        )
        r = run_cli(
            "check", os.path.join(e_ws, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        check_case("P1-sign-check", r.returncode == 0 and "engine-stamp: OK" in r.stdout, r.stdout)

        e_ws_bad = clone_engine(master_eng, "n-ws-replaced")
        write_bytes(
            os.path.join(e_ws_bad, "Wine.app/Contents/Resources/wine/bin/wineserver"),
            _make_synthetic_macho64(b"REPLACED_WS_BODY", b"\xDD" * 64),
        )
        r_ws_rec = run_cli(
            "record", os.path.join(e_ws_bad, "Wine.app"),
            "--component", "wine-install-sign",
            "--root", repo,
            "--path", "crates/foo",
            "bin/wineserver",
        )
        st_ws_bad = load_stamp(e_ws_bad)
        r_ws_rel = run_cli(
            "check", os.path.join(e_ws_bad, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        r_ws_dev = run_cli(
            "check", os.path.join(e_ws_bad, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64",
        )
        e_ws_own = clone_engine(e_ws, "n-ws-owner-stolen")
        st_own = load_stamp(e_ws_own)
        ws_h = st_own["components"]["wine-install"]["files"].pop("bin/wineserver")
        st_own["components"]["wine-install-sign"]["files"] = {"bin/wineserver": ws_h}
        save_stamp(e_ws_own, st_own)
        r_own_rel = run_cli(
            "check", os.path.join(e_ws_own, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        r_own_dev = run_cli(
            "check", os.path.join(e_ws_own, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64",
        )
        r_ws_other = run_cli(
            "record", os.path.join(e_ws, "Wine.app"),
            "--component", "wine-install-sign",
            "--root", repo,
            "bin/vmmate-server",
        )
        check_case(
            "N-wineserver-resign",
            r_ws_rec.returncode == 0
            and "bin/wineserver" in st_ws_bad["components"]["wine-install"]["files"]
            and st_ws_bad["components"]["wine-install-sign"]["files"] == {}
            and r_ws_rel.returncode == 1
            and "content hash mismatch" in r_ws_rel.stdout
            and "wine-install-sign: bin/wineserver hash" in r_ws_rel.stdout
            and r_ws_dev.returncode == 0
            and "WARN wine-install-sign:" in r_ws_dev.stdout
            and r_own_rel.returncode == 1
            and "wine-install-sign: must not own files" in r_own_rel.stdout
            and "wine-install-sign: existing wine-install hash for bin/wineserver is absent" in r_own_rel.stdout
            and "expected wine-install" in r_own_rel.stdout
            and r_own_dev.returncode == 0
            and "WARN wine-install-sign:" in r_own_dev.stdout
            and r_ws_other.returncode != 0,
            r_ws_rel.stdout + r_ws_dev.stdout + r_own_rel.stdout + r_own_dev.stdout,
        )

        # P2: C differs from FREEZE only in docs/x.md -> release pass.
        r = run_cli(
            "check", master_app, "--root", repo, "--freeze", commit_docs, "--mode", "release", "--wow64"
        )
        check_case("P2", r.returncode == 0 and "engine-stamp: OK" in r.stdout, r.stdout + r.stderr)

        # P3: dev mode with unstamped engine + extra Resources file -> pass with WARN.
        e_p3 = clone_engine(master_eng, "p3-dev")
        os.unlink(os.path.join(e_p3, "Wine.app/Contents/Resources", STAMP_FILENAME))
        write_text(os.path.join(e_p3, "Wine.app/Contents/Resources/extra-dev.txt"), "hi\n")
        r = run_cli(
            "check", os.path.join(e_p3, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64",
        )
        check_case(
            "P3",
            r.returncode == 0 and "WARN" in r.stdout and "engine-stamp: OK" in r.stdout,
            r.stdout + r.stderr,
        )

        # P7: Re-signed thin Mach-O (16 KiB boundary) and Fat Mach-O keep identical content hash;
        # mutating one payload byte changes the hash.
        e_p7 = clone_engine(master_eng, "p7-resign")
        resigned_xtajit = _make_synthetic_macho64(payload_16k, b"\x55" * 112, vmsize=0xC000)
        xtajit_path = os.path.join(e_p7, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/xtajit.so")
        h_before = run_cli("hash", xtajit_path).stdout.strip()
        write_bytes(xtajit_path, resigned_xtajit)
        h_after = run_cli("hash", xtajit_path).stdout.strip()
        r = run_cli(
            "check", os.path.join(e_p7, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        fat1_path = os.path.join(tmp, "fat1.dylib")
        fat2_path = os.path.join(tmp, "fat2.dylib")
        write_bytes(fat1_path, _make_synthetic_fat([(0x0100000C, xtajit_macho), (0x01000007, x64_macho)]))
        write_bytes(
            fat2_path,
            _make_synthetic_fat(
                [(0x0100000C, resigned_xtajit), (0x01000007, _make_synthetic_macho64(b"X64_BODY_VMMATE_TEST_CANARY_END", b"\x11" * 96, vmsize=0x8000))]
            ),
        )
        hf1 = run_cli("hash", fat1_path).stdout.strip()
        hf2 = run_cli("hash", fat2_path).stdout.strip()
        mutated_path = os.path.join(tmp, "mutated.dylib")
        write_bytes(mutated_path, _make_synthetic_macho64(b"X" + payload_16k[1:], b"\x55" * 112, vmsize=0xC000))
        h_mut = run_cli("hash", mutated_path).stdout.strip()
        check_case(
            "P7",
            h_before == h_after
            and h_before.startswith("ch1:")
            and r.returncode == 0
            and hf1 == hf2
            and h_mut != h_before,
            "h_before={} h_after={} hf1={} hf2={} r={}".format(h_before, h_after, hf1, hf2, r.stdout),
        )

        # P8: Canary literals present -> pass; stale canary -> WARN and still pass.
        canary_stale = os.path.join(tmp, "canary-stale.tsv")
        write_text(
            canary_stale,
            "lib/wine/aarch64-unix/xtajit.so\tVMMATE_TEST_CANARY\tcrates/foo/lib.rs\n"
            "lib/wine/aarch64-unix/xtajit.so\tREMOVED_KNOB_XYZ\tcrates/foo/lib.rs\n",
        )
        r = run_cli(
            "check", master_app,
            "--root", repo, "--freeze", commit_base, "--mode", "release",
            "--canary", canary_stale, "--wow64",
        )
        check_case(
            "P8",
            r.returncode == 0 and "WARN stale canary" in r.stdout and "engine-stamp: OK" in r.stdout,
            r.stdout + r.stderr,
        )

        dns_eng = clone_engine(master_eng, "dns-products")
        dns_app = os.path.join(dns_eng, "Wine.app")
        dns_dir = os.path.join(dns_app, "Contents/Resources/wine/lib/wine")
        dns_check = ("check", dns_app, "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        for leaf in ("aarch64-unix/dnsapi.so", "aarch64-unix/dnsapi_wine.so", "aarch64-windows/dnsapi.dll", "i386-windows/dnsapi.dll"):
            path = os.path.join(dns_dir, leaf)
            data = _read_bytes_nofollow(path)
            os.unlink(path)
            r_dns = run_cli(*dns_check)
            write_bytes(path, data)
            check_case("N-dns-missing-" + leaf, r_dns.returncode == 1 and "missing required file" in r_dns.stdout
                       and leaf in r_dns.stdout, r_dns.stdout + r_dns.stderr)
        dns_driver = os.path.join(dns_dir, "aarch64-unix/dnsapi.so")
        shutil.copyfile(os.path.join(dns_dir, "aarch64-unix/dnsapi_wine.so"), dns_driver)
        dns_stamp = load_stamp(dns_eng)
        dns_stamp["components"]["wine-install"]["files"]["lib/wine/aarch64-unix/dnsapi.so"] = content_hash(dns_driver)
        save_stamp(dns_eng, dns_stamp)
        r_dns = run_cli(*dns_check)
        check_case("N-dns-wine-only", r_dns.returncode == 1 and "identical to the Wine fallback" in r_dns.stdout,
                   r_dns.stdout + r_dns.stderr)

        # N1: NOTE-LANE.txt at engine root refused in both release and dev modes.
        e_n1 = clone_engine(master_eng, "n1-note-lane")
        write_text(os.path.join(e_n1, "NOTE-LANE.txt"), "lane\n")
        r_rel = run_cli("check", os.path.join(e_n1, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_dev = run_cli("check", os.path.join(e_n1, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case(
            "N1",
            r_rel.returncode == 1 and r_dev.returncode == 1 and "BAD marker:" in r_dev.stdout,
            r_dev.stdout,
        )

        # N2: vmmate-lane-engine.txt in Contents/Resources refused in release and dev.
        e_n2 = clone_engine(master_eng, "n2-lane-res")
        write_text(os.path.join(e_n2, "Wine.app/Contents/Resources/vmmate-lane-engine.txt"), "lane\n")
        r_rel = run_cli("check", os.path.join(e_n2, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_dev = run_cli("check", os.path.join(e_n2, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case("N2", r_rel.returncode == 1 and r_dev.returncode == 1, r_dev.stdout)

        # N3: Nested marker, case variant, .MOVED-TO-X9.txt suffix, and marker as symlink.
        e_n3a = clone_engine(master_eng, "n3-nested")
        write_text(os.path.join(e_n3a, "Wine.app/Contents/Resources/wine/bin/Snap-OK"), "1\n")
        r_a = run_cli("check", os.path.join(e_n3a, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")

        e_n3b = clone_engine(master_eng, "n3-case-symlink")
        os.symlink("/nonexistent", os.path.join(e_n3b, "Wine.app/Contents/Resources/wine/bin/GStreamer-Oracle"))
        write_text(os.path.join(e_n3b, "Wine.app/Contents/Resources/wine/foo.MOVED-TO-X9.txt"), "x9\n")
        r_b = run_cli("check", os.path.join(e_n3b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case("N3", r_a.returncode == 1 and r_b.returncode == 1 and r_b.stdout.count("BAD marker:") >= 2, r_a.stdout + r_b.stdout)

        # N4: Unknown root/Resources entry and symlink at Resources (release refuses, dev warns).
        e_n4 = clone_engine(master_eng, "n4-unknown")
        write_text(os.path.join(e_n4, "stray.txt"), "stray\n")
        os.symlink("BUILD", os.path.join(e_n4, "Wine.app/Contents/Resources/stray-link"))
        r_rel = run_cli("check", os.path.join(e_n4, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_dev = run_cli("check", os.path.join(e_n4, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case(
            "N4",
            r_rel.returncode == 1 and r_dev.returncode == 0 and "WARN symlink in Contents/Resources" in r_dev.stdout,
            r_rel.stdout + r_dev.stdout,
        )

        # N5: Missing stamp refused in release.
        e_n5 = clone_engine(master_eng, "n5-nostamp")
        os.unlink(os.path.join(e_n5, "Wine.app/Contents/Resources", STAMP_FILENAME))
        r = run_cli("check", os.path.join(e_n5, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case("N5", r.returncode == 1 and "missing engine stamp" in r.stdout, r.stdout)

        # N6: Unknown commit and non-ancestor commit both refused.
        e_n6a = clone_engine(master_eng, "n6-unknown-commit")
        st = load_stamp(e_n6a)
        st["components"]["winemagic"]["commit"] = "0" * 40
        save_stamp(e_n6a, st)
        r_a = run_cli("check", os.path.join(e_n6a, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")

        e_n6b = clone_engine(master_eng, "n6-non-ancestor")
        st = load_stamp(e_n6b)
        st["components"]["winemagic"]["commit"] = commit_side
        save_stamp(e_n6b, st)
        r_b = run_cli("check", os.path.join(e_n6b, "Wine.app"), "--root", repo, "--freeze", commit_docs, "--mode", "release")
        check_case(
            "N6",
            r_a.returncode == 1 and "not found" in r_a.stdout and r_b.returncode == 1 and "not an ancestor" in r_b.stdout,
            r_a.stdout + r_b.stdout,
        )

        # N7: Ancestor commit, but crates/foo changed before FREEZE (names changed path).
        r = run_cli(
            "check", master_app, "--root", repo, "--freeze", commit_crate, "--mode", "release", "--wow64"
        )
        check_case("N7", r.returncode == 1 and "crates/foo/lib.rs" in r.stdout, r.stdout)

        # N8: Dirty source tree recorded as clean:false and refused.
        e_n8 = clone_engine(master_eng, "n8-dirty")
        write_text(os.path.join(repo, "docs", "x.md"), "# dirty uncommitted change\n")
        try:
            r_rec = run_cli(
                "record", os.path.join(e_n8, "Wine.app"),
                "--component", "winemagic", "--root", repo, "--flag", "WINEMAGIC_ARCH=arm64x", "--path", "crates/foo",
                "lib/wine/aarch64-unix/libvmmate_display.dylib",
                "lib/wine/aarch64-unix/vmmate-gpu-host",
                "lib/wine/aarch64-unix/winemagic.so",
                "lib/wine/aarch64-windows/winemagic.drv",
                "lib/wine/i386-windows/winemagic.drv",
            )
        finally:
            run_git(repo, "checkout", "--", "docs/x.md")
        r = run_cli("check", os.path.join(e_n8, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_n8u = clone_engine(master_eng, "n8-untracked")
        untracked_path = os.path.join(repo, "untracked-selftest.txt")
        write_text(untracked_path, "untracked\n")
        try:
            r_rec_u = run_cli(
                "record", os.path.join(e_n8u, "Wine.app"),
                "--component", "winemagic", "--root", repo, "--flag", "WINEMAGIC_ARCH=arm64x", "--path", "crates/foo",
                "lib/wine/aarch64-unix/libvmmate_display.dylib",
                "lib/wine/aarch64-unix/vmmate-gpu-host",
                "lib/wine/aarch64-unix/winemagic.so",
                "lib/wine/aarch64-windows/winemagic.drv",
                "lib/wine/i386-windows/winemagic.drv",
            )
        finally:
            if os.path.lexists(untracked_path):
                os.unlink(untracked_path)
        r_u = run_cli("check", os.path.join(e_n8u, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N8",
            r_rec.returncode == 0
            and r.returncode == 1
            and "dirty source tree" in r.stdout
            and r_rec_u.returncode == 0
            and r_u.returncode == 1
            and "dirty source tree" in r_u.stdout,
            r.stdout + r_u.stdout,
        )

        # N9: Laneeng-style swap of libvmmate_display.dylib / vmmate-gpu-host.
        e_n9 = clone_engine(master_eng, "n9-swap-display")
        write_bytes(os.path.join(e_n9, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/libvmmate_display.dylib"), b"SWAPPED")
        r = run_cli("check", os.path.join(e_n9, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case("N9", r.returncode == 1 and "content hash mismatch" in r.stdout, r.stdout)

        # N10: Non-empty lane_patches recorded via --work is refused.
        e_n10 = clone_engine(master_eng, "n10-lane-patches")
        work_lane = os.path.join(tmp, "work-lane")
        shutil.copytree(work, work_lane)
        write_text(os.path.join(work_lane, "patched", "lane-0001-exp.patch"), "0" * 64 + "\n")
        r_rec = run_cli(
            "record", os.path.join(e_n10, "Wine.app"),
            "--component", "wine-install", "--root", repo, "--work", work_lane, "--path", "crates/foo",
            *wine_install_linked_args,
            "bin/wineserver", "bin/vmmate-server", "lib/wine/aarch64-unix/ntdll.so",
            "lib/wine/aarch64-windows/ntdll.dll", "lib/wine/i386-windows/ntdll.dll",
            "lib/wine/aarch64-windows/xtajit64.dll", "share/wine/wine.inf",
        )
        r = run_cli("check", os.path.join(e_n10, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case("N10", r_rec.returncode == 0 and r.returncode == 1 and "lane patches" in r.stdout, r.stdout)

        # N11: series_sha256 mismatch refused.
        e_n11 = clone_engine(master_eng, "n11-series")
        st = load_stamp(e_n11)
        st["components"]["wine-install"]["series_sha256"] = "f" * 64
        save_stamp(e_n11, st)
        r = run_cli("check", os.path.join(e_n11, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case("N11", r.returncode == 1 and "series_sha256 mismatch" in r.stdout, r.stdout)

        # N12: Label / vmmate-engine.json mismatch AND engine dir containing '-lane-'.
        e_n12a = clone_engine(master_eng, "n12a", eng_name="n12-mismatch")
        r_a = run_cli("check", os.path.join(e_n12a, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n12b = clone_engine(master_eng, "n12b", eng_name="wine-lane-test")
        r_b = run_cli("check", os.path.join(e_n12b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case(
            "N12",
            r_a.returncode == 1 and "label mismatch" in r_a.stdout and r_b.returncode == 1 and "-lane-" in r_b.stdout,
            r_a.stdout + r_b.stdout,
        )

        # N13: Record outside git produces commit="none", clean=false; check refuses it and
        # refuses an invalid --freeze SHA.
        nongit = os.path.join(tmp, "nongit")
        os.makedirs(nongit, exist_ok=True)
        e_n13 = clone_engine(master_eng, "n13-nongit")
        r_rec = run_cli(
            "record", os.path.join(e_n13, "Wine.app"),
            "--component", "deps", "--root", nongit, "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        st13 = load_stamp(e_n13)
        r_chk = run_cli("check", os.path.join(e_n13, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_bad_freeze = run_cli("check", master_app, "--root", repo, "--freeze", "deadbeefdeadbeef", "--mode", "release")
        check_case(
            "N13",
            r_rec.returncode == 0
            and st13["components"]["deps"]["commit"] == "none"
            and st13["components"]["deps"]["clean"] is False
            and r_chk.returncode == 1
            and r_bad_freeze.returncode == 1,
            r_chk.stdout + r_bad_freeze.stdout,
        )

        # N17: third_party with pin "none" refused.
        e_n17 = clone_engine(master_eng, "n17-unpinned")
        r_rec = run_cli(
            "record", os.path.join(e_n17, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "--third-party", "libfreetype.6.dylib=none:{}:2.15.0".format(ft_sha),
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r = run_cli("check", os.path.join(e_n17, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n17b = clone_engine(master_eng, "n17-bad-sha")
        r_rec_b = run_cli(
            "record", os.path.join(e_n17b, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "--third-party", "libfreetype.6.dylib=deps-arm64-extra.sha256:{}:2.15.0".format("0" * 64),
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r_b = run_cli("check", os.path.join(e_n17b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n17c = clone_engine(master_eng, "n17-bad-pin-file")
        r_rec_c = run_cli(
            "record", os.path.join(e_n17c, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "--third-party", "libfreetype.6.dylib=deps-arm64.sha256:{}:2.15.0".format(ft_sha),
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r_c = run_cli("check", os.path.join(e_n17c, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n17d = clone_engine(master_eng, "n17-wrong-owner")
        r_rec_d = run_cli(
            "record", os.path.join(e_n17d, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r_d = run_cli("check", os.path.join(e_n17d, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n17f = clone_engine(master_eng, "n17-non-deps-owner")
        r_rec_f = run_cli(
            "record", os.path.join(e_n17f, "Wine.app"),
            "--component", "media", "--root", repo, "--path", "crates/foo",
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r_f = run_cli("check", os.path.join(e_n17f, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n17e = clone_engine(master_eng, "n17-mvk-ffmpeg")
        write_bytes(os.path.join(e_n17e, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/libMoltenVK.dylib"), plain_macho)
        ff_e_files: List[str] = []
        ff_e_tp: List[str] = []
        for leaf in FFMPEG_LEAVES:
            rel_ff = "lib/wine/aarch64-unix/vmmate-ffmpeg/" + leaf
            write_bytes(os.path.join(e_n17e, "Wine.app/Contents/Resources/wine", rel_ff), plain_macho)
            ff_e_files.append(rel_ff)
            ff_e_tp.extend(["--third-party", "{}=engine/media/ffmpeg/build.sh:{}:7.1.6".format(leaf, ffmpeg_sha)])
        write_bytes(os.path.join(e_n17e, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so"), plain_macho)
        r_rec_e1 = run_cli(
            "record", os.path.join(e_n17e, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "--flag", "VMM_VULKAN=1",
            *deps_base_tp,
            "--third-party", "libMoltenVK.dylib=deps.sha256:{}:1.4.0".format(mvk_sha),
            *deps_base_files,
            "lib/wine/aarch64-unix/libMoltenVK.dylib",
        )
        r_rec_e2 = run_cli(
            "record", os.path.join(e_n17e, "Wine.app"),
            "--component", "ffmpeg-glue", "--root", repo, "--path", "crates/foo",
            *ff_e_tp,
            *ff_e_files,
            "lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so",
        )
        r_e_ok = run_cli("check", os.path.join(e_n17e, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        ff_e_tp_bad = list(ff_e_tp)
        ff_e_tp_bad[1] = "{}=engine/media/ffmpeg/build.sh:{}:7.1.6".format(FFMPEG_LEAVES[0], "1" * 64)
        r_rec_e_bad = run_cli(
            "record", os.path.join(e_n17e, "Wine.app"),
            "--component", "ffmpeg-glue", "--root", repo, "--path", "crates/foo",
            *ff_e_tp_bad,
            *ff_e_files,
            "lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so",
        )
        r_e_bad = run_cli("check", os.path.join(e_n17e, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N17",
            r_rec.returncode == 0
            and r.returncode == 1
            and "unpinned third_party" in r.stdout
            and r_rec_b.returncode == 0
            and r_b.returncode == 1
            and "sha256_pre" in r_b.stdout
            and r_rec_c.returncode == 0
            and r_c.returncode == 1
            and "pin " in r_c.stdout
            and r_rec_d.returncode == 0
            and r_d.returncode == 1
            and "missing deps third_party entry" in r_d.stdout
            and r_rec_f.returncode == 0
            and r_f.returncode == 1
            and "expected deps" in r_f.stdout
            and r_rec_e1.returncode == 0
            and r_rec_e2.returncode == 0
            and r_e_ok.returncode == 0
            and r_rec_e_bad.returncode == 0
            and r_e_bad.returncode == 1
            and "sha256_pre" in r_e_bad.stdout,
            r.stdout + r_b.stdout + r_c.stdout + r_d.stdout + r_f.stdout + r_e_ok.stdout + r_e_bad.stdout,
        )

        e_n21 = clone_engine(master_eng, "n21-pgo-gen")
        r_rec = run_cli(
            "record", os.path.join(e_n21, "Wine.app"),
            "--component", "xtajit-x64", "--root", repo, "--pgo", "gen", "--path", "crates/foo",
            "lib/wine/aarch64-windows/vmmate_x64.dll", "lib/wine/aarch64-unix/vmmate_x64.so",
        )
        r = run_cli("check", os.path.join(e_n21, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n21b = clone_engine(master_eng, "n21-pgo-gen-comp")
        write_bytes(os.path.join(e_n21b, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/pgo-marker.bin"), b"pgo")
        r_rec_pg = run_cli(
            "record", os.path.join(e_n21b, "Wine.app"),
            "--component", "pgo-gen", "--root", repo, "--pgo", "gen", "--path", "crates/foo",
            "lib/wine/aarch64-unix/pgo-marker.bin",
        )
        st21 = load_stamp(e_n21b)
        st21["components"]["pgo-gen"]["pgo"] = "none"
        save_stamp(e_n21b, st21)
        r_pg = run_cli("check", os.path.join(e_n21b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_unk_rec = run_cli(
            "record", os.path.join(e_n21b, "Wine.app"),
            "--component", "unknown-writer", "--root", repo,
            "lib/wine/aarch64-unix/pgo-marker.bin",
        )
        e_n21c = clone_engine(master_eng, "n21-unknown-comp")
        st21c = load_stamp(e_n21c)
        st21c["components"]["unknown-writer"] = {
            "commit": commit_base,
            "clean": True,
            "pgo": "none",
            "flags": {},
            "crates": [],
            "input_paths": list(BASE_INPUT_PATHS),
            "linked": {},
            "third_party": {},
            "files": {},
        }
        save_stamp(e_n21c, st21c)
        r_unk_chk = run_cli("check", os.path.join(e_n21c, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_all_w = clone_engine(master_eng, "n21-all-writers")
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/a.vmmcar"), b"car")
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmmedia.so"), plain_macho)
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winedmo.so.wine"), wine_dmo_macho)
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winedmo.so"), plain_macho)
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winecoreaudio_wine.so"), wine_audio_macho)
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winecoreaudio.so"), plain_macho)
        write_bytes(
            os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine"),
            _make_synthetic_macho64(b"WINE_LOADER_BODY", b"\x99" * 64),
        )
        os.unlink(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine"))
        os.symlink(
            "wine.app/Contents/MacOS/wine",
            os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine"),
        )
        os.symlink(
            "../lib/wine/aarch64-unix/wine",
            os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/bin/wine"),
        )
        for leaf in FFMPEG_LEAVES:
            write_bytes(
                os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg", leaf),
                plain_macho,
            )
        write_bytes(os.path.join(e_all_w, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so"), plain_macho)
        w_recs = [
            run_cli("record", os.path.join(e_all_w, "Wine.app"), "--component", "carriers", "--root", repo, "lib/wine/aarch64-carriers"),
            run_cli(
                "record", os.path.join(e_all_w, "Wine.app"), "--component", "media", "--root", repo,
                "lib/wine/aarch64-unix/vmmmedia.so",
                "lib/wine/aarch64-unix/winedmo.so",
                "lib/wine/aarch64-unix/winedmo.so.wine",
            ),
            run_cli(
                "record", os.path.join(e_all_w, "Wine.app"), "--component", "audio", "--root", repo,
                "lib/wine/aarch64-unix/winecoreaudio.so",
                "lib/wine/aarch64-unix/winecoreaudio_wine.so",
            ),
            run_cli(
                "record", os.path.join(e_all_w, "Wine.app"), "--component", "loader", "--root", repo,
                "lib/wine/aarch64-unix/wine.app", "lib/wine/aarch64-unix/wine", "bin/wine",
            ),
            run_cli(
                "record", os.path.join(e_all_w, "Wine.app"), "--component", "ffmpeg", "--root", repo,
                *ff_e_tp,
                *ff_e_files,
            ),
            run_cli(
                "record", os.path.join(e_all_w, "Wine.app"), "--component", "ffmpeg-glue", "--root", repo,
                *ff_e_tp,
                *ff_e_files,
                "lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so",
            ),
        ]
        r_all_rel = run_cli("check", os.path.join(e_all_w, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        r_all_dev = run_cli("check", os.path.join(e_all_w, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64")
        check_case(
            "N21",
            r_rec.returncode == 0
            and r.returncode == 1
            and "pgo=gen" in r.stdout
            and r_rec_pg.returncode == 0
            and r_pg.returncode == 1
            and "disallowed component" in r_pg.stdout
            and r_unk_rec.returncode != 0
            and r_unk_chk.returncode == 1
            and "unknown component" in r_unk_chk.stdout
            and all(x.returncode == 0 for x in w_recs)
            and r_all_rel.returncode == 0
            and r_all_dev.returncode == 0,
            r.stdout + r_pg.stdout + r_unk_chk.stdout + r_all_rel.stdout + r_all_dev.stdout,
        )

        # N22: Unrecorded file present under wine/ refused.
        e_n22 = clone_engine(master_eng, "n22-unrecorded")
        write_bytes(os.path.join(e_n22, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/rogue.so"), b"rogue")
        r = run_cli("check", os.path.join(e_n22, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case("N22", r.returncode == 1 and "unrecorded file" in r.stdout, r.stdout)

        # N23: Canary literal missing from xtajit.so even when stamp matches -> refused.
        e_n23 = clone_engine(master_eng, "n23-canary-miss")
        write_bytes(
            os.path.join(e_n23, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/xtajit.so"),
            _make_synthetic_macho64(b"NO_CANARY_HERE", b"\xAA" * 32),
        )
        r_rec = run_cli(
            "record", os.path.join(e_n23, "Wine.app"),
            "--component", "xtajit-wow", "--root", repo, "--pgo", "use", "--flag", "PGO_RUSTC_CHECK=1", "--path", "crates/foo",
            "lib/wine/aarch64-windows/xtajit.dll",
            "lib/wine/aarch64-unix/xtajit.so",
            "lib/wine/aarch64-unix/vmmate_ndll_wine.so",
            "lib/wine/aarch64-unix/libvmmate_d3d_ndll.dylib",
        )
        r = run_cli(
            "check", os.path.join(e_n23, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release",
            "--canary", canary_tsv, "--wow64",
        )
        check_case("N23", r_rec.returncode == 0 and r.returncode == 1 and "canary: literal" in r.stdout, r.stdout)

        e_n24 = clone_engine(master_eng, "n24-wine-inf")
        write_text(
            os.path.join(e_n24, "Wine.app/Contents/Resources/wine/share/wine/wine.inf"),
            '[CurrentVersionWow64.ntamd64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"wow64cpu.dll"\n\n'
            '[CurrentVersionWow64.ntarm64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\amd64,,2,"xtajit64.dll"\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"nonexistent.dll"\n',
        )
        st = load_stamp(e_n24)
        st["components"]["wine-install"]["files"]["share/wine/wine.inf"] = content_hash(
            os.path.join(e_n24, "Wine.app/Contents/Resources/wine/share/wine/wine.inf")
        )
        save_stamp(e_n24, st)
        r = run_cli("check", os.path.join(e_n24, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n24b = clone_engine(master_eng, "n24-wrong-section")
        write_text(
            os.path.join(e_n24b, "Wine.app/Contents/Resources/wine/share/wine/wine.inf"),
            '[CurrentVersionWow64.ntamd64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"wow64cpu.dll"\n\n'
            '[Wow64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\amd64,,2,"vmmate_x64.dll"\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"xtajit.dll"\n',
        )
        st = load_stamp(e_n24b)
        st["components"]["wine-install"]["files"]["share/wine/wine.inf"] = content_hash(
            os.path.join(e_n24b, "Wine.app/Contents/Resources/wine/share/wine/wine.inf")
        )
        save_stamp(e_n24b, st)
        r_b = run_cli("check", os.path.join(e_n24b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n24c = clone_engine(master_eng, "n24-missing-inf")
        os.unlink(os.path.join(e_n24c, "Wine.app/Contents/Resources/wine/share/wine/wine.inf"))
        st = load_stamp(e_n24c)
        st["components"]["wine-install"]["files"].pop("share/wine/wine.inf", None)
        save_stamp(e_n24c, st)
        r_c = run_cli("check", os.path.join(e_n24c, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n24d = clone_engine(master_eng, "n24-case-insensitive")
        write_text(
            os.path.join(e_n24d, "Wine.app/Contents/Resources/wine/share/wine/wine.inf"),
            '[CURRENTVERSIONWOW64.NTAMD64]\n'
            'HKLM,Software\\Microsoft\\Wow64\\x86,,2,"wow64cpu.dll"\n\n'
            '[CURRENTVERSIONWOW64.NTARM64]\n'
            'HKLM,SOFTWARE\\MICROSOFT\\WOW64\\AMD64,,2,"VMMate_x64.DLL"\n'
            'HKLM,SOFTWARE\\MICROSOFT\\WOW64\\X86,,2,"XTAJIT.DLL"\n',
        )
        st = load_stamp(e_n24d)
        st["components"]["wine-install"]["files"]["share/wine/wine.inf"] = content_hash(
            os.path.join(e_n24d, "Wine.app/Contents/Resources/wine/share/wine/wine.inf")
        )
        save_stamp(e_n24d, st)
        r_d = run_cli("check", os.path.join(e_n24d, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N24",
            r.returncode == 1
            and "vmmate_x64.dll" in r.stdout
            and "xtajit.dll" in r.stdout
            and r_b.returncode == 1
            and "missing [CurrentVersionWow64.ntarm64]" in r_b.stdout
            and r_c.returncode == 1
            and "missing share/wine/wine.inf" in r_c.stdout
            and r_d.returncode == 0,
            r.stdout + r_b.stdout + r_c.stdout + r_d.stdout,
        )

        e_n25 = clone_engine(master_eng, "n25-linked")
        st = load_stamp(e_n25)
        st["components"]["wine-install"]["linked"] = {}
        save_stamp(e_n25, st)
        r = run_cli("check", os.path.join(e_n25, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n25b = clone_engine(master_eng, "n25-ntmem-diff")
        st = load_stamp(e_n25b)
        st["components"]["wine-install"]["linked"]["bin/wineserver"]["libvmmate_ntmem.a"] = "a" * 64
        save_stamp(e_n25b, st)
        r_b = run_cli("check", os.path.join(e_n25b, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N25",
            r.returncode == 1
            and "libvmmate_ntmem.a" in r.stdout
            and r_b.returncode == 1
            and "libvmmate_ntmem.a digest mismatch" in r_b.stdout,
            r.stdout + r_b.stdout,
        )

        e_n26 = clone_engine(master_eng, "n26-x64-swap")
        write_bytes(
            os.path.join(e_n26, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate_x64.so"),
            _make_synthetic_macho64(b"OLD_X64_TRANSLATOR", b"\xBB" * 48),
        )
        r_a = run_cli("check", os.path.join(e_n26, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        e_n26e = clone_engine(master_eng, "n26-loaded-symlink")
        x64_dll = os.path.join(e_n26e, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-windows/vmmate_x64.dll")
        os.unlink(x64_dll)
        os.symlink("xtajit64.dll", x64_dll)
        st = load_stamp(e_n26e)
        st["components"]["xtajit-x64"]["files"]["lib/wine/aarch64-windows/vmmate_x64.dll"] = "link:xtajit64.dll"
        save_stamp(e_n26e, st)
        r_e = run_cli("check", os.path.join(e_n26e, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        check_case(
            "N26",
            r_a.returncode == 1
            and "vmmate_x64.so" in r_a.stdout
            and r_e.returncode == 1
            and "is not a regular file" in r_e.stdout,
            r_a.stdout + r_e.stdout,
        )

        e_n27 = clone_engine(master_eng, "n27-i386-missing")
        os.unlink(os.path.join(e_n27, "Wine.app/Contents/Resources/wine/lib/wine/i386-windows/ntdll.dll"))
        r_rm = run_cli(
            "record", os.path.join(e_n27, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            *deps_base_tp,
            "--remove-missing", *deps_base_files,
        )
        st_n27_after_rm = load_stamp(e_n27)
        check_case(
            "N27-no-unrelated-prune",
            r_rm.returncode == 0
            and "lib/wine/i386-windows/ntdll.dll" in st_n27_after_rm["components"]["wine-install"]["files"],
            str(st_n27_after_rm["components"]["wine-install"]["files"].keys()),
        )
        st_n27_after_rm["components"]["wine-install"]["files"].pop("lib/wine/i386-windows/ntdll.dll", None)
        save_stamp(e_n27, st_n27_after_rm)
        r_wow = run_cli(
            "check", os.path.join(e_n27, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        r_nowow = run_cli(
            "check", os.path.join(e_n27, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release",
        )
        e_n27b = clone_engine(master_eng, "n27-i386-rtlsync-missing")
        st = load_stamp(e_n27b)
        st["components"]["wine-install"]["linked"]["lib/wine/i386-windows/ntdll.dll"].pop(
            "libvmmate_rtlsync-i386.a", None
        )
        save_stamp(e_n27b, st)
        r_rtl_i386 = run_cli(
            "check", os.path.join(e_n27b, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        e_n27c = clone_engine(master_eng, "n27-heap-arm64ec-missing")
        st = load_stamp(e_n27c)
        st["components"]["wine-install"]["linked"]["lib/wine/aarch64-windows/ntdll.dll"].pop(
            "libvmmate_heap-arm64ec.a", None
        )
        save_stamp(e_n27c, st)
        r_heap_ec = run_cli(
            "check", os.path.join(e_n27c, "Wine.app"),
            "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64",
        )
        check_case(
            "N27",
            r_rm.returncode == 0
            and r_wow.returncode == 1
            and "i386-windows/ntdll.dll" in r_wow.stdout
            and r_nowow.returncode == 0
            and r_rtl_i386.returncode == 1
            and "libvmmate_rtlsync-i386.a" in r_rtl_i386.stdout
            and r_heap_ec.returncode == 1
            and "libvmmate_heap-arm64ec.a" in r_heap_ec.stdout,
            r_wow.stdout + r_nowow.stdout + r_rtl_i386.stdout + r_heap_ec.stdout,
        )

        e_n29 = clone_engine(master_eng, "n29-bad-flags")
        r_rec = run_cli(
            "record", os.path.join(e_n29, "Wine.app"),
            "--component", "deps", "--root", repo, "--path", "crates/foo",
            "--flag", "VMM_TEB_TSD=1",
            "--flag", "VMM_OWN_CRYPTO=1",
            "--flag", "VMMATE_PGO=gen",
            "--flag", "VMM_UNVERIFIED_BUILD=rust-receipt-missing",
            "--flag", "VMMATE_CUSTOM_PGO=1",
            *deps_base_tp,
            *deps_base_files,
        )
        r = run_cli("check", os.path.join(e_n29, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release")
        r_n29_dev = run_cli("check", os.path.join(e_n29, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev")
        check_case(
            "N29",
            r_rec.returncode == 0
            and r.returncode == 1
            and "VMM_TEB_TSD" in r.stdout
            and "VMM_OWN_CRYPTO" in r.stdout
            and "VMMATE_PGO=gen" in r.stdout
            and "VMM_UNVERIFIED_BUILD" in r.stdout
            and "VMMATE_CUSTOM_PGO" in r.stdout
            and r_n29_dev.returncode == 0
            and "WARN component deps: forbidden build flag VMM_UNVERIFIED_BUILD" in r_n29_dev.stdout,
            r.stdout + r_n29_dev.stdout,
        )

        e_wa = clone_engine(master_eng, "n-wine-app-sibling")
        write_text(os.path.join(e_wa, "Wine.app", "stray.txt"), "x\n")
        os.symlink("Contents", os.path.join(e_wa, "Wine.app", "link-sib"))
        r_wa_rel = run_cli("check", os.path.join(e_wa, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        r_wa_dev = run_cli("check", os.path.join(e_wa, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64")
        e_ct = clone_engine(master_eng, "n-contents-sibling")
        write_text(os.path.join(e_ct, "Wine.app", "Contents", "Info.plist"), "<plist/>\n")
        os.symlink("Resources", os.path.join(e_ct, "Wine.app", "Contents", "MacOS"))
        r_ct_rel = run_cli("check", os.path.join(e_ct, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        r_ct_dev = run_cli("check", os.path.join(e_ct, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64")
        e_bm = clone_engine(master_eng, "n-build-mismatch")
        write_text(os.path.join(e_bm, "Wine.app/Contents/Resources/BUILD"), "2\n")
        r_bm_rel = run_cli("check", os.path.join(e_bm, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        r_bm_dev = run_cli("check", os.path.join(e_bm, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64")
        e_bi = clone_engine(master_eng, "n-build-invalid")
        write_text(os.path.join(e_bi, "Wine.app/Contents/Resources/BUILD"), "bad\n")
        r_bi_rel = run_cli("check", os.path.join(e_bi, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_bx = clone_engine(master_eng, "n-build-missing")
        os.unlink(os.path.join(e_bx, "Wine.app/Contents/Resources/BUILD"))
        r_bx_rel = run_cli("check", os.path.join(e_bx, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N-layout-build",
            r_wa_rel.returncode == 1
            and "unknown entry in Wine.app: stray.txt" in r_wa_rel.stdout
            and "symlink in Wine.app: link-sib" in r_wa_rel.stdout
            and r_wa_dev.returncode == 0
            and "WARN unknown entry in Wine.app: stray.txt" in r_wa_dev.stdout
            and r_ct_rel.returncode == 1
            and "unknown entry in Wine.app/Contents: Info.plist" in r_ct_rel.stdout
            and "symlink in Wine.app/Contents: MacOS" in r_ct_rel.stdout
            and r_ct_dev.returncode == 0
            and r_bm_rel.returncode == 1
            and "BUILD mismatch" in r_bm_rel.stdout
            and r_bm_dev.returncode == 0
            and "WARN BUILD mismatch" in r_bm_dev.stdout
            and r_bi_rel.returncode == 1
            and "invalid BUILD" in r_bi_rel.stdout
            and r_bx_rel.returncode == 1
            and "missing BUILD" in r_bx_rel.stdout,
            r_wa_rel.stdout + r_ct_rel.stdout + r_bm_rel.stdout + r_bi_rel.stdout + r_bx_rel.stdout,
        )

        rb_root = os.path.join(tmp, "rcpt-test")
        rb_src = os.path.join(rb_root, "src")
        rb_build = os.path.join(rb_root, "build")
        rb_prefix = os.path.join(rb_root, "prefix")
        rb_target = os.path.join(rb_root, "target")
        os.makedirs(rb_src, exist_ok=True)
        rb_deps = os.path.join(work, "arm64-deps.selftest", "prepared")
        rb_hdr = os.path.join(rb_deps, "include", "gnutls", "gnutls.h")
        write_text(rb_hdr, "/* gnutls hdr v1 */\n")
        write_text(os.path.join(rb_deps, "include", "freetype2", "ft2build.h"), "/* ft2 hdr v1 */\n")
        write_bytes(os.path.join(rb_deps, "lib", "libfreetype.6.dylib"), b"ft-dylib")
        write_bytes(os.path.join(rb_deps, "lib", "libfreetype.dylib"), b"ft-dylib")
        write_bytes(os.path.join(rb_deps, "lib", "libgnutls.30.dylib"), b"gn-dylib")
        write_bytes(os.path.join(rb_deps, "lib", "libgnutls.dylib"), b"gn-dylib")
        rb_deps_sha = run_cli("dir-hash", rb_deps).stdout.strip()
        rb_makefile_good = (
            "CC = /usr/bin/clang\n"
            "LDFLAGS = \n"
            "CPPFLAGS = \n"
            "PE_ARCHS = arm64ec aarch64 i386\n"
            "CFLAGS = -g -O2\n"
            "aarch64_CFLAGS = -g -O2 -march=armv8.4-a+norcpc\n"
            "arm64ec_CFLAGS = -g -O2 -march=armv8.4-a+norcpc\n"
            "GNUTLS_CFLAGS = -I{d}/include\n"
            "GNUTLS_LIBS = -L{d}/lib -lgnutls\n"
            "FREETYPE_CFLAGS = -I{d}/include/freetype2\n"
            "FREETYPE_LIBS = -L{d}/lib -lfreetype\n"
        ).format(d=rb_deps)
        write_text(os.path.join(rb_build, "Makefile"), rb_makefile_good)
        write_text(os.path.join(rb_build, "include", "config.h"), '#define SONAME_LIBFREETYPE "libfreetype.6.dylib"\n')
        ntmem_n = os.path.join(rb_build, "dlls", "ntdll", "libvmmate_ntmem.a")
        ntmem_s = os.path.join(rb_build, "server", "libvmmate_ntmem.a")
        write_bytes(ntmem_n, b"!<arch>\nntmem-v1")
        write_bytes(ntmem_s, b"!<arch>\nntmem-v1")
        ms_bin = os.path.join(rb_prefix, "bin", "vmmate-server")
        ntlm_bin = os.path.join(rb_prefix, "bin", "vmmate-ntlm-auth")
        car_bin = os.path.join(rb_target, "aarch64-apple-darwin", "release", "vmmate-carrier")
        gdi_bin = os.path.join(rb_prefix, "lib", "wine", "aarch64-unix", "libvmmate_gdi.dylib")
        dns_bin = os.path.join(rb_prefix, "lib", "wine", "aarch64-unix", "dnsapi.so")
        vk_bin = os.path.join(rb_prefix, "lib", "wine", "aarch64-unix", "libvmmate_vkdrv.dylib")
        wm_bin = os.path.join(rb_prefix, "lib", "wine", "aarch64-unix", "winemac.so")
        for p, b in (
            (ms_bin, b"ms"),
            (ntlm_bin, b"ntlm"),
            (car_bin, b"car"),
            (gdi_bin, b"gdi"),
            (dns_bin, b"rust-dns"),
            (vk_bin, b"vk"),
            (wm_bin, b"wm"),
        ):
            write_bytes(p, b)
        rb_make_ch_args: List[str] = []
        for prod_key, b_rel, i_rel, _wow_only in WINE_PRODUCT_SPECS:
            b_full = os.path.join(rb_build, b_rel)
            if prod_key in ("wineserver", "loader-wine", "loader-wine-low", "ntdll.so", "winevulkan.so", "dnsapi.so", "winecoreaudio.so", "winedmo.so"):
                b_data = _make_synthetic_macho64(("RB_" + prod_key).encode("ascii"), b"\xAA" * 32)
                i_data = _make_synthetic_macho64(("RB_" + prod_key).encode("ascii"), b"\xBB" * 64, vmsize=0x8000)
            else:
                b_data = ("MZ_" + prod_key).encode("ascii")
                i_data = b_data
            write_bytes(b_full, b_data)
            if i_rel is not None:
                write_bytes(os.path.join(rb_prefix, i_rel), i_data)
            rb_make_ch_args.extend(["--content-hash", "{}={}".format(prod_key, b_full)])
        rc_common = [
            "receipt-check",
            "--root", repo,
            "--work", work,
            "--src", rb_src,
            "--build", rb_build,
            "--prefix", rb_prefix,
            "--target", rb_target,
            "--dest-populated=0",
            "--env-wow64=1",
            "--env-arm64ec=1",
            "--env-teb-tsd=",
            "--env-lane-patches=",
            "--env-winemac=1",
            "--env-pe-march=armv8.4-a+norcpc",
        ]
        r_rc_miss = run_cli(*rc_common)
        r_rw_cfg = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-configure-receipt"), "--root", repo,
            "--meta", "deps_sha256=" + rb_deps_sha,
            "--flag", "VMM_WOW64=1",
            "--flag", "VMM_ARM64EC=1",
            "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_WINEMAC=1",
            "--flag", "VMM_PE_MARCH=armv8.4-a+norcpc",
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
        )
        r_rw_rust = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-rust-receipt"), "--root", repo,
            "--flag", "VMM_WOW64=1",
            "--flag", "VMM_ARM64EC=1",
            "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_LANE_PATCHES=",
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            "--hash", "vmmate-server=" + ms_bin,
            "--hash", "vmmate-ntlm-auth=" + ntlm_bin,
            "--hash", "vmmate-carrier=" + car_bin,
            "--hash", "libvmmate_gdi.dylib=" + gdi_bin,
            "--hash", "libvmmate_dnsapi.dylib=" + dns_bin,
            "--hash", "libvmmate_vkdrv.dylib=" + vk_bin,
        )
        r_rw_make = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-make-receipt"), "--root", repo,
            "--meta", "mode=full",
            "--work", work,
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            *rb_make_ch_args,
        )
        r_rc_ok = run_cli(*rc_common)
        cd_args = ["configure-deps-check", "--work", work, "--build", rb_build]
        work_link = os.path.join(tmp, "work-approved-link")
        os.symlink(work, work_link)
        clean_cfg = run_cli("configure-deps-check", "--work", work_link, "--build", rb_build)
        write_text(rb_hdr, "/* changed after configure */\n")
        changed_cfg = run_cli(*cd_args)
        changed_rc = run_cli(*rc_common)
        write_text(rb_hdr, "/* gnutls hdr v1 */\n")
        check_case(
            "N-configure-deps-header",
            clean_cfg.returncode == 0 and changed_cfg.returncode == 1
            and "configure-deps-mismatch" in changed_cfg.stderr
            and changed_rc.returncode == 0
            and any(line.startswith("VMM_UNVERIFIED_BUILD=") and "configure-deps-mismatch" in line
                    for line in changed_rc.stdout.splitlines()),
            clean_cfg.stderr + changed_cfg.stderr + changed_rc.stdout,
        )
        ft_alias = os.path.join(rb_deps, "lib", "libfreetype.dylib")
        os.unlink(ft_alias)
        os.symlink("libfreetype.6.dylib", ft_alias)
        sym_cfg = run_cli(*cd_args)
        os.unlink(ft_alias)
        write_bytes(ft_alias, b"ft-dylib")
        check_case("N-configure-deps-symlink",
                   sym_cfg.returncode == 1 and "configure-deps-unreadable" in sym_cfg.stderr, sym_cfg.stderr)
        _, _, _, dep_flags = _scan_makefile(os.path.join(rb_build, "Makefile"))
        for label, root, values, digest in (
            ("root-invalid", tmp, dep_flags, rb_deps_sha),
            ("flags-missing", work, {}, rb_deps_sha),
            ("flags-mismatch", work, dict(dep_flags, GNUTLS_LIBS="-lgnutls"), rb_deps_sha),
            ("digest-invalid", work, dep_flags, "bad"),
            ("digest-missing", work, dep_flags, None),
        ):
            reason = _configured_deps_error(root, values, digest)
            check_case("N-configure-deps-" + label, reason == "configure-deps-" + label, str(reason))
        for rel, err in (("Makefile", "configure-makefile-mismatch"), ("include/config.h", "configure-config-h-mismatch")):
            path = os.path.join(rb_build, rel)
            with open(path, "rb") as stream:
                saved = stream.read()
            write_bytes(path, saved + b"\n")
            bad_hash = run_cli(*cd_args)
            write_bytes(path, saved)
            check_case("N-" + err, bad_hash.returncode == 1 and err in bad_hash.stderr, bad_hash.stderr)
        write_bytes(dns_bin, b"stale-dns")
        r_dns_stale = run_cli(*rc_common)
        write_bytes(dns_bin, b"rust-dns")
        check_case("N-dns-stale-rust", r_dns_stale.returncode == 0 and
                   "rust-hash-mismatch-libvmmate_dnsapi.dylib" in r_dns_stale.stdout, r_dns_stale.stdout)
        write_bytes(ntmem_s, b"!<arch>\nntmem-tampered")
        r_rc_tamp = run_cli(*rc_common)
        write_bytes(ntmem_s, b"!<arch>\nntmem-v1")
        r_rw_part = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-make-receipt"), "--root", repo,
            "--meta", "mode=partial",
            "--work", work,
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            *rb_make_ch_args,
        )
        r_rc_part = run_cli(*rc_common)
        ff_src = os.path.join(rb_root, "ff-src")
        ff_inst = os.path.join(rb_root, "ff-inst")
        write_text(os.path.join(ff_src, "include", "libavcodec", "avcodec.h"), "/* hdr v1 */\n")
        for lib in FFMPEG_LEAVES:
            data = ("ff-" + lib).encode("utf-8")
            write_bytes(os.path.join(ff_src, lib), data)
            write_bytes(os.path.join(ff_inst, lib), data)
        r_ff_wr = run_cli(
            "ffmpeg-receipt-write", os.path.join(ff_src, ".vmmate-ffmpeg-receipt"),
            "--root", repo,
            "--ffmpeg-dir", ff_src,
            "--version", "7.1.6",
            "--tarball-sha256", ffmpeg_sha,
            "--macos-floor", "27.0",
            *["--ff-flag=" + fl for fl in ff_test_flags],
        )
        ff_inc_sha = run_cli("dir-hash", os.path.join(ff_src, "include")).stdout.strip()
        r_ff_ok = run_cli(
            "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
            "--macos-floor", "27.0", "--include-sha256", ff_inc_sha,
        )
        write_bytes(os.path.join(ff_inst, FFMPEG_LEAVES[0]), b"tampered-ff")
        r_ff_bad = run_cli(
            "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
            "--macos-floor", "27.0", "--include-sha256", ff_inc_sha,
        )
        write_bytes(os.path.join(ff_inst, FFMPEG_LEAVES[0]), ("ff-" + FFMPEG_LEAVES[0]).encode("utf-8"))
        miss_lines = r_rc_miss.stdout.splitlines()
        ok_lines = r_rc_ok.stdout.splitlines()
        tamp_lines = r_rc_tamp.stdout.splitlines()
        part_lines = r_rc_part.stdout.splitlines()
        ff_ok_lines = r_ff_ok.stdout.splitlines()
        ff_bad_lines = r_ff_bad.stdout.splitlines()
        check_case(
            "N-receipts",
            r_rc_miss.returncode == 0
            and "VMM_LANE_PATCHES=" in miss_lines
            and any(l.startswith("VMM_UNVERIFIED_BUILD=") and "rust-receipt-missing" in l for l in miss_lines)
            and r_rw_cfg.returncode == 0
            and r_rw_rust.returncode == 0
            and r_rw_make.returncode == 0
            and r_rc_ok.returncode == 0
            and "VMM_LANE_PATCHES=" in ok_lines
            and "VMM_PE_MARCH=" + FROZEN_PE_MARCH in ok_lines
            and not any(l.startswith("VMM_UNVERIFIED_BUILD=") for l in ok_lines)
            and r_rc_tamp.returncode == 0
            and "VMM_LANE_PATCHES=" in tamp_lines
            and any(
                l.startswith("VMM_UNVERIFIED_BUILD=")
                and "rust-hash-mismatch-ntmem_server" in l
                and "make-hash-mismatch-ntmem_server" in l
                for l in tamp_lines
            )
            and r_rw_part.returncode == 0
            and r_rc_part.returncode == 0
            and any(l.startswith("VMM_UNVERIFIED_BUILD=") and "make-partial" in l for l in part_lines)
            and r_ff_wr.returncode == 0
            and r_ff_ok.returncode == 0
            and len(ff_ok_lines) == len(FFMPEG_LEAVES)
            and all("={}:{}:7.1.6".format(FFMPEG_PIN_REL, ffmpeg_sha) in l for l in ff_ok_lines)
            and r_ff_bad.returncode == 0
            and len(ff_bad_lines) == len(FFMPEG_LEAVES)
            and all("=none:" in l and l.endswith(":unknown") for l in ff_bad_lines),
            r_rc_miss.stdout + r_rc_ok.stdout + r_rc_tamp.stdout + r_rc_part.stdout + r_ff_wr.stderr + r_ff_ok.stdout + r_ff_bad.stdout,
        )

        r_cli_bad_opt = run_cli(
            "record", master_app, "--component", "deps", "--root", repo, "--bogus-opt",
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
        )
        r_cli_bad_chk = run_cli(
            "check", master_app, "--root", repo, "--freeze", commit_base, "--mode", "release", "extra-pos"
        )
        r_cli_bad_hash = run_cli("hash", ntmem_a, "extra-pos")
        check_case(
            "N-cli",
            r_cli_bad_opt.returncode != 0 and r_cli_bad_chk.returncode != 0 and r_cli_bad_hash.returncode != 0,
            r_cli_bad_opt.stderr + r_cli_bad_chk.stderr + r_cli_bad_hash.stderr,
        )

        e_sym = clone_engine(master_eng, "n-symlink-escape-cycle")
        esc_rel = "bin/esc-link"
        abs_rel = "bin/abs-link"
        cyc_a_rel = "bin/cyc-a"
        cyc_b_rel = "bin/cyc-b"
        up_rel = "bin/up-link"
        os.symlink("../../BUILD", os.path.join(e_sym, "Wine.app/Contents/Resources/wine", esc_rel))
        os.symlink("/etc/passwd", os.path.join(e_sym, "Wine.app/Contents/Resources/wine", abs_rel))
        os.symlink("cyc-b", os.path.join(e_sym, "Wine.app/Contents/Resources/wine", cyc_a_rel))
        os.symlink("cyc-a", os.path.join(e_sym, "Wine.app/Contents/Resources/wine", cyc_b_rel))
        os.symlink("..", os.path.join(e_sym, "Wine.app/Contents/Resources/wine", up_rel))
        r_sym_rec = run_cli(
            "record", os.path.join(e_sym, "Wine.app"),
            "--component", "loader", "--root", repo,
            esc_rel, abs_rel, cyc_a_rel, cyc_b_rel, up_rel,
        )
        r_sym_chk = run_cli("check", os.path.join(e_sym, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N-symlink",
            r_sym_rec.returncode == 0
            and r_sym_chk.returncode == 1
            and "symlink escapes wine/: bin/esc-link" in r_sym_chk.stdout
            and "symlink escapes wine/: bin/abs-link" in r_sym_chk.stdout
            and "symlink cycle under wine/: bin/cyc-a" in r_sym_chk.stdout
            and "symlink cycle under wine/: bin/up-link" in r_sym_chk.stdout,
            r_sym_chk.stdout + r_sym_rec.stderr,
        )

        e_narrow = clone_engine(master_eng, "n-narrow-input-paths")
        st = load_stamp(e_narrow)
        for comp_data in st["components"].values():
            comp_data["input_paths"] = ["profiles/pgo"]
        save_stamp(e_narrow, st)
        r_narrow_crate = run_cli("check", os.path.join(e_narrow, "Wine.app"), "--root", repo, "--freeze", commit_crate, "--mode", "release", "--wow64")
        r_narrow_docs = run_cli("check", os.path.join(e_narrow, "Wine.app"), "--root", repo, "--freeze", commit_docs, "--mode", "release", "--wow64")
        check_case(
            "N-blanket-diff",
            r_narrow_crate.returncode == 1
            and "crates/foo/lib.rs" in r_narrow_crate.stdout
            and r_narrow_docs.returncode == 0,
            r_narrow_crate.stdout + r_narrow_docs.stdout,
        )

        e_ej = clone_engine(master_eng, "n-engine-json")
        ej_path = os.path.join(e_ej, "Wine.app/Contents/Resources", ENGINE_JSON_FILENAME)
        write_text(ej_path, json.dumps({"name": master_name, "arch": "arm64", "env": {"TAMPER": "1"}}) + "\n")
        r_ej_deps = run_cli(
            "record", os.path.join(e_ej, "Wine.app"),
            "--component", "deps", "--root", repo,
            *deps_base_tp,
            *deps_base_files,
        )
        r_ej_bad = run_cli("check", os.path.join(e_ej, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        write_bytes(os.path.join(e_ej, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/c.vmmcar"), b"car")
        r_ej_car = run_cli("record", os.path.join(e_ej, "Wine.app"), "--component", "carriers", "--root", repo, "lib/wine/aarch64-carriers")
        r_ej_still_bad = run_cli("check", os.path.join(e_ej, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_ej_clean = clone_engine(master_eng, "n-engine-json-carriers-ok")
        write_text(
            os.path.join(e_ej_clean, "Wine.app/Contents/Resources", ENGINE_JSON_FILENAME),
            json.dumps({"name": master_name, "arch": "arm64", "carriers": {"dir": "lib/wine/aarch64-carriers", "count": 1}}) + "\n",
        )
        write_bytes(os.path.join(e_ej_clean, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/c.vmmcar"), b"car")
        r_ej_car_ok = run_cli("record", os.path.join(e_ej_clean, "Wine.app"), "--component", "carriers", "--root", repo, "lib/wine/aarch64-carriers")
        r_ej_ok = run_cli("check", os.path.join(e_ej_clean, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        st = load_stamp(e_ej_clean)
        st.pop("engine_json_sha256", None)
        save_stamp(e_ej_clean, st)
        r_ej_miss_rel = run_cli("check", os.path.join(e_ej_clean, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        r_ej_miss_dev = run_cli("check", os.path.join(e_ej_clean, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "dev", "--wow64")
        check_case(
            "N-engine-json",
            r_ej_deps.returncode == 0
            and r_ej_bad.returncode == 1
            and "digest mismatch" in r_ej_bad.stdout
            and r_ej_car.returncode == 0
            and r_ej_still_bad.returncode == 1
            and "base content mismatch vs wine-install" in r_ej_still_bad.stdout
            and r_ej_car_ok.returncode == 0
            and r_ej_ok.returncode == 0
            and r_ej_miss_rel.returncode == 1
            and "missing engine_json_sha256" in r_ej_miss_rel.stdout
            and r_ej_miss_dev.returncode == 0
            and "WARN stamp missing engine_json_sha256" in r_ej_miss_dev.stdout,
            r_ej_bad.stdout + r_ej_still_bad.stdout + r_ej_ok.stdout + r_ej_miss_rel.stdout + r_ej_miss_dev.stdout,
        )

        # N30: Unsigned Mach-O and malformed Mach-O (app-controlled bogus sizes) hash raw safely;
        # symlink hashes as link:<target> without following.
        unsigned1 = os.path.join(tmp, "unsigned1.dylib")
        unsigned2 = os.path.join(tmp, "unsigned2.dylib")
        bogus = os.path.join(tmp, "bogus.dylib")
        dangling = os.path.join(tmp, "dangling-link")
        b_u1 = _make_synthetic_macho64(b"UNSIGNED_BODY_1", None)
        b_u2 = _make_synthetic_macho64(b"UNSIGNED_BODY_2", None)
        b_bogus = struct.pack("<IIIIIIII", MH_MAGIC_64, 0x0100000C, 0, 2, 0xFFFFFFFF, 0xFFFFFFFF, 0, 0)
        write_bytes(unsigned1, b_u1)
        write_bytes(unsigned2, b_u2)
        write_bytes(bogus, b_bogus)
        os.symlink("does-not-exist", dangling)
        hu1 = run_cli("hash", unsigned1).stdout.strip()
        hu2 = run_cli("hash", unsigned2).stdout.strip()
        hbog = run_cli("hash", bogus).stdout.strip()
        hlink = run_cli("hash", dangling).stdout.strip()
        check_case(
            "N30",
            hu1 == "ch1:" + hashlib.sha256(b_u1).hexdigest()
            and hu2 != hu1
            and hbog == "ch1:" + hashlib.sha256(b_bogus).hexdigest()
            and hlink == "link:does-not-exist",
            "hu1={} hu2={} hbog={} hlink={}".format(hu1, hu2, hbog, hlink),
        )

        # Regression H2 (prune scope): --remove-missing never prunes unrelated missing paths.
        e_h2p = clone_engine(master_eng, "n-h2-prune-scope")
        write_bytes(os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/old.vmmcar"), b"old")
        st_h2p = load_stamp(e_h2p)
        st_h2p["components"]["wine-install"]["files"]["lib/wine/aarch64-carriers/old.vmmcar"] = content_hash(
            os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/old.vmmcar")
        )
        st_h2p["components"]["wine-install"]["files"]["lib/wine/aarch64-unix/wine-low"] = content_hash(wine_low_bin)
        save_stamp(e_h2p, st_h2p)
        os.unlink(os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/old.vmmcar"))
        os.unlink(os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/libgnutls.30.dylib"))
        write_bytes(os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-carriers/new.vmmcar"), b"new")
        r_h2_car = run_cli(
            "record", os.path.join(e_h2p, "Wine.app"),
            "--component", "carriers", "--root", repo, "--remove-missing", "lib/wine/aarch64-carriers",
        )
        st_after_car = load_stamp(e_h2p)
        r_h2_car_chk = run_cli("check", os.path.join(e_h2p, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        write_bytes(
            os.path.join(e_h2p, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine.app/Contents/MacOS/wine"),
            _make_synthetic_macho64(b"WINE_LOADER_BODY", b"\x88" * 48),
        )
        r_h2_ldr = run_cli(
            "record", os.path.join(e_h2p, "Wine.app"),
            "--component", "loader", "--root", repo, "--remove-missing", "lib/wine/aarch64-unix/wine.app",
        )
        st_after_ldr = load_stamp(e_h2p)
        check_case(
            "N-H2-prune-scope",
            r_h2_car.returncode == 0
            and "lib/wine/aarch64-carriers/old.vmmcar" not in st_after_car["components"]["wine-install"]["files"]
            and "lib/wine/aarch64-unix/libgnutls.30.dylib" in st_after_car["components"]["deps"]["files"]
            and "lib/wine/aarch64-unix/wine-low" in st_after_car["components"]["wine-install"]["files"]
            and r_h2_car_chk.returncode == 1
            and "missing required runtime dependency: lib/wine/aarch64-unix/libgnutls.30.dylib" in r_h2_car_chk.stdout
            and r_h2_ldr.returncode == 0
            and "lib/wine/aarch64-unix/wine-low" not in st_after_ldr["components"]["wine-install"]["files"]
            and "lib/wine/aarch64-unix/libgnutls.30.dylib" in st_after_ldr["components"]["deps"]["files"],
            r_h2_car_chk.stdout + r_h2_car.stderr + r_h2_ldr.stderr,
        )

        # Regression H2 (dep closure): fixed closure, exact path, conditional Vulkan & FFmpeg sets.
        e_h2d1 = clone_engine(master_eng, "n-h2-dep-missing")
        os.unlink(os.path.join(e_h2d1, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/libpng16.16.dylib"))
        r_h2d1_rec = run_cli(
            "record", os.path.join(e_h2d1, "Wine.app"),
            "--component", "deps", "--root", repo,
            "--third-party", "libfreetype.6.dylib=deps-arm64-extra.sha256:{}:2.15.0".format(ft_sha),
            "--third-party", "libgnutls.30.dylib=deps-arm64.sha256:{}:3.8.14".format(gnutls_sha),
            "lib/wine/aarch64-unix/libfreetype.6.dylib",
            "lib/wine/aarch64-unix/libgnutls.30.dylib",
        )
        r_h2d1_chk = run_cli("check", os.path.join(e_h2d1, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_h2d2 = clone_engine(master_eng, "n-h2-vulkan-missing")
        r_h2d2_rec = run_cli(
            "record", os.path.join(e_h2d2, "Wine.app"),
            "--component", "deps", "--root", repo, "--flag", "VMM_VULKAN=1",
            *deps_base_tp, *deps_base_files,
        )
        r_h2d2_chk = run_cli("check", os.path.join(e_h2d2, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_h2d3 = clone_engine(master_eng, "n-h2-ffmpeg-partial")
        write_bytes(os.path.join(e_h2d3, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/libavcodec.61.dylib"), plain_macho)
        r_h2d3_rec = run_cli(
            "record", os.path.join(e_h2d3, "Wine.app"),
            "--component", "ffmpeg", "--root", repo,
            "--third-party", "libavcodec.61.dylib=engine/media/ffmpeg/build.sh:{}:7.1.6".format(ffmpeg_sha),
            "lib/wine/aarch64-unix/vmmate-ffmpeg/libavcodec.61.dylib",
        )
        r_h2d3_chk = run_cli("check", os.path.join(e_h2d3, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        e_h2d4 = clone_engine(master_eng, "n-h2-wrong-path")
        write_bytes(os.path.join(e_h2d4, "Wine.app/Contents/Resources/wine/bin/libMoltenVK.dylib"), plain_macho)
        r_h2d4_rec = run_cli(
            "record", os.path.join(e_h2d4, "Wine.app"),
            "--component", "deps", "--root", repo,
            *deps_base_tp,
            "--third-party", "libMoltenVK.dylib=deps.sha256:{}:1.4.0".format(mvk_sha),
            *deps_base_files,
            "bin/libMoltenVK.dylib",
        )
        r_h2d4_chk = run_cli("check", os.path.join(e_h2d4, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N-H2-dep-closure",
            r_h2d1_rec.returncode == 0
            and r_h2d1_chk.returncode == 1
            and "missing required runtime dependency: lib/wine/aarch64-unix/libpng16.16.dylib" in r_h2d1_chk.stdout
            and r_h2d2_rec.returncode == 0
            and r_h2d2_chk.returncode == 1
            and "Vulkan enabled/referenced" in r_h2d2_chk.stdout
            and r_h2d3_rec.returncode == 0
            and r_h2d3_chk.returncode == 1
            and "missing required FFmpeg closure member" in r_h2d3_chk.stdout
            and r_h2d4_rec.returncode == 0
            and r_h2d4_chk.returncode == 1
            and "at unexpected path bin/libMoltenVK.dylib" in r_h2d4_chk.stdout,
            r_h2d1_chk.stdout + r_h2d2_chk.stdout + r_h2d3_chk.stdout + r_h2d4_chk.stdout,
        )

        # Regression H3: make->install stale PE ntdll.dll, arbitrary loader/game variants,
        # and tampered Wine audio/winedmo fallbacks.
        r_rw_make_ok = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-make-receipt"), "--root", repo,
            "--meta", "mode=full", "--work", work,
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            *rb_make_ch_args,
        )
        ntdll_b = os.path.join(rb_build, "dlls/ntdll/aarch64-windows/ntdll.dll")
        ntdll_i = os.path.join(rb_prefix, "lib/wine/aarch64-windows/ntdll.dll")
        write_bytes(ntdll_b, b"MZ_STALE_NTDLL64")
        write_bytes(ntdll_i, b"MZ_STALE_NTDLL64")
        r_h3_stale = run_cli(*rc_common)
        write_bytes(ntdll_b, b"MZ_ntdll.dll-aarch64")
        write_bytes(ntdll_i, b"MZ_ntdll.dll-aarch64")

        e_h3_ldr = clone_engine(master_eng, "n-h3-loader")
        w_h3 = os.path.join(e_h3_ldr, "Wine.app/Contents/Resources/wine")
        u_h3 = os.path.join(w_h3, "lib/wine/aarch64-unix")
        os.unlink(os.path.join(u_h3, "wine"))
        os.symlink("wine.app/Contents/MacOS/wine", os.path.join(u_h3, "wine"))
        os.symlink("../lib/wine/aarch64-unix/wine", os.path.join(w_h3, "bin/wine"))
        os.symlink("wine-game.app/Contents/MacOS/wine", os.path.join(u_h3, "wine-game"))
        os.symlink("wine-low-game.app/Contents/MacOS/wine", os.path.join(u_h3, "wine-low-game"))
        write_bytes(os.path.join(u_h3, "wine.app/Contents/MacOS/wine"), _make_synthetic_macho64(b"WINE_LOADER_BODY", b"\x11" * 48))
        write_bytes(os.path.join(u_h3, "wine-game.app/Contents/MacOS/wine"), _make_synthetic_macho64(b"WINE_LOADER_BODY", b"\x22" * 48))
        write_bytes(os.path.join(u_h3, "wine-low.app/Contents/MacOS/wine"), _make_synthetic_macho64(b"WINE_LOW_BODY", b"\x33" * 48))
        write_bytes(os.path.join(u_h3, "wine-low-game.app/Contents/MacOS/wine"), _make_synthetic_macho64(b"WINE_LOW_BODY", b"\x44" * 48))
        h3_ldr_files = [
            "bin/wine",
            "lib/wine/aarch64-unix/wine",
            "lib/wine/aarch64-unix/wine.app",
            "lib/wine/aarch64-unix/wine-game",
            "lib/wine/aarch64-unix/wine-game.app",
            "lib/wine/aarch64-unix/wine-low.app",
            "lib/wine/aarch64-unix/wine-low-game",
            "lib/wine/aarch64-unix/wine-low-game.app",
        ]
        r_h3_l_ok_rec = run_cli(
            "record", os.path.join(e_h3_ldr, "Wine.app"),
            "--component", "loader", "--root", repo, "--remove-missing",
            "--flag", "VMM_LOADER_GAME=1",
            *h3_ldr_files,
        )
        r_h3_l_ok_chk = run_cli("check", os.path.join(e_h3_ldr, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        # Retargeted loader link and stale regular binary at bundled loader link paths must be refused.
        e_h3_retgt = clone_engine(e_h3_ldr, "n-h3-loader-retarget")
        os.unlink(os.path.join(e_h3_retgt, "Wine.app/Contents/Resources/wine/bin/wine"))
        os.symlink("wineserver", os.path.join(e_h3_retgt, "Wine.app/Contents/Resources/wine/bin/wine"))
        os.unlink(os.path.join(e_h3_retgt, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine-game"))
        os.symlink("wine.app/Contents/MacOS/wine", os.path.join(e_h3_retgt, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine-game"))
        run_cli(
            "record", os.path.join(e_h3_retgt, "Wine.app"),
            "--component", "loader", "--root", repo, "--remove-missing",
            "--flag", "VMM_LOADER_GAME=1", *h3_ldr_files,
        )
        r_h3_retgt_chk = run_cli("check", os.path.join(e_h3_retgt, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_h3_stale_bin = clone_engine(e_h3_ldr, "n-h3-loader-stale-bin")
        os.unlink(os.path.join(e_h3_stale_bin, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine"))
        write_bytes(os.path.join(e_h3_stale_bin, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/wine"), wine_loader_macho)
        os.unlink(os.path.join(e_h3_stale_bin, "Wine.app/Contents/Resources/wine/bin/wine"))
        write_bytes(os.path.join(e_h3_stale_bin, "Wine.app/Contents/Resources/wine/bin/wine"), wine_loader_macho)
        run_cli(
            "record", os.path.join(e_h3_stale_bin, "Wine.app"),
            "--component", "loader", "--root", repo, "--remove-missing",
            "--flag", "VMM_LOADER_GAME=1", *h3_ldr_files,
        )
        r_h3_stale_bin_chk = run_cli("check", os.path.join(e_h3_stale_bin, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        write_bytes(os.path.join(u_h3, "wine-low-game.app/Contents/MacOS/wine"), _make_synthetic_macho64(b"ARBITRARY_LOW_GAME", b"\x44" * 48))
        r_h3_l_bad_rec = run_cli(
            "record", os.path.join(e_h3_ldr, "Wine.app"),
            "--component", "loader", "--root", repo, "--remove-missing",
            "--flag", "VMM_LOADER_GAME=1",
            *h3_ldr_files,
        )
        r_h3_l_bad_chk = run_cli("check", os.path.join(e_h3_ldr, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_h3_aud = clone_engine(master_eng, "n-h3-audio-fallback")
        write_bytes(os.path.join(e_h3_aud, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winecoreaudio_wine.so"), _make_synthetic_macho64(b"ROGUE_AUDIO_FALLBACK", b"\x55" * 32))
        write_bytes(os.path.join(e_h3_aud, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winecoreaudio.so"), plain_macho)
        r_h3_aud_rec = run_cli(
            "record", os.path.join(e_h3_aud, "Wine.app"), "--component", "audio", "--root", repo,
            "lib/wine/aarch64-unix/winecoreaudio.so", "lib/wine/aarch64-unix/winecoreaudio_wine.so",
        )
        r_h3_aud_chk = run_cli("check", os.path.join(e_h3_aud, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_h3_dmo = clone_engine(master_eng, "n-h3-winedmo-fallback")
        write_bytes(os.path.join(e_h3_dmo, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winedmo.so.wine"), _make_synthetic_macho64(b"ROGUE_DMO_FALLBACK", b"\x66" * 32))
        write_bytes(os.path.join(e_h3_dmo, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/winedmo.so"), plain_macho)
        r_h3_dmo_rec = run_cli(
            "record", os.path.join(e_h3_dmo, "Wine.app"), "--component", "media", "--root", repo,
            "lib/wine/aarch64-unix/winedmo.so", "lib/wine/aarch64-unix/winedmo.so.wine",
        )
        r_h3_dmo_chk = run_cli("check", os.path.join(e_h3_dmo, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        check_case(
            "N-H3-products",
            r_rw_make_ok.returncode == 0
            and r_h3_stale.returncode == 0
            and "make-product-mismatch-ntdll.dll-aarch64" in r_h3_stale.stdout
            and "install-product-mismatch-ntdll.dll-aarch64" in r_h3_stale.stdout
            and r_h3_l_ok_rec.returncode == 0
            and r_h3_l_ok_chk.returncode == 0
            and r_h3_retgt_chk.returncode == 1
            and "bin/wine symlink target" in r_h3_retgt_chk.stdout
            and "wine-game symlink target" in r_h3_retgt_chk.stdout
            and r_h3_stale_bin_chk.returncode == 1
            and "lib/wine/aarch64-unix/wine must be a symlink" in r_h3_stale_bin_chk.stdout
            and "bin/wine must be a symlink" in r_h3_stale_bin_chk.stdout
            and r_h3_l_bad_rec.returncode == 0
            and r_h3_l_bad_chk.returncode == 1
            and "wine-low-game.app/Contents/MacOS/wine content hash" in r_h3_l_bad_chk.stdout
            and r_h3_aud_rec.returncode == 0
            and r_h3_aud_chk.returncode == 1
            and "winecoreaudio_wine.so content hash" in r_h3_aud_chk.stdout
            and r_h3_dmo_rec.returncode == 0
            and r_h3_dmo_chk.returncode == 1
            and "winedmo.so.wine content hash" in r_h3_dmo_chk.stdout,
            r_h3_stale.stdout + r_h3_l_ok_chk.stdout + r_h3_retgt_chk.stdout + r_h3_stale_bin_chk.stdout + r_h3_l_bad_chk.stdout + r_h3_aud_chk.stdout + r_h3_dmo_chk.stdout,
        )

        # Regression M5: PE_MARCH frozen default even with matching bad env, Makefile march override,
        # RUSTFLAGS override, PGO_RUSTC_CHECK=1 for pgo=use, WINEMAGIC_ARCH=arm64x for WoW.
        r_m5_cfg_bad = run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-configure-receipt"), "--root", repo,
            "--meta", "deps_sha256=" + rb_deps_sha,
            "--flag", "VMM_WOW64=1", "--flag", "VMM_ARM64EC=1", "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_WINEMAC=1", "--flag", "VMM_PE_MARCH=armv8-a",
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
        )
        rc_bad_march = [a if not a.startswith("--env-pe-march=") else "--env-pe-march=armv8-a" for a in rc_common]
        r_m5_rc_bad = run_cli(*rc_bad_march)
        # Restore good configure receipt and check Makefile march override detection.
        run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-configure-receipt"), "--root", repo,
            "--meta", "deps_sha256=" + rb_deps_sha,
            "--flag", "VMM_WOW64=1", "--flag", "VMM_ARM64EC=1", "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_WINEMAC=1", "--flag", "VMM_PE_MARCH=armv8.4-a+norcpc",
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
        )
        write_text(
            os.path.join(rb_build, "Makefile"),
            rb_makefile_good.replace("aarch64_CFLAGS = -g -O2 -march=armv8.4-a+norcpc", "aarch64_CFLAGS = -g -O2 -march=armv8.4-a+norcpc -march=armv8-a"),
        )
        r_m5_mf_bad = run_cli(*rc_common)
        write_text(os.path.join(rb_build, "Makefile"), rb_makefile_good)

        e_m5_march = clone_engine(master_eng, "n-m5-pe-march")
        st_m5 = load_stamp(e_m5_march)
        st_m5["components"]["wine-install"]["flags"]["VMM_PE_MARCH"] = "armv8-a"
        save_stamp(e_m5_march, st_m5)
        r_m5_march_chk = run_cli("check", os.path.join(e_m5_march, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_m5_pgo = clone_engine(master_eng, "n-m5-pgo-check")
        r_m5_pgo_rec = run_cli(
            "record", os.path.join(e_m5_pgo, "Wine.app"),
            "--component", "xtajit-x64", "--root", repo, "--pgo", "use", "--path", "crates/foo",
            "lib/wine/aarch64-windows/vmmate_x64.dll", "lib/wine/aarch64-unix/vmmate_x64.so",
        )
        r_m5_pgo_chk = run_cli("check", os.path.join(e_m5_pgo, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_m5_wm = clone_engine(master_eng, "n-m5-winemagic-arch")
        r_m5_wm_rec = run_cli(
            "record", os.path.join(e_m5_wm, "Wine.app"),
            "--component", "winemagic", "--root", repo, "--flag", "WINEMAGIC_ARCH=arm64", "--path", "crates/foo",
            "lib/wine/aarch64-unix/libvmmate_display.dylib",
            "lib/wine/aarch64-unix/vmmate-gpu-host",
            "lib/wine/aarch64-unix/winemagic.so",
            "lib/wine/aarch64-windows/winemagic.drv",
            "lib/wine/i386-windows/winemagic.drv",
        )
        r_m5_wm_chk = run_cli("check", os.path.join(e_m5_wm, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_m5_rf = clone_engine(master_eng, "n-m5-rustflags")
        r_m5_rf_rec = run_cli_env(
            {"RUSTFLAGS": ""},
            "record", os.path.join(e_m5_rf, "Wine.app"),
            "--component", "winemagic", "--root", repo, "--flag", "WINEMAGIC_ARCH=arm64x", "--path", "crates/foo",
            "lib/wine/aarch64-unix/libvmmate_display.dylib",
            "lib/wine/aarch64-unix/vmmate-gpu-host",
            "lib/wine/aarch64-unix/winemagic.so",
            "lib/wine/aarch64-windows/winemagic.drv",
            "lib/wine/i386-windows/winemagic.drv",
        )
        r_m5_rf_chk = run_cli("check", os.path.join(e_m5_rf, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        e_m5_tools = clone_engine(master_eng, "n-m5-rust-tools")
        r_m5_tools_rec = run_cli_env(
            {
                "CARGO_BUILD_RUSTC_WRAPPER": "sccache",
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER": "/usr/bin/clang",
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS": "",
                "CARGO_PROFILE_RELEASE_OPT_LEVEL": "0",
            },
            "record", os.path.join(e_m5_tools, "Wine.app"),
            "--component", "winemagic", "--root", repo, "--flag", "WINEMAGIC_ARCH=arm64x", "--path", "crates/foo",
            "lib/wine/aarch64-unix/libvmmate_display.dylib",
            "lib/wine/aarch64-unix/vmmate-gpu-host",
            "lib/wine/aarch64-unix/winemagic.so",
            "lib/wine/aarch64-windows/winemagic.drv",
            "lib/wine/i386-windows/winemagic.drv",
        )
        st_m5_tools = load_stamp(e_m5_tools)
        m5_tools_ov = st_m5_tools["components"]["winemagic"]["flags"].get("VMM_ENV_OVERRIDES", "")
        r_m5_tools_chk = run_cli("check", os.path.join(e_m5_tools, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        r_m5_inst_env = run_cli_env({"MAKEFLAGS": "-B", "EXTRACFLAGS": "-O0", "arm64ec_CFLAGS": "-O0"}, *rc_common)
        r_m5_cfg_env = run_cli_env(
            {"GNUMAKEFLAGS": "-r", "CFLAGS": "-O0"},
            "receipt-write", os.path.join(rb_build, ".vmmate-configure-receipt"), "--root", repo,
            "--meta", "deps_sha256=" + rb_deps_sha,
            "--flag", "VMM_WOW64=1", "--flag", "VMM_ARM64EC=1", "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_WINEMAC=1", "--flag", "VMM_PE_MARCH=armv8.4-a+norcpc",
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
        )
        r_m5_mk_env = run_cli_env(
            {"MFLAGS": "-k", "EXTRACFLAGS": "-O0"},
            "receipt-write", os.path.join(rb_build, ".vmmate-make-receipt"), "--root", repo,
            "--meta", "mode=full", "--work", work,
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            *rb_make_ch_args,
        )
        r_m5_cm_rc = run_cli(*rc_common)
        # Restore clean configure and make receipts for subsequent cases.
        run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-configure-receipt"), "--root", repo,
            "--meta", "deps_sha256=" + rb_deps_sha,
            "--flag", "VMM_WOW64=1", "--flag", "VMM_ARM64EC=1", "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_WINEMAC=1", "--flag", "VMM_PE_MARCH=armv8.4-a+norcpc",
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
        )
        run_cli(
            "receipt-write", os.path.join(rb_build, ".vmmate-make-receipt"), "--root", repo,
            "--meta", "mode=full", "--work", work,
            "--hash", "makefile=" + os.path.join(rb_build, "Makefile"),
            "--hash", "config_h=" + os.path.join(rb_build, "include", "config.h"),
            "--hash", "ntmem_ntdll=" + ntmem_n,
            "--hash", "ntmem_server=" + ntmem_s,
            *rb_make_ch_args,
        )

        check_case(
            "N-M5-flags",
            r_m5_cfg_bad.returncode == 0
            and "VMM_PE_MARCH=armv8-a" in r_m5_rc_bad.stdout.splitlines()
            and "pe-march-non-default" in r_m5_rc_bad.stdout
            and "makefile-aarch64-march" in r_m5_mf_bad.stdout
            and r_m5_march_chk.returncode == 1
            and "VMM_PE_MARCH" in r_m5_march_chk.stdout
            and r_m5_pgo_rec.returncode == 0
            and r_m5_pgo_chk.returncode == 1
            and "PGO_RUSTC_CHECK=1" in r_m5_pgo_chk.stdout
            and r_m5_wm_rec.returncode == 0
            and r_m5_wm_chk.returncode == 1
            and "WINEMAGIC_ARCH" in r_m5_wm_chk.stdout
            and r_m5_rf_rec.returncode == 0
            and r_m5_rf_chk.returncode == 1
            and "VMM_ENV_OVERRIDES" in r_m5_rf_chk.stdout
            and r_m5_tools_rec.returncode == 0
            and r_m5_tools_chk.returncode == 1
            and "CARGO_BUILD_RUSTC_WRAPPER" in m5_tools_ov
            and "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER" in m5_tools_ov
            and "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS" in m5_tools_ov
            and "CARGO_PROFILE_RELEASE_OPT_LEVEL" in m5_tools_ov
            and r_m5_inst_env.returncode == 0
            and "install-env-overrides" in r_m5_inst_env.stdout
            and r_m5_cfg_env.returncode == 0
            and r_m5_mk_env.returncode == 0
            and r_m5_cm_rc.returncode == 0
            and "configure-env-overrides" in r_m5_cm_rc.stdout
            and "make-env-overrides" in r_m5_cm_rc.stdout,
            r_m5_rc_bad.stdout + r_m5_mf_bad.stdout + r_m5_march_chk.stdout + r_m5_pgo_chk.stdout + r_m5_wm_chk.stdout + r_m5_rf_chk.stdout + r_m5_tools_chk.stdout + r_m5_inst_env.stdout + r_m5_cm_rc.stdout,
        )

        # Regression M6: third_party-only commit refused, and metadata fallback includes third_party.
        r_m6_chk = run_cli("check", master_app, "--root", repo, "--freeze", commit_tp, "--mode", "release", "--wow64")
        m6_fallback = _cargo_crate_input_paths(repo, ["nonexistent-crate-m6-selftest"])
        check_case(
            "N-M6-third-party",
            r_m6_chk.returncode == 1
            and "third_party/lewton-0.10.2/src/lib.rs" in r_m6_chk.stdout
            and "third_party" in m6_fallback,
            r_m6_chk.stdout + repr(m6_fallback),
        )

        # Regression M7: FFmpeg recipe/header/floor binding & clean retirement of superseded ffmpeg only.
        write_text(os.path.join(ff_src, "include", "libavcodec", "avcodec.h"), "/* hdr TAMPERED */\n")
        r_m7_hdr_bad = run_cli(
            "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
            "--macos-floor", "27.0", "--include-sha256", ff_inc_sha,
        )
        write_text(os.path.join(ff_src, "include", "libavcodec", "avcodec.h"), "/* hdr v1 */\n")
        write_text(os.path.join(repo, "engine", "media", "ffmpeg", "licence-gate.sh"), "#!/usr/bin/env bash\n# edited\nexit 0\n")
        try:
            r_m7_rec_bad = run_cli(
                "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
                "--macos-floor", "27.0", "--include-sha256", ff_inc_sha,
            )
        finally:
            run_git(repo, "checkout", "--", "engine/media/ffmpeg/licence-gate.sh")
        r_m7_fl_bad = run_cli(
            "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
            "--macos-floor", "15.0", "--include-sha256", ff_inc_sha,
        )
        r_m7_env_wr = run_cli_env(
            {"MAKEFLAGS": "-j1", "EXTRACFLAGS": "-O0"},
            "ffmpeg-receipt-write", os.path.join(ff_src, ".vmmate-ffmpeg-receipt"),
            "--root", repo, "--ffmpeg-dir", ff_src, "--version", "7.1.6",
            "--tarball-sha256", ffmpeg_sha, "--macos-floor", "27.0",
            *["--ff-flag=" + fl for fl in ff_test_flags],
        )
        r_m7_env_bad = run_cli(
            "ffmpeg-third-party", "--root", repo, "--ffmpeg-dir", ff_src, "--installed-dir", ff_inst,
            "--macos-floor", "27.0", "--include-sha256", ff_inc_sha,
        )
        run_cli(
            "ffmpeg-receipt-write", os.path.join(ff_src, ".vmmate-ffmpeg-receipt"),
            "--root", repo, "--ffmpeg-dir", ff_src, "--version", "7.1.6",
            "--tarball-sha256", ffmpeg_sha, "--macos-floor", "27.0",
            *["--ff-flag=" + fl for fl in ff_test_flags],
        )

        e_m7_ret = clone_engine(master_eng, "n-m7-retire-clean")
        for leaf in FFMPEG_LEAVES:
            write_bytes(os.path.join(e_m7_ret, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg", leaf), plain_macho)
        write_bytes(os.path.join(e_m7_ret, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so"), plain_macho)
        # First record a dirty ffmpeg component owning all 4 libs.
        write_text(os.path.join(repo, "docs", "x.md"), "# dirty for m7\n")
        try:
            r_m7_ff_dirty = run_cli(
                "record", os.path.join(e_m7_ret, "Wine.app"), "--component", "ffmpeg", "--root", repo,
                *ff_e_tp, *ff_e_files,
            )
        finally:
            run_git(repo, "checkout", "--", "docs/x.md")
        # Now clean ffmpeg-glue replaces all 4 libs -> retires empty dirty ffmpeg component.
        r_m7_glue_clean = run_cli(
            "record", os.path.join(e_m7_ret, "Wine.app"), "--component", "ffmpeg-glue", "--root", repo,
            *ff_e_tp, *ff_e_files, "lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so",
        )
        st_m7_ret = load_stamp(e_m7_ret)
        r_m7_ret_chk = run_cli("check", os.path.join(e_m7_ret, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        # Stale unrelated file owned by dirty ffmpeg must NOT be retired.
        e_m7_keep = clone_engine(master_eng, "n-m7-keep-unrelated")
        for leaf in FFMPEG_LEAVES:
            write_bytes(os.path.join(e_m7_keep, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg", leaf), plain_macho)
        write_bytes(os.path.join(e_m7_keep, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so"), plain_macho)
        write_bytes(os.path.join(e_m7_keep, "Wine.app/Contents/Resources/wine/lib/wine/aarch64-unix/vmmate-ffmpeg/extra.so"), plain_macho)
        write_text(os.path.join(repo, "docs", "x.md"), "# dirty for m7 keep\n")
        try:
            run_cli(
                "record", os.path.join(e_m7_keep, "Wine.app"), "--component", "ffmpeg", "--root", repo,
                *ff_e_tp, *ff_e_files, "lib/wine/aarch64-unix/vmmate-ffmpeg/extra.so",
            )
        finally:
            run_git(repo, "checkout", "--", "docs/x.md")
        run_cli(
            "record", os.path.join(e_m7_keep, "Wine.app"), "--component", "ffmpeg-glue", "--root", repo,
            *ff_e_tp, *ff_e_files, "lib/wine/aarch64-unix/vmmate-ffmpeg/winedmo_ffmpeg.so",
        )
        st_m7_keep = load_stamp(e_m7_keep)
        r_m7_keep_chk = run_cli("check", os.path.join(e_m7_keep, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        # pgo-gen is NEVER retired even when its files are completely overwritten by clean xtajit-x64.
        e_m7_pg = clone_engine(master_eng, "n-m7-never-retire-pgo")
        run_cli(
            "record", os.path.join(e_m7_pg, "Wine.app"), "--component", "pgo-gen", "--root", repo, "--pgo", "gen",
            "lib/wine/aarch64-unix/vmmate_x64.so",
        )
        run_cli(
            "record", os.path.join(e_m7_pg, "Wine.app"), "--component", "xtajit-x64", "--root", repo,
            "--pgo", "use", "--flag", "PGO_RUSTC_CHECK=1",
            "lib/wine/aarch64-windows/vmmate_x64.dll", "lib/wine/aarch64-unix/vmmate_x64.so",
        )
        st_m7_pg = load_stamp(e_m7_pg)
        r_m7_pg_chk = run_cli("check", os.path.join(e_m7_pg, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")

        def is_unpinned_ff(proc: subprocess.CompletedProcess) -> bool:
            lines = proc.stdout.splitlines()
            return (
                proc.returncode == 0
                and len(lines) == len(FFMPEG_LEAVES)
                and all("=none:" in l and l.endswith(":unknown") for l in lines)
            )

        check_case(
            "N-M7-ffmpeg",
            is_unpinned_ff(r_m7_hdr_bad)
            and is_unpinned_ff(r_m7_rec_bad)
            and is_unpinned_ff(r_m7_fl_bad)
            and r_m7_env_wr.returncode == 0
            and is_unpinned_ff(r_m7_env_bad)
            and r_m7_ff_dirty.returncode == 0
            and r_m7_glue_clean.returncode == 0
            and "ffmpeg" not in st_m7_ret["components"]
            and r_m7_ret_chk.returncode == 0
            and "ffmpeg" in st_m7_keep["components"]
            and r_m7_keep_chk.returncode == 1
            and "pgo-gen" in st_m7_pg["components"]
            and r_m7_pg_chk.returncode == 1
            and "disallowed component" in r_m7_pg_chk.stdout,
            r_m7_hdr_bad.stdout + r_m7_hdr_bad.stderr + r_m7_rec_bad.stdout + r_m7_rec_bad.stderr + r_m7_fl_bad.stdout + r_m7_fl_bad.stderr + r_m7_env_wr.stderr + r_m7_env_bad.stdout + r_m7_ret_chk.stdout + r_m7_keep_chk.stdout + r_m7_pg_chk.stdout,
        )

        # Regression item (6): VMM_DROP_NATIVE=1 skips own crates in receipt-check and is never release-eligible.
        rb_drop = os.path.join(tmp, "rcpt-drop-native")
        shutil.copytree(rb_root, rb_drop)
        os.unlink(os.path.join(rb_drop, "prefix", "bin", "vmmate-ntlm-auth"))
        os.unlink(os.path.join(rb_drop, "prefix", "lib", "wine", "aarch64-unix", "libvmmate_vkdrv.dylib"))
        r_dn_rust = run_cli(
            "receipt-write", os.path.join(rb_drop, "build", ".vmmate-rust-receipt"), "--root", nongit,
            "--flag", "VMM_WOW64=1", "--flag", "VMM_ARM64EC=1", "--flag", "VMM_TEB_TSD=",
            "--flag", "VMM_LANE_PATCHES=", "--flag", "VMM_DROP_NATIVE=1",
            "--hash", "ntmem_ntdll=" + os.path.join(rb_drop, "build", "dlls", "ntdll", "libvmmate_ntmem.a"),
            "--hash", "ntmem_server=" + os.path.join(rb_drop, "build", "server", "libvmmate_ntmem.a"),
            "--hash", "vmmate-server=" + os.path.join(rb_drop, "prefix", "bin", "vmmate-server"),
            "--hash", "vmmate-carrier=" + os.path.join(rb_drop, "target", "aarch64-apple-darwin", "release", "vmmate-carrier"),
            "--hash", "libvmmate_gdi.dylib=" + os.path.join(rb_drop, "prefix", "lib", "wine", "aarch64-unix", "libvmmate_gdi.dylib"),
            "--hash", "libvmmate_dnsapi.dylib=" + os.path.join(rb_drop, "prefix", "lib", "wine", "aarch64-unix", "dnsapi.so"),
        )
        r_dn_rc = run_cli(
            "receipt-check",
            "--root", nongit,
            "--work", work,
            "--src", os.path.join(rb_drop, "src"),
            "--build", os.path.join(rb_drop, "build"),
            "--prefix", os.path.join(rb_drop, "prefix"),
            "--target", os.path.join(rb_drop, "target"),
            "--dest-populated=0",
            "--env-wow64=1", "--env-arm64ec=1", "--env-teb-tsd=", "--env-lane-patches=",
            "--env-winemac=1", "--env-pe-march=armv8.4-a+norcpc", "--env-drop-native=1",
        )
        e_dn = clone_engine(master_eng, "n-drop-native")
        st_dn = load_stamp(e_dn)
        st_dn["components"]["wine-install"]["flags"]["VMM_DROP_NATIVE"] = "1"
        save_stamp(e_dn, st_dn)
        r_dn_chk = run_cli("check", os.path.join(e_dn, "Wine.app"), "--root", repo, "--freeze", commit_base, "--mode", "release", "--wow64")
        check_case(
            "N-drop-native",
            r_dn_rust.returncode == 0
            and r_dn_rc.returncode == 0
            and "VMM_DROP_NATIVE=1" in r_dn_rc.stdout.splitlines()
            and "drop-native" in r_dn_rc.stdout
            and "vmmate-ntlm-auth" not in r_dn_rc.stdout
            and "libvmmate_vkdrv.dylib" not in r_dn_rc.stdout
            and r_dn_chk.returncode == 1
            and "forbidden build flag VMM_DROP_NATIVE" in r_dn_chk.stdout,
            r_dn_rc.stdout + r_dn_chk.stdout,
        )



        print("engine-stamp self-test: {} cases ok".format(cases_passed))
        return 0
    except AssertionError as exc:
        print("engine-stamp self-test: FAIL {}".format(exc), file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="engine-stamp.py",
        description="Record and verify release identity stamps for VMMate engines.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run fixture-based self-tests under a temporary directory.",
    )
    sub = parser.add_subparsers(dest="command")

    p_rec = sub.add_parser("record", help="Record a component into vmmate-engine-stamp.json.")
    p_rec.add_argument("wine_app", metavar="Wine.app", help="Path to the engine's Wine.app bundle.")
    p_rec.add_argument("--component", required=True, help="Component name (e.g. wine-install, xtajit-x64).")
    p_rec.add_argument("--root", required=True, help="Path to the vmmate repository root.")
    p_rec.add_argument("--pgo", choices=("use", "gen", "none"), default="none", help="PGO mode.")
    p_rec.add_argument("--flag", action="append", default=[], metavar="K=V", help="Build flag K=V.")
    p_rec.add_argument("--crate", action="append", default=[], metavar="NAME", help="Cargo package name.")
    p_rec.add_argument("--path", action="append", default=[], metavar="P", help="Extra repo-relative input path.")
    p_rec.add_argument("--work", default=None, metavar="WORKDIR", help="Wine build work dir with patched/.")
    p_rec.add_argument(
        "--linked",
        action="append",
        default=[],
        metavar="REL=LIBFILE",
        help="Static library linked into REL.",
    )
    p_rec.add_argument(
        "--third-party",
        action="append",
        default=[],
        metavar="LEAF=PIN:SHA256PRE:VERSION",
        help="Pinned third-party dylib provenance.",
    )
    p_rec.add_argument(
        "--product",
        action="append",
        default=[],
        metavar="KEY=PATH",
        help="Immutable linked Wine product content hash (wine-install only).",
    )
    p_rec.add_argument("--all", action="store_true", dest="include_all", help="Record every file under wine/.")
    p_rec.add_argument(
        "--remove-missing",
        action="store_true",
        help="Drop missing stamp entries in the component's allowed transition subset (loader/carriers).",
    )
    p_rec.add_argument("files", nargs="*", metavar="FILES", help="Files/dirs relative to wine/.")

    p_chk = sub.add_parser("check", help="Verify an engine bundle against a FREEZE commit.")
    p_chk.add_argument("wine_app", metavar="Wine.app", help="Path to the engine's Wine.app bundle.")
    p_chk.add_argument("--root", required=True, help="Path to the vmmate repository root.")
    p_chk.add_argument("--freeze", required=True, metavar="SHA", help="FREEZE commit SHA.")
    p_chk.add_argument("--mode", required=True, choices=("release", "dev"), help="Refusal mode.")
    p_chk.add_argument("--canary", default=None, metavar="FILE", help="Canary TSV file.")
    p_chk.add_argument("--wow64", action="store_true", help="Require i386 WoW64 loaded-set files.")

    p_sd = sub.add_parser("series-digest", help="Print the arm64 patch series sha256 digest.")
    sd_group = p_sd.add_mutually_exclusive_group(required=True)
    sd_group.add_argument("--engine-dir", metavar="DIR", help="Source engine/ directory.")
    sd_group.add_argument("--patched", metavar="DIR", help="Work tree patched/ directory.")

    p_hash = sub.add_parser("hash", help="Print the content hash of a single file or symlink.")
    p_hash.add_argument("file", metavar="FILE", help="Path to hash.")

    p_dh = sub.add_parser("dir-hash", help="Print the canonical sha256 digest of a regular-file directory tree.")
    p_dh.add_argument("dir", metavar="DIR", help="Directory to hash.")

    p_cdc = sub.add_parser(
        "configure-deps-check",
        help="Verify prepared configure dependency tree, Makefile flags, and receipt hashes.",
    )
    p_cdc.add_argument("--work", required=True, metavar="WORKDIR")
    p_cdc.add_argument("--build", required=True, metavar="BUILDDIR")

    p_rw = sub.add_parser("receipt-write", help="Write a JSON build receipt.")
    p_rw.add_argument("receipt", metavar="RECEIPT")
    p_rw.add_argument("--root", required=True)
    p_rw.add_argument("--meta", action="append", default=[], metavar="K=V")
    p_rw.add_argument("--flag", action="append", default=[], metavar="K=V")
    p_rw.add_argument("--hash", action="append", default=[], metavar="K=PATH")
    p_rw.add_argument("--content-hash", action="append", default=[], metavar="K=PATH")
    p_rw.add_argument("--work", default=None, metavar="WORKDIR")

    p_rc = sub.add_parser("receipt-check", help="Verify build receipts and emit wine-install flags.")
    p_rc.add_argument("--root", required=True)
    p_rc.add_argument("--work", required=True)
    p_rc.add_argument("--src", required=True)
    p_rc.add_argument("--build", required=True)
    p_rc.add_argument("--prefix", required=True)
    p_rc.add_argument("--target", required=True)
    p_rc.add_argument("--dest-populated", required=True)
    p_rc.add_argument("--env-wow64", default="")
    p_rc.add_argument("--env-arm64ec", default="")
    p_rc.add_argument("--env-teb-tsd", default="")
    p_rc.add_argument("--env-lane-patches", default="")
    p_rc.add_argument("--env-winemac", default="")
    p_rc.add_argument("--env-pe-march", default="")
    p_rc.add_argument("--env-drop-native", default="")

    p_ffw = sub.add_parser("ffmpeg-receipt-write", help="Write a JSON FFmpeg build receipt.")
    p_ffw.add_argument("receipt", metavar="RECEIPT")
    p_ffw.add_argument("--root", required=True)
    p_ffw.add_argument("--ffmpeg-dir", required=True)
    p_ffw.add_argument("--version", required=True)
    p_ffw.add_argument("--tarball-sha256", required=True)
    p_ffw.add_argument("--macos-floor", required=True)
    p_ffw.add_argument("--ff-flag", action="append", default=[], dest="flags", metavar="FLAG")

    p_ff = sub.add_parser("ffmpeg-third-party", help="Verify FFmpeg receipt and emit third-party specs.")
    p_ff.add_argument("--root", required=True)
    p_ff.add_argument("--ffmpeg-dir", required=True)
    p_ff.add_argument("--installed-dir", required=True)
    p_ff.add_argument("--macos-floor", default=None)
    p_ff.add_argument("--include-sha256", default=None)

    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = _build_parser()
    args, extras = parser.parse_known_args(argv)
    if extras:
        if args.command != "record":
            parser.error("unrecognized arguments: {}".format(" ".join(extras)))
        bad_extras = [tok for tok in extras if not tok or tok.startswith("-") or "\x00" in tok]
        if bad_extras:
            parser.error("unrecognized arguments: {}".format(" ".join(bad_extras)))
        args.files = list(args.files) + extras

    if args.self_test:
        return run_self_test()

    if args.command == "record":
        try:
            record_component(
                wine_app=args.wine_app,
                component=args.component,
                repo_root=args.root,
                pgo=args.pgo,
                flags_raw=args.flag,
                crates=args.crate,
                extra_paths=args.path,
                work_dir=args.work,
                linked_raw=args.linked,
                third_party_raw=args.third_party,
                products_raw=args.product,
                include_all=args.include_all,
                remove_missing=args.remove_missing,
                files=args.files,
            )
            return 0
        except Exception as exc:
            print("engine-stamp record: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "check":
        return check_engine(
            wine_app=args.wine_app,
            repo_root=args.root,
            freeze_sha=args.freeze,
            mode=args.mode,
            canary_file=args.canary,
            wow64=args.wow64,
        )

    if args.command == "series-digest":
        try:
            if args.engine_dir is not None:
                print(series_digest_engine_dir(args.engine_dir))
            else:
                digest, _ = series_digest_patched(args.patched)
                print(digest)
            return 0
        except Exception as exc:
            print("engine-stamp series-digest: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "hash":
        try:
            print(content_hash(args.file))
            return 0
        except Exception as exc:
            print("engine-stamp hash: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "dir-hash":
        try:
            print(_hash_dir_tree(args.dir))
            return 0
        except Exception as exc:
            print("engine-stamp dir-hash: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "configure-deps-check":
        try:
            verify_configure_deps(args.work, args.build)
            return 0
        except Exception as exc:
            print("engine-stamp configure-deps-check: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "receipt-write":
        try:
            write_build_receipt(
                receipt_path=args.receipt,
                repo_root=args.root,
                meta_raw=args.meta,
                flags_raw=args.flag,
                hashes_raw=args.hash,
                content_hashes_raw=args.content_hash,
                work_dir=args.work,
            )
            return 0
        except Exception as exc:
            print("engine-stamp receipt-write: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "receipt-check":
        try:
            for line in check_build_receipts(
                repo_root=args.root,
                work_dir=args.work,
                src_dir=args.src,
                build_dir=args.build,
                prefix_dir=args.prefix,
                target_dir=args.target,
                dest_populated=args.dest_populated,
                env_wow64=args.env_wow64,
                env_arm64ec=args.env_arm64ec,
                env_teb_tsd=args.env_teb_tsd,
                env_lane_patches=args.env_lane_patches,
                env_winemac=args.env_winemac,
                env_pe_march=args.env_pe_march,
                env_drop_native=args.env_drop_native,
            ):
                print(line)
            return 0
        except Exception as exc:
            print("engine-stamp receipt-check: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "ffmpeg-receipt-write":
        try:
            write_ffmpeg_receipt(
                receipt_path=args.receipt,
                repo_root=args.root,
                ffmpeg_dir=args.ffmpeg_dir,
                version=args.version,
                tarball_sha256=args.tarball_sha256,
                macos_floor=args.macos_floor,
                flags=args.flags,
            )
            return 0
        except Exception as exc:
            print("engine-stamp ffmpeg-receipt-write: {}".format(exc), file=sys.stderr)
            return 1

    if args.command == "ffmpeg-third-party":
        try:
            for line in ffmpeg_third_party_args(
                repo_root=args.root,
                ffmpeg_dir=args.ffmpeg_dir,
                installed_dir=args.installed_dir,
                expected_macos_floor=args.macos_floor,
                expected_include_sha256=args.include_sha256,
            ):
                print(line)
            return 0
        except Exception as exc:
            print("engine-stamp ffmpeg-third-party: {}".format(exc), file=sys.stderr)
            return 1

    parser.print_help(sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
