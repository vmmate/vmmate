// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Precise timed sleeps for `NtDelayExecution` (`Sleep`, `SleepEx(.., FALSE)`, SDL_Delay,
//! Rust's and most runtimes' plain sleeps), patch 0025.
//!
//! Wine sleeps with `select(0, .., timeout)`. macOS coalesces that timeout (and those of
//! `nanosleep`, `mach_wait_until` and `semaphore_timedwait`): measured under Rosetta, a
//! 48 ms sleep took +2.5..+5 ms longer (p50/p99), a 16 ms one +1.8..+4 ms, i.e. ~10 %,
//! where Windows (with `timeBeginPeriod(1)`, which SDL and most games call) returns within
//! a millisecond. A game that paces its frames with sleeps runs that much slower and less
//! evenly (Brogue CE's title screen: 52.3 ms frames for a 50 ms target). A one-shot kqueue
//! timer with `NOTE_CRITICAL` is not coalesced: +0.02..+0.08 ms on the same machine.
//!
//! Each call opens its own kqueue (one syscall more than `select`, nothing to inherit or
//! leak across `fork`), so this is safe from any thread.

use crate::host::kq;

/// Sleeps for `us` microseconds on a timer the kernel does not coalesce.
/// 1: the timer fired; 0: interrupted (a signal: the caller re-checks its deadline);
/// -1: no kqueue (the caller falls back to its own sleep).
pub fn delay_us(us: u64) -> i32 {
    if us == 0 {
        return 1;
    }
    // SAFETY: plain syscalls on a descriptor owned by this call.
    unsafe {
        let kq = kq::kqueue();
        if kq < 0 {
            return -1;
        }
        let mut ev: kq::kevent = core::mem::zeroed();
        ev.ident = 1;
        ev.filter = kq::EVFILT_TIMER;
        ev.flags = kq::EV_ADD | kq::EV_ONESHOT;
        ev.fflags = kq::NOTE_USECONDS | kq::NOTE_CRITICAL;
        ev.data = us.min(i64::MAX as u64) as isize;
        let mut out: kq::kevent = core::mem::zeroed();
        let n = kq::kevent(kq, &ev, 1, &mut out, 1, core::ptr::null());
        let err = if n < 0 { crate::host::errno() } else { 0 };
        libc::close(kq);
        if n == 1 && out.flags & kq::EV_ERROR == 0 {
            1
        } else if n < 0 && err == libc::EINTR {
            0
        } else {
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// Every signal blocked on the calling thread until dropped. A signal sent to the process goes
    /// to a thread that does not block it, and a sleep it lands on ends early with 0 (EINTR), as
    /// [`delay_us`] promises. Sibling tests send such signals: Linux discards an ignored SIGCHLD
    /// unless the child's parent thread blocks it, and spawn's reaper thread (which starts the
    /// spares) blocks every signal, so a spare's exit is queued for the process and ends whichever
    /// thread's wait the kernel picks (kernel/signal.c: sig_ignored, complete_signal).
    struct SignalsBlocked(libc::sigset_t);

    impl SignalsBlocked {
        fn new() -> Self {
            // SAFETY: masks in locals; only this thread's mask changes.
            unsafe {
                let mut all: libc::sigset_t = core::mem::zeroed();
                let mut old: libc::sigset_t = core::mem::zeroed();
                libc::sigfillset(&mut all);
                assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old), 0);
                SignalsBlocked(old)
            }
        }
    }

    impl Drop for SignalsBlocked {
        fn drop(&mut self) {
            // SAFETY: restores the mask `new` saved.
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, core::ptr::null_mut()) };
        }
    }

    /// How late a wake may be: 1 ms on the hardware the code was built for. Under user-mode
    /// emulation (qemu-aarch64 on an x86_64 Linux host: the kernel's own arch, which qemu does not
    /// fake, differs from this build's) the wake also waits for the host to schedule the emulator
    /// and for it to translate the code after the syscall, which a loaded pregate host stretched
    /// past 1 ms on every one of the 9 wakes; there only a unit or scale error
    /// (a wake a whole period late) is checked.
    fn late_bound() -> Duration {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/arch").unwrap_or_default();
        if cfg!(target_os = "linux")
            && !kernel.trim().is_empty()
            && kernel.trim() != std::env::consts::ARCH
        {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(1)
        }
    }

    #[test]
    fn zero_returns_at_once() {
        // The best of 9 calls: one call's wall time includes any preemption of the test thread
        // (a single call took over 5 ms under load from parallel builds, 2026-10-18).
        let best = (0..9)
            .map(|_| {
                let t = Instant::now();
                assert_eq!(delay_us(0), 1);
                t.elapsed()
            })
            .min()
            .unwrap();
        assert!(best < late_bound(), "{best:?}");
    }

    #[test]
    fn sleeps_at_least_the_time_and_not_much_longer() {
        // Never early; and precise: a coalesced select oversleeps every time (~2 ms at 20 ms),
        // while this timer's best wake of 9 stays under 1 ms late even when a loaded machine
        // (load 15-35 from parallel builds) delays some wakes (the median flaked there). Signals
        // are blocked: this measures the timer, a signal's early end is the next test's.
        let _blocked = SignalsBlocked::new();
        let mut late = Vec::new();
        for _ in 0..9 {
            let t = Instant::now();
            assert_eq!(delay_us(20_000), 1);
            let e = t.elapsed();
            assert!(e >= Duration::from_millis(20), "woke early: {e:?}");
            late.push(e - Duration::from_millis(20));
        }
        late.sort();
        assert!(
            late[0] < late_bound(),
            "best wake late {:?} (all: {late:?})",
            late[0]
        );
    }

    #[test]
    fn a_signal_ends_the_sleep_with_zero() {
        extern "C" fn nothing(_: libc::c_int) {}
        struct Thread(libc::pthread_t);
        // SAFETY: only used to signal the thread, which outlives the sender (joined below).
        unsafe impl Send for Thread {}
        // SAFETY: a valid action in a local, no SA_RESTART. The handler stays installed: a
        // signal still on its way when the sender stops must find it, not the default action.
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &sa, core::ptr::null_mut()),
                0
            );
        }
        // SAFETY: plain call.
        let me = Thread(unsafe { libc::pthread_self() });
        let done = Arc::new(AtomicBool::new(false));
        let sender = {
            let done = done.clone();
            // a signal sent before the wait starts only runs the handler, so send until it ends
            std::thread::spawn(move || {
                let me = me;
                while !done.load(Ordering::Acquire) {
                    // SAFETY: the sleeping thread joins this one before it ends.
                    unsafe { libc::pthread_kill(me.0, libc::SIGUSR1) };
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let r = delay_us(10_000_000);
        done.store(true, Ordering::Release);
        sender.join().unwrap();
        assert_eq!(r, 0, "a 10 s sleep was not ended by signals every 5 ms");
    }
}
