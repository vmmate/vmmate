//! One compile per K1 at a time in a process. The first caller of a key leads; later callers
//! wait (at most [`WAIT`]) for it to finish, then look the cache up again. A key the calling
//! thread already leads (an ID3DInclude that compiles the same shader) is not waited for.

use super::key::Key;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// How long a waiter waits for the leader before compiling itself: a leader blocked on an app
/// lock the waiter holds must not hang both.
pub const WAIT: Duration = Duration::from_secs(2);

struct Flight {
    owner: ThreadId,
    done: Mutex<bool>,
    cv: Condvar,
}

#[derive(Default)]
pub struct Flights {
    m: Mutex<HashMap<Key, Arc<Flight>>>,
}

/// What [`Flights::enter`] decided.
pub enum Ticket<'a> {
    /// This caller compiles; dropping the guard releases the waiters.
    Leader(Guard<'a>),
    /// Another thread compiled the key (or the wait ran out): look it up again.
    Waited,
    /// This thread already leads the key: compile without waiting.
    Reentrant,
}

pub struct Guard<'a> {
    flights: &'a Flights,
    key: Key,
    flight: Arc<Flight>,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.flights
            .m
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        *self
            .flight
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.flight.cv.notify_all();
    }
}

impl Flights {
    pub fn enter(&self, key: &Key) -> Ticket<'_> {
        self.enter_for(key, WAIT)
    }

    pub fn enter_for(&self, key: &Key, wait: Duration) -> Ticket<'_> {
        let me = std::thread::current().id();
        let mut m = self.m.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(f) = m.get(key) {
            if f.owner == me {
                return Ticket::Reentrant;
            }
            let f = Arc::clone(f);
            drop(m);
            super::Stats::bump(&super::STATS.waits);
            let deadline = Instant::now() + wait;
            let mut done = f.done.lock().unwrap_or_else(PoisonError::into_inner);
            while !*done {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                done =
                    f.cv.wait_timeout(done, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
            }
            return Ticket::Waited;
        }
        let flight = Arc::new(Flight {
            owner: me,
            done: Mutex::new(false),
            cv: Condvar::new(),
        });
        m.insert(*key, Arc::clone(&flight));
        Ticket::Leader(Guard {
            flights: self,
            key: *key,
            flight,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn same_key_compiles_once() {
        let f = Flights::default();
        let compiled = AtomicU32::new(0);
        let stored = Mutex::new(false);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    loop {
                        if *stored.lock().unwrap() {
                            return;
                        }
                        match f.enter(&[1; 32]) {
                            Ticket::Leader(_g) => {
                                if *stored.lock().unwrap() {
                                    return;
                                }
                                compiled.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(50));
                                *stored.lock().unwrap() = true;
                                return;
                            }
                            Ticket::Waited => {}
                            Ticket::Reentrant => unreachable!(),
                        }
                    }
                });
            }
        });
        assert_eq!(compiled.load(Ordering::SeqCst), 1);
        assert!(f.m.lock().unwrap().is_empty());
    }

    #[test]
    fn mixed_keys_run_in_parallel() {
        let f = Flights::default();
        let inside = AtomicU32::new(0);
        let peak = AtomicU32::new(0);
        std::thread::scope(|s| {
            for n in 0..8u8 {
                let (f, inside, peak) = (&f, &inside, &peak);
                s.spawn(move || {
                    let Ticket::Leader(_g) = f.enter(&[n; 32]) else {
                        panic!("leader")
                    };
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                    inside.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(peak.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn reentrant_and_bounded_wait() {
        let f = Flights::default();
        let Ticket::Leader(g) = f.enter(&[2; 32]) else {
            panic!()
        };
        assert!(matches!(f.enter(&[2; 32]), Ticket::Reentrant));
        std::thread::scope(|s| {
            s.spawn(|| {
                let t = Instant::now();
                assert!(matches!(
                    f.enter_for(&[2; 32], Duration::from_millis(100)),
                    Ticket::Waited
                ));
                assert!(t.elapsed() >= Duration::from_millis(100));
            });
        });
        drop(g);
        assert!(matches!(f.enter(&[2; 32]), Ticket::Leader(_)));
    }
}
