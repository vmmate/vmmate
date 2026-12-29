//! One translation, run by whichever thread claims it first.

use crate::qos;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The work: re-runnable, so a consumer whose wait ran out of budget can produce the result itself.
pub type Work<T> = Box<dyn Fn() -> T + Send + Sync>;
/// Called once, with the result, by the thread that set it first (a result a timed-out waiter
/// produced as well is never seen twice).
pub type Hook<T> = Box<dyn Fn(&T) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    /// Running on this thread ([`qos::current_thread`] token).
    Running(usize),
    Done,
}

/// How [`Task::get`] got the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Got {
    /// It was done.
    Ready,
    /// Nobody had started it: the caller ran it.
    Stolen,
    /// Another thread was running it: the caller waited.
    Waited,
    /// The wait ran out of budget: the caller ran it too (the first result wins).
    TimedOut,
}

pub struct Task<T> {
    work: Work<T>,
    value: OnceLock<T>,
    phase: Mutex<Phase>,
    cv: Condvar,
    hook: Option<Hook<T>>,
}

impl<T> Task<T> {
    /// A task nobody has started.
    pub fn new(work: Work<T>, hook: Option<Hook<T>>) -> Task<T> {
        Task {
            work,
            value: OnceLock::new(),
            phase: Mutex::new(Phase::Queued),
            cv: Condvar::new(),
            hook,
        }
    }

    /// A task that is already done (the inline path).
    pub fn ready(value: T) -> Task<T> {
        let t = Task {
            work: Box::new(|| unreachable!("a ready task never runs")),
            value: OnceLock::new(),
            phase: Mutex::new(Phase::Done),
            cv: Condvar::new(),
            hook: None,
        };
        let _ = t.value.set(value);
        t
    }

    /// The result, if done.
    pub fn try_get(&self) -> Option<&T> {
        self.value.get()
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn claim(&self) -> bool {
        let mut p = self.phase();
        if *p != Phase::Queued {
            return false;
        }
        *p = Phase::Running(qos::current_thread());
        true
    }

    /// Runs the work and publishes the result (the first one wins).
    fn run(&self) -> &T {
        let v = (self.work)();
        let first = self.value.set(v).is_ok();
        *self.phase() = Phase::Done;
        self.cv.notify_all();
        let v = match self.value.get() {
            Some(v) => v,
            None => unreachable!("set above"),
        };
        if first && let Some(h) = &self.hook {
            h(v);
        }
        v
    }

    /// A worker's entry: runs the task unless another thread claimed it. False: nothing to do.
    pub fn run_if_queued(&self) -> bool {
        if !self.claim() {
            return false;
        }
        self.run();
        true
    }

    /// The result: at once when done; run here when nobody started it; else waits for the thread
    /// running it (raising its QoS) for at most `budget`. Never runs work another thread started:
    /// None when the wait ran out (a helper that only wants the result once it exists).
    pub fn get_or_wait(&self, budget: Duration) -> Option<&T> {
        if let Some(v) = self.value.get() {
            return Some(v);
        }
        if self.claim() {
            return Some(self.run());
        }
        let start = Instant::now();
        let mut p = self.phase();
        let boost = match *p {
            Phase::Running(t) => qos::Override::start(t),
            _ => None,
        };
        while *p != Phase::Done {
            let Some(left) = budget.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) else {
                break;
            };
            p = self
                .cv
                .wait_timeout(p, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(p);
        drop(boost);
        self.value.get()
    }

    /// Whether another thread is running it now (not queued, not done).
    pub fn running(&self) -> bool {
        matches!(*self.phase(), Phase::Running(_))
    }

    /// The result: at once when done; run here when nobody started it; else waits for the thread
    /// running it (raising its QoS) for at most `budget`, then runs it here. Returns how, and how
    /// long it waited.
    pub fn get(&self, budget: Duration) -> (&T, Got, Duration) {
        if let Some(v) = self.value.get() {
            return (v, Got::Ready, Duration::ZERO);
        }
        if self.claim() {
            return (self.run(), Got::Stolen, Duration::ZERO);
        }
        let start = Instant::now();
        let mut p = self.phase();
        // started under the lock the runner needs to finish, so the runner is alive
        let boost = match *p {
            Phase::Running(t) => qos::Override::start(t),
            _ => None,
        };
        while *p != Phase::Done {
            let Some(left) = budget.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) else {
                break;
            };
            p = self
                .cv
                .wait_timeout(p, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(p);
        drop(boost);
        let waited = start.elapsed();
        match self.value.get() {
            Some(v) => (v, Got::Waited, waited),
            None => (self.run(), Got::TimedOut, waited),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted(n: &Arc<AtomicUsize>, value: u32, sleep: Duration) -> Task<u32> {
        let runs = n.clone();
        Task::new(
            Box::new(move || {
                runs.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(sleep);
                value
            }),
            None,
        )
    }

    #[test]
    fn ready_and_stolen_tasks_do_not_wait() {
        let r = Task::ready(7u32);
        assert_eq!(r.get(Duration::ZERO), (&7, Got::Ready, Duration::ZERO));
        assert!(!r.run_if_queued());
        let n = Arc::new(AtomicUsize::new(0));
        let t = counted(&n, 3, Duration::ZERO);
        assert_eq!(t.try_get(), None);
        assert_eq!(t.get(Duration::from_secs(1)).1, Got::Stolen);
        assert!(!t.run_if_queued(), "a done task is not run again");
        assert_eq!((t.try_get(), n.load(Ordering::SeqCst)), (Some(&3), 1));
    }

    #[test]
    fn get_or_wait_steals_a_queued_task_and_never_reruns_a_running_one() {
        let n = Arc::new(AtomicUsize::new(0));
        let q = counted(&n, 4, Duration::ZERO);
        assert_eq!(q.get_or_wait(Duration::ZERO), Some(&4), "queued: run here");
        let t = Arc::new(counted(&n, 5, Duration::from_millis(300)));
        let w = t.clone();
        let worker = std::thread::spawn(move || w.run_if_queued());
        while *t.phase() == Phase::Queued {
            std::thread::yield_now();
        }
        assert!(t.running());
        assert_eq!(
            t.get_or_wait(Duration::from_millis(10)),
            None,
            "ran out: no second run"
        );
        assert_eq!(t.get_or_wait(Duration::from_secs(30)), Some(&5));
        assert!(worker.join().unwrap());
        assert!(!t.running());
        assert_eq!(n.load(Ordering::SeqCst), 2, "each task ran once");
    }

    #[test]
    fn a_waiter_waits_for_the_running_thread() {
        let n = Arc::new(AtomicUsize::new(0));
        let t = Arc::new(counted(&n, 9, Duration::from_millis(100)));
        let w = t.clone();
        let worker = std::thread::spawn(move || w.run_if_queued());
        while *t.phase() == Phase::Queued {
            std::thread::yield_now();
        }
        let (v, got, waited) = t.get(Duration::from_secs(30));
        assert_eq!((*v, got), (9, Got::Waited));
        assert!(waited > Duration::ZERO);
        assert!(worker.join().unwrap());
        assert_eq!(n.load(Ordering::SeqCst), 1, "translated once");
    }

    #[test]
    fn a_wait_past_its_budget_runs_the_work_and_the_first_result_wins() {
        let hooks = Arc::new(AtomicUsize::new(0));
        let h = hooks.clone();
        let first = Arc::new(AtomicUsize::new(0));
        let f = first.clone();
        let t = Arc::new(Task::new(
            Box::new(move || {
                // the first run (the worker) is slow, the second (the waiter) fast
                if f.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(400));
                    1u32
                } else {
                    2
                }
            }),
            Some(Box::new(move |v: &u32| {
                assert_eq!(*v, 2, "the hook sees the winning result");
                h.fetch_add(1, Ordering::SeqCst);
            })),
        ));
        let w = t.clone();
        let worker = std::thread::spawn(move || w.run_if_queued());
        while *t.phase() == Phase::Queued {
            std::thread::yield_now();
        }
        let (v, got, _) = t.get(Duration::from_millis(20));
        assert_eq!((*v, got), (2, Got::TimedOut));
        worker.join().unwrap();
        assert_eq!(
            t.try_get(),
            Some(&2),
            "the worker's later result is dropped"
        );
        assert_eq!(hooks.load(Ordering::SeqCst), 1, "the hook runs once");
    }

    #[test]
    fn many_threads_get_one_result() {
        let n = Arc::new(AtomicUsize::new(0));
        let t = Arc::new(counted(&n, 5, Duration::from_millis(20)));
        let hs: Vec<_> = (0..16)
            .map(|_| {
                let t = t.clone();
                std::thread::spawn(move || *t.get(Duration::from_secs(30)).0)
            })
            .collect();
        for h in hs {
            assert_eq!(h.join().unwrap(), 5);
        }
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}
