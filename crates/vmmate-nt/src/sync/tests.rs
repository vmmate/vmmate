// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Host tests of K3's objects and waits (the test host stands in for Wine: `host::test_host`).

use super::wait::{self, Out};
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn setup() {
    host::test_host::install();
}

/// K3's handles live in K2's `obj::local` table, whose own tests reset it: one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::obj::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn ev(manual: bool, state: bool) -> u64 {
    setup();
    create(
        if manual { K_EVENT_MANUAL } else { K_EVENT_AUTO },
        EVENT_ALL_ACCESS,
        0,
        state as i32,
        0,
    )
    .unwrap()
}

fn sem(initial: i32, max: i32) -> u64 {
    setup();
    create(K_SEMAPHORE, SEMAPHORE_ALL_ACCESS, 0, initial, max).unwrap()
}

fn mutex(owned: bool) -> u64 {
    setup();
    create(K_MUTEX, MUTANT_ALL_ACCESS, 0, owned as i32, 0).unwrap()
}

fn timer(manual: bool) -> u64 {
    setup();
    create(
        if manual { K_TIMER_MANUAL } else { K_TIMER_AUTO },
        TIMER_ALL_ACCESS,
        0,
        0,
        0,
    )
    .unwrap()
}

fn w(hs: &[u64], all: bool, ms: Option<i64>) -> u32 {
    match wait::wait(hs, all, false, ms.map(|m| -m * 10_000)) {
        Out::Done(st) => st,
        Out::Fwd(_) => 0xdead,
    }
}

fn walert(hs: &[u64], ms: Option<i64>) -> u32 {
    match wait::wait(hs, false, true, ms.map(|m| -m * 10_000)) {
        Out::Done(st) => st,
        Out::Fwd(_) => 0xdead,
    }
}

#[test]
fn handles_are_in_range_and_close_once() {
    let _serial = serial();
    let h = ev(true, false);
    assert!(is_local(h) && h.is_multiple_of(4) && h > HBASE && h < HBASE + 0x0400_0000);
    assert!(!is_local(4) && !is_local(0x1000_0004) && !is_local(u64::MAX - 1));
    assert_eq!(close(h), STATUS_SUCCESS);
    assert_eq!(close(h), STATUS_INVALID_HANDLE);
    assert_eq!(ops::set_event(h).0, Res::Done(STATUS_INVALID_HANDLE));
    // tag bits are ignored
    let h = ev(true, true);
    assert_eq!(w(&[h | 3], false, Some(0)), 0);
    assert_eq!(close(h), STATUS_SUCCESS);
}

#[test]
fn events() {
    let _serial = serial();
    let m = ev(true, false);
    let a = ev(false, true);
    assert_eq!(w(&[m], false, Some(0)), STATUS_TIMEOUT);
    assert_eq!(ops::set_event(m), (Res::Done(0), 0));
    assert_eq!(ops::set_event(m), (Res::Done(0), 1));
    assert_eq!(w(&[m], false, Some(0)), 0);
    assert_eq!(w(&[m], false, Some(0)), 0, "manual stays signaled");
    assert_eq!(ops::query_event(m), (Res::Done(0), (0, 1)));
    assert_eq!(ops::reset_event(m), (Res::Done(0), 1));
    assert_eq!(w(&[a], false, Some(0)), 0);
    assert_eq!(w(&[a], false, Some(0)), STATUS_TIMEOUT, "auto reset");
    assert_eq!(ops::query_event(a), (Res::Done(0), (1, 0)));
    assert_eq!(ops::pulse_event(a), (Res::Done(0), 0));
    assert_eq!(
        w(&[a], false, Some(0)),
        STATUS_TIMEOUT,
        "pulse with no waiter"
    );
    // type and access checks
    let s = sem(0, 1);
    assert_eq!(ops::set_event(s).0, Res::Done(STATUS_OBJECT_TYPE_MISMATCH));
    let (st, ro) = dup_local(m, SYNCHRONIZE, 0, 0);
    assert_eq!(st, 0);
    assert_eq!(ops::set_event(ro).0, Res::Done(STATUS_ACCESS_DENIED));
    let (st, nowait) = dup_local(m, MODIFY_STATE, 0, 0);
    assert_eq!(st, 0);
    assert_eq!(w(&[nowait], false, Some(0)), STATUS_ACCESS_DENIED);
    for h in [m, a, s, ro, nowait] {
        assert_eq!(close(h), 0);
    }
}

#[test]
fn semaphores_and_wait_any_order() {
    let _serial = serial();
    let s = sem(2, 3);
    assert_eq!(
        ops::release_semaphore(s, 2).0,
        Res::Done(STATUS_SEMAPHORE_LIMIT_EXCEEDED)
    );
    assert_eq!(ops::query_semaphore(s), (Res::Done(0), (2, 3)));
    assert_eq!(ops::release_semaphore(s, 1), (Res::Done(0), 2));
    for _ in 0..3 {
        assert_eq!(w(&[s], false, Some(0)), 0);
    }
    assert_eq!(w(&[s], false, Some(0)), STATUS_TIMEOUT);
    let e1 = ev(true, true);
    let e2 = ev(true, true);
    assert_eq!(w(&[s, e2, e1], false, Some(0)), 1, "lowest signaled index");
    assert_eq!(
        w(&[e1, e1], false, Some(0)),
        0,
        "the same object twice is fine for wait-any"
    );
    assert_eq!(w(&[e1, e1], true, Some(0)), STATUS_INVALID_PARAMETER_MIX);
    for h in [s, e1, e2] {
        close(h);
    }
}

#[test]
fn wait_all_is_atomic() {
    let _serial = serial();
    let a = sem(0, 5);
    let b = sem(0, 5);
    let done = Arc::new(AtomicU32::new(0));
    let d2 = done.clone();
    let t = std::thread::spawn(move || {
        let r = w(&[a, b], true, Some(5000));
        d2.store(1, Ordering::SeqCst);
        r
    });
    std::thread::sleep(Duration::from_millis(30));
    ops::release_semaphore(a, 1);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(done.load(Ordering::SeqCst), 0, "one of two is not enough");
    assert_eq!(ops::query_semaphore(a).1.0, 1, "and it was not taken");
    ops::release_semaphore(b, 1);
    assert_eq!(t.join().unwrap(), 0);
    assert_eq!(ops::query_semaphore(a).1.0, 0);
    assert_eq!(ops::query_semaphore(b).1.0, 0);
    close(a);
    close(b);
}

#[test]
fn auto_event_hands_off_to_one_waiter_in_fifo_order() {
    let _serial = serial();
    let e = ev(false, false);
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut ts = Vec::new();
    for i in 0..4 {
        let o = order.clone();
        ts.push(std::thread::spawn(move || {
            assert_eq!(w(&[e], false, Some(10_000)), 0);
            o.lock().unwrap().push(i);
        }));
        std::thread::sleep(Duration::from_millis(20)); // queue in order
    }
    for k in 1..=4 {
        ops::set_event(e);
        let t0 = Instant::now();
        while order.lock().unwrap().len() < k && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(order.lock().unwrap().len(), k, "exactly one woken per set");
    }
    for t in ts {
        t.join().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3]);
    assert_eq!(ops::query_event(e).1.1, 0, "consumed by the waiters");
    close(e);
}

#[test]
fn pulse_wakes_current_waiters_only() {
    let _serial = serial();
    let e = ev(true, false);
    let n = Arc::new(AtomicU32::new(0));
    let ts: Vec<_> = (0..3)
        .map(|_| {
            let n = n.clone();
            std::thread::spawn(move || {
                if w(&[e], false, Some(5000)) == 0 {
                    n.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(ops::pulse_event(e), (Res::Done(0), 0));
    for t in ts {
        t.join().unwrap();
    }
    assert_eq!(n.load(Ordering::SeqCst), 3);
    assert_eq!(
        w(&[e], false, Some(0)),
        STATUS_TIMEOUT,
        "reset after the pulse"
    );
    close(e);
}

#[test]
fn mutexes_recursion_ownership_abandonment() {
    let _serial = serial();
    let m = mutex(true);
    assert_eq!(ops::query_mutant(m), (Res::Done(0), (0, true, false)));
    assert_eq!(w(&[m], false, Some(0)), 0, "recursive acquire");
    assert_eq!(ops::release_mutant(m), (Res::Done(0), -1));
    let other = std::thread::spawn(move || ops::release_mutant(m).0)
        .join()
        .unwrap();
    assert_eq!(other, Res::Done(STATUS_MUTANT_NOT_OWNED));
    assert_eq!(
        std::thread::spawn(move || w(&[m], false, Some(0)))
            .join()
            .unwrap(),
        STATUS_TIMEOUT
    );
    assert_eq!(ops::release_mutant(m), (Res::Done(0), 0));
    assert_eq!(ops::release_mutant(m).0, Res::Done(STATUS_MUTANT_NOT_OWNED));
    // a thread that exits owning it abandons it
    let got = Arc::new(Barrier::new(2));
    let g2 = got.clone();
    let t = std::thread::spawn(move || {
        assert_eq!(w(&[m], false, Some(0)), 0);
        g2.wait();
    });
    got.wait();
    t.join().unwrap();
    assert_eq!(w(&[m], false, Some(1000)), STATUS_ABANDONED_WAIT_0);
    assert_eq!(ops::query_mutant(m), (Res::Done(0), (0, true, false)));
    // abandoned while another thread waits: the waiter gets it abandoned, at its index
    let e = ev(true, false);
    let t = std::thread::spawn(move || w(&[e, m], false, Some(5000)));
    std::thread::sleep(Duration::from_millis(30));
    let held = std::thread::spawn(move || {
        // this thread exits without releasing: but it must get the mutex first; the main
        // thread owns it, so release it first
        0
    });
    held.join().unwrap();
    assert_eq!(ops::release_mutant(m), (Res::Done(0), 0));
    assert_eq!(t.join().unwrap(), 1, "granted (not abandoned) at index 1");
    close(e);
    close(m);
}

#[test]
fn abandoned_while_waited() {
    let _serial = serial();
    let m = mutex(false);
    let got = Arc::new(Barrier::new(2));
    let g2 = got.clone();
    let owner = std::thread::spawn(move || {
        assert_eq!(w(&[m], false, Some(0)), 0);
        g2.wait();
        std::thread::sleep(Duration::from_millis(50));
        // exits owning m
    });
    got.wait();
    let r = w(&[m], false, Some(5000));
    owner.join().unwrap();
    assert_eq!(r, STATUS_ABANDONED_WAIT_0);
    assert_eq!(ops::release_mutant(m), (Res::Done(0), 0));
    close(m);
}

#[test]
fn timeouts_and_timers() {
    let _serial = serial();
    let e = ev(true, false);
    let t0 = Instant::now();
    assert_eq!(w(&[e], false, Some(20)), STATUS_TIMEOUT);
    assert!(t0.elapsed() >= Duration::from_millis(20));
    let t = timer(false);
    assert_eq!(w(&[t], false, Some(0)), STATUS_TIMEOUT, "not armed");
    // stopwatches start before the due time is taken: an on-time timer measures >= its period
    let t0 = Instant::now();
    assert_eq!(ops::set_timer(t, -150_000, 0), (Res::Done(0), false)); // 15 ms
    let (r, (rem, st)) = ops::query_timer(t);
    assert_eq!(r, Res::Done(0));
    assert!(!st && rem > 100_000 && rem <= 150_000, "{rem}");
    assert_eq!(w(&[t], false, None), 0);
    let el = t0.elapsed();
    assert!(
        el >= Duration::from_millis(15) && el < Duration::from_millis(40),
        "{el:?}"
    );
    assert_eq!(
        w(&[t], false, Some(0)),
        STATUS_TIMEOUT,
        "auto timer consumed"
    );
    // periodic: 5 ms
    let t0 = Instant::now();
    assert_eq!(ops::set_timer(t, -50_000, 5).0, Res::Done(0));
    for _ in 0..10 {
        assert_eq!(w(&[t], false, Some(1000)), 0);
    }
    let el = t0.elapsed();
    assert!(
        el >= Duration::from_millis(50) && el < Duration::from_millis(120),
        "{el:?}"
    );
    assert_eq!(ops::cancel_timer(t).0, Res::Done(0));
    assert_eq!(w(&[t], false, Some(30)), STATUS_TIMEOUT, "cancelled");
    // a manual timer expiring while nobody waits is signaled when looked at
    let m = timer(true);
    ops::set_timer(m, -10_000, 0);
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(ops::query_timer(m).1, (0, true));
    assert_eq!(w(&[m], false, Some(0)), 0);
    assert_eq!(w(&[m], false, Some(0)), 0);
    // re-arming wakes a waiter sleeping on the old due time
    let late = timer(false);
    ops::set_timer(late, -50_000_000, 0); // 5 s
    let th = std::thread::spawn(move || {
        let t0 = Instant::now();
        (w(&[late], false, Some(10_000)), t0.elapsed())
    });
    std::thread::sleep(Duration::from_millis(20));
    ops::set_timer(late, -100_000, 0); // 10 ms
    let (r, el) = th.join().unwrap();
    assert_eq!(r, 0);
    assert!(el < Duration::from_millis(500), "{el:?}");
    for h in [e, t, m, late] {
        close(h);
    }
}

#[test]
fn alertable_waits_and_delays() {
    let _serial = serial();
    setup();
    let e = ev(true, false);
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        let words = host::test_host::alert_of_current();
        let ptrs = (
            words.0 as *const AtomicU32 as usize,
            words.1 as *const AtomicU32 as usize,
        );
        tx.send(ptrs).unwrap();
        let r1 = walert(&[e], Some(5000));
        let r2 = wait::delay(true, Some(-50_000_000));
        (r1, r2)
    });
    let (alert, word) = rx.recv().unwrap();
    // SAFETY: leaked words of the test thread.
    let (alert, word) = unsafe { (&*(alert as *const AtomicU32), &*(word as *const AtomicU32)) };
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(40));
        // "queue an APC": what Wine's server and pump do
        alert.store(1, Ordering::SeqCst);
        word.store(0, Ordering::SeqCst);
        os::wake_all(word, true);
    }
    let (r1, r2) = t.join().unwrap();
    assert_eq!((r1, r2), (STATUS_USER_APC, STATUS_USER_APC));
    // an alertable wait still gets its object, woken through the shared word
    let t = std::thread::spawn(move || walert(&[e], Some(5000)));
    std::thread::sleep(Duration::from_millis(30));
    ops::set_event(e);
    assert_eq!(t.join().unwrap(), 0);
    // delays
    let t0 = Instant::now();
    assert_eq!(wait::delay(false, Some(-200_000)), 0);
    let el = t0.elapsed();
    assert!(
        el >= Duration::from_millis(20) && el < Duration::from_millis(30),
        "{el:?}"
    );
    assert_eq!(
        wait::delay(true, Some(-100_000)),
        0,
        "alertable, no APC: timeout is success"
    );
    assert_eq!(wait::delay(false, Some(0)), 0);
    // a queued APC comes before a signaled object (NT; msync does the same), which stays signaled
    let a = ev(false, true);
    let r = std::thread::spawn(move || {
        let (alert, _) = host::test_host::alert_of_current();
        alert.store(1, Ordering::SeqCst);
        let r1 = walert(&[a], Some(0));
        let r2 = walert(&[a], Some(0));
        (r1, r2)
    })
    .join()
    .unwrap();
    assert_eq!(r, (STATUS_USER_APC, 0));
    close(a);
    close(e);
}

#[test]
fn promotion_forwards_and_redispatches() {
    let _serial = serial();
    let e = ev(true, false);
    let created = host::test_host::CREATED.load(Ordering::SeqCst);
    let blocked =
        std::thread::spawn(
            move || match wait::wait(&[e], false, false, Some(-50_000_000)) {
                Out::Done(st) => (st, 0),
                Out::Fwd(f) => (VMM_FORWARD, f[0]),
            },
        );
    std::thread::sleep(Duration::from_millis(30));
    let s = promote(e).unwrap();
    assert!(host::test_host::CREATED.load(Ordering::SeqCst) > created);
    assert_eq!(promote(e).unwrap(), s, "once");
    assert_eq!(ops::set_event(e).0, Res::Fwd(s));
    // the blocked waiter re-ran its wait: its object is a server object now -> Wine's wait
    let (st, f) = blocked.join().unwrap();
    assert_eq!((st, f), (VMM_FORWARD, s));
    let closed = host::test_host::CLOSED.load(Ordering::SeqCst);
    assert_eq!(close(e), 0);
    assert!(
        host::test_host::CLOSED.load(Ordering::SeqCst) > closed,
        "the shadow is closed"
    );
    // a mutex owned by another thread is made on the server for its owner (its msync record
    // carries the owner's tid and count; k3-sync.md 5)
    let m = mutex(true);
    let me = host::test_host::current_tid();
    let r = std::thread::spawn(move || promote(m)).join().unwrap();
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(
        host::test_host::LAST_MUTEX.load(Ordering::SeqCst),
        1 << 32 | me as u64,
        "count 1, owned by the creating thread"
    );
    assert_eq!(
        ops::release_mutant(m).0,
        Res::Fwd(r.unwrap()),
        "its release is the server's"
    );
    close(m);
    // by its owner: owned by the caller, as Wine's create_mutex makes it (no owner passed)
    let m = mutex(true);
    assert!(promote(m).is_ok());
    assert_eq!(host::test_host::LAST_MUTEX.load(Ordering::SeqCst), 1 << 32);
    close(m);
    // abandoned and free: msync's abandoned mark, so the next owner still learns it
    let m = mutex(false);
    std::thread::spawn(move || assert_eq!(w(&[m], false, Some(0)), 0))
        .join()
        .unwrap();
    assert!(promote(m).is_ok());
    assert_eq!(
        host::test_host::LAST_MUTEX.load(Ordering::SeqCst),
        0xffff_ffff
    );
    close(m);
}

#[test]
fn duplicates_and_protection() {
    let _serial = serial();
    let e = ev(true, false);
    let (st, d) = dup_local(e, 0, 0, DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE);
    assert_eq!(st, 0);
    assert_eq!(
        d, e,
        "the source slot is freed first and reused (as with Wine's server)"
    );
    assert_eq!(ops::set_event(d).0, Res::Done(0));
    assert_eq!(set_protect(d, true), 0);
    assert_eq!(close(d), STATUS_HANDLE_NOT_CLOSABLE);
    assert_eq!(
        dup_local(d, 0, OBJ_INHERIT, 0).0,
        VMM_FORWARD,
        "inheritable -> server"
    );
    set_protect(d, false);
    assert_eq!(close(d), 0);
    // generic access maps to specific rights
    assert_eq!(map_access(K_EVENT_AUTO, GENERIC_ALL), EVENT_ALL_ACCESS);
    assert_eq!(
        map_access(K_MUTEX, GENERIC_READ | GENERIC_EXECUTE),
        READ_CONTROL | QUERY_STATE | SYNCHRONIZE
    );
}

#[test]
fn stress_semaphores_conserve_counts() {
    let _serial = serial();
    setup();
    const THREADS: usize = 8;
    let sems: Vec<u64> = (0..4).map(|_| sem(0, 1_000_000)).collect();
    let evs: Vec<u64> = (0..2).map(|_| ev(false, false)).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let taken = Arc::new(AtomicUsize::new(0));
    let given = Arc::new(AtomicUsize::new(0));
    let mut ts = Vec::new();
    for k in 0..THREADS {
        let (sems, evs, stop, taken, given) = (
            sems.clone(),
            evs.clone(),
            stop.clone(),
            taken.clone(),
            given.clone(),
        );
        ts.push(std::thread::spawn(move || {
            let mut x = k as u64 * 2654435761 + 1;
            while !stop.load(Ordering::Relaxed) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let s = sems[(x % 4) as usize];
                match x % 7 {
                    0 | 1 => {
                        if ops::release_semaphore(s, 1).0 == Res::Done(0) {
                            given.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    2 => {
                        ops::set_event(evs[(x % 2) as usize]);
                    }
                    3 => {
                        let set = [sems[0], sems[1], evs[0], sems[2]];
                        let r = w(&set, false, Some(2));
                        if r < 4 && r != 2 {
                            taken.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    4 => {
                        if w(&[sems[(x % 4) as usize]], false, Some(1)) == 0 {
                            taken.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    5 => {
                        let r = w(&[sems[2], sems[3]], true, Some(1));
                        if r == 0 {
                            taken.fetch_add(2, Ordering::Relaxed);
                        }
                    }
                    _ => {
                        let r = walert(&[evs[1], sems[3]], Some(1));
                        if r == 1 {
                            taken.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }));
    }
    std::thread::sleep(Duration::from_millis(1500));
    stop.store(true, Ordering::Relaxed);
    for t in ts {
        t.join().unwrap();
    }
    let left: usize = sems
        .iter()
        .map(|&s| ops::query_semaphore(s).1.0 as usize)
        .sum();
    assert_eq!(
        given.load(Ordering::Relaxed),
        taken.load(Ordering::Relaxed) + left
    );
    assert!(given.load(Ordering::Relaxed) > 1000);
    for h in sems.into_iter().chain(evs) {
        close(h);
    }
}

#[test]
fn pingpong_never_loses_a_wake() {
    let _serial = serial();
    // a signal landing between a waiter's try and its enqueue must not be lost (found by the
    // engine probe: one lost wake in a few thousand rounds under Rosetta)
    let ping = ev(false, false);
    let pong = ev(false, false);
    let t = std::thread::spawn(move || {
        for _ in 0..50_000 {
            if w(&[ping], false, Some(5000)) != 0 {
                return false;
            }
            ops::set_event(pong);
        }
        true
    });
    for _ in 0..50_000 {
        ops::set_event(ping);
        assert_eq!(w(&[pong], false, Some(5000)), 0, "lost wake-up");
    }
    assert!(t.join().unwrap());
    close(ping);
    close(pong);
}

#[test]
fn suspend_signal_is_held_back_inside_the_lock() {
    let _serial = serial();
    static GOT: AtomicU32 = AtomicU32::new(0);
    extern "C" fn on_usr1(_: i32) {
        GOT.fetch_add(1, Ordering::SeqCst);
    }
    // SAFETY: `sa` is plain C data (zeroed is valid) with a valid extern "C" handler; a null
    // old-action pointer is allowed.
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_usr1 as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &sa, core::ptr::null_mut());
    }
    std::thread::spawn(|| {
        assert_eq!(
            signals::defer(libc::SIGUSR1),
            0,
            "outside the lock: handle now"
        );
        let g = Guard::new();
        assert_eq!(signals::defer(libc::SIGUSR1), 1, "inside: deferred");
        assert_eq!(GOT.load(Ordering::SeqCst), 0);
        drop(g);
        assert_eq!(GOT.load(Ordering::SeqCst), 1, "raised again on leaving");
        assert_eq!(signals::defer(libc::SIGUSR1), 0);
    })
    .join()
    .unwrap();
}

/// Kill safety: `signals::Held` nests; a kill (SIGQUIT) or suspend (SIGUSR1) that lands
/// inside is raised again exactly once, at the outermost release, SIGUSR1 first; at depth 0
/// nothing is deferred and a later region raises nothing.
#[test]
fn held_regions_nest_and_raise_once_at_the_outermost_release() {
    let _serial = serial();
    static QUIT: AtomicU64 = AtomicU64::new(0);
    static ORDER: AtomicU64 = AtomicU64::new(0);
    extern "C" fn on_sig(sig: i32) {
        // (as Wine's handlers: ask first; a raise from a region's release is not deferred again)
        if signals::defer(sig) == 0 {
            let tag = if sig == libc::SIGQUIT { 2 } else { 1 };
            ORDER.store(ORDER.load(Ordering::SeqCst) * 4 + tag, Ordering::SeqCst);
            if sig == libc::SIGQUIT {
                QUIT.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    // SAFETY: plain C data; zeroed is a valid value.
    let mut old: [libc::sigaction; 2] = unsafe { core::mem::zeroed() };
    // SAFETY: `sa` is plain C data (zeroed is valid) with a valid extern "C" handler.
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_sig as *const () as usize;
        libc::sigaction(libc::SIGQUIT, &sa, &mut old[0]);
        libc::sigaction(libc::SIGUSR1, &sa, &mut old[1]);
    }
    let ran = std::thread::spawn(|| {
        let raise = |sig| {
            // SAFETY: a signal to this thread, which has a handler for it.
            unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
        };
        assert_eq!(signals::depth(), 0);
        raise(libc::SIGQUIT);
        assert_eq!(QUIT.load(Ordering::SeqCst), 1, "depth 0: handled at once");
        QUIT.store(0, Ordering::SeqCst);
        {
            let outer = signals::Held::new();
            assert_eq!(signals::depth(), 1);
            {
                let inner = signals::Held::new();
                assert_eq!(signals::depth(), 2);
                raise(libc::SIGQUIT);
                raise(libc::SIGQUIT);
                assert_eq!(QUIT.load(Ordering::SeqCst), 0, "deferred inside");
                drop(inner);
                assert_eq!(signals::depth(), 1);
                assert_eq!(
                    QUIT.load(Ordering::SeqCst),
                    0,
                    "an inner release raises nothing"
                );
            }
            drop(outer);
        }
        assert_eq!(signals::depth(), 0);
        assert_eq!(
            QUIT.load(Ordering::SeqCst),
            1,
            "raised once at the outermost release"
        );
        drop(signals::Held::new());
        assert_eq!(
            QUIT.load(Ordering::SeqCst),
            1,
            "nothing pending: nothing raised"
        );
        // two regions released out of creation order: the last release is the outermost
        let a = signals::Held::new();
        let b = signals::Held::new();
        raise(libc::SIGQUIT);
        drop(a);
        assert_eq!(QUIT.load(Ordering::SeqCst), 1);
        drop(b);
        assert_eq!(QUIT.load(Ordering::SeqCst), 2);
        // both signals pending: the suspend first, then the kill
        ORDER.store(0, Ordering::SeqCst);
        let h = signals::Held::new();
        raise(libc::SIGQUIT);
        raise(libc::SIGUSR1);
        assert_eq!(ORDER.load(Ordering::SeqCst), 0);
        drop(h);
        assert_eq!(
            ORDER.load(Ordering::SeqCst),
            6,
            "SIGUSR1 (1), then SIGQUIT (2)"
        );
        assert_eq!(QUIT.load(Ordering::SeqCst), 3);
        // the dispatcher lock's guard is one of them
        let g = Guard::new();
        assert_eq!(signals::depth(), 1);
        raise(libc::SIGQUIT);
        assert_eq!(QUIT.load(Ordering::SeqCst), 3);
        drop(g);
        assert_eq!((signals::depth(), QUIT.load(Ordering::SeqCst)), (0, 4));
    })
    .join();
    // SAFETY: the handlers saved above (restored before a failure is reported).
    unsafe {
        libc::sigaction(libc::SIGQUIT, &old[0], core::ptr::null_mut());
        libc::sigaction(libc::SIGUSR1, &old[1], core::ptr::null_mut());
    }
    ran.unwrap();
}

#[test]
fn test_lock_sleep_reads_only_a_bounded_value() {
    use super::ops::lock_sleep_us;
    assert_eq!(lock_sleep_us(None), 0);
    assert_eq!(lock_sleep_us(Some(b"500")), 500);
    assert_eq!(lock_sleep_us(Some(b"100000")), 100_000);
    for v in [&b"0"[..], b"100001", b"-5", b"x", b""] {
        assert_eq!(lock_sleep_us(Some(v)), 0, "{v:?}");
    }
}

/// A suspend signal that arrives while a thread leaves the dispatcher lock is either handled at
/// once or held back and raised again; never dropped (the old leave() read the
/// thread's deferral word, then cleared it, and a signal between the two recorded itself in the
/// word just before the clear wiped it; Wine's SIGUSR1 for a queued system APC was lost and a
/// thread waiting for that APC's I/O, a blocking connect/accept/recv, slept for good).
#[test]
fn suspend_signal_while_leaving_the_lock_is_never_lost() {
    let _serial = serial();
    static HANDLED: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_usr1(_: i32) {
        if signals::defer(libc::SIGUSR1) == 0 {
            HANDLED.fetch_add(1, Ordering::SeqCst);
        }
    }
    // SAFETY: plain C data; zeroed is a valid value.
    let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: `sa` is plain C data (zeroed is valid) with a valid extern "C" handler.
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_usr1 as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGUSR1, &sa, &mut old);
    }
    STOP.store(false, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    // the thread does nothing but enter and leave the lock, so a signal often lands in leave()
    let t = std::thread::spawn(move || {
        // SAFETY: plain libc call.
        tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
        while !STOP.load(Ordering::Relaxed) {
            let g = Guard::new();
            drop(g);
        }
    });
    let pt = rx.recv().unwrap() as libc::pthread_t;
    let (mut lost, mut sent) = (0u32, 0u32);
    let start = Instant::now();
    while sent < 200_000 && lost < 3 && start.elapsed() < Duration::from_secs(20) {
        let before = HANDLED.load(Ordering::SeqCst);
        // SAFETY: the looping thread is alive until STOP.
        unsafe { libc::pthread_kill(pt, libc::SIGUSR1) };
        sent += 1;
        let deadline = Instant::now() + Duration::from_millis(500);
        while HANDLED.load(Ordering::SeqCst) == before {
            if Instant::now() > deadline {
                lost += 1;
                break;
            }
            std::hint::spin_loop();
        }
    }
    STOP.store(true, Ordering::SeqCst);
    t.join().unwrap();
    // SAFETY: restores the handler this test replaced.
    unsafe { libc::sigaction(libc::SIGUSR1, &old, core::ptr::null_mut()) };
    assert_eq!(
        lost, 0,
        "{lost} of {sent} suspend signals lost while leaving the lock"
    );
    assert!(sent >= 1000, "only {sent} signals in 20 s");
}

#[test]
fn closed_values_are_not_reused_at_once() {
    let _serial = serial();
    // Wine's threadpool closes a waited duplicate and duplicates the same object again: the old
    // value must not name the new duplicate right away (a stale wait would take its signal)
    let s = sem(0, 1);
    let (_, d1) = dup_local(s, 0, 0, DUPLICATE_SAME_ACCESS);
    assert_eq!(close(d1), 0);
    let (_, d2) = dup_local(s, 0, 0, DUPLICATE_SAME_ACCESS);
    assert_ne!(d1, d2, "freed value reused at once");
    assert_eq!(w(&[d1], false, Some(0)), STATUS_INVALID_HANDLE);
    close(d2);
    close(s);
}

#[test]
fn inherited_local_values_forward_to_their_server_handles() {
    let _serial = serial();
    setup();
    // the parent: an event made inheritable is promoted and listed as V:S
    let e = ev(true, false);
    assert_eq!(
        // SAFETY: `&mut 0` is a live u64 for the `fwd` out pointer.
        unsafe { ffi::vmm_sync_set_handle_flags(e, 1, 0, &mut 0) },
        VMM_FORWARD
    );
    let mut out = [0u64; 16];
    let n = inherit_aliases(&mut out);
    let pair = out[..n].iter().find(|&&p| p >> 32 == e).copied().unwrap();
    let s = pair & 0xffff_ffff;
    assert_ne!(s, 0);
    // the child: a value it never made, named in its environment, forwards to S
    let v = HBASE + 4 + 4 * 900_000;
    *host::test_host::ALIAS.lock().unwrap() = format!("{v:x}:{s:x}");
    assert!(matches!(checked(v, is_event, 0), Err(Res::Fwd(x)) if x == s));
    assert!(matches!(
        checked(v + 4, is_event, 0),
        Err(Res::Done(STATUS_INVALID_HANDLE))
    ));
    close(e);
}

fn ran() -> Vec<u64> {
    host::test_host::RAN.with(|r| std::mem::take(&mut *r.borrow_mut()))
}

#[test]
fn apcs_to_self_run_from_the_ring_in_order() {
    let _serial = serial();
    setup();
    use apc::*;
    // nothing queued: an alertable check needs no request
    let mut a = Apc::default();
    assert_eq!(enter(0, false, &mut a), ENTER_NOTHING);
    for f in 1..=3u64 {
        assert_eq!(queue(CURRENT_THREAD, f, [f, 0, 0]), STATUS_SUCCESS);
    }
    assert_eq!(wait::delay(true, Some(-50_000_000)), STATUS_USER_APC);
    assert_eq!(ran(), [1]);
    // what NtContinue(.., TRUE) after each APC finds
    assert_eq!(enter(0, false, &mut a), ENTER_TAKEN);
    assert_eq!(
        a,
        Apc {
            func: 2,
            args: [2, 0, 0]
        }
    );
    assert_eq!(
        enter(1, true, &mut a),
        ENTER_TAKEN,
        "an alertable wait ends with it"
    );
    assert_eq!(a.func, 3);
    assert_eq!(enter(0, false, &mut a), ENTER_NOTHING);
    assert!(!pending_of(wait::current()));
    // a full ring: the server queues the rest
    for f in 0..RING as u64 {
        assert_eq!(queue(CURRENT_THREAD, 100 + f, [0; 3]), STATUS_SUCCESS);
    }
    assert_eq!(queue(CURRENT_THREAD, 999, [0; 3]), VMM_FORWARD);
    for f in 0..RING as u64 {
        assert_eq!(enter(0, false, &mut a), ENTER_TAKEN);
        assert_eq!(a.func, 100 + f);
    }
    assert_eq!(queue(CURRENT_THREAD, 0, [0; 3]), VMM_FORWARD, "no routine");
}

#[test]
fn apcs_keep_their_order_around_the_server() {
    let _serial = serial();
    setup();
    use apc::*;
    let mut a = Apc::default();
    let (alert, _) = host::test_host::alert_of_current();
    // the server holds an APC for us: later ones go behind it, and it runs first
    assert_eq!(queue(CURRENT_THREAD, 1, [0; 3]), STATUS_SUCCESS);
    alert.store(1, Ordering::SeqCst);
    assert_eq!(queue(CURRENT_THREAD, 2, [0; 3]), VMM_FORWARD);
    assert_eq!(enter(0, false, &mut a), ENTER_SERVER);
    alert.store(0, Ordering::SeqCst);
    assert_eq!(enter(0, false, &mut a), ENTER_TAKEN);
    assert_eq!(a.func, 1);
    // sleeping in the server: senders go through it until the sleep ends
    assert_eq!(enter(1, true, &mut a), ENTER_SLEEP);
    assert_eq!(queue(CURRENT_THREAD, 3, [0; 3]), VMM_FORWARD);
    leave();
    assert_eq!(queue(CURRENT_THREAD, 4, [0; 3]), STATUS_SUCCESS);
    assert_eq!(queue(CURRENT_THREAD, 5, [0; 3]), STATUS_SUCCESS);
    // a signal-and-wait in the server: the ring moves to the server queue first, in order
    assert_eq!(enter(2, true, &mut a), ENTER_SLEEP);
    leave();
    let moved = host::test_host::SRV_QUEUED.with(|r| std::mem::take(&mut *r.borrow_mut()));
    assert_eq!(moved, [4, 5]);
    assert_eq!(enter(0, false, &mut a), ENTER_NOTHING);
}

#[test]
fn apcs_from_another_thread_wake_alertable_waits() {
    let _serial = serial();
    setup();
    use apc::*;
    let e = ev(true, false);
    let (tx, rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        // an alertable call registers the thread as a target
        assert_eq!(wait::delay(true, Some(0)), 0);
        tx.send(host::test_host::current_tid()).unwrap();
        let r1 = wait::delay(true, Some(-50_000_000));
        let r2 = walert(&[e], Some(5000));
        let r3 = walert(&[e], Some(5000));
        go_rx.recv().unwrap();
        (r1, r2, r3, ran())
    });
    let tid = rx.recv().unwrap();
    let h = host::test_host::TEST_THREAD | tid as u64;
    for f in [7u64, 8] {
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(queue(h, f, [0; 3]), STATUS_SUCCESS);
    }
    std::thread::sleep(Duration::from_millis(40));
    ops::set_event(e);
    let (r1, r2, r3, got) = {
        go_tx.send(()).unwrap();
        t.join().unwrap()
    };
    assert_eq!((r1, r2, r3), (STATUS_USER_APC, STATUS_USER_APC, 0));
    assert_eq!(got, [7, 8]);
    // the thread is gone: its handle goes to the server (which fails it)
    assert_eq!(queue(h, 9, [0; 3]), VMM_FORWARD);
    // not a thread of ours
    assert_eq!(
        queue(host::test_host::TEST_THREAD | 0xfff0, 9, [0; 3]),
        VMM_FORWARD
    );
    close(e);
}

#[test]
fn apc_pingpong_never_loses_a_wake() {
    let _serial = serial();
    setup();
    use apc::*;
    const N: usize = 2000;
    let (tx, rx) = std::sync::mpsc::channel();
    let (tx2, rx2) = std::sync::mpsc::channel();
    // each side registers, learns the other's tid, then answers every APC with one
    let side =
        move |first: bool, tx: std::sync::mpsc::Sender<u32>, rx: std::sync::mpsc::Receiver<u32>| {
            assert_eq!(wait::delay(true, Some(0)), 0);
            tx.send(host::test_host::current_tid()).unwrap();
            let peer = host::test_host::TEST_THREAD | rx.recv().unwrap() as u64;
            let mut n = 0;
            if first {
                assert_eq!(queue(peer, 1, [0; 3]), STATUS_SUCCESS);
            }
            while n < N {
                assert_eq!(
                    wait::delay(true, Some(-50_000_000)),
                    STATUS_USER_APC,
                    "round {n}"
                );
                n += ran().len();
                if n < N || !first {
                    assert_eq!(queue(peer, 1, [0; 3]), STATUS_SUCCESS);
                }
            }
            n
        };
    let a = std::thread::spawn(move || side(true, tx, rx2));
    let b = std::thread::spawn(move || side(false, tx2, rx));
    assert_eq!(a.join().unwrap(), N);
    assert_eq!(b.join().unwrap(), N);
}

const IO_ALL: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3;

fn port() -> u64 {
    setup();
    iocp::create(IO_ALL, 0).unwrap()
}

fn rm(h: u64, ms: Option<i64>) -> (u32, u64) {
    let mut p = [iocp::Pkt::ZERO];
    match iocp::remove(h, &mut p, false, ms.map(|m| -m * 10_000)) {
        iocp::Removed::Done(st, _) => (st, p[0].key),
        iocp::Removed::Fwd(s) => (0xdead, s),
    }
}

#[test]
fn port_queue_in_order_and_depth() {
    let _serial = serial();
    let h = port();
    for k in 1..=3 {
        assert_eq!(iocp::post(h, k, k * 10, 0x77, k * 100), Res::Done(0));
    }
    assert_eq!(iocp::query(h), (Res::Done(0), 3));
    // a plain wait on the port sees it signaled and takes nothing
    assert_eq!(w(&[h], false, Some(0)), 0);
    let mut p = [iocp::Pkt::ZERO; 8];
    assert_eq!(
        iocp::remove(h, &mut p, false, Some(0)),
        iocp::Removed::Done(0, 3)
    );
    assert_eq!(
        p[..3]
            .iter()
            .map(|q| (q.key, q.value, q.status, q.info))
            .collect::<Vec<_>>(),
        vec![(1, 10, 0x77, 100), (2, 20, 0x77, 200), (3, 30, 0x77, 300)]
    );
    assert_eq!(iocp::query(h), (Res::Done(0), 0));
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    assert_eq!(w(&[h], false, Some(0)), STATUS_TIMEOUT);
    // an event handle is not a port
    let e = ev(true, true);
    assert_eq!(
        iocp::post(e, 1, 1, 0, 0),
        Res::Done(STATUS_OBJECT_TYPE_MISMATCH)
    );
    close(e);
    close(h);
}

#[test]
fn removed_status_fills_the_whole_iosb_word() {
    let _serial = serial();
    let h = port();
    let mut fwd = 0u64;
    let zero = 0i64;
    for k in 1..=3 {
        assert_eq!(iocp::post(h, k, k * 10, 0xc000_0011, 7), Res::Done(0));
    }
    let mut info = [0xaau8; 2 * 32];
    let mut written = 0u32;
    // SAFETY: `info` holds two 32-byte entries; the other pointers are locals.
    let st = unsafe {
        ffi::vmm_sync_remove_io_completion_ex(
            h,
            info.as_mut_ptr().cast(),
            2,
            &mut written,
            &zero,
            0,
            &mut fwd,
        )
    };
    assert_eq!((st, written), (STATUS_SUCCESS, 2));
    for e in info.chunks(32) {
        assert_eq!(
            u64::from_le_bytes(e[16..24].try_into().unwrap()),
            0xc000_0011
        );
        assert_eq!(u64::from_le_bytes(e[24..32].try_into().unwrap()), 7);
    }
    let (mut key, mut value, mut io) = (0u64, 0u64, [0xaau8; 16]);
    // SAFETY: locals of the sizes the call writes.
    let st = unsafe {
        ffi::vmm_sync_remove_io_completion(
            h,
            &mut key,
            &mut value,
            io.as_mut_ptr().cast(),
            &zero,
            &mut fwd,
        )
    };
    assert_eq!((st, key, value), (STATUS_SUCCESS, 3, 30));
    assert_eq!(u64::from_le_bytes(io[..8].try_into().unwrap()), 0xc000_0011);
    close(h);
}

#[test]
fn port_removers_last_in_first_out_before_plain_waiters() {
    let _serial = serial();
    let h = port();
    let started = Arc::new(AtomicU32::new(0));
    let spawn_rm = |started: Arc<AtomicU32>| {
        std::thread::spawn(move || {
            started.fetch_add(1, Ordering::SeqCst);
            rm(h, Some(5000))
        })
    };
    let a = spawn_rm(started.clone());
    std::thread::sleep(Duration::from_millis(40));
    let b = spawn_rm(started.clone());
    std::thread::sleep(Duration::from_millis(40));
    // a plain waiter with a short timeout: the removers take every packet, it times out
    let plain = std::thread::spawn(move || w(&[h], false, Some(150)));
    std::thread::sleep(Duration::from_millis(40));
    iocp::post(h, 1, 0, 0, 0);
    iocp::post(h, 2, 0, 0, 0);
    assert_eq!(
        b.join().unwrap(),
        (0, 1),
        "the last remover is served first"
    );
    assert_eq!(a.join().unwrap(), (0, 2));
    assert_eq!(plain.join().unwrap(), STATUS_TIMEOUT);
    close(h);
}

#[test]
fn port_close_abandons_removers_and_releases_waiters() {
    let _serial = serial();
    let h = port();
    let r = std::thread::spawn(move || rm(h, Some(5000)));
    let p = std::thread::spawn(move || w(&[h], false, Some(5000)));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(close(h), 0);
    assert_eq!(r.join().unwrap().0, STATUS_ABANDONED_WAIT_0);
    assert_eq!(p.join().unwrap(), 0);
}

#[test]
fn port_promotion_moves_packets_in_order() {
    let _serial = serial();
    let h = port();
    iocp::post(h, 11, 0, 0, 0);
    iocp::post(h, 12, 0, 0, 0);
    let waiter = {
        let h2 = port();
        // a remover blocked on another port is not disturbed
        std::thread::spawn(move || {
            let r = rm(h2, Some(100));
            close(h2);
            r
        })
    };
    let s = promote(h).unwrap();
    let posted: Vec<_> = host::test_host::POSTED
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| *p == s)
        .map(|(_, k)| *k)
        .collect();
    assert_eq!(posted, vec![11, 12]);
    // the local handle now goes to the server port
    assert_eq!(rm(h, Some(0)), (0xdead, s));
    assert_eq!(iocp::post(h, 1, 0, 0, 0), Res::Fwd(s));
    assert_eq!(waiter.join().unwrap().0, STATUS_TIMEOUT);
    close(h);
}

#[test]
fn port_failed_promotion_keeps_the_rest_and_wakes_removers() {
    let _serial = serial();
    let h = port();
    iocp::post(h, 21, 0, 0, 0);
    iocp::post(h, 22, 0, 0, 0);
    iocp::post(h, 23, 0, 0, 0);
    host::test_host::FAIL_KEY.store(22, Ordering::Relaxed);
    let closed = host::test_host::CLOSED.load(Ordering::Relaxed);
    assert_eq!(promote(h), Err(STATUS_NO_MEMORY));
    host::test_host::FAIL_KEY.store(0, Ordering::Relaxed);
    assert!(
        host::test_host::CLOSED.load(Ordering::Relaxed) > closed,
        "the server port is closed"
    );
    // 21 went to the closed server port (lost); 22 and 23 stay here, in order
    let mut p = [iocp::Pkt::ZERO];
    assert_eq!(
        iocp::remove(h, &mut p, false, Some(0)),
        iocp::Removed::Done(0, 1)
    );
    assert_eq!(p[0].key, 22);
    assert_eq!(
        iocp::remove(h, &mut p, false, Some(0)),
        iocp::Removed::Done(0, 1)
    );
    assert_eq!(p[0].key, 23);
    // the port stays local and a remover blocked on it gets the next packet
    let r = std::thread::spawn(move || rm(h, Some(5000)));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(iocp::post(h, 24, 0, 0, 0), Res::Done(0));
    assert_eq!(r.join().unwrap(), (0, 24));
    close(h);
}

#[test]
fn port_alertable_removal_prefers_apc_unless_associated() {
    let _serial = serial();
    let h = port();
    let r = std::thread::spawn(move || {
        let (alert, _) = host::test_host::alert_of_current();
        let mut p = [iocp::Pkt::ZERO];
        let mut rm = |apc: bool| {
            if apc {
                alert.store(1, Ordering::SeqCst);
            }
            let r = iocp::remove(h, &mut p, true, Some(0));
            alert.store(0, Ordering::SeqCst);
            (r, p[0].key)
        };
        iocp::post(h, 5, 0, 0, 0);
        // not associated with the port: the APC first, and that does not associate the thread
        let r1 = rm(true).0;
        let r2 = rm(true).0;
        // no APC: the packet, and the thread is associated now
        let r3 = rm(false);
        // associated: a packet there goes before the APC (ntdll:file test_set_io_completion)
        iocp::post(h, 6, 0, 0, 0);
        let r4 = rm(true);
        (r1, r2, r3, r4)
    })
    .join()
    .unwrap();
    assert_eq!(r.0, iocp::Removed::Done(STATUS_USER_APC, 0));
    assert_eq!(r.1, iocp::Removed::Done(STATUS_USER_APC, 0));
    assert_eq!(r.2, (iocp::Removed::Done(0, 1), 5));
    assert_eq!(r.3, (iocp::Removed::Done(0, 1), 6));
    close(h);
}

const KEYED_ALL: u32 = STANDARD_RIGHTS_REQUIRED | 3;

#[test]
fn keyed_events_rendezvous_by_key() {
    let _serial = serial();
    setup();
    let k = keyed::create(KEYED_ALL, 0).unwrap();
    // nobody waits on the key: a release times out, as does a wait nobody releases
    assert_eq!(
        keyed::op(k, 0x100, true, false, Some(-20 * 10_000)),
        keyed::KOut::Done(STATUS_TIMEOUT)
    );
    assert_eq!(
        keyed::op(k, 0x100, false, false, Some(0)),
        keyed::KOut::Done(STATUS_TIMEOUT)
    );
    // two waiters on one key are released oldest first; another key is untouched
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let waiter = |id: u32, key: u64, order: Arc<std::sync::Mutex<Vec<u32>>>| {
        std::thread::spawn(move || {
            let r = keyed::op(k, key, false, false, Some(-2000 * 10_000));
            order.lock().unwrap().push(id);
            r
        })
    };
    let a = waiter(1, 0x200, order.clone());
    std::thread::sleep(Duration::from_millis(30));
    let b = waiter(2, 0x200, order.clone());
    let c = waiter(3, 0x300, order.clone());
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(keyed::op(k, 0x200, true, false, None), keyed::KOut::Done(0));
    assert_eq!(a.join().unwrap(), keyed::KOut::Done(0));
    assert_eq!(keyed::op(k, 0x200, true, false, None), keyed::KOut::Done(0));
    assert_eq!(b.join().unwrap(), keyed::KOut::Done(0));
    assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    // a release that comes first waits for its waiter
    let rel = std::thread::spawn(move || keyed::op(k, 0x300, true, false, Some(-2000 * 10_000)));
    assert_eq!(c.join().unwrap(), keyed::KOut::Done(0));
    assert_eq!(rel.join().unwrap(), keyed::KOut::Done(0));
    // the process's own keyed event (handle 0)
    let d = std::thread::spawn(|| keyed::op(0, 0x400, false, false, Some(-2000 * 10_000)));
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(keyed::op(0, 0x400, true, false, None), keyed::KOut::Done(0));
    assert_eq!(d.join().unwrap(), keyed::KOut::Done(0));
    // a plain wait on a keyed event is Wine's (promoted)
    assert!(matches!(
        wait::wait(&[k], false, false, Some(0)),
        Out::Fwd(_)
    ));
    close(k);
}

#[test]
fn port_work_queue_stress_conserves_packets() {
    let _serial = serial();
    let h = port();
    const N: u64 = 20_000;
    let got = Arc::new(AtomicU64::new(0));
    let sum = Arc::new(AtomicU64::new(0));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (got, sum) = (got.clone(), sum.clone());
            std::thread::spawn(move || {
                loop {
                    let (st, key) = rm(h, Some(2000));
                    assert_eq!(st, 0);
                    if key == 0 {
                        return;
                    }
                    sum.fetch_add(key, Ordering::Relaxed);
                    got.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    let posters: Vec<_> = (0..2)
        .map(|t| {
            std::thread::spawn(move || {
                for i in 0..N / 2 {
                    iocp::post(h, t * (N / 2) + i + 1, 0, 0, 0);
                }
            })
        })
        .collect();
    for p in posters {
        p.join().unwrap();
    }
    for _ in 0..4 {
        iocp::post(h, 0, 0, 0, 0);
    }
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(got.load(Ordering::Relaxed), N);
    assert_eq!(sum.load(Ordering::Relaxed), N * (N + 1) / 2);
    close(h);
}

#[test]
fn local_handles_are_listed_for_system_handle_information() {
    let _g = serial();
    let e = ev(false, false);
    let m = mutex(true);
    crate::obj::local::set_attrs(
        e,
        crate::obj::local::ATTR_INHERIT | crate::obj::local::ATTR_PROTECT,
        crate::obj::local::ATTR_INHERIT | crate::obj::local::ATTR_PROTECT,
    );
    // SAFETY: null with max 0 only counts (this fn's contract).
    let total = unsafe { ffi::vmm_local_handle_list(core::ptr::null_mut(), 0) };
    assert!(total >= 2);
    let mut buf = vec![0u32; 4 * total as usize];
    assert_eq!(
        // SAFETY: `buf` holds 4 * total u32s, the size vmm_local_handle_list writes for max =
        // total.
        unsafe { ffi::vmm_local_handle_list(buf.as_mut_ptr(), total) },
        total
    );
    let find = |h: u64| {
        buf.chunks(4)
            .find(|c| c[0] as u64 == h)
            .map(|c| (c[1], c[2], c[3]))
    };
    assert_eq!(find(e), Some((EVENT_ALL_ACCESS, 3, 8)));
    assert_eq!(find(m), Some((MUTANT_ALL_ACCESS, 0, 9)));
    crate::obj::local::set_attrs(e, crate::obj::local::ATTR_PROTECT, 0);
    close(e);
    close(m);
}

#[test]
fn inherit_and_protect_together_keep_protect_locally() {
    let _serial = serial();
    setup();
    let e = ev(true, false);
    assert_eq!(
        // SAFETY: `&mut 0` is a live u64 for the `fwd` out pointer.
        unsafe { ffi::vmm_sync_set_handle_flags(e, 1, 1, &mut 0) },
        VMM_FORWARD
    );
    let r = crate::obj::local::lookup(e).unwrap();
    assert_eq!(
        r.attrs,
        crate::obj::local::ATTR_INHERIT | crate::obj::local::ATTR_PROTECT
    );
    assert_ne!(close(e), 0, "a protected handle closed");
    assert_eq!(
        // SAFETY: `&mut 0` is a live u64 for the `fwd` out pointer.
        unsafe { ffi::vmm_sync_set_handle_flags(e, 0, 0, &mut 0) },
        VMM_FORWARD
    );
    assert_eq!(close(e), 0);
}

// ---- k3-sync.md 5.1: a local port fed by a server port (files bound to it complete there)

#[test]
fn port_feed_keeps_the_port_local_and_polls_without_requests() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    assert_ne!(s, 0);
    assert_eq!(iocp::feed(h), s, "one feed per port");
    // still local: posts and removals stay here
    assert_eq!(iocp::post(h, 1, 0, 0, 0), Res::Done(0));
    assert_eq!(rm(h, Some(0)), (0, 1));
    // an empty poll looks at the feed's record only
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    assert_eq!(host::test_host::FETCHES.load(Ordering::Relaxed), f0);
    // packets the server queued come over in one request, in order
    for k in [7, 8, 9] {
        host::test_host::feed_post(s, k);
    }
    let mut p = [iocp::Pkt::ZERO; 8];
    assert_eq!(
        iocp::remove(h, &mut p, false, Some(0)),
        iocp::Removed::Done(0, 3)
    );
    assert_eq!(
        (
            p[0].key,
            p[1].key,
            p[2].key,
            p[2].value,
            p[2].info,
            p[2].status
        ),
        (7, 8, 9, 90, 900, 0x77)
    );
    // (with the feed's ring, K9e: no request at all)
    let ring = host::test_host::ring_on();
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0 + u32::from(!ring)
    );
    // NtQueryIoCompletion counts the feed's packets
    host::test_host::feed_post(s, 10);
    assert_eq!(iocp::query(h), (Res::Done(0), 1));
    let closed = host::test_host::CLOSED.load(Ordering::Relaxed);
    close(h);
    assert!(
        host::test_host::CLOSED.load(Ordering::Relaxed) > closed,
        "the feed is closed with the port"
    );
}

#[test]
fn port_feed_wakes_a_blocked_remover() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    let r = std::thread::spawn(move || rm(h, Some(5000)));
    std::thread::sleep(Duration::from_millis(50));
    host::test_host::feed_post(s, 42);
    assert_eq!(r.join().unwrap(), (0, 42));
    close(h);
}

#[test]
fn port_feed_made_while_a_remover_waits() {
    let _serial = serial();
    let h = port();
    // this remover began waiting before the port had a feed
    let r = std::thread::spawn(move || rm(h, Some(5000)));
    std::thread::sleep(Duration::from_millis(50));
    let s = iocp::feed(h);
    std::thread::sleep(Duration::from_millis(20));
    host::test_host::feed_post(s, 5);
    assert_eq!(r.join().unwrap(), (0, 5));
    close(h);
}

#[test]
fn port_feed_becomes_the_shadow_at_promotion() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    iocp::post(h, 31, 0, 0, 0);
    host::test_host::feed_post(s, 32);
    let created = host::test_host::CREATED.load(Ordering::Relaxed);
    let closed = host::test_host::CLOSED.load(Ordering::Relaxed);
    let d = promote(h).unwrap();
    assert_eq!(
        host::test_host::CREATED.load(Ordering::Relaxed),
        created,
        "no second server port"
    );
    assert_eq!(
        host::test_host::resolve(d),
        s,
        "the shadow is the feed's port"
    );
    assert!(
        host::test_host::CLOSED.load(Ordering::Relaxed) > closed,
        "the feed's own handle is closed"
    );
    // the local packet goes in front of the feed's
    assert_eq!(host::test_host::feed_keys(s), vec![31, 32]);
    assert_eq!(rm(h, Some(0)), (0xdead, d));
    assert_eq!(iocp::feed(h), 0, "a promoted port has no feed");
    close(h);
}

/// Review K3b-4: the shadow made from a feed has the access the promoting handle had, not the
/// feed's all-access.
#[test]
fn port_feed_promotion_keeps_the_handles_access() {
    let _serial = serial();
    setup();
    let h = iocp::create(3, 0).unwrap();
    let s = iocp::feed(h);
    assert_ne!(s, 0);
    let d = promote(h).unwrap();
    let acc = host::test_host::ALIASES
        .lock()
        .unwrap()
        .iter()
        .find(|a| a.0 == d)
        .map(|a| a.2);
    assert_eq!(acc, Some(3 | SYNCHRONIZE));
    close(h);
}

/// Review K3b-2: more packets than one batch move to the feed's front in order; a failed batch
/// fails the promotion and stays local in front of the moved ones, so removal order holds.
#[test]
fn port_feed_promotion_in_batches_and_a_failed_batch() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    for k in 1..=100 {
        iocp::post(h, k, 0, 0, 0);
    }
    for k in 101..=105 {
        host::test_host::feed_post(s, k);
    }
    // the batches go from the back: 37..=100 first, then 1..=36, which fails; undoing it needs
    // no packet slot (review K3b2-3: the pool is shared with every port)
    host::test_host::FAIL_FRONT_KEY.store(1, Ordering::Relaxed);
    iocp::TEST_NO_SLOTS.store(true, Ordering::Relaxed);
    let r = promote(h);
    iocp::TEST_NO_SLOTS.store(false, Ordering::Relaxed);
    host::test_host::FAIL_FRONT_KEY.store(0, Ordering::Relaxed);
    assert_eq!(r, Err(STATUS_NO_MEMORY));
    assert!(host::test_host::feed_keys(s).into_iter().eq(37..=105));
    let mut got = Vec::new();
    loop {
        let (st, k) = rm(h, Some(0));
        if st != 0 {
            break;
        }
        got.push(k);
    }
    assert!(got.into_iter().eq(1..=105), "removed in order");
    // a successful promotion moves everything in order
    for k in 1..=70 {
        iocp::post(h, k, 0, 0, 0);
    }
    host::test_host::feed_post(s, 71);
    let d = promote(h).unwrap();
    assert!(host::test_host::feed_keys(d).into_iter().eq(1..=71));
    close(h);
}

/// Review K3b-3: fetched packets the port cannot queue go back in front of the feed, in order.
#[test]
fn port_feed_full_port_puts_the_fetch_back() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    for k in 1..=10 {
        host::test_host::feed_post(s, k);
    }
    iocp::TEST_FULL_KEY.store(4, Ordering::Relaxed);
    assert_eq!(rm(h, Some(0)), (0, 1));
    iocp::TEST_FULL_KEY.store(0, Ordering::Relaxed);
    // (with the feed's ring, K9e, they stay in the ring: nothing is put back)
    if !host::test_host::ring_on() {
        assert!(host::test_host::feed_keys(s).into_iter().eq(4..=10));
    } else {
        assert!(host::test_host::feed_keys(s).is_empty());
    }
    let got: Vec<_> = (0..9).map(|_| rm(h, Some(0))).collect();
    assert!(got.iter().all(|r| r.0 == 0));
    assert!(got.iter().map(|r| r.1).eq(2..=10));
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    close(h);
}

/// Review K3b2-2: a put-back the server refuses is retried, never dropped, in order.
#[test]
fn port_feed_put_back_retried_until_taken() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    for k in 1..=10 {
        host::test_host::feed_post(s, k);
    }
    let r0 = iocp::STAT_PUT_RETRIES.load(Ordering::Relaxed);
    iocp::TEST_FULL_KEY.store(4, Ordering::Relaxed);
    host::test_host::FAIL_FRONT_TIMES.store(3, Ordering::Relaxed);
    assert_eq!(rm(h, Some(0)), (0, 1));
    iocp::TEST_FULL_KEY.store(0, Ordering::Relaxed);
    assert_eq!(host::test_host::FAIL_FRONT_TIMES.load(Ordering::Relaxed), 0);
    assert_eq!(iocp::STAT_PUT_RETRIES.load(Ordering::Relaxed), r0 + 3);
    assert!(host::test_host::feed_keys(s).into_iter().eq(4..=10));
    let got: Vec<_> = (0..9).map(|_| rm(h, Some(0)).1).collect();
    assert!(got.into_iter().eq(2..=10));
    close(h);
}

/// Review K3b2-1: a thread that dies inside a fetch ends it: removers waiting without the feed
/// run again with it, and a promotion is not held up.
#[test]
fn port_feed_fetcher_exit_ends_the_fetch() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    let dying = std::thread::spawn(move || {
        assert!(iocp::test_begin_fetch(h));
        std::thread::sleep(Duration::from_millis(150));
        // exits inside its fetch
    });
    std::thread::sleep(Duration::from_millis(30));
    let r = std::thread::spawn(move || rm(h, Some(3000)));
    std::thread::sleep(Duration::from_millis(30));
    host::test_host::feed_post(s, 9);
    dying.join().unwrap();
    assert_eq!(r.join().unwrap(), (0, 9));
    host::test_host::feed_post(s, 10);
    let p = std::thread::spawn(move || promote(h));
    let t = Instant::now();
    while !p.is_finished() {
        assert!(t.elapsed() < Duration::from_secs(5), "promotion hangs");
        std::thread::sleep(Duration::from_millis(5));
    }
    let d = p.join().unwrap().unwrap();
    assert_eq!(host::test_host::feed_keys(d), vec![10]);
    close(h);
}

/// Review K3b2-1: a promotion on the fetching thread itself (a system APC inside the request)
/// does not wait for its own fetch; the fetched packets go in front of the shadow.
#[test]
fn port_feed_promotion_inside_its_own_fetch() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    iocp::post(h, 1, 0, 0, 0);
    rm(h, Some(0));
    for k in 2..=6 {
        host::test_host::feed_post(s, k);
    }
    host::test_host::PROMOTE_IN_FETCH.store(h, Ordering::Release);
    let r = std::thread::spawn(move || rm(h, Some(0)));
    let t = Instant::now();
    while !r.is_finished() {
        assert!(t.elapsed() < Duration::from_secs(5), "self-deadlock");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (st, d) = r.join().unwrap();
    assert_eq!(st, 0xdead, "forwarded to the shadow");
    assert_eq!(host::test_host::resolve(d), s);
    assert!(host::test_host::feed_keys(s).into_iter().eq(2..=6));
    close(h);
}

/// Review K3b3-1: a system APC (Wine's SIGUSR1) that promotes the port arrives during a fetch:
/// it runs once the fetch's packets are queued, so the shadow holds the port's queue, then the
/// fetch, then what the feed still had ([Q, F, R]).
#[test]
fn port_feed_apc_promotion_during_a_fetch_keeps_the_order() {
    let _serial = serial();
    static TARGET: AtomicU64 = AtomicU64::new(0);
    static PROMOTED: AtomicU64 = AtomicU64::new(0);
    extern "C" fn on_usr1(_: i32) {
        if signals::defer(libc::SIGUSR1) == 0 {
            let h = TARGET.swap(0, Ordering::SeqCst);
            if h != 0 {
                PROMOTED.store(promote(h).unwrap_or(0), Ordering::SeqCst);
            }
        }
    }
    // SAFETY: plain C data; zeroed is a valid value.
    let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: `sa` is plain C data (zeroed is valid) with a valid extern "C" handler.
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_usr1 as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &sa, &mut old);
    }
    let h = port();
    let s = iocp::feed(h);
    iocp::post(h, 1, 0, 0, 0);
    iocp::post(h, 2, 0, 0, 0);
    // F = 3..=66 (one fetch), R = 67..=70
    for k in 3..=70 {
        host::test_host::feed_post(s, k);
    }
    TARGET.store(h, Ordering::SeqCst);
    host::test_host::RAISE_IN_FETCH.store(true, Ordering::SeqCst);
    let r = std::thread::spawn(move || iocp::query(h));
    let t = Instant::now();
    while !r.is_finished() {
        assert!(t.elapsed() < Duration::from_secs(5), "hangs");
        std::thread::sleep(Duration::from_millis(5));
    }
    r.join().unwrap();
    // SAFETY: restores the previous action.
    unsafe { libc::sigaction(libc::SIGUSR1, &old, core::ptr::null_mut()) };
    let d = PROMOTED.load(Ordering::SeqCst);
    assert_ne!(d, 0, "the APC promoted the port");
    assert_eq!(host::test_host::resolve(d), s);
    let keys = host::test_host::feed_keys(s);
    assert!(keys.iter().copied().eq(1..=70), "order: {keys:?}");
    close(h);
}

/// Review K3b3-2: a put-back neither the server nor the port takes is dropped after its limit,
/// and the fetch ends (later packets still arrive).
#[test]
fn port_feed_put_back_gives_up_after_its_limit() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    for k in 1..=10 {
        host::test_host::feed_post(s, k);
    }
    let d0 = iocp::STAT_PUT_DROPPED.load(Ordering::Relaxed);
    iocp::PUT_BACK_LIMIT_MS.store(100, Ordering::Relaxed);
    iocp::TEST_FULL_KEY.store(4, Ordering::Relaxed);
    host::test_host::FAIL_FRONT_TIMES.store(u32::MAX, Ordering::Relaxed);
    let t = Instant::now();
    assert_eq!(rm(h, Some(0)), (0, 1));
    let e = t.elapsed();
    host::test_host::FAIL_FRONT_TIMES.store(0, Ordering::Relaxed);
    iocp::TEST_FULL_KEY.store(0, Ordering::Relaxed);
    iocp::PUT_BACK_LIMIT_MS.store(5000, Ordering::Relaxed);
    assert!(
        e >= Duration::from_millis(90) && e < Duration::from_secs(3),
        "{e:?}"
    );
    assert_eq!(iocp::STAT_PUT_DROPPED.load(Ordering::Relaxed), d0 + 7);
    assert_eq!(rm(h, Some(0)), (0, 2));
    assert_eq!(rm(h, Some(0)), (0, 3));
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    host::test_host::feed_post(s, 50);
    assert_eq!(rm(h, Some(1000)), (0, 50), "the fetch ended");
    close(h);
}

fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call with a local out parameter.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Review K3b2-1: a promotion waiting for another thread's long fetch sleeps, it does not spin.
#[test]
fn port_feed_promotion_sleeps_through_a_slow_fetch() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    host::test_host::feed_post(s, 5);
    host::test_host::FETCH_DELAY_US.store(300_000, Ordering::Relaxed);
    let r = std::thread::spawn(move || rm(h, Some(3000)));
    std::thread::sleep(Duration::from_millis(50));
    let p = std::thread::spawn(move || {
        let (t, c) = (Instant::now(), thread_cpu());
        let d = promote(h).unwrap();
        (d, t.elapsed(), thread_cpu() - c)
    });
    let (d, wall, cpu) = p.join().unwrap();
    host::test_host::FETCH_DELAY_US.store(0, Ordering::Relaxed);
    assert_eq!(r.join().unwrap(), (0, 5));
    assert!(
        wall >= Duration::from_millis(150),
        "waited for the fetch: {wall:?}"
    );
    assert!(cpu < Duration::from_millis(40), "spun: {cpu:?} of {wall:?}");
    assert_eq!(host::test_host::resolve(d), s);
    close(h);
}

/// Review K3b-5: a relative timeout is one monotonic deadline across the removal's re-runs.
#[test]
fn port_feed_relative_timeout_holds_across_reruns() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    let t = Instant::now();
    // packets the remover fetches and another thread takes first make it run again
    let stop = Arc::new(AtomicBool::new(false));
    let st2 = stop.clone();
    let thief = std::thread::spawn(move || {
        while !st2.load(Ordering::Acquire) {
            let _ = rm(h, Some(5));
        }
    });
    let feeder = {
        let st2 = stop.clone();
        std::thread::spawn(move || {
            let mut k = 1;
            while !st2.load(Ordering::Acquire) {
                host::test_host::feed_post(s, k);
                k += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let mut timed_out = false;
    while t.elapsed() < Duration::from_secs(2) {
        let t0 = Instant::now();
        let (st, _) = rm(h, Some(60));
        if st == STATUS_TIMEOUT {
            let e = t0.elapsed();
            assert!(e >= Duration::from_millis(55), "timed out early: {e:?}");
            assert!(e < Duration::from_millis(1000), "timed out late: {e:?}");
            timed_out = true;
        }
    }
    stop.store(true, Ordering::Release);
    thief.join().unwrap();
    feeder.join().unwrap();
    let _ = timed_out;
    // packets the feeder posted after the last removal are still queued: drain them first
    while rm(h, Some(0)).0 != STATUS_TIMEOUT {}
    // a plain one: 50 ms
    let t0 = Instant::now();
    assert_eq!(rm(h, Some(50)).0, STATUS_TIMEOUT);
    let e = t0.elapsed();
    assert!(
        e >= Duration::from_millis(45) && e < Duration::from_millis(1000),
        "{e:?}"
    );
    close(h);
}

/// Each remover's keys of one producer must rise (the port is FIFO); every key once.
fn check_removals(per: &[Vec<u64>], producers: &[core::ops::RangeInclusive<u64>]) {
    for (ri, v) in per.iter().enumerate() {
        for p in producers {
            let mine: Vec<_> = v.iter().copied().filter(|k| p.contains(k)).collect();
            assert!(
                mine.windows(2).all(|w| w[0] < w[1]),
                "remover {ri}: keys of {p:?} out of order"
            );
        }
    }
    let mut all: Vec<_> = per.iter().flatten().copied().collect();
    all.sort_unstable();
    let want: Vec<_> = producers.iter().flat_map(|p| p.clone()).collect();
    assert_eq!(all.len(), want.len(), "every packet removed once");
    let mut want = want;
    want.sort_unstable();
    assert_eq!(all, want);
}

/// Review K3b-1/2: a promotion races fetches in flight (slow fetch requests), with removers,
/// two "server" producers and a local poster; after the promotion the removers take from the
/// shadow as Wine would. Every packet is delivered once, in FIFO order per producer.
fn feed_promotion_race(removers: usize, n: u64, delay_us: u32) {
    let h = port();
    let s = iocp::feed(h);
    host::test_host::FETCH_DELAY_US.store(delay_us, Ordering::Relaxed);
    let total = 3 * n as usize;
    let count = Arc::new(AtomicUsize::new(0));
    let mut rs = Vec::new();
    for _ in 0..removers {
        let count = count.clone();
        rs.push(std::thread::spawn(move || {
            let mut mine = Vec::new();
            let t = Instant::now();
            while count.load(Ordering::Acquire) < total && t.elapsed() < Duration::from_secs(30) {
                match rm(h, Some(10)) {
                    (0, k) => {
                        mine.push(k);
                        count.fetch_add(1, Ordering::AcqRel);
                    }
                    (0xdead, d) => match host::test_host::feed_take(d) {
                        Some(k) => {
                            mine.push(k);
                            count.fetch_add(1, Ordering::AcqRel);
                        }
                        None => std::thread::yield_now(),
                    },
                    _ => {}
                }
            }
            mine
        }));
    }
    let local = std::thread::spawn(move || {
        for k in 1..=n {
            match iocp::post(h, k, 0, 0, 0) {
                Res::Done(0) => {}
                Res::Fwd(d) => host::test_host::feed_post(d, k),
                r => panic!("post: {r:?}"),
            }
            if k % 16 == 0 {
                std::thread::yield_now();
            }
        }
    });
    let prods: Vec<_> = (1..=2u64)
        .map(|p| {
            std::thread::spawn(move || {
                for k in p * n + 1..=(p + 1) * n {
                    host::test_host::feed_post(s, k);
                    if k % 16 == 0 {
                        std::thread::yield_now();
                    }
                }
            })
        })
        .collect();
    // promote while packets flow
    while count.load(Ordering::Acquire) < total / 3 {
        std::thread::yield_now();
    }
    let d = promote(h).unwrap();
    assert_eq!(host::test_host::resolve(d), s);
    local.join().unwrap();
    for p in prods {
        p.join().unwrap();
    }
    let per: Vec<_> = rs.into_iter().map(|r| r.join().unwrap()).collect();
    host::test_host::FETCH_DELAY_US.store(0, Ordering::Relaxed);
    check_removals(&per, &[1..=n, n + 1..=2 * n, 2 * n + 1..=3 * n]);
    close(h);
}

#[test]
fn port_feed_promotion_races_in_flight_fetches() {
    let _serial = serial();
    for _ in 0..3 {
        feed_promotion_race(4, 2000, 200);
    }
    feed_promotion_race(1, 2000, 50);
    feed_promotion_race(6, 2000, 0);
}

/// Lost wake-ups between the feed and local posts: 4 removers, one local poster and the
/// "server" feeding the same port; every packet is removed exactly once.
#[test]
fn port_feed_stress_no_lost_or_doubled_packet() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    const N: u64 = 3000;
    let got = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let mut rs = Vec::new();
    for _ in 0..4 {
        let (got, done) = (got.clone(), done.clone());
        rs.push(std::thread::spawn(move || {
            let mut mine = Vec::new();
            loop {
                let (st, k) = rm(h, Some(20));
                if st == 0 {
                    mine.push(k);
                    got.fetch_add(1, Ordering::AcqRel);
                } else if done.load(Ordering::Acquire) {
                    break;
                }
            }
            mine
        }));
    }
    let local = std::thread::spawn(move || {
        for k in 1..=N {
            assert_eq!(iocp::post(h, k, 0, 0, 0), Res::Done(0));
            if k % 64 == 0 {
                std::thread::yield_now();
            }
        }
    });
    for k in N + 1..=2 * N {
        host::test_host::feed_post(s, k);
        if k % 64 == 0 {
            std::thread::yield_now();
        }
    }
    local.join().unwrap();
    let t = Instant::now();
    while got.load(Ordering::Acquire) < 2 * N as usize && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    done.store(true, Ordering::Release);
    let per: Vec<_> = rs.into_iter().map(|r| r.join().unwrap()).collect();
    // FIFO per producer as each remover saw it (review K3b-2: concurrent fetches reordered)
    check_removals(&per, &[1..=N, N + 1..=2 * N]);
    close(h);
}

// ---- K9e: the same feed tests with the feed's packet ring (k9-server-trips.md §8c) ----

fn with_ring(f: fn()) {
    host::test_host::RING_ON.with(|r| r.set(true));
    let before = host::test_host::RING_SETUPS.load(Ordering::Relaxed);
    f();
    host::test_host::RING_ON.with(|r| r.set(false));
    assert!(
        host::test_host::RING_SETUPS.load(Ordering::Relaxed) > before,
        "the test made a ring"
    );
}

#[test]
fn ring_keeps_the_port_local_and_polls_without_requests() {
    with_ring(port_feed_keeps_the_port_local_and_polls_without_requests);
}
#[test]
fn ring_wakes_a_blocked_remover() {
    with_ring(port_feed_wakes_a_blocked_remover);
}
#[test]
fn ring_becomes_the_shadow_at_promotion() {
    with_ring(port_feed_becomes_the_shadow_at_promotion);
}
#[test]
fn ring_promotion_keeps_the_handles_access() {
    with_ring(port_feed_promotion_keeps_the_handles_access);
}
#[test]
fn ring_promotion_in_batches_and_a_failed_batch() {
    with_ring(port_feed_promotion_in_batches_and_a_failed_batch);
}
#[test]
fn ring_full_port_puts_the_fetch_back() {
    with_ring(port_feed_full_port_puts_the_fetch_back);
}
#[test]
fn ring_relative_timeout_holds_across_reruns() {
    with_ring(port_feed_relative_timeout_holds_across_reruns);
}
#[test]
fn ring_promotion_races_in_flight_fetches() {
    with_ring(port_feed_promotion_races_in_flight_fetches);
}
#[test]
fn ring_stress_no_lost_or_doubled_packet() {
    with_ring(port_feed_stress_no_lost_or_doubled_packet);
}

/// K9e: more packets than the ring holds: the rest go to the feed's list, which one request
/// brings over after the ring's packets; the order holds across ring and list, and only the
/// spill costs requests.
#[test]
fn ring_spill_keeps_fifo_across_ring_and_list() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let n = cring::CAP as u64 + 100;
    for k in 1..=n {
        host::test_host::feed_post(s, k);
    }
    assert_eq!(
        host::test_host::feed_keys(s).len(),
        100,
        "the spill is on the list"
    );
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    let got: Vec<_> = (0..n).map(|_| rm(h, Some(0))).collect();
    assert!(got.iter().all(|r| r.0 == 0), "{got:?}");
    assert!(got.iter().map(|r| r.1).eq(1..=n));
    let fetches = host::test_host::FETCHES.load(Ordering::Relaxed) - f0;
    assert!(
        (1..=2).contains(&fetches),
        "{fetches} requests for the spill"
    );
    // the ring is used again once the list is empty
    host::test_host::feed_post(s, 9999);
    assert!(host::test_host::feed_keys(s).is_empty());
    let f1 = host::test_host::FETCHES.load(Ordering::Relaxed);
    assert_eq!(rm(h, Some(0)), (0, 9999));
    assert_eq!(host::test_host::FETCHES.load(Ordering::Relaxed), f1);
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// K9e: a ring the server killed (a hostile head, detach) turns the feed back into a plain
/// feed: a blocked remover wakes, and later packets come by request.
#[test]
fn ring_killed_falls_back_to_requests() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let waiter = std::thread::spawn(move || {
        let t = Instant::now();
        (rm(h, Some(5000)), t.elapsed())
    });
    std::thread::sleep(Duration::from_millis(50));
    {
        let mut r = host::test_host::RINGS.lock().unwrap();
        let e = r
            .iter_mut()
            .find(|x| x.0 == host::test_host::resolve(s))
            .unwrap();
        e.1.0.detach();
    }
    host::test_host::feed_post(s, 5);
    let (r, took) = waiter.join().unwrap();
    assert_eq!(r, (0, 5));
    assert!(
        took < Duration::from_secs(2),
        "woken, not timed out: {took:?}"
    );
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    host::test_host::feed_post(s, 6);
    assert_eq!(rm(h, Some(0)), (0, 6));
    assert_eq!(host::test_host::FETCHES.load(Ordering::Relaxed), f0 + 1);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// K9e: two removers block on a ring port: one sleeps for the ring, the other on the port; a
/// burst wakes both and every packet is removed once.
#[test]
fn ring_second_remover_waits_on_the_port() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let ws: Vec<_> = (0..2)
        .map(|_| std::thread::spawn(move || rm(h, Some(5000))))
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    host::test_host::feed_post(s, 1);
    host::test_host::feed_post(s, 2);
    let mut got: Vec<_> = ws.into_iter().map(|w| w.join().unwrap()).collect();
    got.sort();
    assert_eq!(got, vec![(0, 1), (0, 2)]);
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0,
        "no request"
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// K9e regression (the first engine run lost every bound file's completion): the server made
/// the ring but the process could not take it (a descriptor compared with the overwritten
/// request): the feed must turn the server's ring off and work as a plain feed.
#[test]
fn ring_the_process_cannot_map_is_turned_off() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    host::test_host::RING_MAP_FAILS.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    host::test_host::RING_MAP_FAILS.with(|r| r.set(false));
    host::test_host::RING_ON.with(|r| r.set(false));
    let waiter = std::thread::spawn(move || rm(h, Some(3000)));
    std::thread::sleep(Duration::from_millis(50));
    host::test_host::feed_post(s, 77);
    assert_eq!(waiter.join().unwrap(), (0, 77));
    close(h);
}

/// k9f (k9e review): only a port made as this process's feed asks for a ring (the server gives
/// rings to marked feeds only), and a plain server port (a promotion's) is never marked.
#[test]
fn ring_only_on_a_feed_this_process_made() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::MARKED.lock().unwrap().contains(&s));
    host::test_host::feed_post(s, 5);
    assert!(host::test_host::feed_keys(s).is_empty(), "in the ring");
    assert_eq!(rm(h, Some(0)), (0, 5));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9f (k9e review): a ring the process cannot map and the server cannot turn off would keep
/// packets nobody reads (ring packets do not signal the feed's record): the feed is dropped
/// and the port is promoted as before feeds, so packets still arrive.
#[test]
fn ring_that_cannot_be_turned_off_drops_the_feed() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    host::test_host::RING_MAP_FAILS.with(|r| r.set(true));
    host::test_host::DETACH_FAILS.with(|r| r.set(true));
    let dropped = iocp::STAT_RING_DROPPED.load(Ordering::Relaxed);
    let closed = host::test_host::CLOSED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    host::test_host::DETACH_FAILS.with(|r| r.set(false));
    host::test_host::RING_MAP_FAILS.with(|r| r.set(false));
    host::test_host::RING_ON.with(|r| r.set(false));
    assert_eq!(s, 0, "no feed");
    assert_eq!(iocp::STAT_RING_DROPPED.load(Ordering::Relaxed), dropped + 1);
    assert!(
        host::test_host::CLOSED.load(Ordering::Relaxed) > closed,
        "its port closed"
    );
    close(h);
}

/// k9f (k9e review): with packets on the feed's list (spill) and a fetch that keeps failing, a
/// removal pauses between fetches instead of spinning, and still ends at its deadline; once
/// fetches work again, the packets come in order.
#[test]
fn ring_spill_with_failing_fetch_does_not_spin() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let n = cring::CAP as u64 + 3;
    for k in 1..=n {
        host::test_host::feed_post(s, k);
    }
    // the ring's packets come without a request; then the spill needs one
    for k in 1..=cring::CAP as u64 {
        assert_eq!(rm(h, Some(0)), (0, k));
    }
    host::test_host::FETCH_FAILS.store(true, Ordering::Relaxed);
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    let t = Instant::now();
    assert_eq!(rm(h, Some(100)).0, STATUS_TIMEOUT);
    let el = t.elapsed();
    let fetches = host::test_host::FETCHES.load(Ordering::Relaxed) - f0;
    host::test_host::FETCH_FAILS.store(false, Ordering::Relaxed);
    assert!(el >= Duration::from_millis(90), "{el:?}");
    // about one fetch per 1 ms pause (a spin would make hundreds of thousands)
    assert!((1..=400).contains(&fetches), "{fetches} fetches in {el:?}");
    assert!(iocp::STAT_FETCH_EMPTY.load(Ordering::Relaxed) >= 1);
    for k in cring::CAP as u64 + 1..=n {
        assert_eq!(rm(h, Some(1000)), (0, k));
    }
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9f (k9e review): a remover woken from its ring sleep clears its `waiter` hint, so the server
/// stops waking it for every packet until it sleeps again.
#[test]
fn ring_waiter_cleared_after_wake() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let waiter = std::thread::spawn(move || {
        host::test_host::RING_ON.with(|r| r.set(true));
        rm(h, Some(3000))
    });
    // the remover publishes its tid before it sleeps
    let t = Instant::now();
    while host::test_host::ring_waiter(s) == 0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no ring waiter");
        std::thread::sleep(Duration::from_millis(1));
    }
    host::test_host::feed_post(s, 41);
    assert_eq!(waiter.join().unwrap(), (0, 41));
    assert_eq!(host::test_host::ring_waiter(s), 0);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9g: another process's wait on the feed seals the ring and takes nothing
/// from it: the ring's packets still come here in order (no request), the ring goes off once
/// drained, and the packets after the seal come from the feed's list.
#[test]
fn ring_sealed_by_a_foreign_wait_keeps_its_packets_here() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let sealed0 = iocp::STAT_RING_SEALED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    host::test_host::feed_post(s, 1);
    host::test_host::feed_post(s, 2);
    host::test_host::ring_seal(s);
    assert_eq!(
        host::test_host::ring_srv(s),
        (2, true, false),
        "nothing taken"
    );
    host::test_host::feed_post(s, 3);
    assert_eq!(
        host::test_host::feed_keys(s),
        vec![3],
        "after the seal: the list"
    );
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    assert_eq!(rm(h, Some(0)), (0, 1));
    assert_eq!(rm(h, Some(0)), (0, 2));
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0,
        "the ring: no request"
    );
    assert_eq!(iocp::STAT_RING_SEALED.load(Ordering::Relaxed), sealed0 + 1);
    assert_eq!(rm(h, Some(1000)), (0, 3));
    host::test_host::feed_post(s, 4);
    assert_eq!(rm(h, Some(1000)), (0, 4));
    assert_eq!(host::test_host::ring_srv(s), (0, true, false));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9g: a remover asleep for the ring wakes when it is sealed and then waits on the feed's
/// record, so a packet posted after the seal (to the list) reaches it.
#[test]
fn ring_seal_wakes_the_ring_sleeper() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let waiter = std::thread::spawn(move || {
        host::test_host::RING_ON.with(|r| r.set(true));
        let t = Instant::now();
        (rm(h, Some(5000)), t.elapsed())
    });
    let t = Instant::now();
    while host::test_host::ring_waiter(s) == 0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no ring waiter");
        std::thread::sleep(Duration::from_millis(1));
    }
    host::test_host::ring_seal(s);
    std::thread::sleep(Duration::from_millis(30));
    host::test_host::feed_post(s, 9);
    let (r, took) = waiter.join().unwrap();
    assert_eq!(r, (0, 9));
    assert!(took < Duration::from_secs(2), "{took:?}");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9g: a spill fetch that fails for good (a bad feed handle) ends the removal
/// with its status instead of retrying every pause until the deadline.
#[test]
fn ring_spill_with_hard_fetch_error_returns_it() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let n = cring::CAP as u64 + 2;
    for k in 1..=n {
        host::test_host::feed_post(s, k);
    }
    for k in 1..=cring::CAP as u64 {
        assert_eq!(rm(h, Some(0)), (0, k));
    }
    host::test_host::FETCH_FAILS_HARD.store(true, Ordering::Relaxed);
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    let t = Instant::now();
    let r = rm(h, Some(2000));
    let el = t.elapsed();
    let fetches = host::test_host::FETCHES.load(Ordering::Relaxed) - f0;
    host::test_host::FETCH_FAILS_HARD.store(false, Ordering::Relaxed);
    assert_eq!(r.0, STATUS_INVALID_HANDLE);
    assert_eq!(fetches, 1);
    assert!(el < Duration::from_millis(500), "{el:?}");
    for k in cring::CAP as u64 + 1..=n {
        assert_eq!(rm(h, Some(1000)), (0, k));
    }
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

// ---- k9g stage A: ring data packets (k9-server-trips.md §9c) ----

fn data_reset() {
    host::test_host::DATA_COPIES.lock().unwrap().clear();
    host::test_host::DATA_RELEASED.lock().unwrap().clear();
    host::test_host::DATA_IOSBS.lock().unwrap().clear();
    host::test_host::DATA_COPY_FAILS.store(false, Ordering::Relaxed);
}

fn rm_full(h: u64, ms: Option<i64>) -> (u32, iocp::Pkt) {
    let mut p = [iocp::Pkt::ZERO];
    match iocp::remove(h, &mut p, false, ms.map(|m| -m * 10_000)) {
        iocp::Removed::Done(st, _) => (st, p[0]),
        iocp::Removed::Fwd(_) => (0xdead, p[0]),
    }
}

/// A data packet between plain ones: the drain stops at it, the remover completes it (copy, IOSB,
/// packet) with no request, and FIFO holds; its async_irp is freed once, after the consume.
#[test]
fn ring_data_packet_completes_in_order_without_requests() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    host::test_host::feed_post(s, 1);
    assert!(host::test_host::feed_post_data(s, 2, 0x2000, b"hello pipe"));
    host::test_host::feed_post(s, 3);
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    let got: Vec<_> = (0..3).map(|_| rm_full(h, Some(0))).collect();
    assert!(got.iter().all(|r| r.0 == 0), "{got:?}");
    assert_eq!(
        got.iter().map(|r| r.1.key).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!((got[1].1.info, got[1].1.status), (10, 0x77));
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0,
        "no request"
    );
    let c = host::test_host::DATA_COPIES.lock().unwrap().clone();
    assert_eq!(c, vec![(0x2000, 0x2008, b"hello pipe".to_vec(), 0x77, 10)]);
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x2000]
    );
    assert_eq!(host::test_host::ring_srv(s).0, 0, "the ring is empty");
    // a waiting remover is woken by a data packet and completes it
    let r = std::thread::spawn(move || rm_full(h, Some(3000)));
    std::thread::sleep(Duration::from_millis(30));
    assert!(host::test_host::feed_post_data(s, 4, 0x4000, b"x"));
    assert_eq!(r.join().unwrap().1.key, 4);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// E3: a copy that fails (the read's buffer is not writable) puts its status in the packet.
#[test]
fn ring_data_copy_failure_is_the_packets_status() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 5, 0x5000, b"abc"));
    host::test_host::DATA_COPY_FAILS.store(true, Ordering::Relaxed);
    let (st, p) = rm_full(h, Some(0));
    host::test_host::DATA_COPY_FAILS.store(false, Ordering::Relaxed);
    assert_eq!((st, p.key, p.status), (0, 5, 0xC000_00E8));
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x5000]
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// E2: data packets that leave with a fetch (the ring's front was plain, the list had spill) are
/// completed before they are queued, in order, and the fetch never puts packets back.
#[test]
fn ring_fetched_data_packets_complete_without_put_back() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 1, 0x1000, b"first"));
    let n = cring::CAP as u64 + 20;
    for k in 2..=n {
        host::test_host::feed_post(s, k);
    }
    assert_eq!(host::test_host::feed_keys(s).len(), 20, "spill on the list");
    let busy0 = host::test_host::PUT_FRONT_BUSY.load(Ordering::Relaxed);
    // the query drains (stops at the data packet), then fetches the ring's and the list's
    let mut got = vec![];
    let (st, k) = rm(h, Some(0));
    assert_eq!(st, 0);
    got.push(k);
    assert_eq!(iocp::query(h).1 as u64 + 1, n, "everything is here");
    loop {
        let (st, k) = rm(h, Some(0));
        if st != 0 {
            break;
        }
        got.push(k);
    }
    assert!(got.iter().copied().eq(1..=n), "{got:?}");
    assert_eq!(
        host::test_host::PUT_FRONT_BUSY.load(Ordering::Relaxed),
        busy0
    );
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x1000]
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9g stage A: a data packet reached by the fetch path (query with spill while the ring's front
/// is plain only after the drain): FIFO and one copy per data packet.
#[test]
fn ring_query_fetch_completes_data_packets_in_the_ring() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    for k in 1..=10 {
        host::test_host::feed_post(s, k);
    }
    // the slot-full key keeps key 1 in the ring: the query's fetch takes the ring's packets
    assert!(host::test_host::feed_post_data(s, 11, 0xb000, b"eleven"));
    for k in 12..=(cring::CAP as u64 + 5) {
        host::test_host::feed_post(s, k);
    }
    iocp::TEST_FULL_KEY.store(1, Ordering::Relaxed);
    let _ = iocp::query(h);
    iocp::TEST_FULL_KEY.store(0, Ordering::Relaxed);
    let mut got = vec![];
    loop {
        let (st, k) = rm(h, Some(0));
        if st != 0 {
            break;
        }
        got.push(k);
    }
    assert!(
        got.iter().copied().eq(1..=(cring::CAP as u64 + 5)),
        "{got:?}"
    );
    let c = host::test_host::DATA_COPIES.lock().unwrap().clone();
    assert_eq!(c.len(), 1);
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0xb000]
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// E4: a thread that dies inside the data step before the consume: its exit ends the role and
/// the hold and frees its reserved slot. k9k, k9l: it died committed, after
/// the data and before the IOSB (its exit ends the commit), so the read's IOSB is still
/// pending: the next remover copies again and writes the IOSB once (a dead thread that wrote the IOSB: ring_iosb_written_is_never_written_
/// again). One that dies after the consume leaks its async_irp (never frees it twice); the
/// packet is queued.
#[test]
fn ring_data_step_thread_death_before_and_after_consume() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 7, 0x7000, b"seven"));
    let used0 = iocp::test_slots_used();
    std::thread::spawn(move || {
        iocp::TEST_DATA_DIE.store(1, Ordering::Relaxed);
        assert!(iocp::test_data_step(h));
    })
    .join()
    .unwrap();
    assert_eq!(
        iocp::test_slots_used(),
        used0,
        "the reserved slot is freed at exit"
    );
    assert_eq!(host::test_host::ring_srv(s).0, 1, "not consumed");
    // k9i: its exit released its hold on the ring (the server can take it back again)
    assert!(
        host::test_host::DATA_IOSBS.lock().unwrap().is_empty(),
        "no IOSB before the death"
    );
    assert!(
        !host::test_host::ring_committing(s),
        "k9l: its exit ended the commit"
    );
    let recopy0 = iocp::STAT_DATA_RECOPY.load(Ordering::Relaxed);
    let (st, k) = rm(h, Some(1000));
    assert_eq!((st, k), (0, 7));
    assert_eq!(
        host::test_host::DATA_COPIES.lock().unwrap().len(),
        2,
        "copied again (the read was still pending)"
    );
    assert_eq!(
        *host::test_host::DATA_IOSBS.lock().unwrap(),
        vec![(0x7000, 0x7008, 0x77)],
        "the IOSB once"
    );
    assert_eq!(iocp::STAT_DATA_RECOPY.load(Ordering::Relaxed), recopy0 + 1);
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x7000]
    );
    // after the consume
    data_reset();
    assert!(host::test_host::feed_post_data(s, 8, 0x8000, b"eight"));
    std::thread::spawn(move || {
        iocp::TEST_DATA_DIE.store(2, Ordering::Relaxed);
        assert!(iocp::test_data_step(h));
    })
    .join()
    .unwrap();
    assert_eq!(rm(h, Some(0)), (0, 8));
    assert!(host::test_host::DATA_RELEASED.lock().unwrap().is_empty());
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A promotion completes the ring's data packets first (the server refuses the detach while one
/// is in it): the shadow holds every packet in order.
#[test]
fn ring_promotion_completes_data_packets_first() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    iocp::post(h, 1, 0, 0, 0);
    host::test_host::feed_post(s, 2);
    assert!(host::test_host::feed_post_data(s, 3, 0x3000, b"three"));
    host::test_host::feed_post(s, 4);
    let d = promote(h).unwrap();
    assert_eq!(host::test_host::feed_keys(d), vec![1, 2, 3, 4]);
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x3000]
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9l (k9k verify MED-1): a promotion (reached from ordinary calls: DuplicateHandle,
/// inheritable handles, server waits) completes its data records with Wine's suspend and kill
/// signals held back across the commit, as data_step and the fetch do: no copy or IOSB step runs
/// outside `signals::enter`, and the record is delivered once.
#[test]
fn ring_promotion_completes_data_records_with_signals_held() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 21, 0x2100, b"promoted"));
    assert!(host::test_host::feed_post_data(s, 22, 0x2200, b"too"));
    let out0 = host::test_host::DATA_COPY_OUTSIDE.load(Ordering::SeqCst);
    assert!(!crate::sync::signals::inside(), "the test runs outside");
    let d = promote(h).unwrap();
    assert_eq!(host::test_host::feed_keys(d), vec![21, 22]);
    assert_eq!(
        host::test_host::DATA_COPY_OUTSIDE.load(Ordering::SeqCst),
        out0,
        "every copy and IOSB step inside signals::enter"
    );
    assert_eq!(host::test_host::DATA_IOSBS.lock().unwrap().len(), 2);
    assert!(!crate::sync::signals::inside(), "left again");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A sealed ring (another process waits on the feed) with a data packet: never claimed by the
/// server, the process completes it, then the ring goes off.
#[test]
fn ring_sealed_with_data_is_completed_here() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 9, 0x9000, b"nine"));
    host::test_host::ring_seal(s);
    assert_eq!(rm(h, Some(0)), (0, 9));
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x9000]
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

// ---- k9i: the server takes the ring back ----

/// The server's reclaim never takes a record the process is completing: while a remover copies a
/// data packet (held), every reclaim is refused; once it consumed it, the reclaim gets the ring
/// with that record consumed (its read gets its result, not Wine's path), and the process then
/// sees the ring claimed (off here, later packets from the list).
#[test]
fn ring_reclaim_refused_while_a_record_is_completed() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let claimed0 = iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(
        s,
        21,
        0x21000,
        b"slow copy"
    ));
    host::test_host::DATA_COPY_SLOW.store(0x21000, Ordering::Relaxed);
    host::test_host::DATA_COPY_SLOW_US.store(200_000, Ordering::Relaxed);
    let in0 = host::test_host::DATA_COPY_ENTERED.load(Ordering::SeqCst);
    let r = std::thread::spawn(move || rm_full(h, Some(3000)));
    // wait until the copy runs (the slow copy sleeps before it records)
    let t = Instant::now();
    while host::test_host::DATA_COPY_ENTERED.load(Ordering::SeqCst) == in0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no copy");
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut refused = 0;
    while !r.is_finished() {
        match host::test_host::ring_reclaim(s) {
            None => refused += 1,
            Some(data) => {
                // only after the consume: nothing unconsumed comes back
                assert!(
                    data.is_empty(),
                    "took back a record being completed: {data:?}"
                );
                break;
            }
        }
        assert!(t.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(5));
    }
    let got = r.join().unwrap();
    host::test_host::DATA_COPY_SLOW.store(0, Ordering::Relaxed);
    assert_eq!((got.0, got.1.key), (0, 21));
    assert!(refused > 0, "the copy held the ring");
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    let (dh, dt) = host::test_host::ring_dhead(s).expect("a valid dhead");
    assert_eq!(dh, dt, "consumed: the server gives the read its result");
    // now taken back (if the loop did not already): later packets come from the list
    let _ = host::test_host::ring_reclaim(s);
    host::test_host::feed_post(s, 22);
    assert_eq!(rm(h, Some(1000)), (0, 22));
    assert_eq!(
        iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed),
        claimed0 + 1
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A read nobody removes (a wait on the file, a cancel or the last close make the server take the
/// ring back): the reclaim gets the unconsumed data packet, the process never copies it (the
/// server finishes it on Wine's path) and the plain packets around it reach the remover in order
/// from the feed's list.
#[test]
fn ring_reclaim_takes_unconsumed_reads_back() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    host::test_host::feed_post(s, 1);
    assert!(host::test_host::feed_post_data(s, 2, 0x2000, b"two"));
    host::test_host::feed_post(s, 3);
    assert_eq!(host::test_host::ring_reclaim(s), Some(vec![2]));
    assert_eq!(rm(h, Some(1000)), (0, 1));
    assert_eq!(rm(h, Some(1000)), (0, 3));
    assert!(
        host::test_host::DATA_COPIES.lock().unwrap().is_empty(),
        "a record the server took back is never copied here"
    );
    assert!(host::test_host::DATA_RELEASED.lock().unwrap().is_empty());
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9j (the 500 ms rule): the server takes one read back while the ring stays the
/// process's (a short claim marks its record): the process consumes that record and its packet
/// without a copy or a completion (Wine's path completes it), the reads around it complete here
/// in order, and the ring is not claimed (later data packets still go through it).
#[test]
fn ring_take_one_read_keeps_the_ring() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let claimed0 = iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed);
    let taken0 = iocp::STAT_DATA_TAKEN.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 1, 0x1000, b"one"));
    let s2 = host::test_host::feed_post_data_at(s, 2, 0x2000, b"two").expect("ringed");
    assert!(host::test_host::feed_post_data(s, 3, 0x3000, b"three"));
    assert_eq!(host::test_host::ring_take(s, s2), Some(true));
    assert_eq!(rm(h, Some(1000)), (0, 1));
    assert_eq!(rm(h, Some(1000)), (0, 3));
    let users: Vec<u64> = host::test_host::DATA_COPIES
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(
        users,
        vec![0x1000, 0x3000],
        "the taken read is never copied here"
    );
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0x1000, 0x3000]
    );
    assert_eq!(iocp::STAT_DATA_TAKEN.load(Ordering::Relaxed), taken0 + 1);
    let (dh, dt) = host::test_host::ring_dhead(s).expect("valid");
    assert_eq!(dh, dt, "all three consumed");
    // still the process's ring
    assert!(host::test_host::feed_post_data(s, 4, 0x4000, b"four"));
    assert_eq!(rm(h, Some(1000)), (0, 4));
    assert_eq!(iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed), claimed0);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9j: a hold refused by a short server claim is not a lost ring: the removal
/// pauses and completes the data packet once the claim ends.
#[test]
fn ring_short_claim_makes_the_holder_retry() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let claimed0 = iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed);
    let retry0 = iocp::STAT_HOLD_RETRY.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 5, 0x5000, b"five"));
    assert_eq!(host::test_host::ring_claim_begin(s), cring::Claim::Temp);
    let r = std::thread::spawn(move || rm(h, Some(3000)));
    let t = Instant::now();
    while iocp::STAT_HOLD_RETRY.load(Ordering::Relaxed) == retry0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no hold attempt");
        std::thread::sleep(Duration::from_millis(1));
    }
    host::test_host::ring_claim_end(s);
    assert_eq!(r.join().unwrap(), (0, 5));
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    assert_eq!(iocp::STAT_RING_CLAIMED.load(Ordering::Relaxed), claimed0);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9j, k9l order: a holder stuck before its commit does not keep the ring
/// forever: the server forces it back; the holder's commit then fails, so it neither copies,
/// writes the IOSB, queues the packet nor frees the read's async_irp (the server's Wine path
/// delivers the read alone: one completion, no write into memory the app may free).
#[test]
fn ring_forced_reclaim_beats_a_stuck_holder() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let forced0 = iocp::STAT_DATA_FORCED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 9, 0x9000, b"stuck"));
    iocp::TEST_PRECOMMIT_SLOW.store(0x9000, Ordering::Relaxed);
    iocp::TEST_PRECOMMIT_US.store(200_000, Ordering::Relaxed);
    let in0 = iocp::TEST_PRECOMMIT_ENTERED.load(Ordering::SeqCst);
    let r = std::thread::spawn(move || rm(h, Some(600)));
    let t = Instant::now();
    while iocp::TEST_PRECOMMIT_ENTERED.load(Ordering::SeqCst) == in0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no completion");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(host::test_host::ring_reclaim(s), None, "held");
    let (data, committing) = host::test_host::ring_reclaim_force(s);
    assert_eq!(data, vec![9], "the stuck read is the server's");
    assert!(!committing, "not committed yet");
    let got = r.join().unwrap();
    iocp::TEST_PRECOMMIT_SLOW.store(0, Ordering::Relaxed);
    assert_eq!(got.0, 0x102, "no packet here (STATUS_TIMEOUT): {got:?}");
    assert!(host::test_host::DATA_RELEASED.lock().unwrap().is_empty());
    // k9l: a forced read's memory is never touched here
    assert!(
        host::test_host::DATA_COPIES.lock().unwrap().is_empty(),
        "no copy for a forced read"
    );
    assert!(
        host::test_host::DATA_IOSBS.lock().unwrap().is_empty(),
        "no IOSB for a forced read"
    );
    assert_eq!(iocp::STAT_DATA_FORCED.load(Ordering::Relaxed), forced0 + 1);
    // the ring is the server's: later packets come from the list
    host::test_host::feed_post(s, 10);
    assert_eq!(rm(h, Some(1000)), (0, 10));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9l: a force that lands while the holder copies (committed) is refused
/// for that record: the server sees the commit and keeps the read listed; the holder copies,
/// writes the IOSB, consumes and delivers it once. k9k copied before the commit, so this force
/// sent the read to Wine's path and the stalled copy then wrote into memory the app had freed.
#[test]
fn ring_force_during_copy_is_refused() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let forced0 = iocp::STAT_DATA_FORCED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 13, 0xe000, b"copying"));
    host::test_host::DATA_COPY_SLOW.store(0xe000, Ordering::Relaxed);
    host::test_host::DATA_COPY_SLOW_US.store(200_000, Ordering::Relaxed);
    let in0 = host::test_host::DATA_COPY_ENTERED.load(Ordering::SeqCst);
    let r = std::thread::spawn(move || rm(h, Some(2000)));
    let t = Instant::now();
    while host::test_host::DATA_COPY_ENTERED.load(Ordering::SeqCst) == in0 {
        assert!(t.elapsed() < Duration::from_secs(3), "no copy");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        host::test_host::ring_committing(s),
        "the copy runs committed"
    );
    assert_eq!(host::test_host::ring_reclaim(s), None, "held");
    let (data, committing) = host::test_host::ring_reclaim_force(s);
    assert_eq!(data, vec![13]);
    assert!(
        committing,
        "the force is refused for the committed record (keep)"
    );
    assert!(
        host::test_host::DATA_IOSBS.lock().unwrap().is_empty(),
        "IOSB not yet written"
    );
    assert_eq!(r.join().unwrap(), (0, 13), "the holder delivers it");
    host::test_host::DATA_COPY_SLOW.store(0, Ordering::Relaxed);
    assert!(!host::test_host::ring_committing(s), "the commit ended");
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    assert_eq!(
        *host::test_host::DATA_IOSBS.lock().unwrap(),
        vec![(0xe000, 0xe008, 0x77)]
    );
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0xe000]
    );
    assert_eq!(iocp::STAT_DATA_FORCED.load(Ordering::Relaxed), forced0);
    assert_eq!(rm(h, Some(0)).0, 0x102, "once");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9k, k9l order: a holder that committed before the server's force delivers
/// the record itself; at the force nothing of the read is written yet (the test stall sits
/// after the commit, before the copy), then its buffer and IOSB once, and its packet once.
#[test]
fn ring_commit_before_force_writes_iosb_after_commit() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let forced0 = iocp::STAT_DATA_FORCED.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    // key 0x5A11_00C8: the holder stalls 200 ms after its commit, before the copy
    let key = 0x5A11_00C8;
    assert!(host::test_host::feed_post_data(
        s,
        key,
        0xc000,
        b"committed"
    ));
    let r = std::thread::spawn(move || rm(h, Some(2000)));
    let t = Instant::now();
    while !host::test_host::ring_committing(s) {
        assert!(t.elapsed() < Duration::from_secs(3), "no commit");
        std::thread::sleep(Duration::from_millis(1));
    }
    let (data, committing) = host::test_host::ring_reclaim_force(s);
    assert_eq!(data, vec![key], "the ring's packets go to the server");
    assert!(committing, "the holder committed first");
    assert!(
        host::test_host::DATA_COPIES.lock().unwrap().is_empty(),
        "committed, nothing copied yet"
    );
    assert!(
        host::test_host::DATA_IOSBS.lock().unwrap().is_empty(),
        "committed, IOSB not yet written"
    );
    assert_eq!(r.join().unwrap(), (0, key), "the holder delivers it");
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    assert_eq!(
        *host::test_host::DATA_IOSBS.lock().unwrap(),
        vec![(0xc000, 0xc008, 0x77)]
    );
    assert_eq!(
        *host::test_host::DATA_RELEASED.lock().unwrap(),
        vec![0xc000]
    );
    assert_eq!(iocp::STAT_DATA_FORCED.load(Ordering::Relaxed), forced0);
    assert_eq!(rm(h, Some(0)).0, 0x102, "once");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9l: a thread that dies after writing the IOSB and before consuming the
/// record: its exit consumes the record and ends the commit (no BUSY_COMMIT leak, so the
/// server's `keep` ends), and nobody writes the read again (its packet is lost with the thread,
/// as a fetch's).
#[test]
fn ring_death_after_iosb_consumes_at_exit() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let exit0 = iocp::STAT_COMMIT_EXIT.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 14, 0xf000, b"fourteen"));
    let used0 = iocp::test_slots_used();
    std::thread::spawn(move || {
        iocp::TEST_DATA_DIE.store(3, Ordering::Relaxed);
        assert!(iocp::test_data_step(h));
    })
    .join()
    .unwrap();
    assert_eq!(iocp::test_slots_used(), used0, "slot freed at exit");
    assert!(!host::test_host::ring_committing(s), "commit ended at exit");
    assert_eq!(host::test_host::ring_srv(s).0, 0, "consumed at exit");
    assert_eq!(iocp::STAT_COMMIT_EXIT.load(Ordering::Relaxed), exit0 + 1);
    assert_eq!(rm(h, Some(0)).0, 0x102, "its packet went with the thread");
    assert_eq!(host::test_host::DATA_COPIES.lock().unwrap().len(), 1);
    assert_eq!(
        *host::test_host::DATA_IOSBS.lock().unwrap(),
        vec![(0xf000, 0xf008, 0x77)],
        "the IOSB once"
    );
    // the ring is still this process's and works
    assert!(host::test_host::feed_post_data(s, 15, 0xf100, b"next"));
    assert_eq!(rm(h, Some(1000)), (0, 15));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9i/k9k: a dead consumer that wrote the record's IOSB (mark done): the next consumer consumes
/// it without a copy and without a second IOSB (the app may have freed the read).
#[test]
fn ring_iosb_written_is_never_written_again() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let redo0 = iocp::STAT_DATA_REDO.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 12, 0xd000, b"twelve"));
    iocp::test_set_dmark(h, true);
    assert_eq!(rm(h, Some(1000)), (0, 12));
    assert!(host::test_host::DATA_COPIES.lock().unwrap().is_empty());
    assert!(host::test_host::DATA_IOSBS.lock().unwrap().is_empty());
    assert_eq!(iocp::STAT_DATA_REDO.load(Ordering::Relaxed), redo0 + 1);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// k9j: a copier that died inside its copy left partial data and no final IOSB:
/// the next consumer copies again (one that died after the copy is only consumed: ring_data_step_
/// thread_death_before_and_after_consume).
#[test]
fn ring_copy_cut_short_is_copied_again() {
    let _serial = serial();
    data_reset();
    host::test_host::RING_ON.with(|r| r.set(true));
    let recopy0 = iocp::STAT_DATA_RECOPY.load(Ordering::Relaxed);
    let h = port();
    let s = iocp::feed(h);
    assert!(host::test_host::feed_post_data(s, 11, 0xb000, b"eleven"));
    iocp::test_set_dmark(h, false);
    assert_eq!(rm(h, Some(1000)), (0, 11));
    let c = host::test_host::DATA_COPIES.lock().unwrap().clone();
    assert_eq!(c.len(), 1, "copied (again)");
    assert_eq!(c[0].2, b"eleven".to_vec());
    assert_eq!(iocp::STAT_DATA_RECOPY.load(Ordering::Relaxed), recopy0 + 1);
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

// ---- kernel-diet `ovdone` ----

/// The cookie the test server stored for port `h`'s feed.
fn cookie_of(h: u64) -> u64 {
    let g = Guard::new();
    let (_, oi, _) = g.lookup(h).expect("port");
    g.o(oi).cookie
}

#[test]
fn ovdone_queues_here_without_a_request_when_the_ring_is_empty() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert_ne!(s, 0);
    let c = cookie_of(h);
    assert_ne!(c, 0, "a ringed feed has a cookie");
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    for k in 1..=5u64 {
        assert_eq!(iocp::ovdone_post(c, k, k * 2, 0, k * 3), 0);
    }
    for k in 1..=5u64 {
        assert_eq!(rm(h, Some(0)), (0, k));
    }
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0,
        "no fetch"
    );
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A packet already in the ring is older: the new one goes behind it through the server.
#[test]
fn ovdone_behind_ring_packets_goes_through_the_server() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let c = cookie_of(h);
    host::test_host::feed_post(s, 1);
    let srv = iocp::ovdone_post(c, 2, 0, 0, 0);
    assert_eq!(srv, s, "ring not empty: the caller posts to the feed");
    host::test_host::feed_post(srv, 2);
    assert_eq!(rm(h, Some(0)), (0, 1));
    assert_eq!(rm(h, Some(0)), (0, 2));
    // the ring is empty again: local again, and behind nothing
    assert_eq!(iocp::ovdone_post(c, 3, 0, 0, 0), 0);
    assert_eq!(rm(h, Some(0)), (0, 3));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A closed port, a reused slot, garbage: the packet is dropped, never queued on another port.
#[test]
fn ovdone_stale_cookie_is_dropped() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let _ = iocp::feed(h);
    let c = cookie_of(h);
    close(h);
    let h2 = port();
    let _ = iocp::feed(h2);
    let g0 = iocp::STAT_OVDONE_GONE.load(Ordering::Relaxed);
    assert_eq!(iocp::ovdone_post(c, 7, 0, 0, 0), 0, "the old port's cookie");
    assert_eq!(iocp::ovdone_post(0, 7, 0, 0, 0), 0);
    assert_eq!(iocp::ovdone_post(u64::MAX, 7, 0, 0, 0), 0);
    assert_eq!(iocp::ovdone_post(1 << 50, 7, 0, 0, 0), 0);
    assert_eq!(iocp::STAT_OVDONE_GONE.load(Ordering::Relaxed) - g0, 4);
    assert_eq!(rm(h2, Some(0)).0, STATUS_TIMEOUT, "nothing on the new port");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h2);
}

/// A feed without a ring has no cookie (the server would not ask: nothing to compare FIFO with).
#[test]
fn ovdone_no_ring_no_cookie() {
    let _serial = serial();
    let h = port();
    let s = iocp::feed(h);
    assert_ne!(s, 0);
    assert_eq!(cookie_of(h), 0);
    close(h);
}

/// A remover blocked on the port wakes for a direct packet.
#[test]
fn ovdone_wakes_a_blocked_remover() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let _ = iocp::feed(h);
    let c = cookie_of(h);
    let t = std::thread::spawn(move || rm(h, Some(5_000)));
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert_eq!(iocp::ovdone_post(c, 42, 0, 0, 0), 0);
    assert_eq!(t.join().unwrap(), (0, 42));
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// Writers post direct packets while the "server" pushes into the ring and removers drain, 128-byte
/// lines shared with the port lock: every packet arrives exactly once, and each producer's
/// packets arrive in order (a remover takes them under the port's order, one remover here).
#[test]
fn ovdone_stress_no_lost_or_doubled_packet_and_per_producer_fifo() {
    let _serial = serial();
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    let c = cookie_of(h);
    const N: u64 = 20_000;
    const WRITERS: u64 = 3;
    let mut ws = Vec::new();
    for w in 0..WRITERS {
        ws.push(std::thread::spawn(move || {
            for i in 0..N {
                let key = ((w + 1) << 32) | i;
                let srv = iocp::ovdone_post(c, key, 0, 0, 0);
                if srv != 0 {
                    host::test_host::feed_post(srv, key);
                }
            }
        }));
    }
    let producer = std::thread::spawn(move || {
        for i in 0..N {
            host::test_host::feed_post(s, (9u64 << 32) | i);
            if i % 64 == 0 {
                std::thread::yield_now();
            }
        }
    });
    let total = (WRITERS + 1) * N;
    let mut seen = 0u64;
    let mut last = [None::<u64>; 10];
    while seen < total {
        let (st, key) = rm(h, Some(20_000));
        assert_eq!(st, 0, "timed out after {seen} of {total}");
        let (who, i) = ((key >> 32) as usize, key & 0xffff_ffff);
        if let Some(l) = last[who] {
            assert_eq!(i, l + 1, "producer {who} out of order");
        } else {
            assert_eq!(i, 0, "producer {who}");
        }
        last[who] = Some(i);
        seen += 1;
    }
    for w in ws {
        w.join().unwrap();
    }
    producer.join().unwrap();
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT, "nothing doubled");
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// S2: how often a wait takes the dispatcher lock. On local objects only, with no APC to come
/// first: once when satisfied, twice for a poll that finds nothing, three times when it blocks and
/// is granted (classify and try, enqueue, wake-up with the release), four when it times out (the
/// timeout is seen under one more). The counts are exact on purpose: a later refactor that changes
/// them, even one meant to be lock-neutral, updates them here and says why.
#[test]
fn local_waits_take_the_dispatcher_lock_few_times() {
    let _serial = serial();
    let takes = |f: &dyn Fn() -> u32| {
        let before = TAKES.with(|t| t.get());
        let r = f();
        (r, TAKES.with(|t| t.get()) - before)
    };
    let m = ev(true, true);
    let m2 = ev(true, true);
    let a = ev(false, false);
    assert_eq!(w(&[m], false, Some(0)), 0, "claims this thread's block");
    assert_eq!(takes(&|| w(&[m], false, Some(0))), (0, 1));
    assert_eq!(takes(&|| w(&[a, m], false, None)), (1, 1));
    assert_eq!(takes(&|| w(&[m, m2], true, None)), (0, 1));
    assert_eq!(takes(&|| w(&[a], false, Some(0))), (STATUS_TIMEOUT, 2));
    assert_eq!(takes(&|| w(&[a], false, Some(20))), (STATUS_TIMEOUT, 4));
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(ops::set_event(a), (Res::Done(0), 0));
    });
    assert_eq!(takes(&|| w(&[a], false, Some(5_000))), (0, 3));
    setter.join().unwrap();
    for h in [m, m2, a] {
        assert_eq!(close(h), 0);
    }
}
// ---- U4: in-process file completion posts, and the pool's ordered post ----

use crate::io::{bind, post};

/// A removal's (status, key, value).
fn rmv(h: u64, ms: Option<i64>) -> (u32, u64, u64) {
    let mut p = [iocp::Pkt::ZERO];
    match iocp::remove(h, &mut p, false, ms.map(|m| -m * 10_000)) {
        iocp::Removed::Done(st, _) => (st, p[0].key, p[0].value),
        iocp::Removed::Fwd(s) => (0xdead, s, 0),
    }
}

/// A ringed local port, its feed.
fn ringed_port() -> (u64, u64) {
    host::test_host::RING_ON.with(|r| r.set(true));
    let h = port();
    let s = iocp::feed(h);
    assert_ne!(s, 0);
    assert_ne!(cookie_of(h), 0, "ringed");
    (h, s)
}

fn ring_off(h: u64) {
    host::test_host::RING_ON.with(|r| r.set(false));
    close(h);
}

/// A fake file record key (the K2 mirror is left out, as in the pool's tests).
const UF: u64 = 0x7_0000_0400;

fn pin_port(h: u64) -> pin::Pin {
    pin::pin(h, |k| k == K_IOCP, status::MODIFY_STATE).expect("pinned")
}

#[test]
fn u4_post_local_when_ring_empty_and_fifo_with_set_io_completion() {
    let _serial = serial();
    let (h, _s) = ringed_port();
    bind::bind_key(UF, h, 0x55);
    let f0 = host::test_host::FETCHES.load(Ordering::Relaxed);
    for v in 1..=4u64 {
        assert!(post::post_key(UF, v, 0, v * 10), "queued here");
        assert_eq!(
            iocp::post(h, 0x66, 100 + v, 0, 0),
            Res::Done(STATUS_SUCCESS)
        );
    }
    for v in 1..=4u64 {
        assert_eq!(rmv(h, Some(0)), (0, 0x55, v));
        assert_eq!(rmv(h, Some(0)), (0, 0x66, 100 + v));
    }
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT);
    assert_eq!(
        host::test_host::FETCHES.load(Ordering::Relaxed),
        f0,
        "no request"
    );
    ring_off(h);
}

#[test]
fn u4_post_behind_ring_packets_goes_server() {
    let _serial = serial();
    let (h, s) = ringed_port();
    bind::bind_key(UF, h, 2);
    host::test_host::feed_post(s, 1);
    assert!(!post::post_key(UF, 0, 0, 0), "a ring packet is older");
    host::test_host::feed_post(s, 2);
    assert_eq!(rm(h, Some(0)), (0, 1));
    assert_eq!(rm(h, Some(0)), (0, 2));
    assert!(post::post_key(UF, 0, 0, 0), "empty again: here");
    assert_eq!(rm(h, Some(0)), (0, 2));
    ring_off(h);
}

#[test]
fn u4_post_with_spill_goes_server() {
    let _serial = serial();
    let (h, s) = ringed_port();
    bind::bind_key(UF, h, 9999);
    for k in 1..=300u64 {
        host::test_host::feed_post(s, k);
    }
    assert!(!post::post_key(UF, 0, 0, 0));
    host::test_host::feed_post(s, 9999);
    for k in 1..=300u64 {
        assert_eq!(rm(h, Some(1000)), (0, k));
    }
    assert_eq!(rm(h, Some(1000)), (0, 9999));
    ring_off(h);
}

#[test]
fn u4_post_after_promotion_goes_server() {
    let _serial = serial();
    let (h, _s) = ringed_port();
    bind::bind_key(UF, h, 3);
    assert!(promote(h).is_ok());
    assert!(!post::post_key(UF, 0, 0, 0), "promoted: the server's port");
    ring_off(h);
}

#[test]
fn u4_post_sealed_ring_goes_server() {
    let _serial = serial();
    let (h, s) = ringed_port();
    bind::bind_key(UF, h, 4);
    host::test_host::ring_seal(s);
    assert!(!post::post_key(UF, 0, 0, 0), "sealed");
    ring_off(h);
}

#[test]
fn u4_stale_file_and_port_records_fall_back() {
    let _serial = serial();
    let (h, _s) = ringed_port();
    bind::bind_key(UF, h, 5);
    // the same handle value with another generation is another handle
    assert!(
        !post::post_key(UF + (1 << 32), 0, 0, 0),
        "stale file generation"
    );
    assert!(post::post_key(UF, 0, 0, 0));
    assert_eq!(rm(h, Some(0)), (0, 5));
    // the port closed: no crash, the request goes (its packet is lost with the port, as in Wine)
    ring_off(h);
    assert!(!post::post_key(UF, 0, 0, 0), "port closed");
    // its handle value reused by another port: the generation tells them apart
    let mut others = Vec::new();
    let h2 = loop {
        let n = port();
        if n == h {
            break n;
        }
        others.push(n);
        close(n);
        assert!(
            others.len() < 2000,
            "the value comes back after REUSE_DISTANCE frees"
        );
    };
    host::test_host::RING_ON.with(|r| r.set(true));
    let _ = iocp::feed(h2);
    assert!(!post::post_key(UF, 0, 0, 0), "stale port generation");
    assert_eq!(rm(h2, Some(0)).0, STATUS_TIMEOUT, "nothing on the new port");
    ring_off(h2);
}

#[test]
fn u4_unbound_falls_back_and_dup_copies_the_record() {
    let _serial = serial();
    let (h, _s) = ringed_port();
    assert!(!post::post_key(UF + 8, 0, 0, 0), "no record");
    bind::bind_key(UF + 16, h, 6);
    bind::dup_key(UF + 16, UF + 24);
    assert_eq!(
        bind::bound(UF + 24).map(|b| b.key),
        Some(6),
        "the duplicate's copy"
    );
    assert!(post::post_key(UF + 24, 0, 0, 0));
    assert_eq!(rm(h, Some(0)), (0, 6));
    bind::dup_key(UF + 32, UF + 40);
    assert!(
        bind::bound(UF + 40).is_none(),
        "a duplicate of an unbound handle has none"
    );
    ring_off(h);
}

#[test]
fn u4_out_of_packet_slots_falls_back() {
    let _serial = serial();
    let (h, _s) = ringed_port();
    bind::bind_key(UF, h, 7);
    iocp::TEST_NO_SLOTS.store(true, Ordering::Relaxed);
    let r = post::post_key(UF, 0, 0, 0);
    iocp::TEST_NO_SLOTS.store(false, Ordering::Relaxed);
    assert!(!r);
    ring_off(h);
}

/// The pool's post (a worker: no server call) after a ring packet: the ring's packet first.
#[test]
fn u4_pool_post_after_a_ring_packet_keeps_fifo() {
    let _serial = serial();
    let (h, s) = ringed_port();
    let p = pin_port(h);
    assert!(pin::port_ordered(&p));
    host::test_host::feed_post(s, 1);
    let t = std::thread::spawn(move || pin::post(p, 2, 0, 0, 0));
    assert!(t.join().unwrap());
    host::test_host::feed_post(s, 3);
    assert_eq!(rm(h, Some(1000)), (0, 1));
    assert_eq!(rm(h, Some(1000)), (0, 2));
    assert_eq!(rm(h, Some(1000)), (0, 3));
    pin::unpin(p);
    pin::drain_deferred();
    ring_off(h);
}

/// Spill: the worker cannot fetch the feed's list, so its packet waits on the late list for exactly
/// the feed packets older than it; later posts of every kind stay behind it.
#[test]
fn u4_pool_post_behind_spill_waits_on_the_late_list() {
    let _serial = serial();
    let (h, s) = ringed_port();
    let c = cookie_of(h);
    bind::bind_key(UF, h, 0x900);
    let p = pin_port(h);
    for k in 1..=300u64 {
        host::test_host::feed_post(s, k);
    }
    let late0 = iocp::STAT_LATE.load(Ordering::Relaxed);
    assert!(pin::post(p, 0x800, 0, 0, 0));
    assert_eq!(iocp::STAT_LATE.load(Ordering::Relaxed), late0 + 1, "late");
    // a newer server packet, NtSetIoCompletion, U4 and ovdone: all behind the late one
    host::test_host::feed_post(s, 0x801);
    assert_eq!(iocp::post(h, 0x802, 0, 0, 0), Res::Done(STATUS_SUCCESS));
    assert!(
        !post::post_key(UF, 0, 0, 0),
        "a late packet waits: the server path"
    );
    host::test_host::feed_post(s, 0x900);
    let srv = iocp::ovdone_post(c, 0x901, 0, 0, 0);
    assert_eq!(srv, s);
    host::test_host::feed_post(s, 0x901);
    let mut got = Vec::new();
    while let (0, k) = rm(h, Some(200)) {
        got.push(k);
    }
    let mut want: Vec<u64> = (1..=300).collect();
    want.extend([0x800, 0x801, 0x900, 0x901]);
    // NtSetIoCompletion's packet is behind the late one, not behind the feed (its own rule)
    let at = got.iter().position(|&k| k == 0x802).expect("0x802");
    let late_at = got.iter().position(|&k| k == 0x800).expect("0x800");
    assert!(at > late_at, "{got:?}");
    got.remove(at);
    assert_eq!(got, want);
    pin::unpin(p);
    pin::drain_deferred();
    ring_off(h);
}

/// A late packet whose older feed packets never all come (the server took one back): it goes once
/// the feed is empty.
#[test]
fn u4_late_packet_goes_when_the_feed_runs_dry() {
    let _serial = serial();
    let (h, s) = ringed_port();
    let p = pin_port(h);
    for k in 1..=300u64 {
        host::test_host::feed_post(s, k);
    }
    assert!(pin::post(p, 0x800, 0, 0, 0));
    // the feed's list loses its last packet without this process seeing it
    let lost = host::test_host::feed_keys(s).len();
    assert!(lost > 0);
    let mut got = Vec::new();
    let mut dropped = false;
    loop {
        if !dropped && got.len() == 256 {
            assert!(host::test_host::feed_take_back(s).is_some());
            dropped = true;
        }
        match rm(h, Some(200)) {
            (0, k) => got.push(k),
            _ => break,
        }
    }
    assert_eq!(got.last(), Some(&0x800), "{got:?}");
    assert_eq!(got.len(), 300);
    pin::unpin(p);
    pin::drain_deferred();
    ring_off(h);
}

/// Promotion with a late packet left: it moves with the port's queue, nothing is lost.
#[test]
fn u4_late_packet_moves_with_a_promotion() {
    let _serial = serial();
    let (h, s) = ringed_port();
    let p = pin_port(h);
    for k in 1..=300u64 {
        host::test_host::feed_post(s, k);
    }
    assert!(pin::post(p, 0x800, 0, 0, 0));
    pin::unpin(p);
    pin::drain_deferred();
    assert!(promote(h).is_ok());
    let keys = host::test_host::feed_keys(s);
    assert_eq!(keys.len(), 301, "{keys:?}");
    assert!(keys.contains(&0x800));
    ring_off(h);
}

/// Producers mixing U4 posts (server fallback as C does it), pool posts and server packets, one
/// remover: nothing lost or doubled, each producer's packets in order.
#[test]
fn u4_stress_no_lost_or_doubled_per_producer_fifo() {
    let _serial = serial();
    let (h, s) = ringed_port();
    const N: u64 = 20_000;
    let mut ws = Vec::new();
    for w in 0..3u64 {
        ws.push(std::thread::spawn(move || {
            let f = UF + 0x1000 * (w + 1);
            for i in 0..N {
                let key = ((w + 1) << 32) | i;
                bind::bind_key(f, h, key);
                if !post::post_key(f, 0, 0, 0) {
                    host::test_host::feed_post(s, key);
                }
            }
        }));
    }
    for w in 3..5u64 {
        let p = pin_port(h);
        ws.push(std::thread::spawn(move || {
            for i in 0..N {
                assert!(pin::post(p, ((w + 1) << 32) | i, 0, 0, 0));
            }
            pin::unpin(p);
        }));
    }
    ws.push(std::thread::spawn(move || {
        for i in 0..N {
            host::test_host::feed_post(s, (9u64 << 32) | i);
            if i % 64 == 0 {
                std::thread::yield_now();
            }
        }
    }));
    let total = 6 * N;
    let mut seen = 0u64;
    let mut last = [None::<u64>; 10];
    while seen < total {
        let (st, key) = rm(h, Some(20_000));
        assert_eq!(st, 0, "timed out after {seen} of {total}");
        let (who, i) = ((key >> 32) as usize, key & 0xffff_ffff);
        match last[who] {
            Some(l) => assert_eq!(i, l + 1, "producer {who} out of order"),
            None => assert_eq!(i, 0, "producer {who}"),
        }
        last[who] = Some(i);
        seen += 1;
    }
    for w in ws {
        w.join().unwrap();
    }
    assert_eq!(rm(h, Some(0)).0, STATUS_TIMEOUT, "nothing doubled");
    pin::drain_deferred();
    ring_off(h);
}

/// Four removers: every packet exactly once.
#[test]
fn u4_stress_four_removers_exactly_once() {
    let _serial = serial();
    let (h, s) = ringed_port();
    const N: u64 = 10_000;
    let done = Arc::new(AtomicU64::new(0));
    let rms: Vec<_> = (0..4)
        .map(|_| {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut got = Vec::new();
                while done.load(Ordering::Acquire) < 3 * N {
                    if let (0, k) = rm(h, Some(50)) {
                        got.push(k);
                        done.fetch_add(1, Ordering::AcqRel);
                    }
                }
                got
            })
        })
        .collect();
    let p = pin_port(h);
    let a = std::thread::spawn(move || {
        for i in 0..N {
            bind::bind_key(UF, h, (1 << 32) | i);
            if !post::post_key(UF, 0, 0, 0) {
                host::test_host::feed_post(s, (1 << 32) | i);
            }
        }
    });
    let b = std::thread::spawn(move || {
        for i in 0..N {
            assert!(pin::post(p, (2 << 32) | i, 0, 0, 0));
        }
    });
    for i in 0..N {
        host::test_host::feed_post(s, (3 << 32) | i);
    }
    a.join().unwrap();
    b.join().unwrap();
    let mut all: Vec<u64> = rms.into_iter().flat_map(|t| t.join().unwrap()).collect();
    all.sort_unstable();
    let mut want: Vec<u64> = (1..=3u64)
        .flat_map(|w| (0..N).map(move |i| (w << 32) | i))
        .collect();
    want.sort_unstable();
    assert_eq!(all, want);
    pin::unpin(p);
    pin::drain_deferred();
    ring_off(h);
}

/// The IOSB is written with plain stores before the post: every remover sees it complete.
#[test]
fn u4_iosb_before_packet_litmus() {
    let _serial = serial();
    let (h, s) = ringed_port();
    const N: usize = 20_000;
    for threads in [2usize, 8] {
        let iosb: Arc<Vec<AtomicU64>> = Arc::new((0..N).map(|_| AtomicU64::new(0x103)).collect());
        let ws: Vec<_> = (0..threads)
            .map(|w| {
                let iosb = iosb.clone();
                std::thread::spawn(move || {
                    let f = UF + 0x10_0000 * (w as u64 + 1);
                    for i in (w..N).step_by(threads) {
                        iosb[i].store((i as u64) << 32, Ordering::Relaxed);
                        bind::bind_key(f, h, i as u64);
                        if !post::post_key(f, 0, 0, i as u64) {
                            host::test_host::feed_post(s, i as u64);
                        }
                    }
                })
            })
            .collect();
        for _ in 0..N {
            let (st, k) = rm(h, Some(20_000));
            assert_eq!(st, 0);
            let v = iosb[k as usize].load(Ordering::Relaxed);
            assert_eq!(v, k << 32, "packet {k} before its IOSB");
        }
        for w in ws {
            w.join().unwrap();
        }
    }
    ring_off(h);
}
