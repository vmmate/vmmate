// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! The host services the heap needs, installed once by the host (ntdll's glue, a test harness).
//!
//! Every function is a C ABI pointer so the C glue fills the table directly
//! (`glue/vmmate_heap.h`, `struct vmmate_heap_os`).

use core::mem::size_of;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// The OS layer. `reserve` returns address space aligned to 64 KiB (Windows' allocation
/// granularity) or null; `commit` makes pages read-write (read-write-execute when `exec` is
/// nonzero) and zero-filled the first time, returning nonzero on success; `decommit` drops
/// pages (they read as zero when committed again); `release` frees a whole reservation;
/// `thread_id` is nonzero and unique among live threads; `wait` blocks while `*addr == expected`,
/// at most `timeout_ms` milliseconds ([`FOREVER`]: no limit; spurious returns allowed), `wake`
/// wakes every waiter on `addr` and `wake_one` at least one; `tls` returns this thread's
/// pointer-sized slot for the thread cache (null when the thread has none). `page_size` is the
/// commit granularity (a power of two, 4 KiB or 16 KiB).
#[repr(C)]
pub struct Os {
    pub reserve: unsafe extern "C" fn(size: usize, exec: i32) -> *mut u8,
    pub commit: unsafe extern "C" fn(addr: *mut u8, size: usize, exec: i32) -> i32,
    pub decommit: unsafe extern "C" fn(addr: *mut u8, size: usize),
    pub release: unsafe extern "C" fn(addr: *mut u8, size: usize),
    pub thread_id: unsafe extern "C" fn() -> u32,
    pub wait: unsafe extern "C" fn(addr: *const u32, expected: u32, timeout_ms: u32),
    pub wake: unsafe extern "C" fn(addr: *const u32),
    pub wake_one: unsafe extern "C" fn(addr: *const u32),
    pub tls: unsafe extern "C" fn() -> *mut *mut u8,
    pub page_size: usize,
}

/// `Os::wait` without a time limit.
pub const FOREVER: u32 = u32::MAX;

static OS: AtomicPtr<Os> = AtomicPtr::new(core::ptr::null_mut());

/// Install the OS layer (the first call wins; the table must live for the process).
pub fn init(os: &'static Os) -> bool {
    os.page_size.is_power_of_two()
        && os.page_size >= 4096
        && OS
            .compare_exchange(
                core::ptr::null_mut(),
                os as *const Os as *mut Os,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
}

/// The installed layer, if any.
#[inline]
pub fn get() -> Option<&'static Os> {
    // SAFETY: only `init` stores, and it stores a `&'static Os`.
    unsafe { OS.load(Ordering::Acquire).as_ref() }
}

/// Offset of the thread-cache slot inside the TEB, once the ntdll glue has one (0: none), with
/// [`TEB_TSD`] set when aarch64/ARM64EC code finds the TEB in TSD slot 6. With it, [`tls_slot`]
/// reads the slot straight from the TEB instead of calling `Os::tls`.
static TEB_SLOT: AtomicUsize = AtomicUsize::new(0);
const TEB_TSD: usize = 1;

/// Record the TEB offset of the thread-cache slot (`offsetof(TEB, TlsSlots[i])`, pointer aligned).
/// `tsd`: the engine keeps the TEB in the pthread TSD slot 6 (`WINE_ARM64_TEB_TSD`: XNU zeroes
/// x18 on return to user mode), as its `NtCurrentTeb` reads it. Only Windows builds of the crate
/// (feature `ntdll`) use it, and only when the slot it names is the one `Os::tls` returns on the
/// calling thread.
pub fn set_teb_slot(off: usize, tsd: bool) {
    if off == 0 || !off.is_multiple_of(size_of::<usize>()) {
        return;
    }
    let v = off | if tsd { TEB_TSD } else { 0 };
    #[cfg(all(feature = "ntdll", target_os = "windows"))]
    {
        let Some(os) = get() else { return };
        // SAFETY: no preconditions.
        if teb(v) + off != unsafe { (os.tls)() } as usize {
            return;
        }
    }
    TEB_SLOT.store(v, Ordering::Release);
}

/// The calling thread's TEB, the way the engine's `NtCurrentTeb` finds it.
#[cfg(all(feature = "ntdll", target_os = "windows"))]
#[inline(always)]
fn teb(slot: usize) -> usize {
    let t: usize;
    // SAFETY: reads the TEB register (or, under TEB_TSD, the read-only thread pointer and the TSD
    // slot it points to, which the engine sets for every thread before it runs PE code).
    unsafe {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = slot;
            core::arch::asm!("mov {}, gs:[0x30]", out(reg) t, options(nostack, readonly, preserves_flags));
        }
        #[cfg(target_arch = "x86")]
        {
            let _ = slot;
            core::arch::asm!("mov {}, fs:[0x18]", out(reg) t, options(nostack, readonly, preserves_flags));
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        {
            if slot & TEB_TSD != 0 {
                core::arch::asm!(
                    "mrs {t}, tpidrro_el0",
                    "and {t}, {t}, #-8",
                    "ldr {t}, [{t}, #0x30]",
                    t = out(reg) t,
                    options(nostack, readonly, preserves_flags)
                );
            } else {
                core::arch::asm!("mov {}, x18", out(reg) t, options(nomem, nostack, preserves_flags));
            }
        }
    }
    t
}

/// This thread's cache slot, or null.
#[inline]
pub fn tls_slot() -> *mut *mut u8 {
    #[cfg(all(feature = "ntdll", target_os = "windows"))]
    {
        let v = TEB_SLOT.load(Ordering::Relaxed);
        if v != 0 {
            return (teb(v) + (v & !TEB_TSD)) as *mut *mut u8;
        }
    }
    match get() {
        // SAFETY: no preconditions.
        Some(os) => unsafe { (os.tls)() },
        None => core::ptr::null_mut(),
    }
}
