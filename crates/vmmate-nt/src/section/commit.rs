// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.1: the committed pages of a pagefile-backed `SEC_RESERVE` section, as a bitmap stored in the
//! section's own backing file, after its data (docs/designs/k5-sections.md §2).
//!
//! Windows semantics (documented behaviour of `NtAllocateVirtualMemory(MEM_COMMIT)` on a view of
//! a section created with `SEC_RESERVE`): committing pages of one view commits those pages of the
//! section, so every view of the section (in this process or another) reports them `MEM_COMMIT`
//! from `NtQueryVirtualMemory`. Pages are never decommitted from a section (a view cannot be
//! decommitted). So the state is one bit per 4 KiB page of the section that only ever goes from
//! 0 to 1, which is what this module stores.
//!
//! Every process mapping the section already holds the backing file (a temp file of the
//! wineserver's, unlinked or private to the environment), so the bitmap needs no new shared
//! object, no allocator and no lifetime rule of its own: it lives as long as the file.
//!
//! Layout at [`area_offset`]`(size)` of the backing file (`size` = the section size, 4 KiB
//! multiple; all words little-endian u64, updated with atomic read-modify-writes):
//!
//! ```text
//! header   64 B      magic, pages, chunks, version
//! any      ceil(chunks / 64) words   bit c: chunk c has a committed page
//! full     ceil(chunks / 64) words   bit c: every page of chunk c is committed
//! pages    ceil(pages / 64) words    bit p: page p is committed (64-byte aligned start)
//! ```
//!
//! A chunk is [`CHUNK_PAGES`] pages (512 bytes of page bits). The two summary bitmaps are set
//! after the page bits they describe and never cleared, so a reader that sees a chunk "empty"
//! or "full" only ever orders itself before a concurrent commit. They make a query over a large,
//! mostly untouched reservation (.NET reserves its executable ranges in such sections) cost one
//! summary word per 256 MiB instead of touching every page of a sparse bitmap.

use core::sync::atomic::{AtomicU64, Ordering};

pub const PAGE_SHIFT: u32 = 12;
pub const PAGE: u64 = 1 << PAGE_SHIFT;
/// The bitmap starts at the section size rounded up to this (a host page multiple on every
/// Mac: 16 KiB pages divide it), so it can be mapped on its own.
pub const AREA_ALIGN: u64 = 1 << 16;
pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMCMIT1");
pub const VERSION: u64 = 1;
pub const HEADER: u64 = 64;
pub const CHUNK_PAGES: u64 = 4096;
/// Sections larger than this keep Wine's server-side ranges (the bitmap would be > 128 MiB).
pub const MAX_SECTION: u64 = 1 << 44;

const H_MAGIC: usize = 0;
const H_PAGES: usize = 1;
const H_CHUNKS: usize = 2;
const H_VERSION: usize = 3;

/// Geometry of a section's bitmap area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub pages: u64,
    pub chunks: u64,
    /// word index of the "any" summary, of the "full" summary and of the page bits
    pub any: usize,
    pub full: usize,
    pub bits: usize,
    /// bytes of the area (a multiple of AREA_ALIGN)
    pub len: u64,
}

const fn words(n: u64) -> u64 {
    n.div_ceil(64)
}

impl Geometry {
    /// The geometry for a section of `size` bytes (None: not a 4 KiB multiple, empty or too large).
    pub const fn of(size: u64) -> Option<Geometry> {
        if size == 0 || size & (PAGE - 1) != 0 || size > MAX_SECTION {
            return None;
        }
        let pages = size >> PAGE_SHIFT;
        let chunks = pages.div_ceil(CHUNK_PAGES);
        let any = (HEADER / 8) as usize;
        let full = any + words(chunks) as usize;
        // page bits start on a 64-byte boundary
        let bits = (full + words(chunks) as usize).div_ceil(8) * 8;
        let end = bits as u64 * 8 + words(pages) * 8;
        Some(Geometry {
            pages,
            chunks,
            any,
            full,
            bits,
            len: end.div_ceil(AREA_ALIGN) * AREA_ALIGN,
        })
    }

    /// Words of the area that hold data.
    pub const fn words(&self) -> usize {
        self.bits + words(self.pages) as usize
    }
}

/// Offset of the bitmap area in the backing file of a section of `size` bytes.
pub const fn area_offset(size: u64) -> u64 {
    size.div_ceil(AREA_ALIGN) * AREA_ALIGN
}

/// Size the backing file must have to hold a bitmap (None: this section gets none).
pub const fn file_size(size: u64) -> Option<u64> {
    match Geometry::of(size) {
        Some(g) => Some(area_offset(size) + g.len),
        None => None,
    }
}

/// A mapped bitmap area (`w` covers at least `g.words()` words).
#[derive(Clone, Copy)]
pub struct Bitmap<'a> {
    pub g: Geometry,
    pub w: &'a [AtomicU64],
}

impl<'a> Bitmap<'a> {
    /// Writes the header of a fresh (zeroed) area. The magic goes last: a reader that sees it sees
    /// the rest.
    pub fn format(g: Geometry, w: &'a [AtomicU64]) -> Option<Bitmap<'a>> {
        if w.len() < g.words() {
            return None;
        }
        w[H_PAGES].store(g.pages, Ordering::Relaxed);
        w[H_CHUNKS].store(g.chunks, Ordering::Relaxed);
        w[H_VERSION].store(VERSION, Ordering::Relaxed);
        w[H_MAGIC].store(MAGIC, Ordering::Release);
        Some(Bitmap { g, w })
    }

    /// Accepts an area whose header matches a section of `size` bytes.
    pub fn open(size: u64, w: &'a [AtomicU64]) -> Option<Bitmap<'a>> {
        let g = Geometry::of(size)?;
        if w.len() < g.words()
            || w[H_MAGIC].load(Ordering::Acquire) != MAGIC
            || w[H_PAGES].load(Ordering::Relaxed) != g.pages
            || w[H_CHUNKS].load(Ordering::Relaxed) != g.chunks
            || w[H_VERSION].load(Ordering::Relaxed) != VERSION
        {
            return None;
        }
        Some(Bitmap { g, w })
    }

    fn bit(&self, base: usize, i: u64) -> bool {
        self.w[base + (i / 64) as usize].load(Ordering::Acquire) >> (i % 64) & 1 != 0
    }

    /// Marks pages `[first, end)` of the section committed (the caller checked the bounds).
    pub fn commit(&self, first: u64, end: u64) {
        debug_assert!(first < end && end <= self.g.pages);
        let mut p = first;
        while p < end {
            let wi = p / 64;
            let lo = p % 64;
            let hi = (end - wi * 64).min(64);
            let mask = if hi - lo == 64 {
                u64::MAX
            } else {
                ((1u64 << (hi - lo)) - 1) << lo
            };
            // SeqCst: two threads committing halves of one chunk cannot both miss the other's
            // bits in chunk_full (only the "full" summary depends on that; it is an
            // optimisation, never a false positive)
            self.w[self.g.bits + wi as usize].fetch_or(mask, Ordering::SeqCst);
            p = wi * 64 + hi;
        }
        let (c0, c1) = (first / CHUNK_PAGES, (end - 1) / CHUNK_PAGES);
        for c in c0..=c1 {
            self.w[self.g.any + (c / 64) as usize].fetch_or(1 << (c % 64), Ordering::AcqRel);
            if self.chunk_full(c) {
                self.w[self.g.full + (c / 64) as usize].fetch_or(1 << (c % 64), Ordering::AcqRel);
            }
        }
    }

    fn chunk_full(&self, c: u64) -> bool {
        let first = c * CHUNK_PAGES;
        let end = (first + CHUNK_PAGES).min(self.g.pages);
        let mut p = first;
        while p < end {
            let wi = p / 64;
            let n = (end - p).min(64);
            let want = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
            if self.w[self.g.bits + wi as usize].load(Ordering::SeqCst) & want != want {
                return false;
            }
            p += n;
        }
        true
    }

    /// The state of page `p` and the number of pages from `p` up to (not past) `limit` that have
    /// the same state. `p < limit <= pages`.
    pub fn run(&self, p: u64, limit: u64) -> (bool, u64) {
        debug_assert!(p < limit && limit <= self.g.pages);
        let state = self.bit(self.g.bits, p);
        let mut q = p;
        while q < limit {
            // a whole chunk the summary answers
            if q.is_multiple_of(CHUNK_PAGES) && q + CHUNK_PAGES <= limit {
                let c = q / CHUNK_PAGES;
                let skip = if state {
                    self.bit(self.g.full, c)
                } else {
                    !self.bit(self.g.any, c)
                };
                if skip {
                    q += CHUNK_PAGES;
                    continue;
                }
            }
            let wi = q / 64;
            let mut word = self.w[self.g.bits + wi as usize].load(Ordering::Acquire);
            if !state {
                word = !word;
            }
            // bits of this word from q on that are not in `state`
            let differ = !word & (u64::MAX << (q % 64));
            if differ != 0 {
                let at = wi * 64 + differ.trailing_zeros() as u64;
                return (state, at.min(limit) - p);
            }
            q = wi * 64 + 64;
        }
        (state, limit - p)
    }
}

/// Answer of a committed-range query on a view (Wine's `get_mapping_committed_range` contract,
/// in bytes): the view starts at `start` bytes into the section and is `view_size` bytes long;
/// `offset` is relative to the view. None: Wine's server would fail the request (an unaligned
/// or out-of-view offset), so the caller reports nothing committed and a size of 0.
pub fn query(bm: &Bitmap, start: u64, view_size: u64, offset: u64) -> Option<(bool, u64)> {
    if offset & (PAGE - 1) != 0 || offset >= view_size {
        return None;
    }
    let end = start.checked_add(view_size)?;
    if start & (PAGE - 1) != 0 || end > bm.g.pages << PAGE_SHIFT {
        return None;
    }
    // the view's last page may be partial in principle; the section's pages bound it
    let limit = end.div_ceil(PAGE).min(bm.g.pages);
    let p = (start + offset) >> PAGE_SHIFT;
    let (state, n) = bm.run(p, limit);
    Some((state, (n << PAGE_SHIFT).min(view_size - offset)))
}

/// Wine's `add_mapping_committed_range` contract: `[offset, offset + size)` of the view, page
/// aligned and inside it. False: invalid (nothing changes, as the server's
/// STATUS_INVALID_PARAMETER).
pub fn add(bm: &Bitmap, start: u64, view_size: u64, offset: u64, size: u64) -> bool {
    let Some(end) = offset.checked_add(size) else {
        return false;
    };
    if offset & (PAGE - 1) != 0
        || end & (PAGE - 1) != 0
        || offset >= view_size
        || end > view_size
        || offset >= end
        || start & (PAGE - 1) != 0
    {
        return false;
    }
    let (a, b) = ((start + offset) >> PAGE_SHIFT, (start + end) >> PAGE_SHIFT);
    if b > bm.g.pages {
        return false;
    }
    bm.commit(a, b);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn area(size: u64) -> (Geometry, Vec<AtomicU64>) {
        let g = Geometry::of(size).unwrap();
        let v = (0..g.len / 8).map(|_| AtomicU64::new(0)).collect();
        (g, v)
    }

    /// Wine's server ranges, as the oracle: merged [start, end) byte ranges in section offsets.
    #[derive(Default)]
    struct Ranges(Vec<(u64, u64)>);
    impl Ranges {
        fn add(&mut self, s: u64, e: u64) {
            self.0.push((s, e));
            self.0.sort();
            let mut out: Vec<(u64, u64)> = Vec::new();
            for &(s, e) in &self.0 {
                if let Some(last) = out.last_mut()
                    && s <= last.1
                {
                    last.1 = last.1.max(e);
                    continue;
                }
                out.push((s, e));
            }
            self.0 = out;
        }
        /// find_committed_range of server/mapping.c, reimplemented as its contract.
        fn find(&self, vstart: u64, vsize: u64, off: u64) -> (bool, u64) {
            let pos = vstart + off;
            for &(s, e) in &self.0 {
                if s > pos {
                    return (false, s.min(vstart + vsize) - pos);
                }
                if e > pos {
                    return (true, e.min(vstart + vsize) - pos);
                }
            }
            (false, vsize - off)
        }
    }

    #[test]
    fn geometry() {
        assert!(Geometry::of(0).is_none());
        assert!(Geometry::of(4097).is_none());
        assert!(Geometry::of(MAX_SECTION + PAGE).is_none());
        let g = Geometry::of(4096).unwrap();
        assert_eq!((g.pages, g.chunks), (1, 1));
        assert_eq!(g.len, AREA_ALIGN);
        assert_eq!(area_offset(4096), AREA_ALIGN);
        assert_eq!(area_offset(AREA_ALIGN), AREA_ALIGN);
        // 2 TiB: 512 Mi pages, 64 MiB of page bits
        let g = Geometry::of(2 << 40).unwrap();
        assert_eq!(g.pages, 1 << 29);
        assert!(g.len >= 64 << 20 && g.len < (64 << 20) + 2 * AREA_ALIGN);
        assert_eq!(g.bits % 8, 0);
        assert_eq!(file_size(1 << 20), Some((1 << 20) + AREA_ALIGN));
    }

    #[test]
    fn open_checks_the_header() {
        let (g, v) = area(1 << 20);
        assert!(Bitmap::open(1 << 20, &v).is_none(), "no magic yet");
        Bitmap::format(g, &v).unwrap();
        assert!(Bitmap::open(1 << 20, &v).is_some());
        assert!(Bitmap::open(2 << 20, &v).is_none(), "another size");
        assert!(Bitmap::open(1 << 20, &v[..4]).is_none(), "short");
    }

    #[test]
    fn commit_and_runs() {
        let size = 64 << 20; // 16 Ki pages, 4 chunks
        let (g, v) = area(size);
        let bm = Bitmap::format(g, &v).unwrap();
        assert_eq!(query(&bm, 0, size, 0), Some((false, size)));
        assert!(add(&bm, 0, size, 3 * PAGE, 2 * PAGE));
        assert_eq!(query(&bm, 0, size, 0), Some((false, 3 * PAGE)));
        assert_eq!(query(&bm, 0, size, 3 * PAGE), Some((true, 2 * PAGE)));
        assert_eq!(
            query(&bm, 0, size, 5 * PAGE),
            Some((false, size - 5 * PAGE))
        );
        // a whole chunk and a bit: the summary says full
        assert!(add(&bm, 0, size, 0, (CHUNK_PAGES + 10) * PAGE));
        assert!(bm.bit(g.full, 0) && !bm.bit(g.full, 1) && bm.bit(g.any, 1));
        assert_eq!(
            query(&bm, 0, size, 0),
            Some((true, (CHUNK_PAGES + 10) * PAGE))
        );
        // a view starting inside the section
        let vs = 2 * CHUNK_PAGES * PAGE;
        assert_eq!(query(&bm, vs, size - vs, 0), Some((false, size - vs)));
        assert!(add(&bm, vs, size - vs, PAGE, PAGE));
        assert!(bm.bit(g.bits, 2 * CHUNK_PAGES + 1));
        // invalid requests
        assert_eq!(query(&bm, 0, size, 1), None);
        assert_eq!(query(&bm, 0, size, size), None);
        assert!(!add(&bm, 0, size, 0, 0));
        assert!(!add(&bm, 0, size, 0, 1));
        assert!(!add(&bm, 0, size, size - PAGE, 2 * PAGE));
        assert!(!add(&bm, 0, size, !(PAGE - 1), PAGE));
    }

    #[test]
    fn last_partial_chunk_can_be_full() {
        let size = (CHUNK_PAGES + 3) * PAGE;
        let (g, v) = area(size);
        let bm = Bitmap::format(g, &v).unwrap();
        assert!(add(&bm, 0, size, CHUNK_PAGES * PAGE, 3 * PAGE));
        assert!(bm.bit(g.full, 1));
        assert_eq!(
            query(&bm, 0, size, CHUNK_PAGES * PAGE),
            Some((true, 3 * PAGE))
        );
    }

    /// Random commits and queries against Wine's range list, over views at offsets.
    #[test]
    fn matches_wine_ranges() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..40 {
            let pages = 1 + rnd(3 * CHUNK_PAGES + 200);
            let size = pages * PAGE;
            let (g, v) = area(size);
            let bm = Bitmap::format(g, &v).unwrap();
            let mut oracle = Ranges::default();
            for _ in 0..200 {
                let vstart = rnd(pages) * PAGE;
                let vsize = (1 + rnd(pages - vstart / PAGE)) * PAGE;
                if rnd(3) == 0 {
                    let off = rnd(vsize / PAGE) * PAGE;
                    let max = vsize - off;
                    let len = if rnd(4) == 0 {
                        max
                    } else {
                        (1 + rnd(64.min(max / PAGE))) * PAGE
                    };
                    assert!(add(&bm, vstart, vsize, off, len));
                    oracle.add(vstart + off, vstart + off + len);
                } else {
                    let off = rnd(vsize / PAGE) * PAGE;
                    assert_eq!(
                        query(&bm, vstart, vsize, off),
                        Some(oracle.find(vstart, vsize, off)),
                        "round {round} view {vstart:#x}+{vsize:#x} off {off:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn concurrent_commits_lose_nothing() {
        let size = 8 * CHUNK_PAGES * PAGE;
        let (g, v) = area(size);
        Bitmap::format(g, &v).unwrap();
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let v = &v;
                s.spawn(move || {
                    let bm = Bitmap::open(size, v).unwrap();
                    // interleaved single pages: every word is written by every thread
                    let mut p = t;
                    while p < bm.g.pages {
                        assert!(add(&bm, 0, size, p * PAGE, PAGE));
                        p += 4;
                    }
                });
            }
        });
        let bm = Bitmap::open(size, &v).unwrap();
        assert_eq!(query(&bm, 0, size, 0), Some((true, size)));
        for c in 0..8 {
            assert!(bm.bit(g.full, c));
        }
    }
}
