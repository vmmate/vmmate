//! The signal waiter's stall decision (docs/designs/d3d12-progress.md).
//!
//! Pure state machine with no clock and no I/O: the waiter feeds each missed wait slice with
//! the executor's latest finished fence (`done`), ring records taken (`taken`), GPU-hang
//! latch (`hung`), and slice length (`slice_ms`), and acts on the returned [`Verdict`].

/// Default time without ring or fence progress before removing the device (60 s).
pub const LIMIT_MS: u64 = 60_000;

/// Time without progress before warning once that the executor may be in a slow compile (10 s).
pub const SLOW_MS: u64 = 10_000;

/// What the signal waiter should do after a wait slice ended without reaching its target fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Keep waiting.
    Wait,
    /// First time this stall reached [`SLOW_MS`] (below the removal limit): log once and wait.
    Slow,
    /// The executor reported a GPU hang: remove the device now.
    Hung,
    /// No progress for at least `limit_ms`: remove the device now.
    Stuck,
}

/// Tracks executor progress across missed wait slices for one signal waiter.
pub struct Stall {
    limit_ms: u64,
    done: u64,
    taken: u64,
    stalled_ms: u64,
    slow: bool,
}

impl Stall {
    /// A fresh stall detector that removes the device after `limit_ms` without progress.
    pub fn new(limit_ms: u64) -> Self {
        Self {
            limit_ms,
            done: 0,
            taken: 0,
            stalled_ms: 0,
            slow: false,
        }
    }

    /// A wait slice of `slice_ms` ended without the target fence completing.
    pub fn missed(&mut self, done: u64, taken: u64, hung: bool, slice_ms: u64) -> Verdict {
        if done > self.done || taken > self.taken {
            self.done = self.done.max(done);
            self.taken = self.taken.max(taken);
            self.stalled_ms = 0;
            self.slow = false;
        }
        self.stalled_ms = self.stalled_ms.saturating_add(slice_ms);
        if hung {
            Verdict::Hung
        } else if self.stalled_ms >= self.limit_ms {
            Verdict::Stuck
        } else if !self.slow && self.stalled_ms >= SLOW_MS {
            self.slow = true;
            Verdict::Slow
        } else {
            Verdict::Wait
        }
    }

    /// A signal completed: reset the stall counter and re-arm [`Verdict::Slow`].
    pub fn finished(&mut self) {
        self.stalled_ms = 0;
        self.slow = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE_MS: u64 = 250;

    #[test]
    fn compile_of_45s_warns_once_and_never_removes_at_limit() {
        let mut s = Stall::new(LIMIT_MS);
        let mut slow_at = Vec::new();
        for i in 1..=(45_000 / SLICE_MS) {
            match s.missed(0, 0, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Slow => slow_at.push(i * SLICE_MS),
                other => panic!("unexpected verdict {other:?} at {} ms", i * SLICE_MS),
            }
        }
        assert_eq!(slow_at, vec![SLOW_MS]);
    }

    #[test]
    fn old_10s_limit_removes_on_45s_compile() {
        let mut s = Stall::new(10_000);
        let mut stuck_at = None;
        for i in 1..=(45_000 / SLICE_MS) {
            match s.missed(0, 0, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Stuck => {
                    stuck_at = Some(i * SLICE_MS);
                    break;
                }
                other => panic!("unexpected verdict {other:?} at {} ms", i * SLICE_MS),
            }
        }
        assert_eq!(stuck_at, Some(10_000));
    }

    #[test]
    fn no_progress_for_60s_is_stuck_at_exact_limit() {
        let mut s = Stall::new(LIMIT_MS);
        let slices = LIMIT_MS / SLICE_MS;
        let mut slow = 0;
        for i in 1..slices {
            match s.missed(0, 0, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Slow => slow += 1,
                other => panic!("unexpected verdict {other:?} at {} ms", i * SLICE_MS),
            }
        }
        assert_eq!(slow, 1);
        assert_eq!(s.missed(0, 0, false, SLICE_MS), Verdict::Stuck);
    }

    #[test]
    fn record_taken_restarts_count_and_rearms_slow() {
        let mut s = Stall::new(LIMIT_MS);
        for _ in 0..(40_000 / SLICE_MS) {
            let v = s.missed(0, 0, false, SLICE_MS);
            assert!(matches!(v, Verdict::Wait | Verdict::Slow));
        }
        // taking a record resets the 40 s stall and re-arms Slow
        assert_eq!(s.missed(0, 1, false, SLICE_MS), Verdict::Wait);
        let mut slow = 0;
        for _ in 1..(40_000 / SLICE_MS) {
            match s.missed(0, 1, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Slow => slow += 1,
                other => panic!("unexpected verdict {other:?}"),
            }
        }
        assert_eq!(slow, 1);
    }

    #[test]
    fn finished_fence_restarts_count_and_rearms_slow() {
        let mut s = Stall::new(LIMIT_MS);
        for _ in 0..(40_000 / SLICE_MS) {
            let v = s.missed(0, 0, false, SLICE_MS);
            assert!(matches!(v, Verdict::Wait | Verdict::Slow));
        }
        // a completed fence resets the stall and re-arms Slow
        assert_eq!(s.missed(1, 0, false, SLICE_MS), Verdict::Wait);
        let mut slow = 0;
        for _ in 1..(40_000 / SLICE_MS) {
            match s.missed(1, 0, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Slow => slow += 1,
                other => panic!("unexpected verdict {other:?}"),
            }
        }
        assert_eq!(slow, 1);
    }

    #[test]
    fn hung_returns_hung_immediately_even_while_records_are_taken() {
        let mut s = Stall::new(LIMIT_MS);
        assert_eq!(s.missed(0, 1, true, SLICE_MS), Verdict::Hung);
        assert_eq!(s.missed(1, 2, true, SLICE_MS), Verdict::Hung);
    }

    #[test]
    fn finished_restarts_count_and_rearms_slow() {
        let mut s = Stall::new(LIMIT_MS);
        for _ in 0..(40_000 / SLICE_MS) {
            let v = s.missed(0, 0, false, SLICE_MS);
            assert!(matches!(v, Verdict::Wait | Verdict::Slow));
        }
        s.finished();
        let mut slow = 0;
        for _ in 0..(40_000 / SLICE_MS) {
            match s.missed(0, 0, false, SLICE_MS) {
                Verdict::Wait => {}
                Verdict::Slow => slow += 1,
                other => panic!("unexpected verdict {other:?}"),
            }
        }
        assert_eq!(slow, 1);
    }
}
