//! Steps released in order, and the thread that ends the ones nobody signals.

use std::collections::{BinaryHeap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{Alive, MAX_LIMIT};

/// The state behind a poisoned lock is still valid here (every update is complete before anything
/// that can panic), and giving up on it would leave waits open.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a timeline moves forward: a Metal shared event, a queue of held commits, or a test's mock.
///
/// Nothing else may move it. The GPU in particular must signal a different event.
pub trait EventSink: Send + Sync + 'static {
    /// The current value; read once, when the timeline is made.
    fn value(&self) -> u64;
    /// Moves the value up. Calls never overlap and each value is larger than the one before.
    /// Called with the timeline locked, so it must not block or use the timeline.
    fn advance(&self, value: u64);
    /// Called after `advance` with nothing locked.
    fn advanced(&self) {}
}

/// How a step ended. Only `Signalled` means that its CPU work was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Release {
    Signalled = 1,
    Expired = 2,
    Abandoned = 3,
    Shutdown = 4,
}

/// Write-once record of a step's end, shared by its ticket, its signaller and the timeline.
#[derive(Clone, Default)]
struct Outcome(Arc<AtomicU8>);

impl Outcome {
    fn get(&self) -> Option<Release> {
        match self.0.load(Ordering::Acquire) {
            0 => None,
            1 => Some(Release::Signalled),
            2 => Some(Release::Expired),
            3 => Some(Release::Abandoned),
            _ => Some(Release::Shutdown),
        }
    }

    fn settle(&self, how: Release) {
        let _ = self
            .0
            .compare_exchange(0, how as u8, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Why a wait was not registered. No command buffer may wait for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The watchdog has shut down.
    Closed,
    /// The owner belongs to another watchdog, which could not release the wait.
    OtherWatchdog,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Closed => "the watchdog has shut down",
            Refused::OtherWatchdog => "the owner belongs to another watchdog",
        })
    }
}

impl std::error::Error for Refused {}

/// The numbered steps of one event.
pub struct Timeline {
    shared: Arc<Shared>,
    sink: Arc<dyn EventSink>,
    steps: Mutex<Steps>,
}

struct Steps {
    /// The value the sink has. Steps up to here are released.
    released: u64,
    /// The steps after `released`, one per value.
    open: VecDeque<Outcome>,
}

impl Timeline {
    fn add(&self) -> (u64, Outcome) {
        let mut s = lock(&self.steps);
        let outcome = Outcome::default();
        s.open.push_back(outcome.clone());
        (s.released + s.open.len() as u64, outcome)
    }

    /// Settles step `value` unless it is settled already, then releases every step that has none
    /// open before it. `overdue` also expires the open steps before `value`, so that `value` is
    /// released now.
    fn settle(&self, value: u64, how: Release, overdue: bool) {
        let mut s = lock(&self.steps);
        let Some(index) = value.checked_sub(s.released + 1) else {
            return;
        };
        let index = index as usize;
        if overdue {
            for step in s.open.range(..index) {
                step.settle(Release::Expired);
            }
        }
        s.open[index].settle(how);
        let before = s.released;
        while s.open.front().is_some_and(|step| step.get().is_some()) {
            s.open.pop_front();
            s.released += 1;
        }
        // The outcomes are recorded before the value moves: whoever sees the value also sees them.
        if s.released > before {
            self.sink.advance(s.released);
            drop(s);
            self.sink.advanced();
        }
    }

    fn is_released(&self, value: u64) -> bool {
        lock(&self.steps).released >= value
    }

    /// Adds a step that ends within `limit` (at most [`MAX_LIMIT`]) from now, whatever happens to the
    /// signaller. The step also ends when `owner` is dropped.
    pub fn register(
        self: &Arc<Self>,
        owner: &Owner,
        limit: Duration,
    ) -> Result<(Ticket, Signaller), Refused> {
        self.add_wait(owner, limit, None)
    }

    /// [`register`](Self::register) with a limit that counts from the last sign of life
    /// ([`Alive`]). A step behind other open ones is not judged before them.
    pub fn register_alive(
        self: &Arc<Self>,
        owner: &Owner,
        mut alive: Alive,
    ) -> Result<(Ticket, Signaller), Refused> {
        alive.limit = alive.limit.min(MAX_LIMIT);
        self.add_wait(owner, alive.limit, Some(alive))
    }

    fn add_wait(
        self: &Arc<Self>,
        owner: &Owner,
        limit: Duration,
        alive: Option<Alive>,
    ) -> Result<(Ticket, Signaller), Refused> {
        if !Arc::ptr_eq(&self.shared, &owner.shared) {
            return Err(Refused::OtherWatchdog);
        }
        let at = Instant::now() + limit.min(MAX_LIMIT);
        let mut r = lock(&self.shared.registry);
        if r.closed {
            return Err(Refused::Closed);
        }
        let (value, outcome) = self.add();
        let first = r.waits.peek().is_none_or(|w| at < w.at);
        r.waits.push(Wait {
            at,
            owner: owner.id,
            value,
            timeline: self.clone(),
            alive,
        });
        drop(r);
        if first {
            self.shared.changed.notify_one();
        }
        Ok((
            Ticket {
                value,
                outcome: outcome.clone(),
            },
            Signaller {
                timeline: self.clone(),
                value,
                outcome,
            },
        ))
    }
}

/// The waiting side of a step.
#[derive(Clone)]
pub struct Ticket {
    value: u64,
    outcome: Outcome,
}

impl Ticket {
    /// The event value that releases the step.
    pub fn value(&self) -> u64 {
        self.value
    }

    /// How the step ended; None while it is open. Never changes once set, and is set before the
    /// event reaches [`value`](Self::value).
    pub fn release(&self) -> Option<Release> {
        self.outcome.get()
    }
}

/// The signalling side of a step. Dropping it unsignalled, as a panic does, abandons the step at
/// once instead of leaving it to the time limit.
#[must_use = "dropping the signaller abandons the step"]
pub struct Signaller {
    timeline: Arc<Timeline>,
    value: u64,
    outcome: Outcome,
}

impl Signaller {
    /// Reports the CPU step as done. Returns how the step ended: anything but `Signalled` means the
    /// signal came too late and changed nothing.
    pub fn signal(self) -> Release {
        self.timeline.settle(self.value, Release::Signalled, false);
        self.outcome.get().unwrap_or(Release::Signalled)
    }
}

impl Drop for Signaller {
    fn drop(&mut self) {
        // does nothing after a signal: a step is settled once
        self.timeline.settle(self.value, Release::Abandoned, false);
    }
}

struct Wait {
    at: Instant,
    owner: u64,
    value: u64,
    timeline: Arc<Timeline>,
    alive: Option<Alive>,
}

/// The earliest deadline is the greatest, for `BinaryHeap`.
impl Ord for Wait {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.at.cmp(&self.at)
    }
}

impl PartialOrd for Wait {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Wait {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at
    }
}

impl Eq for Wait {}

#[derive(Default)]
struct Registry {
    closed: bool,
    owners: u64,
    /// Every wait that may be unreleased. A released one leaves when it reaches the top.
    waits: BinaryHeap<Wait>,
}

impl Registry {
    /// When to look at a due wait again; None: it is over. A step releases the ones before it when
    /// it expires, so while one of those may still be alive, this one waits for the verdict on it.
    fn again(&self, w: &mut Wait, now: Instant) -> Option<Instant> {
        let alive = w.alive.as_mut()?;
        let before = self
            .waits
            .iter()
            .filter(|o| o.value < w.value && Arc::ptr_eq(&o.timeline, &w.timeline))
            .filter(|o| !o.timeline.is_released(o.value))
            .map(|o| o.at)
            .max();
        match before {
            Some(at) => Some(at.max(now) + Duration::from_millis(1)),
            None => alive.left().map(|left| now + left),
        }
    }
}

/// Lock order: the registry, then a timeline's steps. Neither is held around `EventSink::advanced`.
#[derive(Default)]
struct Shared {
    registry: Mutex<Registry>,
    changed: Condvar,
}

impl Shared {
    /// Refuses new waits and releases the open ones.
    fn close(&self) {
        let waits = {
            let mut r = lock(&self.registry);
            r.closed = true;
            std::mem::take(&mut r.waits)
        };
        self.changed.notify_all();
        for w in waits {
            w.timeline.settle(w.value, Release::Shutdown, false);
        }
    }

    /// Blocks until waits are due and removes them; None once closed.
    fn next_due(&self) -> Option<Vec<Wait>> {
        let mut r = lock(&self.registry);
        loop {
            if r.closed {
                return None;
            }
            let now = Instant::now();
            let mut due = Vec::new();
            while let Some(top) = r.waits.peek() {
                let released = top.timeline.is_released(top.value);
                if !released && top.at > now {
                    break;
                }
                let Some(mut w) = r.waits.pop() else {
                    break;
                };
                if released {
                    continue;
                }
                match r.again(&mut w, now) {
                    Some(at) => {
                        w.at = at;
                        r.waits.push(w);
                    }
                    None => due.push(w),
                }
            }
            if !due.is_empty() {
                return Some(due);
            }
            r = match r.waits.peek().map(|w| w.at.saturating_duration_since(now)) {
                Some(left) => {
                    self.changed
                        .wait_timeout(r, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self.changed.wait(r).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

/// Releases everything if the watchdog thread ends for any reason.
struct CloseOnExit(Arc<Shared>);

impl Drop for CloseOnExit {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The thread that ends overdue waits.
///
/// It runs [`EventSink`] code, so a sink that blocks would delay the others: give work that is not
/// under this crate's control a watchdog of its own, as [`HeldCommits`](crate::HeldCommits) does.
pub struct Watchdog {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Watchdog {
    /// Starts the thread. On an error there is no watchdog, and so no way to register a wait.
    pub fn start() -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let guard = CloseOnExit(shared.clone());
        let thread = std::thread::Builder::new()
            .name("gpu-wait-watchdog".into())
            .spawn(move || {
                raise_priority();
                while let Some(due) = guard.0.next_due() {
                    for w in due {
                        // a sink that panics must not take the other waits with it
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            w.timeline.settle(w.value, Release::Expired, true);
                        }));
                    }
                }
            })?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// A timeline over `sink`, starting from its current value.
    pub fn timeline(&self, sink: Arc<dyn EventSink>) -> Arc<Timeline> {
        Arc::new(Timeline {
            shared: self.shared.clone(),
            steps: Mutex::new(Steps {
                released: sink.value(),
                open: VecDeque::new(),
            }),
            sink,
        })
    }

    /// A new owner; keep one on the stack of each thread that has to signal.
    pub fn owner(&self) -> Owner {
        let mut r = lock(&self.shared.registry);
        r.owners += 1;
        Owner {
            shared: self.shared.clone(),
            id: r.owners,
        }
    }

    /// Releases every open wait, refuses new ones and stops the thread. Call it before the queues
    /// and the device go away. Dropping the watchdog does the same.
    pub fn shutdown(&self) {
        self.shared.close();
        let thread = lock(&self.thread).take();
        if let Some(t) = thread
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Ties waits to the life of a thread: when it is dropped, by a return or a panic, every wait
/// registered with it that is still open is abandoned. Bind it to a name: an owner made inside a
/// call's arguments ends with the statement, and its waits with it.
pub struct Owner {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let mine: Vec<(Arc<Timeline>, u64)> = lock(&self.shared.registry)
            .waits
            .iter()
            .filter(|w| w.owner == self.id)
            .map(|w| (w.timeline.clone(), w.value))
            .collect();
        for (timeline, value) in mine {
            timeline.settle(value, Release::Abandoned, false);
        }
    }
}

/// The deadlines have to hold on a busy machine too.
fn raise_priority() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's scheduling class; the arguments are valid.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}
