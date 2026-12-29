// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! In-process SuspendThread (docs/designs/k6-threads-signals.md §13, OPT-PLAT-RT item 1).
//!
//! For a thread of this process that runs in the x86 emulator, NtSuspendThread, NtResumeThread
//! and the cross-thread Get/SetContextThread paths ask the emulator directly instead of the
//! wineserver: it rings the target's doorbell and the target parks at its next safe point with
//! its guest state in its CPU state. This module is the ntdll side:
//! - the emulator's operations ([`LsusOps]), registered through ntdll.so's exported
//!   `__wine_vmm_set_local_suspend_ops` (C glue): no link between this crate and the emulator;
//! - the thread a handle names: the handle mirror gives the thread object and the handle's
//!   access; a direct-mapped cache gives the object's (TEB, serial). Learning validates the
//!   thread via `NtQueryInformationThread(ThreadBasicInformation)` (alive, this process, same
//!   thread id in the emulator registry, same handle generation). An entry is pinned while any
//!   local hold taken through it lives and is never replaced unless its thread is gone, so a
//!   colliding object cannot evict a held thread and strand it parked;
//! - the switch, `suspfast` (off by default: Wine's server path is authoritative per H-R1 because
//!   unmirrored high-index aliases `>= 16384` and cross-process handles cannot observe or release
//!   local holds; explicit case-sensitive diagnostic opt-in `VMMATE_NT_ON=suspfast` only, wildcards
//!   `all`/`*`/`1` ignored, gated on `NtQueryInformationThread` being installed without forced
//!   fallback; kill switch `VMMATE_NT_OFF=suspfast`).
//!
//! Every function returns 0 when the local path does not apply; ntdll then takes Wine's server
//! path, unchanged.

use crate::abi::{NtStatus, STATUS_SUCCESS};
use crate::family::Family;
use crate::stats;
use crate::table::{Entry, F_COUNT, F_FALLBACK, Handler, Import};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence};

/// THREAD_SUSPEND_RESUME, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT, THREAD_QUERY_INFORMATION,
/// THREAD_QUERY_LIMITED_INFORMATION.
pub const SUSPEND_RESUME: u32 = 0x0002;
pub const GET_CONTEXT: u32 = 0x0008;
pub const SET_CONTEXT: u32 = 0x0010;
pub const QUERY_INFO: u32 = 0x0040;
pub const QUERY_LIMITED: u32 = 0x0800;

/// `THREADINFOCLASS` values handled here.
pub const THREAD_BASIC_INFORMATION: u32 = 0;
pub const THREAD_SUSPEND_COUNT: u32 = 35;

/// Eligibility gate for `suspfast` (shared by [`QUERY_INFORMATION_THREAD`] and table 0 install):
/// requires an explicit case-sensitive `suspfast` token in `VMMATE_NT_ON` (wildcards `all`, `*`,
/// `1` do not match), routing enabled for `suspfast` and `NtQueryInformationThread` in
/// `Family::Exc`, and no forced fallback on `NtQueryInformationThread`.
pub fn wanted(c: &crate::config::Config) -> bool {
    !c.on.all
        && c.opted_in(b"suspfast", Family::Exc)
        && c.routes_to_rust(QUERY_INFORMATION_THREAD.name.as_bytes(), Family::Exc)
        && !c.forced_fallback(QUERY_INFORMATION_THREAD.name.as_bytes())
}

/// Table 0 install check: enables local holds only when [`wanted`] holds and the corresponding
/// `NtQueryInformationThread` hook actually installed without `F_FALLBACK`.
pub(crate) fn enable_for_install(c: &crate::config::Config, entry: &Entry) -> bool {
    wanted(c) && entry.installed_id().is_some() && entry.flags() & F_FALLBACK == 0
}

pub static QUERY_INFORMATION_THREAD: Entry = Entry::new(
    "NtQueryInformationThread",
    Family::Exc,
    0,
    5,
    false,
    Handler(nt_query_information_thread as *const ()),
)
.gated(wanted);

/// Wine's `NtQueryInformationThread` from the original table, used by [`vmm_lsus_learn`] to
/// validate the target thread (alive, this process, TEB, tid).
pub static QUERY_THREAD: Import = Import::new("NtQueryInformationThread", 0, 5);

const STATUS_PENDING: u32 = 0x103;
const I386_CONTEXT_SIZE: usize = 0x2cc;
const _: () = assert!(core::mem::size_of::<super::context::I386Context>() == I386_CONTEXT_SIZE);

/// Blocks Wine's asynchronous signals (`SIGQUIT`, `SIGUSR1`, `SIGUSR2`, `SIGINT`) around
/// local-suspend registry and cache operations so those signals cannot terminate (`SIGQUIT`) or
/// suspend (`SIGUSR1`) the caller while holding an emulator `Use`, context lock, cache pin, or
/// odd seqlock write. Synchronous fault signals stay deliverable. Fails closed (`None`) if
/// `pthread_sigmask` fails; restoring the exact prior mask on drop makes nesting safe.
struct SigGuard(libc::sigset_t);

#[cfg(test)]
std::thread_local! {
    static FAIL_MASK: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

impl SigGuard {
    fn acquire() -> Option<SigGuard> {
        #[cfg(test)]
        if FAIL_MASK.with(|f| f.get()) {
            return None;
        }
        // SAFETY: plain libc sigset/pthread_sigmask calls on stack locals.
        unsafe {
            let mut set: libc::sigset_t = core::mem::zeroed();
            let mut old: libc::sigset_t = core::mem::zeroed();
            if libc::sigemptyset(&mut set) != 0 {
                return None;
            }
            for sig in [libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGINT] {
                if libc::sigaddset(&mut set, sig) != 0 {
                    return None;
                }
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old) != 0 {
                return None;
            }
            Some(SigGuard(old))
        }
    }
}

impl Drop for SigGuard {
    fn drop(&mut self) {
        // SAFETY: restores the exact mask saved in `acquire`.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, core::ptr::null_mut());
        }
    }
}

type QueryThreadFn = unsafe extern "C" fn(u64, u32, *mut u8, u32, *mut u32) -> NtStatus;

/// Decoded `THREAD_BASIC_INFORMATION` (64-bit, 48 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tbi {
    exit: u32,
    teb: u64,
    pid: u32,
    tid: u64,
}

/// The x64 (ARM64EC) view of a parked thread: `struct vmm_lsus_ec` in vmmate_nt.h, the host
/// thread state and NEON state of the ARM64EC register mapping.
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

const _: () = assert!(core::mem::size_of::<EcView>() == 792);
const _: () = assert!(core::mem::offset_of!(EcView, v) == 272);

/// The emulator's operations (`struct vmm_lsus_ops`, vmmate_nt.h). `teb/serial` name a
/// thread; every call returns 1 (done), 0 (not applicable: Wine's path) or -1 (no such thread
/// any more: the cached pair is stale).
#[repr(C)]
pub struct LsusOps {
    /// sizeof(struct vmm_lsus_ops)
    pub size: usize,
    /// The serial of the TEB's live emulated thread, 0 for none.
    pub serial: extern "C" fn(teb: u64) -> u64,
    /// Hold it: returns 1 once parked or already released by a concurrent resume; `*prev` = the
    /// previous local count. 3: it is held MAXIMUM_SUSPEND_COUNT (127) times locally already.
    pub suspend: extern "C" fn(teb: u64, serial: u64, prev: *mut u32) -> i32,
    /// Release one local hold (including an unacknowledged tentative hold); `*prev` = the previous
    /// local count. 0: it holds none.
    pub resume: extern "C" fn(teb: u64, serial: u64, prev: *mut u32) -> i32,
    /// The x64 view of a parked x64 thread.
    pub get_ec: extern "C" fn(teb: u64, serial: u64, out: *mut EcView) -> i32,
    /// Set the x64 view of a parked x64 thread (registers that differ from its current view).
    pub set_ec: extern "C" fn(teb: u64, serial: u64, v: *const EcView) -> i32,
    /// The I386_CONTEXT (all parts) of a parked i386 thread; `size` bytes at `out`.
    pub get_i386: extern "C" fn(teb: u64, serial: u64, out: *mut u8, size: u32) -> i32,
    /// Load the parts its ContextFlags name from an I386_CONTEXT.
    pub set_i386: extern "C" fn(teb: u64, serial: u64, ctx: *const u8, size: u32) -> i32,
    /// Current local suspend count of a parked thread (0 when not parked); -1 when stale.
    pub count: extern "C" fn(teb: u64, serial: u64, out: *mut u32) -> i32,
    /// The serial of the live emulated thread registered with this TEB and thread id, 0 for none.
    pub serial_tid: extern "C" fn(teb: u64, tid: u64) -> u64,
}

const _: () = assert!(core::mem::size_of::<LsusOps>() == 10 * core::mem::size_of::<usize>());
const _: () = assert!(core::mem::offset_of!(LsusOps, size) == 0);

static OPS: AtomicPtr<LsusOps> = AtomicPtr::new(core::ptr::null_mut());
static ON: AtomicBool = AtomicBool::new(false);
/// Conservative upper bound on local suspend holds currently active or in flight in this process:
/// incremented after pinning the slot and before `ops.suspend` (unpinned and rolled back on
/// fallback/failure) and decremented after `ops.resume` releases one and unpins. Used as a
/// fast-skip on `vmm_lsus_resume` (M-2: skip mirror observation and TBI when zero) and on
/// `ThreadSuspendCount` cache misses when zero. If a held thread dies and its slot is reclaimed
/// without a matching local resume, `LIVE_HOLDS` may remain overcounted (do not naively subtract
/// slot `pins` on reclaim, because an in-flight `ops.suspend` can still roll back its own
/// increment and underflow the counter); overcounting only disables the fast-skips.
static LIVE_HOLDS: AtomicU64 = AtomicU64::new(0);

/// Local suspends, resumes, contexts served, cache misses (up to two TBI round trips to learn),
/// stale pairs dropped.
pub static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const S_SUSPEND: usize = 0;
const S_RESUME: usize = 1;
const S_CONTEXT: usize = 2;
const S_MISS: usize = 3;
const S_STALE: usize = 4;

/// Called once from `vmm_nt_install` (table 0).
pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// ntdll.so's `__wine_vmm_set_local_suspend_ops` (the emulator calls it once per process).
/// 1: accepted; 2: accepted and the switch is on (the emulator then reads doorbells as park
/// requests from the start); 0: refused (null or shorter than [`LsusOps`], e.g. an older 9-field
/// emulator table without `serial_tid`, leaving `suspfast` unused).
///
/// # Safety
/// `ops` is null or points to a table that lives for the rest of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_set_ops(ops: *const LsusOps) -> i32 {
    // SAFETY: `ops` is null or starts with `size: usize` (offset 0); reading only that word avoids
    // dereferencing past an older, shorter table.
    if ops.is_null() || unsafe { ops.cast::<usize>().read() } < core::mem::size_of::<LsusOps>() {
        return 0;
    }
    OPS.store(ops as *mut LsusOps, Ordering::Release);
    1 + ON.load(Ordering::Relaxed) as i32
}

fn ops() -> Option<&'static LsusOps> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    let p = OPS.load(Ordering::Acquire);
    // SAFETY: registered for the rest of the process (vmm_lsus_set_ops).
    (!p.is_null()).then(|| unsafe { &*p })
}

/// ntdll: is the local path on (switch and an emulator that registered)?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lsus_on() -> u32 {
    ops().is_some() as u32
}

// ---------------------------------------------------------------- object -> (TEB, serial)

const SLOTS: usize = 256;
const BITS: u32 = SLOTS.trailing_zeros();

/// One cache slot: `state` packs the seqlock (`seq`, odd while written) in the high 32 bits and
/// active local-hold `pins` in the low 32 bits over (object, TEB, serial).
struct Slot {
    state: AtomicU64,
    obj: AtomicU64,
    teb: AtomicU64,
    serial: AtomicU64,
}

static CACHE: [Slot; SLOTS] = [const {
    Slot {
        state: AtomicU64::new(0),
        obj: AtomicU64::new(0),
        teb: AtomicU64::new(0),
        serial: AtomicU64::new(0),
    }
}; SLOTS];

#[inline]
fn seq_of(st: u64) -> u32 {
    (st >> 32) as u32
}

#[inline]
fn pins_of(st: u64) -> u32 {
    st as u32
}

fn slot_of(obj: u64) -> &'static Slot {
    &CACHE[(obj.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS)) as usize]
}

/// One consistent read of slot `s`: `(obj, teb, serial, state)`, None if a write is in progress
/// or happened during the read.
fn read(s: &Slot) -> Option<(u64, u64, u64, u64)> {
    let st = s.state.load(Ordering::Acquire);
    let seq = seq_of(st);
    if seq & 1 != 0 {
        return None;
    }
    let (o, t, n) = (
        s.obj.load(Ordering::Relaxed),
        s.teb.load(Ordering::Relaxed),
        s.serial.load(Ordering::Relaxed),
    );
    fence(Ordering::Acquire);
    let st2 = s.state.load(Ordering::Relaxed);
    (seq_of(st2) == seq).then_some((o, t, n, st2))
}

/// The cached `(TEB, serial, seq)` of thread object `obj`, validated on the seqlock half alone so
/// pin changes do not invalidate readers.
fn cached(obj: u64) -> Option<(u64, u64, u32)> {
    let s = slot_of(obj);
    for _ in 0..4 {
        if let Some((o, t, n, st)) = read(s) {
            return (o == obj && t != 0 && n != 0).then_some((t, n, seq_of(st)));
        }
        core::hint::spin_loop();
    }
    None
}

/// Writes the slot of `obj` (one writer at a time: a writer that finds it taken gives up). A
/// pinned entry is never replaced unless its occupant is stale (gone from the emulator registry,
/// checked via `ops`).
fn put_with(ops: &LsusOps, obj: u64, teb: u64, serial: u64) -> bool {
    let s = slot_of(obj);
    let Some((_, occ_teb, occ_serial, st)) = read(s) else {
        return false;
    };
    if pins_of(st) != 0 {
        let mut n = 0u32;
        if (ops.count)(occ_teb, occ_serial, &mut n) != -1 {
            return false;
        }
    }
    let seq = seq_of(st);
    let odd = (seq.wrapping_add(1) as u64) << 32;
    if s.state
        .compare_exchange(st, odd, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    fence(Ordering::Release);
    s.obj.store(obj, Ordering::Relaxed);
    s.teb.store(teb, Ordering::Relaxed);
    s.serial.store(serial, Ordering::Relaxed);
    s.state
        .store((seq.wrapping_add(2) as u64) << 32, Ordering::Release);
    true
}

/// Clears the slot of `obj` when it still holds `(obj, teb, serial)` regardless of pins (the
/// caller already observed `-1`, so the thread and its holds are gone).
fn clear_exact(obj: u64, teb: u64, serial: u64) {
    let s = slot_of(obj);
    let Some((o, t, n, st)) = read(s) else {
        return;
    };
    if o != obj || t != teb || n != serial {
        return;
    }
    let seq = seq_of(st);
    let odd = (seq.wrapping_add(1) as u64) << 32;
    if s.state
        .compare_exchange(st, odd, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    fence(Ordering::Release);
    s.obj.store(0, Ordering::Relaxed);
    s.teb.store(0, Ordering::Relaxed);
    s.serial.store(0, Ordering::Relaxed);
    s.state
        .store((seq.wrapping_add(2) as u64) << 32, Ordering::Release);
    STATS[S_STALE].fetch_add(1, Ordering::Relaxed);
}

/// Drops the entry of `obj` when it still names (teb, serial).
fn drop_stale(obj: u64, teb: u64, serial: u64) {
    clear_exact(obj, teb, serial);
}

/// Pins the cached entry of `obj` (one more local hold): returns `(teb, serial, seq)`.
fn pin(obj: u64) -> Option<(u64, u64, u32)> {
    let s = slot_of(obj);
    'outer: for _ in 0..4 {
        let Some((o, t, n, mut cur)) = read(s) else {
            core::hint::spin_loop();
            continue;
        };
        if o != obj || t == 0 || n == 0 {
            return None;
        }
        let seq = seq_of(cur);
        loop {
            if seq_of(cur) != seq {
                continue 'outer;
            }
            let pins = pins_of(cur);
            if pins == u32::MAX {
                return None;
            }
            let next = ((seq as u64) << 32) | (pins + 1) as u64;
            match s
                .state
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some((t, n, seq)),
                Err(now) => cur = now,
            }
        }
    }
    None
}

/// Releases one pin on `obj`'s slot while it still holds the exact live `(obj, teb, serial)`
/// triple; a no-op if a write is in progress or the entry was replaced or cleared as stale.
fn unpin(obj: u64, teb: u64, serial: u64) {
    let s = slot_of(obj);
    loop {
        let Some((o, t, n, cur)) = read(s) else {
            return;
        };
        if o != obj || t != teb || n != serial || pins_of(cur) == 0 {
            return;
        }
        let next = ((seq_of(cur) as u64) << 32) | (pins_of(cur) - 1) as u64;
        if s.state
            .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
}

/// What a handle resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    /// Not ours to serve: a pseudo-handle, no mirror, not a live thread handle, or no access
    /// (the server gives the error).
    No,
    /// Covered handle mirror entry stayed transient (odd/torn seqlock) or changed generation
    /// while settling: `vmm_lsus_resume` returns 2 (`STATUS_RETRY`); other ops fall back
    /// conservatively.
    Retry,
    /// A thread object with no cached pair: `(obj, hgen)`, so a slow-path lookup can verify the
    /// handle was not closed or reused before caching.
    Miss(u64, u32),
    Hit(u64, u64, u64),
}

fn target_from_obs(obs: crate::obj::LiveObs, access: u32) -> Target {
    match obs {
        crate::obj::LiveObs::None => Target::No,
        crate::obj::LiveObs::Busy => Target::Retry,
        crate::obj::LiveObs::Live(e) => {
            if !e.live()
                || e.ty != crate::obj::layout::ty::THREAD
                || e.obj == 0
                || e.access & access == 0
            {
                return Target::No;
            }
            match cached(e.obj) {
                Some((teb, serial, _)) => Target::Hit(e.obj, teb, serial),
                None => Target::Miss(e.obj, e.hgen),
            }
        }
    }
}

fn target(handle: u32, access: u32) -> Target {
    if (-6..0).contains(&(handle as i32)) {
        return Target::No;
    }
    target_from_obs(crate::obj::live_settled(handle, None::<fn()>), access)
}

fn still_same(handle: u32) -> impl Fn(u64, u32) -> bool {
    move |obj, hgen| {
        matches!(
            crate::obj::live_settled(handle, None::<fn()>),
            crate::obj::LiveObs::Live(e)
                if e.live()
                    && e.ty == crate::obj::layout::ty::THREAD
                    && e.obj == obj
                    && e.hgen == hgen
        )
    }
}

fn query_tbi(handle: u64, f: QueryThreadFn) -> Option<Tbi> {
    let mut raw = [0u64; 6];
    // SAFETY: local 48-byte 8-byte-aligned buffer for Wine's ThreadBasicInformation.
    let s = unsafe {
        f(
            handle,
            THREAD_BASIC_INFORMATION,
            raw.as_mut_ptr().cast(),
            core::mem::size_of_val(&raw) as u32,
            core::ptr::null_mut(),
        )
    };
    if s != STATUS_SUCCESS {
        return None;
    }
    let pid = u32::try_from(raw[2]).ok()?;
    Some(Tbi {
        exit: raw[0] as u32,
        teb: raw[1],
        pid,
        tid: raw[3],
    })
}

/// Validates a `ThreadBasicInformation` sample (alive, this process, matching TEB hint if given,
/// live emulator registration for `(teb, tid)`, handle still naming `(obj, hgen)` afterwards) and
/// caches `(obj -> teb, serial)`.
fn learn_with(
    ops: &LsusOps,
    obj: u64,
    hgen: u32,
    tbi: Option<Tbi>,
    own_pid: u32,
    hint: Option<u64>,
    still_same: impl Fn(u64, u32) -> bool,
) -> Option<(u64, u64)> {
    let tbi = tbi?;
    if tbi.exit != STATUS_PENDING
        || own_pid == 0
        || tbi.pid != own_pid
        || tbi.teb == 0
        || tbi.tid == 0
        || hint.is_some_and(|h| h != tbi.teb)
    {
        return None;
    }
    let _guard = SigGuard::acquire()?;
    let serial = (ops.serial_tid)(tbi.teb, tbi.tid);
    if serial == 0 || !still_same(obj, hgen) {
        return None;
    }
    let _ = put_with(ops, obj, tbi.teb, serial);
    Some((tbi.teb, serial))
}

/// Runs `f` on resolved target `t` under [`SigGuard`]; a stale pair is dropped.
fn with_target_on(ops: &LsusOps, t: Target, f: impl FnOnce(&LsusOps, u64, u64) -> i32) -> i32 {
    let Target::Hit(obj, teb, serial) = t else {
        return 0;
    };
    let Some(_guard) = SigGuard::acquire() else {
        return 0;
    };
    match f(ops, teb, serial) {
        1 => 1,
        -1 => {
            drop_stale(obj, teb, serial);
            0
        }
        _ => 0,
    }
}

/// Runs `f` on the thread `handle` names when it is cached; a stale pair is dropped.
fn with_target(handle: u32, access: u32, f: impl FnOnce(&LsusOps, u64, u64) -> i32) -> i32 {
    let Some(ops) = ops() else { return 0 };
    with_target_on(ops, target(handle, access), f)
}

/// Copies the caller's exact `0x2cc` `I386_CONTEXT` to a stack local outside [`SigGuard`] on an
/// eligible `Target::Hit`, then runs `ops.set_i386` on that local under the guard.
///
/// # Safety
/// When `t` is `Target::Hit` and `!ctx.is_null()` and `size as usize >= I386_CONTEXT_SIZE`,
/// `ctx` must be readable for `I386_CONTEXT_SIZE` bytes (or guest faults are handled by Wine
/// outside the guarded window).
unsafe fn set_i386_on(ops: &LsusOps, t: Target, ctx: *const u8, size: u32) -> i32 {
    if !matches!(t, Target::Hit(..)) || ctx.is_null() || (size as usize) < I386_CONTEXT_SIZE {
        return 0;
    }
    let mut local = [0u8; I386_CONTEXT_SIZE];
    // SAFETY: caller contract; copy completes before SigGuard is acquired.
    unsafe {
        core::ptr::copy_nonoverlapping(ctx, local.as_mut_ptr(), I386_CONTEXT_SIZE);
    }
    with_target_on(ops, t, |o, teb, serial| {
        (o.set_i386)(teb, serial, local.as_ptr(), I386_CONTEXT_SIZE as u32)
    })
}

/// Local suspend decision for a resolved [`Target`].
///
/// # Safety
/// `count` is null or writable for 4 bytes (may be unaligned).
unsafe fn suspend_on(ops: &LsusOps, t: Target, count: *mut u32) -> i32 {
    match t {
        Target::No | Target::Retry => 0,
        Target::Miss(obj, _) => {
            let Some(_guard) = SigGuard::acquire() else {
                return 0;
            };
            if let Some((occ_obj, occ_teb, occ_serial, st)) = read(slot_of(obj))
                && pins_of(st) != 0
                && occ_obj != obj
            {
                let mut n = 0u32;
                if (ops.count)(occ_teb, occ_serial, &mut n) != -1 {
                    return 0;
                }
            }
            STATS[S_MISS].fetch_add(1, Ordering::Relaxed);
            2
        }
        Target::Hit(obj, want_teb, want_serial) => {
            let mut prev = 0u32;
            let res = {
                let Some(_guard) = SigGuard::acquire() else {
                    return 0;
                };
                let Some((teb, serial, _)) = pin(obj) else {
                    STATS[S_MISS].fetch_add(1, Ordering::Relaxed);
                    return 2;
                };
                if teb != want_teb || serial != want_serial {
                    unpin(obj, teb, serial);
                    return 0;
                }
                LIVE_HOLDS.fetch_add(1, Ordering::AcqRel);
                let res = (ops.suspend)(teb, serial, &mut prev);
                if res != 1 {
                    unpin(obj, teb, serial);
                    LIVE_HOLDS.fetch_sub(1, Ordering::Release);
                    if res == -1 {
                        drop_stale(obj, teb, serial);
                    }
                }
                res
            };
            match res {
                1 => {
                    STATS[S_SUSPEND].fetch_add(1, Ordering::Relaxed);
                    if !count.is_null() {
                        // SAFETY: the caller's contract (written after SigGuard dropped; may be unaligned).
                        unsafe { core::ptr::write_unaligned(count, prev) };
                    }
                    1
                }
                3 => 3,
                _ => 0,
            }
        }
    }
}

/// Local resume decision for a resolved [`Target`].
///
/// # Safety
/// `count` is null or writable for 4 bytes (may be unaligned).
unsafe fn resume_on(ops: &LsusOps, t: Target, count: *mut u32) -> i32 {
    let Target::Hit(obj, teb, serial) = t else {
        return if matches!(t, Target::Retry) { 2 } else { 0 };
    };
    let mut prev = 0u32;
    let res = {
        let Some(_guard) = SigGuard::acquire() else {
            return 2;
        };
        let res = (ops.resume)(teb, serial, &mut prev);
        match res {
            1 => {
                unpin(obj, teb, serial);
                LIVE_HOLDS.fetch_sub(1, Ordering::Release);
            }
            -1 => drop_stale(obj, teb, serial),
            _ => {}
        }
        res
    };
    if res == 1 {
        STATS[S_RESUME].fetch_add(1, Ordering::Relaxed);
        if !count.is_null() {
            // SAFETY: the caller's contract (written after SigGuard dropped; may be unaligned).
            unsafe { core::ptr::write_unaligned(count, prev) };
        }
        1
    } else {
        0
    }
}

/// Top-level local resume path: when `LIVE_HOLDS == 0` (Acquire), skips mirror observation and
/// any TBI serialization round trip and falls back to Wine untouched. Sound
/// because `LIVE_HOLDS` increments (`AcqRel`) before `ops.suspend` and only overcounts on death.
///
/// # Safety
/// `count` is null or writable for 4 bytes (may be unaligned).
unsafe fn resume_entry(ops: &LsusOps, count: *mut u32, resolve: impl FnOnce() -> Target) -> i32 {
    if LIVE_HOLDS.load(Ordering::Acquire) == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    unsafe { resume_on(ops, resolve(), count) }
}

/// ntdll, NtSuspendThread(`handle`): 1 = held locally (`*count` = the previous count), 2 = a
/// thread object not learned yet (ntdll learns it with [`vmm_lsus_learn`] and asks again), 3 =
/// held MAXIMUM_SUSPEND_COUNT times locally (STATUS_SUSPEND_COUNT_EXCEEDED), 0 = Wine's path.
/// The count is the local one: a hold the server has (a debugger, another process) is not in it.
///
/// # Safety
/// `count` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_suspend(handle: u32, count: *mut u32) -> i32 {
    let Some(ops) = ops() else { return 0 };
    // SAFETY: the caller's contract.
    unsafe { suspend_on(ops, target(handle, SUSPEND_RESUME), count) }
}

/// ntdll, after ThreadBasicInformation of `handle` named a thread of this process with TEB
/// `teb`: re-reads ThreadBasicInformation itself (checking liveness, pid, tid and matching `teb`)
/// and remembers the object's (TEB, serial) when the handle still names the same thread. 1: the
/// pair is now cached.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lsus_learn(handle: u32, teb: u64) -> i32 {
    let Some(ops) = ops() else { return 0 };
    let Target::Miss(obj, hgen) = target(handle, SUSPEND_RESUME) else {
        return 0;
    };
    let Some(f) = QUERY_THREAD.get::<QueryThreadFn>() else {
        return 0;
    };
    let tbi = query_tbi(handle as u64, f);
    let Some((learned_teb, serial)) = learn_with(
        ops,
        obj,
        hgen,
        tbi,
        crate::obj::mirror::pid(),
        Some(teb),
        still_same(handle),
    ) else {
        return 0;
    };
    matches!(cached(obj), Some((t, s, _)) if t == learned_teb && s == serial) as i32
}

/// ntdll, NtResumeThread(`handle`): 0 immediately (before any mirror read or TBI) when
/// `LIVE_HOLDS == 0`; otherwise 1 = a local hold was released (`*count` = the
/// previous count), 2 = persistent transient handle publication (after one bounded serialization
/// round trip via `NtQueryInformationThread` and reread under the original generation), generation
/// change, or signal-mask acquisition failure on a cached hit (ntdll maps 2 to `STATUS_RETRY`;
/// `*count` and holds untouched; M-1: in explicit diagnostic mode a second concurrent odd update
/// past 64 spins after that single TBI can still surface `STATUS_RETRY` to Win32 `ResumeThread`),
/// 0 = Wine's path.
///
/// # Safety
/// `count` is null or writable for 4 bytes (may be unaligned).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_resume(handle: u32, count: *mut u32) -> i32 {
    let Some(ops) = ops() else { return 0 };
    // SAFETY: the caller's contract.
    unsafe {
        resume_entry(ops, count, || {
            // On odd/torn spin exhaustion (not known generation mismatch), issue one unguarded
            // original `get_thread_info` request solely as a serialization opportunity with the
            // single-threaded mirror publisher (even if the server denies query access), then
            // reread once under the originally sampled generation.
            target_from_obs(
                crate::obj::live_settled(
                    handle,
                    Some(|| {
                        if let Some(f) = QUERY_THREAD.get::<QueryThreadFn>() {
                            let _ = query_tbi(handle as u64, f);
                        }
                    }),
                ),
                SUSPEND_RESUME,
            )
        })
    }
}

/// ntdll, get_thread_context of `handle` (ARM64 machine): the x64 view of a parked thread.
/// `access` is the right the caller's handle must have (GET_CONTEXT; SET_CONTEXT for the read a
/// set starts with).
///
/// # Safety
/// `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_get_ec(handle: u32, access: u32, out: *mut EcView) -> i32 {
    let r = with_target(handle, access, |o, t, s| (o.get_ec)(t, s, out));
    STATS[S_CONTEXT].fetch_add((r == 1) as u64, Ordering::Relaxed);
    r
}

/// ntdll, set_thread_context of `handle` (ARM64 machine).
///
/// # Safety
/// `v` is readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_set_ec(handle: u32, v: *const EcView) -> i32 {
    let r = with_target(handle, SET_CONTEXT, |o, t, s| (o.set_ec)(t, s, v));
    STATS[S_CONTEXT].fetch_add((r == 1) as u64, Ordering::Relaxed);
    r
}

/// ntdll, get_thread_context of `handle` (I386 machine): the whole I386_CONTEXT.
///
/// # Safety
/// `out` has `size` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_get_i386(handle: u32, out: *mut u8, size: u32) -> i32 {
    let r = with_target(handle, GET_CONTEXT, |o, t, s| (o.get_i386)(t, s, out, size));
    STATS[S_CONTEXT].fetch_add((r == 1) as u64, Ordering::Relaxed);
    r
}

/// ntdll, set_thread_context of `handle` (I386 machine): the parts its ContextFlags name.
///
/// # Safety
/// `ctx` has `size` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lsus_set_i386(handle: u32, ctx: *const u8, size: u32) -> i32 {
    let Some(ops) = ops() else { return 0 };
    // SAFETY: the caller's contract.
    let r = unsafe { set_i386_on(ops, target(handle, SET_CONTEXT), ctx, size) };
    STATS[S_CONTEXT].fetch_add((r == 1) as u64, Ordering::Relaxed);
    r
}

/// Current local suspend count for resolved target `t` using `ops`. On a cache miss while local
/// holds are live (`may_have_local_holds`), `learn_tbi` fetches the target's
/// `ThreadBasicInformation` to recover from a 256-slot cache eviction; `still_same` verifies the
/// handle kept the same `(obj, hgen)` across the query and serial lookup before caching.
fn local_count_with(
    ops: &LsusOps,
    t: Target,
    may_have_local_holds: bool,
    own_pid: u32,
    learn_tbi: impl FnOnce() -> Option<Tbi>,
    still_same: impl Fn(u64, u32) -> bool,
) -> u32 {
    match t {
        Target::No | Target::Retry => 0,
        Target::Hit(obj, teb, serial) => {
            let Some(_guard) = SigGuard::acquire() else {
                return 0;
            };
            let mut n = 0u32;
            match (ops.count)(teb, serial, &mut n) {
                1 => n,
                -1 => {
                    drop_stale(obj, teb, serial);
                    0
                }
                _ => 0,
            }
        }
        Target::Miss(obj, hgen) => {
            if !may_have_local_holds {
                return 0;
            }
            let tbi = learn_tbi();
            let Some((teb, serial)) = learn_with(ops, obj, hgen, tbi, own_pid, None, still_same)
            else {
                return 0;
            };
            let Some(_guard) = SigGuard::acquire() else {
                return 0;
            };
            let mut n = 0u32;
            match (ops.count)(teb, serial, &mut n) {
                1 => n,
                -1 => {
                    drop_stale(obj, teb, serial);
                    0
                }
                _ => 0,
            }
        }
    }
}

// Diagnostic-only L-1: `target` passes no TBI serialization hook, so a transient odd/torn mirror
// read (`Target::Retry`) contributes 0 local holds during that window rather than multiplying TBIs.
fn local_count_for(handle: u32, learn_tbi: impl FnOnce() -> Option<Tbi>) -> u32 {
    let Some(ops) = ops() else { return 0 };
    let live = LIVE_HOLDS.load(Ordering::Acquire) != 0;
    local_count_with(
        ops,
        target(handle, QUERY_INFO | QUERY_LIMITED),
        live,
        crate::obj::mirror::pid(),
        learn_tbi,
        still_same(handle),
    )
}

/// Adjusts Wine's `NtQueryInformationThread` output in place for a successful
/// `ThreadSuspendCount` query by adding any local `suspfast` holds. Returns true when a nonzero
/// local hold count was added.
///
/// # Safety
/// When `status == STATUS_SUCCESS`, `class == THREAD_SUSPEND_COUNT`, `len == 4`, and
/// `!buf.is_null()`, `buf` must point to 4 readable and writable bytes.
unsafe fn adjust_thread_suspend_count(
    flags: u8,
    status: NtStatus,
    class: u32,
    buf: *mut u8,
    len: u32,
    local_count: impl FnOnce() -> u32,
) -> bool {
    if flags & F_FALLBACK != 0
        || status != STATUS_SUCCESS
        || class != THREAD_SUSPEND_COUNT
        || len != 4
        || buf.is_null()
    {
        return false;
    }
    let local = local_count();
    if local != 0 {
        // SAFETY: caller contract (Wine returned STATUS_SUCCESS for a 4-byte non-null buffer).
        unsafe {
            let srv = core::ptr::read_unaligned(buf.cast::<u32>());
            core::ptr::write_unaligned(buf.cast::<u32>(), srv.saturating_add(local));
        }
        true
    } else {
        false
    }
}

/// ntdll, `NtQueryInformationThread`: adds local `suspfast` suspend holds to
/// `ThreadSuspendCount`; every other class and every error return pass through from Wine.
///
/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_query_information_thread(
    handle: u64,
    class: u32,
    buf: *mut u8,
    len: u32,
    ret: *mut u32,
) -> NtStatus {
    let e = &QUERY_INFORMATION_THREAD;
    let f = e.flags();
    // SAFETY: installed entry, Wine's NtQueryInformationThread of this signature.
    let wine = unsafe { e.wine::<QueryThreadFn>() };
    // SAFETY: caller's arguments forwarded verbatim to Wine.
    let s = unsafe { wine(handle, class, buf, len, ret) };
    let local = || local_count_for(handle as u32, || query_tbi(handle, wine));
    // SAFETY: Wine just succeeded on `buf`/`len` if `s == STATUS_SUCCESS`.
    let adjusted = unsafe { adjust_thread_suspend_count(f, s, class, buf, len, local) };
    if f & F_COUNT != 0 {
        e.count(if adjusted {
            stats::RUST
        } else {
            stats::FALLBACK
        });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU32;

    static LSUS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const FAKE_TEBS: usize = 8;
    static FAKE_HOLDS: [AtomicU32; FAKE_TEBS] = [const { AtomicU32::new(0) }; FAKE_TEBS];
    static FAKE_DEAD: [AtomicBool; FAKE_TEBS] = [const { AtomicBool::new(false) }; FAKE_TEBS];
    static FAKE_FAIL_SUSPEND: AtomicBool = AtomicBool::new(false);
    static FAKE_SERIAL_TABLE: [[AtomicU64; 3]; 4] =
        [const { [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)] }; 4];

    fn pair(seed: u64) -> (u64, u64) {
        let used = |s: *const Slot| {
            [0x7f00_1234_5000u64, 0x10_0000, 0x55_0000, 0x7f00_9999_1000]
                .iter()
                .any(|&o| core::ptr::eq(slot_of(o), s))
        };
        let base = 0x4000_0000u64.wrapping_add(seed.wrapping_mul(0x100_0000));
        let a = (0u64..1 << 20)
            .map(|k| base + k * 0x40)
            .find(|&o| o != 0 && !used(slot_of(o)))
            .unwrap();
        let s = slot_of(a) as *const Slot;
        let b = (1u64..1 << 20)
            .map(|k| a + k * 0x40)
            .find(|&o| o != a && core::ptr::eq(slot_of(o), s))
            .unwrap();
        (a, b)
    }

    fn fake_reset() {
        for h in &FAKE_HOLDS {
            h.store(0, Ordering::Relaxed);
        }
        for d in &FAKE_DEAD {
            d.store(false, Ordering::Relaxed);
        }
        FAKE_FAIL_SUSPEND.store(false, Ordering::Relaxed);
        for row in &FAKE_SERIAL_TABLE {
            row[0].store(0, Ordering::Relaxed);
            row[1].store(0, Ordering::Relaxed);
            row[2].store(0, Ordering::Relaxed);
        }
    }

    fn fake_set_serial(idx: usize, teb: u64, tid: u64, serial: u64) {
        FAKE_SERIAL_TABLE[idx][0].store(teb, Ordering::Relaxed);
        FAKE_SERIAL_TABLE[idx][1].store(tid, Ordering::Relaxed);
        FAKE_SERIAL_TABLE[idx][2].store(serial, Ordering::Relaxed);
    }

    fn put(obj: u64, teb: u64, serial: u64) -> bool {
        extern "C" fn live(_: u64, _: u64, _: *mut u32) -> i32 {
            1
        }
        let ops = LsusOps {
            count: live,
            ..fake_ops()
        };
        put_with(&ops, obj, teb, serial)
    }

    fn fake_ops() -> LsusOps {
        extern "C" fn ser(_: u64) -> u64 {
            0
        }
        extern "C" fn ser_tid(teb: u64, tid: u64) -> u64 {
            for row in &FAKE_SERIAL_TABLE {
                if row[0].load(Ordering::Relaxed) == teb && row[1].load(Ordering::Relaxed) == tid {
                    return row[2].load(Ordering::Relaxed);
                }
            }
            0
        }
        extern "C" fn susp(teb: u64, _serial: u64, prev: *mut u32) -> i32 {
            let i = teb as usize;
            if i >= FAKE_TEBS || FAKE_DEAD[i].load(Ordering::Relaxed) {
                return -1;
            }
            if FAKE_FAIL_SUSPEND.load(Ordering::Relaxed) {
                return 0;
            }
            let p = FAKE_HOLDS[i].fetch_add(1, Ordering::AcqRel);
            if !prev.is_null() {
                // SAFETY: test buffer.
                unsafe { *prev = p };
            }
            1
        }
        extern "C" fn res(teb: u64, _serial: u64, prev: *mut u32) -> i32 {
            let i = teb as usize;
            if i >= FAKE_TEBS || FAKE_DEAD[i].load(Ordering::Relaxed) {
                return -1;
            }
            let mut cur = FAKE_HOLDS[i].load(Ordering::Acquire);
            loop {
                if cur == 0 {
                    return 0;
                }
                match FAKE_HOLDS[i].compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        if !prev.is_null() {
                            // SAFETY: test buffer.
                            unsafe { *prev = cur };
                        }
                        return 1;
                    }
                    Err(now) => cur = now,
                }
            }
        }
        extern "C" fn cnt(teb: u64, _serial: u64, out: *mut u32) -> i32 {
            let i = teb as usize;
            if i >= FAKE_TEBS || FAKE_DEAD[i].load(Ordering::Relaxed) {
                return -1;
            }
            if !out.is_null() {
                // SAFETY: test buffer.
                unsafe { *out = FAKE_HOLDS[i].load(Ordering::Acquire) };
            }
            1
        }
        extern "C" fn ge(_: u64, _: u64, _: *mut EcView) -> i32 {
            0
        }
        extern "C" fn se(_: u64, _: u64, _: *const EcView) -> i32 {
            0
        }
        extern "C" fn gi(_: u64, _: u64, _: *mut u8, _: u32) -> i32 {
            0
        }
        extern "C" fn si(_: u64, _: u64, _: *const u8, _: u32) -> i32 {
            0
        }
        LsusOps {
            size: core::mem::size_of::<LsusOps>(),
            serial: ser,
            suspend: susp,
            resume: res,
            get_ec: ge,
            set_ec: se,
            get_i386: gi,
            set_i386: si,
            count: cnt,
            serial_tid: ser_tid,
        }
    }

    #[test]
    fn cache_fills_reads_and_drops_only_its_own_pair() {
        let obj = 0x7f00_1234_5000;
        assert_eq!(cached(obj), None);
        assert!(put(obj, 0x1000, 77));
        assert_eq!(cached(obj).map(|(t, s, _)| (t, s)), Some((0x1000, 77)));
        // a stale drop of another pair leaves it
        drop_stale(obj, 0x1000, 78);
        assert_eq!(cached(obj).map(|(t, s, _)| (t, s)), Some((0x1000, 77)));
        drop_stale(obj, 0x1000, 77);
        assert_eq!(cached(obj), None);
    }

    #[test]
    fn a_colliding_object_is_a_miss_not_a_wrong_thread() {
        // two objects in one slot: the later one owns it, the earlier one misses
        let a = 0x10_0000u64;
        let s = slot_of(a) as *const Slot;
        let b = (1u64..1 << 20)
            .map(|k| a + k * 0x40)
            .find(|&o| core::ptr::eq(slot_of(o), s))
            .unwrap();
        assert!(put(a, 0x2000, 1));
        assert!(put(b, 0x3000, 2));
        assert_eq!(cached(a), None);
        assert_eq!(cached(b).map(|(t, s, _)| (t, s)), Some((0x3000, 2)));
        put(b, 0, 0);
    }

    #[test]
    fn a_slot_being_written_is_not_read_or_written() {
        let obj = 0x55_0000u64;
        assert!(put(obj, 0x4000, 3));
        let s = slot_of(obj);
        let a = s.state.load(Ordering::Relaxed);
        let odd = (seq_of(a).wrapping_add(1) as u64) << 32;
        s.state.store(odd, Ordering::Relaxed);
        assert_eq!(cached(obj), None);
        assert!(!put(obj, 0x5000, 4));
        unpin(obj, 0x4000, 3);
        assert_eq!(s.state.load(Ordering::Relaxed), odd);
        s.state.store(a, Ordering::Relaxed);
        assert_eq!(cached(obj).map(|(t, s, _)| (t, s)), Some((0x4000, 3)));
        put(obj, 0, 0);
    }

    #[test]
    fn off_serves_nothing() {
        // the switch is off in tests: every entry falls back to Wine's path
        assert_eq!(vmm_lsus_on(), 0);
        // SAFETY: null counts are allowed.
        unsafe {
            assert_eq!(vmm_lsus_suspend(0x44, core::ptr::null_mut()), 0);
            assert_eq!(vmm_lsus_resume(0x44, core::ptr::null_mut()), 0);
        }
        assert_eq!(vmm_lsus_learn(0x44, 0x1000), 0);
        // pseudo-handles are never served
        assert_eq!(target(-2i32 as u32, SUSPEND_RESUME), Target::No);
    }

    /// vmmate_nt.h declares the view and the entries ntdll calls as this module has them.
    #[test]
    fn header_matches() {
        const HEADER: &str = include_str!("../../../../engine/nt/vmmate_nt.h");
        assert!(HEADER.contains(
            "struct vmm_lsus_ec\n{\n    uint64_t x[29], fp, lr, sp, pc;\n    uint32_t cpsr, pad;\n    uint64_t v[32][2];\n    uint32_t fpsr, fpcr;\n};"
        ));
        for decl in [
            "int32_t vmm_lsus_set_ops(const struct vmm_lsus_ops *ops);",
            "uint32_t vmm_lsus_on(void);",
            "int32_t vmm_lsus_suspend(uint32_t handle, uint32_t *count);",
            "int32_t vmm_lsus_learn(uint32_t handle, uint64_t teb);",
            "int32_t vmm_lsus_resume(uint32_t handle, uint32_t *count);",
            "int32_t vmm_lsus_get_ec(uint32_t handle, uint32_t access, struct vmm_lsus_ec *out);",
            "int32_t vmm_lsus_set_ec(uint32_t handle, const struct vmm_lsus_ec *v);",
            "int32_t vmm_lsus_get_i386(uint32_t handle, uint8_t *out, uint32_t size);",
            "int32_t vmm_lsus_set_i386(uint32_t handle, const uint8_t *ctx, uint32_t size);",
        ] {
            assert!(HEADER.contains(decl), "{decl}");
        }
    }

    #[test]
    fn short_tables_are_refused() {
        extern "C" fn z1(_: u64) -> u64 {
            0
        }
        extern "C" fn z2(_: u64, _: u64) -> u64 {
            0
        }
        extern "C" fn z3(_: u64, _: u64, _: *mut u32) -> i32 {
            0
        }
        extern "C" fn ge(_: u64, _: u64, _: *mut EcView) -> i32 {
            0
        }
        extern "C" fn se(_: u64, _: u64, _: *const EcView) -> i32 {
            0
        }
        extern "C" fn gi(_: u64, _: u64, _: *mut u8, _: u32) -> i32 {
            0
        }
        extern "C" fn si(_: u64, _: u64, _: *const u8, _: u32) -> i32 {
            0
        }
        let o = LsusOps {
            size: 8,
            serial: z1,
            suspend: z3,
            resume: z3,
            get_ec: ge,
            set_ec: se,
            get_i386: gi,
            set_i386: si,
            count: z3,
            serial_tid: z2,
        };
        // SAFETY: a local table, refused before it is stored.
        assert_eq!(unsafe { vmm_lsus_set_ops(&o) }, 0);
        // SAFETY: null is allowed.
        assert_eq!(unsafe { vmm_lsus_set_ops(core::ptr::null()) }, 0);
    }

    #[test]
    fn nine_field_table_is_refused() {
        #[repr(C)]
        struct OldOps {
            size: usize,
            _fields: [usize; 8],
        }
        let old = OldOps {
            size: core::mem::size_of::<OldOps>(),
            _fields: [0; 8],
        };
        assert_eq!(old.size, 9 * core::mem::size_of::<usize>());
        // SAFETY: `vmm_lsus_set_ops` reads only the leading `size` word before refusing.
        let r = unsafe { vmm_lsus_set_ops((&raw const old).cast::<LsusOps>()) };
        assert_eq!(r, 0);
    }

    #[test]
    fn query_tbi_rejects_high_pid_bits() {
        unsafe extern "C" fn fake_qit(
            handle: u64,
            class: u32,
            buf: *mut u8,
            len: u32,
            _: *mut u32,
        ) -> NtStatus {
            assert_eq!(class, THREAD_BASIC_INFORMATION);
            assert_eq!(len, 48);
            let raw: [u64; 6] = [STATUS_PENDING as u64, 0x7000_1000, handle, 0x55, 0, 0];
            // SAFETY: 48-byte buffer passed by `query_tbi`.
            unsafe { core::ptr::copy_nonoverlapping(raw.as_ptr().cast::<u8>(), buf, 48) };
            STATUS_SUCCESS
        }
        assert_eq!(query_tbi((1u64 << 32) | 42, fake_qit), None);
        assert_eq!(
            query_tbi(42, fake_qit),
            Some(Tbi {
                exit: STATUS_PENDING,
                teb: 0x7000_1000,
                pid: 42,
                tid: 0x55,
            })
        );
    }

    #[test]
    fn wanted_tracks_suspfast_switch() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            crate::config::Config::from_env(&|k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.as_bytes())
            })
        };
        let gate = QUERY_INFORMATION_THREAD
            .gate
            .expect("QUERY_INFORMATION_THREAD must be gated");
        let check = |vars: &'static [(&'static str, &'static str)], expect: bool| {
            let c = cfg(vars);
            assert_eq!(wanted(&c), expect, "wanted({vars:?})");
            assert_eq!(gate(&c), expect, "entry.gate({vars:?})");
        };

        // Default, standalone kill/off/fallback, unrelated token, wildcards, and wrong case stay off.
        check(&[], false);
        check(&[("VMMATE_NT_OFF", "suspfast")], false);
        check(&[("VMMATE_NT_OFF", "all")], false);
        check(&[("VMMATE_NT_OFF", "NtQueryInformationThread")], false);
        check(&[("VMMATE_NT", "0")], false);
        check(&[("VMMATE_NT_EXC", "0")], false);
        check(&[("VMMATE_NT_ONLY", "NtYieldExecution")], false);
        check(&[("VMMATE_NT_FALLBACK", "NtQueryInformationThread")], false);
        check(&[("VMMATE_NT_FALLBACK", "all")], false);
        check(&[("VMMATE_NT_ON", "file_condrv")], false);
        check(&[("VMMATE_NT_ON", "all")], false);
        check(&[("VMMATE_NT_ON", "ALL")], false);
        check(&[("VMMATE_NT_ON", "*")], false);
        check(&[("VMMATE_NT_ON", "1")], false);
        check(&[("VMMATE_NT_ON", "SUSPFAST")], false);
        check(&[("VMMATE_NT_ON", "Suspfast")], false);

        // Explicit case-sensitive token enables (standalone, comma list, space list).
        check(&[("VMMATE_NT_ON", "suspfast")], true);
        check(&[("VMMATE_NT_ON", "file_condrv, suspfast")], true);
        check(&[("VMMATE_NT_ON", "file_condrv suspfast")], true);
        check(
            &[
                ("VMMATE_NT_ON", "suspfast"),
                ("VMMATE_NT_ONLY", "suspfast,NtQueryInformationThread"),
            ],
            true,
        );
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_ONLY", "all")],
            true,
        );

        // Explicit + kill, global/family off, ONLY denying query or suspfast, and forced fallback.
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_OFF", "suspfast")],
            false,
        );
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_OFF", "all")],
            false,
        );
        check(
            &[
                ("VMMATE_NT_ON", "suspfast"),
                ("VMMATE_NT_OFF", "NtQueryInformationThread"),
            ],
            false,
        );
        check(&[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT", "0")], false);
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_EXC", "0")],
            false,
        );
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_ONLY", "suspfast")],
            false,
        );
        check(
            &[
                ("VMMATE_NT_ON", "suspfast"),
                ("VMMATE_NT_ONLY", "NtQueryInformationThread"),
            ],
            false,
        );
        check(
            &[
                ("VMMATE_NT_ON", "suspfast"),
                ("VMMATE_NT_ONLY", "NtYieldExecution"),
            ],
            false,
        );
        check(
            &[
                ("VMMATE_NT_ON", "suspfast"),
                ("VMMATE_NT_FALLBACK", "NtQueryInformationThread"),
            ],
            false,
        );
        check(
            &[("VMMATE_NT_ON", "suspfast"), ("VMMATE_NT_FALLBACK", "all")],
            false,
        );

        // Table 0 install check using a local Entry (no global state mutation): requires wanted,
        // an installed id, and no F_FALLBACK flag.
        let on = cfg(&[("VMMATE_NT_ON", "suspfast")]);
        let local = Entry::new(
            "NtQueryInformationThread",
            Family::Exc,
            0,
            5,
            false,
            Handler(nt_query_information_thread as *const ()),
        )
        .gated(wanted);
        assert!(!enable_for_install(&on, &local));
        local.id.store(1, Ordering::Relaxed);
        assert!(enable_for_install(&on, &local));
        local.flags.store(F_FALLBACK, Ordering::Relaxed);
        assert!(!enable_for_install(&on, &local));
        local.flags.store(0, Ordering::Relaxed);
        assert!(!enable_for_install(&cfg(&[]), &local));
        assert!(!enable_for_install(
            &cfg(&[("VMMATE_NT_ON", "all")]),
            &local
        ));
    }

    #[test]
    fn local_count_with_reads_cached_drops_stale_and_recovers_miss() {
        static RET: AtomicU32 = AtomicU32::new(0);
        static STALE: AtomicBool = AtomicBool::new(false);
        extern "C" fn ser(teb: u64) -> u64 {
            if teb == 0x7000_a000 { 0x42 } else { 0 }
        }
        extern "C" fn ser_tid(teb: u64, tid: u64) -> u64 {
            if teb == 0x7000_a000 && tid == 0x11 {
                0x42
            } else {
                0
            }
        }
        extern "C" fn z3(_: u64, _: u64, _: *mut u32) -> i32 {
            0
        }
        extern "C" fn ge(_: u64, _: u64, _: *mut EcView) -> i32 {
            0
        }
        extern "C" fn se(_: u64, _: u64, _: *const EcView) -> i32 {
            0
        }
        extern "C" fn gi(_: u64, _: u64, _: *mut u8, _: u32) -> i32 {
            0
        }
        extern "C" fn si(_: u64, _: u64, _: *const u8, _: u32) -> i32 {
            0
        }
        extern "C" fn cnt(teb: u64, serial: u64, out: *mut u32) -> i32 {
            if STALE.load(Ordering::Relaxed) || teb != 0x7000_a000 || serial != 0x42 {
                return -1;
            }
            // SAFETY: local test buffer.
            unsafe { *out = RET.load(Ordering::Relaxed) };
            1
        }
        let ops = LsusOps {
            size: core::mem::size_of::<LsusOps>(),
            serial: ser,
            suspend: z3,
            resume: z3,
            get_ec: ge,
            set_ec: se,
            get_i386: gi,
            set_i386: si,
            count: cnt,
            serial_tid: ser_tid,
        };

        const OBJ: u64 = 0x7f00_9999_1000;
        const TEB: u64 = 0x7000_a000;
        const PID: u32 = 42;
        let tbi = Tbi {
            exit: STATUS_PENDING,
            teb: TEB,
            pid: PID,
            tid: 0x11,
        };
        assert!(put(OBJ, TEB, 0x42));
        RET.store(2, Ordering::Relaxed);
        STALE.store(false, Ordering::Relaxed);

        // Target::No -> 0
        assert_eq!(
            local_count_with(&ops, Target::No, true, PID, || Some(tbi), |_, _| true),
            0
        );
        // Target::Hit -> returns local count
        assert_eq!(
            local_count_with(
                &ops,
                Target::Hit(OBJ, TEB, 0x42),
                false,
                PID,
                || None,
                |_, _| true
            ),
            2
        );
        // Stale serial (-1) drops the cache entry and returns 0
        STALE.store(true, Ordering::Relaxed);
        assert_eq!(
            local_count_with(
                &ops,
                Target::Hit(OBJ, TEB, 0x42),
                false,
                PID,
                || None,
                |_, _| true
            ),
            0
        );
        assert_eq!(cached(OBJ), None);

        // Cache miss with no live local holds skips learn_tbi
        STALE.store(false, Ordering::Relaxed);
        let mut called = false;
        assert_eq!(
            local_count_with(
                &ops,
                Target::Miss(OBJ, 7),
                false,
                PID,
                || {
                    called = true;
                    Some(tbi)
                },
                |_, _| true,
            ),
            0
        );
        assert!(!called);

        // Cache miss where handle was closed/reused across learn_tbi must not poison CACHE
        assert_eq!(
            local_count_with(
                &ops,
                Target::Miss(OBJ, 7),
                true,
                PID,
                || Some(tbi),
                |_, _| false
            ),
            0
        );
        assert_eq!(cached(OBJ), None);

        // Cache miss while local holds are live recovers via learn_tbi and repopulates CACHE
        assert_eq!(
            local_count_with(
                &ops,
                Target::Miss(OBJ, 7),
                true,
                PID,
                || {
                    called = true;
                    Some(tbi)
                },
                |o, g| o == OBJ && g == 7,
            ),
            2
        );
        assert!(called);
        assert_eq!(cached(OBJ).map(|(t, s, _)| (t, s)), Some((TEB, 0x42)));
        put(OBJ, 0, 0);
    }

    #[test]
    fn a_held_entry_survives_a_colliding_learn() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, b) = pair(1);
        assert!(put(a, 1, 10));
        let (teb, ser, _) = cached(a).unwrap();
        let mut prev = 99u32;
        // SAFETY: local buffer.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, teb, ser), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 0);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);

        assert!(!put_with(&ops, b, 2, 20));
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Miss(b, 1), core::ptr::null_mut()) };
        assert_eq!(r, 0);
        assert_eq!(cached(a).map(|(t, s, _)| (t, s)), Some((1, 10)));

        let (teb, ser, _) = cached(a).unwrap();
        // SAFETY: local buffer.
        let r = unsafe { resume_on(&ops, Target::Hit(a, teb, ser), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert!(put_with(&ops, b, 2, 20));
        assert_eq!(cached(b).map(|(t, s, _)| (t, s)), Some((2, 20)));
        put(b, 0, 0);
    }

    #[test]
    fn nested_holds_keep_the_entry_until_the_last_resume() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, b) = pair(2);
        assert!(put(a, 1, 11));

        for expected_prev in [0u32, 1] {
            let (teb, ser, _) = cached(a).unwrap();
            let mut prev = 99u32;
            // SAFETY: local buffer.
            let r = unsafe { suspend_on(&ops, Target::Hit(a, teb, ser), &mut prev) };
            assert_eq!(r, 1);
            assert_eq!(prev, expected_prev);
        }
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 2);

        let (teb, ser, _) = cached(a).unwrap();
        let mut prev = 99u32;
        // SAFETY: local buffer.
        let r = unsafe { resume_on(&ops, Target::Hit(a, teb, ser), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 2);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert!(!put_with(&ops, b, 2, 22));

        let (teb, ser, _) = cached(a).unwrap();
        // SAFETY: local buffer.
        let r = unsafe { resume_on(&ops, Target::Hit(a, teb, ser), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert!(put_with(&ops, b, 2, 22));
        put(b, 0, 0);
    }

    #[test]
    fn a_failed_suspend_unpins() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        FAKE_FAIL_SUSPEND.store(true, Ordering::Relaxed);
        let ops = fake_ops();
        let (a, _) = pair(3);
        assert!(put(a, 1, 13));
        let holds_before = LIVE_HOLDS.load(Ordering::Acquire);
        let (teb, ser, _) = cached(a).unwrap();
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, teb, ser), core::ptr::null_mut()) };
        assert_eq!(r, 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), holds_before);
        put(a, 0, 0);
    }

    #[test]
    fn a_dead_holders_entry_is_reclaimed_and_its_late_unpin_is_ignored() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let (a, b) = pair(4);
        assert!(put(a, 1, 14));
        let (teb, ser, _) = pin(a).unwrap();
        assert_eq!((teb, ser), (1, 14));
        FAKE_DEAD[1].store(true, Ordering::Relaxed);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        clear_exact(a, 1, 14);
        assert_eq!(cached(a), None);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);

        assert!(put(b, 2, 24));
        let (b_teb, b_ser, _) = pin(b).unwrap();
        assert_eq!(pins_of(slot_of(b).state.load(Ordering::Acquire)), 1);
        unpin(a, teb, ser);
        assert_eq!(pins_of(slot_of(b).state.load(Ordering::Acquire)), 1);

        unpin(b, b_teb, b_ser);
        assert_eq!(pins_of(slot_of(b).state.load(Ordering::Acquire)), 0);
        put(b, 0, 0);
    }

    #[test]
    fn delayed_resume_after_relearn_unpins_current_generation() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, b) = pair(7);
        assert!(put(a, 1, 17));
        let (teb, ser, seq1) = cached(a).unwrap();
        let old_hit = Target::Hit(a, teb, ser);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);

        // Evict A via colliding B, then re-learn A with the same (teb, serial) at a newer seq.
        assert!(put(b, 2, 27));
        assert_eq!(cached(a), None);
        assert!(put(a, 1, 17));
        let (_, _, seq2) = cached(a).unwrap();
        assert_ne!(seq2, seq1);

        let mut prev = 99u32;
        // SAFETY: local buffer.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, 1, 17), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert!(!put_with(&ops, b, 2, 27));

        // Delayed resume using the Hit captured before eviction/re-learn still unpins.
        // SAFETY: local buffer.
        let r = unsafe { resume_on(&ops, old_hit, &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert!(put_with(&ops, b, 2, 27));
        assert_eq!(cached(b).map(|(t, s, _)| (t, s)), Some((2, 27)));
        put(b, 0, 0);
    }

    #[test]
    fn stale_identity_cannot_unpin_or_suspend_replacement() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, _) = pair(8);
        assert!(put(a, 1, 18));
        assert!(pin(a).is_some());
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        // Same obj with a different serial or TEB must not unpin.
        unpin(a, 1, 19);
        unpin(a, 2, 18);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        // suspend_on with a stale Hit refuses, undoes its own pin, and falls back (0).
        let holds_before = LIVE_HOLDS.load(Ordering::Acquire);
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, 1, 19), core::ptr::null_mut()) };
        assert_eq!(r, 0);
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, 2, 18), core::ptr::null_mut()) };
        assert_eq!(r, 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), holds_before);

        unpin(a, 1, 18);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        put(a, 0, 0);
    }

    #[test]
    fn stale_reclaim_via_learn_put_and_miss() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, b) = pair(9);
        const PID: u32 = 100;
        fake_set_serial(0, 2, 0x202, 29);
        let tbi_b = Tbi {
            exit: STATUS_PENDING,
            teb: 2,
            pid: PID,
            tid: 0x202,
        };

        assert!(put_with(&ops, a, 1, 19));
        let mut prev = 99u32;
        // SAFETY: local buffer.
        let r = unsafe { suspend_on(&ops, Target::Hit(a, 1, 19), &mut prev) };
        assert_eq!(r, 1);
        assert_eq!(prev, 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        // Live occupant: put_with, Miss, and learn_with all refuse eviction.
        assert!(!put_with(&ops, b, 2, 29));
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Miss(b, 1), core::ptr::null_mut()) };
        assert_eq!(r, 0);
        assert_eq!(
            learn_with(&ops, b, 1, Some(tbi_b), PID, Some(2), |_, _| true),
            Some((2, 29))
        );
        assert_eq!(cached(a).map(|(t, s, _)| (t, s)), Some((1, 19)));
        assert_eq!(cached(b), None);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        // Dead occupant: Miss asks to learn (2), and learn_with reclaims the slot via put_with.
        FAKE_DEAD[1].store(true, Ordering::Relaxed);
        // SAFETY: null count allowed.
        let r = unsafe { suspend_on(&ops, Target::Miss(b, 1), core::ptr::null_mut()) };
        assert_eq!(r, 2);
        assert_eq!(
            learn_with(&ops, b, 1, Some(tbi_b), PID, Some(2), |_, _| true),
            Some((2, 29))
        );
        assert_eq!(cached(b).map(|(t, s, _)| (t, s)), Some((2, 29)));
        assert_eq!(pins_of(slot_of(b).state.load(Ordering::Acquire)), 0);

        // Direct put_with dead reclaim: pin B, mark B dead, replace with A (new serial), and check
        // stale unpin of B cannot touch A's pin.
        assert!(pin(b).is_some());
        FAKE_DEAD[2].store(true, Ordering::Relaxed);
        assert!(put_with(&ops, a, 3, 39));
        assert_eq!(cached(a).map(|(t, s, _)| (t, s)), Some((3, 39)));
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert!(pin(a).is_some());
        unpin(b, 2, 29);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        unpin(a, 3, 39);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        put(a, 0, 0);
        LIVE_HOLDS.fetch_sub(1, Ordering::Release);
    }

    #[test]
    fn pins_and_writers_race() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let (a, b) = pair(5);
        assert!(put(a, 1, 15));

        let mut threads = std::vec::Vec::with_capacity(4);
        for _ in 0..2 {
            threads.push(std::thread::spawn(move || {
                for _ in 0..12_500 {
                    if let Some((teb, ser, seq)) = pin(a) {
                        assert_eq!((teb, ser), (1, 15));
                        assert_eq!(cached(a), Some((1, 15, seq)));
                        unpin(a, teb, ser);
                    }
                }
            }));
        }
        for _ in 0..2 {
            threads.push(std::thread::spawn(move || {
                for _ in 0..12_500 {
                    if put(b, 2, 25) {
                        while !put(a, 1, 15) {
                            if cached(a).is_some() {
                                break;
                            }
                            std::thread::yield_now();
                        }
                    }
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        put(a, 0, 0);
    }

    #[test]
    fn learn_refuses_a_dead_thread_a_reused_teb_and_a_reused_handle() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, _) = pair(6);
        const PID: u32 = 100;
        const TEB: u64 = 1;
        const TID: u64 = 0x101;
        const SER: u64 = 0x55;
        fake_set_serial(0, TEB, TID, SER);
        let good = Tbi {
            exit: STATUS_PENDING,
            teb: TEB,
            pid: PID,
            tid: TID,
        };

        assert_eq!(
            learn_with(
                &ops,
                a,
                1,
                Some(Tbi { exit: 0, ..good }),
                PID,
                Some(TEB),
                |_, _| true,
            ),
            None
        );
        assert_eq!(cached(a), None);

        assert_eq!(
            learn_with(
                &ops,
                a,
                1,
                Some(Tbi {
                    tid: TID + 1,
                    ..good
                }),
                PID,
                Some(TEB),
                |_, _| true,
            ),
            None
        );
        assert_eq!(cached(a), None);

        assert_eq!(
            learn_with(&ops, a, 1, Some(good), PID, Some(TEB), |_, _| false),
            None
        );
        assert_eq!(cached(a), None);

        assert_eq!(
            learn_with(
                &ops,
                a,
                1,
                Some(Tbi {
                    pid: PID + 1,
                    ..good
                }),
                PID,
                Some(TEB),
                |_, _| true,
            ),
            None
        );
        assert_eq!(cached(a), None);

        assert_eq!(
            learn_with(&ops, a, 1, Some(good), PID, Some(TEB + 1), |_, _| true),
            None
        );
        assert_eq!(cached(a), None);

        let same = |o: u64, g: u32| o == a && g == 7;
        assert_eq!(
            learn_with(&ops, a, 7, Some(good), PID, Some(TEB), same),
            Some((TEB, SER))
        );
        assert_eq!(cached(a).map(|(t, s, _)| (t, s)), Some((TEB, SER)));
        put(a, 0, 0);
    }

    #[test]
    fn query_information_thread_adjusts_suspend_count_only_on_success() {
        const STATUS_INVALID_HANDLE: NtStatus = 0xc000_0008;
        const STATUS_INFO_LENGTH_MISMATCH: NtStatus = 0xc000_0004;
        const STATUS_ACCESS_VIOLATION: NtStatus = 0xc000_0005;

        unsafe extern "C" fn fake_wine(
            handle: u64,
            class: u32,
            buf: *mut u8,
            len: u32,
            ret: *mut u32,
        ) -> NtStatus {
            if class == THREAD_SUSPEND_COUNT {
                if len != 4 {
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                if buf.is_null() {
                    return STATUS_ACCESS_VIOLATION;
                }
                if handle == 0 {
                    return STATUS_INVALID_HANDLE;
                }
                // handle == 0x20 simulates server suspend count 1, others 0
                let srv: u32 = if handle == 0x20 { 1 } else { 0 };
                // SAFETY: test buffer of 4 bytes.
                unsafe { core::ptr::write_unaligned(buf.cast::<u32>(), srv) };
                return STATUS_SUCCESS;
            }
            if !ret.is_null() {
                // SAFETY: test buffer.
                unsafe { *ret = 48 };
            }
            STATUS_SUCCESS
        }

        let run = |flags: u8,
                   handle: u64,
                   class: u32,
                   buf: *mut u8,
                   len: u32,
                   ret: *mut u32,
                   local: &mut dyn FnMut() -> u32| {
            // SAFETY: fake_wine validates buffer/len before writing; adjust_thread_suspend_count
            // only writes when fake_wine succeeded for a 4-byte non-null ThreadSuspendCount buffer.
            unsafe {
                let s = fake_wine(handle, class, buf, len, ret);
                let adj = adjust_thread_suspend_count(flags, s, class, buf, len, local);
                (s, adj)
            }
        };

        // Local-only sequence: 0 -> 1 -> 2 -> 1 -> 0 (exception.c:10041/10047/10053)
        for local in [0u32, 1, 2, 1, 0] {
            let mut out = 0xdead_beefu32;
            let (s, adj) = run(
                0,
                0x10,
                THREAD_SUSPEND_COUNT,
                (&raw mut out).cast(),
                4,
                core::ptr::null_mut(),
                &mut || local,
            );
            assert_eq!(s, STATUS_SUCCESS);
            assert_eq!(out, local);
            assert_eq!(adj, local != 0);
        }

        // Mixed server (1) + local (2) -> 3
        let mut out = 0u32;
        let (s, adj) = run(
            0,
            0x20,
            THREAD_SUSPEND_COUNT,
            (&raw mut out).cast(),
            4,
            core::ptr::null_mut(),
            &mut || 2,
        );
        assert_eq!((s, out, adj), (STATUS_SUCCESS, 3, true));

        // Forced fallback leaves Wine's count unchanged
        let mut out = 99u32;
        let (s, adj) = run(
            F_FALLBACK,
            0x10,
            THREAD_SUSPEND_COUNT,
            (&raw mut out).cast(),
            4,
            core::ptr::null_mut(),
            &mut || 5,
        );
        assert_eq!((s, out, adj), (STATUS_SUCCESS, 0, false));

        // Invalid handle / bad length / null buffer keep Wine's exact error and leave out/ret untouched
        let mut out = 10u32;
        let mut rlen = 123u32;
        assert_eq!(
            run(
                0,
                0,
                THREAD_SUSPEND_COUNT,
                (&raw mut out).cast(),
                4,
                &raw mut rlen,
                &mut || 5,
            ),
            (STATUS_INVALID_HANDLE, false)
        );
        assert_eq!((out, rlen), (10, 123));

        assert_eq!(
            run(
                0,
                0x10,
                THREAD_SUSPEND_COUNT,
                (&raw mut out).cast(),
                2,
                &raw mut rlen,
                &mut || 5,
            ),
            (STATUS_INFO_LENGTH_MISMATCH, false)
        );
        assert_eq!((out, rlen), (10, 123));

        assert_eq!(
            run(
                0,
                0x10,
                THREAD_SUSPEND_COUNT,
                core::ptr::null_mut(),
                4,
                core::ptr::null_mut(),
                &mut || 5,
            ),
            (STATUS_ACCESS_VIOLATION, false)
        );

        // Non-ThreadSuspendCount class passes straight through without calling local_count
        let mut called = false;
        let mut rlen = 0u32;
        let (s, adj) = run(
            0,
            0x10,
            THREAD_BASIC_INFORMATION,
            core::ptr::null_mut(),
            48,
            &raw mut rlen,
            &mut || {
                called = true;
                5
            },
        );
        assert_eq!((s, adj, rlen, called), (STATUS_SUCCESS, false, 48, false));
    }

    #[test]
    fn nt_query_information_thread_is_served_for_suspfast() {
        let entry = crate::ENTRIES
            .iter()
            .find(|e| core::ptr::eq(**e, &QUERY_INFORMATION_THREAD))
            .expect("QUERY_INFORMATION_THREAD must remain in ENTRIES");
        assert_eq!(entry.name, "NtQueryInformationThread");
        assert_eq!(entry.family, Family::Exc);
        assert_eq!(entry.table, 0);
        assert!(entry.gate.is_some());
        let imp = crate::IMPORTS
            .iter()
            .find(|i| core::ptr::eq(**i, &QUERY_THREAD))
            .expect("QUERY_THREAD must remain in IMPORTS");
        assert_eq!(imp.name, "NtQueryInformationThread");
        assert_eq!(imp.table, 0);
    }

    /// Mirrors ntdll:exception i386 lines 12293 and 12299 (test_context_exception_request):
    /// an i386 context from op_get_i386 must carry CONTEXT_EXCEPTION_REPORTING so
    /// context_to_server/context_from_server populate SERVER_CTX_EXEC_SPACE (USERMODE).
    #[test]
    fn i386_exception_reporting_flags_round_trip() {
        use crate::fault::context::{
            CONTEXT_EXCEPTION_ACTIVE, CONTEXT_EXCEPTION_REPORTING, CONTEXT_EXCEPTION_REQUEST,
            CONTEXT_I386, CONTEXT_SERVICE_ACTIVE, ContextData, I386Context, from_server, machine,
            sctx, to_server, x86f,
        };
        const CONTROL: u32 = CONTEXT_I386 | x86f::CONTROL;
        let expected = CONTROL | CONTEXT_EXCEPTION_REQUEST | CONTEXT_EXCEPTION_REPORTING;

        // SAFETY: plain integer C struct.
        let mut src: I386Context = unsafe { core::mem::zeroed() };
        src.context_flags = CONTEXT_I386
            | x86f::CONTROL
            | x86f::INTEGER
            | x86f::SEGMENTS
            | x86f::FLOATING_POINT
            | x86f::EXTENDED_REGISTERS
            | x86f::DEBUG_REGISTERS
            | CONTEXT_EXCEPTION_REPORTING;
        src.eip = 0x0040_1234;

        let mut srv = ContextData::zeroed();
        // SAFETY: valid I386Context without XSTATE.
        let r = unsafe {
            to_server(
                &mut srv,
                machine::I386,
                (&raw const src).cast(),
                machine::I386,
            )
        };
        assert_eq!(r, 0);
        assert_ne!(srv.flags() & sctx::EXEC_SPACE, 0);

        for (req_flags, want) in [
            // Plain CONTEXT_CONTROL without CONTEXT_EXCEPTION_REQUEST stays plain.
            (CONTROL, CONTROL),
            // exception.c:12293: CONTEXT_CONTROL | CONTEXT_EXCEPTION_REQUEST -> sets REPORTING.
            (CONTROL | CONTEXT_EXCEPTION_REQUEST, expected),
            // exception.c:12299: stale SERVICE_ACTIVE | EXCEPTION_ACTIVE must be cleared.
            (
                CONTROL
                    | CONTEXT_EXCEPTION_REQUEST
                    | CONTEXT_EXCEPTION_REPORTING
                    | CONTEXT_SERVICE_ACTIVE
                    | CONTEXT_EXCEPTION_ACTIVE,
                expected,
            ),
        ] {
            let mut masked = srv;
            let mask = if req_flags & CONTEXT_EXCEPTION_REQUEST != 0 {
                sctx::CONTROL | sctx::EXEC_SPACE
            } else {
                sctx::CONTROL
            };
            masked.w32(ContextData::FLAGS, masked.flags() & mask);
            // SAFETY: plain integer C struct.
            let mut dst: I386Context = unsafe { core::mem::zeroed() };
            dst.context_flags = req_flags;
            // SAFETY: valid I386Context without XSTATE.
            let r = unsafe { from_server((&raw mut dst).cast(), &masked, machine::I386) };
            assert_eq!(r, 0);
            assert_eq!(dst.context_flags, want, "req_flags={req_flags:#x}");
            assert_eq!(dst.eip, 0x0040_1234);
        }
    }

    fn sig_blocked_opt(sig: libc::c_int) -> Option<bool> {
        // SAFETY: plain libc calls on a local sigset_t; null new set reads the current mask.
        unsafe {
            let mut cur: libc::sigset_t = core::mem::zeroed();
            if libc::pthread_sigmask(libc::SIG_BLOCK, core::ptr::null(), &mut cur) != 0 {
                return None;
            }
            Some(libc::sigismember(&cur, sig) == 1)
        }
    }

    fn async_all_blocked() -> bool {
        [libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGINT]
            .into_iter()
            .all(|sig| sig_blocked_opt(sig) == Some(true))
    }

    fn sig_blocked(sig: libc::c_int) -> bool {
        sig_blocked_opt(sig).expect("pthread_sigmask read")
    }

    #[test]
    fn sig_guard_blocks_async_signals_restores_prior_mask_and_fails_closed() {
        use core::sync::atomic::AtomicUsize;

        struct MaskRestore(libc::sigset_t);
        impl Drop for MaskRestore {
            fn drop(&mut self) {
                // SAFETY: restores the test thread's original signal mask.
                unsafe {
                    libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, core::ptr::null_mut());
                }
            }
        }
        struct FailMaskReset;
        impl Drop for FailMaskReset {
            fn drop(&mut self) {
                FAIL_MASK.with(|f| f.set(false));
            }
        }

        static CALLS: AtomicU32 = AtomicU32::new(0);
        static UNGUARDED: AtomicU32 = AtomicU32::new(0);
        static CALLER_PTR: AtomicUsize = AtomicUsize::new(0);
        static SI_OK: AtomicU32 = AtomicU32::new(0);

        fn note_guard() {
            CALLS.fetch_add(1, Ordering::Relaxed);
            if !async_all_blocked() {
                UNGUARDED.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn ctx_status(teb: u64) -> i32 {
            let i = teb as usize;
            if i >= FAKE_TEBS || FAKE_DEAD[i].load(Ordering::Relaxed) {
                -1
            } else {
                1
            }
        }

        extern "C" fn g_ser_tid(teb: u64, tid: u64) -> u64 {
            note_guard();
            (fake_ops().serial_tid)(teb, tid)
        }
        extern "C" fn g_susp(teb: u64, serial: u64, prev: *mut u32) -> i32 {
            note_guard();
            (fake_ops().suspend)(teb, serial, prev)
        }
        extern "C" fn g_res(teb: u64, serial: u64, prev: *mut u32) -> i32 {
            note_guard();
            (fake_ops().resume)(teb, serial, prev)
        }
        extern "C" fn g_cnt(teb: u64, serial: u64, out: *mut u32) -> i32 {
            note_guard();
            (fake_ops().count)(teb, serial, out)
        }
        extern "C" fn g_ge(teb: u64, _: u64, _: *mut EcView) -> i32 {
            note_guard();
            ctx_status(teb)
        }
        extern "C" fn g_se(teb: u64, _: u64, _: *const EcView) -> i32 {
            note_guard();
            ctx_status(teb)
        }
        extern "C" fn g_gi(teb: u64, _: u64, _: *mut u8, _: u32) -> i32 {
            note_guard();
            ctx_status(teb)
        }
        extern "C" fn g_si(teb: u64, _: u64, ctx: *const u8, size: u32) -> i32 {
            note_guard();
            if !ctx.is_null()
                && size as usize == I386_CONTEXT_SIZE
                && ctx as usize != CALLER_PTR.load(Ordering::Acquire)
            {
                // SAFETY: non-null `I386_CONTEXT_SIZE` stack local passed by `set_i386_on`.
                let bytes = unsafe { core::slice::from_raw_parts(ctx, I386_CONTEXT_SIZE) };
                if bytes[..4] == [1, 2, 3, 4] && bytes[I386_CONTEXT_SIZE - 1] == 0x5a {
                    SI_OK.fetch_add(1, Ordering::Relaxed);
                }
            }
            ctx_status(teb)
        }

        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        CALLS.store(0, Ordering::Relaxed);
        UNGUARDED.store(0, Ordering::Relaxed);
        SI_OK.store(0, Ordering::Relaxed);
        let holds_start = LIVE_HOLDS.load(Ordering::Acquire);

        // Save thread mask and install an asymmetric prior mask (SIGUSR2 blocked only).
        // SAFETY: plain libc sigmask calls on locals.
        let orig = unsafe {
            let mut m: libc::sigset_t = core::mem::zeroed();
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, core::ptr::null(), &mut m),
                0
            );
            m
        };
        let _restore = MaskRestore(orig);
        // SAFETY: plain libc sigmask calls on locals.
        unsafe {
            let mut unblk: libc::sigset_t = core::mem::zeroed();
            libc::sigemptyset(&mut unblk);
            for sig in [libc::SIGQUIT, libc::SIGUSR1, libc::SIGINT] {
                libc::sigaddset(&mut unblk, sig);
            }
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblk, core::ptr::null_mut()),
                0
            );
            let mut blk: libc::sigset_t = core::mem::zeroed();
            libc::sigemptyset(&mut blk);
            libc::sigaddset(&mut blk, libc::SIGUSR2);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_BLOCK, &blk, core::ptr::null_mut()),
                0
            );
        }

        let assert_prior_mask = || {
            assert!(!sig_blocked(libc::SIGQUIT));
            assert!(!sig_blocked(libc::SIGUSR1));
            assert!(sig_blocked(libc::SIGUSR2));
            assert!(!sig_blocked(libc::SIGINT));
        };
        let fault_sigs = [
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGTRAP,
        ];
        let fault_before = fault_sigs.map(sig_blocked);
        assert_prior_mask();

        // Direct + nested SigGuard: async blocked, sync faults unchanged, prior mask restored.
        {
            let _outer = SigGuard::acquire().unwrap();
            assert!(async_all_blocked());
            for (sig, was) in fault_sigs.into_iter().zip(fault_before) {
                assert_eq!(sig_blocked(sig), was);
            }
            {
                let _inner = SigGuard::acquire().unwrap();
                assert!(async_all_blocked());
            }
            assert!(async_all_blocked());
        }
        assert_prior_mask();

        let ops = LsusOps {
            suspend: g_susp,
            resume: g_res,
            get_ec: g_ge,
            set_ec: g_se,
            get_i386: g_gi,
            set_i386: g_si,
            count: g_cnt,
            serial_tid: g_ser_tid,
            ..fake_ops()
        };
        let (a, b) = pair(10);
        const PID: u32 = 200;
        fake_set_serial(0, 1, 0x111, 50);
        fake_set_serial(1, 2, 0x222, 60);
        let tbi_a = Tbi {
            exit: STATUS_PENDING,
            teb: 1,
            pid: PID,
            tid: 0x111,
        };
        let tbi_b = Tbi {
            exit: STATUS_PENDING,
            teb: 2,
            pid: PID,
            tid: 0x222,
        };

        assert_eq!(
            learn_with(&ops, a, 1, Some(tbi_a), PID, Some(1), |_, _| true),
            Some((1, 50))
        );
        assert_prior_mask();

        let mut prev = 99u32;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            1
        );
        assert_eq!(prev, 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_prior_mask();
        assert_eq!(
            // SAFETY: null `count` is permitted by `suspend_on` and unused for `Target::Miss`.
            unsafe { suspend_on(&ops, Target::Miss(b, 1), core::ptr::null_mut()) },
            0
        );
        assert_prior_mask();
        assert_eq!(
            learn_with(&ops, b, 1, Some(tbi_b), PID, Some(2), |_, _| true),
            Some((2, 60))
        );
        assert_prior_mask();
        FAKE_FAIL_SUSPEND.store(true, Ordering::Relaxed);
        prev = 88;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            0
        );
        assert_eq!(prev, 88);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_prior_mask();
        FAKE_FAIL_SUSPEND.store(false, Ordering::Relaxed);

        // SAFETY: plain integer C struct.
        let mut ec: EcView = unsafe { core::mem::zeroed() };
        assert_eq!(
            with_target_on(&ops, Target::Hit(a, 1, 50), |o, t, s| (o.get_ec)(
                t, s, &mut ec
            )),
            1
        );
        assert_prior_mask();
        assert_eq!(
            with_target_on(&ops, Target::Hit(a, 1, 50), |o, t, s| (o.set_ec)(t, s, &ec)),
            1
        );
        assert_prior_mask();
        let mut i386 = [0x5au8; I386_CONTEXT_SIZE];
        i386[..4].copy_from_slice(&[1, 2, 3, 4]);
        CALLER_PTR.store(i386.as_ptr() as usize, Ordering::Release);
        assert_eq!(
            with_target_on(&ops, Target::Hit(a, 1, 50), |o, t, s| (o.get_i386)(
                t,
                s,
                i386.as_mut_ptr(),
                I386_CONTEXT_SIZE as u32
            )),
            1
        );
        assert_prior_mask();

        let calls_before = CALLS.load(Ordering::Relaxed);
        // Reject No/Miss/Retry, null, and short buffers without reading or invoking ops.
        // SAFETY: rejected before any dereference.
        unsafe {
            assert_eq!(set_i386_on(&ops, Target::No, core::ptr::null(), 0x2cc), 0);
            assert_eq!(
                set_i386_on(&ops, Target::Miss(a, 1), core::ptr::dangling(), 0x2cc),
                0
            );
            assert_eq!(
                set_i386_on(&ops, Target::Retry, core::ptr::dangling(), 0x2cc),
                0
            );
            assert_eq!(
                set_i386_on(&ops, Target::Hit(a, 1, 50), core::ptr::null(), 0x2cc),
                0
            );
            assert_eq!(
                set_i386_on(
                    &ops,
                    Target::Hit(a, 1, 50),
                    core::ptr::dangling(),
                    (I386_CONTEXT_SIZE - 1) as u32
                ),
                0
            );
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), calls_before);
        assert_eq!(
            // SAFETY: initialized i386 array is readable for I386_CONTEXT_SIZE bytes during copy.
            unsafe {
                set_i386_on(
                    &ops,
                    Target::Hit(a, 1, 50),
                    i386.as_ptr(),
                    I386_CONTEXT_SIZE as u32,
                )
            },
            1
        );
        assert_eq!(CALLS.load(Ordering::Relaxed), calls_before + 1);
        assert_eq!(SI_OK.load(Ordering::Acquire), 1);
        assert_prior_mask();

        assert_eq!(
            local_count_with(&ops, Target::Hit(a, 1, 50), true, PID, || None, |_, _| true),
            1
        );
        assert_prior_mask();
        assert_eq!(
            local_count_with(
                &ops,
                Target::Miss(b, 1),
                true,
                PID,
                || {
                    assert_prior_mask();
                    Some(tbi_b)
                },
                |_, _| true,
            ),
            0
        );
        assert_prior_mask();

        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            1
        );
        assert_eq!(prev, 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_prior_mask();
        prev = 66;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            0
        );
        assert_eq!(prev, 66);
        assert_prior_mask();

        // Stale (-1) paths restore mask, leave prev untouched, and drop cache entry.
        FAKE_DEAD[1].store(true, Ordering::Relaxed);
        assert_eq!(
            // SAFETY: initialized i386 array is readable for I386_CONTEXT_SIZE bytes (stale copy).
            unsafe {
                set_i386_on(
                    &ops,
                    Target::Hit(a, 1, 50),
                    i386.as_ptr(),
                    I386_CONTEXT_SIZE as u32,
                )
            },
            0
        );
        assert_eq!(SI_OK.load(Ordering::Acquire), 2);
        assert_prior_mask();
        assert_eq!(cached(a), None);

        assert!(put(a, 1, 50));
        prev = 55;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            0
        );
        assert_eq!(prev, 55);
        assert_prior_mask();
        assert_eq!(cached(a), None);

        assert!(put(a, 1, 50));
        prev = 44;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 50), &mut prev) },
            0
        );
        assert_eq!(prev, 44);
        assert_prior_mask();
        assert_eq!(cached(a), None);

        assert!(put(a, 1, 50));
        assert_eq!(
            local_count_with(
                &ops,
                Target::Hit(a, 1, 50),
                false,
                PID,
                || None,
                |_, _| true
            ),
            0
        );
        assert_prior_mask();
        assert_eq!(cached(a), None);

        // Fail-closed on mask failure: zero ops invoked, resume_on returns 2 (Retry).
        FAKE_DEAD[1].store(false, Ordering::Relaxed);
        assert!(put(a, 1, 50));
        let calls_fail = CALLS.load(Ordering::Relaxed);
        {
            FAIL_MASK.with(|f| f.set(true));
            let _reset = FailMaskReset;
            assert!(SigGuard::acquire().is_none());
            let mut out = 77u32;
            assert_eq!(
                // SAFETY: `&mut out` uniquely borrows local writable `u32` storage for this call.
                unsafe { suspend_on(&ops, Target::Hit(a, 1, 50), &mut out) },
                0
            );
            assert_eq!(out, 77);
            assert_eq!(
                // SAFETY: null `count` is permitted by `suspend_on` and unused for `Target::Miss`.
                unsafe { suspend_on(&ops, Target::Miss(b, 1), core::ptr::null_mut()) },
                0
            );
            assert_eq!(
                // SAFETY: `&mut out` uniquely borrows local writable `u32` storage for this call.
                unsafe { resume_on(&ops, Target::Hit(a, 1, 50), &mut out) },
                2
            );
            assert_eq!(out, 77);
            assert_eq!(
                with_target_on(&ops, Target::Hit(a, 1, 50), |o, t, s| (o.get_ec)(
                    t, s, &mut ec
                )),
                0
            );
            assert_eq!(
                // SAFETY: initialized i386 array: I386_CONTEXT_SIZE readable bytes, pre-mask copy.
                unsafe {
                    set_i386_on(
                        &ops,
                        Target::Hit(a, 1, 50),
                        i386.as_ptr(),
                        I386_CONTEXT_SIZE as u32,
                    )
                },
                0
            );
            assert_eq!(
                learn_with(&ops, b, 1, Some(tbi_b), PID, Some(2), |_, _| true),
                None
            );
            assert_eq!(
                local_count_with(&ops, Target::Hit(a, 1, 50), true, PID, || None, |_, _| true),
                0
            );
            assert_eq!(
                local_count_with(
                    &ops,
                    Target::Miss(b, 1),
                    true,
                    PID,
                    || Some(tbi_b),
                    |_, _| true,
                ),
                0
            );
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), calls_fail);
        assert_eq!(UNGUARDED.load(Ordering::Acquire), 0);
        assert_eq!(SI_OK.load(Ordering::Acquire), 2);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), holds_start);
        assert_prior_mask();
        put(a, 0, 0);
    }

    #[test]
    fn pin_accounting_across_nested_tentative_resume_and_re_suspend() {
        static STEP: AtomicU32 = AtomicU32::new(0);
        static UNGUARDED: AtomicU32 = AtomicU32::new(0);
        static OBJ: AtomicU64 = AtomicU64::new(0);
        static S1_RAW_PREV: AtomicU32 = AtomicU32::new(u32::MAX);
        static R1_PACKED: AtomicU64 = AtomicU64::new(0);
        static AFTER_R1_HOLDS: AtomicU32 = AtomicU32::new(u32::MAX);
        static AFTER_R1_PINS: AtomicU32 = AtomicU32::new(u32::MAX);
        static AFTER_R1_LIVE: AtomicU64 = AtomicU64::new(u64::MAX);
        static S2_PACKED: AtomicU64 = AtomicU64::new(0);

        fn il_ops() -> LsusOps {
            LsusOps {
                suspend: il_susp,
                ..fake_ops()
            }
        }

        extern "C" fn il_susp(teb: u64, serial: u64, prev: *mut u32) -> i32 {
            if !async_all_blocked() {
                UNGUARDED.fetch_add(1, Ordering::Relaxed);
            }
            let step = STEP.fetch_add(1, Ordering::AcqRel);
            let i = teb as usize;
            if step == 0 && i < FAKE_TEBS {
                let p = FAKE_HOLDS[i].fetch_add(1, Ordering::AcqRel);
                S1_RAW_PREV.store(p, Ordering::Release);
                let obj = OBJ.load(Ordering::Acquire);
                let ops = il_ops();
                // Nested R1 consumes S1's tentative hold (1 -> 0) and unpins S1.
                let mut r1_prev = 99u32;
                // SAFETY: local buffer.
                let r1 = unsafe { resume_on(&ops, Target::Hit(obj, teb, serial), &mut r1_prev) };
                R1_PACKED.store(
                    ((r1 as u32 as u64) << 32) | r1_prev as u64,
                    Ordering::Release,
                );
                AFTER_R1_HOLDS.store(FAKE_HOLDS[i].load(Ordering::Acquire), Ordering::Release);
                AFTER_R1_PINS.store(
                    pins_of(slot_of(obj).state.load(Ordering::Acquire)),
                    Ordering::Release,
                );
                AFTER_R1_LIVE.store(LIVE_HOLDS.load(Ordering::Acquire), Ordering::Release);
                // Nested S2 for the same identity before late S1 returns.
                let mut s2_prev = 99u32;
                // SAFETY: local buffer.
                let s2 = unsafe { suspend_on(&ops, Target::Hit(obj, teb, serial), &mut s2_prev) };
                S2_PACKED.store(
                    ((s2 as u32 as u64) << 32) | s2_prev as u64,
                    Ordering::Release,
                );
                if !prev.is_null() {
                    // SAFETY: local buffer inside suspend_on.
                    unsafe { *prev = p };
                }
                return 1;
            }
            (fake_ops().suspend)(teb, serial, prev)
        }

        let reset_il = || {
            STEP.store(0, Ordering::Release);
            UNGUARDED.store(0, Ordering::Release);
            S1_RAW_PREV.store(u32::MAX, Ordering::Release);
            R1_PACKED.store(0, Ordering::Release);
            AFTER_R1_HOLDS.store(u32::MAX, Ordering::Release);
            AFTER_R1_PINS.store(u32::MAX, Ordering::Release);
            AFTER_R1_LIVE.store(u64::MAX, Ordering::Release);
            S2_PACKED.store(0, Ordering::Release);
        };

        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let (a, b) = pair(11);
        let ops = il_ops();
        let base = LIVE_HOLDS.load(Ordering::Acquire);
        OBJ.store(a, Ordering::Release);

        // Case 1: nested S2 succeeds before late S1 returns success.
        assert!(put(a, 1, 71));
        reset_il();
        let mut s1_prev = 99u32;
        assert_eq!(
            // SAFETY: local `&mut s1_prev` is unique writable `u32`, separate from nested calls.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 71), &mut s1_prev) },
            1
        );
        let r1 = R1_PACKED.load(Ordering::Acquire);
        let s2 = S2_PACKED.load(Ordering::Acquire);
        assert_eq!(UNGUARDED.load(Ordering::Acquire), 0);
        assert_eq!(STEP.load(Ordering::Acquire), 2);
        assert_eq!(S1_RAW_PREV.load(Ordering::Acquire), 0);
        assert_eq!(((r1 >> 32) as i32, r1 as u32), (1, 1));
        assert_eq!(AFTER_R1_HOLDS.load(Ordering::Acquire), 0);
        assert_eq!(AFTER_R1_PINS.load(Ordering::Acquire), 0);
        assert_eq!(AFTER_R1_LIVE.load(Ordering::Acquire), base);
        assert_eq!((s1_prev, (s2 >> 32) as i32, s2 as u32), (0, 1, 0));
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), base + 1);
        assert!(!put_with(&ops, b, 2, 72));

        // Next S3 fails: unpins only itself; S2 stays intact.
        FAKE_FAIL_SUSPEND.store(true, Ordering::Release);
        let mut s3_prev = 88u32;
        assert_eq!(
            // SAFETY: `&mut s3_prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 71), &mut s3_prev) },
            0
        );
        assert_eq!(s3_prev, 88);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), base + 1);

        // R2 releases S2; colliding B can then take the slot.
        let mut r2_prev = 99u32;
        assert_eq!(
            // SAFETY: `&mut r2_prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 71), &mut r2_prev) },
            1
        );
        assert_eq!(r2_prev, 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), base);
        assert_eq!(
            // SAFETY: `&mut r2_prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 71), &mut r2_prev) },
            0
        );
        assert!(put_with(&ops, b, 2, 72));
        assert_eq!(cached(b).map(|(t, s, _)| (t, s)), Some((2, 72)));

        // Case 2: nested S2 falls back (0) before late S1 returns success.
        assert!(put(a, 1, 71));
        reset_il();
        FAKE_FAIL_SUSPEND.store(true, Ordering::Release);
        s1_prev = 99;
        assert_eq!(
            // SAFETY: local `&mut s1_prev` is unique writable `u32`, separate from nested calls.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 71), &mut s1_prev) },
            1
        );
        let r1_2 = R1_PACKED.load(Ordering::Acquire);
        let s2_2 = S2_PACKED.load(Ordering::Acquire);
        assert_eq!(UNGUARDED.load(Ordering::Acquire), 0);
        assert_eq!(STEP.load(Ordering::Acquire), 2);
        assert_eq!(S1_RAW_PREV.load(Ordering::Acquire), 0);
        assert_eq!(((r1_2 >> 32) as i32, r1_2 as u32), (1, 1));
        assert_eq!(AFTER_R1_HOLDS.load(Ordering::Acquire), 0);
        assert_eq!(AFTER_R1_PINS.load(Ordering::Acquire), 0);
        assert_eq!(AFTER_R1_LIVE.load(Ordering::Acquire), base);
        assert_eq!((s1_prev, (s2_2 >> 32) as i32, s2_2 as u32), (0, 0, 99));
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), base);
        assert!(put_with(&ops, b, 2, 72));
        put(b, 0, 0);
    }

    #[test]
    fn transient_handle_publication_retries_resume_without_stranding_or_reusing() {
        use crate::obj::layout::{
            ACCESS_INHERIT, E_SEQ, ENTRY_SIZE, F_LIVE, F_RESERVED, View, ty, word_b,
        };
        use crate::obj::{LiveObs, live_settled_in_view, live_settled_with_gen, pending, slots};

        struct LiveHoldsGuard(u64);
        impl Drop for LiveHoldsGuard {
            fn drop(&mut self) {
                LIVE_HOLDS.store(self.0, Ordering::Release);
            }
        }

        let _og = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::obj::mirror::detach();
        slots::reset_for_tests();
        pending::reset_for_tests();
        let _lg = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _live_guard = LiveHoldsGuard(LIVE_HOLDS.swap(0, Ordering::AcqRel));
        fake_reset();
        let ops = fake_ops();
        let (a, b) = pair(12);
        const IDX: usize = 7101;
        let len = View::entry(0, IDX) + ENTRY_SIZE;
        let mut buf = std::vec![0u64; len.div_ceil(8)];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len,
        };
        let off = View::entry(0, IDX);
        assert!(put(a, 1, 81));

        let b_a = word_b(a, ty::THREAD, F_LIVE);
        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_a, true), Some(1));

        // Low-level observer (`live_settled_in_view` + `resume_on`) still returns Busy / Retry (2)
        // on an odd publication even when LIVE_HOLDS == 0 (distinct from top-level `vmm_lsus_resume`
        // / `resume_entry`, which bypasses observation at LIVE_HOLDS == 0); other ops fall back (0).
        let seq = v.a32(off + E_SEQ).unwrap();
        let s0 = seq.load(Ordering::Acquire);
        seq.store(s0 | 1, Ordering::Release);
        let obs_busy = live_settled_in_view(&v, 0, IDX, 4, None::<fn()>);
        assert_eq!(obs_busy, LiveObs::Busy);
        let t_busy = target_from_obs(obs_busy, SUSPEND_RESUME);
        assert_eq!(t_busy, Target::Retry);
        let mut out = 0x55u32;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_busy, &mut out) }, 2);
        assert_eq!(out, 0x55);
        // SAFETY: local buffer.
        assert_eq!(unsafe { suspend_on(&ops, t_busy, &mut out) }, 0);
        assert_eq!(with_target_on(&ops, t_busy, |_, _, _| 1), 0);
        assert_eq!(
            local_count_with(&ops, t_busy, true, 1, || None, |_, _| true),
            0
        );
        assert_eq!(out, 0x55);

        // Finish write and suspend A locally.
        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_a, false), Some(1));
        let t_a = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_a, Target::Hit(a, 1, 81));
        let mut prev = 99u32;
        // SAFETY: local buffer.
        assert_eq!(unsafe { suspend_on(&ops, t_a, &mut prev) }, 1);
        assert_eq!((prev, FAKE_HOLDS[1].load(Ordering::Acquire)), (0, 1));
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        // Paused odd during inheritance-only update: Retry (2), pins/holds/*count untouched.
        let s1 = seq.load(Ordering::Acquire);
        seq.store(s1 | 1, Ordering::Release);
        let t_odd = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_odd, Target::Retry);
        out = 0x77;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_odd, &mut out) }, 2);
        assert_eq!(out, 0x77);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 1);

        // Finish inheritance-only update: retry resolves to A and releases once.
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME | ACCESS_INHERIT, b_a, false),
            Some(1)
        );
        let t_after = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_after, Target::Hit(a, 1, 81));
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_after, &mut out) }, 1);
        assert_eq!(out, 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 0);
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_after, &mut out) }, 0);

        // Re-suspend A and verify reuse, closing, access denied, and pending/invalid leave A held.
        // SAFETY: local buffer.
        assert_eq!(unsafe { suspend_on(&ops, t_after, &mut prev) }, 1);
        assert_eq!(
            (
                FAKE_HOLDS[1].load(Ordering::Acquire),
                pins_of(slot_of(a).state.load(Ordering::Acquire)),
            ),
            (1, 1)
        );

        let b_b = word_b(b, ty::THREAD, F_LIVE);
        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_b, true), Some(2));
        let t_reused = target_from_obs(
            live_settled_with_gen(&v, 0, IDX, 1, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_reused, Target::Retry);
        out = 0x88;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_reused, &mut out) }, 2);
        assert_eq!((out, FAKE_HOLDS[1].load(Ordering::Acquire)), (0x88, 1));
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);

        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_a, true), Some(3));
        assert!(slots::mark_closing(IDX, 3));
        let t_closing = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_closing, Target::No);
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_closing, &mut out) }, 0);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        slots::unmark_closing(IDX, 3);

        assert_eq!(v.write_entry(0, IDX, QUERY_LIMITED, b_a, false), Some(3));
        let t_denied = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_denied, Target::No);
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_denied, &mut out) }, 0);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);

        assert_eq!(
            v.write_entry(0, IDX, 0, word_b(0, ty::THREAD, F_RESERVED), true),
            Some(4)
        );
        assert_eq!(
            target_from_obs(
                live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
                SUSPEND_RESUME
            ),
            Target::No
        );
        assert!(pending::add(
            IDX,
            4,
            QUERY_LIMITED,
            ty::THREAD,
            a,
            |_, _| true
        ));
        assert_eq!(
            target_from_obs(
                live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
                SUSPEND_RESUME
            ),
            Target::No
        );
        pending::remove(IDX, 4);
        assert_eq!(v.write_entry(0, IDX, 0, 0, false), Some(4));
        assert_eq!(
            target_from_obs(
                live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
                SUSPEND_RESUME
            ),
            Target::No
        );

        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_a, true), Some(5));
        let t_clean = target_from_obs(
            live_settled_in_view(&v, 0, IDX, 4, None::<fn()>),
            SUSPEND_RESUME,
        );
        assert_eq!(t_clean, Target::Hit(a, 1, 81));
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_clean, &mut out) }, 1);
        assert_eq!(
            (
                FAKE_HOLDS[1].load(Ordering::Acquire),
                pins_of(slot_of(a).state.load(Ordering::Acquire)),
                LIVE_HOLDS.load(Ordering::Acquire),
            ),
            (0, 0, 0)
        );
        put(a, 0, 0);
    }

    #[test]
    fn resume_transient_slow_path_serializes_once_under_sampled_gen() {
        use crate::obj::layout::{ACCESS_INHERIT, E_SEQ, ENTRY_SIZE, F_LIVE, View, ty, word_b};
        use crate::obj::{LiveObs, live_settled_in_view, live_settled_with_gen, pending, slots};

        struct LiveHoldsGuard(u64);
        impl Drop for LiveHoldsGuard {
            fn drop(&mut self) {
                LIVE_HOLDS.store(self.0, Ordering::Release);
            }
        }

        const STATUS_ACCESS_DENIED: NtStatus = 0xc000_0022;
        static QIT_CALLS: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn fake_denied_qit(
            _handle: u64,
            class: u32,
            _buf: *mut u8,
            len: u32,
            _ret: *mut u32,
        ) -> NtStatus {
            assert_eq!(class, THREAD_BASIC_INFORMATION);
            assert_eq!(len, 48);
            QIT_CALLS.fetch_add(1, Ordering::Relaxed);
            STATUS_ACCESS_DENIED
        }

        let _og = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::obj::mirror::detach();
        slots::reset_for_tests();
        pending::reset_for_tests();
        let _lg = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _live_guard = LiveHoldsGuard(LIVE_HOLDS.swap(0, Ordering::AcqRel));
        fake_reset();
        QIT_CALLS.store(0, Ordering::Relaxed);
        let ops = fake_ops();

        let (a, _) = pair(13);
        let b = (1u64..1 << 20)
            .map(|k| a + k * 0x40)
            .find(|&o| {
                !core::ptr::eq(slot_of(o), slot_of(a))
                    && ![0x7f00_1234_5000u64, 0x10_0000, 0x55_0000, 0x7f00_9999_1000]
                        .iter()
                        .any(|&u| core::ptr::eq(slot_of(u), slot_of(o)))
            })
            .unwrap();
        assert!(put(a, 1, 91));
        assert!(put(b, 2, 92));

        const IDX: usize = 7102;
        let handle = ((IDX + 1) << 2) as u32;
        let len = View::entry(0, IDX) + ENTRY_SIZE;
        let mut buf = std::vec![0u64; len.div_ceil(8)];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len,
        };
        let seq = v.a32(View::entry(0, IDX) + E_SEQ).unwrap();
        let b_a = word_b(a, ty::THREAD, F_LIVE);
        let b_b = word_b(b, ty::THREAD, F_LIVE);
        assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_a, true), Some(1));

        // Stable fast path never calls the serialization hook.
        let mut hook_calls = 0u32;
        let t_fast = target_from_obs(
            live_settled_in_view(
                &v,
                0,
                IDX,
                4,
                Some(|| {
                    hook_calls += 1;
                }),
            ),
            SUSPEND_RESUME,
        );
        assert_eq!(hook_calls, 0);
        assert_eq!(t_fast, Target::Hit(a, 1, 91));

        let mut prev = 99u32;
        // SAFETY: local buffer.
        assert_eq!(unsafe { suspend_on(&ops, t_fast, &mut prev) }, 1);
        assert_eq!((prev, FAKE_HOLDS[1].load(Ordering::Acquire)), (0, 1));
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 1);

        // Odd exhaustion on a SUSPEND_RESUME-only handle (no query rights): hook issues a denied
        // TBI query and finishes the inheritance-only update under gen 1 -> releases A once.
        let s0 = seq.load(Ordering::Acquire);
        seq.store(s0 | 1, Ordering::Release);
        let obs_settled = live_settled_in_view(
            &v,
            0,
            IDX,
            4,
            Some(|| {
                hook_calls += 1;
                assert_eq!(query_tbi(handle as u64, fake_denied_qit), None);
                assert_eq!(
                    v.write_entry(0, IDX, SUSPEND_RESUME | ACCESS_INHERIT, b_a, false),
                    Some(1)
                );
            }),
        );
        assert_eq!(hook_calls, 1);
        assert_eq!(QIT_CALLS.load(Ordering::Relaxed), 1);
        let LiveObs::Live(e_settled) = obs_settled else {
            panic!("expected settled live entry");
        };
        assert_eq!(
            (e_settled.obj, e_settled.hgen, e_settled.access),
            (a, 1, SUSPEND_RESUME | ACCESS_INHERIT)
        );
        let t_settled = target_from_obs(obs_settled, SUSPEND_RESUME);
        assert_eq!(t_settled, Target::Hit(a, 1, 91));
        let mut out = 0x44u32;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_settled, &mut out) }, 1);
        assert_eq!(out, 1);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 0);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 0);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 0);
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_settled, &mut out) }, 0);

        // Hold both A and B, then pause odd under gen 1 while hook finishes generation reuse to B:
        // reread sees gen 2 != sampled gen 1 -> Retry (2), neither A nor B nor *count touched.
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 91), &mut prev) },
            1
        );
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(b, 2, 92), &mut prev) },
            1
        );
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 2);
        let s1 = seq.load(Ordering::Acquire);
        seq.store(s1 | 1, Ordering::Release);
        let obs_reuse = live_settled_in_view(
            &v,
            0,
            IDX,
            4,
            Some(|| {
                hook_calls += 1;
                assert_eq!(query_tbi(handle as u64, fake_denied_qit), None);
                assert_eq!(v.write_entry(0, IDX, SUSPEND_RESUME, b_b, true), Some(2));
            }),
        );
        assert_eq!(hook_calls, 2);
        assert_eq!(QIT_CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(obs_reuse, LiveObs::Busy);
        let t_reuse = target_from_obs(obs_reuse, SUSPEND_RESUME);
        assert_eq!(t_reuse, Target::Retry);
        out = 0x99;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_reuse, &mut out) }, 2);
        assert_eq!(out, 0x99);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        assert_eq!(FAKE_HOLDS[2].load(Ordering::Acquire), 1);
        assert_eq!(pins_of(slot_of(a).state.load(Ordering::Acquire)), 1);
        assert_eq!(pins_of(slot_of(b).state.load(Ordering::Acquire)), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 2);

        // Known generation mismatch on first pass returns Busy without calling the hook.
        assert_eq!(
            live_settled_with_gen(
                &v,
                0,
                IDX,
                1,
                4,
                Some(|| {
                    hook_calls += 1;
                }),
            ),
            LiveObs::Busy
        );
        assert_eq!(hook_calls, 2);

        // Persistent odd: hook runs once only (bounded), returns Retry (2), holds/out unchanged.
        let s2 = seq.load(Ordering::Acquire);
        seq.store(s2 | 1, Ordering::Release);
        let obs_persist = live_settled_in_view(
            &v,
            0,
            IDX,
            4,
            Some(|| {
                hook_calls += 1;
            }),
        );
        assert_eq!(hook_calls, 3);
        assert_eq!(obs_persist, LiveObs::Busy);
        let t_persist = target_from_obs(obs_persist, SUSPEND_RESUME);
        assert_eq!(t_persist, Target::Retry);
        out = 0xaa;
        // SAFETY: local buffer.
        assert_eq!(unsafe { resume_on(&ops, t_persist, &mut out) }, 2);
        assert_eq!(out, 0xaa);
        assert_eq!(FAKE_HOLDS[1].load(Ordering::Acquire), 1);
        assert_eq!(FAKE_HOLDS[2].load(Ordering::Acquire), 1);
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 2);

        // Release both holds; the low-level observer (`live_settled_in_view` + `resume_on`) still
        // runs the hook once and returns Busy / Retry (2) even with LIVE_HOLDS == 0 (top-level
        // `vmm_lsus_resume` / `resume_entry` bypasses observation before calling it).
        assert_eq!(
            // SAFETY: `&mut out` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(a, 1, 91), &mut out) },
            1
        );
        assert_eq!(
            // SAFETY: `&mut out` uniquely borrows local writable `u32` storage for this call.
            unsafe { resume_on(&ops, Target::Hit(b, 2, 92), &mut out) },
            1
        );
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 0);
        let obs_persist0 = live_settled_in_view(
            &v,
            0,
            IDX,
            4,
            Some(|| {
                hook_calls += 1;
            }),
        );
        assert_eq!(hook_calls, 4);
        assert_eq!(obs_persist0, LiveObs::Busy);
        out = 0xbb;
        assert_eq!(
            // SAFETY: `&mut out` uniquely borrows local writable `u32` storage for this call.
            unsafe {
                resume_on(
                    &ops,
                    target_from_obs(obs_persist0, SUSPEND_RESUME),
                    &mut out,
                )
            },
            2
        );
        assert_eq!(out, 0xbb);

        put(a, 0, 0);
        put(b, 0, 0);
    }

    #[test]
    fn resume_entry_bypasses_mirror_and_ops_when_live_holds_is_zero() {
        use crate::obj::layout::{E_SEQ, ENTRY_SIZE, F_LIVE, View, ty, word_b};
        use crate::obj::{live_settled_in_view, live_settled_with_gen, pending, slots};
        use core::cell::Cell;

        struct LiveHoldsGuard(u64);
        impl Drop for LiveHoldsGuard {
            fn drop(&mut self) {
                LIVE_HOLDS.store(self.0, Ordering::Release);
            }
        }
        static RESUME_CALLS: AtomicU32 = AtomicU32::new(0);
        extern "C" fn counting_resume(teb: u64, serial: u64, prev: *mut u32) -> i32 {
            RESUME_CALLS.fetch_add(1, Ordering::Relaxed);
            (fake_ops().resume)(teb, serial, prev)
        }

        let _og = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::obj::mirror::detach();
        slots::reset_for_tests();
        pending::reset_for_tests();
        let _lg = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _live = LiveHoldsGuard(LIVE_HOLDS.swap(0, Ordering::AcqRel));
        fake_reset();
        RESUME_CALLS.store(0, Ordering::Relaxed);
        let ops = LsusOps {
            resume: counting_resume,
            ..fake_ops()
        };

        let (a, _) = pair(14);
        assert!(put(a, 1, 141));
        const IDX: usize = 7103;
        let len = View::entry(0, IDX) + ENTRY_SIZE;
        let mut buf = std::vec![0u64; len.div_ceil(8)];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len,
        };
        let seq = v.a32(View::entry(0, IDX) + E_SEQ).unwrap();
        let (b_thread, b_event) = (word_b(a, ty::THREAD, F_LIVE), word_b(a, ty::EVENT, F_LIVE));
        let (res_n, tbi_n) = (Cell::new(0u32), Cell::new(0u32));
        let mut out = 0xdead_beefu32;

        let mark_odd = || seq.store(seq.load(Ordering::Acquire) | 1, Ordering::Release);
        let call = |out: &mut u32, f: &dyn Fn() -> Target| {
            // SAFETY: local buffer.
            unsafe {
                resume_entry(&ops, out, || {
                    res_n.set(res_n.get() + 1);
                    f()
                })
            }
        };
        let obs_view = |with_tbi: bool| {
            let obs = if with_tbi {
                live_settled_in_view(&v, 0, IDX, 4, Some(|| tbi_n.set(tbi_n.get() + 1)))
            } else {
                live_settled_in_view(&v, 0, IDX, 4, None::<fn()>)
            };
            target_from_obs(obs, SUSPEND_RESUME)
        };
        let obs_gen = |g: u32| {
            target_from_obs(
                live_settled_with_gen(&v, 0, IDX, g, 4, None::<fn()>),
                SUSPEND_RESUME,
            )
        };
        let state = |out: u32| {
            (
                res_n.get(),
                tbi_n.get(),
                RESUME_CALLS.load(Ordering::Relaxed),
                out,
            )
        };

        // LIVE_HOLDS == 0: racing gen, non-thread, and odd writer are never observed.
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, true),
            Some(1)
        );
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, true),
            Some(2)
        );
        assert_eq!(call(&mut out, &|| obs_gen(1)), 0);
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_event, true),
            Some(3)
        );
        assert_eq!(call(&mut out, &|| obs_view(false)), 0);
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, true),
            Some(4)
        );
        mark_odd();
        assert_eq!(call(&mut out, &|| obs_view(true)), 0);
        assert_eq!(state(out), (0, 0, 0, 0xdead_beef));

        // LIVE_HOLDS > 0: odd writer, racing gen, non-thread, then valid cached release.
        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, false),
            Some(4)
        );
        let mut prev = 99u32;
        assert_eq!(
            // SAFETY: `&mut prev` uniquely borrows local writable `u32` storage for this call.
            unsafe { suspend_on(&ops, Target::Hit(a, 1, 141), &mut prev) },
            1
        );
        assert_eq!((prev, LIVE_HOLDS.load(Ordering::Acquire)), (0, 1));

        mark_odd();
        assert_eq!(call(&mut out, &|| obs_view(true)), 2);
        assert_eq!(state(out), (1, 1, 0, 0xdead_beef));

        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, true),
            Some(5)
        );
        assert_eq!(call(&mut out, &|| obs_gen(4)), 2);
        assert_eq!(state(out), (2, 1, 0, 0xdead_beef));

        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_event, true),
            Some(6)
        );
        assert_eq!(call(&mut out, &|| obs_view(false)), 0);
        assert_eq!(state(out), (3, 1, 0, 0xdead_beef));

        assert_eq!(
            v.write_entry(0, IDX, SUSPEND_RESUME, b_thread, true),
            Some(7)
        );
        assert_eq!(call(&mut out, &|| obs_view(false)), 1);
        assert_eq!(state(out), (4, 1, 1, 1));
        assert_eq!(LIVE_HOLDS.load(Ordering::Acquire), 0);

        // Back at LIVE_HOLDS == 0: bypasses again even if odd.
        mark_odd();
        out = 0xcafe_babe;
        assert_eq!(call(&mut out, &|| Target::Retry), 0);
        assert_eq!(state(out), (4, 1, 1, 0xcafe_babe));
        put(a, 0, 0);
    }

    #[test]
    fn unaligned_count_writes_preserve_adjacent_sentinels() {
        let _g = LSUS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fake_reset();
        let ops = fake_ops();
        let (a, _) = pair(15);
        assert!(put(a, 1, 151));
        let hit = Target::Hit(a, 1, 151);

        #[repr(C, align(8))]
        struct Aligned([u8; 8]);
        fn count_ptr(buf: &mut Aligned) -> *mut u32 {
            buf.0.as_mut_ptr().wrapping_add(1).cast::<u32>()
        }

        let mut raw = Aligned([0xa5u8; 8]);
        let align = core::mem::align_of::<u32>();
        assert!(!(count_ptr(&mut raw) as usize).is_multiple_of(align));

        let read_u32 = |b: &[u8; 8]| u32::from_ne_bytes([b[1], b[2], b[3], b[4]]);

        // SAFETY: offset 1 inside an 8-byte aligned buffer leaves 4 writable unaligned bytes [1..5].
        assert_eq!(unsafe { suspend_on(&ops, hit, count_ptr(&mut raw)) }, 1);
        assert_eq!(
            (raw.0[0], read_u32(&raw.0), &raw.0[5..]),
            (0xa5, 0, &[0xa5; 3][..])
        );

        // SAFETY: 4 writable unaligned bytes at offset 1 inside `raw`.
        assert_eq!(unsafe { suspend_on(&ops, hit, count_ptr(&mut raw)) }, 1);
        assert_eq!(
            (raw.0[0], read_u32(&raw.0), &raw.0[5..]),
            (0xa5, 1, &[0xa5; 3][..])
        );

        // Retry and No leave the unaligned buffer untouched.
        assert_eq!(
            // SAFETY: count_ptr gives 4 writable unaligned bytes raw.0[1..5] (Retry skips write).
            unsafe { resume_on(&ops, Target::Retry, count_ptr(&mut raw)) },
            2
        );
        assert_eq!(
            // SAFETY: count_ptr gives 4 writable unaligned bytes raw.0[1..5] (No skips write).
            unsafe { resume_on(&ops, Target::No, count_ptr(&mut raw)) },
            0
        );
        assert_eq!(
            (raw.0[0], read_u32(&raw.0), &raw.0[5..]),
            (0xa5, 1, &[0xa5; 3][..])
        );

        // SAFETY: 4 writable unaligned bytes at offset 1 inside `raw`.
        assert_eq!(unsafe { resume_on(&ops, hit, count_ptr(&mut raw)) }, 1);
        assert_eq!(
            (raw.0[0], read_u32(&raw.0), &raw.0[5..]),
            (0xa5, 2, &[0xa5; 3][..])
        );

        // SAFETY: 4 writable unaligned bytes at offset 1 inside `raw`.
        assert_eq!(unsafe { resume_on(&ops, hit, count_ptr(&mut raw)) }, 1);
        assert_eq!(
            (raw.0[0], read_u32(&raw.0), &raw.0[5..]),
            (0xa5, 1, &[0xa5; 3][..])
        );

        put(a, 0, 0);
    }
}
