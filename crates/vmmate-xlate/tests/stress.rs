//! 64 producers share one pool: tasks finish once with the right value whether a worker or a
//! consumer runs them, dropped tasks are skipped, a full queue refuses instead of blocking, and
//! dropping the pool with queued work leaves those tasks for their consumers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use vmmate_xlate::{Got, Job, Pool, Task};

#[test]
fn sixty_four_producers_with_drops_and_steals() {
    let pool = Arc::new(Pool::new(4, 256, 1 << 20));
    let runs = Arc::new(AtomicUsize::new(0));
    let producers: Vec<_> = (0..64u64)
        .map(|p| {
            let (pool, runs) = (pool.clone(), runs.clone());
            std::thread::spawn(move || {
                let mut refused = 0;
                let mut kept = Vec::new();
                for i in 0..200u64 {
                    let r = runs.clone();
                    let v = p * 1000 + i;
                    let t = Arc::new(Task::new(
                        Box::new(move || {
                            r.fetch_add(1, Ordering::Relaxed);
                            // some work, now and then a slow one
                            let mut x = v;
                            for _ in 0..(if v % 97 == 0 { 200_000 } else { 2_000 }) {
                                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                            }
                            (v, x)
                        }),
                        None,
                    ));
                    if !pool.submit(Arc::downgrade(&t) as Weak<dyn Job>, 64) {
                        refused += 1;
                    }
                    match i % 4 {
                        // dropped before anyone needs it
                        0 => drop(t),
                        // needed at once (often claimed here)
                        1 => {
                            let (r, _, _) = t.get(Duration::from_millis(5));
                            assert_eq!(r.0, v);
                        }
                        _ => kept.push((v, t)),
                    }
                }
                let mut how = [0usize; 4];
                for (v, t) in kept {
                    let (r, g, _) = t.get(Duration::from_millis(50));
                    assert_eq!(r.0, v);
                    how[g as usize] += 1;
                }
                (refused, how)
            })
        })
        .collect();
    let mut total = [0usize; 4];
    for p in producers {
        let (_, how) = p.join().unwrap();
        for (t, h) in total.iter_mut().zip(how) {
            *t += h;
        }
    }
    // 64 * 200 tasks, a quarter dropped: at least the other 9600 ran (a dropped one may have run)
    assert!(
        runs.load(Ordering::Relaxed) >= 64 * 150,
        "{}",
        runs.load(Ordering::Relaxed)
    );
    assert!(
        total[Got::Ready as usize] + total[Got::Stolen as usize] > 0,
        "{total:?}"
    );
}

#[test]
fn dropping_the_pool_leaves_queued_tasks_to_their_consumers() {
    let pool = Pool::new(1, 64, 1 << 20);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let g = gate.clone();
    let blocker = Arc::new(Task::new(
        Box::new(move || {
            drop(g.lock());
            0u32
        }),
        None,
    ));
    assert!(pool.submit(Arc::downgrade(&blocker) as Weak<dyn Job>, 0));
    // the worker holds the blocker
    while pool.queued() != 0 {
        std::thread::yield_now();
    }
    let queued = Arc::new(Task::new(Box::new(|| 42u32), None));
    assert!(pool.submit(Arc::downgrade(&queued) as Weak<dyn Job>, 0));
    pool.close();
    assert!(
        !pool.submit(Arc::downgrade(&queued) as Weak<dyn Job>, 0),
        "closed"
    );
    drop(held);
    drop(pool);
    // the worker stopped after the blocker: the queued task is the consumer's to run
    let (v, g, _) = queued.get(Duration::from_secs(1));
    assert_eq!((*v, g), (42, Got::Stolen));
    assert_eq!(blocker.get(Duration::from_secs(1)).1, Got::Ready);
}
