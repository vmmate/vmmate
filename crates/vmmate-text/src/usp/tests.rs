// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! ScriptShapeOpenType/ScriptPlaceOpenType through a script cache over synthetic fonts: glyph
//! buffer bounds (cMaxGlyphs), the per-call operation budget against malicious lookups, the face
//! and instance caches, and fuzzing with malformed GSUB/GPOS tables.

use super::*;
use crate::font::GGI_MARK_NONEXISTING_GLYPHS;
use crate::ot::tests::{be, layout_table};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A DC over synthetic tables: glyph = (char & 0xff) + 10, every glyph 10 units wide.
struct FakeDc {
    tables: HashMap<u32, Vec<u8>>,
    face: [u16; 32],
    xform: [u32; 12],
    /// a real font's cmap (else glyph = (char & 0xff) + 10)
    cmap: Option<crate::ot::tests::MockDc>,
}

impl FakeDc {
    /// `id` makes the face unique (name and `head` bytes) so tests never share caches.
    fn new(id: u32, gsub: Option<Vec<u8>>, gpos: Option<Vec<u8>>) -> Self {
        let mut tables = HashMap::new();
        let mut head = vec![0u8; 54];
        head[..4].copy_from_slice(&id.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        tables.insert(ms_tag(b"head"), head);
        if let Some(t) = gsub {
            tables.insert(ms_tag(b"GSUB"), t);
        }
        if let Some(t) = gpos {
            tables.insert(ms_tag(b"GPOS"), t);
        }
        let mut face = [0u16; 32];
        for (i, c) in format!("wx1b-test-{id}").encode_utf16().enumerate() {
            face[i] = c;
        }
        Self {
            tables,
            face,
            xform: [0; 12],
            cmap: None,
        }
    }
    /// A face over a real font file's GSUB/GPOS and cmap (None when the file is missing).
    fn from_file(id: u32, path: &str) -> Option<Self> {
        let font = crate::ot::tests::FontFile::open(path)?;
        let mut dc = Self::new(id, font.table(b"GSUB"), font.table(b"GPOS"));
        if let Some(t) = font.table(b"GDEF") {
            dc.tables.insert(ms_tag(b"GDEF"), t);
        }
        dc.cmap = Some(crate::ot::tests::MockDc::new(&font));
        Some(dc)
    }
    fn glyph(c: u16) -> u16 {
        (c & 0xff) + 10
    }
}

impl Dc for FakeDc {
    fn glyph_indices(&self, chars: &[u16], out: &mut [u16], flags: u32) -> bool {
        for (o, &c) in out.iter_mut().zip(chars) {
            *o = if c == 0x200B || c == 0xF71B || c == 0x0640 {
                if flags & GGI_MARK_NONEXISTING_GLYPHS != 0 {
                    0xffff
                } else {
                    0
                }
            } else if let Some(m) = &self.cmap {
                m.glyph(c)
            } else {
                Self::glyph(c)
            };
        }
        true
    }
    fn font_data(&self, tag: u32, offset: u32, buf: Option<&mut [u8]>) -> u32 {
        let Some(t) = self.tables.get(&tag) else {
            return GDI_ERROR;
        };
        match buf {
            None => t.len() as u32,
            Some(b) => {
                let t = t.get(offset as usize..).unwrap_or_default();
                let n = b.len().min(t.len());
                b[..n].copy_from_slice(&t[..n]);
                n as u32
            }
        }
    }
    fn text_metrics(&self) -> Option<TEXTMETRICW> {
        Some(TEXTMETRICW {
            tmHeight: 1000,
            tmAscent: 800,
            tmDescent: 200,
            tmPitchAndFamily: TMPF_TRUETYPE,
            ..Default::default()
        })
    }
    fn outline_metrics(&self) -> Option<OutlineMetrics> {
        Some(OutlineMetrics {
            otmTextMetrics: self.text_metrics()?,
            otmEMSquare: 1000,
            otmAscent: 800,
            otmDescent: 200,
        })
    }
    fn logfont(&self) -> Option<LOGFONTW> {
        Some(LOGFONTW {
            lfHeight: -1000,
            lfFaceName: self.face,
            ..Default::default()
        })
    }
    fn char_abc_widths_i(&self, glyphs: &[u16], out: &mut [ABC]) -> bool {
        for o in out.iter_mut().take(glyphs.len()) {
            *o = ABC {
                abcA: 0,
                abcB: 10,
                abcC: 0,
            };
        }
        true
    }
    fn char_width_i(&self, glyphs: &[u16], out: &mut [i32]) -> bool {
        out[..glyphs.len()].fill(10);
        true
    }
    fn char_abc_width_w(&self, _: u32, out: &mut ABC) -> bool {
        *out = ABC {
            abcA: 0,
            abcB: 10,
            abcC: 0,
        };
        true
    }
    fn text_charset_info(&self) -> (u32, FONTSIGNATURE) {
        (0, FONTSIGNATURE::default())
    }
    fn transform_key(&self) -> [u32; 12] {
        self.xform
    }
}

impl TextDc for FakeDc {
    fn ext_text_out(
        &self,
        _: i32,
        _: i32,
        _: u32,
        _: Option<&RECT>,
        _: &[u16],
        _: Option<&[i32]>,
    ) -> bool {
        true
    }
    fn char_width32_w(&self, _: u32) -> Option<i32> {
        Some(10)
    }
    fn create_font(&self, _: &LOGFONTW) -> usize {
        0
    }
    fn select_object(&self, _: usize) -> usize {
        0
    }
    fn delete_object(&self, _: usize) {}
    fn fallback_face(&self, _: u16) -> [u16; 32] {
        [0; 32]
    }
    fn bk_mode(&self) -> i32 {
        1
    }
    fn set_bk_mode(&self, _: i32) -> i32 {
        1
    }
    fn bk_color(&self) -> u32 {
        0
    }
    fn set_bk_color(&self, _: u32) -> u32 {
        0
    }
    fn text_color(&self) -> u32 {
        0
    }
    fn set_text_color(&self, _: u32) -> u32 {
        0
    }
    fn sys_color(&self, _: i32) -> u32 {
        0
    }
}

fn analysis(e: u16) -> SCRIPT_ANALYSIS {
    let mut a = script::info(e).a;
    a.set_eScript(e);
    a
}

struct Shaped {
    hr: HRESULT,
    glyphs: Vec<u16>,
    props: Vec<SCRIPT_GLYPHPROP>,
    log_clust: Vec<u16>,
}

/// ScriptShapeOpenType (then ScriptPlaceOpenType on success) with the script tag forced to
/// `latn`, the synthetic tables' script.
fn shape_ot(dc: &FakeDc, e: u16, text: &[u16], max_glyphs: usize) -> Shaped {
    shape_ot_tag(dc, e, ms_tag(b"latn"), text, max_glyphs)
}

/// [`shape_ot`] with script tag `tag`. Checks the log_clust invariant: every entry indexes a
/// glyph the caller got (`n_glyphs` on success, cMaxGlyphs on E_OUTOFMEMORY).
fn shape_ot_tag(dc: &FakeDc, e: u16, tag: u32, text: &[u16], max_glyphs: usize) -> Shaped {
    shape_ot_sa(dc, analysis(e), tag, text, max_glyphs)
}

/// [`shape_ot_tag`] with the caller's analysis.
fn shape_ot_sa(
    dc: &FakeDc,
    mut sa: SCRIPT_ANALYSIS,
    tag: u32,
    text: &[u16],
    max_glyphs: usize,
) -> Shaped {
    let mut h: Handle = core::ptr::null();
    assert_eq!(init_cache(Some(dc), Some(&mut h)), S_OK);
    // SAFETY: just initialised.
    let sc = unsafe { cache_ref(h) };
    let n = text.len();
    let mut log_clust = vec![0u16; n];
    let mut cp = vec![SCRIPT_CHARPROP(0); n];
    let mut glyphs = vec![0u16; max_glyphs];
    let mut gp = vec![SCRIPT_GLYPHPROP::default(); max_glyphs];
    let mut ng = n as i32;
    let hr = shape_open_type(
        Some(dc),
        sc,
        Some(&mut sa),
        tag,
        0,
        text,
        max_glyphs as i32,
        &mut log_clust,
        &mut cp,
        &mut glyphs,
        &mut gp,
        &mut ng,
    );
    assert!(
        ng >= 0 && ng as usize <= max_glyphs,
        "n_glyphs {ng} > cMaxGlyphs {max_glyphs}"
    );
    let ng = ng as usize;
    let bound = if hr == S_OK {
        ng
    } else if hr == E_OUTOFMEMORY {
        max_glyphs
    } else {
        usize::MAX
    };
    assert!(
        log_clust.iter().all(|&c| usize::from(c) < bound),
        "log_clust {log_clust:?} past {bound} glyphs (hr {hr:#x})"
    );
    if hr == S_OK && ng > 0 {
        let mut adv = vec![0i32; ng];
        let mut go = vec![GOFFSET::default(); ng];
        let mut abc = ABC::default();
        let _ = place_open_type(
            Some(dc),
            sc,
            &sa,
            tag,
            0,
            &glyphs[..ng],
            &gp[..ng],
            Some(&mut adv),
            &mut go,
            Some(&mut abc),
        );
    }
    // SAFETY: our handle.
    let _ = unsafe { free_cache(Some(&mut h)) };
    glyphs.truncate(ng);
    gp.truncate(ng);
    Shaped {
        hr,
        glyphs,
        props: gp,
        log_clust,
    }
}

const SARA_AM: u16 = 0x0E33;
const KO_KAI: u16 = 0x0E01;

/// GSUB `ccmp`: SARA AM -> NIKHAHIT + SARA AA (Tahoma's decomposition, 1 -> 2).
fn thai_ccmp() -> Vec<u8> {
    let am = FakeDc::glyph(SARA_AM);
    // MultipleSubst format 1: coverage at 8 ({am}), one sequence at 14 -> 2 glyphs
    let m = be(&[
        1,
        8,
        1,
        14,
        1,
        1,
        am,
        2,
        FakeDc::glyph(0x0E4D),
        FakeDc::glyph(0x0E32),
    ]);
    layout_table(&[(b"ccmp", &[0])], &[(2, vec![m])])
}

#[test]
fn thai_sara_am_past_max_glyphs_is_out_of_memory() {
    let dc = FakeDc::new(1, Some(thai_ccmp()), None);
    let text = [KO_KAI, SARA_AM];
    // cMaxGlyphs == cChars: the decomposition does not fit (native: E_OUTOFMEMORY; Wine overruns)
    let r = shape_ot(&dc, script::SCRIPT_THAI, &text, text.len());
    assert_eq!(r.hr, E_OUTOFMEMORY);
    // with room it shapes to three glyphs
    let r = shape_ot(&dc, script::SCRIPT_THAI, &text, text.len() + 1);
    assert_eq!(r.hr, S_OK);
    assert_eq!(
        r.glyphs,
        [
            FakeDc::glyph(KO_KAI),
            FakeDc::glyph(0x0E4D),
            FakeDc::glyph(0x0E32)
        ]
    );
    assert_eq!(r.props.len(), 3);
    // a long run of syllables with cMaxGlyphs == cChars, one short, then exactly enough
    let text: Vec<u16> = [KO_KAI, SARA_AM].repeat(150);
    let r = shape_ot(&dc, script::SCRIPT_THAI, &text, text.len());
    assert_eq!(r.hr, E_OUTOFMEMORY);
    let r = shape_ot(&dc, script::SCRIPT_THAI, &text, 449);
    assert_eq!(r.hr, E_OUTOFMEMORY);
    let r = shape_ot(&dc, script::SCRIPT_THAI, &text, 450);
    assert_eq!(r.hr, S_OK);
    assert_eq!(r.glyphs.len(), 450);
}

/// `t` (a [`layout_table`]) with its `latn` script record retagged `tag` (records stay
/// unsorted when they would sort differently: a hostile font may do that too).
fn retag(mut t: Vec<u8>, tag: &[u8; 4]) -> Vec<u8> {
    if let Some(i) = t[..t.len().min(40)].windows(4).position(|w| w == b"latn") {
        t[i..i + 4].copy_from_slice(tag);
    }
    t
}

/// ScriptStringAnalyse as the face does it (itemize, Rust path only), None when it declines.
fn analyse(dc: &FakeDc, text: &[u16], flags: u32) -> Option<Box<StringAnalysis>> {
    let nls = crate::itemize::tests::SimpleNls;
    let num = text.len() + 1;
    let mut items = vec![SCRIPT_ITEM::default(); num];
    let mut cnt = 0;
    let (ctl, st) = (SCRIPT_CONTROL::default(), SCRIPT_STATE::default());
    let hr = crate::itemize::itemize(
        &nls,
        text,
        num as i32,
        Some(&ctl),
        Some(&st),
        &mut items,
        None,
        &mut cnt,
    );
    if hr < 0 {
        return None;
    }
    items.truncate(cnt as usize + 1);
    if !analysis_supported(&items[..cnt as usize]) {
        return None;
    }
    let args = AnalyseArgs {
        hdc: 1,
        chars: text,
        flags,
        control: Some(ctl),
        state: Some(st),
        tabdef: None,
    };
    string_analyse(Some(dc), &nls, &args, items, cnt).ok()
}

/// Every ScriptString* query of an analysis (the calls that index glyphs through log_clust),
/// after checking that every log_clust entry is below its item's n_glyphs. Frees it.
fn exercise(dc: &FakeDc, mut a: Box<StringAnalysis>, n: usize) {
    for (i, g) in a.glyphs.iter().enumerate() {
        let ng = usize::try_from(g.n_glyphs).unwrap_or(0);
        assert!(ng <= g.advances.len() && ng <= g.sva.len() && ng <= g.glyphs.len());
        assert!(
            g.log_clust.iter().all(|&c| usize::from(c) < ng),
            "item {i}: log_clust {:?} past n_glyphs {ng}",
            g.log_clust
        );
    }
    let mut dx = vec![0i32; n];
    let _ = a.logical_widths(&mut dx);
    for cp in 0..=n as i32 {
        let _ = a.cp_to_x(cp, false);
        let _ = a.cp_to_x(cp, true);
    }
    for x in [-5, 0, 7, 50, 333, 10_000] {
        let _ = a.x_to_cp(x);
    }
    let _ = a.size();
    let mut order = vec![0u32; a.n_items.max(0) as usize];
    let _ = a.order(&mut order);
    let _ = a.out(dc, 0, 0, 0, None, 0, n as i32, false);
    let _ = a.out(dc, 0, 0, 0, None, 1, n as i32 / 2, false);
    let _ = a.validate();
    let _ = a.free(&|_| {});
}

/// The WX-1b re-review repro: ScriptStringAnalyse(SSA_GLYPHS) over >= 33 SARA AM grows the
/// run past its 1.5n+16 glyph buffer; native retries with a larger one. Before the fix the
/// analysis kept log_clust entries up to 3n+15 with n_glyphs = 1.5n+16 and
/// ScriptStringGetLogicalWidths/Out read advances out of bounds (panic = abort).
#[test]
fn string_analyse_thai_sara_am_grows_past_its_buffer() {
    let dc = FakeDc::new(3, Some(retag(thai_ccmp(), b"thai")), None);
    for n in [1, 32, 33, 40, 200] {
        let text = vec![SARA_AM; n];
        let a = analyse(&dc, &text, SSA_GLYPHS).expect("Thai takes the Rust path");
        assert_eq!(a.n_items, 1);
        // every SARA AM decomposed (two glyphs; Thai shaping adds dotted circles for the
        // marks without a base): past the 1.5n+16 first buffer from 32 on
        let ng = a.glyphs[0].n_glyphs as usize;
        assert!(ng >= 2 * n, "n {n}: {ng} glyphs");
        assert!(n < 32 || ng > n * 3 / 2 + 16, "n {n}: {ng} glyphs");
        exercise(&dc, a, n);
    }
}

/// A MultipleSubst that grows a glyph by 1000 (the count far past any buffer).
#[test]
fn huge_multiple_substitution_stays_in_buffer() {
    let mut words = vec![1, 8, 1, 14, 1, 1, FakeDc::glyph(u16::from(b'a')), 1000];
    words.extend(std::iter::repeat_n(7u16, 1000));
    let t = layout_table(
        &[(b"ccmp", &[0]), (b"liga", &[0])],
        &[(2, vec![be(&words)])],
    );
    let dc = FakeDc::new(2, Some(t), None);
    let text: Vec<u16> = "aaaa".encode_utf16().collect();
    for max in [4, 5, 16, 1000, 1003, 4100] {
        let r = shape_ot(&dc, script::SCRIPT_LATIN, &text, max);
        assert!(
            r.hr == S_OK || r.hr == E_OUTOFMEMORY,
            "max {max}: {:#x}",
            r.hr
        );
    }
}

/// A few dozen bytes of GSUB: lookup 0 is a contextual rule on one glyph whose `records`
/// records all call lookup 0 again at the same glyph: bounded in depth (32), exponential in
/// breadth. `ty` 5 (ContextSubst format 1) or 6 (ChainContextSubst format 3).
fn exponential_gsub(records: u16, ty: u16) -> Vec<u8> {
    let g = FakeDc::glyph(u16::from(b'a'));
    let mut w: Vec<u16> = if ty == 5 {
        // format 1, coverage at 8, 1 rule set at 14; coverage {g}; set: 1 rule at +4;
        // rule: glyphCount 1, substCount n
        vec![1, 8, 1, 14, 1, 1, g, 1, 4, 1, records]
    } else {
        // format 3, no backtrack, 1 input coverage (offset patched), no lookahead, substCount n
        vec![3, 0, 1, 0, 0, records]
    };
    for _ in 0..records {
        w.extend([0, 0]);
    }
    if ty != 5 {
        w[3] = (w.len() * 2) as u16;
        w.extend([1, 1, g]);
    }
    layout_table(
        &[(b"ccmp", &[0]), (b"liga", &[0]), (b"kern", &[0])],
        &[(ty, vec![be(&w)])],
    )
}

/// GPOS twin: ContextPos format 2 (the one Wine implements) with one class-1 rule calling
/// lookup 0 `records` times.
fn exponential_gpos(records: u16) -> Vec<u8> {
    let g = FakeDc::glyph(u16::from(b'a'));
    // format 2, coverage, classdef, 2 class sets (class 0 none, class 1 -> set)
    let mut w = vec![2, 0, 0, 2, 0, 0];
    let cov = w.len() * 2;
    w.extend([1, 1, g]);
    let cd = w.len() * 2;
    w.extend([1, g, 1, 1]);
    let set = w.len() * 2;
    // set: 1 rule at +4; rule: glyphCount 1, posCount n, records
    w.extend([1, 4, 1, records]);
    for _ in 0..records {
        w.extend([0, 0]);
    }
    w[1] = cov as u16;
    w[2] = cd as u16;
    w[5] = set as u16;
    layout_table(&[(b"kern", &[0]), (b"mark", &[0])], &[(7, vec![be(&w)])])
}

#[test]
fn exponential_contextual_lookups_finish() {
    let text: Vec<u16> = "aaaaaaaa".encode_utf16().collect();
    for (id, gsub, gpos) in [
        (10, Some(exponential_gsub(4, 5)), None),
        (11, Some(exponential_gsub(4, 6)), None),
        (12, None, Some(exponential_gpos(4))),
        (
            13,
            Some(exponential_gsub(64, 5)),
            Some(exponential_gpos(64)),
        ),
    ] {
        let size = gsub.as_ref().map_or(0, Vec::len);
        let dc = FakeDc::new(id, gsub, gpos);
        let start = Instant::now();
        let r = shape_ot(&dc, script::SCRIPT_LATIN, &text, 64);
        let took = start.elapsed();
        // the budget bounds the work at ~2^17 lookup applications per call (well under 0.1 s
        // optimised; unoptimised test builds are ~10x slower)
        let limit = Duration::from_secs(if cfg!(debug_assertions) { 15 } else { 1 });
        assert!(
            took < limit,
            "font {id} ({size} bytes of GSUB) took {took:?}"
        );
        assert_eq!(r.hr, S_OK);
    }
}

#[test]
fn ops_budget_scopes_nest_and_restore() {
    use crate::ot::{ops_scope, ops_scope_with, ops_spent};
    assert!(!ops_spent());
    {
        let _a = ops_scope(1);
        {
            // an inner scope shares the outer budget
            let _b = ops_scope(1_000_000);
            assert!(!ops_spent());
        }
        let _z = ops_scope_with(0);
        assert!(ops_spent());
    }
    assert!(!ops_spent());
}

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// One fuzz iteration's inputs (the random stream does not depend on any result, so a case can
/// be regenerated by its iteration number).
struct FuzzCase {
    /// GSUB, or GPOS when `gpos`
    table: Vec<u8>,
    gpos: bool,
    tag: [u8; 4],
    script: u16,
    /// the shape + place call's text and cMaxGlyphs
    text: Vec<u16>,
    max: usize,
    /// the string analysis' text and SSA flags
    ssa_text: Vec<u16>,
    flags: u32,
}

fn fuzz_seeds() -> Vec<Vec<u8>> {
    vec![
        thai_ccmp(),
        exponential_gsub(3, 5),
        exponential_gsub(3, 6),
        exponential_gpos(3),
        layout_table(
            &[(b"ccmp", &[0, 1]), (b"liga", &[1])],
            &[
                (2, vec![be(&[1, 8, 1, 14, 1, 1, 107, 3, 30, 31, 32])]),
                (
                    4,
                    vec![be(&[
                        1, 8, 1, 14, 1, 1, 107, 2, 6, 14, 100, 3, 108, 109, 101, 2, 108,
                    ])],
                ),
            ],
        ),
    ]
}

const FUZZ_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

fn fuzz_case(rng: &mut Rng, seeds: &[Vec<u8>]) -> FuzzCase {
    let mut t = seeds[rng.below(seeds.len() as u64) as usize].clone();
    match rng.below(4) {
        0 => {
            for _ in 0..=rng.below(6) {
                let i = rng.below(t.len() as u64) as usize;
                t[i] = rng.next() as u8;
            }
        }
        1 => {
            for _ in 0..=rng.below(4) {
                let i = (rng.below(t.len() as u64) as usize) & !1;
                let v: u16 =
                    [0, 1, 2, 0xff, 0x7fff, 0xffff, rng.next() as u16][rng.below(7) as usize];
                if i + 1 < t.len() {
                    t[i..i + 2].copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        2 => t.truncate(rng.below(t.len() as u64) as usize),
        _ => t = (0..rng.below(96)).map(|_| rng.next() as u8).collect(),
    }
    let tags: [&[u8; 4]; 8] = [
        b"latn", b"arab", b"syrc", b"mong", b"thai", b"DFLT", b"dflt", b"zzzz",
    ];
    let tag = *tags[rng.below(tags.len() as u64) as usize];
    if rng.below(2) == 0 {
        t = retag(t, &tag);
    }
    let gpos = rng.below(3) == 0;
    let n = 1 + rng.below(12) as usize;
    let alphabet = [
        0x61,
        0x61 + 97,
        KO_KAI,
        SARA_AM,
        0x0627,
        0x0644,
        0x0710,
        0x0712,
        0x1820,
        0x1821,
        0x200D,
        0x200C,
        0x20,
    ];
    let text: Vec<u16> = (0..n)
        .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
        .collect();
    let script = [
        script::SCRIPT_LATIN,
        script::SCRIPT_THAI,
        script::SCRIPT_ARABIC,
        script::SCRIPT_SYRIAC,
        script::SCRIPT_MONGOLIAN,
    ][rng.below(5) as usize];
    let max = n + rng.below(2 * n as u64 + 2) as usize;
    // the string analysis over the same font, sometimes long enough to outgrow 1.5n+16
    let len = if rng.below(4) == 0 {
        33 + rng.below(40) as usize
    } else {
        n
    };
    let ssa_text: Vec<u16> = (0..len)
        .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
        .collect();
    let flags = SSA_GLYPHS | [0, SSA_BREAK, SSA_FALLBACK, SSA_LINK, SSA_TAB][rng.below(5) as usize];
    FuzzCase {
        table: t,
        gpos,
        tag,
        script,
        text,
        max,
        ssa_text,
        flags,
    }
}

impl FuzzCase {
    fn dc(&self, id: u32) -> FakeDc {
        if self.gpos {
            FakeDc::new(id, None, Some(self.table.clone()))
        } else {
            FakeDc::new(id, Some(self.table.clone()), None)
        }
    }
}

/// Mutated valid tables (bytes flipped, words set to small or extreme values, truncations) and
/// random bytes, shaped and placed at random cMaxGlyphs: never a panic (panic = abort in the
/// DLL), never more glyphs than cMaxGlyphs, never a hang. `FUZZ_ITERS` sets the iterations,
/// `FUZZ_FROM` replays from an iteration.
#[test]
fn fuzz_malformed_layout_tables() {
    let _g = cache_test_lock();
    let seeds = fuzz_seeds();
    let iters: u64 = std::env::var("FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1500);
    let from: u64 = std::env::var("FUZZ_FROM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut rng = Rng(FUZZ_SEED);
    let start = Instant::now();
    let mut slowest = Duration::ZERO;
    let mut slowest_analyse = (Duration::ZERO, 0, 0, 0, None);
    let mut worst_peak = (0isize, 0u64);
    for it in 0..iters {
        let c = fuzz_case(&mut rng, &seeds);
        if it < from {
            continue;
        }
        let dc = c.dc(100_000 + it as u32);
        let base = alloc_track::start();
        let t0 = Instant::now();
        let r = shape_ot_tag(&dc, c.script, ms_tag(&c.tag), &c.text, c.max);
        assert!(r.glyphs.len() <= c.max);
        slowest = slowest.max(t0.elapsed());
        let t0 = Instant::now();
        let items = analyse(&dc, &c.ssa_text, c.flags).map(|a| {
            let n = a.n_items;
            let t1 = Instant::now();
            exercise(&dc, a, c.ssa_text.len());
            if from != 0 {
                println!("{it}: analyse {:?}, queries {:?}", t1 - t0, t1.elapsed());
            }
            n
        });
        let el = t0.elapsed();
        if el > slowest_analyse.0 {
            slowest_analyse = (el, it, c.ssa_text.len(), c.flags, items);
        }
        slowest = slowest.max(el);
        let p = alloc_track::peak_above(base);
        if p > worst_peak.0 {
            worst_peak = (p, it);
        }
    }
    println!("slowest analysis (time, iteration, chars, flags, items): {slowest_analyse:?}");
    println!(
        "largest heap peak of one iteration: {} KB (iteration {}); heap held at the end: {} KB",
        worst_peak.0 >> 10,
        worst_peak.1,
        alloc_track::start() >> 10
    );
    // one shape + place call (or string analysis) under the operation budget (unoptimised builds ~10x slower)
    let limit = Duration::from_secs(if cfg!(debug_assertions) { 15 } else { 1 });
    assert!(slowest < limit, "slowest call {slowest:?}");
    println!(
        "{iters} iterations in {:?}, slowest call {slowest:?}",
        start.elapsed()
    );
}

/// Profiling aid: replays fuzz iteration `FUZZ_FROM` `FUZZ_REPEAT` times (fresh faces each
/// time), for `sample`. `cargo test --release -- --ignored fuzz_replay`.
#[test]
#[ignore = "profiling aid"]
fn fuzz_replay() {
    let seeds = fuzz_seeds();
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (it, repeat) = (env("FUZZ_FROM", 0), env("FUZZ_REPEAT", 100));
    let mut rng = Rng(FUZZ_SEED);
    for _ in 0..it {
        let _ = fuzz_case(&mut rng, &seeds);
    }
    let c = fuzz_case(&mut rng, &seeds);
    for k in 0..repeat {
        let dc = c.dc(300_000 + k as u32);
        let base = alloc_track::start();
        let t0 = Instant::now();
        let _ = shape_ot_tag(&dc, c.script, ms_tag(&c.tag), &c.text, c.max);
        let t1 = Instant::now();
        let p1 = alloc_track::peak_above(base);
        let base = alloc_track::start();
        if let Some(a) = analyse(&dc, &c.ssa_text, c.flags) {
            exercise(&dc, a, c.ssa_text.len());
        }
        println!(
            "shape {:?} (heap peak {} KB), analyse {:?} (heap peak {} KB)",
            t1 - t0,
            p1 >> 10,
            t1.elapsed(),
            alloc_track::peak_above(base) >> 10
        );
    }
}

/// Release fuzz iteration 16935: 63 characters, SSA_GLYPHS|SSA_BREAK, 41 items over
/// a GSUB whose chaining lookup scanned 65535 subtables of a format Wine skips at every glyph:
/// 12.7 s before the fix.
#[test]
fn fuzz_iteration_16935_string_analysis_is_fast() {
    let seeds = fuzz_seeds();
    let mut rng = Rng(FUZZ_SEED);
    for _ in 0..16935 {
        let _ = fuzz_case(&mut rng, &seeds);
    }
    let c = fuzz_case(&mut rng, &seeds);
    assert_eq!((c.ssa_text.len(), c.flags), (63, SSA_GLYPHS | SSA_BREAK));
    let dc = c.dc(216_935);
    let t0 = Instant::now();
    let a = analyse(&dc, &c.ssa_text, c.flags).expect("the Rust path");
    assert_eq!(a.n_items, 41);
    exercise(&dc, a, c.ssa_text.len());
    let took = t0.elapsed();
    let limit = Duration::from_secs(if cfg!(debug_assertions) { 15 } else { 1 });
    assert!(took < limit, "took {took:?}");
}

/// Regression seeds from release fuzzing (shape + string analysis on a
/// fresh face each): 8584 (4 characters, 539 ms: the per-operation work the review listed as
/// uncharged), 7997 (48 characters, 75 ms:
/// a 65535-feature language searched linearly per feature query), 6702 (a 65535-script list
/// past the table's end: 13 MB per face).
#[test]
fn fuzz_seeds_wx1e_are_fast_and_small() {
    let seeds = fuzz_seeds();
    let mut rng = Rng(FUZZ_SEED);
    let mut cases = HashMap::new();
    for it in 0..=8584u64 {
        let c = fuzz_case(&mut rng, &seeds);
        if [6702, 7997, 8584].contains(&it) {
            cases.insert(it, c);
        }
    }
    let limit = Duration::from_millis(if cfg!(debug_assertions) { 1500 } else { 50 });
    for (it, c) in cases {
        let dc = c.dc(400_000 + it as u32);
        let base = alloc_track::start();
        let t0 = Instant::now();
        let _ = shape_ot_tag(&dc, c.script, ms_tag(&c.tag), &c.text, c.max);
        if let Some(a) = analyse(&dc, &c.ssa_text, c.flags) {
            exercise(&dc, a, c.ssa_text.len());
        }
        let took = t0.elapsed();
        let peak = alloc_track::peak_above(base);
        assert!(took < limit, "iteration {it}: {took:?}");
        assert!(
            peak < 4 << 20,
            "iteration {it}: heap peak {} KB",
            peak >> 10
        );
    }
}

/// A table whose one lookup (type `ty`) has 65535 subtables, every offset 0 (the subtable is the
/// lookup header itself: a chaining lookup reads format 6, which Wine skips; a single
/// substitution reads an empty coverage), referenced `refs` times by `ccmp` and `liga`.
fn wide_lookup(ty: u16, refs: usize) -> Vec<u8> {
    let r = vec![0u16; refs];
    let mut t = layout_table(&[(b"ccmp", &r), (b"liga", &r)], &[(ty, vec![])]);
    // the lookup [type, flag, count 0] ends the table
    let n = t.len();
    t[n - 2..].copy_from_slice(&0xffffu16.to_be_bytes());
    t.extend(vec![0u8; 2 * 0xffff]);
    t
}

/// Subtable scans are bounded: skipped formats cost nothing, scanned subtables are charged to
/// the operation budget.
#[test]
fn lookups_with_65535_subtables_finish() {
    let text: Vec<u16> = (0..63).map(|i| 0x61 + (i % 26)).collect();
    let limit = Duration::from_secs(if cfg!(debug_assertions) { 15 } else { 1 });
    for (k, ty) in [6u16, 1].into_iter().enumerate() {
        let dc = FakeDc::new(9100 + k as u32, Some(wide_lookup(ty, 1000)), None);
        let t0 = Instant::now();
        let r = shape_ot(&dc, script::SCRIPT_LATIN, &text, 128);
        assert_eq!(r.hr, S_OK);
        // nothing applies: one glyph per character, unchanged
        assert_eq!(r.glyphs.len(), text.len());
        let a = analyse(&dc, &text, SSA_GLYPHS | SSA_BREAK).expect("the Rust path");
        exercise(&dc, a, text.len());
        let took = t0.elapsed();
        assert!(took < limit, "type {ty}: {took:?}");
    }
}

#[test]
fn faces_are_bounded_and_instances_keyed_by_face_and_transform() {
    for id in 0..(MAX_FACES as u32 + 20) {
        let dc = FakeDc::new(5000 + id, Some(thai_ccmp()), None);
        let _ = face_for(&dc);
    }
    assert!(faces_len() <= MAX_FACES);
    // same LOGFONT and metrics, different face bytes: separate instances
    let a = FakeDc::new(7000, Some(thai_ccmp()), None);
    let mut b = FakeDc::new(7001, None, None);
    b.face = a.face;
    let lf = a.logfont().unwrap();
    let tm = a.text_metrics().unwrap();
    let ia = instance_for(&a, &lf, &tm).unwrap();
    let ib = instance_for(&b, &lf, &tm).unwrap();
    assert!(!Arc::ptr_eq(&ia, &ib));
    assert!(Arc::ptr_eq(&ia, &instance_for(&a, &lf, &tm).unwrap()));
    // a different world transform: another instance
    let mut c = FakeDc::new(7000, Some(thai_ccmp()), None);
    c.face = a.face;
    c.xform[6] = 2.0f32.to_bits();
    assert!(!Arc::ptr_eq(&ia, &instance_for(&c, &lf, &tm).unwrap()));
}

/// Heap bytes this thread holds and its peak (the corpus test's allocation cap).
mod alloc_track {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static CUR: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    pub struct Tracking;

    fn track(d: isize) {
        let _ = CUR.try_with(|c| {
            let v = c.get() + d;
            c.set(v);
            let _ = PEAK.try_with(|p| p.set(p.get().max(v)));
        });
    }

    // SAFETY: every call forwards to the system allocator with the caller's arguments,
    // which the GlobalAlloc contract already requires to be valid; tracking only adds numbers.
    unsafe impl GlobalAlloc for Tracking {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            // SAFETY: the caller's layout, as GlobalAlloc::alloc requires.
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                track(l.size() as isize);
            }
            p
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            // SAFETY: the caller's layout.
            let p = unsafe { System.alloc_zeroed(l) };
            if !p.is_null() {
                track(l.size() as isize);
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            // SAFETY: p was allocated by us (System) with layout l.
            unsafe { System.dealloc(p, l) };
            track(-(l.size() as isize));
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            // SAFETY: p was allocated by us (System) with layout l; n is the caller's.
            let q = unsafe { System.realloc(p, l, n) };
            if !q.is_null() {
                track(n as isize - l.size() as isize);
            }
            q
        }
    }

    #[global_allocator]
    static A: Tracking = Tracking;

    /// Starts a measurement: the peak restarts at the current level, which is returned.
    pub fn start() -> isize {
        let c = CUR.with(Cell::get);
        PEAK.with(|p| p.set(c));
        c
    }

    /// Peak bytes above `base` since [`start`].
    pub fn peak_above(base: isize) -> isize {
        PEAK.with(Cell::get) - base
    }
}

/// A GSUB/GPOS with one feature `tag` calling `lookups` (indices) and the LookupList given as
/// words (`list`, relative to the LookupList), which may run past 64 KB.
fn raw_table(tag: &[u8; 4], lookups: &[u16], list: &[u16]) -> Vec<u8> {
    let mut t = layout_table(&[(tag, lookups)], &[]);
    let ll = usize::from(u16::from_be_bytes([t[8], t[9]]));
    t.truncate(ll);
    t.extend(be(list));
    t
}

/// The LookupList of `n` lookups all at one lookup whose words are `look`.
fn shared_lookup_list(n: usize, look: &[u16]) -> Vec<u16> {
    let at = (2 + 2 * n) as u16;
    let mut w = vec![n as u16];
    w.extend(std::iter::repeat_n(at, n));
    w.extend(look);
    w
}

/// A lookup of type `ty` with 65535 subtable offsets, all at the subtable `sub` placed at word
/// 200 of the lookup (inside its own offset array: the entries there are offsets too), then
/// `extra` words at word `extra_at`.
fn wide_shared_lookup(ty: u16, sub: &[u16], extra_at: usize, extra: &[u16]) -> Vec<u16> {
    let mut w = vec![ty, 0, 0xffff];
    w.extend(std::iter::repeat_n(400u16, 0xffff));
    w[200..200 + sub.len()].copy_from_slice(sub);
    w[extra_at..extra_at + extra.len()].copy_from_slice(extra);
    w
}

/// The adversarial compile-memory corpus (review of WX-1d, HIGH 1/2, MEDIUM 3): each a
/// GSUB or GPOS of at most ~250 KB that compiled into gigabytes, or enumerated for seconds,
/// previously. (name, gsub, gpos)
/// (name, GSUB, GPOS)
type CorpusFont = (&'static str, Option<Vec<u8>>, Option<Vec<u8>>);

fn compile_memory_corpus() -> Vec<CorpusFont> {
    let lookups: Vec<u16> = (0..32000).collect();
    let g = FakeDc::glyph(u16::from(b'a'));
    // ChainContextSubst format 3: one input coverage (at word 300: 30000 glyphs), 65535 times
    // per lookup, 32000 lookups: ~8 GB per lookup before
    let mut cov = vec![1u16, 30000];
    cov.extend(0..30000u16);
    let chain3 = wide_shared_lookup(6, &[3, 0, 1, 200, 0, 0], 300, &cov);
    // the same with counts past the table (offsets there read 0: coverages of no format)
    let chain3_past = wide_shared_lookup(6, &[3, 0xffff, 0xffff], 300, &[]);
    // PairPos format 1: 30000 empty PairSets (offset 4: the zero ValueFormat1 word), coverage
    // {g} at word 30210, 65535 subtables per lookup: ~31 GB per lookup before
    let mut pair = vec![1u16, 60020, 0, 0, 30000];
    pair.extend(std::iter::repeat_n(4u16, 30000));
    let pair1 = wide_shared_lookup(2, &pair, 30210, &[1, 1, g]);
    // SinglePos format 1 over glyphs 0..65534: a 128 KB first-subtable table per lookup
    let single = [1u16, 0, 1, 8, 1, 6, 0, 2, 1, 0, 65534, 0];
    // lookups past LookupCount (1): Wine reads their offsets past the count; each was
    // compiled again at every application
    let mut past = vec![1u16, 4, 6, 0, 1, 8];
    past.extend(chain3[3..].iter().take(30000));
    let past_refs: Vec<u16> = (1..32000).collect();
    vec![
        (
            "gsub chain3 wide coverage",
            Some(raw_table(
                b"ccmp",
                &lookups,
                &shared_lookup_list(32000, &chain3),
            )),
            None,
        ),
        (
            "gsub chain3 counts past the table",
            Some(raw_table(
                b"ccmp",
                &lookups,
                &shared_lookup_list(32000, &chain3_past),
            )),
            None,
        ),
        (
            "gpos pair1 empty sets",
            None,
            Some(raw_table(
                b"kern",
                &lookups,
                &shared_lookup_list(32000, &pair1),
            )),
        ),
        (
            "gpos first_sub per lookup",
            None,
            Some(raw_table(
                b"kern",
                &lookups,
                &shared_lookup_list(32000, &single),
            )),
        ),
        (
            "gsub lookups past LookupCount",
            Some(raw_table(b"ccmp", &past_refs, &past)),
            None,
        ),
    ]
}
/// Peak heap of shaping, placing and a string analysis over each corpus font stays under a
/// cap (before: gigabytes per lookup), and each call stays under 50 ms optimised.
/// `CORPUS_REPEAT` repeats the corpus with fresh faces (profiling).
#[test]
fn adversarial_fonts_compile_in_bounded_memory() {
    const CAP: isize = 48 << 20;
    let text: Vec<u16> = (0..40).map(|i| 0x61 + (i % 26)).collect();
    let limit = Duration::from_millis(if cfg!(debug_assertions) { 3000 } else { 50 });
    let repeat: u32 = std::env::var("CORPUS_REPEAT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let corpus = compile_memory_corpus();
    for rep in 0..repeat {
        for (k, (name, gsub, gpos)) in corpus.iter().enumerate() {
            let size = gsub.as_ref().or(gpos.as_ref()).map_or(0, Vec::len);
            let dc = FakeDc::new(9300 + 16 * rep + k as u32, gsub.clone(), gpos.clone());
            let base = alloc_track::start();
            let mut slowest = Duration::ZERO;
            let mut timed = |f: &mut dyn FnMut()| {
                let t0 = Instant::now();
                f();
                slowest = slowest.max(t0.elapsed());
            };
            timed(&mut || {
                assert_eq!(
                    shape_ot(&dc, script::SCRIPT_LATIN, &text, 128).hr,
                    S_OK,
                    "{name}"
                )
            });
            timed(&mut || {
                let a = analyse(&dc, &text, SSA_GLYPHS | SSA_BREAK).expect("the Rust path");
                exercise(&dc, a, text.len());
            });
            // the face is cached: a second call compiles nothing new
            timed(&mut || {
                let _ = shape_ot(&dc, script::SCRIPT_LATIN, &text, 128);
            });
            let peak = alloc_track::peak_above(base);
            if rep == 0 {
                println!(
                    "{name}: {size} bytes of table, peak {} KB, slowest call {slowest:?}",
                    peak >> 10
                );
            }
            assert!(peak < CAP, "{name}: peak {} MB", peak >> 20);
            if repeat == 1 {
                assert!(slowest < limit, "{name}: {slowest:?}");
            } else if slowest > limit {
                println!("{rep} {name}: {slowest:?}");
            }
        }
    }
}

/// A run past 65536 glyphs keeps Wine's log_clust values (the clamp to the last
/// glyph truncated `ng - 1` to a WORD: 69999 -> 4463, moving every later entry).
#[test]
fn long_run_log_clust_keeps_wines_values() {
    let n = 70_000;
    let text: Vec<u16> = (0..n).map(|i| 0x61 + (i % 26) as u16).collect();
    let dc = FakeDc::new(9400, None, None);
    let r = shape_ot(&dc, script::SCRIPT_LATIN, &text, n);
    assert_eq!(r.hr, S_OK);
    assert_eq!(r.glyphs.len(), n);
    // one glyph per character: entries keep their index (the clamp made every entry from 4464
    // on 4463). Past ~61000 Wine's own WORD arithmetic (glyph indices taken mod 65536 when
    // properties look clusters up) takes over, which the port follows: not checked here.
    for (i, &c) in r.log_clust.iter().enumerate().take(60_000) {
        assert_eq!(c, i as u16, "char {i}");
    }
    assert_eq!(sat_u16(70_000), u16::MAX);
    assert_eq!(sat_u16(65_535), 65_535);
}

// ------------------------------------------------------------------ exhaustion

/// A cyclic contextual lookup hits the depth bound (Wine recurses until its stack overflows):
/// noted as a step bound, so the call keeps the bounded result and is not retried.
#[test]
fn cyclic_lookup_is_a_step_bound_not_a_decline() {
    let dc = FakeDc::new(40, Some(exponential_gsub(64, 5)), None);
    let text: Vec<u16> = "aaaa".encode_utf16().collect();
    let mut runs = 0;
    let (r, x) = watched(
        || {
            runs += 1;
            shape_ot(&dc, script::SCRIPT_LATIN, &text, 64)
        },
        |_| {},
    );
    assert_eq!(r.hr, S_OK);
    assert_ne!(x & crate::ot::EXHAUSTED_STEPS, 0, "{x:#x}");
    assert_eq!(runs, 1);
}

/// A feature whose last lookup always matches (Wine's
/// `GSUB_apply_feature_all_lookups` recurses until its stack overflows) behind `skip` lookups
/// that never match. Each re-application costs `skip + 1` operations, so the operation budget
/// (also the grown retry) runs out before the 4096 re-application bound: that must still read
/// as a step bound (served bounded, never declined into Wine's endless recursion), in bounded
/// time.
#[test]
fn cycling_lookup_behind_many_misses_is_a_step_bound() {
    let other = FakeDc::glyph(u16::from(b'z'));
    let alef = FakeDc::glyph(0x0627);
    // SingleSubst format 1, coverage at 6, delta 0 (the glyph replaced by itself)
    let single = |g: u16| (1, vec![be(&[1, 6, 0, 1, 1, g])]);
    for skip in [300u16, 2000] {
        let mut lookups: Vec<(u16, Vec<Vec<u8>>)> = (0..skip).map(|_| single(other)).collect();
        lookups.push(single(alef));
        let all: Vec<u16> = (0..=skip).collect();
        // Arabic needs one of its joining forms in the font (SHAPE_CheckFontForRequiredFeatures)
        let t = layout_table(
            &[(b"ccmp", &all), (b"isol", &all), (b"fina", &all)],
            &lookups,
        );
        let dc = FakeDc::new(42 + u32::from(skip), Some(t), None);
        let text: Vec<u16> = std::iter::repeat_n(0x0627, 6).collect();
        let t0 = Instant::now();
        let mut runs = 0;
        let (r, x) = watched(
            || {
                runs += 1;
                shape_ot(&dc, script::SCRIPT_ARABIC, &text, 64)
            },
            |_| {},
        );
        assert_eq!(r.hr, S_OK);
        assert_ne!(x & crate::ot::EXHAUSTED_STEPS, 0, "skip {skip}: {x:#x}");
        assert!(!declines(x), "skip {skip}: {x:#x}");
        assert_eq!(runs, 1, "a step bound is not retried");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }
}

/// The same shape in a real font built by `scripts/text-bomb-font.py --cycle N` from Noto Sans
/// Arabic (ccmp/isol/fina/init/medi: N lookups that never match, then alef -> alef). Fonts from
/// `WX1G_FONTS` (default ~/.vmmate/cache/cycle-fonts: WX1GCycle.ttf = N 300, WX1GCycle2000.ttf);
/// missing ones are skipped. Runs of 1..64 alefs: a step bound every time, never declined, the
/// whole watched call (retry included) in bounded time.
#[test]
fn cycle_bomb_fonts_are_step_bounds() {
    let dir = std::env::var("WX1G_FONTS").unwrap_or_else(|_| {
        format!(
            "{}/.vmmate/cache/cycle-fonts",
            std::env::var("HOME").unwrap_or_default()
        )
    });
    for (k, name) in ["WX1GCycle.ttf", "WX1GCycle2000.ttf"].iter().enumerate() {
        let Some(dc) = FakeDc::from_file(9500 + k as u32, &format!("{dir}/{name}")) else {
            eprintln!("skip {name}: not in {dir}");
            continue;
        };
        for n in [1usize, 6, 64] {
            let text: Vec<u16> = std::iter::repeat_n(0x0627, n).collect();
            let t0 = Instant::now();
            let (r, x) = watched(
                || {
                    shape_ot_tag(
                        &dc,
                        script::SCRIPT_ARABIC,
                        ms_tag(b"arab"),
                        &text,
                        3 * n + 16,
                    )
                },
                |_| {},
            );
            let dt = t0.elapsed();
            assert_eq!(r.hr, S_OK, "{name} x{n}");
            assert_eq!(r.glyphs.len(), n, "{name} x{n}");
            assert_ne!(x & crate::ot::EXHAUSTED_STEPS, 0, "{name} x{n}: {x:#x}");
            assert!(!declines(x), "{name} x{n}: {x:#x}");
            assert!(dt < Duration::from_secs(5), "{name} x{n}: {dt:?}");
            eprintln!("{name} x{n}: {x:#x} {dt:?}");
        }
    }
}

/// A legitimate per-glyph feature (alef -> beh, then many lookups that never
/// match) on a long run. Every glyph's match is followed by Wine's confirming pass (pass 1),
/// which is where the per-call budget runs out: a long finite run, so the call must take the
/// grown retry and then decline to Wine, never be served cut short as a step bound.
#[test]
fn legit_feature_out_of_ops_at_pass_one_declines() {
    let alef = FakeDc::glyph(0x0627);
    let beh = FakeDc::glyph(0x0628);
    let other = FakeDc::glyph(u16::from(b'z'));
    let to_beh = (1, vec![be(&[1, 6, beh.wrapping_sub(alef), 1, 1, alef])]);
    // 2000 subtables: ~126 operations per application
    let miss = (1, vec![be(&[1, 6, 0, 1, 1, other]); 2000]);
    let mut ccmp = vec![0u16];
    ccmp.extend(std::iter::repeat_n(1u16, 600));
    let t = layout_table(
        &[(b"ccmp", &ccmp), (b"isol", &[0]), (b"fina", &[0])],
        &[to_beh, miss],
    );
    let dc = FakeDc::new(9600, Some(t), None);
    let text: Vec<u16> = std::iter::repeat_n(0x0627, 64).collect();
    let mut runs = 0;
    let (r, x) = watched(
        || {
            runs += 1;
            shape_ot_tag(
                &dc,
                script::SCRIPT_ARABIC,
                ms_tag(b"arab"),
                &text,
                3 * 64 + 16,
            )
        },
        |_| {},
    );
    assert_eq!(x & crate::ot::EXHAUSTED_STEPS, 0, "{x:#x}");
    assert!(declines(x), "{x:#x}");
    assert_eq!(runs, 2, "retried with the grown budget first");
    drop(r);
    // the same font on a short run fits the budget: every alef becomes beh, nothing noted
    let short: Vec<u16> = std::iter::repeat_n(0x0627, 2).collect();
    let (r, x) = watched(
        || shape_ot_tag(&dc, script::SCRIPT_ARABIC, ms_tag(b"arab"), &short, 32),
        |_| {},
    );
    assert_eq!((r.hr, x), (S_OK, 0));
    assert_eq!(r.glyphs, vec![beh, beh]);
}

/// A legitimate contextual rule that changes the neighbour (index + 1),
/// never the glyph at the index, and so matches once: the run changes, so it is no cycle. The
/// budget runs out in the confirming pass (behind expensive lookups that never match): a long
/// finite run, retried and declined, never a step bound.
#[test]
fn neighbour_changing_rule_is_no_cycle() {
    let alef = FakeDc::glyph(0x0627);
    let beh = FakeDc::glyph(0x0628);
    let other = FakeDc::glyph(u16::from(b'z'));
    // ChainContextSubst format 3: input [alef, alef], record (1 -> lookup 1); coverages at 18
    let chain = (6, vec![be(&[3, 0, 2, 18, 18, 0, 1, 1, 1, 1, 1, alef])]);
    let to_beh = (1, vec![be(&[1, 6, beh.wrapping_sub(alef), 1, 1, alef])]);
    let miss = (1, vec![be(&[1, 6, 0, 1, 1, other]); 2000]);
    let mut ccmp = vec![0u16];
    ccmp.extend(std::iter::repeat_n(2u16, 600));
    let t = layout_table(
        &[(b"ccmp", &ccmp), (b"isol", &[0]), (b"fina", &[0])],
        &[chain, to_beh, miss],
    );
    let dc = FakeDc::new(9602, Some(t), None);
    let text: Vec<u16> = std::iter::repeat_n(0x0627, 64).collect();
    let mut runs = 0;
    let (_, x) = watched(
        || {
            runs += 1;
            shape_ot_tag(
                &dc,
                script::SCRIPT_ARABIC,
                ms_tag(b"arab"),
                &text,
                3 * 64 + 16,
            )
        },
        |_| {},
    );
    assert_eq!(x & crate::ot::EXHAUSTED_STEPS, 0, "{x:#x}");
    assert!(declines(x), "{x:#x}");
    assert_eq!(runs, 2);
}

/// Hostile cycles of period 9, 17 and 100 at one glyph (SingleSubst
/// format 2 g0 -> g1 -> ... -> g0) behind lookups that never match, so each pass is expensive:
/// found as a repeated state (Brent) or stopped by the pass cap, a step bound served bounded,
/// never declined into Wine's endless recursion.
#[test]
fn long_period_cycles_are_step_bounds() {
    let alef = FakeDc::glyph(0x0627);
    let other = FakeDc::glyph(u16::from(b'z'));
    for p in [9u16, 17, 100] {
        let ring: Vec<u16> = (0..p).map(|i| alef + i).collect();
        let mut w = vec![2, 6 + 2 * p, p];
        w.extend((0..p).map(|i| ring[usize::from((i + 1) % p)]));
        w.extend([1, p]);
        w.extend(&ring);
        let cycle = (1, vec![be(&w)]);
        let miss = (1, vec![be(&[1, 6, 0, 1, 1, other]); 2000]);
        let mut ccmp: Vec<u16> = std::iter::repeat_n(1u16, 20).collect();
        ccmp.push(0);
        let t = layout_table(
            &[(b"ccmp", &ccmp), (b"isol", &[0]), (b"fina", &[0])],
            &[cycle, miss],
        );
        let dc = FakeDc::new(9610 + u32::from(p), Some(t), None);
        let text: Vec<u16> = std::iter::repeat_n(0x0627, 4).collect();
        let t0 = Instant::now();
        let (r, x) = watched(
            || shape_ot_tag(&dc, script::SCRIPT_ARABIC, ms_tag(b"arab"), &text, 32),
            |_| {},
        );
        assert_eq!(r.hr, S_OK, "period {p}");
        assert_ne!(x & crate::ot::EXHAUSTED_STEPS, 0, "period {p}: {x:#x}");
        assert!(!declines(x), "period {p}: {x:#x}");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    }
}

/// A ligature whose output matches itself again (alef + beh -> alef,
/// like `ext + hyphen -> ext`) next to 100 behs: Wine re-applies 100 times, each pass eating one
/// beh, and finishes. Shrinking passes do not count toward the re-application cap: Wine's
/// glyphs (the 100 behs on one side eaten), no step bound.
#[test]
fn self_feeding_ligature_runs_to_wines_end() {
    let alef = FakeDc::glyph(0x0627);
    let beh = FakeDc::glyph(0x0628);
    // LigatureSubst format 1: coverage {alef} at 18, one set at 8 -> ligature at +4: alef, beh
    let lig = (4, vec![be(&[1, 18, 1, 8, 1, 4, alef, 2, beh, 1, 1, alef])]);
    let t = layout_table(&[(b"ccmp", &[0]), (b"isol", &[0]), (b"fina", &[0])], &[lig]);
    let dc = FakeDc::new(9620, Some(t), None);
    let mut text: Vec<u16> = std::iter::repeat_n(0x0628, 100).collect();
    text.push(0x0627);
    text.extend(std::iter::repeat_n(0x0628, 100));
    // logical order: the ligature stays at the index (in visual right-to-left order it lands
    // one place back and Wine's recursion ends after one pass)
    let mut sa = analysis(script::SCRIPT_ARABIC);
    sa.set_fLogicalOrder(1);
    let (r, x) = watched(
        || shape_ot_sa(&dc, sa, ms_tag(b"arab"), &text, 3 * 201 + 16),
        |_| {},
    );
    assert_eq!((r.hr, x), (S_OK, 0), "{x:#x}");
    assert_eq!(r.glyphs.len(), 101);
    assert_eq!(r.glyphs.iter().filter(|&&g| g == alef).count(), 1);
}

/// A chaining rule whose last SubstLookupRecord (sequence 0) comes after one
/// that changed the count (sequence 1, b -> b c): the lookup's next index comes from the last
/// record, so the pass goes on right after the matched glyph and steps over the inserted one.
/// A legitimate pass, Wine's result and no exhaustion bit (no step bound from the forward-pass
/// slack of apply_gsub_feature), also with the glyph buffer exactly full.
#[test]
fn chain_with_lower_last_sequence_index_is_a_forward_pass() {
    let [a, b, c, d] = (*b"abcd").map(|ch| FakeDc::glyph(u16::from(ch)));
    // ChainContextSubst format 3: no backtrack, input [a, b], no lookahead, records (1 -> L1),
    // (0 -> L2); coverages at bytes 22 and 28
    let chain = (
        6,
        vec![be(&[3, 0, 2, 22, 28, 0, 2, 1, 1, 0, 2, 1, 1, a, 1, 1, b])],
    );
    // MultipleSubst format 1: b -> b c (coverage at 14, sequence at 8)
    let multiple = (2, vec![be(&[1, 14, 1, 8, 2, b, c, 1, 1, b])]);
    // SingleSubst format 1: a -> d
    let single = (1, vec![be(&[1, 6, d.wrapping_sub(a), 1, 1, a])]);
    let t = layout_table(&[(b"ccmp", &[0])], &[chain, multiple, single]);
    let dc = FakeDc::new(9601, Some(t), None);
    for n in [1usize, 4, 40] {
        let text: Vec<u16> = "ab".repeat(n).encode_utf16().collect();
        let want: Vec<u16> = [d, b, c].repeat(n);
        for max in [3 * n, 3 * n + 16] {
            let (r, x) = watched(|| shape_ot(&dc, script::SCRIPT_LATIN, &text, max), |_| {});
            assert_eq!((r.hr, x), (S_OK, 0), "n {n} max {max}");
            assert_eq!(r.glyphs, want, "n {n} max {max}");
        }
    }
}

/// A step bound is never declined, whatever else ran out; the decline bits alone are.
#[test]
fn steps_never_decline() {
    use crate::ot::{EXHAUSTED_COMPILE, EXHAUSTED_OPS, EXHAUSTED_STEPS};
    assert!(declines(EXHAUSTED_OPS));
    assert!(declines(EXHAUSTED_COMPILE));
    assert!(!declines(EXHAUSTED_OPS | EXHAUSTED_STEPS));
    assert!(!declines(EXHAUSTED_DECLINE | EXHAUSTED_STEPS));
    assert!(!declines(0));
}

/// Trace lines quote the font name safely: no forged quote, no split line.
#[test]
fn trace_escapes_font_names() {
    assert_eq!(trace_escape("Arial"), "Arial");
    assert_eq!(
        trace_escape("a\"b\\c\nd\re\u{2028}"),
        "a\\\"b\\\\c\\u{a}d\\u{d}e\\u{2028}"
    );
}

/// A substitution that does not fit the glyph buffer: E_OUTOFMEMORY (native), never S_OK with
/// the substitution silently skipped, and no decline bit left behind.
#[test]
fn buffer_full_is_out_of_memory() {
    let mut words = vec![1, 8, 1, 14, 1, 1, FakeDc::glyph(u16::from(b'a')), 1000];
    words.extend(std::iter::repeat_n(7u16, 1000));
    let t = layout_table(&[(b"ccmp", &[0])], &[(2, vec![be(&words)])]);
    let dc = FakeDc::new(41, Some(t), None);
    let text: Vec<u16> = "aaaa".encode_utf16().collect();
    let (r, x) = watched(|| shape_ot(&dc, script::SCRIPT_LATIN, &text, 1003), |_| {});
    assert_eq!(r.hr, E_OUTOFMEMORY);
    assert_eq!(x & EXHAUSTED_DECLINE, 0, "{x:#x}");
    // everything fits: S_OK, 4000 glyphs
    let (r, x) = watched(|| shape_ot(&dc, script::SCRIPT_LATIN, &text, 4100), |_| {});
    assert_eq!((r.hr, r.glyphs.len(), x), (S_OK, 4000, 0));
}

/// An operation budget that ran out is retried once with a grown budget; still out: the
/// decline bit stays.
#[test]
fn ops_exhaustion_retries_grown_then_declines() {
    use crate::ot::{EXHAUSTED_OPS, note_exhausted};
    let mut runs = 0;
    let (_, x) = watched(
        || {
            runs += 1;
            if runs == 1 {
                note_exhausted(EXHAUSTED_OPS);
            }
        },
        |_| {},
    );
    assert_eq!((runs, x), (2, 0));
    let mut runs = 0;
    let (_, x) = watched(
        || {
            runs += 1;
            note_exhausted(EXHAUSTED_OPS);
        },
        |_| {},
    );
    assert_eq!(runs, 2);
    assert_ne!(x & EXHAUSTED_DECLINE, 0);
    // nothing left noted for the next call
    assert_eq!(crate::ot::take_exhausted(), 0);
}

/// Shaping on a valid font notes nothing.
#[test]
fn valid_font_notes_no_exhaustion() {
    let dc = FakeDc::new(42, Some(thai_ccmp()), None);
    let text: Vec<u16> = "\u{0e33}\u{0e01}".encode_utf16().collect();
    let (r, x) = watched(|| shape_ot(&dc, script::SCRIPT_THAI, &text, 32), |_| {});
    assert_eq!((r.hr, x), (S_OK, 0));
}

/// The caret table answers exactly what Wine's ScriptCPtoX loop answers (bit-equal
/// f32 accumulation, the same bsearch hits and misses on unsorted clusters), for every position,
/// both trailing flags, LTR/RTL, caret-info scripts (Thai) and random clusters.
#[test]
fn caret_table_equals_cp_to_x() {
    let mut r = Rng(0x5eed_1234_abcd_0001);
    let scripts = [
        script::SCRIPT_LATIN,
        script::SCRIPT_THAI,
        script::SCRIPT_ARABIC,
        script::SCRIPT_HEBREW,
    ];
    for case in 0..20_000u32 {
        let n = 1 + r.below(40) as usize;
        let ng = 1 + r.below(60) as usize;
        let mut lc: Vec<u16> = (0..n).map(|_| r.below(ng as u64) as u16).collect();
        match r.below(3) {
            0 => lc.sort_unstable(),
            1 => lc.sort_unstable_by(|a, b| b.cmp(a)),
            _ => {}
        }
        let sva: Vec<SCRIPT_VISATTR> = (0..ng)
            .map(|_| {
                let mut v = SCRIPT_VISATTR(0);
                v.set_fClusterStart(u16::from(r.below(3) == 0));
                v
            })
            .collect();
        let adv: Vec<i32> = (0..ng).map(|_| r.below(40) as i32 - 5).collect();
        let mut sa = script::info(scripts[r.below(4) as usize]).a;
        sa.set_fRTL(u16::from(r.below(2) == 0));
        sa.set_fLogicalOrder(u16::from(r.below(4) == 0));
        let t = CaretTable::new(n as i32, ng as i32, &lc, &sva, &adv, &sa);
        for icp in -2..=n as i32 + 2 {
            for tr in [false, true] {
                let want = cp_to_x(icp, tr, n as i32, ng as i32, &lc, &sva, &adv, &sa);
                assert_eq!(t.x(icp, tr), want, "case {case} icp {icp} trailing {tr}");
            }
        }
    }
}

/// ScriptStringAnalyse through the shaping cache as the face does it: (analysis, was it a hit).
fn analyse_cached(dc: &FakeDc, text: &[u16], flags: u32) -> Option<(Box<StringAnalysis>, bool)> {
    let args = AnalyseArgs {
        hdc: 7,
        chars: text,
        flags,
        control: Some(SCRIPT_CONTROL::default()),
        state: Some(SCRIPT_STATE::default()),
        tabdef: None,
    };
    let mut l = cache::begin_with(cache::Mode::On, Some(dc), &args)?;
    if let Some(a) = l.hit(7) {
        return Some((a, true));
    }
    let a = analyse(dc, text, flags)?;
    l.store(&a);
    Some((a, false))
}

/// Every query result of an analysis (CPtoX both ways at every position, XtoCP, widths, size,
/// order, log attrs), for comparing a hit with a fresh analysis.
fn answers(a: &mut StringAnalysis, n: usize) -> Vec<i64> {
    let mut v = Vec::new();
    for cp in -1..=n as i32 + 1 {
        for tr in [false, true] {
            v.push(a.cp_to_x(cp, tr).map_or(-1_000_000, i64::from));
        }
    }
    for x in [-5, 0, 3, 7, 50, 333, 10_000] {
        let (cp, tr) = a.x_to_cp(x).unwrap_or((-9, -9));
        v.extend([i64::from(cp), i64::from(tr)]);
    }
    let mut dx = vec![0i32; n];
    let _ = a.logical_widths(&mut dx);
    v.extend(dx.iter().map(|&d| i64::from(d)));
    if let Some(s) = a.size() {
        v.extend([i64::from(s.cx), i64::from(s.cy)]);
    }
    let mut order = vec![0u32; a.n_items.max(0) as usize];
    let _ = a.order(&mut order);
    v.extend(order.iter().map(|&o| i64::from(o)));
    if let Some(la) = a.log_attrs() {
        v.extend(la.iter().map(|l| i64::from(l.0)));
    }
    v
}

/// A cache hit is the uncached analysis, field by field and in every answer, with its
/// own script cache references (freeing both leaves the cache's count where it was).
#[test]
fn shaping_cache_hit_equals_fresh() {
    let _g = cache_test_lock();
    let dc = FakeDc::new(0x7731_0001, Some(thai_ccmp()), None);
    let texts: Vec<Vec<u16>> = vec![
        "Hello, world".encode_utf16().collect(),
        "abc \u{05d0}\u{05d1}\u{05d2} 123 def"
            .encode_utf16()
            .collect(),
        "\u{0e01}\u{0e33}\u{0e01}\u{0e33} thai"
            .encode_utf16()
            .collect(),
        "tab\there\tand there".encode_utf16().collect(),
        "x".encode_utf16().collect(),
    ];
    for flags in [
        SSA_GLYPHS,
        SSA_GLYPHS | SSA_BREAK,
        SSA_BREAK,
        SSA_GLYPHS | SSA_PASSWORD,
    ] {
        for t in &texts {
            let (mut first, hit1) = analyse_cached(&dc, t, flags).expect("analysis");
            let (mut second, hit2) = analyse_cached(&dc, t, flags).expect("analysis");
            assert!(!hit1 || hit2, "second call must hit when the first did");
            assert!(hit2, "flags {flags:#x} text {t:?}: second analysis missed");
            assert_eq!(second.hdc, 7);
            let mut fresh = analyse(&dc, t, flags).expect("analysis");
            assert!(
                cache::same_analysis(&second, &fresh),
                "flags {flags:#x} text {t:?}"
            );
            let want = answers(&mut fresh, t.len());
            assert_eq!(
                answers(&mut second, t.len()),
                want,
                "flags {flags:#x} text {t:?}"
            );
            assert_eq!(answers(&mut first, t.len()), want);
            // the app's queries on one copy never reach the stored copy
            let (mut third, hit3) = analyse_cached(&dc, t, flags).expect("analysis");
            assert!(hit3);
            assert_eq!(answers(&mut third, t.len()), want);
            // (the out-of-range CPtoX queries marked every copy invalid alike: E_INVALIDARG)
            let frees: Vec<HRESULT> = [first, second, third, fresh]
                .into_iter()
                .map(|a| a.free(&|_| {}))
                .collect();
            assert!(frees.iter().all(|&h| h == frees[0]), "{frees:?}");
        }
    }
    // every reference the analyses took is back: the DC's cache is gone from the list
    let mut lf = dc.logfont().expect("logfont");
    let n = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(32);
    lf.lfFaceName[n..].fill(0);
    assert!(
        !caches().iter().any(|c| c.lf == lf),
        "a script cache reference leaked"
    );
}

/// Different flags, texts, or fonts never share an entry.
#[test]
fn shaping_cache_keys_apart() {
    let _g = cache_test_lock();
    let a = FakeDc::new(0x7731_0002, None, None);
    let b = FakeDc::new(0x7731_0003, Some(thai_ccmp()), None);
    let t: Vec<u16> = "same text".encode_utf16().collect();
    let u: Vec<u16> = "same texT".encode_utf16().collect();
    let (x, h) = analyse_cached(&a, &t, SSA_GLYPHS).expect("analysis");
    assert!(!h);
    let _ = x.free(&|_| {});
    for (dc, text, flags) in [
        (&a, &u, SSA_GLYPHS),
        (&a, &t, SSA_GLYPHS | SSA_BREAK),
        (&b, &t, SSA_GLYPHS),
    ] {
        let (x, h) = analyse_cached(dc, text, flags).expect("analysis");
        assert!(!h, "{flags:#x} {text:?}");
        let _ = x.free(&|_| {});
    }
    // a script tag left on the shared cache by an earlier ScriptShapeOpenType does not change an
    // analysis (every shape/place call stores its own first): the uncached result equals the hit
    let mut h: Handle = core::ptr::null();
    assert_eq!(init_cache(Some(&a), Some(&mut h)), S_OK);
    // SAFETY: a live handle we hold
    let sc = unsafe { cache_ref(h) };
    sc.user_script.store(ms_tag(b"cyrl"), Ordering::Relaxed);
    sc.user_lang.store(ms_tag(b"RUS "), Ordering::Relaxed);
    let fresh = analyse(&a, &t, SSA_GLYPHS).expect("analysis");
    sc.user_script.store(ms_tag(b"arab"), Ordering::Relaxed);
    let (x, hit) = analyse_cached(&a, &t, SSA_GLYPHS).expect("analysis");
    assert!(hit);
    assert!(cache::same_analysis(&x, &fresh));
    let _ = x.free(&|_| {});
    let _ = fresh.free(&|_| {});
    release(&mut h);
    // over-long texts are not cached
    let long: Vec<u16> = (0..cache::MAX_TEXT + 1)
        .map(|i| 0x61 + (i % 26) as u16)
        .collect();
    let args = AnalyseArgs {
        hdc: 7,
        chars: &long,
        flags: SSA_GLYPHS,
        control: None,
        state: None,
        tabdef: None,
    };
    // (a long glyph analysis gets a lookup for the incremental store, but never hits or stores)
    let mut l = cache::begin_with(cache::Mode::On, Some(&a), &args).expect("lookup");
    let x = analyse(&a, &long, SSA_GLYPHS).expect("analysis");
    l.store(&x);
    assert!(l.hit(7).is_none());
    let _ = x.free(&|_| {});
    drop(l);
    let no_glyphs = AnalyseArgs {
        flags: SSA_BREAK,
        tabdef: None,
        ..args
    };
    assert!(cache::begin_with(cache::Mode::On, Some(&a), &no_glyphs).is_none());
    let short = AnalyseArgs { chars: &t, ..args };
    assert!(cache::begin_with(cache::Mode::Off, Some(&a), &short).is_none());
}

/// The cache stays within its byte budget however many distinct strings go through it.
#[test]
fn shaping_cache_bounded() {
    let _g = cache_test_lock();
    let dc = FakeDc::new(0x7731_0004, None, None);
    for i in 0..3000u32 {
        let t: Vec<u16> = format!("line {i} of a long list view column {}", i * 7919)
            .encode_utf16()
            .collect();
        let (x, _) = analyse_cached(&dc, &t, SSA_GLYPHS | SSA_BREAK).expect("analysis");
        let _ = x.free(&|_| {});
    }
    let (n, bytes) = cache::usage();
    assert!(bytes <= 4 << 20, "{n} entries, {bytes} bytes");
    assert!(n > 100, "{n} entries kept");
}

/// Thousands of font instances (one per transform, as a zooming app makes per size)
/// through the shaping cache and the incremental store: neither keeps an instance alive after it
/// left the instance list, so the instances held stay within MAX_INSTANCES and the bytes within
/// the budget.
#[test]
fn text_caches_bound_font_instances() {
    let _g = cache_test_lock();
    let mut dc = FakeDc::new(0x7731_0005, None, None);
    let short: Vec<u16> = "a short list view cell".encode_utf16().collect();
    let long: Vec<u16> = "a long edit control line typed by the user, long enough for the store "
        .repeat(2)
        .encode_utf16()
        .collect();
    let mut held = Vec::new();
    for i in 0..3000u32 {
        dc.xform = [i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        for (t, flags) in [(&short, SSA_GLYPHS), (&long, SSA_GLYPHS | SSA_LINK)] {
            let args = AnalyseArgs {
                hdc: 7,
                chars: t,
                flags,
                control: Some(SCRIPT_CONTROL::default()),
                state: Some(SCRIPT_STATE::default()),
                tabdef: None,
            };
            let l = cache::begin_with(cache::Mode::On, Some(&dc), &args).expect("lookup");
            held.push(Arc::downgrade(l.inst.as_ref().expect("instance")));
            let a = analyse(&dc, t, flags).expect("analysis");
            l.store(&a);
            l.remember(&args, &a);
            let _ = a.free(&|_| {});
        }
    }
    let alive = held.iter().filter(|w| w.strong_count() > 0).count();
    // the list's instances, twice (a weak per text), plus a few held by other tests' live caches
    assert!(alive <= 2 * (MAX_INSTANCES + 8), "{alive} instances alive");
    let (n, bytes) = cache::usage();
    assert!(bytes <= 4 << 20, "{n} entries, {bytes} bytes");
    assert!(n > 0, "entries of live instances are kept");
}

/// A stored analysis is charged for its items' caret tables, before and after one
/// is built (the stored copy shares the table with the copies handed out).
#[test]
fn stored_bytes_count_caret_tables() {
    let dc = FakeDc::new(0x7731_0006, None, None);
    let t: Vec<u16> = "x".repeat(4000).encode_utf16().collect();
    let a = analyse(&dc, &t, SSA_GLYPHS).expect("analysis");
    assert_eq!(a.n_items, 1);
    let unbuilt = cache::bytes_of(&a, t.len());
    let _ = a.caret(0);
    let built = cache::bytes_of(&a, t.len());
    assert!(unbuilt >= 4001 * 4 + 4000 * 18, "{unbuilt}");
    assert!(
        built >= 4001 * 4 + 4000 * 18 && built.abs_diff(unbuilt) < 64,
        "{unbuilt} {built}"
    );
    let _ = a.free(&|_| {});
}

/// The shaping cache is process-wide: its tests run one at a time (the bound test evicts).
/// The fuzz test takes it too: its 1500 fresh faces push every other font instance out of the
/// instance list (MAX_INSTANCES), which drops that instance's incremental slots and cache entries.
fn cache_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ------------------------------------------------------------------ incremental

/// GPOS for the splice tests (glyph ids are character codes under SSA_LINK): lookup 0 pair
/// adjustment with both value formats (pass steps of 2: A-V, V-A, T-o chain), lookup 1 pair with
/// no second value (steps of 1: a-v), lookup 2 single adjustment on 'e', lookup 3 mark-to-base
/// ('~' on 'n').
fn splice_gpos() -> Vec<u8> {
    let c = |ch: char| ch as u16;
    // PairPos format 1, valueFormat1 = valueFormat2 = XAdvance (0x4)
    let firsts = [c('A'), c('T'), c('V')];
    let sets: [&[(u16, i16, i16)]; 3] =
        [&[(c('V'), -1, -2)], &[(c('o'), -5, 6)], &[(c('A'), -3, -4)]];
    let mut w: Vec<u16> = vec![1, 0, 4, 4, 3, 0, 0, 0];
    let mut offs = Vec::new();
    for set in sets {
        offs.push(w.len() * 2);
        w.push(set.len() as u16);
        for &(g, v1, v2) in set {
            w.extend([g, v1 as u16, v2 as u16]);
        }
    }
    for (k, o) in offs.iter().enumerate() {
        w[5 + k] = *o as u16;
    }
    w[1] = (w.len() * 2) as u16;
    w.extend([1, 3]);
    w.extend(firsts);
    let pair_both = be(&w);
    // PairPos format 1, valueFormat1 = XAdvance, valueFormat2 = 0: a-v -7
    let mut w: Vec<u16> = vec![1, 0, 4, 0, 1, 12, 1, c('v'), (-7i16) as u16];
    w[1] = (w.len() * 2) as u16;
    w.extend([1, 1, c('a')]);
    let pair_first = be(&w);
    // SinglePos format 1 on 'e': XPlacement + XAdvance (+2, +3)
    let single = be(&[1, 8, 0x5, 2, 3, 1, 1, c('e')]);
    // MarkBasePos format 1: mark cov {~}, base cov {n}, 1 class, mark array, base array
    let mut w: Vec<u16> = vec![1, 0, 0, 1, 0, 0];
    let mc = w.len() * 2;
    w.extend([1, 1, c('~')]);
    let bc = w.len() * 2;
    w.extend([1, 1, c('n')]);
    let ma = w.len() * 2;
    // MarkArray: 1 record (class 0, anchor at +6); anchor format 1 (0, 50)
    w.extend([1, 0, 6, 1, 0, 50]);
    let ba = w.len() * 2;
    // BaseArray: 1 record, anchor at +4; anchor format 1 (40, 0)
    w.extend([1, 4, 1, 40, 0]);
    w[1] = mc as u16;
    w[2] = bc as u16;
    w[4] = ma as u16;
    w[5] = ba as u16;
    let mark = be(&w);
    layout_table(
        &[(b"kern", &[0, 1, 2]), (b"mark", &[3])],
        &[
            (2, vec![pair_both]),
            (2, vec![pair_first]),
            (1, vec![single]),
            (4, vec![mark]),
        ],
    )
}

/// Full ScriptItemize as the face does it: (items with the terminator, count, plain).
fn face_itemize(text: &[u16]) -> (Vec<SCRIPT_ITEM>, i32, bool) {
    let nls = crate::itemize::tests::SimpleNls;
    let num = text.len() + 1;
    let mut items = vec![SCRIPT_ITEM::default(); num];
    let mut cnt = 0;
    let mut plain = false;
    let (ctl, st) = (SCRIPT_CONTROL::default(), SCRIPT_STATE::default());
    let hr = crate::itemize::itemize_ex(
        &nls,
        text,
        num as i32,
        Some(&ctl),
        Some(&st),
        &mut items,
        None,
        &mut cnt,
        &mut plain,
    );
    assert!(hr >= 0);
    items.truncate(cnt as usize + 1);
    (items, cnt, plain)
}

/// One analysis the way the face does it with the store: (incremental result if any, full).
/// An incremental itemize, when the prior line allows one, must equal the full itemize.
fn analyse_both(
    dc: &FakeDc,
    text: &[u16],
    flags: u32,
) -> (Option<Box<StringAnalysis>>, Box<StringAnalysis>) {
    let nls = crate::itemize::tests::SimpleNls;
    let (ctl, st) = (SCRIPT_CONTROL::default(), SCRIPT_STATE::default());
    let args = AnalyseArgs {
        hdc: 7,
        chars: text,
        flags,
        control: Some(ctl),
        state: Some(st),
        tabdef: Some(TabDef {
            scale: 0,
            stops: vec![3, 9],
            origin: 0,
        }),
    };
    let (items, cnt, plain) = face_itemize(text);
    let look = cache::begin_with(cache::Mode::On, Some(dc), &args).expect("lookup");
    let prior = look.prior(&args);
    if let Some((it, c)) = prior.as_ref().and_then(|pr| pr.itemize(&nls, &args)) {
        assert!(plain);
        assert_eq!(
            (&it, c),
            (&items, cnt),
            "{:?}",
            String::from_utf16_lossy(text)
        );
    }
    let inc = prior.and_then(|pr| look.incremental_from(&pr, dc, &args, &items, cnt));
    let full = string_analyse(Some(dc), &nls, &args, items.clone(), cnt).expect("analysis");
    look.remember_items(&args, &full, &items, plain);
    (inc, full)
}

/// Random edits of long lines: every incremental analysis equals the full one, field by field
/// and in every answer; most edits are spliced.
fn incremental_differential(dc: &FakeDc, alphabet: &[u16], seed: u64, rounds: usize) -> u64 {
    let mut rng = Rng(seed);
    let before = incr::SPLICES.load(Ordering::Relaxed);
    for flags in [
        SSA_GLYPHS | SSA_LINK | SSA_FALLBACK,
        SSA_GLYPHS | SSA_LINK | SSA_FALLBACK | SSA_TAB,
        SSA_GLYPHS | SSA_LINK,
    ] {
        incr::clear();
        let mut text: Vec<u16> = (0..64 + rng.below(200))
            .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
            .collect();
        for round in 0..rounds {
            let n = text.len();
            match rng.below(6) {
                // typing at the end (the edit-control case), most of the time
                0..=2 => text.push(alphabet[rng.below(alphabet.len() as u64) as usize]),
                3 => {
                    let at = rng.below(n as u64 + 1) as usize;
                    let k = 1 + rng.below(4) as usize;
                    for _ in 0..k {
                        text.insert(at, alphabet[rng.below(alphabet.len() as u64) as usize]);
                    }
                }
                4 if n > 70 => {
                    let at = rng.below(n as u64 - 3) as usize;
                    text.drain(at..at + 1 + rng.below(3) as usize);
                }
                _ => {
                    let at = rng.below(n as u64) as usize;
                    text[at] = alphabet[rng.below(alphabet.len() as u64) as usize];
                }
            }
            let (inc, mut full) = analyse_both(dc, &text, flags);
            if let Some(mut inc) = inc {
                assert!(
                    cache::same_analysis(&inc, &full),
                    "flags {flags:#x} round {round} text {:?}",
                    String::from_utf16_lossy(&text)
                );
                assert_eq!(
                    answers(&mut inc, text.len()),
                    answers(&mut full, text.len()),
                    "flags {flags:#x} round {round}"
                );
                let _ = inc.free(&|_| {});
            }
            let _ = full.free(&|_| {});
        }
    }
    incr::SPLICES.load(Ordering::Relaxed) - before
}

#[test]
fn incremental_equals_full_synthetic_gpos() {
    let _g = cache_test_lock();
    let dc = FakeDc::new(0x7731_0101, None, Some(splice_gpos()));
    let alphabet: Vec<u16> = "AVAVTo aveen~ nTVAxyz 0123\t".encode_utf16().collect();
    let mut spliced = 0;
    for seed in 1..=6u64 {
        spliced += incremental_differential(&dc, &alphabet, seed * 0x9E37_79B9, 160);
    }
    assert!(spliced > 600, "{spliced} splices");
}

#[test]
fn incremental_equals_full_no_gpos_and_stepping_pairs() {
    let _g = cache_test_lock();
    let plain = FakeDc::new(0x7731_0102, None, None);
    let s = incremental_differential(
        &plain,
        &"lorem ipsum 42 ".encode_utf16().collect::<Vec<_>>(),
        7,
        200,
    );
    assert!(s > 300, "{s} splices");
    // a line of nothing but chained two-step pairs: the sync search walks back and forth
    let dc = FakeDc::new(0x7731_0103, None, Some(splice_gpos()));
    let s = incremental_differential(&dc, &"AV".encode_utf16().collect::<Vec<_>>(), 11, 200);
    assert!(s > 100, "{s} splices");
}

#[test]
fn incremental_equals_full_tahoma() {
    let _g = cache_test_lock();
    let Some(dc) = FakeDc::from_file(
        0x7731_0104,
        &format!("{}/tahoma.ttf", crate::ot::tests::wine_fonts()),
    ) else {
        eprintln!("skip: no tahoma.ttf");
        return;
    };
    let alphabet: Vec<u16> = "The quick brown fox jumps over the lazy dog 0123456789 AVATAR Wo,.;"
        .encode_utf16()
        .collect();
    let s = incremental_differential(&dc, &alphabet, 3, 200);
    assert!(s > 200, "{s} splices");
}

/// A long line (past the shaping cache's text bound) still reaches the store, and identical
/// re-analysis of it is a splice with no edited item.
#[test]
fn incremental_long_line() {
    let _g = cache_test_lock();
    incr::clear();
    let dc = FakeDc::new(0x7731_0105, None, Some(splice_gpos()));
    let mut text: Vec<u16> = "The quick brown fox jumps over the lazy dog 0123456789 "
        .encode_utf16()
        .cycle()
        .take(5000)
        .collect();
    let flags = SSA_GLYPHS | SSA_LINK | SSA_FALLBACK;
    let (_, full) = analyse_both(&dc, &text, flags);
    let _ = full.free(&|_| {});
    for k in 0..40u16 {
        text.push(0x61 + k % 26);
        let (inc, mut full) = analyse_both(&dc, &text, flags);
        let mut inc = inc.expect("spliced");
        assert!(cache::same_analysis(&inc, &full));
        assert_eq!(
            answers(&mut inc, text.len()),
            answers(&mut full, text.len())
        );
        let _ = inc.free(&|_| {});
        let _ = full.free(&|_| {});
    }
}

/// A bitmap face (no sfnt tables): every item, tabs and digits included, is shaped per
/// character, so split and new items are analysed whole (tab widths are the risk).
#[test]
fn incremental_equals_full_bitmap_face_with_tabs() {
    let _g = cache_test_lock();
    let mut dc = FakeDc::new(0x7731_0106, None, None);
    dc.tables.clear();
    let alphabet: Vec<u16> = "ab\tcd 12\t;x".encode_utf16().collect();
    let s = incremental_differential(&dc, &alphabet, 5, 200);
    assert!(s > 50, "{s} splices");
}

/// uspbench's typing case natively (cargo test --release -- --ignored typing_bench --nocapture).
#[test]
#[ignore = "benchmark"]
fn typing_bench() {
    let _g = cache_test_lock();
    let Some(dc) = FakeDc::from_file(
        0x7731_0107,
        &format!("{}/tahoma.ttf", crate::ot::tests::wine_fonts()),
    ) else {
        return;
    };
    let typed: Vec<u16> = "The quick brown fox jumps over the lazy dog 0123456789 "
        .encode_utf16()
        .collect();
    // 0: full analysis per key; 1: splice with a full itemize (wx1k); 2: splice + incremental
    // itemize
    for mode in 0..3 {
        incr::clear();
        PHASES.with(|p| *p.borrow_mut() = [0.0; 4]);
        ITEMIZE_FULL.with(|c| c.set(mode == 1));
        let (s0, d0, i0) = (
            incr::SPLICES.load(Ordering::Relaxed),
            incr::DECLINED.load(Ordering::Relaxed),
            incr::ITEMIZED.load(Ordering::Relaxed),
        );
        let mut line = Vec::new();
        let t = Instant::now();
        for k in 0..4000 {
            line.push(typed[k % typed.len()]);
            let flags = SSA_GLYPHS | SSA_LINK | SSA_FALLBACK;
            let mut a = if mode > 0 {
                analyse_inc_only(&dc, &line, flags)
            } else {
                analyse(&dc, &line, flags).expect("analysis")
            };
            // the edit control asks the caret position after every key
            let _ = a.cp_to_x(line.len() as i32, false);
            let _ = a.cp_to_x(line.len() as i32 - 1, true);
            let _ = a.free(&|_| {});
        }
        eprintln!(
            "mode={mode}: {:.1} us per keystroke, splices {} declined {} itemized {}",
            t.elapsed().as_secs_f64() * 1e6 / 4000.0,
            incr::SPLICES.load(Ordering::Relaxed) - s0,
            incr::DECLINED.load(Ordering::Relaxed) - d0,
            incr::ITEMIZED.load(Ordering::Relaxed) - i0
        );
        PHASES.with(|p| {
            eprintln!(
                "phases begin+prior/itemize/incr/remember us per key: {:?}",
                p.borrow().map(|x| x * 1e6 / 4000.0)
            )
        });
    }
    ITEMIZE_FULL.with(|c| c.set(false));
}

thread_local! {
    static PHASES: std::cell::RefCell<[f64; 4]> = const { std::cell::RefCell::new([0.0; 4]) };
    static ITEMIZE_FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The face's On path: incremental itemize and splice when they apply, else full; remembered.
fn analyse_inc_only(dc: &FakeDc, text: &[u16], flags: u32) -> Box<StringAnalysis> {
    let t0 = Instant::now();
    let nls = crate::itemize::tests::SimpleNls;
    let (ctl, st) = (SCRIPT_CONTROL::default(), SCRIPT_STATE::default());
    let args = AnalyseArgs {
        hdc: 7,
        chars: text,
        flags,
        control: Some(ctl),
        state: Some(st),
        tabdef: None,
    };
    let look = cache::begin_with(cache::Mode::On, Some(dc), &args).expect("lookup");
    let prior = if ITEMIZE_FULL.with(std::cell::Cell::get) {
        None
    } else {
        look.prior(&args)
    };
    let t1 = Instant::now();
    let (items, cnt, plain) = match prior.as_ref().and_then(|pr| pr.itemize(&nls, &args)) {
        Some((it, c)) => (it, c, true),
        None => face_itemize(text),
    };
    let prior = prior.or_else(|| look.prior(&args));
    let t2 = Instant::now();
    let a = match prior.and_then(|pr| look.incremental_from(&pr, dc, &args, &items, cnt)) {
        Some(a) => a,
        None => string_analyse(Some(dc), &nls, &args, items.clone(), cnt).expect("analysis"),
    };
    let t3 = Instant::now();
    look.remember_items(&args, &a, &items, plain);
    let t4 = Instant::now();
    PHASES.with(|p| {
        let mut p = p.borrow_mut();
        p[0] += (t1 - t0).as_secs_f64();
        p[1] += (t2 - t1).as_secs_f64();
        p[2] += (t3 - t2).as_secs_f64();
        p[3] += (t4 - t3).as_secs_f64();
    });
    a
}

// ------------------------------------------------------------------ carried caret tables

fn linear_table(adv: &[i32]) -> CaretTable {
    let n = adv.len();
    let lc: Vec<u16> = (0..n).map(|k| k as u16).collect();
    let sva = vec![SCRIPT_VISATTR(0); n];
    let mut sa = SCRIPT_ANALYSIS::default();
    sa.set_eScript(crate::script::SCRIPT_LATIN);
    CaretTable::new(n as i32, n as i32, &lc, &sva, adv, &sa)
}

/// A carried table equals the table built from scratch for random splices, and declines when
/// the sums could round (advances near 2^24).
#[test]
fn carried_caret_table_equals_fresh() {
    let mut rng = Rng(0x5eed_1234);
    let (mut carried, mut declined) = (0, 0);
    for round in 0..3000 {
        let big = round % 10 == 9;
        let pick = |rng: &mut Rng| -> i32 {
            if big {
                (1 << 22) + rng.below(1 << 21) as i32
            } else {
                rng.below(40) as i32 - 5
            }
        };
        let on = 1 + rng.below(300) as usize;
        let old_adv: Vec<i32> = (0..on).map(|_| pick(&mut rng)).collect();
        let old = linear_table(&old_adv);
        // an edit [pl, on - sl) -> m new glyphs; window [lo, hi) around it recomputed
        let pl = rng.below(on as u64 + 1) as usize;
        let sl = rng.below((on - pl) as u64 + 1) as usize;
        let m = rng.below(6) as usize;
        let mut adv: Vec<i32> = old_adv[..pl].to_vec();
        adv.extend((0..m).map(|_| pick(&mut rng)));
        adv.extend_from_slice(&old_adv[on - sl..]);
        let n = adv.len();
        let lo = pl.saturating_sub(rng.below(3) as usize);
        let hi = (pl + m + rng.below(3) as usize).min(n);
        // the window's advances may change too (GPOS)
        for a in &mut adv[lo..hi] {
            *a += rng.below(3) as i32 - 1;
        }
        let dl = n as i64 - on as i64;
        let fresh = linear_table(&adv);
        match CaretTable::carried(&old, &adv, n, lo, hi, dl) {
            Some(t) => {
                carried += 1;
                assert_eq!(t.pos, fresh.pos, "round {round}");
                assert_eq!(t.max_pos, fresh.max_pos);
                for icp in 0..=n as i32 {
                    assert_eq!(t.x(icp, false), fresh.x(icp, false));
                }
            }
            None => declined += 1,
        }
    }
    assert!(
        carried > 2000 && declined > 0,
        "{carried} carried, {declined} declined"
    );
}

/// A long single-item line typed into: the edited item's caret table is carried from keystroke
/// to keystroke and every caret answer is the full analysis's (default on; also run with
/// VMMATE_TEXT_CACHE=verify for the carried path).
#[test]
fn incremental_carries_caret_tables() {
    let _g = cache_test_lock();
    incr::clear();
    let dc = FakeDc::new(0x7731_0108, None, Some(splice_gpos()));
    let mut text: Vec<u16> = "abc def ".encode_utf16().cycle().take(600).collect();
    let flags = SSA_GLYPHS | SSA_LINK | SSA_FALLBACK;
    let (_, mut full) = analyse_both(&dc, &text, flags);
    let _ = answers(&mut full, text.len());
    let _ = full.free(&|_| {});
    let before = CARETS_CARRIED.load(Ordering::Relaxed);
    let mism = cache::MISMATCHES.load(Ordering::Relaxed);
    for k in 0..60u16 {
        let at = if k % 3 == 0 {
            text.len()
        } else {
            100 + usize::from(k)
        };
        text.insert(at, 0x61 + k % 26);
        let (inc, mut full) = analyse_both(&dc, &text, flags);
        let mut inc = inc.expect("spliced");
        assert_eq!(inc.n_items, 1);
        assert_eq!(
            answers(&mut inc, text.len()),
            answers(&mut full, text.len()),
            "key {k}"
        );
        let _ = inc.free(&|_| {});
        let _ = full.free(&|_| {});
    }
    // verify mode compares every carried table with a fresh one
    assert_eq!(cache::MISMATCHES.load(Ordering::Relaxed), mism);
    // tables are built only with the cache on (default; not with VMMATE_TEXT_CACHE=0)
    assert!(
        cache::mode() == cache::Mode::Off || CARETS_CARRIED.load(Ordering::Relaxed) - before >= 50,
        "{} carried",
        CARETS_CARRIED.load(Ordering::Relaxed) - before
    );
}

#[test]
fn text_cache_is_on_unless_switched_off() {
    // Default on, `0`/`off` the kill switch
    use cache::{Mode, parse_mode};
    assert_eq!(parse_mode(None), Mode::On);
    assert_eq!(parse_mode(Some("1")), Mode::On);
    assert_eq!(parse_mode(Some("")), Mode::On);
    assert_eq!(parse_mode(Some("0")), Mode::Off);
    assert_eq!(parse_mode(Some("off")), Mode::Off);
    assert_eq!(parse_mode(Some(" 0 ")), Mode::Off);
    assert_eq!(parse_mode(Some("OFF")), Mode::Off);
    assert_eq!(parse_mode(Some("False")), Mode::Off);
    assert_eq!(parse_mode(Some("no")), Mode::Off);
    assert_eq!(parse_mode(Some("VERIFY")), Mode::Verify);
    assert_eq!(parse_mode(Some("verify")), Mode::Verify);
}

/// FZ2 fuzz finds: ScriptGetLogicalWidths on a right-to-left run whose cluster is counted
/// backwards wrote one past the widths (index out of bounds), and ScriptCPtoX / ScriptXtoCP
/// overflowed on iCP = i32::MAX with fTrailing and on advances that sum past i32 (an app's arrays).
#[test]
fn fz2_caret_math_on_app_arrays() {
    let mut sa = SCRIPT_ANALYSIS::default();
    sa.set_fRTL(1);
    let lc = [0u16, 1, 1];
    let sva = [SCRIPT_VISATTR(0x10); 2];
    let mut widths = [0i32; 3];
    get_logical_widths(&sa, 2, &[10, 20], &lc, &sva, &mut widths);
    assert_eq!(widths, [10, 20, 10]);

    let big = [i32::MAX, i32::MAX, i32::MAX];
    let lc = [0u16, 1, 2];
    let sva = [SCRIPT_VISATTR(0x10); 3];
    for rtl in [0, 1] {
        sa.set_fRTL(rtl);
        for icp in [i32::MIN, -1, 0, 2, i32::MAX] {
            for trailing in [false, true] {
                let _ = cp_to_x(icp, trailing, 3, 3, &lc, &sva, &big, &sa);
            }
        }
        for x in [i32::MIN, -1, 0, i32::MAX] {
            let _ = x_to_cp(x, 3, 3, &lc, &sva, &big, &sa);
            let _ = x_to_cp(x, 3, 3, &lc, &sva, &[i32::MIN; 3], &sa);
        }
        get_logical_widths(&sa, 3, &big, &lc, &sva, &mut widths);
    }

    // ScriptXtoCP inside a two-character cluster whose advance is tiny, zero or negative: Wine
    // steps the cluster's part width (0.5, 0, -1) up to x one at a time (2^32 steps, or forever)
    sa = SCRIPT_ANALYSIS::default();
    let lc = [0u16, 0];
    let sva = [SCRIPT_VISATTR(0x10)];
    for a in [1, 0, -2] {
        for rtl in [0, 1] {
            sa.set_fRTL(rtl);
            for x in [0, 1, i32::MAX] {
                let (cp, _) = x_to_cp(x, 2, 1, &lc, &sva, &[a], &sa);
                assert!((-1..=i32::MAX).contains(&cp));
            }
        }
    }
    sa.set_fRTL(0);
    assert_eq!(x_to_cp(1, 2, 1, &lc, &sva, &[4], &sa), (0, 1));
    // the one-step count equals the stepped loop's on both sides of the cut (exact multiples too)
    for rtl in [0, 1] {
        sa.set_fRTL(rtl);
        let step = |x| x_to_cp(x, 2, 1, &lc, &sva, &[2], &sa);
        let near: Vec<_> = (0..12).map(step).collect();
        let far: Vec<_> = (0..12).map(|k| step(k + 1000)).collect();
        assert!(
            near.iter()
                .chain(&far)
                .all(|&(cp, t)| (-1..=1_100).contains(&cp) && (0..=2).contains(&t)),
            "{near:?} {far:?}"
        );
    }
}

/// Wine's usp10 test_ScriptPlace (usp10.c:2152): the font instance's glyph and
/// width maps outlive script caches, but a fresh cache answers a call without a DC with E_PENDING
/// as Wine and Windows do (their maps are per cache), and answers once a call with a DC taught it.
#[test]
fn fresh_cache_without_dc_is_pending() {
    let dc = FakeDc::new(0x5EE7, None, None);
    let ddc: &dyn Dc = &dc;
    let mut h: Handle = core::ptr::null();
    assert_eq!(init_cache(Some(&dc), Some(&mut h)), S_OK);
    // SAFETY: a live handle we hold
    let sc = unsafe { cache_ref(h) };
    let mut g = [0u16; 2];
    assert_eq!(get_cmap(Some(ddc), sc, &[0x61, 0x62], 0, &mut g), S_OK);
    let mut abc = ABC::default();
    assert_eq!(get_glyph_abc_width(Some(ddc), sc, g[0], &mut abc), S_OK);
    // the cache that learned them answers without a DC
    let mut g1 = [0u16; 1];
    assert_eq!(get_cmap(None, sc, &[0x61], 0, &mut g1), S_OK);
    assert_eq!(g1[0], g[0]);
    assert_eq!(get_glyph_abc_width(None, sc, g[0], &mut abc), S_OK);
    // SAFETY: the handle we hold
    let _ = unsafe { free_cache(Some(&mut h)) };
    // a fresh cache of the same font: the instance still has both, the cache has learned neither
    let mut h2: Handle = core::ptr::null();
    assert_eq!(init_cache(Some(&dc), Some(&mut h2)), S_OK);
    // SAFETY: a live handle we hold
    let sc2 = unsafe { cache_ref(h2) };
    assert_eq!(get_cmap(None, sc2, &[0x61], 0, &mut g1), E_PENDING);
    assert_eq!(get_glyph_abc_width(None, sc2, g[0], &mut abc), E_PENDING);
    // a call with a DC teaches this cache (from the instance's maps, no GDI query needed)
    assert_eq!(get_cmap(Some(ddc), sc2, &[0x61], 0, &mut g1), S_OK);
    assert_eq!(get_glyph_abc_width(Some(ddc), sc2, g[0], &mut abc), S_OK);
    assert_eq!(get_cmap(None, sc2, &[0x61], 0, &mut g1), S_OK);
    assert_eq!(get_glyph_abc_width(None, sc2, g[0], &mut abc), S_OK);
    assert_eq!(
        get_cmap(None, sc2, &[0x62], 0, &mut g1),
        E_PENDING,
        "not learned by this cache"
    );
    // SAFETY: the handle we hold
    let _ = unsafe { free_cache(Some(&mut h2)) };
}

/// Review finding: a shaping-cache hit replays an analysis without asking the
/// glyph and width maps, so it teaches the cache what the uncached analysis would have: a NULL-HDC
/// call afterwards answers as Wine's would.
#[test]
fn shaping_cache_hit_teaches_the_cache() {
    let dc = FakeDc::new(0x5EE8, None, None);
    let t: Vec<u16> = "hit me".encode_utf16().collect();
    let (a, hit) = analyse_cached(&dc, &t, SSA_GLYPHS).expect("analysis");
    assert!(!hit);
    let _ = a.free(&|_| {});
    let (b, hit) = analyse_cached(&dc, &t, SSA_GLYPHS).expect("analysis");
    assert!(hit);
    // SAFETY: the item's live handle (the analysis holds a reference)
    let sc = unsafe { cache_ref(b.glyphs[0].sc) };
    let ddc: Option<&dyn Dc> = None;
    let mut g = [0u16; 1];
    assert_eq!(get_cmap(ddc, sc, &t[..1], 0, &mut g), S_OK);
    let mut abc = ABC::default();
    assert_eq!(
        get_glyph_abc_width(ddc, sc, b.glyphs[0].glyphs[0], &mut abc),
        S_OK
    );
    assert_eq!(
        get_cmap(ddc, sc, &[0x7a], 0, &mut g),
        E_PENDING,
        "not in the text"
    );
    let _ = b.free(&|_| {});
}
