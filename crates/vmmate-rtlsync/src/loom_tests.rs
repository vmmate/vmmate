// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! loom models of the hub's wake protocol (docs/designs/rtl-sync.md §5 step 2): a wake is never lost, a
//! timed waiter that was woken reports success, and it never waits for the waker's alert (a stale alert may
//! stay pending after a success, never after a timeout). A timed sleep is modelled
//! as "times out now unless already alerted", so loom places the timeout at every point of the waker.
//! Loom approximates SeqCst fences, so the Dekker pair's weak-memory side is the litmus stress's job
//! (tests/litmus.rs), not this one.
//!
//! RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR=target/loom cargo test -p vmmate-rtlsync --release --lib loom_tests

use loom::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

use crate::hub::Hub;
use crate::os::{Log, Os};
use crate::{STATUS_ALERTED, STATUS_SUCCESS, STATUS_TIMEOUT};

/// A thread's alert: an auto-reset flag under a mutex, with a condvar (loom's park/unpark tokens do not
/// survive being stored, so the harness does not use them).
#[derive(Default)]
struct Alert {
    flag: Mutex<bool>,
    cv: Condvar,
}

#[derive(Default)]
struct Reg {
    threads: Mutex<Vec<(u32, Arc<Alert>)>>,
}

struct LOs {
    tid: u32,
    me: Arc<Alert>,
    reg: Arc<Reg>,
    /// alerts sent through it are dropped: a waker suspended or terminated after its unlock
    mute: bool,
}

impl LOs {
    fn new(reg: &Arc<Reg>, tid: u32) -> LOs {
        let me = Arc::new(Alert::default());
        reg.threads.lock().unwrap().push((tid, me.clone()));
        LOs {
            tid,
            me,
            reg: reg.clone(),
            mute: false,
        }
    }

    fn muted(reg: &Arc<Reg>, tid: u32) -> LOs {
        LOs {
            mute: true,
            ..LOs::new(reg, tid)
        }
    }

    fn pending(&self) -> bool {
        *self.me.flag.lock().unwrap()
    }
}

impl Os for LOs {
    fn thread_id(&self) -> u32 {
        self.tid
    }
    unsafe fn wait_alert(&self, timeout: *const i64) -> u32 {
        let mut f = self.me.flag.lock().unwrap();
        if !timeout.is_null() {
            let was = *f;
            *f = false;
            return if was { STATUS_ALERTED } else { STATUS_TIMEOUT };
        }
        while !*f {
            f = self.me.cv.wait(f).unwrap();
        }
        *f = false;
        STATUS_ALERTED
    }
    fn alert(&self, tid: u32) {
        if self.mute {
            return;
        }
        let target = self
            .reg
            .threads
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.0 == tid)
            .map(|t| t.1.clone());
        if let Some(a) = target {
            *a.flag.lock().unwrap() = true;
            a.cv.notify_one();
        }
    }
    fn yield_now(&self) {
        thread::yield_now();
    }
    fn sem_wait(&self, _: usize, _: u32) -> u32 {
        unreachable!()
    }
    fn sem_release(&self, _: usize) -> u32 {
        unreachable!()
    }
    fn shutdown_in_progress(&self) -> bool {
        false
    }
    fn raise_status(&self, s: u32) -> ! {
        panic!("raise {s:#x}")
    }
    fn log(&self, _: Log, _: usize, _: u32, _: u32) {}
}

const ADDR: usize = 0x1000;

/// The three-thread models with a preemption bound of 3 (the bucket lock's spin makes the unbounded
/// search exceed loom's branch limit; bounded preemption is how loom's own docs size such models).
fn model3<F: Fn() + Sync + Send + 'static>(f: F) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.max_branches = 50_000;
    b.check(f);
}

/// The harness alone: an alert reaches a thread blocked in wait_alert.
#[test]
fn harness_alert_reaches_waiter() {
    loom::model(|| {
        let reg = Arc::new(Reg::default());
        let ready = Arc::new(AtomicBool::new(false));
        let w = {
            let (reg, ready) = (reg.clone(), ready.clone());
            thread::spawn(move || {
                let os = LOs::new(&reg, 1);
                ready.store(true, Ordering::Release);
                // SAFETY: null timeout.
                unsafe { os.wait_alert(core::ptr::null()) }
            })
        };
        let os = LOs::new(&reg, 2);
        while !ready.load(Ordering::Acquire) {
            thread::yield_now();
        }
        os.alert(1);
        assert_eq!(w.join().unwrap(), STATUS_ALERTED);
    });
}

/// One waiter (forever or timed) against one store + wake_one.
fn waiter_vs_waker(timed: bool) {
    loom::model(move || {
        let reg = Arc::new(Reg::default());
        let hub = Arc::new(Hub::<1>::new());
        let v = Arc::new(AtomicU32::new(0));
        let w = {
            let (reg, hub, v) = (reg.clone(), hub.clone(), v.clone());
            thread::spawn(move || {
                let os = LOs::new(&reg, 1);
                let t = -10_000i64;
                let tp = if timed {
                    &t as *const i64
                } else {
                    core::ptr::null()
                };
                // SAFETY: `tp` lives for the call.
                let st = unsafe { hub.park(&os, ADDR, || v.load(Ordering::Relaxed) == 0, tp) };
                st
            })
        };
        let os = LOs::new(&reg, 2);
        v.store(1, Ordering::Relaxed);
        hub.unpark_one(&os, ADDR);
        let st = w.join().unwrap();
        if timed {
            assert!(st == STATUS_SUCCESS || st == STATUS_TIMEOUT);
        } else {
            assert_eq!(st, STATUS_SUCCESS);
        }
        // no queued node left over after the waiter returned
        assert!(!hub.bucket(ADDR).has_waiters());
    });
}

#[test]
fn wake_not_lost_forever() {
    waiter_vs_waker(false);
}

#[test]
fn wake_not_lost_timed() {
    waiter_vs_waker(true);
}

/// A timed waiter against a wake_one: it returns success when it was unlinked by the wake and a timeout
/// only when it unlinked itself. The waker's alert may still be pending after a success (a stale alert, as
/// Wine), never after a timeout.
#[test]
fn woken_timed_waiter_may_leave_a_stale_alert() {
    timed_waiter_vs_wake_one(false);
}

/// The same with a waker that is suspended or terminated right after its unlock (its alert never comes):
/// the timed waiter still returns.
#[test]
fn woken_timed_waiter_does_not_wait_for_the_alert() {
    timed_waiter_vs_wake_one(true);
}

fn timed_waiter_vs_wake_one(mute: bool) {
    loom::model(move || {
        let reg = Arc::new(Reg::default());
        let hub = Arc::new(Hub::<1>::new());
        let v = Arc::new(AtomicU32::new(0));
        let w = {
            let (reg, hub, v) = (reg.clone(), hub.clone(), v.clone());
            thread::spawn(move || {
                let os = LOs::new(&reg, 1);
                let t = -10_000i64;
                // SAFETY: `t` lives for the call.
                let st = unsafe { hub.park(&os, ADDR, || v.load(Ordering::Relaxed) == 0, &t) };
                (st, os.pending())
            })
        };
        let os = if mute {
            LOs::muted(&reg, 2)
        } else {
            LOs::new(&reg, 2)
        };
        hub.unpark_one(&os, ADDR);
        let (st, pending) = w.join().unwrap();
        assert!(st == STATUS_SUCCESS || st == STATUS_TIMEOUT, "{st:#x}");
        assert!(
            !(pending && st == STATUS_TIMEOUT),
            "an alert after a timeout"
        );
        assert!(!hub.bucket(ADDR).has_waiters());
    });
}

/// Two waiters, two wake_one calls: both wake (a wake-one is consumed by exactly one waiter).
#[test]
fn two_waiters_two_wakes() {
    model3(|| {
        let reg = Arc::new(Reg::default());
        let hub = Arc::new(Hub::<1>::new());
        let v = Arc::new(AtomicU32::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        let hs: Vec<_> = (1..=2)
            .map(|tid| {
                let (reg, hub, v, done) = (reg.clone(), hub.clone(), v.clone(), done.clone());
                thread::spawn(move || {
                    let os = LOs::new(&reg, tid);
                    // SAFETY: a null timeout.
                    unsafe {
                        hub.park(
                            &os,
                            ADDR,
                            || v.load(Ordering::Relaxed) == 0,
                            core::ptr::null(),
                        )
                    };
                    done.fetch_add(1, Ordering::Relaxed);
                })
            })
            .collect();
        let os = LOs::new(&reg, 3);
        v.store(1, Ordering::Relaxed);
        hub.unpark_one(&os, ADDR);
        hub.unpark_one(&os, ADDR);
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(done.load(Ordering::Relaxed), 2);
    });
}

/// wake_all against two waiters on the same address.
#[test]
fn wake_all_two_waiters() {
    model3(|| {
        let reg = Arc::new(Reg::default());
        let hub = Arc::new(Hub::<1>::new());
        let v = Arc::new(AtomicU32::new(0));
        let hs: Vec<_> = (1..=2)
            .map(|tid| {
                let (reg, hub, v) = (reg.clone(), hub.clone(), v.clone());
                thread::spawn(move || {
                    let os = LOs::new(&reg, tid);
                    // SAFETY: a null timeout.
                    unsafe {
                        hub.park(
                            &os,
                            ADDR,
                            || v.load(Ordering::Relaxed) == 0,
                            core::ptr::null(),
                        )
                    }
                })
            })
            .collect();
        let os = LOs::new(&reg, 3);
        v.store(1, Ordering::Relaxed);
        hub.unpark_all(&os, ADDR);
        for h in hs {
            assert_eq!(h.join().unwrap(), STATUS_SUCCESS);
        }
    });
}
