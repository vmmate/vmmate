//! Test-only guards against hung GPU tests. A GPU test that never ends
//! holds the host GPU lock and its spinning threads keep the process alive; killing a
//! process whose GPU work cannot complete wedged the host's IOKit teardown. So a
//! hang must end *inside* the test, in seconds, with nothing left waiting on the GPU:
//! the executor's waits are bounded (fences.rs, `Completion::wait_for`), threads a test
//! starts stop through [`StopOnDrop`] even when the test panics, and [`Watchdog`] ends a
//! test that still has not finished.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Sets the flag when dropped (normal end or panic): test threads that loop on it stop.
pub(crate) struct StopOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Ends the process if the test it guards runs longer than its limit
/// (`VMMATE_TEST_WATCHDOG_S`, default `secs`): prints which test hung and exits with
/// status 124 (the tests' GPU waits are all bounded, so exiting leaves nothing queued).
/// Dropped at the end of the test: the watchdog thread exits within 50 ms.
pub(crate) struct Watchdog(Arc<AtomicBool>);

pub(crate) fn watchdog(what: &str, secs: u64) -> Watchdog {
    let secs = std::env::var("VMMATE_TEST_WATCHDOG_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(secs);
    let done = Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let what = what.to_string();
    let end = Instant::now() + Duration::from_secs(secs);
    std::thread::spawn(move || {
        while !d.load(Ordering::Relaxed) {
            if Instant::now() >= end {
                eprintln!("watchdog: {what} still running after {secs} s: hung; exiting");
                std::process::exit(124);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    Watchdog(done)
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
