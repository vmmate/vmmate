// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier/LICENSE)
//! Signed shared-code carriers of native PE images (OPT-LAUNCH;
//! docs/designs/opt-launch-shared-image.md, "Step 1").
//!
//! Under the hardened runtime macOS refuses PROT_EXEC on pages mapped from a PE file, so
//! patches-arm64/0011 copies every native code section into anonymous memory in every process.
//! A carrier is an arm64 Mach-O, signed like every other engine library, whose pages hold the
//! executable sections of one PE at byte offset = RVA (vmmate-ntmem image.rs's layout). After
//! `fcntl(F_ADDFILESIGS_RETURN)` a hardened process can map them `MAP_PRIVATE | MAP_FIXED` RX:
//! file-backed, validated by the kernel, shared by every process.
//!
//! [`format`] is `no_std`, allocation-free and safe, for the loader in vmmate-ntmem (LGPL).
//! The std writer and checker and the `vmmate-carrier` build tool are crates/vmmate-carrier-tool:
//! a std feature here would be unified into the no_std loader by any workspace build.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod format;
