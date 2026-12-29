// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Keyed events in the process (docs/designs/k3-sync.md §5, patch 0080).
//!
//! A keyed event is a rendezvous: `NtWaitForKeyedEvent(h, key)` blocks until another thread
//! calls `NtReleaseKeyedEvent(h, key)`, and a release blocks until a thread waits on that key;
//! each release wakes exactly one waiter, oldest first. Keys are addresses (bit 0 must be
//! clear). Handle 0 is the process's own keyed event (Windows' `CritSecOutOfMemoryEvent`;
//! Wine's `keyed_event`), which ntdll's `RtlRunOnce` uses when two threads run the same
//! initialisation.
//!
//! In Wine every wait and every release is a wineserver `select` and every creation a request
//! (one per process start for the default one). Here an unnamed, private keyed event and the
//! default one are K3 objects (`K_KEYED`): the threads that wait or release link onto the
//! object's list with their key and role, and an arriving partner hands the oldest matching one
//! its result under the dispatcher lock. Named keyed events, and any handle the server must
//! see, stay or become server objects (promotion, as every K3 object; waiters here run again
//! on the server object).

use super::status::*;
use super::wait::{self, PENDING, REDISPATCH, Wakes, current};
use super::*;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `KEYEDEVENT_WAIT` / `KEYEDEVENT_WAKE`.
pub const KEYEDEVENT_WAIT: u32 = 1;
pub const KEYEDEVENT_WAKE: u32 = 2;

/// The process's default keyed event (object index + 1): it has no handle and lives for the
/// process.
static DEFAULT: AtomicU32 = AtomicU32::new(0);

pub static STAT_LOCAL: AtomicU64 = AtomicU64::new(0);
pub static STAT_BLOCKED: AtomicU64 = AtomicU64::new(0);
/// Alertable operations served without an alert record (no msync).
pub static STAT_NOT_ALERTABLE: AtomicU64 = AtomicU64::new(0);

/// `NtCreateKeyedEvent` of a local keyed event.
pub fn create(access: u32, attr: u32) -> Result<u64, u32> {
    super::create(K_KEYED, access, attr, 0, 0)
}

fn default_obj(g: &Guard) -> Option<u32> {
    let d = DEFAULT.load(Ordering::Acquire);
    if d != 0 {
        return Some(d - 1);
    }
    let i = g.alloc_obj(K_KEYED)?;
    // one reference for good: the object is never freed
    g.o(i).refs = 1;
    DEFAULT.store(i + 1, Ordering::Release);
    Some(i)
}

/// What a keyed wait or release did.
#[derive(Debug, PartialEq, Eq)]
pub enum KOut {
    Done(u32),
    /// A promoted keyed event: Wine's call on this server handle.
    Fwd(u64),
}

/// `NtWaitForKeyedEvent` (`release` false) or `NtReleaseKeyedEvent` (true) on local handle `h`,
/// or on the process's own keyed event (`h` 0). The caller checked the key's bit 0.
pub fn op(h: u64, key: u64, release: bool, alertable: bool, timeout: Option<i64>) -> KOut {
    let Some(hst) = host::get() else {
        return KOut::Done(VMM_FORWARD);
    };
    let me = current();
    let deadline = os::deadline(timeout);
    // alertable: msync's alert record and per-thread word, as every alertable K3 wait. Without
    // them (no msync) the operation still runs here, not alertable: handing it to Wine would split
    // the keyed event between K3's object and Wine's (handle 0 is Wine's own keyed event there),
    // and a partner on the other side would never be found.
    let (alert, tidword) = if alertable {
        let mut idx = 0;
        match (hst.alert_atomic(&mut idx), hst.tid_atomic()) {
            (Some(a), Some(w)) => {
                super::apc::ready_current(me);
                (Some(a), Some(w))
            }
            _ => {
                STAT_NOT_ALERTABLE.fetch_add(1, Ordering::Relaxed);
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let access = if release {
        KEYEDEVENT_WAKE
    } else {
        KEYEDEVENT_WAIT
    };
    loop {
        if alert.is_some_and(|a| a.load(Ordering::Acquire) != 0 || super::apc::pending_of(me)) {
            // SAFETY: host call.
            return KOut::Done(unsafe { (hst.run_apcs)() });
        }
        let mut wakes = Wakes::new();
        let oi = {
            let g = Guard::new();
            let oi = if h == 0 {
                match default_obj(&g) {
                    Some(i) => i,
                    None => return KOut::Done(STATUS_INSUFFICIENT_RESOURCES),
                }
            } else {
                let Some((_, i, e)) = g.lookup(h) else {
                    return KOut::Done(STATUS_INVALID_HANDLE);
                };
                let o = g.o(i);
                if o.promoting {
                    drop(g);
                    // SAFETY: plain libc call.
                    unsafe { libc::sched_yield() };
                    continue;
                }
                if o.shadow != 0 {
                    return KOut::Fwd(o.shadow);
                }
                if o.kind != K_KEYED {
                    return KOut::Done(STATUS_OBJECT_TYPE_MISMATCH);
                }
                if e.access & access != access {
                    return KOut::Done(STATUS_ACCESS_DENIED);
                }
                i
            };
            STAT_LOCAL.fetch_add(1, Ordering::Relaxed);
            // the oldest partner on this key
            if let Some(p) = wait::find_waiter(&g, oi, |t| t.kkey == key && t.krel != release) {
                wait::grant(&g, p, STATUS_SUCCESS, &mut wakes);
                drop(g);
                wakes.run();
                return KOut::Done(STATUS_SUCCESS);
            }
            if deadline == Some(0) {
                return KOut::Done(STATUS_TIMEOUT);
            }
            g.o(oi).refs += 1;
            let t = g.t(me);
            t.kkey = key;
            t.krel = release;
            wait::link_single(&g, oi, me, tidword);
            oi
        };
        STAT_BLOCKED.fetch_add(1, Ordering::Relaxed);
        let mut r = wait::sleep_single(me, tidword, alert, deadline);
        let freed = {
            let g = Guard::new();
            if r == PENDING {
                // not granted (timeout or APC): a grant may still have come in meanwhile
                r = g.t(me).result;
                if r == PENDING {
                    wait::unlink_all(&g, me);
                    g.t(me).result = 0;
                }
            }
            wait::ran(wait::tb(me));
            g.unref(oi)
        };
        if freed != 0 {
            // SAFETY: our server handle.
            unsafe { (hst.close)(freed) };
        }
        match r {
            PENDING => {
                if deadline.is_some_and(|d| os::now() >= d) {
                    return KOut::Done(STATUS_TIMEOUT);
                }
                // an APC: the loop runs it
            }
            REDISPATCH => {}
            r => return KOut::Done(r),
        }
    }
}

/// Counters: local operations, ones that blocked.
pub fn stats() -> [u64; 2] {
    [
        STAT_LOCAL.load(Ordering::Relaxed),
        STAT_BLOCKED.load(Ordering::Relaxed),
    ]
}
