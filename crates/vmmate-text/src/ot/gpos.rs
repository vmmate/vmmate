// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
//! GPOS: Wine's `GPOS_apply_lookup` and the per-type appliers, over compiled lookups.
//!
//! Pair adjustment format 1 is compiled to per-first-glyph sorted maps of second glyphs; the
//! coverage and class tables are compiled; value records, anchors and device tables are read in
//! place (device tables with Wine's unswapped `DeltaValue` read). Design units go to device
//! units through `double` and Wine's `round` macro.

use super::layout::{
    Budget, ClassDef, Coverage, EXHAUSTED_STEPS, Rd, SCANS_PER_OP, note_exhausted, take_op,
    take_ops,
};
use super::table::Table;
use crate::types::{GOFFSET, SCRIPT_ANALYSIS};

const EXT: u16 = 9;
const MAX_DEPTH: u32 = 32;

pub(crate) struct GposLookup {
    ty: u16,
    subs: Box<[Sub]>,
    /// Types 1-6 (each subtable first tests the current glyph against its first coverage): per
    /// glyph, the first subtable whose coverage holds it ([`NO_SUB`]: none). A glyph no subtable
    /// covers leaves the lookup at once, a covered one skips the subtables before (same result as
    /// Wine's scan over all of them; those coverage searches, mostly of mark lookups on
    /// Latin text, were the top of the placement profile).
    first_sub: Option<Box<[u16]>>,
}

/// No pair subtable covers the glyph.
const NO_SUB: u16 = u16::MAX;

/// The [`GposLookup::first_sub`] table of a type 1-6 lookup. Its enumeration and memory come
/// from the table's allowances ([`Budget::take_work`], [`Budget::take_spare`]): one per table,
/// not per lookup (2^22 steps and 128 KB per lookup over 65535 lookups). Without
/// one the lookup keeps the plain scan, which gives the same results.
fn first_sub(subs: &[Sub], budget: &Budget) -> Option<Box<[u16]>> {
    if subs.is_empty() || subs.len() >= usize::from(NO_SUB) {
        return None;
    }
    let mut covs = Vec::with_capacity(subs.len());
    for s in subs {
        covs.push(match s {
            Sub::Single1 { cov, .. }
            | Sub::Single2 { cov, .. }
            | Sub::Pair1 { cov, .. }
            | Sub::Pair2 { cov, .. }
            | Sub::Cursive { cov, .. } => cov,
            Sub::Mark { c1, .. } => c1,
            // a subtable of another kind: no shortcut for this lookup
            _ => return None,
        });
    }
    // the table's size (past the largest covered glyph) and the enumeration are taken from the
    // allowances before any work is done
    let len = covs
        .iter()
        .filter_map(|c| c.last_covered())
        .max()
        .map_or(0, |g| usize::from(g) + 1);
    let work: usize = covs.iter().map(|c| c.covered_count()).sum();
    if !budget.take_spare(2 * len) || !budget.take_work(work) {
        return None;
    }
    let mut t: Vec<u16> = vec![NO_SUB; len];
    for (k, cov) in covs.iter().enumerate().rev() {
        cov.for_each_covered(|g| t[usize::from(g)] = k as u16);
    }
    Some(t.into_boxed_slice())
}

/// One PairSet: (second glyph, absolute offset of its Value1), sorted by glyph, first record
/// of each glyph kept (Wine's scan stops at the first match).
type PairSet = Box<[(u16, i64)]>;

enum Sub {
    Single1 {
        base: i64,
        cov: Coverage,
    },
    Single2 {
        base: i64,
        cov: Coverage,
    },
    Pair1 {
        base: i64,
        cov: Coverage,
        f1: u16,
        f2: u16,
        sets: Box<[PairSet]>,
        set_count: u16,
    },
    Pair2 {
        base: i64,
        cov: Coverage,
        f1: u16,
        f2: u16,
        cd1: ClassDef,
        cd2: ClassDef,
    },
    Cursive {
        base: i64,
        cov: Coverage,
    },
    /// Mark-to-base, mark-to-ligature and mark-to-mark: two coverages.
    Mark {
        base: i64,
        c1: Coverage,
        c2: Coverage,
    },
    Context2 {
        base: i64,
        cov: Coverage,
        cd: ClassDef,
    },
    Chain3 {
        bt: Box<[Coverage]>,
        inp: Box<[Coverage]>,
        la: Box<[Coverage]>,
        recs: i64,
    },
    Skip,
}

pub(crate) type Gpos = Table<GposLookup>;

/// Number of WORDs a ValueRecord of `fmt` holds (`GPOS_get_value_record` counts bits 0-7).
#[inline]
fn vr_size(fmt: u16) -> i64 {
    i64::from((fmt & 0xff).count_ones())
}

fn compile(t: &Gpos, look: i64) -> GposLookup {
    let rd = t.rd();
    let ty = t.lookup_type(look, EXT);
    let b = &t.budget;
    let sh = &t.shared;
    let cov = |base: i64, at: i64| sh.coverage(rd, base + i64::from(rd.u16(base + at)), b);
    let cd = |base: i64, at: i64| sh.class_def(rd, base + i64::from(rd.u16(base + at)), b);
    // compile work is charged to the call that compiles (the lookup is compiled once)
    take_ops(usize::from(rd.u16(look + 4)) / SCANS_PER_OP);
    let subs: Box<[Sub]> = t
        .subtables(look, EXT)
        // every subtable is charged to the table's compile allowance, a skipped one too: once
        // that is spent the lookup keeps the subtables compiled so far
        .map_while(|base| b.take(size_of::<Sub>()).then_some(base))
        .map(|base| match (ty, rd.u16(base)) {
            (1, 1) => Sub::Single1 {
                base,
                cov: cov(base, 2),
            },
            (1, 2) => Sub::Single2 {
                base,
                cov: cov(base, 2),
            },
            (2, 1) => {
                let (f1, f2) = (rd.u16(base + 4), rd.u16(base + 6));
                let stride = 2 + 2 * (vr_size(f1) + vr_size(f2));
                let set_count = rd.u16(base + 8);
                let n = rd.fit(base + 10, usize::from(set_count), 2);
                // every PairSet slot is charged (65535 empty ones were free)
                if !b.take(n * size_of::<PairSet>()) {
                    return Sub::Skip;
                }
                let sets = (0..n as i64)
                    .map(|i| {
                        let ps = base + i64::from(rd.u16(base + 10 + 2 * i));
                        let m = rd.fit(ps + 2, usize::from(rd.u16(ps)), stride as usize);
                        if !b.take(m * size_of::<(u16, i64)>()) {
                            return PairSet::default();
                        }
                        let mut v: Vec<(u16, i64)> = (0..m as i64)
                            .map(|k| (rd.u16(ps + 2 + stride * k), ps + 4 + stride * k))
                            .collect();
                        v.sort_by_key(|e| e.0);
                        v.dedup_by_key(|e| e.0);
                        v.into_boxed_slice()
                    })
                    .collect();
                Sub::Pair1 {
                    base,
                    cov: cov(base, 2),
                    f1,
                    f2,
                    sets,
                    set_count,
                }
            }
            (2, 2) => Sub::Pair2 {
                base,
                cov: cov(base, 2),
                f1: rd.u16(base + 4),
                f2: rd.u16(base + 6),
                cd1: cd(base, 8),
                cd2: cd(base, 10),
            },
            (3, 1) => Sub::Cursive {
                base,
                cov: cov(base, 2),
            },
            (4..=6, 1) => Sub::Mark {
                base,
                c1: cov(base, 2),
                c2: cov(base, 4),
            },
            (7, 2) => Sub::Context2 {
                base,
                cov: cov(base, 2),
                cd: cd(base, 4),
            },
            (8, 3) => match super::gsub::chain3_covs(rd, base, &cov) {
                Some((bt, inp, la, recs)) => Sub::Chain3 { bt, inp, la, recs },
                None => Sub::Skip,
            },
            _ => Sub::Skip,
        })
        // a subtable Wine does not apply (unknown format, or a chaining one that can never
        // match) does nothing: dropping it keeps every result
        .filter(|s| !matches!(s, Sub::Skip))
        .collect();
    let first_sub = if (1..=6).contains(&ty) {
        first_sub(&subs, b)
    } else {
        None
    };
    GposLookup {
        ty,
        subs,
        first_sub,
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Pt {
    x: i32,
    y: i32,
}

/// What GPOS needs of the font (Wine's `OUTLINETEXTMETRICW` and `LOGFONTW` reads).
#[derive(Clone, Copy, Debug)]
pub struct GposMetrics {
    /// `tmAscent + tmDescent - tmInternalLeading` (the em height in pixels, Wine's "ppem").
    pub em_height: i32,
    pub em_square: u32,
}

/// Wine's `round` macro.
#[inline]
fn wround(x: f64) -> i32 {
    if x < 0.0 {
        (x - 0.5) as i32
    } else {
        (x + 0.5) as i32
    }
}

impl GposMetrics {
    /// `GPOS_convert_design_units_to_device`
    #[inline]
    fn to_device(self, x: i32, y: i32) -> (f64, f64) {
        let em = f64::from(self.em_square);
        (
            f64::from(x.wrapping_mul(self.em_height)) / em,
            f64::from(y.wrapping_mul(self.em_height)) / em,
        )
    }
}

/// `GPOS_get_device_table_value`
fn device_value(rd: Rd, dt: i64, ppem: u16) -> i32 {
    const MASK: [i32; 3] = [3, 0xf, 0xff];
    if ppem >= rd.u16(dt) && ppem <= rd.u16(dt + 2) {
        let format = rd.u16(dt + 4);
        if !(1..=3).contains(&format) {
            return 0;
        }
        let index = i64::from(ppem - rd.u16(dt)) << format;
        let mask = MASK[usize::from(format - 1)];
        let mut value = (i32::from(rd.u16_host(dt + 6 + 2 * (index / 2))) << (index % 2)) & mask;
        if value > mask / 2 {
            value = -((mask + 1) - value);
        }
        return value;
    }
    0
}

/// `GPOS_get_anchor_values`
fn anchor(rd: Rd, a: i64, ppem: u16) -> Pt {
    match rd.u16(a) {
        1 | 2 => Pt {
            x: rd.i16(a + 2).into(),
            y: rd.i16(a + 4).into(),
        },
        3 => {
            let mut p = Pt {
                x: rd.i16(a + 2).into(),
                y: rd.i16(a + 4).into(),
            };
            let xd = rd.u16(a + 6);
            if xd != 0 {
                p.x += device_value(rd, a + i64::from(xd), ppem);
            }
            let yd = rd.u16(a + 8);
            if yd != 0 {
                p.y += device_value(rd, a + i64::from(yd), ppem);
            }
            p
        }
        _ => Pt::default(),
    }
}

/// `GPOS_get_value_record` + `GPOS_get_value_record_offsets`: adds the record at `rec` (format
/// `fmt`, device offsets relative to `head`) to `place`/`adv`.
fn add_value_record(
    rd: Rd,
    head: i64,
    rec: i64,
    fmt: u16,
    ppem: u16,
    place: &mut Pt,
    adv: &mut Pt,
) {
    let mut f = [0u16; 8];
    let mut o = 0;
    for (bit, v) in f.iter_mut().enumerate() {
        if fmt & (1 << bit) != 0 {
            *v = rd.u16(rec + 2 * o);
            o += 1;
        }
    }
    let dev = |off: u16| device_value(rd, head + i64::from(off), ppem);
    if fmt & 0x01 != 0 {
        place.x += i32::from(f[0] as i16);
    }
    if fmt & 0x02 != 0 {
        place.y += i32::from(f[1] as i16);
    }
    if fmt & 0x04 != 0 {
        adv.x += i32::from(f[2] as i16);
    }
    if fmt & 0x08 != 0 {
        adv.y += i32::from(f[3] as i16);
    }
    if fmt & 0x10 != 0 {
        place.x += dev(f[4]);
    }
    if fmt & 0x20 != 0 {
        place.y += dev(f[5]);
    }
    if fmt & 0x40 != 0 {
        adv.x += dev(f[6]);
    }
    if fmt & 0x80 != 0 {
        adv.y += dev(f[7]);
    }
}

/// The inputs of one `OpenType_apply_GPOS_lookup` call.
pub struct GposRun<'a> {
    pub metrics: GposMetrics,
    pub analysis: &'a SCRIPT_ANALYSIS,
    pub glyphs: &'a [u16],
    pub glyph_count: u32,
    /// The GDEF glyph class table, when GDEF has one (mark-to-base skips marks with it).
    pub gdef_classes: Option<&'a ClassDef>,
}

impl GposRun<'_> {
    #[inline]
    pub(crate) fn g(&self, i: i64) -> u16 {
        usize::try_from(i)
            .ok()
            .and_then(|i| self.glyphs.get(i).copied())
            .unwrap_or(0)
    }
    #[inline]
    fn write_dir(&self) -> i64 {
        if self.analysis.fRTL() != 0 && self.analysis.fLogicalOrder() == 0 {
            -1
        } else {
            1
        }
    }
    #[inline]
    fn ppem(&self) -> u16 {
        self.metrics.em_height as u16
    }
}

#[inline]
fn at<T: Copy + Default>(a: &[T], i: i64) -> T {
    usize::try_from(i)
        .ok()
        .and_then(|i| a.get(i).copied())
        .unwrap_or_default()
}
#[inline]
fn at_mut<T>(a: &mut [T], i: i64) -> Option<&mut T> {
    usize::try_from(i).ok().and_then(|i| a.get_mut(i))
}

impl Gpos {
    /// See [`Table::compile_all`]; also how many type 1-6 lookups have no first-subtable table.
    #[cfg(test)]
    pub(crate) fn compile_all_lookups(&self) -> (usize, i64, usize) {
        let (n, left) = self.compile_all(compile);
        let missing = (0..n as u32)
            .filter(|&i| {
                self.lookup_ref(i, compile).is_some_and(|l| {
                    (1..=6).contains(&l.ty) && !l.subs.is_empty() && l.first_sub.is_none()
                })
            })
            .count();
        (n, left, missing)
    }

    /// Lookup `index`'s per-glyph first-subtable table (types 1-6): `NO_SUB` (u16::MAX) or past
    /// its end means no subtable covers the glyph, so applying the lookup there does nothing.
    pub fn first_sub(&self, index: u32) -> Option<&[u16]> {
        self.lookup_ref(index, compile)?.first_sub.as_deref()
    }

    /// Lookup `index`'s type (extension resolved) and subtable count, as the application sees it
    /// (incremental placement takes only single and pair adjustment). None when the
    /// compiled lookup is not cached.
    pub fn lookup_info(&self, index: u32) -> Option<(u16, usize)> {
        self.lookup_ref(index, compile)
            .map(|l| (l.ty, l.subs.len()))
    }

    /// `OpenType_apply_GPOS_lookup`: positions at `glyph_index`; returns how many glyphs the
    /// caller advances by.
    pub fn apply_lookup(
        &self,
        run: &GposRun,
        advance: &mut [i32],
        lookup_index: u32,
        glyph_index: u32,
        goffset: &mut [GOFFSET],
    ) -> u32 {
        self.apply(
            run,
            advance,
            lookup_index,
            i64::from(glyph_index),
            goffset,
            0,
        )
    }

    fn apply(
        &self,
        run: &GposRun,
        advance: &mut [i32],
        lookup_index: u32,
        gi: i64,
        goffset: &mut [GOFFSET],
        depth: u32,
    ) -> u32 {
        if depth > MAX_DEPTH {
            // Wine recurses without bound (a cyclic lookup overflows its stack)
            note_exhausted(EXHAUSTED_STEPS);
            return 1;
        }
        if !take_op() {
            return 1;
        }
        let rd = self.rd();
        let m = &run.metrics;
        let a = run.analysis;
        let rtl = a.fRTL() != 0;
        let logical = a.fLogicalOrder() != 0;
        self.with_lookup(lookup_index, compile, |l| {
            if let Some(t) = &l.first_sub
                && t.get(usize::from(run.g(gi))).copied().unwrap_or(NO_SUB) == NO_SUB
            {
                return 1;
            }
            // the subtable scan below is charged too
            if l.subs.len() > SCANS_PER_OP && !take_ops(l.subs.len() / SCANS_PER_OP) {
                return 1;
            }
            match l.ty {
                1 => {
                    let (mut adj, mut adv) = (Pt::default(), Pt::default());
                    self.single(rd, l, run, gi, &mut adj, &mut adv);
                    if adj != Pt::default() {
                        let (x, y) = m.to_device(adj.x, adj.y);
                        if let Some(o) = at_mut(goffset, gi) {
                            o.du += wround(x);
                            o.dv += wround(y);
                        }
                    }
                    if adv != Pt::default() {
                        let (x, _) = m.to_device(adv.x, adv.y);
                        if let Some(o) = at_mut(advance, gi) {
                            *o += wround(x);
                        }
                    }
                }
                2 => {
                    let (mut adj, mut adv) = ([Pt::default(); 2], [Pt::default(); 2]);
                    let wd = run.write_dir();
                    let sign = if rtl && logical { -1 } else { 1 };
                    let next = self.pair(rd, l, run, gi, &mut adj, &mut adv);
                    for (k, idx) in [(0, gi), (1, gi + wd)] {
                        if adj[k] != Pt::default() {
                            let (x, y) = m.to_device(adj[k].x, adj[k].y);
                            if let Some(o) = at_mut(goffset, idx) {
                                o.du += wround(x) * sign;
                                o.dv += wround(y);
                            }
                        }
                        if adv[k] != Pt::default() {
                            let (x, _) = m.to_device(adv[k].x, adv[k].y);
                            if let Some(o) = at_mut(advance, idx) {
                                *o += wround(x);
                            }
                        }
                    }
                    return next;
                }
                3 => {
                    let wd = run.write_dir();
                    let p = self.cursive(rd, l, run, gi);
                    if p != Pt::default() {
                        let (_, y) = m.to_device(p.x, p.y);
                        let next_dv = at(goffset, gi + wd).dv;
                        if let Some(o) = at_mut(goffset, gi) {
                            o.dv = wround(y) + next_dv;
                        }
                    }
                }
                4 => {
                    let mut p = Pt::default();
                    let base_index = self.mark_to_base(rd, l, run, gi, &mut p);
                    if base_index != -1 {
                        let (mut x, y) = m.to_device(p.x, p.y);
                        let base_adv = at(advance, base_index);
                        if let Some(o) = at_mut(goffset, gi) {
                            if !rtl {
                                o.du = wround(x) - base_adv;
                            } else {
                                if logical {
                                    x *= -1.0;
                                }
                                o.du = wround(x);
                            }
                            o.dv = wround(y);
                        }
                    }
                }
                5 => {
                    let mut p = Pt::default();
                    self.mark_to_lig(rd, l, run, gi, &mut p);
                    if p != Pt::default() {
                        let (x, y) = m.to_device(p.x, p.y);
                        let prev_adv = at(advance, gi - 1);
                        if let Some(o) = at_mut(goffset, gi) {
                            o.du = wround(x) - prev_adv;
                            o.dv = wround(y);
                        }
                    }
                }
                6 => {
                    let mut p = Pt::default();
                    let wd = run.write_dir();
                    if self.mark_to_mark(rd, l, run, gi, &mut p) {
                        let (mut x, y) = m.to_device(p.x, p.y);
                        if rtl && logical {
                            x *= -1.0;
                        }
                        let prev = at(goffset, gi - wd);
                        if let Some(o) = at_mut(goffset, gi) {
                            o.du = wround(x) + prev.du;
                            o.dv = wround(y) + prev.dv;
                        }
                    }
                }
                7 => return self.context(rd, l, run, advance, gi, goffset, depth),
                8 => return self.chain(rd, l, run, advance, gi, goffset, depth),
                _ => {}
            }
            1
        })
    }

    fn single(&self, rd: Rd, l: &GposLookup, run: &GposRun, gi: i64, adj: &mut Pt, adv: &mut Pt) {
        let glyph = run.g(gi);
        for s in l.subs.iter() {
            match s {
                Sub::Single1 { base, cov } => {
                    if cov.covers(glyph) {
                        add_value_record(
                            rd,
                            *base,
                            base + 6,
                            rd.u16(base + 4),
                            run.ppem(),
                            adj,
                            adv,
                        );
                    }
                }
                Sub::Single2 { base, cov } => {
                    let index = cov.index(glyph);
                    if index != -1 {
                        let fmt = rd.u16(base + 4);
                        let rec = base + 8 + 2 * vr_size(fmt) * i64::from(index);
                        add_value_record(rd, *base, rec, fmt, run.ppem(), adj, adv);
                    }
                }
                _ => {}
            }
        }
    }

    fn pair(
        &self,
        rd: Rd,
        l: &GposLookup,
        run: &GposRun,
        gi: i64,
        adj: &mut [Pt; 2],
        adv: &mut [Pt; 2],
    ) -> u32 {
        let wd = run.write_dir();
        let g2i = gi + wd;
        if g2i < 0 || g2i >= i64::from(run.glyph_count) {
            return 1;
        }
        let (first, second) = (run.g(gi), run.g(g2i));
        let ppem = run.ppem();
        let apply =
            |base: i64, f1: u16, f2: u16, rec: i64, adj: &mut [Pt; 2], adv: &mut [Pt; 2]| {
                let [a0, a1] = adj;
                let [v0, v1] = adv;
                if f1 != 0 {
                    add_value_record(rd, base, rec, f1, ppem, a0, v0);
                }
                if f2 != 0 {
                    add_value_record(rd, base, rec + 2 * vr_size(f1), f2, ppem, a1, v1);
                }
                if f2 != 0 { 2 } else { 1 }
            };
        // subtables before the first one covering `first` cannot match (same result as Wine's
        // scan over all of them)
        let start = match &l.first_sub {
            Some(t) => match t.get(usize::from(first)).copied().unwrap_or(NO_SUB) {
                NO_SUB => return 1,
                k => usize::from(k),
            },
            None => 0,
        };
        for s in l.subs[start..].iter() {
            match s {
                Sub::Pair1 {
                    base,
                    cov,
                    f1,
                    f2,
                    sets,
                    set_count,
                } => {
                    let index = cov.index(first);
                    if index != -1 && index < i32::from(*set_count) {
                        let Some(set) = sets.get(index as usize) else {
                            continue;
                        };
                        if let Ok(k) = set.binary_search_by_key(&second, |e| e.0) {
                            return apply(*base, *f1, *f2, set[k].1, adj, adv);
                        }
                    }
                }
                Sub::Pair2 {
                    base,
                    cov,
                    f1,
                    f2,
                    cd1,
                    cd2,
                } if cov.covers(first) => {
                    let (c1, c2) = (i64::from(cd1.class(first)), i64::from(cd2.class(second)));
                    let (n1, n2) = (i64::from(rd.u16(base + 12)), i64::from(rd.u16(base + 14)));
                    if c1 < n1 && c2 < n2 {
                        let rec = base + 16 + 2 * (c1 * n2 + c2) * (vr_size(*f1) + vr_size(*f2));
                        return apply(*base, *f1, *f2, rec, adj, adv);
                    }
                }
                _ => {}
            }
        }
        1
    }

    fn cursive(&self, rd: Rd, l: &GposLookup, run: &GposRun, gi: i64) -> Pt {
        let wd = run.write_dir();
        let g2i = gi + wd;
        if g2i < 0 || g2i >= i64::from(run.glyph_count) {
            return Pt::default();
        }
        for s in l.subs.iter() {
            let Sub::Cursive { base, cov } = s else {
                continue;
            };
            let ix = cov.index(run.g(gi));
            if ix != -1 && rd.u16(base + 6 + 4 * i64::from(ix) + 2) != 0 {
                let ie = cov.index(run.g(g2i));
                if ie != -1 && rd.u16(base + 6 + 4 * i64::from(ie)) != 0 {
                    let exit = anchor(
                        rd,
                        base + i64::from(rd.u16(base + 6 + 4 * i64::from(ix) + 2)),
                        run.ppem(),
                    );
                    let entry = anchor(
                        rd,
                        base + i64::from(rd.u16(base + 6 + 4 * i64::from(ie))),
                        run.ppem(),
                    );
                    return Pt {
                        x: entry.x - exit.x,
                        y: entry.y - exit.y,
                    };
                }
            }
        }
        Pt::default()
    }

    /// The mark record of `mark_index` in the MarkArray at `ma`: (class, anchor), or None when
    /// the index exceeds MarkCount (Wine's off-by-one `>` kept).
    fn mark_record(rd: Rd, ma: i64, mark_index: i32, ppem: u16) -> Option<(i64, Pt)> {
        if mark_index > i32::from(rd.u16(ma)) {
            return None;
        }
        let mr = ma + 2 + 4 * i64::from(mark_index);
        Some((
            i64::from(rd.u16(mr)),
            anchor(rd, ma + i64::from(rd.u16(mr + 2)), ppem),
        ))
    }

    fn mark_to_base(&self, rd: Rd, l: &GposLookup, run: &GposRun, gi: i64, p: &mut Pt) -> i64 {
        let wd = run.write_dir();
        let mut rc = -1;
        for s in l.subs.iter() {
            let Sub::Mark { base, c1, c2 } = s else {
                continue;
            };
            let mark_index = c1.index(run.g(gi));
            if mark_index == -1 {
                continue;
            }
            let mut bg = gi - wd;
            if let Some(cd) = run.gdef_classes {
                while cd.class(run.g(bg)) == 3 && bg > 0 && bg < i64::from(run.glyph_count) {
                    bg -= wd;
                }
            }
            let base_index = c2.index(run.g(bg));
            if base_index == -1 {
                continue;
            }
            let class_count = i64::from(rd.u16(base + 6));
            let ma = base + i64::from(rd.u16(base + 8));
            let Some((mark_class, mark_pt)) = Self::mark_record(rd, ma, mark_index, run.ppem())
            else {
                return -1;
            };
            let ba = base + i64::from(rd.u16(base + 10));
            let br = ba + 2 + class_count * 2 * i64::from(base_index);
            let base_pt = anchor(rd, ba + i64::from(rd.u16(br + 2 * mark_class)), run.ppem());
            p.x += base_pt.x - mark_pt.x;
            p.y += base_pt.y - mark_pt.y;
            rc = bg;
        }
        rc
    }

    fn mark_to_lig(&self, rd: Rd, l: &GposLookup, run: &GposRun, gi: i64, p: &mut Pt) {
        let wd = run.write_dir();
        for s in l.subs.iter() {
            let Sub::Mark { base, c1, c2 } = s else {
                continue;
            };
            let mark_index = c1.index(run.g(gi));
            if mark_index == -1 {
                continue;
            }
            let lig_index = c2.index(run.g(gi - wd));
            if lig_index == -1 {
                continue;
            }
            let class_count = i64::from(rd.u16(base + 6));
            let ma = base + i64::from(rd.u16(base + 8));
            let Some((_, mark_pt)) = Self::mark_record(rd, ma, mark_index, run.ppem()) else {
                return;
            };
            let la = base + i64::from(rd.u16(base + 10));
            if lig_index > i32::from(rd.u16(la)) {
                return;
            }
            let lt = la + i64::from(rd.u16(la + 2 + 2 * i64::from(lig_index)));
            let component_count = i64::from(rd.u16(lt));
            // Wine takes the first non-zero anchor of any component and class
            let mut offset = 0;
            // (component, class) in row order is one flat array; past the table's end every
            // read is 0, so the scan stops there (Wine's reads on through up to 65535^2 zeros)
            let total = usize::try_from(component_count * class_count).unwrap_or(0);
            let total = rd.fit(lt + 2, total, 2);
            let mut read = 0;
            for e in 0..total {
                read += 1;
                offset = rd.u16(lt + 2 + 2 * e as i64);
                if offset != 0 {
                    break;
                }
            }
            if read > SCANS_PER_OP {
                take_ops(read / SCANS_PER_OP);
            }
            if offset == 0 {
                return;
            }
            let lig_pt = anchor(rd, lt + i64::from(offset), run.ppem());
            p.x += lig_pt.x - mark_pt.x;
            p.y += lig_pt.y - mark_pt.y;
        }
    }

    fn mark_to_mark(&self, rd: Rd, l: &GposLookup, run: &GposRun, gi: i64, p: &mut Pt) -> bool {
        let wd = run.write_dir();
        let mut rc = false;
        for s in l.subs.iter() {
            let Sub::Mark { base, c1, c2 } = s else {
                continue;
            };
            let mark_index = c1.index(run.g(gi));
            if mark_index == -1 {
                continue;
            }
            let mark2_index = c2.index(run.g(gi - wd));
            if mark2_index == -1 {
                continue;
            }
            let class_count = i64::from(rd.u16(base + 6));
            let ma = base + i64::from(rd.u16(base + 8));
            let Some((mark_class, mark_pt)) = Self::mark_record(rd, ma, mark_index, run.ppem())
            else {
                return false;
            };
            let m2a = base + i64::from(rd.u16(base + 10));
            let m2r = m2a + 2 + class_count * 2 * i64::from(mark2_index);
            let m2_pt = anchor(
                rd,
                m2a + i64::from(rd.u16(m2r + 2 * mark_class)),
                run.ppem(),
            );
            p.x += m2_pt.x - mark_pt.x;
            p.y += m2_pt.y - mark_pt.y;
            rc = true;
        }
        rc
    }

    #[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
    fn records(
        &self,
        rd: Rd,
        run: &GposRun,
        advance: &mut [i32],
        recs: i64,
        n: i64,
        gi: i64,
        goffset: &mut [GOFFSET],
        depth: u32,
    ) {
        let wd = run.write_dir();
        let n = rd.fit(recs, usize::try_from(n).unwrap_or(0), 4) as i64;
        // records are charged whether they apply or not
        if n > SCANS_PER_OP as i64 && !take_ops(n as usize / SCANS_PER_OP) {
            return;
        }
        for k in 0..n {
            let seq = i64::from(rd.u16(recs + 4 * k));
            let lookup = rd.u16(recs + 4 * k + 2);
            let g = gi + wd * seq;
            if g < 0 || g >= i64::from(run.glyph_count) {
                continue;
            }
            self.apply(run, advance, u32::from(lookup), g, goffset, depth + 1);
        }
    }

    #[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
    fn context(
        &self,
        rd: Rd,
        l: &GposLookup,
        run: &GposRun,
        advance: &mut [i32],
        gi: i64,
        goffset: &mut [GOFFSET],
        depth: u32,
    ) -> u32 {
        let wd = run.write_dir();
        for s in l.subs.iter() {
            let Sub::Context2 { base, cov, cd } = s else {
                continue;
            };
            let glyph = run.g(gi);
            if !cov.covers(glyph) {
                continue;
            }
            let off = rd.u16(base + 8 + 2 * i64::from(cd.class(glyph)));
            if off == 0 {
                continue;
            }
            let pcs = base + i64::from(off);
            for k in 0..i64::from(rd.u16(pcs)) {
                if k % SCANS_PER_OP as i64 == SCANS_PER_OP as i64 - 1 && !take_op() {
                    return 1;
                }
                let pr = pcs + i64::from(rd.u16(pcs + 2 + 2 * k));
                let gc = i64::from(rd.u16(pr));
                let last = gi + wd * (gc - 1);
                if last < 0 || last >= i64::from(run.glyph_count) {
                    continue;
                }
                if !(0..gc - 1)
                    .all(|m| cd.class(run.g(gi + wd * (m + 1))) == rd.u16(pr + 4 + 2 * m))
                {
                    continue;
                }
                let recs = pr + 4 + 2 * (gc - 1);
                self.records(
                    rd,
                    run,
                    advance,
                    recs,
                    i64::from(rd.u16(pr + 2)),
                    gi,
                    goffset,
                    depth,
                );
                return 1;
            }
        }
        1
    }

    #[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
    fn chain(
        &self,
        rd: Rd,
        l: &GposLookup,
        run: &GposRun,
        advance: &mut [i32],
        gi: i64,
        goffset: &mut [GOFFSET],
        depth: u32,
    ) -> u32 {
        let wd = run.write_dir();
        let (dl, db) = (wd, -wd);
        let inside = |k: i64| k >= 0 && k < i64::from(run.glyph_count);
        for s in l.subs.iter() {
            let Sub::Chain3 { bt, inp, la, recs } = s else {
                continue;
            };
            let (bc, ic, lc) = (bt.len() as i64, inp.len() as i64, la.len() as i64);
            if !inside(gi + db * bc)
                || !inside(gi + wd * (ic - 1))
                || !inside(gi + dl * (ic + lc - 1))
            {
                continue;
            }
            let ok = bt
                .iter()
                .zip(1..)
                .all(|(c, k)| c.covers(run.g(gi + db * k)))
                && inp
                    .iter()
                    .zip(0..)
                    .all(|(c, k)| c.covers(run.g(gi + wd * k)))
                && la
                    .iter()
                    .zip(0..)
                    .all(|(c, k)| c.covers(run.g(gi + dl * (ic + k))));
            if !ok {
                continue;
            }
            let n = i64::from(rd.u16(*recs));
            if n == 0 {
                return 1;
            }
            self.records(rd, run, advance, recs + 2, n, gi, goffset, depth);
            return (ic + lc) as u32;
        }
        1
    }
}

#[cfg(test)]
pub(crate) fn test_device_value(rd: Rd, dt: i64, ppem: u16) -> i32 {
    device_value(rd, dt, ppem)
}
