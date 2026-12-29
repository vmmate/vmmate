// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/shape.c
//   Copyright 2010 CodeWeavers, Aric Stewart
//! Wine's `ShapingData[]` (shape.c): per-script default GSUB/GPOS features, required features,
//! the newer OpenType script tag, and which contextual / glyph-property procedures run.

use crate::types::ms_tag;

/// A feature record (`OPENTYPE_FEATURE_RECORD`): tag and lParameter.
pub type Feat = (u32, i32);

const fn t(s: &[u8; 4]) -> u32 {
    ms_tag(s)
}

pub static STANDARD: [Feat; 2] = [(t(b"ccmp"), 1), (t(b"locl"), 1)];
pub static LATIN: [Feat; 4] = [
    (t(b"locl"), 1),
    (t(b"ccmp"), 1),
    (t(b"liga"), 1),
    (t(b"clig"), 1),
];
pub static LATIN_GPOS: [Feat; 3] = [(t(b"kern"), 1), (t(b"mark"), 1), (t(b"mkmk"), 1)];
pub static ARABIC: [Feat; 6] = [
    (t(b"rlig"), 1),
    (t(b"calt"), 1),
    (t(b"liga"), 1),
    (t(b"dlig"), 1),
    (t(b"cswh"), 1),
    (t(b"mset"), 1),
];
pub static REQ_ARABIC: [u32; 4] = [t(b"fina"), t(b"init"), t(b"medi"), t(b"rlig")];
pub static ARABIC_GPOS: [Feat; 4] = [
    (t(b"curs"), 1),
    (t(b"kern"), 1),
    (t(b"mark"), 1),
    (t(b"mkmk"), 1),
];
pub static HEBREW: [Feat; 2] = [(t(b"ccmp"), 1), (t(b"dlig"), 0)];
pub static HEBREW_GPOS: [Feat; 2] = [(t(b"kern"), 1), (t(b"mark"), 1)];
pub static SYRIAC: [Feat; 4] = [
    (t(b"rlig"), 1),
    (t(b"calt"), 1),
    (t(b"liga"), 1),
    (t(b"dlig"), 1),
];
pub static REQ_SYRIAC: [u32; 7] = [
    t(b"fina"),
    t(b"fin2"),
    t(b"fin3"),
    t(b"init"),
    t(b"medi"),
    t(b"med2"),
    t(b"rlig"),
];
pub static SYRIAC_GPOS: [Feat; 3] = [(t(b"kern"), 1), (t(b"mark"), 1), (t(b"mkmk"), 1)];
pub static SINHALA: [Feat; 3] = [(t(b"blws"), 1), (t(b"abvs"), 1), (t(b"psts"), 1)];
pub static TIBETAN: [Feat; 2] = [(t(b"abvs"), 1), (t(b"blws"), 1)];
pub static TIBETAN_GPOS: [Feat; 2] = [(t(b"abvm"), 1), (t(b"blwm"), 1)];
pub static PHAGS: [Feat; 3] = [(t(b"abvs"), 1), (t(b"blws"), 1), (t(b"calt"), 1)];
pub static THAI: [Feat; 1] = [(t(b"ccmp"), 1)];
pub static THAI_GPOS: [Feat; 3] = [(t(b"kern"), 1), (t(b"mark"), 1), (t(b"mkmk"), 1)];
pub static REQ_LAO: [u32; 1] = [t(b"ccmp")];
pub static REQ_DEVANAGARI: [u32; 11] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"blwf"),
    t(b"half"),
    t(b"vatu"),
    t(b"pres"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
];
pub static DEVANAGARI: [Feat; 6] = [
    (t(b"pres"), 1),
    (t(b"abvs"), 1),
    (t(b"blws"), 1),
    (t(b"psts"), 1),
    (t(b"haln"), 1),
    (t(b"calt"), 1),
];
pub static DEVANAGARI_GPOS: [Feat; 4] = [
    (t(b"kern"), 1),
    (t(b"dist"), 1),
    (t(b"abvm"), 1),
    (t(b"blwm"), 1),
];
pub static MYANMAR: [Feat; 2] = [(t(b"liga"), 1), (t(b"clig"), 1)];
pub static REQ_BENGALI: [u32; 12] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"blwf"),
    t(b"half"),
    t(b"vatu"),
    t(b"pstf"),
    t(b"init"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
];
pub static REQ_GURMUKHI: [u32; 14] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"blwf"),
    t(b"half"),
    t(b"pstf"),
    t(b"vatu"),
    t(b"cjct"),
    t(b"pres"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
    t(b"calt"),
];
pub static REQ_ORIYA: [u32; 12] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"blwf"),
    t(b"pstf"),
    t(b"cjct"),
    t(b"pres"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
    t(b"calt"),
];
pub static REQ_TAMIL: [u32; 11] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"pref"),
    t(b"half"),
    t(b"pres"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
    t(b"calt"),
];
pub static REQ_TELUGU: [u32; 13] = [
    t(b"nukt"),
    t(b"akhn"),
    t(b"rphf"),
    t(b"pref"),
    t(b"half"),
    t(b"pstf"),
    t(b"cjct"),
    t(b"pres"),
    t(b"abvs"),
    t(b"blws"),
    t(b"psts"),
    t(b"haln"),
    t(b"calt"),
];
pub static KHMER: [Feat; 5] = [
    (t(b"pres"), 1),
    (t(b"blws"), 1),
    (t(b"abvs"), 1),
    (t(b"psts"), 1),
    (t(b"clig"), 1),
];
pub static REQ_KHMER: [u32; 9] = [
    t(b"pref"),
    t(b"blwf"),
    t(b"abvf"),
    t(b"pstf"),
    t(b"pres"),
    t(b"blws"),
    t(b"abvs"),
    t(b"psts"),
    t(b"clig"),
];
pub static KHMER_GPOS: [Feat; 4] = [
    (t(b"dist"), 1),
    (t(b"blwm"), 1),
    (t(b"abvm"), 1),
    (t(b"mkmk"), 1),
];
pub static ETHIOPIC: [Feat; 4] = [
    (t(b"ccmp"), 1),
    (t(b"locl"), 1),
    (t(b"calt"), 1),
    (t(b"liga"), 1),
];
pub static MONGOLIAN: [Feat; 4] = [
    (t(b"ccmp"), 1),
    (t(b"locl"), 1),
    (t(b"calt"), 1),
    (t(b"rlig"), 1),
];

/// `ContextualShapingProc`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ctx {
    None,
    Control,
    Arabic,
    Hebrew,
    Syriac,
    Thaana,
    PhagsPa,
    Thai,
    Lao,
    Mongolian,
    // Not ported yet (the API layer leaves these scripts to Wine):
    Sinhala,
    Devanagari,
    Bengali,
    Gurmukhi,
    Gujarati,
    Oriya,
    Tamil,
    Telugu,
    Kannada,
    Malayalam,
    Khmer,
}

/// `ShapeCharGlyphPropProc` (`Default` for NULL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prop {
    Default,
    Latin,
    Control,
    Arabic,
    Hebrew,
    Thai,
    None,
    Tibet,
    // Not ported yet:
    Sinhala,
    Devanagari,
    Bengali,
    Gurmukhi,
    Gujarati,
    Oriya,
    Tamil,
    Telugu,
    Kannada,
    Malayalam,
    Khmer,
}

impl Ctx {
    pub const fn ported(self) -> bool {
        matches!(
            self,
            Self::None
                | Self::Control
                | Self::Arabic
                | Self::Hebrew
                | Self::Syriac
                | Self::Thaana
                | Self::PhagsPa
                | Self::Thai
                | Self::Lao
                | Self::Mongolian
        )
    }
}
impl Prop {
    pub const fn ported(self) -> bool {
        matches!(
            self,
            Self::Default
                | Self::Latin
                | Self::Control
                | Self::Arabic
                | Self::Hebrew
                | Self::Thai
                | Self::None
                | Self::Tibet
        )
    }
}

/// One `ScriptShapeData` entry.
pub struct ShapeData {
    pub gsub: &'static [Feat],
    pub gpos: &'static [Feat],
    pub required: Option<&'static [u32]>,
    pub new_tag: u32,
    pub ctx: Ctx,
    pub prop: Prop,
}

const fn sd(
    gsub: &'static [Feat],
    gpos: &'static [Feat],
    required: Option<&'static [u32]>,
    new_tag: u32,
    ctx: Ctx,
    prop: Prop,
) -> ShapeData {
    ShapeData {
        gsub,
        gpos,
        required,
        new_tag,
        ctx,
        prop,
    }
}

const N: &[Feat] = &[];

/// `ShapingData[]`, in script order.
pub static SHAPING_DATA: [ShapeData; crate::script::SCRIPT_COUNT] = [
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(&STANDARD, N, None, 0, Ctx::Control, Prop::Control),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(
        &ARABIC,
        &ARABIC_GPOS,
        Some(&REQ_ARABIC),
        0,
        Ctx::Arabic,
        Prop::Arabic,
    ),
    sd(
        &ARABIC,
        &ARABIC_GPOS,
        Some(&REQ_ARABIC),
        0,
        Ctx::Arabic,
        Prop::Arabic,
    ),
    sd(&HEBREW, &HEBREW_GPOS, None, 0, Ctx::Hebrew, Prop::Hebrew),
    sd(
        &SYRIAC,
        &SYRIAC_GPOS,
        Some(&REQ_SYRIAC),
        0,
        Ctx::Syriac,
        Prop::None,
    ),
    sd(
        &ARABIC,
        &ARABIC_GPOS,
        Some(&REQ_ARABIC),
        0,
        Ctx::Arabic,
        Prop::Arabic,
    ),
    sd(N, N, None, 0, Ctx::Thaana, Prop::None),
    sd(&STANDARD, &LATIN_GPOS, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, &LATIN_GPOS, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, &LATIN_GPOS, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, &LATIN_GPOS, None, 0, Ctx::None, Prop::Default),
    sd(&SINHALA, N, None, 0, Ctx::Sinhala, Prop::Sinhala),
    sd(&TIBETAN, &TIBETAN_GPOS, None, 0, Ctx::None, Prop::Tibet),
    sd(&TIBETAN, &TIBETAN_GPOS, None, 0, Ctx::None, Prop::Tibet),
    sd(&PHAGS, N, None, 0, Ctx::PhagsPa, Prop::Thai),
    sd(&THAI, &THAI_GPOS, None, 0, Ctx::Thai, Prop::Thai),
    sd(&THAI, &THAI_GPOS, None, 0, Ctx::Thai, Prop::Default),
    sd(&THAI, &THAI_GPOS, Some(&REQ_LAO), 0, Ctx::Lao, Prop::Thai),
    sd(&THAI, &THAI_GPOS, Some(&REQ_LAO), 0, Ctx::Lao, Prop::Thai),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_DEVANAGARI),
        t(b"dev2"),
        Ctx::Devanagari,
        Prop::Devanagari,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_DEVANAGARI),
        t(b"dev2"),
        Ctx::Devanagari,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_BENGALI),
        t(b"bng2"),
        Ctx::Bengali,
        Prop::Bengali,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_BENGALI),
        t(b"bng2"),
        Ctx::Bengali,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_BENGALI),
        t(b"bng2"),
        Ctx::Bengali,
        Prop::Bengali,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_GURMUKHI),
        t(b"gur2"),
        Ctx::Gurmukhi,
        Prop::Gurmukhi,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_GURMUKHI),
        t(b"gur2"),
        Ctx::Gurmukhi,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_DEVANAGARI),
        t(b"gjr2"),
        Ctx::Gujarati,
        Prop::Gujarati,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_DEVANAGARI),
        t(b"gjr2"),
        Ctx::Gujarati,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_DEVANAGARI),
        t(b"gjr2"),
        Ctx::Gujarati,
        Prop::Gujarati,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_ORIYA),
        t(b"ory2"),
        Ctx::Oriya,
        Prop::Oriya,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_ORIYA),
        t(b"ory2"),
        Ctx::Oriya,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TAMIL),
        t(b"tam2"),
        Ctx::Tamil,
        Prop::Tamil,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TAMIL),
        t(b"tam2"),
        Ctx::Tamil,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"tel2"),
        Ctx::Telugu,
        Prop::Telugu,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"tel2"),
        Ctx::Telugu,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"knd2"),
        Ctx::Kannada,
        Prop::Kannada,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"knd2"),
        Ctx::Kannada,
        Prop::Default,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"mlm2"),
        Ctx::Malayalam,
        Prop::Malayalam,
    ),
    sd(
        &DEVANAGARI,
        &DEVANAGARI_GPOS,
        Some(&REQ_TELUGU),
        t(b"mlm2"),
        Ctx::Malayalam,
        Prop::Default,
    ),
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(&MYANMAR, N, None, 0, Ctx::None, Prop::Default),
    sd(&MYANMAR, N, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(&STANDARD, N, None, 0, Ctx::None, Prop::Default),
    sd(
        &KHMER,
        &KHMER_GPOS,
        Some(&REQ_KHMER),
        0,
        Ctx::Khmer,
        Prop::Khmer,
    ),
    sd(
        &KHMER,
        &KHMER_GPOS,
        Some(&REQ_KHMER),
        0,
        Ctx::Khmer,
        Prop::Khmer,
    ),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(&ETHIOPIC, N, None, 0, Ctx::None, Prop::Default),
    sd(&ETHIOPIC, N, None, 0, Ctx::None, Prop::Default),
    sd(&MONGOLIAN, N, None, 0, Ctx::Mongolian, Prop::Default),
    sd(&MONGOLIAN, N, None, 0, Ctx::Mongolian, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(N, N, None, 0, Ctx::None, Prop::Default),
    sd(&HEBREW, &HEBREW_GPOS, None, 0, Ctx::Hebrew, Prop::Default),
    sd(&LATIN, &LATIN_GPOS, None, 0, Ctx::None, Prop::Latin),
    sd(&THAI, &THAI_GPOS, None, 0, Ctx::Thai, Prop::Thai),
];

/// `ShapingData[e]` (entry 0 for out-of-range scripts).
#[inline]
pub fn get(e: u16) -> &'static ShapeData {
    SHAPING_DATA.get(usize::from(e)).unwrap_or(&SHAPING_DATA[0])
}
