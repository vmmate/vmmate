//! In-process SuspendThread (docs/designs/k6-threads-signals.md §13, OPT-PLAT-RT item 1): a
//! doorbell for threads of this process that run in the emulator.
//!
//! Wine suspends a thread through the wineserver (request, SIGUSR1, context report, settle wait).
//! That server path is the authoritative default: local holds stay off
//! by default because unmirrored same-process aliases (index `>= 16384`) and cross-process handles
//! cannot observe or release them, and no post-server-success TBI lookup is attempted (different
//! rights, handle reuse races, unreachable remote state).
//!
//! Only with explicit case-sensitive diagnostic opt-in (`VMMATE_NT_ON=suspfast`; wildcards
//! `all`/`*`/`1` ignored, gated on `NtQueryInformationThread` installed without forced fallback),
//! same-process SuspendThread asks [`OPS`] instead:
//! - when off (default), `vmm_lsus_set_ops` returns 1, [`ACTIVE`] stays false, `stats_line()`
//!   emits no `lsus:` row, `safe_point` is unchanged, and no local hold ops are called (thread
//!   [`register`]/[`unregister`] and [`invalidate_thread`] still maintain [`REG`]);
//! - when explicitly enabled, the stopper adds one to the target's hold ([`Hold`]) and rings its
//!   doorbell (`CpuState::pending` byte 0 = 1, as a kick does), so the target leaves generated
//!   code at its next block-entry or back-edge poll; the run loop calls
//!   [`crate::suspend::safe_point`], which parks there ([`park_point`]) with the guest state in
//!   `CpuState`, and acknowledges with [`PARKED`];
//! - the stopper waits for the acknowledgement (spins, then sleeps on the hold word) up to the
//!   budget (`VMMATE_X86_SUSPFAST_US`, default 2000 µs). A target outside the emulator (native
//!   code, a system call, a wait) cannot park soon: the request is withdrawn at once and ntdll
//!   takes Wine's path, as after a timeout;
//! - Get/SetThreadContext of a parked thread read and write `CpuState` (the views the deferred
//!   delivery gives Wine, suspend.rs); ResumeThread drops one hold and wakes it at 0.
//!
//! No performance claim is made for the diagnostic path.
//!
//! A SIGUSR1 that reaches a parked thread (a suspension from another process, a system APC) is
//! deferred by the suspend handler as in generated code ([`Hold::note_server_request`]) and served
//! by the park loop with today's delivery, so the server's holds, debuggers and injectors work on
//! a thread held here. The thread runs only when both kinds of hold are released.
//!
//! The thread a stopper names is (TEB, serial): [`serial`] is handed out per registration of a
//! thread's state ([`register`]) and never reused, so a stale pair (the thread ended, its TEB
//! reused) names no thread. A registry slot is not released while a stopper uses it
//! ([`unregister`] waits for its users).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use vmmate_x86::state::{PENDING_CROSS, PENDING_KICK, PENDING_OWNED};

use crate::XtThread;

/// [`Hold`]: low 7 bits are the suspend count (`0..=127`), bit 7 is [`PARKED`] (set by the target
/// at a safe point, cleared by it once count is 0), and the high 56 bits are the cohort epoch
/// (wrapping-incremented atomically whenever count drops `1 -> 0` by release or withdrawal).
pub const PARKED: u64 = 1 << 7;
const COUNT_MASK: u64 = 0x7f;
const EPOCH_SHIFT: u32 = 8;
const EPOCH_MASK: u64 = (1u64 << 56) - 1;
/// The stopper spins this long before it sleeps on the hold word.
const SPIN: Duration = Duration::from_micros(20);
/// A parked thread looks for a server request at least this often (a SIGUSR1 wakes it sooner).
const PARK_POLL: Duration = Duration::from_millis(1);
const DEFAULT_BUDGET_US: u64 = 2000;
/// Windows' MAXIMUM_SUSPEND_COUNT: a hold past it is refused (STATUS_SUSPEND_COUNT_EXCEEDED).
pub const MAX_SUSPEND: u32 = 127;

const _: () = assert!((MAX_SUSPEND as u64) <= COUNT_MASK);
const _: () = assert!(PARKED & COUNT_MASK == 0);
const _: () = assert!((EPOCH_MASK << EPOCH_SHIFT) == !0xffu64);

#[inline]
const fn count_of(w: u64) -> u32 {
    (w & COUNT_MASK) as u32
}

#[inline]
const fn epoch_of(w: u64) -> u64 {
    w >> EPOCH_SHIFT
}

#[inline]
const fn next_epoch(e: u64) -> u64 {
    e.wrapping_add(1) & EPOCH_MASK
}

#[inline]
const fn pack(epoch: u64, parked: bool, count: u32) -> u64 {
    ((epoch & EPOCH_MASK) << EPOCH_SHIFT)
        | if parked { PARKED } else { 0 }
        | (count as u64 & COUNT_MASK)
}

/// Result of [`Hold::try_request`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Hold added: `(previous count, cohort epoch)` from the winning CAS.
    Ok(u32, u64),
    /// Another unacknowledged tentative hold is in flight (`PARKED == 0 && count > 0`); carries
    /// the observed hold word for `wait_on` without modifying the count.
    Contended(u64),
    /// Already held [`MAX_SUSPEND`] times.
    Maxed,
}

/// One thread's local holds: count (bits 0-6), [`PARKED`] (bit 7), and cohort epoch (bits 8-63)
/// in one word, which both sides also wait on; the mark of a server request deferred while it was
/// parked; and the context lock, which a context reader or writer takes around its access, and the
/// thread around serving a server request and around unparking, so a parked thread's CpuState has
/// one writer at a time.
pub struct Hold {
    word: AtomicU64,
    srv_req: AtomicBool,
    ctx: AtomicBool,
}

impl Default for Hold {
    fn default() -> Self {
        Self::new()
    }
}

impl Hold {
    pub const fn new() -> Hold {
        Hold {
            word: AtomicU64::new(0),
            srv_req: AtomicBool::new(false),
            ctx: AtomicBool::new(false),
        }
    }

    fn reset(&self) {
        self.word.store(0, Ordering::Relaxed);
        self.srv_req.store(false, Ordering::Relaxed);
        self.ctx.store(false, Ordering::Relaxed);
    }

    /// Context reader or writer: take the context lock without waiting. False: the thread is
    /// serving a server request or unparking (Wine's path).
    fn try_ctx(&self) -> bool {
        self.ctx
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// The thread: take the context lock (a reader or writer holds it only for a copy).
    fn lock_ctx(&self) {
        while !self.try_ctx() {
            std::hint::spin_loop();
        }
    }

    fn unlock_ctx(&self) {
        self.ctx.store(false, Ordering::Release);
    }

    pub fn count(&self) -> u32 {
        count_of(self.word.load(Ordering::Acquire))
    }

    /// Current local suspend count while parked: 0 when not parked (a tentative hold that has not
    /// been acknowledged may still withdraw and fall back to the server), and 0 immediately once
    /// the last release drops the count to 0 even before the target clears [`PARKED`].
    pub fn parked_count(&self) -> u32 {
        let v = self.word.load(Ordering::Acquire);
        if v & PARKED != 0 { count_of(v) } else { 0 }
    }

    /// Held and parked: its guest state is in its CpuState and it runs no guest code.
    pub fn parked(&self) -> bool {
        let v = self.word.load(Ordering::Acquire);
        v & PARKED != 0 && count_of(v) != 0
    }

    /// Stopper: add one hold, returning `(prev, epoch)` from the winning CAS. Enforces at most
    /// one unacknowledged tentative hold at a time (`Request::Contended(word)` when not parked and
    /// `count > 0`); parked holds nest up to [`MAX_SUSPEND`] (`Request::Maxed` past it).
    pub fn try_request(&self) -> Request {
        let mut v = self.word.load(Ordering::Acquire);
        loop {
            let c = count_of(v);
            if c >= MAX_SUSPEND {
                return Request::Maxed;
            }
            if v & PARKED == 0 && c > 0 {
                return Request::Contended(v);
            }
            let e = epoch_of(v);
            let next = pack(e, v & PARKED != 0, c + 1);
            match self
                .word
                .compare_exchange(v, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Request::Ok(c, e),
                Err(now) => v = now,
            }
        }
    }

    /// Stopper: wait until the thread is parked (or `epoch` has moved, meaning this hold was
    /// already released), at most `budget`, while `runnable` says it can reach a park point soon.
    /// True: parked or already released.
    pub fn wait_parked(&self, epoch: u64, budget: Duration, runnable: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        loop {
            let v = self.word.load(Ordering::Acquire);
            if epoch_of(v) != epoch || v & PARKED != 0 {
                return true;
            }
            if !runnable() {
                return false;
            }
            let el = start.elapsed();
            if el >= budget {
                return false;
            }
            if el < SPIN {
                std::hint::spin_loop();
                continue;
            }
            wait_on(&self.word, v, (budget - el).min(PARK_POLL));
        }
    }

    /// Stopper, after [`wait_parked`] failed: take its tentative hold back only if still in
    /// `epoch` and unacknowledged. False: either the thread parked in the meantime (the hold
    /// stays) or `epoch` already moved (a concurrent resumer released this hold, so the suspend
    /// counts as done and already resumed; the stopper must not fall back or debit a new cohort).
    pub fn withdraw(&self, epoch: u64) -> bool {
        let mut v = self.word.load(Ordering::Acquire);
        loop {
            if epoch_of(v) != epoch || v & PARKED != 0 {
                return false;
            }
            let c = count_of(v);
            if c == 0 {
                return false;
            }
            let next = if c == 1 {
                pack(next_epoch(epoch), false, 0)
            } else {
                pack(epoch, false, c - 1)
            };
            match self
                .word
                .compare_exchange(v, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if c == 1 {
                        wake_all(&self.word);
                    }
                    return true;
                }
                Err(now) => v = now,
            }
        }
    }

    /// Resumer: one hold less, the previous count; None: it holds none here (Wine's path). Can
    /// consume one unacknowledged tentative hold before park (`1 -> 0`). Dropping `1 -> 0`
    /// atomically advances the cohort epoch (wrapping) and wakes all waiters.
    pub fn release(&self) -> Option<u32> {
        let mut v = self.word.load(Ordering::Acquire);
        loop {
            let c = count_of(v);
            if c == 0 {
                return None;
            }
            let e = epoch_of(v);
            let parked = v & PARKED != 0;
            let next = if c == 1 {
                pack(next_epoch(e), parked, 0)
            } else {
                pack(e, parked, c - 1)
            };
            match self
                .word
                .compare_exchange(v, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if c == 1 {
                        wake_all(&self.word);
                    }
                    return Some(c);
                }
                Err(now) => v = now,
            }
        }
    }

    /// The target, at a safe point: stay parked while it is held, running `serve` for each server
    /// request deferred meanwhile (`serve` takes it with [`take_server_request`]). True: it parked.
    pub fn park(&self, mut serve: impl FnMut()) -> bool {
        let mut parked = false;
        loop {
            let v = self.word.load(Ordering::Acquire);
            if count_of(v) == 0 {
                if v & PARKED != 0 {
                    self.lock_ctx();
                    let r = self.word.compare_exchange(
                        v,
                        v & !PARKED,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                    self.unlock_ctx();
                    if r.is_err() {
                        continue;
                    }
                    wake_all(&self.word);
                }
                return parked;
            }
            if v & PARKED == 0 {
                if self
                    .word
                    .compare_exchange(v, v | PARKED, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    parked = true;
                    wake_all(&self.word);
                }
                continue;
            }
            if self.srv_req.load(Ordering::Acquire) {
                self.lock_ctx();
                serve();
                self.unlock_ctx();
                if !self.srv_req.load(Ordering::Acquire) {
                    continue;
                }
                // (still set: the signal is blocked here; again after the poll interval)
            }
            wait_on(&self.word, v, PARK_POLL);
        }
    }

    /// The suspend handler deferred a SIGUSR1 (a server suspension or system APC) on this thread.
    pub fn note_server_request(&self) {
        self.srv_req.store(true, Ordering::Release);
    }

    pub fn take_server_request(&self) -> bool {
        self.srv_req.swap(false, Ordering::AcqRel)
    }
}

#[cfg(target_os = "macos")]
fn wait_on(w: &AtomicU64, v: u64, d: Duration) {
    unsafe extern "C" {
        fn os_sync_wait_on_address_with_timeout(
            addr: *mut libc::c_void,
            value: u64,
            size: usize,
            flags: u32,
            clockid: u32,
            timeout_ns: u64,
        ) -> libc::c_int;
    }
    const OS_CLOCK_MACH_ABSOLUTE_TIME: u32 = 32;
    // SAFETY: an 8-byte aligned word that lives as long as the thread's registry slot (static).
    unsafe {
        os_sync_wait_on_address_with_timeout(
            w.as_ptr().cast(),
            v,
            8,
            0,
            OS_CLOCK_MACH_ABSOLUTE_TIME,
            (d.as_nanos() as u64).max(1),
        );
    }
}

#[cfg(target_os = "macos")]
fn wake_all(w: &AtomicU64) {
    unsafe extern "C" {
        fn os_sync_wake_by_address_all(
            addr: *mut libc::c_void,
            size: usize,
            flags: u32,
        ) -> libc::c_int;
    }
    // SAFETY: as wait_on (a wake of an address nobody waits on is a no-op).
    unsafe {
        os_sync_wake_by_address_all(w.as_ptr().cast(), 8, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn wait_on(w: &AtomicU64, v: u64, d: Duration) {
    let end = Instant::now() + d.min(Duration::from_micros(200));
    while w.load(Ordering::Acquire) == v && Instant::now() < end {
        std::thread::yield_now();
    }
}

#[cfg(not(target_os = "macos"))]
fn wake_all(_: &AtomicU64) {}

// ---------------------------------------------------------------- registry

const SLOTS: usize = 1024;
const SLOT_BITS: u32 = SLOTS.trailing_zeros();
/// A slot being filled or emptied (no TEB is 1).
const BUSY: u64 = 1;

/// One registered thread, on its own cache line (the hold word is written by other cores).
#[repr(C, align(128))]
struct Slot {
    teb: AtomicU64,
    /// The thread id its TEB carried at registration (ClientId.UniqueThread): a recycled TEB
    /// names another one before its new thread registers. A new thread that got both the dead
    /// thread's TEB and its id would match again; Wine's alloc_ptid reuses a freed id only once
    /// 256 are free, oldest first, so that takes about 256 thread exits and the exact pairing.
    tid: AtomicU64,
    serial: AtomicU64,
    t: AtomicUsize,
    users: AtomicU32,
    hold: Hold,
}

static REG: [Slot; SLOTS] = [const {
    Slot {
        teb: AtomicU64::new(0),
        tid: AtomicU64::new(0),
        serial: AtomicU64::new(0),
        t: AtomicUsize::new(0),
        users: AtomicU32::new(0),
        hold: Hold::new(),
    }
}; SLOTS];
static NEXT: AtomicU64 = AtomicU64::new(1);

/// A stopper's use of a registered thread: the slot is not emptied while it lives.
struct Use(usize);

impl Drop for Use {
    fn drop(&mut self) {
        REG[self.0].users.fetch_sub(1, Ordering::Release);
    }
}

impl Use {
    fn thread(&self) -> *mut XtThread {
        REG[self.0].t.load(Ordering::Acquire) as *mut XtThread
    }
    fn hold(&self) -> &'static Hold {
        &REG[self.0].hold
    }
}

/// Registers `t` (its TEB set) so that stoppers of this process find it; the slot number + 1
/// goes to `XtThread::lsus_slot`. Threads past the table's size are not registered (Wine's path).
pub fn register(t: *mut XtThread) {
    // SAFETY: a new thread's state, not yet visible to other threads.
    let (teb, tid, slot) = unsafe { ((*t).teb, crate::suspend::tid_of(&*t), &mut (*t).lsus_slot) };
    if *slot == 0 && tid != 0 {
        *slot = register_raw(t as usize, teb, tid);
    }
}

/// [`register`] of thread state `t` with TEB `teb` and thread id `tid`: its slot number + 1, 0
/// for none.
fn register_raw(t: usize, teb: u64, tid: u64) -> u32 {
    if teb <= BUSY {
        return 0;
    }
    // A TEB has one live thread: a slot still naming it belongs to a thread that was terminated
    // from another thread (its thread_term never ran), and it must not answer for this one, nor
    // hold a slot when the table is full.
    for old in REG.iter() {
        retire(old, teb);
    }
    for (i, s) in REG.iter().enumerate() {
        if s.teb
            .compare_exchange(0, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            continue;
        }
        s.hold.reset();
        s.t.store(t, Ordering::Relaxed);
        s.tid.store(tid, Ordering::Relaxed);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed) << SLOT_BITS | i as u64;
        s.serial.store(serial, Ordering::SeqCst);
        s.teb.store(teb, Ordering::Release);
        return i as u32 + 1;
    }
    0
}

/// Before `t` is freed: no stopper finds it any more, and the ones using it are done (a
/// stopper's use is bounded by its budget). A slot that a newer thread of the same TEB retired
/// (and maybe took) is left alone.
pub fn unregister(t: *mut XtThread) {
    // SAFETY: alive until the caller frees it.
    let slot = unsafe { std::mem::replace(&mut (*t).lsus_slot, 0) };
    if let Some(s) = (slot as usize).checked_sub(1).and_then(|i| REG.get(i))
        && s.t.load(Ordering::Acquire) == t as usize
    {
        unregister_raw(slot);
    }
}

/// Async-signal-safe (SIGQUIT, `suspend.rs`): invalidates any registry slot owned by opaque
/// thread pointer `t` by CAS-clearing its nonzero `serial` to 0. Does not dereference `t`,
/// block, wait, or take locks; `unregister` or `retire` on the next TEB reuse empties the slot.
pub fn invalidate_thread(t: usize) {
    if t == 0 {
        return;
    }
    for s in REG.iter() {
        let serial = s.serial.load(Ordering::Acquire);
        if serial != 0 && s.t.load(Ordering::Acquire) == t {
            let _ = s
                .serial
                .compare_exchange(serial, 0, Ordering::SeqCst, Ordering::Relaxed);
        }
    }
}

/// Empties slot `s` when it names `teb` (a stale registration of that TEB).
fn retire(s: &Slot, teb: u64) {
    if s.teb.load(Ordering::Relaxed) != teb
        || s.teb
            .compare_exchange(teb, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    RETIRED.fetch_add(1, Ordering::Relaxed);
    empty(s);
}

/// [`unregister`] of slot number + 1 `slot`.
fn unregister_raw(slot: u32) {
    let Some(s) = (slot as usize).checked_sub(1).and_then(|i| REG.get(i)) else {
        return;
    };
    empty(s);
}

/// No new stopper finds `s`; once its users are done it is free.
fn empty(s: &Slot) {
    s.serial.store(0, Ordering::SeqCst);
    while s.users.load(Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    s.t.store(0, Ordering::Relaxed);
    s.tid.store(0, Ordering::Relaxed);
    s.hold.reset();
    s.teb.store(0, Ordering::Release);
}

/// The registered thread (TEB, serial) names, kept registered while the result lives.
fn find(teb: u64, serial: u64) -> Option<Use> {
    let i = (serial & (SLOTS as u64 - 1)) as usize;
    let s = &REG[i];
    s.users.fetch_add(1, Ordering::SeqCst);
    let u = Use(i);
    (serial != 0
        && s.serial.load(Ordering::SeqCst) == serial
        && s.teb.load(Ordering::Acquire) == teb)
        .then_some(u)
}

/// The serial of the thread registered with `teb` that the TEB still names, 0 for none.
fn serial_of(teb: u64) -> u64 {
    if teb <= BUSY {
        return 0;
    }
    // ClientId.UniqueThread, read guarded: NtCreateThreadEx sets it before the thread runs
    crate::guestdump::r64(teb.wrapping_add(0x48)).map_or(0, |tid| serial_of_tid(teb, tid))
}

/// [`serial_of`] with the TEB's current thread id `tid`.
fn serial_of_tid(teb: u64, tid: u64) -> u64 {
    if teb <= BUSY || tid == 0 {
        return 0;
    }
    let mut best = 0u64;
    for s in REG.iter() {
        if s.teb.load(Ordering::Acquire) != teb {
            continue;
        }
        let serial = s.serial.load(Ordering::SeqCst);
        if serial == 0 {
            continue;
        }
        let Some(u) = find(teb, serial) else {
            continue;
        };
        if REG[u.0].tid.load(Ordering::Acquire) == tid && serial > best {
            best = serial;
        }
    }
    best
}

/// The hold of `t` (registered) for its own safe point.
fn own_hold(t: &XtThread) -> Option<&'static Hold> {
    (t.lsus_slot as usize)
        .checked_sub(1)
        .and_then(|i| REG.get(i))
        .map(|s| &s.hold)
}

// ---------------------------------------------------------------- the target's side

/// Set once a stopper used the local path in this process: from then on a doorbell alone does
/// not make the safe point deliver a SIGUSR1.
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// The suspend handler deferred a SIGUSR1 on `t` (its own thread; async-signal-safe).
pub fn note_server_request(t: &XtThread) {
    if let Some(h) = own_hold(t) {
        h.note_server_request();
    }
}

/// The safe point of `t` (its own thread) with the local path active: park while held, serving
/// server requests with `deliver`. True: a server request is left to deliver now.
pub fn park_point(t: *mut XtThread, deliver: impl Fn()) -> bool {
    // SAFETY: the calling thread's own state.
    let Some(h) = own_hold(unsafe { &*t }) else {
        return true;
    };
    loop {
        if h.park(|| {
            h.take_server_request();
            deliver();
        }) {
            PARKS.fetch_add(1, Ordering::Relaxed);
        }
        // the doorbell first, then the server's mark: a SIGUSR1 between the two sets both again
        // SAFETY: byte 0 of this thread's own pending word, as kick() writes it.
        unsafe { pending0(&raw mut (*t).cpu) }
            .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Relaxed)
            .ok();
        if h.take_server_request() {
            return true;
        }
        if h.count() == 0 {
            return false;
        }
    }
}

/// Byte 0 of `cpu`'s pending word (written by its thread, its handler and kicks).
///
/// # Safety
/// `cpu` is a live thread's state.
unsafe fn pending0<'a>(cpu: *mut vmmate_x86::CpuState) -> &'a std::sync::atomic::AtomicU8 {
    // SAFETY: the caller's contract; single-byte atomics, as CpuState::kick.
    unsafe { &*((&raw mut (*cpu).pending) as *const std::sync::atomic::AtomicU8) }
}

/// Ring `cpu`'s doorbell: byte 0 = 1 unless a suspension is already pending (1) or being
/// delivered (2); a kick's or a cross-process mark's work is done by the safe point too.
///
/// # Safety
/// `cpu` is a live thread's state.
unsafe fn ring(cpu: *mut vmmate_x86::CpuState) {
    // SAFETY: the caller's contract.
    let b = unsafe { pending0(cpu) };
    for from in [0, PENDING_KICK, PENDING_CROSS] {
        if b.compare_exchange(from, 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// Can `cpu`'s thread reach a park point soon: inside the emulator (generated code, or the
/// emulator's own code with the guest state in CpuState) and not held by the server at a safe
/// point (pending byte 0 = 2: its delivery waits for the server's resume)? Elsewhere (native
/// code, a system call, a wait) it does not.
fn emulating(cpu: &vmmate_x86::CpuState) -> bool {
    (cpu.pending_byte(1) != 0 || cpu.pending_byte(PENDING_OWNED) != 0) && cpu.pending_byte(0) != 2
}

// ---------------------------------------------------------------- operations (ntdll)

/// Local suspends, parks, withdrawals (target outside the emulator, timeout), contexts, and the
/// total and longest wait for an acknowledgement (ns) (`VMMATE_X86_STATS`).
pub static HELD: AtomicU64 = AtomicU64::new(0);
pub static PARKS: AtomicU64 = AtomicU64::new(0);
pub static WITHDRAWN_NATIVE: AtomicU64 = AtomicU64::new(0);
pub static WITHDRAWN_TIMEOUT: AtomicU64 = AtomicU64::new(0);
pub static CONTEXTS: AtomicU64 = AtomicU64::new(0);
pub static ACK_NS: AtomicU64 = AtomicU64::new(0);
pub static ACK_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// Stale registrations a new thread of the same TEB emptied (threads terminated from outside).
pub static RETIRED: AtomicU64 = AtomicU64::new(0);
static BUDGET_US: AtomicU64 = AtomicU64::new(DEFAULT_BUDGET_US);

/// The `VMMATE_X86_STATS` line, None when the local path was never used.
pub fn stats_line() -> Option<String> {
    let held = HELD.load(Ordering::Relaxed);
    if !active() {
        return None;
    }
    let ns = ACK_NS.load(Ordering::Relaxed);
    Some(format!(
        "lsus: held {held} parks {} withdrawn native {} timeout {} contexts {} retired {} ack avg {:.1} us max {:.1} us",
        PARKS.load(Ordering::Relaxed),
        WITHDRAWN_NATIVE.load(Ordering::Relaxed),
        WITHDRAWN_TIMEOUT.load(Ordering::Relaxed),
        CONTEXTS.load(Ordering::Relaxed),
        RETIRED.load(Ordering::Relaxed),
        ns as f64 / held.max(1) as f64 / 1000.0,
        ACK_MAX_NS.load(Ordering::Relaxed) as f64 / 1000.0,
    ))
}

/// The ARM64EC view (`EcView` in vmmate-nt fault/lsus.rs, `struct vmm_lsus_ec`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EcView {
    pub x: [u64; 29],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    pub pc: u64,
    pub cpsr: u32,
    pub pad: u32,
    pub v: [[u64; 2]; 32],
    pub fpsr: u32,
    pub fpcr: u32,
}

const _: () = assert!(std::mem::size_of::<EcView>() == 792);
const _: () = assert!(std::mem::offset_of!(EcView, v) == 272);

#[repr(C)]
struct Ops {
    size: usize,
    serial: extern "C" fn(u64) -> u64,
    suspend: extern "C" fn(u64, u64, *mut u32) -> i32,
    resume: extern "C" fn(u64, u64, *mut u32) -> i32,
    get_ec: extern "C" fn(u64, u64, *mut EcView) -> i32,
    set_ec: extern "C" fn(u64, u64, *const EcView) -> i32,
    get_i386: extern "C" fn(u64, u64, *mut u8, u32) -> i32,
    set_i386: extern "C" fn(u64, u64, *const u8, u32) -> i32,
    count: extern "C" fn(u64, u64, *mut u32) -> i32,
    serial_tid: extern "C" fn(u64, u64) -> u64,
}

const _: () = assert!(std::mem::size_of::<Ops>() == 10 * std::mem::size_of::<usize>());

static OPS: Ops = Ops {
    size: std::mem::size_of::<Ops>(),
    serial: op_serial,
    suspend: op_suspend,
    resume: op_resume,
    get_ec: op_get_ec,
    set_ec: op_set_ec,
    get_i386: op_get_i386,
    set_i386: op_set_i386,
    count: op_count,
    serial_tid: op_serial_tid,
};

/// Offer [`OPS`] to ntdll.so (`suspfast`, off by default; explicit case-sensitive diagnostic
/// `VMMATE_NT_ON=suspfast` only; returns 1 when off so [`ACTIVE`] stays false and no `lsus:`
/// row is emitted); once per process, from [`crate::suspend::install`].
pub fn install() {
    if let Some(us) = std::env::var("VMMATE_X86_SUSPFAST_US")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&us| (1..=100_000).contains(&us))
    {
        BUDGET_US.store(us, Ordering::Relaxed);
    }
    type SetOps = unsafe extern "C" fn(*const Ops) -> i32;
    // SAFETY: dlsym of a C symbol with the signature ntdll.so declares (engine patch arm64ec/0081).
    unsafe {
        let f = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"__wine_vmm_set_local_suspend_ops".as_ptr(),
        );
        if !f.is_null() {
            let set: SetOps = std::mem::transmute(f);
            // 2: accepted and suspfast is on, so the first suspend's doorbell is
            // already read as a park request
            if set(&OPS) == 2 {
                ACTIVE.store(true, Ordering::Release);
            }
        }
    }
}

extern "C" fn op_serial(teb: u64) -> u64 {
    serial_of(teb)
}

extern "C" fn op_serial_tid(teb: u64, tid: u64) -> u64 {
    serial_of_tid(teb, tid)
}

extern "C" fn op_suspend(teb: u64, serial: u64, prev: *mut u32) -> i32 {
    let Some(u) = find(teb, serial) else {
        return -1;
    };
    let t = u.thread();
    if t.is_null() || t == crate::suspend::current_thread() {
        return 0;
    }
    ACTIVE.store(true, Ordering::Relaxed);
    let h = u.hold();
    let start = Instant::now();
    let budget = Duration::from_micros(BUDGET_US.load(Ordering::Relaxed));
    // SAFETY: registered (alive while `u` lives).
    let cpu = unsafe { &raw mut (*t).cpu };
    let (p, epoch) = loop {
        match h.try_request() {
            Request::Ok(p, epoch) => break (p, epoch),
            Request::Maxed => return 3,
            Request::Contended(v) => {
                // SAFETY: as above (byte reads of another thread's pending word, volatile).
                if !emulating(unsafe { &*cpu }) {
                    WITHDRAWN_NATIVE.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                let el = start.elapsed();
                if el >= budget {
                    WITHDRAWN_TIMEOUT.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
                if el < SPIN {
                    std::hint::spin_loop();
                } else {
                    wait_on(&h.word, v, (budget - el).min(PARK_POLL));
                }
            }
        }
    };
    // SAFETY: as above.
    unsafe { ring(cpu) };
    let rem = budget.saturating_sub(start.elapsed());
    // SAFETY: as above (byte reads of another thread's pending word, volatile).
    let parked = h.wait_parked(epoch, rem, || emulating(unsafe { &*cpu }));
    if !parked && h.withdraw(epoch) {
        if start.elapsed() >= budget {
            WITHDRAWN_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        } else {
            WITHDRAWN_NATIVE.fetch_add(1, Ordering::Relaxed);
        }
        return 0;
    }
    let ns = start.elapsed().as_nanos() as u64;
    HELD.fetch_add(1, Ordering::Relaxed);
    ACK_NS.fetch_add(ns, Ordering::Relaxed);
    ACK_MAX_NS.fetch_max(ns, Ordering::Relaxed);
    if !prev.is_null() {
        // SAFETY: ntdll's buffer.
        unsafe { *prev = p };
    }
    1
}

extern "C" fn op_resume(teb: u64, serial: u64, prev: *mut u32) -> i32 {
    let Some(u) = find(teb, serial) else {
        return -1;
    };
    let Some(p) = u.hold().release() else {
        return 0;
    };
    if !prev.is_null() {
        // SAFETY: ntdll's buffer.
        unsafe { *prev = p };
    }
    1
}

extern "C" fn op_count(teb: u64, serial: u64, out: *mut u32) -> i32 {
    let Some(u) = find(teb, serial) else {
        return -1;
    };
    let c = u.hold().parked_count();
    if !out.is_null() {
        // SAFETY: ntdll's buffer.
        unsafe { *out = c };
    }
    1
}

/// Runs `f` on the parked thread (TEB, serial) names when it runs 32-bit code (`bits` = true) or
/// 64-bit code (false); 0 when it is not parked or runs the other kind.
fn with_parked(teb: u64, serial: u64, bits32: bool, f: impl FnOnce(&mut XtThread)) -> i32 {
    let Some(u) = find(teb, serial) else {
        return -1;
    };
    let t = u.thread();
    let h = u.hold();
    if t.is_null() || !h.parked() || !h.try_ctx() {
        return 0;
    }
    // Under the context lock the thread neither unparks nor serves a server request, so it stays
    // parked; one delivering a server request elsewhere (pending byte 0 = 2) has the server's copy
    // of its context, which Wine's path reads and writes.
    // SAFETY: registered (alive while `u` lives); a byte read of its pending word.
    let r = if !h.parked() || unsafe { (*t).cpu.pending_byte(0) } == 2 {
        0
    } else {
        // SAFETY: parked: its thread runs no guest code and waits in its park loop, which cannot
        // leave it while the context lock is held; the slot stays registered while `u` lives.
        let t = unsafe { &mut *t };
        if (t.cpu.bits32 != 0) != bits32 {
            0
        } else {
            f(t);
            CONTEXTS.fetch_add(1, Ordering::Relaxed);
            1
        }
    };
    h.unlock_ctx();
    r
}

/// ARM64 FPSR's cumulative exception bits for MXCSR's flags (IE, DE, ZE, OE, UE, PE).
fn fpsr_of(mxcsr: u32) -> u32 {
    [(0, 0), (1, 7), (2, 1), (3, 2), (4, 3), (5, 4)]
        .iter()
        .filter(|&&(x, _)| mxcsr >> x & 1 != 0)
        .fold(0, |a, &(_, a64)| a | 1 << a64)
}

fn ec_view(t: &XtThread) -> EcView {
    // SAFETY: plain C structs.
    let (mut ss, mut ns): (
        libc::__darwin_arm_thread_state64,
        libc::__darwin_arm_neon_state64,
    ) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    crate::suspend::cpu_to_ec(&t.cpu, &mut ss, &mut ns);
    let mut v = [[0u64; 2]; 32];
    for (k, q) in ns.__v.iter().enumerate() {
        v[k] = [*q as u64, (*q >> 64) as u64];
    }
    EcView {
        x: ss.__x,
        fp: ss.__fp,
        lr: ss.__lr,
        sp: ss.__sp,
        pc: ss.__pc,
        cpsr: ss.__cpsr,
        pad: 0,
        v,
        fpsr: fpsr_of(t.cpu.mxcsr),
        fpcr: vmmate_x86::interp::fpcr_ctl_of(t.cpu.mxcsr) as u32,
    }
}

fn host_state(e: &EcView) -> (libc::__darwin_arm_thread_state64, [u128; 32]) {
    // SAFETY: a plain C struct.
    let mut ss: libc::__darwin_arm_thread_state64 = unsafe { std::mem::zeroed() };
    ss.__x = e.x;
    ss.__fp = e.fp;
    ss.__lr = e.lr;
    ss.__sp = e.sp;
    ss.__pc = e.pc;
    ss.__cpsr = e.cpsr;
    let mut v = [0u128; 32];
    for (k, q) in e.v.iter().enumerate() {
        v[k] = q[0] as u128 | (q[1] as u128) << 64;
    }
    (ss, v)
}

extern "C" fn op_get_ec(teb: u64, serial: u64, out: *mut EcView) -> i32 {
    with_parked(teb, serial, false, |t| {
        // SAFETY: ntdll's buffer.
        unsafe { *out = ec_view(t) };
    })
}

extern "C" fn op_set_ec(teb: u64, serial: u64, v: *const EcView) -> i32 {
    with_parked(teb, serial, false, |t| {
        let (before, before_v) = host_state(&ec_view(t));
        // SAFETY: ntdll's buffer.
        let (after, after_v) = host_state(unsafe { &*v });
        t.ctx_changed |= crate::suspend::apply_ec(&mut t.cpu, &before, &before_v, &after, &after_v);
    })
}

/// Windows `CONTEXT_EXCEPTION_REPORTING`: this context reports the thread's execution space.
/// A thread parked at an emulator safe point is executing guest user-mode code (neither
/// `CONTEXT_SERVICE_ACTIVE` nor `CONTEXT_EXCEPTION_ACTIVE` is set).
const CONTEXT_EXCEPTION_REPORTING: u32 = 0x8000_0000;

extern "C" fn op_get_i386(teb: u64, serial: u64, out: *mut u8, size: u32) -> i32 {
    use vmmate_x86::btcpu::{I386_CONTEXT_SIZE, ctx32};
    if (size as usize) < I386_CONTEXT_SIZE {
        return 0;
    }
    with_parked(teb, serial, true, |t| {
        // SAFETY: ntdll's buffer of at least I386_CONTEXT_SIZE bytes.
        let c = unsafe { &mut *(out as *mut [u8; I386_CONTEXT_SIZE]) };
        c.fill(0);
        vmmate_x86::btcpu::context_to_i386(&t.cpu, c);
        vmmate_x86::btcpu::debug_to_context(&t.dbg.load(), c, false);
        let flags = ctx32::CONTROL
            | ctx32::INTEGER
            | ctx32::SEGMENTS
            | ctx32::FLOATING_POINT
            | ctx32::EXTENDED_REGISTERS
            | vmmate_x86::btcpu::CONTEXT_I386_DEBUG
            | CONTEXT_EXCEPTION_REPORTING;
        c[0..4].copy_from_slice(&flags.to_le_bytes());
    })
}

extern "C" fn op_set_i386(teb: u64, serial: u64, ctx: *const u8, size: u32) -> i32 {
    use vmmate_x86::btcpu::{CONTEXT_I386_DEBUG, I386_CONTEXT_SIZE};
    if (size as usize) < I386_CONTEXT_SIZE {
        return 0;
    }
    with_parked(teb, serial, true, |t| {
        let mut c = [0u8; I386_CONTEXT_SIZE];
        // SAFETY: ntdll's buffer of at least I386_CONTEXT_SIZE bytes.
        c.copy_from_slice(unsafe { std::slice::from_raw_parts(ctx, I386_CONTEXT_SIZE) });
        vmmate_x86::btcpu::context_from_i386(&mut t.cpu, &c);
        let flags = u32::from_le_bytes(c[0..4].try_into().unwrap());
        if flags & CONTEXT_I386_DEBUG == CONTEXT_I386_DEBUG
            && let Some(d) = vmmate_x86::btcpu::debug_from_context(&c, false)
        {
            t.dbg.store(d);
        }
        t.ctx_changed = true;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    /// A target that polls a doorbell and parks while held, as safe_point does.
    fn target(h: Arc<Hold>, bell: Arc<AtomicBool>, stop: Arc<AtomicBool>, steps: Arc<AtomicU64>) {
        while !stop.load(Ordering::Acquire) {
            steps.fetch_add(1, Ordering::Relaxed);
            if bell.swap(false, Ordering::AcqRel) {
                h.park(|| {
                    h.take_server_request();
                });
            }
        }
    }

    /// A running [`target`]: its hold, doorbell, stop flag, step count and thread.
    type Target = (
        Arc<Hold>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<AtomicU64>,
        std::thread::JoinHandle<()>,
    );

    fn spawn() -> Target {
        let (h, bell, stop, steps) = (
            Arc::new(Hold::new()),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let j = {
            let (h, bell, stop, steps) = (h.clone(), bell.clone(), stop.clone(), steps.clone());
            std::thread::spawn(move || target(h, bell, stop, steps))
        };
        (h, bell, stop, steps, j)
    }

    fn set_parked(h: &Hold) {
        let mut v = h.word.load(Ordering::Acquire);
        while h
            .word
            .compare_exchange(v, v | PARKED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            v = h.word.load(Ordering::Acquire);
        }
    }

    #[test]
    fn a_held_thread_stops_and_runs_again_after_the_last_release() {
        let (h, bell, stop, steps, j) = spawn();
        for round in 0..200u64 {
            assert_eq!(h.try_request(), Request::Ok(0, round));
            bell.store(true, Ordering::Release);
            assert!(
                h.wait_parked(round, Duration::from_secs(5), || true),
                "round {round}"
            );
            let n = steps.load(Ordering::Acquire);
            std::thread::sleep(Duration::from_micros(200));
            assert_eq!(steps.load(Ordering::Acquire), n, "ran while parked");
            // nested: a second stopper finds it parked at once
            assert_eq!(h.try_request(), Request::Ok(1, round));
            assert!(h.wait_parked(round, Duration::ZERO, || true));
            assert_eq!(h.release(), Some(2));
            assert!(h.parked());
            assert_eq!(h.release(), Some(1));
            let t0 = Instant::now();
            while steps.load(Ordering::Acquire) == n {
                assert!(t0.elapsed() < Duration::from_secs(5), "not resumed");
                std::hint::spin_loop();
            }
            assert!(!h.parked());
        }
        assert_eq!(h.release(), None);
        stop.store(true, Ordering::Release);
        j.join().unwrap();
        assert_eq!(h.word.load(Ordering::Acquire), pack(200, false, 0));
    }

    #[test]
    fn a_thread_that_cannot_park_is_withdrawn() {
        let h = Hold::new();
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        // outside the emulator: no wait at all
        let t0 = Instant::now();
        assert!(!h.wait_parked(0, Duration::from_secs(5), || false));
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(h.withdraw(0));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
        // in the emulator but never at a poll: the budget ends it
        assert_eq!(h.try_request(), Request::Ok(0, 1));
        let t0 = Instant::now();
        assert!(!h.wait_parked(1, Duration::from_millis(3), || true));
        assert!(t0.elapsed() >= Duration::from_millis(3));
        assert!(h.withdraw(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(2, false, 0));
        // a released thread has nothing to park for
        assert!(!h.park(|| {}));
        assert_eq!(h.word.load(Ordering::Acquire), pack(2, false, 0));
    }

    #[test]
    fn a_withdrawal_that_loses_the_race_keeps_the_hold() {
        let h = Arc::new(Hold::new());
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        let (h2, done) = (h.clone(), Arc::new(AtomicBool::new(false)));
        let d2 = done.clone();
        let j = std::thread::spawn(move || {
            h2.park(|| {});
            d2.store(true, Ordering::Release);
        });
        assert!(h.wait_parked(0, Duration::from_secs(5), || true));
        assert!(!h.withdraw(0));
        assert_eq!(h.count(), 1);
        assert!(!done.load(Ordering::Acquire));
        assert_eq!(h.release(), Some(1));
        j.join().unwrap();
        assert!(done.load(Ordering::Acquire));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
    }

    #[test]
    fn a_withdrawal_after_a_concurrent_release_counts_as_held() {
        let h = Hold::new();
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
        assert!(!h.withdraw(0));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
    }

    #[test]
    fn a_parked_thread_serves_server_requests_and_stays_parked() {
        let h = Arc::new(Hold::new());
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        let served = Arc::new(AtomicU64::new(0));
        let (h2, s2) = (h.clone(), served.clone());
        let j = std::thread::spawn(move || {
            h2.park(|| {
                h2.take_server_request();
                s2.fetch_add(1, Ordering::Relaxed);
            })
        });
        assert!(h.wait_parked(0, Duration::from_secs(5), || true));
        for k in 1..=3 {
            h.note_server_request();
            let t0 = Instant::now();
            while served.load(Ordering::Acquire) < k {
                assert!(
                    t0.elapsed() < Duration::from_secs(5),
                    "request {k} not served"
                );
                std::thread::yield_now();
            }
            assert!(h.parked());
        }
        assert_eq!(h.release(), Some(1));
        assert!(j.join().unwrap());
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
    }

    #[test]
    fn many_stoppers_and_one_target() {
        let (h, bell, stop, _steps, j) = spawn();
        let stoppers: Vec<_> = (0..4)
            .map(|_| {
                let (h, bell) = (h.clone(), bell.clone());
                std::thread::spawn(move || {
                    let budget = Duration::from_millis(50);
                    for _ in 0..300 {
                        let start = Instant::now();
                        let ep = loop {
                            match h.try_request() {
                                Request::Ok(_, ep) => break Some(ep),
                                Request::Contended(v) => {
                                    let el = start.elapsed();
                                    if el >= budget {
                                        break None;
                                    }
                                    if el < SPIN {
                                        std::hint::spin_loop();
                                    } else {
                                        wait_on(&h.word, v, (budget - el).min(PARK_POLL));
                                    }
                                }
                                Request::Maxed => unreachable!("at most 4 stoppers"),
                            }
                        };
                        let Some(ep) = ep else {
                            continue;
                        };
                        bell.store(true, Ordering::Release);
                        let rem = budget.saturating_sub(start.elapsed());
                        if !h.wait_parked(ep, rem, || true) && h.withdraw(ep) {
                            continue;
                        }
                        assert!(h.parked());
                        h.release().unwrap();
                    }
                })
            })
            .collect();
        for s in stoppers {
            s.join().unwrap();
        }
        assert_eq!(h.count(), 0);
        stop.store(true, Ordering::Release);
        j.join().unwrap();
        let w = h.word.load(Ordering::Acquire);
        assert_eq!(w, pack(epoch_of(w), false, 0));
    }

    #[test]
    fn serials_name_one_registration_and_a_slot_waits_for_its_users() {
        let slot = register_raw(0x1234_5000, 0x7000_1000, 0x11);
        assert_ne!(slot, 0);
        let serial = serial_of_tid(0x7000_1000, 0x11);
        assert_ne!(serial, 0);
        assert!(find(0x7000_1000, serial).is_some());
        assert!(find(0x7000_2000, serial).is_none());
        assert!(find(0x7000_1000, serial + (1 << SLOT_BITS)).is_none());
        let u = find(0x7000_1000, serial).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        let j = std::thread::spawn(move || {
            unregister_raw(slot);
            d2.store(true, Ordering::Release);
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(!done.load(Ordering::Acquire), "slot emptied under a user");
        drop(u);
        j.join().unwrap();
        assert!(find(0x7000_1000, serial).is_none());
        assert_eq!(serial_of_tid(0x7000_1000, 0x11), 0);
        // registered again: a new serial
        let slot = register_raw(0x1234_5000, 0x7000_1000, 0x11);
        let again = serial_of_tid(0x7000_1000, 0x11);
        assert!(again != 0 && again != serial);
        assert_eq!(op_suspend(0x7000_1000, serial, std::ptr::null_mut()), -1);
        assert_eq!(op_resume(0x7000_1000, serial, std::ptr::null_mut()), -1);
        unregister_raw(slot);
    }

    #[test]
    fn a_new_thread_of_a_recycled_teb_is_not_the_dead_one() {
        const TEB: u64 = 0x7000_3000;
        // held and parked, then terminated from outside: its slot is never unregistered
        let dead = register_raw(0x2234_5000, TEB, 0x21);
        assert_ne!(dead, 0);
        let old = serial_of_tid(TEB, 0x21);
        let h = &REG[dead as usize - 1].hold;
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        set_parked(h);
        // Wine gives the TEB to a new thread
        let live = register_raw(0x2234_6000, TEB, 0x22);
        assert_ne!(live, 0);
        let new = serial_of_tid(TEB, 0x22);
        assert!(new != 0 && new != old);
        assert_eq!(serial_of_tid(TEB, 0x21), 0);
        assert!(
            find(TEB, old).is_none(),
            "the dead registration still answers"
        );
        assert!(!REG[live as usize - 1].hold.parked());
        // the stale slot is emptied before the claim, so the new thread may get the same one
        assert!(live == dead || REG[dead as usize - 1].teb.load(Ordering::Acquire) == 0);
        // a suspend through the cached (TEB, old serial) is stale, not a silent success
        assert_eq!(op_suspend(TEB, old, std::ptr::null_mut()), -1);
        unregister_raw(live);
        assert_eq!(serial_of_tid(TEB, 0x22), 0);
    }

    #[test]
    fn a_recycled_teb_before_its_new_thread_registers_names_no_thread() {
        const TEB: u64 = 0x7000_5000;
        // held and parked, then terminated from outside; Wine gives the TEB (new ClientId) to a
        // thread created suspended, which has not registered yet
        let dead = register_raw(0x3234_5000, TEB, 0x31);
        let h = &REG[dead as usize - 1].hold;
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        set_parked(h);
        assert_ne!(serial_of_tid(TEB, 0x31), 0);
        assert_eq!(
            serial_of_tid(TEB, 0x32),
            0,
            "the dead thread answers for the new one"
        );
        assert_eq!(serial_of_tid(TEB, 0), 0);
        unregister_raw(dead);
    }

    #[test]
    fn holds_stop_at_the_maximum_suspend_count() {
        let h = Hold::new();
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        assert_eq!(h.try_request(), Request::Contended(pack(0, false, 1)));
        set_parked(&h);
        for k in 1..MAX_SUSPEND {
            assert_eq!(h.try_request(), Request::Ok(k, 0));
        }
        assert_eq!(h.try_request(), Request::Maxed);
        assert_eq!(h.count(), MAX_SUSPEND);
        assert_eq!(h.release(), Some(MAX_SUSPEND));
        assert_eq!(h.try_request(), Request::Ok(MAX_SUSPEND - 1, 0));
    }

    #[test]
    fn the_context_lock_keeps_one_writer() {
        let h = Arc::new(Hold::new());
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        let (h2, served) = (h.clone(), Arc::new(AtomicBool::new(false)));
        let s2 = served.clone();
        let j = std::thread::spawn(move || {
            h2.park(|| {
                h2.take_server_request();
                s2.store(true, Ordering::Release);
            })
        });
        assert!(h.wait_parked(0, Duration::from_secs(5), || true));
        // a reader holds the lock: the thread waits to serve and to unpark
        assert!(h.try_ctx());
        assert!(!h.try_ctx());
        h.note_server_request();
        assert_eq!(h.release(), Some(1));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!served.load(Ordering::Acquire), "served under a reader");
        assert!(
            h.word.load(Ordering::Acquire) & PARKED != 0,
            "unparked under a reader"
        );
        h.unlock_ctx();
        assert!(j.join().unwrap());
        assert!(h.try_ctx());
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
    }

    #[test]
    fn mxcsr_flags_map_to_fpsr() {
        assert_eq!(fpsr_of(0x1f80), 0);
        assert_eq!(fpsr_of(0x3f), 0b1001_1111);
        assert_eq!(fpsr_of(1 << 1), 1 << 7);
    }

    fn test_i386_thread(teb: u64) -> Box<XtThread> {
        let mut cpu = vmmate_x86::CpuState::new();
        cpu.bits32 = 1;
        cpu.rip = 0x0040_1234;
        cpu.gpr[0] = 0x1234_5678;
        Box::new(XtThread {
            cpu,
            exit: 0,
            exit_arg: 0,
            emu_stack: 0,
            teb,
            counters: crate::Counters::default(),
            emu: std::ptr::null_mut(),
            fp_sync: Default::default(),
            ndll_hfb: 0,
            cross_seen: 0,
            fresh: false,
            fp_ctx: false,
            ctx_changed: false,
            mf_raised: false,
            x87_ctx: crate::X87Ctx::default(),
            mach: 0,
            dbg: std::sync::Arc::new(vmmate_x86::state::DebugCell::default()),
            ec_cell: 0,
            lsus_slot: 0,
            ndll: Default::default(),
            yield_due: false,
            fp_img: [0; 512],
        })
    }

    #[test]
    fn op_get_i386_reports_usermode_exception_flags() {
        use vmmate_x86::btcpu::{I386_CONTEXT_SIZE, ctx32};
        const TEB: u64 = 0x7000_7000;
        const CONTEXT_EXCEPTION_ACTIVE: u32 = 0x0800_0000;
        const CONTEXT_SERVICE_ACTIVE: u32 = 0x1000_0000;
        const CONTEXT_EXCEPTION_REPORTING: u32 = 0x8000_0000;

        let mut t = test_i386_thread(TEB);
        let slot = register_raw(&mut *t as *mut XtThread as usize, TEB, 0x71);
        assert_ne!(slot, 0);
        let serial = serial_of_tid(TEB, 0x71);
        let h = &REG[slot as usize - 1].hold;
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        set_parked(h);

        let mut buf = [0u8; I386_CONTEXT_SIZE];
        let r = op_get_i386(TEB, serial, buf.as_mut_ptr(), buf.len() as u32);
        unregister_raw(slot);

        assert_eq!(r, 1);
        let flags = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        assert_ne!(
            flags & CONTEXT_EXCEPTION_REPORTING,
            0,
            "op_get_i386 omitted CONTEXT_EXCEPTION_REPORTING: flags={flags:#x}"
        );
        assert_eq!(
            flags & (CONTEXT_SERVICE_ACTIVE | CONTEXT_EXCEPTION_ACTIVE),
            0,
            "parked emulator thread is in user mode, not syscall/exception: flags={flags:#x}"
        );
        assert_eq!(
            u32::from_le_bytes(buf[ctx32::EIP..ctx32::EIP + 4].try_into().unwrap()),
            0x0040_1234
        );
        assert_eq!(
            u32::from_le_bytes(buf[ctx32::EAX..ctx32::EAX + 4].try_into().unwrap()),
            0x1234_5678
        );
    }

    #[test]
    fn op_count_tracks_parked_holds_and_rejects_stale_serials() {
        const TEB: u64 = 0x7000_9000;
        let mut t = test_i386_thread(TEB);
        let slot = register_raw(&mut *t as *mut XtThread as usize, TEB, 0x91);
        assert_ne!(slot, 0);
        let serial = serial_of_tid(TEB, 0x91);
        let h = &REG[slot as usize - 1].hold;

        let mut c = 99u32;
        // Idle: 0
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 0);
        // Tentative request before PARKED is acknowledged: still 0
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 0);
        // Parked with 1 hold -> 1
        set_parked(h);
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 1);
        // Nested second hold -> 2
        assert_eq!(h.try_request(), Request::Ok(1, 0));
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 2);
        // First release -> 1
        assert_eq!(h.release(), Some(2));
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 1);
        // Last release drops count to 0 immediately and advances epoch (even while PARKED is still set)
        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, true, 0));
        assert_eq!(op_count(TEB, serial, &mut c), 1);
        assert_eq!(c, 0);

        unregister_raw(slot);
        // Stale serial returns -1 and leaves out untouched
        c = 77;
        assert_eq!(op_count(TEB, serial, &mut c), -1);
        assert_eq!(c, 77);
    }

    #[test]
    fn invalidate_thread_drops_only_its_owners_serial() {
        const TEB_A: u64 = 0x7000_b000;
        const TEB_B: u64 = 0x7000_c000;
        const OWNER_A: usize = 0x4234_5000;
        const OWNER_B: usize = 0x4234_6000;

        let slot_a = register_raw(OWNER_A, TEB_A, 0xb1);
        let slot_b = register_raw(OWNER_B, TEB_B, 0xc1);
        assert_ne!(slot_a, 0);
        assert_ne!(slot_b, 0);
        let ser_a = serial_of_tid(TEB_A, 0xb1);
        let ser_b = serial_of_tid(TEB_B, 0xc1);
        assert_ne!(ser_a, 0);
        assert_ne!(ser_b, 0);

        let ha = &REG[slot_a as usize - 1].hold;
        assert_eq!(ha.try_request(), Request::Ok(0, 0));
        set_parked(ha);

        let hb = &REG[slot_b as usize - 1].hold;
        assert_eq!(hb.try_request(), Request::Ok(0, 0));
        set_parked(hb);

        invalidate_thread(OWNER_A);

        let mut c = 99u32;
        assert_eq!(op_count(TEB_A, ser_a, &mut c), -1);
        assert_eq!(c, 99);
        assert_eq!(op_resume(TEB_A, ser_a, std::ptr::null_mut()), -1);
        assert_eq!(serial_of_tid(TEB_A, 0xb1), 0);

        // Unrelated owner is unaffected
        assert_eq!(serial_of_tid(TEB_B, 0xc1), ser_b);
        assert_eq!(op_count(TEB_B, ser_b, &mut c), 1);
        assert_eq!(c, 1);
        assert_eq!(op_resume(TEB_B, ser_b, &mut c), 1);
        assert_eq!(c, 1);

        // Zero pointer is a no-op
        invalidate_thread(0);
        assert_eq!(serial_of_tid(TEB_B, 0xc1), ser_b);

        unregister_raw(slot_a);
        unregister_raw(slot_b);
    }

    #[test]
    fn late_withdrawal_cannot_consume_next_request() {
        let h = Hold::new();
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        assert!(!h.wait_parked(0, Duration::ZERO, || false));

        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));

        assert_eq!(h.try_request(), Request::Ok(0, 1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 1));
        assert!(!h.wait_parked(1, Duration::ZERO, || false));

        // Late S1 withdrawal sees epoch 1 != 0 and must not debit S2.
        assert!(!h.withdraw(0));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 1));

        assert!(h.withdraw(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(2, false, 0));
        assert_eq!(h.release(), None);
    }

    #[test]
    fn missed_park_epoch_prevents_stale_wait_and_withdraw() {
        let h = Arc::new(Hold::new());
        assert_eq!(h.try_request(), Request::Ok(0, 0));

        // Target parks for S1 before S1 polls wait_parked.
        let h1 = h.clone();
        let j1 = std::thread::spawn(move || h1.park(|| {}));
        let t0 = Instant::now();
        while !h.parked() {
            assert!(t0.elapsed() < Duration::from_secs(5), "ep1 did not park");
            std::thread::yield_now();
        }
        assert_eq!(h.word.load(Ordering::Acquire), pack(0, true, 1));

        assert_eq!(h.release(), Some(1));
        assert!(j1.join().unwrap());
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));

        assert_eq!(h.try_request(), Request::Ok(0, 1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 1));

        // Late S1 wait_parked and withdraw recognize epoch 1 != 0.
        assert!(h.wait_parked(0, Duration::ZERO, || false));
        assert!(!h.withdraw(0));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 1));

        let h2 = h.clone();
        let j2 = std::thread::spawn(move || h2.park(|| {}));
        assert!(h.wait_parked(1, Duration::from_secs(5), || true));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, true, 1));

        assert_eq!(h.try_request(), Request::Ok(1, 1));
        assert!(h.wait_parked(1, Duration::ZERO, || false));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, true, 2));

        assert_eq!(h.release(), Some(2));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, true, 1));
        assert!(h.parked());
        assert_eq!(h.release(), Some(1));
        assert!(j2.join().unwrap());
        assert_eq!(h.word.load(Ordering::Acquire), pack(2, false, 0));
        assert_eq!(h.release(), None);
    }

    #[test]
    fn tentative_contention_last_release_and_epoch_wrap() {
        let h = Hold::new();
        assert_eq!(h.try_request(), Request::Ok(0, 0));
        assert_eq!(h.try_request(), Request::Contended(pack(0, false, 1)));
        assert_eq!(h.word.load(Ordering::Acquire), pack(0, false, 1));

        assert!(h.withdraw(0));
        assert_eq!(h.word.load(Ordering::Acquire), pack(1, false, 0));
        assert_eq!(h.try_request(), Request::Ok(0, 1));
        assert_eq!(h.try_request(), Request::Contended(pack(1, false, 1)));

        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(2, false, 0));
        assert!(h.wait_parked(1, Duration::ZERO, || false));
        assert!(!h.withdraw(1));

        // PARKED|1 -> PARKED|0 advances epoch; clearing PARKED at count 0 retains epoch.
        h.word.store(pack(5, true, 1), Ordering::Release);
        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(6, true, 0));
        assert_eq!(h.try_request(), Request::Ok(0, 6));
        assert!(h.wait_parked(6, Duration::ZERO, || false));
        assert_eq!(h.release(), Some(1));
        assert_eq!(h.word.load(Ordering::Acquire), pack(7, true, 0));
        assert!(!h.park(|| {}));
        assert_eq!(h.word.load(Ordering::Acquire), pack(7, false, 0));

        // Contended native target falls back without touching count.
        const TEB: u64 = 0x7000_d000;
        let mut t = test_i386_thread(TEB);
        let slot = register_raw(&mut *t as *mut XtThread as usize, TEB, 0xd1);
        assert_ne!(slot, 0);
        let serial = serial_of_tid(TEB, 0xd1);
        let reg_h = &REG[slot as usize - 1].hold;
        assert_eq!(reg_h.try_request(), Request::Ok(0, 0));
        let mut prev = 99u32;
        assert_eq!(op_suspend(TEB, serial, &mut prev), 0);
        assert_eq!(prev, 99);
        assert_eq!(reg_h.word.load(Ordering::Acquire), pack(0, false, 1));
        assert!(reg_h.withdraw(0));
        assert_eq!(reg_h.word.load(Ordering::Acquire), pack(1, false, 0));
        unregister_raw(slot);

        // 56-bit epoch wrap on withdrawal and parked last release.
        let hw = Hold::new();
        hw.word.store(pack(EPOCH_MASK, false, 0), Ordering::Release);
        assert_eq!(hw.try_request(), Request::Ok(0, EPOCH_MASK));
        assert_eq!(
            hw.try_request(),
            Request::Contended(pack(EPOCH_MASK, false, 1))
        );
        assert!(hw.withdraw(EPOCH_MASK));
        assert_eq!(hw.word.load(Ordering::Acquire), pack(0, false, 0));

        hw.word.store(pack(EPOCH_MASK, true, 1), Ordering::Release);
        assert_eq!(hw.try_request(), Request::Ok(1, EPOCH_MASK));
        assert_eq!(hw.release(), Some(2));
        assert_eq!(hw.word.load(Ordering::Acquire), pack(EPOCH_MASK, true, 1));
        assert_eq!(hw.release(), Some(1));
        assert_eq!(hw.word.load(Ordering::Acquire), pack(0, true, 0));
        assert!(hw.wait_parked(EPOCH_MASK, Duration::ZERO, || false));
        assert!(!hw.withdraw(EPOCH_MASK));
        assert!(!hw.park(|| {}));
        assert_eq!(hw.word.load(Ordering::Acquire), pack(0, false, 0));
    }
}
