//! Asynchronous fence completion: a fence is reported complete when the GPU has finished
//! the work before it, not when the producer next kicks the executor.
//!
//! Without this, the ring's completed-fence word only advances inside a drain, so a
//! producer that polls it (D3D11 event queries, `IDXGIDevice3::EnqueueSetEvent`) would
//! have to kick again and again. With it, every fence that cannot complete at once is
//! handed, with its command buffer's completion, to one per-executor thread that sleeps
//! in `waitUntilCompleted` (no polling, no CPU while the GPU works) and then reports the
//! fence: in the ring (for the producer) and in [`Completed`] (for threads that block on
//! it, e.g. the bridge's `vmm_gpu_wait`). The queue completes in order, so waiting for
//! the fences one after another is exact. A failed command buffer still completes and
//! reports its fence; work that never ends does not: after [`fence_limit`] without a sign of
//! life the device counts as removed, waiters return [`WAIT_REMOVED`], and the fence is
//! reported only if the work ends later.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vmmate_gpucmd::FenceCell;
use vmmate_gpucmd::ring::WAIT_REMOVED;
use vmmate_metal::hold::{Alive, handed_limit as fence_limit};
use vmmate_metal::{Completion, SharedEvent};

/// The last fence value completed, observable by blocking waiters.
pub struct Completed {
    state: Mutex<State>,
    cv: Condvar,
    /// Called after every report, device removal and at close ([`Completed::set_notify`]).
    notify: std::sync::OnceLock<Notify>,
}

/// Wakes waiters outside this process (the GPU process wakes the producer's sleepers on
/// the ring's fence word).
pub type Notify = Box<dyn Fn() + Send + Sync>;

struct State {
    value: u64,
    /// The ring's completed-fence word (None after [`Completed::close`]).
    cell: Option<FenceCell>,
    lost: bool,
    closed: bool,
}

impl Completed {
    fn new(cell: Option<FenceCell>) -> Completed {
        Completed {
            state: Mutex::new(State {
                value: 0,
                cell,
                lost: false,
                closed: false,
            }),
            cv: Condvar::new(),
            notify: std::sync::OnceLock::new(),
        }
    }

    /// Also run `f` after every completed fence, device removal and at close (set once; later
    /// calls are ignored).
    pub fn set_notify(&self, f: Notify) {
        let _ = self.notify.set(f);
    }

    fn notify_others(&self) {
        if let Some(f) = self.notify.get() {
            f();
        }
    }

    /// The last fence value completed (`u64::MAX` once closed: nothing is pending any more).
    pub fn value(&self) -> u64 {
        match self.state.lock() {
            Ok(s) if !s.closed => s.value,
            _ => u64::MAX,
        }
    }

    /// Blocks until fence `value` has completed or `timeout` passed; returns `u64::MAX` once
    /// closed, the completed value once it reached `value`, [`WAIT_REMOVED`] once the device
    /// was removed and `value` has not completed, or the last completed value at timeout.
    pub fn wait(&self, value: u64, timeout: Duration) -> u64 {
        let end = Instant::now() + timeout;
        let Ok(mut s) = self.state.lock() else {
            return u64::MAX;
        };
        loop {
            if s.closed {
                return u64::MAX;
            }
            if s.value >= value {
                return s.value;
            }
            if s.lost {
                return WAIT_REMOVED;
            }
            let now = Instant::now();
            if now >= end {
                return s.value;
            }
            let t0 = vmmate_metal::timing::start();
            s = match self.cv.wait_timeout(s, end - now) {
                Ok((g, _)) => g,
                Err(_) => return u64::MAX,
            };
            vmmate_metal::timing::waited(t0);
        }
    }

    /// Marks the device removed (GPU work stopped showing signs of life) and wakes every
    /// waiter so it returns [`WAIT_REMOVED`].
    pub(crate) fn lose(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.lost = true;
            if let Some(c) = &s.cell {
                c.set_gpu_removed();
            }
        }
        self.cv.notify_all();
        self.notify_others();
    }

    /// Reports `value` complete (monotonic) and wakes the waiters.
    pub(crate) fn publish(&self, value: u64) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        if value <= s.value {
            return;
        }
        s.value = value;
        if let Some(c) = &s.cell {
            c.signal(value);
        }
        drop(s);
        self.cv.notify_all();
        self.notify_others();
        crate::ftrace::ev(crate::ftrace::Ev::Publish, value);
    }

    /// No more reports reach the ring (its memory may go away); waiters return at once.
    pub(crate) fn close(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.cell = None;
            s.closed = true;
        }
        self.cv.notify_all();
        self.notify_others();
    }
}

/// Longest one bounded wait of the executor or the presenter lasts. Running out of it says only
/// that this wait gave up: the device is removed by [`fence_limit`].
pub(crate) const GPU_WAIT: Duration = Duration::from_secs(10);
/// Longest [`Fences::shutdown`] waits for all watched work together
/// (detach must return; a process that cannot finish exiting wedges the host's IOKit).
pub(crate) const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
const SLICE: Duration = Duration::from_millis(100);

/// One watched fence: the command buffer that ends its work, the fence value, the
/// event + serial that buffer signals (an efficient bounded kernel wait), if any,
/// earlier command buffers of the batch it must also wait for (the zero-copy upload path:
/// they may read upload-heap ranges the fence frees, and the event may run ahead of them),
/// and the sign-of-life tracker started when the fence was queued.
/// No command buffer (None) for a native-list group: its event value alone.
type Watch = (
    Option<Completion>,
    u64,
    Option<(SharedEvent, u64)>,
    Vec<Completion>,
    Alive,
);

/// Whether a watched fence's work ended: the event alone where there is one (the batch's last
/// buffer can end, or be dropped, while work before it still runs, and the event comes for failed
/// work too), else the buffer's own status.
fn ended(event: Option<impl FnOnce() -> bool>, status: impl FnOnce() -> bool) -> bool {
    match event {
        Some(reached) => reached(),
        None => status(),
    }
}

/// Waits for the work of `c` until `deadline`, through `gate` (event, value) when given
/// ([`ended`]); false if it was still not done then.
fn wait_bounded(
    c: Option<&Completion>,
    gate: Option<&(SharedEvent, u64)>,
    deadline: Instant,
    value: u64,
) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    let done = ended(gate.map(|(e, serial)| || e.wait(*serial, left)), || {
        c.is_none_or(|c| c.wait_for(left).is_some())
    });
    if done {
        // The buffer's completed status comes a little later (~0.1-0.5 ms, polled with growing
        // naps): not waited for, so the fence is published right after the event.
        crate::ftrace::ev(crate::ftrace::Ev::GpuEvent, value);
    }
    done
}

/// Follows one watched fence until its work ended (true) or `closing()` has passed (false).
/// `lost` runs once when `alive` runs out: the work may still end, so it is followed further.
fn follow(
    alive: Alive,
    ended: impl Fn(Duration) -> bool,
    closing: impl Fn() -> Option<Instant>,
    lost: impl FnOnce(),
) -> bool {
    let finished = Cell::new(false);
    let stretch = |left: Duration| -> bool {
        let until = Instant::now() + left;
        loop {
            let now = Instant::now();
            let end = match closing() {
                Some(c) => until.min(c),
                None => until,
            };
            let slice = end.saturating_duration_since(now).min(SLICE);
            if ended(slice) {
                finished.set(true);
                return true;
            }
            if closing().is_some_and(|c| Instant::now() >= c) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
        }
    };
    if !alive.wait(&stretch) {
        lost();
        while !stretch(SLICE) {}
    }
    finished.get()
}

/// Follows fence `value` and publishes it only once its GPU work ended; removes the device
/// once `alive` runs out without a sign of life.
fn report(
    completed: &Completed,
    timed_out: &AtomicBool,
    value: u64,
    alive: Alive,
    ended: impl Fn(Duration) -> bool,
    closing: impl Fn() -> Option<Instant>,
) -> bool {
    let done = follow(alive, ended, closing, || {
        if !timed_out.swap(true, Ordering::AcqRel) {
            completed.lose();
            eprintln!(
                "vmmate-gpu: GPU work for fence {value} showed no sign of life for {} s: device removed, the fence is not reported",
                fence_limit().as_secs()
            );
        }
    });
    if done {
        completed.publish(value);
    } else {
        eprintln!(
            "vmmate-gpu: GPU work for fence {value} was still open at shutdown; the fence is not reported"
        );
    }
    done
}

/// Waits up to `left` for the earlier buffers `before` and then `c`/`gate`, releasing `so`
/// once all of them ended.
fn wait_watch(
    c: Option<&Completion>,
    gate: Option<&(SharedEvent, u64)>,
    before: &[Completion],
    v: u64,
    so: &std::sync::OnceLock<crate::soserial::Releaser>,
    left: Duration,
) -> bool {
    let end = Instant::now() + left;
    let done =
        before.iter().all(|b| wait_bounded(Some(b), None, end, v)) && wait_bounded(c, gate, end, v);
    if done && let (Some(r), Some((_, serial))) = (so.get(), gate) {
        // the batch and everything before it ended
        r.release(*serial);
    }
    done
}

/// The completion thread (started on the first fence that has to wait for the GPU).
pub(crate) struct Fences {
    pub(crate) completed: Arc<Completed>,
    tx: Option<Sender<Watch>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Set by [`Fences::shutdown`]: the thread's remaining waits end by then.
    deadline: Arc<Mutex<Option<Instant>>>,
    /// GPU work was given up on after showing no sign of life; the device is removed.
    timed_out: Arc<AtomicBool>,
    /// The executor's GS/stream-output token (`VMMATE_GPU_SO_SERIAL=1`): released here
    /// once a watched batch's serial completed, when the executor thread is not retiring.
    so: Arc<std::sync::OnceLock<crate::soserial::Releaser>>,
}

impl Fences {
    pub(crate) fn new(cell: Option<FenceCell>) -> Fences {
        Fences {
            completed: Arc::new(Completed::new(cell)),
            tx: None,
            thread: None,
            deadline: Arc::new(Mutex::new(None)),
            timed_out: Arc::default(),
            so: Arc::default(),
        }
    }

    /// Releases the executor's GS/stream-output token after watched batches (set once).
    pub(crate) fn set_so_release(&self, r: crate::soserial::Releaser) {
        let _ = self.so.set(r);
    }

    /// Whether GPU work was given up on and the device removed.
    pub(crate) fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    /// Reports fence `value` once `completion` (the command buffer that ends its work)
    /// completes; `gate`: the event value that buffer signals, waited on instead of
    /// polling. A fence whose work shows no sign of life for [`fence_limit`] removes the device
    /// and is reported only if the work ends later. Falls back to waiting here if the thread
    /// cannot start. Waits for the command buffers `before` too.
    pub(crate) fn watch_after(
        &mut self,
        before: Vec<Completion>,
        completion: Completion,
        value: u64,
        gate: Option<(SharedEvent, u64)>,
    ) {
        self.watch(before, Some(completion), value, gate);
    }

    /// Reports fence `value` once `event` reached `serial` (a native-list group, which has no
    /// command buffer to watch) and the command buffers `before` completed; bounded like
    /// [`Fences::watch_after`].
    pub(crate) fn watch_event(
        &mut self,
        before: Vec<Completion>,
        value: u64,
        event: SharedEvent,
        serial: u64,
    ) {
        self.watch(before, None, value, Some((event, serial)));
    }

    fn watch(
        &mut self,
        before: Vec<Completion>,
        completion: Option<Completion>,
        value: u64,
        gate: Option<(SharedEvent, u64)>,
    ) {
        if self.tx.is_none() && self.thread.is_none() {
            let (tx, rx) = channel::<Watch>();
            let done = self.completed.clone();
            let deadline = self.deadline.clone();
            let timed_out = self.timed_out.clone();
            let so = self.so.clone();
            let spawned = std::thread::Builder::new()
                .name("vmmate-fence".into())
                .stack_size(64 * 1024)
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    // SAFETY: plain call on the current thread (a fence's latency is the
                    // app's frame time: woken like the executor thread).
                    unsafe {
                        libc::pthread_set_qos_class_self_np(
                            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                            0,
                        );
                    }
                    // trace mode: finished buffers whose GPU times are still to be read
                    let mut timed: Vec<(Completion, u64)> = Vec::new();
                    for (c, v, gate, before, alive) in rx {
                        if let Some(c) = c.as_ref().filter(|_| crate::ftrace::on()) {
                            timed.retain(|(c, v)| {
                                if c.poll().is_none() {
                                    return true;
                                }
                                let (s, e) = c.gpu_times();
                                crate::ftrace::ev_at(
                                    crate::ftrace::Ev::GpuStart,
                                    (s * 1e9) as u64,
                                    *v,
                                );
                                crate::ftrace::ev_at(
                                    crate::ftrace::Ev::GpuEnd,
                                    (e * 1e9) as u64,
                                    *v,
                                );
                                false
                            });
                            if timed.len() < 64 {
                                timed.push((c.retained(), v));
                            }
                        }
                        let _ = report(
                            &done,
                            &timed_out,
                            v,
                            alive,
                            |left| wait_watch(c.as_ref(), gate.as_ref(), &before, v, &so, left),
                            || deadline.lock().ok().and_then(|d| *d),
                        );
                    }
                });
            if let Ok(t) = spawned {
                self.tx = Some(tx);
                self.thread = Some(t);
            }
        }
        let alive = match &gate {
            Some((event, serial)) => vmmate_metal::hold::alive(event, *serial, fence_limit()),
            None => Alive::new(vmmate_metal::hold::progress().mark(), || 0, fence_limit()),
        };
        let job = (completion, value, gate, before, alive);
        let job = match &self.tx {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => job,
        };
        let (c, v, gate, before, alive) = job;
        let _ = report(
            &self.completed,
            &self.timed_out,
            v,
            alive,
            |left| wait_watch(c.as_ref(), gate.as_ref(), &before, v, &self.so, left),
            || self.timed_out.load(Ordering::Acquire).then(Instant::now),
        );
    }

    /// Waits for every watched fence (the GPU finishes its work), at most
    /// [`SHUTDOWN_WAIT`] in all, then closes [`Completed`]: unfinished fences are not
    /// reported and nothing writes the ring afterwards.
    pub(crate) fn shutdown(&mut self) {
        if let Ok(mut d) = self.deadline.lock() {
            *d = Some(Instant::now() + SHUTDOWN_WAIT);
        }
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.completed.close();
    }
}

impl Drop for Fences {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use vmmate_gpucmd::{Consumer, OwnedRing, Producer};
    use vmmate_metal::hold::Progress;

    #[derive(Default)]
    struct Gate {
        done: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn open(&self) {
            *self.done.lock().unwrap() = true;
            self.cv.notify_all();
        }

        fn wait(&self, left: Duration) -> bool {
            let g = self.done.lock().unwrap();
            if *g {
                return true;
            }
            if left.is_zero() {
                return false;
            }
            self.cv
                .wait_timeout_while(g, left, |done| !*done)
                .is_ok_and(|(g, _)| *g)
        }
    }

    /// A batch whose last buffer already ended is not over while its event is missing: work before
    /// it may still run. The status must not even be asked.
    #[test]
    fn only_the_event_ends_a_fence_that_has_one() {
        assert!(!ended(Some(|| false), || panic!("the status is no proof")));
        assert!(ended(Some(|| true), || panic!("the status is no proof")));
        assert!(ended(None::<fn() -> bool>, || true));
        assert!(!ended(None::<fn() -> bool>, || false));
    }

    #[test]
    fn work_that_never_ends_removes_the_device_and_is_not_reported() {
        let mut ring = OwnedRing::new(4096).unwrap();
        // SAFETY: `ring` outlives both ends and `completed` (closed before `ring` drops).
        let (producer, consumer) = unsafe {
            (
                Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap(),
                Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap(),
            )
        };
        // SAFETY: `ring` outlives `completed`, which is closed before `ring` drops.
        let completed = Completed::new(Some(unsafe { consumer.fence_cell() }));
        let timed_out = AtomicBool::new(false);
        let closing: Mutex<Option<Instant>> = Mutex::new(None);
        let gate = Gate::default();
        let progress = Progress::new();
        let alive = Alive::new(progress.mark(), || 0, Duration::from_millis(150));

        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let t0 = Instant::now();
                (completed.wait(5, Duration::from_secs(30)), t0.elapsed())
            });
            let reporter = s.spawn(|| {
                report(
                    &completed,
                    &timed_out,
                    5,
                    alive,
                    |left| gate.wait(left),
                    || *closing.lock().unwrap(),
                )
            });
            let (got, took) = waiter.join().unwrap();
            assert_eq!(got, WAIT_REMOVED);
            assert!(took < Duration::from_secs(5), "waiter took {took:?}");
            assert_eq!(producer.completed_fence(), 0);
            assert!(producer.gpu_removed());
            assert!(timed_out.load(Ordering::Acquire));
            assert!(!reporter.is_finished());
            *closing.lock().unwrap() = Some(Instant::now());
            assert!(!reporter.join().unwrap());
        });
        assert_eq!(producer.completed_fence(), 0);
        assert_eq!(completed.value(), 0);
        completed.close();
        assert_eq!(completed.wait(5, Duration::from_secs(30)), u64::MAX);
    }

    /// The process was stopped for longer than the limit, and this thread runs before the one that
    /// reports the end of the work.
    #[test]
    fn a_pause_longer_than_the_limit_does_not_remove_the_device() {
        let limit = Duration::from_millis(50);
        let progress = Progress::new();
        let alive = Alive::new(progress.mark(), || 0, limit);
        std::thread::sleep(limit * 2);
        let gate = Gate::default();
        let completed = Completed::new(None);
        let timed_out = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                gate.open();
            });
            assert!(report(
                &completed,
                &timed_out,
                3,
                alive,
                |left| gate.wait(left),
                || None,
            ));
        });
        assert!(!timed_out.load(Ordering::Acquire));
        assert_eq!(completed.value(), 3);
    }

    #[test]
    fn work_that_ends_late_is_reported_then() {
        let mut ring = OwnedRing::new(4096).unwrap();
        // SAFETY: `ring` outlives both ends and `completed` (closed before `ring` drops).
        let (producer, consumer) = unsafe {
            (
                Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap(),
                Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap(),
            )
        };
        // SAFETY: `ring` outlives `completed`, which is closed before `ring` drops.
        let completed = Completed::new(Some(unsafe { consumer.fence_cell() }));
        let timed_out = AtomicBool::new(false);
        let gate = Gate::default();
        let progress = Progress::new();
        let alive = Alive::new(progress.mark(), || 0, Duration::from_millis(150));

        std::thread::scope(|s| {
            let reporter = s.spawn(|| {
                report(
                    &completed,
                    &timed_out,
                    5,
                    alive,
                    |left| gate.wait(left),
                    || None,
                )
            });
            assert_eq!(completed.wait(5, Duration::from_secs(30)), WAIT_REMOVED);
            assert!(timed_out.load(Ordering::Acquire));
            assert!(producer.gpu_removed());
            assert_eq!(producer.completed_fence(), 0);
            gate.open();
            assert!(reporter.join().unwrap());
        });
        assert_eq!(producer.completed_fence(), 5);
        assert_eq!(completed.value(), 5);
        assert_eq!(completed.wait(5, Duration::ZERO), 5);
        assert_eq!(completed.wait(6, Duration::ZERO), WAIT_REMOVED);
        assert!(producer.gpu_removed());
        completed.close();
    }

    #[test]
    fn slow_healthy_work_is_not_given_up_on() {
        let limit = Duration::from_millis(200);
        let tick = limit / 4;

        // Event value moves while the work runs.
        let progress = Progress::new();
        let event = Arc::new(AtomicU64::new(0));
        let ev = event.clone();
        let alive = Alive::new(progress.mark(), move || ev.load(Ordering::Acquire), limit);
        let gate = Gate::default();
        let completed = Completed::new(None);
        let timed_out = AtomicBool::new(false);
        std::thread::scope(|s| {
            let reporter = s.spawn(|| {
                report(
                    &completed,
                    &timed_out,
                    7,
                    alive,
                    |left| gate.wait(left),
                    || None,
                )
            });
            for _ in 0..10 {
                std::thread::sleep(tick);
                event.fetch_add(1, Ordering::Release);
            }
            gate.open();
            assert!(reporter.join().unwrap());
        });
        assert!(!timed_out.load(Ordering::Acquire));
        assert_eq!(completed.value(), 7);

        // Only earlier numbered work ends while the event stays still.
        let progress = Progress::new();
        let works: Vec<u64> = (0..10).map(|_| progress.begin()).collect();
        let alive = Alive::new(progress.mark(), || 0, limit);
        let gate = Gate::default();
        let completed = Completed::new(None);
        let timed_out = AtomicBool::new(false);
        std::thread::scope(|s| {
            let reporter = s.spawn(|| {
                report(
                    &completed,
                    &timed_out,
                    8,
                    alive,
                    |left| gate.wait(left),
                    || None,
                )
            });
            for w in works {
                std::thread::sleep(tick);
                progress.ended(w);
            }
            gate.open();
            assert!(reporter.join().unwrap());
        });
        assert!(!timed_out.load(Ordering::Acquire));
        assert_eq!(completed.value(), 8);
    }

    #[test]
    fn a_fence_queued_behind_slow_work_keeps_its_limit() {
        let limit = Duration::from_millis(200);
        let progress = Progress::new();
        let event = Arc::new(AtomicU64::new(0));
        let ev = event.clone();
        let alive = Alive::new(progress.mark(), move || ev.load(Ordering::Acquire), limit);
        std::thread::sleep(limit + Duration::from_millis(50));
        event.store(1, Ordering::Release);

        let gate = Gate::default();
        let completed = Completed::new(None);
        let timed_out = AtomicBool::new(false);
        std::thread::scope(|s| {
            let opener = s.spawn(|| {
                std::thread::sleep(limit / 2);
                gate.open();
            });
            let ok = report(
                &completed,
                &timed_out,
                9,
                alive,
                |left| gate.wait(left),
                || None,
            );
            opener.join().unwrap();
            assert!(ok);
        });
        assert!(!timed_out.load(Ordering::Acquire));
        assert_eq!(completed.value(), 9);
    }
}
