//! Releases held until the GPU is done: a value (an IOSurface use, `SurfaceUse`) dropped
//! once the executor's event reaches the serial of the last committed work that may read
//! it, on one per-executor thread that sleeps in the event's kernel wait (no polling, no
//! CPU while the GPU works). While the executor runs, a value is never released before its
//! GPU work finishes (a hung command buffer may still read it); [`Reaper::shutdown`] (also
//! on drop) ends the remaining waits by [`fences::SHUTDOWN_WAIT`] and releases everything.

use crate::fences::{GPU_WAIT, SHUTDOWN_WAIT};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vmmate_metal::{Completion, SharedEvent};

/// A value to drop once the GPU finished: the executor's event reached `serial` and every command
/// buffer in `buffers` completed or failed.
struct Job {
    event: SharedEvent,
    serial: u64,
    /// The committed buffers whose work may read what `value` keeps (the batch's last
    /// buffer and the earlier ones the executor still tracks: prologues, jobs).
    buffers: Vec<Completion>,
    /// Held only for its drop (the release).
    value: Box<dyn Send>,
}

/// The event came and every buffer's status is final. A failed or dropped buffer says nothing about
/// the work before it: the event comes for it too, once that work ended.
fn over(reached: bool, mut buffers: impl Iterator<Item = Option<Result<(), String>>>) -> bool {
    reached && buffers.all(|b| b.is_some())
}

impl Job {
    fn done(&self) -> bool {
        over(
            self.event.signaled_value() >= self.serial,
            self.buffers.iter().map(Completion::poll),
        )
    }

    /// Waits until done or `deadline()` (read again every slice: a shutdown sets it);
    /// whether it was done.
    fn wait(&self, deadline: impl Fn() -> Option<Instant>) -> bool {
        loop {
            if self.done() {
                return true;
            }
            let slice = match deadline() {
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        return false;
                    }
                    (end - now).min(Duration::from_millis(100))
                }
                None => Duration::from_millis(100),
            };
            if self.event.signaled_value() < self.serial {
                let _ = self.event.wait(self.serial, slice);
            } else if let Some(b) = self.buffers.iter().find(|b| b.poll().is_none()) {
                let _ = b.wait_for(slice);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Reaper {
    tx: Option<Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Set by [`Reaper::shutdown`]: the thread's remaining waits end by then.
    deadline: Arc<Mutex<Option<Instant>>>,
}

impl Reaper {
    /// Drops `value` once the GPU finished the work up to `serial` (`buffers`: the
    /// committed buffers that work is in); now, if it already has.
    pub(crate) fn release_after(
        &mut self,
        event: SharedEvent,
        serial: u64,
        buffers: Vec<Completion>,
        value: Box<dyn Send>,
    ) {
        let job = Job {
            event,
            serial,
            buffers,
            value,
        };
        if job.done() {
            return;
        }
        if self.tx.is_none() && self.thread.is_none() {
            let (tx, rx) = channel::<Job>();
            let deadline = self.deadline.clone();
            let spawned = std::thread::Builder::new()
                .name("vmmate-reap".into())
                .stack_size(64 * 1024)
                .spawn(move || {
                    for job in rx {
                        if !job.wait(|| deadline.lock().ok().and_then(|d| *d)) {
                            // not eprintln!: it panics when stderr is gone
                            use std::io::Write;
                            let _ = writeln!(
                                std::io::stderr(),
                                "vmmate-gpu: GPU work {} was still open at shutdown; its held resources are released",
                                job.serial
                            );
                        }
                        drop(job);
                    }
                });
            if let Ok(t) = spawned {
                self.tx = Some(tx);
                self.thread = Some(t);
            }
        }
        let job = match &self.tx {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => job,
        };
        // no thread: wait at most GPU_WAIT; keep the value alive if the GPU may still read it
        let end = Instant::now() + GPU_WAIT;
        if !job.wait(|| Some(end)) {
            std::mem::forget(job.value);
        }
    }

    /// Waits for the remaining releases' GPU work, at most [`SHUTDOWN_WAIT`] in all, and
    /// releases everything.
    pub(crate) fn shutdown(&mut self) {
        if let Ok(mut d) = self.deadline.lock() {
            *d = Some(Instant::now() + SHUTDOWN_WAIT);
        }
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_metal::{Device, IoSurface, SurfaceUse};

    /// '420v'
    const NV12: u32 = 0x3432_3076;

    fn count_reaches(s: &IoSurface, want: i32, within: Duration) -> bool {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if s.use_count() == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        s.use_count() == want
    }

    #[test]
    fn a_failed_buffer_does_not_stand_in_for_the_event() {
        let failed = || Some(Err("dropped".to_string()));
        assert!(!over(false, [failed()].into_iter()));
        assert!(!over(false, [Some(Ok(())), failed()].into_iter()));
        assert!(!over(true, [None, failed()].into_iter()));
        assert!(over(true, [Some(Ok(())), failed()].into_iter()));
    }

    /// A surface use handed to the reaper is held while the event is below the serial
    /// and given back once it reaches it (the event signalled from the CPU here, as the
    /// GPU signals it when a command buffer completes).
    #[test]
    fn a_surface_use_is_given_back_when_the_event_reaches_the_serial_and_not_before() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("a Metal device");
        let event = dev.new_shared_event().expect("event");
        let s = IoSurface::new_biplanar(64, 64, NV12, 1).expect("surface");
        assert_eq!(s.use_count(), 0);
        let u = SurfaceUse::new(IoSurface::lookup(s.id()).expect("lookup"));
        assert_eq!(s.use_count(), 1);
        let mut r = Reaper::default();
        r.release_after(event.retained(), 2, Vec::new(), Box::new(u));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(s.use_count(), 1, "held before the event reaches the serial");
        event.signal(1);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(s.use_count(), 1, "held at serial - 1");
        event.signal(2);
        assert!(count_reaches(&s, 0, Duration::from_secs(2)), "given back");
        // already reached: given back at once
        r.release_after(
            event.retained(),
            2,
            Vec::new(),
            Box::new(SurfaceUse::new(IoSurface::lookup(s.id()).expect("lookup"))),
        );
        assert_eq!(s.use_count(), 0, "released at once when already complete");
    }

    /// Shutdown gives everything back: the remaining waits end by the shutdown deadline
    /// (never signalled here: a GPU that never completes), and no use is left.
    #[test]
    fn shutdown_gives_back_what_is_still_held() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("a Metal device");
        let event = dev.new_shared_event().expect("event");
        let s = IoSurface::new_biplanar(64, 64, NV12, 1).expect("surface");
        let mut r = Reaper::default();
        r.release_after(
            event.retained(),
            1,
            Vec::new(),
            Box::new(SurfaceUse::new(IoSurface::lookup(s.id()).expect("lookup"))),
        );
        assert_eq!(s.use_count(), 1);
        let t = Instant::now();
        drop(r);
        assert_eq!(s.use_count(), 0, "given back at shutdown");
        assert!(t.elapsed() <= SHUTDOWN_WAIT + Duration::from_secs(1));
    }
}
