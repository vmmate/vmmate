#!/usr/bin/env python3
"""dmg-layout.py: Write a Finder .DS_Store for a mounted VMMate DMG without scripting Finder.

Our own Python 3 stdlib implementation, based on publicly described formats:
  - Mark Mentovai's .DS_Store format specification (Mozilla Wiki)
  - Mac::Finder::DSStore / Mac::Finder::DSStore::Format (Wim Lewis, MIT)
  - ds_store (Alastair Houghton / dmgbuild, MIT)
  - mac_alias (Alastair Houghton / dmgbuild, MIT)

Writes a Bud1 buddy-allocated B-tree .DS_Store at <mountpoint>/.DS_Store containing:
  - '.' / 'bwsp': 640x400 content window (640x428 frame with 28 pt macOS title bar),
                  toolbar, sidebar, status bar, path bar, and tab bar hidden
  - '.' / 'icvp': icon view, 128 pt icons, 13 pt labels on bottom, arrangeBy 'none' (no grid),
                  backgroundType 2 with a v2 Alias record for .background/background.tiff
                  built from the mounted volume's real name, creation dates, and CNIDs
  - '.' / 'vSrn': long 1
  - '.' / 'vstl': type 'icnv' (icon view)
  - 'vmmate.app' / 'Iloc': (170, 190)
  - 'Applications' / 'Iloc': (470, 190)
"""

import argparse
import ctypes
import ctypes.util
import os
import plistlib
import shutil
import stat
import struct
import sys
import tempfile
from typing import Any, Dict, List, Optional, Sequence, Tuple

# ---------------------------------------------------------------------------
# Layout constants (640 x 400 pt content area)
# ---------------------------------------------------------------------------

CONTENT_WIDTH = 640
CONTENT_HEIGHT = 400
TITLEBAR_HEIGHT = 28  # macOS 11+ standard titled window without toolbar
WINDOW_ORIGIN_X = 200
WINDOW_ORIGIN_Y = 300
ICON_SIZE = 128.0
TEXT_SIZE = 13.0
APP_POS = (170, 190)
APPLICATIONS_POS = (470, 190)

# Fallback RGB matching the #F5F5F7 background art surface
BG_COLOR_RGB = (0xF5 / 255.0, 0xF5 / 255.0, 0xF7 / 255.0)

# ---------------------------------------------------------------------------
# macOS getattrlist(2) helpers (stdlib ctypes only)
# ---------------------------------------------------------------------------

_ATTR_BIT_MAP_COUNT = 5
_ATTR_CMN_CRTIME = 0x00000200
_ATTR_CMN_FNDRINFO = 0x00004000
_ATTR_CMN_FILEID = 0x02000000
_ATTR_CMN_PARENTID = 0x04000000
_ATTR_VOL_SIGNATURE = 0x00000002
_ATTR_VOL_NAME = 0x00002000
_ATTR_VOL_INFO = 0x80000000
_FSOPT_NOFOLLOW = 0x00000001

# Seconds between Mac HFS epoch (1904-01-01 00:00:00 UTC) and Unix epoch (1970-01-01 00:00:00 UTC)
MAC_EPOCH_OFFSET = 2082844800

# Alias v2 TLV tag IDs (per mac_alias / Apple Alias Manager)
TAG_CARBON_FOLDER_NAME = 0
TAG_CNID_PATH = 1
TAG_CARBON_PATH = 2
TAG_UNICODE_FILENAME = 14
TAG_UNICODE_VOLUME_NAME = 15
TAG_POSIX_PATH = 18
TAG_POSIX_PATH_TO_MOUNTPOINT = 19
TAG_END = -1

VOLUME_OTHER_EJECTABLE = 5
DEFAULT_VOL_ATTRS = 0x00000D02

# DS_Store Buddy / B-tree constants
BUDDY_HEADER_SIZE = 32  # Occupies buddy offsets [0, 32) -> file bytes [4, 36)
BUDDY_MIN_WIDTH = 5     # 2^5 = 32 bytes
BUDDY_MAX_WIDTH = 31    # Universe is [0, 2^31)
DSDB_PAGE_SIZE = 4096


class _AttrList(ctypes.Structure):
    _fields_ = [
        ("bitmapcount", ctypes.c_uint16),
        ("reserved", ctypes.c_uint16),
        ("commonattr", ctypes.c_uint32),
        ("volattr", ctypes.c_uint32),
        ("dirattr", ctypes.c_uint32),
        ("fileattr", ctypes.c_uint32),
        ("forkattr", ctypes.c_uint32),
    ]


_LIBC: Any = None


def _get_libc() -> Any:
    global _LIBC
    if _LIBC is None:
        lib_name = ctypes.util.find_library("c")
        if not lib_name:
            raise RuntimeError("could not locate libc for getattrlist(2)")
        libc = ctypes.CDLL(lib_name, use_errno=True)
        libc.getattrlist.argtypes = [
            ctypes.c_char_p,
            ctypes.POINTER(_AttrList),
            ctypes.c_void_p,
            ctypes.c_size_t,
            ctypes.c_ulong,
        ]
        libc.getattrlist.restype = ctypes.c_int
        _LIBC = libc
    return _LIBC


def _getattrlist_volume(mountpoint: str) -> Dict[str, Any]:
    """Query volume name, signature, and creation time for a mounted volume via getattrlist(2)."""
    libc = _get_libc()
    al = _AttrList(
        _ATTR_BIT_MAP_COUNT,
        0,
        _ATTR_CMN_CRTIME,
        _ATTR_VOL_INFO | _ATTR_VOL_SIGNATURE | _ATTR_VOL_NAME,
        0,
        0,
        0,
    )
    buf = ctypes.create_string_buffer(2048)
    rc = libc.getattrlist(
        os.fsencode(mountpoint), ctypes.byref(al), buf, len(buf), _FSOPT_NOFOLLOW
    )
    if rc != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err), mountpoint)
    raw = buf.raw
    # Layout (4-byte packed on Darwin):
    #   0..4:   u32 total length
    #   4..20:  timespec crtime (i64 tv_sec, i64 tv_nsec)
    #   20..24: u32 vol_signature
    #   24..32: attrreference_t vol_name (i32 offset from byte 24, u32 length)
    total_len, tv_sec, _tv_nsec, vol_sig, name_off, name_len = struct.unpack_from(
        "=IqqIiI", raw, 0
    )
    if total_len < 32 or total_len > len(raw):
        raise ValueError(f"unexpected getattrlist volume buffer length: {total_len}")
    name_start = 24 + name_off
    name_end = name_start + name_len
    if name_start < 32 or name_end > total_len:
        raise ValueError(f"invalid getattrlist volume name slice: {name_start}..{name_end}")
    vol_name = raw[name_start:name_end].rstrip(b"\x00").decode("utf-8")
    if not vol_name:
        raise ValueError(f"empty volume name returned by getattrlist for {mountpoint!r}")
    return {
        "name": vol_name,
        "crtime": int(tv_sec),
        "signature": int(vol_sig) & 0xFFFF,
    }


def _getattrlist_item(path: str) -> Dict[str, Any]:
    """Query CNID, parent CNID, creation time, and FinderInfo for a file or directory."""
    libc = _get_libc()
    al = _AttrList(
        _ATTR_BIT_MAP_COUNT,
        0,
        _ATTR_CMN_CRTIME | _ATTR_CMN_FNDRINFO | _ATTR_CMN_FILEID | _ATTR_CMN_PARENTID,
        0,
        0,
        0,
        0,
    )
    buf = ctypes.create_string_buffer(256)
    rc = libc.getattrlist(
        os.fsencode(path), ctypes.byref(al), buf, len(buf), _FSOPT_NOFOLLOW
    )
    if rc != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err), path)
    raw = buf.raw
    # Layout (4-byte packed on Darwin, in ascending ATTR_CMN_* bit order):
    #   0..4:   u32 total length
    #   4..20:  timespec crtime (i64 tv_sec, i64 tv_nsec)
    #   20..52: 32-byte FinderInfo (type[0:4], creator[4:8], ...)
    #   52..60: u64 fileid (ATTR_CMN_FILEID)
    #   60..68: u64 parentid (ATTR_CMN_PARENTID)
    total_len, tv_sec, _tv_nsec, fndr, file_id, parent_id = struct.unpack_from(
        "=Iqq32sQQ", raw, 0
    )
    if total_len < 68:
        raise ValueError(f"unexpected getattrlist item buffer length: {total_len}")
    return {
        "cnid": int(file_id) & 0xFFFFFFFF,
        "parent_cnid": int(parent_id) & 0xFFFFFFFF,
        "file_id": int(file_id),
        "parent_id": int(parent_id),
        "crtime": int(tv_sec),
        "type_code": fndr[0:4],
        "creator_code": fndr[4:8],
    }


# ---------------------------------------------------------------------------
# macOS Alias Record v2 writer (per mac_alias / Apple Alias Manager)
# ---------------------------------------------------------------------------


def _unix_to_mac_seconds(unix_sec: int) -> int:
    val = int(unix_sec) + MAC_EPOCH_OFFSET
    if val < 0:
        return 0
    if val > 0xFFFFFFFF:
        return 0xFFFFFFFF
    return val


def _pack_pascal_macroman(text: str, max_len: int) -> bytes:
    encoded = text.encode("mac_roman", errors="replace")[:max_len]
    return bytes([len(encoded)]) + encoded + (b"\x00" * (max_len - len(encoded)))


def build_alias_v2(
    *,
    vol_name: str,
    vol_crtime_unix: int,
    vol_signature: int,
    rel_parts: Sequence[str],
    parent_cnid: int,
    target_cnid: int,
    target_crtime_unix: int,
    cnid_path: Sequence[int],
    type_code: bytes = b"\x00\x00\x00\x00",
    creator_code: bytes = b"\x00\x00\x00\x00",
    mountpoint_hint: Optional[str] = None,
    disk_type: int = VOLUME_OTHER_EJECTABLE,
    vol_attrs: int = DEFAULT_VOL_ATTRS,
    vol_fsid: int = 0,
) -> bytes:
    """Build a binary macOS Alias record (version 2) for a file on a mounted volume."""
    if not vol_name:
        raise ValueError("vol_name must be non-empty")
    if not rel_parts or any(not p or "/" in p or p in (".", "..") for p in rel_parts):
        raise ValueError(f"invalid relative path components: {rel_parts!r}")
    if len(type_code) != 4 or len(creator_code) != 4:
        raise ValueError("type_code and creator_code must be 4 bytes each")

    target_name = rel_parts[-1]
    parent_name = rel_parts[-2] if len(rel_parts) >= 2 else vol_name
    rel_posix = "/" + "/".join(rel_parts)
    carbon_path = vol_name + ":" + ":".join(rel_parts)
    if mountpoint_hint is None:
        mountpoint_hint = "/Volumes/" + vol_name

    tlv_chunks: List[bytes] = []

    def add_tag(tag_id: int, payload: bytes) -> None:
        if len(payload) > 0xFFFF:
            raise ValueError(f"alias tag {tag_id} payload too large: {len(payload)}")
        pad = b"\x00" if (len(payload) & 1) else b""
        tlv_chunks.append(struct.pack(">hH", tag_id, len(payload)) + payload + pad)

    add_tag(TAG_CARBON_FOLDER_NAME, parent_name.encode("mac_roman", errors="replace"))
    if cnid_path:
        add_tag(TAG_CNID_PATH, b"".join(struct.pack(">I", c & 0xFFFFFFFF) for c in cnid_path))
    add_tag(TAG_CARBON_PATH, carbon_path.encode("mac_roman", errors="replace"))

    target_u16 = target_name.encode("utf-16-be")
    add_tag(TAG_UNICODE_FILENAME, struct.pack(">H", len(target_u16) // 2) + target_u16)

    vol_u16 = vol_name.encode("utf-16-be")
    add_tag(TAG_UNICODE_VOLUME_NAME, struct.pack(">H", len(vol_u16) // 2) + vol_u16)

    add_tag(TAG_POSIX_PATH, rel_posix.encode("utf-8"))
    add_tag(TAG_POSIX_PATH_TO_MOUNTPOINT, mountpoint_hint.encode("utf-8"))
    add_tag(TAG_END, b"")

    tlv_bytes = b"".join(tlv_chunks)
    total_size = 150 + len(tlv_bytes)
    if total_size > 0xFFFF:
        raise ValueError(f"alias record exceeds 65535 bytes: {total_size}")

    fs_type = struct.pack(">H", vol_signature & 0xFFFF) if vol_signature else b"H+"
    header = (
        struct.pack(">4sHHH", b"\x00\x00\x00\x00", total_size, 2, 0)
        + _pack_pascal_macroman(vol_name, 27)
        + struct.pack(
            ">I2sHI",
            _unix_to_mac_seconds(vol_crtime_unix),
            fs_type,
            disk_type & 0xFFFF,
            parent_cnid & 0xFFFFFFFF,
        )
        + _pack_pascal_macroman(target_name, 63)
        + struct.pack(
            ">II4s4shhIH10s",
            target_cnid & 0xFFFFFFFF,
            _unix_to_mac_seconds(target_crtime_unix),
            type_code,
            creator_code,
            -1,  # nlvl_from
            -1,  # nlvl_to
            vol_attrs & 0xFFFFFFFF,
            vol_fsid & 0xFFFF,
            b"\x00" * 10,
        )
    )
    assert len(header) == 150
    return header + tlv_bytes


def alias_for_mounted_file(
    mountpoint: str, rel_path: str, expected_volname: Optional[str] = None
) -> Tuple[bytes, Dict[str, Any]]:
    """Build an Alias v2 record from a real file inside a mounted volume."""
    mnt_st = os.lstat(mountpoint)
    if not stat.S_ISDIR(mnt_st.st_mode):
        raise ValueError(f"mountpoint is not a real directory: {mountpoint}")

    rel_parts = [p for p in rel_path.strip("/").split("/") if p]
    if not rel_parts or any(p in (".", "..") for p in rel_parts):
        raise ValueError(f"unsafe relative background path: {rel_path!r}")

    # Walk each component with lstat to reject symlinks and verify same filesystem.
    cur = mountpoint
    ancestor_cnids: List[int] = []
    for idx, part in enumerate(rel_parts):
        cur = os.path.join(cur, part)
        st = os.lstat(cur)
        if stat.S_ISLNK(st.st_mode):
            raise ValueError(f"refusing symlink in background path: {cur}")
        if st.st_dev != mnt_st.st_dev:
            raise ValueError(f"background path crosses filesystem boundary: {cur}")
        if idx < len(rel_parts) - 1:
            if not stat.S_ISDIR(st.st_mode):
                raise ValueError(f"background parent is not a directory: {cur}")
            ancestor_cnids.append(_getattrlist_item(cur)["cnid"])
        else:
            if not stat.S_ISREG(st.st_mode):
                raise ValueError(f"background file is not a regular file: {cur}")

    vol_info = _getattrlist_volume(mountpoint)
    if expected_volname is not None and vol_info["name"] != expected_volname:
        raise ValueError(
            f"mounted volume name is {vol_info['name']!r}, expected {expected_volname!r}"
        )

    target_info = _getattrlist_item(cur)
    # TAG_CNID_PATH holds parent directories from immediate parent up toward root (excluding root).
    cnid_path = list(reversed(ancestor_cnids))
    parent_cnid = ancestor_cnids[-1] if ancestor_cnids else target_info["parent_cnid"]

    alias_bytes = build_alias_v2(
        vol_name=vol_info["name"],
        vol_crtime_unix=vol_info["crtime"],
        vol_signature=vol_info["signature"],
        rel_parts=rel_parts,
        parent_cnid=parent_cnid,
        target_cnid=target_info["cnid"],
        target_crtime_unix=target_info["crtime"],
        cnid_path=cnid_path,
        type_code=target_info["type_code"],
        creator_code=target_info["creator_code"],
        mountpoint_hint="/Volumes/" + vol_info["name"],
    )
    meta = {
        "vol_name": vol_info["name"],
        "vol_crtime": vol_info["crtime"],
        "vol_signature": vol_info["signature"],
        "parent_cnid": parent_cnid,
        "target_cnid": target_info["cnid"],
        "target_crtime": target_info["crtime"],
        "cnid_path": cnid_path,
        "rel_parts": rel_parts,
    }
    return alias_bytes, meta


# ---------------------------------------------------------------------------
# .DS_Store Buddy Allocator & B-Tree Writer
# ---------------------------------------------------------------------------


def _record_sort_key(filename: str, code: bytes) -> Tuple[str, bytes]:
    """Finder B-tree order: case-insensitive filename (UTF-16 lower), then 4-byte ASCII code."""
    return (filename.lower(), code)


def _encode_record(filename: str, code: bytes, dtype: bytes, value: Any) -> bytes:
    if len(code) != 4 or len(dtype) != 4:
        raise ValueError(f"code ({code!r}) and dtype ({dtype!r}) must be 4 bytes")
    name_u16 = filename.encode("utf-16-be")
    header = struct.pack(">I", len(name_u16) // 2) + name_u16 + code + dtype

    if dtype == b"long":
        body = struct.pack(">I", int(value) & 0xFFFFFFFF)
    elif dtype == b"shor":
        body = struct.pack(">I", int(value) & 0xFFFF)
    elif dtype == b"bool":
        body = struct.pack(">B", 1 if value else 0)
    elif dtype == b"type":
        if not isinstance(value, (bytes, bytearray)) or len(value) != 4:
            raise ValueError(f"type record expects 4 bytes, got {value!r}")
        body = bytes(value)
    elif dtype == b"blob":
        if not isinstance(value, (bytes, bytearray)):
            raise ValueError(f"blob record expects bytes, got {type(value).__name__}")
        body = struct.pack(">I", len(value)) + bytes(value)
    elif dtype == b"ustr":
        if not isinstance(value, str):
            raise ValueError(f"ustr record expects str, got {type(value).__name__}")
        u16 = value.encode("utf-16-be")
        body = struct.pack(">I", len(u16) // 2) + u16
    elif dtype in (b"comp", b"dutc"):
        body = struct.pack(">Q", int(value) & 0xFFFFFFFFFFFFFFFF)
    else:
        raise ValueError(f"unsupported DS_Store record type: {dtype!r}")

    return header + body


def _width_for_size(size: int) -> int:
    width = BUDDY_MIN_WIDTH
    while (1 << width) < size:
        width += 1
        if width >= BUDDY_MAX_WIDTH:
            raise ValueError(f"block size too large for buddy allocator: {size}")
    return width


class _BuddyAllocator:
    """Minimal Bud1 buddy allocator over [0, 2^31) with [0, 32) reserved for the Bud1 header."""

    def __init__(self) -> None:
        # [0, 32) is occupied by the Bud1 header (file bytes 4..36).
        # The complement in [0, 2^31) is the exact disjoint union of [2^k, 2^(k+1)) for k=5..30.
        self.freelist: List[List[int]] = [[] for _ in range(32)]
        for k in range(BUDDY_MIN_WIDTH, BUDDY_MAX_WIDTH):
            self.freelist[k].append(1 << k)
        # Block 0 is reserved for the root bookkeeping block (allocated at serialize time).
        self.blocks: List[Optional[Tuple[int, int, bytes]]] = [None]
        self.toc: Dict[str, int] = {}

    def _alloc_raw(self, width: int) -> int:
        if width < BUDDY_MIN_WIDTH or width >= BUDDY_MAX_WIDTH:
            raise ValueError(f"invalid buddy width: {width}")
        k = width
        while k < BUDDY_MAX_WIDTH and not self.freelist[k]:
            k += 1
        if k >= BUDDY_MAX_WIDTH:
            raise MemoryError(f"buddy allocator out of space for width {width}")
        offset = self.freelist[k].pop(0)
        while k > width:
            k -= 1
            buddy = offset + (1 << k)
            self.freelist[k].append(buddy)
            self.freelist[k].sort()
        return offset

    def add_block(self, data: bytes, min_size: Optional[int] = None) -> int:
        size = max(len(data), min_size or 0, 1 << BUDDY_MIN_WIDTH)
        width = _width_for_size(size)
        offset = self._alloc_raw(width)
        block_size = 1 << width
        padded = data + b"\x00" * (block_size - len(data))
        block_num = len(self.blocks)
        self.blocks.append((offset, width, padded))
        return block_num

    def serialize(self) -> bytes:
        # Compute root bookkeeping block size. Because allocating block 0 removes/splits free
        # list entries, we reserve block 0's space first based on a conservative upper bound
        # (actual root block is ~1260 bytes for <=256 blocks, always fits in 2048 bytes).
        num_blocks = len(self.blocks)
        table_entries = max(256, ((num_blocks + 255) // 256) * 256)
        toc_items = sorted(self.toc.items())
        toc_size = 4 + sum(1 + len(name.encode("ascii")) + 4 for name, _ in toc_items)
        # Worst-case free-list entries after one split: current count + 32
        est_free_entries = sum(len(fl) for fl in self.freelist) + 32
        est_root_size = 8 + table_entries * 4 + toc_size + 32 * 4 + est_free_entries * 4
        root_width = _width_for_size(est_root_size)
        root_offset = self._alloc_raw(root_width)
        root_block_size = 1 << root_width

        # Temporarily place block 0 entry so the offset table includes it.
        self.blocks[0] = (root_offset, root_width, b"")

        # Assemble exact root bookkeeping payload.
        out = bytearray()
        out += struct.pack(">II", num_blocks, 0)
        for i in range(table_entries):
            if i < num_blocks:
                blk = self.blocks[i]
                assert blk is not None
                off, w, _ = blk
                out += struct.pack(">I", (off & ~0x1F) | (w & 0x1F))
            else:
                out += struct.pack(">I", 0)
        out += struct.pack(">I", len(toc_items))
        for name, bnum in toc_items:
            nb = name.encode("ascii")
            out += struct.pack(">B", len(nb)) + nb + struct.pack(">I", bnum)
        for fl in self.freelist:
            fl_sorted = sorted(fl)
            out += struct.pack(">I", len(fl_sorted))
            for off in fl_sorted:
                out += struct.pack(">I", off)

        root_bytes = bytes(out)
        if len(root_bytes) > root_block_size:
            raise ValueError(
                f"root bookkeeping block ({len(root_bytes)} B) exceeded allocation ({root_block_size} B)"
            )
        root_padded = root_bytes + b"\x00" * (root_block_size - len(root_bytes))
        self.blocks[0] = (root_offset, root_width, root_padded)

        # Determine final file length = 4 + max end across all allocated blocks and Bud1 header.
        max_end = BUDDY_HEADER_SIZE
        for blk in self.blocks:
            assert blk is not None
            off, w, _ = blk
            max_end = max(max_end, off + (1 << w))

        image = bytearray(4 + max_end)
        # 4-byte alignment prefix (1) + 32-byte Bud1 header
        struct.pack_into(
            ">I4sIII16s",
            image,
            0,
            1,
            b"Bud1",
            root_offset,
            len(root_bytes),
            root_offset,
            b"\x00" * 16,
        )
        for blk in self.blocks:
            assert blk is not None
            off, w, payload = blk
            file_off = 4 + off
            image[file_off : file_off + (1 << w)] = payload
        return bytes(image)


def build_ds_store(
    records: Sequence[Tuple[str, bytes, bytes, Any]], page_size: int = DSDB_PAGE_SIZE
) -> bytes:
    """Serialize a list of (filename, code, dtype, value) records into a .DS_Store binary."""
    if page_size < 64 or (page_size & (page_size - 1)) != 0:
        raise ValueError(f"page_size must be a power of two >= 64, got {page_size}")

    # Sort strictly by (filename.lower(), code) and reject duplicate keys.
    sorted_recs = sorted(records, key=lambda r: _record_sort_key(r[0], r[1]))
    seen_keys = set()
    encoded: List[bytes] = []
    for filename, code, dtype, value in sorted_recs:
        key = _record_sort_key(filename, code)
        if key in seen_keys:
            raise ValueError(f"duplicate DS_Store key: ({filename!r}, {code!r})")
        seen_keys.add(key)
        raw = _encode_record(filename, code, dtype, value)
        # 8-byte node header + 4-byte child pointer overhead when promoted into an internal node.
        if 12 + len(raw) > page_size:
            raise ValueError(
                f"single record ({filename!r}, {code!r}) of {len(raw)} bytes exceeds page_size {page_size} - 12"
            )
        encoded.append(raw)

    alloc = _BuddyAllocator()
    # Reserve block 1 for the DSDB superblock (20 bytes -> 32-byte buddy block).
    dsdb_block_num = alloc.add_block(b"\x00" * 20, min_size=32)
    alloc.toc["DSDB"] = dsdb_block_num

    # Pack records into one leaf if they fit, otherwise build a balanced multi-level B-tree.
    total_node_count = 0
    if 8 + sum(len(r) for r in encoded) <= page_size:
        leaf = struct.pack(">II", 0, len(encoded)) + b"".join(encoded)
        root_node_block = alloc.add_block(leaf, min_size=page_size)
        levels = 0
        total_node_count = 1
    else:
        # Build leaf pages with separator records promoted to parent internal nodes.
        # Each chunk fits in page_size; between adjacent leaves, one record is promoted.
        leaves: List[int] = []
        separators: List[bytes] = []
        cur_recs: List[bytes] = []
        cur_size = 8
        idx = 0
        while idx < len(encoded):
            rec = encoded[idx]
            if cur_recs and cur_size + len(rec) > page_size:
                if idx + 1 < len(encoded):
                    leaf_bytes = struct.pack(">II", 0, len(cur_recs)) + b"".join(cur_recs)
                    leaves.append(alloc.add_block(leaf_bytes, min_size=page_size))
                    total_node_count += 1
                    separators.append(rec)
                    cur_recs = []
                    cur_size = 8
                    idx += 1
                elif len(cur_recs) >= 2:
                    sep = cur_recs.pop()
                    leaf_bytes = struct.pack(">II", 0, len(cur_recs)) + b"".join(cur_recs)
                    leaves.append(alloc.add_block(leaf_bytes, min_size=page_size))
                    total_node_count += 1
                    separators.append(sep)
                    cur_recs = [rec]
                    cur_size = 8 + len(rec)
                    idx += 1
                else:
                    leaf_bytes = struct.pack(">II", 0, len(cur_recs)) + b"".join(cur_recs)
                    leaves.append(alloc.add_block(leaf_bytes, min_size=page_size))
                    total_node_count += 1
                    separators.append(rec)
                    empty_leaf = struct.pack(">II", 0, 0)
                    leaves.append(alloc.add_block(empty_leaf, min_size=page_size))
                    total_node_count += 1
                    cur_recs = []
                    cur_size = 8
                    idx += 1
            else:
                cur_recs.append(rec)
                cur_size += len(rec)
                idx += 1
        if cur_recs:
            leaf_bytes = struct.pack(">II", 0, len(cur_recs)) + b"".join(cur_recs)
            leaves.append(alloc.add_block(leaf_bytes, min_size=page_size))
            total_node_count += 1

        # Build internal levels bottom-up until a single root node remains.
        levels = 0
        child_blocks = leaves
        cur_seps = separators
        while len(child_blocks) > 1:
            levels += 1
            assert len(cur_seps) == len(child_blocks) - 1
            next_children: List[int] = []
            next_seps: List[bytes] = []
            cur_entries: List[Tuple[int, bytes]] = []  # (left_child_block, sep_bytes)
            cur_node_size = 8
            pos = 0
            while pos < len(cur_seps):
                sep = cur_seps[pos]
                entry_len = 4 + len(sep)
                if cur_entries and cur_node_size + entry_len > page_size:
                    if pos + 1 < len(cur_seps):
                        # Emit current internal node with rightmost child = child_blocks[pos],
                        # promote sep to next level, continue with remaining separators.
                        node_buf = b"".join(struct.pack(">I", c) + s for c, s in cur_entries)
                        node_bytes = struct.pack(">II", child_blocks[pos], len(cur_entries)) + node_buf
                        next_children.append(alloc.add_block(node_bytes, min_size=page_size))
                        total_node_count += 1
                        next_seps.append(sep)
                        cur_entries = []
                        cur_node_size = 8
                        pos += 1
                    elif len(cur_entries) >= 2:
                        # Last separator would overflow: pop previous entry as parent separator so
                        # the final separator + child_blocks[-1] get their own non-empty right node.
                        prev_child, prev_sep = cur_entries.pop()
                        node_buf = b"".join(struct.pack(">I", c) + s for c, s in cur_entries)
                        node_bytes = struct.pack(">II", prev_child, len(cur_entries)) + node_buf
                        next_children.append(alloc.add_block(node_bytes, min_size=page_size))
                        total_node_count += 1
                        next_seps.append(prev_sep)
                        cur_entries = [(child_blocks[pos], sep)]
                        cur_node_size = 8 + entry_len
                        pos += 1
                    else:
                        # Two giant separators that cannot fit in one page: emit left node,
                        # promote sep, and emit a 0-separator right node pointing to child_blocks[-1].
                        node_buf = b"".join(struct.pack(">I", c) + s for c, s in cur_entries)
                        node_bytes = struct.pack(">II", child_blocks[pos], len(cur_entries)) + node_buf
                        next_children.append(alloc.add_block(node_bytes, min_size=page_size))
                        total_node_count += 1
                        next_seps.append(sep)
                        right_node = struct.pack(">II", child_blocks[pos + 1], 0)
                        next_children.append(alloc.add_block(right_node, min_size=page_size))
                        total_node_count += 1
                        cur_entries = []
                        cur_node_size = 8
                        pos += 1
                else:
                    cur_entries.append((child_blocks[pos], sep))
                    cur_node_size += entry_len
                    pos += 1
            if cur_entries:
                node_buf = b"".join(struct.pack(">I", c) + s for c, s in cur_entries)
                node_bytes = struct.pack(">II", child_blocks[pos], len(cur_entries)) + node_buf
                next_children.append(alloc.add_block(node_bytes, min_size=page_size))
                total_node_count += 1
            child_blocks = next_children
            cur_seps = next_seps
        root_node_block = child_blocks[0]

    # Fill in DSDB superblock (block 1): root_node, levels, record_count, node_count, page_size.
    dsdb_payload = struct.pack(
        ">IIIII", root_node_block, levels, len(encoded), total_node_count, page_size
    )
    dsdb_off, dsdb_w, _ = alloc.blocks[dsdb_block_num]  # type: ignore[misc]
    alloc.blocks[dsdb_block_num] = (
        dsdb_off,
        dsdb_w,
        dsdb_payload + b"\x00" * ((1 << dsdb_w) - len(dsdb_payload)),
    )
    return alloc.serialize()


def build_dmg_records(
    alias_bytes: bytes,
    *,
    app_name: str = "vmmate.app",
    applications_name: str = "Applications",
) -> List[Tuple[str, bytes, bytes, Any]]:
    """Build the full set of Finder .DS_Store records for the VMMate DMG window."""
    frame_height = CONTENT_HEIGHT + TITLEBAR_HEIGHT
    bwsp_dict = {
        "ContainerShowSidebar": False,
        "ShowPathbar": False,
        "ShowSidebar": False,
        "ShowStatusBar": False,
        "ShowTabView": False,
        "ShowToolbar": False,
        "SidebarWidth": 0,
        "WindowBounds": (
            f"{{{{{WINDOW_ORIGIN_X}, {WINDOW_ORIGIN_Y}}}, {{{CONTENT_WIDTH}, {frame_height}}}}}"
        ),
    }
    icvp_dict = {
        "arrangeBy": "none",
        "backgroundColorBlue": BG_COLOR_RGB[2],
        "backgroundColorGreen": BG_COLOR_RGB[1],
        "backgroundColorRed": BG_COLOR_RGB[0],
        "backgroundImageAlias": alias_bytes,
        "backgroundType": 2,
        "gridOffsetX": 0.0,
        "gridOffsetY": 0.0,
        "gridSpacing": 100.0,
        "iconSize": ICON_SIZE,
        "labelOnBottom": True,
        "showIconPreview": True,
        "showItemInfo": False,
        "textSize": TEXT_SIZE,
        "viewOptionsVersion": 1,
    }
    bwsp_blob = plistlib.dumps(bwsp_dict, fmt=plistlib.FMT_BINARY)
    icvp_blob = plistlib.dumps(icvp_dict, fmt=plistlib.FMT_BINARY)

    def pack_iloc(pos: Tuple[int, int]) -> bytes:
        return struct.pack(">IIII", pos[0], pos[1], 0xFFFFFFFF, 0xFFFF0000)

    return [
        (".", b"bwsp", b"blob", bwsp_blob),
        (".", b"icvp", b"blob", icvp_blob),
        (".", b"vSrn", b"long", 1),
        (".", b"vstl", b"type", b"icnv"),
        (app_name, b"Iloc", b"blob", pack_iloc(APP_POS)),
        (applications_name, b"Iloc", b"blob", pack_iloc(APPLICATIONS_POS)),
    ]


def _validate_single_name(name: str, label: str) -> None:
    if not name or "/" in name or "\x00" in name or name in (".", ".."):
        raise ValueError(f"invalid {label} name (must be a single filename): {name!r}")


def write_dmg_layout(
    mountpoint: str,
    *,
    expected_volname: Optional[str] = None,
    background_rel: str = ".background/background.tiff",
    app_name: str = "vmmate.app",
    applications_name: str = "Applications",
    require_mount: bool = True,
) -> Dict[str, Any]:
    """Generate and atomically write <mountpoint>/.DS_Store for a mounted DMG."""
    _validate_single_name(app_name, "app")
    _validate_single_name(applications_name, "applications")
    mountpoint = mountpoint.rstrip("/") or "/"
    if not os.path.isdir(mountpoint) or os.path.islink(mountpoint):
        raise ValueError(f"mountpoint must be an existing real directory: {mountpoint}")
    if require_mount and not os.path.ismount(mountpoint):
        raise ValueError(f"path is not a mounted volume root: {mountpoint}")
    app_path = os.path.join(mountpoint, app_name)
    if not os.path.isdir(app_path) or os.path.islink(app_path):
        raise ValueError(f"missing app bundle at {app_path}")
    apps_path = os.path.join(mountpoint, applications_name)
    if not os.path.lexists(apps_path):
        raise ValueError(f"missing Applications link at {apps_path}")

    alias_bytes, meta = alias_for_mounted_file(
        mountpoint, background_rel, expected_volname=expected_volname
    )
    records = build_dmg_records(
        alias_bytes, app_name=app_name, applications_name=applications_name
    )
    ds_bytes = build_ds_store(records)

    target = os.path.join(mountpoint, ".DS_Store")
    tmp_path = os.path.join(mountpoint, f".DS_Store.tmp.{os.getpid()}")
    created_tmp = False
    try:
        fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o644)
        created_tmp = True
        try:
            view = memoryview(ds_bytes)
            written = 0
            while written < len(ds_bytes):
                n = os.write(fd, view[written:])
                if n <= 0:
                    raise OSError("short write while writing .DS_Store")
                written += n
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp_path, target)
    except Exception:
        if created_tmp:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
        raise

    meta["ds_store_path"] = target
    meta["ds_store_size"] = len(ds_bytes)
    meta["alias_size"] = len(alias_bytes)
    return meta


# ---------------------------------------------------------------------------
# Independent Reader (for --selftest verification; shares no encoder logic)
# ---------------------------------------------------------------------------


def _indep_parse_alias_v2(raw: bytes) -> Dict[str, Any]:
    """Independent parser for macOS Alias Record v2 binary blobs."""
    if len(raw) < 150:
        raise ValueError(f"alias too short: {len(raw)} < 150")
    app_info, rec_size, version, kind = struct.unpack_from(">4sHHH", raw, 0)
    if rec_size != len(raw):
        raise ValueError(f"alias header rec_size {rec_size} != actual length {len(raw)}")
    if version != 2:
        raise ValueError(f"alias version {version} != 2")
    vol_len = raw[10]
    if vol_len > 27:
        raise ValueError(f"alias vol_len {vol_len} > 27")
    vol_name = raw[11 : 11 + vol_len].decode("mac_roman")
    vol_crdate, fs_type, disk_type, parent_cnid = struct.unpack_from(">I2sHI", raw, 38)
    fn_len = raw[50]
    if fn_len > 63:
        raise ValueError(f"alias fn_len {fn_len} > 63")
    file_name = raw[51 : 51 + fn_len].decode("mac_roman")
    (
        file_cnid,
        file_crdate,
        type_code,
        creator_code,
        nlvl_from,
        nlvl_to,
        vol_attrs,
        vol_fsid,
        reserved,
    ) = struct.unpack_from(">II4s4shhIH10s", raw, 114)
    if reserved != b"\x00" * 10:
        raise ValueError(f"alias reserved bytes non-zero: {reserved.hex()}")

    tags: Dict[int, bytes] = {}
    pos = 150
    saw_end = False
    while pos < len(raw):
        if pos + 4 > len(raw):
            raise ValueError(f"truncated alias TLV header at {pos}")
        tag_id, tlen = struct.unpack_from(">hH", raw, pos)
        pos += 4
        if pos + tlen > len(raw):
            raise ValueError(f"truncated alias TLV payload for tag {tag_id} at {pos}")
        payload = raw[pos : pos + tlen]
        pos += tlen
        if tlen & 1:
            if pos >= len(raw) or raw[pos] != 0:
                raise ValueError(f"missing/non-zero odd pad byte after tag {tag_id}")
            pos += 1
        if tag_id == -1:
            if tlen != 0:
                raise ValueError(f"end tag -1 has non-zero length {tlen}")
            saw_end = True
            break
        if tag_id in tags:
            raise ValueError(f"duplicate alias tag {tag_id}")
        tags[tag_id] = payload
    if not saw_end or pos != len(raw):
        raise ValueError(f"alias did not terminate cleanly (saw_end={saw_end}, pos={pos}, len={len(raw)})")

    decoded_tags: Dict[int, Any] = {}
    for tid, pl in tags.items():
        if tid in (0, 2):
            decoded_tags[tid] = pl.decode("mac_roman")
        elif tid == 1:
            if len(pl) % 4 != 0:
                raise ValueError(f"CNID path tag length {len(pl)} not multiple of 4")
            decoded_tags[tid] = list(struct.unpack(f">{len(pl) // 4}I", pl))
        elif tid in (14, 15):
            if len(pl) < 2:
                raise ValueError(f"unicode tag {tid} too short")
            (ucount,) = struct.unpack_from(">H", pl, 0)
            if len(pl) != 2 + 2 * ucount:
                raise ValueError(f"unicode tag {tid} count {ucount} mismatches len {len(pl)}")
            decoded_tags[tid] = pl[2:].decode("utf-16-be")
        elif tid in (18, 19):
            decoded_tags[tid] = pl.decode("utf-8")
        else:
            decoded_tags[tid] = pl

    return {
        "app_info": app_info,
        "rec_size": rec_size,
        "version": version,
        "kind": kind,
        "vol_name": vol_name,
        "vol_crdate": vol_crdate,
        "fs_type": fs_type,
        "disk_type": disk_type,
        "parent_cnid": parent_cnid,
        "file_name": file_name,
        "file_cnid": file_cnid,
        "file_crdate": file_crdate,
        "type_code": type_code,
        "creator_code": creator_code,
        "nlvl_from": nlvl_from,
        "nlvl_to": nlvl_to,
        "vol_attrs": vol_attrs,
        "vol_fsid": vol_fsid,
        "tags": decoded_tags,
    }


def _indep_read_ds_store(data: bytes) -> Dict[str, Any]:
    """Independent .DS_Store Bud1 + B-tree reader and structural validator."""
    if len(data) < 36:
        raise ValueError(f".DS_Store too short: {len(data)} < 36")
    align, magic, root_off, root_size, root_off2 = struct.unpack_from(">I4sIII", data, 0)
    if align != 1:
        raise ValueError(f"unexpected alignment prefix: {align}")
    if magic != b"Bud1":
        raise ValueError(f"bad Bud1 magic: {magic!r}")
    if root_off != root_off2:
        raise ValueError(f"root_offset mismatch: {root_off} != {root_off2}")
    if 4 + root_off + root_size > len(data):
        raise ValueError("root bookkeeping block extends past EOF")

    # Parse allocator bookkeeping block.
    root = data[4 + root_off : 4 + root_off + root_size]
    if len(root) < 8:
        raise ValueError("root block shorter than 8 bytes")
    num_blocks, unknown0 = struct.unpack_from(">II", root, 0)
    if unknown0 != 0:
        raise ValueError(f"unexpected non-zero root field: {unknown0}")
    table_slots = max(256, ((num_blocks + 255) // 256) * 256)
    pos = 8
    if pos + table_slots * 4 > len(root):
        raise ValueError("root offset table truncated")
    raw_addrs = list(struct.unpack_from(f">{table_slots}I", root, pos))
    pos += table_slots * 4
    if any(a != 0 for a in raw_addrs[num_blocks:]):
        raise ValueError("non-zero padding in root block address table")

    allocated_blocks: List[Tuple[int, int]] = []  # (offset, size)
    for bidx in range(num_blocks):
        addr = raw_addrs[bidx]
        if addr == 0:
            raise ValueError(f"active block {bidx} has zero address")
        width = addr & 0x1F
        off = addr & ~0x1F
        if width < 5 or width >= 31:
            raise ValueError(f"block {bidx} width {width} out of range [5, 30]")
        bsize = 1 << width
        if off % bsize != 0:
            raise ValueError(f"block {bidx} offset {off:#x} not aligned to {bsize:#x}")
        if 4 + off + bsize > len(data):
            raise ValueError(f"block {bidx} [{off:#x}, {off + bsize:#x}) exceeds EOF {len(data):#x}")
        allocated_blocks.append((off, bsize))

    if not allocated_blocks or allocated_blocks[0][0] != root_off or allocated_blocks[0][1] < root_size:
        raise ValueError("block 0 does not match header root_offset/root_size")

    # Parse TOC.
    if pos + 4 > len(root):
        raise ValueError("root TOC count truncated")
    (toc_count,) = struct.unpack_from(">I", root, pos)
    pos += 4
    toc: Dict[str, int] = {}
    for _ in range(toc_count):
        if pos >= len(root):
            raise ValueError("root TOC name length truncated")
        nlen = root[pos]
        pos += 1
        if pos + nlen + 4 > len(root):
            raise ValueError("root TOC entry truncated")
        name = root[pos : pos + nlen].decode("ascii")
        pos += nlen
        (bnum,) = struct.unpack_from(">I", root, pos)
        pos += 4
        if bnum >= num_blocks:
            raise ValueError(f"TOC entry {name!r} references invalid block {bnum}")
        toc[name] = bnum

    # Parse 32 free lists and verify full disjoint partition of [0, 2^31).
    intervals: List[Tuple[int, int]] = [(0, 32)]  # Bud1 header [0, 32)
    intervals.extend((off, off + sz) for off, sz in allocated_blocks)
    free_counts: List[int] = []
    for width in range(32):
        if pos + 4 > len(root):
            raise ValueError(f"free list {width} count truncated")
        (cnt,) = struct.unpack_from(">I", root, pos)
        pos += 4
        if pos + cnt * 4 > len(root):
            raise ValueError(f"free list {width} offsets truncated")
        offs = list(struct.unpack_from(f">{cnt}I", root, pos))
        pos += cnt * 4
        free_counts.append(cnt)
        if width < 5 and cnt != 0:
            raise ValueError(f"free list {width} (<5) must be empty, has {cnt}")
        if offs != sorted(offs) or len(set(offs)) != len(offs):
            raise ValueError(f"free list {width} offsets not strictly sorted")
        bsize = 1 << width
        for off in offs:
            if off % bsize != 0:
                raise ValueError(f"free block width {width} offset {off:#x} unaligned")
            intervals.append((off, off + bsize))
    if pos != len(root):
        raise ValueError(f"trailing {len(root) - pos} bytes in root bookkeeping block")

    intervals.sort()
    cursor = 0
    for start, end in intervals:
        if start != cursor:
            raise ValueError(f"buddy partition gap/overlap at {cursor:#x} vs [{start:#x}, {end:#x})")
        cursor = end
    if cursor != (1 << 31):
        raise ValueError(f"buddy partition ended at {cursor:#x}, expected 2^31")

    # Parse DSDB superblock.
    if "DSDB" not in toc:
        raise ValueError("TOC missing DSDB entry")
    dsdb_off, dsdb_sz = allocated_blocks[toc["DSDB"]]
    if dsdb_sz < 20:
        raise ValueError(f"DSDB block too small: {dsdb_sz}")
    root_node, levels, record_count, node_count, page_size = struct.unpack_from(
        ">IIIII", data, 4 + dsdb_off
    )
    if page_size != 4096:
        raise ValueError(f"unexpected DSDB page_size: {page_size}")

    def decode_record_at(buf: bytes, offset: int) -> Tuple[Tuple[str, bytes, bytes, Any], int]:
        if offset + 4 > len(buf):
            raise ValueError("truncated record filename length")
        (nchars,) = struct.unpack_from(">I", buf, offset)
        offset += 4
        nbytes = nchars * 2
        if offset + nbytes + 8 > len(buf):
            raise ValueError("truncated record filename/code/type")
        fname = buf[offset : offset + nbytes].decode("utf-16-be")
        offset += nbytes
        code = buf[offset : offset + 4]
        dtype = buf[offset + 4 : offset + 8]
        offset += 8
        if dtype == b"long":
            (val,) = struct.unpack_from(">I", buf, offset)
            offset += 4
        elif dtype == b"shor":
            (val,) = struct.unpack_from(">I", buf, offset)
            val &= 0xFFFF
            offset += 4
        elif dtype == b"bool":
            val = bool(buf[offset])
            offset += 1
        elif dtype == b"type":
            val = buf[offset : offset + 4]
            offset += 4
        elif dtype == b"blob":
            (blen,) = struct.unpack_from(">I", buf, offset)
            offset += 4
            if offset + blen > len(buf):
                raise ValueError("truncated blob payload")
            val = buf[offset : offset + blen]
            offset += blen
        elif dtype == b"ustr":
            (ulen,) = struct.unpack_from(">I", buf, offset)
            offset += 4
            val = buf[offset : offset + ulen * 2].decode("utf-16-be")
            offset += ulen * 2
        elif dtype in (b"comp", b"dutc"):
            (val,) = struct.unpack_from(">Q", buf, offset)
            offset += 8
        else:
            raise ValueError(f"unknown record dtype: {dtype!r}")
        return (fname, code, dtype, val), offset

    # In-order B-tree walk validating height, node count, and strict sort order.
    visited_nodes: List[int] = []
    leaf_depths: List[int] = []
    parsed_records: List[Tuple[str, bytes, bytes, Any]] = []

    def walk(bnum: int, depth: int) -> None:
        if bnum >= num_blocks:
            raise ValueError(f"B-tree references out-of-range block {bnum}")
        if bnum in visited_nodes:
            raise ValueError(f"cycle detected in B-tree at block {bnum}")
        visited_nodes.append(bnum)
        noff, nsz = allocated_blocks[bnum]
        if nsz < page_size:
            raise ValueError(f"B-tree node {bnum} size {nsz} < page_size {page_size}")
        nbuf = data[4 + noff : 4 + noff + page_size]
        p_next, count = struct.unpack_from(">II", nbuf, 0)
        npos = 8
        if p_next == 0:
            leaf_depths.append(depth)
            for _ in range(count):
                rec, npos = decode_record_at(nbuf, npos)
                parsed_records.append(rec)
        else:
            for _ in range(count):
                (child_bnum,) = struct.unpack_from(">I", nbuf, npos)
                npos += 4
                walk(child_bnum, depth + 1)
                rec, npos = decode_record_at(nbuf, npos)
                parsed_records.append(rec)
            walk(p_next, depth + 1)
        if npos > page_size:
            raise ValueError(f"B-tree node {bnum} overran page_size: {npos} > {page_size}")

    walk(root_node, 0)

    if len(visited_nodes) != node_count:
        raise ValueError(f"DSDB node_count {node_count} != visited {len(visited_nodes)}")
    if len(parsed_records) != record_count:
        raise ValueError(f"DSDB record_count {record_count} != parsed {len(parsed_records)}")
    if not leaf_depths or set(leaf_depths) != {levels}:
        raise ValueError(f"DSDB levels {levels} != observed leaf depths {leaf_depths}")

    # Verify strict B-tree sort order across all emitted records.
    for i in range(1, len(parsed_records)):
        prev_k = (parsed_records[i - 1][0].lower(), parsed_records[i - 1][1])
        cur_k = (parsed_records[i][0].lower(), parsed_records[i][1])
        if not (prev_k < cur_k):
            raise ValueError(
                f"B-tree sort violation at index {i}: {prev_k!r} not < {cur_k!r}"
            )

    return {
        "file_size": len(data),
        "root_offset": root_off,
        "root_size": root_size,
        "num_blocks": num_blocks,
        "toc": toc,
        "dsdb": {
            "root_node": root_node,
            "levels": levels,
            "record_count": record_count,
            "node_count": node_count,
            "page_size": page_size,
        },
        "records": parsed_records,
    }


# ---------------------------------------------------------------------------
# Self-test (--selftest)
# ---------------------------------------------------------------------------


def run_selftest() -> None:
    # 1. Build a complete VMMate DMG .DS_Store with synthetic realistic APFS metadata,
    #    parse it back with the independent reader, and verify every byte, size, and record.
    vol_crtime = 1798022687
    file_crtime = 1798022685
    alias_bytes = build_alias_v2(
        vol_name="VMMate",
        vol_crtime_unix=vol_crtime,
        vol_signature=0x4244,  # APFS 'BD'
        rel_parts=[".background", "background.tiff"],
        parent_cnid=16,
        target_cnid=17,
        target_crtime_unix=file_crtime,
        cnid_path=[16],
    )
    recs = build_dmg_records(alias_bytes)
    ds_bytes = build_ds_store(recs)
    parsed = _indep_read_ds_store(ds_bytes)

    assert parsed["file_size"] == len(ds_bytes)
    assert parsed["num_blocks"] == 3, parsed["num_blocks"]
    assert parsed["dsdb"] == {
        "root_node": 2,
        "levels": 0,
        "record_count": 6,
        "node_count": 1,
        "page_size": 4096,
    }, parsed["dsdb"]

    # Check exact B-tree ordering of keys.
    got_keys = [(fn, code) for fn, code, _, _ in parsed["records"]]
    assert got_keys == [
        (".", b"bwsp"),
        (".", b"icvp"),
        (".", b"vSrn"),
        (".", b"vstl"),
        ("Applications", b"Iloc"),
        ("vmmate.app", b"Iloc"),
    ], got_keys

    by_key = {(fn, code): (dtype, val) for fn, code, dtype, val in parsed["records"]}

    # Verify bwsp plist
    bwsp_type, bwsp_raw = by_key[(".", b"bwsp")]
    assert bwsp_type == b"blob"
    bwsp = plistlib.loads(bwsp_raw)
    assert bwsp == {
        "ContainerShowSidebar": False,
        "ShowPathbar": False,
        "ShowSidebar": False,
        "ShowStatusBar": False,
        "ShowTabView": False,
        "ShowToolbar": False,
        "SidebarWidth": 0,
        "WindowBounds": "{{200, 300}, {640, 428}}",
    }, bwsp

    # Verify icvp plist & embedded Alias v2 record
    icvp_type, icvp_raw = by_key[(".", b"icvp")]
    assert icvp_type == b"blob"
    icvp = plistlib.loads(icvp_raw)
    assert icvp["arrangeBy"] == "none"
    assert icvp["backgroundType"] == 2
    assert icvp["iconSize"] == 128.0
    assert icvp["textSize"] == 13.0
    assert icvp["labelOnBottom"] is True
    assert icvp["showIconPreview"] is True
    assert icvp["showItemInfo"] is False
    assert icvp["viewOptionsVersion"] == 1
    assert icvp["gridOffsetX"] == 0.0 and icvp["gridOffsetY"] == 0.0
    assert icvp["backgroundImageAlias"] == alias_bytes

    alias = _indep_parse_alias_v2(icvp["backgroundImageAlias"])
    assert alias["version"] == 2
    assert alias["kind"] == 0
    assert alias["vol_name"] == "VMMate"
    assert alias["vol_crdate"] == vol_crtime + MAC_EPOCH_OFFSET
    assert alias["fs_type"] == b"BD"
    assert alias["disk_type"] == VOLUME_OTHER_EJECTABLE
    assert alias["parent_cnid"] == 16
    assert alias["file_name"] == "background.tiff"
    assert alias["file_cnid"] == 17
    assert alias["file_crdate"] == file_crtime + MAC_EPOCH_OFFSET
    assert alias["nlvl_from"] == -1 and alias["nlvl_to"] == -1
    assert alias["tags"][TAG_CARBON_FOLDER_NAME] == ".background"
    assert alias["tags"][TAG_CNID_PATH] == [16]
    assert alias["tags"][TAG_CARBON_PATH] == "VMMate:.background:background.tiff"
    assert alias["tags"][TAG_UNICODE_FILENAME] == "background.tiff"
    assert alias["tags"][TAG_UNICODE_VOLUME_NAME] == "VMMate"
    assert alias["tags"][TAG_POSIX_PATH] == "/.background/background.tiff"
    assert alias["tags"][TAG_POSIX_PATH_TO_MOUNTPOINT] == "/Volumes/VMMate"

    # Verify vSrn and vstl
    assert by_key[(".", b"vSrn")] == (b"long", 1)
    assert by_key[(".", b"vstl")] == (b"type", b"icnv")

    # Verify Iloc records (exact 16-byte big-endian blobs)
    for item_name, expected_xy in (("vmmate.app", (170, 190)), ("Applications", (470, 190))):
        dtype, blob = by_key[(item_name, b"Iloc")]
        assert dtype == b"blob" and len(blob) == 16
        x, y, pad1, pad2 = struct.unpack(">IIII", blob)
        assert (x, y) == expected_xy, (item_name, x, y)
        assert pad1 == 0xFFFFFFFF and pad2 == 0xFFFF0000, (hex(pad1), hex(pad2))

    # 2. Verify case-insensitive B-tree sorting with unsorted mixed-case inputs.
    unsorted_recs = [
        ("Zebra", b"Iloc", b"blob", struct.pack(">IIII", 1, 2, 0xFFFFFFFF, 0xFFFF0000)),
        ("apple", b"Iloc", b"blob", struct.pack(">IIII", 3, 4, 0xFFFFFFFF, 0xFFFF0000)),
        ("vmmate.app", b"Iloc", b"blob", struct.pack(">IIII", 170, 190, 0xFFFFFFFF, 0xFFFF0000)),
        (".", b"vSrn", b"long", 1),
        ("Applications", b"Iloc", b"blob", struct.pack(">IIII", 470, 190, 0xFFFFFFFF, 0xFFFF0000)),
        (".", b"bwsp", b"blob", bwsp_raw),
    ]
    parsed_sort = _indep_read_ds_store(build_ds_store(unsorted_recs))
    assert [(fn, c) for fn, c, _, _ in parsed_sort["records"]] == [
        (".", b"bwsp"),
        (".", b"vSrn"),
        ("apple", b"Iloc"),
        ("Applications", b"Iloc"),
        ("vmmate.app", b"Iloc"),
        ("Zebra", b"Iloc"),
    ]

    # 3. Verify multi-node B-tree splitting and traversal (> 4096 bytes of records),
    #    including multi-level internal-node splits with large blobs and boundary record sizes.
    many_recs = [
        (f"Item_{i:03d}.txt", b"Iloc", b"blob", struct.pack(">IIII", i, i * 2, 0xFFFFFFFF, 0xFFFF0000))
        for i in range(140)
    ]
    parsed_many = _indep_read_ds_store(build_ds_store(many_recs))
    assert parsed_many["dsdb"]["levels"] >= 1, parsed_many["dsdb"]
    assert parsed_many["dsdb"]["node_count"] > 1, parsed_many["dsdb"]
    assert parsed_many["dsdb"]["record_count"] == 140
    assert len(parsed_many["records"]) == 140

    # 5 large blobs (2500 B each) force an internal-node split across 3 levels (levels == 2).
    big_recs = [(f"Big_{i:02d}", b"icvp", b"blob", bytes([i]) * 2500) for i in range(5)]
    parsed_big = _indep_read_ds_store(build_ds_store(big_recs))
    assert parsed_big["dsdb"]["levels"] >= 2, parsed_big["dsdb"]
    assert parsed_big["dsdb"]["record_count"] == 5
    assert [r[0] for r in parsed_big["records"]] == [f"Big_{i:02d}" for i in range(5)]

    # Oversized single record (> page_size - 12) must be rejected cleanly.
    try:
        build_ds_store([("TooBig", b"icvp", b"blob", b"x" * 4080)])
    except ValueError as exc:
        assert "exceeds page_size" in str(exc)
    else:
        raise AssertionError("expected ValueError for record exceeding page_size - 12")

    # 4. End-to-end real filesystem metadata test in a private temporary directory (no mount).
    tmp = tempfile.mkdtemp(prefix="vmmate-dmg-layout-selftest-")
    try:
        os.makedirs(os.path.join(tmp, ".background"))
        os.makedirs(os.path.join(tmp, "vmmate.app"))
        os.symlink("/Applications", os.path.join(tmp, "Applications"))
        bg_file = os.path.join(tmp, ".background", "background.tiff")
        with open(bg_file, "wb") as fh:
            fh.write(b"II*\x00" + b"\x00" * 16)

        meta = write_dmg_layout(tmp, require_mount=False)
        assert os.path.isfile(meta["ds_store_path"])
        with open(meta["ds_store_path"], "rb") as fh:
            disk_parsed = _indep_read_ds_store(fh.read())
        assert disk_parsed["dsdb"]["record_count"] == 6
        disk_by_key = {(fn, code): val for fn, code, _, val in disk_parsed["records"]}
        disk_icvp = plistlib.loads(disk_by_key[(".", b"icvp")])
        disk_alias = _indep_parse_alias_v2(disk_icvp["backgroundImageAlias"])
        assert disk_alias["vol_name"] == meta["vol_name"] and len(meta["vol_name"]) > 0
        assert disk_alias["parent_cnid"] == meta["parent_cnid"] and meta["parent_cnid"] > 0
        assert disk_alias["file_cnid"] == meta["target_cnid"] and meta["target_cnid"] > 0
        assert disk_alias["vol_crdate"] == meta["vol_crtime"] + MAC_EPOCH_OFFSET
        assert disk_alias["file_crdate"] == meta["target_crtime"] + MAC_EPOCH_OFFSET
        assert disk_alias["tags"][TAG_POSIX_PATH] == "/.background/background.tiff"
        assert disk_alias["tags"][TAG_POSIX_PATH_TO_MOUNTPOINT] == f"/Volumes/{meta['vol_name']}"

        # Verify require_mount=True rejects an ordinary non-mount directory.
        try:
            write_dmg_layout(tmp, require_mount=True)
        except ValueError as exc:
            assert "not a mounted volume" in str(exc)
        else:
            raise AssertionError("expected ValueError for non-mountpoint directory")

        # Verify expected_volname mismatch fails closed.
        try:
            write_dmg_layout(tmp, expected_volname="__definitely_not_this_volume__", require_mount=False)
        except ValueError as exc:
            assert "expected" in str(exc)
        else:
            raise AssertionError("expected ValueError on volume name mismatch")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    print("dmg-layout.py: selftest passed (Bud1 partition, B-tree sort/split, records, Alias v2, getattrlist)")


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        prog="dmg-layout.py",
        description="Write a Finder .DS_Store for a mounted VMMate DMG without scripting Finder.",
    )
    parser.add_argument("mountpoint", nargs="?", help="Mounted read-write DMG root directory")
    parser.add_argument("--volname", default=None, help="Require mounted volume name to equal this value")
    parser.add_argument(
        "--background",
        default=".background/background.tiff",
        help="Background image path relative to mountpoint (default: .background/background.tiff)",
    )
    parser.add_argument("--app", default="vmmate.app", help="App bundle name in mountpoint")
    parser.add_argument("--applications", default="Applications", help="Applications symlink name in mountpoint")
    parser.add_argument("--selftest", action="store_true", help="Run self-tests and exit")
    args = parser.parse_args(argv)

    try:
        if args.selftest:
            run_selftest()
            return 0
        if not args.mountpoint:
            parser.error("mountpoint is required unless --selftest is given")
        meta = write_dmg_layout(
            args.mountpoint,
            expected_volname=args.volname,
            background_rel=args.background,
            app_name=args.app,
            applications_name=args.applications,
        )
        print(
            f"dmg-layout.py: wrote {meta['ds_store_path']} ({meta['ds_store_size']} B, "
            f"vol={meta['vol_name']!r}, bg_cnid={meta['target_cnid']}, alias={meta['alias_size']} B)"
        )
        return 0
    except Exception as exc:
        print(f"dmg-layout.py: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
