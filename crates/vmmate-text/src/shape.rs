// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/shape.c
//   Copyright 2010 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10.c
//   Copyright 2005 Steven Edwards for CodeWeavers
//   Copyright 2006 Hans Leidekker
//   Copyright 2010 CodeWeavers, Aric Stewart
//! Wine's shape.c: per-script OpenType feature application, contextual shaping, glyph
//! properties and the font tag enumeration Uniscribe's OpenType API exposes.
//!
//! Every public function is the Wine function of the same role with its in/out conventions
//! (caller-sized buffers, glyph counts as `i32`, log clusters as `u16`). Feature selection
//! (`get_opentype_script`'s new/old tag order, the user script/language, the `latn`/`dflt`
//! fallback) is Wine's; the lists it searches are built once per [`OtFace`].
//!
//! Indic (Devanagari ... Malayalam), Sinhala and Khmer reordering are not ported yet:
//! [`script_supported`] is false for them and the API layer leaves those scripts to Wine.

mod arabic_tables;
mod context;
mod data;
mod props;

use crate::font::Dc;
use crate::ot::{
    FEATURE_ALL_TABLES, FEATURE_GPOS_TABLE, FEATURE_GSUB_TABLE, GSUB_E_NOFEATURE, GSUB_E_NOGLYPH,
    GposMetrics, GposRun, LoadedFeature, OtFace, ops_spent,
};
use crate::script;
use crate::types::{
    E_INVALIDARG, GDI_ERROR, GOFFSET, HRESULT, LOGFONTW, OPENTYPE_FEATURE_RECORD, OutlineMetrics,
    S_OK, SCRIPT_ANALYSIS, SCRIPT_CHARPROP, SCRIPT_FONTPROPERTIES, SCRIPT_GLYPHPROP, TEXTMETRICW,
    USP_E_SCRIPT_NOT_IN_FONT, ms_tag,
};

pub use data::{Ctx, Prop};

pub const SCRIPT_JUSTIFY_NONE: u16 = 0;
pub const SCRIPT_JUSTIFY_ARABIC_BLANK: u16 = 1;
pub const SCRIPT_JUSTIFY_CHARACTER: u16 = 2;
pub const SCRIPT_JUSTIFY_BLANK: u16 = 4;
pub const SCRIPT_JUSTIFY_ARABIC_NORMAL: u16 = 7;
pub const SCRIPT_JUSTIFY_ARABIC_KASHIDA: u16 = 8;
pub const SCRIPT_JUSTIFY_ARABIC_ALEF: u16 = 9;
pub const SCRIPT_JUSTIFY_ARABIC_HA: u16 = 10;
pub const SCRIPT_JUSTIFY_ARABIC_RA: u16 = 11;
pub const SCRIPT_JUSTIFY_ARABIC_BA: u16 = 12;
pub const SCRIPT_JUSTIFY_ARABIC_BARA: u16 = 13;
pub const SCRIPT_JUSTIFY_ARABIC_SEEN: u16 = 14;
pub const SCRIPT_JUSTIFY_ARABIC_SEEN_M: u16 = 15;

const TAG_DFLT: u32 = ms_tag(b"dflt");
const TAG_LATN: u32 = ms_tag(b"latn");

/// What the shaping layer reads of Wine's ScriptCache and HDC.
#[derive(Clone, Copy)]
pub struct FontCtx<'a> {
    /// For the GetGlyphIndices calls shape.c makes and the charset fallback.
    pub dc: Option<&'a dyn Dc>,
    pub ot: &'a OtFace,
    /// `psc->otm` (None for bitmap fonts).
    pub otm: Option<&'a OutlineMetrics>,
    pub lf: &'a LOGFONTW,
    pub tm: &'a TEXTMETRICW,
    pub sfp: &'a SCRIPT_FONTPROPERTIES,
    /// `psc->userScript` / `psc->userLang`.
    pub user_script: u32,
    pub user_lang: u32,
}

impl FontCtx<'_> {
    /// `NtGdiGetGlyphIndicesW(hdc, &c, 1, &glyph, flags)` (None on GDI_ERROR / no DC).
    fn glyph_of(&self, c: u16, flags: u32) -> Option<u16> {
        let dc = self.dc?;
        let mut g = [0u16];
        dc.glyph_indices(&[c], &mut g, flags).then_some(g[0])
    }
}

/// True when every shape.c path for script `e` is ported (contextual shaping and glyph
/// properties); the API layer sends other scripts to Wine.
#[must_use]
pub fn script_supported(e: u16) -> bool {
    usize::from(e) < script::SCRIPT_COUNT && {
        let d = data::get(e);
        d.ctx.ported() && d.prop.ported()
    }
}

/// `USP10_FindGlyphInLogClust`: the first character of the cluster holding glyph `target`, by
/// Wine's bsearch over the (ascending or descending) log clusters; -1 when not found.
#[must_use]
pub fn find_glyph_in_log_clust(log_clust: &[u16], target: u16) -> i32 {
    let Some(&last) = log_clust.last() else {
        return -1;
    };
    let ascending = log_clust[0] < last;
    let (mut min, mut max) = (0isize, log_clust.len() as isize - 1);
    let mut found = None;
    while min <= max {
        let cur = min + (max - min) / 2;
        let v = log_clust[cur as usize];
        let mut rc = target.cmp(&v) as i32;
        if !ascending {
            rc = -rc;
        }
        if rc == 0 {
            found = Some(cur);
            break;
        }
        if rc < 0 {
            max = cur - 1;
        } else {
            min = cur + 1;
        }
    }
    let Some(mut k) = found else { return -1 };
    while k > 0 && log_clust[k as usize - 1] == target {
        k -= 1;
    }
    k as i32
}

/// `get_opentype_script`
fn opentype_script(f: &FontCtx, sa: &SCRIPT_ANALYSIS, try_new: bool) -> u32 {
    let e = sa.eScript();
    let new_tag = data::get(e).new_tag;
    let tag = script::info(e).tag;
    if f.user_script != 0 {
        if try_new && new_tag != 0 && f.user_script == tag {
            return new_tag;
        }
        return f.user_script;
    }
    if try_new && new_tag != 0 {
        return new_tag;
    }
    if tag != 0 {
        return tag;
    }
    let charset = f.dc.map_or(1, |dc| dc.text_charset_info().0);
    match charset {
        136 | 134 => ms_tag(b"hani"),
        161 => ms_tag(b"grek"),
        129 => ms_tag(b"hang"),
        204 => ms_tag(b"cyrl"),
        128 => ms_tag(b"kana"),
        178 => ms_tag(b"arab"),
        177 => ms_tag(b"hebr"),
        222 => ms_tag(b"thai"),
        _ => TAG_LATN,
    }
}

/// `load_OT_feature`
fn load_feature<'a>(
    f: &FontCtx<'a>,
    sa: &SCRIPT_ANALYSIS,
    table_type: u8,
    feat: u32,
) -> Option<&'a LoadedFeature> {
    let ot = f.ot;
    if !ot.has_gsub() && !ot.has_gpos() {
        return None;
    }
    let language = if f.user_lang != 0 {
        f.user_lang
    } else {
        TAG_DFLT
    };
    let mut script = opentype_script(f, sa, true);
    let mut feature = ot.find_feature(script, language, feat, table_type);
    if feature.is_none() {
        script = opentype_script(f, sa, false);
        feature = ot.find_feature(script, language, feat, table_type);
    }
    if feature.is_none() {
        if script == 0 {
            script = TAG_LATN;
        }
        feature = ot.find_feature(script, TAG_DFLT, feat, table_type);
    }
    feature
}

/// Matching re-application passes (not counting those that shrank the run) after which a
/// feature still changing the run is Wine's
/// endless recursion (a step bound) even without a repeated state found: real fonts settle in
/// one match and one confirming pass, chains of substitutions at one glyph stay far shorter, and
/// Wine's recursion is past any sane depth there.
const REAPPLY_CAP: u32 = 64;

/// Brent's cycle detection over the whole run (glyphs and count) after each matching pass of
/// [`apply_feature_all_lookups`]: constant memory (one saved state), any period. Started after
/// pass 1 matched, so the common match + confirming pass never hashes the run.
struct CycleCheck {
    saved: Vec<u16>,
    saved_hash: u64,
    power: u32,
    lam: u32,
}

impl CycleCheck {
    fn hash(run: &[u16]) -> u64 {
        // FNV-1a over the glyphs and the count; an equal hash is confirmed by comparing runs
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ run.len() as u64;
        for &g in run {
            h = (h ^ u64::from(g)).wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    fn new(run: &[u16]) -> Self {
        Self {
            saved: run.to_vec(),
            saved_hash: Self::hash(run),
            power: 1,
            lam: 0,
        }
    }

    /// The run after one more matching pass: true when it equals an earlier one (Wine would
    /// recurse on the same state for ever).
    fn repeats(&mut self, run: &[u16]) -> bool {
        let h = Self::hash(run);
        if h == self.saved_hash && run == &self.saved[..] {
            return true;
        }
        self.lam += 1;
        if self.lam == self.power {
            self.saved.clear();
            self.saved.extend_from_slice(run);
            self.saved_hash = h;
            self.power = self.power.saturating_mul(2);
            self.lam = 0;
        }
        false
    }
}

/// `GSUB_apply_feature_all_lookups`. Wine recurses while a lookup matches; this loops. A run of
/// matches that comes back to an earlier state of the whole run, or that goes on past
/// [`REAPPLY_CAP`] passes, never ends in Wine (stack overflow): a step bound, served bounded and
/// never declined. The operation budget running out before either is a long finite run: noted
/// as such (the call is retried with a grown budget, then declined to Wine).
fn apply_feature_all_lookups(
    ot: &OtFace,
    feature: &LoadedFeature,
    glyphs: &mut [u16],
    index: i32,
    write_dir: i32,
    count: &mut i32,
) -> i32 {
    let run = |g: &[u16], c: i32| -> std::ops::Range<usize> {
        0..usize::try_from(c).unwrap_or(0).min(g.len())
    };
    let mut cycle: Option<CycleCheck> = None;
    let mut out = GSUB_E_NOGLYPH;
    // matching passes that did not shrink the run: only those count toward the cap (a run that
    // keeps shrinking, a ligature eating one more component per pass, always ends)
    let mut flat = 0u32;
    for k in 0u32.. {
        if flat == REAPPLY_CAP {
            // still matching: Wine recurses for ever
            crate::ot::note_exhausted(crate::ot::EXHAUSTED_STEPS);
            break;
        }
        if ops_spent() {
            break;
        }
        let before = *count;
        let mut r = GSUB_E_NOGLYPH;
        for l in ot.feature_lookups(feature) {
            r = ot.apply_gsub_lookup(u32::from(l), glyphs, index, write_dir, count);
            if r != GSUB_E_NOGLYPH {
                break;
            }
        }
        // a lookup cut short by the budget reads as "no glyph": not the end of Wine's recursion
        if ops_spent() || r == GSUB_E_NOGLYPH {
            break;
        }
        out = r;
        if *count >= before {
            flat += 1;
        }
        if k >= 1 {
            let now = &glyphs[run(glyphs, *count)];
            // hashing the run is charged like a scan of it
            crate::ot::take_ops(now.len() / crate::ot::SCANS_PER_OP);
            match &mut cycle {
                None => cycle = Some(CycleCheck::new(now)),
                Some(c) => {
                    if c.repeats(now) {
                        crate::ot::note_exhausted(crate::ot::EXHAUSTED_STEPS);
                        break;
                    }
                }
            }
        }
    }
    out
}

/// `apply_GSUB_feature_to_glyph`
fn apply_feature_to_glyph(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    glyphs: &mut [u16],
    index: i32,
    write_dir: i32,
    count: &mut i32,
    feat: u32,
) -> i32 {
    match load_feature(f, sa, FEATURE_GSUB_TABLE, feat) {
        None => GSUB_E_NOFEATURE,
        Some(feature) => apply_feature_all_lookups(f.ot, feature, glyphs, index, write_dir, count),
    }
}

/// `UpdateClustersFromGlyphProp`
fn update_clusters_from_glyph_prop(
    n_glyphs: usize,
    log_clust: &mut [u16],
    props: &[SCRIPT_GLYPHPROP],
) {
    let start = |g: u16| {
        props
            .get(usize::from(g))
            .is_some_and(|p| p.sva.fClusterStart() != 0)
    };
    for i in 0..n_glyphs {
        if props.get(i).is_none_or(|p| p.sva.fClusterStart() != 0) {
            continue;
        }
        for j in 0..log_clust.len() {
            if usize::from(log_clust[j]) == i {
                let mut k = j as isize;
                while k >= 0 && !start(log_clust[k as usize]) {
                    k -= 1;
                }
                if k >= 0 && start(log_clust[k as usize]) {
                    log_clust[j] = log_clust[k as usize];
                }
            }
        }
    }
}

/// `UpdateClusters`
pub(crate) fn update_clusters(
    next_index: i32,
    change_count: i32,
    write_dir: i32,
    log_clust: &mut [u16],
) {
    if change_count == 0 || log_clust.is_empty() {
        return;
    }
    let chars = log_clust.len() as i32;
    let cluster_dir = if log_clust[0] < log_clust[chars as usize - 1] {
        1
    } else {
        -1
    };
    let mut target_glyph = next_index - write_dir;
    if change_count > 0 {
        target_glyph = if write_dir > 0 {
            next_index - change_count
        } else {
            next_index + (change_count + 1)
        };
    }
    let target_index = find_glyph_in_log_clust(log_clust, target_glyph as u16);
    if target_index == -1 {
        return;
    }
    let tg = target_glyph as u16;
    let is_target = |v: u16| i32::from(v) == target_glyph;
    let mut i = target_index;
    if change_count < 0 {
        let mut replacing: i32 = -1;
        let mut changed = 0;
        while i < chars && i >= 0 {
            let v = log_clust[i as usize];
            if !is_target(v) {
                if i32::from(v) == replacing {
                    log_clust[i as usize] = tg;
                } else {
                    changed -= 1;
                    if changed >= change_count {
                        replacing = i32::from(v);
                        log_clust[i as usize] = tg;
                    } else {
                        break;
                    }
                }
            }
            i += cluster_dir;
        }
        i = target_index;
        while i < chars && i >= 0 {
            if !is_target(log_clust[i as usize]) {
                log_clust[i as usize] = log_clust[i as usize].wrapping_add(change_count as u16);
            }
            i += cluster_dir;
        }
    } else {
        while i < chars && i >= 0 {
            log_clust[i as usize] = log_clust[i as usize].wrapping_add(change_count as u16);
            i += cluster_dir;
        }
    }
}

/// `apply_GSUB_feature`: one feature over the whole run.
#[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
fn apply_gsub_feature(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    glyphs: &mut [u16],
    write_dir: i32,
    count: &mut i32,
    log_clust: &mut [u16],
    feat: u32,
) -> i32 {
    if !f.ot.has_gsub() {
        return GSUB_E_NOFEATURE;
    }
    let Some(feature) = load_feature(f, sa, FEATURE_GSUB_TABLE, feat) else {
        return GSUB_E_NOFEATURE;
    };
    let budget = 64 * (glyphs.len() as u64 + 16);
    // steps a pass that never revisits a position can take: one per slot of the buffer, one per
    // deletion (at most one per slot); more means the lookup keeps moving the pass back
    let forward = 2 * glyphs.len() as u64 + 16;
    for l in f.ot.feature_lookups(feature) {
        let mut i = if write_dir > 0 { 0 } else { *count - 1 };
        let mut steps = 0u64;
        if ops_spent() {
            break;
        }
        while i < *count && i >= 0 && steps < budget {
            if ops_spent() {
                if steps > forward {
                    // the budget ran out in a pass Wine would not end (classified like `budget`)
                    crate::ot::note_exhausted(crate::ot::EXHAUSTED_STEPS);
                }
                break;
            }
            steps += 1;
            let prev = *count;
            let next =
                f.ot.apply_gsub_lookup(u32::from(l), glyphs, i, write_dir, count);
            if *count != prev {
                update_clusters(next, *count - prev, write_dir, log_clust);
                i = next;
            } else {
                i += write_dir;
            }
        }
        if steps >= budget && i < *count && i >= 0 {
            // Wine would go on (a lookup that keeps changing the run at one place)
            crate::ot::note_exhausted(crate::ot::EXHAUSTED_STEPS);
        }
    }
    *count
}

/// `GPOS_apply_feature`
fn gpos_apply_feature(
    f: &FontCtx,
    run: &GposRun,
    advance: &mut [i32],
    feature: &LoadedFeature,
    goffset: &mut [GOFFSET],
) {
    let a = run.analysis;
    let dir: i64 = if a.fLogicalOrder() != 0 && a.fRTL() != 0 {
        -1
    } else {
        1
    };
    let count = run.glyph_count;
    let start = if dir < 0 { i64::from(count) - 1 } else { 0 };
    for l in f.ot.feature_lookups(feature) {
        if ops_spent() {
            break;
        }
        let filter = f.ot.gpos_first_sub(u32::from(l));
        let mut j: u32 = 0;
        while j < count && !ops_spent() {
            let at = (start + dir * i64::from(j)) as u32;
            j = j.saturating_add(gpos_step(
                f,
                run,
                filter,
                u32::from(l),
                at,
                advance,
                goffset,
            ));
        }
    }
}

/// One step of a lookup's pass at glyph `at`: applies the lookup there and returns how far the
/// pass advances (a glyph none of the lookup's subtables covers: 1, as Wine's call returns).
#[inline]
fn gpos_step(
    f: &FontCtx,
    run: &GposRun,
    filter: Option<&[u16]>,
    lookup: u32,
    at: u32,
    advance: &mut [i32],
    goffset: &mut [GOFFSET],
) -> u32 {
    if let Some(t) = filter
        && t.get(usize::from(run.g(i64::from(at))))
            .is_none_or(|&k| k == u16::MAX)
    {
        return 1;
    }
    f.ot.apply_gpos_lookup(run, advance, lookup, at, goffset)
        .max(1)
}

/// The GPOS lookups [`apply_positions`] applies for `sa`, in order (a lookup in two features
/// twice), with their filters; None when GPOS does nothing for this font.
fn applied_gpos_lookups<'a>(f: &FontCtx<'a>, sa: &SCRIPT_ANALYSIS) -> Option<Vec<u32>> {
    f.otm?;
    if !f.ot.has_gpos() {
        return None;
    }
    let mut v = Vec::new();
    for &(tag, p) in data::get(sa.eScript()).gpos {
        if p > 0
            && let Some(feature) = load_feature(f, sa, FEATURE_GPOS_TABLE, tag)
        {
            v.extend(f.ot.feature_lookups(feature).map(u32::from));
        }
    }
    Some(v)
}

/// [`apply_positions`] over an edited run, recomputed only near the edit (see
/// docs/designs/text-cache.md Block 2). `old` and `new` share their first `p` and last `s`
/// glyphs. On `Some`, every final advance/offset of `new` outside `[lo, hi)` equals the old
/// run's final value at the same distance from its start (`< lo`) or end (`>= hi`), and inside
/// the window it is the base value plus `adv[j - lo]` / `go[j - lo]`.
pub struct GposSplice {
    pub lo: usize,
    pub hi: usize,
    pub adv: Vec<i32>,
    pub go: Vec<GOFFSET>,
}

/// Most glyphs a splice searches for its sync points before giving up (full path instead).
const SPLICE_SEARCH: usize = 512;

/// Upper bound of the operations [`apply_positions`] charges per glyph of an `sa` run (one per
/// lookup application plus the subtable scan charge), or None when GPOS can do more than single
/// and pair adjustment over glyphs this cheap check cannot see (contextual lookups, or a lookup
/// whose compiled form is not cached).
pub fn gpos_ops_per_glyph(f: &FontCtx, sa: &SCRIPT_ANALYSIS) -> Option<u64> {
    let Some(ls) = applied_gpos_lookups(f, sa) else {
        return Some(0);
    };
    let mut c = 0u64;
    for l in ls {
        let (ty, subs) = f.ot.gpos_lookup_info(l)?;
        // mark-to-ligature also charges its component scan (font data, not glyphs): no bound
        if !matches!(ty, 1 | 2) && (ty > 6 || ty == 5 || f.ot.gpos_first_sub(l).is_none()) {
            return None;
        }
        c += 1 + if subs > crate::ot::SCANS_PER_OP {
            (subs / crate::ot::SCANS_PER_OP) as u64
        } else {
            0
        };
    }
    Some(c)
}

/// See [`GposSplice`]. Exact by construction (Wine's GPOS ignores lookup flags): single and pair
/// adjustment read glyphs `i` and `i + 1` only and add to positions, so a pass differs from the
/// old one only through which positions it visits; position `j` is visited whenever the step at
/// `j - 1` is not 2 (a function of two glyphs), so a pass restarted at such a point before the
/// edit and compared up to such a point after it is the full pass. Other lookups (cursive,
/// mark) must cover no glyph near the window in either run, and with GDEF classes the glyph
/// after the window must not be a mark (mark-to-base looks back over marks). LTR runs only.
pub fn gpos_splice(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    old: &[u16],
    new: &[u16],
    p: usize,
    s: usize,
) -> Option<GposSplice> {
    if sa.fRTL() != 0 || p + s > old.len().min(new.len()) {
        return None;
    }
    let n = new.len();
    let m_end = n - s;
    let delta = n as i64 - old.len() as i64;
    let Some(ls) = applied_gpos_lookups(f, sa) else {
        // no GPOS: positions are per glyph, only the edited glyphs change
        return Some(GposSplice {
            lo: p,
            hi: m_end,
            adv: vec![0; m_end - p],
            go: vec![GOFFSET::default(); m_end - p],
        });
    };
    let otm = f.otm?;
    let tm = &otm.otmTextMetrics;
    let run = GposRun {
        metrics: GposMetrics {
            em_height: tm
                .tmAscent
                .wrapping_add(tm.tmDescent)
                .wrapping_sub(tm.tmInternalLeading),
            em_square: otm.otmEMSquare,
        },
        analysis: sa,
        glyphs: new,
        glyph_count: n as u32,
        gdef_classes: None,
    };
    // scratch for steps evaluated only to learn their length (zeroed pages: only the touched
    // ones near the window are ever faulted in)
    let mut junk_adv = vec![0i32; n];
    let mut junk_go = vec![GOFFSET::default(); n];
    let mut step_at = |l: u32, filter: Option<&[u16]>, i: usize| {
        gpos_step(f, &run, filter, l, i as u32, &mut junk_adv, &mut junk_go)
    };
    let lo = p.saturating_sub(1);
    let mut pair = Vec::new();
    let mut other = Vec::new();
    let mut q = (m_end + 1).min(n);
    for &l in &ls {
        let (ty, _) = f.ot.gpos_lookup_info(l)?;
        let filter = f.ot.gpos_first_sub(l);
        match ty {
            1 | 2 => {
                // a visited anchor at or before p - 2
                let mut a = p.saturating_sub(2);
                let mut k = 0;
                while a > 0 && step_at(l, filter, a - 1) == 2 {
                    a -= 1;
                    k += 1;
                    if k > SPLICE_SEARCH {
                        return None;
                    }
                }
                // the first point after the edit both passes are sure to visit
                let mut ql = m_end + 1;
                let mut k = 0;
                while ql < n && step_at(l, filter, ql - 1) == 2 {
                    ql += 1;
                    k += 1;
                    if k > SPLICE_SEARCH {
                        return None;
                    }
                }
                q = q.max(ql.min(n));
                pair.push((l, filter, a));
            }
            _ => other.push(filter?),
        }
    }
    let hi = (q + 1).min(n);
    // other lookup kinds may not fire near the window in either run
    let near = |g: &[u16], from: usize, to: usize| -> bool {
        let to = to.min(g.len());
        other.iter().any(|t| {
            g[from.min(to)..to]
                .iter()
                .any(|&x| t.get(usize::from(x)).is_some_and(|&k| k != u16::MAX))
        })
    };
    let old_hi = (hi as i64 - delta).max(0) as usize;
    if !other.is_empty() {
        if near(new, lo.saturating_sub(2), hi + 2) || near(old, lo.saturating_sub(2), old_hi + 2) {
            return None;
        }
        if hi < n
            && (f.ot.gdef_class(new[hi]) == 3
                || old.get(old_hi).is_some_and(|&g| f.ot.gdef_class(g) == 3))
        {
            return None;
        }
    }
    // the passes over the window, adding into zeroed arrays (single/pair only add)
    let mut adv = vec![0i32; n];
    let mut go = vec![GOFFSET::default(); n];
    for &(l, filter, a) in &pair {
        let mut j = a;
        while j < hi {
            j += gpos_step(f, &run, filter, l, j as u32, &mut adv, &mut go) as usize;
        }
    }
    Some(GposSplice {
        lo,
        hi,
        adv: adv[lo..hi].to_vec(),
        go: go[lo..hi].to_vec(),
    })
}

/// `insert_glyph`
fn insert_glyph(
    glyphs: &mut [u16],
    count: &mut i32,
    write_dir: i32,
    glyph: u16,
    index: i32,
    log_clust: &mut [u16],
) {
    // the caller's buffer bounds the count (Wine writes past it)
    if usize::try_from(*count).map_or(true, |c| c >= glyphs.len()) {
        crate::ot::note_exhausted(crate::ot::EXHAUSTED_BUFFER);
        return;
    }
    let mut i = *count;
    while i >= index {
        let v = usize::try_from(i)
            .ok()
            .and_then(|i| glyphs.get(i).copied())
            .unwrap_or(0);
        if let Some(g) = usize::try_from(i + 1).ok().and_then(|i| glyphs.get_mut(i)) {
            *g = v;
        }
        i -= 1;
    }
    if let Some(g) = usize::try_from(index).ok().and_then(|i| glyphs.get_mut(i)) {
        *g = glyph;
    }
    *count += 1;
    if write_dir < 0 {
        update_clusters(index - 3, 1, write_dir, log_clust);
    } else {
        update_clusters(index, 1, write_dir, log_clust);
    }
}

/// `mark_invalid_combinations`: inserts U+25CC's glyph between repeated combining classes.
fn mark_invalid_combinations(
    f: &FontCtx,
    chars: &[u16],
    glyphs: &mut [u16],
    count: &mut i32,
    write_dir: i32,
    log_clust: &mut [u16],
    lex: fn(u16) -> u8,
) {
    let ctx: Vec<u8> = chars.iter().map(|&c| lex(c)).collect();
    let invalid = f.glyph_of(0x25cc, 0).unwrap_or(0);
    let n = chars.len() as i32;
    let mut g = 1;
    let mut i = 1;
    while i < n - 1 {
        let t = ctx[i as usize];
        if t != 0 && ctx[(i + write_dir) as usize] == t {
            insert_glyph(glyphs, count, write_dir, invalid, g, log_clust);
            g += 1;
        }
        i += 1;
        g += 1;
    }
}

/// `SHAPE_ContextualShaping`. `chars` is the run (`cChars = chars.len()`); `glyphs` the
/// caller's `max_glyphs`-sized buffer; `log_clust` covers the characters.
pub fn contextual_shaping(
    f: &FontCtx,
    sa: &mut SCRIPT_ANALYSIS,
    chars: &mut [u16],
    glyphs: &mut [u16],
    n_glyphs: &mut i32,
    max_glyphs: i32,
    log_clust: &mut [u16],
) {
    let _ = max_glyphs;
    let n = chars.len().min(log_clust.len());
    context::run(f, sa, &chars[..n], glyphs, n_glyphs, &mut log_clust[..n]);
}

/// `SHAPE_ApplyOpenTypeFeatures` with `rpRangeProperties` = `records`.
#[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
pub fn apply_features(
    f: &FontCtx,
    sa: &mut SCRIPT_ANALYSIS,
    glyphs: &mut [u16],
    n_glyphs: &mut i32,
    max_glyphs: i32,
    n_chars: i32,
    records: &[OPENTYPE_FEATURE_RECORD],
    log_clust: &mut [u16],
) {
    let _ = max_glyphs;
    if !f.ot.has_gsub() {
        return;
    }
    let dir = if script::info(sa.eScript()).a.fRTL() != 0
        && (sa.fLogicalOrder() == 0 || sa.fRTL() == 0)
    {
        -1
    } else {
        1
    };
    let n = usize::try_from(n_chars).unwrap_or(0).min(log_clust.len());
    for r in records {
        if r.lParameter > 0 {
            apply_gsub_feature(
                f,
                sa,
                glyphs,
                dir,
                n_glyphs,
                &mut log_clust[..n],
                r.tagFeature,
            );
        }
    }
}

/// `SHAPE_ApplyDefaultOpentypeFeatures`
pub fn apply_default_features(
    f: &FontCtx,
    sa: &mut SCRIPT_ANALYSIS,
    glyphs: &mut [u16],
    n_glyphs: &mut i32,
    max_glyphs: i32,
    n_chars: i32,
    log_clust: &mut [u16],
) {
    let recs: Vec<OPENTYPE_FEATURE_RECORD> = data::get(sa.eScript())
        .gsub
        .iter()
        .map(|&(tag, p)| OPENTYPE_FEATURE_RECORD {
            tagFeature: tag,
            lParameter: p,
        })
        .collect();
    apply_features(
        f, sa, glyphs, n_glyphs, max_glyphs, n_chars, &recs, log_clust,
    );
}

/// `SHAPE_ApplyOpenTypePositions`: `glyphs` is the run (`cGlyphs = glyphs.len()`).
pub fn apply_positions(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    glyphs: &[u16],
    advances: &mut [i32],
    goffsets: &mut [GOFFSET],
) {
    let Some(otm) = f.otm else { return };
    if !f.ot.has_gpos() {
        return;
    }
    let tm = &otm.otmTextMetrics;
    let run = GposRun {
        metrics: GposMetrics {
            em_height: tm
                .tmAscent
                .wrapping_add(tm.tmDescent)
                .wrapping_sub(tm.tmInternalLeading),
            em_square: otm.otmEMSquare,
        },
        analysis: sa,
        glyphs,
        glyph_count: glyphs.len() as u32,
        gdef_classes: None,
    };
    for &(tag, p) in data::get(sa.eScript()).gpos {
        if p > 0
            && let Some(feature) = load_feature(f, sa, FEATURE_GPOS_TABLE, tag)
        {
            gpos_apply_feature(f, &run, advances, feature, goffsets);
        }
    }
}

/// `SHAPE_CharGlyphProp`: `chars` / `glyphs` are the run (`cChars`, `cGlyphs` = lengths).
pub fn char_glyph_prop(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    glyphs: &[u16],
    log_clust: &mut [u16],
    char_props: &mut [SCRIPT_CHARPROP],
    glyph_props: &mut [SCRIPT_GLYPHPROP],
) {
    let n = chars.len().min(log_clust.len());
    props::run(
        f,
        sa,
        &chars[..n],
        glyphs,
        &mut log_clust[..n],
        char_props,
        glyph_props,
    );
}

/// `SHAPE_CheckFontForRequiredFeatures`
#[must_use]
pub fn check_required_features(f: &FontCtx, sa: &SCRIPT_ANALYSIS) -> HRESULT {
    let Some(req) = data::get(sa.eScript()).required else {
        return S_OK;
    };
    if req
        .iter()
        .any(|&tag| load_feature(f, sa, FEATURE_ALL_TABLES, tag).is_some())
    {
        S_OK
    } else {
        USP_E_SCRIPT_NOT_IN_FONT
    }
}

/// `SHAPE_GetFontScriptTags`
pub fn font_script_tags(
    f: &FontCtx,
    sa: Option<&SCRIPT_ANALYSIS>,
    max_tags: i32,
    tags: &mut [u32],
    count: &mut i32,
) -> HRESULT {
    let searching = sa.map_or(0, |sa| script::info(sa.eScript()).tag);
    let hr = f.ot.script_tags(searching, max_tags, tags, count);
    if hr < 0 {
        *count = 0;
    }
    hr
}

/// `SHAPE_GetFontLanguageTags`
pub fn font_language_tags(
    f: &FontCtx,
    sa: Option<&SCRIPT_ANALYSIS>,
    tag_script: u32,
    max_tags: i32,
    tags: &mut [u32],
    count: &mut i32,
) -> HRESULT {
    let searching = if sa.is_some() { f.user_lang } else { 0 };
    let mut hr =
        f.ot.language_tags(tag_script, searching, max_tags, tags, count);
    let mut fellback = false;
    if hr < 0 {
        fellback = true;
        hr =
            f.ot.language_tags(TAG_LATN, searching, max_tags, tags, count);
    }
    if hr < 0 || fellback {
        *count = 0;
    }
    if hr >= 0 && fellback && sa.is_some() {
        hr = E_INVALIDARG;
    }
    hr
}

/// `SHAPE_GetFontFeatureTags`
#[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
pub fn font_feature_tags(
    f: &FontCtx,
    sa: Option<&SCRIPT_ANALYSIS>,
    tag_script: u32,
    tag_lang: u32,
    max_tags: i32,
    tags: &mut [u32],
    count: &mut i32,
) -> HRESULT {
    let filter = sa.is_some_and(|sa| script::info(sa.eScript()).tag != 0);
    let hr = f.ot.feature_tags(
        tag_script,
        tag_lang,
        filter,
        FEATURE_ALL_TABLES,
        max_tags,
        tags,
        count,
    );
    if hr < 0 {
        *count = 0;
    }
    hr
}

/// `SHAPE_does_GSUB_feature_apply_to_chars`
#[must_use]
pub fn gsub_feature_applies_to_chars(
    f: &FontCtx,
    sa: &SCRIPT_ANALYSIS,
    chars: &[u16],
    write_dir: i32,
    feature: u32,
) -> i32 {
    let count = chars.len();
    let mut glyphs = vec![0u16; 2 * count];
    if let Some(dc) = f.dc {
        dc.glyph_indices(chars, &mut glyphs[..count], 0);
    }
    let mut glyph_count = count as i32;
    let rc = apply_feature_to_glyph(f, sa, &mut glyphs, 0, write_dir, &mut glyph_count, feature);
    if rc > GSUB_E_NOGLYPH {
        count as i32 - glyph_count
    } else {
        0
    }
}

/// `OpenType_CMAP_GetGlyphIndex`: (result, glyph). The BMP goes to GDI (result 1, or
/// GDI_ERROR); above it cmap format 12 is searched (result 0; the glyph is 0, or 0xffff with
/// GGI_MARK_NONEXISTING_GLYPHS, when unmapped).
#[must_use]
pub fn cmap_glyph_index(f: &FontCtx, utf32: u32, flags: u32) -> (u32, u16) {
    if utf32 < 0x10000 {
        return f
            .glyph_of(utf32 as u16, flags)
            .map_or((GDI_ERROR, 0), |g| (1, g));
    }
    let missing = if flags & crate::font::GGI_MARK_NONEXISTING_GLYPHS != 0 {
        0xffff
    } else {
        0
    };
    (0, f.ot.cmap12_glyph(utf32).unwrap_or(missing))
}

/// `OpenType_GDEF_UpdateGlyphProps`
pub fn gdef_update_glyph_props(
    f: &FontCtx,
    glyphs: &[u16],
    log_clust: &[u16],
    props: &mut [SCRIPT_GLYPHPROP],
) {
    f.ot.gdef_update_glyph_props(glyphs, log_clust, props);
}

#[cfg(test)]
mod tests;
