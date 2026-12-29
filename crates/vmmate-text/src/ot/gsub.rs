// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10_internal.h
//   Copyright 2010 CodeWeavers, Aric Stewart
//! GSUB: Wine's `GSUB_apply_lookup` and the per-type appliers, over compiled lookups.
//!
//! Semantics follow opentype.c step for step (write direction, the returned next index, the
//! `GSUB_E_NOGLYPH` convention, Wine's unchecked format fall-throughs); coverage and class
//! lookups are compiled, everything else is read from the table in place. Glyph reads outside
//! the caller's buffer read 0 and writes there are dropped (Wine would overrun the buffer).

use super::layout::{
    ClassDef, Coverage, EXHAUSTED_BUFFER, EXHAUSTED_STEPS, Rd, SCANS_PER_OP, note_exhausted,
    take_op, take_ops,
};
use super::table::Table;

/// `GSUB_E_NOGLYPH`
pub const GSUB_E_NOGLYPH: i32 = -10;
/// `GSUB_E_NOFEATURE`
pub const GSUB_E_NOFEATURE: i32 = -20;

const EXT: u16 = 7;
/// Nesting bound for contextual lookups calling lookups (Wine recurses without a bound).
const MAX_DEPTH: u32 = 32;

pub(crate) struct GsubLookup {
    ty: u16,
    subs: Box<[Sub]>,
}

enum Sub {
    Single1 {
        cov: Coverage,
        delta: u16,
    },
    Single2 {
        base: i64,
        cov: Coverage,
    },
    /// Multiple, alternate and ligature substitution (Wine checks no format).
    Covered {
        base: i64,
        cov: Coverage,
    },
    Context1 {
        base: i64,
        cov: Coverage,
    },
    Context2 {
        base: i64,
        cov: Coverage,
        cd: ClassDef,
    },
    Chain2 {
        base: i64,
        cov: Coverage,
        bt: ClassDef,
        inp: ClassDef,
        la: ClassDef,
    },
    Chain3 {
        bt: Box<[Coverage]>,
        inp: Box<[Coverage]>,
        la: Box<[Coverage]>,
        subst: i64,
    },
    Skip,
}

pub(crate) type Gsub = Table<GsubLookup>;

fn compile(t: &Gsub, look: i64) -> GsubLookup {
    let rd = t.rd();
    let ty = t.lookup_type(look, EXT);
    let b = &t.budget;
    let sh = &t.shared;
    let cov = |base: i64, at: i64| sh.coverage(rd, base + i64::from(rd.u16(base + at)), b);
    let cd = |base: i64, at: i64| sh.class_def(rd, base + i64::from(rd.u16(base + at)), b);
    // compile work is charged to the call that compiles (the lookup is compiled once)
    take_ops(usize::from(rd.u16(look + 4)) / SCANS_PER_OP);
    let subs = t
        .subtables(look, EXT)
        // every subtable is charged to the table's compile allowance, a skipped one too (its
        // reads): once that is spent the lookup keeps the subtables compiled so far (lane
        // WX-1e: 65535 lookups of 65535 subtables of empty coverages compiled for free)
        .map_while(|base| b.take(size_of::<Sub>()).then_some(base))
        .map(|base| match (ty, rd.u16(base)) {
            (1, 1) => Sub::Single1 {
                cov: cov(base, 2),
                delta: rd.u16(base + 4),
            },
            (1, _) => Sub::Single2 {
                base,
                cov: cov(base, 2),
            },
            (2..=4, _) => Sub::Covered {
                base,
                cov: cov(base, 2),
            },
            (5, 1) => Sub::Context1 {
                base,
                cov: cov(base, 2),
            },
            (5, 2) => Sub::Context2 {
                base,
                cov: cov(base, 2),
                cd: cd(base, 4),
            },
            (6, 2) => Sub::Chain2 {
                base,
                cov: cov(base, 2),
                bt: cd(base, 4),
                inp: cd(base, 6),
                la: cd(base, 8),
            },
            (6, 3) => match chain3_covs(rd, base, &cov) {
                Some((bt, inp, la, subst)) => Sub::Chain3 { bt, inp, la, subst },
                None => Sub::Skip,
            },
            _ => Sub::Skip,
        })
        // a subtable of a format Wine does not apply never matches: dropping it keeps every
        // result and keeps a malformed lookup of 65535 such subtables from costing a scan of
        // them at every glyph (WX-1d: fuzz iteration 16935, 12.7 s for 63 characters)
        .filter(|s| !matches!(s, Sub::Skip))
        .collect();
    GsubLookup { ty, subs }
}

/// The three coverage arrays of a chaining context format 3 subtable at `base` (GSUB type 6,
/// GPOS type 8: same layout) and the offset of the records after them; None when the subtable
/// can never match: an array runs past the table (its offsets there read 0, the subtable's own
/// format 3 word, a coverage of no format) or one of its coverages covers nothing. Counts are
/// thus bounded by the table, not by the declared WORDs.
#[allow(clippy::type_complexity, reason = "the three arrays and an offset")]
pub(super) fn chain3_covs(
    rd: Rd,
    base: i64,
    cov: &dyn Fn(i64, i64) -> Coverage,
) -> Option<(Box<[Coverage]>, Box<[Coverage]>, Box<[Coverage]>, i64)> {
    let count = |at: i64| -> Option<i64> {
        let n = usize::from(rd.u16(at));
        (rd.fit(at + 2, n, 2) == n).then_some(n as i64)
    };
    let bc = count(base + 2)?;
    let input = base + 4 + 2 * bc;
    let ic = count(input)?;
    let la = input + 2 + 2 * ic;
    let lc = count(la)?;
    let covs = |at: i64, n: i64| -> Option<Box<[Coverage]>> {
        (0..n)
            .map(|k| Some(cov(base, at - base + 2 * k)).filter(|c| !c.is_empty()))
            .collect()
    };
    Some((
        covs(base + 4, bc)?,
        covs(input + 2, ic)?,
        covs(la + 2, lc)?,
        la + 2 + 2 * lc,
    ))
}

/// Charges one operation per [`SCANS_PER_OP`] rules a subtable tries (`k` counts them from
/// 0); true once the budget is spent.
#[inline]
fn rule_spent(k: i64) -> bool {
    k % SCANS_PER_OP as i64 == SCANS_PER_OP as i64 - 1 && !take_op()
}

/// The glyph buffer as Wine's `WORD *glyphs`: reads past the caller's array give 0, writes
/// there are dropped.
struct Glyphs<'a>(&'a mut [u16]);

impl Glyphs<'_> {
    #[inline]
    fn get(&self, i: i64) -> u16 {
        usize::try_from(i)
            .ok()
            .and_then(|i| self.0.get(i).copied())
            .unwrap_or(0)
    }
    #[inline]
    fn len(&self) -> i64 {
        self.0.len() as i64
    }
    #[inline]
    fn set(&mut self, i: i64, v: u16) {
        if let Some(g) = usize::try_from(i).ok().and_then(|i| self.0.get_mut(i)) {
            *g = v;
        }
    }
}

impl Gsub {
    /// See [`Table::compile_all`].
    #[cfg(test)]
    pub(crate) fn compile_all_lookups(&self) -> (usize, i64) {
        self.compile_all(compile)
    }

    /// `OpenType_apply_GSUB_lookup`: applies lookup `lookup_index` at `glyph_index`; returns the
    /// next glyph index or [`GSUB_E_NOGLYPH`].
    pub fn apply_lookup(
        &self,
        lookup_index: u32,
        glyphs: &mut [u16],
        glyph_index: i32,
        write_dir: i32,
        glyph_count: &mut i32,
    ) -> i32 {
        self.apply(
            lookup_index,
            &mut Glyphs(glyphs),
            i64::from(glyph_index),
            i64::from(write_dir),
            glyph_count,
            0,
        )
    }

    fn apply(
        &self,
        lookup_index: u32,
        g: &mut Glyphs,
        gi: i64,
        wd: i64,
        count: &mut i32,
        depth: u32,
    ) -> i32 {
        if depth > MAX_DEPTH {
            // Wine recurses without bound (a cyclic lookup overflows its stack)
            note_exhausted(EXHAUSTED_STEPS);
            return GSUB_E_NOGLYPH;
        }
        if !take_op() {
            return GSUB_E_NOGLYPH;
        }
        self.with_lookup(lookup_index, compile, |l| match l.ty {
            // the subtable scan below is charged too
            _ if l.subs.len() > SCANS_PER_OP && !take_ops(l.subs.len() / SCANS_PER_OP) => {
                GSUB_E_NOGLYPH
            }
            1 => self.single(l, g, gi, wd),
            2 => self.multiple(l, g, gi, wd, count),
            3 => self.alternate(l, g, gi, wd),
            4 => self.ligature(l, g, gi, wd, count),
            5 => self.context(l, g, gi, wd, count, depth),
            6 => self.chain(l, g, gi, wd, count, depth),
            _ => GSUB_E_NOGLYPH,
        })
    }

    fn single(&self, l: &GsubLookup, g: &mut Glyphs, gi: i64, wd: i64) -> i32 {
        let rd = self.rd();
        let glyph = g.get(gi);
        for s in l.subs.iter() {
            match s {
                Sub::Single1 { cov, delta } => {
                    if cov.covers(glyph) {
                        g.set(gi, glyph.wrapping_add(*delta));
                        return (gi + wd) as i32;
                    }
                }
                Sub::Single2 { base, cov } => {
                    let index = cov.index(glyph);
                    if index != -1 {
                        let sub = rd.u16(base + 6 + 2 * i64::from(index));
                        if glyph == sub {
                            return GSUB_E_NOGLYPH;
                        }
                        g.set(gi, sub);
                        return (gi + wd) as i32;
                    }
                }
                _ => {}
            }
        }
        GSUB_E_NOGLYPH
    }

    fn multiple(&self, l: &GsubLookup, g: &mut Glyphs, gi: i64, wd: i64, count: &mut i32) -> i32 {
        let rd = self.rd();
        for s in l.subs.iter() {
            let Sub::Covered { base, cov } = s else {
                continue;
            };
            let index = cov.index(g.get(gi));
            if index == -1 {
                continue;
            }
            let seq = base + i64::from(rd.u16(base + 6 + 2 * i64::from(index)));
            let n = i64::from(rd.u16(seq));
            // the caller's buffer bounds the count (Wine writes past it): a sequence that
            // does not fit is not applied
            if i64::from(*count) + (n - 1) > g.len() {
                note_exhausted(EXHAUSTED_BUFFER);
                return GSUB_E_NOGLYPH;
            }
            let mut j = i64::from(*count) + (n - 1);
            while j > gi {
                let v = g.get(j - (n - 1));
                g.set(j, v);
                j -= 1;
            }
            for j in 0..n {
                let v = rd.u16(seq + 2 + 2 * j);
                if wd < 0 {
                    g.set(gi + (n - 1) - j, v)
                } else {
                    g.set(gi + j, v)
                }
            }
            *count += (n - 1) as i32;
            return if wd > 0 {
                (gi + n) as i32
            } else {
                (gi - 1) as i32
            };
        }
        GSUB_E_NOGLYPH
    }

    fn alternate(&self, l: &GsubLookup, g: &mut Glyphs, gi: i64, wd: i64) -> i32 {
        let rd = self.rd();
        let glyph = g.get(gi);
        for s in l.subs.iter() {
            let Sub::Covered { base, cov } = s else {
                continue;
            };
            let index = cov.index(glyph);
            if index != -1 {
                let set = base + i64::from(rd.u16(base + 6 + 2 * i64::from(index)));
                let alt = rd.u16(set + 2);
                if glyph == alt {
                    return GSUB_E_NOGLYPH;
                }
                g.set(gi, alt);
                return (gi + wd) as i32;
            }
        }
        GSUB_E_NOGLYPH
    }

    fn ligature(&self, l: &GsubLookup, g: &mut Glyphs, gi: i64, wd: i64, count: &mut i32) -> i32 {
        let rd = self.rd();
        for s in l.subs.iter() {
            let Sub::Covered { base, cov } = s else {
                continue;
            };
            let index = cov.index(g.get(gi));
            if index == -1 {
                continue;
            }
            let ls = base + i64::from(rd.u16(base + 6 + 2 * i64::from(index)));
            for k in 0..i64::from(rd.u16(ls)) {
                if rule_spent(k) {
                    return GSUB_E_NOGLYPH;
                }
                let lig = ls + i64::from(rd.u16(ls + 2 + 2 * k));
                let comp_count = i64::from(rd.u16(lig + 2)) - 1;
                let mut ci = gi + wd;
                let mut m = 0;
                while m < comp_count && ci >= 0 && ci < i64::from(*count) {
                    if rd.u16(lig + 4 + 2 * m) != g.get(ci) {
                        break;
                    }
                    ci += wd;
                    m += 1;
                }
                if m == comp_count {
                    let replace = if wd < 0 { gi - comp_count } else { gi };
                    g.set(replace, rd.u16(lig));
                    if comp_count > 0 {
                        let j = replace + 1;
                        for d in j..i64::from(*count) {
                            let v = g.get(d + comp_count);
                            g.set(d, v);
                        }
                        *count -= comp_count as i32;
                    }
                    return (replace + wd) as i32;
                }
            }
        }
        GSUB_E_NOGLYPH
    }

    /// Applies the (sequence index, lookup index) records at `recs` (`n` of them) for a matched
    /// rule; returns the last result like Wine (`init` when there are none).
    #[allow(clippy::too_many_arguments, reason = "the matcher's state")]
    fn apply_records(
        &self,
        rd: Rd,
        recs: i64,
        n: i64,
        g: &mut Glyphs,
        gi: i64,
        wd: i64,
        count: &mut i32,
        depth: u32,
        init: i32,
    ) -> i32 {
        let mut next = init;
        let n = rd.fit(recs, usize::try_from(n).unwrap_or(0), 4) as i64;
        // records are charged whether they apply or not (out-of-range ones were free)
        if n > SCANS_PER_OP as i64 && !take_ops(n as usize / SCANS_PER_OP) {
            return next;
        }
        for k in 0..n {
            let seq = i64::from(rd.u16(recs + 4 * k));
            let lookup = rd.u16(recs + 4 * k + 2);
            let at = gi + wd * seq;
            if at < 0 || at >= i64::from(*count) {
                continue;
            }
            next = self.apply(u32::from(lookup), g, at, wd, count, depth + 1);
        }
        next
    }

    fn context(
        &self,
        l: &GsubLookup,
        g: &mut Glyphs,
        gi: i64,
        wd: i64,
        count: &mut i32,
        depth: u32,
    ) -> i32 {
        let rd = self.rd();
        for s in l.subs.iter() {
            let (base, cov, cd) = match s {
                Sub::Context1 { base, cov } => (*base, cov, None),
                Sub::Context2 { base, cov, cd } => (*base, cov, Some(cd)),
                _ => continue,
            };
            let index = cov.index(g.get(gi));
            if index == -1 {
                continue;
            }
            let set = match cd {
                None => base + i64::from(rd.u16(base + 6 + 2 * i64::from(index))),
                Some(cd) => {
                    let off = rd.u16(base + 8 + 2 * i64::from(cd.class(g.get(gi))));
                    if off == 0 {
                        continue;
                    }
                    base + i64::from(off)
                }
            };
            for k in 0..i64::from(rd.u16(set)) {
                if rule_spent(k) {
                    return GSUB_E_NOGLYPH;
                }
                let r = set + i64::from(rd.u16(set + 2 + 2 * k));
                let gc = i64::from(rd.u16(r));
                let last = gi + wd * (gc - 1);
                if last < 0 || last >= i64::from(*count) {
                    continue;
                }
                let matched = (0..gc - 1).all(|m| {
                    let glyph = g.get(gi + wd * (m + 1));
                    let want = rd.u16(r + 4 + 2 * m);
                    match cd {
                        None => glyph == want,
                        Some(cd) => cd.class(glyph) == want,
                    }
                });
                if !matched {
                    continue;
                }
                let recs = r + 4 + 2 * (gc - 1);
                return self.apply_records(
                    rd,
                    recs,
                    i64::from(rd.u16(r + 2)),
                    g,
                    gi,
                    wd,
                    count,
                    depth,
                    gi as i32,
                );
            }
        }
        GSUB_E_NOGLYPH
    }

    fn chain(
        &self,
        l: &GsubLookup,
        g: &mut Glyphs,
        gi: i64,
        wd: i64,
        count: &mut i32,
        depth: u32,
    ) -> i32 {
        let rd = self.rd();
        let (dl, db) = (wd, -wd);
        let inside = |k: i64, count: i32| k >= 0 && k < i64::from(count);
        for s in l.subs.iter() {
            match s {
                Sub::Chain2 {
                    base,
                    cov,
                    bt,
                    inp,
                    la,
                } => {
                    let glyph = g.get(gi);
                    if !cov.covers(glyph) {
                        continue;
                    }
                    let off = rd.u16(base + 12 + 2 * i64::from(inp.class(glyph)));
                    if off == 0 {
                        continue;
                    }
                    let csc = base + i64::from(off);
                    for i in 0..i64::from(rd.u16(csc)) {
                        if rule_spent(i) {
                            return GSUB_E_NOGLYPH;
                        }
                        let r = csc + i64::from(rd.u16(csc + 2 + 2 * i));
                        let bc = i64::from(rd.u16(r));
                        if !inside(gi + db * bc, *count) {
                            continue;
                        }
                        let input = r + 2 + 2 * bc;
                        let ic = i64::from(rd.u16(input).wrapping_sub(1));
                        if !inside(gi + wd * ic, *count) {
                            continue;
                        }
                        let lap = input + 2 + 2 * ic;
                        let lc = i64::from(rd.u16(lap));
                        if !inside(gi + dl * (ic + lc), *count) {
                            continue;
                        }
                        let ok = (0..bc)
                            .all(|k| rd.u16(r + 2 + 2 * k) == bt.class(g.get(gi + db * (k + 1))))
                            && (0..ic).all(|k| {
                                rd.u16(input + 2 + 2 * k) == inp.class(g.get(gi + wd * (k + 1)))
                            })
                            && (0..lc).all(|k| {
                                rd.u16(lap + 2 + 2 * k) == la.class(g.get(gi + dl * (ic + k + 1)))
                            });
                        if !ok {
                            continue;
                        }
                        let subst = lap + 2 + 2 * lc;
                        return self.apply_records(
                            rd,
                            subst + 2,
                            i64::from(rd.u16(subst)),
                            g,
                            gi,
                            wd,
                            count,
                            depth,
                            GSUB_E_NOGLYPH,
                        );
                    }
                }
                Sub::Chain3 { bt, inp, la, subst } => {
                    let (bc, ic, lc) = (bt.len() as i64, inp.len() as i64, la.len() as i64);
                    if !inside(gi + db * bc, *count)
                        || !inside(gi + wd * (ic - 1), *count)
                        || !inside(gi + dl * (ic + lc - 1), *count)
                    {
                        continue;
                    }
                    let ok = bt
                        .iter()
                        .zip(1..)
                        .all(|(c, k)| c.covers(g.get(gi + db * k)))
                        && inp
                            .iter()
                            .zip(0..)
                            .all(|(c, k)| c.covers(g.get(gi + wd * k)))
                        && la
                            .iter()
                            .zip(0..)
                            .all(|(c, k)| c.covers(g.get(gi + dl * (ic + k))));
                    if !ok {
                        continue;
                    }
                    return self.apply_records(
                        rd,
                        subst + 2,
                        i64::from(rd.u16(*subst)),
                        g,
                        gi,
                        wd,
                        count,
                        depth,
                        GSUB_E_NOGLYPH,
                    );
                }
                _ => {}
            }
        }
        GSUB_E_NOGLYPH
    }
}
