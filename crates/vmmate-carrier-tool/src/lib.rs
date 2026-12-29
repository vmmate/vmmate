// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier-tool/LICENSE)
//! The carrier writer and checker (std) behind the `vmmate-carrier` build tool (OPT-LAUNCH;
//! docs/designs/opt-launch-shared-image.md, "Step 1"). The format itself is the no_std crate
//! vmmate-carrier, which the loader in vmmate-ntmem links; the std side lives here so that no
//! workspace build can unify std into that no_std loader (it has its own panic handler).
#![forbid(unsafe_code)]

pub use vmmate_carrier::format;
pub mod writer;
