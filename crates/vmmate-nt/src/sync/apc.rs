// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! User APCs between threads of this process (docs/designs/k3-sync.md §5, increment d).
//!
//! NT runs a thread's user APCs, first in first out, when the thread enters an alertable wait or
//! calls `NtTestAlert`, and after each one `KiUserApcDispatcher` returns through
//! `NtContinue(.., TRUE)`, which checks for the next. In Wine each of those steps is a wineserver
//! request: `queue_apc` from the sender, a `select` that hands the APC to the target, and one
//! more `select` from `NtContinue` that finds the queue empty.
//!
//! Here an APC queued to a thread of this process (`NtQueueApcThread[Ex[2]]`, no reserve object,
//! no special or callback-context flags) goes into the target's own ring in its wait block; the
//! sender wakes the target's msync word (where K3's and msync's alertable waits sleep). The
//! target takes it in Wine's `server_select` hook (every alertable check and wait passes there),
//! without a request. Zero-timeout checks with nothing queued anywhere (the alert record, which
//! the wineserver keeps set while its user APC queue is not empty, reads 0) are answered without
//! a request too: the common `NtContinue(.., TRUE)` after the last APC.
//!
//! Order. APCs from one sender run in the order queued:
//! - a sender queues through the wineserver instead while the target's alert record is set (the
//!   server still holds earlier APCs; the target takes the server's first) or while the target
//!   sleeps in a wineserver `select` (only the server can wake it there; the target enters such
//!   a sleep only with an empty ring);
//! - a wait that must go to the server with APCs still in the ring (a signal-and-wait) first
//!   moves them to the server queue, in order, while senders hold back.
//!
//! Targets are found by handle: `GetCurrentThread()`, or a handle of the K2 handle mirror with
//! `THREAD_SET_CONTEXT`, whose thread id is asked of Wine once per handle generation and cached
//! with the target block's generation (a block reused by a new thread is never the old one's).
//! A thread is a target only after its first alertable call registered it (its msync words are
//! known); until then and after it exits, APCs go through the wineserver (which fails them for
//! a dead thread as before). APCs left in the ring of an exiting thread are dropped, as NT
//! drops a terminated thread's APCs.
//!
//! `VMMATE_NT_APC=0` sends every APC through the wineserver (and every check to it).

use super::host;
use super::os;
use super::status::*;
use super::wait::{current, tb};
use super::{Guard, VMM_FORWARD};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// APCs a thread's ring holds before senders go through the wineserver.
pub const RING: usize = 16;
/// `GetCurrentThread()`.
pub const CURRENT_THREAD: u64 = 0xffff_ffff_ffff_fffe;
pub const THREAD_SET_CONTEXT: u32 = 0x0010;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Apc {
    pub func: u64,
    pub args: [u64; 3],
}

/// A thread's APC state (in its wait block, under the dispatcher lock).
#[derive(Clone, Copy)]
pub struct Q {
    /// Registered as a target (its words below are known, it is in the thread map).
    ready: bool,
    /// Sleeps in a wineserver `select` (nesting depth): senders go through the server.
    depth: u32,
    /// Moving the ring to the server queue: senders wait.
    flushing: bool,
    head: u8,
    len: u8,
    ring: [Apc; RING],
    /// msync's alert record of the thread (non-zero while the server holds a user APC for it).
    alert: usize,
    /// msync's wake word of the thread.
    word: usize,
}

impl Q {
    #[allow(
        clippy::new_without_default,
        reason = "a const initialiser for the thread blocks"
    )]
    pub const fn new() -> Q {
        Q {
            ready: false,
            depth: 0,
            flushing: false,
            head: 0,
            len: 0,
            ring: [Apc {
                func: 0,
                args: [0; 3],
            }; RING],
            alert: 0,
            word: 0,
        }
    }

    fn push(&mut self, a: Apc) -> bool {
        if self.len as usize == RING {
            return false;
        }
        self.ring[(self.head as usize + self.len as usize) % RING] = a;
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<Apc> {
        if self.len == 0 {
            return None;
        }
        let a = self.ring[self.head as usize];
        self.head = ((self.head as usize + 1) % RING) as u8;
        self.len -= 1;
        Some(a)
    }

    fn alert_set(&self) -> bool {
        // SAFETY: a non-zero alert is the address of a word from Host::alert_atomic (ready()).
        self.alert != 0 && unsafe { host::word_at(self.alert) }.load(Ordering::SeqCst) != 0
    }
}

pub static STAT_LOCAL: AtomicU64 = AtomicU64::new(0);
pub static STAT_SERVER: AtomicU64 = AtomicU64::new(0);
pub static STAT_TAKEN: AtomicU64 = AtomicU64::new(0);
pub static STAT_NOREQ: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_NT_APC=0`: everything through the wineserver.
pub fn on() -> bool {
    static STATE: AtomicU32 = AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // SAFETY: NUL-terminated name; read once (the environment is set before the process runs).
            let off = unsafe {
                let p = libc::getenv(c"VMMATE_NT_APC".as_ptr());
                !p.is_null() && *p == b'0' as libc::c_char
            };
            STATE.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

fn host() -> Option<(&'static host::Host, &'static host::ApcHost)> {
    let h = host::get()?;
    (h.msync != 0).then_some(())?;
    Some((h, host::get_apc()?))
}

// ---- the thread map: Windows thread id -> wait block, for registered targets (under the lock)

const MAP: usize = 1 << 15;
struct Map(UnsafeCell<[u64; MAP]>);
// SAFETY: under the dispatcher lock.
unsafe impl Sync for Map {}
static TIDS: Map = Map(UnsafeCell::new([0; MAP]));

#[inline]
fn slot(tid: u32) -> usize {
    (tid.wrapping_mul(0x9e37_79b9) >> 17) as usize % MAP
}

#[allow(
    clippy::mut_from_ref,
    reason = "returns state behind the dispatcher lock, which the guard argument proves is held"
)]
fn map(_g: &Guard) -> &mut [u64; MAP] {
    // SAFETY: under the lock (the guard).
    unsafe { &mut *TIDS.0.get() }
}

fn map_get(g: &Guard, tid: u32) -> Option<u32> {
    let m = map(g);
    let mut i = slot(tid);
    loop {
        let v = m[i];
        if v == 0 {
            return None;
        }
        if (v >> 32) as u32 == tid {
            return Some(v as u32 - 1);
        }
        i = (i + 1) % MAP;
    }
}

fn map_put(g: &Guard, tid: u32, tbi: u32) -> bool {
    let m = map(g);
    let mut i = slot(tid);
    for _ in 0..MAP / 2 {
        let v = m[i];
        if v == 0 || (v >> 32) as u32 == tid {
            m[i] = (tid as u64) << 32 | (tbi as u64 + 1);
            return true;
        }
        i = (i + 1) % MAP;
    }
    false
}

/// Removes `tid` (linear probing: the entries after it that would no longer be found move up).
fn map_del(g: &Guard, tid: u32) {
    let m = map(g);
    let mut i = slot(tid);
    loop {
        let v = m[i];
        if v == 0 {
            return;
        }
        if (v >> 32) as u32 == tid {
            break;
        }
        i = (i + 1) % MAP;
    }
    m[i] = 0;
    let mut j = i;
    loop {
        j = (j + 1) % MAP;
        let v = m[j];
        if v == 0 {
            return;
        }
        let k = slot((v >> 32) as u32);
        // v may move to the hole at i if its home k is not in (i, j] (cyclically)
        let in_range = if i <= j {
            i < k && k <= j
        } else {
            i < k || k <= j
        };
        if !in_range {
            m[i] = v;
            m[j] = 0;
            i = j;
        }
    }
}

// ---- handle -> target cache (direct mapped; under the lock)

#[derive(Clone, Copy)]
struct Cached {
    h: u32,
    hgen: u32,
    tbi: u32,
    life: u32,
}
const CACHE: usize = 256;
struct Cache(UnsafeCell<[Cached; CACHE]>);
// SAFETY: under the dispatcher lock.
unsafe impl Sync for Cache {}
static HCACHE: Cache = Cache(UnsafeCell::new(
    [Cached {
        h: 0,
        hgen: 0,
        tbi: 0,
        life: 0,
    }; CACHE],
));

#[allow(
    clippy::mut_from_ref,
    reason = "returns state behind the dispatcher lock, which the guard argument proves is held"
)]
fn cache(_g: &Guard) -> &mut [Cached; CACHE] {
    // SAFETY: under the lock (the guard).
    unsafe { &mut *HCACHE.0.get() }
}

/// The wait block and its generation that thread handle `h` names, if it is a registered thread
/// of this process (None: the wineserver queues it).
fn resolve(h: u64, ahst: &host::ApcHost) -> Option<(u32, u32)> {
    if h == CURRENT_THREAD {
        let me = current();
        return Some((me, tb(me).life.load(Ordering::Relaxed)));
    }
    if h >> 32 != 0 || super::is_local(h) {
        return None;
    }
    #[cfg(test)]
    let e = if h & !0xffff == host::test_host::TEST_THREAD {
        crate::obj::layout::EntryVal::from_fields(0, 1, THREAD_SET_CONTEXT, 0)
    } else {
        crate::obj::live(h as u32)?
    };
    #[cfg(not(test))]
    let e = crate::obj::live(h as u32)?;
    if e.access & THREAD_SET_CONTEXT == 0 {
        return None;
    }
    let s = (h as usize >> 2) % CACHE;
    {
        let g = Guard::new();
        let c = cache(&g)[s];
        if c.h == h as u32 && c.hgen == e.hgen && c.h != 0 {
            return Some((c.tbi, c.life));
        }
    }
    // SAFETY: host call (NtQueryInformationThread, ThreadBasicInformation).
    let tid = unsafe { (ahst.query_tid)(h) };
    if tid == 0 {
        return None;
    }
    let g = Guard::new();
    let tbi = map_get(&g, tid)?;
    let life = tb(tbi).life.load(Ordering::Relaxed);
    cache(&g)[s] = Cached {
        h: h as u32,
        hgen: e.hgen,
        tbi,
        life,
    };
    Some((tbi, life))
}

/// Registers the calling thread as a target (its msync words), once. False without them.
fn ready(me: u32, hst: &host::Host) -> bool {
    {
        let g = Guard::new();
        if g.t(me).apc.ready {
            return true;
        }
    }
    let mut idx = 0;
    let (Some(alert), Some(word)) = (hst.alert_atomic(&mut idx), hst.tid_atomic()) else {
        return false;
    };
    let g = Guard::new();
    let tid = g.t(me).tid;
    if tid == 0 || !map_put(&g, tid, me) {
        return false;
    }
    let q = &mut g.t(me).apc;
    q.alert = alert.as_ptr() as usize;
    q.word = word.as_ptr() as usize;
    q.ready = true;
    true
}

/// Registers the calling thread as a target before an alertable wait of K3's (senders then
/// queue here and wake its msync word). False when it cannot be one.
pub fn ready_current(me: u32) -> bool {
    on() && host().is_some_and(|(h, _)| ready(me, h))
}

/// Thread exit (under the lock): out of the map, the ring dropped; the block's generation moves
/// on so cached handles no longer reach it.
pub fn thread_exit(g: &Guard, me: u32) {
    let t = g.t(me);
    if t.apc.ready {
        let tid = t.tid;
        map_del(g, tid);
    }
    g.t(me).apc = Q::new();
    tb(me).apc_n.store(0, Ordering::SeqCst);
    tb(me).life.fetch_add(1, Ordering::Relaxed);
}

/// `NtQueueApcThreadEx2` with no reserve object and no flags: `STATUS_SUCCESS` when queued here,
/// `VMM_FORWARD` when the wineserver must queue it.
pub fn queue(h: u64, func: u64, args: [u64; 3]) -> u32 {
    if func == 0 || !on() {
        return VMM_FORWARD;
    }
    let Some((hst, ahst)) = host() else {
        return VMM_FORWARD;
    };
    let Some((tbi, life)) = resolve(h, ahst) else {
        STAT_SERVER.fetch_add(1, Ordering::Relaxed);
        return VMM_FORWARD;
    };
    let me = current();
    if tbi == me && !ready(me, hst) {
        STAT_SERVER.fetch_add(1, Ordering::Relaxed);
        return VMM_FORWARD;
    }
    // the sender's kept requests go first: the APC may look at what they did
    // SAFETY: host call.
    unsafe { (hst.flush)() };
    let word = loop {
        let g = Guard::new();
        let t = g.t(tbi);
        let used = t.is_used() && tb(tbi).life.load(Ordering::Relaxed) == life;
        let q = &mut t.apc;
        if !used || !q.ready || q.depth != 0 || q.alert_set() {
            STAT_SERVER.fetch_add(1, Ordering::Relaxed);
            return VMM_FORWARD;
        }
        if q.flushing {
            drop(g);
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            continue;
        }
        if !q.push(Apc { func, args }) {
            STAT_SERVER.fetch_add(1, Ordering::Relaxed);
            return VMM_FORWARD;
        }
        tb(tbi).apc_n.fetch_add(1, Ordering::SeqCst);
        break if tbi == me { 0 } else { q.word };
    };
    STAT_LOCAL.fetch_add(1, Ordering::Relaxed);
    if word != 0 {
        // as the wineserver does for a queued APC (patch 0067): store 0 and wake; K3's and
        // msync's alertable waits sleep on this word, any other sleeper sees a spurious wake
        // SAFETY: a non-zero q.word is the address of a word from Host::tid_atomic (ready()).
        let w = unsafe { host::word_at(word) };
        w.store(0, Ordering::SeqCst);
        os::wake_all(w, true);
    }
    STATUS_SUCCESS
}

/// The calling thread has APCs in its ring.
#[inline]
pub fn pending() -> bool {
    on() && host::get().is_some() && tb(current()).apc_n.load(Ordering::SeqCst) != 0
}

/// `pending()` for a known block.
#[inline]
pub fn pending_of(me: u32) -> bool {
    tb(me).apc_n.load(Ordering::SeqCst) != 0
}

/// What Wine's `server_select` does with an alertable call.
pub const ENTER_SERVER: u32 = 0;
pub const ENTER_TAKEN: u32 = 1;
pub const ENTER_NOTHING: u32 = 2;
pub const ENTER_SLEEP: u32 = 3;

/// `server_select` with `SELECT_ALERTABLE`: `op` 0 = no objects, 1 = a wait on objects, 2 = any
/// other operation (a signal-and-wait); `sleeps` = the timeout is not zero.
/// - `ENTER_TAKEN`: the ring's first APC is in `out` (run it: `STATUS_USER_APC`);
/// - `ENTER_NOTHING`: no objects, no timeout, nothing queued here or in the server
///   (`STATUS_TIMEOUT` without a request);
/// - `ENTER_SLEEP`: go to the server and call `leave()` after (senders queue through it);
/// - `ENTER_SERVER`: go to the server.
pub fn enter(op: u32, sleeps: bool, out: &mut Apc) -> u32 {
    if !on() {
        return ENTER_SERVER;
    }
    let Some((hst, ahst)) = host() else {
        return ENTER_SERVER;
    };
    let me = current();
    if !ready(me, hst) {
        return ENTER_SERVER;
    }
    let mut moved = [Apc::default(); RING];
    let n;
    {
        let g = Guard::new();
        let q = &mut g.t(me).apc;
        if q.alert_set() {
            // the server holds older APCs: it runs them first
            if op == 0 && !sleeps {
                return ENTER_SERVER;
            }
            q.depth += 1;
            return ENTER_SLEEP;
        }
        if q.len == 0 {
            if op == 0 && !sleeps {
                STAT_NOREQ.fetch_add(1, Ordering::Relaxed);
                return ENTER_NOTHING;
            }
            q.depth += 1;
            return ENTER_SLEEP;
        }
        if op <= 1 {
            // an alertable wait with an APC queued ends with it, before looking at objects
            *out = q.pop().expect("k3: apc ring");
            tb(me).apc_n.fetch_sub(1, Ordering::SeqCst);
            STAT_TAKEN.fetch_add(1, Ordering::Relaxed);
            return ENTER_TAKEN;
        }
        // a signal-and-wait (the signal must happen): the ring goes to the server first
        n = q.len as usize;
        for m in moved.iter_mut().take(n) {
            *m = q.pop().expect("k3: apc ring");
        }
        tb(me).apc_n.store(0, Ordering::SeqCst);
        q.flushing = true;
        q.depth += 1;
    }
    for a in &moved[..n] {
        // SAFETY: host call (queue_apc to the calling thread through the wineserver).
        unsafe { (ahst.queue_srv)(a.func, a.args[0], a.args[1], a.args[2]) };
    }
    let g = Guard::new();
    g.t(me).apc.flushing = false;
    ENTER_SLEEP
}

/// After a `server_select` that `enter` answered with `ENTER_SLEEP`.
pub fn leave() {
    let me = current();
    let g = Guard::new();
    let q = &mut g.t(me).apc;
    q.depth = q.depth.saturating_sub(1);
}

/// Counters: queued here, queued through the server, taken from the ring, checks answered
/// without a request.
pub fn stats() -> [u64; 4] {
    [
        STAT_LOCAL.load(Ordering::Relaxed),
        STAT_SERVER.load(Ordering::Relaxed),
        STAT_TAKEN.load(Ordering::Relaxed),
        STAT_NOREQ.load(Ordering::Relaxed),
    ]
}
