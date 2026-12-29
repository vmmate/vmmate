//! Commits held on the CPU instead of GPU waits.
//!
//! A command buffer that has to wait for an event is not committed until the event got there
//! ([`vmmate_gpuwait::HeldCommits`]), and every later commit of its queue lines up behind it. A
//! wait in the middle of a command buffer cuts it: what was encoded before the wait is a Metal
//! command buffer of its own ([`Part`]). [`CommandBuffer::commit`] is the only place that commits
//! a classic command buffer, and it hands all parts to the queue's [`Hold`], so no commit
//! overtakes held work.
//!
//! Classic command buffers on held queues run their caller-requested signals on the CPU once the
//! part and every part committed to that queue before it have ended ([`vmmate_gpuwait::EndOrder`]),
//! learned from a GPU signal of our own on a dedicated thread ([`vmmate_gpuwait::EndWatch`]), and
//! at the latest from Metal's completed handler. A part whose wait ended without its event is
//! never committed; on an untracked queue a fence-updating substitute buffer is committed in its
//! place so later work's fences still complete, and the part's status always reads as an error.
//!
//! [`CommandBuffer::commit`]: crate::CommandBuffer::commit

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use vmmate_gpuwait::metal::{ForeignEvent, on_completed};
pub use vmmate_gpuwait::{Action, Alive, EndOrder, Mark, Progress};
use vmmate_gpuwait::{EndWatch, EventSink, Grace, HeldCommits, MAX_LIMIT, Owner, Release, Serials};

use crate::{Id, Pool, Sel, SharedEvent, release, retain};

static PROGRESS: std::sync::LazyLock<Progress> = std::sync::LazyLock::new(Progress::new);

/// The work this process hands to the GPU: every wait's limit counts from its last sign of life
/// ([`Alive`]).
pub fn progress() -> &'static Progress {
    &PROGRESS
}

/// The default of [`handed_limit`]: one healthy GPU job may well run past [`MAX_LIMIT`], and a
/// longer wait is safe once the work is on the GPU because Metal ends it.
const FENCE_LIMIT: Duration = Duration::from_secs(60);

/// Longest a wait goes without a sign of life once its awaited work (or earlier work) is on the
/// GPU, and longest a watched fence goes without a sign of life before the device counts as
/// removed: 60 s, or `VMMATE_GPU_FENCE_LIMIT_MS` (1 s at least).
pub fn handed_limit() -> Duration {
    static LIMIT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        limit_of(
            vmmate_brand::var("VMMATE_GPU_FENCE_LIMIT_MS")
                .ok()
                .as_deref(),
        )
    })
}

fn limit_of(ms: Option<&str>) -> Duration {
    ms.and_then(|v| v.trim().parse().ok())
        .map_or(FENCE_LIMIT, |ms| {
            Duration::from_millis(ms).clamp(Duration::from_secs(1), Duration::from_secs(86_400))
        })
}

thread_local! {
    static CLOSING: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Sets this thread's closing flag and returns the one before. Once the flag is true, waits that
/// block this thread keep the short limit, so that whoever joins it isn't kept for
/// [`handed_limit`].
pub fn set_closing(flag: Option<Arc<AtomicBool>>) -> Option<Arc<AtomicBool>> {
    CLOSING.try_with(|c| c.replace(flag)).ok().flatten()
}

/// Whether this thread was told to finish soon ([`set_closing`]).
pub fn closing() -> bool {
    CLOSING
        .try_with(|c| {
            c.borrow()
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
        })
        .unwrap_or(false)
}

pub(crate) fn blocking_limit(short: Duration) -> Duration {
    if closing() {
        short
    } else {
        handed_limit().max(short)
    }
}

/// Waits for `event` to reach `value`, until neither the event moved nor work handed over before
/// `mark` ended for `limit` (or [`handed_limit`] once the awaited work was handed to the GPU or
/// while earlier work is on the GPU).
pub fn wait_event_since(mark: Arc<Mark>, event: &SharedEvent, value: u64, limit: Duration) -> bool {
    event.signaled_value() >= value
        || blocking_alive_since(mark, event, value, limit).wait(|left| event.wait(value, left))
}

/// [`wait_event_since`] for the work handed over so far.
pub fn wait_event(event: &SharedEvent, value: u64, limit: Duration) -> bool {
    wait_event_since(progress().mark(), event, value, limit)
}

/// A wait for `event` to reach `value` that begins now, for a thread that gets to it later.
pub fn alive(event: &SharedEvent, value: u64, limit: Duration) -> Alive {
    alive_since(progress().mark(), event, value, limit, handed_limit)
}

/// A wait for `event` to reach `value` that begins now and blocks the thread that calls
/// [`Alive::wait`]: once the awaited work or earlier work is on the GPU it lasts up to
/// [`handed_limit`], or `limit` once this thread's closing flag ([`set_closing`]) is set.
pub fn blocking_alive(event: &SharedEvent, value: u64, limit: Duration) -> Alive {
    blocking_alive_since(progress().mark(), event, value, limit)
}

fn blocking_alive_since(
    mark: Arc<Mark>,
    event: &SharedEvent,
    value: u64,
    limit: Duration,
) -> Alive {
    alive_since(mark, event, value, limit, move || blocking_limit(limit))
}

fn alive_since(
    mark: Arc<Mark>,
    event: &SharedEvent,
    value: u64,
    limit: Duration,
    long: impl Fn() -> Duration + Send + 'static,
) -> Alive {
    let signalled = event.retained();
    let handed = event.retained();
    Alive::new(mark, move || signalled.signaled_value(), limit)
        .handed(move || handed.is_handed(value), long)
}

/// A little longer than a held commit lasts without a sign of life before its awaited work is
/// handed to the GPU; for [`crate::Queue::settle`] when nothing slow is queued, and for shutdown
/// bounds.
pub const SETTLE: Duration = MAX_LIMIT.saturating_add(Duration::from_secs(1));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Event(SharedEvent);

impl EventSink for Event {
    fn value(&self) -> u64 {
        self.0.signaled_value()
    }

    fn advance(&self, value: u64) {
        self.0.signal(value);
    }
}

struct Handed(SharedEvent);

impl EventSink for Handed {
    fn value(&self) -> u64 {
        self.0.handed_value()
    }

    fn advance(&self, value: u64) {
        self.0.hand(value);
    }
}

/// Advances a [`SharedEvent`] in serial order as completions arrive out of order across queues.
#[derive(Clone)]
pub struct SerialEvent {
    finished: Arc<Serials<Event>>,
    handed: Arc<Serials<Handed>>,
}

impl SerialEvent {
    /// Wraps a retained reference to `event`, starting from its current signalled value.
    pub fn new(event: &SharedEvent) -> Self {
        event.hand(event.signaled_value());
        Self {
            finished: Arc::new(Serials::new(Event(event.retained()))),
            handed: Arc::new(Serials::new(Handed(event.retained()))),
        }
    }

    /// Marks `serial` finished; the event advances through the highest contiguous prefix.
    pub fn finish(&self, serial: u64) {
        self.finished.finish(serial);
    }

    /// Records that `serial`'s work was handed to the GPU, or ended without getting there;
    /// [`SharedEvent::is_handed`] becomes true once every serial up to that value has been.
    pub fn hand(&self, serial: u64) {
        self.handed.finish(serial);
    }
}

/// A reference on an `MTLCommandBuffer` that is finished encoding.
struct Raw(Id);

// SAFETY: only `commit`, `status`, `error`, `addCompletedHandler:` and the GPU times are sent
// through it, which Metal allows from any thread once encoding is over.
unsafe impl Send for Raw {}
// SAFETY: as above.
unsafe impl Sync for Raw {}

impl Drop for Raw {
    fn drop(&mut self) {
        release(self.0);
    }
}

/// An event value the work after it waits for, and the wait's time limit.
pub(crate) struct Dep {
    pub event: SharedEvent,
    pub value: u64,
    pub limit: Duration,
}

/// One Metal command buffer of a cut one: an owned reference, its serial in the queue's
/// dependency engine, what it waits for, the CPU-side signals it runs on completion, and the
/// hand-over actions it runs once committed (or dropped).
pub(crate) struct Part {
    pub raw: Id,
    pub serial: u64,
    pub deps: Vec<Dep>,
    pub signals: Vec<Action>,
    pub handed_over: Vec<Action>,
}

#[derive(Default)]
struct PartState {
    late: Option<Release>,
    dropped: bool,
    /// Fence-updating substitute committed in place of a dropped untracked part.
    sub: Option<Raw>,
}

impl PartState {
    fn mark_late(&mut self, how: Release) {
        if self.late.is_none() {
            self.late = Some(how);
        }
    }
}

struct SentPart {
    raw: Raw,
    state: Arc<Mutex<PartState>>,
}

const MAX_MARKS: usize = 64;

struct EndMarks {
    device: crate::Device,
    free: Mutex<Vec<(SharedEvent, u64)>>,
}

impl EndMarks {
    fn take(&self) -> Option<(SharedEvent, u64)> {
        let popped = lock(&self.free).pop();
        let (event, last) = match popped {
            Some(pair) => pair,
            None => (self.device.new_shared_event().ok()?, 0),
        };
        Some((event, last.checked_add(1)?))
    }

    fn give(&self, event: SharedEvent, value: u64) {
        let mut free = lock(&self.free);
        if free.len() < MAX_MARKS {
            free.push((event, value));
        }
    }
}

/// The hold queue of one command queue.
pub(crate) struct Hold {
    commits: HeldCommits,
    owner: Owner,
    order: Arc<EndOrder>,
    ends: Option<Arc<EndWatch>>,
    marks: Arc<EndMarks>,
    /// The time all dropped parts together may wait for the work before them.
    grace: Arc<Grace>,
    /// Serialises `Track::send` across threads so `order` entries and `commits` jobs stay in one
    /// order.
    send: Mutex<()>,
    /// Events waited on lately with their listeners, the newest last.
    events: Mutex<VecDeque<(usize, Arc<ForeignEvent>)>>,
}

const EVENTS: usize = 8;

impl Hold {
    /// Starts the queue's hold worker.
    pub fn start(device: &crate::Device) -> Result<Arc<Hold>, String> {
        let commits = HeldCommits::start().map_err(|e| format!("GPU wait watchdog: {e}"))?;
        let order = Arc::new(EndOrder::default());
        let ends = match EndWatch::start(order.clone()) {
            Ok(watch) => Some(Arc::new(watch)),
            Err(e) => {
                eprintln!("vmmate-metal: no thread for early GPU ends: {e}");
                None
            }
        };
        Ok(Arc::new(Hold {
            owner: commits.owner(),
            commits,
            order,
            ends,
            marks: Arc::new(EndMarks {
                device: device.clone(),
                free: Mutex::new(Vec::new()),
            }),
            grace: Arc::default(),
            send: Mutex::new(()),
            events: Mutex::new(VecDeque::new()),
        }))
    }

    fn listen(&self, event: &SharedEvent) -> Option<Arc<ForeignEvent>> {
        let key = event.raw() as usize;
        let mut events = lock(&self.events);
        if let Some((_, e)) = events.iter().find(|(k, _)| *k == key) {
            return Some(e.clone());
        }
        // SAFETY: a live MTLSharedEvent; the ForeignEvent retains it, so its address stays its own.
        let e = Arc::new(unsafe { ForeignEvent::new(NonNull::new(event.raw())?) }?);
        if events.len() == EVENTS {
            events.pop_front();
        }
        events.push_back((key, e.clone()));
        Some(e)
    }

    /// Commits `raw` after everything committed to this queue before it and once every wait in
    /// `deps` ended, or drops it uncommitted if a wait ended without its event (committing a
    /// fence-updating substitute on an untracked queue). `signals` run in queue order once this
    /// part (or its substitute) and every earlier part on the queue have ended.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per part field and queue state"
    )]
    fn commit(
        &self,
        raw: Id,
        serial: u64,
        deps: &[Dep],
        signals: Vec<Action>,
        handed_over: Vec<Action>,
        ut: Option<Arc<crate::untracked::Engine>>,
        failed: &Failed,
    ) -> SentPart {
        let id = self.order.push(signals);
        let open: Vec<&Dep> = deps
            .iter()
            .filter(|d| d.event.signaled_value() < d.value)
            .collect();
        // before this part gets its number: its own end is no sign of life for its waits
        let mark = (!open.is_empty()).then(|| progress().mark());
        let work = progress().begin();
        let state = Arc::new(Mutex::new(PartState::default()));
        for d in open {
            let Some(listener) = self.listen(&d.event) else {
                // no listener: the wait happens here, bounded
                if !wait_event(&d.event, d.value, d.limit.min(MAX_LIMIT)) {
                    note(Release::Expired);
                    lock(&state).mark_late(Release::Expired);
                }
                continue;
            };
            let keep = listener.clone();
            let st = state.clone();
            let mark = mark.clone().unwrap_or_else(|| progress().mark());
            let alive = alive_since(
                mark,
                &d.event,
                d.value,
                d.limit.min(MAX_LIMIT),
                handed_limit,
            );
            let held = self.commits.hold_alive(&self.owner, alive, move |how| {
                note(how);
                if how != Release::Signalled {
                    lock(&st).mark_late(how);
                }
                drop(keep);
            });
            match held {
                Ok((_ticket, signaller)) => {
                    listener.signal_at(d.value, signaller);
                }
                // only after a shutdown, which needs the last reference to this queue
                Err(e) => {
                    eprintln!("vmmate-metal: a command buffer wait was refused: {e}");
                    if d.event.signaled_value() < d.value {
                        note(Release::Shutdown);
                        lock(&state).mark_late(Release::Shutdown);
                    }
                }
            }
        }
        let end_mark = if self.ends.is_some() && !raw.is_null() {
            self.marks.take().inspect(|(event, value)| {
                // SAFETY: `raw` is a live, non-null, uncommitted MTLCommandBuffer whose encoder is
                // already ended.
                unsafe { crate::event::encode_signal_raw(raw, event, *value) };
            })
        } else {
            None
        };
        let send_raw = Raw(retain(raw));
        let st = state.clone();
        let order = self.order.clone();
        let ends = self.ends.clone();
        let marks = self.marks.clone();
        let grace = self.grace.clone();
        let failed = failed.clone();
        self.commits.submit(move || {
            // a part after a dropped one doesn't run either: the command buffer fails as a whole
            if lock(&st).late.is_some() || failed.get() {
                // before this part's signals: whoever they wake can see it
                failed.0.store(true, Ordering::Release);
                let sub = ut.and_then(|e| {
                    let _pool = Pool::new();
                    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
                    // SAFETY: `send_raw.0` is a live MTLCommandBuffer.
                    let queue = unsafe { get(send_raw.0, sel!("commandQueue")) };
                    e.substitute(serial, queue)
                });
                if let Some(sub_id) = sub {
                    let sub_raw = Raw(sub_id);
                    // The dropped part would have waited for the work before it, and later work now
                    // waits for the substitute alone. That work is all committed, so it ends by
                    // itself; the limit is for a GPU that hangs.
                    if !grace.wait_before_for(&order, id, || blocking_limit(SETTLE)) {
                        eprintln!("vmmate-metal: work before a dropped command buffer did not end");
                    }
                    {
                        let mut s = lock(&st);
                        s.sub = Some(Raw(retain(sub_raw.0)));
                        s.dropped = true;
                    }
                    drop(send_raw);
                    if let Some(ptr) = NonNull::new(sub_raw.0) {
                        let end_order = order.clone();
                        // SAFETY: `sub_raw.0` is a live, uncommitted MTLCommandBuffer; committed
                        // once immediately below.
                        unsafe {
                            on_completed(ptr, move || {
                                end_order.end(id);
                            });
                        }
                    } else {
                        order.end(id);
                    }
                    commit(&sub_raw);
                } else {
                    lock(&st).dropped = true;
                    drop(send_raw);
                    order.end(id);
                }
            } else {
                let watch_mark = end_mark
                    .as_ref()
                    .map(|(event, value)| (event.retained(), *value));
                if let Some(ptr) = NonNull::new(send_raw.0) {
                    let end_order = order.clone();
                    progress().committed(work);
                    // SAFETY: `send_raw.0` is a live, uncommitted MTLCommandBuffer; committed once
                    // immediately below.
                    unsafe {
                        on_completed(ptr, move || {
                            progress().ended(work);
                            end_order.end(id);
                            if let Some((event, value)) = end_mark {
                                event.signal(value);
                                marks.give(event, value);
                            }
                        });
                    }
                    if let (Some(ends), Some((event, value))) = (ends, watch_mark) {
                        ends.push(
                            id,
                            Box::new(move |left| {
                                let _pool = Pool::new();
                                event.wait(value, left)
                            }),
                        );
                    }
                } else {
                    order.end(id);
                }
                commit(&send_raw);
            }
            for action in handed_over {
                action();
            }
        });
        SentPart {
            raw: Raw(retain(raw)),
            state,
        }
    }

    /// Waits until everything committed so far reached Metal; false when `limit` passed first.
    pub fn settle(&self, limit: Duration) -> bool {
        self.commits.wait_idle(limit)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // held work still gets its order; what is left after the limit is released by the shutdown
        self.grace.close(Instant::now() + SETTLE);
        let _ = self.settle(SETTLE);
        self.commits.shutdown();
    }
}

fn commit(raw: &Raw) {
    let _pool = Pool::new();
    let f = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: -[MTLCommandBuffer commit] on a live buffer with no open encoder, exactly once: only
    // the closure that owns this reference commits it.
    unsafe { f(raw.0, sel!("commit")) };
}

static LATE: AtomicU64 = AtomicU64::new(0);

/// Waits that ended without their event so far, in this process.
pub fn late() -> u64 {
    LATE.load(Ordering::Relaxed)
}

pub(crate) fn note(how: Release) {
    if how == Release::Signalled {
        return;
    }
    let n = LATE.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 || n.is_multiple_of(1000) {
        eprintln!(
            "vmmate-metal: a command buffer's wait ended without its event: {how:?} ({n} so far)"
        );
    }
}

/// Whether a command buffer was dropped because a wait ended without its event. Known before any
/// signal of the dropped work comes. Keeps no Metal object alive.
#[derive(Clone, Default)]
pub struct Failed(Arc<AtomicBool>);

impl Failed {
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// What the handles on one command buffer share: its Metal command buffers once it was committed.
#[derive(Default)]
pub(crate) struct Track(Mutex<Option<Sent>>, Failed);

struct Sent {
    parts: Vec<SentPart>,
}

impl Track {
    pub fn failed(&self) -> Failed {
        self.1.clone()
    }

    /// Hands `parts` to `hold` in order.
    pub fn send(
        &self,
        hold: &Hold,
        parts: &mut [Part],
        ut: Option<&Arc<crate::untracked::Engine>>,
    ) {
        let sent = {
            let _guard = lock(&hold.send);
            let mut sent = Vec::with_capacity(parts.len());
            for p in parts {
                let signals = std::mem::take(&mut p.signals);
                let handed_over = std::mem::take(&mut p.handed_over);
                sent.push(hold.commit(
                    p.raw,
                    p.serial,
                    &p.deps,
                    signals,
                    handed_over,
                    ut.cloned(),
                    &self.1,
                ));
            }
            Sent { parts: sent }
        };
        *lock(&self.0) = Some(sent);
    }

    /// None until every part finished on the GPU (or was dropped and any fence substitute
    /// finished). An error if any part failed or was dropped after a wait ended without its event.
    pub fn poll(&self) -> Option<Result<(), String>> {
        let sent = lock(&self.0);
        let sent = sent.as_ref()?;
        let mut late_err: Option<Option<Release>> = None;
        for p in &sent.parts {
            let (late, dropped, sub_done) = {
                let st = lock(&p.state);
                let sub_done = st.sub.as_ref().is_none_or(|sub| status(sub) >= 4);
                (st.late, st.dropped, sub_done)
            };
            // a part still held has status "not enqueued"; a dropped part with a fence substitute
            // stays pending until the substitute finishes
            if (!dropped && status(&p.raw) < 4) || (dropped && !sub_done) {
                return None;
            }
            if (late.is_some() || dropped) && late_err.is_none() {
                late_err = Some(late);
            }
        }
        for p in &sent.parts {
            if !lock(&p.state).dropped
                && let Err(e) = crate::draw::buffer_status(p.raw.0)
            {
                return Some(Err(e));
            }
        }
        if let Some(late) = late_err {
            let what = "command buffer dropped without its event";
            return Some(Err(match late {
                Some(how) => format!("{what} ({how:?})"),
                None => what.into(),
            }));
        }
        Some(Ok(()))
    }

    pub fn status(&self) -> Result<(), String> {
        self.poll()
            .unwrap_or_else(|| Err("command buffer held or still running".into()))
    }

    /// The first part's GPUStartTime and the last one's GPUEndTime; zeros before completion or for
    /// a dropped part.
    pub fn gpu_times(&self) -> (f64, f64) {
        let sent = lock(&self.0);
        let Some(sent) = sent.as_ref() else {
            return (0.0, 0.0);
        };
        let ends =
            |p: Option<&SentPart>| p.map_or((0.0, 0.0), |p| crate::event::raw_gpu_times(p.raw.0));
        (ends(sent.parts.first()).0, ends(sent.parts.last()).1)
    }

    /// GPU time of all parts, without the gaps between them.
    pub fn gpu_seconds(&self) -> f64 {
        let sent = lock(&self.0);
        (sent.iter().flat_map(|s| &s.parts))
            .map(|p| {
                let (start, end) = crate::event::raw_gpu_times(p.raw.0);
                (end - start).max(0.0)
            })
            .sum()
    }
}

fn status(raw: &Raw) -> usize {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
    // SAFETY: -[MTLCommandBuffer status] on a live command buffer.
    unsafe { f(raw.0, sel!("status")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_job_longer_than_an_executor_wait_does_not_remove_the_device() {
        assert_eq!(limit_of(None), Duration::from_secs(60));
        assert!(limit_of(None) > SETTLE);
        assert_eq!(limit_of(Some("90000")), Duration::from_secs(90));
        assert_eq!(limit_of(Some("0")), Duration::from_secs(1));
        assert_eq!(limit_of(Some("soon")), FENCE_LIMIT);
        assert_eq!(
            limit_of(Some("18446744073709551615")),
            Duration::from_secs(86_400)
        );
    }

    #[test]
    fn closing_thread_uses_the_short_limit() {
        let short = Duration::from_millis(50);
        let prev = set_closing(None);
        assert_eq!(blocking_limit(short), handed_limit());
        let flag = Arc::new(AtomicBool::new(false));
        assert!(set_closing(Some(flag.clone())).is_none());
        assert_eq!(blocking_limit(short), handed_limit());
        flag.store(true, Ordering::Release);
        assert_eq!(blocking_limit(short), short);
        let old = set_closing(prev);
        assert!(old.is_some_and(|f| Arc::ptr_eq(&f, &flag)));
    }
}
