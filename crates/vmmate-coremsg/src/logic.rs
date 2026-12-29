//! The platform-independent parts of the dispatcher queue (tested on the build machine): the
//! work list by priority, event handler lists with their registration tokens, the
//! `DispatcherQueueOptions` check and timer interval conversion.

use std::collections::VecDeque;

/// `Windows.System.DispatcherQueuePriority`.
pub const PRIORITY_LOW: i32 = -10;
pub const PRIORITY_NORMAL: i32 = 0;
pub const PRIORITY_HIGH: i32 = 10;

/// Work waiting for the queue's thread: high before normal before low, first in first out
/// within a priority (DispatcherQueue's documented order). Any other priority value counts as
/// the nearest of the three.
#[derive(Debug)]
pub struct Pending<T> {
    lanes: [VecDeque<T>; 3],
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            lanes: [VecDeque::new(), VecDeque::new(), VecDeque::new()],
        }
    }
}

impl<T> Pending<T> {
    fn lane(priority: i32) -> usize {
        if priority >= PRIORITY_HIGH {
            0
        } else if priority <= PRIORITY_LOW {
            2
        } else {
            1
        }
    }

    pub fn push(&mut self, priority: i32, item: T) {
        self.lanes[Self::lane(priority)].push_back(item);
    }

    pub fn pop(&mut self) -> Option<T> {
        self.lanes.iter_mut().find_map(VecDeque::pop_front)
    }

    pub fn len(&self) -> usize {
        self.lanes.iter().map(VecDeque::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Everything, in run order (shutdown releases what never ran).
    pub fn drain(&mut self) -> Vec<T> {
        let mut v = Vec::with_capacity(self.len());
        while let Some(x) = self.pop() {
            v.push(x);
        }
        v
    }
}

/// Handlers of one event, by registration token (`EventRegistrationToken.value`: nonzero,
/// never reused within the list's life).
#[derive(Debug)]
pub struct Handlers<T> {
    list: Vec<(i64, T)>,
    next: i64,
}

impl<T> Default for Handlers<T> {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            next: 0,
        }
    }
}

impl<T> Handlers<T> {
    pub fn add(&mut self, h: T) -> i64 {
        self.next += 1;
        self.list.push((self.next, h));
        self.next
    }

    /// The handler registered with `token`, removed (None: unknown token, which the event
    /// remover answers with S_OK as Windows does).
    pub fn remove(&mut self, token: i64) -> Option<T> {
        let i = self.list.iter().position(|(t, _)| *t == token)?;
        Some(self.list.remove(i).1)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.list.iter().map(|(_, h)| h)
    }

    pub fn take_all(&mut self) -> Vec<T> {
        self.list.drain(..).map(|(_, h)| h).collect()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// What a TryEnqueue did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    /// The queue is closed: TryEnqueue answers false.
    Refused,
    /// Joined the batch a WM_RUN already on its way will run.
    Joined,
    /// The first of a batch: the caller posts WM_RUN.
    Post,
}

/// The life of a queue: the work (T) and ShutdownQueueAsync actions (A) it holds until it
/// closes. Everything it accepted before `close` comes back from `close` or `take_actions`:
/// nothing accepted is dropped.
#[derive(Debug)]
pub struct Life<T, A> {
    pending: Pending<T>,
    posted: bool,
    closed: bool,
    actions: Vec<A>,
}

impl<T, A> Default for Life<T, A> {
    fn default() -> Self {
        Self {
            pending: Pending::default(),
            posted: false,
            closed: false,
            actions: Vec::new(),
        }
    }
}

impl<T, A> Life<T, A> {
    pub fn closed(&self) -> bool {
        self.closed
    }

    pub fn enqueue(&mut self, priority: i32, item: T) -> Enqueued {
        if self.closed {
            return Enqueued::Refused;
        }
        self.pending.push(priority, item);
        if std::mem::replace(&mut self.posted, true) {
            Enqueued::Joined
        } else {
            Enqueued::Post
        }
    }

    /// The WM_RUN could not be posted: the next TryEnqueue posts again.
    pub fn post_failed(&mut self) {
        self.posted = false;
    }

    /// The work to run now (WM_RUN).
    pub fn batch(&mut self) -> Vec<T> {
        self.posted = false;
        self.pending.drain()
    }

    /// A ShutdownQueueAsync action: kept until the queue closes (`take_actions`), or handed
    /// back to complete at once when it is closed already.
    pub fn request_shutdown(&mut self, action: A) -> Option<A> {
        if self.closed {
            return Some(action);
        }
        self.actions.push(action);
        None
    }

    /// Closes the queue (no more work or actions accepted) and hands back the work still
    /// queued, to run.
    pub fn close(&mut self) -> Vec<T> {
        self.closed = true;
        self.posted = false;
        self.pending.drain()
    }

    pub fn take_actions(&mut self) -> Vec<A> {
        std::mem::take(&mut self.actions)
    }
}

/// The queues by thread id, one per thread (GetForCurrentThread). An entry leaves when its
/// queue shuts down or its thread ends, so a reused thread id finds no stale queue.
#[derive(Debug)]
pub struct ThreadMap<T> {
    list: Vec<(u32, T)>,
}

impl<T> Default for ThreadMap<T> {
    fn default() -> Self {
        Self { list: Vec::new() }
    }
}

impl<T> ThreadMap<T> {
    pub const fn new() -> Self {
        Self { list: Vec::new() }
    }

    pub fn get(&self, tid: u32) -> Option<&T> {
        self.list.iter().find(|(t, _)| *t == tid).map(|(_, q)| q)
    }

    /// Registers a thread's queue; false (nothing changed) when the thread has one.
    pub fn insert(&mut self, tid: u32, q: T) -> bool {
        if self.get(tid).is_some() {
            return false;
        }
        self.list.push((tid, q));
        true
    }

    /// Removes the first entry the predicate picks.
    pub fn remove_where(&mut self, f: impl Fn(u32, &T) -> bool) -> Option<T> {
        let i = self.list.iter().position(|(t, q)| f(*t, q))?;
        Some(self.list.remove(i).1)
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// `DISPATCHERQUEUE_THREAD_TYPE`.
pub const DQTYPE_THREAD_DEDICATED: i32 = 1;
pub const DQTYPE_THREAD_CURRENT: i32 = 2;
/// `DISPATCHERQUEUE_THREAD_APARTMENTTYPE`.
pub const DQTAT_COM_NONE: i32 = 0;
pub const DQTAT_COM_ASTA: i32 = 1;
pub const DQTAT_COM_STA: i32 = 2;
/// sizeof(DispatcherQueueOptions): three 32-bit fields.
pub const OPTIONS_SIZE: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thread {
    Current,
    /// A thread of its own, in this COM apartment (DQTAT_*).
    Dedicated(i32),
}

/// The queue `CreateDispatcherQueueController` makes for these options (None: E_INVALIDARG).
/// The apartment type matters only for a dedicated thread: a queue on the current thread takes
/// that thread's apartment, so any value is accepted there (Wine's coremessaging tests, as on
/// Windows).
pub fn check_options(size: u32, thread_type: i32, apartment: i32) -> Option<Thread> {
    if size != OPTIONS_SIZE {
        return None;
    }
    match thread_type {
        DQTYPE_THREAD_CURRENT => Some(Thread::Current),
        DQTYPE_THREAD_DEDICATED if (DQTAT_COM_NONE..=DQTAT_COM_STA).contains(&apartment) => {
            Some(Thread::Dedicated(apartment))
        }
        _ => None,
    }
}

/// A `TimeSpan` (100 ns units) as SetTimer milliseconds: rounded up, at least 1 (a zero
/// interval ticks as fast as the message loop allows), at most USER_TIMER_MAXIMUM.
pub fn timer_ms(span: i64) -> u32 {
    const MAX: i64 = 0x7fff_fffe;
    if span <= 0 {
        return 1;
    }
    (span / 10_000 + (span % 10_000 != 0) as i64).clamp(1, MAX) as u32
}

/// The run-time class name an object reports through IInspectable::GetRuntimeClassName.
pub const CLASS_QUEUE: &str = "Windows.System.DispatcherQueue";
pub const CLASS_CONTROLLER: &str = "Windows.System.DispatcherQueueController";
pub const CLASS_TIMER: &str = "Windows.System.DispatcherQueueTimer";
pub const CLASS_SHUTDOWN_ARGS: &str = "Windows.System.DispatcherQueueShutdownStartingEventArgs";
pub const CLASS_DEFERRAL: &str = "Windows.Foundation.Deferral";
pub const CLASS_ASYNC_ACTION: &str = "Windows.Foundation.IAsyncAction";

/// Which of our activation factories serves a class id (None: Wine's coremessaging).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Factory {
    Queue,
    Controller,
}

pub fn factory_for(class: &[u16]) -> Option<Factory> {
    let eq = |s: &str| class.iter().copied().eq(s.encode_utf16());
    if eq(CLASS_QUEUE) {
        Some(Factory::Queue)
    } else if eq(CLASS_CONTROLLER) {
        Some(Factory::Controller)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_runs_high_then_normal_then_low_fifo_within() {
        let mut p = Pending::default();
        p.push(PRIORITY_LOW, "l1");
        p.push(PRIORITY_NORMAL, "n1");
        p.push(PRIORITY_HIGH, "h1");
        p.push(PRIORITY_NORMAL, "n2");
        p.push(PRIORITY_LOW, "l2");
        p.push(5, "n3"); // between: normal
        p.push(-100, "l3");
        p.push(100, "h2");
        assert_eq!(p.len(), 8);
        let order: Vec<_> = std::iter::from_fn(|| p.pop()).collect();
        assert_eq!(order, ["h1", "h2", "n1", "n2", "n3", "l1", "l2", "l3"]);
        assert!(p.is_empty());
        p.push(0, "x");
        p.push(10, "y");
        assert_eq!(p.drain(), ["y", "x"]);
    }

    #[test]
    fn handler_tokens_are_unique_and_removal_is_exact() {
        let mut h = Handlers::default();
        let a = h.add('a');
        let b = h.add('b');
        assert!(a != 0 && b != 0 && a != b);
        assert_eq!(h.remove(a), Some('a'));
        assert_eq!(h.remove(a), None);
        let c = h.add('c');
        assert_ne!(c, a, "tokens are not reused");
        assert_eq!(h.iter().copied().collect::<String>(), "bc");
        assert_eq!(h.take_all(), vec!['b', 'c']);
        assert!(h.is_empty());
    }

    #[test]
    fn life_runs_everything_it_accepted_and_refuses_after_close() {
        let mut l: Life<&str, u32> = Life::default();
        assert_eq!(l.enqueue(PRIORITY_NORMAL, "a"), Enqueued::Post);
        assert_eq!(l.enqueue(PRIORITY_HIGH, "b"), Enqueued::Joined);
        assert_eq!(l.batch(), ["b", "a"]);
        assert_eq!(l.enqueue(PRIORITY_NORMAL, "c"), Enqueued::Post);
        l.post_failed();
        assert_eq!(l.enqueue(PRIORITY_LOW, "d"), Enqueued::Post);
        // L1: work enqueued after the last batch but before the close comes back to run.
        assert_eq!(l.close(), ["c", "d"]);
        assert!(l.closed());
        assert_eq!(l.enqueue(PRIORITY_HIGH, "e"), Enqueued::Refused);
        assert!(l.batch().is_empty());
        assert!(l.close().is_empty());
    }

    #[test]
    fn shutdown_actions_wait_for_the_close_or_complete_at_once_after_it() {
        let mut l: Life<(), u32> = Life::default();
        // M1: a second request (or one that lands while a deferral holds the shutdown) is kept,
        // not lost with a message the closed queue never dispatches.
        assert_eq!(l.request_shutdown(1), None);
        assert_eq!(l.request_shutdown(2), None);
        l.close();
        assert_eq!(l.take_actions(), [1, 2]);
        assert_eq!(l.request_shutdown(3), Some(3), "closed: complete at once");
        assert!(l.take_actions().is_empty());
    }

    #[test]
    fn thread_map_frees_a_thread_id_when_its_queue_goes() {
        let mut m = ThreadMap::new();
        assert!(m.insert(7, 'a'));
        assert!(!m.insert(7, 'b'), "one queue per thread");
        assert_eq!(m.get(7), Some(&'a'));
        // M2: the thread ended (or the queue shut down): the id is free for a new thread.
        assert_eq!(m.remove_where(|t, _| t == 7), Some('a'));
        assert_eq!(m.get(7), None);
        assert!(m.insert(7, 'c'));
        assert!(m.insert(8, 'd'));
        assert_eq!(m.remove_where(|_, q| *q == 'd'), Some('d'));
        assert_eq!(m.remove_where(|_, q| *q == 'd'), None);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn options_as_documented() {
        assert_eq!(check_options(12, 2, 0), Some(Thread::Current));
        assert_eq!(
            check_options(12, 1, 2),
            Some(Thread::Dedicated(DQTAT_COM_STA))
        );
        assert_eq!(
            check_options(12, 1, 1),
            Some(Thread::Dedicated(DQTAT_COM_ASTA))
        );
        assert_eq!(check_options(8, 2, 0), None, "dwSize");
        assert_eq!(check_options(12, 0, 0), None, "thread type");
        assert_eq!(check_options(12, 3, 0), None);
        assert_eq!(
            check_options(12, 1, 3),
            None,
            "apartment of a dedicated thread"
        );
        assert_eq!(
            check_options(12, 2, 0xdeadbeef_u32 as i32),
            Some(Thread::Current),
            "the current thread keeps its apartment: any value (Wine coremessaging.c:391)"
        );
    }

    #[test]
    fn timer_intervals_round_up_to_milliseconds() {
        assert_eq!(timer_ms(0), 1);
        assert_eq!(timer_ms(-5), 1);
        assert_eq!(timer_ms(1), 1);
        assert_eq!(timer_ms(10_000), 1);
        assert_eq!(timer_ms(10_001), 2);
        assert_eq!(timer_ms(160_000), 16);
        assert_eq!(timer_ms(i64::MAX), 0x7fff_fffe);
    }

    #[test]
    fn factories_by_class_id() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(factory_for(&w(CLASS_QUEUE)), Some(Factory::Queue));
        assert_eq!(factory_for(&w(CLASS_CONTROLLER)), Some(Factory::Controller));
        assert_eq!(factory_for(&w("Windows.System.DispatcherQueueTimer")), None);
        assert_eq!(
            factory_for(&w("windows.system.dispatcherqueue")),
            None,
            "case matters"
        );
        assert_eq!(factory_for(&[]), None);
    }
}
