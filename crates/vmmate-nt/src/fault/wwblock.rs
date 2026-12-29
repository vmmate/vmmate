// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Write-watch blocks: at 4 KiB pages every first write to a watched
//! page is a fault (about 5-8 us with its mprotect), so a GC that dirties a large heap between two
//! `GetWriteWatch` resets pays one fault per 4 KiB. While the process takes write-watch faults
//! faster than [`RATE`] a second, ntdll's watch fault clears the watch of every armed page of the
//! faulting page's 16 KiB block (inside its view) at once: four pages reported written for one fault.
//! Over-reporting is what Windows allows (`GetWriteWatch` consumers rescan reported pages) and
//! what Wine did at 16 KiB hosts; a quiet process keeps exact 4 KiB reports.
//!
//! Opt-in: `VMMATE_NT_ON=wwblock` (VM family). It cannot be on by default: GetWriteWatch then reports the
//! untouched pages of a block as written, which Wine's kernel32:virtual test_write_watch counts exactly
//! (virtual.c:2377-2392 fail with it on). It stayed opt-in until the platprobe `ww` and a
//! GC-heavy title are measured. Called from the fault handler under Wine's virtual mutex:
//! async-signal-safe (atomics only), and the counters below have one writer at a time.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Write-watch faults per second above which faults clear whole 16 KiB blocks.
pub const RATE: u64 = 2000;
/// The rate window: 100 ms.
const WINDOW_NS: u64 = 100_000_000;
const PER_WINDOW: u32 = (RATE * WINDOW_NS / 1_000_000_000) as u32;

pub struct Rate {
    start: AtomicU64,
    count: AtomicU32,
    hot: AtomicBool,
}

impl Rate {
    pub const fn new() -> Self {
        Rate {
            start: AtomicU64::new(0),
            count: AtomicU32::new(0),
            hot: AtomicBool::new(false),
        }
    }

    /// Counts one fault at `now` (ticks, `window` ticks a window): whether the fault rate is
    /// high, i.e. the previous window or this one so far reached [`PER_WINDOW`] faults.
    pub fn hit(&self, now: u64, window: u64) -> bool {
        let start = self.start.load(Ordering::Relaxed);
        if now.wrapping_sub(start) >= window {
            let n = self.count.swap(0, Ordering::Relaxed);
            let adjacent = now.wrapping_sub(start) < 2 * window;
            self.hot
                .store(adjacent && n >= PER_WINDOW, Ordering::Relaxed);
            self.start.store(now, Ordering::Relaxed);
        }
        let n = self.count.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        self.hot.load(Ordering::Relaxed) || n >= PER_WINDOW
    }
}

impl Default for Rate {
    fn default() -> Self {
        Self::new()
    }
}

static RATE_STATE: Rate = Rate::new();
static WINDOW_TICKS: AtomicU64 = AtomicU64::new(0);

fn window_ticks() -> u64 {
    let w = WINDOW_TICKS.load(Ordering::Relaxed);
    if w != 0 {
        return w;
    }
    let tb = crate::mach::timebase();
    let w = (WINDOW_NS * tb.denom as u64 / tb.numer as u64).max(1);
    WINDOW_TICKS.store(w, Ordering::Relaxed);
    w
}

/// ntdll, on a write-watch fault at 4 KiB pages: 1 when the fault should clear the watch of its
/// whole 16 KiB block, 0 for the faulting page only (`wwblock` off, or a quiet process).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ww_block() -> i32 {
    static STATE: AtomicU8 = AtomicU8::new(0);
    let on = match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"wwblock", crate::family::Family::Vm);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    };
    if !on {
        return 0;
    }
    let hot = RATE_STATE.hit(crate::mach::now(), window_ticks());
    if hot {
        crate::stats::pseudo_add(crate::stats::pseudo::VM_WW_BLOCKS, 1);
    }
    hot as i32
}

/// The pages of a 16 KiB block a hot write-watch fault clears ([`vmm_ww_block_mask`]): `vps` byte i
/// is the `VPROT_*` of the block's 4 KiB page i (0 for a page outside the faulting view), `fault`
/// the faulting page's index. Bit i set: page i loses its watch. The faulting page always; another
/// one only when it is armed, committed, writable (or copy-on-write) and not a guard page.
pub fn block_mask(vps: u32, fault: u32) -> u32 {
    use super::rules::vprot::*;
    let mut mask = 1u32 << (fault & 3);
    for i in 0..4 {
        let vp = (vps >> (8 * i)) & 0xff;
        if vp & (WRITEWATCH | COMMITTED | GUARD) == WRITEWATCH | COMMITTED
            && vp & (WRITE | WRITECOPY) != 0
        {
            mask |= 1 << i;
        }
    }
    mask
}

/// ntdll, after [`vmm_ww_block`] said 1: [`block_mask`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ww_block_mask(vps: u32, fault: u32) -> u32 {
    block_mask(vps, fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_mask_takes_only_armed_writable_pages() {
        use crate::fault::rules::vprot::*;
        let armed = READ | WRITE | COMMITTED | WRITEWATCH;
        let all = armed | armed << 8 | armed << 16 | armed << 24;
        assert_eq!(block_mask(all, 2), 0b1111);
        // page 0 outside the view, page 1 a guard page, page 3 read-only: only the faulting one
        let vps = (armed | GUARD) << 8 | armed << 16 | (READ | COMMITTED | WRITEWATCH) << 24;
        assert_eq!(block_mask(vps, 2), 0b0100);
        // an already written page (watch clear) is left as it is; a copy-on-write one is taken
        let vps = armed
            | (READ | WRITE | COMMITTED) << 8
            | (READ | WRITECOPY | COMMITTED | WRITEWATCH) << 16;
        assert_eq!(block_mask(vps, 0), 0b0101);
        // the faulting page even when its byte says otherwise (it faulted on a watch)
        assert_eq!(block_mask(0, 3), 0b1000);
    }

    const W: u64 = 1000;

    #[test]
    fn quiet_process_stays_exact() {
        let r = Rate::new();
        for i in 0..PER_WINDOW as u64 - 1 {
            assert!(!r.hit(i, W));
        }
        // a new window after a quiet one
        assert!(!r.hit(W + 1, W));
    }

    #[test]
    fn busy_window_turns_hot_and_carries_into_the_next() {
        let r = Rate::new();
        let mut hot = false;
        for _ in 0..PER_WINDOW {
            hot = r.hit(10, W);
        }
        assert!(hot, "the fault that reaches the rate is hot");
        assert!(r.hit(10 + W, W), "the window after a busy one starts hot");
        // that window stays below the rate: the one after it is quiet again
        assert!(!r.hit(10 + 2 * W + 1, W));
    }

    #[test]
    fn gap_of_two_windows_resets() {
        let r = Rate::new();
        for _ in 0..PER_WINDOW {
            r.hit(0, W);
        }
        assert!(!r.hit(3 * W, W), "a busy window long ago does not count");
    }

    #[test]
    fn rate_is_per_window() {
        assert_eq!(PER_WINDOW, 200);
    }
}
