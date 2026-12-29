// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The server's half of deferred closes (INST1 part 2, piece D; the client's half and the rules
//! are in dclose.rs, the slots in proto.rs `DQ_*`). A process that defers puts the handle values
//! it closed into its slot in the ring header; the server takes them out and closes them
//! - in front of every request of that process (its channel names the slot),
//! - in front of any request that names another process's handle table or reads a count of
//!   handles ([`looks_at_others`]): every slot, so no process can see a close that is late,
//! - when it goes idle, and never after the process is gone (its table is freed whole).
//!
//! Everything in a slot is the client's to write. The server takes each value in three steps:
//! it marks the value (`DQ_TAKEN`, a compare-and-swap, so a value is closed once and the client
//! can no longer take it back), closes it with `Reg::close_handle` in the table of the Windows
//! process the server itself knows under the slot owner's Unix pid (exactly a close request
//! from that process), and only then stores 0. The handle's shadow in the mirror goes inside
//! `close_handle`, so there is no moment at which the value has left the slot while the mirror
//! still answers for the handle: a thread of the owner that reads through the mirror sees the
//! value queued (dclose.rs `queued`) until the shadow is gone. A value that is not a handle
//! there closes nothing. The count word is only a hint ("something may be queued"); nothing
//! indexes with it.

use super::reg::Reg;
use crate::proto::*;
use std::sync::atomic::Ordering;

/// Requests that name a handle table other than the caller's or read handle counts: the source
/// and target of a duplicate, the parent of a new process, the counts that refuse an unload and
/// a restore that is not forced (a subkey with open handles: STATUS_CANNOT_DELETE), the counts of
/// the object queries. Every reader of `Key::handle_count` that a request reaches is one of these
/// (reg.rs `maybe_destroy` aside: a key that only lives longer is invisible to every request but
/// these); a new reader goes on this list.
pub fn looks_at_others(op: u32) -> bool {
    matches!(
        op,
        OP_DUP_HANDLE
            | OP_INHERIT
            | OP_UNLOAD_REGISTRY
            | OP_RESTORE_KEY
            | OP_GET_OBJECT_INFO
            | OP_GET_OBJECT_TYPE
    )
}

/// What the server does in front of every request (mod.rs `handle_message`; the tests call this
/// too): the sender's slot (`slot`, from [`slot_of`]), then the marks of the processes whose
/// tables the request changes, then every live slot when the request looks at other tables.
pub fn prelude(
    reg: &mut Reg,
    ring: Ring,
    slot: Option<usize>,
    pid: u32,
    op: u32,
    fixed: &[u8],
    extra: &[u8],
) {
    if let Some(s) = slot.filter(|&s| s < DQ_SLOTS) {
        reg.dq_seen |= 1 << s;
        apply(reg, ring, s, pid);
    }
    for other in changes_others(op, pid, fixed, extra) {
        touch(reg, ring, other);
    }
    if looks_at_others(op) {
        apply_all(reg, ring);
    }
    reg.dq_fresh = 0;
}

/// The server is about to sleep (mod.rs `dq_sweep`): the closes in every slot a request has named
/// are done now, off every request's path. Returns the slots whose owner is a process the server
/// does not know and does not watch yet (it claimed its slot, then exited or has not been seen):
/// the caller watches each owner's exit, or calls [`exit`] for it at once when it is gone. Without
/// that a process that dies between claiming its slot and its first request would hold the slot
/// for the server's life.
pub fn sweep(reg: &mut Reg, ring: Ring) -> u32 {
    let mut seen = reg.dq_seen;
    while seen != 0 {
        let s = seen.trailing_zeros() as usize;
        seen &= seen - 1;
        let owner = ring.dq32(s, DQ_OWNER).load(Ordering::Acquire);
        let pid = ring.dq32(s, DQ_WINPID).load(Ordering::Acquire);
        // (apply gives nothing for a dead slot)
        if owner != 0 && reg.procs.get(&pid).is_some_and(|p| p.unix_pid == owner) {
            apply(reg, ring, s, pid);
        }
    }
    // each slot is looked at once per owner: a known owner's exit is watched already (mod.rs
    // register), an unknown one's from now on
    let mut unknown = 0;
    for s in 0..DQ_SLOTS {
        let owner = ring.dq32(s, DQ_OWNER).load(Ordering::Acquire);
        if owner == 0 || reg.dq_watched[s] == owner {
            continue;
        }
        reg.dq_watched[s] = owner;
        if !reg.procs.values().any(|p| p.unix_pid == owner) {
            unknown |= 1 << s;
        }
    }
    unknown
}

/// Is there anything for [`sweep`] to do?
pub fn idle_work(reg: &Reg, ring: Ring) -> bool {
    reg.dq_seen != 0
        || (0..DQ_SLOTS).any(|s| {
            let owner = ring.dq32(s, DQ_OWNER).load(Ordering::Relaxed);
            owner != 0 && reg.dq_watched[s] != owner
        })
}

/// The process `unix_pid` is gone: its slots are free, and nothing the server kept about them
/// survives into the slots' next owners. Returns the slots freed.
pub fn exit(reg: &mut Reg, ring: Ring, unix_pid: u32) -> u32 {
    let freed = release(ring, unix_pid);
    reg.dq_seen &= !freed;
    reg.dq_dead &= !freed;
    for (s, w) in reg.dq_watched.iter_mut().enumerate() {
        if freed & 1 << s != 0 {
            *w = 0;
        }
    }
    freed
}

/// The slot a request's channel names (`C_DSLOT`, slot + 1): `Ok(None)` none. `Err`: the word is
/// not a slot, or the slot is not this process's; the request is refused whole (PART_ERR), since
/// closes the client believes done could not be applied.
pub fn slot_of(ring: Ring, word: u32, unix_pid: u32, winpid: u32) -> Result<Option<usize>, ()> {
    if word == 0 {
        return Ok(None);
    }
    let s = word as usize - 1;
    if s >= DQ_SLOTS
        || ring.dq32(s, DQ_OWNER).load(Ordering::Acquire) != unix_pid
        || ring.dq32(s, DQ_WINPID).load(Ordering::Acquire) != winpid
    {
        return Err(());
    }
    Ok(Some(s))
}

/// Takes every value out of slot `s` and closes it in `pid`'s table, from the first. Returns
/// how many closed and how many the table refused (not a handle, protected from close). A dead
/// slot ([`touch`]) gives nothing.
pub fn apply(reg: &mut Reg, ring: Ring, s: usize, pid: u32) -> (u32, u32) {
    if s >= DQ_SLOTS || reg.dq_dead & 1 << s != 0 {
        return (0, 0);
    }
    apply_slot(reg, ring, s, pid)
}

fn apply_slot(reg: &mut Reg, ring: Ring, s: usize, pid: u32) -> (u32, u32) {
    let count = ring.dq32(s, DQ_COUNT);
    if count.load(Ordering::SeqCst) == 0 {
        return (0, 0);
    }
    let (mut done, mut refused) = (0, 0);
    for i in 0..DQ_DEPTH {
        let w = ring.dq32(s, DQ_VALUES + 4 * i);
        let v = w.load(Ordering::SeqCst);
        // (a value that changed under the mark was taken back by its owner, dclose.rs `push`;
        // whatever is stored there next belongs to a close still in flight, and the next look
        // takes it)
        if v == 0
            || w.compare_exchange(v, v | DQ_TAKEN, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            continue;
        }
        if reg.close_handle(pid, v & !DQ_TAKEN) == 0 {
            done += 1;
        } else {
            refused += 1;
        }
        w.store(0, Ordering::SeqCst);
        count.fetch_sub(1, Ordering::SeqCst);
    }
    (done, refused)
}

/// [`apply`] for every slot whose owner the server knows as the process the slot names, and
/// for the slots this request's [`touch`] killed (taken once more, in front of the request
/// that changes their tables, and never again).
pub fn apply_all(reg: &mut Reg, ring: Ring) -> (u32, u32) {
    let fresh = core::mem::take(&mut reg.dq_fresh);
    let (mut done, mut refused) = (0, 0);
    for s in 0..DQ_SLOTS {
        let owner = ring.dq32(s, DQ_OWNER).load(Ordering::Acquire);
        if owner == 0 || reg.dq_dead & !fresh & 1 << s != 0 {
            continue;
        }
        let pid = ring.dq32(s, DQ_WINPID).load(Ordering::Acquire);
        if reg.procs.get(&pid).is_some_and(|p| p.unix_pid == owner) {
            let (d, r) = apply_slot(reg, ring, s, pid);
            done += d;
            refused += r;
        }
    }
    (done, refused)
}

/// The processes other than the caller `pid` whose handle table the request may change: of a
/// duplicate (options at 32 of Wine's request; extra: source pid, target pid), the target, and
/// the source when the duplicate closes it. 0 = none.
pub fn changes_others(op: u32, pid: u32, fixed: &[u8], extra: &[u8]) -> [u32; 2] {
    if op != OP_DUP_HANDLE {
        return [0; 2];
    }
    let other = |off| get32(extra, off).filter(|&p| p != pid).unwrap_or(0);
    let closes = get32(fixed, 32).unwrap_or(0) & super::reg::DUPLICATE_CLOSE_SOURCE != 0;
    [if closes { other(0) } else { 0 }, other(4)]
}

/// Another process is about to change `pid`'s handle table: the process stops deferring for
/// good. Its slot's mark says so, and the slot is dead in the server's own memory
/// (`Reg::dq_dead`): the server takes its values once more, in this request's [`apply_all`] (the
/// values stored before the mark, and any stored after it that the scan finds: both closes are
/// then done before the request, which is the order the process was told), and never again. A
/// close stored after the mark that the scan missed is taken back by its own thread, which sees
/// the mark when it re-reads it (dclose.rs `push`) and sends a request; no later take can race
/// that take-back and close a value whose handle this request closed or replaced.
pub fn touch(reg: &mut Reg, ring: Ring, pid: u32) {
    let Some(unix) = reg.procs.get(&pid).map(|p| p.unix_pid).filter(|&u| u != 0) else {
        return;
    };
    for s in 0..DQ_SLOTS {
        if ring.dq32(s, DQ_OWNER).load(Ordering::Acquire) == unix
            && ring.dq32(s, DQ_WINPID).load(Ordering::Acquire) == pid
            && reg.dq_dead & 1 << s == 0
        {
            ring.dq32(s, DQ_FOREIGN).fetch_add(1, Ordering::SeqCst);
            reg.dq_dead |= 1 << s;
            reg.dq_fresh |= 1 << s;
        }
    }
}

/// The process `unix_pid` is gone (its tables are freed): its slots are free and empty. Returns
/// them as a bit set.
pub fn release(ring: Ring, unix_pid: u32) -> u32 {
    let mut freed = 0;
    for s in 0..DQ_SLOTS {
        let owner = ring.dq32(s, DQ_OWNER);
        if unix_pid == 0 || owner.load(Ordering::Acquire) != unix_pid {
            continue;
        }
        for i in 0..DQ_DEPTH {
            ring.dq32(s, DQ_VALUES + 4 * i).store(0, Ordering::Relaxed);
        }
        ring.dq32(s, DQ_COUNT).store(0, Ordering::Relaxed);
        ring.dq32(s, DQ_FOREIGN).store(0, Ordering::Relaxed);
        ring.dq32(s, DQ_WINPID).store(0, Ordering::Relaxed);
        owner.store(0, Ordering::Release);
        freed |= 1 << s;
    }
    freed
}
