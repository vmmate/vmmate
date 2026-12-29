//! `vmmate-pe`: the PE loader core VMMate owns (phase 1: parsing + load plan, host-tested).
//!
//! - [`image`], [`imports`]: PE32/PE32+ headers, sections, RVA translation and the import table
//!   (vmmate-peimage, re-exported: the part the LGPL service host links).
//! - [`reloc`], [`exports`], [`tls`], [`loadcfg`]: the tables a loader acts on.
//! - [`apiset`]: data-driven `api-ms-win-*` resolution.
//! - [`resource`]: the icon and version strings a person sees (vmmate's app list).
//! - [`map`]: lay an image out by RVA and relocate it (host side).
//! - [`plan`]: the deterministic load plan (map/bind/publish/init order, visibility).
//! - [`verify`]: invariant checker for any step sequence.
//!
//! PE input is untrusted: no `unsafe`, every read is bounds-checked, tables have limits, and
//! malformed input returns an [`Error`] (never a panic). Design: docs/designs/rust-loader.md.
#![forbid(unsafe_code)]

pub mod apiset;
pub mod arm64x;
pub mod exports;
pub mod loadcfg;
pub mod map;
pub mod plan;
pub mod reloc;
pub mod resource;
pub mod tls;
pub mod verify;

use vmmate_peimage::read;
pub use vmmate_peimage::{Error, Pe, Result, error, image, imports};
