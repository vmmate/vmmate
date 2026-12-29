//! GPU completion without blocks: an MTLSharedEvent whose value the GPU sets when it
//! reaches a signal command, read back with `signaledValue` (polling) or waited for with
//! `waitUntilSignaledValue:timeoutMS:` (no Objective-C block / completion handler).

use crate::sampler::responds;
use crate::{CommandBuffer, Device, Id, Sel, release};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Shared {
    write: Mutex<()>,
    handed: AtomicU64,
}

/// A shared event (a u64 signalled by the GPU or CPU).
pub struct SharedEvent(Id, Arc<Shared>);

// SAFETY: MTLSharedEvent is thread-safe per Apple's documentation.
unsafe impl Send for SharedEvent {}
// SAFETY: as above.
unsafe impl Sync for SharedEvent {}

impl Drop for SharedEvent {
    fn drop(&mut self) {
        release(self.0);
    }
}

impl Device {
    pub fn new_shared_event(&self) -> Result<SharedEvent, String> {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: newSharedEvent returns a +1 MTLSharedEvent or nil.
        let e = unsafe { f(self.raw(), sel!("newSharedEvent")) };
        if e.is_null() {
            return Err("newSharedEvent failed".into());
        }
        Ok(SharedEvent(e, Arc::default()))
    }
}

impl SharedEvent {
    pub fn raw(&self) -> Id {
        self.0
    }

    /// Another reference to the same event (for a thread that waits on it).
    pub fn retained(&self) -> SharedEvent {
        SharedEvent(crate::retain(self.0), self.1.clone())
    }

    /// Whether both handles are on the same event.
    pub fn is(&self, other: &SharedEvent) -> bool {
        self.0 == other.0
    }

    /// The last value the GPU (or CPU) signalled.
    pub fn signaled_value(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: -[MTLSharedEvent signaledValue] on a live event.
        unsafe { f(self.0, sel!("signaledValue")) }
    }

    /// Sets the value from the CPU if it is higher than the current value (releases work waiting
    /// for it, see [`CommandBuffer::encode_wait`]). Metal's `setSignaledValue:` accepts smaller
    /// values and would move the event backwards, so CPU writes serialize through this lock and
    /// never lower it.
    pub fn signal(&self, value: u64) {
        let _guard = self.1.write.lock().unwrap_or_else(PoisonError::into_inner);
        if self.signaled_value() >= value {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, u64));
        // SAFETY: -[MTLSharedEvent setSignaledValue:] on a live event.
        unsafe { f(self.0, sel!("setSignaledValue:"), value) };
    }

    /// Records that work bringing the event to `value` was handed to the GPU, or ended without
    /// getting there.
    pub fn hand(&self, value: u64) {
        self.1.handed.fetch_max(value, Ordering::Release);
    }

    /// The highest value handed over so far.
    pub(crate) fn handed_value(&self) -> u64 {
        self.1.handed.load(Ordering::Acquire)
    }

    /// Whether work bringing the event to `value` has been handed to the GPU, or ended without
    /// getting there.
    pub fn is_handed(&self, value: u64) -> bool {
        self.handed_value() >= value
    }

    /// Blocks until the value reaches `value` or `timeout` passes; true if reached.
    pub fn wait(&self, value: u64, timeout: Duration) -> bool {
        if self.signaled_value() >= value {
            return true;
        }
        let t0 = crate::timing::start();
        let r = self.wait_blocking(value, timeout);
        crate::timing::waited(t0);
        r
    }

    /// [`Self::wait`] once the value is known not reached yet.
    fn wait_blocking(&self, value: u64, timeout: Duration) -> bool {
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        if responds(self.0, sel!("waitUntilSignaledValue:timeoutMS:")) {
            let f = msg!(unsafe extern "C" fn(Id, Sel, u64, u64) -> bool);
            // SAFETY: the event responds to the selector (macOS 14+); plain integers.
            return unsafe { f(self.0, sel!("waitUntilSignaledValue:timeoutMS:"), value, ms) };
        }
        // Older systems: poll.
        let end = Instant::now() + timeout;
        while self.signaled_value() < value {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
        true
    }
}

impl CommandBuffer {
    /// Sets `event` to `value` once everything encoded before this point has completed. On a held
    /// queue, set from the CPU once this part and everything committed to the queue before it have
    /// ended; on a borrowed queue, encoded on the GPU. Ends the open encoder (signals sit between
    /// encoders).
    pub fn encode_signal(&mut self, event: &SharedEvent, value: u64) {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        self.note_encoded();
        let handed = event.retained();
        self.push_handed_over(Box::new(move || handed.hand(value)));
        if self.is_held() {
            let event = event.retained();
            self.push_signal(Box::new(move || event.signal(value)));
            return;
        }
        crate::counters::flush_stamps(self);
        // SAFETY: `self.raw` is a live, uncommitted command buffer and `end_encoding` ended any
        // open encoder above.
        unsafe { encode_signal_raw(self.raw, event, value) };
    }

    /// Records `serial` as finished on `s` once this buffer and everything committed to its queue
    /// before it have ended (held queues only).
    pub fn finish_serial(&mut self, s: &crate::hold::SerialEvent, serial: u64) {
        assert!(!self.committed, "encoding into a committed command buffer");
        assert!(
            self.is_held(),
            "finish_serial on a command buffer that is not held"
        );
        self.end_encoding();
        self.note_encoded();
        let handed = s.clone();
        self.push_handed_over(Box::new(move || handed.hand(serial)));
        let s = s.clone();
        self.push_signal(Box::new(move || s.finish(serial)));
    }

    /// Waits on the CPU until `event` reaches `value`; never encodes a GPU wait. Gives up 5 s
    /// ([`vmmate_gpuwait::MAX_LIMIT`]) after the last sign of life until the awaited work was
    /// handed to the GPU (and while no earlier work is on the GPU), then
    /// [`crate::hold::handed_limit`]: a sign of life is the event moving, or work this process
    /// handed to the GPU before the wait ending. Ends the open encoder.
    ///
    /// On a held queue ([`Device::new_queue`]), what is encoded from here on is held until the
    /// event arrives (cutting the buffer if work was already encoded); if the limit runs out
    /// without the event, the held work is dropped uncommitted, the buffer ends with an error, and
    /// its signals still run in queue order. On a borrowed queue ([`crate::Queue::retain`]), waits
    /// inline on the calling thread and reports a wait that runs out.
    pub fn encode_wait(&mut self, event: &SharedEvent, value: u64) {
        if !self.wait_on_cpu(event, value, vmmate_gpuwait::MAX_LIMIT) {
            crate::hold::note(vmmate_gpuwait::Release::Expired);
        }
    }

    /// What is encoded from here on waits for `event` on the CPU, by holding the commit on a held
    /// queue or waiting inline on a borrowed queue (bounded to [`vmmate_gpuwait::MAX_LIMIT`] until
    /// the awaited work was handed to the GPU, then [`crate::hold::handed_limit`]).
    fn wait_on_cpu(&mut self, event: &SharedEvent, value: u64, limit: Duration) -> bool {
        if self.is_held() {
            self.hold_until(crate::hold::Dep {
                event: event.retained(),
                value,
                limit,
            });
            return true;
        }
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        crate::hold::wait_event(event, value, limit.min(vmmate_gpuwait::MAX_LIMIT))
    }

    /// Like [`Self::encode_wait`], giving up `timeout_s` seconds (at most 5,
    /// [`vmmate_gpuwait::MAX_LIMIT`]) after the last sign of life until the awaited work was
    /// handed to the GPU, then [`crate::hold::handed_limit`], on a held queue counted from the
    /// commit at the earliest; never encodes a GPU wait.
    ///
    /// On a held queue, always returns `true`; if the limit runs out without the event, the held
    /// work is dropped uncommitted, the buffer ends with an error, and its signals still run in
    /// queue order. On a borrowed queue ([`crate::Queue::retain`]), waits inline on the calling
    /// thread and returns whether `event` reached `value` within the limit.
    #[must_use]
    pub fn encode_wait_timeout(&mut self, event: &SharedEvent, value: u64, timeout_s: u32) -> bool {
        self.wait_on_cpu(event, value, Duration::from_secs(u64::from(timeout_s)))
    }

    /// Tells whether this buffer was dropped after a wait that ended without its event; None when its
    /// queue holds no commits.
    pub fn failed(&self) -> Option<crate::hold::Failed> {
        self.track().map(|t| t.failed())
    }

    /// A handle another thread can wait on for this (committed) buffer's completion.
    pub fn completion(&self) -> Result<Completion, String> {
        if !self.committed {
            return Err("completion of an uncommitted command buffer".into());
        }
        Ok(self.tracker())
    }

    /// A completion handle taken before the buffer is committed (by whichever thread will
    /// encode and commit it): it polls as not complete until then, and waiting on it
    /// blocks until the buffer is committed and done.
    pub fn tracker(&self) -> Completion {
        Completion(crate::retain(self.raw), self.track().cloned())
    }

    /// For a committed buffer: None while the GPU works on it, Some(Ok) once completed,
    /// Some(Err) if it failed. Never blocks.
    pub fn poll(&self) -> Option<Result<(), String>> {
        if !self.committed {
            return None;
        }
        if let Some(t) = self.track() {
            return t.poll();
        }
        let status = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLCommandBuffer status] on a live command buffer.
        // MTLCommandBufferStatusCompleted = 4, Error = 5
        match unsafe { status(self.raw, sel!("status")) } {
            4 | 5 => Some(self.status()),
            _ => None,
        }
    }
}

/// A committed command buffer's completion, waitable from any thread (one +1 reference
/// to the buffer, released on drop; nothing can be encoded through it). With commits held
/// ([`crate::hold`]) the second field speaks for the buffer, which may be several.
pub struct Completion(Id, Option<std::sync::Arc<crate::hold::Track>>);

// SAFETY: only `status`, `error` and `waitUntilCompleted` are sent through it, which
// Metal allows from any thread on a committed command buffer.
unsafe impl Send for Completion {}
// SAFETY: as above.
unsafe impl Sync for Completion {}

impl Drop for Completion {
    fn drop(&mut self) {
        release(self.0);
    }
}

impl Completion {
    /// Another handle on the same buffer (a new +1 reference).
    pub fn retained(&self) -> Completion {
        Completion(crate::retain(self.0), self.1.clone())
    }

    /// Whether both handles are on the same command buffer.
    pub fn is(&self, other: &Completion) -> bool {
        match (&self.1, &other.1) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => self.0 == other.0,
        }
    }

    /// Blocks until the GPU finished the buffer; Err carries Metal's error.
    pub fn wait(&self) -> Result<(), String> {
        if let Some(t) = &self.1 {
            return wait_track(t);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        let t0 = crate::timing::start();
        // SAFETY: waitUntilCompleted on a live, committed command buffer.
        unsafe { f(self.0, sel!("waitUntilCompleted")) };
        crate::timing::waited(t0);
        crate::draw::buffer_status(self.0)
    }

    /// [`Completion::wait`] that gives up after `timeout`: None if the buffer is still not
    /// complete then (a GPU hang, or a tracked buffer nobody committed: `waitUntilCompleted`
    /// would block forever). Polls the status with growing sleeps (20 us
    /// .. 1 ms), so a long wait costs ~1000 wakeups a second; hot paths wait on an event
    /// first ([`SharedEvent::wait`] is a kernel wait with a timeout).
    pub fn wait_for(&self, timeout: Duration) -> Option<Result<(), String>> {
        poll_until(timeout, || self.poll())
    }

    /// GPU execution time of the completed buffer (GPUEndTime - GPUStartTime), seconds;
    /// 0 before completion.
    pub fn gpu_seconds(&self) -> f64 {
        if let Some(t) = &self.1 {
            return t.gpu_seconds();
        }
        let (start, end) = raw_gpu_times(self.0);
        if end > start { end - start } else { 0.0 }
    }

    /// GPUStartTime and GPUEndTime of the completed buffer (host seconds, the mach
    /// absolute clock); zeros before completion.
    pub fn gpu_times(&self) -> (f64, f64) {
        match &self.1 {
            Some(t) => t.gpu_times(),
            None => raw_gpu_times(self.0),
        }
    }

    /// None while the GPU works on it, Some(Ok) once completed, Some(Err) if it failed.
    pub fn poll(&self) -> Option<Result<(), String>> {
        if let Some(t) = &self.1 {
            return t.poll();
        }
        let status = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLCommandBuffer status] on a live command buffer.
        // MTLCommandBufferStatusCompleted = 4, Error = 5
        match unsafe { status(self.0, sel!("status")) } {
            4 | 5 => Some(crate::draw::buffer_status(self.0)),
            _ => None,
        }
    }

    /// [`crate::CommandBuffer::status_text`] for this buffer.
    pub fn status_text(&self) -> String {
        let status = match &self.1 {
            Some(t) => t.status(),
            None => crate::draw::buffer_status(self.0),
        };
        status.err().unwrap_or_else(|| "completed".into())
    }
}

/// Encodes `-[MTLCommandBuffer encodeSignalEvent:value:]` on `raw`.
///
/// # Safety
/// `raw` is a live, uncommitted `MTLCommandBuffer` with no open encoder.
pub(crate) unsafe fn encode_signal_raw(raw: Id, event: &SharedEvent, value: u64) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Id, u64));
    // SAFETY: live, uncommitted command buffer with no open encoder per caller contract, and a
    // live event.
    unsafe { f(raw, sel!("encodeSignalEvent:value:"), event.0, value) };
}

/// GPUStartTime and GPUEndTime of the live command buffer `raw`; zeros before completion.
pub(crate) fn raw_gpu_times(raw: Id) -> (f64, f64) {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> f64);
    // SAFETY: live command buffer; CFTimeInterval (double) getters.
    unsafe { (f(raw, sel!("GPUStartTime")), f(raw, sel!("GPUEndTime"))) }
}

/// Blocks until a held command buffer finished. `waitUntilCompleted` is no use here: the buffer may
/// not be committed yet.
pub(crate) fn wait_track(t: &crate::hold::Track) -> Result<(), String> {
    loop {
        if let Some(r) = poll_until(Duration::from_secs(1), || t.poll()) {
            return r;
        }
    }
}

/// Calls `poll` until it answers or `timeout` passes, sleeping 20 us doubling to 1 ms.
pub(crate) fn poll_until<T>(timeout: Duration, mut poll: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + timeout;
    let mut nap = Duration::from_micros(20);
    let mut t0 = None;
    loop {
        if let Some(r) = poll() {
            crate::timing::waited(t0);
            return Some(r);
        }
        let now = Instant::now();
        if now >= end {
            crate::timing::waited(t0);
            return None;
        }
        if t0.is_none() {
            t0 = crate::timing::start();
        }
        std::thread::sleep(nap.min(end - now));
        nap = (nap * 2).min(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use crate::{Device, Pool};
    use std::time::Duration;

    #[test]
    fn shared_event_signals_after_the_gpu_reaches_it() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ev = dev.new_shared_event().unwrap();
        assert_eq!(ev.signaled_value(), 0);
        assert!(
            !ev.wait(1, Duration::from_millis(5)),
            "nothing signals 1 yet"
        );

        let src = dev.new_buffer_with_bytes(&[7u8; 1 << 20]).unwrap();
        let dst = dev.new_buffer(1 << 20).unwrap();
        let mut cb = queue.command_buffer();
        assert!(cb.poll().is_none(), "uncommitted");
        cb.blit().copy_buffer(&src, 0, &dst, 0, 1 << 20).unwrap();
        cb.encode_signal(&ev, 1);
        cb.blit().copy_buffer(&dst, 0, &src, 0, 16).unwrap();
        cb.encode_signal(&ev, 2);
        cb.commit();
        assert!(ev.wait(2, Duration::from_secs(5)));
        assert!(ev.signaled_value() >= 2);
        // the event fires after the copy before it completed
        let mut out = [0u8; 16];
        dst.read((1 << 20) - 16, &mut out).unwrap();
        assert_eq!(out, [7; 16]);
        cb.wait().unwrap();
        assert_eq!(cb.poll(), Some(Ok(())));
    }

    /// A wait that nobody releases ends by itself: the work after the wait does not run, the
    /// buffer ends with an error, its signals still come, the failure is reported, and the queue
    /// goes on.
    #[test]
    fn a_bounded_gpu_wait_nobody_signals_times_out() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ev = dev.new_shared_event().unwrap();
        let src = dev.new_buffer_with_bytes(&[3u8; 4096]).unwrap();
        let dst = dev.new_buffer_with_bytes(&[0u8; 4096]).unwrap();
        let after = dev.new_buffer_with_bytes(&[0u8; 16]).unwrap();
        let late = crate::hold::late();
        let mut cb = queue.command_buffer();
        assert!(cb.encode_wait_timeout(&ev, 1, 1));
        cb.blit().copy_buffer(&src, 0, &dst, 0, 4096).unwrap();
        cb.encode_signal(&ev, 2);
        cb.commit();
        let mut next = queue.command_buffer();
        next.blit().copy_buffer(&src, 0, &after, 0, 16).unwrap();
        next.commit();
        let done = cb.completion().unwrap();
        let t = std::time::Instant::now();
        while done.poll().is_none() {
            if t.elapsed() > Duration::from_secs(10) {
                ev.signal(1);
                panic!("the bounded wait did not time out within 10 s");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(t.elapsed() >= Duration::from_millis(900), "it did wait");
        assert!(done.poll().is_some_and(|r| r.is_err()), "{:?}", done.poll());
        assert!(
            ev.wait(2, Duration::from_secs(2)),
            "signals of a dropped buffer still come"
        );
        assert_eq!(ev.signaled_value(), 2);
        assert_eq!(crate::hold::late(), late + 1, "expired wait reported");
        let mut out = [0u8; 16];
        dst.read(0, &mut out).unwrap();
        assert_eq!(out, [0u8; 16], "work after an expired wait did not run");
        next.wait().unwrap();
        after.read(0, &mut out).unwrap();
        assert_eq!(out, [3u8; 16], "the queue went on");
    }

    /// `wait_signal` wakes on the buffer's signal with the status final, and a buffer whose wait
    /// expires ends `wait_signal` with an error instead of running into the timeout.
    #[test]
    fn wait_signal_wakes_on_the_signal_and_on_a_failure() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ev = dev.new_shared_event().unwrap();
        let src = dev.new_buffer_with_bytes(&[5u8; 1 << 20]).unwrap();
        let dst = dev.new_buffer(1 << 20).unwrap();
        let uncommitted = queue.command_buffer();
        assert!(matches!(
            uncommitted.wait_signal(&ev, 1, Duration::from_secs(1)),
            Some(Err(_))
        ));
        let mut cb = queue.command_buffer();
        cb.blit().copy_buffer(&src, 0, &dst, 0, 1 << 20).unwrap();
        cb.encode_signal(&ev, 1);
        cb.commit();
        assert_eq!(cb.wait_signal(&ev, 1, Duration::from_secs(5)), Some(Ok(())));
        assert_eq!(cb.poll(), Some(Ok(())), "final once wait_signal returned");
        assert!(cb.gpu_end_time() > 0.0);
        assert!(crate::displaylink::host_now_seconds() >= cb.gpu_end_time());
        // a buffer whose wait expires drops its work, still signals 3, and ends with an error
        let mut bad = queue.command_buffer();
        assert!(bad.encode_wait_timeout(&ev, 2, 1));
        bad.blit().copy_buffer(&src, 0, &dst, 0, 16).unwrap();
        bad.encode_signal(&ev, 3);
        bad.commit();
        let t = std::time::Instant::now();
        let r = bad.wait_signal(&ev, 3, Duration::from_secs(20));
        assert!(matches!(r, Some(Err(_))), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(ev.wait(3, Duration::from_secs(2)));
    }

    /// Manual experiment, never in the gates: the process SIGKILLs itself while its queue holds
    /// a commit at a gate nobody opens. Nothing waits on the GPU, so the process must be gone at
    /// once.
    #[test]
    #[ignore]
    fn killed_with_a_bounded_gpu_wait_pending() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ev = dev.new_shared_event().unwrap();
        let src = dev.new_buffer_with_bytes(&[3u8; 4096]).unwrap();
        let dst = dev.new_buffer(4096).unwrap();
        let mut cb = queue.command_buffer();
        cb.encode_signal(&ev, 1);
        assert!(cb.encode_wait_timeout(&ev, 2, 5));
        cb.blit().copy_buffer(&src, 0, &dst, 0, 4096).unwrap();
        cb.commit();
        assert!(
            ev.wait(1, Duration::from_secs(5)),
            "the first part completed before the held wait"
        );
        eprintln!(
            "pid {} killing itself while held on the CPU",
            std::process::id()
        );
        // SAFETY: signals this process.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}
