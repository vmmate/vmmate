// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NPIPE (docs/designs/npipe-ring.md, K4b.2): the data path of connected byte-mode pipes in the
//! process. [`ring`] is the shared object's protocol (both sides, tested on the host).

pub mod client;
pub mod ring;
pub mod srv;
