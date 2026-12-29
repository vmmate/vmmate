//! Command queues: ExecuteCommandLists replays onto the device's immediate context; Signal
//! completes fences when the executor has finished the work submitted before it.
//!
//! Async compute (`VMMATE_D3D12_ASYNC_COMPUTE=1`, `Core::lanes`, docs/designs/d3d12-async-compute.md):
//! a COMPUTE queue's replays are bracketed as lane 1 (the executor's second Metal queue); its
//! Signals and the Waits of other lanes' queues become lane records, sent by the queue jobs in
//! queue-thread order, so a lane wait always names a signal already in the stream.

use super::list::{D12List, Replay};
use super::*;
use vmmate_gpucmd::asyncq::{self, LANE_EAGER, QueueKind};

#[implement(ID3D12CommandQueue)]
pub(crate) struct D12Queue {
    pub(crate) core: Arc<Core>,
    pub(crate) device: ID3D12Device,
    /// This queue in the device's gates (`progress`).
    pub(crate) qid: u32,
    /// Its async compute lane byte (`asyncq::lane_byte`; 0 without lanes).
    lane: u8,
    desc: D3D12_COMMAND_QUEUE_DESC,
    private: Private,
}

child12_hooks!(D12Queue_Impl);

impl D12Queue {
    pub(crate) fn create(
        core: Arc<Core>,
        device: ID3D12Device,
        desc: D3D12_COMMAND_QUEUE_DESC,
    ) -> ID3D12CommandQueue {
        let qid = core.next_queue.fetch_add(1, Ordering::Relaxed);
        let lane = asyncq::lane_byte(
            asyncq::lane_for(QueueKind::from_d3d12(desc.Type.0), core.lanes.is_some()),
            asyncq::eager_priority(desc.Priority),
        );
        let q: ID3D12CommandQueue = D12Queue {
            core,
            device,
            qid,
            lane,
            desc,
            private: Private::default(),
        }
        .into();
        super::abi::fix_queue(&q);
        // a null GetTimestampFrequency out pointer (`retval_guards`)
        crate::com::retval_guards::install_D12Queue(&q);
        if let Ok(u) = q.cast::<windows_core::IUnknown>() {
            crate::com::hotpatch::queue12(&u);
        }
        q
    }
}

impl Drop for D12Queue {
    fn drop(&mut self) {
        // held work holds the core: it runs rather than wait for the limit
        if let Some(g) = &self.core.gates {
            g.release_queue(self.qid);
        }
    }
}

/// ExecuteCommandLists hands its work to the executor at once (`VMMATE_D3D12_SUBMIT=0`:
/// only when the batch is large, as a D3D11 Flush; A/B).
fn early_submit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_SUBMIT").is_ok_and(|v| v == "0"))
}

fn coalesce_submit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_COALESCE_SUBMIT"))
}

/// Replays closed command lists onto the device's immediate context and hands the work to
/// the executor (ExecuteCommandLists' job; the queue thread's or the caller's).
fn replay_lists(core: &Core, recorded: &[Arc<super::list::Cmds>], lane: u8, ty: u32) {
    let _whole = crate::prof::Scope::new(crate::prof::Ev::D12Exec);
    let _q = crate::unlocked_wait::lock_counted(
        &core.replay,
        crate::unlocked_wait::Which::Replay,
        crate::bstats::Lock::Replay,
    );
    if core.is_removed() {
        once12("command lists submitted after the device was removed are dropped");
        return;
    }
    // a compute queue's lists run on the executor's second queue (async compute)
    if lane & !LANE_EAGER != asyncq::DIRECT {
        let _ = rec(&core.gpu, |r| r.queue_lane(lane));
    }
    let mut r = Replay::new(core);
    if core.runs12 {
        // runs of native lists go out as Execute12, the others replay, in submission order
        let native: Vec<_> = recorded.iter().map(|c| c.1.as_ref()).collect();
        let gpu = super::native12::GpuRec(&core.gpu);
        crate::d12lists::execute(
            &gpu,
            &core.native12,
            ty,
            lane,
            core.caps12,
            &native,
            |run| replay_part(core, &recorded[run], &mut r),
        );
    } else {
        replay_part(core, recorded, &mut r);
    }
    // D3D12 stream-output targets end with the Execute (the executor keeps them otherwise)
    r.so_unbind();
    if lane & !LANE_EAGER != asyncq::DIRECT {
        let _ = rec(&core.gpu, |r| r.queue_lane(asyncq::DIRECT));
    }
    let _submit = crate::prof::Scope::new(crate::prof::Ev::D12Submit);
    // `VMMATE_D3D12_COALESCE_SUBMIT=1`: only the first ExecuteCommandLists since the last Signal
    // or Present starts the GPU at once; later ones are a hint, taken for a sizeable batch.
    // An engine submitting dozens of lists a frame pays a command buffer each otherwise
    // (0.2-0.3 ms of CPU, `Recorder::flush_hint`). No waiter can miss it: Signal flushes.
    let kick = early_submit() && (!coalesce_submit() || !core.kicked.swap(true, Ordering::Relaxed));
    if kick {
        // ExecuteCommandLists submits: the GPU starts on the lists now, not at the next
        // Present or Signal (the app's own CPU work after it overlaps the GPU's).
        let _ = rec(&core.gpu, |r| r.flush());
    } else {
        // SAFETY: COM call on the device's context (serialized by the replay lock).
        unsafe { core.ctx.Flush() };
    }
}

/// Replays lists onto the immediate context (on the parallel workers when they take them).
fn replay_part(core: &Core, lists: &[Arc<super::list::Cmds>], r: &mut Replay<'_>) {
    if !super::parallel::replay(core, lists, r) {
        for cmds in lists {
            r.begin_list();
            r.run(&cmds.0);
        }
    }
}

/// A queue of lane `lane` (a lane byte) waits for `fence` >= `value` (async compute): a GPU-side
/// wait for each other lane whose signal point reaches it (none when the value was reached on
/// the CPU or by this lane's own earlier work).
fn lane_wait(core: &Core, fence: &FenceInner, value: u64, lane: u8) {
    let Some(m) = &core.lanes else { return };
    let _q = core.replay.lock_counted(crate::bstats::Lock::Replay);
    if core.is_removed() {
        return;
    }
    let plain = lane & !LANE_EAGER;
    let done = fence.completed.load(Ordering::Acquire);
    let plan = m.lock().map_or([None; asyncq::LANES], |mut m| {
        m.reached(fence.id, done);
        if done >= value {
            [None; asyncq::LANES]
        } else {
            m.wait(fence.id, value, plain)
        }
    });
    if plan.iter().all(Option::is_none) {
        return;
    }
    let _ = rec(&core.gpu, |r| {
        r.queue_lane(lane);
        for (on, p) in plan.iter().enumerate() {
            if let Some(p) = *p {
                r.lane_wait(plain, on as u8, p);
            }
        }
        r.queue_lane(asyncq::DIRECT);
    });
}

impl D12Queue_Impl {
    pub(crate) fn execute_command_lists(&self, n: u32, lists: *const Option<ID3D12CommandList>) {
        if lists.is_null() || n == 0 {
            return;
        }
        // SAFETY: `n` command lists per the API.
        let lists = unsafe { std::slice::from_raw_parts(lists, n as usize) };
        let recorded: Vec<_> = lists
            .iter()
            .flatten()
            .filter_map(|l| {
                l.cast_object_ref::<D12List>()
                    .ok()
                    .and_then(|l| l.recorded())
            })
            .collect();
        ftrace::ev(ftrace::Ev::Exec, 0);
        let core = self.core.clone();
        let lane = self.lane;
        let ty = self.desc.Type.0 as u32;
        self.core.queue_op(
            self.qid,
            Box::new(move || replay_lists(&core, &recorded, lane, ty)),
            None,
            false,
        );
        ftrace::ev(ftrace::Ev::ExecEnd, 0);
    }
    pub(crate) fn signal(&self, fence: Ref<ID3D12Fence>, value: u64) -> Result<()> {
        let f = fence
            .as_ref()
            .and_then(|f| f.cast_object_ref::<D12Fence>().ok())
            .ok_or(Error::from(E_INVALIDARG))?
            .inner
            .clone();
        if self.core.gates.is_none() {
            f.issued.fetch_max(value, Ordering::AcqRel);
        }
        // the waiter's queue takes signals in submission order: pushed under the replay lock
        // that orders the work (two queues signalling at once cannot swap their entries),
        // by the queue job that follows the work it covers
        ftrace::ev(ftrace::Ev::Signal, value);
        let core = self.core.clone();
        let signal = (f.id, value);
        let lane = self.lane;
        self.core.queue_op(
            self.qid,
            Box::new(move || {
                let q = core.replay.lock_counted(crate::bstats::Lock::Replay);
                if core.is_removed() {
                    // no lane record and no submit_fence (a full ring of a stuck executor would
                    // block); drop the lock first because completing a fence may release gates
                    // and never at `value`: the work before this signal may still run
                    drop(q);
                    f.poison();
                    return;
                }
                core.kicked.store(false, Ordering::Relaxed);
                // async compute: this queue's work so far is a signal point of its lane
                if let Some(m) = &core.lanes {
                    let plain = lane & !LANE_EAGER;
                    let point = m.lock().map_or(0, |mut m| {
                        m.reached(f.id, f.completed.load(Ordering::Acquire));
                        m.signal(f.id, value, plain)
                    });
                    let _ = rec(&core.gpu, |r| {
                        r.queue_lane(lane);
                        r.lane_signal(plain, point);
                        r.queue_lane(asyncq::DIRECT);
                    });
                }
                let now = match core.submit_fence() {
                    Some(t) => core.waiter.push(&core, t, f, value),
                    None => vec![(f, value)],
                };
                // outside the lock: a completion may release held queue work
                drop(q);
                for (f, v) in now {
                    f.complete(v);
                }
            }),
            Some(signal),
            false,
        );
        ftrace::ev(ftrace::Ev::SignalEnd, value);
        Ok(())
    }
    /// One D3D11 context executes every queue in submission order, so work signalled on
    /// another queue before this call is already ahead (with the queue thread that Signal
    /// may still be queued, not completed: `issued` counts it); a wait for a value nobody
    /// has signalled yet (a later CPU signal) is not modelled.
    ///
    /// With `VMMATE_D3D12_PROGRESS=1` it is modelled: this queue's later work is held until the
    /// signal is issued (`progress`, `vmmate_d3d12::gates`).
    pub(crate) fn wait(&self, fence: Ref<ID3D12Fence>, value: u64) -> Result<()> {
        if let Some(g) = &self.core.gates {
            let f = fence
                .as_ref()
                .and_then(|f| f.cast_object_ref::<D12Fence>().ok())
                .ok_or(Error::from(E_INVALIDARG))?;
            g.wait(self.qid, &f.inner, value);
            if self.core.lanes.is_some() {
                // after the gate: by then the signal it waits for is in the stream
                let (core, fence, lane) = (self.core.clone(), f.inner.clone(), self.lane);
                self.core.queue_op(
                    self.qid,
                    Box::new(move || lane_wait(&core, &fence, value, lane)),
                    None,
                    false,
                );
            }
            return Ok(());
        }
        if let Some(f) = fence
            .as_ref()
            .and_then(|f| f.cast_object_ref::<D12Fence>().ok())
            && f.inner.completed.load(Ordering::Acquire) < value
            && f.inner.issued.load(Ordering::Acquire) < value
        {
            once12(
                "ID3D12CommandQueue::Wait for a value not yet completed: not modelled (in-order queues)",
            );
        }
        Ok(())
    }
    /// The executor's GPU tick rate in GPU timestamp mode (VMMATE_GPU_TIMESTAMPS), else the
    /// nanoseconds the replay stamps. The one timestamp call that waits for the decision (up to
    /// 500 ms, normally at load): the rate it reports holds for the device's life.
    pub(crate) fn get_timestamp_frequency(&self) -> Result<u64> {
        Ok(match crate::com::tsq::decide(&self.core.gpu) {
            crate::recorder::ts::Mode::Gpu(c) => c.freq,
            _ => 1_000_000_000,
        })
    }
    /// GPU mode: the device's clock pair extrapolated to now through QPC (com/tsq.rs).
    pub(crate) fn get_clock_calibration(&self, gpu: *mut u64, cpu: *mut u64) -> Result<()> {
        // decided first (load time, like GetTimestampFrequency): an app that calls this once
        // must not keep a CPU pair because the answer had not arrived yet
        if crate::recorder::ts::switch_on() {
            let _ = crate::com::tsq::decide(&self.core.gpu);
        }
        if let Some(cal) = crate::com::tsq::calibration(&self.core.gpu) {
            let q = crate::com::tsq::qpc();
            // SAFETY: out pointers from the app (null-checked).
            unsafe {
                if !gpu.is_null() {
                    *gpu = cal.gpu_at(q);
                }
                if !cpu.is_null() {
                    *cpu = q;
                }
            }
            return Ok(());
        }
        let mut c = 0i64;
        // SAFETY: out pointers from the app (null-checked); valid local.
        unsafe {
            let _ = QueryPerformanceCounter(&mut c);
            if !gpu.is_null() {
                *gpu = now_ns();
            }
            if !cpu.is_null() {
                *cpu = c as u64;
            }
        }
        Ok(())
    }
    pub(crate) fn get_desc(&self) -> D3D12_COMMAND_QUEUE_DESC {
        self.desc
    }
    pub(crate) fn set_marker(&self, _m: u32, _d: *const c_void, _s: u32) {}
    pub(crate) fn begin_event(&self, _m: u32, _d: *const c_void, _s: u32) {}
    pub(crate) fn end_event(&self) {}
}
