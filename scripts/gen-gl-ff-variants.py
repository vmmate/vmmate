#!/usr/bin/env python3 -I
"""Generates the vertex-attribute variant entry points (glVertex*, glColor*, glTexCoord*,
glMultiTexCoord*, glNormal*, glRect*) at the end of crates/vmmate-display/src/glcompat/ffapi.rs.
Usage: scripts/gen-gl-ff-variants.py  (prints the entries; paste them before the closing brace)."""
T = {"b": "i8", "s": "i16", "i": "i32", "f": "f32", "d": "f64", "ub": "u8", "us": "u16", "ui": "u32"}
out = []


def plain(t, x):  # non-normalized conversion
    return x if t == "f" else f"{x} as f32"


def norm(t, x):  # colour/normal conversion of the compatibility profile
    return {"f": x, "d": f"{x} as f32",
            "b": f"(2.0 * {x} as f32 + 1.0) / 255.0", "s": f"(2.0 * {x} as f32 + 1.0) / 65535.0",
            "i": f"((2.0 * {x} as f64 + 1.0) / 4294967295.0) as f32",
            "ub": f"{x} as f32 / 255.0", "us": f"{x} as f32 / 65535.0",
            "ui": f"({x} as f64 / 4294967295.0) as f32"}[t]


def fam(name, sizes, types, conv, defaults, cmd, pre_args=""):
    for n in sizes:
        for t in types:
            ty = T[t]
            args = ["x", "y", "z", "w"][:n]
            sig = ", ".join(([pre_args] if pre_args else []) + [f"{a}: {ty}" for a in args])
            vals = [conv(t, a) for a in args] + defaults[n:]
            out.append(f"    {name}{n}{t}({sig}) => |c| c.run({cmd([*vals])});")
            psig = ", ".join(([pre_args] if pre_args else []) + [f"v: *const {ty}"])
            vals = [conv(t, f"a[{k}]") for k in range(n)] + defaults[n:]
            out.append(f"    {name}{n}{t}v({psig}) => |c| {{ let Some(a) = read::<{ty}, {n}>(v) else {{ return }}; c.run({cmd([*vals])}) }};")


def four(v):
    return "[" + ", ".join(v) + "]"


fam("glVertex", [2, 3, 4], ["s", "i", "f", "d"], plain, ["0.0", "0.0", "0.0", "1.0"], lambda v: f"Cmd::Vertex({four(v)})")
fam("glColor", [3, 4], ["b", "s", "i", "f", "d", "ub", "us", "ui"], norm, ["0.0", "0.0", "0.0", "1.0"], lambda v: f"Cmd::Color({four(v)})")
fam("glTexCoord", [1, 2, 3, 4], ["s", "i", "f", "d"], plain, ["0.0", "0.0", "0.0", "1.0"], lambda v: f"Cmd::TexCoord(0, {four(v)})")
fam("glMultiTexCoord", [1, 2, 3, 4], ["s", "i", "f", "d"], plain, ["0.0", "0.0", "0.0", "1.0"],
    lambda v: f"Cmd::TexCoord(unit(target), {four(v)})", pre_args="target: GLenum")
fam("glNormal", [3], ["b", "s", "i", "f", "d"], norm, ["0.0", "0.0", "0.0"], lambda v: f"Cmd::Normal({four(v[:3])})")
for t in ["s", "i", "f", "d"]:
    ty = T[t]
    out.append(f"    glRect{t}(x1: {ty}, y1: {ty}, x2: {ty}, y2: {ty}) => |c| c.rect([{plain(t, 'x1')}, {plain(t, 'y1')}, {plain(t, 'x2')}, {plain(t, 'y2')}]);")
    out.append(f"    glRect{t}v(a: *const {ty}, b: *const {ty}) => |c| {{ let (Some(a), Some(b)) = (read::<{ty}, 2>(a), read::<{ty}, 2>(b)) else {{ return }}; "
               f"c.rect([{plain(t, 'a[0]')}, {plain(t, 'a[1]')}, {plain(t, 'b[0]')}, {plain(t, 'b[1]')}]) }};")
print("\n".join(out))
