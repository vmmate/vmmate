// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The host calls several modules share, one implementation per OS. macOS is the product: the
//! crate is linked into Wine's `ntdll.so` and the wineserver there, and every Darwin body is the
//! code those modules carried before. Linux is a test host only: cloud
//! lanes build the crate and run its tests on x86_64 and on aarch64 under qemu-user
//! (scripts/nt-linux-tests.py); nothing built for Linux is linked into an engine.
//!
//! A module whose host code is its own subject (the sync primitives, sync/os) keeps it in its own
//! per-OS children instead.

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
