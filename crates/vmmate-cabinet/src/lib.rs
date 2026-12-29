// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! vmmate's cabinet.dll decoders (docs/designs/msi-rust.md §11).
//!
//! Every decoder reproduces Wine's `cabinet.dll` output byte for byte on valid input and returns an
//! error, never undefined behaviour, where Wine's C reads or writes out of bounds.

pub mod cab;
pub mod face;
pub mod fdi;
pub mod lzx;
pub mod mszip;
pub mod qtm;

#[cfg(test)]
mod fdi_tests;
