// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! `vmmate-heap`: the Windows heap (ntdll's `RtlCreateHeap` family) in Rust, linked into Wine's
//! `ntdll.dll` (engine/patches-arm64ec/0083-ntdll-vmmate-heap.patch): on by default for 64-bit,
//! `VMMATE_HEAP=0` the kill switch (32-bit opts in with `VMMATE_HEAP=1`). Design, research and
//! measurements: docs/designs/rust-heap.md.
//!
//! - [`heap`]: heaps, segments (4 KiB units with a bitmap and a run map), slabs of small blocks
//!   (<= 16 KiB, 64 classes, metadata out of line), medium unit runs, large reservations.
//! - [`tcache`]: the per-thread caches in front of the slabs (the fast path takes no lock).
//! - [`radix`]: pointer ownership at 64 KiB granularity, so a bad pointer is refused, not followed.
//! - [`walk`]: RtlWalkHeap and the whole-heap RtlValidateHeap.
//! - [`capi`]: the C ABI the ntdll glue calls (glue/vmmate_heap.h).
//! - [`os`]: the host services (virtual memory, thread id, wait-on-address, the TLS slot).
//!
//! `no_std` and allocation-free: it is the allocator. Nothing here unwinds (panic=abort; app-provided
//! sizes, pointers and indexes are checked before use).
#![cfg_attr(not(test), no_std)]

pub mod capi;
pub mod class;
pub mod heap;
pub mod lcache;
pub mod os;
pub mod radix;
pub mod subheap;
pub mod sync;
pub mod tcache;
pub mod walk;

pub const HEAP_NO_SERIALIZE: u32 = 0x1;
pub const HEAP_GROWABLE: u32 = 0x2;
pub const HEAP_GENERATE_EXCEPTIONS: u32 = 0x4;
pub const HEAP_ZERO_MEMORY: u32 = 0x8;
pub const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 0x10;
pub const HEAP_TAIL_CHECKING_ENABLED: u32 = 0x20;
pub const HEAP_FREE_CHECKING_ENABLED: u32 = 0x40;
pub const HEAP_DISABLE_COALESCE_ON_FREE: u32 = 0x80;
pub const HEAP_ADD_USER_INFO: u32 = 0x100;
pub const HEAP_USER_FLAGS_MASK: u32 = 0xf00;
pub const HEAP_SETTABLE_USER_FLAGS: u32 = 0xe00;
pub const HEAP_PRIVATE: u32 = 0x1000;
pub const HEAP_CREATE_ENABLE_EXECUTE: u32 = 0x4_0000;
pub const HEAP_PAGE_ALLOCS: u32 = 0x0100_0000;
pub const HEAP_SHARED: u32 = 0x0400_0000;
pub const HEAP_VALIDATE: u32 = 0x1000_0000;
pub const HEAP_VALIDATE_ALL: u32 = 0x2000_0000;
pub const HEAP_VALIDATE_PARAMS: u32 = 0x4000_0000;
pub const HEAP_CHECKING_ENABLED: u32 = 0x8000_0000;

pub const FLG_HEAP_ENABLE_TAIL_CHECK: u32 = 0x10;
pub const FLG_HEAP_ENABLE_FREE_CHECK: u32 = 0x20;
pub const FLG_HEAP_VALIDATE_PARAMETERS: u32 = 0x40;
pub const FLG_HEAP_VALIDATE_ALL: u32 = 0x80;
pub const FLG_HEAP_ENABLE_TAGGING: u32 = 0x800;
pub const FLG_HEAP_DISABLE_COALESCING: u32 = 0x0020_0000;
pub const FLG_HEAP_PAGE_ALLOCS: u32 = 0x0200_0000;

/// HeapCompatibilityInformation and its values.
pub const HEAP_COMPATIBILITY_INFORMATION: u32 = 0;
pub const HEAP_STD: u32 = 0;
pub const HEAP_LFH: u32 = 2;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_NO_MORE_ENTRIES: u32 = 0x8000_001a;
pub const STATUS_UNSUCCESSFUL: u32 = 0xc000_0001;
pub const STATUS_INVALID_INFO_CLASS: u32 = 0xc000_0003;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
pub const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
pub const STATUS_NO_MEMORY: u32 = 0xc000_0017;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xc000_0023;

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
        // SAFETY: as above (int3).
        unsafe {
            core::arch::asm!("int3")
        };
    }
}

/// The prebuilt `core` refers to the unwinding personality even with panic=abort; nothing here
/// unwinds, so it is never called.
#[cfg(all(not(test), feature = "ntdll"))]
#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}
