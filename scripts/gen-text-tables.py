#!/usr/bin/env python3 -I
"""Generates vmmate-text's data tables from Wine's Uniscribe sources.

  scripts/gen-text-tables.py [--src WINE_SRC] [--check]

Writes crates/vmmate-text/src/tables/:
- script_data.rs: Wine's script enumeration (enum usp10_script), the character ranges
  (script_ranges) and the per-script analysis/properties/OpenType tag/fallback font
  (scriptInformation), from dlls/gdi32/uniscribe/{usp10_internal.h,usp10.c};
- bidi_data.rs, linebreak_data.rs: Wine's bidi_direction_table, bidi_bracket_table,
  wine_mirror_map (direction.c, bracket.c, mirror.c) and wine_linebreak_table (linebreak.c),
  re-packed from Wine's three/four-level tries into two-stage tables (64-entry blocks, deduplicated)
  over the BMP, the only range Wine looks them up with (WCHAR arguments). Every BMP value is
  checked against Wine's own lookup (get_table_entry_16/32) while generating.
The data is Wine's (LGPL-2.1-or-later), and so are the generated files. --check: fail if any file
is stale. WINE_SRC defaults to the reference build tree, else (a Linux pre-gate machine) the pristine
CrossOver tree scripts/engine-patch-check.sh unpacks; no engine patch touches dlls/gdi32/uniscribe.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = next((s for s in map(os.path.expanduser, ("~/.vmmate/wine-ref/cx/sources/wine",
                                                  "~/.vmmate/cache/cx-sources-26.3.0-pristine/wine"))
            if os.path.isdir(s)), os.path.expanduser("~/.vmmate/wine-ref/cx/sources/wine"))
TABLES = os.path.join(ROOT, "crates/vmmate-text/src/tables")

# winnt.h / wingdi.h values of the macros the tables use
LANG = {"LANG_NEUTRAL": 0x00, "LANG_ARABIC": 0x01, "LANG_ARMENIAN": 0x2b, "LANG_BENGALI": 0x45,
        "LANG_DIVEHI": 0x65, "LANG_ENGLISH": 0x09, "LANG_FARSI": 0x29, "LANG_PERSIAN": 0x29,
        "LANG_GEORGIAN": 0x37, "LANG_GREEK": 0x08, "LANG_GUJARATI": 0x47, "LANG_HEBREW": 0x0d,
        "LANG_HINDI": 0x39, "LANG_KANNADA": 0x4b, "LANG_KOREAN": 0x12, "LANG_LAO": 0x54,
        "LANG_MALAYALAM": 0x4c, "LANG_MONGOLIAN": 0x50, "LANG_ORIYA": 0x48, "LANG_PUNJABI": 0x46,
        "LANG_RUSSIAN": 0x19, "LANG_SINHALESE": 0x5b, "LANG_SYRIAC": 0x5a, "LANG_TAMIL": 0x49,
        "LANG_TELUGU": 0x4a, "LANG_THAI": 0x1e, "LANG_TIBETAN": 0x51, "LANG_VIETNAMESE": 0x2a}
CHARSET = {"ANSI_CHARSET": 0, "DEFAULT_CHARSET": 1, "ARABIC_CHARSET": 178, "GREEK_CHARSET": 161,
           "HEBREW_CHARSET": 177, "RUSSIAN_CHARSET": 204, "THAI_CHARSET": 222, "VIETNAMESE_CHARSET": 163}


def strip_comments(s):
    return re.sub(r"/\*.*?\*/", "", s, flags=re.S)


def notices(d, *files):
    """The copyright lines of the Wine files a table comes from, as Rust comments."""
    out = ["// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:"]
    for name in files:
        with open(os.path.join(d, name), encoding="utf-8") as f:
            head = f.read().split("#include", 1)[0]
        lines = re.findall(r"^[ *]*(Copyright\b.*?)[ *]*$", head, re.M)
        none = "" if lines else ": no copyright line; generated from Unicode data"
        out.append(f"// - dlls/gdi32/uniscribe/{name}{none}")
        out += [f"//   {line}" for line in lines]
    return out


def gen_script_data(d):
    hdr = strip_comments(open(os.path.join(d, "usp10_internal.h")).read())
    c = strip_comments(open(os.path.join(d, "usp10.c")).read())

    enum_body = re.search(r"enum usp10_script\s*\{(.*?)\};", hdr, re.S).group(1)
    names = {}
    for m in re.finditer(r"(Script_\w+)\s*=\s*(0x[0-9a-fA-F]+|\d+)", enum_body):
        names[m.group(1)] = int(m.group(2), 0)
    names["SCRIPT_UNDEFINED"] = 0
    names["0"] = 0

    def val(tok):
        tok = tok.strip()
        if tok in names:
            return names[tok]
        if tok in LANG:
            return LANG[tok]
        if tok in CHARSET:
            return CHARSET[tok]
        return int(tok, 0)

    rng_body = re.search(r"script_ranges\[\]\s*=\s*\{(.*?)\n\};", c, re.S).group(1)
    ranges = []
    for m in re.finditer(r"\{\s*([^{}]*?)\s*\}", rng_body):
        f = [x.strip() for x in m.group(1).split(",")]
        ranges.append((val(f[0]), int(f[1], 0), int(f[2], 0), val(f[3]), val(f[4])))

    info_body = re.search(r"const scriptData scriptInformation\[\]\s*=\s*\{(.*?)\n\};", c, re.S).group(1)
    infos = []
    pat = re.compile(r"\{\{([^{}]*)\{([^{}]*)\}\},\s*\{([^{}]*)\},\s*(MS_MAKE_TAG\([^)]*\)|0x[0-9a-fA-F]+|0),\s*L\"([^\"]*)\"\}", re.S)
    for m in pat.finditer(info_body):
        sa = [val(x) for x in m.group(1).split(",") if x.strip()]
        st = [val(x) for x in m.group(2).split(",") if x.strip()]
        props = [val(x) for x in m.group(3).split(",") if x.strip()]
        tagtxt = m.group(4).strip()
        tm = re.match(r"MS_MAKE_TAG\('(.)','(.)','(.)','(.)'\)", tagtxt)
        tag = 0 if not tm else sum(ord(tm.group(i + 1)) << (8 * i) for i in range(4))
        infos.append((sa, st, props, tag, tagtxt if tm else "", m.group(5)))
    for i, x in enumerate(infos):
        assert x[0][0] == i, f"scriptInformation[{i}] is script {x[0][0]}"
    assert len(infos) == max(names.values()) + 1, (len(infos), max(names.values()))

    out = ["// Generated by scripts/gen-text-tables.py from Wine's dlls/gdi32/uniscribe (usp10_internal.h,",
           "// usp10.c): Wine's data, LGPL-2.1-or-later. Do not edit.",
           *notices(d, "usp10_internal.h", "usp10.c"),
           "", "use crate::types::{SCRIPT_ANALYSIS, SCRIPT_PROPERTIES, SCRIPT_STATE};", ""]
    for n, v in sorted(names.items(), key=lambda kv: kv[1]):
        if n.startswith("Script_"):
            out.append(f"pub const {n.upper()}: u16 = 0x{v:02x};")
    out.append(f"\n/// Number of scripts (`scriptInformation` entries).\npub const SCRIPT_COUNT: usize = {len(infos)};")
    out.append("\n/// `script_ranges`: (script, first, last, numeric script, punctuation script), sorted.")
    out.append(f"pub static SCRIPT_RANGES: [(u16, u32, u32, u16, u16); {len(ranges)}] = [")
    for r in ranges:
        out.append(f"    (0x{r[0]:02x}, 0x{r[1]:05x}, 0x{r[2]:05x}, 0x{r[3]:02x}, 0x{r[4]:02x}),")
    out.append("];")

    def sa_word(sa):
        w = sa[0] & 0x3ff
        for bit, v in zip(range(10, 16), sa[1:7]):
            w |= (v & 1) << bit
        return w

    def st_word(st):
        widths = [5, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2]
        w, sh = 0, 0
        for v, wd in zip(st, widths):
            w |= (v & ((1 << wd) - 1)) << sh
            sh += wd
        return w

    out.append("\n/// `scriptInformation`: per script, its default analysis, properties, OpenType script tag")
    out.append("/// (GDI packing) and fallback face.")
    out.append(f"pub static SCRIPT_INFO: [super::super::script::ScriptInfo; SCRIPT_COUNT] = [")
    for i, (sa, st, p, tag, tagtxt, ff) in enumerate(infos):
        p = (p + [0] * 15)[:15]
        bools = ["true" if x else "false" for x in p]
        out.append(f"    super::super::script::ScriptInfo {{ // 0x{i:02x}")
        out.append(f"        a: SCRIPT_ANALYSIS {{ w: 0x{sa_word(sa):04x}, s: SCRIPT_STATE(0x{st_word(st):04x}) }},")
        out.append(f"        props: SCRIPT_PROPERTIES::new(0x{p[0]:02x}, {bools[1]}, {bools[2]}, {bools[3]}, {bools[4]}, {p[5]}, "
                   f"{bools[6]}, {bools[7]}, {bools[8]}, {bools[9]}, {bools[10]}, {bools[11]}, {bools[12]}, {bools[13]}, {bools[14]}),")
        out.append(f"        tag: 0x{tag:08x},{(' // ' + tagtxt) if tagtxt else ''}")
        out.append(f"        fallback_font: \"{ff}\",")
        out.append("    },")
    out.append("];")
    return "\n".join(out) + "\n"


def parse_c_array(path, name):
    txt = strip_comments(open(path).read())
    m = re.search(r"const unsigned short " + name + r"\[(\d+)\]\s*=\s*\{(.*?)\};", txt, re.S)
    vals = [int(x, 0) for x in m.group(2).replace("\n", " ").split(",") if x.strip()]
    assert len(vals) == int(m.group(1)), (name, len(vals))
    return vals


def entry16(t, ch):
    return t[t[t[ch >> 8] + ((ch >> 4) & 0xf)] + (ch & 0xf)]


def entry32(t, ch):
    return t[t[t[t[ch >> 12] + ((ch >> 8) & 0xf)] + ((ch >> 4) & 0xf)] + (ch & 0xf)]


BLOCK = 64


def two_stage(name, doc, values, ty):
    """values: 65536 ints -> Rust statics NAME_INDEX (block per 64 code units) and NAME_DATA."""
    blocks, index, data = {}, [], []
    for b in range(0, 0x10000, BLOCK):
        blk = tuple(values[b:b + BLOCK])
        if blk not in blocks:
            blocks[blk] = len(blocks)
            data.extend(blk)
        index.append(blocks[blk])
    assert len(blocks) < 0x10000
    for ch in range(0x10000):  # the packing is exact
        assert data[index[ch // BLOCK] * BLOCK + ch % BLOCK] == values[ch]
    w = 2 if ty == "u8" else 4
    out = [f"/// {doc}: block index per {BLOCK} code units.",
           f"pub static {name}_INDEX: [u16; {len(index)}] = ["]
    for i in range(0, len(index), 16):
        out.append("    " + " ".join(f"{v}," for v in index[i:i + 16]))
    out.append("];")
    out.append(f"/// {doc}: the deduplicated blocks.")
    out.append(f"pub static {name}_DATA: [{ty}; {len(data)}] = [")
    for i in range(0, len(data), 16):
        out.append("    " + " ".join(f"0x{v:0{w}x}," for v in data[i:i + 16]))
    out.append("];")
    return out


def gen_bidi_data(d):
    direction = parse_c_array(os.path.join(d, "direction.c"), "bidi_direction_table")
    bracket = parse_c_array(os.path.join(d, "bracket.c"), "bidi_bracket_table")
    mirror = parse_c_array(os.path.join(d, "mirror.c"), "wine_mirror_map")
    out = ["// Generated by scripts/gen-text-tables.py from Wine's dlls/gdi32/uniscribe (direction.c,",
           "// bracket.c, mirror.c): Wine's data, LGPL-2.1-or-later. Do not edit.",
           *notices(d, "direction.c", "bracket.c", "mirror.c"), ""]
    out += two_stage("BIDI_DIRECTION", "`bidi_direction_table` (bidi.c's `enum directions`)",
                     [entry32(direction, c) for c in range(0x10000)], "u8")
    out.append("")
    out += two_stage("BIDI_BRACKET", "`bidi_bracket_table` (low byte: signed offset to the pair, high byte: 0 open, 1 close)",
                     [entry16(bracket, c) for c in range(0x10000)], "u16")
    out.append("")
    out += two_stage("MIRROR", "`wine_mirror_map` (0: no mirror)",
                     [entry16(mirror, c) for c in range(0x10000)], "u16")
    return "\n".join(out) + "\n"


def gen_linebreak_data(d):
    lb = parse_c_array(os.path.join(d, "linebreak.c"), "wine_linebreak_table")
    out = ["// Generated by scripts/gen-text-tables.py from Wine's dlls/gdi32/uniscribe/linebreak.c:",
           "// Wine's data, LGPL-2.1-or-later. Do not edit.", *notices(d, "linebreak.c"), ""]
    out += two_stage("LINEBREAK", "`wine_linebreak_table` (breaking.c's `enum breaking_types`)",
                     [entry32(lb, c) for c in range(0x10000)], "u8")
    return "\n".join(out) + "\n"


def main():
    a = sys.argv[1:]
    src = a[a.index("--src") + 1] if "--src" in a else SRC
    d = os.path.join(src, "dlls/gdi32/uniscribe")
    files = {"script_data.rs": gen_script_data(d), "bidi_data.rs": gen_bidi_data(d),
             "linebreak_data.rs": gen_linebreak_data(d)}
    stale = []
    for name, text in files.items():
        path = os.path.join(TABLES, name)
        if "--check" in a:
            if not os.path.exists(path) or open(path).read() != text:
                stale.append(name)
            continue
        os.makedirs(TABLES, exist_ok=True)
        open(path, "w").write(text)
        print(f"wrote {path}")
    if "--check" in a:
        if stale:
            sys.exit("gen-text-tables: stale: " + ", ".join(stale))
        print("gen-text-tables: up to date")


if __name__ == "__main__":
    main()
