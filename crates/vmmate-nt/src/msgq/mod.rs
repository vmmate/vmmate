// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The in-process message queue (docs/designs/inproc-msgqueue-afd.md §5, block B; as built: §5d).
//!
//! A thread's posted messages from threads of its own process, and its own timers, live in the
//! process. Sent messages, hardware input, paint, hotkeys, WM_QUIT, DDE, Wine's internal messages and
//! everything from other processes stay on the wineserver, which also owns the switch and the shm
//! object. A post that cannot land here goes to the server, which is always right.
//!
//! [`area`]: the lock-free protocol on shared memory. [`timers`]: the timer table. [`srv`]: the
//! server's side. This file: the owner's per-thread state and the entry points for win32u.
//!
//! **Order.** `srv_posted` (the server's count, on the area's server line) sends every new post
//! to the server while its list has messages, so a local message is never younger than a
//! server message: retrieval takes local first and needs no merge. A peek with a local match that
//! has a server reason to ask (a sent message, driver messages, changed bits to clear, kept
//! requests) asks with `internal = 2` (§5d A7), which never answers with a posted message.
//!
//! **Bits.** See `area.rs`: post bits are derived from the stacks. [`vmm_nt_msgq_peek_begin`]
//! drains before it clears, so an arrival is either drained and cleared with this peek, or still
//! on `top` and reported as changed by the next look.
//!
//! **Switches.** On by default (DF3, [`crate::config::DEFAULT_ON`]); `VMMATE_NT_OFF=msgq` in the
//! wineserver's environment turns the server side off (`vmm_msgq_area` fails and the process never
//! asks again); `VMMATE_NT_OFF=msgq` in the process;
//! `VMMATE_NT_VERIFY=msgq`: shadow verify (§5d A10). `VMMATE_NT_MSGQ_STATS=1`: a line at exit.
//!
//! Nothing here allocates or can panic on process-written data: every index from shared memory
//! is bounded. Each thread's private state is a static slot of [`PRIVS`], all zero bytes until
//! [`vmm_nt_msgq_bind`], so it is bss and an untouched slot costs neither file nor memory.

pub mod area;
pub mod hit;
#[cfg(all(test, loom))]
mod loom_tests;
pub mod srv;
#[cfg(all(test, not(loom)))]
mod tests;
pub mod timers;

use crate::stats::pseudo;
use crate::sync::{Guard, host, os};
use area::{AREA_SIZE, Area, CARRY_CLEAR, Deque, Msg, QS_POST, Refused};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use srv::{AREAS, DIR_OFF, HDR_SIZE, MAGIC, dir_slot};
use timers::Table;

pub const QS_TIMER: u32 = 0x0010;
const WM_QUIT: u32 = 0x0012;
const WM_HOTKEY: u32 = 0x0312;
const WM_DDE_FIRST: u32 = 0x03e0;
const WM_DDE_LAST: u32 = 0x03e8;

/// [`Check`]'s answers.
pub const CHECK_NO: u32 = 0;
pub const CHECK_MATCH: u32 = 1;
pub const CHECK_GONE: u32 = 2;

/// win32u's window test, called outside every lock: `CHECK_GONE` when window `msg_win` no longer
/// exists; otherwise, when `filter_win` is a window and not `msg_win`, whether `msg_win` is its
/// child (`CHECK_MATCH`) or not (`CHECK_NO`); otherwise `CHECK_MATCH`.
pub type Check = unsafe extern "C" fn(filter_win: u32, msg_win: u32) -> u32;

/// The [`Check`] win32u passes to the peek, the queue bits and the timers (one function for the
/// process). The answers win32u asks for without one ([`vmm_nt_msgq_signaled`],
/// [`vmm_nt_msgq_wait`], [`vmm_nt_msgq_detach`]) drop gone windows' messages with it first; before
/// the process's first peek, queue-bits or timer call they look at the queue as it stands.
static CHECK: AtomicUsize = AtomicUsize::new(0);

fn keep_check(check: Check) {
    CHECK.store(check as usize, Ordering::Relaxed);
}

fn kept_check() -> Option<Check> {
    let f = CHECK.load(Ordering::Relaxed);
    // SAFETY: only keep_check stores here, and only a Check.
    (f != 0).then(|| unsafe { core::mem::transmute::<usize, Check>(f) })
}

/// What a post may not carry here, because the server does more with it than queue it: Wine's
/// internal messages; WM_HOTKEY (QS_HOTKEY, `hotkey_count`); DDE (packing); WM_QUIT (a posted one
/// survives its window's destruction as the queue's quit flag, `queue_cleanup_window`).
#[inline]
pub const fn eligible(msg: u32) -> bool {
    msg & 0x8000_0000 == 0
        && msg != WM_HOTKEY
        && msg != WM_QUIT
        && !(msg >= WM_DDE_FIRST && msg <= WM_DDE_LAST)
}

/// What only the owner thread touches.
struct Own {
    deque: Deque,
    /// The position [`vmm_nt_msgq_peek`] found.
    found: i32,
    /// The changed bits [`vmm_nt_msgq_peek_begin`] cleared, which a peek on a gone window gives back.
    cleared: u32,
}

/// One thread's private state: `own` for the owner alone, `timers` under the dispatcher lock (§5d
/// A8), the rest atomic.
struct Priv {
    r#gen: AtomicU32,
    own: UnsafeCell<Own>,
    timers: UnsafeCell<Table>,
    /// `timers.next_due()`, for the peek's lock-free look.
    next_due: AtomicU64,
    /// `timers.next_unnotified()`, for the wait's deadline.
    next_wake: AtomicU64,
    /// QS_TIMER when its changed bit is up. Atomic: another thread's KillTimer can clear it.
    tchanged: AtomicU32,
    /// QS_TIMER when an expired timer exists, as of the last poll under the lock.
    twake: AtomicU32,
    /// The sleeping owner's msync word: `address:48 | gen:16`. The address comes from
    /// `Host::tid_atomic`, and lives here rather than in the shared object so that a scribbled
    /// area cannot make a poster store through it. It stays valid after the thread is gone (msync's
    /// map lives as long as the process): at worst a spurious wake of a word nobody sleeps on.
    word: AtomicU64,
}

const WORD_ADDR: u64 = (1 << 48) - 1;

impl Priv {
    /// All zero bytes: see the module's doc. Nothing reads a slot before [`vmm_nt_msgq_bind`] gives
    /// it a generation other than 0 and resets every field.
    const fn zeroed() -> Priv {
        Priv {
            r#gen: AtomicU32::new(0),
            own: UnsafeCell::new(Own {
                deque: Deque::new(),
                found: 0,
                cleared: 0,
            }),
            timers: UnsafeCell::new(Table::zeroed()),
            next_due: AtomicU64::new(0),
            next_wake: AtomicU64::new(0),
            tchanged: AtomicU32::new(0),
            twake: AtomicU32::new(0),
            word: AtomicU64::new(0),
        }
    }

    /// The owner: `word` is what a poster of this generation wakes. A reaped thread that comes here
    /// late leaves the next owner's word alone (generations only grow).
    fn set_word(&self, word: usize, r#gen: u16) {
        let new = word as u64 & WORD_ADDR | (r#gen as u64) << 48;
        let mut cur = self.word.load(Ordering::Relaxed);
        while cur != new && (cur >> 48) as u16 <= r#gen {
            match self
                .word
                .compare_exchange_weak(cur, new, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(c) => cur = c,
            }
        }
    }

    /// Wakes the sleeping owner of generation `r#gen`, if that is whose word this is.
    fn wake(&self, r#gen: u16) {
        let w = self.word.load(Ordering::Acquire);
        if w & WORD_ADDR == 0 || (w >> 48) as u16 != r#gen {
            return;
        }
        // SAFETY: only an owner stores this address, from Host::tid_atomic (msync's map, kept for the
        // process's life), and this slot is process-private.
        let w = unsafe { host::word_at((w & WORD_ADDR) as usize) };
        w.store(0, Ordering::Release);
        os::wake_all(w, true);
    }

    /// The owner's part. Only the owner thread calls this (through [`current`]), one use at a time.
    #[inline]
    #[allow(clippy::mut_from_ref, reason = "owner-thread state; see Slot's Sync")]
    fn own(&self) -> &mut Own {
        // SAFETY: only the area's owner reaches this, and no reference outlives its entry point.
        unsafe { &mut *self.own.get() }
    }

    /// The timer table; the guard proves the lock is held.
    #[inline]
    #[allow(
        clippy::mut_from_ref,
        reason = "`_g` proves the dispatcher lock is held"
    )]
    fn t(&self, _g: &Guard) -> &mut Table {
        // SAFETY: under the dispatcher lock, which nothing inside calls back into.
        unsafe { &mut *self.timers.get() }
    }

    /// Under the lock: polls the table and publishes what the lock-free readers use.
    fn timers_changed(&self, g: &Guard, now: u64) {
        let t = self.t(g);
        let (any, new) = t.poll(now);
        self.next_due.store(t.next_due(), Ordering::Release);
        self.next_wake.store(t.next_unnotified(), Ordering::Release);
        self.twake
            .store(if any { QS_TIMER } else { 0 }, Ordering::Relaxed);
        if new {
            self.tchanged.store(QS_TIMER, Ordering::Relaxed);
        } else if !any {
            // the server's clear_queue_bits( QS_TIMER ) with no expired timer left takes both
            self.tchanged.store(0, Ordering::Relaxed);
        }
    }
}

#[repr(align(128))]
struct Slot(UnsafeCell<Priv>);
// SAFETY: see Priv: the owner thread alone touches `own`, the dispatcher lock guards `timers`, the
// rest is atomic.
unsafe impl Sync for Slot {}

impl Slot {
    #[inline]
    fn get(&self) -> &Priv {
        // SAFETY: a shared reference to the struct itself; its fields say who may touch what.
        unsafe { &*self.0.get() }
    }
}

static PRIVS: [Slot; AREAS] = [const { Slot(UnsafeCell::new(Priv::zeroed())) }; AREAS];

/// The process's mapping of the object (NULL until attached).
static MAP: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
/// 0 not asked yet, 1 asking, 2 attached, 3 no table for this process's life.
static TSTATE: AtomicU32 = AtomicU32::new(0);
/// 0 undecided, else 1 + mode.
static MODE: AtomicU32 = AtomicU32::new(0);
static KEY: AtomicUsize = AtomicUsize::new(0);

pub const MODE_OFF: u32 = 0;
pub const MODE_ON: u32 = 1;
pub const MODE_VERIFY: u32 = 2;

/// [`vmm_nt_msgq_state`]'s answers.
pub const STATE_ASK: u32 = 0;
pub const STATE_ACTIVE: u32 = 1;
pub const STATE_OFF: u32 = 2;

/// The thread's TLS value: 0 not asked, this when it has no area, else `index + 1 | gen << 16`.
const TLS_OFF: usize = 1 << 40;

/// The TLS key; `None` when the process has none left, and then no thread uses the local queue.
fn key() -> Option<libc::pthread_key_t> {
    let k = KEY.load(Ordering::Acquire);
    if k != 0 {
        return Some((k - 1) as libc::pthread_key_t);
    }
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: plain libc call. No destructor: the slot is static, and a thread's queue ends in
    // the server, which audits its area.
    if unsafe { libc::pthread_key_create(&mut key, None) } != 0 {
        return None;
    }
    match KEY.compare_exchange(0, key as usize + 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(key),
        Err(other) => {
            // SAFETY: our unused key.
            unsafe { libc::pthread_key_delete(key) };
            Some((other - 1) as libc::pthread_key_t)
        }
    }
}

#[inline]
fn tls() -> usize {
    // SAFETY: a key from pthread_key_create.
    key().map_or(TLS_OFF, |k| unsafe {
        libc::pthread_getspecific(k) as usize
    })
}

fn set_tls(v: usize) {
    if let Some(k) = key() {
        // SAFETY: a key from pthread_key_create; the value is never dereferenced.
        unsafe { libc::pthread_setspecific(k, v as *const libc::c_void) };
    }
}

#[inline]
fn area_at(map: *mut u8, i: usize) -> &'static Area {
    // SAFETY: i < AREAS, map is the process's mapping of srv::SIZE, kept for the process's life.
    unsafe { &*(map.add(HDR_SIZE + i * AREA_SIZE) as *const Area) }
}

/// The calling thread's area and private state, when it has them and they are still its own: a
/// thread the server reaped and replaced sees another generation and stops here.
#[inline]
fn current() -> Option<(&'static Area, &'static Priv, u16)> {
    let v = tls();
    if v == 0 || v == TLS_OFF {
        return None;
    }
    let i = (v & 0xffff) - 1;
    let r#gen = (v >> 16) as u16;
    let map = MAP.load(Ordering::Acquire);
    let p = PRIVS.get(i)?.get();
    if map.is_null() || p.r#gen.load(Ordering::Acquire) != r#gen as u32 {
        return None;
    }
    Some((area_at(map, i), p, r#gen))
}

/// `(area, index, generation)` of thread `tid`, from the server-written directory.
#[inline]
fn lookup(tid: u32) -> Option<(&'static Area, usize, u16)> {
    let map = MAP.load(Ordering::Acquire);
    if map.is_null() {
        return None;
    }
    // SAFETY: dir_slot masks to DIR entries inside the header page; aligned 8.
    let e = unsafe {
        AtomicU64::from_ptr((map.add(DIR_OFF) as *mut u64).add(dir_slot(tid)))
            .load(Ordering::Acquire)
    };
    if e == 0 || e as u32 != tid {
        return None;
    }
    let i = (e >> 32) as u16 as usize;
    if i >= AREAS {
        return None;
    }
    Some((area_at(map, i), i, (e >> 48) as u16))
}

fn count(k: u32) {
    crate::qstat::add(k, 1);
}

extern "C" fn print_stats() {
    crate::qstat::print_range(b"msgq", pseudo::MSGQ_FIRST, pseudo::MSGQ_END);
    crate::qstat::print_range(b"hitcache", pseudo::HIT_FIRST, pseudo::HIT_END);
}

/// The process's mode: 0 off (`VMMATE_NT_OFF=msgq`, `VMMATE_NT=0`), 1 on, 2 verify
/// (`VMMATE_NT_VERIFY=msgq`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_mode() -> u32 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m - 1;
    }
    let c = crate::config();
    let fam = crate::family::Family::Wait;
    let m = if !c.routes_to_rust(b"msgq", fam) {
        MODE_OFF
    } else if c.verifies(b"msgq", fam) {
        MODE_VERIFY
    } else {
        MODE_ON
    };
    MODE.store(m + 1, Ordering::Relaxed);
    if m != MODE_OFF && crate::qstat::env_is(b"VMMATE_NT_MSGQ_STATS\0", b"1") {
        // SAFETY: registering a plain extern "C" function.
        unsafe { libc::atexit(print_stats) };
    }
    m
}

/// Whether the calling thread uses the local queue: `STATE_ASK` means it should attach now.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_state() -> u32 {
    if vmm_nt_msgq_mode() == MODE_OFF || TSTATE.load(Ordering::Acquire) == 3 {
        return STATE_OFF;
    }
    match tls() {
        0 => STATE_ASK,
        TLS_OFF => STATE_OFF,
        _ => STATE_ACTIVE,
    }
}

/// 1 when the caller should ask the server for the object now (it is the only asker), 0 when it is
/// attached, -1 when there is none (no table, or another thread is asking: stay on the server
/// path for now and ask later).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_table_begin() -> i32 {
    match TSTATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 1,
        Err(2) => 0,
        Err(_) => -1,
    }
}

/// Ends the ask: `map` is the process's mapping, or NULL (no table for this process's life).
/// Returns 1 when attached; on 0 the caller unmaps `map`.
///
/// # Safety
/// `map` is NULL or a shared mapping of `srv::SIZE` bytes, kept for the process's life on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_table_end(map: *mut u8) -> i32 {
    let ok = !map.is_null() && {
        let h = map as *const AtomicU32;
        // SAFETY: caller contract: the header is in the mapping.
        unsafe {
            (*h).load(Ordering::Acquire) == MAGIC
                && (*h.add(1)).load(Ordering::Relaxed) == AREAS as u32
                && (*h.add(2)).load(Ordering::Relaxed) == srv::DIR as u32
        }
    };
    if ok {
        MAP.store(map, Ordering::Release);
        TSTATE.store(2, Ordering::Release);
    } else {
        TSTATE.store(3, Ordering::Release);
    }
    ok as i32
}

/// The server's answer for the calling thread: its area, or `idx` -1 (no area: server path for
/// this thread's life). K3's msync is required: the wait path sleeps on its word.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_bind(idx: i32, r#gen: u32) {
    let usable = idx >= 0
        && (idx as usize) < AREAS
        && r#gen != 0
        && r#gen <= u16::MAX as u32
        && host::get().is_some_and(|h| h.msync != 0)
        && !MAP.load(Ordering::Acquire).is_null();
    if !usable {
        set_tls(TLS_OFF);
        return;
    }
    let i = idx as usize;
    {
        let g = Guard::new();
        let p = PRIVS[i].get();
        // SAFETY: the server gave this area to this thread, so `own` is this thread's now.
        unsafe {
            *p.own.get() = Own {
                deque: Deque::new(),
                found: -1,
                cleared: 0,
            }
        };
        p.t(&g).clear();
        p.next_due.store(u64::MAX, Ordering::Release);
        p.next_wake.store(u64::MAX, Ordering::Release);
        p.tchanged.store(0, Ordering::Relaxed);
        p.twake.store(0, Ordering::Relaxed);
        p.word.store(0, Ordering::Relaxed);
        p.r#gen.store(r#gen, Ordering::Release);
    }
    set_tls((i + 1) | (r#gen as usize) << 16);
}

/// Whether a post of `msg` to thread `tid` may land locally. A cheap look before the post's own work
/// (flush, cursor), so a process with the server's switch off does none of it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_can_post(tid: u32, msg: u32) -> i32 {
    if !eligible(msg) {
        return 0;
    }
    let found = lookup(tid).is_some();
    if !found {
        count(pseudo::MSGQ_POST_NOAREA);
    }
    found as i32
}

/// Posts to thread `tid` if it can land locally. 1: posted (a sleeping owner is awake). 0: the
/// caller sends it to the server.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_post(
    tid: u32,
    poster: u32,
    win: u32,
    msg: u32,
    wparam: u64,
    lparam: u64,
    time: u32,
    x: i32,
    y: i32,
) -> i32 {
    if !eligible(msg) {
        return 0;
    }
    let Some((a, i, r#gen)) = lookup(tid) else {
        count(pseudo::MSGQ_POST_NOAREA);
        return 0;
    };
    let m = Msg {
        win,
        msg,
        wparam,
        lparam,
        time,
        x,
        y,
        poster,
    };
    match a.post(r#gen, &m, tid == poster) {
        Ok(sleeping) => {
            count(pseudo::MSGQ_POST);
            if sleeping {
                count(pseudo::MSGQ_WAKE);
                PRIVS[i].get().wake(r#gen);
            }
            1
        }
        Err(Refused::SrvPosted) => {
            count(pseudo::MSGQ_POST_SRVPOSTED);
            0
        }
        Err(Refused::Full) => {
            count(pseudo::MSGQ_POST_FULL);
            0
        }
        Err(Refused::Stale) => {
            count(pseudo::MSGQ_POST_STALE);
            0
        }
    }
}

/// Polls the timer table when an expiry may have come. Lock-free when not.
fn poll_timers(p: &Priv) {
    let now = os::now();
    if now >= p.next_due.load(Ordering::Acquire) {
        let g = Guard::new();
        p.timers_changed(&g, now);
    }
}

/// Every peek that may look at posted messages or timers starts here: stamps the access time,
/// drains, then clears the changed bits the filter covers. `clear` is the peek's clear bits.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_peek_begin(clear: u32, access_time: u64) {
    let Some((a, p, r#gen)) = current() else {
        return;
    };
    a.note_access(access_time);
    let carried = p.own().deque.begin_carry(a, r#gen);
    p.own().deque.drain(a, r#gen);
    p.own().deque.finish_carry(a, r#gen, carried);
    poll_timers(p);
    let own = p.own();
    own.cleared = own.deque.changed & clear;
    own.deque.changed &= !clear;
    if clear & QS_TIMER != 0 {
        own.cleared |= p.tchanged.swap(0, Ordering::Relaxed);
    }
}

/// The first local message the filter matches, in `out`: 1, or 0 with none. Messages of windows
/// that are gone are dropped here (rule 13). The server's own filter: `win` 0 takes all, -1 or 1
/// only thread messages, else that window or its children. A filter window that is gone matches
/// nothing and gives back the changed bits [`vmm_nt_msgq_peek_begin`] cleared: the server's
/// get_message fails it with ERROR_INVALID_WINDOW_HANDLE before it clears any (diff-fuzz msgq seed 4,
/// regress 5 and 6).
///
/// # Safety
/// `out` is writable; `check` is callable. The owner thread calls it right after
/// [`vmm_nt_msgq_peek_begin`], with no other entry point in between, as win32u's peek_message does.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_peek(
    win: u32,
    first: u32,
    last: u32,
    check: Check,
    out: *mut Msg,
) -> i32 {
    let Some((a, p, r#gen)) = current() else {
        return 0;
    };
    keep_check(check);
    // SAFETY: caller contract; runs outside every lock.
    if win != 0 && win != u32::MAX && win != 1 && unsafe { check(win, win) } == CHECK_GONE {
        let own = p.own();
        own.deque.changed |= own.cleared & QS_POST;
        if own.cleared & QS_TIMER != 0 {
            // another thread's KillTimer may have run timers_changed since the clear
            let _g = Guard::new();
            if p.twake.load(Ordering::Relaxed) & QS_TIMER != 0 {
                p.tchanged.fetch_or(QS_TIMER, Ordering::Relaxed);
            }
        }
        own.cleared = 0;
        own.found = -1;
        return 0;
    }
    p.own().cleared = 0;
    let mut pos = 0;
    while let Some(m) = p.own().deque.at(a, pos) {
        if m.win != 0 {
            // SAFETY: caller contract; runs outside every lock.
            match unsafe { check(win, m.win) } {
                CHECK_GONE => {
                    count(pseudo::MSGQ_DROP_GONE);
                    p.own().deque.remove(a, r#gen, pos);
                    continue;
                }
                CHECK_MATCH if win != u32::MAX && win != 1 && m.msg >= first && m.msg <= last => {
                    return found(p, pos, m, out);
                }
                _ => {}
            }
        } else if (win == 0 || win == u32::MAX || win == 1) && m.msg >= first && m.msg <= last {
            return found(p, pos, m, out);
        }
        pos += 1;
    }
    p.own().found = -1;
    if p.own().deque.is_empty() {
        settle_empty(a, p, r#gen);
    }
    0
}

fn found(p: &Priv, pos: usize, m: Msg, out: *mut Msg) -> i32 {
    p.own().found = pos as i32;
    // SAFETY: caller contract of vmm_nt_msgq_peek.
    unsafe { out.write(m) };
    1
}

/// The local list is empty: when the server's is too, the whole posted list is, so
/// `clear_queue_bits( QS_POSTMESSAGE|QS_ALLPOSTMESSAGE )` applies: both words, unless a post came
/// since (it is on `top` and reads as changed anyway). While the server holds posts (or WM_QUIT,
/// once its glue counts it in `srv_posted`), Wine's one list is not empty and keeps the changed bit
/// a local post set (BP4c msgq seed 74: a post, then its window destroyed, with WM_QUIT or a DDE
/// message still on the server). Called again at every look, so a server list that empties later
/// settles here then, as the one list would have when it emptied.
fn settle_empty(a: &Area, p: &Priv, r#gen: u16) {
    p.own().deque.settle_empty(a, r#gen);
}

/// Removes the message [`vmm_nt_msgq_peek`] found last (PM_REMOVE), and counts a local answer.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_commit(remove: i32) {
    count(pseudo::MSGQ_PEEK);
    let Some((a, p, r#gen)) = current() else {
        return;
    };
    let at = p.own().found;
    if remove != 0 && at >= 0 {
        p.own().deque.remove(a, r#gen, at as usize);
        if p.own().deque.is_empty() {
            settle_empty(a, p, r#gen);
        }
    }
    p.own().found = -1;
}

/// Counts a peek that had a local match but asked the server first.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_note_server_first() {
    count(pseudo::MSGQ_SERVER_FIRST);
}

/// An expired local timer the filter matches, as a posted message in `out` (`time`, `x`, `y` are the
/// caller's): 1, or 0 with none. A timer of a window that is gone is removed (rule 13).
///
/// # Safety
/// `out` is writable; `check` is callable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_timer(
    win: u32,
    first: u32,
    last: u32,
    remove: i32,
    check: Check,
    out: *mut Msg,
) -> i32 {
    let Some((_, p, _)) = current() else {
        return 0;
    };
    keep_check(check);
    loop {
        let now = os::now();
        if now < p.next_due.load(Ordering::Acquire) {
            return 0;
        }
        let f = {
            let g = Guard::new();
            let Some(f) = p.t(&g).find(win, first, last, false, now) else {
                return 0;
            };
            f
        };
        // SAFETY: caller contract; outside the lock.
        if f.win != 0 && unsafe { check(0, f.win) } == CHECK_GONE {
            let g = Guard::new();
            p.t(&g).kill(f.win, f.msg, f.id);
            p.timers_changed(&g, now);
            continue;
        }
        if remove != 0 {
            let g = Guard::new();
            // by key: another thread may have changed it since, then it is simply not here
            p.t(&g).restart(f.win, f.msg, f.id, now);
            p.timers_changed(&g, now);
        }
        count(pseudo::MSGQ_TIMER_FIRED);
        let m = Msg {
            win: f.win,
            msg: f.msg,
            wparam: f.id,
            lparam: f.lparam,
            ..Msg::default()
        };
        // SAFETY: caller contract.
        unsafe { out.write(m) };
        return 1;
    }
}

/// `set_win_timer` for the calling thread's own window or a thread timer. 1 with the id in `out`;
/// 0: the server takes it (no area, the server has timers for this queue, or the table is full).
///
/// # Safety
/// `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_set_timer(
    win: u32,
    msg: u32,
    id: u64,
    rate_ms: u32,
    lparam: u64,
    out: *mut u64,
) -> i32 {
    let Some((a, p, r#gen)) = current() else {
        return 0;
    };
    let now = os::now();
    let rate = os::ticks_from_100ns(rate_ms as u64 * 10_000);
    let g = Guard::new();
    // a detached queue is all on the server, timers included
    if a.closed(r#gen) || (a.srv_timers() != 0 && !p.t(&g).has(win, msg, id)) {
        return 0;
    }
    let Some(got) = p.t(&g).set(win, msg, id, lparam, rate, now) else {
        return 0;
    };
    p.timers_changed(&g, now);
    count(pseudo::MSGQ_TIMER_SET);
    // SAFETY: caller contract.
    unsafe { out.write(got) };
    1
}

/// Thread `i`'s private state, if it still belongs to that generation (stored under the same lock
/// in [`vmm_nt_msgq_bind`]).
fn priv_of(_g: &Guard, i: usize, r#gen: u16) -> Option<&'static Priv> {
    let p = PRIVS.get(i)?.get();
    (p.r#gen.load(Ordering::Relaxed) == r#gen as u32).then_some(p)
}

/// `kill_win_timer`: 1 when thread `tid`'s table held the key (the kill is done); 0: ask the server.
/// Any thread of the process may call it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_kill_timer(tid: u32, win: u32, msg: u32, id: u64) -> i32 {
    let Some((_, i, r#gen)) = lookup(tid) else {
        return 0;
    };
    let g = Guard::new();
    let Some(p) = priv_of(&g, i, r#gen) else {
        return 0;
    };
    if !p.t(&g).kill(win, msg, id) {
        return 0;
    }
    p.timers_changed(&g, os::now());
    1
}

/// Another thread's SetTimer on a window of thread `tid`: 1 when that thread's table held the key
/// and took the new period (rule 14); 0: the server takes it. Wakes the owner, whose wait
/// deadline may be later than the new expiry.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_update_timer(
    tid: u32,
    win: u32,
    msg: u32,
    id: u64,
    rate_ms: u32,
    lparam: u64,
) -> i32 {
    let Some((a, i, r#gen)) = lookup(tid) else {
        return 0;
    };
    let now = os::now();
    let rate = os::ticks_from_100ns(rate_ms as u64 * 10_000);
    {
        let g = Guard::new();
        let Some(p) = priv_of(&g, i, r#gen) else {
            return 0;
        };
        if !p.t(&g).update(win, msg, id, lparam, rate, now) {
            return 0;
        }
        p.timers_changed(&g, now);
    }
    if a.waiter_for_timer(r#gen) {
        PRIVS[i].get().wake(r#gen);
    }
    1
}

/// The local queue's wake and changed bits (rule 5, GetQueueStatus), then clears `clear` from
/// the changed bits. Drops messages of windows that are gone first, as the server did when
/// they went.
///
/// # Safety
/// `wake_bits` and `changed_bits` are writable; `check` is callable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_bits(
    clear: u32,
    check: Check,
    wake_bits: *mut u32,
    changed_bits: *mut u32,
) {
    let (mut w, mut c) = (0, 0);
    if let Some((a, p, r#gen)) = current() {
        keep_check(check);
        let carried = p.own().deque.begin_carry(a, r#gen);
        drop_gone(a, p, r#gen, check);
        p.own().deque.finish_carry(a, r#gen, carried);
        poll_timers(p);
        if !p.own().deque.is_empty() {
            w |= QS_POST;
        }
        w |= p.twake.load(Ordering::Relaxed);
        c = p.own().deque.changed | p.tchanged.load(Ordering::Relaxed);
        p.own().deque.changed &= !clear;
        if clear & QS_TIMER != 0 {
            p.tchanged.store(0, Ordering::Relaxed);
        }
    }
    // SAFETY: caller contract.
    unsafe {
        wake_bits.write(w);
        changed_bits.write(c);
    }
}

/// Drains, then drops the messages of windows that are gone, as the server did when they went
/// (`queue_cleanup_window`); an empty list then settles the post bits (`clear_queue_bits`). The
/// owner thread, outside every lock: one `check` per message for a window, none on an empty list.
fn drop_gone(a: &Area, p: &Priv, r#gen: u16, check: Check) {
    p.own().deque.drain(a, r#gen);
    let mut pos = 0;
    while let Some(m) = p.own().deque.at(a, pos) {
        // SAFETY: Check's contract; outside every lock.
        if m.win != 0 && unsafe { check(0, m.win) } == CHECK_GONE {
            count(pseudo::MSGQ_DROP_GONE);
            p.own().deque.remove(a, r#gen, pos);
        } else {
            pos += 1;
        }
    }
    if p.own().deque.is_empty() {
        settle_empty(a, p, r#gen);
    }
}

/// [`drop_gone`] before an answer about posts, when there is a post to look at.
fn drop_gone_for(a: &Area, p: &Priv, r#gen: u16, masks: u32, check: Option<Check>) {
    if let Some(check) = check
        && masks & QS_POST != 0
        && (a.undrained(r#gen) || !p.own().deque.is_empty())
    {
        drop_gone(a, p, r#gen, check);
    }
}

/// Whether the local queue would end a wait with these masks (rule 5): the server's
/// `get_queue_status` for the local part. The owner thread only; with `check`, outside every lock,
/// gone windows' messages are dropped first.
fn signaled(
    a: &Area,
    p: &Priv,
    r#gen: u16,
    wake_mask: u32,
    changed_mask: u32,
    check: Option<Check>,
) -> bool {
    let posts = (wake_mask | changed_mask) & QS_POST != 0;
    let carried = if posts {
        p.own().deque.begin_carry(a, r#gen)
    } else {
        0
    };
    drop_gone_for(a, p, r#gen, wake_mask | changed_mask, check);
    if posts && a.undrained(r#gen) {
        p.own().deque.finish_carry(a, r#gen, carried);
        return true;
    }
    if p.own().deque.is_empty() {
        settle_empty(a, p, r#gen);
    }
    p.own().deque.finish_carry(a, r#gen, carried);
    let own = p.own();
    if wake_mask & QS_POST != 0 && !own.deque.is_empty() {
        return true;
    }
    if own.deque.changed & changed_mask != 0 {
        return true;
    }
    if (wake_mask | changed_mask) & QS_TIMER != 0 {
        if p.tchanged.load(Ordering::Relaxed) & changed_mask != 0 {
            return true;
        }
        let now = os::now();
        if now >= p.next_wake.load(Ordering::Acquire) {
            return true;
        }
        if wake_mask & QS_TIMER != 0 && now >= p.next_due.load(Ordering::Acquire) {
            return true;
        }
    }
    false
}

/// [`signaled`] for win32u: 1 when the local queue is signaled for these masks.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_signaled(wake_mask: u32, changed_mask: u32) -> i32 {
    current()
        .is_some_and(|(a, p, r#gen)| signaled(a, p, r#gen, wake_mask, changed_mask, kept_check()))
        as i32
}

/// A wait of the owner on its queue: what K3's `run` needs from this module (§5b.10).
#[derive(Clone, Copy)]
pub struct WaitFor {
    wake_mask: u32,
    changed_mask: u32,
    /// The timer deadline this sleep was planned with. An earlier one (another thread's SetTimer,
    /// [`vmm_nt_msgq_update_timer`]) ends the sleep, so the wait plans again.
    planned: u64,
}

impl WaitFor {
    /// Whether the wait is over for the local queue.
    pub fn wanted(&self) -> bool {
        current().is_some_and(|(a, p, r#gen)| {
            signaled(a, p, r#gen, self.wake_mask, self.changed_mask, None)
                || ((self.wake_mask | self.changed_mask) & QS_TIMER != 0
                    && p.next_wake.load(Ordering::Acquire) < self.planned)
        })
    }

    /// The owner is about to sleep on its msync word: a poster that sees this wakes `word`. The
    /// caller checks [`WaitFor::wanted`] after this and before sleeping.
    pub fn set_waiter(&self, word: usize) {
        if let Some((a, p, r#gen)) = current() {
            p.set_word(word, r#gen);
            a.set_waiter(r#gen, self.wake_mask | self.changed_mask);
        }
    }

    pub fn clear_waiter(&self) {
        if let Some((a, _, r#gen)) = current() {
            a.clear_waiter(r#gen);
        }
    }
}

/// `NtWaitForMultipleObjects` (wait-any) on `handles`, the queue's server handle last, ending too
/// when the local queue is signaled for the masks (then the answer is the queue handle's index,
/// as if it were signaled). `vmm_sync_wait`'s other answers; `VMM_FORWARD`: run Wine's wait, the
/// caller detaches first ([`vmm_nt_msgq_detach`]).
///
/// # Safety
/// `handles` is readable for `count`, `timeout` is NULL or readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_wait(
    count: u32,
    handles: *const u64,
    alertable: u32,
    timeout: *const i64,
    wake_mask: u32,
    changed_mask: u32,
) -> u32 {
    use crate::sync::MAXW;
    use crate::sync::status::{STATUS_INVALID_PARAMETER_1, STATUS_TIMEOUT, VMM_FORWARD};
    use crate::sync::wait::{self, Extra, Out};
    let n = count as usize;
    if n == 0 || n > MAXW {
        return STATUS_INVALID_PARAMETER_1;
    }
    if current().is_none() {
        return VMM_FORWARD;
    }
    let mut hs = [0u64; MAXW];
    // SAFETY: caller contract, n bounded above.
    unsafe { core::ptr::copy_nonoverlapping(handles, hs.as_mut_ptr(), n) };
    // SAFETY: caller contract.
    let deadline = os::deadline(unsafe { timeout.as_ref() }.copied());
    self::count(pseudo::MSGQ_WAIT);
    let check = kept_check();
    let timers = (wake_mask | changed_mask) & QS_TIMER != 0;
    loop {
        let Some((a, p, r#gen)) = current() else {
            return VMM_FORWARD;
        };
        let timer = if timers {
            p.next_wake.load(Ordering::Acquire)
        } else {
            u64::MAX
        };
        let until = match deadline {
            Some(d) => Some(d.min(timer)),
            None if timer != u64::MAX => Some(timer),
            None => None,
        };
        let w = WaitFor {
            wake_mask,
            changed_mask,
            planned: timer,
        };
        match wait::wait_until_ring(
            &hs[..n],
            false,
            alertable & 0xff != 0,
            until,
            Extra::Msgq(w),
        ) {
            Out::Done(VMM_FORWARD) | Out::Fwd(_) => return VMM_FORWARD,
            // the local queue, or a new timer deadline: plan again unless it is really signaled
            Out::Done(crate::sync::cring::RING_READY) => {
                if signaled(a, p, r#gen, wake_mask, changed_mask, check) {
                    return count - 1;
                }
            }
            Out::Done(STATUS_TIMEOUT) => {
                if signaled(a, p, r#gen, wake_mask, changed_mask, check) {
                    return count - 1;
                }
                if deadline.is_some_and(|d| d == 0 || os::now() >= d) {
                    return STATUS_TIMEOUT;
                }
            }
            Out::Done(r) => return r,
        }
    }
}

/// A timer [`vmm_nt_msgq_detach`] hands to the server.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetachTimer {
    pub win: u32,
    pub msg: u32,
    pub id: u64,
    pub lparam: u64,
    /// Time until it is due, in 100 ns units: 0 when it is due now.
    pub left: u64,
    pub rate_ms: u32,
    pub pad: u32,
}

/// Moves the whole local queue to the server for good: closes the area and hands over messages in
/// order (up to `max` in `out`, the count returned), timers (up to `tmax` in `tout`, their count in
/// `*tcount`; [`timers::MAX`] is enough) and the changed bits the server does not know (`*changed`).
/// The caller sends all of it (`vmm_msgq_detach`) before anything that needs the queue object to tell
/// the truth: `MWMO_WAITALL` or a wait K3 forwards (§5d A14). Later posts and timers go to the
/// server. The area stays bound, for the generation, until the queue goes away. Gone windows'
/// messages are dropped first ([`drop_gone`]): the server would drop them too, but not the changed
/// bits they raised.
///
/// # Safety
/// `out` is writable for `max` messages, `tout` for `tmax` timers; `tcount` and `changed` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_msgq_detach(
    out: *mut Msg,
    max: u32,
    tout: *mut DetachTimer,
    tmax: u32,
    tcount: *mut u32,
    changed: *mut u32,
) -> u32 {
    let (mut n, mut tn, mut bits) = (0usize, 0usize, 0u32);
    if let Some((a, p, r#gen)) = current() {
        a.close(r#gen);
        let carried = p.own().deque.begin_carry(a, r#gen);
        match kept_check() {
            Some(check) => drop_gone(a, p, r#gen, check),
            None => {
                p.own().deque.drain(a, r#gen);
                if p.own().deque.is_empty() {
                    settle_empty(a, p, r#gen);
                }
            }
        }
        p.own().deque.finish_carry(a, r#gen, carried);
        if max != 0 && !out.is_null() {
            // SAFETY: caller contract, `out` is writable for `max` messages.
            let dst = unsafe { core::slice::from_raw_parts_mut(out, max as usize) };
            n = p.own().deque.detach_into(a, r#gen, dst);
        }
        p.own().found = -1;
        bits = p.own().deque.changed;
        p.own().deque.changed = 0;
        // Re-check carry after the hand-over loop: when `n > 0`, `held` stayed non-zero so any
        // later settle in the IPC gap still carries for `vmm_msgq_srv_detach_changed`; when
        // `n == 0`, `held` is 0 and `CARRY_CLEAR` drops stale post bits before skipping or sending
        // the detach request.
        area::fence(Ordering::SeqCst);
        let late = a.take_carry(r#gen);
        if late & CARRY_CLEAR != 0 && n == 0 {
            bits &= !QS_POST;
        }
        let late_bits = (late & QS_POST as u16) as u32;
        if late_bits != 0 && (n > 0 || a.srv_posted() != 0) {
            bits |= late_bits;
        }
        let now = os::now();
        let g = Guard::new();
        while tn < tmax as usize {
            let Some(t) = p.t(&g).take(now) else {
                break;
            };
            // SAFETY: caller contract, tn < tmax.
            unsafe {
                tout.add(tn).write(DetachTimer {
                    win: t.win,
                    msg: t.msg,
                    id: t.id,
                    lparam: t.lparam,
                    left: os::ticks_to_100ns(t.left),
                    // back to what SetTimer asked: the conversion to ticks rounds
                    rate_ms: (os::ticks_to_100ns(t.rate).saturating_add(5_000) / 10_000).max(1)
                        as u32,
                    pad: 0,
                })
            };
            tn += 1;
        }
        bits |= p.tchanged.swap(0, Ordering::Relaxed);
        // the table is empty now: this also clears what the lock-free readers look at
        p.timers_changed(&g, now);
        drop(g);
        if n + tn != 0 {
            self::count(pseudo::MSGQ_DETACH);
        }
    }
    // SAFETY: caller contract.
    unsafe {
        tcount.write(tn as u32);
        changed.write(bits);
    }
    n as u32
}

/// Shadow verify (§5d A10): the server's verdict on a local answer.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_msgq_verified(same: i32) {
    count(if same != 0 {
        pseudo::MSGQ_VERIFY_OK
    } else {
        pseudo::MSGQ_VERIFY_DIFF
    });
}
