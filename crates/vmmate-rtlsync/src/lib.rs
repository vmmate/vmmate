// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! `vmmate-rtlsync`: ntdll's user-mode sync family in Rust (block KS1, docs/designs/rtl-sync.md),
//! linked into Wine's `ntdll.dll` per PE face behind `VMMATE_RTLSYNC=1` (glue/).
//!
//! - [`addr`]: the three exports of the hub.
//! - [`hub`]: `RtlWaitOnAddress` / `RtlWakeAddress*`: 512 hashed buckets on their own cache lines, FIFO
//!   queues of stack nodes, a waiter count so a wake with nobody queued takes no lock, and a node
//!   state word so only a thread that really sleeps gets an alert.
//! - [`cs`]: critical sections, Windows' public `RTL_CRITICAL_SECTION` layout and Wine's wait protocol.
//! - [`srw`]: SRW locks in Wine's 4-byte word (exclusive waiters and held bit, owners).
//! - [`cv`]: condition variables (Wine's 32-bit sequence counter).
//! - [`once`]: `RtlRunOnce*` (the public 2-bit state; waiters wait in the hub).
//! - [`capi`]: the C ABI the ntdll glue calls (glue/vmmate_rtlsync.h), and the [`os::Os`] the glue fills.
//! - [`spin`]: time-bounded spinning (`CNTVCT_EL0` on aarch64/ARM64EC).
//! - [`stats`]: counters behind `VMMATE_RTLSYNC_STATS=1`.
//!
//! The structures are the caller's memory, in the face's native pointer width (the i386 face is the
//! i686 build), so every field is accessed through atomics on raw pointers. `no_std`, no allocation,
//! nothing unwinds (panic=abort). LGPL-2.1-or-later: it implements Wine's lock protocols.
#![cfg_attr(not(test), no_std)]

#[cfg(not(loom))]
pub mod addr;
#[cfg(not(loom))]
pub mod capi;
#[cfg(not(loom))]
pub mod cs;
#[cfg(not(loom))]
pub mod cv;
pub mod hub;
#[cfg(not(loom))]
pub mod once;
pub mod os;
pub mod spin;
#[cfg(not(loom))]
pub mod srw;
pub mod stats;
mod sync;

#[cfg(all(test, loom))]
mod loom_tests;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_WAIT_0: u32 = 0;
pub const STATUS_ALERTED: u32 = 0x101;
pub const STATUS_TIMEOUT: u32 = 0x102;
pub const STATUS_PENDING: u32 = 0x103;
pub const STATUS_UNSUCCESSFUL: u32 = 0xc000_0001;
pub const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;

#[cfg(all(not(test), feature = "ntdll"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // ntdll has no stderr here; a panic is a bug in this crate: stop at once.
    loop {
        core::hint::spin_loop();
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        // SAFETY: brk raises a breakpoint exception, the process' debugger or crash handler takes it.
        unsafe {
            core::arch::asm!("brk #0xf000")
        };
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        // SAFETY: ud2 raises an illegal-instruction exception, handled like the brk above.
        unsafe {
            core::arch::asm!("ud2")
        };
    }
}
