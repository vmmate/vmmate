//! Host tests of the replay pool: results are taken in submission order whatever order the
//! workers finish in, every job runs exactly once, and a batch never hangs.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Pool, RunStats, Taken};

fn spawn(name: &str, f: Box<dyn FnOnce() + Send>) -> bool {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .is_ok()
}

/// A worker's state: its id and how many jobs it ran.
struct W {
    id: usize,
    ran: u32,
}

fn pool(workers: usize) -> Pool<W, (usize, usize)> {
    let ids = Arc::new(AtomicUsize::new(0));
    Pool::new(
        workers,
        spawn,
        Arc::new(move || {
            Some(W {
                id: ids.fetch_add(1, Ordering::Relaxed),
                ran: 0,
            })
        }),
    )
}

/// xorshift64*: deterministic per seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// What the submitter saw for each job, in the order it saw them.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Seen {
    Direct(usize),
    Done(usize, usize),
    Spoiled(usize),
}

type Job<'a> = dyn Fn(&mut W, usize) -> Option<(usize, usize)> + Sync + 'a;

fn run_batch(
    p: &Pool<W, (usize, usize)>,
    n: usize,
    eligible: &(dyn Fn(usize) -> bool + Sync),
    job: &Job<'_>,
) -> (Vec<Seen>, RunStats) {
    run_batch_gated(p, n, eligible, job, &|| {})
}

/// [`run_batch`], calling `before_direct` on the submitter before each job it runs itself.
fn run_batch_gated(
    p: &Pool<W, (usize, usize)>,
    n: usize,
    eligible: &(dyn Fn(usize) -> bool + Sync),
    job: &Job<'_>,
    before_direct: &dyn Fn(),
) -> (Vec<Seen>, RunStats) {
    let mut seen = Vec::new();
    let st = p.run(n, eligible, job, |i, t| {
        seen.push(match t {
            Taken::Direct => {
                before_direct();
                // the submitter replays a direct job itself: the workers get ahead meanwhile
                std::thread::sleep(Duration::from_micros(100));
                Seen::Direct(i)
            }
            Taken::Done((j, w)) => {
                assert_eq!(j, i, "a worker's result belongs to its own job");
                Seen::Done(i, w)
            }
            Taken::Spoiled => Seen::Spoiled(i),
        })
    });
    (seen, st)
}

fn index(s: &Seen) -> usize {
    match *s {
        Seen::Direct(i) | Seen::Done(i, _) | Seen::Spoiled(i) => i,
    }
}

#[test]
fn results_come_in_submission_order_whatever_finishes_first() {
    let p = pool(4);
    assert_eq!(p.workers(), 4);
    let n = 64;
    // a worker has started a job: until then the submitter runs none itself, so under load it
    // cannot take every job before a worker picks one up (at least one result is a worker's)
    let started = (Mutex::new(false), std::sync::Condvar::new());
    // later jobs finish first: job i sleeps (n - i) * 50 us
    let job = |w: &mut W, i: usize| {
        *started.0.lock().unwrap() = true;
        started.1.notify_all();
        std::thread::sleep(Duration::from_micros(((n - i) * 50) as u64));
        w.ran += 1;
        Some((i, w.id))
    };
    // bounded: a pool whose workers never start fails the test instead of hanging it
    let wait_for_a_worker = || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut s = started.0.lock().unwrap();
        while !*s {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no pool worker started a job within 60 s");
            s = started.1.wait_timeout(s, left).unwrap().0;
        }
    };
    let (seen, st) = run_batch_gated(&p, n, &|_| true, &job, &wait_for_a_worker);
    assert_eq!(
        seen.iter().map(index).collect::<Vec<_>>(),
        (0..n).collect::<Vec<_>>()
    );
    assert_eq!(st.parallel + st.direct, n as u32);
    assert_eq!(st.spoiled, 0);
    assert!(st.parallel > 0, "workers ran some jobs: {st:?}");
}

#[test]
fn ineligible_jobs_are_direct_and_never_reach_a_worker() {
    let p = pool(3);
    let ran = Mutex::new(Vec::new());
    let job = |_: &mut W, i: usize| {
        ran.lock().unwrap().push(i);
        Some((i, 0))
    };
    let (seen, _) = run_batch(&p, 40, &|i| !i.is_multiple_of(3), &job);
    for s in &seen {
        if index(s).is_multiple_of(3) {
            assert_eq!(*s, Seen::Direct(index(s)));
        }
    }
    assert!(ran.lock().unwrap().iter().all(|i| i % 3 != 0));
}

#[test]
fn every_job_runs_exactly_once() {
    let p = pool(4);
    let n = 500;
    let counts: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(0)).collect();
    let job = |_: &mut W, i: usize| {
        counts[i].fetch_add(1, Ordering::Relaxed);
        Some((i, 0))
    };
    for _ in 0..20 {
        let (seen, _) = run_batch(&p, n, &|_| true, &job);
        for s in &seen {
            // the submitter runs its Direct jobs itself
            if let Seen::Direct(i) = *s {
                counts[i].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    assert!(counts.iter().all(|c| c.load(Ordering::Relaxed) == 20));
}

#[test]
fn spoiled_and_panicking_jobs_come_back_spoiled_in_order() {
    let p = pool(2);
    let job = |_: &mut W, i: usize| {
        // keep the workers ahead of the submitter so they run these
        std::thread::sleep(Duration::from_micros(200));
        match i % 5 {
            1 => None,
            2 => panic!("job {i} panics (test)"),
            _ => Some((i, 0)),
        }
    };
    let (seen, st) = run_batch(&p, 50, &|_| true, &job);
    assert_eq!(
        seen.iter().map(index).collect::<Vec<_>>(),
        (0..50).collect::<Vec<_>>()
    );
    for s in &seen {
        if let Seen::Done(i, _) = *s {
            assert!(i % 5 != 1 && i % 5 != 2);
        }
    }
    assert_eq!(
        st.spoiled as usize,
        seen.iter()
            .filter(|s| matches!(s, Seen::Spoiled(_)))
            .count()
    );
}

#[test]
fn a_pool_without_workers_runs_everything_directly() {
    let p: Pool<W, (usize, usize)> = Pool::new(2, |_, _| false, Arc::new(|| None));
    assert_eq!(p.workers(), 0);
    let (seen, st) = run_batch(&p, 10, &|_| true, &|_, i| Some((i, 0)));
    assert_eq!(seen, (0..10).map(Seen::Direct).collect::<Vec<_>>());
    assert_eq!(st.direct, 10);
    // workers whose state cannot be made end; their jobs fall back to the submitter
    let p: Pool<W, (usize, usize)> = Pool::new(2, spawn, Arc::new(|| None));
    let (seen, _) = run_batch(&p, 10, &|_| true, &|_, i| Some((i, 0)));
    assert_eq!(seen, (0..10).map(Seen::Direct).collect::<Vec<_>>());
}

#[test]
fn the_job_may_borrow_from_the_stack_and_the_batch_is_released_on_return() {
    let p = pool(4);
    for round in 0..200 {
        let local = vec![round; 32];
        let job = |_: &mut W, i: usize| Some((i, local[i % local.len()]));
        let (seen, _) = run_batch(&p, 32, &|_| true, &job);
        for s in seen {
            if let Seen::Done(_, v) = s {
                assert_eq!(v, round);
            }
        }
        // `local` drops here: run() returned only after every worker left the batch
    }
}

/// Stress: random batch sizes, random eligibility, random job lengths and outcomes, random worker
/// counts. Every batch finishes (bounded), in order, every eligible job run at most once by a
/// worker and taken exactly once.
#[test]
fn stress_random_batches_finish_in_order() {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for workers in [1usize, 2, 3, 4, 8] {
        let p = pool(workers);
        for _ in 0..400 {
            assert!(Instant::now() < deadline, "stress ran past its time bound");
            let n = rng.below(48) as usize;
            let seed = rng.next();
            let eligible = move |i: usize| (seed >> (i % 64)) & 3 != 0;
            let worker_runs: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(0)).collect();
            let spin = rng.below(30);
            let job = |_: &mut W, i: usize| {
                worker_runs[i].fetch_add(1, Ordering::Relaxed);
                let r = (seed.rotate_left(i as u32) >> 7) % 97;
                if r < spin {
                    std::thread::sleep(Duration::from_micros(r * 3));
                }
                if r == 13 { None } else { Some((i, 0)) }
            };
            let (seen, st) = run_batch(&p, n, &eligible, &job);
            assert_eq!(
                seen.iter().map(index).collect::<Vec<_>>(),
                (0..n).collect::<Vec<_>>()
            );
            for (i, s) in seen.iter().enumerate() {
                let w = worker_runs[i].load(Ordering::Relaxed);
                match s {
                    Seen::Direct(_) => assert_eq!(w, 0, "job {i} taken direct but a worker ran it"),
                    Seen::Done(..) | Seen::Spoiled(_) => assert_eq!(w, 1, "job {i}"),
                }
                if !eligible(i) {
                    assert_eq!(*s, Seen::Direct(i));
                }
            }
            assert_eq!(
                (st.parallel + st.direct + st.spoiled) as usize,
                eligible_count(n, &eligible)
            );
        }
    }
}

fn eligible_count(n: usize, e: &dyn Fn(usize) -> bool) -> usize {
    (0..n).filter(|&i| e(i)).count()
}
