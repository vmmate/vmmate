// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! `vmmate-server`: the wineserver's replacement, built request family by request family
//! (docs/designs/vmmate-server.md; hotspot census rows 1 and 9).
//!
//! Phase 1 (this crate today):
//! - the **registry mirror** ([`layout`], [`writer`], [`reader`]): the server publishes the
//!   keys clients open into a per-environment shared mapping; clients answer `get_key_value`,
//!   `enum_key` and `enum_key_value` from it in-process (no round trip, no system call), with
//!   per-request fallback to the server for anything not mirrored;
//! - the **shared-memory request transport** ([`ring`]), a measured prototype (`ringbench`)
//!   for the request families that must still reach a server;
//! - the **user mirror** ([`user`], [`user_writer`], [`user_reader`]): window properties, the
//!   global atom table and each thread's hook chains published by the server; clients answer
//!   `get_window_property`, `get_window_properties`, `get_hook_info` and `start_hook_chain` /
//!   `finish_hook_chain` in-process (patch 0049, window manager + message queue phase 1).
//!
//! Phase 2: the native server process (`src/bin/vmmate-server.rs`, `src/server`) owns the
//! whole registry family; clients reach it through [`proto`]'s rings ([`client`]); the mirror
//! is written by it.
//!
//! Linked into Wine through vmmate-ntmem's staticlib (wineserver and ntdll.so, patch 0040);
//! C view in engine/server/vmmate_server.h ([`ffi`]). `no_std`: no allocation, every reader
//! entry point is safe in a signal handler and never blocks.
#![cfg_attr(not(test), no_std)]

pub mod client;
pub mod dclose;
pub mod ffi;
pub mod host;
pub mod kusertick;
pub mod layout;
pub mod local;
pub mod proto;
pub mod reader;
pub mod region;
pub mod ring;
pub mod shmobj;
pub mod srvptid;
pub mod srvqos;
pub mod srvshm;
pub mod user;
pub mod user_ffi;
pub mod user_reader;
pub mod user_writer;
pub mod writer;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod user_tests;
#[cfg(test)]
mod user_update_tests;
#[cfg(test)]
mod user_win_tests;
