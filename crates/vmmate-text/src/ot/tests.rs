// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! OpenType tests: hand-built tables per lookup type, Wine's tag enumeration semantics, real
//! fonts read from disk, and truncation robustness. The helpers are shared with shape's tests.

use super::*;
use crate::types::{GOFFSET, SCRIPT_ANALYSIS};

// ---------------------------------------------------------------------------------------------
// test helpers: sfnt reading, a mock DC over a font's cmap, a table builder

/// The tables of one face of an sfnt/ttc file.
pub(crate) struct FontFile {
    data: Vec<u8>,
    dir: Vec<([u8; 4], usize, usize)>,
}

impl FontFile {
    pub fn open(path: &str) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let be16 = |o: usize| u16::from_be_bytes([data[o], data[o + 1]]) as usize;
        let be32 = |o: usize| {
            u32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as usize
        };
        let off = if &data[..4] == b"ttcf" { be32(12) } else { 0 };
        let dir = (0..be16(off + 4))
            .map(|i| {
                let r = off + 12 + 16 * i;
                (
                    [data[r], data[r + 1], data[r + 2], data[r + 3]],
                    be32(r + 8),
                    be32(r + 12),
                )
            })
            .collect();
        Some(Self { data, dir })
    }
    pub fn table(&self, tag: &[u8; 4]) -> Option<Vec<u8>> {
        let &(_, o, l) = self.dir.iter().find(|e| &e.0 == tag)?;
        self.data.get(o..o + l).map(<[u8]>::to_vec)
    }
    pub fn face(&self) -> OtFace {
        OtFace::new(
            self.table(b"GSUB"),
            self.table(b"GPOS"),
            self.table(b"GDEF"),
            self.table(b"cmap"),
        )
    }
    /// unitsPerEm from 'head'.
    pub fn units_per_em(&self) -> u32 {
        self.table(b"head")
            .map_or(2048, |h| u32::from(u16::from_be_bytes([h[18], h[19]])))
    }
}

/// A mock DC: GetGlyphIndicesW over the font's (3,1) cmap format 4.
pub(crate) struct MockDc {
    cmap: Vec<u8>,
    sub: usize,
    pub charset: u32,
}

impl MockDc {
    pub fn new(font: &FontFile) -> Self {
        let cmap = font.table(b"cmap").unwrap_or_default();
        let rd = Rd(&cmap);
        let sub = (0..i64::from(rd.u16(2)))
            .map(|i| 4 + 8 * i)
            .find(|&r| rd.u16(r) == 3 && rd.u16(r + 2) == 1)
            .map_or(usize::MAX, |r| rd.u32(r + 4) as usize);
        Self {
            cmap,
            sub,
            charset: 0,
        }
    }
    pub fn glyph(&self, c: u16) -> u16 {
        let rd = Rd(&self.cmap);
        let s = self.sub as i64;
        if rd.u16(s) != 4 {
            return 0;
        }
        let segs = i64::from(rd.u16(s + 6)) / 2;
        for i in 0..segs {
            let end = rd.u16(s + 14 + 2 * i);
            if c > end {
                continue;
            }
            let start = rd.u16(s + 16 + 2 * segs + 2 * i);
            if c < start {
                return 0;
            }
            let delta = rd.u16(s + 16 + 4 * segs + 2 * i);
            let ro_at = s + 16 + 6 * segs + 2 * i;
            let ro = rd.u16(ro_at);
            if ro == 0 {
                return c.wrapping_add(delta);
            }
            let g = rd.u16(ro_at + i64::from(ro) + 2 * i64::from(c - start));
            return if g == 0 { 0 } else { g.wrapping_add(delta) };
        }
        0
    }
}

impl crate::font::Dc for MockDc {
    fn glyph_indices(&self, chars: &[u16], out: &mut [u16], flags: u32) -> bool {
        for (o, &c) in out.iter_mut().zip(chars) {
            let g = self.glyph(c);
            *o = if g == 0 && flags & crate::font::GGI_MARK_NONEXISTING_GLYPHS != 0 {
                0xffff
            } else {
                g
            };
        }
        true
    }
    fn font_data(&self, _: u32, _: u32, _: Option<&mut [u8]>) -> u32 {
        crate::types::GDI_ERROR
    }
    fn text_metrics(&self) -> Option<crate::types::TEXTMETRICW> {
        None
    }
    fn outline_metrics(&self) -> Option<crate::types::OutlineMetrics> {
        None
    }
    fn logfont(&self) -> Option<crate::types::LOGFONTW> {
        None
    }
    fn char_abc_widths_i(&self, _: &[u16], _: &mut [crate::types::ABC]) -> bool {
        false
    }
    fn char_width_i(&self, _: &[u16], _: &mut [i32]) -> bool {
        false
    }
    fn char_abc_width_w(&self, _: u32, _: &mut crate::types::ABC) -> bool {
        false
    }
    fn text_charset_info(&self) -> (u32, crate::types::FONTSIGNATURE) {
        (self.charset, crate::types::FONTSIGNATURE::default())
    }
}

pub(crate) fn wine_fonts() -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => format!(
            "{home}/.vmmate/engines/wine-arm64x-wow-ref1/Wine.app/Contents/Resources/wine/share/wine/fonts"
        ),
        _ => String::from("\0"),
    }
}

/// Big-endian words.
pub(crate) fn be(words: &[u16]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_be_bytes()).collect()
}

/// Builds a GSUB/GPOS table: script `latn` (plus `arab`) with a default LangSys holding every
/// feature, the features, and lookups (type, subtables as byte blobs with subtable-relative
/// offsets).
pub(crate) fn layout_table(
    features: &[(&[u8; 4], &[u16])],
    lookups: &[(u16, Vec<Vec<u8>>)],
) -> Vec<u8> {
    let mut t = be(&[1, 0, 0, 0, 0]);
    let script_list = t.len();
    let nf = features.len() as u16;
    // ScriptList: 2 records -> Script (dflt LangSys at +4, no LangSysRecords) -> LangSys
    t.extend(be(&[2]));
    let rec = t.len();
    t.extend(b"arab");
    t.extend(be(&[0]));
    t.extend(b"latn");
    t.extend(be(&[0]));
    let script = t.len();
    t.extend(be(&[4, 0]));
    t.extend(be(&[0, 0xffff, nf]));
    t.extend(be(&(0..nf).collect::<Vec<_>>()));
    for r in [rec + 4, rec + 10] {
        t[r..r + 2].copy_from_slice(&((script - script_list) as u16).to_be_bytes());
    }
    // FeatureList
    let feature_list = t.len();
    t.extend(be(&[nf]));
    let frec = t.len();
    for (tag, _) in features {
        t.extend(*tag);
        t.extend(be(&[0]));
    }
    for (i, (_, l)) in features.iter().enumerate() {
        let off = (t.len() - feature_list) as u16;
        t[frec + 6 * i + 4..frec + 6 * i + 6].copy_from_slice(&off.to_be_bytes());
        t.extend(be(&[0, l.len() as u16]));
        t.extend(be(l));
    }
    // LookupList
    let lookup_list = t.len();
    t.extend(be(&[lookups.len() as u16]));
    let lrec = t.len();
    t.extend(be(&vec![0; lookups.len()]));
    for (i, (ty, subs)) in lookups.iter().enumerate() {
        let look = t.len();
        t[lrec + 2 * i..lrec + 2 * i + 2]
            .copy_from_slice(&((look - lookup_list) as u16).to_be_bytes());
        t.extend(be(&[*ty, 0, subs.len() as u16]));
        let srec = t.len();
        t.extend(be(&vec![0; subs.len()]));
        for (j, s) in subs.iter().enumerate() {
            let off = (t.len() - look) as u16;
            t[srec + 2 * j..srec + 2 * j + 2].copy_from_slice(&off.to_be_bytes());
            t.extend(s);
        }
    }
    t[4..6].copy_from_slice(&(script_list as u16).to_be_bytes());
    t[6..8].copy_from_slice(&(feature_list as u16).to_be_bytes());
    t[8..10].copy_from_slice(&(lookup_list as u16).to_be_bytes());
    t
}

fn gsub_face(lookups: &[(u16, Vec<Vec<u8>>)]) -> OtFace {
    let all: Vec<u16> = (0..lookups.len() as u16).collect();
    OtFace::new(
        Some(layout_table(&[(b"test", &all)], lookups)),
        None,
        None,
        None,
    )
}

fn run_gsub(face: &OtFace, lookup: u32, glyphs: &[u16], at: i32, dir: i32) -> (i32, Vec<u16>) {
    let mut g = glyphs.to_vec();
    g.resize(16, 0);
    let mut count = glyphs.len() as i32;
    let r = face.apply_gsub_lookup(lookup, &mut g, at, dir, &mut count);
    g.truncate(count as usize);
    (r, g)
}

// ---------------------------------------------------------------------------------------------
// GSUB

#[test]
fn gsub_single() {
    // format 1: coverage {5}, delta +10; format 2: coverage {6, 7} -> {60, 7}
    let f1 = be(&[1, 6, 10, 1, 1, 5]);
    let f2 = be(&[2, 10, 2, 60, 7, 1, 2, 6, 7]);
    let face = gsub_face(&[(1, vec![f1, f2])]);
    assert_eq!(run_gsub(&face, 0, &[5, 6], 0, 1), (1, vec![15, 6]));
    assert_eq!(run_gsub(&face, 0, &[5, 6], 1, 1), (2, vec![5, 60]));
    assert_eq!(
        run_gsub(&face, 0, &[7], 0, 1).0,
        GSUB_E_NOGLYPH,
        "same glyph is no substitution"
    );
    assert_eq!(run_gsub(&face, 0, &[8], 0, 1).0, GSUB_E_NOGLYPH);
    assert_eq!(run_gsub(&face, 0, &[5, 6], 0, -1), (-1, vec![15, 6]));
}

#[test]
fn gsub_multiple_and_alternate() {
    // multiple: coverage {3} -> [30, 31, 32]
    let m = be(&[1, 8, 1, 14, 1, 1, 3, 3, 30, 31, 32]);
    // alternate: coverage {4} -> alternates [40, 41]
    let a = be(&[1, 8, 1, 14, 1, 1, 4, 2, 40, 41]);
    let face = gsub_face(&[(2, vec![m]), (3, vec![a])]);
    assert_eq!(
        run_gsub(&face, 0, &[1, 3, 2], 1, 1),
        (4, vec![1, 30, 31, 32, 2])
    );
    assert_eq!(
        run_gsub(&face, 0, &[1, 3, 2], 1, -1),
        (0, vec![1, 32, 31, 30, 2])
    );
    assert_eq!(run_gsub(&face, 1, &[4], 0, 1), (1, vec![40]));
}

#[test]
fn gsub_ligature() {
    // coverage {10}; set: lig 100 = 10 11 12, lig 101 = 10 11
    let lig = be(&[1, 8, 1, 14, 1, 1, 10, 2, 6, 14, 100, 3, 11, 12, 101, 2, 11]);
    let face = gsub_face(&[(4, vec![lig])]);
    assert_eq!(
        run_gsub(&face, 0, &[10, 11, 12, 5], 0, 1),
        (1, vec![100, 5])
    );
    assert_eq!(run_gsub(&face, 0, &[10, 11, 5], 0, 1), (1, vec![101, 5]));
    assert_eq!(run_gsub(&face, 0, &[10, 5], 0, 1).0, GSUB_E_NOGLYPH);
    // right to left: components before the first glyph
    assert_eq!(run_gsub(&face, 0, &[11, 10], 1, -1), (-1, vec![101]));
}

#[test]
fn gsub_context_and_chain() {
    // lookup 0: single delta +1 for coverage {2}
    let single = be(&[1, 6, 1, 1, 1, 2]);
    // lookup 1: context format 1: coverage {1}, rule [1, 2] -> lookup 0 at sequence 1
    let ctx1 = be(&[1, 8, 1, 14, 1, 1, 1, 1, 4, 2, 1, 2, 1, 0]);
    // lookup 2: chain format 3: backtrack {9}, input {1}, lookahead {2}; at 0 -> lookup 0 ... (applies to input glyph 1: not covered by lookup 0 -> NOGLYPH)
    //           so use sequence 0 with lookup 3 below
    let chain3 = be(&[3, 1, 20, 1, 26, 1, 32, 1, 0, 3, 1, 1, 9, 1, 1, 1, 1, 1, 2]);
    // lookup 3: single delta +5 for coverage {1}
    let single1 = be(&[1, 6, 5, 1, 1, 1]);
    // lookup 4: chain format 2: classes (input: 1 -> class 1), backtrack/lookahead class 0 all;
    //           rule for class 1: no backtrack, input [1, 0], no lookahead -> lookup 3 at 0
    let chain2 = be(&[
        2, 16, 22, 22, 22, 2, 0, 30, 1, 1, 1, 1, 1, 1, 1, 1, 4, 0, 2, 0, 0, 1, 0, 3,
    ]);
    let face = gsub_face(&[
        (1, vec![single]),
        (5, vec![ctx1]),
        (6, vec![chain3]),
        (1, vec![single1]),
        (6, vec![chain2]),
    ]);
    assert_eq!(run_gsub(&face, 1, &[1, 2], 0, 1), (2, vec![1, 3]));
    assert_eq!(run_gsub(&face, 1, &[1, 4], 0, 1).0, GSUB_E_NOGLYPH);
    // chain 3 needs the backtrack glyph 9 before and lookahead 2 after
    assert_eq!(run_gsub(&face, 2, &[9, 1, 2], 1, 1), (2, vec![9, 6, 2]));
    assert_eq!(run_gsub(&face, 2, &[8, 1, 2], 1, 1).0, GSUB_E_NOGLYPH);
    assert_eq!(
        run_gsub(&face, 2, &[1, 2], 0, 1).0,
        GSUB_E_NOGLYPH,
        "backtrack outside the run"
    );
    assert_eq!(run_gsub(&face, 4, &[1, 7], 0, 1), (1, vec![6, 7]));
    assert_eq!(
        run_gsub(&face, 4, &[1], 0, 1).0,
        GSUB_E_NOGLYPH,
        "input beyond the run"
    );
}

#[test]
fn gsub_extension() {
    let single = be(&[1, 6, 10, 1, 1, 5]);
    let mut ext = be(&[1, 1, 0, 8]);
    ext.extend(single);
    let face = gsub_face(&[(7, vec![ext])]);
    assert_eq!(run_gsub(&face, 0, &[5], 0, 1), (1, vec![15]));
    // a lookup index past LookupCount reads the following words like Wine and must not panic
    let _ = run_gsub(&face, 40000, &[5], 0, 1);
}

// ---------------------------------------------------------------------------------------------
// GPOS

fn analysis(rtl: bool) -> SCRIPT_ANALYSIS {
    let mut a = SCRIPT_ANALYSIS::default();
    a.set_fRTL(u16::from(rtl));
    a
}

fn run_gpos(
    face: &OtFace,
    lookup: u32,
    glyphs: &[u16],
    at: u32,
    rtl: bool,
) -> (u32, Vec<i32>, Vec<GOFFSET>) {
    let a = analysis(rtl);
    let run = GposRun {
        metrics: GposMetrics {
            em_height: 16,
            em_square: 2048,
        },
        analysis: &a,
        glyphs,
        glyph_count: glyphs.len() as u32,
        gdef_classes: None,
    };
    let mut adv = vec![100; glyphs.len()];
    let mut off = vec![GOFFSET::default(); glyphs.len()];
    let r = face.apply_gpos_lookup(&run, &mut adv, lookup, at, &mut off);
    (r, adv, off)
}

fn gpos_face(lookups: &[(u16, Vec<Vec<u8>>)], gdef: Option<Vec<u8>>) -> OtFace {
    let all: Vec<u16> = (0..lookups.len() as u16).collect();
    OtFace::new(
        None,
        Some(layout_table(&[(b"kern", &all)], lookups)),
        gdef,
        None,
    )
}

#[test]
fn gpos_single_and_pair() {
    // single format 1: coverage {3}: XPlacement 128, XAdvance -256
    let single = be(&[1, 10, 5, 128, (-256i16) as u16, 1, 1, 3]);
    // pair format 1: coverage {1}; pair set: second 2 -> XAdvance -512 (format1 = 4, format2 = 0)
    let pair1 = be(&[1, 12, 4, 0, 1, 24, 1, 1, 1, 0, 0, 0, 1, 2, (-512i16) as u16]);
    // pair format 2: coverage {5}; classdef1 {5: 1}, classdef2 {6: 1}; 2x2 records of XAdvance
    let pair2 = be(&[
        2,
        24,
        4,
        0,
        30,
        38,
        2,
        2,
        0,
        0,
        0,
        (-1024i16) as u16,
        1,
        1,
        5,
        1,
        5,
        1,
        1,
        1,
        6,
        1,
        1,
    ]);
    let face = gpos_face(
        &[(1, vec![single]), (2, vec![pair1]), (2, vec![pair2])],
        None,
    );
    let (r, adv, off) = run_gpos(&face, 0, &[3], 0, false);
    assert_eq!((r, adv[0], off[0].du), (1, 98, 1)); // 128*16/2048 = 1, -256*16/2048 = -2
    let (r, adv, _) = run_gpos(&face, 1, &[1, 2], 0, false);
    assert_eq!((r, adv.clone()), (1, vec![96, 100]));
    let (_, adv, _) = run_gpos(&face, 1, &[1, 3], 0, false);
    assert_eq!(adv, vec![100, 100]);
    let (_, adv, _) = run_gpos(&face, 2, &[5, 6], 0, false);
    assert_eq!(adv, vec![92, 100]);
    let (_, adv, _) = run_gpos(&face, 2, &[5, 7], 0, false);
    assert_eq!(adv, vec![100, 100], "class 0 x class 0 record is zero");
    // last glyph: no pair
    assert_eq!(run_gpos(&face, 1, &[1], 0, false).0, 1);
}

#[test]
fn gpos_mark_to_base_and_cursive() {
    // mark to base: mark coverage {9}, base coverage {1}, 1 class; mark anchor (0, 100);
    // base anchor (500, 1000)
    let mb = be(&[
        1, 12, 18, 1, 24, 36, 1, 1, 9, 1, 1, 1, 1, 0, 6, 1, 0, 100, 1, 4, 1, 500, 1000,
    ]);
    let mut gdef = be(&[1, 0, 12, 0, 0, 0]);
    gdef.extend(be(&[2, 1, 9, 9, 3]));
    let face = gpos_face(&[(4, vec![mb])], Some(gdef));
    let (_, _, off) = run_gpos(&face, 0, &[1, 9], 1, false);
    // (500 - 0) * 16 / 2048 = 3.9 -> 4, minus the base advance 100; (1000 - 100) * 16 / 2048 = 7.03 -> 7
    assert_eq!((off[1].du, off[1].dv), (4 - 100, 7));
    // a mark after a mark skips back to the base through GDEF
    let (_, _, off) = run_gpos(&face, 0, &[1, 9, 9], 2, false);
    assert_eq!(off[2].dv, 7);
}

#[test]
fn device_table_values() {
    // StartSize 10, EndSize 12, format 2 (4-bit), deltas stored in host order like Wine reads
    let mut d = be(&[10, 12, 2]);
    d.extend([0x12u8, 0x34, 0, 0, 0x05, 0, 0, 0, 0x0e, 0]);
    let rd = Rd(&d);
    let v: Vec<i32> = (9..=13)
        .map(|p| super::gpos::test_device_value(rd, 0, p))
        .collect();
    // index = (ppem - 10) << 2, value = (raw[index/2] << index%2) & 0xf with raw = 0x3412
    assert_eq!(v, vec![0, 2, 5, -2, 0]);
}

// ---------------------------------------------------------------------------------------------
// script / language / feature lists

#[test]
fn tag_enumeration() {
    let face = gsub_face(&[(1, vec![be(&[1, 6, 1, 1, 1, 2])])]);
    let mut tags = [0u32; 4];
    let mut n = 0;
    assert_eq!(face.script_tags(0, 4, &mut tags, &mut n), S_OK);
    assert_eq!((n, tags[0], tags[1]), (2, ms(b"arab"), ms(b"latn")));
    assert_eq!(face.script_tags(0, 1, &mut tags, &mut n), E_OUTOFMEMORY);
    assert_eq!(
        face.script_tags(ms(b"cyrl"), 4, &mut tags, &mut n),
        USP_E_SCRIPT_NOT_IN_FONT
    );
    assert_eq!(
        face.language_tags(ms(b"latn"), 0, 4, &mut tags, &mut n),
        S_OK
    );
    assert_eq!((n, tags[0]), (1, ms(b"dflt")));
    assert_eq!(
        face.language_tags(ms(b"cyrl"), 0, 4, &mut tags, &mut n),
        E_INVALIDARG
    );
    assert_eq!(
        face.feature_tags(ms(b"latn"), ms(b"dflt"), false, 0, 4, &mut tags, &mut n),
        S_OK
    );
    assert_eq!((n, tags[0]), (1, ms(b"test")));
    assert!(
        face.find_feature(ms(b"latn"), ms(b"dflt"), ms(b"test"), FEATURE_GSUB_TABLE)
            .is_some()
    );
    assert!(
        face.find_feature(ms(b"latn"), ms(b"dflt"), ms(b"test"), FEATURE_GPOS_TABLE)
            .is_none()
    );
    assert!(
        face.find_feature(ms(b"latn"), ms(b"deu "), ms(b"test"), 0)
            .is_none()
    );
}

fn ms(t: &[u8; 4]) -> u32 {
    crate::types::ms_tag(t)
}

// ---------------------------------------------------------------------------------------------
// real fonts and robustness

#[test]
fn real_font_tables() {
    let Some(font) = FontFile::open(&format!("{}/tahoma.ttf", wine_fonts())) else {
        return;
    };
    let face = font.face();
    assert!(face.has_gsub() && face.has_gpos() && face.has_gdef());
    let mut tags = [0u32; 16];
    let mut n = 0;
    assert_eq!(face.script_tags(0, 16, &mut tags, &mut n), S_OK);
    assert!(
        n > 0 && tags[..n as usize].contains(&ms(b"latn")),
        "{:x?}",
        &tags[..n as usize]
    );
    // kerning exists for Latin
    assert!(
        face.find_feature(ms(b"latn"), ms(b"dflt"), ms(b"kern"), FEATURE_GPOS_TABLE)
            .is_some()
    );
}

/// Every lookup of every Mac system font compiles inside its table's compile
/// allowance (it changes results only when exhausted, which a real font must never do), and
/// GPOS keeps its first-subtable shortcuts.
#[test]
fn real_fonts_compile_within_their_allowance() {
    let mut paths = vec![];
    for d in [
        "/System/Library/Fonts",
        "/System/Library/Fonts/Supplemental",
    ] {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            let ext = p
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(ext.as_str(), "ttf" | "otf" | "ttc")
                && e.metadata().is_ok_and(|m| m.len() < 64 << 20)
            {
                paths.push(p);
            }
        }
    }
    let (mut tables, mut worst) = (0, (f64::MAX, String::new()));
    for p in paths {
        let Some(font) = FontFile::open(&p.to_string_lossy()) else {
            continue;
        };
        let (gsub, gpos) = font.face().compile_all();
        for (tag, len, left, missing) in [
            (
                b"GSUB",
                font.table(b"GSUB").map_or(0, |t| t.len()),
                gsub.map(|g| g.1),
                0,
            ),
            (
                b"GPOS",
                font.table(b"GPOS").map_or(0, |t| t.len()),
                gpos.map(|g| g.1),
                gpos.map_or(0, |g| g.2),
            ),
        ] {
            let Some(left) = left else { continue };
            tables += 1;
            let budget = Budget::new(len).left() as f64;
            let frac = left as f64 / budget;
            let name = format!("{} {}", p.display(), String::from_utf8_lossy(tag));
            assert!(
                frac > 0.5,
                "{name}: {len} bytes of table left {left} of {budget} bytes"
            );
            assert_eq!(missing, 0, "{name}: lookups without first-subtable tables");
            if frac < worst.0 {
                worst = (frac, name);
            }
        }
    }
    println!(
        "{tables} tables; least allowance left: {:.1} % ({})",
        worst.0 * 100.0,
        worst.1
    );
}

/// Every prefix of every table (and some byte flips) must parse and apply without panicking.
#[test]
fn truncated_and_corrupt_tables_never_panic() {
    let mut fonts = vec![format!("{}/tahoma.ttf", wine_fonts())];
    fonts.push("/System/Library/Fonts/Supplemental/Tahoma.ttf".into());
    for path in fonts {
        let Some(font) = FontFile::open(&path) else {
            continue;
        };
        let tables: Vec<Vec<u8>> = [b"GSUB", b"GPOS", b"GDEF", b"cmap"]
            .iter()
            .map(|t| font.table(t).unwrap_or_default())
            .collect();
        let glyphs: Vec<u16> = (0..24).map(|i| (i * 37 % 300) as u16).collect();
        let exercise = |face: &OtFace| {
            for l in 0..8u32 {
                for at in 0..glyphs.len() as i32 {
                    let mut g = glyphs.clone();
                    g.resize(64, 0);
                    let mut count = glyphs.len() as i32;
                    let _ = face.apply_gsub_lookup(
                        l,
                        &mut g,
                        at,
                        if l % 2 == 0 { 1 } else { -1 },
                        &mut count,
                    );
                    let a = analysis(l % 3 == 0);
                    let run = GposRun {
                        metrics: GposMetrics {
                            em_height: 16,
                            em_square: 2048,
                        },
                        analysis: &a,
                        glyphs: &glyphs,
                        glyph_count: glyphs.len() as u32,
                        gdef_classes: None,
                    };
                    let mut adv = vec![0; glyphs.len()];
                    let mut off = vec![GOFFSET::default(); glyphs.len()];
                    let _ = face.apply_gpos_lookup(&run, &mut adv, l, at as u32, &mut off);
                }
            }
            let mut tags = [0u32; 8];
            let mut n = 0;
            let _ = face.script_tags(0, 8, &mut tags, &mut n);
            for s in [ms(b"latn"), ms(b"arab"), ms(b"DFLT")] {
                let _ = face.language_tags(s, 0, 8, &mut tags, &mut n);
                let _ = face.feature_tags(s, ms(b"dflt"), false, 0, 8, &mut tags, &mut n);
            }
            let _ = face.cmap12_glyph(0x1f600);
        };
        for which in 0..4 {
            let full = &tables[which];
            let step = (full.len() / 97).max(1);
            for cut in (0..full.len()).step_by(step) {
                let mut t: Vec<Option<Vec<u8>>> = tables.iter().map(|t| Some(t.clone())).collect();
                t[which] = Some(full[..cut].to_vec());
                let [a, b, c, d]: [Option<Vec<u8>>; 4] =
                    t.try_into().unwrap_or_else(|_| unreachable!());
                exercise(&OtFace::new(a, b, c, d));
            }
            // byte flips through the table
            let mut seed = 0x9e37_79b9u32;
            for _ in 0..40 {
                let mut t = full.clone();
                for _ in 0..8 {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    if !t.is_empty() {
                        let i = seed as usize % t.len();
                        t[i] = (seed >> 24) as u8;
                    }
                }
                let mut all: Vec<Option<Vec<u8>>> =
                    tables.iter().map(|t| Some(t.clone())).collect();
                all[which] = Some(t);
                let [a, b, c, d]: [Option<Vec<u8>>; 4] =
                    all.try_into().unwrap_or_else(|_| unreachable!());
                exercise(&OtFace::new(a, b, c, d));
            }
        }
    }
}

#[test]
fn cmap12_lookup() {
    // cmap with one (3,10) format 12 subtable: groups [0x1F600..0x1F602 -> 50], [0x20000 -> 7]
    let mut c = be(&[0, 1, 3, 10, 0, 12]);
    c.extend(be(&[12, 0, 0, 40, 0, 0, 0, 2]));
    for (s, e, g) in [(0x1f600u32, 0x1f602u32, 50u32), (0x20000, 0x20000, 7)] {
        for v in [s, e, g] {
            c.extend(v.to_be_bytes());
        }
    }
    let face = OtFace::new(None, None, None, Some(c));
    assert_eq!(face.cmap12_glyph(0x1f601), Some(51));
    assert_eq!(face.cmap12_glyph(0x20000), Some(7));
    assert_eq!(face.cmap12_glyph(0x1f603), None);
}

#[test]
fn face_is_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<OtFace>();
}
