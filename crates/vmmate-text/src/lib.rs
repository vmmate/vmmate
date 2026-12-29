// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
//! vmmate's text core (docs/designs/wine-exit.md §9): Uniscribe in portable Rust.
//!
//! Behaviour follows Wine's Uniscribe (dlls/gdi32/uniscribe) exactly, since apps see Wine's answers
//! today and Wine's usp10/gdi32 tests are the oracle; the data structures do not: OpenType lookups
//! are compiled once per face and shared process-wide, character classes come from flat tables, and
//! no call goes back to GDI for data the core already holds.
//!
//! Modules:
//! - [`types`]: the C structures (usp10.h / wingdi.h layouts).
//! - [`font`]: the device-context trait the faces implement.
//! - [`script`]: Wine's script enumeration and properties, character -> script.
//! - [`bidi`]: UAX #9 as Wine's bidi.c applies it (levels, strengths, reordering).
//! - [`itemize`]: ScriptItemize(OpenType), ScriptIsComplex, ScriptLayout, digit substitution.
//! - [`brk`]: ScriptBreak (UAX #14 line breaking and the per-script word breaks).
//! - [`ot`]: OpenType GSUB/GPOS/GDEF/cmap, parsed and compiled once per face.
//! - [`shape`]: Wine's shape.c: per-script features, contextual shaping, glyph properties.
//! - [`usp`]: the API layer: script caches, ScriptShape/Place/..., script-string analysis.

pub mod font;
pub mod types;

pub mod bidi;
pub mod brk;
pub mod itemize;
pub mod script;
pub mod tables;

pub mod ot;
pub mod shape;

pub mod usp;
