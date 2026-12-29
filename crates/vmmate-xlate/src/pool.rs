//! The worker pool: bounded, process-wide, utility QoS.

use crate::qos;
use crate::task::Task;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};

/// What a worker runs.
pub trait Job: Send + Sync {
    /// Runs the job unless another thread claimed it.
    fn run_if_queued(&self) -> bool;
}

impl<T: Send + Sync> Job for Task<T> {
    fn run_if_queued(&self) -> bool {
        Task::run_if_queued(self)
    }
}

/// Queued jobs the global pool holds at most, and their bytes (the copied bytecode).
pub const MAX_JOBS: usize = 8192;
pub const MAX_BYTES: usize = 64 << 20;
/// Worker stack (DXIL translation runs on its own 64 MiB scoped thread inside vmmate-dxil).
const STACK: usize = 8 << 20;

struct Queue {
    jobs: VecDeque<(Weak<dyn Job>, usize)>,
    bytes: usize,
    stop: bool,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
    max_jobs: usize,
    max_bytes: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

/// Workers for a CPU with `p` performance and `e` efficiency logical CPUs: the E cores, at least
/// 2, at most the P cores (M1 4+4 -> 4; M2 Pro 8+4 -> 4; M4 Max 12+4 -> 4; no perflevels -> 2).
pub fn worker_count(p: u32, e: u32) -> usize {
    e.clamp(2, p.max(2)) as usize
}

impl Pool {
    /// A pool of `workers` threads (those that could be spawned) and the given queue bounds.
    pub fn new(workers: usize, max_jobs: usize, max_bytes: usize) -> Pool {
        let shared = Arc::new(Shared {
            q: Mutex::new(Queue {
                jobs: VecDeque::new(),
                bytes: 0,
                stop: false,
            }),
            cv: Condvar::new(),
            max_jobs,
            max_bytes,
        });
        let threads = (0..workers)
            .filter_map(|i| {
                let s = shared.clone();
                std::thread::Builder::new()
                    .name(format!("vmmate-xlate-{i}"))
                    .stack_size(STACK)
                    .spawn(move || worker(&s))
                    .ok()
            })
            .collect();
        Pool { shared, threads }
    }

    /// The process's pool, made on first use ([`worker_count`] from vmmate-hostcaps).
    pub fn global() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| {
            let h = vmmate_hostcaps::host();
            let n = if h.perf_levels.is_empty() {
                2
            } else {
                worker_count(h.performance_cores(), h.efficiency_cores())
            };
            Pool::new(n, MAX_JOBS, MAX_BYTES)
        })
    }

    pub fn workers(&self) -> usize {
        self.threads.len()
    }

    /// Queues `job` (`bytes`: what it holds). False: no worker, or the queue is full; the caller
    /// runs it itself.
    pub fn submit(&self, job: Weak<dyn Job>, bytes: usize) -> bool {
        if self.threads.is_empty() {
            return false;
        }
        let mut q = self.shared.lock();
        if q.stop
            || q.jobs.len() >= self.shared.max_jobs
            || q.bytes.saturating_add(bytes) > self.shared.max_bytes
        {
            return false;
        }
        q.bytes += bytes;
        q.jobs.push_back((job, bytes));
        drop(q);
        self.shared.cv.notify_one();
        true
    }

    /// Jobs waiting for a worker.
    pub fn queued(&self) -> usize {
        self.shared.lock().jobs.len()
    }
}

impl Pool {
    /// Takes no more jobs; the workers stop after their current one. Queued tasks stay unclaimed,
    /// so whoever needs one runs it ([`Task::get`]).
    pub fn close(&self) {
        self.shared.lock().stop = true;
        self.shared.cv.notify_all();
    }
}

impl Drop for Pool {
    /// [`Pool::close`], then waits for the workers.
    fn drop(&mut self) {
        self.close();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn worker(s: &Shared) {
    qos::set_utility();
    loop {
        let job = {
            let mut q = s.lock();
            loop {
                if q.stop {
                    return;
                }
                if let Some((job, bytes)) = q.jobs.pop_front() {
                    q.bytes -= bytes;
                    break job;
                }
                q = s.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        // dropped meanwhile: nobody needs it
        if let Some(job) = job.upgrade() {
            job.run_if_queued();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn worker_count_follows_the_e_cores_within_bounds() {
        assert_eq!(worker_count(4, 4), 4);
        assert_eq!(worker_count(8, 4), 4);
        assert_eq!(worker_count(12, 4), 4);
        assert_eq!(worker_count(4, 0), 2);
        assert_eq!(worker_count(2, 6), 2);
        assert_eq!(worker_count(1, 1), 2);
        assert_eq!(worker_count(6, 12), 6);
    }

    fn task(n: &Arc<AtomicUsize>) -> Arc<Task<usize>> {
        let n = n.clone();
        Arc::new(Task::new(
            Box::new(move || n.fetch_add(1, Ordering::SeqCst)),
            None,
        ))
    }

    #[test]
    fn bounds_refuse_and_no_workers_refuses() {
        let none = Pool::new(0, 8, 1024);
        let n = Arc::new(AtomicUsize::new(0));
        let t = task(&n);
        let w: Weak<dyn Job> = Arc::downgrade(&t) as Weak<dyn Job>;
        assert!(!none.submit(w, 1));
        // a blocked worker, so the queue fills
        let pool = Pool::new(1, 2, 100);
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let g = gate.clone();
        let blocker = Arc::new(Task::new(
            Box::new(move || {
                drop(g.lock());
            }),
            None,
        ));
        assert!(pool.submit(Arc::downgrade(&blocker) as Weak<dyn Job>, 0));
        while pool.queued() != 0 {
            std::thread::yield_now();
        }
        let a = task(&n);
        let b = task(&n);
        let c = task(&n);
        assert!(pool.submit(Arc::downgrade(&a) as Weak<dyn Job>, 60));
        assert!(
            !pool.submit(Arc::downgrade(&b) as Weak<dyn Job>, 60),
            "bytes"
        );
        assert!(pool.submit(Arc::downgrade(&b) as Weak<dyn Job>, 40));
        assert!(!pool.submit(Arc::downgrade(&c) as Weak<dyn Job>, 0), "jobs");
        drop(held);
        for t in [&a, &b] {
            t.get(Duration::from_secs(30));
        }
        assert_eq!(c.get(Duration::from_secs(30)).1, crate::Got::Stolen);
        assert_eq!(n.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_dropped_task_is_skipped_and_drop_stops_the_workers() {
        let pool = Pool::new(1, 64, 1 << 20);
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let g = gate.clone();
        let blocker = Arc::new(Task::new(
            Box::new(move || {
                drop(g.lock());
            }),
            None,
        ));
        assert!(pool.submit(Arc::downgrade(&blocker) as Weak<dyn Job>, 0));
        let n = Arc::new(AtomicUsize::new(0));
        let dropped = task(&n);
        assert!(pool.submit(Arc::downgrade(&dropped) as Weak<dyn Job>, 1));
        drop(dropped);
        let kept = task(&n);
        assert!(pool.submit(Arc::downgrade(&kept) as Weak<dyn Job>, 1));
        drop(held);
        kept.get(Duration::from_secs(30));
        assert_eq!(n.load(Ordering::SeqCst), 1, "only the kept task ran");
        drop(pool);
    }
}
