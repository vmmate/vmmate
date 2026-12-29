#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
"""Seed corpora for b11's fuzz targets: deflate, enc, gif, ico, meta_ifd,
meta_jpeg, meta_xmp, tiff. Deterministic and stdlib only (TIFF, Exif, XMP and JPEG headers are
written here; GIF and ICO come from tests/engine/wic/gen-corpus.py; with Pillow installed, a few
LZW and JPEG-in-TIFF files are added; with libjpeg's cjpeg and jpegtran on PATH or in /opt/homebrew/bin,
progressive JPEGs with DC and AC refinement scans seed jpeg and jpegscan). The same directories seed the x86_64 libFuzzer runs and
the i686 fuzz32 driver (VMMATE_FUZZ32_CORPUS=<out>: the driver appends <target> itself).
  gen-seeds.py <out dir>      writes <out>/<target>/<name>, leaves other files alone
"""
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
GEN_CORPUS = os.path.join(HERE, "..", "..", "..", "tests", "engine", "wic", "gen-corpus.py")


def pixels(n, seed):
    x = seed * 2654435761 & 0xFFFFFFFF
    out = bytearray(n)
    for i in range(n):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        out[i] = (x >> 16) & 0xFF if i % 7 else (i * 3) & 0xFF
    return bytes(out)


def packbits(data):
    out = bytearray()
    for i in range(0, len(data), 128):
        chunk = data[i:i + 128]
        out.append(len(chunk) - 1)
        out += chunk
    return bytes(out)


def ifd_bytes(entries, le, extra_at):
    """One IFD's entry table; values that do not fit in 4 bytes go to the returned extra block,
    which the caller places at file offset extra_at (right after the next-IFD link)."""
    e = "<" if le else ">"
    sizes = {1: 1, 2: 1, 3: 2, 4: 4, 5: 8, 7: 1, 11: 4, 12: 8}
    codes = {1: "B", 3: "H", 4: "I", 11: "f", 12: "d"}
    body = bytearray(struct.pack(e + "H", len(entries)))
    extra = bytearray()
    for tag, typ, vals in sorted(entries, key=lambda t: t[0]):
        if typ == 5:
            raw = b"".join(struct.pack(e + "II", a, b) for a, b in vals)
            count = len(vals)
        elif typ == 2:
            raw = vals.encode() + b"\0"
            count = len(raw)
        elif typ == 7:
            raw = bytes(vals)
            count = len(raw)
        else:
            raw = b"".join(struct.pack(e + codes[typ], v) for v in vals)
            count = len(vals)
        assert len(raw) == count * sizes[typ]
        if len(raw) <= 4:
            val = raw.ljust(4, b"\0")
        else:
            val = struct.pack(e + "I", extra_at + len(extra))
            extra += raw
            if len(extra) % 2:
                extra += b"\0"
        body += struct.pack(e + "HHI", tag, typ, count) + val
    return bytes(body), bytes(extra)


def tiff(pages, le=True):
    """pages: (entries without the strip or tile tags, stored blocks, tiled)."""
    e = "<" if le else ">"
    out = bytearray(b"II*\0" if le else b"MM\0*") + b"\0\0\0\0"
    link = 4
    for entries, blocks, tiled in pages:
        offsets = []
        for blk in blocks:
            offsets.append(len(out))
            out += blk
            if len(out) % 2:
                out += b"\0"
        off_tag, cnt_tag = (324, 325) if tiled else (273, 279)
        ents = list(entries) + [(off_tag, 4, offsets), (cnt_tag, 4, [len(b) for b in blocks])]
        base = len(out)
        body, extra = ifd_bytes(ents, le, base + 2 + 12 * len(ents) + 4)
        struct.pack_into(e + "I", out, link, base)
        out += body
        link = len(out)
        out += b"\0\0\0\0" + extra
    return bytes(out)


def page(w, h, bps, spp, photometric, comp=1, rows_per_strip=None, predictor=1, tile=None,
         palette=False, extra_samples=None, sample_format=None, seed=1):
    row = (w * bps * spp + 7) // 8
    raw = pixels(row * h, seed)
    ents = [(256, 4, [w]), (257, 4, [h]), (258, 3, [bps] * spp), (259, 3, [comp]), (262, 3, [photometric]),
            (277, 3, [spp]), (282, 5, [(72, 1)]), (283, 5, [(96, 1)]), (296, 3, [2])]
    if predictor != 1:
        ents.append((317, 3, [predictor]))
    if palette:
        ents.append((320, 3, [(i * 257 * 7) & 0xFFFF for i in range(3 << bps)]))
    if extra_samples is not None:
        ents.append((338, 3, [extra_samples]))
    if sample_format is not None:
        ents.append((339, 3, [sample_format] * spp))

    def enc(data):
        if comp == 1:
            return data
        if comp == 32773:
            return packbits(data)
        return zlib.compress(data)

    if tile:
        tw, th = tile
        ents += [(322, 3, [tw]), (323, 3, [th])]
        b = bps * spp // 8
        blocks = []
        for ty in range(0, h, th):
            for tx in range(0, w, tw):
                blk = bytearray()
                for y in range(ty, ty + th):
                    src = raw[y * row + tx * b:y * row + min(tx + tw, w) * b] if y < h else b""
                    blk += src.ljust(tw * b, b"\0")
                blocks.append(enc(bytes(blk)))
        return ents, blocks, True
    rps = rows_per_strip or h
    ents.append((278, 4, [rps]))
    return ents, [enc(raw[y * row:min(y + rps, h) * row]) for y in range(0, h, rps)], False


def tiff_seeds():
    s = {
        "gray8.tif": tiff([page(17, 9, 8, 1, 1)]),
        "gray8-be.tif": tiff([page(17, 9, 8, 1, 1)], le=False),
        "bw1-white0.tif": tiff([page(33, 7, 1, 1, 0)]),
        "gray4-packbits.tif": tiff([page(19, 8, 4, 1, 1, comp=32773, rows_per_strip=3)]),
        "pal8.tif": tiff([page(13, 11, 8, 1, 3, palette=True)]),
        "pal4-deflate.tif": tiff([page(13, 11, 4, 1, 3, comp=8, palette=True, rows_per_strip=4)]),
        "rgb24.tif": tiff([page(16, 16, 8, 3, 2, rows_per_strip=5)]),
        "rgb24-deflate-pred.tif": tiff([page(16, 16, 8, 3, 2, comp=8, predictor=2, rows_per_strip=4)]),
        "rgba32-assoc.tif": tiff([page(9, 9, 8, 4, 2, extra_samples=1)]),
        "rgba32-unassoc-packbits.tif": tiff([page(9, 9, 8, 4, 2, comp=32773, extra_samples=2)]),
        "rgb48.tif": tiff([page(7, 5, 16, 3, 2)]),
        "rgb48-be-pred.tif": tiff([page(7, 5, 16, 3, 2, comp=32946, predictor=2)], le=False),
        "gray16.tif": tiff([page(10, 6, 16, 1, 1)]),
        "gray32f.tif": tiff([page(5, 4, 32, 1, 1, sample_format=3)]),
        "rgba64.tif": tiff([page(4, 4, 16, 4, 2, extra_samples=2)]),
        "rgb24-tiled.tif": tiff([page(40, 24, 8, 3, 2, tile=(16, 16))]),
        "gray8-tiled-deflate.tif": tiff([page(33, 17, 8, 1, 1, comp=8, tile=(16, 16))]),
        "multipage.tif": tiff([page(8, 8, 8, 1, 1), page(5, 3, 8, 3, 2, comp=32773), page(9, 2, 1, 1, 1)]),
        "cmyk.tif": tiff([page(6, 6, 8, 4, 5)]),
    }
    try:
        import io
        from PIL import Image
    except ImportError:
        return s
    im = Image.frombytes("RGB", (24, 20), pixels(24 * 20 * 3, 9))
    for comp in ("tiff_lzw", "jpeg", "tiff_adobe_deflate"):
        b = io.BytesIO()
        im.save(b, "TIFF", compression=comp)
        s[f"pil-{comp}.tif"] = b.getvalue()
    b = io.BytesIO()
    im.convert("L").save(b, "TIFF", compression="tiff_lzw")
    s["pil-gray-lzw.tif"] = b.getvalue()
    return s


# jpegtran scan scripts (progressive, ITU T.81 G.1.1.1): DC and AC successive-approximation refinement
# (Ah != 0), non-interleaved DC scans and split spectral bands, so the fuzzer starts from files whose
# entropy data reaches zune-jpeg's refinement decoders
COLOR_SCANS = {
    "nonint-dc": "0: 0-0, 0, 1; 1: 0-0, 0, 1; 2: 0-0, 0, 1; 0: 1-63, 0, 2; 1: 1-63, 0, 1; 2: 1-63, 0, 1;"
                 " 0: 1-63, 2, 1; 0: 1-63, 1, 0; 0,1,2: 0-0, 1, 0; 1: 1-63, 1, 0; 2: 1-63, 1, 0;",
    "split-deep": "0,1,2: 0-0, 0, 2; 0: 1-5, 0, 3; 0: 6-63, 0, 3; 1: 1-63, 0, 2; 2: 1-63, 0, 2;"
                  " 0,1,2: 0-0, 2, 1; 0,1,2: 0-0, 1, 0; 0: 1-63, 3, 2; 0: 1-63, 2, 1; 0: 1-63, 1, 0;"
                  " 1: 1-63, 2, 1; 1: 1-63, 1, 0; 2: 1-63, 2, 1; 2: 1-63, 1, 0;",
}
GRAY_SCANS = {"gray-refine": "0: 0-0, 0, 1; 0: 1-63, 0, 2; 0: 1-63, 2, 1; 0: 0-0, 1, 0; 0: 1-63, 1, 0;"}


def progressive_seeds():
    """Progressive JPEGs with refinement scans from cjpeg + jpegtran (none without both tools)."""
    tool = {t: shutil.which(t) or next((p for p in [f"/opt/homebrew/bin/{t}"] if os.path.exists(p)), None)
            for t in ("cjpeg", "jpegtran")}
    s = {}
    if None in tool.values():
        return s

    def run(argv, data):
        r = subprocess.run(argv, input=data, capture_output=True, timeout=30)
        return r.stdout if r.returncode == 0 and r.stdout[:2] == b"\xff\xd8" else None

    with tempfile.TemporaryDirectory() as tmp:
        for name, script in {**COLOR_SCANS, **GRAY_SCANS}.items():
            with open(os.path.join(tmp, name), "w") as f:
                f.write(script)
        for w, h in ((17, 13), (64, 48), (33, 65)):
            rgb = pixels(w * h * 3, w + h)
            for gray in (False, True):
                ppm = (b"P5\n" if gray else b"P6\n") + f"{w} {h}\n255\n".encode() + (rgb[: w * h] if gray else rgb)
                for samp in (("1x1",) if gray else ("1x1", "2x1", "2x2", "1x2")):
                    for restart in ((), ("-restart", "1B")):
                        base = run([tool["cjpeg"], "-quality", "85", "-sample", samp, *restart], ppm)
                        if base is None:
                            continue
                        tag = f"{w}x{h}-{'gray' if gray else samp}{'-rst' if restart else ''}"
                        scripts = GRAY_SCANS if gray else COLOR_SCANS
                        for sname in ("default", *scripts):
                            arg = ["-progressive"] if sname == "default" else ["-scans", os.path.join(tmp, sname)]
                            p = run([tool["jpegtran"], *arg], base)
                            if p is not None:
                                s[f"prog-{tag}-{sname}.jpg"] = p
    return s


def exif_tiff(le):
    """A TIFF header and IFD0 pointing at an Exif IFD and a GPS IFD, as an App1 block carries it."""
    head = (b"II*\0" if le else b"MM\0*") + struct.pack("<I" if le else ">I", 8)
    ifd0 = [(0x010F, 2, "Vmmate"), (0x0110, 2, "Seed Camera"), (0x0112, 3, [1]), (0x011A, 5, [(72, 1)]),
            (0x0131, 2, "gen-seeds.py")]
    exif = [(0x829A, 5, [(1, 125)]), (0x8827, 3, [200]), (0x9000, 7, list(b"0230")),
            (0x9003, 2, "2026:11:06 12:00:00"), (0x927C, 7, list(b"maker note bytes" * 3)),
            (0xA002, 4, [640]), (0xA003, 4, [480])]
    gps = [(0, 1, [2, 3, 0, 0]), (1, 2, "N"), (2, 5, [(40, 1), (25, 1), (1234, 100)]), (6, 5, [(100, 10)])]
    n0 = len(ifd0) + 2
    exif_at = gps_at = 0
    for _ in range(2):
        b0, x0 = ifd_bytes(ifd0 + [(0x8769, 4, [exif_at]), (0x8825, 4, [gps_at])], le, 8 + 2 + 12 * n0 + 4)
        exif_at = 8 + len(b0) + 4 + len(x0)
        be, xe = ifd_bytes(exif, le, exif_at + 2 + 12 * len(exif) + 4)
        gps_at = exif_at + len(be) + 4 + len(xe)
    b0, x0 = ifd_bytes(ifd0 + [(0x8769, 4, [exif_at]), (0x8825, 4, [gps_at])], le, 8 + 2 + 12 * n0 + 4)
    bg, xg = ifd_bytes(gps, le, gps_at + 2 + 12 * len(gps) + 4)
    z = b"\0\0\0\0"
    return head + b0 + z + x0 + be + z + xe + bg + z + xg


XMP = (b'<?xpacket begin="\xef\xbb\xbf" id="W5M0MpCehiHzreSzNTczkc9d"?>'
       b'<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">'
       b'<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" '
       b'xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="3" xmp:CreatorTool="gen-seeds">'
       b'<dc:title><rdf:Alt><rdf:li xml:lang="x-default">Seed &amp; title</rdf:li></rdf:Alt></dc:title>'
       b'<dc:subject><rdf:Bag><rdf:li>one</rdf:li><rdf:li>two</rdf:li></rdf:Bag></dc:subject>'
       b'<dc:creator><rdf:Seq><rdf:li>A</rdf:li></rdf:Seq></dc:creator>'
       b'</rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end="w"?>')
XMP_NS = b"http://ns.adobe.com/xap/1.0/\0"


def segment(marker, payload):
    return struct.pack(">HH", marker, len(payload) + 2) + payload


def jpeg_with(blocks):
    return (b"\xff\xd8" + b"".join(blocks) + segment(0xFFDB, b"\0" + bytes(range(1, 65)))
            + segment(0xFFC0, b"\x08\x00\x08\x00\x08\x01\x01\x11\x00")
            + segment(0xFFDA, b"\x01\x01\x00\x00\x3f\x00") + b"\x00" * 8 + b"\xff\xd9")


def main():
    out = sys.argv[1]
    seeds = {t: {} for t in "deflate enc gif ico meta_ifd meta_jpeg meta_xmp".split()}
    seeds["tiff"] = tiff_seeds()
    seeds["jpeg"] = progressive_seeds()
    seeds["jpegscan"] = dict(seeds["jpeg"])
    for le in (True, False):
        x = exif_tiff(le)
        tag = "le" if le else "be"
        # meta_ifd's first byte: byte order (bit 0 clear: little endian), reader (bits 1-2), start
        # (bits 3-7): the IFD readers start at IFD0 (offset 8), App1 at its own header (0)
        bo = 0 if le else 1
        seeds["meta_ifd"][f"ifd-{tag}"] = bytes([bo | 0 << 1 | 8 << 3]) + x
        seeds["meta_ifd"][f"exif-{tag}"] = bytes([bo | 1 << 1 | 8 << 3]) + x
        seeds["meta_ifd"][f"gps-{tag}"] = bytes([bo | 2 << 1 | 8 << 3]) + x
        seeds["meta_ifd"][f"app1-{tag}"] = bytes([bo | 3 << 1]) + b"Exif\0\0" + x
        seeds["meta_jpeg"][f"exif-{tag}.jpg"] = jpeg_with([segment(0xFFE1, b"Exif\0\0" + x)])
    seeds["meta_jpeg"]["xmp.jpg"] = jpeg_with([segment(0xFFE1, XMP_NS + XMP)])
    seeds["meta_jpeg"]["both.jpg"] = jpeg_with([segment(0xFFE0, b"JFIF\0\x01\x02\x00\x00\x01\x00\x01\0\0"),
                                               segment(0xFFE1, b"Exif\0\0" + exif_tiff(True)),
                                               segment(0xFFE1, XMP_NS + XMP)])
    seeds["meta_xmp"]["packet.xmp"] = XMP
    seeds["meta_xmp"]["bare.xmp"] = XMP[XMP.index(b"<x:xmpmeta"):XMP.index(b"<?xpacket end")]
    seeds["meta_xmp"]["attrs.xmp"] = (b'<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">'
                                      b'<rdf:Description xmlns:tiff="http://ns.adobe.com/tiff/1.0/" '
                                      b'tiff:Orientation="6" tiff:Make="&lt;x&gt;"/></rdf:RDF>')
    text = b"The quick brown fox jumps over the lazy dog. " * 40
    for lvl in (0, 1, 6, 9):
        seeds["deflate"][f"text-l{lvl}"] = bytes([lvl]) + text
        seeds["deflate"][f"noise-l{lvl}"] = bytes([lvl]) + pixels(3000, lvl)
    seeds["deflate"]["runs"] = b"\x09" + b"\0" * 5000 + b"\xff" * 300
    for i, fmt in enumerate((0, 3, 7, 12, 20, 25, 31)):
        head = bytes([fmt, 15 + i, 9 + i, i & 15, 16 * i, i & 1, (i * 37) & 0xFF, 0, 80, 96, 200, i * 16])
        seeds["enc"][f"enc-{i}"] = head + pixels(64 + 32 * i, i)
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run([sys.executable, "-I", GEN_CORPUS, tmp], check=True, stdout=subprocess.DEVNULL)
        for name in sorted(os.listdir(tmp)):
            ext = name.rsplit(".", 1)[-1].lower()
            if ext in ("gif", "ico"):
                with open(os.path.join(tmp, name), "rb") as f:
                    seeds[ext][name] = f.read()
    for t, files in seeds.items():
        d = os.path.join(out, t)
        os.makedirs(d, exist_ok=True)
        for name, data in files.items():
            with open(os.path.join(d, name), "wb") as f:
                f.write(data)
        print(f"{t}: {len(files)} seeds")


if __name__ == "__main__":
    main()
