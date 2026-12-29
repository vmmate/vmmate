#!/usr/bin/env python3
"""Seed corpora for vmmate-cabinet's fuzz targets. Deterministic, stdlib only.
  gen-seeds.py <out dir> [real.cab ...]
writes <out>/{lzx,mszip,qtm,fdi}/<name>. Synthetic seeds: stored and MSZIP (zlib raw deflate)
cabinets and frames. Real cabinets given on the command line add their first frames per folder
type (LZX seeds come only from them: there is no LZX encoder here) and a cut-down cabinet.
"""
import os
import struct
import sys
import zlib


def csum(data, seed=0):
    c = seed
    n = len(data) // 4
    for i in range(n):
        c ^= struct.unpack_from("<I", data, 4 * i)[0]
    rest = data[4 * n:]
    ul = 0
    for i, b in enumerate(rest):
        ul |= b << (8 * (len(rest) - 1 - i))
    return c ^ ul


def block(payload, ulen):
    sizes = struct.pack("<HH", len(payload), ulen)
    return struct.pack("<I", csum(sizes, csum(payload))) + sizes + payload


def stream(seed, n):
    x = seed * 2654435761 & 0xFFFFFFFF
    out = bytearray(n)
    for i in range(n):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        out[i] = (x >> 16) & 0x3F if i % 5 else (i // 7) & 0xFF
    return bytes(out)


def mszip_frames(data):
    # each frame is a whole deflate stream whose dictionary is the folder's previous 32 KiB
    out = []
    for i in range(0, len(data), 32768):
        fr = data[i:i + 32768]
        prev = data[max(0, i - 32768):i]
        co = zlib.compressobj(9, zlib.DEFLATED, -15, zdict=prev) if prev else zlib.compressobj(9, zlib.DEFLATED, -15)
        out.append((b"CK" + co.compress(fr) + co.flush(), len(fr)))
    return out


def cab(folders, files):
    """folders: [(comp, [(payload, ulen)])]; files: [(name, folder, offset, length)]."""
    names = b"".join(struct.pack("<IIHHHH", l, o, f, 0x5a21, 0x1234, 0x20) + n.encode() + b"\0"
                     for n, f, o, l in files)
    head = 36 + 8 * len(folders)
    data = b""
    recs = b""
    for comp, frames in folders:
        recs += struct.pack("<IHH", head + len(names) + len(data), len(frames), comp)
        data += b"".join(block(p, u) for p, u in frames)
    total = head + len(names) + len(data)
    h = b"MSCF" + struct.pack("<IIIIIBBHHHHH", 0, total, 0, head, 0, 3, 1, len(folders), len(files), 0, 7, 0)
    return h + recs + names + data


def lzx_overrun(blocks, stored):
    """One LZX frame (window 15) of one-byte verbatim blocks, each a 256-byte repeat match that
    runs 255 bytes past its block, then a stored block: 257 blocks leave 65 bytes of history for
    the stored copy (lzx.rs stored_block_after_overrunning_verbatim_blocks)."""
    out, st = bytearray(), [0, 0]

    def put(v, k):
        for i in range(k - 1, -1, -1):
            st[0] = (st[0] << 1) | ((v >> i) & 1)
            st[1] += 1
            if st[1] == 16:
                out.extend(struct.pack("<H", st[0]))
                st[0] = st[1] = 0

    put(0, 1)
    for blk in range(blocks):
        put(1, 3)
        put(0, 16)
        put(1, 8)
        for first, last, ones in ((0, 256, (0x41,)), (256, 256 + 30 * 8, (256 + 7,)), (0, 249, (0, 247))):
            for k in range(20):
                put(int(k in (0, 16)), 4)
            for x in range(first, last):
                put(int(blk == 0 and x in ones), 1)
        put(1, 1)
        put(1, 1)
    put(3, 3)
    put(0, 16)
    put(stored, 8)
    bits = len(out) * 8 + st[1]
    put(0, 16 * (bits // 16 + 1) - bits)
    for _ in range(3):
        put(1, 16)
        put(0, 16)
    return bytes(out) + b"Z" * stored


def frames_seed(w, frames):
    return bytes([w]) + b"".join(struct.pack("<HH", len(p), u - 1) + p for p, u in frames)


def real_frames(path, limit=12):
    d = open(path, "rb").read()
    nfold, nfile, flags = struct.unpack_from("<HHH", d, 26)
    off = 36
    resv = 0
    if flags & 4:
        hr, fr, resv = struct.unpack_from("<HBB", d, off)
        off += 4 + hr
    out = []
    for i in range(nfold):
        start, nb, comp = struct.unpack_from("<IHH", d, off + 8 * i)
        p = start
        frames = []
        for _ in range(min(nb, limit)):
            clen, ulen = struct.unpack_from("<HH", d, p + 4)
            frames.append((d[p + 8 + resv:p + 8 + resv + clen], ulen))
            p += 8 + resv + clen
        out.append((comp, frames))
        if len(out) >= 4:
            break
    return out


def main():
    out = sys.argv[1]
    for t in ("lzx", "mszip", "qtm", "fdi"):
        os.makedirs(os.path.join(out, t), exist_ok=True)

    def put(t, name, data):
        with open(os.path.join(out, t, name), "wb") as f:
            f.write(data)

    s0, s1 = stream(1, 100000), stream(9, 5000)
    zf = mszip_frames(s0)
    put("mszip", "s0", frames_seed(0, zf))
    put("mszip", "s1", frames_seed(0, mszip_frames(s1)))
    ov = lzx_overrun(257, 200)
    put("lzx", "overrun", frames_seed(15, [(ov, 457)]))
    put("qtm", "random", bytes([11]) + struct.pack("<HH", 64, 4095) + stream(3, 64))
    stored = [(s0[i:i + 32768], len(s0[i:i + 32768])) for i in range(0, len(s0), 32768)]
    put("fdi", "stored", cab([(0, stored)], [("a", 0, 0, 40000), ("b", 0, 40000, 60000)]))
    put("fdi", "mszip", cab([(1, zf), (0, [(s1, len(s1))])],
                            [("a", 0, 0, 70000), ("b", 1, 0, 5000), ("c", 0, 70000, 30000), ("d", 0, 5, 9)]))
    for path in sys.argv[2:]:
        base = os.path.splitext(os.path.basename(path))[0]
        for i, (comp, frames) in enumerate(real_frames(path)):
            t = {1: "mszip", 2: "qtm", 3: "lzx"}.get(comp & 0xF)
            if t:
                put(t, "%s-%d" % (base, i), frames_seed((comp >> 8) & 0x1F, frames))
            if i == 0:
                put("fdi", base, cab([(comp, frames)], [("f", 0, 0, sum(u for _, u in frames))]))


main()
