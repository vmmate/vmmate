//! Reentrancy guard for a manager's state (review app-v7 M2). The engine evaluates an app's
//! IUIAnimationInterpolator while it holds the manager's state (a curve is part of the time
//! line), so app code can run under that mutex in two ways: an interpolator method, and the
//! release of an app object the engine drops (a curve or a transition going away). A thread that
//! re-enters the manager it holds would wait on its own mutex forever; instead:
//! - `enter` refuses a manager this thread already holds (the caller answers
//!   UI_E_ILLEGAL_REENTRANCY, as Windows' manager does for calls back into it from its
//!   callbacks);
//! - `run_or_defer` runs work (an app object's Release, the teardown of a storyboard or a
//!   variable) once this thread holds no manager state at all.
//!
//! Thread-local and platform-independent (host-tested).

use std::cell::RefCell;

type Work = Box<dyn FnOnce()>;

thread_local! {
    /// The managers (their state's address) whose state this thread holds, innermost last.
    static HELD: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    /// Work waiting until this thread holds no manager state.
    static DEFERRED: RefCell<Vec<Work>> = const { RefCell::new(Vec::new()) };
}

/// Whether this thread holds manager `key`'s state.
pub fn holds(key: usize) -> bool {
    HELD.try_with(|h| h.borrow().contains(&key))
        .unwrap_or(false)
}

/// Whether this thread holds any manager's state.
pub fn holding_any() -> bool {
    HELD.try_with(|h| !h.borrow().is_empty()).unwrap_or(false)
}

/// Pops `key` when the scope ends (unwinding included), then runs the deferred work if this
/// thread holds nothing any more.
struct Scope(usize);

impl Drop for Scope {
    fn drop(&mut self) {
        let _ = HELD.try_with(|h| {
            let mut h = h.borrow_mut();
            if let Some(i) = h.iter().rposition(|k| *k == self.0) {
                h.remove(i);
            }
        });
        drain();
    }
}

/// Runs `f` as the holder of manager `key`; None (f not run) when this thread holds it already.
pub fn enter<R>(key: usize, f: impl FnOnce() -> R) -> Option<R> {
    if holds(key) {
        return None;
    }
    // Without thread-local storage (thread teardown) nothing can be tracked: run plainly.
    if HELD.try_with(|h| h.borrow_mut().push(key)).is_err() {
        return Some(f());
    }
    let scope = Scope(key);
    let r = f();
    drop(scope);
    Some(r)
}

/// Runs `f` now if this thread holds no manager state, else after the last one is let go.
pub fn run_or_defer(f: impl FnOnce() + 'static) {
    if !holding_any() {
        f();
        return;
    }
    let mut f: Option<Work> = Some(Box::new(f));
    let _ = DEFERRED.try_with(|d| d.borrow_mut().push(f.take().expect("once")));
    // thread-local storage gone: run it here
    if let Some(f) = f {
        f();
    }
}

/// Runs the deferred work while nothing is held (work may defer more, or enter a manager).
fn drain() {
    while !holding_any() {
        let batch = DEFERRED
            .try_with(|d| std::mem::take(&mut *d.borrow_mut()))
            .unwrap_or_default();
        if batch.is_empty() {
            return;
        }
        for w in batch {
            w();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn reentry_is_refused_and_work_waits() {
        let log = Rc::new(RefCell::new(Vec::<&str>::new()));
        let l = log.clone();
        let r = enter(1, || {
            assert!(holds(1));
            assert_eq!(enter(1, || ()), None, "same manager: refused");
            // another manager is fine
            assert_eq!(enter(2, || 7), Some(7));
            assert!(holds(1) && !holds(2));
            let l2 = l.clone();
            run_or_defer(move || l2.borrow_mut().push("release"));
            l.borrow_mut().push("inside");
            5
        });
        assert_eq!(r, Some(5));
        assert_eq!(*log.borrow(), ["inside", "release"]);
        assert!(!holding_any());
        // nothing held: runs at once
        let ran = Rc::new(Cell::new(false));
        let r2 = ran.clone();
        run_or_defer(move || r2.set(true));
        assert!(ran.get());
    }

    #[test]
    fn deferred_work_may_enter_and_defer_again() {
        let n = Rc::new(Cell::new(0));
        let n1 = n.clone();
        enter(9, || {
            run_or_defer(move || {
                // runs after the outer scope: the manager is free again
                assert_eq!(
                    enter(9, || {
                        let n2 = n1.clone();
                        run_or_defer(move || n2.set(n2.get() + 10));
                        n1.set(n1.get() + 1);
                    }),
                    Some(())
                );
            });
        });
        assert_eq!(n.get(), 11);
    }

    #[test]
    fn scope_unwinds() {
        let r = std::panic::catch_unwind(|| {
            enter(3, || panic!("boom"));
        });
        assert!(r.is_err());
        assert!(!holds(3));
    }
}
