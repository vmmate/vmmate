#!/usr/bin/env python3
"""Compose the comparison sheet of the app-icon B "VM" iterations (scripts/build-icons.sh).

icon-sheet.py <renders dir> <sheet.png> <preview dir> <default id> <id>...

<renders dir>/<id>/ holds, rendered by build-icons.sh from the vector masters at each pixel size:
  d<px>.png / k<px>.png   the icon at <px> (Default / Dark rendition; 16 and 32 from the small master)
  r-<Rendition>.png       128 px in each system appearance
  mb18.png mb36.png       the menu-bar template at 1x and 2x (black + alpha)
Every image is pasted at 1:1 (no resampling), so the sheet shows the real pixels.
"""
import os
import sys

from PIL import Image, ImageDraw, ImageFont

SIZES = (16, 32, 64, 128, 256)
RENDS = ("Default", "Dark", "TintedLight", "TintedDark", "ClearLight", "ClearDark")
TITLES = {"b1": "b1  VM ligature", "b2": "b2  M holds V", "b3": "b3  vm lowercase",
          "g1": "g1  graphite (white VM)", "g2": "g2  silver (graphite VM)", "g3": "g3  etched glass"}
LIGHT, DARK = (236, 236, 239, 255), (30, 30, 34, 255)
INK_L, INK_D = (40, 40, 46, 255), (225, 225, 232, 255)


def font(n):
    try:
        return ImageFont.load_default(size=n)
    except TypeError:  # Pillow < 10.1
        return ImageFont.load_default()


F, FS = font(22), font(13)


def template(mb, ink):
    """A template image as the menu bar draws it: its alpha in the bar's ink colour."""
    out = Image.new("RGBA", mb.size, ink[:3] + (0,))
    out.putalpha(mb.getchannel("A"))
    return out


def size_row(img, y, d, prefix, bg, ink, bar, bar_ink):
    dr = ImageDraw.Draw(img)
    dr.rectangle((0, y, img.width, y + 300), fill=bg)
    x = 30
    for px in SIZES:
        im = Image.open(os.path.join(d, f"{prefix}{px}.png"))
        img.alpha_composite(im, (x, y + 20 + (256 - px)))
        dr.text((x, y + 294), f"{px}", fill=ink, font=FS, anchor="ls")
        x += px + 36
    # Menu-bar mock: a 24 pt bar at 1x and at 2x with the template mark and a clock-like label.
    for scale, name in ((1, "mb18.png"), (2, "mb36.png")):
        h = 24 * scale
        by = y + 60 + (0 if scale == 1 else 60)
        dr.rectangle((x, by, x + 160 * scale // 1, by + h), fill=bar)
        mb = template(Image.open(os.path.join(d, name)), bar_ink)
        img.alpha_composite(mb, (x + 10 * scale, by + (h - mb.height) // 2))
        dr.text((x + 40 * scale, by + h // 2), "12:00", fill=bar_ink, font=font(13 * scale), anchor="lm")
    dr.text((x, y + 294), "menu bar 1x / 2x", fill=ink, font=FS, anchor="ls")


def main():
    rdir, out, pdir, default, ids = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5:]
    width = 30 + sum(p + 36 for p in SIZES) + 360
    block = 60 + 300 + 300 + 200
    img = Image.new("RGBA", (width, 70 + block * len(ids)), (250, 250, 252, 255))
    dr = ImageDraw.Draw(img)
    dr.text((30, 44), f"vmmate app icon, VM letterforms: {' / '.join(ids)}, actual pixels (16/32 from the small master)", fill=INK_L, font=F, anchor="ls")
    y = 70
    for iid in ids:
        d = os.path.join(rdir, iid)
        t = TITLES.get(iid, iid) + ("   (default)" if iid == default else "")
        dr.text((30, y + 42), t, fill=INK_L, font=F, anchor="ls")
        size_row(img, y + 60, d, "d", LIGHT, INK_L, (246, 246, 246, 255), (0, 0, 0, 255))
        size_row(img, y + 360, d, "k", DARK, INK_D, (40, 40, 44, 255), (255, 255, 255, 255))
        x = 30
        for r in RENDS:
            bg = DARK if "Dark" in r else LIGHT
            dr.rectangle((x - 8, y + 668, x + 136, y + 846), fill=bg)
            img.alpha_composite(Image.open(os.path.join(d, f"r-{r}.png")), (x, y + 676))
            dr.text((x, y + 838), r, fill=INK_D if "Dark" in r else INK_L, font=FS, anchor="ls")
            x += 160
        y += block
    img.convert("RGB").save(out, optimize=True)
    # Per-iteration previews in the first round's format: 512 px with 64/32/16 beside it.
    for iid in ids:
        d = os.path.join(rdir, iid)
        p = Image.new("RGBA", (512 + 24 + 64 + 24, 512), (246, 245, 255, 255))
        p.alpha_composite(Image.open(os.path.join(d, "d512.png")), (0, 0))
        yy = 40
        for n in (64, 32, 16):
            p.alpha_composite(Image.open(os.path.join(d, f"d{n}.png")), (536 + (64 - n) // 2, yy))
            yy += n + 40
        p.save(os.path.join(pdir, f"preview-{iid}.png"))


if __name__ == "__main__":
    main()
