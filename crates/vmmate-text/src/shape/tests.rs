// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! Shaping tests on real fonts read from disk (Wine's Tahoma for Latin, macOS's Tahoma for
//! Arabic) through a mock DC, plus the cluster bookkeeping helpers.

use super::*;
use crate::ot::tests::{FontFile, MockDc, wine_fonts};
use crate::types::TEXTMETRICW;

const MAC_TAHOMA: &str = "/System/Library/Fonts/Supplemental/Tahoma.ttf";

/// Host bench of the shaping path a Latin run takes: `cargo test --release -p
/// vmmate-text bench_latin_shape -- --ignored --nocapture` (BENCH_N iterations, default 20000).
#[test]
#[ignore = "bench"]
fn bench_latin_shape() {
    let Some(env) =
        Env::open(MAC_TAHOMA).or_else(|| Env::open(&format!("{}/tahoma.ttf", wine_fonts())))
    else {
        return;
    };
    let f = env.ctx();
    let text: Vec<u16> = "The quick brown fox jumps over the lazy dog, 0123456789 AV To Wa"
        .encode_utf16()
        .collect();
    let n: u32 = std::env::var("BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20000);
    let t0 = std::time::Instant::now();
    for _ in 0..n {
        let mut a = sa(script::SCRIPT_LATIN);
        let (glyphs, _lc, _gp, _cp) = shape(&env, &mut a, &text);
        let mut adv = vec![1000; glyphs.len()];
        let mut off = vec![GOFFSET::default(); glyphs.len()];
        apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
        std::hint::black_box(&adv);
    }
    let t1 = t0.elapsed();
    let mut a = sa(script::SCRIPT_LATIN);
    let (glyphs, _lc, _gp, _cp) = shape(&env, &mut a, &text);
    let t2 = std::time::Instant::now();
    for _ in 0..n {
        let mut adv = vec![1000; glyphs.len()];
        let mut off = vec![GOFFSET::default(); glyphs.len()];
        apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
        std::hint::black_box(&adv);
    }
    println!(
        "shape+place {:.2} us, place only {:.2} us ({} glyphs)",
        t1.as_secs_f64() * 1e6 / f64::from(n),
        t2.elapsed().as_secs_f64() * 1e6 / f64::from(n),
        glyphs.len()
    );
}

/// Host bench on hard fonts (Coverage/ClassDef sharing by offset): `cargo test
/// --release -p vmmate-text bench_hard_fonts -- --ignored --nocapture`. Fonts from `WX1F_FONTS`
/// (default ~/.vmmate/cache/shape-fonts; missing ones are skipped). Per font: cold = the first
/// shape and place on a new face (every lookup the text needs compiled), warm = one shape and
/// place on the compiled face (BENCH_N iterations, default 2000).
#[test]
#[ignore = "bench"]
fn bench_hard_fonts() {
    let dir = std::env::var("WX1F_FONTS").unwrap_or_else(|_| {
        format!(
            "{}/.vmmate/cache/shape-fonts",
            std::env::var("HOME").unwrap_or_default()
        )
    });
    let n: u32 = std::env::var("BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000);
    let cases: &[(&str, u16, &str)] = &[
        (
            "NotoSansArabic.ttf",
            script::SCRIPT_ARABIC,
            "\u{645}\u{631}\u{62d}\u{628}\u{627} \u{628}\u{650}\u{633}\u{652}\u{645}\u{650} \u{627}\u{644}\u{644}\u{651}\u{64e}\u{647}\u{650} \u{644}\u{627} \u{641}\u{64a} \u{628}\u{64a}\u{62a}",
        ),
        (
            "Amiri-Regular.ttf",
            script::SCRIPT_ARABIC,
            "\u{645}\u{631}\u{62d}\u{628}\u{627} \u{628}\u{650}\u{633}\u{652}\u{645}\u{650} \u{627}\u{644}\u{644}\u{651}\u{64e}\u{647}\u{650} \u{644}\u{645}\u{62d} \u{645}\u{62d}\u{645}\u{62f}",
        ),
        (
            "NotoNastaliqUrdu.ttf",
            script::SCRIPT_ARABIC,
            "\u{627}\u{631}\u{62f}\u{648} \u{627}\u{6cc}\u{6a9} \u{632}\u{628}\u{627}\u{646} \u{6c1}\u{6d2} \u{67e}\u{627}\u{6a9}\u{633}\u{62a}\u{627}\u{646} \u{646}\u{633}\u{62a}\u{639}\u{644}\u{6cc}\u{642}",
        ),
        (
            "NotoSerifHebrew.ttf",
            script::SCRIPT_HEBREW,
            "\u{5d1}\u{5bc}\u{5b0}\u{5e8}\u{5b5}\u{5d0}\u{5e9}\u{5c1}\u{5b4}\u{5d9}\u{5ea} \u{5d1}\u{5bc}\u{5b8}\u{5e8}\u{5b8}\u{5d0} \u{5d0}\u{5b1}\u{5dc}\u{5b9}\u{5d4}\u{5b4}\u{5d9}\u{5dd}",
        ),
        (
            "NotoSansThai.ttf",
            script::SCRIPT_THAI,
            "\u{e2a}\u{e27}\u{e31}\u{e2a}\u{e14}\u{e35}\u{e04}\u{e23}\u{e31}\u{e1a}\u{e19}\u{e49}\u{e33}\u{e17}\u{e35}\u{e48}\u{e1c}\u{e39}\u{e49}\u{e43}\u{e2b}\u{e0d}\u{e48}",
        ),
        (
            "NotoSansCJKsc-Regular.otf",
            script::SCRIPT_CJK_HAN,
            "\u{4e2d}\u{6587}\u{6d4b}\u{8bd5}\u{65e5}\u{672c}\u{8a9e}\u{300c}\u{4f60}\u{597d}\u{300d}\u{3001}\u{4e16}\u{754c}\u{3002}",
        ),
    ];
    let mut paths: Vec<(String, u16, &str)> = cases
        .iter()
        .map(|(f, e, t)| (format!("{dir}/{f}"), *e, *t))
        .collect();
    paths.push((
        MAC_TAHOMA.into(),
        script::SCRIPT_LATIN,
        "The quick brown fox jumps over the lazy dog, 0123456789 AV To Wa",
    ));
    for (path, e, text) in paths {
        let text: Vec<u16> = text.encode_utf16().collect();
        let run = |env: &Env| {
            let f = env.ctx();
            let mut a = sa(e);
            if script::info(e).a.fRTL() != 0 {
                a.set_fRTL(1);
            }
            let (glyphs, _lc, _gp, _cp) = shape(env, &mut a, &text);
            let mut adv = vec![1000; glyphs.len()];
            let mut off = vec![GOFFSET::default(); glyphs.len()];
            apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
            std::hint::black_box((&adv, &off));
            glyphs.len()
        };
        let Some(env) = Env::open(&path) else {
            continue;
        };
        let t0 = std::time::Instant::now();
        let ng = run(&env);
        let cold = t0.elapsed();
        let t1 = std::time::Instant::now();
        for _ in 0..n {
            run(&env);
        }
        let warm = t1.elapsed();
        let ops = {
            let _s = crate::ot::ops_scope_with(1 << 40);
            run(&env);
            (1i64 << 40) - crate::ot::ops_left()
        };
        // every lookup of a fresh face: the compile cost (best of 5) and compile bytes used,
        // without and with Coverage/ClassDef sharing
        let total: i64 = [b"GSUB", b"GPOS"]
            .iter()
            .filter_map(|t| env.font.table(t))
            .map(|d| crate::ot::budget_total(d.len()))
            .sum();
        for share in [false, true] {
            crate::ot::NO_SHARE.store(!share, std::sync::atomic::Ordering::Relaxed);
            let (mut best, mut used) = (f64::MAX, 0);
            for _ in 0..5 {
                let face = env.font.face();
                let t2 = std::time::Instant::now();
                let (gsub, gpos) = face.compile_all();
                best = best.min(t2.elapsed().as_secs_f64() * 1e6);
                used = total - gsub.map_or(0, |g| g.1) - gpos.map_or(0, |g| g.1);
            }
            println!(
                "bench {:28} compile-all share={} {:8.1} us  compiled bytes {used}",
                path.rsplit('/').next().unwrap_or(&path),
                u8::from(share),
                best,
            );
        }
        crate::ot::NO_SHARE.store(false, std::sync::atomic::Ordering::Relaxed);
        println!(
            "bench {:28} cold {:8.1} us  warm {:7.2} us  ({} chars -> {ng} glyphs, {ops} ops, budget {})",
            path.rsplit('/').next().unwrap_or(&path),
            cold.as_secs_f64() * 1e6,
            warm.as_secs_f64() * 1e6 / f64::from(n),
            text.len(),
            (text.len() as i64 * 4096).clamp(1 << 17, 1 << 23)
        );
    }
}

struct Env {
    font: FontFile,
    face: OtFace,
    dc: MockDc,
    otm: OutlineMetrics,
    lf: LOGFONTW,
    tm: TEXTMETRICW,
    sfp: SCRIPT_FONTPROPERTIES,
}

impl Env {
    fn open(path: &str) -> Option<Self> {
        let font = FontFile::open(path)?;
        let face = font.face();
        let dc = MockDc::new(&font);
        let em = font.units_per_em();
        // em height == em square: device units equal design units
        let tm = TEXTMETRICW {
            tmAscent: em as i32,
            ..Default::default()
        };
        let otm = OutlineMetrics {
            otmTextMetrics: tm,
            otmEMSquare: em,
            ..Default::default()
        };
        let sfp = SCRIPT_FONTPROPERTIES {
            cBytes: 16,
            wgBlank: dc.glyph(0x20),
            wgDefault: 0,
            wgInvalid: 0,
            wgKashida: 0xffff,
            iKashidaWidth: 0,
        };
        Some(Self {
            font,
            face,
            dc,
            otm,
            lf: LOGFONTW::default(),
            tm,
            sfp,
        })
    }
    fn ctx(&self) -> FontCtx<'_> {
        FontCtx {
            dc: Some(&self.dc),
            ot: &self.face,
            otm: Some(&self.otm),
            lf: &self.lf,
            tm: &self.tm,
            sfp: &self.sfp,
            user_script: 0,
            user_lang: 0,
        }
    }
    fn glyphs(&self, s: &[u16]) -> Vec<u16> {
        s.iter().map(|&c| self.dc.glyph(c)).collect()
    }
}

fn sa(e: u16) -> SCRIPT_ANALYSIS {
    let mut a = script::info(e).a;
    a.set_eScript(e);
    a
}

/// ScriptShapeOpenType's sequence for an LTR run (no surrogates): glyphs, clusters, contextual
/// shaping, default features, glyph properties.
fn shape(
    env: &Env,
    a: &mut SCRIPT_ANALYSIS,
    text: &[u16],
) -> (
    Vec<u16>,
    Vec<u16>,
    Vec<SCRIPT_GLYPHPROP>,
    Vec<SCRIPT_CHARPROP>,
) {
    let f = env.ctx();
    let n = text.len();
    let rtl = a.fLogicalOrder() == 0 && a.fRTL() != 0;
    let mut chars: Vec<u16> = (0..n)
        .map(|i| text[if rtl { n - 1 - i } else { i }])
        .collect();
    let mut log_clust: Vec<u16> = (0..n)
        .map(|i| if rtl { (n - 1 - i) as u16 } else { i as u16 })
        .collect();
    let mut glyphs = env.glyphs(&chars);
    glyphs.resize(n * 2 + 16, 0);
    let mut count = n as i32;
    contextual_shaping(
        &f,
        a,
        &mut chars,
        &mut glyphs,
        &mut count,
        glyphs_len(n),
        &mut log_clust,
    );
    apply_default_features(
        &f,
        a,
        &mut glyphs,
        &mut count,
        glyphs_len(n),
        n as i32,
        &mut log_clust,
    );
    glyphs.truncate(count as usize);
    let mut gp = vec![SCRIPT_GLYPHPROP::default(); glyphs.len()];
    let mut cp = vec![SCRIPT_CHARPROP::default(); n];
    char_glyph_prop(&f, a, text, &glyphs, &mut log_clust, &mut cp, &mut gp);
    (glyphs, log_clust, gp, cp)
}

fn glyphs_len(n: usize) -> i32 {
    (n * 2 + 16) as i32
}

#[test]
fn supported_scripts() {
    for e in [
        script::SCRIPT_LATIN,
        script::SCRIPT_ARABIC,
        script::SCRIPT_HEBREW,
        script::SCRIPT_GREEK,
        script::SCRIPT_CJK_HAN,
        script::SCRIPT_THAI,
        script::SCRIPT_TIBETAN,
        script::SCRIPT_MONGOLIAN,
        script::SCRIPT_CONTROL,
    ] {
        assert!(script_supported(e), "{e:#x}");
    }
    for e in [
        script::SCRIPT_DEVANAGARI,
        script::SCRIPT_TAMIL,
        script::SCRIPT_SINHALA,
        script::SCRIPT_KHMER,
        script::SCRIPT_BENGALI_NUMERIC,
    ] {
        assert!(!script_supported(e), "{e:#x}");
    }
    assert!(!script_supported(500));
}

#[test]
fn log_clust_helpers() {
    assert_eq!(find_glyph_in_log_clust(&[0, 0, 1, 2], 0), 0);
    assert_eq!(find_glyph_in_log_clust(&[0, 1, 1, 2], 1), 1);
    assert_eq!(find_glyph_in_log_clust(&[3, 2, 2, 0], 2), 1);
    assert_eq!(find_glyph_in_log_clust(&[0, 1, 2], 5), -1);
    // a two-glyph ligature at the start
    let mut lc = [0, 1, 2, 3];
    update_clusters(1, -1, 1, &mut lc);
    assert_eq!(lc, [0, 0, 1, 2]);
    // one glyph more, next index 2: Wine shifts from glyph 1 on
    let mut lc = [0, 1, 2];
    update_clusters(2, 1, 1, &mut lc);
    assert_eq!(lc, [0, 2, 3]);
}

#[test]
fn latin_kerning_and_props() {
    let Some(env) = Env::open(&format!("{}/tahoma.ttf", wine_fonts())) else {
        return;
    };
    let f = env.ctx();
    let mut a = sa(script::SCRIPT_LATIN);
    let text: Vec<u16> = "AV a".encode_utf16().collect();
    let (glyphs, log_clust, gp, cp) = shape(&env, &mut a, &text);
    assert_eq!(glyphs, env.glyphs(&text));
    assert_eq!(log_clust, [0, 1, 2, 3]);
    assert_eq!(gp[2].sva.uJustification(), SCRIPT_JUSTIFY_BLANK);
    assert_eq!(cp[2].fCanGlyphAlone(), 1);
    assert_eq!(gp[0].sva.uJustification(), SCRIPT_JUSTIFY_CHARACTER);
    assert!(gp.iter().all(|p| p.sva.fClusterStart() == 1));
    let mut adv = vec![1000; glyphs.len()];
    let mut off = vec![GOFFSET::default(); glyphs.len()];
    apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
    assert!(adv[0] < 1000, "A-V kerning: {adv:?}");
    assert_eq!(adv[1..], [1000, 1000, 1000]);
}

#[test]
fn latin_combining_mark() {
    let Some(env) = Env::open(&format!("{}/tahoma.ttf", wine_fonts())) else {
        return;
    };
    if env.dc.glyph(0x301) == 0 || env.face.gdef_class(env.dc.glyph(0x301)) != 3 {
        return;
    }
    let mut a = sa(script::SCRIPT_LATIN);
    let (glyphs, log_clust, gp, _) = shape(&env, &mut a, &[u16::from(b'e'), 0x301]);
    assert_eq!(glyphs.len(), 2);
    assert_eq!(
        (
            gp[1].sva.fClusterStart(),
            gp[1].sva.fDiacritic(),
            gp[1].sva.fZeroWidth()
        ),
        (0, 1, 1)
    );
    assert_eq!(gp[1].sva.uJustification(), SCRIPT_JUSTIFY_NONE);
    assert_eq!(log_clust, [0, 0]);
}

#[test]
fn arabic_contextual_forms_and_lam_alef() {
    let Some(env) = Env::open(MAC_TAHOMA) else {
        return;
    };
    if !env.face.has_gsub() || env.dc.glyph(0x633) == 0 {
        return;
    }
    let f = env.ctx();
    // seen lam alef meem (logical order), an RTL item
    let text = [0x633u16, 0x644, 0x627, 0x645];
    let mut a = sa(script::SCRIPT_ARABIC);
    a.set_fRTL(1);
    a.s.set_uBidiLevel(1);
    assert_eq!(check_required_features(&f, &a), S_OK);
    let (glyphs, log_clust, gp, _) = shape(&env, &mut a, &text);
    // lam + alef became the final lam-alef ligature through rlig; visual order meem, lam-alef, seen
    let want = env.glyphs(&[0xfee1, 0xfefc, 0xfeb3]);
    assert_eq!(glyphs.len(), 3, "{glyphs:?} log {log_clust:?}");
    assert_eq!(
        glyphs[1..],
        want[1..],
        "{glyphs:?} vs presentation forms {want:?}"
    );
    assert_eq!(log_clust, [2, 1, 1, 0]);
    assert_eq!(
        gp[2].sva.uJustification(),
        SCRIPT_JUSTIFY_ARABIC_SEEN,
        "initial seen"
    );
    let mut adv = vec![500; glyphs.len()];
    let mut off = vec![GOFFSET::default(); glyphs.len()];
    apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
    // without GSUB the presentation-form-B fallback only touches isolated forms
    let plain = OtFace::new(None, None, None, None);
    let f2 = FontCtx { ot: &plain, ..f };
    let mut chars = vec![0x645u16];
    let mut g = env.glyphs(&chars);
    g.resize(4, 0);
    let mut count = 1;
    let mut lc = [0u16];
    contextual_shaping(&f2, &mut a, &mut chars, &mut g, &mut count, 4, &mut lc);
    assert_eq!(g[0], env.dc.glyph(0xfee1));
}

#[test]
fn feature_queries() {
    let Some(env) = Env::open(&format!("{}/tahoma.ttf", wine_fonts())) else {
        return;
    };
    let f = env.ctx();
    let a = sa(script::SCRIPT_LATIN);
    let mut tags = [0u32; 64];
    let mut n = 0;
    assert_eq!(font_script_tags(&f, Some(&a), 64, &mut tags, &mut n), S_OK);
    assert_eq!((n, tags[0]), (1, ms_tag(b"latn")));
    assert_eq!(
        font_language_tags(&f, Some(&a), ms_tag(b"latn"), 64, &mut tags, &mut n),
        S_OK
    );
    assert_eq!(
        font_feature_tags(
            &f,
            Some(&a),
            ms_tag(b"latn"),
            ms_tag(b"dflt"),
            64,
            &mut tags,
            &mut n
        ),
        S_OK
    );
    assert!(tags[..n as usize].contains(&ms_tag(b"kern")));
    let ab: Vec<u16> = "ab".encode_utf16().collect();
    assert_eq!(
        gsub_feature_applies_to_chars(&f, &a, &ab, 1, ms_tag(b"liga")),
        0
    );
    assert_eq!(
        cmap_glyph_index(&f, u32::from(b'A'), 0),
        (1, env.dc.glyph(u16::from(b'A')))
    );
    assert_eq!(
        cmap_glyph_index(&f, 0x1f600, crate::font::GGI_MARK_NONEXISTING_GLYPHS),
        (0, 0xffff)
    );
    let _ = env.font.units_per_em();
}

/// Every script's shaping path runs on a real font without panicking, for odd inputs too.
#[test]
fn all_scripts_never_panic() {
    let Some(env) =
        Env::open(MAC_TAHOMA).or_else(|| Env::open(&format!("{}/tahoma.ttf", wine_fonts())))
    else {
        return;
    };
    let f = env.ctx();
    let samples: [&[u16]; 5] = [
        &[0x633, 0x644, 0x627, 0x20, 0x645, 0x64b, 0x64b],
        &[0x5d0, 0x5b0, 0x5b0, 0x5d1],
        &[0xe01, 0xe48, 0xe48, 0xe33],
        &[0x710, 0x715, 0x72a, 0x710],
        &[0xa840, 0xa873, 0x1820, 0x1821, 0x20, 0x41],
    ];
    for e in 0..script::SCRIPT_COUNT as u16 {
        if !script_supported(e) {
            continue;
        }
        for rtl in [false, true] {
            for text in samples {
                let mut a = sa(e);
                a.set_fRTL(u16::from(rtl));
                let (glyphs, _, _, _) = shape(&env, &mut a, text);
                let mut adv = vec![100; glyphs.len()];
                let mut off = vec![GOFFSET::default(); glyphs.len()];
                apply_positions(&f, &a, &glyphs, &mut adv, &mut off);
            }
        }
    }
}
