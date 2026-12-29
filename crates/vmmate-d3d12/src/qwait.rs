//! Queue-thread waits bounded by device removal.

use std::sync::{Condvar, MutexGuard};
use std::time::Duration;

/// How often a wait for the queue thread looks whether the device was removed.
pub const RECHECK: Duration = Duration::from_millis(100);

/// Blocks on `cv` until `ready`; false once `gone` says the device was removed first, or the
/// lock is poisoned. `gone` runs under the lock and must only read.
pub fn wait_ready<T>(
    cv: &Condvar,
    mut s: MutexGuard<'_, T>,
    ready: impl Fn(&T) -> bool,
    gone: impl Fn() -> bool,
) -> bool {
    loop {
        if ready(&s) {
            return true;
        }
        if gone() {
            return false;
        }
        s = match cv.wait_timeout(s, RECHECK) {
            Ok((g, _)) => g,
            Err(_) => return false,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    #[test]
    fn ready_at_once() {
        let m = Mutex::new(true);
        let cv = Condvar::new();
        assert!(wait_ready(&cv, m.lock().unwrap(), |&r| r, || false));
    }

    #[test]
    fn ready_after_notify() {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let p = pair.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            *p.0.lock().unwrap() = true;
            p.1.notify_all();
        });
        let s = pair.0.lock().unwrap();
        assert!(wait_ready(&pair.1, s, |&r| r, || false));
        t.join().unwrap();
    }

    #[test]
    fn gone_set_later_ends_wait() {
        let m = Mutex::new(false);
        let cv = Condvar::new();
        let gone = Arc::new(AtomicBool::new(false));
        let g = gone.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            g.store(true, Ordering::Release);
        });
        let start = Instant::now();
        let ok = wait_ready(
            &cv,
            m.lock().unwrap(),
            |&r| r,
            || gone.load(Ordering::Acquire),
        );
        let elapsed = start.elapsed();
        t.join().unwrap();
        assert!(!ok);
        assert!(
            elapsed < Duration::from_secs(3),
            "wait did not stop promptly after gone was set: {elapsed:?}"
        );
    }

    #[test]
    fn ready_wins_over_gone() {
        let m = Mutex::new(true);
        let cv = Condvar::new();
        assert!(wait_ready(&cv, m.lock().unwrap(), |&r| r, || true));
    }
}
