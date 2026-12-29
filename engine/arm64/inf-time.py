#!/usr/bin/env python3
"""Derive a stable mtime for share/wine/wine.inf from what a Wine prefix update installs.

Wine runs a full prefix update whenever wine.inf's mtime (seconds) differs from the prefix's
.update-timestamp, and `make install` writes a fresh timestamp on every build. This script
computes a key over SETUP, wine.inf, the engine's PE module names and named/manifest resources, and
the data files in share/wine/{nls,winmd}, maps it to an integer timestamp, and sets or checks
wine.inf's mtime.

Subcommands:
  key <wine root>     print key and timestamp
  set <wine root>     set atime and mtime of wine.inf, print key and timestamp
  check <wine root>   exit 1 if wine.inf's mtime differs from the derived timestamp
  --self-test         run built-in self-tests
"""

import hashlib
import os
import shutil
import stat
import struct
import sys
import tempfile
from typing import Any, Dict, List, Optional, Sequence, Tuple, Union

ARCH_DIRS = ("x86_64-windows", "aarch64-windows", "i386-windows")
DATA_DIRS = ("nls", "winmd")
RT_MANIFEST = 24

# Raise SETUP by 1 when a change alters what a DLL writes to the registry or the disk from code
# (DllRegisterServer/DllInstall, regsvr.c tables, wineboot.c, setupapi's fake-DLL code) that
# existing setups need, with no change to wine.inf, PE module names, or hashed resources
# (example: engine/patches/0232, Paint.NET 5's pixel formats in windowscodecs/regsvr.c).
# Raising it makes every existing base and app environment run one full Wine prefix update
# at its next refresh/start.
# Do not raise it for a DLL code change that writes nothing at setup.
SETUP = 1

# The engines installed since 26 Oct 2026 (r79a to r99, the bases and setups made by them),
# so an update from them with the same setup runs none.
PINNED: Dict[str, int] = {
    # Engine as built (before engine/package-trim.txt removes modules).
    "2de5e29cdf93f6890b0c30dcf9ffd55b11029a61fe660b80089adb2d51afdfcd": 1793007405,
    # Engine as shipped (after engine/package-trim.txt removes modules).
    "779bcd28739d64e09a71108ffd4bed4194ce7c9831a092699866d94be6b5b304": 1793007405,
    # Train 146: same setup as 1793007405 except for the capital letters in one name ("VMMate HTML engine", patch 0195).
    # Engine as built.
    "f44b57a0a231f7056658cecbef8f2bcf7653fd569065d1273322b78740c84d79": 1793007405,
    # Engine as shipped (after engine/package-trim.txt removes modules).
    "86f18e1f363f48762ba4881b3a313e3bcded799dc0fc05b77e1a248003501aa3": 1793007405,
    # Train 147: the setup itself changes (wine.inf registers "vmmate_x64.dll"; vmmate_x64.dll and vmmmedia.dll are
    # new module names, and the second copy of xtajit.dll under an older name is gone), so the time is new and every
    # older setup runs one full update. One time for both forms.
    # Engine as built.
    "8f0a41eb78dabf7f843ff346e5b3f3371d7de96ffe611f8b919a2ba2626d36be": 1798070400,
    # Engine as shipped (after engine/package-trim.txt removes modules).
    "7fb23cc2bd69463c418d82620f4c13eca27499bee60cbdcfffb3290a0c7a5982": 1798070400,
}

ResId = Tuple[int, Union[int, str]]
ResItem = Tuple[ResId, ResId, ResId, bytes]


class PEError(Exception):
    """Raised when a PE file's resource directory cannot be parsed."""


def _read_regular_file(path: str) -> bytes:
    """Read a regular file without following symlinks on the final component."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError("not a regular file: {}".format(path))
        chunks: List[bytes] = []
        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def _inf_path(wine_root: str) -> str:
    """Return share/wine/wine.inf under wine_root, refusing symlinks on the way or at the file."""
    cur = wine_root
    for part in ("share", "wine"):
        cur = os.path.join(cur, part)
        st = os.lstat(cur)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise ValueError("not a real directory: {}".format(cur))
    p = os.path.join(cur, "wine.inf")
    st = os.lstat(p)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise ValueError("not a regular file: {}".format(p))
    return p


def _rva_to_offset(
    sections: Sequence[Tuple[int, int, int, int]],
    rva: int,
    size: int,
    file_len: int,
    path: str,
) -> int:
    """Map an RVA span [rva, rva + size) to a bounds-checked file offset."""
    for virt_size, virt_addr, raw_size, raw_ptr in sections:
        span = max(virt_size, raw_size)
        if span == 0:
            continue
        if virt_addr <= rva < virt_addr + span:
            delta = rva - virt_addr
            if delta + size > raw_size:
                raise PEError(
                    "{}: RVA 0x{:x}+0x{:x} exceeds section raw size 0x{:x}".format(
                        path, rva, size, raw_size
                    )
                )
            off = raw_ptr + delta
            if off + size > file_len:
                raise PEError(
                    "{}: file offset 0x{:x}+0x{:x} exceeds file size 0x{:x}".format(
                        path, off, size, file_len
                    )
                )
            return off
    raise PEError("{}: RVA 0x{:x} is not in any section".format(path, rva))


def _read_res_dir_entries(
    rsrc: bytes, dir_off: int, path: str
) -> List[Tuple[ResId, bool, int]]:
    """Parse one IMAGE_RESOURCE_DIRECTORY and its entries within rsrc."""
    rlen = len(rsrc)
    if dir_off + 16 > rlen:
        raise PEError(
            "{}: truncated resource directory header at 0x{:x}".format(path, dir_off)
        )
    _chars, _ts, _maj, _min, num_named, num_id = struct.unpack_from(
        "<IIHHHH", rsrc, dir_off
    )
    count = num_named + num_id
    entries_end = dir_off + 16 + count * 8
    if entries_end > rlen:
        raise PEError(
            "{}: truncated resource directory entries at 0x{:x}".format(path, dir_off)
        )
    out: List[Tuple[ResId, bool, int]] = []
    pos = dir_off + 16
    for _ in range(count):
        name_or_id, data_or_sub = struct.unpack_from("<II", rsrc, pos)
        pos += 8
        if name_or_id & 0x80000000:
            str_off = name_or_id & 0x7FFFFFFF
            if str_off + 2 > rlen:
                raise PEError(
                    "{}: truncated resource name length at 0x{:x}".format(path, str_off)
                )
            char_len = struct.unpack_from("<H", rsrc, str_off)[0]
            str_end = str_off + 2 + char_len * 2
            if str_end > rlen:
                raise PEError(
                    "{}: truncated resource name string at 0x{:x}".format(path, str_off)
                )
            try:
                name_str = rsrc[str_off + 2 : str_end].decode("utf-16-le")
            except UnicodeDecodeError as exc:
                raise PEError(
                    "{}: invalid UTF-16LE resource name at 0x{:x}: {}".format(
                        path, str_off, exc
                    )
                ) from exc
            res_id: ResId = (1, name_str)
        else:
            res_id = (0, name_or_id)
        is_sub = bool(data_or_sub & 0x80000000)
        target = data_or_sub & 0x7FFFFFFF
        out.append((res_id, is_sub, target))
    return out


def parse_pe_resources(data: bytes, path: str) -> Optional[List[ResItem]]:
    """Return sorted named-type and WINE_MANIFEST* resources of a PE32/PE32+ image.

    A file that is not a PE image returns None. A PE image whose resource directory cannot
    be parsed raises PEError naming the file.
    """
    n = len(data)
    if n < 0x40 or data[:2] != b"MZ":
        return None
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if e_lfanew + 24 > n or data[e_lfanew : e_lfanew + 4] != b"PE\x00\x00":
        return None

    coff_off = e_lfanew + 4
    _machine, num_sections, _ts, _sym, _nsym, opt_size, _chars = struct.unpack_from(
        "<HHIIIHH", data, coff_off
    )
    if opt_size == 0:
        return []
    opt_off = coff_off + 20
    if opt_size < 2 or opt_off + opt_size > n:
        raise PEError("{}: truncated PE optional header".format(path))

    magic = struct.unpack_from("<H", data, opt_off)[0]
    if magic == 0x010B:
        num_dd_off = 92
        dd_off = 96
    elif magic == 0x020B:
        num_dd_off = 108
        dd_off = 112
    else:
        raise PEError(
            "{}: unknown PE optional header magic 0x{:x}".format(path, magic)
        )

    if opt_size < dd_off:
        return []
    num_dd = struct.unpack_from("<I", data, opt_off + num_dd_off)[0]
    avail_dd = min(num_dd, (opt_size - dd_off) // 8)
    if avail_dd <= 2:
        return []

    rsrc_rva, rsrc_size = struct.unpack_from("<II", data, opt_off + dd_off + 16)
    if rsrc_rva == 0 or rsrc_size == 0:
        return []

    sec_off = opt_off + opt_size
    if sec_off + num_sections * 40 > n:
        raise PEError("{}: truncated PE section table".format(path))
    sections: List[Tuple[int, int, int, int]] = []
    for i in range(num_sections):
        s = sec_off + i * 40
        sections.append(struct.unpack_from("<IIII", data, s + 8))

    rsrc_file_off = _rva_to_offset(sections, rsrc_rva, rsrc_size, n, path)
    rsrc = data[rsrc_file_off : rsrc_file_off + rsrc_size]

    found: List[ResItem] = []
    for type_id, type_is_sub, type_off in _read_res_dir_entries(rsrc, 0, path):
        if not type_is_sub:
            raise PEError("{}: resource type entry is not a subdirectory".format(path))
        want_named = type_id[0] == 1
        want_manifest = type_id == (0, RT_MANIFEST)
        if not want_named and not want_manifest:
            if type_off + 16 > len(rsrc):
                raise PEError(
                    "{}: truncated resource subdirectory at 0x{:x}".format(
                        path, type_off
                    )
                )
            continue
        for name_id, name_is_sub, name_off in _read_res_dir_entries(
            rsrc, type_off, path
        ):
            if not name_is_sub:
                raise PEError(
                    "{}: resource name entry is not a subdirectory".format(path)
                )
            if want_manifest and not (
                name_id[0] == 1
                and isinstance(name_id[1], str)
                and name_id[1].startswith("WINE_MANIFEST")
            ):
                continue
            for lang_id, lang_is_sub, data_off in _read_res_dir_entries(
                rsrc, name_off, path
            ):
                if lang_is_sub:
                    raise PEError(
                        "{}: resource language entry is a subdirectory".format(path)
                    )
                if data_off + 16 > len(rsrc):
                    raise PEError(
                        "{}: truncated resource data entry at 0x{:x}".format(
                            path, data_off
                        )
                    )
                data_rva, data_size, _cp, _res = struct.unpack_from(
                    "<IIII", rsrc, data_off
                )
                payload_off = _rva_to_offset(sections, data_rva, data_size, n, path)
                payload = data[payload_off : payload_off + data_size]
                found.append((type_id, name_id, lang_id, payload))

    found.sort()
    return found


def _feed_bytes(h: Any, b: bytes) -> None:
    h.update(struct.pack("<Q", len(b)))
    h.update(b)


def _feed_str(h: Any, s: str) -> None:
    _feed_bytes(h, s.encode("utf-8"))


def _feed_res_id(h: Any, res_id: ResId) -> None:
    kind, val = res_id
    if kind == 0:
        assert isinstance(val, int)
        _feed_bytes(h, b"I" + struct.pack("<I", val))
    else:
        assert isinstance(val, str)
        _feed_bytes(h, b"S" + val.encode("utf-8"))


def key(wine_root: str, setup: Optional[int] = None) -> str:
    """Compute the sha256 key over SETUP, wine.inf, PE modules/setup resources, and share/wine/{nls,winmd}."""
    if setup is None:
        setup = SETUP
    inf = _inf_path(wine_root)
    h = hashlib.sha256()
    _feed_bytes(h, b"S" + struct.pack("<I", setup))
    _feed_bytes(h, _read_regular_file(inf))

    lib_wine = os.path.join(wine_root, "lib", "wine")
    for arch in ARCH_DIRS:
        arch_dir = os.path.join(lib_wine, arch)
        if not os.path.exists(arch_dir):
            continue
        ast = os.lstat(arch_dir)
        if stat.S_ISLNK(ast.st_mode) or not stat.S_ISDIR(ast.st_mode):
            continue
        for name in sorted(os.listdir(arch_dir)):
            full = os.path.join(arch_dir, name)
            st = os.lstat(full)
            if not stat.S_ISREG(st.st_mode):
                continue
            data = _read_regular_file(full)
            resources = parse_pe_resources(data, full)
            if resources is None:
                continue
            _feed_bytes(h, b"F")
            _feed_str(h, arch)
            _feed_str(h, name)
            h.update(struct.pack("<Q", len(resources)))
            for res_type, res_name, res_lang, payload in resources:
                _feed_res_id(h, res_type)
                _feed_res_id(h, res_name)
                _feed_res_id(h, res_lang)
                _feed_bytes(h, payload)

    share_wine = os.path.join(wine_root, "share", "wine")
    for subdir in DATA_DIRS:
        data_dir = os.path.join(share_wine, subdir)
        if not os.path.exists(data_dir):
            continue
        dst = os.lstat(data_dir)
        if stat.S_ISLNK(dst.st_mode) or not stat.S_ISDIR(dst.st_mode):
            continue
        for name in sorted(os.listdir(data_dir)):
            full = os.path.join(data_dir, name)
            st = os.lstat(full)
            if not stat.S_ISREG(st.st_mode):
                continue
            _feed_bytes(h, b"D")
            _feed_str(h, subdir)
            _feed_str(h, name)
            _feed_bytes(h, _read_regular_file(full))

    return h.hexdigest()


def time_for(key_hex: str) -> int:
    """Map a key to a pinned timestamp or one in 2017-07..2023-11."""
    return PINNED.get(key_hex) or (1500000000 + int(key_hex[:12], 16) % 200000000)


def set_inf_time(wine_root: str) -> Tuple[str, int]:
    """Set atime and mtime of share/wine/wine.inf to time_for(key(wine_root))."""
    inf = _inf_path(wine_root)
    k = key(wine_root)
    t = time_for(k)
    os.utime(inf, (t, t))
    return k, t


def check_inf_time(wine_root: str) -> Tuple[str, int, int]:
    """Return (key, expected_time, actual_mtime_seconds) for share/wine/wine.inf."""
    inf = _inf_path(wine_root)
    k = key(wine_root)
    want = time_for(k)
    got = os.lstat(inf).st_mtime_ns // 1_000_000_000
    return k, want, got


# --- self-test helpers ---


def _build_rsrc(
    rsrc_rva: int,
    items: Sequence[Tuple[Union[int, str], Union[int, str], int, bytes]],
) -> bytes:
    """Assemble a minimal 3-level PE .rsrc section for self-tests."""
    tree: Dict[
        Union[int, str], Dict[Union[int, str], Dict[int, bytes]]
    ] = {}
    for t, n, lang, payload in items:
        tree.setdefault(t, {}).setdefault(n, {})[lang] = payload

    def order_keys(keys: Sequence[Union[int, str]]) -> Tuple[List[Union[int, str]], int, int]:
        named: List[Union[int, str]] = sorted(k for k in keys if isinstance(k, str))
        ids: List[Union[int, str]] = sorted(k for k in keys if isinstance(k, int))
        return named + ids, len(named), len(ids)

    ordered_types, t_named, t_id = order_keys(list(tree.keys()))
    off = 16 + len(ordered_types) * 8

    l1_off: Dict[Union[int, str], int] = {}
    l1_meta: Dict[Union[int, str], Tuple[List[Union[int, str]], int, int]] = {}
    for t in ordered_types:
        ordered_names, n_named, n_id = order_keys(list(tree[t].keys()))
        l1_off[t] = off
        l1_meta[t] = (ordered_names, n_named, n_id)
        off += 16 + len(ordered_names) * 8

    l2_off: Dict[Tuple[Union[int, str], Union[int, str]], int] = {}
    l2_langs: Dict[Tuple[Union[int, str], Union[int, str]], List[int]] = {}
    for t in ordered_types:
        for n in l1_meta[t][0]:
            langs = sorted(tree[t][n].keys())
            l2_off[(t, n)] = off
            l2_langs[(t, n)] = langs
            off += 16 + len(langs) * 8

    de_off: Dict[Tuple[Union[int, str], Union[int, str], int], int] = {}
    for t in ordered_types:
        for n in l1_meta[t][0]:
            for lang in l2_langs[(t, n)]:
                de_off[(t, n, lang)] = off
                off += 16

    str_off: Dict[str, int] = {}
    for t in ordered_types:
        if isinstance(t, str) and t not in str_off:
            str_off[t] = off
            off += 2 + len(t.encode("utf-16-le"))
        for n in l1_meta[t][0]:
            if isinstance(n, str) and n not in str_off:
                str_off[n] = off
                off += 2 + len(n.encode("utf-16-le"))

    pay_off: Dict[Tuple[Union[int, str], Union[int, str], int], int] = {}
    for t in ordered_types:
        for n in l1_meta[t][0]:
            for lang in l2_langs[(t, n)]:
                pay_off[(t, n, lang)] = off
                off += len(tree[t][n][lang])

    buf = bytearray(off)
    struct.pack_into("<IIHHHH", buf, 0, 0, 0, 0, 0, t_named, t_id)
    for i, t in enumerate(ordered_types):
        nid = (0x80000000 | str_off[t]) if isinstance(t, str) else t
        struct.pack_into("<II", buf, 16 + i * 8, nid, 0x80000000 | l1_off[t])

    for t in ordered_types:
        ordered_names, n_named, n_id = l1_meta[t]
        base = l1_off[t]
        struct.pack_into("<IIHHHH", buf, base, 0, 0, 0, 0, n_named, n_id)
        for i, n in enumerate(ordered_names):
            nid = (0x80000000 | str_off[n]) if isinstance(n, str) else n
            struct.pack_into(
                "<II", buf, base + 16 + i * 8, nid, 0x80000000 | l2_off[(t, n)]
            )

    for t in ordered_types:
        for n in l1_meta[t][0]:
            langs = l2_langs[(t, n)]
            base = l2_off[(t, n)]
            struct.pack_into("<IIHHHH", buf, base, 0, 0, 0, 0, 0, len(langs))
            for i, lang in enumerate(langs):
                struct.pack_into(
                    "<II", buf, base + 16 + i * 8, lang, de_off[(t, n, lang)]
                )

    for (t, n, lang), pos in de_off.items():
        payload = tree[t][n][lang]
        struct.pack_into(
            "<IIII", buf, pos, rsrc_rva + pay_off[(t, n, lang)], len(payload), 0, 0
        )

    for s, pos in str_off.items():
        enc = s.encode("utf-16-le")
        struct.pack_into("<H", buf, pos, len(enc) // 2)
        buf[pos + 2 : pos + 2 + len(enc)] = enc

    for (t, n, lang), pos in pay_off.items():
        payload = tree[t][n][lang]
        buf[pos : pos + len(payload)] = payload

    return bytes(buf)


def _pad512(b: bytes) -> bytes:
    rem = len(b) % 0x200
    if rem == 0 and len(b) > 0:
        return b
    return b + b"\x00" * (0x200 - rem)


def _make_pe(
    pe64: bool,
    code: bytes,
    resources: Optional[
        Sequence[Tuple[Union[int, str], Union[int, str], int, bytes]]
    ] = None,
) -> bytes:
    """Build a small hand-made PE32 or PE32+ image for self-tests."""
    rsrc_rva = 0x2000
    rsrc_blob = _build_rsrc(rsrc_rva, resources) if resources else b""
    num_sections = 2 if rsrc_blob else 1

    if pe64:
        machine = 0xAA64
        magic = 0x020B
        num_dd_off = 108
        dd_off = 112
        opt_size = 112 + 16 * 8
    else:
        machine = 0x014C
        magic = 0x010B
        num_dd_off = 92
        dd_off = 96
        opt_size = 96 + 16 * 8

    hdr = bytearray(0x200)
    hdr[0:2] = b"MZ"
    struct.pack_into("<I", hdr, 0x3C, 0x40)
    hdr[0x40:0x44] = b"PE\x00\x00"
    struct.pack_into("<HHIIIHH", hdr, 0x44, machine, num_sections, 0, 0, 0, opt_size, 0)

    opt_start = 0x58
    struct.pack_into("<H", hdr, opt_start, magic)
    struct.pack_into("<I", hdr, opt_start + num_dd_off, 16)
    if rsrc_blob:
        struct.pack_into("<II", hdr, opt_start + dd_off + 16, rsrc_rva, len(rsrc_blob))

    code_padded = _pad512(code)
    sec_start = opt_start + opt_size
    hdr[sec_start : sec_start + 8] = b".text\x00\x00\x00"
    struct.pack_into(
        "<IIII", hdr, sec_start + 8, len(code), 0x1000, len(code_padded), 0x200
    )

    out = bytes(hdr) + code_padded
    if rsrc_blob:
        rsrc_padded = _pad512(rsrc_blob)
        s2 = sec_start + 40
        hdr[s2 : s2 + 8] = b".rsrc\x00\x00\x00"
        struct.pack_into(
            "<IIII",
            hdr,
            s2 + 8,
            len(rsrc_blob),
            rsrc_rva,
            len(rsrc_padded),
            0x200 + len(code_padded),
        )
        out = bytes(hdr) + code_padded + rsrc_padded
    return out


def _write(path: str, data: bytes) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as fh:
        fh.write(data)


def self_test() -> None:
    tmp = tempfile.mkdtemp(prefix="vmm-inf-time-")
    try:
        root = os.path.join(tmp, "wine")
        inf_path = os.path.join(root, "share", "wine", "wine.inf")
        a64_dll = os.path.join(root, "lib", "wine", "aarch64-windows", "mod64.dll")
        i386_dll = os.path.join(root, "lib", "wine", "i386-windows", "mod32.dll")
        non_pe = os.path.join(root, "lib", "wine", "i386-windows", "notes.a")
        nls_file = os.path.join(root, "share", "wine", "nls", "c_1252.nls")

        reg_payload = b"[HKLM\\Software\\Wine]\n\"A\"=\"1\"\n"
        man_payload = b"<assembly/>"
        tlb_payload = b"MSFT\x02\x00\x01\x00v1"
        _write(inf_path, b"[Version]\nSignature=\"$CHICAGO$\"\n")
        _write(nls_file, b"nls-v1")
        _write(
            a64_dll,
            _make_pe(
                True,
                b"\x90" * 32,
                [
                    ("WINE_REGISTRY", "REG", 0x0409, reg_payload),
                    ("TYPELIB", 1, 0x0409, tlb_payload),
                    (RT_MANIFEST, "WINE_MANIFEST_TEST", 0x0409, man_payload),
                    (RT_MANIFEST, 1, 0x0409, b"ignored-app-manifest"),
                ],
            ),
        )
        i386_pe = _make_pe(False, b"\xc3" * 16, None)
        _write(i386_dll, i386_pe)
        _write(non_pe, b"!<arch>\nnot a pe file\n")

        k1 = key(root)
        t1 = time_for(k1)
        assert 1500000000 <= t1 < 1700000000, t1

        # Another SETUP number -> other key and other time.
        assert key(root, setup=SETUP) == k1
        k_setup = key(root, setup=SETUP + 1)
        assert k_setup != k1, "another SETUP number must change the key"
        assert time_for(k_setup) != t1, "another SETUP number must change the time"

        # Removing a module changes the key; adding it back (as a module taken off the
        # trim list) gives the first key again.
        os.unlink(i386_dll)
        k_trimmed = key(root)
        assert k_trimmed != k1, "removing a module must change the key"
        _write(i386_dll, i386_pe)
        assert key(root) == k1, "adding a removed module back must restore the first key"

        # Stable across a copy with different file timestamps.
        copy_root = os.path.join(tmp, "wine-copy")
        shutil.copytree(root, copy_root)
        for dp, _, fns in os.walk(copy_root):
            for fn in fns:
                os.utime(os.path.join(dp, fn), (1600000123, 1600000123))
        assert key(copy_root) == k1, "key must not depend on file times"

        # Code bytes changed outside resources -> same key.
        _write(
            a64_dll,
            _make_pe(
                True,
                b"\xcc" * 48,
                [
                    ("WINE_REGISTRY", "REG", 0x0409, reg_payload),
                    ("TYPELIB", 1, 0x0409, tlb_payload),
                    (RT_MANIFEST, "WINE_MANIFEST_TEST", 0x0409, man_payload),
                    (RT_MANIFEST, 1, 0x0409, b"other-ignored-manifest"),
                ],
            ),
        )
        _write(i386_dll, _make_pe(False, b"\x90" * 64, None))
        assert key(root) == k1, "code-only change must keep the same key"

        # Registry resource changed -> other key.
        _write(
            a64_dll,
            _make_pe(
                True,
                b"\xcc" * 48,
                [
                    ("WINE_REGISTRY", "REG", 0x0409, b"[HKLM\\Software\\Wine]\n\"A\"=\"2\"\n"),
                    ("TYPELIB", 1, 0x0409, tlb_payload),
                    (RT_MANIFEST, "WINE_MANIFEST_TEST", 0x0409, man_payload),
                ],
            ),
        )
        k_reg = key(root)
        assert k_reg != k1, "registry resource change must change the key"

        # WINE_MANIFEST resource changed -> other key.
        _write(
            a64_dll,
            _make_pe(
                True,
                b"\xcc" * 48,
                [
                    ("WINE_REGISTRY", "REG", 0x0409, b"[HKLM\\Software\\Wine]\n\"A\"=\"2\"\n"),
                    ("TYPELIB", 1, 0x0409, tlb_payload),
                    (RT_MANIFEST, "WINE_MANIFEST_TEST", 0x0409, b"<assembly v='2'/>"),
                ],
            ),
        )
        k_man = key(root)
        assert k_man != k_reg, "WINE_MANIFEST change must change the key"

        # TYPELIB resource changed -> other key.
        _write(
            a64_dll,
            _make_pe(
                True,
                b"\xcc" * 48,
                [
                    ("WINE_REGISTRY", "REG", 0x0409, b"[HKLM\\Software\\Wine]\n\"A\"=\"2\"\n"),
                    ("TYPELIB", 1, 0x0409, b"MSFT\x02\x00\x01\x00v2"),
                    (RT_MANIFEST, "WINE_MANIFEST_TEST", 0x0409, b"<assembly v='2'/>"),
                ],
            ),
        )
        k_tlb = key(root)
        assert k_tlb != k_man, "TYPELIB resource change must change the key"

        # nls file changed -> other key.
        _write(nls_file, b"nls-v2")
        k_nls = key(root)
        assert k_nls != k_tlb, "nls file change must change the key"

        # Non-PE file added -> same key.
        _write(
            os.path.join(root, "lib", "wine", "aarch64-windows", "libextra.a"),
            b"!<arch>\nextra import lib\n",
        )
        assert key(root) == k_nls, "adding a non-PE file must keep the same key"

        # wine.inf changed -> other key.
        _write(inf_path, b"[Version]\nSignature=\"$CHICAGO$\"\n; changed\n")
        k_inf = key(root)
        assert k_inf != k_nls, "wine.inf change must change the key"

        # Module added -> other key.
        _write(
            os.path.join(root, "lib", "wine", "i386-windows", "added.dll"),
            _make_pe(False, b"\xc3", None),
        )
        k_add = key(root)
        assert k_add != k_inf, "adding a module must change the key"

        # set then check passes with an integer time.
        os.utime(inf_path, (1700000001, 1700000001))
        _, want, got = check_inf_time(root)
        assert got != want
        sk, st_time = set_inf_time(root)
        assert sk == k_add and st_time == want
        st_inf = os.lstat(inf_path)
        assert st_inf.st_mtime_ns == want * 1_000_000_000, st_inf.st_mtime_ns
        ck, cwant, cgot = check_inf_time(root)
        assert ck == k_add and cwant == cgot == want

        # PINNED overrides the derived time for a pinned key.
        saved_pinned = PINNED.copy()
        try:
            pinned_time = 1793007499
            PINNED[k_add] = pinned_time
            assert time_for(k_add) == pinned_time
            pk, pt = set_inf_time(root)
            assert pk == k_add and pt == pinned_time
            ck, cwant, cgot = check_inf_time(root)
            assert ck == k_add and cwant == cgot == pinned_time
        finally:
            PINNED.clear()
            PINNED.update(saved_pinned)

        # Symlink wine.inf is refused.
        sym_root = os.path.join(tmp, "wine-sym")
        sym_target = os.path.join(tmp, "real-wine.inf")
        _write(sym_target, b"[Version]\n")
        os.makedirs(os.path.join(sym_root, "share", "wine"), exist_ok=True)
        os.symlink(sym_target, os.path.join(sym_root, "share", "wine", "wine.inf"))
        try:
            set_inf_time(sym_root)
            raise AssertionError("symlink wine.inf must be refused")
        except ValueError:
            pass

        # Truncated resource directory -> PEError naming the file.
        bad_root = os.path.join(tmp, "wine-bad")
        _write(os.path.join(bad_root, "share", "wine", "wine.inf"), b"[Version]\n")
        good_pe = _make_pe(
            True,
            b"\x90" * 16,
            [("WINE_REGISTRY", "REG", 0x0409, reg_payload)],
        )
        bad_dll = os.path.join(bad_root, "lib", "wine", "aarch64-windows", "broken.dll")
        _write(bad_dll, good_pe[: 0x400 + 8])
        try:
            key(bad_root)
            raise AssertionError("truncated resource section must raise PEError")
        except PEError as exc:
            assert "broken.dll" in str(exc), str(exc)

        # Truncated resource directory size in DataDirectory[2] -> PEError naming the file.
        trunc_dir = bytearray(good_pe)
        struct.pack_into("<I", trunc_dir, 0x58 + 112 + 20, 8)
        _write(bad_dll, bytes(trunc_dir))
        try:
            key(bad_root)
            raise AssertionError("truncated resource directory header must raise PEError")
        except PEError as exc:
            assert "broken.dll" in str(exc), str(exc)

        print("inf-time self-test: OK")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main(argv: Sequence[str]) -> int:
    if len(argv) == 2 and argv[1] == "--self-test":
        self_test()
        return 0
    if len(argv) != 3 or argv[1] not in ("key", "set", "check"):
        print(
            "usage: inf-time.py (key|set|check) <wine root> | --self-test",
            file=sys.stderr,
        )
        return 1
    cmd, wine_root = argv[1], argv[2]
    try:
        if cmd == "key":
            k = key(wine_root)
            print("{} {}".format(k, time_for(k)))
        elif cmd == "set":
            k, t = set_inf_time(wine_root)
            print("{} {}".format(k, t))
        else:
            k, want, got = check_inf_time(wine_root)
            if got != want:
                print(
                    "inf-time: {}/share/wine/wine.inf mtime is {}, expected {} (key {})".format(
                        wine_root, got, want, k
                    ),
                    file=sys.stderr,
                )
                return 1
            print("{} {}".format(k, want))
    except (PEError, OSError, ValueError) as exc:
        print("inf-time: {}".format(exc), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
