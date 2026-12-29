// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Signal, release, query and timer operations on local objects (documented NT semantics).
//! Each takes the dispatcher lock once, changes the state, hands the object to its waiters and
//! wakes them after the lock is released. Results that go to user memory are returned as values
//! (the callers write them outside the lock).

use super::status::*;
use super::wait::{self, Wakes};
use super::*;

fn ev(k: u8) -> bool {
    is_event(k)
}
fn sem(k: u8) -> bool {
    k == K_SEMAPHORE
}
fn mtx(k: u8) -> bool {
    k == K_MUTEX
}
fn tmr(k: u8) -> bool {
    is_timer(k)
}

/// Runs `f` on a checked object; `Fwd` for promoted ones.
fn with<R>(
    h: u64,
    kinds: fn(u8) -> bool,
    access: u32,
    f: impl FnOnce(&Guard, u32, &mut Wakes) -> (u32, R),
) -> Result<(u32, R), Res> {
    let (g, i) = checked(h, kinds, access)?;
    let mut wakes = Wakes::new();
    let r = f(&g, i, &mut wakes);
    drop(g);
    wakes.run();
    Ok(r)
}

fn res<R: Default>(r: Result<(u32, R), Res>) -> (Res, R) {
    match r {
        Ok((st, v)) => (Res::Done(st), v),
        Err(e) => (e, R::default()),
    }
}

/// Kill-safety probe hook (lifebench `rustkill`): `VMMATE_TEST_LOCK_SLEEP_US=<n>` (1 to 100000)
/// makes NtSetEvent on a local event sleep `n` µs inside the dispatcher lock, so a TerminateThread
/// lands while the lock is held. Read once; unset, one relaxed load.
fn test_lock_sleep() {
    static US: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
    let mut us = US.load(core::sync::atomic::Ordering::Relaxed);
    if us == u32::MAX {
        // SAFETY: a NUL-terminated name; the value is read at once (the environment is not
        // changed while threads run).
        let p = unsafe { libc::getenv(c"VMMATE_TEST_LOCK_SLEEP_US".as_ptr()) };
        // SAFETY: getenv's string, NUL-terminated, when not null.
        let v = (!p.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes());
        us = lock_sleep_us(v);
        US.store(us, core::sync::atomic::Ordering::Relaxed);
    }
    if us != 0 {
        // SAFETY: plain libc call.
        unsafe { libc::usleep(us) };
    }
}

/// The hook's sleep from the variable's value (0: off).
pub(crate) fn lock_sleep_us(v: Option<&[u8]>) -> u32 {
    v.and_then(crate::config::parse_u32)
        .filter(|n| (1..=100_000).contains(n))
        .unwrap_or(0)
}

/// `NtSetEvent`: previous state.
pub fn set_event(h: u64) -> (Res, i32) {
    res(with(h, ev, MODIFY_STATE, |g, i, w| {
        test_lock_sleep();
        let o = g.o(i);
        let prev = o.a;
        o.a = 1;
        if o.head != 0 {
            wait::signal(g, i, w);
        }
        (STATUS_SUCCESS, prev)
    }))
}

/// `NtResetEvent` / `NtClearEvent`: previous state.
pub fn reset_event(h: u64) -> (Res, i32) {
    res(with(h, ev, MODIFY_STATE, |g, i, _| {
        let o = g.o(i);
        (STATUS_SUCCESS, core::mem::replace(&mut o.a, 0))
    }))
}

/// `NtPulseEvent`: the threads waiting right now get the event, then it is reset.
pub fn pulse_event(h: u64) -> (Res, i32) {
    res(with(h, ev, MODIFY_STATE, |g, i, w| {
        let prev = g.o(i).a;
        g.o(i).a = 1;
        if g.o(i).head != 0 {
            wait::signal(g, i, w);
        }
        g.o(i).a = 0;
        (STATUS_SUCCESS, prev)
    }))
}

/// `NtQueryEvent`: (EventType: 0 notification / 1 synchronization, EventState).
pub fn query_event(h: u64) -> (Res, (u32, i32)) {
    res(with(h, ev, QUERY_STATE, |g, i, _| {
        let o = g.o(i);
        (STATUS_SUCCESS, ((o.kind == K_EVENT_AUTO) as u32, o.a))
    }))
}

/// `NtReleaseSemaphore`: previous count (written only on success).
pub fn release_semaphore(h: u64, count: u32) -> (Res, i32) {
    res(with(h, sem, MODIFY_STATE, |g, i, w| {
        let o = g.o(i);
        let cur = o.a;
        if cur as i64 + count as i64 > o.b as i64 {
            return (STATUS_SEMAPHORE_LIMIT_EXCEEDED, cur);
        }
        o.a = cur + count as i32;
        if o.head != 0 && count != 0 {
            wait::signal(g, i, w);
        }
        (STATUS_SUCCESS, cur)
    }))
}

/// `NtQuerySemaphore`: (CurrentCount, MaximumCount).
pub fn query_semaphore(h: u64) -> (Res, (i32, i32)) {
    res(with(h, sem, QUERY_STATE, |g, i, _| {
        let o = g.o(i);
        (STATUS_SUCCESS, (o.a, o.b))
    }))
}

/// `NtReleaseMutant`: the previous count (`1 - recursion` before the release: 0 when it was
/// held once, -1 twice), as Windows reports it. Only the owner may release.
pub fn release_mutant(h: u64) -> (Res, i32) {
    let tid = wait::current_tid();
    res(with(h, mtx, 0, |g, i, w| {
        let o = g.o(i);
        if o.a == 0 || o.b as u32 != tid {
            return (STATUS_MUTANT_NOT_OWNED, 0);
        }
        let prev = 1 - o.a;
        o.a -= 1;
        if o.a == 0 {
            o.b = 0;
            wait::unlink_owned(g, i);
            if g.o(i).head != 0 {
                wait::signal(g, i, w);
            }
        }
        (STATUS_SUCCESS, prev)
    }))
}

/// `NtQueryMutant`: (CurrentCount = 1 - recursion, OwnedByCaller, AbandonedState).
pub fn query_mutant(h: u64) -> (Res, (i32, bool, bool)) {
    let tid = wait::current_tid();
    res(with(h, mtx, QUERY_STATE, |g, i, _| {
        let o = g.o(i);
        (
            STATUS_SUCCESS,
            (1 - o.a, o.a != 0 && o.b as u32 == tid, o.abandoned),
        )
    }))
}

/// The signal half of `NtSignalAndWaitForSingleObject` (event set, semaphore +1, mutex release),
/// with that call's access rules.
pub fn signal_object(h: u64) -> Res {
    let tid = wait::current_tid();
    let any = |k: u8| ev(k) || sem(k) || mtx(k);
    let r = with(h, any, 0, |g, i, w| {
        let e = g.lookup(h).map(|x| x.2.access).unwrap_or(0);
        let o = g.o(i);
        match o.kind {
            K_EVENT_MANUAL | K_EVENT_AUTO => {
                if e & MODIFY_STATE == 0 {
                    return (STATUS_ACCESS_DENIED, ());
                }
                o.a = 1;
            }
            K_SEMAPHORE => {
                if e & MODIFY_STATE == 0 {
                    return (STATUS_ACCESS_DENIED, ());
                }
                if o.a as i64 + 1 > o.b as i64 {
                    return (STATUS_SEMAPHORE_LIMIT_EXCEEDED, ());
                }
                o.a += 1;
            }
            _ => {
                if e & SYNCHRONIZE == 0 {
                    return (STATUS_ACCESS_DENIED, ());
                }
                if o.a == 0 || o.b as u32 != tid {
                    return (STATUS_MUTANT_NOT_OWNED, ());
                }
                o.a -= 1;
                if o.a != 0 {
                    return (STATUS_SUCCESS, ());
                }
                o.b = 0;
                wait::unlink_owned(g, i);
            }
        }
        if g.o(i).head != 0 {
            wait::signal(g, i, w);
        }
        (STATUS_SUCCESS, ())
    });
    match r {
        Ok((st, ())) => Res::Done(st),
        Err(e) => e,
    }
}

/// `NtSetTimer` without an APC: arms the timer `due` (NT time: < 0 relative, > 0 absolute)
/// with `period_ms`; returns the previous state. The timer becomes non-signaled.
pub fn set_timer(h: u64, due: i64, period_ms: i32) -> (Res, bool) {
    let deadline = os::deadline(Some(due)).unwrap_or(u64::MAX);
    res(with(h, tmr, MODIFY_STATE, |g, i, w| {
        let now = os::now();
        let o = g.o(i);
        wait::refresh_timer(o, now);
        let prev = o.a != 0;
        o.a = 0;
        o.armed = true;
        o.due = if deadline == 0 { now } else { deadline };
        o.period_ms = period_ms.max(0) as u32;
        o.period = if period_ms > 0 {
            os::ticks_from_100ns(period_ms as u64 * 10_000)
        } else {
            0
        };
        wait::refresh_timer(o, now);
        if g.o(i).head != 0 {
            if g.o(i).a != 0 {
                wait::signal(g, i, w);
            } else {
                // waiters sleep until the old due time: let them pick up the new one
                wait::nudge(g, i, w);
            }
        }
        (STATUS_SUCCESS, prev)
    }))
}

/// `NtCancelTimer`: disarms; returns the previous state (the state itself is kept).
pub fn cancel_timer(h: u64) -> (Res, bool) {
    res(with(h, tmr, MODIFY_STATE, |g, i, _| {
        let o = g.o(i);
        wait::refresh_timer(o, os::now());
        o.armed = false;
        (STATUS_SUCCESS, o.a != 0)
    }))
}

/// `NtQueryTimer` (TimerBasicInformation): (remaining 100 ns, state).
pub fn query_timer(h: u64) -> (Res, (i64, bool)) {
    res(with(h, tmr, QUERY_STATE, |g, i, _| {
        let now = os::now();
        let o = g.o(i);
        wait::refresh_timer(o, now);
        let rem = if o.armed && o.due > now {
            os::ticks_to_100ns(o.due - now) as i64
        } else {
            0
        };
        (STATUS_SUCCESS, (rem, o.a != 0))
    }))
}
