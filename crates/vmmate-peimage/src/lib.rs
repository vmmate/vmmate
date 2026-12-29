//! `vmmate-peimage`: PE32/PE32+ headers, data directories, sections and the import table, from
//! untrusted bytes. The part of VMMate's PE loader core (vmmate-pe, which re-exports it) that the
//! LGPL service host (vmmate-svchost) needs, split out so that only this part is LGPL-2.1-or-later.
//!
//! PE input is untrusted: no `unsafe`, every read is bounds-checked, tables have limits, and
//! malformed input returns an [`Error`] (never a panic). Design: docs/designs/rust-loader.md.
#![forbid(unsafe_code)]

pub mod error;
pub mod image;
pub mod imports;
#[doc(hidden)]
pub mod read;

pub use error::{Error, Result};
pub use image::Pe;
