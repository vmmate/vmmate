//! In-memory TrueType symbol font for window caption controls (`VMMate Symbols`).
//!
//! Firefox and Thunderbird draw their minimize, maximize, restore, and close buttons with
//! "Segoe Fluent Icons" or "Segoe MDL2 Assets" (`U+E921`..`U+E923`, `U+E8BB`; high-contrast
//! `U+EF2C`..`U+EF2F`). Those Microsoft fonts are absent on macOS and cannot be shipped, so
//! `winfonts` maps the first family to [`FAMILY`] and installs the font built here.
//!
//! All shapes are our own polygons, assembled into a deterministic TrueType file in memory (no
//! binary asset in the repository, no copied outlines). With `unitsPerEm = 1000`, lines meet the
//! pixel grid at 10 px (Firefox's button size): one pixel is 100 units.

/// Font family name (name IDs 1 and 4, and the target of `winfonts::REPLACEMENTS`).
pub const FAMILY: &str = "VMMate Symbols";
/// File name installed under `C:\windows\Fonts`.
pub const FILE: &str = "vmmate-symbols.ttf";

const UPM: u16 = 1000;
/// Fixed Mac epoch timestamp (2026-01-01 00:00:00 UTC) so [`bytes`] is deterministic.
const FIXED_TIME: i64 = 3_850_070_400;

type Point = (i16, i16);
type Contour = &'static [Point];

struct Glyph {
    advance: u16,
    contours: &'static [Contour],
}

/// Clockwise (filled outer) rectangle in TrueType Y-up coordinates.
const fn rect_cw(x0: i16, y0: i16, x1: i16, y1: i16) -> [Point; 4] {
    [(x0, y0), (x0, y1), (x1, y1), (x1, y0)]
}

/// Counter-clockwise (hole) rectangle in TrueType Y-up coordinates.
const fn rect_ccw(x0: i16, y0: i16, x1: i16, y1: i16) -> [Point; 4] {
    [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

const NOTDEF_OUTER: [Point; 4] = rect_cw(100, 0, 900, 800);
const NOTDEF_INNER: [Point; 4] = rect_ccw(160, 60, 840, 740);
const MINIMIZE_BAR: [Point; 4] = rect_cw(0, 500, 1000, 600);
const MAXIMIZE_OUTER: [Point; 4] = rect_cw(0, 0, 1000, 1000);
const MAXIMIZE_INNER: [Point; 4] = rect_ccw(100, 100, 900, 900);
const RESTORE_OUTER: [Point; 4] = rect_cw(0, 0, 800, 800);
const RESTORE_INNER: [Point; 4] = rect_ccw(100, 100, 700, 700);
const RESTORE_BACK: [Point; 10] = [
    (200, 800),
    (200, 1000),
    (1000, 1000),
    (1000, 200),
    (800, 200),
    (800, 300),
    (900, 300),
    (900, 900),
    (300, 900),
    (300, 800),
];
/// Clockwise diagonal cross (arm width ~100 units = 1 px at 10 px).
const CLOSE_X: [Point; 12] = [
    (71, 0),
    (0, 71),
    (429, 500),
    (0, 929),
    (71, 1000),
    (500, 571),
    (929, 1000),
    (1000, 929),
    (571, 500),
    (1000, 71),
    (929, 0),
    (500, 429),
];

const GLYPHS: &[Glyph] = &[
    // 0: .notdef
    Glyph {
        advance: 1000,
        contours: &[&NOTDEF_OUTER, &NOTDEF_INNER],
    },
    // 1: space (U+0020)
    Glyph {
        advance: 500,
        contours: &[],
    },
    // 2: minimize (U+E921, U+EF2D)
    Glyph {
        advance: 1000,
        contours: &[&MINIMIZE_BAR],
    },
    // 3: maximize (U+E922, U+EF2E)
    Glyph {
        advance: 1000,
        contours: &[&MAXIMIZE_OUTER, &MAXIMIZE_INNER],
    },
    // 4: restore (U+E923, U+EF2F)
    Glyph {
        advance: 1000,
        contours: &[&RESTORE_OUTER, &RESTORE_INNER, &RESTORE_BACK],
    },
    // 5: close (U+E8BB, U+EF2C)
    Glyph {
        advance: 1000,
        contours: &[&CLOSE_X],
    },
];

/// Contiguous BMP cmap segments `(start, end, first_glyph_id)`, ascending, ending with `0xFFFF`.
const CMAP_SEGMENTS: &[(u16, u16, u16)] = &[
    (0x0020, 0x0020, 1), // space
    (0xE8BB, 0xE8BB, 5), // close
    (0xE921, 0xE923, 2), // minimize (2), maximize (3), restore (4)
    (0xEF2C, 0xEF2C, 5), // high-contrast close
    (0xEF2D, 0xEF2F, 2), // high-contrast minimize (2), maximize (3), restore (4)
    (0xFFFF, 0xFFFF, 0), // end sentinel (idDelta = 1 -> glyph 0)
];

const NAMES: &[(u16, &str)] = &[
    (0, "Copyright VMMate. Drawn for VMMate."),
    (1, FAMILY),
    (2, "Regular"),
    (3, "1.000;VMMT;VMMateSymbols"),
    (4, FAMILY),
    (5, "Version 1.000"),
    (6, "VMMateSymbols"),
];

struct Buf(Vec<u8>);

impl Buf {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn i16(&mut self, v: i16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u16s(&mut self, vs: &[u16]) {
        for &v in vs {
            self.u16(v);
        }
    }
    fn i16s(&mut self, vs: &[i16]) {
        for &v in vs {
            self.i16(v);
        }
    }
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn pad4(&mut self) {
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }
}

fn glyph_bbox(contours: &[Contour]) -> Option<[i16; 4]> {
    let mut pts = contours.iter().flat_map(|c| c.iter().copied());
    let (x0, y0) = pts.next()?;
    let (mut xmin, mut ymin, mut xmax, mut ymax) = (x0, y0, x0, y0);
    for (x, y) in pts {
        xmin = xmin.min(x);
        ymin = ymin.min(y);
        xmax = xmax.max(x);
        ymax = ymax.max(y);
    }
    Some([xmin, ymin, xmax, ymax])
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let (words, rem) = data.as_chunks::<4>();
    for w in words {
        sum = sum.wrapping_add(u32::from_be_bytes(*w));
    }
    if !rem.is_empty() {
        let mut last = [0u8; 4];
        last[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(last));
    }
    sum
}

fn build_glyf_loca() -> (Vec<u8>, Vec<u8>) {
    let mut glyf = Buf::new();
    let mut loca = Buf::new();
    for g in GLYPHS {
        loca.u32(u32::try_from(glyf.0.len()).unwrap_or(u32::MAX));
        let Some(bbox) = glyph_bbox(g.contours) else {
            continue;
        };
        glyf.i16(i16::try_from(g.contours.len()).unwrap_or(0));
        glyf.i16s(&bbox);
        let mut total = 0usize;
        for c in g.contours {
            total += c.len();
            glyf.u16(u16::try_from(total.saturating_sub(1)).unwrap_or(0));
        }
        glyf.u16(0); // instructionLength
        for _ in 0..total {
            glyf.u8(0x01); // ON_CURVE_POINT; 16-bit signed dx and dy deltas
        }
        let mut prev_x = 0i16;
        for &(x, _) in g.contours.iter().flat_map(|c| c.iter()) {
            glyf.i16(x.wrapping_sub(prev_x));
            prev_x = x;
        }
        let mut prev_y = 0i16;
        for &(_, y) in g.contours.iter().flat_map(|c| c.iter()) {
            glyf.i16(y.wrapping_sub(prev_y));
            prev_y = y;
        }
        glyf.pad4();
    }
    loca.u32(u32::try_from(glyf.0.len()).unwrap_or(u32::MAX));
    (glyf.0, loca.0)
}

fn build_head() -> Vec<u8> {
    let mut b = Buf::new();
    b.u16s(&[1, 0]); // majorVersion, minorVersion
    b.u32(0x0001_0000); // fontRevision 1.0
    b.u32(0); // checkSumAdjustment (patched after assembly)
    b.u32(0x5F0F_3CF5); // magicNumber
    b.u16s(&[0x000B, UPM]); // flags (baseline y=0, lsb x=0, integer ppem), unitsPerEm
    b.i64(FIXED_TIME); // created
    b.i64(FIXED_TIME); // modified
    b.i16s(&[0, 0, 1000, 1000]); // xMin, yMin, xMax, yMax
    b.u16s(&[0, 8]); // macStyle (Regular), lowestRecPPEM
    b.i16s(&[2, 1, 0]); // fontDirectionHint, indexToLocFormat (long), glyphDataFormat
    b.0
}

fn build_hhea() -> Vec<u8> {
    let mut b = Buf::new();
    b.u16s(&[1, 0]); // majorVersion, minorVersion
    b.i16s(&[1000, 0, 0]); // ascender, descender, lineGap
    b.u16(1000); // advanceWidthMax
    // minLeftSideBearing, minRightSideBearing, xMaxExtent, caretSlopeRise/Run/Offset,
    // 4 reserved fields, metricDataFormat
    b.i16s(&[0, 0, 1000, 1, 0, 0, 0, 0, 0, 0, 0]);
    b.u16(u16::try_from(GLYPHS.len()).unwrap_or(0)); // numberOfHMetrics
    b.0
}

fn build_hmtx() -> Vec<u8> {
    let mut b = Buf::new();
    for g in GLYPHS {
        let lsb = glyph_bbox(g.contours).map_or(0, |bbox| bbox[0]);
        b.u16(g.advance);
        b.i16(lsb);
    }
    b.0
}

fn build_maxp() -> Vec<u8> {
    let ng = u16::try_from(GLYPHS.len()).unwrap_or(0);
    let max_pts = u16::try_from(
        GLYPHS
            .iter()
            .map(|g| g.contours.iter().map(|c| c.len()).sum::<usize>())
            .max()
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let max_cts =
        u16::try_from(GLYPHS.iter().map(|g| g.contours.len()).max().unwrap_or(0)).unwrap_or(0);
    let mut b = Buf::new();
    b.u32(0x0001_0000); // version 1.0
    // numGlyphs, maxPoints, maxContours, composite pts/cts, maxZones (2), twilight..depth
    b.u16s(&[ng, max_pts, max_cts, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
    b.0
}

fn build_os2() -> Vec<u8> {
    let sum: u32 = GLYPHS.iter().map(|g| u32::from(g.advance)).sum();
    let n = u32::try_from(GLYPHS.len()).unwrap_or(1).max(1);
    let avg_width = i16::try_from(sum / n).unwrap_or(1000);
    let mut b = Buf::new();
    b.u16(4); // version
    b.i16(avg_width); // xAvgCharWidth
    b.u16s(&[400, 5, 0]); // usWeightClass (400), usWidthClass (5), fsType (0)
    // sub/superscript metrics, strikeout size/pos, sFamilyClass
    b.i16s(&[650, 600, 0, 75, 650, 600, 0, 350, 50, 300, 0]);
    b.bytes(&[0; 10]); // panose
    b.u32(1); // ulUnicodeRange1: bit 0 (Basic Latin)
    b.u32(1 << 28); // ulUnicodeRange2: bit 60 (Private Use Area)
    b.u32(0); // ulUnicodeRange3
    b.u32(0); // ulUnicodeRange4
    b.bytes(b"VMMT"); // achVendID
    // fsSelection (REGULAR | USE_TYPO_METRICS), usFirstCharIndex, usLastCharIndex
    b.u16s(&[0x0040 | 0x0080, 0x0020, 0xEF2F]);
    b.i16s(&[1000, 0, 0]); // sTypoAscender, sTypoDescender, sTypoLineGap
    b.u16s(&[1000, 0]); // usWinAscent, usWinDescent
    b.u32(1); // ulCodePageRange1: bit 0 (Latin 1 / CP1252)
    b.u32(0); // ulCodePageRange2
    b.i16s(&[0, 0]); // sxHeight, sCapHeight (no letters)
    b.u16s(&[0, 0x0020, 0]); // usDefaultChar, usBreakChar, usMaxContext
    b.0
}

fn build_cmap() -> Vec<u8> {
    let seg_count = u16::try_from(CMAP_SEGMENTS.len()).unwrap_or(0);
    let seg_count_x2 = seg_count * 2;
    let entry_selector = u16::try_from(seg_count.checked_ilog2().unwrap_or(0)).unwrap_or(0);
    let search_range = 2u16 << entry_selector;
    let range_shift = seg_count_x2 - search_range;

    let mut b = Buf::new();
    b.u16s(&[0, 2]); // version 0, 2 encoding records sharing the format 4 subtable at offset 20
    b.u16s(&[0, 3]);
    b.u32(20);
    b.u16s(&[3, 1]);
    b.u32(20);
    // Format 4 subtable header.
    b.u16s(&[
        4,
        16 + 8 * seg_count,
        0,
        seg_count_x2,
        search_range,
        entry_selector,
        range_shift,
    ]);
    for &(_, end, _) in CMAP_SEGMENTS {
        b.u16(end);
    }
    b.u16(0); // reservedPad
    for &(start, _, _) in CMAP_SEGMENTS {
        b.u16(start);
    }
    for &(start, _, gid) in CMAP_SEGMENTS {
        b.u16(gid.wrapping_sub(start));
    }
    for _ in CMAP_SEGMENTS {
        b.u16(0); // idRangeOffset
    }
    b.0
}

fn build_name() -> Vec<u8> {
    let count = u16::try_from(NAMES.len()).unwrap_or(0);
    let mut b = Buf::new();
    b.u16s(&[0, count, 6 + 12 * count]); // format 0, count, storageOffset
    let mut strings = Vec::new();
    for &(id, text) in NAMES {
        let off = u16::try_from(strings.len()).unwrap_or(0);
        let start = strings.len();
        for u in text.encode_utf16() {
            strings.extend_from_slice(&u.to_be_bytes());
        }
        let len = u16::try_from(strings.len() - start).unwrap_or(0);
        b.u16s(&[3, 1, 0x0409, id, len, off]);
    }
    b.bytes(&strings);
    b.0
}

fn build_post() -> Vec<u8> {
    let mut b = Buf::new();
    b.u32(0x0003_0000); // version 3.0 (no glyph names)
    b.u32(0); // italicAngle 0.0
    b.i16s(&[-100, 50]); // underlinePosition, underlineThickness
    for _ in 0..5 {
        b.u32(0); // isFixedPitch, min/maxMemType42, min/maxMemType1
    }
    b.0
}

/// Build the complete TrueType font (`vmmate-symbols.ttf`) in memory.
pub fn bytes() -> Vec<u8> {
    let (glyf, loca) = build_glyf_loca();
    let mut tables: [([u8; 4], Vec<u8>); 10] = [
        (*b"OS/2", build_os2()),
        (*b"cmap", build_cmap()),
        (*b"glyf", glyf),
        (*b"head", build_head()),
        (*b"hhea", build_hhea()),
        (*b"hmtx", build_hmtx()),
        (*b"loca", loca),
        (*b"maxp", build_maxp()),
        (*b"name", build_name()),
        (*b"post", build_post()),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let n = u16::try_from(tables.len()).unwrap_or(0);
    let entry_selector = u16::try_from(n.checked_ilog2().unwrap_or(0)).unwrap_or(0);
    let search_range = 16u16 << entry_selector;
    let range_shift = n * 16 - search_range;

    let mut out = Buf::new();
    out.u32(0x0001_0000); // sfntVersion: TrueType
    out.u16s(&[n, search_range, entry_selector, range_shift]);

    let mut offset = 12usize + 16 * tables.len();
    let mut head_offset = 0usize;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = offset;
        }
        out.bytes(tag);
        out.u32(checksum(data));
        out.u32(u32::try_from(offset).unwrap_or(0));
        out.u32(u32::try_from(data.len()).unwrap_or(0));
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        out.bytes(data);
        out.pad4();
    }

    let adj = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out.0));
    if let Some(slot) = out.0.get_mut(head_offset + 8..head_offset + 12) {
        slot.copy_from_slice(&adj.to_be_bytes());
    }
    out.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be_u16(b: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([b[off], b[off + 1]])
    }

    fn be_i16(b: &[u8], off: usize) -> i16 {
        i16::from_be_bytes([b[off], b[off + 1]])
    }

    fn be_u32(b: &[u8], off: usize) -> u32 {
        u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }

    fn dir_entries(font: &[u8]) -> Vec<([u8; 4], u32, usize, usize)> {
        let n = usize::from(be_u16(font, 4));
        (0..n)
            .map(|i| {
                let r = 12 + 16 * i;
                let tag: [u8; 4] = font[r..r + 4].try_into().unwrap();
                (
                    tag,
                    be_u32(font, r + 4),
                    be_u32(font, r + 8) as usize,
                    be_u32(font, r + 12) as usize,
                )
            })
            .collect()
    }

    fn table<'a>(font: &'a [u8], want: &[u8; 4]) -> &'a [u8] {
        let (_, _, off, len) = dir_entries(font)
            .into_iter()
            .find(|(t, _, _, _)| t == want)
            .expect("table present");
        &font[off..off + len]
    }

    fn cmap_format4_lookup(cmap: &[u8], sub_off: usize, cp: u16) -> u16 {
        let sub = &cmap[sub_off..];
        assert_eq!(be_u16(sub, 0), 4);
        let len = usize::from(be_u16(sub, 2));
        let sub = &sub[..len];
        let seg_count = usize::from(be_u16(sub, 6)) / 2;
        let end_off = 14;
        let start_off = end_off + 2 * seg_count + 2;
        let delta_off = start_off + 2 * seg_count;
        let range_off = delta_off + 2 * seg_count;
        assert_eq!(be_u16(sub, end_off + 2 * (seg_count - 1)), 0xFFFF);
        assert_eq!(be_u16(sub, start_off + 2 * (seg_count - 1)), 0xFFFF);
        for i in 0..seg_count {
            let end = be_u16(sub, end_off + 2 * i);
            if cp <= end {
                let start = be_u16(sub, start_off + 2 * i);
                if cp < start {
                    return 0;
                }
                let ro = usize::from(be_u16(sub, range_off + 2 * i));
                if ro == 0 {
                    return cp.wrapping_add(be_u16(sub, delta_off + 2 * i));
                }
                let idx_off = range_off + 2 * i + ro + 2 * usize::from(cp - start);
                let g = be_u16(sub, idx_off);
                return if g == 0 {
                    0
                } else {
                    g.wrapping_add(be_u16(sub, delta_off + 2 * i))
                };
            }
        }
        0
    }

    fn decode_simple_glyph(data: &[u8]) -> ([i16; 4], Vec<Vec<Point>>) {
        let num_contours = be_i16(data, 0);
        assert!(num_contours > 0);
        let nc = num_contours as usize;
        let bbox = [
            be_i16(data, 2),
            be_i16(data, 4),
            be_i16(data, 6),
            be_i16(data, 8),
        ];
        let mut at = 10;
        let mut end_pts = Vec::with_capacity(nc);
        for _ in 0..nc {
            end_pts.push(usize::from(be_u16(data, at)));
            at += 2;
        }
        let instr_len = usize::from(be_u16(data, at));
        at += 2 + instr_len;
        let total = end_pts.last().copied().unwrap() + 1;
        for _ in 0..total {
            assert_eq!(data[at], 0x01, "expected plain on-curve int16 flag");
            at += 1;
        }
        let mut xs = Vec::with_capacity(total);
        let mut x = 0i16;
        for _ in 0..total {
            x = x.wrapping_add(be_i16(data, at));
            xs.push(x);
            at += 2;
        }
        let mut ys = Vec::with_capacity(total);
        let mut y = 0i16;
        for _ in 0..total {
            y = y.wrapping_add(be_i16(data, at));
            ys.push(y);
            at += 2;
        }
        assert!(at <= data.len());
        let mut contours = Vec::with_capacity(nc);
        let mut start = 0;
        for end in end_pts {
            let pts: Vec<Point> = (start..=end).map(|i| (xs[i], ys[i])).collect();
            contours.push(pts);
            start = end + 1;
        }
        (bbox, contours)
    }

    /// Twice the signed area in TrueType Y-up coordinates: `< 0` clockwise, `> 0` CCW.
    fn signed_area_2(pts: &[Point]) -> i64 {
        let n = pts.len();
        (0..n)
            .map(|i| {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % n];
                i64::from(x0) * i64::from(y1) - i64::from(x1) * i64::from(y0)
            })
            .sum()
    }

    fn read_name_utf16be(name: &[u8], want_id: u16) -> Option<String> {
        assert_eq!(be_u16(name, 0), 0);
        let count = usize::from(be_u16(name, 2));
        let storage = usize::from(be_u16(name, 4));
        for i in 0..count {
            let r = 6 + 12 * i;
            if be_u16(name, r) == 3
                && be_u16(name, r + 2) == 1
                && be_u16(name, r + 4) == 0x0409
                && be_u16(name, r + 6) == want_id
            {
                let len = usize::from(be_u16(name, r + 8));
                let off = usize::from(be_u16(name, r + 10));
                let raw = &name[storage + off..storage + off + len];
                assert!(raw.len().is_multiple_of(2));
                let units: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c))
                    .collect();
                return String::from_utf16(&units).ok();
            }
        }
        None
    }

    #[test]
    fn sfnt_directory_checksums_and_determinism() {
        let font = bytes();
        assert_eq!(font, bytes(), "output must be deterministic");
        assert!(font.len().is_multiple_of(4));
        assert_eq!(be_u32(&font, 0), 0x0001_0000);
        assert_eq!(be_u16(&font, 4), 10);
        assert_eq!(be_u16(&font, 6), 128);
        assert_eq!(be_u16(&font, 8), 3);
        assert_eq!(be_u16(&font, 10), 32);

        let entries = dir_entries(&font);
        assert_eq!(entries.len(), 10);
        let mut prev_tag: Option<[u8; 4]> = None;
        let mut prev_end = 12 + 16 * entries.len();
        for (tag, csum, off, len) in &entries {
            if let Some(p) = prev_tag {
                assert!(p < *tag, "table directory not sorted: {p:?} >= {tag:?}");
            }
            prev_tag = Some(*tag);
            assert!(off.is_multiple_of(4), "unaligned table {tag:?}");
            assert!(*len > 0, "empty table {tag:?}");
            assert!(*off >= prev_end, "overlapping table {tag:?}");
            assert!(*off + *len <= font.len(), "table {tag:?} out of bounds");
            prev_end = (*off + *len).next_multiple_of(4);

            let mut slice = font[*off..*off + *len].to_vec();
            if tag == b"head" {
                slice[8..12].copy_from_slice(&[0; 4]);
            }
            assert_eq!(checksum(&slice), *csum, "bad checksum for {tag:?}");
        }
        assert_eq!(checksum(&font), 0xB1B0_AFBA);

        let head = table(&font, b"head");
        assert_eq!(head.len(), 54);
        assert_eq!(be_u32(head, 12), 0x5F0F_3CF5);
        assert_eq!(be_u16(head, 18), 1000);
        assert_eq!(be_i16(head, 50), 1);

        let hhea = table(&font, b"hhea");
        assert_eq!(hhea.len(), 36);
        assert_eq!(
            (be_i16(hhea, 4), be_i16(hhea, 6), be_i16(hhea, 8)),
            (1000, 0, 0)
        );
        assert_eq!(be_u16(hhea, 34), 6);

        let os2 = table(&font, b"OS/2");
        assert_eq!(os2.len(), 96);
        assert_eq!(be_u16(os2, 0), 4);
        assert_eq!(be_u16(os2, 4), 400);
        assert_eq!(be_u16(os2, 6), 5);
        assert_eq!(be_u16(os2, 8), 0);
        assert_eq!(be_u32(os2, 42), 1);
        assert_eq!(be_u32(os2, 46), 1 << 28);
        assert_eq!(&os2[58..62], b"VMMT");
        assert_eq!(be_u16(os2, 62), 0x00C0);
        assert_eq!((be_u16(os2, 64), be_u16(os2, 66)), (0x0020, 0xEF2F));
        assert_eq!(
            (be_i16(os2, 68), be_i16(os2, 70), be_i16(os2, 72)),
            (1000, 0, 0)
        );
        assert_eq!((be_u16(os2, 74), be_u16(os2, 76)), (1000, 0));
        assert_eq!(be_u32(os2, 78), 1);

        let post = table(&font, b"post");
        assert_eq!(post.len(), 32);
        assert_eq!(be_u32(post, 0), 0x0003_0000);
    }

    #[test]
    fn cmap_maps_all_nine_characters_and_unmapped_to_zero() {
        let font = bytes();
        let cmap = table(&font, b"cmap");
        assert_eq!(be_u16(cmap, 0), 0);
        assert_eq!(be_u16(cmap, 2), 2);
        let rec0 = (be_u16(cmap, 4), be_u16(cmap, 6), be_u32(cmap, 8) as usize);
        let rec1 = (
            be_u16(cmap, 12),
            be_u16(cmap, 14),
            be_u32(cmap, 16) as usize,
        );
        assert_eq!((rec0.0, rec0.1), (0, 3));
        assert_eq!((rec1.0, rec1.1), (3, 1));
        assert_eq!(rec0.2, rec1.2);

        let mapped = [
            (0x0020, 1),
            (0xE921, 2),
            (0xEF2D, 2),
            (0xE922, 3),
            (0xEF2E, 3),
            (0xE923, 4),
            (0xEF2F, 4),
            (0xE8BB, 5),
            (0xEF2C, 5),
        ];
        let unmapped = [
            0x0000, 0x001F, 0x0021, 0x0041, 0xE8BA, 0xE920, 0xE924, 0xEF30, 0xFFFF,
        ];
        for sub_off in [rec0.2, rec1.2] {
            for (cp, want) in mapped {
                assert_eq!(cmap_format4_lookup(cmap, sub_off, cp), want, "U+{cp:04X}");
            }
            for cp in unmapped {
                assert_eq!(cmap_format4_lookup(cmap, sub_off, cp), 0, "U+{cp:04X}");
            }
        }
    }

    #[test]
    fn loca_glyf_bboxes_winding_and_hmtx() {
        let font = bytes();
        let loca = table(&font, b"loca");
        let glyf = table(&font, b"glyf");
        let hmtx = table(&font, b"hmtx");

        assert_eq!(loca.len(), (GLYPHS.len() + 1) * 4);
        let offs: Vec<usize> = (0..=GLYPHS.len())
            .map(|i| be_u32(loca, i * 4) as usize)
            .collect();
        assert_eq!(offs[0], 0);
        for w in offs.windows(2) {
            assert!(w[0] <= w[1], "loca not monotonic: {} > {}", w[0], w[1]);
        }
        assert_eq!(*offs.last().unwrap(), glyf.len());

        // Expected contour winding per glyph: true = CW (outer filled), false = CCW (hole).
        let expected_cw: &[&[bool]] = &[
            &[true, false],       // 0: .notdef
            &[],                  // 1: space (empty)
            &[true],              // 2: minimize
            &[true, false],       // 3: maximize
            &[true, false, true], // 4: restore
            &[true],              // 5: close
        ];
        for (gid, want_cw) in expected_cw.iter().enumerate() {
            let slice = &glyf[offs[gid]..offs[gid + 1]];
            if want_cw.is_empty() {
                assert!(slice.is_empty(), "glyph {gid} should be empty");
                continue;
            }
            let (bbox, contours) = decode_simple_glyph(slice);
            assert_eq!(contours.len(), want_cw.len(), "glyph {gid} contour count");
            let mut pmin_x = i16::MAX;
            let mut pmin_y = i16::MAX;
            let mut pmax_x = i16::MIN;
            let mut pmax_y = i16::MIN;
            for (ci, (pts, &cw)) in contours.iter().zip(want_cw.iter()).enumerate() {
                for &(x, y) in pts {
                    pmin_x = pmin_x.min(x);
                    pmin_y = pmin_y.min(y);
                    pmax_x = pmax_x.max(x);
                    pmax_y = pmax_y.max(y);
                }
                let area2 = signed_area_2(pts);
                if cw {
                    assert!(
                        area2 < 0,
                        "glyph {gid} contour {ci} must be CW (area2={area2})"
                    );
                } else {
                    assert!(
                        area2 > 0,
                        "glyph {gid} contour {ci} must be CCW (area2={area2})"
                    );
                }
            }
            assert_eq!(
                bbox,
                [pmin_x, pmin_y, pmax_x, pmax_y],
                "glyph {gid} bbox mismatch"
            );
        }

        let want_hmtx: [(u16, i16); 6] = [
            (1000, 100),
            (500, 0),
            (1000, 0),
            (1000, 0),
            (1000, 0),
            (1000, 0),
        ];
        assert_eq!(hmtx.len(), want_hmtx.len() * 4);
        for (gid, (adv, lsb)) in want_hmtx.into_iter().enumerate() {
            assert_eq!(be_u16(hmtx, gid * 4), adv, "glyph {gid} advance");
            assert_eq!(be_i16(hmtx, gid * 4 + 2), lsb, "glyph {gid} lsb");
        }
    }

    #[test]
    fn name_table_and_fontidx_read_family() {
        let font = bytes();
        let name = table(&font, b"name");
        assert_eq!(
            read_name_utf16be(name, 0).as_deref(),
            Some("Copyright VMMate. Drawn for VMMate.")
        );
        assert_eq!(read_name_utf16be(name, 1).as_deref(), Some(FAMILY));
        assert_eq!(read_name_utf16be(name, 2).as_deref(), Some("Regular"));
        assert_eq!(read_name_utf16be(name, 4).as_deref(), Some(FAMILY));
        assert_eq!(read_name_utf16be(name, 6).as_deref(), Some("VMMateSymbols"));

        // Verify vmmate-fontidx's sfnt reader accepts the font and preserves the family name.
        let src: &[u8] = &font;
        assert_eq!(vmmate_fontidx::sfnt::face_offsets(&src), Some(vec![0]));
        let face = vmmate_fontidx::sfnt::check(&src, 0).expect("vmmate-fontidx accepts the font");
        assert_eq!(read_name_utf16be(&face.name, 1).as_deref(), Some(FAMILY));
        assert_eq!(read_name_utf16be(&face.name, 2).as_deref(), Some("Regular"));
        assert_eq!(read_name_utf16be(&face.name, 4).as_deref(), Some(FAMILY));
        let blob = vmmate_fontidx::sfnt::blob(&src, &face).expect("blob built");
        let blob_name = vmmate_fontidx::synth::table(&blob, b"name").expect("name in blob");
        assert_eq!(read_name_utf16be(blob_name, 1).as_deref(), Some(FAMILY));
    }
}
