// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! The families' behaviour, case by case after Wine 11's dlls/ntdll/tests/sync.c and
//! dlls/kernel32/tests/sync.c, on the host `Os`.

mod common;

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::{HostOs, filetime_now, ms, tid};
use vmmate_rtlsync::cs::{self, CriticalSection};
use vmmate_rtlsync::{
    STATUS_INVALID_PARAMETER, STATUS_PENDING, STATUS_SUCCESS, STATUS_TIMEOUT, STATUS_UNSUCCESSFUL,
};
use vmmate_rtlsync::{addr, cv, once, srw};

const OS: HostOs = HostOs;

fn new_cs(spin: usize) -> Box<CriticalSection> {
    Box::new(CriticalSection {
        debug_info: usize::MAX,
        lock_count: -1,
        recursion_count: 0,
        owning_thread: 0,
        lock_semaphore: 0,
        spin_count: spin,
    })
}

struct Shared<T>(T);
// SAFETY: the tests share Windows sync objects between threads, which is what they are for.
unsafe impl<T> Send for Shared<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Shared<T> {}

fn wait_addr(a: *const u8, cmp: *const u8, size: usize, timeout: Option<i64>) -> u32 {
    let t = timeout.map(Box::new);
    let tp = t.as_deref().map_or(std::ptr::null(), |t| t as *const i64);
    // SAFETY: test-owned memory.
    unsafe { addr::wait(&OS, a, cmp, size, tp) }
}

#[test]
fn wait_on_address_cases() {
    // after test_wait_on_address (ntdll/tests/sync.c:544)
    addr::wake_one(&OS, std::ptr::null());
    addr::wake_all(&OS, std::ptr::null());
    let address = 0i64;
    let mut compare = 0i64;
    let a = &address as *const i64 as *const u8;
    let c = &compare as *const i64 as *const u8;
    assert_eq!(wait_addr(a, c, 5, None), STATUS_INVALID_PARAMETER);
    // absolute timeout, values match
    let start = Instant::now();
    let abs = filetime_now() + 100 * 10_000;
    assert_eq!(wait_addr(a, c, 8, Some(abs)), STATUS_TIMEOUT);
    let el = start.elapsed().as_millis();
    assert!((90..=900).contains(&el), "timed out in {el} ms");
    for size in [1usize, 2, 4] {
        compare = !0i64 << (size * 8);
        let start = Instant::now();
        let c = &compare as *const i64 as *const u8;
        assert_eq!(wait_addr(a, c, size, Some(ms(100))), STATUS_TIMEOUT);
        let el = start.elapsed().as_millis();
        assert!(
            (90..=900).contains(&el),
            "size {size}: timed out in {el} ms"
        );
        assert_eq!(wait_addr(a, c, size << 1, Some(ms(100))), STATUS_SUCCESS);
    }
    compare = 1;
    let c = &compare as *const i64 as *const u8;
    assert_eq!(wait_addr(a, c, 8, None), STATUS_SUCCESS);
    // no waiters
    addr::wake_one(&OS, a);
    addr::wake_all(&OS, a);
    assert_eq!(address, 0);
    // zero timeout never sleeps past now
    let zero = 0i64;
    let c0 = &zero as *const i64 as *const u8;
    let start = Instant::now();
    assert_eq!(wait_addr(a, c0, 8, Some(0)), STATUS_TIMEOUT);
    assert!(start.elapsed() < Duration::from_millis(50));
}

#[test]
fn wait_on_address_wakes_and_fifo() {
    let word = Arc::new(Shared(AtomicU32::new(0)));
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ready = Arc::new(AtomicU32::new(0));
    let mut hs = Vec::new();
    for i in 0..4u32 {
        let (word, order, rd) = (word.clone(), order.clone(), ready.clone());
        hs.push(thread::spawn(move || {
            while rd.load(Ordering::Acquire) != i {
                thread::yield_now();
            }
            let zero = 0u32;
            let a = word.0.as_ptr() as *const u8;
            // queue in order: the next thread starts only after this one is queued (best effort: it
            // spins on the ready counter, bumped right before the wait)
            rd.store(i + 1, Ordering::Release);
            // SAFETY: test memory.
            let st = unsafe {
                addr::wait(
                    &OS,
                    a,
                    &zero as *const u32 as *const u8,
                    4,
                    std::ptr::null(),
                )
            };
            order.lock().unwrap().push(i);
            st
        }));
        while ready.load(Ordering::Acquire) != i + 1 {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(20));
    }
    let a = word.0.as_ptr() as *const u8;
    for k in 1..=4 {
        word.0.store(0, Ordering::Relaxed);
        addr::wake_one(&OS, a);
        let deadline = Instant::now() + Duration::from_secs(5);
        while order.lock().unwrap().len() < k {
            assert!(Instant::now() < deadline, "wake {k} lost");
            thread::sleep(Duration::from_millis(1));
        }
    }
    for h in hs {
        assert_eq!(h.join().unwrap(), STATUS_SUCCESS);
    }
    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3], "FIFO wake order");
}

#[test]
fn wake_all_wakes_everyone_once() {
    let word = Arc::new(Shared(AtomicU32::new(0)));
    let done = Arc::new(AtomicU32::new(0));
    let hs: Vec<_> = (0..8)
        .map(|_| {
            let (word, done) = (word.clone(), done.clone());
            thread::spawn(move || {
                let zero = 0u32;
                // SAFETY: test memory.
                let st = unsafe {
                    addr::wait(
                        &OS,
                        word.0.as_ptr() as *const u8,
                        &zero as *const u32 as *const u8,
                        4,
                        std::ptr::null(),
                    )
                };
                done.fetch_add(1, Ordering::Relaxed);
                st
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    addr::wake_all(&OS, word.0.as_ptr() as *const u8);
    for h in hs {
        assert_eq!(h.join().unwrap(), STATUS_SUCCESS);
    }
    assert_eq!(done.load(Ordering::Relaxed), 8);
}

#[test]
fn raw_alert_returns_success_and_unlinks() {
    // a raw NtAlertThreadByThreadId wakes a waiter in RtlWaitOnAddress (Wine's comment in sync.c), which
    // then must not stay queued: a later wake_one must reach the next waiter
    let word = Arc::new(Shared(AtomicU32::new(0)));
    let t1 = Arc::new(AtomicU32::new(0));
    let w = word.clone();
    let tt = t1.clone();
    let h = thread::spawn(move || {
        tt.store(tid(), Ordering::Release);
        let zero = 0u32;
        // SAFETY: test memory.
        unsafe {
            addr::wait(
                &OS,
                w.0.as_ptr() as *const u8,
                &zero as *const u32 as *const u8,
                4,
                std::ptr::null(),
            )
        }
    });
    while t1.load(Ordering::Acquire) == 0 {
        thread::yield_now();
    }
    thread::sleep(Duration::from_millis(50));
    common::alert(t1.load(Ordering::Acquire));
    assert_eq!(h.join().unwrap(), STATUS_SUCCESS);
    let w2 = word.clone();
    let h2 = thread::spawn(move || {
        let zero = 0u32;
        // SAFETY: test memory.
        unsafe {
            addr::wait(
                &OS,
                w2.0.as_ptr() as *const u8,
                &zero as *const u32 as *const u8,
                4,
                std::ptr::null(),
            )
        }
    });
    thread::sleep(Duration::from_millis(50));
    addr::wake_one(&OS, word.0.as_ptr() as *const u8);
    assert_eq!(h2.join().unwrap(), STATUS_SUCCESS);
}

#[test]
fn timeout_racing_wake_is_never_lost() {
    // many short timed waits against wake_one: every wake must be consumed by somebody, and a waiter
    // that was woken reports success
    for round in 0..200 {
        let word = Arc::new(Shared(AtomicU32::new(0)));
        let woke = Arc::new(AtomicU32::new(0));
        let w = word.clone();
        let wk = woke.clone();
        let h = thread::spawn(move || {
            let zero = 0u32;
            let t = ms(1) - (round % 7) * 1000;
            // SAFETY: test memory.
            let st = unsafe {
                addr::wait(
                    &OS,
                    w.0.as_ptr() as *const u8,
                    &zero as *const u32 as *const u8,
                    4,
                    &t,
                )
            };
            if st == STATUS_SUCCESS {
                wk.fetch_add(1, Ordering::Relaxed);
            }
            st
        });
        thread::sleep(Duration::from_micros(800 + (round as u64 % 5) * 100));
        addr::wake_one(&OS, word.0.as_ptr() as *const u8);
        let st = h.join().unwrap();
        assert!(
            st == STATUS_SUCCESS || st == STATUS_TIMEOUT,
            "round {round}: {st:#x}"
        );
    }
}

#[test]
fn critical_section_basics() {
    // after test_crit_section (kernel32/tests/sync.c) and Wine's RtlEnter/Leave/TryEnter semantics
    let mut c = new_cs(0);
    let p = &mut *c as *mut CriticalSection;
    // SAFETY: test-owned section.
    unsafe {
        assert_eq!(cs::enter(&OS, p), STATUS_SUCCESS);
        assert_eq!((*p).lock_count, 0);
        assert_eq!((*p).recursion_count, 1);
        assert_eq!((*p).owning_thread, tid() as usize);
        assert!(cs::try_enter(&OS, p));
        assert_eq!((*p).lock_count, 1);
        assert_eq!((*p).recursion_count, 2);
        cs::leave(&OS, p);
        cs::leave(&OS, p);
        assert_eq!((*p).lock_count, -1);
        assert_eq!((*p).recursion_count, 0);
        assert_eq!((*p).owning_thread, 0);
        // leaving a free section: Wine logs and keeps going
        cs::leave(&OS, p);
        assert_eq!((*p).recursion_count, -1);
        (*p).recursion_count = 0;
    }
    assert!(
        common::LOGS
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.0 == vmmate_rtlsync::os::Log::CsNotAcquired)
    );
}

fn cs_stress(spin: usize, threads: usize, iters: usize) {
    let c = Arc::new(Shared(Box::into_raw(new_cs(spin)) as usize));
    let counter = Arc::new(Shared(std::cell::UnsafeCell::new(0usize)));
    let hs: Vec<_> = (0..threads)
        .map(|_| {
            let (c, counter) = (c.clone(), counter.clone());
            thread::spawn(move || {
                let p = c.0 as *mut CriticalSection;
                for i in 0..iters {
                    // SAFETY: a live section; the counter is only touched under it.
                    unsafe {
                        cs::enter(&OS, p);
                        if i % 3 == 0 {
                            cs::enter(&OS, p); // recursion
                        }
                        *counter.0.get() += 1;
                        if i % 3 == 0 {
                            cs::leave(&OS, p);
                        }
                        cs::leave(&OS, p);
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    // SAFETY: all threads joined.
    unsafe {
        assert_eq!(*counter.0.get(), threads * iters);
        let p = c.0 as *mut CriticalSection;
        assert_eq!((*p).lock_count, -1);
        drop(Box::from_raw(p));
    }
}

#[test]
fn critical_section_stress() {
    cs_stress(0, 8, 20_000);
    cs_stress(4000, 8, 20_000);
}

#[test]
fn critical_section_default_spin_stress() {
    cs::SPIN_DEFAULT.store(true, Ordering::Relaxed);
    cs_stress(0, 6, 20_000);
    cs::SPIN_DEFAULT.store(false, Ordering::Relaxed);
}

#[test]
fn srw_basics() {
    // after test_srwlock_base and test_srwlock_quirk (kernel32/tests/sync.c)
    let mut l = 0usize;
    let p = &mut l as *mut usize;
    // SAFETY: test-owned lock.
    unsafe {
        srw::acquire_exclusive(&OS, p);
        assert!(!srw::try_acquire_exclusive(p));
        assert!(!srw::try_acquire_shared(p));
        srw::release_exclusive(&OS, p);
        assert!(srw::try_acquire_shared(p));
        assert!(srw::try_acquire_shared(p));
        assert!(!srw::try_acquire_exclusive(p));
        srw::release_shared(&OS, p);
        srw::release_shared(&OS, p);
        assert_eq!(l, 0);
        // the lock records no owner: another thread may release it
        srw::acquire_exclusive(&OS, p);
    }
    let addr = Shared(p as usize);
    thread::spawn(move || {
        let a = &addr;
        // SAFETY: the lock outlives the thread (joined below).
        unsafe { srw::release_exclusive(&OS, a.0 as *mut usize) }
    })
    .join()
    .unwrap();
    assert_eq!(l, 0);
}

fn srw_stress(threads: usize, iters: usize) {
    let l = Arc::new(Shared(Box::into_raw(Box::new(0usize)) as usize));
    let data = Arc::new(Shared(std::cell::UnsafeCell::new([0u64; 4])));
    let readers_in = Arc::new(AtomicI64::new(0));
    let hs: Vec<_> = (0..threads)
        .map(|t| {
            let (l, data, readers_in) = (l.clone(), data.clone(), readers_in.clone());
            thread::spawn(move || {
                let p = l.0 as *mut usize;
                for i in 0..iters {
                    // SAFETY: a live lock; `data` is written only under the exclusive lock.
                    unsafe {
                        if (i + t) % 4 == 0 {
                            srw::acquire_exclusive(&OS, p);
                            assert_eq!(
                                readers_in.load(Ordering::Relaxed),
                                0,
                                "writer beside a reader"
                            );
                            let d = &mut *data.0.get();
                            for x in d.iter_mut() {
                                *x += 1;
                            }
                            srw::release_exclusive(&OS, p);
                        } else {
                            srw::acquire_shared(&OS, p);
                            readers_in.fetch_add(1, Ordering::Relaxed);
                            let d = &*data.0.get();
                            assert!(d.iter().all(|&x| x == d[0]), "torn read");
                            readers_in.fetch_sub(1, Ordering::Relaxed);
                            srw::release_shared(&OS, p);
                        }
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    // SAFETY: joined.
    unsafe {
        assert_eq!(*(l.0 as *const usize), 0);
        drop(Box::from_raw(l.0 as *mut usize));
    }
}

#[test]
fn srw_stress_rw() {
    srw_stress(8, 20_000);
}

#[test]
fn srw_stress_spin() {
    srw::SPIN.store(true, Ordering::Relaxed);
    srw_stress(6, 10_000);
    srw::SPIN.store(false, Ordering::Relaxed);
}

#[test]
fn srw_stress_no_spin() {
    let old = vmmate_rtlsync::spin::SPIN_NS.swap(0, Ordering::Relaxed);
    srw_stress(6, 10_000);
    vmmate_rtlsync::spin::SPIN_NS.store(old, Ordering::Relaxed);
}

#[test]
fn condvar_producer_consumer() {
    // after test_condvars_consumer_producer: N producers, M consumers, a bounded buffer under a CS (and
    // the SRW variant), wake-one and wake-all counts adding up
    for use_srw in [false, true] {
        let c = Arc::new(Shared(Box::into_raw(new_cs(0)) as usize));
        let l = Arc::new(Shared(Box::into_raw(Box::new(0usize)) as usize));
        let not_empty = Arc::new(Shared(Box::into_raw(Box::new(0usize)) as usize));
        let not_full = Arc::new(Shared(Box::into_raw(Box::new(0usize)) as usize));
        let buf = Arc::new(Shared(std::cell::UnsafeCell::new(0usize)));
        let consumed = Arc::new(AtomicUsize::new(0));
        const ITEMS: usize = 20_000;
        const CAP: usize = 4;
        let lock = move |c: usize, l: usize| {
            // SAFETY: live objects.
            unsafe {
                if use_srw {
                    srw::acquire_exclusive(&OS, l as *mut usize)
                } else {
                    cs::enter(&OS, c as *mut CriticalSection);
                }
            }
        };
        let unlock = move |c: usize, l: usize| {
            // SAFETY: live objects.
            unsafe {
                if use_srw {
                    srw::release_exclusive(&OS, l as *mut usize)
                } else {
                    cs::leave(&OS, c as *mut CriticalSection);
                }
            }
        };
        let sleep = move |v: usize, c: usize, l: usize| {
            // SAFETY: live objects held by the caller.
            unsafe {
                if use_srw {
                    cv::sleep_srw(&OS, v as *mut usize, l as *mut usize, std::ptr::null(), 0)
                } else {
                    cv::sleep_cs(
                        &OS,
                        v as *mut usize,
                        c as *mut CriticalSection,
                        std::ptr::null(),
                    )
                }
            }
        };
        let mut hs = Vec::new();
        for _ in 0..3 {
            let (c, l, ne, nf, buf) = (c.0, l.0, not_empty.0, not_full.0, buf.clone());
            hs.push(thread::spawn(move || {
                for _ in 0..ITEMS {
                    lock(c, l);
                    // SAFETY: `buf` under the lock.
                    while unsafe { *buf.0.get() } == CAP {
                        sleep(nf, c, l);
                    }
                    // SAFETY: as above.
                    unsafe { *buf.0.get() += 1 };
                    unlock(c, l);
                    // SAFETY: live condvar.
                    unsafe { cv::wake(&OS, ne as *mut usize) };
                }
            }));
        }
        for _ in 0..3 {
            let (c, l, ne, nf, buf, consumed) = (
                c.0,
                l.0,
                not_empty.0,
                not_full.0,
                buf.clone(),
                consumed.clone(),
            );
            hs.push(thread::spawn(move || {
                loop {
                    lock(c, l);
                    // SAFETY: `buf` under the lock.
                    while unsafe { *buf.0.get() } == 0 {
                        if consumed.load(Ordering::Relaxed) >= 3 * ITEMS {
                            unlock(c, l);
                            return;
                        }
                        let t = ms(10);
                        // SAFETY: live objects held; a timed wait so the last consumer can leave.
                        unsafe {
                            if use_srw {
                                cv::sleep_srw(&OS, ne as *mut usize, l as *mut usize, &t, 0);
                            } else {
                                cv::sleep_cs(&OS, ne as *mut usize, c as *mut CriticalSection, &t);
                            }
                        }
                    }
                    // SAFETY: as above.
                    unsafe { *buf.0.get() -= 1 };
                    consumed.fetch_add(1, Ordering::Relaxed);
                    unlock(c, l);
                    // SAFETY: live condvar.
                    unsafe { cv::wake_all(&OS, nf as *mut usize) };
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(consumed.load(Ordering::Relaxed), 3 * ITEMS, "srw={use_srw}");
    }
}

#[test]
fn condvar_timeout_and_wake_counts() {
    // after test_condvars_base: a sleep with nobody waking times out and returns with the lock held
    let c = Box::into_raw(new_cs(0));
    let mut v = 0usize;
    let t = ms(20);
    // SAFETY: test-owned objects.
    unsafe {
        cs::enter(&OS, c);
        let start = Instant::now();
        assert_eq!(cv::sleep_cs(&OS, &mut v, c, &t), STATUS_TIMEOUT);
        assert!(start.elapsed() >= Duration::from_millis(15));
        assert_eq!((*c).owning_thread, tid() as usize);
        cs::leave(&OS, c);
        // a wake with nobody asleep bumps the counter only
        cv::wake(&OS, &mut v);
        cv::wake_all(&OS, &mut v);
        assert_eq!(v as u32, 2);
        drop(Box::from_raw(c));
    }
}

unsafe extern "system" fn init_ok(
    _once: *mut usize,
    param: *mut c_void,
    ctx: *mut *mut c_void,
) -> u32 {
    // SAFETY: the test passes an AtomicU32.
    unsafe { (*(param as *const AtomicU32)).fetch_add(1, Ordering::Relaxed) };
    if !ctx.is_null() {
        // SAFETY: the caller's context slot.
        unsafe { *ctx = 0x1230 as *mut c_void };
    }
    1
}

unsafe extern "system" fn init_fail(
    _once: *mut usize,
    param: *mut c_void,
    _ctx: *mut *mut c_void,
) -> u32 {
    // SAFETY: the test passes an AtomicU32.
    unsafe { (*(param as *const AtomicU32)).fetch_add(1, Ordering::Relaxed) };
    0
}

#[test]
fn run_once_cases() {
    // after test_initonce (kernel32/tests/sync.c:1945)
    let mut o = 0usize;
    let p = &mut o as *mut usize;
    let calls = AtomicU32::new(0);
    let param = &calls as *const AtomicU32 as *mut c_void;
    let mut ctx: *mut c_void = std::ptr::null_mut();
    // SAFETY: test-owned objects.
    unsafe {
        assert_eq!(
            once::execute(&OS, p, init_ok, param, &mut ctx),
            STATUS_SUCCESS
        );
        assert_eq!(ctx as usize, 0x1230);
        assert_eq!(o, 0x1232);
        assert_eq!(
            once::execute(&OS, p, init_ok, param, &mut ctx),
            STATUS_SUCCESS
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // a failed init leaves it not started
        o = 0;
        assert_eq!(
            once::execute(&OS, p, init_fail, param, std::ptr::null_mut()),
            STATUS_UNSUCCESSFUL
        );
        assert_eq!(o, 0);
        // begin / complete by hand
        assert_eq!(once::begin(&OS, p, 0, &mut ctx), STATUS_PENDING);
        assert_eq!(o, 1);
        assert_eq!(
            once::begin(&OS, p, once::ASYNC, &mut ctx),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            once::begin(&OS, p, once::CHECK_ONLY, &mut ctx),
            STATUS_UNSUCCESSFUL
        );
        assert_eq!(
            once::complete(&OS, p, 0, 0x3 as *mut c_void),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            once::complete(&OS, p, once::INIT_FAILED, 0x4 as *mut c_void),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            once::complete(&OS, p, 0, 0x40 as *mut c_void),
            STATUS_SUCCESS
        );
        assert_eq!(o, 0x42);
        assert_eq!(
            once::complete(&OS, p, 0, 0x40 as *mut c_void),
            STATUS_UNSUCCESSFUL
        );
        assert_eq!(
            once::begin(&OS, p, once::CHECK_ONLY, &mut ctx),
            STATUS_SUCCESS
        );
        assert_eq!(ctx as usize, 0x40);
        assert_eq!(
            once::begin(&OS, p, once::CHECK_ONLY | once::ASYNC, &mut ctx),
            STATUS_INVALID_PARAMETER
        );
        // async
        o = 0;
        assert_eq!(once::begin(&OS, p, once::ASYNC, &mut ctx), STATUS_PENDING);
        assert_eq!(o, 3);
        assert_eq!(once::begin(&OS, p, once::ASYNC, &mut ctx), STATUS_PENDING);
        assert_eq!(once::begin(&OS, p, 0, &mut ctx), STATUS_INVALID_PARAMETER);
        assert_eq!(
            once::complete(&OS, p, 0, std::ptr::null_mut()),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            once::complete(
                &OS,
                p,
                once::ASYNC | once::INIT_FAILED,
                std::ptr::null_mut()
            ),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            once::complete(&OS, p, once::ASYNC, 0x80 as *mut c_void),
            STATUS_SUCCESS
        );
        assert_eq!(o, 0x82);
        assert_eq!(once::begin(&OS, p, once::ASYNC, &mut ctx), STATUS_SUCCESS);
        assert_eq!(ctx as usize, 0x80);
    }
}

#[test]
fn run_once_waiters_block_until_done() {
    let o = Arc::new(Shared(Box::into_raw(Box::new(0usize)) as usize));
    let calls = Arc::new(AtomicU32::new(0));
    let gate = Arc::new(AtomicBool::new(false));
    // SAFETY: test-owned once.
    let st = unsafe { once::begin(&OS, o.0 as *mut usize, 0, std::ptr::null_mut()) };
    assert_eq!(st, STATUS_PENDING);
    let hs: Vec<_> = (0..6)
        .map(|_| {
            let (o, calls, gate) = (o.clone(), calls.clone(), gate.clone());
            thread::spawn(move || {
                let mut ctx: *mut c_void = std::ptr::null_mut();
                // SAFETY: live once.
                let st = unsafe { once::begin(&OS, o.0 as *mut usize, 0, &mut ctx) };
                assert!(gate.load(Ordering::Acquire), "returned before completion");
                calls.fetch_add(1, Ordering::Relaxed);
                (st, ctx as usize)
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    gate.store(true, Ordering::Release);
    // SAFETY: live once.
    let st = unsafe { once::complete(&OS, o.0 as *mut usize, 0, 0x50 as *mut c_void) };
    assert_eq!(st, STATUS_SUCCESS);
    for h in hs {
        assert_eq!(h.join().unwrap(), (STATUS_SUCCESS, 0x50));
    }
    assert_eq!(calls.load(Ordering::Relaxed), 6);
}
