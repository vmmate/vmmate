// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Local key handles (docs/designs/registry.md, "Local opens"): a key opened from the mirror,
//! without a request, gets a handle that only this process knows. Its value is in the native
//! server's key-handle range (proto.rs), at indices from `LOCAL_BASE` up, which the server never
//! allocates itself. Reads on it are served from the mirror (until it is adopted); a close of a
//! handle the server never saw is a local operation. Anything else (a write, a notification, a
//! duplicate, a query the mirror cannot answer) first *adopts* the handle: the bridge asks the
//! server to make an entry for this key at exactly this handle value, and from then on the
//! handle is the server's like any other (closing it is a request again).
//!
//! The table is a fixed array in this process (no allocation; usable from any thread). A slot's
//! `state` word is the only synchronisation: a slot is claimed (CAS FREE -> BUSY), filled, then
//! published (Release store LOCAL); readers load `state` with Acquire before the other words.
//! Using a handle while another thread closes it is the program's race, as in Windows.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The first handle index of the local range (native handle `HANDLE_BASE + (index + 1) * 4`).
pub const LOCAL_BASE: u32 = 0x80_0000;
/// Local handles a process can hold at the same time (beyond: opens go to the server).
pub const LOCAL_MAX: u32 = 16384;

pub const FREE: u32 = 0;
/// being filled, or being adopted (other users wait for the next state)
pub const BUSY: u32 = 1;
/// known to this process only
pub const LOCAL: u32 = 2;
/// the server has the same handle (everything about it goes to the server)
pub const ADOPTED: u32 = 3;
/// (4 was DEAD, a key gone at adoption: the server adopts a deleted key's handle itself, as a
/// detached deleted key, so that state never happened)
/// the server's handle whose access this table may no longer know (a duplicate that replaced
/// it in place): every request goes to the server, which also decides about the close
pub const SERVER: u32 = 5;

struct Slot {
    state: AtomicU32,
    access: AtomicU32,
    serial: AtomicU64,
    keyid: AtomicU32,
    attr: AtomicU32,
}

#[allow(
    clippy::declare_interior_mutable_const,
    reason = "the initialiser of the static array below, copied per element"
)]
const SLOT0: Slot = Slot {
    state: AtomicU32::new(FREE),
    access: AtomicU32::new(0),
    serial: AtomicU64::new(0),
    keyid: AtomicU32::new(0),
    attr: AtomicU32::new(0),
};

static SLOTS: [Slot; LOCAL_MAX as usize] = [SLOT0; LOCAL_MAX as usize];
/// where the next allocation starts looking
static HINT: AtomicU32 = AtomicU32::new(0);
/// the first index this process may use (inherited local handles are below it), + 1; 0 = not
/// read yet
static FLOOR: AtomicU32 = AtomicU32::new(0);

/// What a local handle refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub state: u32,
    pub serial: u64,
    pub keyid: u32,
    pub access: u32,
    pub attr: u32,
}

/// The local index of a handle value, if it is in the local range.
#[inline]
pub fn index_of(handle: u32) -> Option<u32> {
    let i = crate::proto::native_index(handle)?;
    let l = i.checked_sub(LOCAL_BASE)?;
    (l < LOCAL_MAX).then_some(l)
}

#[inline]
pub fn handle_of(local: u32) -> u32 {
    crate::proto::native_handle(LOCAL_BASE + local)
}

/// The floor, once per process (`read` gives the process directory's value).
pub fn set_floor_once(read: impl FnOnce() -> u32) -> u32 {
    let f = FLOOR.load(Ordering::Acquire);
    if f != 0 {
        return f - 1;
    }
    let v = read().min(LOCAL_MAX);
    let _ = FLOOR.compare_exchange(0, v + 1, Ordering::AcqRel, Ordering::Acquire);
    FLOOR.load(Ordering::Acquire) - 1
}

/// A new local handle for (serial, keyid, access); `None` when the table is full.
pub fn alloc(floor: u32, serial: u64, keyid: u32, access: u32, attr: u32) -> Option<u32> {
    let start = HINT.load(Ordering::Relaxed).max(floor);
    let span = LOCAL_MAX.checked_sub(floor)?;
    for n in 0..span {
        let i = floor + (start - floor + n) % span;
        let s = &SLOTS[i as usize];
        if s.state.load(Ordering::Relaxed) != FREE
            || s.state
                .compare_exchange(FREE, BUSY, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            continue;
        }
        s.serial.store(serial, Ordering::Relaxed);
        s.keyid.store(keyid, Ordering::Relaxed);
        s.access.store(access, Ordering::Relaxed);
        s.attr.store(attr, Ordering::Relaxed);
        s.state.store(LOCAL, Ordering::Release);
        HINT.store(i + 1, Ordering::Relaxed);
        return Some(handle_of(i));
    }
    None
}

/// The slot behind a handle; waits out BUSY (a fill or an adoption in progress).
pub fn get(handle: u32) -> Option<Info> {
    let s = &SLOTS[index_of(handle)? as usize];
    let mut spins = 0u32;
    loop {
        let st = s.state.load(Ordering::Acquire);
        if st == FREE {
            return None;
        }
        if st != BUSY {
            return Some(Info {
                state: st,
                serial: s.serial.load(Ordering::Relaxed),
                keyid: s.keyid.load(Ordering::Relaxed),
                access: s.access.load(Ordering::Relaxed),
                attr: s.attr.load(Ordering::Relaxed),
            });
        }
        spins += 1;
        if spins > 64 {
            // SAFETY: plain yield.
            unsafe { libc::sched_yield() };
        } else {
            core::hint::spin_loop();
        }
    }
}

/// The slot of a handle the caller holds busy (after [`adopt_begin`]), without waiting.
pub fn peek(handle: u32) -> Info {
    let s = &SLOTS[index_of(handle).unwrap_or(0) as usize];
    Info {
        state: s.state.load(Ordering::Acquire),
        serial: s.serial.load(Ordering::Relaxed),
        keyid: s.keyid.load(Ordering::Relaxed),
        access: s.access.load(Ordering::Relaxed),
        attr: s.attr.load(Ordering::Relaxed),
    }
}

/// Close a handle the server never saw: true when it was one (now free).
pub fn close_local(handle: u32) -> bool {
    let Some(i) = index_of(handle) else {
        return false;
    };
    let s = &SLOTS[i as usize];
    if s.state
        .compare_exchange(LOCAL, FREE, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        HINT.fetch_min(i, Ordering::Relaxed);
        return true;
    }
    false
}

/// Start adopting: true when the caller must ask the server now (the slot is BUSY until
/// [`adopt_end`]); false when there is nothing to adopt (not local, or already the server's).
pub fn adopt_begin(handle: u32) -> bool {
    let Some(i) = index_of(handle) else {
        return false;
    };
    loop {
        let st = SLOTS[i as usize].state.load(Ordering::Acquire);
        match st {
            LOCAL => {
                if SLOTS[i as usize]
                    .state
                    .compare_exchange(LOCAL, BUSY, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return true;
                }
            }
            BUSY => {
                let _ = get(handle);
            }
            _ => return false,
        }
    }
}

/// The adoption's outcome: `ok` the server has the handle; else the handle stays local (and
/// the request that needed the adoption is answered with the adoption's failure, never sent:
/// the server may hold another entry at this handle value).
pub fn adopt_end(handle: u32, ok: bool) {
    if let Some(i) = index_of(handle) {
        let st = if ok { ADOPTED } else { LOCAL };
        SLOTS[i as usize].state.store(st, Ordering::Release);
    }
}

/// After a request that may have changed what the server's handle is (a duplicate with
/// DUPLICATE_CLOSE_SOURCE): requests and the close go to the server from now on.
pub fn to_server(handle: u32) {
    if let Some(i) = index_of(handle) {
        let s = &SLOTS[i as usize];
        let _ = s
            .state
            .compare_exchange(ADOPTED, SERVER, Ordering::AcqRel, Ordering::Relaxed);
    }
}

/// The server closed an adopted handle (or never had it), or a close of a handle that could
/// not be adopted: the slot is free again.
pub fn closed(handle: u32) {
    if let Some(i) = index_of(handle) {
        let s = &SLOTS[i as usize];
        for from in [ADOPTED, SERVER, LOCAL] {
            if s.state
                .compare_exchange(from, FREE, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                HINT.fetch_min(i, Ordering::Relaxed);
                return;
            }
        }
    }
}
