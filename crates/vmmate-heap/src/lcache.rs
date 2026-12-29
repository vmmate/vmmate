// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! J3 (docs/designs/rt-small-plan.md): large regions a heap released, kept committed for
//! its next large block of about the same size.
//!
//! Without it every large block (`heap::LARGE_MIN` or more) costs a reserve, a commit and a release
//! (three Nt calls, each taking the virtual memory lock) and a zero-fill fault per touched page on
//! every alloc/free cycle. A cached region is reused when its reservation is at least the need and
//! at most a quarter more ([`fits`]); it is zeroed over the bytes it ever handed out (its high-water
//! mark), so a reused block reads as zero exactly like fresh pages. Bounds: [`SLOTS`] regions per
//! heap, [`BUDGET`] bytes in the process, regions over [`ENTRY_MAX`] never kept, and a region not
//! reused within [`IDLE`] large allocs and frees of its heap is released. Kill switch:
//! `VMMATE_HEAP_LCACHE=0` (the glue calls [`set_on`]).
//!
//! Everything here runs under the heap's lock; only the process budget and the counters are atomic.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::radix::GRAN;

/// Regions one heap keeps.
pub const SLOTS: usize = 8;
/// Bytes of reservations kept by every heap of the process together (32-bit: a quarter, since the
/// address space is the scarce part there).
pub const BUDGET: usize = if size_of::<usize>() == 8 {
    64 << 20
} else {
    16 << 20
};
/// The largest reservation kept.
pub const ENTRY_MAX: usize = BUDGET / 4;
/// Large allocs and frees of a heap after which an unused region is released.
pub const IDLE: u32 = 32;

static ON: AtomicBool = AtomicBool::new(true);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static HITS: AtomicUsize = AtomicUsize::new(0);
static MISSES: AtomicUsize = AtomicUsize::new(0);
static EVICTS: AtomicUsize = AtomicUsize::new(0);

/// `VMMATE_HEAP_LCACHE`: false stops new regions from being kept (kept ones still serve or age out).
pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Counters: reuses, large allocs the cache could not serve, regions released by the cache, and
/// the bytes it holds now.
pub fn stats() -> [usize; 4] {
    [
        HITS.load(Ordering::Relaxed),
        MISSES.load(Ordering::Relaxed),
        EVICTS.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
    ]
}

/// A released large region: its reservation and the bytes it ever handed out past its header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub base: usize,
    pub reserved: usize,
    pub hw: usize,
}

/// Can a cached reservation of `have` bytes serve one of `need` bytes (both multiples of the radix
/// granule)? At most a quarter more, rounded up to the granule.
pub const fn fits(have: usize, need: usize) -> bool {
    have >= need && have <= (need + need / 4).next_multiple_of(GRAN)
}

#[derive(Clone, Copy, Default)]
struct Slot {
    r: Region,
    at: u32,
}

const EMPTY: Slot = Slot {
    r: Region {
        base: 0,
        reserved: 0,
        hw: 0,
    },
    at: 0,
};

/// One heap's cache (heap lock held for every call).
#[derive(Default)]
pub struct LCache {
    slots: [Slot; SLOTS],
    /// The heap's large allocs and frees, the clock of [`Slot::at`].
    clock: u32,
}

/// Regions to release once the heap lock is dropped.
#[derive(Default)]
pub struct Evicted {
    r: [(usize, usize); SLOTS],
    n: usize,
}

impl Evicted {
    pub const fn new() -> Evicted {
        Evicted {
            r: [(0, 0); SLOTS],
            n: 0,
        }
    }

    /// (base, reserved) of each region to release.
    pub fn regions(&self) -> &[(usize, usize)] {
        &self.r[..self.n]
    }
}

impl LCache {
    pub const fn new() -> LCache {
        LCache {
            slots: [EMPTY; SLOTS],
            clock: 0,
        }
    }

    fn evict(&mut self, i: usize, ev: &mut Evicted) {
        let r = core::mem::replace(&mut self.slots[i], EMPTY).r;
        BYTES.fetch_sub(r.reserved, Ordering::Relaxed);
        EVICTS.fetch_add(1, Ordering::Relaxed);
        // every slot is evicted at most once per lock hold, so `ev` has room
        ev.r[ev.n] = (r.base, r.reserved);
        ev.n += 1;
    }

    fn oldest(&self) -> Option<usize> {
        (0..SLOTS)
            .filter(|&i| self.slots[i].r.base != 0)
            .max_by_key(|&i| self.clock.wrapping_sub(self.slots[i].at))
    }

    /// One large alloc or free: the clock ticks and regions idle for [`IDLE`] ticks go.
    pub fn tick(&mut self, ev: &mut Evicted) {
        self.clock = self.clock.wrapping_add(1);
        for i in 0..SLOTS {
            let s = self.slots[i];
            if s.r.base != 0 && self.clock.wrapping_sub(s.at) > IDLE {
                self.evict(i, ev);
            }
        }
    }

    /// The smallest cached region that [`fits`] `need` reserved bytes, now the caller's.
    pub fn take(&mut self, need: usize) -> Option<Region> {
        let best = (0..SLOTS)
            .filter(|&i| self.slots[i].r.base != 0 && fits(self.slots[i].r.reserved, need))
            .min_by_key(|&i| self.slots[i].r.reserved);
        let Some(i) = best else {
            MISSES.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let r = core::mem::replace(&mut self.slots[i], EMPTY).r;
        BYTES.fetch_sub(r.reserved, Ordering::Relaxed);
        HITS.fetch_add(1, Ordering::Relaxed);
        Some(r)
    }

    /// Keep `r` (no longer reachable as a block: its radix entries are cleared). False: the
    /// caller releases it. To make room, this heap's oldest regions go to `ev`.
    pub fn put(&mut self, r: Region, ev: &mut Evicted) -> bool {
        if !on() || r.base == 0 || r.reserved > ENTRY_MAX {
            return false;
        }
        loop {
            let cur = BYTES.load(Ordering::Relaxed);
            if cur + r.reserved <= BUDGET {
                if BYTES
                    .compare_exchange(cur, cur + r.reserved, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break;
                }
                continue;
            }
            match self.oldest() {
                Some(i) => self.evict(i, ev),
                // the rest of the budget is other heaps'
                None => return false,
            }
        }
        let i = match (0..SLOTS).find(|&i| self.slots[i].r.base == 0) {
            Some(i) => i,
            None => {
                let i = self.oldest().unwrap_or(0);
                self.evict(i, ev);
                i
            }
        };
        self.slots[i] = Slot { r, at: self.clock };
        true
    }

    /// Every region, for release (HeapCompact, HeapDestroy, a failed reservation).
    pub fn drain(&mut self, ev: &mut Evicted) {
        for i in 0..SLOTS {
            if self.slots[i].r.base != 0 {
                self.evict(i, ev);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    fn region(base: usize, reserved: usize) -> Region {
        Region {
            base,
            reserved,
            hw: reserved / 2,
        }
    }

    #[test]
    fn fit_rule() {
        assert!(fits(MIB, MIB));
        assert!(fits(MIB + MIB / 4, MIB));
        assert!(!fits(MIB + MIB / 4 + GRAN, MIB));
        assert!(!fits(MIB - GRAN, MIB));
        // small needs round the slack up to a granule
        assert!(fits(2 * GRAN, GRAN));
    }

    // One test touches the process-wide budget, so the cases run in sequence.
    #[test]
    fn slots_budget_idle_and_drain() {
        let mut ev = Evicted::new();
        let mut c = LCache::new();
        let base = BYTES.load(Ordering::Relaxed);
        // best fit, not first fit
        assert!(c.put(region(0x1000_0000, 2 * MIB), &mut ev));
        assert!(c.put(region(0x2000_0000, MIB + GRAN), &mut ev));
        assert_eq!(c.take(MIB).map(|r| r.base), Some(0x2000_0000));
        assert_eq!(c.take(MIB), None, "2 MiB is more than a quarter over 1 MiB");
        assert_eq!(c.take(2 * MIB).map(|r| r.hw), Some(MIB));
        assert_eq!(BYTES.load(Ordering::Relaxed), base);
        assert_eq!(ev.regions(), &[]);

        // never over ENTRY_MAX
        assert!(!c.put(region(0x3000_0000, ENTRY_MAX + GRAN), &mut ev));

        // full slots: the oldest goes
        for k in 0..SLOTS + 1 {
            assert!(c.put(region(0x4000_0000 + k * 0x100_0000, GRAN), &mut ev));
            c.tick(&mut Evicted::new());
        }
        assert_eq!(ev.regions(), &[(0x4000_0000, GRAN)]);

        // idle regions age out
        let mut ev = Evicted::new();
        for _ in 0..IDLE + 1 {
            c.tick(&mut ev);
        }
        assert_eq!(ev.regions().len(), SLOTS);
        assert_eq!(BYTES.load(Ordering::Relaxed), base);

        // the budget: this heap's oldest make room
        let mut ev = Evicted::new();
        let big = ENTRY_MAX;
        for k in 0..BUDGET / big {
            assert!(c.put(region(0x5000_0000 + k * 0x1000_0000, big), &mut ev));
            c.tick(&mut Evicted::new());
        }
        assert_eq!(ev.regions(), &[]);
        assert!(c.put(region(0x7000_0000, big), &mut ev));
        assert_eq!(ev.regions(), &[(0x5000_0000, big)]);

        // off: nothing new is kept
        set_on(false);
        assert!(!c.put(region(0x9000_0000, GRAN), &mut Evicted::new()));
        set_on(true);

        let mut ev = Evicted::new();
        c.drain(&mut ev);
        assert_eq!(ev.regions().len(), BUDGET / big);
        assert_eq!(BYTES.load(Ordering::Relaxed), base);
    }
}
