// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The host calls the registry mirror, the rings, the native server and vmmate-ntmem share, one
//! implementation per OS (vmmate-nt's host module is the pattern).
//! macOS is the product: this crate is linked into Wine's `ntdll.so` and the wineserver there
//! (through vmmate-ntmem's staticlib), and every Darwin item is the call those modules made before
//! the split, or a re-export of the same libc item. Linux is a test host only: cloud lanes build the
//! crates and run their tests on x86_64 and on aarch64 under qemu-user
//! (scripts/ntmem-linux-tests.py); nothing built for Linux is linked into an engine.
//!
//! [`kq`] is kqueue: on Darwin libc's own items, on Linux an emulation over epoll of the filters
//! these crates use, so the kqueue callers (the server's event thread, fswatch, delay, the spawn
//! reaper) run their own code on both hosts.

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
