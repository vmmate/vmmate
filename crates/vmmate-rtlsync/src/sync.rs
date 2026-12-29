// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! The atomics the hub uses: core's, or loom's under `--cfg loom` (src/loom_tests.rs).

#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

#[cfg(not(loom))]
pub(crate) use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// The SeqCst fence of the hub's Dekker pair. loom treats SeqCst as AcqRel, which cannot express the
/// pair, so under loom the fence is an RMW on one process-wide word: RMWs on one location are totally
/// ordered and each reads the one before, which is exactly what two SeqCst fences guarantee each other.
#[inline]
pub(crate) fn sc_fence() {
    #[cfg(loom)]
    {
        loom::lazy_static! {
            static ref FENCE: AtomicUsize = AtomicUsize::new(0);
        }
        FENCE.fetch_add(0, Ordering::AcqRel);
    }
    #[cfg(not(loom))]
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// One step of a spin-wait: a CPU hint, or a scheduling point for loom.
#[inline]
pub(crate) fn relax() {
    #[cfg(loom)]
    loom::thread::yield_now();
    #[cfg(not(loom))]
    core::hint::spin_loop();
}
