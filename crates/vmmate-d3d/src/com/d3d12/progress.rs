//! Forward progress for D3D12 queues and fences (docs/designs/d3d12-progress.md).
//!
//! Always on:
//! - Device removal completes every fence of the device at `u64::MAX` (Windows' contract for
//!   `GetCompletedValue`) and finishes remaining queued signals at once, so no wait outlives
//!   a removed device.
//! - The signal waiter's stall limit (`VMMATE_D3D12_STALL_MS`, 60 s default) and the 120 s
//!   null-event wait limit, so a long Metal shader compile does not remove a healthy device or
//!   unblock a wait early.
//!
//! Behind `VMMATE_D3D12_PROGRESS=1` (default off until measured):
//! - [`DevGates`]: `ID3D12CommandQueue::Wait` for a value not issued yet holds that queue's
//!   later work (`vmmate_d3d12::gates`) while the other queues go on. No thread and no GPU
//!   command buffer waits on a gate. A gate that stays closed past `VMMATE_D3D12_GATE_MS`
//!   (10 s) opens and logs, which is the Wait being ignored: today's behaviour, never a hang.
//! - `SetEventOnMultipleFenceCompletion`, `EnqueueMakeResident`, and 4096-entry sampler mirrors.

use super::*;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};
use vmmate_d3d12::gates::{FenceId, Gates, MultiWait, QueueId, WaitOutcome};
use vmmate_d3d12::stall;

type Job = Box<dyn FnOnce() + Send>;

fn env_ms(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// `VMMATE_D3D12_ASYNC_COMPUTE=1` (or `=force`, the executor's stress arm;
/// docs/designs/d3d12-async-compute.md): COMPUTE queues' work runs on the executor's second Metal
/// queue when its hello says it can (`Core::lanes`); it brings the gates with it (two GPU lanes
/// must model wait-before-signal).
pub(crate) fn async_compute_on() -> bool {
    use vmmate_gpucmd::asyncq;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| asyncq::switch_on(std::env::var(asyncq::SWITCH).ok().as_deref()))
}

/// `VMMATE_D3D12_PROGRESS=1`.
pub(crate) fn progress_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D12_PROGRESS").is_ok_and(|v| v == "1"))
}

/// How long the signal waiter lets the executor take no record and finish no work before it
/// removes the device: 60 s by default (`VMMATE_D3D12_STALL_MS`), always on. A GPU hang has
/// its own report (`gpu_hung`) and the fence thread publishes after 10 s, so this limit only
/// ever fires on an executor thread that is busy or stuck: one big Metal compile can take
/// longer than 10 s and must not remove the device.
pub(crate) fn stall_limit_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| env_ms("VMMATE_D3D12_STALL_MS", stall::LIMIT_MS))
}

/// How long `SetEventOnCompletion` with a null event blocks: 120 s, always on (on Windows
/// without limit). A removed device poisons every fence at `u64::MAX` and ends the wait at
/// once.
pub(crate) fn null_wait_ms() -> u64 {
    120_000
}

/// Shader-visible sampler heaps up to this many descriptors get an executor mirror. Metal caps
/// distinct samplers, not slots (the executor shares equal ones), so a larger heap costs only
/// its records.
pub(crate) fn sampler_mirror_max() -> u32 {
    if progress_on() {
        vmmate_gpucmd::cmd::limits::SAMPLER_HEAP_DESCRIPTORS
    } else {
        2048
    }
}

fn gate_limit_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| env_ms("VMMATE_D3D12_GATE_MS", 10_000))
}

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// A fence's number in the gates: unique for the process, never reused.
pub(crate) fn next_fence_id() -> FenceId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct GateState {
    g: Gates<Job>,
    watchdog: bool,
    logged: bool,
}

/// One device's queue gates: the state, the dispatcher that empties it towards the queue
/// thread, and the limit's timer.
pub(crate) struct DevGates {
    s: Mutex<GateState>,
    /// Signalled when gates opened or the dispatcher ran ([`DevGates::settle`]).
    cv: Condvar,
    qthread: Option<Arc<QueueThread>>,
}

impl DevGates {
    pub(crate) fn new(qthread: Option<Arc<QueueThread>>) -> Arc<Self> {
        Arc::new(Self {
            s: Mutex::new(GateState {
                g: Gates::default(),
                watchdog: false,
                logged: false,
            }),
            cv: Condvar::new(),
            qthread,
        })
    }

    pub(crate) fn op(
        &self,
        queue: QueueId,
        job: Job,
        signal: Option<(FenceId, u64)>,
        present: bool,
    ) {
        let Ok(mut s) = self.s.lock() else {
            job();
            return;
        };
        s.g.op(queue, job, signal, present, now_ms());
        drop(s);
        self.pump();
    }

    /// `ID3D12CommandQueue::Wait`. The watch goes on the fence before its value is read again:
    /// a CPU signal either sees the watch or this read sees its value (vkd3d had this race).
    pub(crate) fn wait(self: &Arc<Self>, queue: QueueId, f: &Arc<FenceInner>, value: u64) {
        let reached = f.completed.load(Ordering::Acquire);
        let (outcome, start) = {
            let Ok(mut s) = self.s.lock() else { return };
            let o = s.g.wait(queue, f.id, value, reached, now_ms());
            let start = o == WaitOutcome::Blocked && !s.watchdog;
            s.watchdog |= start;
            (o, start)
        };
        if outcome == WaitOutcome::Met {
            return;
        }
        f.watch(value, Arc::downgrade(self));
        let now = f.completed.load(Ordering::Acquire);
        if now >= value {
            self.fence_reached(f.id, now);
        }
        if start {
            self.start_watchdog();
        }
    }

    fn start_watchdog(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let run = move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let Some(gates) = me.upgrade() else { return };
                if !gates.tick() {
                    return;
                }
            }
        };
        if !spawn_pinned("vmmate-d3d12-gates", Box::new(run)) {
            // no timer: no gates either, rather than a gate that may never open (the next
            // Wait that closes one tries again)
            if let Ok(mut s) = self.s.lock() {
                s.watchdog = false;
            }
            self.release_all();
        }
    }

    /// The limit's timer. False: no gate left, the timer ended.
    fn tick(&self) -> bool {
        let Ok(mut s) = self.s.lock() else {
            return false;
        };
        if !s.g.any_gate() {
            s.watchdog = false;
            return false;
        }
        let opened = s.g.release_expired(now_ms(), gate_limit_ms());
        if opened > 0 && !s.logged {
            s.logged = true;
            once12("a queue Wait stayed unmet past the limit: released (work runs unordered)");
        }
        drop(s);
        self.pump();
        true
    }

    pub(crate) fn fence_reached(&self, fence: FenceId, value: u64) {
        if let Ok(mut s) = self.s.lock() {
            s.g.fence_reached(fence, value, now_ms());
        }
        self.pump();
    }

    /// A CPU signal: the fence is now exactly `value`.
    pub(crate) fn fence_set(&self, fence: FenceId, value: u64) {
        if let Ok(mut s) = self.s.lock() {
            s.g.fence_set(fence, value, now_ms());
        }
        self.pump();
    }

    /// The app released the fence: held Waits nothing can meet any more go on.
    pub(crate) fn fence_gone(&self, fence: FenceId) {
        if let Ok(mut s) = self.s.lock() {
            s.g.fence_gone(fence, now_ms());
        }
        self.pump();
    }

    /// The queue is going away: its held ops run.
    pub(crate) fn release_queue(&self, queue: QueueId) {
        if let Ok(mut s) = self.s.lock() {
            s.g.release_queue(queue, now_ms());
        }
        self.pump();
    }

    pub(crate) fn release_all(&self) {
        if let Ok(mut s) = self.s.lock() {
            s.g.release_all(now_ms());
        }
        self.pump();
    }

    /// Waits at most `timeout` for gates to open by themselves, then opens them, and waits
    /// for what they released to reach the queue thread. Called by app threads before work
    /// that must follow everything queued (ResizeBuffers, synchronous Presents).
    pub(crate) fn settle(&self, timeout: Duration) {
        let end = Instant::now() + timeout;
        let Ok(mut s) = self.s.lock() else { return };
        loop {
            if !s.g.any_gate() && !s.g.outbound_busy() {
                return;
            }
            let now = Instant::now();
            if now >= end {
                break;
            }
            s = match self.cv.wait_timeout(s, end - now) {
                Ok((g, _)) => g,
                Err(_) => return,
            };
        }
        s.g.release_all(now_ms());
        drop(s);
        self.pump();
        // another thread may be the dispatcher: bounded by what it has to hand over
        let Ok(mut s) = self.s.lock() else { return };
        let end = Instant::now() + timeout;
        while s.g.outbound_busy() {
            let now = Instant::now();
            if now >= end {
                return;
            }
            s = match self.cv.wait_timeout(s, end - now) {
                Ok((g, _)) => g,
                Err(_) => return,
            };
        }
    }

    /// Empties outbound in order, one thread at a time. A job that calls back (a fence
    /// completed inline) only appends: the running turn takes it. Jobs go to the queue
    /// thread's FIFO even when this is the worker: a fence's completion may come from a job
    /// holding the replay lock, and running the next job inline there would deadlock on it.
    fn pump(&self) {
        let Ok(mut s) = self.s.lock() else { return };
        if s.g.begin_dispatch() {
            while let Some(r) = s.g.pop_outbound() {
                drop(s);
                match &self.qthread {
                    Some(q) => q.enqueue(r.job, r.present),
                    None => (r.job)(),
                }
                s = match self.s.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        }
        drop(s);
        self.cv.notify_all();
    }
}

/// A `SetEventOnMultipleFenceCompletion` in progress: registered with each fence.
pub(crate) struct Multi {
    /// The condition (None: met), and the event handle we own (0: a blocking caller, or set).
    st: Mutex<(Option<MultiWait>, usize)>,
    cv: Condvar,
}

impl Multi {
    pub(crate) fn one_reached(&self) {
        let Ok(mut s) = self.st.lock() else { return };
        let met = match s.0.as_mut() {
            Some(w) => w.one_reached(),
            None => false,
        };
        if !met {
            return;
        }
        s.0 = None;
        let h = std::mem::take(&mut s.1);
        drop(s);
        self.cv.notify_all();
        if h != 0 {
            set_and_close(h);
        }
    }

    fn wait(&self, timeout_ms: u64) {
        let end = Instant::now() + Duration::from_millis(timeout_ms);
        let Ok(mut s) = self.st.lock() else { return };
        while s.0.is_some() {
            let now = Instant::now();
            if now >= end {
                return;
            }
            s = match self.cv.wait_timeout(s, end - now) {
                Ok((g, _)) => g,
                Err(_) => return,
            };
        }
    }
}

impl Drop for Multi {
    fn drop(&mut self) {
        // never met (its fences are gone): a duplicate we own, closed once, not signalled
        if let Ok(s) = self.st.get_mut()
            && s.1 != 0
        {
            // SAFETY: a duplicate handle we own; taken out of `st` whenever it is set.
            let _ = unsafe { CloseHandle(HANDLE(s.1 as *mut c_void)) };
        }
    }
}

impl D12Device_Impl {
    pub(crate) fn set_event_on_multiple_fence_completion(
        &self,
        fences: *const Option<ID3D12Fence>,
        values: *const u64,
        n: u32,
        flags: D3D12_MULTIPLE_FENCE_WAIT_FLAGS,
        event: HANDLE,
    ) -> Result<()> {
        if !progress_on() {
            once12("ID3D12Device1::SetEventOnMultipleFenceCompletion: not implemented");
            return Err(E_NOTIMPL.into());
        }
        if n == 0 {
            if !event.0.is_null() {
                // SAFETY: the app's event handle.
                unsafe { SetEvent(event) }?;
            }
            return Ok(());
        }
        if fences.is_null() || values.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: `n` entries each, per the API (checked non-null).
        let (fences, values) = unsafe {
            (
                std::slice::from_raw_parts(fences, n as usize),
                std::slice::from_raw_parts(values, n as usize),
            )
        };
        // all arguments checked before anything is registered
        let mut inner = Vec::with_capacity(fences.len());
        for f in fences {
            let f = f
                .as_ref()
                .and_then(|f| f.cast_object_ref::<D12Fence>().ok())
                .ok_or(Error::from(E_INVALIDARG))?;
            inner.push(f.inner.clone());
        }
        let any = flags.0 & D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY.0 != 0;
        let mut dup = HANDLE::default();
        if !event.0.is_null() {
            // SAFETY: duplicating the app's handle within this process (it may close its own).
            unsafe {
                let me = GetCurrentProcess();
                DuplicateHandle(me, event, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
            }?;
        }
        let multi = Arc::new(Multi {
            st: Mutex::new((MultiWait::new(n, 0, any), dup.0 as usize)),
            cv: Condvar::new(),
        });
        for (f, &v) in inner.iter().zip(values) {
            // reached now or registered, atomically against `complete`
            if f.add_multi(v, &multi) {
                multi.one_reached();
            }
        }
        if event.0.is_null() {
            multi.wait(null_wait_ms());
        }
        Ok(())
    }

    /// Everything we make is resident: the fence completes at once.
    pub(crate) fn enqueue_make_resident(
        &self,
        _flags: D3D12_RESIDENCY_FLAGS,
        _n: u32,
        _objects: *const Option<ID3D12Pageable>,
        fence: Ref<ID3D12Fence>,
        value: u64,
    ) -> Result<()> {
        if !progress_on() {
            once12("ID3D12Device3::EnqueueMakeResident: not implemented");
            return Err(E_NOTIMPL.into());
        }
        let f = fence
            .as_ref()
            .and_then(|f| f.cast_object_ref::<D12Fence>().ok())
            .ok_or(Error::from(E_INVALIDARG))?;
        f.inner.complete(value);
        Ok(())
    }
}
