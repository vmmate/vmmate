// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The C interface of K3 (engine/nt/vmmate_nt.h, engine patch 0064).
//!
//! Wine's own C code calls `Nt*` functions directly, not through the system-call table
//! (vmmate-nt.md §1), so each Wine function that takes a sync handle starts with a hook:
//! `if (vmm_sync_is_local(h) && (st = vmm_sync_xxx(h, ..., &fwd)) != VMM_SYNC_FORWARD) return st;`
//! and continues with `h = fwd` when the object was promoted. The served entries (`sys/sync.rs`,
//! `sys/wait.rs`) call the same functions. Every function here runs outside the dispatcher lock
//! when it touches the caller's memory (a bad pointer faults into Wine's syscall fault path).

use super::status::*;
use super::wait::{self, Out};
use super::*;

/// `vmm_sync_init`: registers Wine's side (`host.rs`). Returns 1 when K3 is on (msync).
///
/// # Safety
/// `host` points to a table that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_init(host: *const host::Host) -> i32 {
    // SAFETY: caller contract.
    unsafe { host::set(host) };
    enabled() as i32
}

/// `NtClose` of a local handle.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_close(h: u64) -> u32 {
    close(h)
}

/// `NtDuplicateObject` from this process of local handle `src`. `same_process`: the target is
/// this process too. Returns the status (the new handle in `*dst`), or `VMM_SYNC_FORWARD` with
/// the promoted server handle in `*fwd` (another process, or an inheritable duplicate): the
/// caller then lets Wine duplicate `*fwd` *without* `DUPLICATE_CLOSE_SOURCE` (other local
/// handles may share the server object) and closes `src` with `vmm_sync_close` on success.
///
/// # Safety
/// `dst` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_dup(
    src: u64,
    same_process: u32,
    dst: *mut u64,
    access: u32,
    attributes: u32,
    options: u32,
    fwd: *mut u64,
) -> u32 {
    if same_process != 0 {
        let (st, nh) = dup_local(src, access, attributes, options);
        if st != VMM_FORWARD {
            if st == STATUS_SUCCESS {
                if dst.is_null() {
                    // no place for the duplicate (only DUPLICATE_CLOSE_SOURCE mattered)
                    close(nh);
                } else {
                    // SAFETY: caller's pointer.
                    unsafe { *dst = nh };
                }
            }
            return st;
        }
    }
    match promote_why(src, "duplicate to another process or inheritable") {
        Ok(s) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            VMM_FORWARD
        }
        Err(st) => st,
    }
}

/// The server handle for local `h`, promoting it (`wine_server_obj_handle` in Wine's ntdll
/// code: patch 0064 routes every handle Wine sends to its server through this).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_server_handle(h: u64) -> u64 {
    server_handle(h)
}

/// `ObjectHandleFlagInformation` on a local handle: protect-from-close is kept locally, an
/// inheritable handle has to be a server handle (`VMM_SYNC_FORWARD`, `*fwd` = promoted).
///
/// # Safety
/// `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_set_handle_flags(
    h: u64,
    inherit: u32,
    protect: u32,
    fwd: *mut u64,
) -> u32 {
    if inherit != 0 {
        return match promote_why(h, "inheritable handle flag") {
            Ok(s) => {
                // the child gets S at S's value; the program hands it V (patch 0075)
                set_inherit_attr(h, true);
                // the local value keeps protect-from-close too: NtClose checks it there, and the
                // system handle lists report it (patch 0114 ("handles"))
                let _ = set_protect(h, protect != 0);
                // SAFETY: caller's pointer.
                unsafe { *fwd = s };
                VMM_FORWARD
            }
            Err(st) => st,
        };
    }
    let st = set_protect(h, protect != 0);
    if st == STATUS_SUCCESS && promoted(h) {
        // the server handle carries the flags the server acts on (inheritance)
        set_inherit_attr(h, false);
        let g = Guard::new();
        if let Some((_, i, _)) = g.lookup(h) {
            // SAFETY: caller's pointer.
            unsafe { *fwd = g.o(i).shadow };
            return VMM_FORWARD;
        }
    }
    st
}

/// The inherited-handle aliases for a child created with inheritance (patch 0075): up to `cap`
/// values `(V << 32) | S` (see `sync::inherit_aliases`); the count.
///
/// # Safety
/// `out` writable for `cap` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_inherit_aliases(out: *mut u64, cap: u32) -> u32 {
    if !enabled() || out.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let s = unsafe { core::slice::from_raw_parts_mut(out, cap as usize) };
    inherit_aliases(s) as u32
}

/// `ObjectHandleFlagInformation` of a local handle (`NtQueryObject`): 0 = success with the
/// flags in `out` (`[Inherit, ProtectFromClose]`), else `VMM_SYNC_FORWARD` (promoted: `*fwd`) or
/// an error.
///
/// # Safety
/// `out` writable for 2 bytes; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_handle_flags(h: u64, out: *mut u8, fwd: *mut u64) -> u32 {
    let g = Guard::new();
    let Some((_, i, e)) = g.lookup(h) else {
        return STATUS_INVALID_HANDLE;
    };
    let shadow = g.o(i).shadow;
    drop(g);
    if shadow != 0 {
        // SAFETY: caller's pointer.
        unsafe { *fwd = shadow };
        return VMM_FORWARD;
    }
    // SAFETY: caller's pointer.
    unsafe {
        *out = 0;
        *out.add(1) = (e.attr & OBJ_PROTECT_CLOSE != 0) as u8;
    }
    STATUS_SUCCESS
}

macro_rules! out_or_fwd {
    ($r:expr, $fwd:expr, |$v:pat_param| $write:block) => {
        match $r {
            (Res::Done(st), $v) => {
                if st == STATUS_SUCCESS $write
                st
            }
            (Res::Fwd(s), _) => {
                // SAFETY: caller's pointer.
                unsafe { *$fwd = s };
                VMM_FORWARD
            }
        }
    };
}

/// `NtSetEvent`.
///
/// # Safety
/// `prev` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_set_event(h: u64, prev: *mut i32, fwd: *mut u64) -> u32 {
    out_or_fwd!(ops::set_event(h), fwd, |p| {
        if !prev.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *prev = p };
        }
    })
}

/// `NtResetEvent`.
///
/// # Safety
/// As `vmm_sync_set_event`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_reset_event(h: u64, prev: *mut i32, fwd: *mut u64) -> u32 {
    out_or_fwd!(ops::reset_event(h), fwd, |p| {
        if !prev.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *prev = p };
        }
    })
}

/// `NtPulseEvent`.
///
/// # Safety
/// As `vmm_sync_set_event`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_pulse_event(h: u64, prev: *mut i32, fwd: *mut u64) -> u32 {
    out_or_fwd!(ops::pulse_event(h), fwd, |p| {
        if !prev.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *prev = p };
        }
    })
}

/// `NtQueryEvent` (EventBasicInformation; the class and length are checked by the caller).
///
/// # Safety
/// `info` writable for 8 bytes; `ret_len` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_query_event(
    h: u64,
    info: *mut u32,
    ret_len: *mut u32,
    fwd: *mut u64,
) -> u32 {
    out_or_fwd!(ops::query_event(h), fwd, |(ty, state)| {
        // SAFETY: caller's pointers.
        unsafe {
            *info = ty;
            *info.add(1) = state as u32;
            if !ret_len.is_null() {
                *ret_len = 8;
            }
        }
    })
}

/// `NtReleaseSemaphore`.
///
/// # Safety
/// `prev` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_release_semaphore(
    h: u64,
    count: u32,
    prev: *mut i32,
    fwd: *mut u64,
) -> u32 {
    out_or_fwd!(ops::release_semaphore(h, count), fwd, |p| {
        if !prev.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *prev = p };
        }
    })
}

/// `NtQuerySemaphore` (SemaphoreBasicInformation; class and length checked by the caller).
///
/// # Safety
/// `info` writable for 8 bytes; `ret_len` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_query_semaphore(
    h: u64,
    info: *mut i32,
    ret_len: *mut u32,
    fwd: *mut u64,
) -> u32 {
    out_or_fwd!(ops::query_semaphore(h), fwd, |(cur, max)| {
        // SAFETY: caller's pointers.
        unsafe {
            *info = cur;
            *info.add(1) = max;
            if !ret_len.is_null() {
                *ret_len = 8;
            }
        }
    })
}

/// `NtReleaseMutant`.
///
/// # Safety
/// `prev` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_release_mutant(h: u64, prev: *mut i32, fwd: *mut u64) -> u32 {
    out_or_fwd!(ops::release_mutant(h), fwd, |p| {
        if !prev.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *prev = p };
        }
    })
}

/// `NtQueryMutant` (MutantBasicInformation; class and length checked by the caller).
///
/// # Safety
/// `info` writable for 8 bytes; `ret_len` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_query_mutant(
    h: u64,
    info: *mut u8,
    ret_len: *mut u32,
    fwd: *mut u64,
) -> u32 {
    out_or_fwd!(ops::query_mutant(h), fwd, |(cur, mine, ab)| {
        // SAFETY: caller's pointers.
        unsafe {
            info.cast::<i32>().write_unaligned(cur);
            *info.add(4) = mine as u8;
            *info.add(5) = ab as u8;
            if !ret_len.is_null() {
                *ret_len = 8;
            }
        }
    })
}

/// `NtSetTimer`. A timer with an APC routine is promoted (Wine's server queues the APC).
///
/// # Safety
/// `when` readable; `state` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_set_timer(
    h: u64,
    when: *const i64,
    callback: *const libc::c_void,
    resume: u32,
    period: i32,
    state: *mut u8,
    fwd: *mut u64,
) -> u32 {
    if !callback.is_null() {
        return match promote_why(h, "timer with an APC routine") {
            Ok(s) => {
                // SAFETY: caller's pointer.
                unsafe { *fwd = s };
                VMM_FORWARD
            }
            Err(st) => st,
        };
    }
    // SAFETY: caller's pointer (read before any lock).
    let due = unsafe { *when };
    let st = out_or_fwd!(ops::set_timer(h, due, period), fwd, |p| {
        if !state.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *state = p as u8 };
        }
    });
    if st == STATUS_SUCCESS && resume & 0xff != 0 {
        return STATUS_TIMER_RESUME_IGNORED;
    }
    st
}

/// `NtCancelTimer`.
///
/// # Safety
/// `state` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_cancel_timer(h: u64, state: *mut u8, fwd: *mut u64) -> u32 {
    out_or_fwd!(ops::cancel_timer(h), fwd, |p| {
        if !state.is_null() {
            // SAFETY: caller's pointer.
            unsafe { *state = p as u8 };
        }
    })
}

/// `NtQueryTimer` (TimerBasicInformation; class and length checked by the caller).
///
/// # Safety
/// `info` writable for 16 bytes; `ret_len` NULL or writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_query_timer(
    h: u64,
    info: *mut u8,
    ret_len: *mut u32,
    fwd: *mut u64,
) -> u32 {
    out_or_fwd!(ops::query_timer(h), fwd, |(rem, st)| {
        // SAFETY: caller's pointers.
        unsafe {
            info.cast::<i64>().write_unaligned(rem);
            *info.add(8) = st as u8;
            if !ret_len.is_null() {
                *ret_len = 16;
            }
        }
    })
}

/// Reads an NT timeout pointer (NULL = infinite).
///
/// # Safety
/// `timeout` NULL or readable.
unsafe fn read_timeout(timeout: *const i64) -> Option<i64> {
    // SAFETY: caller contract.
    (!timeout.is_null()).then(|| unsafe { *timeout })
}

/// `NtWaitForMultipleObjects` / `NtWaitForSingleObject` with at least one local handle.
/// `VMM_SYNC_FORWARD`: run Wine's wait on the `count` handles in `fwd` (promoted ones replaced).
///
/// # Safety
/// `handles` readable for `count` handles (1..=64); `timeout` NULL or readable; `fwd` writable
/// for `count` handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_wait(
    count: u32,
    handles: *const u64,
    wait_all: u32,
    alertable: u32,
    timeout: *const i64,
    fwd: *mut u64,
) -> u32 {
    let n = count as usize;
    if n == 0 || n > MAXW {
        return STATUS_INVALID_PARAMETER_1;
    }
    let mut hs = [0u64; MAXW];
    // SAFETY: caller contract (copied before any lock).
    unsafe { core::ptr::copy_nonoverlapping(handles, hs.as_mut_ptr(), n) };
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(h) = host::get() {
        // SAFETY: host call (patch 0050's kept requests go before the thread waits).
        unsafe { (h.flush)() };
    }
    match wait::wait(&hs[..n], wait_all & 0xff != 0, alertable & 0xff != 0, to) {
        Out::Done(VMM_FORWARD) => {
            // SAFETY: caller's buffer.
            unsafe { core::ptr::copy_nonoverlapping(hs.as_ptr(), fwd, n) };
            VMM_FORWARD
        }
        Out::Done(st) => st,
        Out::Fwd(f) => {
            // SAFETY: caller's buffer.
            unsafe { core::ptr::copy_nonoverlapping(f.as_ptr(), fwd, n) };
            VMM_FORWARD
        }
    }
}

/// `NtSignalAndWaitForSingleObject` with a local handle in it. `VMM_SYNC_FORWARD`: run Wine's
/// call on `fwd[0]` (signal) and `fwd[1]` (wait), both server handles.
///
/// # Safety
/// `timeout` NULL or readable; `fwd` writable for 2 handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_signal_and_wait(
    signal: u64,
    wait_h: u64,
    alertable: u32,
    timeout: *const i64,
    fwd: *mut u64,
) -> u32 {
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(h) = host::get() {
        // SAFETY: host call.
        unsafe { (h.flush)() };
    }
    let both_local = is_local(signal)
        && is_local(wait_h)
        && handle_info(signal).is_some()
        && handle_info(wait_h).is_some()
        && !promoted(signal)
        && !promoted(wait_h);
    if both_local {
        match ops::signal_object(signal) {
            Res::Done(STATUS_SUCCESS) => {}
            Res::Done(st) => return st,
            Res::Fwd(_) => return forward_pair(signal, wait_h, fwd),
        }
        return match wait::wait(&[wait_h], false, alertable & 0xff != 0, to) {
            Out::Done(VMM_FORWARD) | Out::Fwd(_) => {
                // the wait object was promoted meanwhile: the signal is done, Wine waits
                let s = server_handle(wait_h);
                match host::get() {
                    // SAFETY: host call on a server handle.
                    Some(h) => unsafe { (h.wait_single)(s, alertable, timeout) },
                    None => STATUS_INVALID_HANDLE,
                }
            }
            Out::Done(st) => st,
        };
    }
    forward_pair(signal, wait_h, fwd)
}

fn promoted(h: u64) -> bool {
    let g = Guard::new();
    g.lookup(h).is_some_and(|(_, i, _)| g.o(i).shadow != 0)
}

fn forward_pair(signal: u64, wait_h: u64, fwd: *mut u64) -> u32 {
    let tr = |h: u64| {
        if is_local(h) {
            promote_why(h, "signal-and-wait with a server object")
        } else {
            Ok(h)
        }
    };
    match (tr(signal), tr(wait_h)) {
        (Ok(a), Ok(b)) => {
            // SAFETY: caller's buffer.
            unsafe {
                *fwd = a;
                *fwd.add(1) = b;
            }
            VMM_FORWARD
        }
        (Err(st), _) | (_, Err(st)) => st,
    }
}

/// `NtDelayExecution`. `VMM_SYNC_FORWARD`: Wine's own (no msync, no kqueue).
///
/// # Safety
/// `timeout` NULL or readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_delay(alertable: u32, timeout: *const i64) -> u32 {
    // Wine's own callers come here through patch 0064's hook: the switches of the served entry
    // (VMMATE_NT_WAIT=0, VMMATE_NT_OFF/FALLBACK=NtDelayExecution) apply to them too.
    let e = &crate::sys::wait::DELAY;
    if !enabled() || e.installed_id().is_none() || e.flags() & crate::table::F_FALLBACK != 0 {
        return VMM_FORWARD;
    }
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(h) = host::get() {
        // SAFETY: host call.
        unsafe { (h.flush)() };
    }
    wait::delay(alertable & 0xff != 0, to)
}

/// Counters: created, promoted, live, waits, blocked, mixed, alertable (7 values).
///
/// # Safety
/// `out` writable for 7 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_stats(out: *mut u64) {
    let s = stats();
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()) };
}

/// Called first by Wine's SIGUSR1 (suspend) and SIGQUIT (kill) handlers: 1 when the thread is
/// inside K3's dispatcher lock, where the signal is held back and raised again on leaving.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_defer_signal(sig: i32) -> i32 {
    signals::defer(sig)
}

/// The calling thread is parked for good in its SIGQUIT handler while the process exits (patch
/// 0068): its owned mutexes are abandoned to their waiters and its wait block is released, as
/// its thread exit would. Called with every signal blocked.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_thread_gone() {
    wait::thread_gone();
}

/// APCs between this process's threads (`apc.rs`) belong to family WAIT: `VMMATE_NT=0`,
/// `VMMATE_NT_WAIT=0` and `VMMATE_NT_OFF=NtDelayExecution` turn them off with the waits, and
/// `VMMATE_NT_APC=0` alone.
fn apc_allowed() -> bool {
    let e = &crate::sys::wait::DELAY;
    enabled() && e.installed_id().is_some() && e.flags() & crate::table::F_FALLBACK == 0
}

/// `NtQueueApcThreadEx2` without a reserve object or flags (patch 0072): `STATUS_SUCCESS` when
/// queued for a thread of this process, `VMM_FORWARD` for the wineserver's `queue_apc`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_queue_apc(thread: u64, func: u64, a1: u64, a2: u64, a3: u64) -> u32 {
    if !apc_allowed() {
        return VMM_FORWARD;
    }
    apc::queue(thread, func, [a1, a2, a3])
}

/// Wine's `server_select` with `SELECT_ALERTABLE` (patch 0072): `op` 0 = no objects, 1 = a wait,
/// 2 = another operation; `abs_timeout` as the request's (0 = do not block). Returns 0 (go to
/// the server), 1 (an APC of the ring is in `out`: func, arg1..3), 2 (nothing queued: return
/// `STATUS_TIMEOUT`), 3 (go to the server, then `vmm_sync_apc_leave`).
///
/// # Safety
/// `out` writable for 4 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_apc_enter(op: u32, abs_timeout: i64, out: *mut u64) -> u32 {
    if !apc_allowed() {
        return apc::ENTER_SERVER;
    }
    let mut a = apc::Apc::default();
    let r = apc::enter(op, abs_timeout != 0, &mut a);
    if r == apc::ENTER_TAKEN {
        // SAFETY: caller contract.
        unsafe {
            *out = a.func;
            *out.add(1) = a.args[0];
            *out.add(2) = a.args[1];
            *out.add(3) = a.args[2];
        }
    }
    r
}

/// After a `server_select` that `vmm_sync_apc_enter` answered with 3.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_apc_leave() {
    apc::leave();
}

/// The calling thread has APCs in its ring (msync's alertable waits check it with their alert
/// record).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_apc_pending() -> u32 {
    (apc_allowed() && apc::pending()) as u32
}

/// APC counters: queued here, queued through the server, taken from a ring, checks answered
/// without a request (4 values).
///
/// # Safety
/// `out` writable for 4 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_apc_stats(out: *mut u64) {
    let s = apc::stats();
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()) };
}

/// `vmm_sync_apc_init`: registers what same-process user APCs need from Wine (patch 0072).
///
/// # Safety
/// `host` points to a table that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_apc_init(host: *const host::ApcHost) {
    // SAFETY: caller contract.
    unsafe { host::set_apc(host) };
}

/// Completion ports and keyed events (patch 0080) belong to family SYNC with the other local
/// objects: they exist only while their create entries serve (`VMMATE_NT=0`,
/// `VMMATE_NT_SYNC=0`, `VMMATE_NT_OFF=NtCreateIoCompletion` / `NtCreateKeyedEvent`).
fn entry_serves(e: &crate::table::Entry) -> bool {
    enabled() && e.installed_id().is_some() && e.flags() & crate::table::F_FALLBACK == 0
}

/// `vmm_sync_port_init`: registers what local completion ports and keyed events need from Wine
/// (patch 0080).
///
/// # Safety
/// `host` points to a table that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_port_init(host: *const host::PortHost) {
    // SAFETY: caller contract.
    unsafe { host::set_port(host) };
    // k9f: `VMMATE_NT_PORT_STATS=1`: the port, feed and ring counters on stderr at exit (proof
    // that a test run took the ring path)
    // SAFETY: NUL-terminated name; read once at init (the environment is set before the process runs).
    let on = unsafe {
        let p = libc::getenv(c"VMMATE_NT_PORT_STATS".as_ptr());
        !p.is_null() && *p == b'1' as libc::c_char
    };
    if on {
        // SAFETY: registering a plain extern "C" function.
        unsafe { libc::atexit(print_port_stats) };
    }
}

extern "C" fn print_port_stats() {
    let p = iocp::stats();
    let f = iocp::feed_stats();
    let r = iocp::ring_stats();
    crate::log::line(format_args!(
        "ports pid {}: posted {} removed {} waited {} feeds {} fetches {} fed {} ringed {} ring_waits {} fetch_empty {} ring_dropped {} data {} data_short {} ring_claimed {} data_redo {} data_taken {} data_forced {} data_recopy {} hold_retry {}",
        // SAFETY: plain libc call.
        unsafe { libc::getpid() },
        p[0],
        p[1],
        p[2],
        f[0],
        f[1],
        f[2],
        r[0],
        r[1],
        r[2],
        r[3],
        iocp::STAT_DATA.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_DATA_SHORT.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_RING_CLAIMED.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_DATA_REDO.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_DATA_TAKEN.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_DATA_FORCED.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_DATA_RECOPY.load(core::sync::atomic::Ordering::Relaxed),
        iocp::STAT_HOLD_RETRY.load(core::sync::atomic::Ordering::Relaxed)
    ));
}

/// `NtSetIoCompletion` on a local handle.
///
/// # Safety
/// `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_set_io_completion(
    h: u64,
    key: u64,
    value: u64,
    status: u32,
    info: u64,
    fwd: *mut u64,
) -> u32 {
    if let Some(hst) = host::get() {
        // SAFETY: host call (kept requests go before another thread can see the packet).
        unsafe { (hst.flush)() };
    }
    match iocp::post(h, key, value, status, info) {
        Res::Done(st) => st,
        Res::Fwd(s) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            VMM_FORWARD
        }
    }
}

/// `IO_STATUS_BLOCK` (64-bit layout: the status in the first 4 bytes of an 8-byte union).
#[repr(C)]
pub struct Iosb {
    pub status: u32,
    pub pad: u32,
    pub info: u64,
}

/// `FILE_IO_COMPLETION_INFORMATION` (64-bit layout).
#[repr(C)]
pub struct CompletionInfo {
    pub key: u64,
    pub value: u64,
    pub iosb: Iosb,
}

/// # Safety
/// `io` writable.
unsafe fn write_iosb(io: *mut Iosb, p: &iocp::Pkt) {
    // SAFETY: caller contract. The status fills the whole pointer-sized word, zero-extended, as on
    // Windows (GetQueuedCompletionStatusEx's OVERLAPPED_ENTRY.Internal is this word).
    unsafe {
        core::ptr::addr_of_mut!((*io).status).write_unaligned(p.status);
        core::ptr::addr_of_mut!((*io).pad).write_unaligned(0);
        core::ptr::addr_of_mut!((*io).info).write_unaligned(p.info);
    }
}

/// `NtRemoveIoCompletion` on a local handle (not alertable).
///
/// # Safety
/// `key`, `value`, `io` writable; `timeout` NULL or readable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_remove_io_completion(
    h: u64,
    key: *mut u64,
    value: *mut u64,
    io: *mut libc::c_void,
    timeout: *const i64,
    fwd: *mut u64,
) -> u32 {
    let io = io as *mut Iosb;
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(hst) = host::get() {
        // SAFETY: host call (patch 0050's kept requests go before the thread waits).
        unsafe { (hst.flush)() };
    }
    let mut p = [iocp::Pkt::ZERO];
    match iocp::remove(h, &mut p, false, to) {
        iocp::Removed::Done(STATUS_SUCCESS, _) => {
            // SAFETY: caller's pointers.
            unsafe {
                key.write_unaligned(p[0].key);
                value.write_unaligned(p[0].value);
                write_iosb(io, &p[0]);
            }
            STATUS_SUCCESS
        }
        iocp::Removed::Done(st, _) => st,
        iocp::Removed::Fwd(s) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            VMM_FORWARD
        }
    }
}

/// `NtRemoveIoCompletionEx` on a local handle: up to `count` packets (at most 64 per call here,
/// as many as are queued; a removal that has to wait returns one).
///
/// # Safety
/// `info` writable for `count` entries; `written` writable; `timeout` NULL or readable; `fwd`
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_remove_io_completion_ex(
    h: u64,
    info: *mut libc::c_void,
    count: u32,
    written: *mut u32,
    timeout: *const i64,
    alertable: u32,
    fwd: *mut u64,
) -> u32 {
    if count == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let info = info as *mut CompletionInfo;
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(hst) = host::get() {
        // SAFETY: host call.
        unsafe { (hst.flush)() };
    }
    let mut p = [iocp::Pkt::ZERO; MAXW];
    let n = (count as usize).min(MAXW);
    let (st, got) = match iocp::remove(h, &mut p[..n], alertable & 0xff != 0, to) {
        iocp::Removed::Done(st, got) => (st, got),
        iocp::Removed::Fwd(s) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            return VMM_FORWARD;
        }
    };
    for (i, q) in p[..got].iter().enumerate() {
        // SAFETY: caller's array (count entries).
        unsafe {
            let e = info.add(i);
            core::ptr::addr_of_mut!((*e).key).write_unaligned(q.key);
            core::ptr::addr_of_mut!((*e).value).write_unaligned(q.value);
            write_iosb(core::ptr::addr_of_mut!((*e).iosb), q);
        }
    }
    // SAFETY: caller's pointer (Wine reports 1 when nothing was removed).
    unsafe { *written = got.max(1) as u32 };
    if got > 0 { STATUS_SUCCESS } else { st }
}

/// `NtQueryIoCompletion(IoCompletionBasicInformation)` on a local handle: the depth.
///
/// # Safety
/// `depth` writable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_query_io_completion(
    h: u64,
    depth: *mut u32,
    fwd: *mut u64,
) -> u32 {
    match iocp::query(h) {
        (Res::Done(STATUS_SUCCESS), d) => {
            // SAFETY: caller's pointer.
            unsafe { depth.write_unaligned(d) };
            STATUS_SUCCESS
        }
        (Res::Done(st), _) => st,
        (Res::Fwd(s), _) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            VMM_FORWARD
        }
    }
}

/// `NtWaitForKeyedEvent` (`release` 0) / `NtReleaseKeyedEvent` (1) on a local handle or on the
/// process's own keyed event (handle 0). `VMM_SYNC_FORWARD`: Wine's call on `*fwd` (a promoted
/// keyed event, or `h` itself when K3 does not serve keyed events).
///
/// # Safety
/// `timeout` NULL or readable; `fwd` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_keyed(
    h: u64,
    key: u64,
    release: u32,
    alertable: u32,
    timeout: *const i64,
    fwd: *mut u64,
) -> u32 {
    if !entry_serves(&crate::sys::sync::CREATE_KEYED_EVENT) {
        // SAFETY: caller's pointer.
        unsafe { *fwd = h };
        return VMM_FORWARD;
    }
    if key & 1 != 0 {
        return STATUS_INVALID_PARAMETER_1;
    }
    // SAFETY: caller contract.
    let to = unsafe { read_timeout(timeout) };
    if let Some(hst) = host::get() {
        // SAFETY: host call.
        unsafe { (hst.flush)() };
    }
    match keyed::op(h, key, release & 0xff != 0, alertable & 0xff != 0, to) {
        keyed::KOut::Done(VMM_FORWARD) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = h };
            VMM_FORWARD
        }
        keyed::KOut::Done(st) => st,
        keyed::KOut::Fwd(s) => {
            // SAFETY: caller's pointer.
            unsafe { *fwd = s };
            VMM_FORWARD
        }
    }
}

/// `FileCompletionInformation` with completion port `h`: the server port the file's completions
/// go to when `h` is a local port (its feed, k3-sync.md 5.1, made on first use; the port stays
/// local), else 0 (Wine's `wine_server_obj_handle` then promotes a local `h` as before).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sync_port_feed(h: u64) -> u64 {
    if !is_local(h) || !entry_serves(&crate::sys::sync::CREATE_IO_COMPLETION) {
        return 0;
    }
    iocp::feed(h)
}

/// Port and keyed-event counters: posted, removed, removals that waited, keyed operations here,
/// keyed operations that blocked (5 values).
///
/// # Safety
/// `out` writable for 5 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sync_port_stats(out: *mut u64) {
    let p = iocp::stats();
    let k = keyed::stats();
    let s = [p[0], p[1], p[2], k[0], k[1]];
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()) };
}

/// The wineserver's object type index of a local object kind (the position in `server/directory.c`'s
/// `types[]`: event 8, mutex 9, semaphore 10, timer 11, keyed event 12, completion 16), which
/// `SystemHandleInformation` reports.
pub fn server_type_index(kind: u8) -> u32 {
    match kind {
        K_EVENT_MANUAL | K_EVENT_AUTO => 8,
        K_MUTEX => 9,
        K_SEMAPHORE => 10,
        K_TIMER_MANUAL | K_TIMER_AUTO => 11,
        K_KEYED => 12,
        K_IOCP => 16,
        _ => 0,
    }
}

/// `NtQuerySystemInformation(SystemHandleInformation / SystemExtendedHandleInformation)` (engine
/// patch 0114 ("handles")): the server lists only its own handles, so ntdll appends this process's local ones.
/// Writes up to `max` entries of four u32 each (handle value, granted access, attributes as
/// `OBJ_INHERIT` 2 | `OBJ_PROTECT_CLOSE` 1, server type index) and returns how many there are
/// (which may be more than `max`).
///
/// # Safety
/// `out` is writable for `4 * max` u32s (or null with `max` 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_local_handle_list(out: *mut u32, max: u32) -> u32 {
    if !crate::obj::local::enabled() {
        return 0;
    }
    let mut n = 0u32;
    crate::obj::local::for_each(|h, r| {
        if n < max && !out.is_null() {
            let mut attrs = 0;
            if r.attrs & crate::obj::local::ATTR_INHERIT != 0 {
                attrs |= 2;
            }
            if r.attrs & crate::obj::local::ATTR_PROTECT != 0 {
                attrs |= 1;
            }
            // SAFETY: n < max, caller contract.
            unsafe {
                let e = out.add(4 * n as usize);
                *e = h;
                *e.add(1) = r.access;
                *e.add(2) = attrs;
                *e.add(3) = server_type_index(r.kind);
            }
        }
        n += 1;
    });
    n
}

/// kernel-diet `ovdone` (ntdll, `server_read_file` and friends): 1 when this I/O asks the server to
/// finish it in its request and leave the packet to the caller: an overlapped call on a port (a
/// completion context), no event, no APC.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ovdone_ask(event: u64, apc: u64, apc_context: u64) -> i32 {
    (event == 0 && apc == 0 && apc_context != 0 && iocp::ovdone_on()) as i32
}

/// kernel-diet `ovdone`: the caller wrote the IOSB; posts the packet the reply asked it to post. 0
/// when done, else the server port handle to post it to (`add_completion`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ovdone_post(
    cookie: u64,
    key: u64,
    value: u64,
    status: u32,
    info: u64,
) -> u64 {
    iocp::ovdone_post(cookie, key, value, status, info)
}
