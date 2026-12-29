//! F3 (`VMMATE_D3D_UNLOCKED_WAIT=1`, default off; docs/designs/d3d-unlocked-wait.md): fence waits
//! leave the device locks. A wait is split into a ticket taken under the lock (its fence
//! submitted, or the readback's own memory and fence) and the blocking wait on that ticket
//! after the lock was released, so CreateBuffer, CreateTexture2D, GetData and Map on other
//! threads no longer queue behind the render thread's readbacks, frame-latency waits and
//! dynamic Map waits (stall audit L1-L3).
//!
//! This module holds the switch and the lock-contention counters (try_lock first; only a
//! contended acquisition reads the clock), host-portable so the tests run anywhere.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, OnceLock, TryLockError};

/// `VMMATE_D3D_UNLOCKED_WAIT` (read once): on unless `0` (all-on build).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3D_UNLOCKED_WAIT").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// The device-wide locks whose contention is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// The recorder (D3D11 device and immediate context, D3D9 device).
    Recorder = 0,
    /// D3D12's replay lock (queue work order).
    Replay = 1,
}

static WAITS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static WAIT_NS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// `m.lock()` that counts a contended acquisition (one more wait and its time in `which`).
pub fn lock<T>(m: &Mutex<T>, which: Which) -> LockResult<MutexGuard<'_, T>> {
    lock_as(m, which, None)
}

/// [`lock`] whose contended wait also counts in the boundary table's lock columns (SC1,
/// `bstats::Lock`).
pub fn lock_counted<T>(
    m: &Mutex<T>,
    which: Which,
    counted: crate::bstats::Lock,
) -> LockResult<MutexGuard<'_, T>> {
    lock_as(m, which, Some(counted))
}

fn lock_as<T>(
    m: &Mutex<T>,
    which: Which,
    counted: Option<crate::bstats::Lock>,
) -> LockResult<MutexGuard<'_, T>> {
    let g = match m.try_lock() {
        Ok(g) => Ok(g),
        Err(TryLockError::Poisoned(p)) => Err(p),
        Err(TryLockError::WouldBlock) => {
            let holder = crate::stall::holder();
            let stall = crate::stall::begin(crate::stall::Kind::Lock, false);
            let t = std::time::Instant::now();
            let g = m.lock();
            let ns = t.elapsed().as_nanos() as u64;
            let n = WAITS[which as usize].fetch_add(1, Ordering::Relaxed) + 1;
            WAIT_NS[which as usize].fetch_add(ns, Ordering::Relaxed);
            if let Some(c) = counted {
                crate::bstats::lock_waited(c, ns);
            }
            if which == Which::Recorder {
                stall.end_lock(holder, n);
            }
            g
        }
    };
    if which == Which::Recorder && g.is_ok() {
        crate::stall::held();
    }
    g
}

/// Contended acquisitions of `which` so far and their total wait (ns), process-wide.
pub fn waits(which: Which) -> (u64, u64) {
    (
        WAITS[which as usize].load(Ordering::Relaxed),
        WAIT_NS[which as usize].load(Ordering::Relaxed),
    )
}

/// The counters as one log line (the boundary table has no free column yet).
pub fn line() -> String {
    let (rw, rns) = waits(Which::Recorder);
    let (pw, pns) = waits(Which::Replay);
    format!(
        "lock waits: unlocked_wait={} lock_waits={rw} lock_wait_us={} replay_lock_waits={pw} replay_lock_wait_us={}",
        u8::from(on()),
        rns / 1000,
        pns / 1000
    )
}

/// True at most once per `period` (first call included): when to log `[line]`.
pub fn due(period: std::time::Duration) -> bool {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    if last.is_some_and(|l| now.duration_since(l) < period) {
        return false;
    }
    *last = Some(now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn switch_values() {
        assert!(!switch_on(Some("0")), "the kill switch");
        for v in [None, Some(""), Some("1"), Some("2"), Some("on"), Some(" 1")] {
            assert!(switch_on(v), "{v:?}: on by default since the all-on build");
        }
    }

    #[test]
    fn only_contended_locks_are_counted() {
        let m = Arc::new(Mutex::new(0u32));
        let before = waits(Which::Replay).0;
        drop(lock(&m, Which::Replay).unwrap());
        assert_eq!(waits(Which::Replay).0, before, "uncontended: not counted");
        // the other thread must reach the lock while it is held: retried until it did
        let (n, ns) = (0..50)
            .find_map(|_| {
                let (b, bns) = waits(Which::Replay);
                let g = lock(&m, Which::Replay).unwrap();
                let m2 = m.clone();
                let h = std::thread::spawn(move || *lock(&m2, Which::Replay).unwrap() += 1);
                std::thread::sleep(std::time::Duration::from_millis(20));
                drop(g);
                h.join().unwrap();
                let (n, ns) = waits(Which::Replay);
                (n > b).then_some((n, ns - bns))
            })
            .expect("contended within 50 tries");
        assert!(n > before, "contended: counted");
        assert!(ns > 0, "its wait timed");
        assert!(line().contains("replay_lock_waits="));
    }

    #[test]
    fn poisoned_lock_is_reported() {
        let m = Arc::new(Mutex::new(()));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(lock(&m, Which::Recorder).is_err());
    }
}
