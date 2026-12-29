// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! FILE_SKIP_COMPLETION_PORT_ON_SUCCESS for plain-file overlapped I/O (IO1, engine patch arm64ec/0075;
//! `VMMATE_NT_ON=io_skip`, default off, [`crate::file::FILE_IO_SKIP`]).
//!
//! Wine serves an overlapped read or write of a plain file synchronously, then reports
//! STATUS_PENDING and posts the completion through the server (`add_fd_completion`), so the skip
//! flag never applies and every such call costs one server round trip. file.c reports a successful
//! FileIoCompletionNotificationInformation here ([`vmm_io_skip_set`]), which marks the handle's
//! cached descriptor (`ST_SKIPPORT`; dropped with the handle, so a reused handle value never
//! inherits it), and asks [`vmm_io_skip_port`] after a synchronous success: when it answers 1 the
//! call returns STATUS_SUCCESS and posts no packet, Windows' answer for a fast-I/O completion.
//!
//! The mark is per handle, while Windows keeps it per file object: a duplicate
//! of the handle, or a handle whose descriptor is not cached, keeps Wine's PENDING plus packet. That
//! is safe (an app must always accept a packet) but differs from Windows.

use crate::file::{FILE_IO_SKIP, vmm_nt_file_features};
use crate::obj::{vmm_nt_fd_flags, vmm_nt_fd_mark};

/// `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`.
pub const SKIP_COMPLETION_PORT_ON_SUCCESS: u32 = 1;
/// `vmm_nt_fd_flags`' / `vmm_nt_fd_mark`'s skip bit (engine/nt/vmmate_nt.h `VMM_FD_SKIP_PORT`).
pub const FD_SKIP_PORT: u32 = 16;

/// file.c: FileIoCompletionNotificationInformation with `flags` succeeded on `handle`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_skip_set(handle: u32, flags: u32) {
    if flags & SKIP_COMPLETION_PORT_ON_SUCCESS != 0 && vmm_nt_file_features() & FILE_IO_SKIP != 0 {
        vmm_nt_fd_mark(handle, FD_SKIP_PORT, 0);
    }
}

/// file.c: 1 when a synchronous success on `handle` skips its completion packet.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_skip_port(handle: u32) -> i32 {
    (vmm_nt_file_features() & FILE_IO_SKIP != 0 && vmm_nt_fd_flags(handle) & FD_SKIP_PORT != 0)
        as i32
}
