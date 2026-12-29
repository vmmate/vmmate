// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! U4 (docs/designs/k4-file-io.md "U4"): in-process completion packets for overlapped I/O
//! on plain files.
//!
//! Wine serves an overlapped read or write of a plain file synchronously in the caller and then
//! sends `add_fd_completion` so that the server queues the packet: one request per completion.
//! When the handle is bound to a local K3 port ([`super::bind`]) whose feed has a live ring that
//! holds nothing (ovdone's rule, `iocp::local_ok`: no feed packet can be older, no pool packet waits
//! on the late list), the caller pushes the packet onto the port's queue itself, after it wrote the
//! IOSB (engine patch arm64ec/0089 calls [`vmm_io_file_post`] first in `add_completion`, for
//! `async` TRUE only). Otherwise the request goes as before, behind the feed's packets.
//!
//! Order: the IOSB store comes before the push in program order and the push is a release through
//! the dispatcher lock, which every remover takes (acquire) before it pops, on arm64 and for
//! TSO-emulated x64 guests alike. `async` FALSE (an early error, WriteFileGather) keeps the
//! request: the server applies the file object's skip-on-success flag, which the process does not
//! mirror.
//!
//! On by default ([`crate::config::DEFAULT_ON`]); `VMMATE_NT_OFF=io_post` (or `VMMATE_NT_FILE=0`,
//! `VMMATE_NT=0`) is the kill switch, and `VMMATE_NT_OFF=cring` leaves it nothing to do (no feed
//! has a ring).

use super::bind;
use crate::family::Family;
use crate::stats::{self, pseudo};
use crate::sync::Guard;
use crate::sync::iocp::{self, FilePost, Pkt};
use core::sync::atomic::{AtomicU32, Ordering};

/// Whether U4's posts are on.
pub fn on() -> bool {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = crate::config().opted_in(b"io_post", Family::File);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// ntdll's `add_completion` with `async` TRUE, after the IOSB was written: 1 when the packet for
/// `handle`'s port (completion value `cvalue`) was queued here, 0 for Wine's request.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_file_post(handle: u32, cvalue: u64, status: u32, info: u64) -> i32 {
    if !on() {
        return 0;
    }
    match bind::file_key(handle) {
        Some(file) => post_key(file, cvalue, status, info) as i32,
        None => {
            stats::pseudo_add(pseudo::IO_POST_UNBOUND, 1);
            0
        }
    }
}

/// [`vmm_io_file_post`] for the file's record key: whether it was queued here.
pub fn post_key(file: u64, cvalue: u64, status: u32, info: u64) -> bool {
    let g = Guard::new();
    let Some(b) = bind::lookup(&g, file) else {
        drop(g);
        stats::pseudo_add(pseudo::IO_POST_UNBOUND, 1);
        return false;
    };
    let r = iocp::post_file(
        g,
        b.port,
        b.port_hgen,
        Pkt::new(b.key, cvalue, status, info),
    );
    stats::pseudo_add(
        match r {
            FilePost::Local => pseudo::IO_POST_LOCAL,
            FilePost::Ring => pseudo::IO_POST_SRV_RING,
            FilePost::Port => pseudo::IO_POST_SRV_PORT,
        },
        1,
    );
    r == FilePost::Local
}
