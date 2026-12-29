//! Tells a wait whose turn hasn't come yet from one that is stuck.
//!
//! A time limit that starts when work is queued is used up by slow work queued before it. So the
//! limit counts from the last sign of life: the awaited event moved, or work that was handed to the
//! GPU before the wait began ended. Work handed over later doesn't count. There is only so much
//! earlier work, so a wait that nobody ends still runs out.
//!
//! The short limit applies until the awaited work has been handed to the GPU (and while no work
//! numbered before the wait began is on the GPU). Once either holds, Metal ends that work, failed
//! or not, so the wait gets the long limit instead, still counted from the last sign of life and
//! checked at least once per short limit.
//!
//! Time also passes while the whole process is stopped, and the waiting thread may then run before
//! the one that reports the work that ended meanwhile. So a wait whose time ran out looks once more,
//! [`LAST_LOOK`] later.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::timeline::lock;

/// How long a wait whose limit ran out goes on for a sign of life that is only reported late.
const LAST_LOOK: Duration = Duration::from_millis(500);

/// The work a process hands to the GPU, numbered in that order.
#[derive(Default)]
pub struct Progress {
    next: AtomicU64,
    marks: Mutex<Vec<Weak<Mark>>>,
    running: Arc<Mutex<BTreeSet<u64>>>,
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    /// Numbers one piece of work. Call it when the work is handed over, also if it is held first.
    pub fn begin(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Marks `work` as running on the GPU. Call it right before the work is committed to Metal,
    /// never for work that is dropped.
    pub fn committed(&self, work: u64) {
        lock(&self.running).insert(work);
    }

    /// Removes `work` from the running set without counting it as a sign of life, when a commit
    /// that called [`committed`](Self::committed) did not reach the GPU.
    pub fn dropped(&self, work: u64) {
        lock(&self.running).remove(&work);
    }

    /// The GPU ran `work` to its end, or to an error. Not for work that was dropped: a drop is no
    /// sign that the GPU still runs.
    pub fn ended(&self, work: u64) {
        lock(&self.marks).retain(|m| {
            let Some(m) = m.upgrade() else {
                return false;
            };
            if work < m.before {
                *lock(&m.last) = Instant::now();
            }
            true
        });
        lock(&self.running).remove(&work);
    }

    /// Follows the work numbered so far.
    pub fn mark(&self) -> Arc<Mark> {
        let mut marks = lock(&self.marks);
        let mark = Arc::new(Mark {
            before: self.next.load(Ordering::Relaxed),
            last: Mutex::new(Instant::now()),
            running: self.running.clone(),
        });
        // `ended` prunes too, but not while the GPU ends nothing
        if marks.len() == marks.capacity() {
            marks.retain(|m| m.strong_count() > 0);
        }
        marks.push(Arc::downgrade(&mark));
        mark
    }
}

/// When earlier work last ended, seen from one point in time on.
pub struct Mark {
    before: u64,
    last: Mutex<Instant>,
    running: Arc<Mutex<BTreeSet<u64>>>,
}

impl Mark {
    /// How long no earlier work has ended; at first, how long the mark exists.
    pub fn idle(&self) -> Duration {
        lock(&self.last).elapsed()
    }

    /// Whether any work numbered before this mark is currently on the GPU.
    pub fn busy(&self) -> bool {
        lock(&self.running)
            .first()
            .is_some_and(|&w| w < self.before)
    }
}

/// A wait for an event that lasts as long as there are signs of life, and `limit` (or `long` once
/// the awaited work or earlier work is on the GPU) after the last.
pub struct Alive {
    mark: Arc<Mark>,
    value: Box<dyn Fn() -> u64 + Send>,
    handed: Box<dyn Fn() -> bool + Send>,
    seen: u64,
    moved: Option<Instant>,
    /// The limit ran out and [`LAST_LOOK`] was given.
    last_look: bool,
    pub(crate) limit: Duration,
    long: Box<dyn Fn() -> Duration + Send>,
}

impl Alive {
    /// `value` reads the awaited event. It is called with locks held and must return at once.
    pub fn new(mark: Arc<Mark>, value: impl Fn() -> u64 + Send + 'static, limit: Duration) -> Self {
        Self {
            mark,
            seen: value(),
            moved: None,
            last_look: false,
            value: Box::new(value),
            handed: Box::new(|| false),
            limit,
            long: Box::new(|| Duration::ZERO),
        }
    }

    /// Raises the limit to `long()` (at least `limit`) once `handed` reports that the awaited work
    /// has been handed to the GPU, or while earlier work is on the GPU. Both `handed` and `long`
    /// are called with locks held and must return at once, like `value`.
    pub fn handed(
        mut self,
        handed: impl Fn() -> bool + Send + 'static,
        long: impl Fn() -> Duration + Send + 'static,
    ) -> Self {
        self.handed = Box::new(handed);
        self.long = Box::new(long);
        self
    }

    /// The time this wait still has if nothing else happens; None once it is stuck.
    pub fn left(&mut self) -> Option<Duration> {
        if self.limit.is_zero() {
            return None;
        }
        let value = (self.value)();
        if value != self.seen {
            self.seen = value;
            self.moved = Some(Instant::now());
            self.last_look = false;
            return Some(self.limit);
        }
        let total = if (self.handed)() || self.mark.busy() {
            (self.long)().max(self.limit)
        } else {
            self.limit
        };
        let idle = match self.moved {
            Some(at) => self.mark.idle().min(at.elapsed()),
            None => self.mark.idle(),
        };
        let left = total.saturating_sub(idle);
        if !left.is_zero() {
            self.last_look = false;
            return Some(left.min(self.limit));
        }
        (!std::mem::replace(&mut self.last_look, true)).then_some(LAST_LOOK)
    }

    /// Blocks in `reach`, which waits for the event for the time it is given and says whether it
    /// came. False once the wait is stuck.
    pub fn wait(mut self, mut reach: impl FnMut(Duration) -> bool) -> bool {
        while let Some(left) = self.left() {
            if reach(left) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_that_ran_out_gets_one_last_look_after_each_sign_of_life() {
        let limit = Duration::from_millis(20);
        let progress = Progress::new();
        let work = progress.begin();
        let mut alive = Alive::new(progress.mark(), || 0, limit);
        std::thread::sleep(limit * 2);
        assert_eq!(alive.left(), Some(LAST_LOOK));
        progress.ended(work);
        assert!(
            alive.left().is_some_and(|l| l <= limit),
            "life counts again"
        );
        std::thread::sleep(limit * 2);
        assert_eq!(alive.left(), Some(LAST_LOOK));
        assert_eq!(alive.left(), None);
        assert_eq!(
            Alive::new(progress.mark(), || 0, Duration::ZERO).left(),
            None,
            "a poll stays a poll"
        );
    }

    #[test]
    fn marks_nobody_follows_any_more_do_not_pile_up() {
        let progress = Progress::new();
        let kept = progress.mark();
        for _ in 0..10_000 {
            let _ = progress.mark();
        }
        assert!(lock(&progress.marks).len() <= 64);
        assert!(
            lock(&progress.marks)
                .iter()
                .any(|m| m.upgrade().is_some_and(|m| Arc::ptr_eq(&m, &kept)))
        );
    }
}
