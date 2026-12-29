#!/usr/bin/env python3 -I
"""WIC probe corpus: deterministic PNG, BMP, GIF and ICO files covering the layouts
the decoders must handle (bit depths, palettes, transparency, interlacing, bitfields, RLE, top-down,
odd sizes, animation). JPEG files come from jpeg-corpus.c (ImageIO's encoder, host side).

  tests/engine/wic/gen-corpus.py <out dir>
"""
import os
import struct
import sys
import zlib


def pattern(w, h, ch, depth=8, seed=1):
    """rows of ch-channel samples (ints), a smooth gradient plus noise (so filters/LZW all matter)"""
    mx = (1 << depth) - 1
    rows, s = [], seed
    for y in range(h):
        row = []
        for x in range(w):
            s = (s * 1103515245 + 12345) & 0x7FFFFFFF
            n = (s >> 16) & 7
            for c in range(ch):
                v = ((x * (c + 1) * 7 + y * (3 - c % 3) * 5 + n) * mx) // (w * 7 + h * 5 + 8)
                row.append(v & mx)
        rows.append(row)
    return rows


def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)


def pack_row(row, depth):
    if depth == 8:
        return bytes(row)
    if depth == 16:
        return b"".join(struct.pack(">H", v) for v in row)
    out, acc, n = bytearray(), 0, 0
    for v in row:
        acc = (acc << depth) | v
        n += depth
        if n == 8:
            out.append(acc)
            acc, n = 0, 0
    if n:
        out.append(acc << (8 - n))
    return bytes(out)


def png(w, h, ctype, depth, rows, palette=None, trns=None, interlace=False, filt=None):
    ch = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[ctype]
    bpp = max(1, ch * depth // 8)
    raw = bytearray()

    def emit(sub, pw):
        prev = None
        for i, r in enumerate(sub):
            line = pack_row(r, depth)
            f = (filt if filt is not None else i % 5)
            out = bytearray(len(line))
            for j, v in enumerate(line):
                a = line[j - bpp] if j >= bpp else 0
                b = prev[j] if prev else 0
                c = prev[j - bpp] if prev and j >= bpp else 0
                if f == 0:
                    p = 0
                elif f == 1:
                    p = a
                elif f == 2:
                    p = b
                elif f == 3:
                    p = (a + b) // 2
                else:
                    pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                    p = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                out[j] = (v - p) & 255
            raw.append(f)
            raw.extend(out)
            prev = line

    if not interlace:
        emit(rows, w)
    else:
        for x0, y0, dx, dy in ((0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2),
                               (0, 1, 1, 2)):
            sub = [[rows[y][x * ch + c] for x in range(x0, w, dx) for c in range(ch)] for y in range(y0, h, dy)]
            if sub and sub[0]:
                emit(sub, len(range(x0, w, dx)))
    d = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, depth, ctype, 0, 0, int(interlace)))
    d += chunk(b"pHYs", struct.pack(">IIB", 3780, 2835, 1))
    if palette:
        d += chunk(b"PLTE", bytes(c for rgb in palette for c in rgb))
    if trns is not None:
        d += chunk(b"tRNS", trns)
    z = zlib.compress(bytes(raw), 9)
    half = len(z) // 2
    d += chunk(b"IDAT", z[:half]) + chunk(b"IDAT", z[half:])  # split IDAT on purpose
    return d + chunk(b"IEND", b"")


def bmp(w, h, bpp, rows_px, palette=None, compression=0, masks=None, topdown=False, v5=False, data=None):
    """rows_px: per row a list of pixel values (index or packed int) in the file's bit layout"""
    stride = (w * bpp + 31) // 32 * 4
    if data is None:
        body = bytearray()
        order = rows_px if topdown else rows_px[::-1]
        for r in order:
            if bpp >= 8:
                line = b"".join(v.to_bytes(bpp // 8, "little") for v in r)
            else:
                line = pack_row(r, bpp)
            body += line + b"\0" * (stride - len(line))
        data = bytes(body)
    hsize = 124 if v5 else (52 if masks and bpp != 32 else 40)
    if masks and not v5:
        hsize = 40
    pal = b"".join(bytes((b, g, r, 0)) for r, g, b in (palette or []))
    extra = b""
    if masks and not v5:
        extra = struct.pack("<III", *masks[:3])
    info = struct.pack("<IiiHHIIiiII", hsize, w, -h if topdown else h, 1, bpp, compression, len(data), 2835, 2835,
                       len(palette or []), 0)
    if v5:
        info += struct.pack("<IIII", *masks) + b"BGRs" + b"\0" * 36 + struct.pack("<IIII", 0, 0, 0, 4) + \
            struct.pack("<III", 0, 0, 0)
        info = info[:124]
    off = 14 + len(info) + len(extra) + len(pal)
    return b"BM" + struct.pack("<IHHI", off + len(data), 0, 0, off) + info + extra + pal + data


def rle8(rows_idx, w):
    out = bytearray()
    for r in rows_idx[::-1]:
        x = 0
        while x < w:
            n = 1
            while x + n < w and n < 255 and r[x + n] == r[x]:
                n += 1
            if n >= 3 or w - x < 3:
                out += bytes((n, r[x]))
                x += n
            else:
                k = min(255, w - x)
                lit = r[x:x + k]
                out += bytes((0, k)) + bytes(lit) + (b"\0" if k & 1 else b"")
                x += k
        out += b"\0\0"
    return bytes(out[:-2]) + b"\0\1"


def lzw(indices, mcs):
    """GIF LZW: literals only, a clear code before the table would widen the codes (valid, simple)"""
    clear, eoi = 1 << mcs, (1 << mcs) + 1
    size = mcs + 1
    codes, nxt = [clear], eoi + 1
    for v in indices:
        codes.append(v)
        nxt += 1
        if nxt >= (1 << size) - 1:
            codes.append(clear)
            nxt = eoi + 1
    codes.append(eoi)
    acc = n = 0
    out = bytearray()
    for c in codes:
        acc |= c << n
        n += size
        while n >= 8:
            out.append(acc & 255)
            acc >>= 8
            n -= 8
    if n:
        out.append(acc & 255)
    blocks = bytearray([mcs])
    for i in range(0, len(out), 255):
        blocks += bytes((len(out[i:i + 255]),)) + out[i:i + 255]
    return bytes(blocks + b"\0")


def gif(w, h, frames, palette, trans=None, interlace=False, loop=True):
    bits = max(1, (len(palette) - 1).bit_length())
    pal = b"".join(bytes(c) for c in palette) + b"\0" * (3 * ((1 << bits) - len(palette)))
    d = b"GIF89a" + struct.pack("<HHBBB", w, h, 0x80 | (bits - 1), 0, 0) + pal
    if loop and len(frames) > 1:
        d += b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00"
    for i, (x0, y0, fw, fh, idx) in enumerate(frames):
        flags = (1 if trans is not None else 0) | (2 << 2)
        d += b"\x21\xf9\x04" + bytes((flags,)) + struct.pack("<H", 10) + bytes((trans or 0,)) + b"\0"
        rows = [idx[y * fw:(y + 1) * fw] for y in range(fh)]
        if interlace:
            order = list(range(0, fh, 8)) + list(range(4, fh, 8)) + list(range(2, fh, 4)) + list(range(1, fh, 2))
            rows = [rows[y] for y in order]
        d += b"\x2c" + struct.pack("<HHHHB", x0, y0, fw, fh, 0x40 if interlace else 0)
        d += lzw([v for r in rows for v in r], max(2, bits))
    return d + b"\x3b"


def ico(entries):
    """entries: (w, h, payload bytes)"""
    d = struct.pack("<HHH", 0, 1, len(entries))
    off = 6 + 16 * len(entries)
    dirs, blobs = b"", b""
    for w, h, bpp, payload in entries:
        dirs += struct.pack("<BBBBHHII", w & 255, h & 255, 0, 0, 1, bpp, len(payload), off + len(blobs))
        blobs += payload
    return d + dirs + blobs


def ico_bmp32(w, h, rows):
    """an icon image: BITMAPINFOHEADER (height doubled), BGRA rows bottom-up, AND mask"""
    info = struct.pack("<IiiHHIIiiII", 40, w, h * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    px = b"".join(bytes((r[x * 4 + 2], r[x * 4 + 1], r[x * 4], r[x * 4 + 3])) for r in rows[::-1] for x in range(w))
    mstride = (w + 31) // 32 * 4
    mask = b"\0" * (mstride * h)
    return info + px + mask


def ico_bmp8(w, h, idx_rows, palette, holes):
    info = struct.pack("<IiiHHIIiiII", 40, w, h * 2, 1, 8, 0, 0, 0, 0, len(palette), 0)
    pal = b"".join(bytes((b, g, r, 0)) for r, g, b in palette)
    stride = (w + 3) // 4 * 4
    px = b"".join(bytes(r) + b"\0" * (stride - w) for r in idx_rows[::-1])
    mstride = (w + 31) // 32 * 4
    mask = bytearray()
    for y in range(h - 1, -1, -1):
        row = [1 if (x, y) in holes else 0 for x in range(w)]
        mask += pack_row(row, 1) + b"\0" * (mstride - (w + 7) // 8)
    return info + pal + px + bytes(mask)


def main():
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    put = lambda n, d: open(os.path.join(out, n), "wb").write(d)  # noqa: E731
    W, H = 37, 23
    pal16 = [((i * 17) & 255, (i * 51) & 255, (255 - i * 13) & 255) for i in range(16)]
    pal256 = [((i * 7) & 255, (i * 29) & 255, (i * 101) & 255) for i in range(256)]
    rgb = pattern(W, H, 3)
    rgba = pattern(W, H, 4)
    # PNG
    put("p-rgb8.png", png(W, H, 2, 8, rgb))
    put("p-rgba8.png", png(W, H, 6, 8, rgba))
    put("p-gray8.png", png(W, H, 0, 8, pattern(W, H, 1)))
    put("p-graya8.png", png(W, H, 4, 8, pattern(W, H, 2)))
    for d in (1, 2, 4):
        put(f"p-gray{d}.png", png(W, H, 0, d, pattern(W, H, 1, d)))
        put(f"p-pal{d}.png", png(W, H, 3, d, pattern(W, H, 1, d), palette=pal16[:1 << d]))
    put("p-pal8-trns.png", png(W, H, 3, 8, pattern(W, H, 1, 8), palette=pal256,
                               trns=bytes(range(0, 256, 2))))
    put("p-rgb16.png", png(W, H, 2, 16, pattern(W, H, 3, 16)))
    put("p-rgba16.png", png(W, H, 6, 16, pattern(W, H, 4, 16)))
    put("p-gray16.png", png(W, H, 0, 16, pattern(W, H, 1, 16)))
    put("p-rgba8-adam7.png", png(W, H, 6, 8, rgba, interlace=True))
    put("p-rgb8-key.png", png(W, H, 2, 8, rgb, trns=struct.pack(">HHH", *rgb[5][:3])))
    put("p-1x1.png", png(1, 1, 6, 8, [[10, 20, 30, 40]]))
    big = pattern(640, 480, 4)
    put("p-640x480.png", png(640, 480, 6, 8, big))
    # over 1 MiB with text metadata: the probe's outlive check reads metadata after the decoder is
    # released, and freed blocks this large leave the address space (Wine's heap), so a reader still
    # pointing at them faults instead of reading stale bytes
    noise, x = bytearray(), 7
    for _ in range(800 * 600 * 3):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        noise.append(x >> 23)
    d = png(800, 600, 2, 8, [noise[y * 2400:(y + 1) * 2400] for y in range(600)], filt=0)
    put("p-meta-big.png", d[:33] + chunk(b"tEXt", b"Title\0vmmate wic outlive") + chunk(b"gAMA", struct.pack(">I", 45455))
        + d[33:])
    # BMP
    idx4 = pattern(W, H, 1, 4)
    idx8 = pattern(W, H, 1, 8)
    put("b-1.bmp", bmp(W, H, 1, pattern(W, H, 1, 1), palette=pal16[:2]))
    put("b-4.bmp", bmp(W, H, 4, idx4, palette=pal16))
    put("b-8.bmp", bmp(W, H, 8, idx8, palette=pal256))
    put("b-555.bmp", bmp(W, H, 16, [[(r[x * 3] >> 3) << 10 | (r[x * 3 + 1] >> 3) << 5 | r[x * 3 + 2] >> 3
                                     for x in range(W)] for r in rgb]))
    put("b-565.bmp", bmp(W, H, 16, [[(r[x * 3] >> 3) << 11 | (r[x * 3 + 1] >> 2) << 5 | r[x * 3 + 2] >> 3
                                     for x in range(W)] for r in rgb], compression=3,
                         masks=(0xF800, 0x07E0, 0x001F)))
    bgr = [[r[x * 3 + 2] | r[x * 3 + 1] << 8 | r[x * 3] << 16 for x in range(W)] for r in rgb]
    put("b-24.bmp", bmp(W, H, 24, bgr))
    put("b-24-topdown.bmp", bmp(W, H, 24, bgr, topdown=True))
    put("b-32.bmp", bmp(W, H, 32, bgr))
    argb = [[r[x * 4 + 2] | r[x * 4 + 1] << 8 | r[x * 4] << 16 | r[x * 4 + 3] << 24 for x in range(W)]
            for r in rgba]
    put("b-32-v5alpha.bmp", bmp(W, H, 32, argb, compression=3, masks=(0xFF0000, 0xFF00, 0xFF, 0xFF000000), v5=True))
    put("b-rle8.bmp", bmp(W, H, 8, None, palette=pal256, compression=1, data=rle8(idx8, W)))
    # GIF
    gi = [v for r in pattern(W, H, 1, 4) for v in r]
    put("g-static.gif", gif(W, H, [(0, 0, W, H, gi)], pal16))
    put("g-trans.gif", gif(W, H, [(0, 0, W, H, gi)], pal16, trans=3))
    put("g-interlaced.gif", gif(W, H, [(0, 0, W, H, gi)], pal16, interlace=True))
    put("g-anim.gif", gif(W, H, [(0, 0, W, H, gi), (3, 2, 10, 8, gi[:80]), (20, 10, 9, 9, gi[5:86])], pal16,
                          trans=0))
    # ICO
    i32 = pattern(32, 32, 4)
    i16 = pattern(16, 16, 1, 4)
    put("i-mixed.ico", ico([(16, 16, 8, ico_bmp8(16, 16, i16, pal16 + pal16[:0], {(1, 1), (5, 7), (15, 15)})),
                            (32, 32, 32, ico_bmp32(32, 32, i32)),
                            (48, 48, 32, png(48, 48, 6, 8, pattern(48, 48, 4)))]))
    print(f"corpus: {len(os.listdir(out))} files in {out}")


if __name__ == "__main__":
    main()
