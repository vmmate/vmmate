// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/usp10.c
//   Copyright 2005 Steven Edwards for CodeWeavers
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
//! ScriptItemize(OpenType), ScriptIsComplex, ScriptLayout and digit substitution, as Wine's
//! usp10.c does them (`get_char_script`, `_ItemizeInternal`, `ScriptIsComplex`, `ScriptLayout`,
//! `ScriptRecordDigitSubstitution`, `ScriptApplyDigitSubstitution`).
//!
//! The output is Wine's bit for bit; the work is not. Wine calls GetStringTypeW twice per
//! character and always runs the full BiDi algorithm when a SCRIPT_STATE and SCRIPT_CONTROL are
//! given; here the character types come in bulk ([`Nls`]) and a string without RTL, Arabic-number
//! or explicit-format characters at an even paragraph level skips BiDi entirely (its levels are
//! provably uniform, which is the case where Wine throws them away). Scratch space for strings up
//! to [`STACK_CHARS`] units lives on the stack.

use crate::bidi;
use crate::script::{
    SCRIPT_BENGALI, SCRIPT_BENGALI_CURRENCY, SCRIPT_BENGALI_NUMERIC, SCRIPT_BOPOMOFO,
    SCRIPT_CJK_HAN, SCRIPT_CONTROL as SCRIPT_CONTROL_SCRIPT, SCRIPT_CR, SCRIPT_DEVANAGARI,
    SCRIPT_DEVANAGARI_NUMERIC, SCRIPT_DIACRITICAL, SCRIPT_GUJARATI, SCRIPT_GUJARATI_CURRENCY,
    SCRIPT_GUJARATI_NUMERIC, SCRIPT_GURMUKHI, SCRIPT_GURMUKHI_NUMERIC, SCRIPT_HEBREW_CURRENCY,
    SCRIPT_IDEOGRAPH, SCRIPT_KANA, SCRIPT_KANNADA, SCRIPT_KANNADA_NUMERIC, SCRIPT_MALAYALAM,
    SCRIPT_MALAYALAM_NUMERIC, SCRIPT_MATHALPHA, SCRIPT_ORIYA, SCRIPT_ORIYA_NUMERIC,
    SCRIPT_PUNCTUATION, SCRIPT_PUNCTUATION2, SCRIPT_SURROGATES, SCRIPT_TAMIL, SCRIPT_TAMIL_NUMERIC,
    SCRIPT_TELUGU, SCRIPT_TELUGU_NUMERIC, SCRIPT_THAI_CURRENCY, SCRIPT_UNDEFINED,
    SCRIPT_VIETNAMESE_CURRENCY, SCRIPT_YI, info, range_of,
};
use crate::types::{
    E_INVALIDARG, E_OUTOFMEMORY, HRESULT, S_FALSE, S_OK, SCRIPT_ANALYSIS, SCRIPT_CONTROL,
    SCRIPT_DIGITSUBSTITUTE, SCRIPT_ITEM, SCRIPT_STATE,
};

/// What Wine's Uniscribe asks of the NLS layer. The face implements it over kernelbase
/// (GetStringTypeW in bulk etc.); tests mock it.
pub trait Nls {
    /// `GetStringTypeW(CT_CTYPE1, s, s.len(), out)`: one C1_* mask per UTF-16 unit.
    fn ctype1(&self, s: &[u16], out: &mut [u16]);
    /// `GetStringTypeW(CT_CTYPE2, s, s.len(), out)`: one C2_* value per UTF-16 unit.
    fn ctype2(&self, s: &[u16], out: &mut [u16]);
    /// `ConvertDefaultLocale(lcid)`.
    fn convert_default_locale(&self, lcid: u32) -> u32;
    /// `IsValidLocale(lcid, LCID_INSTALLED)`.
    fn is_valid_locale(&self, lcid: u32) -> bool;
    /// `GetLocaleInfoW(lcid, LOCALE_IDIGITSUBSTITUTION | LOCALE_RETURN_NUMBER, ...)`; None when
    /// the call fails.
    fn digit_substitution(&self, lcid: u32) -> Option<u32>;
    /// The scripts of U+0000..U+00FF as [`char_script`] gives them over this layer's character
    /// types ([`Latin1::new`]), when the implementation keeps them (the faces: once per process;
    /// GetStringTypeW is locale-independent). None: every character asks [`Nls::ctype1`] and
    /// [`Nls::ctype2`] (tests). Wine's `get_char_script` was 18 % of a 32-bit
    /// Delphi app's gdi32 time, our `char_script_at` 15 % of its translated text face.
    fn latin1(&self) -> Option<&Latin1> {
        None
    }
}

/// [`char_script`] for every unit below 0x100, computed once from an [`Nls`]'s answers.
pub struct Latin1 {
    script: [u16; 256],
}

impl Latin1 {
    /// One bulk CT_CTYPE1/CT_CTYPE2 query of U+0000..U+00FF, then each unit's script. None when
    /// the query failed (GetStringTypeW leaves its output alone: 0xFFFF, never a CT_CTYPE1 or
    /// CT_CTYPE2 value, is left in it): the caller keeps asking per string instead of caching
    /// scripts made from no character types.
    #[must_use]
    pub fn new(nls: &dyn Nls) -> Option<Self> {
        let s: [u16; 256] = core::array::from_fn(|i| i as u16);
        let (mut t1, mut t2) = ([0xFFFFu16; 256], [0xFFFFu16; 256]);
        nls.ctype1(&s, &mut t1);
        nls.ctype2(&s, &mut t2);
        if t1.contains(&0xFFFF) || t2.contains(&0xFFFF) {
            return None;
        }
        // a unit below 0x100 is never a surrogate: its script never looks at its neighbour
        let script = core::array::from_fn(|i| char_script(&s[i..=i], 0, &t1[i..=i], &t2[i..=i]).0);
        Some(Self { script })
    }
    #[inline]
    fn get(&self, c: u16) -> Option<u16> {
        self.script.get(usize::from(c)).copied()
    }
}

/// GetStringTypeW CT_CTYPE1 bits.
pub const C1_DIGIT: u16 = 0x0004;
pub const C1_PUNCT: u16 = 0x0010;
pub const C1_CNTRL: u16 = 0x0020;
/// GetStringTypeW CT_CTYPE2 value for Arabic numbers.
pub const C2_ARABICNUMBER: u16 = 6;

/// `ScriptIsComplex` flags.
pub const SIC_COMPLEX: u32 = 1;
pub const SIC_ASCIIDIGIT: u32 = 2;
pub const SIC_NEUTRAL: u32 = 4;

/// `SCRIPT_DIGITSUBSTITUTE_*`.
pub const SCRIPT_DIGITSUBSTITUTE_CONTEXT: u32 = 0;
pub const SCRIPT_DIGITSUBSTITUTE_NONE: u32 = 1;
pub const SCRIPT_DIGITSUBSTITUTE_NATIONAL: u32 = 2;
pub const SCRIPT_DIGITSUBSTITUTE_TRADITIONAL: u32 = 3;

/// `LOCALE_USER_DEFAULT`
pub const LOCALE_USER_DEFAULT: u32 = 0x0400;
const LANG_ARABIC: u32 = 0x01;
const LANG_ENGLISH: u32 = 0x09;
const LANG_FARSI: u32 = 0x29;

/// Strings up to this many UTF-16 units itemize without heap scratch on the fast path.
pub const STACK_CHARS: usize = 512;

const NUMERIC_SPACE: u16 = 0x0020;
const ZWSP: u16 = 0x200B;
const ZWNJ: u16 = 0x200C;
const ZWJ: u16 = 0x200D;

/// Character types fetched in windows of this many units.
const CT_WINDOW: usize = 64;

/// A sliding window of CT_CTYPE1/CT_CTYPE2 values over a string, fetched in bulk.
struct Ctypes<'a> {
    nls: &'a dyn Nls,
    latin1: Option<&'a Latin1>,
    s: &'a [u16],
    base: usize,
    len: usize,
    t1: [u16; CT_WINDOW],
    t2: [u16; CT_WINDOW],
}

impl<'a> Ctypes<'a> {
    fn new(nls: &'a dyn Nls, s: &'a [u16]) -> Self {
        Self {
            nls,
            latin1: nls.latin1(),
            s,
            base: 0,
            len: 0,
            t1: [0; CT_WINDOW],
            t2: [0; CT_WINDOW],
        }
    }
    #[inline]
    fn get(&mut self, i: usize) -> (u16, u16) {
        if i < self.base || i >= self.base + self.len {
            self.base = i;
            self.len = CT_WINDOW.min(self.s.len() - i);
            let w = &self.s[i..i + self.len];
            self.nls.ctype1(w, &mut self.t1[..self.len]);
            self.nls.ctype2(w, &mut self.t2[..self.len]);
        }
        (self.t1[i - self.base], self.t2[i - self.base])
    }
}

/// Wine's early outs in `get_char_script` (no character types needed): Some(script).
#[inline]
fn char_script_fixed(c: u16) -> Option<u16> {
    match c {
        0x0c | 0x20 | 0x202f => Some(SCRIPT_CR),
        // wcschr(L"#$&',;<>?@\\^_`{|}~\x00a0", c): the terminating NUL matches too
        0x00 | 0x23 | 0x24 | 0x26 | 0x27 | 0x2c | 0x3b | 0x3c | 0x3e | 0x3f | 0x40 | 0x5c
        | 0x5e | 0x5f | 0x60 | 0x7b | 0x7c | 0x7d | 0x7e | 0xa0 => Some(SCRIPT_PUNCTUATION2),
        0x2212 | 0x2044 => Some(SCRIPT_PUNCTUATION),
        0x09f2 | 0x09f3 => Some(SCRIPT_BENGALI_CURRENCY),
        0x0af1 => Some(SCRIPT_GUJARATI_CURRENCY),
        0x0e3f => Some(SCRIPT_THAI_CURRENCY),
        0x20aa | 0xfb29 => Some(SCRIPT_HEBREW_CURRENCY),
        0x20ab => Some(SCRIPT_VIETNAMESE_CURRENCY),
        _ => None,
    }
}

#[inline]
fn is_high_surrogate(c: u16) -> bool {
    (0xd800..0xdc00).contains(&c)
}

#[inline]
fn is_low_surrogate(c: u16) -> bool {
    (0xdc00..0xe000).contains(&c)
}

/// `get_char_script` given the character types of `s[i]` (`t1`: CT_CTYPE1, `t2`: CT_CTYPE2).
#[inline]
fn char_script_typed(s: &[u16], i: usize, t1: u16, t2: u16) -> (u16, usize) {
    if t1 == 0 {
        return (SCRIPT_UNDEFINED, 1);
    }
    if t1 & C1_CNTRL != 0 {
        return (SCRIPT_CONTROL_SCRIPT, 1);
    }
    let (ch, consumed) = if i + 1 < s.len() && is_high_surrogate(s[i]) && is_low_surrogate(s[i + 1])
    {
        (
            0x10000 + ((u32::from(s[i]) - 0xd800) << 10) + (u32::from(s[i + 1]) - 0xdc00),
            2,
        )
    } else {
        (u32::from(s[i]), 1)
    };
    let Some((script, numeric, punct)) = range_of(ch) else {
        return (
            if consumed == 2 {
                SCRIPT_SURROGATES
            } else {
                SCRIPT_UNDEFINED
            },
            consumed,
        );
    };
    if numeric != 0 && (t1 & C1_DIGIT != 0 || t2 == C2_ARABICNUMBER) {
        return (numeric, consumed);
    }
    if punct != 0 && t1 & C1_PUNCT != 0 {
        return (punct, consumed);
    }
    (script, consumed)
}

/// Wine's `get_char_script(s, i, s.len(), &consumed)` with the character types of the whole
/// string precomputed (`ct1`/`ct2`: GetStringTypeW CT_CTYPE1/CT_CTYPE2 of `s`): (script units
/// consumed: 2 for a surrogate pair).
#[must_use]
pub fn char_script(s: &[u16], i: usize, ct1: &[u16], ct2: &[u16]) -> (u16, usize) {
    if let Some(sc) = char_script_fixed(s[i]) {
        return (sc, 1);
    }
    char_script_typed(s, i, ct1[i], ct2[i])
}

#[inline]
fn char_script_at(ct: &mut Ctypes<'_>, s: &[u16], i: usize) -> (u16, usize) {
    if let Some(sc) = ct.latin1.and_then(|l| l.get(s[i])) {
        return (sc, 1);
    }
    if let Some(sc) = char_script_fixed(s[i]) {
        return (sc, 1);
    }
    let (t1, t2) = ct.get(i);
    char_script_typed(s, i, t1, t2)
}

#[inline]
fn is_indic(script: u16) -> bool {
    (SCRIPT_DEVANAGARI..=SCRIPT_MALAYALAM_NUMERIC).contains(&script)
}

fn base_indic(script: u16) -> u16 {
    match script {
        SCRIPT_DEVANAGARI | SCRIPT_DEVANAGARI_NUMERIC => SCRIPT_DEVANAGARI,
        SCRIPT_BENGALI | SCRIPT_BENGALI_NUMERIC | SCRIPT_BENGALI_CURRENCY => SCRIPT_BENGALI,
        SCRIPT_GURMUKHI | SCRIPT_GURMUKHI_NUMERIC => SCRIPT_GURMUKHI,
        SCRIPT_GUJARATI | SCRIPT_GUJARATI_NUMERIC | SCRIPT_GUJARATI_CURRENCY => SCRIPT_GUJARATI,
        SCRIPT_ORIYA | SCRIPT_ORIYA_NUMERIC => SCRIPT_ORIYA,
        SCRIPT_TAMIL | SCRIPT_TAMIL_NUMERIC => SCRIPT_TAMIL,
        SCRIPT_TELUGU | SCRIPT_TELUGU_NUMERIC => SCRIPT_TELUGU,
        SCRIPT_KANNADA | SCRIPT_KANNADA_NUMERIC => SCRIPT_KANNADA,
        SCRIPT_MALAYALAM | SCRIPT_MALAYALAM_NUMERIC => SCRIPT_MALAYALAM,
        _ => SCRIPT_UNDEFINED,
    }
}

#[inline]
fn script_is_numeric(script: u16) -> bool {
    info(script).props.fNumeric()
}

#[inline]
fn is_complex_script(script: u16) -> bool {
    info(script).props.fComplex()
}

#[inline]
fn odd(x: u16) -> bool {
    x & 1 != 0
}

#[inline]
fn is_joiner(c: u16) -> bool {
    c == ZWJ || c == ZWNJ || c == ZWSP
}

/// `wcschr(L"#$%+,-./:\x2212\x2044\x00a0", c)` (NUL matches).
#[inline]
fn is_number_punct(c: u16) -> bool {
    matches!(
        c,
        0x00 | 0x23
            | 0x24
            | 0x25
            | 0x2b
            | 0x2c
            | 0x2d
            | 0x2e
            | 0x2f
            | 0x3a
            | 0x2212
            | 0x2044
            | 0xa0
    )
}

/// `wcschr(L"#$%+-/\x2212\x2044", c)` (NUL matches).
#[inline]
fn is_number_math(c: u16) -> bool {
    matches!(
        c,
        0x00 | 0x23 | 0x24 | 0x25 | 0x2b | 0x2d | 0x2f | 0x2212 | 0x2044
    )
}

/// The first loop of `_ItemizeInternal` (scripts, danda, diacritics) and the joiner pass.
/// Returns (`forceLevels`, whether any unit has an RTL/AN/explicit bidi class, whether any unit
/// is a danda or of the diacritical script: the passes that look past their own character).
fn compute_scripts(
    nls: &dyn Nls,
    s: &[u16],
    scripts: &mut [u16],
    with_tags: bool,
) -> (bool, bool, bool) {
    let n = s.len();
    let mut ct = Ctypes::new(nls, s);
    let mut last_indic = SCRIPT_UNDEFINED;
    let mut force_levels = false;
    let mut rtl = false;
    let mut nonlocal = false;
    let mut consumed = 0usize;
    for i in 0..n {
        let c = s[i];
        if consumed == 0 {
            let (sc, k) = char_script_at(&mut ct, s, i);
            scripts[i] = sc;
            consumed = k - 1;
        } else {
            scripts[i] = scripts[i - 1];
            consumed -= 1;
        }
        // Devanagari danda (U+0964) and double danda (U+0965) are used for all Indic scripts
        if c == 0x964 || c == 0x965 {
            nonlocal = true;
        }
        if (c == 0x964 || c == 0x965) && last_indic != SCRIPT_UNDEFINED {
            scripts[i] = last_indic;
        } else if is_indic(scripts[i]) {
            last_indic = base_indic(scripts[i]);
        }

        if (0x200B..=0x200F).contains(&c)
            || (0x202A..=0x202E).contains(&c)
            || (0x2066..=0x2069).contains(&c)
        {
            force_levels = true;
        }
        if c >= 0x0590 && bidi::is_rtl_or_explicit(c) {
            rtl = true;
        }

        // Diacritical marks merge with other scripts
        if scripts[i] == SCRIPT_DIACRITICAL {
            nonlocal = true;
        }
        if scripts[i] == SCRIPT_DIACRITICAL && i > 0 {
            if with_tags {
                scripts[i] = scripts[i - 1];
            } else {
                let mut asian = false;
                let first_script = scripts[i - 1];
                let mut j = i as isize - 1;
                while j >= 0
                    && scripts[j as usize] == first_script
                    && s[j as usize] != NUMERIC_SPACE
                {
                    let ju = j as usize;
                    let original = scripts[ju];
                    if matches!(
                        original,
                        SCRIPT_IDEOGRAPH
                            | SCRIPT_KANA
                            | SCRIPT_YI
                            | SCRIPT_CJK_HAN
                            | SCRIPT_BOPOMOFO
                    ) {
                        asian = true;
                        break;
                    }
                    if original != SCRIPT_MATHALPHA && is_complex_script(scripts[ju]) {
                        break;
                    }
                    scripts[ju] = scripts[i];
                    if original == SCRIPT_PUNCTUATION2 {
                        break;
                    }
                    j -= 1;
                }
                if j >= 0 && (is_complex_script(scripts[j as usize]) || asian) {
                    scripts[i] = scripts[j as usize];
                }
            }
        }
    }

    // Joiners get merged preferentially right
    for i in 1..n {
        if is_joiner(s[i]) {
            if i + 1 == n {
                scripts[i] = scripts[i - 1];
            } else if let Some(j) = (i + 1..n).find(|&j| !is_joiner(s[j]) && s[j] != NUMERIC_SPACE)
            {
                scripts[i] = scripts[j];
            }
        }
    }
    (force_levels, rtl, nonlocal)
}

/// The BiDi side of `_ItemizeInternal` when the levels are kept.
struct Levels {
    levels: Vec<u16>,
    layout: Vec<u16>,
    overrides: Vec<u16>,
    strength: Vec<u16>,
}

/// Levels, layout levels and overrides as `_ItemizeInternal` computes them; None when Wine
/// drops them (uniform even levels, even paragraph level, nothing forcing BiDi). Also returns
/// (baselevel, baselayout).
fn compute_levels(
    s: &[u16],
    scripts: &mut [u16],
    control: &SCRIPT_CONTROL,
    state: &SCRIPT_STATE,
    mut force_levels: bool,
) -> (Option<Levels>, u16, u16) {
    let n = s.len();
    let mut levels = vec![0u16; n];
    let mut overrides = vec![0u16; n];
    let mut layout = vec![0u16; n];
    if state.fOverrideDirection() != 0 {
        if !force_levels {
            let mut st = *state;
            st.set_fOverrideDirection(0);
            bidi::determine_levels(s, &st, control, &mut layout, &mut overrides);
            if odd(layout[0]) || layout.iter().any(|&l| l != layout[0]) {
                force_levels = true;
            }
        }
        bidi::determine_levels(s, state, control, &mut levels, &mut overrides);
    } else {
        bidi::determine_levels(s, state, control, &mut levels, &mut overrides);
        layout.copy_from_slice(&levels);
    }
    let baselevel = levels[0];
    let baselayout = layout[0];
    if levels.iter().all(|&l| l == baselevel)
        && !odd(baselevel)
        && !odd(state.uBidiLevel())
        && !force_levels
    {
        return (None, baselevel, baselayout);
    }

    let mut strength = vec![0u16; n];
    bidi::get_strengths(s, control, &mut strength);

    // We currently mis-level leading Diacriticals (Wine's loop condition tests scripts[0], so
    // it covers the whole string)
    if scripts[0] == SCRIPT_DIACRITICAL {
        for i in 0..n {
            if odd(levels[i]) {
                levels[i] += 1;
            }
            strength[i] = bidi::BIDI_STRONG;
        }
    }

    // Math punctuation bordered on both sides by numbers can be merged into the number
    let mut i = 0usize;
    while i < n {
        if i > 0 && i < n - 1 && script_is_numeric(scripts[i - 1]) && is_number_punct(s[i]) {
            if script_is_numeric(scripts[i + 1]) {
                scripts[i] = scripts[i + 1];
                levels[i] = levels[i - 1];
                strength[i] = strength[i - 1];
                i += 1;
            } else if is_number_math(s[i]) {
                let mut j = i + 1;
                while j < n {
                    if script_is_numeric(scripts[j]) {
                        while i < j {
                            scripts[i] = scripts[j];
                            levels[i] = levels[i - 1];
                            strength[i] = strength[i - 1];
                            i += 1;
                        }
                    } else if s[i] != s[j] {
                        break;
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }

    let base = state.uBidiLevel();
    for i in 0..n {
        // Numerics at level 0 get bumped to level 2
        if overrides[i] == 0
            && (levels[i] == 0 || (odd(base) && levels[i] == base + 1))
            && script_is_numeric(scripts[i])
        {
            levels[i] = 2;
        }
        // Joiners get merged preferentially right
        if i > 0 && is_joiner(s[i]) {
            if i + 1 == n && levels[i - 1] == levels[i] {
                strength[i] = strength[i - 1];
            } else {
                let mut j = i + 1;
                while j < n && levels[i] == levels[j] {
                    if !is_joiner(s[j]) && s[j] != NUMERIC_SPACE {
                        strength[i] = strength[j];
                        break;
                    }
                    j += 1;
                }
            }
        }
    }

    if control.fMergeNeutralItems() != 0 {
        for i in 0..n {
            if strength[i] == bidi::BIDI_NEUTRAL || strength[i] == bidi::BIDI_WEAK {
                for j in (1..=i).rev() {
                    if levels[i] != levels[j] {
                        break;
                    }
                    if strength[j] == bidi::BIDI_STRONG
                        || (strength[i] == bidi::BIDI_NEUTRAL && strength[j] == bidi::BIDI_WEAK)
                    {
                        scripts[i] = scripts[j];
                        strength[i] = strength[j];
                        break;
                    }
                }
            }
            // Try going the other way
            if strength[i] == bidi::BIDI_NEUTRAL || strength[i] == bidi::BIDI_WEAK {
                for j in i..n {
                    if levels[i] != levels[j] {
                        break;
                    }
                    if strength[j] == bidi::BIDI_STRONG
                        || (strength[i] == bidi::BIDI_NEUTRAL && strength[j] == bidi::BIDI_WEAK)
                    {
                        scripts[i] = scripts[j];
                        strength[i] = strength[j];
                        break;
                    }
                }
            }
        }
    }
    (
        Some(Levels {
            levels,
            layout,
            overrides,
            strength,
        }),
        baselevel,
        baselayout,
    )
}

/// `_ItemizeInternal` (ScriptItemize with `tags` None, ScriptItemizeOpenType otherwise).
///
/// `items` is the caller's buffer: Wine writes up to `max_items` entries (the items and the
/// terminator), so it must hold that many; writes past `items.len()` fail with E_OUTOFMEMORY
/// like running out of `max_items`. `tags` gets one tag per item (not the terminator). On
/// E_OUTOFMEMORY the items written so far stay written and `n_items` is left alone, as in Wine.
/// Wine's NULL-pointer checks (string, items) are the caller's.
#[allow(clippy::too_many_arguments, reason = "the Win32 signature")]
pub fn itemize(
    nls: &dyn Nls,
    chars: &[u16],
    max_items: i32,
    control: Option<&SCRIPT_CONTROL>,
    state: Option<&SCRIPT_STATE>,
    items: &mut [SCRIPT_ITEM],
    tags: Option<&mut [u32]>,
    n_items: &mut i32,
) -> HRESULT {
    let mut plain = false;
    itemize_ex(
        nls, chars, max_items, control, state, items, tags, n_items, &mut plain,
    )
}

/// [`itemize`] that also reports whether the text is *plain*: itemized on
/// Wine's LTR fast path (SCRIPT_STATE and SCRIPT_CONTROL given, even paragraph level, no
/// RTL/AN/explicit class, no forcing format character, so no joiner) with no danda and no
/// diacritical-script unit. A plain text's items are a function of the per-unit scripts and
/// the spaces only, which [`itemize_edit`] relies on.
#[allow(clippy::too_many_arguments, reason = "the Win32 signature")]
pub fn itemize_ex(
    nls: &dyn Nls,
    chars: &[u16],
    max_items: i32,
    control: Option<&SCRIPT_CONTROL>,
    state: Option<&SCRIPT_STATE>,
    items: &mut [SCRIPT_ITEM],
    tags: Option<&mut [u32]>,
    n_items: &mut i32,
    plain: &mut bool,
) -> HRESULT {
    *plain = false;
    let n = chars.len();
    if n == 0 || max_items < 2 || items.is_empty() {
        return E_INVALIDARG;
    }
    let mut stack = [0u16; STACK_CHARS];
    let mut heap = Vec::new();
    let scripts: &mut [u16] = if n <= STACK_CHARS {
        &mut stack[..n]
    } else {
        heap.resize(n, 0);
        &mut heap
    };
    let with_tags = tags.is_some();
    let (force_levels, rtl, nonlocal) = compute_scripts(nls, chars, scripts, with_tags);
    let mut fast = false;

    let (lv, baselevel, baselayout) = match (state, control) {
        (Some(st), Some(ct)) => {
            if !force_levels && !rtl && !odd(st.uBidiLevel()) {
                // Fast path: no class that can raise a level, even paragraph level: every level
                // equals the paragraph level and Wine would drop them.
                fast = true;
                (None, st.uBidiLevel(), st.uBidiLevel())
            } else {
                compute_levels(chars, scripts, ct, st, force_levels)
            }
        }
        _ => (None, 0, 0),
    };
    let ubidi = state.map_or(0, SCRIPT_STATE::uBidiLevel);
    let hr = build_items(
        chars,
        scripts,
        lv.as_ref(),
        baselevel,
        baselayout,
        ubidi,
        max_items,
        items,
        tags,
        n_items,
    );
    *plain = hr == S_OK && fast && !nonlocal && !with_tags;
    hr
}

#[allow(clippy::too_many_arguments, reason = "internal")]
fn build_items(
    s: &[u16],
    scripts: &[u16],
    lv: Option<&Levels>,
    baselevel: u16,
    baselayout: u16,
    state_level: u16,
    max_items: i32,
    items: &mut [SCRIPT_ITEM],
    mut tags: Option<&mut [u32]>,
    n_items: &mut i32,
) -> HRESULT {
    let n = s.len();
    let max = (max_items as usize).min(items.len());
    let mut put_tag = |index: usize, script: u16| {
        if let Some(t) = tags.as_deref_mut()
            && let Some(slot) = t.get_mut(index)
        {
            *slot = info(script).tag;
        }
    };

    let mut cnt = 0usize;
    while (lv.is_none() || lv.is_some_and(|l| cnt + 1 < n && l.levels[cnt + 1] == l.levels[0]))
        && cnt < n
        && s[cnt] == NUMERIC_SPACE
    {
        cnt += 1;
    }
    let mut new_script: i32 = -1;
    if cnt == n {
        // all spaces
        cnt = 0;
        new_script = i32::from(scripts[cnt]);
    }

    let mut index = 0usize;
    items[0].iCharPos = 0;
    items[0].a = info(scripts[cnt]).a;
    put_tag(0, scripts[cnt]);

    let mut str_: u16 = match lv {
        Some(l) if l.strength[cnt] == bidi::BIDI_STRONG => l.strength[cnt],
        Some(l) => l.strength[0],
        None => 0,
    };
    let mut layout_rtl: u16;

    let set_dirs = |a: &mut SCRIPT_ANALYSIS, rtl: u16, layout_rtl: u16| {
        a.set_fRTL(rtl);
        if script_is_numeric(a.eScript()) {
            a.set_fLayoutRTL(layout_rtl);
        } else {
            a.set_fLayoutRTL(a.fRTL());
        }
    };

    if let Some(l) = lv {
        layout_rtl = if l.strength[0] == bidi::BIDI_STRONG {
            u16::from(odd(l.layout[0]))
        } else {
            u16::from(state_level != 0 || odd(l.layout[0]))
        };
        items[0]
            .a
            .s
            .set_fOverrideDirection(u16::from(l.overrides[0] != 0));
        set_dirs(&mut items[0].a, u16::from(odd(l.levels[0])), layout_rtl);
        items[0].a.s.set_uBidiLevel(l.levels[0]);
    } else {
        layout_rtl = 0;
        if items[0].a.s.uBidiLevel() == 0 {
            if items[0].a.s.uBidiLevel() != baselevel {
                items[0].a.s.set_fOverrideDirection(1);
            }
            layout_rtl = u16::from(odd(baselayout));
            items[0].a.s.set_uBidiLevel(baselevel);
            set_dirs(
                &mut items[0].a,
                u16::from(odd(baselevel)),
                u16::from(odd(baselayout)),
            );
        }
    }

    for cnt in 1..n {
        if s[cnt] != NUMERIC_SPACE {
            new_script = i32::from(scripts[cnt]);
        } else if let Some(l) = lv {
            let mut j = 1;
            while cnt + j < n - 1
                && s[cnt + j] == NUMERIC_SPACE
                && l.levels[cnt] == l.levels[cnt + j]
            {
                j += 1;
            }
            new_script = if cnt + j < n && l.levels[cnt] == l.levels[cnt + j] {
                i32::from(scripts[cnt + j])
            } else {
                i32::from(scripts[cnt])
            };
        }

        let cur_script = i32::from(items[index].a.eScript());
        let mut new_run = false;
        if let Some(l) = lv {
            // merge space strengths
            if l.strength[cnt] == bidi::BIDI_STRONG
                && str_ != bidi::BIDI_STRONG
                && new_script == cur_script
            {
                str_ = bidi::BIDI_STRONG;
            }
            if l.strength[cnt] == bidi::BIDI_NEUTRAL
                && str_ == bidi::BIDI_STRONG
                && s[cnt] != NUMERIC_SPACE
                && new_script == cur_script
            {
                str_ = bidi::BIDI_NEUTRAL;
            }
        }

        if lv.is_some_and(|l| l.levels[cnt] != items[index].a.s.uBidiLevel()) {
            // changes in level
            new_run = true;
        } else if lv.is_some_and(|l| s[cnt] != NUMERIC_SPACE && str_ != l.strength[cnt]) {
            // changes in strength
            new_run = true;
        } else if (s[cnt] != NUMERIC_SPACE && new_script != -1 && new_script != cur_script)
            || new_script == i32::from(SCRIPT_CONTROL_SCRIPT)
        {
            // changes in script
            new_run = true;
        }

        if let Some(l) = lv
            && !new_run
            && str_ == bidi::BIDI_STRONG
        {
            layout_rtl = u16::from(odd(l.layout[cnt]));
            if script_is_numeric(items[index].a.eScript()) {
                items[index].a.set_fLayoutRTL(layout_rtl);
            }
        }

        if new_run {
            index += 1;
            if index + 1 > max {
                return E_OUTOFMEMORY;
            }
            if let Some(l) = lv {
                str_ = l.strength[cnt];
            }
            let ns = new_script as u16;
            items[index].iCharPos = cnt as i32;
            items[index].a = info(ns).a;
            put_tag(index, ns);
            if let Some(l) = lv {
                items[index]
                    .a
                    .s
                    .set_fOverrideDirection(u16::from(l.overrides[cnt] != 0));
                layout_rtl = if l.layout[cnt] == 0 {
                    0
                } else {
                    u16::from(layout_rtl != 0 || odd(l.layout[cnt]))
                };
                set_dirs(
                    &mut items[index].a,
                    u16::from(odd(l.levels[cnt])),
                    layout_rtl,
                );
                items[index].a.s.set_uBidiLevel(l.levels[cnt]);
            } else if items[index].a.s.uBidiLevel() == 0 {
                if items[index].a.s.uBidiLevel() != baselevel {
                    items[index].a.s.set_fOverrideDirection(1);
                }
                items[index].a.s.set_uBidiLevel(baselevel);
                set_dirs(&mut items[index].a, u16::from(odd(baselevel)), layout_rtl);
            }
        }
    }

    // the n+1 item, so callers that read it see a sane value
    index += 1;
    if index + 1 > max {
        return E_OUTOFMEMORY;
    }
    items[index].a = SCRIPT_ANALYSIS::default();
    *n_items = index as i32;
    items[index].iCharPos = n.max(1) as i32;
    S_OK
}

/// One item's SCRIPT_ANALYSIS as `build_items` makes it on the LTR fast path (no levels kept,
/// even paragraph level `baselevel`).
#[inline]
fn fast_item(script: u16, baselevel: u16) -> SCRIPT_ANALYSIS {
    let mut a = info(script).a;
    if a.s.uBidiLevel() == 0 {
        if baselevel != 0 {
            a.s.set_fOverrideDirection(1);
        }
        a.s.set_uBidiLevel(baselevel);
        a.set_fRTL(u16::from(odd(baselevel)));
        // set_dirs with layout_rtl 0 (odd(baselayout) of an even level)
        if script_is_numeric(a.eScript()) {
            a.set_fLayoutRTL(0);
        } else {
            a.set_fLayoutRTL(a.fRTL());
        }
    }
    a
}

/// `scripts[j]` as `compute_scripts` leaves it for a plain text: the unit's own script, or for
/// the low half of a surrogate pair the pair's.
#[inline]
fn plain_script_at(ct: &mut Ctypes<'_>, s: &[u16], j: usize) -> u16 {
    if j > 0 && is_low_surrogate(s[j]) && is_high_surrogate(s[j - 1]) {
        return char_script_at(ct, s, j - 1).0;
    }
    char_script_at(ct, s, j).0
}

/// Whether unit `c` keeps a text off the plain path whatever its script (forcing format
/// characters and joiners, dandas, RTL/AN/explicit bidi classes).
#[inline]
fn breaks_plain(c: u16) -> bool {
    (0x200B..=0x200F).contains(&c)
        || (0x202A..=0x202E).contains(&c)
        || (0x2066..=0x2069).contains(&c)
        || c == 0x964
        || c == 0x965
        || (c >= 0x0590 && bidi::is_rtl_or_explicit(c))
}

/// Incremental ScriptItemize of an edited plain line (docs/designs/
/// text-cache.md Block 3): the items of `new` from `old_items` (the items of a plain text of
/// `old_len` units itemized with the same SCRIPT_STATE and SCRIPT_CONTROL, terminator included),
/// when the two texts share their first `p` and last `s` units. Returns the items of `new` with
/// the terminator, exactly as [`itemize`] would make them, or None when that is not provable
/// (`new` not plain, no non-space unit in the shared prefix, odd paragraph level).
///
/// On the plain path every unit's script is its own (or its surrogate pair's), and an item
/// starts where `build_items`' scan sees a non-space unit of another script than the current
/// item's, or anything after a control character. The scan state is (last non-space script,
/// current item script); after a non-space unit both equal that unit's script, so the scan of
/// `new` from the edit re-synchronises with the old one at the first non-space unit of the
/// shared suffix and every later item is an old one shifted by the length change.
#[must_use]
pub fn itemize_edit(
    nls: &dyn Nls,
    old_len: usize,
    old_items: &[SCRIPT_ITEM],
    new: &[u16],
    p: usize,
    s: usize,
    state: &SCRIPT_STATE,
) -> Option<Vec<SCRIPT_ITEM>> {
    let n = new.len();
    let on = old_len;
    if p + s > n.min(on) || old_items.len() < 2 || odd(state.uBidiLevel()) {
        return None;
    }
    let no = old_items.len() - 1;
    if old_items[0].iCharPos != 0 || old_items[no].iCharPos as usize != on.max(1) {
        return None;
    }
    // a surrogate pair cut by the window's edges is re-scanned whole
    let (mut p, mut s) = (p, s);
    if p > 0 && is_high_surrogate(new[p - 1]) {
        p -= 1;
    }
    if s > 0 && is_low_surrogate(new[n - s]) {
        s -= 1;
    }
    // the leading-space rule and item 0 look at the first non-space unit: it must be shared
    if !new[..p].iter().any(|&c| c != NUMERIC_SPACE) {
        return None;
    }
    let zone_end = n - s;
    let mut ct = Ctypes::new(nls, new);
    for i in p..zone_end {
        if breaks_plain(new[i]) || plain_script_at(&mut ct, new, i) == SCRIPT_DIACRITICAL {
            return None;
        }
    }
    // items that start before the edit are the old ones
    let k = old_items[..no].partition_point(|it| (it.iCharPos.max(0) as usize) < p);
    let mut out: Vec<SCRIPT_ITEM> = Vec::with_capacity(no + 4);
    out.extend_from_slice(&old_items[..k]);
    let mut cur = i32::from(out.last()?.a.eScript());
    // build_items' new_script: set by the loop (positions >= 1) at every non-space unit
    let mut ns: i32 = (1..p)
        .rev()
        .find(|&j| new[j] != NUMERIC_SPACE)
        .map_or(-1, |j| i32::from(plain_script_at(&mut ct, new, j)));
    let baselevel = state.uBidiLevel();
    let control = i32::from(SCRIPT_CONTROL_SCRIPT);
    let mut sync = None;
    for cnt in p..n {
        let space = new[cnt] == NUMERIC_SPACE;
        if !space {
            ns = i32::from(plain_script_at(&mut ct, new, cnt));
        }
        if (!space && ns != -1 && ns != cur) || ns == control {
            out.push(SCRIPT_ITEM {
                iCharPos: cnt as i32,
                a: fast_item(ns as u16, baselevel),
            });
            cur = ns;
        }
        if !space && cnt >= zone_end {
            sync = Some(cnt);
            break;
        }
    }
    if let Some(q) = sync {
        let qo = q + on - n;
        let j = old_items[..no].partition_point(|it| (it.iCharPos.max(0) as usize) <= qo);
        // the old item holding qo has the script the scan has now
        if j == 0 || i32::from(old_items[j - 1].a.eScript()) != cur {
            return None;
        }
        let delta = n as i64 - on as i64;
        out.extend(old_items[j..no].iter().map(|it| SCRIPT_ITEM {
            iCharPos: (i64::from(it.iCharPos) + delta) as i32,
            a: it.a,
        }));
    }
    out.push(SCRIPT_ITEM {
        iCharPos: n.max(1) as i32,
        a: SCRIPT_ANALYSIS::default(),
    });
    Some(out)
}

/// `ScriptIsComplex(chars, len, flag)` (Wine's NULL check is the caller's).
pub fn is_complex(nls: &dyn Nls, chars: &[u16], flag: u32) -> HRESULT {
    let mut ct = Ctypes::new(nls, chars);
    let mut i = 0usize;
    while i < chars.len() {
        if flag & SIC_ASCIIDIGIT != 0 && (0x30..=0x39).contains(&chars[i]) {
            return S_OK;
        }
        let (script, consumed) = char_script_at(&mut ct, chars, i);
        let complex = is_complex_script(script);
        if (complex && flag & SIC_COMPLEX != 0) || (!complex && flag & SIC_NEUTRAL != 0) {
            return S_OK;
        }
        i += consumed;
    }
    S_FALSE
}

/// `ScriptLayout(levels.len(), levels, vistolog, logtovis)`: the output slices must hold
/// `levels.len()` entries. E_INVALIDARG when both outputs are absent.
pub fn layout(
    levels: &[u8],
    vis_to_log: Option<&mut [i32]>,
    log_to_vis: Option<&mut [i32]>,
) -> HRESULT {
    if vis_to_log.is_none() && log_to_vis.is_none() {
        return E_INVALIDARG;
    }
    let runs = levels.len();
    if let Some(v) = vis_to_log {
        let v = &mut v[..runs];
        for (k, x) in v.iter_mut().enumerate() {
            *x = k as i32;
        }
        let mut ich = 0usize;
        while ich < runs {
            ich += bidi::reorder_v2l_level(0, &mut v[ich..], &levels[ich..], false) as usize;
        }
    }
    if let Some(v) = log_to_vis {
        let v = &mut v[..runs];
        for (k, x) in v.iter_mut().enumerate() {
            *x = k as i32;
        }
        let mut ich = 0usize;
        while ich < runs {
            ich += bidi::reorder_l2v_level(0, &mut v[ich..], &levels[ich..], false) as usize;
        }
    }
    S_OK
}

/// `ScriptRecordDigitSubstitution(lcid, sds)` (Wine's E_POINTER for a NULL `sds` is the
/// caller's). As in Wine, the language fields are written before the locale query can fail, and
/// only the low 8 bits of the `DigitSubstitute` word change.
pub fn record_digit_substitution(
    nls: &dyn Nls,
    lcid: u32,
    sds: &mut SCRIPT_DIGITSUBSTITUTE,
) -> HRESULT {
    let locale = nls.convert_default_locale(lcid);
    if !nls.is_valid_locale(locale) {
        return E_INVALIDARG;
    }
    let plgid = locale & 0x3ff;
    let national = if plgid == LANG_ARABIC || plgid == LANG_FARSI {
        plgid
    } else {
        LANG_ENGLISH
    };
    sds.langs = national | (plgid << 16);
    let Some(sub) = nls.digit_substitution(locale) else {
        return E_INVALIDARG;
    };
    let v = match sub {
        0 => {
            if plgid == LANG_ARABIC || plgid == LANG_FARSI {
                SCRIPT_DIGITSUBSTITUTE_CONTEXT
            } else {
                SCRIPT_DIGITSUBSTITUTE_NONE
            }
        }
        1 => SCRIPT_DIGITSUBSTITUTE_NONE,
        2 => SCRIPT_DIGITSUBSTITUTE_NATIONAL,
        _ => SCRIPT_DIGITSUBSTITUTE_TRADITIONAL,
    };
    sds.DigitSubstitute = (sds.DigitSubstitute & !0xff) | v;
    sds.dwReserved = 0;
    S_OK
}

/// `ScriptApplyDigitSubstitution(sds, sc, ss)`: `sds` None records the user default locale's
/// settings first (Wine's E_POINTER for NULL `sc`/`ss` is the caller's).
pub fn apply_digit_substitution(
    nls: &dyn Nls,
    sds: Option<&SCRIPT_DIGITSUBSTITUTE>,
    sc: &mut SCRIPT_CONTROL,
    ss: &mut SCRIPT_STATE,
) -> HRESULT {
    let mut local = SCRIPT_DIGITSUBSTITUTE::default();
    let sds = match sds {
        Some(s) => s,
        None => {
            if record_digit_substitution(nls, LOCALE_USER_DEFAULT, &mut local) != S_OK {
                return E_INVALIDARG;
            }
            &local
        }
    };
    sc.set_uDefaultLanguage(LANG_ENGLISH);
    sc.set_fContextDigits(0);
    ss.set_fDigitSubstitute(0);
    match sds.DigitSubstitute & 0xff {
        SCRIPT_DIGITSUBSTITUTE_CONTEXT
        | SCRIPT_DIGITSUBSTITUTE_NATIONAL
        | SCRIPT_DIGITSUBSTITUTE_NONE
        | SCRIPT_DIGITSUBSTITUTE_TRADITIONAL => S_OK,
        _ => E_INVALIDARG,
    }
}

#[cfg(test)]
pub(crate) mod tests;
