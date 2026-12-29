// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
//! Bounds-safe big-endian reading and the compiled OpenType common tables (Coverage, ClassDef).
//!
//! Wine reads the raw tables through C structure pointers, so a malformed or truncated table
//! reads whatever lies next to it. Here every read outside the table yields 0 and arrays are
//! clamped to the table's end; within the table the same bytes are read as in Wine (including
//! Wine's habit of indexing past a declared count into the following words).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// A view of one table with reads that never leave it (0 outside).
#[derive(Clone, Copy)]
pub(crate) struct Rd<'a>(pub &'a [u8]);

impl Rd<'_> {
    #[inline]
    fn bytes<const N: usize>(&self, off: i64) -> Option<[u8; N]> {
        let o = usize::try_from(off).ok()?;
        let s = self.0.get(o..o.checked_add(N)?)?;
        let mut b = [0u8; N];
        b.copy_from_slice(s);
        Some(b)
    }
    /// Big-endian WORD at `off` (`GET_BE_WORD`).
    #[inline]
    pub fn u16(&self, off: i64) -> u16 {
        self.bytes::<2>(off).map_or(0, u16::from_be_bytes)
    }
    /// Big-endian WORD read as a signed `short`.
    #[inline]
    pub fn i16(&self, off: i64) -> i16 {
        self.u16(off) as i16
    }
    /// Big-endian DWORD.
    #[inline]
    pub fn u32(&self, off: i64) -> u32 {
        self.bytes::<4>(off).map_or(0, u32::from_be_bytes)
    }
    /// A WORD in host (little-endian) order: Wine reads `DeltaValue[]` without byte swapping.
    #[inline]
    pub fn u16_host(&self, off: i64) -> u16 {
        self.bytes::<2>(off).map_or(0, u16::from_le_bytes)
    }
    /// Four tag bytes packed like `MS_MAKE_TAG`.
    #[inline]
    pub fn tag(&self, off: i64) -> u32 {
        self.bytes::<4>(off).map_or(0, u32::from_le_bytes)
    }
    /// How many `elem`-byte elements starting at `off` lie inside the table (at most `count`).
    #[inline]
    pub fn fit(&self, off: i64, count: usize, elem: usize) -> usize {
        let Ok(o) = usize::try_from(off) else {
            return 0;
        };
        if o >= self.0.len() {
            return 0;
        }
        count.min((self.0.len() - o) / elem)
    }
}

/// Bounds what one table may compile into (malformed fonts can point many offsets at one large
/// subtable, or declare 65535 subtables per lookup): every compiled subtable, Coverage,
/// ClassDef, PairSet and lookup cache is charged in bytes. Exhaustion compiles further tables
/// as empty (they match nothing). Real fonts compile to a small multiple of their size, far
/// under the allowance; the GPOS first-subtable shortcuts (which never change a result) may
/// only use the allowance's upper half ([`Budget::take_spare`]) so they cannot starve the
/// tables results depend on. `work` bounds the enumeration those shortcuts do, per table.
pub(crate) struct Budget {
    bytes: AtomicI64,
    reserve: i64,
    work: AtomicI64,
    /// Set once a [`Budget::take`] was refused: something of the table compiled as empty or
    /// short, so results of lookups in the table may differ from Wine's (every
    /// later call using the table declines to Wine, see [`EXHAUSTED_COMPILE`]).
    spent: std::sync::atomic::AtomicBool,
}

thread_local! {
    /// Bytes this thread's [`Budget::take`]s took (any budget): what a compile cost, for the
    /// refund when it is thrown away ([`Shared`]).
    static TAKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Runs `f`, returning its result and the bytes its [`Budget::take`]s took on this thread.
fn charged<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = TAKEN.with(std::cell::Cell::get);
    let r = f();
    (r, TAKEN.with(std::cell::Cell::get).wrapping_sub(before))
}

/// Compiled bytes allowed per table byte, plus a fixed allowance.
const BYTES_PER_TABLE_BYTE: i64 = 32;
const BYTES_FIXED: i64 = 1 << 20;
/// Coverage entries the first-subtable shortcuts may enumerate per table (it was
/// 2^22 per lookup, 2.7e11 steps over 65535 lookups).
const WORK_FIXED: i64 = 1 << 22;
const WORK_PER_TABLE_BYTE: i64 = 16;

impl Budget {
    pub fn new(table_len: usize) -> Self {
        let len = i64::try_from(table_len).unwrap_or(i64::MAX / 1024);
        let bytes = len.saturating_mul(BYTES_PER_TABLE_BYTE) + BYTES_FIXED;
        Self {
            bytes: AtomicI64::new(bytes),
            reserve: bytes / 2,
            work: AtomicI64::new(len.saturating_mul(WORK_PER_TABLE_BYTE) + WORK_FIXED),
            spent: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn take_from(a: &AtomicI64, n: usize, keep: i64) -> bool {
        let n = i64::try_from(n).unwrap_or(i64::MAX / 2);
        let prev = a.fetch_sub(n, Ordering::Relaxed);
        if prev - n < keep {
            a.fetch_add(n, Ordering::Relaxed);
            return false;
        }
        true
    }
    /// Takes `n` bytes; false (and nothing taken) when the allowance is exhausted.
    pub fn take(&self, n: usize) -> bool {
        if Self::take_from(&self.bytes, n, 0) {
            TAKEN.with(|t| t.set(t.get().wrapping_add(n)));
            return true;
        }
        self.spent.store(true, Ordering::Relaxed);
        note_exhausted(EXHAUSTED_COMPILE);
        false
    }
    /// Whether the allowance ever refused a [`Self::take`] (results may differ from Wine's);
    /// notes [`EXHAUSTED_COMPILE`] for the current call when it did.
    #[inline]
    pub fn check_spent(&self) -> bool {
        let s = self.spent.load(Ordering::Relaxed);
        if s {
            note_exhausted(EXHAUSTED_COMPILE);
        }
        s
    }
    /// Gives back `n` bytes taken for something thrown away (a compile another thread won).
    pub fn refund(&self, n: usize) {
        let n = i64::try_from(n).unwrap_or(0);
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }
    /// Takes `n` bytes for something that never changes a result (a lookup's shortcut table):
    /// refused once the allowance is down to its reserved half.
    pub fn take_spare(&self, n: usize) -> bool {
        Self::take_from(&self.bytes, n, self.reserve)
    }
    /// Takes `n` steps of shortcut enumeration.
    pub fn take_work(&self, n: usize) -> bool {
        Self::take_from(&self.work, n, 0)
    }
    /// Bytes left (tests).
    #[cfg(test)]
    pub fn left(&self) -> i64 {
        self.bytes.load(Ordering::Relaxed)
    }
}

/// The (start, end, value) ranges in table order as sorted disjoint ranges giving, for each
/// glyph, the value of the first range in table order that holds it (Wine's ClassDef format 2
/// scan). A sweep over the starts and ends keeping the lowest table index active.
fn first_holder(r: &[(u16, u16, u16)]) -> Vec<(u16, u16, u16)> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let mut by_start: Vec<(u32, u32, u16, usize)> = r
        .iter()
        .enumerate()
        .filter(|(_, e)| e.0 <= e.1)
        .map(|(i, e)| (u32::from(e.0), u32::from(e.1), e.2, i))
        .collect();
    by_start.sort_unstable_by_key(|e| e.0);
    let mut points: Vec<u32> = by_start.iter().flat_map(|e| [e.0, e.1 + 1]).collect();
    points.sort_unstable();
    points.dedup();
    let mut out: Vec<(u16, u16, u16)> = vec![];
    let mut active: BinaryHeap<Reverse<(usize, u32, u16)>> = BinaryHeap::new();
    let mut next = 0;
    for w in points.windows(2) {
        let (p, q) = (w[0], w[1]);
        while next < by_start.len() && by_start[next].0 <= p {
            let e = by_start[next];
            active.push(Reverse((e.3, e.1, e.2)));
            next += 1;
        }
        while active.peek().is_some_and(|Reverse(t)| t.1 < p) {
            active.pop();
        }
        if let Some(Reverse((_, _, v))) = active.peek() {
            let (s, e) = (p as u16, (q - 1) as u16);
            match out.last_mut() {
                Some(l) if l.2 == *v && u32::from(l.1) + 1 == p => l.1 = e,
                _ => out.push((s, e, *v)),
            }
        }
    }
    out
}

/// The Coverage and ClassDef tables of one GSUB/GPOS table compiled so far, by absolute offset:
/// fonts point many subtables at one table (a mark class shared by every
/// mark-to-base subtable, one ClassDef per kerning lookup's subtables, the same Coverage in
/// each chaining rule), which were compiled and charged once per reference. Clones share the
/// compiled arrays (`Arc`); a compiled table is charged once, plus its cache entry.
#[derive(Default)]
pub(crate) struct Shared {
    cov: Mutex<HashMap<i64, Coverage, OffsetHash>>,
    cd: Mutex<HashMap<i64, ClassDef, OffsetHash>>,
}

/// Offsets are small distinct integers: a multiplicative hash (SipHash cost more than the
/// sharing saved on fonts with little of it).
#[derive(Clone, Copy, Default)]
pub(crate) struct OffsetHash;

impl std::hash::BuildHasher for OffsetHash {
    type Hasher = OffsetHasher;
    fn build_hasher(&self) -> OffsetHasher {
        OffsetHasher(0)
    }
}

pub(crate) struct OffsetHasher(u64);

impl std::hash::Hasher for OffsetHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_i64(&mut self, v: i64) {
        self.0 = (v as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Bench switch: compile every reference again (the pre-WX-1f behaviour).
#[cfg(test)]
pub(crate) static NO_SHARE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Charged per cached table (its map entry).
const SHARED_ENTRY: usize = 48;

impl Shared {
    /// The Coverage at `off`, compiled on first use.
    pub fn coverage(&self, rd: Rd, off: i64, budget: &Budget) -> Coverage {
        #[cfg(test)]
        if NO_SHARE.load(Ordering::Relaxed) {
            return Coverage::parse(rd, off, budget);
        }
        if let Some(c) = self
            .cov
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&off)
        {
            return c.clone();
        }
        // parsed unlocked: threads compiling other lookups of the table do not wait on it
        let (c, cost) = charged(|| Coverage::parse(rd, off, budget));
        let mut m = self.cov.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(won) = m.get(&off) {
            // another thread compiled it meanwhile: share its copy, give this one's bytes back
            budget.refund(cost);
            return won.clone();
        }
        if budget.take(SHARED_ENTRY) {
            m.insert(off, c.clone());
        }
        c
    }

    /// The ClassDef at `off`, compiled on first use.
    pub fn class_def(&self, rd: Rd, off: i64, budget: &Budget) -> ClassDef {
        #[cfg(test)]
        if NO_SHARE.load(Ordering::Relaxed) {
            return ClassDef::parse(rd, off, budget);
        }
        if let Some(c) = self
            .cd
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&off)
        {
            return c.clone();
        }
        // parsed unlocked: threads compiling other lookups of the table do not wait on it
        let (c, cost) = charged(|| ClassDef::parse(rd, off, budget));
        let mut m = self.cd.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(won) = m.get(&off) {
            // another thread compiled it meanwhile: share its copy, give this one's bytes back
            budget.refund(cost);
            return won.clone();
        }
        if budget.take(SHARED_ENTRY) {
            m.insert(off, c.clone());
        }
        c
    }

    /// (Coverage, ClassDef) tables compiled (tests).
    #[cfg(test)]
    pub fn counts(&self) -> (usize, usize) {
        (
            self.cov
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            self.cd.lock().unwrap_or_else(PoisonError::into_inner).len(),
        )
    }
}

/// A compiled Coverage table: `index(glyph)` equals Wine's `GSUB_is_glyph_covered`.
#[derive(Clone, Debug, Default)]
pub(crate) enum Coverage {
    /// Unknown format (or out of budget): nothing is covered.
    #[default]
    None,
    /// Format 1 as (glyph, first index of that glyph), sorted by glyph: Wine's linear scan
    /// returns the first matching index, so duplicates keep their first position.
    Glyphs(Arc<[(u16, u16)]>),
    /// Format 2 as sorted disjoint ranges (start, end, coverage index of start) that give the
    /// result of Wine's early-exit scan over the ranges in table order (for ranges that are
    /// already sorted, the table's own): a binary search per glyph, whatever the table's order
    /// (the scan over unsorted ranges was O(ranges) per glyph, uncharged).
    Ranges(Arc<[(u16, u16, i32)]>),
}

impl Coverage {
    pub fn parse(rd: Rd, off: i64, budget: &Budget) -> Self {
        if !budget.take(size_of::<Self>()) {
            return Self::None;
        }
        match rd.u16(off) {
            1 => {
                let n = rd.fit(off + 4, usize::from(rd.u16(off + 2)), 2);
                if !budget.take(n * size_of::<(u16, u16)>()) {
                    return Self::None;
                }
                // collected straight into the shared array (no copy) and sorted in place: a
                // stable sort keeps duplicates in table order, the lookup takes the first
                let mut v: Arc<[(u16, u16)]> = (0..n)
                    .map(|i| (rd.u16(off + 4 + 2 * i as i64), i as u16))
                    .collect();
                if let Some(m) = Arc::get_mut(&mut v) {
                    m.sort_by_key(|e| e.0);
                }
                Self::Glyphs(v)
            }
            2 => {
                let n = rd.fit(off + 4, usize::from(rd.u16(off + 2)), 6);
                if !budget.take(n * size_of::<(u16, u16, i32)>()) {
                    return Self::None;
                }
                // Wine reaches range k only for glyphs at or above every earlier start and past
                // every earlier end (`floor`); there a glyph below its start ends the scan, one
                // up to its end matches it
                let mut r: Vec<(u16, u16, i32)> = Vec::with_capacity(n);
                let mut floor = 0u32;
                for i in 0..n as i64 {
                    let o = off + 4 + 6 * i;
                    let (s, e, ix) = (rd.u16(o), rd.u16(o + 2), rd.u16(o + 4));
                    let lo = floor.max(u32::from(s));
                    if lo <= u32::from(e) {
                        r.push((lo as u16, e, i32::from(ix) + (lo - u32::from(s)) as i32));
                    }
                    floor = floor.max(u32::from(s)).max(u32::from(e) + 1);
                    if floor > 0xffff {
                        break;
                    }
                }
                Self::Ranges(r.into())
            }
            _ => Self::None,
        }
    }

    /// The coverage index of `glyph`, or -1.
    #[inline]
    pub fn index(&self, glyph: u16) -> i32 {
        match self {
            Self::None => -1,
            Self::Glyphs(v) => {
                let i = v.partition_point(|e| e.0 < glyph);
                match v.get(i) {
                    Some(e) if e.0 == glyph => i32::from(e.1),
                    _ => -1,
                }
            }
            Self::Ranges(r) => {
                let p = r.partition_point(|e| e.0 <= glyph);
                if p == 0 {
                    return -1;
                }
                let e = r[p - 1];
                if glyph <= e.1 {
                    e.2 + i32::from(glyph) - i32::from(e.0)
                } else {
                    -1
                }
            }
        }
    }

    /// True when `glyph` is covered.
    #[inline]
    pub fn covers(&self, glyph: u16) -> bool {
        self.index(glyph) != -1
    }

    /// True when no glyph is covered.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::None => true,
            Self::Glyphs(v) => v.is_empty(),
            Self::Ranges(r) => r.is_empty(),
        }
    }

    /// How many glyphs are covered.
    pub fn covered_count(&self) -> usize {
        match self {
            Self::None => 0,
            // sorted; duplicates (kept for the first-index rule) counted once
            Self::Glyphs(v) => v.len() - v.windows(2).filter(|w| w[0].0 == w[1].0).count(),
            Self::Ranges(r) => r.iter().map(|e| usize::from(e.1 - e.0) + 1).sum(),
        }
    }

    /// The largest covered glyph (both forms are sorted).
    pub fn last_covered(&self) -> Option<u16> {
        match self {
            Self::None => None,
            Self::Glyphs(v) => v.last().map(|e| e.0),
            Self::Ranges(r) => r.last().map(|e| e.1),
        }
    }

    /// Calls `f` on every covered glyph, each once ([`Self::covered_count`] calls).
    pub fn for_each_covered(&self, mut f: impl FnMut(u16)) {
        match self {
            Self::None => {}
            Self::Glyphs(v) => {
                for (i, e) in v.iter().enumerate() {
                    if i == 0 || v[i - 1].0 != e.0 {
                        f(e.0);
                    }
                }
            }
            Self::Ranges(r) => {
                for e in r.iter() {
                    (e.0..=e.1).for_each(&mut f);
                }
            }
        }
    }
}

/// A compiled ClassDef table: `class(glyph)` equals Wine's `OT_get_glyph_class`.
#[derive(Clone, Debug, Default)]
pub(crate) enum ClassDef {
    /// No table / unknown format: class 0.
    #[default]
    Zero,
    /// Format 1: classes from `start`; `count` is the declared GlyphCount (values past the
    /// table's end read as class 0).
    F1 {
        start: u16,
        count: u16,
        classes: Arc<[u16]>,
    },
    /// Format 2 as sorted disjoint ranges (start, end, class): for each glyph the class of the
    /// first range in table order that holds it, as Wine's scan (binary search whatever the
    /// table's order).
    F2(Arc<[(u16, u16, u16)]>),
}

impl ClassDef {
    pub fn parse(rd: Rd, off: i64, budget: &Budget) -> Self {
        if !budget.take(size_of::<Self>()) {
            return Self::Zero;
        }
        match rd.u16(off) {
            1 => {
                let count = rd.u16(off + 4);
                let n = rd.fit(off + 6, usize::from(count), 2);
                if !budget.take(2 * n) {
                    return Self::Zero;
                }
                let classes = (0..n as i64).map(|i| rd.u16(off + 6 + 2 * i)).collect();
                Self::F1 {
                    start: rd.u16(off + 2),
                    count,
                    classes,
                }
            }
            2 => {
                let n = rd.fit(off + 4, usize::from(rd.u16(off + 2)), 6);
                // the sweep's points, heap and up to 2n ranges out
                if !budget.take(n * 32) {
                    return Self::Zero;
                }
                // collected straight into the shared array (no copy for sorted tables)
                let r: Arc<[(u16, u16, u16)]> = (0..n as i64)
                    .map(|i| {
                        let o = off + 4 + 6 * i;
                        (rd.u16(o), rd.u16(o + 2), rd.u16(o + 4))
                    })
                    .collect();
                let sorted = r.iter().all(|e| e.0 <= e.1) && r.windows(2).all(|w| w[0].1 < w[1].0);
                Self::F2(if sorted { r } else { first_holder(&r).into() })
            }
            _ => Self::Zero,
        }
    }

    /// The class of `glyph`.
    #[inline]
    pub fn class(&self, glyph: u16) -> u16 {
        match self {
            Self::Zero => 0,
            Self::F1 {
                start,
                count,
                classes,
            } => {
                if glyph >= *start {
                    let i = glyph - start;
                    if i < *count {
                        return classes.get(usize::from(i)).copied().unwrap_or(0);
                    }
                }
                0
            }
            Self::F2(r) => {
                let p = r.partition_point(|e| e.0 <= glyph);
                if p > 0 && glyph <= r[p - 1].1 {
                    r[p - 1].2
                } else {
                    0
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be(words: &[u16]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    #[test]
    fn coverage_formats() {
        let b = Budget::new(1000);
        let d = be(&[1, 4, 10, 5, 10, 7]);
        let c = Coverage::parse(Rd(&d), 0, &b);
        assert_eq!(c.index(10), 0);
        assert_eq!(c.index(5), 1);
        assert_eq!(c.index(7), 3);
        assert_eq!(c.index(8), -1);
        let d = be(&[2, 2, 5, 9, 0, 20, 21, 5]);
        let c = Coverage::parse(Rd(&d), 0, &b);
        assert!(matches!(c, Coverage::Ranges(_)));
        assert_eq!(c.index(4), -1);
        assert_eq!(c.index(5), 0);
        assert_eq!(c.index(9), 4);
        assert_eq!(c.index(10), -1);
        assert_eq!(c.index(21), 6);
        assert_eq!(c.index(22), -1);
        // unsorted: Wine's early exit at the first range starting above the glyph
        let d = be(&[2, 2, 20, 21, 0, 5, 9, 2]);
        let c = Coverage::parse(Rd(&d), 0, &b);
        assert!(matches!(c, Coverage::Ranges(_)));
        assert_eq!(c.index(6), -1);
        assert_eq!(c.index(20), 0);
        // truncated: count clamped
        let d = be(&[1, 1000, 3]);
        assert_eq!(Coverage::parse(Rd(&d), 0, &b).index(3), 0);
        assert_eq!(Coverage::parse(Rd(&d), 4, &b).index(3), -1);
    }

    #[test]
    fn classdef_formats() {
        let b = Budget::new(1000);
        let d = be(&[1, 10, 3, 1, 2, 3]);
        let c = ClassDef::parse(Rd(&d), 0, &b);
        assert_eq!(
            (c.class(9), c.class(10), c.class(12), c.class(13)),
            (0, 1, 3, 0)
        );
        let d = be(&[2, 2, 1, 5, 7, 6, 9, 8]);
        let c = ClassDef::parse(Rd(&d), 0, &b);
        assert_eq!(
            (
                c.class(0),
                c.class(1),
                c.class(5),
                c.class(6),
                c.class(9),
                c.class(10)
            ),
            (0, 7, 7, 8, 8, 0)
        );
        let d = be(&[2, 2, 1, 9, 7, 3, 4, 8]);
        let c = ClassDef::parse(Rd(&d), 0, &b);
        assert_eq!((c.class(3), c.class(10)), (7, 0));
    }

    /// Wine's `GSUB_is_glyph_covered` format 2 scan.
    fn wine_cov2(r: &[(u16, u16, u16)], g: u16) -> i32 {
        for e in r {
            if g < e.0 {
                return -1;
            }
            if g <= e.1 {
                return i32::from(e.2) + i32::from(g) - i32::from(e.0);
            }
        }
        -1
    }

    /// Wine's `OT_get_glyph_class` format 2 scan.
    fn wine_class2(r: &[(u16, u16, u16)], g: u16) -> u16 {
        r.iter().find(|e| g >= e.0 && g <= e.1).map_or(0, |e| e.2)
    }

    /// Format 2 Coverage/ClassDef compile to sorted ranges whatever the table's
    /// order; every glyph gets Wine's scan result (random, overlapping, reversed and
    /// edge-of-range tables).
    #[test]
    fn unsorted_ranges_match_wines_scan() {
        let mut s = 0x1234_5678_9abc_def1u64;
        let mut rnd = move |n: u32| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % u64::from(n)) as u16
        };
        for case in 0..400 {
            let n = 1 + rnd(12);
            let wide = case % 4 == 0;
            let r: Vec<(u16, u16, u16)> = (0..n)
                .map(|_| {
                    let a = if wide { rnd(65535) } else { rnd(64) };
                    let len = if case % 7 == 0 { 0xffff } else { rnd(20) };
                    let b = if rnd(6) == 0 {
                        a.saturating_sub(len)
                    } else {
                        a.saturating_add(len)
                    };
                    (a, b, rnd(65535))
                })
                .collect();
            let mut words = vec![2, n];
            for e in &r {
                words.extend([e.0, e.1, e.2]);
            }
            let d = be(&words);
            let b = Budget::new(d.len());
            let cov = Coverage::parse(Rd(&d), 0, &b);
            let cd = ClassDef::parse(Rd(&d), 0, &b);
            let glyphs: Vec<u16> = if wide {
                (0..2000).map(|_| rnd(65535)).chain([0, 65535]).collect()
            } else {
                (0..=200).collect()
            };
            for g in glyphs.into_iter().chain(r.iter().flat_map(|e| [e.0, e.1])) {
                assert_eq!(
                    cov.index(g),
                    wine_cov2(&r, g),
                    "case {case} {r:?} glyph {g}"
                );
                assert_eq!(
                    cd.class(g),
                    wine_class2(&r, g),
                    "case {case} {r:?} glyph {g}"
                );
            }
        }
    }

    /// The compile allowance: the spare half is never taken by shortcuts.
    #[test]
    fn budget_keeps_its_reserve() {
        let b = Budget::new(0);
        let all = b.left();
        assert!(b.take_spare((all / 2) as usize));
        assert!(!b.take_spare(1));
        assert!(b.take(1));
        assert!(!b.take(all as usize));
    }

    /// One compile per offset: a second reference shares the arrays and is charged nothing
    /// more (the subtable holding it is charged).
    #[test]
    fn shared_tables_compile_once_per_offset() {
        // Coverage format 1 of 3 glyphs at 0; ClassDef format 2 of 1 range at 10
        let d: Vec<u8> = [1u16, 3, 5, 6, 7, 2, 1, 5, 7, 2]
            .iter()
            .flat_map(|w| w.to_be_bytes())
            .collect();
        let b = Budget::new(d.len());
        let sh = Shared::default();
        let a = sh.coverage(Rd(&d), 0, &b);
        let after_one = b.left();
        let c = sh.coverage(Rd(&d), 0, &b);
        assert_eq!(after_one, b.left());
        assert_eq!((a.index(6), c.index(6), c.index(8)), (1, 1, -1));
        let k = sh.class_def(Rd(&d), 10, &b);
        let _ = sh.class_def(Rd(&d), 10, &b);
        assert_eq!((k.class(5), k.class(7), k.class(8)), (2, 2, 0));
        assert_eq!(sh.counts(), (1, 1));
    }

    /// A compile that lost the race to another thread gives its bytes back (the
    /// table is charged once, as without the race); many threads racing on one table leave the
    /// allowance where one compile leaves it.
    #[test]
    fn racing_compiles_charge_the_table_once() {
        let d: Vec<u8> = [1u16, 3, 5, 6, 7]
            .iter()
            .flat_map(|w| w.to_be_bytes())
            .collect();
        let b = Budget::new(d.len());
        let full = b.left();
        let (_, cost) = charged(|| Coverage::parse(Rd(&d), 0, &b));
        assert!(cost > 0);
        assert_eq!(b.left(), full - cost as i64);
        b.refund(cost);
        assert_eq!(b.left(), full);
        let one = {
            let b1 = Budget::new(d.len());
            let _ = Shared::default().coverage(Rd(&d), 0, &b1);
            b1.left()
        };
        for _ in 0..20 {
            let sh = Shared::default();
            let b = Budget::new(d.len());
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| sh.coverage(Rd(&d), 0, &b));
                }
            });
            assert_eq!(b.left(), one);
        }
    }

    /// A refused take marks the table for good: every later use notes the exhaustion (the
    /// call declines to Wine); refused shortcuts (take_spare) change no result and note nothing.
    #[test]
    fn refused_take_marks_the_table() {
        let _ = take_exhausted();
        let b = Budget::new(0);
        assert!(!b.take_spare(usize::MAX / 4));
        assert!(!b.check_spent());
        assert_eq!(take_exhausted(), 0);
        assert!(!b.take(usize::MAX / 4));
        assert_eq!(take_exhausted(), EXHAUSTED_COMPILE);
        assert!(b.check_spent());
        assert_eq!(take_exhausted(), EXHAUSTED_COMPILE);
    }
}

// ------------------------------------------------------------------ operation budget

thread_local! {
    /// Lookup applications left in the current shaping call (`i64::MAX` outside one).
    static OPS: std::cell::Cell<i64> = const { std::cell::Cell::new(i64::MAX) };
}

/// HarfBuzz-style `max_ops`: bounds the lookup applications one shaping or placing call may
/// run, so a malformed font's contextual lookups (bounded in depth but not in breadth) cannot
/// turn one call into exponential work. Created at the start of a call; nested scopes share
/// the outermost budget. Dropping it ends the scope.
pub struct OpsScope {
    prev: Option<i64>,
}

/// Minimum and maximum budgets: 2^17 applications covers any real font (a few hundred lookups
/// over a line); 2^23 stays well under a second.
const OPS_MIN: i64 = 1 << 17;
const OPS_MAX: i64 = 1 << 23;
const OPS_PER_GLYPH: i64 = 4096;

/// How far [`grown_ops`] multiplies the budget (2^3: a call that ran out once gets 8 times
/// the operations, at most 2^26, a few seconds, before the face declines it to Wine).
const OPS_GROW_SHIFT: u32 = 3;

thread_local! {
    /// The shift [`ops_scope`] applies to its budget (0, or [`OPS_GROW_SHIFT`] in [`grown_ops`]).
    static OPS_SHIFT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Runs `f` with every outermost [`ops_scope`] opened in it 8 times larger: the retry of a
/// call whose budget ran out ([`EXHAUSTED_OPS`]), before declining it to Wine.
pub fn grown_ops<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(u32);
    impl Drop for Reset {
        fn drop(&mut self) {
            OPS_SHIFT.with(|c| c.set(self.0));
        }
    }
    let _r = Reset(OPS_SHIFT.with(|c| c.replace(OPS_GROW_SHIFT)));
    f()
}

/// The budget [`ops_scope`] opens for `glyphs` glyphs outside [`grown_ops`] (the smallest it
/// gives: the full run of an incremental analysis stays under it).
#[must_use]
pub fn ops_budget(glyphs: usize) -> i64 {
    i64::try_from(glyphs)
        .unwrap_or(i64::MAX)
        .saturating_mul(OPS_PER_GLYPH)
        .clamp(OPS_MIN, OPS_MAX)
}

/// Opens a budget for a call over `glyphs` glyphs (no-op inside an open scope).
#[must_use]
pub fn ops_scope(glyphs: usize) -> OpsScope {
    let shift = OPS_SHIFT.with(std::cell::Cell::get);
    let budget = i64::try_from(glyphs)
        .unwrap_or(i64::MAX)
        .saturating_mul(OPS_PER_GLYPH)
        .clamp(OPS_MIN, OPS_MAX)
        << shift;
    OPS.with(|c| {
        if c.get() == i64::MAX {
            c.set(budget);
            OpsScope {
                prev: Some(i64::MAX),
            }
        } else {
            OpsScope { prev: None }
        }
    })
}

/// Operations left in the open scope (i64::MAX outside any).
#[must_use]
pub fn ops_remaining() -> i64 {
    OPS.with(std::cell::Cell::get)
}

/// Opens a scope with an explicit budget (tests).
#[cfg(test)]
pub(crate) fn ops_scope_with(budget: i64) -> OpsScope {
    OPS.with(|c| OpsScope {
        prev: Some(c.replace(budget)),
    })
}

impl Drop for OpsScope {
    fn drop(&mut self) {
        if let Some(p) = self.prev {
            OPS.with(|c| c.set(p));
        }
    }
}

/// Takes one operation; false once the budget is spent.
#[inline]
pub(crate) fn take_op() -> bool {
    OPS.with(|c| {
        let v = c.get();
        if v <= 0 {
            note_exhausted(EXHAUSTED_OPS);
            return false;
        }
        if v != i64::MAX {
            c.set(v - 1);
        }
        true
    })
}

/// Takes `n` operations (at least one); false once the budget is spent. Charges work that
/// grows with the font's data rather than with the lookups applied (subtables scanned, rules
/// tried) so that one lookup application stays bounded.
#[inline]
pub(crate) fn take_ops(n: usize) -> bool {
    let n = i64::try_from(n.max(1)).unwrap_or(i64::MAX);
    OPS.with(|c| {
        let v = c.get();
        if v <= 0 {
            note_exhausted(EXHAUSTED_OPS);
            return false;
        }
        if v != i64::MAX {
            c.set(v.saturating_sub(n));
        }
        true
    })
}

/// Subtables (or rules) a lookup application scans per operation charged: real fonts keep
/// far fewer per lookup, so their cost stays one operation per application.
pub(crate) const SCANS_PER_OP: usize = 16;

/// Operations left in the current scope (benches).
#[cfg(test)]
pub(crate) fn ops_left() -> i64 {
    OPS.with(std::cell::Cell::get)
}

/// Whether the current budget is spent (noted as [`EXHAUSTED_OPS`] when it is: the caller
/// stops applying lookups, so its result is not Wine's).
#[inline]
pub(crate) fn ops_spent() -> bool {
    let spent = OPS.with(|c| c.get() <= 0);
    if spent {
        note_exhausted(EXHAUSTED_OPS);
    }
    spent
}

// ------------------------------------------------------------------ exhaustion

/// The call's lookup operation budget ran out: lookups were left unapplied.
pub const EXHAUSTED_OPS: u8 = 1;
/// A table's compile allowance refused something the call uses: a Coverage, ClassDef,
/// subtable or PairSet compiled as empty.
pub const EXHAUSTED_COMPILE: u8 = 2;
/// The glyph buffer was full: a substitution that grows the run was not applied.
pub const EXHAUSTED_BUFFER: u8 = 4;
/// A per-lookup step bound (Wine has none) stopped a feature's lookup loop.
pub const EXHAUSTED_STEPS: u8 = 8;
/// The shaped result was unusable and replaced (one .notdef per character).
pub const EXHAUSTED_UNSHAPED: u8 = 16;

thread_local! {
    /// [`EXHAUSTED_OPS`]... bits noted on this thread since the last [`take_exhausted`].
    static EXHAUSTED: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Notes that the current call's result may differ from Wine's for `why`.
#[inline]
pub fn note_exhausted(why: u8) {
    EXHAUSTED.with(|c| c.set(c.get() | why));
}

/// The bits noted since the last call, cleared. A face calls it before a call (to start clean)
/// and after it: any bit means the result is not Wine's and the call declines to Wine.
#[inline]
pub fn take_exhausted() -> u8 {
    EXHAUSTED.with(|c| c.replace(0))
}

/// The bits noted so far, left in place.
#[inline]
pub fn peek_exhausted() -> u8 {
    EXHAUSTED.with(std::cell::Cell::get)
}

/// Restores the bits to `v` (a callee that turns one bit into an HRESULT of its own).
#[inline]
pub fn set_exhausted(v: u8) {
    EXHAUSTED.with(|c| c.set(v));
}

/// The names of `bits` for traces (`ops+compile`).
pub fn exhausted_names(bits: u8) -> String {
    let names = [
        (EXHAUSTED_OPS, "ops"),
        (EXHAUSTED_COMPILE, "compile"),
        (EXHAUSTED_BUFFER, "buffer"),
        (EXHAUSTED_STEPS, "steps"),
        (EXHAUSTED_UNSHAPED, "unshaped"),
    ];
    let v: Vec<&str> = names
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, n)| *n)
        .collect();
    if v.is_empty() {
        "none".into()
    } else {
        v.join("+")
    }
}
