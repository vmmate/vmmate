//! `fault::handler` must drop its `SignalGuard` before chaining to a previously installed handler:
//! if the previous handler leaves by `siglongjmp`, `Drop` never runs, and
//! holding the guard across `chain()` would leave `in_handler` non-zero (disabling `Jit::reclaim`
//! on that thread forever). Checking `signal_guard_depth_now()` inside the chained handler itself
//! verifies that the guard is already dropped before the previous handler begins, on both ready
//! and unready threads.
//!
//! At the same time, `in_signal_handler_now()` must still return true inside the chained handler
//! while the thread is executing on its alternate signal stack, so a
//! `Jit` unlock inside the chained handler or Wine continuation cannot reclaim in signal context;
//! once the handler returns off the alternate stack, `in_signal_handler_now()` is false again.
//!
//! Its own test binary: the previous `SIGFPE`/`SIGSEGV` handlers must be installed before
//! `fault::install_fp` and `fault::install_guest_faults`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static CHAINED_CALLS: AtomicU32 = AtomicU32::new(0);
static CHAINED_SAW_GUARD: AtomicBool = AtomicBool::new(false);
static CHAINED_SAW_IN_HANDLER: AtomicU32 = AtomicU32::new(0);

extern "C" fn prev_handler(
    _sig: libc::c_int,
    _info: *mut libc::siginfo_t,
    _ctx: *mut libc::c_void,
) {
    if vmmate_x86::jit::signal_guard_depth_now() {
        CHAINED_SAW_GUARD.store(true, Ordering::Relaxed);
    }
    if vmmate_x86::jit::in_signal_handler_now() {
        CHAINED_SAW_IN_HANDLER.fetch_add(1, Ordering::Relaxed);
    }
    CHAINED_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[test]
fn fault_handler_drops_signal_guard_before_chaining() {
    // SAFETY: plain sigaction setup for SIGFPE and SIGSEGV before installing fault::handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = prev_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGFPE, &sa, std::ptr::null_mut()), 0);
        assert_eq!(libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut()), 0);
    }
    vmmate_x86::jit::fault::install_fp();
    vmmate_x86::jit::fault::install_guest_faults();

    // Ready thread (default alt stack: std's 128 KiB on macOS -> sigaltstack fallback; ours on
    // Linux): test both the early SIGFPE chain and the fallthrough SIGSEGV chain in fault::handler.
    vmmate_x86::jit::make_signals_ready(|| {});
    assert!(vmmate_x86::jit::signals_ready());
    assert!(!vmmate_x86::jit::signal_guard_depth_now());
    assert!(!vmmate_x86::jit::in_signal_handler_now());

    // SAFETY: SIGFPE and SIGSEGV are handled by fault::handler -> prev_handler and return.
    unsafe {
        assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGFPE), 0);
        assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGSEGV), 0);
    }
    assert_eq!(CHAINED_CALLS.load(Ordering::Relaxed), 2);
    assert!(
        !CHAINED_SAW_GUARD.load(Ordering::Relaxed),
        "SignalGuard was still active inside the chained handler on a ready thread"
    );
    assert_eq!(
        CHAINED_SAW_IN_HANDLER.load(Ordering::Relaxed),
        2,
        "in_signal_handler_now() must stay true inside the chained handler via alt-stack sp backstop"
    );
    assert!(!vmmate_x86::jit::signal_guard_depth_now());
    assert!(!vmmate_x86::jit::in_signal_handler_now());

    // Ready thread running on OUR own mapped alt stack (`ThreadBlock::alt`, no-syscall sp range
    // check): disable std's pre-installed alt stack before `make_signals_ready` so
    // `install_alt_stack` installs ours on macOS as well as Linux.
    std::thread::spawn(|| {
        // SAFETY: turning off this fresh thread's alt stack outside signal context so
        // make_signals_ready installs our own ALT_STACK_MIN stack.
        unsafe {
            let off = libc::stack_t {
                ss_sp: std::ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: vmmate_x86::jit::ALT_STACK_MIN,
            };
            assert_eq!(libc::sigaltstack(&off, std::ptr::null_mut()), 0);
        }
        vmmate_x86::jit::make_signals_ready(|| {});
        assert!(vmmate_x86::jit::signals_ready());
        assert!(
            vmmate_x86::jit::alt_stack().is_some(),
            "expected install_alt_stack to install our own alt stack"
        );
        assert!(!vmmate_x86::jit::signal_guard_depth_now());
        assert!(!vmmate_x86::jit::in_signal_handler_now());
        // SAFETY: as above.
        unsafe {
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGFPE), 0);
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGSEGV), 0);
        }
        assert!(!vmmate_x86::jit::signal_guard_depth_now());
        assert!(!vmmate_x86::jit::in_signal_handler_now());
    })
    .join()
    .expect("our-alt-stack thread");

    assert_eq!(CHAINED_CALLS.load(Ordering::Relaxed), 4);
    assert!(
        !CHAINED_SAW_GUARD.load(Ordering::Relaxed),
        "SignalGuard was still active inside the chained handler on our alt stack"
    );
    assert_eq!(
        CHAINED_SAW_IN_HANDLER.load(Ordering::Relaxed),
        4,
        "in_signal_handler_now() must be true inside the chained handler on our alt stack"
    );

    // Ready thread running on a Wine-shaped alt stack (`ThreadBlock::alt == (0, 0)`, exercises
    // the query-only `sigaltstack(NULL, &cur)` fallback).
    std::thread::spawn(|| {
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
            vmmate_x86::jit::make_signals_ready(|| {});
            assert!(vmmate_x86::jit::signals_ready());
            assert_eq!(vmmate_x86::jit::alt_stack(), None);
            assert!(!vmmate_x86::jit::signal_guard_depth_now());
            assert!(!vmmate_x86::jit::in_signal_handler_now());
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGFPE), 0);
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGSEGV), 0);
            assert!(!vmmate_x86::jit::signal_guard_depth_now());
            assert!(!vmmate_x86::jit::in_signal_handler_now());
            let off = libc::stack_t {
                ss_sp: std::ptr::null_mut(),
                ss_flags: libc::SS_DISABLE,
                ss_size: vmmate_x86::jit::ALT_STACK_MIN,
            };
            assert_eq!(libc::sigaltstack(&off, std::ptr::null_mut()), 0);
            libc::munmap(p, len);
        }
    })
    .join()
    .expect("wine-alt-stack thread");

    assert_eq!(CHAINED_CALLS.load(Ordering::Relaxed), 6);
    assert!(
        !CHAINED_SAW_GUARD.load(Ordering::Relaxed),
        "SignalGuard was still active inside the chained handler on a Wine-shaped alt stack"
    );
    assert_eq!(
        CHAINED_SAW_IN_HANDLER.load(Ordering::Relaxed),
        6,
        "in_signal_handler_now() must be true inside the chained handler on a Wine-shaped alt stack"
    );

    // Unready thread (no ThreadBlock): SignalGuard uses the unready table, must still drop
    // before chaining, must not allocate a ThreadBlock in signal context, and still trips the
    // sigaltstack fallback while on std's alt stack.
    std::thread::spawn(|| {
        assert!(!vmmate_x86::jit::signals_ready());
        assert!(!vmmate_x86::jit::signal_guard_depth_now());
        assert!(!vmmate_x86::jit::in_signal_handler_now());
        // SAFETY: as above.
        unsafe {
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGFPE), 0);
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGSEGV), 0);
        }
        assert!(!vmmate_x86::jit::signals_ready());
        assert!(!vmmate_x86::jit::signal_guard_depth_now());
        assert!(!vmmate_x86::jit::in_signal_handler_now());
    })
    .join()
    .expect("unready thread");

    assert_eq!(CHAINED_CALLS.load(Ordering::Relaxed), 8);
    assert!(
        !CHAINED_SAW_GUARD.load(Ordering::Relaxed),
        "SignalGuard was still active inside the chained handler on an unready thread"
    );
    assert_eq!(
        CHAINED_SAW_IN_HANDLER.load(Ordering::Relaxed),
        8,
        "in_signal_handler_now() must be true inside the chained handler on an unready thread"
    );
}
