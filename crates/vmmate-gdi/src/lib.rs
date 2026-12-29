//! vmmate's GDI engine (`docs/designs/wine-exit.md` §6 rank 6, §9 "WX-4 GDI engine").
//!
//! Phase 1, the DIB engine: Wine's win32u renders every GDI call on a DIB section or memory DC
//! (and, through the window surfaces, every window's paint) with the primitives of
//! `dlls/win32u/dibdrv/primitives.c`, one `primitive_funcs` table per pixel format. This crate
//! reimplements those primitives in Rust, bit-exact (the oracle tests run Wine's own C on the
//! same inputs and compare every byte), with the hot paths restructured and vectorised (NEON):
//! HALFTONE StretchBlt, blits, fills, AlphaBlend, glyphs. It slots into win32u per primitive
//! ([`install`]) when the engine process runs with `VMMATE_GDI=1` (the controller's policy sets
//! the default; `VMMATE_GDI=0` turns it off), Wine's function kept for every slot not implemented
//! here and for the slots `VMMATE_GDI_WINE` names.
//!
//! Implemented: every raster format's table: all of `funcs_8888`, `funcs_32`, `funcs_24`,
//! `funcs_555` and `funcs_16` except `create_dither_masks` (a no-op there), and all 18 slots of
//! `funcs_8`, `funcs_4` and `funcs_1`. Next: the dibdrv driver layer (clipping, pens, brushes,
//! regions).
//!
//! Phase 2, the DC/object table ([`objtab`], `VMMATE_GDI_DC=1`): a lock-free `get_dc_ptr` over a
//! shadow of win32u's handle table and a type-stable DC pool, hooked into win32u's own
//! `get_dc_ptr` / `alloc_gdi_handle` / `free_gdi_handle` / `alloc_dc_ptr` (not through
//! vmmate-nt's `gdi` family: these are win32u-internal calls made by nearly every `NtGdi*` entry,
//! not system calls).
//!
//! Panics: the workspace builds with `panic = "abort"` (the cdylib included), so the `extern "C"`
//! entry points are not wrapped in `catch_unwind` (it would catch nothing). Instead they have no
//! reachable panic paths: no allocation that can abort (HALFTONE's tables use `try_reserve` and
//! fall back to the allocation-free reference loop), no `eprintln!` (logging ignores write
//! errors), integer division through [`color::sdiv`]-style helpers, and slice indexes bounded by
//! the dibdrv contract the oracle tests exercise.

pub mod color;
pub mod halftone;
pub mod install;
pub mod objstate;
pub mod objtab;
mod prim1;
mod prim16;
mod prim24;
mod prim32;
mod prim8;
mod prim_lo;
pub mod px;
pub mod types;

pub use install::{FORMATS, overlay};
pub use types::*;
