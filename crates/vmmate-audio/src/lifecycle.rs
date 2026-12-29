//! The host's bookkeeping that needs no CoreAudio, so its tests run on every platform: the
//! threads PROCESS_DETACH must wait for (`Tracker`), and the floor a refused I/O buffer size
//! puts under the plan for a while (`RefusalFloor`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long `Tracker::spawn` waits for the thread list: a thread that died holding it (an
/// application thread ended by TerminateThread inside a spawn) never lets go.
pub const SPAWN_LOCK_WAIT: Duration = Duration::from_millis(500);

/// Why `Tracker::spawn` did not start a thread.
#[derive(Debug)]
pub enum Refused<F> {
    /// PROCESS_DETACH came
    Closed,
    /// the thread list stayed locked past `SPAWN_LOCK_WAIT`: the job comes back, for the caller to
    /// run on a thread of its own (untracked) rather than inline
    Busy(F),
    /// the thread could not be made
    Os(std::io::Error),
}

/// What `Tracker::close` left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Left {
    /// tracked threads still running at the bound
    pub running: usize,
    /// the thread list stayed locked for the whole bound (its holder died): its threads were not
    /// waited for
    pub list_locked: bool,
}

/// The threads that can be running this library's code when PROCESS_DETACH comes, so it can wait
/// for them; `close` refuses later ones, so none escapes the wait. The list's lock is only ever
/// waited for with a bound, so a holder that died hangs neither a later spawn nor the close.
pub struct Tracker {
    threads: Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracker {
    pub const fn new() -> Tracker {
        Tracker {
            threads: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        }
    }

    fn lock_within(&self, bound: Duration) -> Option<MutexGuard<'_, Vec<JoinHandle<()>>>> {
        let deadline = Instant::now() + bound;
        loop {
            match self.threads.try_lock() {
                Ok(g) => return Some(g),
                Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Runs `f` on a tracked thread. Closed, or the thread not made: `f` is dropped on this
    /// thread, what it owned with it. Busy: `f` comes back.
    pub fn spawn<F: FnOnce() + Send + 'static>(&self, name: &str, f: F) -> Result<(), Refused<F>> {
        let Some(mut g) = self.lock_within(SPAWN_LOCK_WAIT) else {
            // after PROCESS_DETACH a job is dropped, never turned into an untracked thread
            if self.closed.load(Ordering::SeqCst) {
                return Err(Refused::Closed);
            }
            return Err(Refused::Busy(f));
        };
        // SeqCst with close's store: a spawn that gets the list after close set the flag sees it,
        // one that got it before has its thread in the list close takes
        if self.closed.load(Ordering::SeqCst) {
            return Err(Refused::Closed);
        }
        let h = std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .map_err(Refused::Os)?;
        g.retain(|t| !t.is_finished());
        g.push(h);
        Ok(())
    }

    /// No more threads; waits up to `bound` in all for those running and joins them (a join, not
    /// only the flag: the thread has then left this library's code too).
    pub fn close(&self, bound: Duration) -> Left {
        let deadline = Instant::now() + bound;
        self.closed.store(true, Ordering::SeqCst);
        let Some(mut g) = self.lock_within(bound) else {
            return Left {
                running: 0,
                list_locked: true,
            };
        };
        let mut left = std::mem::take(&mut *g);
        drop(g);
        loop {
            let (done, running): (Vec<_>, Vec<_>) = left.into_iter().partition(|t| t.is_finished());
            for t in done {
                let _ = t.join();
            }
            left = running;
            if left.is_empty() || Instant::now() >= deadline {
                return Left {
                    running: left.len(),
                    list_locked: false,
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// How long the first refusal holds the plan at what the device kept, in ns; each refusal in a row
/// doubles it.
pub const REFUSAL_HOLD_NS: u64 = 1_000_000_000;
/// Refusals in a row that are probed again (holds of 1, 2, 4, 8, 16 and 32 s); after these the
/// floor stays until the device changes (a device that never takes the size is not asked again).
pub const REFUSAL_PROBES: u32 = 6;

/// A device refused an I/O buffer size inside its range: the plan stays at what it kept for a
/// while, then asks for the planned size again. A refusal can be transient (another client on the
/// device, a reconfiguration under way), so it is not taken as the device's floor for good.
pub struct RefusalFloor {
    frames: AtomicU32,
    /// the floor holds until this time (ns); 0 none, u64::MAX for good
    until_ns: AtomicU64,
    refusals: AtomicU32,
}

impl Default for RefusalFloor {
    fn default() -> Self {
        Self::new()
    }
}

impl RefusalFloor {
    pub const fn new() -> RefusalFloor {
        RefusalFloor {
            frames: AtomicU32::new(0),
            until_ns: AtomicU64::new(0),
            refusals: AtomicU32::new(0),
        }
    }

    /// A size was refused at `now_ns`; the device kept `kept` frames.
    pub fn refused(&self, kept: u32, now_ns: u64) {
        let n = self
            .refusals
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let until = if n > REFUSAL_PROBES {
            u64::MAX
        } else {
            now_ns.saturating_add(REFUSAL_HOLD_NS << (n - 1))
        };
        self.frames.store(kept, Ordering::Release);
        self.until_ns.store(until, Ordering::Release);
    }

    /// The device took `frames`: the refusals are no longer in a row, so their count starts again;
    /// below the floor, the floor is over too.
    pub fn accepted(&self, frames: u32) {
        self.refusals.store(0, Ordering::Release);
        if self.until_ns.load(Ordering::Acquire) != 0
            && frames < self.frames.load(Ordering::Acquire)
        {
            self.reset();
        }
    }

    /// A new device (or a rebuilt unit): nothing it refused is known.
    pub fn reset(&self) {
        self.until_ns.store(0, Ordering::Release);
        self.frames.store(0, Ordering::Release);
        self.refusals.store(0, Ordering::Release);
    }

    /// The least the plan may ask for at `now_ns`, 0 for no floor.
    pub fn floor(&self, now_ns: u64) -> u32 {
        if now_ns < self.until_ns.load(Ordering::Acquire) {
            self.frames.load(Ordering::Acquire)
        } else {
            0
        }
    }

    /// When the held floor ends and the planned size should be asked for again: Some while a floor
    /// that will end holds at `now_ns`.
    pub fn probe_at(&self, now_ns: u64) -> Option<u64> {
        let until = self.until_ns.load(Ordering::Acquire);
        (until != u64::MAX && now_ns < until).then_some(until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn the_tracker_waits_with_a_bound_and_refuses_late_threads() {
        let t = Tracker::new();
        let release = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicU32::new(0));
        let (r, n) = (release.clone(), ran.clone());
        assert!(
            t.spawn("audio-test", move || {
                while !r.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                n.fetch_add(1, Ordering::AcqRel);
            })
            .is_ok()
        );
        let n = ran.clone();
        assert!(
            t.spawn("audio-test", move || {
                n.fetch_add(1, Ordering::AcqRel);
            })
            .is_ok()
        );
        // a thread that does not end: the wait ends anyway, and that one is reported
        let started = Instant::now();
        let left = t.close(Duration::from_millis(30));
        assert_eq!(
            left,
            Left {
                running: 1,
                list_locked: false
            }
        );
        assert!(started.elapsed() >= Duration::from_millis(30));
        // closed: a thread asked for now never runs
        let n = ran.clone();
        assert!(matches!(
            t.spawn("audio-test", move || {
                n.fetch_add(100, Ordering::AcqRel);
            }),
            Err(Refused::Closed)
        ));
        release.store(true, Ordering::Release);
        let t2 = Tracker::new();
        let n = ran.clone();
        assert!(
            t2.spawn("audio-test", move || {
                std::thread::sleep(Duration::from_millis(5));
                n.fetch_add(1, Ordering::AcqRel);
            })
            .is_ok()
        );
        // joined when close returns: its work is done
        assert_eq!(t2.close(Duration::from_secs(5)).running, 0);
        assert!(ran.load(Ordering::Acquire) >= 2);
        assert!(ran.load(Ordering::Acquire) < 100);
    }

    /// backlog 103 (host.rs:134): a thread that died holding the list (here a guard leaked on
    /// purpose, as TerminateThread inside a spawn leaves it) hangs neither spawn nor close.
    #[test]
    fn a_dead_holder_of_the_list_hangs_nothing() {
        let t: &'static Tracker = Box::leak(Box::new(Tracker::new()));
        assert!(t.spawn("audio-test", || {}).is_ok());
        std::mem::forget(t.threads.lock().unwrap());
        let started = Instant::now();
        let n = Arc::new(AtomicU32::new(0));
        let n2 = n.clone();
        // the job comes back, still to run
        match t.spawn("audio-test", move || {
            n2.fetch_add(1, Ordering::AcqRel);
        }) {
            Err(Refused::Busy(f)) => f(),
            _ => panic!("not refused as busy"),
        }
        assert_eq!(n.load(Ordering::Acquire), 1);
        assert!(started.elapsed() >= SPAWN_LOCK_WAIT);
        let started = Instant::now();
        assert_eq!(
            t.close(Duration::from_millis(50)),
            Left {
                running: 0,
                list_locked: true
            }
        );
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(50) && took < Duration::from_secs(5));
        // closed even though the list was out of reach, and a later job is refused, not handed back
        assert!(t.closed.load(Ordering::SeqCst));
        assert!(matches!(t.spawn("audio-test", || {}), Err(Refused::Closed)));
    }

    /// A close that runs while a spawn is under way: the new thread is either refused or waited
    /// for, never missed.
    #[test]
    fn a_spawn_racing_the_close_is_waited_for_or_refused() {
        for _ in 0..200 {
            let t = Arc::new(Tracker::new());
            let done = Arc::new(AtomicBool::new(false));
            let (t2, d2) = (t.clone(), done.clone());
            let spawner = std::thread::spawn(move || {
                t2.spawn("audio-test", move || {
                    std::thread::sleep(Duration::from_millis(2));
                    d2.store(true, Ordering::Release);
                })
                .is_ok()
            });
            let left = t.close(Duration::from_secs(5));
            let started = spawner.join().unwrap();
            assert_eq!(left.running, 0);
            assert!(
                !started || done.load(Ordering::Acquire),
                "a thread escaped the close"
            );
        }
    }

    const S: u64 = 1_000_000_000;

    /// backlog 103 (host.rs:454): a refusal raises the floor for a while, longer each time in a
    /// row, then lets the plan probe down again; a size taken below it ends it.
    #[test]
    fn a_refusal_decays_and_is_probed_again() {
        let f = RefusalFloor::new();
        assert_eq!(f.floor(0), 0);
        assert_eq!(f.probe_at(0), None);
        f.refused(512, 10 * S);
        assert_eq!(f.floor(10 * S), 512);
        assert_eq!(f.floor(11 * S - 1), 512);
        assert_eq!(f.probe_at(10 * S), Some(11 * S));
        // the hold is over: the plan may go lower and asks again
        assert_eq!(f.floor(11 * S), 0);
        assert_eq!(f.probe_at(11 * S), None);
        // refused again: twice as long, then four times
        f.refused(512, 11 * S);
        assert_eq!(f.probe_at(11 * S), Some(13 * S));
        assert_eq!(f.floor(13 * S - 1), 512);
        f.refused(480, 13 * S);
        assert_eq!(f.floor(13 * S), 480);
        assert_eq!(f.probe_at(13 * S), Some(17 * S));
        // a size at or above the floor keeps the floor, but the refusals are no longer in a row
        f.accepted(480);
        assert_eq!(f.floor(14 * S), 480);
        f.refused(480, 13 * S);
        assert_eq!(f.probe_at(13 * S), Some(14 * S));
        // taken below it: over, and the next refusal holds 1 s again
        f.accepted(240);
        assert_eq!(f.floor(14 * S), 0);
        f.refused(512, 20 * S);
        assert_eq!(f.probe_at(20 * S), Some(21 * S));
        f.reset();
        assert_eq!(f.floor(20 * S), 0);
    }

    /// A device that never takes the size is asked again REFUSAL_PROBES times, then left alone.
    #[test]
    fn a_device_that_keeps_refusing_is_left_alone() {
        let f = RefusalFloor::new();
        let mut now = 0;
        let mut holds = Vec::new();
        for _ in 0..REFUSAL_PROBES {
            f.refused(512, now);
            let at = f.probe_at(now).expect("probed again");
            holds.push((at - now) / S);
            now = at;
            assert_eq!(f.floor(now), 0);
        }
        assert_eq!(holds, [1, 2, 4, 8, 16, 32]);
        f.refused(512, now);
        assert_eq!(f.probe_at(now), None);
        assert_eq!(f.floor(u64::MAX - 1), 512);
        // a new device starts over
        f.reset();
        f.refused(512, now);
        assert_eq!(f.probe_at(now), Some(now + S));
    }
}
