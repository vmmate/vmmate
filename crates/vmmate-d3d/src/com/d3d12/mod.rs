//! VMMate's Direct3D 12 (docs/designs/d3d12.md), the COM side.
//!
//! Phase 1a (section 12 of the design): the D3D12 front end (device, queues, allocators,
//! command lists and bundles, root signatures, descriptor heaps, committed resources, fences,
//! PSOs from DXBC, swap chains through our DXGI) executes on the existing D3D11 executor path:
//! each device owns one of our own D3D11 devices, and `ExecuteCommandLists` replays the recorded
//! lists onto its immediate context, resolving root parameters and descriptor tables to D3D11
//! slots at each draw (`list.rs`). Everything goes to Metal through the same recorder, ring,
//! executor and present as D3D11. The phase 2 back end (a D3D12 command set on Metal 4:
//! bindless argument buffers, placed resources, explicit barriers) replaces the replay without
//! changing the objects here.
//!
//! Platform-independent pieces (root signature (de)serialization, binding layout, handle and
//! GPU VA maps, copy footprints) are in the `vmmate-d3d12` crate.

#![allow(
    clippy::too_many_arguments,
    reason = "COM method implementations mirror the D3D12 interfaces' parameter lists"
)]

#[rustfmt::skip]
#[path = "generated.rs"]
mod generated;
mod abi;
mod chain;
#[cfg(test)]
mod comp_tests;
mod list;
mod native12;
mod objects;
pub(crate) mod on12;
mod parallel;
mod pipelib;
mod progress;
mod qthread;
mod queue;
#[cfg(test)]
mod so12_tests;
mod stream;
#[cfg(test)]
mod tests;
mod tiled;
mod ue1;
#[cfg(test)]
mod ue1_tests;

pub(crate) use chain::*;
pub(crate) use list::*;
pub(crate) use objects::*;
pub(crate) use pipelib::*;
pub(crate) use progress::*;
pub(crate) use qthread::*;
pub(crate) use queue::*;

use super::*;
use windows::Win32::Graphics::Direct3D12::*;

use vmmate_d3d12::footprint::{Block, TexShape};
use vmmate_d3d12::layout::Layout;
use vmmate_d3d12::ranges::{RangeMap, VaSpace};
use vmmate_d3d12::rootsig::{self as rs, RootSignature};

/// Pipeline-state and root-signature validation (`VMMATE_D3D12_VALIDATE=1`, d3d12-validate.md).
mod validate;

/// Logs a D3D12 line (the D3D11 log file, `VMMATE_D3D_LOG`).
fn log12(msg: &str) {
    log_line(&format!("d3d12: {msg}"));
}

/// Logs `msg` once per distinct text (gaps an app runs into, without flooding the log).
fn once12(msg: &str) {
    // the stats line (OBS1) counts every occurrence; every ExecuteIndirect line says work was
    // dropped, cut or skipped
    let c = &crate::stats::COUNTS;
    c.d12_gaps.bump();
    if msg.starts_with("ExecuteIndirect") {
        c.d12_ei_dropped.bump();
    }
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    if let Ok(mut s) = SEEN.lock()
        && !s.iter().any(|m| m == msg)
        && s.len() < 256
    {
        s.push(msg.to_string());
        drop(s);
        log12(msg);
    }
}

/// Logs a refused call (a failure the app sees) per distinct reason: the first time, then each
/// time its count reaches a power of two, so a refusal is never silent and never floods the log.
fn refused12(reason: &str) {
    crate::stats::COUNTS.d12_refused.bump();
    static SEEN: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());
    let Ok(mut s) = SEEN.lock() else {
        return;
    };
    let n = match s.iter().position(|(m, _)| m == reason) {
        Some(i) => {
            s[i].1 += 1;
            s[i].1
        }
        None if s.len() < 256 => {
            s.push((reason.to_string(), 1));
            1
        }
        None => return,
    };
    drop(s);
    if n.is_power_of_two() {
        log12(&format!("refused ({n}x): {reason}"));
    }
}

// ---------------------------------------------------------------- the device core

/// What every object of one D3D12 device shares: the D3D11 device it executes on, the GPU
/// virtual address space, and the lock that orders queue work (replays, signals, presents).
pub(crate) struct Core {
    pub(crate) d11: ID3D11Device1,
    pub(crate) ctx: ID3D11DeviceContext1,
    pub(crate) gpu: Gpu,
    fence_wait: Option<FenceWait>,
    va: Mutex<VaSpace<std::sync::Weak<ResInner>>>,
    /// Bumped by every buffer's creation and destruction (its virtual address range came or
    /// went): [`Core::register_root_vas`] walks the buffers again only when it moved.
    pub(crate) va_changes: AtomicU64,
    /// [`Core::register_root_vas`]: `va_changes` at its last walk and the walk's answer.
    root_vas: Mutex<(
        u64,
        std::result::Result<(), vmmate_d3d12::indirect::CpuRoute>,
    )>,
    /// Held while queue work reaches the immediate context (ExecuteCommandLists, Signal,
    /// a swap chain's Present): one context, one order.
    pub(crate) replay: Mutex<()>,
    waiter: Arc<SignalWaiter>,
    /// Set when the GPU stopped finishing work (a signal waited without progress past
    /// [`stall_limit_ms`], or the executor reported a hung or removed GPU).
    pub(crate) removed: AtomicBool,
    /// The executor's progress through the ring (records taken), read by the signal waiter
    /// while it holds this core: `gpu` (shared with the D3D11 device) owns the ring, so the
    /// cell never outlives it.
    pub(crate) progress: Option<vmmate_gpucmd::ProgressCell>,
    /// The mode- and host-dependent CheckFeatureSupport answers (VMMATE_D3D12_CAPS, the GPU
    /// hello), fixed at creation (vmmate_d3d12::caps contract).
    pub(crate) caps: vmmate_d3d12::caps::Answers,
    /// Runs queue work off the app's threads (`qthread`); None: on the caller's thread.
    pub(crate) qthread: Option<Arc<QueueThread>>,
    /// Queue gates (`VMMATE_D3D12_PROGRESS=1` or async compute); None: Wait is not modelled.
    pub(crate) gates: Option<Arc<DevGates>>,
    /// Async compute (`VMMATE_D3D12_ASYNC_COMPUTE=1` and an executor that runs lanes): fence values to
    /// lane signal points, in queue-thread order (`queue`); None: one lane, as before.
    pub(crate) lanes: Option<Arc<Mutex<vmmate_gpucmd::asyncq::FenceMap>>>,
    pub(crate) next_queue: AtomicU32,
    /// An ExecuteCommandLists started the GPU since the last Signal or Present
    /// (`VMMATE_D3D12_COALESCE_SUBMIT`).
    pub(crate) kicked: AtomicBool,
    /// The device's fences, completed at `u64::MAX` when it is removed.
    fences: Mutex<Vec<std::sync::Weak<FenceInner>>>,
    /// Native lists on Metal 4: the in-place refusal latch, the fallback causes
    /// logged, the arena pages and ack slots.
    pub(crate) native12: crate::d12lists::Native12,
    /// The executor runs native lists (protocol 1.39 and its hello bit): lists record what only
    /// the native path reads (barriers, every pass bracket).
    pub(crate) runs12: bool,
    /// What that executor runs beyond the S3 base (its S5 hello bits; none in the dry run).
    pub(crate) caps12: crate::d12native::Caps,
    /// Shaders and pipeline states for partial-rectangle clears, made lazily on `gpu`.
    pub(crate) rect_clear: std::sync::OnceLock<crate::recorder::RectClearObjects>,
}

// SAFETY: the D3D11 objects are our own free-threaded implementation (their state is behind
// locks; the immediate context runs with multithread protection on, see `D12Device::new`);
// the rest is Send + Sync.
unsafe impl Send for Core {}
// SAFETY: as above.
unsafe impl Sync for Core {}

impl Drop for Core {
    fn drop(&mut self) {
        if let Some(q) = &self.qthread {
            q.stop();
        }
        self.waiter.stop();
    }
}

impl Core {
    /// D12I (`VMMATE_D3D12_GPU_INDIRECT_ROOTS`): every live buffer's virtual address range
    /// registered with the executor (`Ext::BufferVa`, once per buffer), so ExecuteIndirect's GPU
    /// route resolves on the GPU the root CBV addresses its records hold. Upload and readback
    /// buffers get their GPU buffer here, over their own memory (in place: no copy). The call
    /// takes the CPU route when there are more live buffers than the executor's table holds
    /// (`CpuRoute::RootBuffers`: each fill makes every registered buffer resident, so the cap
    /// bounds its cost, and nothing is registered past it), or when a buffer's GPU contents are a
    /// copy the replay syncs per use (not in place: the GPU would read what the last sync left)
    /// or a buffer has no GPU buffer (`CpuRoute::RootTable`). The buffers are walked only when
    /// one came or went since the last walk.
    pub(crate) fn register_root_vas(
        &self,
    ) -> std::result::Result<(), vmmate_d3d12::indirect::CpuRoute> {
        use vmmate_d3d12::indirect::CpuRoute;
        let Ok(mut seen) = self.root_vas.lock() else {
            return Err(CpuRoute::RootTable);
        };
        let changes = self.va_changes.load(Ordering::Acquire);
        if seen.0 == changes && changes != 0 {
            return seen.1;
        }
        let live: Vec<Arc<ResInner>> = match self.va.lock() {
            Ok(m) => m
                .ranges
                .iter()
                .filter_map(|(_, _, w)| w.upgrade())
                .collect(),
            Err(_) => return Err(CpuRoute::RootTable),
        };
        if live.len() > vmmate_gpucmd::roots::MAX_ENTRIES {
            *seen = (changes, Err(CpuRoute::RootBuffers));
            return seen.1;
        }
        let mut ok = Ok(());
        for r in &live {
            if r.va_id.load(Ordering::Acquire) == 0 {
                let Some(b) = r.gpu_buffer(self) else {
                    ok = Err(CpuRoute::RootTable);
                    break;
                };
                let id = id_of!(Buffer, Some(&b));
                match rec(&self.gpu, |g| g.buffer_va(id, r.va, r.desc.Width)) {
                    Some(true) => r.va_id.store(id, Ordering::Release),
                    // the executor's table is full (the recorder mirrors it): never a silent
                    // zero read on the GPU route
                    Some(false) if id != 0 => {
                        ok = Err(CpuRoute::RootBuffers);
                        break;
                    }
                    _ => {
                        ok = Err(CpuRoute::RootTable);
                        break;
                    }
                }
            }
            if r.cpu.is_some() && !r.is_in_place() {
                ok = Err(CpuRoute::RootTable);
                break;
            }
        }
        *seen = (changes, ok);
        seen.1
    }

    /// The resource whose buffer contains GPU virtual address `va`, and the offset into it.
    fn resolve_va(&self, va: u64) -> Option<(Arc<ResInner>, u64)> {
        let m = self.va.lock().ok()?;
        let (w, off) = m.lookup(va)?;
        Some((w.upgrade()?, off))
    }

    /// Runs `job` in queue order: on the queue thread, or here without one.
    pub(crate) fn queue_job(&self, job: Box<dyn FnOnce() + Send>, present: bool) {
        match &self.qthread {
            Some(q) => q.submit(job, present),
            None => job(),
        }
    }

    /// A queue's operation in queue order: through its gates, or [`Self::queue_job`] without.
    pub(crate) fn queue_op(
        &self,
        queue: u32,
        job: Box<dyn FnOnce() + Send>,
        signal: Option<(u64, u64)>,
        present: bool,
    ) {
        match &self.gates {
            Some(g) => g.op(queue, job, signal, present),
            None => self.queue_job(job, present),
        }
    }

    /// Gates opened (by themselves, or after 2 s) so that what follows sees all queued work.
    pub(crate) fn queue_settle(&self) {
        if let Some(g) = &self.gates {
            let t = crate::bstats::Timer::start();
            g.settle(std::time::Duration::from_secs(2));
            t.stop(crate::bstats::col::QSETTLE_NS);
        }
    }

    /// Whether this device has been removed (locally or by the executor). Only reads: callers
    /// may hold the replay lock, so this must not call [`Self::on_removed`].
    pub(crate) fn is_removed(&self) -> bool {
        self.removed.load(Ordering::Acquire)
            || self
                .progress
                .as_ref()
                .is_some_and(vmmate_gpucmd::ProgressCell::gpu_removed)
    }

    /// Marks the device removed once, logging `why`, poisoning every fence and releasing held
    /// queue gates. Must not be called with the replay lock held: without a queue thread,
    /// releasing gates runs queued jobs inline.
    pub(crate) fn remove(&self, why: &str) {
        if !self.removed.swap(true, Ordering::AcqRel) {
            log12(why);
            self.on_removed();
        }
    }

    /// If the executor latched a device removal, runs [`Self::remove`] once, then returns
    /// whether the device is removed. Must not be called with the replay lock held (same rule
    /// as [`Self::remove`]).
    pub(crate) fn poll_removed(&self) -> bool {
        if self
            .progress
            .as_ref()
            .is_some_and(vmmate_gpucmd::ProgressCell::gpu_removed)
        {
            self.remove(
                "the executor removed the device (a GPU watchdog kill or GPU work that did not end)",
            );
        }
        self.removed.load(Ordering::Acquire)
    }

    /// Remembers a fence for removal (the list prunes itself). Poisons the fence if the device
    /// is already removed, since [`Self::on_removed`] walks the list once and a fence created
    /// during or after removal must not wait for work that never runs.
    pub(crate) fn note_fence(&self, f: &Arc<FenceInner>) {
        if let Ok(mut l) = self.fences.lock() {
            if l.len() == l.capacity() {
                l.retain(|w| w.strong_count() > 0);
            }
            l.push(Arc::downgrade(f));
        }
        if self.is_removed() {
            f.poison();
        }
    }

    /// The device was just removed: every fence completes at `u64::MAX` so no wait outlives
    /// removal, and any held queue gates release.
    pub(crate) fn on_removed(&self) {
        let fences = self.fences.lock().map(|l| l.clone()).unwrap_or_default();
        for f in fences.iter().filter_map(std::sync::Weak::upgrade) {
            f.poison();
        }
        if let Some(g) = &self.gates {
            g.release_all();
        }
    }

    /// Waits until the queue work submitted so far reached the immediate context, held work
    /// included (ResizeBuffers, synchronous Presents: at most 2 s, then gates open). False
    /// if the wait gave up because the device is removed.
    pub(crate) fn queue_drain(&self) -> bool {
        self.queue_settle();
        self.queue_worker_drain()
    }

    /// Waits for the queue thread only: work behind a closed gate is not waited for and the
    /// gates stay closed. For CPU access to a resource (Write/ReadFromSubresource), which
    /// no queue's Wait orders on Windows either. False if the wait gave up because the device
    /// is removed.
    pub(crate) fn queue_worker_drain(&self) -> bool {
        self.qthread
            .as_ref()
            .is_none_or(|q| q.drain_unless(|| self.is_removed()))
    }

    /// The executor fence covering everything recorded so far (flushed).
    fn submit_fence(&self) -> Option<u64> {
        rec(&self.gpu, |r| {
            r.flush();
            r.work_fence()
        })
    }

    /// Shaders and pipeline states for rectangle clears, created once on the device recorder.
    pub(crate) fn rect_clear_objects(&self) -> Option<crate::recorder::RectClearObjects> {
        if let Some(&o) = self.rect_clear.get() {
            return Some(o);
        }
        rec(&self.gpu, |r| {
            *self
                .rect_clear
                .get_or_init(|| r.create_rect_clear_objects())
        })
    }
}

/// Fence signals waiting for the GPU: one thread per device blocks in the executor's fence
/// wait and completes D3D12 fences in submission order.
#[derive(Default)]
struct SignalWaiter {
    q: Mutex<WaiterQueue>,
    cv: Condvar,
}

#[derive(Default)]
struct WaiterQueue {
    items: VecDeque<(u64, Arc<FenceInner>, u64)>,
    started: bool,
    stop: bool,
}

/// Fence signals with no waiter thread to take them: the caller completes them in this
/// order once it holds no lock (a completion may run held queue work, which takes the
/// replay lock when there is no queue thread).
type NoWaiter = Vec<(Arc<FenceInner>, u64)>;

impl SignalWaiter {
    /// Called under the replay lock, which is what keeps signals in submission order.
    #[must_use]
    fn push(
        self: &Arc<Self>,
        core: &Arc<Core>,
        target: u64,
        fence: Arc<FenceInner>,
        value: u64,
    ) -> NoWaiter {
        let Some(wait) = core.fence_wait else {
            return vec![(fence, value)];
        };
        let Ok(mut q) = self.q.lock() else {
            return vec![(fence, value)];
        };
        q.items.push_back((target, fence, value));
        if !q.started {
            q.started = true;
            let me = self.clone();
            let core = Arc::downgrade(core);
            if !spawn_pinned("vmmate-d3d12-signals", Box::new(move || me.run(wait, core))) {
                q.started = false;
                return q.items.drain(..).map(|(_, f, v)| (f, v)).collect();
            }
        }
        drop(q);
        self.cv.notify_one();
        Vec::new()
    }

    fn run(&self, wait: FenceWait, core: std::sync::Weak<Core>) {
        use vmmate_d3d12::stall::{SLOW_MS, Stall, Verdict};
        let limit_ms = stall_limit_ms();
        let mut stall = Stall::new(limit_ms);
        loop {
            let (target, stop) = {
                let Ok(mut q) = self.q.lock() else { return };
                while q.items.is_empty() && !q.stop {
                    q = match self.cv.wait(q) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
                match q.items.front() {
                    Some((t, _, _)) => (*t, q.stop),
                    None => return,
                }
            };
            // a removed device finishes nothing more: every signal completes now, not one
            // stall limit each
            let removed = core.upgrade().is_some_and(|c| c.poll_removed());
            let done = if stop || removed {
                u64::MAX
            } else {
                wait.wait(target, EVENT_WAIT_MS)
            };
            ftrace::ev(ftrace::Ev::Woken, done);
            if done == vmmate_gpucmd::ring::WAIT_REMOVED {
                if let Some(c) = core.upgrade() {
                    c.remove("GPU work did not end: device removed");
                }
            } else if done < target {
                let (taken, hung) = core
                    .upgrade()
                    .and_then(|c| c.progress.as_ref().map(|p| (p.get(), p.gpu_hung())))
                    .unwrap_or((0, false));
                let why = match stall.missed(done, taken, hung, u64::from(EVENT_WAIT_MS)) {
                    Verdict::Wait => continue,
                    Verdict::Slow => {
                        log12(&format!(
                            "the executor has taken no command for {} s (a shader compile on a busy Mac can do that); still waiting up to {} s",
                            SLOW_MS / 1000,
                            limit_ms / 1000,
                        ));
                        continue;
                    }
                    // the executor already waited GPU_WAIT (10 s) for this GPU and gave up: it
                    // takes records again (progress moves) but finishes none, so its report
                    // removes the device now instead of never
                    Verdict::Hung => {
                        "the executor reports the GPU hung (a 10 s wait timed out): device removed"
                    }
                    Verdict::Stuck => {
                        "a fence signal waited for the GPU without progress: device removed"
                    }
                };
                if let Some(c) = core.upgrade() {
                    c.remove(why);
                }
            }
            stall.finished();
            let ready: Vec<(Arc<FenceInner>, u64)> = {
                let Ok(mut q) = self.q.lock() else { return };
                let n = if done < target {
                    1
                } else {
                    q.items.iter().take_while(|(t, _, _)| *t <= done).count()
                };
                q.items.drain(..n).map(|(_, f, v)| (f, v)).collect()
            };
            // after a removal a fence reads `u64::MAX`, never a value its work did not reach
            let gone = removed
                || done == vmmate_gpucmd::ring::WAIT_REMOVED
                || core.upgrade().is_some_and(|c| c.is_removed());
            for (f, v) in ready {
                if gone {
                    f.poison();
                } else {
                    f.complete(v);
                }
                ftrace::ev(ftrace::Ev::Set, v);
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut q) = self.q.lock() {
            q.stop = true;
        }
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------- descriptor handles

/// The spacing of descriptor handles, every heap type (GetDescriptorHandleIncrementSize).
pub(crate) const DESC_INC: u32 = 32;

/// CPU and GPU descriptor handles of every heap in the process (handles are plain numbers
/// the app offsets; a heap's CPU and GPU handles use the same range).
static HANDLES: Mutex<Option<RangeMap<std::sync::Weak<HeapInner>>>> = Mutex::new(None);
/// The next handle range: above 256 MiB, so a null or small handle never resolves.
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(0x1000_0000);

fn register_heap(heap: &Arc<HeapInner>) {
    bump_desc_writes();
    if let Ok(mut m) = HANDLES.lock() {
        m.get_or_insert_with(RangeMap::default).insert(
            heap.base as u64,
            heap.len() as u64 * u64::from(DESC_INC),
            Arc::downgrade(heap),
        );
    }
}

fn unregister_heap(base: usize) {
    if let Ok(mut m) = HANDLES.lock()
        && let Some(m) = m.as_mut()
    {
        m.remove(base as u64);
    }
}

fn new_handle_range(n: u32) -> usize {
    let span = (n.max(1) as usize * DESC_INC as usize).next_multiple_of(0x1_0000);
    NEXT_HANDLE.fetch_add(span, Ordering::Relaxed)
}

/// The heap holding the descriptor at `handle` (CPU or GPU) and its index.
pub(crate) fn heap_at(handle: u64) -> Option<(Arc<HeapInner>, usize)> {
    let m = HANDLES.lock().ok()?;
    let (w, off) = m.as_ref()?.lookup(handle)?;
    if off % u64::from(DESC_INC) != 0 {
        return None;
    }
    Some((w.upgrade()?, (off / u64::from(DESC_INC)) as usize))
}

/// The descriptor at a CPU handle.
pub(crate) fn desc_at(handle: usize) -> Option<Desc> {
    let (h, i) = heap_at(handle as u64)?;
    h.slots.lock().ok()?.get(i).cloned()
}

/// Descriptor writes so far (any heap; also bumped when a heap is created): a replay that
/// read tables before may reuse what it read while this has not moved.
static DESC_WRITES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn desc_writes() -> u64 {
    DESC_WRITES.load(Ordering::Acquire)
}

pub(crate) fn bump_desc_writes() {
    DESC_WRITES.fetch_add(1, Ordering::AcqRel);
}

/// Writes the descriptor at a CPU handle, and into the executor's copy of a shader-visible
/// heap (`mirror_range`).
fn put_desc(core: &Core, handle: &D3D12_CPU_DESCRIPTOR_HANDLE, d: Desc) {
    put_desc_only(handle, d);
    mirror_range(core, handle.ptr, 1);
}

/// Writes the descriptor at a CPU handle (not the executor's copy).
/// The write counter moves after the slot holds the new descriptor: a replay that sees the
/// old count re-reads later, never caches a table read before the write as current.
fn put_desc_only(handle: &D3D12_CPU_DESCRIPTOR_HANDLE, d: Desc) {
    match heap_at(handle.ptr as u64) {
        Some((h, i)) => {
            if let Ok(mut s) = h.slots.lock()
                && let Some(slot) = s.get_mut(i)
            {
                *slot = d;
            }
        }
        None => once12(&format!(
            "descriptor write to an unknown handle {:#x}",
            handle.ptr
        )),
    }
    bump_desc_writes();
}

/// Sends descriptors `handle..handle + n` of a shader-visible heap to the executor's copy
/// (`Ext::HeapWrite`, in API order: the app may not rewrite a descriptor the GPU may still
/// read, so stream order is enough). Other heaps: nothing.
fn mirror_range(core: &Core, handle: usize, n: usize) {
    if n == 0 {
        return;
    }
    let Some((h, i)) = heap_at(handle as u64) else {
        return;
    };
    let id = h.gpu_id.load(Ordering::Acquire);
    if id == 0 {
        return;
    }
    let Ok(first) = u32::try_from(i) else {
        return;
    };
    // read and sent under the slots lock: concurrent writers of these slots reach the
    // stream in the order their values landed
    let Ok(s) = h.slots.lock() else {
        return;
    };
    let end = i.saturating_add(n).min(s.len());
    let words = heap_records(core, &h, i, s.get(i..end).unwrap_or(&[]));
    let _ = rec(&core.gpu, |r| r.heap_write(id, first, &words));
    drop(s);
}

/// A D3D12 buffer in CPU memory the executor does not read in place: its GPU copy is synced
/// only when a slot binds it, so heap records may not name it (d3d12.md 12.19 item 3).
pub(crate) fn cpu_backed(r: &ResInner) -> bool {
    r.is_buffer() && r.cpu.is_some() && !r.is_in_place()
}

/// The executor records for descriptors `first..` of heap `h` (being mirrored), keeping
/// `h.cpu_recs` (records that name not-in-place upload memory) current.
pub(crate) fn heap_records(core: &Core, h: &HeapInner, first: usize, ds: &[Desc]) -> Vec<u32> {
    let mut words = Vec::with_capacity(ds.len() * 4);
    let mut cpu = Vec::new();
    for d in ds {
        let (rec, range) = heap_record(core, d);
        words.extend_from_slice(&rec);
        cpu.push(range);
    }
    if let Ok(mut m) = h.cpu_recs.lock()
        && (!m.is_empty() || cpu.iter().any(|v| v[0] != 0))
    {
        for (k, range) in cpu.into_iter().enumerate() {
            if range[0] != 0 {
                m.insert(first + k, range);
            } else {
                m.remove(&(first + k));
            }
        }
    }
    words
}

/// The executor record (`heap_record` kind, object id, offset, size) for a descriptor, and
/// the not-in-place upload buffer bytes it reads ([D3D12 address, offset, length]; address 0:
/// none). Such a record names the buffer's GPU copy, whose viewed bytes the replay refreshes
/// from the app's memory once per ExecuteCommandLists that binds the heap (d3d12.md 12.22).
pub(crate) fn heap_record(core: &Core, d: &Desc) -> ([u32; 4], [u64; 3]) {
    use vmmate_gpucmd::cmd::heap_record as hr;
    const NULL: ([u32; 4], [u64; 3]) = ([hr::NULL, 0, 0, 0], [0; 3]);
    let range = |r: &std::sync::OnceLock<[u64; 3]>| r.get().copied().unwrap_or([0; 3]);
    match d {
        Desc::Srv(v) => match v.cast_object_ref::<crate::com::Srv>() {
            Ok(o) => ([hr::SRV, o.id, 0, 0], range(&o.cpu_range)),
            Err(_) => NULL,
        },
        Desc::Uav(v) => match v.cast_object_ref::<crate::com::Uav>() {
            Ok(o) => ([hr::UAV, o.id, 0, 0], range(&o.cpu_range)),
            Err(_) => NULL,
        },
        Desc::Sampler(s) => s
            .cast_object_ref::<crate::com::SamplerState>()
            .map_or(NULL, |o| ([hr::SAMPLER, o.id, 0, 0], [0; 3])),
        &Desc::Cbv { va, size } => {
            let Some((r, off)) = core.resolve_va(va) else {
                return NULL;
            };
            let Some(b) = r.gpu_buffer(core) else {
                return NULL;
            };
            let cpu = if cpu_backed(&r) {
                [r.va, off, u64::from(size)]
            } else {
                [0; 3]
            };
            match (
                b.cast_object_ref::<crate::com::Buffer>(),
                u32::try_from(off),
            ) {
                (Ok(b), Ok(off)) => ([hr::CBV, b.id, off, size], cpu),
                _ => NULL,
            }
        }
        Desc::Empty | Desc::Rtv(_) | Desc::Dsv(_) => NULL,
    }
}

// ---------------------------------------------------------------- root signatures

fn sampler_model(s: &D3D12_STATIC_SAMPLER_DESC1) -> rs::StaticSampler {
    rs::StaticSampler {
        filter: s.Filter.0 as u32,
        address: [
            s.AddressU.0 as u32,
            s.AddressV.0 as u32,
            s.AddressW.0 as u32,
        ],
        mip_lod_bias: s.MipLODBias.to_bits(),
        max_anisotropy: s.MaxAnisotropy,
        comparison: s.ComparisonFunc.0 as u32,
        border: s.BorderColor.0 as u32,
        min_lod: s.MinLOD.to_bits(),
        max_lod: s.MaxLOD.to_bits(),
        reg: s.ShaderRegister,
        space: s.RegisterSpace,
        visibility: s.ShaderVisibility.0 as u32,
        flags: s.Flags.0 as u32,
    }
}

fn sampler0(s: &D3D12_STATIC_SAMPLER_DESC) -> D3D12_STATIC_SAMPLER_DESC1 {
    D3D12_STATIC_SAMPLER_DESC1 {
        Filter: s.Filter,
        AddressU: s.AddressU,
        AddressV: s.AddressV,
        AddressW: s.AddressW,
        MipLODBias: s.MipLODBias,
        MaxAnisotropy: s.MaxAnisotropy,
        ComparisonFunc: s.ComparisonFunc,
        BorderColor: s.BorderColor,
        MinLOD: s.MinLOD,
        MaxLOD: s.MaxLOD,
        ShaderRegister: s.ShaderRegister,
        RegisterSpace: s.RegisterSpace,
        ShaderVisibility: s.ShaderVisibility,
        Flags: D3D12_SAMPLER_FLAGS(0),
    }
}

/// # Safety
/// `p` points to `n` parameters whose pointers are valid per the D3D12 API.
unsafe fn params_model<P>(
    p: *const P,
    n: u32,
    f: impl Fn(&P) -> Option<rs::RootParam>,
) -> Option<Vec<rs::RootParam>> {
    if n == 0 {
        return Some(Vec::new());
    }
    if p.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let s = unsafe { std::slice::from_raw_parts(p, n as usize) };
    s.iter().map(f).collect()
}

/// # Safety
/// Pointers inside `t` valid per the API.
unsafe fn ranges1(t: &D3D12_ROOT_DESCRIPTOR_TABLE1) -> Option<Vec<rs::Range>> {
    if t.NumDescriptorRanges == 0 {
        return Some(Vec::new());
    }
    if t.pDescriptorRanges.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let r =
        unsafe { std::slice::from_raw_parts(t.pDescriptorRanges, t.NumDescriptorRanges as usize) };
    r.iter()
        .map(|r| {
            Some(rs::Range {
                kind: rs::RangeKind::from_raw(r.RangeType.0 as u32)?,
                count: r.NumDescriptors,
                base: r.BaseShaderRegister,
                space: r.RegisterSpace,
                flags: r.Flags.0 as u32,
                offset: r.OffsetInDescriptorsFromTableStart,
            })
        })
        .collect()
}

fn view_kind(t: D3D12_ROOT_PARAMETER_TYPE) -> Option<rs::ViewKind> {
    Some(match t {
        D3D12_ROOT_PARAMETER_TYPE_CBV => rs::ViewKind::Cbv,
        D3D12_ROOT_PARAMETER_TYPE_SRV => rs::ViewKind::Srv,
        D3D12_ROOT_PARAMETER_TYPE_UAV => rs::ViewKind::Uav,
        _ => return None,
    })
}

/// The model of an in-memory root signature description (any version).
///
/// # Safety
/// `d` and every pointer inside it are valid per the D3D12 API.
unsafe fn root_signature_model(d: &D3D12_VERSIONED_ROOT_SIGNATURE_DESC) -> Option<RootSignature> {
    let version = d.Version.0 as u32;
    // SAFETY: the union member is the one `Version` selects; pointers per caller contract.
    unsafe {
        match version {
            1 => {
                let x = &d.Anonymous.Desc_1_0;
                let params = params_model(x.pParameters, x.NumParameters, |p| {
                    let param = match p.ParameterType {
                        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                            let t = &p.Anonymous.DescriptorTable;
                            let r = if t.NumDescriptorRanges == 0 {
                                &[][..]
                            } else if t.pDescriptorRanges.is_null() {
                                return None;
                            } else {
                                std::slice::from_raw_parts(
                                    t.pDescriptorRanges,
                                    t.NumDescriptorRanges as usize,
                                )
                            };
                            rs::Param::Table(
                                r.iter()
                                    .map(|r| {
                                        Some(rs::Range {
                                            kind: rs::RangeKind::from_raw(r.RangeType.0 as u32)?,
                                            count: r.NumDescriptors,
                                            base: r.BaseShaderRegister,
                                            space: r.RegisterSpace,
                                            flags: 0,
                                            offset: r.OffsetInDescriptorsFromTableStart,
                                        })
                                    })
                                    .collect::<Option<_>>()?,
                            )
                        }
                        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                            let c = &p.Anonymous.Constants;
                            rs::Param::Constants {
                                reg: c.ShaderRegister,
                                space: c.RegisterSpace,
                                num: c.Num32BitValues,
                            }
                        }
                        t => {
                            let v = &p.Anonymous.Descriptor;
                            rs::Param::View {
                                kind: view_kind(t)?,
                                reg: v.ShaderRegister,
                                space: v.RegisterSpace,
                                flags: 0,
                            }
                        }
                    };
                    Some(rs::RootParam {
                        param,
                        visibility: p.ShaderVisibility.0 as u32,
                    })
                })?;
                let samplers = static_samplers(x.pStaticSamplers, x.NumStaticSamplers, sampler0)?;
                Some(RootSignature {
                    version,
                    flags: x.Flags.0 as u32,
                    params,
                    samplers,
                })
            }
            2 | 3 => {
                let (pp, np, flags) = if version == 2 {
                    let x = &d.Anonymous.Desc_1_1;
                    (x.pParameters, x.NumParameters, x.Flags)
                } else {
                    let x = &d.Anonymous.Desc_1_2;
                    (x.pParameters, x.NumParameters, x.Flags)
                };
                let params = params_model(pp, np, |p| {
                    let param = match p.ParameterType {
                        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                            rs::Param::Table(ranges1(&p.Anonymous.DescriptorTable)?)
                        }
                        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                            let c = &p.Anonymous.Constants;
                            rs::Param::Constants {
                                reg: c.ShaderRegister,
                                space: c.RegisterSpace,
                                num: c.Num32BitValues,
                            }
                        }
                        t => {
                            let v = &p.Anonymous.Descriptor;
                            rs::Param::View {
                                kind: view_kind(t)?,
                                reg: v.ShaderRegister,
                                space: v.RegisterSpace,
                                flags: v.Flags.0 as u32,
                            }
                        }
                    };
                    Some(rs::RootParam {
                        param,
                        visibility: p.ShaderVisibility.0 as u32,
                    })
                })?;
                let samplers = if version == 2 {
                    let x = &d.Anonymous.Desc_1_1;
                    static_samplers(x.pStaticSamplers, x.NumStaticSamplers, sampler0)?
                } else {
                    let x = &d.Anonymous.Desc_1_2;
                    static_samplers(x.pStaticSamplers, x.NumStaticSamplers, |s| *s)?
                };
                Some(RootSignature {
                    version,
                    flags: flags.0 as u32,
                    params,
                    samplers,
                })
            }
            _ => None,
        }
    }
}

/// # Safety
/// `p` points to `n` samplers (or `n` is 0).
unsafe fn static_samplers<S>(
    p: *const S,
    n: u32,
    f: impl Fn(&S) -> D3D12_STATIC_SAMPLER_DESC1,
) -> Option<Vec<rs::StaticSampler>> {
    if n == 0 {
        return Some(Vec::new());
    }
    if p.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let s = unsafe { std::slice::from_raw_parts(p, n as usize) };
    Some(s.iter().map(|s| sampler_model(&f(s))).collect())
}

// ---------------------------------------------------------------- blobs

#[implement(ID3DBlob)]
pub(crate) struct Blob(Vec<u8>);

impl ID3DBlob_Impl for Blob_Impl {
    fn GetBufferPointer(&self) -> *mut c_void {
        self.0.as_ptr().cast_mut().cast()
    }
    fn GetBufferSize(&self) -> usize {
        self.0.len()
    }
}

fn blob(bytes: Vec<u8>) -> ID3DBlob {
    Blob(bytes).into()
}

/// # Safety
/// `out` is null or a writable pointer.
unsafe fn write_blob(out: *mut *mut c_void, b: Option<ID3DBlob>) {
    if !out.is_null() {
        // SAFETY: caller contract.
        unsafe { *out = b.map_or(std::ptr::null_mut(), |b| b.into_raw()) };
    }
}

// ---------------------------------------------------------------- exports

/// Whether this process runs VMMate's Direct3D 12: `VMMATE_D3D12=vmmate`, which the controller
/// sets for `d3d12: vmmate`, or, under a store launcher started with VMMATE_STEAM_CHILD_D3D12
/// (`VMMATE_D3D12=appdefaults`), a native-first d3d12 in this exe's AppDefaults
/// (crate::d3d12route; read once). Otherwise our d3d12.dll in system32 passes every export
/// to Wine's own d3d12, copied beside it as d3d12_wine.dll: Wine's loader cannot pick its builtin
/// d3d12 over a real file in system32 for an x86_64 process on the ARM64X engine
/// (`find_builtin_dll` "cannot find builtin library", 2026-10-28), so a load-order override
/// cannot route around us.
fn ours() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::d3d12route::ours_for(
            std::env::var("VMMATE_D3D12").ok().as_deref(),
            crate::d3d12route::own_appdefaults_d3d12,
        )
    })
}

/// An export of Wine's d3d12 (d3d12_wine.dll, from the system directory only).
fn wine_export(name: PCSTR) -> Option<usize> {
    use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    static M: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let m = (*M.get_or_init(|| {
        // SAFETY: plain library load.
        unsafe { LoadLibraryExW(w!("d3d12_wine.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()
            .map(|h| h.0 as usize)
    }))?;
    // SAFETY: plain export lookup in a loaded module.
    unsafe { GetProcAddress(HMODULE(m as *mut c_void), name) }.map(|f| f as usize)
}

/// Unless this process runs ours, the export is Wine's (E_NOINTERFACE without d3d12_wine.dll).
macro_rules! or_wine {
    ($name:literal, fn($($t:ty),* $(,)?), $($a:expr),* $(,)?) => {
        if !ours() {
            return match wine_export(s!($name)) {
                // SAFETY: Wine's export of the same name and signature, with the caller's
                // arguments.
                Some(f) => unsafe {
                    std::mem::transmute::<usize, unsafe extern "system" fn($($t),*) -> HRESULT>(f)($($a),*)
                },
                None => {
                    once12("d3d12 is not vmmate and there is no d3d12_wine.dll: Direct3D 12 is unavailable");
                    E_NOINTERFACE
                }
            };
        }
    };
}

/// `D3D12CreateDevice`: our device on our adapter (the only one DXGI enumerates). A null
/// `ppdevice` asks only whether creation would succeed (S_FALSE).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12CreateDevice(
    adapter: *mut c_void,
    min_level: D3D_FEATURE_LEVEL,
    riid: *const GUID,
    ppdevice: *mut *mut c_void,
) -> HRESULT {
    crate::com::hotpatch::through_new_detour!(
        D3d12,
        "D3D12CreateDevice",
        unsafe extern "system" fn(
            *mut c_void,
            D3D_FEATURE_LEVEL,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT,
        adapter,
        min_level,
        riid,
        ppdevice,
    );
    or_wine!(
        "D3D12CreateDevice",
        fn(*mut c_void, D3D_FEATURE_LEVEL, *const GUID, *mut *mut c_void),
        adapter,
        min_level,
        riid,
        ppdevice
    );
    crate::prof::init();
    super::diag::init();
    super::fastcast::prepare();
    // A level we cannot serve fails as on a GPU without it (DXGI_ERROR_UNSUPPORTED): engines
    // that can use another API then fall back to Direct3D 11 or Vulkan (the default-on
    // safety net, docs/designs/d3d12.md 12.5). Below 11_0 is not a D3D12 level at all.
    if min_level.0 < D3D_FEATURE_LEVEL_11_0.0 {
        log12(&format!(
            "D3D12CreateDevice: minimum feature level {:#x} is not a Direct3D 12 level",
            min_level.0
        ));
        return E_INVALIDARG;
    }
    if min_level.0 > D3D_FEATURE_LEVEL_12_0.0 {
        log12(&format!(
            "D3D12CreateDevice: minimum feature level {:#x} not supported (the app falls back)",
            min_level.0
        ));
        return DXGI_ERROR_UNSUPPORTED;
    }
    if ppdevice.is_null() {
        return probe_executor_capability("D3D12CreateDevice", false);
    }
    // SAFETY: the out pointer is non-null (checked).
    unsafe { *ppdevice = std::ptr::null_mut() };
    // Our adapter, or the default one when the app passed another implementation's (or none).
    // SAFETY: `adapter` is null or an IUnknown from the app.
    let ours = unsafe { IUnknown::from_raw_borrowed(&adapter) }
        .and_then(|u| u.cast::<IDXGIAdapter>().ok())
        .filter(|a| a.cast_object_ref::<Adapter>().is_ok());
    match D12Device::create(ours) {
        Ok(dev) => {
            log12(&format!(
                "device created (phase 1a: replay on the D3D11 executor path; module at {:#x})",
                module_base()
            ));
            // SAFETY: riid/ppdevice from the app.
            let hr = unsafe { dev.query(riid, ppdevice) };
            if hr.is_err() {
                // a later device interface (ID3D12Device1+): the app falls back or stops; a
                // title that stops belongs in apps/compat/d3d12.json
                // SAFETY: riid from the app (checked non-null).
                let iid = unsafe { riid.as_ref() }.map(|g| format!("{g:?}"));
                log12(&format!(
                    "D3D12CreateDevice: device interface {} not supported: {:?}",
                    iid.as_deref().unwrap_or("(null)"),
                    hr
                ));
            }
            hr
        }
        Err(e) => {
            log12(&format!("D3D12CreateDevice failed: {:?}", e.code()));
            e.code()
        }
    }
}

/// No debug layer (DXGI_ERROR_SDK_COMPONENT_MISSING, as Windows without the Graphics Tools).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12GetDebugInterface(
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12GetDebugInterface",
        fn(*const GUID, *mut *mut c_void),
        riid,
        pp
    );
    if !pp.is_null() {
        // SAFETY: non-null out pointer.
        unsafe { *pp = std::ptr::null_mut() };
    }
    DXGI_ERROR_SDK_COMPONENT_MISSING
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12EnableExperimentalFeatures(
    n: u32,
    iids: *const GUID,
    cfg: *const c_void,
    sizes: *const u32,
) -> HRESULT {
    or_wine!(
        "D3D12EnableExperimentalFeatures",
        fn(u32, *const GUID, *const c_void, *const u32),
        n,
        iids,
        cfg,
        sizes
    );
    E_NOINTERFACE
}

/// The Agility SDK's entry point: no SDK configuration or device factory yet (the game's
/// D3D12Core.dll is not loaded; we are the runtime).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12GetInterface(
    clsid: *const GUID,
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12GetInterface",
        fn(*const GUID, *const GUID, *mut *mut c_void),
        clsid,
        riid,
        pp
    );
    if !pp.is_null() {
        // SAFETY: non-null out pointer.
        unsafe { *pp = std::ptr::null_mut() };
    }
    E_NOINTERFACE
}

/// The layered-device entry points the D3D12 SDK layers call (`D3D12CoreCreateLayeredDevice`,
/// `D3D12CoreGetLayeredDeviceSize`, `D3D12CoreRegisterLayers`; undocumented, with the parameter
/// lists of DXGI's D3D10 counterparts in Wine's dxgi.spec). There are no layers here: creation and
/// registration fail with E_NOTIMPL, the size is 0, and no out pointer is written. Wine's own
/// d3d12 has only `stub` entries for them, which abort the caller, so they are ours in every mode.
#[unsafe(no_mangle)]
pub extern "system" fn D3D12CoreCreateLayeredDevice(
    _data: *const c_void,
    _size: u32,
    _layer: *const c_void,
    _riid: *const GUID,
    _pp: *mut *mut c_void,
) -> HRESULT {
    once12("D3D12CoreCreateLayeredDevice: no SDK layers (E_NOTIMPL)");
    E_NOTIMPL
}

#[unsafe(no_mangle)]
pub extern "system" fn D3D12CoreGetLayeredDeviceSize(_data: *const c_void, _size: u32) -> usize {
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn D3D12CoreRegisterLayers(_data: *const c_void, _size: u32) -> HRESULT {
    once12("D3D12CoreRegisterLayers: no SDK layers (E_NOTIMPL)");
    E_NOTIMPL
}

/// `PIXEventsThreadInfo` (PIXEventsCommon.h): a block, its biased limit and the write cursor.
#[repr(C)]
pub struct PixThreadInfo {
    block: *mut c_void,
    biased_limit: *mut u64,
    destination: *mut u64,
}

struct NoCapture(std::cell::UnsafeCell<PixThreadInfo>);
// SAFETY: every field stays null and nothing writes it: pix3's inline code stores through the
// thread info only when `biased_limit` is non-null.
unsafe impl Sync for NoCapture {}

static PIX_NO_CAPTURE: NoCapture = NoCapture(std::cell::UnsafeCell::new(PixThreadInfo {
    block: std::ptr::null_mut(),
    biased_limit: std::ptr::null_mut(),
    destination: std::ptr::null_mut(),
}));

/// `D3D12PIXGetThreadInfo` (pix3_win.h `PIXGetThreadInfo`): PIX's per-thread event buffer. No
/// PIX capture ever attaches here, so every thread gets the empty thread info Windows hands out
/// before a capture: a null limit, on which pix3's PIXBeginEvent, PIXEndEvent and PIXSetMarker
/// return without writing (DirectML and WinPixEventRuntime-instrumented titles import it).
#[unsafe(no_mangle)]
pub extern "system" fn D3D12PIXGetThreadInfo() -> *mut PixThreadInfo {
    PIX_NO_CAPTURE.0.get()
}

/// `D3D12PIXEventsReplaceBlock` (PIXEventsCommon.h `PIXEventsReplaceBlock`): 0, no block and no
/// timestamp, so the caller drops the event (pix3's PIXBeginEventAllocate returns on 0).
#[unsafe(no_mangle)]
pub extern "system" fn D3D12PIXEventsReplaceBlock(
    _thread_info: *mut PixThreadInfo,
    _get_earliest_time: u8,
) -> u64 {
    0
}

/// `D3D12PIXNotifyWakeFromFenceSignal` (pix3_win.h `PIXNotifyWakeFromFenceSignal`): only a
/// capture records it.
#[unsafe(no_mangle)]
pub extern "system" fn D3D12PIXNotifyWakeFromFenceSignal(_event: HANDLE) {}

/// `D3D12PIXReportCounter` (pix3_win.h `PIXReportCounter`): only a capture records it.
#[unsafe(no_mangle)]
pub extern "system" fn D3D12PIXReportCounter(_name: PCWSTR, _value: f32) {}

#[repr(transparent)]
pub struct Dred(D3D12_VERSIONED_DEVICE_REMOVED_EXTENDED_DATA);
// SAFETY: read-only data: a version and a zeroed payload (null breadcrumb and page fault lists).
unsafe impl Sync for Dred {}

/// `D3D12DeviceRemovedExtendedData`: the data export debuggers read DRED from (WinDbg's
/// D3DDred.js reads `d3d12!D3D12DeviceRemovedExtendedData` as a
/// D3D12_VERSIONED_DEVICE_REMOVED_EXTENDED_DATA). We record no DRED: version 1.0, no flags and
/// no breadcrumbs. d3d12.dll forwards the export here (scripts/build-d3d.sh).
#[unsafe(no_mangle)]
pub static D3D12DeviceRemovedExtendedData: Dred =
    Dred(D3D12_VERSIONED_DEVICE_REMOVED_EXTENDED_DATA {
        Version: D3D12_DRED_VERSION_1_0,
        // SAFETY: the union's members are plain integers and pointers; all-zero is valid.
        Anonymous: unsafe { std::mem::zeroed() },
    });

fn serialize_result(
    model: Option<RootSignature>,
    blob_out: *mut *mut c_void,
    err_out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: out pointers from the app (null-checked by write_blob).
    unsafe {
        write_blob(blob_out, None);
        write_blob(err_out, None);
    }
    let Some(m) = model else {
        // SAFETY: as above.
        unsafe {
            write_blob(
                err_out,
                Some(blob(b"invalid root signature description\0".to_vec())),
            )
        };
        return E_INVALIDARG;
    };
    match m.serialize() {
        Ok(bytes) => {
            if blob_out.is_null() {
                return E_POINTER;
            }
            // SAFETY: as above.
            unsafe { write_blob(blob_out, Some(blob(bytes))) };
            S_OK
        }
        Err(e) => {
            let msg = format!("{e:?}\0").into_bytes();
            // SAFETY: as above.
            unsafe { write_blob(err_out, Some(blob(msg))) };
            E_INVALIDARG
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12SerializeRootSignature(
    desc: *const D3D12_ROOT_SIGNATURE_DESC,
    version: D3D_ROOT_SIGNATURE_VERSION,
    blob_out: *mut *mut c_void,
    err_out: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12SerializeRootSignature",
        fn(
            *const D3D12_ROOT_SIGNATURE_DESC,
            D3D_ROOT_SIGNATURE_VERSION,
            *mut *mut c_void,
            *mut *mut c_void,
        ),
        desc,
        version,
        blob_out,
        err_out
    );
    // SAFETY: the app passes a valid description (or null).
    let model = unsafe { desc.as_ref() }.and_then(|d| {
        let v = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_0,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_0: *d },
        };
        // SAFETY: pointers inside per the API.
        unsafe { root_signature_model(&v) }
    });
    if version.0 != D3D_ROOT_SIGNATURE_VERSION_1_0.0 {
        return E_INVALIDARG;
    }
    serialize_result(model, blob_out, err_out)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12SerializeVersionedRootSignature(
    desc: *const D3D12_VERSIONED_ROOT_SIGNATURE_DESC,
    blob_out: *mut *mut c_void,
    err_out: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12SerializeVersionedRootSignature",
        fn(*const D3D12_VERSIONED_ROOT_SIGNATURE_DESC, *mut *mut c_void, *mut *mut c_void),
        desc,
        blob_out,
        err_out
    );
    // SAFETY: the app passes a valid description (or null); pointers inside per the API.
    let model = unsafe { desc.as_ref() }.and_then(|d| unsafe { root_signature_model(d) });
    serialize_result(model, blob_out, err_out)
}

/// A root signature blob as its version 1.0 description (`ID3D12RootSignatureDeserializer`):
/// 1.1 and 1.2 flags are dropped, as D3D12's conversion does. The description's arrays live
/// in the object's own vectors (their heap buffers never move).
#[implement(ID3D12RootSignatureDeserializer)]
pub(crate) struct RsDeserializer {
    desc: std::cell::UnsafeCell<D3D12_ROOT_SIGNATURE_DESC>,
    _params: Vec<D3D12_ROOT_PARAMETER>,
    _ranges: Vec<Vec<D3D12_DESCRIPTOR_RANGE>>,
    _samplers: Vec<D3D12_STATIC_SAMPLER_DESC>,
}

impl RsDeserializer {
    fn new(m: &RootSignature) -> Self {
        let ranges: Vec<Vec<D3D12_DESCRIPTOR_RANGE>> = m
            .params
            .iter()
            .map(|p| match &p.param {
                rs::Param::Table(r) => r
                    .iter()
                    .map(|r| D3D12_DESCRIPTOR_RANGE {
                        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE(r.kind.raw() as i32),
                        NumDescriptors: r.count,
                        BaseShaderRegister: r.base,
                        RegisterSpace: r.space,
                        OffsetInDescriptorsFromTableStart: r.offset,
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        let params: Vec<D3D12_ROOT_PARAMETER> = m
            .params
            .iter()
            .zip(&ranges)
            .map(|(p, r)| {
                let (ty, a) = match &p.param {
                    rs::Param::Table(_) => (
                        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                        D3D12_ROOT_PARAMETER_0 {
                            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                                NumDescriptorRanges: r.len() as u32,
                                pDescriptorRanges: r.as_ptr(),
                            },
                        },
                    ),
                    rs::Param::Constants { reg, space, num } => (
                        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                        D3D12_ROOT_PARAMETER_0 {
                            Constants: D3D12_ROOT_CONSTANTS {
                                ShaderRegister: *reg,
                                RegisterSpace: *space,
                                Num32BitValues: *num,
                            },
                        },
                    ),
                    rs::Param::View {
                        kind, reg, space, ..
                    } => (
                        match kind {
                            rs::ViewKind::Cbv => D3D12_ROOT_PARAMETER_TYPE_CBV,
                            rs::ViewKind::Srv => D3D12_ROOT_PARAMETER_TYPE_SRV,
                            rs::ViewKind::Uav => D3D12_ROOT_PARAMETER_TYPE_UAV,
                        },
                        D3D12_ROOT_PARAMETER_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR {
                                ShaderRegister: *reg,
                                RegisterSpace: *space,
                            },
                        },
                    ),
                };
                D3D12_ROOT_PARAMETER {
                    ParameterType: ty,
                    Anonymous: a,
                    ShaderVisibility: D3D12_SHADER_VISIBILITY(p.visibility as i32),
                }
            })
            .collect();
        let samplers: Vec<D3D12_STATIC_SAMPLER_DESC> = m
            .samplers
            .iter()
            .map(|s| D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(s.filter as i32),
                AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                MipLODBias: f32::from_bits(s.mip_lod_bias),
                MaxAnisotropy: s.max_anisotropy,
                ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                MinLOD: f32::from_bits(s.min_lod),
                MaxLOD: f32::from_bits(s.max_lod),
                ShaderRegister: s.reg,
                RegisterSpace: s.space,
                ShaderVisibility: D3D12_SHADER_VISIBILITY(s.visibility as i32),
            })
            .collect();
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: if params.is_empty() {
                std::ptr::null()
            } else {
                params.as_ptr()
            },
            NumStaticSamplers: samplers.len() as u32,
            pStaticSamplers: if samplers.is_empty() {
                std::ptr::null()
            } else {
                samplers.as_ptr()
            },
            Flags: D3D12_ROOT_SIGNATURE_FLAGS(m.flags as i32),
        };
        RsDeserializer {
            desc: std::cell::UnsafeCell::new(desc),
            _params: params,
            _ranges: ranges,
            _samplers: samplers,
        }
    }
}

impl ID3D12RootSignatureDeserializer_Impl for RsDeserializer_Impl {
    fn GetRootSignatureDesc(&self) -> *mut D3D12_ROOT_SIGNATURE_DESC {
        // the API hands out a mutable pointer; the object never reads it back
        self.desc.get()
    }
}

/// `D3D12CreateRootSignatureDeserializer`: a serialized root signature (an RTS0 blob or a
/// container holding one) as its 1.0 description.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12CreateRootSignatureDeserializer(
    data: *const c_void,
    len: usize,
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12CreateRootSignatureDeserializer",
        fn(*const c_void, usize, *const GUID, *mut *mut c_void),
        data,
        len,
        riid,
        pp
    );
    if pp.is_null() {
        return E_POINTER;
    }
    // SAFETY: non-null out pointer.
    unsafe { *pp = std::ptr::null_mut() };
    if data.is_null() || len == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the app passes `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
    let Ok(model) = RootSignature::parse(bytes) else {
        log12("D3D12CreateRootSignatureDeserializer: not a root signature");
        return E_INVALIDARG;
    };
    let d: ID3D12RootSignatureDeserializer = RsDeserializer::new(&model).into();
    // SAFETY: COM QueryInterface into the app's out pointer (riid per the API).
    unsafe { d.query(riid, pp) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D12CreateVersionedRootSignatureDeserializer(
    data: *const c_void,
    len: usize,
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    or_wine!(
        "D3D12CreateVersionedRootSignatureDeserializer",
        fn(*const c_void, usize, *const GUID, *mut *mut c_void),
        data,
        len,
        riid,
        pp
    );
    if pp.is_null() {
        return E_POINTER;
    }
    // SAFETY: non-null out pointer.
    unsafe { *pp = std::ptr::null_mut() };
    if data.is_null() || len == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the app passes `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
    let Ok(model) = RootSignature::parse(bytes) else {
        log12("D3D12CreateVersionedRootSignatureDeserializer: not a root signature");
        return E_INVALIDARG;
    };
    let d = VrsDeserializer::com(&model);
    // SAFETY: COM QueryInterface into the app's out pointer (riid per the API).
    unsafe { d.query(riid, pp) }
}

/// A root signature blob as its 1.0, 1.1 and 1.2 descriptions
/// (`ID3D12VersionedRootSignatureDeserializer`; Wicked Engine reads its shaders' embedded root
/// signatures through it). Converting up from 1.0 gives D3D12's 1.0 defaults (volatile
/// descriptors and data); converting down drops the flags. Every description's arrays live in
/// the object's own vectors (their heap buffers never move after `new`).
#[implement(ID3D12VersionedRootSignatureDeserializer)]
pub(crate) struct VrsDeserializer {
    base: RsDeserializer,
    /// 1.0, 1.1, 1.2.
    descs: [std::cell::UnsafeCell<D3D12_VERSIONED_ROOT_SIGNATURE_DESC>; 3],
    unconverted: usize,
    _params1: Vec<D3D12_ROOT_PARAMETER1>,
    _ranges1: Vec<Vec<D3D12_DESCRIPTOR_RANGE1>>,
    _samplers1: Vec<D3D12_STATIC_SAMPLER_DESC1>,
}

/// D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE | DATA_VOLATILE, and the root descriptor
/// DATA_VOLATILE flag: what a 1.0 root signature means in 1.1 terms.
const RANGE_V10: u32 = 0x1 | 0x2;
const RANGE_V10_SAMPLER: u32 = 0x1;
const ROOT_DESC_V10: u32 = 0x2;

impl VrsDeserializer {
    /// The COM object, with its null out-pointer guard (GetRootSignatureDescAtVersion,
    /// `retval_guards`).
    pub(crate) fn com(m: &RootSignature) -> ID3D12VersionedRootSignatureDeserializer {
        let d: ID3D12VersionedRootSignatureDeserializer = Self::new(m).into();
        crate::com::retval_guards::install_VrsDeserializer(&d);
        d
    }
    fn new(m: &RootSignature) -> Self {
        let base = RsDeserializer::new(m);
        let v10 = m.version <= 1;
        let ranges1: Vec<Vec<D3D12_DESCRIPTOR_RANGE1>> = m
            .params
            .iter()
            .map(|p| match &p.param {
                rs::Param::Table(r) => r
                    .iter()
                    .map(|r| {
                        let sampler = r.kind.raw() == 3;
                        D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE(r.kind.raw() as i32),
                            NumDescriptors: r.count,
                            BaseShaderRegister: r.base,
                            RegisterSpace: r.space,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAGS(match (v10, sampler) {
                                (true, true) => RANGE_V10_SAMPLER as i32,
                                (true, false) => RANGE_V10 as i32,
                                (false, _) => r.flags as i32,
                            }),
                            OffsetInDescriptorsFromTableStart: r.offset,
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        let params1: Vec<D3D12_ROOT_PARAMETER1> = m
            .params
            .iter()
            .zip(&ranges1)
            .map(|(p, r)| {
                let (ty, a) = match &p.param {
                    rs::Param::Table(_) => (
                        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                        D3D12_ROOT_PARAMETER1_0 {
                            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                NumDescriptorRanges: r.len() as u32,
                                pDescriptorRanges: if r.is_empty() {
                                    std::ptr::null()
                                } else {
                                    r.as_ptr()
                                },
                            },
                        },
                    ),
                    rs::Param::Constants { reg, space, num } => (
                        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                        D3D12_ROOT_PARAMETER1_0 {
                            Constants: D3D12_ROOT_CONSTANTS {
                                ShaderRegister: *reg,
                                RegisterSpace: *space,
                                Num32BitValues: *num,
                            },
                        },
                    ),
                    rs::Param::View {
                        kind,
                        reg,
                        space,
                        flags,
                    } => (
                        match kind {
                            rs::ViewKind::Cbv => D3D12_ROOT_PARAMETER_TYPE_CBV,
                            rs::ViewKind::Srv => D3D12_ROOT_PARAMETER_TYPE_SRV,
                            rs::ViewKind::Uav => D3D12_ROOT_PARAMETER_TYPE_UAV,
                        },
                        D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: *reg,
                                RegisterSpace: *space,
                                Flags: D3D12_ROOT_DESCRIPTOR_FLAGS(if v10 {
                                    ROOT_DESC_V10 as i32
                                } else {
                                    *flags as i32
                                }),
                            },
                        },
                    ),
                };
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: ty,
                    Anonymous: a,
                    ShaderVisibility: D3D12_SHADER_VISIBILITY(p.visibility as i32),
                }
            })
            .collect();
        let samplers1: Vec<D3D12_STATIC_SAMPLER_DESC1> = base
            ._samplers
            .iter()
            .zip(&m.samplers)
            .map(|(s, m)| D3D12_STATIC_SAMPLER_DESC1 {
                Filter: s.Filter,
                AddressU: s.AddressU,
                AddressV: s.AddressV,
                AddressW: s.AddressW,
                MipLODBias: s.MipLODBias,
                MaxAnisotropy: s.MaxAnisotropy,
                ComparisonFunc: s.ComparisonFunc,
                BorderColor: s.BorderColor,
                MinLOD: s.MinLOD,
                MaxLOD: s.MaxLOD,
                ShaderRegister: s.ShaderRegister,
                RegisterSpace: s.RegisterSpace,
                ShaderVisibility: s.ShaderVisibility,
                Flags: D3D12_SAMPLER_FLAGS(m.flags as i32),
            })
            .collect();
        fn ptr<T>(v: &[T]) -> *const T {
            if v.is_empty() {
                std::ptr::null()
            } else {
                v.as_ptr()
            }
        }
        // SAFETY: `base.desc` is only read here (the app may write through the 1.0 pointer
        // later; this copy is taken before any app access).
        let d10 = unsafe { *base.desc.get() };
        let flags = D3D12_ROOT_SIGNATURE_FLAGS(m.flags as i32);
        let d11 = D3D12_ROOT_SIGNATURE_DESC1 {
            NumParameters: params1.len() as u32,
            pParameters: ptr(&params1),
            NumStaticSamplers: base._samplers.len() as u32,
            pStaticSamplers: ptr(&base._samplers),
            Flags: flags,
        };
        let d12 = D3D12_ROOT_SIGNATURE_DESC2 {
            NumParameters: params1.len() as u32,
            pParameters: ptr(&params1),
            NumStaticSamplers: samplers1.len() as u32,
            pStaticSamplers: ptr(&samplers1),
            Flags: flags,
        };
        let v = |version, a| {
            std::cell::UnsafeCell::new(D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: version,
                Anonymous: a,
            })
        };
        let descs = [
            v(
                D3D_ROOT_SIGNATURE_VERSION_1_0,
                D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_0: d10 },
            ),
            v(
                D3D_ROOT_SIGNATURE_VERSION_1_1,
                D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: d11 },
            ),
            v(
                D3D_ROOT_SIGNATURE_VERSION_1_2,
                D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_2: d12 },
            ),
        ];
        VrsDeserializer {
            base,
            descs,
            unconverted: m.version.clamp(1, 3) as usize - 1,
            _params1: params1,
            _ranges1: ranges1,
            _samplers1: samplers1,
        }
    }
}

impl ID3D12VersionedRootSignatureDeserializer_Impl for VrsDeserializer_Impl {
    fn GetRootSignatureDescAtVersion(
        &self,
        v: D3D_ROOT_SIGNATURE_VERSION,
    ) -> Result<*mut D3D12_VERSIONED_ROOT_SIGNATURE_DESC> {
        let i = match v {
            D3D_ROOT_SIGNATURE_VERSION_1_0 => 0,
            D3D_ROOT_SIGNATURE_VERSION_1_1 => 1,
            D3D_ROOT_SIGNATURE_VERSION_1_2 => 2,
            _ => return Err(E_INVALIDARG.into()),
        };
        // the API hands out a mutable pointer; the object never reads it back
        Ok(self.descs[i].get())
    }
    fn GetUnconvertedRootSignatureDesc(&self) -> *mut D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        let _ = &self.base;
        self.descs[self.unconverted].get()
    }
}

/// Format block shape for copy footprints.
fn block_of(format: DXGI_FORMAT) -> Block {
    let (bytes, bw) = crate::format::format_info(format.0 as u32);
    Block {
        w: bw,
        h: bw,
        bytes,
    }
}

fn tex_shape(d: &D3D12_RESOURCE_DESC) -> TexShape {
    TexShape {
        width: d.Width,
        height: d.Height.max(1),
        depth_or_array: u32::from(d.DepthOrArraySize.max(1)),
        mips: u32::from(d.MipLevels.max(1)),
        is_3d: d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        block: block_of(d.Format),
    }
}

/// A full mip chain's length for a texture of these dimensions (MipLevels 0).
fn full_mips(d: &D3D12_RESOURCE_DESC) -> u16 {
    let m = d.Width.max(u64::from(d.Height)).max(
        if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            u64::from(d.DepthOrArraySize)
        } else {
            1
        },
    );
    (64 - m.max(1).leading_zeros()) as u16
}

/// This DLL's load address (profiles of the x86 emulator name guest addresses).
fn module_base() -> usize {
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleHandleExW,
    };
    let mut m = HMODULE::default();
    // SAFETY: an address inside this module (this function); out pointer; no reference taken.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(module_base as *const () as *const u16),
            &mut m,
        )
    };
    if ok.is_ok() { m.0 as usize } else { 0 }
}
