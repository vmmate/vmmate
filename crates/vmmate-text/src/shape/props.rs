// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/shape.c
//   Copyright 2010 CodeWeavers, Aric Stewart
//! shape.c's glyph property procedures (`ShapeCharGlyphProp_*`) for the ported scripts.

use super::data::{self, Prop};
use super::*;

/// The characters of glyph `i`'s cluster: (count, first, second) as Wine's `char_index[]`.
fn cluster_chars(log_clust: &[u16], i: usize) -> (usize, usize, usize) {
    let mut k = find_glyph_in_log_clust(log_clust, i as u16);
    let (mut n, mut c0, mut c1) = (0, 0, 0);
    if k >= 0 {
        while (k as usize) < log_clust.len() && usize::from(log_clust[k as usize]) == i {
            match n {
                0 => c0 = k as usize,
                1 => c1 = k as usize,
                _ => {}
            }
            n += 1;
            k += 1;
        }
    }
    (n, c0, c1)
}

fn set_alone(char_props: &mut [SCRIPT_CHARPROP], i: usize) {
    if let Some(p) = char_props.get_mut(i) {
        p.set_fCanGlyphAlone(1);
    }
}

/// Runs `ShapingData[eScript].charGlyphPropProc` (Default when NULL).
pub(super) fn run(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &[u16],
    log_clust: &mut [u16],
    cp: &mut [SCRIPT_CHARPROP],
    gp: &mut [SCRIPT_GLYPHPROP],
) {
    let n = glyphs.len().min(gp.len());
    let gp = &mut gp[..n];
    let glyphs = &glyphs[..n];
    match data::get(sa.eScript()).prop {
        Prop::Default => default(f, chars, glyphs, log_clust, cp, gp),
        Prop::Latin => {
            default(f, chars, glyphs, log_clust, cp, gp);
            for p in gp.iter_mut() {
                if p.sva.fZeroWidth() != 0 {
                    p.sva.set_uJustification(SCRIPT_JUSTIFY_NONE);
                }
            }
        }
        Prop::Control => {
            for (p, &g) in gp.iter_mut().zip(glyphs) {
                p.sva.set_fClusterStart(1);
                p.sva.set_fDiacritic(0);
                p.sva.set_uJustification(SCRIPT_JUSTIFY_BLANK);
                p.sva.set_fZeroWidth(u16::from(g != f.sfp.wgDefault));
            }
        }
        Prop::Arabic => arabic(f, sa, chars, glyphs, log_clust, cp, gp),
        Prop::Hebrew => {
            for (i, p) in gp.iter_mut().enumerate() {
                let (cnt, c0, _) = cluster_chars(log_clust, i);
                if cnt == 0 {
                    p.sva.set_uJustification(SCRIPT_JUSTIFY_NONE);
                } else {
                    p.sva.set_uJustification(SCRIPT_JUSTIFY_CHARACTER);
                    if cnt == 1 && chars[c0] == 0x20 {
                        set_alone(cp, c0);
                    }
                }
            }
            finish(f, glyphs, log_clust, gp);
        }
        Prop::Thai => thai(f, sa, chars, glyphs, log_clust, cp, gp),
        Prop::None | Prop::Tibet => {
            let space = if data::get(sa.eScript()).prop == Prop::None {
                SCRIPT_JUSTIFY_CHARACTER
            } else {
                SCRIPT_JUSTIFY_BLANK
            };
            for (i, p) in gp.iter_mut().enumerate() {
                let (cnt, c0, _) = cluster_chars(log_clust, i);
                if cnt == 0 {
                    continue;
                }
                if cnt == 1 && chars[c0] == 0x20 {
                    p.sva.set_uJustification(space);
                    set_alone(cp, c0);
                } else {
                    p.sva.set_uJustification(SCRIPT_JUSTIFY_NONE);
                }
            }
            finish(f, glyphs, log_clust, gp);
            if data::get(sa.eScript()).prop == Prop::Tibet {
                for p in gp.iter_mut() {
                    if p.sva.fClusterStart() == 0 {
                        p.sva.set_fDiacritic(0);
                        p.sva.set_fZeroWidth(0);
                    }
                }
            }
        }
        _ => {}
    }
}

/// GDEF classes, then clusters from glyph properties (the tail of most procedures).
fn finish(f: &FontCtx, glyphs: &[u16], log_clust: &mut [u16], gp: &mut [SCRIPT_GLYPHPROP]) {
    f.ot.gdef_update_glyph_props(glyphs, log_clust, gp);
    update_clusters_from_glyph_prop(glyphs.len(), log_clust, gp);
}

/// `ShapeCharGlyphProp_Default`
fn default(
    f: &FontCtx,
    chars: &[u16],
    glyphs: &[u16],
    log_clust: &mut [u16],
    cp: &mut [SCRIPT_CHARPROP],
    gp: &mut [SCRIPT_GLYPHPROP],
) {
    for (i, p) in gp.iter_mut().enumerate() {
        let (cnt, c0, _) = cluster_chars(log_clust, i);
        if cnt == 0 {
            continue;
        }
        if cnt == 1 && chars[c0] == 0x20 {
            p.sva.set_uJustification(SCRIPT_JUSTIFY_BLANK);
            set_alone(cp, c0);
        } else {
            p.sva.set_uJustification(SCRIPT_JUSTIFY_CHARACTER);
        }
    }
    finish(f, glyphs, log_clust, gp);
}

/// `ShapeCharGlyphProp_Arabic`
fn arabic(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &[u16],
    log_clust: &mut [u16],
    cp: &mut [SCRIPT_CHARPROP],
    gp: &mut [SCRIPT_GLYPHPROP],
) {
    let n = gp.len() as i32;
    let (init, fina, dir_r, dir_l) = if sa.fLogicalOrder() != 0 && sa.fRTL() != 0 {
        (0, n - 1, -1, 1)
    } else {
        (n - 1, 0, 1, -1)
    };
    let mut spaces = vec![false; gp.len()];
    for (k, &c) in chars.iter().enumerate() {
        if c == 0x20
            && let Some(s) = spaces.get_mut(usize::from(log_clust[k]))
        {
            *s = true;
        }
    }
    let space_at = |j: i32| j > 0 && j < n && spaces[j as usize];
    for i in 0..n {
        let (cnt, c0, c1) = cluster_chars(log_clust, i as usize);
        let is_init = i == init || space_at(i + dir_r);
        let is_final = i == fina || space_at(i + dir_l);
        if cnt == 0 {
            continue;
        }
        let j = if cnt == 1 {
            match chars[c0] {
                0x20 => {
                    set_alone(cp, c0);
                    SCRIPT_JUSTIFY_ARABIC_BLANK
                }
                0x640 => SCRIPT_JUSTIFY_ARABIC_KASHIDA,
                0x633 if !is_init && !is_final => SCRIPT_JUSTIFY_ARABIC_SEEN_M,
                0x633 if is_init => SCRIPT_JUSTIFY_ARABIC_SEEN,
                0x633 => SCRIPT_JUSTIFY_NONE,
                c if !is_init => match c {
                    0x628 => SCRIPT_JUSTIFY_ARABIC_BA,
                    0x631 => SCRIPT_JUSTIFY_ARABIC_RA,
                    0x647 => SCRIPT_JUSTIFY_ARABIC_HA,
                    0x627 | 0x625 | 0x623 | 0x622 => SCRIPT_JUSTIFY_ARABIC_ALEF,
                    _ => SCRIPT_JUSTIFY_NONE,
                },
                _ if !is_init && !is_final => SCRIPT_JUSTIFY_ARABIC_NORMAL,
                _ => SCRIPT_JUSTIFY_NONE,
            }
        } else if cnt == 2 {
            let (a, b) = (chars[c0], chars[c1]);
            if (a == 0x628 && b == 0x631) || (a == 0x631 && b == 0x628) {
                SCRIPT_JUSTIFY_ARABIC_BARA
            } else if !is_init {
                SCRIPT_JUSTIFY_ARABIC_NORMAL
            } else {
                SCRIPT_JUSTIFY_NONE
            }
        } else if !is_init && !is_final {
            SCRIPT_JUSTIFY_ARABIC_NORMAL
        } else {
            SCRIPT_JUSTIFY_NONE
        };
        gp[i as usize].sva.set_uJustification(j);
    }
    finish(f, glyphs, log_clust, gp);
}

/// `ShapeCharGlyphProp_Thai`
fn thai(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &[u16],
    log_clust: &mut [u16],
    cp: &mut [SCRIPT_CHARPROP],
    gp: &mut [SCRIPT_GLYPHPROP],
) {
    let n = gp.len() as i32;
    let (fina, dir_l) = if sa.fLogicalOrder() == 0 && sa.fRTL() != 0 {
        (0, -1)
    } else {
        (n - 1, 1)
    };
    f.ot.gdef_update_glyph_props(glyphs, log_clust, gp);
    for i in 0..n {
        let (cnt, c0, _) = cluster_chars(log_clust, i as usize);
        let p = &mut gp[i as usize];
        p.sva.set_uJustification(if i == fina {
            SCRIPT_JUSTIFY_NONE
        } else {
            SCRIPT_JUSTIFY_CHARACTER
        });
        if cnt == 0 {
            continue;
        }
        if cnt == 1 && chars[c0] == 0x20 {
            set_alone(cp, c0);
        }
        if cnt == 1 && chars[c0] == 0x0e33 {
            p.sva.set_fClusterStart(0);
        }
    }
    update_clusters_from_glyph_prop(glyphs.len(), log_clust, gp);
    for i in 0..n {
        if gp[i as usize].sva.fClusterStart() == 0
            && let Some(p) = usize::try_from(i - dir_l).ok().and_then(|j| gp.get_mut(j))
        {
            p.sva.set_uJustification(SCRIPT_JUSTIFY_NONE);
        }
    }
}
