// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Sparse page-protection table: one protection byte per 4 KiB page of the process.
//!
//! Wine keeps this table as a 2-level array of 1 MiB blocks (one byte per page, one block
//! per 4 GiB of address space) and fills it with `memset` for every view it creates, so a
//! process that *reserves* a lot of address space pays for it in memory although nothing is
//! committed: Chromium/V8 reserve ~1.4 TiB per process (the V8 sandbox, pointer cages,
//! PartitionAlloc pools), which is ~370 MB of dirty table per process.
//!
//! Here a block covers [`BLOCK_PAGES`] pages (256 MiB of address space, 64 KiB of table)
//! and is either *uniform* (every page has the same byte, stored in the directory entry, no
//! memory) or *private* (a 64 KiB array). A write that covers a whole block makes it
//! uniform again (its array is replaced by fresh zero pages and kept for reuse); a write
//! that would not change a uniform block does nothing; only a write that really splits a
//! block allocates. Reads never allocate.
//!
//! Concurrency (as in Wine): writers are serialized by the caller (Wine's virtual mutex);
//! readers may run concurrently and see each byte either before or after a write. Arrays are
//! never unmapped, so a reader holding a stale pointer reads valid memory.

use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Pages per block (256 MiB of address space with 4 KiB pages).
pub const BLOCK_SHIFT: usize = 16;
pub const BLOCK_PAGES: usize = 1 << BLOCK_SHIFT;
const MASK: usize = BLOCK_PAGES - 1;

/// One block: uniform value, or a private array.
enum Block {
    Uniform(u8),
    Private(*mut u8),
}

/// Directory entry encoding: 0 = uniform 0 (never touched); `(v << 8) | 1` = uniform `v`;
/// anything else = pointer to a private array (page aligned, so bit 0 is clear).
fn decode(e: usize) -> Block {
    if e == 0 || e & 1 == 1 {
        Block::Uniform((e >> 8) as u8)
    } else {
        Block::Private(e as *mut u8)
    }
}

fn uniform(v: u8) -> usize {
    if v == 0 { 0 } else { ((v as usize) << 8) | 1 }
}

fn anon(size: usize) -> *mut u8 {
    // SAFETY: plain anonymous mapping; checked below.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        // Wine would have crashed on a NULL table block too; say why before dying.
        let msg = b"vmmate-ntmem: out of memory for the page protection table\n";
        // SAFETY: writing a static buffer to stderr.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
            libc::abort();
        }
    }
    p.cast()
}

/// Replace `size` bytes at `p` (an earlier `anon` mapping) with fresh zero pages: the old
/// pages are released, the address stays valid.
fn rezero(p: *mut u8, size: usize) {
    // SAFETY: `p..p+size` is a private anonymous mapping we own.
    let r = unsafe {
        libc::mmap(
            p.cast(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if r == libc::MAP_FAILED {
        // Could not release: keep the (valid) old pages, zeroed by hand.
        // SAFETY: as above.
        unsafe { ptr::write_bytes(p, 0, size) };
    }
}

pub struct Table {
    dir: *const AtomicUsize,
    /// Released arrays, per block, for reuse when the block splits again.
    spare: *mut usize,
    blocks: usize,
}

// SAFETY: the raw arrays are only written under the caller's lock (see module docs);
// readers use atomic loads of the directory.
unsafe impl Sync for Table {}
// SAFETY: Table has no thread affinity: it owns its reserved arrays, and moving it moves that ownership.
unsafe impl Send for Table {}

impl Table {
    /// A table for pages `0..limit_pages`. Reserves the directory (8 bytes per block,
    /// touched only where used).
    pub fn new(limit_pages: usize) -> Table {
        let blocks = (limit_pages >> BLOCK_SHIFT) + 1;
        let bytes = blocks * core::mem::size_of::<usize>();
        Table {
            dir: anon(bytes).cast(),
            spare: anon(bytes).cast(),
            blocks,
        }
    }

    /// [`Table::new`], with the table itself in its own (never freed) mapping: for the
    /// process-wide table, without an allocator.
    pub fn new_in_mmap(limit_pages: usize) -> *mut Table {
        let p: *mut Table = anon(core::mem::size_of::<Table>()).cast();
        // SAFETY: fresh, page-aligned, large enough.
        unsafe { p.write(Table::new(limit_pages)) };
        p
    }

    fn entry(&self, b: usize) -> &AtomicUsize {
        debug_assert!(b < self.blocks);
        // SAFETY: b < blocks, the directory has `blocks` entries.
        unsafe { &*self.dir.add(b) }
    }

    fn load(&self, b: usize) -> Block {
        decode(self.entry(b).load(Ordering::Acquire))
    }

    /// Protection byte of page `idx` (0 beyond the table, like Wine).
    #[inline]
    pub fn get(&self, idx: usize) -> u8 {
        let b = idx >> BLOCK_SHIFT;
        if b >= self.blocks {
            return 0;
        }
        match self.load(b) {
            Block::Uniform(v) => v,
            // SAFETY: private arrays have BLOCK_PAGES bytes.
            Block::Private(p) => unsafe { *p.add(idx & MASK) },
        }
    }

    /// OR of the bytes of pages `idx..idx+n` (a host page made of `n` guest pages).
    pub fn get_union(&self, idx: usize, n: usize) -> u8 {
        (idx..idx + n).fold(0, |acc, i| acc | self.get(i))
    }

    /// Number of pages from `start` (at most `count`) whose byte equals the first page's
    /// byte under `mask`; the first page's byte is returned too.
    pub fn range_pages(&self, start: usize, count: usize, mask: u8) -> (usize, u8) {
        let first = self.get(start);
        let end = start.saturating_add(count);
        let mut idx = start;
        while idx < end {
            let b = idx >> BLOCK_SHIFT;
            let block_end = ((b + 1) << BLOCK_SHIFT).min(end);
            if b >= self.blocks {
                // Beyond the table every byte is 0.
                if first & mask != 0 {
                    return (idx - start, first);
                }
                idx = end;
                continue;
            }
            match self.load(b) {
                Block::Uniform(v) => {
                    if (v ^ first) & mask != 0 {
                        return (idx - start, first);
                    }
                }
                Block::Private(p) => {
                    // SAFETY: indices stay within this block's array.
                    let bytes =
                        unsafe { core::slice::from_raw_parts(p.add(idx & MASK), block_end - idx) };
                    if let Some(i) = first_diff(bytes, first, mask) {
                        return (idx - start + i, first);
                    }
                }
            }
            idx = block_end;
        }
        (count, first)
    }

    /// V3: host pages of `per` guest pages each (a power of two up to
    /// [`BLOCK_PAGES`]), from page `idx` (a multiple of `per`) up to page `end` (`idx` plus a
    /// multiple of `per`), whose effective byte `(union & !clear) | set` equals the first host
    /// page's: the run's length in host pages (0 when `idx >= end`) and that byte. A uniform block
    /// counts as a whole without reading its pages. A partial last host page counts as one, so
    /// the result is at least 1 whenever `idx < end`.
    pub fn host_runs(&self, idx: usize, end: usize, per: usize, set: u8, clear: u8) -> (usize, u8) {
        debug_assert!(per.is_power_of_two() && per <= BLOCK_PAGES && idx.is_multiple_of(per));
        let eff = |v: u8| (v & !clear) | set;
        let first = eff(self.get_union(idx, per));
        let mut p = idx;
        while p < end {
            let b = p >> BLOCK_SHIFT;
            let block_end = ((b + 1) << BLOCK_SHIFT).min(end);
            if b >= self.blocks {
                // beyond the table every byte is 0
                if eff(0) != first {
                    break;
                }
                p = end;
                continue;
            }
            match self.load(b) {
                Block::Uniform(v) => {
                    if eff(v) != first {
                        break;
                    }
                    p = block_end;
                }
                Block::Private(a) => {
                    // SAFETY: `p..block_end` lies inside block `b`, whose array has BLOCK_PAGES bytes.
                    let bytes =
                        unsafe { core::slice::from_raw_parts(a.add(p & MASK), block_end - p) };
                    let same = bytes
                        .chunks(per)
                        .take_while(|h| eff(h.iter().fold(0, |u, &x| u | x)) == first)
                        .count();
                    p += same * per;
                    if p < block_end {
                        break;
                    }
                }
            }
        }
        ((p.min(end) - idx).div_ceil(per), first)
    }

    /// V3: NtGetWriteWatch's scan, Wine's loop in one call: the pages of `start..end`
    /// whose byte lacks `bit`, in order, into `out` (pages past the table read 0, so they count).
    /// Returns how many were stored and the page the scan stopped at: `end`, or the page after the
    /// last one stored once `out` is full. Watched uniform blocks are skipped whole and private
    /// arrays 8 bytes at a time.
    pub fn scan_clear(
        &self,
        start: usize,
        end: usize,
        bit: u8,
        out: &mut [usize],
    ) -> (usize, usize) {
        const ONES: u64 = 0x0101_0101_0101_0101;
        let all = ONES * bit as u64;
        let mut n = 0;
        let mut p = start;
        while p < end && n < out.len() {
            let b = p >> BLOCK_SHIFT;
            let block_end = ((b + 1) << BLOCK_SHIFT).min(end);
            let v = if b >= self.blocks {
                Some(0)
            } else {
                match self.load(b) {
                    Block::Uniform(v) => Some(v),
                    Block::Private(a) => {
                        // SAFETY: `p..block_end` lies inside block `b`'s array.
                        let bytes =
                            unsafe { core::slice::from_raw_parts(a.add(p & MASK), block_end - p) };
                        let mut i = 0;
                        while i < bytes.len() && n < out.len() {
                            if i + 8 <= bytes.len() {
                                let w = u64::from_ne_bytes(
                                    bytes[i..i + 8].try_into().unwrap_or([0; 8]),
                                );
                                if w & all == all {
                                    i += 8;
                                    continue;
                                }
                            }
                            if bytes[i] & bit == 0 {
                                out[n] = p + i;
                                n += 1;
                            }
                            i += 1;
                        }
                        p += i;
                        None
                    }
                }
            };
            if let Some(v) = v {
                if v & bit != 0 {
                    p = block_end;
                } else {
                    let k = (block_end - p).min(out.len() - n);
                    for (j, o) in out[n..n + k].iter_mut().enumerate() {
                        *o = p + j;
                    }
                    n += k;
                    p += k;
                }
            }
        }
        (n, p)
    }

    /// Make block `b` private (it is uniform `v` now) and return its array.
    fn split(&self, b: usize, v: u8) -> *mut u8 {
        // SAFETY: b < blocks; spare is only touched by writers (serialized).
        let spare = unsafe { &mut *self.spare.add(b) };
        let p = if *spare != 0 {
            core::mem::replace(spare, 0) as *mut u8
        } else {
            anon(BLOCK_PAGES)
        };
        if v != 0 {
            // SAFETY: fresh array of BLOCK_PAGES bytes, not yet published.
            unsafe { ptr::write_bytes(p, v, BLOCK_PAGES) };
        }
        self.entry(b).store(p as usize, Ordering::Release);
        p
    }

    /// Make block `b` uniform `v`, releasing its array if it had one.
    fn unify(&self, b: usize, v: u8) {
        let old = self.entry(b).swap(uniform(v), Ordering::AcqRel);
        if let Block::Private(p) = decode(old) {
            rezero(p, BLOCK_PAGES);
            // SAFETY: as in `split`.
            unsafe { *self.spare.add(b) = p as usize };
        }
    }

    /// Apply `f` to pages `start..end`, block by block. `f` maps an old byte to a new one;
    /// whole blocks and unchanged uniform blocks never allocate.
    fn update(&self, start: usize, end: usize, f: impl Fn(u8) -> u8) {
        let end = end.min(self.blocks << BLOCK_SHIFT);
        let mut idx = start;
        while idx < end {
            let b = idx >> BLOCK_SHIFT;
            let block_end = ((b + 1) << BLOCK_SHIFT).min(end);
            let whole = idx & MASK == 0 && block_end - idx == BLOCK_PAGES;
            match self.load(b) {
                Block::Uniform(v) => {
                    let nv = f(v);
                    if nv != v {
                        if whole {
                            self.unify(b, nv);
                        } else {
                            let p = self.split(b, v);
                            // SAFETY: within this block's array.
                            unsafe { ptr::write_bytes(p.add(idx & MASK), nv, block_end - idx) };
                        }
                    }
                }
                Block::Private(p) => {
                    // SAFETY: within this block's array.
                    let bytes = unsafe {
                        core::slice::from_raw_parts_mut(p.add(idx & MASK), block_end - idx)
                    };
                    if whole {
                        let v = f(bytes[0]);
                        if bytes.iter().all(|&x| f(x) == v) {
                            self.unify(b, v);
                            idx = block_end;
                            continue;
                        }
                    }
                    for x in bytes.iter_mut() {
                        *x = f(*x);
                    }
                }
            }
            idx = block_end;
        }
    }

    /// Set pages `start..end` to `v`.
    pub fn set(&self, start: usize, end: usize, v: u8) {
        self.update(start, end, |_| v);
    }

    /// Set and clear bits of pages `start..end`.
    pub fn set_bits(&self, start: usize, end: usize, set: u8, clear: u8) {
        self.update(start, end, |x| (x & !clear) | set);
    }

    /// Add `ww` to every page of `start..end` that is executable (`exec`) and writable
    /// (`write`); true if there was such a page.
    pub fn exec_write_protect(
        &self,
        start: usize,
        end: usize,
        exec: u8,
        write: u8,
        ww: u8,
    ) -> bool {
        let hit = |x: u8| x & exec != 0 && x & write != 0;
        let mut any = false;
        let end_c = end.min(self.blocks << BLOCK_SHIFT);
        let mut idx = start;
        while idx < end_c && !any {
            let b = idx >> BLOCK_SHIFT;
            let block_end = ((b + 1) << BLOCK_SHIFT).min(end_c);
            any = match self.load(b) {
                Block::Uniform(v) => hit(v),
                Block::Private(p) => {
                    // SAFETY: block `b`'s private array has 1 << BLOCK_SHIFT entries and block_end <= (b + 1) << BLOCK_SHIFT, so idx & MASK .. + (block_end - idx) stays inside it.
                    unsafe { core::slice::from_raw_parts(p.add(idx & MASK), block_end - idx) }
                        .iter()
                        .any(|&x| hit(x))
                }
            };
            idx = block_end;
        }
        if any {
            self.update(start, end, |x| if hit(x) { x | ww } else { x });
        }
        any
    }

    /// Blocks that currently hold an array (memory: 64 KiB each).
    pub fn private_blocks(&self) -> usize {
        (0..self.blocks)
            .filter(|&b| matches!(self.load(b), Block::Private(_)))
            .count()
    }
}

/// Index of the first byte of `bytes` that differs from `first` under `mask`.
fn first_diff(bytes: &[u8], first: u8, mask: u8) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let want = ONES * first as u64;
    let m = ONES * mask as u64;
    let (chunks, _) = bytes.as_chunks::<8>();
    let mut base = 0;
    for c in chunks {
        let w = u64::from_ne_bytes(*c);
        if (w ^ want) & m != 0 {
            break;
        }
        base += 8;
    }
    bytes[base..]
        .iter()
        .position(|&x| (x ^ first) & mask != 0)
        .map(|i| base + i)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Naive model: one byte per page.
    struct Model(Vec<u8>);

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn whole_reservations_cost_nothing() {
        // 1 TiB reserved at 4 TiB, as the V8 sandbox does: no array at all.
        let t = Table::new(1 << 35);
        let start = (4usize << 40) >> 12;
        let pages = (1usize << 40) >> 12;
        t.set(start, start + pages, 0x41);
        assert_eq!(t.private_blocks(), 0);
        assert_eq!(t.get(start), 0x41);
        assert_eq!(t.get(start + pages - 1), 0x41);
        assert_eq!(t.get(start + pages), 0);
        assert_eq!(t.range_pages(start, pages, 0xff), (pages, 0x41));
        // Commit one page in the middle: one block splits.
        t.set_bits(start + 12345, start + 12346, 0x80, 0);
        assert_eq!(t.private_blocks(), 1);
        assert_eq!(t.get(start + 12345), 0xc1);
        assert_eq!(t.range_pages(start, pages, 0xff), (12345, 0x41));
        // Free it all: back to nothing.
        t.set(start, start + pages, 0);
        assert_eq!(t.private_blocks(), 0);
        assert_eq!(t.get(start + 12345), 0);
        // A partial write of the value a block already has does not split it.
        t.set(start, start + 3 * BLOCK_PAGES, 7);
        t.set(start + 5, start + 9, 7);
        t.set_bits(start + 5, start + 9, 3, 0);
        assert_eq!(t.private_blocks(), 0);
    }

    #[test]
    fn beyond_the_table() {
        let t = Table::new(BLOCK_PAGES * 2 - 1);
        assert_eq!(t.get(usize::MAX >> 1), 0);
        t.set(BLOCK_PAGES, BLOCK_PAGES * 4, 9); // clamped
        assert_eq!(t.get(BLOCK_PAGES * 2 - 1), 9);
        assert_eq!(t.get(BLOCK_PAGES * 3), 0);
    }

    #[test]
    fn matches_a_flat_table() {
        let pages = BLOCK_PAGES * 5;
        let t = Table::new(pages - 1);
        let mut m = Model(vec![0; pages]);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for round in 0..4000 {
            let a = (rng(&mut seed) as usize) % pages;
            let len = match rng(&mut seed) % 4 {
                0 => 1 + (rng(&mut seed) as usize) % 16,
                1 => 1 + (rng(&mut seed) as usize) % 4096,
                2 => BLOCK_PAGES * (1 + (rng(&mut seed) as usize) % 3),
                _ => pages,
            };
            let (a, b) = if len >= pages {
                (0, pages)
            } else {
                (a, (a + len).min(pages))
            };
            let v = (rng(&mut seed) % 4) as u8 * 0x11;
            match rng(&mut seed) % 3 {
                0 => {
                    t.set(a, b, v);
                    m.0[a..b].fill(v);
                }
                1 => {
                    let (s, c) = (v & 0x30, (v >> 1) & 0x0c);
                    t.set_bits(a, b, s, c);
                    m.0[a..b].iter_mut().for_each(|x| *x = (*x & !c) | s);
                }
                _ => {
                    let got = t.exec_write_protect(a, b, 0x10, 0x22, 0x08);
                    let mut want = false;
                    for x in &mut m.0[a..b] {
                        if *x & 0x10 != 0 && *x & 0x22 != 0 {
                            *x |= 0x08;
                            want = true;
                        }
                    }
                    assert_eq!(got, want, "round {round}");
                }
            }
            // Spot checks plus a range query.
            for _ in 0..8 {
                let i = (rng(&mut seed) as usize) % pages;
                assert_eq!(t.get(i), m.0[i], "round {round} page {i}");
            }
            let s = (rng(&mut seed) as usize) % pages;
            let c = 1 + (rng(&mut seed) as usize) % (pages - s);
            let mask = [0xff, 0x0f, 0x30][(rng(&mut seed) % 3) as usize];
            let want = m.0[s..s + c]
                .iter()
                .position(|&x| (x ^ m.0[s]) & mask != 0)
                .unwrap_or(c);
            assert_eq!(t.range_pages(s, c, mask), (want, m.0[s]), "round {round}");
        }
        for (i, &x) in m.0.iter().enumerate() {
            assert_eq!(t.get(i), x);
        }
        t.set(0, pages, 0);
        assert_eq!(t.private_blocks(), 0);
    }

    /// Wine's loops over the flat model: mprotect_range's run of equal host pages, and
    /// NtGetWriteWatch's scan.
    fn model_run(m: &[u8], idx: usize, end: usize, per: usize, set: u8, clear: u8) -> (usize, u8) {
        let host = |h: usize| {
            let u = (h..h + per).fold(0, |a, i| a | m.get(i).copied().unwrap_or(0));
            (u & !clear) | set
        };
        let first = host(idx);
        let mut h = idx;
        while h < end && host(h) == first {
            h += per;
        }
        ((h - idx) / per, first)
    }

    fn model_scan(m: &[u8], start: usize, end: usize, bit: u8, max: usize) -> (Vec<usize>, usize) {
        let mut out = Vec::new();
        let mut p = start;
        while out.len() < max && p < end {
            if m.get(p).copied().unwrap_or(0) & bit == 0 {
                out.push(p);
            }
            p += 1;
        }
        (out, p)
    }

    #[test]
    fn a_partial_last_host_page_is_one_run() {
        let t = Table::new(BLOCK_PAGES * 2);
        t.set(0, 6, 0x03);
        assert_eq!(t.host_runs(0, 7, 4, 0, 0), (2, 0x03));
        t.set(BLOCK_PAGES, BLOCK_PAGES + 6, 0x41);
        assert_eq!(
            t.host_runs(BLOCK_PAGES + 4, BLOCK_PAGES + 6, 4, 0, 0),
            (1, 0x41)
        );
        assert_eq!(t.host_runs(8, 8, 4, 0, 0).0, 0);
    }

    #[test]
    fn runs_and_scan_match_a_flat_table() {
        let pages = BLOCK_PAGES * 3;
        let t = Table::new(pages - 1);
        let mut m = vec![0u8; pages];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..3000 {
            let a = (rng(&mut seed) as usize) % pages;
            let len = match rng(&mut seed) % 3 {
                0 => 1 + (rng(&mut seed) as usize) % 64,
                1 => 1 + (rng(&mut seed) as usize) % 8192,
                _ => BLOCK_PAGES,
            };
            let b = (a + len).min(pages);
            let v = [0x00, 0x40, 0x41, 0x03, 0x43][(rng(&mut seed) % 5) as usize];
            t.set(a, b, v);
            m[a..b].fill(v);
            for per in [1usize, 4] {
                let idx = ((rng(&mut seed) as usize) % pages) & !(per - 1);
                let max_end = pages + 2 * BLOCK_PAGES;
                let end = (idx + per * (1 + (rng(&mut seed) as usize) % (2 * BLOCK_PAGES / per)))
                    .min(max_end & !(per - 1));
                let (set, clear) =
                    [(0, 0), (0, 0x40), (0x01, 0), (0x02, 0x40)][(rng(&mut seed) % 4) as usize];
                assert_eq!(
                    t.host_runs(idx, end, per, set, clear),
                    model_run(&m, idx, end, per, set, clear),
                    "round {round} per {per} {idx}..{end}"
                );
            }
            let s = (rng(&mut seed) as usize) % pages;
            let e = (s + 1 + (rng(&mut seed) as usize) % (2 * BLOCK_PAGES)).min(pages + 100);
            let max = [1usize, 7, 64, 1 << 20][(rng(&mut seed) % 4) as usize];
            let mut out = vec![0usize; max];
            let (n, stop) = t.scan_clear(s, e, 0x40, &mut out);
            let (want, want_stop) = model_scan(&m, s, e, 0x40, max);
            assert_eq!(
                (&out[..n], stop),
                (&want[..], want_stop),
                "round {round} scan {s}..{e} max {max}"
            );
        }
    }

    #[test]
    fn runs_skip_uniform_blocks() {
        let t = Table::new(BLOCK_PAGES * 64);
        t.set(0, BLOCK_PAGES * 40, 0x41);
        assert_eq!(
            t.host_runs(0, BLOCK_PAGES * 40, 4, 0, 0),
            (BLOCK_PAGES * 10, 0x41)
        );
        assert_eq!(
            t.host_runs(0, BLOCK_PAGES * 41, 4, 0, 0),
            (BLOCK_PAGES * 10, 0x41)
        );
        assert_eq!(
            t.host_runs(0, BLOCK_PAGES * 41, 4, 0, 0x41),
            (BLOCK_PAGES * 41 / 4, 0)
        );
        // one page in a host page changes the union of that host page only
        t.set(BLOCK_PAGES * 2 + 5, BLOCK_PAGES * 2 + 6, 0x43);
        assert_eq!(
            t.host_runs(0, BLOCK_PAGES * 40, 4, 0, 0),
            (BLOCK_PAGES * 2 / 4 + 1, 0x41)
        );
        assert_eq!(
            t.host_runs(BLOCK_PAGES * 2 + 4, BLOCK_PAGES * 40, 4, 0, 0),
            (1, 0x43)
        );
        assert_eq!(t.host_runs(8, 8, 4, 0, 0).0, 0);
        // a watched uniform range has nothing to report; past the table every page counts
        let mut out = [0usize; 4];
        assert_eq!(
            t.scan_clear(0, BLOCK_PAGES * 2, 0x40, &mut out),
            (0, BLOCK_PAGES * 2)
        );
        let far = BLOCK_PAGES * 100;
        assert_eq!(t.scan_clear(far, far + 10, 0x40, &mut out), (4, far + 4));
        assert_eq!(out, [far, far + 1, far + 2, far + 3]);
    }

    #[test]
    fn union_of_host_page() {
        let t = Table::new(BLOCK_PAGES);
        t.set(8, 9, 0x01);
        t.set(10, 11, 0x40);
        assert_eq!(t.get_union(8, 4), 0x41);
        assert_eq!(t.get_union(12, 4), 0);
    }
}
