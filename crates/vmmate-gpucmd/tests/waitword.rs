//! G21 (`VMMATE_D3D_WAIT_WORD`): the wait-on-word protocol of [`vmmate_gpucmd::waitword`] and
//! the ring's side of it (the consumer wakes the read cursor's sleepers only while one is
//! registered). Host tests, no GPU: an emulated futex everywhere, the real `os_sync` calls on
//! macOS, and lost-wakeup stress runs on both.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::Cmd;
use vmmate_gpucmd::ring::{RingError, wake_flags};
use vmmate_gpucmd::waitword::{wait_once, wake_waiters};
use vmmate_gpucmd::{Consumer, OwnedRing, Producer, PushError, WaitWords};

/// A futex made of a mutex and a condition variable: the sleep compares the word under the lock,
/// the wake takes the lock, so (as in the kernel) a store and wake that land between a waiter's
/// load and its sleep end that sleep.
#[derive(Default)]
struct Futex {
    m: Mutex<()>,
    cv: Condvar,
    wakes: AtomicU64,
}

impl Futex {
    fn sleep(&self, word: &AtomicU64, seen: u64, timeout: Duration) {
        let g = self.m.lock().unwrap();
        if word.load(Ordering::SeqCst) != seen {
            return;
        }
        let _ = self.cv.wait_timeout(g, timeout).unwrap();
    }

    fn wake_all(&self) {
        self.wakes.fetch_add(1, Ordering::Relaxed);
        let _g = self.m.lock().unwrap();
        self.cv.notify_all();
    }
}

/// Longer than any honest wake takes, short enough that a lost wake fails the test, not hangs it.
const LOST: Duration = Duration::from_secs(5);

/// One writer advances `word` step by step and wakes through the waiter count; a reader waits
/// for each step in turn. A lost wake would leave the reader asleep until [`LOST`]: no sleep may
/// get near it. Returns the wakes the writer made.
fn stress(
    steps: u64,
    sleep: impl Fn(&AtomicU64, u64, Duration) + Send + Sync + 'static,
    wake: impl Fn(&AtomicU64) + Send + Sync + 'static,
) -> u64 {
    let word = Arc::new(AtomicU64::new(0));
    let waiters = Arc::new(AtomicU32::new(0));
    let wakes = Arc::new(AtomicU64::new(0));
    let (ready_tx, ready_rx) = mpsc::channel();
    let (woke_tx, woke_rx) = mpsc::channel();
    let (w, n, k) = (word.clone(), waiters.clone(), wakes.clone());
    let writer = std::thread::spawn(move || {
        ready_rx.recv_timeout(LOST).expect("reader ready");
        for v in 1..=steps {
            w.store(v, Ordering::Release);
            wake_waiters(&n, || {
                k.fetch_add(1, Ordering::Relaxed);
                wake(&w)
            });
            if v == 1 {
                woke_tx.send(()).unwrap();
            }
            if v.is_multiple_of(97) {
                std::thread::yield_now();
            }
        }
    });
    let mut first = Some((ready_tx, woke_rx));
    let mut longest = Duration::ZERO;
    for target in 1..=steps {
        loop {
            let t = Instant::now();
            let v = wait_once(&word, &waiters, target, |seen| {
                let ack = first.take().map(|(tx, rx)| {
                    tx.send(()).unwrap();
                    rx
                });
                sleep(&word, seen, LOST);
                if let Some(rx) = ack {
                    rx.recv_timeout(LOST).expect("writer woke");
                }
            });
            longest = longest.max(t.elapsed());
            if v >= target {
                break;
            }
        }
    }
    drop(first);
    writer.join().unwrap();
    assert!(
        longest < LOST / 2,
        "a lost wake: one sleep took {longest:?}"
    );
    assert_eq!(
        waiters.load(Ordering::Relaxed),
        0,
        "every waiter deregistered"
    );
    wakes.load(Ordering::Relaxed)
}

#[test]
fn no_lost_wake_emulated_futex() {
    let f = Arc::new(Futex::default());
    let g = f.clone();
    let wakes = stress(
        200_000,
        move |w, seen, t| f.sleep(w, seen, t),
        move |_| g.wake_all(),
    );
    assert!(wakes > 0, "the reader slept at least once");
}

#[cfg(target_os = "macos")]
#[test]
fn no_lost_wake_os_sync() {
    use vmmate_gpucmd::waitword::os;
    for shared in [false, true] {
        let wakes = stress(
            100_000,
            move |w, seen, t| os::sleep(w, seen, t, shared),
            move |w| os::wake_all(w, shared),
        );
        assert!(wakes > 0, "shared {shared}: the reader slept at least once");
    }
}

/// Nobody registered: the waker makes no call (no system call per advance); registered: it does.
#[test]
fn wakes_only_while_registered() {
    let n = AtomicU32::new(0);
    let mut calls = 0;
    assert!(!wake_waiters(&n, || calls += 1));
    n.fetch_add(1, Ordering::Relaxed);
    assert!(wake_waiters(&n, || calls += 1));
    assert_eq!(calls, 1);
    let garbage = AtomicU32::new(65);
    assert!(
        wake_waiters(&garbage, || calls += 1),
        "a count above any honest one still wakes"
    );
    garbage.store(u32::MAX, Ordering::Relaxed);
    assert!(
        wake_waiters(&garbage, || calls += 1),
        "so does one wrapped below zero"
    );
    assert_eq!(calls, 3, "fails open: only 0 skips the wake");
    let word = AtomicU64::new(9);
    let mut slept = false;
    assert_eq!(wait_once(&word, &n, 9, |_| slept = true), 9);
    assert!(!slept, "already there: no sleep, no registration");
    assert_eq!(n.load(Ordering::Relaxed), 1);
}

const CAP: usize = 4096;

fn fence(p: &mut Producer, v: u64) -> Result<(), PushError> {
    p.try_push(&Cmd::Fence { value: v })
}

/// The consumer advertises its wake ([`wake_flags::READ`]) only with a hook, withdraws it with
/// `None`, and a new consumer starts without it (the kill switch, or an executor before G21).
#[test]
fn read_wake_is_advertised_and_withdrawn() {
    let mut r = OwnedRing::new(CAP).unwrap();
    // SAFETY: the ring outlives both ends; one producer, one consumer at a time.
    let p = unsafe { Producer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let mut c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let cell = unsafe { p.space_cell() };
    assert!(!p.read_wake() && !cell.read_wake(), "off by default");
    c.set_read_wake(Some(Arc::new(|| {})));
    assert!(p.read_wake() && cell.read_wake());
    c.set_read_wake(None);
    assert!(!p.read_wake());
    c.set_read_wake(Some(Arc::new(|| {})));
    drop(c);
    // SAFETY: as above (the first consumer is gone).
    let _c2 = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    assert!(!p.read_wake(), "a new consumer starts without the flag");
    let _ = wake_flags::READ;
}

/// The consumer's publish wakes only while a sleeper is registered in the header; an error and a
/// hung-GPU change wake too (a sleeping producer must see them).
#[test]
fn consumer_wakes_only_registered_sleepers() {
    let mut r = OwnedRing::new(CAP).unwrap();
    // SAFETY: the ring outlives both ends; one producer, one consumer.
    let mut p = unsafe { Producer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let mut c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let words = unsafe { WaitWords::new(r.as_mut_ptr()) };
    let calls = Arc::new(AtomicU64::new(0));
    let k = calls.clone();
    c.set_read_wake(Some(Arc::new(move || {
        k.fetch_add(1, Ordering::Relaxed);
    })));
    let take = |p: &mut Producer, c: &mut Consumer, v: u64| {
        fence(p, v).unwrap();
        p.commit();
        while c.next_any().is_some() {}
        c.release();
    };
    take(&mut p, &mut c, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 0, "nobody asleep: no wake");
    assert_eq!(words.read().load(Ordering::Acquire), p.consumer_read());
    words.read_waiters().fetch_add(1, Ordering::Relaxed);
    take(&mut p, &mut c, 2);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "a sleeper: one wake per publish"
    );
    c.set_gpu_hung(true);
    assert_eq!(calls.load(Ordering::Relaxed), 2, "a hang wakes");
    c.set_gpu_hung(true);
    assert_eq!(calls.load(Ordering::Relaxed), 2, "no change, no wake");
    c.fail(RingError::BadCursor);
    assert_eq!(calls.load(Ordering::Relaxed), 3, "an error wakes");
    words.read_waiters().fetch_sub(1, Ordering::Relaxed);
}

/// A producer that fills a small ring and sleeps on the read cursor whenever it is full, against
/// a consumer thread that publishes every 64 bytes: every record arrives in order and no sleep
/// gets near the lost-wake bound. `sleep`/`wake` are the emulated futex or `os_sync`.
fn ring_stress(
    sleep: impl Fn(&AtomicU64, u64, Duration) + Send + Sync + 'static,
    wake: impl Fn(&AtomicU64) + Send + Sync + 'static,
) {
    const N: u64 = 60_000;
    let mut r = OwnedRing::new(CAP).unwrap();
    let base = r.as_mut_ptr() as usize;
    // SAFETY: the ring outlives the consumer thread (joined below); one producer, one consumer.
    let mut p = unsafe { Producer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let mut c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    c.set_release_every(64);
    // SAFETY: as above.
    let words = Arc::new(unsafe { WaitWords::new(base as *mut u8) });
    let w2 = words.clone();
    c.set_read_wake(Some(Arc::new(move || wake(w2.read()))));
    let done = Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let consumer = std::thread::spawn(move || {
        ready_rx.recv_timeout(LOST).expect("producer ready");
        let mut want = 1;
        loop {
            let finished = d.load(Ordering::Acquire);
            while let Some(rec) = c.next_cmd() {
                match rec.expect("valid record") {
                    Cmd::Fence { value } => {
                        assert_eq!(value, want, "in order");
                        want += 1;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            c.release();
            if finished && !c.has_pending() {
                return want - 1;
            }
            std::thread::yield_now();
        }
    });
    let mut longest = Duration::ZERO;
    let mut sleeps = 0u64;
    for v in 1..=N {
        loop {
            let seen = p.consumer_read();
            match fence(&mut p, v) {
                Ok(()) => break,
                Err(PushError::Full) => {}
                Err(e) => panic!("{e:?}"),
            }
            p.commit();
            let t = Instant::now();
            wait_once(words.read(), words.read_waiters(), seen + 1, |s| {
                sleeps += 1;
                if sleeps == 1 {
                    ready_tx.send(()).unwrap();
                }
                sleep(words.read(), s, LOST)
            });
            longest = longest.max(t.elapsed());
        }
        if v.is_multiple_of(16) {
            p.commit();
        }
    }
    p.commit();
    done.store(true, Ordering::Release);
    drop(ready_tx);
    assert_eq!(consumer.join().unwrap(), N, "every record arrived");
    assert!(
        longest < LOST / 2,
        "a lost wake: one sleep took {longest:?}"
    );
    assert!(sleeps > 0, "the producer slept on the read cursor");
    assert_eq!(words.read_waiters().load(Ordering::Relaxed), 0);
}

#[test]
fn ring_full_sleeps_without_lost_wakes_emulated() {
    let f = Arc::new(Futex::default());
    let g = f.clone();
    ring_stress(move |w, s, t| f.sleep(w, s, t), move |_| g.wake_all());
}

#[cfg(target_os = "macos")]
#[test]
fn ring_full_sleeps_without_lost_wakes_os_sync() {
    use vmmate_gpucmd::waitword::os;
    ring_stress(
        |w, s, t| os::sleep(w, s, t, false),
        |w| os::wake_all(w, false),
    );
}
