// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// The ot_shape fuzz entry point, shared by fuzz_targets/ot_shape.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver), so both fuzz the same code.
//
// OpenType layout tables (cmap format 12, GSUB, GPOS, GDEF) as OtFace compiles them, the
// script/language/feature enumeration Uniscribe exposes, every lookup of the found features
// applied at each glyph, and the shaping pipeline (contextual shaping, default GSUB features,
// glyph properties, GDEF props, GPOS placement) over a fuzzed run of text.
//
// Input: script byte, flag byte, four u16 LE table lengths (GSUB, GPOS, GDEF, cmap; 0 = no
// table), the tables, then the text as u16 LE (at most 96 characters).
use vmmate_text::font::Dc;
use vmmate_text::ot::{FEATURE_GPOS_TABLE, FEATURE_GSUB_TABLE, OtFace, ops_scope};
use vmmate_text::script;
use vmmate_text::shape::{self, FontCtx};
use vmmate_text::types::{
    ABC, FONTSIGNATURE, GOFFSET, LOGFONTW, OutlineMetrics, SCRIPT_CHARPROP, SCRIPT_FONTPROPERTIES,
    SCRIPT_GLYPHPROP, TEXTMETRICW, ms_tag,
};

/// Glyphs are the character's low 10 bits (0 for U+0000); no metrics.
struct FuzzDc;

impl Dc for FuzzDc {
    fn glyph_indices(&self, chars: &[u16], out: &mut [u16], _: u32) -> bool {
        for (o, &c) in out.iter_mut().zip(chars) {
            *o = c & 0x3ff;
        }
        true
    }
    fn font_data(&self, _: u32, _: u32, _: Option<&mut [u8]>) -> u32 {
        u32::MAX
    }
    fn text_metrics(&self) -> Option<TEXTMETRICW> {
        None
    }
    fn outline_metrics(&self) -> Option<OutlineMetrics> {
        None
    }
    fn logfont(&self) -> Option<LOGFONTW> {
        None
    }
    fn char_abc_widths_i(&self, _: &[u16], _: &mut [ABC]) -> bool {
        false
    }
    fn char_width_i(&self, _: &[u16], _: &mut [i32]) -> bool {
        false
    }
    fn char_abc_width_w(&self, _: u32, _: &mut ABC) -> bool {
        false
    }
    fn text_charset_info(&self) -> (u32, FONTSIGNATURE) {
        (0, FONTSIGNATURE::default())
    }
}

const FEATURES: [&[u8; 4]; 12] = [
    b"ccmp", b"liga", b"locl", b"init", b"medi", b"fina", b"isol", b"rlig", b"kern", b"mark",
    b"mkmk", b"vert",
];

pub fn run(data: &[u8]) {
    if data.len() < 10 {
        return;
    }
    let (e, flags) = (u16::from(data[0]), data[1]);
    let mut rest = &data[10..];
    let mut tables: [Option<Vec<u8>>; 4] = Default::default();
    for (i, t) in tables.iter_mut().enumerate() {
        let n = usize::from(u16::from_le_bytes([data[2 + 2 * i], data[3 + 2 * i]])).min(rest.len());
        if n > 0 {
            *t = Some(rest[..n].to_vec());
        }
        rest = &rest[n..];
    }
    let text: Vec<u16> = rest
        .as_chunks::<2>()
        .0
        .iter()
        .take(96)
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let [gsub, gpos, gdef, cmap] = tables;
    let face = OtFace::new(gsub, gpos, gdef, cmap);
    let _ops = ops_scope(text.len().max(1));

    for c in [0x1_0000u32, 0x1_f600, 0x2_0000, u32::from(e) << 12] {
        let _ = face.cmap12_glyph(c);
    }
    let _ = face.gdef_class(u16::from(flags));
    let mut scripts = [0u32; 64];
    let mut n = 0;
    let _ = face.script_tags(0, 64, &mut scripts, &mut n);
    let glyphs0: Vec<u16> = text.iter().map(|&c| c & 0x3ff).collect();
    for &s in scripts.iter().take(n.clamp(0, 8) as usize) {
        let mut langs = [0u32; 32];
        let mut nl = 0;
        let _ = face.language_tags(s, 0, 32, &mut langs, &mut nl);
        let _ = face.language_tags(s, ms_tag(b"TRK "), 32, &mut langs, &mut nl);
        for &l in [0u32]
            .iter()
            .chain(langs.iter().take(nl.clamp(0, 4) as usize))
        {
            let mut feats = [0u32; 64];
            let mut nf = 0;
            for t in [0, FEATURE_GSUB_TABLE, FEATURE_GPOS_TABLE] {
                let _ = face.feature_tags(s, l, flags & 1 != 0, t, 64, &mut feats, &mut nf);
            }
            for f in FEATURES {
                let Some(feat) = face.find_feature(s, l, ms_tag(f), FEATURE_GSUB_TABLE) else {
                    continue;
                };
                for lookup in face.feature_lookups(feat).take(8) {
                    let mut g = glyphs0.clone();
                    g.resize(g.len() * 3 + 8, 0);
                    let mut count = glyphs0.len() as i32;
                    let mut i = 0;
                    while i >= 0 && i < count && i < 256 {
                        let next =
                            face.apply_gsub_lookup(u32::from(lookup), &mut g, i, 1, &mut count);
                        i = if next > i { next } else { i + 1 };
                    }
                }
            }
        }
    }

    // the shaping sequence of ScriptShapeOpenType / ScriptPlaceOpenType
    let (dc, lf, tm) = (
        FuzzDc,
        LOGFONTW::default(),
        TEXTMETRICW {
            tmAscent: 2048,
            ..Default::default()
        },
    );
    let otm = OutlineMetrics {
        otmTextMetrics: tm,
        otmEMSquare: 2048,
        ..Default::default()
    };
    let sfp = SCRIPT_FONTPROPERTIES {
        cBytes: 16,
        wgKashida: 0xffff,
        ..Default::default()
    };
    let f = FontCtx {
        dc: Some(&dc),
        ot: &face,
        otm: Some(&otm),
        lf: &lf,
        tm: &tm,
        sfp: &sfp,
        user_script: if flags & 2 != 0 { scripts[0] } else { 0 },
        user_lang: 0,
    };
    let mut sa = script::info(e).a;
    sa.set_eScript(e);
    if flags & 4 != 0 {
        sa.set_fRTL(1);
    }
    let mut chars = text.clone();
    let max_glyphs = chars.len() as i32 * 3 / 2 + 16;
    let mut glyphs = glyphs0.clone();
    glyphs.resize(max_glyphs as usize, 0);
    let mut log_clust: Vec<u16> = (0..chars.len() as u16).collect();
    let mut n_glyphs = chars.len() as i32;
    let _ = shape::check_required_features(&f, &sa);
    shape::contextual_shaping(
        &f,
        &mut sa,
        &mut chars,
        &mut glyphs,
        &mut n_glyphs,
        max_glyphs,
        &mut log_clust,
    );
    shape::apply_default_features(
        &f,
        &mut sa,
        &mut glyphs,
        &mut n_glyphs,
        max_glyphs,
        chars.len() as i32,
        &mut log_clust,
    );
    let ng = usize::try_from(n_glyphs).unwrap_or(0).min(glyphs.len());
    let mut char_props = vec![SCRIPT_CHARPROP::default(); chars.len()];
    let mut glyph_props = vec![SCRIPT_GLYPHPROP::default(); ng];
    shape::char_glyph_prop(
        &f,
        &sa,
        &chars,
        &glyphs[..ng],
        &mut log_clust,
        &mut char_props,
        &mut glyph_props,
    );
    shape::gdef_update_glyph_props(&f, &glyphs[..ng], &log_clust, &mut glyph_props);
    let mut adv = vec![1000i32; ng];
    let mut goff = vec![GOFFSET::default(); ng];
    shape::apply_positions(&f, &sa, &glyphs[..ng], &mut adv, &mut goff);
}
