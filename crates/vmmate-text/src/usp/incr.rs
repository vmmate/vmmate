// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! Incremental ScriptStringAnalyse for edited lines (docs/designs/text-cache.md
//! Block 2). Edit controls re-analyse their whole line on every keystroke; a line typed to n
//! characters costs O(n^2) shaping and placement. A few recent long-line analyses are kept per
//! process; a shaping-cache miss whose text shares a prefix and suffix with one of them (same font
//! instance, flags, control, state and tabs) reuses the unchanged items as they are (`Arc`s) and
//! splices the edited item: its per-character shaping and per-glyph widths are redone for the
//! changed characters only, its GPOS for a window proven to cover every changed position
//! ([`crate::shape::gpos_splice`]).
//!
//! Exact or nothing: every condition the proof needs is checked and anything else (RTL, GSUB
//! shaping, tabs after the edit, word breaks, fallback fonts, a change across items, a run whose
//! full analysis could run out of operations) returns None and the caller analyses in full.
//! `VMMATE_TEXT_CACHE=verify` compares every incremental result with the full one.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::cache::{Lookup, bytes_of, detached};
use super::{
    AnalyseArgs, SSA_BREAK, SSA_FALLBACK, SSA_GLYPHS, SSA_LINK, SSA_TAB, StringAnalysis,
    StringGlyphs, TextDc, cache_ref, get_cmap, place_base, shape_open_type,
};
use crate::font::Dc;
use crate::script::{self, SCRIPT_HANGUL};
use crate::shape;
use crate::types::*;

/// Shortest line kept (shorter lines are cheap to analyse and hit the shaping cache).
pub const MIN_TEXT: usize = 64;
/// Longest line kept: log clusters are u16.
pub const MAX_TEXT: usize = 65_535;
/// Most characters an edit may change (else the splice saves little).
const MAX_CHANGE: usize = 4096;
const SLOTS: usize = 4;
/// Bytes kept (all slots).
const BUDGET: usize = 8 << 20;

/// Incremental analyses made, and declined after a recent line matched (tests, trace).
pub static SPLICES: AtomicU64 = AtomicU64::new(0);
pub static DECLINED: AtomicU64 = AtomicU64::new(0);
/// Why analyses were not spliced, per decline site (traced with `VMMATE_TEXT_TRACE`).
static WHY: [AtomicU64; 40] = [const { AtomicU64::new(0) }; 40];

#[cold]
fn nope<T>(site: usize) -> Option<T> {
    WHY[site.min(39)].fetch_add(1, Ordering::Relaxed);
    None
}

/// Every 1024 lookups, one trace line: splices, declines and the decline sites.
fn trace_counts() {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    if CALLS.fetch_add(1, Ordering::Relaxed) % 1024 != 1023 || !super::trace_on() {
        return;
    }
    let why: Vec<String> = WHY
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            let v = w.load(Ordering::Relaxed);
            (v != 0).then(|| format!("{i}:{v}"))
        })
        .collect();
    super::trace_line(&format!(
        "vmmate-text: incremental splices={} declined={} itemized={} itemize-declined={} sites={}\n",
        SPLICES.load(Ordering::Relaxed),
        DECLINED.load(Ordering::Relaxed),
        ITEMIZED.load(Ordering::Relaxed),
        ITEMIZE_DECLINED.load(Ordering::Relaxed),
        why.join(",")
    ));
}

struct Slot {
    key: super::cache::Key,
    text: Arc<[u16]>,
    a: Box<StringAnalysis>,
    /// ScriptItemize's items of `text` (before SSA_LINK's flags), terminator included, and
    /// whether the text was plain ([`crate::itemize::itemize_ex`]).
    raw: Arc<[SCRIPT_ITEM]>,
    plain: bool,
    /// Keeps the instance (and so `key.inst`) alive.
    _inst: Option<Arc<super::Instance>>,
    bytes: usize,
    stamp: u64,
}

// SAFETY: a stored analysis is detached (no cache handles, no HFONTs): plain owned data.
unsafe impl Send for Slot {}

#[derive(Default)]
struct Store {
    slots: Vec<Slot>,
    clock: u64,
}

fn store() -> std::sync::MutexGuard<'static, Store> {
    static S: Mutex<Store> = Mutex::new(Store {
        slots: Vec::new(),
        clock: 0,
    });
    S.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Empties the store (tests).
pub fn clear() {
    *store() = Store::default();
}

/// Drops the slots made for the instance at `inst` (it left the instance list).
pub(super) fn forget_instance(inst: usize) {
    store().slots.retain(|o| o.key.inst != inst);
}

fn same_ctx(a: &super::cache::Key, b: &super::cache::Key) -> bool {
    a.inst == b.inst
        && a.flags == b.flags
        && a.control == b.control
        && a.state == b.state
        && a.tab == b.tab
}

fn common_prefix(a: &[u16], b: &[u16]) -> usize {
    // 32 units at a time (two 64-byte compares), then the rest
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 32 <= n && a[i..i + 32] == b[i..i + 32] {
        i += 32;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

fn common_suffix(a: &[u16], b: &[u16], max: usize) -> usize {
    let (na, nb) = (a.len(), b.len());
    let mut i = 0;
    while i + 32 <= max && a[na - i - 32..na - i] == b[nb - i - 32..nb - i] {
        i += 32;
    }
    while i < max && a[na - i - 1] == b[nb - i - 1] {
        i += 1;
    }
    i
}

/// Whether `look`'s call may use or feed the store.
fn eligible(look: &Lookup, args: &AnalyseArgs<'_>) -> bool {
    (MIN_TEXT..=MAX_TEXT).contains(&args.chars.len())
        && args.flags & SSA_GLYPHS != 0
        && args.flags & SSA_BREAK == 0
        && !look.handle.is_null()
}

/// Keeps a detached copy of `a` (a clean analysis of `args`) for later edits of the line, with
/// the items ScriptItemize gave for it (`raw`, terminator included) and their plain bit.
pub(super) fn remember(
    look: &Lookup,
    args: &AnalyseArgs<'_>,
    a: &StringAnalysis,
    raw: &[SCRIPT_ITEM],
    plain: bool,
) {
    if !eligible(look, args)
        || a.glyphs.len() != a.n_items.max(0) as usize
        || !a.glyphs.iter().all(|g| g.clean && g.fallback_font == 0)
    {
        return;
    }
    let text = args.chars;
    let raw_ok = raw.len() == a.items.len();
    let bytes = bytes_of(a, text.len()) + text.len() * 2 + size_of_val(raw);
    if bytes > BUDGET / 2 {
        return;
    }
    let mut key = look.key.clone();
    key.text = Vec::new();
    let mut s = store();
    // checked under the store lock: cache::forget_instance sets the flag before it takes it
    if look
        .inst
        .as_ref()
        .is_some_and(|i| i.evicted.load(Ordering::SeqCst))
    {
        return;
    }
    s.clock += 1;
    let stamp = s.clock;
    // replace the same line's older version (same context, mostly the same text), else the
    // least recently used slot
    let at = s
        .slots
        .iter()
        .enumerate()
        .filter(|(_, o)| same_ctx(&o.key, &key))
        .map(|(i, o)| {
            let p = common_prefix(&o.text, text);
            let sfx = common_suffix(&o.text, text, o.text.len().min(text.len()) - p);
            (i, p + sfx)
        })
        .filter(|&(_, c)| 2 * c >= text.len())
        .max_by_key(|&(_, c)| c)
        .map(|(i, _)| i);
    let slot = Slot {
        key,
        text: text.into(),
        a: detached(a),
        raw: if raw_ok { raw.into() } else { Arc::from([]) },
        plain: plain && raw_ok,
        _inst: look.inst.clone(),
        bytes,
        stamp,
    };
    match at {
        Some(i) => s.slots[i] = slot,
        None => s.slots.push(slot),
    }
    loop {
        let total: usize = s.slots.iter().map(|o| o.bytes).sum();
        if s.slots.len() <= SLOTS && total <= BUDGET {
            break;
        }
        let Some((i, _)) = s
            .slots
            .iter()
            .enumerate()
            .filter(|(_, o)| o.stamp != stamp)
            .min_by_key(|(_, o)| o.stamp)
        else {
            break;
        };
        s.slots.swap_remove(i);
    }
}

/// The ScriptStringAnalyse item flags the full path sets before shaping an item that made no
/// fallback font (SSA_LINK: no glyph indices for Hangul and simple LTR scripts).
fn linked(mut a: SCRIPT_ANALYSIS, flags: u32) -> SCRIPT_ANALYSIS {
    if flags & SSA_LINK != 0 {
        if a.eScript() == SCRIPT_HANGUL {
            a.set_fNoGlyphIndex(1);
        }
        if !script::info(a.eScript()).props.fComplex() && a.fRTL() == 0 {
            a.set_fNoGlyphIndex(1);
        }
    }
    a
}

fn abc_add(x: ABC, y: ABC) -> ABC {
    ABC {
        abcA: x.abcA.wrapping_add(y.abcA),
        abcB: x.abcB.wrapping_add(y.abcB),
        abcC: x.abcC.wrapping_add(y.abcC),
    }
}

fn abc_sub(x: ABC, y: ABC) -> ABC {
    ABC {
        abcA: x.abcA.wrapping_sub(y.abcA),
        abcB: x.abcB.wrapping_sub(y.abcB),
        abcC: x.abcC.wrapping_sub(y.abcC),
    }
}

/// The closest recent version of a line being analysed: found once per
/// ScriptStringAnalyse and used by both the incremental itemize and the splice.
pub struct Prior {
    text: Arc<[u16]>,
    a: Box<StringAnalysis>,
    raw: Arc<[SCRIPT_ITEM]>,
    plain: bool,
    /// Units shared at the start and at the end with the new text.
    p: usize,
    s: usize,
}

/// See [`Lookup::prior`].
pub(super) fn prior(look: &Lookup, args: &AnalyseArgs<'_>) -> Option<Prior> {
    if !eligible(look, args) {
        return nope(1);
    }
    trace_counts();
    let new = args.chars;
    let n = new.len();
    let st = store();
    let (o, p, s) = st
        .slots
        .iter()
        .filter(|o| same_ctx(&o.key, &look.key))
        .map(|o| {
            let p = common_prefix(&o.text, new);
            let s = common_suffix(&o.text, new, o.text.len().min(n) - p);
            (o, p, s)
        })
        .max_by_key(|&(_, p, s)| p + s)
        .or_else(|| nope(16))?;
    let changed = n - p - s;
    if changed > MAX_CHANGE || 2 * changed > n {
        return nope(2);
    }
    Some(Prior {
        text: o.text.clone(),
        a: detached(&o.a),
        raw: o.raw.clone(),
        plain: o.plain,
        p,
        s,
    })
}

/// Incremental itemizations made and declined (tests, trace).
pub static ITEMIZED: AtomicU64 = AtomicU64::new(0);
pub static ITEMIZE_DECLINED: AtomicU64 = AtomicU64::new(0);

impl Prior {
    /// ScriptItemize of the new text (`args.chars`, its SCRIPT_STATE and CONTROL the prior's)
    /// from the prior line's items when it was plain ([`crate::itemize::itemize_edit`]): the
    /// items with the terminator and their count; None means itemize in full.
    #[must_use]
    pub fn itemize(
        &self,
        nls: &dyn crate::itemize::Nls,
        args: &AnalyseArgs<'_>,
    ) -> Option<(Vec<SCRIPT_ITEM>, i32)> {
        let st = args.state?;
        args.control?;
        if !self.plain || self.raw.len() < 2 {
            return None;
        }
        let r = crate::itemize::itemize_edit(
            nls,
            self.text.len(),
            &self.raw,
            args.chars,
            self.p,
            self.s,
            &st,
        );
        match r {
            Some(items) => {
                ITEMIZED.fetch_add(1, Ordering::Relaxed);
                let cnt = items.len() as i32 - 1;
                Some((items, cnt))
            }
            None => {
                ITEMIZE_DECLINED.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
}

/// See [`Lookup::incremental`].
pub(super) fn analyse(
    look: &Lookup,
    dc: &dyn TextDc,
    args: &AnalyseArgs<'_>,
    items: &[SCRIPT_ITEM],
    n_items: i32,
) -> Option<Box<StringAnalysis>> {
    let pr = prior(look, args)?;
    analyse_from(look, &pr, dc, args, items, n_items)
}

/// See [`Lookup::incremental_from`].
pub(super) fn analyse_from(
    look: &Lookup,
    pr: &Prior,
    dc: &dyn TextDc,
    args: &AnalyseArgs<'_>,
    items: &[SCRIPT_ITEM],
    n_items: i32,
) -> Option<Box<StringAnalysis>> {
    if !eligible(look, args) || n_items < 1 || items.len() != n_items as usize + 1 {
        return nope(1);
    }
    let r = splice(look, dc, args, items, n_items, &pr.text, &pr.a, pr.p, pr.s);
    if r.is_some() {
        SPLICES.fetch_add(1, Ordering::Relaxed);
    } else {
        DECLINED.fetch_add(1, Ordering::Relaxed);
    }
    r
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one pass over the items"
)]
fn splice(
    look: &Lookup,
    dc: &dyn TextDc,
    args: &AnalyseArgs<'_>,
    items: &[SCRIPT_ITEM],
    n_items: i32,
    old_text: &[u16],
    old: &StringAnalysis,
    p: usize,
    s: usize,
) -> Option<Box<StringAnalysis>> {
    let new = args.chars;
    let n = new.len();
    let ni = n_items as usize;
    let no = old.n_items.max(0) as usize;
    let delta = n as i64 - old_text.len() as i64;
    if old.glyphs.len() != no || old.items.len() != no + 1 || ni == 0 {
        return nope(3);
    }
    let ddc: &dyn Dc = dc;
    // SAFETY: the lookup holds a reference to this live handle.
    let sc = unsafe { cache_ref(look.handle) };
    let ot = sc.ot(Some(ddc));
    let ctx = sc.ctx(Some(ddc), &ot);
    let zone_end = n - s;
    let mut new_items = items.to_vec();
    for it in &mut new_items[..ni] {
        it.a = linked(it.a, args.flags);
    }
    let span = |v: &[SCRIPT_ITEM], i: usize| (v[i].iCharPos as i64, v[i + 1].iCharPos as i64);
    let reusable = |i: usize, j: usize| new_items[i].a == old.items[j].a && old.glyphs[j].clean;
    // items before the change (same place, same text), then after it (shifted by delta)
    let mut f = 0;
    while f < ni && f < no && {
        let ((ns, ne), (os, oe)) = (span(&new_items, f), span(&old.items, f));
        ne <= p as i64 && ns == os && ne == oe && reusable(f, f)
    } {
        f += 1;
    }
    let mut b = 0;
    while b < ni - f && b < no - f && {
        let (i, j) = (ni - 1 - b, no - 1 - b);
        let ((ns, ne), (os, oe)) = (span(&new_items, i), span(&old.items, j));
        ns >= zone_end as i64 && os == ns - delta && oe == ne - delta && reusable(i, j)
    } {
        b += 1;
    }
    // the rest: one edited item over one old item, or items made only of new text
    #[derive(Clone, Copy)]
    enum Plan {
        Reuse(usize),
        Splice(usize),
        Fresh,
    }
    let mut plan: Vec<Plan> = (0..f).map(Plan::Reuse).collect();
    let (rn, ro) = (ni - b - f, no - b - f);
    let one = rn == 1 && ro == 1 && {
        let ((ns, ne), (os, oe)) = (span(&new_items, f), span(&old.items, f));
        ns == os && oe - os + delta == ne - ns && reusable(f, f)
    };
    if one {
        plan.push(Plan::Splice(f));
    } else {
        // items split, merged or made by the edit are analysed whole (if short)
        if rn > 0 {
            let (lo, hi) = (span(&new_items, f).0, span(&new_items, ni - b - 1).1);
            if hi - lo > MAX_CHANGE as i64 {
                return nope(4);
            }
        }
        plan.extend((f..ni - b).map(|_| Plan::Fresh));
    }
    plan.extend((no - b..no).map(Plan::Reuse));
    // tab widths depend on every advance before them: no tab in anything analysed again or
    // after it (the window starts at most 2 characters before the edit)
    if args.flags & SSA_TAB != 0 {
        let mut from = p.saturating_sub(3);
        if f < ni {
            from = from.min(new_items[f].iCharPos.max(0) as usize);
        }
        if f < no {
            from = from.min(old.items[f].iCharPos.max(0) as usize);
        }
        let (nf, of) = (from.min(n), from.min(old_text.len()));
        if new[nf..].contains(&0x0009) || old_text[of..].contains(&0x0009) {
            return nope(5);
        }
    }
    // the operations of the full run: a reused item's are what its own analysis took, a new
    // or spliced one is shaped per character (no GSUB), so its operations are GPOS only
    let mut cost: u64 = 0;
    let mut memo: Vec<(SCRIPT_ANALYSIS, u64)> = Vec::new();
    for (i, step) in plan.iter().enumerate() {
        if let Plan::Reuse(j) = *step {
            cost = cost.saturating_add(u64::from(old.glyphs[j].ops));
            continue;
        }
        let a = new_items[i].a;
        if a.fNoGlyphIndex() == 0 && sc.sfnt {
            return nope(6);
        }
        let c = match memo.iter().find(|(m, _)| *m == a) {
            Some(&(_, c)) => c,
            None => {
                let c = shape::gpos_ops_per_glyph(&ctx, &a).or_else(|| nope(17))?;
                memo.push((a, c));
                c
            }
        };
        let (ns, ne) = span(&new_items, i);
        cost = cost.saturating_add(c.saturating_mul((ne - ns) as u64));
    }
    // the full run's operations stay under its budget, so it cannot have been cut short
    if cost >= crate::ot::ops_budget(n) as u64 {
        return nope(7);
    }
    let _ops = crate::ot::ops_scope(n);
    let _ = crate::ot::take_exhausted();
    let mut a = Box::new(StringAnalysis {
        magic: super::SSA_MAGIC,
        hdc: args.hdc,
        ssa_flags: args.flags,
        flags: 0,
        clip_len: n as i32,
        items: new_items,
        n_items,
        glyphs: Vec::with_capacity(ni),
        logattrs: Vec::new(),
        sz: SIZE::default(),
        logical2visual: Vec::new(),
    });
    let empty = StringGlyphs {
        sc: core::ptr::null(),
        glyphs: Arc::default(),
        n_glyphs: 0,
        log_clust: Arc::default(),
        advances: Arc::default(),
        sva: Arc::default(),
        goffsets: Arc::default(),
        abc: ABC::default(),
        max_pos_x: -1,
        caret: Arc::default(),
        fallback_font: 0,
        clean: true,
        ops: 0,
    };
    for (i, step) in plan.into_iter().enumerate() {
        let (ns, ne) = span(&a.items, i);
        let (ns, ne) = (ns as usize, ne as usize);
        let g = match step {
            Plan::Reuse(j) => {
                let og = &old.glyphs[j];
                StringGlyphs {
                    sc: core::ptr::null(),
                    glyphs: og.glyphs.clone(),
                    n_glyphs: og.n_glyphs,
                    log_clust: og.log_clust.clone(),
                    advances: og.advances.clone(),
                    sva: og.sva.clone(),
                    goffsets: og.goffsets.clone(),
                    abc: og.abc,
                    max_pos_x: og.max_pos_x,
                    caret: og.caret.clone(),
                    fallback_font: 0,
                    clean: true,
                    ops: og.ops,
                }
            }
            Plan::Splice(j) => {
                let on = (old.items[j + 1].iCharPos - old.items[j].iCharPos) as usize;
                // the item-local edit: prefix pl, suffix sl (characters = glyphs, 1:1)
                let pl = p.checked_sub(ns).or_else(|| nope(18))?;
                let sl = ne.saturating_sub(zone_end);
                splice_item(
                    sc,
                    &ctx,
                    dc,
                    args,
                    &items[i].a,
                    &a.items[i].a,
                    ns,
                    ne,
                    &old.glyphs[j],
                    on,
                    pl,
                    sl,
                )
                .or_else(|| nope(19))?
            }
            Plan::Fresh => splice_item(
                sc,
                &ctx,
                dc,
                args,
                &items[i].a,
                &a.items[i].a,
                ns,
                ne,
                &empty,
                0,
                0,
                0,
            )?,
        };
        let mut g = g;
        if !matches!(step, Plan::Reuse(_)) {
            // a bound of what the full run takes for it (an incremental result's items feed later
            // bounds)
            let c = memo
                .iter()
                .find(|(m, _)| *m == a.items[i].a)
                .map_or(u64::from(u32::MAX), |&(_, c)| c);
            g.ops = u32::try_from(c.saturating_mul((ne - ns) as u64)).unwrap_or(u32::MAX);
        }
        a.glyphs.push(g);
    }
    if crate::ot::take_exhausted() != 0 {
        return nope(8);
    }
    let levels: Vec<u8> = a.items[..ni]
        .iter()
        .map(|it| it.a.s.uBidiLevel() as u8)
        .collect();
    let mut l2v = vec![0i32; ni];
    let _ = crate::itemize::layout(&levels, None, Some(&mut l2v));
    a.logical2visual = l2v;
    look.adopt(&mut a);
    Some(a)
}

/// The edited item `i`: prefix and suffix copied, the changed characters shaped, the widths
/// and GPOS of a window around them recomputed.
#[allow(clippy::too_many_arguments, reason = "Wine's call shape")]
fn splice_item(
    sc: &super::ScriptCache,
    ctx: &shape::FontCtx,
    dc: &dyn TextDc,
    args: &AnalyseArgs<'_>,
    itemized: &SCRIPT_ANALYSIS,
    a: &SCRIPT_ANALYSIS,
    ns: usize,
    ne: usize,
    og: &StringGlyphs,
    on: usize,
    pl: usize,
    sl: usize,
) -> Option<StringGlyphs> {
    let new = args.chars;
    let nn = ne - ns;
    if a.fRTL() != 0
        || og.n_glyphs != on as i32
        || og.log_clust.len() != on
        || og.glyphs.len() < on
        || og.advances.len() < on
        || og.sva.len() < on
        || og.goffsets.len() < on
        || pl + sl > nn.min(on)
    {
        return nope(9);
    }
    let mid = &new[ns + pl..ne - sl];
    let ddc: &dyn Dc = dc;
    // the full path's fallback check over the item (its other characters passed it before)
    if args.flags & SSA_FALLBACK != 0 && itemized.fNoGlyphIndex() == 0 {
        if shape::check_required_features(ctx, itemized) != S_OK {
            return nope(10);
        }
        let mut g = vec![0u16; mid.len()];
        if !mid.is_empty() && get_cmap(Some(ddc), sc, mid, 0, &mut g) != S_OK {
            return nope(11);
        }
    }
    // shaping: per character, so the middle alone gives the run's values there
    let mut sa = *a;
    let m = mid.len();
    let mut mg = vec![0u16; m];
    let mut mlc = vec![0u16; m];
    let mut mcp = vec![SCRIPT_CHARPROP(0); m];
    let mut mgp = vec![SCRIPT_GLYPHPROP::default(); m];
    let mut ng = 0;
    if m > 0 {
        let tag = script::info(sa.eScript()).tag;
        let hr = shape_open_type(
            Some(ddc),
            sc,
            Some(&mut sa),
            tag,
            0,
            mid,
            m as i32,
            &mut mlc,
            &mut mcp,
            &mut mg,
            &mut mgp,
            &mut ng,
        );
        if hr != S_OK || ng != m as i32 || sa != *a {
            return nope(12);
        }
    }
    let max_glyphs = (1.5 * nn as f64 + 16.0) as usize;
    let mut glyphs = vec![0u16; max_glyphs];
    glyphs[..pl].copy_from_slice(&og.glyphs[..pl]);
    glyphs[pl..pl + m].copy_from_slice(&mg);
    glyphs[pl + m..nn].copy_from_slice(&og.glyphs[on - sl..on]);
    let mut sva = vec![SCRIPT_VISATTR(0); max_glyphs];
    sva[..pl].copy_from_slice(&og.sva[..pl]);
    for (d, g) in sva[pl..pl + m].iter_mut().zip(&mgp) {
        *d = g.sva;
    }
    sva[pl + m..nn].copy_from_slice(&og.sva[on - sl..on]);
    let log_clust: Vec<u16> = (0..nn).map(super::sat_u16).collect();
    // placement: GPOS window, then per-glyph widths over it
    let sp = shape::gpos_splice(ctx, &sa, &og.glyphs[..on], &glyphs[..nn], pl, sl)
        .or_else(|| nope(20))?;
    let (lo, hi) = (sp.lo, sp.hi);
    let dl = nn as i64 - on as i64;
    let (olo, ohi) = (lo, (hi as i64 - dl) as usize);
    if lo > pl || hi < nn - sl || ohi > on || olo > ohi {
        return nope(13);
    }
    let props = |v: &[SCRIPT_VISATTR]| -> Vec<SCRIPT_GLYPHPROP> {
        v.iter()
            .map(|&s| SCRIPT_GLYPHPROP {
                sva: s,
                reserved: 0,
            })
            .collect()
    };
    let mut base = vec![0i32; hi - lo];
    let mut go_base = vec![GOFFSET::default(); hi - lo];
    let mut abc_new = ABC::default();
    let hr = place_base(
        Some(dc),
        sc,
        &sa,
        &glyphs[lo..hi],
        &props(&sva[lo..hi]),
        Some(&mut base),
        &mut go_base,
        Some(&mut abc_new),
    );
    if hr != S_OK {
        return nope(14);
    }
    let mut scratch = vec![0i32; ohi - olo];
    let mut go_scratch = vec![GOFFSET::default(); ohi - olo];
    let mut abc_old = ABC::default();
    let hr = place_base(
        Some(dc),
        sc,
        &sa,
        &og.glyphs[olo..ohi],
        &props(&og.sva[olo..ohi]),
        Some(&mut scratch),
        &mut go_scratch,
        Some(&mut abc_old),
    );
    if hr != S_OK {
        return nope(15);
    }
    let mut advances = vec![0i32; max_glyphs];
    advances[..lo].copy_from_slice(&og.advances[..lo]);
    for (j, d) in advances[lo..hi].iter_mut().enumerate() {
        *d = base[j].wrapping_add(sp.adv[j]);
    }
    advances[hi..nn].copy_from_slice(&og.advances[ohi..on]);
    let mut goffsets = vec![GOFFSET::default(); max_glyphs];
    goffsets[..lo].copy_from_slice(&og.goffsets[..lo]);
    for (j, d) in goffsets[lo..hi].iter_mut().enumerate() {
        *d = GOFFSET {
            du: go_base[j].du.wrapping_add(sp.go[j].du),
            dv: go_base[j].dv.wrapping_add(sp.go[j].dv),
        };
    }
    goffsets[hi..nn].copy_from_slice(&og.goffsets[ohi..on]);
    Some(StringGlyphs {
        sc: core::ptr::null(),
        glyphs: Arc::new(glyphs),
        n_glyphs: nn as i32,
        log_clust: Arc::new(log_clust),
        advances: Arc::new(advances),
        sva: Arc::new(sva),
        goffsets: Arc::new(goffsets),
        abc: abc_add(abc_sub(og.abc, abc_old), abc_new),
        max_pos_x: -1,
        // its caret table comes from the old item's when that one is built
        caret: Arc::new(super::CaretCell::spliced(og.caret.carry_to(lo, hi, dl))),
        fallback_font: 0,
        clean: true,
        ops: 0,
    })
}
