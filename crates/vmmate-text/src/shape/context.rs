// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/shape.c
//   Copyright 2010 CodeWeavers, Aric Stewart
//! shape.c's contextual shaping procedures (`ContextualShape_*`) for the ported scripts.

use super::arabic_tables::{SHAPING_FORMS, SHAPING_TABLE};
use super::data::{self, Ctx};
use super::{FontCtx, apply_feature_to_glyph, mark_invalid_combinations, update_clusters};
use crate::ot::GSUB_E_NOGLYPH;
use crate::types::{SCRIPT_ANALYSIS, ms_tag};

// joining types
const JT_U: u8 = 0;
const JT_L: u8 = 1;
const JT_R: u8 = 2;
const JT_D: u8 = 3;
const JT_T: u8 = 6;

// joined forms (index into CONTEXTUAL_FEATURES)
const XN: usize = 0;
const XR: usize = 1;
const XL: usize = 2;
const XM: usize = 3;
const AFJ: usize = 4;
const AFN: usize = 5;
const AFX: usize = 6;

/// `contextual_features[]`, lined up with the joined forms.
const CONTEXTUAL_FEATURES: [u32; 7] = [
    ms_tag(b"isol"),
    ms_tag(b"fina"),
    ms_tag(b"init"),
    ms_tag(b"medi"),
    ms_tag(b"med2"),
    ms_tag(b"fin2"),
    ms_tag(b"fin3"),
];

/// Runs `ShapingData[eScript].contextProc`.
pub(super) fn run(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
) {
    match data::get(sa.eScript()).ctx {
        Ctx::Control => control(f, chars, glyphs),
        Ctx::Arabic => arabic(f, sa, chars, glyphs, count, log_clust),
        Ctx::Syriac => syriac(f, sa, chars, glyphs, count, log_clust),
        Ctx::PhagsPa => phags_pa(f, sa, chars, glyphs, count, log_clust),
        Ctx::Mongolian => mongolian(f, sa, chars, glyphs, count, log_clust),
        Ctx::Hebrew => marks_only(f, sa, chars, glyphs, count, log_clust, lex_hebrew),
        Ctx::Thaana => marks_only(f, sa, chars, glyphs, count, log_clust, lex_thaana),
        Ctx::Thai => marks_only(f, sa, chars, glyphs, count, log_clust, lex_thai),
        Ctx::Lao => marks_only(f, sa, chars, glyphs, count, log_clust, lex_lao),
        _ => {}
    }
}

fn set(glyphs: &mut [u16], i: i32, v: u16) {
    if let Some(g) = usize::try_from(i).ok().and_then(|i| glyphs.get_mut(i)) {
        *g = v;
    }
}

/// `ContextualShape_Control`
fn control(f: &FontCtx, chars: &[u16], glyphs: &mut [u16]) {
    for (i, &c) in chars.iter().enumerate() {
        let g = match c {
            0x0a | 0x0d => f.sfp.wgBlank,
            c if c < 0x1c => f.sfp.wgDefault,
            _ => f.sfp.wgBlank,
        };
        set(glyphs, i as i32, g);
    }
}

/// Hebrew, Thaana, Thai, Lao: only `mark_invalid_combinations`.
fn marks_only(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
    lex: fn(u16) -> u8,
) {
    if *count != chars.len() as i32 {
        return;
    }
    let dir = if sa.fLogicalOrder() == 0 && sa.fRTL() != 0 {
        -1
    } else {
        1
    };
    mark_invalid_combinations(f, chars, glyphs, count, dir, log_clust, lex);
}

/// `get_table_entry_16(wine_shaping_table, ch)`
fn joining_type(ch: u16) -> u8 {
    let t = &SHAPING_TABLE;
    let c = usize::from(ch);
    let a = usize::from(t[c >> 8]) + ((c >> 4) & 0xf);
    t[usize::from(t[a]) + (c & 0xf)] as u8
}

/// `neighbour_char`
fn neighbour_char(i: i32, delta: i32, chars: &[u16]) -> u16 {
    usize::try_from(i + delta)
        .ok()
        .and_then(|j| chars.get(j).copied())
        .unwrap_or(0)
}

/// `neighbour_joining_type` (transparent characters skipped)
fn neighbour_joining_type(mut i: i32, delta: i32, types: &[u8], sa: &SCRIPT_ANALYSIS) -> u8 {
    loop {
        if i + delta < 0 {
            return if sa.fLinkBefore() != 0 { JT_R } else { JT_U };
        }
        if i + delta >= types.len() as i32 {
            return if sa.fLinkAfter() != 0 { JT_L } else { JT_U };
        }
        i += delta;
        if types[i as usize] != JT_T {
            return types[i as usize];
        }
    }
}

fn right_join_causing(t: u8) -> bool {
    t == JT_L || t == JT_D
}
fn left_join_causing(t: u8) -> bool {
    t == JT_R || t == JT_D
}
fn word_break_causing(c: u16) -> bool {
    c == 0 || c == 0x20
}

/// The common R/L/D joining decision of Arabic and Syriac.
fn joined_form(i: i32, types: &[u8], sa: &SCRIPT_ANALYSIS, dir_r: i32, dir_l: i32) -> usize {
    let t = types[i as usize];
    let right = || right_join_causing(neighbour_joining_type(i, dir_r, types, sa));
    let left = || left_join_causing(neighbour_joining_type(i, dir_l, types, sa));
    if t == JT_R && right() {
        XR
    } else if t == JT_L && left() {
        XL
    } else if t == JT_D && left() && right() {
        XM
    } else if t == JT_D && right() {
        XR
    } else if t == JT_D && left() {
        XL
    } else {
        XN
    }
}

/// `ContextualShape_Arabic`
fn arabic(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
) {
    let n = chars.len() as i32;
    if *count != n {
        return;
    }
    let (dir_r, dir_l) = if sa.fLogicalOrder() != 0 && sa.fRTL() != 0 {
        (-1, 1)
    } else {
        (1, -1)
    };
    let types: Vec<u8> = chars.iter().map(|&c| joining_type(c)).collect();
    let shape: Vec<usize> = (0..n)
        .map(|i| joined_form(i, &types, sa, dir_r, dir_l))
        .collect();
    let (mut ci, mut gi) = if dir_l > 0 { (0, 0) } else { (n - 1, n - 1) };
    while ci < n && ci >= 0 {
        let mut shaped = false;
        if f.ot.has_gsub() {
            let mut offset = 0;
            let prev = *count;
            apply_feature_to_glyph(f, sa, glyphs, gi, dir_l, count, ms_tag(b"ccmp"));
            if prev != *count {
                offset = *count - prev;
                if dir_l < 0 {
                    gi -= offset * dir_l;
                }
            }
            let next = apply_feature_to_glyph(
                f,
                sa,
                glyphs,
                gi,
                dir_l,
                count,
                CONTEXTUAL_FEATURES[shape[ci as usize]],
            );
            if next > GSUB_E_NOGLYPH {
                update_clusters(gi, *count - prev, dir_l, log_clust);
                ci += dir_l;
                if offset == 0 {
                    gi = next;
                } else {
                    offset = *count - prev;
                    gi += dir_l * (offset + 1);
                }
                shaped = true;
            } else if next == GSUB_E_NOGLYPH {
                ci += dir_l;
                gi += dir_l;
                shaped = true;
            }
        }
        if !shaped {
            let c = chars[ci as usize];
            if shape[ci as usize] == XN && (0x600..=0x6ff).contains(&c) {
                let form = SHAPING_FORMS[usize::from(c - 0x600)][XN];
                if form != c
                    && let Some(g) = f.glyph_of(form, 0).filter(|&g| g != 0)
                {
                    set(glyphs, gi, g);
                }
            }
            ci += dir_l;
            gi += dir_l;
        }
    }
    mark_invalid_combinations(f, chars, glyphs, count, dir_l, log_clust, lex_arabic);
}

/// `ContextualShape_Syriac`
fn syriac(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
) {
    const ALAPH: u16 = 0x710;
    const DALATH: u16 = 0x715;
    const RISH: u16 = 0x72a;
    let n = chars.len() as i32;
    if *count != n {
        return;
    }
    let (dir_r, dir_l) = if sa.fLogicalOrder() == 0 && sa.fRTL() != 0 {
        (1, -1)
    } else {
        (-1, 1)
    };
    if !f.ot.has_gsub() {
        return;
    }
    let types: Vec<u8> = chars.iter().map(|&c| joining_type(c)).collect();
    let shape: Vec<usize> = (0..n)
        .map(|i| {
            if chars[i as usize] == ALAPH {
                let rchar = neighbour_char(i, dir_r, chars);
                let left_r = left_join_causing(neighbour_joining_type(i, dir_r, &types, sa));
                let wb_l = word_break_causing(neighbour_char(i, dir_l, chars));
                if left_r && wb_l {
                    AFJ
                } else if rchar != DALATH && rchar != RISH && !left_r && wb_l {
                    AFN
                } else if (rchar == DALATH || rchar == RISH) && wb_l {
                    AFX
                } else {
                    XN
                }
            } else {
                joined_form(i, &types, sa, dir_r, dir_l)
            }
        })
        .collect();
    let (mut ci, mut gi) = if dir_l > 0 { (0, 0) } else { (n - 1, n - 1) };
    while ci < n && ci >= 0 {
        let mut offset = 0;
        let prev = *count;
        apply_feature_to_glyph(f, sa, glyphs, gi, dir_l, count, ms_tag(b"ccmp"));
        if prev != *count {
            offset = *count - prev;
            if dir_l < 0 {
                gi -= offset * dir_l;
            }
        }
        let next = apply_feature_to_glyph(
            f,
            sa,
            glyphs,
            gi,
            dir_l,
            count,
            CONTEXTUAL_FEATURES[shape[ci as usize]],
        );
        if next > GSUB_E_NOGLYPH {
            update_clusters(next, *count - prev, dir_l, log_clust);
            ci += dir_l;
            if offset == 0 {
                gi = next;
            } else {
                offset = *count - prev;
                gi += dir_l * (offset + 1);
            }
        } else {
            ci += dir_l;
            gi += dir_l;
        }
    }
    mark_invalid_combinations(f, chars, glyphs, count, dir_l, log_clust, lex_syriac);
}

/// The shaping loop Phags-pa and Mongolian share: one contextual feature per character.
#[allow(clippy::too_many_arguments, reason = "the loop's state")]
fn simple_forms(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    shape: &[Option<usize>],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
    dir_l: i32,
) {
    let n = shape.len() as i32;
    let (mut ci, mut gi) = if dir_l > 0 { (0, 0) } else { (n - 1, n - 1) };
    while ci < n && ci >= 0 {
        if let Some(form) = shape[ci as usize] {
            let prev = *count;
            let next =
                apply_feature_to_glyph(f, sa, glyphs, gi, dir_l, count, CONTEXTUAL_FEATURES[form]);
            if next > GSUB_E_NOGLYPH {
                update_clusters(next, *count - prev, dir_l, log_clust);
                gi = next;
                ci += dir_l;
                continue;
            }
        }
        ci += dir_l;
        gi += dir_l;
    }
}

/// `ContextualShape_Phags_pa`
fn phags_pa(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
) {
    const CANDRABINDU: u16 = 0xa873;
    let joins = |c: u16| c != CANDRABINDU && (0xa840..=0xa87f).contains(&c);
    let n = chars.len() as i32;
    if *count != n {
        return;
    }
    let (dir_r, dir_l) = if sa.fLogicalOrder() == 0 && sa.fRTL() != 0 {
        (1, -1)
    } else {
        (-1, 1)
    };
    if !f.ot.has_gsub() {
        return;
    }
    let shape: Vec<Option<usize>> = (0..n)
        .map(|i| {
            if !(0xa840..=0xa87f).contains(&chars[i as usize]) {
                return None;
            }
            let jr = joins(neighbour_char(i, dir_r, chars));
            let jl = joins(neighbour_char(i, dir_l, chars));
            Some(match (jr, jl) {
                (true, true) => XM,
                (true, false) => XR,
                (false, true) => XL,
                (false, false) => XN,
            })
        })
        .collect();
    simple_forms(f, sa, &shape, glyphs, count, log_clust, dir_l);
}

/// `ContextualShape_Mongolian`
fn mongolian(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    log_clust: &mut [u16],
) {
    let wb = |c: u16| {
        matches!(
            c,
            0x0020
                | 0x200c
                | 0x202f
                | 0x180e
                | 0x1800
                | 0x1802
                | 0x1803
                | 0x1805
                | 0x1808
                | 0x1809
                | 0x1807
        )
    };
    let n = chars.len();
    if *count != n as i32 {
        return;
    }
    let dir_l = if sa.fLogicalOrder() == 0 && sa.fRTL() != 0 {
        -1
    } else {
        1
    };
    if !f.ot.has_gsub() {
        return;
    }
    let shape: Vec<Option<usize>> = (0..n)
        .map(|i| {
            let starts = i == 0 || wb(chars[i - 1]);
            let ends = i == n - 1 || wb(chars[i + 1]);
            Some(match (starts, ends) {
                (true, true) => XN,
                (true, false) => XL,
                (false, true) => XR,
                (false, false) => XM,
            })
        })
        .collect();
    simple_forms(f, sa, &shape, glyphs, count, log_clust, dir_l);
}

fn lex_arabic(c: u16) -> u8 {
    match c {
        0x064b | 0x064c | 0x064e | 0x064f | 0x0652 | 0x0657 | 0x0658 | 0x06e1 => 1,
        0x064d | 0x0650 | 0x0656 => 2,
        0x0651 => 3,
        0x0610..=0x0614
        | 0x0659
        | 0x06d6
        | 0x06dc
        | 0x06df
        | 0x06e0
        | 0x06e2
        | 0x06e4
        | 0x06e7
        | 0x06e8
        | 0x06eb
        | 0x06ec => 4,
        0x06e3 | 0x06ea | 0x06ed => 5,
        0x0670 => 6,
        0x0653 => 7,
        0x0654 | 0x0655 => 8,
        _ => 0,
    }
}

fn lex_hebrew(c: u16) -> u8 {
    match c {
        0x05b0..=0x05b6 | 0x05bb => 1,
        0x0599 | 0x05a1 | 0x05a9 | 0x05ae => 2,
        0x0597 | 0x05a8 | 0x05ac => 3,
        0x0592..=0x0595 | 0x05a7 | 0x05ab => 4,
        0x0598 | 0x059c | 0x059e | 0x059f => 5,
        0x059d | 0x05a0 => 6,
        0x059b | 0x05a5 => 7,
        0x0591 | 0x05a3 | 0x05a6 => 8,
        0x0596 | 0x05a4 | 0x05aa => 9,
        0x059a | 0x05ad => 10,
        0x05af => 11,
        0x05bc => 12,
        0x05c4 => 13,
        0x05b9 => 14,
        0x05bd => 15,
        0x05b7 => 16,
        0x05b8 => 17,
        0x05bf => 18,
        0x05c1 | 0x05c2 => 19,
        _ => 0,
    }
}

fn lex_syriac(c: u16) -> u8 {
    match c {
        0x730 | 0x733 | 0x736 | 0x73a | 0x73d => 1,
        0x731 | 0x734 | 0x737 | 0x73b | 0x73e => 2,
        0x740 | 0x749 | 0x74a => 3,
        0x732 | 0x735 | 0x73f => 4,
        0x738 | 0x739 | 0x73c => 5,
        0x741 | 0x30a => 6,
        0x742 | 0x325 => 7,
        0x747 | 0x303 => 8,
        0x748 | 0x32d | 0x32e | 0x330 | 0x331 => 9,
        0x308 => 10,
        0x304 => 11,
        0x307 => 12,
        0x323 => 13,
        0x743 => 14,
        0x744 => 15,
        0x745 => 16,
        0x746 => 17,
        _ => 0,
    }
}

fn lex_thaana(c: u16) -> u8 {
    u8::from((0x7a6..=0x7af).contains(&c))
}

fn lex_thai(c: u16) -> u8 {
    match c {
        0xe31 | 0xe34..=0xe37 => 1,
        0xe47 | 0xe4d => 2,
        0xe48..=0xe4b => 3,
        0xe4c | 0xe4e => 4,
        0xe38 | 0xe39 => 5,
        0xe3a => 6,
        0xe33 => 7,
        _ => 0,
    }
}

fn lex_lao(c: u16) -> u8 {
    match c {
        0xeb1 | 0xeb4..=0xeb7 | 0xebb | 0xecd => 1,
        0xec8..=0xecc => 2,
        0xebc => 3,
        0xeb8 | 0xeb9 => 4,
        0xeb3 => 5,
        _ => 0,
    }
}

#[cfg(test)]
#[allow(dead_code, reason = "test hook")]
pub(super) fn test_joining_type(c: u16) -> u8 {
    joining_type(c)
}
