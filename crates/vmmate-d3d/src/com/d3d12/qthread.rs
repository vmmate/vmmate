//! The queue thread: ExecuteCommandLists, Signal and swap-chain Presents of a device run on
//! one worker thread, in submission order, instead of on the app's thread.
//!
//! On Windows ExecuteCommandLists hands finished command buffers to the kernel and returns;
//! here the replay (descriptor reads, binds into the D3D11 context, the recorder's ring
//! pushes) is the driver's work, and it ran inside the app's call: a game whose render
//! thread is also its main thread (Godot's default) paid it on every frame. Now the call
//! queues the closed lists and returns; the worker replays them while the app builds its
//! next frame.
//!
//! What keeps D3D12's semantics:
//! - Order: every queue operation of the device (all its queues: they shared one replay
//!   order before) is a job on the one worker, run in the order the app issued them.
//!   Fences complete only after the executor finished the work recorded before their
//!   Signal, so an app waiting on a fence sees every earlier job done.
//! - Contents: a closed list is immutable (`Cmds`), its resources and heaps are held by
//!   it; upload memory and descriptors are read at replay, which D3D12 allows (the app
//!   must leave them alone until the work's fence completes).
//! - Presents: the back buffer index advances when the app calls Present; the Present
//!   itself is a job after the frame's lists. At most `frames` Presents wait in the queue
//!   (DXGI's maximum frame latency): the app's Present waits for room, as it waits for the
//!   GPU on Windows.
//! - Swap chain changes (ResizeBuffers) and synchronous presents first wait for the queue
//!   to empty ([`QueueThread::drain_unless`]).
//!
//! `VMMATE_D3D12_QUEUE_THREAD=0` replays on the app's thread, as before (A/B).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

type Job = Box<dyn FnOnce() + Send>;

/// Whether devices get a queue thread (`VMMATE_D3D12_QUEUE_THREAD=0`: no).
pub(crate) fn queue_thread_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_QUEUE_THREAD").is_ok_and(|v| v == "0"))
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    /// A job is running on the worker.
    busy: bool,
    started: bool,
    stop: bool,
    /// Presents queued and not yet run.
    presents: usize,
    /// The worker's thread id (0 before it started).
    worker: u32,
}

/// One device's queue thread (see the module docs).
#[derive(Default)]
pub(crate) struct QueueThread {
    s: Mutex<State>,
    /// Signalled when a job is queued (the worker waits on it).
    work: Condvar,
    /// Signalled when a job finished (drains and Present back-pressure wait on it).
    done: Condvar,
}

fn current_thread_id() -> u32 {
    // SAFETY: plain Win32 call.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

impl QueueThread {
    /// Queues `job` (`present`: it is a swap chain's Present, see [`Self::present_room_unless`]).
    /// Runs it at once on this thread when the worker cannot be started, or when called
    /// from the worker itself (a job that queues work: already in order).
    pub(crate) fn submit(self: &Arc<Self>, job: Job, present: bool) {
        self.push(job, present, true);
    }

    /// [`Self::submit`] that never runs the job here while the worker lives, not even on the
    /// worker itself (queue gates: the caller may hold what the job takes).
    pub(crate) fn enqueue(self: &Arc<Self>, job: Job, present: bool) {
        self.push(job, present, false);
    }

    /// Queues `job` behind already-queued work when the worker has started; runs it inline before
    /// the first queue operation (so resource drops never spawn an idle queue thread) or when
    /// called from the worker itself or after stop.
    pub(crate) fn submit_if_started(self: &Arc<Self>, job: Job) {
        let Ok(mut s) = self.s.lock() else {
            job();
            return;
        };
        if !s.started || s.stop || s.worker == current_thread_id() {
            drop(s);
            job();
            return;
        }
        s.jobs.push_back(job);
        drop(s);
        self.work.notify_one();
    }

    fn push(self: &Arc<Self>, job: Job, present: bool, inline_on_worker: bool) {
        let Ok(mut s) = self.s.lock() else {
            job();
            return;
        };
        if s.stop || (inline_on_worker && s.started && s.worker == current_thread_id()) {
            drop(s);
            job();
            return;
        }
        if !s.started {
            s.started = true;
            let me = self.clone();
            if !super::spawn_pinned("vmmate-d3d12-queue", Box::new(move || me.run())) {
                s.started = false;
                s.stop = true;
                drop(s);
                job();
                return;
            }
        }
        s.jobs.push_back(job);
        if present {
            s.presents += 1;
        }
        drop(s);
        self.work.notify_one();
    }

    fn run(&self) {
        if let Ok(mut s) = self.s.lock() {
            s.worker = current_thread_id();
        }
        loop {
            let job = {
                let Ok(mut s) = self.s.lock() else { return };
                while s.jobs.is_empty() && !s.stop {
                    s = match self.work.wait(s) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
                let Some(job) = s.jobs.pop_front() else {
                    return; // stopped and empty
                };
                s.busy = true;
                job
            };
            // a panicking job must not take the queue with it (its work is lost, the
            // fences after it still complete). Only where panics unwind (test builds with
            // panic=unwind): the workspace's dev and release profiles set panic = "abort",
            // so there a job's panic aborts the process before catch_unwind sees it.
            let t = crate::prof::Scope::new(crate::prof::Ev::D12Job);
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
                let what = e
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| e.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-text payload".into());
                // once per text: a job that panics every frame must not flood the log
                super::once12(&format!(
                    "queue thread job panicked (its work is lost): {what}"
                ));
            }
            drop(t);
            if let Ok(mut s) = self.s.lock() {
                s.busy = false;
            }
            self.done.notify_all();
        }
    }

    /// A queued Present ran (or its job panicked): [`PresentDone`]'s drop.
    fn present_done(&self) {
        super::parallel::frame();
        if let Ok(mut s) = self.s.lock() {
            s.presents = s.presents.saturating_sub(1);
        }
        self.done.notify_all();
    }

    /// The caller is this queue's worker thread (a job running on it).
    pub(crate) fn on_worker(&self) -> bool {
        self.s
            .lock()
            .is_ok_and(|s| s.started && s.worker == current_thread_id())
    }

    /// Waits until fewer than `frames` Presents are queued (the app may run that many
    /// frames ahead of the queue thread); false once `gone` says the device was removed.
    pub(crate) fn present_room_unless(&self, frames: u32, gone: impl Fn() -> bool) -> bool {
        let Ok(s) = self.s.lock() else {
            return false;
        };
        if s.started && s.worker == current_thread_id() {
            return true;
        }
        let limit = frames.max(1) as usize;
        if s.presents < limit {
            return true;
        }
        let _t = crate::prof::Scope::new(crate::prof::Ev::D12QueueWait);
        let wait = crate::bstats::Timer::start();
        let ok =
            vmmate_d3d12::qwait::wait_ready(&self.done, s, |s| s.presents < limit || s.stop, gone);
        wait.stop(crate::bstats::col::PW_D12Q_NS);
        ok
    }

    /// Waits until every queued job has run (no-op on the worker itself); false once `gone`
    /// says the device was removed.
    pub(crate) fn drain_unless(&self, gone: impl Fn() -> bool) -> bool {
        let Ok(s) = self.s.lock() else {
            return false;
        };
        if s.started && s.worker == current_thread_id() {
            return true;
        }
        if s.jobs.is_empty() && !s.busy {
            return true;
        }
        let wait = crate::bstats::Timer::start();
        let ok =
            vmmate_d3d12::qwait::wait_ready(&self.done, s, |s| s.jobs.is_empty() && !s.busy, gone);
        wait.stop(crate::bstats::col::QDRAIN_NS);
        ok
    }

    #[cfg(test)]
    pub(crate) fn present_room(&self, frames: u32) {
        let _ = self.present_room_unless(frames, || false);
    }

    #[cfg(test)]
    pub(crate) fn drain(&self) {
        let _ = self.drain_unless(|| false);
    }

    /// Stops the worker once the queue is empty (the device is gone).
    pub(crate) fn stop(&self) {
        if let Ok(mut s) = self.s.lock() {
            s.stop = true;
        }
        self.work.notify_all();
        self.done.notify_all();
    }
}

/// Held by a queued Present's job: its drop frees the Present's place in the queue.
pub(crate) struct PresentDone(pub(crate) Arc<QueueThread>);

impl Drop for PresentDone {
    fn drop(&mut self) {
        self.0.present_done();
    }
}

#[cfg(test)]
mod tests {
    use super::QueueThread;
    use crate::bstats::{capture, col};
    use std::sync::Arc;
    use std::time::Duration;

    /// CNT1: a drain that waits for queued work is timed into `qdrain_ns`, the app's Present
    /// back-pressure into `pw_d12q_ns`; with nothing queued neither waits nor counts.
    #[test]
    fn drain_and_present_room_waits_are_counted() {
        let q = Arc::new(QueueThread::default());
        let ((), idle) = capture::run(|| {
            q.drain();
            q.present_room(1);
        });
        assert_eq!((idle[col::QDRAIN_NS], idle[col::PW_D12Q_NS]), (0, 0));
        let slow = || -> Box<dyn FnOnce() + Send> {
            Box::new(|| std::thread::sleep(Duration::from_millis(20)))
        };
        let present = q.clone();
        let ((), c) = capture::run(|| {
            q.submit(
                Box::new(move || {
                    let _done = super::PresentDone(present);
                    std::thread::sleep(Duration::from_millis(20));
                }),
                true,
            );
            q.present_room(1);
            q.submit(slow(), false);
            q.drain();
        });
        assert!(
            c[col::PW_D12Q_NS] > 0,
            "the Present waited for the queued one"
        );
        assert!(c[col::QDRAIN_NS] > 0, "the drain waited for the queued job");
        q.stop();
    }

    /// Review B4: a job on the worker knows it runs there, so a Present it makes skips the
    /// app-latency gate (it would wait for its own record); the app's thread is not the worker.
    #[test]
    fn a_job_knows_it_runs_on_the_worker() {
        let q = Arc::new(QueueThread::default());
        assert!(!q.on_worker());
        let (tx, rx) = std::sync::mpsc::channel();
        let me = q.clone();
        q.submit(
            Box::new(move || {
                let _ = tx.send(me.on_worker());
            }),
            false,
        );
        assert!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            "the job ran on the worker"
        );
        assert!(!q.on_worker());
        q.stop();
    }

    #[test]
    fn submit_if_started_runs_inline_until_started_then_after_queued_jobs() {
        let q = Arc::new(QueueThread::default());
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let o = order.clone();
        q.submit_if_started(Box::new(move || o.lock().unwrap().push(0u32)));
        assert_eq!(*order.lock().unwrap(), [0]);
        assert!(!q.s.lock().unwrap().started);

        let (tx, rx) = std::sync::mpsc::channel();
        let o = order.clone();
        q.submit(
            Box::new(move || {
                let _ = rx.recv_timeout(Duration::from_secs(10));
                o.lock().unwrap().push(1);
            }),
            false,
        );
        let o = order.clone();
        q.submit_if_started(Box::new(move || o.lock().unwrap().push(2)));
        let _ = tx.send(());
        q.drain();
        assert_eq!(*order.lock().unwrap(), [0, 1, 2]);
        q.stop();
    }

    #[test]
    fn waits_end_when_device_is_removed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let q = Arc::new(QueueThread::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let present = q.clone();
        q.submit(
            Box::new(move || {
                let _done = super::PresentDone(present);
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
            }),
            true,
        );
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        let removed = Arc::new(AtomicBool::new(false));
        let flag = removed.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Release);
        });
        assert!(
            !q.drain_unless(|| removed.load(Ordering::Acquire)),
            "drain returned true while the job was still blocked"
        );
        setter.join().unwrap();

        removed.store(false, Ordering::Release);
        let flag = removed.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Release);
        });
        assert!(
            !q.present_room_unless(1, || removed.load(Ordering::Acquire)),
            "present_room returned true while the Present was still blocked"
        );
        setter.join().unwrap();

        let _ = release_tx.send(());
        q.drain();
        q.stop();
    }
}
