//! End-to-end check: `fault::handler` drops its `SignalGuard` before chaining
//! to a previous handler (L1), so if that chained handler takes and drops the `Jit` lock while a
//! retired cache is pending, `Jit::reclaim` must still skip reclamation because the thread's `sp`
//! lies on its alternate signal stack (both our mapped `ThreadBlock::alt` stack and a Wine-shaped
//! stack using the `sigaltstack` fallback). Once the handler returns off the alternate stack, the
//! very next unlock outside signal context reclaims the pending cache.
//!
//! Its own test binary: `prev_handler` must be installed for `SIGFPE`/`SIGSEGV` before
//! `fault::install_fp`, `fault::install_guest_faults`, and `SharedJit::new`.

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use vmmate_x86::jit::{
    ALT_STACK_MIN, Config, RECLAIMED, SharedJit, alt_stack, fault, in_signal_handler_now,
    make_signals_ready, quiet_hold, reclaim_soon, replace_cache_now, signal_guard_depth_now,
    signals_ready, units_now,
};

static TARGET_JIT: AtomicPtr<SharedJit> = AtomicPtr::new(std::ptr::null_mut());
static HANDLER_CALLS: AtomicU32 = AtomicU32::new(0);
static HANDLER_SAW_GUARD: AtomicBool = AtomicBool::new(false);
static HANDLER_SAW_IN_HANDLER: AtomicU32 = AtomicU32::new(0);
static HANDLER_RECLAIMED_AFTER_DROP: AtomicU64 = AtomicU64::new(0);

extern "C" fn prev_handler(
    _sig: libc::c_int,
    _info: *mut libc::siginfo_t,
    _ctx: *mut libc::c_void,
) {
    if signal_guard_depth_now() {
        HANDLER_SAW_GUARD.store(true, Ordering::Relaxed);
    }
    if in_signal_handler_now() {
        HANDLER_SAW_IN_HANDLER.fetch_add(1, Ordering::Relaxed);
    }
    let p = TARGET_JIT.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: `TARGET_JIT` points to a live `SharedJit` for the duration of this signal, this
        // thread is already `signals_ready()`, and this thread does not hold the `Jit` lock.
        let j = unsafe { &*p };
        let mut g = j.lock();
        reclaim_soon(&mut g);
        drop(g);
        HANDLER_RECLAIMED_AFTER_DROP.store(RECLAIMED.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    HANDLER_CALLS.fetch_add(1, Ordering::Relaxed);
}

fn check_chained_reclaim_skipped(j: &SharedJit, sig: libc::c_int, label: &str) {
    // Retire one cache while held by `QuietHold`, then release the hold without taking the Jit
    // lock again so the cache is immediately eligible for reclamation on the next unlock.
    let hold = quiet_hold(&mut j.lock(), 0);
    replace_cache_now(&mut j.lock());
    assert_eq!(
        units_now(&j.lock()).1,
        1,
        "{label}: retired cache should stay pinned while QuietHold is alive"
    );
    drop(hold);

    let reclaimed0 = RECLAIMED.load(Ordering::Relaxed);
    let calls0 = HANDLER_CALLS.load(Ordering::Relaxed);
    let seen0 = HANDLER_SAW_IN_HANDLER.load(Ordering::Relaxed);

    TARGET_JIT.store(j as *const SharedJit as *mut SharedJit, Ordering::Release);
    // SAFETY: `sig` is handled by `fault::handler` -> `prev_handler` and returns.
    unsafe {
        assert_eq!(libc::pthread_kill(libc::pthread_self(), sig), 0);
    }
    TARGET_JIT.store(std::ptr::null_mut(), Ordering::Release);

    assert_eq!(
        HANDLER_CALLS.load(Ordering::Relaxed),
        calls0 + 1,
        "{label}: chained handler did not run"
    );
    assert!(
        !HANDLER_SAW_GUARD.load(Ordering::Relaxed),
        "{label}: SignalGuard was still active inside the chained handler"
    );
    assert_eq!(
        HANDLER_RECLAIMED_AFTER_DROP.load(Ordering::Relaxed),
        reclaimed0,
        "{label}: Jit::reclaim ran inside the chained signal handler"
    );
    assert_eq!(
        RECLAIMED.load(Ordering::Relaxed),
        reclaimed0,
        "{label}: RECLAIMED changed during the chained signal handler"
    );
    assert_eq!(
        HANDLER_SAW_IN_HANDLER.load(Ordering::Relaxed),
        seen0 + 1,
        "{label}: in_signal_handler_now() was false inside the chained handler"
    );
    assert!(!signal_guard_depth_now());
    assert!(!in_signal_handler_now());

    // The skipped look left `reclaim_seen` armed, so the very next unlock outside signal context
    // observes 1 retired cache on entry and reclaims it on drop.
    let retired_before_outer_unlock = units_now(&j.lock()).1;
    assert_eq!(
        retired_before_outer_unlock, 1,
        "{label}: retired cache was already gone before the outer unlock"
    );
    assert_eq!(
        RECLAIMED.load(Ordering::Relaxed),
        reclaimed0 + 1,
        "{label}: outer unlock outside signal context did not reclaim the pending cache"
    );
    assert_eq!(
        units_now(&j.lock()).1,
        0,
        "{label}: retired cache remained after the outer unlock"
    );
}

#[test]
fn chained_handler_unlock_skips_reclaim_until_outside_signal() {
    // SAFETY: plain sigaction setup for SIGFPE and SIGSEGV before installing fault::handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = prev_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGFPE, &sa, std::ptr::null_mut()), 0);
        assert_eq!(libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut()), 0);
    }
    fault::install_fp();
    fault::install_guest_faults();

    let j = SharedJit::new(Config {
        cache_reclaim: true,
        ..Config::default()
    });
    assert!(j.lock().config().cache_reclaim);

    // 1. Thread running on our own mapped alt stack (`ThreadBlock::alt`, no-syscall fast path).
    {
        let j = j.clone();
        std::thread::spawn(move || {
            // SAFETY: turn off std's alt stack so make_signals_ready installs our own.
            unsafe {
                let off = libc::stack_t {
                    ss_sp: std::ptr::null_mut(),
                    ss_flags: libc::SS_DISABLE,
                    ss_size: ALT_STACK_MIN,
                };
                assert_eq!(libc::sigaltstack(&off, std::ptr::null_mut()), 0);
            }
            make_signals_ready(|| {});
            assert!(signals_ready());
            assert!(alt_stack().is_some());
            check_chained_reclaim_skipped(&j, libc::SIGFPE, "our-alt-stack SIGFPE");
            check_chained_reclaim_skipped(&j, libc::SIGSEGV, "our-alt-stack SIGSEGV");
        })
        .join()
        .expect("our-alt-stack thread");
    }

    // 2. Thread running on a Wine-shaped alt stack (`ThreadBlock::alt == (0, 0)`, query-only
    //    `sigaltstack(NULL, &cur)` fallback).
    {
        let j = j.clone();
        std::thread::spawn(move || {
            // SAFETY: own mapping installed as a Wine-shaped alt stack, disabled and unmapped before exit.
            unsafe {
                let len = 0x2_0000;
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                let block = (p as usize + 0xffff) & !0xffff;
                let wine = libc::stack_t {
                    ss_sp: (block + 0x3800) as *mut libc::c_void,
                    ss_flags: 0,
                    ss_size: 0x1_0000 - 0x3800,
                };
                assert_eq!(libc::sigaltstack(&wine, std::ptr::null_mut()), 0);
                make_signals_ready(|| {});
                assert!(signals_ready());
                assert_eq!(alt_stack(), None);
                check_chained_reclaim_skipped(&j, libc::SIGFPE, "wine-alt-stack SIGFPE");
                check_chained_reclaim_skipped(&j, libc::SIGSEGV, "wine-alt-stack SIGSEGV");
                let off = libc::stack_t {
                    ss_sp: std::ptr::null_mut(),
                    ss_flags: libc::SS_DISABLE,
                    ss_size: ALT_STACK_MIN,
                };
                assert_eq!(libc::sigaltstack(&off, std::ptr::null_mut()), 0);
                libc::munmap(p, len);
            }
        })
        .join()
        .expect("wine-alt-stack thread");
    }
}
