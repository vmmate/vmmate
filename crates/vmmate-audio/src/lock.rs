//! The lock mix.rs takes, portable: os_unfair_lock (sys.rs) on macOS, where the engine runs; a
//! spin lock with the same API elsewhere, so the host-independent mixing code builds and its tests
//! run on the Linux CI host.

#[cfg(target_os = "macos")]
pub use crate::sys::{Guard, UnfairLock};

#[cfg(not(target_os = "macos"))]
pub use portable::{Guard, UnfairLock};

#[cfg(not(target_os = "macos"))]
mod portable {
    use std::cell::UnsafeCell;
    use std::ops::{Deref, DerefMut};
    use std::sync::atomic::{AtomicBool, Ordering};

    pub struct UnfairLock<T> {
        locked: AtomicBool,
        data: UnsafeCell<T>,
    }

    // SAFETY: access to `data` is serialised by the lock
    unsafe impl<T: Send> Sync for UnfairLock<T> {}
    // SAFETY: as above
    unsafe impl<T: Send> Send for UnfairLock<T> {}

    pub struct Guard<'a, T> {
        l: &'a UnfairLock<T>,
    }

    impl<T> UnfairLock<T> {
        pub const fn new(v: T) -> Self {
            UnfairLock {
                locked: AtomicBool::new(false),
                data: UnsafeCell::new(v),
            }
        }
        pub fn lock(&self) -> Guard<'_, T> {
            self.lock_spin()
        }
        pub fn try_lock(&self) -> Option<Guard<'_, T>> {
            self.locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
                .then_some(Guard { l: self })
        }
        pub fn lock_spin(&self) -> Guard<'_, T> {
            loop {
                if let Some(g) = self.try_lock() {
                    return g;
                }
                std::thread::yield_now();
            }
        }
    }

    impl<T> Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: the guard holds the lock
            unsafe { &*self.l.data.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: the guard holds the lock
            unsafe { &mut *self.l.data.get() }
        }
    }
    impl<T> Drop for Guard<'_, T> {
        fn drop(&mut self) {
            self.l.locked.store(false, Ordering::Release);
        }
    }
}
