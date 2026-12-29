// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The host calls of vmmate-ntmem, one implementation per OS (the
//! pattern of vmmate-nt's and vmmate-server's host modules). macOS is the product: this crate
//! is linked into Wine's `ntdll.so` and the wineserver there, and every Darwin item is the call
//! the modules made before the split, or a re-export of the same libc item. Linux is a test host
//! only (scripts/ntmem-linux-tests.py); nothing built for Linux is linked into an engine.

pub use vmmate_server::host::{errno, kq, set_errno, set_thread_name};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
