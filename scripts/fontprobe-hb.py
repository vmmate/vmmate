#!/usr/bin/env python3 -I
"""Compare tests/engine/fontprobe.c outputs: Wine's gdi32 vs vmmate's per font, and
both against HarfBuzz (hb-shape) as a second oracle for the glyph sequences.
  scripts/fontprobe-hb.py WINE.txt RUST.txt FONTDIR
Prints, per font: runs, runs identical to Wine (glyphs+clusters+sva+advances+offsets), string
analyses identical, and runs whose glyph sequence equals HarfBuzz's for Wine and for vmmate."""
import os
import shutil
import subprocess
import sys

FILES = {"Noto Sans Arabic": "NotoSansArabic.ttf", "Amiri": "Amiri-Regular.ttf",
         "Noto Nastaliq Urdu": "NotoNastaliqUrdu.ttf", "Noto Serif Hebrew": "NotoSerifHebrew.ttf",
         "Noto Sans Devanagari": "NotoSansDevanagari.ttf", "Noto Sans Thai": "NotoSansThai.ttf",
         "Noto Sans Myanmar": "NotoSansMyanmar.ttf", "Padauk": "Padauk-Regular.ttf",
         "Noto Sans Khmer": "NotoSansKhmer.ttf", "Noto Sans CJK SC": "NotoSansCJKsc-Regular.otf",
         "Noto Color Emoji": "NotoColorEmoji.ttf", "WX1F Bomb": "WX1FBomb.ttf"}


def parse(path):
    """{font: [(kind, key, lines)]}: one entry per run ('run') and per string analysis ('ssa')."""
    out, font, cur = {}, None, None
    for line in open(path, errors="replace"):
        line = line.rstrip("\n")
        if line.startswith("font "):
            font = line[5:].split(" -")[0]
            out[font] = []
        elif font is None:
            continue
        elif line.startswith(" sample"):
            cur = None
        elif line.startswith("  hbrun"):
            cur = ["run", line, []]
            out[font].append(cur)
        elif line.startswith("  ssa"):
            cur = ["ssa", line, []]
            out[font].append(cur)
        elif cur is not None and line.startswith("  "):
            cur[2].append(line)
    return out


def hb(font_path, hbrun):
    p = hbrun.split()
    rtl = p[2] == "rtl=1"
    units = [int(x, 16) for x in p[p.index("text") + 1:]]
    cps = [ord(c) for c in b"".join(u.to_bytes(2, "little") for u in units).decode("utf-16-le", "replace")]
    r = subprocess.run(["hb-shape", font_path, "--unicodes=" + ",".join(f"U+{c:04X}" for c in cps),
                        "--no-positions", "--no-clusters", "--no-glyph-names",
                        f"--direction={'rtl' if rtl else 'ltr'}"], capture_output=True, text=True)
    s = r.stdout.strip().strip("[]")
    return [int(g) for g in s.split("|")] if s else []


def glyphs(lines):
    for l in lines:
        if l.startswith("  glyphs"):
            return [int(x, 16) for x in l.split()[1:]]
    return None


def main():
    wine, rust, fdir = parse(sys.argv[1]), parse(sys.argv[2]), os.path.expanduser(sys.argv[3])
    have_hb = shutil.which("hb-shape") is not None
    print(f"{'font':22} {'runs':>4} {'=wine':>6} {'ssa':>4} {'=wine':>6} {'wine=hb':>8} {'rust=hb':>8}")
    tot = [0, 0, 0, 0]
    for font, wr in wine.items():
        rr = rust.get(font, [])
        runs = [(w, r) for w, r in zip(wr, rr) if w[0] == "run"]
        ssas = [(w, r) for w, r in zip(wr, rr) if w[0] == "ssa"]
        same_runs = sum(w == r for w, r in runs)
        same_ssa = sum(w == r for w, r in ssas)
        whb = rhb = 0
        if have_hb and font in FILES:
            for w, r in runs:
                h = hb(os.path.join(fdir, FILES[font]), w[1])
                whb += glyphs(w[2]) == h
                rhb += glyphs(r[2]) == h
        print(f"{font:22} {len(runs):4} {same_runs:6} {len(ssas):4} {same_ssa:6} {whb:8} {rhb:8}")
        for w, r in runs + ssas:
            if w != r:
                print(f"   DIFF {w[1].strip()}")
                for a, b in zip(w[2], r[2]):
                    if a != b:
                        print(f"     wine:{a}\n     here:{b}")
                        break
        tot = [tot[0] + len(runs), tot[1] + same_runs, tot[2] + len(ssas), tot[3] + same_ssa]
    print(f"TOTAL runs {tot[1]}/{tot[0]} identical, string analyses {tot[3]}/{tot[2]} identical")


if __name__ == "__main__":
    main()
