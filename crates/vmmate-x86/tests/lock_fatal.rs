//! A fatal host signal arriving while a thread holds `SharedJit`'s translation lock ends the
//! process with one stderr line and the default signal action instead of returning 0 to Wine's
//! exception path (which would leave the lock held forever and hang the process).
//!
//! Each case runs in a child process (re-exec of this test binary with an environment variable)
//! because it installs process-wide signal handlers and terminates on the signal.

#![cfg(all(target_arch = "aarch64", feature = "test-hooks"))]

use std::os::unix::process::ExitStatusExt as _;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use vmmate_x86::jit::{Config, DeferSignals, SharedJit, fault, holds_translation_lock};

const CHILD_CASE: &str = "VMMATE_TEST_LOCK_FATAL_CASE";

static RECORD_CALLS: AtomicU32 = AtomicU32::new(0);
static RECORD_RET: AtomicI32 = AtomicI32::new(-1);

fn install_handler(
    sig: libc::c_int,
    handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void),
) {
    // SAFETY: installing a test-local signal handler inside the child process.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(sig, &sa, std::ptr::null_mut()), 0);
    }
}

/// Mimics Wine's SIGILL/SIGTRAP handler: asks `wine_hook` stage 0. If the hook returns 1,
/// returns without modifying the context so `SIG_DFL` terminates the process; if it returns 0,
/// exits immediately instead of re-executing the faulting instruction in a loop.
extern "C" fn wine_stage0_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // SAFETY: kernel-provided siginfo and ucontext for this thread.
    let handled =
        unsafe { fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 0) };
    if handled == 0 {
        // SAFETY: `_exit(2)` is async-signal-safe.
        unsafe { libc::_exit(42) };
    }
}

/// Mimics Wine's SIGSEGV/SIGBUS handler for an unresolved fault: asks `wine_hook` stage 0, then
/// stage 1. Returns without modifying the context when handled, else exits with 42.
extern "C" fn wine_stage1_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // SAFETY: kernel-provided siginfo and ucontext for this thread.
    let r0 = unsafe { fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 0) };
    if r0 != 0 {
        // SAFETY: stage 0 should not resolve an unmapped read; `_exit(2)` is async-signal-safe.
        unsafe { libc::_exit(43) };
    }
    // SAFETY: kernel-provided siginfo and ucontext for this thread.
    let r1 = unsafe { fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 1) };
    if r1 == 0 {
        // SAFETY: `_exit(2)` is async-signal-safe.
        unsafe { libc::_exit(42) };
    }
}

/// Records `wine_hook`'s return value for signals delivered by `pthread_kill` (returning cleanly
/// after the handler so the child can inspect the result).
extern "C" fn recording_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // SAFETY: kernel-provided siginfo and ucontext for this thread.
    let r = unsafe {
        if sig == libc::SIGSEGV || sig == libc::SIGBUS {
            let r0 = fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 0);
            let r1 = fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 1);
            if r0 != 0 { r0 } else { r1 }
        } else {
            fault::wine_hook_for_tests(sig, info.cast(), ctx, std::ptr::null_mut(), 0)
        }
    };
    RECORD_RET.store(r, Ordering::SeqCst);
    RECORD_CALLS.fetch_add(1, Ordering::SeqCst);
}

fn send_and_expect_declined(sig: libc::c_int) {
    let before = RECORD_CALLS.load(Ordering::SeqCst);
    RECORD_RET.store(-1, Ordering::SeqCst);
    // SAFETY: sends `sig` to the calling thread, caught by `recording_handler`.
    assert_eq!(unsafe { libc::pthread_kill(libc::pthread_self(), sig) }, 0);
    assert_eq!(RECORD_CALLS.load(Ordering::SeqCst), before + 1);
    assert_eq!(
        RECORD_RET.load(Ordering::SeqCst),
        0,
        "wine_hook must return 0 for signal {sig}"
    );
}

fn run_child(case: &str) {
    vmmate_x86::testkit::quiet_crash_reports();
    fault::init_lock_fatal();
    match case {
        "sigtrap" => {
            install_handler(libc::SIGTRAP, wine_stage0_handler);
            let j = SharedJit::new(Config::default());
            let _g = j.lock();
            assert!(holds_translation_lock());
            // SAFETY: deliberate trap instruction to trigger a real SIGTRAP under the lock.
            unsafe { std::arch::asm!("brk #0", options(nomem, nostack)) };
            std::process::exit(99);
        }
        "sigill" => {
            install_handler(libc::SIGILL, wine_stage0_handler);
            let j = SharedJit::new(Config::default());
            let _g = j.lock();
            assert!(holds_translation_lock());
            // SAFETY: deliberate undefined instruction to trigger a real SIGILL under the lock.
            unsafe { std::arch::asm!("udf #0", options(nomem, nostack)) };
            std::process::exit(99);
        }
        "sigsegv" => {
            install_handler(libc::SIGSEGV, wine_stage1_handler);
            let j = SharedJit::new(Config::default());
            // SAFETY: mapping and immediately unmapping a page gives an unmapped address whose
            // read raises a real SIGSEGV on both macOS and Linux.
            let bad = unsafe {
                let ps = libc::sysconf(libc::_SC_PAGESIZE) as usize;
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    ps,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                assert_eq!(libc::munmap(p, ps), 0);
                p as u64
            };
            let _g = j.lock();
            assert!(holds_translation_lock());
            let v: u64;
            // SAFETY: deliberate load from the unmapped page above to trigger a real SIGSEGV.
            unsafe {
                std::arch::asm!(
                    "ldr {v}, [{p}]",
                    v = out(reg) v,
                    p = in(reg) bad,
                    options(nostack),
                );
            }
            std::hint::black_box(v);
            std::process::exit(99);
        }
        "declined" => {
            install_handler(libc::SIGTRAP, recording_handler);
            install_handler(libc::SIGILL, recording_handler);
            install_handler(libc::SIGSEGV, recording_handler);
            let j = SharedJit::new(Config::default());

            // 1. Without the lock: wine_hook returns 0.
            assert!(!holds_translation_lock());
            send_and_expect_declined(libc::SIGTRAP);
            send_and_expect_declined(libc::SIGILL);
            send_and_expect_declined(libc::SIGSEGV);

            // 2. With DeferSignals alone: must not count as holding the translation lock.
            {
                let _defer = DeferSignals::new();
                assert!(!holds_translation_lock());
                send_and_expect_declined(libc::SIGTRAP);
                send_and_expect_declined(libc::SIGILL);
                send_and_expect_declined(libc::SIGSEGV);
            }

            // 3. After the JitGuard is dropped: no longer counts as holding the lock.
            {
                let g = j.lock();
                assert!(holds_translation_lock());
                drop(g);
            }
            assert!(!holds_translation_lock());
            send_and_expect_declined(libc::SIGTRAP);
            send_and_expect_declined(libc::SIGILL);
            send_and_expect_declined(libc::SIGSEGV);
        }
        "off_switch" => {
            install_handler(libc::SIGTRAP, recording_handler);
            install_handler(libc::SIGILL, recording_handler);
            install_handler(libc::SIGSEGV, recording_handler);
            let j = SharedJit::new(Config::default());
            let _g = j.lock();
            assert!(holds_translation_lock());
            send_and_expect_declined(libc::SIGTRAP);
            send_and_expect_declined(libc::SIGILL);
            send_and_expect_declined(libc::SIGSEGV);
        }
        other => panic!("unknown child case: {other}"),
    }
}

fn spawn_case(test_name: &str, case: &str, lock_fatal_env: Option<&str>) -> std::process::Output {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("exe"));
    cmd.args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_CASE, case);
    match lock_fatal_env {
        Some(v) => {
            cmd.env("VMMATE_X86_LOCK_FATAL", v);
        }
        None => {
            cmd.env_remove("VMMATE_X86_LOCK_FATAL");
        }
    }
    cmd.output().expect("child")
}

fn assert_ended_by_signal(out: &std::process::Output, sig: libc::c_int) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.signal(),
        Some(sig),
        "expected termination by signal {sig}, got {:?}; stderr:\n{stderr}",
        out.status
    );
    let prefix = format!("vmmate-x86: signal {sig} pc 0x");
    assert!(
        stderr.contains(&prefix)
            && stderr.contains(" lr 0x")
            && stderr.contains(" while holding the translation lock: ending the process"),
        "expected fatal_with_lock line for signal {sig} in stderr, got:\n{stderr}"
    );
}

#[test]
fn sigtrap_while_holding_lock_ends_process() {
    if let Ok(case) = std::env::var(CHILD_CASE) {
        run_child(&case);
        return;
    }
    let out = spawn_case("sigtrap_while_holding_lock_ends_process", "sigtrap", None);
    assert_ended_by_signal(&out, libc::SIGTRAP);
}

#[test]
fn sigill_while_holding_lock_ends_process() {
    if let Ok(case) = std::env::var(CHILD_CASE) {
        run_child(&case);
        return;
    }
    let out = spawn_case("sigill_while_holding_lock_ends_process", "sigill", None);
    assert_ended_by_signal(&out, libc::SIGILL);
}

#[test]
fn unresolved_sigsegv_while_holding_lock_ends_process() {
    if let Ok(case) = std::env::var(CHILD_CASE) {
        run_child(&case);
        return;
    }
    let out = spawn_case(
        "unresolved_sigsegv_while_holding_lock_ends_process",
        "sigsegv",
        None,
    );
    assert_ended_by_signal(&out, libc::SIGSEGV);
}

#[test]
fn without_lock_defer_signals_and_after_drop_decline() {
    if let Ok(case) = std::env::var(CHILD_CASE) {
        run_child(&case);
        return;
    }
    let out = spawn_case(
        "without_lock_defer_signals_and_after_drop_decline",
        "declined",
        None,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected child success, got {:?}; stderr:\n{stderr}",
        out.status
    );
    assert!(
        !stderr.contains("while holding the translation lock"),
        "unexpected fatal_with_lock log in stderr:\n{stderr}"
    );
}

#[test]
fn lock_fatal_off_switch_disables_termination() {
    if let Ok(case) = std::env::var(CHILD_CASE) {
        run_child(&case);
        return;
    }
    let out = spawn_case(
        "lock_fatal_off_switch_disables_termination",
        "off_switch",
        Some("0"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected child success with VMMATE_X86_LOCK_FATAL=0, got {:?}; stderr:\n{stderr}",
        out.status
    );
    assert!(
        !stderr.contains("while holding the translation lock"),
        "unexpected fatal_with_lock log in stderr:\n{stderr}"
    );
}
