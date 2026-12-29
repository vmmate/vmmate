// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! INST1 part 2, piece D: deferred closes of key handles (docs/designs/inst1-install-path.md §8).
//! Off unless named: the `reg` piece of `VMMATE_INSTALL_FAST` (vmmate-nt file/inst.rs decides and calls
//! [`crate::client::dq_want`]) and the server's `HF_DCLOSE` bit. Off, nothing here runs.
//!
//! An MSI install closes one key handle per component with a request of its own, and the request
//! finds the server asleep. With D, NtClose of a key handle this process opened itself is answered
//! STATUS_SUCCESS here and its value goes into the process's *slot* in the ring header (proto.rs
//! `DQ_*`: 8 values). The server takes the values out and closes them
//! - before every request of this process, from any thread (the channel names the slot),
//! - before any request of any process that names another process's handle table or reads a
//!   handle count (a duplicate, a child's inheritance, an unload, the object queries),
//! - whenever it goes idle, and all of the table at process exit.
//!
//! So nobody, in this process or another, can observe that the close was late. What this
//! process answers itself is kept exact by three rules:
//! 1. **The slot is the only memory of a deferred close.** A second NtClose of a value still in
//!    the slot answers STATUS_INVALID_HANDLE here; once the server took the value out it is
//!    forgotten (the server may hand the value out again) and a close of it is a request. A
//!    value stays in the slot, marked `DQ_TAKEN`, while the server closes it, and leaves only
//!    after the handle's shadow has left the mirror.
//! 2. **The mirror asks first.** A local read or open on a value in the slot is a miss
//!    (ffi.rs `vmm_regfast_call`), so the request goes out and the server, having emptied the
//!    slot, answers STATUS_INVALID_HANDLE. With nothing queued the check is one relaxed load.
//! 3. **Only handles known to close with STATUS_SUCCESS are deferred**: recorded from this
//!    process's own OPEN_KEY / CREATE_KEY success reply (not inheritable), forgotten by
//!    set_handle_info, a duplicate (source or result), a notification, an adoption, any error
//!    reply naming it, and by the server's note that another process changed this table
//!    (`DQ_FOREIGN`). Anything else closes with a request, as today.
//!
//! No lock, no allocation, no system call on the close path (a contended state waits with a
//! bounded spin); usable from any thread and from a signal handler. The handle states are one
//! byte per handle index below [`TRACKED`]; a handle beyond it is never deferred.

use crate::proto::*;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

pub const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
const STATUS_OBJECT_NAME_EXISTS: u32 = 0x4000_0000;
const OBJ_INHERIT: u32 = 2;

/// Handle indices with a state (the server gives out the lowest free index, so a process with
/// more than this many key handles open at once defers only the low ones).
pub const TRACKED: usize = 4096;

/// not known to close with success: its close is a request
const NONE: u8 = 0;
/// this process's own open, unchanged: its close can wait
const ELIGIBLE: u8 = 1;
/// a thread is putting the value into the slot (a few instructions)
const CLOSING: u8 = 2;

/// `slot`: this process never defers (no free slot, or the slot was taken away).
const POISON: u32 = u32::MAX;

/// The counters of the census (vmmate-nt file/inst.rs).
pub mod ctr {
    /// closes answered here
    pub const DCLOSE: usize = 0;
    /// requests sent while values were queued (the server emptied the slot in front of them)
    pub const DFLUSH: usize = 1;
    /// closes sent as requests while D was on (not eligible, slot full, no slot)
    pub const DSYNC: usize = 2;
    /// second closes of a queued value, answered STATUS_INVALID_HANDLE here
    pub const DINVAL: usize = 3;
    /// slots refused: no free slot when this process claimed one, or a slot the server will
    /// never take from (then the process defers nothing)
    pub const DNOSLOT: usize = 4;
    pub const N: usize = 5;
}

/// What the client does with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// send it (the server empties the slot first)
    Send,
    /// answer it here with this status, nothing is sent
    Local(u32),
}

/// What a request names, as far as D cares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Req {
    pub op: u32,
    /// the key handles it names (0 = none)
    pub h: u32,
    pub h2: u32,
    /// an open or create whose handle, on success, is this process's own and not inheritable
    pub record: bool,
}

/// The request with operation `op`, Wine's request struct `fixed` and, for the two requests
/// that start with an object_attributes, its first two words (rootdir, attributes) when the
/// caller could read them.
pub fn describe(op: u32, fixed: &[u8], objattr: Option<(u32, u32)>) -> Req {
    let f = |off| get32(fixed, off).unwrap_or(0);
    let (h, h2, record) = match op {
        OP_OPEN_KEY => (f(12), 0, f(20) & OBJ_INHERIT == 0),
        OP_CREATE_KEY => match objattr {
            Some((root, attr)) => (root, 0, attr & OBJ_INHERIT == 0),
            None => (0, 0, false),
        },
        OP_LOAD_REGISTRY => (objattr.map_or(0, |o| o.0), 0, false),
        OP_DUP_HANDLE => (f(16), 0, false),
        OP_COMPARE_OBJECTS => (f(12), f(16), false),
        OP_INHERIT | OP_PING | OP_STATS => (0, 0, false),
        _ => (f(12), 0, false),
    };
    Req { op, h, h2, record }
}

/// One process's deferred closes (the process's own is [`crate::client::DQ`]; tests make theirs).
pub struct DClose {
    on: AtomicU32,
    /// 0 none yet, n + 1 = slot n, [`POISON`]
    slot: AtomicU32,
    pid: AtomicU32,
    winpid: AtomicU32,
    /// the slot's DQ_FOREIGN as last seen
    foreign: AtomicU32,
    /// 0 = nothing queued since the slot was last seen empty; else the number of the latest push
    dirty: AtomicU64,
    seq: AtomicU64,
    counts: [AtomicU64; ctr::N],
    states: [AtomicU8; TRACKED],
}

impl Default for DClose {
    fn default() -> Self {
        Self::new()
    }
}

/// Waits a little for a state another thread holds for a few instructions: false once the
/// bound (64 spins, then 256 yields) is used up, which takes a thread stopped in the middle of
/// its close (or this one being a signal handler above it).
fn pause(waits: &mut u32) -> bool {
    *waits += 1;
    if *waits > 320 {
        return false;
    }
    if *waits > 64 {
        // SAFETY: plain yield.
        unsafe { libc::sched_yield() };
    } else {
        core::hint::spin_loop();
    }
    true
}

impl DClose {
    pub const fn new() -> DClose {
        DClose {
            on: AtomicU32::new(0),
            slot: AtomicU32::new(0),
            pid: AtomicU32::new(0),
            winpid: AtomicU32::new(0),
            foreign: AtomicU32::new(0),
            dirty: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            counts: [const { AtomicU64::new(0) }; ctr::N],
            states: [const { AtomicU8::new(NONE) }; TRACKED],
        }
    }

    /// Turns D on for the process `pid` (Unix) / `winpid` if the server behind `r` takes
    /// deferred closes (`HF_DCLOSE`; an older server's word is zero): the one place that
    /// decides, given the switch. Returns whether it is on.
    pub fn enable(&self, r: &Ring, pid: u32, winpid: u32) -> bool {
        if pid == 0 || r.a32(H_FEATURES).load(Ordering::Relaxed) & HF_DCLOSE == 0 {
            return false;
        }
        self.pid.store(pid, Ordering::Relaxed);
        self.winpid.store(winpid, Ordering::Relaxed);
        // (the slot is claimed by the first request, in [`Self::before`]: a process that never
        // sends one never holds a slot the server would not see it give back)
        self.on.store(1, Ordering::Release);
        true
    }

    /// Is D on? One load: all a request pays while it is off.
    #[inline]
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Acquire) != 0
    }

    /// This process's slot word (0 = no slot).
    #[inline]
    pub fn slot_word(&self) -> u32 {
        match self.slot.load(Ordering::Acquire) {
            POISON => 0,
            s => s,
        }
    }

    /// The value a request publishes in its channel's `C_DSLOT`: [`Self::slot_word`], once the
    /// slot is still this process's (the server frees a slot when it sees its Unix pid exit; a
    /// new process with that pid that took it over would otherwise name a slot that is no longer
    /// its own, and every request would be refused). A lost slot ends deferral.
    pub fn publish_word(&self, r: &Ring) -> u32 {
        let Some(s) = self.slot_now() else { return 0 };
        if !self.owns(r, s) {
            self.slot.store(POISON, Ordering::Release);
            return 0;
        }
        s as u32 + 1
    }

    fn owns(&self, r: &Ring, s: usize) -> bool {
        r.dq32(s, DQ_OWNER).load(Ordering::SeqCst) == self.pid.load(Ordering::Relaxed)
            && r.dq32(s, DQ_WINPID).load(Ordering::SeqCst) == self.winpid.load(Ordering::Relaxed)
    }

    pub fn count(&self, which: usize) -> u64 {
        self.counts
            .get(which)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    fn bump(&self, which: usize) {
        if let Some(c) = self.counts.get(which) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn state(&self, h: u32) -> Option<&AtomicU8> {
        self.states.get(native_index(h)? as usize)
    }

    /// The slot this process has, if any (never claims one).
    fn slot_now(&self) -> Option<usize> {
        match self.slot.load(Ordering::Acquire) {
            0 | POISON => None,
            s => Some(s as usize - 1).filter(|&s| s < DQ_SLOTS),
        }
    }

    /// This process's slot, claimed on first use: one it already owns (another thread's claim,
    /// or this process's image before an exec), else a free one. None: no slot, never defer.
    fn slot(&self, r: &Ring) -> Option<usize> {
        if let s @ Some(_) = self.slot_now() {
            return s;
        }
        if self.slot.load(Ordering::Acquire) == POISON {
            return None;
        }
        let (me, win) = (
            self.pid.load(Ordering::Relaxed),
            self.winpid.load(Ordering::Relaxed),
        );
        let mut got = (0..DQ_SLOTS).find(|&s| {
            r.dq32(s, DQ_OWNER).load(Ordering::Acquire) == me
                && r.dq32(s, DQ_WINPID).load(Ordering::Acquire) == win
        });
        let mine = got.is_none();
        if mine {
            got = (0..DQ_SLOTS).find(|&s| {
                let owner = r.dq32(s, DQ_OWNER);
                owner.load(Ordering::Relaxed) == 0
                    && owner
                        .compare_exchange(0, me, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
            });
            if let Some(s) = got {
                r.dq32(s, DQ_WINPID).store(win, Ordering::Release);
            }
        }
        let word = got.map_or(POISON, |s| s as u32 + 1);
        match self
            .slot
            .compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                // counted once per process: only the thread that publishes the refusal counts it
                let Some(s) = got else {
                    self.bump(ctr::DNOSLOT);
                    return None;
                };
                // The server bumps a slot's mark at most once in its life (touch skips a dead
                // slot, release resets the mark), so a mark already up names a slot the server
                // will never take from: one this pid's image before an exec owned, or one touched
                // between the claim and here. Defer nothing.
                let mark = r.dq32(s, DQ_FOREIGN).load(Ordering::SeqCst);
                if mark != 0 {
                    self.slot.store(POISON, Ordering::SeqCst);
                    self.bump(ctr::DNOSLOT);
                    return None;
                }
                self.foreign.store(mark, Ordering::SeqCst);
                got
            }
            Err(cur) => {
                // another thread published first: give back a slot only this call claimed
                if let Some(s) = got.filter(|&s| mine && s as u32 + 1 != cur) {
                    r.dq32(s, DQ_WINPID).store(0, Ordering::Relaxed);
                    r.dq32(s, DQ_OWNER).store(0, Ordering::Release);
                }
                self.slot_now()
            }
        }
    }

    /// Is anything queued (or on its way into the slot)? One relaxed load when not.
    #[inline]
    pub fn pending(&self, r: &Ring) -> bool {
        let g = self.dirty.load(Ordering::Relaxed);
        g != 0 && self.pending_slow(r, g).is_some()
    }

    /// The slot when it holds something; seen empty, the dirty mark goes unless a push began
    /// after `g` was read (a push counts itself in DQ_COUNT before it marks).
    #[cold]
    fn pending_slow(&self, r: &Ring, g: u64) -> Option<usize> {
        let s = self.slot_now()?;
        if r.dq32(s, DQ_COUNT).load(Ordering::SeqCst) == 0 {
            let _ = self
                .dirty
                .compare_exchange(g, 0, Ordering::SeqCst, Ordering::Relaxed);
            return None;
        }
        Some(s)
    }

    /// Is a close of `h` waiting in the slot? The mirror and a second close ask this; one
    /// relaxed load when nothing is queued.
    #[inline]
    pub fn queued(&self, r: &Ring, h: u32) -> bool {
        let g = self.dirty.load(Ordering::Relaxed);
        if g == 0 || h == 0 {
            return false;
        }
        // (a value the server has marked `DQ_TAKEN` is still queued: its handle's shadow is in
        // the mirror until the server's close is through, and only then is the word cleared)
        match self.pending_slow(r, g) {
            Some(s) => (0..DQ_DEPTH)
                .any(|i| r.dq32(s, DQ_VALUES + 4 * i).load(Ordering::SeqCst) & !DQ_TAKEN == h),
            None => false,
        }
    }

    /// Every handle's close is a request again (what this process knew about its table is stale,
    /// or a request went out whose handles this module could not read).
    pub fn forget_all(&self) {
        for st in &self.states {
            if st.load(Ordering::Relaxed) == ELIGIBLE {
                let _ = st.compare_exchange(ELIGIBLE, NONE, Ordering::AcqRel, Ordering::Relaxed);
            }
        }
    }

    /// This process defers nothing from now on: what it knew about its handles is stale (another
    /// process changed its table, and the server takes nothing from the slot again) or the slot
    /// is no longer its own.
    fn give_up(&self) {
        self.slot.store(POISON, Ordering::SeqCst);
        self.forget_all();
    }

    /// Puts `h` into the slot; false: no slot, a full one, a slot that is no longer this
    /// process's, or another process changed this process's handles (then D ends for the
    /// process, [`Self::give_up`]): send the close.
    ///
    /// The mark is compared with the value read when the slot was claimed, which never moves:
    /// a mark another thread of this process saw first cannot make this push look current.
    fn push(&self, r: &Ring, h: u32) -> bool {
        let Some(s) = self.slot(r) else { return false };
        if !self.owns(r, s) {
            // the slot was freed under this process (its Unix pid's previous owner just exited)
            self.give_up();
            return false;
        }
        let foreign = r.dq32(s, DQ_FOREIGN);
        let seen = self.foreign.load(Ordering::SeqCst);
        if foreign.load(Ordering::SeqCst) != seen {
            self.give_up();
            return false;
        }
        let count = r.dq32(s, DQ_COUNT);
        count.fetch_add(1, Ordering::SeqCst);
        self.dirty.store(
            self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            Ordering::SeqCst,
        );
        for i in 0..DQ_DEPTH {
            let w = r.dq32(s, DQ_VALUES + 4 * i);
            if w.load(Ordering::Relaxed) != 0
                || w.compare_exchange(0, h, Ordering::SeqCst, Ordering::Relaxed)
                    .is_err()
            {
                continue;
            }
            // another process changed this table meanwhile, or the slot changed hands: take the
            // value back and ask. The take-back fails only when the request that made the mark
            // took the value in front of itself (server/dq.rs `touch`): then the close was done
            // before that request, as this process is told.
            if foreign.load(Ordering::SeqCst) != seen || !self.owns(r, s) {
                let back = w
                    .compare_exchange(h, 0, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok();
                if back {
                    count.fetch_sub(1, Ordering::SeqCst);
                }
                self.give_up();
                return !back;
            }
            return true;
        }
        count.fetch_sub(1, Ordering::SeqCst);
        false
    }

    /// NtClose of `h`. `local_ok`: the caller can take an answer made here.
    fn close(&self, r: &Ring, h: u32, local_ok: bool) -> Verdict {
        let Some(st) = self.state(h).filter(|_| local_ok) else {
            self.forget(h);
            self.bump(ctr::DSYNC);
            return Verdict::Send;
        };
        let mut waits = 0;
        loop {
            match st.compare_exchange(ELIGIBLE, CLOSING, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    let pushed = self.push(r, h);
                    // (a reply that recorded the value again meanwhile keeps its state)
                    let _ = st.compare_exchange(CLOSING, NONE, Ordering::AcqRel, Ordering::Relaxed);
                    return if pushed {
                        self.bump(ctr::DCLOSE);
                        Verdict::Local(0)
                    } else {
                        self.bump(ctr::DSYNC);
                        Verdict::Send
                    };
                }
                // another thread is closing the same handle right now: after it, this close
                // is the second one
                Err(CLOSING) => {
                    if !pause(&mut waits) {
                        self.bump(ctr::DINVAL);
                        return Verdict::Local(STATUS_INVALID_HANDLE);
                    }
                }
                Err(_) => {
                    return if self.queued(r, h) {
                        self.bump(ctr::DINVAL);
                        Verdict::Local(STATUS_INVALID_HANDLE)
                    } else {
                        self.bump(ctr::DSYNC);
                        Verdict::Send
                    };
                }
            }
        }
    }

    /// `h`'s close is a request from now on. Waits out a close of it in flight on another
    /// thread, so that the caller's request goes out behind that close.
    pub fn forget(&self, h: u32) {
        let Some(st) = self.state(h) else { return };
        let mut waits = 0;
        loop {
            match st.compare_exchange(ELIGIBLE, NONE, Ordering::AcqRel, Ordering::Acquire) {
                Err(CLOSING) if pause(&mut waits) => {}
                _ => return,
            }
        }
    }

    /// Before a request leaves (`local_ok`: the caller's reply buffer takes a whole reply). The
    /// first one claims the process's slot, so the slot exists before any reply is recorded:
    /// another process's change to this table is marked in it from the start. The server sees
    /// the process at that request and its exit afterwards; a process that dies between the
    /// claim and its request is found by the server's idle sweep (server/dq.rs `sweep`).
    pub fn before(&self, r: &Ring, q: &Req, local_ok: bool) -> Verdict {
        if self.slot.load(Ordering::Acquire) == 0 {
            self.slot(r);
        }
        match q.op {
            OP_CLOSE_HANDLE => {
                if let v @ Verdict::Local(_) = self.close(r, q.h, local_ok) {
                    return v;
                }
            }
            OP_SET_HANDLE_INFO | OP_DUP_HANDLE | OP_SET_REGISTRY_NOTIFICATION | OP_ADOPT => {
                self.forget(q.h)
            }
            _ => {}
        }
        if self.pending(r) {
            self.bump(ctr::DFLUSH);
        }
        Verdict::Send
    }

    /// After the reply: `status` and Wine's reply struct. `None`: no reply came.
    pub fn after(&self, q: &Req, reply: Option<(u32, &[u8])>) {
        let Some((status, fixed)) = reply else {
            self.forget(q.h);
            self.forget(q.h2);
            return;
        };
        if status == STATUS_VMM_NEED_TOKEN {
            return; // the same request follows with the token
        }
        // A reply that hands out a value proves that every earlier close of that value is done
        // at the server, so whatever the state says is about a handle that is gone: it is
        // replaced, never waited for (a thread stopped just before the last store of its close
        // must not make the new handle's close look like a second one).
        let made = get32(fixed, 8).unwrap_or(0);
        match q.op {
            OP_OPEN_KEY | OP_CREATE_KEY | OP_DUP_HANDLE if made != 0 => {
                let ok = status == 0 || status == STATUS_OBJECT_NAME_EXISTS;
                let own = ok && q.record && q.op != OP_DUP_HANDLE;
                if let Some(st) = self.state(made) {
                    st.store(if own { ELIGIBLE } else { NONE }, Ordering::Release);
                }
            }
            _ => {}
        }
        if status >= 0xc000_0000 {
            self.forget(q.h);
            self.forget(q.h2);
        }
    }
}

/// Does a value of `VMMATE_INSTALL_FAST` name the registry piece? `1` or a list (commas, white
/// space) with `reg`; not `0`, `off`, nothing, or a list without it. vmmate-nt's parser
/// (file/inst.rs `parse`) is tested to agree with it on every value.
pub fn names_reg(v: &[u8]) -> bool {
    let v = v.trim_ascii();
    if v == b"0" || v.eq_ignore_ascii_case(b"off") {
        return false;
    }
    v == b"1"
        || v.split(|&c| c == b',' || c.is_ascii_whitespace())
            .any(|n| n.eq_ignore_ascii_case(b"reg"))
}

/// Does a value of `VMMATE_INSTALL_FAST` name the server's burst spin (S, server/mod.rs
/// `burst_spin_on`)? Only a list that names `spin`: neither `1` nor `reg` turns it on, since
/// at an MSI install's cadence it spins more than the wake-ups it saves (msi-inkscape on the M2,
/// 14 Nov: vmmate-server CPU 2.01 -> 2.79 s with `reg`; server/inst1_tests.rs
/// `the_burst_spin_costs_more_than_it_saves_at_an_install_s_cadence`). vmmate-nt ignores the name.
pub fn names_spin(v: &[u8]) -> bool {
    v.split(|&c| c == b',' || c.is_ascii_whitespace())
        .any(|n| n.eq_ignore_ascii_case(b"spin"))
}

#[cfg(test)]
#[path = "dclose_tests.rs"]
mod tests;
