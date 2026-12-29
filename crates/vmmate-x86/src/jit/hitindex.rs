//! LOCKFREE-HITS: a second-level index of translated blocks that a thread reads
//! without the SharedJit lock ([`super::JitThread`]'s lock-free re-entry) when the indirect
//! table's slot for a rip holds another block. The table is direct-mapped (one slot per hash,
//! 65,536 slots): with a few hundred thousand live blocks (a large game: about 258,000) they evict each
//! other at every publish, and each miss of a block that exists took the lock only to find it
//! and put it back (2.51 M lock takes in one run, about 90 us of waiting each).
//!
//! Eight-way set-associative (128-byte sets: Apple's cache line), 16-byte (key, host) entries
//! written only under the lock with the indirect table's 16-byte store ([`super::table_store`],
//! single-copy atomic with FEAT_LSE2) after the block's code is complete, and read with 16-byte
//! loads and one load barrier: a reader sees an entry whole or not at all. The key is the rip
//! with the index's generation in bits 48-63, so emptying the whole index (a cache replacement,
//! a flush) is one generation step; the memory is zeroed only when the generation wraps. Rips
//! with any of those bits set (tier 2's T1_HEAD keys) are never indexed. The generation and the
//! set hash's multiplier sit in the 16 bytes before the sets, where the shared indirect stub
//! reads both with one LDP ([`Config::ind_probe`](super::Config::ind_probe),
//! docs/designs/x86-smc-hold.md "2.1 part 2"). Every path that takes
//! a block out of [`super::Jit`]'s blocks removes its entry under the lock (table_remove,
//! unindex, the clear); a reader validates what it found as for a table hit (the published
//! epoch, the host inside the code ranges of the cache current at that epoch). Prior art:
//! QEMU's lock-free QHT and tb_jmp_cache, box64's atomic jump table, DynamoRIO's shared
//! indirect-branch tables.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::table_store;

/// log2 of the number of sets.
pub(crate) const SET_BITS: u32 = 16;
pub(crate) const WAYS: usize = 8;
/// Bytes of the sets: 8 MiB (zero pages until touched).
const BYTES: usize = (16 * WAYS) << SET_BITS;
/// The header line before the sets: its last 16 bytes hold (generation, [`MUL`]).
const HEADER: usize = 128;
/// Where a key's generation starts.
pub(crate) const GEN_SHIFT: u32 = 48;
/// The set hash's multiplier (Fibonacci hashing; a set is the product's top [`SET_BITS`]).
const MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// The second-level index ([`self`]). Shared with threads that read it without the lock; its
/// writers hold the SharedJit lock.
pub(crate) struct HitIndex {
    /// The first set; `base[-2]` is the generation every live key carries (1..=0xffff) and
    /// `base[-1]` [`MUL`]: one 16-byte pair, so a reader's set address depends on the load that
    /// gave it the generation.
    base: *mut u64,
    /// The way a full set gives up next (round robin; under the lock).
    evict: AtomicU32,
}

// SAFETY: the memory is only accessed through 16-byte atomic loads and stores (and relaxed
// 8-byte key loads by the writer); writers are serialised by the SharedJit lock.
unsafe impl Send for HitIndex {}
// SAFETY: as above.
unsafe impl Sync for HitIndex {}

impl HitIndex {
    pub(crate) fn new() -> Self {
        // SAFETY: a non-zero size and a valid alignment.
        let mem = unsafe { std::alloc::alloc_zeroed(Self::layout()) };
        if mem.is_null() {
            std::alloc::handle_alloc_error(Self::layout());
        }
        // SAFETY: the sets start one header line into the allocation.
        let base = unsafe { mem.add(HEADER) } as *mut u64;
        // SAFETY: the header's last two words, before any reader has the index.
        unsafe {
            base.sub(2).write(1);
            base.sub(1).write(MUL);
        }
        HitIndex {
            base,
            evict: AtomicU32::new(0),
        }
    }

    fn layout() -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(HEADER + BYTES, 128).expect("the hit index's layout")
    }

    /// The first set's address, the stub's HostSlot::HitIndex (the header pair at -16).
    pub(crate) fn base(&self) -> usize {
        self.base as usize
    }

    /// The generation word in the header.
    fn generation(&self) -> &AtomicU64 {
        // SAFETY: the header's generation word, accessed only atomically once shared.
        unsafe { AtomicU64::from_ptr(self.base.sub(2)) }
    }

    /// The first word of `g`'s set (a hash unrelated to the table's, so blocks that share a
    /// table slot spread over sets).
    fn set(&self, g: u64) -> *mut u64 {
        let s = (g.wrapping_mul(MUL) >> (64 - SET_BITS)) as usize;
        // SAFETY: s < 1 << SET_BITS sets of 2 * WAYS words.
        unsafe { self.base.add(s * 2 * WAYS) }
    }

    /// `g` as stored, or None for a rip the index does not hold.
    fn key(&self, g: u64, generation: u64) -> Option<u64> {
        (g != 0 && g >> GEN_SHIFT == 0).then_some(g | generation << GEN_SHIFT)
    }

    /// The host code of `g`'s block, or None; without the lock. The caller validates it as an
    /// indirect-table hit (epoch, code ranges).
    pub(crate) fn get(&self, g: u64) -> Option<usize> {
        let key = self.key(g, self.generation().load(Ordering::Acquire))?;
        let p = self.set(g);
        let mut found = 0u64;
        for w in 0..WAYS {
            let (k, h): (u64, u64);
            // SAFETY: way w of g's set, 16-byte aligned (one LDP: single-copy atomic, LSE2).
            unsafe {
                std::arch::asm!(
                    "ldp {k}, {h}, [{p}]",
                    k = out(reg) k,
                    h = out(reg) h,
                    p = in(reg) p.add(2 * w),
                    options(nostack, preserves_flags, readonly)
                );
            }
            if k == key && h != 0 {
                found = h;
                break;
            }
        }
        // (acquire for what was read: the block's code and records were stored before
        // table_store's DMB)
        // SAFETY: a barrier.
        unsafe { std::arch::asm!("dmb ishld", options(nostack, preserves_flags)) };
        (found != 0).then_some(found as usize)
    }

    /// `g`'s block is at `host` (its code complete and visible). Under the lock.
    pub(crate) fn insert(&self, g: u64, host: usize) {
        let generation = self.generation().load(Ordering::Relaxed);
        let Some(key) = self.key(g, generation) else {
            return;
        };
        let p = self.set(g);
        let mut free = None;
        for w in 0..WAYS {
            let k = self.word(p, w);
            if k == key {
                // SAFETY: way w of g's set.
                unsafe { table_store(p.add(2 * w), key, host as u64) };
                return;
            }
            // (empty, or a key of an older generation: dead)
            if free.is_none() && k >> GEN_SHIFT != generation {
                free = Some(w);
            }
        }
        let w = free.unwrap_or_else(|| self.evict.fetch_add(1, Ordering::Relaxed) as usize % WAYS);
        // SAFETY: way w of g's set.
        unsafe { table_store(p.add(2 * w), key, host as u64) };
    }

    /// `g`'s block is going: its entry, if any, emptied. Under the lock (no allocation: a write
    /// fault's drop calls it from its signal handler).
    pub(crate) fn remove(&self, g: u64) {
        let Some(key) = self.key(g, self.generation().load(Ordering::Relaxed)) else {
            return;
        };
        let p = self.set(g);
        for w in 0..WAYS {
            if self.word(p, w) == key {
                // SAFETY: way w of g's set.
                unsafe { vacate(p.add(2 * w)) };
            }
        }
    }

    /// Every entry dead (a cache replacement, a flush): the next generation, zeroing the memory
    /// only when the generation wraps. Under the lock. (The wrap's Release store orders the
    /// zeroing before it for a reader that sees generation 1: Rust's get loads it with Acquire,
    /// the stub's entry addresses depend on the multiplier its LDP read with it.)
    pub(crate) fn clear(&self) {
        let next = self.generation().load(Ordering::Relaxed) + 1;
        if next >> (64 - GEN_SHIFT) == 0 {
            self.generation().store(next, Ordering::Release);
            return;
        }
        for e in 0..WAYS << SET_BITS {
            // SAFETY: entry e of the index.
            unsafe { vacate(self.base.add(2 * e)) };
        }
        self.generation().store(1, Ordering::Release);
    }

    /// The generation live keys carry now (tests).
    #[cfg(test)]
    pub(crate) fn generation_now(&self) -> u64 {
        self.generation().load(Ordering::Relaxed)
    }

    /// The key word of way `w` at set `p` (writers only: the lock orders it with their stores).
    fn word(&self, p: *mut u64, w: usize) -> u64 {
        // SAFETY: way w of a set.
        unsafe { AtomicU64::from_ptr(p.add(2 * w)).load(Ordering::Relaxed) }
    }
}

impl Drop for HitIndex {
    fn drop(&mut self) {
        // SAFETY: allocated in new with this layout, the sets one header line in; no thread
        // reads it once its Jit goes.
        unsafe { std::alloc::dealloc((self.base as *mut u8).sub(HEADER), Self::layout()) };
    }
}

/// Empty the entry at `p` with one 16-byte store.
///
/// # Safety
/// `p` is a 16-byte aligned entry of the index.
unsafe fn vacate(p: *mut u64) {
    // SAFETY: caller's contract.
    unsafe {
        std::arch::asm!(
            "stp xzr, xzr, [{p}]",
            p = in(reg) p,
            options(nostack, preserves_flags)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// n keys that share one set.
    fn same_set(h: &HitIndex, n: usize) -> Vec<u64> {
        let s0 = h.set(0x1000);
        let mut v = vec![0x1000];
        let mut g = 0x1001u64;
        while v.len() < n {
            if h.set(g) == s0 {
                v.push(g);
            }
            g += 1;
        }
        v
    }

    #[test]
    fn insert_get_replace_remove_clear() {
        let h = HitIndex::new();
        assert_eq!(h.get(0x40_1000), None);
        h.insert(0x40_1000, 0x1_0000);
        h.insert(0x40_2000, 0x2_0000);
        assert_eq!(h.get(0x40_1000), Some(0x1_0000));
        h.insert(0x40_1000, 0x3_0000);
        assert_eq!(h.get(0x40_1000), Some(0x3_0000));
        h.remove(0x40_1000);
        assert_eq!(h.get(0x40_1000), None);
        assert_eq!(h.get(0x40_2000), Some(0x2_0000));
        h.clear();
        assert_eq!(h.get(0x40_2000), None);
        h.insert(0x40_2000, 0x4_0000);
        assert_eq!(h.get(0x40_2000), Some(0x4_0000));
        assert_eq!(h.get(0), None);
        // tier 2's T1_HEAD keys and other high rips: never held
        h.insert(1 << 63 | 0x40_3000, 0x5_0000);
        assert_eq!(h.get(1 << 63 | 0x40_3000), None);
        assert_eq!(h.get(0x40_3000), None);
    }

    #[test]
    fn a_full_set_gives_up_one_way_and_reuses_dead_ones() {
        let h = HitIndex::new();
        let keys = same_set(&h, WAYS + 1);
        for (k, &g) in keys.iter().enumerate() {
            h.insert(g, 0x1000 * (k + 1));
        }
        assert_eq!(keys.iter().filter(|&&g| h.get(g).is_some()).count(), WAYS);
        assert_eq!(h.get(keys[WAYS]), Some(0x1000 * (WAYS + 1)));
        for (k, &g) in keys.iter().enumerate() {
            assert!(h.get(g).is_none_or(|x| x == 0x1000 * (k + 1)));
        }
        // after a clear every way is dead: WAYS new keys all fit
        h.clear();
        for (k, &g) in keys[..WAYS].iter().enumerate() {
            h.insert(g, 0x2000 * (k + 1));
        }
        for (k, &g) in keys[..WAYS].iter().enumerate() {
            assert_eq!(h.get(g), Some(0x2000 * (k + 1)));
        }
    }

    #[test]
    fn the_generation_wraps_to_a_real_clear() {
        let h = HitIndex::new();
        h.generation().store(0xffff, Ordering::Relaxed);
        h.insert(0x40_1000, 0x1_0000);
        assert_eq!(h.get(0x40_1000), Some(0x1_0000));
        h.clear();
        assert_eq!(h.generation().load(Ordering::Relaxed), 1);
        assert_eq!(h.get(0x40_1000), None);
        // SAFETY: the index's first set.
        let k = unsafe { *h.set(0x40_1000) };
        assert_eq!(k, 0, "zeroed at the wrap");
    }

    /// The header pair the stub reads with one LDP: (generation, multiplier) just below the
    /// first set, 16-byte aligned, the generation stepping at each clear.
    #[test]
    fn the_header_pair_is_below_the_sets() {
        let h = HitIndex::new();
        assert_eq!(h.base() % 128, 0);
        // SAFETY: the header's two words.
        let pair = || unsafe { (*h.base.sub(2), *h.base.sub(1)) };
        assert_eq!(pair(), (1, MUL));
        h.clear();
        assert_eq!(pair(), (2, MUL));
        // the stub's set: base + ((g * MUL) >> 48) * 128
        let g = 0x40_1234u64;
        assert_eq!(
            h.set(g) as usize,
            h.base() + ((g.wrapping_mul(MUL) >> (64 - SET_BITS)) as usize) * 16 * WAYS
        );
    }

    /// A reader racing a writer that moves one way between two keys sees each key with its own
    /// host or not at all (no torn pair).
    #[test]
    fn no_torn_entry_under_a_writer() {
        let h = std::sync::Arc::new(HitIndex::new());
        let keys = same_set(&h, 2);
        let (a, b) = (keys[0], keys[1]);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w = {
            let (h, stop) = (h.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    h.insert(a, 0xa000);
                    h.remove(a);
                    h.insert(b, 0xb000);
                    h.remove(b);
                }
            })
        };
        let mut seen = [0u64; 2];
        for _ in 0..1_000_000 {
            if let Some(x) = h.get(a) {
                assert_eq!(x, 0xa000);
                seen[0] += 1;
            }
            if let Some(x) = h.get(b) {
                assert_eq!(x, 0xb000);
                seen[1] += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        w.join().unwrap();
    }
}
