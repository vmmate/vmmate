//! Completion ordering for CPU-side signals.

use std::collections::{BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::timeline::{EventSink, lock};

/// A completion callback run once its entry and every entry before it have ended.
pub type Action = Box<dyn FnOnce() + Send>;

struct Entry {
    id: u64,
    ended: bool,
    actions: Vec<Action>,
}

#[derive(Default)]
struct EndState {
    next: u64,
    running: bool,
    entries: VecDeque<Entry>,
}

/// Runs each pushed entry's actions in push order once that entry and every entry pushed before it
/// have ended.
#[derive(Default)]
pub struct EndOrder {
    state: Mutex<EndState>,
    ended: Condvar,
}

impl EndOrder {
    /// Adds an entry with `actions` and returns its id.
    pub fn push(&self, actions: Vec<Action>) -> u64 {
        let mut s = lock(&self.state);
        s.next += 1;
        let id = s.next;
        s.entries.push_back(Entry {
            id,
            ended: false,
            actions,
        });
        id
    }

    /// Marks `id` ended and runs any ready prefix of actions in push order, each once, with the
    /// lock released. Unknown or already-ended ids do nothing.
    pub fn end(&self, id: u64) {
        let mut s = lock(&self.state);
        let Some(first) = s.entries.front().map(|e| e.id) else {
            return;
        };
        let Some(index) = id.checked_sub(first).and_then(|i| usize::try_from(i).ok()) else {
            return;
        };
        let Some(entry) = s.entries.get_mut(index) else {
            return;
        };
        if entry.ended {
            return;
        }
        entry.ended = true;
        self.ended.notify_all();
        if s.running || !s.entries.front().is_some_and(|e| e.ended) {
            return;
        }
        s.running = true;
        loop {
            let Some(actions) = s
                .entries
                .front()
                .is_some_and(|e| e.ended)
                .then(|| s.entries.pop_front().map(|e| e.actions))
                .flatten()
            else {
                s.running = false;
                return;
            };
            drop(s);
            for action in actions {
                // the panic hook has reported it; the actions behind it still have to run
                let _ = catch_unwind(AssertUnwindSafe(action));
            }
            s = lock(&self.state);
        }
    }
}

impl EndOrder {
    /// The first entry before `id` that has not ended.
    fn open_before(&self, id: u64) -> Option<u64> {
        let s = lock(&self.state);
        s.entries
            .iter()
            .take_while(|e| e.id < id)
            .find(|e| !e.ended)
            .map(|e| e.id)
    }

    /// Waits until every entry before `id` has ended; false when `limit` passed first. For the rare
    /// step that must not start beside earlier work.
    pub fn wait_before(&self, id: u64, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut s = lock(&self.state);
        while s.entries.iter().take_while(|e| e.id < id).any(|e| !e.ended) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            s = self
                .ended
                .wait_timeout(s, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

/// The time limit of [`EndOrder::wait_before`] for a whole queue: it counts for the entry that is
/// in the way, once for all waits behind that entry, and starts anew when another one is in the
/// way. [`close`](Self::close) caps everything after it, for a shutdown.
#[derive(Default)]
pub struct Grace {
    state: Mutex<GraceState>,
}

#[derive(Default)]
struct GraceState {
    /// The entry in the way and since when.
    open: Option<(u64, Instant)>,
    cap: Option<Instant>,
}

impl Grace {
    /// Waits until every entry before `id` has ended; false when one of them took longer than
    /// `limit` since it was first in the way.
    pub fn wait_before(&self, order: &EndOrder, id: u64, limit: Duration) -> bool {
        self.wait_before_for(order, id, || limit)
    }

    /// Waits until every entry before `id` has ended; false when one of them took longer than
    /// `limit()` since it was first in the way, asking for the limit each round.
    pub fn wait_before_for(&self, order: &EndOrder, id: u64, limit: impl Fn() -> Duration) -> bool {
        const SLICE: Duration = Duration::from_millis(250);
        while let Some(open) = order.open_before(id) {
            let now = Instant::now();
            let lim = limit();
            let end = {
                let mut g = lock(&self.state);
                let since = match g.open {
                    Some((o, since)) if o == open => since,
                    _ => now,
                };
                g.open = Some((open, since));
                match (g.cap, since.checked_add(lim)) {
                    (Some(cap), Some(b)) => Some(cap.min(b)),
                    (Some(cap), None) => Some(cap),
                    (None, b) => b,
                }
            };
            let slice = match end {
                Some(end) if now >= end => return false,
                Some(end) => (end - now).min(SLICE),
                None => SLICE,
            };
            order.wait_before(open + 1, slice);
        }
        true
    }

    /// No wait lasts past `end`, including one that is blocking already (within one 250 ms slice).
    pub fn close(&self, end: Instant) {
        lock(&self.state).cap = Some(end);
    }
}

struct SerialState {
    /// Highest contiguous serial reached; matches the sink's value.
    reached: u64,
    /// Finished serials waiting for a lower serial to finish first.
    done: BTreeSet<u64>,
}

/// Advances an [`EventSink`] monotonically as numbered serials (1, 2, 3, ...) finish in any order.
pub struct Serials<S: EventSink> {
    sink: S,
    state: Mutex<SerialState>,
}

impl<S: EventSink> Serials<S> {
    /// Starts from `sink`'s current value.
    pub fn new(sink: S) -> Self {
        let reached = sink.value();
        Self {
            sink,
            state: Mutex::new(SerialState {
                reached,
                done: BTreeSet::new(),
            }),
        }
    }

    /// Records `serial` as finished and advances the sink through the highest contiguous prefix of
    /// finished serials. Duplicates and values already reached do nothing.
    pub fn finish(&self, serial: u64) {
        let mut s = lock(&self.state);
        if serial <= s.reached || !s.done.insert(serial) {
            return;
        }
        let before = s.reached;
        while let Some(next) = s.reached.checked_add(1)
            && s.done.remove(&next)
        {
            s.reached = next;
        }
        if s.reached > before {
            // advance under the lock so the sink only sees strictly increasing values in order
            self.sink.advance(s.reached);
            drop(s);
            self.sink.advanced();
        }
    }
}
