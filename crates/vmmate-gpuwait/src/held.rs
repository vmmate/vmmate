//! Commits held on the CPU until the step they depend on is done.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::Alive;
use crate::timeline::{
    EventSink, Owner, Refused, Release, Signaller, Ticket, Timeline, Watchdog, lock,
};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    released: u64,
    running: bool,
    /// Each job with the step it has to wait for, in the order of submission.
    jobs: VecDeque<(u64, Job)>,
}

#[derive(Default)]
struct Jobs {
    queue: Mutex<Queue>,
    idle: Condvar,
}

impl Jobs {
    /// Runs the jobs whose steps are released, in order and one at a time. If another thread is
    /// running them, that thread picks the new ones up.
    fn run(&self) {
        loop {
            let job = {
                let mut q = lock(&self.queue);
                if q.running {
                    return;
                }
                match q.jobs.front() {
                    Some((step, _)) if *step <= q.released => {}
                    _ => return,
                }
                q.running = true;
                q.jobs.pop_front()
            };
            if let Some((_, job)) = job {
                // the panic hook has reported it; the jobs behind it still have to run
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
            let mut q = lock(&self.queue);
            q.running = false;
            if q.jobs.is_empty() {
                self.idle.notify_all();
            }
        }
    }
}

impl EventSink for Jobs {
    fn value(&self) -> u64 {
        lock(&self.queue).released
    }

    fn advance(&self, value: u64) {
        lock(&self.queue).released = value;
    }

    fn advanced(&self) {
        self.run();
    }
}

/// The commits of one command queue, in order.
///
/// Work that depends on a CPU step goes through [`hold`](Self::hold); all other work of the same
/// queue goes through [`submit`](Self::submit), which runs it at once when nothing is held before it.
/// The closures run on whichever thread released the step, possibly the watchdog's, so they only
/// commit or drop a command buffer and never wait for the GPU or for another step.
///
/// It has a watchdog of its own, so a closure that takes long delays no GPU wait's time limit.
pub struct HeldCommits {
    watchdog: Watchdog,
    timeline: Arc<Timeline>,
    jobs: Arc<Jobs>,
    /// The last step added. Locked while a job is queued, which keeps steps and jobs in one order.
    last: Mutex<u64>,
}

impl HeldCommits {
    pub fn start() -> std::io::Result<Self> {
        let watchdog = Watchdog::start()?;
        let jobs = Arc::new(Jobs::default());
        Ok(Self {
            timeline: watchdog.timeline(jobs.clone()),
            watchdog,
            jobs,
            last: Mutex::new(0),
        })
    }

    /// An owner for the steps of one thread; see [`Owner`].
    pub fn owner(&self) -> Owner {
        self.watchdog.owner()
    }

    /// Holds `commit` until the returned signaller signals or the step ends some other way. `commit`
    /// gets the reason and decides: commit after `Signalled`, otherwise drop the command buffer (or
    /// commit it as a late frame). When this returns an error, `commit` has been dropped, not run.
    pub fn hold(
        &self,
        owner: &Owner,
        limit: Duration,
        commit: impl FnOnce(Release) + Send + 'static,
    ) -> Result<(Ticket, Signaller), Refused> {
        self.add(|t| t.register(owner, limit), commit)
    }

    /// [`hold`](Self::hold) for as long as there are signs of life ([`Alive`]).
    pub fn hold_alive(
        &self,
        owner: &Owner,
        alive: Alive,
        commit: impl FnOnce(Release) + Send + 'static,
    ) -> Result<(Ticket, Signaller), Refused> {
        self.add(|t| t.register_alive(owner, alive), commit)
    }

    fn add(
        &self,
        register: impl FnOnce(&Arc<Timeline>) -> Result<(Ticket, Signaller), Refused>,
        commit: impl FnOnce(Release) + Send + 'static,
    ) -> Result<(Ticket, Signaller), Refused> {
        let mut last = lock(&self.last);
        let (ticket, signaller) = register(&self.timeline)?;
        *last = ticket.value();
        let own = ticket.clone();
        let job = move || commit(own.release().unwrap_or(Release::Expired));
        lock(&self.jobs.queue)
            .jobs
            .push_back((ticket.value(), Box::new(job)));
        drop(last);
        // the limit may have passed before the job was queued
        self.jobs.run();
        Ok((ticket, signaller))
    }

    /// Runs `commit` after everything held or submitted before it. If nothing is, it runs before
    /// this returns, unless another thread is running jobs, which then runs this one next.
    pub fn submit(&self, commit: impl FnOnce() + Send + 'static) {
        let last = lock(&self.last);
        lock(&self.jobs.queue)
            .jobs
            .push_back((*last, Box::new(commit)));
        drop(last);
        self.jobs.run();
    }

    /// Waits until nothing is held or running; false when `limit` passed first. Call it before
    /// waiting for a command buffer to complete: one that is still held was never committed.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut q = lock(&self.jobs.queue);
        while q.running || !q.jobs.is_empty() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            q = self
                .jobs
                .idle
                .wait_timeout(q, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Runs what is still held, with `Release::Shutdown`, and refuses new steps. [`submit`](Self::submit)
    /// keeps working. Dropping it does the same.
    pub fn shutdown(&self) {
        self.watchdog.shutdown();
    }
}
