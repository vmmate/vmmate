// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! A host `Os` on std threads: the per-thread alert is a flag plus `park`/`unpark` (an auto-reset token,
//! as `NtWaitForAlertByThreadId`'s), and timeouts follow `LARGE_INTEGER` (negative: relative in 100 ns,
//! otherwise absolute FILETIME).
#![allow(dead_code, reason = "each test binary uses part of it")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vmmate_rtlsync::os::{Log, Os};
use vmmate_rtlsync::{STATUS_ALERTED, STATUS_TIMEOUT};

static NEXT_TID: AtomicU32 = AtomicU32::new(4);
pub static WAITS: AtomicU32 = AtomicU32::new(0);
pub static ALERTS: AtomicU32 = AtomicU32::new(0);

struct Slot {
    thread: Thread,
    flag: Arc<AtomicBool>,
}

fn registry() -> &'static Mutex<HashMap<u32, Slot>> {
    static R: OnceLock<Mutex<HashMap<u32, Slot>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

thread_local! {
    static ME: (u32, Arc<AtomicBool>) = {
        let tid = NEXT_TID.fetch_add(4, Ordering::Relaxed);
        let flag = Arc::new(AtomicBool::new(false));
        registry().lock().unwrap().insert(tid, Slot { thread: std::thread::current(), flag: flag.clone() });
        (tid, flag)
    };
}

/// 100 ns units since 1601 (Windows system time).
pub fn filetime_now() -> i64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000
}

fn deadline(timeout: *const i64) -> Option<Instant> {
    if timeout.is_null() {
        return None;
    }
    // SAFETY: the core passes a readable timeout.
    let t = unsafe { *timeout };
    let rel = if t < 0 {
        -t
    } else {
        (t - filetime_now()).max(0)
    };
    Some(Instant::now() + Duration::from_nanos(rel as u64 * 100))
}

#[derive(Clone, Copy, Default)]
pub struct HostOs;

impl Os for HostOs {
    fn thread_id(&self) -> u32 {
        ME.with(|m| m.0)
    }
    unsafe fn wait_alert(&self, timeout: *const i64) -> u32 {
        WAITS.fetch_add(1, Ordering::Relaxed);
        let end = deadline(timeout);
        let flag = ME.with(|m| m.1.clone());
        loop {
            if flag.swap(false, Ordering::AcqRel) {
                return STATUS_ALERTED;
            }
            match end {
                None => std::thread::park(),
                Some(e) => {
                    let now = Instant::now();
                    if now >= e {
                        return STATUS_TIMEOUT;
                    }
                    std::thread::park_timeout(e - now);
                }
            }
        }
    }
    fn alert(&self, tid: u32) {
        ALERTS.fetch_add(1, Ordering::Relaxed);
        let r = registry().lock().unwrap();
        if let Some(s) = r.get(&tid) {
            s.flag.store(true, Ordering::Release);
            s.thread.unpark();
        }
    }
    fn yield_now(&self) {
        std::thread::yield_now();
    }
    fn sem_wait(&self, _sem: usize, _timeout_s: u32) -> u32 {
        unreachable!("no semaphore handles in host tests")
    }
    fn sem_release(&self, _sem: usize) -> u32 {
        unreachable!("no semaphore handles in host tests")
    }
    fn shutdown_in_progress(&self) -> bool {
        false
    }
    fn raise_status(&self, status: u32) -> ! {
        panic!("RtlRaiseStatus({status:#x})")
    }
    fn log(&self, what: Log, obj: usize, a: u32, b: u32) {
        LOGS.lock().unwrap().push((what, obj, a, b));
    }
}

pub static LOGS: Mutex<Vec<(Log, usize, u32, u32)>> = Mutex::new(Vec::new());

/// The calling thread's id under [`HostOs`].
pub fn tid() -> u32 {
    HostOs.thread_id()
}

/// A raw `NtAlertThreadByThreadId` from the test.
pub fn alert(tid: u32) {
    HostOs.alert(tid)
}

/// Relative timeout in ms, as a `LARGE_INTEGER`.
pub fn ms(n: i64) -> i64 {
    -n * 10_000
}
