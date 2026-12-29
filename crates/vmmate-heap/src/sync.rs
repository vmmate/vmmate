// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! A recursive lock (owner thread id + depth) that spins briefly, then waits on its state word
//! through the OS layer. Alone on a 128-byte line (Apple Silicon's cache line).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::os;

const SPINS: u32 = 64;

#[repr(C, align(128))]
pub struct Lock {
    /// 0 free, 1 held, 2 held with (possible) waiters.
    state: AtomicU32,
    owner: AtomicU32,
    depth: UnsafeCell<u32>,
}

// SAFETY: `depth` is only touched by the thread recorded in `owner`, which holds the lock.
unsafe impl Sync for Lock {}

impl Default for Lock {
    fn default() -> Self {
        Self::new()
    }
}

impl Lock {
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
            owner: AtomicU32::new(0),
            depth: UnsafeCell::new(0),
        }
    }

    /// Take the lock (again, when this thread holds it).
    pub fn lock(&self) {
        let Some(os) = os::get() else { return };
        // SAFETY: the OS layer's thread_id has no preconditions.
        let me = unsafe { (os.thread_id)() };
        if self.owner.load(Ordering::Relaxed) == me {
            // SAFETY: this thread holds the lock.
            unsafe { *self.depth.get() += 1 };
            return;
        }
        let mut got = false;
        for _ in 0..SPINS {
            if self.state.load(Ordering::Relaxed) == 0
                && self
                    .state
                    .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                got = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !got {
            while self.state.swap(2, Ordering::Acquire) != 0 {
                // SAFETY: the state word lives as long as the lock.
                unsafe { (os.wait)(self.state.as_ptr(), 2, os::FOREVER) };
            }
        }
        self.owner.store(me, Ordering::Relaxed);
        // SAFETY: this thread now holds the lock.
        unsafe { *self.depth.get() = 1 };
    }

    /// Take the lock if it is free (or this thread holds it); never waits. True when taken.
    pub fn try_lock(&self) -> bool {
        let Some(os) = os::get() else { return false };
        // SAFETY: no preconditions.
        let me = unsafe { (os.thread_id)() };
        if self.owner.load(Ordering::Relaxed) == me {
            // SAFETY: this thread holds the lock.
            unsafe { *self.depth.get() += 1 };
            return true;
        }
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        self.owner.store(me, Ordering::Relaxed);
        // SAFETY: this thread now holds the lock.
        unsafe { *self.depth.get() = 1 };
        true
    }

    /// Take the lock unless `abort` becomes nonzero first (checked before every wait; a
    /// [`Lock::kick`] makes waiters look again). True when taken.
    pub fn lock_unless(&self, abort: &AtomicU32) -> bool {
        let Some(os) = os::get() else { return false };
        // SAFETY: no preconditions.
        let me = unsafe { (os.thread_id)() };
        if self.owner.load(Ordering::Relaxed) == me {
            // SAFETY: this thread holds the lock.
            unsafe { *self.depth.get() += 1 };
            return true;
        }
        loop {
            if abort.load(Ordering::Acquire) != 0 {
                // unlock wakes one waiter: pass the wake on in case it was this one
                // SAFETY: the state word lives as long as the lock.
                unsafe { (os.wake_one)(self.state.as_ptr()) };
                return false;
            }
            if self.state.swap(2, Ordering::Acquire) == 0 {
                break;
            }
            // SAFETY: the state word lives as long as the lock.
            unsafe { (os.wait)(self.state.as_ptr(), 2, os::FOREVER) };
        }
        self.owner.store(me, Ordering::Relaxed);
        // SAFETY: this thread now holds the lock.
        unsafe { *self.depth.get() = 1 };
        true
    }

    /// Wake every waiter so it rechecks its abort condition.
    pub fn kick(&self) {
        if let Some(os) = os::get() {
            // SAFETY: the state word lives as long as the lock.
            unsafe { (os.wake)(self.state.as_ptr()) };
        }
    }

    /// Release one level; false when this thread does not hold the lock.
    pub fn unlock(&self) -> bool {
        let Some(os) = os::get() else { return false };
        // SAFETY: no preconditions.
        let me = unsafe { (os.thread_id)() };
        if self.owner.load(Ordering::Relaxed) != me {
            return false;
        }
        // SAFETY: this thread holds the lock.
        let depth = unsafe { &mut *self.depth.get() };
        *depth -= 1;
        if *depth == 0 {
            self.owner.store(0, Ordering::Relaxed);
            if self.state.swap(0, Ordering::Release) == 2 {
                // one waiter: it takes the lock with state 2, so its own unlock wakes the next
                // SAFETY: the state word lives as long as the lock.
                unsafe { (os.wake_one)(self.state.as_ptr()) };
            }
        }
        true
    }

    /// Does this thread hold the lock?
    pub fn held(&self) -> bool {
        // SAFETY: no preconditions.
        os::get()
            .is_some_and(|os| self.owner.load(Ordering::Relaxed) == unsafe { (os.thread_id)() })
    }
}

/// Holds a lock until dropped (or nothing, for unserialized heaps).
pub struct Guard<'a>(Option<&'a Lock>);

impl<'a> Guard<'a> {
    pub fn new(lock: &'a Lock, serialize: bool) -> Self {
        if serialize {
            lock.lock();
            Guard(Some(lock))
        } else {
            Guard(None)
        }
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if let Some(l) = self.0 {
            l.unlock();
        }
    }
}
