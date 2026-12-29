// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Statistics counters that writers update under their lock and `vmm_vm_stats` reads without
//! it.

use core::sync::atomic::{AtomicU64, Ordering};

/// A counter written under its owner's lock (one writer at a time: Wine's virtual mutex) and
/// read from anywhere without it (`vmm_vm_stats`, the exit-time stats line).
///
/// A Relaxed atomic, so the unlocked reader is not a data race (a plain `u64` read beside a
/// locked writer is one: undefined behaviour). An update is an atomic load and an atomic store,
/// not a read-modify-write: on arm64 and x86-64 that compiles to the same `ldr; add; str` as a
/// plain `u64 += 1`, so the hot path costs nothing extra. Writers that are not serialised could
/// lose an update (a statistic off by one), never cause undefined behaviour.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub const fn new() -> Counter {
        Counter(AtomicU64::new(0))
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }

    #[inline]
    pub fn add(&self, n: u64) {
        self.set(self.get().wrapping_add(n));
    }

    #[inline]
    pub fn sub(&self, n: u64) {
        self.set(self.get().wrapping_sub(n));
    }

    #[inline]
    pub fn bump(&self) {
        self.add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_reads_from_other_threads() {
        static C: Counter = Counter::new();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let lock = std::sync::Mutex::new(());
        std::thread::scope(|s| {
            // An unlocked reader beside locked writers (what vmm_vm_stats does).
            s.spawn(|| {
                let mut last = 0;
                while !stop.load(Ordering::Relaxed) {
                    let v = C.get();
                    assert!(v >= last);
                    last = v;
                }
            });
            let w: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..10_000 {
                            let _g = lock.lock().unwrap();
                            C.bump();
                        }
                    })
                })
                .collect();
            for h in w {
                h.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
        });
        // Serialised writers lose nothing.
        assert_eq!(C.get(), 40_000);
        C.sub(40_000);
        assert_eq!(C.get(), 0);
    }
}
