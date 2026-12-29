// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K4.5 step 1 (docs/designs/k4-file-io.md, "K4.5 plan"): a console screen buffer's mode answered
//! in the process.
//!
//! The C runtime asks `GetConsoleMode` before every console write, so a program printing progress
//! makes one `IOCTL_CONDRV_GET_MODE` per write. Since K4.2 the server answers a flagged one itself
//! while it knows the buffer's mode: it learns the mode when conhost completes a `GET_MODE` or
//! `SET_MODE`, and forgets it the moment a `SET_MODE` is queued (before conhost can apply it).
//! The server now also publishes what it knows in a table of the files area
//! (`super::share::Area::con_set`), keyed by the screen buffer's object identity and written
//! only by the server. A process answers the query on a handle whose mirror entry names that
//! object:
//! - the identity is the handle's object, as the handle mirror shows it (so duplicated handles in
//!   other processes find the same entry), read before and after the table and required to be
//!   unchanged (same sequence and generation): the handle stayed open, so its object, and its
//!   identity, cannot have been reused meanwhile;
//! - the IOSB layout depends on the handle's options, which only the server knows: they are learnt
//!   from the first server-answered query on that handle (by index and generation), and until then
//!   the query takes the request path.
//!
//! Verify mode (`VMMATE_NT_VERIFY=FILE`): the request is made, and its answer compared with what
//! the table said. Switch: `VMMATE_NT_OFF=console_mode`.

use super::open::area;
use super::share;
use super::{FILE_CONSOLE_MODE, FILE_VERIFY, ctr};
use crate::obj;
use core::sync::atomic::{AtomicU64, Ordering};

/// Handles whose options are known, one word each (no torn reads): (index + 1) << 34 |
/// generation << 2 | the two options the IOSB depends on (`FILE_SYNCHRONOUS_IO_ALERT` /
/// `_NONALERT`, as 1 and 2). `LEARNT` sets of two ways (stdout and stderr in one set both stay);
/// a handle's options never change, so a race that stores a key twice is harmless.
const LEARNT: usize = 16;
static LEARNT_OPTS: [AtomicU64; LEARNT * 2] = [const { AtomicU64::new(0) }; LEARNT * 2];
const SYNC_ALERT: u32 = 0x10;
const SYNC_NONALERT: u32 = 0x20;

/// The handle's (index + 1) << 34 | generation << 2.
fn key_of(handle: u32, hgen: u32) -> Option<u64> {
    let index = (handle >> 2).checked_sub(1)? as u64;
    Some((index + 1) << 34 | (hgen as u64) << 2)
}

fn slot_of(key: u64) -> usize {
    ((key >> 34) as usize ^ (key >> 2) as usize) % LEARNT
}

/// CON1: the handle's learnt IOSB options (None: not learnt yet).
pub(super) fn learnt_options(handle: u32, hgen: u32) -> Option<u32> {
    options_of(key_of(handle, hgen)?)
}

fn options_of(key: u64) -> Option<u32> {
    let set = slot_of(key) * 2;
    let v = LEARNT_OPTS[set..set + 2]
        .iter()
        .map(|w| w.load(Ordering::Acquire))
        .find(|v| v & !3 == key)?;
    Some((if v & 1 != 0 { SYNC_ALERT } else { 0 }) | (if v & 2 != 0 { SYNC_NONALERT } else { 0 }))
}

/// Into the set's first way; the way it held moves to the second (the older one leaves).
fn learn(key: u64, options: u32) {
    let bits = (options & SYNC_ALERT != 0) as u64 | ((options & SYNC_NONALERT != 0) as u64) << 1;
    let set = slot_of(key) * 2;
    let first = LEARNT_OPTS[set].load(Ordering::Acquire);
    if first & !3 != key {
        LEARNT_OPTS[set + 1].store(first, Ordering::Release);
    }
    LEARNT_OPTS[set].store(key | bits, Ordering::Release);
}

/// The mode `GET_MODE` on `handle` answers from the server's table: its screen buffer's, or for a
/// console output object the active screen buffer's of this process's console (where the server
/// sends such a request), and the sequence of the entry that gave it. `e1` is the handle's mirror
/// entry read by the caller; it and the process's console are checked unchanged around the read.
/// None: ask the server.
fn lookup(handle: u32, e1: obj::layout::EntryVal) -> Option<(u32, u32)> {
    let a = area()?;
    let found = match a.con_get_seq(e1.obj)? {
        (share::con::BUFFER, m, seq) => (m, seq),
        (share::con::OUTPUT, _, _) => {
            let region = obj::mirror::region()?;
            let c1 = a.con_proc(region)?;
            let (kind, m, seq) = a.con_get_seq(c1)?;
            if kind != share::con::CONSOLE || a.con_proc(region) != Some(c1) {
                return None;
            }
            (m, seq)
        }
        _ => return None,
    };
    let e2 = obj::live(handle)?;
    (e1 == e2).then_some(found)
}

/// ntdll: a flagged `IOCTL_CONDRV_GET_MODE` (no event, APC or completion; no input, a 4-byte
/// output) on `handle`. 1: answered, `*mode` the mode and `*options` the handle's options (for
/// the IOSB). 0: ask the server.
///
/// # Safety
/// The out pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_console_mode_local(
    handle: u32,
    mode: *mut u32,
    options: *mut u32,
) -> i32 {
    let f = super::vmm_nt_file_features();
    if f & FILE_CONSOLE_MODE == 0 || f & FILE_VERIFY != 0 {
        return 0;
    }
    // one read of the mirror entry: the options' key and the identity come from the same one
    let found = obj::live(handle).and_then(|e| {
        let opts = options_of(key_of(handle, e.hgen)?)?;
        lookup(handle, e).map(|(m, _)| (m, opts))
    });
    match found {
        Some((m, opts)) => {
            super::bump(ctr::CONSOLE_MODE_LOCAL);
            // SAFETY: caller contract.
            unsafe {
                *mode = m;
                *options = opts;
            }
            1
        }
        None => {
            super::bump(ctr::CONSOLE_MODE_SERVER);
            0
        }
    }
}

/// ntdll, before a flagged `GET_MODE` goes to the server: the handle's mirror entry as a key
/// (0: none), for [`vmm_console_mode_learn`] after the reply.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_console_mode_snapshot(handle: u32) -> u64 {
    if super::vmm_nt_file_features() & FILE_CONSOLE_MODE == 0 {
        return 0;
    }
    obj::live(handle)
        .and_then(|e| key_of(handle, e.hgen))
        .unwrap_or(0)
}

/// ntdll: the server answered a flagged `GET_MODE` on `handle` with success: remember the handle's
/// `options` under `key` (taken before the request), only when the handle is still that one.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_console_mode_learn(handle: u32, key: u64, options: u32) {
    if key == 0 || super::vmm_nt_file_features() & FILE_CONSOLE_MODE == 0 {
        return;
    }
    if obj::live(handle).and_then(|e| key_of(handle, e.hgen)) == Some(key) {
        learn(key, options);
    }
}

/// ntdll, verify mode, before the request: what the table says (`*mode`) and the entry's
/// sequence (`*token`); 1 when it would have answered.
///
/// # Safety
/// The out pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_console_mode_predict(
    handle: u32,
    mode: *mut u32,
    token: *mut u32,
) -> i32 {
    let f = super::vmm_nt_file_features();
    if f & FILE_CONSOLE_MODE == 0 || f & FILE_VERIFY == 0 {
        return 0;
    }
    match obj::live(handle).and_then(|e| lookup(handle, e)) {
        Some((m, seq)) => {
            // SAFETY: caller contract.
            unsafe {
                *mode = m;
                *token = seq;
            }
            1
        }
        None => 0,
    }
}

/// ntdll, verify mode, after the request: the server answered `status` and (on success) `got`;
/// the table had predicted `mode` with entry sequence `token`. A different answer while the entry
/// changed meanwhile is a race (`file-vraced`), else a difference, a local success where the server
/// failed included.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_console_mode_compare(
    handle: u32,
    mode: u32,
    token: u32,
    status: u32,
    got: u32,
) {
    const STATUS_PENDING: u32 = 0x103;
    if status == STATUS_PENDING {
        // no final answer to compare
        super::bump(ctr::VRACED);
        return;
    }
    let same = status == 0 && got == mode;
    if !same {
        let now = obj::live(handle).and_then(|e| lookup(handle, e));
        if now.map(|(_, seq)| seq) != Some(token) {
            super::bump(ctr::VRACED);
            return;
        }
        static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            crate::log::line(format_args!(
                "verify console mode: the table said {mode:#x}, the server answered {status:#x} / {got:#x}"
            ));
        }
    }
    super::vmm_nt_file_count(ctr::VERIFY as u32, same as i32);
}

/// wineserver: the entry of console object `obj` (its identity, as the handle mirror shows it) of
/// `kind` (`share::con::*`): `mode` when `known`, else removed (a mode change queued, the active
/// buffer's mode not known, the object going).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_console_mode_publish(kind: u32, obj: u64, mode: u32, known: i32) {
    if let Some(a) = super::open::server_area() {
        a.con_set(kind, obj & crate::obj::layout::OBJ_MASK, mode, known != 0);
    }
    // CON1: an output object's route lives as long as the object (its K4.5 entry is published
    // at creation and withdrawn when it goes)
    if kind == share::con::OUTPUT {
        super::conring::server_output(obj, known != 0);
    }
}

/// wineserver: the process with K2 region `region` is attached to console `console` (0: none).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_console_process(region: i32, console: u64) {
    if let Some(a) = super::open::server_area()
        && region >= 0
    {
        a.con_proc_set(region as usize, console & crate::obj::layout::OBJ_MASK);
    }
    if region >= 0 {
        super::conring::server_proc(region as usize, console);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learnt_options_by_index_and_generation() {
        let k = key_of(0x1010, 7).unwrap();
        learn(k, 0x20 | 0x4000);
        assert_eq!(
            options_of(k),
            Some(0x20),
            "only the options the IOSB depends on"
        );
        // another generation of the same index (the handle value reused): not known
        assert_eq!(options_of(key_of(0x1010, 8).unwrap()), None);
        assert_eq!(key_of(0, 1), None);
    }

    #[test]
    fn two_handles_in_one_set_both_stay_learnt() {
        // Indexes 1 and 17 share a set (stdout and stderr, one time in 16)
        let a = key_of(2 << 2, 3).unwrap();
        let b = key_of(18 << 2, 3).unwrap();
        assert_eq!(slot_of(a), slot_of(b));
        learn(a, 0x20);
        learn(b, 0x10);
        assert_eq!(options_of(a), Some(0x20));
        assert_eq!(options_of(b), Some(0x10));
        // relearning the first way's key keeps the second
        learn(b, 0x10);
        assert_eq!(options_of(a), Some(0x20));
        // a third handle in the set evicts the older of the two
        let c = key_of(34 << 2, 3).unwrap();
        assert_eq!(slot_of(c), slot_of(a));
        learn(c, 0x20);
        assert_eq!(options_of(c), Some(0x20));
        assert_eq!(options_of(b), Some(0x10));
        assert_eq!(options_of(a), None);
    }
}
