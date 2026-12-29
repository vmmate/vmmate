// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Served system calls, one module per family (K2: `obj.rs`, K3: `sync.rs`/`wait.rs`, ...).
//! Each module declares its `Entry` statics; `crate::ENTRIES` lists them.

pub mod obj;
pub mod sync;
pub mod time;
pub mod wait;
