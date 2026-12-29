// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NtSuspendThread returns once the target has stopped (docs/designs/k6-threads-signals.md §12).
//!
//! Wine's NtSuspendThread returns as soon as the server has sent the target its SIGUSR1. On stock
//! Wine the handler runs within microseconds, so the target looks stopped. The x86 emulator defers a
//! suspension that lands in generated code to the next block entry (vmmate-xtajit suspend.rs), and
//! the thread keeps running guest code until then (0.01 to 33.9 ms in suspendprobe runs).
//! Windows stops user-mode execution before SuspendThread returns; an app that works on a suspended
//! thread's memory without GetThreadContext would see the thread still running. Default off, no flip
//! planned.
//!
//! The target is stopped when its suspended select has reported its context: the server then
//! signals the context's internal sync event, the event GetThreadContext already waits on. With the
//! switch on:
//! - ntdll's NtSuspendThread leaves room for an optional handle in the suspend_thread reply (one
//!   obj_handle_t of reply data; settle/tests.rs checks both sides of the lane patch);
//! - the server gives one (SYNCHRONIZE on that sync event, never on the context object, which
//!   get_thread_context would accept and so read the registers with) only when
//!   `vmm_suspend_wait_wanted` says the wait can end without a resume: another thread, a context
//!   still pending, a started thread of an initialised process (the server answers a terminated
//!   target with STATUS_ACCESS_DENIED before it asks);
//! - NtSuspendThread passes it to [`vmm_suspend_settle`], which waits at most the budget and closes it.
//!
//! A wait that times out returns success anyway (Windows' own SuspendThread is asynchronous with
//! respect to kernel-mode work), counted and logged: the first time and every 64th.
//!
//! Switch: `VMMATE_NT_SUSPEND_WAIT=1` (unset or 0: Wine's behaviour, no handle asked for);
//! `VMMATE_NT_SUSPEND_WAIT_MS=<1..=5000>` the budget (default [`DEFAULT_MS`]).

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The budget when `VMMATE_NT_SUSPEND_WAIT_MS` is unset or out of range.
pub const DEFAULT_MS: u32 = 100;
/// The largest budget accepted.
pub const MAX_MS: u32 = 5000;

/// The wait budget in ms; 0: no wait (Wine's behaviour).
static BUDGET_MS: AtomicU32 = AtomicU32::new(0);

/// The budget for these values of `VMMATE_NT_SUSPEND_WAIT` and `VMMATE_NT_SUSPEND_WAIT_MS`; 0: off.
pub fn parse(on: Option<&[u8]>, ms: Option<&[u8]>) -> u32 {
    if crate::fault::parse_mode(on) != crate::fault::MODE_RUST {
        return 0;
    }
    ms.map(crate::config::trim)
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| (1..=MAX_MS).contains(n))
        .unwrap_or(DEFAULT_MS)
}

/// Called once from `vmm_nt_install` (table 0).
pub fn set_budget(ms: u32) {
    BUDGET_MS.store(ms.min(MAX_MS), Ordering::Relaxed);
}

/// ntdll, NtSuspendThread: the budget in ms; 0: do not ask the server for a handle.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_suspend_wait_ms() -> u32 {
    BUDGET_MS.load(Ordering::Relaxed)
}

/// [`vmm_suspend_wait_wanted`]'s flags, as the server knows the target.
pub mod want {
    /// The caller suspends itself: its own handler stops it before the reply is read.
    pub const SELF: u32 = 1;
    /// The target's context object is still pending (no suspended select since the signal).
    pub const PENDING: u32 = 2;
    /// The target has a host thread (init_thread done).
    pub const STARTED: u32 = 4;
    /// The target's process finished its initialisation (stop_thread sends no signal before).
    pub const INIT_DONE: u32 = 8;
}

/// wineserver, suspend_thread: should the reply carry a handle to the target's pending context's
/// sync event? Only when the wait can end without a resume: another started thread that was
/// signalled and has not answered yet. (A held K8b thread never gets here: it is suspended, so its
/// context is NULL and the server does not ask.)
#[unsafe(no_mangle)]
pub extern "C" fn vmm_suspend_wait_wanted(flags: u32) -> i32 {
    let need = want::PENDING | want::STARTED | want::INIT_DONE;
    (flags & need == need && flags & want::SELF == 0) as i32
}

/// ntdll's side of the wait ([`vmm_suspend_settle`]).
#[repr(C)]
pub struct SettleOps {
    pub size: u32,
    /// NtWaitForSingleObject(handle, FALSE, timeout): an NTSTATUS. `timeout` is relative
    /// (negative, 100 ns units).
    pub wait: unsafe extern "C" fn(cx: *mut c_void, handle: u32, timeout: i64) -> u32,
    /// NtClose(handle).
    pub close: unsafe extern "C" fn(cx: *mut c_void, handle: u32),
}

/// [`settle`]: the target answered (or died: the server signals a dying thread's context too).
pub const SETTLED: u32 = 0;
/// [`settle`]: the budget ran out; NtSuspendThread returns anyway.
pub const TIMED_OUT: u32 = 1;
/// [`settle`]: the wait failed (an invalid handle: never expected), or the table was too short.
pub const FAILED: u32 = 2;

const STATUS_WAIT_0: u32 = 0;
const STATUS_TIMEOUT: u32 = 0x102;

/// The two calls [`settle`] makes (the FFI table, or a model in tests).
pub trait Waiter {
    fn wait(&mut self, handle: u32, timeout: i64) -> u32;
    fn close(&mut self, handle: u32);
}

static N_SETTLED: AtomicU64 = AtomicU64::new(0);
static N_TIMED_OUT: AtomicU64 = AtomicU64::new(0);
static N_FAILED: AtomicU64 = AtomicU64::new(0);
static WAIT_MAX_NS: AtomicU64 = AtomicU64::new(0);
static WAIT_SUM_NS: AtomicU64 = AtomicU64::new(0);

/// The process's counts so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub settled: u64,
    pub timed_out: u64,
    pub failed: u64,
    pub wait_max_ns: u64,
    pub wait_sum_ns: u64,
}

pub fn stats() -> Stats {
    Stats {
        settled: N_SETTLED.load(Ordering::Relaxed),
        timed_out: N_TIMED_OUT.load(Ordering::Relaxed),
        failed: N_FAILED.load(Ordering::Relaxed),
        wait_max_ns: WAIT_MAX_NS.load(Ordering::Relaxed),
        wait_sum_ns: WAIT_SUM_NS.load(Ordering::Relaxed),
    }
}

/// Waits on the target's context sync event `handle` for at most `budget_ms`, then closes it.
/// The handle is closed on every path (a failed wait included); budget 0 only closes it.
pub fn settle<W: Waiter>(handle: u32, budget_ms: u32, w: &mut W) -> u32 {
    if budget_ms == 0 {
        w.close(handle);
        return SETTLED;
    }
    let t0 = vmmate_bstats::unix::mono_ns();
    let st = w.wait(handle, -(budget_ms.min(MAX_MS) as i64) * 10_000);
    let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
    w.close(handle);
    match st {
        STATUS_WAIT_0 => {
            N_SETTLED.fetch_add(1, Ordering::Relaxed);
            WAIT_SUM_NS.fetch_add(ns, Ordering::Relaxed);
            WAIT_MAX_NS.fetch_max(ns, Ordering::Relaxed);
            SETTLED
        }
        STATUS_TIMEOUT => {
            let n = N_TIMED_OUT.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_multiple_of(64) {
                crate::log::line(format_args!(
                    "SuspendThread: target still running after {budget_ms} ms, returning anyway (timeouts {n}, settled {}, longest settled wait {} us)",
                    N_SETTLED.load(Ordering::Relaxed),
                    WAIT_MAX_NS.load(Ordering::Relaxed) / 1000
                ));
            }
            TIMED_OUT
        }
        _ => {
            failed(format_args!("wait status {st:#x}"));
            FAILED
        }
    }
}

/// Counts a failed wait and logs it: the first time and every 64th.
fn failed(why: core::fmt::Arguments<'_>) {
    let n = N_FAILED.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(64) {
        crate::log::line(format_args!(
            "SuspendThread: no wait for the target to stop ({why}), returning anyway (failed {n})"
        ));
    }
}

struct Ffi<'a> {
    ops: &'a SettleOps,
    cx: *mut c_void,
}

impl Waiter for Ffi<'_> {
    fn wait(&mut self, handle: u32, timeout: i64) -> u32 {
        // SAFETY: the caller's table and context (vmm_suspend_settle's contract).
        unsafe { (self.ops.wait)(self.cx, handle, timeout) }
    }
    fn close(&mut self, handle: u32) {
        // SAFETY: as above.
        unsafe { (self.ops.close)(self.cx, handle) }
    }
}

/// ntdll, NtSuspendThread after a successful suspend_thread whose reply carried `handle`: waits
/// for the target to stop (at most the budget) and closes the handle. Returns [`SETTLED`],
/// [`TIMED_OUT`] or [`FAILED`] (logged; a table shorter than [`SettleOps`] has no `close`, so
/// only then the handle stays open); NtSuspendThread's own result does not change.
///
/// # Safety
/// `ops` is a valid static table whose callbacks may be called with `cx`; `handle` is a handle the
/// caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_suspend_settle(
    handle: u32,
    ops: *const SettleOps,
    cx: *mut c_void,
) -> u32 {
    // SAFETY: caller contract (a static table).
    let ops = unsafe { &*ops };
    // a glue whose table is shorter than SettleOps: never reached (the header and the crate ship
    // together, settle::tests::settle_ops_match). `close` is its last field, so such a table has no
    // close to call: the one handle stays open, and the line says so.
    if (ops.size as usize) < core::mem::size_of::<SettleOps>() {
        failed(format_args!(
            "ops table size {}, handle {handle:#x} left open",
            ops.size
        ));
        return FAILED;
    }
    settle(handle, vmm_suspend_wait_ms(), &mut Ffi { ops, cx })
}

#[cfg(test)]
mod tests;
