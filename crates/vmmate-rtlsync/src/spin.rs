// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! Time-bounded spinning. On aarch64 and ARM64EC the budget is read from the generic timer
//! (`CNTVCT_EL0` / `CNTFRQ_EL0`, readable at EL0 on every Apple chip from M1 on), so a P core and an E core
//! spin for the same time, not the same number of iterations (sota-apple-silicon §1.3). Elsewhere (the
//! x86_64 and i686 test faces) an iteration count stands in. Each step is `spin_loop` (`isb` on aarch64);
//! `WFE` waiting only with [`WFE`] set (`VMMATE_RTLSYNC_WFE=1`), until a Mac probe shows the EL0 event
//! stream bounds it.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The waiter spin budget in nanoseconds (0: no spinning). Set once by the glue.
pub static SPIN_NS: AtomicU32 = AtomicU32::new(DEFAULT_SPIN_NS);
/// `VMMATE_RTLSYNC_WFE=1`.
pub static WFE: AtomicBool = AtomicBool::new(false);

/// The default budget: about two wake-up latencies of a hot core, far below one sleep and wake.
pub const DEFAULT_SPIN_NS: u32 = 4_000;

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline]
fn ticks() -> u64 {
    let v: u64;
    // SAFETY: reads the virtual counter, which EL0 may read on macOS and Windows on Arm.
    unsafe {
        core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    v
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline]
fn ticks_for_ns(ns: u32) -> u64 {
    let f: u64;
    // SAFETY: reads the counter frequency register, readable at EL0.
    unsafe {
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack, preserves_flags))
    };
    (f.max(1_000_000) / 1_000) * ns as u64 / 1_000_000
}

/// One wait step on `word` while it holds `seen`: `WFE` (woken by a store to the line or an event) when
/// enabled, else a spin hint.
#[inline]
fn step(word: *const u32, seen: u32) {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    if WFE.load(Ordering::Relaxed) && !word.is_null() {
        // SAFETY: `word` is a readable, 4-byte aligned word (the caller's contract for `spin_until`);
        // ldaxr arms the exclusive monitor, so a store to the line by another core wakes the WFE.
        unsafe {
            core::arch::asm!(
                "ldaxr {v:w}, [{p}]",
                "cmp {v:w}, {s:w}",
                "b.ne 2f",
                "wfe",
                "2:",
                p = in(reg) word,
                s = in(reg) seen,
                v = out(reg) _,
                options(nostack)
            )
        };
        return;
    }
    let _ = (word, seen);
    crate::sync::relax();
}

/// Spins until `poll()` returns `None` (done) or the budget runs out; returns whether it got done.
/// `poll` returns `Some(seen)` to keep waiting, `seen` being the value of `word` it looked at: WFE (when on)
/// sleeps only while `word` (null, or a readable 4-byte aligned word) still holds `seen`.
#[inline]
pub fn spin_until(word: *const u32, mut poll: impl FnMut() -> Option<u32>) -> bool {
    let ns = SPIN_NS.load(Ordering::Relaxed);
    let Some(mut seen) = poll() else {
        return true;
    };
    if ns == 0 || cfg!(loom) {
        return false;
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    {
        let end = ticks().wrapping_add(ticks_for_ns(ns));
        loop {
            step(word, seen);
            match poll() {
                None => return true,
                Some(s) => seen = s,
            }
            if (ticks().wrapping_sub(end) as i64) >= 0 {
                return false;
            }
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
    {
        // about 20 ns per pause on the test faces
        for _ in 0..(ns / 20).max(1) {
            step(word, seen);
            match poll() {
                None => return true,
                Some(s) => seen = s,
            }
        }
        false
    }
}

/// [`spin_until`] for a caller-given iteration count (a critical section's `SpinCount`): up to `count`
/// steps whatever the time budget, as Wine spins an app's count in full.
#[inline]
pub fn spin_count(word: *const u32, count: usize, mut poll: impl FnMut() -> Option<u32>) -> bool {
    let Some(mut seen) = poll() else {
        return true;
    };
    if cfg!(loom) {
        return false;
    }
    for _ in 0..count {
        step(word, seen);
        match poll() {
            None => return true,
            Some(s) => seen = s,
        }
    }
    false
}
