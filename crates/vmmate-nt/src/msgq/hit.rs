// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The hit-test cache (docs/designs/inproc-msgqueue-afd.md §5e): win32u's
//! `list_children_from_point` (every `window_from_point`: `WindowFromPoint`, `TrackMouseEvent`'s
//! leave and hover checks, `ChildWindowFromPoint`) asks the wineserver for the windows under a
//! point, one `get_window_children_from_point` round trip each. Unity runs Wine's mouse-tracking
//! system timer, whose every tick dispatches `update_mouse_tracking_info` and makes that trip
//! (M-SRV9: 8-14 % of Spaceship's busy samples).
//!
//! The answer depends only on the window tree, which the server owns. So the server keeps a stamp,
//! its count of window changes, in each process's msgq header ([`super::srv::STAMP_OFF`]), and
//! bumps it inside every change before that request's reply ([`super::srv::vmm_msgq_srv_wtree`]).
//! The process keeps the last answers with the stamp it read *before* asking. A cached answer is
//! used only while the stamp is still the same: no window changed since the answer was asked for,
//! so the server would answer the same (a change the server made after we read the stamp makes the
//! stored entry stale at once). Any doubt asks the server: a stamp of 0 (switch off, no msgq
//! object), a busy table, a list longer than an entry.
//!
//! Switches: `VMMATE_NT_ON=msgq,hitcache` in the wineserver's environment (default off; with it
//! off every stamp stays 0); `VMMATE_NT_OFF=hitcache` in the process; `VMMATE_NT_VERIFY=hitcache`:
//! every lookup asks the server, and the answer is compared with what the cache would have said.
//! Family WM (`VMMATE_NT_WM=0`, `VMMATE_NT_VERIFY=WM` cover it), on both sides.
//!
//! A thread that keeps requests (patch 0050's batch, 0054's overlay: its own window writes the
//! server has not seen) never gets a cached answer: ntdll passes patch 0050's
//! `vmm_server_pending()` as `kept`, and [`vmm_nt_msgq_hit_get`] then asks the server, whose
//! request carries those writes first (counted as `hit.kept`).
//!
//! Not modelled with loom: [`Table`] and the server's registry are a try-lock and a spin lock over
//! plain data (their statics need const atomics, which loom's are not); the threaded host tests
//! and the stamp-order test cover them.

use super::srv::STAMP_OFF;
use super::{MAP, MODE_OFF, MODE_ON, MODE_VERIFY, count, vmm_nt_msgq_mode};
use crate::stats::pseudo;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Entries in the process's table: the tracking timer asks one key, `WindowFromPoint` callers a few.
pub const ENTRIES: usize = 8;
/// Windows per entry; a longer list is never cached (the server's first buffer holds 127).
pub const MAXH: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    pub parent: u32,
    pub x: i32,
    pub y: i32,
    pub dpi: u32,
}

#[derive(Clone, Copy)]
struct Entry {
    /// 0: empty.
    stamp: u64,
    key: Key,
    count: u32,
    h: [u32; MAXH],
}

const EMPTY: Entry = Entry {
    stamp: 0,
    key: Key {
        parent: 0,
        x: 0,
        y: 0,
        dpi: 0,
    },
    count: 0,
    h: [0; MAXH],
};

/// What [`Table::put`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Put {
    pub stored: bool,
    /// With `verify`: whether the entry the cache held for this key and stamp listed the same
    /// windows (None: it held none).
    pub same: Option<bool>,
}

/// The table, under a try-lock: a thread that finds it taken asks the server instead of waiting.
pub struct Table {
    lock: AtomicU32,
    next: UnsafeCell<usize>,
    e: UnsafeCell<[Entry; ENTRIES]>,
}

// SAFETY: `next` and `e` are only touched with `lock` held.
unsafe impl Sync for Table {}

impl Table {
    pub const fn new() -> Table {
        Table {
            lock: AtomicU32::new(0),
            next: UnsafeCell::new(0),
            e: UnsafeCell::new([EMPTY; ENTRIES]),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut [Entry; ENTRIES], &mut usize) -> R) -> Option<R> {
        // kill-safe: a thread ended inside would turn the cache off for the process's life
        let _held = crate::sync::signals::Held::new();
        self.lock
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        // SAFETY: the lock is held.
        let r = unsafe { f(&mut *self.e.get(), &mut *self.next.get()) };
        self.lock.store(0, Ordering::Release);
        Some(r)
    }

    /// The windows cached for `key` at `stamp`, copied into `out`: their count, or None.
    pub fn get(&self, stamp: u64, key: Key, out: &mut [u32]) -> Option<usize> {
        if stamp == 0 {
            return None;
        }
        self.with(|e, _| {
            let hit = e.iter().find(|x| x.stamp == stamp && x.key == key)?;
            let n = hit.count as usize;
            out.get_mut(..n)?.copy_from_slice(&hit.h[..n]);
            Some(n)
        })
        .flatten()
    }

    /// Keeps the server's answer `list` for `key`, asked with `stamp` read before the request.
    pub fn put(&self, stamp: u64, key: Key, list: &[u32], verify: bool) -> Put {
        let none = Put {
            stored: false,
            same: None,
        };
        if stamp == 0 || list.len() > MAXH {
            return none;
        }
        self.with(|e, next| {
            let same = verify
                .then(|| e.iter().find(|x| x.stamp == stamp && x.key == key))
                .flatten()
                .map(|x| &x.h[..x.count as usize] == list);
            let i = e
                .iter()
                .position(|x| x.key == key && x.stamp != 0)
                .unwrap_or_else(|| {
                    let i = *next;
                    *next = (i + 1) % ENTRIES;
                    i
                });
            // an answer asked before a newer one was stored must not replace it
            if e[i].key == key && e[i].stamp > stamp {
                return Put {
                    stored: false,
                    same,
                };
            }
            let x = &mut e[i];
            x.stamp = stamp;
            x.key = key;
            x.count = list.len() as u32;
            x.h[..list.len()].copy_from_slice(list);
            Put { stored: true, same }
        })
        .unwrap_or(none)
    }
}

impl Default for Table {
    fn default() -> Self {
        Table::new()
    }
}

static TABLE: Table = Table::new();

/// 0 undecided, else 1 + mode.
static MODE: AtomicU32 = AtomicU32::new(0);

/// The process's mode: off with msgq off or `VMMATE_NT_OFF=hitcache`, verify with
/// `VMMATE_NT_VERIFY=hitcache`.
pub fn mode() -> u32 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m - 1;
    }
    let c = crate::config();
    let fam = crate::family::Family::Wm;
    let m = if vmm_nt_msgq_mode() == MODE_OFF || !c.routes_to_rust(b"hitcache", fam) {
        MODE_OFF
    } else if c.verifies(b"hitcache", fam) {
        MODE_VERIFY
    } else {
        MODE_ON
    };
    MODE.store(m + 1, Ordering::Relaxed);
    m
}

/// The server's stamp in this process's msgq header: 0 without the object or with the switch off.
fn stamp() -> u64 {
    let map = MAP.load(Ordering::Acquire);
    if map.is_null() {
        return 0;
    }
    // SAFETY: STAMP_OFF is inside the header line of the process's mapping, kept for its life;
    // aligned 8.
    unsafe { AtomicU64::from_ptr(map.add(STAMP_OFF) as *mut u64) }.load(Ordering::Acquire)
}

/// Before `get_window_children_from_point`: the cached list (its count, the windows in `out`), or -1
/// to ask the server. `*stamp_out` is what to pass to [`vmm_nt_msgq_hit_put`] after a successful
/// answer (0: nothing to keep). Verify mode always asks. `kept` non-zero: the thread keeps
/// requests the server has not seen (0050's `vmm_server_pending`), so ask it without a stamp.
///
/// # Safety
/// `out` has room for `max` handles; `stamp_out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_hit_get(
    parent: u32,
    x: i32,
    y: i32,
    dpi: u32,
    out: *mut u32,
    max: u32,
    stamp_out: *mut u64,
    kept: i32,
) -> i32 {
    // SAFETY: caller contract.
    unsafe { *stamp_out = 0 };
    let m = mode();
    if m == MODE_OFF || out.is_null() {
        return -1;
    }
    if kept != 0 {
        count(pseudo::HIT_KEPT);
        return -1;
    }
    let s = stamp();
    if s == 0 {
        return -1;
    }
    // SAFETY: caller contract.
    unsafe { *stamp_out = s };
    if m == MODE_VERIFY {
        return -1;
    }
    // SAFETY: caller contract: `max` handles of room.
    let out = unsafe { core::slice::from_raw_parts_mut(out, max as usize) };
    match TABLE.get(s, Key { parent, x, y, dpi }, out) {
        Some(n) => {
            count(pseudo::HIT_HIT);
            n as i32
        }
        None => {
            count(pseudo::HIT_MISS);
            -1
        }
    }
}

/// After a successful `get_window_children_from_point` whose whole list fit: keeps it under
/// `stamp` (from [`vmm_nt_msgq_hit_get`]); in verify mode, first compares it with the cached one.
///
/// # Safety
/// `list` holds `n` handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_hit_put(
    stamp: u64,
    parent: u32,
    x: i32,
    y: i32,
    dpi: u32,
    list: *const u32,
    n: u32,
) {
    if stamp == 0 || (list.is_null() && n != 0) {
        return;
    }
    let list: &[u32] = if n == 0 {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts(list, n as usize) }
    };
    let r = TABLE.put(
        stamp,
        Key { parent, x, y, dpi },
        list,
        mode() == MODE_VERIFY,
    );
    count(if r.stored {
        pseudo::HIT_STORE
    } else {
        pseudo::HIT_SKIP
    });
    match r.same {
        Some(true) => count(pseudo::HIT_VERIFY_OK),
        Some(false) => {
            count(pseudo::HIT_VERIFY_DIFF);
            crate::log::line(format_args!(
                "verify hitcache: parent {parent:#x} at ({x},{y}) dpi {dpi} stamp {stamp}: the server listed {} windows, first {:#x}; the cache held another list",
                list.len(),
                list.first().copied().unwrap_or(0),
            ));
        }
        None => {}
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
