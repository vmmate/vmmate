// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The interface this crate pins (docs/designs/vmmate-nt.md "Pins"): the layout of a system
//! service table as Windows documents it (`KeServiceDescriptorTable`, `KeAddSystemServiceTable`)
//! and Wine's dispatchers read it, the system-call id encoding and the status codes used here.
//!
//! The dispatcher of every architecture (`__wine_syscall_dispatcher` in Wine's
//! `dlls/ntdll/unix/signal_<arch>.c`) takes `id & 0xfff` as the index and `(id >> 12) & 3` as
//! the table, reads `ServiceTable[index]` and calls it with the caller's arguments (on arm64
//! after the Apple ABI repack driven by `CounterTable`, patches-arm64/0002). Patch 0059's C
//! side asserts the same layout (`C_ASSERT`), so a Wine update that changes it fails to build.

use core::mem::{offset_of, size_of};

/// `SYSTEM_SERVICE_TABLE` (winternl.h): four pointer-sized fields.
#[repr(C)]
pub struct SystemServiceTable {
    /// Function pointers, one per system call.
    pub service_table: *mut usize,
    /// Wine leaves it NULL; VMMate's arm64 engine keeps the per-call ABI repack codes here.
    pub counter_table: *mut usize,
    /// Number of entries.
    pub service_limit: usize,
    /// Bytes of arguments per call (8 per argument on 64-bit).
    pub argument_table: *const u8,
}

const _: () = assert!(size_of::<SystemServiceTable>() == 4 * size_of::<usize>());
const _: () = assert!(offset_of!(SystemServiceTable, service_table) == 0);
const _: () = assert!(offset_of!(SystemServiceTable, counter_table) == size_of::<usize>());
const _: () = assert!(offset_of!(SystemServiceTable, service_limit) == 2 * size_of::<usize>());
const _: () = assert!(offset_of!(SystemServiceTable, argument_table) == 3 * size_of::<usize>());

/// Tables: 0 = ntdll (`Nt*`), 1 = win32u (`NtUser*`, `NtGdi*`, D3DKMT...). 2 and 3 are unused.
pub const TABLES: usize = 4;
/// Index bits of a system-call id.
pub const INDEX_BITS: u32 = 12;
/// Entries a table can have (the id's index field).
pub const MAX_ENTRIES: usize = 1 << INDEX_BITS;

/// `(table << 12) | index`, as the PE side's system-call stubs load it.
pub const fn syscall_id(table: u32, index: u32) -> u32 {
    (table << INDEX_BITS) | index
}

/// The table of a system-call id.
pub const fn id_table(id: u32) -> usize {
    ((id >> INDEX_BITS) & 3) as usize
}

/// The index of a system-call id.
pub const fn id_index(id: u32) -> usize {
    (id & 0xfff) as usize
}

pub type NtStatus = u32;
pub const STATUS_SUCCESS: NtStatus = 0;

/// 100 ns units per second: Windows' FILETIME/LARGE_INTEGER time unit and the performance
/// counter frequency Wine reports (Windows reports 10 MHz on x64 as well).
pub const TICKS_PER_SEC: u64 = 10_000_000;
/// Seconds from 1601-01-01 (FILETIME epoch) to 1970-01-01 (Unix epoch).
pub const SECS_1601_TO_1970: u64 = 11_644_473_600;
