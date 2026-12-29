#!/usr/bin/env python3
"""Generate the vector sources of app-icon variant B "VM" iterations (docs/designs/branding-v1.md,
"Variant B: VM iterations"). Run by hand after changing a parameter; the outputs are checked in:

  <id>.icon/        Icon Composer document (icon.json + Assets/*.svg): the macOS 26+ Liquid Glass app
                    icon (light, dark, tinted and clear appearances come from its layers), compiled
                    by actool into Assets.car and rendered per size by ictool for the .icns
  <id>-small.icon/  the same glyph drawn heavier and larger for the 16 and 32 px .icns sizes
  <id>-menubar.svg  the menu-bar template mark (18 pt, black + alpha)
  <id>-menubar.txt  the same mark as stroke paths for crates/vmmate-statusbar/src/app/icon.rs

Coordinates: the Icon Composer canvas is the full-bleed icon (1024 x 1024, the system applies the
squircle mask and the macOS 824-in-1024 grid). Strokes are round-capped centre lines (the "pane"
language of variant B: rounded translucent bars that tint each other where they overlap).
No third-party code, stdlib only.
"""
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
K = 0.5523  # cubic quarter-circle constant

BLUE = ("#86BEFF", "#4A84FF")
VIOLET = ("#DCBBFF", "#985FFF")
FROST = ("#FFFFFF", "#DCE2F4")


def arch(x, yb, yt, r):
    """An m arch as path commands: up the left side from the baseline, a half circle of radius r
    whose top is at yt, down to the baseline."""
    yc = yt + r
    return [("M", x, yb), ("L", x, yc),
            ("C", x, yc - K * r, x + r - K * r, yt, x + r, yt),
            ("C", x + r + K * r, yt, x + 2 * r, yc - K * r, x + 2 * r, yc),
            ("L", x + 2 * r, yb)]


def line(*pts):
    out = [("M",) + tuple(pts[0])]
    out += [("L",) + tuple(p) for p in pts[1:]]
    return out


# Each glyph: list of layers (top first), each {name, colors, opacity, strokes: [path commands]},
# plus the stroke width; all in a design box centred at (0, 0), scaled and centred on output.
def glyph_b1(small=False):
    """VM ligature: the V's right arm and the M's left leg meet in one top vertex."""
    hc, a, m = 364.0, 130.0, 310.0
    y0, y1 = -hc / 2, hc / 2
    ax, cx = -(2 * a + m) / 2, -(2 * a + m) / 2 + 2 * a
    bx, fx = ax + a, cx + m
    ev = y0 + 0.66 * hc
    # The violet arm lies over the M's first leg (the translucent pane overlap of variant B), so
    # the V stays whole and the shared vertex reads as one ligature.
    return 90.0, [
        dict(name="v-right", colors=VIOLET, opacity=0.86, strokes=[line((bx, y1), (cx, y0))]),
        dict(name="v-left", colors=BLUE, opacity=0.92, strokes=[line((ax, y0), (bx, y1))]),
        dict(name="m", colors=FROST, opacity=0.94,
             strokes=[line((cx, y1), (cx, y0), (cx + m / 2, ev), (fx, y0), (fx, y1))]),
    ]


def glyph_b2(small=False):
    """M holds V: a white M whose middle is variant B's blue/violet V, reaching the baseline."""
    hc, w = 400.0, 420.0
    y0, y1 = -hc / 2, hc / 2
    xl, xr = -w / 2, w / 2
    vy = y0 + 0.86 * hc
    return 100.0, [
        dict(name="v-right", colors=VIOLET, opacity=0.86, strokes=[line((0.0, vy), (xr, y0))]),
        dict(name="v-left", colors=BLUE, opacity=0.92, strokes=[line((xl, y0), (0.0, vy))]),
        dict(name="legs", colors=FROST, opacity=0.94,
             strokes=[line((xl, y1), (xl, y0)), line((xr, y0), (xr, y1))]),
    ]


def glyph_b3(small=False):
    """vm lowercase, like the wordmark: the pane v, then a geometric m of two arches."""
    hx, a, r, gap = (300.0, 100.0, 72.0, 108.0) if not small else (300.0, 96.0, 80.0, 104.0)
    total = 2 * a + gap + 4 * r
    x0 = -total / 2
    yt, yb = -hx / 2, hx / 2
    cx = x0 + 2 * a
    xs = cx + gap
    return 88.0, [
        dict(name="m", colors=FROST, opacity=0.94,
             strokes=[arch(xs, yb, yt, r), arch(xs + 2 * r, yb, yt, r)]),
        dict(name="v-right", colors=VIOLET, opacity=0.88, strokes=[line((x0 + a, yb), (cx, yt))]),
        dict(name="v-left", colors=BLUE, opacity=0.92, strokes=[line((x0, yt), (x0 + a, yb))]),
    ]


GLYPHS = {"b1": glyph_b1, "b2": glyph_b2, "b3": glyph_b3,
          "g1": glyph_b1, "g2": glyph_b1, "g3": glyph_b1}
TITLES = {"b1": "VM ligature", "b2": "M holds V", "b3": "vm lowercase",
          "g1": "graphite", "g2": "silver", "g3": "etched glass"}

GRAPHITE_FILL = ("0.23529,0.25490,0.31373", "0.07843,0.08627,0.11373")
# Grayscale round (decided 2026-11-03: monochrome palette): b1's ligature,
# recoloured. Per id: background fill (top, bottom sRGB), per-layer (colors, opacity), group
# translucency, and whether tinted/clear turn every layer white.
STYLES = {
    # White VM on a neutral graphite gradient: the V panes in two silvers so the overlap still shows.
    "g1": dict(fill=("0.22745,0.22745,0.23922", "0.06667,0.06667,0.07451"), translucency=0.35,
               layers={"v-left": (("#EDEDF0", "#A7A8AD"), 0.92), "v-right": (("#FFFFFF", "#C4C5CA"), 0.80),
                       "m": (("#FFFFFF", "#D9DADE"), 0.96)}),
    # Graphite VM on a brushed-silver gradient: the light icon, the pro-tool look.
    "g2": dict(fill=("0.96078,0.96078,0.96863", "0.74902,0.75294,0.77255"), translucency=0.25,
               dark_light_letters=True,
               layers={"v-left": (("#55565C", "#1F2023"), 0.92), "v-right": (("#7A7B81", "#34353A"), 0.82),
                       "m": (("#303135", "#0C0C0E"), 0.96)}),
    # Etched glass: white VM at low opacity on charcoal, the glass edges carry the letters.
    "g3": dict(fill=("0.32157,0.32549,0.34118", "0.12549,0.12941,0.13725"), translucency=0.6,
               dark_opacity=1.5,
               layers={"v-left": (("#FFFFFF", "#E6E6EA"), 0.50), "v-right": (("#FFFFFF", "#E6E6EA"), 0.42),
                       "m": (("#FFFFFF", "#F0F0F2"), 0.62)}),
}


def restyle(iid, layers):
    st = STYLES.get(iid)
    if not st:
        return layers
    return [dict(L, colors=st["layers"][L["name"]][0], opacity=st["layers"][L["name"]][1])
            for L in layers]


def xform(cmds, k, ox, oy):
    out = []
    for c in cmds:
        vals = c[1:]
        out.append((c[0],) + tuple(v * k + (ox if i % 2 == 0 else oy) for i, v in enumerate(vals)))
    return out


def d_attr(cmds, prec=2):
    f = lambda v: f"{v:.{prec}f}".rstrip("0").rstrip(".")
    return " ".join(c[0] + " ".join(f(v) for v in c[1:]) for c in cmds)


def bbox(layers, s):
    xs, ys = [], []
    for L in layers:
        for st in L["strokes"]:
            for c in st:
                xs += list(c[1::2])
                ys += list(c[2::2])
    return min(xs) - s / 2, min(ys) - s / 2, max(xs) + s / 2, max(ys) + s / 2


def layer_svg(L, s, k, ox, oy, gid):
    g0, g1 = L["colors"]
    paths = "".join(
        f'<path d="{d_attr(xform(st, k, ox, oy))}" fill="none" stroke="url(#{gid})" '
        f'stroke-width="{s * k:.2f}" stroke-linecap="round" stroke-linejoin="round"/>'
        for st in L["strokes"])
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">'
            f'<defs><linearGradient id="{gid}" x1="0" y1="0" x2="0" y2="1">'
            f'<stop offset="0" stop-color="{g0}"/><stop offset="1" stop-color="{g1}"/></linearGradient></defs>'
            f'{paths}</svg>\n')


def write_icon(path, layers, s, scale, stroke_mul, title, iid="b1"):
    """Icon Composer document: graphite gradient fill, one glass group, one layer per pane."""
    s2 = s * stroke_mul
    # Grow the glyph by `scale` but keep it optically centred (a hair above centre: the glass
    # shadow sits below it).
    k = scale
    x0, y0, x1, y1 = bbox(layers, s2)
    ox = 512 - (x0 + x1) / 2 * k
    oy = 506 - (y0 + y1) / 2 * k
    os.makedirs(os.path.join(path, "Assets"), exist_ok=True)
    for f in os.listdir(os.path.join(path, "Assets")):
        os.remove(os.path.join(path, "Assets", f))
    jl = []
    for L in layers:
        name = f'{L["name"]}.svg'
        with open(os.path.join(path, "Assets", name), "w") as fh:
            fh.write(layer_svg(L, s2, k, ox, oy, "g"))
        lj = {"image-name": name, "name": L["name"], "glass": True, "opacity": L["opacity"]}
        st = STYLES.get(iid)
        if st:
            # Tinted and clear map luminance: every letter turns white there (dark letters on a
            # tinted fill would vanish), the V panes a touch translucent so the overlap stays.
            white = {"solid": "extended-gray:1.00000,1.00000"}
            lj["fill-specializations"] = [{"appearance": "tinted", "value": white}]
            lj["opacity-specializations"] = [
                {"value": L["opacity"]},
                {"appearance": "tinted", "value": 0.96 if L["name"] == "m" else 0.84}]
            # Dark appearance: the system swaps the fill for near-black, so dark letters (g2)
            # turn light grey and faint etched letters (g3) gain opacity.
            if st.get("dark_light_letters"):
                lj["fill-specializations"].append(
                    {"appearance": "dark", "value": {"solid": "extended-gray:0.90000,1.00000"}})
            if st.get("dark_opacity"):
                lj["opacity-specializations"].append(
                    {"appearance": "dark", "value": min(1.0, L["opacity"] * st["dark_opacity"])})
            del lj["opacity"]
        elif L["colors"] != FROST:
            # Tinted and clear appearances map luminance: the blue/violet panes would sink to a
            # third of the white m's brightness there, so they turn white (slightly translucent,
            # the overlap still shows) and the letters keep equal weight.
            lj["fill-specializations"] = [
                {"appearance": "tinted", "value": {"solid": "extended-gray:1.00000,1.00000"}}]
            lj["opacity-specializations"] = [{"value": L["opacity"]},
                                             {"appearance": "tinted", "value": 0.86}]
            del lj["opacity"]
        jl.append(lj)
    doc = {
        "fill": {"linear-gradient": [f"srgb:{c},1.00000" for c in
                                     STYLES.get(iid, {}).get("fill", GRAPHITE_FILL)]},
        "groups": [{
            "layers": jl,
            "shadow": {"kind": "neutral", "opacity": 0.5},
            "translucency": {"enabled": True,
                             "value": STYLES.get(iid, {}).get("translucency", 0.35)},
        }],
        "supported-platforms": {"squares": ["macOS"]},
    }
    with open(os.path.join(path, "icon.json"), "w") as fh:
        json.dump(doc, fh, indent=2)
        fh.write("\n")


def menubar(layers, s, iid):
    """18 x 18 pt template mark: the glyph fitted into a 16 x 12 pt box, strokes 1.6 pt (polish:
    the icon's proportional 2.2 pt closed the M's counters at 1x, where the menu bar is 1 px per
    pt; below 1.5 pt the strokes break up), union of all panes in black."""
    sw = 1.6
    # Recompute the fit with the final stroke so caps stay inside the 18 pt box.
    xc0, yc0, xc1, yc1 = bbox(layers, 0)
    k = min((16.4 - sw) / (xc1 - xc0), (13.0 - sw) / (yc1 - yc0))
    ox = 9 - (xc0 + xc1) / 2 * k
    oy = 9 - (yc0 + yc1) / 2 * k
    strokes = [xform(st, k, ox, oy) for L in layers for st in L["strokes"]]
    svg = ['<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 18 18" width="18" height="18">',
           f'  <!-- vmmate menu-bar mark, variant {iid} ({TITLES[iid]}): template image, black + alpha;'
           ' generated by gen.py, drawn by crates/vmmate-statusbar/src/app/icon.rs from '
           f'{iid}-menubar.txt -->']
    for st in strokes:
        svg.append(f'  <path d="{d_attr(st, 3)}" fill="none" stroke="#000" stroke-width="{sw:.3f}" '
                   'stroke-linecap="round" stroke-linejoin="round"/>')
    svg.append("</svg>")
    with open(os.path.join(HERE, f"{iid}-menubar.svg"), "w") as fh:
        fh.write("\n".join(svg) + "\n")
    # Text form for icon.rs: one stroke per line, "w <width> M x y L x y C x1 y1 x2 y2 x y ...",
    # SVG coordinates (y down) in the 18 pt grid.
    with open(os.path.join(HERE, f"{iid}-menubar.txt"), "w") as fh:
        fh.write(f"# vmmate menu-bar mark {iid} ({TITLES[iid]}), 18 pt grid, y down; gen.py\n")
        for st in strokes:
            fh.write(f"w {sw:.3f} " + " ".join(c[0] + " " + " ".join(f"{v:.3f}" for v in c[1:])
                                              for c in st) + "\n")


def main(ids):
    for iid in ids:
        s, layers = GLYPHS[iid]()
        layers = restyle(iid, layers)
        write_icon(os.path.join(HERE, f"{iid}.icon"), layers, s, 1.0, 1.0, TITLES[iid], iid)
        # Small sizes (16 and 32 px): the glyph 12 % larger and strokes 15 % heavier, counters kept
        # open (the m arches widen), the way Apple draws its own small icons: fewer, heavier marks.
        ss, sl = GLYPHS[iid](small=True)
        write_icon(os.path.join(HERE, f"{iid}-small.icon"), restyle(iid, sl), ss, 1.12, 1.15,
                   TITLES[iid], iid)
        menubar(layers, s, iid)


if __name__ == "__main__":
    main(sys.argv[1:] or sorted(GLYPHS))
