// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The per-thread area: the lock-free protocol between posters, the owner and the server
//! (docs/designs/inproc-msgqueue-afd.md §5a, §5d). Written against a shim for its atomics, so the
//! loom model (`loom_tests.rs`) runs this code and not a copy of it.
//!
//! Five 128-byte lines, then the nodes:
//!
//! | Line | Writers | Contents |
//! |---|---|---|
//! | 0 | posters, owner | `top`: posted nodes, `index:16 \| gen:16 \| closed:1` |
//! | 1 | posters, owner | `free`: free nodes, `index:16 \| gen:16 \| tag:32` |
//! | 2 | owner | `waiter`: `mask:32 \| gen:16 \| armed:1`, read by every poster |
//! | 3 | owner, server (detach) | `access_time`, `held` (`count:16 \| gen:16`, `Release`/`Acquire`) |
//! | 4 | server, owner (`carry`) | `owner_tid`, `srv_posted`, `srv_timers`, `carry`: `bits:16 \| gen:16` |
//!
//! **Post.** Pop a node from `free`, write it, push it on `top` with one CAS: a message is
//! entirely in or not in at all, so a poster stopped at any point stalls nobody (finding O7).
//! **Drain.** The owner takes the whole stack with one CAS and reverses it: FIFO per batch, and
//! every later post lands in the next batch.
//!
//! **Generation.** Both stack words carry the area's generation, so a poster that looked the area
//! up before it changed hands fails atomically at its CAS, with no window between a check and the
//! CAS (§5d A4). The owner uses CAS with its own generation too, never a blind swap (A9).
//!
//! **Wake.** The Dekker pairs are (`top`, `waiter`) for local posts and (`carry`, `waiter`) for
//! server-carried bits: publisher's atomic write, a full fence, a load of `waiter`; the owner's
//! CAS of `waiter`, a full fence, a load of `top` / `carry`. One of them sees the other. There is
//! no bit to keep in step for local posts: a node on `top` means "arrived since the last drain",
//! which is what a changed bit says (§5d A1). `waiter` carries the generation too, so a thread the
//! server already reaped can neither clear the next owner's waiter nor be taken for it (§5d A9).
//!
//! **Carry.** When the server's posted list (and WM_QUIT) empties, [`Area::srv_settle`] transfers
//! its `QS_POST` changed bits to `carry` if local posts remain, or stores [`CARRY_CLEAR`] if both
//! halves are empty, then the server clears its own queue bits as Wine does (Dekker on
//! `srv_posted` / `held`). The server's writes are wait-free (`fetch_or` / `store`); the owner
//! consumes `carry` with a generation-checked CAS so a reaped thread cannot eat the next owner's
//! bits.
//!
//! **Trust.** The process can write the whole object. The server takes nothing from it but hints
//! about that process's own windows ([`Area::server_pending`], [`Area::access_time`]) and, in
//! [`Area::freeze_audit`], index chains it bounds. Messages reach the server only as request data.

#[cfg(all(test, loom))]
pub(crate) use loom::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, fence};

#[cfg(not(all(test, loom)))]
pub(crate) use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, fence};

use core::sync::atomic::Ordering;

/// Nodes per area (the model checks a smaller queue: its state space grows with every node).
#[cfg(not(all(test, loom)))]
pub const NODES: usize = 246;
#[cfg(all(test, loom))]
pub const NODES: usize = 2;

/// "no node" in the index field of [`Area`]'s stack words.
pub const NIL: u16 = 0xffff;
/// Bytes of one area, one 16 KiB page.
pub const AREA_SIZE: usize = 16384;

/// QS_POSTMESSAGE | QS_ALLPOSTMESSAGE: what a local post makes true.
pub const QS_POST: u32 = 0x0008 | 0x0100;
/// `carry` bit: the server saw both posted halves empty, so the owner drops older kept post bits
/// before draining newer arrivals.
pub const CARRY_CLEAR: u16 = 0x8000;

const CLOSED: u64 = 1 << 32;
const ARMED: u64 = 1 << 48;

#[inline]
const fn held_word(r#gen: u16, count: u16) -> u32 {
    count as u32 | (r#gen as u32) << 16
}
#[inline]
const fn held_gen(w: u32) -> u16 {
    (w >> 16) as u16
}
#[inline]
const fn held_count(w: u32) -> u16 {
    w as u16
}

#[inline]
const fn carry_word(r#gen: u16, bits: u16) -> u32 {
    bits as u32 | (r#gen as u32) << 16
}
#[inline]
const fn carry_gen(w: u32) -> u16 {
    (w >> 16) as u16
}
#[inline]
const fn carry_bits(w: u32) -> u16 {
    w as u16
}

#[inline]
const fn wait_word(r#gen: u16, mask: u32) -> u64 {
    mask as u64 | (r#gen as u64) << 32 | ARMED
}
#[inline]
const fn wait_gen(w: u64) -> u16 {
    (w >> 32) as u16
}

#[inline]
const fn top_word(idx: u16, r#gen: u16, closed: bool) -> u64 {
    idx as u64 | (r#gen as u64) << 16 | if closed { CLOSED } else { 0 }
}
#[inline]
const fn free_word(idx: u16, r#gen: u16, tag: u32) -> u64 {
    idx as u64 | (r#gen as u64) << 16 | (tag as u64) << 32
}
#[inline]
const fn w_idx(w: u64) -> u16 {
    w as u16
}
#[inline]
const fn w_gen(w: u64) -> u16 {
    (w >> 16) as u16
}
#[inline]
const fn w_tag(w: u64) -> u32 {
    (w >> 32) as u32
}

/// One posted message. Same fields as a server posted message; `poster` is only for shadow verify.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub win: u32,
    pub msg: u32,
    pub wparam: u64,
    pub lparam: u64,
    pub time: u32,
    pub x: i32,
    pub y: i32,
    pub poster: u32,
}

/// A node's `state`, for the audit of [`Area::freeze_audit`]: 0, or the generation of the owner
/// that drained it (generations start at 1). A node on neither stack that this generation's owner
/// holds is accounted for; one without that mark is a poster's. A reaped owner's late mark names
/// its own generation, so it cannot make the next owner's audit falsely clean.
const ST_FREE: u16 = 0;

/// The fields of a node: written only by the thread that popped it, read only by the owner after
/// its acquire on `top`. loom checks that claim under the model.
#[cfg(not(all(test, loom)))]
#[repr(transparent)]
struct Body(core::cell::UnsafeCell<Msg>);
#[cfg(not(all(test, loom)))]
impl Body {
    /// # Safety
    /// The caller holds the node exclusively (popped it, or drained it as the owner).
    #[inline]
    unsafe fn write(&self, m: &Msg) {
        // SAFETY: caller contract.
        unsafe { *self.0.get() = *m };
    }
    /// # Safety
    /// As [`Body::write`].
    #[inline]
    unsafe fn read(&self) -> Msg {
        // SAFETY: caller contract.
        unsafe { *self.0.get() }
    }
}

#[cfg(all(test, loom))]
struct Body(loom::cell::UnsafeCell<Msg>);
#[cfg(all(test, loom))]
impl Body {
    unsafe fn write(&self, m: &Msg) {
        // SAFETY: caller contract, checked by loom.
        self.0.with_mut(|p| unsafe { *p = *m });
    }
    unsafe fn read(&self) -> Msg {
        // SAFETY: caller contract, checked by loom.
        self.0.with(|p| unsafe { *p })
    }
}

#[repr(C, align(64))]
struct Node {
    /// Stack link. Atomic because a popper reads it from a node another popper may already own
    /// (the free word's tag then fails its CAS, and the value is bounded before use).
    next: AtomicU16,
    state: AtomicU16,
    body: Body,
}

#[repr(C, align(128))]
struct Top {
    top: AtomicU64,
}
#[repr(C, align(128))]
struct Free {
    free: AtomicU64,
}
#[repr(C, align(128))]
struct Waiter {
    /// 0 when no owner is asleep; else [`wait_word`]: the generation of the sleeping owner and the
    /// QS mask of its wait (a post wakes only a wait that looks at posts). One word, so a late store
    /// from a reaped thread cannot pair its mask with the next owner's waiter. The word to wake
    /// is the owner's private state, not here (`mod.rs`).
    waiter: AtomicU64,
}
#[repr(C, align(128))]
struct Peek {
    /// `get_tick_count() * 10000` at the owner's last peek (rule 9, hung detection).
    access_time: AtomicU64,
    /// Messages in the owner's private deque (or in flight to the server during detach):
    /// `count:16 | gen:16` so a reaped owner cannot zero the next owner's count.
    held: AtomicU32,
}
#[repr(C, align(128))]
struct Server {
    owner_tid: AtomicU32,
    /// Messages on the server's list for this queue: not zero sends new posts there (rule 1).
    srv_posted: AtomicU32,
    /// Timers on the server's lists for this queue: not zero sends new timers there (§5d A8).
    srv_timers: AtomicU32,
    /// Union-clear handoff (`bits:16 | gen:16`): server sets `QS_POST` bits or [`CARRY_CLEAR`];
    /// owner consumes with a generation-checked CAS.
    carry: AtomicU32,
}

/// One thread's area in the process's shm object.
#[repr(C, align(128))]
pub struct Area {
    top: Top,
    free: Free,
    wait: Waiter,
    peek: Peek,
    srv: Server,
    nodes: [Node; NODES],
}

#[cfg(not(all(test, loom)))]
const _: () = {
    assert!(core::mem::size_of::<Node>() == 64);
    assert!(core::mem::size_of::<Area>() == AREA_SIZE);
    assert!(core::mem::align_of::<Area>() == 128);
    assert!(NODES < u8::MAX as usize);
};

/// Why a post did not land in the area. The caller sends it to the server, which is always right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The server's list has messages: they are older, so this post goes behind them.
    SrvPosted,
    /// No free node: 246 messages are waiting, or stopped posters hold nodes.
    Full,
    /// The area changed hands or was closed since the poster found it.
    Stale,
}

impl Area {
    /// A heap area for the model (loom's atomics cannot sit over a shm page).
    #[cfg(all(test, loom))]
    pub(crate) fn new_for_model() -> Area {
        Area {
            top: Top {
                top: AtomicU64::new(0),
            },
            free: Free {
                free: AtomicU64::new(0),
            },
            wait: Waiter {
                waiter: AtomicU64::new(0),
            },
            peek: Peek {
                access_time: AtomicU64::new(0),
                held: AtomicU32::new(0),
            },
            srv: Server {
                owner_tid: AtomicU32::new(0),
                srv_posted: AtomicU32::new(0),
                srv_timers: AtomicU32::new(0),
                carry: AtomicU32::new(0),
            },
            nodes: core::array::from_fn(|_| Node {
                next: AtomicU16::new(NIL),
                state: AtomicU16::new(ST_FREE),
                body: Body(loom::cell::UnsafeCell::new(Msg::default())),
            }),
        }
    }

    /// Server: makes the area ready for a new owner.
    pub fn init(&self, r#gen: u16, owner_tid: u32, srv_posted: u32, srv_timers: u32) {
        for (i, n) in self.nodes.iter().enumerate() {
            let next = if i + 1 < NODES { (i + 1) as u16 } else { NIL };
            n.next.store(next, Ordering::Relaxed);
            n.state.store(ST_FREE, Ordering::Relaxed);
        }
        self.wait.waiter.store(0, Ordering::Relaxed);
        self.peek.access_time.store(0, Ordering::Relaxed);
        self.peek.held.store(held_word(r#gen, 0), Ordering::Relaxed);
        self.srv.owner_tid.store(owner_tid, Ordering::Relaxed);
        self.srv.srv_posted.store(srv_posted, Ordering::Relaxed);
        self.srv.srv_timers.store(srv_timers, Ordering::Relaxed);
        self.srv
            .carry
            .store(carry_word(r#gen, 0), Ordering::Relaxed);
        self.free
            .free
            .store(free_word(0, r#gen, 0), Ordering::Release);
        self.top
            .top
            .store(top_word(NIL, r#gen, false), Ordering::Release);
    }

    /// Server: its count of the queue's posted messages. Published before the reply to whoever
    /// posted them, so a later post that depends on that post sees it (rule 1's causality).
    pub fn set_srv_posted(&self, n: u32) {
        self.srv.srv_posted.store(n, Ordering::Release);
    }

    /// Owner: the server's count of the queue's posted messages (its list, and WM_QUIT once the
    /// server's glue counts it): the posted list is empty only when this is 0 and the local one is.
    #[inline]
    pub fn srv_posted(&self) -> u32 {
        self.srv.srv_posted.load(Ordering::Acquire)
    }

    #[inline]
    fn held_nonzero(&self, r#gen: u16, ord: Ordering) -> bool {
        let w = self.peek.held.load(ord);
        held_gen(w) == r#gen && held_count(w) != 0
    }

    /// Server: whether the owner's half of the posted list holds messages: arrivals on `top`, or
    /// drained ones it still holds. A hint about the process's own queue, as [`Area::server_pending`].
    pub fn local_posts(&self, r#gen: u16) -> bool {
        self.undrained(r#gen) || self.held_nonzero(r#gen, Ordering::Acquire)
    }

    /// Server: its posted list (and WM_QUIT) just emptied (`srv_posted` was already stored as 0
    /// with `Release`). Pairs via `SeqCst` fences with [`Area::union_empty_owner`] on
    /// `(srv_posted, held)` and with [`Area::set_waiter`] on `(carry, waiter)`. Wait-free (no CAS
    /// loop in the wineserver). Returns `true` when carried bits must wake an armed owner whose
    /// wait mask intersects them.
    pub fn srv_settle(&self, r#gen: u16, changed: u32) -> bool {
        fence(Ordering::SeqCst);
        if self.local_posts(r#gen) {
            let bits = (changed & QS_POST) as u16;
            if bits == 0 {
                return false;
            }
            self.srv.carry.fetch_or(bits as u32, Ordering::AcqRel);
            fence(Ordering::SeqCst);
            let w = self.wait.waiter.load(Ordering::Acquire);
            w & ARMED != 0 && wait_gen(w) == r#gen && w as u32 & bits as u32 != 0
        } else {
            self.srv
                .carry
                .store(carry_word(r#gen, CARRY_CLEAR), Ordering::Release);
            false
        }
    }

    /// Server, in `vmm_msgq_detach` after adding surviving messages: consumes `carry` for `r#gen`
    /// (wait-free swap), folds its `QS_POST` bits into `changed` while the union is non-empty,
    /// clears `QS_POST` when the server's list (and WM_QUIT) is empty, and clears `held` for
    /// `r#gen` now that all messages live on the server.
    pub fn srv_detach_changed(
        &self,
        r#gen: u16,
        mut changed: u32,
        added: u32,
        list_empty: bool,
    ) -> u32 {
        let c = self.srv.carry.swap(carry_word(r#gen, 0), Ordering::AcqRel);
        if carry_gen(c) == r#gen && (added > 0 || !list_empty) {
            changed |= (carry_bits(c) & QS_POST as u16) as u32;
        }
        if list_empty {
            changed &= !QS_POST;
        }
        self.peek.held.store(held_word(r#gen, 0), Ordering::Release);
        changed
    }

    /// Owner: consumes any carried bits or [`CARRY_CLEAR`] for `r#gen`. Fast path is a plain
    /// `Acquire` load when no flags are set (no cache-line write on line 4). A reaped owner with
    /// an older generation leaves the next owner's word untouched.
    #[inline]
    pub fn take_carry(&self, r#gen: u16) -> u16 {
        let mut cur = self.srv.carry.load(Ordering::Acquire);
        loop {
            if carry_gen(cur) != r#gen || carry_bits(cur) == 0 {
                return 0;
            }
            match self.srv.carry.compare_exchange_weak(
                cur,
                carry_word(r#gen, 0),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return carry_bits(cur),
                Err(c) => cur = c,
            }
        }
    }

    /// Owner: after storing `held = 0` (`Release`), whether both halves of the posted list are
    /// empty. Pairs with [`Area::srv_settle`] via `SeqCst` fences so concurrent emptying cannot
    /// leave a stale changed bit.
    #[inline]
    pub fn union_empty_owner(&self, r#gen: u16) -> bool {
        fence(Ordering::SeqCst);
        !self.undrained(r#gen) && self.srv_posted() == 0
    }

    /// Server: its count of the queue's timers.
    pub fn set_srv_timers(&self, n: u32) {
        self.srv.srv_timers.store(n, Ordering::Release);
    }

    /// Owner: whether new timers must go to the server.
    #[inline]
    pub fn srv_timers(&self) -> u32 {
        self.srv.srv_timers.load(Ordering::Acquire)
    }

    /// Poster: publishes `m`. `Ok(true)`: posted, and this generation's owner is asleep looking at
    /// posts, so the caller must wake it. `own` skips the fence for a thread's post to itself, which
    /// cannot have a sleeping owner.
    pub fn post(&self, r#gen: u16, m: &Msg, own: bool) -> Result<bool, Refused> {
        if self.srv.srv_posted.load(Ordering::Acquire) != 0 {
            return Err(Refused::SrvPosted);
        }
        let idx = self.pop_free(r#gen)?;
        let Some(n) = self.nodes.get(idx as usize) else {
            return Err(Refused::Stale);
        };
        // SAFETY: the pop made this thread the node's only user.
        unsafe { n.body.write(m) };
        let mut t = self.top.top.load(Ordering::Relaxed);
        loop {
            if w_gen(t) != r#gen || t & CLOSED != 0 {
                self.free_node(r#gen, idx);
                return Err(Refused::Stale);
            }
            n.next.store(w_idx(t), Ordering::Relaxed);
            match self.top.top.compare_exchange_weak(
                t,
                top_word(idx, r#gen, false),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => t = cur,
            }
        }
        if own {
            return Ok(false);
        }
        fence(Ordering::SeqCst);
        let w = self.wait.waiter.load(Ordering::Acquire);
        Ok(w & ARMED != 0 && wait_gen(w) == r#gen && w as u32 & QS_POST != 0)
    }

    pub(crate) fn pop_free(&self, r#gen: u16) -> Result<u16, Refused> {
        let mut f = self.free.free.load(Ordering::Acquire);
        loop {
            if w_gen(f) != r#gen {
                return Err(Refused::Stale);
            }
            let idx = w_idx(f);
            if idx == NIL {
                return Err(Refused::Full);
            }
            let Some(n) = self.nodes.get(idx as usize) else {
                return Err(Refused::Stale);
            };
            // May be stale if another poster holds the node: the tag then fails the CAS.
            let next = n.next.load(Ordering::Relaxed);
            match self.free.free.compare_exchange_weak(
                f,
                free_word(next, r#gen, w_tag(f).wrapping_add(1)),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(idx),
                Err(cur) => f = cur,
            }
        }
    }

    /// Returns a node to `free`. After a generation change the node just stays out: the audit
    /// already counted it as held.
    pub fn free_node(&self, r#gen: u16, idx: u16) {
        let Some(n) = self.nodes.get(idx as usize) else {
            return;
        };
        // A load and a store, not a CAS: this is the retrieval path. A stale thread caught between
        // the two can only clear a mark, which errs to quarantine.
        if n.state.load(Ordering::Relaxed) == r#gen {
            n.state.store(ST_FREE, Ordering::Relaxed);
        }
        let mut f = self.free.free.load(Ordering::Relaxed);
        loop {
            if w_gen(f) != r#gen {
                return;
            }
            n.next.store(w_idx(f), Ordering::Relaxed);
            match self.free.free.compare_exchange_weak(
                f,
                free_word(idx, r#gen, w_tag(f).wrapping_add(1)),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(cur) => f = cur,
            }
        }
    }

    /// Owner: the newest node of the batch (its `next` links lead to older ones), [`NIL`] when
    /// there is none.
    fn take_all(&self, r#gen: u16) -> u16 {
        let mut t = self.top.top.load(Ordering::Acquire);
        loop {
            if w_idx(t) == NIL || w_gen(t) != r#gen {
                return NIL;
            }
            match self.top.top.compare_exchange_weak(
                t,
                top_word(NIL, r#gen, t & CLOSED != 0),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return w_idx(t),
                Err(cur) => t = cur,
            }
        }
    }

    /// Whether this generation's stack is closed, or is no longer this generation's.
    #[inline]
    pub fn closed(&self, r#gen: u16) -> bool {
        let t = self.top.top.load(Ordering::Acquire);
        t & CLOSED != 0 || w_gen(t) != r#gen
    }

    /// Owner: closes the stack: every later post is refused. The caller drains once more after
    /// this, and what it drains is all there will ever be.
    pub fn close(&self, r#gen: u16) {
        let mut t = self.top.top.load(Ordering::Relaxed);
        loop {
            if w_gen(t) != r#gen || t & CLOSED != 0 {
                return;
            }
            match self.top.top.compare_exchange_weak(
                t,
                t | CLOSED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(cur) => t = cur,
            }
        }
    }

    /// Whether nodes are waiting on `top`, that is, messages arrived since the last drain. Owner,
    /// after its fence in [`Area::set_waiter`]; the server, as a hung hint.
    #[inline]
    pub fn undrained(&self, r#gen: u16) -> bool {
        let t = self.top.top.load(Ordering::Acquire);
        w_idx(t) != NIL && w_gen(t) == r#gen
    }

    /// Owner: it is about to sleep with this mask. Call [`Area::undrained`] after this and before
    /// sleeping. Generations only grow, so an older word is a reaped thread's and gives way, and a
    /// reaped thread that comes here late leaves the next owner's word alone.
    pub fn set_waiter(&self, r#gen: u16, mask: u32) {
        let new = wait_word(r#gen, mask);
        let mut cur = self.wait.waiter.load(Ordering::Relaxed);
        while cur == 0 || wait_gen(cur) <= r#gen {
            match self.wait.waiter.compare_exchange_weak(
                cur,
                new,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(c) => cur = c,
            }
        }
        fence(Ordering::SeqCst);
    }

    /// Owner: awake. Clears only its own generation's word.
    pub fn clear_waiter(&self, r#gen: u16) {
        let cur = self.wait.waiter.load(Ordering::Relaxed);
        if cur != 0 && wait_gen(cur) == r#gen {
            let _ = self
                .wait
                .waiter
                .compare_exchange(cur, 0, Ordering::Release, Ordering::Relaxed);
        }
    }

    /// Another thread changed the owner's timers: whether this generation's owner is asleep.
    /// A timer's expiry can only move earlier here, and the owner re-reads the deadline when woken.
    pub fn waiter_for_timer(&self, r#gen: u16) -> bool {
        fence(Ordering::SeqCst);
        let w = self.wait.waiter.load(Ordering::Acquire);
        w & ARMED != 0 && wait_gen(w) == r#gen
    }

    /// Owner: stamps its peek (rule 9). One store on a line posters do not read.
    #[inline]
    pub fn note_access(&self, time: u64) {
        self.peek.access_time.store(time, Ordering::Relaxed);
    }

    /// Server: the owner's last peek. A hint about the process's own windows: a process that lies
    /// here only makes its own windows look responsive.
    pub fn access_time(&self) -> u64 {
        self.peek.access_time.load(Ordering::Relaxed)
    }

    /// Server: whether the local queue would signal a wait with the queue's masks, as
    /// `get_queue_status` says for the server's half (a hint, as above). A message the owner has
    /// drained counts only for the wake mask: its changed bit went with an earlier look, so a
    /// thread asleep in `GetMessage` for another window is not hung. A changed bit the owner keeps
    /// because its filter did not cover it is private, and reads as not signaled here.
    pub fn server_pending(&self, r#gen: u16, wake_mask: u32, changed_mask: u32) -> bool {
        ((wake_mask | changed_mask) & QS_POST != 0 && self.undrained(r#gen))
            || (wake_mask & QS_POST != 0 && self.held_nonzero(r#gen, Ordering::Relaxed))
    }

    /// Server, at queue destruction: moves both words to `new_gen`, so nothing can pop or push
    /// any more, then answers whether every node is accounted for: on a stack, or held by the
    /// owner. `false` means a poster stopped between pop and push still has a node and could
    /// write into it at any time, so this area must never get another owner (§5d A5). Client-written
    /// chains are bounded: nonsense also answers `false`.
    pub fn freeze_audit(&self, old_gen: u16, new_gen: u16) -> bool {
        let t = self
            .top
            .top
            .swap(top_word(NIL, new_gen, true), Ordering::AcqRel);
        let f = self
            .free
            .free
            .swap(free_word(NIL, new_gen, 0), Ordering::AcqRel);
        self.srv
            .carry
            .store(carry_word(new_gen, 0), Ordering::Release);
        self.peek
            .held
            .store(held_word(new_gen, 0), Ordering::Release);
        if w_gen(t) != old_gen || w_gen(f) != old_gen {
            return false;
        }
        let mut seen = [0u64; NODES.div_ceil(64)];
        let mut count = 0usize;
        for head in [w_idx(t), w_idx(f)] {
            let mut i = head;
            while i != NIL {
                let Some(n) = self.nodes.get(i as usize) else {
                    return false;
                };
                let (w, b) = (i as usize / 64, 1u64 << (i as usize % 64));
                if seen[w] & b != 0 {
                    return false;
                }
                seen[w] |= b;
                count += 1;
                i = n.next.load(Ordering::Relaxed);
            }
        }
        for (i, n) in self.nodes.iter().enumerate() {
            if seen[i / 64] & (1 << (i % 64)) == 0 && n.state.load(Ordering::Relaxed) == old_gen {
                count += 1;
            }
        }
        count == NODES
    }

    /// Owner: publishes `count` for `r#gen`. Generations only grow, so a reaped owner stalled
    /// inside `drain`/`remove` leaves the next owner's `held` untouched.
    pub(crate) fn set_held(&self, r#gen: u16, count: u16) {
        let new = held_word(r#gen, count);
        let mut cur = self.peek.held.load(Ordering::Relaxed);
        while cur == 0 || held_gen(cur) <= r#gen {
            if cur == new {
                return;
            }
            match self.peek.held.compare_exchange_weak(
                cur,
                new,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(c) => cur = c,
            }
        }
    }

    pub(crate) fn mark_owner(&self, r#gen: u16, idx: u16) -> u16 {
        self.nodes.get(idx as usize).map_or(NIL, |n| {
            n.state.store(r#gen, Ordering::Relaxed);
            n.next.load(Ordering::Relaxed)
        })
    }

    fn read_node(&self, idx: u16) -> Msg {
        // SAFETY: only the owner calls this, for a node it drained: no poster can have it.
        self.nodes
            .get(idx as usize)
            .map_or(Msg::default(), |n| unsafe { n.body.read() })
    }
}

/// The owner's private FIFO of drained nodes. The nodes stay allocated until retrieved, so nothing
/// grows and nothing allocates, and a message filtered out keeps its place.
pub struct Deque {
    q: [u8; NODES],
    len: u16,
    /// Sticky changed bits: set when a drain finds nodes, cleared by the filter's clear bits.
    pub changed: u32,
}

impl Deque {
    pub const fn new() -> Deque {
        Deque {
            q: [0; NODES],
            len: 0,
            changed: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Moves everything on `top` here, oldest first.
    pub fn drain(&mut self, a: &Area, r#gen: u16) {
        if !a.undrained(r#gen) {
            return;
        }
        // Keep `local_posts` (`undrained || held != 0`) continuously true across `take_all`:
        // `take_all`'s AcqRel CAS publishes `held = 1` before `top` reads as NIL, so `srv_settle`
        // cannot see both empty mid-drain and emit a stale `CARRY_CLEAR`.
        let pre = self.len == 0;
        if pre {
            a.set_held(r#gen, 1);
        }
        let head = a.take_all(r#gen);
        if head == NIL {
            if pre {
                a.set_held(r#gen, 0);
            }
            return;
        }
        self.changed |= QS_POST;
        let len = self.len();
        let room = NODES - len;
        // the chain is newest first: count it, then fill backwards from its end
        let mut batch = [0u8; NODES];
        let mut k = 0;
        let mut i = head;
        while i != NIL && k < room && (i as usize) < NODES {
            batch[k] = i as u8;
            k += 1;
            i = a.mark_owner(r#gen, i);
        }
        for j in 0..k {
            self.q[len + j] = batch[k - 1 - j];
        }
        self.len = (len + k) as u16;
        a.set_held(r#gen, self.len);
    }

    /// The message at `pos`, oldest first.
    #[inline]
    pub fn at(&self, a: &Area, pos: usize) -> Option<Msg> {
        if pos >= self.len() {
            return None;
        }
        Some(a.read_node(self.q[pos] as u16))
    }

    /// Consumes `carry` from the server: applies [`CARRY_CLEAR`] only while `self` is empty
    /// (`drain` publishes `held = 1` before `take_all` empties `top`, so any message already in
    /// the deque when `CARRY_CLEAR` is read arrived after the server saw both halves empty), and
    /// returns any carried post bits to apply with [`Deque::finish_carry`] once gone windows are
    /// dropped.
    #[inline]
    pub fn begin_carry(&mut self, a: &Area, r#gen: u16) -> u32 {
        let c = a.take_carry(r#gen);
        if c & CARRY_CLEAR != 0 && self.is_empty() {
            self.changed &= !QS_POST;
        }
        (c & QS_POST as u16) as u32
    }

    /// Applies post bits [`Deque::begin_carry`] took, only while the union of both halves is not
    /// empty.
    #[inline]
    pub fn finish_carry(&mut self, a: &Area, r#gen: u16, carried: u32) {
        if carried != 0 && (!self.is_empty() || a.undrained(r#gen) || a.srv_posted() != 0) {
            self.changed |= carried;
        }
    }

    /// Clears local post changed bits once both halves of the posted list are empty.
    #[inline]
    pub fn settle_empty(&mut self, a: &Area, r#gen: u16) {
        if self.is_empty() && self.changed & QS_POST != 0 && a.union_empty_owner(r#gen) {
            self.changed &= !QS_POST;
        }
    }

    /// Takes up to `out.len()` messages from the front for detach, freeing their nodes while
    /// keeping `held` non-zero (in-flight + remaining) so a racing `srv_settle` carries its post
    /// bits instead of clearing until [`Area::srv_detach_changed`] clears `held`.
    pub fn detach_into(&mut self, a: &Area, r#gen: u16, out: &mut [Msg]) -> usize {
        let take = self.len().min(out.len());
        if take == 0 {
            return 0;
        }
        for (dst, &slot) in out[..take].iter_mut().zip(&self.q[..take]) {
            let idx = slot as u16;
            *dst = a.read_node(idx);
            a.free_node(r#gen, idx);
        }
        let total = self.len();
        self.q.copy_within(take..total, 0);
        self.len = (total - take) as u16;
        a.set_held(r#gen, total as u16);
        take
    }

    /// Removes the message at `pos`, keeping the order of the rest.
    pub fn remove(&mut self, a: &Area, r#gen: u16, pos: usize) {
        let len = self.len();
        if pos >= len {
            return;
        }
        let idx = self.q[pos] as u16;
        self.q.copy_within(pos + 1..len, pos);
        self.len = (len - 1) as u16;
        a.set_held(r#gen, self.len);
        a.free_node(r#gen, idx);
    }
}

impl Default for Deque {
    fn default() -> Self {
        Self::new()
    }
}
