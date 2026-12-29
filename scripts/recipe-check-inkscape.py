#!/usr/bin/env python3 -I
"""recipe-check-inkscape: the input maker and the independent checker of docs/agents/recipe-v1.md
(an SVG drawing exported to PNG by Inkscape inside a vmmate environment, driven through MCP).

The checker never runs Inkscape or vmmate: it reads the recipe's own SVG (flat rectangles and one
circle, no text, no gradients, so every renderer fills the same interior pixels) and the PNG the
agent collected, decodes the PNG with the standard library and checks, for every shape, pixels well
inside it (every pixel 3 px or more from any edge, so anti-aliasing never touches them) against the
shape's fill, and every pixel of the transparent margin around the shapes. A copied or stale PNG fails: the colours come from a
seed the agent picks per run.

  recipe-check-inkscape.py make-input --seed N --out drawing.svg
        write the recipe's input drawing for seed N (any integer); prints {"svg", "sha256", "seed"}
  recipe-check-inkscape.py check --svg drawing.svg --png drawing.png [--json verdict.json]
        print the verdict as JSON ({"ok", "checks", "failures", "png": {...}}); exit 0 only if ok
  recipe-check-inkscape.py --selftest
        render inputs with a reference rasteriser and check them; then check that broken outputs
        (a wrong colour, size, missing alpha, an interlaced, truncated or corrupted PNG, a foreign SVG)
        are refused with the stated reason

Stdlib only. Limits: PNG at most 16384 x 16384 and 256 MiB decoded; bit depth 8 or 16 for colour
types 0, 2, 4, 6 and 1, 2, 4, 8 for palette (3); interlaced PNGs are refused (Inkscape writes none).
"""
import hashlib
import json
import os
import random
import struct
import sys
import tempfile
import xml.etree.ElementTree as ET
import zlib

MARK = "vmmate-recipe-v1"
W, H, MARGIN = 240, 160, 8
INSET = 3
TOL = 2
MAX_SIDE = 16384
MAX_RAW = 256 << 20
SVG_NS = "http://www.w3.org/2000/svg"


class Bad(Exception):
    pass


def shapes_for(seed):
    """The drawing for a seed: four quadrant rectangles inside the margin and a circle over them,
    five distinct opaque colours."""
    rnd = random.Random(int(seed))
    cols = []
    while len(cols) < 5:
        c = tuple(rnd.randrange(0, 256) for _ in range(3))
        if all(max(abs(a - b) for a, b in zip(c, o)) >= 48 for o in cols):
            cols.append(c)
    qw, qh = (W - 2 * MARGIN) // 2, (H - 2 * MARGIN) // 2
    rects = [(MARGIN + i * qw, MARGIN + j * qh, qw, qh, cols[2 * j + i]) for j in (0, 1) for i in (0, 1)]
    cx, cy = W // 2 + rnd.randrange(-16, 17), H // 2 + rnd.randrange(-12, 13)
    return rects, (cx, cy, 24, cols[4])


def svg_text(seed):
    rects, (cx, cy, r, cc) = shapes_for(seed)
    hexc = lambda c: "#%02x%02x%02x" % c  # noqa: E731
    lines = [f'<svg xmlns="{SVG_NS}" width="{W}" height="{H}" viewBox="0 0 {W} {H}" '
             f'data-recipe="{MARK}" data-seed="{int(seed)}">']
    lines += [f'  <rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{hexc(c)}"/>' for x, y, w, h, c in rects]
    lines.append(f'  <circle cx="{cx}" cy="{cy}" r="{r}" fill="{hexc(cc)}"/>')
    lines.append("</svg>")
    return "\n".join(lines) + "\n"


def _colour(s):
    s = (s or "").strip()
    if len(s) != 7 or s[0] != "#":
        raise Bad(f"fill {s!r} is not #rrggbb")
    try:
        return tuple(int(s[i:i + 2], 16) for i in (1, 3, 5))
    except ValueError:
        raise Bad(f"fill {s!r} is not #rrggbb") from None


def _num(e, k):
    try:
        v = float(e.get(k))
    except (TypeError, ValueError):
        raise Bad(f"<{e.tag.split('}')[-1]}> {k}={e.get(k)!r} is not a number") from None
    if v != int(v) or not 0 <= v <= MAX_SIDE:
        raise Bad(f"<{e.tag.split('}')[-1]}> {k}={e.get(k)!r} is not a whole number of pixels")
    return int(v)


def read_svg(path):
    """(width, height, rects, circle) of a recipe-v1 drawing; anything else is refused."""
    if os.path.getsize(path) > 1 << 20:
        raise Bad(f"{path}: larger than 1 MiB, not a recipe-v1 drawing")
    try:
        root = ET.parse(path).getroot()
    except ET.ParseError as e:
        raise Bad(f"{path}: not XML ({e})") from None
    if root.tag != f"{{{SVG_NS}}}svg" or root.get("data-recipe") != MARK:
        raise Bad(f"{path}: not a {MARK} drawing (make it with make-input)")
    w, h = _num(root, "width"), _num(root, "height")
    if not (0 < w and 0 < h) or root.get("viewBox") != f"0 0 {w} {h}":
        raise Bad(f"{path}: size {w}x{h} or viewBox {root.get('viewBox')!r} is not '0 0 {w} {h}'")
    rects, circle = [], None
    for e in root:
        tag = e.tag.split("}")[-1]
        if tag == "rect":
            r = (_num(e, "x"), _num(e, "y"), _num(e, "width"), _num(e, "height"), _colour(e.get("fill")))
            if r[0] + r[2] > w or r[1] + r[3] > h or min(r[2], r[3]) <= 2 * INSET + 1:
                raise Bad(f"{path}: rect {r[:4]} is outside the page or too small")
            rects.append(r)
        elif tag == "circle" and circle is None:
            circle = (_num(e, "cx"), _num(e, "cy"), _num(e, "r"), _colour(e.get("fill")))
            cx, cy, r = circle[:3]
            if r <= INSET + 1 or cx - r < 0 or cy - r < 0 or cx + r > w or cy + r > h:
                raise Bad(f"{path}: circle {circle[:3]} is outside the page or too small")
        else:
            raise Bad(f"{path}: unexpected <{tag}> in a {MARK} drawing")
    if len(rects) != 4 or circle is None:
        raise Bad(f"{path}: a {MARK} drawing has 4 rectangles and 1 circle")
    return w, h, rects, circle


def _paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    return b if pb <= pc else c


def _chunks(data):
    pos = 8
    while pos < len(data):
        if pos + 8 > len(data):
            raise Bad("truncated PNG (chunk header)")
        n, typ = struct.unpack(">I4s", data[pos:pos + 8])
        if pos + 12 + n > len(data):
            raise Bad(f"truncated PNG (chunk {typ!r})")
        body = data[pos + 8:pos + 8 + n]
        (crc,) = struct.unpack(">I", data[pos + 8 + n:pos + 12 + n])
        if zlib.crc32(typ + body) & 0xFFFFFFFF != crc:
            raise Bad(f"PNG chunk {typ!r} fails its CRC")
        pos += 12 + n
        yield typ, body
        if typ == b"IEND":
            return
    raise Bad("truncated PNG (no IEND)")


def decode_png(data):
    """{width, height, colour_type, bit_depth, alpha, px} with px[y][x] = (r, g, b, a) in 8 bits."""
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise Bad("not a PNG (signature)")
    ihdr, plte, trns, idat = None, None, None, []
    for typ, body in _chunks(data):
        if typ == b"IHDR":
            if len(body) != 13:
                raise Bad("PNG IHDR has the wrong length")
            ihdr = struct.unpack(">IIBBBBB", body)
        elif typ == b"PLTE":
            plte = [tuple(body[i:i + 3]) for i in range(0, len(body) - len(body) % 3, 3)]
        elif typ == b"tRNS":
            trns = body
        elif typ == b"IDAT":
            idat.append(body)
    if ihdr is None:
        raise Bad("PNG without IHDR")
    w, h, depth, ct, comp, flt, lace = ihdr
    if not (0 < w <= MAX_SIDE and 0 < h <= MAX_SIDE):
        raise Bad(f"PNG size {w}x{h} out of range")
    if comp or flt:
        raise Bad("PNG compression or filter method is not 0")
    if lace:
        raise Bad("interlaced PNG (Adam7) is not read by this checker")
    if depth not in {0: (8, 16), 2: (8, 16), 3: (1, 2, 4, 8), 4: (8, 16), 6: (8, 16)}.get(ct, ()):
        raise Bad(f"PNG colour type {ct} with bit depth {depth} is not read by this checker")
    if ct == 3 and not plte:
        raise Bad("palette PNG without PLTE")
    chans = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[ct]
    stride = (w * chans * depth + 7) // 8
    bpp = max(1, chans * depth // 8)
    want = h * (stride + 1)
    if want > MAX_RAW:
        raise Bad(f"PNG of {want} decoded bytes is over the checker's limit")
    try:
        raw = zlib.decompressobj().decompress(b"".join(idat), want + 1)
    except zlib.error as e:
        raise Bad(f"PNG image data does not inflate ({e})") from None
    if len(raw) != want:
        raise Bad(f"PNG image data is {len(raw)} bytes, {want} expected")
    rows, prev = [], bytearray(stride)
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        if f > 4:
            raise Bad(f"PNG row {y} has filter type {f}")
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b, c = prev[i], (prev[i - bpp] if i >= bpp else 0)
            line[i] = (line[i] + (0, a, b, (a + b) >> 1, _paeth(a, b, c))[f]) & 0xFF
        rows.append(line)
        prev = line
    tkey = None
    if trns is not None and ct == 0 and len(trns) >= 2:
        tkey = struct.unpack(">H", trns[:2])[0]
    elif trns is not None and ct == 2 and len(trns) >= 6:
        tkey = struct.unpack(">HHH", trns[:6])
    px = []
    for line in rows:
        if depth < 8:
            per, mask = 8 // depth, (1 << depth) - 1
            vals = [(line[x // per] >> (8 - depth * (x % per + 1))) & mask for x in range(w)]
        elif depth == 8:
            vals = list(line)
        else:
            vals = [line[i] << 8 | line[i + 1] for i in range(0, len(line), 2)]
        out = []
        for x in range(w):
            s = vals[x * chans:(x + 1) * chans]
            s8 = [v >> 8 for v in s] if depth == 16 else s
            if ct == 3:
                i = s[0]
                if i >= len(plte):
                    raise Bad(f"palette index {i} past the palette")
                out.append((*plte[i], trns[i] if trns is not None and i < len(trns) else 255))
            elif ct == 0:
                out.append((s8[0], s8[0], s8[0], 0 if tkey == s[0] else 255))
            elif ct == 2:
                out.append((*s8, 0 if tkey == tuple(s) else 255))
            elif ct == 4:
                out.append((s8[0], s8[0], s8[0], s8[1]))
            else:
                out.append(tuple(s8))
        px.append(out)
    return {"width": w, "height": h, "colour_type": ct, "bit_depth": depth,
            "alpha": ct in (4, 6) or trns is not None, "px": px}


def sample_points(w, h, rects, circle):
    """(label, x, y, expected rgba or None for transparent) of every pixel the verdict reads: all of
    them except a band of INSET + 1 px around each shape's edge, where renderers anti-alias."""
    cx, cy, r, cc = circle
    pts = []
    for y in range(h):
        for x in range(w):
            d = ((x + 0.5 - cx) ** 2 + (y + 0.5 - cy) ** 2) ** 0.5
            if d <= r - INSET - 1:
                pts.append(("circle", x, y, (*cc, 255)))
                continue
            if d <= r + INSET + 1:
                continue
            label = "margin"
            for k, (x0, y0, rw, rh, c) in enumerate(rects):
                if x0 - INSET <= x < x0 + rw + INSET and y0 - INSET <= y < y0 + rh + INSET:
                    inner = x0 + INSET <= x < x0 + rw - INSET and y0 + INSET <= y < y0 + rh - INSET
                    label = (f"rect{k}", (*c, 255)) if inner else None
                    break
            if label == "margin":
                pts.append(("margin", x, y, None))
            elif label:
                pts.append((label[0], x, y, label[1]))
    return pts


def check(svg_path, png_path):
    v = {"ok": False, "checks": 0, "failures": [], "svg": svg_path, "png": {"path": png_path}}
    try:
        w, h, rects, circle = read_svg(svg_path)
        with open(png_path, "rb") as f:
            data = f.read(MAX_RAW + 1)
        v["png"].update(bytes=len(data), sha256=hashlib.sha256(data).hexdigest())
        img = decode_png(data)
        v["png"].update({k: img[k] for k in ("width", "height", "colour_type", "bit_depth", "alpha")})
        if (img["width"], img["height"]) != (w, h):
            raise Bad(f"PNG is {img['width']}x{img['height']}, the drawing is {w}x{h} at 96 dpi "
                      "(export with --export-dpi=96 --export-area-page)")
        if not img["alpha"]:
            raise Bad("PNG has no alpha: the margin cannot be checked (export with --export-background-opacity=0)")
    except (Bad, OSError) as e:
        v["failures"].append(str(e))
        return v
    for label, x, y, want in sample_points(w, h, rects, circle):
        got = img["px"][y][x]
        v["checks"] += 1
        if want is None:
            if got[3] > TOL:
                v["failures"].append(f"{label} pixel ({x},{y}) is {got}, transparent expected")
        elif max(abs(a - b) for a, b in zip(got, want)) > TOL:
            v["failures"].append(f"{label} pixel ({x},{y}) is {got}, {want} expected")
    v["failed_pixels"] = len(v["failures"])
    v["failures"] = v["failures"][:20]
    v["ok"] = not v["failures"]
    return v


# ---- selftest: a reference rasteriser and PNG writers (no anti-aliasing; pixel centres) ----

def render(svg_path):
    w, h, rects, (cx, cy, r, cc) = read_svg(svg_path)
    px = [[(0, 0, 0, 0)] * w for _ in range(h)]
    for x0, y0, rw, rh, c in rects:
        for y in range(y0, y0 + rh):
            for x in range(x0, x0 + rw):
                px[y][x] = (*c, 255)
    for y in range(h):
        for x in range(w):
            if (x + 0.5 - cx) ** 2 + (y + 0.5 - cy) ** 2 <= r * r:
                px[y][x] = (*cc, 255)
    return px


def _chunk(t, b):
    return struct.pack(">I", len(b)) + t + b + struct.pack(">I", zlib.crc32(t + b) & 0xFFFFFFFF)


def png_bytes(px, ct=6, depth=8, interlace=0):
    raw, prev = bytearray(), None
    bpp = {6: 4, 2: 3, 4: 2, 0: 1}[ct] * depth // 8
    for y, row in enumerate(px):
        line = bytearray()
        for p in row:
            for v in {6: p, 2: p[:3], 4: (p[0], p[3]), 0: (p[0],)}[ct]:
                line += bytes([v, v]) if depth == 16 else bytes([v])
        f = y % 5
        enc = bytearray(len(line))
        for i in range(len(line)):
            a = line[i - bpp] if i >= bpp else 0
            b = prev[i] if prev else 0
            c = prev[i - bpp] if prev and i >= bpp else 0
            enc[i] = (line[i] - (0, a, b, (a + b) >> 1, _paeth(a, b, c))[f]) & 0xFF
        raw += bytes([f]) + enc
        prev = line
    h, w = len(px), len(px[0])
    return (b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, depth, ct, 0, 0, interlace))
            + _chunk(b"IDAT", zlib.compress(bytes(raw))) + _chunk(b"IEND", b""))


def palette_png(px):
    cols = sorted({p for row in px for p in row})
    idx = {c: i for i, c in enumerate(cols)}
    h, w = len(px), len(px[0])
    raw = b"".join(b"\x00" + bytes(idx[p] for p in row) for row in px)
    return (b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 3, 0, 0, 0))
            + _chunk(b"PLTE", b"".join(bytes(c[:3]) for c in cols)) + _chunk(b"tRNS", bytes(c[3] for c in cols))
            + _chunk(b"IDAT", zlib.compress(raw)) + _chunk(b"IEND", b""))


def selftest():
    d = tempfile.mkdtemp(prefix="recipe-check-selftest.")
    n = 0

    def write(name, data):
        p = os.path.join(d, name)
        with open(p, "wb" if isinstance(data, bytes) else "w") as f:
            f.write(data)
        return p

    def expect(svg, png, ok, why=""):
        nonlocal n
        v = check(svg, png)
        if v["ok"] != ok or (why and not any(why in f for f in v["failures"])):
            raise SystemExit(f"selftest FAIL: {os.path.basename(png)} ok={v['ok']} failures={v['failures']} "
                             f"(expected ok={ok} {why!r})")
        if ok and v["checks"] < W * H // 2:
            raise SystemExit(f"selftest FAIL: only {v['checks']} pixels checked")
        n += 1

    for seed in (0, 7, 991137):
        if svg_text(seed) != svg_text(seed):
            raise SystemExit("selftest FAIL: make-input is not deterministic")
        svg = write(f"in-{seed}.svg", svg_text(seed))
        px = render(svg)
        expect(svg, write(f"ok-{seed}.png", png_bytes(px)), True)
        expect(svg, write(f"ok16-{seed}.png", png_bytes(px, depth=16)), True)
        expect(svg, write(f"ok-pal-{seed}.png", palette_png(px)), True)
        grey = [[(p[0], p[0], p[0], p[3]) for p in row] for row in px]
        expect(svg, write(f"grey-{seed}.png", png_bytes(grey, ct=4)), False, "expected")
    svg = os.path.join(d, "in-7.svg")
    px = render(svg)
    expect(write("in-8.svg", svg_text(8)), os.path.join(d, "ok-7.png"), False, "expected")
    bad = [row[:] for row in px]
    x0, y0, rw, rh, _ = read_svg(svg)[2][0]
    bad[y0 + INSET][x0 + INSET] = (1, 2, 3, 255)
    expect(svg, write("wrong-colour.png", png_bytes(bad)), False, "rect0 pixel")
    one = [row[:] for row in px]
    one[y0 + 17][x0 + 23] = (one[y0 + 17][x0 + 23][0] ^ 0x80, *one[y0 + 17][x0 + 23][1:])
    expect(svg, write("one-pixel.png", png_bytes(one)), False, f"({x0 + 23},{y0 + 17})")
    stray = [row[:] for row in px]
    stray[1][W // 3] = (0, 0, 0, 255)
    expect(svg, write("stray.png", png_bytes(stray)), False, "transparent expected")
    opaque = [[p if p[3] else (255, 255, 255, 255) for p in row] for row in px]
    expect(svg, write("white-bg.png", png_bytes(opaque)), False, "transparent expected")
    expect(svg, write("no-alpha.png", png_bytes(px, ct=2)), False, "no alpha")
    expect(svg, write("small.png", png_bytes([row[:-1] for row in px])), False, "at 96 dpi")
    expect(svg, write("lace.png", png_bytes(px, interlace=1)), False, "interlaced")
    good = png_bytes(px)
    expect(svg, write("trunc.png", good[:len(good) // 2]), False, "truncated")
    flip = bytearray(good)
    flip[40] ^= 0xFF
    expect(svg, write("crc.png", bytes(flip)), False, "CRC")
    expect(svg, write("jpeg.png", b"\xff\xd8\xff\xe0" + b"\0" * 64), False, "not a PNG")
    expect(svg, os.path.join(d, "missing.png"), False, "No such file")
    foreign = write("foreign.svg", f'<svg xmlns="{SVG_NS}" width="10" height="10" viewBox="0 0 10 10"/>')
    expect(foreign, os.path.join(d, "ok-7.png"), False, "not a vmmate-recipe-v1 drawing")
    extra = write("extra.svg", svg_text(7).replace("</svg>", '  <text x="1" y="1">hi</text>\n</svg>'))
    expect(extra, os.path.join(d, "ok-7.png"), False, "unexpected <text>")
    big = bytearray(png_bytes([[(0, 0, 0, 0)]]))
    big[16:24] = struct.pack(">II", MAX_SIDE, MAX_SIDE)
    big[29:33] = struct.pack(">I", zlib.crc32(bytes(big[12:29])) & 0xFFFFFFFF)
    expect(svg, write("bomb.png", bytes(big)), False, "bytes")
    for name in os.listdir(d):
        os.remove(os.path.join(d, name))
    os.rmdir(d)
    print(f"recipe-check-inkscape selftest: {n} cases OK")


def main(argv):
    if argv == ["--selftest"]:
        selftest()
        return 0
    cmd, opts = (argv[0], argv[1:]) if argv else ("", [])
    args = dict(zip(opts[::2], opts[1::2])) if len(opts) % 2 == 0 else {}
    if cmd == "make-input" and set(args) == {"--seed", "--out"}:
        try:
            seed = int(args["--seed"])
        except ValueError:
            print("--seed takes an integer", file=sys.stderr)
            return 2
        text = svg_text(seed)
        with open(args["--out"], "w") as f:
            f.write(text)
        print(json.dumps({"svg": os.path.abspath(args["--out"]), "seed": seed,
                          "sha256": hashlib.sha256(text.encode()).hexdigest()}))
        return 0
    if cmd == "check" and {"--svg", "--png"} <= set(args) <= {"--svg", "--png", "--json"}:
        v = check(args["--svg"], args["--png"])
        out = json.dumps(v, indent=1)
        if "--json" in args:
            with open(args["--json"], "w") as f:
                f.write(out + "\n")
        print(out)
        return 0 if v["ok"] else 1
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
