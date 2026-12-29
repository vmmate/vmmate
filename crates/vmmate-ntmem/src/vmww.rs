// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Write watches per 4 KiB page on hosts with larger pages (16 KiB on arm64 macOS);
//! docs/designs/rust-vm.md section 4.2.
//!
//! A 4 KiB page is *armed* while its `VPROT_WRITEWATCH` bit is set (not written since the last
//! reset). The host page is write-protected while any of its 4 KiB pages is armed. Wine cleared
//! the bit of the whole host page on the first write fault, so one written 4 KiB page reported
//! four. Here the first write fault clears only the faulting 4 KiB page, takes a *fingerprint*
//! (a 64-bit hash of the contents) of every other armed page of the host page, and then the
//! host page is made writable. A page is reported written when its bit is clear, or when it has
//! a fingerprint and its contents no longer hash to it. Fingerprints cost 16 bytes per page
//! (not a 4 KiB snapshot): the .NET GC's heaps are large and mostly armed.
//!
//! Deviation (documented in the design): a store of the bytes already in a page that is only
//! fingerprinted is not reported; Windows reports it. When the table cannot grow, the siblings
//! are reported written instead (a false positive is safe for every consumer).
//!
//! On 4 KiB hosts nothing here is used: a host page has no siblings.
//!
//! Every function runs under Wine's virtual mutex, the fault path included (Wine takes it in its
//! signal handler); memory comes from anonymous mappings only.

use core::ptr;

use crate::vmquery::{
    PAGE_SHIFT, VPROT_COMMITTED, VPROT_GUARD, VPROT_WRITE, VPROT_WRITECOPY, VPROT_WRITEWATCH,
};
use crate::vprot::Table;

/// Empty / deleted key markers (page indices are never 0 or u64::MAX in a user address space).
const EMPTY: u64 = 0;
const TOMB: u64 = u64::MAX;
/// Largest table: 2^22 entries (64 MiB), fingerprints for 16 GiB of armed pages.
const MAX_CAP: usize = 1 << 22;

#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    key: u64,
    fp: u64,
}

/// Fingerprints by 4 KiB page index (open addressing, linear probing).
pub struct Prints {
    slots: *mut Slot,
    cap: usize,
    live: usize,
    used: usize, // live + tombstones
    /// Pages reported written because the table could not grow.
    pub overflows: u64,
    /// Fingerprints taken / compared.
    pub taken: u64,
    pub compared: u64,
}

// SAFETY: only used under the caller's lock.
unsafe impl Send for Prints {}
// SAFETY: Prints has no thread affinity: it owns its buffers and is only touched under the caller's lock.
unsafe impl Sync for Prints {}

impl Default for Prints {
    fn default() -> Self {
        Self::new()
    }
}

fn anon(size: usize) -> *mut u8 {
    // SAFETY: plain anonymous mapping, checked.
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
        ptr::null_mut()
    } else {
        p.cast()
    }
}

#[inline]
fn hash_key(k: u64) -> usize {
    (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20) as usize
}

impl Prints {
    pub const fn new() -> Prints {
        Prints {
            slots: ptr::null_mut(),
            cap: 0,
            live: 0,
            used: 0,
            overflows: 0,
            taken: 0,
            compared: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    // the table is only touched under the caller's lock (module docs)
    #[allow(
        clippy::mut_from_ref,
        reason = "the table is raw storage, only touched under the caller's lock"
    )]
    fn slot(&self, i: usize) -> &mut Slot {
        // SAFETY: i < cap; the table is ours (caller's lock).
        unsafe { &mut *self.slots.add(i) }
    }

    fn find(&self, key: u64) -> Option<usize> {
        if self.cap == 0 {
            return None;
        }
        let mask = self.cap - 1;
        let mut i = hash_key(key) & mask;
        loop {
            match self.slot(i).key {
                EMPTY => return None,
                k if k == key => return Some(i),
                _ => i = (i + 1) & mask,
            }
        }
    }

    pub fn get(&self, page: usize) -> Option<u64> {
        self.find(page as u64).map(|i| self.slot(i).fp)
    }

    /// Grow (or clean tombstones) so that one more key fits under 1/2 load.
    fn reserve(&mut self) -> bool {
        if (self.used + 1) * 2 <= self.cap {
            return true;
        }
        let cap = if self.cap == 0 {
            4096
        } else if (self.live + 1) * 4 <= self.cap {
            self.cap // mostly tombstones: rehash at the same size
        } else {
            self.cap * 2
        };
        if cap > MAX_CAP {
            return false;
        }
        let bytes = cap * core::mem::size_of::<Slot>();
        let n: *mut Slot = anon(bytes).cast();
        if n.is_null() {
            return false;
        }
        let (old, old_cap) = (self.slots, self.cap);
        self.slots = n;
        self.cap = cap;
        self.used = 0;
        self.live = 0;
        for i in 0..old_cap {
            // SAFETY: old table has old_cap slots.
            let s = unsafe { *old.add(i) };
            if s.key != EMPTY && s.key != TOMB {
                self.put_new(s.key, s.fp);
            }
        }
        if !old.is_null() {
            // SAFETY: our old mapping.
            unsafe { libc::munmap(old.cast(), old_cap * core::mem::size_of::<Slot>()) };
        }
        true
    }

    fn put_new(&mut self, key: u64, fp: u64) {
        let mask = self.cap - 1;
        let mut i = hash_key(key) & mask;
        loop {
            let k = self.slot(i).key;
            if k == EMPTY || k == TOMB {
                if k == EMPTY {
                    self.used += 1;
                }
                *self.slot(i) = Slot { key, fp };
                self.live += 1;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    /// Store a fingerprint; false if the table cannot grow.
    pub fn put(&mut self, page: usize, fp: u64) -> bool {
        if let Some(i) = self.find(page as u64) {
            self.slot(i).fp = fp;
            return true;
        }
        if !self.reserve() {
            return false;
        }
        self.put_new(page as u64, fp);
        true
    }

    pub fn remove(&mut self, page: usize) -> bool {
        match self.find(page as u64) {
            Some(i) => {
                self.slot(i).key = TOMB;
                self.live -= 1;
                true
            }
            None => false,
        }
    }
}

/// 64-bit fingerprint of a 4 KiB page: four independent multiply-xor lanes over its 512 words
/// (each step a bijection of the lane state for a given word, so one changed word always
/// changes its lane), then mixed.
///
/// # Safety
/// `p` points to 4096 readable bytes, 8-byte aligned.
pub unsafe fn fingerprint(p: *const u8) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let w = p as *const u64;
    let mut h = [
        0x243f_6a88_85a3_08d3u64,
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
    ];
    let mut i = 0;
    while i < 512 {
        for (l, hl) in h.iter_mut().enumerate() {
            // SAFETY: i + l < 512 words inside the page.
            let x = unsafe { w.add(i + l).read_volatile() };
            *hl = (*hl ^ x).rotate_left(29).wrapping_mul(K);
        }
        i += 4;
    }
    let mut r = h[0];
    for &x in &h[1..] {
        r = (r ^ x.rotate_left(17)).wrapping_mul(0xff51_afd7_ed55_8ccd);
        r ^= r >> 32;
    }
    r
}

#[inline]
fn writable(v: u8) -> bool {
    v & VPROT_COMMITTED != 0 && v & VPROT_GUARD == 0 && v & (VPROT_WRITE | VPROT_WRITECOPY) != 0
}

/// A write fault at `addr` in a host page of `host_size` bytes that has armed pages. Returns
/// true when the caller should make the host page writable (ignoring write watches) and retry:
/// the faulting 4 KiB page is semantically writable. Its armed bit is cleared; every other armed
/// page of the host page gets a fingerprint (or, if the table is full, is marked written).
pub fn fault(prints: &mut Prints, table: &Table, addr: usize, host_size: usize) -> bool {
    let page = addr >> PAGE_SHIFT;
    let per_host = host_size >> PAGE_SHIFT;
    let first = (addr & !(host_size - 1)) >> PAGE_SHIFT;
    let v = table.get(page);
    if !writable(v) {
        return false;
    }
    if v & VPROT_WRITEWATCH != 0 {
        table.set_bits(page, page + 1, 0, VPROT_WRITEWATCH);
        prints.remove(page);
    }
    for k in 0..per_host {
        let p = first + k;
        if p == page || table.get(p) & VPROT_WRITEWATCH == 0 || prints.get(p).is_some() {
            continue;
        }
        // The host page is readable (write-protected only): hash it as it is now.
        // SAFETY: inside a committed, readable host page of this process.
        let fp = unsafe { fingerprint((p << PAGE_SHIFT) as *const u8) };
        prints.taken += 1;
        if !prints.put(p, fp) {
            prints.overflows += 1;
            table.set_bits(p, p + 1, 0, VPROT_WRITEWATCH);
        }
    }
    true
}

/// Is page `p` (index) written since its last reset?
fn written(prints: &mut Prints, table: &Table, p: usize, per_host: usize) -> bool {
    if table.get(p) & VPROT_WRITEWATCH == 0 {
        return true;
    }
    let Some(fp) = prints.get(p) else {
        return false;
    };
    let _ = per_host;
    prints.compared += 1;
    // SAFETY: fingerprinted pages are in writable (relaxed) host pages (see settle).
    unsafe { fingerprint((p << PAGE_SHIFT) as *const u8) != fp }
}

/// NtGetWriteWatch's scan of `[base, base+size)` (4 KiB aligned): stores up to `max` written page
/// addresses into `out` and returns (count, bytes scanned). With `reset`, the scanned pages are
/// armed again and lose their fingerprints (the caller re-protects them).
pub fn collect(
    prints: &mut Prints,
    table: &Table,
    base: usize,
    size: usize,
    out: &mut [usize],
    reset: bool,
    host_size: usize,
) -> (usize, usize) {
    let per_host = (host_size >> PAGE_SHIFT).max(1);
    let (start, end) = (base >> PAGE_SHIFT, (base + size) >> PAGE_SHIFT);
    let (mut n, mut p) = (0, start);
    if prints.is_empty() && crate::vprot_runs_on() {
        // V3: no fingerprint lives, so written = the write-watch bit is clear (one range scan)
        (n, p) = table.scan_clear(start, end, VPROT_WRITEWATCH, out);
        for a in out[..n].iter_mut() {
            *a <<= PAGE_SHIFT;
        }
    }
    while n < out.len() && p < end {
        if written(prints, table, p, per_host) {
            out[n] = p << PAGE_SHIFT;
            n += 1;
        }
        p += 1;
    }
    if reset {
        forget(prints, start, p);
        table.set_bits(start, p, VPROT_WRITEWATCH, 0);
    }
    (n, (p - start) << PAGE_SHIFT)
}

/// Drop the fingerprints of pages `start..end` (indices).
pub fn forget(prints: &mut Prints, start: usize, end: usize) {
    if prints.is_empty() {
        return;
    }
    if end - start > prints.cap {
        // a huge range: walk the table instead
        for i in 0..prints.cap {
            let s = prints.slot(i);
            if s.key != EMPTY
                && s.key != TOMB
                && (s.key as usize) >= start
                && (s.key as usize) < end
            {
                s.key = TOMB;
                prints.live -= 1;
            }
        }
    } else {
        for p in start..end {
            prints.remove(p);
        }
    }
}

/// The host protection of the host pages around pages `start..end` (indices) is about to be
/// recomputed (write-protected again while any page is armed): every fingerprinted page there is
/// judged now, while it is still readable (written if its contents changed), and loses its
/// fingerprint: from now on writes to it fault again. So fingerprints only live while their host
/// page is writable.
pub fn settle(prints: &mut Prints, table: &Table, start: usize, end: usize, host_size: usize) {
    if prints.is_empty() {
        return;
    }
    let per = (host_size >> PAGE_SHIFT).max(1);
    let (start, end) = (start & !(per - 1), (end + per - 1) & !(per - 1));
    let judge = |prints: &mut Prints, p: usize, fp: u64| {
        // SAFETY: a fingerprint only exists while its host page is writable (relaxed): every
        // other change of its protection goes through mprotect_range, which settles first, or
        // through release (decommit/free). The page byte may already say otherwise: callers
        // update it before re-protecting.
        let changed = unsafe { fingerprint((p << PAGE_SHIFT) as *const u8) } != fp;
        prints.compared += 1;
        if changed {
            table.set_bits(p, p + 1, 0, VPROT_WRITEWATCH);
        }
    };
    if end - start <= prints.cap {
        for p in start..end {
            if let Some(fp) = prints.get(p) {
                judge(prints, p, fp);
                prints.remove(p);
            }
        }
    } else {
        for i in 0..prints.cap {
            let s = *prints.slot(i);
            if s.key != EMPTY
                && s.key != TOMB
                && (s.key as usize) >= start
                && (s.key as usize) < end
            {
                judge(prints, s.key as usize, s.fp);
                prints.slot(i).key = TOMB;
                prints.live -= 1;
            }
        }
    }
}

/// Pages `start..end` are decommitted or freed: drop their fingerprints; with `mark_written`, a
/// fingerprinted page that stays armed is marked written (its host page may have been writable
/// since the fingerprint, so its contents can no longer be checked).
pub fn release(prints: &mut Prints, table: &Table, start: usize, end: usize, mark_written: bool) {
    if prints.is_empty() {
        return;
    }
    if !mark_written {
        forget(prints, start, end);
    } else if end - start <= prints.cap {
        for p in start..end {
            if prints.remove(p) {
                table.set_bits(p, p + 1, 0, VPROT_WRITEWATCH);
            }
        }
    } else {
        for i in 0..prints.cap {
            let s = prints.slot(i);
            if s.key != EMPTY
                && s.key != TOMB
                && (s.key as usize) >= start
                && (s.key as usize) < end
            {
                let p = s.key as usize;
                s.key = TOMB;
                prints.live -= 1;
                table.set_bits(p, p + 1, 0, VPROT_WRITEWATCH);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmquery::VPROT_READ;

    const RW: u8 = VPROT_READ | VPROT_WRITE | VPROT_COMMITTED;

    struct Mem(*mut u8);
    impl Mem {
        fn new(size: usize) -> Mem {
            // a 64 KiB aligned buffer standing for a 16 KiB-host region
            let p = anon(size + 0x10000) as usize;
            Mem(((p + 0xffff) & !0xffff) as *mut u8)
        }
        fn idx(&self, off: usize) -> usize {
            (self.0 as usize + off) >> 12
        }
        fn write(&self, off: usize, v: u8) {
            // SAFETY: every `off` the tests pass is below the 0x2000 bytes asked for, inside the size + 64 KiB anonymous mapping.
            unsafe { *self.0.add(off) = v };
        }
    }

    #[test]
    fn hashes_differ() {
        let m = Mem::new(0x2000);
        // SAFETY: `m.0` is 64 KiB aligned with at least 0x2000 mapped, readable bytes (>= 4096).
        let a = unsafe { fingerprint(m.0) };
        m.write(0x123, 1);
        // SAFETY: `m.0` is 64 KiB aligned with at least 0x2000 mapped, readable bytes (>= 4096).
        let b = unsafe { fingerprint(m.0) };
        m.write(0x123, 0);
        assert_ne!(a, b);
        // SAFETY: `m.0` is 64 KiB aligned with at least 0x2000 mapped, readable bytes (>= 4096).
        assert_eq!(a, unsafe { fingerprint(m.0) });
        for off in [0, 8, 4088] {
            m.write(off, 0x5a);
            // SAFETY: `m.0` is 64 KiB aligned with at least 0x2000 mapped, readable bytes (>= 4096).
            assert_ne!(a, unsafe { fingerprint(m.0) });
            m.write(off, 0);
        }
    }

    #[test]
    fn per_4k_on_16k_host() {
        let t = Table::new(1 << 36);
        let mut pr = Prints::new();
        let m = Mem::new(0x10000);
        let base = m.0 as usize;
        let (s, e) = (m.idx(0), m.idx(0x10000));
        t.set(s, e, RW | VPROT_WRITEWATCH);
        // first write to page 1 of host page 0
        assert!(fault(&mut pr, &t, base + 0x1000, 0x4000));
        m.write(0x1000, 1);
        assert_eq!(pr.len(), 3);
        // page 2 written while the host page is writable (no fault), page 3 rewritten with its own bytes
        m.write(0x2000, 7);
        m.write(0x3000, 0);
        let mut out = [0usize; 16];
        let (n, scanned) = collect(&mut pr, &t, base, 0x10000, &mut out, true, 0x4000);
        assert_eq!(scanned, 0x10000);
        assert_eq!(&out[..n], &[base + 0x1000, base + 0x2000]);
        assert!(pr.is_empty());
        let (n, _) = collect(&mut pr, &t, base, 0x10000, &mut out, false, 0x4000);
        assert_eq!(n, 0);
        // a write to a page that is not writable is not a write-watch fault
        t.set(
            m.idx(0x4000),
            m.idx(0x5000),
            VPROT_READ | VPROT_COMMITTED | VPROT_WRITEWATCH,
        );
        assert!(!fault(&mut pr, &t, base + 0x4000, 0x4000));
        // count limit: scanned stops where the output is full
        t.set_bits(s, e, 0, VPROT_WRITEWATCH);
        let mut two = [0usize; 2];
        let (n, scanned) = collect(&mut pr, &t, base, 0x10000, &mut two, true, 0x4000);
        assert_eq!((n, scanned), (2, 0x2000));
        // release marks fingerprinted pages written
        t.set(s, e, RW | VPROT_WRITEWATCH);
        assert!(fault(&mut pr, &t, base + 0x8000, 0x4000));
        release(&mut pr, &t, m.idx(0x9000), m.idx(0xa000), true);
        // settle: page 10 changed, page 11 not; both lose their fingerprints, 11 stays armed
        m.write(0xa000, 9);
        settle(&mut pr, &t, m.idx(0xa000), m.idx(0xa001), 0x4000);
        assert!(pr.is_empty());
        assert_eq!(t.get(m.idx(0xa000)) & VPROT_WRITEWATCH, 0);
        assert_ne!(t.get(m.idx(0xb000)) & VPROT_WRITEWATCH, 0);
        t.set_bits(m.idx(0xa000), m.idx(0xa000) + 1, VPROT_WRITEWATCH, 0);
        m.write(0xa000, 0);
        let (n, _) = collect(&mut pr, &t, base + 0x8000, 0x4000, &mut out, false, 0x4000);
        assert_eq!(&out[..n], &[base + 0x8000, base + 0x9000]);
    }

    #[test]
    fn table_grows_and_cleans() {
        let mut pr = Prints::new();
        for i in 1..20_000usize {
            assert!(pr.put(i, i as u64 * 3));
        }
        for i in (1..20_000usize).step_by(2) {
            assert!(pr.remove(i));
        }
        for i in 1..20_000usize {
            assert_eq!(
                pr.get(i),
                if i % 2 == 1 { None } else { Some(i as u64 * 3) }
            );
        }
        for i in 20_000..60_000usize {
            assert!(pr.put(i, 1));
        }
        assert_eq!(pr.len(), 9_999 + 40_000);
        forget(&mut pr, 0, 70_000);
        assert!(pr.is_empty());
    }
}
