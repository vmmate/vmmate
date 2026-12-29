//! ID3D10Multithread / ID3D11Multithread: the device's recursive lock. Enter and Leave
//! take it; while multithread protection is on, every method of the immediate context
//! takes it too (the generated context methods hold [`MtLock::guard`]), so an app that
//! brackets its own sequences with Enter/Leave, or calls the context from several threads
//! with protection on, gets them serialized as D3D does.

use super::*;
use std::cell::UnsafeCell;
use windows::Win32::System::Threading::{
    CRITICAL_SECTION, DeleteCriticalSection, EnterCriticalSection, GetCurrentThreadId,
    InitializeCriticalSection, LeaveCriticalSection,
};

/// A recursive lock (a Win32 critical section) plus the protection flag.
pub(crate) struct MtLock {
    on: AtomicBool,
    /// Boxed: a critical section must not move once initialized.
    cs: Box<UnsafeCell<CRITICAL_SECTION>>,
}

// SAFETY: a critical section is made to be shared between threads; it is only touched
// through the Win32 calls, which synchronize internally.
unsafe impl Send for MtLock {}
// SAFETY: as above.
unsafe impl Sync for MtLock {}

impl MtLock {
    pub(crate) fn new(on: bool) -> Self {
        let cs = Box::new(UnsafeCell::new(CRITICAL_SECTION::default()));
        // SAFETY: initializes the boxed (pinned) critical section once.
        unsafe { InitializeCriticalSection(cs.get()) };
        Self {
            on: AtomicBool::new(on),
            cs,
        }
    }

    pub(crate) fn protected(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Sets the protection flag, returning the old one.
    pub(crate) fn set_protected(&self, on: bool) -> bool {
        self.on.swap(on, Ordering::AcqRel)
    }

    pub(crate) fn enter(&self) {
        // SAFETY: an initialized critical section.
        unsafe { EnterCriticalSection(self.cs.get()) };
    }

    /// Whether this thread holds the lock: it must then not wait for a thread that may need it.
    pub(crate) fn owned(&self) -> bool {
        // SAFETY: reads the owner field of an initialized critical section; only the
        // owning thread can have stored its own id there.
        let owner = unsafe { (*self.cs.get()).OwningThread.0 } as usize;
        // SAFETY: plain call.
        owner == unsafe { GetCurrentThreadId() } as usize
    }

    /// Leaves once; a Leave from a thread that does not hold the lock (an unbalanced
    /// app call) is ignored rather than corrupting the lock.
    pub(crate) fn leave(&self) {
        if self.owned() {
            // SAFETY: held by this thread (checked above).
            unsafe { LeaveCriticalSection(self.cs.get()) };
        }
    }

    /// Holds the lock for a scope whatever the protection flag (a caller whose lock order
    /// must not depend on the app toggling protection meanwhile).
    pub(crate) fn hold(&self) -> MtGuard<'_> {
        self.enter();
        MtGuard(self)
    }

    /// Holds the lock for the scope of a context method while protection is on.
    pub(crate) fn guard(&self) -> Option<MtGuard<'_>> {
        self.protected().then(|| {
            self.enter();
            MtGuard(self)
        })
    }
}

impl Drop for MtLock {
    fn drop(&mut self) {
        // SAFETY: no guard can outlive the lock (they borrow it).
        unsafe { DeleteCriticalSection(self.cs.get()) };
    }
}

pub(crate) struct MtGuard<'a>(&'a MtLock);

impl Drop for MtGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: entered by this thread in `guard`.
        unsafe { LeaveCriticalSection(self.0.cs.get()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_and_exclusive() {
        let m = std::sync::Arc::new(MtLock::new(true));
        m.enter();
        m.enter(); // recursive
        let hit = std::sync::Arc::new(AtomicBool::new(false));
        let (m2, h2) = (m.clone(), hit.clone());
        let t = std::thread::spawn(move || {
            let _g = m2.guard();
            h2.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !hit.load(Ordering::SeqCst),
            "the other thread entered a held lock"
        );
        m.leave();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !hit.load(Ordering::SeqCst),
            "one Leave of two released the lock"
        );
        m.leave();
        t.join().unwrap();
        assert!(hit.load(Ordering::SeqCst));
        m.leave(); // unbalanced: ignored
        assert!(m.guard().is_some());
        m.set_protected(false);
        assert!(m.guard().is_none());
    }
}
