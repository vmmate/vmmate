// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The native server's own host calls, one implementation per OS (the crate's `host` module holds
//! the ones the library shares). Darwin is the product; Linux is a test host only.

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
