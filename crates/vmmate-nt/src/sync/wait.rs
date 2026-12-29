// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Waiting and handing objects to waiters (docs/designs/k3-sync.md §4).
//!
//! Each thread that waits has a wait block (static pool, found through a pthread key): one list
//! node per object it waits on, its result, and how it sleeps. A wait links the thread's nodes
//! onto its local objects' FIFO lists and sleeps; whoever makes an object signaled walks that
//! list under the dispatcher lock and *hands* the object to the first waiters it satisfies
//! (consuming it for them: an auto-reset event resets, a semaphore count drops, a mutex gets its
//! owner), records each one's result, unlinks all of that waiter's nodes and wakes it after the
//! lock is released. So a woken thread never races for the object, wait-all is atomic, and
//! PulseEvent wakes exactly the threads waiting at that moment.
//!
//! A thread sleeps one of three ways:
//! - `WORD`: its block's private word with `os_sync_wait_on_address` (local objects only);
//! - `KQ`: its kqueue, for deadlines that must be precise (a timer object's due time, or a
//!   process that asked for <= 1 ms timer resolution);
//! - `TID`: msync's per-thread word in shared memory, when the wait also includes server objects
//!   or is alertable: Wine's msync pump stores 0 there and wakes it when a registered server
//!   object (or the thread's APC alert record) is signaled, and K3's granters do the same.
//!
//! Timers expire lazily: a timer's state is computed whenever it is looked at (`refresh_timer`),
//! and a thread waiting on one sleeps until its due time, then fires it under the lock (handing
//! it to the waiters in order). No timer thread and no wake-up at rest.

use super::host;
use super::os::{self, Kq, Woke};
use super::slab::Slab;
use super::status::*;
use super::*;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// `T::result` while waiting.
pub const PENDING: u32 = u32::MAX;
/// The object was promoted while this thread waited on it: run the wait again.
pub const REDISPATCH: u32 = u32::MAX - 1;

pub(crate) const WORD: u8 = 0;
/// K3's value on msync's per-thread word while it sleeps there (msync itself uses 2 while
/// registering and the pump stores 1 when registered and 0 to wake).
pub(crate) const TID_MARK: u32 = 3;
const KQ: u8 = 1;
pub(crate) const TID: u8 = 2;

#[derive(Clone, Copy)]
pub struct Node {
    next: u32,
    prev: u32,
    linked: bool,
}

/// A thread's wait block (guarded by the dispatcher lock, except `wake`/`kq`).
pub struct T {
    used: bool,
    pub tid: u32,
    pub(crate) result: u32,
    all: bool,
    n: u32,
    /// Local object index + 1 at the wait's position `j`, 0 for a server object.
    objs: [u32; MAXW],
    nodes: [Node; MAXW],
    mode: u8,
    tidword: usize,
    /// Owned mutexes (object index + 1).
    owned: u32,
    next_free: u32,
    /// User APCs queued by this process's threads (`apc.rs`).
    pub apc: super::apc::Q,
    /// The wait is a completion port removal (`iocp.rs`): granting the port hands this thread
    /// its first packet (`pkt`), and the thread waits first in line (NT wakes the last thread
    /// that began waiting on a port first).
    pub rm: bool,
    pub pkt: super::iocp::Pkt,
    /// A removal that waits on its port without the port's feed because another thread fetches
    /// from the feed (`iocp.rs`); that thread makes it run again when its fetch ends.
    pub nofeed: bool,
    /// The port this thread fetches for (object index + 1, `iocp::fetch_into`), ended at exit.
    pub fetching: u32,
    /// k9g stage A: packet slots this thread reserved for a fetch or a ring data packet (a chain
    /// through `Pkt::next`, index + 1), freed at exit (E4).
    pub resv: u32,
    /// k9i: the feed ring (its mapping's address, 0 = none) this thread holds against the
    /// server's claims (`cring::hold`, across a data packet's completion), released at exit.
    pub held: u64,
    /// k9l: the record this thread committed to deliver (`cring::commit`),
    /// until its commit ends; a thread that dies inside it gets its commit ended at exit.
    pub cmt: super::iocp::Commit,
    /// The port whose feed ring this thread sleeps for (object index + 1, `O::ringwaiter`),
    /// left at exit.
    pub ringport: u32,
    /// The port this thread last removed from (object index + 1): with a packet there, an
    /// alertable removal takes it before a queued APC (Wine's server does the same).
    pub assoc: u32,
    /// Keyed event wait or release (`keyed.rs`): the key and whether this thread releases.
    pub kkey: u64,
    pub krel: bool,
}

/// One 128-byte line or more per block: Apple cores from M1 on have 128-byte
/// lines, and the slab packs blocks, so a thread's `wake` word must not share a line with its
/// neighbour's `yield_*` words.
#[repr(align(128))]
pub struct Tb {
    /// `WORD` sleeps: 0 asleep, 1 woken.
    pub wake: AtomicU32,
    /// The thread's kqueue (`KQ` sleeps), -1 none.
    pub kq: AtomicI32,
    /// APCs in the block's ring (`apc.rs`; read without the lock by the owner's waits).
    pub apc_n: AtomicU32,
    /// Moves on when the block's thread exits (handles cached by `apc.rs` name a lifetime).
    pub life: AtomicU32,
    /// YIELD-PARK ([`yield_execution`]): when the thread's current run of yields began and its
    /// last yield ended (Mach ticks; the owning thread's only).
    yield_first: AtomicU64,
    yield_last: AtomicU64,
    /// The run (its `yield_first`) whose first park set the block's mode to `KQ`: later parks
    /// of that run skip the dispatcher lock.
    yield_kq: AtomicU64,
    /// Parks so far in the current run (block B: each one twice as long, up to the cap).
    yield_k: AtomicU32,
    /// The thread's CPU time (100 ns) at its last yield (`VMMATE_NT_YIELD_PARK_WORK=cpu` only).
    yield_cpu: AtomicU64,
    /// SPIN-PARK ([`yield_elided`]): until when (Mach ticks) the thread's yields skip the trap.
    yield_skip: AtomicU64,
    /// SPIN-PARK: 1 from a K3 wake ([`Wakes::push`], under the lock) until the thread runs again
    /// (its wait reads the result under the lock, or it yields or exits); each 0 -> 1 counts in
    /// [`READY`]. Set and cleared under the dispatcher lock while the block is linked, so the
    /// count never wraps.
    readied: AtomicU32,
    c: UnsafeCell<T>,
}

impl T {
    /// The block belongs to a live thread.
    pub fn is_used(&self) -> bool {
        self.used
    }
}
// SAFETY: `c` only under the dispatcher lock (or by its owning thread before it is published).
unsafe impl Sync for Tb {}

const TB_PER: usize = 256;
static TBS: Slab<Tb, TB_PER, 64> = Slab::new();

struct TbState {
    len: u32,
    free: u32,
}
struct TbCell(UnsafeCell<TbState>);
// SAFETY: under the dispatcher lock.
unsafe impl Sync for TbCell {}
static TB_STATE: TbCell = TbCell(UnsafeCell::new(TbState { len: 0, free: 0 }));
/// pthread key + 1.
static KEY: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn tb(i: u32) -> &'static Tb {
    TBS.get(i as usize).expect("k3: wait block")
}

impl Guard {
    #[inline]
    #[allow(
        clippy::mut_from_ref,
        reason = "returns a claimed thread block; `self` (Guard) proves the lock is held"
    )]
    pub fn t(&self, i: u32) -> &mut T {
        // SAFETY: under the lock (the guard), a claimed block.
        unsafe { &mut *tb(i).c.get() }
    }
}

#[inline]
fn node_id(tbi: u32, j: usize) -> u32 {
    tbi * MAXW as u32 + j as u32 + 1
}

#[inline]
pub(crate) fn split(id: u32) -> (u32, usize) {
    let x = id - 1;
    (x / MAXW as u32, (x % MAXW as u32) as usize)
}

fn key() -> libc::pthread_key_t {
    let k = KEY.load(Ordering::Acquire);
    if k != 0 {
        return (k - 1) as libc::pthread_key_t;
    }
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: plain libc call with an extern "C" destructor.
    if unsafe { libc::pthread_key_create(&mut key, Some(thread_exit)) } != 0 {
        panic!("k3: pthread key");
    }
    match KEY.compare_exchange(0, key as usize + 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => key,
        Err(other) => {
            // SAFETY: our unused key.
            unsafe { libc::pthread_key_delete(key) };
            (other - 1) as libc::pthread_key_t
        }
    }
}

/// The calling thread's wait block (claimed on first use).
pub fn current() -> u32 {
    let k = key();
    // SAFETY: valid key.
    let v = unsafe { libc::pthread_getspecific(k) } as usize;
    if v != 0 {
        return v as u32 - 1;
    }
    claim(k)
}

#[cold]
fn claim(k: libc::pthread_key_t) -> u32 {
    // SAFETY: host call (reads the TEB).
    let tid = host::get().map(|h| unsafe { (h.tid)() }).unwrap_or(0);
    let i = {
        let g = Guard::new();
        // SAFETY: under the lock.
        let st = unsafe { &mut *TB_STATE.0.get() };
        let i = if st.free != 0 {
            let i = st.free - 1;
            st.free = g.t(i).next_free;
            i
        } else {
            let i = st.len;
            if !TBS.ensure(i as usize) {
                panic!("k3: out of wait blocks");
            }
            st.len += 1;
            i
        };
        let t = g.t(i);
        *t = T {
            used: true,
            tid,
            result: 0,
            all: false,
            n: 0,
            objs: [0; MAXW],
            nodes: [Node {
                next: 0,
                prev: 0,
                linked: false,
            }; MAXW],
            mode: WORD,
            tidword: 0,
            owned: 0,
            next_free: 0,
            apc: super::apc::Q::new(),
            rm: false,
            nofeed: false,
            fetching: 0,
            resv: 0,
            held: 0,
            cmt: super::iocp::Commit::NONE,
            ringport: 0,
            pkt: super::iocp::Pkt::ZERO,
            assoc: 0,
            kkey: 0,
            krel: false,
        };
        tb(i).kq.store(-1, Ordering::Relaxed);
        ran(tb(i));
        i
    };
    // SAFETY: valid key; value i + 1 is never NULL, so the destructor runs at thread exit.
    unsafe { libc::pthread_setspecific(k, (i as usize + 1) as *const libc::c_void) };
    i
}

/// The calling thread's Windows thread id.
pub fn current_tid() -> u32 {
    let i = current();
    let g = Guard::new();
    g.t(i).tid
}

/// The calling thread is going away without `pthread_exit` (patch 0068: parked in its SIGQUIT
/// handler while the process exits): what its key's destructor would do, now, once. Runs in a
/// signal handler: the handler never runs inside the dispatcher lock (SIGQUIT is deferred there),
/// and this takes only that lock and makes plain system calls.
pub fn thread_gone() {
    let k = KEY.load(Ordering::Acquire);
    if k == 0 {
        return;
    }
    let k = (k - 1) as libc::pthread_key_t;
    // SAFETY: valid key; clearing the value keeps the destructor from running a second time.
    let v = unsafe { libc::pthread_getspecific(k) };
    if v.is_null() {
        return;
    }
    // SAFETY: as above.
    unsafe { libc::pthread_setspecific(k, core::ptr::null()) };
    thread_exit(v);
}

/// Thread exit (the pthread key's destructor): mutexes it owns become abandoned and go to their
/// next waiters; a wait it was killed in is unlinked; its block and kqueue are returned.
extern "C" fn thread_exit(p: *mut libc::c_void) {
    let i = p as usize;
    if i == 0 {
        return;
    }
    let i = (i - 1) as u32;
    let mut wakes = Wakes::new();
    let fetch_freed;
    {
        let g = Guard::new();
        // a wait interrupted by the thread's death (Wine's SIGQUIT): unlink and drop its refs
        // Re-borrowed after unlink_all, which takes its own &mut to block i (holding `t`
        // across it was two live &mut to one block: undefined behaviour, fixed 2026-10-26).
        if g.t(i).result == PENDING {
            unlink_all(&g, i);
            g.t(i).result = 0;
        }
        loop {
            let head = g.t(i).owned;
            if head == 0 {
                break;
            }
            let oi = head - 1;
            unlink_owned(&g, oi);
            let o = g.o(oi);
            o.a = 0;
            o.b = 0;
            o.abandoned = true;
            signal(&g, oi, &mut wakes);
        }
        super::apc::thread_exit(&g, i);
        // a fetch the thread died in (its packets out of the server are lost with it)
        fetch_freed = super::iocp::thread_exit(&g, i, &mut wakes);
        super::iocp::ring_thread_exit(&g, i, &mut wakes);
        // a thread that takes this block next begins its own run of yields
        let b = tb(i);
        b.yield_first.store(0, Ordering::Relaxed);
        b.yield_last.store(0, Ordering::Relaxed);
        b.yield_kq.store(0, Ordering::Relaxed);
        b.yield_k.store(0, Ordering::Relaxed);
        b.yield_cpu.store(0, Ordering::Relaxed);
        b.yield_skip.store(0, Ordering::Relaxed);
        ran(b);
        let t = g.t(i);
        t.used = false;
        // SAFETY: under the lock.
        let st = unsafe { &mut *TB_STATE.0.get() };
        t.next_free = st.free;
        st.free = i + 1;
    }
    wakes.run();
    super::iocp::fetch_ended();
    if fetch_freed != 0
        && let Some(hst) = host::get()
    {
        // SAFETY: K3's server handle (the port's last reference was the fetch's).
        unsafe { (hst.close)(fetch_freed) };
    }
    let kq = tb(i).kq.swap(-1, Ordering::AcqRel);
    if kq >= 0 {
        Kq(kq).close();
    }
}

/// Adds mutex `oi` to thread block `tbi`'s owned list.
pub fn own_by(g: &Guard, oi: u32, tbi: u32) {
    let head = g.t(tbi).owned;
    let o = g.o(oi);
    o.owner_tb = tbi + 1;
    o.own_prev = 0;
    o.own_next = head;
    if head != 0 {
        g.o(head - 1).own_prev = oi + 1;
    }
    g.t(tbi).owned = oi + 1;
}

/// Removes mutex `oi` from its owner's list.
pub fn unlink_owned(g: &Guard, oi: u32) {
    let o = *g.o(oi);
    if o.owner_tb == 0 {
        return;
    }
    if o.own_prev != 0 {
        g.o(o.own_prev - 1).own_next = o.own_next;
    } else {
        g.t(o.owner_tb - 1).owned = o.own_next;
    }
    if o.own_next != 0 {
        g.o(o.own_next - 1).own_prev = o.own_prev;
    }
    let o = g.o(oi);
    o.owner_tb = 0;
    o.own_next = 0;
    o.own_prev = 0;
}

pub(crate) fn link(g: &Guard, oi: u32, tbi: u32, j: usize) {
    let id = node_id(tbi, j);
    if g.t(tbi).rm && g.o(oi).kind == K_IOCP {
        // a port's removers: last in, first served
        let head = g.o(oi).head;
        {
            let n = &mut g.t(tbi).nodes[j];
            n.prev = 0;
            n.next = head;
            n.linked = true;
        }
        if head != 0 {
            let (ht, hj) = split(head);
            g.t(ht).nodes[hj].prev = id;
        } else {
            g.o(oi).tail = id;
        }
        g.o(oi).head = id;
        return;
    }
    let tail = g.o(oi).tail;
    {
        let n = &mut g.t(tbi).nodes[j];
        n.prev = tail;
        n.next = 0;
        n.linked = true;
    }
    if tail != 0 {
        let (tt, tj) = split(tail);
        g.t(tt).nodes[tj].next = id;
    } else {
        g.o(oi).head = id;
    }
    g.o(oi).tail = id;
}

fn unlink(g: &Guard, oi: u32, tbi: u32, j: usize) {
    let n = g.t(tbi).nodes[j];
    if !n.linked {
        return;
    }
    if n.prev != 0 {
        let (pt, pj) = split(n.prev);
        g.t(pt).nodes[pj].next = n.next;
    } else {
        g.o(oi).head = n.next;
    }
    if n.next != 0 {
        let (nt, nj) = split(n.next);
        g.t(nt).nodes[nj].prev = n.prev;
    } else {
        g.o(oi).tail = n.prev;
    }
    g.t(tbi).nodes[j] = Node {
        next: 0,
        prev: 0,
        linked: false,
    };
}

pub(crate) fn unlink_all(g: &Guard, tbi: u32) {
    let n = g.t(tbi).n as usize;
    for j in 0..n {
        let o = g.t(tbi).objs[j];
        if o != 0 {
            unlink(g, o - 1, tbi, j);
        }
    }
}

/// Brings a timer's state up to `now`: an armed timer whose due time passed is signaled, and a
/// periodic one is re-armed one period later (or a period from now if it fell behind).
pub fn refresh_timer(o: &mut O, now: u64) {
    if o.armed && now >= o.due {
        o.a = 1;
        if o.period != 0 {
            o.due = o.due.saturating_add(o.period);
            if o.due <= now {
                o.due = now.saturating_add(o.period);
            }
        } else {
            o.armed = false;
        }
    }
}

/// Whether object `oi` can satisfy a wait of thread `tid` now.
fn satisfiable(g: &Guard, oi: u32, tid: u32, now: &mut u64) -> bool {
    let o = g.o(oi);
    match o.kind {
        K_EVENT_MANUAL | K_EVENT_AUTO => o.a != 0,
        K_SEMAPHORE => o.a > 0,
        K_MUTEX => o.a == 0 || o.b as u32 == tid,
        K_TIMER_MANUAL | K_TIMER_AUTO => {
            if o.armed {
                if *now == 0 {
                    *now = os::now();
                }
                refresh_timer(o, *now);
            }
            o.a != 0
        }
        // a port is signaled while it holds packets, and for good once its last handle is gone;
        // not while its packets move to the server port (promotion keeps their order)
        K_IOCP => !o.promoting && (o.a > 0 || o.b != 0),
        _ => false,
    }
}

/// Acquires object `oi` for thread block `tbi` (it was satisfiable): true when it was an
/// abandoned mutex.
fn consume(g: &Guard, oi: u32, tbi: u32) -> bool {
    let tid = g.t(tbi).tid;
    let o = g.o(oi);
    match o.kind {
        K_EVENT_AUTO | K_TIMER_AUTO => o.a = 0,
        K_SEMAPHORE => o.a -= 1,
        // a remover takes the first packet (or learns the port is gone: abandoned); a plain
        // wait on the port takes nothing
        K_IOCP => {
            if !g.t(tbi).rm {
                return false;
            }
            if o.b != 0 && o.a == 0 {
                return true;
            }
            if let Some(p) = super::iocp::pop(g, oi) {
                g.t(tbi).pkt = p;
            }
            return false;
        }
        K_MUTEX => {
            let first = o.a == 0;
            o.a = o.a.saturating_add(1);
            o.b = tid as i32;
            let ab = core::mem::replace(&mut o.abandoned, false);
            if first {
                own_by(g, oi, tbi);
            }
            return ab;
        }
        _ => {}
    }
    false
}

/// Records `result` for waiter `tbi`, unlinks it everywhere and queues its wake-up.
pub(crate) fn grant(g: &Guard, tbi: u32, result: u32, wakes: &mut Wakes) {
    unlink_all(g, tbi);
    let t = g.t(tbi);
    t.result = result;
    wakes.push(tbi, t.mode, t.tidword, g);
}

fn all_satisfiable(g: &Guard, tbi: u32, now: &mut u64) -> bool {
    let n = g.t(tbi).n as usize;
    let tid = g.t(tbi).tid;
    (0..n).all(|j| {
        let o = g.t(tbi).objs[j];
        o != 0 && satisfiable(g, o - 1, tid, now)
    })
}

fn consume_all(g: &Guard, tbi: u32) -> bool {
    let n = g.t(tbi).n as usize;
    let mut ab = false;
    for j in 0..n {
        let o = g.t(tbi).objs[j];
        ab |= consume(g, o - 1, tbi);
    }
    ab
}

/// Object `oi` may have become signaled: hand it to its waiters in FIFO order.
pub fn signal(g: &Guard, oi: u32, wakes: &mut Wakes) {
    let mut now = 0u64;
    let mut id = g.o(oi).head;
    while id != 0 {
        let (tbi, j) = split(id);
        let next = g.t(tbi).nodes[j].next;
        if !g.t(tbi).all {
            let tid = g.t(tbi).tid;
            if !satisfiable(g, oi, tid, &mut now) {
                break;
            }
            let ab = consume(g, oi, tbi);
            grant(
                g,
                tbi,
                if ab {
                    STATUS_ABANDONED_WAIT_0 + j as u32
                } else {
                    j as u32
                },
                wakes,
            );
            // the waiter may have had more nodes on this list (the same object twice)
            id = g.o(oi).head;
            continue;
        }
        if all_satisfiable(g, tbi, &mut now) {
            let ab = consume_all(g, tbi);
            grant(
                g,
                tbi,
                if ab {
                    STATUS_ABANDONED_WAIT_0
                } else {
                    STATUS_SUCCESS
                },
                wakes,
            );
            id = g.o(oi).head;
            continue;
        }
        id = next;
    }
}

/// The first thread block on object `oi`'s list that `pred` accepts (keyed events, `keyed.rs`).
pub(crate) fn find_waiter(g: &Guard, oi: u32, pred: impl Fn(&T) -> bool) -> Option<u32> {
    let mut id = g.o(oi).head;
    while id != 0 {
        let (tbi, j) = split(id);
        if pred(g.t(tbi)) {
            return Some(tbi);
        }
        id = g.t(tbi).nodes[j].next;
    }
    None
}

/// Prepares thread block `me` to sleep on object `oi` alone (keyed events): linked at the
/// tail, result pending, the sleep mode set (TID: msync's word `tidword`, from
/// [`host::Host::tid_atomic`], else the block's word).
pub(crate) fn link_single(g: &Guard, oi: u32, me: u32, tidword: Option<&'static AtomicU32>) {
    let t = g.t(me);
    t.all = false;
    t.n = 1;
    t.objs[0] = oi + 1;
    t.result = PENDING;
    t.mode = if tidword.is_some() { TID } else { WORD };
    t.tidword = tidword.map_or(0, |w| w.as_ptr() as usize);
    if let Some(w) = tidword {
        w.store(TID_MARK, Ordering::Release);
    } else {
        tb(me).wake.store(0, Ordering::Release);
    }
    link(g, oi, me, 0);
}

/// A sleep on the thread's TID word (`TID_MARK`: asleep) until `deadline`: in slices
/// ([`os::wait_sliced`]) when SPIN-PARK is on and the process asked for a 1 ms (or finer) timer
/// resolution, as WORD-mode waits then take the precise kqueue timer; else one `os_sync` wait.
/// MISMATCH-OS M2: MsgWait, alertable and server-object waits after timeBeginPeriod(1).
fn tid_wait(w: &AtomicU32, deadline: Option<u64>) -> Woke {
    if deadline.is_some()
        && crate::config().precise_waits
        // SAFETY: host call (reads two atomics).
        && host::get().is_some_and(|h| unsafe { (h.timeres)() } <= 10_000)
    {
        return os::wait_sliced(w, TID_MARK, true, deadline);
    }
    os::wait(w, TID_MARK, true, deadline)
}

/// Sleeps until block `me` is granted, `deadline` passes or (`alert`) an APC is queued; the
/// result (`PENDING` when not granted: the caller unlinks under the lock).
pub(crate) fn sleep_single(
    me: u32,
    tidword: Option<&AtomicU32>,
    alert: Option<&AtomicU32>,
    deadline: Option<u64>,
) -> u32 {
    loop {
        if tidword.is_none() {
            // re-armed before the check: a grant after it stores 1 again
            tb(me).wake.store(0, Ordering::Release);
        }
        {
            let g = Guard::new();
            ran(tb(me));
            let r = g.t(me).result;
            if r != PENDING {
                return r;
            }
        }
        if alert.is_some_and(|a| a.load(Ordering::Acquire) != 0 || super::apc::pending_of(me)) {
            return PENDING;
        }
        let woke = if let Some(w) = tidword {
            let v = w.load(Ordering::Acquire);
            if v != TID_MARK {
                let _ = w.compare_exchange(v, TID_MARK, Ordering::AcqRel, Ordering::Acquire);
                if v == 0 {
                    continue;
                }
                Woke::Woken
            } else {
                tid_wait(w, deadline)
            }
        } else {
            os::wait(&tb(me).wake, 0, false, deadline)
        };
        if woke == Woke::Timeout {
            let g = Guard::new();
            ran(tb(me));
            return g.t(me).result;
        }
    }
}

/// Object `oi` was promoted: every thread waiting on it re-runs its wait against the server
/// object.
pub fn redispatch_all(g: &Guard, oi: u32, wakes: &mut Wakes) {
    while g.o(oi).head != 0 {
        let (tbi, _) = split(g.o(oi).head);
        grant(g, tbi, REDISPATCH, wakes);
    }
}

/// Wakes object `oi`'s waiters without granting anything (a timer was re-armed: they sleep
/// until the old due time and must pick up the new one).
pub fn nudge(g: &Guard, oi: u32, wakes: &mut Wakes) {
    let mut id = g.o(oi).head;
    while id != 0 {
        let (tbi, j) = split(id);
        let t = g.t(tbi);
        wakes.push(tbi, t.mode, t.tidword, g);
        id = t.nodes[j].next;
    }
}

/// Wake-ups collected under the lock, sent after it is released.
pub struct Wakes {
    n: usize,
    w: [(u32, u8, usize); 32],
}

impl Wakes {
    pub fn new() -> Wakes {
        Wakes {
            n: 0,
            w: [(0, 0, 0); 32],
        }
    }

    fn push(&mut self, tbi: u32, mode: u8, tidword: usize, _g: &Guard) {
        if self.n == self.w.len() {
            // more than 32 threads woken by one operation: wake the rest under the lock
            self.run();
        }
        readied(tb(tbi));
        self.w[self.n] = (tbi, mode, tidword);
        self.n += 1;
    }

    pub fn run(&mut self) {
        for &(tbi, mode, tidword) in &self.w[..self.n] {
            let b = tb(tbi);
            match mode {
                KQ => {
                    let kq = b.kq.load(Ordering::Acquire);
                    if kq >= 0 {
                        Kq::trigger(kq);
                    }
                }
                TID if tidword != 0 => {
                    // SAFETY: a block's non-zero tidword is always set from Host::tid_atomic
                    // (link_single, wait_any, alertable sleep).
                    let w = unsafe { host::word_at(tidword) };
                    w.store(0, Ordering::Release);
                    os::wake_all(w, true);
                }
                _ => {
                    b.wake.store(1, Ordering::Release);
                    os::wake_one(&b.wake, false);
                }
            }
        }
        self.n = 0;
    }
}

impl Default for Wakes {
    fn default() -> Self {
        Self::new()
    }
}

/// One element of a wait: a local object (index) or a server object (its msync record).
#[derive(Clone, Copy)]
enum El {
    Local(u32),
    Server { h: u64, idx: i32, r: usize },
}

/// What else ends a wait besides its objects, checked with the same fence pairs as a sleeping
/// waiter's word (K9e). The caller keeps it valid for the wait.
#[derive(Clone, Copy)]
pub enum Extra {
    None,
    /// A port's feed ring: its mapping, held by the caller's port reference.
    Port(usize),
    /// The calling thread's local message queue.
    Msgq(crate::msgq::WaitFor),
}

impl Extra {
    #[inline]
    fn is_some(&self) -> bool {
        !matches!(self, Extra::None)
    }

    #[inline]
    fn wanted(&self) -> bool {
        match self {
            Extra::None => false,
            // SAFETY: the caller's port reference keeps the ring mapped (`wait_until_ring`).
            Extra::Port(r) => unsafe { super::cring::wanted(*r) },
            Extra::Msgq(w) => w.wanted(),
        }
    }

    #[inline]
    fn set_waiter(&self, tid: u32, word: usize) {
        match self {
            Extra::None => {}
            // SAFETY: as in `wanted`.
            Extra::Port(r) => unsafe { super::cring::set_waiter(*r, tid) },
            Extra::Msgq(w) => w.set_waiter(word),
        }
    }

    #[inline]
    fn clear_waiter(&self) {
        match self {
            Extra::None => {}
            // SAFETY: as in `wanted`.
            Extra::Port(r) => unsafe { super::cring::clear_waiter(*r) },
            Extra::Msgq(w) => w.clear_waiter(),
        }
    }
}

/// The outcome of a wait K3 was asked to run.
#[allow(
    clippy::large_enum_variant,
    reason = "no allocator (no_std): returned by value, once per wait"
)]
pub enum Out {
    Done(u32),
    /// Run Wine's wait on these handles instead (no local object left in them).
    Fwd([u64; MAXW]),
}

struct Set {
    n: usize,
    el: [El; MAXW],
    has_server: bool,
    has_local: bool,
    /// The local references are gone (dropped under a lock the wait already held): the server
    /// handles they left to close.
    closed: Option<([u64; MAXW], usize)>,
}

impl Set {
    /// Drops the local references under `g`, a lock the wait holds anyway (S2: one take fewer);
    /// [`Set::release`] then drops only the server ones.
    fn unref_locals(&mut self, g: &Guard) {
        let mut close = [0u64; MAXW];
        let mut nc = 0;
        for e in &self.el[..self.n] {
            if let El::Local(oi) = *e {
                let s = g.unref(oi);
                if s != 0 {
                    close[nc] = s;
                    nc += 1;
                }
            }
        }
        self.closed = Some((close, nc));
    }

    /// Drops the references the classification took.
    fn release(&mut self, g: Option<Guard>) {
        if self.closed.is_none() {
            let g = g.unwrap_or_else(Guard::new);
            self.unref_locals(&g);
        } else {
            drop(g);
        }
        let Some((close, nc)) = self.closed else {
            return;
        };
        if let Some(h) = host::get() {
            for e in &self.el[..self.n] {
                if let El::Server { r, .. } = *e
                    && r != 0
                {
                    // SAFETY: a reference sync_ref gave us.
                    unsafe { (h.sync_unref)(r as *mut libc::c_void) };
                }
            }
            for &s in &close[..nc] {
                // SAFETY: a server handle we own.
                unsafe { (h.close)(s) };
            }
        }
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "as Out: no allocator (no_std), built once per wait"
)]
enum Classified {
    Set(Set),
    Out(Out),
}

/// Looks up and references the wait's objects. With `try_first` (no APC can come first), a wait
/// on local objects only is also tried under the same lock, and a satisfied one ends here (S2).
fn classify(handles: &[u64], all: bool, server_only_too: bool, try_first: bool) -> Classified {
    // a port removal needs IO_COMPLETION_MODIFY_STATE, any other wait SYNCHRONIZE
    let me = current();
    'again: loop {
        let mut s = Set {
            n: handles.len(),
            el: [El::Server { h: 0, idx: 0, r: 0 }; MAXW],
            has_server: false,
            has_local: false,
            closed: None,
        };
        let mut fwd = [0u64; MAXW];
        let g = Guard::new();
        let need = if g.t(me).rm {
            MODIFY_STATE
        } else {
            SYNCHRONIZE
        };
        for (j, &h) in handles.iter().enumerate() {
            fwd[j] = h;
            if !is_local(h) {
                s.el[j] = El::Server { h, idx: 0, r: 0 };
                s.has_server = true;
                continue;
            }
            let Some((_, oi, e)) = g.lookup(h) else {
                s.n = j;
                s.release(Some(g));
                return Classified::Out(Out::Done(STATUS_INVALID_HANDLE));
            };
            let o = *g.o(oi);
            if o.promoting {
                s.n = j;
                s.release(Some(g));
                // SAFETY: plain libc call.
                unsafe { libc::sched_yield() };
                continue 'again;
            }
            if o.shadow != 0 {
                fwd[j] = o.shadow;
                s.el[j] = El::Server {
                    h: o.shadow,
                    idx: 0,
                    r: 0,
                };
                s.has_server = true;
                continue;
            }
            if o.kind == K_KEYED {
                // a keyed event is no dispatcher object: Wine's server decides what waiting on
                // one means
                s.n = j;
                s.release(Some(g));
                return Classified::Out(promote_and_forward_after_release(handles));
            }
            if e.access & need == 0 {
                s.n = j;
                s.release(Some(g));
                return Classified::Out(Out::Done(STATUS_ACCESS_DENIED));
            }
            if all
                && s.el[..j]
                    .iter()
                    .any(|x| matches!(*x, El::Local(p) if p == oi))
            {
                s.n = j;
                s.release(Some(g));
                return Classified::Out(Out::Done(STATUS_INVALID_PARAMETER_MIX));
            }
            g.o(oi).refs += 1;
            if !crate::obj::local::still(h, e.hgen, oi) {
                // removed (and maybe reused) since the lookup: K3 removes only under this lock,
                // so this cannot happen today; kept as K2's protocol asks
                g.unref(oi);
                s.n = j;
                s.release(Some(g));
                continue 'again;
            }
            s.el[j] = El::Local(oi);
            s.has_local = true;
        }
        if try_first && s.has_local && !s.has_server {
            set_objs(&g, &s, all, me);
            if let Some(r) = try_locked(&g, &s, all, me) {
                STAT_WAITS.fetch_add(1, Ordering::Relaxed);
                vmmate_bstats::unix::add(vmmate_bstats::col::K3_WAITS, 1);
                s.release(Some(g));
                return Classified::Out(Out::Done(r));
            }
        }
        drop(g);
        // msgq/: a message wait has only the queue's server handle in the common case, and Wine's
        // own wait could not wake for the local queue
        if !s.has_local && !server_only_too {
            return Classified::Out(Out::Fwd(fwd));
        }
        return Classified::Set(s);
    }
}

/// Promotes every local object of the wait and forwards it to Wine.
fn promote_and_forward(handles: &[u64], mut s: Set) -> Out {
    s.release(None);
    let mut fwd = [0u64; MAXW];
    for (j, &h) in handles.iter().enumerate() {
        fwd[j] = if is_local(h) {
            match promote_why(h, "wait-all with server objects") {
                Ok(sh) => sh,
                Err(st) => return Out::Done(st),
            }
        } else {
            h
        };
    }
    Out::Fwd(fwd)
}

/// The wait-for-multiple-objects of K3. `handles` holds 1..=64 handles (already copied from the
/// caller), `timeout` the caller's value (`None` = infinite).
pub fn wait(handles: &[u64], all: bool, alertable: bool, timeout: Option<i64>) -> Out {
    wait_until(handles, all, alertable, os::deadline(timeout))
}

/// [`wait`] with the timeout already a deadline ([`os::deadline`]: Mach absolute time, `None` =
/// forever, `Some(0)` = poll), for a caller that waits more than once against one timeout.
pub fn wait_until(handles: &[u64], all: bool, alertable: bool, deadline: Option<u64>) -> Out {
    wait_until_ring(handles, all, alertable, deadline, Extra::None)
}

/// [`wait_until`] for a port removal that also waits for its feed's ring at `ring` (K9e,
/// `cring.rs`; 0 = none): the wait ends with [`super::cring::RING_READY`] when the ring has
/// packets, the feed's list has some, or the ring died. The thread sleeps on msync's word for
/// it, which the server wakes after publishing its tid in the ring (`cring::set_waiter`). The
/// caller holds a reference on the port (the ring's mapping lives while it does).
pub fn wait_until_ring(
    handles: &[u64],
    all: bool,
    alertable: bool,
    deadline: Option<u64>,
    ring: Extra,
) -> Out {
    let Some(hst) = host::get() else {
        return Out::Fwd(fwd_copy(handles));
    };
    loop {
        let mut s = match classify(handles, all, matches!(ring, Extra::Msgq(_)), !alertable) {
            Classified::Out(o) => return o,
            Classified::Set(s) => s,
        };
        STAT_WAITS.fetch_add(1, Ordering::Relaxed);
        vmmate_bstats::unix::add(vmmate_bstats::col::K3_WAITS, 1);
        if s.has_server {
            if all {
                // wait-all across local and server objects: Wine's server does it atomically
                return promote_and_forward(handles, s);
            }
            STAT_MIXED.fetch_add(1, Ordering::Relaxed);
            for j in 0..s.n {
                if let El::Server { h, .. } = s.el[j] {
                    let (mut idx, mut ty, mut r) = (0i32, 0u32, core::ptr::null_mut());
                    // SAFETY: host call with locals.
                    let st = unsafe { (hst.sync_ref)(h, SYNCHRONIZE, &mut idx, &mut ty, &mut r) };
                    if st != STATUS_SUCCESS {
                        s.release(None);
                        if st == STATUS_NOT_IMPLEMENTED {
                            // an object Wine waits on in its server: all of it goes there
                            return promote_and_forward_after_release(handles);
                        }
                        return Out::Done(st);
                    }
                    s.el[j] = El::Server {
                        h,
                        idx,
                        r: r as usize,
                    };
                }
            }
        }
        match run(&mut s, all, alertable, deadline, hst, ring) {
            Some(r) => {
                s.release(None);
                return Out::Done(r);
            }
            None => {
                // REDISPATCH: an object was promoted under us; classify again
                s.release(None);
                continue;
            }
        }
    }
}

fn fwd_copy(handles: &[u64]) -> [u64; MAXW] {
    let mut f = [0u64; MAXW];
    f[..handles.len()].copy_from_slice(handles);
    f
}

fn promote_and_forward_after_release(handles: &[u64]) -> Out {
    let mut fwd = [0u64; MAXW];
    for (j, &h) in handles.iter().enumerate() {
        fwd[j] = if is_local(h) {
            match promote_why(h, "wait with a server object Wine cannot cache") {
                Ok(sh) => sh,
                Err(st) => return Out::Done(st),
            }
        } else {
            h
        };
    }
    Out::Fwd(fwd)
}

/// The wait loop. `Some(status)` when done, `None` to re-run the whole wait (redispatch). It may
/// drop the local references itself, under a lock it holds anyway ([`Set::unref_locals`]).
fn run(
    s: &mut Set,
    all: bool,
    alertable: bool,
    deadline: Option<u64>,
    hst: &host::Host,
    ring: Extra,
) -> Option<u32> {
    let me = current();
    let n = s.n;
    let mut alert_idx = 0i32;
    let alert: Option<&AtomicU32> = if alertable {
        STAT_ALERTABLE.fetch_add(1, Ordering::Relaxed);
        hst.alert_atomic(&mut alert_idx)
    } else {
        None
    };
    if alertable && alert.is_none() {
        // no alert record (no msync): cannot tell APCs apart; Wine's path must do it
        return Some(VMM_FORWARD);
    }
    if alertable {
        // this process's threads queue APCs for us here and wake our msync word (apc.rs)
        super::apc::ready_current(me);
    }
    let mut server_idx = [0i32; MAXW];
    let mut ns = 0;
    for e in &s.el[..n] {
        if let El::Server { idx, .. } = *e {
            server_idx[ns] = idx;
            ns += 1;
        }
    }
    let mut first = true;
    loop {
        // 1. an APC queued for this thread. NT delivers a pending user APC before it looks at
        //    the objects of an alertable wait: a wait on a signaled object with an APC queued
        //    returns STATUS_USER_APC and leaves the object signaled (kernel32:file
        //    test_overlapped's GetOverlappedResultEx cases; msync, the off path, does the same)
        if let Some(a) = alert
            && (a.load(Ordering::Acquire) != 0 || super::apc::pending_of(me))
        {
            // SAFETY: host call.
            return Some(unsafe { (hst.run_apcs)() });
        }
        // 2. a wait with server objects tries them all first, in index order (wait-any: a mixed
        //    wait-all is forwarded); the local objects of any wait are tried in 4, under the lock
        //    that enqueues the wait (S2: one take for try and enqueue)
        if ns != 0
            && let Some(r) = try_server_any(s, me, hst)
        {
            return Some(r);
        }
        // 4. enqueue on the local objects and choose how to sleep
        let mode = if alert.is_some() || ns != 0 || ring.is_some() {
            TID
        } else {
            WORD
        };
        let tidword = if mode == TID {
            hst.tid_atomic().map_or(0, |w| w.as_ptr() as usize)
        } else {
            0
        };
        let (sleep_until, from_timer, mode, wtid) = {
            let g = Guard::new();
            set_objs(&g, s, all, me);
            // a local object signaled since the last try (its signal found nobody to hand it
            // to): take it now, under the same lock as the enqueue, or the wake-up is lost
            if let Some(r) = try_locked(&g, s, all, me) {
                s.unref_locals(&g);
                return Some(r);
            }
            // 2b. the port's feed ring (K9e): packets there or on the feed's list, or it died; or
            //     the thread's local message queue (msgq/). After the objects: the queue handle
            //     is the last of a message wait, so a signaled object before it still wins.
            //     Lock-free reads of shared atomics, no lock of their own.
            if ring.wanted() {
                s.unref_locals(&g);
                return Some(super::cring::RING_READY);
            }
            // 3. timeout
            let now = os::now();
            if let Some(d) = deadline
                && (d == 0 || now >= d)
            {
                s.unref_locals(&g);
                return Some(STATUS_TIMEOUT);
            }
            if mode == TID && tidword == 0 {
                s.unref_locals(&g);
                return Some(VMM_FORWARD);
            }
            if first {
                STAT_BLOCKED.fetch_add(1, Ordering::Relaxed);
                first = false;
            }
            // a local object promoted or being promoted since classify: run again
            let rm = g.t(me).rm;
            let mut feed_retry = false;
            for e in &s.el[..n] {
                if let El::Local(oi) = *e {
                    let o = g.o(oi);
                    if o.promoting || o.shadow != 0 {
                        return None;
                    }
                    // a port removal that does not wait on the port's feed, made since the remover
                    // looked (k3-sync.md 5.1): it runs again with the feed. Checked under the lock
                    // that links it, so `iocp::feed` either sees it linked (and grants it
                    // FEED_RETRY) or it sees the feed here.
                    // A removal waiting without it because another thread fetches is made to run
                    // again by that thread when the fetch ends (`iocp::fetch_into`).
                    // With a live feed ring (K9e) the ring wait is the feed wait, and a removal
                    // waiting without it because another thread is the ring's waiter runs again
                    // only once there is none (that thread's leaving grants it FEED_RETRY too).
                    if rm
                        && ns == 0
                        && !ring.is_some()
                        && o.kind == K_IOCP
                        && o.feed != 0
                        && o.fetcher == 0
                        && (!super::iocp::ring_live(o) || o.ringwaiter == 0)
                    {
                        feed_retry = true;
                        break;
                    }
                }
            }
            if feed_retry {
                s.unref_locals(&g);
                return Some(super::iocp::FEED_RETRY);
            }
            g.t(me).result = PENDING;
            let mut timer_due = u64::MAX;
            for (j, e) in s.el[..n].iter().enumerate() {
                if let El::Local(oi) = *e {
                    link(&g, oi, me, j);
                    let o = g.o(oi);
                    if is_timer(o.kind) && o.armed && o.a == 0 {
                        timer_due = timer_due.min(o.due);
                    }
                }
            }
            let until = deadline.unwrap_or(u64::MAX).min(timer_due);
            let from_timer = timer_due != u64::MAX && timer_due <= deadline.unwrap_or(u64::MAX);
            let precise = mode == WORD
                && until != u64::MAX
                // SAFETY: host call (reads two atomics).
                && (from_timer || unsafe { (hst.timeres)() } <= 10_000);
            let t = g.t(me);
            t.mode = if precise { KQ } else { mode };
            t.tidword = tidword;
            match t.mode {
                TID => {
                    // SAFETY: in TID mode `tidword` is non-zero (checked above): the address of the
                    // word Host::tid_atomic returned.
                    unsafe { host::word_at(tidword) }.store(TID_MARK, Ordering::Release)
                }
                WORD => tb(me).wake.store(0, Ordering::Release),
                _ => {}
            }
            let (mode, wtid) = (t.mode, t.tid);
            ((until != u64::MAX).then_some(until), from_timer, mode, wtid)
        };
        // K9e: the server wakes this thread's msync word once it sees the tid (full fences
        // on both sides); the TID loop below checks the ring before each sleep. msgq/: a poster
        // of this process does the same, with the word's address.
        ring.set_waiter(wtid, tidword);
        if mode == KQ
            && tb(me).kq.load(Ordering::Relaxed) < 0
            && let Some(k) = Kq::open()
        {
            tb(me).kq.store(k.0, Ordering::Release);
        }
        // 5. register the server objects (and, with an older wineserver, the alert record) with
        //    Wine's msync pump (it checks each record as it registers it, so a signal that came
        //    after our try is not lost). With patch 0067 the wineserver wakes this thread's word
        //    itself when it queues a user APC: no registration for the alert record.
        let reg_alert = if apc_wake() { 0 } else { alert_idx };
        let registered = mode == TID && (ns != 0 || reg_alert != 0);
        if registered {
            // SAFETY: host call.
            unsafe { (hst.register)(server_idx.as_ptr(), ns as u32, reg_alert, 1) };
        }
        // 6. sleep (wakes can be spurious: the result is checked under the lock next)
        let woke = match mode {
            KQ => {
                let kq = tb(me).kq.load(Ordering::Relaxed);
                if kq >= 0 {
                    Kq(kq).sleep(sleep_until)
                } else {
                    os::wait(&tb(me).wake, 0, false, sleep_until)
                }
            }
            TID => {
                // SAFETY: in TID mode `tidword` is the address of the word from Host::tid_atomic.
                let w = unsafe { host::word_at(tidword) };
                loop {
                    let granted = {
                        let g = Guard::new();
                        g.t(me).result != PENDING
                    };
                    if granted
                        || alert.is_some_and(|a| {
                            a.load(Ordering::Acquire) != 0 || super::apc::pending_of(me)
                        })
                        || ring.wanted()
                    {
                        break Woke::Woken;
                    }
                    // TID_MARK: asleep; 0: woken (pump, granter or the server's APC wake); any
                    // other value is msync's (the pump's "registered" 1, possibly stale): put the
                    // mark back only if it is still that value, then check again
                    let v = w.load(Ordering::Acquire);
                    if v == 0 {
                        break Woke::Woken;
                    }
                    if v != TID_MARK {
                        let _ =
                            w.compare_exchange(v, TID_MARK, Ordering::AcqRel, Ordering::Acquire);
                        continue;
                    }
                    if tid_wait(w, sleep_until) == Woke::Timeout {
                        break Woke::Timeout;
                    }
                }
            }
            _ => os::wait(&tb(me).wake, 0, false, sleep_until),
        };
        // k9f: awake: the server need not wake this thread for every packet until the removal
        // leaves the ring (set again before the next sleep, with its fence)
        ring.clear_waiter();
        if registered {
            // SAFETY: host call.
            unsafe { (hst.register)(server_idx.as_ptr(), ns as u32, reg_alert, 0) };
        }
        // 7. granted? else fire due timers and leave the lists
        let mut wakes = Wakes::new();
        let res = {
            let g = Guard::new();
            let mut r = g.t(me).result;
            if r == PENDING && woke == Woke::Timeout && from_timer {
                for e in &s.el[..n] {
                    if let El::Local(oi) = *e {
                        let o = g.o(oi);
                        if is_timer(o.kind) && o.armed && !o.promoting {
                            refresh_timer(o, os::now());
                            if o.a != 0 {
                                signal(&g, oi, &mut wakes);
                            }
                        }
                    }
                }
                r = g.t(me).result;
            }
            if r == PENDING {
                unlink_all(&g, me);
                g.t(me).result = 0;
            } else {
                s.unref_locals(&g);
            }
            ran(tb(me));
            r
        };
        wakes.run();
        match res {
            PENDING => continue,
            REDISPATCH => return None,
            r => return Some(r),
        }
    }
}

/// The local objects of the wait, under the caller's lock (objs/n/all already set in the block).
fn try_locked(g: &Guard, s: &Set, all: bool, me: u32) -> Option<u32> {
    let mut now = 0;
    if all {
        if all_satisfiable(g, me, &mut now) {
            let ab = consume_all(g, me);
            return Some(if ab {
                STATUS_ABANDONED_WAIT_0
            } else {
                STATUS_SUCCESS
            });
        }
        return None;
    }
    let tid = g.t(me).tid;
    for (j, e) in s.el[..s.n].iter().enumerate() {
        if let El::Local(oi) = *e
            && satisfiable(g, oi, tid, &mut now)
        {
            let ab = consume(g, oi, me);
            return Some(if ab {
                STATUS_ABANDONED_WAIT_0 + j as u32
            } else {
                j as u32
            });
        }
    }
    None
}

/// Records the wait's local objects in the thread's block (what `try_locked` and the links read).
fn set_objs(g: &Guard, s: &Set, all: bool, me: u32) {
    let t = g.t(me);
    t.all = all;
    t.n = s.n as u32;
    for (j, e) in s.el[..s.n].iter().enumerate() {
        t.objs[j] = match *e {
            El::Local(oi) => oi + 1,
            El::Server { .. } => 0,
        };
    }
}

/// One pass over a wait-any's objects, local and server, in index order without blocking.
fn try_server_any(s: &Set, me: u32, hst: &host::Host) -> Option<u32> {
    let n = s.n;
    let mut j = 0;
    while j < n {
        match s.el[j] {
            El::Local(_) => {
                let g = Guard::new();
                let tid = g.t(me).tid;
                let mut now = 0;
                while j < n {
                    let El::Local(oi) = s.el[j] else { break };
                    if satisfiable(&g, oi, tid, &mut now) {
                        let ab = consume(&g, oi, me);
                        return Some(if ab {
                            STATUS_ABANDONED_WAIT_0 + j as u32
                        } else {
                            j as u32
                        });
                    }
                    j += 1;
                }
            }
            El::Server { idx, .. } => {
                // SAFETY: host call on a record we hold a reference to.
                let r = unsafe { (hst.try_acquire)(idx) };
                if r == STATUS_SUCCESS {
                    return Some(j as u32);
                }
                if r == STATUS_ABANDONED_WAIT_0 {
                    return Some(STATUS_ABANDONED_WAIT_0 + j as u32);
                }
                j += 1;
            }
        }
    }
    None
}

/// YIELD-PARK: a run of yields spins (yields) this long before it parks (100 ns units: 50 us).
const YIELD_SPIN_100NS: u64 = 500;
/// A run's first park sleeps this long on the thread's precise timer (50 us); each later one twice
/// as long, up to `Config::yield_park_max` ([`park_len`]).
const YIELD_PARK_100NS: i64 = 500;
/// A pause this long between two yields ends the run (1 ms).
const YIELD_GAP_100NS: u64 = 10_000;

/// The `k`-th park of a run (from 0), in 100 ns units: 50 us doubling, at most `max`.
fn park_len(k: u32, max: u32) -> i64 {
    (YIELD_PARK_100NS << k.min(16)).min(max.max(YIELD_PARK_100NS as u32) as i64)
}

/// The lengths (Mach ticks) that shape a run of yields.
struct YieldTicks {
    /// The run's first yields spin this long.
    spin: u64,
    /// A pause over this between two yields ends the run.
    gap: u64,
    /// Work over this between two parked yields (the thread did more than poll, so its last wait
    /// probably ended) restarts the doubling; `u64::MAX`: never.
    work: u64,
}

/// One yield of a run (Mach ticks): the run's start and park count after it, and the park this
/// yield sleeps (its index in the run, for [`park_len`]; `None`: it spins). `worked`: the
/// thread's work since its last yield (wall time since it returned, or its CPU time).
fn yield_step(
    first: u64,
    last: u64,
    k: u32,
    now: u64,
    worked: u64,
    t: &YieldTicks,
) -> (u64, u32, Option<u32>) {
    let idle = now.saturating_sub(last);
    if last == 0 || idle > t.gap {
        return (now, 0, None);
    }
    if now.saturating_sub(first) < t.spin {
        return (first, 0, None);
    }
    let k = if worked > t.work { 0 } else { k };
    (first, k.saturating_add(1), Some(k))
}

fn yield_ticks(work_100ns: u32) -> YieldTicks {
    YieldTicks {
        spin: os::ticks_from_100ns(YIELD_SPIN_100NS),
        gap: os::ticks_from_100ns(YIELD_GAP_100NS),
        work: match work_100ns {
            0 => u64::MAX,
            w => os::ticks_from_100ns(w as u64),
        },
    }
}

/// `NtYieldExecution` and a non-alertable `Sleep(0)`. Wine's way, kept with `VMMATE_NT_YIELD_PARK=0`, is
/// `sched_yield`, which on macOS is `swtch_pri`: the yielder's priority is depressed and every
/// call is a trap. YIELD-PARK: `VMMATE_NT_YIELD_PARK=swtch` yields with Mach
/// `swtch()` (no depression: in the microbench's ping-pong at load 8 the round trip's p99 went
/// from 10 ms to 77 us; for measurement only: `swtch()` never yields to a lower-priority ready
/// thread, which Windows' SwitchToThread does, so a lower-QoS worker the poller waits for can
/// starve on a busy host). `VMMATE_NT_YIELD_PARK=1` also parks: `swtch()` for the first 50 us
/// of a run of yields, then each yield parks the thread on its precise kqueue timer, 50 us
/// doubling up to `VMMATE_NT_YIELD_PARK_MAX_US` (block B; a pause over
/// `VMMATE_NT_YIELD_PARK_WORK_US`, 20 us, between two yields restarts at 50 us; with
/// `VMMATE_NT_YIELD_PARK_WORK=cpu` the pause is the thread's CPU time, so preemption doesn't count;
/// `VMMATE_NT_YIELD_PARK=yield` parks the same way but keeps `sched_yield` for the yields that
/// don't park), so a thread that polls with SwitchToThread or Sleep(0) gives
/// its core to the threads it waits for (Windows spins there at full speed when nothing else is
/// ready; on a fanless P/E Mac that core is better spent on the workers). A pause over 1 ms
/// between yields ends the run. The status stays STATUS_SUCCESS (Wine's), never
/// STATUS_NO_YIELD_PERFORMED.
pub fn yield_execution() {
    let c = crate::config();
    if c.yield_elide {
        if super::enabled() && host::get().is_some() {
            poll_yield(current(), c.yield_poll_park);
        } else {
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
        }
        return;
    }
    if !c.yield_swtch {
        // SAFETY: plain libc call.
        unsafe { libc::sched_yield() };
        return;
    }
    let spin = || {
        if c.yield_depress {
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
        } else {
            swtch();
        }
    };
    if !c.yield_park || !super::enabled() || host::get().is_none() {
        spin();
        return;
    }
    let b = tb(current());
    let now = os::now();
    let last = b.yield_last.load(Ordering::Relaxed);
    let worked = if c.yield_park_work_cpu {
        let cpu = crate::relief::own_cpu() / 100;
        os::ticks_from_100ns(cpu.saturating_sub(b.yield_cpu.swap(cpu, Ordering::Relaxed)))
    } else {
        now.saturating_sub(last)
    };
    let (first, k, park) = yield_step(
        b.yield_first.load(Ordering::Relaxed),
        last,
        b.yield_k.load(Ordering::Relaxed),
        now,
        worked,
        &yield_ticks(c.yield_park_work),
    );
    b.yield_first.store(first, Ordering::Relaxed);
    b.yield_k.store(k, Ordering::Relaxed);
    if park.is_none_or(|k| {
        kq_sleep(
            current(),
            os::deadline(Some(-park_len(k, c.yield_park_max))),
            b.yield_kq.swap(first, Ordering::Relaxed) != first,
        ) == VMM_FORWARD
    }) {
        spin();
    }
    b.yield_last.store(os::now(), Ordering::Relaxed);
}

/// SPIN-PARK's poll back-off: a pause over this between two yields (100 ns units: 20 us) is work,
/// so the thread's wait probably ended; it starts a new run.
const POLL_GAP_100NS: u64 = 200;
/// A run of yields this long (2 ms) and at least [`POLL_MIN_YIELDS`] yields, with no work, no
/// handoff and no ready peer between them, is a pure poller: every [`POLL_EVERY`]th later yield
/// parks.
const POLL_AFTER_100NS: u64 = 20_000;
const POLL_MIN_YIELDS: u32 = 256;
/// One yield in this many parks, so a call's median stays a free-core yield (Windows' immediate
/// return; probe: p50 < 10 us with nothing ready) while the poller still sleeps ~90 % of
/// its time.
const POLL_EVERY: u32 = 4;

/// SPIN-PARK: threads of this process a K3 wake made ready that have not run since (each thread
/// counts once, [`Tb::readied`]). A yield while it is non-zero always traps (never elided, never
/// parked), so the ready peer gets the core as on Windows.
static READY: Ready = Ready(AtomicU32::new(0));

/// [`READY`] on its own 128-byte line: every waker and yielder of the process touches it.
#[repr(align(128))]
struct Ready(AtomicU32);

/// A K3 wake made thread block `b`'s thread ready (under the dispatcher lock).
fn readied(b: &Tb) {
    readied_in(b, &READY.0);
}

/// Thread block `b`'s thread runs again: it no longer counts as made ready (under the lock while
/// the block is linked).
pub(crate) fn ran(b: &Tb) {
    ran_in(b, &READY.0);
}

fn readied_in(b: &Tb, ready: &AtomicU32) {
    if b.readied.swap(1, Ordering::Relaxed) == 0 {
        ready.fetch_add(1, Ordering::Relaxed);
    }
}

fn ran_in(b: &Tb, ready: &AtomicU32) {
    if b.readied.swap(0, Ordering::Relaxed) == 1 {
        ready.fetch_sub(1, Ordering::Relaxed);
    }
}
/// A poller's park: a sixteenth of the run so far (the wake comes at most ~6 % late on the wait it
/// polls for), at least 20 us and at most 250 us.
const POLL_PARK_MIN_100NS: u64 = 200;
const POLL_PARK_MAX_100NS: u64 = 2_500;

/// The poll back-off's lengths in Mach ticks.
struct PollTicks {
    gap: u64,
    after: u64,
    min: u64,
    max: u64,
}

fn poll_ticks() -> PollTicks {
    PollTicks {
        gap: os::ticks_from_100ns(POLL_GAP_100NS),
        after: os::ticks_from_100ns(POLL_AFTER_100NS),
        min: os::ticks_from_100ns(POLL_PARK_MIN_100NS),
        max: os::ticks_from_100ns(POLL_PARK_MAX_100NS),
    }
}

/// The run a yield at `now` belongs to (its start and its yields so far, this one included) and how
/// long it parks (ticks), given the run's start `first`, its yields before this one `k` and when
/// the thread's last yield ended (`last`; 0: it handed the core off, a peer was ready, or none
/// yet).
fn poll_step(first: u64, last: u64, k: u32, now: u64, t: &PollTicks) -> (u64, u32, Option<u64>) {
    if last == 0 || now.saturating_sub(last) > t.gap {
        return (now, 1, None);
    }
    let k = k.saturating_add(1);
    let run = now.saturating_sub(first);
    if run < t.after || k < POLL_MIN_YIELDS || !k.is_multiple_of(POLL_EVERY) {
        return (first, k, None);
    }
    (first, k, Some((run / 16).clamp(t.min, t.max)))
}

/// SPIN-PARK's yield, Windows' semantics: it returns at once when
/// nothing else is ready ([`yield_elided`]: one `sched_yield`, then free-core yields skip the trap
/// for 20 us), and yields for real (`sched_yield`, every call) while a thread of this process that
/// a K3 wake made ready has not run yet ([`READY`]) or the last trap ran another thread. Parking is
/// only a power fallback for a proven pure poller (`back_off`; `VMMATE_SPIN_PARK_POLL=0` or
/// `VMMATE_SPIN_PARK=fast` turn it off): after [`POLL_AFTER_100NS`] and [`POLL_MIN_YIELDS`]
/// yields less than 20 us apart with no ready peer and every trap finding the core free, one yield in
/// [`POLL_EVERY`] parks on the precise kqueue timer for a sixteenth of the run (20-250 us, far below
/// a frame), so a Sleep(0) poller gives most of its core back as YIELD-PARK did (FFXIV J4:
/// 166,823 yields/s, CPU per frame -12.6 % parked) while a yield's median stays immediate.
fn poll_yield(me: u32, back_off: bool) {
    let b = tb(me);
    ran(b);
    if READY.0.load(Ordering::Relaxed) != 0 {
        b.yield_skip.store(0, Ordering::Relaxed);
        b.yield_last.store(0, Ordering::Relaxed);
        if crate::stats::enabled() {
            crate::stats::pseudo_add(crate::stats::pseudo::YIELD_READY, 1);
        }
        yield_elided(&b.yield_skip);
        return;
    }
    if !back_off {
        yield_elided(&b.yield_skip);
        return;
    }
    let now = os::now();
    let (first, k, park) = poll_step(
        b.yield_first.load(Ordering::Relaxed),
        b.yield_last.load(Ordering::Relaxed),
        b.yield_k.load(Ordering::Relaxed),
        now,
        &poll_ticks(),
    );
    b.yield_first.store(first, Ordering::Relaxed);
    b.yield_k.store(k, Ordering::Relaxed);
    let parked = park.is_some_and(|p| {
        kq_sleep(
            me,
            Some(now.saturating_add(p)),
            b.yield_kq.swap(first, Ordering::Relaxed) != first,
        ) != VMM_FORWARD
    });
    if parked {
        if crate::stats::enabled() {
            crate::stats::pseudo_add(crate::stats::pseudo::YIELD_PARKED, 1);
        }
        b.yield_last.store(os::now(), Ordering::Relaxed);
        return;
    }
    let handed_off = yield_elided(&b.yield_skip) && b.yield_skip.load(Ordering::Relaxed) == 0;
    b.yield_last
        .store(if handed_off { 0 } else { os::now() }, Ordering::Relaxed);
}

/// SPIN-PARK: a yield trap shorter than this (100 ns units: 5 us) ran no other thread first.
/// Measured on the M2: `sched_yield` on a free core 0.3-0.4 us, one that runs another thread
/// first 20-65 us.
const ELIDE_FAST_100NS: u64 = 50;
/// SPIN-PARK: how long a thread's yields skip the trap after one that found its core free (20 us):
/// the longest a thread made ready meanwhile waits behind a yield loop for this core.
const ELIDE_WINDOW_100NS: u64 = 200;
/// An elided yield still takes this long (100 ns units: 200 ns, under Windows' ~0.5-1 us
/// free-core NtYieldExecution; plan review issue 1).
const ELIDE_FLOOR_100NS: u64 = 2;

/// The SPIN-PARK lengths in Mach ticks.
#[derive(Clone, Copy)]
struct ElideTicks {
    fast: u64,
    window: u64,
    floor: u64,
}

fn elide_ticks() -> ElideTicks {
    ElideTicks {
        fast: os::ticks_from_100ns(ELIDE_FAST_100NS),
        window: os::ticks_from_100ns(ELIDE_WINDOW_100NS),
        floor: os::ticks_from_100ns(ELIDE_FLOOR_100NS),
    }
}

/// Until when (Mach ticks; 0: the next yield traps) a thread's yields skip the trap after a trap
/// that ran from `before` to `after`.
fn elide_until(before: u64, after: u64, t: &ElideTicks) -> u64 {
    if after.saturating_sub(before) < t.fast {
        after.saturating_add(t.window)
    } else {
        0
    }
}

/// SPIN-PARK ([`Config::yield_elide`](crate::config::Config::yield_elide)):
/// NtYieldExecution and a non-alertable `Sleep(0)`. Windows yields there only to a thread that
/// is ready on the caller's processor and returns at once otherwise; it never parks. So does this:
/// `sched_yield` (Wine's yield, priority depressed, so a lower-QoS worker the
/// caller waits for can run), but a thread whose last trap returned within 5 us (nothing else
/// wanted the core) skips the trap for the next 20 us. A poll loop on a free core then costs what
/// the call's dispatch costs instead of a trap per call, and one on a busy core still yields on
/// every call (its traps are slow). `skip` is the thread's own deadline (its thread block's).
/// Returns whether it trapped.
fn yield_elided(skip: &AtomicU64) -> bool {
    let now = os::now();
    if skip.load(Ordering::Relaxed) > now {
        if crate::stats::enabled() {
            crate::stats::pseudo_add(crate::stats::pseudo::YIELD_ELIDED, 1);
        }
        // the floor: yield-counted back-off ladders (.NET SpinWait, CRT spin counts) keep about
        // the wall time per step they have on Windows, in ISB, not at full IPC
        let end = now.saturating_add(elide_ticks().floor);
        while os::now() < end {
            #[cfg(target_arch = "aarch64")]
            // SAFETY: a barrier, no operands.
            unsafe {
                core::arch::asm!("isb", options(nomem, nostack, preserves_flags))
            };
            #[cfg(not(target_arch = "aarch64"))]
            core::hint::spin_loop();
        }
        return false;
    }
    // SAFETY: plain libc call.
    unsafe { libc::sched_yield() };
    let until = elide_until(now, os::now(), &elide_ticks());
    skip.store(until, Ordering::Relaxed);
    if crate::stats::enabled() {
        use crate::stats::pseudo::{YIELD_SLOW, YIELD_TRAP};
        crate::stats::pseudo_add(if until == 0 { YIELD_SLOW } else { YIELD_TRAP }, 1);
    }
    true
}

/// A yield without priority depression: Mach `swtch()` (`sched_yield` elsewhere).
fn swtch() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn swtch() -> i32;
        }
        // SAFETY: the Mach trap, no arguments.
        unsafe { swtch() };
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: plain libc call.
    unsafe {
        libc::sched_yield()
    };
}

/// A non-alertable sleep to `deadline` on thread block `me`'s kqueue timer (opened on first
/// use; VMM_FORWARD without one). `set_mode`: mark the block `KQ` under the dispatcher lock
/// first (a YIELD-PARK run does it on its first park only).
fn kq_sleep(me: u32, deadline: Option<u64>, set_mode: bool) -> u32 {
    if tb(me).kq.load(Ordering::Relaxed) < 0
        && let Some(k) = Kq::open()
    {
        tb(me).kq.store(k.0, Ordering::Release);
    }
    let kq = tb(me).kq.load(Ordering::Relaxed);
    if kq < 0 {
        return VMM_FORWARD;
    }
    if set_mode {
        // a stale trigger could end the sleep early: the loop goes on until the deadline
        let g = Guard::new();
        g.t(me).mode = KQ;
    }
    loop {
        if Kq(kq).sleep(deadline) == Woke::Timeout {
            ran(tb(me));
            return STATUS_SUCCESS;
        }
    }
}

/// `NtDelayExecution`. Non-alertable sleeps use the thread's precise kqueue timer (Windows with
/// a 1 ms period wakes within a millisecond; macOS coalesces other sleeps by ~10 %); alertable
/// ones sleep on msync's word with the APC alert record registered, so a queued user APC ends
/// them without any server round trip unless one is actually pending.
pub fn delay(alertable: bool, timeout: Option<i64>) -> u32 {
    let deadline = os::deadline(timeout);
    let Some(hst) = host::get() else {
        return VMM_FORWARD;
    };
    let me = current();
    if !alertable {
        if deadline == Some(0) {
            yield_execution();
            return STATUS_SUCCESS;
        }
        return kq_sleep(me, deadline, true);
    }
    STAT_ALERTABLE.fetch_add(1, Ordering::Relaxed);
    let mut alert_idx = 0;
    let (Some(alert), Some(word)) = (hst.alert_atomic(&mut alert_idx), hst.tid_atomic()) else {
        return VMM_FORWARD;
    };
    super::apc::ready_current(me);
    loop {
        if alert.load(Ordering::Acquire) != 0 || super::apc::pending_of(me) {
            // SAFETY: host call.
            return unsafe { (hst.run_apcs)() };
        }
        if let Some(d) = deadline
            && (d == 0 || os::now() >= d)
        {
            if d == 0 && crate::config().yield_elide {
                // SPIN-PARK: SleepEx(0, TRUE) with no APC to run yields, as Windows' does
                yield_elided(&tb(me).yield_skip);
            }
            return STATUS_SUCCESS;
        }
        {
            let g = Guard::new();
            let t = g.t(me);
            t.mode = TID;
            t.tidword = word.as_ptr() as usize;
        }
        word.store(TID_MARK, Ordering::Release);
        let reg = !apc_wake();
        if reg {
            // SAFETY: host call.
            unsafe { (hst.register)(core::ptr::null(), 0, alert_idx, 1) };
        }
        loop {
            if alert.load(Ordering::Acquire) != 0 || super::apc::pending_of(me) {
                break;
            }
            let v = word.load(Ordering::Acquire);
            if v == 0 {
                break;
            }
            if v != TID_MARK {
                let _ = word.compare_exchange(v, TID_MARK, Ordering::AcqRel, Ordering::Acquire);
                continue;
            }
            if tid_wait(word, deadline) == Woke::Timeout {
                break;
            }
        }
        if reg {
            // SAFETY: host call.
            unsafe { (hst.register)(core::ptr::null(), 0, alert_idx, 0) };
        }
    }
}

/// The wineserver wakes a thread's msync word when it queues the thread's first user APC
/// (patch 0067), so alertable waits sleep on that word without registering their alert record
/// with the pump (two Mach messages per blocking wait). `VMMATE_NT_APCWAKE=0` registers as msync
/// does (an engine whose wineserver lacks 0067).
pub fn apc_wake() -> bool {
    static STATE: AtomicU32 = AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // SAFETY: NUL-terminated name; read once (the environment is set before the process runs).
            let off = unsafe {
                let p = libc::getenv(c"VMMATE_NT_APCWAKE".as_ptr());
                !p.is_null() && *p == b'0' as libc::c_char
            };
            STATE.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

#[cfg(test)]
mod yield_tests {
    use super::{YieldTicks, park_len, yield_step};

    const T: YieldTicks = YieldTicks {
        spin: 50,
        gap: 1_000,
        work: 20,
    };

    /// A yield whose work since the last one is its wall-time pause (the default).
    fn step(first: u64, last: u64, k: u32, now: u64) -> (u64, u32, Option<u32>) {
        yield_step(first, last, k, now, now.saturating_sub(last), &T)
    }

    /// YIELD-PARK: a run spins its first `spin` ticks, then every yield parks; a pause over
    /// `gap` (or the thread's first yield) begins another run.
    #[test]
    fn a_run_of_yields_spins_then_parks() {
        let (f, k, p) = step(0, 0, 7, 10_000);
        assert_eq!(
            (f, k, p),
            (10_000, 0, None),
            "the first yield of a run spins"
        );
        let (f, k, p) = step(f, 10_010, k, 10_040);
        assert_eq!((f, k, p), (10_000, 0, None));
        let (f, k, p) = step(f, 10_045, k, 10_050);
        assert_eq!((f, k, p), (10_000, 1, Some(0)));
        let (f2, k2, p) = step(f, 10_060, k, 10_070);
        assert_eq!((f2, k2, p), (10_000, 2, Some(1)));
        assert_eq!(
            step(f, 10_100, k2, 12_000),
            (12_000, 0, None),
            "a gap resets k"
        );
    }

    /// Block B: parks double from 50 us up to the cap while the thread only polls; a pause over
    /// `work` between two yields restarts them at 50 us without ending the run.
    #[test]
    fn parks_double_until_the_thread_works() {
        let (mut f, mut k, mut last, mut now) = (0, 0, 0, 1_000);
        let mut ks = vec![];
        for _ in 0..8 {
            let (f2, k2, p) = step(f, last, k, now);
            (f, k) = (f2, k2);
            ks.push(p);
            last = now + 25;
            now = last + 1;
        }
        assert_eq!(ks[..2], [None, None]);
        assert_eq!(
            ks[2..],
            [Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)]
        );
        let (f2, k2, p) = step(f, last, k, last + 21);
        assert_eq!(
            (f2, k2, p),
            (f, 1, Some(0)),
            "work between polls restarts the doubling"
        );
        assert_eq!(
            yield_step(f, last, k, last + 500, 3, &T),
            (f, k + 1, Some(k)),
            "WORK=cpu: a preempted poller (wall pause 500, CPU 3) keeps doubling"
        );
        assert_eq!(
            yield_step(f, last, k, last + 5, 21, &T).2,
            Some(0),
            "CPU work restarts it"
        );
        assert_eq!(step(f, 0, u32::MAX, 5).1, 0);
        assert_eq!(step(f, last, u32::MAX, last + 1).1, u32::MAX, "k saturates");
    }

    /// Block B: the k-th park lasts 50 us << k, at most the cap (and never under 50 us).
    #[test]
    fn park_lengths_double_up_to_the_cap() {
        let l: Vec<i64> = (0..7).map(|k| park_len(k, 4_000)).collect();
        assert_eq!(l, [500, 1_000, 2_000, 4_000, 4_000, 4_000, 4_000]);
        assert_eq!(park_len(0, 500), 500);
        assert_eq!(park_len(3, 500), 500);
        assert_eq!(park_len(2, 1_500), 1_500);
        assert_eq!(park_len(0, 10), 500);
        assert_eq!(park_len(u32::MAX, 10_000), 10_000);
    }

    /// SPIN-PARK: a trap shorter than `fast` makes the yields of the next `window` skip the
    /// trap; a slow one (another thread ran first) makes none skip.
    #[test]
    fn a_long_poll_parks_and_work_or_a_handoff_restarts_it() {
        use super::{PollTicks, poll_step};
        let t = PollTicks {
            gap: 20,
            after: 2_000,
            min: 20,
            max: 250,
        };
        assert_eq!(
            poll_step(0, 0, 0, 100, &t),
            (100, 1, None),
            "first yield starts a run"
        );
        assert_eq!(
            poll_step(100, 110, 5, 120, &t),
            (100, 6, None),
            "short run spins"
        );
        assert_eq!(
            poll_step(100, 2_090, 299, 2_100, &t),
            (100, 300, Some(125)),
            "2 ms and 300 yields of polling: every 4th parks run/16"
        );
        assert_eq!(
            poll_step(100, 2_090, 300, 2_100, &t),
            (100, 301, None),
            "the other three return"
        );
        assert_eq!(
            poll_step(100, 2_090, 99, 2_100, &t),
            (100, 100, None),
            "too few yields"
        );
        assert_eq!(
            poll_step(100, 1_090, 299, 1_100, &t),
            (100, 300, None),
            "under the grace"
        );
        assert_eq!(
            poll_step(100, 2_150, 299, 2_200, &t),
            (2_200, 1, None),
            "work: new run"
        );
        assert_eq!(
            poll_step(100, 0, 299, 9_000, &t),
            (9_000, 1, None),
            "handoff or ready peer"
        );
        assert_eq!(
            poll_step(0, 99_990, 299, 100_000, &t),
            (0, 300, Some(250)),
            "capped"
        );
        assert_eq!(poll_step(0, 2_390, 299, 2_400, &t), (0, 300, Some(150)));
        let t2 = PollTicks { min: 200, ..t };
        assert_eq!(
            poll_step(0, 2_390, 299, 2_400, &t2),
            (0, 300, Some(200)),
            "floored"
        );
    }

    #[test]
    fn a_readied_thread_counts_once_until_it_runs() {
        use super::{Tb, ran, readied};
        use core::sync::atomic::Ordering::Relaxed;
        // SAFETY: a thread block is valid all-zero (the slab maps it zeroed).
        let b: Box<Tb> = Box::new(unsafe { core::mem::zeroed() });
        readied(&b);
        readied(&b);
        assert_eq!(b.readied.load(Relaxed), 1);
        ran(&b);
        assert_eq!(b.readied.load(Relaxed), 0);
        ran(&b);
        assert_eq!(b.readied.load(Relaxed), 0);
    }

    #[test]
    fn readied_and_ran_under_the_lock_end_at_zero_with_late_wakes() {
        use super::{Tb, ran_in, readied_in};
        use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
        use std::sync::Mutex;
        const OWNERS: usize = 4;
        let ready = AtomicU32::new(0);
        let exited = AtomicU32::new(0);
        let linked = Mutex::new([false; OWNERS]);
        // SAFETY: a thread block is valid all-zero (the slab maps it zeroed).
        let blocks: Vec<Box<Tb>> = (0..OWNERS)
            .map(|_| Box::new(unsafe { core::mem::zeroed() }))
            .collect();
        std::thread::scope(|s| {
            for (i, b) in blocks.iter().enumerate() {
                let (linked, ready, exited) = (&linked, &ready, &exited);
                s.spawn(move || {
                    for k in 0..5_000u32 {
                        linked.lock().unwrap()[i] = true;
                        for _ in 0..k % 64 {
                            core::hint::spin_loop();
                        }
                        let mut l = linked.lock().unwrap();
                        l[i] = false;
                        ran_in(b, ready);
                    }
                    let mut l = linked.lock().unwrap();
                    l[i] = false;
                    ran_in(b, ready);
                    drop(l);
                    exited.fetch_add(1, Relaxed);
                });
            }
            for w in 0..3usize {
                let (linked, ready, exited, blocks) = (&linked, &ready, &exited, &blocks);
                s.spawn(move || {
                    let mut held = Vec::new();
                    let mut j = w;
                    while exited.load(Relaxed) < OWNERS as u32 {
                        j = (j * 7 + 3) % OWNERS;
                        {
                            let l = linked.lock().unwrap();
                            if l[j] {
                                readied_in(&blocks[j], ready);
                                held.push(j);
                            }
                        }
                        assert!(ready.load(Relaxed) <= OWNERS as u32, "READY wrapped");
                        if held.len() > 64 {
                            for j in held.drain(..32) {
                                blocks[j].wake.store(1, Relaxed);
                            }
                        }
                        std::thread::yield_now();
                    }
                    for j in held {
                        blocks[j].wake.store(1, Relaxed);
                    }
                });
            }
        });
        assert_eq!(ready.load(Relaxed), 0);
        assert!(blocks.iter().all(|b| b.readied.load(Relaxed) == 0));
    }

    #[test]
    fn blocks_never_share_a_cache_line() {
        assert_eq!(core::mem::align_of::<super::Tb>(), 128);
        assert_eq!(core::mem::size_of::<super::Tb>() % 128, 0);
    }

    #[test]
    fn a_fast_trap_elides_the_next_yields() {
        use super::{ElideTicks, elide_until};
        let t = ElideTicks {
            fast: 120,
            window: 480,
            floor: 5,
        };
        assert_eq!(elide_until(1_000, 1_010, &t), 1_490);
        assert_eq!(elide_until(1_000, 1_119, &t), 1_599);
        assert_eq!(elide_until(1_000, 1_120, &t), 0);
        assert_eq!(elide_until(1_000, 900_000, &t), 0);
        assert_eq!(elide_until(u64::MAX - 1, u64::MAX, &t), u64::MAX);
        // 5 us and 20 us in ticks (the M-series timebase is 125/3 ns; other Macs 1 ns)
        let d = super::elide_ticks();
        assert!(
            d.fast > 0 && d.window == 4 * d.fast,
            "{} {}",
            d.fast,
            d.window
        );
    }

    /// SPIN-PARK: a yield traps unless the thread's deadline is still ahead, and a trap sets the
    /// next deadline (in the future after a fast trap, 0 after a slow one).
    #[test]
    fn yields_skip_the_trap_until_the_deadline() {
        use super::yield_elided;
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let skip = AtomicU64::new(0);
        assert!(yield_elided(&skip), "no deadline: traps");
        let d = skip.load(Relaxed);
        assert!(d == 0 || d > super::os::now() - super::elide_ticks().window);
        skip.store(u64::MAX, Relaxed);
        assert!(!yield_elided(&skip), "deadline ahead: skips");
        assert_eq!(
            skip.load(Relaxed),
            u64::MAX,
            "a skipped yield keeps the deadline"
        );
        skip.store(1, Relaxed);
        assert!(yield_elided(&skip), "deadline passed: traps again");
        assert_ne!(skip.load(Relaxed), 1);
    }

    /// SPIN-PARK microbench: ns per yield of `sched_yield` (Wine's
    /// NtYieldExecution) and of SPIN-PARK's elided yield, alone and with `YIELD_BENCH_LOAD`
    /// spinning threads; then a waiter polling a flag that a worker flips every
    /// `YIELD_BENCH_JOB_US` (default 5 us) with each yield, the flip-to-notice latency's p50/p99
    /// (`cargo test -p vmmate-nt --lib --release -- --ignored --nocapture spin_park_bench`).
    #[test]
    #[ignore]
    fn spin_park_bench() {
        use super::yield_elided;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
        use std::time::{Duration, Instant};
        let env = |k: &str, d: u64| {
            std::env::var(k)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(d)
        };
        let load = env("YIELD_BENCH_LOAD", 0) as usize;
        let job = env("YIELD_BENCH_JOB_US", 5);
        let stop = Arc::new(AtomicBool::new(false));
        let spinners: Vec<_> = (0..load)
            .map(|_| {
                let s = stop.clone();
                std::thread::spawn(move || {
                    while !s.load(Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        let skip = AtomicU64::new(0);
        let yields: [(&str, &dyn Fn()); 2] = [
            // SAFETY: plain libc call.
            ("sched_yield", &|| unsafe {
                libc::sched_yield();
            }),
            ("elided", &|| {
                yield_elided(&skip);
            }),
        ];
        for (name, y) in yields {
            let mut best = f64::MAX;
            for _ in 0..5 {
                let t = Instant::now();
                for _ in 0..20_000 {
                    y();
                }
                best = best.min(t.elapsed().as_nanos() as f64 / 20_000.0);
            }
            println!("spin_park_bench load {load}: {name:12} {best:9.1} ns/yield");
        }
        for (name, y) in yields {
            let flag = Arc::new(AtomicU64::new(0));
            let f = flag.clone();
            let worker = std::thread::spawn(move || {
                let mut lat = Vec::with_capacity(2_000);
                for _ in 0..2_000 {
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_micros(job) {
                        std::hint::spin_loop();
                    }
                    let at = Instant::now();
                    f.store(1, Release);
                    while f.load(Acquire) == 1 {
                        std::hint::spin_loop();
                    }
                    lat.push(at.elapsed().as_nanos() as u64);
                }
                f.store(2, Release);
                lat
            });
            loop {
                match flag.load(Acquire) {
                    1 => flag.store(0, Release),
                    2 => break,
                    _ => y(),
                }
            }
            let mut lat = worker.join().unwrap();
            lat.sort_unstable();
            println!(
                "spin_park_bench load {load}: {name:12} flip-to-notice p50 {} ns p99 {} ns",
                lat[lat.len() / 2],
                lat[lat.len() * 99 / 100]
            );
        }
        stop.store(true, Relaxed);
        for s in spinners {
            s.join().unwrap();
        }
    }

    /// YIELD-PARK go/no-go microbench: a waiter polls a flag with one
    /// yield strategy while a worker does ~20 us of work per round trip; prints the round trip's
    /// p50/p99 and the waiter's CPU per round trip, with `YIELD_BENCH_LOAD` spinning threads
    /// (`YIELD_BENCH_LOAD=8 cargo test -p vmmate-nt --lib -- --ignored --nocapture yield_bench`).
    /// Block B: `YIELD_BENCH_JOB_US` sets the worker's job (20 us; 2000 for long waits) and
    /// `YIELD_BENCH_CONSUME_US` the waiter's own work between round trips (30 us, not counted).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn yield_bench() {
        use super::os::{self, Kq};
        use super::yield_ticks;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
        use std::time::{Duration, Instant};
        unsafe extern "C" {
            fn swtch() -> i32;
        }
        fn thread_cpu() -> Duration {
            let mut t = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: an out pointer to a local.
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
            Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
        }
        fn work(us: u64) {
            let t = Instant::now();
            while t.elapsed() < Duration::from_micros(us) {
                std::hint::spin_loop();
            }
        }
        let env = |k: &str, d: u64| {
            std::env::var(k)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(d)
        };
        let load = env("YIELD_BENCH_LOAD", 0) as usize;
        let job = env("YIELD_BENCH_JOB_US", 20);
        let consume = env("YIELD_BENCH_CONSUME_US", 30);
        let stop = Arc::new(AtomicBool::new(false));
        let spinners: Vec<_> = (0..load)
            .map(|_| {
                let s = stop.clone();
                std::thread::spawn(move || {
                    while !s.load(Relaxed) {
                        work(1000);
                    }
                })
            })
            .collect();
        let n = (80_000 / job.max(1)).clamp(200, 4_000) as usize;
        for kind in [
            "sched_yield",
            "swtch",
            "park",
            "adaptive",
            "cpu",
            "doubling",
        ] {
            let turn = Arc::new(AtomicU32::new(0));
            let t2 = turn.clone();
            let worker = std::thread::spawn(move || {
                for _ in 0..n {
                    while t2.load(Acquire) != 1 {
                        std::hint::spin_loop();
                    }
                    work(job);
                    t2.store(0, Release);
                }
            });
            let kq = Kq::open().unwrap();
            let ticks = yield_ticks(if kind == "doubling" { 0 } else { 200 });
            let (mut first, mut last, mut k, mut cpu_at) = (0u64, 0u64, 0u32, 0u64);
            let mut rt = Vec::with_capacity(n);
            let mut cpu = Duration::ZERO;
            for _ in 0..n {
                work(consume);
                let cpu0 = thread_cpu();
                let t = Instant::now();
                turn.store(1, Release);
                while turn.load(Acquire) != 0 {
                    match kind {
                        // SAFETY: plain libc call.
                        "sched_yield" => unsafe {
                            libc::sched_yield();
                        },
                        // SAFETY: the Mach trap, no arguments.
                        "swtch" => unsafe {
                            swtch();
                        },
                        _ => {
                            let now = os::now();
                            let worked = if kind == "cpu" {
                                let c = crate::relief::own_cpu() / 100;
                                let w = os::ticks_from_100ns(c.saturating_sub(cpu_at));
                                cpu_at = c;
                                w
                            } else {
                                now.saturating_sub(last)
                            };
                            let (f, k2, park) =
                                super::yield_step(first, last, k, now, worked, &ticks);
                            (first, k) = (f, k2);
                            if let Some(i) = park {
                                let max = if kind == "park" { 500 } else { 4_000 };
                                let d = super::park_len(i, max) as u64;
                                kq.sleep(Some(now + os::ticks_from_100ns(d)));
                            } else {
                                // SAFETY: the Mach trap, no arguments.
                                unsafe { swtch() };
                            }
                            last = os::now();
                        }
                    }
                }
                rt.push(t.elapsed());
                cpu += thread_cpu() - cpu0;
            }
            worker.join().unwrap();
            kq.close();
            rt.sort();
            println!(
                "yield_bench load {load} job {job} us {kind:>11}: round trip p50 {:?} p99 {:?}, waiter CPU {:?} per round trip",
                rt[n / 2],
                rt[n * 99 / 100],
                cpu / n as u32
            );
        }
        stop.store(true, Relaxed);
        for s in spinners {
            s.join().unwrap();
        }
    }
}
