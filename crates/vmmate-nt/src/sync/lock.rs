// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The dispatcher lock: one per process, held for every state change of a local sync object
//! (docs/designs/k3-sync.md §4.1). NT itself serialised every dispatcher object behind one
//! lock until Windows 7, so wait-any, wait-all, hand-off and abandonment are exact by
//! construction; the critical sections are tens of nanoseconds with no system call, no user
//! memory access and no allocation inside.
//!
//! A three-state futex mutex (0 free, 1 held, 2 held with sleepers): a short spin, then
//! `os_sync_wait_on_address` on the private word. Not reentrant: nothing that runs inside the
//! lock can call back into K3; Wine's suspend and kill signals are deferred while a thread is inside
//! (`sync::signals`).

//!
//! RENDER-QOS (`VMMATE_NT_UNFAIR_LOCK=1`, and on by default with RENDER-QOS): the dispatcher's lock
//! ([`Lock::new_owned`]) is an `os_unfair_lock` taken with adaptive spin instead. Its owner is
//! known to the kernel, which donates a waiter's priority to the holder (a DEFAULT thread
//! preempted on an E core while holding it no longer stalls a USER_INITIATED render thread) and
//! spins only while the holder is on a core. Every lock is unlocked by the thread that took it
//! (`os_unfair_lock` aborts otherwise; `sync::Guard` is not `Send`) and lives in this process
//! only. A misuse the futex survived as a silent hang now aborts the process (a crash report,
//! not a deadlock): a recursive take, or a fault that leaves a Guard's scope without dropping it.
//! RENDER-QOS (on unless VMMATE_RENDER_QOS=0) turns this mode on with it (config.rs).

use super::os;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

pub struct Lock {
    state: AtomicU32,
    /// The `os_unfair_lock` word of an owned lock under `VMMATE_NT_UNFAIR_LOCK` (`state` then
    /// only says whether it is held).
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "os_unfair_lock exists only on macOS")
    )]
    ul: AtomicU32,
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "os_unfair_lock exists only on macOS")
    )]
    owned: bool,
}

/// 0 undecided, 1 the futex, 2 `os_unfair_lock` for owned locks (decided at the first take of
/// one, from the config, which never changes).
// only macOS has os_unfair_lock: elsewhere the futex is the only mode
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "os_unfair_lock exists only on macOS")
)]
static UNFAIR: AtomicU8 = AtomicU8::new(0);

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn os_unfair_lock_lock_with_flags(lock: *mut u32, flags: u32);
    fn os_unfair_lock_trylock(lock: *mut u32) -> bool;
    fn os_unfair_lock_unlock(lock: *mut u32);
}
/// OS_UNFAIR_LOCK_FLAG_ADAPTIVE_SPIN (libplatform os/lock.h, macOS 15 and later).
#[cfg(target_os = "macos")]
const ADAPTIVE_SPIN: u32 = 0x0004_0000;

#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "os_unfair_lock exists only on macOS")
)]
#[inline]
fn unfair() -> bool {
    let u = UNFAIR.load(Ordering::Relaxed);
    if u != 0 {
        return u == 2;
    }
    let on = cfg!(target_os = "macos") && crate::config().unfair_lock;
    UNFAIR.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

impl Lock {
    pub const fn new() -> Lock {
        Lock {
            state: AtomicU32::new(0),
            ul: AtomicU32::new(0),
            owned: false,
        }
    }

    /// The dispatcher lock: an `os_unfair_lock` under RENDER-QOS or `VMMATE_NT_UNFAIR_LOCK=1`, else as
    /// [`Lock::new`].
    pub const fn new_owned() -> Lock {
        Lock {
            owned: true,
            ..Lock::new()
        }
    }

    #[inline]
    pub fn lock(&self) {
        #[cfg(target_os = "macos")]
        if self.owned && unfair() {
            return self.lock_unfair();
        }
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_slow();
        }
    }

    #[cfg(target_os = "macos")]
    fn lock_unfair(&self) {
        let p = self.ul.as_ptr();
        // SAFETY: `p` is this lock's own os_unfair_lock word (zero-initialised: unlocked), used
        // only through these calls, and unlocked by the thread that took it.
        if !unsafe { os_unfair_lock_trylock(p) } {
            let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
            // SAFETY: as above.
            unsafe { os_unfair_lock_lock_with_flags(p, ADAPTIVE_SPIN) };
            if let Some(t0) = t0 {
                use vmmate_bstats::{col, unix};
                unix::add(col::DISP_LOCK_WAITS, 1);
                unix::add(col::DISP_LOCK_WAIT_NS, unix::mono_ns().saturating_sub(t0));
            }
        }
        self.state.store(1, Ordering::Relaxed);
    }

    #[cfg(target_os = "macos")]
    fn unlock_unfair(&self) {
        self.state.store(0, Ordering::Relaxed);
        // SAFETY: this thread took the lock in lock_unfair (the lock is never unlocked by
        // another thread).
        unsafe { os_unfair_lock_unlock(self.ul.as_ptr()) };
    }

    #[cold]
    fn lock_slow(&self) {
        let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
        self.acquire_contended();
        if let Some(t0) = t0 {
            // a contended take (CEN1): its spin and sleeps
            use vmmate_bstats::{col, unix};
            unix::add(col::DISP_LOCK_WAITS, 1);
            unix::add(col::DISP_LOCK_WAIT_NS, unix::mono_ns().saturating_sub(t0));
        }
    }

    fn acquire_contended(&self) {
        for _ in 0..100 {
            core::hint::spin_loop();
            if self.state.load(Ordering::Relaxed) == 0
                && self
                    .state
                    .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return;
            }
        }
        while self.state.swap(2, Ordering::Acquire) != 0 {
            // no idle hooks: also taken while a thread exits (os::wait_internal)
            os::wait_internal(&self.state, 2, false, None);
        }
    }

    #[inline]
    pub fn unlock(&self) {
        #[cfg(target_os = "macos")]
        if self.owned && unfair() {
            return self.unlock_unfair();
        }
        if self.state.swap(0, Ordering::Release) == 2 {
            os::wake_one(&self.state, false);
        }
    }

    /// Held by someone (diagnostics and the thread-exit path).
    pub fn is_held(&self) -> bool {
        self.state.load(Ordering::Relaxed) != 0
    }
}

impl Default for Lock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn mutual_exclusion_under_contention() {
        struct Shared {
            lock: Lock,
            n: core::cell::UnsafeCell<u64>,
        }
        // SAFETY: `n` is only touched with `lock` held (or after every thread joined), so shared
        // access is serialised.
        unsafe impl Sync for Shared {}
        let s = Arc::new(Shared {
            lock: Lock::new(),
            n: core::cell::UnsafeCell::new(0),
        });
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for _ in 0..100_000 {
                        s.lock.lock();
                        // SAFETY: `s.lock` is held, so this thread has exclusive access to `n`.
                        unsafe { *s.n.get() += 1 };
                        s.lock.unlock();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        // SAFETY: every writer thread has joined; no other access to `n` remains.
        assert_eq!(unsafe { *s.n.get() }, 800_000);
        assert!(!s.lock.is_held());
    }

    /// RENDER-QOS: an owned lock excludes under contention the way this process decided (the
    /// futex by default), and its `os_unfair_lock` path excludes too.
    #[test]
    fn owned_locks_exclude_in_both_modes() {
        struct Shared {
            lock: Lock,
            n: core::cell::UnsafeCell<u64>,
        }
        // SAFETY: `n` is only touched with `lock` held (or after every thread joined); a run
        // takes and releases through one path only.
        unsafe impl Sync for Shared {}
        let run = |unfair: bool| {
            let s = Arc::new(Shared {
                lock: Lock::new_owned(),
                n: core::cell::UnsafeCell::new(0),
            });
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let s = s.clone();
                    std::thread::spawn(move || {
                        for _ in 0..50_000 {
                            if unfair {
                                #[cfg(target_os = "macos")]
                                s.lock.lock_unfair();
                            } else {
                                s.lock.lock();
                            }
                            // SAFETY: `s.lock` is held through this run's path.
                            unsafe { *s.n.get() += 1 };
                            if unfair {
                                #[cfg(target_os = "macos")]
                                s.lock.unlock_unfair();
                            } else {
                                s.lock.unlock();
                            }
                        }
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            // SAFETY: every thread has joined.
            assert_eq!(unsafe { *s.n.get() }, 400_000);
            assert!(!s.lock.is_held());
        };
        run(false);
        if cfg!(target_os = "macos") {
            run(true);
        }
    }

    /// A contended lock waits without the idle hooks (the dispatcher lock is also taken in the
    /// thread-exit destructor, where ntdll's per-thread state is gone: a hook there crashed;
    /// tests/idle_hooks_at_thread_exit.rs covers that ordering in a process of its own).
    #[test]
    fn contended_lock_waits_run_no_idle_hooks() {
        let _one = os::IDLE_HOOK_TEST.lock().unwrap_or_else(|e| e.into_inner());
        use core::cell::Cell;
        thread_local! {
            static HOOKS: Cell<usize> = const { Cell::new(0) };
        }
        extern "C" fn hook() {
            HOOKS.with(|c| c.set(c.get() + 1));
        }
        os::vmm_nt_set_idle_hooks(Some(hook), Some(hook));
        let l = Arc::new(Lock::new());
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let l = l.clone();
                std::thread::spawn(move || {
                    for _ in 0..2_000 {
                        l.lock();
                        // hold it long enough that others sleep on it
                        for _ in 0..200 {
                            core::hint::spin_loop();
                        }
                        l.unlock();
                    }
                    HOOKS.with(Cell::get)
                })
            })
            .collect();
        for w in workers {
            assert_eq!(w.join().unwrap(), 0, "a lock wait ran the idle hooks");
        }
        os::vmm_nt_set_idle_hooks(None, None);
    }
}
